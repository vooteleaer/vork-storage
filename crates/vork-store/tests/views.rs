//! Views (ADR-0041): an ordered, filtered list of a library's records.

use std::collections::BTreeMap;

use vork_core::record::{Record, Value};
use vork_store::{Anchor, Filter, Order, SlabStore, ViewSet, Window};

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

fn view(st: &SlabStore, libs: &[&str], filter: &[&str], order: &[&str]) -> Vec<(String, u8)> {
    let v = st.build_view(&strs(libs), Filter::parse(&strs(filter)).unwrap(), Order::parse(&strs(order)).unwrap()).unwrap();
    v.entries.iter().map(|e| (e.ns.clone(), e.id[0])).collect()
}

fn ids(v: Vec<(String, u8)>) -> Vec<u8> {
    v.into_iter().map(|(_, i)| i).collect()
}

#[test]
fn orders_by_key_desc_with_ties_by_id() {
    let (_d, st) = store();
    for (id, t) in [(1, 10), (2, 30), (3, 20), (4, 30)] {
        st.put_record("p", &rec(id, &[("taken", Value::Int(t))])).unwrap();
    }
    assert_eq!(ids(view(&st, &["p"], &[], &["taken desc"])), vec![2, 4, 3, 1]);
    assert_eq!(ids(view(&st, &["p"], &[], &["taken"])), vec![1, 3, 2, 4]);
}

#[test]
fn fallback_key_orders_records_missing_the_first() {
    let (_d, st) = store();
    st.put_record("p", &rec(1, &[("taken", Value::Int(5))])).unwrap();
    st.put_record("p", &rec(2, &[("mtime", Value::Int(7))])).unwrap();
    st.put_record("p", &rec(3, &[])).unwrap();
    assert_eq!(ids(view(&st, &["p"], &[], &["taken|mtime desc"])), vec![2, 1, 3]);
}

#[test]
fn alternatives_are_or_within_one_key() {
    let (_d, st) = store();
    st.put_record("p", &rec(1, &[("type", s("image/png"))])).unwrap();
    st.put_record("p", &rec(2, &[("type", s("photo"))])).unwrap();
    st.put_record("p", &rec(3, &[("type", s("video/mp4"))])).unwrap();
    let f = Filter::parse(&strs(&["type^=image/ | type=photo"])).unwrap();
    assert!(f.matches(&rec(1, &[("type", s("image/png"))])));
    assert!(!f.matches(&rec(3, &[("type", s("video/mp4"))])));
    assert_eq!(ids(view(&st, &["p"], &["type^=image/ | type=photo"], &["type"])), vec![1, 2]);
    assert!(Filter::parse(&strs(&["a=1 | b=2"])).is_err());
}

#[test]
fn filter_groups_are_anded() {
    let (_d, st) = store();
    st.put_record("p", &rec(1, &[("type", s("image")), ("w", Value::Int(10))])).unwrap();
    st.put_record("p", &rec(2, &[("type", s("image")), ("w", Value::Int(99))])).unwrap();
    st.put_record("p", &rec(3, &[("type", s("doc")), ("w", Value::Int(99))])).unwrap();
    assert_eq!(ids(view(&st, &["p"], &["type=image", "w>50"], &["w"])), vec![2]);
}

#[test]
fn merges_libraries() {
    let (_d, st) = store();
    st.put_record("b", &rec(1, &[("title", s("a"))])).unwrap();
    st.put_record("b", &rec(2, &[("title", s("c"))])).unwrap();
    st.put_record("a", &rec(3, &[("title", s("b"))])).unwrap();
    st.put_record("a", &rec(4, &[("title", s("c"))])).unwrap();
    let v = view(&st, &["b", "a"], &[], &["title"]);
    assert_eq!(v, vec![("b".into(), 1), ("a".into(), 3), ("a".into(), 4), ("b".into(), 2)]);
    let vs = st.build_view(&strs(&["b", "a"]), Filter::default(), Order::parse(&strs(&["title"])).unwrap()).unwrap();
    assert_eq!(vs.position("a", &[4; 16]), Some(2));
    assert_eq!(vs.position("a", &[9; 16]), None);
    assert_eq!(vs.counts.len(), 2);
}

