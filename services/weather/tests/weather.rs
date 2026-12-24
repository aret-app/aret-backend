//! weather-svc end to end against fake sources: a Radar-DPC API that serves GeoTIFF pictures, an
//! Open-Meteo that forecasts rain from late morning ([`common::rain_from`]) and a GitHub with an
//! alert bulletin.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aret_weather::AppState;
use aret_weather::alerts::AlertSource;
use aret_weather::radar::{self, RadarSource};
use aret_weather::region::Region;
use aret_weather::store::Store;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use common::{app, call, call_as_anyone, call_json, get_json, post_json, rain_from, serve};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tower::ServiceExt;

/// A GeoTIFF as Radar-DPC's: rain rates on 10-km cells in its transverse Mercator (origin 12.5 E,
/// 42 N on WGS 84, `geodetic` 4326), 400 km to 200 km east of 12.5 E: 30 mm/h west of the
/// central meridian, no data (-9999) east of it.
fn geotiff(geodetic: u16) -> Vec<u8> {
    use tiff::tags::Tag;

    let (width, height) = (60, 40);
    let rain: Vec<f32> = (0..height)
        .flat_map(|_| (0..width).map(|column| if column < 40 { 30.0 } else { -9999.0 }))
        .collect();
    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).expect("encoder");
    let mut image = encoder
        .new_image::<tiff::encoder::colortype::Gray32Float>(width, height)
        .expect("image");
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[10_000.0, 10_000.0, 0.0][..])
        .expect("tag");
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, -400_000.0, 400_000.0, 0.0][..],
    )
    .expect("tag");
    let keys: [u16; 28] = [
        1, 1, 0, 6, 1024, 0, 1, 1, 1025, 0, 1, 1, 2048, 0, 1, geodetic, 3075, 0, 1, 1, 3080, 34736,
        1, 0, 3081, 34736, 1, 1,
    ];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..])
        .expect("tag");
    tags.write_tag(Tag::GeoDoubleParamsTag, &[12.5, 42.0][..])
        .expect("tag");
    image.write_data(&rain).expect("data");
    bytes.into_inner()
}

/// Requests a fake Radar-DPC answered: newest-picture questions, download links, downloads, and
/// the most downloads at once.
#[derive(Debug, Default)]
struct Served {
    latest: AtomicUsize,
    links: AtomicUsize,
    downloads: AtomicUsize,
    running: AtomicUsize,
    most_at_once: AtomicUsize,
}

/// A fake Radar-DPC API: the newest picture is `latest`, there is none at `gap`, and every
/// picture is `picture`.
async fn fake_radar(
    latest: OffsetDateTime,
    gap: Option<OffsetDateTime>,
    picture: Vec<u8>,
) -> (SocketAddr, Arc<Served>) {
    let served = Arc::new(Served::default());
    let (on_latest, on_link, on_download) = (
        Arc::clone(&served),
        Arc::clone(&served),
        Arc::clone(&served),
    );
    let latest_ms = latest.unix_timestamp() * 1000;
    let gap_ms = gap.map(|gap| gap.unix_timestamp() * 1000);
    let app = Router::new()
        .route(
            "/findLastProductByType",
            get(move |query: Query<HashMap<String, String>>| async move {
                on_latest.latest.fetch_add(1, Ordering::SeqCst);
                assert_eq!(query.0["type"], "SRI");
                Json(json!({"total": 1, "lastProducts": [
                    {"productType": "SRI", "time": latest_ms, "period": "PT5M"}
                ]}))
            }),
        )
        .route(
            "/downloadProduct",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                    on_link.links.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(headers["origin"], "https://aret.dev", "Aret's own origin");
                    let date = body["productDate"].as_i64().expect("epoch ms");
                    if Some(date) == gap_ms {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": "File non trovato"})),
                        );
                    }
                    let host = headers["host"].to_str().expect("host").to_owned();
                    (
                        StatusCode::OK,
                        Json(json!({"url": format!("http://{host}/s3/{date}.tif")})),
                    )
                },
            ),
        )
        .route(
            "/s3/{file}",
            get(move || async move {
                let now = on_download.running.fetch_add(1, Ordering::SeqCst) + 1;
                on_download.most_at_once.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                on_download.running.fetch_sub(1, Ordering::SeqCst);
                on_download.downloads.fetch_add(1, Ordering::SeqCst);
                picture
            }),
        );
    (serve(app).await, served)
}

