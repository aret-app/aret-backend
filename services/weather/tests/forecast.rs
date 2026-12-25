//! The forecast cells against a fake Open-Meteo: fetched on demand in one request, shared, kept on
//! disk, refreshed while hot, held within the call limits, and served by `POST /v1/route/days`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use aret_weather::AppState;
use aret_weather::budget::{CallBudget, Calls, Ledger};
use aret_weather::cache::{ForecastCache, Source, Unavailable};
use aret_weather::forecast::{CellForecast, ForecastSource, Hour};
use aret_weather::region::Region;
use aret_weather::store::Store;
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use common::{app, cache, call_json, fake_meteo, folder, get_json, land_cells, post_json};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// A forecast of `cell` fetched `hours_ago`, with one hour of light rain ahead.
fn kept(cell: aret_weather::forecast::Cell, hours_ago: i64) -> CellForecast {
    let now = OffsetDateTime::now_utc();
    CellForecast {
        cell,
        elevation_m: Some(1000.0),
        times: vec![common::anchor() + 3600],
        hours: vec![Hour {
            precipitation_mm: Some(0.4),
            probability_pct: Some(30.0),
            weather_code: Some(61),
            ..Hour::default()
        }],
        fetched_at: now - time::Duration::hours(hours_ago),
    }
}

#[tokio::test]
async fn fetches_only_missing_or_stale_cells_in_one_request() {
    let (meteo, asked) = fake_meteo(48, Duration::ZERO).await;
    let cache = cache(&meteo, 9_000, None);
    let cells = land_cells(5);
    let now = OffsetDateTime::now_utc();

    // Three new cells: one request with the three
    let got = cache.get(&cells[..3], now, None).await;
    assert_eq!((asked.requests(), asked.locations()), (1, 3));
    assert_eq!((got.cells.len(), got.missing), (3, None));

    // The same three and a fourth: only the fourth is fetched
    cache.get(&cells[..4], now, None).await;
    assert_eq!((asked.requests(), asked.locations()), (2, 4));

    // A cell kept from 4 hours ago is outdated (3 hours): fetched again with the new fifth
    cache.insert(kept(cells[0], 4));
    let got = cache.get(&[cells[0], cells[1], cells[4]], now, None).await;
    assert_eq!((asked.requests(), asked.locations()), (3, 6));
    assert!(
        got.cells
            .values()
            .all(|forecast| now - forecast.fetched_at < time::Duration::minutes(1))
    );
}

#[tokio::test]
async fn concurrent_requests_share_one_fetch() {
    let (meteo, asked) = fake_meteo(48, Duration::from_millis(300)).await;
    let cache = cache(&meteo, 9_000, None);
    let cells = land_cells(3);
    let now = OffsetDateTime::now_utc();
    let (a, b, c) = tokio::join!(
        cache.get(&cells, now, None),
        cache.get(&cells, now, None),
        cache.get(&cells[1..], now, None)
    );
    assert_eq!(asked.requests(), 1, "one fetch for all three requests");
    assert_eq!(asked.locations(), 3);
    assert_eq!((a.cells.len(), b.cells.len(), c.cells.len()), (3, 3, 2));
}

