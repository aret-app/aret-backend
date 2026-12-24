//! The forecast cache: Open-Meteo forecasts per cell ([`crate::forecast::Cell`]), fetched only
//! for the cells hikers' requests need and kept in memory and on disk (`WEATHER_DATA_DIR`).
//!
//! - **On demand:** a request fetches only its missing or outdated cells, all in one Open-Meteo
//!   request (split into [`BATCH`]es of 100 cells, and over minutes when the per-minute cap says
//!   so). Requests for a cell already being fetched wait for that fetch (single flight).
//! - **Fresh for [`FRESH`] (3 hours):** Open-Meteo's models for Italy update every 1 to 6 hours
//!   (ICON-D2 and ICON-EU every 3), and a new run changes every future hour, so a cell is fetched
//!   again whole. Every day of a cell comes in the same call, so a longer life for the later days
//!   would save nothing: any request that includes today needs the 3-hour cell anyway.
//! - **Hot cells** (asked for in the last [`HOT`], 48 hours) are refreshed in the background
//!   shortly before they expire, so hikers rarely wait; the refresh may use only 70 % of the daily
//!   cap ([`crate::budget`]), hottest cells (most recently asked) first. Cold cells are dropped from
//!   memory and disk, and every cell drops the hours already past.
//! - **When a limit is reached** or Open-Meteo fails: no request; the cells kept are served, older
//!   than [`FRESH`] counts as stale; with none, the answer says the forecast is unavailable.
//! - **Per user:** the new cells a hiker's requests make us fetch count against their own daily
//!   cap ([`crate::budget`]); cells read from the cache and the background refresh never do.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use tokio::sync::watch;

use crate::budget::{Calls, Purpose, Refusal, Usage};
use crate::forecast::{BATCH, Cell, CellForecast, ForecastError, ForecastSource};
use crate::region::Region;
use crate::store::Store;

/// How long a cell's forecast counts as current: about one model update.
pub const FRESH: time::Duration = time::Duration::hours(3);
/// A cell asked for within this long is hot: kept and refreshed in the background.
pub const HOT: time::Duration = time::Duration::hours(48);
/// How often the background refresh runs.
pub const TICK: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// The refresh fetches a hot cell this long before it expires (one tick, so it never lapses).
const EARLY: time::Duration = time::Duration::minutes(10);
/// No request for this long after Open-Meteo failed (or answered 429 without `Retry-After`).
const PAUSE_AFTER_FAILURE: time::Duration = time::Duration::minutes(1);

/// Why a cell has no forecast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// Our caps on Open-Meteo calls are reached.
    Budget,
    /// Open-Meteo failed or asked us to wait.
    Provider,
}

/// Where forecasts come from.
#[derive(Debug)]
pub enum Source {
    /// Open-Meteo.
    OpenMeteo(ForecastSource),
    /// Made-up weather over the region ([`crate::demo`]): free, never saved.
    Demo(Region),
}

/// The forecasts of the cells a request needs.
#[derive(Debug, Clone, Default)]
pub struct Forecasts {
    /// The cells that have a forecast, current or not.
    pub cells: HashMap<Cell, Arc<CellForecast>>,
    /// Why some cells asked for have none.
    pub missing: Option<Unavailable>,
}

impl Forecasts {
    /// The forecast of the cell holding `lon`, `lat`, if fetched.
    pub fn at_place(&self, lon: f64, lat: f64) -> Option<&CellForecast> {
        self.cells.get(&Cell::containing(lon, lat)).map(Arc::as_ref)
    }
}

/// Whether `forecast` is older than [`FRESH`] at `now`.
pub fn is_stale(forecast: &CellForecast, now: OffsetDateTime) -> bool {
    now - forecast.fetched_at > FRESH
}

/// The outcome of a fetch, for the requests waiting on it.
type Done = watch::Receiver<Option<Result<(), Unavailable>>>;

#[derive(Debug, Default)]
struct State {
    cells: HashMap<Cell, Arc<CellForecast>>,
    /// When each cell was last asked for (unix seconds).
    asked: HashMap<Cell, i64>,
    /// The cells being fetched.
    inflight: HashMap<Cell, Done>,
}

