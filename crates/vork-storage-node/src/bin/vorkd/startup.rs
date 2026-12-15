//! Keeping a node's memory in bounds while its libraries load (a phone's
//! vorkd reached 3.8 GB within a minute of starting and was killed, on
//! every start, 2026-12-15).

/// Whether the store's record view stays as it is when a library resumes
/// from its checkpoint. A view is written whole in one transaction and
/// never behind the checkpoint, so it's the checkpoint's state plus the
/// commits since: those apply again and mark their records, and the counts
/// are compared after (`check_after_catching_up`). Comparing them at once
/// rewrote the phone's photos (23,150 records against the checkpoint's
/// 23,148: two added since) on every start. A lazily held library's state
/// is only the part held here: rewriting its view from that emptied it.
pub fn view_stays(_lazy: bool, unparked: bool, view_count: usize, _state_count: usize) -> bool {
    unparked || view_count > 0
}

/// Whether the view's count is compared with the state's once the commits
/// since the checkpoint have applied again (see [`view_stays`]).
pub fn check_after_catching_up(lazy: bool, unparked: bool, view_count: usize, state_count: usize) -> bool {
    !lazy && !unparked && view_count > 0 && view_count != state_count
}

/// Whether a lazily held library makes a checkpoint of its own now: when it
/// has none it can load (a checkpoint whose chunks are gone left it
/// replaying every chain on each start, forever), its state was built from
/// every commit, and no first sync is still looking for a grant holder's.
pub fn lazy_checkpoints(usable_checkpoint: bool, from_start: bool, since_checkpoint: usize, seeking: bool) -> bool {
    !usable_checkpoint && from_start && since_checkpoint > 0 && !seeking
}

/// Whether this process uses more than its share of the device's memory
/// (a quarter): then libraries not in use let their state go. A phone
/// (5.5 GB) held every library's state at once after starting, past 3.5 GB.
/// Unknown sizes (0) never count as short.
pub fn memory_short(used_kb: u64, total_kb: u64) -> bool {
    total_kb > 0 && used_kb.saturating_mul(4) > total_kb
}

/// This process's resident memory and the device's, in KiB, where the
/// system tells them (Linux and Android).
pub fn memory_now() -> Option<(u64, u64)> {
    let pages: u64 = std::fs::read_to_string("/proc/self/statm").ok()?.split_whitespace().nth(1)?.parse().ok()?;
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:")?.trim().strip_suffix("kB")?.trim().parse().ok())?;
    Some((pages * 4, total))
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

    #[test]
    fn the_phone_at_3_6_gb_is_short_of_memory() {
        assert!(memory_short(3_700_000, 5_633_304));
    }

    #[test]
    fn a_quarter_of_the_device_is_not_short() {
        assert!(!memory_short(1_000_000, 5_633_304));
        assert!(!memory_short(4_000_000, 30_732_040));
    }

    #[test]
    fn unknown_sizes_are_never_short() {
        assert!(!memory_short(3_700_000, 0));
        assert!(!memory_short(0, 0));
    }

    #[test]
    fn memory_is_read_where_the_system_tells_it() {
        if cfg!(target_os = "linux") || cfg!(target_os = "android") {
            let (used, total) = memory_now().expect("read from /proc");
            assert!(used > 0 && total > used);
        } else {
            assert!(memory_now().is_none());
        }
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
    fn a_turn_ends_when_dropped() {
        let locks = Arc::new(OneAtATime::new("test"));
        drop(locks.enter("photos"));
        let other = locks.clone();
        std::thread::spawn(move || drop(other.enter("photos"))).join().unwrap();
    }

    #[test]
    fn a_lazy_librarys_view_stays_though_its_state_is_partial() {
        // The phone's eesti-aadressid: 22,518 records in the view, none of
        // the state's leaves held here.
        assert!(view_stays(true, false, 22_518, 0));
    }

    #[test]
    fn a_whole_librarys_view_stays_and_is_checked_after_catching_up() {
        assert!(view_stays(false, false, 23_150, 23_148));
        assert!(check_after_catching_up(false, false, 23_150, 23_148));
    }

    #[test]
    fn matching_counts_need_no_check() {
        assert!(view_stays(false, false, 23_148, 23_148));
        assert!(!check_after_catching_up(false, false, 23_148, 23_148));
    }

    #[test]
    fn a_lazy_library_is_not_checked() {
        assert!(!check_after_catching_up(true, false, 22_518, 0));
    }

    #[test]
    fn an_empty_view_is_always_written() {
        assert!(!view_stays(true, false, 0, 0));
        assert!(!view_stays(false, false, 0, 0));
    }

    #[test]
    fn back_from_parking_the_view_stays() {
        assert!(view_stays(false, true, 10, 9));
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
