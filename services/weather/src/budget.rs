//! Hard bounds on calls to Open-Meteo, so no bug, outage, restart loop or crowd of hikers can take us
//! past its free plan (600 calls a minute, 5,000 an hour, 10,000 a day). Calls are Open-Meteo's
//! weighted calls: one per location with our 10 variables and 6 days ([`crate::forecast`]).
//!
//! Three sliding windows (a minute, an hour, 24 hours) are counted **before** a request is sent and
//! the record is saved to disk first ([`Calls`], [`crate::store`]), so a crashing service still
//! remembers what it spent. A 429 from Open-Meteo pauses every request until its `Retry-After`,
//! also kept on disk. The background refresh of hot cells may use only [`REFRESH_SHARE_PCT`] of the
//! day, so hikers' own requests always have room.
//!
//! **Per user**, the new cells a user's requests make us fetch are counted too, at most
//! [`DEFAULT_USER_DAILY_CELLS`] in any 24 hours (`WEATHER_USER_DAILY_CELLS`), so one account can't
//! use up everyone's budget. Cells read from the cache, and the background refresh, are never
//! charged. Only the user's id, the counts and their times are kept, and a user idle for 24 hours
//! is forgotten.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::store::Store;

/// Environment variable: most Open-Meteo calls in any 24 hours (at most [`MAX_DAILY_CALLS`]).
pub const DAILY_CALLS_ENV: &str = "WEATHER_FORECAST_DAILY_CALLS";
/// Default daily cap, under the free 10,000.
pub const DEFAULT_DAILY_CALLS: u32 = 9_000;
/// Open-Meteo's free daily limit: a higher setting is lowered to it.
pub const MAX_DAILY_CALLS: u32 = 10_000;
/// Most calls in any hour (the free plan allows 5,000).
pub const HOURLY_CALLS: u32 = 4_500;
/// Most calls in any minute (the free plan allows 600).
pub const MINUTE_CALLS: u32 = 500;
/// Share of the daily cap the background refresh may use, percent: the rest is kept for hikers.
pub const REFRESH_SHARE_PCT: u32 = 70;
/// Environment variable: most new cells one user's requests may fetch in any 24 hours.
pub const USER_DAILY_CELLS_ENV: &str = "WEATHER_USER_DAILY_CELLS";
/// Default per-user cap: some 60 new routes a day.
pub const DEFAULT_USER_DAILY_CELLS: u32 = 300;
const DAY: i64 = 24 * 60 * 60;
const HOUR: i64 = 60 * 60;
const MINUTE: i64 = 60;

/// Who asks for calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// A hiker's request is waiting.
    Hiker,
    /// The background refresh of hot cells: only within [`REFRESH_SHARE_PCT`] of the day.
    Refresh,
}

/// Why calls can't be spent now.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Open-Meteo asked us to wait (429) until this time (unix seconds).
    #[error("Open-Meteo asked to wait until {0}")]
    Paused(i64),
    /// The 24-hour cap (or the refresh's share of it) is reached.
    #[error("daily cap reached")]
    Day,
    /// The hourly cap is reached.
    #[error("hourly cap reached")]
    Hour,
    /// The per-minute cap is reached: room again at this time (unix seconds).
    #[error("per-minute cap reached")]
    Minute(i64),
}

/// What is kept on disk: calls spent in the last 24 hours and Open-Meteo's pause.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Ledger {
    /// `(unix seconds, calls)`, oldest first.
    pub spent: Vec<(i64, u32)>,
    /// No request before this time (unix seconds), after a 429.
    pub paused_until: Option<i64>,
    /// Per user id: `(unix seconds, cells)` the user made us fetch in the last 24 hours.
    #[serde(default)]
    pub users: BTreeMap<String, Vec<(i64, u32)>>,
}

