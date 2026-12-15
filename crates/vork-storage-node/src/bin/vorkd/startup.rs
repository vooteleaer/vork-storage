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

/// What a rebuild from the chains does (ADR-0042 §12).
#[derive(Debug, PartialEq)]
pub struct RebuildPlan {
    /// Mark the library as needing the history before its checkpoint: sync
    /// fetches every chain whole, then rebuilds.
    pub fetch_history: bool,
    /// Build from the chains held now (else the state stays as it is).
    pub build: bool,
}

/// A rebuild whose chains don't all reach back to their start
/// (`from_start` false) on a node holding a checkpoint lacks the history
/// before it: that is fetched. Meanwhile a usable state (`state_kept`)
/// stays as it is; without one (its checkpoint didn't load) the library is
/// built from what's here, as before.
pub fn rebuild_plan(from_start: bool, needs_history: bool, has_checkpoint: bool, state_kept: bool) -> RebuildPlan {
    let fetch_history = !from_start && !needs_history && has_checkpoint;
    RebuildPlan { fetch_history, build: !(fetch_history && state_kept) }
}

/// Whether a lazily held library without a usable checkpoint replays its
/// chains on load: only while its meta says neither that its state is
/// whole (`from_start`), nor that it waits for the history, nor that it
/// was replayed already (`replayed`: once, whatever it found).
pub fn replay_on_load(lazy: bool, from_start: bool, needs_history: bool, replayed: bool) -> bool {
    lazy && !from_start && !needs_history && !replayed
}

/// Whether a peer's checkpoint and this node's disagree (ADR-0042,
/// "Repair"): at the same frontier, every node makes the same checkpoint,
/// so a different one (its state root, or its control part) means one of
/// them is wrong. At different frontiers they can't be compared.
pub fn checkpoints_disagree(own: &vork_core::checkpoint::Checkpoint, theirs: &vork_core::checkpoint::Checkpoint) -> bool {
    let frontier = |c: &vork_core::checkpoint::Checkpoint| {
        let mut f = c.frontier.clone();
        f.sort_by_key(|f| f.writer);
        f
    };
    frontier(own) == frontier(theirs) && (own.state != theirs.state || own.control != theirs.control || own.high != theirs.high)
}

/// One at a time per library: a second caller for the same library waits
/// for the first to finish (it then finds the work done), callers for other
/// libraries don't wait. The storage app asked for each library's summary
/// several times at once, and each call loaded the library's history into
/// memory of its own: three copies of 350,000 operations.
pub struct OneAtATime {
    name: &'static str,
    state: std::sync::Mutex<Turns>,
    done: std::sync::Condvar,
    /// The longest wait for each key's turn (`enter`), for tests that
    /// bound it (ADR-0042 §14).
    #[cfg(test)]
    longest: std::sync::Mutex<std::collections::HashMap<String, std::time::Duration>>,
}

/// Which keys' turns are taken, and how many callers wait for each.
#[derive(Default)]
struct Turns {
    busy: std::collections::HashSet<String>,
    waiting: std::collections::HashMap<String, usize>,
}

impl Turns {
    fn waiting(&self, key: &str) -> usize {
        self.waiting.get(key).copied().unwrap_or(0)
    }
}

thread_local! {
    /// What this thread holds (by lock name and library): taking it again
    /// on the same thread goes ahead instead of waiting for itself.
    static HELD: std::cell::RefCell<std::collections::HashSet<(&'static str, String)>> = Default::default();
}

impl OneAtATime {
    pub fn new(name: &'static str) -> Self {
        OneAtATime {
            name,
            state: Default::default(),
            done: Default::default(),
            #[cfg(test)]
            longest: Default::default(),
        }
    }

    /// Waits for `key`'s turn; it ends when the returned turn is dropped.
    pub fn enter(&self, key: &str) -> Turn<'_> {
        if HELD.with(|h| h.borrow().contains(&(self.name, key.to_string()))) {
            return Turn { owner: self, key: None };
        }
        #[cfg(test)]
        let began = std::time::Instant::now();
        let state = self.state.lock().unwrap();
        drop(self.take(state, key));
        #[cfg(test)]
        {
            let waited = began.elapsed();
            let mut l = self.longest.lock().unwrap();
            let e = l.entry(key.to_string()).or_default();
            *e = (*e).max(waited);
        }
        HELD.with(|h| h.borrow_mut().insert((self.name, key.to_string())));
        Turn { owner: self, key: Some(key.to_string()) }
    }

    /// Waits until `key` is free, then takes it.
    fn take<'s>(&'s self, mut state: std::sync::MutexGuard<'s, Turns>, key: &str) -> std::sync::MutexGuard<'s, Turns> {
        if state.busy.contains(key) {
            *state.waiting.entry(key.to_string()).or_default() += 1;
            while state.busy.contains(key) {
                state = self.done.wait(state).unwrap();
            }
            let n = state.waiting.get_mut(key).expect("counted");
            *n -= 1;
            if *n == 0 {
                state.waiting.remove(key);
            }
        }
        state.busy.insert(key.to_string());
        state
    }

    /// Whether `key`'s turn is taken now.
    pub fn busy(&self, key: &str) -> bool {
        self.state.lock().unwrap().busy.contains(key)
    }

    /// The longest any caller waited for `key`'s turn since the last call
    /// (forgotten then).
    #[cfg(test)]
    pub fn longest_wait(&self, key: &str) -> std::time::Duration {
        self.longest.lock().unwrap().remove(key).unwrap_or_default()
    }

    /// How many callers wait for `key`'s turn now.
    #[cfg(test)]
    fn waiting(&self, key: &str) -> usize {
        self.state.lock().unwrap().waiting(key)
    }
}

