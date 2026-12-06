//! Rain radar: Radar-DPC, the Protezione Civile's national mosaic (CC BY-SA), product SRI (surface
//! rainfall intensity, radar combined with rain gauges, every 5 minutes).
//!
//! Its public WMTS tile service serves only the latest picture, so weather-svc fetches the tiles
//! over the region every 5 minutes and keeps the last two hours itself: the app gets an animation,
//! and the Protezione Civile sees one fetch per tile per 5 minutes however many hikers look
//! (ADR-0018). Tiles are repainted in Aret's blue rain scale ([`crate::palette`]).
//!
//! Kept light for a public service: only zoom 7 is fetched (35 tiles for all of Italy; the radar
//! sees about 1 km, as much as a zoom-7 pixel), zooms 5 and 6 are made from it, and nothing is
//! fetched while nobody uses the radar ([`IN_USE`]): the first look after a pause wakes it.

use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;
use std::time::Duration;

use axum::body::Bytes;
use time::OffsetDateTime;

use crate::region::{Region, TileId};
use crate::store::Store;

/// Environment variable: the WMTS endpoint (KVP), for tests or a mirror.
pub const RADAR_ENV: &str = "RADAR_WMTS";
/// Radar-DPC's public WMTS endpoint (https://dpc-radar.readthedocs.io).
pub const DEFAULT_RADAR: &str = "https://radar-geowebcache.protezionecivile.it/service/wmts";
/// The layer fetched: surface rainfall intensity.
pub const LAYER: &str = "radar:sri";
/// Zooms served: zoom 7 is fetched (about 900 m per pixel here; the radar sees about 1 km), zooms 5
/// and 6 are made from it ([`crate::palette::halve_dpc`]), and the map scales tiles up beyond it.
pub const ZOOMS: std::ops::RangeInclusive<u8> = 5..=7;
/// After someone looks at the radar, frames are fetched this long; then fetching pauses until the
/// next look (the app asks for the frame list every 5 minutes while the radar is on).
pub const IN_USE: time::Duration = time::Duration::hours(1);
/// How long the first look after a pause waits for a fresh frame.
pub const WAKE_WAIT: Duration = Duration::from_secs(20);
/// One frame every 5 minutes, as the radar.
pub const STEP: Duration = Duration::from_secs(5 * 60);
/// Two hours of frames.
pub const FRAMES_KEPT: usize = 24;
/// A frame older than this is shown as outdated.
const STALE_AFTER: time::Duration = time::Duration::minutes(15);
/// Attempts per tile before giving the frame up.
const ATTEMPTS: u32 = 3;

/// Fetching a radar tile failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum RadarError {
    /// Network failure or an error status.
    #[error("radar tile {zoom}/{x}/{y}: {reason}")]
    Fetch {
        /// Zoom.
        zoom: u8,
        /// Column.
        x: u32,
        /// Row.
        y: u32,
        /// What went wrong.
        reason: String,
    },
}

/// One radar picture of the region.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// When it was fetched, on the 5-minute step.
    pub time: OffsetDateTime,
    /// Every tile of [`ZOOMS`] over the region.
    pub tiles: HashMap<TileId, Bytes>,
}

impl Frame {
    /// The frame's id in tile URLs: `YYYYMMDDhhmm` (UTC).
    pub fn id(&self) -> String {
        frame_id(self.time)
    }
}

/// The time of a frame id (`YYYYMMDDhhmm`, UTC).
pub fn parse_frame_id(id: &str) -> Option<OffsetDateTime> {
    if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = |range: std::ops::Range<usize>| id[range].parse::<u16>().ok();
    let month = time::Month::try_from(number(4..6)? as u8).ok()?;
    let date = time::Date::from_calendar_date(i32::from(number(0..4)?), month, number(6..8)? as u8)
        .ok()?;
    let clock = time::Time::from_hms(number(8..10)? as u8, number(10..12)? as u8, 0).ok()?;
    Some(time::PrimitiveDateTime::new(date, clock).assume_utc())
}