#[test]
fn missing_order_key_sorts_last_in_desc_too() {
    let (_d, st) = store();
    st.put_record("p", &rec(1, &[("k", Value::Int(1))])).unwrap();
    st.put_record("p", &rec(2, &[("k", Value::Null)])).unwrap();
    st.put_record("p", &rec(3, &[])).unwrap();
    st.put_record("p", &rec(4, &[("k", Value::Int(2))])).unwrap();
    assert_eq!(ids(view(&st, &["p"], &[], &["k"])), vec![2, 1, 4, 3]);
    assert_eq!(ids(view(&st, &["p"], &[], &["k desc"])), vec![4, 1, 2, 3]);
}

#[test]
fn a_prefix_value_orders_before_the_longer_one_asc_and_after_desc() {
    let (_d, st) = store();
    st.put_record("p", &rec(1, &[("k", s("ab"))])).unwrap();
    st.put_record("p", &rec(2, &[("k", s("a"))])).unwrap();
    st.put_record("p", &rec(3, &[("k", s("b"))])).unwrap();
    st.put_record("p", &rec(4, &[("k", s("a\0z"))])).unwrap();
    assert_eq!(ids(view(&st, &["p"], &[], &["k"])), vec![2, 4, 1, 3]);
    assert_eq!(ids(view(&st, &["p"], &[], &["k desc"])), vec![3, 1, 4, 2]);
}

#[test]
fn several_order_keys_and_list_values() {
    let (_d, st) = store();
    st.put_record("p", &rec(1, &[("a", s("x")), ("b", Value::Int(2))])).unwrap();
    st.put_record("p", &rec(2, &[("a", s("x")), ("b", Value::Int(1))])).unwrap();
    st.put_record("p", &rec(3, &[("a", Value::List(vec![s("z"), s("a")])), ("b", Value::Int(0))])).unwrap();
    st.put_record("p", &rec(4, &[("a", s("y"))])).unwrap();
    assert_eq!(ids(view(&st, &["p"], &[], &["a", "b desc"])), vec![1, 2, 4, 3]);
}

fn ten() -> (tempfile::TempDir, SlabStore) {
    let (d, st) = store();
    for i in 1..=10u8 {
        st.put_record("p", &rec(i, &[("n", Value::Int(i as i64))])).unwrap();
    }
    (d, st)
}

fn built(st: &SlabStore) -> ViewSet {
    st.build_view(&strs(&["p"]), Filter::default(), Order::parse(&strs(&["n"])).unwrap()).unwrap()
}

fn win(v: &ViewSet, w: Window) -> (usize, Vec<u8>) {
    let (pos, es) = v.window(&w);
    (pos, es.iter().map(|e| e.id[0]).collect())
}

fn anchor(id: u8) -> Anchor {
    Anchor { ns: "p".into(), id: [id; 16], key: None }
}

#[test]
fn window_start_and_end() {
    let (_d, st) = ten();
    let v = built(&st);
    assert_eq!(win(&v, Window::Start(3, 4)), (3, vec![4, 5, 6, 7]));
    assert_eq!(win(&v, Window::End(2)), (8, vec![9, 10]));
    assert_eq!(win(&v, Window::End(50)), (0, (1..=10).collect()));
}

#[test]
fn window_past_the_end_is_empty() {
    let (_d, st) = ten();
    let v = built(&st);
    assert_eq!(win(&v, Window::Start(100, 5)), (10, vec![]));
    assert_eq!(win(&v, Window::Start(8, 5)), (8, vec![9, 10]));
}