/// A turn of [`OneAtATime`].
pub struct Turn<'a> {
    owner: &'a OneAtATime,
    key: Option<String>,
}

impl Turn<'_> {
    /// Lets a caller waiting for this turn go first, then takes it back: a
    /// long piece of work (a library's catch-up, batch by batch) holds
    /// others up for one step of it, not all of it (ADR-0042 §14). Nobody
    /// waiting, or a turn taken again on the same thread: goes on at once.
    pub fn yield_to_waiters(&mut self) {
        let Some(key) = &self.key else { return };
        let owner = self.owner;
        let mut state = owner.state.lock().unwrap();
        if state.waiting(key) == 0 {
            return;
        }
        state.busy.remove(key);
        owner.done.notify_all();
        // Until a waiter has it (or none is left), then in line again.
        while !state.busy.contains(key) && state.waiting(key) > 0 {
            state = owner.done.wait(state).unwrap();
        }
        drop(owner.take(state, key));
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            HELD.with(|h| h.borrow_mut().remove(&(self.owner.name, key.clone())));
            self.owner.state.lock().unwrap().busy.remove(&key);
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

    /// A lazily held library with no usable checkpoint replays its chains
    /// on load once; the meta then says so, whatever the replay found
    /// (chains whose start is evicted here stay not from the start).
    #[test]
    fn a_lazy_library_replays_once() {
        assert!(replay_on_load(true, false, false, false));
        assert!(!replay_on_load(true, false, false, true), "replayed once already, from_start still false");
        assert!(!replay_on_load(true, true, false, false), "known whole");
        assert!(!replay_on_load(true, false, true, false), "waits for the history");
        assert!(!replay_on_load(false, false, false, false), "held whole: its state is the chains'");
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
    fn a_turn_yields_to_a_waiter_and_comes_back() {
        let locks = Arc::new(OneAtATime::new("test"));
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut turn = locks.enter("photos");
        // Nobody waits: it goes on at once.
        turn.yield_to_waiters();
        order.lock().unwrap().push("long: batch 1");
        let waiter = {
            let (locks, order) = (locks.clone(), order.clone());
            std::thread::spawn(move || {
                let _t = locks.enter("photos");
                order.lock().unwrap().push("own write");
            })
        };
        while locks.waiting("photos") == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        turn.yield_to_waiters();
        assert!(locks.busy("photos"), "back in its turn");
        order.lock().unwrap().push("long: batch 2");
        drop(turn);
        waiter.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["long: batch 1", "own write", "long: batch 2"]);
    }

    #[test]
    fn a_turn_ends_when_dropped() {
        let locks = Arc::new(OneAtATime::new("test"));
        drop(locks.enter("photos"));
        let other = locks.clone();
        std::thread::spawn(move || drop(other.enter("photos"))).join().unwrap();
    }

    #[test]
    fn a_rebuild_without_the_history_keeps_a_usable_state_and_fetches_it() {
        assert_eq!(rebuild_plan(false, false, true, true), RebuildPlan { fetch_history: true, build: false });
    }

    #[test]
    fn an_unusable_checkpoint_without_the_history_fetches_it_and_builds_from_what_is_here() {
        // The phone's eesti-kohad: its checkpoint's chunks were gone, and
        // the history before it had never been fetched.
        assert_eq!(rebuild_plan(false, false, true, false), RebuildPlan { fetch_history: true, build: true });
    }

    #[test]
    fn a_rebuild_with_the_history_or_without_a_checkpoint_just_builds() {
        assert_eq!(rebuild_plan(true, false, true, true), RebuildPlan { fetch_history: false, build: true });
        assert_eq!(rebuild_plan(false, false, false, true), RebuildPlan { fetch_history: false, build: true });
        // Already fetching it: built from what's here meanwhile (once only).
        assert_eq!(rebuild_plan(false, true, true, true), RebuildPlan { fetch_history: false, build: true });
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

    fn checkpoint(frontier_seq: u64, root: u8) -> vork_core::checkpoint::Checkpoint {
        use vork_core::{checkpoint::Frontier, Cid, Seed};
        vork_core::checkpoint::Checkpoint {
            control: Vec::new(),
            frontier: vec![Frontier { writer: [1; 32], seq: frontier_seq, time_ms: 10, commit: Cid::of(&frontier_seq.to_be_bytes()) }],
            high: None,
            state: Some((Cid::of(&[root]), Seed([root; 32]))),
        }
    }

    #[test]
    fn checkpoints_at_one_frontier_with_different_roots_disagree() {
        assert!(checkpoints_disagree(&checkpoint(5, 1), &checkpoint(5, 2)));
    }

    #[test]
    fn checkpoints_with_the_same_root_or_at_different_frontiers_agree() {
        assert!(!checkpoints_disagree(&checkpoint(5, 1), &checkpoint(5, 1)));
        assert!(!checkpoints_disagree(&checkpoint(5, 1), &checkpoint(6, 2)));
    }
}
