//! Taking turns at a library, and when a library makes a checkpoint of its
//! own (a phone's vorkd reached 3.8 GB within a minute of starting and was
//! killed, on every start, 2026-12-15; ADR-0042 then moved the merge state
//! to disk).

/// Whether a lazily held library makes a checkpoint of its own now: when it
/// has none it can load (a checkpoint whose chunks are gone left it
/// replaying every chain on each start, forever), its state was built from
/// every commit, and no first sync is still looking for a grant holder's.
pub fn lazy_checkpoints(usable_checkpoint: bool, from_start: bool, since_checkpoint: usize, seeking: bool) -> bool {
    !usable_checkpoint && from_start && since_checkpoint > 0 && !seeking
}

/// One at a time per library: a second caller for the same library waits
/// for the first to finish (it then finds the work done), callers for other
/// libraries don't wait. The storage app asked for each library's summary
/// several times at once, and each call loaded the library's history into
/// memory of its own: three copies of 350,000 operations.
pub struct OneAtATime {
    name: &'static str,
    busy: std::sync::Mutex<std::collections::HashSet<String>>,
    done: std::sync::Condvar,
}

thread_local! {
    /// What this thread holds (by lock name and library): taking it again
    /// on the same thread goes ahead instead of waiting for itself.
    static HELD: std::cell::RefCell<std::collections::HashSet<(&'static str, String)>> = Default::default();
}

impl OneAtATime {
    pub fn new(name: &'static str) -> Self {
        OneAtATime { name, busy: Default::default(), done: Default::default() }
    }

    /// Waits for `key`'s turn; it ends when the returned turn is dropped.
    pub fn enter(&self, key: &str) -> Turn<'_> {
        if HELD.with(|h| h.borrow().contains(&(self.name, key.to_string()))) {
            return Turn { owner: self, key: None };
        }
        let mut busy = self.busy.lock().unwrap();
        while busy.contains(key) {
            busy = self.done.wait(busy).unwrap();
        }
        busy.insert(key.to_string());
        HELD.with(|h| h.borrow_mut().insert((self.name, key.to_string())));
        Turn { owner: self, key: Some(key.to_string()) }
    }

    /// Whether `key`'s turn is taken now.
    pub fn busy(&self, key: &str) -> bool {
        self.busy.lock().unwrap().contains(key)
    }
}