#[test]
fn window_after_anchor() {
    let (_d, st) = ten();
    let v = built(&st);
    assert_eq!(win(&v, Window::After(anchor(4), 3)), (4, vec![5, 6, 7]));
    assert_eq!(win(&v, Window::Before(anchor(4), 2)), (1, vec![2, 3]));
    assert_eq!(win(&v, Window::Before(anchor(1), 2)), (0, vec![]));
    assert_eq!(win(&v, Window::After(anchor(10), 2)), (10, vec![]));
}

#[test]
fn anchor_gone_answers_from_its_place() {
    let (_d, st) = ten();
    let old = built(&st);
    let key = old.entries[3].key.clone();
    st.delete_record("p", &[4; 16]).unwrap();
    let v = built(&st);
    let gone = Anchor { ns: "p".into(), id: [4; 16], key: Some(key) };
    assert_eq!(win(&v, Window::After(gone.clone(), 2)), (3, vec![5, 6]));
    assert_eq!(win(&v, Window::Before(gone, 2)), (1, vec![2, 3]));
    // Without a key: from the start.
    assert_eq!(win(&v, Window::After(anchor(4), 2)), (0, vec![1, 2]));
}

#[test]
fn project_keeps_only_asked_keys() {
    let (_d, st) = store();
    let mut r = rec(1, &[("taken", Value::Int(5)), ("path", s("/a")), ("person:a", s("x")), ("person:b", s("y")), ("personal", s("z"))]);
    r.blocks = vec![];
    st.put_record("p", &r).unwrap();
    let keys = strs(&["taken", "person:*"]);
    let p = st.project("p", &[1; 16], &keys, false).unwrap().unwrap();
    let names: Vec<&str> = p.attrs.keys().map(|k| k.as_str()).collect();
    assert_eq!(names, vec!["person:a", "person:b", "taken"]);
    assert!(p.blocks.is_empty());
    assert!(st.project("p", &[9; 16], &keys, true).unwrap().is_none());
}

// --- Live views: catching up from the change log (ADR-0041, Decision 3) ---

use vork_core::record::RecordId;
use vork_store::{Live, Op, Since, OPS_KEPT};

/// Changes as vorkd makes them: logged (ADR-0040).
fn put(st: &SlabStore, r: Record) {
    st.apply_records("p", &[(r.id, Some(r))]).unwrap();
}

fn del(st: &SlabStore, id: [u8; 16]) {
    st.apply_records("p", &[(id, None)]).unwrap();
}

fn live(st: &SlabStore, filter: &[&str], order: &[&str]) -> Live {
    Live::new(st.build_view(&strs(&["p"]), Filter::parse(&strs(filter)).unwrap(), Order::parse(&strs(order)).unwrap()).unwrap())
}

fn rows(l: &Live) -> Vec<(String, RecordId)> {
    l.set.entries.iter().map(|e| (e.ns.clone(), e.id)).collect()
}

fn ops(l: &Live, v: u64) -> Vec<Op> {
    match l.since(v) {
        Since::Ops(o) => o,
        Since::Reset => panic!("Reset for version {v}"),
    }
}

/// What a client does with the ops: applied in order to its old list.
fn apply(ops: &[Op], list: &mut Vec<(String, RecordId)>) {
    for op in ops {
        match op {
            Op::Insert(p, ns, id) => list.insert(*p, (ns.clone(), *id)),
            Op::Remove(p) => {
                list.remove(*p);
            }
            Op::Update(p, ns, id) => assert_eq!(list[*p], (ns.clone(), *id), "update names the row it replaces"),
        }
    }
}

fn three_taken(st: &SlabStore) {
    for (id, t) in [(1, 10), (2, 20), (3, 30)] {
        put(st, rec(id, &[("taken", Value::Int(t)), ("type", s("photo"))]));
    }
}

