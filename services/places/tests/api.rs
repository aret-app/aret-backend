//! places-svc against a real PostGIS database (`aret-testing`), with the Pania della Croce test
//! catalogue from aret-maps (`tests/fixtures/catalogue`, OpenStreetMap data, ODbL).

use std::path::PathBuf;
use std::sync::Arc;

use aret_auth::testing::TestKeys;
use aret_places::catalogue::{self, CatalogueError, Update};
use aret_testing::TestDb;
use axum::Router;
use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalogue")
}

/// A test database with the fixture catalogue loaded.
async fn loaded_db() -> Option<TestDb> {
    let db = TestDb::try_create(&aret_places::db::MIGRATOR).await?;
    assert_eq!(
        catalogue::update(&db.pool, &fixture()).await.expect("load"),
        Update::Loaded(32, 81)
    );
    Some(db)
}

/// The API with fresh test keys, and an `Authorization` header for a hiker logged in with them.
fn logged_in(pool: &PgPool) -> (Router, String) {
    let keys = TestKeys::generate("test-key");
    let router = aret_places::router(
        aret_places::AppState::new(pool.clone()),
        Arc::new(keys.verifier()),
    );
    let hiker = "0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
    (router, format!("Bearer {}", keys.token_for(hiker)))
}

async fn get(pool: &PgPool, uri: &str) -> (StatusCode, Vec<u8>) {
    let (router, login) = logged_in(pool);
    let request = Request::get(uri)
        .header(AUTHORIZATION, login)
        .body(Body::empty())
        .expect("valid request");
    let response = router.oneshot(request).await.expect("router never fails");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("readable body");
    (status, body.to_vec())
}

