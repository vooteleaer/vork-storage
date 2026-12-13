//! Each library's change log, kept in the index (ADR-0040).

use std::collections::BTreeMap;

use vork_core::record::{Record, Value};
use vork_store::{SlabStore, CHANGE_LOG_MAX};

fn store() -> (tempfile::TempDir, SlabStore) {
    let dir = tempfile::tempdir().unwrap();
    let mut st = SlabStore::open(dir.path()).unwrap();
    st.set_sync(false);
    (dir, st)
}

fn rec(id: u8) -> Record {
    Record { id: [id; 16], attrs: BTreeMap::from([("name".to_string(), Value::Str(format!("r{id}")))]), blocks: vec![] }
}

fn put(st: &SlabStore, ns: &str, ids: &[u8]) -> u64 {
    let changes: Vec<_> = ids.iter().map(|i| ([*i; 16], Some(rec(*i)))).collect();
    st.apply_records(ns, &changes).unwrap()
}

#[test]
fn changes_are_counted_and_told() {
    let (_d, st) = store();
    let c0 = st.change_count("p").unwrap();
    let c1 = put(&st, "p", &[1, 2]);
    assert_eq!(c1, c0 + 1);
    let c2 = st.apply_records("p", &[([1; 16], None)]).unwrap();
    assert_eq!(c2, c1 + 1);
    assert_eq!(st.changes_since("p", c0).unwrap(), (c2, Some(vec![[1; 16], [2; 16]])));
    assert_eq!(st.changes_since("p", c1).unwrap(), (c2, Some(vec![[1; 16]])));
    assert_eq!(st.changes_since("p", c2).unwrap(), (c2, Some(vec![])));
    assert_eq!(st.changes_since("p", c0 - 1).unwrap().1, None);
    assert_eq!(st.changes_since("p", c2 + 1).unwrap().1, None);
    // Nothing to apply: no change, the count as it is.
    assert_eq!(st.apply_records("p", &[]).unwrap(), c2);
}

#[test]
fn log_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let (before, now) = {
        let st = SlabStore::open(dir.path()).unwrap();
        let before = st.change_count("p").unwrap();
        let now = put(&st, "p", &[7]);
        (before, now)
    };
    let st = SlabStore::open(dir.path()).unwrap();
    assert_eq!(st.change_count("p").unwrap(), now);
    assert_eq!(st.changes_since("p", before).unwrap(), (now, Some(vec![[7; 16]])));
}

#[test]
fn fresh_log_starts_above_every_earlier_count() {
    let (_d, st) = store();
    for i in 0..3 {
        put(&st, "a", &[i]);
    }
    let a = st.change_count("a").unwrap();
    assert!(st.log_afresh("b").unwrap() > a);
    let c = st.change_count("c").unwrap();
    assert!(c > a);
    let a2 = st.log_afresh("a").unwrap();
    assert!(a2 > c);
    assert_eq!(st.changes_since("a", a).unwrap().1, None);
    assert_eq!(st.changes_since("a", a2).unwrap(), (a2, Some(vec![])));
}

#[test]
fn the_oldest_changes_drop_past_the_limit() {
    let (_d, st) = store();
    let before = st.change_count("p").unwrap();
    let many: Vec<_> = (0..CHANGE_LOG_MAX as u32).map(|i| {
        let mut id = [0u8; 16];
        id[..4].copy_from_slice(&i.to_be_bytes());
        (id, Some(Record { id, attrs: BTreeMap::new(), blocks: vec![] }))
    }).collect();
    let first = st.apply_records("p", &many).unwrap();
    let second = put(&st, "p", &[200]);
    assert_eq!(st.changes_since("p", before).unwrap().1, None);
    assert_eq!(st.changes_since("p", first).unwrap(), (second, Some(vec![[200; 16]])));
}

#[test]
fn replace_logs_only_what_differs() {
    let (_d, st) = store();
    put(&st, "p", &[1, 2, 3]);
    let before = st.change_count("p").unwrap();
    let mut two = rec(2);
    two.attrs.insert("name".into(), Value::Str("changed".into()));
    let now = st.replace_namespace("p", &[rec(1), two, rec(4)]).unwrap();
    assert_eq!(st.changes_since("p", before).unwrap(), (now, Some(vec![[2; 16], [3; 16], [4; 16]])));
}

#[test]
fn leaving_drops_the_log() {
    let (_d, st) = store();
    let count = put(&st, "p", &[1]);
    st.leave_namespace("p").unwrap();
    assert_eq!(st.changes_since("p", count).unwrap().1, None);
}

#[test]
fn a_logged_close_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    {
        let st = SlabStore::open(dir.path()).unwrap();
        // A store no vorkd of ADR-0040 closed: its logs can't be trusted.
        assert!(!st.take_logged_close().unwrap());
        st.mark_logged_close().unwrap();
    }
    let st = SlabStore::open(dir.path()).unwrap();
    assert!(st.take_logged_close().unwrap());
    // Taken: a run that doesn't mark it (an older vorkd, a crash) leaves it unmarked.
    assert!(!st.take_logged_close().unwrap());
}
