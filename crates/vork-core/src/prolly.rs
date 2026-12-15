//! Prolly trees (ADR-0018): a sorted map from fixed-length keys (record IDs
//! for library state; token ‖ entry for the blind index, ADR-0019) to
//! canonical bytes, stored as sealed chunks, whose shape depends only on the keys.
//!
//! ```text
//! leaf     = { "entries": [ [ key (bin K), value (canonical msgpack, embedded) ], … ], "level": 0 }
//! internal = { "children": [ [ first key (bin K), cid (bin 33), seed (bin 32) ], … ], "level": n }
//! a node ends after the entry (child) with key k at level L if
//!     u32_be(SHA-256("vork-storage/v1/prolly" ‖ L ‖ k)[0..4]) < 2^32 / FANOUT,
//! or once it holds MAX_NODE bytes of entries
//! ```
//! - Equal key sets give equal shapes, so two versions of a library share
//!   every subtree that didn't change, and a diff skips those by CID.
//! - Nodes are sealed like any chunk (ADR-0008) under the caller's
//!   convergence secret, so holders stay blind.

use sha2::{Digest, Sha256};

use crate::{
    chunk::{open, seal, Seed},
    cid::Cid,
    manifest::Store,
    record::{write_array_len, write_bin, write_int, write_map_len, write_str, Reader, RecordError, RecordId, Value},
    secret::ConvergenceSecret,
};

/// Average entries (children) per node.
pub const FANOUT: u32 = 32;
/// A node is closed once its entries reach this many bytes (well under a chunk).
pub const MAX_NODE: usize = 64 * 1024;
const LABEL: &[u8] = b"vork-storage/v1/prolly";

/// A tree's root node.
pub type Root = (Cid, Seed);
/// Entries by key: record ID and its canonical msgpack value.
pub type Entries = Vec<(RecordId, Vec<u8>)>;
/// Entries with keys of another length (e.g. the blind index's 32 bytes).
pub type KeyedEntries<const K: usize> = Vec<([u8; K], Vec<u8>)>;
/// Entries as raw keys and values (prefix scans).
pub type RawEntries = Vec<(Vec<u8>, Vec<u8>)>;
/// The longest key a node may carry.
const MAX_KEY: usize = 64;

#[derive(Debug)]
pub enum TreeError<E> {
    Store(E),
    Missing(Cid),
    Corrupt(&'static str),
}

impl<E: std::fmt::Display> std::fmt::Display for TreeError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeError::Store(e) => write!(f, "store: {e}"),
            TreeError::Missing(c) => write!(f, "tree node {c} isn't here"),
            TreeError::Corrupt(m) => write!(f, "tree node: {m}"),
        }
    }
}

/// Whether a node at `level` ends after the entry with this key.
pub fn boundary(level: u8, key: &[u8]) -> bool {
    let h = Sha256::digest([LABEL, &[level], key].concat());
    (u32::from_be_bytes(h[..4].try_into().unwrap()) as u64) < (1u64 << 32) / FANOUT as u64
}

