//! Client library for the vØrk storage local API (ADR-0004, prototype).
//!
//! `vorkd` is the shared instance: it owns keys, the local store and the
//! network. Applications talk to it through this crate, over a local endpoint:
//!
//! - Unix: a socket at `<store>/vork.sock`
//! - Windows: a named pipe `\\.\pipe\vork-<hash of the store path>`
//!
//! Framing: `u32_be length ‖ msgpack(Envelope)`. Bulk data travels inside the
//! message (≤ [`MAX_FRAME`]), or as an open file (`PutFd`, Unix). Each app
//! has its own token and scope (`Hello`, `AppAdd`; ADR-0004).
//!
//! This crate has no Reticulum dependency, so applications stay small.

#[cfg(unix)]
pub mod fdpass;
pub mod link;
pub mod saved;
pub mod cue;

/// What a record is: its `type`, a MIME type (ADR-0025). For a file, its
/// content's type (`image/jpeg`); for a record of attributes only, the type
/// that names its kind. vØrk storage' own records keep `vork.*` names.
pub mod types {
    /// A person (a contact): Haiku People's type, so Tracker and People read them.
    pub const PERSON: &str = "application/x-person";
    /// An event in a calendar (the iCalendar media type; the record isn't iCalendar text).
    pub const EVENT: &str = "text/calendar";
    /// A directory of the file-tree view (freedesktop's type for directories).
    pub const DIRECTORY: &str = "inode/directory";

    /// The names records had before (ADR-0020, ADR-0024 before ADR-0025),
    /// still read: (new, old).
    pub const LEGACY: [(&str, &str); 3] = [(PERSON, "contact"), (EVENT, "event"), (DIRECTORY, "directory")];

    /// Whether `t` is type `kind`, under its new name or its old one.
    pub fn is(t: &str, kind: &str) -> bool {
        t == kind || LEGACY.iter().any(|(new, old)| *new == kind && t == *old)
    }

    /// Query terms finding records of `kind`, one per name it has had.
    pub fn terms(kind: &str) -> Vec<String> {
        std::iter::once(kind).chain(LEGACY.iter().filter(|(new, _)| *new == kind).map(|(_, old)| *old)).map(|t| format!("type={t}")).collect()
    }
}

