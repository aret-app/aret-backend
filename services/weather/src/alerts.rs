//! Weather alerts: the Protezione Civile's national bulletin of hydrogeological and hydraulic
//! criticality ("Bollettino di criticità nazionale/allerta", CC BY 4.0). Every day by 16:00 it gives
//! each of Italy's ~190 alert zones a level (none, yellow, orange, red) for today and tomorrow, for
//! storms, floods and landslides, published as GeoJSON on GitHub
//! (pcm-dpc/DPC-Bollettini-Criticita-Idrogeologica-Idraulica). weather-svc checks for a new one
//! every 15 minutes until the day's is in (it lands around 14:30-15:30 Italian time, so until then
//! tomorrow's alerts are unknown), then every 2 hours for corrections, and tells which alert zones
//! a route crosses on the day of the hike.
//!
//! Safety: an alert-free answer never means safe weather, and when no bulletin covers a day of the
//! hike (after tomorrow, or none fetched yet) the answer says so instead of listing nothing.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

use geo::BoundingRect;
use geo::Distance;
use geo::Euclidean;
use geo::Intersects;
use geo::MapCoords;
use serde::Deserialize;
use time::Date;
use time::Month;
use time::OffsetDateTime;
use time::UtcOffset;

use crate::route::Point;
use crate::schema::AlertLevel;
use crate::schema::RouteAlert;

/// The GitHub repository of the bulletins.
pub const REPO: &str = "pcm-dpc/DPC-Bollettini-Criticita-Idrogeologica-Idraulica";
/// GitHub's API, to find the newest bulletin.
pub const GITHUB_API: &str = "https://api.github.com";
/// Where GitHub serves the files themselves.
pub const GITHUB_RAW: &str = "https://raw.githubusercontent.com";
/// Zones closer to the route than this count too: a storm doesn't stop at an alert zone's border.
pub const MARGIN_M: f64 = 5_000.0;
/// Metres in a degree of latitude (a sphere of 6,371 km): plenty for distances of a few km.
const METRES_PER_DEGREE: f64 = 111_195.0;
/// How often to look for a new bulletin once the day's is loaded: only corrections come later.
const CHECK_EVERY: Duration = Duration::from_secs(2 * 60 * 60);
/// How often to look while the day's bulletin isn't loaded yet: tomorrow's alerts show up within
/// 15 minutes of its publication (2 GitHub API calls a check, well within its 60 an hour).
const CHECK_WAITING: Duration = Duration::from_secs(15 * 60);

/// Getting or reading a bulletin failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum AlertError {
    /// Network failure or an error status.
    #[error("alert bulletin: {0}")]
    Fetch(String),
    /// Not the expected content: a level or a file name we don't know.
    #[error("alert bulletin {name}: {reason}")]
    Format {
        /// The bulletin, e.g. `20261205_1404`.
        name: String,
        /// What was wrong.
        reason: String,
    },
}

/// One alert zone with an alert (zones without one aren't kept).
#[derive(Debug, Clone)]
pub struct Zone {
    /// "Serchio-Garfagnana-Lima".
    pub name: String,
    /// For storms (temporali).
    pub storms: Option<AlertLevel>,
    /// For floods (idraulico).
    pub floods: Option<AlertLevel>,
    /// For landslides and flash floods (idrogeologico).
    pub landslides: Option<AlertLevel>,
    area: geo::MultiPolygon<f64>,
    bounds: geo::Rect<f64>,
}

impl Zone {
    /// The highest of its levels.
    pub fn level(&self) -> Option<AlertLevel> {
        [self.storms, self.floods, self.landslides]
            .into_iter()
            .flatten()
            .max()
    }
}

/// One day of a bulletin.
#[derive(Debug, Clone)]
pub struct Bulletin {
    /// Its name, from the file: `20261205_1404` (issued 5 December 2026 at 14:04, Italian time).
    pub name: String,
    /// The day it is for, in Italy.
    pub date: Date,
    /// The zones with an alert that day.
    pub zones: Vec<Zone>,
}

