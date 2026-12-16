//! Leases (ADR-0010/0011), persisted in the store's index.
//!
//! Holder side (keeping chunks for others):
//! ```text
//! LEASES        lease_id → expires (8) ‖ source count (1) ‖ sources (16 each) ‖ lease bytes
//! LEASE_CHUNKS  CID ‖ lease_id → ()          which leases keep a chunk
//! ```
//! Owner side (own data kept elsewhere):
//! ```text
//! OWN_LEASES    lease_id → holder (16) ‖ n (u16) ‖ root (33) × n ‖ stale (1) ‖ expires (8) ‖ receipt_until (8)
//!               ‖ proof (1) ‖ lease bytes
//! OWN_ROOTS     root (33) ‖ lease_id → ()   which own leases keep a file
//! OWN_HEADS     lease_id → OWN_LEASES' value without the lease bytes
//! ```
//! OWN_ROOTS and OWN_HEADS are indexes of OWN_LEASES, written in the same
//! transactions. Finding a file's leases is a range read, not a pass over
//! every own lease, which a read fetching from others did three times; and
//! whatever asks only who holds what and until when (a library's holders, the
//! upkeep deciding which holders need a word) reads the heads, not 20,000
//! leases with their chunk lists (20 s a pass on cafa). The indexes are built
//! anew when the store opens and they don't add up (a node that ran an older
//! binary in between left them behind); a head is only ever a first look:
//! acting on a lease reads the lease.
//! A lease may serve several files (ADR-0014: mixed leases hide file boundaries);
//! `roots` lists them. When a file stops being kept there, the lease turns
//! *stale* and is repacked at its next renewal instead of renewed.
//! ```text
//! ```
//! Leased chunks carry the SERVING tier flag (hard: never evicted) and their
//! access token in the serving index, so the holder serves them to anyone who
//! proves the seed, exactly like the owner would. When the last lease keeping
//! a chunk expires, the flag and token go; a chunk with no other tier is removed.

use redb::{ReadableTable, ReadableTableMetadata, TableDefinition};
use crate::{move_usage, reorder, Tier, INDEX, SLOT_SIZES};
use vork_core::{
    lease::{Lease, LeaseId, Renewal, ID_LEN},
    ChunkToken, Cid,
};

use crate::{tier, wants::PeerId, SlabStore, StoreError, SERVE};

const LEASES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("leases");
const LEASE_CHUNKS: TableDefinition<&[u8], ()> = TableDefinition::new("lease_chunks");
pub(crate) const OWN_LEASES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("own_leases_v2");
const OWN_ROOTS: TableDefinition<&[u8], ()> = TableDefinition::new("own_lease_roots");
const OWN_HEADS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("own_lease_heads");

/// Expired held leases dropped per transaction.
const EXPIRE_BATCH: usize = 256;

/// Quota estimate per leased chunk: data chunks are at most the 16 KiB class.
pub const LEASE_CHUNK_ESTIMATE: u64 = 16 * 1024;

pub(crate) fn open_tables(w: &redb::WriteTransaction) -> Result<(), StoreError> {
    w.open_table(LEASES)?;
    w.open_table(LEASE_CHUNKS)?;
    if !own_index_adds_up(w)? {
        rebuild_own_index(w)?;
    }
    Ok(())
}

/// The own-lease indexes match OWN_LEASES as far as counting tells: a head
/// per lease, a root row per root the heads list. Reads only the heads.
fn own_index_adds_up(w: &redb::WriteTransaction) -> Result<bool, StoreError> {
    let leases = w.open_table(OWN_LEASES)?.len()?;
    let heads = w.open_table(OWN_HEADS)?;
    if heads.len()? != leases {
        return Ok(false);
    }
    let mut roots = 0u64;
    for e in heads.iter()? {
        roots += u16::from_be_bytes(e?.1.value()[16..18].try_into().unwrap()) as u64;
    }
    Ok(w.open_table(OWN_ROOTS)?.len()? == roots)
}

