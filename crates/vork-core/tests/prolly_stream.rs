//! Trees and checkpoints built from a stream are the ones built from a whole
//! collection (ADR-0042).

use std::collections::{BTreeMap, HashMap};

use sha2::{Digest, Sha256};
use vork_core::{
    checkpoint::{state_secret, Checkpoint, Frontier},
    merge::Control,
    ops::{Op, State, WriterCommit, WriterKey},
    prolly::{self, Builder, TreeError},
    record::{RecordId, Value},
    Cid, ConvergenceSecret, Store,
};

#[derive(Default)]
struct Mem(HashMap<Cid, Vec<u8>>);
impl Store for Mem {
    type Error = std::convert::Infallible;
    fn put(&mut self, cid: Cid, ct: Vec<u8>) -> Result<(), Self::Error> {
        self.0.insert(cid, ct);
        Ok(())
    }
    fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(self.0.get(cid).cloned())
    }
}

fn entries(n: u32) -> Vec<(RecordId, Vec<u8>)> {
    let mut v: Vec<(RecordId, Vec<u8>)> = (0..n)
        .map(|i| {
            let k: RecordId = Sha256::digest(i.to_be_bytes())[..16].try_into().unwrap();
            let text = format!("value {i}");
            let mut val = vec![0xa0 | text.len() as u8];
            val.extend_from_slice(text.as_bytes());
            (k, val)
        })
        .collect();
    v.sort_by_key(|(k, _)| *k);
    v
}

#[test]
fn streamed_tree_has_the_same_root() {
    let secret = ConvergenceSecret::for_record(&[7; 32], b"tree");
    // Roots and node counts the whole-collection `build` gave before streaming existed.
    let known: [(u32, &str, usize); 6] = [
        (0, "", 0),
        (1, "0107dcedb18eb34c429218d394d942ebb4b7eb541767f51147084e4ec7a7672e09", 1),
        (2, "01c0dc981dc30f88d514ed143e348d48485228f5296511270cf932f0ba1677d9cc", 1),
        (31, "01c845b018deab564ed9bceffa177d701ad5e668d13c9cf1eb0022bfbe49b65ec2", 1),
        (1_000, "01bda247a1454dc1d2627aadb7e0744359be2d08c391594b2936c3fe55e278d74a", 32),
        (50_000, "01dbe8011be9055bc544a0699b1e23f3ae3f0b189eb268bac3a92aa7d9ff0593fa", 1674),
    ];
    for (n, cid, nodes) in known {
        let all = entries(n);
        let mut a = Mem::default();
        let whole = prolly::build(&mut a, &secret, all.clone()).unwrap();
        let mut b = Mem::default();
        let mut builder = Builder::<Mem, 16>::new(&mut b, &secret);
        for (k, v) in all {
            builder.push(k, v).unwrap();
        }
        let streamed = builder.finish().unwrap();
        assert_eq!(streamed, whole, "{n} entries");
        assert_eq!(streamed.map(|(c, _)| c.to_string()).unwrap_or_default(), cid, "{n} entries: root as before");
        assert_eq!(b.0.len(), nodes, "{n} entries: node count");
        assert_eq!(a.0, b.0, "same nodes, {n} entries");
    }
}

