//! Tracks API against a real PostGIS database (`aret-testing`).

use std::sync::Arc;

use aret_auth::testing::TestKeys;
use aret_tracks::AppState;
use axum::Router;
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use aret_testing::TestDb;

/// The API wired to a test database, with users whose tokens it accepts.
struct TestApi {
    router: Router,
    keys: TestKeys,
}

impl TestApi {
    fn new(db: &TestDb) -> Self {
        let keys = TestKeys::generate("test-key");
        let state = AppState {
            pool: db.pool.clone(),
            verifier: Arc::new(keys.verifier()),
        };
        Self {
            router: aret_tracks::router(state),
            keys,
        }
    }

    /// Sends a request as `user` (a Kratos identity id), or anonymously with `None`.
    async fn send(
        &self,
        user: Option<Uuid>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(user) = user {
            request = request.header(
                AUTHORIZATION,
                format!("Bearer {}", self.keys.token_for(&user.to_string())),
            );
        }
        let request = match body {
            Some(json) => request
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(json.to_string())),
            None => request.body(Body::empty()),
        }
        .expect("a valid request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router never fails");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("readable body");
        let json: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, json)
    }
}

impl TestApi {
    /// Sends a raw body (e.g. a GPX file) as `user`; returns status, content type and body bytes.
    async fn send_raw(
        &self,
        user: Uuid,
        method: &str,
        uri: &str,
        body: Vec<u8>,
    ) -> (StatusCode, String, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                AUTHORIZATION,
                format!("Bearer {}", self.keys.token_for(&user.to_string())),
            )
            .header(CONTENT_TYPE, "application/gpx+xml")
            .body(Body::from(body))
            .expect("a valid request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router never fails");
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .map(|value| value.to_str().expect("ASCII header").to_owned())
            .unwrap_or_default();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("readable body");
        (status, content_type, bytes.to_vec())
    }
}

const SAMPLE_GPX: &[u8] = include_bytes!("fixtures/sample.gpx");

/// A short climb near Pania della Croce: 3 points, 0.009° north (~1 km), +20 m, 10 minutes.
fn hike(id: Uuid, start_minute: u32) -> Value {
    let at = |minute: u32| format!("2026-08-01T08:{:02}:00Z", start_minute + minute);
    json!({
        "id": id,
        "title": "Test hike",
        "points": [
            { "lat": 44.000, "lon": 10.30, "ele": 1000.0, "time": at(0) },
            { "lat": 44.0045, "lon": 10.30, "ele": 1010.0, "time": at(5) },
            { "lat": 44.009, "lon": 10.30, "ele": 1020.0, "time": at(10) },
        ],
    })
}

#[tokio::test]
async fn saves_a_track_with_server_side_stats() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let user = Uuid::new_v4();
    let id = Uuid::new_v4();

    let (status, track) = api
        .send(Some(user), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;

    assert_eq!(status, StatusCode::CREATED, "{track}");
    assert_eq!(track["id"], json!(id));
    assert_eq!(track["point_count"], 3);
    assert_eq!(track["ascent_m"], 20.0);
    assert_eq!(track["started_at"], "2026-08-01T08:00:00Z");
    let distance = track["distance_m"].as_f64().unwrap();
    assert!(
        (995.0..1005.0).contains(&distance),
        "0.009° of latitude ≈ 1 km, got {distance}"
    );
    db.drop_database().await;
}

#[tokio::test]
async fn saving_the_same_id_again_is_idempotent() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, other_user, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    let (first, created) = api
        .send(Some(user), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;
    let (retry, again) = api
        .send(Some(user), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;
    let (stolen, _) = api
        .send(Some(other_user), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;

    assert_eq!(first, StatusCode::CREATED);
    assert_eq!(
        retry,
        StatusCode::OK,
        "a retried upload returns the stored track"
    );
    assert_eq!(again, created);
    assert_eq!(stolen, StatusCode::CONFLICT);
    let (_, page) = api.send(Some(user), "GET", "/v1/tracks", None).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "no duplicate");
    db.drop_database().await;
}

#[tokio::test]
async fn returns_the_points_to_their_owner_only() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (owner, stranger, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    api.send(Some(owner), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;

    let (status, track) = api
        .send(Some(owner), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        track["points"],
        hike(id, 0)["points"],
        "points round-trip exactly"
    );

    let (status, _) = api
        .send(Some(stranger), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "other users' tracks look nonexistent"
    );
    db.drop_database().await;
}

#[tokio::test]
async fn lists_newest_first_with_a_cursor() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let user = Uuid::new_v4();
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    for (minute, id) in [0, 20, 40].into_iter().zip(&ids) {
        api.send(Some(user), "POST", "/v1/tracks", Some(hike(*id, minute)))
            .await;
    }

    let (_, first) = api
        .send(Some(user), "GET", "/v1/tracks?limit=2", None)
        .await;
    assert_eq!(first["items"][0]["id"], json!(ids[2]), "newest first");
    assert_eq!(first["items"][1]["id"], json!(ids[1]));
    let cursor = first["next_cursor"].as_str().expect("more pages");

    let (_, second) = api
        .send(
            Some(user),
            "GET",
            &format!("/v1/tracks?limit=2&cursor={cursor}"),
            None,
        )
        .await;
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["id"], json!(ids[0]));
    assert!(second.get("next_cursor").is_none(), "last page");
    db.drop_database().await;
}

