# ADR-0039: vork-classify: what a file is, from online catalogues, with a confidence

- **Status:** accepted, 2026-12-11. Step music built (676b0ac): tried on the PC (meedia-test, music).
- **Date:** 2026-12-11
- **Irreversible:** no. A separate program and attribute conventions; no format, no crypto.

## Context
vØrk Media (the own phone and TV app, 2026-12-11) shows films, series, music and audiobooks straight from vØrk storage. What it knows about a file comes from its records: `path`, what vork-extractd reads from the file itself (`audio.*`, `duration`, `taken`, `camera`, `geo`) and, since 2026-12-11, `media.kind = personal` for one's own videos. Nothing says which film a file is, which release an album is, or what its cover, poster and description are.

Catalogues know: MusicBrainz and the Cover Art Archive for music, TMDB (or TVDB) for films and series. Matching against them goes wrong easily: an album has many releases (original, remaster, deluxe, countries) that differ in track count and lengths; films share titles. A wrong cover written into a record reaches every device.

The user decided (2026-12-11):
- Classification is a tool of its own beside vork-extractd, not inside it.
- Its results go into the records, as for every other attribute, so every app and device sees the same thing.
- A result is written at once, with a confidence score, even when the score is low. An app shows a low one as a possible match, to confirm or correct.
- No list of candidates is stored. When a person starts correcting, the app searches live, and the search ranks with the same matching as the classifier, so its scores are comparable.
- A person's choice is final: the classifier never changes it.
- No Google.
- It runs on shared and public libraries too: what a library spreads, catalogue texts and pictures included, is its owner's responsibility, as its files are.

## Decision

### A program of its own, online, that never opens files
`vork-classify` (in this repo, beside vork-extractd) runs on one node of the user's, in its own container **with** network access. vork-extractd stays offline: it is the program that parses untrusted file content (pictures, videos, documents), and it gets no way out.

vork-classify:
- reads records' attributes only (`path`, `name`, `audio.*`, `duration`, `media.*`, `type`), never their content blocks;
- writes only `media.*` keys and `block:cover`/`block:poster` blocks (its app token: `vork app add classify --library … --write --keys media.*,block:*,@content`; vorkd lets an app store a block only with `@content`, which would also let it replace a file's content: the program never does, and keeps a file's own content block first, checked against the record as it is just before writing);
- is the only one that asks the catalogues. The phone and the TV never do: what is watched or listened to doesn't leave through them.

### Attributes
| Key | Type | Meaning |
|---|---|---|
| `media.kind` | Str | `personal`, `movie`, `episode`, `track`, `audiobook` (vork-extractd writes `personal`) |
| `media.title`, `media.year`, `media.description` | Str/Int/Str | what the catalogue says, in the user's language when it has it |
| `media.series`, `media.season`, `media.episode` | Str/Int/Int | an episode's series and place |
| `media.source` | Str | which catalogue entry: `musicbrainz:release/<id>`, `tmdb:movie/<id>`, `tmdb:tv/<id>/<season>/<episode>` |
| `media.recording` | Str | a track's own `musicbrainz:recording/<id>` (its album's is `media.source`) |
| `media.match` | Float | 0.0–1.0, how sure the match is; 1.0 when a person chose it |
| `media.by` | Str | `person` when a person chose or corrected it; absent for the classifier |
| `block:cover` / `block:poster` | Int | index of the picture block (as `block:thumb`, ADR-0026) |

Rules:
- The classifier writes only records without `media.by = person`, and only its own keys. A person's choice locks the record's `media.*` as a whole (builder's call: one rule, easy to see); removing `media.by` hands it back to the classifier.
- It looks only at the libraries its app token names: the user chooses them (Music, Films), so photo libraries send no queries.
- It writes a result whatever its score; `media.match` says how sure.
- A file's own identifiers win over any guess: MusicBrainz IDs in tags (Picard's), an `.nfo` beside a film with an IMDb/TMDB id, give `media.match = 1`.

### Matching
- **Music:** an album is the tracks of one folder with one `audio.album` (and album artist). It's matched as a whole: track count, each track's length, disc count, year. Score is the share that agrees; an album whose track count differs from every release scores low. Every track gets the release's `media.source` and its own recording.
- **Films:** title and year from the path (`Movies/Title (2023)/…`), the length against the catalogue's runtime.
- **Series:** `Show/Season 1/S01E02` from the path, the series matched once, its episodes by number.
- **Audiobooks:** later.
- The matcher is a library both the classifier and the live search use: one scoring.

