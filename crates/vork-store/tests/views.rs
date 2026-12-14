//! Views (ADR-0041): an ordered, filtered list of a library's records.

use std::collections::BTreeMap;

use vork_core::record::{Record, Value};
use vork_store::{Filter, Order, SlabStore};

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