fn encode_leaf<const K: usize>(entries: &[([u8; K], Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    write_map_len(&mut out, 2);
    write_str(&mut out, "entries");
    write_array_len(&mut out, entries.len());
    for (k, v) in entries {
        write_array_len(&mut out, 2);
        write_bin(&mut out, k);
        out.extend_from_slice(v);
    }
    write_str(&mut out, "level");
    write_int(&mut out, 0);
    out
}

fn encode_internal<const K: usize>(level: u8, children: &[([u8; K], Root)]) -> Vec<u8> {
    let mut out = Vec::new();
    write_map_len(&mut out, 2);
    write_str(&mut out, "children");
    write_array_len(&mut out, children.len());
    for (k, (cid, seed)) in children {
        write_array_len(&mut out, 3);
        write_bin(&mut out, k);
        write_bin(&mut out, cid.as_bytes());
        write_bin(&mut out, &seed.0);
    }
    write_str(&mut out, "level");
    write_int(&mut out, level as i64);
    out
}

/// Builds the tree of `entries` (sorted by key, unique). Returns its root, or
/// None for an empty map. Values must be canonical msgpack.
pub fn build<S: Store, const K: usize>(
    store: &mut S,
    secret: &ConvergenceSecret,
    entries: KeyedEntries<K>,
) -> Result<Option<Root>, TreeError<S::Error>> {
    let mut b = Builder::<S, K>::new(store, secret);
    for (k, v) in entries {
        b.push(k, v)?;
    }
    b.finish()
}

/// One level of a tree being built: the node being filled.
#[derive(Default)]
struct Level<const K: usize> {
    /// Keys and values (leaves) or child entries (internal levels) of the node being filled.
    leaf: Vec<([u8; K], Vec<u8>)>,
    children: Vec<([u8; K], Root)>,
    bytes: usize,
    /// The node ended at its last item (boundary or size): it is written when
    /// the next item arrives, or at the end (a lone node closed by its last
    /// child is no node: that child is the root).
    closed: bool,
    /// Nodes written at this level so far.
    written: usize,
}

impl<const K: usize> Level<K> {
    fn is_empty(&self) -> bool {
        self.leaf.is_empty() && self.children.is_empty()
    }
}

/// Builds a Prolly tree from keys pushed in ascending order, giving the root
/// [`build`] gives, without holding the entries: a node is written once its
/// boundary is reached, and only the node being filled at each level is kept.
pub struct Builder<'a, S: Store, const K: usize> {
    store: &'a mut S,
    secret: &'a ConvergenceSecret,
    levels: Vec<Level<K>>,
    last: Option<[u8; K]>,
}

impl<'a, S: Store, const K: usize> Builder<'a, S, K> {
    pub fn new(store: &'a mut S, secret: &'a ConvergenceSecret) -> Self {
        Builder { store, secret, levels: vec![Level::default()], last: None }
    }

    /// Adds the next entry; keys must be strictly ascending.
    pub fn push(&mut self, key: [u8; K], value: Vec<u8>) -> Result<(), TreeError<S::Error>> {
        if self.last.is_some_and(|l| l >= key) {
            return Err(TreeError::Corrupt("unsorted"));
        }
        self.last = Some(key);
        self.close_if_done(0)?;
        let lv = &mut self.levels[0];
        lv.bytes += value.len() + K;
        lv.leaf.push((key, value));
        lv.closed = boundary(0, &key) || lv.bytes >= MAX_NODE;
        Ok(())
    }

    fn put(&mut self, bytes: Vec<u8>) -> Result<Root, TreeError<S::Error>> {
        let sealed = seal(self.secret, &bytes).map_err(|_| TreeError::Corrupt("node too large"))?;
        self.store.put(sealed.cid, sealed.ciphertext).map_err(TreeError::Store)?;
        Ok((sealed.cid, sealed.seed))
    }

    /// Writes the node at `level` if it ended, handing it to the level above.
    fn close_if_done(&mut self, level: usize) -> Result<(), TreeError<S::Error>> {
        if self.levels[level].closed {
            self.write_node(level)?;
        }
        Ok(())
    }

    /// Writes the node being filled at `level` and adds it to the level above.
    fn write_node(&mut self, level: usize) -> Result<(), TreeError<S::Error>> {
        let (first, bytes) = if level == 0 {
            let lv = &self.levels[0];
            (lv.leaf[0].0, encode_leaf(&lv.leaf))
        } else {
            let lv = &self.levels[level];
            (lv.children[0].0, encode_internal(level as u8, &lv.children))
        };
        let root = self.put(bytes)?;
        let lv = &mut self.levels[level];
        *lv = Level { written: lv.written + 1, ..Default::default() };
        if self.levels.len() == level + 1 {
            self.levels.push(Level::default());
        }
        self.close_if_done(level + 1)?;
        let up = &mut self.levels[level + 1];
        // A child counts its key twice (its entry and its size), as it always has.
        up.bytes += 2 * K + 65;
        up.children.push((first, root));
        up.closed = boundary(level as u8 + 1, &first) || up.bytes >= MAX_NODE;
        Ok(())
    }

    /// The root, or None if nothing was pushed.
    pub fn finish(mut self) -> Result<Option<Root>, TreeError<S::Error>> {
        let mut level = 0;
        loop {
            let lv = &self.levels[level];
            if level > 0 && lv.written == 0 && lv.children.len() == 1 {
                return Ok(Some(lv.children[0].1));
            }
            if lv.is_empty() {
                return Ok(None);
            }
            // Writing the last node feeds the level above (closing a pending one there first).
            self.write_node(level)?;
            level += 1;
        }
    }
}

/// A decoded node; keys of any length up to `MAX_KEY` (the typed API checks K).
enum Node {
    Leaf(Vec<(Vec<u8>, Vec<u8>)>),
    Internal(Vec<(Vec<u8>, Root)>),
}

fn read_node<S: Store>(store: &S, root: &Root) -> Result<Node, TreeError<S::Error>> {
    let (cid, seed) = root;
    let ct = store.get(cid).map_err(TreeError::Store)?.ok_or(TreeError::Missing(*cid))?;
    let pt = open(cid, seed, &ct).map_err(|_| TreeError::Corrupt("doesn't open"))?;
    decode_node(&pt).map_err(|_| TreeError::Corrupt("malformed"))
}

fn decode_node(bytes: &[u8]) -> Result<Node, RecordError> {
    let mut r = Reader(bytes);
    if r.map_len()? != 2 {
        return Err(RecordError::Malformed("node fields"));
    }
    let node = match r.str()?.as_str() {
        "entries" => {
            let n = r.array_len()?;
            let mut entries = Vec::with_capacity(n.min(1 << 12));
            for _ in 0..n {
                if r.array_len()? != 2 {
                    return Err(RecordError::Malformed("entry"));
                }
                let k = key(&r.bin()?)?;
                entries.push((k, any_value(&mut r)?.to_vec()));
            }
            Node::Leaf(entries)
        }
        "children" => {
            let n = r.array_len()?;
            let mut children = Vec::with_capacity(n.min(1 << 12));
            for _ in 0..n {
                if r.array_len()? != 3 {
                    return Err(RecordError::Malformed("child"));
                }
                let k = key(&r.bin()?)?;
                let cid = Cid::from_bytes(r.bin()?.try_into().map_err(|_| RecordError::Malformed("cid"))?)
                    .ok_or(RecordError::Malformed("CID version"))?;
                let seed = Seed(r.bin()?.try_into().map_err(|_| RecordError::Malformed("seed"))?);
                children.push((k, (cid, seed)));
            }
            Node::Internal(children)
        }
        _ => return Err(RecordError::Malformed("node kind")),
    };
    if r.str()? != "level" {
        return Err(RecordError::Malformed("node level"));
    }
    let leaf = matches!(node, Node::Leaf(_));
    match r.value(0)? {
        Value::Int(0) if leaf => {}
        Value::Int(l) if !leaf && (1..=255).contains(&l) => {}
        _ => return Err(RecordError::Malformed("node level")),
    }
    if !r.0.is_empty() {
        return Err(RecordError::Malformed("trailing bytes"));
    }
    Ok(node)
}

fn key(b: &[u8]) -> Result<Vec<u8>, RecordError> {
    if b.is_empty() || b.len() > MAX_KEY {
        return Err(RecordError::Malformed("key"));
    }
    Ok(b.to_vec())
}

/// Reads one msgpack value of any kind, maps included (stamped records are
/// maps; `Reader::value` reads only attribute values), returning its bytes.
fn any_value<'a>(r: &mut Reader<'a>) -> Result<&'a [u8], RecordError> {
    let start = r.0;
    skip_any(r, 0)?;
    Ok(&start[..start.len() - r.0.len()])
}