#[tokio::test]
async fn rejects_invalid_requests() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let user = Uuid::new_v4();
    let mut one_point = hike(Uuid::new_v4(), 0);
    one_point["points"].as_array_mut().unwrap().truncate(1);

    let (status, problem) = api
        .send(Some(user), "POST", "/v1/tracks", Some(one_point))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        problem["detail"],
        "a track needs between 2 and 100000 points"
    );

    let (status, _) = api
        .send(None, "POST", "/v1/tracks", Some(hike(Uuid::new_v4(), 0)))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no token");

    let (status, _) = api
        .send(Some(user), "GET", "/v1/tracks?cursor=garbage", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    db.drop_database().await;
}

#[tokio::test]
async fn imports_a_gpx_file_idempotently() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let uri = format!("/v1/tracks/gpx?id={id}");

    let (status, _, body) = api.send_raw(user, "POST", &uri, SAMPLE_GPX.to_vec()).await;
    let track: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::CREATED, "{track}");
    assert_eq!(track["title"], "Sample climb to the ridge");
    assert_eq!(track["point_count"], 6);
    assert_eq!(
        track["ascent_m"], 60.0,
        "1100 → 1160 m, the gap at 1124 interpolated"
    );
    let distance = track["distance_m"].as_f64().unwrap();
    assert!(
        (495.0..505.0).contains(&distance),
        "5 steps of 0.0009° ≈ 500 m, got {distance}"
    );

    let (retry, _, _) = api.send_raw(user, "POST", &uri, SAMPLE_GPX.to_vec()).await;
    assert_eq!(retry, StatusCode::OK, "same id again: no duplicate");
    db.drop_database().await;
}

#[tokio::test]
async fn exports_a_track_as_gpx() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let uri = format!("/v1/tracks/gpx?id={id}&title=Renamed");
    api.send_raw(user, "POST", &uri, SAMPLE_GPX.to_vec()).await;

    let (status, content_type, gpx) = api
        .send_raw(user, "GET", &format!("/v1/tracks/{id}/gpx"), Vec::new())
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/gpx+xml");
    let reimported = aret_tracks::gpx_format::parse_track(&gpx).unwrap();
    assert_eq!(
        reimported.title, "Renamed",
        "?title= overrides the file's name"
    );
    assert_eq!(reimported.points.len(), 6);
    let (status, _, _) = api
        .send_raw(
            Uuid::new_v4(),
            "GET",
            &format!("/v1/tracks/{id}/gpx"),
            Vec::new(),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "other users can't download it"
    );
    db.drop_database().await;
}

#[tokio::test]
async fn rejects_broken_gpx_uploads() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let user = Uuid::new_v4();
    let uri = format!("/v1/tracks/gpx?id={}", Uuid::new_v4());

    let (status, _, body) = api
        .send_raw(user, "POST", &uri, b"<html>no</html>".to_vec())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let problem: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(problem["detail"], "not a valid GPX file");

    let (status, _, _) = api
        .send_raw(user, "POST", "/v1/tracks/gpx", SAMPLE_GPX.to_vec())
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the id query parameter is required"
    );
    db.drop_database().await;
}

// ---- account deletion (aret-backend#13)

/// Number of tracks `owner` has in the database.
async fn track_count(db: &TestDb, owner: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM tracks WHERE owner_id = $1")
        .bind(owner)
        .fetch_one(&db.pool)
        .await
        .expect("count tracks")
}

/// `purge.completed` events waiting in the outbox.
async fn purge_confirmations(db: &TestDb) -> Vec<Value> {
    sqlx::query_scalar("SELECT payload FROM outbox WHERE subject = 'aret.purge.completed'")
        .fetch_all(&db.pool)
        .await
        .expect("read outbox")
}