/// OWN_ROOTS and OWN_HEADS made anew from OWN_LEASES.
pub(crate) fn rebuild_own_index(w: &redb::WriteTransaction) -> Result<(), StoreError> {
    w.delete_table(OWN_ROOTS)?;
    w.delete_table(OWN_HEADS)?;
    let leases = w.open_table(OWN_LEASES)?;
    let mut roots = w.open_table(OWN_ROOTS)?;
    let mut heads = w.open_table(OWN_HEADS)?;
    for e in leases.iter()? {
        let (k, v) = e?;
        let v = v.value();
        for r in own_value_roots(v) {
            roots.insert([r, k.value()].concat().as_slice(), ())?;
        }
        heads.insert(k.value(), &v[..head_len(v)])?;
    }
    Ok(())
}

/// Puts own lease `o` in OWN_LEASES, keeping OWN_ROOTS in step.
fn put_own(w: &redb::WriteTransaction, o: &OwnLease) -> Result<(), StoreError> {
    let id = o.lease.id.as_slice();
    drop_own(w, id)?;
    let head = own_head(o);
    w.open_table(OWN_HEADS)?.insert(id, head.as_slice())?;
    w.open_table(OWN_LEASES)?.insert(id, [head, o.lease.encode()].concat().as_slice())?;
    let mut roots = w.open_table(OWN_ROOTS)?;
    for r in &o.roots {
        roots.insert([r.as_bytes().as_slice(), id].concat().as_slice(), ())?;
    }
    Ok(())
}

/// Takes own lease `id` out of OWN_LEASES and OWN_ROOTS.
fn drop_own(w: &redb::WriteTransaction, id: &[u8]) -> Result<(), StoreError> {
    let old: Option<Vec<u8>> = w.open_table(OWN_LEASES)?.remove(id)?.map(|v| v.value().to_vec());
    if let Some(v) = old {
        w.open_table(OWN_HEADS)?.remove(id)?;
        let mut roots = w.open_table(OWN_ROOTS)?;
        for r in own_value_roots(&v) {
            roots.remove([r, id].concat().as_slice())?;
        }
    }
    Ok(())
}

/// Chunks wanted for a lease, by CID and access token only (the holder has no seeds).
pub type BlindWants = Vec<(Cid, ChunkToken)>;

/// Outcome of offering a lease to this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accept {
    Accepted,
    /// Over the hold limit (or holding for others is off).
    NoRoom,
    /// Same lease ID, different signer or content.
    Conflict,
}

/// A lease this node keeps, with how much of it is local.
#[derive(Debug, Clone)]
pub struct HeldLease {
    pub lease: Lease,
    pub expires: u64,
    pub sources: Vec<PeerId>,
    pub held: usize,
}

/// A lease this node gave out for its own data.
#[derive(Debug, Clone)]
pub struct OwnLease {
    pub lease: Lease,
    pub holder: PeerId,
    /// Files this lease keeps chunks of (several when mixed).
    pub roots: Vec<Cid>,
    /// It lists chunks no file still needs here: repack at renewal.
    pub stale: bool,
    /// Current expiry (unix seconds): the lease's own, moved by renewals.
    pub expires: u64,
    /// Unix seconds the holder's latest valid receipt covers (0: none yet).
    pub receipt_until: u64,
    pub proof: ProofState,
}

/// An own lease without its chunk list: who holds it, for which files,
/// until when. A first look; acting on a lease reads the lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnHead {
    pub id: LeaseId,
    pub holder: PeerId,
    pub roots: Vec<Cid>,
    pub stale: bool,
    pub expires: u64,
    pub receipt_until: u64,
    pub proof: ProofState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofState {
    Unchecked = 0,
    Passed = 1,
    Failed = 2,
}

