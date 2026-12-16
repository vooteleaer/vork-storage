//! vorkd (prototype): the vØrk storage shared instance.
//!
//!     vorkd [--store DIR] [--max-store SIZE] [--min-free SIZE] [--cache-max SIZE]
//!             [--private-requests] [--spare] [--hold-for-others SIZE] [--db-cache SIZE] [--lease-term DURATION] [--loss-target P]
//!             [--public] [--put FILE]...
//!
//! SIZE: bytes, or with a K/M/G/T suffix (powers of 1024). Defaults (ADR-0012):
//! store limit 50 % of the volume, reserve 5 % between 5 and 50 GiB, cache 20 % of the limit.
//! `--hold-for-others`: hold leased data for others up to SIZE (default: up to the
//! store limit; 0 opts out). Every node is a storage node by default (ADR-0014).
//! `--slow-link-budget`: the most a file may take over a slow link (LoRa class) before
//! only its manifest is fetched and the rest waits for a faster path (default 10m).
//! `--treat-as-slow NODE`: testing only; plan as if NODE were behind LoRa.
//! `--stamp-cost`: proof of work (bits, LXMF stamps) asked of every lease offer to this
//! node (default 20 bits: about 0.1 s per lease on a desktop, a few seconds on a Pi;
//! 0: none). `--max-stamp-cost`: the most this node pays when offering leases (default 24).
//! A solver reuses the hash state after the workblock, so each try costs one small hash.
//! `--loss-target`: keep adding nearby holders for each needed file until the
//! estimated chance of losing every copy is below P (default 0.001).
//! `--min-copies`: and until there are at least N copies, this node's own
//! included (default 3: two elsewhere), whatever the estimate says.
//! `--site NAME`: where this node is ("prangli-home"); its announces carry a
//! tag of it, and of the copies of this node's files, at least one is kept at
//! another site.
//! `--lease-term`: how long leases this node gives out run before renewal is
//! due (seconds, or with an s/m/h/d suffix; default 30d). They're renewed at half-term.
//!
//! - Owns the slab store (default: libvork::default_store_dir()).
//! - Attaches to the local prnsd as a shared-instance client and serves chunks
//!   to other nodes at `/vork/get`.
//! - Serves the local API (ADR-0004) to apps via libvork: put, get, status.
//!
//! `--put` imports files at startup (kept for scripting); normally use
//! `vork put` while the daemon runs.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use libvork::{
    read_frame, write_frame, AppInfo, AttrValue, ChannelInfo, Envelope, FollowInfo, GetStats, HistoryEntry, NsView, RecordView,
    Request, Response, Status, TxStep,
    PROTOCOL_VERSION,
};
use vork_core::{
    channel::{key_id, ChannelAddr, ChannelKey, Commit, Head, NsId},
    index,
    lease::{self, node_destination, node_destination_of, Lease, LeaseId, LeaseKey, Receipt, Renewal},
    stamp,
    manifest::{self, decode_node, decode_root, NodeEntry},
    keywrap,
    checkpoint::{state_secret, Checkpoint, Frontier},
    merge::Control,
    ops::{self, Op, OpsFile, Right, State, WriterCommit, MAX_CLOCK_AHEAD_MS},
    prolly,
    invite::{self, Invitation},
    record::{Record, RecordId, Snapshot, Value},
    share,
    open, ChunkToken, Cid, ConvergenceSecret, FileRef,
};
use vork_storage_net::endpoints::{dispatch, Decline, Incoming, NodeApi, RequestContext, RequestEndpoint, RequestEndpointPolicy, RespondToken};
use vork_storage_net::node::{Net, NetEvent};
use vork_storage_net::transport::LinkId;
use vork_storage_net::{
    fetch::{fetch_file, FetchOpts},
    node::{self, destination_hex, load_or_create_identity, parse_destination},
    protocol::{
        decode_lease_request, decode_lease_status, decode_lease_statuses, decode_prove, decode_prove_reply,
        decode_receipt_replies, decode_receipt_request, encode_receipt_replies, encode_receipt_request, MAX_BUNDLE,
        decode_request, encode_bitmap, encode_lease_request, encode_prove, encode_prove_reply,
        encode_lease_status, LeaseRequest, LeaseStatus, ReceiptReply, GET_ENDPOINT, HAVE_ENDPOINT, LEASE_ENDPOINT,
        PROVE_ENDPOINT, RECEIPT_ENDPOINT, decode_bitmap, decode_put, encode_have, encode_put, HAVE_PREFIX, MAX_HAVE,
        MAX_PUT, MAX_PUT_BYTES, PUT_ENDPOINT, HEAD_ENDPOINT, API_ENDPOINT, MAX_QUERY_TOKENS, QUERY_ENDPOINT, INVITE_ENDPOINT,
        READER_ENDPOINT, MAX_READER_PROOFS, GET_ITEM, encode_request,
    },
    seek::{pull_round, seek_round, seek_round_known},
    transport::{Transport, VorkTransport},
};
use vork_store::{tier, Accept, MadeInvite, OwnLease, PeerId, ProofState, Want};
use tokio::sync::{mpsc, Notify};
use vork_store::{CacheTier, SlabStore, BATCH_COMMITS, BATCH_OPS};
use tokio::io::{AsyncRead, AsyncWrite};

/// What the request endpoints share (the Prns node's app state).
struct Shared {
    store: Arc<SlabStore>,
    /// The node's RNS identity secret (X25519 ‖ Ed25519): signs receipts.
    identity: [u8; 64],
    /// Bytes of leased chunks this node keeps for others (0: refuse leases;
    /// None: up to the store limit, the default, ADR-0014).
    hold_limit: Option<u64>,
    /// Wakes the lease puller (a lease was accepted).
    pull_wake: Notify,
    /// Bits of proof of work asked of every lease offer (0: none).
    stamp_cost: u8,
    /// Leases whose renewal was refused for want of room, still held until
    /// they run out: (bytes, expiry). Over its limit, a holder refuses only
    /// as many as bring it back under, counting these as gone.
    shedding: std::sync::Mutex<std::collections::HashMap<LeaseId, (u64, u64)>>,
    /// Requests from own devices over a Link, answered by the daemon (ADR-0019).
    api: mpsc::UnboundedSender<ApiCall>,
    invites: mpsc::UnboundedSender<InviteCall>,
}

/// `/vork/query`: blind index search (ADR-0019). Answers only for an index
/// held here, and only to an asker that proves the search secret on this
/// link; otherwise the same empty answer as "no such index".
struct QueryEndpoint;
impl RequestEndpoint<Arc<Shared>> for QueryEndpoint {
    const ENDPOINT_ID: &'static str = QUERY_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let data = context.data;
        let n = data.len().saturating_sub(48) / 16;
        if data.len() < 64 || !(data.len() - 48).is_multiple_of(16) || n > MAX_QUERY_TOKENS {
            return Err(Decline::Ignore);
        }
        let id: NsId = data[..16].try_into().unwrap();
        let proof: [u8; 32] = data[16..48].try_into().unwrap();
        let tokens: Vec<index::Token> = data[48..].chunks(16).map(|t| t.try_into().unwrap()).collect();
        let nonce = context.respond_token().link_id.as_bytes().to_vec();
        let answer = held_index(&context.state.store, &id)
            .filter(|(_, search)| index::query_proof(search, &nonce) == proof)
            .and_then(|(desc, _)| search_answer(&context.state.store, &desc, &tokens))
            .unwrap_or_default();
        context.respond(answer)
    }
}

/// The latest index this node holds for index channel `id` (followed, or
/// its own), with that channel's search secret.
fn held_index(store: &SlabStore, id: &NsId) -> Option<(index::Descriptor, ConvergenceSecret)> {
    let (file, key) = match store.followed(id).ok().flatten() {
        Some(f) => (f.current?, f.addr.read_key),
        None => {
            let c = store
                .own_channels()
                .ok()?
                .into_iter()
                .find(|c| c.name.starts_with("idx:") && ChannelKey::from_secrets(c.signing_seed, c.read_key).addr().ns_id() == *id)?;
            let (cid, seed) = c.last?;
            let addr = ChannelKey::from_secrets(c.signing_seed, c.read_key).addr();
            let ct = store.fetch(&cid).ok()??;
            (Commit::decode(&open(&cid, &seed, &ct).ok()?, &addr).ok()?.root, c.read_key)
        }
    };
    let desc = index::Descriptor::decode(&manifest::read_all(store, &file).ok()?).ok()?;
    Some((desc, ConvergenceSecret::personal(key)))
}

/// `time (u64) ‖ state len (u16) ‖ state ‖ (count (u32) ‖ entry (16)*)` per token.
fn search_answer(store: &SlabStore, desc: &index::Descriptor, tokens: &[index::Token]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(&desc.time_ms.to_be_bytes());
    out.extend_from_slice(&u16::try_from(desc.state.len()).ok()?.to_be_bytes());
    out.extend_from_slice(&desc.state);
    for t in tokens {
        let entries = match &desc.index {
            Some(root) => index::lookup(store, root, t).ok()?,
            None => Vec::new(),
        };
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for e in entries {
            out.extend_from_slice(&e);
        }
    }
    Some(out)
}

/// Splits a search answer: time, sealed state, entries per token.
fn parse_search_answer(b: &[u8], tokens: usize) -> Option<(u64, Vec<u8>, Vec<Vec<index::Entry>>)> {
    let time = u64::from_be_bytes(b.get(..8)?.try_into().ok()?);
    let n = u16::from_be_bytes(b.get(8..10)?.try_into().ok()?) as usize;
    let state = b.get(10..10 + n)?.to_vec();
    let mut at = 10 + n;
    let mut lists = Vec::new();
    for _ in 0..tokens {
        let count = u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize;
        at += 4;
        let raw = b.get(at..at.checked_add(count.checked_mul(16)?)?)?;
        lists.push(raw.chunks(16).map(|e| e.try_into().unwrap()).collect());
        at += count * 16;
    }
    (at == b.len()).then_some((time, state, lists))
}

/// A local API request that arrived over a Link, to answer later.
struct ApiCall {
    requester: Option<[u8; 16]>,
    body: Vec<u8>,
    token: RespondToken,
}

/// `/vork/api`: the local API for the user's own nodes (ADR-0019). The
/// requester must identify; the daemon checks it against its devices and
/// answers from another task, since a request may wait on the network.
struct ApiEndpoint;
impl RequestEndpoint<Arc<Shared>> for ApiEndpoint {
    const ENDPOINT_ID: &'static str = API_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let call = ApiCall {
            requester: context.requester.map(|r| *r.as_bytes()),
            body: context.data.to_vec(),
            token: context.respond_token(),
        };
        let _ = context.state.api.send(call);
        Err(Decline::Ignore) // answered by `api_server`
    }
}

/// An invitation redemption that arrived over a Link (ADR-0020), to answer
/// once the grant is written.
struct InviteCall {
    link_id: Vec<u8>,
    body: Vec<u8>,
    token: RespondToken,
}

/// `/vork/invite`: anyone may redeem an invitation; the proof (bound to
/// this Link) is what counts.
struct InviteEndpoint;
impl RequestEndpoint<Arc<Shared>> for InviteEndpoint {
    const ENDPOINT_ID: &'static str = INVITE_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let token = context.respond_token();
        let call = InviteCall { link_id: token.link_id.as_bytes().to_vec(), body: context.data.to_vec(), token };
        let _ = context.state.invites.send(call);
        Err(Decline::Ignore) // answered by `invite_server`
    }
}

/// `/vork/reader` (ADR-0035): a reader's node keeping some of a library's
/// content asks to be named in this node's holders record. It must identify,
/// and prove on this Link that it knows the seed of a current commit of the
/// library (only its members do); the node is then noted, and the holders
/// keeper lists it if this node may write there.
struct ReaderEndpoint;
impl RequestEndpoint<Arc<Shared>> for ReaderEndpoint {
    const ENDPOINT_ID: &'static str = READER_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let data = context.data;
        if data.len() < 16 + GET_ITEM || !(data.len() - 16).is_multiple_of(GET_ITEM) || (data.len() - 16) / GET_ITEM > MAX_READER_PROOFS {
            return Err(Decline::Ignore);
        }
        let Ok(items) = decode_request(&data[16..]) else {
            return Err(Decline::Ignore);
        };
        let ns_id: NsId = data[..16].try_into().unwrap();
        let who = context.requester.map(|r| lease::node_destination_of(r.as_bytes()));
        let nonce = context.respond_token().link_id.as_bytes().to_vec();
        let store = &context.state.store;
        let commits = ns_commits(store, &ns_id);
        let proven = items.iter().any(|(cid, proof)| commits.iter().any(|(c, seed)| c == cid && ChunkToken::for_seed(seed).verify_get(&nonce, cid, proof)));
        let noted = match who {
            Some(node) if proven => note_reader(store.root(), &ns_id, &node).is_ok(),
            _ => false,
        };
        // A node that proved it knows the library's commits is worth syncing
        // with at once (a reader keeping it, a device just recovered).
        if noted && let Some(node) = who {
            for name in store.ns_names().unwrap_or_default() {
                if store.ns_info(&name).ok().flatten().is_some_and(|(creator, _)| vork_core::channel::ns_id(&creator) == ns_id) {
                    let _ = store.add_ns_peers(&name, &[node]);
                }
            }
        }
        context.respond(vec![if noted { 0 } else { 1 }])
    }
}

/// The latest commit of every writer of library `ns_id` this node knows
/// (its own included), with their seeds.
fn ns_commits(store: &SlabStore, ns_id: &NsId) -> Vec<(Cid, vork_core::chunk::Seed)> {
    let mut out: Vec<(Cid, vork_core::chunk::Seed)> = store
        .own_channels()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            let key = match store.member_channel(&c.name).ok().flatten() {
                Some(id) => ChannelKey::member(c.signing_seed, c.read_key, id),
                None => ChannelKey::from_secrets(c.signing_seed, c.read_key),
            };
            key.ns_id() == *ns_id
        })
        .filter_map(|c| c.last)
        .collect();
    out.extend(store.writer_heads(ns_id).unwrap_or_default().into_iter().map(|h| h.commit));
    out
}

/// How long a reader stays listed without saying again that it keeps the
/// library (readers say so daily).
const READER_TTL_MS: u64 = 30 * 24 * 3600 * 1000;

/// The last time another node answered a sync of each library (`ns ms` lines).
fn load_seen(file: &std::path::Path) -> HashMap<String, u64> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.rsplit_once(' ').and_then(|(ns, ms)| Some((ns.to_string(), ms.parse().ok()?))))
        .collect()
}

/// Notes that another node holding `ns` answered just now (shown with the library).
fn saw_ns(d: &Daemon, ns: &str) {
    let mut seen = d.ns_seen.lock().unwrap();
    let now = now_ms();
    // Written at most once a minute per library: syncs come often.
    if seen.insert(ns.to_string(), now).is_some_and(|was| now - was < 60_000) {
        return;
    }
    let text: String = seen.iter().map(|(n, ms)| format!("{n} {ms}\n")).collect();
    let _ = std::fs::write(d.store.root().join("seen"), text);
}

fn readers_file(root: &std::path::Path, ns_id: &NsId) -> PathBuf {
    root.join("readers").join(hex(ns_id))
}

/// Notes reader node `node` of library `ns_id` (`<store>/readers/<ns_id>`:
/// `node ms` lines).
fn note_reader(root: &std::path::Path, ns_id: &NsId, node: &[u8; 16]) -> std::io::Result<()> {
    let mut readers = noted_readers(root, ns_id);
    readers.insert(hex(node), now_ms());
    let path = readers_file(root, ns_id);
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, readers.iter().map(|(n, t)| format!("{n} {t}\n")).collect::<String>())
}

/// The readers noted for `ns_id` that said so within [`READER_TTL_MS`].
fn noted_readers(root: &std::path::Path, ns_id: &NsId) -> std::collections::BTreeMap<String, u64> {
    let now = now_ms();
    std::fs::read_to_string(readers_file(root, ns_id))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (n, t) = l.split_once(' ')?;
            let t: u64 = t.trim().parse().ok()?;
            (parse_destination(n).is_some() && now.saturating_sub(t) < READER_TTL_MS).then(|| (n.to_string(), t))
        })
        .collect()
}

struct Get;
impl RequestEndpoint<Arc<Shared>> for Get {
    const ENDPOINT_ID: &'static str = GET_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    /// Anonymous requesters prove, per item, that they know the chunk's seed;
    /// published chunks need no proof. Anything else gets the same answer as
    /// "don't have" (holder privacy, ADR-0010). Fetched/cached chunks are never
    /// in the serving index, so they're never served.
    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let nonce = context.respond_token().link_id.as_bytes().to_vec();
        match vork_storage_net::serve::answer_get(&StoreHoldings(&context.state.store), &nonce, context.data) {
            Ok(answer) => context.respond(answer),
            Err(_) => Err(Decline::Ignore),
        }
    }
}

/// The store as the transport-free serving side sees it (vork_storage_net::serve).
struct StoreHoldings<'a>(&'a SlabStore);

impl vork_storage_net::serve::Holdings for StoreHoldings<'_> {
    fn serving_info(&self, cids: &[Cid]) -> Vec<(Option<ChunkToken>, bool)> {
        self.0.serving_info(cids).unwrap_or_else(|_| vec![(None, false); cids.len()])
    }

    fn served_by_prefix(&self, prefix: &[u8; vork_storage_net::protocol::HAVE_PREFIX]) -> Option<(Cid, Option<ChunkToken>, bool)> {
        self.0.served_by_prefix(prefix).ok().flatten()
    }

    fn present(&self, cid: &Cid) -> bool {
        // A copy found damaged isn't held: an owner pushes it again.
        self.0.tier(cid).ok().flatten().is_some() && !self.0.is_damaged(cid)
    }

    fn chunk(&self, cid: &Cid) -> Option<Vec<u8>> {
        self.0.fetch(cid).ok().flatten()
    }
}

/// `/vork/have`: which of these CID prefixes do you serve under this token?
/// Same rules as `get`: proof of possession, or published; cache is invisible.
struct Have;
impl RequestEndpoint<Arc<Shared>> for Have {
    const ENDPOINT_ID: &'static str = HAVE_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let nonce = context.respond_token().link_id.as_bytes().to_vec();
        match vork_storage_net::serve::answer_have(&StoreHoldings(&context.state.store), &nonce, context.data) {
            Ok(answer) => context.respond(answer),
            Err(_) => Err(Decline::Ignore),
        }
    }
}

#[cfg(test)]
mod serving_tests {
    use super::*;
    use vork_storage_net::protocol::{decode_bitmap, decode_response, encode_have, encode_request, HAVE_PREFIX};
    use vork_storage_net::serve::{answer_get, answer_have};

    /// A chunk whose stored copy is damaged is answered as not held: `get`
    /// never sends the bad bytes, and once a read has found it, `have` says
    /// it isn't here (an owner then pushes it again).
    #[test]
    fn a_damaged_chunk_is_served_as_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = SlabStore::open(dir.path()).unwrap();
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 7 + 3) as u8).collect();
        let s = vork_core::seal(&ConvergenceSecret::public(), &data).unwrap();
        store.insert(&s.cid, &s.ciphertext, vork_store::tier::PINNED).unwrap();
        store.publish(&[s.cid]).unwrap();
        let holdings = StoreHoldings(&store);
        let nonce = b"link".to_vec();
        let prefix: [u8; HAVE_PREFIX] = s.cid.as_bytes()[..HAVE_PREFIX].try_into().unwrap();
        let have = || decode_bitmap(&answer_have(&holdings, &nonce, &encode_have(&[(prefix, [0; 16])])).unwrap(), 1).unwrap()[0];
        let get = || decode_response(&answer_get(&holdings, &nonce, &encode_request(&[(s.cid, [0; 16])])).unwrap(), 1).unwrap().remove(0);
        assert!(have());
        assert_eq!(get(), Some(s.ciphertext.clone()));

        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new().read(true).write(true).open(dir.path().join("slabs/c4k/seg-000000")).unwrap();
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(100)).unwrap();
            f.read_exact(&mut b).unwrap();
            f.seek(SeekFrom::Start(100)).unwrap();
            f.write_all(&[b[0] ^ 1]).unwrap();
        }
        assert_eq!(get(), None, "the damaged bytes are never sent");
        assert!(!have(), "found damaged: not held");

        // Good bytes (pushed again, or fetched) replace it: served again.
        store.insert(&s.cid, &s.ciphertext, vork_store::tier::SERVING).unwrap();
        assert!(have());
        assert_eq!(get(), Some(s.ciphertext));
    }
}

/// `/vork/lease`: offers of leases (keep these chunks for me) and renewals.
/// The offer itself is anonymous; what limits it is the hold limit (ADR-0011).
struct LeaseEndpoint;
impl RequestEndpoint<Arc<Shared>> for LeaseEndpoint {
    const ENDPOINT_ID: &'static str = LEASE_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let s = context.state.clone();
        let renew = |r: &Renewal| match s.store.held_lease(&r.id) {
            Ok(Some(h)) if s.shed(&r.id, &h) => LeaseStatus::NoRoom,
            Ok(Some(_)) if s.store.renew_lease(r).unwrap_or(false) => LeaseStatus::Accepted,
            Ok(Some(_)) => LeaseStatus::Invalid,
            _ => LeaseStatus::Unknown,
        };
        let status = match decode_lease_request(context.data) {
            Ok(LeaseRequest::RenewMany(rs)) => return context.respond(rs.iter().map(|r| renew(r).byte()).collect::<Vec<u8>>()),
            Err(_) => LeaseStatus::Invalid,
            Ok(LeaseRequest::Offer { lease, .. }) if lease.expires <= now_s() => LeaseStatus::Invalid,
            // Proof of work against junk leases (ADR-0014), checked before anything is stored.
            Ok(LeaseRequest::Offer { lease, stamp, .. })
                if s.stamp_cost > 0
                    && !stamp.is_some_and(|st| stamp::valid(&stamp::workblock(&stamp::lease_material(&lease)), &st, s.stamp_cost)) =>
            {
                LeaseStatus::StampRequired(s.stamp_cost)
            }
            Ok(LeaseRequest::Offer { lease, sources, .. }) => match s.store.accept_lease(&lease, &sources, s.hold_limit()) {
                Ok(Accept::Accepted) => {
                    println!("lease {}: keeping {} chunk(s) for someone until {}", hex(&lease.id), lease.entries.len(), lease.expires);
                    s.pull_wake.notify_one();
                    LeaseStatus::Accepted
                }
                Ok(Accept::NoRoom) => LeaseStatus::NoRoom,
                Ok(Accept::Conflict) | Err(_) => LeaseStatus::Invalid,
            },
            Ok(LeaseRequest::Renew(r)) => renew(&r),
        };
        context.respond(encode_lease_status(status))
    }
}

/// `/vork/receipt`: per lease asked about (up to 64 at once), a signed
/// receipt once every chunk is held, else progress.
struct ReceiptEndpoint;
impl RequestEndpoint<Arc<Shared>> for ReceiptEndpoint {
    const ENDPOINT_ID: &'static str = RECEIPT_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let Ok(ids) = decode_receipt_request(context.data) else {
            return Err(Decline::Ignore);
        };
        let s = context.state.clone();
        let replies: Vec<ReceiptReply> = ids
            .iter()
            .map(|id| match s.store.held_lease(id) {
                Ok(Some(h)) if h.held == h.lease.entries.len() => ReceiptReply::Receipt(Receipt::sign(&s.identity, &h.lease, h.expires)),
                Ok(Some(h)) => ReceiptReply::Progress { held: h.held as u16, total: h.lease.entries.len() as u16 },
                _ => ReceiptReply::Unknown,
            })
            .collect();
        context.respond(encode_receipt_replies(&replies))
    }
}

/// `/vork/prove`: storage proofs for chunks of a held lease (fresh nonce each time).
struct ProveEndpoint;
impl RequestEndpoint<Arc<Shared>> for ProveEndpoint {
    const ENDPOINT_ID: &'static str = PROVE_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let Ok((id, nonce, indices)) = decode_prove(context.data) else {
            return Err(Decline::Ignore);
        };
        let store = &context.state.store;
        let answers: Vec<_> = indices
            .iter()
            .map(|&i| store.lease_chunk(&id, i as usize).ok().flatten().map(|ct| lease::prove(&nonce, &ct)))
            .collect();
        context.respond(encode_prove_reply(&answers))
    }
}

/// `/vork/put`: chunks pushed by whoever holds a lease here (ADR-0014). Only
/// chunks that lease lists are stored; the pusher stays anonymous.
struct PutEndpoint;
impl RequestEndpoint<Arc<Shared>> for PutEndpoint {
    const ENDPOINT_ID: &'static str = PUT_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let Ok((id, chunks)) = decode_put(context.data) else {
            return Err(Decline::Ignore);
        };
        let store = &context.state.store;
        // A refused chunk says why, once each (an owner pushes it again every round).
        static SAID: Mutex<std::collections::BTreeSet<Cid>> = Mutex::new(std::collections::BTreeSet::new());
        // All of the push at once: one transaction (a chunk at a time was the
        // receiver's bottleneck).
        let items: Vec<(Cid, Vec<u8>)> = chunks.into_iter().map(|ct| (Cid::of(&ct), ct)).collect();
        let stored = match store.lease_put(&id, &items) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("put: {} chunk(s) for lease {} not stored: {e}", items.len(), hex(&id));
                vec![false; items.len()]
            }
        };
        for ((cid, ct), ok) in items.iter().zip(&stored) {
            if !ok && SAID.lock().unwrap().insert(*cid) {
                eprintln!("put: chunk {cid} ({} bytes) refused: lease {} doesn't list it", ct.len(), hex(&id));
            }
        }
        context.respond(encode_bitmap(&stored))
    }
}

/// `/vork/head`: the latest head this node knows for a library (its own
/// channels and those it follows), or nothing. Heads are signed and say only
/// which commit is latest; the commit's seed is encrypted to readers (ADR-0015).
struct HeadEndpoint;
impl RequestEndpoint<Arc<Shared>> for HeadEndpoint {
    const ENDPOINT_ID: &'static str = HEAD_ENDPOINT;
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(mut context: RequestContext<'_, Arc<Shared>>, _node: &impl NodeApi) -> Result<(), Decline> {
        let store = &context.state.store;
        let head = match context.data.len() {
            16 => store.head_for(context.data.try_into().unwrap()).ok().flatten().unwrap_or_default(),
            // ns_id ‖ writer: one writer's head of a multi-writer library (ADR-0017).
            48 => writer_head_bytes(store, context.data[..16].try_into().unwrap(), context.data[16..].try_into().unwrap()),
            // ns_id ‖ writer ‖ key id: that writer's latest head under a given read key,
            // so members can cross a key rotation.
            64 => store
                .key_head(
                    context.data[..16].try_into().unwrap(),
                    context.data[16..48].try_into().unwrap(),
                    context.data[48..].try_into().unwrap(),
                )
                .ok()
                .flatten()
                .unwrap_or_default(),
            _ => return Err(Decline::Ignore),
        };
        context.respond(head)
    }
}

/// The latest head of `writer` in library `ns`: our own (as creator or
/// member), or one we hold for another writer.
fn writer_head_bytes(store: &SlabStore, ns: &[u8; 16], writer: &[u8; 32]) -> Vec<u8> {
    for c in store.own_channels().unwrap_or_default() {
        if c.head.is_empty() {
            continue;
        }
        let key = match store.member_channel(&c.name).ok().flatten() {
            Some(id) => ChannelKey::member(c.signing_seed, c.read_key, id),
            None => ChannelKey::from_secrets(c.signing_seed, c.read_key),
        };
        if key.ns_id() == *ns && key.writer() == *writer {
            return c.head;
        }
    }
    store.writer_head(ns, writer).ok().flatten().map(|h| h.head).unwrap_or_default()
}

impl Shared {
    /// What's already held for others plus what still fits (within the store
    /// limit and above the free-space reserve), capped by `--hold-for-others`:
    /// a lease the disk can't take is never accepted.
    fn hold_limit(&self) -> u64 {
        let (Ok(u), Ok(l)) = (self.store.usage(), self.store.limits()) else { return 0 };
        let fits = u.leased + l.room().min(l.hard_max.saturating_sub(u.hard()));
        self.hold_limit.map_or(fits, |cap| cap.min(fits))
    }

    /// Whether to refuse renewing held lease `id` for want of room: this
    /// node holds more than its limit (a lowered `max_store` or hold limit,
    /// or its own data grew), even counting the leases already refused as
    /// gone. Those run out, and their owners place the copies elsewhere.
    fn shed(&self, id: &LeaseId, held: &vork_store::HeldLease) -> bool {
        let mut shedding = self.shedding.lock().unwrap();
        let now = now_s();
        shedding.retain(|_, (_, expires)| *expires > now);
        if shedding.contains_key(id) {
            return true;
        }
        let (Ok(u), Ok(l)) = (self.store.usage(), self.store.limits()) else { return false };
        let leaving: u64 = shedding.values().map(|(b, _)| b).sum();
        let leased = u.leased.saturating_sub(leaving);
        // Or short of disk: what's left of the volume is for its own data.
        let short = l.disk_available.saturating_add(leaving) < l.reserve;
        let over = u.pinned + leased > l.hard_max || self.hold_limit.is_some_and(|cap| leased > cap) || short;
        if over {
            let bytes = held.lease.entries.iter().filter_map(|(c, _)| self.store.chunk_bytes(c).ok().flatten()).sum();
            shedding.insert(*id, (bytes, held.expires));
            println!("lease {}: renewal refused, {} ({} chunk(s) left to run out)", hex(id), if short { "short of disk" } else { "over the store limit" }, held.lease.entries.len());
        }
        over
    }

    /// How many more bytes of others' copies this node can take now: what
    /// its announces offer.
    fn room_for_others(&self) -> u64 {
        let leased = self.store.usage().map(|u| u.leased).unwrap_or(0);
        self.hold_limit().saturating_sub(leased)
    }
}

struct Args {
    store: PathBuf,
    /// The store index's page cache in RAM (`--db-cache`, default 64 MiB).
    db_cache: usize,
    public: bool,
    put: Vec<PathBuf>,
    budget: vork_store::Budget,
    private_requests: bool,
    /// Fill free disk with spare copies (`--spare`, ADR-0012).
    spare: bool,
    hold_limit: Option<u64>,
    /// How often to announce `vork.node` (seconds; the announces say so).
    announce_s: u32,
    lease_term: u64,
    loss_target: f64,
    min_copies: usize,
    /// No data of its own kept on the device (ADR-0031).
    no_storage: bool,
    /// Libraries joined here keep all their content (`--keep-joined all`), not
    /// only what's read and tagged (the default since 0.5.0).
    keep_joined_all: bool,
    /// Compact the index file before starting (gives freed space back).
    compact: bool,
    site: Option<String>,
    slow_budget: u64,
    treat_as_slow: Vec<PeerId>,
    stamp_cost: u8,
    max_stamp_cost: u8,
    /// This device's name for keep tags and rules (ADR-0005).
    device: String,
    /// The libraries a new install joins (`--default-libraries`, else the
    /// package's `default-libraries` file; see [`join_defaults`]).
    default_libraries: Option<PathBuf>,
    /// The store was given (`--store`): not the user's own, so its
    /// libraries aren't mounted as folders (Linux).
    store_given: bool,
    /// `--no-mounts`: no library as a folder in ~/vork (Linux).
    no_mounts: bool,
    /// `--mounts DIR`: every library as a folder in DIR, also with
    /// `--store`, open to other users (other containers) and shown as
    /// DIR's owner's (Linux).
    mounts: Option<PathBuf>,
    /// `--app-socket PATH`: another app socket, besides the store's (Unix):
    /// e.g. in a folder shared with an app's container, which then sees
    /// nothing of the store.
    app_socket: Option<PathBuf>,
    /// The library this node's crash and trouble reports go to, once it has
    /// joined it (ADR-0036); empty: kept here only.
    crash_library: String,
}

/// The machine's name, lower case: the default device name for keep tags.
fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        // Haiku has neither: its `hostname` says (by its full path: vorkd
        // runs as a launch_daemon job, without a PATH).
        .or_else(|| {
            let cmd = ["/boot/system/bin/hostname", "hostname"].into_iter().find(|c| !c.starts_with('/') || std::path::Path::new(c).exists())?;
            std::process::Command::new(cmd).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        })
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this-device".into())
}

fn duration_secs(s: &str) -> u64 {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('d') => (&s[..s.len() - 1], 86_400),
        _ => (s, 1),
    };
    num.parse::<u64>().unwrap_or_else(|_| panic!("bad duration {s}")) * mult
}

fn size(s: &str) -> u64 {
    let s = s.trim();
    let (num, mult) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    let n: f64 = num.parse().unwrap_or_else(|_| panic!("bad size {s}"));
    (n * mult as f64) as u64
}

#[path = "vorkd/settings.rs"]
mod settings;
#[path = "vorkd/views.rs"]
mod views;
#[path = "vorkd/startup.rs"]
mod startup;
#[path = "vorkd/quiet.rs"]
mod quiet;
#[path = "vorkd/crashlog.rs"]
mod crashlog;

/// Where crash and trouble reports go by default (ADR-0036): used once this
/// node has joined a library of this name.
const CRASH_LIBRARY: &str = "vork-crashlogs";
#[cfg(target_os = "haiku")]
#[path = "vorkd/haiku_mounts.rs"]
mod haiku_mounts;
#[cfg(target_os = "linux")]
#[path = "vorkd/linux_mounts.rs"]
mod linux_mounts;

/// The settings when none are given.
fn default_args() -> Args {
    Args {
        store: libvork::default_store_dir(),
        public: false,
        put: Vec::new(),
        budget: Default::default(),
        private_requests: false,
        spare: false,
        hold_limit: None,
        announce_s: vork_core::announce::DEFAULT_ANNOUNCE_S,
        db_cache: vork_store::DEFAULT_DB_CACHE,
        lease_term: 30 * 86_400,
        loss_target: 1e-3,
        min_copies: 3,
        no_storage: false,
        keep_joined_all: false,
        compact: false,
        site: None,
        slow_budget: 600,
        treat_as_slow: Vec::new(),
        stamp_cost: 20,
        max_stamp_cost: 24,
        device: hostname(),
        default_libraries: None,
        store_given: false,
        no_mounts: false,
        mounts: None,
        app_socket: None,
        crash_library: CRASH_LIBRARY.into(),
    }
}

fn args() -> Args {
    let mut a = default_args();
    // The store's settings file first, then the command line: a flag given
    // there overrides the file (the last value of a flag counts).
    let cli: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = cli.iter().position(|a| a == "--store") {
        a.store = cli.get(i + 1).expect("--store DIR").into();
    }
    let (settings_path, from_file) = settings::flags(&a.store).unwrap_or_else(|e| {
        eprintln!("vorkd: settings: {e}");
        std::process::exit(2);
    });
    if !cli.iter().any(|a| a == "-h" || a == "--help") {
        println!("settings: {} ({})", settings_path.display(), if from_file.is_empty() { "all defaults".to_string() } else { format!("{} set", from_file.join(" ")) });
    }
    let mut it = from_file.into_iter().chain(cli);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--store" => {
                a.store = it.next().expect("--store DIR").into();
                a.store_given = true;
            }
            "--no-mounts" => a.no_mounts = true,
            "--mounts" => a.mounts = Some(it.next().expect("--mounts DIR").into()),
            "--app-socket" => a.app_socket = Some(it.next().expect("--app-socket PATH").into()),
            "--put" => a.put.push(it.next().expect("--put FILE").into()),
            "--public" => a.public = true,
            "--max-store" => a.budget.max_store = Some(size(&it.next().expect("--max-store SIZE"))),
            "--min-free" => a.budget.min_free = Some(size(&it.next().expect("--min-free SIZE"))),
            "--cache-max" => a.budget.cache_max = Some(size(&it.next().expect("--cache-max SIZE"))),
            "--private-requests" => a.private_requests = true,
            "--spare" => a.spare = true,
            "--hold-for-others" => a.hold_limit = Some(size(&it.next().expect("--hold-for-others SIZE"))),
            "--db-cache" => a.db_cache = size(&it.next().expect("--db-cache SIZE")) as usize,
            "--slow-link-budget" => a.slow_budget = duration_secs(&it.next().expect("--slow-link-budget DURATION")),
            "--treat-as-slow" => a.treat_as_slow.push(*parse_destination(&it.next().expect("--treat-as-slow NODE")).expect("node hash").as_bytes()),
            "--stamp-cost" => a.stamp_cost = it.next().and_then(|v| v.parse().ok()).expect("--stamp-cost BITS"),
            "--max-stamp-cost" => a.max_stamp_cost = it.next().and_then(|v| v.parse().ok()).expect("--max-stamp-cost BITS"),
            // NomadNet left with Reticulum (ADR-0022); old settings files still name it.
            "--nomadnet" | "--nomadnet-name" => {
                it.next();
                eprintln!("vorkd: {arg} ignored: NomadNet went with Reticulum");
            }
            "--loss-target" => a.loss_target = it.next().and_then(|v| v.parse().ok()).expect("--loss-target P (e.g. 0.001)"),
            "--site" => a.site = Some(it.next().filter(|s| !s.trim().is_empty()).expect("--site NAME")),
            "--compact" => a.compact = true,
            "--no-storage" => a.no_storage = true,
            "--keep-joined" => {
                a.keep_joined_all = match it.next().as_deref() {
                    Some("all") => true,
                    Some("rules") => false,
                    _ => panic!("--keep-joined all|rules"),
                }
            }
            "--min-copies" => a.min_copies = it.next().and_then(|v| v.parse().ok()).filter(|n| *n >= 1).expect("--min-copies N (1 or more)"),
            "--lease-term" => a.lease_term = duration_secs(&it.next().expect("--lease-term DURATION")).max(60),
            "--device" => a.device = it.next().expect("--device NAME").to_lowercase(),
            "--crash-library" => a.crash_library = it.next().expect("--crash-library LIBRARY (\"\": none)").trim().to_string(),
            "--default-libraries" => a.default_libraries = Some(it.next().expect("--default-libraries FILE").into()),
            // Never faster than Reticulum lets a destination announce (DEFAULT_ANNOUNCE_S).
            "--announce-every" => a.announce_s = (duration_secs(&it.next().expect("--announce-every DURATION")) as u32).max(vork_core::announce::DEFAULT_ANNOUNCE_S),
            "-h" | "--help" => {
                println!(
                    "vorkd [--store DIR] [--max-store SIZE] [--min-free SIZE] [--cache-max SIZE] [--private-requests] [--spare]
                             [--hold-for-others SIZE] [--db-cache SIZE] [--lease-term DURATION] [--loss-target P] [--min-copies N] [--compact] [--no-storage] [--keep-joined all|rules] [--site NAME] [--slow-link-budget DURATION]\n        \
                     [--stamp-cost BITS] [--max-stamp-cost BITS] [--announce-every DURATION]\n        \
                     [--device NAME] [--crash-library LIBRARY] [--default-libraries FILE] [--no-mounts] [--mounts DIR] [--app-socket PATH] [--public] [--put FILE]..."
                );
                std::process::exit(0);
            }
            other => panic!("unknown argument {other}"),
        }
    }
    a
}

/// Public: convergent. With a record: one secret per record from the store's
/// library key (versions dedup, records don't share CIDs). Otherwise a fresh
/// random secret (a one-off file).
fn secret(store: &SlabStore, public: bool, record: Option<&str>) -> ConvergenceSecret {
    if public {
        return ConvergenceSecret::public();
    }
    match record {
        Some(r) => ConvergenceSecret::for_record(&namespace_key(store), r.as_bytes()),
        None => {
            let mut random = [0u8; 32];
            getrandom::fill(&mut random).expect("OS entropy");
            ConvergenceSecret::personal(random)
        }
    }
}

/// The store's library key (created on first use). Prototype stand-in for
/// real libraries (phase 2): one personal library per store.
fn namespace_key(store: &SlabStore) -> [u8; 32] {
    let path = store.root().join("namespace_key");
    if let Some(k) = std::fs::read(&path).ok().and_then(|b| b.try_into().ok()) {
        return k;
    }
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).expect("OS entropy");
    std::fs::write(&path, k).expect("write library key");
    k
}

/// Raises the soft limit on open descriptors toward the hard one (Unix): a
/// store, its index, Reticulum and the local API share them, and some systems
/// start low (Haiku: 256).
#[cfg(unix)]
fn raise_descriptor_limit() {
    // SAFETY: getrlimit/setrlimit on a local struct.
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < l.rlim_max {
            l.rlim_cur = l.rlim_max.min(8192);
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

fn main() {
    #[cfg(unix)]
    raise_descriptor_limit();
    let mut args = args();
    if args.no_storage {
        // Holds nothing for others, and only a cache of what it reads.
        args.hold_limit = Some(0);
        args.budget.cache_max.get_or_insert(128 << 20);
        println!("no storage: nothing of its own kept here beyond a cache of {} MB (ADR-0031)", args.budget.cache_max.unwrap_or(0) >> 20);
    }
    std::fs::create_dir_all(&args.store).expect("create store dir");
    // The apps show what starting is at (libvork::starting) until the local API answers.
    libvork::set_starting(&args.store, "opening the store", None, now_ms());
    // A storage-less node (ADR-0031): its index and slabs in memory (a RAM
    // folder for the slabs), only the keyring and settings on disk.
    let ram = args.no_storage.then(|| ram_dir(&args.store));
    // Turned storage-less with a store on disk: its keyring first, then the
    // data goes (only the keyring and settings stay on disk).
    if ram.is_some() && !args.store.join("keyring").exists() && args.store.join("index.redb").exists() {
        match SlabStore::open_with_cache(&args.store, args.db_cache) {
            Ok(old) => {
                let leaving: std::collections::BTreeSet<String> = std::fs::read_to_string(args.store.join("leaving")).unwrap_or_default().lines().map(String::from).collect();
                write_keyring(&old, &leaving, &args.store.join("keyring"));
                drop(old);
                let _ = std::fs::remove_file(args.store.join("index.redb"));
                let _ = std::fs::remove_dir_all(args.store.join("slabs"));
                let _ = std::fs::remove_file(args.store.join("leaving"));
                println!("storage-less now: the keyring kept, the data on disk removed");
            }
            Err(e) => eprintln!("the store on disk can't be read for a keyring: {e}"),
        }
    }
    let opened = match &ram {
        Some(dir) => {
            let _ = std::fs::remove_dir_all(dir);
            std::fs::create_dir_all(dir).expect("RAM folder");
            // The key leases are signed with must outlive a restart.
            let _ = std::fs::copy(args.store.join("namespace_key"), dir.join("namespace_key"));
            SlabStore::open_in_memory(dir, args.db_cache)
        }
        None => {
            // After an unclean stop the index is checked first: minutes on a large store.
            let (at, since, said) = (args.store.clone(), now_ms(), std::cell::Cell::new(false));
            SlabStore::open_reporting(&args.store, args.db_cache, move |p| {
                if !said.replace(true) {
                    println!("the store wasn't closed cleanly last time: checking its index");
                }
                libvork::set_starting(&at, "checking the store after an unclean stop", Some(p), since)
            })
        }
    };
    let store = match opened {
        Ok(mut s) => {
            // Not closed by a vorkd that keeps change logs (an older one ran,
            // or a crash): records may have changed without them, so every
            // library's log starts afresh and apps read it whole once (ADR-0040).
            if !s.take_logged_close().unwrap_or(false) {
                for ns in s.ns_names().unwrap_or_default() {
                    let _ = s.log_afresh(&ns);
                }
            }
            s.set_budget(args.budget.clone());
            if args.compact {
                libvork::set_starting(&args.store, "compacting the index", None, now_ms());
                let before = std::fs::metadata(args.store.join("index.redb")).map(|m| m.len()).unwrap_or(0);
                match s.compact() {
                    Ok(_) => println!("index compacted: {} MB to {} MB", before >> 20, std::fs::metadata(args.store.join("index.redb")).map(|m| m.len()).unwrap_or(0) >> 20),
                    Err(e) => eprintln!("compacting the index: {e}"),
                }
            }
            s
        }
        Err(vork_store::StoreError::Db(e)) if matches!(*e, redb::Error::DatabaseAlreadyOpen) => {
            eprintln!("vorkd: another vorkd is already using {}", args.store.display());
            std::process::exit(1);
        }
        Err(e) => panic!("open slab store {}: {e}", args.store.display()),
    };
    // Only once the store is this daemon's (not another vorkd's still
    // running): the output kept, panics reported, an unclean last run too.
    crashlog::install(&args.store, &args.device);
    for path in &args.put {
        let data = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let record = std::path::absolute(path).unwrap_or_else(|_| path.clone()).to_string_lossy().into_owned();
        let file = store_file(&store, &data, args.public, false, Some(&record), manifest::WriteOpts::default()).expect("store file");
        store.need_file(&file).expect("record need");
        println!("put {}  {}", path.display(), file);
    }
    if ram.is_some() {
        let restored = restore_keyring(&store, &args.store.join("keyring"));
        println!("in memory: the index and data; {restored} librar(ies) restored from the keyring");
        let _ = namespace_key(&store);
        let _ = std::fs::copy(store.root().join("namespace_key"), args.store.join("namespace_key"));
    }
    let identity = load_or_create_identity(&args.store.join("node_identity")).expect("node identity");
    let endpoint = libvork::endpoint(&args.store);
    let store = Arc::new(store);
    let kept = store.clone();
    // Stopping: the store refuses new writes, so work still running ends at
    // its next one (a library's catch-up, the lease puller) and lets go of it.
    let closing = Arc::downgrade(&store);
    run_until_stopped(move || serve(store, identity, endpoint, args), move || {
        if let Some(s) = closing.upgrade() {
            s.set_closing(true);
        }
    });
    close_store(kept);
}

/// What's running, by name (a marker each piece of work holds while it
/// runs): a stopping daemon closes its store only once every marker is
/// down, and says which work it's still waiting for.
static BUSY: Mutex<std::collections::BTreeMap<u64, &'static str>> = Mutex::new(std::collections::BTreeMap::new());

/// A piece of work's marker: down when it's dropped (the work ended or was cancelled).
struct Busy(u64);

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.lock().unwrap().remove(&self.0);
    }
}

fn busy(what: &'static str) -> Busy {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    BUSY.lock().unwrap().insert(id, what);
    Busy(id)
}

/// Says when a step of background work held its thread long (a step that
/// doesn't wait holds a runtime thread, and a stop waits for it).
fn took(what: &str, since: Instant) {
    let t = since.elapsed();
    if t >= Duration::from_secs(2) {
        println!("slow step: {what} took {:.1} s", t.as_secs_f64());
    }
}

/// The work still running, named, for the log ("library sync ×2, seeker").
fn still_busy() -> String {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for what in BUSY.lock().unwrap().values() {
        *counts.entry(what).or_default() += 1;
    }
    counts.into_iter().map(|(w, n)| if n > 1 { format!("{w} ×{n}") } else { w.to_string() }).collect::<Vec<_>>().join(", ")
}

/// Spawns `work` with its marker up while it runs.
fn worker<F: std::future::Future + Send + 'static>(what: &'static str, work: F) -> tokio::task::JoinHandle<F::Output>
where
    F::Output: Send + 'static,
{
    tokio::spawn(async move {
        let _marker = busy(what);
        work.await
    })
}

/// A local client that went away before its answer (an app waiting on
/// several libraries drops the other waits once one answers): normal, not
/// worth a log line.
fn client_left(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(e.kind(), BrokenPipe | ConnectionReset | ConnectionAborted | UnexpectedEof)
}

/// Asked to stop by the owner (the local API's Stop: Windows has no signal
/// another program can send a console-less process).
static STOP: Notify = Notify::const_new();
/// Stopping: no new links are made (work waiting on the network ends sooner).
static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the daemon is stopping: long loops end early.
fn stopping() -> bool {
    #[cfg(test)]
    if STOP_HERE.with(|s| s.get()) {
        return true;
    }
    STOPPING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Why long store work ended early: the daemon is stopping.
const STOPPED: &str = "the daemon is stopping";

/// Between batches of a library's store work: an own write goes first
/// (ADR-0042 §14), and a stopping daemon ends the work here, where the
/// store is in step (each batch one transaction): its store then closes
/// cleanly instead of waiting out minutes of a big library's merge. What's
/// left is done after the next start.
fn between_batches(turn: &mut startup::Turn<'_>) -> Result<(), String> {
    turn.yield_to_waiters();
    if stopping() {
        return Err(STOPPED.into());
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Tests: this thread's work sees the daemon stopping (others run on).
    static STOP_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs the daemon until it's asked to stop (SIGTERM or SIGINT; Ctrl+C, a
/// closed console or a shutdown on Windows; the owner's Stop), then stops
/// its work, waiting up to 10 s for what's still running, so that the store
/// can be closed cleanly. Killed instead, its index is checked at the next
/// start: minutes on a large store.
fn run_until_stopped<F: std::future::Future<Output = ()>>(make: impl FnOnce() -> F + Send + 'static, on_stop: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().expect("tokio runtime");
            rt.block_on(async {
                tokio::select! {
                    _ = make() => {}
                    why = stop_asked() => {
                        STOPPING.store(true, std::sync::atomic::Ordering::Relaxed);
                        on_stop();
                        println!("stopping ({why}): finishing what's running, then closing the store")
                    }
                }
            });
            rt.shutdown_timeout(Duration::from_secs(10));
        })
        .expect("spawn runtime thread")
        .join()
        .expect("runtime thread panicked");
}

/// Waits for a reason to stop, and names it.
async fn stop_asked() -> &'static str {
    let asked = async {
        STOP.notified().await;
        "asked to"
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
            return asked.await;
        };
        tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
            why = asked => why,
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_c, ctrl_close, ctrl_shutdown};
        let (Ok(mut c), Ok(mut close), Ok(mut down)) = (ctrl_c(), ctrl_close(), ctrl_shutdown()) else {
            return asked.await;
        };
        tokio::select! {
            _ = c.recv() => "Ctrl+C",
            _ = close.recv() => "console closed",
            _ = down.recv() => "system shutting down",
            why = asked => why,
        }
    }
}

/// Closes the store once nothing else holds it (the work stopped): its index
/// written as closed, so the next start needn't check it.
fn close_store(mut store: Arc<SlabStore>) {
    // Work still finishing (a blocking task) holds it a while longer: every
    // 5 s, what it's still waiting for.
    for i in 0..200 {
        if i % 50 == 49 {
            println!("stopping: still waiting for {}", still_busy());
        }
        match Arc::try_unwrap(store) {
            Ok(s) => {
                s.set_closing(false); // the close's own last write
                // Its change logs were kept to the end (ADR-0040).
                if let Err(e) = s.mark_logged_close() {
                    eprintln!("stopping: the change logs' mark: {e}");
                }
                drop(s);
                println!("stopped: the store closed cleanly");
                crashlog::stopped_cleanly();
                return;
            }
            Err(still) => {
                store = still;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    eprintln!("stopped, but the store was still in use (by {}): its index is checked at the next start", still_busy());
}

struct Daemon {
    /// A library's merge, and its summary, made by one caller at a time:
    /// others wait and find it done (each copy held its own history).
    merging: startup::OneAtATime,
    summaries: startup::OneAtATime,
    /// The owner's devices' storage nodes (and other services), by the
    /// device's name: from the vØrk node, which the devices tell.
    own_devices: Mutex<HashMap<PeerId, String>>,
    store: Arc<SlabStore>,
    transport: VorkTransport,
    node_hex: String,
    /// Wakes the seeker (new want).
    wake: Arc<Notify>,
    /// Open links the seeker reuses, per peer, with the hops of the route
    /// each was made over.
    links: Mutex<HashMap<PeerId, (LinkId, Option<u8>)>>,
    /// Peers no link could be made to: since when (ms), the next try (ms)
    /// and the failures in a row. Until the next try, `link_to` fails at
    /// once (no 20 s wait per library, file and lease) with `DOWN`, which
    /// callers don't log; an announce of the peer clears it.
    down: Mutex<HashMap<PeerId, (u64, u64, u32)>>,
    /// Over a slow path, one seeker worker at a time per source (see `seek_file`).
    seek_turns: Mutex<HashMap<PeerId, Arc<tokio::sync::Mutex<()>>>>,
    /// Links of their own per peer for one kind of work (see `lane_link`):
    /// the link, when it was last taken, and a token its users hold.
    lanes: Mutex<HashMap<(PeerId, String), (LinkId, Instant, Arc<()>)>>,
    /// One item per `have`/`get` request when seeking: slower, but a peer
    /// can't group chunks by request (ADR-0010, request-pattern leaks).
    private_requests: bool,
    node_id: PeerId,
    /// This node's RNS identity hash: what it reveals on links to own nodes.
    identity_hash: [u8; 16],
    /// Serialises channel publishing (see `publish_channel`).
    publishing: tokio::sync::Mutex<()>,
    /// The checkpoint each library's published blind index describes.
    indexed: Mutex<HashMap<String, Cid>>,
    /// Peers' checkpoints that disagreed with this node's own, by library,
    /// peer and frontier (ADR-0042, "Repair").
    checkpoint_checks: Mutex<HashMap<PeerCheckKey, PeerCheck>>,
    /// Links this node has identified itself on.
    identified: Mutex<std::collections::HashSet<LinkId>>,
    /// Derives per-lease signing keys (prototype: one library per store).
    namespace_key: [u8; 32],
    lease_term: u64,
    /// Wakes lease upkeep (receipts, renewals, proofs, placement) after new leases or needs.
    upkeep_wake: Notify,
    loss_target: f64,
    /// Copies of each needed file, this node's own included, whatever the estimate.
    min_copies: usize,
    /// Keeps no data of its own (ADR-0031): its own copies don't count, and
    /// stay only as cache once enough copies are elsewhere.
    no_storage: bool,
    /// Joined libraries keep all their content (see `Args::keep_joined_all`).
    keep_joined_all: bool,
    /// A storage-less node's keyring on disk (its store is in memory): the
    /// libraries and their keys, written as they change.
    keyring: Option<std::path::PathBuf>,
    /// This node's site, if its owner named one: then one copy is kept elsewhere.
    site: Option<vork_core::announce::SiteTag>,
    slow_budget: u64,
    treat_as_slow: Vec<PeerId>,
    /// Files whose rest waits for a faster path, with the estimate over the slow link.
    deferred: Mutex<HashMap<Cid, u64>>,
    /// Stamp cost each holder asked for, so later offers carry a stamp at once.
    stamp_costs: Mutex<HashMap<PeerId, u8>>,
    max_stamp_cost: u8,
    /// Wakes the follower loop (a channel was followed).
    follow_wake: Notify,
    /// Wakes library sync (joined, granted).
    ns_wake: Notify,
    /// Per library, its merge state: each behind a lock of its own, so long
    /// work on one (walking 77,000 operations, writing 38,000 records) doesn't
    /// stop the others, nor every tokio worker waiting on one global lock.
    ns_cache: Mutex<HashMap<String, Arc<Mutex<NsCache>>>>,
    /// Each library's last view (NsInfo) and when it was made: answered
    /// from here while the library is busy (a sync merging it), so an app
    /// asking what's here isn't held up for seconds.
    ns_views: Mutex<HashMap<String, (NsView, std::time::Instant)>>,
    /// When another node holding each library last answered a sync (ms),
    /// kept in `<store>/seen` across restarts.
    ns_seen: Mutex<HashMap<String, u64>>,
    /// Joined libraries still looking for a checkpoint to start from.
    ns_seeking: Mutex<std::collections::HashSet<String>>,
    /// What a sync is fetching of each library's index now ([`NsView::index`]).
    ns_progress: Mutex<HashMap<String, libvork::IndexProgress>>,
    /// When a storage-less node last tried to fetch its own chain back, per
    /// library: tried again only after a while (an old chain whose commits
    /// were never placed can't come back).
    own_tried: Mutex<HashMap<String, Instant>>,
    /// Peers announced since the seeker last looked (a set: each at most once).
    announced: Mutex<std::collections::HashSet<PeerId>>,
    announced_wake: Notify,
    /// This device's name for keep tags and rules (ADR-0005).
    device: String,
    /// Per library, its change count as last written (for `watch`): a
    /// mirror of the store's lasting count (ADR-0040), which is read for a
    /// library not yet here.
    changes: Mutex<HashMap<String, u64>>,
    changed: Notify,
    /// Open live views and group views (ADR-0041).
    views: Arc<views::Views>,
    /// Open write sessions (the local API's WriteBegin … WriteCommit).
    sessions: Mutex<HashMap<u64, WriteSession>>,
    /// Commits of write sessions, by session, for an hour: a commit asked
    /// again (its answer timed out over a Link while a large file was being
    /// stored) gets the same result instead of "no such write session".
    commits: Mutex<HashMap<u64, PendingCommit>>,
    next_session: std::sync::atomic::AtomicU64,
    /// Public libraries heard announced (ADR-0029), by address (or, for an
    /// announce too new to read, by the announcing destination and version).
    heard_libs: Mutex<HashMap<Vec<u8>, HeardLib>>,
    /// Woken when the libraries this node announces change.
    lib_wake: Notify,
    /// Libraries being left (`leaving` in the store): hidden, their data
    /// removed in the background by `leaver`.
    leaving: Mutex<std::collections::BTreeSet<String>>,
    leave_wake: Notify,
    /// Libraries deleted by a member holding `grant` (`deleted` in the
    /// store): hidden, and left once their grace is over (ADR-0034).
    deleted: Mutex<std::collections::BTreeMap<String, u64>>,
    /// Who has been seen holding which file (ADR-0010): ranks sources.
    holder_map: Mutex<vork_store::HolderMap>,
    /// Announces with a 16-byte tag heard lately (by destination): perhaps
    /// nodes keeping someone's keyring, checked when recovering (ADR-0033).
    keyring_heard: Mutex<HashMap<PeerId, [u8; 16]>>,
    /// Each storage node's offer from its last announce: the bytes of
    /// others' copies it can still take (ADR-0014).
    offers: Mutex<HashMap<PeerId, u64>>,
}

/// A storage-less node's RAM folder for its slabs: in /dev/shm where there is
/// one (Linux), else the temp folder; one per store.
fn ram_dir(store: &std::path::Path) -> std::path::PathBuf {
    let tag = hex(&<sha2::Sha256 as sha2::Digest>::digest(store.to_string_lossy().as_bytes())[..6]);
    let base = std::path::Path::new("/dev/shm");
    let base = if base.is_dir() { base.to_path_buf() } else { std::env::temp_dir() };
    base.join(format!("vork-ram-{tag}"))
}

/// Writes a storage-less node's keyring (ADR-0031): per library its creator,
/// read keys, writer identity, peers and keep mode; per own channel its keys
/// and how far it has published. Everything else is fetched again.
fn save_keyring(d: &Daemon) {
    let Some(path) = &d.keyring else { return };
    let leaving = d.leaving.lock().unwrap().clone();
    write_keyring(&d.store, &leaving, path);
}

fn write_keyring(store: &SlabStore, leaving: &std::collections::BTreeSet<String>, path: &std::path::Path) {
    let d = Keyring { store };
    let mut libs = toml::Table::new();
    for ns in d.store.ns_names().unwrap_or_default() {
        if leaving.contains(&ns) {
            continue;
        }
        let Ok(Some((creator, _))) = d.store.ns_info(&ns) else { continue };
        let mut e = toml::Table::new();
        e.insert("creator".into(), hex(&creator).into());
        let keys: Vec<toml::Value> = d.store.ns_keys(&ns).unwrap_or_default().iter().map(|k| hex(k).into()).collect();
        e.insert("keys".into(), keys.into());
        if let Ok(Some(id)) = d.store.ns_identity(&ns) {
            e.insert("identity".into(), hex(&id).into());
        }
        let peers: Vec<toml::Value> = d.store.ns_peers(&ns).unwrap_or_default().iter().map(|p| hex(p).into()).collect();
        e.insert("peers".into(), peers.into());
        e.insert("keep_by_rules".into(), d.store.ns_keep_by_rules(&ns).unwrap_or(true).into());
        // Made here (this node writes as its creator): held whole again after
        // a restart, its state fetched back from the nodes holding its files.
        let made_here = d.store.own_channel(&ns_channel(&ns)).ok().flatten().is_some_and(|c| channel_key_in(d.store, &c).writer() == creator);
        e.insert("made_here".into(), made_here.into());
        libs.insert(ns, e.into());
    }
    let mut channels = toml::Table::new();
    for c in d.store.own_channels().unwrap_or_default() {
        let mut e = toml::Table::new();
        e.insert("signing_seed".into(), hex(&c.signing_seed).into());
        e.insert("read_key".into(), hex(&c.read_key).into());
        e.insert("seq".into(), (c.seq as i64).into());
        if let Some((cid, seed)) = c.last {
            e.insert("last".into(), hex(cid.as_bytes()).into());
            e.insert("last_seed".into(), hex(&seed.0).into());
        }
        e.insert("head".into(), hex(&c.head).into());
        channels.insert(c.name, e.into());
    }
    let mut all = toml::Table::new();
    all.insert("library".into(), libs.into());
    all.insert("channel".into(), channels.into());
    let tmp = path.with_extension("new");
    if std::fs::write(&tmp, all.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
    // Where its own data is kept: its leases are renewed after a restart.
    if let Ok(bytes) = d.store.export_placement() {
        let (p, tmp) = (path.with_file_name("placement"), path.with_file_name("placement.new"));
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }
}

/// What a keyring is written from.
struct Keyring<'a> {
    store: &'a SlabStore,
}

/// Puts a keyring's libraries, own channels and placement into a fresh
/// (in-memory) store, those joined held lazily; returns how many libraries.
fn restore_keyring(store: &SlabStore, path: &std::path::Path) -> usize {
    let Some(all) = std::fs::read_to_string(path).ok().and_then(|t| t.parse::<toml::Table>().ok()) else { return 0 };
    let unhex = |h: &str| -> Option<Vec<u8>> { (0..h.len()).step_by(2).map(|i| h.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok())).collect() };
    let bytes = |v: Option<&toml::Value>| v.and_then(|x| x.as_str()).and_then(unhex);
    let mut n = 0;
    for (ns, e) in all.get("library").and_then(|l| l.as_table()).cloned().unwrap_or_default() {
        let creator: Option<[u8; 32]> = bytes(e.get("creator")).and_then(|b| b.try_into().ok());
        let keys: Vec<[u8; 32]> = e.get("keys").and_then(|k| k.as_array()).map(|a| a.iter().filter_map(|k| bytes(Some(k)).and_then(|b| b.try_into().ok())).collect()).unwrap_or_default();
        let (Some(creator), Some(first)) = (creator, keys.first()) else { continue };
        let _ = store.set_ns_info(&ns, &creator, first);
        for k in &keys[1..] {
            let _ = store.add_ns_key(&ns, k);
        }
        if let Some(id) = bytes(e.get("identity")).and_then(|b| <[u8; 64]>::try_from(b).ok()) {
            let _ = store.set_ns_identity(&ns, &id);
        }
        let peers: Vec<PeerId> = e.get("peers").and_then(|p| p.as_array()).map(|a| a.iter().filter_map(|p| bytes(Some(p)).and_then(|b| b.try_into().ok())).collect()).unwrap_or_default();
        let _ = store.add_ns_peers(&ns, &peers);
        let made_here = e.get("made_here").and_then(|b| b.as_bool()).unwrap_or(false);
        let _ = store.set_ns_lazy(&ns, !made_here);
        let _ = store.set_ns_keep_by_rules(&ns, e.get("keep_by_rules").and_then(|b| b.as_bool()).unwrap_or(true));
        n += 1;
    }
    if let Ok(bytes) = std::fs::read(path.with_file_name("placement")) {
        let _ = store.import_placement(&bytes);
    }
    for (name, e) in all.get("channel").and_then(|l| l.as_table()).cloned().unwrap_or_default() {
        let (Some(seed), Some(key)) = (bytes(e.get("signing_seed")).and_then(|b| b.try_into().ok()), bytes(e.get("read_key")).and_then(|b| b.try_into().ok())) else { continue };
        let last = match (bytes(e.get("last")), bytes(e.get("last_seed")).and_then(|b| <[u8; 32]>::try_from(b).ok())) {
            (Some(c), Some(s)) => <[u8; 33]>::try_from(c).ok().and_then(Cid::from_bytes).map(|c| (c, vork_core::chunk::Seed(s))),
            _ => None,
        };
        let _ = store.update_own_channel(&vork_store::OwnChannel {
            name,
            signing_seed: seed,
            read_key: key,
            seq: e.get("seq").and_then(|v| v.as_integer()).unwrap_or(0) as u64,
            last,
            head: bytes(e.get("head")).unwrap_or_default(),
        });
    }
    n
}

/// Library `ns`'s cache entry (made if missing); lock it for as short as can be.
fn ns_entry(d: &Daemon, ns: &str) -> Arc<Mutex<NsCache>> {
    d.ns_cache.lock().unwrap().entry(ns.to_string()).or_default().clone()
}

/// Library `ns`'s cache entry, if it has one.
fn ns_entry_get(d: &Daemon, ns: &str) -> Option<Arc<Mutex<NsCache>>> {
    d.ns_cache.lock().unwrap().get(ns).cloned()
}

/// Marks library `ns` as being left (or done), in memory and in the store's
/// `leaving` file, so a restart carries on with it.
fn mark_leaving(d: &Daemon, ns: &str, on: bool) -> Result<(), String> {
    let mut leaving = d.leaving.lock().unwrap();
    if on {
        leaving.insert(ns.to_string());
    } else {
        leaving.remove(ns);
    }
    let text: String = leaving.iter().map(|n| format!("{n}\n")).collect();
    std::fs::write(d.store.root().join("leaving"), text).map_err(|e| e.to_string())
}

/// The libraries here, less those being left or deleted.
fn visible_namespaces(d: &Daemon) -> Result<Vec<String>, String> {
    let leaving = d.leaving.lock().unwrap().clone();
    let deleted = d.deleted.lock().unwrap().clone();
    Ok(d.store.namespaces().map_err(|e| e.to_string())?.into_iter().filter(|n| !leaving.contains(n) && !deleted.contains_key(n)).collect())
}

/// A stalled daemon, found and named: a heartbeat from the async runtime,
/// and every lock tried from a thread of its own. A lock held for over a
/// minute is logged by name; a runtime that hasn't run for five minutes
/// (every worker blocked, as seen on the testbed) aborts the process, which
/// leaves a core where the system keeps them and lets the service manager
/// start it again.
fn watchdog(d: Arc<Daemon>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static BEAT: AtomicU64 = AtomicU64::new(0);
    BEAT.store(now_ms(), Ordering::Relaxed);
    tokio::spawn(async {
        loop {
            BEAT.store(now_ms(), Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    // Weakly: a daemon stopping closes its store once nothing holds it.
    let weak = Arc::downgrade(&d);
    drop(d);
    let _ = std::thread::Builder::new().name("watchdog".into()).spawn(move || {
        let mut held: HashMap<String, u64> = HashMap::new();
        loop {
            std::thread::sleep(Duration::from_secs(30));
            let Some(d) = weak.upgrade() else { return };
            let now = now_ms();
            let free = |name: &str, ok: bool, held: &mut HashMap<String, u64>| {
                if ok {
                    held.remove(name);
                } else {
                    let since = *held.entry(name.to_string()).or_insert(now);
                    let secs = (now - since) / 1000;
                    if secs >= 60 {
                        eprintln!("watchdog: lock {name} held for {secs} s");
                    }
                }
            };
            free("links", d.links.try_lock().is_ok(), &mut held);
            free("indexed", d.indexed.try_lock().is_ok(), &mut held);
            free("identified", d.identified.try_lock().is_ok(), &mut held);
            free("deferred", d.deferred.try_lock().is_ok(), &mut held);
            free("stamp_costs", d.stamp_costs.try_lock().is_ok(), &mut held);
            free("ns_cache", d.ns_cache.try_lock().is_ok(), &mut held);
            free("ns_seeking", d.ns_seeking.try_lock().is_ok(), &mut held);
            free("own_tried", d.own_tried.try_lock().is_ok(), &mut held);
            free("announced", d.announced.try_lock().is_ok(), &mut held);
            free("changes", d.changes.try_lock().is_ok(), &mut held);
            free("sessions", d.sessions.try_lock().is_ok(), &mut held);
            free("commits", d.commits.try_lock().is_ok(), &mut held);
            free("heard_libs", d.heard_libs.try_lock().is_ok(), &mut held);
            free("leaving", d.leaving.try_lock().is_ok(), &mut held);
            // Each library's merge state (the global map's lock just taken and given back).
            let entries: Vec<(String, Arc<Mutex<NsCache>>)> = match d.ns_cache.try_lock() {
                Ok(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                Err(_) => Vec::new(),
            };
            for (ns, e) in entries {
                free(&format!("ns_cache[{ns}]"), e.try_lock().is_ok(), &mut held);
            }
            let quiet = (now - BEAT.load(Ordering::Relaxed)) / 1000;
            if quiet >= 60 {
                eprintln!("watchdog: the async runtime hasn't run for {quiet} s (every worker blocked); locks held: {:?}", held.keys().collect::<Vec<_>>());
            }
            if quiet >= 300 {
                eprintln!("watchdog: stalled for {quiet} s: aborting, to be started again");
                // On Haiku an abort doesn't end the process: debug_server
                // holds it for a dialog (Debug / Save report / Terminate),
                // and until someone answers, vØrk storage is down and can't be
                // started again (2026-11-12). Exit instead.
                #[cfg(target_os = "haiku")]
                std::process::exit(70);
                #[cfg(not(target_os = "haiku"))]
                std::process::abort();
            }
        }
    });
}

/// Removes the data of libraries being left, one at a time.
async fn leaver(d: Arc<Daemon>) {
    loop {
        let next = d.leaving.lock().unwrap().iter().next().cloned();
        let Some(ns) = next else {
            d.leave_wake.notified().await;
            continue;
        };
        let d2 = d.clone();
        let ns2 = ns.clone();
        let done = tokio::task::spawn_blocking(move || leave_now(&d2, &ns2)).await;
        match done {
            Ok(Ok(n)) => println!("left {ns}: {n} file(s) no longer needed here"),
            Ok(Err(e)) => eprintln!("leaving {ns}: {e}"),
            Err(e) => eprintln!("leaving {ns}: {e}"),
        }
        let _ = mark_leaving(&d, &ns, false);
        save_keyring(&d);
    }
}

/// Leaving's work: the files only this library used are forgotten, then its
/// records, index, keys and settings go.
fn leave_now(d: &Daemon, ns: &str) -> Result<usize, String> {
    let n = forget_files_of(d, ns, true)?;
    // Joined again meanwhile: the leave is off, the library stays.
    if !d.leaving.lock().unwrap().contains(ns) {
        return Ok(0);
    }
    d.store.leave_namespace(ns).map_err(|e| e.to_string())?;
    d.ns_cache.lock().unwrap().remove(ns);
    d.ns_seeking.lock().unwrap().remove(ns);
    d.changes.lock().unwrap().remove(ns);
    d.deleted.lock().unwrap().remove(ns);
    save_deleted(d);
    Ok(n)
}

/// A deleted library's grace: its members' nodes keep it (hidden, its
/// content let go) this long, so a member that was away still hears of the
/// deletion from them, then leave it (ADR-0034).
const DELETED_GRACE_MS: u64 = 30 * 24 * 3600 * 1000;
/// The record whose `type` says a library was deleted, counted only from a
/// writer holding `grant` (ADR-0034).
const LIBRARY_DELETED: &str = "vork.deleted";

/// Library `ns` was deleted (by this node or, as merged, by another member
/// holding `grant`): hidden now, not announced, its content let go; left
/// once [`DELETED_GRACE_MS`] has passed.
fn library_deleted(d: &Daemon, ns: &str) {
    if d.deleted.lock().unwrap().insert(ns.to_string(), now_ms()).is_some() {
        return;
    }
    save_deleted(d);
    let _ = set_announced(&d.store, ns, None);
    d.lib_wake.notify_one();
    // The checkpoint stays: the library is still synced (and served) until it's left.
    match forget_files_of(d, ns, false) {
        Ok(n) => println!("{ns} was deleted: hidden, {n} file(s) let go; left in {} days", DELETED_GRACE_MS / 86_400_000),
        Err(e) => eprintln!("{ns} was deleted: {e}"),
    }
    ns_changed(d, ns);
}

fn save_deleted(d: &Daemon) {
    let text: String = d.deleted.lock().unwrap().iter().map(|(n, t)| format!("{n}\t{t}\n")).collect();
    let _ = std::fs::write(d.store.root().join("deleted"), text);
}

/// Library `ns`'s deletion was called off (its `vork.deleted` record is
/// gone): shown again, and kept by its rules as before; files let go are
/// fetched again as they're read.
fn library_undeleted(d: &Daemon, ns: &str) {
    if d.deleted.lock().unwrap().remove(ns).is_none() {
        return;
    }
    save_deleted(d);
    d.lib_wake.notify_one();
    println!("{ns}: its deletion was called off; shown again");
    ns_changed(d, ns);
}

/// The owner's devices' services by device name, from the vØrk node,
/// every 30 s (the devices tell each other as often).
async fn own_devices(d: Arc<Daemon>) {
    loop {
        let list = d.transport.net.own_devices().await;
        let names: HashMap<PeerId, String> = list.into_iter().filter(|o| !o.here).map(|o| (o.dest, o.name)).collect();
        *d.own_devices.lock().unwrap() = names;
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

/// At start: libraries marked deleted whose `vork.deleted` record is gone
/// (removed while this node ran an older vorkd, or before it restarted):
/// their deletion is called off, as a merge would.
fn undelete_unmarked(d: &Daemon) {
    let marked: Vec<String> = d.deleted.lock().unwrap().keys().cloned().collect();
    for ns in marked {
        let Ok(records) = d.store.records(&ns) else { continue };
        if !records.is_empty() && !records.iter().any(|r| r.attrs.get("type") == Some(&Value::Str(LIBRARY_DELETED.into()))) {
            library_undeleted(d, &ns);
        }
    }
}

/// Deleted libraries whose grace is over: left.
fn leave_deleted(d: &Daemon) {
    let due: Vec<String> = d.deleted.lock().unwrap().iter().filter(|(_, t)| now_ms().saturating_sub(**t) > DELETED_GRACE_MS).map(|(n, _)| n.clone()).collect();
    for ns in due {
        if mark_leaving(d, &ns, true).is_ok() {
            d.leave_wake.notify_one();
        }
    }
}

/// Forgets the files only library `ns` uses here (its records', what it
/// keeps, and its checkpoint if `checkpoint`): how many.
fn forget_files_of(d: &Daemon, ns: &str, checkpoint: bool) -> Result<usize, String> {
    let mut files: Vec<FileRef> = d.store.records(ns).map_err(|e| e.to_string())?.into_iter().flat_map(|r| r.blocks).collect();
    if checkpoint {
        files.extend(d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?);
    }
    files.extend(d.store.ns_kept(ns).map_err(|e| e.to_string())?);
    let others: std::collections::HashSet<Cid> = d
        .store
        .namespaces()
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|n| n.as_str() != ns)
        .flat_map(|n| d.store.records(n).unwrap_or_default())
        .flat_map(|r| r.blocks.into_iter().map(|b| b.root))
        .collect();
    let mut seen = std::collections::HashSet::new();
    files.retain(|f| !others.contains(&f.root) && seen.insert(f.root));
    forget_all(d, &files)?;
    Ok(files.len())
}

/// The record a member's node keeps in each library it writes, naming the
/// nodes that hold the library's content (ADR-0035): `type`, `node` (its
/// own address), `holders` (the nodes it leased the library's files to) and
/// `readers` (readers' nodes that keep some of it and said so, with proof).
/// Members then sync with the readers and ask both, so a file is found
/// while the node that placed it is away.
const HOLDERS_TYPE: &str = "vork.holders";
/// How often a node's holders record is brought up to date.
const HOLDERS_EVERY: Duration = Duration::from_secs(600);
/// How often a reader listed already says again that it keeps a library.
const READER_AGAIN_MS: u64 = 24 * 3600 * 1000;

/// The nodes members' `vork.holders` records name under `field`
/// (`holders` or `readers`) for library `ns`, this node's own included.
fn ns_listed(d: &Daemon, ns: &str, field: &str) -> Vec<PeerId> {
    let Ok(term) = vork_store::Term::parse(&format!("type={HOLDERS_TYPE}")) else { return Vec::new() };
    let mut out: Vec<PeerId> = Vec::new();
    for r in d.store.query(ns, &[term]).unwrap_or_default() {
        let Some(Value::List(list)) = r.attrs.get(field) else { continue };
        for v in list {
            if let Value::Str(h) = v
                && let Some(p) = parse_destination(h).map(|p| *p.as_bytes())
                && !out.contains(&p)
            {
                out.push(p);
            }
        }
    }
    out
}

/// The nodes holding copies of library `ns` that its members' records name
/// (this node's own left out).
fn ns_holders(d: &Daemon, ns: &str) -> Vec<PeerId> {
    ns_listed(d, ns, "holders").into_iter().filter(|p| *p != d.node_id).collect()
}

/// A reader's node that keeps some of library `ns` says so to a writer's
/// node (`/vork/reader`), proving on the Link that it knows the seeds of
/// the library's current commits. True once a writer's node noted it.
async fn say_reader(d: &Daemon, ns: &str, merged: &vork_core::ops::Merged) -> Result<bool, String> {
    let ns_id = current_addr(d, ns)?.ns_id();
    let mut commits = ns_commits(&d.store, &ns_id);
    commits.truncate(MAX_READER_PROOFS);
    if commits.is_empty() {
        return Ok(false);
    }
    let mut nodes: Vec<PeerId> = merged
        .nodes
        .iter()
        .filter(|(w, n)| **n != d.node_id && merged.writers.get(*w).is_some_and(|r| r.contains(&Right::Write)))
        .map(|(_, n)| *n)
        .collect();
    if nodes.is_empty() {
        nodes = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
    }
    for peer in nodes {
        let Ok(link) = d.link_to(&peer).await else { continue };
        if !d.identified.lock().unwrap().contains(&link) {
            if d.transport.identify(link, d.identity_hash).await.is_err() {
                d.drop_link(&peer);
                continue;
            }
            d.identified.lock().unwrap().insert(link);
        }
        let items: Vec<(Cid, [u8; 16])> = commits.iter().map(|(cid, seed)| (*cid, ChunkToken::for_seed(seed).get_proof(link.as_bytes(), cid))).collect();
        match d.ask(link, READER_ENDPOINT, [ns_id.as_slice(), &encode_request(&items)].concat()).await {
            Ok(a) if a.first() == Some(&0) => {
                eprintln!("holders {ns}: told <{}> this node keeps some of it", hex(&peer));
                return Ok(true);
            }
            Ok(_) => {}
            Err(_) => d.drop_link(&peer),
        }
    }
    Ok(false)
}

/// Brings this node's holders record in `ns` up to date: the nodes holding
/// leased copies of the library's files and the readers noted keeping some,
/// written only when they changed.
async fn update_holders(d: &Daemon, ns: &str) -> Result<(), String> {
    let t = Instant::now();
    let records = d.store.records(ns).map_err(|e| e.to_string())?;
    took(&format!("holders: reading {}'s {} records", ns, records.len()), t);
    let roots: std::collections::HashSet<Cid> = records.iter().flat_map(|r| r.blocks.iter().map(|b| b.root)).collect();
    let t = Instant::now();
    let own = d.store.own_lease_heads().map_err(|e| e.to_string())?;
    took(&format!("holders: reading {} own lease heads", own.len()), t);
    let mut holders: Vec<String> = own
        .into_iter()
        .filter(|l| l.roots.iter().any(|r| roots.contains(r)))
        .map(|l| hex(&l.holder))
        .collect();
    holders.sort();
    holders.dedup();
    let ns_id = current_addr(d, ns)?.ns_id();
    let readers: Vec<String> = noted_readers(d.store.root(), &ns_id).into_keys().filter(|n| *n != d.node_hex).collect();
    let mine = records.iter().find(|r| {
        r.attrs.get("type") == Some(&Value::Str(HOLDERS_TYPE.into())) && r.attrs.get("node") == Some(&Value::Str(d.node_hex.clone()))
    });
    let values = |l: &[String]| Value::List(l.iter().cloned().map(Value::Str).collect());
    let list = |l: &[String]| AttrValue::List(l.iter().cloned().map(AttrValue::Str).collect());
    let step = match mine {
        Some(r) if r.attrs.get("holders") == Some(&values(&holders)) && r.attrs.get("readers").cloned().unwrap_or(Value::List(Vec::new())) == values(&readers) => return Ok(()),
        Some(r) => TxStep::Set {
            id: hex(&r.id),
            attrs: vec![("holders".into(), list(&holders)), ("readers".into(), list(&readers))],
            unset: Vec::new(),
            data: None,
            blocks: None,
        },
        None if holders.is_empty() && readers.is_empty() => return Ok(()),
        None => TxStep::Create {
            attrs: vec![
                ("type".into(), AttrValue::Str(HOLDERS_TYPE.into())),
                ("node".into(), AttrValue::Str(d.node_hex.clone())),
                ("holders".into(), list(&holders)),
                ("readers".into(), list(&readers)),
            ],
            data: None,
        },
    };
    transaction(d, ns, vec![step]).await.map(|_| ())
}

/// The owner's other devices are the keyring's members (ADR-0033): their
/// nodes go to the vØrk node, which gives sessions with them direct links
/// (vØrk ADR-0011).
fn tell_devices(d: &Daemon) {
    let Ok(merged) = materialize(d, KEYRING) else { return };
    let mut nodes: Vec<PeerId> = merged.nodes.values().copied().filter(|n| *n != d.node_id).collect();
    nodes.sort();
    nodes.dedup();
    let list = nodes.into_iter().map(vork_storage_net::node::DestinationHash).collect();
    if let Err(e) = d.transport.net.set_devices(list) {
        eprintln!("devices: {e}");
    }
}

/// Every library: a node that may write keeps its holders record up to
/// date; a reader that keeps some of it says so (again daily); and the
/// readers named become nodes to sync with.
async fn holders_keeper(d: Arc<Daemon>) {
    tokio::time::sleep(Duration::from_secs(60)).await;
    let mut said: HashMap<String, u64> = HashMap::new();
    loop {
        let step = busy("holders: devices");
        let t = Instant::now();
        tell_devices(&d);
        took("holders: devices", t);
        drop(step);
        for ns in visible_namespaces(&d).unwrap_or_default() {
            if ns.starts_with("ch-") {
                continue;
            }
            let t = Instant::now();
            let Ok(merged) = materialize(&d, &ns) else { continue };
            took(&format!("holders: merging {ns}"), t);
            let may = own_writer(&d, &ns).ok().is_some_and(|w| merged.writers.get(&w).is_some_and(|r| r.contains(&Right::Write)));
            if may {
                let _step = busy("holders: update");
                let t = Instant::now();
                let r = update_holders(&d, &ns).await;
                took(&format!("holders: update of {ns}"), t);
                if let Err(e) = r {
                    eprintln!("holders {ns}: {e}");
                }
            } else if !d.no_storage && !d.store.ns_kept(&ns).unwrap_or_default().is_empty() {
                let listed = ns_listed(&d, &ns, "readers").contains(&d.node_id);
                if !listed || said.get(&ns).is_none_or(|t| now_ms().saturating_sub(*t) > READER_AGAIN_MS) {
                    let _step = busy("holders: say reader");
                    match say_reader(&d, &ns, &merged).await {
                        Ok(true) => {
                            said.insert(ns.clone(), now_ms());
                        }
                        Ok(false) => {}
                        Err(e) => eprintln!("holders {ns}: {e}"),
                    }
                }
            }
            let _step = busy("holders: readers");
            let known = d.store.ns_peers(&ns).unwrap_or_default();
            let new: Vec<PeerId> = ns_listed(&d, &ns, "readers").into_iter().filter(|p| *p != d.node_id && !known.contains(p)).collect();
            if !new.is_empty() && d.store.add_ns_peers(&ns, &new).is_ok() {
                eprintln!("library {ns}: {} reader node(s) keeping some of it to sync with", new.len());
            }
        }
        tokio::time::sleep(HOLDERS_EVERY).await;
    }
}

/// Joins the libraries the install brings in its `default-libraries` file
/// (`--default-libraries FILE`, else next to vorkd or in
/// `../share/vork/`): `name address [node,…]` per line, `#` comments.
/// Each lazily (nothing fetched until it's opened), and once: an address
/// this store has had isn't joined again, so leaving one keeps it left
/// (`<store>/defaults-joined`). One that can't be joined now is tried at the
/// next start.
async fn join_defaults(d: Arc<Daemon>, file: Option<PathBuf>) {
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf()));
    let candidates: Vec<PathBuf> = file
        .into_iter()
        .chain(exe_dir.iter().flat_map(|dir| [dir.join("default-libraries"), dir.join("../share/vork/default-libraries")]))
        .collect();
    let Some(text) = candidates.iter().find_map(|p| std::fs::read_to_string(p).ok()) else { return };
    let done_path = d.store.root().join("defaults-joined");
    let mut done: std::collections::BTreeSet<String> = std::fs::read_to_string(&done_path).unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut words = line.split_whitespace();
        let (Some(name), Some(address)) = (words.next(), words.next()) else { continue };
        if done.contains(address) {
            continue;
        }
        let from: Vec<String> = words.next().map(|n| n.split(',').map(String::from).collect()).unwrap_or_default();
        match handle(&d, Request::NsJoin { ns: name.into(), address: address.into(), from, lazy: true }).await {
            Ok(_) => println!("joined {name}, a library this install brings (fetched as it's opened)"),
            // Here already, under this name or another: nothing to do.
            Err(e) if e.contains("already") || e.contains("is here") => {}
            Err(e) => {
                eprintln!("default library {name}: {e}; tried again at the next start");
                continue;
            }
        }
        done.insert(address.to_string());
        let _ = std::fs::write(&done_path, done.iter().map(|a| format!("{a}\n")).collect::<String>());
    }
}

/// A library announce heard.
struct HeardLib {
    lib: Option<vork_core::announce::LibraryAnnounce>,
    v: u32,
    node: PeerId,
    hops: u8,
    heard_ms: u64,
}

/// The most library announces kept: the oldest heard go first.
const HEARD_LIBS_MAX: usize = 500;

/// Library announces older than this aren't read back after a restart.
const HEARD_KEEP_MS: u64 = 7 * 24 * 3600 * 1000;

/// The libraries heard, kept across restarts (announces come every ten
/// minutes, from far nodes more rarely): a line each, `node hops heard_ms
/// app_data` (hex), only those this vØrk storage reads.
fn save_heard(path: &std::path::Path, heard: &HashMap<Vec<u8>, HeardLib>) {
    let mut out = String::new();
    for h in heard.values() {
        if let Some(l) = &h.lib {
            out.push_str(&format!("{} {} {} {}
", hex(&h.node), h.hops, h.heard_ms, hex(&vork_core::announce::library_app_data(l))));
        }
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn load_heard(path: &std::path::Path) -> HashMap<Vec<u8>, HeardLib> {
    let now = now_ms();
    let mut heard = HashMap::new();
    for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let [node, hops, at, data] = f[..] else { continue };
        let (Some(node), Ok(hops), Ok(heard_ms), Some(data)) =
            (unhex(node).and_then(|b| PeerId::try_from(b).ok()), hops.parse(), at.parse::<u64>(), unhex(data))
        else {
            continue;
        };
        if now.saturating_sub(heard_ms) > HEARD_KEEP_MS {
            continue;
        }
        if let Some((v, Some(lib))) = vork_core::announce::library_announce(&data) {
            heard.insert([lib.writer, lib.read_key].concat(), HeardLib { lib: Some(lib), v, node, hops, heard_ms });
        }
    }
    heard
}

/// The libraries this node announces (`announce.toml` in the store): local
/// name → the name and description others see.
fn announced_libraries(store: &SlabStore) -> Vec<(String, String, String)> {
    let Ok(text) = std::fs::read_to_string(store.root().join("announce.toml")) else { return Vec::new() };
    let Ok(table) = text.parse::<toml::Table>() else { return Vec::new() };
    table
        .iter()
        .map(|(ns, v)| {
            let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let name = get("name");
            (ns.clone(), if name.is_empty() { ns.clone() } else { name }, get("about"))
        })
        .collect()
}

fn set_announced(store: &SlabStore, ns: &str, entry: Option<(String, String)>) -> Result<(), String> {
    let path = store.root().join("announce.toml");
    let mut table = std::fs::read_to_string(&path).ok().and_then(|t| t.parse::<toml::Table>().ok()).unwrap_or_default();
    match entry {
        Some((name, about)) => {
            let mut e = toml::Table::new();
            e.insert("name".into(), toml::Value::String(name));
            e.insert("about".into(), toml::Value::String(about));
            table.insert(ns.into(), toml::Value::Table(e));
        }
        None => {
            table.remove(ns);
        }
    }
    std::fs::write(&path, table.to_string()).map_err(|e| e.to_string())
}

/// What a library's announce says about it now: what it holds by type, its
/// area (a map's bounds, else where its places are), its version.
fn library_announce_now(d: &Daemon, ns: &str, name: &str, about: &str) -> Result<vork_core::announce::LibraryAnnounce, String> {
    let addr = current_addr(d, ns)?;
    let mut types: HashMap<String, u64> = HashMap::new();
    let (mut bounds, mut extent): (Option<[f64; 4]>, Option<[f64; 4]>) = (None, None);
    for r in d.store.records(ns).map_err(|e| e.to_string())? {
        if let Some(Value::Str(t)) = r.attrs.get("type") {
            *types.entry(t.clone()).or_default() += 1;
        }
        if let Some(Value::List(b)) = r.attrs.get("bounds") {
            let f: Vec<f64> = b.iter().filter_map(|x| if let Value::Float(f) = x { Some(*f) } else { None }).collect();
            if f.len() == 4 {
                bounds = Some([f[0], f[1], f[2], f[3]]);
            }
        }
        if let Some(Value::List(g)) = r.attrs.get("geo") {
            if let [Value::Float(lat), Value::Float(lon)] = g.as_slice() {
                let e = extent.get_or_insert([*lon, *lat, *lon, *lat]);
                *e = [e[0].min(*lon), e[1].min(*lat), e[2].max(*lon), e[3].max(*lat)];
            }
        }
    }
    let mut has: Vec<(String, u64)> = types.into_iter().collect();
    has.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let seq = d.changes.lock().unwrap().get(ns).copied().unwrap_or(0);
    Ok(vork_core::announce::LibraryAnnounce {
        name: name.into(),
        about: about.into(),
        writer: addr.writer,
        read_key: addr.read_key,
        fmt: vork_core::announce::LIBRARY_FMT,
        has,
        bounds: bounds.or(extent),
        seq,
        node: Some(d.node_id),
    })
}

/// A record's content being written in place: written ranges are spooled to
/// a sparse file; the rest is the record's current content (`base`, up to
/// `base_len` after truncations), then zeros.
struct WriteSession {
    ns: String,
    id: RecordId,
    base: Option<FileRef>,
    base_len: u64,
    spool: std::fs::File,
    path: PathBuf,
    /// Written ranges, start → end, merged.
    extents: std::collections::BTreeMap<u64, u64>,
    size: u64,
    started: Instant,
}

/// Where a part of a session's content comes from.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Piece {
    Spool,
    Base,
    Zero,
}

impl WriteSession {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        self.spool.seek(SeekFrom::Start(offset))?;
        self.spool.write_all(data)?;
        let (mut a, mut b) = (offset, offset + data.len() as u64);
        let touching: Vec<(u64, u64)> = self.extents.range(..=b).filter(|(_, e)| **e >= a).map(|(s, e)| (*s, *e)).collect();
        for (s, e) in touching {
            a = a.min(s);
            b = b.max(e);
            self.extents.remove(&s);
        }
        self.extents.insert(a, b);
        self.size = self.size.max(offset + data.len() as u64);
        Ok(())
    }

    fn truncate(&mut self, size: u64) {
        self.extents = self.extents.iter().filter(|(s, _)| **s < size).map(|(s, e)| (*s, (*e).min(size))).collect();
        self.base_len = self.base_len.min(size);
        self.size = size;
    }

    /// `range` split by where its bytes come from.
    fn pieces(&self, range: std::ops::Range<u64>) -> Vec<(std::ops::Range<u64>, Piece)> {
        let end = range.end.min(self.size);
        let mut out = Vec::new();
        let mut pos = range.start.min(end);
        while pos < end {
            if let Some((_, e)) = self.extents.range(..=pos).next_back().filter(|(_, e)| **e > pos) {
                let to = (*e).min(end);
                out.push((pos..to, Piece::Spool));
                pos = to;
                continue;
            }
            let gap_end = self.extents.range(pos..).next().map_or(end, |(s, _)| (*s).min(end));
            if pos < self.base_len {
                let to = gap_end.min(self.base_len);
                out.push((pos..to, Piece::Base));
                pos = to;
            } else {
                out.push((pos..gap_end, Piece::Zero));
                pos = gap_end;
            }
        }
        out
    }
}

/// A session's content as one stream (for committing): spooled ranges, the
/// base's (already local), zeros.
struct SessionReader {
    pieces: std::collections::VecDeque<(std::ops::Range<u64>, Piece)>,
    spool: std::fs::File,
    base: Option<FileRef>,
    store: Arc<SlabStore>,
}

impl std::io::Read for SessionReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::{Seek, SeekFrom};
        let Some((range, piece)) = self.pieces.front().cloned() else { return Ok(0) };
        let n = (range.end - range.start).min(buf.len() as u64).min(1 << 20) as usize;
        match piece {
            Piece::Spool => {
                self.spool.seek(SeekFrom::Start(range.start))?;
                self.spool.read_exact(&mut buf[..n])?;
            }
            Piece::Zero => buf[..n].fill(0),
            Piece::Base => {
                let base = self.base.as_ref().ok_or_else(|| std::io::Error::other("no base content"))?;
                let data = manifest::read_range(&*self.store, base, range.start..range.start + n as u64).map_err(std::io::Error::other)?;
                buf[..n].copy_from_slice(&data);
            }
        }
        if range.start + n as u64 >= range.end {
            self.pieces.pop_front();
        } else {
            self.pieces.front_mut().unwrap().0.start += n as u64;
        }
        Ok(n)
    }
}

/// How `link_to` fails for a peer known to be unreachable; callers don't log it.
const DOWN: &str = "unreachable, tried again later";

/// A link taken for one kind of work (`Daemon::lane_link`).
struct Lane {
    link: LinkId,
    /// The lane's own link (false: the peer's shared one, over a slow path).
    own: bool,
    /// Held while in use: an idle lane is closed only when nobody holds it.
    _use: Option<Arc<()>>,
}

/// A lane link unused this long is closed.
const LANE_IDLE: Duration = Duration::from_secs(5 * 60);

/// The lane of pushes and upkeep at holders.
const PUSH_LANE: &str = "push";

impl Daemon {
    /// A link to `peer`, reusing an open one, unless a shorter route to it
    /// has come since: a link stays on the route it was made over (a link
    /// made over a public backbone before the direct route was heard stays
    /// that slow), so it's made again over the shorter one. The new link is
    /// the same encrypted, authenticated RNS link; only its route changes.
    ///
    /// A peer no link could be made to is tried again only after a back-off
    /// (1, 2, 4, 8, then every 15 min, or at its next announce); meanwhile
    /// this fails at once with `DOWN`. That it went and that it came back
    /// are each said once, not by every library, file and lease that wanted it.
    async fn link_to(&self, peer: &PeerId) -> Result<LinkId, String> {
        let open = self.links.lock().unwrap().contains_key(peer);
        if !open {
            if let Some(&(since, next, _)) = self.down.lock().unwrap().get(peer) {
                if now_ms() < next {
                    return Err(format!("{DOWN} for {} min", (now_ms() - since) / 60_000));
                }
            }
        }
        let r = self.make_link(peer).await;
        match &r {
            Ok(_) => {
                if let Some((since, _, _)) = self.down.lock().unwrap().remove(peer) {
                    eprintln!("link <{}>: reachable again, after {} min", hex(peer), (now_ms() - since) / 60_000);
                }
            }
            Err(e) if e != "stopping" && !e.contains("NodeStopped") => {
                let now = now_ms();
                let mut down = self.down.lock().unwrap();
                let (since, next, fails) = down.entry(*peer).or_insert((now, 0, 0));
                *fails += 1;
                *next = now + (60_000u64 << (*fails - 1).min(4)).min(15 * 60_000);
                if *fails == 1 {
                    eprintln!("link <{}>: unreachable ({e}); trying again in a minute, or at its next announce", hex(peer));
                } else if *fails % 8 == 0 {
                    eprintln!("link <{}>: still unreachable, for {} min", hex(peer), (now - *since) / 60_000);
                }
            }
            Err(_) => {}
        }
        r
    }

    /// A seeker worker's turn at `peer`, held while it fetches from it.
    async fn seek_turn(&self, peer: &PeerId) -> tokio::sync::OwnedMutexGuard<()> {
        let m = self.seek_turns.lock().unwrap().entry(*peer).or_default().clone();
        m.lock_owned().await
    }

    /// An announce of `peer`: if it was unreachable, it's tried again at once.
    fn heard(&self, peer: &PeerId) {
        if let Some(e) = self.down.lock().unwrap().get_mut(peer) {
            e.1 = 0;
        }
    }

    async fn make_link(&self, peer: &PeerId) -> Result<LinkId, String> {
        if stopping() {
            // Yielding lets the runtime cancel the caller, which would
            // otherwise go on to its next try at once, never pausing.
            tokio::task::yield_now().await;
            return Err("stopping".into());
        }
        let dest = parse_destination(&hex(peer)).expect("peer id");
        let open = self.links.lock().unwrap().get(peer).copied();
        if let Some((link, made_over)) = open {
            let now = self.transport.hops(dest).await;
            match (made_over, now) {
                (Some(then), Some(now)) if now < then => {
                    eprintln!("link <{}>: a shorter route ({now} hop(s), was {then}): linking again over it", hex(peer));
                    let still_ours = {
                        let mut links = self.links.lock().unwrap();
                        let ours = links.get(peer).is_some_and(|(l, _)| *l == link);
                        if ours {
                            links.remove(peer);
                        }
                        ours
                    };
                    if still_ours {
                        self.transport.close(link);
                    }
                }
                _ => return Ok(link),
            }
        }
        let (link, hops) = self.open_link(peer).await?;
        self.links.lock().unwrap().insert(*peer, (link, hops));
        Ok(link)
    }

    /// A new link to `peer` (path first, one retry over a fresh path), with
    /// the hops of the route it was made over.
    async fn open_link(&self, peer: &PeerId) -> Result<(LinkId, Option<u8>), String> {
        let dest = parse_destination(&hex(peer)).expect("peer id");
        let mut t = self.transport.clone();
        t.path_timeout = Duration::from_secs(20);
        // The shared instance may know a path this client's own route table
        // doesn't, and a client's path request for it may never settle (seen
        // over LoRa: Python's rnpath got the path in under a second, Prns
        // never did). So a failed path check doesn't stop the attempt: the
        // link request goes to the shared instance, which routes it.
        let path = t.ensure_path(dest).await;
        let attempt = |t: &VorkTransport| {
            let t = t.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(90), t.link_with_rtt(dest))
                    .await
                    .unwrap_or_else(|_| Err("link: timed out".into()))
            }
        };
        let (link, rtt) = match attempt(&t).await {
            Ok(l) => l,
            // The known route may be stale: forget it, ask for a fresh path and try once more.
            Err(e) if path.is_ok() && !e.contains("NodeStopped") => {
                eprintln!("link <{}>: {e}; asking for a new path", hex(peer));
                t.refresh_path(dest).await.map_err(|p| format!("{e}; {p}"))?;
                attempt(&t).await?
            }
            // A path was had but the node is stopping (NodeStopped): the error alone.
            Err(e) => return Err(match path {
                Err(p) => format!("{p}; {e}"),
                Ok(_) => e,
            }),
        };
        let _ = self.store.record_rtt(peer, rtt);
        let _ = self.store.reached_storage_node(peer, now_ms());
        let hops = self.transport.hops(dest).await;
        Ok((link, hops))
    }

    /// A link to `peer` for one kind of work (`lane`: a library's fetching,
    /// pushes to holders). A link carries one transfer at a time, and
    /// others on it are refused (`LinkBusy`), so each lane gets a link of
    /// its own and lanes run in parallel; several links also fill a fast
    /// route better than one. Over a slow path (LoRa class) all lanes share
    /// the one link: the airtime is shared anyway. The `Lane` is held while
    /// working; a lane link unused for `LANE_IDLE` is closed.
    async fn lane_link(&self, peer: &PeerId, lane: &str) -> Result<Lane, String> {
        // Reachability, the back-off of unreachable peers, and a path: as for any link.
        let shared = self.link_to(peer).await?;
        if self.quality(peer).slow() {
            return Ok(Lane { link: shared, own: false, _use: None });
        }
        let key = (*peer, lane.to_string());
        if let Some((link, used, token)) = self.lanes.lock().unwrap().get_mut(&key) {
            *used = Instant::now();
            return Ok(Lane { link: *link, own: true, _use: Some(token.clone()) });
        }
        let (link, _) = self.open_link(peer).await?;
        let token = Arc::new(());
        let old = self.lanes.lock().unwrap().insert(key, (link, Instant::now(), token.clone()));
        if let Some((old, _, _)) = old {
            self.transport.close(old); // another user of the lane opened one meanwhile
        }
        Ok(Lane { link, own: true, _use: Some(token) })
    }

    /// A lane's link failed: closed, and opened again when next needed (a
    /// shared one is dropped like any).
    fn drop_lane(&self, peer: &PeerId, lane: &Lane, name: &str) {
        if !lane.own {
            self.drop_link(peer);
            return;
        }
        let key = (*peer, name.to_string());
        let mut lanes = self.lanes.lock().unwrap();
        if lanes.get(&key).is_some_and(|(l, _, _)| *l == lane.link) {
            lanes.remove(&key);
            drop(lanes);
            self.transport.close(lane.link);
        }
    }

    /// Closes `peer`'s links for lane `name` (and its extra links,
    /// `name#k`), if it has its own (a worker gave up on what it was doing
    /// over them).
    fn close_lane(&self, peer: &PeerId, name: &str) {
        let extra = format!("{name}#");
        let gone: Vec<LinkId> = {
            let mut lanes = self.lanes.lock().unwrap();
            let keys: Vec<_> = lanes.keys().filter(|(p, n)| p == peer && (n == name || n.starts_with(&extra))).cloned().collect();
            keys.iter().filter_map(|k| lanes.remove(k)).map(|(l, _, _)| l).collect()
        };
        for link in gone {
            self.transport.close(link);
        }
    }

    /// Closes lane links nobody is using that haven't been taken for `LANE_IDLE`.
    fn close_idle_lanes(&self) {
        let idle: Vec<LinkId> = {
            let mut lanes = self.lanes.lock().unwrap();
            let keys: Vec<_> = lanes
                .iter()
                .filter(|(_, (_, used, token))| Arc::strong_count(token) == 1 && used.elapsed() > LANE_IDLE)
                .map(|(k, _)| k.clone())
                .collect();
            keys.iter().filter_map(|k| lanes.remove(k)).map(|(l, _, _)| l).collect()
        };
        for link in idle {
            self.transport.close(link);
        }
    }

    /// What this node knows of the path to `peer` (measured; see LinkQuality).
    fn quality(&self, peer: &PeerId) -> vork_store::LinkQuality {
        let mut q = self.store.link_quality(peer).unwrap_or_default();
        if self.treat_as_slow.contains(peer) {
            q.rtt_ms = q.rtt_ms.max(vork_store::SLOW_RTT_MS * 2);
            q.rate_bps = vork_store::SLOW_DEFAULT_RATE as u32;
        }
        q
    }

    fn drop_link(&self, peer: &PeerId) {
        self.links.lock().unwrap().remove(peer);
    }

    /// `candidates` in the order to ask them for `root` (ADR-0010, holder
    /// map): holders confirmed by a receipt or seen holding it first, peers
    /// that failed just now last; within each, by the estimated time to move
    /// `bytes` over their link.
    fn rank_sources(&self, root: &Cid, candidates: &[PeerId], bytes: u64) -> Vec<(PeerId, vork_store::SourceRank)> {
        let confirmed = self.store.confirmed_holders(root, now_s()).unwrap_or_default();
        let cost: HashMap<PeerId, f64> = candidates.iter().map(|p| (*p, self.quality(p).transfer_secs(bytes))).collect();
        self.holder_map.lock().unwrap().rank(root, candidates, &confirmed, now_ms(), |p| cost.get(p).copied().unwrap_or(f64::MAX))
    }

    /// `peer` said it holds `held` of the `asked` chunks of `root`.
    fn saw_holding(&self, root: &Cid, peer: &PeerId, asked: usize, held: usize) {
        self.holder_map.lock().unwrap().saw(root, peer, asked, held, now_ms());
    }

    /// `peer` couldn't be reached for `root`, or its answer failed.
    fn source_failed(&self, root: &Cid, peer: &PeerId) {
        self.holder_map.lock().unwrap().failed(root, peer, now_ms());
    }

    async fn ask(&self, link: LinkId, endpoint: &'static str, body: Vec<u8>) -> Result<Vec<u8>, String> {
        tokio::time::timeout(Duration::from_secs(60), self.transport.request(link, endpoint, body))
            .await
            .map_err(|_| format!("{endpoint}: timed out"))?
    }

    fn sign_lease(&self, id: LeaseId, expires: u64, entries: Vec<(Cid, ChunkToken)>) -> Lease {
        // Generations 0: holders keep the data but don't pass it on (own-pool class, ADR-0011).
        Lease::sign(&LeaseKey::derive(&self.namespace_key, &id), id, expires, 0, entries)
    }
}

/// The daemon's shared state, before any of its tasks start.
fn new_daemon(store: Arc<SlabStore>, net: Net, dest_hash: vork_storage_net::node::DestinationHash, identity_bytes: &[u8; 64], args: &Args) -> Daemon {
    Daemon {
        merging: startup::OneAtATime::new("merging"),
        summaries: startup::OneAtATime::new("summaries"),
        store: store.clone(),
        transport: VorkTransport::new(net.clone(), dest_hash),
        node_hex: destination_hex(&dest_hash),
        wake: Arc::new(Notify::new()),
        links: Mutex::new(HashMap::new()),
        down: Mutex::new(HashMap::new()),
        seek_turns: Mutex::new(HashMap::new()),
        lanes: Mutex::new(HashMap::new()),
        private_requests: args.private_requests,
        node_id: *dest_hash.as_bytes(),
        identity_hash: <sha2::Sha256 as sha2::Digest>::digest(lease::identity_public(identity_bytes))[..16].try_into().unwrap(),
        identified: Mutex::new(std::collections::HashSet::new()),
        indexed: Mutex::new(HashMap::new()),
        checkpoint_checks: Mutex::new(HashMap::new()),
        publishing: tokio::sync::Mutex::new(()),
        namespace_key: namespace_key(&store),
        lease_term: args.lease_term,
        upkeep_wake: Notify::new(),
        loss_target: args.loss_target,
        min_copies: args.min_copies,
        no_storage: args.no_storage,
        keep_joined_all: args.keep_joined_all,
        keyring: args.no_storage.then(|| args.store.join("keyring")),
        site: args.site.as_deref().map(vork_core::announce::site_tag),
        slow_budget: args.slow_budget,
        treat_as_slow: args.treat_as_slow.clone(),
        deferred: Mutex::new(HashMap::new()),
        stamp_costs: Mutex::new(HashMap::new()),
        max_stamp_cost: args.max_stamp_cost,
        follow_wake: Notify::new(),
        ns_wake: Notify::new(),
        ns_seen: Mutex::new(load_seen(&store.root().join("seen"))),
        ns_cache: Mutex::new(HashMap::new()),
        ns_views: Mutex::new(HashMap::new()),
        own_tried: Mutex::new(HashMap::new()),
        ns_progress: Mutex::new(HashMap::new()),
        ns_seeking: Mutex::new(if args.no_storage { store.ns_names().unwrap_or_default().into_iter().collect() } else { std::collections::HashSet::new() }),
        announced: Mutex::new(std::collections::HashSet::new()),
        announced_wake: Notify::new(),
        holder_map: Mutex::new(vork_store::HolderMap::new()),
        offers: Mutex::new(HashMap::new()),
        keyring_heard: Mutex::new(HashMap::new()),
        device: args.device.clone(),
        changes: Mutex::new(HashMap::new()),
        changed: Notify::new(),
        views: Arc::new(views::Views::new()),
        sessions: Mutex::new(HashMap::new()),
        commits: Mutex::new(HashMap::new()),
        next_session: std::sync::atomic::AtomicU64::new(1),
        heard_libs: Mutex::new(load_heard(&store.root().join("heard"))),
        lib_wake: Notify::new(),
        // Left before a restart and not finished: carried on.
        leaving: Mutex::new(
            std::fs::read_to_string(store.root().join("leaving")).unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect(),
        ),
        leave_wake: Notify::new(),
        own_devices: Mutex::new(HashMap::new()),
        deleted: Mutex::new(
            std::fs::read_to_string(store.root().join("deleted"))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.split_once('\t').and_then(|(n, t)| Some((n.to_string(), t.trim().parse().ok()?))))
                .collect(),
        ),
    }
}

async fn serve(store: Arc<SlabStore>, identity: node::IdentitySecret, endpoint: String, args: Args) {
    let identity_bytes: [u8; 64] = identity;
    // On the machine's vØrk node (ADR-0022), waited for if it isn't running yet.
    libvork::set_starting(&args.store, "joining vØrk", None, now_ms());
    let api_endpoint = libvork::node_socket("VORK_API", "api.sock").unwrap_or_else(vork_api::default_endpoint);
    let wait_store = args.store.clone();
    let mut said = false;
    let (net, mut net_events) = Net::connect(&api_endpoint, move |why| {
        if !said {
            eprintln!("{why}; waiting for it");
            said = true;
        }
        libvork::set_starting(&wait_store, "waiting for the vØrk node", None, now_ms());
    })
    .await;
    let dest_hash = net.register(identity, node::NODE_NAME).await.expect("registering vork.node");
    let lib_hash = net.register(identity, node::LIBRARY_NAME).await.expect("registering vork.library");
    let keyring_hash = net.register(identity, node::KEYRING_NAME).await.expect("registering vork.keyring");
    let _ = net.announce(
        dest_hash,
        &vork_core::announce::node_app_data(args.announce_s, args.site.as_deref().map(vork_core::announce::site_tag), args.hold_limit != Some(0)),
    );
    let _ = net.subscribe();
    if let Some(site) = &args.site {
        println!("site: {site} (one copy of this node's files is kept at another site)");
    }
    // Receipts are signed with the node identity and checked against the node's
    // address, so the identity layout must be RNS's (X25519 ‖ Ed25519).
    if node_destination(&lease::identity_public(&identity_bytes)) != *dest_hash.as_bytes() {
        eprintln!("warning: node identity layout differs from RNS; receipts from this node won't verify");
    }
    let (api_tx, api_rx) = mpsc::unbounded_channel::<ApiCall>();
    let (invite_tx, invite_rx) = mpsc::unbounded_channel::<InviteCall>();
    let shared = Arc::new(Shared {
        store: store.clone(),
        identity: identity_bytes,
        hold_limit: args.hold_limit,
        pull_wake: Notify::new(),
        stamp_cost: args.stamp_cost,
        shedding: Default::default(),
        api: api_tx,
        invites: invite_tx,
    });
    // Announces from the whole network arrive here: bounded, and an announce
    // dropped when it's full is harmless (nodes announce again). An unbounded
    // queue grew without limit on a busy transport node while passes waited
    // on the network (found by the overnight soak test).
    let (heard_tx, mut heard_rx) = mpsc::channel::<(PeerId, u8, vork_core::announce::NodeAnnounce)>(4096);
    let (lib_tx, mut lib_rx) = mpsc::channel::<(PeerId, u8, u32, Option<vork_core::announce::LibraryAnnounce>)>(1024);
    let (keyring_tx, mut keyring_rx) = mpsc::channel::<(PeerId, [u8; 16])>(1024);
    libvork::set_starting(&args.store, "starting its services", None, now_ms());
    let daemon = Arc::new(new_daemon(store.clone(), net.clone(), dest_hash, &identity_bytes, &args));
    println!("attached to the vØrk node <{}> at {api_endpoint}", hex(&net.node_address()));
    // What the node passes on: announces heard, requests to our destinations,
    // its return after a restart. Answered on a thread of its own.
    let ev_daemon = daemon.clone();
    // Requests are answered by a few threads at once: a `get` reads and
    // proves dozens of chunks, and one at a time left the link idle.
    let (work_tx, work_rx) = std::sync::mpsc::channel::<Incoming>();
    let work_rx = Arc::new(Mutex::new(work_rx));
    for i in 0..SERVE_THREADS {
        let (rx, n, s) = (work_rx.clone(), net.clone(), shared.clone());
        std::thread::Builder::new()
            .name(format!("serve {i}"))
            .stack_size(16 << 20)
            .spawn(move || {
                // Named while it runs: it holds the store (through `s`), which
                // a stopping daemon closes only once it's let go.
                let _marker = busy("serving requests");
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
                loop {
                    // Ends once the daemon stops, not only when the requests do.
                    if stopping() {
                        return;
                    }
                    let next = rx.lock().unwrap().recv_timeout(Duration::from_millis(500));
                    let req = match next {
                        Ok(req) => req,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    };
                    // A request's answer waits at most this long (the node gone, it never comes).
                    // (Made inside the runtime: a timer needs one.)
                    rt.block_on(async { tokio::time::timeout(Duration::from_secs(120), async {
                        let (n, s) = (&n, &s);
                        let served = dispatch::<_, Get>(n, s, &req).await
                            || dispatch::<_, Have>(n, s, &req).await
                            || dispatch::<_, LeaseEndpoint>(n, s, &req).await
                            || dispatch::<_, ReceiptEndpoint>(n, s, &req).await
                            || dispatch::<_, ProveEndpoint>(n, s, &req).await
                            || dispatch::<_, PutEndpoint>(n, s, &req).await
                            || dispatch::<_, HeadEndpoint>(n, s, &req).await
                            || dispatch::<_, ApiEndpoint>(n, s, &req).await
                            || dispatch::<_, QueryEndpoint>(n, s, &req).await
                            || dispatch::<_, InviteEndpoint>(n, s, &req).await
                            || dispatch::<_, ReaderEndpoint>(n, s, &req).await;
                        if !served {
                            n.respond(req.token, vork_api::STATUS_NO_PATH, Vec::new());
                        }
                    }).await })
                    .unwrap_or_else(|_| eprintln!("a request took over 2 min: left unanswered"));
                }
            })
            .expect("serve thread");
    }
    std::thread::Builder::new()
        .name("network events".into())
        .stack_size(16 << 20)
        .spawn(move || {
            let _marker = busy("network events");
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            rt.block_on(async move {
                // Ends once the daemon stops (it holds the daemon, so the store).
                let mut check = tokio::time::interval(Duration::from_millis(500));
                loop {
                    let ev = tokio::select! {
                        ev = net_events.recv() => match ev {
                            Some(ev) => ev,
                            None => break,
                        },
                        _ = check.tick() => {
                            if stopping() {
                                break;
                            }
                            continue;
                        }
                    };
                    match ev {
                        NetEvent::Heard { dest, known } => {
                            let (destination, hops, app_data) = (dest, known.hops, &known.app_data[..]);
                            // Perhaps a node keeping someone's keyring (ADR-0033): a 16-byte tag.
                            if let Ok(tag) = <[u8; 16]>::try_from(app_data) {
                                let _ = keyring_tx.try_send((*destination.as_bytes(), tag));
                            }
                            match vork_core::announce::library_announce(app_data) {
                                Some((v, lib)) => {
                                    let _ = lib_tx.try_send((*destination.as_bytes(), hops, v, lib));
                                }
                                None => {
                                    let _ = heard_tx.try_send((*destination.as_bytes(), hops, vork_core::announce::node_announce(app_data)));
                                }
                            }
                        }
                        NetEvent::Incoming { token, session, nonce, requester, path, body, .. } => {
                            let _ = work_tx.send(Incoming { token, session, nonce, requester, path, body });
                        }
                        NetEvent::Reconnected => {
                            // The node restarted: sessions over it are gone; be found again.
                            println!("the vØrk node is back; destinations registered again");
                            ev_daemon.links.lock().unwrap().clear();
                            ev_daemon.lanes.lock().unwrap().clear();
                            ev_daemon.lib_wake.notify_one();
                            ev_daemon.ns_wake.notify_one();
                        }
                    }
                }
            });
        })
        .expect("network events thread");
    println!("serving {} chunks as vork.node <{}>", store.len().unwrap_or(0), daemon.node_hex);
    println!("local API at {endpoint}");
    println!("device name for keep tags and rules: {}", args.device);

    match args.hold_limit {
        Some(0) => println!("not holding data for others"),
        Some(n) => println!("holding up to {n} bytes for others"),
        None => println!("holding data for others up to the store limit"),
    }
    if args.hold_limit != Some(0) {
        if let Ok(lim) = store.limits() {
            if lim.room() == 0 {
                const G: f64 = (1u64 << 30) as f64;
                println!(
                    "offering no room to others: the volume has {:.1} GiB free, under the free-space reserve of {:.1} GiB (min_free)",
                    lim.disk_available as f64 / G,
                    lim.reserve as f64 / G
                );
            }
        }
    }

    if daemon.store.diag_commits() {
        let diag = daemon.clone();
        worker("commit counts", async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let counts = diag.store.take_commit_counts();
                let total: u64 = counts.iter().map(|c| c.1).sum();
                let top: Vec<String> = counts.iter().take(12).map(|(at, n)| format!("{n} {at}")).collect();
                println!("diag: {total} write transaction(s) in 60 s: {}", top.join(", "));
            }
        });
    }
    worker("default libraries", join_defaults(daemon.clone(), args.default_libraries.clone()));
    worker("holders", holders_keeper(daemon.clone()));
    worker("views sweep", {
        let d = daemon.clone();
        async move {
            loop {
                tokio::time::sleep(views::SWEEP_EVERY).await;
                d.views.sweep(views::IDLE_LIMIT);
            }
        }
    });

    // Public libraries heard announced (ADR-0029): the latest of each, the
    // oldest dropped beyond HEARD_LIBS_MAX.
    let listener = daemon.clone();
    worker("heard libraries", async move {
        let mut last_saved: Option<Instant> = None;
        while let Some((from, hops, v, lib)) = lib_rx.recv().await {
            if from == *lib_hash.as_bytes() {
                continue;
            }
            // The announcing node's vork.node address (its identity's other
            // destination): where joining asks first.
            // The announce says (`node`); else from the announcing identity.
            let Some(dest) = parse_destination(&hex(&from)) else { continue };
            let node = match lib.as_ref().and_then(|l| l.node) {
                Some(n) => n,
                None => match listener.transport.net.destination_identity(dest).await {
                    Some(id) => node_destination(&id),
                    None => from,
                },
            };
            let key = match &lib {
                Some(l) => [l.writer, l.read_key].concat(),
                None => [node.as_slice(), &v.to_be_bytes()].concat(),
            };
            let mut heard = listener.heard_libs.lock().unwrap();
            let new = !heard.contains_key(&key);
            if let (true, Some(l)) = (new, &lib) {
                println!("library heard: \"{}\" from <{}>, {hops} hop(s) away", l.name, hex(&node));
            }
            // Heard again as it was (relays repeat announces): only the time
            // changes, saved now and then (quiet::HEARD_SAVE_EVERY).
            let changed = heard.get(&key).is_none_or(|o| o.lib != lib || o.v != v || o.node != node || o.hops != hops);
            heard.insert(key, HeardLib { lib, v, node, hops, heard_ms: now_ms() });
            if heard.len() > HEARD_LIBS_MAX {
                if let Some(oldest) = heard.iter().min_by_key(|(_, h)| h.heard_ms).map(|(k, _)| k.clone()) {
                    heard.remove(&oldest);
                }
            }
            if quiet::heard_save_due(changed, last_saved, Instant::now()) {
                save_heard(&listener.store.root().join("heard"), &heard);
                last_saved = Some(Instant::now());
            }
        }
    });
    // This node's announced libraries, all on the one `vork.library`
    // destination. Reticulum lets a destination announce about once an hour
    // (Prns's default_ar_target, 3600 s; past a grace of 5, relays ignore it
    // for a while), so they go in turn: one library per announce interval,
    // the one announced longest ago first. A library newly announced, or
    // renamed, goes out at once. Listeners keep what they heard for a week.
    // (All of them every interval, 15 s apart, got every node's library
    // announces blocked, 2026-11-17.)
    let lib_announcer = daemon.clone();
    let lib_handle = net.clone();
    let lib_every = Duration::from_secs(args.announce_s.max(60) as u64);
    worker("library announces", async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        // What each library's last announce said (name, about), and when.
        let mut sent: HashMap<String, ((String, String), Instant)> = HashMap::new();
        let mut first = true;
        let mut last: Option<Instant> = None;
        loop {
            let list = announced_libraries(&lib_announcer.store);
            sent.retain(|ns, _| list.iter().any(|(n, _, _)| n == ns));
            // New or changed since start: at once (the libraries there at
            // start go in turn, not all at once).
            let mut due: Vec<(String, String, String)> = if first {
                Vec::new()
            } else {
                list.iter().filter(|(ns, name, about)| sent.get(ns).is_none_or(|(said, _)| said.0 != *name || said.1 != *about)).cloned().collect()
            };
            first = false;
            if due.is_empty() && last.is_none_or(|t| t.elapsed() >= lib_every) {
                if let Some(next) = list.iter().min_by_key(|(ns, _, _)| sent.get(ns).map(|(_, at)| *at)) {
                    due.push(next.clone());
                }
            }
            for (ns, name, about) in due {
                // Counted as its turn even if it fails, so one library that
                // can't be announced doesn't hold up the others.
                sent.insert(ns.clone(), ((name.clone(), about.clone()), Instant::now()));
                last = Some(Instant::now());
                let d = lib_announcer.clone();
                let made = tokio::task::spawn_blocking(move || library_announce_now(&d, &ns, &name, &about).map(|l| (ns, l))).await;
                let (ns, lib) = match made {
                    Ok(Ok(x)) => x,
                    Ok(Err(e)) => {
                        eprintln!("announce: {e}");
                        continue;
                    }
                    Err(_) => continue,
                };
                let data = vork_core::announce::library_app_data(&lib);
                if data.len() > 512 {
                    eprintln!("announce {ns}: {} bytes don't fit an announce", data.len());
                    continue;
                }
                if lib_handle.announce(lib_hash, &data).is_err() {
                    return;
                }
                println!("announced library {ns} as \"{}\" ({} bytes)", lib.name, data.len());
                // Spaced, so transport nodes' burst limits don't drop them.
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
            let wait = last.map_or(lib_every, |t| lib_every.saturating_sub(t.elapsed())).max(Duration::from_secs(1));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = lib_announcer.lib_wake.notified() => {}
            }
        }
    });
    tokio::spawn(local_api(endpoint, daemon.clone(), false, Some(args.store.clone())));
    tokio::spawn(local_api(libvork::app_endpoint(&args.store), daemon.clone(), true, None));
    if let Some(p) = &args.app_socket {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        tokio::spawn(local_api(p.to_string_lossy().into_owned(), daemon.clone(), true, None));
    }
    worker("remote API", api_server(daemon.clone(), net.clone(), api_rx));
    worker("invitations", invite_server(daemon.clone(), net.clone(), invite_rx));
    worker("lease puller", lease_puller(daemon.clone(), shared.clone()));
    worker("lease upkeep", lease_upkeep(daemon.clone()));
    worker("follower", follower(daemon.clone()));
    worker("library sync", ns_sync(daemon.clone()));
    worker("shares", share_keeper(daemon.clone()));
    worker("leaver", leaver(daemon.clone()));
    undelete_unmarked(&daemon);
    worker("own devices", own_devices(daemon.clone()));
    worker("crash reports", crash_reports(daemon.clone(), args.crash_library.clone()));
    #[cfg(target_os = "haiku")]
    worker("mounts", haiku_mounts::keeper(daemon.clone(), args.store.clone()));
    // The user's own store only (no --store: a test node's isn't anyone's
    // files), or wherever --mounts says (a NAS's container).
    #[cfg(target_os = "linux")]
    if !args.no_mounts && (args.mounts.is_some() || !args.store_given) {
        worker("mounts", linux_mounts::keeper(daemon.clone(), args.store.clone(), args.mounts.clone()));
    }
    watchdog(daemon.clone());
    if daemon.keyring.is_some() {
        let keeper = daemon.clone();
        worker("keyring", async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tick.tick().await;
                save_keyring(&keeper);
            }
        });
    }
    let redeemer = daemon.clone();
    worker("invitation redeemer", async move {
        // Invitations whose creator's node wasn't reachable (ADR-0020), and
        // deleted libraries whose grace is over (ADR-0034).
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            redeem_pending(&redeemer).await;
            leave_deleted(&redeemer);
        }
    });
    let watcher = daemon.clone();
    worker("storage nodes heard", async move {
        // Every vØrk storage node is a storage node (ADR-0014), recognised by its
        // identity (older nodes' app data says only `vork-storage/v0`); the app
        // data, when it says, gives how often it announces.
        let mut not_vork = std::collections::HashSet::new();
        while let Some((peer, hops, said)) = heard_rx.recv().await {
            let every = said.announce_s;
            watcher.heard(&peer);
            if watcher.announced.lock().unwrap().insert(peer) {
                watcher.announced_wake.notify_one();
            }
            if peer == watcher.node_id || not_vork.contains(&peer) {
                continue;
            }
            match said.room_bytes() {
                Some(room) => watcher.offers.lock().unwrap().insert(peer, room),
                None => watcher.offers.lock().unwrap().remove(&peer),
            };
            if not_vork.len() > 100_000 {
                not_vork.clear(); // a very large network: forget and re-learn
            }
            let dest = parse_destination(&hex(&peer)).expect("destination hash");
            match watcher.transport.net.destination_identity(dest).await {
                // It holds nothing for others: not a candidate, and one it was is set aside.
                Some(id) if node_destination(&id) == peer && said.holds_nothing => {
                    if watcher.store.storage_nodes().map(|n| n.iter().any(|n| n.peer == peer && n.avoid_until_ms < now_ms())).unwrap_or(false) {
                        let _ = watcher.store.avoid_storage_node(&peer, now_ms() + FORGET_SILENT_MS);
                    }
                }
                Some(id) if node_destination(&id) == peer => {
                    let known = watcher.store.storage_nodes().map(|n| n.iter().any(|n| n.peer == peer)).unwrap_or(true);
                    if watcher.store.heard_storage_node(&peer, hops, every, said.site, now_ms()).is_ok() && !known {
                        let every = every.map_or("an older node: interval unsaid".to_string(), |s| format!("announces every {s} s"));
                        println!("storage node <{}> heard, {hops} hop(s) away ({every})", hex(&peer));
                        watcher.upkeep_wake.notify_one();
                    }
                }
                Some(_) => {
                    not_vork.insert(peer);
                }
                None => {}
            }
        }
    });
    if args.spare {
        worker("spare", spare_filler(daemon.clone()));
    }
    worker("seeker", seeker(daemon.clone()));

    // Keep within the disk budget even when other programs fill the volume (ADR-0012).
    let budget_store = store.clone();
    worker("disk budget", async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            let s = budget_store.clone();
            match tokio::task::spawn_blocking(move || s.enforce()).await {
                Ok(Ok(freed)) if freed > 0 => println!("disk budget: evicted {freed} bytes of cache/spare"),
                Ok(Err(e)) => eprintln!("disk budget: {e}"),
                _ => {}
            }
        }
    });


    let keyring_announcer = net.clone();
    let keyring_daemon = daemon.clone();
    let keyring_every = args.announce_s;
    worker("keyring announces", async move {
        // A node keeping the user's keyring says so, in a tag only the
        // recovery words can check (ADR-0033); one that doesn't keep it is silent.
        // First half a minute in (the keyring read by then), then every interval.
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(keyring_every as u64));
        loop {
            tick.tick().await;
            let Some(locator) = keyring_locator(&keyring_daemon) else { continue };
            let tag = locator.tag(&keyring_daemon.node_id);
            if keyring_announcer.announce(keyring_hash, &tag).is_err() {
                return;
            }
        }
    });
    worker("keyring", keyring_keeper(daemon.clone()));
    let keyring_listener = daemon.clone();
    worker("keyring announces heard", async move {
        while let Some((dest, tag)) = keyring_rx.recv().await {
            let mut heard = keyring_listener.keyring_heard.lock().unwrap();
            if heard.len() > 4096 {
                heard.clear();
            }
            heard.insert(dest, tag);
        }
    });

    let announcer = net.clone();
    let announce_every = args.announce_s;
    let announce_site = args.site.as_deref().map(vork_core::announce::site_tag);
    let holds = args.hold_limit != Some(0);
    let offering = shared.clone();
    worker("node announces", async move {
        // Once at start (the first tick is immediate), then a little over
        // hourly (DEFAULT_ANNOUNCE_S: Reticulum's announce limit; announces
        // travel the whole network, LoRa links included). Each says
        // how much more this node can hold for others now (its offer, ADR-0014).
        let mut tick = tokio::time::interval(Duration::from_secs(announce_every as u64));
        loop {
            tick.tick().await;
            let room = holds.then(|| offering.room_for_others());
            let data = vork_core::announce::node_app_data_with_room(announce_every, announce_site, holds, room);
            if announcer.announce(dest_hash, &data).is_err() {
                return;
            }
        }
    });

    std::future::pending::<()>().await;
}

#[cfg(not(windows))]
/// `started`: the store whose starting step is cleared once this answers.
async fn local_api(endpoint: String, daemon: Arc<Daemon>, apps: bool, started: Option<PathBuf>) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(&endpoint); // stale socket from a previous run
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap_or_else(|e| panic!("bind {endpoint}: {e}"));
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).expect("socket permissions");
    if let Some(store) = started {
        libvork::clear_starting(&store);
    }
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                // On the app socket: which program connected (its token is pinned to it).
                let exe = apps.then(|| {
                    stream
                        .peer_cred()
                        .ok()
                        .and_then(|c| c.pid())
                        .and_then(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok())
                        .map(|p| p.to_string_lossy().into_owned())
                });
                // Read with recvmsg, so descriptors sent with PutFd arrive.
                let stream = libvork::fdpass::FdStream::new(stream);
                let fds = Some(stream.fds.clone());
                worker("local API request", connection(stream, daemon.clone(), exe, fds, None));
            }
            Err(e) => eprintln!("local API accept: {e}"),
        }
    }
}

#[cfg(windows)]
/// `started`: the store whose starting step is cleared once this answers.
async fn local_api(endpoint: String, daemon: Arc<Daemon>, apps: bool, started: Option<PathBuf>) {
    use tokio::net::windows::named_pipe::ServerOptions;
    // first_pipe_instance: fail if another daemon already owns this store's pipe.
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)
        .unwrap_or_else(|e| panic!("create {endpoint}: {e} (is another vorkd running on this store?)"));
    if let Some(store) = started {
        libvork::clear_starting(&store);
    }
    loop {
        if let Err(e) = server.connect().await {
            eprintln!("local API connect: {e}");
            continue;
        }
        let connected = server;
        server = ServerOptions::new().create(&endpoint).expect("next pipe instance");
        // Who is on the other end: the process a PutHandle's handle is taken from.
        let client_pid = {
            use std::os::windows::io::AsRawHandle;
            let mut pid = 0u32;
            // SAFETY: a connected pipe instance's handle and an out-parameter.
            let ok = unsafe { windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(connected.as_raw_handle(), &mut pid) };
            (ok != 0 && pid != 0).then_some(pid)
        };
        let handles = (!apps).then_some(client_pid).flatten();
        worker("local API request", connection(connected, daemon.clone(), apps.then_some(None), None, handles));
    }
}

/// What an application may do on the app socket (ADR-0004).
struct AppScope {
    name: String,
    namespaces: Vec<String>,
    write: bool,
    /// The app's limits on attribute keys (an app with `keys` set).
    app: vork_store::App,
}

/// A local API connection. `app`: `None` for the owner's socket (everything
/// allowed); `Some(exe)` for the app socket, where the first message must be
/// `Hello` with a token, and every request is checked against its scope.
/// Descriptors received on a connection (Unix sockets; none on Windows pipes).
type FdQueue = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<std::fs::File>>>;

async fn connection(mut stream: impl AsyncRead + AsyncWrite + Unpin, daemon: Arc<Daemon>, app: Option<Option<String>>, fds: Option<FdQueue>, client_pid: Option<u32>) {
    let _ = client_pid; // Windows: where PutHandle's handle comes from
    let mut scope: Option<AppScope> = None;
    loop {
        let req: Envelope<Request> = match read_frame(&mut stream).await {
            Ok(Some(req)) => req,
            Ok(None) => return,
            Err(e) => {
                if !client_left(&e) {
                    eprintln!("local API read: {e}");
                }
                return;
            }
        };
        let msg = match (&app, &scope) {
            (None, _) => match req.msg {
                Request::PutFd { public, compress, publish, record } => {
                    let file = fds.as_ref().and_then(|q| q.lock().unwrap().pop_front());
                    match file {
                        Some(f) => put_file(&daemon, f, public, compress, publish, record).await,
                        None => Err("PutFd came without a descriptor".into()),
                    }
                    .unwrap_or_else(|message| Response::Error { message })
                }
                Request::PutHandle { handle, public, compress, publish, record } => match client_handle(client_pid, handle) {
                    Ok(f) => put_file(&daemon, f, public, compress, publish, record).await,
                    Err(e) => Err(e),
                }
                .unwrap_or_else(|message| Response::Error { message }),
                other => handle(&daemon, other).await.unwrap_or_else(|message| Response::Error { message }),
            },
            (Some(exe), None) => match hello(&daemon, req.msg, exe.as_deref()) {
                Ok(s) => {
                    scope = Some(s);
                    Response::Done
                }
                Err(message) => {
                    let _ = write_frame(&mut stream, &Envelope { v: PROTOCOL_VERSION, id: req.id, msg: Response::Error { message } }).await;
                    return; // no second try on one connection
                }
            },
            (Some(_), Some(s)) => match authorize(&daemon, s, &req.msg) {
                Ok(()) => {
                    let names_only = matches!(req.msg, Request::Namespaces);
                    match handle(&daemon, req.msg).await {
                        // An app sees only its own libraries.
                        Ok(Response::Names { names }) if names_only => {
                            Response::Names { names: names.into_iter().filter(|n| s.namespaces.contains(n)).collect() }
                        }
                        Ok(r) => r,
                        Err(message) => Response::Error { message },
                    }
                }
                Err(message) => Response::Error { message },
            },
        };
        if let Err(e) = write_frame(&mut stream, &Envelope { v: PROTOCOL_VERSION, id: req.id, msg }).await {
            if !client_left(&e) {
                eprintln!("local API write: {e}");
            }
            return;
        }
    }
}

/// A write session's commit, shared by its repeats: when, which library
/// (for an app's scope), and its result once done.
struct PendingCommit {
    at: Instant,
    ns: Option<String>,
    result: Arc<tokio::sync::OnceCell<Result<Vec<RecordView>, String>>>,
}

/// Checks an app's token (the first message on the app socket). On Linux a
/// token is pinned to the executable that first uses it; another program
/// presenting it later is refused.
fn hello(d: &Daemon, req: Request, exe: Option<&str>) -> Result<AppScope, String> {
    let Request::Hello { token } = req else { return Err("the app socket needs Hello with a token first".into()) };
    let hash: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(token.as_bytes()).into();
    let mut app = d
        .store
        .apps()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|a| a.token_hash == hash)
        .ok_or("unknown app token")?;
    match (&app.exe, exe) {
        (Some(pinned), Some(now)) if pinned != now => {
            return Err(format!("this token belongs to {pinned}, not {now}"));
        }
        (None, Some(now)) => {
            app.exe = Some(now.to_string());
            d.store.put_app(&app).map_err(|e| e.to_string())?;
        }
        _ => {}
    }
    Ok(AppScope { name: app.name.clone(), namespaces: app.namespaces.clone(), write: app.write, app })
}

/// Whether an app may make this request: reads in its libraries, writes
/// there if it may write, nothing else (no grants, keys, files or placement).
fn authorize(d: &Daemon, s: &AppScope, req: &Request) -> Result<(), String> {
    // A session being committed (a repeat of its commit) is in `commits`.
    let session_ns = |session: u64| {
        d.sessions.lock().unwrap().get(&session).map(|x| x.ns.clone()).or_else(|| d.commits.lock().unwrap().get(&session).and_then(|c| c.ns.clone()))
    };
    authorize_in(&d.views, &session_ns, s, req)
}

/// [`authorize`] given what it looks up: the open views, and each write
/// session's library.
fn authorize_in(views: &views::Views, session_ns: &dyn Fn(u64) -> Option<String>, s: &AppScope, req: &Request) -> Result<(), String> {
    let deny = |what: &str| Err(format!("app {} may not {what}", s.name));
    let ns_ok = |ns: &str| s.namespaces.iter().any(|n| n == ns);
    let read = |ns: &str| if ns_ok(ns) { Ok(()) } else { deny(&format!("use library {ns}")) };
    let write = |ns: &str| {
        if !s.write {
            deny("write")
        } else {
            read(ns)
        }
    };
    // Its key limit (ADR-0023): every key it sets or unsets, content, deleting
    // and new records each named.
    let keys_ok = |attrs: &[(String, AttrValue)], unset: &[String], content: bool| {
        let bad = attrs
            .iter()
            .map(|(k, _)| k.as_str())
            .chain(unset.iter().map(String::as_str))
            .chain(content.then_some(ops::CONTENT_KEY))
            .find(|k| !s.app.may_write_key(k));
        match bad {
            Some(k) => deny(&format!("write {k}")),
            None => Ok(()),
        }
    };
    let create_ok = || if s.app.may_write_key("@create") { Ok(()) } else { deny("create records") };
    let delete_ok = || if s.app.may_write_key(ops::DELETE_KEY) { Ok(()) } else { deny("delete records") };
    match req {
        Request::RecordCreate { ns, attrs, data } => write(ns).and_then(|_| create_ok()).and_then(|_| keys_ok(attrs, &[], data.is_some())),
        Request::RecordSet { ns, attrs, unset, data, .. } => write(ns).and_then(|_| keys_ok(attrs, unset, data.is_some())),
        Request::RecordDelete { ns, .. } => write(ns).and_then(|_| delete_ok()),
        // Storing content not yet in a record (a thumbnail, ADR-0026): an app
        // that may write content.
        Request::Put { .. } if s.write && s.app.may_write_key(ops::CONTENT_KEY) => Ok(()),
        Request::WriteBegin { ns, .. } => write(ns).and_then(|_| keys_ok(&[], &[], true)),
        Request::Transaction { ns, steps } => {
            write(ns)?;
            for step in steps {
                match step {
                    TxStep::Create { attrs, data } => create_ok().and_then(|_| keys_ok(attrs, &[], data.is_some()))?,
                    TxStep::Set { attrs, unset, data, blocks, .. } => keys_ok(attrs, unset, data.is_some() || blocks.is_some())?,
                    TxStep::Delete { .. } => delete_ok()?,
                }
            }
            Ok(())
        }
        Request::Ping | Request::Namespaces | Request::HeardLibraries => Ok(()),
        // An app's crash (ADR-0036): kept, to go where its owner reads them.
        Request::CrashReport { .. } => Ok(()),
        Request::RecordGet { ns, .. }
        | Request::Query { ns, .. }
        | Request::SearchQuery { ns, .. }
        | Request::RecordHistory { ns, .. }
        | Request::NsInfo { ns }
        | Request::Watch { ns, .. }
        | Request::Changes { ns, .. }
        | Request::LiveQuery { ns, .. } => read(ns),
        Request::ReadRange { ns: Some(ns), .. } => read(ns),
        // Views (ADR-0041): read rights on every library they cover, checked
        // again on each call that names an open view by its id.
        Request::ViewOpen { libraries, .. } | Request::GroupOpen { libraries, .. } => libraries.iter().try_for_each(|ns| read(ns)),
        Request::ViewRead { view, .. }
        | Request::ViewWait { view, .. }
        | Request::ViewClose { view }
        | Request::GroupRead { view, .. }
        | Request::GroupWait { view, .. }
        | Request::GroupClose { view } => match views.libraries(*view) {
            Some(libs) => libs.iter().try_for_each(|ns| read(ns)),
            None => Err("no such view".into()),
        },
        Request::WriteAt { session, .. }
        | Request::WriteRead { session, .. }
        | Request::WriteTruncate { session, .. }
        | Request::WriteCommit { session, .. }
        | Request::WriteAbort { session } => match session_ns(*session) {
            Some(ns) => write(&ns),
            None => Err("no such write session".into()),
        },
        _ => deny("make this request"),
    }
}

/// The most a range read over a Link returns in one answer.
const REMOTE_MAX_RANGE: u64 = 1 << 20;
/// The longest a watch over a Link waits (below the requester's 60 s timeout).
const REMOTE_MAX_WATCH_MS: u64 = 45_000;

/// Answers local API requests from own devices over Links (ADR-0019).
async fn api_server(d: Arc<Daemon>, handle: Net, mut calls: mpsc::UnboundedReceiver<ApiCall>) {
    while let Some(call) = calls.recv().await {
        let d = d.clone();
        let handle = handle.clone();
        worker("remote request", async move {
            let resp = remote_call(&d, call.requester, &call.body).await.unwrap_or_else(|message| Response::Error { message });
            let bytes = rmp_serde::to_vec_named(&resp).unwrap_or_default();
            handle.respond(call.token.token, vork_api::STATUS_OK, bytes);
        });
    }
}

/// Answers invitation redemptions (ADR-0020).
async fn invite_server(d: Arc<Daemon>, handle: Net, mut calls: mpsc::UnboundedReceiver<InviteCall>) {
    while let Some(call) = calls.recv().await {
        let d = d.clone();
        let handle = handle.clone();
        worker("invitation", async move {
            let out = match redeem_here(&d, &call.link_id, &call.body).await {
                Ok(msg) => [&[0u8][..], msg.as_bytes()].concat(),
                Err(e) => {
                    eprintln!("invitation: refused: {e}");
                    [&[1u8][..], e.as_bytes()].concat()
                }
            };
            handle.respond(call.token.token, vork_api::STATUS_OK, out);
        });
    }
}

/// Redeems one of this node's invitations: pending, unexpired, the proof
/// good for this Link; then the grant is written and the invitation spent.
async fn redeem_here(d: &Daemon, link_id: &[u8], body: &[u8]) -> Result<String, String> {
    let invite::Redemption { id, writer, node, proof } = invite::parse_redeem(body).ok_or("malformed redemption")?;
    let made = d.store.invite(&id).map_err(|e| e.to_string())?.ok_or("no such invitation here")?;
    let inv = &made.invitation;
    if !invite::verify(&inv.secret, link_id, &writer, &node, &proof) {
        return Err("the proof doesn't match".into());
    }
    if made.spent {
        return Err("this invitation was used already".into());
    }
    if inv.expires < now_ms() {
        return Err("this invitation has expired".into());
    }
    // Spent before the grant, so two redemptions at once can't both win.
    d.store.put_invite(&MadeInvite { spent: true, ..made.clone() }).map_err(|e| e.to_string())?;
    // A reader is a member without rights: known, and given the read key
    // when it rotates.
    let rights = match (inv.write, inv.grant) {
        (true, true) => vec![Right::Write, Right::Grant],
        (true, false) => vec![Right::Write],
        _ => vec![],
    };
    let limits = vork_core::ops::Limits { keys: (!inv.keys.is_empty()).then(|| inv.keys.iter().cloned().collect()), until: inv.until };
    let op = if limits.is_none() { Op::Grant(writer, rights) } else { Op::GrantLimited(writer, rights, limits) };
    if let Err(e) = write_ops(d, &made.ns, vec![op]).await {
        d.store.put_invite(&made).map_err(|e| e.to_string())?;
        return Err(e);
    }
    d.store.add_ns_peers(&made.ns, &[node]).map_err(|e| e.to_string())?;
    d.ns_wake.notify_one();
    eprintln!("invitation to {}: granted to writer {}… (node <{}>)", made.ns, &hex(&writer)[..12], hex(&node));
    Ok(format!("granted: you may write to {}", made.ns))
}

/// Redeems an invitation this node was given, with its creator's node over
/// a Link. Done: the invitation is forgotten; refused for good (used,
/// expired, unknown): too; unreachable: kept for the next sync.
async fn redeem_there(d: &Daemon, ns: &str, inv: &Invitation) -> Result<String, String> {
    let writer = own_writer(d, ns)?;
    let node: [u8; 16] = parse_peers(std::slice::from_ref(&d.node_hex))?[0];
    let link = d.link_to(&inv.node).await?;
    let body = invite::redeem_request(&inv.secret, link.as_bytes(), &writer, &node);
    let answer = match d.ask(link, INVITE_ENDPOINT, body).await {
        Ok(a) => a,
        Err(e) => {
            d.drop_link(&inv.node);
            return Err(e);
        }
    };
    let message = String::from_utf8_lossy(answer.get(1..).unwrap_or_default()).into_owned();
    d.store.remove_redeem(ns).map_err(|e| e.to_string())?;
    match answer.first() {
        Some(0) => {
            d.ns_wake.notify_one();
            Ok(message)
        }
        _ => Err(format!("the invitation was refused: {message}")),
    }
}

/// Retries the invitations this node still has to redeem (their creators
/// were unreachable), forgetting expired ones.
async fn redeem_pending(d: &Daemon) {
    for (ns, inv) in d.store.redeems().unwrap_or_default() {
        if inv.expires < now_ms() {
            eprintln!("invitation to {ns}: expired before its creator's node could be reached");
            let _ = d.store.remove_redeem(&ns);
            continue;
        }
        match redeem_there(d, &ns, &inv).await {
            Ok(m) => eprintln!("invitation to {ns}: {m}"),
            Err(e) => eprintln!("invitation to {ns}: {e}"),
        }
    }
}

/// One request from another node: it must have identified as one of this
/// user's devices, and the request must fit that device's scope.
async fn remote_call(d: &Daemon, requester: Option<[u8; 16]>, body: &[u8]) -> Result<Response, String> {
    let who = requester.ok_or("identify first: only this user's own nodes may ask")?;
    let node = node_destination_of(&who);
    let app = d
        .store
        .apps()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|a| a.device == Some(node))
        .ok_or_else(|| format!("node <{}> isn't one of this node's devices (vork app add NAME --ns NS --device ADDRESS)", hex(&node)))?;
    let req: Request = rmp_serde::from_slice(body).map_err(|e| format!("bad request: {e}"))?;
    let scope = AppScope { name: app.name.clone(), namespaces: app.namespaces.clone(), write: app.write, app };
    authorize(d, &scope, &req)?;
    let req = match req {
        Request::ReadRange { len, .. } if len > REMOTE_MAX_RANGE => {
            return Err(format!("over a Link, read at most {REMOTE_MAX_RANGE} bytes at a time"));
        }
        Request::Watch { ns, since, timeout_ms } => Request::Watch { ns, since, timeout_ms: timeout_ms.min(REMOTE_MAX_WATCH_MS) },
        Request::LiveQuery { ns, terms, since, timeout_ms } => Request::LiveQuery { ns, terms, since, timeout_ms: timeout_ms.min(REMOTE_MAX_WATCH_MS) },
        Request::ViewWait { view, version, window, timeout_ms } => Request::ViewWait { view, version, window, timeout_ms: timeout_ms.min(REMOTE_MAX_WATCH_MS) },
        Request::GroupWait { view, version, window, timeout_ms } => Request::GroupWait { view, version, window, timeout_ms: timeout_ms.min(REMOTE_MAX_WATCH_MS) },
        r => r,
    };
    let names_only = matches!(req, Request::Namespaces);
    match Box::pin(handle(d, req)).await? {
        Response::Names { names } if names_only => Ok(Response::Names { names: names.into_iter().filter(|n| scope.namespaces.contains(n)).collect() }),
        r => Ok(r),
    }
}

/// Sends `req` to own node `peer` over a Link, identifying this node first.
async fn remote_request(d: &Daemon, peer: &PeerId, req: &Request) -> Result<Response, String> {
    let body = rmp_serde::to_vec_named(req).map_err(|e| e.to_string())?;
    // A watch is a long poll: the answer may come only when it ends, later
    // than the link's default response timeout.
    let watch = match req {
        Request::Watch { timeout_ms, .. }
        | Request::LiveQuery { timeout_ms, .. }
        | Request::ViewWait { timeout_ms, .. }
        | Request::GroupWait { timeout_ms, .. } => {
            Some(Duration::from_millis((*timeout_ms).min(REMOTE_MAX_WATCH_MS)) + Duration::from_secs(15))
        }
        _ => None,
    };
    for attempt in 0..2 {
        let link = d.link_to(peer).await?;
        if !d.identified.lock().unwrap().contains(&link) {
            d.transport.identify(link, d.identity_hash).await?;
            d.identified.lock().unwrap().insert(link);
        }
        let answer = match watch {
            Some(wait) => d.transport.request_waiting(link, API_ENDPOINT, body.clone(), wait).await,
            None => d.ask(link, API_ENDPOINT, body.clone()).await,
        };
        match answer {
            Ok(bytes) => return rmp_serde::from_slice(&bytes).map_err(|e| format!("bad answer from <{}>: {e}", hex(peer))),
            // A cached link may have gone stale: once more on a new one.
            Err(e) if attempt == 0 => {
                eprintln!("remote <{}>: {e}; retrying on a new link", hex(peer));
                d.drop_link(peer);
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Runs view work (store reads, a view's lock) on a blocking thread.
async fn views_blocking(
    d: &Daemon,
    work: impl FnOnce(&views::Views, &SlabStore) -> Result<Response, String> + Send + 'static,
) -> Result<Response, String> {
    let (v, st) = (d.views.clone(), d.store.clone());
    tokio::task::spawn_blocking(move || work(&v, &st)).await.map_err(|e| format!("view work failed: {e}"))?
}

/// Runs long store work (a rebuild, a verification) from an async request
/// without holding up the runtime's other tasks: on a multi-threaded
/// runtime the worker hands them on first (`block_in_place`; `handle` has
/// the daemon only borrowed, so `spawn_blocking` can't take it). A
/// current-thread runtime (a remote request's own serving thread) runs it
/// as it is.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

async fn handle(d: &Daemon, req: Request) -> Result<Response, String> {
    match req {
        Request::Hello { .. } => Ok(Response::Done), // the owner needs no token

        // Live views (ADR-0041). An app's rights were checked by `authorize`;
        // store work runs off the runtime, under the view's own lock.
        Request::ViewOpen { .. } | Request::GroupOpen { .. } => views_blocking(d, move |v, st| v.open(st, req, &|_| true)).await,
        Request::ViewRead { view, window } => views_blocking(d, move |v, st| v.read(st, view, window, false, &|_| true)).await,
        Request::GroupRead { view, window } => views_blocking(d, move |v, st| v.read(st, view, window, true, &|_| true)).await,
        Request::ViewWait { view, version, window, timeout_ms } => {
            d.views.wait(&d.store, &d.changed, view, version, window, false, Duration::from_millis(timeout_ms.min(600_000)), &|_| true).await
        }
        Request::GroupWait { view, version, window, timeout_ms } => {
            d.views.wait(&d.store, &d.changed, view, version, window, true, Duration::from_millis(timeout_ms.min(600_000)), &|_| true).await
        }
        Request::ViewClose { view } | Request::GroupClose { view } => {
            views_blocking(d, move |v, _| v.close(view, &|_| true).map(|_| Response::Done)).await
        }

        Request::AppAdd { name, namespaces, write, device, keys } => {
            if name.is_empty() || namespaces.is_empty() {
                return Err("an app needs a name and at least one library".into());
            }
            let device = match device {
                Some(addr) => Some(
                    *parse_destination(&addr).ok_or_else(|| format!("{addr} isn't a node address (vork ping shows it)"))?.as_bytes(),
                ),
                None => None,
            };
            // A device gets no token: its hash is of a token never issued.
            let mut raw = [0u8; 32];
            getrandom::fill(&mut raw).expect("OS entropy");
            let token = format!("rta_{}", hex(&raw));
            let token_hash: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(token.as_bytes()).into();
            d.store
                .put_app(&vork_store::App { name, token_hash, namespaces, write, exe: None, device, keys })
                .map_err(|e| e.to_string())?;
            Ok(if device.is_some() { Response::Done } else { Response::AppToken { token } })
        }

        Request::NsSearch { ns } => {
            writable(&ns)?;
            match publish_index(d, &ns, true).await? {
                Some(address) => Ok(Response::Channel { address }),
                None => Err(format!(
                    "{ns} declares no searchable keys: add a record type={} keys=KEY[,KEY] (prefix:* for a family)",
                    index::SETTINGS_TYPE
                )),
            }
        }

        Request::SearchQuery { ns, node, terms } => search_query(d, &ns, &node, &terms).await,

        Request::Remote { node, req } => {
            if matches!(*req, Request::Remote { .. }) {
                return Err("one hop only".into());
            }
            let peer = *parse_destination(&node).ok_or_else(|| format!("{node} isn't a node address"))?.as_bytes();
            remote_request(d, &peer, &req).await
        }

        Request::StorageNodes => Ok(Response::StorageNodes {
            nodes: d
                .store
                .storage_nodes()
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|n| {
                    let q = d.store.link_quality(&n.peer).unwrap_or_default();
                    let s = d.store.holder_stats(&n.peer).unwrap_or_default();
                    libvork::StorageNodeInfo {
                        node: hex(&n.peer),
                        hops: n.hops,
                        last_heard_ms: n.last_heard_ms,
                        announce_s: n.announce_s,
                        avoid_until_ms: n.avoid_until_ms,
                        rtt_ms: q.rtt_ms,
                        rate_bps: q.rate_bps,
                        slow: q.rtt_ms > 0 && q.slow(),
                        same_site: d.site.is_some() && n.site == d.site,
                        ok: s.ok,
                        fail: s.fail,
                        room: d.offers.lock().unwrap().get(&n.peer).copied(),
                    }
                })
                .collect(),
        }),

        Request::AppList => Ok(Response::Apps {
            apps: d
                .store
                .apps()
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|a| AppInfo { name: a.name, namespaces: a.namespaces, write: a.write, exe: a.exe, device: a.device.map(|d| hex(&d)), keys: a.keys })
                .collect(),
        }),

        Request::AppRemove { name } => {
            if d.store.remove_app(&name).map_err(|e| e.to_string())? {
                Ok(Response::Done)
            } else {
                Err(format!("no app {name}"))
            }
        }

        Request::Stop => {
            STOP.notify_one();
            Ok(Response::Done)
        }

        Request::NsPaths { ns } => {
            let view = ns_view_now(d, &ns)?;
            let writers: HashMap<String, String> = view.nodes.iter().map(|(w, n)| (n.clone(), w.clone())).collect();
            let mut peers: Vec<PeerId> = d.store.ns_peers(&ns).map_err(|e| e.to_string())?;
            for n in writers.keys() {
                if let Some(p) = parse_destination(n).map(|d| *d.as_bytes()) {
                    if !peers.contains(&p) {
                        peers.push(p);
                    }
                }
            }
            peers.retain(|p| *p != d.node_id);
            let heard: HashMap<PeerId, u64> = d.store.storage_nodes().map_err(|e| e.to_string())?.into_iter().map(|n| (n.peer, n.last_heard_ms)).collect();
            let linked: std::collections::HashSet<PeerId> = d.links.lock().unwrap().keys().copied().collect();
            let mut paths = Vec::new();
            for p in peers {
                let node = hex(&p);
                let hops = match parse_destination(&node) {
                    Some(dest) => d.transport.hops(dest).await,
                    None => None,
                };
                let q = d.store.link_quality(&p).unwrap_or_default();
                paths.push(libvork::PathInfo {
                    writer: writers.get(&node).cloned(),
                    hops,
                    rtt_ms: q.rtt_ms,
                    rate_bps: q.rate_bps,
                    slow: q.rtt_ms > 0 && q.slow(),
                    last_heard_ms: heard.get(&p).copied().unwrap_or(0),
                    linked: linked.contains(&p),
                    device: d.own_devices.lock().unwrap().get(&p).cloned(),
                    node,
                });
            }
            // Members first, then the nearest.
            paths.sort_by_key(|p| (p.writer.is_none(), p.hops.unwrap_or(u8::MAX)));
            Ok(Response::Paths { paths })
        }

        Request::CrashReport { kind, source, text } => {
            let said = format!("{kind} report from {source}");
            let name = tokio::task::spawn_blocking(move || crashlog::write_pending(&kind, &source, &text, true))
                .await
                .ok()
                .flatten()
                .ok_or("the report couldn't be written")?;
            println!("{said}: {name}");
            CRASH_WAKE.notify_one();
            Ok(Response::Done)
        }

        Request::Ping => {
            let u = d.store.usage().map_err(|e| e.to_string())?;
            let l = d.store.limits().map_err(|e| e.to_string())?;
            Ok(Response::Pong {
                node: d.node_hex.clone(),
                chunks: d.store.len().map_err(|e| e.to_string())?,
                usage: Some(libvork::StoreUsage {
                    pinned: u.pinned,
                    leased: u.leased,
                    cache: u.cache,
                    spare: u.spare,
                    store_limit: l.hard_max,
                    reserve: l.reserve,
                    cache_max: l.cache_max,
                    disk_total: l.disk_total,
                    disk_available: l.disk_available,
                }),
            })
        }

        Request::PutFd { .. } => Err("PutFd needs the owner's Unix socket (the descriptor travels with the frame)".into()),
        Request::PutHandle { .. } => Err("PutHandle needs the owner's pipe on Windows".into()),

        Request::Put { data, public, compress, publish, record } => {
            let store = d.store.clone();
            let opts = manifest::WriteOpts {
                compression: if compress { vork_core::Compression::Zstd } else { vork_core::Compression::Off },
                ..Default::default()
            };
            let file = tokio::task::spawn_blocking(move || store_file(&store, &data, public, publish, record.as_deref(), opts))
                .await
                .map_err(|e| e.to_string())??;
            d.store.need_file(&file).map_err(|e| e.to_string())?;
            d.upkeep_wake.notify_one();
            Ok(Response::Put { cap: file.to_string() })
        }

        Request::Get { cap, mut from, links_per_node, batch } => {
            // Holder hints in the read-cap are nodes to ask, like --from.
            let (cap, hints) = FileRef::parse_with_hints(&cap).map_err(|e| e.to_string())?;
            from.extend(hints.iter().map(|h| hex(h)).filter(|h| !from.contains(h)).collect::<Vec<_>>());
            let t0 = Instant::now();
            let mut links = Vec::new();
            for hex in &from {
                let peer = parse_destination(hex).ok_or_else(|| format!("bad node hash {hex}"))?;
                if let Err(e) = d.transport.ensure_path(peer).await {
                    eprintln!("path to {hex}: {e}");
                    continue;
                }
                for _ in 0..links_per_node.max(1) {
                    match d.transport.link(peer).await {
                        Ok(link) => links.push(link),
                        Err(e) => eprintln!("link to {hex}: {e}"),
                    }
                }
            }
            let connect_millis = t0.elapsed().as_millis() as u64;
            let t1 = Instant::now();
            if !from.is_empty() && links.is_empty() {
                return Err("could not link to any of the given nodes".into());
            }
            let opts = FetchOpts { batch: if batch == 0 { FetchOpts::default().batch } else { batch }, ..Default::default() };
            let (data, s) = fetch_file(&d.transport, &links, &cap, opts, &mut CacheTier(&d.store))
                .await
                .map_err(|e| e.to_string())?;
            let stats = GetStats {
                chunks: s.chunks,
                from_local: s.cache_hits,
                requests: s.requests,
                retries: s.retries,
                network_bytes: s.network_bytes,
                links: links.len(),
                connect_millis,
                millis: t1.elapsed().as_millis() as u64,
            };
            Ok(Response::Get { data, stats })
        }

        Request::Status { cap } => {
            let cap: FileRef = cap.parse().map_err(|e: vork_core::ManifestError| e.to_string())?;
            Ok(Response::Status(full_status(d, &cap)))
        }

        Request::Replicate { cap, to } => {
            let cap: FileRef = cap.parse().map_err(|e: vork_core::ManifestError| e.to_string())?;
            let chunks = file_chunks(&d.store, &cap)?;
            // The holders pull from this node with the chunks' tokens.
            d.store.register_serving(&chunks).map_err(|e| e.to_string())?;
            for h in &to {
                let peer = *parse_destination(h).ok_or_else(|| format!("bad node hash {h}"))?.as_bytes();
                // Also name this node as a source, so the holder can pull what a push missed.
                let roots: HashMap<Cid, Vec<Cid>> = chunks.iter().map(|(c, _)| (*c, vec![cap.root])).collect();
                match lease_to(d, &peer, &sorted(&chunks), &roots, &[d.node_id]).await.map_err(|e| format!("{h}: {e}"))? {
                    true => println!("replicate: leased {} chunk(s) of {} to <{h}>", chunks.len(), cap.root),
                    false => return Err(format!("{h} refused the lease: NoRoom")),
                }
            }
            d.upkeep_wake.notify_one();
            Ok(Response::Status(full_status(d, &cap)))
        }

        Request::Forget { cap } => {
            let cap: FileRef = cap.parse().map_err(|e: vork_core::ManifestError| e.to_string())?;
            forget(d, &cap)?;
            Ok(Response::Status(full_status(d, &cap)))
        }

        Request::ChannelCreate { name } => {
            let mut secrets = [0u8; 64];
            getrandom::fill(&mut secrets).expect("OS entropy");
            d.store
                .create_channel(&name, secrets[..32].try_into().unwrap(), secrets[32..].try_into().unwrap())
                .map_err(|e| e.to_string())?;
            let c = d.store.own_channel(&name).map_err(|e| e.to_string())?.expect("just created");
            Ok(Response::Channel { address: ChannelKey::from_secrets(c.signing_seed, c.read_key).addr().to_string() })
        }

        Request::ChannelPublish { name, data, compress } => {
            let (seq, file) = publish_channel(d, &name, data, compress, 0).await?;
            Ok(Response::Published { seq, cap: file.to_string() })
        }

        Request::ChannelPublishNs { name, ns } => {
            let snap = Snapshot::new(d.store.records(&ns).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            println!("channel {name}: snapshot of {ns}, {} record(s)", snap.records.len());
            let (seq, file) = publish_channel(d, &name, snap.encode(), true, 0).await?;
            Ok(Response::Published { seq, cap: file.to_string() })
        }

        Request::Follow { address, from } => {
            let addr: ChannelAddr = address.parse().map_err(|e: vork_core::channel::ChannelError| e.to_string())?;
            let peers: Vec<PeerId> = from
                .iter()
                .map(|h| parse_destination(h).map(|d| *d.as_bytes()).ok_or_else(|| format!("bad node hash {h}")))
                .collect::<Result<_, _>>()?;
            d.store.follow(&addr, &peers).map_err(|e| e.to_string())?;
            d.follow_wake.notify_one();
            channels(d)
        }

        Request::Channels => channels(d),

        Request::Namespaces => Ok(Response::Names { names: visible_namespaces(d)? }),

        Request::RecordCreate { ns, attrs, data } => {
            let records = transaction(d, &ns, vec![TxStep::Create { attrs, data }]).await?;
            Ok(Response::Records { records })
        }

        Request::RecordSet { ns, id, attrs, unset, data } => {
            let records = transaction(d, &ns, vec![TxStep::Set { id, attrs, unset, data, blocks: None }]).await?;
            Ok(Response::Records { records })
        }

        Request::RecordGet { ns, id } => {
            let rid = parse_record_id(&id)?;
            if d.store.get_record(&ns, &rid).map_err(|e| e.to_string())?.is_none() && d.store.ns_lazy(&ns).map_err(|e| e.to_string())? {
                fetch_paths(d, &ns, &[rid], &[], false).await?;
                materialize(d, &ns)?;
            }
            let rec = d.store.get_record(&ns, &rid).map_err(|e| e.to_string())?.ok_or("no such record")?;
            Ok(Response::Records { records: vec![view(&rec)] })
        }

        Request::Changes { ns, since, terms } => {
            let terms: Vec<vork_store::Term> = terms.iter().map(|t| vork_store::Term::parse(t)).collect::<Result<_, _>>()?;
            let (count, ids) = d.store.changes_since(&ns, since).map_err(|e| e.to_string())?;
            let Some(ids) = ids else { return Ok(Response::ChangesSince { count, records: None, gone: Vec::new() }) };
            let (mut records, mut gone) = (Vec::new(), Vec::new());
            for id in ids {
                match d.store.get_record(&ns, &id).map_err(|e| e.to_string())? {
                    Some(r) if terms.iter().all(|t| t.matches(&r)) => records.push(view(&r)),
                    _ => gone.push(hex(&id)),
                }
            }
            Ok(Response::ChangesSince { count, records: Some(records), gone })
        }

        Request::RecordDelete { ns, id } => {
            transaction(d, &ns, vec![TxStep::Delete { id }]).await?;
            Ok(Response::Records { records: Vec::new() })
        }

        Request::Watch { ns, since, timeout_ms } => {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.min(600_000));
            loop {
                // Registered before looking, so a change in between isn't missed.
                let notified = d.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let count = change_count(d, &ns)?;
                if count != since {
                    return Ok(Response::Changed { count });
                }
                if tokio::time::timeout_at(deadline, notified).await.is_err() {
                    return Ok(Response::Changed { count });
                }
            }
        }

        Request::LiveQuery { ns, terms, since, timeout_ms } => {
            // Waits for changes to the library, and answers once the
            // query's answer differs from the one `since` names (or at the
            // end of the wait, without records).
            let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(600_000));
            let mut count = 0;
            loop {
                let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
                count = match Box::pin(handle(d, Request::Watch { ns: ns.clone(), since: count, timeout_ms: left })).await? {
                    Response::Changed { count } => count,
                    _ => return Err("unexpected answer to a watch".into()),
                };
                let records = match Box::pin(handle(d, Request::Query { ns: ns.clone(), terms: terms.clone(), at: None })).await? {
                    Response::Records { records } => records,
                    _ => return Err("unexpected answer to a query".into()),
                };
                let digest = answer_digest(&records);
                if digest != since {
                    return Ok(Response::LiveRecords { digest, records: Some(records) });
                }
                if Instant::now() >= deadline {
                    return Ok(Response::LiveRecords { digest, records: None });
                }
            }
        }

        Request::WriteBegin { ns, id, truncate } => {
            writable(&ns)?;
            let rid = parse_record_id(&id)?;
            let rec = d.store.get_record(&ns, &rid).map_err(|e| e.to_string())?.ok_or("no such record")?;
            let base = if truncate { None } else { rec.blocks.first().copied() };
            let base_len = base.map_or(0, |f| f.size);
            let dir = d.store.root().join("spool");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            // Sessions left open for a day (a client that died) are dropped.
            d.sessions.lock().unwrap().retain(|_, s| {
                let keep = s.started.elapsed() < Duration::from_secs(86_400);
                if !keep {
                    let _ = std::fs::remove_file(&s.path);
                }
                keep
            });
            let session = d.next_session.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = dir.join(format!("{session}-{}", hex(&rid)));
            let spool = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).map_err(|e| e.to_string())?;
            let s = WriteSession { ns, id: rid, base, base_len, spool, path, extents: Default::default(), size: base_len, started: Instant::now() };
            d.sessions.lock().unwrap().insert(session, s);
            Ok(Response::Session { session, size: base_len })
        }

        Request::WriteAt { session, offset, data } => {
            let mut sessions = d.sessions.lock().unwrap();
            let s = sessions.get_mut(&session).ok_or("no such write session")?;
            s.write_at(offset, &data).map_err(|e| e.to_string())?;
            Ok(Response::Done)
        }

        Request::WriteTruncate { session, size } => {
            let mut sessions = d.sessions.lock().unwrap();
            sessions.get_mut(&session).ok_or("no such write session")?.truncate(size);
            Ok(Response::Done)
        }

        Request::WriteRead { session, offset, len } => {
            let (pieces, spool, base, ns) = {
                let sessions = d.sessions.lock().unwrap();
                let s = sessions.get(&session).ok_or("no such write session")?;
                (s.pieces(offset..offset.saturating_add(len)), s.spool.try_clone().map_err(|e| e.to_string())?, s.base, s.ns.clone())
            };
            let mut data = Vec::new();
            for (range, piece) in pieces {
                match piece {
                    Piece::Base => {
                        let base = base.as_ref().ok_or("no base content")?;
                        data.extend(read_range_fetching(d, base, range, Some(&ns), Duration::from_secs(30)).await?);
                    }
                    other => {
                        let mut r = SessionReader { pieces: [(range, other)].into(), spool: spool.try_clone().map_err(|e| e.to_string())?, base: None, store: d.store.clone() };
                        std::io::Read::read_to_end(&mut r, &mut data).map_err(|e| e.to_string())?;
                    }
                }
            }
            Ok(Response::Range { data })
        }

        Request::WriteAbort { session } => {
            if let Some(s) = d.sessions.lock().unwrap().remove(&session) {
                let _ = std::fs::remove_file(&s.path);
            }
            Ok(Response::Done)
        }

        Request::WriteCommit { session, attrs } => {
            // One commit per session however often it's asked: a repeat waits
            // for the first and answers with its result.
            let cell = {
                let ns = d.sessions.lock().unwrap().get(&session).map(|s| s.ns.clone());
                let mut commits = d.commits.lock().unwrap();
                commits.retain(|_, c| c.at.elapsed() < Duration::from_secs(3600));
                commits.entry(session).or_insert_with(|| PendingCommit { at: Instant::now(), ns, result: Arc::new(tokio::sync::OnceCell::new()) }).result.clone()
            };
            let result = cell
                .get_or_init(|| async {
                    let Some(s) = d.sessions.lock().unwrap().remove(&session) else { return Err("no such write session".to_string()) };
                    let result = commit_session(d, &s, attrs).await;
                    let _ = std::fs::remove_file(&s.path);
                    result
                })
                .await
                .clone();
            Ok(Response::Records { records: result? })
        }

        Request::Transaction { ns, steps } => {
            let records = transaction(d, &ns, steps).await?;
            Ok(Response::Records { records })
        }

        Request::NsAddress { ns } => {
            writable(&ns)?;
            ensure_namespace(d, &ns)?;
            Ok(Response::Channel { address: current_addr(d, &ns)?.to_string() })
        }
        Request::NsAnnounce { ns, on, name, about } => {
            if on {
                current_addr(d, &ns)?;
                let name = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| ns.clone());
                set_announced(&d.store, &ns, Some((name, about.unwrap_or_default())))?;
            } else {
                set_announced(&d.store, &ns, None)?;
            }
            d.ns_views.lock().unwrap().remove(&ns);
            d.lib_wake.notify_one();
            Ok(Response::Done)
        }
        Request::NsLeave { ns, mine } => {
            if ns.starts_with("ch-") {
                return Err(format!("{ns} is a followed channel, not a joined library"));
            }
            let (creator, _) = d.store.ns_info(&ns).map_err(|e| e.to_string())?.ok_or_else(|| format!("no library {ns}"))?;
            let own = own_writer(d, &ns)?;
            if creator == own && !mine {
                return Err(format!("{ns} was created here: leaving it deletes it unless someone else holds it (repeat with --mine)"));
            }
            // Gone from view at once; its data is removed in the background
            // (a map's 95,000 files take minutes), even across a restart.
            set_announced(&d.store, &ns, None)?;
            mark_leaving(d, &ns, true)?;
            d.leave_wake.notify_one();
            Ok(Response::Done)
        }
        Request::NsDelete { ns } => {
            writable(&ns)?;
            let own = own_writer(d, &ns)?;
            if !materialize(d, &ns)?.writers.get(&own).is_some_and(|r| r.contains(&Right::Grant)) {
                return Err(format!("{ns} may be deleted only by a member who may invite (holds grant); this node may leave it"));
            }
            // Every record goes, and the word that the library did, in one commit.
            let mut steps: Vec<TxStep> = d.store.records(&ns).map_err(|e| e.to_string())?.iter().map(|r| TxStep::Delete { id: hex(&r.id) }).collect();
            steps.push(TxStep::Create {
                attrs: vec![("type".into(), AttrValue::Str(LIBRARY_DELETED.into())), ("by".into(), AttrValue::Str(d.node_hex.clone()))],
                data: None,
            });
            transaction(d, &ns, steps).await?;
            library_deleted(d, &ns);
            Ok(Response::Done)
        }
        Request::HeardLibraries => {
            // Which heard ones are here already: our own and joined ones, by address.
            let here: HashMap<String, String> = visible_namespaces(d)?
                .into_iter()
                .filter_map(|n| current_addr(d, &n).ok().map(|a| (a.to_string(), n)))
                .collect();
            let heard = d.heard_libs.lock().unwrap();
            let mut libraries: Vec<libvork::HeardLibrary> = heard
                .values()
                .map(|h| {
                    let addr = h.lib.as_ref().map(|l| ChannelAddr { writer: l.writer, read_key: l.read_key }.to_string()).unwrap_or_default();
                    let l = h.lib.clone();
                    libvork::HeardLibrary {
                        name: l.as_ref().map(|l| l.name.clone()).unwrap_or_default(),
                        about: l.as_ref().map(|l| l.about.clone()).unwrap_or_default(),
                        has: l.as_ref().map(|l| l.has.clone()).unwrap_or_default(),
                        bounds: l.as_ref().and_then(|l| l.bounds),
                        seq: l.as_ref().map(|l| l.seq).unwrap_or(0),
                        fmt: l.as_ref().map(|l| l.fmt).unwrap_or(0),
                        readable: l.as_ref().is_some_and(|l| l.fmt <= vork_core::announce::LIBRARY_FMT),
                        v: h.v,
                        here: here.get(&addr).cloned(),
                        address: addr,
                        node: hex(&h.node),
                        hops: h.hops,
                        heard_ms: h.heard_ms,
                    }
                })
                .collect();
            libraries.sort_by(|a, b| b.heard_ms.cmp(&a.heard_ms));
            Ok(Response::Heard { libraries })
        }

        Request::NsJoin { ns, address, from, lazy } => {
            writable(&ns)?;
            if d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_some() {
                // Joined again with the same address: its `--from` nodes are
                // taken as peers (a join that named none finds the others),
                // and a leave under way is called off: it's back, and what was
                // forgotten is fetched again as it's read.
                let same = current_addr(d, &ns).map(|a| a.to_string() == address.trim()).unwrap_or(false);
                if !same {
                    return Err(format!("{ns} already exists here"));
                }
                if d.leaving.lock().unwrap().contains(&ns) {
                    mark_leaving(d, &ns, false)?;
                    println!("{ns}: joined again while being left; the leave is called off");
                    save_keyring(d);
                }
                d.store.add_ns_peers(&ns, &parse_peers(&from)?).map_err(|e| e.to_string())?;
                d.ns_wake.notify_one();
                return Ok(Response::Namespace(ns_view(d, &ns)?));
            }
            let addr: ChannelAddr = address.parse().map_err(|e: vork_core::channel::ChannelError| e.to_string())?;
            // One library, one name here: joined again (heard twice, a link
            // opened twice) it would be a second copy of the same library.
            if let Some(other) =
                visible_namespaces(d)?.into_iter().find(|n| current_addr(d, n).is_ok_and(|a| a.to_string() == addr.to_string()))
            {
                return Err(format!("this library is here already, as {other}"));
            }
            // This node's writer identity in the library (X25519 ‖ Ed25519): others
            // wrap rotated read keys to it.
            let mut identity = [0u8; 64];
            getrandom::fill(&mut identity).expect("OS entropy");
            let seed: [u8; 32] = identity[32..].try_into().unwrap();
            d.store.create_channel(&ns_channel(&ns), seed, addr.read_key).map_err(|e| e.to_string())?;
            d.store.set_member_channel(&ns_channel(&ns), &addr.ns_id()).map_err(|e| e.to_string())?;
            d.store.set_ns_info(&ns, &addr.writer, &addr.read_key).map_err(|e| e.to_string())?;
            d.store.set_ns_identity(&ns, &identity).map_err(|e| e.to_string())?;
            d.store.add_ns_peers(&ns, &parse_peers(&from)?).map_err(|e| e.to_string())?;
            if lazy || d.no_storage {
                d.store.set_ns_lazy(&ns, true).map_err(|e| e.to_string())?;
                // Lazy means content too: kept by rules (tags, what's read),
                // not all of it pulled (a map's 95,000 tiles).
                d.store.set_ns_keep_by_rules(&ns, true).map_err(|e| e.to_string())?;
            } else if !d.keep_joined_all && ns != KEYRING {
                // Joined: its records here, its content fetched as it's read
                // and kept by tags and rules, not all of it copied to this
                // device (`vork library keep NS all` keeps everything; a node
                // meant to hold everything: `keep_joined = "all"`).
                d.store.set_ns_keep_by_rules(&ns, true).map_err(|e| e.to_string())?;
            }
            // Seeking before the first commit: that commit makes no checkpoint
            // of its own then (see `materialize`), so the first sync looks for
            // a grant holder's.
            d.ns_seeking.lock().unwrap().insert(ns.clone());
            write_ops(d, &ns, vec![Op::Identity(keywrap::public(&identity))]).await?;
            save_keyring(d);
            d.ns_wake.notify_one();
            Ok(Response::Namespace(ns_view(d, &ns)?))
        }

        Request::NsGrant { ns, writer, grant, from, keys, until } => {
            writable(&ns)?;
            // A grant writes to the library: under a name not here it would
            // start a new, empty one of that name.
            if d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("no library {ns} here"));
            }
            let w = parse_writer(&writer)?;
            let rights = if grant { vec![Right::Write, Right::Grant] } else { vec![Right::Write] };
            let limits = vork_core::ops::Limits { keys: (!keys.is_empty()).then(|| keys.into_iter().collect()), until };
            let op = if limits.is_none() { Op::Grant(w, rights) } else { Op::GrantLimited(w, rights, limits) };
            write_ops(d, &ns, vec![op]).await?;
            d.store.add_ns_peers(&ns, &parse_peers(&from)?).map_err(|e| e.to_string())?;
            d.ns_wake.notify_one();
            Ok(Response::Namespace(ns_view(d, &ns)?))
        }

        Request::NsRevoke { ns, writer } => {
            writable(&ns)?;
            let revoked = parse_writer(&writer)?;
            // A new read key for everyone else, wrapped to each remaining writer's
            // identity (RNS Identity.encrypt), committed with the revoke under the
            // old key; later versions use the new one (ADR-0017).
            let merged = materialize(d, &ns)?;
            let mut new_key = [0u8; 32];
            getrandom::fill(&mut new_key).expect("OS entropy");
            let mut entries = Vec::new();
            let mut unreachable = 0;
            // Every member that stays, readers too (granted no rights).
            for w in merged.writers.keys() {
                if *w == revoked {
                    continue;
                }
                match merged.identities.get(w) {
                    Some(public) => {
                        let mut rnd = [0u8; 48];
                        getrandom::fill(&mut rnd).expect("OS entropy");
                        let wrapped = keywrap::wrap(public, &new_key, rnd[..32].try_into().unwrap(), rnd[32..].try_into().unwrap());
                        entries.push((*w, wrapped));
                    }
                    None => unreachable += 1,
                }
            }
            let epoch = d.store.ns_keys(&ns).map_err(|e| e.to_string())?.len() as u64;
            let n = entries.len();
            write_ops(d, &ns, vec![Op::Revoke(revoked), Op::Rekey(epoch, entries)]).await?;
            use_key(d, &ns, &new_key)?;
            println!("library {ns}: revoked {}…, read key rotated to epoch {epoch} for {n} writer(s){}", &writer[..12.min(writer.len())],
                if unreachable > 0 { format!(", {unreachable} without a known identity left out") } else { String::new() });
            Ok(Response::Namespace(ns_view(d, &ns)?))
        }

        Request::NsInfo { ns } => {
            // Asking about a name isn't making a library of it.
            if d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("no library {ns}"));
            }
            Ok(Response::Namespace(ns_view_now(d, &ns)?))
        }

        Request::NsVerify { ns } => {
            if d.store.ns_lazy(&ns).map_err(|e| e.to_string())? {
                return Err(format!("{ns} is held lazily (part of its state): nothing whole to verify"));
            }
            ns_entry(d, &ns).lock().unwrap().fetch_whole = true;
            sync_ns(d, &ns).await?;
            let (ok, detail) = blocking(|| verify_checkpoint(d, &ns))?;
            Ok(Response::Verified { ok, detail })
        }

        Request::LibraryRepair { ns } => {
            // ADR-0042, "Repair": rebuilt aside and swapped in; the answer
            // comes once it's in.
            if ns.starts_with("ch-") || d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("no library {ns}"));
            }
            let (ok, detail) = match blocking(|| repair(d, &ns))? {
                Rebuilt::Built => (true, format!("{ns}: rebuilt, {} record(s)", d.store.record_count(&ns).map_err(|e| e.to_string())?)),
                Rebuilt::NeedsHistory => (false, format!("{ns}: needs the history before its checkpoint, which isn't here; fetching it, then rebuilding")),
                Rebuilt::AwaitsCheckpoint => (false, format!("{ns}: held lazily; it waits for a grant holder's newer checkpoint")),
                Rebuilt::Deferred => (false, format!("{ns}: a rebuild is under way; it's rebuilt again after it")),
            };
            Ok(Response::Verified { ok, detail })
        }

        Request::NsKeep { ns, mode } => {
            let by_rules = match mode.as_str() {
                "all" => false,
                "rules" => true,
                _ => return Err("keep mode is all or rules".into()),
            };
            // All of a lazily held library: its whole state first.
            if !by_rules && d.store.ns_lazy(&ns).map_err(|e| e.to_string())? {
                hold_whole(d, &ns).await?;
            }
            d.store.set_ns_keep_by_rules(&ns, by_rules).map_err(|e| e.to_string())?;
            materialize(d, &ns)?;
            apply_keep(d, &ns, &d.store.records(&ns).map_err(|e| e.to_string())?)?;
            Ok(Response::Namespace(ns_view(d, &ns)?))
        }

        Request::ShareCreate { source, name, terms, ids, omit } => {
            // `-key`: a default left-out attribute kept after all.
            let (keep, omit): (Vec<String>, Vec<String>) = omit.into_iter().partition(|k| k.starts_with('-'));
            let keep: Vec<String> = keep.into_iter().map(|k| k[1..].to_string()).collect();
            let omit = share::with_default_omit(omit, &keep);
            writable(&source)?;
            writable(&name)?;
            if source == name {
                return Err("a share is a library of its own".into());
            }
            if d.store.ns_info(&name).map_err(|e| e.to_string())?.is_some() {
                return Err(format!("{name} already exists here"));
            }
            if terms.is_empty() && ids.is_empty() {
                return Err("a share needs a selection: query terms or record IDs".into());
            }
            for t in &terms {
                vork_store::Term::parse(t)?;
            }
            for id in &ids {
                parse_record_id(id)?;
            }
            if d.store.ns_info(&source).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("no library {source}"));
            }
            ensure_namespace(d, &name)?;
            let mut attrs = vec![
                ("type".to_string(), AttrValue::Str(share::DEFINITION_TYPE.into())),
                ("name".to_string(), AttrValue::Str(name.clone())),
                ("share".to_string(), AttrValue::Str(current_addr(d, &name)?.to_string())),
            ];
            if !terms.is_empty() {
                attrs.push(("select".to_string(), AttrValue::Str(terms.join(", "))));
            }
            if !ids.is_empty() {
                attrs.push(("ids".to_string(), AttrValue::List(ids.into_iter().map(AttrValue::Str).collect())));
            }
            if !omit.is_empty() {
                attrs.push(("omit".to_string(), AttrValue::List(omit.into_iter().map(AttrValue::Str).collect())));
            }
            let def = transaction(d, &source, vec![TxStep::Create { attrs, data: None }]).await?;
            let def = d.store.get_record(&source, &parse_record_id(&def[0].id)?).map_err(|e| e.to_string())?.ok_or("the share's definition isn't visible")?;
            sync_share(d, &source, &def).await?;
            Ok(Response::Namespace(ns_view(d, &name)?))
        }

        Request::ShareDelete { source, id } => {
            writable(&source)?;
            let rec = d.store.get_record(&source, &parse_record_id(&id)?).map_err(|e| e.to_string())?.ok_or_else(|| format!("no such record {id}"))?;
            if rec.attrs.get("type") != Some(&Value::Str(share::DEFINITION_TYPE.into())) {
                return Err(format!("{id} isn't a share of {source}"));
            }
            transaction(d, &source, vec![TxStep::Delete { id }]).await?;
            Ok(Response::Done)
        }

        Request::InviteCreate { ns, read, grant, keys, until, expires_ms, q, label } => {
            writable(&ns)?;
            if d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("no library {ns}"));
            }
            let merged = materialize(d, &ns)?;
            let own = own_writer(d, &ns)?;
            if !merged.writers.get(&own).is_some_and(|r| r.contains(&Right::Grant)) {
                return Err(format!("this node may not grant in {ns}, so it can't invite"));
            }
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret).expect("OS entropy");
            let inv = Invitation {
                ns: current_addr(d, &ns)?,
                node: parse_peers(std::slice::from_ref(&d.node_hex))?[0],
                secret,
                write: !read,
                grant: grant && !read,
                keys,
                until,
                expires: now_ms() + expires_ms.unwrap_or(24 * 3600 * 1000),
                q,
            };
            d.store.put_invite(&MadeInvite { ns: ns.clone(), invitation: inv.clone(), spent: false }).map_err(|e| e.to_string())?;
            let link = libvork::link::Link { kind: "invite".into(), what: inv.to_text(), params: vec![("name".into(), label.unwrap_or(ns))] };
            Ok(Response::Link { link: link.to_string() })
        }

        Request::InviteList { ns } => {
            writable(&ns)?;
            let invites = d
                .store
                .invites()
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|m| m.ns == ns)
                .map(|m| libvork::InviteInfo {
                    id: hex(&m.invitation.id()),
                    write: m.invitation.write,
                    grant: m.invitation.grant,
                    keys: m.invitation.keys.clone(),
                    until: m.invitation.until,
                    expires: m.invitation.expires,
                    spent: m.spent,
                })
                .collect();
            Ok(Response::Invites { invites })
        }

        Request::InviteCancel { ns, id } => {
            writable(&ns)?;
            let id = parse_writer(&id).map_err(|_| "an invitation ID is 64 hex digits".to_string())?;
            match d.store.invite(&id).map_err(|e| e.to_string())? {
                Some(m) if m.ns == ns => {
                    d.store.remove_invite(&id).map_err(|e| e.to_string())?;
                    Ok(Response::Done)
                }
                _ => Err(format!("no such invitation for {ns}")),
            }
        }

        Request::InviteAccept { ns, link } => {
            writable(&ns)?;
            let l = libvork::link::Link::parse(&link)?;
            if l.kind != "invite" {
                return Err(format!("a vork:{} link isn't an invitation", l.kind));
            }
            let inv = Invitation::from_text(&l.what).map_err(|e| format!("not a valid invitation: {e}"))?;
            if inv.expires < now_ms() {
                return Err("this invitation has expired".into());
            }
            // Joined first: the address reads at once, whatever the grant does.
            if d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_none() {
                let join = Request::NsJoin { ns: ns.clone(), address: inv.ns.to_string(), from: vec![hex(&inv.node)], lazy: false };
                Box::pin(handle(d, join)).await?;
            } else if current_addr(d, &ns)?.writer != inv.ns.writer {
                return Err(format!("{ns} here is another library"));
            } else if !d.store.ns_peers(&ns).map_err(|e| e.to_string())?.contains(&inv.node) {
                // Here already (joined before, perhaps through a node gone
                // since): the inviting node is one to sync with too.
                d.store.add_ns_peers(&ns, &[inv.node]).map_err(|e| e.to_string())?;
            }
            d.store.put_redeem(&ns, &inv).map_err(|e| e.to_string())?;
            match redeem_there(d, &ns, &inv).await {
                Ok(m) => {
                    eprintln!("invitation to {ns}: {m}");
                    // The grant is in the creator's chain: fetched now, so the
                    // answer can say this node may write.
                    if let Err(e) = sync_ns(d, &ns).await {
                        eprintln!("library {ns}: {e}");
                    }
                }
                Err(e) if e.starts_with("the invitation was refused") => return Err(e),
                Err(e) => eprintln!("invitation to {ns}: {e}; trying again on the next sync"),
            }
            Ok(Response::Namespace(ns_view(d, &ns)?))
        }

        Request::NsLost { ns } => {
            writable(&ns)?;
            let addr = current_addr(d, &ns)?;
            let c = d.store.own_channel(&ns_channel(&ns)).map_err(|e| e.to_string())?.ok_or_else(|| format!("this node hasn't written to {ns}"))?;
            // This node's own commits whose operations file isn't here and
            // wasn't declared lost before.
            let mut declared = std::collections::HashSet::new();
            let mut missing = Vec::new();
            let mut next = c.last;
            while let Some((cid, seed)) = next {
                let commit = local_commit(d, &addr, &cid, &seed).ok_or_else(|| format!("commit {cid} of this node's own chain isn't here"))?;
                match local_ops(d, &commit.root) {
                    Some(ops) => declared.extend(ops.ops.iter().filter_map(|op| if let Op::Lost(c) = op { Some(*c) } else { None })),
                    None if !declared.contains(&cid) => missing.push((cid, commit.seq, commit.root)),
                    None => {}
                }
                next = commit.prev;
            }
            // Only what no member or holder gives back now is lost.
            let mut lost = Vec::new();
            let mut found = 0;
            for (cid, seq, root) in missing {
                let _ = ensure_local(d, &root, 0..root.size, Some(&ns), Duration::from_secs(60)).await;
                if local_ops(d, &root).is_some() {
                    let chunks = file_chunks(&d.store, &root)?;
                    for (c, _) in &chunks {
                        if let Some(t) = d.store.tier(c).map_err(|e| e.to_string())? {
                            d.store.set_tier(c, (t & !tier::CACHE) | tier::PINNED).map_err(|e| e.to_string())?;
                        }
                    }
                    d.store.register_serving(&chunks).map_err(|e| e.to_string())?;
                    found += 1;
                } else {
                    println!("library {ns}: the operations of this node's commit {seq} ({cid}) are nowhere to be had");
                    lost.push(cid);
                }
            }
            let mut detail = format!("{ns}: {} commit(s) of this node's chain declared lost before", declared.len());
            if found > 0 {
                detail += &format!("; {found} operations file(s) fetched back and kept");
            }
            if lost.is_empty() {
                detail += "; nothing (more) lost";
            } else {
                write_ops(d, &ns, lost.iter().map(|c| Op::Lost(*c)).collect()).await?;
                detail += &format!("; {} more declared lost now, their operations gone: the other members walk past them", lost.len());
            }
            Ok(Response::Verified { ok: true, detail })
        }

        Request::NsCheckpoint { ns } => {
            writable(&ns)?;
            ns_entry(d, &ns).lock().unwrap().since_checkpoint = CHECKPOINT_EVERY;
            materialize(d, &ns)?;
            publish_checkpoint(d, &ns).await?;
            Ok(Response::Namespace(ns_view(d, &ns)?))
        }

        Request::Query { ns, terms: texts, at } => {
            let terms: Vec<vork_store::Term> = texts.iter().map(|t| vork_store::Term::parse(t)).collect::<Result<_, _>>()?;
            let found = match at {
                None => {
                    // Held lazily: the whole answer, as of now, whatever is
                    // here. A peer that holds it all is asked through its
                    // blind index (ADR-0019) every time; what it finds is
                    // fetched, and what's here (perhaps newer) is merged in.
                    if d.store.ns_lazy(&ns).unwrap_or(false) {
                        if let Some(mut records) = lazy_search(d, &ns, &texts).await {
                            let here = d.store.query(&ns, &terms).map_err(|e| e.to_string())?;
                            let mut seen: std::collections::HashSet<String> = records.iter().map(|r| r.id.clone()).collect();
                            records.retain(|r| here.iter().all(|h| hex(&h.id) != r.id));
                            records.extend(here.iter().map(view));
                            seen.clear();
                            records.retain(|r| seen.insert(r.id.clone()));
                            return Ok(Response::Records { records });
                        }
                    }
                    d.store.query(&ns, &terms).map_err(|e| e.to_string())?
                }
                Some(seq) => {
                    let mut at = None;
                    versions(d, &ns, |v, _, st| {
                        if v == seq {
                            at = Some(st.records());
                        }
                    })?;
                    let records = at.ok_or_else(|| format!("version {seq} of {ns} isn't held here"))?;
                    records.into_iter().filter(|r| terms.iter().all(|t| t.matches(r))).collect()
                }
            };
            Ok(Response::Records { records: found.iter().map(view).collect() })
        }

        Request::ReadRange { cap, ns, offset, len, wait_ms } => {
            let file: FileRef = cap.parse().map_err(|e: vork_core::ManifestError| e.to_string())?;
            let end = offset.saturating_add(len).min(file.size);
            let range = offset.min(end)..end;
            let data = read_range_fetching(d, &file, range, ns.as_deref(), Duration::from_millis(wait_ms)).await?;
            Ok(Response::Range { data })
        }

        Request::RecordHistory { ns, id } => {
            let id = parse_record_id(&id)?;
            let mut entries = Vec::new();
            versions(d, &ns, |version, time_ms, st| {
                entries.push(HistoryEntry { version, time_ms, record: st.record(&id).as_ref().map(view) });
            })?;
            entries.reverse(); // newest first
            Ok(Response::History { entries })
        }

        Request::RecoveryCreate => recovery_create(d).await,
        Request::RecoveryRestore { words } => recovery_restore(d, words).await,

        Request::Want { cap, from } => {
            let (cap, hints) = FileRef::parse_with_hints(&cap).map_err(|e| e.to_string())?;
            let mut peers: Vec<PeerId> = from
                .iter()
                .map(|h| parse_destination(h).map(|d| *d.as_bytes()).ok_or_else(|| format!("bad node hash {h}")))
                .collect::<Result<_, _>>()?;
            peers.extend(hints.into_iter().filter(|h| !peers.contains(h)).collect::<Vec<_>>());
            d.store.want_file(&cap, &peers).map_err(|e| e.to_string())?;
            d.wake.notify_one();
            Ok(Response::Status(full_status(d, &cap)))
        }
    }
}

/// Writes `data` as pinned own data and registers it for serving: to holders
/// of its read-cap (serve token), and to anyone if `publish`.
/// `PutHandle` (Windows): the client's open file, duplicated from the client
/// process into this one. The client is the process on the other end of the
/// pipe (Windows says which), so the handle is always one of its own: a
/// number that names nothing there fails, and none of this process's own
/// handles can be named. Only regular files are taken.
#[cfg(windows)]
fn client_handle(client_pid: Option<u32>, handle: u64) -> Result<std::fs::File, String> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};
    let pid = client_pid.ok_or("PutHandle needs the owner's pipe")?;
    // SAFETY: plain Win32 calls; every handle opened here is closed or owned below.
    let file = unsafe {
        let process = OpenProcess(PROCESS_DUP_HANDLE, 0, pid);
        if process.is_null() {
            return Err(format!("PutHandle: can't open the client process: {}", std::io::Error::last_os_error()));
        }
        let mut ours = std::ptr::null_mut();
        let ok = DuplicateHandle(process, handle as usize as _, GetCurrentProcess(), &mut ours, 0, 0, DUPLICATE_SAME_ACCESS);
        let err = std::io::Error::last_os_error();
        CloseHandle(process);
        if ok == 0 {
            return Err(format!("PutHandle: not a handle of the client's: {err}"));
        }
        std::fs::File::from_raw_handle(ours as _)
    };
    if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err("PutHandle: not a regular file".into());
    }
    Ok(file)
}

#[cfg(not(windows))]
fn client_handle(_client_pid: Option<u32>, _handle: u64) -> Result<std::fs::File, String> {
    Err("PutHandle is for Windows; use PutFd".into())
}

/// `PutFd`: stores a file the client handed over as a descriptor, read and
/// chunked as a stream (the same file, and read-cap, as `Put` with its bytes).
async fn put_file(d: &Daemon, file: std::fs::File, public: bool, compress: bool, publish: bool, record: Option<String>) -> Result<Response, String> {
    let store = d.store.clone();
    let opts = manifest::WriteOpts {
        compression: if compress { vork_core::Compression::Zstd } else { vork_core::Compression::Off },
        ..Default::default()
    };
    let file = tokio::task::spawn_blocking(move || -> Result<FileRef, String> {
        let secret = secret(&store, public, record.as_deref());
        let opts = manifest::WriteOpts { stable_padding: record.is_some() && !public, ..opts };
        let mut pinned = vork_store::TrackedPinned::new(&store);
        let (file, blobs) = match manifest::write_reader(&mut pinned, &secret, std::io::BufReader::with_capacity(1 << 20, file), opts)
            .map_err(|e| e.to_string())
            .and_then(|w| pinned.flush().map(|_| w).map_err(|e| e.to_string()))
        {
            Ok(written) => written,
            Err(e) => {
                let _ = pinned.roll_back();
                return Err(e);
            }
        };
        let tokens: Vec<_> = blobs.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))).collect();
        store.register_serving(&tokens).map_err(|e| e.to_string())?;
        if publish {
            store.publish(&blobs.iter().map(|(c, _)| *c).collect::<Vec<_>>()).map_err(|e| e.to_string())?;
        }
        Ok(file)
    })
    .await
    .map_err(|e| e.to_string())??;
    d.store.need_file(&file).map_err(|e| e.to_string())?;
    d.upkeep_wake.notify_one();
    Ok(Response::Put { cap: file.to_string() })
}

fn store_file(
    store: &SlabStore,
    data: &[u8],
    public: bool,
    publish: bool,
    record: Option<&str>,
    opts: manifest::WriteOpts,
) -> Result<FileRef, String> {
    let secret = secret(store, public, record);
    // A per-record secret belongs to one record: padding may then be stable
    // across its versions (ADR-0009), so an edit doesn't re-store all padding.
    let opts = manifest::WriteOpts { stable_padding: record.is_some() && !public, ..opts };
    let mut pinned = vork_store::TrackedPinned::new(store);
    let (file, blobs) = match manifest::write_tracked(&mut pinned, &secret, data, opts)
        .map_err(|e| e.to_string())
        .and_then(|w| pinned.flush().map(|_| w).map_err(|e| e.to_string()))
    {
        Ok(written) => written,
        Err(e) => {
            // Don't leave half a file pinned (and eating the budget).
            let _ = pinned.roll_back();
            return Err(e);
        }
    };
    let tokens: Vec<_> = blobs.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))).collect();
    store.register_serving(&tokens).map_err(|e| e.to_string())?;
    if publish {
        store.publish(&blobs.iter().map(|(c, _)| *c).collect::<Vec<_>>()).map_err(|e| e.to_string())?;
    }
    Ok(file)
}

fn full_status(d: &Daemon, cap: &FileRef) -> Status {
    let store = &d.store;
    let mut s = local_status(store, cap);
    s.slow_link_wait_secs = d.deferred.lock().unwrap().get(&cap.root).copied();
    s.seeking = store.is_wanted(&cap.root).unwrap_or(false);
    s.holders_known = store.hints(&cap.root).map(|h| h.len()).unwrap_or(0);
    let (seen, others) = d.holder_map.lock().unwrap().seen_holding(&cap.root, now_ms());
    s.holders_seen = seen.len() + others as usize;
    let own = store.own_leases_for(&cap.root).unwrap_or_default();
    let holders: std::collections::BTreeSet<PeerId> = own.iter().map(|o| o.holder).collect();
    let confirmed = store.confirmed_holders(&cap.root, now_s()).unwrap_or_default();
    let sites = node_sites(d);
    s.leased_to = holders.len();
    s.replicas = confirmed.len();
    s.holders = holders
        .iter()
        .map(|h| libvork::FileHolder { node: hex(h), confirmed: confirmed.contains(h), same_site: same_site(d, &sites, h) })
        .collect();
    s
}

/// Stores `data` as the channel's next version: a commit linking the last one,
/// and a new signed head (ADR-0015).
/// `not_before`: the commit's time is at least this (ms), whatever the clock says.
async fn publish_channel(d: &Daemon, name: &str, data: Vec<u8>, compress: bool, not_before: u64) -> Result<(u64, FileRef), String> {
    // One write at a time: each reads the channel's last version and stores
    // the next. Two at once took the same sequence number and one commit was
    // lost (found by the scale test: 131 of 300 concurrent writes vanished).
    let _one_at_a_time = d.publishing.lock().await;
    let mut c = d.store.own_channel(name).map_err(|e| e.to_string())?.ok_or_else(|| format!("no channel {name}"))?;
    let store = d.store.clone();
    let opts = manifest::WriteOpts {
        compression: if compress { vork_core::Compression::Zstd } else { vork_core::Compression::Off },
        ..Default::default()
    };
    // One record per channel: versions dedup against each other.
    let record = format!("vork-channel/{name}");
    let file = tokio::task::spawn_blocking(move || store_file(&store, &data, false, false, Some(&record), opts))
        .await
        .map_err(|e| e.to_string())??;
    let key = channel_key(d, &c);
    let (_, sealed) = Commit::create(&key, c.seq + 1, now_ms().max(not_before), c.last, file);
    d.store.insert(&sealed.cid, &sealed.ciphertext, tier::PINNED).map_err(|e| e.to_string())?;
    d.store.register_serving(&[(sealed.cid, ChunkToken::for_seed(&sealed.seed))]).map_err(|e| e.to_string())?;
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).expect("OS entropy");
    let head = Head::sign(&key, c.seq + 1, now_s(), sealed.cid, &sealed.seed, iv);
    if name.starts_with("ns:") {
        d.store.set_key_head(&key.ns_id(), &key.writer(), &key_id(&c.read_key), &head.encode()).map_err(|e| e.to_string())?;
    }
    c.seq += 1;
    c.last = Some((sealed.cid, sealed.seed));
    c.head = head.encode().to_vec();
    d.store.update_own_channel(&c).map_err(|e| e.to_string())?;
    // The commit is kept elsewhere with the file it names: the chain can then
    // be fetched back from the file's holders (ADR-0031).
    d.store.need_file_with(&file, &[(sealed.cid, sealed.seed)]).map_err(|e| e.to_string())?;
    // A storage-less node's head is only in its keyring: written at once, or
    // a restart would go back to an older head and reuse its numbers.
    save_keyring(d);
    d.upkeep_wake.notify_one();
    println!("channel {name}: published version {} ({file})", c.seq);
    Ok((c.seq, file))
}

/// The local library a followed channel's snapshots are rebuilt into.
fn channel_ns(addr: &ChannelAddr) -> String {
    format!("ch-{}", hex(&addr.ns_id()[..8]))
}

/// A version's snapshot, if the file is one and is local.
fn read_snapshot(store: &SlabStore, f: &FileRef) -> Option<Snapshot> {
    let bytes = manifest::read_all(store, f).ok()?;
    Snapshot::is_snapshot(&bytes).then(|| Snapshot::decode(&bytes).ok()).flatten()
}

/// Every file a version consists of: the version itself and, for a snapshot,
/// its records' content blocks.
fn version_files(store: &SlabStore, f: &FileRef) -> Vec<FileRef> {
    let mut files = vec![*f];
    if let Some(snap) = read_snapshot(store, f) {
        files.extend(snap.records.iter().flat_map(|r| r.blocks.iter().copied()));
    }
    files
}

fn parse_peers(from: &[String]) -> Result<Vec<PeerId>, String> {
    from.iter()
        .map(|h| parse_destination(h).map(|d| *d.as_bytes()).ok_or_else(|| format!("bad node hash {h}")))
        .collect()
}

fn parse_writer(s: &str) -> Result<[u8; 32], String> {
    let s = s.trim();
    let bytes: Option<Vec<u8>> = (0..s.len()).step_by(2).map(|i| s.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok())).collect();
    bytes.and_then(|b| b.try_into().ok()).ok_or_else(|| format!("bad writer key {s} (64 hex digits)"))
}

/// A library's view without waiting: the last one if it's fresh (a few
/// seconds) or the library is busy now (being merged), else made anew.
fn ns_view_now(d: &Daemon, ns: &str) -> Result<NsView, String> {
    let last = d.ns_views.lock().unwrap().get(ns).cloned();
    if let Some((mut view, made)) = last {
        let busy = d.merging.busy(ns);
        if busy || made.elapsed() < NS_VIEW_FRESH {
            // The progress as it is now, not as it was when the view was made.
            view.index = d.ns_progress.lock().unwrap().get(ns).cloned();
            return Ok(view);
        }
    }
    ns_view(d, ns)
}

/// Says how far a sync has fetched `ns`'s index (shown as a progress bar).
fn progress(d: &Daemon, ns: &str, step: &str, done: u64, total: Option<u64>) {
    d.ns_progress.lock().unwrap().insert(ns.to_string(), libvork::IndexProgress { step: step.into(), done, total });
}

/// Clears a library's progress when the sync that set it ends, however it ends.
struct ProgressDone<'a>(&'a Daemon, &'a str);

impl Drop for ProgressDone<'_> {
    fn drop(&mut self) {
        self.0.ns_progress.lock().unwrap().remove(self.1);
    }
}

/// How long a library's view is answered as it was.
const NS_VIEW_FRESH: Duration = Duration::from_secs(5);

fn ns_view(d: &Daemon, ns: &str) -> Result<NsView, String> {
    // One made at a time: a caller that waited takes the one made meanwhile.
    let asked = std::time::Instant::now();
    let _turn = d.summaries.enter(ns);
    if let Some((view, made)) = d.ns_views.lock().unwrap().get(ns).cloned()
        && made >= asked
    {
        return Ok(view);
    }
    let view = ns_view_made(d, ns)?;
    d.ns_views.lock().unwrap().insert(ns.to_string(), (view.clone(), std::time::Instant::now()));
    Ok(view)
}

fn ns_view_made(d: &Daemon, ns: &str) -> Result<NsView, String> {
    let kept_files = d.store.ns_kept(ns).map_err(|e| e.to_string())?;
    // Each kept file: its size, and whether it's whole here (not still wanted).
    let kept_state: Vec<(u64, bool)> = kept_files.iter().map(|f| (f.size, !d.store.is_wanted(&f.root).unwrap_or(false))).collect();
    let merged = materialize(d, ns)?;
    let own = own_writer(d, ns)?;
    Ok(NsView {
        name: ns.to_string(),
        address: current_addr(d, ns)?.to_string(),
        own_writer: hex(&own),
        writers: merged
            .writers
            .iter()
            .map(|(w, rights)| {
                let mut shown: Vec<String> = rights.iter().map(|r| if *r == Right::Grant { "grant" } else { "write" }.to_string()).collect();
                if let Some(l) = merged.limits.get(w) {
                    if let Some(keys) = &l.keys {
                        shown.push(format!("keys={}", keys.iter().cloned().collect::<Vec<_>>().join("|")));
                    }
                    if let Some(u) = l.until {
                        shown.push(format!("until={u}{}", if u <= now_ms() { " (expired)" } else { "" }));
                    }
                }
                (hex(w), shown)
            })
            .collect(),
        records: d.store.record_count(ns).map_err(|e| e.to_string())?,
        // Every node holding some of it: members, readers keeping some, holders.
        peers: {
            let mut p = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
            p.extend(ns_holders(d, ns).into_iter().filter(|h| !p.contains(h)).collect::<Vec<_>>());
            p.len()
        },
        checkpoint: d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.map(|f| f.to_string()),
        device: d.device.clone(),
        keep: if d.store.ns_keep_by_rules(ns).map_err(|e| e.to_string())? { "rules" } else { "all" }.into(),
        kept: kept_files.len(),
        // Still being fetched: wanted (its chunks sought) and not here yet.
        kept_here: Some(kept_state.iter().filter(|(_, here)| *here).count()),
        kept_map: libvork::kept_map(&kept_state),
        syncing: d.ns_seeking.lock().unwrap().contains(ns),
        lazy: d.store.ns_lazy(ns).map_err(|e| e.to_string())?,
        announced: announced_libraries(&d.store).into_iter().any(|(n, _, _)| n == ns),
        nodes: merged.nodes.iter().map(|(w, n)| (hex(w), hex(n))).collect(),
        devices: {
            let own = d.own_devices.lock().unwrap();
            merged.nodes.values().filter_map(|n| own.get(n).map(|name| (hex(n), name.clone()))).collect()
        },
        last_seen_ms: d.ns_seen.lock().unwrap().get(ns).copied(),
        index: d.ns_progress.lock().unwrap().get(ns).cloned(),
    })
}

/// Keeps joined and own libraries in sync with their other members (ADR-0017):
/// asks each peer for each known writer's head, fetches the commits and
/// operations files missing here (pinned and served on, so members can sync
/// from each other), merges, and seeks record content not held yet.
/// Libraries with a sync round running, each with whether another round was
/// asked for meanwhile.
type NsRunning = Arc<Mutex<HashMap<String, bool>>>;

async fn ns_sync(d: Arc<Daemon>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    // What syncing and answering freed goes back to the system now and then
    // (an allocator keeps freed memory otherwise).
    let mut trimmed = Instant::now();
    // Each library syncs on its own: one with a long merge (95 000 records
    // newly kept took half an hour on a NAS), or peers that time out one
    // after another, no longer holds every other library back. A wake while
    // a library's round runs asks it for one more round when that one ends.
    let running: NsRunning = Arc::new(Mutex::new(HashMap::new()));
    loop {
        tokio::select! {
            _ = d.ns_wake.notified() => {}
            _ = tick.tick() => {}
        }
        if trimmed.elapsed() > Duration::from_secs(300) {
            trim_memory();
            trimmed = Instant::now();
        }
        for ns in d.store.ns_names().unwrap_or_default() {
            {
                let mut r = running.lock().unwrap();
                if let Some(again) = r.get_mut(&ns) {
                    *again = true;
                    continue;
                }
                r.insert(ns.clone(), false);
            }
            tokio::spawn(ns_sync_one(d.clone(), running.clone(), ns));
        }
    }
}

/// Runs the future `make` gives on a thread of its own, with its own runtime
/// and a marker naming `what` while it runs; it's dropped at its next wait
/// once `stop` says so (a stopping daemon's store work then ends).
fn round_on_own_thread<F, M, S>(what: &'static str, make: M, stop: S) -> std::thread::JoinHandle<()>
where
    M: FnOnce() -> F + Send + 'static,
    F: std::future::Future,
    S: Fn() -> bool + Send + 'static,
{
    let marker = busy(what);
    std::thread::Builder::new()
        .name(what.into())
        .stack_size(16 << 20)
        .spawn(move || {
            let _marker = marker;
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            rt.block_on(async move {
                let work = make();
                tokio::pin!(work);
                let mut check = tokio::time::interval(Duration::from_millis(200));
                loop {
                    tokio::select! {
                        _ = &mut work => return,
                        _ = check.tick() => {
                            if stop() {
                                return;
                            }
                        }
                    }
                }
            });
        })
        .expect("round thread")
}

/// Library `ns`'s sync rounds, until no further round was asked for.
async fn ns_sync_one(d: Arc<Daemon>, running: NsRunning, ns: String) {
    // A panic in a round still frees the library for the next one.
    struct Done(NsRunning, String);
    impl Drop for Done {
        fn drop(&mut self) {
            if let Ok(mut r) = self.0.lock() {
                r.remove(&self.1);
            }
        }
    }
    let done = Done(running, ns.clone());
    loop {
        if stopping() {
            break;
        }
        // A round on a thread of its own, with its own runtime: a merge's
        // store work (minutes of disk writes on a big library) blocks that
        // thread, not a worker the network and the API run on; and the
        // daemon's runtime stopping doesn't pull its timers away mid-round
        // (it ends at its next wait once the daemon stops).
        let (d2, ns2) = (d.clone(), ns.clone());
        let round = round_on_own_thread("library sync", move || async move { ns_round(&d2, &ns2).await }, stopping);
        let _ = tokio::task::spawn_blocking(move || round.join()).await;
        let again = {
            let mut r = done.0.lock().unwrap();
            match r.get_mut(&ns) {
                Some(a) if *a => {
                    *a = false;
                    true
                }
                _ => false,
            }
        };
        if !again {
            break; // `done` frees the library
        }
    }
}

async fn ns_round(d: &Daemon, ns: &str) {
    // Each step named while it runs: a stopping daemon says which one it
    // waits for ("library sync" alone: the round's thread, its steps done).
    let step = busy("library sync: upgrade");
    upgrade(d, ns);
    drop(step);
    // A storage-less node's own chain after a restart: back from the
    // nodes holding its files first. Until then, nothing is merged
    // (or checkpointed) from the part of it that is here.
    if own_chain_missing(d, ns) {
        let due = d.own_tried.lock().unwrap().get(ns).is_none_or(|t| t.elapsed() > Duration::from_secs(600));
        if due && let Err(e) = { let _step = busy("library sync: own chain"); restore_own(d, ns).await } {
            d.own_tried.lock().unwrap().insert(ns.to_string(), Instant::now());
            eprintln!("library {ns}: own chain: {e}");
        }
        if own_chain_missing(d, ns) && d.store.ns_peers(ns).unwrap_or_default().is_empty() {
            return;
        }
    }
    if let Err(e) = { let _step = busy("library sync: checkpoint"); publish_checkpoint(d, ns).await } {
        eprintln!("library {ns}: checkpoint: {e}");
    }
    if let Err(e) = { let _step = busy("library sync: index"); publish_index(d, ns, false).await } {
        eprintln!("library {ns}: index: {e}");
    }
    if let Err(e) = { let _step = busy("library sync: fetch and merge"); sync_ns(d, ns).await } {
        eprintln!("library {ns}: {e}");
    }
    if let Err(e) = { let _step = busy("library sync: records"); hold_records_if_small(d, ns).await } {
        eprintln!("library {ns}: records: {e}");
    }
    if let Err(e) = { let _step = busy("library sync: member nodes"); member_nodes(d, ns).await } {
        eprintln!("library {ns}: member nodes: {e}");
    }
}

/// The largest state tree (its records, not their content) a lazily held
/// library takes whole by itself.
const LAZY_RECORDS_MAX: u64 = 64 << 20;

/// A lazily held library whose records are few enough is held with all its
/// records, its content still fetched as it's read. Lazy, a library started
/// from a grant holder's checkpoint held only the records changed since:
/// a folder listed or a query without a blind index found nothing (music
/// joined from an announce on a tablet: 13,056 records, 6 shown,
/// 2026-11-28). Tried once per checkpoint; one too large stays lazy.
async fn hold_records_if_small(d: &Daemon, ns: &str) -> Result<(), String> {
    static TRIED: Mutex<Option<HashMap<String, Cid>>> = Mutex::new(None);
    if d.no_storage || ns.starts_with("ch-") || !d.store.ns_lazy(ns).map_err(|e| e.to_string())? {
        return Ok(());
    }
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(()) };
    if TRIED.lock().unwrap().as_ref().and_then(|t| t.get(ns)) == Some(&file.root) {
        return Ok(());
    }
    let cp = manifest::read_all(&*d.store, &file)
        .map_err(|e| e.to_string())
        .and_then(|b| Checkpoint::decode(&b).map_err(|e| e.to_string()))?;
    let Some(root) = cp.state else { return Ok(()) };
    let mut fetched: Vec<Cid> = Vec::new();
    let mut bytes = 0u64;
    let mut complete = prolly::missing(&*d.store, &root).map_err(|e| e.to_string())?.is_empty();
    'peers: for peer in d.store.ns_peers(ns).map_err(|e| e.to_string())? {
        if complete {
            break;
        }
        let Ok(link) = d.link_to(&peer).await else { continue };
        loop {
            let missing = prolly::missing(&*d.store, &root).map_err(|e| e.to_string())?;
            if missing.is_empty() {
                complete = true;
                break 'peers;
            }
            if bytes > LAZY_RECORDS_MAX {
                break 'peers;
            }
            let Ok(round) = seek_round(&d.transport, link, &missing, false, Duration::from_secs(60)).await else { continue 'peers };
            if round.got.is_empty() {
                continue 'peers;
            }
            for (i, ct, _) in round.got {
                bytes += ct.len() as u64;
                d.store.insert(&missing[i].0, &ct, tier::PINNED).map_err(|e| e.to_string())?;
                fetched.push(missing[i].0);
            }
        }
    }
    TRIED.lock().unwrap().get_or_insert_with(HashMap::new).insert(ns.to_string(), file.root);
    if !complete {
        // Too large (or no peer had it all): lazy it stays, and what was
        // fetched for it isn't kept.
        d.store.release_chunks(&fetched).map_err(|e| e.to_string())?;
        if bytes > LAZY_RECORDS_MAX {
            println!("library {ns}: records over {} MB: held lazily", LAZY_RECORDS_MAX >> 20);
        }
        return Ok(());
    }
    begin_holding_whole(d, ns)?;
    let link = match d.store.ns_peers(ns).map_err(|e| e.to_string())?.first() {
        Some(p) => d.link_to(p).await.ok().map(|l| (*p, l)),
        None => None,
    };
    // Every node of the state is here: the checkpoint loads without a peer.
    let installed = match link {
        Some((peer, link)) => install_checkpoint(d, ns, &peer, link, &file).await,
        None => Err("no peer".into()),
    };
    if let Err(e) = installed {
        d.store.set_ns_lazy(ns, true).map_err(|e| e.to_string())?;
        d.ns_cache.lock().unwrap().remove(ns);
        return Err(format!("state fetched but not loaded: {e}"));
    }
    materialize(d, ns)?;
    println!(
        "library {ns}: all {} record(s) here now ({} KB of state), content fetched as it's read",
        d.store.record_count(ns).map_err(|e| e.to_string())?,
        bytes >> 10
    );
    d.ns_wake.notify_one();
    Ok(())
}

/// The first step of making lazily held library `ns` whole: from here its
/// checkpoint is installed as a whole library's, its state built aside from
/// the checkpoint's whole tree and swapped in.
/// It is whole only from that swap on (in the swap's transaction): until
/// then it isn't checkpointed, and a restart finds it lazy again (review
/// C1: a crash in between left a partial state taken for a whole one).
fn begin_holding_whole(d: &Daemon, ns: &str) -> Result<(), String> {
    d.store.begin_whole(ns).map_err(|e| e.to_string())
}

/// This node's `vork.node` address.
fn own_node(d: &Daemon) -> Result<PeerId, String> {
    Ok(parse_peers(std::slice::from_ref(&d.node_hex))?[0])
}

/// Members know each other's nodes (ADR-0022): this node's address is in the
/// library (written once it may write, and again if it changed), and every
/// member's node is a peer to sync with, not just the one this node joined
/// through. A member whose only peer loses its path still syncs through the
/// others.
async fn member_nodes(d: &Daemon, ns: &str) -> Result<(), String> {
    let merged = materialize(d, ns)?;
    let own = own_writer(d, ns)?;
    let node = own_node(d)?;
    if merged.writers.get(&own).is_some_and(|r| r.contains(&Right::Write)) && merged.nodes.get(&own) != Some(&node) {
        write_ops(d, ns, vec![Op::Node(node)]).await?;
    }
    let known = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
    let new: Vec<PeerId> = merged
        .nodes
        .iter()
        .filter(|(w, n)| **w != own && **n != node && !known.contains(n) && merged.writers.contains_key(*w))
        .map(|(_, n)| *n)
        .collect();
    if !new.is_empty() {
        d.store.add_ns_peers(ns, &new).map_err(|e| e.to_string())?;
        eprintln!("library {ns}: {} more member node(s) to sync with", new.len());
    }
    Ok(())
}

async fn sync_ns(d: &Daemon, ns: &str) -> Result<(), String> {
    let peers = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
    if peers.is_empty() {
        return Ok(());
    }
    let _progress = ProgressDone(d, ns);
    let (addr, own) = (current_addr(d, ns)?, own_writer(d, ns)?);
    let ns_id = addr.ns_id();
    let mut changed = false;
    // A member that joined starts from the latest checkpoint of a writer
    // holding `grant` (ADR-0018): the creator's chain is searched first, other
    // grant holders once the merged grants show them. Chains are then fetched
    // back only to the checkpoint's frontier, the history before it only if
    // a rebuild (or verification) needs it.
    let mut seeking = d.ns_seeking.lock().unwrap().contains(ns) && d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.is_none();
    let mut searched: std::collections::BTreeSet<[u8; 32]> = std::collections::BTreeSet::new();
    let needs_history = d.store.merge_meta(ns).map_err(|e| e.to_string())?.is_some_and(|m| m.needs_history);
    let fetch_whole = ns_entry_get(d, ns).is_some_and(|e| e.lock().unwrap().fetch_whole);
    let (whole, verify) = (needs_history || fetch_whole, needs_history && !fetch_whole);
    let mut floors = if whole { HashMap::new() } else { checkpoint_floors(d, ns) };
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    let mut advanced = false;
    // A peer answered for the library this round.
    let mut answered = false;
    let trace = std::env::var_os("VORKD_TRACE_SYNC").is_some();
    for peer in peers {
        let link = match d.link_to(&peer).await {
            Ok(l) => l,
            Err(e) => {
                if !e.starts_with(DOWN) || trace {
                    eprintln!("library {ns}: <{}> unreachable: {e}", hex(&peer));
                }
                continue;
            }
        };
        // Writers known so far: the creator, the merged grants, heads already held.
        let merged = materialize(d, ns)?;
        let mut writers: std::collections::BTreeSet<[u8; 32]> = merged.writers.keys().copied().collect();
        writers.insert(addr.writer);
        writers.extend(d.store.writer_heads(&ns_id).map_err(|e| e.to_string())?.iter().map(|h| h.writer));
        writers.remove(&own);
        // The creator first, then other grant holders, then the rest.
        let holds_grant = |w: &[u8; 32]| *w == addr.writer || merged.writers.get(w).is_some_and(|r| r.contains(&Right::Grant));
        let mut writers: Vec<[u8; 32]> = writers.into_iter().collect();
        writers.sort_by_key(|w| (*w != addr.writer, !holds_grant(w)));
        let gaps = chains_with_gaps(d, ns);
        for w in writers {
            let raw = match d.ask(link, HEAD_ENDPOINT, [ns_id.as_slice(), &w].concat()).await {
                Ok(r) => {
                    saw_ns(d, ns);
                    answered = true;
                    r
                }
                Err(e) => {
                    d.drop_link(&peer);
                    eprintln!("library {ns}: <{}>: {e}", hex(&peer));
                    break;
                }
            };
            // No head here: an empty reply (Prns may deliver it as a short placeholder).
            if raw.len() != vork_core::channel::HEAD_LEN {
                if trace {
                    eprintln!("library {ns}: <{}> has no head of writer {}…", hex(&peer), &hex(&w)[..12]);
                }
                continue;
            }
            let mut head = Head::decode(&raw).map_err(|e| format!("bad head: {e}"))?;
            let mut raw = raw;
            if head.ns_id != ns_id || head.writer != w {
                continue;
            }
            let known = d.store.writer_head(&ns_id, &w).map_err(|e| e.to_string())?;
            let known_seq = known.as_ref().and_then(|k| Head::decode(&k.head).ok()).map(|k| k.seq);
            if trace {
                eprintln!("library {ns}: <{}> has writer {}… at {}, here {known_seq:?}", hex(&peer), &hex(&w)[..12], head.seq);
            }
            if known_seq.is_some_and(|k| k >= head.seq) && !whole && !gaps.contains(&w) {
                continue; // nothing newer (and never go back)
            }
            let keys = d.store.ns_keys(ns).map_err(|e| e.to_string())?;
            let open_with = |h: &Head| keys.iter().rev().find_map(|k| h.commit_seed(&ChannelAddr { writer: addr.writer, read_key: *k }).ok().map(|s| (s, *k)));
            let mut opened = open_with(&head);
            if opened.is_none() {
                // The latest version is under a key not held here: ask for this
                // writer's latest head under a key that is. A rotation's rekey is
                // in the last commit under the old key (ADR-0017).
                for k in keys.iter().rev() {
                    let Ok(r) = d.ask(link, HEAD_ENDPOINT, [ns_id.as_slice(), &w, &key_id(k)].concat()).await else { break };
                    let Some(h) = (r.len() == vork_core::channel::HEAD_LEN).then(|| Head::decode(&r).ok()).flatten() else { continue };
                    if h.ns_id == ns_id && h.writer == w && known_seq.is_none_or(|s| h.seq > s) && let Some(o) = open_with(&h) {
                        (head, raw, opened) = (h, r, Some(o));
                        break;
                    }
                }
            }
            let Some((seed, used_key)) = opened else {
                eprintln!("library {ns}: can't read writer {}…'s version {}: its read key wasn't given to this node (revoked?)", &hex(&w)[..12], head.seq);
                continue;
            };
            d.store.set_key_head(&ns_id, &w, &key_id(&used_key), &raw).map_err(|e| e.to_string())?;
            let walk = if whole {
                Walk::Whole
            } else if seeking && holds_grant(&w) {
                Walk::ToCheckpoint
            } else {
                Walk::ToHeld
            };
            // A peer may relay a writer's chain without holding its checkpoint:
            // then try the next writer, and this one again from the next peer.
            let held_to = if gaps.contains(&w) { None } else { known.as_ref().map(|k| k.commit.0) };
            if gaps.contains(&w) {
                println!("library {ns}: writer {}…'s chain here has a gap; fetching it again", &hex(&w)[..12]);
            }
            // How many commits are coming, when it's known: from the version held to this one.
            let expect = if walk == Walk::ToHeld { known_seq.map(|k| head.seq.saturating_sub(k)) } else { None };
            let got = match fetch_chain(d, link, &addr, (head.commit, seed), &w, floors.get(&w).copied(), held_to, walk, Some((ns, expect))).await {
                Ok(got) => got,
                Err(e) => {
                    eprintln!("library {ns}: writer {}… from <{}>: {e}", &hex(&w)[..12], hex(&peer));
                    continue;
                }
            };
            if walk == Walk::ToCheckpoint {
                searched.insert(w);
            }
            if let Some(cp) = got.checkpoint {
                if let Err(e) = install_checkpoint(d, ns, &peer, link, &cp).await {
                    eprintln!("library {ns}: checkpoint {cp} from <{}>: {e}", hex(&peer));
                    searched.remove(&w);
                    continue;
                }
                let by = if w == addr.writer { "the creator".to_string() } else { format!("grant holder {}…", &hex(&w)[..12]) };
                println!("library {ns}: starting from the checkpoint of {by}: {cp}");
                seeking = false;
                d.ns_seeking.lock().unwrap().remove(ns);
                floors = checkpoint_floors(d, ns);
                d.ns_wake.notify_one(); // the checkpoint names the other writers: fetch them next
            }
            d.store
                .set_writer_head(&ns_id, &vork_store::WriterHead { writer: w, head: raw, commit: (head.commit, seed) })
                .map_err(|e| e.to_string())?;
            println!(
                "library {ns}: writer {}… at version {} from <{}> ({} commit(s) fetched; walk ended {})",
                &hex(&w)[..12],
                head.seq,
                hex(&peer),
                got.commits,
                got.stopped
            );
            changed = true;
        }
        if lazy && !seeking && !advanced {
            match advance_lazy(d, ns, &peer, link).await {
                Ok(Some(file)) => {
                    println!("library {ns}: moved to a newer checkpoint, {file} (held lazily: none of its own)");
                    advanced = true;
                    changed = true;
                    floors = checkpoint_floors(d, ns);
                }
                Ok(None) => {}
                Err(e) => eprintln!("library {ns}: newer checkpoint from <{}>: {e}", hex(&peer)),
            }
        }
    }
    // Joined, but a checkpoint was here already (the join's own first
    // commit made one), so there was nothing to seek: the first sync is
    // over once a peer has answered. (It used to stay "looking for its
    // state" for good.)
    if !seeking && answered && d.ns_seeking.lock().unwrap().remove(ns) {
        println!("library {ns}: first sync done");
    }
    if seeking {
        // Every grant holder known after this round has been searched: no
        // checkpoint to start from, the whole history it is.
        let merged = materialize(d, ns)?;
        let holders: Vec<[u8; 32]> = merged.writers.iter().filter(|(_, r)| r.contains(&Right::Grant)).map(|(w, _)| *w).collect();
        if holders.iter().all(|w| searched.contains(w) || *w == own) && searched.contains(&addr.writer) {
            d.ns_seeking.lock().unwrap().remove(ns);
            println!("library {ns}: no grant holder has named a checkpoint; using the whole history");
        } else if !searched.is_empty() {
            d.ns_wake.notify_one(); // grant holders learned this round: search their chains next
        }
    }
    if whole {
        // The history is here now (as far as peers had it): check the
        // checkpoint against it, then rebuild from it.
        // (`ns verify` checks on its own and reports the result.)
        let mut rebuilt = false;
        if verify && d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.is_some() {
            match verify_checkpoint(d, ns) {
                Ok((ok, detail)) => {
                    rebuilt = !ok;
                    println!("library {ns}: {detail}");
                }
                Err(e) => println!("library {ns}: checkpoint not verified: {e}"),
            }
        }
        if let Some(e) = ns_entry_get(d, ns) {
            e.lock().unwrap().fetch_whole = false;
        }
        if needs_history && !rebuilt {
            // Still marked, so a history that didn't come (peers lack it)
            // builds from what's here rather than asking again; the swap
            // clears the mark (ADR-0042 §12).
            if rebuild(d, ns, false)? == Rebuilt::AwaitsCheckpoint {
                d.store.set_needs_history(ns, false).map_err(|e| e.to_string())?;
            }
        }
        changed = true;
    }
    if changed && d.store.ns_lazy(ns).map_err(|e| e.to_string())? {
        let n = fill_lazy(d, ns).await?;
        if n > 0 {
            println!("library {ns}: fetched {n} state node(s) for records changed since the checkpoint");
        }
    }
    if changed {
        let keys_before = d.store.ns_keys(ns).map_err(|e| e.to_string())?.len();
        let merged = materialize(d, ns)?;
        if d.store.ns_keys(ns).map_err(|e| e.to_string())?.len() > keys_before {
            d.ns_wake.notify_one(); // a new read key: newer versions may be readable now
        }
        // Content kept on this device: pulled now, released when no longer kept.
        let records = d.store.records(ns).map_err(|e| e.to_string())?;
        apply_keep(d, ns, &records)?;
        println!("library {ns}: merged, {} record(s), {} writer(s)", records.len(), merged.writers.len());
    }
    Ok(())
}

/// Writers whose chain held here has a gap: it doesn't reach back to its
/// start or to the checkpoint's frontier (an interrupted fetch, or one by an
/// older version that trusted any held commit). Their next fetch ignores the
/// last head marker and walks back until the gap is filled.
fn chains_with_gaps(d: &Daemon, ns: &str) -> std::collections::HashSet<[u8; 32]> {
    ns_entry_get(d, ns).map(|e| e.lock().unwrap().gaps.clone()).unwrap_or_default()
}

/// Where the local checkpoint's frontier is, per writer: chain walks stop there.
fn checkpoint_floors(d: &Daemon, ns: &str) -> HashMap<[u8; 32], Cid> {
    d.store
        .ns_checkpoint(ns)
        .ok()
        .flatten()
        .and_then(|f| manifest::read_all(&*d.store, &f).ok())
        .and_then(|b| Checkpoint::decode(&b).ok())
        .map(|cp| cp.frontier.iter().map(|f| (f.writer, f.commit)).collect())
        .unwrap_or_default()
}

/// Checks the library's checkpoint against its history (ADR-0018):
/// replays every chain up to the checkpoint's frontier and compares the
/// result with the checkpoint, exactly. A checkpoint that doesn't match is
/// dropped and the library rebuilt from the history. Needs the history
/// up to the frontier here (`vork library verify` fetches it).
fn verify_checkpoint(d: &Daemon, ns: &str) -> Result<(bool, String), String> {
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else {
        return Ok((true, "no checkpoint here: the state is replayed from the whole history".into()));
    };
    let (creator, _) = d.store.ns_info(ns).map_err(|e| e.to_string())?.ok_or_else(|| format!("no library {ns}"))?;
    let cp = manifest::read_all(&*d.store, &file)
        .map_err(|e| e.to_string())
        .and_then(|b| Checkpoint::decode(&b).map_err(|e| e.to_string()))?;
    let (_, _, walked) = chains(d, ns, true)?;
    let mut upto: std::collections::BTreeMap<[u8; 32], Vec<WriterCommit>> = std::collections::BTreeMap::new();
    let mut problem = None;
    for f in &cp.frontier {
        let short = &hex(&f.writer)[..12];
        let chain = walked.get(&f.writer).map(Vec::as_slice).unwrap_or_default();
        if chain.first().map(|(seq, _, _)| *seq) != Some(1) {
            return Err(format!("writer {short}…'s history isn't all here yet"));
        }
        let Some(at) = chain.iter().position(|(seq, _, _)| *seq == f.seq) else {
            return Err(format!("writer {short}…'s chain here doesn't reach version {}", f.seq));
        };
        if chain[at].1 != f.commit {
            problem = Some("a frontier commit differs from the chain's");
        }
        upto.insert(f.writer, chain[..=at].iter().map(|(_, _, c)| (**c).clone()).collect());
    }
    let commits: usize = upto.values().map(Vec::len).sum();
    if problem.is_none() {
        problem = cp.check(&*d.store, &creator, &upto, now_ms()).map_err(|e| e.to_string())?;
    }
    match problem {
        None => Ok((true, format!("checkpoint {file} matches the history: {commits} commit(s) replayed"))),
        Some(p) => {
            // Don't use it: rebuild from the history, and make a checkpoint of our own.
            d.store.remove_ns_checkpoint(ns).map_err(|e| e.to_string())?;
            rebuild(d, ns, false)?;
            Ok((false, format!("checkpoint {file} does NOT match the history ({p}); dropped, rebuilding from the history")))
        }
    }
}

/// How far back a chain walk goes.
#[derive(Clone, Copy, PartialEq)]
enum Walk {
    /// Back to the writer's last head fetched completely (`held_to`), or to
    /// its start. Commits already held are walked through, not trusted: an
    /// interrupted fetch leaves newer commits here without the older ones.
    ToHeld,
    /// Like `ToHeld`, but on the first checkpoint operation found, fetch the
    /// checkpoint and go back only to its frontier for this writer.
    ToCheckpoint,
    /// Through held commits too, to the start (history skipped by a checkpoint).
    Whole,
}

struct ChainFetch {
    commits: usize,
    checkpoint: Option<FileRef>,
    /// Why the walk ended (for the log).
    stopped: String,
}

/// Fetches a writer's commits (and their operations files) back from `last`,
/// as far as `walk` says, never past `floor` (a checkpoint's frontier) or
/// `held_to` (the head last fetched completely: everything before it is here).
/// Kept pinned and served to other members.
#[allow(clippy::too_many_arguments)]
async fn fetch_chain(
    d: &Daemon,
    link: LinkId,
    addr: &ChannelAddr,
    last: (Cid, vork_core::Seed),
    writer: &[u8; 32],
    mut floor: Option<Cid>,
    held_to: Option<Cid>,
    walk: Walk,
    // The library, for its progress, and how many commits are expected.
    shown: Option<(&str, Option<u64>)>,
) -> Result<ChainFetch, String> {
    let step = match walk {
        Walk::ToCheckpoint => "Looking for where its history starts",
        Walk::Whole => "Fetching its whole history",
        Walk::ToHeld => "Fetching its changes",
    };
    let _progress = shown.map(|(ns, _)| ProgressDone(d, ns));
    let mut next = Some(last);
    let mut out = ChainFetch { commits: 0, checkpoint: None, stopped: "at the chain's start".into() };
    let mut seq = None;
    while let Some((cid, seed)) = next {
        if walk != Walk::Whole && (Some(cid) == floor || Some(cid) == held_to) {
            let at = if Some(cid) == floor { "checkpoint frontier" } else { "last complete head" };
            out.stopped = format!("at the {at}, below version {}", seq.map_or("?".into(), |s: u64| s.to_string()));
            break;
        }
        let ct = match d.store.fetch(&cid).map_err(|e| e.to_string())? {
            Some(ct) => {
                // Held already, but older commits may not be (an interrupted
                // fetch): walk through it. Still looking for a checkpoint: look
                // at it too (an earlier peer may have lacked the checkpoint file).
                let c = Commit::decode(&open(&cid, &seed, &ct).map_err(|e| e.to_string())?, addr).map_err(|e| e.to_string())?;
                seq = Some(c.seq);
                if manifest::read_all(&*d.store, &c.root).is_ok() && !(walk == Walk::ToCheckpoint && out.checkpoint.is_none()) {
                    next = c.prev;
                    continue;
                }
                ct
            }
            None => {
                let round = seek_round(&d.transport, link, &[(cid, seed)], false, Duration::from_secs(60)).await?;
                round.got.into_iter().next().map(|(_, ct, _)| ct).ok_or("peer lacks a commit of this chain")?
            }
        };
        let commit = Commit::decode(&open(&cid, &seed, &ct).map_err(|e| e.to_string())?, addr).map_err(|e| e.to_string())?;
        if commit.writer != *writer {
            return Err("commit by another writer in this chain".into());
        }
        // Its operations file lost everywhere, as the writer said in a later
        // commit: walked past, nothing to fetch.
        let lost = manifest::read_all(&*d.store, &commit.root).is_err() && declared_lost(d, addr, last, &cid).contains(&cid);
        if !lost && manifest::read_all(&*d.store, &commit.root).is_err() {
            fetch_file(&d.transport, &[link], &commit.root, FetchOpts::default(), &mut CacheTier(&d.store))
                .await
                .map_err(|e| e.to_string())?;
        }
        // Keep this writer's history here and pass it on to other members.
        d.store.insert(&cid, &ct, tier::PINNED).map_err(|e| e.to_string())?;
        let mut keep = vec![(cid, ChunkToken::for_seed(&seed))];
        if !lost {
            keep.extend(file_chunks(&d.store, &commit.root)?);
        }
        for (c, _) in &keep {
            if let Some(t) = d.store.tier(c).map_err(|e| e.to_string())? {
                d.store.set_tier(c, t | tier::PINNED).map_err(|e| e.to_string())?;
            }
        }
        d.store.register_serving(&keep).map_err(|e| e.to_string())?;
        out.commits += 1;
        if let Some((ns, expect)) = shown {
            progress(d, ns, step, out.commits as u64, expect.map(|e| e.max(out.commits as u64)));
        }
        if walk == Walk::ToCheckpoint && out.checkpoint.is_none() {
            let ops = manifest::read_all(&*d.store, &commit.root).ok().and_then(|b| OpsFile::decode(&b).ok());
            if let Some(f) = ops.and_then(|o| o.ops.iter().rev().find_map(|op| if let Op::Checkpoint(f) = op { Some(*f) } else { None })) {
                if manifest::read_all(&*d.store, &f).is_err() {
                    fetch_file(&d.transport, &[link], &f, FetchOpts::default(), &mut CacheTier(&d.store))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let cp = manifest::read_all(&*d.store, &f)
                    .map_err(|e| e.to_string())
                    .and_then(|b| Checkpoint::decode(&b).map_err(|e| format!("bad checkpoint: {e}")))?;
                floor = cp.frontier.iter().find(|x| x.writer == *writer).map(|x| x.commit);
                out.checkpoint = Some(f);
            }
        }
        next = commit.prev;
    }
    Ok(out)
}

/// The commits a writer declared lost (`Op::Lost`) in its commits held here
/// from `last` down to `below` (only a later commit can name one).
fn declared_lost(d: &Daemon, addr: &ChannelAddr, last: (Cid, vork_core::Seed), below: &Cid) -> std::collections::HashSet<Cid> {
    let mut out = std::collections::HashSet::new();
    let mut next = Some(last);
    while let Some((cid, seed)) = next {
        if cid == *below {
            break;
        }
        let Some(commit) = local_commit(d, addr, &cid, &seed) else { break };
        if let Some(ops) = local_ops(d, &commit.root) {
            out.extend(ops.ops.iter().filter_map(|op| if let Op::Lost(c) = op { Some(*c) } else { None }));
        }
        next = commit.prev;
    }
    out
}

fn local_commit(d: &Daemon, addr: &ChannelAddr, cid: &Cid, seed: &vork_core::Seed) -> Option<Commit> {
    let ct = d.store.fetch(cid).ok().flatten()?;
    Commit::decode(&open(cid, seed, &ct).ok()?, addr).ok()
}

/// Hooks for tests, per thread.
#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;
    thread_local! {
        /// Called in a lazy join after it lets the turn go.
        pub static AFTER_JOIN_YIELD: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
        /// Called just before a checkpoint becomes the library's.
        pub static BEFORE_CHECKPOINT_SET: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
    }
    pub fn before_checkpoint_set() {
        let hook = BEFORE_CHECKPOINT_SET.with(|h| h.borrow_mut().take());
        if let Some(mut f) = hook {
            f();
            BEFORE_CHECKPOINT_SET.with(|h| *h.borrow_mut() = Some(f));
        }
    }
    pub fn after_join_yield() {
        let hook = AFTER_JOIN_YIELD.with(|h| h.borrow_mut().take());
        if let Some(mut f) = hook {
            f();
            AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = Some(f));
        }
    }
}

/// Counts kept per thread for tests: operations files read, and rebuilds.
#[cfg(test)]
mod counts {
    use std::cell::Cell;
    thread_local! {
        pub static OPS_READS: Cell<u64> = const { Cell::new(0) };
        pub static REBUILDS: Cell<u64> = const { Cell::new(0) };
        /// The most operations a rebuild held in memory at once.
        pub static REBUILD_HELD: Cell<u64> = const { Cell::new(0) };
    }
    pub fn bump(c: &'static std::thread::LocalKey<Cell<u64>>) {
        c.with(|c| c.set(c.get() + 1));
    }
    pub fn peak(c: &'static std::thread::LocalKey<Cell<u64>>, n: u64) {
        c.with(|c| c.set(c.get().max(n)));
    }
    pub fn get(c: &'static std::thread::LocalKey<Cell<u64>>) -> u64 {
        c.with(Cell::get)
    }
}

fn local_ops(d: &Daemon, root: &FileRef) -> Option<OpsFile> {
    #[cfg(test)]
    counts::bump(&counts::OPS_READS);
    manifest::read_all(&*d.store, root).ok().filter(|b| OpsFile::is_ops(b)).and_then(|b| OpsFile::decode(&b).ok())
}

/// Takes a fetched checkpoint (from `peer`, over `link`) as this node's
/// starting point: fetches its state tree, checks that it loads, keeps it
/// and resumes from it. Not one that disagrees with this node's own at the
/// same frontier (ADR-0042, "Repair": the library is rebuilt instead).
async fn install_checkpoint(d: &Daemon, ns: &str, peer: &PeerId, link: LinkId, file: &FileRef) -> Result<(), String> {
    // Called outside a sync too: its progress goes with it.
    let _progress = ProgressDone(d, ns);
    if d.store.ns_info(ns).map_err(|e| e.to_string())?.is_none() {
        return Err(format!("no library {ns}"));
    }
    let cp = manifest::read_all(&*d.store, file)
        .map_err(|e| e.to_string())
        .and_then(|b| Checkpoint::decode(&b).map_err(|e| e.to_string()))?;
    if peer_checkpoint_differs(d, ns, peer, &cp) {
        return Err("it differs from this node's own at the same frontier".into());
    }
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    if let Some(root) = cp.state.filter(|_| !lazy) {
        // The tree's parts come a level at a time: the total grows to the
        // real one as each level names the next.
        let mut got = 0u64;
        loop {
            let missing = prolly::missing(&*d.store, &root).map_err(|e| e.to_string())?;
            if missing.is_empty() {
                break;
            }
            progress(d, ns, "Fetching its records", got, Some(got + missing.len() as u64));
            let round = seek_round(&d.transport, link, &missing, false, Duration::from_secs(60)).await?;
            if round.got.is_empty() {
                return Err("peer lacks part of the checkpoint's state".into());
            }
            got += round.got.len() as u64;
            for (i, ct, _) in round.got {
                d.store.insert(&missing[i].0, &ct, tier::PINNED).map_err(|e| e.to_string())?;
            }
        }
    }
    progress(d, ns, "Reading its records", 0, None);
    adopt_checkpoint(d, ns, &cp, file)
}

/// Makes checkpoint `cp` (its file `file`) library `ns`'s state and its
/// checkpoint. Its chunks are pinned and served first: the library's
/// checkpoint is never one that may be evicted (a lazily held library whose
/// checkpoint is gone would replay its chains). Not taken, the file's own
/// chunks are let go again.
fn adopt_checkpoint(d: &Daemon, ns: &str, cp: &Checkpoint, file: &FileRef) -> Result<(), String> {
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    let chunks = if lazy { manifest_chunks(&d.store, file)? } else { file_chunks(&d.store, file)? };
    for (c, _) in &chunks {
        if let Some(t) = d.store.tier(c).map_err(|e| e.to_string())? {
            d.store.set_tier(c, t | tier::PINNED).map_err(|e| e.to_string())?;
        }
    }
    d.store.register_serving(&chunks).map_err(|e| e.to_string())?;
    let taken = take_checkpoint(d, ns, cp, Some(file)).and_then(|_| set_checkpoint(d, ns, file));
    if taken.is_err() && d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.as_ref() != Some(file) {
        let keep: std::collections::HashSet<Cid> = match d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? {
            Some(current) => manifest_chunks(&d.store, &current)?.into_iter().map(|(c, _)| c).collect(),
            None => Default::default(),
        };
        let mine: Vec<Cid> = manifest_chunks(&d.store, file)?.into_iter().map(|(c, _)| c).filter(|c| !keep.contains(c)).collect();
        d.store.release_chunks(&mine).map_err(|e| e.to_string())?;
    }
    taken
}

/// Makes `file` library `ns`'s checkpoint.
fn set_checkpoint(d: &Daemon, ns: &str, file: &FileRef) -> Result<(), String> {
    #[cfg(test)]
    test_hooks::before_checkpoint_set();
    d.store.set_ns_checkpoint(ns, file).map_err(|e| e.to_string())
}

/// Makes checkpoint `cp` (its tree, or a lazily held library's leaves of
/// it, here) library `ns`'s state. A whole library's is built aside and
/// swapped in (ADR-0042 §11). A lazily held library joins the records of
/// the leaves held here into its state, field by field by stamp, their view
/// with them (§13); one whose state may hold what the checkpoint's control
/// undoes (it waits for a newer checkpoint, or the two control parts aren't
/// each newer than the other's data) starts from those leaves alone, their
/// records' view brought in line and the rest kept.
fn take_checkpoint(d: &Daemon, ns: &str, cp: &Checkpoint, file: Option<&FileRef>) -> Result<(), String> {
    let mut turn = d.merging.enter(ns);
    let arc = ns_entry(d, ns);
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    if lazy && arc.lock().unwrap().control.is_none() && d.store.merge_meta(ns).map_err(|e| e.to_string())?.is_some() {
        load_merge(d, ns, &arc, &mut turn)?;
    }
    // A join is the state only if this one has applied every commit up to
    // the checkpoint's frontier: what a commit in between did, a delete
    // whose tombstone the checkpoint pruned, isn't in its leaves.
    let joinable = {
        let e = arc.lock().unwrap();
        let me = std::thread::current().id();
        lazy && !e.awaiting_checkpoint
            && e.building.is_none_or(|t| t == me)
            && e.control.as_ref().is_some_and(|c| control_joins(c, cp))
            && cp.frontier.iter().all(|f| e.applied.get(&f.writer).is_some_and(|a| a.0 >= f.seq))
    };
    let reset = |turn: &mut startup::Turn<'_>| -> Result<(), String> {
        // Its state becomes the library's (it's checked to load on the way).
        if !reset_from_checkpoint(d, ns, &arc, turn, cp, false)? {
            return Err("checkpoint doesn't load".into());
        }
        Ok(())
    };
    if !joinable {
        return reset(&mut turn);
    }
    // The join lets the turn go between batches: a merge meanwhile may swap
    // another state in (a repair) or find it needs a newer checkpoint. Then
    // what was joined went (partly) into a state no longer in use: start
    // from the checkpoint instead.
    let generation = d.store.merge_meta(ns).map_err(|e| e.to_string())?.map_or(0, |m| m.generation);
    // (A rebuild under way, not swapped in yet, counts: it would replace
    // what's joined. The reset then finds it under way, and asks for one
    // after it, so the checkpoint is tried again.)
    let me = std::thread::current().id();
    let moved = |d: &Daemon| -> bool {
        {
            let e = arc.lock().unwrap();
            if e.awaiting_checkpoint || e.building.is_some_and(|t| t != me) {
                return true;
            }
        }
        d.store.merge_meta(ns).ok().flatten().is_none_or(|m| m.generation != generation || m.building.is_some())
    };
    let mut joined: Result<u64, String> = Ok(0);
    let mut stopped = false;
    let mut buf: Vec<(RecordId, vork_core::ops::StampedRecord)> = Vec::new();
    let read = cp.for_each_present(&*d.store, |id, r| {
        if stopped {
            return;
        }
        buf.push((id, r));
        if buf.len() >= JOIN_BATCH && joined.is_ok() {
            joined = d.store.join_state(ns, buf.drain(..)).map_err(|e| e.to_string());
            turn.yield_to_waiters();
            #[cfg(test)]
            test_hooks::after_join_yield();
            stopped = moved(d) || stopping();
        }
    });
    if let Err(e) = read {
        return Err(format!("checkpoint doesn't load: {e}"));
    }
    joined?;
    if stopping() {
        return Err(STOPPED.into());
    }
    if stopped || moved(d) {
        return reset(&mut turn);
    }
    let count = d.store.join_state(ns, buf.into_iter()).map_err(|e| e.to_string())?;
    // Its control part and frontier join this state's: each writer is
    // applied up to the further of the two.
    let (control, applied, accepted) = {
        let e = arc.lock().unwrap();
        let ours = e.control.as_ref().expect("loaded");
        let mut ops: Vec<(vork_core::ops::Stamp, Op)> = ours.control().to_vec();
        let known: std::collections::HashSet<vork_core::ops::Stamp> = ops.iter().map(|(s, _)| *s).collect();
        ops.extend(cp.control.iter().filter(|(s, _)| !known.contains(s)).cloned());
        let control = Control::new(ours.creator(), ops, ours.high().max(cp.high));
        let mut applied: std::collections::BTreeMap<[u8; 32], (u64, u64, Cid)> = e.applied.iter().map(|(w, a)| (*w, *a)).collect();
        let mut accepted: std::collections::BTreeMap<[u8; 32], (u64, u64)> = e.accepted.iter().map(|(w, a)| (*w, *a)).collect();
        for f in &cp.frontier {
            if applied.get(&f.writer).is_none_or(|a| a.0 < f.seq) {
                applied.insert(f.writer, (f.seq, f.time_ms, f.commit));
                accepted.remove(&f.writer);
            }
        }
        (control, applied, accepted)
    };
    d.store.set_merge_point(ns, &control, applied.clone(), accepted.clone()).map_err(|e| e.to_string())?;
    // The library's checkpoint from here on: a repair after this point
    // starts from it, not from the one the join went beyond.
    if let Some(file) = file {
        set_checkpoint(d, ns, file)?;
    }
    {
        let mut e = arc.lock().unwrap();
        let at = |w: &[u8; 32]| cp.frontier.iter().find(|f| f.writer == *w).map_or(0, |f| f.seq);
        e.since_checkpoint = applied.iter().map(|(w, a)| a.0.saturating_sub(at(w)) as usize).sum();
        e.ops_since_checkpoint = 0;
        e.control = Some(control);
        e.applied = applied.into_iter().collect();
        e.accepted = accepted.into_iter().collect();
        e.scanned.clear();
        e.named = None;
        e.checkpoint_unusable = false;
    }
    ns_changed_records(d, ns, count);
    // What came after its frontier applies now, through the view.
    let up = catch_up(d, ns, &arc, &mut turn, false)?;
    arc.lock().unwrap().caught_up = clean(&up);
    if up.rebuild || up.damaged {
        await_checkpoint(d, ns, &arc);
    } else if up.deferred {
        arc.lock().unwrap().rebuild_due = true;
    }
    Ok(())
}

/// Whether a lazily held library's state, made under control part `ours`,
/// and checkpoint `cp`'s join to what one state made under both would be:
/// each side's control operations the other lacks are no older than the
/// other's data (else one of them would have judged data differently).
fn control_joins(ours: &Control, cp: &Checkpoint) -> bool {
    let theirs: std::collections::HashSet<vork_core::ops::Stamp> = cp.control.iter().map(|(s, _)| *s).collect();
    let mine: std::collections::HashSet<vork_core::ops::Stamp> = ours.control().iter().map(|(s, _)| *s).collect();
    cp.control.iter().all(|(s, _)| mine.contains(s) || ours.high().is_none_or(|h| h <= *s))
        && ours.control().iter().all(|(s, _)| theirs.contains(s) || cp.high.is_none_or(|h| h <= *s))
}

/// A peer's checkpoint checked: library, peer, frontier (encoded).
type PeerCheckKey = (String, PeerId, Vec<u8>);

/// What became of a peer's checkpoint that disagreed with this node's own.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PeerCheck {
    /// A rebuild from the chains was asked for, the library then at this
    /// generation.
    Rebuilding(u32),
    /// It still differed after the rebuild: left as it is.
    Left,
}

/// Whether peer `peer`'s checkpoint `theirs` disagrees with this node's
/// own (ADR-0042, "Repair"): the same frontier and another root. Then one
/// of them is wrong. A lazily held library only refuses it (and says so,
/// once). Any other is rebuilt from its chains, once (through
/// the rebuilds asked for, so one under way doesn't lose it), and its next
/// checkpoint made at once; if that still differs, it says so and leaves it
/// for that peer and frontier (kept in memory: a restart checks once more).
fn peer_checkpoint_differs(d: &Daemon, ns: &str, peer: &PeerId, theirs: &Checkpoint) -> bool {
    let Ok(Some(Ok(own))) = local_checkpoint(d, ns) else { return false };
    if !startup::checkpoints_disagree(&own, theirs) {
        return false;
    }
    let mut at: Vec<&Frontier> = theirs.frontier.iter().collect();
    at.sort_by_key(|f| f.writer);
    let frontier: Vec<u8> = at.iter().flat_map(|f| [&f.writer[..], &f.seq.to_be_bytes(), &f.time_ms.to_be_bytes(), f.commit.as_bytes()].concat()).collect();
    let key = (ns.to_string(), *peer, frontier);
    let generation = d.store.merge_meta(ns).ok().flatten().map_or(0, |m| m.generation);
    let lazy = d.store.ns_lazy(ns).unwrap_or(false);
    let mut checks = d.checkpoint_checks.lock().unwrap();
    // One frontier per library and peer is kept: theirs moves on.
    checks.retain(|(n, p, f), _| n != ns || p != peer || *f == key.2);
    match checks.get(&key).copied() {
        // A lazily held library's own checkpoint is a grant holder's: it
        // doesn't rebuild (it would only wait, its merges stopped), it
        // refuses this one and says so, once.
        None if lazy => {
            println!("{ns}: checkpoint differs from <{}>", hex(peer));
            checks.insert(key, PeerCheck::Left);
        }
        None => {
            println!("{ns}: checkpoint differs from <{}>, rebuilding", hex(peer));
            checks.insert(key, PeerCheck::Rebuilding(generation));
            drop(checks);
            let arc = ns_entry(d, ns);
            let mut e = arc.lock().unwrap();
            e.asked = e.asked.max(Some(Asked::FromChains));
            // Its own next checkpoint at once, to compare again.
            e.since_checkpoint = e.since_checkpoint.max(CHECKPOINT_EVERY);
            drop(e);
            d.ns_wake.notify_one();
        }
        Some(PeerCheck::Rebuilding(g)) if g != generation => {
            println!("{ns}: still differs from <{}> after a rebuild", hex(peer));
            checks.insert(key, PeerCheck::Left);
        }
        // Not rebuilt yet, or left.
        Some(_) => {}
    }
    true
}

/// The checkpoints writers named in their commits after the local
/// checkpoint (writer, sequence number, file): looked for once, then kept
/// up to date as commits apply.
fn named_checkpoints(d: &Daemon, ns: &str) -> Result<Vec<([u8; 32], u64, FileRef)>, String> {
    if let Some(n) = ns_entry(d, ns).lock().unwrap().named.clone() {
        return Ok(n);
    }
    let floors = checkpoint_floors(d, ns);
    let (addr, _, heads) = chain_heads(d, ns)?;
    let mut out = Vec::new();
    for (w, last) in heads {
        walk_back(d, &addr, last, floors.get(&w).copied(), |c, _, file| {
            out.extend(file.ops.iter().filter_map(|op| if let Op::Checkpoint(f) = op { Some((w, c.seq, *f)) } else { None }));
        });
    }
    ns_entry(d, ns).lock().unwrap().named = Some(out.clone());
    Ok(out)
}

/// Moves a lazily held library to a newer checkpoint that a grant holder
/// named in its chain (ADR-0018). A lazy member makes no checkpoint of its
/// own (it doesn't hold the whole state), so without this the chains since
/// the one it joined from grow without end, all of them in memory (the
/// phone's eesti-kohad: 560 commits, 1.6 million operations). Taken once
/// `CHECKPOINT_EVERY` commits have come since, never one behind the current
/// for any writer. The creator's is preferred, then the latest named.
async fn advance_lazy(d: &Daemon, ns: &str, peer: &PeerId, link: LinkId) -> Result<Option<FileRef>, String> {
    // None: joined before any was named, the state built from every commit,
    // so whole: `materialize` makes this node's own first one instead.
    let Some(current) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(None) };
    let decode = |f: &FileRef| manifest::read_all(&*d.store, f).map_err(|e| e.to_string()).and_then(|b| Checkpoint::decode(&b).map_err(|e| format!("bad checkpoint: {e}")));
    let old_frontier = decode(&current)?.frontier;
    let addr = current_addr(d, ns)?;
    let merged = materialize(d, ns)?;
    // The commits applied since the checkpoint.
    let (applied, awaiting) = {
        let e = ns_entry(d, ns);
        let e = e.lock().unwrap();
        (e.applied.clone(), e.awaiting_checkpoint)
    };
    let at = |frontier: &[Frontier], w: &[u8; 32]| frontier.iter().find(|f| f.writer == *w).map_or(0, |f| f.seq);
    // One that waits for a newer checkpoint (ADR-0042 §12) applies nothing
    // meanwhile: any newer one will do.
    if !awaiting && applied.iter().map(|(w, (seq, _, _))| seq.saturating_sub(at(&old_frontier, w))).sum::<u64>() < CHECKPOINT_EVERY as u64 {
        return Ok(None);
    }
    if awaiting {
        // Its merges don't walk the new commits meanwhile: looked for anew.
        ns_entry(d, ns).lock().unwrap().named = None;
    }
    let holds_grant = |w: &[u8; 32]| *w == addr.writer || merged.writers.get(w).is_some_and(|r| r.contains(&Right::Grant));
    let mut named: Option<(bool, u64, FileRef)> = None;
    for (w, seq, f) in named_checkpoints(d, ns)? {
        if holds_grant(&w)
            && f.root != current.root
            && named.as_ref().is_none_or(|(by_creator, at, _)| (w == addr.writer, seq) > (*by_creator, *at))
        {
            named = Some((w == addr.writer, seq, f));
        }
    }
    let Some((_, _, file)) = named else { return Ok(None) };
    if manifest::read_all(&*d.store, &file).is_err() {
        fetch_file(&d.transport, &[link], &file, FetchOpts::default(), &mut CacheTier(&d.store)).await.map_err(|e| e.to_string())?;
    }
    let new = decode(&file)?;
    // One at the current one's frontier that differs from it: one of them
    // is wrong (ADR-0042, "Repair").
    if peer_checkpoint_differs(d, ns, peer, &new) {
        return Ok(None);
    }
    let ahead = new.frontier.iter().any(|f| f.seq > at(&old_frontier, &f.writer));
    let behind = old_frontier.iter().any(|f| at(&new.frontier, &f.writer) < f.seq);
    if !ahead || behind {
        return Ok(None);
    }
    install_checkpoint(d, ns, peer, link, &file).await?;
    // The old one's file is no longer needed here (its state tree's nodes
    // are cache, or shared with the new tree).
    let keep: std::collections::HashSet<Cid> = manifest_chunks(&d.store, &file)?.into_iter().map(|(c, _)| c).collect();
    let gone: Vec<Cid> = manifest_chunks(&d.store, &current)?.into_iter().map(|(c, _)| c).filter(|c| !keep.contains(c)).collect();
    d.store.release_chunks(&gone).map_err(|e| e.to_string())?;
    Ok(Some(file))
}

/// The searchable keys `ns`'s settings records declare (ADR-0019), read
/// through the store's index: only those records, not every one.
fn declared_here(d: &Daemon, ns: &str) -> Result<Vec<String>, String> {
    let term = vork_store::Term::Eq("type".into(), Value::Str(index::SETTINGS_TYPE.into()));
    let settings = d.store.query(ns, std::slice::from_ref(&term)).map_err(|e| e.to_string())?;
    let attrs: Vec<Vec<(String, Value)>> = settings.iter().map(|r| r.attrs.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).collect();
    Ok(index::declared_keys(attrs.iter().map(|a| a.as_slice())))
}

/// Builds the blind index of `ns`'s declared keys and publishes it on the
/// library's index channel (ADR-0019), when the checkpoint changed since
/// the last one (or `force`). Returns the search capability, or None if the
/// library declares no searchable keys.
async fn publish_index(d: &Daemon, ns: &str, force: bool) -> Result<Option<String>, String> {
    if ns.starts_with("ch-") || d.store.ns_lazy(ns).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    if force {
        ns_entry(d, ns).lock().unwrap().since_checkpoint = CHECKPOINT_EVERY;
        materialize(d, ns)?;
    }
    let Some(checkpoint) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(None) };
    let declared = declared_here(d, ns)?;
    if declared.is_empty() {
        return Ok(None);
    }
    // One builder per index channel: every member could sign it, and two
    // publishing would take the same sequence numbers (`ns search` publishes anyway).
    if !force && !index_builder_here(d, ns)? {
        return Ok(None);
    }
    let read_key = current_addr(d, ns)?.read_key;
    let key = index::channel_key(&read_key);
    let capability = key.addr().to_string();
    let name = format!("idx:{ns}:{}", hex(&key_id(&read_key)[..4]));
    // Published for this checkpoint already: nothing read (every record of a
    // large library, every 30 s, took a GB each time).
    if !force && d.indexed.lock().unwrap().get(ns) == Some(&checkpoint.root) {
        return Ok(Some(capability));
    }
    let records = d.store.records(ns).map_err(|e| e.to_string())?;
    let attrs: Vec<(RecordId, Vec<(String, Value)>)> =
        records.iter().map(|r| (r.id, r.attrs.iter().map(|(k, v)| (k.clone(), v.clone())).collect())).collect();
    drop(records);
    let keys = index::IndexKeys::derive(&read_key);
    let search = index::search_secret(&read_key);
    let tree_keys = index::index_keys(&keys, attrs.iter().map(|(id, a)| (*id, a.as_slice())), &declared);
    let entries = tree_keys.len();
    let store = d.store.clone();
    let root = tokio::task::spawn_blocking(move || -> Result<Option<prolly::Root>, String> {
        let root = index::build(&mut vork_store::PinnedTier(&store), &search, tree_keys).map_err(|e| e.to_string())?;
        if let Some(r) = &root {
            let nodes = prolly::nodes(&*store, r).map_err(|e| e.to_string())?;
            let tokens: Vec<_> = nodes.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))).collect();
            store.register_serving(&tokens).map_err(|e| e.to_string())?;
        }
        Ok(root)
    })
    .await
    .map_err(|e| e.to_string())??;
    d.store.create_channel(&name, key.signing_seed(), *index::search_secret(&read_key).as_bytes()).map_err(|e| e.to_string())?;
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).expect("OS entropy");
    let desc = index::Descriptor { index: root, state: keys.seal_state(&checkpoint, iv), time_ms: now_ms() };
    publish_channel(d, &name, desc.encode(), false, 0).await?;
    d.indexed.lock().unwrap().insert(ns.to_string(), checkpoint.root);
    println!("library {ns}: blind index of {} key(s), {entries} entr(ies), published for search nodes", declared.len());
    Ok(Some(capability))
}

/// Whether this node builds library `ns`'s blind index: of the writers' nodes
/// that are around (heard within their last few announces), the one with the
/// lowest address does; when none of them is, this one does.
fn index_builder_here(d: &Daemon, ns: &str) -> Result<bool, String> {
    let merged = materialize(d, ns)?;
    let mut nodes: Vec<PeerId> = merged
        .nodes
        .iter()
        .filter(|(w, _)| merged.writers.get(*w).is_some_and(|r| r.contains(&Right::Write)))
        .map(|(_, n)| *n)
        .collect();
    nodes.sort();
    nodes.dedup();
    let heard: HashMap<PeerId, (u64, u32)> =
        d.store.storage_nodes().unwrap_or_default().into_iter().map(|n| (n.peer, (n.last_heard_ms, n.announce_s))).collect();
    Ok(index_builder(&nodes, d.node_id, now_ms(), |p| heard.get(p).copied()))
}

/// The rule of [`index_builder_here`]: `heard` gives a node's last announce
/// (ms) and interval (s), if it was heard.
fn index_builder(writers: &[PeerId], me: PeerId, now: u64, heard: impl Fn(&PeerId) -> Option<(u64, u32)>) -> bool {
    for n in writers {
        if *n == me {
            return true;
        }
        if heard(n).is_some_and(|(at, every)| at + MISSED_ANNOUNCES * every as u64 * 1000 >= now) {
            return false;
        }
    }
    true
}

/// Fetches the index tree a followed index channel's current version names,
/// from the channel's hints, and serves it on (a search node, ADR-0019).
async fn fetch_index(d: &Daemon, f: &vork_store::Follow) -> Result<(), String> {
    let Some(cur) = f.current else { return Ok(()) };
    let Ok(bytes) = manifest::read_all(&*d.store, &cur) else { return Ok(()) };
    let Ok(desc) = index::Descriptor::decode(&bytes) else { return Ok(()) };
    let Some(root) = desc.index else { return Ok(()) };
    let mut missing = prolly::missing(&*d.store, &root).map_err(|e| e.to_string())?;
    if missing.is_empty() {
        return Ok(());
    }
    for hint in &f.hints {
        let Ok(link) = d.link_to(hint).await else { continue };
        while !missing.is_empty() {
            let round = seek_round(&d.transport, link, &missing, false, Duration::from_secs(60)).await?;
            if round.got.is_empty() {
                break;
            }
            let mut tokens = Vec::new();
            for (i, ct, _) in round.got {
                d.store.insert(&missing[i].0, &ct, tier::PINNED).map_err(|e| e.to_string())?;
                tokens.push((missing[i].0, ChunkToken::for_seed(&missing[i].1)));
            }
            d.store.register_serving(&tokens).map_err(|e| e.to_string())?;
            missing = prolly::missing(&*d.store, &root).map_err(|e| e.to_string())?;
        }
        if missing.is_empty() {
            let n = prolly::nodes(&*d.store, &root).map(|n| n.len()).unwrap_or(0);
            println!("search: index <{}> complete ({n} node(s)), answering queries", hex(&f.addr.ns_id()));
            return Ok(());
        }
    }
    Err(format!("index <{}>: {} node(s) still missing", hex(&f.addr.ns_id()), missing.len()))
}

/// A member's blind index query against search node `node`: tokens for the
/// `key=value` terms, entries opened and intersected, matches resolved
/// against the records held here and checked against every term.
async fn search_query(d: &Daemon, ns: &str, node: &str, terms: &[String]) -> Result<Response, String> {
    let parsed: Vec<vork_store::Term> = terms.iter().map(|t| vork_store::Term::parse(t)).collect::<Result<_, _>>()?;
    // Where the settings are held here, only declared keys go to the search
    // node; the other terms are checked on the matches here. Only the
    // settings records are read (a large library's every record took
    // hundreds of MB on each search).
    let declared = declared_here(d, ns)?;
    let eq: Vec<(String, Value)> = parsed
        .iter()
        .filter_map(|t| match t {
            vork_store::Term::Eq(k, v) if declared.is_empty() || index::declared(k, &declared) => Some((k.clone(), v.clone())),
            _ => None,
        })
        .collect();
    if eq.is_empty() || eq.len() > MAX_QUERY_TOKENS {
        return Err(format!(
            "a search needs 1 to {MAX_QUERY_TOKENS} key=value terms on searchable keys{}",
            if declared.is_empty() { String::new() } else { format!(" ({})", declared.join(", ")) }
        ));
    }
    let read_key = current_addr(d, ns)?.read_key;
    let keys = index::IndexKeys::derive(&read_key);
    let search = index::search_secret(&read_key);
    let tokens: Vec<index::Token> = eq.iter().map(|(k, v)| keys.token(k, v)).collect();
    let peer = *parse_destination(node).ok_or_else(|| format!("{node} isn't a node address"))?.as_bytes();
    let link = d.link_to(&peer).await?;
    let proof = index::query_proof(&search, &d.transport.link_nonce(link));
    let mut body = index::channel_key(&read_key).ns_id().to_vec();
    body.extend_from_slice(&proof);
    for t in &tokens {
        body.extend_from_slice(t);
    }
    let answer = d.ask(link, QUERY_ENDPOINT, body).await?;
    let (as_of_ms, _state, lists) =
        parse_search_answer(&answer, tokens.len()).ok_or_else(|| format!("<{node}> doesn't hold this library's index"))?;
    let mut ids: Option<std::collections::BTreeSet<RecordId>> = None;
    for (t, entries) in tokens.iter().zip(lists) {
        let these: std::collections::BTreeSet<RecordId> = entries.iter().map(|e| keys.open_entry(t, e)).collect();
        ids = Some(match ids {
            None => these,
            Some(acc) => acc.intersection(&these).copied().collect(),
        });
    }
    let ids = ids.unwrap_or_default();
    // Only the matches are read from the view.
    let held_now = || -> Result<HashMap<RecordId, Record>, String> {
        let mut held = HashMap::new();
        for id in &ids {
            if let Some(r) = d.store.get_record(ns, id).map_err(|e| e.to_string())? {
                held.insert(*id, r);
            }
        }
        Ok(held)
    };
    let mut held = held_now()?;
    if d.store.ns_lazy(ns).map_err(|e| e.to_string())? {
        let missing: Vec<RecordId> = ids.iter().filter(|id| !held.contains_key(*id)).copied().collect();
        if !missing.is_empty() && fetch_paths(d, ns, &missing, &[], false).await? > 0 {
            materialize(d, ns)?;
            held = held_now()?;
        }
    }
    let mut records = Vec::new();
    let mut unresolved = Vec::new();
    for id in ids {
        match held.get(&id) {
            // Checked against every term: the index may be older than what's here.
            Some(r) if parsed.iter().all(|t| t.matches(r)) => records.push(view(r)),
            Some(_) => {}
            None => unresolved.push(hex(&id)),
        }
    }
    Ok(Response::Searched { records, unresolved, as_of_ms })
}

/// A query on a lazily held library, asked of its peers in turn (the first
/// that answers): their blind index for the exact terms, the matches fetched
/// here. None when no peer could answer (no index, unreachable, other terms).
async fn lazy_search(d: &Daemon, ns: &str, terms: &[String]) -> Option<Vec<RecordView>> {
    // A peer that couldn't answer (unreachable, or without this library's
    // index) is left out for a while: each query waited for it again (a
    // map's search, many queries, took 17 s on one unreachable peer).
    static MISSED: Mutex<Option<HashMap<(String, PeerId), Instant>>> = Mutex::new(None);
    let missed_lately = |peer: &PeerId| {
        MISSED.lock().unwrap().as_ref().and_then(|m| m.get(&(ns.to_string(), *peer))).is_some_and(|t| t.elapsed() < LAZY_SEARCH_MISS)
    };
    let miss = |peer: &PeerId| {
        MISSED.lock().unwrap().get_or_insert_with(HashMap::new).insert((ns.to_string(), *peer), Instant::now());
    };
    for peer in d.store.ns_peers(ns).ok()? {
        if missed_lately(&peer) {
            continue;
        }
        // A slow or far peer doesn't hold the answer up for long: past this,
        // the next peer, and in the end what's here.
        match tokio::time::timeout(LAZY_SEARCH_WAIT, search_query(d, ns, &hex(&peer), terms)).await {
            Ok(Ok(Response::Searched { records, .. })) => return Some(records),
            Ok(Ok(_)) => {}
            // (Terms no index can answer aren't the peer's doing.)
            Ok(Err(e)) if e.starts_with("a search needs") => return None,
            Ok(Err(e)) => {
                miss(&peer);
                eprintln!("library {ns}: searching at <{}>: {e}", hex(&peer));
            }
            Err(_) => {
                miss(&peer);
                eprintln!("library {ns}: searching at <{}>: no answer in {} s", hex(&peer), LAZY_SEARCH_WAIT.as_secs());
            }
        }
    }
    None
}

/// How long a peer that couldn't answer a lazy library's search is left out.
const LAZY_SEARCH_MISS: Duration = Duration::from_secs(300);

/// How long a lazy library's search waits for a peer (then answers from
/// what's here): a lookup on a slow link took over a minute.
const LAZY_SEARCH_WAIT: Duration = Duration::from_secs(8);

/// Fetches the state tree paths to `ids` from the checkpoint held here, from
/// the library's peers (and `extra`): a lazy member's records on demand.
/// Each leaf fetched is complete, so its records merge exactly: they join
/// the state, and only they (ADR-0042 §13). Returns the nodes fetched.
///
/// `pin`: the paths of records changed since the checkpoint must stay (their
/// merge needs them), so they're pinned, also where already held. Records
/// fetched only to be read go to the cache: evicted under disk pressure,
/// fetched again when asked for.
async fn fetch_paths(d: &Daemon, ns: &str, ids: &[RecordId], extra: &[PeerId], pin: bool) -> Result<usize, String> {
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(0) };
    let cp = manifest::read_all(&*d.store, &file)
        .map_err(|e| e.to_string())
        .and_then(|b| Checkpoint::decode(&b).map_err(|e| e.to_string()))?;
    let Some(root) = cp.state else { return Ok(0) };
    let mut peers = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
    peers.extend_from_slice(extra);
    let mut pending: Vec<RecordId> = Vec::new();
    // The first node missing on each path: the subtrees below them are what
    // becomes held here (they don't overlap: a path down one meets no other).
    let mut tops: Vec<prolly::Root> = Vec::new();
    for id in ids {
        if let Some(top) = prolly::missing_on_path(&*d.store, &root, id).map_err(|e| e.to_string())? {
            pending.push(*id);
            if !tops.contains(&top) {
                tops.push(top);
            }
        }
    }
    let mut fetched = 0;
    for peer in peers {
        if pending.is_empty() {
            break;
        }
        let Ok(link) = d.link_to(&peer).await else { continue };
        // One round per tree level: every pending path's next missing node.
        loop {
            let mut wanted: Vec<(Cid, vork_core::Seed)> = Vec::new();
            for id in &pending {
                if let Some(n) = prolly::missing_on_path(&*d.store, &root, id).map_err(|e| e.to_string())?
                    && !wanted.contains(&n)
                {
                    wanted.push(n);
                }
            }
            if wanted.is_empty() {
                pending.clear();
                break;
            }
            let round = seek_round(&d.transport, link, &wanted, false, Duration::from_secs(60)).await?;
            if round.got.is_empty() {
                break; // this peer lacks them: the next one
            }
            let mut tokens = Vec::new();
            for (i, ct, _) in round.got {
                d.store.insert(&wanted[i].0, &ct, if pin { tier::PINNED } else { tier::CACHE }).map_err(|e| e.to_string())?;
                tokens.push((wanted[i].0, ChunkToken::for_seed(&wanted[i].1)));
                fetched += 1;
            }
            // Read-only fetches are reading history: never served on (holder privacy rule 2).
            if pin {
                d.store.register_serving(&tokens).map_err(|e| e.to_string())?;
            }
        }
    }
    if pin {
        let mut upgraded = Vec::new();
        for id in ids {
            for (cid, seed) in prolly::path_held(&*d.store, &root, id).map_err(|e| e.to_string())? {
                if let Some(t) = d.store.tier(&cid).map_err(|e| e.to_string())?
                    && t & tier::PINNED == 0
                {
                    d.store.set_tier(&cid, t | tier::PINNED).map_err(|e| e.to_string())?;
                    upgraded.push((cid, ChunkToken::for_seed(&seed)));
                }
            }
        }
        d.store.register_serving(&upgraded).map_err(|e| e.to_string())?;
    }
    if fetched > 0 {
        // The records of the new leaves join the state, field by field by
        // stamp, with what commits since set (ADR-0042 §13): those below
        // the nodes that were missing, not every leaf held.
        join_fetched(d, ns, &tops)?;
    }
    Ok(fetched)
}

/// Joins the records of the leaves held below `tops` (nodes of the
/// checkpoint's tree just fetched) into a lazily held library's state
/// (ADR-0042 §13). The join lets the turn go between batches: a rebuild
/// under way (another thread's), or a new state swapped in meanwhile, would
/// leave what it joined in a state no longer in use, its leaves held here
/// and so never fetched and joined again (review I2). It then waits for
/// that rebuild outside the turn and joins them all again, into the state
/// in use (a join is idempotent: field by field, by stamp).
fn join_fetched(d: &Daemon, ns: &str, tops: &[prolly::Root]) -> Result<(), String> {
    materialize(d, ns)?; // (the library has its merge state first)
    let arc = ns_entry(d, ns);
    let me = std::thread::current().id();
    let others_build = |arc: &Mutex<NsCache>| arc.lock().unwrap().building.is_some_and(|t| t != me);
    let generation = |d: &Daemon| -> Result<u32, String> { Ok(d.store.merge_meta(ns).map_err(|e| e.to_string())?.map_or(0, |m| m.generation)) };
    loop {
        let mut turn = d.merging.enter(ns);
        if others_build(&arc) {
            drop(turn);
            wait_for_build(&arc);
            continue;
        }
        let at = generation(d)?;
        let moved = |d: &Daemon| -> Result<bool, String> { Ok(others_build(&arc) || generation(d)? != at) };
        let mut buf: Vec<(RecordId, vork_core::ops::StampedRecord)> = Vec::new();
        let mut joined: Result<u64, String> = Ok(d.store.change_count(ns).map_err(|e| e.to_string())?);
        let mut spans: Vec<(RecordId, RecordId)> = Vec::new();
        let mut stopped = false;
        for top in tops {
            prolly::for_each_present_leaf(&*d.store, top, &mut |leaf: Vec<(RecordId, Vec<u8>)>| {
                if stopped {
                    return Ok(());
                }
                if let (Some((first, _)), Some((last, _))) = (leaf.first(), leaf.last()) {
                    spans.push((*first, *last));
                }
                for (id, bytes) in leaf {
                    let r = vork_core::ops::StampedRecord::decode(&bytes).map_err(|_| prolly::TreeError::Corrupt("stamped record"))?;
                    buf.push((id, r));
                    if buf.len() >= JOIN_BATCH && joined.is_ok() && !stopped {
                        joined = d.store.join_state(ns, buf.drain(..)).map_err(|e| e.to_string());
                        turn.yield_to_waiters();
                        #[cfg(test)]
                        test_hooks::after_join_yield();
                        stopped = moved(d).unwrap_or(true) || stopping();
                    }
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?;
            if stopped {
                break;
            }
        }
        joined?;
        if stopping() {
            return Err(STOPPED.into());
        }
        if stopped || moved(d)? {
            drop(turn);
            wait_for_build(&arc);
            continue;
        }
        let count = d.store.join_state(ns, buf.into_iter()).map_err(|e| e.to_string())?;
        ns_changed_records(d, ns, count);
        // A record their spans cover that they lack isn't in the checkpoint
        // (deleted, its tombstone pruned): it goes from the view too.
        return drop_held_spans(d, ns, &arc, &mut turn, spans);
    }
}

/// Waits, outside the library's turn, until no rebuild of it is under way.
fn wait_for_build(arc: &Mutex<NsCache>) {
    while arc.lock().unwrap().building.is_some() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A lazy member's sync: the records changed since the checkpoint need their
/// checkpoint entries to merge exactly, so their paths are fetched first.
async fn fill_lazy(d: &Daemon, ns: &str) -> Result<usize, String> {
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(0) };
    let Ok(cp) = manifest::read_all(&*d.store, &file).map_err(|e| e.to_string()).and_then(|b| Checkpoint::decode(&b).map_err(|e| e.to_string())) else {
        return Ok(0);
    };
    let frontier: HashMap<[u8; 32], (u64, Cid)> = cp.frontier.iter().map(|f| (f.writer, (f.seq, f.commit))).collect();
    // Read a commit at a time: only the records' IDs are kept.
    let (addr, _, heads) = chain_heads(d, ns)?;
    let mut ids: std::collections::BTreeSet<RecordId> = std::collections::BTreeSet::new();
    for (w, last) in heads {
        let (after, floor) = frontier.get(&w).map_or((0, None), |(seq, c)| (*seq, Some(*c)));
        walk_back(d, &addr, last, floor, |c, _, file| {
            if c.seq <= after {
                return;
            }
            for op in &file.ops {
                match op {
                    Op::Set(id, ..) | Op::Unset(id, _) | Op::Blocks(id, _) | Op::Delete(id) => {
                        ids.insert(*id);
                    }
                    _ => {}
                }
            }
        });
    }
    fetch_paths(d, ns, &ids.into_iter().collect::<Vec<_>>(), &[], true).await
}

/// Makes a lazily held library whole: its checkpoint's state tree is
/// fetched from a peer and the library is no longer lazy (records all here,
/// queries answered here). Lazy again if no peer has it all.
async fn hold_whole(d: &Daemon, ns: &str) -> Result<(), String> {
    if d.no_storage {
        return Err("this node keeps no storage: libraries stay held lazily".into());
    }
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else {
        return Err(format!("{ns} has no checkpoint here yet: try again after it's synced"));
    };
    begin_holding_whole(d, ns)?;
    let mut last = "no peers known".to_string();
    for peer in d.store.ns_peers(ns).map_err(|e| e.to_string())? {
        let link = match d.link_to(&peer).await {
            Ok(l) => l,
            Err(e) => {
                last = format!("<{}> unreachable: {e}", hex(&peer));
                continue;
            }
        };
        match install_checkpoint(d, ns, &peer, link, &file).await {
            Ok(()) => {
                println!("library {ns}: held whole now (state from <{}>)", hex(&peer));
                d.ns_wake.notify_one();
                return Ok(());
            }
            Err(e) => last = format!("<{}>: {e}", hex(&peer)),
        }
    }
    d.store.set_ns_lazy(ns, true).map_err(|e| e.to_string())?;
    d.ns_cache.lock().unwrap().remove(ns);
    Err(format!("couldn't fetch all of {ns} ({last})"))
}

/// Whether this node's own chain in `ns` is not all here: a storage-less
/// node's, after a restart (its head is in the keyring, its commits
/// elsewhere). Merged without it, the library would lack this node's own
/// operations, and write them again on every round.
fn own_chain_missing(d: &Daemon, ns: &str) -> bool {
    if !d.no_storage {
        return false;
    }
    let Some(c) = d.store.own_channel(&ns_channel(ns)).ok().flatten() else { return false };
    let Some((last, _)) = c.last else { return false };
    if d.store.fetch(&last).ok().flatten().is_none() {
        return true;
    }
    let own = channel_key(d, &c).writer();
    let Ok(addr) = current_addr(d, ns) else { return false };
    !walk_back(d, &addr, c.last, checkpoint_floors(d, ns).get(&own).copied(), |_, _, _| {})
}

/// Fetches a storage-less node's own chain in `ns` back from the nodes
/// holding its files (ADR-0031): its commits went there with the operations
/// files, and its latest checkpoint with its state. The walk stops at that
/// checkpoint's frontier; a library made here then starts from it.
async fn restore_own(d: &Daemon, ns: &str) -> Result<(), String> {
    let Some(c) = d.store.own_channel(&ns_channel(ns)).map_err(|e| e.to_string())? else { return Ok(()) };
    let Some(last) = c.last else { return Ok(()) };
    let own = channel_key(d, &c).writer();
    let addr = current_addr(d, ns)?;
    let mut holders: Vec<PeerId> = Vec::new();
    for o in d.store.own_lease_heads().map_err(|e| e.to_string())? {
        if !holders.contains(&o.holder) {
            holders.push(o.holder);
        }
    }
    if holders.is_empty() {
        return Err("no node is known to hold this node's files".into());
    }
    let seeking = d.ns_seeking.lock().unwrap().contains(ns) && d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.is_none();
    let walk = if seeking && own == addr.writer { Walk::ToCheckpoint } else { Walk::ToHeld };
    let mut last_err = String::new();
    for h in holders {
        let link = match d.link_to(&h).await {
            Ok(l) => l,
            Err(e) => {
                last_err = format!("<{}>: {e}", hex(&h));
                continue;
            }
        };
        let got = match fetch_chain(d, link, &addr, last, &own, None, None, walk, Some((ns, None))).await {
            Ok(got) => got,
            Err(e) => {
                last_err = format!("<{}>: {e}", hex(&h));
                continue;
            }
        };
        if let Some(cp) = got.checkpoint {
            install_checkpoint(d, ns, &h, link, &cp).await?;
            // Named by this node already: not named again.
            d.store.set_ns_checkpoint_published(ns, &cp.root).map_err(|e| e.to_string())?;
            println!("library {ns}: own chain back from <{}> ({} commit(s)), starting from its checkpoint {cp}", hex(&h), got.commits);
        } else {
            println!("library {ns}: own chain back from <{}> ({} commit(s), {})", hex(&h), got.commits, got.stopped);
        }
        d.ns_seeking.lock().unwrap().remove(ns);
        if let Some(e) = ns_entry_get(d, ns) {
            e.lock().unwrap().gaps.remove(&own);
        }
        let merged = materialize(d, ns)?;
        println!("library {ns}: merged, {} record(s), {} writer(s)", d.store.records(ns).map_err(|e| e.to_string())?.len(), merged.writers.len());
        d.ns_wake.notify_one();
        return Ok(());
    }
    Err(format!("no holder gave it back yet ({last_err})"))
}

/// Names this node's latest checkpoint in its chain, if it holds `grant`
/// and hasn't named this one yet (ADR-0018). The checkpoint file (with its
/// state tree) is then needed and placed like the history.
async fn publish_checkpoint(d: &Daemon, ns: &str) -> Result<(), String> {
    if ns.starts_with("ch-") || d.store.ns_lazy(ns).map_err(|e| e.to_string())? {
        return Ok(());
    }
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(()) };
    let published = d.store.ns_checkpoint_published(ns).map_err(|e| e.to_string())?;
    if published == Some(file.root) || d.store.own_channel(&ns_channel(ns)).map_err(|e| e.to_string())?.is_none() {
        return Ok(());
    }
    let merged = materialize(d, ns)?;
    let own = own_writer(d, ns)?;
    if !merged.writers.get(&own).is_some_and(|r| r.contains(&Right::Grant)) {
        return Ok(());
    }
    if let Some(old) = published.and_then(|root| d.store.needed_files().ok()?.into_iter().find(|f| f.root == root)) {
        d.store.unneed_file(&old.root).map_err(|e| e.to_string())?;
    }
    d.store.need_file(&file).map_err(|e| e.to_string())?;
    d.store.set_ns_checkpoint_published(ns, &file.root).map_err(|e| e.to_string())?;
    write_ops(d, ns, vec![Op::Checkpoint(file)]).await?;
    println!("library {ns}: checkpoint {file} named in this node's chain");
    Ok(())
}

/// Reads `range` of `file`, fetching what it needs and isn't here: only the
/// chunks the range covers (and the manifest nodes above them), from the
/// library's peers and the file's hinted holders, in rounds (each round's
/// nodes reveal the next level). Gives up at `wait` instead of hanging, and
/// at once when no peer is reachable; a peer over a slow link is used only if
/// the transfer fits the slow-link budget (ADR-0013). Fetched chunks go to
/// the cache tier: evictable, never served to others.
async fn read_range_fetching(d: &Daemon, file: &FileRef, range: std::ops::Range<u64>, ns: Option<&str>, wait: Duration) -> Result<Vec<u8>, String> {
    ensure_local(d, file, range.clone(), ns, wait).await?;
    manifest::read_range(&*d.store, file, range).map_err(|e| e.to_string())
}

/// Makes sure every chunk `range` of `file` needs is here (see
/// [`read_range_fetching`]) without reading it.
async fn ensure_local(d: &Daemon, file: &FileRef, range: std::ops::Range<u64>, ns: Option<&str>, wait: Duration) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    // All here (the usual case): nothing to ask anyone. Finding whom to ask
    // costs more than the read itself (a query of the library, and a look
    // at every own lease), so it's left until something is missing.
    if manifest::missing_for_range(&*d.store, file, range.clone()).map_err(|e| e.to_string())?.is_empty() {
        return Ok(());
    }
    let mut t = Timing::new();
    let mut peers: Vec<PeerId> = match ns {
        // Its members, then the nodes they say hold copies (ADR-0035).
        Some(ns) => {
            let mut p = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
            t.mark("members");
            p.extend(ns_holders(d, ns).into_iter().filter(|h| !p.contains(h)).collect::<Vec<_>>());
            t.mark("holders");
            p
        }
        None => Vec::new(),
    };
    for h in d.store.hints(&file.root).unwrap_or_default() {
        if !peers.contains(&h.peer) {
            peers.push(h.peer);
        }
    }
    t.mark("hints");
    // This node's own file: the nodes holding it for this node (a
    // storage-less node's only copies).
    for o in d.store.own_leases_for(&file.root).unwrap_or_default() {
        if !peers.contains(&o.holder) {
            peers.push(o.holder);
        }
    }
    t.mark("own leases");
    let r = fetch_range(d, file, Some(range.clone()), &peers, deadline, tier::CACHE, &mut t).await;
    t.report(&format!("read {}..{} of {}", range.start, range.end, file.root));
    r
}

/// Where a slow read's time went: logged when it took over [`Timing::SLOW`].
struct Timing {
    start: Instant,
    last: Instant,
    steps: Vec<(String, Duration)>,
}

impl Timing {
    const SLOW: Duration = Duration::from_secs(2);

    fn new() -> Timing {
        let now = Instant::now();
        Timing { start: now, last: now, steps: Vec::new() }
    }

    fn mark(&mut self, what: &str) {
        let now = Instant::now();
        let took = now - self.last;
        self.last = now;
        match self.steps.iter_mut().find(|(w, _)| w == what) {
            Some((_, d)) => *d += took,
            None => self.steps.push((what.to_string(), took)),
        }
    }

    fn report(&self, what: &str) {
        let total = self.start.elapsed();
        if total < Self::SLOW {
            return;
        }
        let steps: Vec<String> = self.steps.iter().filter(|(_, d)| d.as_millis() > 0).map(|(w, d)| format!("{w} {} ms", d.as_millis())).collect();
        eprintln!("slow {what}: {} ms ({})", total.as_millis(), steps.join(", "));
    }
}

/// Fetches what `range` of `file` needs (None: the whole file, padding
/// included) from `peers` (ranked by the holder map) until `deadline`,
/// storing arrivals in `tier`.
async fn fetch_range(d: &Daemon, file: &FileRef, range: Option<std::ops::Range<u64>>, peers: &[PeerId], deadline: Instant, tier: u8, t: &mut Timing) -> Result<(), String> {
    loop {
        let missing = match &range {
            Some(r) => manifest::missing_for_range(&*d.store, file, r.clone()),
            None => manifest::missing_whole(&*d.store, file),
        }
        .map_err(|e| e.to_string())?;
        t.mark("missing");
        if missing.is_empty() {
            return Ok(());
        }
        if peers.is_empty() {
            return Err(format!("{}: not here, and no peer known to ask", file.root));
        }
        // Chunks are at most 256 KiB; most are far smaller. A rough upper bound.
        let bytes_needed = missing.len() as u64 * 64 * 1024;
        let ranked = d.rank_sources(&file.root, peers, bytes_needed);
        t.mark("rank");
        let mut progressed = false;
        let mut too_slow = false;
        // Several holders known and much to fetch: a part from each at once.
        let holders: Vec<PeerId> = ranked
            .iter()
            .filter(|(p, r)| *r <= vork_store::SourceRank::HoldsSome && !d.quality(p).slow())
            .map(|(p, _)| *p)
            .take(SPREAD_MAX_HOLDERS)
            .collect();
        if holders.len() >= 2 && missing.len() >= SPREAD_MIN_CHUNKS {
            progressed = fetch_spread(d, &file.root, &missing, &holders, deadline, tier).await?;
            t.mark("spread");
        }
        for (peer, rank) in &ranked {
            if progressed {
                break; // look again: fetched nodes may reveal more chunks
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let q = d.quality(peer);
            if q.slow() && q.transfer_secs(bytes_needed) > d.slow_budget as f64 {
                too_slow = true;
                continue;
            }
            let link = match tokio::time::timeout(left, d.link_to(peer)).await {
                Ok(Ok(l)) => l,
                _ => {
                    t.mark("link (failed)");
                    d.source_failed(&file.root, peer);
                    continue;
                }
            };
            t.mark("link");
            let t0 = Instant::now();
            // A peer known to hold the file: no `have` first (ADR-0038).
            let known = *rank == vork_store::SourceRank::Holds && !d.private_requests;
            let asked = if known {
                seek_round_known(&d.transport, link, &missing, left).await
            } else {
                seek_round(&d.transport, link, &missing, d.private_requests, left).await
            };
            let round = match asked {
                Ok(r) => r,
                Err(_) => {
                    d.drop_link(peer);
                    d.source_failed(&file.root, peer);
                    continue;
                }
            };
            d.saw_holding(&file.root, peer, round.asked, round.held);
            let bytes: u64 = round.got.iter().map(|(_, ct, _)| ct.len() as u64).sum();
            let _ = d.store.record_transfer(peer, bytes, t0.elapsed().as_millis() as u64);
            t.mark(&format!("seek <{}> ({} requests{})", &hex(peer)[..8], round.requests, if known { ", known" } else { "" }));
            let chunks: Vec<(Cid, Vec<u8>)> = round.got.into_iter().map(|(i, ct, _)| (missing[i].0, ct)).collect();
            progressed |= !chunks.is_empty();
            d.store.insert_batch(&chunks, tier).map_err(|e| e.to_string())?;
            t.mark("insert");
        }
        // Nobody has it yet (a member may still be pulling it from its
        // writer): look again within the wait, as the mount promises.
        if !progressed && !too_slow && Instant::now() + Duration::from_secs(2) < deadline {
            tokio::time::sleep(Duration::from_secs(2)).await;
            t.mark("nobody had it, waiting");
            continue;
        }
        if !progressed {
            return Err(if Instant::now() >= deadline {
                format!("{}: timed out fetching {} chunk(s)", file.root, missing.len())
            } else if too_slow {
                format!("{}: only reachable over a slow link, and this read doesn't fit its budget", file.root)
            } else {
                format!("{}: no reachable peer has the {} chunk(s) this read needs", file.root, missing.len())
            });
        }
    }
}

/// The local name of the user's keyring library (ADR-0033).
const KEYRING: &str = "keyring";
/// The keyring's record holding the locator, which tags its announces.
const RECOVERY_TYPE: &str = "vork.recovery";
/// A keyring record naming one of the user's libraries.
const KEYRING_LIBRARY_TYPE: &str = "vork.library";

/// The locator the keyring holds, if this node keeps one.
fn keyring_locator(d: &Daemon) -> Option<vork_core::recovery::Locator> {
    let term = vork_store::Term::parse(&format!("type={RECOVERY_TYPE}")).ok()?;
    let r = d.store.query(KEYRING, &[term]).ok()?.into_iter().next()?;
    let Some(Value::Str(h)) = r.attrs.get("locator") else { return None };
    let bytes: [u8; 32] = (0..32).map(|i| u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()?.try_into().ok()?;
    Some(vork_core::recovery::Locator(bytes))
}

/// One commit in library `ns` as the writer whose signing seed is `seed`
/// (the recovery identity, ADR-0033), whose key isn't kept: the commit's
/// head is kept as that writer's, as another writer's would be, so the
/// chain is served and merged; the seed is forgotten.
async fn commit_as(d: &Daemon, ns: &str, seed: [u8; 32], ops: Vec<Op>) -> Result<(), String> {
    let addr = current_addr(d, ns)?;
    let name = format!("recovery:{ns}");
    let key = ChannelKey::from_secrets(seed, addr.read_key);
    d.store.create_channel(&name, seed, addr.read_key).map_err(|e| e.to_string())?;
    if key.writer() != addr.writer {
        d.store.set_member_channel(&name, &addr.ns_id()).map_err(|e| e.to_string())?;
    }
    // A writer with a chain already (the keyring's creator, a second
    // recovery) goes on from its head: a second chain would fork it.
    if let Some(h) = d.store.writer_heads(&addr.ns_id()).map_err(|e| e.to_string())?.into_iter().find(|h| h.writer == key.writer())
        && let Ok(head) = Head::decode(&h.head)
        && let Ok(Some(mut c)) = d.store.own_channel(&name)
    {
        c.seq = head.seq;
        c.last = Some(h.commit);
        c.head = h.head.clone();
        d.store.update_own_channel(&c).map_err(|e| e.to_string())?;
    }
    let not_before = applied_after(d, ns);
    let published = publish_channel(d, &name, OpsFile { ops }.encode(), false, not_before).await;
    if published.is_ok()
        && let Ok(Some(c)) = d.store.own_channel(&name)
        && let Some(commit) = c.last
    {
        d.store
            .set_writer_head(&addr.ns_id(), &vork_store::WriterHead { writer: key.writer(), head: c.head.clone(), commit })
            .map_err(|e| e.to_string())?;
    }
    d.store.remove_own_channel(&name).map_err(|e| e.to_string())?;
    published?;
    materialize(d, ns)?;
    Ok(())
}

/// Whether this node may grant in library `ns`: its creator, or a writer holding `grant`.
fn may_grant(d: &Daemon, ns: &str) -> bool {
    let (Ok(addr), Ok(own), Ok(merged)) = (current_addr(d, ns), own_writer(d, ns), materialize(d, ns)) else { return false };
    own == addr.writer || merged.writers.get(&own).is_some_and(|r| r.contains(&Right::Grant))
}

/// Makes the recovery kit (ADR-0033): a new seed, the keyring created by its
/// identity (one commit, granting this node `write` and `grant`, then the
/// seed is forgotten), and the identity granted `write` and `grant` in every
/// library this node may grant in. The words are returned once.
async fn recovery_create(d: &Daemon) -> Result<Response, String> {
    if d.store.ns_info(KEYRING).map_err(|e| e.to_string())?.is_some() {
        return Err(format!("this node keeps a keyring already (a recovery kit was made); a new kit needs the old identity revoked first"));
    }
    let seed = vork_core::recovery::RecoverySeed::generate();
    let secret = seed.identity_secret();
    let creator_seed: [u8; 32] = secret[32..].try_into().expect("32 bytes");
    let read_key = seed.keyring_read_key();
    d.store.set_ns_info(KEYRING, &seed.writer(), &read_key).map_err(|e| e.to_string())?;
    // This node's own writer in the keyring, as in any library it joins.
    let mut identity = [0u8; 64];
    getrandom::fill(&mut identity).expect("OS entropy");
    let member_seed: [u8; 32] = identity[32..].try_into().expect("32 bytes");
    let ns_id = vork_core::channel::ns_id(&seed.writer());
    d.store.create_channel(&ns_channel(KEYRING), member_seed, read_key).map_err(|e| e.to_string())?;
    d.store.set_member_channel(&ns_channel(KEYRING), &ns_id).map_err(|e| e.to_string())?;
    d.store.set_ns_identity(KEYRING, &identity).map_err(|e| e.to_string())?;
    let member_writer = ChannelKey::from_secrets(member_seed, read_key).writer();
    commit_as(d, KEYRING, creator_seed, vec![Op::Identity(keywrap::public(&secret)), Op::Grant(member_writer, vec![Right::Write, Right::Grant])]).await?;
    // This node's first commit: its identity and node, and the locator for the keyring's announces.
    let rid = getrandom_id();
    write_ops(
        d,
        KEYRING,
        vec![
            Op::Identity(keywrap::public(&identity)),
            Op::Node(own_node(d)?),
            Op::Set(rid, "type".into(), Value::Str(RECOVERY_TYPE.into())),
            Op::Set(rid, "locator".into(), Value::Str(hex(&seed.locator().0))),
        ],
    )
    .await?;
    let (covered, not_covered) = keep_keyring(d).await?;
    println!("recovery kit made: {} librar(ies) covered, {} not", covered.len(), not_covered.len());
    Ok(Response::RecoveryKit { words: seed.words().into_iter().map(String::from).collect(), covered, not_covered })
}

/// The `vork.keyring` destination of the identity with this hash.
fn keyring_destination_of(identity_hash: &[u8; 16]) -> PeerId {
    use sha2::Digest;
    let name_hash = &sha2::Sha256::digest(b"vork.keyring")[..10];
    sha2::Sha256::digest([name_hash, identity_hash.as_slice()].concat())[..16].try_into().expect("16 bytes")
}

/// Recovers the user's libraries on this node from the recovery words
/// (ADR-0033): waits for a node keeping the keyring to announce itself (its
/// tag checks out with the words), joins the keyring through it, grants this
/// node `write` and `grant` there as the recovery identity, then joins every
/// library the keyring lists and grants itself the same in each. Lost
/// devices are revoked afterwards, by the user (`vork library revoke`).
async fn recovery_restore(d: &Daemon, words: Vec<String>) -> Result<Response, String> {
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let seed = vork_core::recovery::RecoverySeed::from_words(&refs).map_err(|e| e.to_string())?;
    if d.store.ns_info(KEYRING).map_err(|e| e.to_string())?.is_some() {
        return Err("this node keeps a keyring already: recover on a fresh device".into());
    }
    let locator = seed.locator();
    let deadline = Instant::now() + Duration::from_secs(20 * 60);
    let mut said = Instant::now() - Duration::from_secs(60);
    let node = loop {
        let heard: Vec<(PeerId, [u8; 16])> = d.keyring_heard.lock().unwrap().iter().map(|(k, v)| (*k, *v)).collect();
        let mut found = None;
        for (dest, tag) in heard {
            let Some(hash) = parse_destination(&hex(&dest)) else { continue };
            let Some(id) = d.transport.net.destination_identity(hash).await else { continue };
            let public: [u8; 64] = id;
            let identity_hash: [u8; 16] = <sha2::Sha256 as sha2::Digest>::digest(public)[..16].try_into().expect("16 bytes");
            if keyring_destination_of(&identity_hash) != dest {
                continue;
            }
            let node = node_destination(&public);
            if locator.is_tag(&node, &tag) {
                found = Some(node);
                break;
            }
        }
        if let Some(n) = found {
            break n;
        }
        if Instant::now() > deadline {
            return Err("no node keeping your keyring announced itself in 20 minutes: is one of your devices with vork running and on the network?".into());
        }
        if said.elapsed() > Duration::from_secs(60) {
            println!("recovery: waiting for a node keeping your keyring to announce itself (every few minutes)");
            said = Instant::now();
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    };
    println!("recovery: your keyring is kept by <{}>; joining it", hex(&node));
    let secret = seed.identity_secret();
    let recovery_seed: [u8; 32] = secret[32..].try_into().expect("32 bytes");
    let address = ChannelAddr { writer: seed.writer(), read_key: seed.keyring_read_key() }.to_string();
    Box::pin(handle(d, Request::NsJoin { ns: KEYRING.into(), address, from: vec![hex(&node)], lazy: false })).await?;
    let synced = |d: &Daemon| d.store.writer_heads(&vork_core::channel::ns_id(&seed.writer())).is_ok_and(|h| h.iter().any(|h| h.writer == seed.writer()));
    let wait_until = Instant::now() + Duration::from_secs(300);
    while !synced(d) {
        if Instant::now() > wait_until {
            return Err("the keyring didn't arrive within 5 minutes; try again".into());
        }
        d.ns_wake.notify_one();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let own = own_writer(d, KEYRING)?;
    commit_as(d, KEYRING, recovery_seed, vec![Op::Grant(own, vec![Right::Write, Right::Grant])]).await?;
    // The node keeping it learns of this one now, and syncs with it.
    if let Ok(merged) = materialize(d, KEYRING) {
        let _ = say_reader(d, KEYRING, &merged).await;
    }
    // Its records, once merged.
    let term = vork_store::Term::parse(&format!("type={KEYRING_LIBRARY_TYPE}")).map_err(|e| e.to_string())?;
    let mut listed = Vec::new();
    let wait_until = Instant::now() + Duration::from_secs(120);
    while listed.is_empty() && Instant::now() < wait_until {
        let _ = materialize(d, KEYRING);
        listed = d.store.query(KEYRING, std::slice::from_ref(&term)).map_err(|e| e.to_string())?;
        if listed.is_empty() {
            d.ns_wake.notify_one();
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    let mut libraries = Vec::new();
    for r in listed {
        let (Some(Value::Str(name)), Some(Value::Str(address))) = (r.attrs.get("name"), r.attrs.get("address")) else { continue };
        if d.store.ns_info(name).map_err(|e| e.to_string())?.is_some() {
            continue;
        }
        if let Err(e) = Box::pin(handle(d, Request::NsJoin { ns: name.clone(), address: address.clone(), from: vec![hex(&node)], lazy: false })).await {
            eprintln!("recovery: joining {name}: {e}");
            continue;
        }
        // Its writers' chains first: the grant is stamped after theirs, and
        // the notice below is proven by commits the other nodes know.
        if !wait_for_others(d, name, Duration::from_secs(120)).await {
            eprintln!("recovery: {name}: no other writer's chain arrived yet; granting anyway");
        }
        let me = own_writer(d, name)?;
        match commit_as(d, name, recovery_seed, vec![Op::Grant(me, vec![Right::Write, Right::Grant])]).await {
            Ok(()) => libraries.push(name.clone()),
            Err(e) => eprintln!("recovery: granting this node in {name}: {e}"),
        }
        if let Ok(merged) = materialize(d, name) {
            let _ = say_reader(d, name, &merged).await;
        }
    }
    d.ns_wake.notify_one();
    println!("recovery: {} librar(ies) back on this node", libraries.len());
    Ok(Response::RecoveryRestored { libraries })
}

/// Waits until library `ns` has another writer's chain here (synced), for at most `wait`.
async fn wait_for_others(d: &Daemon, ns: &str, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    loop {
        let own = own_writer(d, ns).ok();
        if let Ok(addr) = current_addr(d, ns)
            && d.store.writer_heads(&addr.ns_id()).is_ok_and(|h| h.iter().any(|h| Some(h.writer) != own))
        {
            let _ = materialize(d, ns);
            return true;
        }
        if Instant::now() > until {
            return false;
        }
        d.ns_wake.notify_one();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// A new random record ID.
fn getrandom_id() -> RecordId {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).expect("OS entropy");
    id
}

/// Keeps the keyring current (ADR-0033): a record per library this node
/// has (its name and address, the read key with it), updated when the
/// address changes (a rekey) and removed when the library is left; and the
/// recovery identity granted in every library this node may grant in.
/// Returns the libraries covered (the identity holds `grant` there) and not.
async fn keep_keyring(d: &Daemon) -> Result<(Vec<String>, Vec<String>), String> {
    let Some((recovery, _)) = d.store.ns_info(KEYRING).map_err(|e| e.to_string())? else { return Ok((Vec::new(), Vec::new())) };
    let term = vork_store::Term::parse(&format!("type={KEYRING_LIBRARY_TYPE}")).map_err(|e| e.to_string())?;
    let mut listed: HashMap<String, (RecordId, String)> = HashMap::new();
    for r in d.store.query(KEYRING, &[term]).map_err(|e| e.to_string())? {
        if let (Some(Value::Str(name)), Some(Value::Str(address))) = (r.attrs.get("name"), r.attrs.get("address")) {
            listed.insert(name.clone(), (r.id, address.clone()));
        }
    }
    let mut ops = Vec::new();
    let (mut covered, mut not_covered) = (Vec::new(), Vec::new());
    let libraries: Vec<String> = visible_namespaces(d)?.into_iter().filter(|n| n != KEYRING && !n.starts_with("ch-")).collect();
    for ns in &libraries {
        let Ok(address) = current_addr(d, ns).map(|a| a.to_string()) else { continue };
        match listed.get(ns) {
            Some((_, a)) if *a == address => {}
            Some((id, _)) => ops.push(Op::Set(*id, "address".into(), Value::Str(address))),
            None => {
                let id = getrandom_id();
                ops.push(Op::Set(id, "type".into(), Value::Str(KEYRING_LIBRARY_TYPE.into())));
                ops.push(Op::Set(id, "name".into(), Value::Str(ns.clone())));
                ops.push(Op::Set(id, "address".into(), Value::Str(address)));
            }
        }
        let holds = |d: &Daemon| materialize(d, ns).is_ok_and(|m| m.writers.get(&recovery).is_some_and(|r| r.contains(&Right::Grant)));
        if !holds(d) && may_grant(d, ns) {
            if let Err(e) = write_ops(d, ns, vec![Op::Grant(recovery, vec![Right::Write, Right::Grant])]).await {
                eprintln!("keyring: granting the recovery identity in {ns}: {e}");
            }
        }
        if holds(d) { covered.push(ns.clone()) } else { not_covered.push(ns.clone()) }
    }
    for (name, (id, _)) in &listed {
        if !libraries.contains(name) {
            ops.push(Op::Delete(*id));
        }
    }
    if !ops.is_empty() {
        write_ops(d, KEYRING, ops).await?;
    }
    Ok((covered, not_covered))
}

/// Keeps the keyring current once a minute, on a node that keeps one.
async fn keyring_keeper(d: Arc<Daemon>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        if stopping() {
            return;
        }
        if d.store.ns_info(KEYRING).ok().flatten().is_some()
            && let Err(e) = keep_keyring(&d).await
        {
            eprintln!("keyring: {e}");
        }
    }
}

/// A query answer's digest (LiveQuery): the same records, the same digest.
fn answer_digest(records: &[libvork::RecordView]) -> String {
    let bytes = rmp_serde::to_vec(records).unwrap_or_default();
    hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes)[..16])
}

/// The spare tier is filled at most this often (ADR-0012).
const SPARE_EVERY: Duration = Duration::from_secs(600);
/// Spare filling stops while less than this is free above the reserve.
const SPARE_MIN_ROOM: u64 = 256 << 20;
/// At most this much is fetched for the spare tier in one pass.
const SPARE_PER_PASS: u64 = 256 << 20;

/// Fills free disk with spare copies (ADR-0012): content of the libraries this
/// node reads but doesn't keep, rarest first (fewest holders seen), from fast
/// links only, while nothing else is being sought. Spare chunks are served to
/// the library's members like kept ones, promise nothing, and are the first
/// evicted when room is needed.
async fn spare_filler(d: Arc<Daemon>) {
    // Not right at start: syncing comes first.
    tokio::time::sleep(Duration::from_secs(120)).await;
    let mut tick = tokio::time::interval(SPARE_EVERY);
    loop {
        tick.tick().await;
        if stopping() {
            return;
        }
        if let Err(e) = spare_pass(&d).await {
            eprintln!("spare: {e}");
        }
    }
}

async fn spare_pass(d: &Daemon) -> Result<(), String> {
    let sought = d.store.wanted_files().map_err(|e| e.to_string())?.len();
    if sought > 0 {
        println!("spare: {sought} file(s) being sought; spare copies wait (idle bandwidth only)");
        return Ok(());
    }
    let room = d.store.limits().map_err(|e| e.to_string())?.room();
    if room < SPARE_MIN_ROOM {
        return Ok(());
    }
    let mut budget = (room - SPARE_MIN_ROOM).min(SPARE_PER_PASS);
    // Candidates: (holders seen, size, library, file).
    let mut candidates: Vec<(usize, u64, String, FileRef)> = Vec::new();
    for ns in d.store.ns_names().map_err(|e| e.to_string())? {
        if ns.starts_with("ch-") || d.leaving.lock().unwrap().contains(&ns) {
            continue;
        }
        for r in d.store.records(&ns).map_err(|e| e.to_string())? {
            for b in &r.blocks {
                if b.size == 0 || b.size > budget || complete(&d.store, b) || d.store.is_wanted(&b.root).unwrap_or(false) {
                    continue;
                }
                let seen = d.holder_map.lock().unwrap().seen_holding(&b.root, now_ms());
                candidates.push((seen.0.len() + seen.1 as usize, b.size, ns.clone(), *b));
            }
        }
    }
    candidates.sort_by_key(|(holders, size, _, _)| (*holders, *size));
    let mut filled = 0usize;
    for (_, size, ns, file) in candidates {
        if stopping() || size > budget {
            break;
        }
        let mut peers = d.store.ns_peers(&ns).map_err(|e| e.to_string())?;
        peers.extend(ns_holders(d, &ns).into_iter().filter(|h| !peers.contains(h)).collect::<Vec<_>>());
        // Never over slow links (ADR-0014): spare copies aren't worth the airtime.
        peers.retain(|p| !d.quality(p).slow());
        if peers.is_empty() {
            continue;
        }
        println!("spare: copying {} ({size} B) of {ns} from {} peer(s)", file.root, peers.len());
        let deadline = Instant::now() + Duration::from_secs(300);
        if let Err(e) = fetch_range(d, &file, None, &peers, deadline, tier::SPARE, &mut Timing::new()).await {
            println!("spare: {}: {e}", file.root);
            continue;
        }
        if !complete(&d.store, &file) {
            continue;
        }
        // Served on, like a kept copy: the library's members may ask this node.
        d.store.register_serving(&file_chunks(&d.store, &file)?).map_err(|e| e.to_string())?;
        budget = budget.saturating_sub(size);
        filled += 1;
    }
    if filled > 0 {
        println!("spare: {filled} file(s) copied into free space, rarest first");
    }
    Ok(())
}

/// A read spreads over several known holders when it needs at least this many chunks.
const SPREAD_MIN_CHUNKS: usize = 32;
/// Holders a read spreads over at most.
const SPREAD_MAX_HOLDERS: usize = 3;

/// Fetches `missing` from several `holders` at once, a part from each (the
/// holder map's load spreading, ADR-0010). What a holder failed to bring
/// stays missing and is asked of the next source. True if anything arrived.
async fn fetch_spread(d: &Daemon, root: &Cid, missing: &[(Cid, vork_core::Seed)], holders: &[PeerId], deadline: Instant, tier: u8) -> Result<bool, String> {
    let mut links = Vec::new();
    for peer in holders {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, d.link_to(peer)).await {
            Ok(Ok(l)) => links.push((*peer, l)),
            _ => d.source_failed(root, peer),
        }
    }
    if links.len() < 2 {
        return Ok(false);
    }
    let per = missing.len().div_ceil(links.len());
    let left = deadline.saturating_duration_since(Instant::now());
    let rounds = futures_util::future::join_all(links.iter().zip(missing.chunks(per)).map(|((peer, link), part)| async move {
        let t0 = Instant::now();
        let round = seek_round(&d.transport, *link, part, d.private_requests, left).await;
        (peer, part, round, t0.elapsed())
    }))
    .await;
    let mut progressed = false;
    for (peer, part, round, took) in rounds {
        match round {
            Ok(round) => {
                d.saw_holding(root, peer, round.asked, round.held);
                let bytes: u64 = round.got.iter().map(|(_, ct, _)| ct.len() as u64).sum();
                let _ = d.store.record_transfer(peer, bytes, took.as_millis() as u64);
                let chunks: Vec<(Cid, Vec<u8>)> = round.got.into_iter().map(|(i, ct, _)| (part[i].0, ct)).collect();
                progressed |= !chunks.is_empty();
                d.store.insert_batch(&chunks, tier).map_err(|e| e.to_string())?;
            }
            Err(_) => {
                d.drop_link(peer);
                d.source_failed(root, peer);
            }
        }
    }
    Ok(progressed)
}


/// Threads answering requests from other nodes.
const SERVE_THREADS: usize = 8;

/// Wakes `crash_reports` (a new report).
static CRASH_WAKE: Notify = Notify::const_new();
/// Each node's reports kept in the crash library, the newest.
const CRASH_KEEP: usize = 50;

/// Moves the crash and trouble reports waiting here (see `crashlog`) into
/// library `lib` once this node has joined it (ADR-0036): never makes the
/// library (a node not in it keeps its reports), and keeps only this node's
/// newest `CRASH_KEEP` there.
async fn crash_reports(d: Arc<Daemon>, lib: String) {
    if lib.is_empty() {
        return;
    }
    tokio::time::sleep(Duration::from_secs(30)).await;
    let mut refused = false;
    while !stopping() {
        let joined = d.store.ns_info(&lib).ok().flatten().is_some();
        let waiting = crashlog::pending();
        if joined && !waiting.is_empty() {
            let mut sent = 0;
            for path in waiting {
                let Some(name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else { continue };
                let Some((ms, kind, source)) = crashlog::parse_name(&name) else {
                    let _ = std::fs::remove_file(&path);
                    continue;
                };
                let Ok(data) = std::fs::read(&path) else { continue };
                let attrs = vec![
                    ("path".to_string(), AttrValue::Str(format!("/{}/{name}", d.device))),
                    ("type".to_string(), AttrValue::Str("text/plain".into())),
                    ("mtime".to_string(), AttrValue::Int(ms as i64)),
                    ("kind".to_string(), AttrValue::Str(kind)),
                    ("source".to_string(), AttrValue::Str(source)),
                    ("device".to_string(), AttrValue::Str(d.device.clone())),
                    ("node".to_string(), AttrValue::Str(d.node_hex.clone())),
                    ("version".to_string(), AttrValue::Str(env!("CARGO_PKG_VERSION").into())),
                ];
                match transaction(&d, &lib, vec![TxStep::Create { attrs, data: Some(data) }]).await {
                    Ok(_) => {
                        let _ = std::fs::remove_file(&path);
                        sent += 1;
                        refused = false;
                    }
                    Err(e) => {
                        if !refused {
                            eprintln!("crash reports: kept here, library {lib} refused them: {e}");
                            refused = true;
                        }
                        break;
                    }
                }
            }
            if sent > 0 {
                println!("crash reports: {sent} written to library {lib}");
                prune_crash_reports(&d, &lib).await;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(600)) => {}
            _ = CRASH_WAKE.notified() => {}
        }
    }
}

/// This node's reports in `lib` beyond the newest `CRASH_KEEP`, deleted.
async fn prune_crash_reports(d: &Daemon, lib: &str) {
    let Ok(Response::Records { records }) = Box::pin(handle(d, Request::Query { ns: lib.to_string(), terms: vec![format!("node={}", d.node_hex)], at: None })).await else {
        return;
    };
    let time = |r: &RecordView| r.attrs.iter().find(|(k, _)| k == "mtime").and_then(|(_, v)| if let AttrValue::Int(t) = v { Some(*t) } else { None }).unwrap_or(0);
    let mut mine: Vec<(i64, String)> = records.iter().map(|r| (time(r), r.id.clone())).collect();
    if mine.len() <= CRASH_KEEP {
        return;
    }
    mine.sort();
    let old: Vec<TxStep> = mine[..mine.len() - CRASH_KEEP].iter().map(|(_, id)| TxStep::Delete { id: id.clone() }).collect();
    let n = old.len();
    match transaction(d, lib, old).await {
        Ok(_) => println!("crash reports: {n} older one(s) of this node's removed from {lib}"),
        Err(e) => eprintln!("crash reports: removing older ones from {lib}: {e}"),
    }
}

/// Followed channels' libraries belong to their writer.
fn writable(ns: &str) -> Result<(), String> {
    if ns.starts_with("ch-") {
        return Err(format!("{ns} is a followed channel's library: read-only here"));
    }
    Ok(())
}

/// The channel a library's own writes go to (separate from channels that
/// publish snapshots, like `channel publish-ns`).
fn ns_channel(ns: &str) -> String {
    format!("ns:{ns}")
}

/// The library's identity (creator, read key); created on first write, with
/// this node as its creator (ADR-0017).
fn ensure_namespace(d: &Daemon, ns: &str) -> Result<ChannelAddr, String> {
    if let Some((creator, read_key)) = d.store.ns_info(ns).map_err(|e| e.to_string())? {
        return Ok(ChannelAddr { writer: creator, read_key });
    }
    // The creator's writer identity (X25519 ‖ Ed25519) and the first read key.
    let mut identity = [0u8; 64];
    let mut read_key = [0u8; 32];
    getrandom::fill(&mut identity).expect("OS entropy");
    getrandom::fill(&mut read_key).expect("OS entropy");
    let seed: [u8; 32] = identity[32..].try_into().unwrap();
    d.store.create_channel(&ns_channel(ns), seed, read_key).map_err(|e| e.to_string())?;
    let creator = ChannelKey::from_secrets(seed, read_key).writer();
    d.store.set_ns_identity(ns, &identity).map_err(|e| e.to_string())?;
    d.store.set_ns_info(ns, &creator, &read_key).map_err(|e| e.to_string())?;
    Ok(ChannelAddr { writer: creator, read_key })
}

/// The library's address with its newest read key known here.
fn current_addr(d: &Daemon, ns: &str) -> Result<ChannelAddr, String> {
    let (creator, _) = d.store.ns_info(ns).map_err(|e| e.to_string())?.ok_or_else(|| format!("no library {ns}"))?;
    let keys = d.store.ns_keys(ns).map_err(|e| e.to_string())?;
    Ok(ChannelAddr { writer: creator, read_key: *keys.last().expect("a library has a key") })
}

/// Makes `key` this node's current read key for the library: later commits
/// and heads are encrypted with it.
fn use_key(d: &Daemon, ns: &str, key: &[u8; 32]) -> Result<(), String> {
    d.store.add_ns_key(ns, key).map_err(|e| e.to_string())?;
    if let Some(mut c) = d.store.own_channel(&ns_channel(ns)).map_err(|e| e.to_string())?
        && c.read_key != *key
    {
        c.read_key = *key;
        d.store.update_own_channel(&c).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The signing key of an own channel: its own library, or a member's key
/// writing to another's (ADR-0017).
fn channel_key(d: &Daemon, c: &vork_store::OwnChannel) -> ChannelKey {
    channel_key_in(&d.store, c)
}

fn channel_key_in(store: &SlabStore, c: &vork_store::OwnChannel) -> ChannelKey {
    match store.member_channel(&c.name).ok().flatten() {
        Some(ns_id) => ChannelKey::member(c.signing_seed, c.read_key, ns_id),
        None => ChannelKey::from_secrets(c.signing_seed, c.read_key),
    }
}

/// Stores a write session's content and commits it (with `attrs`) as one
/// version. The base content the new one keeps is fetched first if it isn't
/// here; then the content is streamed into the store, never whole in memory.
async fn commit_session(d: &Daemon, s: &WriteSession, attrs: Vec<(String, AttrValue)>) -> Result<Vec<RecordView>, String> {
    let pieces = s.pieces(0..s.size);
    if let Some(base) = &s.base {
        for (range, piece) in &pieces {
            if *piece == Piece::Base {
                ensure_local(d, base, range.clone(), Some(&s.ns), Duration::from_secs(120)).await?;
            }
        }
    }
    let reader = SessionReader { pieces: pieces.into(), spool: s.spool.try_clone().map_err(|e| e.to_string())?, base: s.base, store: d.store.clone() };
    let store = d.store.clone();
    let record = format!("vork-record/{}/{}", s.ns, hex(&s.id));
    let file = tokio::task::spawn_blocking(move || -> Result<FileRef, String> {
        let secret = secret(&store, false, Some(&record));
        let opts = manifest::WriteOpts { stable_padding: true, ..Default::default() };
        let mut pinned = vork_store::TrackedPinned::new(&store);
        let (file, blobs) = match manifest::write_reader(&mut pinned, &secret, reader, opts)
            .map_err(|e| e.to_string())
            .and_then(|w| pinned.flush().map(|_| w).map_err(|e| e.to_string()))
        {
            Ok(w) => w,
            Err(e) => {
                let _ = pinned.roll_back();
                return Err(e);
            }
        };
        let tokens: Vec<_> = blobs.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))).collect();
        store.register_serving(&tokens).map_err(|e| e.to_string())?;
        Ok(file)
    })
    .await
    .map_err(|e| e.to_string())??;
    d.store.need_file(&file).map_err(|e| e.to_string())?;
    d.upkeep_wake.notify_one();
    transaction(d, &s.ns, vec![TxStep::Set { id: hex(&s.id), attrs, unset: Vec::new(), data: None, blocks: Some(vec![file.to_string()]) }]).await
}

/// Stores content for record `id` under the record's own secret (its
/// versions dedup against each other) and keeps it placed.
async fn store_content(d: &Daemon, ns: &str, id: &RecordId, data: Vec<u8>) -> Result<FileRef, String> {
    let store = d.store.clone();
    let secret_name = format!("vork-record/{ns}/{}", hex(id));
    let file = tokio::task::spawn_blocking(move || store_file(&store, &data, false, false, Some(&secret_name), manifest::WriteOpts::default()))
        .await
        .map_err(|e| e.to_string())??;
    d.store.need_file(&file).map_err(|e| e.to_string())?;
    d.upkeep_wake.notify_one();
    Ok(file)
}

/// Applies `steps` as one commit (one version, ADR-0006): content is stored
/// first, then every step's operations are written together, so other
/// members see all of them or none. Returns the created and changed records,
/// in step order. Content replaced or deleted stops being kept elsewhere
/// (earlier versions stay here as history).
async fn transaction(d: &Daemon, ns: &str, steps: Vec<TxStep>) -> Result<Vec<RecordView>, String> {
    writable(ns)?;
    if steps.is_empty() {
        return Err("an empty transaction".into());
    }
    let mut ops = Vec::new();
    let mut touched: Vec<RecordId> = Vec::new();
    let mut replaced: Vec<FileRef> = Vec::new();
    let mut deleted: Vec<FileRef> = Vec::new();
    let mut seen: std::collections::HashSet<RecordId> = std::collections::HashSet::new();
    for step in steps {
        let (id, attrs, unset, data) = match step {
            TxStep::Create { attrs, data } => {
                let mut id: RecordId = [0; 16];
                getrandom::fill(&mut id).expect("OS entropy");
                (id, attrs, Vec::new(), data)
            }
            TxStep::Set { id, attrs, unset, data, blocks } => {
                let id = parse_record_id(&id)?;
                if !seen.contains(&id) {
                    let before = d.store.get_record(ns, &id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no such record {}", hex(&id)))?;
                    if data.is_some() {
                        replaced.extend(before.blocks);
                    } else if let Some(caps) = &blocks {
                        // Blocks it keeps (its content, when thumbnails are
                        // added) aren't replaced: counting them would read
                        // every record of every library on each such write.
                        let kept: std::collections::HashSet<Cid> = caps.iter().filter_map(|c| c.parse::<FileRef>().ok()).map(|f| f.root).collect();
                        replaced.extend(before.blocks.into_iter().filter(|b| !kept.contains(&b.root)));
                    }
                }
                if let Some(caps) = blocks {
                    let refs: Vec<FileRef> = caps
                        .iter()
                        .map(|c| c.parse().map_err(|e: vork_core::ManifestError| e.to_string()))
                        .collect::<Result<_, _>>()?;
                    // The record's content is its first block; the others are
                    // its thumbnails and the like (ADR-0026), not its size.
                    if let (false, Some(first)) = (attrs.iter().any(|(k, _)| k == "size"), refs.first()) {
                        ops.push(Op::Set(id, "size".into(), Value::Int(first.size as i64)));
                    }
                    for f in &refs {
                        d.store.need_file(f).map_err(|e| e.to_string())?;
                    }
                    ops.push(Op::Blocks(id, refs));
                }
                (id, attrs, unset, data)
            }
            TxStep::Delete { id } => {
                let id = parse_record_id(&id)?;
                if let Some(rec) = d.store.get_record(ns, &id).map_err(|e| e.to_string())? {
                    deleted.extend(rec.blocks);
                } else if !seen.contains(&id) {
                    return Err(format!("no such record {}", hex(&id)));
                }
                ops.push(Op::Delete(id));
                touched.retain(|t| *t != id);
                continue;
            }
        };
        seen.insert(id);
        ops.extend(unset.into_iter().map(|k| Op::Unset(id, k)));
        let has_size = attrs.iter().any(|(k, _)| k == "size");
        for (k, v) in attrs {
            ops.push(Op::Set(id, k, to_value(&v)?));
        }
        if let Some(data) = data {
            if !has_size {
                ops.push(Op::Set(id, "size".into(), Value::Int(data.len() as i64)));
            }
            ops.push(Op::Blocks(id, vec![store_content(d, ns, &id, data).await?]));
        }
        if !touched.contains(&id) {
            touched.push(id);
        }
    }
    write_ops(d, ns, ops).await?;
    // Content no record uses any more: no longer kept elsewhere; deleted
    // records' content also becomes evictable here.
    // (Reads every record of every library: only when something was replaced
    // or deleted. An import of new records skipped it after the scale test
    // found every write getting slower with the library's size.)
    let still_used: std::collections::HashSet<Cid> = if replaced.is_empty() && deleted.is_empty() {
        Default::default()
    } else {
        d.store
            .namespaces()
            .map_err(|e| e.to_string())?
            .iter()
            .flat_map(|n| d.store.records(n).unwrap_or_default())
            .flat_map(|r| r.blocks.into_iter().map(|b| b.root))
            .collect()
    };
    for old in replaced.iter().filter(|b| !still_used.contains(&b.root)) {
        d.store.unneed_file(&old.root).map_err(|e| e.to_string())?;
    }
    let gone: Vec<FileRef> = deleted.iter().filter(|b| !still_used.contains(&b.root)).cloned().collect();
    forget_all(d, &gone)?;
    let mut out = Vec::new();
    for id in touched {
        let rec = d.store.get_record(ns, &id).map_err(|e| e.to_string())?.ok_or("record not visible after writing")?;
        out.push(view(&rec));
    }
    Ok(out)
}

/// One modification of a library (ADR-0006, ADR-0017): its operations are
/// committed to this node's writer chain, then the library is rebuilt by
/// merging every writer chain held here.
async fn write_ops(d: &Daemon, ns: &str, mut ops: Vec<Op>) -> Result<u64, String> {
    // A storage-less node writes on top of its own chain: back first.
    if own_chain_missing(d, ns) {
        restore_own(d, ns).await.map_err(|e| format!("{ns}: this node's own changes aren't back yet after the restart: {e}"))?;
    }
    let new = d.store.ns_info(ns).map_err(|e| e.to_string())?.is_none();
    ensure_namespace(d, ns)?;
    if new && let Some(identity) = d.store.ns_identity(ns).map_err(|e| e.to_string())? {
        ops.insert(0, Op::Identity(keywrap::public(&identity)));
        ops.insert(1, Op::Node(own_node(d)?));
    }
    // A hybrid logical clock (ADR-0017): a commit is never stamped before one
    // already merged here. Otherwise a writer whose clock is behind the granter's
    // would stamp its first writes before its own grant, and every reader
    // would ignore them.
    // An own write merges only its own commits (ADR-0042 §14): what a sync
    // fetched is the sync's to merge. Every new commit's control is merged
    // first all the same: a grant, revoke or new read key just fetched
    // counts for this write as before.
    let not_before = if new {
        0
    } else {
        // (A merge can wait for a rebuild under way: off the async worker.)
        let merged = blocking(|| merge(d, ns, true))?;
        let own = own_writer(d, ns)?;
        // Writes before this node's grant has arrived would never count (they'd
        // be stamped before it): refuse them clearly instead of losing them.
        let writes_data = ops.iter().any(|op| matches!(op, Op::Set(..) | Op::Unset(..) | Op::Blocks(..) | Op::Delete(_)));
        if writes_data && merged.writers.get(&own).is_some_and(|r| !r.contains(&Right::Write)) {
            return Err(format!("this node reads {ns} (a member invited to read): it may not write to it"));
        }
        let held = ns_entry_get(d, ns).and_then(|e| e.lock().unwrap().control.clone());
        if writes_data && !merged.writers.contains_key(&own) && held.is_some_and(|c| c.revoked(&own)) {
            return Err(format!("this node's right to write to {ns} was revoked (writer {}…)", &hex(&own)[..12]));
        }
        if writes_data && !merged.writers.get(&own).is_some_and(|r| r.contains(&Right::Write)) {
            return Err(format!(
                "this node may not write to {ns} yet: its grant hasn't reached it (writer {}…; try again after the next sync)",
                &hex(&own)[..12]
            ));
        }
        // After its grant too, and any control held (a grant fetched and
        // not merged yet, from a node whose clock is ahead).
        let control_after = ns_entry_get(d, ns)
            .and_then(|e| e.lock().unwrap().control.as_ref().and_then(|c| c.control().last().map(|(s, _)| s.0 + 1)))
            .unwrap_or(0);
        applied_after(d, ns).max(control_after).min(stamp_limit())
    };
    // Only a change to keep tags or rules, or a deletion, can change what's
    // kept: own new content is kept anyway (deciding it read every record on
    // each write; the scale test's import got slower with every record).
    let keep_may_change = ops.iter().any(|op| match op {
        Op::Set(_, k, v) => k == "keep" || k.starts_with("keep:") || (k == "type" && *v == Value::Str("keep-rule".into())) || k == "query" || k == "device",
        Op::Unset(_, k) => k == "keep" || k.starts_with("keep:") || k == "query" || k == "device",
        Op::Delete(_) => true,
        _ => false,
    });
    let (seq, _) = publish_channel(d, &ns_channel(ns), OpsFile { ops }.encode(), false, not_before).await?;
    blocking(|| merge(d, ns, true))?;
    if keep_may_change {
        apply_keep(d, ns, &d.store.records(ns).map_err(|e| e.to_string())?)?;
    }
    Ok(seq)
}

/// Whether this device keeps `r`'s content (ADR-0005): its `keep` or
/// `keep:<device>` attribute is true, or a keep rule for this device (or for
/// every device) matches it; in `all` mode, every record.
fn kept(r: &Record, device: &str, all: bool, rules: &[Vec<vork_store::Term>]) -> bool {
    let tagged = |k: &str| matches!(r.attrs.get(k), Some(Value::Bool(true)));
    all || tagged("keep") || tagged(&format!("keep:{device}")) || rules.iter().any(|terms| terms.iter().all(|t| t.matches(r)))
}

/// The keep rules of a library that apply to this device: records with
/// `type = "keep-rule"`, a `query` of comma-separated terms (as `vork query`
/// takes them) and an optional `device`.
fn keep_rules(records: &[Record], device: &str) -> Vec<Vec<vork_store::Term>> {
    let s = |r: &Record, k: &str| match r.attrs.get(k) {
        Some(Value::Str(v)) => Some(v.clone()),
        _ => None,
    };
    records
        .iter()
        .filter(|r| s(r, "type").as_deref() == Some("keep-rule"))
        .filter(|r| s(r, "device").is_none_or(|d| d.eq_ignore_ascii_case(device)))
        .filter_map(|r| {
            let q = s(r, "query")?;
            let terms: Vec<_> = q.split(',').map(str::trim).filter(|t| !t.is_empty()).map(vork_store::Term::parse).collect::<Result<_, _>>().ok()?;
            (!terms.is_empty()).then_some(terms)
        })
        .collect()
}

/// A share's definition (ADR-0021), from its record in the source library.
struct ShareDef {
    addr: ChannelAddr,
    terms: Vec<vork_store::Term>,
    ids: Vec<RecordId>,
    omit: Vec<String>,
}

fn share_def(r: &Record) -> Option<ShareDef> {
    let strs = |k: &str| match r.attrs.get(k) {
        Some(Value::List(items)) => items.iter().filter_map(|v| if let Value::Str(s) = v { Some(s.clone()) } else { None }).collect(),
        _ => Vec::new(),
    };
    let addr = match r.attrs.get("share") {
        Some(Value::Str(a)) => a.parse().ok()?,
        _ => return None,
    };
    let terms = match r.attrs.get("select") {
        Some(Value::Str(q)) => q.split(',').map(str::trim).filter(|t| !t.is_empty()).map(vork_store::Term::parse).collect::<Result<_, _>>().ok()?,
        _ => Vec::new(),
    };
    let ids: Vec<RecordId> = strs("ids").iter().filter_map(|i| parse_record_id(i).ok()).collect();
    (!terms.is_empty() || !ids.is_empty()).then_some(ShareDef { addr, terms, ids, omit: strs("omit") })
}

/// Brings a share up to date with its source (ADR-0021): every selected
/// record copied (attributes but the omitted ones, content by reference)
/// under its derived ID, changed copies changed, copies no longer selected
/// deleted, in one commit. Does nothing on a node that doesn't hold the
/// share library or may not write to it yet. Returns how many records
/// changed.
async fn sync_share(d: &Daemon, source: &str, def: &Record) -> Result<usize, String> {
    let Some(sd) = share_def(def) else { return Ok(0) };
    let mut target = None;
    for ns in d.store.ns_names().map_err(|e| e.to_string())? {
        if d.store.ns_info(&ns).map_err(|e| e.to_string())?.is_some_and(|(creator, _)| creator == sd.addr.writer) {
            target = Some(ns);
        }
    }
    let Some(target) = target else { return Ok(0) };
    let ns_id = sd.addr.ns_id();
    let skip = |r: &Record| matches!(r.attrs.get("type"), Some(Value::Str(t)) if t == share::DEFINITION_TYPE || t == "keep-rule");
    let selected: Vec<Record> = if sd.ids.is_empty() {
        d.store.query(source, &sd.terms).map_err(|e| e.to_string())?
    } else {
        sd.ids.iter().filter_map(|id| d.store.get_record(source, id).ok().flatten()).collect()
    };
    let mut want: HashMap<RecordId, (std::collections::BTreeMap<String, Value>, Vec<FileRef>)> = HashMap::new();
    for r in selected.iter().filter(|r| !skip(r)) {
        want.insert(share::record_id(&r.id, &ns_id), (share::copy_attrs(&r.attrs, &sd.omit), r.blocks.clone()));
    }
    let have: HashMap<RecordId, Record> = d.store.records(&target).map_err(|e| e.to_string())?.into_iter().map(|r| (r.id, r)).collect();
    // Write-back: what members added goes into the source; what can't be
    // placed there stays in the share as the member left it.
    let (written_back, left) = write_back(d, source, &target, &sd, def, &want, &have).await?;
    let mut ops = Vec::new();
    let mut changed = written_back;
    for (id, (attrs, blocks)) in &want {
        let before = have.get(id);
        let n = ops.len();
        if let Some(b) = before {
            ops.extend(b.attrs.keys().filter(|k| !attrs.contains_key(*k)).map(|k| Op::Unset(*id, k.clone())));
        }
        for (k, v) in attrs {
            if before.and_then(|b| b.attrs.get(k)) != Some(v) {
                ops.push(Op::Set(*id, k.clone(), v.clone()));
            }
        }
        let roots = |bs: &[FileRef]| bs.iter().map(|b| b.root).collect::<Vec<_>>();
        if !blocks.is_empty() && before.is_none_or(|b| roots(&b.blocks) != roots(blocks)) {
            ops.push(Op::Blocks(*id, blocks.clone()));
        }
        changed += usize::from(ops.len() > n);
    }
    for id in have.keys().filter(|id| !want.contains_key(*id) && !left.contains(*id)) {
        ops.push(Op::Delete(*id));
        changed += 1;
    }
    if ops.is_empty() && written_back == 0 {
        return Ok(0);
    }
    if written_back > 0 {
        // The source has the members' additions now: their copies at once,
        // not at the next pass.
        if !ops.is_empty() {
            write_ops(d, &target, ops).await?;
        }
        return Ok(changed + Box::pin(sync_share(d, source, def)).await?);
    }
    match write_ops(d, &target, ops).await {
        Ok(_) => Ok(changed),
        // Another owner node's share, its grant not here yet: next time.
        Err(e) if e.contains("may not write") => Ok(0),
        Err(e) => Err(e),
    }
}

/// Write-back (ADR-0021): records members added to the share (written by a
/// writer without `grant`; the owner's nodes hold `grant`) that aren't
/// copies of the source are written into the source where the share's
/// selection says: a folder share's path prefix (the file keeps its name),
/// an album's name, any other `key=value` of the selection. The source
/// record's ID is derived from the member's (`share::writeback_id`), so
/// several owner nodes write the same record. The member's record then goes
/// from the share, and the copy of the new source record takes its place.
/// One that still doesn't fit the selection is left in the share. Members'
/// changes to copies of the owner's records don't flow back.
/// Returns how many were written back, and the records left alone.
async fn write_back(
    d: &Daemon,
    source: &str,
    target: &str,
    sd: &ShareDef,
    def: &Record,
    want: &HashMap<RecordId, (std::collections::BTreeMap<String, Value>, Vec<FileRef>)>,
    have: &HashMap<RecordId, Record>,
) -> Result<(usize, std::collections::HashSet<RecordId>), String> {
    let mut left = std::collections::HashSet::new();
    let Ok(merged) = materialize(d, target) else { return Ok((0, left)) };
    let members: std::collections::HashSet<vork_core::ops::WriterKey> = merged
        .writers
        .iter()
        .filter(|(_, rights)| rights.contains(&Right::Write) && !rights.contains(&Right::Grant))
        .map(|(w, _)| *w)
        .collect();
    if members.is_empty() {
        return Ok((0, left));
    }
    // What members wrote since the checkpoint, read a commit at a time.
    let added: std::collections::HashSet<RecordId> = {
        let Ok((addr, _, heads)) = chain_heads(d, target) else { return Ok((0, left)) };
        let floors = checkpoint_floors(d, target);
        let mut ids = std::collections::HashSet::new();
        for (w, last) in heads.into_iter().filter(|(w, _)| members.contains(w)) {
            walk_back(d, &addr, last, floors.get(&w).copied(), |_, _, file| {
                ids.extend(file.ops.iter().filter_map(|op| match op {
                    Op::Set(id, _, _) | Op::Blocks(id, _) => Some(*id),
                    _ => None,
                }));
            });
        }
        ids.into_iter().filter(|id| have.contains_key(id) && !want.contains_key(id)).collect()
    };
    let share_ns = sd.addr.ns_id();
    let mut new_ids = Vec::new();
    let mut ops = Vec::new();
    for id in &added {
        let r = &have[id];
        let mut attrs: std::collections::BTreeMap<String, Value> =
            r.attrs.iter().filter(|(k, _)| *k != "keep" && !k.starts_with("keep:")).map(|(k, v)| (k.clone(), v.clone())).collect();
        for t in &sd.terms {
            match t {
                vork_store::Term::Prefix(k, p) if k == "path" => {
                    let path = match attrs.get("path") {
                        Some(Value::Str(s)) => s.clone(),
                        _ => match attrs.get("name") {
                            Some(Value::Str(n)) => n.clone(),
                            _ => continue,
                        },
                    };
                    if !path.starts_with(p.as_str()) {
                        let name = path.rsplit('/').next().unwrap_or(&path);
                        attrs.insert("path".into(), Value::Str(format!("{}/{name}", p.trim_end_matches('/'))));
                    }
                }
                vork_store::Term::Eq(k, v) if k == "album" => {
                    let mut albums: Vec<Value> = match attrs.get("album") {
                        Some(Value::List(l)) => l.clone(),
                        Some(other) => vec![other.clone()],
                        None => Vec::new(),
                    };
                    if !albums.contains(v) {
                        albums.push(v.clone());
                    }
                    attrs.insert("album".into(), if albums.len() == 1 { albums.remove(0) } else { Value::List(albums) });
                }
                vork_store::Term::Eq(k, v) => {
                    attrs.insert(k.clone(), v.clone());
                }
                _ => {}
            }
        }
        let candidate = Record { id: share::writeback_id(id, &share_ns), attrs, blocks: r.blocks.clone() };
        if !sd.terms.iter().all(|t| t.matches(&candidate)) {
            left.insert(*id);
            continue;
        }
        ops.extend(candidate.attrs.iter().map(|(k, v)| Op::Set(candidate.id, k.clone(), v.clone())));
        if !candidate.blocks.is_empty() {
            ops.push(Op::Blocks(candidate.id, candidate.blocks.clone()));
        }
        new_ids.push((*id, candidate.id));
    }
    if new_ids.is_empty() {
        return Ok((0, left));
    }
    // A share of chosen records: the new ones join the selection.
    if !sd.ids.is_empty() {
        let mut ids: Vec<Value> = sd.ids.iter().map(|i| Value::Str(hex(i))).collect();
        ids.extend(new_ids.iter().map(|(_, s)| Value::Str(hex(s))));
        ops.push(Op::Set(def.id, "ids".into(), Value::List(ids)));
    }
    write_ops(d, source, ops).await?;
    let gone: Vec<Op> = new_ids.iter().map(|(member, _)| Op::Delete(*member)).collect();
    match write_ops(d, target, gone).await {
        Ok(_) | Err(_) => {} // the copy replaces it on the next pass either way
    }
    println!("share {target}: {} record(s) members added written back into {source}", new_ids.len());
    Ok((new_ids.len(), left))
}

/// Keeps every share whose source changed here up to date (ADR-0021), and
/// all of them once a minute (for shares whose library or grant arrived
/// later).
async fn share_keeper(d: Arc<Daemon>) {
    let mut seen: HashMap<String, u64> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    let def_term = vork_store::Term::parse(&format!("type={}", share::DEFINITION_TYPE)).expect("a valid term");
    loop {
        tokio::select! {
            _ = d.changed.notified() => {}
            _ = tick.tick() => seen.clear(),
        }
        // A burst of writes (an import) is one update.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let counts = d.changes.lock().unwrap().clone();
        for ns in d.store.ns_names().unwrap_or_default() {
            let count = counts.get(&ns).copied().unwrap_or(0);
            if seen.insert(ns.clone(), count) == Some(count) {
                continue;
            }
            for def in d.store.query(&ns, std::slice::from_ref(&def_term)).unwrap_or_default() {
                match sync_share(&d, &ns, &def).await {
                    Ok(0) => {}
                    Ok(n) => eprintln!("share of {ns}: {n} record(s) updated"),
                    Err(e) => eprintln!("share of {ns}: {e}"),
                }
            }
        }
    }
}

/// Content kept here for a library is served to its members, like the
/// library's commits and operations: a member whose only peer is another
/// member gets content a third member wrote through it (the four-node soak:
/// reads of RTR-2's files failed on rtr-4, whose only peer was the server,
/// which held them but wouldn't serve them). Requests still prove the
/// content's seed, which only members have; the cache tier (reading
/// history) stays unserved.
fn serve_if_kept(d: &Daemon, file: &FileRef) -> Result<(), String> {
    let kept = d
        .store
        .ns_names()
        .map_err(|e| e.to_string())?
        .iter()
        .any(|ns| d.store.ns_kept(ns).map(|k| k.iter().any(|f| f.root == file.root)).unwrap_or(false));
    if kept {
        let chunks = file_chunks(&d.store, file)?;
        d.store.register_serving(&chunks).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Pulls the content of the records this device keeps and pins it; content it
/// pulled for records no longer kept (or for replaced versions) becomes
/// evictable again. Content this node wrote is never released here.
fn apply_keep(d: &Daemon, ns: &str, records: &[Record]) -> Result<(), String> {
    // Followed channels keep by version; a storage-less node keeps nothing.
    if ns.starts_with("ch-") || d.no_storage {
        return Ok(());
    }
    let all = !d.store.ns_keep_by_rules(ns).map_err(|e| e.to_string())?;
    let rules = keep_rules(records, &d.device);
    // Its members, then the nodes they say hold copies (ADR-0035).
    let mut peers = d.store.ns_peers(ns).map_err(|e| e.to_string())?;
    peers.extend(ns_holders(d, ns).into_iter().filter(|h| !peers.contains(h)).collect::<Vec<_>>());
    let mut keep: std::collections::HashSet<Cid> = std::collections::HashSet::new();
    let mut already: std::collections::HashSet<Cid> = d.store.ns_kept(ns).map_err(|e| e.to_string())?.iter().map(|f| f.root).collect();
    let mut pulled = 0;
    for r in records.iter().filter(|r| kept(r, &d.device, all, &rules)) {
        for b in &r.blocks {
            keep.insert(b.root);
            if !already.insert(b.root) {
                continue; // already kept
            }
            if d.store.is_needed(&b.root).map_err(|e| e.to_string())? && !d.store.is_wanted(&b.root).unwrap_or(false) {
                continue; // this node's own content (or kept for another reason): not ours to release
            }
            d.store.set_ns_kept(ns, b, true).map_err(|e| e.to_string())?;
            pulled += 1;
            if complete(&d.store, b) {
                // Already here (read before, so in the cache tier): pin it.
                for (c, _) in file_chunks(&d.store, b)? {
                    if let Some(t) = d.store.tier(&c).map_err(|e| e.to_string())? {
                        d.store.set_tier(&c, (t & !tier::CACHE) | tier::PINNED).map_err(|e| e.to_string())?;
                    }
                }
                d.store.need_file(b).map_err(|e| e.to_string())?;
                serve_if_kept(d, b)?;
            } else if !d.store.is_wanted(&b.root).unwrap_or(false) {
                d.store.want_file(b, &peers).map_err(|e| e.to_string())?;
                d.wake.notify_one();
            }
        }
    }
    let dropped: Vec<FileRef> = d.store.ns_kept(ns).map_err(|e| e.to_string())?.into_iter().filter(|f| !keep.contains(&f.root)).collect();
    forget_all(d, &dropped)?;
    for f in &dropped {
        d.store.set_ns_kept(ns, f, false).map_err(|e| e.to_string())?;
    }
    let released = dropped.len();
    if pulled > 0 || released > 0 {
        let how = if all { "everything".to_string() } else { format!("by tags and {} rule(s) for {}", rules.len(), d.device) };
        println!("library {ns}: keeping {how}: {pulled} file(s) newly kept, {released} no longer kept");
    }
    Ok(())
}

/// One walked commit of a writer chain.
type Walked = (u64, Cid, Arc<WriterCommit>);
/// A commit chunk by CID and seed.
type CommitRef = (Cid, vork_core::Seed);

/// What's known per library between merges (ADR-0042). Its merge state is in
/// the store (`STATE` and its merge meta), not here: this holds only the
/// small part loaded from the meta, and bookkeeping for checkpoints and sync.
#[derive(Default)]
struct NsCache {
    /// The control part (rights, identities, nodes, rekeys), loaded from the
    /// store's merge meta on first use in this process.
    control: Option<Control>,
    /// How far each writer's chain is applied (sequence number, commit time,
    /// commit), as in the merge meta.
    applied: HashMap<[u8; 32], (u64, u64, Cid)>,
    /// Each writer's last accepted commit (seq of the applied point, time)
    /// where a rebuild passed over misdated commits, as in the merge meta:
    /// see [`last_time`].
    accepted: HashMap<[u8; 32], (u64, u64)>,
    /// How far other writers' chains were read past their applied point
    /// (by any merge's walk) with their control operations in `control`
    /// (sequence number, commit): an own write reads each commit for its
    /// control once, not on every write. Cleared whenever `control` is
    /// replaced.
    scanned: HashMap<[u8; 32], (u64, Cid)>,
    /// An own write found a rebuild needed and left it to the next full
    /// merge (the held control still let it write). Cleared by a rebuild
    /// whose catch-up after the swap finds every commit fine.
    rebuild_due: bool,
    /// A rebuild asked for while another was under way, and what it needs:
    /// cleared only by a build that does it (see [`Asked`]).
    asked: Option<Asked>,
    /// Commits applied since the last checkpoint.
    since_checkpoint: usize,
    /// Their operations: an import is a few commits of many.
    ops_since_checkpoint: usize,
    /// Fetch every chain whole on the next sync (to verify the checkpoint).
    fetch_whole: bool,
    /// Writers whose chain here has a missing commit below its head.
    gaps: std::collections::HashSet<[u8; 32]>,
    /// The checkpoint here didn't load (its chunks are gone): a lazily held
    /// library makes a new one once it has replayed every chain.
    checkpoint_unusable: bool,
    /// The state was built from every chain's start, not from a checkpoint:
    /// a lazily held library may then checkpoint it.
    from_start: bool,
    /// A new state was swapped in: the view is brought in line with it, and
    /// every record is checked for the library's deletion.
    reconcile: bool,
    /// Checkpoints grant holders named in commits after the local
    /// checkpoint (writer, sequence number, file); None until looked for.
    named: Option<Vec<([u8; 32], u64, FileRef)>>,
    /// A lazily held library needed a rebuild (ADR-0042 §12): it keeps what
    /// it has and waits for a grant holder's newer checkpoint.
    awaiting_checkpoint: bool,
    /// The thread whose rebuild of the library is under way (it lets the
    /// turn go between batches), if any: see [`Building`].
    building: Option<std::thread::ThreadId>,
    /// The last full catch-up applied every commit held (no rebuild asked
    /// for, none held back): the state explains every record it can here.
    caught_up: bool,
    /// Held leaves' spans (first and last ID) whose view records without
    /// state are still to go (ADR-0042 §13), once a catch-up is clean: until
    /// then a commit not applied may explain them (§12).
    stale_spans: Vec<(RecordId, RecordId)>,
}

/// A checkpoint is written after this many new commits (ADR-0018), or
/// after `CHECKPOINT_OPS` operations in fewer: an import of thousands of
/// records in a few commits was otherwise never checkpointed, every node
/// replaying it on each start.
const CHECKPOINT_EVERY: usize = 64;
const CHECKPOINT_OPS: usize = 10_000;

/// Walks a writer's chain back from `last`, newest first, until `stop`
/// (not visited), its start, or a commit or operations file missing here.
/// `visit` sees each commit with its operations (none for a commit the
/// writer declared lost in a newer one). Says whether the walk is complete:
/// it reached `stop` or the chain's start. An incomplete one visited only
/// what's contiguous to the head: a commit below it is missing here.
fn walk_back(d: &Daemon, addr: &ChannelAddr, last: Option<CommitRef>, stop: Option<Cid>, mut visit: impl FnMut(&Commit, Cid, OpsFile)) -> bool {
    let mut next = last;
    // Commits the writer declared lost in the newer ones walked so far.
    let mut lost = std::collections::HashSet::new();
    while let Some((cid, seed)) = next {
        if Some(cid) == stop {
            return true;
        }
        let Some(commit) = local_commit(d, addr, &cid, &seed) else { return false };
        let ops = match local_ops(d, &commit.root) {
            Some(ops) => ops,
            None if lost.contains(&cid) => OpsFile::default(),
            None => return false,
        };
        lost.extend(ops.ops.iter().filter_map(|op| if let Op::Lost(c) = op { Some(*c) } else { None }));
        next = commit.prev;
        visit(&commit, cid, ops);
    }
    true
}

/// A writer's chain, oldest first, back to `stop` (exclusive) or its start,
/// held in memory, and whether the walk is complete (see [`walk_back`]).
fn walk_ops_chain(d: &Daemon, addr: &ChannelAddr, last: Option<CommitRef>, stop: Option<Cid>) -> (Vec<Walked>, bool) {
    let mut out = Vec::new();
    let complete = walk_back(d, addr, last, stop, |c, cid, ops| {
        out.push((c.seq, cid, Arc::new(WriterCommit { seq: c.seq, time_ms: c.time_ms, ops: ops.ops })));
    });
    out.reverse();
    (out, complete)
}

/// Every writer chain of a library held in memory, oldest first.
type Chains = std::collections::BTreeMap<[u8; 32], Vec<Walked>>;

/// The writer this node writes `ns` as (its own chain's), without walking any chain.
fn own_writer(d: &Daemon, ns: &str) -> Result<[u8; 32], String> {
    let addr = current_addr(d, ns)?;
    Ok(match d.store.own_channel(&ns_channel(ns)).map_err(|e| e.to_string())? {
        Some(c) => channel_key(d, &c).writer(),
        None => addr.writer,
    })
}

/// Writers and their heads held here.
type Heads = Vec<([u8; 32], Option<CommitRef>)>;

/// Every writer's head held here, this node's own chain's first.
fn chain_heads(d: &Daemon, ns: &str) -> Result<(ChannelAddr, [u8; 32], Heads), String> {
    // Reading never makes a library (writes do, in write_ops): a read of one
    // just left made a new, empty one of the same name.
    let addr = current_addr(d, ns)?;
    let mut heads: Heads = Vec::new();
    let mut own_writer = addr.writer;
    if let Some(c) = d.store.own_channel(&ns_channel(ns)).map_err(|e| e.to_string())? {
        own_writer = channel_key(d, &c).writer();
        heads.push((own_writer, c.last));
    }
    for h in d.store.writer_heads(&addr.ns_id()).map_err(|e| e.to_string())? {
        if h.writer != own_writer {
            heads.push((h.writer, Some(h.commit)));
        }
    }
    Ok((addr, own_writer, heads))
}

/// Every writer chain of a library held here, in memory: this node's and
/// the others'. Back to the local checkpoint's frontier, unless `full`.
/// For what needs whole chains on demand (rebuilds, `rec history`,
/// verifying a checkpoint); merging reads only the commits not yet applied.
fn chains(d: &Daemon, ns: &str, full: bool) -> Result<(ChannelAddr, [u8; 32], Chains), String> {
    let (addr, own_writer, heads) = chain_heads(d, ns)?;
    let floors = if full { HashMap::new() } else { checkpoint_floors(d, ns) };
    let mut out = Chains::new();
    let mut complete_walks = Vec::new();
    for (writer, last) in heads {
        let (walked, complete) = walk_ops_chain(d, &addr, last, floors.get(&writer).copied());
        out.insert(writer, walked);
        complete_walks.push((writer, complete));
    }
    let arc = ns_entry(d, ns);
    let mut e = arc.lock().unwrap();
    for (writer, complete) in complete_walks {
        if complete {
            e.gaps.remove(&writer);
        } else {
            e.gaps.insert(writer);
        }
    }
    Ok((addr, own_writer, out))
}

/// Wakes `watch`es of `ns`: its records changed here (any of them, so its
/// log starts afresh: `Changes` from before answers "read it all").
fn ns_changed(d: &Daemon, ns: &str) {
    match d.store.log_afresh(ns) {
        Ok(count) => ns_changed_records(d, ns, count),
        Err(e) => eprintln!("{ns}: its change log: {e}"),
    }
}

/// Wakes `watch`es of `ns`: its records changed, and its change count
/// (lasting, in the store: ADR-0040) is now `count`.
fn ns_changed_records(d: &Daemon, ns: &str, count: u64) {
    raise_count(&mut d.changes.lock().unwrap(), ns, count);
    d.changed.notify_waiters();
}

/// Sets `ns`'s mirrored count to `count` unless it's already past it: two
/// writes' wake-ups can come in the other order, and each new count of a
/// library is above all its earlier ones.
fn raise_count(counts: &mut HashMap<String, u64>, ns: &str, count: u64) {
    let c = counts.entry(ns.to_string()).or_insert(count);
    *c = (*c).max(count);
}

/// `ns`'s change count: as last written here, else the store's.
fn change_count(d: &Daemon, ns: &str) -> Result<u64, String> {
    if let Some(c) = d.changes.lock().unwrap().get(ns).copied() {
        return Ok(c);
    }
    let c = d.store.change_count(ns).map_err(|e| e.to_string())?;
    d.changes.lock().unwrap().entry(ns.to_string()).or_insert(c);
    Ok(c)
}

/// The local checkpoint of `ns`, if it has one: decoded, or why it isn't.
fn local_checkpoint(d: &Daemon, ns: &str) -> Result<Option<Result<Checkpoint, String>>, String> {
    let Some(file) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())? else { return Ok(None) };
    Ok(Some(manifest::read_all(&*d.store, &file).map_err(|e| e.to_string()).and_then(|b| Checkpoint::decode(&b).map_err(|e| e.to_string()))))
}

/// The record a store error names as damaged in its merge state, if it does.
fn damaged(e: &vork_store::StoreError) -> Option<RecordId> {
    match e {
        vork_store::StoreError::Damaged { id, .. } => Some(*id),
        _ => None,
    }
}

/// The time after every commit applied in `ns` (0 if none): a new commit
/// is never stamped before it (a hybrid logical clock, ADR-0017). Each
/// writer's counts by [`last_time`] (not a misdated commit's), and never
/// more than a day ahead of this node's clock: a commit stamped later is
/// dropped by every node.
fn applied_after(d: &Daemon, ns: &str) -> u64 {
    let after = d.store.merge_meta(ns).ok().flatten().and_then(|m| m.applied.iter().map(|(w, a)| last_time(a, m.accepted.get(w)) + 1).max()).unwrap_or(0);
    after.min(stamp_limit())
}

/// The latest time a new commit may be stamped with: later, every node
/// drops it (`ops::accepted`).
fn stamp_limit() -> u64 {
    now_ms() + MAX_CLOCK_AHEAD_MS
}

/// The time a writer's next commit is checked against (misdated if before
/// it): its applied point's, unless a rebuild passed over misdated commits
/// at that point; then its last accepted commit's, as `ops::accepted`
/// checks it. The applied point itself (the checkpoint frontier) keeps
/// the last commit's own time, as every node has it.
fn last_time(applied: &(u64, u64, Cid), accepted: Option<&(u64, u64)>) -> u64 {
    accepted.filter(|(seq, _)| *seq == applied.0).map_or(applied.1, |(_, t)| *t)
}

/// First use of library `ns` in this process: its control part and applied
/// points from the store's merge meta. Nothing else is loaded. Whether it
/// rebuilt the library on the way (the upgrade, a damaged meta, a replay).
fn load_merge(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>) -> Result<bool, String> {
    let addr = current_addr(d, ns)?;
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    let checkpoint = local_checkpoint(d, ns)?;
    let unusable = |e: &str| {
        println!("library {ns}: checkpoint unusable ({e}); replaying the chains");
        arc.lock().unwrap().checkpoint_unusable = true;
    };
    let Some(meta) = d.store.merge_meta(ns).map_err(|e| e.to_string())? else {
        // The upgrade (ADR-0042 §8): a library from before the merge state
        // builds it once, aside, from the local checkpoint and the commits
        // since (else from the chains), and swaps it in. Apps read the view
        // as it was meanwhile.
        if let Some(Err(e)) = &checkpoint {
            unusable(e);
        }
        println!("library {ns}: building its merge state (once)");
        rebuild_in(d, ns, arc, turn, matches!(checkpoint, Some(Ok(_))))?;
        return Ok(true);
    };
    let control = match Control::decode(&addr.writer, &meta.control) {
        Ok(c) => c,
        Err(e) => {
            println!("{ns}: damaged merge meta ({e}), rebuilding");
            repair_in(d, ns, arc, turn)?;
            return Ok(true);
        }
    };
    {
        let mut e = arc.lock().unwrap();
        e.control = Some(control);
        e.scanned.clear();
        e.applied = meta.applied.into_iter().collect();
        e.accepted = meta.accepted.into_iter().collect();
        e.from_start = meta.from_start;
        // A swap a crash interrupted is brought in line.
        e.reconcile = true;
    }
    // A lazily held library checkpoints only a state built from every
    // chain's start (kept in the merge meta). One without a usable
    // checkpoint whose state isn't known to be so replays its chains once
    // to find out (streamed, as every rebuild): that it did is kept
    // (`replayed`), so a restart loads only the meta, even when the chains'
    // start isn't here. With no usable checkpoint there is none newer to
    // wait for (ADR-0042 §12): the chains are all it has.
    let replay_once = startup::replay_on_load(lazy, meta.from_start, meta.needs_history, meta.replayed);
    let mut rebuilt = false;
    match checkpoint {
        None if replay_once => {
            rebuild_in(d, ns, arc, turn, false)?;
            rebuilt = true;
        }
        Some(Err(e)) => {
            unusable(&e);
            if replay_once {
                rebuild_in(d, ns, arc, turn, false)?;
                rebuilt = true;
            }
        }
        // A checkpoint ahead of the state (one installed just before a
        // crash): the state starts from it, as it would have.
        Some(Ok(cp)) => {
            let applied = arc.lock().unwrap().applied.clone();
            if cp.frontier.iter().any(|f| applied.get(&f.writer).is_none_or(|a| a.0 < f.seq)) {
                rebuilt = true;
                if !reset_from_checkpoint(d, ns, arc, turn, &cp, false)? {
                    unusable("its state doesn't load");
                    rebuild_in(d, ns, arc, turn, false)?;
                }
            }
        }
        None => {}
    }
    Ok(rebuilt)
}

/// The upgrade at start (ADR-0042 §8): a library with no merge state yet
/// builds it now, before its first sync round, one library at a time.
fn upgrade(d: &Daemon, ns: &str) {
    static ONE: Mutex<()> = Mutex::new(());
    if ns.starts_with("ch-") || !matches!(d.store.merge_meta(ns), Ok(None)) || !matches!(d.store.ns_info(ns), Ok(Some(_))) {
        return;
    }
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    if !matches!(d.store.merge_meta(ns), Ok(None)) {
        return; // built meanwhile (a reader's merge)
    }
    if let Err(e) = materialize(d, ns) {
        eprintln!("library {ns}: building its merge state: {e}");
    }
}

/// How many checkpoint entries go into the store at a time.
const JOIN_BATCH: usize = 1_000;

/// What a rebuild did.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Rebuilt {
    /// A new state is swapped in and the view is in line with it.
    Built,
    /// The history before the checkpoint isn't here: the state stays as it
    /// is, and sync fetches the history, then rebuilds (ADR-0042 §12).
    NeedsHistory,
    /// A lazily held library: it keeps what it has and waits for a grant
    /// holder's newer checkpoint (ADR-0042 §12).
    AwaitsCheckpoint,
    /// Another rebuild is under way (its turn let go between batches): the
    /// next full merge rebuilds after it.
    Deferred,
}

/// What a rebuild asked for while another was under way needs (kept until a
/// build that does it has run; the strongest asked for counts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Asked {
    /// Any new state (a damaged entry's repair, a rebuild from the
    /// checkpoint).
    Fresh,
    /// One from the chains, not from a checkpoint (one dropped as wrong may
    /// be the one the build under way started from).
    FromChains,
    /// One from the chains whole (the history before the checkpoint has
    /// come), not one kept while it was missing.
    Whole,
}

impl Asked {
    /// Whether a build from `base` (a checkpoint, else the chains),
    /// `partial` or not, does what was asked.
    fn done_by(self, from_checkpoint: bool, partial: bool) -> bool {
        match self {
            Asked::Fresh => true,
            Asked::FromChains => !from_checkpoint,
            Asked::Whole => !from_checkpoint && !partial,
        }
    }
}

/// Marks a library's rebuild as under way on this thread while it lives:
/// one that takes the library's turn while the rebuild lets it go (an own
/// write, a reader's merge) leaves rebuilding to it.
struct Building<'a>(&'a Mutex<NsCache>, bool);

impl<'a> Building<'a> {
    /// None if another thread's rebuild of the library is under way.
    fn start(arc: &'a Mutex<NsCache>) -> Option<Building<'a>> {
        let me = std::thread::current().id();
        let mut e = arc.lock().unwrap();
        match e.building {
            Some(t) if t != me => None,
            Some(_) => Some(Building(arc, false)),
            None => {
                e.building = Some(me);
                Some(Building(arc, true))
            }
        }
    }
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.lock().unwrap().building = None;
        }
    }
}

/// A rebuild's commits as its walk found them (ADR-0042 §5): where each
/// counted commit is and how many operations it has, not the operations
/// (read again a batch at a time), and the control operations of the
/// commits that count (few and small: they go first).
#[derive(Default)]
struct RebuildWalk {
    /// The commits that count, each writer's oldest first; `commit` is
    /// kept only for those with no operations (declared lost, or empty).
    commits: Vec<Pending>,
    control: Vec<(vork_core::ops::Stamp, Op)>,
    /// Each writer's applied point after it: its last commit, at its own
    /// time (as every node has it in its checkpoint frontier).
    applied: std::collections::BTreeMap<[u8; 32], (u64, u64, Cid)>,
    /// Where they differ, the last accepted commit's time (see `last_time`).
    accepted: std::collections::BTreeMap<[u8; 32], (u64, u64)>,
    /// Every chain walked reaches back to its start.
    from_start: bool,
    /// Commits walked, and their operations (towards the next checkpoint).
    walked: usize,
    ops: usize,
    /// Checkpoints named in the commits after the checkpoint built from.
    named: Option<Vec<([u8; 32], u64, FileRef)>>,
    /// A partial state, kept while the history before the checkpoint is
    /// fetched: swapped in with the view left as it is, still marked as
    /// needing that history (ADR-0042 §12: never an emptier view).
    partial: bool,
}

/// One commit as a rebuild's walk keeps it: its place, and its control
/// operations.
type Placed = (Pending, Vec<(vork_core::ops::Stamp, Op)>);

/// Writer `w`'s commits after seq `after`, back from `last` to `stop`,
/// oldest first (see [`walk_back`]): places only, and each commit's control
/// operations and the checkpoints it names. Whether the walk is complete.
#[allow(clippy::too_many_arguments)]
fn walk_places(
    d: &Daemon,
    addr: &ChannelAddr,
    w: [u8; 32],
    last: Option<CommitRef>,
    stop: Option<Cid>,
    after: u64,
    let_in: &mut dyn FnMut(),
) -> (Vec<Placed>, bool, Vec<Named>) {
    let mut out = Vec::new();
    let mut named = Vec::new();
    let mut held_since = Instant::now();
    let complete = walk_back(d, addr, last, stop, |c, cid, file| {
        // A long walk lets an own write in now and then (ADR-0042 §14).
        if held_since.elapsed() >= vork_store::BATCH_TIME {
            let_in();
            held_since = Instant::now();
        }
        if c.seq <= after {
            return;
        }
        let mut control = Vec::new();
        for (i, op) in file.ops.iter().enumerate() {
            if ops::is_control(op) {
                control.push(((c.time_ms, w, c.seq, i as u32), op.clone()));
            }
            if let Op::Checkpoint(f) = op {
                named.push((w, c.seq, *f));
            }
        }
        let n = file.ops.len();
        // Nothing to read again for a commit with no operations (one
        // declared lost has no operations file to read).
        let commit = (n == 0).then(|| Arc::new(WriterCommit { seq: c.seq, time_ms: c.time_ms, ops: Vec::new() }));
        out.push((Pending { writer: w, seq: c.seq, cid, time_ms: c.time_ms, root: c.root, ops: n, commit }, control));
    });
    out.reverse();
    named.reverse();
    (out, complete, named)
}

/// A checkpoint named in a commit: its writer, the commit's seq, the file.
type Named = ([u8; 32], u64, FileRef);

/// Lets anyone waiting for the library's turn go first, when `may`.
fn let_in<'t, 'u>(turn: &'t mut startup::Turn<'u>, may: bool) -> impl FnMut() + use<'t, 'u> {
    move || {
        if may {
            turn.yield_to_waiters();
        }
    }
}

/// Notes which writers' chains here have a gap (walked incomplete).
fn note_gaps(arc: &Mutex<NsCache>, walks: Vec<([u8; 32], bool)>) {
    let mut e = arc.lock().unwrap();
    for (w, complete) in walks {
        if complete {
            e.gaps.remove(&w);
        } else {
            e.gaps.insert(w);
        }
    }
}

/// Every writer chain held here, from its start, for a rebuild: the
/// commits that count by the rule every node keeps (`ops::accepted`), and
/// each writer's applied point at its last commit. A writer whose chain has
/// a gap is left out until it's filled (its later commits alone would mark
/// it applied past the missing ones).
fn walk_from_start(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, may_yield: bool) -> Result<RebuildWalk, String> {
    let (addr, _, heads) = chain_heads(d, ns)?;
    let mut let_in = let_in(turn, may_yield);
    let now = now_ms();
    let mut out = RebuildWalk { from_start: true, ..Default::default() };
    let mut walks = Vec::new();
    for (w, last) in heads {
        let (walked, complete, _) = walk_places(d, &addr, w, last, None, 0, &mut let_in);
        walks.push((w, complete));
        out.walked += walked.len();
        out.ops += walked.iter().map(|(p, _)| p.ops).sum::<usize>();
        if walked.first().is_some_and(|(p, _)| p.seq != 1) {
            out.from_start = false;
        }
        if !complete {
            continue;
        }
        let dated: Vec<WriterCommit> = walked.iter().map(|(p, _)| WriterCommit { seq: p.seq, time_ms: p.time_ms, ops: Vec::new() }).collect();
        let accepted = ops::accepted(&dated, now);
        let last_time = accepted.last().map_or(0, |c| c.time_ms);
        let counted: std::collections::HashSet<u64> = accepted.iter().map(|c| c.seq).collect();
        if let Some((p, _)) = walked.last() {
            out.applied.insert(w, (p.seq, p.time_ms, p.cid));
            if last_time != p.time_ms {
                out.accepted.insert(w, (p.seq, last_time));
            }
        }
        for (p, control) in walked {
            if counted.contains(&p.seq) {
                out.control.extend(control);
                out.commits.push(p);
            }
        }
    }
    note_gaps(arc, walks);
    Ok(out)
}

/// The commits after checkpoint `cp`'s frontier, for a rebuild from it.
/// None when they can't go on from it as they did when they applied: a
/// commit dated before its writer's last one or more than a day ahead, or a
/// control operation older than the checkpoint's data (those rebuild from
/// the chains, as before). A writer whose chain here has a gap stays at the
/// frontier.
fn walk_since(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, may_yield: bool, cp: &Checkpoint) -> Result<Option<RebuildWalk>, String> {
    let (addr, _, heads) = chain_heads(d, ns)?;
    let mut let_in = let_in(turn, may_yield);
    let now = now_ms();
    let floors: HashMap<[u8; 32], &Frontier> = cp.frontier.iter().map(|f| (f.writer, f)).collect();
    let mut out = RebuildWalk { applied: cp.frontier.iter().map(|f| (f.writer, (f.seq, f.time_ms, f.commit))).collect(), named: Some(Vec::new()), ..Default::default() };
    let mut walks = Vec::new();
    let mut since_ok = true;
    for (w, last) in heads {
        let floor = floors.get(&w);
        let after = floor.map_or(0, |f| f.seq);
        let (walked, complete, named) = walk_places(d, &addr, w, last, floor.map(|f| f.commit), after, &mut let_in);
        walks.push((w, complete));
        out.named.get_or_insert_default().extend(named);
        if !complete || walked.first().is_some_and(|(p, _)| p.seq != after + 1) {
            continue;
        }
        let mut prev = floor.map_or(0, |f| f.time_ms);
        for (p, _) in &walked {
            if p.time_ms < prev || p.time_ms > now + MAX_CLOCK_AHEAD_MS {
                since_ok = false;
            }
            prev = p.time_ms;
        }
        if let Some((p, _)) = walked.last() {
            out.applied.insert(w, (p.seq, p.time_ms, p.cid));
        }
        out.walked += walked.len();
        out.ops += walked.iter().map(|(p, _)| p.ops).sum::<usize>();
        for (p, control) in walked {
            out.control.extend(control);
            out.commits.push(p);
        }
    }
    note_gaps(arc, walks);
    if !since_ok || out.control.iter().any(|(s, _)| cp.high.is_some_and(|h| h > *s)) {
        return Ok(None);
    }
    Ok(Some(out))
}

/// Builds library `ns`'s state aside (a new generation, ADR-0042 §11) from
/// checkpoint `base`'s records (those of the leaves held here, for a lazily
/// held library), if any, and `walk`'s commits, control first as
/// `State::build` does, a batch at a time; swaps it in with its meta in one
/// transaction, applies what came after the walk (`catch_up`), then brings
/// the view in line in bounded steps. Readers see the old state and view
/// until then. Between batches the library's turn goes to anyone waiting
/// (ADR-0042 §14): an own write applies to the state in use, and is applied
/// again onto the new one after the swap. False, changing nothing, if
/// `base`'s state doesn't load. `keep_view`: the view is left as it is (a
/// lazily held library, a state kept while history comes).
fn build(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, base: Option<&Checkpoint>, walk: RebuildWalk) -> Result<bool, String> {
    let Some(_building) = Building::start(arc) else {
        let mut e = arc.lock().unwrap();
        e.asked = e.asked.max(Some(Asked::FromChains));
        return Err(format!("library {ns}: a rebuild is under way; tried again after it"));
    };
    let addr = current_addr(d, ns)?;
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    let began = Instant::now();
    // With no state in use yet (the upgrade), nobody can merge meanwhile.
    let may_yield = {
        let mut e = arc.lock().unwrap();
        // Taken by this build: one asked for meanwhile sets it again.
        e.rebuild_due = false;
        e.control.is_some()
    };
    let generation = d.store.begin_shadow(ns).map_err(|e| e.to_string())?;
    let mut control = match base {
        Some(cp) => Control::new(&addr.writer, cp.control.iter().cloned().chain(walk.control).collect(), cp.high),
        None => Control::new(&addr.writer, walk.control, None),
    };
    // A lazily held library's leaves held here, by their first and last ID:
    // the view within them follows the new state (see below).
    let mut spans: Vec<(RecordId, RecordId)> = Vec::new();
    let refresh_held = lazy && base.is_some() && !walk.partial;
    if let Some(cp) = base {
        let mut buf: Vec<(RecordId, vork_core::ops::StampedRecord)> = Vec::new();
        let mut joined: Result<(), String> = Ok(());
        let mut held_since = Instant::now();
        let mut each = |id, r| {
            buf.push((id, r));
            if buf.len() >= JOIN_BATCH && joined.is_ok() {
                joined = d.store.join_into_shadow(ns, generation, buf.drain(..)).map_err(|e| e.to_string());
                if joined.is_ok() && stopping() {
                    joined = Err(STOPPED.into());
                }
            }
            // Reading and joining a big checkpoint takes a while: an own
            // write goes first every BATCH_TIME or so (ADR-0042 §14).
            if may_yield && held_since.elapsed() >= vork_store::BATCH_TIME {
                turn.yield_to_waiters();
                held_since = Instant::now();
            }
        };
        let read = if lazy {
            cp.for_each_present_leaf(&*d.store, |leaf| {
                if let (Some((first, _)), Some((last, _))) = (leaf.first(), leaf.last()) {
                    spans.push((*first, *last));
                }
                for (id, r) in leaf {
                    each(id, r);
                }
            })
        } else {
            cp.for_each(&*d.store, &mut each)
        };
        if let Err(e) = read {
            println!("library {ns}: checkpoint doesn't load: {e}");
            return Ok(false); // the shadow is dropped by the next one, or at start
        }
        joined?;
        d.store.join_into_shadow(ns, generation, buf.into_iter()).map_err(|e| e.to_string())?;
    }
    let total = walk.commits.len() as u64;
    let mut done = 0;
    for range in batches(walk.commits.iter().map(|p| p.ops)) {
        // A batch's commits at most in memory; each hold of the turn loads
        // and applies for about BATCH_TIME, then lets an own write in.
        let mut loaded: Vec<([u8; 32], Arc<WriterCommit>, Cid)> = Vec::with_capacity(range.len());
        let mut next = range.start;
        while next < range.end || !loaded.is_empty() {
            if may_yield {
                turn.yield_to_waiters();
            }
            if stopping() {
                return Err(STOPPED.into()); // the shadow is dropped by the next rebuild, or at start
            }
            if total > BATCH_COMMITS as u64 {
                progress(d, ns, "Rebuilding its records", done, Some(total));
            }
            let deadline = Instant::now() + vork_store::BATCH_TIME;
            while next < range.end && (loaded.is_empty() || Instant::now() < deadline) {
                let p = &walk.commits[next];
                let commit = match p.commit.clone() {
                    Some(c) => c,
                    None => match local_ops(d, &p.root) {
                        Some(ops) => Arc::new(WriterCommit { seq: p.seq, time_ms: p.time_ms, ops: ops.ops }),
                        None => {
                            // Gone since the walk (evicted): the next full
                            // merge rebuilds again, its walk finding the gap.
                            arc.lock().unwrap().rebuild_due = true;
                            return Err(format!("library {ns}: writer {}…'s version {} went missing during a rebuild; trying again", &hex(&p.writer)[..12], p.seq));
                        }
                    },
                };
                loaded.push((p.writer, commit, p.cid));
                next += 1;
            }
            #[cfg(test)]
            counts::peak(&counts::REBUILD_HELD, loaded.iter().map(|(_, c, _)| c.ops.len() as u64).sum());
            let n = d.store.apply_shadow_until(ns, generation, &mut control, &loaded, Some(deadline)).map_err(|e| e.to_string())?;
            loaded.drain(..n);
            done += n as u64;
        }
    }
    let partial = walk.partial;
    // In with its meta in one transaction: from the start only if built so,
    // a replay only if from the chains, the last accepted times, whether it
    // still waits for history; a crash leaves the old state with its own meta.
    let swap = vork_store::Swap {
        applied: walk.applied.clone(),
        accepted: walk.accepted.clone(),
        from_start: base.is_none() && walk.from_start,
        replayed: base.is_none(),
        keep_view: walk.partial || (lazy && base.is_some()),
        // A lazily held library's leaves held here are each exact: their
        // records' view follows them (the rest of the view stays).
        refresh_held,
        needs_history: walk.partial,
        // A whole library's state (the checkpoint's whole tree, or every
        // chain): a library being made whole is whole from this swap.
        whole: !lazy && !walk.partial,
    };
    d.store.swap_in_as(ns, generation, &control, swap).map_err(|e| e.to_string())?;
    {
        let mut e = arc.lock().unwrap();
        // Control and applied points as built: what was applied meanwhile
        // (an own write in a let-go turn) is past them, and `catch_up` below
        // walks it again, its control operations first.
        e.control = Some(control);
        e.scanned.clear();
        e.awaiting_checkpoint = false;
        e.applied = walk.applied.into_iter().collect();
        e.accepted = walk.accepted.into_iter().collect();
        if base.is_some() {
            e.since_checkpoint = walk.walked;
            e.ops_since_checkpoint = walk.ops;
            e.checkpoint_unusable = false;
        } else {
            e.since_checkpoint += walk.walked;
            e.ops_since_checkpoint += walk.ops;
        }
        e.from_start = base.is_none() && walk.from_start;
        e.reconcile = true;
        e.named = if base.is_some() { walk.named } else { None };
    }
    // What came after the walk (own writes meanwhile, a lazily held
    // library's commits since its checkpoint) applies onto the new state,
    // view and change log with it, before the view is brought in line:
    // records written meanwhile don't flicker out and back.
    let up = catch_up(d, ns, arc, turn, false)?;
    {
        let mut e = arc.lock().unwrap();
        e.caught_up = clean(&up);
        // Spans of another state's leaves don't count for this one. Nothing
        // they would have dropped stays shown by it: a build that doesn't
        // keep the view brings the whole view in line with its state; one
        // that keeps it while the history comes (partial) is followed by
        // one that doesn't; a lazy reset passes its own spans below.
        e.stale_spans.clear();
    }
    if up.rebuild && !up.damaged {
        // Something fetched meanwhile needs a rebuild again: this node's
        // own commits made meanwhile still go in now (as an own write's
        // merge would take them), not only after it.
        catch_up(d, ns, arc, turn, true)?;
    }
    if up.rebuild || up.damaged {
        if lazy && base.is_some() {
            await_checkpoint(d, ns, arc);
        } else {
            arc.lock().unwrap().rebuild_due = true;
        }
    } else {
        // Every commit since the walk applied onto the new state: an own
        // write's rebuild left for later (for a commit) is done with it.
        arc.lock().unwrap().rebuild_due = false;
    }
    {
        // A rebuild asked for meanwhile, only if this one did what it asked.
        let mut e = arc.lock().unwrap();
        if e.asked.is_some_and(|a| a.done_by(base.is_some(), partial)) {
            e.asked = None;
        }
    }
    reconcile(d, ns, "Rebuilding its records", turn)?;
    if refresh_held {
        // A record within a held leaf's span that the leaf lacks isn't in
        // the state (deleted, its tombstone pruned): out of the view too,
        // once every commit since applied (else one may explain it).
        drop_held_spans(d, ns, arc, turn, spans)?;
    }
    // (Set until here: a merge after a failed step goes on with it.)
    arc.lock().unwrap().reconcile = false;
    d.ns_progress.lock().unwrap().remove(ns);
    match base {
        Some(cp) => println!("library {ns}: state from checkpoint ({} writer(s)) and {total} commit(s) since, in {:.1} s", cp.frontier.len(), began.elapsed().as_secs_f64()),
        None => println!("library {ns}: rebuilt from its chains, {total} commit(s), in {:.1} s", began.elapsed().as_secs_f64()),
    }
    trim_memory();
    Ok(true)
}

/// Makes checkpoint `cp` library `ns`'s state, alone (see [`build`]); the
/// commits after it apply right after the swap. `keep_view`: the view is
/// left as it is (a state kept while history comes). False, changing
/// nothing, if its state doesn't load.
fn reset_from_checkpoint(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, cp: &Checkpoint, keep_view: bool) -> Result<bool, String> {
    let walk = RebuildWalk { applied: cp.frontier.iter().map(|f| (f.writer, (f.seq, f.time_ms, f.commit))).collect(), partial: keep_view, ..Default::default() };
    build(d, ns, arc, turn, Some(cp), walk)
}

/// A lazily held library that needed a rebuild keeps what it has and waits
/// for a grant holder's newer checkpoint (ADR-0042 §12).
fn await_checkpoint(d: &Daemon, ns: &str, arc: &Mutex<NsCache>) -> Rebuilt {
    if !std::mem::replace(&mut arc.lock().unwrap().awaiting_checkpoint, true) {
        println!("library {ns}: held lazily, it needs a newer checkpoint (a late grant or revoke, or a misdated commit); waiting for a grant holder's");
        d.ns_wake.notify_one();
    }
    Rebuilt::AwaitsCheckpoint
}

/// Rebuilds library `ns`'s state (a late grant or revoke, a misdated
/// commit, damaged state, the upgrade): built aside and swapped in (see
/// [`build`]). `from_checkpoint`: from the local checkpoint and the commits
/// since, if it loads and they go on from it (else from the chains).
/// From the chains: when the history before the checkpoint isn't here, the
/// view stays as it is and the library is marked as needing it. A lazily
/// held library is never replayed to a whole state while it has a usable
/// checkpoint: it waits for a newer one (ADR-0042 §12).
fn rebuild_in(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, from_checkpoint: bool) -> Result<Rebuilt, String> {
    #[cfg(test)]
    counts::bump(&counts::REBUILDS);
    let Some(_building) = Building::start(arc) else {
        // One under way let the turn go: this one runs on the next full
        // merge after it, unless that one did what this asks for.
        let need = if from_checkpoint {
            Asked::Fresh
        } else if d.store.merge_meta(ns).map_err(|e| e.to_string())?.is_some_and(|m| m.needs_history) {
            Asked::Whole
        } else {
            Asked::FromChains
        };
        let mut e = arc.lock().unwrap();
        e.asked = e.asked.max(Some(need));
        return Ok(Rebuilt::Deferred);
    };
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    let (unusable, may_yield) = {
        let e = arc.lock().unwrap();
        (e.checkpoint_unusable, e.control.is_some())
    };
    let checkpoint = match local_checkpoint(d, ns)? {
        Some(Ok(cp)) if !unusable => Some(cp),
        _ => None,
    };
    if lazy && checkpoint.is_some() && !from_checkpoint {
        return Ok(await_checkpoint(d, ns, arc));
    }
    if from_checkpoint && let Some(cp) = &checkpoint {
        if lazy {
            // The checkpoint's leaves held here, the view kept; the commits
            // since apply after the swap, through the view (`catch_up`). If
            // they need the chains whole, which a lazily held library
            // doesn't replay, it waits for a newer checkpoint.
            if reset_from_checkpoint(d, ns, arc, turn, cp, false)? {
                return Ok(if arc.lock().unwrap().awaiting_checkpoint { Rebuilt::AwaitsCheckpoint } else { Rebuilt::Built });
            }
            println!("library {ns}: checkpoint unusable (its state doesn't load); rebuilding from the chains");
            arc.lock().unwrap().checkpoint_unusable = true;
        } else if let Some(walk) = walk_since(d, ns, arc, turn, may_yield, cp)? {
            if build(d, ns, arc, turn, Some(cp), walk)? {
                return Ok(Rebuilt::Built);
            }
            println!("library {ns}: checkpoint unusable (its state doesn't load); rebuilding from the chains");
            arc.lock().unwrap().checkpoint_unusable = true;
        }
        // Else from the chains, as before.
    }
    let may_yield = may_yield || arc.lock().unwrap().control.is_some();
    // Whether it waited for the history already, before a reset below marks
    // it so.
    let needs_history = d.store.merge_meta(ns).map_err(|e| e.to_string())?.is_some_and(|m| m.needs_history);
    let walk = walk_from_start(d, ns, arc, turn, may_yield)?;
    // From the checkpoint it couldn't be (a misdated commit or late control
    // since it), and the history before it isn't here: the checkpoint alone
    // first, a clean state to keep while sync fetches that history (an
    // upgrade has none yet; a damaged one isn't worth keeping). The view
    // stays as it is meanwhile.
    if from_checkpoint
        && !walk.from_start
        && let Some(cp) = &checkpoint
        && !arc.lock().unwrap().checkpoint_unusable
        && !reset_from_checkpoint(d, ns, arc, turn, cp, true)?
    {
        arc.lock().unwrap().checkpoint_unusable = true;
    }
    let (loaded, unusable) = {
        let e = arc.lock().unwrap();
        (e.control.is_some(), e.checkpoint_unusable)
    };
    let has_checkpoint = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.is_some();
    // This node started from a checkpoint and doesn't hold the history
    // before it: sync fetches it. A usable state stays as it is until then;
    // without one, the library is built from what's here meanwhile, its view
    // left as it is. (Once only: if the history doesn't come either, build
    // from what's here, the view brought in line.)
    let plan = startup::rebuild_plan(walk.from_start, needs_history, has_checkpoint, loaded && !unusable);
    if plan.fetch_history {
        d.store.set_needs_history(ns, true).map_err(|e| e.to_string())?;
        println!("library {ns}: a rebuild needs the history before the checkpoint; fetching it");
        d.ns_wake.notify_one();
    }
    if !plan.build {
        return Ok(Rebuilt::NeedsHistory);
    }
    build(d, ns, arc, turn, None, RebuildWalk { partial: plan.fetch_history, ..walk })?;
    Ok(if plan.fetch_history { Rebuilt::NeedsHistory } else { Rebuilt::Built })
}

/// Repairs library `ns` (ADR-0042, "Repair"): a rebuild, from the local
/// checkpoint and the commits since when it has a usable one (the history
/// before it needn't be fetched), else from the chains.
fn repair_in(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>) -> Result<Rebuilt, String> {
    let usable = matches!(local_checkpoint(d, ns)?, Some(Ok(_))) && !arc.lock().unwrap().checkpoint_unusable;
    rebuild_in(d, ns, arc, turn, usable)
}

/// Rebuilds library `ns` now, in its merging turn (see [`rebuild_in`]). One
/// not loaded yet whose loading rebuilt it (the upgrade, a damaged meta) is
/// not rebuilt twice.
fn rebuild(d: &Daemon, ns: &str, from_checkpoint: bool) -> Result<Rebuilt, String> {
    let mut turn = d.merging.enter(ns);
    let arc = ns_entry(d, ns);
    if arc.lock().unwrap().control.is_none() && load_merge(d, ns, &arc, &mut turn)? {
        return Ok(Rebuilt::Built);
    }
    rebuild_in(d, ns, &arc, &mut turn, from_checkpoint)
}

/// Repairs library `ns` now, in its merging turn (see [`repair_in`]), not
/// twice (see [`rebuild`]).
fn repair(d: &Daemon, ns: &str) -> Result<Rebuilt, String> {
    let mut turn = d.merging.enter(ns);
    let arc = ns_entry(d, ns);
    if arc.lock().unwrap().control.is_none() && load_merge(d, ns, &arc, &mut turn)? {
        return Ok(Rebuilt::Built);
    }
    repair_in(d, ns, &arc, &mut turn)
}

/// Cuts commits (given by their operation counts) into batches of at most
/// `BATCH_COMMITS` commits and `BATCH_OPS` operations, one commit at least.
fn batches(ops: impl Iterator<Item = usize>) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut n, mut in_batch) = (0, 0, 0);
    for (i, len) in ops.enumerate() {
        if i > start && (i - start >= BATCH_COMMITS || in_batch + len > BATCH_OPS) {
            out.push(start..i);
            start = i;
            in_batch = 0;
        }
        in_batch += len;
        n = i + 1;
    }
    if n > start {
        out.push(start..n);
    }
    out
}

/// A commit not yet applied, as the walk found it: its operations kept
/// when few enough, else read again when its batch comes.
struct Pending {
    writer: [u8; 32],
    seq: u64,
    cid: Cid,
    time_ms: u64,
    root: FileRef,
    ops: usize,
    commit: Option<Arc<WriterCommit>>,
}

/// What catching up did.
#[derive(Default)]
struct CaughtUp {
    /// A commit is misdated, or brings a control operation older than data
    /// already applied, or the state is damaged: rebuild from the chains.
    rebuild: bool,
    /// Some writer's new commits wait for a missing one.
    held_back: bool,
    /// The state is damaged (an entry won't decode): repair, not only
    /// rebuild (`rebuild` is set too).
    damaged: bool,
    /// An own write's merge needed a rebuild and left it to the next full
    /// merge (see [`catch_up`]).
    deferred: bool,
    /// Records a commit applied here set as the library's deletion word.
    deleted_words: Vec<RecordId>,
}

/// Applies the commits after each writer's applied point, in batches
/// (ADR-0042 §3): each batch one transaction that writes the records' state,
/// their view and the change log. Only a batch's commits are in memory.
/// Misdated commits and late control operations ask for a rebuild, as
/// before: nothing of these commits is applied then. `turn` is the
/// library's merging turn: it is let go before each batch to anyone
/// waiting (an own write waits one batch, not the whole catch-up).
/// `own_only`: this node's own new commits alone, one batch at most (an
/// own write); the rest is left for the next merge. The control operations
/// of every writer's new commits are added all the same, so the own data
/// applied can't make any of them late. When a rebuild is needed and the
/// write can't depend on it, it's left to the next full merge (`deferred`).
fn catch_up(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, own_only: bool) -> Result<CaughtUp, String> {
    let (addr, own, heads) = chain_heads(d, ns)?;
    let (applied, scanned, control) = {
        let e = arc.lock().unwrap();
        (e.applied.clone(), e.scanned.clone(), e.control.clone().expect("loaded"))
    };
    let accepted = arc.lock().unwrap().accepted.clone();
    let now = now_ms();
    let mut out = CaughtUp::default();
    let mut pending: Vec<Pending> = Vec::new();
    let mut new_control: Vec<(vork_core::ops::Stamp, Op)> = Vec::new();
    let mut scan_to = Vec::new();
    let mut named = Vec::new();
    let mut misdated = std::collections::HashSet::new();
    let mut held = 0;
    for (w, last) in heads {
        // Another writer's commits, for an own write: only their control,
        // read past what any merge's walk read before. The one exception to
        // an own write waiting for one batch (ADR-0042 §14): a write before
        // any merge has walked what a sync fetched (or the first after a
        // restart) reads each new commit once, in its turn (see
        // `control_scan_waits`); later writes read only what came since.
        let control_only = own_only && w != own;
        let (mut done, _, at) = applied.get(&w).copied().unwrap_or((0, 0, Cid::of(b"")));
        let last_time = applied.get(&w).map_or(0, |a| last_time(a, accepted.get(&w)));
        let mut stop = applied.contains_key(&w).then_some(at);
        if control_only && let Some((seq, cid)) = scanned.get(&w).filter(|(seq, _)| *seq > done) {
            (done, stop) = (*seq, Some(*cid));
        }
        if control_only && last.is_some_and(|(c, _)| Some(c) == stop) {
            continue;
        }
        let mut walked: Vec<Pending> = Vec::new();
        let mut control_here = Vec::new();
        let complete = walk_back(d, &addr, last, stop, |c, cid, file| {
            if c.seq <= done {
                return;
            }
            for (i, op) in file.ops.iter().enumerate() {
                if ops::is_control(op) {
                    control_here.push(((c.time_ms, w, c.seq, i as u32), op.clone()));
                }
                if let Op::Checkpoint(f) = op {
                    named.push((w, c.seq, *f));
                }
            }
            let n = file.ops.len();
            let keep = !control_only && (n == 0 || held + n <= BATCH_OPS);
            if keep {
                held += n;
            }
            let commit = keep.then(|| Arc::new(WriterCommit { seq: c.seq, time_ms: c.time_ms, ops: file.ops }));
            walked.push(Pending { writer: w, seq: c.seq, cid, time_ms: c.time_ms, root: c.root, ops: n, commit });
        });
        {
            let mut e = arc.lock().unwrap();
            if complete {
                e.gaps.remove(&w);
            } else {
                e.gaps.insert(w);
            }
        }
        walked.reverse();
        // Commits after a missing one wait for it: applying them would move
        // this writer's mark past it, and it would never apply.
        if walked.first().is_some_and(|p| p.seq != done + 1) {
            out.held_back = true;
            continue;
        }
        if walked.iter().any(|p| p.time_ms < last_time || p.time_ms > now + MAX_CLOCK_AHEAD_MS) {
            out.rebuild = true;
            misdated.insert(w);
        }
        new_control.extend(control_here);
        // Read to here, its control added below: an own write that comes
        // after (one waiting between this catch-up's batches, too) starts
        // its control scan here.
        if w != own
            && let Some(p) = walked.last()
        {
            scan_to.push((w, p.seq, p.cid));
        }
        if !control_only {
            pending.extend(walked);
        }
    }
    if let Some(n) = arc.lock().unwrap().named.as_mut() {
        // (Not twice: commits held back, or left for a rebuild, are walked
        // again on the next merge.)
        for x in named {
            if !n.contains(&x) {
                n.push(x);
            }
        }
    }
    if out.rebuild && !own_only {
        return Ok(out);
    }
    // Control first, for all of them, as before: then batches can't meet a
    // control operation newer than their data. Control operations of
    // commits not yet applied (their operations file missing here, a batch
    // stopped early, a crash between batches) are in the stored control
    // already, from the batch that stored it, until those commits apply:
    // they're skipped here, not added twice.
    new_control.retain(|(s, _)| control.control().binary_search_by(|(x, _)| x.cmp(s)).is_err());
    new_control.sort_by_key(|(s, _)| *s);
    let late: std::collections::HashSet<[u8; 32]> =
        new_control.iter().filter(|(s, _)| control.high().is_some_and(|h| h > *s)).map(|(s, _)| s.1).collect();
    if !late.is_empty() {
        out.rebuild = true;
        if !own_only {
            return Ok(out);
        }
    }
    if out.rebuild {
        // An own write (ADR-0042 §14): a rebuild would be done in its turn.
        // It's left to the next full merge (a sync's or a reader's) when the
        // write can't depend on it: its own commits are dated right, and
        // what was fetched neither revokes this node nor rekeys the
        // library, and still lets it write. The misdated commits' and late
        // control operations' writers are left out of the control taken in
        // now; the rebuild takes everything in.
        let left_out: std::collections::HashSet<[u8; 32]> = misdated.union(&late).copied().collect();
        let taken: Vec<_> = new_control.iter().filter(|(s, _)| !left_out.contains(&s.1)).cloned().collect();
        let writes = |c: &Control| c.merged_meta().writers.get(&own).is_some_and(|r| r.contains(&Right::Write));
        let all = Control::new(control.creator(), control.control().iter().cloned().chain(new_control.iter().cloned()).collect(), None);
        let held = Control::new(control.creator(), control.control().iter().cloned().chain(taken.iter().cloned()).collect(), control.high());
        let may_wait = !misdated.contains(&own)
            && !new_control.iter().any(|(_, op)| matches!(op, Op::Revoke(w) if *w == own) || matches!(op, Op::Rekey(..)))
            && writes(&all)
            && writes(&held);
        if !may_wait {
            return Ok(out);
        }
        out.rebuild = false;
        out.deferred = true;
        new_control = taken;
        scan_to.retain(|(w, _, _)| !left_out.contains(w));
    }
    {
        // In the cache before the first batch (and with no batch at all):
        // a caller that takes the turn between batches, or an own write
        // checking its rights, merges with it.
        let mut e = arc.lock().unwrap();
        if !new_control.is_empty() {
            let mut control = control;
            for (s, op) in new_control {
                control.add(s, op);
            }
            e.control = Some(control);
        }
        for (w, seq, cid) in scan_to {
            e.scanned.insert(w, (seq, cid));
        }
    }
    if pending.is_empty() {
        return Ok(out);
    }
    let total = pending.len() as u64;
    let mut done = 0;
    let read = |p: &Pending| match local_ops(d, &p.root) {
        Some(ops) => Some(Arc::new(WriterCommit { seq: p.seq, time_ms: p.time_ms, ops: ops.ops })),
        None => None,
    };
    let on_batch = |commits: &[([u8; 32], Arc<WriterCommit>, Cid)], changed: Option<u64>| {
        if let Some(count) = changed {
            ns_changed_records(d, ns, count);
        }
        done += commits.len() as u64;
        if total > BATCH_COMMITS as u64 {
            progress(d, ns, "Merging its changes", done, Some(total));
        }
    };
    let limit = own_only.then_some(1);
    apply_pending(&d.store, ns, &addr.writer, turn, arc, pending, limit, read, on_batch, &mut out)?;
    if total > BATCH_COMMITS as u64 {
        d.ns_progress.lock().unwrap().remove(ns);
    }
    Ok(out)
}

/// Applies `pending` (in each writer's order) through the store's merge
/// engine, a batch at a time (at most `limit` batches), and keeps `arc`'s
/// control and applied points in step. Before each batch the turn goes to
/// anyone waiting for it (one waiting through the walk before the first
/// batch, too); what
/// they applied meanwhile is read back from `arc` before the next batch:
/// commits applied already are dropped, and a writer whose next commit no
/// longer follows its applied point (a rebuild or reset in between) waits
/// for the next merge. `read` brings back operations not kept in memory;
/// `on_batch` hears of each batch applied, with the change count when
/// records changed.
#[allow(clippy::too_many_arguments)]
fn apply_pending(
    store: &SlabStore,
    ns: &str,
    creator: &[u8; 32],
    turn: &mut startup::Turn<'_>,
    arc: &Mutex<NsCache>,
    mut pending: Vec<Pending>,
    limit: Option<usize>,
    read: impl Fn(&Pending) -> Option<Arc<WriterCommit>>,
    mut on_batch: impl FnMut(&[([u8; 32], Arc<WriterCommit>, Cid)], Option<u64>),
    out: &mut CaughtUp,
) -> Result<(), String> {
    let mut applied_batches = 0;
    while !pending.is_empty() && limit.is_none_or(|l| applied_batches < l) {
        between_batches(turn)?;
        let mut control = {
            let e = arc.lock().unwrap();
            let Some(control) = e.control.clone() else { return Ok(()) };
            let mut next: HashMap<[u8; 32], u64> = HashMap::new();
            pending.retain(|p| {
                let at = e.applied.get(&p.writer).map_or(0, |a| a.0);
                if p.seq <= at {
                    return false;
                }
                let want = next.entry(p.writer).or_insert(at + 1);
                if p.seq != *want {
                    out.held_back = true;
                    return false;
                }
                *want += 1;
                true
            });
            control
        };
        let Some(range) = batches(pending.iter().map(|p| p.ops)).into_iter().next() else { break };
        let mut batch = Vec::with_capacity(range.len());
        let mut missing = None;
        for p in &mut pending[range] {
            let Some(commit) = p.commit.take().or_else(|| read(p)) else {
                // Gone since the walk (evicted): wait for it, as for a gap.
                missing = Some((p.writer, p.seq));
                break;
            };
            batch.push((p.writer, commit, p.cid));
        }
        if let Some((w, from)) = missing {
            arc.lock().unwrap().gaps.insert(w);
            out.held_back = true;
            // (All after the batch: it stays the head of `pending`.)
            pending.retain(|p| p.writer != w || p.seq < from);
        }
        if batch.is_empty() {
            continue;
        }
        applied_batches += 1;
        let (changed, count, n) = match store.apply_batch(ns, creator, &mut control, &batch) {
            Ok(vork_store::BatchOutcome::Applied { changed, count, applied }) => (changed, count, applied),
            Ok(vork_store::BatchOutcome::NeedsRebuild) => {
                out.rebuild = true;
                return Ok(());
            }
            Ok(vork_store::BatchOutcome::Damaged { id }) => {
                println!("{ns}: damaged state at {}, rebuilding", hex(&id));
                (out.rebuild, out.damaged) = (true, true);
                return Ok(());
            }
            Err(e) => match damaged(&e) {
                Some(id) => {
                    println!("{ns}: damaged state at {}, rebuilding", hex(&id));
                    (out.rebuild, out.damaged) = (true, true);
                    return Ok(());
                }
                None => return Err(e.to_string()),
            },
        };
        let applied = &batch[..n];
        {
            let mut e = arc.lock().unwrap();
            e.control = Some(control);
            for (w, c, cid) in applied {
                e.applied.insert(*w, (c.seq, c.time_ms, *cid));
                for op in &c.ops {
                    if let Op::Set(id, k, Value::Str(v)) = op
                        && k == "type"
                        && v == LIBRARY_DELETED
                    {
                        out.deleted_words.push(*id);
                    }
                }
            }
            e.since_checkpoint += n;
            e.ops_since_checkpoint += applied.iter().map(|(_, c, _)| c.ops.len()).sum::<usize>();
        }
        // The rest of a batch stopped early goes round again, its
        // operations kept (the batch is the head of `pending`).
        for (p, (_, c, _)) in pending.iter_mut().zip(&batch).skip(n) {
            p.commit = Some(c.clone());
        }
        on_batch(applied, (changed > 0).then_some(count));
    }
    Ok(())
}

/// Whether one of records `ids` is library `ns`'s deletion word: its `type`
/// is `vork.deleted`, set by a writer holding `grant` at the time, and the
/// record is there (ADR-0034). Read from the merge state.
fn library_deleted_word(d: &Daemon, ns: &str, ids: &[RecordId]) -> Result<bool, String> {
    if ids.is_empty() {
        return Ok(false);
    }
    let control = match ns_entry_get(d, ns).and_then(|e| e.lock().unwrap().control.clone()) {
        Some(c) => c,
        None => {
            let addr = current_addr(d, ns)?;
            let Some(meta) = d.store.merge_meta(ns).map_err(|e| e.to_string())? else { return Ok(false) };
            Control::decode(&addr.writer, &meta.control).map_err(|e| format!("{ns}: its merge meta: {e}"))?
        }
    };
    for id in ids {
        let Some(r) = d.store.state_record(ns, id).map_err(|e| e.to_string())? else { continue };
        let says = matches!(r.fields.get("type"), Some((s, Some(Value::Str(t)))) if t == LIBRARY_DELETED && control.has_grant(&s.1, s));
        if says && r.visible(*id).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The records of `ns`'s view whose `type` is the deletion word's.
fn deletion_records(d: &Daemon, ns: &str) -> Result<Vec<RecordId>, String> {
    let term = vork_store::Term::Eq("type".into(), Value::Str(LIBRARY_DELETED.into()));
    Ok(d.store.query(ns, std::slice::from_ref(&term)).map_err(|e| e.to_string())?.into_iter().map(|r| r.id).collect())
}

/// Whether a catch-up applied every commit held: nothing asks for a
/// rebuild, none is held back, nothing left for later.
fn clean(up: &CaughtUp) -> bool {
    !up.rebuild && !up.damaged && !up.held_back && !up.deferred
}

/// Drops from a lazily held library's view the records within `spans`
/// (held leaves) that have no state, when its last catch-up was clean and
/// it waits for nothing; else keeps the spans for the next clean one
/// (ADR-0042 §12, §13).
fn drop_held_spans(d: &Daemon, ns: &str, arc: &Mutex<NsCache>, turn: &mut startup::Turn<'_>, spans: Vec<(RecordId, RecordId)>) -> Result<(), String> {
    let ready = {
        let e = arc.lock().unwrap();
        e.caught_up && !e.awaiting_checkpoint && !e.rebuild_due && e.asked.is_none() && e.gaps.is_empty()
    } && !d.store.merge_meta(ns).map_err(|e| e.to_string())?.is_some_and(|m| m.needs_history);
    if !ready {
        arc.lock().unwrap().stale_spans.extend(spans);
        return Ok(());
    }
    let mut spans = spans;
    spans.extend(std::mem::take(&mut arc.lock().unwrap().stale_spans));
    for part in spans.chunks(JOIN_BATCH) {
        between_batches(turn)?;
        let count = d.store.drop_view_without_state(ns, part).map_err(|e| e.to_string())?;
        ns_changed_records(d, ns, count);
    }
    Ok(())
}

/// Brings `ns`'s view in line with a state swapped in, in bounded steps,
/// showing progress as `step`.
fn reconcile(d: &Daemon, ns: &str, step: &str, turn: &mut startup::Turn<'_>) -> Result<(), String> {
    let mut steps = 0u64;
    loop {
        // An own write goes first between steps (ADR-0042 §14).
        between_batches(turn)?;
        let n = d.store.reconcile_view(ns, BATCH_COMMITS).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        steps += n as u64;
        progress(d, ns, step, steps, None);
    }
    if steps > 0 {
        d.ns_progress.lock().unwrap().remove(ns);
        ns_changed_records(d, ns, d.store.change_count(ns).map_err(|e| e.to_string())?);
    }
    Ok(())
}

/// Library `ns`'s state on disk as a checkpoint (ADR-0042 §6): its
/// entries (pruned already, as the frontier lets) streamed in id order into
/// the Prolly tree under the state secret, never all in memory; `control`
/// is the library's control part, `frontier` each writer's applied point.
/// The outer error is the state's (an entry that won't decode: repair), the
/// inner one the tree's.
fn checkpoint_from_state(d: &Daemon, ns: &str, control: &Control, frontier: Vec<Frontier>) -> Result<Result<Checkpoint, String>, vork_store::StoreError> {
    let addr = match current_addr(d, ns) {
        Ok(a) => a,
        Err(e) => return Ok(Err(e)),
    };
    let secret = state_secret(&addr.read_key);
    let mut pinned = vork_store::TrackedPinned::new(&d.store);
    // (If the tree or, later, its file fails, the tree nodes written stay
    // pinned until the next checkpoint's release; they may be shared with
    // the current checkpoint's tree, so they aren't released blindly here.)
    let made = d.store.stream_state(ns, |entries| Checkpoint::save_streamed(&mut pinned, &secret, control, frontier, entries).map_err(|e| e.to_string()))?;
    Ok(made.and_then(|cp| pinned.flush().map(|_| cp).map_err(|e| e.to_string())))
}

/// Stores checkpoint `cp` (its tree in the store already) as the library's
/// (ADR-0018): the checkpoint file, served with its tree. The previous
/// checkpoint's chunks that the new one doesn't share become evictable.
fn store_checkpoint(d: &Daemon, ns: &str, cp: &Checkpoint) -> Result<FileRef, String> {
    let addr = current_addr(d, ns)?;
    let secret = state_secret(&addr.read_key);
    let mut pinned = vork_store::TrackedPinned::new(&d.store);
    let (file, blobs) = manifest::write_tracked(&mut pinned, &secret, &cp.encode(), manifest::WriteOpts::default())
        .map_err(|e| e.to_string())?;
    pinned.flush().map_err(|e| e.to_string())?; // the tree's nodes are read back just below
    let new_nodes = match &cp.state {
        Some(root) => prolly::nodes(&*d.store, root).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let mut tokens: Vec<_> = blobs.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))).collect();
    tokens.extend(new_nodes.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))));
    d.store.register_serving(&tokens).map_err(|e| e.to_string())?;
    if let Some(old) = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?
        && old.root != file.root
    {
        let keep: std::collections::HashSet<Cid> = tokens.iter().map(|(c, _)| *c).collect();
        let mut gone: Vec<Cid> = file_chunks(&d.store, &old).unwrap_or_default().into_iter().map(|(c, _)| c).collect();
        if let Some(old_root) = manifest::read_all(&*d.store, &old).ok().and_then(|b| Checkpoint::decode(&b).ok()).and_then(|c| c.state) {
            gone.extend(prolly::nodes(&*d.store, &old_root).unwrap_or_default().into_iter().map(|(c, _)| c));
        }
        gone.retain(|c| !keep.contains(c));
        if d.store.ns_checkpoint_published(ns).map_err(|e| e.to_string())? != Some(old.root) {
            d.store.release_chunks(&gone).map_err(|e| e.to_string())?;
        }
    }
    d.store.set_ns_checkpoint(ns, &file).map_err(|e| e.to_string())?;
    Ok(file)
}

/// Merges every writer chain held here into the library's state on disk
/// (ADR-0042): the commits after each writer's applied point apply in
/// batches, each writing the records' state and view in one transaction.
/// The result's `records` is empty: the records are in the store's view
/// (`d.store.records(ns)`).
fn materialize(d: &Daemon, ns: &str) -> Result<vork_core::ops::Merged, String> {
    merge(d, ns, false)
}

/// [`materialize`], or with `own_only` this node's own new commits alone
/// (one batch at most; every writer's control operations still) and no
/// checkpoint: an own write waits for a batch of its own, not for what a
/// sync fetched (ADR-0042 §14).
fn merge(d: &Daemon, ns: &str, own_only: bool) -> Result<vork_core::ops::Merged, String> {
    let _marker = busy("library merge");
    let mut turn = d.merging.enter(ns);
    let arc = ns_entry(d, ns);
    if arc.lock().unwrap().control.is_none() {
        load_merge(d, ns, &arc, &mut turn)?;
    }
    let needs_history = |d: &Daemon| -> Result<bool, String> { Ok(d.store.merge_meta(ns).map_err(|e| e.to_string())?.is_some_and(|m| m.needs_history)) };
    let mut held_back = false;
    let mut words = Vec::new();
    // As it was, until sync brings the history, or (held lazily) a newer
    // checkpoint comes (ADR-0042 §12).
    // An own write still goes in (`catch_up` leaves what needs a rebuild).
    let awaiting = !own_only && arc.lock().unwrap().awaiting_checkpoint;
    if !own_only && (awaiting || needs_history(d)?) {
        arc.lock().unwrap().caught_up = false;
    }
    if !needs_history(d)? && !awaiting {
        // A rebuild an own write left for now (see `catch_up`): first, as
        // it takes in every commit.
        let due = !own_only && {
            let mut e = arc.lock().unwrap();
            // (Asked for again if this one is deferred too.)
            std::mem::take(&mut e.rebuild_due) | e.asked.take().is_some()
        };
        if due {
            rebuild_in(d, ns, &arc, &mut turn, false)?;
        }
        let up = catch_up(d, ns, &arc, &mut turn, own_only)?;
        if !own_only {
            arc.lock().unwrap().caught_up = clean(&up);
        }
        held_back = up.held_back;
        words = up.deleted_words;
        let rebuilt = if up.damaged {
            Some(repair_in(d, ns, &arc, &mut turn)?)
        } else if up.rebuild {
            Some(rebuild_in(d, ns, &arc, &mut turn, false)?)
        } else {
            None
        };
        if own_only && rebuilt == Some(Rebuilt::Deferred) {
            // An own write that can't leave the rebuild for later (a revoke
            // of this node, a rekey, its own misdated commit; ADR-0042 §14)
            // came in while a rebuild let the turn go: it lets the turn back
            // and waits outside it (the rebuild then doesn't let it in
            // again) until that rebuild is done, then merges again, before
            // publishing anything.
            drop(turn);
            while arc.lock().unwrap().building.is_some() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            return merge(d, ns, own_only);
        }
        if up.deferred {
            arc.lock().unwrap().rebuild_due = true;
        }
    }
    // Not an own write's to do: it would wait for the whole view (a
    // rebuild that let it in reconciles after it).
    let swapped = !own_only && std::mem::take(&mut arc.lock().unwrap().reconcile);
    if swapped {
        reconcile(d, ns, "Bringing its records in line", &mut turn)?;
    }
    // Held leaves' spans left for a clean catch-up (ADR-0042 §13).
    if !own_only && !arc.lock().unwrap().stale_spans.is_empty() {
        drop_held_spans(d, ns, &arc, &mut turn, Vec::new())?;
    }
    // A granter's word that the library is deleted (ADR-0034): in the
    // records just written, or any record after a new state.
    let words = if swapped { deletion_records(d, ns)? } else { words };
    let deleted = library_deleted_word(d, ns, &words)?;
    // Marked deleted here, and the word is gone (a granter removed it): the
    // deletion is called off, on every member alike.
    let undeleted = !deleted && d.deleted.lock().unwrap().contains_key(ns) && !library_deleted_word(d, ns, &deletion_records(d, ns)?)?;
    if deleted {
        library_deleted(d, ns);
    }
    if undeleted {
        library_undeleted(d, ns);
    }
    // A checkpoint, when due.
    let lazy = d.store.ns_lazy(ns).map_err(|e| e.to_string())?;
    let has_checkpoint = d.store.ns_checkpoint(ns).map_err(|e| e.to_string())?.is_some();
    // A lazily held library checkpoints only while it has none: then its
    // state was built from every commit, so it's whole (else it moves to
    // a grant holder's, `advance_lazy`). Without one, every commit since
    // it joined was replayed on each start.
    // (Its first one at once: a few commits can be many operations.)
    // Not while a first sync still looks for a grant holder's checkpoint:
    // one made from the join's own commit ended that search, and the
    // creator's whole chain was then walked a commit at a time (music,
    // 18,747 versions, on a tablet: hours at 0 records, 2026-11-28).
    let seeking = d.ns_seeking.lock().unwrap().contains(ns);
    // Being made whole, its whole state not swapped in yet: its state is
    // still a lazily held library's, partial (review C1).
    let becoming_whole = d.store.ns_becoming_whole(ns).map_err(|e| e.to_string())?;
    // A checkpoint takes a while on a big library: an own write waiting
    // goes first (ADR-0042 §14), as between batches; what it applied is in
    // the frontier read below.
    turn.yield_to_waiters();
    let checkpoint = {
        let mut e = arc.lock().unwrap();
        let usable_checkpoint = has_checkpoint && !e.checkpoint_unusable;
        let lazy_first = lazy && startup::lazy_checkpoints(usable_checkpoint, e.from_start, e.since_checkpoint, seeking);
        let due = e.since_checkpoint >= CHECKPOINT_EVERY || e.ops_since_checkpoint >= CHECKPOINT_OPS;
        if !own_only && !e.rebuild_due && e.asked.is_none() && (due || lazy_first) && !held_back && e.gaps.is_empty() && (!lazy || lazy_first) && !becoming_whole && !needs_history(d)? {
            e.since_checkpoint = 0;
            e.ops_since_checkpoint = 0;
            let frontier: Vec<Frontier> =
                e.applied.iter().map(|(w, (seq, time_ms, commit))| Frontier { writer: *w, seq: *seq, time_ms: *time_ms, commit: *commit }).collect();
            // Pruning bounds each writer's next operation by its last
            // accepted commit's time (`last_time`), not by a misdated
            // frontier commit's (ADR-0018 addendum 2026-12-15), as
            // `Checkpoint::check` does from the chains. A writer with no
            // accepted commit has 0 there: no operation of its precedes it,
            // so that prunes as leaving it out does.
            let reach: Vec<([u8; 32], u64, u64)> = e.applied.iter().map(|(w, a)| (*w, a.0, last_time(a, e.accepted.get(w)))).collect();
            Some((frontier, reach))
        } else {
            None
        }
    };
    if let Some((frontier, reach)) = checkpoint {
        // The same tombstones the checkpoint leaves out go from the state too.
        let control = arc.lock().unwrap().control.clone().expect("loaded");
        let made = d.store.prune_state(ns, &reach).and_then(|gone| {
            if gone > 0 {
                println!("library {ns}: pruned {gone} tombstone(s)");
            }
            checkpoint_from_state(d, ns, &control, frontier)
        });
        match made {
            Ok(cp) => match cp.and_then(|cp| store_checkpoint(d, ns, &cp)) {
                Ok(file) => {
                    println!("library {ns}: checkpoint {file}");
                    arc.lock().unwrap().checkpoint_unusable = false;
                }
                Err(e) => println!("library {ns}: checkpoint failed: {e}"),
            },
            Err(e) => match damaged(&e) {
                Some(id) => {
                    // Repaired (it reconciles the view as it swaps), and
                    // checkpointed on a later merge.
                    println!("{ns}: damaged state at {}, rebuilding", hex(&id));
                    repair_in(d, ns, &arc, &mut turn)?;
                }
                None => println!("library {ns}: checkpoint failed: {e}"),
            },
        }
    }
    let mut merged = arc.lock().unwrap().control.as_ref().expect("loaded").merged_meta();
    merged.ignored_ops += d.store.merge_meta(ns).map_err(|e| e.to_string())?.map_or(0, |m| m.ignored_data as usize);
    // Rotated read keys wrapped to this node: take them, newest last.
    if let Some(identity) = d.store.ns_identity(ns).map_err(|e| e.to_string())? {
        let me: [u8; 32] = keywrap::public(&identity)[32..].try_into().unwrap();
        let known = d.store.ns_keys(ns).map_err(|e| e.to_string())?;
        for ev in &merged.rekeys {
            let Some((_, wrapped)) = ev.entries.iter().find(|(w, _)| *w == me) else { continue };
            let Some(key) = keywrap::unwrap(&identity, wrapped).and_then(|k| <[u8; 32]>::try_from(k).ok()) else { continue };
            if !known.contains(&key) {
                println!("library {ns}: new read key, epoch {}, from {}…", ev.epoch, &hex(&ev.by)[..12]);
            }
            use_key(d, ns, &key)?;
        }
    }
    Ok(merged)
}

/// The library as of each of this node's versions, oldest first: `visit`
/// sees (version, time, state). A version includes every writer's
/// operations up to its time. One replay for the whole history: rebuilding
/// each version from scratch made `rec history` quadratic in time and memory
/// (found by the overnight soak test: 184 MB after 400 versions).
fn versions(d: &Daemon, ns: &str, visit: impl FnMut(u64, u64, &State)) -> Result<(), String> {
    if ns.starts_with("ch-") || d.store.ns_info(ns).map_err(|e| e.to_string())?.is_none() {
        return Err(format!("{ns} has no version history here"));
    }
    let (addr, own, chains) = chains(d, ns, true)?;
    let plain: std::collections::BTreeMap<[u8; 32], Vec<WriterCommit>> =
        chains.into_iter().map(|(w, c)| (w, c.into_iter().map(|(_, _, wc)| Arc::unwrap_or_clone(wc)).collect())).collect();
    vork_core::ops::versions(&addr.writer, &plain, &own, now_ms(), visit);
    Ok(())
}

fn to_value(v: &AttrValue) -> Result<Value, String> {
    Ok(match v {
        AttrValue::Null => Value::Null,
        AttrValue::Bool(b) => Value::Bool(*b),
        AttrValue::Int(i) => Value::Int(*i),
        AttrValue::Float(f) if f.is_nan() => return Err("NaN has no canonical form".into()),
        AttrValue::Float(f) => Value::Float(*f),
        AttrValue::Str(s) => Value::Str(s.clone()),
        AttrValue::Bytes(b) => Value::Bytes(b.clone()),
        AttrValue::List(items) => Value::List(items.iter().map(to_value).collect::<Result<_, _>>()?),
    })
}

fn from_value(v: &Value) -> AttrValue {
    match v {
        Value::Null => AttrValue::Null,
        Value::Bool(b) => AttrValue::Bool(*b),
        Value::Int(i) => AttrValue::Int(*i),
        Value::Float(f) => AttrValue::Float(*f),
        Value::Str(s) => AttrValue::Str(s.clone()),
        Value::Bytes(b) => AttrValue::Bytes(b.clone()),
        Value::List(items) => AttrValue::List(items.iter().map(from_value).collect()),
    }
}

fn view(r: &Record) -> RecordView {
    RecordView {
        id: hex(&r.id),
        attrs: r.attrs.iter().map(|(k, v)| (k.clone(), from_value(v))).collect(),
        blocks: r.blocks.iter().map(|b| b.to_string()).collect(),
    }
}

fn parse_record_id(s: &str) -> Result<RecordId, String> {
    let s = s.trim();
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| s.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
        .collect();
    bytes.and_then(|b| b.try_into().ok()).ok_or_else(|| format!("bad record id {s}"))
}

/// Ends this node's need for `cap` (ADR-0014): leases run out, own copies of
/// chunks no other needed file uses become evictable.
fn forget(d: &Daemon, cap: &FileRef) -> Result<(), String> {
    forget_all(d, std::slice::from_ref(cap))
}

/// [`forget`] for many files at once: the chunks every other needed file
/// uses are gathered once, not once per file (deleting thousands of records
/// in one transaction was quadratic).
fn forget_all(d: &Daemon, caps: &[FileRef]) -> Result<(), String> {
    if caps.is_empty() {
        return Ok(());
    }
    let going: std::collections::HashSet<Cid> = caps.iter().map(|c| c.root).collect();
    // Chunks other needed files still use stay (versions share most of theirs).
    let mut keep = std::collections::HashSet::new();
    for other in d.store.needed_files().map_err(|e| e.to_string())? {
        if !going.contains(&other.root) {
            keep.extend(file_chunks(&d.store, &other).unwrap_or_default().into_iter().map(|(c, _)| c));
        }
    }
    // One durable commit for the lot, not several per file (leaving a
    // library of 95,000 tiles took about an hour of fsyncs otherwise).
    d.store
        .bulk(|| -> Result<(), String> {
            for cap in caps {
                let all: Vec<Cid> = file_chunks(&d.store, cap).unwrap_or_default().into_iter().map(|(c, _)| c).collect();
                let shared = all.iter().filter(|c| keep.contains(c)).count();
                let mine: Vec<Cid> = all.into_iter().filter(|c| !keep.contains(c)).collect();
                let leases = d.store.forget_file(&cap.root).map_err(|e| e.to_string())?;
                let released = d.store.release_chunks(&mine).map_err(|e| e.to_string())?;
                d.deferred.lock().unwrap().remove(&cap.root);
                if caps.len() == 1 {
                    println!(
                        "forget {}: {leases} lease(s) no longer serve it, {released} chunk(s) evictable, {shared} kept (other needed files use them)",
                        cap.root
                    );
                }
            }
            Ok(())
        })
        .map_err(|e| e.to_string())??;
    if caps.len() > 1 {
        println!("forget: {} files no longer needed here", caps.len());
    }
    Ok(())
}

fn channels(d: &Daemon) -> Result<Response, String> {
    let own = d
        .store
        .own_channels()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|c| ChannelInfo {
            address: ChannelKey::from_secrets(c.signing_seed, c.read_key).addr().to_string(),
            name: c.name,
            seq: c.seq,
        })
        .collect();
    let follows = d
        .store
        .follows()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|f| FollowInfo {
            address: f.addr.to_string(),
            seq: f.seq,
            complete: f.current.is_some_and(|c| version_files(&d.store, &c).iter().all(|x| complete(&d.store, x))),
            namespace: f.current.and_then(|c| read_snapshot(&d.store, &c)).map(|_| channel_ns(&f.addr)),
            current: f.current.map(|c| c.to_string()),
        })
        .collect();
    Ok(Response::Channels { own, follows })
}

/// Completely local and no longer sought.
fn complete(store: &SlabStore, f: &FileRef) -> bool {
    !store.is_wanted(&f.root).unwrap_or(true) && local_status(store, f).complete()
}

/// Keeps followed channels at their latest version (ADR-0015): asks the hints
/// for the head, accepts only a valid head with a higher sequence number
/// (rollback protection), fetches its commit and seeks the new tree. Once a new
/// version is complete, the one it replaced is forgotten. Woken by new follows,
/// else every 30 s.
async fn follower(d: Arc<Daemon>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            _ = d.follow_wake.notified() => {}
            _ = tick.tick() => {}
        }
        for f in d.store.follows().unwrap_or_default() {
            if let Err(e) = follow_pass(&d, f).await {
                eprintln!("follow: {e}");
            }
        }
    }
}

async fn follow_pass(d: &Daemon, mut f: vork_store::Follow) -> Result<(), String> {
    let ns = hex(&f.addr.ns_id());
    // A followed index channel (a search capability): fetch its index tree.
    if let Some(cur) = f.current
        && complete(&d.store, &cur)
        && let Err(e) = fetch_index(d, &f).await
    {
        eprintln!("follow {ns}: {e}");
    }
    // A snapshot version is rebuilt into a local library (queryable), and
    // its records' content blocks are sought too (ADR-0016).
    if let Some(cur) = f.current
        && complete(&d.store, &cur)
        && let Some(snap) = read_snapshot(&d.store, &cur)
    {
        let count = d.store.replace_namespace(&channel_ns(&f.addr), &snap.records).map_err(|e| e.to_string())?;
        ns_changed_records(d, &channel_ns(&f.addr), count);
        for b in snap.records.iter().flat_map(|r| r.blocks.iter()) {
            if !complete(&d.store, b) && !d.store.is_wanted(&b.root).unwrap_or(false) {
                d.store.want_file(b, &f.hints).map_err(|e| e.to_string())?;
                d.wake.notify_one();
            }
        }
    }
    let files = f.current.map(|c| version_files(&d.store, &c)).unwrap_or_default();
    let version_complete = !files.is_empty() && files.iter().all(|x| complete(&d.store, x));
    // A complete version is kept here and served to other followers (who prove
    // its chunks' seeds): following a channel passes it on, like an app mirror.
    if version_complete && d.store.tier(&files[0].root).ok().flatten().is_some_and(|t| t & tier::PINNED == 0) {
        for x in &files {
            let chunks = file_chunks(&d.store, x)?;
            for (cid, _) in &chunks {
                if let Some(t) = d.store.tier(cid).map_err(|e| e.to_string())? {
                    d.store.set_tier(cid, t | tier::PINNED).map_err(|e| e.to_string())?;
                }
            }
            d.store.register_serving(&chunks).map_err(|e| e.to_string())?;
        }
        println!(
            "follow {ns}: version {} complete ({} file(s)), kept and served to other followers",
            f.seq,
            files.len()
        );
    }
    // The new version is complete: what only the one it replaced had is no longer needed here.
    if let Some(prev) = f.previous
        && version_complete
    {
        let keep: std::collections::HashSet<Cid> = files.iter().map(|x| x.root).collect();
        let old: Vec<FileRef> = version_files(&d.store, &prev).into_iter().filter(|x| !keep.contains(&x.root)).collect();
        forget_all(d, &old)?;
        f.previous = None;
        d.store.update_follow(&f).map_err(|e| e.to_string())?;
    }
    for hint in f.hints.clone() {
        let link = match d.link_to(&hint).await {
            Ok(l) => l,
            Err(e) => {
                if !e.starts_with(DOWN) {
                    eprintln!("follow {ns}: <{}> unreachable: {e}", hex(&hint));
                }
                continue;
            }
        };
        let raw = match d.ask(link, HEAD_ENDPOINT, f.addr.ns_id().to_vec()).await {
            Ok(r) => r,
            Err(e) => {
                d.drop_link(&hint);
                eprintln!("follow {ns}: <{}>: {e}", hex(&hint));
                continue;
            }
        };
        // No head here: an empty reply (Prns may deliver it as a short placeholder).
        if raw.len() != vork_core::channel::HEAD_LEN {
            continue;
        }
        let head = Head::decode(&raw).map_err(|e| format!("bad head from <{}>: {e}", hex(&hint)))?;
        if head.writer != f.addr.writer || head.seq <= f.seq {
            continue; // another channel, or not newer: never go back
        }
        let seed = head.commit_seed(&f.addr).map_err(|e| e.to_string())?;
        let ct = match d.store.fetch(&head.commit).map_err(|e| e.to_string())? {
            Some(ct) => ct,
            None => {
                let round = seek_round(&d.transport, link, &[(head.commit, seed)], false, Duration::from_secs(60)).await?;
                match round.got.into_iter().next() {
                    Some((_, ct, _)) => ct,
                    None => continue, // this hint has the head but not the commit
                }
            }
        };
        let commit = Commit::decode(&open(&head.commit, &seed, &ct).map_err(|e| e.to_string())?, &f.addr)
            .map_err(|e| e.to_string())?;
        if commit.seq != head.seq || commit.writer != head.writer {
            return Err(format!("head {} points at another commit ({} by another writer?)", head.seq, commit.seq));
        }
        // Keep the commit and pass it on to other followers (they prove its seed).
        d.store.insert(&head.commit, &ct, tier::PINNED).map_err(|e| e.to_string())?;
        d.store.register_serving(&[(head.commit, ChunkToken::for_seed(&seed))]).map_err(|e| e.to_string())?;
        if f.current.map(|c| c.root) != Some(commit.root.root) {
            match f.current {
                // A version that never completed is simply replaced.
                Some(cur) if !complete(&d.store, &cur) => forget(d, &cur)?,
                Some(cur) => f.previous = Some(cur),
                None => {}
            }
            f.current = Some(commit.root);
            d.store.want_file(&commit.root, &f.hints).map_err(|e| e.to_string())?;
            d.wake.notify_one();
        }
        println!("follow {ns}: version {} from <{}>, seeking {}", head.seq, hex(&hint), commit.root.root);
        f.seq = head.seq;
        f.head = raw;
        d.store.update_follow(&f).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Gives memory freed after a large operation (loading or saving a
/// checkpoint) back to the system. glibc's allocator otherwise keeps the
/// peak: a daemon that resumed a 100,000-record library stayed at 457 MiB
/// with 108 MiB of state live.
fn trim_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only returns free memory to the OS.
    unsafe {
        libc::malloc_trim(0);
    }
    // Android's allocator (scudo) keeps freed memory too: a phone that synced
    // a large library stayed at gigabytes it no longer used.
    #[cfg(target_os = "android")]
    {
        unsafe extern "C" {
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        // M_PURGE_ALL (Android 14+) releases more than M_PURGE; older ones
        // refuse it (0) and get M_PURGE.
        const M_PURGE: libc::c_int = -101;
        const M_PURGE_ALL: libc::c_int = -104;
        // SAFETY: both only return free memory to the OS.
        unsafe {
            if mallopt(M_PURGE_ALL, 0) == 0 {
                mallopt(M_PURGE, 0);
            }
        }
    }
}

fn now_s() -> u64 {
    now_ms() / 1000
}

/// Every chunk of a file (manifest nodes, data and padding) with its access
/// token, from the local store: what a lease for the whole file lists.
fn file_chunks(store: &SlabStore, file: &FileRef) -> Result<Vec<(Cid, ChunkToken)>, String> {
    let mut out = manifest_chunks(store, file)?;
    // With it, chunks attached to it (a channel commit with its file).
    out.extend(store.attached(&file.root).unwrap_or_default().iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))));
    // A checkpoint file comes with its state tree (ADR-0018).
    if file.size <= 1 << 20
        && let Some(root) = manifest::read_all(store, file).ok().and_then(|b| Checkpoint::decode(&b).ok()).and_then(|c| c.state)
    {
        let nodes = prolly::nodes(store, &root).map_err(|_| "not all of the checkpoint's state is local".to_string())?;
        out.extend(nodes.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))));
    }
    Ok(out)
}

/// A file's own chunks (manifest nodes, data, padding), without a
/// checkpoint's state tree.
fn manifest_chunks(store: &SlabStore, file: &FileRef) -> Result<Vec<(Cid, ChunkToken)>, String> {
    let mut out = Vec::new();
    let mut level = vec![NodeEntry { cid: file.root, seed: file.seed, span: file.size }];
    while !level.is_empty() {
        let mut next = Vec::new();
        for e in level {
            out.push((e.cid, ChunkToken::for_seed(&e.seed)));
            let ct = store
                .fetch(&e.cid)
                .map_err(|e| e.to_string())?
                .ok_or("not all of the file is local; get it first")?;
            let pt = open(&e.cid, &e.seed, &ct).map_err(|e| e.to_string())?;
            let node = if e.cid == file.root { decode_root(&pt, e.span) } else { decode_node(&pt, e.span) }
                .map_err(|e| e.to_string())?;
            if node.leaf {
                out.extend(node.entries.iter().map(|c| (c.cid, ChunkToken::for_seed(&c.seed))));
            } else {
                next.extend(node.entries);
            }
        }
        level = next;
    }
    Ok(out)
}

// ------------------------------------------------------------------ leases

/// Holder side: pulls missing chunks of accepted leases from their sources,
/// and drops expired leases. Woken by new leases, else every 30 s.
async fn lease_puller(d: Arc<Daemon>, shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            _ = shared.pull_wake.notified() => {}
            _ = tick.tick() => {}
        }
        let t = Instant::now();
        let expired = d.store.expire_leases(now_s());
        took("lease puller: expiring leases", t);
        match expired {
            Ok(n) if n > 0 => println!("leases: {n} expired, their chunks released"),
            Err(e) => eprintln!("leases: {e}"),
            _ => {}
        }
        if let Err(e) = pull_pass(&d).await {
            eprintln!("lease puller: {e}");
        }
    }
}

async fn pull_pass(d: &Daemon) -> Result<(), String> {
    for (held, missing) in d.store.lease_wants(stopping).map_err(|e| e.to_string())? {
        // A point to be cancelled at, lease by lease (as the seeker's).
        tokio::task::yield_now().await;
        if stopping() {
            return Ok(());
        }
        let total = held.lease.entries.len();
        let mut have = total - missing.len();
        for src in &held.sources {
            let link = match d.link_to(src).await {
                Ok(l) => l,
                Err(e) => {
                    if !e.starts_with(DOWN) {
                        eprintln!("lease {}: source <{}> unreachable: {e}", hex(&held.lease.id), hex(src));
                    }
                    continue;
                }
            };
            let round = match pull_round(&d.transport, link, &missing, d.private_requests, Duration::from_secs(60)).await {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("lease {}: <{}>: {e}", hex(&held.lease.id), hex(src));
                    d.drop_link(src);
                    continue;
                }
            };
            for (i, ct) in round.got {
                if d.store.lease_arrived(&missing[i].0, &ct).map_err(|e| e.to_string())? {
                    have += 1;
                }
            }
            if have == total {
                println!("lease {}: holding all {total} chunk(s)", hex(&held.lease.id));
                break;
            }
        }
    }
    Ok(())
}

/// A storage node that missed this many of its announces (at the interval
/// its announces state) gets no new leases: it's likely gone. Its present
/// leases are checked by upkeep as ever, and its next announce brings it back.
const MISSED_ANNOUNCES: u64 = 5;
/// Silent for a day (and ten of its intervals): forgotten until heard again.
const FORGET_SILENT_MS: u64 = 24 * 3_600_000;

/// How often the owner checks each holder still has the data.
const PROOF_INTERVAL: Duration = Duration::from_secs(600);

/// Upkeep rounds at most this often, however often it's woken.
const UPKEEP_MIN_GAP: Duration = Duration::from_secs(20);

/// Owner side: collects receipts, renews leases at half-term, and checks
/// storage proofs. Woken after new leases, else every 30 s.
async fn lease_upkeep(d: Arc<Daemon>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let mut proved: HashMap<PeerId, Instant> = HashMap::new();
    let mut last: Option<Instant> = None;
    let mut placing = Placing::default();
    loop {
        tokio::select! {
            _ = d.upkeep_wake.notified() => {}
            _ = tick.tick() => {}
        }
        // Woken by each file finished (a library fetching many), a round per
        // file would ask every holder again and again: at most one round per
        // UPKEEP_MIN_GAP, the wakes in between taken by the next.
        if let Some(t) = last {
            if let Some(wait) = UPKEEP_MIN_GAP.checked_sub(t.elapsed()) {
                tokio::time::sleep(wait).await;
            }
        }
        last = Some(Instant::now());
        let step = busy("lease upkeep: own leases");
        let t = Instant::now();
        let Ok(heads) = d.store.own_lease_heads() else { continue };
        took(&format!("lease upkeep: reading {} own lease heads", heads.len()), t);
        drop(step);
        let mut by_holder: std::collections::BTreeMap<PeerId, Vec<vork_store::OwnHead>> = Default::default();
        for h in heads {
            by_holder.entry(h.holder).or_default().push(h);
        }
        let now = now_s();
        // One exchange per holder however many leases it keeps (ADR-0014);
        // the leases themselves read only for a holder that needs one.
        for (holder, heads) in by_holder {
            if stopping() {
                break;
            }
            if !upkeep_due(heads.iter().map(|h| (h.expires, h.receipt_until)), proved.get(&holder), now, d.lease_term) {
                continue;
            }
            let _step = busy("lease upkeep: a holder");
            let ids: Vec<LeaseId> = heads.iter().map(|h| h.id).collect();
            let Ok(mut leases) = d.store.own_leases_by_ids(&ids) else { continue };
            match upkeep_holder(&d, &holder, &mut leases, &mut proved).await {
                Ok(Some(ok)) => {
                    let _ = d.store.holder_result(&holder, ok, now_ms());
                }
                Ok(None) => {}
                // Already counted when it went: not a failure per round, but said
                // (a holder that times out every round cost a stamp each time).
                // Said once an hour per holder, not every round.
                Err(e) if e.starts_with(DOWN) => {
                    static SAID: std::sync::Mutex<Option<HashMap<PeerId, Instant>>> = std::sync::Mutex::new(None);
                    let mut said = SAID.lock().unwrap();
                    let said = said.get_or_insert_with(HashMap::new);
                    if said.get(&holder).is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
                        said.insert(holder, Instant::now());
                        println!("upkeep <{}>: {e}", hex(&holder));
                    }
                }
                Err(e) => {
                    eprintln!("upkeep <{}>: {e}", hex(&holder));
                    let _ = d.store.holder_result(&holder, false, now_ms());
                    d.close_lane(&holder, PUSH_LANE);
                    d.drop_link(&holder);
                }
            }
        }
        let _step = busy("lease upkeep: placement");
        if let Err(e) = place_all(&d, &mut placing).await {
            eprintln!("placement: {e}");
        }
    }
}

/// Estimated chance of losing every copy of `file` (ADR-0014): the local copy
/// times each holder's loss estimate from its record. A holder whose receipt
/// ran out counts as lost; one that is only unreachable just gets a worse
/// record (lazy repair: it may come back with the data).
/// Returns (local copy's estimate, holders, product of all).
/// `leases`: the own leases keeping `file`.
fn loss_now(d: &Daemon, file: &FileRef, leases: &[&OwnLease]) -> (f64, Vec<vork_store::HolderView>, f64) {
    let pinned = d.store.tier(&file.root).ok().flatten().is_some_and(|f| f & tier::PINNED != 0);
    let local = if pinned { 0.1 } else { 0.5 };
    let now = now_s();
    let hops: HashMap<PeerId, u8> =
        d.store.storage_nodes().unwrap_or_default().into_iter().map(|n| (n.peer, n.hops)).collect();
    let mut by_holder: std::collections::BTreeMap<PeerId, vork_store::HolderView> = Default::default();
    for o in leases {
        let lapsed = o.receipt_until > 0 && o.receipt_until < now;
        let p = if lapsed || o.proof == ProofState::Failed {
            1.0
        } else {
            d.store.holder_stats(&o.holder).map(|s| s.loss()).unwrap_or(1.0)
        };
        let v = by_holder.entry(o.holder).or_insert(vork_store::HolderView {
            peer: o.holder,
            loss: 0.0,
            hops: hops.get(&o.holder).copied().unwrap_or(0),
            confirmed: true,
        });
        // A holder is as good as its worst lease for this file.
        v.loss = v.loss.max(p);
        v.confirmed &= o.receipt_until >= now && !lapsed;
    }
    let holders: Vec<_> = by_holder.into_values().collect();
    let risk = local * holders.iter().map(|h| h.loss).product::<f64>();
    (local, holders, risk)
}

/// Whether a loss estimate meets the target. A relative tolerance keeps
/// rounding (0.1 × 0.1 × 0.1 = 0.0010000000000000002) from costing an extra copy.
fn met(risk: f64, target: f64) -> bool {
    risk <= target * (1.0 + 1e-9)
}

/// Keeps every needed file at or below the loss target (ADR-0014), in one
/// planned pass: each file picks the holders it lacks from one ranking of
/// candidates, then everything bound for a holder goes out together, packed
/// into mixed leases sorted by CID, so a holder sees neither file boundaries
/// nor chunk order. Data goes by push, so readers' copies (cache, never
/// served) can be placed too, and holders don't learn who sent it.
/// What placement still has to do: the files a plan bound for each holder
/// that its passes haven't leased yet, and when that plan was made.
#[derive(Default)]
struct Placing {
    left: std::collections::BTreeMap<PeerId, Vec<FileRef>>,
    planned: Option<Instant>,
}

/// A plan is carried over between passes at most this long; then every
/// file is reviewed again (lapsed leases, trims, holders that came or went).
const PLAN_KEPT: Duration = Duration::from_secs(600);

async fn place_all(d: &Arc<Daemon>, placing: &mut Placing) -> Result<(), String> {
    let pass = Instant::now();
    // What the last plan left: leased first, without reviewing every file
    // again (minutes with a large library, for each 4 GiB a holder takes).
    if !placing.left.is_empty() && placing.planned.is_some_and(|t| t.elapsed() < PLAN_KEPT) {
        let plan = std::mem::take(&mut placing.left);
        return place_plan(d, plan, placing).await;
    }
    placing.left.clear();
    // Silent for a day: gone (test nodes, replaced identities). Otherwise
    // they pile up as candidates, each costing a 20 s link attempt.
    if let Ok(n) = d.store.forget_silent_storage_nodes(now_ms(), |s| FORGET_SILENT_MS.max(10 * s.announce_s as u64 * 1000))
        && n > 0
    {
        println!("placement: forgot {n} storage node(s) silent for a day");
    }
    let sites = node_sites(d);
    // Every file reviewed off the runtime: with many files it takes minutes
    // of reading the store, and the API and sync would wait meanwhile.
    let needs = {
        let (d, sites) = (d.clone(), sites.clone());
        tokio::task::spawn_blocking(move || needing(&d, &sites)).await.map_err(|e| e.to_string())??
    };
    let mut plan: std::collections::BTreeMap<PeerId, Vec<FileRef>> = Default::default();
    let mut short = 0;
    let ranked = if needs.is_empty() { Vec::new() } else { rank_candidates(d).await? };
    for (file, want, Need { mut risk, holders, own, mut elsewhere }) in needs {
        let mut copies = holders.len() + 1;
        let floor = want.floor(d, own);
        let mut chosen: Vec<PeerId> = Vec::new();
        // First the rule as a whole: the last copy the count asks for goes to
        // another site if none is there yet. If no node at another site can be
        // had now, then the count at least, at this site: three copies in one
        // place beat two; the one elsewhere follows when such a node is heard
        // (and a surplus copy here is trimmed then).
        for pass in 0..2 {
            for (_, n) in &ranked {
                let count_met = copies >= floor && (matches!(want, Copies::Exactly(_)) || met(risk, d.loss_target));
                if (pass == 0 && want.enough(d, risk, copies, own, elsewhere)) || (pass == 1 && count_met) {
                    break;
                }
                if holders.contains(&n.peer) || chosen.contains(&n.peer) {
                    continue;
                }
                let other_site = !same_site(d, &sites, &n.peer);
                if pass == 0 && own && d.site.is_some() && !elsewhere && !other_site && copies + 1 >= floor {
                    continue;
                }
                plan.entry(n.peer).or_default().push(file);
                chosen.push(n.peer);
                risk *= d.store.holder_stats(&n.peer).map(|s| s.loss()).unwrap_or(1.0);
                copies += 1;
                elsewhere |= other_site;
            }
            if copies >= floor || want.enough(d, risk, copies, own, elsewhere) {
                break;
            }
        }
        if !want.enough(d, risk, copies, own, elsewhere) && (copies < floor || (own && d.site.is_some() && !elsewhere)) {
            short += 1;
        }
    }
    if short > 0 {
        let site = if d.site.is_some() { ", or none at another site" } else { "" };
        println!("placement: {short} file(s) below their number of copies{site}: not enough storage nodes reachable now");
    }
    if !plan.is_empty() {
        println!("placement: planned {} file(s) for {} holder(s) in {:.1} s", plan.values().map(Vec::len).sum::<usize>(), plan.len(), pass.elapsed().as_secs_f64());
    }
    placing.planned = Some(Instant::now());
    place_plan(d, plan, placing).await
}

/// Every file that needs more copies, with the copies it wants and why:
/// [`review`] of each needed file, as one pass reads them.
fn needing(d: &Daemon, sites: &HashMap<PeerId, Option<vork_core::announce::SiteTag>>) -> Result<Vec<(FileRef, Copies, Need)>, String> {
    let wanted = copies_wanted(d);
    // Read once: per file, this was every lease for every file (minutes with
    // the map libraries, the runtime starved meanwhile).
    let (all_leases, by_root) = d.store.own_leases_by_root().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for file in d.store.needed_files().map_err(|e| e.to_string())? {
        if stopping() {
            break;
        }
        let want = wanted.get(&file.root).map_or(Copies::Default, |&n| Copies::Exactly(n));
        let leases: Vec<&OwnLease> = by_root.get(&file.root).map_or(Vec::new(), |l| l.iter().map(|&i| &all_leases[i]).collect());
        let Some(need) = review(d, &file, want, sites, &leases)? else { continue };
        // Not all here (a storage-less node's file, only cached and evicted):
        // nothing to place from; its holders keep it meanwhile.
        if file_chunks(&d.store, &file).is_err() {
            continue;
        }
        out.push((file, want, need));
    }
    Ok(out)
}

/// Every holder's part of a plan at once, each over its own link, none
/// waiting for another; what each didn't take this pass is kept for the next.
async fn place_plan(d: &Daemon, plan: std::collections::BTreeMap<PeerId, Vec<FileRef>>, placing: &mut Placing) -> Result<(), String> {
    let jobs = plan.into_iter().map(|(peer, files)| async move { (peer, place_at(d, peer, files).await) });
    let mut failed = None;
    for (peer, r) in futures_util::future::join_all(jobs).await {
        match r {
            Ok(left) if !left.is_empty() => {
                placing.left.insert(peer, left);
            }
            Ok(_) => {}
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    failed.map_or(Ok(()), Err)
}

/// One holder's part of a placement pass, at most: this many chunks (about
/// 4 GiB of 16 KiB chunks), or the room it offers if that's less; the files
/// after them wait for the next pass, 20 s on. Listed whole, a 120 GB import (9 million chunks, their tokens
/// and files, for two holders at once) took 7 GB of memory before the first
/// lease, ran a NAS out of it, and kept upkeep waiting for the day the
/// pushes would take.
const PLACE_PASS_CHUNKS: usize = 256 * lease::MAX_CHUNKS;

/// Leases `files` to `peer` (one holder's part of a placement pass), the
/// first [`PLACE_PASS_CHUNKS`] of their chunks: the files left for the next
/// pass, if the holder took these (none if it didn't: the next plan picks
/// another).
async fn place_at(d: &Daemon, peer: PeerId, mut files: Vec<FileRef>) -> Result<Vec<FileRef>, String> {
    {
        // Union of the files' chunks: shared chunks (versions) are listed once.
        let mut roots: HashMap<Cid, Vec<Cid>> = HashMap::new();
        let mut chunks: Vec<(Cid, ChunkToken)> = Vec::new();
        let mut taken = 0;
        let mut gone = Vec::new();
        // At most what the holder says it has room for: a pass a chunk over
        // its offer (4 GiB offered, 4 GiB and one file asked) is refused and
        // the holder avoided for an hour.
        let room = d.offers.lock().unwrap().get(&peer).map(|r| (*r / vork_store::LEASE_CHUNK_ESTIMATE) as usize);
        let cap = room.map_or(PLACE_PASS_CHUNKS, |r| r.min(PLACE_PASS_CHUNKS));
        for (i, f) in files.iter().enumerate() {
            // Deleted or evicted since the plan was made: nothing to send.
            let Ok(fc) = file_chunks(&d.store, f) else {
                taken += 1;
                gone.push(i);
                continue;
            };
            // A file that would take the pass over: the next pass, unless
            // it's the first (then the offer check below says no).
            if !chunks.is_empty() && chunks.len() + fc.len() > cap {
                break;
            }
            taken += 1;
            for (cid, token) in fc {
                let r = roots.entry(cid).or_default();
                if r.is_empty() {
                    chunks.push((cid, token));
                }
                r.push(f.root);
            }
        }
        let left = files.split_off(taken);
        for i in gone.into_iter().rev() {
            files.remove(i);
        }
        if files.is_empty() {
            return Ok(left);
        }
        let files = &files[..];
        let hops = d.store.storage_nodes().unwrap_or_default().iter().find(|n| n.peer == peer).map_or(0, |n| n.hops);
        // Its announce says it can't take this much: no link, no lease.
        let need = chunks.len() as u64 * vork_store::LEASE_CHUNK_ESTIMATE;
        if let Some(room) = d.offers.lock().unwrap().get(&peer).copied().filter(|room| *room < need) {
            println!("placement: <{}> offers room for about {room} B, {need} B needed: not offering there", hex(&peer));
            d.store.avoid_storage_node(&peer, now_ms() + 3_600_000).map_err(|e| e.to_string())?;
            return Ok(Vec::new());
        }
        match lease_to(d, &peer, &sorted(&chunks), &roots, &[]).await {
            Ok(true) => {
                println!(
                    "placement: {} file(s), {} chunk(s) kept at <{}> ({hops} hop(s)) in mixed lease(s){}",
                    files.len(),
                    chunks.len(),
                    hex(&peer),
                    if left.is_empty() { String::new() } else { format!(", {} left for the next pass", left.len()) }
                );
                return Ok(left);
            }
            Ok(false) => d.store.avoid_storage_node(&peer, now_ms() + 3_600_000).map_err(|e| e.to_string())?,
            Err(e) => {
                if !e.starts_with(DOWN) {
                    eprintln!("placement: <{}>: {e}", hex(&peer));
                }
                d.store.avoid_storage_node(&peer, now_ms() + avoid_after_failure(d, &peer)).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(Vec::new())
}

/// How long placement leaves a node alone after a link or a lease to it
/// failed: ten minutes, but two for a holder with a good record. Paths over
/// several hops of the internet come and go; with only a few real holders,
/// avoiding each for ten minutes after one timeout left placement with none.
fn avoid_after_failure(d: &Daemon, peer: &PeerId) -> u64 {
    match d.store.holder_stats(peer) {
        Ok(s) if s.ok > 0 && s.ok >= s.fail => 120_000,
        _ => 600_000,
    }
}

/// Chunks in CID order: a lease then says nothing about file order or boundaries.
fn sorted(chunks: &[(Cid, ChunkToken)]) -> Vec<(Cid, ChunkToken)> {
    let mut v = chunks.to_vec();
    v.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    v.dedup_by(|a, b| a.0 == b.0);
    v
}

/// Brings one file's holders up to date: forgets holders whose lease ran
/// out, trims a surplus copy. Returns the loss estimate and current holders
/// if the file needs more.
/// The copies each file's libraries ask for (`vork.placement` records),
/// where they ask: the most any of its libraries asks.
fn copies_wanted(d: &Daemon) -> HashMap<Cid, usize> {
    let mut out: HashMap<Cid, usize> = HashMap::new();
    let placement = vork_store::Term::Eq("type".into(), Value::Str(libvork::PLACEMENT_TYPE.into()));
    for ns in d.store.ns_names().unwrap_or_default() {
        // Its placement record found by the index: every record is read only
        // where one asks (a large library's records took a GB on each pass).
        let Ok(asked) = d.store.query(&ns, std::slice::from_ref(&placement)) else { continue };
        if asked.is_empty() {
            continue;
        }
        let Ok(records) = d.store.records(&ns) else { continue };
        let wanted = asked.iter().find_map(|r| {
            (r.attrs.get("type") == Some(&Value::Str(libvork::PLACEMENT_TYPE.into()))).then(|| match r.attrs.get("copies") {
                Some(Value::Int(n)) if *n >= 1 => Some(*n as usize),
                _ => None,
            })?
        });
        let Some(n) = wanted else { continue };
        for b in records.iter().flat_map(|r| r.blocks.iter()) {
            let e = out.entry(b.root).or_insert(n);
            *e = (*e).max(n);
        }
    }
    out
}

/// How many copies a file gets: a library's own number (exactly that), or
/// the node's rule (the loss target, and at least `min_copies`). The floor
/// and the site rule are for the file's own copies (its writer's, or one kept
/// here); a reader's node places copies near itself by the estimate alone,
/// for availability, so a widely read file doesn't gain two copies a reader.
#[derive(Clone, Copy)]
enum Copies {
    Default,
    Exactly(usize),
}

impl Copies {
    fn floor(self, d: &Daemon, own: bool) -> usize {
        match self {
            Copies::Default if own => d.min_copies,
            Copies::Default => 1,
            Copies::Exactly(n) => n,
        }
    }

    /// Whether `copies` copies (this node's own included) with loss estimate
    /// `risk` will do; `elsewhere`: one of them is at another site.
    fn enough(self, d: &Daemon, risk: f64, copies: usize, own: bool, elsewhere: bool) -> bool {
        let sited = !own || d.site.is_none() || elsewhere || self.floor(d, own) <= 1;
        match self {
            Copies::Default => met(risk, d.loss_target) && copies >= self.floor(d, own) && sited,
            Copies::Exactly(n) => copies >= n && sited,
        }
    }
}

/// Whether the store is short of room for its own copies: pinned and leased
/// data at nine tenths of the store's limit or more (ADR-0031).
fn short_of_space(d: &Daemon) -> bool {
    match (d.store.usage(), d.store.limits()) {
        (Ok(u), Ok(l)) => (u.pinned + u.leased) * 10 >= l.hard_max * 9,
        _ => false,
    }
}

/// Each storage node's site, as its announces say.
fn node_sites(d: &Daemon) -> HashMap<PeerId, Option<vork_core::announce::SiteTag>> {
    d.store.storage_nodes().unwrap_or_default().into_iter().map(|n| (n.peer, n.site)).collect()
}

/// Whether `peer` is at this node's site. A node that names no site counts
/// as elsewhere: it's most likely someone else's.
fn same_site(d: &Daemon, sites: &HashMap<PeerId, Option<vork_core::announce::SiteTag>>, peer: &PeerId) -> bool {
    d.site.is_some() && sites.get(peer).copied().flatten() == d.site
}

/// A file that needs more copies: its loss estimate, holders, whether it's
/// this node's own (pinned) copy, and whether a holder is at another site.
struct Need {
    risk: f64,
    holders: std::collections::BTreeSet<PeerId>,
    own: bool,
    elsewhere: bool,
}

/// `leases`: the own leases keeping `file`, as read at the start of the pass.
fn review(
    d: &Daemon,
    file: &FileRef,
    want: Copies,
    sites: &HashMap<PeerId, Option<vork_core::announce::SiteTag>>,
    leases: &[&OwnLease],
) -> Result<Option<Need>, String> {
    // A lease that ran out unrenewed means the holder dropped the copy: forget
    // that holder for this file instead of re-offering to it later (a minute of
    // grace for clocks). One that's only away but still within its lease counts
    // on, with a worse record (lazy repair).
    let now = now_s();
    let lapsed: std::collections::BTreeSet<PeerId> =
        leases.iter().filter(|o| o.expires + 60 < now).map(|o| o.holder).collect();
    for h in &lapsed {
        d.store.drop_holder(&file.root, h).map_err(|e| e.to_string())?;
        println!("placement: {}: lease at <{}> ran out unrenewed, its copy is gone", file.root, hex(h));
    }
    // Dropping changed this file's leases: read them again.
    let reread;
    let reread_refs: Vec<&OwnLease>;
    let leases = if lapsed.is_empty() {
        leases
    } else {
        reread = d.store.own_leases_for(&file.root).map_err(|e| e.to_string())?;
        reread_refs = reread.iter().collect();
        &reread_refs[..]
    };
    let (local, views, risk) = loss_now(d, file, leases);
    // Short of room (a small store, or none at all: ADR-0031): this node's
    // own files are still its own once only cached here.
    let short = d.no_storage || short_of_space(d);
    let own = local <= 0.1 || (short && d.store.is_needed(&file.root).unwrap_or(false));
    let elsewhere_without = |drop: Option<&PeerId>| views.iter().any(|h| Some(&h.peer) != drop && !same_site(d, sites, &h.peer));
    let elsewhere = elsewhere_without(None);
    // Its own copy not counted: enough copies elsewhere, all confirmed?
    let risk_elsewhere = views.iter().map(|h| h.loss).product::<f64>();
    let safe_elsewhere = !views.is_empty() && views.iter().all(|h| h.confirmed) && want.enough(d, risk_elsewhere, views.len(), true, elsewhere);
    // A library chain's file (its commit attached) stays: small, and a writer
    // whose copy was evicted lost it everywhere once its holders' leases ran
    // out (the laptop's Photos chain, 2026-12-08: `Op::Lost`).
    let chain_file = !d.store.attached(&file.root).unwrap_or_default().is_empty();
    if short && local <= 0.1 && safe_elsewhere && !chain_file {
        // Then the copy here is only a cache: evictable when room is needed.
        let chunks: Vec<Cid> = file_chunks(&d.store, file).unwrap_or_default().into_iter().map(|(c, _)| c).collect();
        let n = d.store.release_chunks(&chunks).map_err(|e| e.to_string())?;
        println!("placement: {}: enough copies elsewhere; kept here only as cache now ({n} chunk(s))", file.root);
    }
    // The copy here counts only when it's really kept here: pinned, on a node
    // with storage. A storage-less node's, or one only cached, doesn't (or
    // trimming would take one too many and placement would add it again).
    let here_counts = !d.no_storage && local <= 0.1;
    let local_f = if here_counts { local } else { 1.0 };
    let (copies, risk) = if here_counts { (views.len() + 1, risk) } else { (views.len(), risk_elsewhere) };
    if want.enough(d, risk, copies, own, elsewhere) {
        // Surplus after a repair (the absent holder came back): stop renewing
        // the worst copy once the target holds well without it, never below
        // the floor; with a library's own number, whatever is over it.
        // The last copy at another site is never trimmed, nor offered for it.
        let protected = |p: &PeerId| own && d.site.is_some() && elsewhere && !elsewhere_without(Some(p));
        let all_confirmed = views.iter().all(|h| h.confirmed);
        // The worst copy that may go, at this site first.
        let worst = views
            .iter()
            .filter(|h| !protected(&h.peer))
            .max_by(|a, b| same_site(d, sites, &a.peer).cmp(&same_site(d, sites, &b.peer)).then(a.loss.total_cmp(&b.loss)).then(a.hops.cmp(&b.hops)));
        let drop = match want {
            Copies::Default if copies > want.floor(d, own) => vork_store::surplus_holder(local_f, &views, d.loss_target).filter(|p| !protected(p)).or_else(|| {
                // Over the count (a copy elsewhere came on top of three here):
                // the worst one, if the rest still meet the target without it.
                let worst = worst.filter(|_| all_confirmed)?;
                let without = local_f * views.iter().filter(|h| h.peer != worst.peer).map(|h| h.loss).product::<f64>();
                met(without, d.loss_target).then_some(worst.peer)
            }),
            Copies::Exactly(n) if copies > n && all_confirmed => worst.map(|h| h.peer),
            _ => None,
        };
        if let Some(drop) = drop {
            let n = d.store.drop_holder(&file.root, &drop).map_err(|e| e.to_string())?;
            let without = local_f * views.iter().filter(|h| h.peer != drop).map(|h| h.loss).product::<f64>();
            println!(
                "placement: {} trimmed at <{}> ({n} lease(s) no longer serve it), loss estimate without it {without:.1e}",
                file.root,
                hex(&drop)
            );
        }
        return Ok(None);
    }
    Ok(Some(Need { risk, holders: views.iter().map(|h| h.peer).collect(), own, elsewhere }))
}

/// The nearest few storage nodes by hops, measured by linking (RTT) and
/// earlier transfers, ranked by estimated transfer time. Placement is never
/// worth a slow link: copies for durability don't cross LoRa (ADR-0013/0014).
///
/// Nodes that kept data for this one before are asked first, by their
/// record; then the rest, nearest and most recently heard first. A pass
/// tries at most `MAX_LINK_ATTEMPTS` links: many announced nodes may be gone
/// (test nodes, a crowded network), and each failed link costs 20 s.
async fn rank_candidates(d: &Daemon) -> Result<Vec<(f64, vork_store::StorageNode)>, String> {
    const MAX_LINK_ATTEMPTS: usize = 12;
    let mut nodes = d.store.storage_nodes().map_err(|e| e.to_string())?;
    let record = |n: &vork_store::StorageNode| d.store.holder_stats(&n.peer).ok().filter(|s| s.ok > 0).map(|s| s.loss());
    // Stable: within each group the store's order (hops, then recency) stays.
    nodes.sort_by(|a, b| match (record(a), record(b)) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    let mut candidates = Vec::new();
    let mut attempts = 0;
    for n in nodes {
        if candidates.len() == 8 || attempts == MAX_LINK_ATTEMPTS {
            break;
        }
        if n.peer == d.node_id || n.avoid_until_ms > now_ms() {
            continue;
        }
        // Missed its last few announces: likely gone, so not worth a link
        // attempt (which would also bring back its old announce from a
        // transport node's cache and make it look heard).
        if n.last_heard_ms + MISSED_ANNOUNCES * n.announce_s as u64 * 1000 < now_ms() {
            continue;
        }
        // Its last announce said it's full: not worth a link.
        if d.offers.lock().unwrap().get(&n.peer).is_some_and(|room| *room < MIN_OFFER) {
            continue;
        }
        attempts += 1;
        if let Err(e) = d.link_to(&n.peer).await {
            if !e.starts_with(DOWN) {
                eprintln!("placement: <{}>: {e}", hex(&n.peer));
            }
            d.store.avoid_storage_node(&n.peer, now_ms() + avoid_after_failure(d, &n.peer)).map_err(|e| e.to_string())?;
            continue;
        }
        let q = d.quality(&n.peer);
        if q.slow() {
            println!("placement: <{}> is behind a slow link ({} ms, ~{:.0} B/s): not placing there", hex(&n.peer), q.rtt_ms, q.rate());
            d.store.avoid_storage_node(&n.peer, now_ms() + 6 * 3_600_000).map_err(|e| e.to_string())?;
            continue;
        }
        candidates.push((q.transfer_secs(1 << 20), n));
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.hops.cmp(&b.1.hops)));
    Ok(candidates)
}

/// A storage node whose announced room is below this is full: not a candidate.
const MIN_OFFER: u64 = 1 << 20;

/// Offers a lease, with a stamp if the holder asks for one (or asked before).
/// A holder asking more than `--max-stamp-cost` is treated as having no room.
async fn offer(d: &Daemon, link: LinkId, peer: &PeerId, l: &Lease, sources: &[PeerId]) -> Result<LeaseStatus, String> {
    let mut cost = d.stamp_costs.lock().unwrap().get(peer).copied().unwrap_or(0);
    for _ in 0..2 {
        let stamp = if cost > 0 {
            let material = stamp::lease_material(l);
            let t0 = Instant::now();
            let st = tokio::task::spawn_blocking(move || stamp::generate(&material, cost)).await.map_err(|e| e.to_string())?;
            println!("lease {}: stamp of {cost} bits for <{}> in {:.2} s", hex(&l.id), hex(peer), t0.elapsed().as_secs_f64());
            Some(st)
        } else {
            None
        };
        let req = LeaseRequest::Offer { lease: l.clone(), sources: sources.to_vec(), stamp };
        match decode_lease_status(&d.ask(link, LEASE_ENDPOINT, encode_lease_request(&req)).await?).map_err(|e| e.to_string())? {
            LeaseStatus::StampRequired(c) if c > d.max_stamp_cost => {
                println!("lease {}: <{}> asks a stamp of {c} bits, more than {}: not offering there", hex(&l.id), hex(peer), d.max_stamp_cost);
                return Ok(LeaseStatus::NoRoom);
            }
            LeaseStatus::StampRequired(c) if c != cost => {
                d.stamp_costs.lock().unwrap().insert(*peer, c);
                cost = c;
            }
            other => return Ok(other),
        }
    }
    Err("holder keeps refusing the stamp".into())
}

/// Offers `peer` leases over `chunks` (≤ 1024 per lease, in the given order)
/// and pushes what it lacks. `roots` says which files each chunk belongs to,
/// so each lease records the files it serves. Ok(false): it has no room.
async fn lease_to(
    d: &Daemon,
    peer: &PeerId,
    chunks: &[(Cid, ChunkToken)],
    roots: &HashMap<Cid, Vec<Cid>>,
    sources: &[PeerId],
) -> Result<bool, String> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let lane = d.lane_link(peer, PUSH_LANE).await?;
    let link = lane.link;
    // One lease: its stamp (computed on a thread of its own), the offer, the push.
    let one = |part: &[(Cid, ChunkToken)]| {
        let mut id = [0u8; lease::ID_LEN];
        getrandom::fill(&mut id).expect("OS entropy");
        let l = d.sign_lease(id, now_s() + d.lease_term, part.to_vec());
        let mut served: Vec<Cid> = part.iter().flat_map(|(c, _)| roots.get(c).cloned().unwrap_or_default()).collect();
        served.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        served.dedup();
        async move {
            let t0 = Instant::now();
            match offer(d, link, peer, &l, sources).await? {
                LeaseStatus::Accepted => {
                    let offered = t0.elapsed().as_secs_f64();
                    d.store.record_own_lease(&l, peer, &served).map_err(|e| e.to_string())?;
                    let t1 = Instant::now();
                    let (sent, _) = push(d, link, &l, Some(peer)).await.map_err(|e| format!("push: {e}"))?;
                    println!("lease {}: pushed {sent} of {} chunk(s) to <{}> (offer {offered:.1} s, push {:.1} s)", hex(&l.id), l.entries.len(), hex(peer), t1.elapsed().as_secs_f64());
                    Ok(true)
                }
                LeaseStatus::NoRoom => Ok(false),
                other => Err(format!("lease refused: {other:?}")),
            }
        }
    };
    // Several leases at once: the next one's stamp and offer while the
    // others' chunks travel.
    let mut parts = chunks.chunks(lease::MAX_CHUNKS);
    let mut flying = FuturesUnordered::new();
    let mut room = true;
    loop {
        while room && flying.len() < LEASES_IN_FLIGHT {
            let Some(part) = parts.next() else { break };
            flying.push(one(part));
        }
        let Some(r) = flying.next().await else { break };
        match r {
            Ok(true) => {}
            // No room for more: what's under way finishes, nothing new starts.
            Ok(false) => room = false,
            Err(e) => {
                d.drop_lane(peer, &lane, PUSH_LANE);
                return Err(e);
            }
        }
    }
    Ok(room)
}

/// Leases offered and pushed at once to one holder.
const LEASES_IN_FLIGHT: usize = 4;

/// Sends the holder the chunks of `l` it doesn't have yet (asks with `have`
/// first, so shared chunks and earlier versions never travel twice).
/// Pushes the chunks of `l` the peer lacks. Ok((sent, lacking)): how many
/// it took, and how many of those it lacks aren't here either (a holder
/// can't be blamed for not taking what this node can't give).
/// Chunks found damaged here (said once each).
static DAMAGED: Mutex<std::collections::BTreeSet<Cid>> = Mutex::new(std::collections::BTreeSet::new());

async fn push(d: &Daemon, link: LinkId, l: &Lease, peer: Option<&PeerId>) -> Result<(usize, usize), String> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let nonce = d.transport.link_nonce(link);
    let mut missing = Vec::new();
    for batch in l.entries.chunks(MAX_HAVE) {
        let items: Vec<([u8; HAVE_PREFIX], [u8; 16])> = batch
            .iter()
            .map(|(cid, token)| {
                let prefix: [u8; HAVE_PREFIX] = cid.as_bytes()[..HAVE_PREFIX].try_into().unwrap();
                (prefix, token.have_proof(&nonce, &prefix))
            })
            .collect();
        let bits = decode_bitmap(&d.ask(link, HAVE_ENDPOINT, encode_have(&items)).await?, batch.len()).map_err(|e| e.to_string())?;
        missing.extend(batch.iter().zip(bits).filter(|(_, held)| !held).map(|((cid, _), _)| *cid));
    }
    // Batches of up to MAX_PUT chunks and about MAX_PUT_BYTES, several in flight.
    let (mut sent, mut lacking) = (0usize, 0usize);
    let mut flying = FuturesUnordered::new();
    let send = |cts: Vec<Vec<u8>>| async move {
        let t0 = Instant::now();
        let bytes: u64 = cts.iter().map(|c| c.len() as u64).sum();
        let n = cts.len();
        let reply = d.ask(link, PUT_ENDPOINT, encode_put(&l.id, &cts)).await?;
        if let Some(peer) = peer {
            let _ = d.store.record_transfer(peer, bytes, t0.elapsed().as_millis() as u64);
        }
        Ok::<usize, String>(decode_bitmap(&reply, n).map_err(|e| e.to_string())?.iter().filter(|&&b| b).count())
    };
    let mut batch: Vec<Vec<u8>> = Vec::new();
    let mut batch_bytes = 0usize;
    for c in &missing {
        // A chunk here that doesn't hash to its address (damaged in the
        // store) would only be refused: not sent, counted as not here.
        let Some(ct) = d.store.fetch(c).ok().flatten() else {
            lacking += 1;
            continue;
        };
        if Cid::of(&ct) != *c {
            if DAMAGED.lock().unwrap().insert(*c) {
                eprintln!("chunk {c}: what's here doesn't match its address (damaged): not pushed");
            }
            lacking += 1;
            continue;
        }
        if !batch.is_empty() && (batch.len() == MAX_PUT || batch_bytes + ct.len() > MAX_PUT_BYTES) {
            if flying.len() == PUSH_IN_FLIGHT {
                sent += flying.next().await.unwrap()?;
            }
            flying.push(send(std::mem::take(&mut batch)));
            batch_bytes = 0;
        }
        batch_bytes += ct.len();
        batch.push(ct);
    }
    if !batch.is_empty() {
        flying.push(send(batch));
    }
    while let Some(r) = flying.next().await {
        sent += r?;
    }
    Ok((sent, lacking))
}

/// Pushes in flight at once to one holder: the link is never idle waiting
/// for an answer (one request at a time, 16 small chunks each, made a few
/// Mbit/s, 2026-11-23).
const PUSH_IN_FLIGHT: usize = 4;

/// Whether a holder keeping leases with these (expiry, receipted until) needs
/// a word: a renewal due, a receipt missing, or a storage proof due (proved:
/// when it last gave one). Asked of the leases' heads first, so a round reads
/// the chunk lists only of the holders it talks to.
fn upkeep_due(leases: impl Iterator<Item = (u64, u64)> + Clone, proved: Option<&Instant>, now: u64, term: u64) -> bool {
    let renew = leases.clone().any(|(expires, _)| expires < now + term / 2);
    let proof_due = leases.clone().any(|(_, receipt)| receipt > 0) && proved.is_none_or(|t| t.elapsed() > PROOF_INTERVAL);
    renew || proof_due || leases.clone().any(|(expires, receipt)| receipt < expires)
}

/// Renews, collects receipts and samples a storage proof for all leases one
/// holder keeps, in bundles. Ok(None): nothing was due; Ok(Some(ok)): the
/// holder was contacted, and whether it behaved.
async fn upkeep_holder(
    d: &Daemon,
    holder: &PeerId,
    leases: &mut [OwnLease],
    proved: &mut HashMap<PeerId, Instant>,
) -> Result<Option<bool>, String> {
    let now = now_s();
    let renew: Vec<usize> = (0..leases.len()).filter(|&i| leases[i].expires < now + d.lease_term / 2).collect();
    let proof_due = leases.iter().any(|o| o.receipt_until > 0) && proved.get(holder).is_none_or(|t| t.elapsed() > PROOF_INTERVAL);
    if !upkeep_due(leases.iter().map(|o| (o.expires, o.receipt_until)), proved.get(holder), now, d.lease_term) {
        return Ok(None);
    }
    // The pushes' lane, not the link the seeker and syncs use: its pushes
    // would make them `LinkBusy`.
    let lane = d.lane_link(holder, PUSH_LANE).await?;
    let link = lane.link;
    let before: Vec<_> = leases.iter().map(|o| (o.expires, o.receipt_until, o.proof)).collect();
    let mut behaved = true;

    // Stale leases (a file they served is no longer kept here) are repacked
    // instead of renewed: a new lease with only the chunks still needed, which
    // the holder already has, while the old one runs out.
    let mut gone = std::collections::HashSet::new();
    let (stale, renew): (Vec<usize>, Vec<usize>) = renew.into_iter().partition(|&i| leases[i].stale);
    // A holder with no room refuses every new lease: once it says so, no more
    // repacks to it for quiet::NO_ROOM_RETRY (each costs a stamp: a phone
    // paid one every round, all day, to a PC over its limit).
    static NO_ROOM: std::sync::Mutex<Option<quiet::Backoff<PeerId>>> = std::sync::Mutex::new(None);
    let no_room = |f: &mut dyn FnMut(&mut quiet::Backoff<PeerId>) -> bool| -> bool {
        let mut b = NO_ROOM.lock().unwrap();
        f(b.get_or_insert_with(|| quiet::Backoff::new(quiet::NO_ROOM_RETRY)))
    };
    let mut full = no_room(&mut |b| b.blocked(holder, Instant::now()));
    for &i in &stale {
        if full {
            break;
        }
        if repack(d, holder, &[&leases[i]]).await? {
            gone.insert(i);
            no_room(&mut |b| {
                b.clear(holder);
                false
            });
        } else {
            full = true;
            no_room(&mut |b| {
                b.hold(*holder, Instant::now());
                false
            });
            println!(
                "upkeep <{}>: no room there for repacked leases; {} stale lease(s) left to run out (asking again in an hour)",
                hex(holder),
                stale.len() - gone.len()
            );
        }
    }
    // Small leases due together are merged into as few as hold their chunks
    // (one renewal, one receipt and one proof instead of many), the same way.
    let (small, renew): (Vec<usize>, Vec<usize>) = renew.into_iter().partition(|&i| leases[i].lease.entries.len() < SMALL_LEASE);
    let small_chunks: usize = small.iter().map(|&i| leases[i].lease.entries.len()).sum();
    let renew = if !full && small.len() >= 2 && small_chunks.div_ceil(lease::MAX_CHUNKS) < small.len() {
        let group: Vec<&OwnLease> = small.iter().map(|&i| &leases[i]).collect();
        if repack(d, holder, &group).await? {
            println!("upkeep <{}>: {} small lease(s) merged", hex(holder), small.len());
            gone.extend(small.iter().copied());
            renew
        } else {
            renew.into_iter().chain(small).collect()
        }
    } else {
        renew.into_iter().chain(small).collect::<Vec<usize>>()
    };

    // Renewals, up to 64 per request.
    for batch in renew.chunks(MAX_BUNDLE) {
        let expires = now + d.lease_term;
        let rs: Vec<Renewal> = batch
            .iter()
            .map(|&i| Renewal::sign(&LeaseKey::derive(&d.namespace_key, &leases[i].lease.id), leases[i].lease.id, expires))
            .collect();
        let reply = d.ask(link, LEASE_ENDPOINT, encode_lease_request(&LeaseRequest::RenewMany(rs))).await?;
        let statuses = decode_lease_statuses(&reply, batch.len()).map_err(|e| e.to_string())?;
        let mut renewed = 0;
        for (&i, status) in batch.iter().zip(statuses) {
            match status {
                LeaseStatus::Accepted => {
                    leases[i].expires = expires;
                    renewed += 1;
                }
                LeaseStatus::Unknown => reoffer(d, link, &mut leases[i], expires).await?,
                other => {
                    eprintln!("lease {}: renewal refused by <{}>: {other:?}", hex(&leases[i].lease.id), hex(holder));
                    behaved = false;
                }
            }
        }
        if renewed > 0 {
            println!("upkeep <{}>: renewed {renewed} lease(s) until {expires} in one request", hex(holder));
        }
    }

    // Receipts for leases not yet covered, up to 64 per request.
    let need: Vec<usize> = (0..leases.len()).filter(|&i| !gone.contains(&i) && leases[i].receipt_until < leases[i].expires).collect();
    for batch in need.chunks(MAX_BUNDLE) {
        let ids: Vec<LeaseId> = batch.iter().map(|&i| leases[i].lease.id).collect();
        let reply = d.ask(link, RECEIPT_ENDPOINT, encode_receipt_request(&ids)).await?;
        for (&i, r) in batch.iter().zip(decode_receipt_replies(&reply, ids.len()).map_err(|e| e.to_string())?) {
            let o = &mut leases[i];
            let id = o.lease.id;
            match r {
                ReceiptReply::Receipt(r) => {
                    if r.lease_id != id || r.lease_digest != o.lease.digest() || node_destination(&r.holder) != *holder {
                        eprintln!("lease {}: bad receipt from <{}>", hex(&id), hex(holder));
                        behaved = false;
                        continue;
                    }
                    o.receipt_until = r.holds_until.min(o.expires);
                    println!("lease {}: receipt from <{}>, held until {}", hex(&id), hex(holder), o.receipt_until);
                }
                ReceiptReply::Progress { held, total } => {
                    let (sent, lacking) = push(d, link, &o.lease, Some(holder)).await?;
                    // Said only when something moved or was refused: a lease whose
                    // missing chunks aren't here either would say so every round.
                    if sent > 0 || lacking < total.saturating_sub(held) as usize {
                        println!("lease {}: <{}> had {held}/{total}, pushed {sent}", hex(&id), hex(holder));
                    }
                    if sent == 0 && lacking < total.saturating_sub(held) as usize {
                        // It answers but takes nothing (full, or broken): its loss
                        // estimate should rise so placement looks elsewhere.
                        behaved = false;
                    }
                }
                ReceiptReply::Unknown => {
                    println!("lease {}: <{}> lost the lease, offering it again", hex(&id), hex(holder));
                    let expires = o.expires.max(now + d.lease_term / 2);
                    reoffer(d, link, o, expires).await?;
                }
            }
        }
    }

    // One storage proof per holder per interval, on a random lease with a receipt.
    let receipted: Vec<usize> = (0..leases.len()).filter(|&i| !gone.contains(&i) && leases[i].receipt_until > 0).collect();
    if proof_due && !receipted.is_empty() {
        let mut rnd = [0u8; 16 + 8 + 2];
        getrandom::fill(&mut rnd).expect("OS entropy");
        let o = &mut leases[receipted[u16::from_be_bytes([rnd[24], rnd[25]]) as usize % receipted.len()]];
        let n = o.lease.entries.len();
        let nonce: [u8; 16] = rnd[..16].try_into().unwrap();
        let indices: Vec<u16> = rnd[16..24].chunks(2).map(|b| (u16::from_be_bytes([b[0], b[1]]) as usize % n) as u16).collect();
        let mut expected = Vec::new();
        for &i in &indices {
            let ct = d.store.fetch(&o.lease.entries[i as usize].0).map_err(|e| e.to_string())?;
            expected.push(ct.map(|ct| lease::prove(&nonce, &ct)));
        }
        let reply = d.ask(link, PROVE_ENDPOINT, encode_prove(&o.lease.id, &nonce, &indices)).await?;
        let answers = decode_prove_reply(&reply, indices.len()).map_err(|e| e.to_string())?;
        // Only chunks this node still has can be checked.
        let checked: Vec<bool> = expected.iter().zip(&answers).filter_map(|(e, a)| e.map(|e| Some(e) == *a)).collect();
        if !checked.is_empty() {
            o.proof = if checked.iter().all(|&ok| ok) { ProofState::Passed } else { ProofState::Failed };
            behaved &= o.proof == ProofState::Passed;
            println!("lease {}: storage proof from <{}>: {:?} ({} chunk(s))", hex(&o.lease.id), hex(holder), o.proof, checked.len());
        }
        proved.insert(*holder, Instant::now());
    }

    for (i, (o, b)) in leases.iter().zip(before).enumerate() {
        if !gone.contains(&i) && (o.expires, o.receipt_until, o.proof) != b {
            d.store.update_own_lease(o).map_err(|e| e.to_string())?;
        }
    }
    Ok(Some(behaved))
}

/// A lease with fewer chunks than this is merged with others due at the same time.
const SMALL_LEASE: usize = 256;

/// Replaces leases at one holder (a stale one, or several small ones) with
/// as few as hold only the chunks their files still need (the holder has
/// them: nothing is pushed). The old leases aren't renewed and run out.
/// Ok(true): the old leases are no longer tracked.
async fn repack(d: &Daemon, holder: &PeerId, old: &[&OwnLease]) -> Result<bool, String> {
    let needed: HashMap<Cid, FileRef> =
        d.store.needed_files().map_err(|e| e.to_string())?.into_iter().map(|f| (f.root, f)).collect();
    let in_lease: std::collections::HashSet<Cid> = old.iter().flat_map(|o| o.lease.entries.iter().map(|(c, _)| *c)).collect();
    let mut file_roots: Vec<Cid> = old.iter().flat_map(|o| o.roots.iter().copied()).collect();
    file_roots.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    file_roots.dedup();
    let mut roots: HashMap<Cid, Vec<Cid>> = HashMap::new();
    let mut keep = Vec::new();
    for root in &file_roots {
        let Some(f) = needed.get(root) else { continue };
        for (cid, token) in file_chunks(&d.store, f)? {
            if in_lease.contains(&cid) {
                let r = roots.entry(cid).or_default();
                if r.is_empty() {
                    keep.push((cid, token));
                }
                r.push(*root);
            }
        }
    }
    if keep.is_empty() || lease_to(d, holder, &sorted(&keep), &roots, &[]).await? {
        for o in old {
            d.store.remove_own_lease(&o.lease.id).map_err(|e| e.to_string())?;
        }
        println!(
            "lease(s) {}: repacked at <{}>: {} of {} chunk(s) still needed",
            old.iter().map(|o| hex(&o.lease.id)).collect::<Vec<_>>().join(", "),
            hex(holder),
            keep.len(),
            in_lease.len()
        );
        return Ok(true);
    }
    Ok(false)
}

/// The holder lost a lease (restart without it, expiry): offer it again under
/// the same ID, with a fresh expiry, and wait for a new receipt.
async fn reoffer(d: &Daemon, link: LinkId, o: &mut OwnLease, expires: u64) -> Result<(), String> {
    let l = d.sign_lease(o.lease.id, expires, o.lease.entries.clone());
    match offer(d, link, &o.holder, &l, &[d.node_id]).await? {
        LeaseStatus::Accepted => {
            o.lease = l;
            o.expires = expires;
            o.receipt_until = 0;
            Ok(())
        }
        other => Err(format!("re-offer refused: {other:?}")),
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Continuous seeking (ADR-0010): woken by new wants, by announces of hinted
/// peers (which resets their back-off), and by a slow tick.
async fn seeker(d: Arc<Daemon>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let mut workers: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut last_scan: Option<Instant> = None;
    loop {
        let forced = tokio::select! {
            _ = d.wake.notified() => true,
            _ = tick.tick() => true,
            _ = d.announced_wake.notified() => false,
        };
        d.close_idle_lanes();
        // Peers announced meanwhile (each once): those we wait for are tried again now.
        let announced: Vec<PeerId> = d.announced.lock().unwrap().drain().collect();
        let mut woke = false;
        for peer in announced {
            woke |= d.store.wake_peer(&peer).unwrap_or(false);
        }
        if !forced && !woke {
            continue; // only peers we aren't waiting for
        }
        // While every library that had files sought is still at them, looking
        // again (the whole wanted list, sorted into libraries) only every few
        // minutes, for a library newly with files to seek.
        workers.retain(|_, h| !h.is_finished());
        let busy = !workers.is_empty() && last_scan.is_some_and(|t| t.elapsed() < SEEK_RESCAN);
        if busy {
            continue;
        }
        last_scan = Some(Instant::now());
        if let Err(e) = seek_pass(&d, &mut workers) {
            eprintln!("seeker: {e}");
        }
    }
}

/// How often the seeker looks for libraries newly with files to seek while
/// other libraries' workers are still running.
const SEEK_RESCAN: Duration = Duration::from_secs(120);

/// The files sought, one queue per library (then one for those no library
/// keeps, such as files asked for by name). In one queue in the store's
/// order (by root), one big library's backlog came first: 90,000 map tiles
/// held back the music on the NAS for hours (2026-11-16).
fn seek_queues(d: &Daemon, files: Vec<FileRef>) -> Vec<(String, Vec<FileRef>)> {
    let mut lib_of: HashMap<Cid, usize> = HashMap::new();
    let names = d.store.namespaces().unwrap_or_default();
    for (i, ns) in names.iter().enumerate() {
        for f in d.store.ns_kept(ns).unwrap_or_default() {
            lib_of.entry(f.root).or_insert(i);
        }
    }
    let mut queues: Vec<(String, Vec<FileRef>)> = names.iter().cloned().chain(["other files".to_string()]).map(|n| (n, Vec::new())).collect();
    for f in files {
        queues[lib_of.get(&f.root).copied().unwrap_or(names.len())].1.push(f);
    }
    queues.retain(|(_, q)| !q.is_empty());
    queues
}

/// Starts a worker for each library with files sought and none at work yet:
/// each library's files by a worker of its own, so a library waits only for
/// its own files. Workers are independent: one stuck on a file holds back
/// only its own library (once, a whole pass waited for one worker, and the
/// NAS's music stopped for hours, 2026-11-17). Each worker fetches over a
/// link of its own at each source (`lane_link`: one link carries one
/// transfer at a time, and refused the rest with `LinkBusy`); over a slow
/// path they share one, in turns (`seek_turn`).
fn seek_pass(d: &Arc<Daemon>, workers: &mut HashMap<String, tokio::task::JoinHandle<()>>) -> Result<(), String> {
    let queues = seek_queues(d, d.store.wanted_files().map_err(|e| e.to_string())?);
    for (name, files) in queues {
        if workers.contains_key(&name) {
            continue;
        }
        let d = d.clone();
        let n = name.clone();
        workers.insert(name, tokio::spawn(async move { seek_library(&d, &n, files).await }));
    }
    Ok(())
}

/// One library's worker: its sought files in turn, for up to
/// [`SEEK_PASS_MAX`] (then the seeker starts it again with what's sought
/// then: new files needn't wait for 90,000 tiles), each file for up to
/// [`SEEK_FILE_MAX`].
async fn seek_library(d: &Daemon, name: &str, files: Vec<FileRef>) {
    let until = Instant::now() + SEEK_PASS_MAX;
    for file in files {
        if Instant::now() > until || stopping() {
            return;
        }
        let root = file.root;
        let lane = format!("seek:{name}");
        let doing = std::sync::Mutex::new((String::from("starting"), None));
        match tokio::time::timeout(SEEK_FILE_MAX, seek_file(d, file, &lane, &doing)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("seeker: {name}: {e}");
                return;
            }
            Err(_) => {
                let (at, peer) = doing.lock().unwrap().clone();
                eprintln!("seeker: {name}: {root}: not done in {} min ({at}); on to the next", SEEK_FILE_MAX.as_secs() / 60);
                // Whatever hung on its link goes with the link.
                if let Some(peer) = peer {
                    d.close_lane(&peer, &lane);
                }
            }
        }
    }
}

/// How long a library's worker goes on before it's started again.
const SEEK_PASS_MAX: Duration = Duration::from_secs(600);

/// How long a worker stays with one file. Every step has a timeout of its
/// own (a path 20 s, a link 90 s, a round 60 s); this one is in case one
/// doesn't (a stuck file once stopped the seeker), and a file needing longer
/// goes on in the next pass, from where it was.
const SEEK_FILE_MAX: Duration = Duration::from_secs(15 * 60);

/// Links a library's worker uses at once at a fast source.
const SEEK_LINKS: usize = 4;
/// Files at most this big go over one link (a few requests: more links
/// wouldn't pay for opening them).
const SEEK_SPLIT_MIN: u64 = 1 << 20;
/// Wanted chunks asked for per link in a round (8 MiB of 16 KiB chunks).
const SEEK_ROUND_CHUNKS: usize = 512;

/// One sought file: its missing chunks from its sources, best first, over
/// the library's lane at each. `doing` says which step at which peer it's
/// at, for a worker that has to give up on it.
async fn seek_file(d: &Daemon, file: FileRef, lane_name: &str, doing: &std::sync::Mutex<(String, Option<PeerId>)>) -> Result<(), String> {
    let step = |s: String, peer: &PeerId| *doing.lock().unwrap() = (s, Some(*peer));
    let store = &d.store;
    {
        // A point to be cancelled at, file by file: a pass over thousands of
        // files whose links all fail at once (stopping, or nobody reachable)
        // would otherwise never yield, and hold the store for minutes.
        tokio::task::yield_now().await;
        if stopping() {
            return Ok(());
        }
        let root = file.root;
        expand_local(store, &root)?;
        if store.wants(&root, 1).map_err(|e| e.to_string())?.is_empty() {
            store.finish_file(&root).map_err(|e| e.to_string())?;
            d.deferred.lock().unwrap().remove(&root);
            store.need_file(&file).map_err(|e| e.to_string())?;
            serve_if_kept(d, &file)?;
            d.upkeep_wake.notify_one();
            println!("seeker: {root} complete");
            return Ok(());
        }
        // Known holders first (the holder map), then the rest by link.
        let hints = store.hints(&root).map_err(|e| e.to_string())?;
        let order = d.rank_sources(&root, &hints.iter().map(|h| h.peer).collect::<Vec<_>>(), file.size);
        let hints: Vec<_> = order.iter().filter_map(|(p, _)| hints.iter().find(|h| h.peer == *p).copied()).collect();
        for hint in hints {
            if hint.next_try_ms > now_ms() {
                continue;
            }
            if stopping() {
                return Ok(());
            }
            let peer_hex = hex(&hint.peer);
            // Over a slow path, libraries share the one link, in turns.
            let _turn = if d.quality(&hint.peer).slow() {
                step(format!("waiting for its turn at <{peer_hex}>"), &hint.peer);
                Some(d.seek_turn(&hint.peer).await)
            } else {
                None
            };
            step(format!("linking to <{peer_hex}>"), &hint.peer);
            let lane = match d.lane_link(&hint.peer, lane_name).await {
                Ok(l) => l,
                Err(e) => {
                    if !e.starts_with(DOWN) {
                        eprintln!("seeker: {peer_hex} unreachable: {e}");
                    }
                    d.source_failed(&root, &hint.peer);
                    store.hint_result(&root, &hint.peer, false, now_ms()).map_err(|e| e.to_string())?;
                    continue;
                }
            };
            // A fast source is asked over several links at once (`vork get`
            // fetched a file 3–4 times faster over four than the seeker over
            // one, 2026-11-17). The extra links are opened for this file and
            // closed after it, as `vork get` does (opening one takes a few
            // hundredths of a second on a fast path): kept as lanes, they
            // sat idle through runs of small files and were found dead
            // (`NoSuchLink`) every 90 s. One that doesn't open at once isn't used.
            let mut lanes: Vec<(Lane, String)> = vec![(lane, lane_name.to_string())];
            if lanes[0].0.own && file.size > SEEK_SPLIT_MIN {
                let dest = parse_destination(&peer_hex).expect("peer id");
                for k in 1..SEEK_LINKS {
                    match tokio::time::timeout(Duration::from_secs(10), d.transport.link(dest)).await {
                        Ok(Ok(link)) => lanes.push((Lane { link, own: true, _use: None }, format!("{lane_name}#{k}"))),
                        _ => break,
                    }
                }
            }
            // The extras are closed however this source's turn ends.
            struct Extras<'a>(&'a VorkTransport, Vec<LinkId>);
            impl Drop for Extras<'_> {
                fn drop(&mut self) {
                    for l in self.1.drain(..) {
                        self.0.close(l);
                    }
                }
            }
            let _extras = Extras(&d.transport, lanes[1..].iter().map(|(l, _)| l.link).collect());
            // The library's own link found dead is opened again once per file.
            let mut reopened = false;
            // Over a slow link (LoRa class), fetch it all only if it fits the budget;
            // otherwise only manifest nodes (the file is browsable, small parts
            // cross), and the rest waits for a faster path (ADR-0014).
            let q = d.quality(&hint.peer);
            let local = local_status(store, &file).local_chunks as u64 * 16 * 1024;
            let est = q.transfer_secs(file.size.saturating_sub(local));
            let nodes_only = q.slow() && est > d.slow_budget as f64;
            if nodes_only {
                if d.deferred.lock().unwrap().insert(root, est as u64).is_none() {
                    println!("seeker: {root}: ~{est:.0} s over the slow link to <{peer_hex}>; fetching the manifest only, the rest waits for a faster path");
                }
            } else {
                d.deferred.lock().unwrap().remove(&root);
            }
            // Rounds until this peer has nothing more for us (nodes reveal more wants).
            let mut progressed = false;
            for n in 0..64 {
                if lanes.is_empty() {
                    d.source_failed(&root, &hint.peer);
                    break;
                }
                step(format!("round {} at <{peer_hex}> over {} link(s)", n + 1, lanes.len()), &hint.peer);
                let mut wants = store.wants(&root, SEEK_ROUND_CHUNKS * lanes.len()).map_err(|e| e.to_string())?;
                if nodes_only {
                    wants.retain(|w| w.node);
                }
                if wants.is_empty() {
                    break;
                }
                let t0 = Instant::now();
                // One slice of the wanted chunks per link, all at once.
                let per = wants.len().div_ceil(lanes.len());
                let slices: Vec<(usize, Vec<(vork_core::Cid, vork_core::Seed)>)> =
                    wants.chunks(per).enumerate().map(|(k, s)| (k * per, s.iter().map(|w| (w.cid, w.seed)).collect())).collect();
                let rounds = futures_util::future::join_all(
                    slices.iter().zip(&lanes).map(|((_, pairs), (lane, _))| seek_round(&d.transport, lane.link, pairs, d.private_requests, Duration::from_secs(60))),
                )
                .await;
                let (mut asked, mut held, mut bytes) = (0, 0, 0u64);
                let mut got: Vec<(Want, Vec<u8>, Vec<u8>)> = Vec::new();
                let mut failed = Vec::new();
                let mut own_dead = false;
                for (k, ((offset, _), r)) in slices.iter().zip(rounds).enumerate() {
                    match r {
                        Ok(round) => {
                            asked += round.asked;
                            held += round.held;
                            bytes += round.got.iter().map(|(_, ct, _)| ct.len() as u64).sum::<u64>();
                            got.extend(round.got.into_iter().map(|(i, ct, pt)| (wants[offset + i], ct, pt)));
                        }
                        Err(e) => {
                            // A link the other end (or Reticulum) already closed: not the source's fault.
                            let dead = e.contains("NoSuchLink") || e.contains("LinkClosed");
                            if k == 0 && dead && !reopened {
                                own_dead = true;
                            } else {
                                eprintln!("seeker: {}: <{peer_hex}>: {e}", lanes[k].1);
                            }
                            failed.push(k);
                        }
                    }
                }
                for k in failed.into_iter().rev() {
                    let (lane, name) = lanes.remove(k);
                    if k == 0 {
                        d.drop_lane(&hint.peer, &lane, &name);
                    } else {
                        d.transport.close(lane.link);
                    }
                }
                if own_dead {
                    reopened = true;
                    if let Ok(l) = d.lane_link(&hint.peer, lane_name).await {
                        lanes.insert(0, (l, lane_name.to_string()));
                        if got.is_empty() {
                            continue; // the same chunks, over the new link
                        }
                    }
                }
                if asked > 0 {
                    d.saw_holding(&root, &hint.peer, asked, held);
                }
                let _ = store.record_transfer(&hint.peer, bytes, t0.elapsed().as_millis() as u64);
                if got.is_empty() {
                    if lanes.is_empty() {
                        d.source_failed(&root, &hint.peer);
                    }
                    break;
                }
                progressed = true;
                arrived_many(store, &root, &got)?;
            }
            store.hint_result(&root, &hint.peer, progressed, now_ms()).map_err(|e| e.to_string())?;
            expand_local(store, &root)?;
            if store.wants(&root, 1).map_err(|e| e.to_string())?.is_empty() {
                store.finish_file(&root).map_err(|e| e.to_string())?;
                d.deferred.lock().unwrap().remove(&root);
                store.need_file(&file).map_err(|e| e.to_string())?;
                serve_if_kept(d, &file)?;
                d.upkeep_wake.notify_one();
                println!("seeker: {root} complete");
                break;
            }
        }
    }
    Ok(())
}

/// Stores an arrived chunk (cache tier: it's for reading, never served on)
/// and, for a manifest node, turns its children into wants.
fn arrived(store: &SlabStore, root: &vork_core::Cid, want: &Want, ct: &[u8], pt: &[u8]) -> Result<(), String> {
    match store.insert(&want.cid, ct, tier::CACHE) {
        Ok(_) | Err(vork_store::StoreError::Full(_)) => {}
        Err(e) => return Err(e.to_string()),
    }
    if want.node {
        let node = if want.cid == *root { decode_root(pt, want.span) } else { decode_node(pt, want.span) }
            .map_err(|e| e.to_string())?;
        let children: Vec<Want> = node
            .entries
            .iter()
            .filter(|c| store.tier(&c.cid).ok().flatten().is_none())
            .map(|c| Want { cid: c.cid, seed: c.seed, span: c.span, node: !node.leaf })
            .collect();
        store.add_wants(root, &children).map_err(|e| e.to_string())?;
    }
    store.satisfied(root, &want.cid).map_err(|e| e.to_string())
}

/// A round's arrivals at once: the chunks stored in one batch (cache tier),
/// manifest nodes expanded into one set of new wants, and the wants met in
/// one transaction; one at a time, every chunk cost three index commits.
fn arrived_many(store: &SlabStore, root: &vork_core::Cid, got: &[(Want, Vec<u8>, Vec<u8>)]) -> Result<(), String> {
    let chunks: Vec<(vork_core::Cid, Vec<u8>)> = got.iter().map(|(w, ct, _)| (w.cid, ct.clone())).collect();
    match store.insert_batch(&chunks, tier::CACHE) {
        Ok(_) | Err(vork_store::StoreError::Full(_)) => {}
        Err(e) => return Err(e.to_string()),
    }
    let mut children = Vec::new();
    for (want, _, pt) in got.iter().filter(|(w, _, _)| w.node) {
        let node = if want.cid == *root { decode_root(pt, want.span) } else { decode_node(pt, want.span) }.map_err(|e| e.to_string())?;
        children.extend(
            node.entries
                .iter()
                .filter(|c| store.tier(&c.cid).ok().flatten().is_none())
                .map(|c| Want { cid: c.cid, seed: c.seed, span: c.span, node: !node.leaf }),
        );
    }
    if !children.is_empty() {
        store.add_wants(root, &children).map_err(|e| e.to_string())?;
    }
    let met: Vec<vork_core::Cid> = got.iter().map(|(w, _, _)| w.cid).collect();
    store.satisfied_many(root, &met).map_err(|e| e.to_string())
}

/// Satisfies wants whose chunks are already local (expanding local nodes).
fn expand_local(store: &SlabStore, root: &vork_core::Cid) -> Result<(), String> {
    loop {
        let mut progressed = false;
        for want in store.wants(root, 4096).map_err(|e| e.to_string())? {
            if let Ok(Some(ct)) = store.fetch(&want.cid)
                && let Ok(pt) = open(&want.cid, &want.seed, &ct)
            {
                arrived(store, root, &want, &ct, &pt)?;
                progressed = true;
            }
        }
        if !progressed {
            return Ok(());
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Walks the manifest using only the local store.
fn local_status(store: &SlabStore, file: &FileRef) -> Status {
    let mut status = Status { size: file.size, total_chunks: Some(0), ..Default::default() };
    let mut level = vec![NodeEntry { cid: file.root, seed: file.seed, span: file.size }];
    while !level.is_empty() {
        let mut next = Vec::new();
        for e in level {
            let is_root = e.cid == file.root;
            let node = store
                .fetch(&e.cid)
                .ok()
                .flatten()
                .and_then(|ct| open(&e.cid, &e.seed, &ct).ok())
                .and_then(|pt| if is_root { decode_root(&pt, e.span) } else { decode_node(&pt, e.span) }.ok());
            match node {
                Some(n) if n.leaf => {
                    for c in &n.entries {
                        status.total_chunks = status.total_chunks.map(|t| t + 1);
                        if store.tier(&c.cid).ok().flatten().is_some() {
                            status.local_chunks += 1;
                        }
                    }
                }
                Some(n) => next.extend(n.entries),
                None => {
                    status.missing_nodes += 1;
                    status.total_chunks = None;
                }
            }
        }
        level = next;
    }
    status
}



#[cfg(test)]
mod write_session_tests {
    use super::*;

    fn session(base_len: u64) -> WriteSession {
        let path = std::env::temp_dir().join(format!("vork-spool-test-{}-{base_len}", std::process::id()));
        let spool = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        WriteSession {
            ns: "t".into(),
            id: [0; 16],
            base: None,
            base_len,
            spool,
            path,
            extents: Default::default(),
            size: base_len,
            started: Instant::now(),
        }
    }

    /// Overlapping and adjacent writes merge; unwritten parts come from the
    /// base up to its (possibly truncated) end, then zeros.
    #[test]
    fn pieces_follow_writes_and_truncation() {
        let mut s = session(100);
        s.write_at(10, &[1; 10]).unwrap();
        s.write_at(15, &[2; 10]).unwrap(); // overlaps
        s.write_at(25, &[3; 5]).unwrap(); // adjacent
        assert_eq!(s.extents.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(), [(10, 30)]);
        assert_eq!(s.pieces(0..100), [(0..10, Piece::Base), (10..30, Piece::Spool), (30..100, Piece::Base)]);
        s.write_at(150, &[4; 10]).unwrap(); // past the end: a hole of zeros
        assert_eq!(s.size, 160);
        assert_eq!(
            s.pieces(90..160),
            [(90..100, Piece::Base), (100..150, Piece::Zero), (150..160, Piece::Spool)]
        );
        s.truncate(20); // cuts the base and the write
        assert_eq!(s.pieces(0..1000), [(0..10, Piece::Base), (10..20, Piece::Spool)]);
        s.write_at(40, &[5; 2]).unwrap(); // grows again: no base bytes come back
        assert_eq!(s.pieces(0..42), [(0..10, Piece::Base), (10..20, Piece::Spool), (20..40, Piece::Zero), (40..42, Piece::Spool)]);
        // The stream gives exactly those bytes.
        let mut r = SessionReader {
            pieces: s.pieces(10..42).into(),
            spool: s.spool.try_clone().unwrap(),
            base: None,
            store: Arc::new(SlabStore::open(std::env::temp_dir().join(format!("vork-spool-store-{}", std::process::id()))).unwrap()),
        };
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut out).unwrap();
        let mut want = vec![1u8; 5];
        want.extend([2u8; 5]);
        want.extend([0u8; 20]);
        want.extend([5u8; 2]);
        assert_eq!(out, want);
        let _ = std::fs::remove_file(&s.path);
    }
}

#[cfg(test)]
mod authorize_tests {
    use super::*;

    fn scope(namespaces: &[&str]) -> AppScope {
        let namespaces: Vec<String> = namespaces.iter().map(|n| n.to_string()).collect();
        let app = vork_store::App { name: "t".into(), token_hash: [0; 32], namespaces: namespaces.clone(), write: false, exe: None, device: None, keys: vec![] };
        AppScope { name: "t".into(), namespaces, write: false, app }
    }

    fn open(libs: &[&str]) -> Request {
        Request::ViewOpen {
            libraries: libs.iter().map(|n| n.to_string()).collect(),
            terms: vec![],
            order: vec![],
            keys: vec![],
            blocks: false,
            window: libvork::WindowSpec::Start { pos: 0, len: 10 },
        }
    }

    /// Views need read rights on every library, also when named by id.
    #[test]
    fn views_need_read_on_their_libraries() {
        let dir = std::env::temp_dir().join(format!("vorkd-authorize-views-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SlabStore::open(&dir).unwrap();
        let views = views::Views::new();
        let none = |_: u64| None;
        let only_a = scope(&["a"]);
        assert!(authorize_in(&views, &none, &only_a, &open(&["a"])).is_ok());
        assert!(authorize_in(&views, &none, &only_a, &open(&["a", "b"])).is_err());
        // Another's view over b, reached by its id: refused for every form.
        store.set_ns_info("b", &[1; 32], &[2; 32]).unwrap();
        let Response::View { view, .. } = views.open(&store, open(&["b"]), &|_| true).unwrap() else { panic!() };
        let w = libvork::WindowSpec::Start { pos: 0, len: 1 };
        for req in [
            Request::ViewRead { view, window: w.clone() },
            Request::ViewWait { view, version: 1, window: w.clone(), timeout_ms: 0 },
            Request::ViewClose { view },
            Request::GroupRead { view, window: w.clone() },
            Request::GroupClose { view },
        ] {
            assert!(authorize_in(&views, &none, &only_a, &req).is_err(), "{req:?}");
        }
        assert!(authorize_in(&views, &none, &scope(&["b"]), &Request::ViewRead { view, window: w }).is_ok());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod change_count_tests {
    use super::*;

    /// A library round outlives the daemon's runtime (its own thread and
    /// runtime): stopping ends it at its next wait, without a timer panic,
    /// and its marker names it while it runs.
    #[test]
    fn a_round_ends_when_stopping_without_a_panic() {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let main = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let (s2, started) = (stop.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let st2 = started.clone();
        let handle = main.block_on(async move {
            round_on_own_thread(
                "test round",
                move || {
                    let st = st2.clone();
                    async move {
                        st.store(true, std::sync::atomic::Ordering::SeqCst);
                        loop {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                },
                move || s2.load(std::sync::atomic::Ordering::SeqCst),
            )
        });
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(still_busy().contains("test round"));
        main.shutdown_timeout(Duration::from_millis(0));
        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(handle.join().is_ok(), "the round panicked");
        assert!(!still_busy().contains("test round"));
    }

    #[test]
    fn the_mirrored_count_never_goes_back() {
        let mut counts = HashMap::new();
        raise_count(&mut counts, "p", 6);
        // An older change's wake-up, arriving after a newer one's.
        raise_count(&mut counts, "p", 5);
        assert_eq!(counts.get("p"), Some(&6));
        raise_count(&mut counts, "p", 7);
        assert_eq!(counts.get("p"), Some(&7));
    }
}

#[cfg(test)]
// The `TIMED` guards are held across awaits on purpose: they only keep
// tests apart.
#[allow(clippy::await_holding_lock)]
mod merge_tests {
    use super::*;

    /// Tests that measure a wait take this exclusively; tests that load the
    /// disk and CPU for seconds take it shared: a wait measured beside them
    /// measures them.
    static TIMED: std::sync::RwLock<()> = std::sync::RwLock::new(());

    fn timed() -> std::sync::RwLockWriteGuard<'static, ()> {
        TIMED.write().unwrap_or_else(|e| e.into_inner())
    }

    fn heavy() -> std::sync::RwLockReadGuard<'static, ()> {
        TIMED.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Batches end at `BATCH_COMMITS` commits or `BATCH_OPS` operations,
    /// and always take one commit, however large.
    #[test]
    fn batches_are_bounded_by_commits_and_operations() {
        assert!(batches(std::iter::empty()).is_empty());
        assert_eq!(batches(std::iter::repeat_n(1, BATCH_COMMITS + 1)), vec![0..BATCH_COMMITS, BATCH_COMMITS..BATCH_COMMITS + 1]);
        let half = BATCH_OPS / 2;
        assert_eq!(batches([half, half, 1, BATCH_OPS * 3, 1].into_iter()), vec![0..2, 2..3, 3..4, 4..5]);
    }

    /// ADR-0042 §14 through vorkd's own path: while one thread catches a
    /// library up on a long chain (in its merging turn, batch by batch),
    /// an own write that comes meanwhile waits for one batch, not the rest.
    #[test]
    fn own_write_waits_one_batch_of_a_catch_up() {
        let _g = timed();
        use std::time::Duration;
        const CREATOR: [u8; 32] = [7; 32];
        const OWN: [u8; 32] = [9; 32];
        const T0: u64 = 1_700_000_000_000;
        let id = |n: u64| -> RecordId { [&n.to_be_bytes()[..], &[0xa5; 8]].concat().try_into().unwrap() };
        let pending = |writer: [u8; 32], seq: u64, time_ms: u64, ops: Vec<Op>| Pending {
            writer,
            seq,
            cid: Cid::of(&[&writer[..], &seq.to_be_bytes()].concat()),
            time_ms,
            root: FileRef { root: Cid::of(b""), seed: vork_core::Seed([0; 32]), size: 0 },
            ops: ops.len(),
            commit: Some(Arc::new(WriterCommit { seq, time_ms, ops })),
        };
        // A sync's catch-up: four full batches, each record with a large value.
        let per = (BATCH_OPS / BATCH_COMMITS) as u64;
        let total = 4 * BATCH_COMMITS as u64;
        let long: Vec<Pending> = (1..=total)
            .map(|seq| pending(CREATOR, seq, T0 + seq, (0..per).map(|i| Op::Set(id(seq * per + i), "v".into(), Value::Str("x".repeat(2_000)))).collect()))
            .collect();
        let own = vec![pending(OWN, 1, T0 + total + 1, vec![Op::Set([0xee; 16], "title".into(), Value::Str("mine".into()))])];
        let grant = ((T0 - 1, CREATOR, 0, 0), Op::Grant(OWN, vec![Right::Write]));

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SlabStore::open(dir.path()).unwrap());
        let merging = Arc::new(startup::OneAtATime::new("merging"));
        let cache = Arc::new(Mutex::new(NsCache { control: Some(Control::new(&CREATOR, vec![grant], None)), ..Default::default() }));
        let read = |_: &Pending| None;
        let sync = {
            let (store, merging, cache) = (store.clone(), merging.clone(), cache.clone());
            std::thread::spawn(move || {
                let mut turn = merging.enter("lib");
                let mut out = CaughtUp::default();
                apply_pending(&store, "lib", &CREATOR, &mut turn, &cache, long, None, read, |_, _| {}, &mut out).unwrap();
                out
            })
        };
        while !merging.busy("lib") {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50)); // a batch is under way
        let began = Instant::now();
        let mut turn = merging.enter("lib");
        let mut out = CaughtUp::default();
        apply_pending(&store, "lib", &CREATOR, &mut turn, &cache, own, None, read, |_, _| {}, &mut out).unwrap();
        drop(turn);
        let waited = began.elapsed();
        let synced = sync.join().unwrap();
        assert!(!out.rebuild && !out.held_back && !synced.rebuild && !synced.held_back);
        assert!(waited <= vork_store::BATCH_TIME + Duration::from_secs(1), "the own write waited {waited:?}");
        assert!(store.get_record("lib", &[0xee; 16]).unwrap().is_some(), "the own write is in the view");
        let e = cache.lock().unwrap();
        assert_eq!(e.applied.get(&CREATOR).map(|a| a.0), Some(total), "the catch-up went on to its end");
        assert_eq!(e.applied.get(&OWN).map(|a| a.0), Some(1));
        let meta = store.merge_meta("lib").unwrap().unwrap();
        assert_eq!(meta.applied.get(&CREATOR).map(|a| a.0), Some(total));
        assert!(store.get_record("lib", &id(total * per)).unwrap().is_some(), "the last commit is in the view");
    }

    /// A daemon on a store in `dir`, on a stand-in for the vØrk node that
    /// greets and then answers nothing (merging and writing need no network).
    async fn test_daemon(dir: &std::path::Path) -> Arc<Daemon> {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let hello = vork_api::FromNode::Hello { version: vork_api::VERSION, address: [1; 16] }.encode();
            vork_api::write_frame(&mut w, &hello).await.unwrap();
            while vork_api::read_frame(&mut r).await.is_ok() {}
            drop(w);
        });
        let (net, _) = Net::over(ours).await.unwrap();
        let store = Arc::new(SlabStore::open(dir).unwrap());
        let args = Args { store: dir.to_path_buf(), device: "test".into(), ..default_args() };
        Arc::new(new_daemon(store, net, vork_storage_net::node::DestinationHash::new([1; 16]), &[3; 64], &args))
    }

    /// Publishes `n` commits of another writer (granted `write`) into `ns`'s
    /// chains without merging them, as a sync's fetch leaves them.
    async fn foreign_chain(d: &Daemon, ns: &str, seed: [u8; 32], n: u64, per: u64) {
        let addr = current_addr(d, ns).unwrap();
        let name = "foreign-test";
        d.store.create_channel(name, seed, addr.read_key).unwrap();
        d.store.set_member_channel(name, &addr.ns_id()).unwrap();
        let not_before = applied_after(d, ns);
        for seq in 1..=n {
            let ops = (0..per).map(|i| Op::Set(foreign_id(seq * per + i), "v".into(), Value::Str("x".repeat(1_000)))).collect();
            publish_channel(d, name, OpsFile { ops }.encode(), false, not_before).await.unwrap();
        }
        let c = d.store.own_channel(name).unwrap().unwrap();
        let writer = ChannelKey::from_secrets(seed, addr.read_key).writer();
        d.store.set_writer_head(&addr.ns_id(), &vork_store::WriterHead { writer, head: c.head.clone(), commit: c.last.unwrap() }).unwrap();
        d.store.remove_own_channel(name).unwrap();
    }

    /// Publishes commits of the writer of `seed` into `ns`'s chains (going
    /// on from its head here) without merging them, as a sync's fetch
    /// leaves them, each stamped no earlier than `not_before`.
    async fn fetched(d: &Daemon, ns: &str, seed: [u8; 32], commits: Vec<Vec<Op>>, not_before: u64) {
        let addr = current_addr(d, ns).unwrap();
        let name = "fetched-test";
        let key = ChannelKey::from_secrets(seed, addr.read_key);
        d.store.create_channel(name, seed, addr.read_key).unwrap();
        if key.writer() != addr.writer {
            d.store.set_member_channel(name, &addr.ns_id()).unwrap();
        }
        if let Some(h) = d.store.writer_heads(&addr.ns_id()).unwrap().into_iter().find(|h| h.writer == key.writer()) {
            let mut c = d.store.own_channel(name).unwrap().unwrap();
            c.seq = Head::decode(&h.head).unwrap().seq;
            c.last = Some(h.commit);
            c.head = h.head.clone();
            d.store.update_own_channel(&c).unwrap();
        }
        for ops in commits {
            publish_channel(d, name, OpsFile { ops }.encode(), false, not_before).await.unwrap();
        }
        let c = d.store.own_channel(name).unwrap().unwrap();
        d.store.set_writer_head(&addr.ns_id(), &vork_store::WriterHead { writer: key.writer(), head: c.head.clone(), commit: c.last.unwrap() }).unwrap();
        d.store.remove_own_channel(name).unwrap();
    }

    const CREATOR_SEED: [u8; 32] = [0x31; 32];
    const MEMBER_IDENTITY: [u8; 64] = [0x64; 64];

    /// Library `ns` made by another node (its first commit granting this
    /// node `write`), joined here as a member and merged: this node's writer.
    async fn member_library(d: &Daemon, ns: &str, read_key: [u8; 32]) -> [u8; 32] {
        let creator = ChannelKey::from_secrets(CREATOR_SEED, read_key).writer();
        let seed: [u8; 32] = MEMBER_IDENTITY[32..].try_into().unwrap();
        let own = ChannelKey::from_secrets(seed, read_key).writer();
        d.store.set_ns_info(ns, &creator, &read_key).unwrap();
        d.store.set_ns_identity(ns, &MEMBER_IDENTITY).unwrap();
        d.store.create_channel(&ns_channel(ns), seed, read_key).unwrap();
        d.store.set_member_channel(&ns_channel(ns), &ChannelAddr { writer: creator, read_key }.ns_id()).unwrap();
        fetched(d, ns, CREATOR_SEED, vec![vec![Op::Set([0xc0; 16], "title".into(), Value::Str("theirs".into()))]], 0).await;
        materialize(d, ns).unwrap();
        own
    }

    /// A grant fetched by a sync and not merged yet lets the own write go
    /// out (it was refused: "its grant hasn't reached it").
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_grant_just_fetched_lets_the_write_go() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let own = member_library(&d, "lib", [0x11; 32]).await;
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Grant(own, vec![Right::Write])]], 0).await;
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some());
    }

    /// ADR-0017's clock: a grant from a node whose clock is ahead of this
    /// one's, fetched and not merged yet: the own write is stamped after it
    /// (else every node ignores it, stamped before its writer's grant).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_write_is_stamped_after_a_grant_just_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let own = member_library(&d, "lib", [0x11; 32]).await;
        let ahead = now_ms() + 10 * 60_000;
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Grant(own, vec![Right::Write])]], ahead).await;
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write counts");
        let own_time = d.store.merge_meta("lib").unwrap().unwrap().applied[&own].1;
        assert!(own_time > ahead, "stamped {own_time}, the grant {ahead}");
    }

    /// A rekey fetched and not merged yet: the own write goes out under the
    /// new read key, not the old one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_write_takes_a_rekey_just_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let old_key = [0x11; 32];
        let own = member_library(&d, "lib", old_key).await;
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Grant(own, vec![Right::Write])]], 0).await;
        materialize(&d, "lib").unwrap();
        let new_key = [0x22; 32];
        let wrapped = keywrap::wrap(&keywrap::public(&MEMBER_IDENTITY), &new_key, [5; 32], [6; 16]);
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Rekey(1, vec![(own, wrapped)])]], 0).await;
        let seq = write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        let ns_id = ChannelAddr { writer: ChannelKey::from_secrets(CREATOR_SEED, old_key).writer(), read_key: old_key }.ns_id();
        let head = d.store.key_head(&ns_id, &own, &vork_core::channel::key_id(&new_key)).unwrap().map(|h| Head::decode(&h).unwrap().seq);
        assert_eq!(head, Some(seq), "the write's head is under the new key");
    }

    /// A revoke of this node fetched and not merged yet: the own write is
    /// refused, as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_write_is_refused_after_a_revoke_just_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let own = member_library(&d, "lib", [0x11; 32]).await;
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Grant(own, vec![Right::Write])]], 0).await;
        materialize(&d, "lib").unwrap();
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Revoke(own)]], 0).await;
        let r = write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await;
        assert!(r.as_ref().is_err_and(|e| e.contains("revoked")), "{r:?}");
    }

    /// The writer granted `write` in an own library "lib", for `seed`.
    async fn granted_writer(d: &Daemon, seed: [u8; 32]) -> [u8; 32] {
        write_ops(d, "lib", vec![Op::Set([0xe0; 16], "title".into(), Value::Str("first".into()))]).await.unwrap();
        let foreign = ChannelKey::from_secrets(seed, current_addr(d, "lib").unwrap().read_key).writer();
        write_ops(d, "lib", vec![Op::Grant(foreign, vec![Right::Write])]).await.unwrap();
        foreign
    }

    /// An own write while a sync's catch-up is under way reads no
    /// operations file the catch-up's walk has read: their control is held
    /// already.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_own_write_rereads_nothing_a_sync_walked() {
        let _g = heavy();
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = granted_writer(&d, seed).await;
        let per = 1_000u64;
        let n = 3 * BATCH_OPS as u64 / per;
        foreign_chain(&d, "lib", seed, n, per).await;
        let sync = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || materialize(&d, "lib").map(|_| ()))
        };
        // The catch-up has walked (its first batch is in).
        let in_cache = |d: &Daemon| ns_entry(d, "lib").lock().unwrap().applied.get(&foreign).map_or(0, |a| a.0);
        while in_cache(&d) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let before = counts::get(&counts::OPS_READS);
        merge(&d, "lib", true).unwrap();
        let read = counts::get(&counts::OPS_READS) - before;
        sync.await.unwrap().unwrap();
        assert_eq!(read, 0, "the own write read {read} operations file(s) again");
    }

    /// A misdated commit fetched by a sync: an own write doesn't rebuild
    /// the library in its turn (it waits for one batch); the next full
    /// merge does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_write_leaves_a_rebuild_to_the_next_merge() {
        let _g = timed();
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = granted_writer(&d, seed).await;
        // A library a rebuild takes long over.
        let per = 1_000u64;
        let n = 3 * BATCH_OPS as u64 / per;
        foreign_chain(&d, "lib", seed, n, per).await;
        materialize(&d, "lib").unwrap();
        let ahead = now_ms() + 2 * MAX_CLOCK_AHEAD_MS;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(per), "v".into(), Value::Str("ahead".into()))]], ahead).await;
        let foreign_applied = |d: &Daemon| d.store.merge_meta("lib").unwrap().unwrap().applied.get(&foreign).map_or(0, |a| a.0);
        let rebuilds = counts::get(&counts::REBUILDS);
        let began = Instant::now();
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        let waited = began.elapsed();
        assert!(waited <= vork_store::BATCH_TIME + Duration::from_secs(1), "the own write waited {waited:?}");
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds, "the own write rebuilt");
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view");
        assert_eq!(foreign_applied(&d), n);
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "the next merge rebuilt");
        assert_eq!(foreign_applied(&d), n + 1, "past the misdated commit");
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view");
        let v = d.store.get_record("lib", &foreign_id(per)).unwrap().unwrap().attrs.get("v").cloned();
        assert_ne!(v, Some(Value::Str("ahead".into())), "the misdated commit doesn't count");
    }

    /// After a rebuild that dropped a writer's misdated last commit, its
    /// applied point (the checkpoint frontier) is the last commit at its own
    /// time, as before; the last accepted time is kept beside it, so that
    /// writer's next commit (dated normally) applies without another
    /// rebuild, and own writes aren't stamped after the misdated time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_goes_on_from_the_last_accepted_time() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = granted_writer(&d, seed).await;
        let set = |n: u64, v: &str| vec![Op::Set(foreign_id(n), "v".into(), Value::Str(v.into()))];
        fetched(&d, "lib", seed, vec![set(1, "one")], 0).await;
        materialize(&d, "lib").unwrap();
        let one = d.store.merge_meta("lib").unwrap().unwrap().applied[&foreign].1;
        let ahead = now_ms() + 2 * MAX_CLOCK_AHEAD_MS;
        fetched(&d, "lib", seed, vec![set(2, "ahead")], ahead).await;
        let head = d.store.writer_heads(&current_addr(&d, "lib").unwrap().ns_id()).unwrap().into_iter().find(|h| h.writer == foreign).unwrap().commit.0;
        let rebuilds = counts::get(&counts::REBUILDS);
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "the misdated commit rebuilt the library");
        let meta = d.store.merge_meta("lib").unwrap().unwrap();
        assert_eq!(meta.applied[&foreign], (2, ahead, head), "the applied point is the last commit, at its own time, as before");
        assert_eq!(meta.accepted.get(&foreign), Some(&(2, one)), "the last accepted time, kept beside it");
        assert!(d.store.get_record("lib", &foreign_id(2)).unwrap().is_none());
        fetched(&d, "lib", seed, vec![set(3, "three")], 0).await;
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "the next commit applied without a rebuild");
        assert!(d.store.get_record("lib", &foreign_id(3)).unwrap().is_some());
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "the own write applied without a rebuild");
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write counts");
        let own = own_writer(&d, "lib").unwrap();
        assert!(d.store.merge_meta("lib").unwrap().unwrap().applied[&own].1 < ahead, "the own write isn't stamped after the misdated commit");
    }

    /// A checkpoint made after a rebuild that dropped a misdated last
    /// commit is the one the in-memory path (`State::build`, frontier at
    /// each chain's last commit and its time) makes for the same history,
    /// byte for byte, and it checks against that history.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkpoint_after_a_misdated_commit_is_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        granted_writer(&d, seed).await;
        let set = |n: u64, v: &str| vec![Op::Set(foreign_id(n), "v".into(), Value::Str(v.into()))];
        fetched(&d, "lib", seed, vec![set(1, "one"), vec![Op::Delete(foreign_id(1))]], 0).await;
        materialize(&d, "lib").unwrap();
        fetched(&d, "lib", seed, vec![set(2, "ahead")], now_ms() + 2 * MAX_CLOCK_AHEAD_MS).await;
        ns_entry(&d, "lib").lock().unwrap().since_checkpoint = CHECKPOINT_EVERY;
        materialize(&d, "lib").unwrap();
        let file = d.store.ns_checkpoint("lib").unwrap().expect("a checkpoint");
        let made = manifest::read_all(&*d.store, &file).unwrap();
        // The in-memory path, for the same history.
        let addr = current_addr(&d, "lib").unwrap();
        let (_, _, walked) = chains(&d, "lib", true).unwrap();
        let frontier: Vec<Frontier> = walked
            .iter()
            .map(|(w, c)| {
                let (seq, cid, wc) = c.last().unwrap();
                Frontier { writer: *w, seq: *seq, time_ms: wc.time_ms, commit: *cid }
            })
            .collect();
        let plain: std::collections::BTreeMap<[u8; 32], Vec<WriterCommit>> =
            walked.iter().map(|(w, c)| (*w, c.iter().map(|(_, _, wc)| (**wc).clone()).collect())).collect();
        let state = State::build(&addr.writer, &plain, now_ms());
        let mut pinned = vork_store::TrackedPinned::new(&d.store);
        let old = Checkpoint::save(&mut pinned, &state_secret(&addr.read_key), &state, frontier).unwrap();
        assert!(made == old.encode(), "the checkpoint differs from the in-memory path's");
        let (ok, said) = verify_checkpoint(&d, "lib").unwrap();
        assert!(ok, "{said}");
    }

    /// A writer whose last commit is misdated ahead can still send one
    /// stamped before a later delete (its next commit is checked against its
    /// last accepted one): a checkpoint keeps that tombstone in the state,
    /// and the writer's next commit setting the record leaves it deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_misdated_commit_keeps_tombstones_its_writer_could_precede() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let (seed_b, seed_c) = ([0x42; 32], [0x43; 32]);
        granted_writer(&d, seed_b).await;
        let c = ChannelKey::from_secrets(seed_c, current_addr(&d, "lib").unwrap().read_key).writer();
        write_ops(&d, "lib", vec![Op::Grant(c, vec![Right::Write])]).await.unwrap();
        let r = foreign_id(1);
        let set = |v: &str| vec![Op::Set(r, "v".into(), Value::Str(v.into()))];
        // B sets the record now; C deletes it an hour ahead (accepted).
        fetched(&d, "lib", seed_b, vec![set("one")], 0).await;
        fetched(&d, "lib", seed_c, vec![vec![Op::Delete(r)]], now_ms() + 3_600_000).await;
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &r).unwrap().is_none());
        // B's next is misdated (dropped); an own write goes past the delete.
        fetched(&d, "lib", seed_b, vec![vec![Op::Set(foreign_id(2), "v".into(), Value::Str("ahead".into()))]], now_ms() + 2 * MAX_CLOCK_AHEAD_MS).await;
        materialize(&d, "lib").unwrap();
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        ns_entry(&d, "lib").lock().unwrap().since_checkpoint = CHECKPOINT_EVERY;
        materialize(&d, "lib").unwrap();
        assert!(d.store.ns_checkpoint("lib").unwrap().is_some(), "a checkpoint");
        assert!(d.store.state_record("lib", &r).unwrap().is_some_and(|s| s.deleted.is_some()), "the tombstone is still in the state");
        let (ok, said) = verify_checkpoint(&d, "lib").unwrap();
        assert!(ok, "{said}");
        // B's next commit, dated now: after its last accepted one, before the delete.
        fetched(&d, "lib", seed_b, vec![set("back")], 0).await;
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &r).unwrap().is_none(), "the record stays deleted");
    }

    /// A control operation fetched with a stamp older than data applied (a
    /// late one, which needs a rebuild) and nothing that affects this
    /// node's write: the own write leaves the rebuild to the next merge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_write_leaves_a_late_control_rebuild_to_the_next_merge() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let (seed_a, seed_b) = ([0x42; 32], [0x43; 32]);
        granted_writer(&d, seed_a).await;
        let b = ChannelKey::from_secrets(seed_b, current_addr(&d, "lib").unwrap().read_key).writer();
        write_ops(&d, "lib", vec![Op::Grant(b, vec![Right::Write])]).await.unwrap();
        // Data ten minutes ahead (a clock ahead, within a day): applied.
        let ahead = now_ms() + 10 * 60_000;
        fetched(&d, "lib", seed_a, vec![vec![Op::Set(foreign_id(1), "v".into(), Value::Str("ahead".into()))]], ahead).await;
        materialize(&d, "lib").unwrap();
        // B's control, stamped now: older than that data.
        fetched(&d, "lib", seed_b, vec![vec![Op::Node([7; 16])]], 0).await;
        let rebuilds = counts::get(&counts::REBUILDS);
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds, "the own write rebuilt");
        assert!(ns_entry(&d, "lib").lock().unwrap().rebuild_due, "left for the next merge");
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view");
        let merged = materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "the next merge rebuilt");
        assert_eq!(merged.nodes.get(&b), Some(&[7; 16]), "B's control counts after it");
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some());
    }

    /// How long own writes wait with many small commits of another writer
    /// fetched and not merged: the first reads each for its control, the
    /// next only what came since (ADR-0042 §14's one exception, measured:
    /// `cargo test --release -p vork-storage-node --bin vorkd
    /// control_scan_waits -- --ignored --nocapture`; VORK_SCAN_COMMITS
    /// commits, 5,000 by default).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "a measurement, minutes to set up"]
    async fn control_scan_waits() {
        let n: u64 = std::env::var("VORK_SCAN_COMMITS").ok().and_then(|v| v.parse().ok()).unwrap_or(5_000);
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        write_ops(&d, "lib", vec![Op::Set([0xe0; 16], "title".into(), Value::Str("first".into()))]).await.unwrap();
        let seed = [0x42; 32];
        let foreign = ChannelKey::from_secrets(seed, current_addr(&d, "lib").unwrap().read_key).writer();
        write_ops(&d, "lib", vec![Op::Grant(foreign, vec![Right::Write])]).await.unwrap();
        let commits = (1..=n).map(|i| vec![Op::Set(foreign_id(i), "v".into(), Value::Str("x".repeat(100)))]).collect();
        fetched(&d, "lib", seed, commits, applied_after(&d, "lib")).await;
        for (i, rec) in [[0xe1; 16], [0xe2; 16], [0xe3; 16]].into_iter().enumerate() {
            let began = Instant::now();
            write_ops(&d, "lib", vec![Op::Set(rec, "title".into(), Value::Str("mine".into()))]).await.unwrap();
            println!("own write {} with {n} foreign commits unmerged: {:?}", i + 1, began.elapsed());
        }
    }

    /// ADR-0042 §5: a rebuild streams the chains, a batch at a time; it
    /// never holds them whole (here three batches' worth of operations).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_holds_one_batch_at_a_time() {
        let _g = heavy();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = granted_writer(&d, seed).await;
        let per = 1_000u64;
        let n = 3 * BATCH_OPS as u64 / per;
        foreign_chain(&d, "lib", seed, n, per).await;
        materialize(&d, "lib").unwrap();
        let ahead = now_ms() + 2 * MAX_CLOCK_AHEAD_MS;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(per), "v".into(), Value::Str("ahead".into()))]], ahead).await;
        let rebuilds = counts::get(&counts::REBUILDS);
        counts::REBUILD_HELD.with(|c| c.set(0));
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "the misdated commit rebuilt the library");
        let held = counts::get(&counts::REBUILD_HELD);
        assert!(held > 0 && held <= BATCH_OPS as u64, "the rebuild held {held} operations at once");
        assert_eq!(d.store.merge_meta("lib").unwrap().unwrap().applied[&foreign].0, n + 1);
        assert!(d.store.get_record("lib", &foreign_id(n * per)).unwrap().is_some());
        let v = d.store.get_record("lib", &foreign_id(per)).unwrap().unwrap().attrs.get("v").cloned();
        assert_eq!(v, Some(Value::Str("x".repeat(1_000))), "the misdated commit doesn't count");
    }

    /// An own library "lib" with a granted writer (`seed`) whose `n`
    /// commits of `per` operations are merged, and a checkpoint made of it.
    async fn checkpointed(d: &Daemon, seed: [u8; 32], n: u64, per: u64) -> [u8; 32] {
        let foreign = granted_writer(d, seed).await;
        foreign_chain(d, "lib", seed, n, per).await;
        ns_entry(d, "lib").lock().unwrap().since_checkpoint = CHECKPOINT_EVERY;
        materialize(d, "lib").unwrap();
        assert!(d.store.ns_checkpoint("lib").unwrap().is_some(), "a checkpoint");
        foreign
    }

    /// The checkpoint the in-memory path (`State::build`, frontier at each
    /// chain's last commit and its time) makes of `ns`'s chains held here,
    /// with `extra` added to that writer's last commit (a wrong one); its
    /// tree goes into the store, the library's checkpoint stays as it is.
    fn checkpoint_of_chains(d: &Daemon, ns: &str, extra: Option<([u8; 32], Op)>) -> Checkpoint {
        checkpoint_upto(d, ns, extra, &[])
    }

    /// [`checkpoint_of_chains`] with the writers in `upto` cut at that seq.
    fn checkpoint_upto(d: &Daemon, ns: &str, extra: Option<([u8; 32], Op)>, upto: &[([u8; 32], u64)]) -> Checkpoint {
        let addr = current_addr(d, ns).unwrap();
        let (_, _, mut walked) = chains(d, ns, true).unwrap();
        for (w, seq) in upto {
            walked.get_mut(w).unwrap().retain(|(s, _, _)| s <= seq);
        }
        let frontier: Vec<Frontier> = walked
            .iter()
            .map(|(w, c)| {
                let (seq, cid, wc) = c.last().unwrap();
                Frontier { writer: *w, seq: *seq, time_ms: wc.time_ms, commit: *cid }
            })
            .collect();
        let mut plain: std::collections::BTreeMap<[u8; 32], Vec<WriterCommit>> =
            walked.iter().map(|(w, c)| (*w, c.iter().map(|(_, _, wc)| (**wc).clone()).collect())).collect();
        if let Some((w, op)) = extra {
            plain.get_mut(&w).unwrap().last_mut().unwrap().ops.push(op);
        }
        let state = State::build(&addr.writer, &plain, now_ms());
        let mut pinned = vork_store::TrackedPinned::new(&d.store);
        let cp = Checkpoint::save(&mut pinned, &state_secret(&addr.read_key), &state, frontier).unwrap();
        pinned.flush().unwrap();
        cp
    }

    /// ADR-0042 §13: a newer checkpoint taken by a lazily held library joins
    /// the records of its leaves held here into the state, and the view
    /// shows them (it kept what it had before, stale).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_library_takes_a_newer_checkpoint_into_its_view() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let generation = d.store.merge_meta("lib").unwrap().unwrap().generation;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(10), "v".into(), Value::Str("newer".into()))]], 0).await;
        let newer = checkpoint_of_chains(&d, "lib", None);
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        let v = d.store.get_record("lib", &foreign_id(10)).unwrap().unwrap().attrs.get("v").cloned();
        assert_eq!(v, Some(Value::Str("newer".into())), "the view shows the newer checkpoint's record");
        let meta = d.store.merge_meta("lib").unwrap().unwrap();
        assert_eq!(meta.applied[&foreign].0, 6, "applied up to the newer checkpoint");
        // Not applied up to its frontier here: started from it (a join
        // would miss what the commits between did, a pruned delete).
        assert_ne!(meta.generation, generation, "started from the checkpoint");
        assert_eq!(d.store.state_record("lib", &foreign_id(10)).unwrap().unwrap().visible(foreign_id(10)).unwrap().attrs["v"], Value::Str("newer".into()));
        assert!(d.store.get_record("lib", &foreign_id(20)).unwrap().is_some(), "the rest stays");
    }

    /// A lazily held library applied up to a newer checkpoint's frontier
    /// joins its leaves held here into the state (no rebuild): what the
    /// leaves hold that the state lacks comes, with the view.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_library_joins_a_checkpoint_it_has_applied() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(10), "v".into(), Value::Str("newer".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        let (generation, applied) = {
            let m = d.store.merge_meta("lib").unwrap().unwrap();
            (m.generation, m.applied)
        };
        // A field the state lacks, in a leaf (as a leaf fetched later holds).
        let newer = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(foreign_id(20), "extra".into(), Value::Str("leaf".into())))));
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        let meta = d.store.merge_meta("lib").unwrap().unwrap();
        assert_eq!(meta.generation, generation, "joined into the state, not rebuilt");
        assert_eq!(meta.applied, applied);
        let r = d.store.get_record("lib", &foreign_id(20)).unwrap().unwrap();
        assert_eq!(r.attrs.get("extra"), Some(&Value::Str("leaf".into())), "the leaf's field is in the view");
        assert_eq!(d.store.get_record("lib", &foreign_id(10)).unwrap().unwrap().attrs["v"], Value::Str("newer".into()));
    }

    /// A newer checkpoint whose frontier is past what a lazily held library
    /// applied, with a delete in between whose tombstone it pruned: the
    /// record doesn't come back, in the state or the view.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pruned_delete_is_not_brought_back() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let gone = foreign_id(25);
        fetched(&d, "lib", seed, vec![vec![Op::Delete(gone)]], 0).await;
        // Every writer goes on past the delete, so its tombstone is pruned.
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("after".into()))]).await.unwrap();
        assert_eq!(d.store.merge_meta("lib").unwrap().unwrap().applied[&foreign].0, 5, "the delete isn't applied here");
        let newer = checkpoint_of_chains(&d, "lib", None);
        let mut in_tree = false;
        newer.for_each(&*d.store, |id, _| in_tree |= id == gone).unwrap();
        assert!(!in_tree, "the checkpoint pruned the tombstone");
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        assert!(d.store.get_record("lib", &gone).unwrap().is_none(), "the deleted record is gone from the view");
        assert!(d.store.state_record("lib", &gone).unwrap().is_none_or(|r| r.visible(gone).is_none()), "and from the state");
        assert!(d.store.get_record("lib", &foreign_id(26)).unwrap().is_some(), "its neighbours stay");
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &gone).unwrap().is_none());
    }

    /// A full merge that swaps a new state in while a lazy join let the turn
    /// go (a repair from the old checkpoint): the join doesn't go on into
    /// the new state, it starts from the checkpoint instead, and nothing of
    /// the checkpoint is lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_join_starts_over_when_the_state_is_swapped_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 11, 100).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(150), "v".into(), Value::Str("newer".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        // In the first join batch (IDs sort by number).
        let early = foreign_id(200);
        let newer = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(early, "extra".into(), Value::Str("leaf".into())))));
        let hooked = {
            let d = d.clone();
            let mut once = true;
            Box::new(move || {
                if std::mem::take(&mut once) {
                    assert_eq!(repair(&d, "lib").unwrap(), Rebuilt::Built);
                }
            })
        };
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = Some(hooked));
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = None);
        let r = d.store.state_record("lib", &early).unwrap().unwrap().visible(early).unwrap();
        assert_eq!(r.attrs.get("extra"), Some(&Value::Str("leaf".into())), "the first batch's records are in the state in use");
        assert_eq!(d.store.get_record("lib", &early).unwrap().unwrap().attrs.get("extra"), Some(&Value::Str("leaf".into())));
        assert_eq!(d.store.get_record("lib", &foreign_id(150)).unwrap().unwrap().attrs["v"], Value::Str("newer".into()));
    }

    /// A record a commit past the checkpoint's frontier made (writer B,
    /// applied here), within a held leaf's span: when the reset to the
    /// checkpoint can't apply B's commits since (one is misdated: the
    /// library waits for a newer checkpoint), the view keeps it (§12).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_that_waits_keeps_records_of_commits_past_the_frontier() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let (seed_a, seed_b) = ([0x42; 32], [0x43; 32]);
        let a = checkpointed(&d, seed_a, 5, 10).await;
        let b = ChannelKey::from_secrets(seed_b, current_addr(&d, "lib").unwrap().read_key).writer();
        write_ops(&d, "lib", vec![Op::Grant(b, vec![Right::Write])]).await.unwrap();
        fetched(&d, "lib", seed_b, vec![vec![Op::Set(foreign_id(11), "b".into(), Value::Str("one".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        d.store.set_ns_lazy("lib", true).unwrap();
        // B's record between two of A's: within the leaf's span.
        let rb: RecordId = [&10u64.to_be_bytes()[..], &[0x77; 8]].concat().try_into().unwrap();
        fetched(&d, "lib", seed_b, vec![vec![Op::Set(rb, "b".into(), Value::Str("two".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &rb).unwrap().is_some());
        // A goes on (not applied here), B's next is misdated.
        fetched(&d, "lib", seed_a, vec![vec![Op::Set(foreign_id(12), "v".into(), Value::Str("a6".into()))]], 0).await;
        fetched(&d, "lib", seed_b, vec![vec![Op::Set(foreign_id(13), "b".into(), Value::Str("ahead".into()))]], now_ms() + 2 * MAX_CLOCK_AHEAD_MS).await;
        let newer = checkpoint_upto(&d, "lib", None, &[(b, 1)]);
        assert!(newer.frontier.iter().any(|f| f.writer == a && f.seq == 6));
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        assert!(ns_entry(&d, "lib").lock().unwrap().awaiting_checkpoint, "it waits for a newer checkpoint");
        assert!(d.store.get_record("lib", &rb).unwrap().is_some(), "B's record stays in the view");
    }

    /// A rebuild started by another thread while a lazy join let the turn
    /// go (it isn't swapped in yet): the join stops; the checkpoint isn't
    /// taken meanwhile, and a rebuild is asked for so it's tried again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_join_stops_for_a_rebuild_under_way() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 11, 100).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(150), "v".into(), Value::Str("newer".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        let applied = d.store.merge_meta("lib").unwrap().unwrap().applied;
        let newer = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(foreign_id(200), "extra".into(), Value::Str("leaf".into())))));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let builder = {
            let arc = ns_entry(&d, "lib");
            let mut release = Some(release_rx);
            Box::new(move || {
                // Once, after the first yield: another thread starts a
                // rebuild (it holds the build, not yet swapped in).
                let Some(release) = release.take() else { return };
                let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
                let arc = arc.clone();
                std::thread::spawn(move || {
                    let _b = Building::start(&arc).unwrap();
                    held_tx.send(()).unwrap();
                    let _ = release.recv();
                });
                held_rx.recv().unwrap();
            })
        };
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = Some(builder));
        let out = take_checkpoint(&d, "lib", &newer, None);
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = None);
        assert!(out.is_err(), "the checkpoint isn't taken while a rebuild is under way: {out:?}");
        assert_eq!(d.store.merge_meta("lib").unwrap().unwrap().applied, applied, "no merge point moved");
        assert!(ns_entry(&d, "lib").lock().unwrap().asked.is_some(), "asked for again after it");
        release_tx.send(()).unwrap();
        while ns_entry(&d, "lib").lock().unwrap().building.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        assert_eq!(d.store.get_record("lib", &foreign_id(200)).unwrap().unwrap().attrs.get("extra"), Some(&Value::Str("leaf".into())));
    }

    /// ADR-0042 §13: a record in the view that a fetched leaf's span covers
    /// and the leaf lacks (deleted, its tombstone pruned) goes when the leaf
    /// joins.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetched_leaf_drops_a_pruned_record_from_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        // A record in the view, with no state, whose ID the checkpoint's
        // leaf covers (its leaf wasn't held when the state was set).
        let stray: RecordId = [&10u64.to_be_bytes()[..], &[0x77; 8]].concat().try_into().unwrap();
        let mut records = d.store.records("lib").unwrap();
        records.push(Record { id: stray, attrs: [("v".to_string(), Value::Str("pruned".into()))].into_iter().collect(), blocks: Vec::new() });
        records.sort_by_key(|r| r.id);
        d.store.replace_namespace("lib", &records).unwrap();
        assert!(d.store.get_record("lib", &stray).unwrap().is_some());
        let cp = local_checkpoint(&d, "lib").unwrap().unwrap().unwrap();
        join_fetched(&d, "lib", &[cp.state.unwrap()]).unwrap();
        assert!(d.store.get_record("lib", &stray).unwrap().is_none(), "the leaf's span drops it");
        assert!(d.store.get_record("lib", &foreign_id(10)).unwrap().is_some(), "the leaf's records stay");
    }

    /// Review I2: a fetched leaf's join that lets the turn go while a full
    /// merge swaps another state in (a repair from the library's checkpoint,
    /// which doesn't name the leaf) doesn't leave what it joined in the
    /// state no longer in use: the new state has the leaf's records.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetched_leaf_join_starts_over_when_the_state_is_swapped_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 11, 100).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(150), "v".into(), Value::Str("newer".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        // In the first join batch (IDs sort by number); a field only the
        // fetched leaf has.
        let early = foreign_id(200);
        let newer = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(early, "extra".into(), Value::Str("leaf".into())))));
        let hooked = {
            let d = d.clone();
            let mut once = true;
            Box::new(move || {
                if std::mem::take(&mut once) {
                    assert_eq!(repair(&d, "lib").unwrap(), Rebuilt::Built);
                }
            })
        };
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = Some(hooked));
        let joined = join_fetched(&d, "lib", &[newer.state.unwrap()]);
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = None);
        joined.unwrap();
        let r = d.store.state_record("lib", &early).unwrap().unwrap().visible(early).unwrap();
        assert_eq!(r.attrs.get("extra"), Some(&Value::Str("leaf".into())), "the first batch's records are in the state in use");
        assert_eq!(d.store.get_record("lib", &early).unwrap().unwrap().attrs.get("extra"), Some(&Value::Str("leaf".into())));
        assert_eq!(d.store.get_record("lib", &foreign_id(150)).unwrap().unwrap().attrs["v"], Value::Str("newer".into()));
    }

    /// Review I2, mirroring `a_lazy_join_stops_for_a_rebuild_under_way`: a
    /// rebuild started by another thread while a fetched leaf's join let the
    /// turn go (not swapped in yet) would replace what's joined: the join
    /// waits for it, then joins into the state in use.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetched_leaf_join_waits_for_a_rebuild_under_way() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 11, 100).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        materialize(&d, "lib").unwrap();
        let early = foreign_id(200);
        let newer = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(early, "extra".into(), Value::Str("leaf".into())))));
        let released = Arc::new(AtomicBool::new(false));
        let builder = {
            let arc = ns_entry(&d, "lib");
            let released = released.clone();
            let mut once = true;
            Box::new(move || {
                // Once, after the first yield: another thread starts a
                // rebuild (it holds the build, not yet swapped in) and
                // ends it a while later.
                if !std::mem::take(&mut once) {
                    return;
                }
                let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
                let (arc, released) = (arc.clone(), released.clone());
                std::thread::spawn(move || {
                    let _b = Building::start(&arc).unwrap();
                    held_tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    released.store(true, Ordering::SeqCst);
                });
                held_rx.recv().unwrap();
            })
        };
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = Some(builder));
        let joined = join_fetched(&d, "lib", &[newer.state.unwrap()]);
        test_hooks::AFTER_JOIN_YIELD.with(|h| *h.borrow_mut() = None);
        joined.unwrap();
        assert!(released.load(Ordering::SeqCst), "the join went on while a rebuild was under way");
        let r = d.store.state_record("lib", &early).unwrap().unwrap().visible(early).unwrap();
        assert_eq!(r.attrs.get("extra"), Some(&Value::Str("leaf".into())));
    }

    /// A checkpoint fetched as cache becomes the library's only with its
    /// chunks pinned and served: at the moment it's set, they are; and a
    /// failure before it leaves the old one the library's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkpoint_is_the_librarys_only_once_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(10), "v".into(), Value::Str("newer".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        let old = d.store.ns_checkpoint("lib").unwrap().unwrap();
        let newer = checkpoint_of_chains(&d, "lib", None);
        // Its file as advance_lazy fetches it: cache.
        let addr = current_addr(&d, "lib").unwrap();
        let file = manifest::write(&mut CacheTier(&d.store), &state_secret(&addr.read_key), &newer.encode()).unwrap();
        let chunks = manifest_chunks(&d.store, &file).unwrap();
        assert!(chunks.iter().all(|(c, _)| d.store.tier(c).unwrap().is_some_and(|t| t & tier::PINNED == 0)), "fetched as cache");
        // A failure as it's taken: the library's checkpoint is the old one.
        let fail: Box<dyn FnMut()> = Box::new(|| panic!("injected"));
        test_hooks::BEFORE_CHECKPOINT_SET.with(|h| *h.borrow_mut() = Some(fail));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| adopt_checkpoint(&d, "lib", &newer, &file)));
        test_hooks::BEFORE_CHECKPOINT_SET.with(|h| *h.borrow_mut() = None);
        assert!(failed.is_err());
        assert_eq!(d.store.ns_checkpoint("lib").unwrap(), Some(old), "still the old one");
        // Taken: pinned and served when it becomes the library's.
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let check: Box<dyn FnMut()> = {
            let (d, chunks, seen) = (d.clone(), chunks.clone(), seen.clone());
            Box::new(move || {
                assert!(chunks.iter().all(|(c, _)| d.store.tier(c).unwrap().is_some_and(|t| t & tier::PINNED != 0)), "pinned before it's the library's");
                seen.set(true);
            })
        };
        test_hooks::BEFORE_CHECKPOINT_SET.with(|h| *h.borrow_mut() = Some(check));
        adopt_checkpoint(&d, "lib", &newer, &file).unwrap();
        test_hooks::BEFORE_CHECKPOINT_SET.with(|h| *h.borrow_mut() = None);
        assert!(seen.get());
        assert_eq!(d.store.ns_checkpoint("lib").unwrap(), Some(file));
    }

    /// A lazily held library whose state lacks the records of one of its
    /// checkpoint's leaves (the leaf isn't here): the library's checkpoint,
    /// and every foreign record ID the checkpoint holds.
    async fn partly_held(d: &Daemon) -> (FileRef, Vec<RecordId>) {
        let seed = [0x42; 32];
        checkpointed(d, seed, 5, 10).await;
        let ids: Vec<RecordId> = (1..=5u64).flat_map(|seq| (0..10).map(move |i| foreign_id(seq * 10 + i))).collect();
        let file = d.store.ns_checkpoint("lib").unwrap().unwrap();
        let cp = local_checkpoint(d, "lib").unwrap().unwrap().unwrap();
        let root = cp.state.unwrap();
        let nodes = prolly::nodes(&*d.store, &root).unwrap();
        assert!(nodes.len() > 2, "a tree of more than one leaf");
        assert!(d.store.remove(&nodes.last().unwrap().0).unwrap());
        d.store.set_ns_lazy("lib", true).unwrap();
        assert_eq!(repair(d, "lib").unwrap(), Rebuilt::Built);
        let unheld = ids.iter().filter(|id| d.store.state_record("lib", id).unwrap().is_none()).count();
        assert!(unheld > 0, "the state lacks the records of the leaf not here");
        (file, ids)
    }

    /// The records of `ids` the library's checkpoint lacks, if it isn't
    /// `old` (that one holds them all, some in a leaf not here).
    fn checkpoint_lacks(d: &Daemon, old: &FileRef, ids: &[RecordId]) -> Vec<RecordId> {
        let file = d.store.ns_checkpoint("lib").unwrap().unwrap();
        if file == *old {
            return Vec::new();
        }
        let cp = local_checkpoint(d, "lib").unwrap().unwrap().unwrap();
        let mut held = std::collections::BTreeSet::new();
        cp.for_each(&*d.store, |id, _| {
            held.insert(id);
        })
        .unwrap();
        ids.iter().filter(|id| !held.contains(*id)).copied().collect()
    }

    /// A checkpoint is due on the next merge (a commit fetched, the count
    /// past `CHECKPOINT_EVERY`).
    async fn checkpoint_due(d: &Daemon) {
        fetched(d, "lib", [0x42; 32], vec![vec![Op::Set(foreign_id(900), "v".into(), Value::Str("since".into()))]], 0).await;
        let arc = ns_entry(d, "lib");
        if arc.lock().unwrap().control.is_none() {
            let mut turn = d.merging.enter("lib");
            load_merge(d, "lib", &arc, &mut turn).unwrap();
        }
        arc.lock().unwrap().since_checkpoint = CHECKPOINT_EVERY;
    }

    /// Review C1: a lazily held library being made whole (`hold_whole`,
    /// `hold_records_if_small`), its whole state not built and swapped in
    /// yet, isn't checkpointed: its partial state would be taken for a
    /// whole library's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_library_becoming_whole_is_not_checkpointed_before_its_state_is() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let (old, ids) = partly_held(&d).await;
        begin_holding_whole(&d, "lib").unwrap();
        checkpoint_due(&d).await;
        materialize(&d, "lib").unwrap();
        let lacks = checkpoint_lacks(&d, &old, &ids);
        assert!(lacks.is_empty(), "a checkpoint without {} record(s) not held", lacks.len());
    }

    /// Review C1: a crash while a lazily held library is made whole (after
    /// its first step, before its whole state is swapped in) leaves it lazy:
    /// its partial state is never checkpointed as a whole library's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crash_while_becoming_whole_leaves_the_library_lazy() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let (old, ids) = partly_held(&d).await;
        begin_holding_whole(&d, "lib").unwrap();
        // Killed here: the install never comes.
        drop(d);
        let d = test_daemon(dir.path()).await;
        checkpoint_due(&d).await;
        materialize(&d, "lib").unwrap();
        let lacks = checkpoint_lacks(&d, &old, &ids);
        assert!(lacks.is_empty(), "a checkpoint without {} record(s) not held", lacks.len());
        assert!(d.store.ns_lazy("lib").unwrap(), "lazy again after the restart");
    }

    /// A lazily held library made whole: whole from the swap of the state
    /// built from its checkpoint's whole tree, and still whole after a
    /// restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_library_is_whole_once_its_whole_state_is_swapped_in() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        checkpointed(&d, [0x42; 32], 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let cp = local_checkpoint(&d, "lib").unwrap().unwrap().unwrap();
        begin_holding_whole(&d, "lib").unwrap();
        take_checkpoint(&d, "lib", &cp, None).unwrap();
        assert!(!d.store.ns_lazy("lib").unwrap());
        drop(d);
        let d = test_daemon(dir.path()).await;
        assert!(!d.store.ns_lazy("lib").unwrap(), "whole after a restart");
        assert!(d.store.get_record("lib", &foreign_id(10)).unwrap().is_some());
    }

    /// Held spans kept while a catch-up wasn't clean go at the next clean
    /// merge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kept_spans_go_at_the_next_clean_merge() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let stray: RecordId = [&10u64.to_be_bytes()[..], &[0x77; 8]].concat().try_into().unwrap();
        let mut records = d.store.records("lib").unwrap();
        records.push(Record { id: stray, attrs: [("v".to_string(), Value::Str("pruned".into()))].into_iter().collect(), blocks: Vec::new() });
        records.sort_by_key(|r| r.id);
        d.store.replace_namespace("lib", &records).unwrap();
        let arc = ns_entry(&d, "lib");
        {
            let mut e = arc.lock().unwrap();
            e.caught_up = false;
            e.gaps.insert([9; 32]); // not clean: kept
        }
        let mut turn = d.merging.enter("lib");
        drop_held_spans(&d, "lib", &arc, &mut turn, vec![(foreign_id(10), foreign_id(59))]).unwrap();
        drop(turn);
        assert!(d.store.get_record("lib", &stray).unwrap().is_some(), "kept while not clean");
        assert_eq!(arc.lock().unwrap().stale_spans.len(), 1);
        arc.lock().unwrap().gaps.clear();
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &stray).unwrap().is_none(), "dropped at the clean merge");
        assert!(arc.lock().unwrap().stale_spans.is_empty());
    }

    /// A lazily held library's state and a checkpoint whose control part
    /// has a revoke older than the state's data don't join.
    #[test]
    fn a_late_revoke_does_not_join() {
        let creator = [1; 32];
        let w = [2; 32];
        let ours = Control::new(&creator, vec![((10, creator, 1, 0), Op::Grant(w, vec![Right::Write]))], Some((100, w, 1, 0)));
        let cp = |control: Vec<(vork_core::ops::Stamp, Op)>| Checkpoint { control, frontier: Vec::new(), high: Some((100, w, 1, 0)), state: None };
        let grant = ((10, creator, 1, 0), Op::Grant(w, vec![Right::Write]));
        assert!(control_joins(&ours, &cp(vec![grant.clone()])), "the same control part joins");
        assert!(control_joins(&ours, &cp(vec![grant.clone(), ((200, creator, 2, 0), Op::Revoke(w))])), "a revoke after the data joins");
        assert!(!control_joins(&ours, &cp(vec![grant, ((50, creator, 2, 0), Op::Revoke(w))])), "a late revoke doesn't");
    }

    /// For a lazily held library, a peer's checkpoint that differs from its
    /// own is refused and logged: no rebuild, no waiting (its merges go on).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_library_only_refuses_a_peer_checkpoint_that_differs() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let theirs = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(foreign_id(999), "v".into(), Value::Str("bogus".into())))));
        let peer: PeerId = [0x77; 16];
        let rebuilds = counts::get(&counts::REBUILDS);
        assert!(peer_checkpoint_differs(&d, "lib", &peer, &theirs));
        assert!(peer_checkpoint_differs(&d, "lib", &peer, &theirs));
        {
            let e = ns_entry(&d, "lib");
            let e = e.lock().unwrap();
            assert!(e.asked.is_none() && !e.awaiting_checkpoint, "no rebuild asked for, no waiting");
        }
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(10), "v".into(), Value::Str("later".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds, "not rebuilt");
        assert_eq!(d.store.get_record("lib", &foreign_id(10)).unwrap().unwrap().attrs["v"], Value::Str("later".into()), "it merges on");
    }

    /// A lazily held library waiting for a newer checkpoint (its state may
    /// hold what a late revoke undoes) starts from the new one's leaves
    /// alone, and the view of those records follows it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_library_waiting_takes_a_newer_checkpoint_into_its_view() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        ns_entry(&d, "lib").lock().unwrap().awaiting_checkpoint = true;
        let generation = d.store.merge_meta("lib").unwrap().unwrap().generation;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(10), "v".into(), Value::Str("newer".into()))]], 0).await;
        let newer = checkpoint_of_chains(&d, "lib", None);
        take_checkpoint(&d, "lib", &newer, None).unwrap();
        let v = d.store.get_record("lib", &foreign_id(10)).unwrap().unwrap().attrs.get("v").cloned();
        assert_eq!(v, Some(Value::Str("newer".into())), "the view shows the newer checkpoint's record");
        let meta = d.store.merge_meta("lib").unwrap().unwrap();
        assert_ne!(meta.generation, generation, "started from the checkpoint");
        assert_eq!(meta.applied[&foreign].0, 6);
        assert!(!ns_entry(&d, "lib").lock().unwrap().awaiting_checkpoint, "the wait is over");
    }

    /// ADR-0042, "Repair": a peer's checkpoint at this node's frontier with
    /// another root rebuilds the library from its chains, once; still
    /// differing after it, it is left (for that peer and frontier).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_checkpoint_that_differs_rebuilds_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        let peer: PeerId = [0x77; 16];
        let theirs = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(foreign_id(999), "v".into(), Value::Str("bogus".into())))));
        let agreeing = checkpoint_of_chains(&d, "lib", None);
        assert!(!peer_checkpoint_differs(&d, "lib", &peer, &agreeing), "the same checkpoint agrees");
        let rebuilds = counts::get(&counts::REBUILDS);
        assert!(peer_checkpoint_differs(&d, "lib", &peer, &theirs));
        let generation = d.store.merge_meta("lib").unwrap().unwrap().generation;
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "rebuilt from the chains");
        let meta = d.store.merge_meta("lib").unwrap().unwrap();
        assert!(meta.generation != generation && meta.replayed, "a new state from the chains");
        let own = local_checkpoint(&d, "lib").unwrap().unwrap().unwrap();
        assert_eq!(own.frontier, theirs.frontier, "a new checkpoint of its own at that frontier");
        // Still differs: not rebuilt again, for that peer and frontier.
        assert!(peer_checkpoint_differs(&d, "lib", &peer, &theirs));
        materialize(&d, "lib").unwrap();
        assert!(peer_checkpoint_differs(&d, "lib", &peer, &theirs));
        materialize(&d, "lib").unwrap();
        assert_eq!(counts::get(&counts::REBUILDS), rebuilds + 1, "rebuilt once only");
        assert!(d.store.get_record("lib", &foreign_id(999)).unwrap().is_none(), "the peer's checkpoint wasn't taken");
    }

    /// ADR-0042 §12: a lazily held library never replays its chains to a
    /// whole state. A misdated commit leaves it as it is, waiting for a
    /// grant holder's newer checkpoint (`advance_lazy`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_library_waits_for_a_newer_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let (records, meta) = (d.store.records("lib").unwrap(), d.store.merge_meta("lib").unwrap().unwrap());
        let ahead = now_ms() + 2 * MAX_CLOCK_AHEAD_MS;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(1), "v".into(), Value::Str("ahead".into()))]], ahead).await;
        materialize(&d, "lib").unwrap();
        let after = d.store.merge_meta("lib").unwrap().unwrap();
        assert_eq!(after.generation, meta.generation, "the chains were replayed");
        assert_eq!(after.applied, meta.applied, "the state is as it was");
        assert_eq!(d.store.records("lib").unwrap(), records, "the view keeps what it has");
        assert!(ns_entry(&d, "lib").lock().unwrap().awaiting_checkpoint, "it waits for a newer checkpoint");
    }

    /// A rebuild asked for while another runs is kept until one that does
    /// what it asked for has run: `verify_checkpoint` drops a bad checkpoint
    /// that a build under way had loaded, and asks for a rebuild from the
    /// chains; once that build is done, the next merge still rebuilds from
    /// the chains (the bad checkpoint's state doesn't stay).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_asked_for_during_one_from_a_bad_checkpoint_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        // A checkpoint that loads but doesn't match the history: one record
        // more than the commits make.
        let bogus = foreign_id(999);
        let cp = checkpoint_of_chains(&d, "lib", Some((foreign, Op::Set(bogus, "v".into(), Value::Str("bogus".into())))));
        store_checkpoint(&d, "lib", &cp).unwrap();
        let arc = ns_entry(&d, "lib");
        let (loaded, go) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let building = {
            let (d, arc) = (d.clone(), arc.clone());
            std::thread::spawn(move || {
                // A from-checkpoint rebuild: it has loaded the checkpoint
                // and walked the commits since, and lets the turn go.
                let _building = Building::start(&arc).unwrap();
                let (cp, walk) = {
                    let mut turn = d.merging.enter("lib");
                    let cp = local_checkpoint(&d, "lib").unwrap().unwrap().unwrap();
                    let walk = walk_since(&d, "lib", &arc, &mut turn, true, &cp).unwrap().unwrap();
                    (cp, walk)
                };
                loaded.0.send(()).unwrap();
                go.1.recv().unwrap();
                let mut turn = d.merging.enter("lib");
                assert!(build(&d, "lib", &arc, &mut turn, Some(&cp), walk).unwrap());
            })
        };
        loaded.1.recv().unwrap();
        let (ok, said) = verify_checkpoint(&d, "lib").unwrap();
        assert!(!ok, "{said}");
        go.0.send(()).unwrap();
        building.join().unwrap();
        assert!(d.store.get_record("lib", &bogus).unwrap().is_some(), "the build used the bad checkpoint");
        materialize(&d, "lib").unwrap();
        assert!(d.store.get_record("lib", &bogus).unwrap().is_none(), "rebuilt from the chains after it");
        assert!(d.store.state_record("lib", &bogus).unwrap().is_none());
    }

    /// A lazily held library waiting for a newer checkpoint still takes
    /// this node's own writes into its view (only full merges wait).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_library_waiting_for_a_checkpoint_shows_own_writes() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        let ahead = now_ms() + 2 * MAX_CLOCK_AHEAD_MS;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(1), "v".into(), Value::Str("ahead".into()))]], ahead).await;
        materialize(&d, "lib").unwrap();
        assert!(ns_entry(&d, "lib").lock().unwrap().awaiting_checkpoint);
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view");
    }

    /// ADR-0042 §14 for a rebuild from a checkpoint: joining the
    /// checkpoint's records and loading the commits since let an own write
    /// in too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_own_write_waits_one_batch_of_a_rebuild_from_a_checkpoint() {
        use std::time::Duration;
        let _g = timed();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let per = 1_000u64;
        let n = 4 * BATCH_OPS as u64 / per;
        checkpointed(&d, seed, n, per).await;
        let before = d.store.ns_checkpoint("lib").unwrap();
        // Commits since it, merged (fewer than make a checkpoint) but big:
        // the rebuild loads them after joining the checkpoint's records.
        let m = (CHECKPOINT_OPS as u64 - 1) / per;
        let since = (n + 1..=n + m)
            .map(|seq| (0..per).map(|i| Op::Set(foreign_id(seq * per + i), "v".into(), Value::Str("x".repeat(8_000)))).collect())
            .collect();
        fetched(&d, "lib", seed, since, 0).await;
        materialize(&d, "lib").unwrap();
        assert_eq!(d.store.ns_checkpoint("lib").unwrap(), before, "no newer checkpoint");
        let rebuilding = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || rebuild(&d, "lib", true).map(|_| ()))
        };
        while !d.merging.busy("lib") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        d.merging.longest_wait("lib");
        let (mut worst, mut turn_wait, mut during) = (Duration::ZERO, Duration::ZERO, 0);
        for i in 0..6u8 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if rebuilding.is_finished() {
                break;
            }
            let began = Instant::now();
            write_ops(&d, "lib", vec![Op::Set([0xe1, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "title".into(), Value::Str("mine".into()))]).await.unwrap();
            worst = worst.max(began.elapsed());
            turn_wait = turn_wait.max(d.merging.longest_wait("lib"));
            during += 1;
        }
        // (Each one started while the rebuild still ran: the loop stops
        // once it's over.)
        assert!(during > 0, "no own write ran while the rebuild did");
        // The promise (ADR-0042 §14) is about the library's turn: an own
        // write waits for one step of the rebuild. The write as a whole
        // (its publish and merges) is bounded loosely: other tests share
        // the disk.
        assert!(turn_wait <= vork_store::BATCH_TIME + Duration::from_secs(1), "an own write waited {turn_wait:?} for the turn");
        assert!(worst <= Duration::from_secs(5), "an own write took {worst:?}");
        rebuilding.await.unwrap().unwrap();
        assert!(d.store.get_record("lib", &[0xe1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap().is_some(), "the own write is in the view after the swap");
        assert!(d.store.get_record("lib", &foreign_id((n + m) * per)).unwrap().is_some());
    }

    /// Repair (ADR-0042): a damaged state entry met by a merge rebuilds the
    /// library from its checkpoint and the commits since, not from every
    /// chain whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_damaged_library_is_rebuilt_from_its_checkpoint() {
        let _g = heavy();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let n = 80;
        let foreign = checkpointed(&d, seed, n, 10).await;
        let victim = foreign_id(10 * 10);
        d.store.damage_state_entry("lib", &victim).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(victim, "v".into(), Value::Str("new".into()))]], 0).await;
        let reads = counts::get(&counts::OPS_READS);
        materialize(&d, "lib").unwrap();
        let read = counts::get(&counts::OPS_READS) - reads;
        assert!(read <= 10, "the repair read {read} operations files (the chains whole: over {n})");
        assert_eq!(d.store.state_record("lib", &victim).unwrap().map(|r| r.visible(victim).unwrap().attrs["v"].clone()), Some(Value::Str("new".into())));
        assert_eq!(d.store.get_record("lib", &victim).unwrap().unwrap().attrs["v"], Value::Str("new".into()));
        assert_eq!(d.store.record_count("lib").unwrap(), 10 * n as usize + 1);
        assert_eq!(d.store.merge_meta("lib").unwrap().unwrap().applied[&foreign].0, n + 1);
    }

    /// `vork-storage library repair LIB`: the library is rebuilt on demand
    /// and the answer comes once the new state is in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn library_repair_rebuilds_on_demand() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        granted_writer(&d, seed).await;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(1), "v".into(), Value::Str("one".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        let records = d.store.records("lib").unwrap();
        d.store.damage_state_entry("lib", &foreign_id(1)).unwrap();
        assert!(d.store.state_record("lib", &foreign_id(1)).is_err());
        let r = handle(&d, Request::LibraryRepair { ns: "lib".into() }).await;
        assert!(matches!(r, Ok(Response::Verified { ok: true, .. })), "{r:?}");
        assert!(d.store.state_record("lib", &foreign_id(1)).unwrap().is_some(), "the entry is whole again");
        assert_eq!(d.store.records("lib").unwrap(), records);
        assert!(handle(&d, Request::LibraryRepair { ns: "nothing".into() }).await.is_err());
    }

    /// The upgrade (ADR-0042 §8): a library with a view and a checkpoint
    /// but no merge state builds it from the checkpoint and the commits
    /// since, once, at start; the view doesn't change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_upgrade_builds_from_the_checkpoint_and_the_commits_since() {
        let _g = heavy();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let n = 80;
        let foreign = checkpointed(&d, seed, n, 10).await;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(1), "v".into(), Value::Str("since".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        let (records, count, meta) = (d.store.records("lib").unwrap(), d.store.change_count("lib").unwrap(), d.store.merge_meta("lib").unwrap().unwrap());
        // A store from before ADR-0042, as a new process finds it.
        d.store.drop_merge_state("lib").unwrap();
        d.ns_cache.lock().unwrap().remove("lib");
        let reads = counts::get(&counts::OPS_READS);
        upgrade(&d, "lib");
        let read = counts::get(&counts::OPS_READS) - reads;
        assert!(read <= 10, "the upgrade read {read} operations files (the chains whole: over {n})");
        let after = d.store.merge_meta("lib").unwrap().expect("a merge state");
        assert_eq!(after.applied, meta.applied);
        assert!(!after.from_start && !after.replayed);
        assert_eq!(d.store.records("lib").unwrap(), records);
        assert_eq!(d.store.change_count("lib").unwrap(), count, "nothing in the view changed");
        assert_eq!(after.applied[&foreign].0, n + 1);
        // Done once: a library with a merge state is left alone.
        let generation = after.generation;
        upgrade(&d, "lib");
        assert_eq!(d.store.merge_meta("lib").unwrap().unwrap().generation, generation);
    }

    /// Removes writer `w`'s first commit here: the history before a
    /// checkpoint a node started from isn't here.
    fn lose_first_commit(d: &Daemon, w: &[u8; 32]) {
        let (_, _, walked) = chains(d, "lib", true).unwrap();
        let (seq, cid, _) = walked[w].first().unwrap();
        assert_eq!(*seq, 1);
        assert!(d.store.remove(cid).unwrap());
    }

    /// The upgrade, its checkpoint not loading and a writer's history not
    /// here: the state built from what's here meanwhile doesn't take records
    /// out of the view; the library waits for the history.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upgrade_without_the_history_keeps_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = granted_writer(&d, seed).await;
        let set = |n: u64| vec![Op::Set(foreign_id(n), "v".into(), Value::Str(format!("v{n}")))];
        fetched(&d, "lib", seed, vec![set(1), set(2), set(3)], 0).await;
        materialize(&d, "lib").unwrap();
        let records = d.store.records("lib").unwrap();
        lose_first_commit(&d, &foreign);
        let nowhere = FileRef { root: Cid::of(b"no checkpoint here"), seed: vork_core::Seed([0; 32]), size: 100 };
        d.store.set_ns_checkpoint("lib", &nowhere).unwrap();
        d.store.drop_merge_state("lib").unwrap();
        d.ns_cache.lock().unwrap().remove("lib");
        upgrade(&d, "lib");
        assert!(d.store.merge_meta("lib").unwrap().unwrap().needs_history, "it waits for the history");
        assert_eq!(d.store.records("lib").unwrap(), records, "the view keeps its records");
    }

    /// A repair from the checkpoint that has to go to the chains (a misdated
    /// commit since), the history before the checkpoint not here: the state
    /// starts from the checkpoint while the history comes, and the view
    /// keeps what was applied since it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repair_waiting_for_history_keeps_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = checkpointed(&d, seed, 5, 10).await;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(500), "v".into(), Value::Str("after".into()))]], 0).await;
        materialize(&d, "lib").unwrap();
        let records = d.store.records("lib").unwrap();
        assert!(records.iter().any(|r| r.id == foreign_id(500)));
        let ahead = now_ms() + 2 * MAX_CLOCK_AHEAD_MS;
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(501), "v".into(), Value::Str("ahead".into()))]], ahead).await;
        lose_first_commit(&d, &foreign);
        assert_eq!(repair(&d, "lib").unwrap(), Rebuilt::NeedsHistory);
        assert!(d.store.merge_meta("lib").unwrap().unwrap().needs_history);
        assert_eq!(d.store.records("lib").unwrap(), records, "the view isn't rolled back to the checkpoint");
    }

    /// A lazily held library repaired from its checkpoint shows the commits
    /// since it, written to its view (not only to its state).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lazy_repair_shows_the_commits_since_its_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        checkpointed(&d, seed, 5, 10).await;
        d.store.set_ns_lazy("lib", true).unwrap();
        fetched(&d, "lib", seed, vec![vec![Op::Set(foreign_id(900), "v".into(), Value::Str("since".into()))]], 0).await;
        assert_eq!(repair(&d, "lib").unwrap(), Rebuilt::Built);
        assert!(d.store.state_record("lib", &foreign_id(900)).unwrap().is_some());
        assert_eq!(d.store.get_record("lib", &foreign_id(900)).unwrap().map(|r| r.attrs["v"].clone()), Some(Value::Str("since".into())));
    }

    /// ADR-0042 §14 for a rebuild: an own write while a library is rebuilt
    /// waits for one batch of it, and is in the view after the swap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_own_write_waits_one_batch_of_a_rebuild() {
        use std::time::Duration;
        let _g = timed();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let seed = [0x42; 32];
        let foreign = granted_writer(&d, seed).await;
        let per = 1_000u64;
        let n = 3 * BATCH_OPS as u64 / per;
        foreign_chain(&d, "lib", seed, n, per).await;
        materialize(&d, "lib").unwrap();
        let rebuilding = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || rebuild(&d, "lib", false).map(|_| ()))
        };
        while !d.merging.busy("lib") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        d.merging.longest_wait("lib");
        let began = Instant::now();
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        let (took, waited) = (began.elapsed(), d.merging.longest_wait("lib"));
        // The turn's wait is the promise (ADR-0042 §14); the write as a
        // whole is bounded loosely (other tests share the disk).
        assert!(waited <= vork_store::BATCH_TIME + Duration::from_secs(1), "the own write waited {waited:?} for the turn");
        assert!(took <= Duration::from_secs(5), "the own write took {took:?}");
        assert!(!rebuilding.is_finished(), "the rebuild was over before the write");
        rebuilding.await.unwrap().unwrap();
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view after the swap");
        assert!(d.store.state_record("lib", &[0xe1; 16]).unwrap().is_some(), "and in the new state");
        let own = own_writer(&d, "lib").unwrap();
        let meta = d.store.merge_meta("lib").unwrap().unwrap();
        assert_eq!(meta.applied[&own], ns_entry(&d, "lib").lock().unwrap().applied[&own]);
        assert_eq!(meta.applied[&foreign].0, n);
        assert!(d.store.get_record("lib", &foreign_id(n * per)).unwrap().is_some());
    }

    /// A member library "lib" with another writer's chain that takes a while
    /// to rebuild (its data dated ahead), this node granted `write`; then a
    /// rebuild under way in the background, past its first batch. Returns this node's writer and the
    /// rebuild's task.
    async fn member_rebuilding(d: &Arc<Daemon>, read_key: [u8; 32]) -> ([u8; 32], tokio::task::JoinHandle<Result<(), String>>) {
        use std::time::Duration;
        let own = member_library(d, "lib", read_key).await;
        let other_seed = [0x42; 32];
        let other = ChannelKey::from_secrets(other_seed, read_key).writer();
        fetched(d, "lib", CREATOR_SEED, vec![vec![Op::Grant(own, vec![Right::Write]), Op::Grant(other, vec![Right::Write])]], 0).await;
        let per = 1_000u64;
        let commits = (1..=3 * BATCH_OPS as u64 / per)
            .map(|seq| (0..per).map(|i| Op::Set(foreign_id(seq * per + i), "v".into(), Value::Str("x".repeat(1_000)))).collect())
            .collect();
        // Another writer's data ten minutes ahead (a clock ahead, within a
        // day): the creator's control stamped now is late, and needs a
        // rebuild.
        fetched(d, "lib", other_seed, commits, now_ms() + 10 * 60_000).await;
        materialize(d, "lib").unwrap();
        let rebuilding = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || rebuild(&d, "lib", false).map(|_| ()))
        };
        while !d.merging.busy("lib") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        (own, rebuilding)
    }

    /// ADR-0042 §14: a late revoke of this node (one that needs a rebuild)
    /// fetched while a rebuild has let the turn go: the own write isn't
    /// published under the old control.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_own_write_during_a_rebuild_is_refused_after_a_revoke() {
        let _g = heavy();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let (own, rebuilding) = member_rebuilding(&d, [0x11; 32]).await;
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Revoke(own)]], 0).await;
        let before = d.store.writer_heads(&current_addr(&d, "lib").unwrap().ns_id()).unwrap().into_iter().find(|h| h.writer == own).map(|h| h.commit);
        let r = write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await;
        assert!(r.is_err(), "{r:?}");
        let after = d.store.writer_heads(&current_addr(&d, "lib").unwrap().ns_id()).unwrap().into_iter().find(|h| h.writer == own).map(|h| h.commit);
        assert_eq!(before, after, "nothing published");
        rebuilding.await.unwrap().unwrap();
    }

    /// An own write made after a rebuild's walk (while it let the turn go),
    /// with late control that doesn't touch this node fetched after the
    /// walk too: the write stays in the view through the swap and is in the
    /// new state; the rebuild the late control needs is left for the next
    /// merge. (The walk, then the write, then the build: in that order.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_write_during_a_rebuild_stays_in_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let own = member_library(&d, "lib", [0x11; 32]).await;
        let other_seed = [0x42; 32];
        let other = ChannelKey::from_secrets(other_seed, [0x11; 32]).writer();
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Grant(own, vec![Right::Write]), Op::Grant(other, vec![Right::Write])]], 0).await;
        fetched(&d, "lib", other_seed, vec![vec![Op::Set(foreign_id(1), "v".into(), Value::Str("ahead".into()))]], now_ms() + 10 * 60_000).await;
        materialize(&d, "lib").unwrap();
        let arc = ns_entry(&d, "lib");
        let walk = {
            let mut turn = d.merging.enter("lib");
            walk_from_start(&d, "lib", &arc, &mut turn, true).unwrap()
        };
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Node([7; 16])]], 0).await;
        {
            let mut turn = d.merging.enter("lib");
            assert!(build(&d, "lib", &arc, &mut turn, None, walk).unwrap());
        }
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view after the swap");
        assert!(d.store.state_record("lib", &[0xe1; 16]).unwrap().is_some(), "and in the new state");
        assert!(arc.lock().unwrap().rebuild_due, "the late control's rebuild is left for the next merge");
    }

    /// The same for a late rekey: the own write goes out under the new read
    /// key, or not at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_own_write_during_a_rebuild_takes_a_rekey() {
        let _g = heavy();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        let old_key = [0x11; 32];
        let (own, rebuilding) = member_rebuilding(&d, old_key).await;
        let new_key = [0x22; 32];
        let wrapped = keywrap::wrap(&keywrap::public(&MEMBER_IDENTITY), &new_key, [5; 32], [6; 16]);
        fetched(&d, "lib", CREATOR_SEED, vec![vec![Op::Rekey(1, vec![(own, wrapped)])]], 0).await;
        let ns_id = ChannelAddr { writer: ChannelKey::from_secrets(CREATOR_SEED, old_key).writer(), read_key: old_key }.ns_id();
        let old_head = || d.store.key_head(&ns_id, &own, &vork_core::channel::key_id(&old_key)).unwrap();
        let before = old_head();
        if let Ok(seq) = write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await {
            let head = d.store.key_head(&ns_id, &own, &vork_core::channel::key_id(&new_key)).unwrap().map(|h| Head::decode(&h).unwrap().seq);
            assert_eq!(head, Some(seq), "the write's head is under the new key");
        }
        assert_eq!(old_head(), before, "nothing published under the old key");
        rebuilding.await.unwrap().unwrap();
    }

    fn foreign_id(n: u64) -> RecordId {
        [&n.to_be_bytes()[..], &[0x5a; 8]].concat().try_into().unwrap()
    }

    /// ADR-0042 §14 at `write_ops`: with a long chain fetched by a sync and
    /// not yet merged, an own write merges at most one batch of it, whether
    /// the library's turn is free (the sync still fetching) or held by the
    /// sync's catch-up; the rest is merged after.
    /// A stopping daemon's merge ends between batches, where the store is
    /// in step (each batch one transaction): its store closes cleanly, not
    /// held for minutes by a big library's catch-up. The next merge goes on
    /// from there.
    #[test]
    fn upkeep_is_due_for_a_renewal_a_missing_receipt_or_a_proof() {
        let (now, term) = (10_000, 1_000);
        let long_ago = Instant::now() - PROOF_INTERVAL - Duration::from_secs(1);
        let just_now = Instant::now();
        // Receipted to its expiry, far from renewal, proved lately: nothing.
        assert!(!upkeep_due([(now + 900, now + 900)].into_iter(), Some(&just_now), now, term));
        assert!(upkeep_due([(now + 400, now + 400)].into_iter(), Some(&just_now), now, term), "renewal due");
        assert!(upkeep_due([(now + 900, now + 100)].into_iter(), Some(&just_now), now, term), "receipt missing");
        assert!(upkeep_due([(now + 900, now + 900)].into_iter(), Some(&long_ago), now, term), "proof due");
        assert!(upkeep_due([(now + 900, now + 900)].into_iter(), None, now, term), "never proved");
        assert!(upkeep_due([(now + 900, 0)].into_iter(), Some(&just_now), now, term), "no receipt yet");
        assert!(!upkeep_due(std::iter::empty(), None, now, term));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_merge_ends_between_batches_when_the_daemon_stops() {
        let _g = timed();
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        write_ops(&d, "lib", vec![Op::Set([0xe0; 16], "title".into(), Value::Str("first".into()))]).await.unwrap();
        let seed = [0x43; 32];
        let foreign = ChannelKey::from_secrets(seed, current_addr(&d, "lib").unwrap().read_key).writer();
        write_ops(&d, "lib", vec![Op::Grant(foreign, vec![Right::Write])]).await.unwrap();
        let per = 1_000u64;
        let n = 3 * BATCH_OPS as u64 / per;
        foreign_chain(&d, "lib", seed, n, per).await;
        let foreign_applied = |d: &Daemon| d.store.merge_meta("lib").unwrap().unwrap().applied.get(&foreign).map_or(0, |a| a.0);

        let stopped = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || {
                STOP_HERE.with(|s| s.set(true));
                let r = materialize(&d, "lib").map(|_| ());
                STOP_HERE.with(|s| s.set(false));
                r
            })
            .await
            .unwrap()
        };
        assert!(stopped.is_err(), "the merge ended early");
        assert!(foreign_applied(&d) < n, "not all of the chain was applied");
        assert!(d.store.get_record("lib", &[0xe0; 16]).unwrap().is_some(), "the view is as it was");

        materialize(&d, "lib").unwrap();
        assert_eq!(foreign_applied(&d), n, "the next merge goes on from there");
        assert!(d.store.get_record("lib", &foreign_id(n * per)).unwrap().is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_own_write_merges_one_batch_of_a_sync() {
        let _g = timed();
        use std::time::Duration;
        let bound = vork_store::BATCH_TIME + Duration::from_secs(1);
        let dir = tempfile::tempdir().unwrap();
        let d = test_daemon(dir.path()).await;
        write_ops(&d, "lib", vec![Op::Set([0xe0; 16], "title".into(), Value::Str("first".into()))]).await.unwrap();
        let seed = [0x42; 32];
        let foreign = ChannelKey::from_secrets(seed, current_addr(&d, "lib").unwrap().read_key).writer();
        write_ops(&d, "lib", vec![Op::Grant(foreign, vec![Right::Write])]).await.unwrap();
        // Three batches' worth: commits of 1,000 operations, 20 to a batch.
        let per = 1_000u64;
        let n = 3 * BATCH_OPS as u64 / per;
        foreign_chain(&d, "lib", seed, n, per).await;
        let foreign_applied = |d: &Daemon| d.store.merge_meta("lib").unwrap().unwrap().applied.get(&foreign).map_or(0, |a| a.0);

        // The turn free: the sync has fetched, not merged yet.
        let began = Instant::now();
        write_ops(&d, "lib", vec![Op::Set([0xe1; 16], "title".into(), Value::Str("mine".into()))]).await.unwrap();
        let waited = began.elapsed();
        assert!(d.store.get_record("lib", &[0xe1; 16]).unwrap().is_some(), "the own write is in the view");
        assert!(waited <= bound, "the own write waited {waited:?} (the turn free)");
        assert!(foreign_applied(&d) < n, "the rest is left for the sync's merge");

        // The turn held by the sync's catch-up.
        let sync = {
            let d = d.clone();
            tokio::task::spawn_blocking(move || materialize(&d, "lib").map(|_| ()))
        };
        while !d.merging.busy("lib") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let began = Instant::now();
        write_ops(&d, "lib", vec![Op::Set([0xe2; 16], "title".into(), Value::Str("mine too".into()))]).await.unwrap();
        let waited = began.elapsed();
        assert!(d.store.get_record("lib", &[0xe2; 16]).unwrap().is_some(), "the second own write is in the view");
        assert!(waited <= bound, "the own write waited {waited:?} (a catch-up under way)");
        sync.await.unwrap().unwrap();
        materialize(&d, "lib").unwrap();
        assert_eq!(foreign_applied(&d), n, "the sync's chain is merged whole in the end");
        assert!(d.store.get_record("lib", &foreign_id(n * per)).unwrap().is_some());
    }
}
