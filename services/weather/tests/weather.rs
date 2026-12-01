//! weather-svc end to end against fake sources: a WMTS that serves one PNG per tile and an
//! Open-Meteo that forecasts rain from 13:00 UTC tomorrow.

use std::collections::HashMap;
use std::net::SocketAddr;

use aret_weather::forecast::ForecastSource;
use aret_weather::radar::{self, RadarSource};
use aret_weather::region::Region;
use aret_weather::{AppState, router};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::{Request, StatusCode};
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

/// WMTS GetTile: a "PNG" naming the tile.
async fn fake_tile(Query(query): Query<HashMap<String, String>>) -> Vec<u8> {
    let mut png = b"\x89PNG".to_vec();
    png.extend(
        format!(
            "{}/{}/{}",
            query["tilematrix"], query["tilecol"], query["tilerow"]
        )
        .bytes(),
    );
    png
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

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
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
    let state = AppState::new(region);
    let app = router(state.clone());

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
    let (status, png) = call(&app, get_json(&tile(8, 135, 92))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&png[..], b"\x89PNGEPSG:900913:8/135/92");
    let (status, _) = call(&app, get_json(&tile(8, 200, 92))).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "outside the region");
    let (status, _) = call(&app, get_json("/v1/radar/200001010000/8/135/92")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The forecast grid
    let source = ForecastSource::try_new(&format!("http://{meteo}")).expect("client");
    state
        .forecast
        .set(source.grid(&region).await.expect("grid"));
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