#[tokio::test]
async fn purging_a_deleted_user_removes_only_their_tracks() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (leaving, staying) = (Uuid::new_v4(), Uuid::new_v4());
    for minute in [0, 20] {
        let (status, _) = api
            .send(
                Some(leaving),
                "POST",
                "/v1/tracks",
                Some(hike(Uuid::new_v4(), minute)),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let kept = Uuid::new_v4();
    let (status, _) = api
        .send(Some(staying), "POST", "/v1/tracks", Some(hike(kept, 0)))
        .await;
    assert_eq!(status, StatusCode::CREATED);

    assert_eq!(
        aret_tracks::store::purge_user(&db.pool, leaving)
            .await
            .expect("purge"),
        2
    );
    assert_eq!(track_count(&db, leaving).await, 0);
    assert_eq!(track_count(&db, staying).await, 1);

    // The confirmation for identity-svc, queued in the same transaction
    let confirmations = purge_confirmations(&db).await;
    assert_eq!(confirmations.len(), 1);
    assert_eq!(confirmations[0]["type"], "purge_completed");
    assert_eq!(confirmations[0]["service"], "tracks");
    assert_eq!(confirmations[0]["user_id"], json!(leaving));

    // user.deleted delivered again: nothing more to delete, no second confirmation
    assert_eq!(
        aret_tracks::store::purge_user(&db.pool, leaving)
            .await
            .expect("purge"),
        0
    );
    assert_eq!(purge_confirmations(&db).await.len(), 1);

    // The deleted user's token is valid a few more minutes, but nothing can be saved or found
    let (status, _) = api
        .send(
            Some(leaving),
            "POST",
            "/v1/tracks",
            Some(hike(Uuid::new_v4(), 40)),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, page) = api.send(Some(leaving), "GET", "/v1/tracks", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"], json!([]));
    assert_eq!(track_count(&db, leaving).await, 0);
    db.drop_database().await;
}

/// Uploads still in flight while the purge runs (the app syncing at the moment of deletion) never
/// leave a track behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_racing_the_purge_leave_nothing_behind() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = Arc::new(TestApi::new(&db));
    let user = Uuid::new_v4();

    let mut tasks = tokio::task::JoinSet::new();
    for minute in 0..20 {
        let api = Arc::clone(&api);
        tasks.spawn(async move {
            let (status, _) = api
                .send(
                    Some(user),
                    "POST",
                    "/v1/tracks",
                    Some(hike(Uuid::new_v4(), minute)),
                )
                .await;
            assert!(
                status == StatusCode::CREATED || status == StatusCode::UNAUTHORIZED,
                "unexpected {status}"
            );
        });
    }
    let pool = db.pool.clone();
    tasks.spawn(async move {
        aret_tracks::store::purge_user(&pool, user)
            .await
            .expect("purge");
    });
    while let Some(result) = tasks.join_next().await {
        result.expect("task finished");
    }

    assert_eq!(track_count(&db, user).await, 0);
    db.drop_database().await;
}

// ---- live tracks: batched points, breaks, completed flag

/// A fix at 08:`minute` on 2026-08-01, `step` × 0.0045° (~500 m) north of the start.
fn fix(minute: u32, step: f64, ele: Option<f64>) -> Value {
    let mut point = json!({
        "time": format!("2026-08-01T08:{minute:02}:00Z"),
        "lat": 44.0 + step * 0.0045,
        "lon": 10.30,
        "speed": 1.2,
    });
    if let Some(ele) = ele {
        point["ele"] = json!(ele);
    }
    point
}

fn points_uri(id: Uuid) -> String {
    format!("/v1/tracks/{id}/points")
}

/// Number of `table` rows of track `id`.
async fn row_count(db: &TestDb, table: &str, id: Uuid) -> i64 {
    let query = match table {
        "track_points" => "SELECT count(*) FROM track_points WHERE track_id = $1",
        _ => "SELECT count(*) FROM track_breaks WHERE track_id = $1",
    };
    sqlx::query_scalar(query)
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .expect("count rows")
}

#[tokio::test]
async fn the_first_batch_creates_a_live_track() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());

    let first = json!({
        "title": " Pania ",
        "route": { "kind": "tour", "ref": "pania-della-croce" },
        "points": [fix(0, 0.0, Some(1000.0))],
    });
    let (status, track) = api
        .send(Some(user), "POST", &points_uri(id), Some(first))
        .await;
    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["id"], json!(id));
    assert_eq!(track["title"], "Pania");
    assert_eq!(track["completed"], false);
    assert_eq!(
        track["route"],
        json!({ "kind": "tour", "ref": "pania-della-croce" })
    );
    assert_eq!(track["point_count"], 1);
    assert_eq!(track["distance_m"], 0.0, "one point, no line yet");
    assert_eq!(track["break_count"], 0);

    let second = json!({
        "title": "ignored after creation",
        "route": { "kind": "plan", "ref": "" },
        "points": [fix(5, 1.0, Some(1010.0)), fix(10, 2.0, Some(1020.0))],
    });
    let (status, track) = api
        .send(Some(user), "POST", &points_uri(id), Some(second))
        .await;
    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["title"], "Pania");
    assert_eq!(track["route"]["kind"], "tour");
    assert_eq!(track["point_count"], 3);
    assert_eq!(track["ascent_m"], 20.0);
    assert_eq!(track["ended_at"], "2026-08-01T08:10:00Z");
    let distance = track["distance_m"].as_f64().unwrap();
    assert!(
        (995.0..1005.0).contains(&distance),
        "≈ 1 km, got {distance}"
    );
    db.drop_database().await;
}

#[tokio::test]
async fn resending_a_batch_changes_nothing() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let batch = json!({
        "points": [fix(0, 0.0, Some(1000.0)), fix(5, 1.0, Some(1010.0))],
        "breaks": [{ "started_at": "2026-08-01T08:06:00Z", "ended_at": null, "lat": 44.0, "lon": 10.3 }],
    });

    let (_, first) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch.clone()))
        .await;
    let (status, again) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(again, first);
    assert_eq!(again["point_count"], 2);
    assert_eq!(again["break_count"], 1);
    assert_eq!(row_count(&db, "track_points", id).await, 2);
    db.drop_database().await;
}