/// The bulletins of the coming days.
#[derive(Debug, Default)]
pub struct AlertCache {
    days: RwLock<BTreeMap<Date, Arc<Bulletin>>>,
}

impl AlertCache {
    /// Keeps `bulletin` for its day, replacing an older one (a correction, or yesterday's
    /// "tomorrow").
    pub fn set(&self, bulletin: Bulletin) {
        let mut days = self.days.write().expect("alert cache lock");
        days.insert(bulletin.date, Arc::new(bulletin));
    }

    /// Whether the bulletin `name` is already loaded.
    pub fn has(&self, name: &str) -> bool {
        let days = self.days.read().expect("alert cache lock");
        days.values().any(|bulletin| bulletin.name == name)
    }

    /// Whether a bulletin issued on `date` is loaded: the only one that covers the day after.
    pub fn issued_on(&self, date: Date) -> bool {
        let days = self.days.read().expect("alert cache lock");
        days.values()
            .any(|bulletin| issued(&bulletin.name) == Some(date))
    }

    /// Drops the days before `date`.
    pub fn forget_before(&self, date: Date) {
        let mut days = self.days.write().expect("alert cache lock");
        days.retain(|&day, _| day >= date);
    }

    /// The alerts on the zones `points` crosses or passes within [`MARGIN_M`] of, for every day in
    /// Italy from `start` to `end`; and whether a bulletin covers all those days (false: the
    /// absence of alerts says nothing).
    pub fn on_route(
        &self,
        points: &[Point],
        start: OffsetDateTime,
        end: OffsetDateTime,
    ) -> (Vec<RouteAlert>, bool) {
        let line: geo::LineString<f64> = points.iter().map(|p| (p.lon, p.lat)).collect();
        let Some(line_bounds) = line.bounding_rect() else {
            return (Vec::new(), false);
        };
        // Metres on a flat map around the route's latitude, and the box within the margin
        let lat_cos = line_bounds.center().y.to_radians().cos();
        let to_metres = |c: geo::Coord<f64>| geo::Coord {
            x: c.x * METRES_PER_DEGREE * lat_cos,
            y: c.y * METRES_PER_DEGREE,
        };
        let line_m = line.map_coords(to_metres);
        let (margin_lon, margin_lat) = (
            MARGIN_M / (METRES_PER_DEGREE * lat_cos),
            MARGIN_M / METRES_PER_DEGREE,
        );
        let near = geo::Rect::new(
            (
                line_bounds.min().x - margin_lon,
                line_bounds.min().y - margin_lat,
            ),
            (
                line_bounds.max().x + margin_lon,
                line_bounds.max().y + margin_lat,
            ),
        );
        let days = self.days.read().expect("alert cache lock");
        let mut alerts = Vec::new();
        let mut checked = true;
        let mut date = italian_date(start);
        while date <= italian_date(end) {
            match days.get(&date) {
                None => checked = false,
                Some(bulletin) => {
                    for zone in &bulletin.zones {
                        let Some(level) = zone.level() else { continue };
                        if !zone.bounds.intersects(&near) {
                            continue;
                        }
                        let distance_m = if zone.area.intersects(&line) {
                            0.0
                        } else {
                            Euclidean.distance(&zone.area.map_coords(to_metres), &line_m)
                        };
                        if distance_m > MARGIN_M {
                            continue;
                        }
                        alerts.push(RouteAlert {
                            date: date.to_string(),
                            zone: zone.name.clone(),
                            level,
                            storms: zone.storms,
                            floods: zone.floods,
                            landslides: zone.landslides,
                            distance_m: (distance_m / 100.0).round() * 100.0,
                        });
                    }
                }
            }
            let Some(next) = date.next_day() else { break };
            date = next;
        }
        (alerts, checked)
    }
}