fn parse_held(v: &[u8]) -> (u64, Vec<PeerId>, Lease) {
    let expires = u64::from_be_bytes(v[..8].try_into().unwrap());
    let n = v[8] as usize;
    let sources = v[9..9 + n * 16].chunks(16).map(|s| s.try_into().unwrap()).collect();
    let (lease, _) = Lease::decode(&v[9 + n * 16..]).expect("stored leases were verified");
    (expires, sources, lease)
}

fn held_value(expires: u64, sources: &[PeerId], lease_bytes: &[u8]) -> Vec<u8> {
    let mut v = expires.to_be_bytes().to_vec();
    v.push(sources.len() as u8);
    for s in sources {
        v.extend_from_slice(s);
    }
    v.extend_from_slice(lease_bytes);
    v
}

fn parse_own(v: &[u8]) -> OwnLease {
    let n = u16::from_be_bytes([v[16], v[17]]) as usize;
    let roots = v[18..18 + n * 33]
        .chunks(33)
        .map(|r| Cid::from_bytes(r.try_into().unwrap()).expect("CID version"))
        .collect();
    let v = &v[18 + n * 33..];
    OwnLease {
        holder: [0; 16],
        roots,
        stale: v[0] != 0,
        expires: u64::from_be_bytes(v[1..9].try_into().unwrap()),
        receipt_until: u64::from_be_bytes(v[9..17].try_into().unwrap()),
        proof: match v[17] {
            1 => ProofState::Passed,
            2 => ProofState::Failed,
            _ => ProofState::Unchecked,
        },
        // Signed here and stored here: not verified again on every read (a
        // node with many leases reads them all per placement pass).
        lease: Lease::decode_unverified(&v[18..]).expect("own leases were encoded here").0,
    }
}

/// The roots in a stored own lease (holder, count, then each root's bytes).
fn own_value_roots(v: &[u8]) -> impl Iterator<Item = &[u8]> {
    let n = u16::from_be_bytes([v[16], v[17]]) as usize;
    v[18..18 + n * 33].chunks(33)
}

/// Length of an own value's head: everything before the lease bytes.
fn head_len(v: &[u8]) -> usize {
    18 + u16::from_be_bytes([v[16], v[17]]) as usize * 33 + 18
}

fn parse_head(id: &[u8], v: &[u8]) -> OwnHead {
    let n = u16::from_be_bytes([v[16], v[17]]) as usize;
    let roots = v[18..18 + n * 33].chunks(33).map(|r| Cid::from_bytes(r.try_into().unwrap()).expect("CID version")).collect();
    let t = &v[18 + n * 33..];
    OwnHead {
        id: id.try_into().expect("lease id"),
        holder: v[..16].try_into().unwrap(),
        roots,
        stale: t[0] != 0,
        expires: u64::from_be_bytes(t[1..9].try_into().unwrap()),
        receipt_until: u64::from_be_bytes(t[9..17].try_into().unwrap()),
        proof: match t[17] {
            1 => ProofState::Passed,
            2 => ProofState::Failed,
            _ => ProofState::Unchecked,
        },
    }
}

fn parse_own_value(v: &[u8]) -> OwnLease {
    let mut o = parse_own(v);
    o.holder = v[..16].try_into().unwrap();
    o
}

/// An own lease's value without the lease bytes (OWN_HEADS).
fn own_head(o: &OwnLease) -> Vec<u8> {
    let mut v = o.holder.to_vec();
    v.extend_from_slice(&(o.roots.len() as u16).to_be_bytes());
    for r in &o.roots {
        v.extend_from_slice(r.as_bytes());
    }
    v.push(o.stale as u8);
    v.extend_from_slice(&o.expires.to_be_bytes());
    v.extend_from_slice(&o.receipt_until.to_be_bytes());
    v.push(o.proof as u8);
    v
}

impl SlabStore {
    // ------------------------------------------------------------ holder side