/// A library's own placement setting (ADR-0014): a record of this type
/// with `copies = N` (copies of each of its files, the writer's own
/// included). Every member's node follows it, so the club decides.
pub const PLACEMENT_TYPE: &str = "vork.placement";

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u8 = 0;
pub const MAX_FRAME: usize = 256 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub v: u8,
    pub id: u32,
    pub msg: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Daemon identity and store size.
    Ping,
    /// The first message on the app socket: the app's token. Its requests are
    /// then limited to what the token allows (ADR-0004).
    Hello { token: String },
    /// Owner only: lets an application use the app socket with a new token
    /// (answered once, never stored), limited to `namespaces`, read-only
    /// unless `write`.
    /// With `device` (a node's `vork.node` address): admits that node of
    /// the user's to ask over a Link instead (ADR-0019); no token.
    /// `keys` limits its writes to those attribute keys (`exif.*` for a
    /// prefix; `@content`, `@delete`, `@create` for content, deleting and
    /// new records); empty: no limit (ADR-0023).
    AppAdd {
        name: String,
        namespaces: Vec<String>,
        write: bool,
        #[serde(default)]
        device: Option<String>,
        #[serde(default)]
        keys: Vec<String>,
    },
    /// Builds and publishes the library's blind index now, if it declares
    /// searchable keys; answers with the search capability (ADR-0019).
    NsSearch { ns: String },
    /// Queries a search node's blind index of `ns` (exact `key=value` terms
    /// on declared keys); matches are resolved against this node's records.
    SearchQuery { ns: String, node: String, terms: Vec<String> },
    /// Owner only: sends `req` to the user's own node `node` over a Link and
    /// returns its answer (it must have admitted this node as a device).
    Remote { node: String, req: Box<Request> },
    AppList,
    /// Owner only: the storage nodes this node knows (from their announces),
    /// with what placement knows of each (ADR-0014).
    StorageNodes,
    AppRemove { name: String },
    /// Like `Put`, but the file comes as an open descriptor sent with this
    /// frame (SCM_RIGHTS, Unix sockets only): the daemon reads it itself, so
    /// the bytes don't travel through the socket. Same file, same read-cap.
    PutFd {
        public: bool,
        #[serde(default)]
        compress: bool,
        #[serde(default)]
        publish: bool,
        #[serde(default)]
        record: Option<String>,
    },
    /// Like `PutFd`, on Windows: `handle` is the client's open handle to the
    /// file (its value in the client process), which the daemon duplicates
    /// from the process on the other end of the owner's pipe and reads itself.
    PutHandle {
        handle: u64,
        public: bool,
        #[serde(default)]
        compress: bool,
        #[serde(default)]
        publish: bool,
        #[serde(default)]
        record: Option<String>,
    },
    /// Chunk, encrypt and pin `data`; returns its read-cap.
    Put {
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        /// Convergent public scheme (network-wide dedup) instead of a fresh personal secret.
        public: bool,
        /// Compress data chunks before encryption (reveals compressibility via size class).
        #[serde(default)]
        compress: bool,
        /// Serve to anyone without proof (like hosting a micron page). Otherwise only
        /// holders of the read-cap can fetch it from this node.
        #[serde(default)]
        publish: bool,
        /// Record this file is a version of (ADR-0008: one secret per record, so
        /// versions dedup and different records never share CIDs). None: one-off.
        #[serde(default)]
        record: Option<String>,
    },
    /// Read the file behind `cap`: local store first, then the given nodes.
    Get {
        cap: String,
        /// vorkd destination hashes (hex). Empty: local store only.
        from: Vec<String>,
        links_per_node: usize,
        batch: usize,
    },
    /// What of `cap` is held locally.
    Status { cap: String },
    /// Bytes `offset..offset + len` of `cap` (clamped to the file). Chunks the
    /// range needs that aren't here are fetched from the peers of library
    /// `ns` and the file's known holders, for at most `wait_ms`; then it fails
    /// rather than hang (offline semantics, ADR-0002).
    ReadRange {
        cap: String,
        #[serde(default)]
        ns: Option<String>,
        offset: u64,
        len: u64,
        wait_ms: u64,
    },
    /// Seek `cap` in the background until it's complete (ADR-0010): ask the
    /// given nodes now, and again whenever they announce, with back-off.
    Want {
        cap: String,
        /// vorkd destination hashes (hex) to ask.
        from: Vec<String>,
    },
    /// Keep own file `cap` on other nodes (ADR-0011): offer each a signed
    /// lease over its chunks; they pull the chunks and return receipts. The
    /// daemon renews the leases and checks storage proofs from then on.
    Replicate {
        cap: String,
        /// vorkd destination hashes (hex) of the holders.
        to: Vec<String>,
    },
    /// This node no longer needs `cap` kept (ADR-0014): stop seeking it, stop
    /// renewing its leases (holders release it when they run out), and make
    /// its local chunks evictable, except those other needed files share.
    Forget { cap: String },
    /// Creates a channel this node writes (ADR-0015); returns its address.
    ChannelCreate { name: String },
    /// Publishes `data` as the channel's next version: followers update to it.
    ChannelPublish {
        name: String,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        #[serde(default)]
        compress: bool,
    },
    /// Publishes a snapshot of library `ns` as the channel's next version
    /// (ADR-0016): followers rebuild the library and fetch its content.
    ChannelPublishNs { name: String, ns: String },
    /// Follows a channel: keeps its latest version here, asking these nodes for updates.
    Follow { address: String, from: Vec<String> },
    /// Channels written and followed here.
    Channels,
    /// The libraries with records here (own, joined and followed).
    Namespaces,
    /// Creates a record in library `ns` (ADR-0016); `data` becomes its content block.
    RecordCreate {
        ns: String,
        attrs: Vec<(String, AttrValue)>,
        #[serde(default, with = "serde_bytes")]
        data: Option<Vec<u8>>,
    },
    /// Sets and unsets attributes of a record; `data`, if given, replaces its
    /// content (and `size`), in the same commit.
    RecordSet {
        ns: String,
        id: String,
        attrs: Vec<(String, AttrValue)>,
        unset: Vec<String>,
        #[serde(default, with = "serde_bytes")]
        data: Option<Vec<u8>>,
    },
    RecordGet { ns: String, id: String },
    RecordDelete { ns: String, id: String },
    /// Waits until library `ns` changes (a local write, or other members'
    /// writes merged in), for at most `timeout_ms`. `since` is the change
    /// count from the previous answer (0 at first: answers at once). The
    /// answer is the current count; equal to `since` means nothing changed.
    Watch { ns: String, since: u64, timeout_ms: u64 },
    /// A live query (ADR-0019): waits, for at most `timeout_ms`, until the
    /// answer to `terms` on `ns` differs from the one whose digest is `since`
    /// ("" at first: answers at once), then answers with the records and
    /// their digest. Unchanged at the end of the wait: the digest without
    /// records. Over a Link (`--via`) only a changed answer travels.
    LiveQuery { ns: String, terms: Vec<String>, since: String, timeout_ms: u64 },
    /// Opens a live view (ADR-0041): the records of `libraries` matching
    /// `terms`, ordered by `order` (attribute names, `-` prefix for
    /// descending), kept by the daemon so later `ViewRead`/`ViewWait` answer
    /// windows of it. `keys` names the attributes each row carries (`prefix*`
    /// by prefix; `*`: all; empty: none, the record ID and the row's sort
    /// key only); `blocks` asks for the content blocks too. Opens of the same
    /// definition share one live view, each with its own id and keys. Answers `View` with
    /// the first `window`.
    ViewOpen {
        libraries: Vec<String>,
        terms: Vec<String>,
        order: Vec<String>,
        keys: Vec<String>,
        #[serde(default)]
        blocks: bool,
        window: WindowSpec,
    },
    /// Another window of view `view`.
    ViewRead { view: u64, window: WindowSpec },
    /// Waits, for at most `timeout_ms`, until view `view` is past `version`,
    /// then answers `ViewChanged` (rows in `window` come with their ops).
    ViewWait { view: u64, version: u64, window: WindowSpec, timeout_ms: u64 },
    ViewClose { view: u64 },
    /// Opens a group view (ADR-0041): the records of `libraries` matching
    /// `terms`, grouped by the value of `key` (`"a|b"`: the first attribute
    /// present; `bucket` coarsens it, e.g. dates to years), the groups
    /// ordered by value (`desc` reverses). `order` orders the records inside
    /// a group (the group's `first` is the first of them). `keys` names the
    /// attributes the `first` rows carry, as for `ViewOpen` (`prefix*` by
    /// prefix; `*`: all; empty: the record ID and sort key only); `blocks`
    /// asks for the `first` rows' content blocks too. Answers `Groups`.
    GroupOpen {
        libraries: Vec<String>,
        terms: Vec<String>,
        key: String,
        bucket: String,
        order: Vec<String>,
        desc: bool,
        keys: Vec<String>,
        #[serde(default)]
        blocks: bool,
        window: WindowSpec,
    },
    GroupRead { view: u64, window: WindowSpec },
    GroupWait { view: u64, version: u64, window: WindowSpec, timeout_ms: u64 },
    GroupClose { view: u64 },
    /// What changed in library `ns` since change count `since` (a `Watch`
    /// answer's): the records changed, as they are now, and the IDs of those
    /// gone, so a front end updates what it shows instead of reading the
    /// library again. Answers `ChangesSince` without records when the node
    /// can't say (`since` is from before it started, or too long ago): then
    /// read it all. With `terms`, as a query's answer: records changed
    /// that no longer match them are among those gone.
    Changes {
        ns: String,
        since: u64,
        #[serde(default)]
        terms: Vec<String>,
    },
    /// Starts writing record `id`'s content in place, without sending it whole:
    /// a write session (`WriteAt`, `WriteRead`, `WriteTruncate`, then
    /// `WriteCommit` or `WriteAbort`). The daemon spools written ranges to
    /// disk; unwritten ranges keep the record's current content (or none, with
    /// `truncate`). Answers with the session and the content's current size.
    WriteBegin { ns: String, id: String, truncate: bool },
    WriteAt {
        session: u64,
        offset: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// Reads the session's content as it would be committed now.
    WriteRead { session: u64, offset: u64, len: u64 },
    WriteTruncate { session: u64, size: u64 },
    /// Stores the new content (streamed, never whole in memory) and commits
    /// it with `attrs` as one version.
    WriteCommit { session: u64, attrs: Vec<(String, AttrValue)> },
    WriteAbort { session: u64 },
    /// Several changes as one commit (one version): other members see all of
    /// them or none. Returns the created and changed records, in step order.
    Transaction { ns: String, steps: Vec<TxStep> },
    /// Records matching every term (`key=value`, `key>n`, `key^=prefix`, `has:key`, …),
    /// now or as of version `at` of the library.
    Query {
        ns: String,
        terms: Vec<String>,
        #[serde(default)]
        at: Option<u64>,
    },
    /// Every version of a record, newest first (ADR-0006: every modification is a version).
    RecordHistory { ns: String, id: String },
    /// The library's address: lets others read it, and join it if granted (ADR-0017).
    NsAddress { ns: String },
    /// Announces public library `ns` on the network, or stops (ADR-0029):
    /// `name` and `about` as others will see them (the name defaults to `ns`).
    NsAnnounce {
        ns: String,
        on: bool,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        about: Option<String>,
    },
    /// Public libraries heard announced on the network (ADR-0029), newest first.
    HeardLibraries,
    /// Leaves library `ns` on this node: it is hidden at once, and in the
    /// background its records, keys and settings go, and the files only it
    /// used become evictable. Others' copies and other
    /// members aren't touched. A library created here is refused unless
    /// `mine` (if no one else holds it, leaving deletes it).
    NsLeave {
        ns: String,
        #[serde(default)]
        mine: bool,
    },
    /// Deletes library `ns` everywhere (ADR-0034): every record is deleted
    /// and a `vork.deleted` record written, so each member's node, seeing
    /// it from one who held `grant`, hides the library, lets its content go
    /// and leaves it after a while. Only a member holding `grant`.
    NsDelete { ns: String },
    /// Joins another's library under local name `ns`, with a new writer key
    /// (returned; the creator grants it). `from`: other members' nodes.
    /// `lazy`: hold only the records needed (those changed since the
    /// checkpoint, those asked for), fetched on demand (ADR-0018).
    NsJoin {
        ns: String,
        address: String,
        from: Vec<String>,
        #[serde(default)]
        lazy: bool,
    },
    /// Grants a writer key `write` (and `grant` if asked); `from`: its node, to sync with.
    /// `keys` limits the writer to those attribute keys (`@content`,
    /// `@delete` for content and deletion); `until` (ms since the epoch) ends
    /// the grant. Both empty: no limits.
    NsGrant {
        ns: String,
        writer: String,
        grant: bool,
        from: Vec<String>,
        #[serde(default)]
        keys: Vec<String>,
        #[serde(default)]
        until: Option<u64>,
    },
    NsRevoke { ns: String, writer: String },
    NsInfo { ns: String },
    /// What this node keeps of the library's content (ADR-0005): `all`, or
    /// `rules` (records tagged `keep`/`keep:<device>` or matched by a keep rule).
    NsKeep { ns: String, mode: String },
    /// Writes a checkpoint of the library now and, if this node holds
    /// `grant`, names it in its chain for new members (ADR-0018).
    NsCheckpoint { ns: String },
    /// Declares this node's commits whose operations file nobody holds any
    /// more lost (`lost` operations in its chain), so the other members stop
    /// waiting for them; what a member or holder still gives back is kept.
    NsLost { ns: String },
    /// Fetches the library's whole history and checks the checkpoint this
    /// node started from against it (ADR-0018).
    NsVerify { ns: String },
    /// Rebuilds the library's merge state from its checkpoint and chains
    /// here (ADR-0042, "Repair"), aside, and swaps it in; answers
    /// (`Verified`) once it is in.
    LibraryRepair { ns: String },
    /// Makes a new library `name` a share of `source` (ADR-0021): the
    /// records matching `terms` (or the records `ids`), without the
    /// attributes `omit` names (`exif:gps*` for a prefix), kept up to date by
    /// the owner's nodes that hold both. The definition is a
    /// `type = vork.share` record in `source`; members of the share don't
    /// see it. Answers with the share library.
    ShareCreate {
        source: String,
        name: String,
        terms: Vec<String>,
        #[serde(default)]
        ids: Vec<String>,
        /// Attributes to leave out (`key`, or a prefix `key*`). A default
        /// one (`geo`) written `-geo` is kept instead.
        #[serde(default)]
        omit: Vec<String>,
    },
    /// Ends a share: deletes its definition `id` from `source`, so updates
    /// stop. What members already have stays theirs.
    ShareDelete { source: String, id: String },
    /// Makes an invitation to write to `ns` (ADR-0020): a `vork:invite/…`
    /// link the first recipient redeems for a grant (`grant` too if asked,
    /// limited to `keys` and `until` if given). It expires after
    /// `expires_ms` (default a day). Answers with the link.
    InviteCreate {
        ns: String,
        /// A reader (a member who doesn't write); `grant` is then ignored.
        #[serde(default)]
        read: bool,
        #[serde(default)]
        grant: bool,
        #[serde(default)]
        keys: Vec<String>,
        #[serde(default)]
        until: Option<u64>,
        #[serde(default)]
        expires_ms: Option<u64>,
        #[serde(default)]
        q: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    /// The invitations this node made for `ns`, pending and spent.
    InviteList { ns: String },
    /// Withdraws a pending invitation.
    InviteCancel { ns: String, id: String },
    /// Accepts an invitation link: joins its library as `ns` (reading at
    /// once) and redeems it with the creator's node, now or, if that node
    /// isn't reachable, on later syncs until it expires.
    InviteAccept { ns: String, link: String },
    /// Owner only: stop the daemon cleanly (its store closed), as SIGTERM
    /// does; for Windows, where no signal reaches a console-less process.
    Stop,
    /// Owner only: makes the user's recovery kit (ADR-0033): 24 words, shown
    /// once and kept nowhere, for an identity granted in every library this
    /// node may grant in, and the keyring that lists them.
    RecoveryCreate,
    /// Owner only: recovers the user's libraries on this (fresh) node from the
    /// recovery words (ADR-0033). Answers when done, which may take minutes.
    RecoveryRestore { words: Vec<String> },
    /// A crash or trouble report (ADR-0036), from an app or the user: kept
    /// on this node until it goes into its crash library (`vork-crashlogs`
    /// by default), with the daemon's own last output added. `kind`:
    /// `app_crash`, `user`, …; `source`: who reports (an app's name);
    /// `text`: what happened (at most 256 KiB). Any app may send one.
    CrashReport { kind: String, source: String, text: String },
    /// The Reticulum paths to library `ns`'s nodes (its members' and the
    /// other nodes it syncs with), as this node sees them now: from its own
    /// Reticulum client, whatever implementation the shared instance is.
    NsPaths { ns: String },
}

/// The Reticulum path to one of a library's nodes (`NsPaths`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PathInfo {
    /// Its `vork.node` address (32 hex digits).
    pub node: String,
    /// The writer key it's a member's device for, if it is one.
    pub writer: Option<String>,
    /// Hops now; `None`: no path known.
    pub hops: Option<u8>,
    /// Last link setup round trip (0: never linked).
    pub rtt_ms: u32,
    /// Measured throughput, bytes per second (0: none yet).
    pub rate_bps: u32,
    /// Counted as behind a slow link (LoRa).
    pub slow: bool,
    /// When its last announce was heard (0: never).
    pub last_heard_ms: u64,
    /// Linked now.
    pub linked: bool,
    /// The owner's device it is on, by name (only for the owner's own
    /// devices, which tell each other).
    #[serde(default)]
    pub device: Option<String>,
}