#[tokio::test]
async fn cells_and_calls_survive_a_restart() {
    let (meteo, asked) = fake_meteo(48, Duration::ZERO).await;
    let dir = folder("restart");
    let store = Store::try_new(&dir).expect("store");
    let cells = land_cells(2);
    let now = OffsetDateTime::now_utc();
    let first = cache(&meteo, 9_000, Some(store.clone()));
    first.get(&cells, now, None).await;
    first.refresh_hot(now).await; // saves the asked times
    assert_eq!(asked.requests(), 1);

    // A new process on the same folder: the cells come from disk, nothing is fetched again
    let ledger = store.load_calls().await;
    let after = Arc::new(ForecastCache::new(
        Source::OpenMeteo(ForecastSource::try_new(&meteo).expect("client")),
        Calls::new(CallBudget::new(9_000, &ledger), Some(store.clone())),
        Some(store),
    ));
    after.load().await;
    let got = after.get(&cells, now, None).await;
    assert_eq!(got.cells.len(), 2);
    assert_eq!(asked.requests(), 1);
    let usage = after.usage().await;
    assert_eq!(
        (usage.calls.day, usage.cells, usage.hot),
        (2, 2, 2),
        "{usage:?}"
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn refreshes_hot_cells_and_drops_cold_ones() {
    let (meteo, asked) = fake_meteo(96, Duration::ZERO).await;
    let dir = folder("hot");
    let store = Store::try_new(&dir).expect("store");
    let cache = cache(&meteo, 9_000, Some(store.clone()));
    let [hot, cold] = land_cells(2)[..] else {
        panic!("two cells")
    };
    let now = OffsetDateTime::now_utc();
    // One asked now, one asked 47 hours ago (by the clock of the request)
    cache.get(&[hot], now, None).await;
    cache
        .get(&[cold], now - time::Duration::hours(47), None)
        .await;
    assert_eq!(asked.requests(), 2);

    // Not yet due: nothing fetched
    assert_eq!(cache.refresh_hot(now + time::Duration::hours(1)).await, 0);
    assert_eq!(asked.requests(), 2);
    // 2 h 55 later the hot cell is about to expire and is fetched again; the other, asked 49 h 55
    // before, is cold: dropped from memory and disk, not fetched
    assert_eq!(
        cache.refresh_hot(now + time::Duration::minutes(175)).await,
        1
    );
    assert_eq!((asked.requests(), asked.locations()), (3, 3));
    let usage = cache.usage().await;
    assert_eq!((usage.cells, usage.hot), (1, 1));
    let saved: Vec<_> = store
        .load_cells()
        .await
        .into_iter()
        .map(|c| c.cell)
        .collect();
    assert_eq!(saved, vec![hot]);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn under_cap_pressure_refreshes_the_hottest_and_serves_stale() {
    let (meteo, asked) = fake_meteo(48, Duration::ZERO).await;
    // 10 calls a day: the refresh may use 7
    let cache = cache(&meteo, 10, None);
    let cells = land_cells(6);
    let now = OffsetDateTime::now_utc();
    for (i, &cell) in cells[..5].iter().enumerate() {
        cache
            .get(&[cell], now + time::Duration::seconds(i as i64), None)
            .await;
    }
    assert_eq!(asked.locations(), 5);
    // All five are due; the refresh has room for 2: the two most recently asked
    assert_eq!(
        cache.refresh_hot(now + time::Duration::minutes(175)).await,
        2
    );
    assert_eq!(asked.locations(), 7);
    let expected = |cell: aret_weather::forecast::Cell| cell.centre().1.to_string();
    let last = asked
        .latitudes
        .lock()
        .expect("lock")
        .last()
        .cloned()
        .expect("a request");
    assert_eq!(
        last,
        format!("{},{}", expected(cells[3]), expected(cells[4]))
    );
    // The refresh's share is spent: nothing more, though hikers still have 3 calls
    assert_eq!(
        cache.refresh_hot(now + time::Duration::minutes(180)).await,
        0
    );
    assert_eq!(asked.locations(), 7);

    // Over the daily cap: no request. A kept cell is served stale, with its time; none: unavailable
    let state = AppState::new(Region::default(), Arc::clone(&cache));
    let app = app(state);
    cache.get(&cells[5..], now, None).await; // 8 of 10
    let big = land_cells(10);
    let got = cache.get(&big[6..], now, None).await; // 4 more don't fit
    assert_eq!(got.missing, Some(Unavailable::Budget));
    assert_eq!(asked.locations(), 8, "nothing sent over the cap");
    assert_eq!(
        cache.get(&big[6..8], now, None).await.missing,
        None,
        "2 still fit: 10 of 10"
    );
    assert_eq!(asked.locations(), 10);
    let (lon, lat) = big[9].centre();
    let answer = call_json(&app, get_json(&format!("/v1/forecast?lat={lat}&lon={lon}"))).await;
    assert_eq!(answer["status"], "unavailable");
    assert_eq!(answer["reason"], "budget");
    assert_eq!(
        answer["hours"],
        json!([]),
        "never an empty forecast that reads as dry"
    );
    assert_eq!(answer["fetched_at"], Value::Null);
    cache.insert(kept(big[9], 4));
    let answer = call_json(&app, get_json(&format!("/v1/forecast?lat={lat}&lon={lon}"))).await;
    assert_eq!(answer["status"], "stale");
    assert_eq!(answer["stale"], true);
    assert!(answer["fetched_at"].is_string());
    assert_eq!(answer["hours"][0]["probability_pct"], 30.0);
    assert_eq!(asked.locations(), 10);
}

#[tokio::test]
async fn a_429_pauses_every_request() {
    let asked = common::Asked::default();
    let seen = asked.clone();
    let meteo = common::serve(Router::new().route(
        "/v1/forecast",
        get(move || {
            seen.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "120")],
                    "slow down",
                )
                    .into_response()
            }
        }),
    ))
    .await;
    let dir = folder("429");
    let store = Store::try_new(&dir).expect("store");
    let cache = cache(&format!("http://{meteo}"), 9_000, Some(store.clone()));
    let cells = land_cells(2);
    let now = OffsetDateTime::now_utc();
    let got = cache.get(&cells[..1], now, None).await;
    assert_eq!(got.missing, Some(Unavailable::Provider));
    assert_eq!(asked.requests(), 1);
    // Paused for Retry-After: no request at all, for any cell, and it is on disk for a restart
    let got = cache.get(&cells, now, None).await;
    assert_eq!(got.missing, Some(Unavailable::Provider));
    assert_eq!(asked.requests(), 1);
    assert_eq!(cache.refresh_hot(now).await, 0);
    assert_eq!(asked.requests(), 1);
    let paused = store.load_calls().await.paused_until.expect("paused");
    let wait = paused - now.unix_timestamp();
    assert!((115..=125).contains(&wait), "{wait}");
    let usage = cache.usage().await;
    assert_eq!(usage.calls.paused_until, Some(paused));
    assert_eq!(
        usage.calls.day, 1,
        "the call was counted before it was sent"
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn the_daily_cap_stops_requests_at_the_boundary() {
    let (meteo, asked) = fake_meteo(48, Duration::ZERO).await;
    let cache = cache(&meteo, 3, None);
    let cells = land_cells(4);
    let now = OffsetDateTime::now_utc();
    assert_eq!(cache.get(&cells[..3], now, None).await.missing, None);
    assert_eq!(asked.locations(), 3, "exactly the cap");
    assert_eq!(
        cache.get(&cells, now, None).await.missing,
        Some(Unavailable::Budget)
    );
    assert_eq!(asked.locations(), 3, "one more is refused before sending");
}

#[tokio::test]
async fn plans_five_days_of_departures_in_one_request() {
    let (meteo, asked) = fake_meteo(6 * 24, Duration::ZERO).await;
    let cells_cache = cache(&meteo, 9_000, None);
    let state = AppState::new(Region::default(), Arc::clone(&cells_cache));
    let app = app(state);
    let body = json!({ "points": common::climb(), "walking_min": 240, "length_m": 4200.0 });
    let plan = call_json(&app, post_json("/v1/route/days", &body)).await;
    assert_eq!(asked.requests(), 1, "the route's cells in one request");
    let usage = cells_cache.usage().await;
    assert_eq!(
        usage.calls.users, 1,
        "the new cells are charged to the hiker who asked"
    );
    let cells = plan["cells"].as_array().expect("cells").len();
    assert_eq!(asked.locations(), cells);

    assert_eq!(plan["status"], "ok");
    assert_eq!(plan["duration_min"], 240);
    let days = plan["days"].as_array().expect("days");
    assert_eq!(days.len(), 5);
    let today = aret_weather::alerts::italian_date(OffsetDateTime::now_utc());
    for (i, day) in days.iter().enumerate() {
        let date = today + time::Duration::days(i as i64);
        assert_eq!(day["date"], date.to_string());
    }
    // From tomorrow, every 30 minutes from 05:00 to 20:00: 31 departures
    let tomorrow = days[1]["departures"].as_array().expect("departures");
    assert_eq!(tomorrow.len(), 31);
    let local = |departure: &Value| {
        let start = OffsetDateTime::parse(
            departure["start"].as_str().expect("start"),
            &time::format_description::well_known::Rfc3339,
        )
        .expect("time");
        (
            start,
            start.to_offset(aret_weather::alerts::italian_offset(start)),
        )
    };
    let last = local(&tomorrow[30]).1;
    assert_eq!((last.hour(), last.minute()), (20, 0));
    // Today: only those ahead, from the next half hour, never one already gone
    let now = OffsetDateTime::now_utc();
    let today = days[0]["departures"].as_array().expect("departures");
    assert!(today.len() <= 31);
    for departure in today {
        let (start, at) = local(departure);
        assert!(start > now && at.minute() % 30 == 0 && (5..=20).contains(&at.hour()));
    }
    if let Some(first) = today.first() {
        assert!(local(first).0 - now <= time::Duration::minutes(30));
    }
    let first = &tomorrow[0];
    let start = OffsetDateTime::parse(
        first["start"].as_str().expect("start"),
        &time::format_description::well_known::Rfc3339,
    )
    .expect("time");
    let local = start.to_offset(aret_weather::alerts::italian_offset(start));
    assert_eq!((local.hour(), local.minute()), (5, 0));
    assert_eq!(first["status"], "ok");
    assert_eq!(first["covered"], true);
    // Start, high point and end, the temperature moved from the cell's 1,000 m to each place
    let places = first["places"].as_array().expect("places");
    let kinds: Vec<&str> = places.iter().filter_map(|p| p["place"].as_str()).collect();
    assert_eq!(kinds, ["start", "high_point", "end"]);
    assert_eq!(places[0]["elevation_m"], 600.0);
    assert_eq!(places[0]["temperature_c"], 7.6);
    assert_eq!(places[1]["elevation_m"], 1600.0);
    assert_eq!(places[1]["temperature_c"], 1.1);
    assert_eq!(places[1]["freezing_level_m"], 1500.0);
    assert_eq!(places[1]["gusts_kmh"], 40.0);
    assert_eq!(places[1]["cloud_cover_pct"], 60.0);
    assert_eq!(places[1]["visibility_m"], 20000.0);
    // The rain of late morning shows on some departures, with where it starts
    let all: Vec<&Value> = days
        .iter()
        .flat_map(|d| d["departures"].as_array().expect("list"))
        .collect();
    assert!(all.iter().any(|d| d["rain_likely_from"].is_object()));
    assert!(all.iter().any(|d| d["max_probability_pct"] == 80.0));
    // Asked again: served from the cache, no call per departure (155) or per request
    call_json(&app, post_json("/v1/route/days", &body)).await;
    assert_eq!((asked.requests(), asked.locations()), (1, cells));
}

#[tokio::test]
async fn never_makes_up_values_past_the_horizon() {
    // A forecast of 30 hours only
    let (meteo, _) = fake_meteo(30, Duration::ZERO).await;
    let state = AppState::new(Region::default(), cache(&meteo, 9_000, None));
    let app = app(state);
    let plan = call_json(
        &app,
        post_json("/v1/route/days", &json!({ "points": common::climb() })),
    )
    .await;
    let until = plan["forecast_until"].as_str().expect("until").to_owned();
    // The third, fourth and fifth day are past it: no values anywhere, and said so
    for day in &plan["days"].as_array().expect("days")[2..] {
        for departure in day["departures"].as_array().expect("departures") {
            assert_eq!(departure["status"], "unavailable");
            assert_eq!(departure["reason"], "beyond_horizon");
            assert_eq!(departure["covered"], false);
            assert_eq!(departure["max_probability_pct"], Value::Null);
            assert_eq!(departure["rain_likely_from"], Value::Null);
            for place in departure["places"].as_array().expect("places") {
                assert_eq!(place["probability_pct"], Value::Null);
                assert_eq!(place["temperature_c"], Value::Null);
                assert_eq!(place["storm"], false);
            }
        }
    }
    // The cell's own hours end there too
    let (lon, lat) = (10.3, 44.0);
    let forecast = call_json(&app, get_json(&format!("/v1/forecast?lat={lat}&lon={lon}"))).await;
    let hours = forecast["hours"].as_array().expect("hours");
    assert_eq!(hours.last().map(|h| h["time"].clone()), Some(json!(until)));
}

#[tokio::test]
async fn each_user_has_a_daily_cap_on_new_cells() {
    let (meteo, asked) = fake_meteo(48, Duration::ZERO).await;
    // 3 new cells a day per user
    let cache = Arc::new(ForecastCache::new(
        Source::OpenMeteo(ForecastSource::try_new(&meteo).expect("client")),
        Calls::new(
            CallBudget::new(9_000, &Ledger::default()).with_user_limit(3),
            None,
        ),
        None,
    ));
    let cells = land_cells(6);
    let now = OffsetDateTime::now_utc();
    let alice = Some("alice");

    // Under the cap, then exactly at it
    assert_eq!(cache.get(&cells[..2], now, alice).await.missing, None);
    assert_eq!(cache.get(&cells[2..3], now, alice).await.missing, None);
    assert_eq!(asked.locations(), 3);
    // Reads from the cache never count
    assert_eq!(cache.get(&cells[..3], now, alice).await.cells.len(), 3);
    assert_eq!(asked.locations(), 3);

    // Over it, no cache: nothing fetched, unavailable for budget
    let over = cache.get(&cells[3..4], now, alice).await;
    assert_eq!(over.missing, Some(Unavailable::Budget));
    assert!(over.cells.is_empty());
    assert_eq!(asked.locations(), 3);
    // Over it, with an outdated copy: served as kept, not fetched
    cache.insert(kept(cells[0], 4));
    let stale = cache.get(&cells[..1], now, alice).await;
    assert_eq!(stale.missing, None);
    assert!(stale.cells[&cells[0]].fetched_at < now - time::Duration::hours(3));
    assert_eq!(asked.locations(), 3);
    // Another user is unaffected. A route past their own cap: what fits is fetched, the rest is
    // missing for budget
    let extra = land_cells(7)[6];
    let bob = cache
        .get(&[cells[3], cells[4], cells[5], extra], now, Some("bob"))
        .await;
    assert_eq!(asked.locations(), 6, "bob's 3 new cells");
    assert_eq!(bob.cells.len(), 3);
    assert_eq!(bob.missing, Some(Unavailable::Budget));

    // Cells already cached are free for anyone; the background refresh is charged to nobody
    let carol = cache.get(&cells[3..4], now, Some("carol")).await;
    assert_eq!(carol.cells.len(), 1, "already cached by bob: free");
    assert!(cache.refresh_hot(now + time::Duration::minutes(175)).await > 0);
    let usage = cache.usage().await;
    assert_eq!(usage.calls.users, 2, "alice and bob; carol fetched nothing");
    assert_eq!(usage.calls.user_limit, 3);
    assert_eq!(
        cache.get(&[extra], now, alice).await.missing,
        Some(Unavailable::Budget),
        "alice is still over her cap after the refresh"
    );
}
