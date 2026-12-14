//! Derived keys v1 against hand-written vectors (test-vectors/derived-v1.json).

use std::collections::BTreeMap;

use serde_json::Value as J;
use vork_core::derived::{derive, fold, sort_form, words, Sheet, DERIVED_KEYS};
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
    // Every case is checked; the failures are listed together.
    let mut failed = Vec::new();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let attrs = map_from_json(&case["attrs"]);
        let sheet = case.get("sheet").map(|s| Sheet {
            title: s.get("title").and_then(|v| v.as_str()).map(String::from),
            performer: s.get("performer").and_then(|v| v.as_str()).map(String::from),
        });
        let want = map_from_json(&case["derived"]);
        let got = std::panic::catch_unwind(|| derive(&attrs, sheet.as_ref()));
        match got {
            Ok(got) if got == want => {}
            Ok(got) => failed.push(format!("case {name}:\n  got  {got:?}\n  want {want:?}")),
            Err(_) => failed.push(format!("case {name}: panicked")),
        }
    }
    assert!(failed.is_empty(), "{} failing cases:\n{}", failed.len(), failed.join("\n"));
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

#[test]
fn every_vector_key_is_a_derived_key() {
    let doc: J = serde_json::from_str(include_str!("../test-vectors/derived-v1.json")).unwrap();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        for key in case["derived"].as_object().unwrap().keys() {
            assert!(DERIVED_KEYS.contains(&key.as_str()), "case {name}: {key} is not in DERIVED_KEYS");
        }
    }
}

#[test]
fn odd_paths_never_panic() {
    let paths = [
        "", "/", "\\", ".", "..", "a.", ".mp3", "ÕÕ\\ab.mp3", "/a//b/c.mkv", "/Music/Queen/", "Õ\\", "\\\\", "/.mkv", "ÕÕ.", "/Ä/Ö/Ü/ÕÕ.mp3",
        "/Books/", "/Books/x.m4b", "S01E01.mkv", "/Season 1/S01E01.mkv", "/CD 1/01 - x.mp3", "/a/CD/01.mp3", "İ\\İ.mp3", "/x/ǅ.ﬁ",
    ];
    for p in paths {
        let mut attrs = BTreeMap::new();
        attrs.insert("path".to_string(), Value::Str(p.to_string()));
        let out = derive(&attrs, None);
        for k in out.keys() {
            assert!(DERIVED_KEYS.contains(&k.as_str()), "{p:?}: {k}");
        }
    }
}
