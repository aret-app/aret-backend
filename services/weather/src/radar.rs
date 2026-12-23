//! Rain radar: Radar-DPC, the Protezione Civile's national mosaic (CC BY-SA), product SRI (surface
//! rainfall intensity, radar combined with rain gauges, every 5 minutes).
//!
//! Pictures come from Radar-DPC's public API (<https://dpc-radar.readthedocs.io/it/latest/api.html>)
//! as GeoTIFF rain rates, one per 5-minute step and stamped with the observation time; past ones stay
//! downloadable. weather-svc renders them into tiles over the region in Aret's blue rain scale
//! ([`crate::palette`]) and keeps the last two hours: the app gets an animation, and the Protezione
//! Civile sees one download per picture however many hikers look.
//!
//! Kept light for a public service: nothing is fetched while nobody uses the radar ([`IN_USE`]). The
//! first look after a pause answers at once with the frames at hand and wakes the fetcher, which
//! fills the last hour ([`BACKFILL`] pictures, [`PARALLEL`] at a time) within seconds, then follows
//! the radar every 5 minutes. Frames are kept on disk ([`crate::store`]), so a restart serves them
//! at once.

use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;
use std::time::Duration;

use axum::body::Bytes;
use serde::Deserialize;
use time::OffsetDateTime;

use crate::region::{Region, TILE_SIZE, TileId};
use crate::store::Store;

/// Environment variable: the Radar-DPC API, for tests or a mirror.
pub const RADAR_ENV: &str = "RADAR_API";
/// Radar-DPC's public API.
pub const DEFAULT_RADAR: &str = "https://radar-api.protezionecivile.it";
/// The product fetched: surface rainfall intensity.
pub const PRODUCT: &str = "SRI";
/// The API refuses requests without an `Origin`; ours names where Aret's code lives (the user agent
/// says who we are).
const ORIGIN: &str = "https://github.com";
/// Zooms served: zoom 7 is rendered from the picture (about 900 m per pixel here; the radar's
/// pixels are 1 km), zooms 5 and 6 are made from it, and the map scales tiles up beyond it.
pub const ZOOMS: std::ops::RangeInclusive<u8> = 5..=7;
/// After someone looks at the radar, frames are fetched this long; then fetching pauses until the
/// next look (the app asks for the frame list every 5 minutes while the radar is on).
pub const IN_USE: time::Duration = time::Duration::hours(1);
/// One frame every 5 minutes, as the radar.
pub const STEP: Duration = Duration::from_secs(5 * 60);
/// Two hours of frames.
pub const FRAMES_KEPT: usize = 24;
/// Pictures fetched back from the newest when frames are missing (after a pause or a restart): the
/// last hour.
pub const BACKFILL: u32 = 12;
/// Pictures downloaded at once.
pub const PARALLEL: usize = 3;
/// Radar-DPC publishes a picture 7 to 7.5 minutes after its time (measured December 2026): the next
/// one is asked for this long after its time, then every minute until it is there.
const PUBLISH_DELAY: Duration = Duration::from_secs(8 * 60);
/// A frame older than this is shown as outdated.
const STALE_AFTER: time::Duration = time::Duration::minutes(15);
/// Attempts per request before giving up until the next round.
const ATTEMPTS: u32 = 3;
/// Largest picture accepted (they are about 400 KB).
const MAX_PICTURE_BYTES: usize = 32 << 20;

/// Fetching or reading a radar picture failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum RadarError {
    /// Network failure, an error status or an unreadable answer.
    #[error("radar picture {picture}: {reason}")]
    Fetch {
        /// The picture: its frame id, or `latest`.
        picture: String,
        /// What went wrong.
        reason: String,
    },
}

/// One radar picture of the region.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// The radar's observation time, on the 5-minute step.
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
}

