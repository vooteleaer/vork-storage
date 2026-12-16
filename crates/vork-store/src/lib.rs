//! Local slab store (ADR-0007) with a disk budget (ADR-0012), prototype.
//!
//! ```text
//! <root>/slabs/c<N>k|c512b/seg-…   fixed-size slots, one directory per size class
//! <root>/index.redb                 CID → (class, segment, slot, tier); free slots; counters;
//!                                   per-tier usage; serving index; last access
//! ```
//! Write order is content first, then reference: the slot is written (and
//! fsynced) inside the same redb transaction that records it, so a crash
//! before commit leaves only a free slot with garbage in it.
//!
//! All operations take `&self`: redb serialises write transactions and slot
//! allocation happens inside them, so one store can be shared (e.g. in an
//! `Arc`) by the daemon's serving, import and cache paths.
//!
//! **Disk budget (ADR-0012).** Hard tiers (pinned, leased) are bounded by the
//! store limit and never evicted. Elastic tiers (cache, spare) use free space
//! down to the reserve and are evicted (spare first, then cache, least
//! recently used first) when room is needed or other programs fill the disk.
//! Freed slots are reused, and their disk space is returned to the OS by
//! punching holes (Linux `fallocate`, Windows sparse files).

use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod apps;
mod carry;
mod changes;
mod invites;
mod channels;
mod db;
mod holdermap;
mod leases;
mod merge;
mod namespaces;
mod placement;
mod groups;
mod views;
mod wants;
pub use merge::{BatchOutcome, MergeMeta, Swap, BATCH_COMMITS, BATCH_OPS, BATCH_TIME};
pub use leases::{Accept, BlindWants, HeldLease, OwnHead, OwnLease, ProofState, LEASE_CHUNK_ESTIMATE};
pub use apps::App;
pub use invites::MadeInvite;
pub use channels::{Follow, OwnChannel};
pub use changes::CHANGE_LOG_MAX;
pub use db::{parse_value, Term};
pub use holdermap::{HolderMap, Rank as SourceRank, Sighting};
pub use namespaces::WriterHead;
pub use placement::{surplus_holder, HolderStats, HolderView, LinkQuality, StorageNode, SLOW_DEFAULT_RATE, SLOW_RTT_MS, TRIM_MARGIN};
pub use groups::{Bucket, Group, GroupOp, GroupSet};
pub use views::{Anchor, Entry, Filter, Live, Op, Order, OrderKey, Since, ViewSet, Window, OPS_KEPT};
pub use wants::{Hint, PeerId, Want};

use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use vork_core::{ChunkToken, Cid, Store};

/// Slot sizes by the class number stored in the index. The order is fixed
/// for good (stored numbers keep their meaning); new classes are appended.
const SLOT_SIZES: [usize; 10] = [1 << 10, 1 << 11, 1 << 12, 1 << 13, 1 << 14, 1 << 15, 1 << 16, 1 << 17, 1 << 18, 1 << 9];

/// CID → (class index, segment, slot, tier flags)
const INDEX: TableDefinition<&[u8], (u8, u32, u32, u8)> = TableDefinition::new("index");
/// Reusable slots: (class index, segment, slot)
const FREE: TableDefinition<(u8, u32, u32), ()> = TableDefinition::new("free");
/// Next never-used slot number per class index
const NEXT: TableDefinition<u8, u64> = TableDefinition::new("next");
/// Serving index: CID → chunk access token. Only chunks registered here (own
/// writes) are served, to requesters proving the chunk's seed; fetched/cached
/// chunks never are (holder privacy, ADR-0010).
pub(crate) const SERVE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("serve");
/// Published CIDs: served to anyone without proof.
pub(crate) const PUBLISHED: TableDefinition<&[u8], ()> = TableDefinition::new("published");
/// Effective tier → bytes stored in it.
const USAGE: TableDefinition<u8, u64> = TableDefinition::new("usage");
/// CID → last access (ms since epoch), for LRU eviction of elastic tiers.
/// A chunk with no entry counts as accessed at 0.
const ACCESS: TableDefinition<&[u8], u64> = TableDefinition::new("access");
/// The eviction order: (effective tier, last access, CID) → size class, for
/// every cache and spare chunk (hard tiers are never in it). Making room
/// reads it from the front: the chunks it evicts, not the whole index (a
/// phone with 3.7 million chunks took seconds per cached chunk scanning).
/// Kept in step with INDEX and ACCESS in the same transactions.
const EVICT: TableDefinition<(u8, u64, &[u8]), u8> = TableDefinition::new("evict");
/// Store-wide markers. "evict" (1): the eviction order has been built.
const SLAB_META: TableDefinition<&str, u64> = TableDefinition::new("slab_meta");

pub const SLOTS_PER_SEGMENT: u64 = 256;
const GIB: u64 = 1 << 30;

/// Tier flags (ADR-0005, ADR-0012). A chunk may carry several; its effective
/// tier is the most protected one.
pub mod tier {
    /// Own data: never evicted.
    pub const PINNED: u8 = 1;
    /// Fetched for own reading: evictable, never served to others.
    pub const CACHE: u8 = 2;
    /// Held for others under a promise (leases, own-node pool): never evicted.
    pub const SERVING: u8 = 4;
    /// Held for the network without a promise: evicted first.
    pub const SPARE: u8 = 8;
}

/// Sets a chunk's tier flags inside `w`, keeping usage and the eviction
/// order in step. False: no such chunk here.
pub(crate) fn set_tier_in(w: &redb::WriteTransaction, cid: &Cid, tier: u8) -> Result<bool, StoreError> {
    let mut index = w.open_table(INDEX)?;
    let key = cid.as_bytes().as_slice();
    let old = index.get(key)?.map(|g| g.value());
    let Some((c, seg, slot, flags)) = old else { return Ok(false) };
    index.insert(key, (c, seg, slot, tier))?;
    drop(index);
    move_usage(w, Tier::of(flags), Tier::of(tier), SLOT_SIZES[c as usize] as u64)?;
    reorder(w, key, c, Some(flags), Some(tier))?;
    Ok(true)
}

/// Effective tier of a chunk, most protected first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Pinned = 0,
    Leased = 1,
    Cache = 2,
    Spare = 3,
}

impl Tier {
    pub fn of(flags: u8) -> Tier {
        if flags & tier::PINNED != 0 {
            Tier::Pinned
        } else if flags & tier::SERVING != 0 {
            Tier::Leased
        } else if flags & tier::SPARE != 0 && flags & tier::CACHE == 0 {
            Tier::Spare
        } else {
            Tier::Cache
        }
    }

    /// Hard tiers carry a promise and are never evicted.
    pub fn hard(self) -> bool {
        matches!(self, Tier::Pinned | Tier::Leased)
    }
}

/// Bytes stored per effective tier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub pinned: u64,
    pub leased: u64,
    pub cache: u64,
    pub spare: u64,
}

impl Usage {
    pub fn hard(&self) -> u64 {
        self.pinned + self.leased
    }
    pub fn total(&self) -> u64 {
        self.pinned + self.leased + self.cache + self.spare
    }
    pub fn of(&self, t: Tier) -> u64 {
        match t {
            Tier::Pinned => self.pinned,
            Tier::Leased => self.leased,
            Tier::Cache => self.cache,
            Tier::Spare => self.spare,
        }
    }
}

/// The free-space reserve when none is set: 5 % of the volume, at least
/// 1 GiB and at most 50 GiB. (10 % once: a 2 TB disk with 150 GB free
/// then took nothing new at all; at least 5 GiB once: a router with a
/// 7 GiB disk and 3 GiB free offered nothing to anyone.)
pub fn default_reserve(total: u64) -> u64 {
    (total / 20).clamp(GIB, 50 * GIB)
}