/// Calls spent and the limits, for logs and `GET /v1/forecast/usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct Usage {
    /// Calls in the last 24 hours.
    pub day: u32,
    /// The 24-hour cap.
    pub day_limit: u32,
    /// The part of the 24-hour cap the background refresh may use.
    pub refresh_limit: u32,
    /// Calls in the last hour.
    pub hour: u32,
    /// The hourly cap.
    pub hour_limit: u32,
    /// Calls in the last minute.
    pub minute: u32,
    /// The per-minute cap.
    pub minute_limit: u32,
    /// Open-Meteo asked us to wait until then (unix seconds).
    pub paused_until: Option<i64>,
    /// Users who made us fetch cells in the last 24 hours.
    pub users: usize,
    /// New cells one user may make us fetch in any 24 hours.
    pub user_limit: u32,
}

/// Calls spent over the last 24 hours, against the three caps, and the cells each user made us
/// fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct CallBudget {
    daily: u32,
    spent: VecDeque<(i64, u32)>,
    paused_until: Option<i64>,
    user_daily: u32,
    users: HashMap<String, VecDeque<(i64, u32)>>,
}

impl CallBudget {
    /// A budget of `daily` calls a day (at most [`MAX_DAILY_CALLS`]), with what was already spent
    /// (e.g. read from disk).
    pub fn new(daily: u32, saved: &Ledger) -> Self {
        let mut spent = saved.spent.clone();
        spent.sort_by_key(|entry| entry.0);
        Self {
            daily: daily.min(MAX_DAILY_CALLS),
            spent: spent.into(),
            paused_until: saved.paused_until,
            user_daily: DEFAULT_USER_DAILY_CELLS,
            users: saved
                .users
                .iter()
                .map(|(user, spent)| (user.clone(), spent.iter().copied().collect()))
                .collect(),
        }
    }

    /// The same, with at most `cells` new cells per user in any 24 hours.
    pub fn with_user_limit(mut self, cells: u32) -> Self {
        self.user_daily = cells;
        self
    }

    /// Forgets what users spent more than 24 hours before `now`, and users with nothing left.
    fn forget_idle_users(&mut self, now: i64) {
        self.users.retain(|_, spent| {
            while spent.front().is_some_and(|&(at, _)| at <= now - DAY) {
                spent.pop_front();
            }
            !spent.is_empty()
        });
    }

    /// Charges `user` for up to `cells` new cells at `now`: as many as their 24-hour cap still
    /// allows, which it returns.
    pub fn charge_user(&mut self, user: &str, cells: u32, now: OffsetDateTime) -> u32 {
        let now = now.unix_timestamp();
        self.forget_idle_users(now);
        let used: u32 = self
            .users
            .get(user)
            .map_or(0, |spent| spent.iter().map(|&(_, n)| n).sum());
        let allowed = cells.min(self.user_daily.saturating_sub(used));
        if allowed > 0 {
            self.users
                .entry(user.to_owned())
                .or_default()
                .push_back((now, allowed));
        }
        allowed
    }

    /// Gives `user` back `cells` charged but never fetched (no request was sent).
    pub fn refund_user(&mut self, user: &str, mut cells: u32) {
        let Some(spent) = self.users.get_mut(user) else {
            return;
        };
        while cells > 0
            && let Some(last) = spent.back_mut()
        {
            let back = last.1.min(cells);
            last.1 -= back;
            cells -= back;
            if last.1 == 0 {
                spent.pop_back();
            }
        }
        if spent.is_empty() {
            self.users.remove(user);
        }
    }

    /// The daily cap.
    pub fn limit(&self) -> u32 {
        self.daily
    }

    fn used_within(&mut self, now: i64, window: i64) -> u32 {
        while self.spent.front().is_some_and(|&(at, _)| at <= now - DAY) {
            self.spent.pop_front();
        }
        self.spent
            .iter()
            .filter(|&&(at, _)| at > now - window)
            .map(|&(_, calls)| calls)
            .sum()
    }