fn skip_any(r: &mut Reader, depth: usize) -> Result<(), RecordError> {
    if depth > 32 {
        return Err(RecordError::Malformed("nesting too deep"));
    }
    let t = *r.0.first().ok_or(RecordError::Malformed("truncated"))?;
    match t {
        0x80..=0x8f | 0xde | 0xdf => {
            let n = r.map_len()?;
            for _ in 0..n {
                skip_any(r, depth + 1)?;
                skip_any(r, depth + 1)?;
            }
        }
        0x90..=0x9f | 0xdc | 0xdd => {
            let n = r.array_len()?;
            for _ in 0..n {
                skip_any(r, depth + 1)?;
            }
        }
        _ => {
            r.value(depth)?;
        }
    }
    Ok(())
}

/// The value stored under `key`, if any.
pub fn get<S: Store, const K: usize>(store: &S, root: &Root, key: &[u8; K]) -> Result<Option<Vec<u8>>, TreeError<S::Error>> {
    let mut node = read_node(store, root)?;
    loop {
        match node {
            Node::Leaf(entries) => return Ok(entries.into_iter().find(|(k, _)| k.as_slice() == key.as_slice()).map(|(_, v)| v)),
            Node::Internal(children) => {
                let Some((_, child)) = children.iter().rev().find(|(first, _)| first.as_slice() <= key.as_slice()) else { return Ok(None) };
                node = read_node(store, child)?;
            }
        }
    }
}

