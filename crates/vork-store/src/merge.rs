//! A library's merge state on disk (ADR-0042): one CRDT entry per record,
//! applied in bounded batches, each batch one write transaction that also
//! writes the record view (`RECORDS`, `ATTRS`), the change log and the
//! library's merge meta. A crash leaves the library as of its last whole batch.
//!
//! ```text
//! STATE     ns ‖ 0x00 ‖ generation (u32 BE) ‖ id (16)  → StampedRecord
//! NS_MERGE  ns                                         → merge meta (below)
//! ```
//! A rebuild writes a new generation beside the current one (a shadow) and
//! swaps it in with one transaction; the view is then reconciled with it in
//! batches, and the old generation is dropped. A shadow left by a crash is
//! dropped when the store opens.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use redb::{ReadableTable, Table, TableDefinition, WriteTransaction};
use vork_core::{
    merge::Control,
    ops::{is_control, Op, Stamp, StampedRecord, WriterCommit, WriterKey},
    record::{Record, RecordId},
    Cid,
};

use crate::{
    changes,
    db::{self, after, ns_prefix, ATTRS, RECORDS},
    SlabStore, StoreError, CHANGE_LOG_MAX,
};

const STATE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("merge_state");
const NS_MERGE: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_merge");

/// The most commits a caller puts in one batch.
pub const BATCH_COMMITS: usize = 1_000;
/// The most operations a caller puts in one batch.
pub const BATCH_OPS: usize = 20_000;
/// How long a batch works before it commits what it has (ADR-0042 §14):
/// [`SlabStore::apply_batch`] stops between commits once past it.
pub const BATCH_TIME: Duration = Duration::from_millis(250);

/// A library's merge meta: the small part, loaded into memory.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MergeMeta {
    /// The control part, as [`Control::encode`] gives it.
    pub control: Vec<u8>,
    /// Each writer's applied point: (seq, time, commit).
    pub applied: BTreeMap<WriterKey, (u64, u64, Cid)>,
    /// The generation of `STATE` in use.
    pub generation: u32,
    /// The generation being built (a rebuild under way), if any.
    pub building: Option<u32>,
    /// The library lacks history before its checkpoint and is rebuilt once
    /// sync has fetched it (ADR-0042 §12).
    pub needs_history: bool,
    /// Data operations applied to this generation that didn't count (no
    /// right at their stamp). [`Control::merged_meta`] counts control only.
    pub ignored_data: u64,
    /// The state was built from every writer chain's start, not from a
    /// checkpoint: a lazily held library may checkpoint it (set by the caller).
    pub from_start: bool,
    /// A lazily held library's state was replayed from the chains here
    /// once, to learn whether it is whole (set by the caller).
    pub replayed: bool,
    /// Each writer's last accepted commit (seq of the applied point it
    /// belongs to, its time), where a rebuild found it: what the next commit
    /// is checked against. Only this node's (checkpoints don't carry it);
    /// set by the caller.
    pub accepted: BTreeMap<WriterKey, (u64, u64)>,
}

/// What [`SlabStore::swap_in_as`] sets beside the state it swaps in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Swap {
    /// Each writer's applied point (see [`MergeMeta::applied`]).
    pub applied: BTreeMap<WriterKey, (u64, u64, Cid)>,
    /// Each writer's last accepted commit, where it differs (see [`MergeMeta::accepted`]).
    pub accepted: BTreeMap<WriterKey, (u64, u64)>,
    /// Built from every chain's start (see [`MergeMeta::from_start`]).
    pub from_start: bool,
    /// Replayed from the chains here (see [`MergeMeta::replayed`]).
    pub replayed: bool,
    /// Leave the view as it is (a lazily held library, see
    /// [`SlabStore::swap_in_keeping_view`]; a partial state kept while the
    /// history comes).
    pub keep_view: bool,
    /// With `keep_view`: the records whose state is in the new generation
    /// (a lazily held library's leaves held here, each exact) are still
    /// brought in line; only the others' view is left as it is.
    pub refresh_held: bool,
    /// The library still lacks the history before its checkpoint (see
    /// [`MergeMeta::needs_history`]): false, the rebuild that waited for it.
    pub needs_history: bool,
    /// The state is a whole library's (built from a checkpoint's whole tree
    /// or the chains, not partial): a library being made whole
    /// ([`SlabStore::begin_whole`]) is whole from this swap on.
    pub whole: bool,
}

/// What [`SlabStore::apply_batch`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum BatchOutcome {
    /// `applied` commits (the first ones given) went in; `changed` records'
    /// view changed and were logged; `count` is the change count after.
    Applied { changed: usize, count: u64, applied: usize },
    /// A control operation is older than data already applied: rebuild the
    /// library from its chains. Nothing changed.
    NeedsRebuild,
    /// Record `id`'s state entry won't decode: repair (rebuild) the
    /// library. Nothing changed.
    Damaged { id: RecordId },
}

/// The meta as stored, with what only this module needs.
#[derive(Debug, Clone, Default)]
struct Meta {
    public: MergeMeta,
    /// The creator the control part was decoded with.
    creator: Option<WriterKey>,
    /// `ignored_data` of the generation being built.
    building_ignored: u64,
    /// Where reconciling the view stands.
    walk: Walk,
}

/// Reconciling a library's view with its state (after a swap).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Walk {
    /// In line: nothing to compare.
    #[default]
    Idle,
    /// Under way, from this record on (`None`: from the first).
    From(Option<RecordId>),
    /// Under way like `From`, over the records whose state is held only
    /// (a lazily held library: the others' view stays).
    Held(Option<RecordId>),
}

const META_VERSION: u8 = 5;

