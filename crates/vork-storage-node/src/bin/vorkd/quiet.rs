//! Work that would repeat with nothing new to show for it, held back.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// How long heard libraries go unsaved when only the time they were last
/// heard changed. A relay hears the same announces again and again: a
/// router rewrote its heard file 14 times a minute, each rewrite a flush to
/// its SD card.
pub const HEARD_SAVE_EVERY: Duration = Duration::from_secs(600);

/// Whether the heard libraries are written after an announce: at once when
/// what was heard changed, else at most every [`HEARD_SAVE_EVERY`].
pub fn heard_save_due(changed: bool, last_saved: Option<Instant>, now: Instant) -> bool {
    changed || last_saved.is_none_or(|t| now.duration_since(t) >= HEARD_SAVE_EVERY)
}

/// How long a holder that said it has no room gets no repacked leases
/// offered. Each offer costs a stamp: a phone paid one every 20 to 30 s,
/// all day, to a PC over its limit.
pub const NO_ROOM_RETRY: Duration = Duration::from_secs(3600);

/// Keys held back until a time.
pub struct Backoff<K> {
    until: HashMap<K, Instant>,
    wait: Duration,
}

impl<K: Hash + Eq> Backoff<K> {
    pub fn new(wait: Duration) -> Self {
        Backoff { until: HashMap::new(), wait }
    }

    /// Whether `k` is held back at `now`.
    pub fn blocked(&self, k: &K, now: Instant) -> bool {
        self.until.get(k).is_some_and(|&t| now < t)
    }

    /// Holds `k` back for the wait from `now`.
    pub fn hold(&mut self, k: K, now: Instant) {
        self.until.retain(|_, t| now < *t);
        self.until.insert(k, now + self.wait);
    }

    /// Lets `k` through again.
    pub fn clear(&mut self, k: &K) {
        self.until.remove(k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heard_libraries_are_saved_when_changed_or_every_ten_minutes() {
        let t0 = Instant::now();
        assert!(heard_save_due(false, None, t0), "first time");
        assert!(!heard_save_due(false, Some(t0), t0 + Duration::from_secs(5)), "the same announce heard again");
        assert!(heard_save_due(true, Some(t0), t0 + Duration::from_secs(5)), "something new");
        assert!(heard_save_due(false, Some(t0), t0 + HEARD_SAVE_EVERY), "the times, now and then");
    }

    #[test]
    fn a_held_back_key_waits_its_time_then_goes_again() {
        let t0 = Instant::now();
        let mut b = Backoff::new(NO_ROOM_RETRY);
        assert!(!b.blocked(&1, t0));
        b.hold(1, t0);
        assert!(b.blocked(&1, t0 + Duration::from_secs(30)));
        assert!(!b.blocked(&2, t0 + Duration::from_secs(30)), "others aren't");
        assert!(!b.blocked(&1, t0 + NO_ROOM_RETRY));
        b.hold(1, t0);
        b.clear(&1);
        assert!(!b.blocked(&1, t0));
    }
}