#[tokio::test]
async fn out_of_order_batches_are_kept_in_time_order() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let later = json!({ "points": [fix(10, 2.0, Some(1020.0)), fix(5, 1.0, Some(1010.0))] });
    let earlier = json!({ "points": [fix(0, 0.0, Some(1000.0))] });

    api.send(Some(user), "POST", &points_uri(id), Some(later))
        .await;
    let (status, track) = api
        .send(Some(user), "POST", &points_uri(id), Some(earlier))
        .await;

    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["started_at"], "2026-08-01T08:00:00Z");
    assert_eq!(track["ascent_m"], 20.0, "climb computed in time order");
    let (_, detail) = api
        .send(Some(user), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    let times: Vec<&str> = detail["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| point["time"].as_str().unwrap())
        .collect();
    assert_eq!(
        times,
        [
            "2026-08-01T08:00:00Z",
            "2026-08-01T08:05:00Z",
            "2026-08-01T08:10:00Z"
        ]
    );
    assert_eq!(detail["points"][0]["speed"], 1.2);
    db.drop_database().await;
}

#[tokio::test]
async fn a_later_batch_closes_an_ongoing_break() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let open = json!({
        "points": [fix(0, 0.0, Some(1000.0))],
        "breaks": [{ "started_at": "2026-08-01T08:01:00Z", "ended_at": null, "lat": 44.0, "lon": 10.3 }],
    });
    // The night in the tent is over: only the break changes, no new point yet
    let closed = json!({
        "breaks": [{ "started_at": "2026-08-01T08:01:00Z", "ended_at": "2026-08-02T06:30:00Z", "lat": 44.0, "lon": 10.3 }],
    });

    api.send(Some(user), "POST", &points_uri(id), Some(open.clone()))
        .await;
    let (status, track) = api
        .send(Some(user), "POST", &points_uri(id), Some(closed))
        .await;
    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["break_count"], 1);

    // A retry of the first batch arriving late doesn't reopen the break
    api.send(Some(user), "POST", &points_uri(id), Some(open))
        .await;
    let (_, detail) = api
        .send(Some(user), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    assert_eq!(
        detail["breaks"],
        json!([{ "started_at": "2026-08-01T08:01:00Z", "ended_at": "2026-08-02T06:30:00Z", "lat": 44.0, "lon": 10.3 }])
    );
    db.drop_database().await;
}