#[test]
fn order_key_of_a_record_equals_the_built_key() {
    let (_d, st) = store();
    let recs = [
        rec(1, &[("a", s("x")), ("b", Value::Int(2))]),
        rec(2, &[("a", Value::List(vec![s("z"), s("a")])), ("b", Value::Int(0))]),
        rec(3, &[("a", Value::List(vec![s("q")]))]),
        rec(4, &[("c", Value::Float(1.5))]),
        rec(5, &[]),
    ];
    for r in &recs {
        st.put_record("p", r).unwrap();
    }
    let order = Order::parse(&strs(&["a|c", "b desc"])).unwrap();
    let v = st.build_view(&strs(&["p"]), Filter::default(), order.clone()).unwrap();
    for r in &recs {
        let e = v.entries.iter().find(|e| e.id == r.id).unwrap();
        assert_eq!(order.key_of(r), e.key, "record {}", r.id[0]);
    }
}

#[test]
fn insert_and_remove_produce_ops() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &[], &["taken desc"]);
    let v0 = l.version;
    let mut client = rows(&l);
    assert_eq!(ids_of(&l), vec![3, 2, 1]);
    put(&st, rec(4, &[("taken", Value::Int(40))]));
    assert!(l.catch_up(&st).unwrap());
    assert_eq!(ops(&l, v0), vec![Op::Insert(0, "p".into(), [4; 16])]);
    assert_eq!(l.set.entries.len(), 4);
    del(&st, [2; 16]);
    assert!(l.catch_up(&st).unwrap());
    assert_eq!(ops(&l, v0), vec![Op::Insert(0, "p".into(), [4; 16]), Op::Remove(2)]);
    apply(&ops(&l, v0), &mut client);
    assert_eq!(client, rows(&l));
    assert!(!l.catch_up(&st).unwrap(), "nothing new");
}

fn ids_of(l: &Live) -> Vec<u8> {
    l.set.entries.iter().map(|e| e.id[0]).collect()
}

#[test]
fn update_in_place_and_move() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &[], &["taken desc"]);
    let v0 = l.version;
    put(&st, rec(2, &[("taken", Value::Int(20)), ("title", s("x"))]));
    l.catch_up(&st).unwrap();
    assert_eq!(ops(&l, v0), vec![Op::Update(1, "p".into(), [2; 16])]);
    let v1 = l.version;
    put(&st, rec(3, &[("taken", Value::Int(1))]));
    l.catch_up(&st).unwrap();
    assert_eq!(ops(&l, v1), vec![Op::Remove(0), Op::Insert(2, "p".into(), [3; 16])]);
    assert_eq!(ids_of(&l), vec![2, 1, 3]);
}

#[test]
fn leaves_filter_is_removed() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &["type=photo"], &["taken desc"]);
    let v0 = l.version;
    put(&st, rec(2, &[("taken", Value::Int(20)), ("type", s("video"))]));
    l.catch_up(&st).unwrap();
    assert_eq!(ops(&l, v0), vec![Op::Remove(1)]);
    assert_eq!(ids_of(&l), vec![3, 1]);
}

#[test]
fn reset_when_log_starts_afresh() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &[], &["taken desc"]);
    let v0 = l.version;
    put(&st, rec(4, &[("taken", Value::Int(5))]));
    st.log_afresh("p").unwrap();
    assert!(l.catch_up(&st).unwrap());
    assert!(l.version > v0);
    assert!(matches!(l.since(v0), Since::Reset));
    assert_eq!(ops(&l, l.version), vec![]);
    let fresh = st.build_view(&strs(&["p"]), Filter::default(), Order::parse(&strs(&["taken desc"])).unwrap()).unwrap();
    assert_eq!(l.set.entries, fresh.entries);
    assert_eq!(l.set.counts, fresh.counts);
}