/// Disk budget settings (ADR-0012). `None` means the default.
#[derive(Debug, Clone, Default)]
pub struct Budget {
    /// Hard tiers (pinned + leased) may use at most this. Default: 50 % of the volume.
    pub max_store: Option<u64>,
    /// Never take the volume's free space below this. Default: [`default_reserve`].
    pub min_free: Option<u64>,
    /// Cache tier cap. Default: 20 % of the store limit.
    pub cache_max: Option<u64>,
    /// Testing: pretend the volume had this much free space before the store
    /// (available = this − bytes stored), instead of asking the OS.
    pub simulate_free: Option<u64>,
}

/// Resolved limits and the current disk state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub hard_max: u64,
    pub reserve: u64,
    pub cache_max: u64,
    pub disk_total: u64,
    pub disk_available: u64,
}

impl Limits {
    /// Bytes the store may still take from the volume.
    pub fn room(&self) -> u64 {
        self.disk_available.saturating_sub(self.reserve)
    }
}

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Db(Box<redb::Error>),
    NotAClassSize(usize),
    /// Stored or offered bytes don't hash to the CID. Drop and refetch.
    Corrupt(Cid),
    /// The disk budget doesn't allow this write.
    Full(&'static str),
    /// Library `ns`'s merge state entry for record `id` won't decode: the
    /// library needs repair, a rebuild from its chains (ADR-0042).
    Damaged { ns: String, id: vork_core::record::RecordId },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "io: {e}"),
            StoreError::Db(e) => write!(f, "index: {e}"),
            StoreError::NotAClassSize(n) => write!(f, "{n} bytes is not a chunk size class"),
            StoreError::Corrupt(c) => write!(f, "chunk {c} does not match its CID"),
            StoreError::Full(why) => write!(f, "disk budget reached: {why}"),
            StoreError::Damaged { ns, id } => {
                write!(f, "library {ns}'s merge state for record ")?;
                id.iter().try_for_each(|b| write!(f, "{b:02x}"))?;
                write!(f, " is damaged")
            }
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

macro_rules! from_redb {
    ($($t:ty),*) => {$(
        impl From<$t> for StoreError {
            fn from(e: $t) -> Self { StoreError::Db(Box::new(e.into())) }
        }
    )*};
}
from_redb!(redb::Error, redb::DatabaseError, redb::TransactionError, redb::TableError, redb::StorageError, redb::CommitError);

pub struct SlabStore {
    root: PathBuf,
    pub(crate) db: Database,
    sync: bool,
    /// Batches under way (`bulk`): commits meanwhile aren't each forced to
    /// disk; the batch's last one is, which makes the earlier ones durable too.
    bulk: std::sync::atomic::AtomicUsize,
    /// Writes during batches, to make every BULK_DURABLE-th one durable.
    bulk_writes: std::sync::atomic::AtomicUsize,
    /// Write transactions begun (see [`Self::write_transactions`]).
    writes: std::sync::atomic::AtomicU64,
    /// Durable write transactions begun (each ~1 MiB with quick repair).
    durable: std::sync::atomic::AtomicU64,
    /// When bookkeeping (soft) writes next commit durably, in ms since open.
    soft_due_ms: std::sync::atomic::AtomicU64,
    /// Closing: new write transactions are refused ([`Self::set_closing`]).
    closing: std::sync::atomic::AtomicBool,
    opened: std::time::Instant,
    budget: RwLock<Budget>,
    /// Recent accesses not yet written to the ACCESS table.
    touched: Mutex<HashMap<Cid, u64>>,
    /// Last volume sample: (when, total, available, store bytes at that time).
    /// Asking the OS costs ~2 ms on Windows, so it's sampled at most once per
    /// DISK_SAMPLE and adjusted by what the store wrote or freed since.
    disk: Mutex<Option<(Instant, u64, u64, u64)>>,
    /// Segment files kept open, read and written at offsets (no shared cursor),
    /// so a chunk read or written doesn't open its segment each time.
    /// Segments are never deleted, so a kept handle never goes stale.
    segments: Mutex<HashMap<(u8, u32), std::sync::Arc<File>>>,
    /// Chunks whose stored copy failed verification since the store was
    /// opened. Reads treat them as missing; the next insert of good bytes
    /// rewrites the copy in place (an insert of anything else costs no read).
    /// In memory only: after a restart the first failed read finds one again.
    damaged: Mutex<std::collections::HashSet<Cid>>,
    /// Index entries read by eviction (see `eviction_reads`).
    eviction_reads: std::sync::atomic::AtomicU64,
    /// When eviction last rebuilt its order because it found too little in
    /// it (at most hourly: see `evict`).
    rebuilt_at: Mutex<Option<Instant>>,
    /// Write transactions by the line that began them (VORK_DIAG_COMMITS).
    commits: Mutex<HashMap<(&'static str, u32, bool), u64>>,
    /// Counting them: VORK_DIAG_COMMITS set, or a file `diag-commits` in the store.
    diag: bool,
}

const DISK_SAMPLE: Duration = Duration::from_secs(1);

/// Segment files kept open at most; past this the set is emptied and
/// refilled. Small: a process may have few descriptors (Haiku's default is
/// far below Linux's 1024), and the store shares them with sockets, the
/// index, and the OS's own (getrandom opens /dev/urandom on some systems).
#[cfg(target_os = "haiku")]
const OPEN_SEGMENTS: usize = 16;
#[cfg(not(target_os = "haiku"))]
const OPEN_SEGMENTS: usize = 64;

/// Reads `buf.len()` bytes at `offset`, without moving any cursor.
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = f.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
}

