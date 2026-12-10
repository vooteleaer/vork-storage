# ADR-0038: The read path, as a file system's

- **Status:** proposed, 2026-12-10. Step 1 built (ee9710c).
- **Date:** 2026-12-10
- **Irreversible:** no. How a node fetches and in what order; no format, no crypto. Larger chunks (step 6) are a writer policy and get their own ADR.

## Context
Storage was built for sync: fetch a whole file, keep copies, put a record in a library. A delay of seconds before a fetch starts didn't matter there. A media server (vork-media, a Jellyfin-API server on vØrk storage) reads films as they play. What counts then is the time to the first byte and how evenly the data comes after it.

The first measurement (2026-12-10, TrueNAS → the PC, a member on the other side of the home network, vØrk tunnel ~1.8 MB/s by ssh):

| | Before | After step 1 | And 16 reads in flight |
|---|---|---|---|
| A 16 KiB read | 13–20 s | — | — |
| A 1 MiB read | 7–28 s | 1.2–3 s | — |
| A stream | ~40 KB/s | — | 1.15–1.34 MB/s |

Where the time went, from the timing a slow read now logs: each read passed over every own lease three times (whom to ask, then each round's ranking), about 2 s each on a node with thousands of leases. The rest was round trips: `have`, then `get`, one after the other; a manifest round before the data round.

IPFS (Kubo's Bitswap) solves the same problem and is worth learning from:
- **Blocks of 256 KiB by default.**
- **A want list:** many CIDs asked at once, answered as they're ready.
- **`want-block` straight away to a peer a session knows has the file.** `want-have` goes only to new peers.
- **Sessions:** peers that gave a file's blocks are asked first for its next ones.
- **Prefetching of a DAG's next nodes.**

What IPFS doesn't do (encryption, per-item access proofs, padding, leases) is ours to keep. The slowness found here wasn't their price.

## Decision
The read path gets a file system's budget and the work to meet it, in this order:

1. **A file's own leases by an index** (OWN_ROOTS, root ‖ lease id), not a pass over all of them. Built anew when the store opens, so an older binary in between can't leave it behind. *Done.*
2. **A measurement anyone can repeat:** `scripts/bench-read.sh` times a cold 16 KiB and 1 MiB read and a 64 MiB stream from a named member. It is run before and after every change to this path. A read over 2 s logs where its time went (built with step 1).
3. **No `have` to a peer known to hold the file:** a member keeping the library whole, a holder with a receipt, or the source of this file's last chunks. Go straight to `get`; whatever it lacks is asked of others.
4. **Several requests in flight on one Link** (a want list): a read's `get`s go out together, not one after another.
5. **A read session per open file in vorkd:** it remembers the peers that answered, and prefetches the manifest's next nodes and the next range while the reader is still on this one. The pace is even, not following the reader's bitrate: a holder watching the pattern shouldn't learn what is played (ADR-0010's request-pattern leaks). Apps then need no read-ahead of their own.
6. **Larger chunks for large files:** a writer policy, decided separately. Below a low threshold (about 1 MiB) files keep today's chunks; above it, chunks in the 256 KiB class, common enough to say little.

The budget, on a LAN member, once steps 3–5 are in:
- a chunk already here: under 10 ms;
- the first byte of a cold read: under 200 ms;
- a stream: at least half of what the vØrk tunnel carries between the two nodes.

## Consequences
- vork-media, vork-cloudfiles, the FUSE mounts and music all read faster. None of them changes.
- The PC's vorkd runs step 1 since 2026-12-10 (`vorkd.exe.prev-20261210` is the one before). The other nodes get it with the next storage build.
- The tunnel itself becomes the limit (1.8 MB/s between the PC and TrueNAS, which is below what a 4K film needs). That is vØrk's to look at, not this ADR's.