async fn get_json(pool: &PgPool, uri: &str) -> (StatusCode, Value) {
    let (status, body) = get(pool, uri).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn names(places: &Value) -> Vec<String> {
    places["places"]
        .as_array()
        .expect("places")
        .iter()
        .map(|p| p["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn answers_503_until_a_catalogue_is_loaded() {
    let Some(db) = TestDb::try_create(&aret_places::db::MIGRATOR).await else {
        return;
    };
    let (status, _) = get(&db.pool, "/v1/places?q=pania").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    db.drop_database().await;
}

#[tokio::test]
async fn loads_once_then_skips_an_unchanged_catalogue() {
    let Some(db) = loaded_db().await else { return };
    assert_eq!(
        catalogue::update(&db.pool, &fixture())
            .await
            .expect("check"),
        Update::Unchanged
    );
    let counts: (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM routes), (SELECT count(*) FROM places)")
            .fetch_one(&db.pool)
            .await
            .expect("count");
    // The fixture's 35 springs and drinking-water points are never loaded
    assert_eq!(counts, (32, 46));
    let water: i64 = sqlx::query_scalar("SELECT count(*) FROM places WHERE kind = 'water'")
        .fetch_one(&db.pool)
        .await
        .expect("count");
    assert_eq!(water, 0, "no water points");
    db.drop_database().await;
}

#[tokio::test]
async fn finds_places_despite_typos_case_and_accents() {
    let Some(db) = loaded_db().await else { return };

    let (status, exact) = get_json(&db.pool, "/v1/places?q=Pania%20della%20Croce").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&exact)[0], "Pania della Croce");
    assert_eq!(exact["places"][0]["kind"], "peak");
    assert_eq!(exact["places"][0]["id"], "node/3140315349");
    assert_eq!(exact["data"]["attribution"], "© OpenStreetMap contributors");
    assert_eq!(exact["data"]["license"], "ODbL-1.0");
    assert_eq!(
        exact["places"][0]["area"],
        serde_json::json!({
            "comune": "Stazzema",
            "province": "Lucca",
            "province_code": "LU",
            "region": "Toscana",
        }),
        "where it is, to tell same-named places apart"
    );

    // A typo and capitals
    let (_, typo) = get_json(&db.pool, "/v1/places?q=PANIA%20DELA%20CROCE").await;
    assert_eq!(names(&typo)[0], "Pania della Croce");

    // A word of the name finds all three Panias, peaks first
    let (_, word) = get_json(&db.pool, "/v1/places?q=pania").await;
    let found = names(&word);
    for pania in ["Pania della Croce", "Pania Secca", "Pania Verde"] {
        assert!(
            found.iter().any(|n| n == pania),
            "{pania} missing from {found:?}"
        );
    }
    assert_eq!(word["places"][0]["kind"], "peak");

    // Part of a hut's name, and a village with a typo
    let (_, hut) = get_json(&db.pool, "/v1/places?q=rifugio%20rossi").await;
    assert_eq!(names(&hut)[0], "Rifugio Enrico Rossi");
    let (_, village) = get_json(&db.pool, "/v1/places?q=fornovolaso").await;
    assert_eq!(names(&village)[0], "Fornovolasco");

    // Too short or too long
    let (status, _) = get_json(&db.pool, "/v1/places?q=p").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    db.drop_database().await;
}

#[tokio::test]
async fn a_comune_province_or_region_in_the_query_ranks_the_places_there_first() {
    let Some(db) = loaded_db().await else { return };
    // The fixture is all in Lucca, Toscana: move Pania Verde to La Spezia, Liguria
    sqlx::query(
        "UPDATE places SET comune = 'Levanto', province = 'La Spezia', \
            province_code = 'SP', region = 'Liguria' WHERE name = 'Pania Verde'",
    )
    .execute(&db.pool)
    .await
    .expect("update");
    let (_, plain) = get_json(&db.pool, "/v1/places?q=pania").await;
    assert_ne!(names(&plain)[0], "Pania Verde");
    for query in ["pania%20liguria", "pania%20SP", "pania%20LEVANT%C3%92"] {
        // Area words count towards the name match too: a long comune can push it below the
        // threshold, so this works with a few words of area
        let (_, ranked) = get_json(&db.pool, &format!("/v1/places?q={query}")).await;
        assert_eq!(names(&ranked)[0], "Pania Verde", "{query}");
        assert_eq!(ranked["places"][0]["area"]["province_code"], "SP");
    }
    db.drop_database().await;
}

/// Adds five peaks named "Monte Croce" (as in Tuscany, approximate positions) and a "Monte
/// Crocetta" next to Stazzema's.
async fn add_five_monte_croce(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO places (id, kind, type, name, searchable, ele, geom, comune, \
            province_code, region) \
         SELECT id, 'peak', 'peak', name, true, ele, ST_SetSRID(ST_MakePoint(lon, lat), 4326), \
            comune, code, 'Toscana' \
         FROM (VALUES \
            ('node/1', 'Monte Croce', 1314.0, 10.300, 44.000, 'Stazzema', 'LU'), \
            ('node/2', 'Monte Croce', 1527.0, 10.260, 44.110, 'Vagli Sotto', 'LU'), \
            ('node/3', 'Monte Croce', NULL, 10.180, 44.200, 'Casola in Lunigiana', 'MS'), \
            ('node/4', 'Monte Croce', NULL, 10.100, 44.080, 'Carrara', 'MS'), \
            ('node/5', 'Monte Croce', NULL, 12.140, 43.570, 'Sansepolcro', 'AR'), \
            ('node/6', 'Monte Crocetta', NULL, 10.301, 44.001, 'Stazzema', 'LU')) \
            AS v (id, name, ele, lon, lat, comune, code)",
    )
    .execute(pool)
    .await
    .expect("insert");
}

