# ADR-0041: Live views: apps read only what they show

- **Status:** proposed, 2026-12-14. Part 2 built (derived keys in vork-core with vectors; vork-extractd writes them for every record of a library it may write). Part 1 (vorkd and libvork) measured 2026-12-14 on a synthetic library of 22 000 records on the PC, against a scratch vorkd (not real Photos): `ViewOpen` of `mtime desc`, window 200, 0.029 s cold and 0.001 s shared; a `month` group view of `mtime` (145 groups) 0.085 s cold and under 1 ms shared. Part 3 (vork-photos on Android) measured 2026-12-14 on the user's phone (M2101K6G), release build, arm64, all of Photos shown (22 591 + 46 photos), the storage app's vorkd already running: cold start to the app's `first rows` line, 5 runs 3232, 1359, 1065, 1237, 1246 ms (the first is the coldest), median 1246 ms, under the 2000 ms goal; TOTAL PSS 119-123 MB (median 120.8 MB). The measurement on the Mi Box is pending (the stick comes 2026-12-15).
- **Date:** 2026-12-14
- **Irreversible:** partly. The view requests are local API and can change freely. The **derived keys** of Decision 5 are part of the record format ([irreversible decision 17](../02-irreversible-decisions.md), decided 2026-12-14, the user): their names, meanings and rules are fixed, versioned and tested with vectors, because every member's node reads them as written by another.

## Context
Every app reads its libraries whole, at every start and again on every change (survey of 2026-12-14):

| App | Reads | Builds in memory | On change |
|---|---|---|---|
| Photos | every photo and video (4 `type` terms), people | all photos, then timeline by day, albums, people counts | `Changes` delta |
| Music | `has:path` (every file) | albums with tracks (from `audio.*`, cue sheets, folder names), artists, songs | reads all again |
| Media | `has:path` of every library | the whole catalogue: views, series/seasons/episodes grouped from folder paths, albums, books, home videos | reads all again |
| Map | `has:geo`, contacts, events | every place; culls the viewport by scanning all | reads all again |
| Contacts | every contact | the sorted list, duplicate groups | reads all again |
| Calendar | every event (and contact) | occurrences in a date window | reads all again |

The path is: vorkd answers with every matching record and all its attributes → libvork's `QueryCache` keeps them (since ADR-0040 also in a file, read whole at start) → the app's Rust core builds its model from all of them → JSON to Kotlin → Kotlin keeps all of it as objects. The library is in memory about three times, and the start time grows with the library. A tablet with a 192 MB heap ran out of memory on Photos (34 138 records), and the Mi Box (2 GB RAM, the slowest device that must work) is worse.

What the store already has:
- **Every attribute of every record is indexed, ordered by value** (ADR-0016, table `ATTRS`: `ns ‖ key ‖ sort key(value) ‖ id`). Reading "the 200 newest photos" from the `taken` index is a short range scan; nothing else needs to be touched.
- **A live query** (`LiveQuery`, ADR-0019): waits for a change, then answers again with the *whole* answer.
- **A lasting change log** (ADR-0040): which records each change touched.
- **Remote queries** to one's own nodes over a Link (ADR-0019 layer 1): the same requests, another transport.
- Precedent for **attributes written so that queries can be cheap**: the map importer writes `cell=Z/X/Y` and `find=[words]`.

What is missing: answers in order, in a window, with only the keys asked for; group summaries (counts per album, per month); and live updates that send what changed instead of the whole answer.

## Goals
- An app opens to its first screen **within 2 s on the Mi Box**, cold (app and vorkd freshly started), with any library size.
- **App memory depends on what is on screen**, not on the library's size. A 500 000-record library (a friend's) works like a 5 000-record one.
- **Changes reach an open screen within about 1 s**, as changes: an item inserted, removed or updated in place, never a reload.
- **One mechanism for all six apps**, in vorkd and libvork. No app keeps its own copy or its own index of a library.