    /// Accepts a verified lease if it fits `hold_limit` (bytes of leased
    /// chunks, estimated per chunk). Re-offering the same lease is a no-op.
    /// Chunks already local get the SERVING flag at once; the rest are pulled.
    pub fn accept_lease(&self, lease: &Lease, sources: &[PeerId], hold_limit: u64) -> Result<Accept, StoreError> {
        let id = lease.id.as_slice();
        let w = self.write()?;
        {
            let mut leases = w.open_table(LEASES)?;
            if let Some(old) = leases.get(id)? {
                let (_, _, old) = parse_held(old.value());
                return Ok(if old.signer == lease.signer && old.digest() == lease.digest() {
                    Accept::Accepted
                } else {
                    Accept::Conflict
                });
            }
            // Chunks held for others: one row per (chunk, lease), counted by the
            // table itself (every lease decoded to count them made each offer
            // slower than the one before: seconds with a few hundred leases).
            let held_chunks = w.open_table(LEASE_CHUNKS)?.len()?;
            if (held_chunks + lease.entries.len() as u64) * LEASE_CHUNK_ESTIMATE > hold_limit {
                return Ok(Accept::NoRoom);
            }
            leases.insert(id, held_value(lease.expires, &sources[..sources.len().min(8)], &lease.encode()).as_slice())?;
            let mut chunks = w.open_table(LEASE_CHUNKS)?;
            let mut serve = w.open_table(SERVE)?;
            for (cid, token) in &lease.entries {
                chunks.insert([cid.as_bytes().as_slice(), id].concat().as_slice(), ())?;
                serve.insert(cid.as_bytes().as_slice(), token.0.as_slice())?;
            }
            // Chunks already here serve now: in the same transaction (one
            // each made 1024 transactions per offer).
            let mut index = w.open_table(INDEX)?;
            let mut moved = Vec::new();
            for (cid, _) in &lease.entries {
                let key = cid.as_bytes().as_slice();
                let Some((c, seg, slot, flags)) = index.get(key)?.map(|g| g.value()) else { continue };
                if flags | tier::SERVING != flags {
                    index.insert(key, (c, seg, slot, flags | tier::SERVING))?;
                    moved.push((*cid, flags, c));
                }
            }
            drop(index);
            for (cid, flags, c) in moved {
                move_usage(&w, Tier::of(flags), Tier::of(flags | tier::SERVING), SLOT_SIZES[c as usize] as u64)?;
                reorder(&w, cid.as_bytes().as_slice(), c, Some(flags), Some(flags | tier::SERVING))?;
            }
        }
        w.commit()?;
        Ok(Accept::Accepted)
    }

    /// Moves a held lease's expiry, if the renewal is signed by its signer and later.
    pub fn renew_lease(&self, renewal: &Renewal) -> Result<bool, StoreError> {
        let w = self.write()?;
        let ok = {
            let mut leases = w.open_table(LEASES)?;
            let found = leases.get(renewal.id.as_slice())?.map(|v| v.value().to_vec());
            match found {
                Some(v) => {
                    let (expires, sources, lease) = parse_held(&v);
                    if renewal.verify(&lease.signer).is_err() || renewal.expires <= expires {
                        false
                    } else {
                        let off = 9 + sources.len() * 16;
                        let value = held_value(renewal.expires, &sources, &v[off..]);
                        leases.insert(renewal.id.as_slice(), value.as_slice())?;
                        true
                    }
                }
                None => false,
            }
        };
        w.commit()?;
        Ok(ok)
    }