/// An attribute value (ADR-0016).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum AttrValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(#[serde(with = "serde_bytes")] Vec<u8>),
    List(Vec<AttrValue>),
}

impl std::fmt::Display for AttrValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttrValue::Null => f.write_str("null"),
            AttrValue::Bool(b) => write!(f, "{b}"),
            AttrValue::Int(i) => write!(f, "{i}"),
            AttrValue::Float(x) => write!(f, "{x:?}"),
            AttrValue::Str(s) => write!(f, "{s:?}"),
            AttrValue::Bytes(b) => write!(f, "<{} bytes>", b.len()),
            AttrValue::List(items) => {
                f.write_str("[")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_str("]")
            }
        }
    }
}

/// A storage node as placement sees it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StorageNodeInfo {
    /// Its `vork.node` address (32 hex digits).
    pub node: String,
    pub hops: u8,
    pub last_heard_ms: u64,
    /// How often it says it announces.
    pub announce_s: u32,
    /// No new leases offered before this (it refused, was unreachable or slow).
    pub avoid_until_ms: u64,
    /// Last link setup round trip (0: never linked).
    pub rtt_ms: u32,
    /// Measured throughput, bytes per second (0: none yet).
    pub rate_bps: u32,
    /// Placement counts it as too slow for copies.
    pub slow: bool,
    /// It names the same site as this node (`--site`).
    #[serde(default)]
    pub same_site: bool,
    /// Its record as a holder: answers that were right and wrong.
    pub ok: u32,
    pub fail: u32,
    /// What its last announce offers: about this many more bytes of others'
    /// copies (ADR-0014; none from nodes that don't say).
    #[serde(default)]
    pub room: Option<u64>,
}

/// An application allowed on the app socket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppInfo {
    pub name: String,
    pub namespaces: Vec<String>,
    pub write: bool,
    /// The executable its token is pinned to (Linux), once used.
    pub exe: Option<String>,
    /// A device's node address, for entries that ask over a Link.
    #[serde(default)]
    pub device: Option<String>,
    /// The attribute keys it may write; empty: any.
    #[serde(default)]
    pub keys: Vec<String>,
}

/// One step of a [`Request::Transaction`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum TxStep {
    Create {
        attrs: Vec<(String, AttrValue)>,
        #[serde(default, with = "serde_bytes")]
        data: Option<Vec<u8>>,
    },
    Set {
        id: String,
        attrs: Vec<(String, AttrValue)>,
        unset: Vec<String>,
        #[serde(default, with = "serde_bytes")]
        data: Option<Vec<u8>>,
        /// New content by reference (read capabilities of files already
        /// stored), instead of `data`: e.g. another record's content.
        #[serde(default)]
        blocks: Option<Vec<String>>,
    },
    Delete {
        id: String,
    },
}

/// A multi-writer library as this node sees it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NsView {
    pub name: String,
    pub address: String,
    /// This node's writer key for it (64 hex digits).
    pub own_writer: String,
    /// Writers with their rights ("grant", "write"), from the merged grants.
    pub writers: Vec<(String, Vec<String>)>,
    pub records: usize,
    pub peers: usize,
    /// The latest checkpoint kept here (a read capability), if any.
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// This device's name for keep tags and rules.
    #[serde(default)]
    pub device: String,
    /// "all" or "rules".
    #[serde(default)]
    pub keep: String,
    /// Files kept here (pulled because they're kept: `all`, or by rules).
    #[serde(default)]
    pub kept: usize,
    /// Of those, the ones whole here already (the rest still being fetched);
    /// None from a vorkd that doesn't say.
    #[serde(default)]
    pub kept_here: Option<usize>,
    /// Joined and still looking for its state (a first sync).
    #[serde(default)]
    pub syncing: bool,
    /// Only the records needed are held here, fetched on demand.
    #[serde(default)]
    pub lazy: bool,
    /// Announced on the network as a public library (ADR-0029).
    #[serde(default)]
    pub announced: bool,
    /// Each writer's node, as it said (`[writer, node]`, hex): whose device
    /// a member is (a contact's node).
    #[serde(default)]
    pub nodes: Vec<(String, String)>,
    /// Which of those nodes are on the owner's own devices, by the device's
    /// name (`[node, device name]`, hex): the devices tell each other.
    #[serde(default)]
    pub devices: Vec<(String, String)>,
    /// When another node holding it last answered a sync (ms since the Unix
    /// epoch); None if none has yet.
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    /// How much of the kept files' content is here, part by part: the
    /// library's bytes in order, cut into up to [`KEPT_MAP_PARTS`] equal
    /// parts, each a digit `0` (none here) to `8` (all here). For a bar
    /// in segments; None when nothing is kept or from an older vorkd.
    #[serde(default)]
    pub kept_map: Option<String>,
    /// What a sync is fetching of the library's index now (its history and
    /// records, before its files): for a progress bar. None when nothing
    /// is being fetched, or from an older vorkd.
    #[serde(default)]
    pub index: Option<IndexProgress>,
}

/// How far a sync has fetched a library's index ([`NsView::index`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IndexProgress {
    /// What it does, as a sentence for the user ("Fetching its records").
    pub step: String,
    /// How many parts of this step are here.
    pub done: u64,
    /// Of how many, when known (it may grow while the step learns more).
    #[serde(default)]
    pub total: Option<u64>,
}

impl IndexProgress {
    /// The step done, 0.0 to 1.0, when its total is known.
    pub fn fraction(&self) -> Option<f64> {
        self.total.filter(|t| *t > 0).map(|t| (self.done as f64 / t as f64).min(1.0))
    }

    /// "Fetching its records: 1 200 of 5 400", or without a total.
    pub fn text(&self) -> String {
        match self.total {
            Some(t) => format!("{}: {} of {}", self.step, self.done, t),
            None if self.done > 0 => format!("{}: {}", self.step, self.done),
            None => self.step.clone(),
        }
    }
}

/// The parts of [`NsView::kept_map`].
pub const KEPT_MAP_PARTS: usize = 256;

/// [`NsView::kept_map`] from the kept files in order: (size, whole here).
/// An empty file counts as one byte, so a library of empty files still shows.
pub fn kept_map(files: &[(u64, bool)]) -> Option<String> {
    let total: u64 = files.iter().map(|(n, _)| (*n).max(1)).sum();
    if total == 0 {
        return None;
    }
    let parts = (KEPT_MAP_PARTS as u64).min(total);
    let (mut here, mut at) = (vec![0u64; parts as usize], 0u64);
    for (n, whole) in files {
        let end = at + (*n).max(1);
        if *whole {
            // Its bytes [at, end) spread over the parts they fall in.
            let mut p = at * parts / total;
            while p < parts {
                let (from, to) = (p * total / parts, (p + 1) * total / parts);
                if from >= end {
                    break;
                }
                here[p as usize] += end.min(to) - at.max(from);
                p += 1;
            }
        }
        at = end;
    }
    Some(
        here.iter()
            .enumerate()
            .map(|(p, h)| {
                let size = (p as u64 + 1) * total / parts - p as u64 * total / parts;
                // 8 only when all of it is here, 0 only when none is.
                let level = if *h >= size { 8 } else if *h == 0 { 0 } else { (h * 8 / size).clamp(1, 7) };
                char::from(b'0' + level as u8)
            })
            .collect(),
    )
}

fn yes() -> bool {
    true
}

