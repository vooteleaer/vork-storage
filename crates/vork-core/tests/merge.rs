//! The CRDT's rules per record and its control part on their own (ADR-0042)
//! give exactly what `State` gives.

use std::collections::BTreeMap;

use vork_core::merge::{split_commits, Control};
use vork_core::ops::{accepted, Op, Right, StampedRecord, State, WriterCommit, WriterKey};
use vork_core::record::{RecordId, Value};

const ALICE: WriterKey = [1; 32];
const BOB: WriterKey = [2; 32];
const EVE: WriterKey = [3; 32];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// A random history: three writers, grants and revokes, data ops on 20 ids.
fn history(rnd: &mut Rng) -> BTreeMap<WriterKey, Vec<WriterCommit>> {
    let writers = [ALICE, BOB, EVE];
    let ids: Vec<RecordId> = (0..20u8).map(|i| [i; 16]).collect();
    let keys = ["a", "b", "c"];
    let mut chains: BTreeMap<WriterKey, Vec<WriterCommit>> = BTreeMap::new();
    for w in writers {
        let mut t = 0;
        for _ in 0..rnd.below(6) {
            t += rnd.below(50);
            let ops = (0..1 + rnd.below(5))
                .map(|_| {
                    let id = ids[rnd.below(20) as usize];
                    let k = keys[rnd.below(3) as usize].to_string();
                    match rnd.below(11) {
                        0..=3 => Op::Set(id, k, Value::Int(rnd.below(5) as i64)),
                        4 => Op::Unset(id, k),
                        5 => Op::Blocks(id, vec![]),
                        6 => Op::Delete(id),
                        7 | 8 => {
                            let rights = if rnd.below(2) == 0 { vec![Right::Write] } else { vec![Right::Write, Right::Grant] };
                            Op::Grant(writers[rnd.below(3) as usize], rights)
                        }
                        9 => Op::Revoke(writers[rnd.below(3) as usize]),
                        _ => Op::Set(id, k, Value::Bool(true)),
                    }
                })
                .collect();
            let list = chains.entry(w).or_default();
            let seq = list.len() as u64 + 1;
            list.push(WriterCommit { seq, time_ms: t, ops });
        }
    }
    chains
}

#[test]
fn per_record_rules_match_state() {
    let mut rnd = Rng(0x2545_f491_4f6c_dd1d);
    for round in 0..200 {
        let chains = history(&mut rnd);
        let expect = State::build(&ALICE, &chains, 10_000);
        let commits: Vec<(WriterKey, &WriterCommit)> =
            chains.iter().flat_map(|(w, c)| accepted(c, 10_000).into_iter().map(|c| (*w, c))).collect();
        let (control, mut data) = split_commits(&commits);
        assert!(control.windows(2).all(|w| w[0].0 < w[1].0), "control sorted by stamp");
        for i in (1..data.len()).rev() {
            data.swap(i, rnd.below(i as u64 + 1) as usize);
        }
        let mut c = Control::new(&ALICE, control, None);
        let mut records: BTreeMap<RecordId, StampedRecord> = BTreeMap::new();
        for (s, op) in &data {
            c.note_data(*s);
            if !c.allows(s, op) {
                continue;
            }
            let id = match op {
                Op::Set(id, ..) | Op::Unset(id, _) | Op::Blocks(id, _) | Op::Delete(id) => *id,
                _ => continue,
            };
            records.entry(id).or_default().apply(*s, op);
        }
        let got: Vec<_> = records.iter().filter_map(|(id, r)| r.visible(*id)).collect();
        assert_eq!(got, expect.records(), "round {round}");
        assert_eq!(c.high(), expect.high(), "round {round}");
        assert_eq!(c.control(), expect.control(), "round {round}");
        let (want, have) = (expect.merged_meta(), c.merged_meta());
        assert_eq!((have.writers, have.limits), (want.writers, want.limits), "round {round}");
    }
}

#[test]
fn join_keeps_the_newer_stamp_either_way() {
    let id: RecordId = [9; 16];
    let mut a = StampedRecord::default();
    let mut b = StampedRecord::default();
    a.apply((10, ALICE, 1, 0), &Op::Set(id, "x".into(), Value::Int(1)));
    b.apply((20, BOB, 1, 0), &Op::Set(id, "x".into(), Value::Int(2)));
    b.apply((5, BOB, 0, 0), &Op::Set(id, "y".into(), Value::Int(3)));
    a.apply((30, ALICE, 2, 0), &Op::Unset(id, "y".into()));
    a.apply((15, ALICE, 1, 1), &Op::Blocks(id, vec![]));
    b.apply((12, BOB, 1, 1), &Op::Delete(id));
    a.apply((11, ALICE, 1, 2), &Op::Delete(id));
    let mut ab = a.clone();
    ab.join(&b);
    let mut ba = b.clone();
    ba.join(&a);
    assert_eq!(ab, ba);
    assert_eq!(ab.fields["x"], ((20, BOB, 1, 0), Some(Value::Int(2))));
    assert_eq!(ab.fields["y"], ((30, ALICE, 2, 0), None));
    assert_eq!(ab.live, Some((20, BOB, 1, 0)));
    assert_eq!(ab.deleted, Some((12, BOB, 1, 1)));
    assert_eq!(ab.blocks.as_ref().map(|(s, _)| *s), Some((15, ALICE, 1, 1)));
    // Joining what it already holds changes nothing.
    let mut again = ab.clone();
    again.join(&a);
    assert_eq!(again, ab);
}

#[test]
fn control_round_trips() {
    let mut id = [0u8; 64];
    id[32..].copy_from_slice(&BOB);
    let control = vec![
        ((10, ALICE, 1, 0), Op::Grant(BOB, vec![Right::Grant, Right::Write])), // as decoded: sorted
        ((20, BOB, 1, 0), Op::Identity(id)),
        ((25, BOB, 1, 1), Op::Node([4; 16])),
        ((30, BOB, 2, 0), Op::Grant(EVE, vec![Right::Write])),
        ((40, ALICE, 2, 0), Op::Rekey(1, vec![(ALICE, vec![1]), (BOB, vec![2])])),
        ((50, ALICE, 3, 0), Op::Revoke(EVE)),
    ];
    for high in [None, Some((45, EVE, 3, 2))] {
        let c = Control::new(&ALICE, control.clone(), high);
        let back = Control::decode(&ALICE, &c.encode()).unwrap();
        assert_eq!(back.merged_meta(), c.merged_meta());
        assert_eq!(back.high(), high);
        assert_eq!(back.control(), c.control());
        assert_eq!(back.encode(), c.encode());
    }
    assert!(Control::decode(&ALICE, b"\x90").is_err());
}
