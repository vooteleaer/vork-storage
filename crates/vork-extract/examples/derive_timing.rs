//! `cargo run --release -p vork-extract --example derive_timing [-- STORE_DIR]`
//!
//! Read-only measurement of the derived keys (ADR-0041): connects to a node as
//! vork-extractd does, queries `photos` and `music`, and times `derived_changes`
//! over every record (with the music library's cue sheets). Prints the time per
//! library and the `file.*` and `audio.albumkey` of 20 music records.
//! It only sends `Query` requests; it never writes.

use std::time::Instant;

use libvork::{AttrValue, Client, RecordView, Request, Response};

fn show(v: &AttrValue) -> String {
    match v {
        AttrValue::Str(s) => format!("{s:?}"),
        other => format!("{other:?}"),
    }
}

fn main() {
    let store = std::env::args().nth(1).map(std::path::PathBuf::from).unwrap_or_else(libvork::default_store_dir);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut client = rt.block_on(Client::connect(&store)).expect("connect");
    let mut records_of = |ns: &str| -> Vec<RecordView> {
        match rt.block_on(client.call(Request::Query { ns: ns.into(), terms: vec![], at: None })) {
            Ok(Response::Records { records }) => records,
            other => panic!("{ns}: {other:?}"),
        }
    };
    for ns in ["photos", "music"] {
        let records = records_of(ns);
        let sheets = vork_extract::cue_sheets(&records);
        let start = Instant::now();
        let (mut set, mut unset, mut touched) = (0, 0, 0);
        let mut derived = Vec::new();
        for r in &records {
            let sheet = vork_extract::derived_sheet(&r.attrs, &sheets);
            let (s, u) = vork_extract::derived_changes(&r.attrs, sheet.as_ref());
            set += s.len();
            unset += u.len();
            touched += usize::from(!s.is_empty() || !u.is_empty());
            derived.push((r, s));
        }
        let took = start.elapsed();
        println!("{ns}: {} records, {} cue sheets, derived_changes in {took:.2?} ({touched} records would change: {set} sets, {unset} unsets)", records.len(), sheets.len());
        if ns == "music" {
            let music: Vec<_> = derived.iter().filter(|(_, s)| s.iter().any(|(k, _)| k == "file.kind")).collect();
            let step = (music.len() / 20).max(1);
            for (r, s) in music.iter().step_by(step).take(20) {
                let path = r.attrs.iter().find(|(k, _)| k == "path").map(|(_, v)| show(v)).unwrap_or_default();
                let keys: Vec<String> = s.iter().filter(|(k, _)| k.starts_with("file.") || k == "audio.albumkey").map(|(k, v)| format!("{k}={}", show(v))).collect();
                println!("  {path}\n    {}", keys.join(" "));
            }
        }
    }
}