/// Writes all of `bytes` at `offset`, without moving any cursor.
fn write_at(f: &File, bytes: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.write_all_at(bytes, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < bytes.len() {
            let n = f.seek_write(&bytes[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            done += n;
        }
        Ok(())
    }
}

/// In a batch, one write in this many is durable (see `SlabStore::write`).
const BULK_DURABLE: usize = 256;

/// Bookkeeping writes ([`SlabStore::write_soft`]) are durable at most this
/// often (ms).
pub const SOFT_DURABLE_MS: u64 = 30_000;

/// The index's page cache by default. redb's own default is 1 GiB, which a
/// growing store fills: a daemon on a 1 GB Raspberry Pi would end up killed
/// for memory. The index stays on disk; this only bounds what's kept in RAM.
pub const DEFAULT_DB_CACHE: usize = 64 << 20;

/// Every write transaction of the index. Each keeps redb's quick-repair
/// state (its free-page list, by a two-phase commit), so after a crash or a
/// power cut the index opens at once instead of being checked page by page:
/// 64 s for a 21 GB index on cafa, 7 minutes for its real 17 GB one, 0.3 s
/// with this. A commit that skipped it would bring the full check back, so
/// none goes around this. Costs a single small write about 5 ms more (PC).
fn begin_write(db: &Database) -> Result<redb::WriteTransaction, redb::TransactionError> {
    let mut w = db.begin_write()?;
    w.set_quick_repair(true);
    Ok(w)
}

impl SlabStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_cache(root, DEFAULT_DB_CACHE)
    }

    /// Opens with an index page cache of `cache_bytes`.
    pub fn open_with_cache(root: impl AsRef<Path>, cache_bytes: usize) -> Result<Self, StoreError> {
        Self::open_reporting(root, cache_bytes, |_| {})
    }

    /// Like [`open_with_cache`](Self::open_with_cache), calling `repairing`
    /// with the progress (0.0 to 1.0) while an index left by an unclean stop
    /// is checked and repaired: that can take minutes on a large store.
    pub fn open_reporting(root: impl AsRef<Path>, cache_bytes: usize, repairing: impl Fn(f64) + 'static) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("slabs"))?;
        let db = redb::Builder::new()
            .set_cache_size(cache_bytes)
            .set_repair_callback(move |s| repairing(s.progress()))
            .create(root.join("index.redb"))?;
        Self::with_db(root, db)
    }

    /// A store whose index lives in memory only, its slabs under `root` (a
    /// RAM folder): a storage-less node's (ADR-0031). Gone when it's closed.
    pub fn open_in_memory(root: impl AsRef<Path>, cache_bytes: usize) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("slabs"))?;
        let db = redb::Builder::new().set_cache_size(cache_bytes).create_with_backend(redb::backends::InMemoryBackend::new())?;
        Self::with_db(root, db)
    }

    fn with_db(root: PathBuf, db: Database) -> Result<Self, StoreError> {
        let w = begin_write(&db)?;
        w.open_table(INDEX)?;
        w.open_table(FREE)?;
        w.open_table(NEXT)?;
        w.open_table(SERVE)?;
        w.open_table(PUBLISHED)?;
        w.open_table(USAGE)?;
        w.open_table(ACCESS)?;
        w.open_table(EVICT)?;
        w.open_table(SLAB_META)?;
        wants::open_tables(&w)?;
        leases::open_tables(&w)?;
        placement::open_tables(&w)?;
        channels::open_tables(&w)?;
        db::open_tables(&w)?;
        changes::open_tables(&w)?;
        merge::open_tables(&w)?;
        namespaces::open_tables(&w)?;
        apps::open_tables(&w)?;
        invites::open_tables(&w)?;
        w.commit()?;
        build_eviction_order(&db, false)?;
        let diag = diag_commits() || root.join("diag-commits").exists();
        Ok(SlabStore {
            root,
            db,
            sync: true,
            bulk: std::sync::atomic::AtomicUsize::new(0),
            bulk_writes: std::sync::atomic::AtomicUsize::new(0),
            writes: std::sync::atomic::AtomicU64::new(0),
            durable: std::sync::atomic::AtomicU64::new(0),
            soft_due_ms: std::sync::atomic::AtomicU64::new(0),
            closing: std::sync::atomic::AtomicBool::new(false),
            opened: std::time::Instant::now(),
            budget: RwLock::new(Budget::default()),
            touched: Mutex::new(HashMap::new()),
            disk: Mutex::new(None),
            segments: Mutex::new(HashMap::new()),
            damaged: Mutex::new(std::collections::HashSet::new()),
            eviction_reads: std::sync::atomic::AtomicU64::new(0),
            rebuilt_at: Mutex::new(None),
            commits: Mutex::new(HashMap::new()),
            diag,
        })
    }

    /// The segment's file, open for reading and writing (created if missing).
    fn segment(&self, class: u8, seg: u32) -> io::Result<std::sync::Arc<File>> {
        if let Some(f) = self.segments.lock().unwrap().get(&(class, seg)) {
            return Ok(f.clone());
        }
        let path = self.segment_path(class, seg);
        fs::create_dir_all(path.parent().expect("segment has a parent dir"))?;
        let open = || OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path);
        // Out of descriptors (or anything else): let the kept ones go, try once more.
        let f = match open() {
            Ok(f) => f,
            Err(_) => {
                self.segments.lock().unwrap().clear();
                open()?
            }
        };
        let f = std::sync::Arc::new(f);
        let mut open = self.segments.lock().unwrap();
        if open.len() >= OPEN_SEGMENTS {
            open.clear();
        }
        Ok(open.entry((class, seg)).or_insert(f).clone())
    }

    /// fsync each pinned slot (default on). Cache and serving tiers are never
    /// fsynced, since they can be refetched. Off only for tests and benchmarks.
    pub fn set_sync(&mut self, on: bool) {
        self.sync = on;
    }

    /// A write transaction: durable, unless a batch is under way (see `bulk`).
    /// With VORK_DIAG_COMMITS set, counted by the line that asked for it
    /// ([`Self::take_commit_counts`]).
    #[track_caller]
    pub(crate) fn write(&self) -> Result<redb::WriteTransaction, redb::TransactionError> {
        let (w, durable) = self.write_reporting()?;
        self.count_commit(durable);
        Ok(w)
    }

    /// A write that is never durable (chunks that can be fetched again,
    /// access times): ~34 KiB, no fsync.
    #[track_caller]
    pub(crate) fn write_light(&self) -> Result<redb::WriteTransaction, redb::TransactionError> {
        let (mut w, durable) = self.write_reporting()?;
        if durable {
            w.set_durability(redb::Durability::None);
            self.durable.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.count_commit(false);
        Ok(w)
    }

    /// Counts a write transaction by the line that asked for it (diagnostics).
    #[track_caller]
    fn count_commit(&self, durable: bool) {
        if self.diag {
            let at = std::panic::Location::caller();
            *self.commits.lock().unwrap().entry((at.file(), at.line(), durable)).or_insert(0) += 1;
        }
    }

    /// [`Self::write`], and whether the transaction is durable.
    fn write_reporting(&self) -> Result<(redb::WriteTransaction, bool), redb::TransactionError> {
        if self.closing.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(redb::TransactionError::Storage(redb::StorageError::Io(io::Error::other("the store is closing"))));
        }
        let mut w = begin_write(&self.db)?;
        self.writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Pages freed by non-durable commits are reused only after a durable
        // one: every BULK_DURABLE-th write is durable, or a batch of 95,000
        // forgets grew the index from 1 to 8 GB.
        if self.bulk.load(std::sync::atomic::Ordering::Relaxed) > 0 && self.bulk_writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % BULK_DURABLE != BULK_DURABLE - 1 {
            w.set_durability(redb::Durability::None);
            Ok((w, false))
        } else {
            self.durable.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok((w, true))
        }
    }

    /// Closing (`on`): new write transactions are refused, so work still
    /// running (whatever loop of store work it's in) ends at its next write,
    /// each one a transaction of its own, and the store can close cleanly.
    /// Off again for the close's own last write.
    pub fn set_closing(&self, on: bool) {
        self.closing.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many write transactions this store has begun for its callers
    /// (redb has one writer at a time: tests check that long work holds it
    /// in bounded steps, or not at all).
    #[doc(hidden)]
    pub fn write_transactions(&self) -> u64 {
        self.writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many of those were durable (each about 1 MiB with quick repair).
    #[doc(hidden)]
    pub fn durable_write_transactions(&self) -> u64 {
        self.durable.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A write of bookkeeping that may be lost in a crash (when a node was
    /// heard, how a link performs): durable at most every
    /// [`SOFT_DURABLE_MS`], since a durable commit writes ~1 MiB and an idle
    /// node makes several of these a second. Pages freed by non-durable
    /// commits are reused only after a durable one, hence not never. redb
    /// keeps non-durable commits when the store closes cleanly; a crash
    /// loses at most the last half minute of them.
    #[track_caller]
    pub(crate) fn write_soft(&self) -> Result<redb::WriteTransaction, redb::TransactionError> {
        use std::sync::atomic::Ordering::Relaxed;
        let (mut w, mut durable) = self.write_reporting()?;
        let now = self.opened.elapsed().as_millis() as u64;
        let due = self.soft_due_ms.load(Relaxed);
        if durable && (now < due || self.soft_due_ms.compare_exchange(due, now + SOFT_DURABLE_MS, Relaxed, Relaxed).is_err()) {
            w.set_durability(redb::Durability::None);
            self.durable.fetch_sub(1, Relaxed);
            durable = false;
        }
        self.count_commit(durable);
        Ok(w)
    }

    /// Whether write transactions are counted (see [`Self::take_commit_counts`]).
    pub fn diag_commits(&self) -> bool {
        self.diag
    }

    /// Write transactions begun since the last call, by the line that asked
    /// for them, most first (empty unless VORK_DIAG_COMMITS is set or the
    /// store has a file `diag-commits`). Each
    /// durable one writes about 1 MiB with quick repair: diagnostics for
    /// what keeps an idle node writing.
    pub fn take_commit_counts(&self) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = std::mem::take(&mut *self.commits.lock().unwrap())
            .into_iter()
            .map(|((f, l, d), n)| (format!("{f}:{l}{}", if d { " durable" } else { "" }), n))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v
    }

    /// How many index entries eviction has read (tests: making room must
    /// not read the whole index).
    #[doc(hidden)]
    pub fn eviction_reads(&self) -> u64 {
        self.eviction_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Testing: whether the eviction order holds exactly the cache and spare
    /// chunks of the index, each at its access time and class.
    #[doc(hidden)]
    pub fn eviction_order_in_step(&self) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        let index = r.open_table(INDEX)?;
        let access = r.open_table(ACCESS)?;
        let mut want = std::collections::BTreeSet::new();
        for e in index.iter()? {
            let (k, v) = e?;
            let (class, _, _, flags) = v.value();
            let t = Tier::of(flags);
            if !t.hard() {
                let at = access.get(k.value())?.map(|g| g.value()).unwrap_or(0);
                want.insert((t as u8, at, k.value().to_vec(), class));
            }
        }
        let mut have = std::collections::BTreeSet::new();
        for e in r.open_table(EVICT)?.iter()? {
            let (k, v) = e?;
            let (t, at, key) = k.value();
            have.insert((t, at, key.to_vec(), v.value()));
        }
        Ok(want == have)
    }

    /// Testing: forgets the eviction order, as a store from before it had none.
    #[doc(hidden)]
    pub fn drop_eviction_order(&self) -> Result<(), StoreError> {
        let w = self.write()?;
        w.delete_table(EVICT)?;
        w.open_table(EVICT)?;
        w.open_table(SLAB_META)?.remove("evict")?;
        w.commit()?;
        Ok(())
    }

    /// Runs `f`, a batch of many small writes (forgetting thousands of files),
    /// without forcing each commit to disk, then commits durably once: a crash
    /// in between loses the batch (repeating it finishes it), never corrupts.
    pub fn bulk<T>(&self, f: impl FnOnce() -> T) -> Result<T, StoreError> {
        self.bulk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let out = f();
        if self.bulk.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            let w = begin_write(&self.db)?;
            w.commit()?;
        }
        Ok(out)
    }

    /// Gives the index file's free space back to the system (redb compaction).
    /// Needs the store to itself: call it before anything else uses it.
    pub fn compact(&mut self) -> Result<bool, StoreError> {
        self.db.compact().map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))
    }

    /// The directory the store lives in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn set_budget(&self, budget: Budget) {
        *self.budget.write().unwrap() = budget;
    }

    /// Stores a chunk. Returns false if it was already present (its tier
    /// flags are merged; a stored copy found damaged is rewritten in place
    /// with these good bytes). Rejects bytes that don't match the CID, and
    /// writes the disk budget doesn't allow (after evicting what it may).
    pub fn insert(&self, cid: &Cid, ciphertext: &[u8], tier: u8) -> Result<bool, StoreError> {
        let class = class_index(ciphertext.len())?;
        if !cid.verify(ciphertext) {
            return Err(StoreError::Corrupt(*cid));
        }
        let key = cid.as_bytes().as_slice();
        let t = Tier::of(tier);

        if let Some((c, seg, slot, flags)) = self.lookup(cid)? {
            if self.is_damaged(cid) {
                self.replace_damaged(cid, ciphertext)?;
            }
            // Already stored: merge flags, moving its bytes between tiers if needed.
            if flags | tier != flags {
                let w = self.write()?;
                {
                    w.open_table(INDEX)?.insert(key, (c, seg, slot, flags | tier))?;
                    move_usage(&w, Tier::of(flags), Tier::of(flags | tier), SLOT_SIZES[c as usize] as u64)?;
                    reorder(&w, key, c, Some(flags), Some(flags | tier))?;
                }
                w.commit()?;
            }
            if !Tier::of(flags | tier).hard() {
                self.touch(cid);
            }
            return Ok(false);
        }

        self.admit(t, class, ciphertext.len() as u64)?;

        // Only pinned data (own writes) must survive a crash; cached and served
        // chunks can be fetched again, so they skip fsync of both slot and index.
        let durable = self.sync && tier & tier::PINNED != 0;
        let w = if durable { self.write()? } else { self.write_light()? };
        {
            let (seg, slot) = allocate(&w, class)?;
            self.write_slot(class, seg, slot, ciphertext, durable)?;
            w.open_table(INDEX)?.insert(key, (class, seg, slot, tier))?;
            add_usage(&w, t, ciphertext.len() as i64)?;
            enter(&w, key, class, t, now_ms())?;
        }
        w.commit()?;
        if !t.hard() {
            self.touch(cid);
        }
        Ok(true)
    }

    /// Stores many chunks at once: slots written, each touched segment file
    /// synced once, then one index transaction (content before reference, as
    /// in [`SlabStore::insert`]). One at a time, a pinned chunk cost two syncs:
    /// a 2 GiB put took 22 minutes. Returns which were new.
    pub fn insert_batch(&self, items: &[(Cid, Vec<u8>)], tier: u8) -> Result<Vec<bool>, StoreError> {
        let t = Tier::of(tier);
        let mut out = vec![false; items.len()];
        let mut new: Vec<(usize, u8)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (i, (cid, ct)) in items.iter().enumerate() {
            let class = class_index(ct.len())?;
            if !cid.verify(ct) {
                return Err(StoreError::Corrupt(*cid));
            }
            if !seen.insert(*cid) {
                continue; // twice in one batch
            }
            if self.lookup(cid)?.is_some() {
                self.insert(cid, ct, tier)?; // merges flags; not new
                continue;
            }
            self.admit(t, class, ct.len() as u64)?;
            new.push((i, class));
        }
        if new.is_empty() {
            return Ok(out);
        }
        let durable = self.sync && tier & tier::PINNED != 0;
        let w = if durable { self.write()? } else { self.write_light()? };
        let mut touched = std::collections::BTreeSet::new();
        let now = now_ms();
        {
            for &(i, class) in &new {
                let (cid, ct) = &items[i];
                let (seg, slot) = allocate(&w, class)?;
                self.write_slot(class, seg, slot, ct, false)?;
                touched.insert((class, seg));
                w.open_table(INDEX)?.insert(cid.as_bytes().as_slice(), (class, seg, slot, tier))?;
                add_usage(&w, t, ct.len() as i64)?;
                enter(&w, cid.as_bytes().as_slice(), class, t, now)?;
                out[i] = true;
            }
        }
        if durable {
            for (class, seg) in &touched {
                self.segment(*class, *seg)?.sync_data()?;
            }
        }
        w.commit()?;
        if !t.hard() {
            for &(i, _) in &new {
                self.touch(&items[i].0);
            }
        }
        Ok(out)
    }

    /// Reads and verifies a chunk. A stored copy that fails verification
    /// counts as missing (`Ok(None)`): whoever wanted it fetches it again, and
    /// the next insert of good bytes replaces it ([`Self::is_damaged`]). The
    /// entry itself stays (flags, promises) until then.
    pub fn fetch(&self, cid: &Cid) -> Result<Option<Vec<u8>>, StoreError> {
        let Some((class, seg, slot, flags)) = self.lookup(cid)? else {
            return Ok(None);
        };
        let size = SLOT_SIZES[class as usize];
        let mut buf = vec![0u8; size];
        read_at(&*self.segment(class, seg)?, &mut buf, slot as u64 * size as u64)?;
        if !cid.verify(&buf) {
            if self.damaged.lock().unwrap().insert(*cid) {
                eprintln!("chunk {cid}: stored copy damaged; fetching it again");
            }
            return Ok(None);
        }
        if !Tier::of(flags).hard() {
            self.touch(cid);
        }
        Ok(Some(buf))
    }

    /// Whether the stored copy of `cid` was found damaged (by a read since
    /// the store was opened) and hasn't been replaced yet. Such a chunk is
    /// not held, as far as anyone asking is concerned.
    pub fn is_damaged(&self, cid: &Cid) -> bool {
        let damaged = self.damaged.lock().unwrap();
        !damaged.is_empty() && damaged.contains(cid)
    }

    /// Writes good bytes over a copy found damaged. Same CID, same size
    /// class: they go into the same slot, so the entry (tier flags, usage,
    /// promises) stays as it is. Inside a write transaction, so the slot
    /// can't be freed and reused by another chunk meanwhile (eviction).
    fn replace_damaged(&self, cid: &Cid, ciphertext: &[u8]) -> Result<(), StoreError> {
        let mut w = self.write()?;
        let entry = w.open_table(INDEX)?.get(cid.as_bytes().as_slice())?.map(|g| g.value());
        let Some((class, seg, slot, flags)) = entry else {
            self.damaged.lock().unwrap().remove(cid);
            return Ok(()); // removed meanwhile: nothing to replace
        };
        let durable = self.sync && flags & tier::PINNED != 0;
        if !durable {
            w.set_durability(redb::Durability::None);
        }
        self.write_slot(class, seg, slot, ciphertext, durable)?;
        w.commit()?;
        if self.damaged.lock().unwrap().remove(cid) {
            eprintln!("chunk {cid}: damaged copy replaced");
        }
        Ok(())
    }

    /// Removes a chunk, frees its slot for reuse and returns its disk space to the OS.
    pub fn remove(&self, cid: &Cid) -> Result<bool, StoreError> {
        let removed = self.remove_many(&[*cid])?;
        Ok(removed > 0)
    }

    /// Bytes a chunk takes here (its slot), if it's here.
    pub fn chunk_bytes(&self, cid: &Cid) -> Result<Option<u64>, StoreError> {
        Ok(self.lookup(cid)?.map(|v| SLOT_SIZES[v.0 as usize] as u64))
    }

    pub fn tier(&self, cid: &Cid) -> Result<Option<u8>, StoreError> {
        Ok(self.lookup(cid)?.map(|v| v.3))
    }

    /// Replaces a chunk's tier flags. Moving between tiers copies no bytes.
    pub fn set_tier(&self, cid: &Cid, tier: u8) -> Result<bool, StoreError> {
        let w = self.write()?;
        let found = set_tier_in(&w, cid, tier)?;
        w.commit()?;
        Ok(found)
    }

    /// Bytes stored per effective tier.
    pub fn usage(&self) -> Result<Usage, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(USAGE)?;
        let get = |k: Tier| -> Result<u64, StoreError> { Ok(t.get(k as u8)?.map(|g| g.value()).unwrap_or(0)) };
        Ok(Usage { pinned: get(Tier::Pinned)?, leased: get(Tier::Leased)?, cache: get(Tier::Cache)?, spare: get(Tier::Spare)? })
    }

    /// The budget resolved against the volume the store lives on.
    pub fn limits(&self) -> Result<Limits, StoreError> {
        let usage = self.usage()?;
        self.limits_for(&usage)
    }

    fn limits_for(&self, usage: &Usage) -> Result<Limits, StoreError> {
        let b = self.budget.read().unwrap().clone();
        let (total, available) = match b.simulate_free {
            Some(free) => (free.max(1), free.saturating_sub(usage.total())),
            None => self.disk_sample(usage.total())?,
        };
        let hard_max = b.max_store.unwrap_or(total / 2);
        Ok(Limits {
            hard_max,
            reserve: b.min_free.unwrap_or(default_reserve(total)),
            cache_max: b.cache_max.unwrap_or(hard_max / 5),
            disk_total: total,
            disk_available: available,
        })
    }

    /// Volume (total, available), sampled at most once per DISK_SAMPLE and
    /// adjusted by the store's own growth or shrinkage since the sample.
    fn disk_sample(&self, store_bytes: u64) -> Result<(u64, u64), StoreError> {
        let mut disk = self.disk.lock().unwrap();
        match *disk {
            Some((at, total, avail, at_bytes)) if at.elapsed() < DISK_SAMPLE => {
                let avail = if store_bytes >= at_bytes {
                    avail.saturating_sub(store_bytes - at_bytes)
                } else {
                    avail + (at_bytes - store_bytes)
                };
                Ok((total, avail))
            }
            _ => {
                let (total, avail) = (fs4::total_space(&self.root)?, fs4::available_space(&self.root)?);
                *disk = Some((Instant::now(), total, avail, store_bytes));
                Ok((total, avail))
            }
        }
    }

    /// Brings the store back within budget: trims the cache to its cap and, if
    /// other programs took the volume below the reserve, evicts spare and then
    /// cache. Never touches hard tiers. Returns the bytes freed.
    pub fn enforce(&self) -> Result<u64, StoreError> {
        self.flush_access()?;
        let usage = self.usage()?;
        let lim = self.limits_for(&usage)?;
        let mut freed = 0;
        if usage.cache > lim.cache_max {
            freed += self.evict(&[Tier::Cache], usage.cache - lim.cache_max)?;
        }
        let lim = self.limits()?;
        if lim.disk_available < lim.reserve {
            freed += self.evict(&[Tier::Spare, Tier::Cache], lim.reserve - lim.disk_available)?;
        }
        Ok(freed)
    }

    /// Writes recent accesses to the index (non-durable: losing them only
    /// makes LRU slightly less accurate).
    pub fn flush_access(&self) -> Result<(), StoreError> {
        let touched = std::mem::take(&mut *self.touched.lock().unwrap());
        if touched.is_empty() {
            return Ok(());
        }
        let w = self.write_light()?;
        {
            let index = w.open_table(INDEX)?;
            let mut access = w.open_table(ACCESS)?;
            let mut evict = w.open_table(EVICT)?;
            for (cid, at) in touched {
                let key = cid.as_bytes().as_slice();
                let Some((class, _, _, flags)) = index.get(key)?.map(|g| g.value()) else { continue };
                let old = access.insert(key, at)?.map(|g| g.value()).unwrap_or(0);
                let t = Tier::of(flags);
                if !t.hard() {
                    evict.remove((t as u8, old, key))?;
                    evict.insert((t as u8, at, key), class)?;
                }
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Serves these chunks to anyone proving their seed (own writes).
    pub fn register_serving(&self, chunks: &[(Cid, ChunkToken)]) -> Result<(), StoreError> {
        // Most calls re-register what's served already: no commit for those.
        let fresh: Vec<&(Cid, ChunkToken)> = {
            let r = self.db.begin_read()?;
            let serve = r.open_table(SERVE)?;
            let mut fresh = Vec::new();
            for c in chunks {
                if serve.get(c.0.as_bytes().as_slice())?.is_none_or(|v| v.value() != c.1.0.as_slice()) {
                    fresh.push(c);
                }
            }
            fresh
        };
        if fresh.is_empty() {
            return Ok(());
        }
        let w = self.write()?;
        {
            let mut serve = w.open_table(SERVE)?;
            for (cid, token) in fresh {
                serve.insert(cid.as_bytes().as_slice(), token.0.as_slice())?;
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Serves `cids` to anyone, without proof (deliberate publishing, like a micron page).
    pub fn publish(&self, cids: &[Cid]) -> Result<(), StoreError> {
        let w = self.write()?;
        {
            let mut published = w.open_table(PUBLISHED)?;
            for cid in cids {
                published.insert(cid.as_bytes().as_slice(), ())?;
            }
        }
        w.commit()?;
        Ok(())
    }

    /// The access token under which `cid` is served, if it is.
    pub fn serving_token(&self, cid: &Cid) -> Result<Option<ChunkToken>, StoreError> {
        let r = self.db.begin_read()?;
        let serve = r.open_table(SERVE)?;
        Ok(serve.get(cid.as_bytes().as_slice())?.and_then(|g| g.value().try_into().ok()).map(ChunkToken))
    }

    /// For each CID: its access token (if served) and whether it's published,
    /// in one read transaction (the serving hot path).
    pub fn serving_info(&self, cids: &[Cid]) -> Result<Vec<(Option<ChunkToken>, bool)>, StoreError> {
        let r = self.db.begin_read()?;
        let serve = r.open_table(SERVE)?;
        let published = r.open_table(PUBLISHED)?;
        cids.iter()
            .map(|c| {
                let key = c.as_bytes().as_slice();
                let token = serve.get(key)?.and_then(|g| g.value().try_into().ok()).map(ChunkToken);
                Ok((token, published.get(key)?.is_some()))
            })
            .collect()
    }

    pub fn is_published(&self, cid: &Cid) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(PUBLISHED)?.get(cid.as_bytes().as_slice())?.is_some())
    }

    pub fn len(&self) -> Result<u64, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(INDEX)?.len()?)
    }

    pub fn is_empty(&self) -> Result<bool, StoreError> {
        Ok(self.len()? == 0)
    }

    // ---------------------------------------------------------------- budget

    /// Makes room for a new chunk of `bytes` in tier `t`, evicting what the
    /// tier may displace; fails if the budget still doesn't allow it.
    fn admit(&self, t: Tier, class: u8, bytes: u64) -> Result<(), StoreError> {
        let usage = self.usage()?;
        let lim = self.limits_for(&usage)?;
        // This node's own data is limited by itself, not by others' copies
        // held here: a node over its limit with promised data still writes
        // its own (the free-space reserve below still holds), and sheds
        // promised data by refusing renewals (vorkd).
        let hard_now = if t == Tier::Pinned { usage.pinned } else { usage.hard() };
        if t.hard() && hard_now + bytes > lim.hard_max {
            return Err(StoreError::Full("store limit for own and promised data"));
        }
        if t == Tier::Cache && usage.cache + bytes > lim.cache_max {
            self.flush_access()?;
            self.evict(&[Tier::Cache], usage.cache + bytes - lim.cache_max)?;
        }
        if self.has_free_slot(class)? {
            return Ok(()); // reuses a freed slot of this class: no new disk needed
        }
        let room = self.limits()?.room();
        if room >= bytes {
            return Ok(());
        }
        // Spare yields to everything; cache and hard tiers may displace spare,
        // then cache. This node's own data comes first: it displaces others'
        // copies too, last (their owners find them gone at the next proof
        // and place them elsewhere).
        let order: &[Tier] = match t {
            Tier::Spare => &[Tier::Spare],
            Tier::Pinned => &[Tier::Spare, Tier::Cache, Tier::Leased],
            _ => &[Tier::Spare, Tier::Cache],
        };
        self.flush_access()?;
        self.evict(order, bytes - room)?;
        if self.has_free_slot(class)? || self.limits()?.room() >= bytes {
            Ok(())
        } else {
            Err(StoreError::Full("free-space reserve reached and nothing evictable left"))
        }
    }

    /// Evicts chunks of the given tiers (in that order; within a tier, least
    /// recently used first) until `bytes` are freed. Returns the bytes freed.
    /// Cache and spare come from the eviction order, read from the front;
    /// promised copies (Leased: only own data displaces them, when the disk
    /// is short) from a scan of the index, as they aren't in it.
    fn evict(&self, order: &[Tier], bytes: u64) -> Result<u64, StoreError> {
        let (mut freed, short) = self.evict_ordered(order, bytes)?;
        // Less in the order than usage says these tiers hold: it went out of
        // step (a store an older vorkd wrote to). Rebuilt, at most hourly.
        if short && freed < bytes && self.rebuild_due()? {
            build_eviction_order(&self.db, true)?;
            freed += self.evict_ordered(order, bytes - freed)?.0;
        }
        if freed < bytes && order.contains(&Tier::Leased) {
            freed += self.evict_scanning(Tier::Leased, bytes - freed)?;
        }
        Ok(freed)
    }

    /// Evicts from the eviction order. Also says whether it ran out while
    /// usage counts more bytes in those tiers than it found.
    fn evict_ordered(&self, order: &[Tier], bytes: u64) -> Result<(u64, bool), StoreError> {
        let mut victims = Vec::new();
        let mut stale = Vec::new();
        let mut freed = 0;
        let mut found = 0;
        {
            let r = self.db.begin_read()?;
            let evict = r.open_table(EVICT)?;
            let index = r.open_table(INDEX)?;
            'tiers: for &t in order.iter().filter(|t| !t.hard()) {
                let tier = t as u8;
                for e in evict.range((tier, 0u64, &[][..])..(tier + 1, 0u64, &[][..]))? {
                    if freed >= bytes {
                        break 'tiers;
                    }
                    self.eviction_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let (k, _) = e?;
                    let (_, at, key) = k.value();
                    let current = index.get(key)?.map(|g| g.value());
                    match current {
                        Some((class, _, _, flags)) if Tier::of(flags) == t => {
                            let cid = Cid::from_bytes(key.try_into().expect("eviction keys are CIDs")).expect("CID version");
                            victims.push(cid);
                            let size = SLOT_SIZES[class as usize] as u64;
                            freed += size;
                            found += size;
                        }
                        _ => stale.push((tier, at, key.to_vec())),
                    }
                }
            }
        }
        if !stale.is_empty() {
            let w = self.write_light()?;
            {
                let mut evict = w.open_table(EVICT)?;
                for (t, at, key) in &stale {
                    evict.remove((*t, *at, key.as_slice()))?;
                }
            }
            w.commit()?;
        }
        let elastic: Vec<Tier> = order.iter().copied().filter(|t| !t.hard()).collect();
        // Light: only refetchable copies go. Lost in a crash, an entry whose
        // slot was punched or reused reads as damaged and is fetched again;
        // a later durable commit keeps it with whatever reused the slot.
        self.remove_where(&victims, |t| elastic.contains(&t), true)?;
        let held = {
            let u = self.usage()?;
            elastic.iter().map(|&t| u.of(t)).sum::<u64>()
        };
        Ok((freed, freed < bytes && found < held))
    }

    /// Whether eviction may rebuild its order now (at most once an hour).
    fn rebuild_due(&self) -> Result<bool, StoreError> {
        let mut at = self.rebuilt_at.lock().unwrap();
        if at.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3600)) {
            return Ok(false);
        }
        *at = Some(Instant::now());
        Ok(true)
    }

    /// Evicts least recently used chunks of a hard tier by scanning the index
    /// (rare: own data displacing others' copies on a short disk).
    fn evict_scanning(&self, t: Tier, bytes: u64) -> Result<u64, StoreError> {
        let mut candidates = Vec::new();
        {
            let r = self.db.begin_read()?;
            let index = r.open_table(INDEX)?;
            let access = r.open_table(ACCESS)?;
            for entry in index.iter()? {
                self.eviction_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (k, v) = entry?;
                let (class, _, _, flags) = v.value();
                if Tier::of(flags) != t {
                    continue;
                }
                let cid = Cid::from_bytes(k.value().try_into().expect("index keys are CIDs")).expect("CID version");
                let at = access.get(k.value())?.map(|g| g.value()).unwrap_or(0);
                candidates.push((at, cid, SLOT_SIZES[class as usize] as u64));
            }
        }
        candidates.sort_by_key(|c| c.0);
        let mut victims = Vec::new();
        let mut freed = 0;
        for (_, cid, size) in candidates {
            if freed >= bytes {
                break;
            }
            victims.push(cid);
            freed += size;
        }
        self.remove_where(&victims, |now| now == t, false)?;
        Ok(freed)
    }

    fn remove_many(&self, cids: &[Cid]) -> Result<u64, StoreError> {
        self.remove_where(cids, |_| true, false)
    }

    /// Removes those of `cids` whose current tier `removable` accepts, checked
    /// in the removing transaction (eviction: a chunk pinned since it was
    /// picked stays). Returns how many were removed. `light`: not durable
    /// (only elastic tiers may be removed so).
    fn remove_where(&self, cids: &[Cid], removable: impl Fn(Tier) -> bool, light: bool) -> Result<u64, StoreError> {
        if cids.is_empty() {
            return Ok(0);
        }
        let mut holes = Vec::new();
        let w = if light { self.write_light()? } else { self.write()? };
        {
            let mut index = w.open_table(INDEX)?;
            let mut free = w.open_table(FREE)?;
            let mut access = w.open_table(ACCESS)?;
            let mut evict = w.open_table(EVICT)?;
            for cid in cids {
                let key = cid.as_bytes().as_slice();
                let Some((class, seg, slot, flags)) = index.get(key)?.map(|g| g.value()) else { continue };
                let t = Tier::of(flags);
                if !removable(t) {
                    continue;
                }
                index.remove(key)?;
                free.insert((class, seg, slot), ())?;
                let at = access.remove(key)?.map(|g| g.value()).unwrap_or(0);
                if !t.hard() {
                    evict.remove((t as u8, at, key))?;
                }
                holes.push((class, seg, slot, t));
            }
        }
        for &(class, _, _, t) in &holes {
            add_usage(&w, t, -(SLOT_SIZES[class as usize] as i64))?;
        }
        // Punch while this write transaction is still open: once it commits,
        // another writer may allocate a freed slot and fill it, and a punch
        // after that zeroed the new chunk (held chunks read back damaged).
        // A commit that fails or is lost leaves a removed-but-indexed chunk
        // zeroed: it reads as damaged and is fetched again.
        for (class, seg, slot, _) in &holes {
            let size = SLOT_SIZES[*class as usize] as u64;
            // Best effort: a failed punch only means the OS keeps the bytes until reuse.
            let _ = punch_hole(&self.segment_path(*class, *seg), *slot as u64 * size, size);
        }
        w.commit()?;
        let mut touched = self.touched.lock().unwrap();
        for cid in cids {
            touched.remove(cid);
        }
        drop(touched);
        let mut damaged = self.damaged.lock().unwrap();
        if !damaged.is_empty() {
            for cid in cids {
                damaged.remove(cid); // its slot is free now: nothing left to replace
            }
        }
        drop(damaged);
        Ok(holes.len() as u64)
    }

    fn has_free_slot(&self, class: u8) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        let free = r.open_table(FREE)?;
        Ok(free.range((class, 0u32, 0u32)..=(class, u32::MAX, u32::MAX))?.next().is_some())
    }

    fn touch(&self, cid: &Cid) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        self.touched.lock().unwrap().insert(*cid, now);
    }

    fn lookup(&self, cid: &Cid) -> Result<Option<(u8, u32, u32, u8)>, StoreError> {
        let r = self.db.begin_read()?;
        let index = r.open_table(INDEX)?;
        Ok(index.get(cid.as_bytes().as_slice())?.map(|g| g.value()))
    }

    fn segment_path(&self, class: u8, seg: u32) -> PathBuf {
        self.root
            .join("slabs")
            .join(match SLOT_SIZES[class as usize] {
                s if s >= 1024 => format!("c{}k", s / 1024),
                s => format!("c{s}b"),
            })
            .join(format!("seg-{seg:06}"))
    }

    fn write_slot(&self, class: u8, seg: u32, slot: u32, bytes: &[u8], durable: bool) -> Result<(), StoreError> {
        let f = self.segment(class, seg)?;
        write_at(&f, bytes, slot as u64 * bytes.len() as u64)?;
        if durable {
            f.sync_data()?;
        }
        Ok(())
    }
}