impl Meta {
    /// ```text
    /// 2 | creator? (flag, 32) | generation u32 | building? (flag, u32) | needs_history u8
    ///   | from_start u8 (from version 2) | replayed u8 (from version 3) | ignored_data u64 | building_ignored u64 | walk (0 idle | 1 from start | 2, id 16 | 3 held from start, 4, id 16: from version 5)
    ///   | applied: count u32, { writer 32, seq u64, time u64, cid 33 }…
    ///   | accepted (from version 4): count u32, { writer 32, seq u64, time u64 }… | control (rest)
    /// ```
    fn encode(&self) -> Vec<u8> {
        let m = &self.public;
        let mut out = vec![META_VERSION];
        let opt = |out: &mut Vec<u8>, b: Option<&[u8]>| match b {
            None => out.push(0),
            Some(b) => {
                out.push(1);
                out.extend_from_slice(b);
            }
        };
        opt(&mut out, self.creator.as_ref().map(|c| &c[..]));
        out.extend_from_slice(&m.generation.to_be_bytes());
        opt(&mut out, m.building.map(u32::to_be_bytes).as_ref().map(|b| &b[..]));
        out.push(m.needs_history as u8);
        out.push(m.from_start as u8);
        out.push(m.replayed as u8);
        out.extend_from_slice(&m.ignored_data.to_be_bytes());
        out.extend_from_slice(&self.building_ignored.to_be_bytes());
        match self.walk {
            Walk::Idle => out.push(0),
            Walk::From(None) => out.push(1),
            Walk::From(Some(id)) => {
                out.push(2);
                out.extend_from_slice(&id);
            }
            Walk::Held(None) => out.push(3),
            Walk::Held(Some(id)) => {
                out.push(4);
                out.extend_from_slice(&id);
            }
        }
        out.extend_from_slice(&(m.applied.len() as u32).to_be_bytes());
        for (w, (seq, time, cid)) in &m.applied {
            out.extend_from_slice(w);
            out.extend_from_slice(&seq.to_be_bytes());
            out.extend_from_slice(&time.to_be_bytes());
            out.extend_from_slice(cid.as_bytes());
        }
        out.extend_from_slice(&(m.accepted.len() as u32).to_be_bytes());
        for (w, (seq, time)) in &m.accepted {
            out.extend_from_slice(w);
            out.extend_from_slice(&seq.to_be_bytes());
            out.extend_from_slice(&time.to_be_bytes());
        }
        out.extend_from_slice(&m.control);
        out
    }

    fn decode(b: &[u8]) -> Option<Meta> {
        let mut r = b;
        let mut take = |n: usize| -> Option<&[u8]> {
            let (h, t) = (r.get(..n)?, r.get(n..)?);
            r = t;
            Some(h)
        };
        let version = take(1)?[0];
        if !(1..=META_VERSION).contains(&version) {
            return None;
        }
        let mut meta = Meta::default();
        if take(1)?[0] == 1 {
            meta.creator = Some(take(32)?.try_into().ok()?);
        }
        meta.public.generation = u32::from_be_bytes(take(4)?.try_into().ok()?);
        if take(1)?[0] == 1 {
            meta.public.building = Some(u32::from_be_bytes(take(4)?.try_into().ok()?));
        }
        meta.public.needs_history = take(1)?[0] == 1;
        if version >= 2 {
            meta.public.from_start = take(1)?[0] == 1;
        }
        if version >= 3 {
            meta.public.replayed = take(1)?[0] == 1;
        }
        meta.public.ignored_data = u64::from_be_bytes(take(8)?.try_into().ok()?);
        meta.building_ignored = u64::from_be_bytes(take(8)?.try_into().ok()?);
        meta.walk = match take(1)?[0] {
            0 => Walk::Idle,
            1 => Walk::From(None),
            2 => Walk::From(Some(take(16)?.try_into().ok()?)),
            3 => Walk::Held(None),
            4 => Walk::Held(Some(take(16)?.try_into().ok()?)),
            _ => return None,
        };
        let n = u32::from_be_bytes(take(4)?.try_into().ok()?);
        for _ in 0..n {
            let w: WriterKey = take(32)?.try_into().ok()?;
            let seq = u64::from_be_bytes(take(8)?.try_into().ok()?);
            let time = u64::from_be_bytes(take(8)?.try_into().ok()?);
            let cid = Cid::from_bytes(take(33)?.try_into().ok()?)?;
            meta.public.applied.insert(w, (seq, time, cid));
        }
        if version >= 4 {
            let n = u32::from_be_bytes(take(4)?.try_into().ok()?);
            for _ in 0..n {
                let w: WriterKey = take(32)?.try_into().ok()?;
                let seq = u64::from_be_bytes(take(8)?.try_into().ok()?);
                let time = u64::from_be_bytes(take(8)?.try_into().ok()?);
                meta.public.accepted.insert(w, (seq, time));
            }
        }
        meta.public.control = r.to_vec();
        Some(meta)
    }
}

fn invalid(what: String) -> StoreError {
    StoreError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, what))
}

fn generation_prefix(ns: &str, generation: u32) -> Vec<u8> {
    [ns_prefix(ns).as_slice(), &generation.to_be_bytes()].concat()
}

fn state_key(ns: &str, generation: u32, id: &RecordId) -> Vec<u8> {
    [ns_prefix(ns).as_slice(), &generation.to_be_bytes(), id].concat()
}

/// The record as its view shows it: the visible record, less any attribute
/// whose key holds NUL (the index can't key it).
fn view_of(r: &StampedRecord, id: RecordId) -> Option<Record> {
    let mut rec = r.visible(id)?;
    rec.attrs.retain(|k, _| !k.contains('\0'));
    Some(rec)
}

fn op_id(op: &Op) -> Option<RecordId> {
    match op {
        Op::Set(id, ..) | Op::Unset(id, _) | Op::Blocks(id, _) | Op::Delete(id) => Some(*id),
        _ => None,
    }
}

pub(crate) fn open_tables(w: &WriteTransaction) -> Result<(), StoreError> {
    w.open_table(STATE)?;
    w.open_table(NS_MERGE)?;
    drop_stray_shadows(w)
}