/// Every entry, by key.
pub fn read_all<S: Store, const K: usize>(store: &S, root: &Root) -> Result<KeyedEntries<K>, TreeError<S::Error>> {
    let mut out = Vec::new();
    for leaf in leaves(store, root)? {
        if let Node::Leaf(entries) = read_node(store, &leaf)? {
            for (k, v) in entries {
                out.push((k.as_slice().try_into().map_err(|_| TreeError::Corrupt("key length"))?, v));
            }
        }
    }
    Ok(out)
}

/// Calls `f` for every entry, by key, holding one path of nodes at a time
/// (not the whole tree, as [`read_all`] does).
pub fn for_each<S: Store, const K: usize>(
    store: &S,
    root: &Root,
    mut f: impl FnMut([u8; K], Vec<u8>) -> Result<(), TreeError<S::Error>>,
) -> Result<(), TreeError<S::Error>> {
    walk(store, root, false, &mut f)
}

/// [`for_each`] over the leaves held here, skipping subtrees that aren't
/// (a partial state, as [`read_present`]).
pub fn for_each_present<S: Store, const K: usize>(
    store: &S,
    root: &Root,
    mut f: impl FnMut([u8; K], Vec<u8>) -> Result<(), TreeError<S::Error>>,
) -> Result<(), TreeError<S::Error>> {
    walk(store, root, true, &mut f)
}

/// The leaves held here under `root`, each whole and in key order: `f`
/// gets a leaf's entries at a time (subtrees not held are skipped).
pub fn for_each_present_leaf<S: Store, const K: usize>(
    store: &S,
    root: &Root,
    f: &mut impl FnMut(Vec<([u8; K], Vec<u8>)>) -> Result<(), TreeError<S::Error>>,
) -> Result<(), TreeError<S::Error>> {
    let Some(ct) = store.get(&root.0).map_err(TreeError::Store)? else { return Ok(()) };
    let pt = open(&root.0, &root.1, &ct).map_err(|_| TreeError::Corrupt("doesn't open"))?;
    match decode_node(&pt).map_err(|_| TreeError::Corrupt("malformed"))? {
        Node::Leaf(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                out.push((k.as_slice().try_into().map_err(|_| TreeError::Corrupt("key length"))?, v));
            }
            f(out)?;
        }
        Node::Internal(children) => {
            for (_, c) in children {
                for_each_present_leaf(store, &c, f)?;
            }
        }
    }
    Ok(())
}

fn walk<S: Store, const K: usize>(
    store: &S,
    root: &Root,
    skip_missing: bool,
    f: &mut impl FnMut([u8; K], Vec<u8>) -> Result<(), TreeError<S::Error>>,
) -> Result<(), TreeError<S::Error>> {
    let ct = match store.get(&root.0).map_err(TreeError::Store)? {
        Some(ct) => ct,
        None if skip_missing => return Ok(()),
        None => return Err(TreeError::Missing(root.0)),
    };
    let pt = open(&root.0, &root.1, &ct).map_err(|_| TreeError::Corrupt("doesn't open"))?;
    match decode_node(&pt).map_err(|_| TreeError::Corrupt("malformed"))? {
        Node::Leaf(entries) => {
            for (k, v) in entries {
                f(k.as_slice().try_into().map_err(|_| TreeError::Corrupt("key length"))?, v)?;
            }
        }
        Node::Internal(children) => {
            for (_, c) in children {
                walk(store, &c, skip_missing, f)?;
            }
        }
    }
    Ok(())
}

/// The first node on `key`'s path from the root that isn't in the store, if
/// any: fetching it and asking again walks the path down (partial state,
/// a member that holds only the records it needs, ADR-0018).
pub fn missing_on_path<S: Store>(store: &S, root: &Root, key: &[u8]) -> Result<Option<Root>, TreeError<S::Error>> {
    let mut at = *root;
    loop {
        if store.get(&at.0).map_err(TreeError::Store)?.is_none() {
            return Ok(Some(at));
        }
        match read_node(store, &at)? {
            Node::Leaf(_) => return Ok(None),
            Node::Internal(children) => {
                let Some((_, child)) = children.iter().rev().find(|(first, _)| first.as_slice() <= key).or(children.first()) else {
                    return Ok(None);
                };
                at = *child;
            }
        }
    }
}

/// The nodes on `key`'s path that are held here, root first (up to the
/// first missing one).
pub fn path_held<S: Store>(store: &S, root: &Root, key: &[u8]) -> Result<Vec<Root>, TreeError<S::Error>> {
    let mut out = Vec::new();
    let mut at = *root;
    while store.get(&at.0).map_err(TreeError::Store)?.is_some() {
        out.push(at);
        match read_node(store, &at)? {
            Node::Leaf(_) => break,
            Node::Internal(children) => {
                let Some((_, child)) = children.iter().rev().find(|(first, _)| first.as_slice() <= key).or(children.first()) else { break };
                at = *child;
            }
        }
    }
    Ok(out)
}