/// `YYYYMMDDhhmm` in UTC.
pub fn frame_id(time: OffsetDateTime) -> String {
    let time = time.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}{:02}{:02}{:02}{:02}",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute()
    )
}

/// The frames of the last two hours, oldest first, and when the radar was last looked at.
#[derive(Debug, Default)]
pub struct RadarCache {
    frames: RwLock<VecDeque<Frame>>,
    /// Unix time of the last look ([`Self::look`]); 0 before any.
    last_look: std::sync::atomic::AtomicI64,
    /// Wakes the update loop after a pause.
    wake: tokio::sync::Notify,
    /// Signals each frame fetched (or skipped), for a look waiting after a pause.
    fetched: tokio::sync::Notify,
    /// Whether an update loop runs ([`run_updates`]); without one (tests) a look never waits.
    updating: std::sync::atomic::AtomicBool,
}

impl RadarCache {
    /// Someone looks at the radar at `now`: fetching goes on for [`IN_USE`]. After a pause it wakes
    /// the update loop and waits (at most [`WAKE_WAIT`]) for the first fresh frame.
    pub async fn look(&self, now: OffsetDateTime) {
        use std::sync::atomic::Ordering;

        let before = self.last_look.swap(now.unix_timestamp(), Ordering::Relaxed);
        if now.unix_timestamp() - before <= IN_USE.whole_seconds()
            || !self.updating.load(Ordering::Relaxed)
        {
            return;
        }
        let fetched = self.fetched.notified();
        tokio::pin!(fetched);
        fetched.as_mut().enable();
        self.wake.notify_one();
        if tokio::time::timeout(WAKE_WAIT, fetched).await.is_err() {
            tracing::warn!("no radar frame within {WAKE_WAIT:?} of waking");
        }
    }

    /// Whether someone looked at the radar within [`IN_USE`] of `now`.
    pub fn in_use(&self, now: OffsetDateTime) -> bool {
        let last = self.last_look.load(std::sync::atomic::Ordering::Relaxed);
        now.unix_timestamp() - last <= IN_USE.whole_seconds()
    }

    /// Adds a frame, replacing one with the same time and dropping those more than two hours
    /// older than the newest ([`FRAMES_KEPT`] steps), also after a gap in the fetches.
    pub fn push(&self, frame: Frame) {
        let mut frames = self.frames.write().expect("radar lock poisoned");
        frames.retain(|old| old.time != frame.time);
        frames.push_back(frame);
        frames.make_contiguous().sort_by_key(|f| f.time);
        if let Some(newest) = frames.back().map(|f| f.time) {
            let oldest = newest - STEP * (FRAMES_KEPT as u32 - 1);
            frames.retain(|f| f.time >= oldest);
        }
    }

    /// Times of the frames, oldest first.
    pub fn times(&self) -> Vec<OffsetDateTime> {
        let frames = self.frames.read().expect("radar lock poisoned");
        frames.iter().map(|f| f.time).collect()
    }

    /// One tile of one frame: `None` when the frame is gone; `Some(None)` when the frame has no
    /// such tile (outside the region or the zooms).
    pub fn tile(&self, frame: &str, tile: TileId) -> Option<Option<Bytes>> {
        let frames = self.frames.read().expect("radar lock poisoned");
        let frame = frames.iter().find(|f| f.id() == frame)?;
        Some(frame.tiles.get(&tile).cloned())
    }

    /// Whether the newest frame is outdated at `now` (or there is none).
    pub fn is_stale(&self, now: OffsetDateTime) -> bool {
        self.times()
            .last()
            .is_none_or(|&last| now - last > STALE_AFTER)
    }
}

/// Downloads radar tiles from the WMTS service.
#[derive(Debug, Clone)]
pub struct RadarSource {
    client: reqwest::Client,
    endpoint: String,
}

