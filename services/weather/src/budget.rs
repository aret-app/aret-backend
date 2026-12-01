//! A hard cap on calls to Open-Meteo over any 24 hours, so no bug, outage or restart loop can take
//! us past its free tier (10,000 a day). Calls are counted **before** they are sent and the record
//! is kept on disk ([`crate::store`]), so a crashing service still remembers what it spent.

use std::collections::VecDeque;

use time::OffsetDateTime;

/// Environment variable: most Open-Meteo calls in any 24 hours.
pub const DAILY_CALLS_ENV: &str = "WEATHER_FORECAST_DAILY_CALLS";
/// Default cap: well under the free tier's 10,000, leaving room for other copies of the stack
/// (a developer's) behind the same address.
pub const DEFAULT_DAILY_CALLS: u32 = 4_000;
/// The window, seconds.
const DAY: i64 = 24 * 60 * 60;

/// Calls spent over the last 24 hours, against a cap.
#[derive(Debug, Clone, PartialEq)]
pub struct CallBudget {
    limit: u32,
    /// `(unix seconds, calls)`, oldest first.
    spent: VecDeque<(i64, u32)>,
}

impl CallBudget {
    /// A budget of `limit` calls a day, with what was already spent (e.g. read from disk).
    pub fn new(limit: u32, spent: &[(i64, u32)]) -> Self {
        let mut spent: Vec<(i64, u32)> = spent.to_vec();
        spent.sort_by_key(|entry| entry.0);
        Self {
            limit,
            spent: spent.into(),
        }
    }

    /// The cap.
    pub fn limit(&self) -> u32 {
        self.limit
    }

    fn forget_before(&mut self, now: OffsetDateTime) {
        let cutoff = now.unix_timestamp() - DAY;
        while self.spent.front().is_some_and(|&(at, _)| at <= cutoff) {
            self.spent.pop_front();
        }
    }

    /// Calls spent in the 24 hours before `now`.
    pub fn used(&mut self, now: OffsetDateTime) -> u32 {
        self.forget_before(now);
        self.spent.iter().map(|&(_, calls)| calls).sum()
    }

    /// Whether `calls` more fit under the cap at `now`.
    pub fn allows(&mut self, now: OffsetDateTime, calls: u32) -> bool {
        self.used(now) + calls <= self.limit
    }

    /// Records `calls` spent at `now`.
    pub fn spend(&mut self, now: OffsetDateTime, calls: u32) {
        self.spent.push_back((now.unix_timestamp(), calls));
    }

    /// When `calls` will fit again (`now` if they already do; never, if more than the cap).
    pub fn room_at(&mut self, now: OffsetDateTime, calls: u32) -> Option<OffsetDateTime> {
        if calls > self.limit {
            return None;
        }
        let mut used = self.used(now);
        if used + calls <= self.limit {
            return Some(now);
        }
        for &(at, spent) in &self.spent {
            used -= spent;
            if used + calls <= self.limit {
                return OffsetDateTime::from_unix_timestamp(at + DAY + 1).ok();
            }
        }
        Some(now)
    }

    /// The record, for saving.
    pub fn spent(&self) -> Vec<(i64, u32)> {
        self.spent.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    #[test]
    fn caps_calls_over_any_24_hours() {
        let start = datetime!(2026-12-01 00:00 UTC);
        let mut budget = CallBudget::new(1000, &[]);
        for hour in 0..3 {
            let at = start + time::Duration::hours(hour * 3);
            assert!(budget.allows(at, 300));
            budget.spend(at, 300);
        }
        let later = start + time::Duration::hours(9);
        assert_eq!(budget.used(later), 900);
        assert!(!budget.allows(later, 300), "1,200 would pass the cap");
        // Room again when the first 300 drop out of the window
        assert_eq!(
            budget.room_at(later, 300),
            Some(start + time::Duration::days(1) + time::Duration::seconds(1))
        );
        assert_eq!(budget.room_at(later, 100), Some(later));
        assert_eq!(budget.room_at(later, 1001), None);
        assert_eq!(budget.used(start + time::Duration::hours(30)), 0);
    }

    #[test]
    fn remembers_what_was_spent_before_a_restart() {
        let now = datetime!(2026-12-01 12:00 UTC);
        let saved = [
            (now.unix_timestamp() - 600, 299),
            (now.unix_timestamp() - 300, 299),
        ];
        let mut budget = CallBudget::new(600, &saved);
        assert_eq!(budget.used(now), 598);
        assert!(!budget.allows(now, 299));
        assert_eq!(budget.spent(), saved.to_vec());
    }
}