impl Store for SlabStore {
    type Error = StoreError;

    /// Own writes land in the pinned tier (ADR-0005).
    fn put(&mut self, cid: Cid, ciphertext: Vec<u8>) -> Result<(), StoreError> {
        self.insert(&cid, &ciphertext, tier::PINNED).map(|_| ())
    }

    fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, StoreError> {
        self.fetch(cid)
    }
}

fn add_usage(w: &redb::WriteTransaction, t: Tier, delta: i64) -> Result<(), StoreError> {
    let mut usage = w.open_table(USAGE)?;
    let cur = usage.get(t as u8)?.map(|g| g.value()).unwrap_or(0);
    usage.insert(t as u8, cur.saturating_add_signed(delta))?;
    Ok(())
}

fn move_usage(w: &redb::WriteTransaction, from: Tier, to: Tier, bytes: u64) -> Result<(), StoreError> {
    if from != to {
        add_usage(w, from, -(bytes as i64))?;
        add_usage(w, to, bytes as i64)?;
    }
    Ok(())
}

fn class_index(len: usize) -> Result<u8, StoreError> {
    SLOT_SIZES.iter().position(|&c| c == len).map(|i| i as u8).ok_or(StoreError::NotAClassSize(len))
}

/// Whether write transactions are counted by caller (VORK_DIAG_COMMITS set).
pub fn diag_commits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VORK_DIAG_COMMITS").is_some())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A new index entry of tier `t`: an elastic one gets its access time and
/// its place in the eviction order.
fn enter(w: &redb::WriteTransaction, key: &[u8], class: u8, t: Tier, at: u64) -> Result<(), StoreError> {
    if !t.hard() {
        w.open_table(ACCESS)?.insert(key, at)?;
        w.open_table(EVICT)?.insert((t as u8, at, key), class)?;
    }
    Ok(())
}