/// The forecast cells, with the calls ledger.
#[derive(Debug)]
pub struct ForecastCache {
    source: Source,
    calls: tokio::sync::Mutex<Calls>,
    store: Option<Store>,
    state: Mutex<State>,
}

impl ForecastCache {
    /// Empty; fetches from `source`, spends from `calls`, keeps cells in `store` if given.
    pub fn new(source: Source, calls: Calls, store: Option<Store>) -> Self {
        Self {
            source,
            calls: tokio::sync::Mutex::new(calls),
            store,
            state: Mutex::default(),
        }
    }

    /// Made-up weather over `region`, nothing fetched or saved.
    pub fn demo(region: Region) -> Self {
        let budget = crate::budget::CallBudget::new(
            crate::budget::DEFAULT_DAILY_CALLS,
            &crate::budget::Ledger::default(),
        );
        Self::new(Source::Demo(region), Calls::new(budget, None), None)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("forecast cache lock poisoned")
    }

    /// Reads the cells and the asked times saved before a restart.
    pub async fn load(&self) {
        let Some(store) = &self.store else { return };
        let now = OffsetDateTime::now_utc();
        let cells = store.load_cells().await;
        let asked = store.load_asked().await;
        let mut state = self.state();
        for mut forecast in cells {
            forecast.drop_past(now);
            state.cells.insert(forecast.cell, Arc::new(forecast));
        }
        state.asked.extend(asked);
        tracing::info!(
            cells = state.cells.len(),
            hot = state.asked.len(),
            "saved forecast cells reused"
        );
    }

    /// Keeps `forecast` (tests, and every fetch).
    pub fn insert(&self, mut forecast: CellForecast) {
        forecast.drop_past(OffsetDateTime::now_utc());
        self.state().cells.insert(forecast.cell, Arc::new(forecast));
    }

    /// The forecasts of `cells` for a request at `now` by `user` (None: not charged to anyone):
    /// kept ones if current, the others fetched in one go (or awaited, when already being
    /// fetched). New cells count against the user's daily cap ([`crate::budget`]); beyond it, and
    /// whatever can't be fetched, is served as kept, however old, or reported missing.
    pub async fn get(
        self: &Arc<Self>,
        cells: &[Cell],
        now: OffsetDateTime,
        user: Option<&str>,
    ) -> Forecasts {
        let wanted: BTreeSet<Cell> = cells.iter().copied().collect();
        let mut waits: Vec<Done> = Vec::new();
        let mut need: Vec<Cell> = Vec::new();
        {
            let mut state = self.state();
            for &cell in &wanted {
                if state
                    .cells
                    .get(&cell)
                    .is_some_and(|forecast| !is_stale(forecast, now))
                {
                    state.asked.insert(cell, now.unix_timestamp());
                    continue;
                }
                match in_flight(&state, cell) {
                    Some(done) => {
                        state.asked.insert(cell, now.unix_timestamp());
                        waits.push(done);
                    }
                    None => need.push(cell),
                }
            }
        }
        // The user pays for the new cells only, as many as their cap allows
        let allowed = match user {
            Some(user) if !need.is_empty() && !matches!(self.source, Source::Demo(_)) => {
                self.calls
                    .lock()
                    .await
                    .charge_user(user, need.len() as u32)
                    .await as usize
            }
            _ => need.len(),
        };
        let mut reason = (allowed < need.len()).then_some(Unavailable::Budget);
        let (sender, receiver) = watch::channel(None);
        let mut fetch: Vec<Cell> = Vec::new();
        let mut unused = 0;
        {
            let mut state = self.state();
            // Only cells within the user's cap turn hot: the refresh must not fetch the others
            for &cell in need.iter().take(allowed) {
                state.asked.insert(cell, now.unix_timestamp());
                // Someone else started it meanwhile: wait for theirs
                if let Some(done) = in_flight(&state, cell) {
                    waits.push(done);
                    unused += 1;
                    continue;
                }
                fetch.push(cell);
                state.inflight.insert(cell, receiver.clone());
            }
        }
        if let Some(user) = user
            && unused > 0
        {
            self.calls.lock().await.refund_user(user, unused).await;
        }
        if !fetch.is_empty() {
            self.spawn_fetch(fetch, Purpose::Hiker, user.map(str::to_owned), sender);
            waits.push(receiver);
        }
        for mut done in waits {
            if let Err(why) = wait(&mut done).await {
                reason.get_or_insert(why);
            }
        }
        let state = self.state();
        let found: HashMap<Cell, Arc<CellForecast>> = wanted
            .iter()
            .filter_map(|cell| Some((*cell, Arc::clone(state.cells.get(cell)?))))
            .collect();
        Forecasts {
            missing: (found.len() < wanted.len()).then(|| reason.unwrap_or(Unavailable::Provider)),
            cells: found,
        }
    }