/// Italy's offset from UTC at `time`: CET, and CEST from the last Sunday of March to the last Sunday
/// of October (switching at 01:00 UTC, as everywhere in the EU).
pub fn italian_offset(time: OffsetDateTime) -> UtcOffset {
    let utc = time.to_offset(UtcOffset::UTC);
    let switch = |month| {
        let last = Date::from_calendar_date(
            utc.year(),
            month,
            time::util::days_in_month(month, utc.year()),
        )
        .expect("the last day of a month");
        let sunday =
            last - time::Duration::days(i64::from(last.weekday().number_days_from_sunday()));
        sunday
            .with_hms(1, 0, 0)
            .expect("01:00 is a time")
            .assume_utc()
    };
    let summer = utc >= switch(Month::March) && utc < switch(Month::October);
    UtcOffset::from_hms(if summer { 2 } else { 1 }, 0, 0).expect("a valid offset")
}

/// The calendar day in Italy at `time`.
pub fn italian_date(time: OffsetDateTime) -> Date {
    time.to_offset(italian_offset(time)).date()
}

/// Reads one day of the bulletin `name` (its GeoJSON) for `date`.
pub fn parse(name: &str, date: Date, geojson: &[u8]) -> Result<Bulletin, AlertError> {
    let format = |reason: String| AlertError::Format {
        name: name.to_owned(),
        reason,
    };
    let collection: FeatureCollection =
        serde_json::from_slice(geojson).map_err(|e| format(e.to_string()))?;
    let mut zones = Vec::new();
    for feature in collection.features {
        let props = feature.properties;
        let level = |text: &Option<String>| -> Result<Option<AlertLevel>, AlertError> {
            text.as_deref().map_or(Ok(None), |text| {
                level(text).ok_or_else(|| format(format!("unknown level \"{text}\"")))
            })
        };
        let (storms, floods, landslides) = (
            level(&props.storms)?,
            level(&props.floods)?,
            level(&props.landslides)?,
        );
        if storms.is_none() && floods.is_none() && landslides.is_none() {
            continue;
        }
        let area = feature.geometry.into_multi_polygon();
        let bounds = area
            .bounding_rect()
            .ok_or_else(|| format(format!("zone {} has no area", props.name)))?;
        zones.push(Zone {
            name: props.name,
            storms,
            floods,
            landslides,
            area,
            bounds,
        });
    }
    Ok(Bulletin {
        name: name.to_owned(),
        date,
        zones,
    })
}

/// The level in a bulletin's text, e.g. "Ordinaria / ALLERTA GIALLA":
/// `None` for "NESSUNA ALLERTA", nothing (an error) for text we don't know.
fn level(text: &str) -> Option<Option<AlertLevel>> {
    let text = text.to_uppercase();
    if text.contains("ALLERTA ROSSA") {
        Some(Some(AlertLevel::Red))
    } else if text.contains("ALLERTA ARANCIONE") {
        Some(Some(AlertLevel::Orange))
    } else if text.contains("ALLERTA GIALLA") {
        Some(Some(AlertLevel::Yellow))
    } else if text.contains("NESSUNA ALLERTA") {
        Some(None)
    } else {
        None
    }
}

/// The day a bulletin was issued, from its name (`20261205_1404` → 2026-12-05).
fn issued(name: &str) -> Option<Date> {
    let format = time::macros::format_description!("[year][month][day]");
    Date::parse(name.get(..8)?, &format).ok()
}

/// The bulletins on GitHub.
#[derive(Debug, Clone)]
pub struct AlertSource {
    client: reqwest::Client,
    api: String,
    raw: String,
}