impl RadarCache {
    /// Someone looks at the radar at `now`: fetching goes on for [`IN_USE`]. After a pause it wakes
    /// the update loop, which fetches in the background; never waits.
    pub fn look(&self, now: OffsetDateTime) {
        let before = self
            .last_look
            .swap(now.unix_timestamp(), std::sync::atomic::Ordering::Relaxed);
        if now.unix_timestamp() - before > IN_USE.whole_seconds() {
            self.wake.notify_one();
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

/// `findLastProductByType`'s answer.
#[derive(Debug, Deserialize)]
struct LastProducts {
    #[serde(rename = "lastProducts")]
    last_products: Vec<Product>,
}

/// One product of [`LastProducts`].
#[derive(Debug, Deserialize)]
struct Product {
    /// Unix time, milliseconds.
    time: i64,
}

/// `downloadProduct`'s answer: where to download the picture (a link valid a few minutes).
#[derive(Debug, Deserialize)]
struct Download {
    url: String,
}

/// Downloads radar pictures from Radar-DPC's API.
#[derive(Debug, Clone)]
pub struct RadarSource {
    client: reqwest::Client,
    endpoint: String,
}

impl RadarSource {
    /// A source at `endpoint` (Radar-DPC's API).
    pub fn try_new(endpoint: &str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: crate::http_client()?,
            endpoint: endpoint.trim_end_matches('/').to_owned(),
        })
    }

    /// Time of the newest picture.
    pub async fn latest(&self) -> Result<OffsetDateTime, RadarError> {
        let fail = |reason: String| RadarError::Fetch {
            picture: "latest".to_owned(),
            reason,
        };
        let url = format!("{}/findLastProductByType?type={PRODUCT}", self.endpoint);
        let response = self
            .client
            .get(&url)
            .header("origin", ORIGIN)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| fail(e.to_string()))?;
        let answer: LastProducts = response.json().await.map_err(|e| fail(e.to_string()))?;
        let millis = answer
            .last_products
            .first()
            .ok_or_else(|| fail("no product".to_owned()))?
            .time;
        OffsetDateTime::from_unix_timestamp(millis.div_euclid(1000))
            .map(on_step)
            .map_err(|e| fail(e.to_string()))
    }