    pub fn held_lease(&self, id: &LeaseId) -> Result<Option<HeldLease>, StoreError> {
        let found = {
            let r = self.db.begin_read()?;
            r.open_table(LEASES)?.get(id.as_slice())?.map(|v| parse_held(v.value()))
        };
        let Some((expires, sources, lease)) = found else { return Ok(None) };
        let mut held = 0;
        for (cid, _) in &lease.entries {
            match self.tier(cid)? {
                Some(f) if f & tier::SERVING != 0 => held += 1,
                // Here already before the lease came (cached, or this node's
                // own): it serves now too. Left as it was, an owner's `have`
                // finds it here and pushes nothing, while it never counts as
                // held: the lease would never get its receipt.
                Some(f) => {
                    self.set_tier(cid, f | tier::SERVING)?;
                    held += 1;
                }
                None => {}
            }
        }
        Ok(Some(HeldLease { lease, expires, sources, held }))
    }

    /// Held leases with chunks still missing, and those chunks (CID, token).
    ///
    /// One read of the leases and the index for all of them (a node holding
    /// millions of chunks for others reads each once), asking `stop` between
    /// leases and every few thousand chunks: when it says so, what was found
    /// so far is returned, so a stopping daemon isn't held up by the scan.
    /// A chunk here already but not marked as served is marked afterwards,
    /// as `held_lease` does.
    pub fn lease_wants(&self, stop: impl Fn() -> bool) -> Result<Vec<(HeldLease, BlindWants)>, StoreError> {
        let mut out = Vec::new();
        let mut serve_now: Vec<(Cid, u8)> = Vec::new();
        {
            let r = self.db.begin_read()?;
            let leases = r.open_table(LEASES)?;
            let index = r.open_table(INDEX)?;
            let mut seen = 0usize;
            'leases: for e in leases.iter()? {
                if stop() {
                    break;
                }
                let (_, v) = e?;
                let (expires, sources, lease) = parse_held(v.value());
                let mut held = 0;
                let mut missing = Vec::new();
                for (cid, token) in &lease.entries {
                    seen += 1;
                    if seen % 4096 == 0 && stop() {
                        break 'leases;
                    }
                    match index.get(cid.as_bytes().as_slice())?.map(|g| g.value().3) {
                        Some(f) if f & tier::SERVING != 0 => held += 1,
                        Some(f) => {
                            serve_now.push((*cid, f | tier::SERVING));
                            held += 1;
                        }
                        None => missing.push((*cid, *token)),
                    }
                }
                if !missing.is_empty() {
                    out.push((HeldLease { lease, expires, sources, held }, missing));
                }
            }
        }
        for (cid, flags) in serve_now {
            self.set_tier(&cid, flags)?;
        }
        Ok(out)
    }

    /// Stores a pulled (or pushed) chunk for the leases that keep it.
    pub fn lease_arrived(&self, cid: &Cid, ciphertext: &[u8]) -> Result<bool, StoreError> {
        if !self.is_leased(cid)? {
            return Ok(false);
        }
        self.insert(cid, ciphertext, tier::SERVING)?;
        Ok(true)
    }

    /// Stores the chunks of one push for lease `id` at once: those the lease
    /// lists, in one transaction (one at a time cost a transaction and two
    /// reads each). Returns which were taken.
    pub fn lease_put(&self, id: &LeaseId, chunks: &[(Cid, Vec<u8>)]) -> Result<Vec<bool>, StoreError> {
        let covered: Vec<bool> = {
            let r = self.db.begin_read()?;
            let t = r.open_table(LEASE_CHUNKS)?;
            chunks
                .iter()
                .map(|(cid, _)| t.get([cid.as_bytes().as_slice(), id].concat().as_slice()).map(|v| v.is_some()))
                .collect::<Result<_, _>>()?
        };
        let items: Vec<(Cid, Vec<u8>)> = chunks.iter().zip(&covered).filter(|(_, c)| **c).map(|((cid, ct), _)| (*cid, ct.clone())).collect();
        if !items.is_empty() {
            self.insert_batch(&items, tier::SERVING)?;
        }
        Ok(covered)
    }

    /// Whether lease `id` lists `cid` (pushed chunks must belong to the lease they come with).
    pub fn lease_covers(&self, id: &LeaseId, cid: &Cid) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        let key = [cid.as_bytes().as_slice(), id].concat();
        Ok(r.open_table(LEASE_CHUNKS)?.get(key.as_slice())?.is_some())
    }

    pub fn is_leased(&self, cid: &Cid) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(LEASE_CHUNKS)?;
        let start = cid.as_bytes().to_vec();
        let end = [cid.as_bytes().as_slice(), &[0xff; ID_LEN]].concat();
        Ok(t.range(start.as_slice()..=end.as_slice())?.next().is_some())
    }

    /// Drops leases that expired before `now` (unix seconds). Their chunks
    /// lose the SERVING flag and token unless another lease keeps them; a chunk
    /// left with no tier is removed. Returns the number of leases dropped.
    pub fn expire_leases(&self, now: u64) -> Result<usize, StoreError> {
        // The expiry leads the value: a lease is decoded only when it's gone.
        let expired: Vec<Lease> = {
            let r = self.db.begin_read()?;
            let t = r.open_table(LEASES)?;
            t.iter()?
                .filter_map(|e| e.ok())
                .filter(|(_, v)| u64::from_be_bytes(v.value()[..8].try_into().unwrap()) < now)
                .map(|(_, v)| parse_held(v.value()).2)
                .collect()
        };
        // A batch of leases per transaction, not a transaction per lease and
        // per chunk (26 s a pass on cafa). Chunks no lease keeps any more lose
        // their serving flag in the same transaction; those with no other tier
        // turn spare there (evicted first if the removal after is lost in a
        // crash) and are removed in a second.
        for batch in expired.chunks(EXPIRE_BATCH) {
            let w = self.write()?;
            let mut orphans: Vec<Cid> = Vec::new();
            {
                let mut leases = w.open_table(LEASES)?;
                let mut chunks = w.open_table(LEASE_CHUNKS)?;
                for lease in batch {
                    leases.remove(lease.id.as_slice())?;
                    for (cid, _) in &lease.entries {
                        chunks.remove([cid.as_bytes().as_slice(), &lease.id].concat().as_slice())?;
                    }
                }
                for lease in batch {
                    for (cid, _) in &lease.entries {
                        let end = [cid.as_bytes().as_slice(), &[0xff; ID_LEN]].concat();
                        if !orphans.contains(cid) && chunks.range(cid.as_bytes().as_slice()..=end.as_slice())?.next().is_none() {
                            orphans.push(*cid);
                        }
                    }
                }
            }
            let mut gone = Vec::new();
            let mut drop = Vec::new();
            for cid in orphans {
                let flags = w.open_table(INDEX)?.get(cid.as_bytes().as_slice())?.map(|g| g.value().3);
                match flags {
                    Some(flags) if flags & tier::PINNED != 0 => {
                        crate::set_tier_in(&w, &cid, flags & !tier::SERVING)?; // own data: keep serving it
                    }
                    Some(flags) if flags & !tier::SERVING != 0 => {
                        crate::set_tier_in(&w, &cid, flags & !tier::SERVING)?;
                        gone.push(cid);
                    }
                    Some(_) => {
                        crate::set_tier_in(&w, &cid, tier::SPARE)?;
                        drop.push(cid);
                        gone.push(cid);
                    }
                    None => gone.push(cid),
                }
            }
            {
                let mut serve = w.open_table(SERVE)?;
                for cid in &gone {
                    serve.remove(cid.as_bytes().as_slice())?;
                }
            }
            w.commit()?;
            self.remove_where(&drop, |t| !t.hard(), false)?;
        }
        Ok(expired.len())
    }

    /// Ciphertext of the `index`-th chunk of a held lease (storage proofs).
    pub fn lease_chunk(&self, id: &LeaseId, index: usize) -> Result<Option<Vec<u8>>, StoreError> {
        let cid = {
            let r = self.db.begin_read()?;
            let t = r.open_table(LEASES)?;
            let Some(v) = t.get(id.as_slice())? else { return Ok(None) };
            match parse_held(v.value()).2.entries.get(index) {
                Some((cid, _)) => *cid,
                None => return Ok(None),
            }
        };
        self.fetch(&cid)
    }

    // ------------------------------------------------------------- owner side

    pub fn record_own_lease(&self, lease: &Lease, holder: &PeerId, roots: &[Cid]) -> Result<(), StoreError> {
        let own = OwnLease {
            lease: lease.clone(),
            holder: *holder,
            roots: roots.to_vec(),
            stale: false,
            expires: lease.expires,
            receipt_until: 0,
            proof: ProofState::Unchecked,
        };
        let w = self.write()?;
        put_own(&w, &own)?;
        w.commit()?;
        Ok(())
    }

    pub fn own_leases(&self) -> Result<Vec<OwnLease>, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(OWN_LEASES)?;
        t.iter()?.map(|e| e.map(|(_, v)| parse_own_value(v.value())).map_err(StoreError::from)).collect()
    }

    /// Every own lease's head (no chunk lists: cheap however many).
    pub fn own_lease_heads(&self) -> Result<Vec<OwnHead>, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(OWN_HEADS)?;
        t.iter()?.map(|e| e.map(|(k, v)| parse_head(k.value(), v.value())).map_err(StoreError::from)).collect()
    }

    /// The own leases with these ids, in that order; unknown ids skipped.
    pub fn own_leases_by_ids(&self, ids: &[LeaseId]) -> Result<Vec<OwnLease>, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(OWN_LEASES)?;
        let mut found = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(v) = t.get(id.as_slice())? {
                found.push(parse_own_value(v.value()));
            }
        }
        Ok(found)
    }

    /// Leases this node gave out that keep chunks of `root`.
    pub fn own_leases_for(&self, root: &Cid) -> Result<Vec<OwnLease>, StoreError> {
        let r = self.db.begin_read()?;
        let roots = r.open_table(OWN_ROOTS)?;
        let leases = r.open_table(OWN_LEASES)?;
        let key = root.as_bytes();
        let mut found = Vec::new();
        for e in roots.range(key.as_slice()..)? {
            let (k, _) = e?;
            let k = k.value();
            if !k.starts_with(key) {
                break;
            }
            if let Some(v) = leases.get(&k[key.len()..])? {
                found.push(parse_own_value(v.value()));
            }
        }
        Ok(found)
    }

    /// All own leases, and for each file root the positions of the leases
    /// keeping it (a placement pass asks for every file's; a mixed lease
    /// keeps many files, so it's listed by position, not copied per root).
    pub fn own_leases_by_root(&self) -> Result<(Vec<OwnLease>, std::collections::HashMap<Cid, Vec<usize>>), StoreError> {
        let leases = self.own_leases()?;
        let mut by_root: std::collections::HashMap<Cid, Vec<usize>> = Default::default();
        for (i, o) in leases.iter().enumerate() {
            for r in &o.roots {
                by_root.entry(*r).or_default().push(i);
            }
        }
        Ok((leases, by_root))
    }

    /// Stops tracking an own lease (it's not renewed and runs out).
    pub fn remove_own_lease(&self, id: &LeaseId) -> Result<(), StoreError> {
        let w = self.write()?;
        drop_own(&w, id.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// `root` is no longer kept under these leases (forgotten, trimmed, or
    /// lapsed at a holder): a lease left serving no file is dropped, one still
    /// serving others turns stale (repacked at its next renewal). Returns how
    /// many leases were touched.
    pub(crate) fn unlist_root(&self, root: &Cid, holder: Option<&PeerId>) -> Result<usize, StoreError> {
        let affected: Vec<OwnLease> = self
            .own_leases_for(root)?
            .into_iter()
            .filter(|o| holder.is_none_or(|h| o.holder == *h))
            .collect();
        if affected.is_empty() {
            return Ok(0);
        }
        let w = self.write()?;
        for mut o in affected.iter().cloned() {
            o.roots.retain(|r| r != root);
            if o.roots.is_empty() {
                drop_own(&w, o.lease.id.as_slice())?;
            } else {
                o.stale = true;
                put_own(&w, &o)?;
            }
        }
        w.commit()?;
        Ok(affected.len())
    }

    pub fn update_own_lease(&self, own: &OwnLease) -> Result<(), StoreError> {
        let w = self.write()?;
        put_own(&w, own)?;
        w.commit()?;
        Ok(())
    }

    /// Holders whose receipts cover every lease of `root` until at least `now`,
    /// and whose last storage proof didn't fail.
    pub fn confirmed_holders(&self, root: &Cid, now: u64) -> Result<Vec<PeerId>, StoreError> {
        let mut by_holder: std::collections::BTreeMap<PeerId, bool> = Default::default();
        for o in self.own_leases_for(root)? {
            let ok = o.receipt_until >= now && o.proof != ProofState::Failed;
            *by_holder.entry(o.holder).or_insert(true) &= ok;
        }
        Ok(by_holder.into_iter().filter(|(_, ok)| *ok).map(|(h, _)| h).collect())
    }
}

#[cfg(test)]
mod own_index_tests {
    use super::*;
    use vork_core::lease::LeaseKey;

    fn own(st: &SlabStore, id: u8, roots: &[Cid]) -> Lease {
        let c = vork_core::seal(&vork_core::ConvergenceSecret::public(), &[id; 100]).unwrap();
        let l = Lease::sign(&LeaseKey::derive(&[9; 32], &[id; 16]), [id; 16], 1000, 1, vec![(c.cid, ChunkToken::for_seed(&c.seed))]);
        st.record_own_lease(&l, &[7; 16], roots).unwrap();
        l
    }

    fn cid(n: u8) -> Cid {
        vork_core::seal(&vork_core::ConvergenceSecret::public(), &[n; 100]).unwrap().cid
    }

    #[test]
    fn indexes_an_older_binary_left_behind_are_built_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let st = SlabStore::open(dir.path()).unwrap();
        let a = own(&st, 1, &[cid(1)]);
        // As an older binary would: a lease in OWN_LEASES only, no heads at all.
        let b = OwnLease { lease: own(&st, 2, &[cid(2)]), holder: [8; 16], roots: vec![cid(2), cid(3)], stale: false, expires: 1000, receipt_until: 0, proof: ProofState::Unchecked };
        let w = st.db.begin_write().unwrap();
        w.open_table(OWN_LEASES).unwrap().insert(b.lease.id.as_slice(), [own_head(&b), b.lease.encode()].concat().as_slice()).unwrap();
        w.delete_table(OWN_HEADS).unwrap();
        w.commit().unwrap();
        drop(st);

        let st = SlabStore::open(dir.path()).unwrap();
        let mut heads = st.own_lease_heads().unwrap();
        heads.sort_by_key(|h| h.id);
        assert_eq!(heads.iter().map(|h| (h.id, h.holder)).collect::<Vec<_>>(), vec![(a.id, [7; 16]), (b.lease.id, [8; 16])]);
        assert_eq!(st.own_leases_for(&cid(3)).unwrap().len(), 1, "roots index rebuilt too");
    }

    #[test]
    fn a_roots_index_missing_a_row_is_rebuilt_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let st = SlabStore::open(dir.path()).unwrap();
        let l = own(&st, 1, &[cid(1), cid(2)]);
        let w = st.db.begin_write().unwrap();
        w.open_table(OWN_ROOTS).unwrap().remove([cid(2).as_bytes().as_slice(), l.id.as_slice()].concat().as_slice()).unwrap();
        w.commit().unwrap();
        drop(st);
        let st = SlabStore::open(dir.path()).unwrap();
        assert_eq!(st.own_leases_for(&cid(2)).unwrap().len(), 1);
    }
}