impl AlertSource {
    /// A source reading GitHub's API at `api` and its files at `raw` ([`GITHUB_API`],
    /// [`GITHUB_RAW`]; other addresses in tests).
    pub fn try_new(api: &str, raw: &str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: crate::http_client()?,
            api: api.trim_end_matches('/').to_owned(),
            raw: raw.trim_end_matches('/').to_owned(),
        })
    }

    /// The newest bulletin's name, e.g. `20261205_1404`: from the last commit that added one.
    pub async fn latest(&self) -> Result<String, AlertError> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Changed {
            files: Vec<File>,
        }
        #[derive(Deserialize)]
        struct File {
            filename: String,
        }
        let commits: Vec<Commit> = self
            .json(&format!(
                "{}/repos/{REPO}/commits?path=files/geojson&per_page=1",
                self.api
            ))
            .await?;
        let sha = &commits
            .first()
            .ok_or_else(|| AlertError::Fetch("no commits".to_owned()))?
            .sha;
        let changed: Changed = self
            .json(&format!("{}/repos/{REPO}/commits/{sha}", self.api))
            .await?;
        changed
            .files
            .iter()
            .filter_map(|file| file.filename.strip_prefix("files/geojson/"))
            .filter_map(|file| file.get(..13))
            .filter(|name| issued(name).is_some())
            .max()
            .map(str::to_owned)
            .ok_or_else(|| AlertError::Fetch(format!("no bulletin in commit {sha}")))
    }

    /// Both days of the bulletin `name`: today and tomorrow, as seen on the day it was issued.
    pub async fn bulletins(&self, name: &str) -> Result<[Bulletin; 2], AlertError> {
        let today = issued(name).ok_or_else(|| AlertError::Format {
            name: name.to_owned(),
            reason: "not a bulletin name".to_owned(),
        })?;
        let tomorrow = today.next_day().ok_or_else(|| AlertError::Format {
            name: name.to_owned(),
            reason: "no next day".to_owned(),
        })?;
        let mut days = Vec::new();
        for (date, day) in [(today, "today"), (tomorrow, "tomorrow")] {
            let url = format!("{}/{REPO}/master/files/geojson/{name}_{day}.json", self.raw);
            days.push(parse(name, date, &self.bytes(&url).await?)?);
        }
        let [today, tomorrow]: [Bulletin; 2] = days.try_into().expect("two days");
        Ok([today, tomorrow])
    }

    async fn bytes(&self, url: &str) -> Result<Vec<u8>, AlertError> {
        let fail = |e: reqwest::Error| AlertError::Fetch(format!("{url}: {e}"));
        let response = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(fail)?;
        Ok(response.bytes().await.map_err(fail)?.to_vec())
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, AlertError> {
        let body = self.bytes(url).await?;
        serde_json::from_slice(&body).map_err(|e| AlertError::Fetch(format!("{url}: {e}")))
    }
}

/// Checks for a new bulletin now and then every 15 minutes until the day's is loaded, every 2
/// hours after, forever.
pub async fn run_updates(source: AlertSource, cache: Arc<AlertCache>) {
    loop {
        match source.latest().await {
            Ok(name) if cache.has(&name) => tracing::debug!(%name, "alert bulletin unchanged"),
            Ok(name) => match source.bulletins(&name).await {
                Ok(days) => {
                    let alerts: usize = days.iter().map(|day| day.zones.len()).sum();
                    for day in days {
                        cache.set(day);
                    }
                    tracing::info!(%name, zones_with_alerts = alerts, "alert bulletin loaded");
                }
                // The two files can arrive minutes apart: the next check picks them up
                Err(error) => tracing::warn!(%error, "alert bulletin not loaded"),
            },
            Err(error) => tracing::warn!(%error, "could not look for a new alert bulletin"),
        }
        let today = italian_date(OffsetDateTime::now_utc());
        cache.forget_before(today - time::Duration::days(1));
        tokio::time::sleep(if cache.issued_on(today) {
            CHECK_EVERY
        } else {
            CHECK_WAITING
        })
        .await;
    }
}

#[derive(Deserialize)]
struct FeatureCollection {
    features: Vec<Feature>,
}

#[derive(Deserialize)]
struct Feature {
    properties: Properties,
    geometry: Geometry,
}

#[derive(Deserialize)]
struct Properties {
    #[serde(rename = "Nome zona")]
    name: String,
    #[serde(rename = "Per rischio temporali")]
    storms: Option<String>,
    #[serde(rename = "Per rischio idraulico")]
    floods: Option<String>,
    #[serde(rename = "Per rischio idrogeologico")]
    landslides: Option<String>,
}

/// GeoJSON positions may carry a third value; only longitude and latitude are read.
#[derive(Deserialize)]
#[serde(tag = "type", content = "coordinates")]
enum Geometry {
    Polygon(Vec<Vec<Vec<f64>>>),
    MultiPolygon(Vec<Vec<Vec<Vec<f64>>>>),
}