/// Keeps the eviction order in step with an index entry whose flags change
/// from `old` to `new` (`None`: absent). Call with no ACCESS or EVICT table
/// open in `w`.
pub(crate) fn reorder(w: &redb::WriteTransaction, key: &[u8], class: u8, old: Option<u8>, new: Option<u8>) -> Result<(), StoreError> {
    let (old, new) = (old.map(Tier::of), new.map(Tier::of));
    if old == new {
        return Ok(());
    }
    let at = w.open_table(ACCESS)?.get(key)?.map(|g| g.value()).unwrap_or(0);
    let mut evict = w.open_table(EVICT)?;
    if let Some(t) = old.filter(|t| !t.hard()) {
        evict.remove((t as u8, at, key))?;
    }
    if let Some(t) = new.filter(|t| !t.hard()) {
        evict.insert((t as u8, at, key), class)?;
    }
    Ok(())
}

/// Builds the eviction order from the index and access times: once for a
/// store from before it (no "evict" marker), or again (`again`) when
/// eviction found it out of step. Batches of 100,000 entries per write.
fn build_eviction_order(db: &Database, again: bool) -> Result<(), StoreError> {
    if !again {
        let r = db.begin_read()?;
        if r.open_table(SLAB_META)?.get("evict")?.is_some() {
            return Ok(());
        }
    }
    let mut entries = Vec::new();
    {
        let r = db.begin_read()?;
        let index = r.open_table(INDEX)?;
        let access = r.open_table(ACCESS)?;
        for e in index.iter()? {
            let (k, v) = e?;
            let (class, _, _, flags) = v.value();
            let t = Tier::of(flags);
            if t.hard() {
                continue;
            }
            let at = access.get(k.value())?.map(|g| g.value()).unwrap_or(0);
            entries.push((t as u8, at, k.value().to_vec(), class));
        }
    }
    eprintln!("store: building the eviction order of {} cached chunk(s)", entries.len());
    let mut first = true;
    for batch in entries.chunks(100_000) {
        let w = begin_write(db)?;
        if first {
            w.delete_table(EVICT)?;
            first = false;
        }
        {
            let mut evict = w.open_table(EVICT)?;
            for (t, at, key, class) in batch {
                evict.insert((*t, *at, key.as_slice()), *class)?;
            }
        }
        w.commit()?;
    }
    let w = begin_write(db)?;
    if first {
        w.delete_table(EVICT)?;
    }
    w.open_table(EVICT)?;
    w.open_table(SLAB_META)?.insert("evict", 1)?;
    w.commit()?;
    Ok(())
}