#[test]
fn two_clients_catch_up_independently() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &[], &["taken desc"]);
    let v1 = l.version;
    let mut a = rows(&l);
    put(&st, rec(4, &[("taken", Value::Int(40))]));
    l.catch_up(&st).unwrap();
    put(&st, rec(5, &[("taken", Value::Int(15))]));
    l.catch_up(&st).unwrap();
    let v3 = l.version;
    let mut b = rows(&l);
    assert_eq!(v3, v1 + 2);
    del(&st, [3; 16]);
    l.catch_up(&st).unwrap();
    assert_eq!(ops(&l, v3), vec![Op::Remove(1)]);
    assert_eq!(ops(&l, v1).len(), 3);
    apply(&ops(&l, v1), &mut a);
    apply(&ops(&l, v3), &mut b);
    assert_eq!(a, rows(&l));
    assert_eq!(b, rows(&l));
    assert!(matches!(l.since(l.version + 1), Since::Reset), "a version this view never had");
}

#[test]
fn more_than_kept_ops_is_reset() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &[], &["taken desc"]);
    let v0 = l.version;
    for i in 0..300u32 {
        let mut r = rec(0, &[("taken", Value::Int(100 + i as i64))]);
        r.id[..4].copy_from_slice(&i.to_be_bytes());
        r.id[4] = 0xAA;
        put(&st, r);
    }
    l.catch_up(&st).unwrap();
    const { assert!(300 > OPS_KEPT) };
    assert!(matches!(l.since(v0), Since::Reset));
    assert_eq!(ops(&l, l.version), vec![]);
    assert_eq!(l.set.entries.len(), 303);
}

#[test]
fn ring_drops_oldest_catch_ups_first() {
    let (_d, st) = store();
    let mut l = live(&st, &[], &["n"]);
    let mut versions = vec![l.version];
    for i in 0..(OPS_KEPT as u32 + 10) {
        let mut r = rec(0, &[("n", Value::Int(i as i64))]);
        r.id[..4].copy_from_slice(&i.to_be_bytes());
        put(&st, r);
        l.catch_up(&st).unwrap();
        versions.push(l.version);
    }
    let n = versions.len();
    assert!(matches!(l.since(versions[0]), Since::Reset));
    assert!(matches!(l.since(versions[9]), Since::Reset));
    assert_eq!(ops(&l, versions[n - 1 - OPS_KEPT]).len(), OPS_KEPT);
}

/// Ops of a mixed run of changes (several per catch-up) bring a copy of the
/// old list to the new one.
#[test]
fn ops_replayed_on_the_old_list_give_the_new_list() {
    let (_d, st) = store();
    let key = |i: u64| (i.wrapping_mul(2654435761) % 97) as i64;
    for i in 0..40u8 {
        let t = if i % 5 == 0 { s("video") } else { s("photo") };
        put(&st, rec(i, &[("n", Value::Int(key(i as u64))), ("type", t)]));
    }
    let mut l = live(&st, &["type=photo"], &["n desc"]);
    let v0 = l.version;
    let mut client = rows(&l);
    let mut seed = 12345u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        seed >> 33
    };
    for round in 0..15 {
        for _ in 0..(1 + next() % 6) {
            let id = (next() % 50) as u8;
            match next() % 4 {
                0 => {
                    del(&st, [id; 16]);
                }
                1 => put(&st, rec(id, &[("n", Value::Int((next() % 30) as i64)), ("type", s("video"))])),
                2 => put(&st, rec(id, &[("n", Value::Int((next() % 30) as i64)), ("type", s("photo")), ("x", Value::Int(round))])),
                _ => put(&st, rec(id, &[("type", s("photo"))])),
            }
        }
        l.catch_up(&st).unwrap();
    }
    apply(&ops(&l, v0), &mut client);
    assert_eq!(client, rows(&l));
    let fresh = st.build_view(&strs(&["p"]), Filter::parse(&strs(&["type=photo"])).unwrap(), Order::parse(&strs(&["n desc"])).unwrap()).unwrap();
    assert_eq!(l.set.entries, fresh.entries);
}