    /// Fetches `cells` in a task of its own, so a request that goes away never leaves the others
    /// waiting; `done` tells them the outcome once the cells are kept. Cells never sent are given
    /// back to `user`.
    fn spawn_fetch(
        self: &Arc<Self>,
        cells: Vec<Cell>,
        purpose: Purpose,
        user: Option<String>,
        done: watch::Sender<Option<Result<(), Unavailable>>>,
    ) {
        let cache = Arc::clone(self);
        tokio::spawn(async move {
            let (result, unsent) = cache.fetch(&cells, purpose).await;
            if let Some(user) = &user
                && unsent > 0
            {
                cache
                    .calls
                    .lock()
                    .await
                    .refund_user(user, unsent as u32)
                    .await;
            }
            {
                let mut state = cache.state();
                for cell in &cells {
                    state.inflight.remove(cell);
                }
            }
            done.send_replace(Some(result));
        });
    }

    /// Fetches `cells`; returns the outcome and how many cells were never sent.
    async fn fetch(&self, cells: &[Cell], purpose: Purpose) -> (Result<(), Unavailable>, usize) {
        let source = match &self.source {
            Source::OpenMeteo(source) => source,
            Source::Demo(region) => {
                let now = OffsetDateTime::now_utc();
                for &cell in cells {
                    self.insert(crate::demo::cell_forecast(region, cell, now));
                }
                return (Ok(()), 0);
            }
        };
        for (index, batch) in cells.chunks(BATCH).enumerate() {
            let unsent = cells.len() - index * BATCH;
            let spent = self
                .calls
                .lock()
                .await
                .spend(batch.len() as u32, purpose)
                .await;
            if let Err(refusal) = spent {
                tracing::warn!(%refusal, cells = batch.len(), ?purpose, "forecast fetch not sent");
                let why = match refusal {
                    Refusal::Paused(_) => Unavailable::Provider,
                    Refusal::Day | Refusal::Hour | Refusal::Minute(_) => Unavailable::Budget,
                };
                return (Err(why), unsent);
            }
            match source.fetch(batch).await {
                Ok(forecasts) => {
                    for forecast in forecasts {
                        if let Some(store) = &self.store
                            && let Err(error) = store.save_cell(&forecast).await
                        {
                            tracing::warn!(%error, "could not save a forecast cell");
                        }
                        self.insert(forecast);
                    }
                }
                Err(error) => {
                    let pause = match &error {
                        ForecastError::RateLimited(Some(asked)) => {
                            time::Duration::try_from(*asked).unwrap_or(time::Duration::DAY)
                        }
                        _ => PAUSE_AFTER_FAILURE,
                    };
                    tracing::warn!(%error, pause_s = pause.whole_seconds(), "forecast fetch failed");
                    self.calls
                        .lock()
                        .await
                        .pause_until(OffsetDateTime::now_utc() + pause)
                        .await;
                    return (Err(Unavailable::Provider), unsent - batch.len());
                }
            }
        }
        (Ok(()), 0)
    }