/// A turn of [`OneAtATime`].
pub struct Turn<'a> {
    owner: &'a OneAtATime,
    key: Option<String>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            HELD.with(|h| h.borrow_mut().remove(&(self.owner.name, key.clone())));
            self.owner.busy.lock().unwrap().remove(&key);
            self.owner.done.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// The most callers inside at once, for `keys` entered from a thread each.
    fn most_inside(keys: &[&'static str]) -> usize {
        let locks = Arc::new(OneAtATime::new("test"));
        let inside = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = keys
            .iter()
            .map(|k| {
                let (locks, inside, most) = (locks.clone(), inside.clone(), most.clone());
                let k = *k;
                std::thread::spawn(move || {
                    let _turn = locks.enter(k);
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(50));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        most.load(Ordering::SeqCst)
    }

    /// ADR-0042 §14: a library's merge is a run of bounded batches, each
    /// one write transaction, so a write that comes while a large batch is
    /// applied (the user's own, during a sync) waits for that batch only.
    #[test]
    fn own_write_waits_one_batch() {
        use std::time::Instant;
        use vork_core::{
            merge::Control,
            ops::{Op, WriterCommit, WriterKey},
            record::Value,
            Cid,
        };
        use vork_store::{BatchOutcome, SlabStore, BATCH_COMMITS, BATCH_OPS, BATCH_TIME};

        const CREATOR: WriterKey = [7; 32];
        const T0: u64 = 1_700_000_000_000;
        let commit = |seq: u64, ops: Vec<Op>| (CREATOR, Arc::new(WriterCommit { seq, time_ms: T0 + seq, ops }), Cid::of(&seq.to_be_bytes()));
        let id = |n: u64| -> [u8; 16] { [&n.to_be_bytes()[..], &[0xa5; 8]].concat().try_into().unwrap() };
        // A sync's batch: as many commits and operations as a batch takes,
        // each a record of its own with a large value.
        let per = (BATCH_OPS / BATCH_COMMITS) as u64;
        let big: Vec<_> = (1..=BATCH_COMMITS as u64)
            .map(|seq| commit(seq, (0..per).map(|i| Op::Set(id(seq * per + i), "v".into(), Value::Str("x".repeat(2_000)))).collect()))
            .collect();
        let own = vec![commit(BATCH_COMMITS as u64 + 1, vec![Op::Set([0xee; 16], "title".into(), Value::Str("mine".into()))])];

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SlabStore::open(dir.path()).unwrap());
        let began = Instant::now();
        let sync = {
            let store = store.clone();
            std::thread::spawn(move || {
                let mut control = Control::new(&CREATOR, Vec::new(), None);
                store.apply_batch("lib", &CREATOR, &mut control, &big).unwrap()
            })
        };
        std::thread::sleep(Duration::from_millis(20)); // the batch has the store now
        let write = {
            let store = store.clone();
            std::thread::spawn(move || {
                let mut control = Control::new(&CREATOR, Vec::new(), None);
                let out = store.apply_batch("lib", &CREATOR, &mut control, &own).unwrap();
                (out, began.elapsed())
            })
        };
        let synced = sync.join().unwrap();
        let (written, waited) = write.join().unwrap();
        assert!(matches!(synced, BatchOutcome::Applied { applied, .. } if applied >= 1), "{synced:?}");
        assert!(matches!(written, BatchOutcome::Applied { applied: 1, .. }), "{written:?}");
        assert!(waited <= BATCH_TIME + Duration::from_secs(1), "the own write waited {waited:?}");
        assert!(store.get_record("lib", &[0xee; 16]).unwrap().is_some(), "the own write is in the view");
        assert!(store.get_record("lib", &id(per)).unwrap().is_some(), "the batch's first commit is in the view");
    }

    #[test]
    fn callers_for_one_library_take_turns() {
        assert_eq!(most_inside(&["eesti-kohad", "eesti-kohad", "eesti-kohad"]), 1);
    }

    #[test]
    fn callers_for_different_libraries_go_together() {
        assert_eq!(most_inside(&["photos", "music", "Isiklik"]), 3);
    }

    #[test]
    fn the_same_thread_enters_again_without_waiting_for_itself() {
        let locks = OneAtATime::new("test");
        let _outer = locks.enter("photos");
        let _inner = locks.enter("photos");
    }

    #[test]
    fn a_taken_turn_is_busy() {
        let locks = OneAtATime::new("test");
        assert!(!locks.busy("photos"));
        let turn = locks.enter("photos");
        assert!(locks.busy("photos") && !locks.busy("music"));
        drop(turn);
        assert!(!locks.busy("photos"));
    }

    #[test]
    fn a_turn_ends_when_dropped() {
        let locks = Arc::new(OneAtATime::new("test"));
        drop(locks.enter("photos"));
        let other = locks.clone();
        std::thread::spawn(move || drop(other.enter("photos"))).join().unwrap();
    }

    #[test]
    fn a_lazy_library_replaces_a_checkpoint_it_cannot_load() {
        assert!(lazy_checkpoints(false, true, 276, false));
    }

    #[test]
    fn a_lazy_library_with_a_usable_checkpoint_makes_none() {
        assert!(!lazy_checkpoints(true, true, 276, false));
    }

    #[test]
    fn no_checkpoint_from_part_of_the_history_or_while_seeking() {
        assert!(!lazy_checkpoints(false, false, 276, false));
        assert!(!lazy_checkpoints(false, true, 0, false));
        assert!(!lazy_checkpoints(false, true, 276, true));
    }
}