/// A record that can't be read (every time) neither freezes the view nor
/// fills the ring: the view is rebuilt, later libraries are caught up too,
/// and the next catch-up has nothing to tell.
#[test]
fn unreadable_record_rebuilds_instead_of_freezing() {
    let (_d, st) = store();
    three_taken(&st);
    st.put_record("q", &rec(9, &[("taken", Value::Int(25))])).unwrap();
    let libs = strs(&["p", "q"]);
    let order = Order::parse(&strs(&["taken desc"])).unwrap();
    let mut l = Live::new(st.build_view(&libs, Filter::default(), order.clone()).unwrap());
    let v0 = l.version;
    put(&st, rec(1, &[("taken", Value::Int(11))]));
    put(&st, rec(5, &[("taken", Value::Int(50))]));
    st.apply_records("q", &[([8; 16], Some(rec(8, &[("taken", Value::Int(35))])))]).unwrap();
    let bad: vork_core::record::RecordId = [5; 16];
    let read = |ns: &str, id: &RecordId| {
        if *id == bad { Err(vork_store::StoreError::Full("unreadable")) } else { st.get_record(ns, id) }
    };
    assert!(l.catch_up_reading(&st, read).unwrap());
    assert!(matches!(l.since(v0), Since::Reset));
    let fresh = st.build_view(&libs, Filter::default(), order).unwrap();
    assert_eq!(l.set.entries, fresh.entries);
    assert_eq!(l.set.counts, fresh.counts);
    let v = l.version;
    assert!(!l.catch_up_reading(&st, read).unwrap(), "nothing new");
    assert_eq!(l.version, v);
    assert_eq!(ops(&l, v), vec![]);
}

/// A change that leaves a row's sort key alone (a thumbnail, classify's
/// `media.*`) is an `Update` at its place, and shifts no other entry; one
/// that moves a row a little shifts only the rows it passes (ADR-0041: cost
/// bounded by the changed records, not the library's size).
#[test]
fn in_place_update_shifts_no_entries() {
    let (_d, st) = store();
    for i in 0..50u8 {
        put(&st, rec(i, &[("taken", Value::Int(i as i64 * 10))]));
    }
    let mut l = live(&st, &[], &["taken desc"]);
    let before = l.set.entries.clone();
    let v0 = l.version;
    // Record 49 is first (taken 490): a new attribute, the same key.
    put(&st, rec(49, &[("taken", Value::Int(490)), ("thumb", s("x"))]));
    assert!(l.catch_up(&st).unwrap());
    assert_eq!(ops(&l, v0), vec![Op::Update(0, "p".into(), [49; 16])]);
    assert_eq!(l.set.entries, before);
    assert_eq!(l.shifted, 0, "no entry shifted for an in-place update");
    // A new key that still sorts between the same neighbours: in place too.
    let v1 = l.version;
    put(&st, rec(49, &[("taken", Value::Int(495))]));
    l.catch_up(&st).unwrap();
    assert_eq!(ops(&l, v1), vec![Op::Update(0, "p".into(), [49; 16])]);
    assert_eq!(l.shifted, 0);
    // Moving past two rows shifts those two, not the 49 after it.
    let v2 = l.version;
    put(&st, rec(49, &[("taken", Value::Int(465))]));
    l.catch_up(&st).unwrap();
    assert_eq!(ops(&l, v2), vec![Op::Remove(0), Op::Insert(2, "p".into(), [49; 16])]);
    assert_eq!(&ids_of(&l)[..4], &[48, 47, 49, 46]);
    assert_eq!(l.shifted, 2);
    let fresh = st.build_view(&strs(&["p"]), Filter::default(), Order::parse(&strs(&["taken desc"])).unwrap()).unwrap();
    assert_eq!(l.set.entries, fresh.entries);
}

