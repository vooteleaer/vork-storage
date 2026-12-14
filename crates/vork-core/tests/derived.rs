//! Derived keys v1 against hand-written vectors (test-vectors/derived-v1.json).

use std::collections::BTreeMap;

use serde_json::Value as J;
use vork_core::derived::{derive, fold, sort_form, words, Sheet};
use vork_core::record::Value;

fn from_json(j: &J) -> Value {
    match j {
        J::String(s) => Value::Str(s.clone()),
        J::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => Value::Float(n.as_f64().unwrap()),
        },
        J::Array(a) => Value::List(a.iter().map(from_json).collect()),
        other => panic!("unsupported vector value {other}"),
    }
}

fn map_from_json(j: &J) -> BTreeMap<String, Value> {
    j.as_object().unwrap().iter().map(|(k, v)| (k.clone(), from_json(v))).collect()
}

#[test]
fn vectors() {
    let doc: J = serde_json::from_str(include_str!("../test-vectors/derived-v1.json")).unwrap();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let attrs = map_from_json(&case["attrs"]);
        let sheet = case.get("sheet").map(|s| Sheet {
            title: s.get("title").and_then(|v| v.as_str()).map(String::from),
            performer: s.get("performer").and_then(|v| v.as_str()).map(String::from),
        });
        let want = map_from_json(&case["derived"]);
        assert_eq!(derive(&attrs, sheet.as_ref()), want, "case {name}");
    }
}

#[test]
fn no_panic_on_odd_letters() {
    let s = "İstanbul ﬁne Ǆ";
    let _ = words(s);
    let _ = fold(s);
    let _ = sort_form(s);
    let mut attrs = BTreeMap::new();
    attrs.insert("name".to_string(), Value::Str(s.to_string()));
    let out = derive(&attrs, None);
    assert!(out.contains_key("sort.name"));
}