#[tokio::test]
async fn completed_tracks_are_filtered_and_closed_to_new_points() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, live, uploaded) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let batch = json!({ "points": [fix(30, 0.0, Some(1000.0))] });
    api.send(Some(user), "POST", &points_uri(live), Some(batch.clone()))
        .await;
    let (_, whole) = api
        .send(Some(user), "POST", "/v1/tracks", Some(hike(uploaded, 0)))
        .await;
    assert_eq!(whole["completed"], true, "whole uploads are completed");
    assert_eq!(whole["route"], Value::Null);

    let (_, resumable) = api
        .send(Some(user), "GET", "/v1/tracks?completed=false", None)
        .await;
    assert_eq!(resumable["items"].as_array().unwrap().len(), 1);
    assert_eq!(resumable["items"][0]["id"], json!(live));

    let finish = json!({ "completed": true, "title": "Done" });
    let (status, track) = api
        .send(
            Some(user),
            "PATCH",
            &format!("/v1/tracks/{live}"),
            Some(finish),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["completed"], true);
    assert_eq!(track["title"], "Done");
    let (_, resumable) = api
        .send(Some(user), "GET", "/v1/tracks?completed=false", None)
        .await;
    assert_eq!(resumable["items"], json!([]));
    let (_, finished) = api
        .send(Some(user), "GET", "/v1/tracks?completed=true", None)
        .await;
    assert_eq!(finished["items"].as_array().unwrap().len(), 2);

    let more = json!({ "points": [fix(35, 1.0, Some(1000.0))] });
    let (status, _) = api
        .send(Some(user), "POST", &points_uri(live), Some(more.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(row_count(&db, "track_points", live).await, 1);

    let resume = json!({ "completed": false });
    let (_, track) = api
        .send(
            Some(user),
            "PATCH",
            &format!("/v1/tracks/{live}"),
            Some(resume),
        )
        .await;
    assert_eq!(track["title"], "Done", "title kept when absent");
    let (status, track) = api
        .send(Some(user), "POST", &points_uri(live), Some(more))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(track["point_count"], 2);

    let (status, _) = api
        .send(
            Some(user),
            "PATCH",
            &format!("/v1/tracks/{}", Uuid::new_v4()),
            Some(json!({ "completed": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    db.drop_database().await;
}

#[tokio::test]
async fn rejects_invalid_batches() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let open_break =
        json!({ "started_at": "2026-08-01T08:01:00Z", "ended_at": null, "lat": 44.0, "lon": 10.3 });
    let mut bad_lat = fix(0, 0.0, None);
    bad_lat["lat"] = json!(91.0);
    let mut bad_speed = fix(0, 0.0, None);
    bad_speed["speed"] = json!(-1.0);
    let bad_ele = fix(0, 0.0, Some(20_000.0));
    let mut future = fix(0, 0.0, None);
    future["time"] = json!("2999-01-01T00:00:00Z");
    let too_many: Vec<Value> = (0..5_001).map(|_| fix(0, 0.0, None)).collect();

    for (batch, detail) in [
        (
            json!({ "points": [bad_lat] }),
            "point 0 has an invalid latitude, longitude, elevation or speed",
        ),
        (
            json!({ "points": [bad_speed] }),
            "point 0 has an invalid latitude, longitude, elevation or speed",
        ),
        (
            json!({ "points": [bad_ele] }),
            "point 0 has an invalid latitude, longitude, elevation or speed",
        ),
        (json!({ "points": [future] }), "point 0 is in the future"),
        (
            json!({ "points": too_many }),
            "a batch can have at most 5000 points",
        ),
        (
            json!({ "points": [fix(0, 0.0, None)], "breaks": [open_break, open_break] }),
            "break 1 has the same started_at as an earlier one",
        ),
        (
            json!({ "points": [fix(0, 0.0, None)], "route": { "kind": "trail", "ref": "" } }),
            "",
        ),
    ] {
        let (status, problem) = api
            .send(Some(user), "POST", &points_uri(id), Some(batch))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        if !detail.is_empty() {
            assert_eq!(problem["detail"], detail);
        }
    }
    assert_eq!(
        row_count(&db, "track_points", id).await,
        0,
        "nothing stored"
    );

    let (status, _) = api
        .send(
            Some(user),
            "POST",
            &points_uri(id),
            Some(json!({ "breaks": [{ "started_at": "2026-08-01T08:01:00Z", "ended_at": null, "lat": 44.0, "lon": 10.3 }] })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a batch without points can't create a track"
    );
    let (status, _) = api
        .send(None, "POST", &points_uri(id), Some(json!({ "points": [] })))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    db.drop_database().await;
}

#[tokio::test]
async fn stats_skip_points_without_elevation() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let batch = json!({
        "points": [
            fix(0, 0.0, Some(1000.0)),
            fix(5, 1.0, None),
            fix(10, 2.0, Some(1010.0)),
            fix(15, 3.0, None),
        ],
    });

    let (status, track) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;

    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["ascent_m"], 10.0, "missing elevations are not 0 m");
    assert_eq!(track["descent_m"], 0.0);
    let distance = track["distance_m"].as_f64().unwrap();
    assert!(
        (1495.0..1505.0).contains(&distance),
        "≈ 1.5 km, got {distance}"
    );
    let (_, detail) = api
        .send(Some(user), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    assert!(
        detail["points"][1].get("ele").is_none(),
        "no invented elevation"
    );
    assert_eq!(detail["points"][2]["ele"], 1010.0);
    let (status, _, _) = api
        .send_raw(user, "GET", &format!("/v1/tracks/{id}/gpx"), Vec::new())
        .await;
    assert_eq!(status, StatusCode::OK, "exports without elevation");
    db.drop_database().await;
}

#[tokio::test]
async fn live_tracks_belong_to_their_owner_only() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (owner, stranger, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let batch = json!({ "points": [fix(0, 0.0, Some(1000.0))] });
    api.send(Some(owner), "POST", &points_uri(id), Some(batch))
        .await;

    let more = json!({ "points": [fix(5, 1.0, Some(1000.0))] });
    let (status, _) = api
        .send(Some(stranger), "POST", &points_uri(id), Some(more))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another user's id");
    let (status, _) = api
        .send(
            Some(stranger),
            "PATCH",
            &format!("/v1/tracks/{id}"),
            Some(json!({ "completed": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, page) = api
        .send(Some(stranger), "GET", "/v1/tracks?completed=false", None)
        .await;
    assert_eq!(page["items"], json!([]));
    let (_, track) = api
        .send(Some(owner), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    assert_eq!(track["point_count"], 1, "untouched");
    assert_eq!(track["completed"], false);
    db.drop_database().await;
}

#[tokio::test]
async fn purging_a_user_removes_their_points_and_breaks() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    let batch = json!({
        "points": [fix(0, 0.0, Some(1000.0)), fix(5, 1.0, None)],
        "breaks": [{ "started_at": "2026-08-01T08:01:00Z", "ended_at": null, "lat": 44.0, "lon": 10.3 }],
    });
    api.send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;
    assert_eq!(row_count(&db, "track_points", id).await, 2);

    aret_tracks::store::purge_user(&db.pool, user)
        .await
        .expect("purge");

    assert_eq!(row_count(&db, "track_points", id).await, 0);
    assert_eq!(row_count(&db, "track_breaks", id).await, 0);
    let (status, _) = api
        .send(
            Some(user),
            "POST",
            &points_uri(id),
            Some(json!({ "points": [fix(10, 2.0, None)] })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "deleted account");
    db.drop_database().await;
}

/// Tracks saved before migration 0003 keep their points, and become completed.
#[tokio::test]
async fn migration_moves_existing_points_into_their_table() {
    let before_live_tracks = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(aret_tracks::db::MIGRATOR.migrations[..2].to_vec()),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let Some(db) = TestDb::try_create(&before_live_tracks).await else {
        return;
    };
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO tracks (id, owner_id, title, started_at, ended_at, distance_m, ascent_m, \
                             descent_m, point_count, geom) \
         VALUES ($1, $2, 'Old', '2026-08-01T08:00:00Z', '2026-08-01T08:00:01.5Z', 111, 2.5, 0, 2, \
                 ST_GeomFromText('LINESTRING ZM (10.3 44.0 1000 1785571200, \
                                                 10.3 44.001 1002.5 1785571201.5)', 4326))",
    )
    .bind(id)
    .bind(user)
    .execute(&db.pool)
    .await
    .expect("insert an old track");

    aret_tracks::db::migrate(&db.pool).await.expect("migrate");

    let api = TestApi::new(&db);
    let (status, track) = api
        .send(Some(user), "GET", &format!("/v1/tracks/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{track}");
    assert_eq!(track["completed"], true);
    assert_eq!(track["route"], Value::Null);
    assert_eq!(track["breaks"], json!([]));
    assert_eq!(
        track["points"],
        json!([
            { "time": "2026-08-01T08:00:00Z", "lat": 44.0, "lon": 10.3, "ele": 1000.0 },
            { "time": "2026-08-01T08:00:01.5Z", "lat": 44.001, "lon": 10.3, "ele": 1002.5 },
        ])
    );
    db.drop_database().await;
}

// ---- deleting a track (aret-app#63)

fn track_uri(id: Uuid) -> String {
    format!("/v1/tracks/{id}")
}

/// Tombstones of deleted tracks in the database.
async fn tombstone_count(db: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM deleted_tracks")
        .fetch_one(&db.pool)
        .await
        .expect("count tombstones")
}

/// A live track of `user` with two points and a break.
async fn live_track(api: &TestApi, user: Uuid, id: Uuid) {
    let batch = json!({
        "points": [fix(0, 0.0, Some(1000.0)), fix(5, 1.0, Some(1010.0))],
        "breaks": [{ "started_at": "2026-08-01T08:01:00Z", "ended_at": null, "lat": 44.0, "lon": 10.3 }],
    });
    let (status, body) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_owner_deletes_a_track_with_its_points_and_breaks() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    // Not completed: the owner may delete a hike still in progress
    live_track(&api, user, id).await;
    assert_eq!(row_count(&db, "track_breaks", id).await, 1);

    let (status, body) = api.send(Some(user), "DELETE", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(body, Value::Null);
    assert_eq!(track_count(&db, user).await, 0);
    assert_eq!(row_count(&db, "track_points", id).await, 0);
    assert_eq!(row_count(&db, "track_breaks", id).await, 0);
    let (status, _) = api.send(Some(user), "GET", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, page) = api.send(Some(user), "GET", "/v1/tracks", None).await;
    assert_eq!(page["items"], json!([]));

    // A retry after a lost answer
    let (status, _) = api.send(Some(user), "DELETE", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(tombstone_count(&db).await, 1);

    let (status, _) = api.send(None, "DELETE", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    db.drop_database().await;
}

#[tokio::test]
async fn nobody_can_delete_or_probe_another_users_track() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (owner, stranger, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (status, _) = api
        .send(Some(owner), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let theirs = api
        .send(Some(stranger), "DELETE", &track_uri(id), None)
        .await;
    let unknown = api
        .send(Some(stranger), "DELETE", &track_uri(Uuid::new_v4()), None)
        .await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND);
    assert_eq!(
        theirs, unknown,
        "the same answer: no hint that the id exists"
    );
    assert_eq!(track_count(&db, owner).await, 1, "untouched");

    let (status, _) = api.send(Some(owner), "DELETE", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let after = api
        .send(Some(stranger), "DELETE", &track_uri(id), None)
        .await;
    assert_eq!(after, unknown, "nor that it was deleted");
    // Another user's deleted id stays taken, answered as before the deletion
    let (status, _) = api
        .send(Some(stranger), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = api
        .send(
            Some(stranger),
            "POST",
            &points_uri(id),
            Some(json!({ "points": [fix(0, 0.0, None)] })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = api
        .send(
            Some(stranger),
            "PATCH",
            &track_uri(id),
            Some(json!({ "completed": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(track_count(&db, stranger).await, 0);
    db.drop_database().await;
}

#[tokio::test]
async fn late_writes_never_bring_a_deleted_track_back() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    live_track(&api, user, id).await;
    let (status, _) = api.send(Some(user), "DELETE", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let late_batch = json!({ "points": [fix(10, 2.0, None)] });
    let (status, problem) = api
        .send(Some(user), "POST", &points_uri(id), Some(late_batch))
        .await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(problem["status"], 410);
    assert_eq!(problem["detail"], "this track was deleted");
    let (status, _) = api
        .send(Some(user), "POST", "/v1/tracks", Some(hike(id, 0)))
        .await;
    assert_eq!(status, StatusCode::GONE, "whole upload");
    let (status, _) = api
        .send(
            Some(user),
            "PATCH",
            &track_uri(id),
            Some(json!({ "completed": true, "title": "Renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::GONE, "rename or finish");
    let (status, content_type, _) = api
        .send_raw(
            user,
            "POST",
            &format!("/v1/tracks/gpx?id={id}"),
            SAMPLE_GPX.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::GONE, "GPX import");
    assert_eq!(content_type, "application/problem+json");

    assert_eq!(track_count(&db, user).await, 0);
    assert_eq!(row_count(&db, "track_points", id).await, 0);
    db.drop_database().await;
}

/// Batches still in flight while the owner deletes the track (the phone syncing at that moment)
/// never leave anything behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batches_racing_a_deletion_leave_nothing_behind() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = Arc::new(TestApi::new(&db));
    let (user, id) = (Uuid::new_v4(), Uuid::new_v4());
    live_track(&api, user, id).await;

    let mut tasks = tokio::task::JoinSet::new();
    for minute in 10..30 {
        let api = Arc::clone(&api);
        tasks.spawn(async move {
            let batch = json!({ "points": [fix(minute, 2.0, None)] });
            let (status, _) = api
                .send(Some(user), "POST", &points_uri(id), Some(batch))
                .await;
            assert!(
                status == StatusCode::OK || status == StatusCode::GONE,
                "unexpected {status}"
            );
        });
    }
    let deleter = Arc::clone(&api);
    tasks.spawn(async move {
        let (status, _) = deleter
            .send(Some(user), "DELETE", &track_uri(id), None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    });
    while let Some(result) = tasks.join_next().await {
        result.expect("task finished");
    }

    assert_eq!(track_count(&db, user).await, 0);
    assert_eq!(row_count(&db, "track_points", id).await, 0);
    db.drop_database().await;
}

#[tokio::test]
async fn tombstones_go_with_the_account_and_expire() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (leaving, staying) = (Uuid::new_v4(), Uuid::new_v4());
    let (old, recent, leaving_track) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (user, id) in [(staying, old), (staying, recent), (leaving, leaving_track)] {
        live_track(&api, user, id).await;
        let (status, _) = api.send(Some(user), "DELETE", &track_uri(id), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert_eq!(tombstone_count(&db).await, 3);

    aret_tracks::store::purge_user(&db.pool, leaving)
        .await
        .expect("purge");
    assert_eq!(
        tombstone_count(&db).await,
        2,
        "the account's tombstones go with it"
    );

    sqlx::query("UPDATE deleted_tracks SET deleted_at = now() - interval '91 days' WHERE id = $1")
        .bind(old)
        .execute(&db.pool)
        .await
        .expect("age a tombstone");
    let expired = aret_tracks::store::expire_tombstones(&db.pool)
        .await
        .expect("expire");
    assert_eq!(expired, 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM deleted_tracks")
        .fetch_all(&db.pool)
        .await
        .expect("read tombstones");
    assert_eq!(left, vec![recent]);
    db.drop_database().await;
}

// ---- preview line for the cards (aret-app: hikes only on the account)

/// `preview` of each track in the first page of `user`'s list, newest first.
async fn listed_previews(api: &TestApi, user: Uuid) -> Vec<Value> {
    let (status, page) = api.send(Some(user), "GET", "/v1/tracks", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item.get("preview").cloned().unwrap_or(Value::Null))
        .collect()
}

#[tokio::test]
async fn the_preview_follows_the_appended_points_for_the_owner_only() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    let (user, stranger, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    // One point: no line yet, so no preview
    let batch = json!({ "points": [fix(0, 0.0, Some(1000.0))] });
    let (status, summary) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert!(summary.get("preview").is_none(), "{summary}");
    assert_eq!(listed_previews(&api, user).await, vec![Value::Null]);

    let batch = json!({ "points": [fix(5, 1.0, None), fix(10, 2.0, Some(1020.0))] });
    let (status, summary) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    // Three fixes in a straight line: its two ends
    assert_eq!(summary["preview"], json!([[10.3, 44.0], [10.3, 44.009]]));
    // A turn east: the corner stays
    let turn = json!({ "time": "2026-08-01T08:15:00Z", "lat": 44.009, "lon": 10.31 });
    let batch = json!({ "points": [turn] });
    let (status, summary) = api
        .send(Some(user), "POST", &points_uri(id), Some(batch))
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    let expected = json!([[10.3, 44.0], [10.3, 44.009], [10.31, 44.009]]);
    assert_eq!(summary["preview"], expected);
    assert_eq!(listed_previews(&api, user).await, vec![expected.clone()]);
    let (_, detail) = api.send(Some(user), "GET", &track_uri(id), None).await;
    assert_eq!(detail["preview"], expected);

    assert!(listed_previews(&api, stranger).await.is_empty());
    let (status, _) = api.send(Some(stranger), "GET", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The preview is a column of the track: deleting the track removes it
    let (status, _) = api.send(Some(user), "DELETE", &track_uri(id), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(listed_previews(&api, user).await.is_empty());
    db.drop_database().await;
}

/// Saves a completed track of `user` with `points` as (lon, lat), one a second; returns its summary.
async fn saved_track(api: &TestApi, user: Uuid, points: &[(f64, f64)]) -> Value {
    let points: Vec<Value> = (0_u32..)
        .zip(points)
        .map(|(second, (lon, lat))| {
            json!({
                "lat": lat,
                "lon": lon,
                "ele": 1000.0,
                "time": format!(
                    "2026-08-01T{:02}:{:02}:{:02}Z",
                    8 + second / 3600,
                    second / 60 % 60,
                    second % 60
                ),
            })
        })
        .collect();
    let body = json!({ "id": Uuid::new_v4(), "points": points });
    let (status, summary) = api.send(Some(user), "POST", "/v1/tracks", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{summary}");
    summary
}

#[tokio::test]
async fn the_preview_keeps_every_corner_of_switchbacks() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    // 10 legs of ~110 m up and down a slope, ~24 m apart, a fix every ~11 m along each leg
    let corner = |leg: u32| {
        (
            10.3 + f64::from(leg) * 0.0003,
            44.0 + f64::from(leg % 2) * 0.001,
        )
    };
    let mut points: Vec<(f64, f64)> = Vec::new();
    for leg in 0..10 {
        let ((lon_from, lat_from), (lon_to, lat_to)) = (corner(leg), corner(leg + 1));
        for step in 0..10 {
            let along = f64::from(step) / 10.0;
            points.push((
                lon_from + (lon_to - lon_from) * along,
                lat_from + (lat_to - lat_from) * along,
            ));
        }
    }
    points.push(corner(10));

    let summary = saved_track(&api, Uuid::new_v4(), &points).await;
    let corners: Vec<Value> = (0..=10)
        .map(|leg| {
            let (lon, lat) = corner(leg);
            json!([(lon * 1e5).round() / 1e5, lat])
        })
        .collect();
    assert_eq!(summary["preview"], json!(corners));
    db.drop_database().await;
}

#[tokio::test]
async fn a_straight_line_collapses_to_its_two_ends() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    // 5,000 fixes along a diagonal of ~6 km
    let points: Vec<(f64, f64)> = (0..5_000)
        .map(|index| {
            let index = f64::from(index);
            (10.3 + index * 0.000_003_333, 44.0 + index * 0.000_011_111)
        })
        .collect();

    let summary = saved_track(&api, Uuid::new_v4(), &points).await;
    // 4,999 × 0.000003333 = 0.016661667, 4,999 × 0.000011111 = 0.055543889: 5 decimals
    assert_eq!(
        summary["preview"],
        json!([[10.3, 44.0], [10.31666, 44.05554]])
    );
    db.drop_database().await;
}

#[tokio::test]
async fn the_preview_is_capped_with_both_ends() {
    let Some(db) = TestDb::try_create(&aret_tracks::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db);
    // 2,000 fixes, each one a corner (~80 m left and right): nothing to simplify
    let points: Vec<(f64, f64)> = (0_u32..2_000)
        .map(|index| {
            (
                10.3 + f64::from(index % 2) * 0.001,
                44.0 + f64::from(index) * 0.0001,
            )
        })
        .collect();

    let summary = saved_track(&api, Uuid::new_v4(), &points).await;
    let preview = summary["preview"].as_array().expect("a preview");
    assert_eq!(preview.len(), aret_tracks::model::MAX_PREVIEW_POINTS);
    assert_eq!(preview[0], json!([10.3, 44.0]));
    assert_eq!(preview[999], json!([10.301, 44.1999]));
    db.drop_database().await;
}

/// Tracks stored before migration 0005 get their preview from the migration.
#[tokio::test]
async fn migration_fills_the_preview_of_existing_tracks() {
    let before_previews = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(aret_tracks::db::MIGRATOR.migrations[..4].to_vec()),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let Some(db) = TestDb::try_create(&before_previews).await else {
        return;
    };
    let (user, id, single) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO tracks (id, owner_id, started_at, ended_at, distance_m, ascent_m, descent_m, \
                             point_count, geom) \
         VALUES ($1, $2, '2026-08-01T08:00:00Z', '2026-08-01T08:00:02Z', 222, 0, 0, 3, \
                 ST_GeomFromText('LINESTRING ZM (10.3 44.0 1000 1785571200, \
                                                 10.30100049 44.0010001 1000 1785571201, \
                                                 10.3 44.002 1000 1785571202)', 4326)), \
                ($3, $2, '2026-07-01T08:00:00Z', '2026-07-01T08:00:00Z', 0, 0, 0, 1, NULL)",
    )
    .bind(id)
    .bind(user)
    .bind(single)
    .execute(&db.pool)
    .await
    .expect("insert old tracks");

    aret_tracks::db::migrate(&db.pool).await.expect("migrate");

    let api = TestApi::new(&db);
    assert_eq!(
        listed_previews(&api, user).await,
        vec![
            json!([[10.3, 44.0], [10.301, 44.001], [10.3, 44.002]]),
            Value::Null
        ]
    );
    db.drop_database().await;
}