impl Geometry {
    fn into_multi_polygon(self) -> geo::MultiPolygon<f64> {
        let ring = |positions: Vec<Vec<f64>>| -> geo::LineString<f64> {
            positions
                .into_iter()
                .filter_map(|p| Some((*p.first()?, *p.get(1)?)))
                .collect()
        };
        let polygon = |mut rings: Vec<Vec<Vec<f64>>>| {
            let outer = if rings.is_empty() {
                geo::LineString::new(Vec::new())
            } else {
                ring(rings.remove(0))
            };
            geo::Polygon::new(outer, rings.into_iter().map(ring).collect())
        };
        match self {
            Self::Polygon(rings) => geo::MultiPolygon::new(vec![polygon(rings)]),
            Self::MultiPolygon(polygons) => {
                geo::MultiPolygon::new(polygons.into_iter().map(polygon).collect())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;
    use time::macros::datetime;

    /// Two square zones side by side, 0.1° wide, from 10.0 E, 44.0 N: Garfagnana with a yellow
    /// storm alert and an orange landslide one, Versilia with none, and a third far away.
    fn geojson() -> Vec<u8> {
        let square = |west: f64| {
            serde_json::json!([[
                [west, 44.0],
                [west + 0.1, 44.0],
                [west + 0.1, 44.1],
                [west, 44.1],
                [west, 44.0]
            ]])
        };
        let none = "Assenza di fenomeni significativi prevedibili / NESSUNA ALLERTA";
        serde_json::json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "Nome zona": "Serchio-Garfagnana-Lima",
                        "Rappresentata nella mappa": "Moderata / ALLERTA ARANCIONE",
                        "Per rischio temporali": "Ordinaria / ALLERTA GIALLA",
                        "Per rischio idraulico": none,
                        "Per rischio idrogeologico": "Moderata / ALLERTA ARANCIONE",
                        "Comuni": ["Castelnuovo di Garfagnana"]
                    },
                    "geometry": {"type": "Polygon", "coordinates": square(10.0)}
                },
                {
                    "type": "Feature",
                    "properties": {
                        "Nome zona": "Versilia",
                        "Per rischio temporali": none,
                        "Per rischio idraulico": none,
                        "Per rischio idrogeologico": none
                    },
                    "geometry": {"type": "MultiPolygon", "coordinates": [square(10.1)]}
                },
                {
                    "type": "Feature",
                    "properties": {
                        "Nome zona": "Etna",
                        "Per rischio temporali": "Elevata / ALLERTA ROSSA"
                    },
                    "geometry": {"type": "Polygon", "coordinates": square(15.0)}
                }
            ]
        })
        .to_string()
        .into_bytes()
    }

    fn walk(points: &[(f64, f64)]) -> Vec<Point> {
        points
            .iter()
            .map(|&(lon, lat)| Point {
                lon,
                lat,
                ele: None,
            })
            .collect()
    }

    #[test]
    fn reads_levels_and_keeps_only_zones_with_alerts() {
        let bulletin = parse("20261205_1404", date!(2026 - 12 - 06), &geojson()).expect("parse");
        let names: Vec<&str> = bulletin.zones.iter().map(|z| z.name.as_str()).collect();
        assert_eq!(names, ["Serchio-Garfagnana-Lima", "Etna"]);
        let garfagnana = &bulletin.zones[0];
        assert_eq!(
            (garfagnana.storms, garfagnana.floods, garfagnana.landslides),
            (Some(AlertLevel::Yellow), None, Some(AlertLevel::Orange))
        );
        assert_eq!(garfagnana.level(), Some(AlertLevel::Orange));
        // Text we don't know is an error, never read as "no alert"
        let odd = String::from_utf8(geojson())
            .expect("utf-8")
            .replace("ALLERTA GIALLA", "ALLERTA VIOLA");
        assert!(parse("20261205_1404", date!(2026 - 12 - 06), odd.as_bytes()).is_err());
    }

    #[test]
    fn finds_the_zones_a_route_crosses_on_the_day_of_the_hike() {
        let cache = AlertCache::default();
        cache.set(parse("20261205_1404", date!(2026 - 12 - 06), &geojson()).expect("parse"));
        let start = datetime!(2026-12-06 08:00 UTC);
        let end = datetime!(2026-12-06 14:00 UTC);

        // From Versilia into Garfagnana: one alert, for that day
        let across = walk(&[(10.15, 44.05), (10.05, 44.05)]);
        let (alerts, checked) = cache.on_route(&across, start, end);
        assert!(checked);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].zone, "Serchio-Garfagnana-Lima");
        assert_eq!(alerts[0].date, "2026-12-06");
        assert_eq!(alerts[0].level, AlertLevel::Orange);

        assert_eq!(alerts[0].distance_m, 0.0);

        // In Versilia, 0.05° (4 km) from Garfagnana's border: within the margin, with its distance
        let versilia = walk(&[(10.15, 44.05), (10.18, 44.08)]);
        let (alerts, checked) = cache.on_route(&versilia, start, end);
        assert!(checked);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].zone, "Serchio-Garfagnana-Lima");
        assert_eq!(alerts[0].distance_m, 4_000.0);
        // 0.2° (16 km) away: nothing, and the bulletin was checked
        let far = walk(&[(10.3, 44.05), (10.32, 44.06)]);
        assert_eq!(cache.on_route(&far, start, end), (Vec::new(), true));

        // The next day has no bulletin: nothing listed, and not checked
        let next_day = datetime!(2026-12-07 08:00 UTC);
        let (alerts, checked) = cache.on_route(&across, next_day, next_day);
        assert!(alerts.is_empty() && !checked);
        // A hike past midnight needs both days
        let (_, checked) = cache.on_route(&across, start, datetime!(2026-12-07 01:00 UTC));
        assert!(!checked);

        assert!(cache.has("20261205_1404") && !cache.has("20261206_1400"));
        // Until the 6th's bulletin is in, the 7th is unknown and the checks come often
        assert!(cache.issued_on(date!(2026 - 12 - 05)) && !cache.issued_on(date!(2026 - 12 - 06)));
        cache.set(parse("20261206_1435", date!(2026 - 12 - 07), &geojson()).expect("parse"));
        assert!(cache.issued_on(date!(2026 - 12 - 06)));
        assert!(
            cache.on_route(&across, next_day, next_day).1,
            "the 7th is checked now"
        );
        cache.forget_before(date!(2026 - 12 - 07));
        assert!(!cache.has("20261205_1404"));
    }

    #[test]
    fn days_follow_italian_time() {
        // Winter: UTC+1; 23:30 UTC is already the next day in Italy
        assert_eq!(
            italian_date(datetime!(2026-12-05 22:59 UTC)),
            date!(2026 - 12 - 05)
        );
        assert_eq!(
            italian_date(datetime!(2026-12-05 23:00 UTC)),
            date!(2026 - 12 - 06)
        );
        // Summer (from 29 March 2026, 01:00 UTC, to 25 October 2026): UTC+2
        assert_eq!(
            italian_date(datetime!(2026-07-01 21:59 UTC)),
            date!(2026 - 07 - 01)
        );
        assert_eq!(
            italian_date(datetime!(2026-07-01 22:00 UTC)),
            date!(2026 - 07 - 02)
        );
        assert_eq!(
            italian_date(datetime!(2026-03-29 00:59 UTC)),
            date!(2026 - 03 - 29)
        );
        assert_eq!(
            italian_date(datetime!(2026-03-28 22:30 UTC)),
            date!(2026 - 03 - 28)
        );
        assert_eq!(
            italian_date(datetime!(2026-03-29 22:30 UTC)),
            date!(2026 - 03 - 30)
        );
        assert_eq!(
            italian_date(datetime!(2026-10-25 22:30 UTC)),
            date!(2026 - 10 - 25)
        );
    }

    #[test]
    fn bulletin_names_give_the_day_of_issue() {
        assert_eq!(issued("20261205_1404"), Some(date!(2026 - 12 - 05)));
        assert_eq!(issued("style"), None);
    }
}