    /// Calls spent and the limits at `now`.
    pub fn usage(&mut self, now: OffsetDateTime) -> Usage {
        let now = now.unix_timestamp();
        Usage {
            day: self.used_within(now, DAY),
            day_limit: self.daily,
            refresh_limit: self.refresh_limit(),
            hour: self.used_within(now, HOUR),
            hour_limit: HOURLY_CALLS,
            minute: self.used_within(now, MINUTE),
            minute_limit: MINUTE_CALLS,
            paused_until: self.paused_until.filter(|&until| until > now),
            users: {
                self.forget_idle_users(now);
                self.users.len()
            },
            user_limit: self.user_daily,
        }
    }

    fn refresh_limit(&self) -> u32 {
        self.daily * REFRESH_SHARE_PCT / 100
    }

    /// How many more calls `purpose` may spend today and this hour (the minute only delays them).
    pub fn room(&mut self, now: OffsetDateTime, purpose: Purpose) -> u32 {
        let usage = self.usage(now);
        if usage.paused_until.is_some() {
            return 0;
        }
        let day = match purpose {
            Purpose::Hiker => self.daily,
            Purpose::Refresh => self.refresh_limit(),
        };
        day.saturating_sub(usage.day)
            .min(HOURLY_CALLS.saturating_sub(usage.hour))
    }

    /// Whether `calls` more fit under every cap at `now`.
    pub fn check(
        &mut self,
        now: OffsetDateTime,
        calls: u32,
        purpose: Purpose,
    ) -> Result<(), Refusal> {
        let usage = self.usage(now);
        if let Some(until) = usage.paused_until {
            return Err(Refusal::Paused(until));
        }
        let day = match purpose {
            Purpose::Hiker => self.daily,
            Purpose::Refresh => self.refresh_limit(),
        };
        if usage.day + calls > day {
            return Err(Refusal::Day);
        }
        if usage.hour + calls > HOURLY_CALLS {
            return Err(Refusal::Hour);
        }
        if usage.minute + calls > MINUTE_CALLS {
            // Room once enough of the last minute's calls are older than a minute
            let now = now.unix_timestamp();
            let mut used = usage.minute;
            for &(at, spent) in self.spent.iter().filter(|&&(at, _)| at > now - MINUTE) {
                used -= spent;
                if used + calls <= MINUTE_CALLS {
                    return Err(Refusal::Minute(at + MINUTE));
                }
            }
            return Err(Refusal::Minute(now + MINUTE));
        }
        Ok(())
    }

    /// Records `calls` spent at `now`.
    pub fn spend(&mut self, now: OffsetDateTime, calls: u32) {
        self.spent.push_back((now.unix_timestamp(), calls));
    }

    /// No call before `until` (Open-Meteo's `Retry-After`).
    pub fn pause_until(&mut self, until: OffsetDateTime) {
        let until = until.unix_timestamp();
        self.paused_until = Some(self.paused_until.map_or(until, |old| old.max(until)));
    }

    /// The record, for saving.
    pub fn ledger(&self) -> Ledger {
        Ledger {
            spent: self.spent.iter().copied().collect(),
            paused_until: self.paused_until,
            users: self
                .users
                .iter()
                .map(|(user, spent)| (user.clone(), spent.iter().copied().collect()))
                .collect(),
        }
    }
}

/// The calls ledger: the caps, saved to disk before every call is sent.
#[derive(Debug)]
pub struct Calls {
    budget: CallBudget,
    store: Option<Store>,
}

impl Calls {
    /// A ledger over `budget`, saved in `store` if given.
    pub fn new(budget: CallBudget, store: Option<Store>) -> Self {
        Self { budget, store }
    }

    /// Calls spent and the limits now.
    pub fn usage(&mut self) -> Usage {
        self.budget.usage(OffsetDateTime::now_utc())
    }

    /// How many calls `purpose` may still spend today and this hour.
    pub fn room(&mut self, purpose: Purpose) -> u32 {
        self.budget.room(OffsetDateTime::now_utc(), purpose)
    }

