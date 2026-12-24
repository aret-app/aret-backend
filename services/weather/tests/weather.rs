//! weather-svc end to end against fake sources: a WMTS that serves one PNG per tile, an Open-Meteo
//! that forecasts rain from late morning ([`common::rain_from`]) and a GitHub with an alert bulletin.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aret_weather::AppState;
use aret_weather::alerts::AlertSource;
use aret_weather::radar::{self, RadarSource};
use aret_weather::region::Region;
use axum::Json;
use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use common::{app, call, call_as_anyone, call_json, get_json, post_json, rain_from, serve};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// WMTS GetTile: a 2 × 1 tile in Radar-DPC's colours: 30 mm/h (between green and yellow) on the
/// left, the grey veil of the radar's area on the right; the zoom decides nothing.
async fn fake_tile(Query(_): Query<HashMap<String, String>>) -> Vec<u8> {
    let dpc = [125, 250, 0, 179, 0, 0, 0, 51];
    aret_weather::palette::encode_rgba(&dpc, 2, 1)
        .expect("encode")
        .to_vec()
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
    let wmts = serve(Router::new().route("/wmts", get(fake_tile))).await;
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

    // One radar frame: zoom 7 fetched (2 tiles over the pilot region), zooms 5 and 6 made from it
    let source = RadarSource::try_new(&format!("http://{wmts}/wmts")).expect("client");
    let now = radar::on_step(OffsetDateTime::now_utc());
    let frame = source.frame(&region, now).await.expect("frame");
    assert_eq!(region.tiles(7).len(), 2);
    assert_eq!(frame.tiles.len(), 6);
    state.radar.push(frame);

    let (_, body) = call(&app, get_json("/v1/radar")).await;
    let list: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(list["stale"], false);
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
    let (status, png) = call(&app, get_json(&tile(7, 67, 46))).await;
    assert_eq!(status, StatusCode::OK);
    // Repainted in Aret's blue scale; the veil dropped
    let mut expected = aret_weather::palette::rain_rgba(30.0).to_vec();
    expected.extend([0, 0, 0, 0]);
    assert_eq!(pixels(&png), expected);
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

#[tokio::test]
async fn the_radar_is_fetched_only_while_someone_looks() {
    // A fake Radar-DPC that counts the tiles it serves
    let served = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&served);
    let wmts = serve(Router::new().route(
        "/wmts",
        get(move |query: Query<HashMap<String, String>>| {
            counter.fetch_add(1, Ordering::SeqCst);
            fake_tile(query)
        }),
    ))
    .await;
    let region = Region::default();
    let state = AppState::new(
        region,
        Arc::new(aret_weather::cache::ForecastCache::demo(region)),
    );
    tokio::spawn(radar::run_updates(
        RadarSource::try_new(&format!("http://{wmts}/wmts")).expect("client"),
        region,
        Arc::clone(&state.radar),
        None,
    ));
    let app = app(state);

    // Nobody looks: nothing is fetched
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(served.load(Ordering::SeqCst), 0);

    // The first look wakes it and waits for the fresh frame: only zoom 7's tiles are fetched
    let (status, body) = call(&app, get_json("/v1/radar")).await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(list["frames"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        (list["min_zoom"].clone(), list["max_zoom"].clone()),
        (json!(5), json!(7))
    );
    assert_eq!(served.load(Ordering::SeqCst), region.tiles(7).len());

    // Looking again within the hour doesn't fetch again within the same 5 minutes
    call(&app, get_json("/v1/radar")).await;
    assert_eq!(served.load(Ordering::SeqCst), region.tiles(7).len());
}