impl NsView {
    /// Coming in: its first sync, or files kept not all here yet.
    pub fn coming(&self) -> bool {
        self.syncing || self.index.is_some() || self.kept_here.is_some_and(|h| h < self.kept)
    }
}

/// An invitation this node made (ADR-0020).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InviteInfo {
    /// Its ID (64 hex digits), for `InviteCancel`.
    pub id: String,
    /// False: a reader's.
    #[serde(default = "yes")]
    pub write: bool,
    pub grant: bool,
    pub keys: Vec<String>,
    pub until: Option<u64>,
    pub expires: u64,
    /// Redeemed already.
    pub spent: bool,
}

/// One version of a library as seen by one record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub version: u64,
    pub time_ms: u64,
    /// The record at that version; None: it didn't exist (or was deleted).
    pub record: Option<RecordView>,
}

/// A record as the API shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordView {
    /// 32 hex digits.
    pub id: String,
    pub attrs: Vec<(String, AttrValue)>,
    /// Read-caps of its content blocks.
    pub blocks: Vec<String>,
}

/// Which part of a view a request wants (ADR-0041).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WindowSpec {
    /// `len` rows from position `pos`.
    Start { pos: u64, len: u64 },
    /// The last `len` rows.
    End { len: u64 },
    /// `len` rows after the row `library`/`id`. `key` is that row's sort key
    /// (`ViewRow::key`), so an anchor whose record was removed still finds
    /// its place.
    After {
        library: String,
        id: String,
        len: u64,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "serde_bytes")]
        key: Option<Vec<u8>>,
    },
    /// `len` rows before the row `library`/`id`; `key` as for `After`.
    Before {
        library: String,
        id: String,
        len: u64,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "serde_bytes")]
        key: Option<Vec<u8>>,
    },
}

/// A row of a view: the record and the library it is in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewRow {
    pub library: String,
    pub record: RecordView,
    /// The row's composed sort key: pass it back as an anchor's `key`.
    #[serde(default, with = "serde_bytes")]
    pub key: Vec<u8>,
}

/// One change to a view's rows. Ops are sequential: apply them in order,
/// each position counted after the earlier ops. `row` is present only when
/// `pos` is inside the window the wait named. Rows that end up inside your
/// window may come without data (a later op moves them in), or a row may
/// slide into the window with no op of its own (an insert or remove before
/// the window shifts it): read those positions again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ViewOp {
    Insert { pos: u64, row: Option<ViewRow> },
    Remove { pos: u64 },
    Update { pos: u64, row: Option<ViewRow> },
}

/// A group of a group view: its value, how many records it holds, and the
/// first of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupRow {
    pub value: String,
    pub count: u64,
    pub first: ViewRow,
}

/// One change to a group view's groups. Ops apply in order, each position
/// counted after the earlier ops. `Upsert` replaces the group at `pos` if
/// that group has the same `value`, else inserts `group` at `pos`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GroupOpView {
    Upsert { pos: u64, group: GroupRow },
    Remove { pos: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    /// A new recovery kit: its words (shown once), and the libraries it covers and doesn't.
    RecoveryKit { words: Vec<String>, covered: Vec<String>, not_covered: Vec<String> },
    /// The libraries a recovery brought back.
    RecoveryRestored { libraries: Vec<String> },
    /// The paths to a library's nodes (`NsPaths`).
    Paths { paths: Vec<PathInfo> },
    /// What changed since a change count (`Changes`): the count now, the
    /// records changed (none: read the library again) and those gone.
    ChangesSince { count: u64, records: Option<Vec<RecordView>>, gone: Vec<String> },
    /// A window of a view: `rows` from position `start` of `total`, at `version`.
    View { view: u64, version: u64, total: u64, start: u64, rows: Vec<ViewRow> },
    /// A view moved on: its new `version` and `total`, and the `ops` that
    /// take the previous version to it; none: too much changed (or the view
    /// lost track), read the window again.
    ViewChanged { version: u64, total: u64, ops: Option<Vec<ViewOp>> },
    /// A window of a group view.
    Groups { view: u64, version: u64, total: u64, start: u64, groups: Vec<GroupRow> },
    GroupsChanged { version: u64, total: u64, ops: Option<Vec<GroupOpView>> },
    /// A live query's answer: `records` when it changed, else none.
    LiveRecords { digest: String, records: Option<Vec<RecordView>> },
    Pong {
        node: String,
        chunks: u64,
        #[serde(default)]
        usage: Option<StoreUsage>,
    },
    Put {
        cap: String,
    },
    Get {
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        stats: GetStats,
    },
    Status(Status),
    Channel {
        address: String,
    },
    Published {
        seq: u64,
        cap: String,
    },
    Channels {
        own: Vec<ChannelInfo>,
        follows: Vec<FollowInfo>,
    },
    Heard {
        libraries: Vec<HeardLibrary>,
    },
    Records {
        records: Vec<RecordView>,
    },
    History {
        entries: Vec<HistoryEntry>,
    },
    Namespace(NsView),
    Range {
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    Changed {
        /// The library's change count on this node.
        count: u64,
    },
    Session {
        session: u64,
        size: u64,
    },
    Names {
        names: Vec<String>,
    },
    Done,
    AppToken {
        token: String,
    },
    /// A blind index search: matching records held here, the IDs of matches
    /// not held here yet, and when the index was built.
    Searched {
        records: Vec<RecordView>,
        unresolved: Vec<String>,
        as_of_ms: u64,
    },
    Apps {
        apps: Vec<AppInfo>,
    },
    StorageNodes {
        nodes: Vec<StorageNodeInfo>,
    },
    Verified {
        ok: bool,
        detail: String,
    },
    Link {
        link: String,
    },
    Invites {
        invites: Vec<InviteInfo>,
    },
    Error {
        message: String,
    },
}

/// A channel this node writes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelInfo {
    pub name: String,
    pub address: String,
    pub seq: u64,
}

/// A public library heard announced (ADR-0029).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HeardLibrary {
    pub name: String,
    pub about: String,
    /// Its address, for `NsJoin` (empty when the announce is too new to read).
    pub address: String,
    /// What it holds: record types and counts, most first.
    pub has: Vec<(String, u64)>,
    /// west, south, east, north
    pub bounds: Option<[f64; 4]>,
    pub seq: u64,
    /// The announce's version and the library's format, and whether this node
    /// reads both (ADR-0030): if not, it says it needs a newer vØrk storage.
    pub v: u32,
    pub fmt: u32,
    pub readable: bool,
    /// The node that announced it, how far, and when last heard.
    pub node: String,
    pub hops: u8,
    pub heard_ms: u64,
    /// The library here, if already joined (or our own).
    pub here: Option<String>,
}

/// A channel this node follows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FollowInfo {
    pub address: String,
    pub seq: u64,
    /// Read-cap of the version kept here.
    pub current: Option<String>,
    /// That version is completely local.
    pub complete: bool,
    /// The local library a snapshot version is rebuilt into.
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Disk usage per tier and the resolved budget (ADR-0012), in bytes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoreUsage {
    pub pinned: u64,
    pub leased: u64,
    pub cache: u64,
    pub spare: u64,
    pub store_limit: u64,
    pub reserve: u64,
    pub cache_max: u64,
    pub disk_total: u64,
    pub disk_available: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetStats {
    pub chunks: usize,
    pub from_local: usize,
    pub requests: usize,
    pub retries: usize,
    pub network_bytes: u64,
    pub links: usize,
    /// Time spent finding paths and opening links.
    pub connect_millis: u64,
    /// Time spent fetching (local store and network).
    pub millis: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    pub size: u64,
    /// Data chunks held locally.
    pub local_chunks: usize,
    /// Total data chunks, if every manifest node is held locally.
    pub total_chunks: Option<usize>,
    /// Manifest nodes needed to see the whole tree but not held locally.
    pub missing_nodes: usize,
    /// Still being sought in the background.
    #[serde(default)]
    pub seeking: bool,
    /// Peers known to ask for it.
    #[serde(default)]
    pub holders_known: usize,
    /// Other nodes seen holding some or all of it in the last hour (the
    /// holder map: `have` answers), whether or not it was leased to them.
    #[serde(default)]
    pub holders_seen: usize,
    /// Nodes this daemon leased the file to.
    #[serde(default)]
    pub leased_to: usize,
    /// Of those, nodes with a valid receipt for every lease and no failed
    /// storage proof: confirmed copies besides this one.
    #[serde(default)]
    pub replicas: usize,
    /// The only known holders are behind slow links (LoRa) and the rest would
    /// take about this many seconds over them: only manifest nodes are fetched,
    /// the rest waits for a faster path (ADR-0014).
    #[serde(default)]
    pub slow_link_wait_secs: Option<u64>,
    /// The nodes it's leased to: which, whether confirmed, whether at this
    /// node's site.
    #[serde(default)]
    pub holders: Vec<FileHolder>,
}

/// A node holding a copy of a file for this one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileHolder {
    /// Its `vork.node` address (32 hex digits).
    pub node: String,
    /// A valid receipt for every lease, no failed storage proof.
    pub confirmed: bool,
    pub same_site: bool,
}

impl Status {
    pub fn complete(&self) -> bool {
        self.total_chunks == Some(self.local_chunks)
    }
}