## Non-goals
- Lazy libraries (ADR-0018, a node holding only part of a library's state) answering views from their partial state. They are served by an own node remotely (see Decision 7).
- Full-text relevance ranking. Search is word-prefix match on a `find` attribute.
- Changing the record format, sync, or the blind index (ADR-0019 layer 2).

## Anti-goals (failure even if it works)
- An app that still reads a whole library at start, or on a change, "just this once" for some screen.
- A per-app index or cache file standing in for vorkd's index (ADR-0040's query file is superseded, not extended).
- Grouping logic duplicated across apps (series from folders in Media *and* Jellyfin server *and* Music's albums each parsing paths their own way).

## Approaches considered
1. **Each app keeps its own index on the device** (SQLite with its model, kept current from the change log). Fast queries shaped for each app, but six copies of the same work and of the data, and a new large library is read whole once before its first screen (minutes on the Mi Box). Rejected.
2. **vorkd answers live, windowed views; apps hold only the window.** Chosen (the user's proposal, modelled on BFS live queries: a query stays open and its result set changes under it).
3. **2, plus the app remembering its last first screen** to draw at once while the view opens. A small add-on, built only if 2 alone misses the 2 s goal on the Mi Box.

## Decision

### 1. Views
A **view** is a query that vorkd keeps open for a client:
- **filter:** the existing query terms (`type=photo`, `has:path`, `taken>=…`, `find^=tar`), AND-ed; a term may list alternatives for one key (`type=photo|image`, for the legacy type names), which is the only OR (decided 2026-12-14);
- **order:** one or more `(key, ascending|descending)`, ties broken by record ID. Records without the first order key come last. A list-valued key orders by its first element;
- **keys:** the attributes to return per record (`taken`, `block:thumb`, `title`); the record ID always comes;
- **window:** where to read and how many: from the start, from the end, or from an **anchor** (a record's order values and ID) forward or backward, with a count.

Opening a view answers with the window's rows, the view's **total count**, and a **version**. Moving the window reads another range of the same view. Positions are by anchor, not by offset: an offset deep in a big set would mean counting everything before it. Where an app needs a position (a scrollbar), it gets it from group counts (2) or from the total count; a row's position may be approximate.

### 2. Group views
A **group view** groups a filter's records by a key or a **bucket** of a key, and returns per group: the value, the **count**, and the keys asked for of a **representative record** (the first in the view's order: an album's cover track, a month's newest photo). Groups are ordered and windowed like rows.

Buckets: `year`, `month`, `day` of a time value; `dir` of a path (its parent folder); `prefix(n)` of a string (first letters for an A–Z index). A list-valued key groups each record under each element (a photo in two albums counts in both; `person:*` keys group by person).

A group view answers "albums with their track counts", "photos per month" (the timeline scrubber), "people and how many photos each", "photos per library", "map markers per cell" (with `cell` at a zoom level).

### 3. Live updates
A view is live. A client **waits** on a view with the version it has; vorkd answers when the view changes, with **deltas** for the window: a row inserted at a position, removed, or updated, and the new total count. For group views: a group's count or representative changed, a group appeared or went. When too much changed (more than a window's worth, or a library rewrite), the answer is **"read the window again"**, which is one window, never the whole set.

vorkd computes deltas from the change log (ADR-0040): for each changed record, its old and new membership in each open view and its old and new place relative to the window. The work is per changed record and open view, not per library record.

A client that was away (the app was stopped) reopens its views; nothing is cached on the client side across starts (approach 3 aside).

### 4. Search
Search is a filter term on a **`find`** attribute: a list of normalized words (lower case, diacritics kept as written plus a folded form, split on non-letters) from the record's names (`title`, `name`, `given`, `family`, `audio.title/artist/album`, `media.title`, the file name). `find^=tar` matches words starting with "tar" through the existing ordered index. Writers that know the names write `find`: vork-extractd for files, vork-classify for matched media, the apps for records they create (contacts, events, places). The map importer already does this.

### 5. Grouping keys are written, not derived in apps
Whatever an app groups or orders by must be an attribute in the record. **They are written by the library's own writers' vork-extractd** (decided 2026-12-14, the user): the owner's node extracts, and everyone who reads the library, a friend's Mi Box included, gets the keys with it and computes nothing. A library whose writers run an older vork-extract lacks them: its records still show, by file name in `path` order, ungrouped and unsearchable, until its owner updates.

**Who writes which key** (decided 2026-12-14): extractd writes only what follows from the record itself, under its own keys; knowledge from outside (vork-classify's catalogue matches, a person's correction, ADR-0039) stays under `media.*` and is never written by extractd. Where both exist, a view's group key takes the outside one first: an app groups series by `media.series` if present, else by extractd's `file.series`. A view's order and group keys may therefore name a key **with fallbacks** (`media.series|file.series`), evaluated per record in that order.

Keys:
- Media (extractd, from folder and file names by the rules Media's catalogue uses today): `file.kind`, `file.series`, `file.season`, `file.episode`, `file.title`, `file.year`; vork-classify's `media.*` take precedence.
- Music (extractd, from tags, cue sheets and folder names by the rules vork-music uses today): `audio.album`, `audio.albumartist`, `audio.track`, `audio.disc` as now, plus `audio.albumkey`: the album artist, album and year, normalized, so the same album merges across libraries and folders; a MusicBrainz release ID (`media.source`), where classify matched one, takes precedence and separates releases.
- **Sort keys:** strings sort by raw bytes in the index (upper case before lower, õ after z), so extractd writes a `sort.<key>` for names lists are ordered by (`sort.title`, `sort.artist`, `sort.name`): case folded, a leading article dropped (the, a, an), diacritics kept, so Estonian letters order as bytes within lower case. Locale-specific collation is out of scope.
- Photos: `taken` falls back to `mtime` at extraction, so ordering needs one key; albums are the existing `album` list key.
- Map: `cell` at the zoom levels the map groups by, from `geo`, by extractd and by whoever writes `geo`.
- Contacts: `phone.norm`, `email.norm`, written by the contacts app and the phone sync when they write a contact, and by extractd for contacts without them.

Apps no longer parse paths for grouping. A writer's rules for these keys live once, in vork-extract.

**Derived keys are part of the format** (decided 2026-12-14, the user). Their names, value types and rules (how `file.series` follows from a path, how `audio.albumkey` and `sort.*` are normalized, how `find` splits words, which `cell` levels exist) are specified in `vork-core`, not only implemented in vork-extract, with test vectors (`crates/vork-core/test-vectors/derived-v1.json`), so that any implementation derives the same keys from the same record, and a reader can rely on them. Each record carries the rules' version it was derived with (`derived = 1`); readers group by the keys whatever the version, and a writer's extractd re-derives records with an older version. A change to a rule is a new version, never an edit of v1.

**The first pass writes every record once.** Existing libraries gain the keys through extractd's version marker (as the `-v2` re-read of videos on 2026-12-11), in batches, on the always-on node that runs extractd for the library (TrueNAS, cafa), not on phones or laptops. Every member syncs those changes once and every node's change log starts afresh once; that cost is accepted.

**Deployment order** (2026-12-14): the servers that run extractd for a library (TrueNAS, cafa) are upgraded first and their first pass is let sync before desktops' and laptops' extractd is upgraded; all nodes running extractd on one library are upgraded together, because an extractd from before part 2 unsets `audio.albumkey` (an `audio.` key) when it re-extracts a record. An extractd on an app token needs the derived keys among the token's keys.

**Who owns a derived key** (2026-12-14): extractd owns the derived keys only on records with a `path`; on records without one (contacts, events, imported places, whose writers may set `find`, `cell`, `phone.norm` themselves) it only adds the derived keys that are absent and never changes or removes one. A record whose `derived` is above the version an extractd knows gets no changes from it.

**Rules of v1** (2026-12-14): stated in `vork_core::derived`'s module doc, one by one, and pinned by the vectors. The music keys follow vork-music's rules (album artist from tags, the artist's folder, the first artist of `A; B`, else `Various Artists`; disc folders; `(year)`/`[year]` album names), with the cue sheet first.

### 6. Things that need a whole set
- **Contacts' duplicates:** a group view over normalized phone and email keys (`phone.norm`, `email.norm`, written by the contacts app and the phone sync) returns only groups with count ≥ 2.
- **Calendar:** events in a date window (`start` range) plus every repeating event (`has:rrule`), which is few. Birthdays: a group view of contacts by `birthday` month-day bucket.
- **Media's Next Up / Continue watching:** views over play-state records (`type=play`, ordered by `last`), then the next episode by `media.series`/`season`/`episode` order.
- **Music's cross-library albums:** a view can take several libraries; rows say which library they are from, and groups merge on the group value across libraries.

### 7. Where views run
- Views run in the vorkd of the device. The 2 s goal is for a library the device holds: measured from launching the app, with the device's vorkd already running (on Android the storage app's service); vorkd answers local views as soon as its store is open, before it has reached the vØrk node. They belong to the client's API connection and close when it closes; vorkd limits the number of open views per client and drops views a client stopped waiting on for a while.
- The same requests work over a Link to an own node (ADR-0019 layer 1), so a device that doesn't hold a library (a lazy member, the Mi Box with a big library) asks the home server. Windows keep those answers small. This comes after the local version.

### 8. libvork and the apps
- libvork gets a `View` client type (open, move, wait for deltas, close) and a group-view counterpart, blocking and async. The JNI layer of each app exposes view handles; Kotlin keeps a window around the visible position (a paged list adapter) and applies deltas.
- `QueryCache`, `shared_query_cache` and ADR-0040's query file are **removed** once no app uses them. With vorkd on the same device there is no offline case for a local library; a view served by an own node over a Link that can't be reached says so (approach 3 is the remedy if that turns out to matter). `Query` and `LiveQuery` stay for small reads and the CLI. The change log stays: views use it.
- Migration order: Photos (worst case), Music, Media (with the extractd rules of 5), Map, Contacts, Calendar. Each app is done when it never reads a whole library.

## Consequences
- vorkd does more work per open view and per change; the cost is bounded by windows and changed records, not library size.
- Grouping rules move from three apps into vork-extract; existing libraries need one extraction pass to gain the new keys (`find`, `media.series`, `audio.albumkey`, `cell`).
- Apps become thin: a view handle and a window, and their Rust cores lose most of their model-building code.
- The Jellyfin-compatible server in vork-media (dropped for the own app on 2026-12-11) is not migrated; it is removed with `QueryCache`.

## Left to the builder
- The request names and wire shapes; how deltas are encoded.
- How a view's total count and group counts are computed and kept current (counting an index range, cached per view, updated by deltas), as long as the goals hold.
- When vorkd uses the order key's index and filters, or uses the filter's index and sorts (a selective filter on a big library).
- Window sizes and the "too much changed" threshold.
- The exact word normalization for `find`, within Decision 4.