    /// Records `calls` about to be sent, on disk first. Waits for the per-minute cap (so a large
    /// fetch spreads over minutes); refuses at once when the day, the hour or a pause doesn't allow.
    pub async fn spend(&mut self, calls: u32, purpose: Purpose) -> Result<(), Refusal> {
        loop {
            let now = OffsetDateTime::now_utc();
            match self.budget.check(now, calls, purpose) {
                Ok(()) => break,
                Err(Refusal::Minute(at)) => {
                    let wait = (at - now.unix_timestamp()).max(1);
                    tracing::info!(
                        wait_s = wait,
                        "forecast calls: waiting for the per-minute cap"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(wait.unsigned_abs())).await;
                }
                Err(refusal) => return Err(refusal),
            }
        }
        let now = OffsetDateTime::now_utc();
        self.budget.spend(now, calls);
        self.save().await;
        let usage = self.budget.usage(now);
        tracing::info!(
            calls,
            day = usage.day,
            hour = usage.hour,
            minute = usage.minute,
            day_limit = usage.day_limit,
            "Open-Meteo calls"
        );
        Ok(())
    }

    /// Charges `user` for up to `cells` new cells now, on disk too; returns how many fit.
    pub async fn charge_user(&mut self, user: &str, cells: u32) -> u32 {
        let allowed = self
            .budget
            .charge_user(user, cells, OffsetDateTime::now_utc());
        if allowed < cells {
            tracing::warn!(cells, allowed, "a user's daily forecast cells are used up");
        }
        if allowed > 0 {
            self.save().await;
        }
        allowed
    }

    /// Gives `user` back `cells` that were never fetched, on disk too.
    pub async fn refund_user(&mut self, user: &str, cells: u32) {
        self.budget.refund_user(user, cells);
        self.save().await;
    }

    /// Pauses every call until `until`, on disk too.
    pub async fn pause_until(&mut self, until: OffsetDateTime) {
        self.budget.pause_until(until);
        self.save().await;
    }

