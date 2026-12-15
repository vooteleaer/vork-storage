use std::fs;

use vork_core::{manifest, seal, Cid, ConvergenceSecret};
use vork_store::{tier, SlabStore, StoreError};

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

fn sealed(n: u64, len: usize) -> vork_core::Sealed {
    seal(&ConvergenceSecret::public(), &noise(len, n + 1)).unwrap()
}

fn segment_files(root: &std::path::Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for class in fs::read_dir(root.join("slabs")).unwrap() {
        let class = class.unwrap();
        for seg in fs::read_dir(class.path()).unwrap() {
            let seg = seg.unwrap();
            out.push((format!("{}/{}", class.file_name().to_string_lossy(), seg.file_name().to_string_lossy()),
                      fs::metadata(seg.path()).unwrap().len())); // the file itself: NTFS updates a directory entry's size lazily while the file is open
        }
    }
    out.sort();
    out
}

#[test]
fn persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let a = sealed(1, 3000);
    {
        let st = SlabStore::open(dir.path()).unwrap();
        assert!(st.insert(&a.cid, &a.ciphertext, tier::CACHE).unwrap());
    }
    let st = SlabStore::open(dir.path()).unwrap();
    assert_eq!(st.fetch(&a.cid).unwrap().unwrap(), a.ciphertext);
    assert_eq!(st.fetch(&sealed(2, 10).cid).unwrap(), None);
}

#[test]
fn dedup_merges_tiers_without_new_slot() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let a = sealed(1, 3000);
    assert!(st.insert(&a.cid, &a.ciphertext, tier::CACHE).unwrap());
    assert!(!st.insert(&a.cid, &a.ciphertext, tier::PINNED).unwrap());
    assert_eq!(st.tier(&a.cid).unwrap(), Some(tier::CACHE | tier::PINNED));
    assert_eq!(st.len().unwrap(), 1);
    assert_eq!(segment_files(dir.path()), vec![("c4k/seg-000000".into(), 4096)]);
}

#[test]
fn freed_slots_are_reused() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let (a, b, c) = (sealed(1, 3000), sealed(2, 3000), sealed(3, 3000));
    st.insert(&a.cid, &a.ciphertext, tier::CACHE).unwrap();
    st.insert(&b.cid, &b.ciphertext, tier::CACHE).unwrap();
    assert!(st.remove(&a.cid).unwrap());
    st.insert(&c.cid, &c.ciphertext, tier::CACHE).unwrap();
    // c took a's slot: the segment didn't grow past two slots
    assert_eq!(segment_files(dir.path()), vec![("c4k/seg-000000".into(), 2 * 4096)]);
    assert_eq!(st.fetch(&a.cid).unwrap(), None);
    assert_eq!(st.fetch(&b.cid).unwrap().unwrap(), b.ciphertext);
    assert_eq!(st.fetch(&c.cid).unwrap().unwrap(), c.ciphertext);
}

#[test]
fn corruption_on_disk_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let a = sealed(1, 3000);
    {
        let st = SlabStore::open(dir.path()).unwrap();
        st.insert(&a.cid, &a.ciphertext, tier::CACHE).unwrap();
    }
    let seg = dir.path().join("slabs/c4k/seg-000000");
    let mut bytes = fs::read(&seg).unwrap();
    bytes[123] ^= 0x40;
    fs::write(&seg, bytes).unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    // A damaged copy counts as missing for whoever wanted it (fetched again
    // from peers), and the store remembers it was found damaged.
    assert_eq!(st.fetch(&a.cid).unwrap(), None);
    assert!(st.is_damaged(&a.cid));
    assert_eq!(st.tier(&a.cid).unwrap(), Some(tier::CACHE), "nothing is deleted: the entry stays until good bytes arrive");
}

/// Flips one byte of the stored copy of the first 4 KiB-class slot, in place.
fn damage_first_4k_slot(root: &std::path::Path) {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut f = fs::OpenOptions::new().read(true).write(true).open(root.join("slabs/c4k/seg-000000")).unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(123)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(123)).unwrap();
    f.write_all(&[b[0] ^ 0x40]).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn good_bytes_replace_a_damaged_copy_in_place_keeping_its_tier() {
    let dir = tempfile::tempdir().unwrap();
    let a = sealed(1, 3000);
    {
        let st = SlabStore::open(dir.path()).unwrap();
        st.insert(&a.cid, &a.ciphertext, tier::PINNED).unwrap();
    }
    damage_first_4k_slot(dir.path());
    let st = SlabStore::open(dir.path()).unwrap();
    let before = st.usage().unwrap();
    assert_eq!(st.fetch(&a.cid).unwrap(), None, "the damaged copy is not handed out");

    // The good copy arrives the way a fetch from a peer stores it: the cache tier.
    let mut cache = vork_store::CacheTier(&st);
    vork_core::Store::put(&mut cache, a.cid, a.ciphertext.clone()).unwrap();

    assert_eq!(st.fetch(&a.cid).unwrap().unwrap(), a.ciphertext, "the damaged copy was replaced");
    assert!(!st.is_damaged(&a.cid));
    let flags = st.tier(&a.cid).unwrap().unwrap();
    assert!(flags & tier::PINNED != 0, "own data stays pinned: {flags}");
    assert_eq!(vork_store::Tier::of(flags), vork_store::Tier::Pinned);
    assert_eq!(st.usage().unwrap(), before, "same slot, same tier: usage unchanged");
    assert_eq!(st.len().unwrap(), 1);
    assert_eq!(segment_files(dir.path()), vec![("c4k/seg-000000".into(), 4096)], "rewritten in place, no new slot");

    // Pinned again by an own write: exactly as it was.
    st.set_tier(&a.cid, tier::PINNED).unwrap();
    damage_first_4k_slot(dir.path());
    assert_eq!(st.fetch(&a.cid).unwrap(), None);
    assert!(!st.insert(&a.cid, &a.ciphertext, tier::PINNED).unwrap(), "replacing is not adding: a roll-back mustn't remove it");
    assert_eq!(st.fetch(&a.cid).unwrap().unwrap(), a.ciphertext);
    assert_eq!(st.tier(&a.cid).unwrap(), Some(tier::PINNED));
}

