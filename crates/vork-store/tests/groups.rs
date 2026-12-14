//! Group views (ADR-0041, Decision 2): a view's records grouped by a bucket
//! of one key, with counts and a representative.

use std::collections::BTreeMap;

use vork_core::record::{Record, RecordId, Value};
use vork_store::{Bucket, Filter, Group, GroupOp, GroupSet, Order, Since, SlabStore};

fn store() -> (tempfile::TempDir, SlabStore) {
    let dir = tempfile::tempdir().unwrap();
    let mut st = SlabStore::open(dir.path()).unwrap();
    st.set_sync(false);
    (dir, st)
}

fn rec(id: u8, attrs: &[(&str, Value)]) -> Record {
    Record { id: [id; 16], attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<BTreeMap<_, _>>(), blocks: vec![] }
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Changes as vorkd makes them: logged (ADR-0040).
fn put(st: &SlabStore, r: Record) {
    st.apply_records("p", &[(r.id, Some(r))]).unwrap();
}

fn del(st: &SlabStore, id: [u8; 16]) {
    st.apply_records("p", &[(id, None)]).unwrap();
}

fn groups(st: &SlabStore, key: &[&str], bucket: &str, order: &[&str], desc: bool) -> GroupSet {
    st.build_groups(&strs(&["p"]), Filter::default(), strs(key), Bucket::parse(bucket).unwrap(), Order::parse(&strs(order)).unwrap(), desc)
        .unwrap()
}

fn counts(g: &GroupSet) -> Vec<(String, u64)> {
    g.groups.iter().map(|g| (g.value.clone(), g.count)).collect()
}

fn ops(g: &GroupSet, v: u64) -> Vec<GroupOp> {
    match g.since(v) {
        Since::Ops(o) => o,
        Since::Reset => panic!("Reset for version {v}"),
    }
}

fn id(n: u8) -> (String, RecordId) {
    ("p".into(), [n; 16])
}

#[test]
fn months_of_ms_and_iso() {
    let (_d, st) = store();
    // 2024-08-15T12:00:00Z in ms.
    put(&st, rec(1, &[("mtime", Value::Int(1_723_723_200_000))]));
    put(&st, rec(2, &[("taken", s("2024-08-03T10:00:00+03:00")), ("mtime", Value::Int(0))]));
    put(&st, rec(3, &[("taken", s("2023-01-01"))]));
    put(&st, rec(4, &[("taken", s("not a date"))]));
    put(&st, rec(5, &[("title", s("no date at all"))]));
    // A multi-byte character where the day's digits are: no group, no panic.
    put(&st, rec(6, &[("taken", s("2024-08-1\u{e9}"))]));
    // Years outside 0..=9999 fall out.
    put(&st, rec(7, &[("mtime", Value::Int(i64::MIN))]));
    put(&st, rec(8, &[("mtime", Value::Int(300_000_000_000_000))]));
    put(&st, rec(9, &[("mtime", Value::Int(-100_000_000_000_000))]));
    let g = groups(&st, &["taken", "mtime"], "month", &["taken|mtime"], false);
    assert_eq!(counts(&g), vec![("2023-01".into(), 1), ("2024-08".into(), 2)]);
    let g = groups(&st, &["taken", "mtime"], "year", &["taken|mtime"], true);
    assert_eq!(counts(&g), vec![("2024".into(), 2), ("2023".into(), 1)]);
    let g = groups(&st, &["mtime"], "day", &["mtime"], false);
    assert_eq!(counts(&g), vec![("1970-01-01".into(), 1), ("2024-08-15".into(), 1)]);
}

#[test]
fn dir_groups_by_parent_folder() {
    let (_d, st) = store();
    put(&st, rec(1, &[("path", s("/Music/Asia/a.flac"))]));
    put(&st, rec(2, &[("path", s("/Music/Asia/b.flac"))]));
    put(&st, rec(3, &[("path", s("/Music/Europe/c.flac"))]));
    put(&st, rec(4, &[("path", s("/top.flac"))]));
    let g = groups(&st, &["path"], "dir", &["path"], false);
    assert_eq!(counts(&g), vec![("/".into(), 1), ("/Music/Asia".into(), 2), ("/Music/Europe".into(), 1)]);
    assert_eq!(g.groups[1].first, id(1));
}

#[test]
fn list_values_group_under_each() {
    let (_d, st) = store();
    put(&st, rec(1, &[("album", Value::List(vec![s("A"), s("B")])), ("taken", Value::Int(20))]));
    put(&st, rec(2, &[("album", Value::List(vec![s("B")])), ("taken", Value::Int(10))]));
    let mut g = groups(&st, &["album"], "value", &["taken desc"], false);
    assert_eq!(counts(&g), vec![("A".into(), 1), ("B".into(), 2)]);
    assert_eq!(g.groups[1].first, id(1));
    let v0 = g.version;
    put(&st, rec(1, &[("album", Value::List(vec![s("A")])), ("taken", Value::Int(20))]));
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(counts(&g), vec![("A".into(), 1), ("B".into(), 1)]);
    // A's count and first are unchanged; it is still told, since its
    // representative (photo 1) itself changed.
    assert_eq!(
        ops(&g, v0),
        vec![
            GroupOp::Upsert(0, Group { value: "A".into(), count: 1, first: id(1) }),
            GroupOp::Upsert(1, Group { value: "B".into(), count: 1, first: id(2) }),
        ]
    );
    assert!(!g.catch_up(&st).unwrap(), "nothing new");
}

#[test]
fn keys_groups_by_attribute_names() {
    assert_eq!(Bucket::parse("keys(person:)").unwrap(), Bucket::Keys("person:".into()));
    assert_eq!(Bucket::parse("prefix(2)").unwrap(), Bucket::Prefix(2));
    assert!(Bucket::parse("weekly").is_err());
    let (_d, st) = store();
    put(&st, rec(1, &[("person:x", s("1,2,3,4")), ("person:y", s(""))]));
    put(&st, rec(2, &[("person:x", s(""))]));
    put(&st, rec(3, &[("title", s("nobody"))]));
    let g = groups(&st, &[], "keys(person:)", &["title"], false);
    assert_eq!(counts(&g), vec![("person:x".into(), 2), ("person:y".into(), 1)]);
}

#[test]
fn representative_is_first_in_order() {
    let (_d, st) = store();
    put(&st, rec(1, &[("taken", s("2024-08-01"))]));
    put(&st, rec(2, &[("taken", s("2024-08-20"))]));
    put(&st, rec(3, &[("taken", s("2024-08-10"))]));
    put(&st, rec(4, &[("taken", s("2024-07-31"))]));
    let mut g = groups(&st, &["taken"], "month", &["taken desc"], true);
    assert_eq!(g.groups.iter().map(|g| (g.value.as_str(), g.first.clone())).collect::<Vec<_>>(), vec![("2024-08", id(2)), ("2024-07", id(4))]);
    let v0 = g.version;
    put(&st, rec(5, &[("taken", s("2024-08-25"))]));
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v0), vec![GroupOp::Upsert(0, Group { value: "2024-08".into(), count: 4, first: id(5) })]);
    // The representative's own keys change, its place doesn't: clients must refetch it.
    let v1 = g.version;
    put(&st, rec(5, &[("taken", s("2024-08-25")), ("title", s("new cover"))]));
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v1), vec![GroupOp::Upsert(0, Group { value: "2024-08".into(), count: 4, first: id(5) })]);
    // Another member changing without moving the first: nothing to tell.
    let v2 = g.version;
    put(&st, rec(1, &[("taken", s("2024-08-01")), ("title", s("x"))]));
    assert!(!g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v2), vec![]);
}