/// Takes a free slot of this class, or the next never-used one.
fn allocate(w: &redb::WriteTransaction, class: u8) -> Result<(u32, u32), StoreError> {
    let mut free = w.open_table(FREE)?;
    let reusable = free
        .range((class, 0u32, 0u32)..=(class, u32::MAX, u32::MAX))?
        .next()
        .transpose()?
        .map(|(k, _)| k.value());
    if let Some(k) = reusable {
        free.remove(k)?;
        return Ok((k.1, k.2));
    }
    let mut next = w.open_table(NEXT)?;
    let n = next.get(class)?.map(|g| g.value()).unwrap_or(0);
    next.insert(class, n + 1)?;
    Ok(((n / SLOTS_PER_SEGMENT) as u32, (n % SLOTS_PER_SEGMENT) as u32))
}

/// Returns a freed slot's disk space to the OS without changing the file size.
#[cfg(target_os = "linux")]
fn punch_hole(path: &Path, offset: u64, len: u64) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let f = OpenOptions::new().write(true).open(path)?;
    let r = unsafe {
        libc::fallocate(f.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, offset as i64, len as i64)
    };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Returns a freed slot's disk space to the OS: marks the segment sparse and
/// zeroes the range, which deallocates it (FSCTL_SET_ZERO_DATA).
#[cfg(windows)]
fn punch_hole(path: &Path, offset: u64, len: u64) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA},
        IO::DeviceIoControl,
    };
    let f = OpenOptions::new().write(true).open(path)?;
    let h = f.as_raw_handle() as _;
    let mut returned = 0u32;
    let zero = FILE_ZERO_DATA_INFORMATION { FileOffset: offset as i64, BeyondFinalZero: (offset + len) as i64 };
    unsafe {
        if DeviceIoControl(h, FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        if DeviceIoControl(
            h,
            FSCTL_SET_ZERO_DATA,
            &zero as *const _ as *const _,
            std::mem::size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn punch_hole(_path: &Path, _offset: u64, _len: u64) -> io::Result<()> {
    Ok(()) // the slot is still reused; the OS keeps the bytes until then
}

/// A view of the store whose writes land in the pinned tier: own writes (ADR-0005).
pub struct PinnedTier<'a>(pub &'a SlabStore);

impl Store for PinnedTier<'_> {
    type Error = StoreError;

    fn put(&mut self, cid: Cid, ciphertext: Vec<u8>) -> Result<(), StoreError> {
        self.0.insert(&cid, &ciphertext, tier::PINNED).map(|_| ())
    }

    fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.fetch(cid)
    }
}