#[test]
fn streamed_tree_reads_back_in_order() {
    let secret = ConvergenceSecret::for_record(&[7; 32], b"tree");
    let all = entries(3_000);
    let mut st = Mem::default();
    let root = prolly::build(&mut st, &secret, all.clone()).unwrap().unwrap();
    let mut got = Vec::new();
    prolly::for_each(&st, &root, |k: RecordId, v| {
        got.push((k, v));
        Ok(())
    })
    .unwrap();
    assert_eq!(got, all);
    // A store holding only the root: nothing present below it.
    let mut part = Mem::default();
    part.put(root.0, st.0[&root.0].clone()).unwrap();
    let mut n = 0;
    prolly::for_each_present(&part, &root, |_: RecordId, _| {
        n += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(n, 0);
    // Some leaves present, some not: exactly the present leaves' entries, by key.
    let leaves: Vec<_> = prolly::nodes(&st, &root).unwrap().into_iter().filter(|n| *n != root && prolly::nodes(&st, n).unwrap().len() == 1).collect();
    assert!(leaves.len() > 4, "{} leaves", leaves.len());
    let mut part = Mem::default();
    for n in prolly::nodes(&st, &root).unwrap() {
        let is_leaf = leaves.contains(&n);
        // Every internal node, every second leaf.
        if !is_leaf || leaves.iter().position(|l| *l == n).unwrap() % 2 == 0 {
            part.put(n.0, st.0[&n.0].clone()).unwrap();
        }
    }
    let mut expect = Vec::new();
    for n in leaves.iter().step_by(2) {
        prolly::for_each(&st, n, |k: RecordId, v| {
            expect.push((k, v));
            Ok(())
        })
        .unwrap();
    }
    expect.sort();
    let mut got = Vec::new();
    prolly::for_each_present(&part, &root, |k: RecordId, v| {
        got.push((k, v));
        Ok(())
    })
    .unwrap();
    assert!(!got.is_empty() && got.len() < all.len());
    assert_eq!(got, expect);
}

#[test]
fn unsorted_push_is_refused() {
    let secret = ConvergenceSecret::for_record(&[7; 32], b"tree");
    let mut st = Mem::default();
    let mut b = Builder::<Mem, 16>::new(&mut st, &secret);
    b.push([2; 16], vec![0xc0]).unwrap();
    assert!(matches!(b.push([1; 16], vec![0xc0]), Err(TreeError::Corrupt("unsorted"))));
    assert!(matches!(b.push([2; 16], vec![0xc0]), Err(TreeError::Corrupt("unsorted"))));
    b.push([3; 16], vec![0xc0]).unwrap();
}

#[test]
fn streamed_checkpoint_matches_one_from_state() {
    const ALICE: WriterKey = [0xa1; 32];
    let ops: Vec<Op> = (0..2_000u32)
        .map(|i| {
            let id: RecordId = Sha256::digest(i.to_be_bytes())[..16].try_into().unwrap();
            if i % 7 == 3 {
                Op::Delete(id)
            } else {
                Op::Set(id, "n".into(), Value::Int(i as i64))
            }
        })
        .collect();
    let mut chains = BTreeMap::new();
    chains.insert(ALICE, vec![WriterCommit { seq: 1, time_ms: 10, ops }]);
    let state = State::build(&ALICE, &chains, 1_000);
    let frontier = vec![Frontier { writer: ALICE, seq: 1, time_ms: 10, commit: Cid::of(b"c") }];
    let secret = state_secret(&[1; 32]);

    let mut a = Mem::default();
    let from_state = Checkpoint::save(&mut a, &secret, &state, frontier.clone()).unwrap();

    let mut pruned = state.clone();
    pruned.prune(&pruned.prunable(&[(ALICE, 1, 10)]));
    let control = Control::new(&ALICE, pruned.control().to_vec(), pruned.high());
    let mut b = Mem::default();
    let streamed = Checkpoint::save_streamed(&mut b, &secret, &control, frontier, pruned.stamped().into_iter()).unwrap();

    assert!(from_state.state.is_some());
    assert_eq!(streamed.encode(), from_state.encode());
    assert_eq!(a.0, b.0);

    // Streaming it back gives the records `load` does.
    let loaded = streamed.load(&b, &ALICE).unwrap();
    let mut seen = Vec::new();
    streamed.for_each(&b, |id, r| seen.push((id, r))).unwrap();
    assert_eq!(seen, loaded.stamped());
    let mut present = Vec::new();
    streamed.for_each_present(&b, |id, r| present.push((id, r))).unwrap();
    assert_eq!(present, seen);
}

/// Entries that close leaves by size alone (two 33 kB values each) and whose
/// keys are boundaries at neither of the first two levels, so internal nodes
/// close by size too (at MAX_NODE / (2 * 16 + 65) children).
fn capped_entries(n: u32) -> Vec<(RecordId, Vec<u8>)> {
    let mut val = vec![0xc5, 0x80, 0xe8]; // bin 16 with 33 000 bytes
    val.resize(3 + 33_000, 7);
    let mut v: Vec<RecordId> = (0u32..)
        .map(|i| -> RecordId { Sha256::digest(i.to_be_bytes())[..16].try_into().unwrap() })
        .filter(|k| !prolly::boundary(0, k) && !prolly::boundary(1, k))
        .take(n as usize)
        .collect();
    v.sort();
    v.into_iter().map(|k| (k, val.clone())).collect()
}

#[test]
fn size_caps_at_leaf_and_internal_level_give_the_old_root() {
    let secret = ConvergenceSecret::for_record(&[7; 32], b"tree");
    let all = capped_entries(3_000);
    let mut a = Mem::default();
    let whole = prolly::build(&mut a, &secret, all.clone()).unwrap().unwrap();
    let mut b = Mem::default();
    let mut builder = Builder::<Mem, 16>::new(&mut b, &secret);
    for (k, v) in all {
        builder.push(k, v).unwrap();
    }
    assert_eq!(builder.finish().unwrap(), Some(whole));
    // As the whole-collection `build` gave it before streaming existed: 1 500
    // leaves, three internal nodes closed by size (675 children each) and a root.
    assert_eq!(whole.0.to_string(), "0146345c6e046bfb7331d2acadf6a518a024605e27ed2dd577a634b988c32a2b44");
    assert_eq!(a.0.len(), 1504);
    assert_eq!(b.0.len(), 1504);
}