#[test]
fn int_values_group_in_number_order() {
    let (_d, st) = store();
    put(&st, rec(1, &[("season", Value::Int(10))]));
    put(&st, rec(2, &[("season", Value::Int(9))]));
    put(&st, rec(3, &[("season", s("extra"))]));
    let g = groups(&st, &["season"], "value", &[], false);
    assert_eq!(counts(&g), vec![("9".into(), 1), ("10".into(), 1), ("extra".into(), 1)]);
    let mut g = groups(&st, &["season"], "value", &[], true);
    assert_eq!(counts(&g), vec![("extra".into(), 1), ("10".into(), 1), ("9".into(), 1)]);
    let v0 = g.version;
    put(&st, rec(4, &[("season", Value::Int(100))]));
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v0), vec![GroupOp::Upsert(1, Group { value: "100".into(), count: 1, first: id(4) })]);
}

#[test]
fn empty_group_is_removed() {
    let (_d, st) = store();
    put(&st, rec(1, &[("genre", s("jazz"))]));
    put(&st, rec(2, &[("genre", s("rock"))]));
    put(&st, rec(3, &[("genre", s("rock"))]));
    let mut g = groups(&st, &["genre"], "value", &[], false);
    let v0 = g.version;
    del(&st, [1; 16]);
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v0), vec![GroupOp::Remove(0)]);
    assert_eq!(counts(&g), vec![("rock".into(), 2)]);
    // A new value comes back as an Upsert at its place.
    put(&st, rec(4, &[("genre", s("blues"))]));
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v0 + 1), vec![GroupOp::Upsert(0, Group { value: "blues".into(), count: 1, first: id(4) })]);
    assert_eq!(counts(&g), vec![("blues".into(), 1), ("rock".into(), 2)]);
}

