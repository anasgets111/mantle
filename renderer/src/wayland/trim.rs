//! When the loop hands freed memory back: a whole Lua cycle, in slices, then `malloc_trim`, debounced.

use std::time::{Duration, Instant};

/// Quiet time a request waits out, so a burst of releases (a filter narrowing on every keystroke)
/// costs one trim after the last one. Longer than a typist's gap between keys.
const SETTLE: Duration = Duration::from_millis(1000);
/// Minimum spacing between trims. A trim costs a full GC, ms to tens of ms on a big heap; one per
/// 5 s caps that near 0.5% of a core while memory still returns within seconds.
const SPACING: Duration = Duration::from_secs(5);

/// Longest `malloc_trim` waits for a turn with no frame pending, which an endless animation never gives.
const FRAME_WAIT: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Trim {
    due: Option<Instant>,
    last: Option<Instant>,
    /// The due trim still waits for its collection, then for a frame.
    collecting: bool,
    /// When `malloc_trim` stops waiting for a frame, once the collection is over.
    give_up: Option<Instant>,
}

impl Trim {
    /// Something freed memory in bulk. Restarts the settle wait, never earlier than `SPACING`
    /// after the last trim.
    /// ponytail: steady typing defers the trim until it stops. Upgrade: cap the deferral.
    pub(super) fn request(&mut self, now: Instant) {
        let earliest = self.last.map_or(now, |last| last + SPACING);
        self.due = Some((now + SETTLE).max(earliest));
    }

    /// The loop's wake for a pending trim.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.due.into_iter().chain(self.give_up).min()
    }

    /// Whether the trim is due at `now`; true clears it, and its collection starts.
    pub(super) fn take_due(&mut self, now: Instant) -> bool {
        let due = self.due.is_some_and(|due| due <= now);
        if due {
            self.due = None;
            self.last = Some(now);
            self.collecting = true;
        }
        due
    }

    /// Whether `malloc_trim` may run for the due trim: the collector has no more to do and no surface waits
    /// for a frame, or one has for [`FRAME_WAIT`].
    /// ponytail: it walks every free chunk of the process, freed images included, 1.6 ms at worst so far, and an
    /// endless animation still pays that between two frames. Upgrade: call it from another thread.
    pub(super) fn take_collected(&mut self, now: Instant, collecting: bool, animating: bool) -> bool {
        if collecting || !self.collecting {
            return false;
        }
        let give_up = *self.give_up.get_or_insert(now + FRAME_WAIT);
        if animating && now < give_up {
            return false;
        }
        (self.collecting, self.give_up) = (false, None);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trims a loop ticking every 10 ms runs over `keys` requests 200 ms apart, then idling.
    fn trims(keys: u32) -> u32 {
        let start = Instant::now();
        let mut trim = Trim::default();
        let mut count = 0;
        for tick in 0..(keys * 20 + 1000) {
            let now = start + Duration::from_millis(u64::from(tick) * 10);
            if tick % 20 == 0 && tick < keys * 20 {
                trim.request(now);
            }
            count += u32::from(trim.take_due(now));
        }
        count
    }

    #[test]
    fn malloc_trim_runs_once_after_the_due_trims_collection_ends() {
        let start = Instant::now();
        let mut trim = Trim::default();
        assert!(!trim.take_collected(start, false, false), "no trim is due");
        trim.request(start);
        let now = start + SETTLE;
        assert!(trim.take_due(now));
        let turns = [true, true, false, false].map(|collecting| trim.take_collected(now, collecting, false));
        assert_eq!(turns, [false, false, true, false]);
    }

    #[test]
    fn malloc_trim_waits_for_the_last_frame_but_not_for_an_endless_animation() {
        let start = Instant::now();
        for stops in [true, false] {
            let mut trim = Trim::default();
            trim.request(start);
            let now = start + SETTLE;
            assert!(trim.take_due(now));
            assert!(!trim.take_collected(now, false, true), "a frame is pending");
            assert_eq!(trim.deadline(), Some(now + FRAME_WAIT), "the loop wakes for the limit");
            let soon = now + FRAME_WAIT / 2;
            assert!(!trim.take_collected(soon, false, true));
            assert!(trim.take_collected(if stops { soon } else { now + FRAME_WAIT }, false, !stops));
            assert_eq!(trim.deadline(), None);
        }
    }

    #[test]
    fn a_burst_of_narrowing_keystrokes_trims_once_after_it_ends() {
        assert_eq!(trims(1), 1);
        assert_eq!(trims(50), 1, "before the debounce this was 50, one per shed");
    }
}
