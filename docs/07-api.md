# Native API (draft)

> **Status: draft v0, unstable.** This describes the intended shape of the native record API ([ADR-0004](adr/0004-native-record-api.md)). It is ahead of the code in places and behind it in others; the table below says what exists. Parts that touch [irreversible decisions](02-irreversible-decisions.md) are marked **⚠ irreversible**: their final form needs an ADR and test vectors.

## What exists (2026-11-09)
The implemented local API is the `Request`/`Response` enums in `crates/libvork` (msgpack frames over a Unix socket or named pipe). It is flatter than this draft: plain requests instead of handles and streams.

| Section | Implemented as | Differences from the draft |
|---|---|---|
| §3 Connection and access | owner socket `vork.sock`; app socket `apps.sock` with `Hello { token }`, `AppAdd/List/Remove` | apps get a library list, read/write and optionally the attribute keys they may write (`keys`, [ADR-0023](adr/0023-attribute-extraction.md)), not query scopes; the token is pinned to the executable on Linux |
| §4 Libraries | `Namespaces`, `NsInfo`, `NsAddress`, `NsJoin`, `NsKeep`, `NsCheckpoint`, `NsVerify`, `LibraryRepair`, `NsAnnounce`, `HeardLibraries`, `NsLeave`, `NsDelete` | libraries are created on first write (or by `NsAddress`); `NsInfo` on an unknown name is an error; `NsAnnounce` and `HeardLibraries` announce public libraries and list the ones heard (ADR-0029); `NsLeave` leaves on this node (one made here only with `mine`), `NsDelete` deletes a library on every member's node ([ADR-0034](adr/0034-deleting-a-library.md)); `LibraryRepair` rebuilds its merge state aside and answers `Verified` once it's swapped in ([ADR-0042](adr/0042-state-on-disk.md)) |
| §5–6 Records, attributes | `RecordCreate`, `RecordSet`, `RecordGet`, `RecordDelete` | |
| §7 Blocks | `ReadRange` (fetches missing chunks within a wait), `WriteBegin/At/Read/Truncate/Commit/Abort`; files by read-cap: `Put`, `PutFd` (the open file passed as a descriptor, Unix), `Get` | content is one `content` block per record; write sessions instead of `put_block` |
| §8 Queries | `Query` with the CLI's terms, optionally `at` a version; `SearchQuery` through a search node's blind index; `NsSearch` publishes the index | remote queries without the read key are exact matches on declared keys ([ADR-0019](adr/0019-remote-query-and-blind-index.md)) |
| §9 Live queries | `Watch { ns, since, timeout_ms }`: a long poll per library | no per-query events; clients re-query |
| §10 Transactions, history | `Transaction` (create, set, delete steps, one commit), `RecordHistory`, `Query { at }` | |
| §11 Availability | `Status`, `Want`, `Replicate`, `Forget`, `StorageNodes`, `NsKeep`, keep rules as records | a miss waits up to the client's wait, then fails (`EIO` in the mount), not `Unavailable` at once |
| §12 Sharing | `NsGrant` (rights, `keys`, `until`), `NsRevoke`, channels (`ChannelCreate`, `Follow`, …), shares (`ShareCreate`, `ShareDelete`), invitations (`InviteCreate`, `InviteList`, `InviteCancel`, `InviteAccept`, [ADR-0020](adr/0020-sharing-names-invitations.md)) | a filtered share is a library filled by the owner's nodes, not a projection with re-wrapped keys ([ADR-0021](adr/0021-shares.md)) |
| Reports (not in the draft) | `CrashReport { kind, source, text }`: any app or the owner; kept and written into the node's crash library ([ADR-0036](adr/0036-crash-reports.md)) | |
| §14 Wire protocol | the same requests in a vØrk session to the other node (`/vork/api`, or `Remote { node, req }` through the local daemon) for the user's own devices; `/vork/query` for search nodes ([ADR-0019](adr/0019-remote-query-and-blind-index.md)) | own nodes get the full API; search nodes only blind index lookups |
| §15 C ABI | not yet | |
| §16 POSIX mapping | `vork-mount` ([ADR-0002](adr/0002-os-integration.md)) | |

Not yet: fd passing beyond `PutFd`, the C ABI, per-query live events.

Large content: one message is at most 256 MiB (`MAX_FRAME`), and through another node (`--via`) a read is at most 1 MiB at a time. Clients move large files through write sessions and range reads in pieces: the CLI's `rec add/set --file` above 4 MiB (1 MiB pieces, 512 KiB `--via`) and `vork-storage read` (4 MiB pieces, 512 KiB `--via`); the mounts always do.

