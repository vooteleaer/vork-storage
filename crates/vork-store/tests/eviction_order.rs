//! Eviction keeps its own order (tier, last access): making room reads only
//! the chunks it evicts, not the whole index (a phone holding 3.7 million
//! chunks took seconds per cached chunk once its cache was full).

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

fn store(dir: &std::path::Path, budget: Budget) -> SlabStore {
    let mut st = SlabStore::open(dir).unwrap();
    st.set_sync(false);
    st.set_budget(budget);
    st
}

#[test]
fn eviction_reads_only_its_victims_however_large_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path(), Budget { cache_max: Some(4 * K4), ..Default::default() });
    let pinned: Vec<(vork_core::Cid, Vec<u8>)> = (0..3000).map(chunk).map(|s| (s.cid, s.ciphertext)).collect();
    st.insert_batch(&pinned, tier::PINNED).unwrap();
    let cached: Vec<Sealed> = (10_000..10_014).map(chunk).collect();
    for c in &cached[..4] {
        st.insert(&c.cid, &c.ciphertext, tier::CACHE).unwrap();
    }
    let before = st.eviction_reads();
    for c in &cached[4..] {
        st.insert(&c.cid, &c.ciphertext, tier::CACHE).unwrap();
    }
    let reads = st.eviction_reads() - before;
    assert_eq!(st.usage().unwrap().cache, 4 * K4, "the cache stays at its cap");
    assert!(reads <= 2 * 10, "10 evictions read {reads} index entries");
}

#[test]
fn a_cached_chunk_pinned_later_is_never_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path(), Budget { cache_max: Some(2 * K4), ..Default::default() });
    let c: Vec<Sealed> = (0..6).map(chunk).collect();
    st.insert(&c[0].cid, &c[0].ciphertext, tier::CACHE).unwrap();
    st.insert(&c[0].cid, &c[0].ciphertext, tier::PINNED).unwrap(); // read, then saved as own
    st.insert(&c[1].cid, &c[1].ciphertext, tier::CACHE).unwrap();
    st.set_tier(&c[1].cid, tier::CACHE | tier::SERVING).unwrap(); // promised to someone
    for s in &c[2..] {
        st.insert(&s.cid, &s.ciphertext, tier::CACHE).unwrap();
    }
    assert!(st.tier(&c[0].cid).unwrap().is_some_and(|f| f & tier::PINNED != 0));
    assert!(st.tier(&c[1].cid).unwrap().is_some_and(|f| f & tier::SERVING != 0));
    assert_eq!(st.usage().unwrap().cache, 2 * K4);
}

#[test]
fn a_chunk_dropped_back_to_cache_becomes_evictable() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path(), Budget { cache_max: Some(2 * K4), ..Default::default() });
    let c: Vec<Sealed> = (0..5).map(chunk).collect();
    st.insert(&c[0].cid, &c[0].ciphertext, tier::PINNED).unwrap();
    st.set_tier(&c[0].cid, tier::CACHE).unwrap(); // forgotten own file, still cached
    for s in &c[1..] {
        std::thread::sleep(std::time::Duration::from_millis(3));
        st.insert(&s.cid, &s.ciphertext, tier::CACHE).unwrap();
    }
    assert!(st.tier(&c[0].cid).unwrap().is_none(), "the oldest cached chunk went first");
    assert_eq!(st.usage().unwrap().cache, 2 * K4);
}

/// A store from before the eviction order builds it once when opened.
#[test]
fn an_older_store_builds_its_eviction_order_when_opened() {
    let dir = tempfile::tempdir().unwrap();
    let c: Vec<Sealed> = (0..6).map(chunk).collect();
    {
        let st = store(dir.path(), Budget::default());
        for s in &c[..4] {
            std::thread::sleep(std::time::Duration::from_millis(3));
            st.insert(&s.cid, &s.ciphertext, tier::CACHE).unwrap();
        }
        st.flush_access().unwrap();
        st.drop_eviction_order().unwrap();
    }
    let st = store(dir.path(), Budget { cache_max: Some(4 * K4), ..Default::default() });
    st.insert(&c[4].cid, &c[4].ciphertext, tier::CACHE).unwrap();
    assert!(st.tier(&c[0].cid).unwrap().is_none(), "the oldest went, found through the rebuilt order");
    assert!(st.tier(&c[1].cid).unwrap().is_some());
    assert_eq!(st.usage().unwrap().cache, 4 * K4);
}

/// Whatever happens to chunks (inserted in any tier, flags merged, tiers
/// set, read, removed, evicted), the eviction order stays in step.
#[test]
fn the_eviction_order_stays_in_step_with_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path(), Budget { cache_max: Some(40 * K4), ..Default::default() });
    let c: Vec<Sealed> = (0..120).map(chunk).collect();
    let tiers = [tier::CACHE, tier::SPARE, tier::PINNED, tier::SERVING, tier::CACHE | tier::SPARE];
    let mut s = 7u64;
    let mut next = |n: u64| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s % n
    };
    for step in 0..3000 {
        let x = &c[next(c.len() as u64) as usize];
        match next(6) {
            0 | 1 => {
                let _ = st.insert(&x.cid, &x.ciphertext, tiers[next(5) as usize]);
            }
            2 => {
                st.set_tier(&x.cid, tiers[next(5) as usize]).unwrap();
            }
            3 => {
                st.fetch(&x.cid).unwrap();
            }
            4 => {
                st.remove(&x.cid).unwrap();
            }
            _ => {
                st.flush_access().unwrap();
                st.enforce().unwrap();
            }
        }
        if step % 500 == 499 {
            st.flush_access().unwrap();
            assert!(st.eviction_order_in_step().unwrap(), "out of step after {} steps", step + 1);
        }
    }
}

/// Evicting cached chunks commits lightly: a cache full of video churns
/// once per incoming batch, and a durable commit costs ~1 MiB.
#[test]
fn evicting_cached_chunks_is_not_durable() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path(), Budget { cache_max: Some(4 * K4), ..Default::default() });
    for n in 0..4 {
        let c = chunk(n);
        st.insert(&c.cid, &c.ciphertext, tier::CACHE).unwrap();
    }
    let d0 = st.durable_write_transactions();
    for n in 4..20 {
        let c = chunk(n);
        st.insert(&c.cid, &c.ciphertext, tier::CACHE).unwrap();
    }
    assert_eq!(st.usage().unwrap().cache, 4 * K4, "evicted down to the cap");
    assert_eq!(st.durable_write_transactions(), d0);
}
