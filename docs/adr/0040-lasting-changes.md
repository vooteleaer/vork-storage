# ADR-0040: Changes that last, and query answers kept on disk

- **Status:** proposed, 2026-12-13.
- **Date:** 2026-12-13
- **Irreversible:** no. A new index table and a cache file per app; neither is a format other nodes read.

## Context
Apps read whole libraries. vork-photos, vork-media and vork-music ask vorkd for every record of a library when they start (Photos: 34 138 records, ~35 MB of text). On the PC that query takes 2.4–3.4 s; on a phone or tablet several times as long, and the app then turns it all into JSON and parses it. A tablet with a 192 MB heap ran out of memory doing so (2026-12-13).

Most starts don't need it. Usually little or nothing changed since the app last ran. Two things already exist to say what changed:

- **vorkd's `Changes`:** the records touched since a change count. Its log is kept in memory only, from vorkd's start, and its counts start at vorkd's start time (`changes_base = now_ms()`). After vorkd restarts, every count an app holds is "from before", and `Changes` answers "read it all".
- **libvork's `QueryCache`** (`shared_query_cache()`): keeps answers and brings them up to date with `Changes`. It too is kept in memory only. All three apps use it, but each start of an app begins with it empty.

On Android, vorkd and apps are stopped often, so in practice every start reads every library whole.

## Decision
Both halves last across restarts.

1. **vorkd keeps its change log in the index.** A library's change count and the records each change touched go in a table of the store's index. They are written in the same write transaction that applies the changes to the records (`apply_records`), so the log always matches the records. The same limit holds as now: the IDs of the last `CHANGE_LOG_MAX` (50 000) touched records, the oldest dropped first.
   - **A new log starts above every count the store gave before:** at `max(now in ms, the store's highest count so far + 1)`, the highest kept in the index for the whole store. A count from an older log is therefore below the new log's start, and `Changes` answers "read it all": never a wrong "nothing changed", even with a clock set back. A count from another store is told apart the same way, as far as clocks allow.
   - **A library with no log yet** gets one at first use (a `Watch` or `Changes` on it), so a library that never changes keeps one count across restarts instead of a new start time each time.
   - **Changes are numbered in the transaction that applies them.** `apply_records` is told what to do with the log: add the touched records as the next change, or start the log afresh. vorkd's watchers are woken after the commit, as now.
   - **A rewrite of a library's view** (`replace_namespace`) logs the records that differ, as any change. Over the limit (as at first indexing), the log starts afresh. `ns_changed` without records (deleted, undeleted, a channel replaced) starts it afresh, as now.
   - **Leaving a library** deletes its log with its records.
   - **A close that didn't keep the logs starts them all afresh.** A vorkd that keeps logs marks the store at a clean stop, and takes the mark at start. Without it (an older vorkd ran in between, or a crash), records may have changed with no log entry, so every library's log starts afresh and apps read it whole once.
   - **The protocol is unchanged:** `Watch`, `Changes` and their answers mean what they did. Only their counts no longer reset when vorkd starts.

2. **libvork's `QueryCache` can be kept in a file.** An app names a file once, through `libvork::keep_query_cache(path)`. The cache is read from it at the first query, and read at the cache's first use (not when the file is named, which an app does on its main thread), and written back when records in it changed: at most every 30 s, encoded from references under the cache's lock and written outside it, and when the app asks (`flush_query_cache()`). The file holds each answer's library, terms, change count and records, as MessagePack (`rmp_serde`, which libvork already uses). It is written to a temporary name of its own (with the process ID) and renamed, so a stopped app never leaves half a file. A file that won't read is ignored and replaced.
   - **Per app, in the app's own cache folder.** Another app's answers aren't readable to it: an app's token may see less.
   - **Its size:** the answers the cache already keeps (at most `QUERY_CACHE_MAX`, 32). Photos' is about the size of its records.

3. **The apps name the file.** Every app that uses `shared_query_cache` (vork-photos, vork-media, vork-music, and vork-contacts, vork-calendar and vork-map) calls `keep_query_cache` at start with a file in their cache folder: on Android `context.cacheDir`, elsewhere the platform's cache directory. Nothing else in them changes for this.

4. **vork-photos' list reaches Kotlin in pages.** The whole list no longer crosses JNI as one JSON string. `photos()` keeps its result in the native side as one snapshot, and Kotlin takes it in pages of 2000 from that snapshot, so a change between pages can't mix two versions. The tablet's crash came from the one string and its parsed tree, held at once. Media and Music keep their one answer for now (their lists are smaller); they move to vorkd's pages with the next ADR.

## Consequences
- **A start where nothing changed asks vorkd one `Changes`** and gets back no records: well under a second instead of a whole read.
- **After writes elsewhere, only the touched records travel.**
- **A whole read still happens** the first time, after an index rebuild, and when more than 50 000 records changed since the app last ran. It then comes in pages.
- **Each change writes the touched IDs into the index** (16 bytes per record), in the transaction it already makes.
- **The cache file holds library records on the device, outside vorkd's store.** It's in the app's own cache folder, which other apps can't read, and the system may clear it; then the app reads the library whole once.
- Older vorkd with a newer app: as now, the cache is brought up to date only while vorkd keeps running.

## Not done
- **Record fingerprints** (all IDs with a hash, compared with the app's copy) as the fallback for when the log can't tell. Considered and left: it would make the rare whole read cheaper, at the cost of a scan on every such start.
- **Apps asking only for what they show.** This is the next step, with its own ADR, decided with this one (the owner, 2026-12-13): vorkd answers queries sorted, in pages, with only the keys asked for, and with summaries (album names and counts, people and counts). Photos moves to it first; Media and Music follow once vork-classify writes their groupings (series, albums) into the library. Until then, this ADR makes every app's start fast.