/// A view of the store whose writes land in the cache tier (evictable),
/// for chunks fetched from the network rather than written locally.
pub struct CacheTier<'a>(pub &'a SlabStore);

impl Store for CacheTier<'_> {
    type Error = StoreError;

    fn put(&mut self, cid: Cid, ciphertext: Vec<u8>) -> Result<(), StoreError> {
        match self.0.insert(&cid, &ciphertext, tier::CACHE) {
            // A cache that can't grow is not an error for the reader: the data
            // was fetched and verified, it just isn't kept.
            Err(StoreError::Full(_)) => Ok(()),
            other => other.map(|_| ()),
        }
    }

    fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.fetch(cid)
    }
}

/// Pinned writes that remember which chunks they newly added, so a write
/// that fails half-way (e.g. on the disk budget) can be rolled back without
/// touching chunks that were already there (dedup).
pub struct TrackedPinned<'a> {
    pub store: &'a SlabStore,
    pub added: Vec<Cid>,
    /// Chunks not stored yet: written in batches ([`SlabStore::insert_batch`]).
    pending: Vec<(Cid, Vec<u8>)>,
}

/// Chunks a [`TrackedPinned`] collects before storing them in one batch.
const BATCH: usize = 256;

impl<'a> TrackedPinned<'a> {
    pub fn new(store: &'a SlabStore) -> Self {
        TrackedPinned { store, added: Vec::new(), pending: Vec::new() }
    }