    /// The GeoTIFF picture at `time`, or `None` when Radar-DPC has none (a gap in its archive).
    pub async fn picture(&self, time: OffsetDateTime) -> Result<Option<Bytes>, RadarError> {
        let fail = |reason: String| RadarError::Fetch {
            picture: frame_id(time),
            reason,
        };
        let millis = time.unix_timestamp() * 1000;
        let response = self
            .client
            .post(format!("{}/downloadProduct", self.endpoint))
            .header("origin", ORIGIN)
            .json(&serde_json::json!({"productType": PRODUCT, "productDate": millis}))
            .send()
            .await
            .map_err(|e| fail(e.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .map_err(|e| fail(e.to_string()))?;
        let download: Download = response.json().await.map_err(|e| fail(e.to_string()))?;
        let bytes = self
            .client
            .get(&download.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| fail(e.to_string()))?
            .bytes()
            .await
            .map_err(|e| fail(e.to_string()))?;
        if bytes.len() > MAX_PICTURE_BYTES {
            return Err(fail(format!("{} bytes", bytes.len())));
        }
        Ok(Some(bytes))
    }

    /// The frame at `time` over `region`, or `None` when Radar-DPC has no picture then.
    pub async fn frame(
        &self,
        region: &Region,
        time: OffsetDateTime,
    ) -> Result<Option<Frame>, RadarError> {
        let Some(tiff) = with_retries(|| self.picture(time)).await? else {
            return Ok(None);
        };
        let region = *region;
        // Rendering takes a moment of CPU for a large region: off the async workers
        let tiles = tokio::task::spawn_blocking(move || render(&tiff, &region))
            .await
            .map_err(|e| e.to_string())
            .and_then(|tiles| tiles)
            .map_err(|reason| RadarError::Fetch {
                picture: frame_id(time),
                reason,
            })?;
        Ok(Some(Frame { time, tiles }))
    }
}

/// `request`, tried up to [`ATTEMPTS`] times, 5 then 10 seconds apart.
async fn with_retries<T, F>(request: impl Fn() -> F) -> Result<T, RadarError>
where
    F: Future<Output = Result<T, RadarError>>,
{
    let mut attempt = 1;
    loop {
        match request().await {
            Err(_) if attempt < ATTEMPTS => {
                tokio::time::sleep(Duration::from_secs(5 * u64::from(attempt))).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// WGS 84 ellipsoid: semi-major axis (m) and eccentricity squared.
const WGS84_A: f64 = 6_378_137.0;
const WGS84_E2: f64 = 0.006_694_379_990_141_317;

/// A Radar-DPC picture: rain rates (mm/h) on a 1-km grid in a transverse Mercator projection.
#[derive(Debug)]
struct Picture {
    width: usize,
    height: usize,
    /// Projected coordinates (m) of the grid's north-west corner, and a cell's size.
    west: f64,
    north: f64,
    cell_x: f64,
    cell_y: f64,
    /// The projection: central meridian and latitude of origin (radians), scale, false origin (m).
    lon0: f64,
    lat0: f64,
    scale: f64,
    false_easting: f64,
    false_northing: f64,
    rain: Vec<f32>,
}

impl Picture {
    /// Reads a GeoTIFF; refuses any other projection than the transverse Mercator on WGS 84 that
    /// Radar-DPC uses, so rain is never drawn in the wrong place.
    fn parse(tiff_bytes: &[u8]) -> Result<Self, String> {
        use tiff::tags::Tag;

        let text = |e: tiff::TiffError| e.to_string();
        let mut decoder =
            tiff::decoder::Decoder::new(std::io::Cursor::new(tiff_bytes)).map_err(text)?;
        let (width, height) = decoder.dimensions().map_err(text)?;
        let scale = decoder
            .get_tag_f64_vec(Tag::ModelPixelScaleTag)
            .map_err(text)?;
        let tie = decoder
            .get_tag_f64_vec(Tag::ModelTiepointTag)
            .map_err(text)?;
        let keys = decoder
            .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
            .map_err(text)?;
        let doubles = decoder
            .get_tag_f64_vec(Tag::GeoDoubleParamsTag)
            .unwrap_or_default();
        // GeoKeys: projected (1024 = 1), on WGS 84 (2048 = 4326), transverse Mercator (3075 = 1)
        let key = |id: u16| geo_key(&keys, &doubles, id);
        if key(1024) != Some(1.0) || key(2048) != Some(4326.0) || key(3075) != Some(1.0) {
            return Err("not Radar-DPC's transverse Mercator projection".to_owned());
        }
        let (Some(lon0), Some(lat0)) = (key(3080), key(3081)) else {
            return Err("no projection origin".to_owned());
        };
        let ([cell_x, cell_y, ..], [i, j, _, x, y, ..]) = (&scale[..], &tie[..]) else {
            return Err("no georeferencing".to_owned());
        };
        let rain = match decoder.read_image().map_err(text)? {
            tiff::decoder::DecodingResult::F32(rain) => rain,
            _ => return Err("not 32-bit rain rates".to_owned()),
        };
        let (width, height) = (width as usize, height as usize);
        if rain.len() != width * height || *cell_x <= 0.0 || *cell_y <= 0.0 {
            return Err("inconsistent grid".to_owned());
        }
        Ok(Self {
            width,
            height,
            west: x - i * cell_x,
            north: y + j * cell_y,
            cell_x: *cell_x,
            cell_y: *cell_y,
            lon0: lon0.to_radians(),
            lat0: lat0.to_radians(),
            scale: key(3092).unwrap_or(1.0),
            false_easting: key(3082).unwrap_or(0.0),
            false_northing: key(3083).unwrap_or(0.0),
            rain,
        })
    }

    /// Rain rate (mm/h) at a place; 0 outside the grid, below 0 where the radar has no data.
    fn rain_at(&self, lon: f64, lat: f64) -> f32 {
        let (x, y) = self.project(lon, lat);
        let column = ((x - self.west) / self.cell_x).floor();
        let row = ((self.north - y) / self.cell_y).floor();
        if column < 0.0 || row < 0.0 || column >= self.width as f64 || row >= self.height as f64 {
            return 0.0;
        }
        self.rain[row as usize * self.width + column as usize]
    }

    /// Transverse Mercator, ellipsoidal (Snyder, "Map Projections: A Working Manual", 1987,
    /// eqs. 8-9 to 8-10): metres east and north.
    fn project(&self, lon: f64, lat: f64) -> (f64, f64) {
        let ep2 = WGS84_E2 / (1.0 - WGS84_E2);
        let phi = lat.to_radians();
        let (sin, cos) = phi.sin_cos();
        let n = WGS84_A / (1.0 - WGS84_E2 * sin * sin).sqrt();
        let t = (sin / cos).powi(2);
        let c = ep2 * cos * cos;
        let a = (lon.to_radians() - self.lon0) * cos;
        let x = self.scale
            * n
            * (a + (1.0 - t + c) * a.powi(3) / 6.0
                + (5.0 - 18.0 * t + t * t + 72.0 * c - 58.0 * ep2) * a.powi(5) / 120.0);
        let y = self.scale
            * (meridian_arc(phi) - meridian_arc(self.lat0)
                + n * (sin / cos)
                    * (a * a / 2.0
                        + (5.0 - t + 9.0 * c + 4.0 * c * c) * a.powi(4) / 24.0
                        + (61.0 - 58.0 * t + t * t + 600.0 * c - 330.0 * ep2) * a.powi(6) / 720.0));
        (x + self.false_easting, y + self.false_northing)
    }
}

/// Distance along the meridian from the equator to latitude `phi` (radians), metres.
fn meridian_arc(phi: f64) -> f64 {
    let (e2, e4, e6) = (WGS84_E2, WGS84_E2.powi(2), WGS84_E2.powi(3));
    WGS84_A
        * ((1.0 - e2 / 4.0 - 3.0 * e4 / 64.0 - 5.0 * e6 / 256.0) * phi
            - (3.0 * e2 / 8.0 + 3.0 * e4 / 32.0 + 45.0 * e6 / 1024.0) * (2.0 * phi).sin()
            + (15.0 * e4 / 256.0 + 45.0 * e6 / 1024.0) * (4.0 * phi).sin()
            - 35.0 * e6 / 3072.0 * (6.0 * phi).sin())
}

/// A GeoKey's value: inline, or from the GeoTIFF's double parameters.
fn geo_key(directory: &[u16], doubles: &[f64], id: u16) -> Option<f64> {
    // After a 4-number header: [key, where (0: inline), count, value or index] per key
    let [_, place, _, value] = *directory
        .get(4..)?
        .as_chunks::<4>()
        .0
        .iter()
        .find(|entry| entry[0] == id)?;
    match place {
        0 => Some(f64::from(value)),
        34736 => doubles.get(usize::from(value)).copied(),
        _ => None,
    }
}

/// The tiles of [`ZOOMS`] over `region` from a GeoTIFF picture: zoom 7 sampled from it, each zoom
/// out keeping the heaviest rain of the four pixels it stands for, so an intense cell never fades
/// out when the map zooms out; all painted in Aret's scale.
fn render(tiff_bytes: &[u8], region: &Region) -> Result<HashMap<TileId, Bytes>, String> {
    let picture = Picture::parse(tiff_bytes)?;
    let mut rain: HashMap<TileId, Vec<f32>> = HashMap::new();
    for tile in region.tiles(*ZOOMS.end()) {
        let pixels = (0..TILE_SIZE)
            .flat_map(|py| (0..TILE_SIZE).map(move |px| (px, py)))
            .map(|(px, py)| {
                let (lon, lat) = tile.pixel_position(px, py);
                picture.rain_at(lon, lat)
            })
            .collect();
        rain.insert(tile, pixels);
    }
    for zoom in (*ZOOMS.start()..*ZOOMS.end()).rev() {
        for tile in region.tiles(zoom) {
            let child = |dx, dy| TileId {
                zoom: zoom + 1,
                x: tile.x * 2 + dx,
                y: tile.y * 2 + dy,
            };
            let quads = [child(0, 0), child(1, 0), child(0, 1), child(1, 1)]
                .map(|id| rain.get(&id).map(Vec::as_slice));
            let halved = halve(quads);
            rain.insert(tile, halved);
        }
    }
    Ok(rain
        .into_iter()
        .map(|(tile, rain)| {
            let rgba: Vec<u8> = rain
                .iter()
                .flat_map(|&mm_h| crate::palette::rain_rgba(f64::from(mm_h)))
                .collect();
            let png = crate::palette::encode_rgba(&rgba, TILE_SIZE, TILE_SIZE)
                .expect("encoding a PNG in memory never fails");
            (tile, png)
        })
        .collect())
}

/// The tile one zoom out from four tiles of rain rates (north-west, north-east, south-west,
/// south-east; `None` where there is none, read as no rain): each pixel the heaviest of its four.
fn halve(quads: [Option<&[f32]>; 4]) -> Vec<f32> {
    let size = TILE_SIZE as usize;
    let mut out = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let mut heaviest = 0.0_f32;
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (fx, fy) = (2 * x + dx, 2 * y + dy);
                if let Some(tile) = quads[(fy / size) * 2 + fx / size] {
                    heaviest = heaviest.max(tile[(fy % size) * size + fx % size]);
                }
            }
            out.push(heaviest);
        }
    }
    out
}

/// `time` rounded down to the 5-minute step.
pub fn on_step(time: OffsetDateTime) -> OffsetDateTime {
    let step = STEP.as_secs() as i64;
    let seconds = time.unix_timestamp();
    OffsetDateTime::from_unix_timestamp(seconds - seconds.rem_euclid(step))
        .expect("a rounded-down valid time is valid")
}

/// One round: the newest picture's time, then every picture of the last hour up to it that isn't
/// there yet ([`BACKFILL`]), newest first, [`PARALLEL`] at a time; each frame is served and saved as
/// it arrives. Pictures missing from Radar-DPC stay gaps. Returns the newest picture's time.
pub async fn fill(
    source: &RadarSource,
    region: &Region,
    cache: &RadarCache,
    store: Option<&Store>,
) -> Result<OffsetDateTime, RadarError> {
    let latest = with_retries(|| source.latest()).await?;
    let have = cache.times();
    let mut wanted = (0..BACKFILL)
        .map(|back| latest - STEP * back)
        .filter(|time| !have.contains(time));
    let mut downloads = tokio::task::JoinSet::new();
    loop {
        while downloads.len() < PARALLEL
            && let Some(time) = wanted.next()
        {
            let (source, region) = (source.clone(), *region);
            downloads.spawn(async move { (time, source.frame(&region, time).await) });
        }
        let Some(done) = downloads.join_next().await else {
            break;
        };
        match done {
            Ok((_, Ok(Some(frame)))) => keep(frame, cache, store).await,
            Ok((time, Ok(None))) => {
                tracing::info!(frame = %frame_id(time), "no radar picture then: a gap");
            }
            Ok((_, Err(error))) => tracing::warn!(%error, "radar frame skipped"),
            Err(error) => tracing::error!(%error, "radar frame task failed"),
        }
    }
    Ok(latest)
}

/// Serves `frame` and saves it, deleting saved frames that fell out of the window.
async fn keep(frame: Frame, cache: &RadarCache, store: Option<&Store>) {
    tracing::info!(frame = %frame.id(), tiles = frame.tiles.len(), "radar frame fetched");
    if let Some(store) = store
        && let Err(error) = store.save_frame(&frame).await
    {
        tracing::warn!(%error, "could not save the radar frame");
    }
    cache.push(frame);
    if let Some(store) = store {
        let keep: Vec<String> = cache.times().into_iter().map(frame_id).collect();
        if let Err(error) = store.keep_frames(&keep).await {
            tracing::warn!(%error, "could not delete old radar frames");
        }
    }
}

/// Follows the radar while it is in use ([`IN_USE`]), forever: a round ([`fill`]) when each new
/// picture is due, so the first round after a pause or a restart fills the last hour, and later
/// ones add the new picture. Saved frames are served from the start. Paused, it waits for the next
/// look. After a failed round it tries again in 1, 2, 4 then 5 minutes.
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
    let mut failures = 0;
    loop {
        if !cache.in_use(OffsetDateTime::now_utc()) {
            tracing::info!("radar not in use: fetching paused");
            cache.wake.notified().await;
            tracing::info!("radar in use again: fetching");
            continue;
        }
        let wait = match fill(&source, &region, &cache, store.as_ref()).await {
            Ok(latest) => {
                failures = 0;
                let due = latest + STEP + PUBLISH_DELAY - OffsetDateTime::now_utc();
                due.max(time::Duration::MINUTE).unsigned_abs()
            }
            Err(error) => {
                tracing::warn!(%error, "radar round failed");
                failures += 1;
                (Duration::from_secs(60) * 2_u32.pow(failures.min(3) - 1)).min(STEP)
            }
        };
        tokio::time::sleep(wait).await;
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

    #[test]
    fn projects_as_radar_dpc() {
        let picture = Picture {
            width: 1,
            height: 1,
            west: 0.0,
            north: 0.0,
            cell_x: 1000.0,
            cell_y: 1000.0,
            lon0: 12.5_f64.to_radians(),
            lat0: 42.0_f64.to_radians(),
            scale: 1.0,
            false_easting: 0.0,
            false_northing: 0.0,
            rain: vec![0.0],
        };
        let (x, y) = picture.project(12.5, 42.0);
        assert!(x.abs() < 1e-6 && y.abs() < 1e-6);
        // One degree north along the central meridian: the meridian arc, 111.08 km there
        let (x, y) = picture.project(12.5, 43.0);
        assert!(x.abs() < 1e-6 && (y - 111_078.0).abs() < 20.0, "{y}");
        // Symmetric about the central meridian; east is positive
        let (east, north) = picture.project(15.5, 44.0);
        let (west, north_west) = picture.project(9.5, 44.0);
        assert!(
            east > 239_000.0 && (east + west).abs() < 1e-6 && (north - north_west).abs() < 1e-6
        );
    }

    #[test]
    fn halving_keeps_the_heaviest_rain() {
        let size = TILE_SIZE as usize;
        let mut north_west = vec![0.0_f32; size * size];
        north_west[1] = 30.0;
        north_west[0] = -9999.0;
        let halved = halve([Some(&north_west), None, None, None]);
        assert_eq!(halved[0], 30.0, "the heaviest of the four pixels");
        assert_eq!(halved[size - 1], 0.0, "north-east: no tile, no rain");
        assert_eq!(halved.len(), size * size);
    }
}