    /// One pass of the background refresh at `now`: drops cold cells and past hours, then fetches
    /// the hot cells about to expire, hottest first, as many as the refresh's share of the budget
    /// allows. Returns how many cells it fetched.
    pub async fn refresh_hot(self: &Arc<Self>, now: OffsetDateTime) -> usize {
        let cutoff = (now - HOT).unix_timestamp();
        let (due, cold, asked) = {
            let mut guard = self.state();
            let state = &mut *guard;
            state.asked.retain(|_, at| *at > cutoff);
            let cold: Vec<Cell> = state
                .cells
                .keys()
                .filter(|cell| !state.asked.contains_key(cell))
                .copied()
                .collect();
            for cell in &cold {
                state.cells.remove(cell);
            }
            for forecast in state.cells.values_mut() {
                if forecast
                    .times
                    .first()
                    .is_some_and(|&end| end < now.unix_timestamp())
                {
                    let mut current = CellForecast::clone(forecast);
                    current.drop_past(now);
                    *forecast = Arc::new(current);
                }
            }
            let mut due: Vec<(i64, Cell)> = state
                .asked
                .iter()
                .filter(|(cell, _)| {
                    !state
                        .inflight
                        .get(cell)
                        .is_some_and(|done| done.has_changed().is_ok())
                })
                .filter(|(cell, _)| {
                    state
                        .cells
                        .get(cell)
                        .is_none_or(|forecast| now - forecast.fetched_at >= FRESH - EARLY)
                })
                .map(|(&cell, &at)| (at, cell))
                .collect();
            // Hottest (most recently asked) first
            due.sort_by(|a, b| b.cmp(a));
            let asked: Vec<(Cell, i64)> = state.asked.iter().map(|(&c, &at)| (c, at)).collect();
            (due, cold, asked)
        };
        if let Some(store) = &self.store {
            for &cell in &cold {
                if let Err(error) = store.remove_cell(cell).await {
                    tracing::warn!(%error, "could not delete a cold forecast cell");
                }
            }
            if let Err(error) = store.save_asked(&asked).await {
                tracing::warn!(%error, "could not save the hot forecast cells");
            }
        }
        let room = self.calls.lock().await.room(Purpose::Refresh) as usize;
        if due.len() > room {
            tracing::warn!(
                due = due.len(),
                refreshed = room,
                "forecast budget short: refreshing only the hottest cells"
            );
        }
        let (sender, receiver) = watch::channel(None);
        let mut fetch = Vec::new();
        {
            let mut state = self.state();
            for (_, cell) in due.into_iter().take(room) {
                if state
                    .inflight
                    .get(&cell)
                    .is_some_and(|done| done.has_changed().is_ok())
                {
                    continue;
                }
                state.inflight.insert(cell, receiver.clone());
                fetch.push(cell);
            }
        }
        let count = fetch.len();
        if count > 0 {
            self.spawn_fetch(fetch, Purpose::Refresh, None, sender);
            if let Err(why) = wait(&mut receiver.clone()).await {
                tracing::warn!(?why, "forecast refresh stopped");
            }
        }
        if !cold.is_empty() || count > 0 {
            tracing::info!(
                dropped = cold.len(),
                refreshed = count,
                "forecast cells refreshed"
            );
        }
        count
    }

    /// Refreshes hot cells every [`TICK`], forever.
    pub async fn run_refresh(self: Arc<Self>) {
        loop {
            self.refresh_hot(OffsetDateTime::now_utc()).await;
            let usage = self.usage().await;
            tracing::info!(?usage, "forecast cache");
            tokio::time::sleep(TICK).await;
        }
    }

    /// Open-Meteo calls spent and the limits, with the cells kept and hot.
    pub async fn usage(&self) -> CacheUsage {
        let calls = self.calls.lock().await.usage();
        let state = self.state();
        CacheUsage {
            calls,
            cells: state.cells.len(),
            hot: state.asked.len(),
        }
    }
}

/// The calls and the cache's size, for logs and `GET /v1/forecast/usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct CacheUsage {
    /// Open-Meteo calls spent and the limits.
    pub calls: Usage,
    /// Cells kept.
    pub cells: usize,
    /// Cells asked for in the last 48 hours.
    pub hot: usize,
}

/// The fetch under way for `cell`, if any (one whose task died doesn't count).
fn in_flight(state: &State, cell: Cell) -> Option<Done> {
    state
        .inflight
        .get(&cell)
        .filter(|done| done.has_changed().is_ok())
        .cloned()
}

/// Waits for a fetch's outcome; a fetch that died counts as Open-Meteo failing.
async fn wait(done: &mut Done) -> Result<(), Unavailable> {
    loop {
        if let Some(result) = *done.borrow_and_update() {
            return result;
        }
        if done.changed().await.is_err() {
            return (*done.borrow()).unwrap_or(Err(Unavailable::Provider));
        }
    }
}