/// `GET path` as a logged-in hiker: the answer's `Cache-Control`.
async fn cache_control(app: &Router, path: &str) -> String {
    let login = format!(
        "Bearer {}",
        common::keys().token_for("0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
    );
    let request = Request::get(path)
        .header(AUTHORIZATION, login)
        .body(Body::empty())
        .expect("request");
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("router never fails");
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    response.headers()[CACHE_CONTROL]
        .to_str()
        .expect("text")
        .to_owned()
}

/// The pixels of a PNG.
fn pixels(png: &[u8]) -> Vec<u8> {
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().expect("PNG");
    let mut pixels = vec![0; reader.output_buffer_size().expect("size")];
    reader.next_frame(&mut pixels).expect("pixels");
    pixels
}

/// A fake GitHub with one Protezione Civile alert bulletin, `name`: its last commit, and both days'
/// GeoJSON under `/raw`. One zone around 10.3 E, 44.0 N, orange for storms, yellow for landslides.
fn fake_github(name: &str) -> Router {
    let repo = aret_weather::alerts::REPO;
    let files = json!({ "files": [
        { "filename": format!("files/geojson/{name}_tomorrow.json") },
        { "filename": "files/preview/whatever.png" },
    ]});
    let none = "Assenza di fenomeni significativi prevedibili / NESSUNA ALLERTA";
    let bulletin = json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "properties": {
                "Nome zona": "Serchio-Garfagnana-Lima",
                "Per rischio temporali": "Moderata / ALLERTA ARANCIONE",
                "Per rischio idraulico": none,
                "Per rischio idrogeologico": "Ordinaria / ALLERTA GIALLA",
            },
            "geometry": { "type": "Polygon", "coordinates": [[
                [10.25, 43.95], [10.35, 43.95], [10.35, 44.1], [10.25, 44.1], [10.25, 43.95]
            ]]},
        }],
    });
    let days = [
        format!("{name}_today.json"),
        format!("{name}_tomorrow.json"),
    ];
    Router::new()
        .route(
            &format!("/repos/{repo}/commits"),
            get(|| async { Json(json!([{ "sha": "abc123" }])) }),
        )
        .route(
            &format!("/repos/{repo}/commits/abc123"),
            get(move || async move { Json(files) }),
        )
        .route(
            &format!("/raw/{repo}/master/files/geojson/{{file}}"),
            get(
                move |axum::extract::Path(file): axum::extract::Path<String>| async move {
                    if days.contains(&file) {
                        Json(bulletin).into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                },
            ),
        )
}