#[test]
fn a_batch_replaces_a_damaged_copy_too() {
    let dir = tempfile::tempdir().unwrap();
    let a = sealed(1, 3000);
    let st = SlabStore::open(dir.path()).unwrap();
    st.insert(&a.cid, &a.ciphertext, tier::SERVING).unwrap();
    damage_first_4k_slot(dir.path());
    assert_eq!(st.fetch(&a.cid).unwrap(), None);
    assert_eq!(st.insert_batch(&[(a.cid, a.ciphertext.clone())], tier::SERVING).unwrap(), vec![false]);
    assert_eq!(st.fetch(&a.cid).unwrap().unwrap(), a.ciphertext);
    assert_eq!(st.tier(&a.cid).unwrap(), Some(tier::SERVING));
}

#[test]
fn inserting_a_chunk_not_known_damaged_reads_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let a = sealed(1, 3000);
    let st = SlabStore::open(dir.path()).unwrap();
    st.insert(&a.cid, &a.ciphertext, tier::PINNED).unwrap();
    // Damaged behind the store's back: nothing has read it since.
    damage_first_4k_slot(dir.path());
    let writes = st.write_transactions();
    assert!(!st.insert(&a.cid, &a.ciphertext, tier::PINNED).unwrap());
    assert_eq!(st.write_transactions(), writes, "same flags: no index write");
    // No read on the insert path either: the damage is still unknown and unrepaired.
    assert!(!st.is_damaged(&a.cid));
    assert_eq!(st.fetch(&a.cid).unwrap(), None, "the copy was not rewritten");
    // Once a read has found it, the next insert repairs it.
    assert!(!st.insert(&a.cid, &a.ciphertext, tier::PINNED).unwrap());
    assert_eq!(st.fetch(&a.cid).unwrap().unwrap(), a.ciphertext);
}

#[test]
fn refuses_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let a = sealed(1, 3000);
    let wrong = Cid::of(b"something else");
    assert!(matches!(st.insert(&wrong, &a.ciphertext, tier::CACHE), Err(StoreError::Corrupt(_))));
    assert!(matches!(st.insert(&a.cid, &a.ciphertext[..1000], tier::CACHE), Err(StoreError::NotAClassSize(1000))));
    assert!(st.is_empty().unwrap());
}

#[test]
fn files_roundtrip_through_the_slab_store() {
    let dir = tempfile::tempdir().unwrap();
    let data = noise(3_000_000, 77);
    let file = {
        let mut st = SlabStore::open(dir.path()).unwrap();
        st.set_sync(false);
        manifest::write(&mut st, &ConvergenceSecret::personal([4; 32]), &data).unwrap()
    };
    let st = SlabStore::open(dir.path()).unwrap();
    assert_eq!(manifest::read_all(&st, &file).unwrap(), data);
    assert_eq!(manifest::read_range(&st, &file, 1_234_567..1_300_000).unwrap(), &data[1_234_567..1_300_000]);

    // own writes are pinned
    assert_eq!(st.tier(&file.root).unwrap(), Some(tier::PINNED));
    // one segment per size class in use, not one file per chunk
    let segs = segment_files(dir.path());
    assert!(segs.len() <= vork_core::chunk::CLASSES.len(), "{segs:?}");
    assert!(segs.iter().all(|(name, _)| name.ends_with("seg-000000")), "{segs:?}");
    assert!(st.len().unwrap() > 100);
    let on_disk: u64 = segs.iter().map(|(_, n)| n).sum();
    eprintln!("{} chunks, {} data bytes, {} on disk ({:.0}% overhead)",
              st.len().unwrap(), data.len(), on_disk, (on_disk as f64 / data.len() as f64 - 1.0) * 100.0);
}

#[test]
fn serving_index_is_per_chunk_and_publish_is_separate() {
    use vork_core::{manifest::write_tracked, ChunkToken};
    let dir = tempfile::tempdir().unwrap();
    let st = SlabStore::open(dir.path()).unwrap();
    let (file, blobs) = write_tracked(
        &mut vork_store::PinnedTier(&st),
        &ConvergenceSecret::personal([1; 32]),
        &noise(50_000, 5),
        Default::default(),
    )
    .unwrap();

    assert_eq!(st.serving_token(&file.root).unwrap(), None, "nothing is served until registered");
    let tokens: Vec<_> = blobs.iter().map(|(c, s)| (*c, ChunkToken::for_seed(s))).collect();
    st.register_serving(&tokens).unwrap();
    assert_eq!(st.serving_token(&file.root).unwrap(), Some(ChunkToken::for_seed(&file.seed)));
    assert!(!st.is_published(&file.root).unwrap(), "not public unless published");
    let hit = st.served_by_prefix(&file.root.as_bytes()[..8]).unwrap().unwrap();
    assert_eq!((hit.0, hit.2), (file.root, false));

    st.publish(&[file.root]).unwrap();
    assert!(st.is_published(&file.root).unwrap());
}