/// Drops the `STATE` entries of every generation left being built (a crash
/// mid-build) and forgets the build.
fn drop_stray_shadows(w: &WriteTransaction) -> Result<(), StoreError> {
    let mut stray = Vec::new();
    for e in w.open_table(NS_MERGE)?.iter()? {
        let (k, v) = e?;
        if let Some(meta) = Meta::decode(v.value())
            && meta.public.building.is_some()
        {
            stray.push((k.value().to_string(), meta));
        }
    }
    for (ns, mut meta) in stray {
        if let Some(g) = meta.public.building.take() {
            clear_generation(w, &ns, g)?;
        }
        meta.building_ignored = 0;
        write_meta(w, &ns, &meta)?;
    }
    Ok(())
}

/// Drops library `ns`'s merge state, every generation, and its meta (the
/// library left).
pub(crate) fn drop_state_of(w: &WriteTransaction, ns: &str) -> Result<(), StoreError> {
    let lo = ns_prefix(ns);
    w.open_table(STATE)?.retain_in(lo.as_slice()..after(&lo).as_slice(), |_, _| false)?;
    w.open_table(NS_MERGE)?.remove(ns)?;
    Ok(())
}

fn clear_generation(w: &WriteTransaction, ns: &str, generation: u32) -> Result<(), StoreError> {
    let lo = generation_prefix(ns, generation);
    w.open_table(STATE)?.retain_in(lo.as_slice()..after(&lo).as_slice(), |_, _| false)?;
    Ok(())
}

fn read_meta(t: &impl ReadableTable<&'static str, &'static [u8]>, ns: &str) -> Result<Option<Meta>, StoreError> {
    match t.get(ns)? {
        None => Ok(None),
        Some(v) => Meta::decode(v.value()).map(Some).ok_or_else(|| invalid(format!("library {ns}'s merge meta won't decode"))),
    }
}

fn meta_in(w: &WriteTransaction, ns: &str) -> Result<Option<Meta>, StoreError> {
    read_meta(&w.open_table(NS_MERGE)?, ns)
}

fn write_meta(w: &WriteTransaction, ns: &str, meta: &Meta) -> Result<(), StoreError> {
    w.open_table(NS_MERGE)?.insert(ns, meta.encode().as_slice())?;
    Ok(())
}

/// Logs `ids` as one change of `ns` (the log started afresh when they are
/// more than it keeps); none: the count as it is.
fn log(w: &WriteTransaction, ns: &str, ids: &[RecordId]) -> Result<u64, StoreError> {
    if ids.is_empty() {
        changes::count_or_start(w, ns)
    } else if ids.len() > CHANGE_LOG_MAX {
        changes::log_fresh(w, ns)
    } else {
        changes::log_change(w, ns, ids)
    }
}

/// Records a batch touched: their state, and whether it changed.
type Touched = BTreeMap<RecordId, (StampedRecord, bool)>;

/// The data part of a batch, applied to generation `generation`'s entries.
struct DataApplied {
    touched: Touched,
    ignored: u64,
}

/// Loads record `id`'s entry (default when absent); `Err(id)` if it won't decode.
fn load(state: &Table<&'static [u8], &'static [u8]>, ns: &str, generation: u32, id: &RecordId) -> Result<Result<StampedRecord, RecordId>, StoreError> {
    Ok(match state.get(state_key(ns, generation, id).as_slice())? {
        None => Ok(StampedRecord::default()),
        Some(v) => StampedRecord::decode(v.value()).map_err(|_| *id),
    })
}

/// Applies the data operations of `commits`, in order, by the CRDT's rules.
fn apply_data(
    state: &Table<&'static [u8], &'static [u8]>,
    ns: &str,
    generation: u32,
    control: &mut Control,
    commits: &[(WriterKey, Arc<WriterCommit>, Cid)],
) -> Result<Result<DataApplied, RecordId>, StoreError> {
    let mut out = DataApplied { touched: BTreeMap::new(), ignored: 0 };
    for (writer, c, _) in commits {
        for (i, op) in c.ops.iter().enumerate() {
            if is_control(op) || matches!(op, Op::Checkpoint(_) | Op::Lost(_)) {
                continue;
            }
            let s: Stamp = (c.time_ms, *writer, c.seq, i as u32);
            control.note_data(s);
            if !control.allows(&s, op) {
                out.ignored += 1;
                continue;
            }
            let Some(id) = op_id(op) else { continue };
            let (r, changed) = match out.touched.entry(id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => match load(state, ns, generation, &id)? {
                    Ok(r) => e.insert((r, false)),
                    Err(id) => return Ok(Err(id)),
                },
            };
            *changed |= r.apply(s, op);
        }
    }
    Ok(Ok(out))
}

/// The control operations of `commits` that `control` doesn't hold yet, by stamp.
fn new_control(control: &Control, commits: &[(WriterKey, Arc<WriterCommit>, Cid)]) -> Vec<(Stamp, Op)> {
    let mut out: Vec<(Stamp, Op)> = commits
        .iter()
        .flat_map(|(w, c, _)| c.ops.iter().enumerate().filter(|(_, op)| is_control(op)).map(move |(i, op)| ((c.time_ms, *w, c.seq, i as u32), op.clone())))
        .filter(|(s, _)| control.control().binary_search_by(|(x, _)| x.cmp(s)).is_err())
        .collect();
    out.sort_by_key(|(s, _)| *s);
    out
}

/// Adds `ops` to `control`; false, adding none, if the oldest is older than
/// data already seen.
fn add_control(control: &mut Control, ops: Vec<(Stamp, Op)>) -> bool {
    if ops.first().is_some_and(|(s, _)| control.high().is_some_and(|h| h > *s)) {
        return false;
    }
    for (s, op) in ops {
        control.add(s, op);
    }
    true
}

