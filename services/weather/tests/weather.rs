//! weather-svc end to end against fake sources: a WMTS that serves one PNG per tile and an
//! Open-Meteo that forecasts rain from 13:00 UTC tomorrow.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use aret_auth::testing::TestKeys;
use aret_weather::budget::CallBudget;
use aret_weather::forecast::{Calls, ForecastError, ForecastSource};
use aret_weather::radar::{self, RadarSource};
use aret_weather::region::Region;
use aret_weather::store::Store;
use aret_weather::{AppState, router};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tower::ServiceExt;

/// Midnight UTC tomorrow (unix seconds): the fake forecast's first hour ends one hour later.
fn tomorrow() -> i64 {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    now - now.rem_euclid(86_400) + 86_400
}

/// Starts `app` on a free local port.
async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("fake source") });
    address
}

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

/// Open-Meteo: 48 hours per location, rain likely from 13:00 UTC tomorrow, a storm from 15:00.
async fn fake_forecast(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    let start = tomorrow();
    let times: Vec<i64> = (1..=48).map(|h| start - 86_400 + h * 3600).collect();
    let rainy = |time: i64| time > start + 13 * 3600;
    let location = json!({
        "hourly": {
            "time": times,
            "precipitation": times.iter().map(|&t| if rainy(t) { 2.0 } else { 0.0 }).collect::<Vec<_>>(),
            "precipitation_probability": times.iter().map(|&t| if rainy(t) { 80 } else { 5 }).collect::<Vec<_>>(),
            "weather_code": times.iter().map(|&t| if t > start + 15 * 3600 { 95 } else { 3 }).collect::<Vec<_>>(),
        }
    });
    let count = query["latitude"].split(',').count();
    Json(if count == 1 {
        location
    } else {
        Value::Array(vec![location; count])
    })
}

/// A generous call ledger, in memory.
fn calls() -> Calls {
    Calls::new(CallBudget::new(10_000, &[]), None)
}

/// One test key for the whole file: the API trusts it, and [`call`] logs in with it.
fn keys() -> &'static TestKeys {
    static KEYS: OnceLock<TestKeys> = OnceLock::new();
    KEYS.get_or_init(|| TestKeys::generate("test-key"))
}

/// The API with the test key and a fixed tile-link secret.
fn app(state: AppState) -> Router {
    router(state, Arc::new(keys().verifier()))
}

fn links() -> radar::TileLinks {
    radar::TileLinks::new(b"0123456789abcdef0123456789abcdef")
}

/// Sends `request` as a logged-in hiker.
async fn call(app: &Router, mut request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let login = format!(
        "Bearer {}",
        keys().token_for("0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
    );
    request
        .headers_mut()
        .insert(AUTHORIZATION, login.parse().expect("header value"));
    call_as_anyone(app, request).await
}

/// Sends `request` as it is: no login added.
async fn call_as_anyone(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("router never fails");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, body.to_vec())
}

fn get_json(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).expect("request")
}

