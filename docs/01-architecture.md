# Architecture

## Three primitives

1. **Encrypted chunks**: content (from IPFS).
2. **Prolly-tree database**: attributes, indexes, queries (from BeFS).
3. **Signed chain of roots**: history, libraries, permissions (from Reticulum-style identities, now vØrk's).

Files, folders, albums, packages, versions and branches are all combinations of these.

## 1. Content: encrypted chunks

- Chunking: content-defined chunking (FastCDC), 8–16 KiB pieces that all seal into the 16 KiB class (about 10 % padding, sizes reveal nothing). See [ADR-0008](adr/0008-chunk-encryption-and-cid.md).
- **Each chunk is encrypted separately** with its own key/nonce and MAC. A chunk can be verified and decrypted on arrival, independently of the others, which enables random access and streaming.
- **The CID is computed over the ciphertext**, so pinning nodes verify integrity without the key. The hash of the content itself lives in the encrypted manifest.
- Chunks are padded to fixed size classes so the type doesn't leak through the size.
- **Manifest** = Merkle tree mapping byte range → chunk CID. Large files get a tree, so reading one byte of a 10 GB file costs a couple of manifest nodes and one chunk.

### Key schemes (always encrypted; the key choice determines the dedup scope)

| Content | Key | Dedup |
|---|---|---|
| Public (packages, public documents) | convergent: `HKDF(hash(chunk))` | network-wide |
| Restricted (internal packages, group content) | `HKDF(publisher_secret, "vork-storage/v1/restricted" ‖ name ‖ channel)` | across versions of a line |
| Personal | random | none |

- `publisher_secret` is a separate 256-bit secret, **not** the vØrk identity's private key.
- With deterministic keys, the construction is SIV-style, with the nonce derived from the content. See [irreversible decisions](02-irreversible-decisions.md).
- The content key is wrapped for the reader the way a Reticulum SINGLE packet does it: ephemeral X25519 → ECDH → HKDF → Token (AES + HMAC-SHA256). Ratchet keys are used where possible (forward secrecy).
- Groups use a shared group key, wrapped separately for each member, and the key is rotated when a member is removed.

## 2. Database: records and attributes

- **Record** = stable random ID + attributes + 0..N blocks (CIDs). An image in several resolutions is one record with several blocks. A contact may have no block at all.
- **File identity ≠ version.** Mutable attributes (album, tags, path) attach to the record ID. Content-derived ones (EXIF, duration, dimensions) attach to the CID.
- **Attribute record:** `(record_id, identity, key, value, seq)`, signed. CRDT: LWW per (identity, key). File content versions are multi-value, so conflicts are visible.
- **Indexes:** Prolly trees (content-addressed B-trees). The same content gives the same root, and sync transfers only the branches that differ.
- **Blind index:** index key = `HMAC(group_key, "key=value")`. A remote node can only do exact matches. Range and prefix queries run locally after sync.
- **Query language:** minimal (=, range, prefix, AND/OR), BeFS-style. Geo as geohash prefix.
- **Live query:** subscription over a Link. The node sends only the new CID and the changed attributes.
- **A folder is a query.** An album is `album = "Prangli 2026"`.
- **POSIX view:** `path` is an attribute. Rename = attribute change, and a folder = prefix query. `path` isn't unique, so a conflict is presented as `plan (2).txt`.

## 3. History, libraries, permissions

- **Database root CID = snapshot.** A version is a root.
- **Commit:** `{parents[], db_root, author, time, message, signature}`, encrypted. A branch is a reference to the latest commit. Two heads = conflict, and a merge commit resolves it.
- Changing several records under one root is an atomic commit.
- History queries are ordinary queries against an older root.
- Sub-namespaces are versioned independently (photo collection ≠ system configuration).
- **Every modification is a version** (one API call, one transaction, or one file save). Every version is kept by default. A library can opt into thinning, which drops only old content, never commits. See [ADR-0006](adr/0006-versioning-and-sharing.md).
- **Multi-writer:** each writer has its own append-only chain. The library state is the merge of all heads, and every reader validates signatures and capabilities on merge.
- **Sharing:** a share is a library, either a group library (all members write) or a filtered read-only projection with its own key.
- **Library** (a namespace in the code and formats: `ns`) = a 16-byte ID derived from its creator's writer key, reached through its members' nodes on vØrk. Updates carry a per-writer sequence number (rollback protection) and propagate via announce.
- **Capabilities** (UCAN-like): `{issuer, audience, resource, action, expiry, proof}`, content-addressed. Delegation chain where each link may only narrow. Read permission = key, and write permission = signature.
- **Revocation:** short expiry times plus signed revocation records. Revoking read access = key rotation.

## Write path

1. The application writes to a local overlay (POSIX).
2. On close/fsync (with a delay), the commit runs chunking → encryption → CIDs. Unchanged chunks stay the same.
3. **Content first, then the reference:** chunks go to pinning nodes (with a lease), and only then the signed manifest and root.
4. Confirmation: "only here" vs "N copies on the network" (signed receipts).
5. Databases and VM disks stay local and go to the network only as periodic snapshots.

## Read path

- FUSE: `read(offset, len)` fetches only the chunks it needs, with readahead on sequential reads.
- Many chunks in one request in a vØrk session (`/vork/get [cid1, cid2, ...]`), in parallel from several nodes.
- **Images:** several resolutions as separate CIDs. Progressive format (JPEG XL). Opening an album prefetches thumbnails.
- **Audio/video:** MP3 frames are independent, and MP4 uses faststart/fMP4. Chunk boundaries follow GOPs, and adaptive bitrate variants are separate CIDs.

## Garbage collection and lifetime

- Nodes are blind, so graph-based GC is impossible.
- **A pin is a lease:** a signed "keep these CIDs until X". If it isn't renewed, the chunks are deleted. The lease is expressed as a **list of chunks**, so structure doesn't leak.
- Cache (LRU) ≠ pin.
- **Local store:** metadata always fully local; content in pinned / cache / serving tiers, stored as ciphertext. `keep:<device>` tags and query-based keep rules pull chunks proactively for offline use. See [ADR-0005](adr/0005-local-store-offline.md).
- **On disk:** no special filesystem. Slab segments per size class plus a redb index on any Linux filesystem; self-verifying, crash-safe (content first, then index), exportable as a bundle. See [ADR-0007](adr/0007-local-store-layout.md).
- Renewal can be delegated to a pinning service via a capability.
- **Seeking and replication** ([ADR-0010](adr/0010-continuous-seeking.md), proposed): a persistent chunk-level want-list and an event-driven seeker (`have` / `get` / `put` / `lease` / `receipt`). Missing data is a normal state that fills in as holders become reachable.
- **Redundancy by default** ([ADR-0011](adr/0011-redundancy-by-default.md), proposed): every piece of own data has a replication target, met by own-node pools, recruited peers and volunteer storage nodes, with repair and storage proofs.
- **Disk budget** ([ADR-0012](adr/0012-disk-budget.md), accepted as prototype): a store size limit and a free-space reserve; evict cache first, refuse new leases next, never silently drop pinned data or active leases.
- **Placement follows need** ([ADR-0014](adr/0014-placement-follows-need.md), accepted as prototype): every node is a storage node by default; whoever needs data leases it to the nearest storage nodes (hops and link cost), renewing keeps it alive, and unneeded copies expire.
- **Multi-writer libraries** ([ADR-0017](adr/0017-multi-writer-namespaces.md), proposed): each writer commits operations to its own chain; every member merges all chains per field in stamp order; grants decide whose operations count; members sync each other without a server.
- **Signed channels** ([ADR-0015](adr/0015-signed-channels.md), proposed): a writer's signed chain of commits and a signed head; followers verify, update automatically and mirror. The basis for sites and app updates.
- **Slow links** ([ADR-0013](adr/0013-slow-links.md), proposed; written for LoRa under Reticulum, vØrk is IP-only): a slow link carries the control plane; bulk only on explicit request within an airtime budget; prioritised sending; inline tiny files and compression before encryption (format, pending).
- **Deletion = key destruction.**
- Archive nodes deliberately pin valuable public content (library).

## Packages (Haiku hpkg model)

- A package is a manifest/CID. It's mounted (packagefs/FUSE), not extracted.
- Activation = a signed CID list, so update and rollback are atomic.
- `.PackageInfo` provides/requires → attributes. A repo is the query `type=package AND publisher=<id>`.
- Two levels: system library and user library.
- Reproducible builds: several identities sign the same CID.
- Prototype: the real hpkg format plus a FUSE driver that reads from vØrk storage.

## Client / OS

- **Native API:** `vorkd` (cache, database, crypto) is the machine's storage daemon; it reaches other nodes through the machine's vØrk node ([local API](https://github.com/vooteleaer/vork/blob/main/docs/06-local-api.md)). Applications use `libvork` over a local endpoint (a Unix socket; a named pipe on Windows) and work with records, attributes, queries and history directly, with no paths. Each app gets a narrowed capability. Local and remote use the same messages. See [ADR-0004](adr/0004-native-record-api.md) and the [API draft](07-api.md).
- **OS integration:** the file tree is one client of the native API, exposed through thin frontends. Linux (libfuse) is the primary target, Windows uses the Cloud Files API, and Haiku (userlandfs, native attributes and queries) is started. See [ADR-0002](adr/0002-os-integration.md).
- **Clients of the local API today:**
  - the `vork-storage` CLI;
  - `vork-web --dashboard`, storage's pages in the vØrk dashboard ([ADR-0032](https://github.com/vooteleaer/vork/blob/main/docs/adr/0032-application-pages.md));
  - `vork-mount`, the FUSE file tree: attributes as xattrs, `.query/` directories, reads on demand, writes through write sessions;
  - `vork-cloudfiles`, the same tree in Windows Explorer as a Cloud Files sync root: placeholders hydrated on demand, changes in the folder written back, "Always keep on this device" as keep tags;
  - `vork-gateway`: libraries as local read-only websites, one origin each;
  - `vork-haikufs` (started): a library as a Haiku volume, attributes and live queries in Tracker;
  - `vork-extractd`: attributes from what's in files, an app with a key limit ([ADR-0023](adr/0023-attribute-extraction.md)).
- **The local API's building blocks:** records and queries, transactions (several changes as one commit), `watch` (wait for a library to change), write sessions (content written in place without holding it whole), and on-demand range reads.
- ~~Thin client~~ (removed from the plan, 2026-11-11): a minimal local bootstrap, with applications and data on the network. **The local disk is a cache**, and a pinned set enables offline use.
- **Identity travels with you:** a YubiKey (device key, authorised by the root) plus a root identity kept offline. Login issues a short-lived session capability.
- ~~USB stick layout: EFI (UKI) · bootstrap EROFS + dm-verity · F2FS cache with LUKS (bound to the YubiKey) · writable layer on tmpfs.~~
- Client: Linux first. Haiku later, as a UX demo (native BFS, Tracker and packagefs). Infrastructure: Alpine (pinning, transport and gateway nodes).