/// The vØrk node's socket (`api.sock`, `control.sock`) where vork-api 0.7.0
/// doesn't look for it: Haiku's vork package keeps the node's state in
/// `~/config/settings/vork/state`. None elsewhere, when `var` (`VORK_API`,
/// `VORK_CONTROL`) names one, or when it isn't there; vork-api's own choice
/// then.
pub fn node_socket(var: &str, name: &str) -> Option<String> {
    if !cfg!(target_os = "haiku") || std::env::var_os(var).is_some() {
        return None;
    }
    let p = PathBuf::from(std::env::var_os("HOME")?).join("config/settings/vork/state").join(name);
    p.exists().then(|| p.to_string_lossy().into_owned())
}

/// Where the daemon keeps its store (and endpoint) unless told otherwise:
/// `$VORK_STORE`, else `$XDG_DATA_HOME/vork-storage` or
/// `~/.local/share/vork-storage` (Unix), `%LOCALAPPDATA%\vork-storage`
/// (Windows), `~/config/var/vork-storage` (Haiku, its place for data a
/// program keeps): apart from the vØrk node's own files.
pub fn default_store_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VORK_STORE") {
        return dir.into();
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| ".".into());
        base.join("vork-storage")
    }
    #[cfg(target_os = "haiku")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/boot/home".into());
        home.join("config/var/vork-storage")
    }
    #[cfg(not(any(windows, target_os = "haiku")))]
    {
        if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(data).join("vork-storage");
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
        home.join(".local/share/vork-storage")
    }
}

/// The local endpoint for the daemon owning `store`.
/// The app socket: applications connect here with a token (`Hello`) and get
/// only what it allows (ADR-0004). The owner's endpoint is [`endpoint`].
pub fn app_endpoint(store: &Path) -> String {
    #[cfg(windows)]
    {
        endpoint(store).replace(r"\\.\pipe\vork-", r"\\.\pipe\vork-apps-")
    }
    #[cfg(not(windows))]
    {
        store.join("apps.sock").to_string_lossy().into_owned()
    }
}

/// What a starting vorkd is doing before its local API answers, so the
/// apps can say so rather than "not running" (opening the store can take
/// minutes after an unclean stop). vorkd keeps it in `<store>/starting`
/// and removes it once it serves.
#[derive(Debug, Clone, PartialEq)]
pub struct Starting {
    /// The step, in words ("opening the store").
    pub step: String,
    /// How far the step is (0.0 to 1.0), when it's known.
    pub progress: Option<f64>,
    /// When the step began (ms since the Unix epoch).
    pub since_ms: u64,
}

fn starting_file(store: &Path) -> PathBuf {
    store.join("starting")
}

/// The step a vorkd starting on `store` is at; `None` if none is (it
/// serves, or isn't running: a file left by one that stopped while starting
/// is ignored where its process can be checked).
pub fn starting(store: &Path) -> Option<Starting> {
    let text = std::fs::read_to_string(starting_file(store)).ok()?;
    let mut lines = text.lines();
    let pid: u32 = lines.next()?.parse().ok()?;
    if cfg!(any(target_os = "linux", target_os = "android")) && !Path::new(&format!("/proc/{pid}")).exists() {
        return None;
    }
    let since_ms = lines.next()?.parse().ok()?;
    let progress = lines.next()?.parse().ok();
    Some(Starting { step: lines.collect::<Vec<_>>().join(" "), progress, since_ms })
}

/// Says (as vorkd) which step starting is at.
pub fn set_starting(store: &Path, step: &str, progress: Option<f64>, since_ms: u64) {
    let progress = progress.map(|p| format!("{p:.3}")).unwrap_or_default();
    let _ = std::fs::write(starting_file(store), format!("{}\n{since_ms}\n{progress}\n{step}\n", std::process::id()));
}

/// Says (as vorkd) that starting is over.
pub fn clear_starting(store: &Path) {
    let _ = std::fs::remove_file(starting_file(store));
}

pub fn endpoint(store: &Path) -> String {
    #[cfg(windows)]
    {
        let abs = std::path::absolute(store).unwrap_or_else(|_| store.to_path_buf());
        let key = abs.to_string_lossy().to_lowercase();
        // FNV-1a: stable across processes and Rust versions.
        let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
        format!(r"\\.\pipe\vork-{hash:016x}")
    }
    #[cfg(not(windows))]
    {
        store.join("vork.sock").to_string_lossy().into_owned()
    }
}

pub async fn write_frame<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), msg: &T) -> io::Result<()> {
    let body = rmp_serde::to_vec_named(msg).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "message exceeds MAX_FRAME"));
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await
}

/// Reads one frame; `Ok(None)` on a clean end of stream.
pub async fn read_frame<T: for<'de> Deserialize<'de>>(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame exceeds MAX_FRAME"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    rmp_serde::from_slice(&body).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(not(windows))]
type Stream = tokio::net::UnixStream;

/// A connection to the local vorkd.
pub struct Client {
    stream: Stream,
    next_id: u32,
    /// Send every request to this own node over a Link (ADR-0019).
    via: Option<String>,
}

#[derive(Debug)]
pub enum ClientError {
    /// No daemon at the endpoint (not running, or another store).
    NotRunning(String, io::Error),
    Io(io::Error),
    Daemon(String),
    Unexpected,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning(at, e) => write!(f, "no vorkd at {at} ({e}); start it first"),
            ClientError::Io(e) => write!(f, "local API: {e}"),
            ClientError::Daemon(m) => write!(f, "vorkd: {m}"),
            ClientError::Unexpected => f.write_str("unexpected response from vorkd"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Opens the daemon's pipe. While it takes one connection and makes the
/// next instance, a client finds every instance busy (ERROR_PIPE_BUSY):
/// tried again a moment later, for up to two seconds, as Tokio's named pipe
/// documentation does. Several programs connecting at once (the utility,
/// Cloud Files, an app) failed with "All pipe instances are busy".
#[cfg(windows)]
async fn open_pipe(at: &str) -> io::Result<Stream> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut tries = 0;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(at) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 40 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            r => return r,
        }
    }
}

/// Waits until one of several libraries changes, for at most `timeout`:
/// the first that did, with its change count now; `None` if none did in
/// time. Each watch is `(a connection of its own, the library, its change
/// count as known)`. vorkd answers a watch the moment its library changes
/// (a write here, or other members' writes merged in), so an app waiting
/// on this sees a change at once, with no asking every few seconds.
/// Query answers kept, and brought up to date with what changed since
/// (`Changes`) instead of asked again whole: a front end that reads a
/// large library again on every change reads only what changed. With a
/// vorkd from before `Changes`, each query is asked whole, as before.
#[derive(Default)]
pub struct QueryCache {
    /// By library and terms: the change count of the answer, and its records by ID.
    answers: std::collections::HashMap<(String, Vec<String>), (u64, std::collections::BTreeMap<String, RecordView>)>,
    /// Least recently used first, to forget beyond `QUERY_CACHE_MAX`.
    order: Vec<(String, Vec<String>)>,
    /// The vorkd doesn't know `Changes` (one from before it closes the
    /// connection on it): every query is asked whole.
    no_changes: bool,
    /// An answer changed since the cache was last written to its file.
    dirty: bool,
}

/// What a [`QueryCache`] keeps in its file (ADR-0040).
#[derive(Serialize, Deserialize)]
struct SavedQueries {
    answers: Vec<(String, Vec<String>, u64, Vec<RecordView>)>,
    order: Vec<(String, Vec<String>)>,
}

/// The file the shared cache is kept in, if any.
static QUERY_FILE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
/// The file was named and not read yet.
static QUERY_FILE_UNREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads the named file into the shared cache, once, if the cache is still empty.
fn read_query_file_once() {
    if !QUERY_FILE_UNREAD.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let Some(path) = QUERY_FILE.lock().unwrap().clone() else { return };
    let mut cache = query_cache_cell().lock().unwrap();
    if cache.answers.is_empty()
        && let Some(loaded) = load_query_file(&path)
    {
        *cache = loaded;
    }
}

/// Keeps the shared query cache ([`shared_query_cache`]) in `path`, so an
/// app's next start asks vorkd only what changed since (ADR-0040): read now
/// if the cache is still empty, then written while answers change (every
/// 5 s at most) and on [`flush_query_cache`]. Android apps name a file in
/// their cache folder; desktop programs get one by default.
pub fn keep_query_cache(path: std::path::PathBuf) {
    *QUERY_FILE.lock().unwrap() = Some(path);
    // Read at the first use, not here: an app names the file on its main
    // thread, and Photos' file is tens of MB.
    QUERY_FILE_UNREAD.store(true, std::sync::atomic::Ordering::SeqCst);
    static WRITER: std::sync::Once = std::sync::Once::new();
    WRITER.call_once(|| {
        let _ = std::thread::Builder::new().name("query-cache".into()).spawn(|| {
            loop {
                std::thread::sleep(QUERY_FILE_EVERY);
                flush_query_cache();
            }
        });
    });
}

