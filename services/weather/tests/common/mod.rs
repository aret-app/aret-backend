//! Helpers shared by the weather-svc tests: a fake Open-Meteo, logins and calls to the API.
#![allow(dead_code)] // each test file uses some of them

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use aret_auth::testing::TestKeys;
use aret_weather::budget::{CallBudget, Calls, Ledger};
use aret_weather::cache::{ForecastCache, Source};
use aret_weather::forecast::{Cell, ForecastSource};
use aret_weather::store::Store;
use aret_weather::{AppState, router};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tower::ServiceExt;

/// The start of the current hour: the fake forecast's times count from here.
pub fn anchor() -> i64 {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    now - now.rem_euclid(3_600)
}

/// When the rain begins for the test hike: the first whole hour at least 2 hours from now that is
/// between 09:00 and 14:00 in Italy. The hike starts 25 minutes before, so it is a morning or midday
/// walk that never crosses midnight, whenever the test runs.
pub fn rain_from() -> i64 {
    (2..=26)
        .map(|hours| anchor() + hours * 3600)
        .find(|&time| {
            let at = OffsetDateTime::from_unix_timestamp(time).expect("time");
            (9..=14).contains(
                &at.to_offset(aret_weather::alerts::italian_offset(at))
                    .hour(),
            )
        })
        .expect("09:00 to 14:00 comes every day")
}

/// Starts `app` on a free local port.
pub async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("fake source") });
    address
}

/// What a fake Open-Meteo was asked.
#[derive(Debug, Clone, Default)]
pub struct Asked {
    /// Requests.
    pub requests: Arc<AtomicUsize>,
    /// Locations, over all requests.
    pub locations: Arc<AtomicUsize>,
    /// The `latitude` parameter of each request.
    pub latitudes: Arc<Mutex<Vec<String>>>,
}

impl Asked {
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn locations(&self) -> usize {
        self.locations.load(Ordering::SeqCst)
    }
}

/// One location's forecast: from 2 hours ago to `hours_ahead` hours from the current hour; rain
/// likely from [`rain_from`], a storm 2 hours later; 5 °C at the cell's 1,000 m.
pub fn location(hours_ahead: i64) -> Value {
    let rain = rain_from();
    let times: Vec<i64> = (-2..=hours_ahead).map(|h| anchor() + h * 3600).collect();
    let rainy = |time: i64| time > rain;
    let all = |value: f64| vec![value; times.len()];
    json!({
        "elevation": 1000.0,
        "hourly": {
            "time": times,
            "precipitation": times.iter().map(|&t| if rainy(t) { 2.0 } else { 0.0 }).collect::<Vec<_>>(),
            "precipitation_probability": times.iter().map(|&t| if rainy(t) { 80 } else { 5 }).collect::<Vec<_>>(),
            "weather_code": times.iter().map(|&t| if t > rain + 2 * 3600 { 95 } else { 3 }).collect::<Vec<_>>(),
            "temperature_2m": all(5.0),
            "wind_speed_10m": all(12.0),
            "wind_gusts_10m": all(40.0),
            "freezing_level_height": all(1500.0),
            "cloud_cover": all(60.0),
            "visibility": all(20000.0),
            "snowfall": all(0.0),
        }
    })
}

/// A fake Open-Meteo forecasting `hours_ahead` hours, answering after `delay`; its base URL and
/// what it is asked.
pub async fn fake_meteo(hours_ahead: i64, delay: Duration) -> (String, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let address = serve(Router::new().route(
        "/v1/forecast",
        get(move |Query(query): Query<HashMap<String, String>>| {
            let seen = seen.clone();
            async move {
                let latitudes = query["latitude"].clone();
                let count = latitudes.split(',').count();
                seen.requests.fetch_add(1, Ordering::SeqCst);
                seen.locations.fetch_add(count, Ordering::SeqCst);
                seen.latitudes.lock().expect("lock").push(latitudes);
                assert_eq!(
                    query["hourly"].split(',').count(),
                    10,
                    "10 variables: weight 1"
                );
                assert_eq!(query["forecast_days"], "6");
                tokio::time::sleep(delay).await;
                let one = location(hours_ahead);
                Json(if count == 1 {
                    one
                } else {
                    Value::Array(vec![one; count])
                })
            }
        }),
    ))
    .await;
    (format!("http://{address}"), asked)
}

/// A forecast cache on Open-Meteo at `base` with a daily cap of `daily` calls, kept in `store`.
pub fn cache(base: &str, daily: u32, store: Option<Store>) -> Arc<ForecastCache> {
    let ledger = Ledger::default();
    Arc::new(ForecastCache::new(
        Source::OpenMeteo(ForecastSource::try_new(base).expect("client")),
        Calls::new(CallBudget::new(daily, &ledger), store.clone()),
        store,
    ))
}

/// `count` cells on land in the Garfagnana, west to east.
pub fn land_cells(count: usize) -> Vec<Cell> {
    let cells: std::collections::BTreeSet<Cell> = (0..200)
        .map(|i| Cell::containing(10.2 + f64::from(i) * 0.02, 44.1))
        .filter(|cell| cell.on_land())
        .collect();
    let cells: Vec<Cell> = cells.into_iter().take(count).collect();
    assert_eq!(cells.len(), count, "enough land cells");
    cells
}

/// A fresh folder under the system's temporary directory.
pub fn folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aret-weather-{name}-{}",
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// One test key for every test: the API trusts it, and [`call`] logs in with it.
pub fn keys() -> &'static TestKeys {
    static KEYS: OnceLock<TestKeys> = OnceLock::new();
    KEYS.get_or_init(|| TestKeys::generate("test-key"))
}

/// The API, trusting the test key.
pub fn app(state: AppState) -> Router {
    router(state, Arc::new(keys().verifier()))
}

/// Sends `request` as a logged-in hiker.
pub async fn call(app: &Router, mut request: Request<Body>) -> (StatusCode, Vec<u8>) {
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
pub async fn call_as_anyone(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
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

/// Calls `request` logged in and reads the JSON answer, expecting 200.
pub async fn call_json(app: &Router, request: Request<Body>) -> Value {
    let (status, body) = call(app, request).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).expect("json")
}

pub fn get_json(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).expect("request")
}

pub fn post_json(path: &str, body: &Value) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request")
}

/// A 4 km walk north from 10.3 E, 44.0 N, climbing from 600 m to 1,600 m.
pub fn climb() -> Vec<[f64; 3]> {
    (0..51)
        .map(|i| {
            [
                10.3,
                44.0 + f64::from(i) * 0.00072,
                600.0 + f64::from(i) * 20.0,
            ]
        })
        .collect()
}
