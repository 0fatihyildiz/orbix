//! The night's clock. Every time the night reads comes from a `Clock`, so a
//! test can move a night along (a limit that resets in an hour, a wake time)
//! without waiting for the wall clock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration as StdDuration;

use time::{Duration, OffsetDateTime, UtcOffset};

pub(crate) trait Clock: Send + Sync {
    /// Now, in this machine's local offset.
    fn now(&self) -> OffsetDateTime;
    /// Waits until `until` on this clock, or until `stop` is set, whichever comes first.
    fn sleep_until(&self, until: OffsetDateTime, stop: &AtomicBool);
    /// Waits at most `at_most`, or until `stop` is set.
    fn pause(&self, at_most: StdDuration, stop: &AtomicBool);
}

/// The wall clock. A wait is cut into short slices so a stop request is seen
/// within a second, and so a clock that jumps forward is followed.
pub(crate) struct SystemClock {
    changed: Condvar,
    gate: Mutex<()>,
}

impl SystemClock {
    pub(crate) fn new() -> Self {
        Self {
            changed: Condvar::new(),
            gate: Mutex::new(()),
        }
    }

    fn wait(&self, at_most: StdDuration, stop: &AtomicBool) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(gate) = self.gate.lock() else {
            return;
        };
        let _guard = self
            .changed
            .wait_timeout_while(gate, at_most, |_| !stop.load(Ordering::Relaxed))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        local_now()
    }

    fn sleep_until(&self, until: OffsetDateTime, stop: &AtomicBool) {
        while !stop.load(Ordering::Relaxed) {
            let left = until - local_now();
            if left <= Duration::ZERO {
                return;
            }
            let slice = left.min(Duration::seconds(1));
            match slice.try_into() {
                Ok(slice) => self.wait(slice, stop),
                // Longer than std can say: wait a slice and look again.
                Err(_) => self.wait(StdDuration::from_secs(1), stop),
            }
        }
    }

    fn pause(&self, at_most: StdDuration, stop: &AtomicBool) {
        self.wait(at_most, stop)
    }
}

/// Now with this machine's UTC offset, so `HH:MM` reads the user's wall clock
/// while comparisons between times stay comparisons of instants. Without a
/// local time (the platform could not say), UTC.
pub(crate) fn local_now() -> OffsetDateTime {
    let utc = OffsetDateTime::now_utc();
    let Some(local) = crate::platform::local_datetime() else {
        return utc;
    };
    local.assume_offset(local_offset_at(local, utc))
}

/// The machine's UTC offset, to the minute: civil offsets are whole minutes,
/// and the two readings are a moment apart. UTC when it cannot be told.
fn local_offset_at(local: time::PrimitiveDateTime, utc: OffsetDateTime) -> UtcOffset {
    let minutes = (local.assume_utc() - utc).whole_minutes();
    match i32::try_from(minutes * 60)
        .ok()
        .and_then(|s| UtcOffset::from_whole_seconds(s).ok())
    {
        Some(offset) => offset,
        None => UtcOffset::UTC,
    }
}

/// This machine's UTC offset right now.
pub(crate) fn local_offset() -> UtcOffset {
    let utc = OffsetDateTime::now_utc();
    crate::platform::local_datetime().map_or(UtcOffset::UTC, |local| local_offset_at(local, utc))
}

/// A clock a test sets by hand. A wait jumps straight to the time waited for,
/// so a night in a test takes as long as its agents do.
#[cfg(test)]
pub(crate) struct ManualClock {
    now: Mutex<OffsetDateTime>,
}

#[cfg(test)]
impl ManualClock {
    pub(crate) fn new(at: OffsetDateTime) -> Self {
        Self {
            now: Mutex::new(at),
        }
    }

    pub(crate) fn advance(&self, by: Duration) {
        if let Ok(mut now) = self.now.lock() {
            *now = now.saturating_add(by);
        }
    }
}

#[cfg(test)]
impl Clock for ManualClock {
    fn now(&self) -> OffsetDateTime {
        self.now
            .lock()
            .map(|now| *now)
            .unwrap_or_else(|poisoned| *poisoned.into_inner())
    }

    fn sleep_until(&self, until: OffsetDateTime, stop: &AtomicBool) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut now) = self.now.lock() else {
            return;
        };
        if until > *now {
            *now = until;
        }
    }

    fn pause(&self, _at_most: StdDuration, _stop: &AtomicBool) {
        // A real pause, so a worker waiting for a peer's run does not spin.
        std::thread::sleep(StdDuration::from_millis(2));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use time::Month;

    use super::*;

    pub(crate) fn at(hour: u8, minute: u8) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(27)
            .unwrap()
            .replace_time(time::Time::from_hms(hour, minute, 0).unwrap())
    }

    #[test]
    fn the_wall_clock_reads_the_local_offset() {
        let now = local_now();
        let utc = OffsetDateTime::now_utc();
        // The two readings are a moment apart; the offset itself is whole minutes.
        assert!((now - utc).whole_seconds().abs() < 5 + 36 * 60 * 60 - 24 * 60 * 60);
        assert_eq!(now.offset().whole_seconds() % 60, 0);
    }

    #[test]
    fn a_manual_clock_jumps_to_the_time_waited_for() {
        let clock = ManualClock::new(at(23, 0));
        let stop = AtomicBool::new(false);
        let tomorrow_one = at(1, 0) + Duration::days(1);
        clock.sleep_until(tomorrow_one, &stop);
        assert_eq!(clock.now(), tomorrow_one);
        // Waiting for a time already past moves nothing.
        clock.sleep_until(at(0, 30), &stop);
        assert_eq!(clock.now(), tomorrow_one);
        clock.advance(Duration::minutes(90));
        assert_eq!(clock.now().hour(), 2);
        assert_eq!(clock.now().minute(), 30);
        stop.store(true, Ordering::Relaxed);
        clock.sleep_until(at(9, 0) + Duration::days(1), &stop);
        assert_eq!(clock.now().hour(), 2);
    }

    #[test]
    fn a_wall_clock_wait_ends_at_once_when_stopped() {
        let clock = SystemClock::new();
        let stop = AtomicBool::new(true);
        let start = std::time::Instant::now();
        clock.sleep_until(local_now() + Duration::hours(3), &stop);
        assert!(start.elapsed() < StdDuration::from_millis(100));
    }
}