    async fn save(&self) {
        if let Some(store) = &self.store
            && let Err(error) = store.save_calls(&self.budget.ledger()).await
        {
            tracing::warn!(%error, "could not save the forecast call record");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    #[test]
    fn caps_calls_over_any_24_hours() {
        let start = datetime!(2026-12-01 00:00 UTC);
        let mut budget = CallBudget::new(1000, &Ledger::default());
        for hour in 0..3 {
            let at = start + time::Duration::hours(hour * 3);
            assert_eq!(budget.check(at, 300, Purpose::Hiker), Ok(()));
            budget.spend(at, 300);
        }
        let later = start + time::Duration::hours(9);
        assert_eq!(budget.usage(later).day, 900);
        assert_eq!(budget.check(later, 101, Purpose::Hiker), Err(Refusal::Day));
        assert_eq!(budget.check(later, 100, Purpose::Hiker), Ok(()));
        // The refresh stops at 70 % of the day: 700 of 1,000
        assert_eq!(budget.check(later, 1, Purpose::Refresh), Err(Refusal::Day));
        assert_eq!(budget.room(later, Purpose::Refresh), 0);
        assert_eq!(budget.room(later, Purpose::Hiker), 100);
        assert_eq!(budget.usage(start + time::Duration::hours(30)).day, 0);
        // Never above Open-Meteo's free 10,000
        assert_eq!(CallBudget::new(50_000, &Ledger::default()).limit(), 10_000);
    }

    #[test]
    fn caps_each_hour_and_minute() {
        let start = datetime!(2026-12-01 10:00 UTC);
        let mut budget = CallBudget::new(MAX_DAILY_CALLS, &Ledger::default());
        // 500 a minute: the 501st waits for the minute to pass
        budget.spend(start, 400);
        budget.spend(start + time::Duration::seconds(20), 100);
        assert_eq!(budget.check(start, 0, Purpose::Hiker), Ok(()));
        assert_eq!(
            budget.check(start + time::Duration::seconds(30), 1, Purpose::Hiker),
            Err(Refusal::Minute(start.unix_timestamp() + 60))
        );
        assert_eq!(
            budget.check(start + time::Duration::seconds(61), 300, Purpose::Hiker),
            Ok(())
        );
        // 4,500 an hour: 9 minutes of 500, then nothing until the first minute's calls are an hour old
        for minute in 1..9 {
            budget.spend(start + time::Duration::minutes(minute), 500);
        }
        let later = start + time::Duration::minutes(20);
        assert_eq!(budget.usage(later).hour, 4_500);
        assert_eq!(budget.check(later, 1, Purpose::Hiker), Err(Refusal::Hour));
        assert_eq!(budget.room(later, Purpose::Hiker), 0);
        assert_eq!(
            budget.check(start + time::Duration::minutes(61), 400, Purpose::Hiker),
            Ok(())
        );
    }

    #[test]
    fn a_429_pauses_everything() {
        let now = datetime!(2026-12-01 12:00 UTC);
        let mut budget = CallBudget::new(1000, &Ledger::default());
        budget.pause_until(now + time::Duration::minutes(2));
        let until = (now + time::Duration::minutes(2)).unix_timestamp();
        assert_eq!(
            budget.check(now, 1, Purpose::Hiker),
            Err(Refusal::Paused(until))
        );
        assert_eq!(budget.room(now, Purpose::Hiker), 0);
        assert_eq!(budget.usage(now).paused_until, Some(until));
        // A shorter pause never shortens a longer one
        budget.pause_until(now + time::Duration::minutes(1));
        assert_eq!(budget.ledger().paused_until, Some(until));
        let after = now + time::Duration::minutes(3);
        assert_eq!(budget.check(after, 1, Purpose::Hiker), Ok(()));
        assert_eq!(budget.usage(after).paused_until, None);
    }

    #[test]
    fn caps_the_cells_each_user_makes_us_fetch() {
        let now = datetime!(2026-12-01 12:00 UTC);
        let mut budget = CallBudget::new(1000, &Ledger::default()).with_user_limit(10);
        assert_eq!(budget.charge_user("a", 6, now), 6, "under the cap");
        assert_eq!(budget.charge_user("a", 6, now), 4, "up to the cap");
        assert_eq!(budget.charge_user("a", 1, now), 0, "over it");
        assert_eq!(budget.charge_user("b", 3, now), 3, "other users unaffected");
        budget.refund_user("a", 4);
        assert_eq!(
            budget.charge_user("a", 9, now),
            4,
            "cells never fetched are given back"
        );
        // A day later the cap is free again, and an idle user is forgotten
        let later = now + time::Duration::hours(24) + time::Duration::seconds(1);
        assert_eq!(budget.usage(now).users, 2);
        assert_eq!(budget.usage(later).users, 0);
        assert!(budget.ledger().users.is_empty());
        assert_eq!(budget.charge_user("a", 10, later), 10);
        // Saved and read back with the calls
        let restarted = CallBudget::new(1000, &budget.ledger()).with_user_limit(10);
        assert_eq!(restarted.ledger(), budget.ledger());
    }

    #[test]
    fn remembers_what_was_spent_before_a_restart() {
        let now = datetime!(2026-12-01 12:00 UTC);
        let saved = Ledger {
            spent: vec![
                (now.unix_timestamp() - 600, 299),
                (now.unix_timestamp() - 300, 299),
            ],
            paused_until: Some(now.unix_timestamp() + 60),
            users: BTreeMap::new(),
        };
        let mut budget = CallBudget::new(600, &saved);
        assert_eq!(budget.usage(now).day, 598);
        assert!(budget.check(now, 1, Purpose::Hiker).is_err());
        assert_eq!(budget.ledger(), saved);
    }
}
