//! Multi-writer libraries (ADR-0017): which library a name is, which
//! channel this node writes it with, and the other writers' latest heads.
//!
//! ```text
//! NS_INFO          name → creator (32) ‖ read key (32)
//! MEMBER_CHANNELS  channel name → ns_id (16)        own channels writing to another's library
//! WRITER_HEADS     ns_id (16) ‖ writer (32) → latest head (258) ‖ commit cid (33) ‖ commit seed (32)
//! NS_PEERS         name → peer (16) × n                 other members' nodes to sync with
//! NS_IDENTITY      name → X25519 secret (32) ‖ Ed25519 seed (32)   this node's writer identity
//! NS_KEYS          name → key (32) × n                  read keys after the first, by epoch
//! KEY_HEADS        ns_id (16) ‖ writer (32) ‖ key id (16) → that writer's latest head under that key
//! ```

use redb::{ReadableTable, TableDefinition};
use vork_core::{channel::NsId, Cid, Seed};

use crate::{wants::PeerId, SlabStore, StoreError};

pub(crate) const NS_INFO: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_info");
const MEMBER_CHANNELS: TableDefinition<&str, &[u8]> = TableDefinition::new("member_channels");
const WRITER_HEADS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("writer_heads");
const NS_PEERS: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_peers");
const NS_IDENTITY: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_identity");
const NS_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_keys");
const KEY_HEADS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("key_heads");
/// Library name → its latest local checkpoint file (root ‖ seed ‖ u64 size).
const NS_CHECKPOINT: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_checkpoint");
/// Library name → root CID of the checkpoint this node last committed to its chain.
const NS_CHECKPOINT_PUBLISHED: TableDefinition<&str, &[u8]> = TableDefinition::new("ns_checkpoint_published");
/// Library name → how this node keeps its content: 0 everything, 1 by keep tags and rules (ADR-0005).
const NS_KEEP_MODE: TableDefinition<&str, u8> = TableDefinition::new("ns_keep_mode");
/// (library ‖ 0 ‖ root CID) → file: content this node pulled because it's kept,
/// and may release when it no longer is.
const NS_KEPT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("ns_kept");
/// Library name → 1 if this node holds only the part of its state it
/// fetched on demand (a lazy member, ADR-0018); 2 while it is being made
/// whole ([`SlabStore::begin_whole`]): not lazy to the code making it so,
/// lazy still until a whole state is swapped in.
const NS_LAZY: TableDefinition<&str, u8> = TableDefinition::new("ns_lazy");
/// [`NS_LAZY`]'s value for a library being made whole.
const BECOMING_WHOLE: u8 = 2;

pub(crate) fn open_tables(w: &redb::WriteTransaction) -> Result<(), StoreError> {
    w.open_table(NS_INFO)?;
    w.open_table(MEMBER_CHANNELS)?;
    w.open_table(WRITER_HEADS)?;
    w.open_table(NS_PEERS)?;
    w.open_table(NS_IDENTITY)?;
    w.open_table(NS_KEYS)?;
    w.open_table(KEY_HEADS)?;
    w.open_table(NS_CHECKPOINT)?;
    w.open_table(NS_CHECKPOINT_PUBLISHED)?;
    w.open_table(NS_KEEP_MODE)?;
    w.open_table(NS_KEPT)?;
    // A library left being made whole (a crash before its whole state was
    // swapped in) is lazy again: its state is the lazy one.
    let mut lazy = w.open_table(NS_LAZY)?;
    let becoming: Vec<String> = lazy
        .iter()?
        .filter_map(|e| e.ok().filter(|(_, v)| v.value() == BECOMING_WHOLE).map(|(k, _)| k.value().to_string()))
        .collect();
    for ns in becoming {
        lazy.insert(ns.as_str(), 1)?;
    }
    Ok(())
}

/// In write transaction `w` (the swap of a whole state into library `ns`):
/// a library being made whole is whole from this transaction on.
pub(crate) fn finish_whole(w: &redb::WriteTransaction, ns: &str) -> Result<(), StoreError> {
    let mut lazy = w.open_table(NS_LAZY)?;
    if lazy.get(ns)?.is_some_and(|v| v.value() == BECOMING_WHOLE) {
        lazy.insert(ns, 0)?;
    }
    Ok(())
}