    /// Stores what's collected so far. Call it before relying on the chunks
    /// being in the store (dropping the writer also flushes, ignoring errors).
    pub fn flush(&mut self) -> Result<(), StoreError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let items = std::mem::take(&mut self.pending);
        let new = self.store.insert_batch(&items, tier::PINNED)?;
        self.added.extend(items.iter().zip(new).filter(|(_, n)| *n).map(|((c, _), _)| *c));
        Ok(())
    }

    /// Removes every chunk this writer added (and forgets what it hadn't stored).
    pub fn roll_back(mut self) -> Result<(), StoreError> {
        self.pending.clear();
        for cid in &self.added {
            self.store.remove(cid)?;
        }
        self.added.clear();
        Ok(())
    }
}

impl Drop for TrackedPinned<'_> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl Store for TrackedPinned<'_> {
    type Error = StoreError;

    fn put(&mut self, cid: Cid, ciphertext: Vec<u8>) -> Result<(), StoreError> {
        self.pending.push((cid, ciphertext));
        if self.pending.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }

    fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some((_, ct)) = self.pending.iter().rev().find(|(c, _)| c == cid) {
            return Ok(Some(ct.clone()));
        }
        self.store.fetch(cid)
    }
}

#[cfg(test)]
mod slot_size_tests {
    #[test]
    fn every_chunk_class_has_a_slot_size() {
        for c in vork_core::chunk::CLASSES {
            assert!(super::SLOT_SIZES.contains(&c), "{c}");
        }
        assert_eq!(super::SLOT_SIZES.len(), vork_core::chunk::CLASSES.len());
    }
}
