//! Freed slots and concurrent writers: a chunk's slot is never overwritten
//! while the index still gives it to that chunk.

use std::sync::Arc;
use vork_core::{seal, ConvergenceSecret, Sealed};
use vork_store::{tier, Budget, SlabStore};

const K4: u64 = 4096;

fn noise(len: usize, mut s: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect()
}

fn chunk(n: u64) -> Sealed {
    seal(&ConvergenceSecret::public(), &noise(3000, n + 1)).unwrap()
}

/// Eviction (removal) and inserts on other threads at once: every chunk the
/// index still holds afterwards reads back intact.
#[test]
fn eviction_racing_inserts_never_damages_a_held_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = SlabStore::open(dir.path()).unwrap();
    st.set_sync(false);
    st.set_budget(Budget { cache_max: Some(16 * K4), ..Default::default() });
    let st = Arc::new(st);
    let threads = 8u64;
    let per = 400u64;
    let chunks: Arc<Vec<Sealed>> = Arc::new((0..threads * per).map(chunk).collect());
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let (st, chunks) = (st.clone(), chunks.clone());
            std::thread::spawn(move || {
                for i in 0..per {
                    let c = &chunks[(t * per + i) as usize];
                    st.insert(&c.cid, &c.ciphertext, tier::CACHE).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let mut held = 0;
    let mut damaged = 0;
    for c in chunks.iter() {
        if st.chunk_bytes(&c.cid).unwrap().is_some() {
            held += 1;
            if st.fetch(&c.cid).unwrap().is_none() {
                damaged += 1;
            }
        }
    }
    assert!(held > 0);
    assert_eq!(damaged, 0, "{damaged} of {held} held chunks read back damaged");
}