/// Every entry in the leaves held here, skipping subtrees that aren't (a
/// partial state: each leaf held is complete, so its records are exact).
pub fn read_present<S: Store, const K: usize>(store: &S, root: &Root) -> Result<KeyedEntries<K>, TreeError<S::Error>> {
    let mut out: KeyedEntries<K> = Vec::new();
    let mut stack = vec![*root];
    while let Some(n) = stack.pop() {
        if store.get(&n.0).map_err(TreeError::Store)?.is_none() {
            continue;
        }
        match read_node(store, &n)? {
            Node::Leaf(entries) => {
                for (k, v) in entries {
                    out.push((k.as_slice().try_into().map_err(|_| TreeError::Corrupt("key length"))?, v));
                }
            }
            Node::Internal(children) => stack.extend(children.into_iter().rev().map(|(_, c)| c)),
        }
    }
    out.sort_by_key(|(k, _)| *k);
    Ok(out)
}

/// Every entry whose key starts with `prefix`, by key, reading only the
/// nodes that can hold such keys (a blind index lookup, ADR-0019).
pub fn scan_prefix<S: Store>(store: &S, root: &Root, prefix: &[u8]) -> Result<RawEntries, TreeError<S::Error>> {
    let mut out = Vec::new();
    let mut stack = vec![*root];
    while let Some(n) = stack.pop() {
        match read_node(store, &n)? {
            Node::Leaf(entries) => out.extend(entries.into_iter().filter(|(k, _)| k.starts_with(prefix))),
            Node::Internal(children) => {
                // Child i holds keys from its first key up to the next child's.
                let mut take = Vec::new();
                for (i, (first, child)) in children.iter().enumerate() {
                    let starts_before_end = first.starts_with(prefix) || first.as_slice() < prefix;
                    let ends_after_start = children.get(i + 1).is_none_or(|(next, _)| next.as_slice() > prefix);
                    if starts_before_end && ends_after_start {
                        take.push(*child);
                    }
                }
                stack.extend(take.into_iter().rev());
            }
        }
    }
    Ok(out)
}

/// Every node of the tree (its chunks), root first.
pub fn nodes<S: Store>(store: &S, root: &Root) -> Result<Vec<Root>, TreeError<S::Error>> {
    let mut out = vec![*root];
    let mut i = 0;
    while i < out.len() {
        if let Node::Internal(children) = read_node(store, &out[i])? {
            out.extend(children.into_iter().map(|(_, c)| c));
        }
        i += 1;
    }
    Ok(out)
}

/// Nodes not in `store` whose parent is (or the root): what to fetch next to
/// hold the whole tree.
pub fn missing<S: Store>(store: &S, root: &Root) -> Result<Vec<Root>, TreeError<S::Error>> {
    let mut out = Vec::new();
    let mut stack = vec![*root];
    while let Some(n) = stack.pop() {
        if store.get(&n.0).map_err(TreeError::Store)?.is_none() {
            out.push(n);
        } else if let Node::Internal(children) = read_node(store, &n)? {
            stack.extend(children.into_iter().map(|(_, c)| c));
        }
    }
    Ok(out)
}

/// The leaf nodes under `root`, in key order (reads only internal nodes).
fn leaves<S: Store>(store: &S, root: &Root) -> Result<Vec<Root>, TreeError<S::Error>> {
    match read_node(store, root)? {
        Node::Leaf(_) => Ok(vec![*root]),
        Node::Internal(children) => {
            let mut out = Vec::new();
            for (_, c) in children {
                out.extend(leaves(store, &c)?);
            }
            Ok(out)
        }
    }
}