impl RadarSource {
    /// A source at `endpoint` (WMTS, key-value requests).
    pub fn try_new(endpoint: &str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: crate::http_client()?,
            endpoint: endpoint.to_owned(),
        })
    }

    /// One PNG tile of the latest picture, as Radar-DPC paints it.
    pub async fn tile(&self, tile: TileId) -> Result<Bytes, RadarError> {
        let TileId { zoom, x, y } = tile;
        let fail = |reason: String| RadarError::Fetch { zoom, x, y, reason };
        let url = format!(
            "{}?service=WMTS&request=GetTile&version=1.0.0&layer={LAYER}&style=\
             &tilematrixset=EPSG:900913&tilematrix=EPSG:900913:{zoom}&tilerow={y}&tilecol={x}\
             &format=image/png",
            self.endpoint
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| fail(e.to_string()))?;
        if !response.status().is_success() {
            return Err(fail(format!("HTTP {}", response.status())));
        }
        let bytes = response.bytes().await.map_err(|e| fail(e.to_string()))?;
        if !bytes.starts_with(b"\x89PNG") {
            return Err(fail("not a PNG".to_owned()));
        }
        Ok(bytes)
    }

    /// Every tile over `region`, as a frame at `time`: zoom 7 fetched, zooms 5 and 6 made from it,
    /// all repainted. Fails if any tile fails (no half frames).
    pub async fn frame(&self, region: &Region, time: OffsetDateTime) -> Result<Frame, RadarError> {
        let fetched = *ZOOMS.end();
        // Radar-DPC's own colours (RGBA), which tell the rain rate exactly
        let mut pixels: HashMap<TileId, (Vec<u8>, u32, u32)> = HashMap::new();
        for tile in region.tiles(fetched) {
            let png = self.tile_with_retries(tile).await?;
            let decoded = crate::palette::decode_rgba(&png).map_err(|e| RadarError::Fetch {
                zoom: tile.zoom,
                x: tile.x,
                y: tile.y,
                reason: e.to_string(),
            })?;
            pixels.insert(tile, decoded);
        }
        let Some(&(_, width, height)) = pixels.values().next() else {
            return Ok(Frame {
                time,
                tiles: HashMap::new(),
            });
        };
        for zoom in (*ZOOMS.start()..fetched).rev() {
            for tile in region.tiles(zoom) {
                let child = |dx, dy| TileId {
                    zoom: zoom + 1,
                    x: tile.x * 2 + dx,
                    y: tile.y * 2 + dy,
                };
                let quads = [child(0, 0), child(1, 0), child(0, 1), child(1, 1)]
                    .map(|id| pixels.get(&id).map(|(rgba, _, _)| rgba.as_slice()));
                let halved = crate::palette::halve_dpc(quads, width, height);
                pixels.insert(tile, (halved, width, height));
            }
        }
        let tiles = pixels
            .into_iter()
            .map(|(tile, (rgba, width, height))| {
                let png = crate::palette::encode_rgba(
                    &crate::palette::recolour_rgba(&rgba),
                    width,
                    height,
                )
                .expect("encoding a PNG in memory never fails");
                (tile, png)
            })
            .collect();
        Ok(Frame { time, tiles })
    }

    async fn tile_with_retries(&self, tile: TileId) -> Result<Bytes, RadarError> {
        let mut attempt = 1;
        loop {
            match self.tile(tile).await {
                Ok(bytes) => return Ok(bytes),
                Err(error) if attempt >= ATTEMPTS => return Err(error),
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(5 * u64::from(attempt))).await;
                    attempt += 1;
                }
            }
        }
    }
}

/// `time` rounded down to the 5-minute step.
pub fn on_step(time: OffsetDateTime) -> OffsetDateTime {
    let step = STEP.as_secs() as i64;
    let seconds = time.unix_timestamp();
    OffsetDateTime::from_unix_timestamp(seconds - seconds.rem_euclid(step))
        .expect("a rounded-down valid time is valid")
}