/// How often the shared cache is written while its answers change: a write
/// is the whole file (tens of MB for Photos), so not often; a file a while
/// old is still right, only further behind.
const QUERY_FILE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Writes the shared query cache to its file now, if it changed.
pub fn flush_query_cache() {
    let Some(path) = QUERY_FILE.lock().unwrap().clone() else { return };
    // Encoded under the lock, written outside it: queries don't wait on the disk.
    let bytes = {
        let mut cache = query_cache_cell().lock().unwrap();
        if !cache.dirty {
            return;
        }
        cache.dirty = false;
        cache.to_bytes()
    };
    if let Err(e) = write_query_file(&path, &bytes) {
        eprintln!("query cache {}: {e}", path.display());
    }
}

/// A cache read from `path`; none if it's missing or won't decode.
fn load_query_file(path: &std::path::Path) -> Option<QueryCache> {
    QueryCache::from_bytes(&std::fs::read(path).ok()?)
}

/// Writes `bytes` to `path` whole: to a name of this process's, then renamed.
fn write_query_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// The default cache file of a desktop program: `<cache dir>/vork/<program>-queries.bin`.
#[cfg(not(target_os = "android"))]
fn default_query_file() -> Option<std::path::PathBuf> {
    let program = std::env::current_exe().ok()?.file_stem()?.to_string_lossy().into_owned();
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let dir = if cfg!(windows) {
        env("LOCALAPPDATA")?
    } else if cfg!(target_os = "haiku") {
        env("HOME")?.join("config/cache")
    } else {
        env("XDG_CACHE_HOME").or_else(|| env("HOME").map(|h| h.join(".cache")))?
    };
    Some(dir.join("vork").join(format!("{program}-queries.bin")))
}

/// One [`QueryCache`] for the whole program: its threads (each with a
/// connection and runtime of its own) share what they read.
pub fn shared_query_cache() -> &'static std::sync::Mutex<QueryCache> {
    static DEFAULT: std::sync::Once = std::sync::Once::new();
    let cache = query_cache_cell();
    // A desktop program keeps it in its default file, unless it named one.
    #[cfg(not(target_os = "android"))]
    if !cfg!(test) {
        DEFAULT.call_once(|| {
            if QUERY_FILE.lock().unwrap().is_none()
                && let Some(path) = default_query_file()
            {
                keep_query_cache(path);
            }
        });
    }
    #[cfg(target_os = "android")]
    let _ = &DEFAULT;
    read_query_file_once();
    cache
}

/// The shared cache itself, without the default file (which [`keep_query_cache`] uses).
fn query_cache_cell() -> &'static std::sync::Mutex<QueryCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<QueryCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The most query answers a [`QueryCache`] keeps.
const QUERY_CACHE_MAX: usize = 32;

impl QueryCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Its answers as kept in a file (ADR-0040).
    pub fn to_bytes(&self) -> Vec<u8> {
        // Encoded from references: no copy of every record (the cache's lock is held meanwhile).
        #[derive(Serialize)]
        struct Saving<'a> {
            answers: Vec<(&'a str, &'a [String], u64, Vec<&'a RecordView>)>,
            order: &'a [(String, Vec<String>)],
        }
        let saving = Saving {
            answers: self.answers.iter().map(|((ns, terms), (count, records))| (ns.as_str(), terms.as_slice(), *count, records.values().collect())).collect(),
            order: &self.order,
        };
        rmp_serde::to_vec_named(&saving).unwrap_or_default()
    }

    /// A cache from [`Self::to_bytes`]; none if they won't decode.
    pub fn from_bytes(b: &[u8]) -> Option<QueryCache> {
        let saved: SavedQueries = rmp_serde::from_slice(b).ok()?;
        let answers = saved
            .answers
            .into_iter()
            .map(|(ns, terms, count, records)| ((ns, terms), (count, records.into_iter().map(|r| (r.id.clone(), r)).collect())))
            .collect();
        Some(QueryCache { answers, order: saved.order, no_changes: false, dirty: false })
    }

    /// The records matching `terms` in `ns`, as `Query` answers them.
    pub async fn query(&mut self, c: &mut Client, ns: &str, terms: &[String]) -> Result<Vec<RecordView>, ClientError> {
        let key = (ns.to_string(), terms.to_vec());
        self.order.retain(|k| *k != key);
        self.order.push(key.clone());
        if let Some((count, records)) = self.answers.get_mut(&key).filter(|_| !self.no_changes) {
            match c.call(Request::Changes { ns: ns.into(), since: *count, terms: terms.to_vec() }).await {
                Ok(Response::ChangesSince { count: now, records: Some(changed), gone }) => {
                    let touched = !changed.is_empty() || !gone.is_empty();
                    for id in gone {
                        records.remove(&id);
                    }
                    for r in changed {
                        records.insert(r.id.clone(), r);
                    }
                    // Written again only when records changed: a count moved
                    // past changes that touched nothing here just leaves the
                    // file's count behind, and its next start asks again.
                    if touched {
                        self.dirty = true;
                    }
                    *count = now;
                    return Ok(records.values().cloned().collect());
                }
                // A vorkd from before `Changes` closes the connection on it:
                // asked whole from now on, on a new connection (the caller's).
                Err(e) => {
                    self.no_changes = true;
                    return Err(e);
                }
                Ok(_) => {}
            }
        }
        // Whole: the count first, so a change while it's read comes again.
        let count = match c.call(Request::Watch { ns: ns.into(), since: 0, timeout_ms: 0 }).await? {
            Response::Changed { count } => count,
            Response::Error { message } => return Err(ClientError::Daemon(message)),
            _ => return Err(ClientError::Unexpected),
        };
        let records = match c.call(Request::Query { ns: ns.into(), terms: terms.to_vec(), at: None }).await? {
            Response::Records { records } => records,
            Response::Error { message } => return Err(ClientError::Daemon(message)),
            _ => return Err(ClientError::Unexpected),
        };
        self.answers.insert(key, (count, records.iter().map(|r| (r.id.clone(), r.clone())).collect()));
        self.dirty = true;
        while self.order.len() > QUERY_CACHE_MAX {
            let old = self.order.remove(0);
            self.answers.remove(&old);
        }
        Ok(records)
    }
}

pub async fn watch_any(watches: Vec<(Client, String, u64)>, timeout: std::time::Duration) -> Result<Option<(String, u64)>, ClientError> {
    let timeout_ms = timeout.as_millis() as u64;
    let mut set = tokio::task::JoinSet::new();
    for (mut c, ns, since) in watches {
        set.spawn(async move {
            let answer = c.call(Request::Watch { ns: ns.clone(), since, timeout_ms }).await;
            (ns, since, answer)
        });
    }
    // The rest are dropped (their watches ended) once one answers with a change.
    while let Some(done) = set.join_next().await {
        let Ok((ns, since, answer)) = done else { continue };
        match answer? {
            Response::Changed { count } if count != since => return Ok(Some((ns, count))),
            Response::Changed { .. } => {}
            Response::Error { message } => return Err(ClientError::Daemon(message)),
            _ => return Err(ClientError::Unexpected),
        }
    }
    Ok(None)
}

impl Client {
    /// Connects to the daemon owning `store` (see [`default_store_dir`]).
    pub async fn connect(store: &Path) -> Result<Self, ClientError> {
        let at = endpoint(store);
        #[cfg(windows)]
        let stream = open_pipe(&at).await;
        #[cfg(not(windows))]
        let stream = tokio::net::UnixStream::connect(&at).await;
        let stream = stream.map_err(|e| ClientError::NotRunning(at, e))?;
        Ok(Client { stream, next_id: 1, via: None })
    }

    /// Connects to a daemon at this endpoint (a socket path, or a pipe name on
    /// Windows): one not at its store's usual place (an importer reading
    /// another daemon of the same protocol).
    pub async fn connect_endpoint(at: &str) -> Result<Self, ClientError> {
        #[cfg(windows)]
        let stream = open_pipe(at).await;
        #[cfg(not(windows))]
        let stream = tokio::net::UnixStream::connect(at).await;
        let stream = stream.map_err(|e| ClientError::NotRunning(at.to_string(), e))?;
        Ok(Client { stream, next_id: 1, via: None })
    }

    /// Connects to the app socket as an application with `token`: requests
    /// are limited to what the token allows.
    pub async fn connect_app(store: &Path, token: &str) -> Result<Self, ClientError> {
        let at = app_endpoint(store);
        #[cfg(windows)]
        let stream = open_pipe(&at).await;
        #[cfg(not(windows))]
        let stream = tokio::net::UnixStream::connect(&at).await;
        let stream = stream.map_err(|e| ClientError::NotRunning(at, e))?;
        let mut client = Client { stream, next_id: 1, via: None };
        match client.call(Request::Hello { token: token.to_string() }).await? {
            Response::Done => Ok(client),
            Response::Error { message } => Err(ClientError::Daemon(message)),
            _ => Err(ClientError::Daemon("unexpected answer to Hello".into())),
        }
    }

    /// From now on, asks the user's own node `node` (a `vork.node`
    /// address) instead of the local daemon; the local daemon carries the
    /// requests over a Link.
    pub fn via(mut self, node: Option<String>) -> Self {
        self.via = node;
        self
    }