### Pictures
A cover is stored once per album (one `Put`) and every track lists the same cap; a poster once per film or series. vork-extractd changes with this: when it rewrites a record's blocks (new content, thumbnails), it keeps the blocks other programs named (`block:cover`, `block:poster`) and their indexes, instead of replacing the list with its own (builder's call; until then the two would undo each other).

### Live search for corrections
When a person corrects a match in an app (vØrk Media, vork-web), the app asks vork-classify, over vØrk, to search, with what the record already says as the starting query. vork-classify answers with ranked entries and their scores; the person picks one, and the app sends the choice to vork-classify, which writes it, the cover included, with `media.match = 1` and `media.by = person` (builder's call: the app never needs the catalogue, and the order of writes doesn't matter). Only the user's own devices may ask (source addresses in the vØrk range, as vork-web's `--trust`).

### Where it runs
A container of its own on the node that holds the libraries (TrueNAS first), with internet access, reaching vorkd by the apps socket as vork-faces does, its search port published on the host so the user's devices reach it at the node's vØrk address (builder's call).

### Order
1. Music (MusicBrainz and the Cover Art Archive need no key).
2. Films and series (TMDB needs an API key: the user's).
3. Audiobooks.

## Approaches considered
1. **All in vork-extractd.** One program, but the process that parses every file of every library would get internet access. Rejected.
2. **A separate vork-classify reading attributes only (chosen).** The online part never sees file content; its token limits what it can write.
3. **Each app looks things up itself.** Every device would repeat the queries and tell the catalogues what is played, and results would stay on that device. Rejected.

## Left to the builder
- The thresholds in the scores and how lengths are compared (tolerance per track).
- Rate limits: MusicBrainz asks for one request a second and a User-Agent naming the application (not the user).
- How the cover picture is stored once per album and pointed to from each track.
- The search API's shape (HTTP over vØrk is assumed).
- How often a library is looked at again (new files; low scores retried after a while, as catalogues grow).

## Consequences
- Records gain `media.*` keys and cover blocks; apps that don't know them ignore them.
- A low-score result is visible as a guess, not hidden: apps must show `media.match` below a threshold as "possible match".
- The classifier's node makes requests to MusicBrainz/TMDB that say what is in the libraries (titles, not files). It's one node of the user's choosing.

## Addendum 2026-12-11: tasks chosen per library
The user: the setting lives in the program's own settings store; each library can have several scrapers, added in any order, and the highest score wins; the program writes to the libraries it can, and read-only libraries are untouched. Later, subtitle translation (DeepL) is another kind of task in the same settings.

- **Settings file** `classify.json` next to the token (`/data/classify.json` in the container; `--settings FILE`, default `<store>/classify.json`): per library, keyed by the library's creator key (from its address `vork-ch:1:<creator>:<read key>`; names are local, and the read key would let anyone who sees the file or page read the library), a list of tasks. A task has a `type`: `scraper` now (`{"type":"scraper","scraper":"musicbrainz"}`), `translator` later. Types and scrapers this build doesn't know are kept as written and skipped.
- **Libraries** are the ones the token can see (`NsInfo` answers) and this node may write. A library the program can only read is listed as read-only and never written. A library not in the settings does nothing (builder's call: off by default, so a new token reaching Photos writes nothing until chosen).
- **Several scrapers:** every scraper of the library tries the album; the highest score is written, and `media.source` names its scraper (`musicbrainz:release/…`). On a tie the current source stays, else the first in the list (builder's call: no flapping between equal matches). A scraper failing (busy, down) doesn't hold the others back: the best of those that answered is written, a weak score included (the user: a weak match is better than nothing; weak ones are reviewed and corrected by hand later). Only when none answered with a match and one failed is the album left for the next pass.
- **Settings page** at `/` on the search port (8743), own devices only, as `/search`: each library, whether it is writable, its tasks; saving one library (`POST /settings`, JSON only) writes the file and starts a pass at once.
- **`/search`** asks every scraper of the album's library and ranks the answers together; `/choose` takes the source of any of them.
- `--ns` stays for trying by hand (MusicBrainz on the named libraries, settings ignored).
