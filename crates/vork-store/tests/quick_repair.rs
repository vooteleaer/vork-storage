//! A store killed mid-write opens again at once: every write keeps redb's
//! quick-repair state, so no index check runs (it took 7 minutes on a 17 GB
//! index).

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vork_core::record::{Record, Value};
use vork_store::{DEFAULT_DB_CACHE, SlabStore};

const WRITER: &str = "VORK_TEST_CRASHING_WRITER";

fn rec(i: u32) -> Record {
    let mut id = [0u8; 16];
    id[..4].copy_from_slice(&i.to_le_bytes());
    Record { id, attrs: BTreeMap::from([("n".to_string(), Value::Int(i as i64))]), blocks: vec![] }
}

#[test]
fn opens_without_a_check_after_being_killed() {
    if let Some(dir) = std::env::var_os(WRITER) {
        // The writer: durable commits, then dies without closing anything.
        let st = SlabStore::open(&dir).unwrap();
        for i in 0..200 {
            st.put_record("p", &rec(i)).unwrap();
        }
        std::process::abort();
    }
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "opens_without_a_check_after_being_killed", "--test-threads=1"])
        .env(WRITER, dir.path())
        .status()
        .unwrap();
    assert!(!status.success(), "the writer was meant to die");

    let checked = Arc::new(AtomicBool::new(false));
    let c = checked.clone();
    let st = SlabStore::open_reporting(dir.path(), DEFAULT_DB_CACHE, move |_| c.store(true, Ordering::Relaxed)).unwrap();
    assert!(!checked.load(Ordering::Relaxed), "the index was checked as after an unclean stop");
    assert_eq!(st.record_count("p").unwrap(), 200);
}