impl SlabStore {
    /// Library `ns`'s merge meta, if it has one.
    pub fn merge_meta(&self, ns: &str) -> Result<Option<MergeMeta>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(read_meta(&r.open_table(NS_MERGE)?, ns)?.map(|m| m.public))
    }

    /// Applies commits to library `ns` in one transaction: their control
    /// operations first, then their data, in order. The caller has checked
    /// the commits (accepted, in order per writer) and cut the batch
    /// ([`BATCH_COMMITS`], [`BATCH_OPS`]); past [`BATCH_TIME`] it stops
    /// between commits and says how many went in. For each record touched:
    /// its `STATE` entry, its view (`RECORDS`, `ATTRS`), and the change log
    /// for those whose view changed; then the writers' applied points and
    /// the control part. `control` is updated only if the batch commits.
    ///
    /// Stopped early by [`BATCH_TIME`], the stored control part already
    /// holds the control operations of the commits not yet applied (control
    /// goes first): the caller sends those commits next, and checkpoints
    /// only once they are in.
    pub fn apply_batch(
        &self,
        ns: &str,
        creator: &WriterKey,
        control: &mut Control,
        commits: &[(WriterKey, Arc<WriterCommit>, Cid)],
    ) -> Result<BatchOutcome, StoreError> {
        let deadline = Instant::now() + BATCH_TIME;
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        let generation = meta.public.generation;
        let mut c = control.clone();
        let ops = new_control(&c, commits);
        if !add_control(&mut c, ops) {
            return Ok(BatchOutcome::NeedsRebuild);
        }
        // A commit at a time, each written before the next: the deadline
        // then bounds the writing too, not only the applying (a batch of
        // 20 000 large records took over a second to write after it).
        let mut changed = std::collections::BTreeSet::new();
        let (mut applied, mut ignored) = (0, 0);
        {
            let mut state = w.open_table(STATE)?;
            let mut records = w.open_table(RECORDS)?;
            let mut attrs = w.open_table(ATTRS)?;
            for commit in commits {
                if applied > 0 && Instant::now() >= deadline {
                    break;
                }
                let done = match apply_data(&state, ns, generation, &mut c, std::slice::from_ref(commit))? {
                    Ok(d) => d,
                    Err(id) => return Ok(BatchOutcome::Damaged { id }),
                };
                for (id, (r, touched)) in &done.touched {
                    if !touched {
                        continue;
                    }
                    state.insert(state_key(ns, generation, id).as_slice(), r.encode().as_slice())?;
                    if db::write_view(&mut records, &mut attrs, ns, id, view_of(r, *id).as_ref())? {
                        changed.insert(*id);
                    }
                }
                ignored += done.ignored;
                applied += 1;
            }
        }
        let changed: Vec<RecordId> = changed.into_iter().collect();
        db::note_namespace(&w, ns)?;
        let count = log(&w, ns, &changed)?;
        for (writer, cm, cid) in &commits[..applied] {
            meta.public.applied.insert(*writer, (cm.seq, cm.time_ms, *cid));
        }
        meta.public.ignored_data += ignored;
        meta.public.control = c.encode();
        meta.creator = Some(*creator);
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        *control = c;
        Ok(BatchOutcome::Applied { changed: changed.len(), count, applied })
    }

    /// Starts building a new generation of library `ns`'s state (a
    /// rebuild), invisible until [`Self::swap_in`]. A build left unfinished
    /// is dropped first.
    pub fn begin_shadow(&self, ns: &str) -> Result<u32, StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        if let Some(g) = meta.public.building.take() {
            clear_generation(&w, ns, g)?;
        }
        let g = meta.public.generation.checked_add(1).ok_or_else(|| invalid(format!("library {ns} has no generation left")))?;
        clear_generation(&w, ns, g)?;
        meta.public.building = Some(g);
        meta.building_ignored = 0;
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(g)
    }

    fn building(meta: &Meta, ns: &str, generation: u32) -> Result<(), StoreError> {
        if meta.public.building != Some(generation) {
            return Err(invalid(format!("library {ns} is not building generation {generation}")));
        }
        Ok(())
    }

    /// Applies commits to the generation being built, as
    /// [`Self::apply_batch`] does but to its `STATE` entries only: no view,
    /// no log. The caller gives the build's control operations first (as
    /// `State::build` does); one older than data already applied is an error.
    pub fn apply_shadow_batch(&self, ns: &str, generation: u32, control: &mut Control, commits: &[(WriterKey, Arc<WriterCommit>, Cid)]) -> Result<(), StoreError> {
        self.apply_shadow_until(ns, generation, control, commits, None).map(|_| ())
    }

    /// [`Self::apply_shadow_batch`] that stops between commits once past
    /// `deadline` (after one at least), as [`Self::apply_batch`] does at
    /// [`BATCH_TIME`]: how many commits went in. The control operations of
    /// all of them are in `control` after it; the rest are sent again.
    pub fn apply_shadow_until(
        &self,
        ns: &str,
        generation: u32,
        control: &mut Control,
        commits: &[(WriterKey, Arc<WriterCommit>, Cid)],
        deadline: Option<Instant>,
    ) -> Result<usize, StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        Self::building(&meta, ns, generation)?;
        let mut c = control.clone();
        let ops = new_control(&c, commits);
        if !add_control(&mut c, ops) {
            return Err(invalid(format!("library {ns}'s rebuild met a control operation older than its data")));
        }
        let mut applied = 0;
        {
            let mut state = w.open_table(STATE)?;
            for commit in commits {
                if applied > 0 && deadline.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
                let done = match apply_data(&state, ns, generation, &mut c, std::slice::from_ref(commit))? {
                    Ok(d) => d,
                    Err(id) => return Err(StoreError::Damaged { ns: ns.to_string(), id }),
                };
                for (id, (r, touched)) in &done.touched {
                    if *touched {
                        state.insert(state_key(ns, generation, id).as_slice(), r.encode().as_slice())?;
                    }
                }
                meta.building_ignored += done.ignored;
                applied += 1;
            }
        }
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        *control = c;
        Ok(applied)
    }

    /// Joins entries (a checkpoint's leaves) into the generation being
    /// built, record by record, by stamp.
    pub fn join_into_shadow(&self, ns: &str, generation: u32, entries: impl Iterator<Item = (RecordId, StampedRecord)>) -> Result<(), StoreError> {
        let w = self.write()?;
        let meta = meta_in(&w, ns)?.unwrap_or_default();
        Self::building(&meta, ns, generation)?;
        {
            let mut state = w.open_table(STATE)?;
            for (id, other) in entries {
                join_one(&mut state, ns, generation, &id, &other)?;
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Makes the generation being built library `ns`'s state, with this
    /// control part and these applied points, in one transaction. The view
    /// is brought in line after it by [`Self::reconcile_view`], which also
    /// drops the old generation.
    pub fn swap_in(&self, ns: &str, generation: u32, control: &Control, applied: BTreeMap<WriterKey, (u64, u64, Cid)>) -> Result<(), StoreError> {
        self.swap(ns, generation, control, applied, Walk::From(None), None)
    }

    /// [`Self::swap_in`] (or, with `keep_view`, [`Self::swap_in_keeping_view`])
    /// that also sets, in the same transaction, what a rebuild knows of the
    /// new state: the last accepted times, whether it is from every chain's
    /// start, whether it is a replay of the chains, whether it still needs
    /// the history before its checkpoint. A crash
    /// leaves either the old state with its meta or the new with its own.
    pub fn swap_in_as(&self, ns: &str, generation: u32, control: &Control, swap: Swap) -> Result<(), StoreError> {
        let walk = match (swap.keep_view, swap.refresh_held) {
            (false, _) => Walk::From(None),
            (true, false) => Walk::Idle,
            (true, true) => Walk::Held(None),
        };
        let applied = swap.applied.clone();
        self.swap(ns, generation, control, applied, walk, Some(swap))
    }

    /// [`Self::swap_in`] for a lazily held library, whose view keeps records
    /// whose state isn't held here (their leaves were evicted): the view is
    /// left as it is, and [`Self::reconcile_view`] only drops the old
    /// generation. The records later commits touch are written as usual.
    pub fn swap_in_keeping_view(&self, ns: &str, generation: u32, control: &Control, applied: BTreeMap<WriterKey, (u64, u64, Cid)>) -> Result<(), StoreError> {
        self.swap(ns, generation, control, applied, Walk::Idle, None)
    }

    fn swap(&self, ns: &str, generation: u32, control: &Control, applied: BTreeMap<WriterKey, (u64, u64, Cid)>, walk: Walk, set: Option<Swap>) -> Result<(), StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        Self::building(&meta, ns, generation)?;
        meta.public.generation = generation;
        meta.public.building = None;
        meta.public.control = control.encode();
        meta.public.applied = applied;
        meta.public.ignored_data = std::mem::take(&mut meta.building_ignored);
        meta.creator = Some(*control.creator());
        meta.walk = walk;
        if let Some(set) = set {
            meta.public.accepted = set.accepted;
            meta.public.from_start = set.from_start;
            meta.public.replayed = set.replayed;
            meta.public.needs_history = set.needs_history;
            if set.whole {
                crate::namespaces::finish_whole(&w, ns)?;
            }
        }
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(())
    }

    /// Brings library `ns`'s view in line with its state after
    /// [`Self::swap_in`]: drops entries of old generations, then walks the
    /// state and `RECORDS` side by side by id, writing (and logging) the
    /// records that differ. One transaction per call, which drops or
    /// compares at most `max` entries and stops past [`BATCH_TIME`]; the
    /// walk goes on from there at the next call, and each entry is visited
    /// once. Returns how many entries it dropped or compared: 0 when done.
    /// A library with no merge meta, or no walk under way, is left alone.
    pub fn reconcile_view(&self, ns: &str, max: usize) -> Result<usize, StoreError> {
        let max = max.max(1);
        let deadline = Instant::now() + BATCH_TIME;
        let w = self.write()?;
        let Some(mut meta) = meta_in(&w, ns)? else { return Ok(0) };
        let generation = meta.public.generation;
        let mut done = 0;
        // Old generations first: they sort below the current one (a build
        // is always above it, and one left unfinished is dropped).
        {
            let mut state = w.open_table(STATE)?;
            let lo = ns_prefix(ns);
            let hi = generation_prefix(ns, generation);
            let stale: Vec<Vec<u8>> =
                state.range(lo.as_slice()..hi.as_slice())?.take(max).map(|e| e.map(|(k, _)| k.value().to_vec())).collect::<Result<_, _>>()?;
            for k in &stale {
                state.remove(k.as_slice())?;
            }
            done += stale.len();
        }
        let (from, held_only) = match meta.walk {
            Walk::From(from) => (from, false),
            Walk::Held(from) => (from, true),
            Walk::Idle => (None, false),
        };
        if meta.walk == Walk::Idle {
            if done > 0 {
                w.commit()?;
            }
            return Ok(done);
        };
        if done >= max {
            w.commit()?;
            return Ok(done);
        }
        // Then the view, from the first record the last call didn't compare.
        let (diffs, walk) = {
            let state = w.open_table(STATE)?;
            let records = w.open_table(RECORDS)?;
            let gp = generation_prefix(ns, generation);
            let rp = ns_prefix(ns);
            let (s_lo, r_lo) = match &from {
                Some(id) => ([gp.as_slice(), id].concat(), [rp.as_slice(), id].concat()),
                None => (gp.clone(), rp.clone()),
            };
            let mut s_it = state.range(s_lo.as_slice()..after(&gp).as_slice())?.peekable();
            let mut r_it = records.range(r_lo.as_slice()..after(&rp).as_slice())?.peekable();
            let id_of = |k: &[u8], p: usize| -> Result<RecordId, StoreError> {
                k.get(p..).and_then(|b| b.try_into().ok()).ok_or_else(|| invalid(format!("library {ns} has a malformed key in its state or view")))
            };
            let mut diffs: Vec<(RecordId, Option<Record>)> = Vec::new();
            let mut compared = 0;
            let walk = loop {
                let s_id = match s_it.peek() {
                    Some(Ok((k, _))) => Some(id_of(k.value(), gp.len())?),
                    Some(Err(_)) => {
                        let Some(Err(e)) = s_it.next() else { unreachable!() };
                        return Err(e.into());
                    }
                    None => None,
                };
                let r_id = match r_it.peek() {
                    Some(Ok((k, _))) => Some(id_of(k.value(), rp.len())?),
                    Some(Err(_)) => {
                        let Some(Err(e)) = r_it.next() else { unreachable!() };
                        return Err(e.into());
                    }
                    None => None,
                };
                let id = match (s_id, r_id) {
                    (None, None) => break Walk::Idle,
                    (Some(a), Some(b)) => a.min(b),
                    (Some(a), None) | (None, Some(a)) => a,
                };
                if done + compared >= max || (compared > 0 && Instant::now() >= deadline) {
                    break if held_only { Walk::Held(Some(id)) } else { Walk::From(Some(id)) };
                }
                compared += 1;
                if held_only && s_id != Some(id) {
                    // Its state isn't held here: its view stays.
                    r_it.next().expect("peeked")?;
                    continue;
                }
                let want = if s_id == Some(id) {
                    let (_, v) = s_it.next().expect("peeked")?;
                    let r = StampedRecord::decode(v.value()).map_err(|_| StoreError::Damaged { ns: ns.to_string(), id })?;
                    view_of(&r, id)
                } else {
                    None
                };
                let have = if r_id == Some(id) {
                    let (_, v) = r_it.next().expect("peeked")?;
                    Some(v.value().to_vec())
                } else {
                    None
                };
                if have != want.as_ref().map(Record::encode) {
                    diffs.push((id, want));
                }
            };
            done += compared;
            (diffs, walk)
        };
        let changed: Vec<RecordId> = {
            let mut records = w.open_table(RECORDS)?;
            let mut attrs = w.open_table(ATTRS)?;
            let mut out = Vec::new();
            for (id, rec) in &diffs {
                if db::write_view(&mut records, &mut attrs, ns, id, rec.as_ref())? {
                    out.push(*id);
                }
            }
            out
        };
        if !changed.is_empty() {
            db::note_namespace(&w, ns)?;
            log(&w, ns, &changed)?;
        }
        meta.walk = walk;
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(done)
    }

    /// Joins entries (fetched leaves of a lazily held library, a newer
    /// checkpoint) into library `ns`'s current state, record by record, by
    /// stamp; the records whose view changed are written and logged as one
    /// change. Its change count after it.
    pub fn join_state(&self, ns: &str, entries: impl Iterator<Item = (RecordId, StampedRecord)>) -> Result<u64, StoreError> {
        let w = self.write()?;
        let meta = meta_in(&w, ns)?;
        let generation = meta.as_ref().map_or(0, |m| m.public.generation);
        let mut changed = Vec::new();
        {
            let mut state = w.open_table(STATE)?;
            let mut records = w.open_table(RECORDS)?;
            let mut attrs = w.open_table(ATTRS)?;
            for (id, other) in entries {
                if let Some(r) = join_one(&mut state, ns, generation, &id, &other)?
                    && db::write_view(&mut records, &mut attrs, ns, &id, view_of(&r, id).as_ref())?
                {
                    changed.push(id);
                }
            }
        }
        if meta.is_none() {
            write_meta(&w, ns, &Meta::default())?;
        }
        if !changed.is_empty() {
            db::note_namespace(&w, ns)?;
        }
        let count = log(&w, ns, &changed)?;
        w.commit()?;
        Ok(count)
    }

    /// Record `id`'s state in library `ns`'s current generation, if it has an entry.
    pub fn state_record(&self, ns: &str, id: &RecordId) -> Result<Option<StampedRecord>, StoreError> {
        let r = self.db.begin_read()?;
        let generation = read_meta(&r.open_table(NS_MERGE)?, ns)?.map_or(0, |m| m.public.generation);
        let Some(v) = r.open_table(STATE)?.get(state_key(ns, generation, id).as_slice())? else { return Ok(None) };
        StampedRecord::decode(v.value()).map(Some).map_err(|_| StoreError::Damaged { ns: ns.to_string(), id: *id })
    }

    /// Calls `f` with each record's state in library `ns`'s current
    /// generation, tombstones included, in id order, until it returns false.
    pub fn for_each_state(&self, ns: &str, mut f: impl FnMut(RecordId, StampedRecord) -> bool) -> Result<(), StoreError> {
        let r = self.db.begin_read()?;
        let generation = read_meta(&r.open_table(NS_MERGE)?, ns)?.map_or(0, |m| m.public.generation);
        let gp = generation_prefix(ns, generation);
        for e in r.open_table(STATE)?.range(gp.as_slice()..after(&gp).as_slice())? {
            let (k, v) = e?;
            let id: RecordId = k.value()[gp.len()..].try_into().map_err(|_| invalid(format!("library {ns} has a malformed state key")))?;
            let rec = StampedRecord::decode(v.value()).map_err(|_| StoreError::Damaged { ns: ns.to_string(), id })?;
            if !f(id, rec) {
                break;
            }
        }
        Ok(())
    }

    /// Drops from library `ns`'s view the records within `spans` (each a
    /// held leaf's first and last ID, inclusive) that have no entry in its
    /// state: a lazily held library's leaf is whole, so a record in its span
    /// that it lacks isn't in the state (deleted, its tombstone pruned). The
    /// records dropped are logged as one change; its change count after.
    pub fn drop_view_without_state(&self, ns: &str, spans: &[(RecordId, RecordId)]) -> Result<u64, StoreError> {
        let w = self.write()?;
        let generation = meta_in(&w, ns)?.map_or(0, |m| m.public.generation);
        let rp = ns_prefix(ns);
        let mut stale = Vec::new();
        {
            let state = w.open_table(STATE)?;
            let records = w.open_table(RECORDS)?;
            for (lo, hi) in spans {
                let (lo, hi) = ([rp.as_slice(), lo].concat(), [rp.as_slice(), hi].concat());
                for e in records.range(lo.as_slice()..=hi.as_slice())? {
                    let (k, _) = e?;
                    let id: RecordId = k.value()[rp.len()..].try_into().map_err(|_| invalid(format!("library {ns} has a malformed view key")))?;
                    if state.get(state_key(ns, generation, &id).as_slice())?.is_none() {
                        stale.push(id);
                    }
                }
            }
        }
        let mut changed = Vec::new();
        {
            let mut records = w.open_table(RECORDS)?;
            let mut attrs = w.open_table(ATTRS)?;
            for id in stale {
                if db::write_view(&mut records, &mut attrs, ns, &id, None)? {
                    changed.push(id);
                }
            }
        }
        if !changed.is_empty() {
            db::note_namespace(&w, ns)?;
        }
        let count = log(&w, ns, &changed)?;
        w.commit()?;
        Ok(count)
    }

    /// Gives `f` library `ns`'s current state as an iterator, tombstones
    /// included, in id order, read an entry at a time from one read
    /// transaction (a checkpoint streams it into its tree, ADR-0042 §6). An
    /// entry that won't decode ends the iterator, and the call answers
    /// [`StoreError::Damaged`] for it, whatever `f` made.
    pub fn stream_state<T>(&self, ns: &str, f: impl FnOnce(&mut dyn Iterator<Item = (RecordId, StampedRecord)>) -> T) -> Result<T, StoreError> {
        let r = self.db.begin_read()?;
        let generation = read_meta(&r.open_table(NS_MERGE)?, ns)?.map_or(0, |m| m.public.generation);
        let gp = generation_prefix(ns, generation);
        let table = r.open_table(STATE)?;
        let mut failed: Option<StoreError> = None;
        let mut range = table.range(gp.as_slice()..after(&gp).as_slice())?;
        let mut entries = std::iter::from_fn(|| {
            if failed.is_some() {
                return None;
            }
            let e = match range.next()? {
                Ok(e) => e,
                Err(e) => {
                    failed = Some(e.into());
                    return None;
                }
            };
            let (k, v) = e;
            let Ok(id) = RecordId::try_from(&k.value()[gp.len()..]) else {
                failed = Some(invalid(format!("library {ns} has a malformed state key")));
                return None;
            };
            match StampedRecord::decode(v.value()) {
                Ok(rec) => Some((id, rec)),
                Err(_) => {
                    failed = Some(StoreError::Damaged { ns: ns.to_string(), id });
                    None
                }
            }
        });
        let out = f(&mut entries);
        match failed {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    /// Sets library `ns`'s control part, applied points and last accepted
    /// times (a lazily held library joined to a newer checkpoint's records,
    /// ADR-0042 §13), in one transaction; its state and view are left.
    pub fn set_merge_point(
        &self,
        ns: &str,
        control: &Control,
        applied: BTreeMap<WriterKey, (u64, u64, Cid)>,
        accepted: BTreeMap<WriterKey, (u64, u64)>,
    ) -> Result<(), StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        meta.public.control = control.encode();
        meta.public.applied = applied;
        meta.public.accepted = accepted;
        meta.creator = Some(*control.creator());
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(())
    }

    /// Drops the tombstones of library `ns` that no writer can still reach,
    /// given how far each writer's chain has been applied (`reach`: writer,
    /// seq, time; see `State::prunable`). How many went. They are invisible,
    /// so the view doesn't change.
    ///
    /// The state is read and decoded in a read transaction: the store's only
    /// writer isn't held for it, and nothing prunable takes no write at all.
    /// What is prunable then goes in bounded write transactions (at most
    /// [`BATCH_OPS`] entries, about [`BATCH_TIME`], each), every entry
    /// checked again in its transaction against the meta then (review I1).
    pub fn prune_state(&self, ns: &str, reach: &[(WriterKey, u64, u64)]) -> Result<usize, StoreError> {
        let windows_of = |meta: &Meta| -> Result<Option<vork_core::merge::WriteWindows>, StoreError> {
            let Some(creator) = meta.creator else { return Ok(None) };
            let control = Control::decode(&creator, &meta.public.control).map_err(|e| invalid(format!("library {ns}'s control part: {e}")))?;
            Ok(Some(control.write_windows(reach)))
        };
        let (generation, keys) = {
            let r = self.db.begin_read()?;
            let Some(meta) = read_meta(&r.open_table(NS_MERGE)?, ns)? else { return Ok(0) };
            let Some(windows) = windows_of(&meta)? else { return Ok(0) };
            let gp = generation_prefix(ns, meta.public.generation);
            let table = r.open_table(STATE)?;
            let mut keys: Vec<Vec<u8>> = Vec::new();
            for e in table.range(gp.as_slice()..after(&gp).as_slice())? {
                let (k, v) = e?;
                if StampedRecord::decode(v.value()).is_ok_and(|r| r.prunable(&windows)) {
                    keys.push(k.value().to_vec());
                }
            }
            (meta.public.generation, keys)
        };
        let mut pruned = 0;
        let mut rest = keys.as_slice();
        while !rest.is_empty() {
            let deadline = Instant::now() + BATCH_TIME;
            let w = self.write()?;
            // Another state swapped in meanwhile: what was found is not its.
            let Some(meta) = meta_in(&w, ns)?.filter(|m| m.public.generation == generation) else { break };
            let Some(windows) = windows_of(&meta)? else { break };
            let mut done = 0;
            {
                let mut state = w.open_table(STATE)?;
                for k in rest.iter().take(BATCH_OPS) {
                    let prunable = state.get(k.as_slice())?.is_some_and(|v| StampedRecord::decode(v.value()).is_ok_and(|r| r.prunable(&windows)));
                    if prunable {
                        state.remove(k.as_slice())?;
                        pruned += 1;
                    }
                    done += 1;
                    if Instant::now() >= deadline {
                        break;
                    }
                }
            }
            w.commit()?;
            rest = &rest[done..];
        }
        Ok(pruned)
    }

    /// Marks library `ns`'s state as built from every chain's start (or not).
    pub fn set_from_start(&self, ns: &str, v: bool) -> Result<(), StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        meta.public.from_start = v;
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(())
    }

    /// Marks library `ns`'s state as replayed from the chains here (or not).
    pub fn set_replayed(&self, ns: &str, v: bool) -> Result<(), StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        meta.public.replayed = v;
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(())
    }

    /// Sets library `ns`'s last accepted commit times (see [`MergeMeta::accepted`]).
    pub fn set_accepted(&self, ns: &str, accepted: BTreeMap<WriterKey, (u64, u64)>) -> Result<(), StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        meta.public.accepted = accepted;
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(())
    }

    /// Drops library `ns`'s merge state and meta, keeping its view: the
    /// library as a store from before ADR-0042 holds it (the upgrade builds
    /// the state again).
    pub fn drop_merge_state(&self, ns: &str) -> Result<(), StoreError> {
        let w = self.write()?;
        drop_state_of(&w, ns)?;
        w.commit()?;
        Ok(())
    }

    /// For tests of repair: junk in record `id`'s entry of library `ns`'s
    /// current generation, as a damaged disk leaves it.
    #[doc(hidden)]
    pub fn damage_state_entry(&self, ns: &str, id: &RecordId) -> Result<(), StoreError> {
        let w = self.write()?;
        let generation = meta_in(&w, ns)?.map_or(0, |m| m.public.generation);
        w.open_table(STATE)?.insert(state_key(ns, generation, id).as_slice(), b"\xffjunk".as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Marks library `ns` as lacking history before its checkpoint (or not).
    pub fn set_needs_history(&self, ns: &str, v: bool) -> Result<(), StoreError> {
        let w = self.write()?;
        let mut meta = meta_in(&w, ns)?.unwrap_or_default();
        meta.public.needs_history = v;
        write_meta(&w, ns, &meta)?;
        w.commit()?;
        Ok(())
    }
}

/// Joins `other` into record `id`'s entry of `generation`: the entry after
/// it if it changed, `None` if not.
fn join_one(state: &mut Table<&'static [u8], &'static [u8]>, ns: &str, generation: u32, id: &RecordId, other: &StampedRecord) -> Result<Option<StampedRecord>, StoreError> {
    if *other == StampedRecord::default() {
        return Ok(None); // holds nothing
    }
    let mut r = load(state, ns, generation, id)?.map_err(|id| StoreError::Damaged { ns: ns.to_string(), id })?;
    let before = r.clone();
    r.join(other);
    if r == before {
        return Ok(None);
    }
    state.insert(state_key(ns, generation, id).as_slice(), r.encode().as_slice())?;
    Ok(Some(r))
}

#[cfg(test)]
mod tests {
    use vork_core::record::Value;

    use super::*;

    const CREATOR: WriterKey = [1; 32];
    const T0: u64 = 1_700_000_000_000;

    fn set(seq: u64, id: u8) -> (WriterKey, Arc<WriterCommit>, Cid) {
        let c = WriterCommit { seq, time_ms: T0 + seq, ops: vec![Op::Set([id; 16], "a".into(), Value::Int(seq as i64))] };
        (CREATOR, Arc::new(c), Cid::of(&seq.to_be_bytes()))
    }

    /// Junk in record `id`'s entry of `generation`, past the engine.
    fn junk(st: &SlabStore, ns: &str, generation: u32, id: &RecordId) {
        let w = st.db.begin_write().unwrap();
        w.open_table(STATE).unwrap().insert(state_key(ns, generation, id).as_slice(), b"\xffjunk".as_slice()).unwrap();
        w.commit().unwrap();
    }

    fn is_damaged<T: std::fmt::Debug>(r: Result<T, StoreError>, want: &RecordId) -> bool {
        matches!(r, Err(StoreError::Damaged { ref ns, id }) if ns == "lib" && id == *want)
    }

    #[test]
    fn a_damaged_entry_is_a_typed_error_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let st = SlabStore::open(dir.path()).unwrap();
        let victim = [2; 16];
        let mut control = Control::new(&CREATOR, Vec::new(), None);
        st.apply_batch("lib", &CREATOR, &mut control, &[set(1, 1), set(2, 2)]).unwrap();
        junk(&st, "lib", 0, &victim);
        let newer = || {
            let s = (T0 + 100, CREATOR, 99, 0);
            StampedRecord { fields: BTreeMap::from([("a".to_string(), (s, Some(Value::Int(5))))]), live: Some(s), ..Default::default() }
        };
        assert!(is_damaged(st.for_each_state("lib", |_, _| true), &victim));
        assert!(is_damaged(st.join_state("lib", std::iter::once((victim, newer()))), &victim));

        // The same in a shadow, and in the view's walk after it's swapped in.
        let g = st.begin_shadow("lib").unwrap();
        let mut shadow = Control::new(&CREATOR, Vec::new(), None);
        st.apply_shadow_batch("lib", g, &mut shadow, &[set(1, 1), set(2, 2)]).unwrap();
        junk(&st, "lib", g, &victim);
        assert!(is_damaged(st.apply_shadow_batch("lib", g, &mut shadow, &[set(3, 2)]), &victim));
        assert!(is_damaged(st.join_into_shadow("lib", g, std::iter::once((victim, newer()))), &victim));
        st.swap_in("lib", g, &shadow, BTreeMap::new()).unwrap();
        assert!(is_damaged(st.reconcile_view("lib", 100), &victim));
    }
}