#[tokio::test]
async fn radar_frames_forecast_and_rain_along_a_route() {
    let wmts = serve(Router::new().route("/wmts", get(fake_tile))).await;
    let meteo = serve(Router::new().route("/v1/forecast", get(fake_forecast))).await;
    let region = Region::default();
    let state = AppState::new(region, aret_weather::forecast::DEFAULT_REFRESH, links());
    let app = app(state.clone());

    // Without a login: refused
    for path in ["/v1/radar", "/v1/forecast?lat=44.1&lon=10.3"] {
        let (status, _) = call_as_anyone(&app, get_json(path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }

    // Before any fetch: no frames, and forecasts not ready
    let (status, body) = call(&app, get_json("/v1/radar")).await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(list["frames"], json!([]));
    assert_eq!(list["stale"], true);
    let (status, _) = call(&app, get_json("/v1/forecast?lat=44.1&lon=10.3")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // One radar frame: 12 tiles from zoom 5 to 8
    let source = RadarSource::try_new(&format!("http://{wmts}/wmts")).expect("client");
    let now = radar::on_step(OffsetDateTime::now_utc());
    let frame = source.frame(&region, now).await.expect("frame");
    assert_eq!(frame.tiles.len(), 12);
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
    // Tiles are loaded by the map without the login header: the signed link alone works
    let (status, png) = call_as_anyone(&app, get_json(&tile(8, 135, 92))).await;
    assert_eq!(status, StatusCode::OK);
    // Repainted in Aret's blue scale; the veil dropped
    let mut expected = aret_weather::palette::rain_rgba(30.0).to_vec();
    expected.extend([0, 0, 0, 0]);
    assert_eq!(pixels(&png), expected);
    let (status, _) = call(&app, get_json(&tile(8, 200, 92))).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "outside the region");
    let link = template
        .split_once('?')
        .map(|(_, query)| query)
        .expect("signed link");
    let (status, _) = call(
        &app,
        get_json(&format!("/v1/radar/200001010000/8/135/92?{link}")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Without a link, with a forged one, or with another server's: refused even when logged in
    let unsigned = tile(8, 135, 92).split('?').next().expect("path").to_owned();
    let forged = tile(8, 135, 92).replace("&sig=", "&sig=0");
    let other = format!(
        "{unsigned}?{}",
        radar::TileLinks::new(b"another-secret-another-secret-12").query(now)
    );
    for path in [unsigned, forged, other] {
        let (status, _) = call(&app, get_json(&path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }

    // The forecast grid
    let source = ForecastSource::try_new(&format!("http://{meteo}")).expect("client");
    state
        .forecast
        .set(source.grid(&region, &mut calls()).await.expect("grid"));
    let (status, body) = call(&app, get_json("/v1/forecast?lat=44.1&lon=10.3")).await;
    assert_eq!(status, StatusCode::OK);
    let forecast: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        (forecast["lon"].clone(), forecast["lat"].clone()),
        (json!(10.3), json!(44.1))
    );
    assert!(
        forecast["hours"]
            .as_array()
            .is_some_and(|h| !h.is_empty() && h.len() <= 48)
    );
    let (status, _) = call(&app, get_json("/v1/forecast?lat=45.5&lon=9.2")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "Milan is outside the region");

    // A 4 km walk north from 10.3 E, 44.0 N, starting 12:35 UTC tomorrow at 1.5 × DIN time
    let points: Vec<[f64; 3]> = (0..51)
        .map(|i| [10.3, 44.0 + f64::from(i) * 0.00072, 600.0])
        .collect();
    let start =
        OffsetDateTime::from_unix_timestamp(tomorrow() + 12 * 3600 + 35 * 60).expect("time");
    let body = json!({
        "points": points,
        "start": start.format(&time::format_description::well_known::Rfc3339).expect("format"),
        "pace": 1.5,
    });
    let request = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let (status, body) = call(&app, request).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let rain: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(rain["duration_min"], 90);
    // 13:00 is reached after 25 minutes at 1.5 × 15 min/km (1.1 km): the 1.5 km sample is the first rainy one
    assert_eq!(rain["rain_likely_from"]["distance_m"], 1500.0);
    assert_eq!(rain["storm_risk_from"], Value::Null);
    assert_eq!(rain["beyond_forecast"], false);
    assert_eq!(
        rain["data"]["attribution"],
        "Weather data by Open-Meteo.com"
    );

    let request = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "points": [[10.3, 44.0]], "start": "2026-08-01T10:00:00Z" }).to_string(),
        ))
        .expect("request");
    let (status, _) = call(&app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn never_spends_more_than_the_daily_cap() {
    // A fake Open-Meteo that counts the grid points it is asked for
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let meteo = serve(Router::new().route(
        "/v1/forecast",
        get(move |query: Query<HashMap<String, String>>| {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(query.0["latitude"].split(',').count(), Ordering::SeqCst);
                fake_forecast(query).await
            }
        }),
    ))
    .await;
    let source = ForecastSource::try_new(&format!("http://{meteo}")).expect("client");
    let region = Region::default();
    let dir = std::env::temp_dir().join(format!(
        "aret-weather-cap-{}",
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    let store = Store::try_new(&dir).expect("store");

    // One grid (299 points) fits a cap of 400; a second doesn't, and nothing is sent for it
    let mut calls = Calls::new(CallBudget::new(400, &[]), Some(store.clone()));
    source.grid(&region, &mut calls).await.expect("first grid");
    assert_eq!(asked.load(Ordering::SeqCst), 299);
    let refused = source.grid(&region, &mut calls).await;
    assert!(
        matches!(
            refused,
            Err(ForecastError::OverBudget {
                needed: 299,
                used: 299,
                limit: 400
            })
        ),
        "{refused:?}"
    );
    assert_eq!(
        asked.load(Ordering::SeqCst),
        299,
        "nothing sent over the cap"
    );

    // A restart reads what was spent from disk: still refused
    let spent = store.load_calls().await;
    assert_eq!(spent.iter().map(|&(_, calls)| calls).sum::<u32>(), 299);
    let mut after_restart = Calls::new(CallBudget::new(400, &spent), Some(store));
    assert!(source.grid(&region, &mut after_restart).await.is_err());
    assert_eq!(asked.load(Ordering::SeqCst), 299);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn reports_open_meteo_asking_to_slow_down() {
    let meteo = serve(Router::new().route(
        "/v1/forecast",
        get(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "120")],
                "slow down",
            )
                .into_response()
        }),
    ))
    .await;
    let source = ForecastSource::try_new(&format!("http://{meteo}")).expect("client");
    let mut calls = calls();
    let error = source
        .grid(&Region::default(), &mut calls)
        .await
        .expect_err("429");
    assert!(
        matches!(error, ForecastError::RateLimited(Some(wait)) if wait.as_secs() == 120),
        "{error:?}"
    );
    // The first batch was counted although it failed, and the fetch stopped there
    let now = OffsetDateTime::now_utc();
    assert!(
        calls
            .room_at(9_900)
            .is_some_and(|at| at <= OffsetDateTime::now_utc()),
        "9,900 more still fit: only 100 were spent"
    );
    assert!(
        calls
            .room_at(9_901)
            .is_some_and(|at| at > now + time::Duration::hours(23))
    );
}

#[tokio::test]
async fn demo_mode_says_so_everywhere() {
    let region = Region::default();
    let state = AppState::demo(region, links());
    let now = OffsetDateTime::now_utc();
    state.radar.push(aret_weather::demo::radar_frame(
        &region,
        radar::on_step(now),
    ));
    state
        .forecast
        .set(aret_weather::demo::forecast_grid(&region, now));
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
    let (_, body) = call(&app, get_json("/v1/forecast?lat=44.1&lon=10.3")).await;
    let forecast: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(forecast["data"]["license"], "none");
}