/// Keys whose entries differ between two trees (added, removed or changed).
/// Leaves both trees share (same CID) aren't read at all.
pub fn diff<S: Store>(store: &S, a: Option<&Root>, b: Option<&Root>) -> Result<Vec<RecordId>, TreeError<S::Error>> {
    let la = a.map(|r| leaves(store, r)).transpose()?.unwrap_or_default();
    let lb = b.map(|r| leaves(store, r)).transpose()?.unwrap_or_default();
    let ca: std::collections::HashSet<Cid> = la.iter().map(|(c, _)| *c).collect();
    let cb: std::collections::HashSet<Cid> = lb.iter().map(|(c, _)| *c).collect();
    let mut ea = std::collections::BTreeMap::new();
    let mut eb = std::collections::BTreeMap::new();
    for leaf in la.iter().filter(|(c, _)| !cb.contains(c)) {
        if let Node::Leaf(entries) = read_node(store, leaf)? {
            ea.extend(entries);
        }
    }
    for leaf in lb.iter().filter(|(c, _)| !ca.contains(c)) {
        if let Node::Leaf(entries) = read_node(store, leaf)? {
            eb.extend(entries);
        }
    }
    let mut keys: Vec<Vec<u8>> = ea.keys().chain(eb.keys()).cloned().collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|k| ea.get(k) != eb.get(k))
        .map(|k| k.as_slice().try_into().map_err(|_| TreeError::Corrupt("key length")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Mem(HashMap<Cid, Vec<u8>>, usize);
    impl Store for Mem {
        type Error = std::convert::Infallible;
        fn put(&mut self, cid: Cid, ct: Vec<u8>) -> Result<(), Self::Error> {
            if self.0.insert(cid, ct).is_none() {
                self.1 += 1;
            }
            Ok(())
        }
        fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, Self::Error> {
            Ok(self.0.get(cid).cloned())
        }
    }

    fn entries(n: u32, salt: u8) -> Entries {
        let mut v: Entries = (0..n)
            .map(|i| {
                let mut k = [0u8; 16];
                k[..4].copy_from_slice(&i.to_be_bytes());
                let k: RecordId = Sha256::digest(k)[..16].try_into().unwrap();
                let mut val = Vec::new();
                crate::record::write_value(&mut val, &Value::Str(format!("value {i} {salt}")));
                (k, val)
            })
            .collect();
        v.sort_by_key(|(k, _)| *k);
        v
    }

    #[test]
    fn a_path_fetched_on_demand_gives_exact_records() {
        let secret = ConvergenceSecret::for_record(&[6; 32], b"tree");
        let mut full = Mem::default();
        let all = entries(3000, 1);
        let root = build(&mut full, &secret, all.clone()).unwrap().unwrap();
        let mut part = Mem::default();
        let want = all[1777].0;
        let mut fetched = 0;
        while let Some((cid, _)) = missing_on_path(&part, &root, &want).unwrap() {
            part.put(cid, full.0[&cid].clone()).unwrap();
            fetched += 1;
        }
        assert!((2..=4).contains(&fetched), "root to leaf: {fetched}");
        assert_eq!(get(&part, &root, &want).unwrap(), Some(all[1777].1.clone()));
        let present: Entries = read_present(&part, &root).unwrap();
        assert!(present.contains(&all[1777]));
        assert!(present.len() < 200, "one leaf's worth, not the tree: {}", present.len());
        assert!(present.iter().all(|e| all.contains(e)));
    }

    #[test]
    fn build_get_read_and_diff() {
        let secret = ConvergenceSecret::for_record(&[5; 32], b"tree");
        let mut st = Mem::default();
        let a = entries(3000, 0);
        let root = build(&mut st, &secret, a.clone()).unwrap().unwrap();
        assert_eq!(read_all(&st, &root).unwrap(), a);
        assert_eq!(get(&st, &root, &a[1234].0).unwrap(), Some(a[1234].1.clone()));
        assert_eq!(get(&st, &root, &[0xee; 16]).unwrap(), None);

        // Change one value: only that leaf and its ancestors are new.
        let mut b = a.clone();
        let mut v = Vec::new();
        crate::record::write_value(&mut v, &Value::Int(7));
        b[1234].1 = v;
        let before = st.1;
        let root_b = build(&mut st, &secret, b.clone()).unwrap().unwrap();
        let new_nodes = st.1 - before;
        assert!(new_nodes <= 4, "one leaf plus its path: {new_nodes}");
        assert_eq!(diff(&st, Some(&root), Some(&root_b)).unwrap(), vec![a[1234].0]);

        // Same entries, same root; deleting an entry changes only around it.
        assert_eq!(build(&mut st, &secret, a.clone()).unwrap().unwrap(), root);
        let mut c = a.clone();
        let gone = c.remove(10).0;
        let root_c = build(&mut st, &secret, c).unwrap().unwrap();
        assert_eq!(diff(&st, Some(&root), Some(&root_c)).unwrap(), vec![gone]);
        assert_eq!(build(&mut st, &secret, Entries::new()).unwrap(), None);
    }
}