#[test]
fn unreadable_record_rebuilds_and_resets() {
    let (_d, st) = store();
    put(&st, rec(1, &[("genre", s("jazz"))]));
    let mut g = groups(&st, &["genre"], "value", &[], false);
    let v0 = g.version;
    put(&st, rec(2, &[("genre", s("rock"))]));
    put(&st, rec(5, &[("genre", s("rock"))]));
    let read = |ns: &str, id: &RecordId| if *id == [5; 16] { Err(vork_store::StoreError::Full("unreadable")) } else { st.get_record(ns, id) };
    assert!(g.catch_up_reading(&st, read).unwrap());
    assert!(matches!(g.since(v0), Since::Reset));
    assert_eq!(counts(&g), vec![("jazz".into(), 1), ("rock".into(), 2)]);
    let v = g.version;
    assert!(!g.catch_up_reading(&st, read).unwrap(), "nothing new");
    assert_eq!(ops(&g, v), vec![]);
}

/// A change that keeps a record's groups and order key (a thumbnail,
/// classify's `media.*`) moves no membership: nothing to tell for a member,
/// a refetch (`Upsert` in place) for a representative.
#[test]
fn in_place_update_moves_no_member() {
    let (_d, st) = store();
    put(&st, rec(1, &[("album", s("x")), ("track", Value::Int(1))]));
    put(&st, rec(2, &[("album", s("x")), ("track", Value::Int(2))]));
    put(&st, rec(3, &[("album", s("y")), ("track", Value::Int(1))]));
    let mut g = groups(&st, &["album"], "value", &["track"], false);
    let before = g.groups.clone();
    let moved = g.moved;
    let v0 = g.version;
    put(&st, rec(2, &[("album", s("x")), ("track", Value::Int(2)), ("thumb", s("t"))]));
    assert!(!g.catch_up(&st).unwrap());
    assert_eq!(g.version, v0);
    assert_eq!(g.moved, moved, "a member that stays put isn't taken out and put back");
    put(&st, rec(1, &[("album", s("x")), ("track", Value::Int(1)), ("thumb", s("t"))]));
    assert!(g.catch_up(&st).unwrap());
    assert_eq!(ops(&g, v0), vec![GroupOp::Upsert(0, Group { value: "x".into(), count: 2, first: id(1) })]);
    assert_eq!(g.moved, moved);
    assert_eq!(g.groups, before);
}

/// More changed records than the ring keeps: the groups are built anew
/// without reading each one (clients reset anyway).
#[test]
fn more_changes_than_kept_rebuild_without_reading_each() {
    let (_d, st) = store();
    put(&st, rec(1, &[("genre", s("jazz"))]));
    let mut g = groups(&st, &["genre"], "value", &[], false);
    let v0 = g.version;
    for i in 0..(vork_store::OPS_KEPT as u32 + 1) {
        let mut r = rec(0, &[("genre", s(if i % 2 == 0 { "rock" } else { "jazz" }))]);
        r.id[..4].copy_from_slice(&i.to_be_bytes());
        r.id[4] = 0xAA;
        put(&st, r);
    }
    let mut reads = 0;
    assert!(g.catch_up_reading(&st, |ns, id| {
        reads += 1;
        st.get_record(ns, id)
    })
    .unwrap());
    assert_eq!(reads, 0, "no record read one by one");
    assert!(matches!(g.since(v0), Since::Reset));
    assert_eq!(ops(&g, g.version), vec![]);
    assert_eq!(counts(&g), vec![("jazz".into(), 129), ("rock".into(), 129)]);
}

#[test]
fn a_fallback_filter_groups_by_the_first_key_present() {
    let (_d, st) = store();
    put(&st, rec(1, &[("media.series", s("X")), ("file.series", s("Y")), ("media.season", Value::Int(2)), ("file.season", Value::Int(1))]));
    put(&st, rec(2, &[("file.series", s("X")), ("file.season", Value::Int(1))]));
    put(&st, rec(3, &[("media.series", s("Y")), ("file.series", s("X")), ("file.season", Value::Int(1))]));
    let filter = Filter::parse(&strs(&["media.series|file.series=\"X\""])).unwrap();
    let mut g = st
        .build_groups(&strs(&["p"]), filter, strs(&["media.season", "file.season"]), Bucket::parse("value").unwrap(), Order::parse(&[]).unwrap(), false)
        .unwrap();
    assert_eq!(counts(&g), vec![("1".to_string(), 1), ("2".to_string(), 1)], "3 is series Y");
    put(&st, rec(3, &[("media.series", s("X")), ("file.series", s("X")), ("file.season", Value::Int(1))]));
    g.catch_up(&st).unwrap();
    assert_eq!(counts(&g), vec![("1".to_string(), 2), ("2".to_string(), 1)], "3 comes in once its media.series is X");
}