/// The comuni of the answer's places, in order.
fn comuni(places: &Value) -> Vec<String> {
    places["places"]
        .as_array()
        .expect("places")
        .iter()
        .map(|p| p["area"]["comune"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn near_puts_the_nearest_of_same_named_places_first() {
    let Some(db) = loaded_db().await else { return };
    add_five_monte_croce(&db.pool).await;

    // Near Stazzema's: then by distance from it
    let (status, stazzema) = get_json(
        &db.pool,
        "/v1/places?q=Monte%20Croce&limit=20&near=10.3,44.0",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        comuni(&stazzema)[..5],
        [
            "Stazzema",
            "Vagli Sotto",
            "Carrara",
            "Casola in Lunigiana",
            "Sansepolcro"
        ]
    );

    // Near Sansepolcro's: it comes first instead
    let (_, sansepolcro) = get_json(
        &db.pool,
        "/v1/places?q=Monte%20Croce&limit=20&near=12.14,43.57",
    )
    .await;
    assert_eq!(comuni(&sansepolcro)[0], "Sansepolcro");

    // An exact name far away beats a poorer one at the point itself
    let (_, crocetta) = get_json(
        &db.pool,
        "/v1/places?q=Monte%20Croce&limit=20&near=10.301,44.001",
    )
    .await;
    let found = names(&crocetta);
    assert_eq!(found[..5], ["Monte Croce"; 5], "{found:?}");
    assert!(found.contains(&"Monte Crocetta".to_owned()), "{found:?}");

    // A typed area still beats proximity
    let (_, typed) = get_json(
        &db.pool,
        "/v1/places?q=Monte%20Croce%20AR&limit=20&near=10.3,44.0",
    )
    .await;
    assert_eq!(comuni(&typed)[0], "Sansepolcro");
    db.drop_database().await;
}

#[tokio::test]
async fn without_near_the_score_is_the_name_match_only() {
    let Some(db) = loaded_db().await else { return };
    add_five_monte_croce(&db.pool).await;
    let (_, plain) = get_json(&db.pool, "/v1/places?q=Monte%20Croce&limit=20").await;
    // Exact name (1.0 + 1.0) and peak (0.1), as before near existed: no distance term
    let scores: Vec<f64> = plain["places"]
        .as_array()
        .expect("places")
        .iter()
        .take(5)
        .map(|p| p["score"].as_f64().unwrap_or_default())
        .collect();
    assert_eq!(scores, [2.1; 5]);
    let (_, near) = get_json(
        &db.pool,
        "/v1/places?q=Monte%20Croce&limit=20&near=10.3,44.0",
    )
    .await;
    assert!(near["places"][0]["score"].as_f64().unwrap_or_default() > 2.1);
    db.drop_database().await;
}

#[tokio::test]
async fn a_bad_near_is_a_bad_request() {
    let Some(db) = loaded_db().await else { return };
    for near in [
        "",
        "10.3",
        "10.3,",
        "abc,44",
        "NaN,44",
        "10.3,inf",
        "200,44",
        "10.3,-44",
        "-74,40.7",
        "10.3,44,1",
    ] {
        let (status, body) =
            get_json(&db.pool, &format!("/v1/places?q=Monte%20Croce&near={near}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{near}");
        assert!(
            body["detail"].as_str().unwrap_or_default().contains("near"),
            "{body}"
        );
    }
    db.drop_database().await;
}

#[tokio::test]
async fn an_older_catalogue_without_areas_loads_with_none() {
    let Some(db) = TestDb::try_create(&aret_places::db::MIGRATOR).await else {
        return;
    };
    let older =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalogue-without-areas");
    assert_eq!(
        catalogue::update(&db.pool, &older).await.expect("load"),
        Update::Loaded(32, 81)
    );
    let (status, body) = get_json(&db.pool, "/v1/places?q=Pania%20della%20Croce").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body)[0], "Pania della Croce");
    assert_eq!(body["places"][0]["area"], Value::Null);
    let (_, near) = get_json(&db.pool, "/v1/routes?near=node/3140315349").await;
    assert!(near["place"].get("area").is_none(), "{}", near["place"]);

    // The next catalogue brings the areas
    catalogue::update(&db.pool, &fixture()).await.expect("load");
    let (_, body) = get_json(&db.pool, "/v1/places?q=Pania%20della%20Croce").await;
    assert_eq!(body["places"][0]["area"]["comune"], "Stazzema");
    db.drop_database().await;
}

#[tokio::test]
async fn routes_that_reach_a_summit_come_first() {
    let Some(db) = loaded_db().await else { return };
    let (status, body) = get_json(&db.pool, "/v1/routes?near=node/3140315349").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["place"]["name"], "Pania della Croce");
    assert_eq!(body["place"]["area"]["province_code"], "LU");
    let routes = body["routes"].as_array().expect("routes");
    assert!(!routes.is_empty());
    assert_eq!(routes[0]["relation"], "reaches");

    // Every "reaches" before every "nearby", and the normal route to the summit among them
    let relations: Vec<&str> = routes
        .iter()
        .map(|r| r["relation"].as_str().unwrap_or_default())
        .collect();
    let first_nearby = relations
        .iter()
        .position(|r| *r == "nearby")
        .unwrap_or(relations.len());
    assert!(
        relations[first_nearby..].iter().all(|r| *r == "nearby"),
        "{relations:?}"
    );
    assert!(
        routes[..first_nearby]
            .iter()
            .any(|r| r["name"] == "Via Normale Pania della Croce"),
        "the normal route reaches the summit"
    );
    // Each summary has what the app compares
    for key in ["length_m", "difficulty", "complete", "start", "distance_m"] {
        assert!(!routes[0][key].is_null(), "{key} missing");
    }

    // A position works too; bad input is refused
    let (status, by_position) = get_json(&db.pool, "/v1/routes?lat=44.0345&lon=10.3241").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_position["routes"][0]["relation"], "reaches");
    let (status, _) = get_json(&db.pool, "/v1/routes").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get_json(&db.pool, "/v1/routes?near=node/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    db.drop_database().await;
}

#[tokio::test]
async fn route_detail_and_gpx() {
    let Some(db) = loaded_db().await else { return };
    let (_, near) = get_json(&db.pool, "/v1/routes?near=node/3140315349").await;
    let osm_id = near["routes"][0]["osm_id"].as_i64().expect("an id");

    let (status, detail) = get_json(&db.pool, &format!("/v1/routes/{osm_id}")).await;
    assert_eq!(status, StatusCode::OK);
    let route = &detail["route"];
    assert_eq!(route["geometry"]["type"], "MultiLineString");
    assert!(
        route["profiles"][0]
            .as_array()
            .is_some_and(|p| p.len() >= 2),
        "elevation profile"
    );
    assert_eq!(
        route["osm_url"],
        format!("https://www.openstreetmap.org/relation/{osm_id}")
    );

    let (status, gpx) = get(&db.pool, &format!("/v1/routes/{osm_id}/gpx")).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(gpx).expect("UTF-8");
    assert!(text.contains("<trk>") && text.contains("<trkseg>") && text.contains("<trkpt"));
    assert!(
        text.contains("OpenStreetMap contributors"),
        "credit in the GPX"
    );

    let (status, _) = get(&db.pool, "/v1/routes/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    db.drop_database().await;
}

#[tokio::test]
async fn a_bad_file_keeps_the_loaded_catalogue() {
    let Some(db) = loaded_db().await else { return };
    // Same files, but version.json announces different content: the checksum check must fail
    let broken = std::env::temp_dir().join(format!("places-broken-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&broken);
    std::fs::create_dir_all(&broken).expect("temp folder");
    for file in ["routes.geojson.gz", "places.geojson.gz"] {
        std::fs::copy(fixture().join(file), broken.join(file)).expect("copy");
    }
    let mut version: Value =
        serde_json::from_slice(&std::fs::read(fixture().join("version.json")).expect("read"))
            .expect("json");
    version["files"]["routes"]["sha256"] = Value::from("0".repeat(64));
    std::fs::write(broken.join("version.json"), version.to_string()).expect("write");

    let result = catalogue::update(&db.pool, &broken).await;
    assert!(
        matches!(result, Err(CatalogueError::Checksum(_))),
        "{result:?}"
    );
    let (status, body) = get_json(&db.pool, "/v1/places?q=pania%20della%20croce").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        names(&body)[0],
        "Pania della Croce",
        "old catalogue still served"
    );
    db.drop_database().await;
}

#[tokio::test]
async fn tours_start_at_car_parks_or_villages_and_go_up_and_back() {
    let Some(db) = loaded_db().await else { return };
    let (status, body) = get_json(&db.pool, "/v1/tours?to=node/3140315349").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["place"]["name"], "Pania della Croce");
    assert_eq!(body["place"]["area"]["region"], "Toscana");
    assert_eq!(body["data"]["license"], "ODbL-1.0");
    let tours = body["tours"].as_array().expect("tours");
    assert!(
        !tours.is_empty(),
        "the test area has car parks and villages below the summit"
    );
    for tour in tours {
        let kind = tour["start"]["kind"].as_str().unwrap_or_default();
        assert!(kind == "car_park" || kind == "village", "start {kind}");
        assert!(
            tour["start"]["name"]
                .as_str()
                .is_some_and(|n| !n.is_empty())
        );
        assert!(
            tour["title"]
                .as_str()
                .is_some_and(|t| t.starts_with("Pania della Croce from "))
        );
        let shape = tour["shape"].as_str().unwrap_or_default();
        assert!(shape == "out_and_back" || shape == "loop");
        assert!(tour["via_up"].as_array().is_some_and(|v| !v.is_empty()));
        assert!(tour["via_down"].as_array().is_some_and(|v| !v.is_empty()));
        assert!(tour["duration_min"].as_u64().is_some_and(|m| m > 0));
        assert!(tour["ascent_m"].as_f64().is_some_and(|a| a > 0.0));
        // The summit is higher than the start
        assert!(tour["ele_max"].as_f64() > tour["start"]["ele"].as_f64());
        let lines = tour["geometry"]["coordinates"]
            .as_array()
            .expect("geometry");
        assert_eq!(lines.len(), if shape == "loop" { 2 } else { 1 });
    }
    // Quickest first
    let times: Vec<u64> = tours
        .iter()
        .filter_map(|t| t["duration_min"].as_u64())
        .collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");

    let (status, _) = get_json(&db.pool, "/v1/tours?to=node/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    db.drop_database().await;
}

#[tokio::test]
async fn a_place_no_tour_reaches_has_the_tours_coming_closest_on_request() {
    let Some(db) = loaded_db().await else { return };
    // Pania Secca: the nearest marked trail passes ~730 m from the summit
    let secca = "node/1489034439";
    let (status, body) = get_json(&db.pool, &format!("/v1/tours?to={secca}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reaches"], false);
    assert_eq!(body["tours"], Value::Array(Vec::new()), "only on request");

    let (status, body) = get_json(&db.pool, &format!("/v1/tours?to={secca}&closest=true")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reaches"], false);
    let tours = body["tours"].as_array().expect("tours");
    assert!(!tours.is_empty(), "trails come within 3 km");
    for tour in tours {
        let approach_m = tour["approach_m"].as_f64().expect("approach_m");
        assert!((700.0..=3_000.0).contains(&approach_m), "{approach_m}");
        // Never titled as if it reached the summit
        let title = tour["title"].as_str().unwrap_or_default();
        assert!(title.starts_with("Towards Pania Secca from "), "{title}");
        let approach = &tour["approach"];
        assert_eq!(approach["position"].as_array().map(Vec::len), Some(2));
        assert!(approach["distance_m"].as_f64() <= tour["length_m"].as_f64());
    }
    let times: Vec<u64> = tours
        .iter()
        .filter_map(|t| t["duration_min"].as_u64())
        .collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");

    // Each opens like any tour, with the same closest point
    for tour in tours {
        let from = tour["start"]["id"].as_str().expect("a start");
        let uri = format!("/v1/tours/detail?to={secca}&from={from}");
        let (status, detail) = get_json(&db.pool, &uri).await;
        assert_eq!(status, StatusCode::OK, "{from}");
        assert_eq!(detail["tour"]["approach_m"], tour["approach_m"]);
        assert_eq!(detail["tour"]["approach"], tour["approach"]);
        assert_eq!(detail["tour"]["title"], tour["title"]);
    }
    let from = tours[0]["start"]["id"].as_str().expect("a start");
    let (status, gpx) = get(&db.pool, &format!("/v1/tours/gpx?to={secca}&from={from}")).await;
    assert_eq!(status, StatusCode::OK);
    let gpx = String::from_utf8(gpx).expect("UTF-8");
    let named = format!(
        "<name>{}</name>",
        tours[0]["title"].as_str().unwrap_or_default()
    );
    assert!(gpx.contains(&named), "the track is named as the tour");

    // A place tours reach answers as before, closest asked or not
    let (_, before) = get_json(&db.pool, "/v1/tours?to=node/3140315349").await;
    let (_, asked) = get_json(&db.pool, "/v1/tours?to=node/3140315349&closest=true").await;
    assert_eq!(before, asked);
    assert_eq!(before["reaches"], true);
    let first = &before["tours"][0];
    assert!(first.get("approach_m").is_none() && first.get("approach").is_none());
    db.drop_database().await;
}

#[tokio::test]
async fn a_tour_detail_has_a_profile_to_hover_and_a_gpx() {
    let Some(db) = loaded_db().await else { return };
    let (_, list) = get_json(&db.pool, "/v1/tours?to=node/3140315349").await;
    let first = &list["tours"][0];
    let from = first["start"]["id"].as_str().expect("a start");
    assert_eq!(first["id"], format!("node/3140315349~{from}"));

    let uri = format!("/v1/tours/detail?to=node/3140315349&from={from}");
    let (status, body) = get_json(&db.pool, &uri).await;
    assert_eq!(status, StatusCode::OK);
    let tour = &body["tour"];
    assert_eq!(body["place"]["area"]["comune"], "Stazzema");
    // The same tour as in the list
    for key in ["id", "title", "length_m", "duration_min", "geometry"] {
        assert_eq!(tour[key], first[key], "{key}");
    }
    // Numbers and data only: no generated text
    for key in ["description", "fitness", "grade"] {
        assert!(tour[key].is_null(), "{key}");
    }

    // Samples every 50 m over the whole round trip, each with its position on the map
    let samples = tour["profile"]["samples"].as_array().expect("samples");
    let length = tour["length_m"].as_f64().expect("length");
    assert!(
        samples.len() as f64 >= length / 50.0 * 0.95,
        "{} samples",
        samples.len()
    );
    let last = samples.last().and_then(Value::as_array).expect("a sample");
    assert!((last[0].as_f64().expect("distance") - length).abs() < length * 0.02);
    for sample in samples {
        let [distance, ele, lon, lat] = sample.as_array().expect("array").as_slice() else {
            panic!("4 columns: {sample}");
        };
        assert!(distance.is_f64() && ele.is_f64());
        assert!((10.2..10.5).contains(&lon.as_f64().expect("lon")));
        assert!((43.9..44.2).contains(&lat.as_f64().expect("lat")));
    }
    // The difficulty stretch by stretch: back to back from the start to the end, each a CAI grade
    // or unknown, the hardest being the tour's
    let stretches = tour["difficulties"].as_array().expect("difficulties");
    assert_eq!(stretches[0]["from_m"], 0.0);
    assert!(
        (stretches.last().expect("one")["to_m"]
            .as_f64()
            .expect("end")
            - length)
            .abs()
            < length * 0.02
    );
    for pair in stretches.windows(2) {
        assert_eq!(pair[0]["to_m"], pair[1]["from_m"]);
        assert_ne!(pair[0]["difficulty"], pair[1]["difficulty"], "merged");
    }
    assert!(
        stretches
            .iter()
            .any(|g| g["difficulty"] == tour["difficulty"])
    );
    // The highest point is the summit, reached on the way
    assert!(tour["highest"]["ele"].as_f64() >= tour["lowest"]["ele"].as_f64());
    assert!(tour["climbs"].as_array().is_some_and(|c| !c.is_empty()));
    let waypoints = tour["waypoints"].as_array().expect("waypoints");
    assert!(
        waypoints.iter().any(|w| w["name"] == "Pania della Croce"),
        "the summit is passed: {waypoints:?}"
    );
    let distances: Vec<f64> = waypoints
        .iter()
        .filter_map(|w| w["distance_m"].as_f64())
        .collect();
    assert!(distances.windows(2).all(|w| w[0] <= w[1]), "in order");

    let (status, gpx) = get(
        &db.pool,
        &format!("/v1/tours/gpx?to=node/3140315349&from={from}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(gpx).expect("UTF-8");
    assert!(text.contains("<trkpt") && text.contains("<ele>") && text.contains("<wpt"));
    assert!(text.contains("OpenStreetMap contributors"));

    let (status, _) = get_json(&db.pool, "/v1/tours/detail?to=node/3140315349&from=node/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    db.drop_database().await;
}

#[tokio::test]
async fn planning_without_a_routing_engine_answers_503_and_checks_input() {
    let Some(db) = loaded_db().await else { return };
    let post = |body: &'static str| {
        let (router, login) = logged_in(&db.pool);
        async move {
            let request = Request::post("/v1/plan")
                .header("content-type", "application/json")
                .header(AUTHORIZATION, login)
                .body(Body::from(body))
                .expect("valid request");
            router
                .oneshot(request)
                .await
                .expect("router never fails")
                .status()
        }
    };
    // No ROUTING_URL in tests: a clear 503, not a crash
    assert_eq!(
        post(r#"{"points":[[10.34,44.05],[10.32,44.03]]}"#).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Malformed JSON is refused before anything else
    assert_eq!(
        post(r#"{"points":"here"}"#).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    db.drop_database().await;
}

#[tokio::test]
async fn every_call_needs_a_login() {
    // Refused before any query, so a pool that never connects is enough: runs without a database
    let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").expect("lazy pool");
    let (router, _) = logged_in(&pool);
    for (uri, login) in [
        ("/v1/places?q=pania", None),
        ("/v1/tours?to=node/1", None),
        ("/v1/routes/1/gpx", Some("Bearer not-a-jwt")),
        ("/v1/places?q=pania", Some("Basic aGlrZXI6cGFzcw==")),
    ] {
        let mut request = Request::get(uri);
        if let Some(value) = login {
            request = request.header(AUTHORIZATION, value);
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::empty()).expect("valid request"))
            .await
            .expect("router never fails");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{uri} with {login:?}"
        );
    }
}

#[tokio::test]
async fn serves_map_tiles_behind_the_login() {
    use aret_places::maps::{Maps, Tileset};
    use std::io::Read;

    // A real PMTiles basemap with one gzip-compressed tile, as Planetiler writes them, and terrain
    // tiles (PNG, stored as is); no route tiles yet
    let dir = std::env::temp_dir().join(format!("aret-maps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("maps folder");
    let file = std::fs::File::create(dir.join(Tileset::Basemap.file())).expect("file");
    let mut writer = pmtiles::PmTilesWriter::new(pmtiles::TileType::Mvt)
        .tile_compression(pmtiles::Compression::Gzip)
        .min_zoom(0)
        .max_zoom(14)
        .create(file)
        .expect("writer");
    let coord = pmtiles::TileCoord::new(7, 67, 46).expect("tile");
    writer.add_tile(coord, b"a vector tile").expect("add");
    writer.finalize().expect("finalize");
    let file = std::fs::File::create(dir.join(Tileset::Terrain.file())).expect("file");
    let mut writer = pmtiles::PmTilesWriter::new(pmtiles::TileType::Png)
        .create(file)
        .expect("writer");
    writer.add_tile(coord, b"a png").expect("add");
    writer.finalize().expect("finalize");

    // Refused before any query: a pool that never connects is enough
    let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").expect("lazy pool");
    let keys = TestKeys::generate("test-key");
    let login = format!(
        "Bearer {}",
        keys.token_for("0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
    );
    let maps = Maps::open(&dir).await.expect("open");
    let router = aret_places::router(
        aret_places::AppState::new(pool.clone()).with_maps(maps),
        Arc::new(keys.verifier()),
    );
    let call = |uri: &str, login: Option<&str>| {
        let mut request = Request::get(uri);
        if let Some(login) = login {
            request = request.header(AUTHORIZATION, login);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).expect("valid request"))
    };

    // The tile as stored, gzip-compressed, with the headers the map needs
    let response = call("/v1/maps/basemap/7/67/46", Some(&login))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(
        headers["content-type"],
        "application/vnd.mapbox-vector-tile"
    );
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers["cache-control"], "private, max-age=86400");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let mut tile = Vec::new();
    flate2::read::GzDecoder::new(body.as_ref())
        .read_to_end(&mut tile)
        .expect("gzip");
    assert_eq!(tile, b"a vector tile");

    // A PNG, not compressed
    let response = call("/v1/maps/terrain/7/67/46", Some(&login))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert!(response.headers().get("content-encoding").is_none());

    // No tile there, not a tile, no login
    let status = |uri: &'static str, login: Option<String>| {
        let call = &call;
        async move {
            call(uri, login.as_deref())
                .await
                .expect("response")
                .status()
        }
    };
    assert_eq!(
        status("/v1/maps/basemap/7/0/0", Some(login.clone())).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status("/v1/maps/basemap/40/0/0", Some(login.clone())).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status("/v1/maps/hillshade/7/67/46", Some(login.clone())).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status("/v1/maps/basemap/7/67/46", None).await,
        StatusCode::UNAUTHORIZED
    );
    // Not downloaded yet
    assert_eq!(
        status("/v1/maps/routes/7/67/46", Some(login.clone())).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn planning_takes_2_to_8_points_checked_before_anything_else() {
    // Checked before the routing engine and the database: no Valhalla, a pool that never connects
    let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").expect("lazy pool");
    let point = "[10.34,44.05]";
    for (count, expected) in [
        (1, StatusCode::BAD_REQUEST),
        (9, StatusCode::BAD_REQUEST),
        (8, StatusCode::SERVICE_UNAVAILABLE), // fine, but no routing engine in tests
    ] {
        let (router, login) = logged_in(&pool);
        let body = format!(r#"{{"points":[{}]}}"#, vec![point; count].join(","));
        let response = router
            .oneshot(
                Request::post("/v1/plan")
                    .header("content-type", "application/json")
                    .header(AUTHORIZATION, login)
                    .body(Body::from(body))
                    .expect("valid request"),
            )
            .await
            .expect("router never fails");
        assert_eq!(response.status(), expected, "{count} points");
    }
}

#[tokio::test]
async fn planning_along_a_trace_checks_it_before_anything_else() {
    // Checked before the routing engine and the database: no Valhalla, a pool that never connects
    let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").expect("lazy pool");
    let point = "[10.34,44.05]";
    for (path, body, expected) in [
        ("/v1/plan/trace", point.to_owned(), StatusCode::BAD_REQUEST),
        (
            "/v1/plan/trace",
            vec![point; 5001].join(","),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/plan/trace/gpx",
            "[2.35,48.85],[2.36,48.85]".to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        // Fine, but no routing engine in tests
        (
            "/v1/plan/trace",
            vec![point; 5000].join(","),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "/v1/plan/trace/gpx",
            [point; 2].join(","),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let (router, login) = logged_in(&pool);
        let response = router
            .oneshot(
                Request::post(path)
                    .header("content-type", "application/json")
                    .header(AUTHORIZATION, login)
                    .body(Body::from(format!(r#"{{"trace":[{body}]}}"#)))
                    .expect("valid request"),
            )
            .await
            .expect("router never fails");
        assert_eq!(
            response.status(),
            expected,
            "{path} {}",
            &body[..body.len().min(40)]
        );
    }
}