/// A library's creator key and read key.
pub type NsInfo = ([u8; 32], [u8; 32]);

/// A writer's latest known head and the commit it points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterHead {
    pub writer: [u8; 32],
    pub head: Vec<u8>,
    pub commit: (Cid, Seed),
}

impl SlabStore {
    /// Which library `name` is: its creator and read key.
    pub fn set_ns_info(&self, name: &str, creator: &[u8; 32], read_key: &[u8; 32]) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_INFO)?.insert(name, [creator.as_slice(), read_key].concat().as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// (creator, read key) of library `name`.
    pub fn ns_info(&self, name: &str) -> Result<Option<NsInfo>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_INFO)?.get(name)?.map(|v| {
            let v = v.value();
            (v[..32].try_into().unwrap(), v[32..64].try_into().unwrap())
        }))
    }

    /// This node's writer identity in library `name` (X25519 secret ‖ Ed25519 seed).
    pub fn set_ns_identity(&self, name: &str, identity: &[u8; 64]) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_IDENTITY)?.insert(name, identity.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// The library's latest checkpoint file kept here (ADR-0018).
    pub fn ns_checkpoint(&self, name: &str) -> Result<Option<vork_core::FileRef>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_CHECKPOINT)?.get(name)?.and_then(|v| {
            let v = v.value();
            (v.len() == 73).then(|| vork_core::FileRef {
                root: Cid::from_bytes(v[..33].try_into().unwrap()).expect("CID version"),
                seed: Seed(v[33..65].try_into().unwrap()),
                size: u64::from_be_bytes(v[65..73].try_into().unwrap()),
            })
        }))
    }

    /// Leaves library `name` here: its records and index, keys, writer
    /// identity, peers, checkpoints, keep settings and member channel. The
    /// files its records name are the caller's to forget first. Others'
    /// copies and other members aren't touched.
    pub fn leave_namespace(&self, name: &str) -> Result<(), StoreError> {
        self.remove_records_of(name)?;
        let kept_prefix = [name.as_bytes(), &[0]].concat();
        let w = self.write()?;
        {
            for t in [NS_INFO, NS_PEERS, NS_IDENTITY, NS_KEYS, NS_CHECKPOINT, NS_CHECKPOINT_PUBLISHED] {
                w.open_table(t)?.remove(name)?;
            }
            w.open_table(NS_KEEP_MODE)?.remove(name)?;
            w.open_table(NS_LAZY)?.remove(name)?;
            crate::changes::drop_log(&w, name)?;
            w.open_table(MEMBER_CHANNELS)?.remove(format!("ns:{name}").as_str())?;
            let mut kept = w.open_table(NS_KEPT)?;
            let keys: Vec<Vec<u8>> = kept
                .range(kept_prefix.as_slice()..)?
                .map_while(|e| e.ok().map(|(k, _)| k.value().to_vec()).filter(|k| k.starts_with(&kept_prefix)))
                .collect();
            for k in keys {
                kept.remove(k.as_slice())?;
            }
        }
        w.commit()?;
        self.remove_own_channel(&format!("ns:{name}"))?;
        Ok(())
    }

    pub fn remove_ns_checkpoint(&self, name: &str) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_CHECKPOINT)?.remove(name)?;
        w.commit()?;
        Ok(())
    }

    pub fn set_ns_checkpoint(&self, name: &str, file: &vork_core::FileRef) -> Result<(), StoreError> {
        let v = [file.root.as_bytes().as_slice(), &file.seed.0, &file.size.to_be_bytes()].concat();
        let w = self.write()?;
        w.open_table(NS_CHECKPOINT)?.insert(name, v.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Whether this node keeps only tagged and matching records of `name`
    /// (true), or all of its content (false, the default).
    pub fn ns_keep_by_rules(&self, name: &str) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_KEEP_MODE)?.get(name)?.is_some_and(|v| v.value() == 1))
    }

    pub fn ns_lazy(&self, name: &str) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_LAZY)?.get(name)?.is_some_and(|v| v.value() == 1))
    }

    /// Starts making lazily held library `name` whole: [`Self::ns_lazy`]
    /// answers false from here, but it is whole only once a whole state is
    /// swapped in ([`crate::Swap::whole`], in the swap's transaction).
    /// Until then [`Self::ns_becoming_whole`] says so, and a restart finds it
    /// lazy again (ADR-0042: a partial state is never taken for a whole one).
    pub fn begin_whole(&self, name: &str) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_LAZY)?.insert(name, BECOMING_WHOLE)?;
        w.commit()?;
        Ok(())
    }

    /// Whether library `name` is being made whole ([`Self::begin_whole`]),
    /// its whole state not swapped in yet.
    pub fn ns_becoming_whole(&self, name: &str) -> Result<bool, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_LAZY)?.get(name)?.is_some_and(|v| v.value() == BECOMING_WHOLE))
    }

    pub fn set_ns_lazy(&self, name: &str, lazy: bool) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_LAZY)?.insert(name, lazy as u8)?;
        w.commit()?;
        Ok(())
    }

    pub fn set_ns_keep_by_rules(&self, name: &str, by_rules: bool) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_KEEP_MODE)?.insert(name, by_rules as u8)?;
        w.commit()?;
        Ok(())
    }

    /// Files of `name` this node pulled because they're kept.
    pub fn ns_kept(&self, name: &str) -> Result<Vec<vork_core::FileRef>, StoreError> {
        let prefix = [name.as_bytes(), &[0]].concat();
        let r = self.db.begin_read()?;
        let t = r.open_table(NS_KEPT)?;
        let mut out = Vec::new();
        for e in t.range(prefix.as_slice()..)? {
            let (k, v) = e?;
            if !k.value().starts_with(&prefix) {
                break;
            }
            let v = v.value();
            if v.len() == 73 {
                out.push(vork_core::FileRef {
                    root: Cid::from_bytes(v[..33].try_into().unwrap()).expect("CID version"),
                    seed: Seed(v[33..65].try_into().unwrap()),
                    size: u64::from_be_bytes(v[65..73].try_into().unwrap()),
                });
            }
        }
        Ok(out)
    }

    pub fn set_ns_kept(&self, name: &str, file: &vork_core::FileRef, kept: bool) -> Result<(), StoreError> {
        let key = [name.as_bytes(), &[0], file.root.as_bytes().as_slice()].concat();
        let w = self.write()?;
        {
            let mut t = w.open_table(NS_KEPT)?;
            if kept {
                let v = [file.root.as_bytes().as_slice(), &file.seed.0, &file.size.to_be_bytes()].concat();
                t.insert(key.as_slice(), v.as_slice())?;
            } else {
                t.remove(key.as_slice())?;
            }
        }
        w.commit()?;
        Ok(())
    }

    pub fn ns_checkpoint_published(&self, name: &str) -> Result<Option<Cid>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_CHECKPOINT_PUBLISHED)?.get(name)?.and_then(|v| Cid::from_bytes(v.value().try_into().ok()?)))
    }

    pub fn set_ns_checkpoint_published(&self, name: &str, root: &Cid) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(NS_CHECKPOINT_PUBLISHED)?.insert(name, root.as_bytes().as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn ns_identity(&self, name: &str) -> Result<Option<[u8; 64]>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_IDENTITY)?.get(name)?.and_then(|v| v.value().try_into().ok()))
    }

    /// Read keys of library `name` known here, oldest first (ADR-0017 key
    /// rotation); the library's first key comes from its address.
    pub fn ns_keys(&self, name: &str) -> Result<Vec<[u8; 32]>, StoreError> {
        let r = self.db.begin_read()?;
        let mut keys: Vec<[u8; 32]> = self.ns_info(name)?.map(|(_, k)| vec![k]).unwrap_or_default();
        if let Some(v) = r.open_table(NS_KEYS)?.get(name)? {
            keys.extend(v.value().chunks(32).filter_map(|k| <[u8; 32]>::try_from(k).ok()));
        }
        Ok(keys)
    }

    /// Adds a newer read key; returns false if it was already known.
    pub fn add_ns_key(&self, name: &str, key: &[u8; 32]) -> Result<bool, StoreError> {
        let mut keys = self.ns_keys(name)?;
        if keys.contains(key) {
            return Ok(false);
        }
        keys.push(*key);
        let w = self.write()?;
        w.open_table(NS_KEYS)?.insert(name, keys[1..].concat().as_slice())?;
        w.commit()?;
        Ok(true)
    }

    /// A writer's latest head encrypted under the read key with id `key_id`
    /// (own or fetched): lets members cross a key rotation (ADR-0017).
    pub fn set_key_head(&self, ns_id: &NsId, writer: &[u8; 32], key_id: &[u8; 16], head: &[u8]) -> Result<(), StoreError> {
        let key = [ns_id.as_slice(), writer, key_id].concat();
        let w = self.write()?;
        w.open_table(KEY_HEADS)?.insert(key.as_slice(), head)?;
        w.commit()?;
        Ok(())
    }

    pub fn key_head(&self, ns_id: &NsId, writer: &[u8; 32], key_id: &[u8; 16]) -> Result<Option<Vec<u8>>, StoreError> {
        let key = [ns_id.as_slice(), writer, key_id].concat();
        let r = self.db.begin_read()?;
        Ok(r.open_table(KEY_HEADS)?.get(key.as_slice())?.map(|v| v.value().to_vec()))
    }

    /// Names of the libraries this node writes or has joined.
    pub fn ns_names(&self) -> Result<Vec<String>, StoreError> {
        use redb::ReadableTable;
        let r = self.db.begin_read()?;
        let t = r.open_table(NS_INFO)?;
        t.iter()?.map(|e| e.map(|(k, _)| k.value().to_string()).map_err(StoreError::from)).collect()
    }

    /// Nodes to sync library `name` with (other members).
    pub fn add_ns_peers(&self, name: &str, peers: &[PeerId]) -> Result<(), StoreError> {
        let mut all = self.ns_peers(name)?;
        for p in peers {
            if !all.contains(p) {
                all.push(*p);
            }
        }
        let w = self.write()?;
        w.open_table(NS_PEERS)?.insert(name, all.concat().as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn ns_peers(&self, name: &str) -> Result<Vec<PeerId>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(NS_PEERS)?
            .get(name)?
            .map(|v| v.value().chunks(16).filter_map(|p| p.try_into().ok()).collect())
            .unwrap_or_default())
    }

    /// Own channel `channel` writes to library `ns_id` (not its own).
    pub fn set_member_channel(&self, channel: &str, ns_id: &NsId) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(MEMBER_CHANNELS)?.insert(channel, ns_id.as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn member_channel(&self, channel: &str) -> Result<Option<NsId>, StoreError> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(MEMBER_CHANNELS)?.get(channel)?.and_then(|v| v.value().try_into().ok()))
    }

    pub fn set_writer_head(&self, ns_id: &NsId, h: &WriterHead) -> Result<(), StoreError> {
        let key = [ns_id.as_slice(), &h.writer].concat();
        let value = [h.head.as_slice(), h.commit.0.as_bytes(), &h.commit.1.0].concat();
        let w = self.write()?;
        w.open_table(WRITER_HEADS)?.insert(key.as_slice(), value.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Other writers' latest heads for a library.
    pub fn writer_heads(&self, ns_id: &NsId) -> Result<Vec<WriterHead>, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(WRITER_HEADS)?;
        let start = ns_id.to_vec();
        let end = [ns_id.as_slice(), &[0xff; 33]].concat();
        let mut out = Vec::new();
        for e in t.range(start.as_slice()..end.as_slice())? {
            let (k, v) = e?;
            let (k, v) = (k.value(), v.value());
            if k.len() != 48 || v.len() < 65 {
                continue;
            }
            let n = v.len() - 65;
            out.push(WriterHead {
                writer: k[16..].try_into().unwrap(),
                head: v[..n].to_vec(),
                commit: (Cid::from_bytes(v[n..n + 33].try_into().unwrap()).expect("CID version"), Seed(v[n + 33..].try_into().unwrap())),
            });
        }
        Ok(out)
    }

    /// The latest head of one writer of a library, if known.
    pub fn writer_head(&self, ns_id: &NsId, writer: &[u8; 32]) -> Result<Option<WriterHead>, StoreError> {
        Ok(self.writer_heads(ns_id)?.into_iter().find(|h| h.writer == *writer))
    }
}