/// Fetches a frame every 5 minutes while the radar is in use ([`IN_USE`]), forever; at most one fetch
/// per 5-minute step, even across restarts (saved frames are reused). Paused, it waits for the next
/// look. A failed frame is logged and skipped, never retried within its step; the API says `stale`
/// once the newest frame is 15 minutes old.
pub async fn run_updates(
    source: RadarSource,
    region: Region,
    cache: std::sync::Arc<RadarCache>,
    store: Option<Store>,
) {
    cache
        .updating
        .store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(store) = &store {
        let since = OffsetDateTime::now_utc() - STEP * FRAMES_KEPT as u32;
        let saved = store.load_frames(since).await;
        tracing::info!(frames = saved.len(), "saved radar frames reused");
        for frame in saved {
            cache.push(frame);
        }
    }
    loop {
        let now = OffsetDateTime::now_utc();
        if !cache.in_use(now) {
            tracing::info!("radar not in use: fetching paused");
            cache.wake.notified().await;
            tracing::info!("radar in use again: fetching");
            continue;
        }
        let time = on_step(now);
        if cache.times().last() == Some(&time) {
            tracing::debug!("radar frame of this step already there");
        } else {
            match source.frame(&region, time).await {
                Ok(frame) => {
                    tracing::info!(frame = %frame.id(), tiles = frame.tiles.len(), "radar frame fetched");
                    if let Some(store) = &store
                        && let Err(error) = store.save_frame(&frame).await
                    {
                        tracing::warn!(%error, "could not save the radar frame");
                    }
                    cache.push(frame);
                    if let Some(store) = &store {
                        let keep: Vec<String> = cache.times().into_iter().map(frame_id).collect();
                        if let Err(error) = store.keep_frames(&keep).await {
                            tracing::warn!(%error, "could not delete old radar frames");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "radar frame skipped"),
            }
        }
        cache.fetched.notify_waiters();
        // Next step, a minute in: the radar publishes a few minutes after each step anyway
        let next = time + STEP + Duration::from_secs(60);
        let wait = (next - OffsetDateTime::now_utc()).max(time::Duration::seconds(30));
        tokio::time::sleep(wait.unsigned_abs()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    fn frame(time: OffsetDateTime) -> Frame {
        Frame {
            time,
            tiles: HashMap::from([(
                TileId {
                    zoom: 8,
                    x: 135,
                    y: 92,
                },
                Bytes::from_static(b"\x89PNG"),
            )]),
        }
    }

    #[test]
    fn rounds_to_the_step_and_names_frames() {
        let time = on_step(datetime!(2026-12-01 13:24:59 UTC));
        assert_eq!(time, datetime!(2026-12-01 13:20 UTC));
        assert_eq!(frame_id(time), "202612011320");
        assert_eq!(parse_frame_id("202612011320"), Some(time));
        assert_eq!(parse_frame_id("202613011320"), None);
        assert_eq!(parse_frame_id("2026120113"), None);
        assert_eq!(parse_frame_id("20261201132x"), None);
        assert_eq!(frame_id(datetime!(2026-12-01 14:20 +1)), "202612011320");
    }

    #[test]
    fn keeps_two_hours_oldest_first() {
        let cache = RadarCache::default();
        let start = datetime!(2026-12-01 10:00 UTC);
        for step in (0..30).rev() {
            cache.push(frame(start + time::Duration::minutes(5 * step)));
        }
        cache.push(frame(start + time::Duration::minutes(5 * 29)));
        let times = cache.times();
        assert_eq!(times.len(), FRAMES_KEPT);
        assert_eq!(times[0], start + time::Duration::minutes(5 * 6));
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]));

        let tile = TileId {
            zoom: 8,
            x: 135,
            y: 92,
        };
        assert!(
            cache
                .tile("202612011225", tile)
                .is_some_and(|t| t.is_some())
        );
        assert_eq!(
            cache.tile("202612011000", tile),
            None,
            "dropped: older than 2 h"
        );
        assert_eq!(
            cache.tile("202612011225", TileId { zoom: 9, ..tile }),
            Some(None)
        );
        assert!(!cache.is_stale(datetime!(2026-12-01 12:30 UTC)));
        assert!(cache.is_stale(datetime!(2026-12-01 12:46 UTC)));

        // After four hours without fetches, the old frames aren't the animation any more
        cache.push(frame(start + time::Duration::minutes(5 * 29 + 240)));
        assert_eq!(cache.times().len(), 1);
    }
}