    /// A connection opened elsewhere and handed over: on Android an app gets
    /// one from the vØrk storage app's access service, already past `Hello` (it
    /// can't reach the socket in another app's files). Call inside a runtime.
    #[cfg(unix)]
    pub fn from_std(stream: std::os::unix::net::UnixStream) -> Result<Self, ClientError> {
        stream.set_nonblocking(true).map_err(ClientError::Io)?;
        let stream = tokio::net::UnixStream::from_std(stream).map_err(ClientError::Io)?;
        Ok(Client { stream, next_id: 1, via: None })
    }

    /// The connection itself, to hand to another process (the other end of
    /// [`from_std`](Self::from_std)).
    #[cfg(unix)]
    pub fn into_std(self) -> Result<std::os::unix::net::UnixStream, ClientError> {
        let s = self.stream.into_std().map_err(ClientError::Io)?;
        s.set_nonblocking(false).map_err(ClientError::Io)?;
        Ok(s)
    }

    /// Stores an open file by handing the daemon its descriptor (Unix): the
    /// file is never read into this process. Returns the read-cap.
    #[cfg(unix)]
    pub async fn put_fd(
        &mut self,
        file: &std::fs::File,
        public: bool,
        compress: bool,
        publish: bool,
        record: Option<String>,
    ) -> Result<String, ClientError> {
        use std::os::fd::AsRawFd;
        use tokio::io::{AsyncWriteExt, Interest};
        if self.via.is_some() {
            return Err(ClientError::Daemon("a descriptor can't travel over a Link: put without --via".into()));
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let msg = Request::PutFd { public, compress, publish, record };
        let body = rmp_serde::to_vec_named(&Envelope { v: PROTOCOL_VERSION, id, msg }).map_err(|e| ClientError::Io(io::Error::other(e)))?;
        let frame = [&(body.len() as u32).to_be_bytes()[..], &body].concat();
        let sock = self.stream.as_raw_fd();
        let sent = loop {
            self.stream.writable().await.map_err(ClientError::Io)?;
            match self.stream.try_io(Interest::WRITABLE, || fdpass::send_with_fd(sock, &frame, file.as_raw_fd())) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(ClientError::Io(e)),
            }
        };
        self.stream.write_all(&frame[sent..]).await.map_err(ClientError::Io)?;
        match self.reply(id).await? {
            Response::Put { cap } => Ok(cap),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Stores an open file by handing the daemon its handle (Windows): the
    /// daemon duplicates it from this process and reads the file itself, so
    /// the bytes never pass through the pipe. `file` stays open until the
    /// answer. Returns the read-cap.
    #[cfg(windows)]
    pub async fn put_handle(
        &mut self,
        file: &std::fs::File,
        public: bool,
        compress: bool,
        publish: bool,
        record: Option<String>,
    ) -> Result<String, ClientError> {
        use std::os::windows::io::AsRawHandle;
        if self.via.is_some() {
            return Err(ClientError::Daemon("a handle can't travel over a Link: put without --via".into()));
        }
        let handle = file.as_raw_handle() as usize as u64;
        match self.call(Request::PutHandle { handle, public, compress, publish, record }).await? {
            Response::Put { cap } => Ok(cap),
            Response::Error { message } => Err(ClientError::Daemon(message)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn call(&mut self, msg: Request) -> Result<Response, ClientError> {
        let msg = match &self.via {
            Some(node) => Request::Remote { node: node.clone(), req: Box::new(msg) },
            None => msg,
        };
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        write_frame(&mut self.stream, &Envelope { v: PROTOCOL_VERSION, id, msg }).await.map_err(ClientError::Io)?;
        self.reply(id).await
    }

    async fn reply(&mut self, id: u32) -> Result<Response, ClientError> {
        let reply: Envelope<Response> = read_frame(&mut self.stream)
            .await
            .map_err(ClientError::Io)?
            .ok_or_else(|| ClientError::Io(io::ErrorKind::UnexpectedEof.into()))?;
        match reply.msg {
            Response::Error { message } => Err(ClientError::Daemon(message)),
            other if reply.id == id => Ok(other),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Asks the daemon to stop cleanly (owner only).
    pub async fn stop(&mut self) -> Result<(), ClientError> {
        match self.call(Request::Stop).await? {
            Response::Done => Ok(()),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn ping(&mut self) -> Result<(String, u64, Option<StoreUsage>), ClientError> {
        match self.call(Request::Ping).await? {
            Response::Pong { node, chunks, usage } => Ok((node, chunks, usage)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn put(
        &mut self,
        data: Vec<u8>,
        public: bool,
        compress: bool,
        publish: bool,
        record: Option<String>,
    ) -> Result<String, ClientError> {
        match self.call(Request::Put { data, public, compress, publish, record }).await? {
            Response::Put { cap } => Ok(cap),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn get(
        &mut self,
        cap: &str,
        from: &[String],
        links_per_node: usize,
        batch: usize,
    ) -> Result<(Vec<u8>, GetStats), ClientError> {
        let req = Request::Get { cap: cap.into(), from: from.to_vec(), links_per_node, batch };
        match self.call(req).await? {
            Response::Get { data, stats } => Ok((data, stats)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn want(&mut self, cap: &str, from: &[String]) -> Result<Status, ClientError> {
        match self.call(Request::Want { cap: cap.into(), from: from.to_vec() }).await? {
            Response::Status(s) => Ok(s),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn status(&mut self, cap: &str) -> Result<Status, ClientError> {
        match self.call(Request::Status { cap: cap.into() }).await? {
            Response::Status(s) => Ok(s),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn channel_create(&mut self, name: &str) -> Result<String, ClientError> {
        match self.call(Request::ChannelCreate { name: name.into() }).await? {
            Response::Channel { address } => Ok(address),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn channel_publish(&mut self, name: &str, data: Vec<u8>, compress: bool) -> Result<(u64, String), ClientError> {
        match self.call(Request::ChannelPublish { name: name.into(), data, compress }).await? {
            Response::Published { seq, cap } => Ok((seq, cap)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn follow(&mut self, address: &str, from: &[String]) -> Result<(Vec<ChannelInfo>, Vec<FollowInfo>), ClientError> {
        match self.call(Request::Follow { address: address.into(), from: from.to_vec() }).await? {
            Response::Channels { own, follows } => Ok((own, follows)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn channels(&mut self) -> Result<(Vec<ChannelInfo>, Vec<FollowInfo>), ClientError> {
        match self.call(Request::Channels).await? {
            Response::Channels { own, follows } => Ok((own, follows)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn records(&mut self, req: Request) -> Result<Vec<RecordView>, ClientError> {
        match self.call(req).await? {
            Response::Records { records } => Ok(records),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn forget(&mut self, cap: &str) -> Result<Status, ClientError> {
        match self.call(Request::Forget { cap: cap.into() }).await? {
            Response::Status(s) => Ok(s),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn replicate(&mut self, cap: &str, to: &[String]) -> Result<Status, ClientError> {
        match self.call(Request::Replicate { cap: cap.into(), to: to.to_vec() }).await? {
            Response::Status(s) => Ok(s),
            _ => Err(ClientError::Unexpected),
        }
    }
}

/// A live view of rows (ADR-0041), held on the daemon. `rows` is the last
/// window read; the helper never applies ops to it: the app does, or reads
/// again.
pub struct View {
    pub client: Client,
    pub id: u64,
    pub version: u64,
    pub total: u64,
    pub start: u64,
    pub rows: Vec<ViewRow>,
    window: WindowSpec,
}

impl View {
    /// `req` must be a `Request::ViewOpen`.
    pub async fn open(mut client: Client, req: Request) -> Result<View, ClientError> {
        let window = match &req {
            Request::ViewOpen { window, .. } => window.clone(),
            _ => return Err(ClientError::Unexpected),
        };
        match client.call(req).await? {
            Response::View { view, version, total, start, rows } => Ok(View { client, id: view, version, total, start, rows, window }),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Reads `window` and keeps it as the window `wait` names.
    pub async fn read(&mut self, window: WindowSpec) -> Result<(), ClientError> {
        let req = Request::ViewRead { view: self.id, window: window.clone() };
        match self.client.call(req).await? {
            Response::View { version, total, start, rows, .. } => {
                self.version = version;
                self.total = total;
                self.start = start;
                self.rows = rows;
                self.window = window;
                Ok(())
            }
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Waits for a change. `Some(ops)`: the ops from the held version to the
    /// new one (`version` and `total` are updated; `rows` is not). `None`:
    /// the view reset, and the window was read again. Nothing changed within
    /// `timeout`: `Some` of no ops.
    pub async fn wait(&mut self, timeout: std::time::Duration) -> Result<Option<Vec<ViewOp>>, ClientError> {
        let req = Request::ViewWait { view: self.id, version: self.version, window: self.window.clone(), timeout_ms: timeout.as_millis() as u64 };
        match self.client.call(req).await? {
            Response::ViewChanged { version, total, ops: Some(ops) } => {
                self.version = version;
                self.total = total;
                Ok(Some(ops))
            }
            Response::ViewChanged { ops: None, .. } => {
                let window = self.window.clone();
                self.read(window).await?;
                Ok(None)
            }
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn close(mut self) -> Result<(), ClientError> {
        match self.client.call(Request::ViewClose { view: self.id }).await? {
            Response::Done => Ok(()),
            _ => Err(ClientError::Unexpected),
        }
    }
}

/// A live view of groups (ADR-0041); as `View`.
pub struct GroupView {
    pub client: Client,
    pub id: u64,
    pub version: u64,
    pub total: u64,
    pub start: u64,
    pub groups: Vec<GroupRow>,
    window: WindowSpec,
}

impl GroupView {
    /// `req` must be a `Request::GroupOpen`.
    pub async fn open(mut client: Client, req: Request) -> Result<GroupView, ClientError> {
        let window = match &req {
            Request::GroupOpen { window, .. } => window.clone(),
            _ => return Err(ClientError::Unexpected),
        };
        match client.call(req).await? {
            Response::Groups { view, version, total, start, groups } => Ok(GroupView { client, id: view, version, total, start, groups, window }),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn read(&mut self, window: WindowSpec) -> Result<(), ClientError> {
        let req = Request::GroupRead { view: self.id, window: window.clone() };
        match self.client.call(req).await? {
            Response::Groups { version, total, start, groups, .. } => {
                self.version = version;
                self.total = total;
                self.start = start;
                self.groups = groups;
                self.window = window;
                Ok(())
            }
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn wait(&mut self, timeout: std::time::Duration) -> Result<Option<Vec<GroupOpView>>, ClientError> {
        let req = Request::GroupWait { view: self.id, version: self.version, window: self.window.clone(), timeout_ms: timeout.as_millis() as u64 };
        match self.client.call(req).await? {
            Response::GroupsChanged { version, total, ops: Some(ops) } => {
                self.version = version;
                self.total = total;
                Ok(Some(ops))
            }
            Response::GroupsChanged { ops: None, .. } => {
                let window = self.window.clone();
                self.read(window).await?;
                Ok(None)
            }
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn close(mut self) -> Result<(), ClientError> {
        match self.client.call(Request::GroupClose { view: self.id }).await? {
            Response::Done => Ok(()),
            _ => Err(ClientError::Unexpected),
        }
    }
}

#[cfg(test)]
mod tests {
    fn cached(ns: &str, count: u64, ids: &[&str]) -> QueryCache {
        let mut c = QueryCache::new();
        let records = ids.iter().map(|id| (id.to_string(), RecordView { id: id.to_string(), attrs: vec![("name".into(), AttrValue::Str(format!("n{id}")))], blocks: vec![format!("cap-{id}")] })).collect();
        c.answers.insert((ns.to_string(), vec!["has:path".to_string()]), (count, records));
        c.order.push((ns.to_string(), vec!["has:path".to_string()]));
        c
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("libvork-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_cache_comes_back_from_its_bytes() {
        let mut c = cached("photos", 42, &["a", "b"]);
        c.answers.insert(("music".into(), vec![]), (7, Default::default()));
        c.order.push(("music".into(), vec![]));
        let back = QueryCache::from_bytes(&c.to_bytes()).unwrap();
        assert_eq!(back.answers, c.answers);
        assert_eq!(back.order, c.order);
        assert!(!back.dirty);
    }

    #[test]
    fn keeping_the_cache_reads_its_file_only_when_first_used() {
        let dir = temp("lazy");
        let f = dir.join("queries.bin");
        write_query_file(&f, &cached("photos", 3, &["a"]).to_bytes()).unwrap();
        keep_query_cache(f);
        // Not read yet: an app names the file on its main thread.
        assert!(query_cache_cell().lock().unwrap().answers.is_empty());
        assert_eq!(shared_query_cache().lock().unwrap().answers.len(), 1);
    }

    #[test]
    fn a_broken_file_is_ignored() {
        assert!(QueryCache::from_bytes(b"junk").is_none());
        let dir = temp("broken");
        let f = dir.join("queries.bin");
        std::fs::write(&f, b"junk").unwrap();
        assert!(load_query_file(&f).is_none());
        assert!(load_query_file(&dir.join("missing.bin")).is_none());
    }

    #[test]
    fn a_written_file_replaces_the_old_whole() {
        let dir = temp("written");
        let f = dir.join("queries.bin");
        write_query_file(&f, &cached("photos", 1, &["a"]).to_bytes()).unwrap();
        write_query_file(&f, &cached("photos", 2, &["a", "b"]).to_bytes()).unwrap();
        let back = load_query_file(&f).unwrap();
        assert_eq!(back.answers.values().next().unwrap().0, 2);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("queries.bin")]);
    }

    use super::*;

    #[test]
    fn the_kept_map_shows_where_the_bytes_here_are() {
        assert_eq!(kept_map(&[]), None);
        // Two files, the first here: the first half of the parts full.
        let m = kept_map(&[(1000, true), (1000, false)]).unwrap();
        assert_eq!(m.len(), KEPT_MAP_PARTS);
        assert_eq!(m, "8".repeat(KEPT_MAP_PARTS / 2) + &"0".repeat(KEPT_MAP_PARTS / 2));
        // Few bytes: a part per byte.
        assert_eq!(kept_map(&[(2, true), (1, false)]).unwrap(), "880");
        // A part only partly here is neither empty nor full.
        let m = kept_map(&[(1025, true), (1023, false)]).unwrap();
        let mid = KEPT_MAP_PARTS / 2;
        assert!(m[mid..mid + 1].chars().all(|c| ('1'..='7').contains(&c)), "{m}");
        // Empty files still count.
        assert_eq!(kept_map(&[(0, true), (0, false)]).unwrap(), "80");
    }

    #[test]
    fn starting_step_round_trips_and_clears() {
        let store = std::env::temp_dir().join(format!("libvork-starting-{}", std::process::id()));
        std::fs::create_dir_all(&store).unwrap();
        assert_eq!(starting(&store), None);
        set_starting(&store, "checking the store after an unclean stop", Some(0.25), 1_000);
        assert_eq!(
            starting(&store),
            Some(Starting { step: "checking the store after an unclean stop".into(), progress: Some(0.25), since_ms: 1_000 })
        );
        set_starting(&store, "joining Reticulum", None, 2_000);
        assert_eq!(starting(&store).map(|s| (s.step, s.progress)), Some(("joining Reticulum".into(), None)));
        clear_starting(&store);
        assert_eq!(starting(&store), None);
        let _ = std::fs::remove_dir_all(&store);
    }

    fn rt<T: Serialize + serde::de::DeserializeOwned>(v: &T) -> T {
        rmp_serde::from_slice(&rmp_serde::to_vec_named(v).unwrap()).unwrap()
    }

    #[test]
    fn view_requests_round_trip() {
        let rec = RecordView { id: "a".into(), attrs: vec![("n".into(), AttrValue::Str("x".into()))], blocks: vec![] };
        let row = ViewRow { library: "L".into(), record: rec, key: vec![1, 2, 3] };
        let wins = vec![
            WindowSpec::Start { pos: 3, len: 10 },
            WindowSpec::End { len: 5 },
            WindowSpec::After { library: "L".into(), id: "a".into(), len: 4, key: Some(vec![9, 8]) },
            WindowSpec::Before { library: "L".into(), id: "a".into(), len: 4, key: None },
        ];
        for w in &wins {
            let back: WindowSpec = rt(w);
            assert_eq!(&back, w);
        }
        let reqs = vec![
            Request::ViewOpen { libraries: vec!["L".into()], terms: vec!["has:x".into()], order: vec!["-n".into()], keys: vec!["n".into()], blocks: true, window: wins[0].clone() },
            Request::ViewRead { view: 1, window: wins[2].clone() },
            Request::ViewWait { view: 1, version: 7, window: wins[1].clone(), timeout_ms: 500 },
            Request::ViewClose { view: 1 },
            Request::GroupOpen { libraries: vec!["L".into()], terms: vec![], key: "a|b".into(), bucket: "year".into(), order: vec![], desc: true, keys: vec![], blocks: false, window: wins[0].clone() },
            Request::GroupRead { view: 2, window: wins[3].clone() },
            Request::GroupWait { view: 2, version: 1, window: wins[0].clone(), timeout_ms: 0 },
            Request::GroupClose { view: 2 },
        ];
        for r in &reqs {
            let back: Request = rt(r);
            assert_eq!(format!("{back:?}"), format!("{r:?}"));
        }
        let group = GroupRow { value: "2020".into(), count: 3, first: row.clone() };
        let resps = vec![
            Response::View { view: 1, version: 2, total: 3, start: 0, rows: vec![row.clone()] },
            Response::ViewChanged { version: 3, total: 4, ops: Some(vec![
                ViewOp::Insert { pos: 0, row: Some(row.clone()) },
                ViewOp::Remove { pos: 1 },
                ViewOp::Update { pos: 2, row: None },
            ]) },
            Response::ViewChanged { version: 3, total: 4, ops: None },
            Response::Groups { view: 2, version: 1, total: 1, start: 0, groups: vec![group.clone()] },
            Response::GroupsChanged { version: 2, total: 2, ops: Some(vec![
                GroupOpView::Upsert { pos: 0, group },
                GroupOpView::Remove { pos: 1 },
            ]) },
            Response::GroupsChanged { version: 2, total: 2, ops: None },
        ];
        for r in &resps {
            let back: Response = rt(r);
            assert_eq!(format!("{back:?}"), format!("{r:?}"));
        }
    }
}
