//! An idle node writes little: a durable commit costs about 1 MiB with quick
//! repair, so calls that change nothing commit nothing, and bookkeeping
//! (who was heard, how a link performs) is durable only now and then.

use vork_core::{Cid, ChunkToken, FileRef, Seed};
use vork_store::SlabStore;

fn cid(n: u8) -> Cid {
    Cid::of(&[n])
}

#[test]
fn waking_an_unhinted_peer_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let n0 = st.write_transactions();
    assert!(!st.wake_peer(&[7; 16]).unwrap());
    assert_eq!(st.write_transactions(), n0);
}

#[test]
fn needing_a_file_again_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let f = FileRef { root: cid(1), seed: Seed([3; 32]), size: 10 };
    st.need_file(&f).unwrap();
    let n0 = st.write_transactions();
    st.need_file(&f).unwrap();
    assert_eq!(st.unneed_file(&cid(2)).unwrap(), 0);
    assert_eq!(st.write_transactions(), n0);
    // A real change still writes.
    st.need_file_with(&f, &[(cid(4), Seed([5; 32]))]).unwrap();
    assert_eq!(st.write_transactions(), n0 + 1);
}

#[test]
fn serving_registered_chunks_again_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let chunks = [(cid(1), ChunkToken([1; 32])), (cid(2), ChunkToken([2; 32]))];
    st.register_serving(&chunks).unwrap();
    let n0 = st.write_transactions();
    st.register_serving(&chunks).unwrap();
    assert_eq!(st.write_transactions(), n0);
}

#[test]
fn bookkeeping_is_seldom_durable() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    st.heard_storage_node(&[1; 16], 1, None, None, 1).unwrap();
    let d0 = st.durable_write_transactions();
    for i in 0..20u64 {
        st.heard_storage_node(&[1; 16], 1, None, None, 2 + i).unwrap();
        st.reached_storage_node(&[1; 16], 2 + i).unwrap();
    }
    assert!(st.durable_write_transactions() - d0 <= 1, "{} durable", st.durable_write_transactions() - d0);
}

#[test]
fn bookkeeping_survives_a_clean_close() {
    let dir = tempfile::tempdir().unwrap();
    {
        let st = SlabStore::open(dir.path()).unwrap();
        st.heard_storage_node(&[1; 16], 1, None, None, 1).unwrap();
        st.heard_storage_node(&[9; 16], 2, None, None, 5).unwrap();
    }
    let st = SlabStore::open(dir.path()).unwrap();
    let nodes = st.storage_nodes().unwrap();
    assert!(nodes.iter().any(|n| n.peer == [9; 16] && n.last_heard_ms == 5), "{nodes:?}");
}

/// A closing store refuses new writes: the daemon's work, whatever loop
/// it's in, ends at its next one, and the store closes cleanly.
#[test]
fn a_closing_store_refuses_writes() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let f = FileRef { root: cid(1), seed: Seed([3; 32]), size: 10 };
    st.set_closing(true);
    assert!(st.need_file(&f).is_err());
    st.set_closing(false);
    st.need_file(&f).unwrap();
    st.mark_logged_close().unwrap();
}
