//! Rain radar: Radar-DPC, the Protezione Civile's national mosaic (CC BY-SA), product SRI (surface
//! rainfall intensity, radar combined with rain gauges, every 5 minutes).
//!
//! Its public WMTS tile service serves only the latest picture, so weather-svc fetches the few
//! tiles over the region every 5 minutes and keeps the last two hours itself: the app gets an
//! animation, and the Protezione Civile sees one fetch per tile per 5 minutes however many hikers
//! look (ADR-0018). Tiles are repainted in Aret's blue rain scale ([`crate::palette`]).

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
/// Zooms fetched. The radar sees about 1 km, so zoom 8 (about 450 m per pixel here) already
/// shows all it has; the map scales tiles up beyond it.
pub const ZOOMS: std::ops::RangeInclusive<u8> = 5..=8;
/// One frame every 5 minutes, as the radar.
pub const STEP: Duration = Duration::from_secs(5 * 60);
/// Two hours of frames.
pub const FRAMES_KEPT: usize = 24;
/// A frame older than this is shown as outdated.
const STALE_AFTER: time::Duration = time::Duration::minutes(15);
/// Attempts per tile before giving the frame up.
const ATTEMPTS: u32 = 3;

/// Environment variable: the secret radar tile links are signed with, at least 32 characters
/// (`scripts/dev-env.sh` makes one).
pub const LINK_SECRET_ENV: &str = "RADAR_LINK_SECRET";
/// A signed tile link works for at least this long, and at most twice as long: links expire at the
/// end of a window of this length, so every radar list within one window hands out the same links
/// and the device keeps its cached tiles. The app fetches the list every 5 minutes.
pub const LINK_LIFETIME: time::Duration = time::Duration::minutes(15);

/// Signs radar tile links. The map loads tiles from plain URLs, without the login header, so the
/// logged-in radar list hands out links signed for [`LINK_LIFETIME`] and the tile endpoint accepts
/// only those: an HMAC-SHA256 of the expiry with a secret only the server has.
#[derive(Clone)]
pub struct TileLinks {
    secret: std::sync::Arc<[u8]>,
}

impl std::fmt::Debug for TileLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TileLinks(secret hidden)")
    }
}

impl TileLinks {
    /// Signs with `secret`.
    pub fn new(secret: &[u8]) -> Self {
        Self {
            secret: secret.into(),
        }
    }

    /// The query that makes a tile link work for 15 to 30 minutes from `now`: `exp=…&sig=…`.
    pub fn query(&self, now: OffsetDateTime) -> String {
        let window = LINK_LIFETIME.whole_seconds();
        let expires = ((now + LINK_LIFETIME).unix_timestamp() / window + 1) * window;
        format!("exp={expires}&sig={}", self.signature(expires))
    }

    /// Whether `expires` and `signature` came from [`Self::query`] and are still valid at `now`.
    pub fn accepts(&self, expires: i64, signature: &str, now: OffsetDateTime) -> bool {
        use subtle::ConstantTimeEq;

        expires >= now.unix_timestamp()
            && bool::from(
                self.signature(expires)
                    .as_bytes()
                    .ct_eq(signature.as_bytes()),
            )
    }

    fn signature(&self, expires: i64) -> String {
        use hmac::{KeyInit, Mac};

        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&self.secret)
            .expect("HMAC takes keys of any length");
        mac.update(format!("radar-tiles:{expires}").as_bytes());
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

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

/// The frames of the last two hours, oldest first.
#[derive(Debug, Default)]
pub struct RadarCache {
    frames: RwLock<VecDeque<Frame>>,
}

impl RadarCache {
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

    /// One PNG tile of the latest picture.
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
        crate::palette::recolour_dpc(&bytes).map_err(|e| fail(e.to_string()))
    }

    /// Every tile over `region`, as a frame at `time`; fails if any tile fails (no half frames).
    pub async fn frame(&self, region: &Region, time: OffsetDateTime) -> Result<Frame, RadarError> {
        let mut tiles = HashMap::new();
        for zoom in ZOOMS {
            for tile in region.tiles(zoom) {
                tiles.insert(tile, self.tile_with_retries(tile).await?);
            }
        }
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

/// Fetches a frame every 5 minutes, forever; at most one fetch per 5-minute step, even across
/// restarts (saved frames are reused). A failed frame is logged and skipped, never retried within
/// its step; the API says `stale` once the newest frame is 15 minutes old.
pub async fn run_updates(
    source: RadarSource,
    region: Region,
    cache: std::sync::Arc<RadarCache>,
    store: Option<Store>,
) {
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
    fn tile_links_work_until_they_expire_and_only_with_this_secret() {
        let links = TileLinks::new(b"0123456789abcdef0123456789abcdef");
        let now = datetime!(2026-12-05 12:00 UTC);
        let query = links.query(now);
        let (expires, signature) = query
            .strip_prefix("exp=")
            .and_then(|rest| rest.split_once("&sig="))
            .expect("exp=…&sig=…");
        let expires: i64 = expires.parse().expect("unix time");
        // 12:00 → expires 12:30; the same link all through the window, so tiles stay cached
        assert_eq!(expires, datetime!(2026-12-05 12:30 UTC).unix_timestamp());
        assert_eq!(links.query(now + time::Duration::minutes(14)), query);
        assert_ne!(links.query(now + time::Duration::minutes(15)), query);

        assert!(links.accepts(expires, signature, now));
        assert!(links.accepts(expires, signature, now + 2 * LINK_LIFETIME));
        assert!(!links.accepts(
            expires,
            signature,
            now + 2 * LINK_LIFETIME + time::Duration::SECOND
        ));
        // A later expiry with the old signature, a changed signature, another server's secret
        assert!(!links.accepts(expires + 3600, signature, now));
        let mut forged = signature.to_owned();
        let last = forged.pop();
        forged.push(if last == Some('0') { '1' } else { '0' });
        assert!(!links.accepts(expires, &forged, now));
        assert!(!links.accepts(expires, "", now));
        assert!(
            !TileLinks::new(b"another-secret-another-secret-12").accepts(expires, signature, now)
        );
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