#[tokio::test]
async fn radar_frames_forecast_and_rain_along_a_route() {
    let latest = radar::on_step(OffsetDateTime::now_utc());
    let (dpc, _) = fake_radar(latest, None, geotiff(4326)).await;
    let (meteo, asked) = common::fake_meteo(6 * 24, Duration::ZERO).await;
    let region = Region::default();
    let state = AppState::new(region, common::cache(&meteo, 9_000, None));
    let app = app(state.clone());

    // Without a login: refused
    for path in ["/v1/radar", "/v1/forecast?lat=44.1&lon=10.3"] {
        let (status, _) = call_as_anyone(&app, get_json(path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }

    // Before any fetch: no frames
    let (status, body) = call(&app, get_json("/v1/radar")).await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(list["frames"], json!([]));
    assert_eq!(list["stale"], true);

    // One radar frame: zoom 7 rendered from the picture (2 tiles over the pilot region), zooms 5 and
    // 6 made from it
    let source = RadarSource::try_new(&format!("http://{dpc}")).expect("client");
    assert_eq!(source.latest().await.expect("latest"), latest);
    let frame = source
        .frame(&region, latest)
        .await
        .expect("frame")
        .expect("there");
    assert_eq!(region.tiles(7).len(), 2);
    assert_eq!(frame.tiles.len(), 6);
    state.radar.push(frame);

    assert_eq!(
        cache_control(&app, "/v1/radar").await,
        "private, max-age=60",
        "the list changes every 5 minutes"
    );
    let (_, body) = call(&app, get_json("/v1/radar")).await;
    let list: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(list["stale"], false);
    assert_eq!(list["frames"][0]["id"], radar::frame_id(latest));
    assert_eq!(list["data"]["license"], "CC BY-SA");
    assert!(
        list["data"]["attribution"]
            .as_str()
            .is_some_and(|a| a.contains("colours adapted"))
    );
    assert_eq!(list["legend"][0]["from_mm_h"], 0.5);
    assert_eq!(list["legend"][0]["color"], "#A6D8FF");
    assert_eq!(list["legend"].as_array().map(Vec::len), Some(7));
    let template = list["frames"][0]["tiles"]
        .as_str()
        .expect("template")
        .to_owned();
    let tile = |z: u32, x: u32, y: u32| {
        format!(
            "/{}",
            template
                .replace("{z}", &z.to_string())
                .replace("{x}", &x.to_string())
                .replace("{y}", &y.to_string())
        )
    };
    // Tiles never change: the device keeps them; private, as they need the login
    assert_eq!(
        cache_control(&app, &tile(7, 67, 46)).await,
        "private, max-age=7200, immutable"
    );
    assert!(
        tile(7, 67, 46).contains(&radar::frame_id(latest)),
        "one URL per frame"
    );
    // 8.4 to 11.25 E, all west of 12.5 E: rain everywhere, in Aret's blue scale
    let rain = aret_weather::palette::rain_rgba(30.0);
    let (_, png) = call(&app, get_json(&tile(7, 67, 46))).await;
    assert!(pixels(&png).chunks(4).all(|pixel| pixel == rain));
    // 11.25 to 14.06 E: rain up to the central meridian (pixel 113's centre is 12.497 E), no data
    // from pixel 114 (12.508 E) on
    let (_, png) = call(&app, get_json(&tile(7, 68, 46))).await;
    let row_pixels = pixels(&png);
    let row: Vec<&[u8]> = row_pixels.chunks(4).take(256).collect();
    assert_eq!(row[113], rain);
    assert_eq!(row[114], [0, 0, 0, 0]);
    // Zoom 5 keeps the rain
    let (_, png) = call(&app, get_json(&tile(5, 16, 11))).await;
    assert!(pixels(&png).chunks(4).any(|pixel| pixel == rain));
    let (status, _) = call(&app, get_json(&tile(7, 100, 46))).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "outside the region");
    let (status, _) = call(&app, get_json("/v1/radar/200001010000/8/135/92")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Tiles need the login too: the app's map sends the header
    let (status, _) = call_as_anyone(&app, get_json(&tile(8, 135, 92))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // The forecast of the cell holding a place: fetched when asked, then kept
    let forecast = call_json(&app, get_json("/v1/forecast?lat=44.1&lon=10.3")).await;
    assert_eq!(asked.requests(), 1);
    call_json(&app, get_json("/v1/forecast?lat=44.1&lon=10.31")).await;
    assert_eq!(asked.requests(), 1, "the same cell, kept");
    // Backward compatible: every field of before, with the same types
    assert!(forecast["lon"].is_f64() && forecast["lat"].is_f64());
    assert!(forecast["fetched_at"].is_string());
    assert_eq!(forecast["stale"], false);
    assert_eq!(
        forecast["data"]["attribution"],
        "Weather data by Open-Meteo.com"
    );
    let first = &forecast["hours"][0];
    assert!(first["time"].is_string());
    assert!(first["precipitation_mm"].is_f64() && first["probability_pct"].is_f64());
    assert!(first["storm"].is_boolean());
    // And the new ones: status, horizon, the mountain variables
    assert_eq!(forecast["status"], "ok");
    assert_eq!(forecast["reason"], Value::Null);
    assert_eq!(forecast["elevation_m"], 1000.0);
    assert_eq!(first["temperature_c"], 5.0);
    assert_eq!(first["gusts_kmh"], 40.0);
    assert_eq!(first["freezing_level_m"], 1500.0);
    let hours = forecast["hours"].as_array().expect("hours");
    assert_eq!(
        hours.last().map(|h| h["time"].clone()),
        Some(forecast["until"].clone())
    );
    assert!(
        hours.len() > 5 * 24,
        "{} hours: five days and more",
        hours.len()
    );
    // The cell's centre, at most 5 km from the place
    let (lon, lat) = (
        forecast["lon"].as_f64().expect("lon"),
        forecast["lat"].as_f64().expect("lat"),
    );
    assert!(
        (lon - 10.3).abs() < 0.05 && (lat - 44.1).abs() < 0.04,
        "{lon} {lat}"
    );
    let (status, _) = call(&app, get_json("/v1/forecast?lat=45.5&lon=9.2")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "Milan is outside the region");
    let (status, _) = call(&app, get_json("/v1/forecast?lat=43.6&lon=9.5")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the sea has no cell");

    // A 4 km walk north from 10.3 E, 44.0 N, at 1.5 × DIN time, starting 25 minutes before the rain
    let points: Vec<[f64; 3]> = (0..51)
        .map(|i| [10.3, 44.0 + f64::from(i) * 0.00072, 600.0])
        .collect();
    let before = asked.requests();
    let start = OffsetDateTime::from_unix_timestamp(rain_from() - 25 * 60).expect("time");
    let body_json = json!({
        "points": points,
        "start": start.format(&time::format_description::well_known::Rfc3339).expect("format"),
        "pace": 1.5,
    });
    let rain = call_json(&app, post_json("/v1/route", &body_json)).await;
    assert!(
        asked.requests() <= before + 1,
        "the route's cells in one request at most"
    );
    assert_eq!(rain["status"], "ok");
    assert!(rain["fetched_at"].is_string() && rain["forecast_until"].is_string());
    assert!(!rain["cells"].as_array().expect("cells").is_empty());
    assert_eq!(rain["duration_min"], 90);
    // The rain is reached after 25 minutes at 1.5 × 15 min/km (1.1 km): the 1.5 km sample is the first rainy one
    assert_eq!(rain["rain_likely_from"]["distance_m"], 1500.0);
    assert_eq!(rain["storm_risk_from"], Value::Null);
    assert_eq!(rain["beyond_forecast"], false);
    assert_eq!(
        rain["data"]["attribution"],
        "Weather data by Open-Meteo.com"
    );
    // No alert bulletin yet: nothing listed, and the app is told alerts aren't known
    assert_eq!(rain["alerts"], json!([]));
    assert_eq!(rain["alerts_checked"], false);

    // Protezione Civile's bulletin of today puts the route's zone on orange for storms
    let issued = aret_weather::alerts::italian_date(OffsetDateTime::now_utc());
    let name = format!(
        "{}_1404",
        issued
            .format(time::macros::format_description!("[year][month][day]"))
            .expect("date")
    );
    let github = serve(fake_github(&name)).await;
    let alert_source =
        AlertSource::try_new(&format!("http://{github}"), &format!("http://{github}/raw"))
            .expect("client");
    assert_eq!(alert_source.latest().await.expect("latest"), name);
    for day in alert_source.bulletins(&name).await.expect("bulletins") {
        state.alerts.set(day);
    }
    let rain = call_json(&app, post_json("/v1/route", &body_json)).await;
    assert_eq!(rain["alerts_checked"], true);
    assert_eq!(
        rain["alerts"],
        json!([{
            "date": aret_weather::alerts::italian_date(start).to_string(),
            "zone": "Serchio-Garfagnana-Lima",
            "level": "orange",
            "storms": "orange",
            "floods": null,
            "landslides": "yellow",
            "distance_m": 0.0,
        }])
    );
    assert_eq!(rain["alerts_data"]["license"], "CC BY 4.0");

    let one_point = json!({ "points": [[10.3, 44.0]], "start": "2026-08-01T10:00:00Z" });
    let (status, _) = call(&app, post_json("/v1/route", &one_point)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn demo_mode_says_so_everywhere() {
    let region = Region::default();
    let state = AppState::demo(region);
    let now = OffsetDateTime::now_utc();
    state.radar.push(aret_weather::demo::radar_frame(
        &region,
        radar::on_step(now),
    ));
    let app = app(state);

    let (_, body) = call(&app, get_json("/v1/radar")).await;
    let radar: Value = serde_json::from_slice(&body).expect("json");
    assert!(
        radar["product"]
            .as_str()
            .is_some_and(|p| p.starts_with("DEMO"))
    );
    assert!(
        radar["data"]["attribution"]
            .as_str()
            .is_some_and(|a| a.starts_with("DEMO"))
    );
    let forecast = call_json(&app, get_json("/v1/forecast?lat=44.1&lon=10.3")).await;
    assert_eq!(forecast["data"]["license"], "none");
    assert_eq!(forecast["status"], "ok");
    assert!(forecast["hours"].as_array().is_some_and(|h| h.len() > 24));
    // Planning works in the demo too, made up and saying so
    let days = call_json(
        &app,
        post_json("/v1/route/days", &json!({ "points": common::climb() })),
    )
    .await;
    assert_eq!(days["days"].as_array().map(Vec::len), Some(5));
    assert!(
        days["data"]["attribution"]
            .as_str()
            .is_some_and(|a| a.starts_with("DEMO"))
    );
    let tomorrow = &days["days"][1]["departures"][0];
    assert_eq!(tomorrow["status"], "ok");
    assert!(tomorrow["places"][1]["temperature_c"].is_f64());
}

/// The frame ids `/v1/radar` lists.
async fn listed(app: &Router) -> Vec<String> {
    let (status, body) = call(app, get_json("/v1/radar")).await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&body).expect("json");
    list["frames"]
        .as_array()
        .expect("frames")
        .iter()
        .map(|frame| frame["id"].as_str().expect("id").to_owned())
        .collect()
}

#[tokio::test]
async fn the_first_look_fills_the_last_hour_and_a_restart_keeps_it() {
    // Radar-DPC's newest picture is 10 minutes old, and it has none 25 minutes before that
    let latest = radar::on_step(OffsetDateTime::now_utc()) - radar::STEP * 2;
    let gap = latest - radar::STEP * 5;
    let (dpc, served) = fake_radar(latest, Some(gap), geotiff(4326)).await;
    let region = Region::default();
    let dir = std::env::temp_dir().join(format!(
        "aret-weather-radar-{}",
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    let store = Store::try_new(&dir).expect("store");
    let state = AppState::new(
        region,
        Arc::new(aret_weather::cache::ForecastCache::demo(region)),
    );
    let source = RadarSource::try_new(&format!("http://{dpc}")).expect("client");
    let updates = tokio::spawn(radar::run_updates(
        source.clone(),
        region,
        Arc::clone(&state.radar),
        Some(store.clone()),
    ));
    let app = app(state);

    // Nobody looks: nothing is fetched
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(served.latest.load(Ordering::SeqCst), 0);

    // The first look answers at once with what there is (nothing), and wakes the fetcher
    assert_eq!(listed(&app).await, Vec::<String>::new());
    let mut frames = Vec::new();
    for _ in 0..100 {
        frames = listed(&app).await;
        if frames.len() == 11 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // The hour up to the newest picture, at the radar's own times, oldest first; the missing
    // picture stays a gap, never filled with another
    let expected: Vec<String> = (0..12)
        .rev()
        .map(|back| latest - radar::STEP * back)
        .filter(|&time| time != gap)
        .map(radar::frame_id)
        .collect();
    assert_eq!(frames, expected);
    assert_eq!(served.latest.load(Ordering::SeqCst), 1);
    assert_eq!(served.links.load(Ordering::SeqCst), 12);
    assert_eq!(served.downloads.load(Ordering::SeqCst), 11);
    assert!(served.most_at_once.load(Ordering::SeqCst) <= radar::PARALLEL);

    // Looking again fetches nothing more until the next picture is due
    listed(&app).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(served.latest.load(Ordering::SeqCst), 1);

    // A restart (deploy): the saved frames are listed at once, before anything is fetched
    updates.abort();
    let state = AppState::new(
        region,
        Arc::new(aret_weather::cache::ForecastCache::demo(region)),
    );
    tokio::spawn(radar::run_updates(
        source,
        region,
        Arc::clone(&state.radar),
        Some(store),
    ));
    let restarted = Instant::now();
    while state.radar.times().len() < 11 && restarted.elapsed().as_secs() < 5 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(listed(&self::app(state)).await, expected);
    assert_eq!(served.downloads.load(Ordering::SeqCst), 11);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn the_frame_list_never_waits_for_radar_dpc() {
    // A Radar-DPC that never answers
    let dpc = serve(Router::new().route(
        "/findLastProductByType",
        get(|| async {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            ""
        }),
    ))
    .await;
    let region = Region::default();
    let state = AppState::new(
        region,
        Arc::new(aret_weather::cache::ForecastCache::demo(region)),
    );
    tokio::spawn(radar::run_updates(
        RadarSource::try_new(&format!("http://{dpc}")).expect("client"),
        region,
        Arc::clone(&state.radar),
        None,
    ));
    let app = app(state);
    for _ in 0..2 {
        let asked = Instant::now();
        let (status, body) = call(&app, get_json("/v1/radar")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(asked.elapsed().as_millis() < 500, "{:?}", asked.elapsed());
        let list: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            (list["frames"].clone(), list["stale"].clone()),
            (json!([]), json!(true))
        );
    }
}

#[tokio::test]
async fn refuses_pictures_it_cannot_place() {
    let latest = radar::on_step(OffsetDateTime::now_utc());
    let region = Region::default();
    // Another datum (ETRS89), or not a GeoTIFF at all: never drawn
    for picture in [geotiff(4258), b"not a tiff".to_vec()] {
        let (dpc, _) = fake_radar(latest, None, picture).await;
        let source = RadarSource::try_new(&format!("http://{dpc}")).expect("client");
        assert!(source.frame(&region, latest).await.is_err());
    }
}
