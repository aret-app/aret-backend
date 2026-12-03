//! Usernames (ADR-0021): the 30-day rules and the Kratos check web hook, against a real PostgreSQL.

use std::sync::Arc;

use aret_auth::testing::TestKeys;
use aret_identity::kratos::KratosAdmin;
use aret_identity::usernames::{self, Refusal};
use aret_identity::webhook::{SECRET_HEADER, WebhookSecret};
use aret_identity::{AppState, users};
use aret_testing::TestDb;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// Moves every username event of `user` 31 days into the past.
async fn age_history(pool: &PgPool, user: Uuid) {
    sqlx::query(
        "UPDATE usernames SET claimed_at = claimed_at - interval '31 days', \
            released_at = released_at - interval '31 days' WHERE user_id = $1",
    )
    .bind(user)
    .execute(pool)
    .await
    .expect("age history");
}

#[tokio::test]
async fn changes_once_a_month_and_reserves_released_names() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let pool = &db.pool;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let check = |user: Option<Uuid>, name: &'static str| usernames::check(pool, user, name);

    // Registering: format, reserved words, free names
    assert_eq!(
        check(None, "Mario").await.expect("check"),
        Some(Refusal::BadFormat)
    );
    assert_eq!(
        check(None, "admin").await.expect("check"),
        Some(Refusal::Reserved)
    );
    assert_eq!(check(None, "mario").await.expect("check"), None);
    usernames::record(pool, a, "mario").await.expect("record");

    // One change right after registering is fine (a typo); a second one has to wait 30 days
    assert_eq!(check(Some(a), "mario_r").await.expect("check"), None);
    usernames::record(pool, a, "mario_r").await.expect("record");
    assert_eq!(
        usernames::current(pool, a)
            .await
            .expect("current")
            .as_deref(),
        Some("mario_r")
    );
    assert_eq!(
        check(Some(a), "mario_x").await.expect("check"),
        Some(Refusal::ChangedRecently)
    );
    assert_eq!(
        check(Some(a), "mario_r").await.expect("check"),
        None,
        "keeping the name is fine"
    );

    // The released name is nobody else's for 30 days
    assert_eq!(
        check(None, "mario").await.expect("check"),
        Some(Refusal::RecentlyReleased)
    );
    assert_eq!(
        check(Some(b), "mario").await.expect("check"),
        Some(Refusal::RecentlyReleased)
    );

    // 30 days later: changes allowed, the old name free again
    age_history(pool, a).await;
    assert_eq!(check(Some(a), "mario_x").await.expect("check"), None);
    assert_eq!(check(Some(b), "mario").await.expect("check"), None);

    // An erased account's name is released and reserved too
    usernames::record(pool, b, "bianca").await.expect("record");
    users::mark_deleted(pool, b).await.expect("erase");
    assert_eq!(usernames::current(pool, b).await.expect("current"), None);
    assert_eq!(
        check(None, "bianca").await.expect("check"),
        Some(Refusal::RecentlyReleased)
    );

    // Once the reservation is over, an erased account's names are forgotten; others' are kept
    assert_eq!(usernames::forget_erased(pool).await.expect("forget"), 0);
    age_history(pool, a).await;
    age_history(pool, b).await;
    assert_eq!(usernames::forget_erased(pool).await.expect("forget"), 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT DISTINCT user_id FROM usernames")
        .fetch_all(pool)
        .await
        .expect("usernames");
    assert_eq!(left, vec![a]);
    db.drop_database().await;
}

#[tokio::test]
async fn the_check_hook_answers_in_kratos_format() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let keys = TestKeys::generate("test-key");
    let router = aret_identity::router(AppState {
        pool: db.pool.clone(),
        webhook_secret: WebhookSecret::try_new(SECRET).expect("secret"),
        verifier: Arc::new(keys.verifier()),
        kratos: KratosAdmin::try_new("http://127.0.0.1:9").expect("client"),
    });
    let call = |body: Value, secret: Option<&'static str>| {
        let router = router.clone();
        async move {
            let mut request = Request::post("/internal/kratos/username/check")
                .header("content-type", "application/json");
            if let Some(secret) = secret {
                request = request.header(SECRET_HEADER, secret);
            }
            let response = router
                .oneshot(request.body(Body::from(body.to_string())).expect("request"))
                .await
                .expect("router never fails");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let registering = |name: &str| json!({ "identity_id": Uuid::nil(), "username": name });

    let (status, _) = call(registering("mario"), Some(SECRET)).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(registering("admin"), Some(SECRET)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let field = &body["messages"][0];
    assert_eq!(field["instance_ptr"], "#/traits/username");
    assert_eq!(field["messages"][0]["type"], "error");
    assert!(
        field["messages"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("reserved"))
    );

    let (status, _) = call(registering("mario"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no secret, no answer");
    db.drop_database().await;
}