## Contents
1. [Overview](#1-overview)
2. [Core types](#2-core-types)
3. [Connection and access](#3-connection-and-access)
4. [Libraries](#4-libraries)
5. [Records](#5-records)
6. [Attributes](#6-attributes)
7. [Blocks (content)](#7-blocks-content)
8. [Queries](#8-queries)
9. [Live queries](#9-live-queries)
10. [Transactions and history](#10-transactions-and-history)
11. [Availability and offline](#11-availability-and-offline)
12. [Sharing and capabilities](#12-sharing-and-capabilities)
13. [Errors](#13-errors)
14. [Wire protocol](#14-wire-protocol)
15. [C ABI](#15-c-abi)
16. [POSIX mapping (FUSE)](#16-posix-mapping-fuse)
17. [Examples](#17-examples)
18. [Open points](#18-open-points)

---

## 1. Overview

```
 app ──libvork──┐
 app ──libvork──┤  Unix socket            ┌── vØrk node ── network
 FUSE frontend ───┼──────────────► vorkd ─┤
 HTTP gateway ────┘  ($XDG_RUNTIME_DIR/     └── local store (ciphertext)
                      vork.sock)
 remote app ──libvork── vØrk session ──► vorkd (on another machine)
```

- **`vorkd`** is the shared instance. It owns keys, the local store, the database and the network. Applications never touch keys or ciphertext.
- **`libvork`** is the client library: a Rust crate (async, runtime-agnostic) plus a C ABI (§15). Other language bindings are generated from the C ABI later.
- **Same protocol locally and remotely** (§14). Over the Unix socket, bulk data travels as file descriptors. Over a vØrk session, it travels as requests of at most 32 MiB.
- **No paths.** The API works with records, attributes, blocks, queries and history. `path` is just an attribute (§6.3).

All calls below are shown as Rust signatures. The C ABI mirrors them one to one.

## 2. Core types

| Type | Form | Notes |
|---|---|---|
| `RecordId` | 16 random bytes | Stable for the record's whole life. Shown as base32. |
| `Cid` | version byte + hash of the ciphertext | **⚠ irreversible** (decision 1). Content-addressed and verifiable without the key. |
| `RootId` | `Cid` of a database root | A snapshot of a library (§10). |
| `CommitId` | `Cid` of a commit object | **⚠ irreversible** format (decision 8). |
| `NsAddr` | 16-byte library ID | Derived from the creator's writer key (`vork-storage/v1/ns`). |
| `Identity` | vØrk identity address (16 bytes) | A person, device or app identity. |
| `Device` | short name, e.g. `laptop` | Bound to a device identity. Used in `keep:<device>`. |
| `Key` | UTF-8 string, max 255 bytes | Attribute key (§6.3). |
| `Value` | tagged union, below | |
| `Capability` | content-addressed token | UCAN-like (§12). **⚠ irreversible** semantics (decision 4). |

```rust
enum Value {
    Str(String),          // UTF-8
    Int(i64),
    Float(f64),           // NaN not allowed
    Bool(bool),
    Time(i64),            // milliseconds since Unix epoch, UTC
    Bytes(Vec<u8>),       // max 4 KiB; larger data belongs in a block
    Ref(RecordId),        // link to another record
    Geo(String),          // geohash
}
```

Values compare within their own type only. A query comparing `Int` with `Str` matches nothing. It doesn't coerce.

## 3. Connection and access

```rust
let rt = Vork::connect().await?;                 // local socket
let rt = Vork::connect_remote(dest, cap).await?; // over a vØrk session
```

- If `vorkd` isn't running, `connect` fails with `DaemonUnavailable`. An app never becomes the instance itself.
- The daemon identifies the connecting process (`SO_PEERCRED`, plus sandbox identity where available). An unknown app starts with **no access**.

```rust
let grant = rt.request_access(&[
    Scope::new(ns, Action::Read  | Action::Write, "type = \"image\""),
    Scope::new(ns, Action::Read, "type = \"album\""),
], "Import photos from camera").await?;
```

- The daemon asks the user through its own agent UI. That flow is outside this API.
- Returns `Grant { capability, scopes }`. The granted scopes may be narrower than requested.
- Grants persist per app identity until revoked or expired. `rt.access()` lists the current scopes.

| Action | Allows |
|---|---|
| `Read` | query, get attributes, read blocks |
| `Write` | create records, set attributes, put blocks |
| `Delete` | tombstone records |
| `History` | `at()`, `log()` |
| `Share` | issue capabilities to others (§12), narrowed from its own |
| `Keep` | change `keep:` tags and keep rules |

A scope's filter is a query (§8). The app sees and changes only records matching it, and writes that would take a record outside its scope fail with `OutOfScope`.

## 4. Libraries

A library is an independently versioned database: the photo collection and the system configuration are separate. Earlier docs called it a namespace, and the code and formats still do (`ns`, the `Ns…` requests, `Namespaces`): those names are kept so nothing breaks.

```rust
rt.namespaces().await?                        -> Vec<NsInfo>
rt.namespace(addr_or_petname).await?          -> Ns
rt.create_namespace("photos", NsOptions{..}).await? -> Ns
```

`NsInfo { addr, petname, owner, role, head: CommitId, synced: SyncState }`

- Petnames are local labels. Resolving `community/…`-style community names is an open question.
- The library update format with sequence numbers and rollback protection is **⚠ irreversible** (decision 5).

All following calls are made on an `Ns` handle (or on a transaction, §10).

## 5. Records

A record = stable ID + attributes + 0..N blocks.

```rust
ns.create(attrs: &[(Key, Value)]).await?   -> RecordId
ns.get(id).await?                          -> Record
ns.get_many(&[id]).await?                  -> Vec<Record>
ns.delete(id).await?                       // tombstone
ns.shred(id, Confirm::Irreversible).await? // destroy content keys
```

```rust
struct Record {
    id: RecordId,
    attrs: Vec<Attr>,          // §6
    blocks: Vec<BlockRef>,     // §7
    created: Time,
    modified: Time,
    tombstoned: bool,
}
```

- **`delete`** writes a tombstone. The record disappears from queries but remains readable in history (`at()`).
- **`shred`** destroys the content keys of the record's blocks wherever this daemon holds them (crypto-shredding). The content becomes unreadable in every root, including history. Content shared under a convergent key can't be shredded and returns `NotShreddable`.

## 6. Attributes

### 6.1 Calls

```rust
ns.set(id, key, value).await?
ns.set_many(id, &[(Key, Value)]).await?
ns.unset(id, key).await?
ns.attr(id, key).await?        -> Option<Attr>     // resolved view
ns.attr_all(id, key).await?    -> Vec<Attr>        // every author's value
```

```rust
struct Attr {
    key: Key,
    value: Value,
    author: Identity,
    seq: u64,
    binds_to: Binding,   // Record or Content(Cid)
}
```

### 6.2 Semantics

- Each attribute write is a signed record `(record_id, identity, key, value, seq)`. The serialization is **⚠ irreversible** (decision 2).
- **CRDT:** last-writer-wins per `(identity, key)`. Different authors' values coexist. `attr()` returns the newest by default, and `attr_all()` returns all of them.
- **Record vs content binding** (**⚠ irreversible**, decision 7; decided 2026-11-11): every attribute binds to the **record** and survives content changes. Content-derived attributes (`width`, `duration`, `exif.*`, `mime`) are recomputed for new content by the attribute producer, which keeps a marker of the content it described (`extracted`, [ADR-0023](adr/0023-attribute-extraction.md)) and unsets what the new content lacks. The format has no content-bound attributes.

### 6.3 Key conventions

The schema is a convention, not enforced. Keys are lowercase, `.` separates groups, and `:` separates a qualifier.

| Key | Type | Binding | Meaning |
|---|---|---|---|
| `type` | Str | record | what the record is, a MIME type: `image/jpeg`, `application/x-person`, `text/calendar`, `inode/directory` ([ADR-0025](adr/0025-types-are-mime-types.md)) |
| `name` | Str | record | human title |
| `path` | Str | record | POSIX view only (§16); not unique |
| `tags` | Str | record | multi-valued via `tags:<tag> = true` |
| `album` | Str or list | record | an album's name, or a list of names: an album is what its photos say, shown under `/Albums/<album>/` in the file views ([ADR-0026](adr/0026-photos-thumbnails-albums.md), [ADR-0002](adr/0002-os-integration.md)) |
| `mime` | Str | content | |
| `size` | Int | content | plaintext bytes of the first block (the content), not of all blocks ([ADR-0026](adr/0026-photos-thumbnails-albums.md)) |
| `width`, `height`, `duration` | Int | content | |
| `exif.*` | any | content | `exif.lens`, `exif.exposure`, `exif.fnumber`, `exif.iso`, `exif.focal`, `exif.orientation`, `exif.software` |
| `geo`, `geo:<label>` | Geo | content for photos, record otherwise | `[lat, lon]` (floats): where the record is ([ADR-0027](adr/0027-places.md)) |
| `taken`, `camera` | Str | content | ISO 8601 as recorded; make and model |
| `audio.*` | Str/Int | content | `title`, `artist`, `album`, `track`, `year`, `genre` (not `album`: that's the user's) |
| `doc.*` | Str/Int | content | `title`, `author`, `pages` |
| `extracted` | Str | record | which content the content keys were taken from ([ADR-0023](adr/0023-attribute-extraction.md)) |
| `type=application/x-person`, `type=text/calendar` | — | record | people and events: [ADR-0024](adr/0024-people-and-events.md) |
| `keep` / `keep:<device>` | Bool | record | availability (§11) |
| `vork.*` | — | — | reserved for the daemon |

Apps may add their own keys, preferably prefixed (`com.example.rating`).

#### Derived keys (ADR-0041, irreversible decision 17)

A library's extractor (vork-extractd) writes these into every record of a library it may write, from the record's own attributes (and, for music, the cue sheet beside it). Views group, order and search by them; apps read them. On a record with a `path` only the extractor writes them; on a record without one, others may write them first (see who owns them, below). A key that can't be derived is absent, never empty; list values are sorted without duplicates. The rules are `vork_core::derived::derive`, fixed by `crates/vork-core/test-vectors/derived-v1.json`; the version is the `derived` key.

| Key | Type | Meaning |
|---|---|---|
| `derived` | Int | version of the rules that wrote the keys (1) |
| `when` | Str | `YYYY-MM-DDTHH:MM:SS`, years 1800-2199: a `taken` date string kept as written (local time, its zone dropped), else `taken` or `mtime` as seconds or milliseconds, in UTC |
| `find` | Str list | lowercased words of the record's names, titles and file stem, each with its folded form (NFD without marks, `ß`→`ss`, `ø`→`o`, …): the first 64 distinct in source order, sorted |
| `sort.title`, `sort.artist`, `sort.album` | Str | lowercased, spaces collapsed, one leading article (`the`, `a`, `an`) dropped |
| `sort.name` | Str | lowercased, spaces collapsed (no article dropped) |
| `file.kind` | Str | `movie`, `episode`, `personal`, `music` or `audiobook` |
| `file.title`, `file.series`, `file.artist`, `file.album` | Str | read from the path (and tags, cue sheet); for music `file.artist` is the album's artist |
| `file.year`, `file.season`, `file.episode`, `file.track`, `file.disc` | Int | likewise |
| `audio.albumkey` | Str | groups a music album: artist, album and year, folded, joined by U+001F |
| `cell.4`, `cell.8`, `cell.12`, `cell.16` | Str | `z/x/y` map tile of `geo` at that zoom |
| `phone.norm`, `email.norm` | Str list | the last 8 digits of each phone number; lowercased addresses |

Extraction never takes these back with the content keys (`audio.albumkey` is derived although it starts with `audio.`); the extractor sets only what differs.

- **Who owns them.** On a record with a `path` (a file) the extractor owns every derived key: it sets them and unsets what the record no longer gets. On a record without a `path` (a contact, an event, an imported place) apps and importers may write some of them themselves (the map importer writes `find` and `cell`, the contacts app `phone.norm`): there the extractor only adds the derived keys the record lacks and never changes or removes one.
- **Versions.** A record whose `derived` is above the version an extractor knows is left alone by it: an older extractor never rewrites keys a newer one wrote.
- **App tokens.** An extractor running on an app token needs every derived key among the token's keys (`derived`, `when`, `find`, `sort.*`, `file.*`, `audio.albumkey`, `cell.*`, `phone.norm`, `email.norm`), besides the content keys.
- **Deploying a new extractor.** Upgrade the always-on nodes that run vork-extractd for a library (TrueNAS, cafa) first, and let their first pass, which writes every record once, sync to the other members before upgrading the extractors on desktops and laptops. Every node that runs vork-extractd on one library should be upgraded together: an older extractor re-extracting a record unsets `audio.albumkey` as an `audio.` key its content no longer has.

## 7. Blocks (content)

A block is one piece of content attached to a record with a **role**: `original`, `thumb:256`, `variant:720p`, `subtitle:et`, ... A record has at most one block per role.

```rust
ns.put_block(id, role, source: impl AsyncRead).await? -> Cid
ns.put_block_fd(id, role, fd).await?                  -> Cid   // zero-copy
ns.remove_block(id, role).await?
ns.blocks(id).await?                                  -> Vec<BlockRef>
ns.read(cid, range: Range<u64>).await?                -> Bytes
ns.open(cid).await?                                   -> BlockReader // AsyncRead + Seek, fd-backed locally
```

`BlockRef { role, cid, size, local: Presence }`

- `put_block` chunks, encrypts and stores locally, then queues upload. It returns once the block is durable **locally**. Network replication is reported through `status()` (§11).
- Replacing a role's block creates a new content version. Concurrent replacements from different authors are kept as multiple values (conflicts are visible, as with files).
- `read`/`open` fetch only the chunks covering the range. When a chunk is neither local nor fetchable, you get `Unavailable` (§11).
- Chunking, padding and the per-chunk encryption construction are **⚠ irreversible** (decisions 3, 9) and invisible to apps.

## 8. Queries

```rust
ns.query(expr, opts).await?   -> Cursor<RecordId>
ns.count(expr).await?         -> u64
```

`QueryOpts { order_by: Option<(Key, Asc|Desc)>, limit: Option<u32>, fetch: Fetch::Ids | Fetch::Attrs(&[Key]) }`

Queries always run against the local database (metadata is always local, [ADR-0005](adr/0005-local-store-offline.md)), so they never block on the network.

### 8.1 Grammar

```ebnf
expr     = term { "OR" term } ;
term     = factor { "AND" factor } ;
factor   = "NOT" factor | "(" expr ")" | cond ;
cond     = key op value
         | key "IN" value ".." value      (* inclusive range *)
         | key "^=" string                (* prefix *)
         | "HAS" key ;                    (* attribute exists *)
op       = "=" | "!=" | "<" | "<=" | ">" | ">=" ;
value    = string | int | float | bool | time | ref ;
time     = iso8601 | reltime ;            (* 2026-10-13, -30d, -2h *)
ref      = "@" base32-record-id ;
```

Examples:

```
type = "image" AND album = "Prangli 2026"
type = "document" AND modified > -30d
geo ^= "ud9w"                              -- geohash prefix: Tallinn area
path ^= "/home/projects/"                  -- a "folder"
HAS tags:urgent AND NOT type = "email"
```

- The language is deliberately minimal (BeFS-style): no joins, no aggregation beyond `count`.
- Indexes are created on demand per key. Querying an unindexed key works, with a scan, and the daemon may index it afterwards.
- **Remote queries** (against a node that isn't ours) support only exact `=` matches through the blind index (decision 10). The API returns `RemoteOpUnsupported` for anything else.

## 9. Live queries

```rust
let mut w = ns.watch(expr, WatchOpts { initial: true }).await?;
while let Some(ev) = w.next().await {
    match ev? {
        Event::Added(id)                  => ..., // now matches
        Event::Changed(id, keys)          => ..., // still matches; these keys changed
        Event::Removed(id)                => ..., // no longer matches, or tombstoned
        Event::ContentChanged(id, role, cid) => ...,
        Event::Synced(head)               => ..., // a remote change has been merged
    }
}
```

- With `initial: true`, the stream starts with `Added` for every current match, then switches to changes.
- Events are coalesced. A slow consumer gets the latest state, not every intermediate step.
- Remote watch (over a Link) sends only new CIDs and changed attributes.

### 9.1 Live views (ADR-0041)

For a list or a timeline that shows a window of many records, the daemon keeps the sorted rows and the app asks only for the rows it shows. Requests (local API; `vork-storage view` and `groups` are thin wrappers):

- `ViewOpen { libraries, terms, order, keys, blocks, window }` answers `View { view, version, total, start, rows }`. `order` lists attribute names, `-` before a name for descending; ties break by library and record ID, so the order is total. `keys` names the attributes each row carries (`prefix*` by prefix, `*` for all); **empty `keys` means the record ID (and the row's sort key) only**, so say what you need. `blocks: true` adds the content caps. A library the daemon doesn't hold is refused with "no such library: NAME" (nothing is made for the name).
- `ViewRead { view, window }`: another window of the same view (version unchanged until it moves).
- `ViewWait { view, version, window, timeout_ms }`: parks until the view is past `version` (or the time is out), then answers `ViewChanged { version, total, ops }`. `ops` are **sequential**: apply them in order, each `pos` counted after the earlier ops. `row` is present only when `pos` is inside the window named in the wait. **Rows that end up inside your window may come without data** (an op placed outside the window whose row a later op moves in), **or a row may slide into the window with no op of its own** (an insert or remove before the window shifts it): read those positions again. `ops: null` means too much changed (or the view lost track): read the window again.
- `ViewClose { view }`.
- `GroupOpen { libraries, terms, key, bucket, order, desc, keys, window }` answers `Groups { view, version, total, start, groups }`: records grouped by `key` (`"a|b"`: the first attribute present; `bucket` coarsens it, e.g. `year`, `month`, `day`), groups ordered by value (`desc` reverses), each with its `count` and its `first` record (by `order`). `keys` is as for `ViewOpen`. `GroupRead`, `GroupWait` (answers `GroupsChanged`) and `GroupClose` as above. A group op `Upsert { pos, group }` replaces the group at `pos` if that group has the same `value`, else inserts `group` at `pos`; `Remove { pos }` removes the group at `pos`.
- Windows: `Start { pos, len }`, `End { len }`, `After { library, id, len, key }`, `Before { library, id, len, key }`. For an anchor, pass the row's `key` back (`ViewRow::key`): an anchor whose record was removed still finds its place. An anchor that is not in the view, and carries no usable key, is refused with "anchor not in view". In group views an anchor is matched by the group's `first` record: its key is ignored, and an anchor that isn't found is always the error "anchor not in view".

**Handles.** Opens of the same definition share one live view on the daemon, but each open gets its own `view` id, with its own `keys`. Ids are never reused, so a stale id is "no such view" and never somebody else's view. A handle nobody has used for 120 s is swept, unless a wait is parked on it. An app may use any open view whose libraries its token can all read; view ids are not private to the client that opened them, so close only ids you opened (handle ownership is a deferred item).

libvork's `View` and `GroupView` wrap this: `open`, `read`, `wait` (applies the version, reads again when the answer says so), `close`. The helper never applies ops to `rows`: the app does.

## 10. Transactions and history

### 10.1 Transactions

```rust
let commit = ns.transaction(|tx| async move {
    let a = tx.create(&[("type", "album".into()), ("name", "Prangli 2026".into())]).await?;
    tx.set(photo, "album", "Prangli 2026".into()).await?;
    Ok(())
}, "Create album").await?;   // -> CommitId
```

- **Every modification is a version** ([ADR-0006](adr/0006-versioning-and-sharing.md)): each call outside a transaction is its own signed commit, and the daemon never batches separate modifications.
- A transaction is atomic: everything lands in one root, or nothing does.

### 10.2 History

```rust
ns.head().await?                   -> CommitId
ns.log(from, limit).await?         -> Vec<Commit>
ns.at(root_or_commit).await?       -> NsView     // read-only Ns: get, query, read
ns.diff(a, b).await?               -> Vec<Change>
ns.heads().await?                  -> Vec<CommitId>   // >1 = unresolved conflict
ns.merge(&[CommitId], resolver).await? -> CommitId

// per record
ns.versions(id).await?             -> Vec<Version>  // { commit, time, author, changed: keys/roles }
ns.get_at(id, commit).await?       -> Record
ns.restore(id, commit).await?      -> CommitId      // a new version with the old state
```

`Commit { id, parents, root, author, seq, time, message }`

- Each writer (person or device) has its own append-only chain with its own `seq`. The library state is the merge of all writers' heads, computed by every reader, and writes without a valid capability are ignored on merge.
- Two heads mean two devices or people changed things concurrently. Attributes merge automatically (CRDT). Concurrent content versions stay multi-valued until resolved, and `merge` records the resolution.
- `at()` gives the whole API, read-only, against an old snapshot. History queries are ordinary queries.
- **Retention:** every version is kept by default. `ns.set_retention(policy)` lets a library opt into thinning, which drops only old *content*, never commits.
- Commits and metadata sync promptly, while the content of intermediate versions may upload lazily (shown as `OnlyHere` in `status()`).

## 11. Availability and offline

```rust
ns.status(id).await?        -> Availability
ns.fetch(id, roles).await?  -> FetchHandle   // progress stream
ns.keep(id, device: Option<Device>, on: bool).await?
ns.keep_rules().await?      -> Vec<KeepRule>
ns.add_keep_rule(device, expr).await? -> RecordId
ns.store_usage().await?     -> StoreUsage
```

```rust
struct Availability {
    blocks: Vec<(Role, Presence)>,   // Local | Partial(f32) | Remote | Unreachable
    kept_on: Vec<Device>,
    replicas: Replication,           // OnlyHere | Network { copies: u32, receipts }
}
```

- `keep(id, Some("laptop"), true)` sets `keep:laptop = true` and pulls the chunks proactively ([ADR-0005](adr/0005-local-store-offline.md)). `None` means all the user's devices.
- Keep rules are records (`type = "keep-rule"`) holding a query, so they sync like everything else.
- `store_usage()` reports the pinned/cache/serving tiers, and pinned sets that don't fit.
- **Misses:** `read`/`open` return `Unavailable { fetch_queued: bool }` instead of hanging.

## 12. Sharing and capabilities

```rust
rt.create_group("family", &[alice, bob]).await? -> Ns   // group library, all members write
ns.create_share(filter, Share {..}).await?     -> (Ns, Capability) // filtered read-only share library
ns.add_member(identity, actions, filter).await?

ns.share(Share {
    audience: Identity,
    filter: "album = \"Prangli 2026\"",
    actions: Action::Read,
    expiry: Time,
}).await?                         -> Capability

ns.publish(id).await?             -> ReadCap      // record + key, as one shareable reference
rt.accept(capability).await?      -> Ns           // mount someone else's grant
ns.revoke(capability_id).await?
ns.members().await?               -> Vec<Member>  // groups
ns.remove_member(identity).await? // rotates the group key
```

- **A share is a library** ([ADR-0006](adr/0006-versioning-and-sharing.md)). A group library has one group key wrapped for each member. A filtered share is a projection library with its own key: only per-block keys are re-wrapped, and no content is copied.
- A capability is `{issuer, audience, resource, action, expiry, proof}`, content-addressed. Each delegation can only narrow, and the daemon rejects any wider grant with `CannotWiden`. **⚠ irreversible** semantics (decision 4).
- Read permission = key, and write permission = signature.
- Revoking read access rotates keys, so the revoked party keeps what they already received but nothing new.
- `publish` returns a Tahoe-style read-cap (CID + key). Anyone holding it can read that record version.

## 13. Errors

```rust
enum Error {
    DaemonUnavailable,
    AccessDenied { needed: Action },
    OutOfScope,                     // write would leave the app's scope
    NotFound,
    Tombstoned,
    Unavailable { fetch_queued: bool },
    Conflict { heads: Vec<CommitId> },
    InvalidQuery { at: usize, msg: String },
    InvalidValue,
    CannotWiden,
    NotShreddable,
    RemoteOpUnsupported,
    StoreFull,
    Expired,                        // capability or grant
    Transport(String),
    Internal(String),
}
```

Every error is returned. Nothing panics across the API boundary.

## 14. Wire protocol

Applications use `libvork` and never speak the protocol directly. It's documented here so frontends in other languages and remote use are possible.

- **Framing (local):** length-prefixed messages over a `SOCK_SEQPACKET` Unix socket. Bulk data is passed as file descriptors (`SCM_RIGHTS`: memfd for writes, pipe or memfd for reads).
- **Framing (remote):** requests in a vØrk session to `/vork/api` (own nodes) and `/vork/query` (search nodes); each request or response is at most 32 MiB ([local API](https://github.com/vooteleaer/vork/blob/main/docs/06-local-api.md)).
- **Envelope:** `{v: 0, id: u32, op: str, args: map}` → `{id, ok: map}` | `{id, err: {code, detail}}`. Streams (`watch`, cursors, fetch progress) send multiple replies with the same `id` and end with `{id, end: true}`.
- **Encoding:** msgpack. These messages are transient, so the encoding isn't irreversible. Anything the daemon *signs or stores* (attribute records, commits, capabilities) uses the canonical serialization of decision 2.
- **Versioning:** `v` is the protocol version. The daemon answers `hello` with the versions it supports.

## 15. C ABI

Opaque handles, status codes, caller-provided buffers, and callbacks for streams.

```c
typedef struct vork vork_t;
typedef struct vork_ns vork_ns_t;
typedef int32_t vork_status;   /* 0 = OK, negative = error code from §13 */

vork_status vork_connect(vork_t **out);
void          vork_close(vork_t *rt);

vork_status vork_ns_open(vork_t *rt, const char *name, vork_ns_t **out);
vork_status vork_create(vork_ns_t *ns, const vork_attr *attrs, size_t n,
                            vork_record_id *out);
vork_status vork_set(vork_ns_t *ns, const vork_record_id *id,
                         const char *key, const vork_value *value);
vork_status vork_put_block_fd(vork_ns_t *ns, const vork_record_id *id,
                                  const char *role, int fd, vork_cid *out);
vork_status vork_open_block(vork_ns_t *ns, const vork_cid *cid, int *fd_out);
vork_status vork_query(vork_ns_t *ns, const char *expr,
                           vork_cursor **out);
vork_status vork_watch(vork_ns_t *ns, const char *expr,
                           vork_event_cb cb, void *user, vork_watch **out);
const char   *vork_strerror(vork_status s);
```

The full header is generated from the Rust crate (cbindgen).

## 16. POSIX mapping (FUSE)

The FUSE frontend ([ADR-0002](adr/0002-os-integration.md)) is an ordinary client of this API, with a broad grant.

| POSIX | API |
|---|---|
| `lookup` / `readdir` of `/a/b/` | `query("path ^= \"/a/b/\"")`, one level deep |
| `open` + `read` | `blocks(id)` → `open(cid)` of role `original` |
| `create` + `write` + `close`/`fsync` | `create` with `path`, then `put_block(original)` on close |
| `rename` | `set(id, "path", new)` |
| `unlink` | `delete(id)` |
| `mkdir` | nothing stored; a directory exists while something has that path prefix (an empty dir is a hidden `type = "inode/directory"` record) |
| `getxattr user.vork.<key>` | `attr(id, key)` |
| `setxattr user.vork.<key>` | `set(id, key, value)` |
| `getxattr user.vork.local` | `status(id)` |
| `ls /mnt/vork/.query/<expr>/` | `query(expr)` as a virtual directory |
| duplicate `path` | shown as `plan (2).txt` |
| `read` of an unavailable block | blocks up to a timeout if there's a route, else `EIO` |

## 17. Examples

### Import a photo

```rust
let rt = Vork::connect().await?;
let ns = rt.namespace("photos").await?;

let id = ns.create(&[
    ("type".into(), "image".into()),
    ("name".into(), "Sunset at the harbour".into()),
    ("album".into(), "Prangli 2026".into()),
]).await?;
ns.put_block_fd(id, "original", file.as_raw_fd()).await?;
ns.put_block(id, "thumb:256", thumbnail.as_slice()).await?;
// width, height, exif.*, geo are filled in by vork-extractd (ADR-0023)
```

### Show an album and keep it updated

```rust
let mut w = ns.watch(r#"type = "image" AND album = "Prangli 2026""#,
                     WatchOpts { initial: true }).await?;
while let Some(ev) = w.next().await {
    match ev? {
        Event::Added(id) => ui.add(id, ns.read_role(id, "thumb:256").await?),
        Event::Removed(id) => ui.remove(id),
        _ => {}
    }
}
```

### Keep an album on the laptop

```rust
ns.add_keep_rule(Some("laptop".into()), r#"album = "Prangli 2026""#).await?;
```

### Share an album read-only for a month

```rust
let cap = ns.share(Share {
    audience: friend,
    filter: r#"album = "Prangli 2026""#.into(),
    actions: Action::Read,
    expiry: now() + days(30),
}).await?;
// send `cap` to the friend, e.g. as a link
```

### Look at last week's version

```rust
let old = ns.at(ns.log(None, 200).await?.iter()
    .find(|c| c.time < now() - days(7)).unwrap().id).await?;
let docs = old.query(r#"type = "document""#, Default::default()).await?;
```

## 18. Open points

- App identity on Linux without a sandbox (see [open questions](06-open-questions.md)).
- Multi-valued attributes: is `tags:<tag> = true` enough, or do we need a real set type?
- ~~Daemon-side metadata extraction: which formats, and does it run sandboxed?~~ A separate daemon, an app with a key limit ([ADR-0023](adr/0023-attribute-extraction.md)).
- Pagination and consistency of cursors across commits (snapshot the root per cursor?).
- ~~Partial library sync for small devices.~~ Lazy members: `NsJoin { lazy }` holds only the records needed ([ADR-0018](adr/0018-state-trees.md)).
- Language bindings beyond Rust/C: which first?