/// A catch-up with more changed records than the ring keeps would reset
/// every older client anyway: the view is rebuilt, without reading each
/// changed record (a library's first sync logs tens of thousands).
#[test]
fn more_changes_than_kept_rebuild_without_reading_each() {
    let (_d, st) = store();
    three_taken(&st);
    let mut l = live(&st, &[], &["taken desc"]);
    let v0 = l.version;
    for i in 0..(OPS_KEPT as u32 + 1) {
        let mut r = rec(0, &[("taken", Value::Int(100 + i as i64))]);
        r.id[..4].copy_from_slice(&i.to_be_bytes());
        r.id[4] = 0xAA;
        put(&st, r);
    }
    let mut reads = 0;
    assert!(l.catch_up_reading(&st, |ns, id| {
        reads += 1;
        st.get_record(ns, id)
    })
    .unwrap());
    assert_eq!(reads, 0, "no record read one by one");
    assert!(matches!(l.since(v0), Since::Reset));
    assert_eq!(ops(&l, l.version), vec![]);
    let fresh = st.build_view(&strs(&["p"]), Filter::default(), Order::parse(&strs(&["taken desc"])).unwrap()).unwrap();
    assert_eq!(l.set.entries, fresh.entries);
    assert_eq!(l.set.counts, fresh.counts);
}

// --- Fallback keys in filters: `a|b=v` compares the first key present ---

fn series(id: u8, media: Option<&str>, file: Option<&str>) -> Record {
    let mut attrs = vec![("file.kind", s("episode"))];
    if let Some(m) = media {
        attrs.push(("media.series", s(m)));
    }
    if let Some(f) = file {
        attrs.push(("file.series", s(f)));
    }
    rec(id, &attrs)
}

#[test]
fn a_fallback_filter_compares_the_first_key_present() {
    let (_d, st) = store();
    let recs = [series(1, Some("X"), Some("Y")), series(2, None, Some("X")), series(3, None, Some("Y")), series(4, Some("Y"), Some("X"))];
    for r in &recs {
        st.put_record("p", r).unwrap();
    }
    let f = &["media.series|file.series=\"X\""];
    assert_eq!(ids(view(&st, &["p"], f, &["file.series"])), vec![2, 1], "by file.series; 4's media.series is Y: its file.series X doesn't count");
    let filter = Filter::parse(&strs(f)).unwrap();
    let matched: Vec<u8> = recs.iter().filter(|r| filter.matches(r)).map(|r| r.id[0]).collect();
    assert_eq!(matched, vec![1, 2], "a record held in memory matches the same way");
    // Numbers, alternatives on the same fallback key, and `has:`.
    st.put_record("p", &rec(5, &[("media.season", Value::Int(2)), ("file.season", Value::Int(1))])).unwrap();
    st.put_record("p", &rec(6, &[("file.season", Value::Int(2))])).unwrap();
    st.put_record("p", &rec(7, &[("file.season", Value::Int(1))])).unwrap();
    assert_eq!(ids(view(&st, &["p"], &["media.season|file.season=2"], &[])), vec![5, 6]);
    assert_eq!(ids(view(&st, &["p"], &["media.season|file.season=1"], &[])), vec![7]);
    assert_eq!(ids(view(&st, &["p"], &["media.season|file.season=1 | media.season|file.season=2"], &[])), vec![5, 6, 7]);
    assert_eq!(ids(view(&st, &["p"], &["has:media.season|file.season"], &[])), vec![5, 6, 7]);
    assert!(Filter::parse(&strs(&["media.series|=1"])).is_err(), "an empty fallback key");
}

#[test]
fn a_fallback_filter_stays_live() {
    let (_d, st) = store();
    for r in [series(1, Some("X"), Some("Y")), series(2, None, Some("X")), series(3, None, Some("Y"))] {
        put(&st, r);
    }
    let mut l = live(&st, &["media.series|file.series=\"X\""], &["file.series"]);
    assert_eq!(ids_of(&l), vec![2, 1]);
    put(&st, series(3, Some("X"), Some("Y")));
    l.catch_up(&st).unwrap();
    assert_eq!(ids_of(&l), vec![2, 1, 3], "its media.series now X: it comes in");
    put(&st, series(2, Some("Z"), Some("X")));
    l.catch_up(&st).unwrap();
    assert_eq!(ids_of(&l), vec![1, 3], "its media.series now Z: it leaves");
}
