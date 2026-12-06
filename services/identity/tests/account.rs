//! Account deletion (aret-backend#13) with its 30-day grace period (ADR-0020), against a real
//! PostgreSQL and a fake Kratos admin API.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aret_auth::testing::{TestKeys, kratos_claims};
use aret_events::Service;
use aret_identity::AppState;
use aret_identity::kratos::{self, KratosAdmin};
use aret_identity::webhook::WebhookSecret;
use aret_identity::{usernames, users};
use aret_testing::TestDb;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

/// What the fake Kratos admin API saw, and whether it answers with errors.
#[derive(Default)]
struct FakeKratosState {
    identities: Mutex<Vec<Uuid>>,
    emails: Mutex<HashMap<String, Uuid>>,
    states: Mutex<HashMap<Uuid, String>>,
    sessions_revoked: Mutex<Vec<Uuid>>,
    deleted: Mutex<Vec<Uuid>>,
    broken: Mutex<bool>,
    /// Accounts created through the admin API: username → id, and each one's password, verified
    /// email and traits.
    usernames: Mutex<HashMap<String, Uuid>>,
    passwords: Mutex<HashMap<Uuid, String>>,
    verified: Mutex<HashMap<Uuid, bool>>,
    traits: Mutex<HashMap<Uuid, Value>>,
}

impl FakeKratosState {
    fn state_of(&self, id: Uuid) -> Option<String> {
        self.states.lock().expect("not poisoned").get(&id).cloned()
    }
    fn is_broken(&self) -> bool {
        *self.broken.lock().expect("not poisoned")
    }
}

/// A fake Kratos admin API: list (optionally by email or username), create, read, replace, delete,
/// patch the state, revoke sessions.
async fn fake_kratos(state: Arc<FakeKratosState>) -> String {
    use axum::routing::{delete, get};

    async fn list(
        State(state): State<Arc<FakeKratosState>>,
        Query(query): Query<HashMap<String, String>>,
    ) -> axum::Json<Vec<Value>> {
        let ids: Vec<Uuid> = match query.get("credentials_identifier") {
            Some(identifier) => state
                .emails
                .lock()
                .expect("not poisoned")
                .get(identifier)
                .or(state
                    .usernames
                    .lock()
                    .expect("not poisoned")
                    .get(identifier))
                .copied()
                .into_iter()
                .collect(),
            None => state.identities.lock().expect("not poisoned").clone(),
        };
        let identity = |id: &Uuid| {
            let username = format!("u{}", &id.simple().to_string()[..8]);
            json!({ "id": id, "traits": { "username": username } })
        };
        axum::Json(ids.iter().map(identity).collect())
    }
    async fn remove(State(state): State<Arc<FakeKratosState>>, Path(id): Path<Uuid>) -> StatusCode {
        if state.is_broken() {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        state
            .identities
            .lock()
            .expect("not poisoned")
            .retain(|known| *known != id);
        state.deleted.lock().expect("not poisoned").push(id);
        StatusCode::NO_CONTENT
    }
    async fn patch(
        State(state): State<Arc<FakeKratosState>>,
        Path(id): Path<Uuid>,
        axum::Json(patch): axum::Json<Value>,
    ) -> StatusCode {
        if state.is_broken() {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        assert_eq!(patch[0]["op"], "replace");
        assert_eq!(patch[0]["path"], "/state");
        let value = patch[0]["value"].as_str().expect("a state").to_owned();
        state.states.lock().expect("not poisoned").insert(id, value);
        StatusCode::OK
    }
    async fn revoke(State(state): State<Arc<FakeKratosState>>, Path(id): Path<Uuid>) -> StatusCode {
        if state.is_broken() {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        state
            .sessions_revoked
            .lock()
            .expect("not poisoned")
            .push(id);
        StatusCode::NO_CONTENT
    }

    async fn create(
        State(state): State<Arc<FakeKratosState>>,
        axum::Json(body): axum::Json<Value>,
    ) -> (StatusCode, axum::Json<Value>) {
        let email = body["traits"]["email"].as_str().expect("email").to_owned();
        let username = body["traits"]["username"]
            .as_str()
            .expect("username")
            .to_owned();
        let mut emails = state.emails.lock().expect("not poisoned");
        let mut usernames = state.usernames.lock().expect("not poisoned");
        if emails.contains_key(&email) || usernames.contains_key(&username) {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({ "error": { "code": 409 } })),
            );
        }
        let id = Uuid::new_v4();
        emails.insert(email, id);
        usernames.insert(username, id);
        let password = body["credentials"]["password"]["config"]["password"].as_str();
        state
            .passwords
            .lock()
            .expect("not poisoned")
            .insert(id, password.expect("a password").to_owned());
        let verified = body["verifiable_addresses"][0]["verified"].as_bool() == Some(true);
        state
            .verified
            .lock()
            .expect("not poisoned")
            .insert(id, verified);
        state
            .traits
            .lock()
            .expect("not poisoned")
            .insert(id, body["traits"].clone());
        state.identities.lock().expect("not poisoned").push(id);
        (StatusCode::CREATED, axum::Json(json!({ "id": id })))
    }
    async fn read(
        State(state): State<Arc<FakeKratosState>>,
        Path(id): Path<Uuid>,
    ) -> axum::Json<Value> {
        let traits = state.traits.lock().expect("not poisoned").get(&id).cloned();
        axum::Json(json!({
            "id": id, "schema_id": "default", "state": "active", "traits": traits.expect("known"),
        }))
    }
    async fn replace(
        State(state): State<Arc<FakeKratosState>>,
        Path(id): Path<Uuid>,
        axum::Json(body): axum::Json<Value>,
    ) -> StatusCode {
        // Only the password changes: the rest of the identity is sent back as it was
        let traits = state.traits.lock().expect("not poisoned").get(&id).cloned();
        assert_eq!(Some(&body["traits"]), traits.as_ref());
        assert_eq!(body["state"], "active");
        let password = body["credentials"]["password"]["config"]["password"].as_str();
        state
            .passwords
            .lock()
            .expect("not poisoned")
            .insert(id, password.expect("a password").to_owned());
        StatusCode::OK
    }

    let router = Router::new()
        .route("/admin/identities", get(list).post(create))
        .route(
            "/admin/identities/{id}",
            get(read).put(replace).delete(remove).patch(patch),
        )
        .route("/admin/identities/{id}/sessions", delete(revoke))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a free port");
    let address = listener.local_addr().expect("local address");
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{address}")
}

struct TestApi {
    router: Router,
    keys: TestKeys,
    kratos: Arc<FakeKratosState>,
    kratos_admin: KratosAdmin,
}

impl TestApi {
    async fn new(pool: &PgPool) -> Self {
        let keys = TestKeys::generate("test-key");
        let kratos = Arc::new(FakeKratosState::default());
        let kratos_admin =
            KratosAdmin::try_new(&fake_kratos(Arc::clone(&kratos)).await).expect("client");
        let state = AppState {
            pool: pool.clone(),
            webhook_secret: WebhookSecret::try_new("0123456789abcdef0123456789abcdef")
                .expect("secret"),
            verifier: Arc::new(keys.verifier()),
            kratos: kratos_admin.clone(),
        };
        Self {
            router: aret_identity::router(state),
            keys,
            kratos,
            kratos_admin,
        }
    }

    /// `DELETE /v1/account` with `claims` signed as a Kratos session JWT (or no token).
    async fn delete_account(&self, claims: Option<Value>) -> (StatusCode, Value) {
        let mut request = Request::delete("/v1/account");
        if let Some(claims) = claims {
            request = request.header(AUTHORIZATION, format!("Bearer {}", self.keys.sign(&claims)));
        }
        let request = request.body(Body::empty()).expect("valid request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router never fails");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("readable body");
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// Runs an admin command.
    async fn admin(&self, pool: &PgPool, command: &str, account: &str) -> Result<String, String> {
        self.admin_args(pool, &[command, account]).await
    }

    /// Runs an admin command with any arguments.
    async fn admin_args(&self, pool: &PgPool, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        aret_identity::admin::run(pool, &self.kratos_admin, &args)
            .await
            .map_err(|error| error.to_string())
    }
}

/// (deletion requested, erased, removed from Kratos) for `user`, or `None` without a row.
async fn deletion_state(pool: &PgPool, user: Uuid) -> Option<(bool, bool, bool)> {
    sqlx::query_as(
        "SELECT erase_after IS NOT NULL, deleted_at IS NOT NULL, kratos_deleted_at IS NOT NULL \
         FROM users WHERE id = $1",
    )
    .bind(user)
    .fetch_optional(pool)
    .await
    .expect("read users")
}

/// Ends `user`'s grace period now, as if 30 days had passed.
async fn end_grace_period(pool: &PgPool, user: Uuid) {
    sqlx::query("UPDATE users SET erase_after = now() - interval '1 second' WHERE id = $1")
        .bind(user)
        .execute(pool)
        .await
        .expect("move the date");
}

/// Events in the outbox on `subject`.
async fn events(pool: &PgPool, subject: &str) -> Vec<Value> {
    sqlx::query_scalar("SELECT payload FROM outbox WHERE subject = $1 ORDER BY created_at")
        .bind(subject)
        .fetch_all(pool)
        .await
        .expect("read outbox")
}

#[tokio::test]
async fn disables_at_once_and_erases_after_the_grace_period() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db.pool).await;
    let user = Uuid::new_v4();
    users::record(&db.pool, &[user]).await.expect("record user");

    let (status, body) = api
        .delete_account(Some(kratos_claims(&user.to_string())))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // Erased about 30 days from now
    let erase_after = time::OffsetDateTime::parse(
        body["erase_after"].as_str().expect("a date"),
        &time::format_description::well_known::Rfc3339,
    )
    .expect("RFC 3339");
    let days = (erase_after - time::OffsetDateTime::now_utc()).whole_hours() as f64 / 24.0;
    assert!((29.9..=30.0).contains(&days), "{days} days");

    // Disabled at once: no sign-in, sessions revoked; nothing erased or announced yet
    assert_eq!(api.kratos.state_of(user).as_deref(), Some("inactive"));
    assert_eq!(
        *api.kratos.sessions_revoked.lock().expect("not poisoned"),
        vec![user]
    );
    assert_eq!(
        deletion_state(&db.pool, user).await,
        Some((true, false, false))
    );
    assert!(events(&db.pool, "aret.user.deleted").await.is_empty());
    assert_eq!(
        kratos::erase_due(&db.pool, &api.kratos_admin)
            .await
            .expect("pass"),
        0
    );

    // Asking again keeps the first date
    let (_, again) = api
        .delete_account(Some(kratos_claims(&user.to_string())))
        .await;
    assert_eq!(again["erase_after"], body["erase_after"]);

    // 30 days later the catch-up loop erases it: user.deleted, Kratos identity removed
    end_grace_period(&db.pool, user).await;
    assert_eq!(
        kratos::erase_due(&db.pool, &api.kratos_admin)
            .await
            .expect("pass"),
        1
    );
    assert_eq!(
        deletion_state(&db.pool, user).await,
        Some((true, true, true))
    );
    assert_eq!(
        *api.kratos.deleted.lock().expect("not poisoned"),
        vec![user]
    );
    let deleted = events(&db.pool, "aret.user.deleted").await;
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["type"], "user_deleted");
    assert_eq!(deleted[0]["user_id"], json!(user));

    // Erased once only; a late request answers with no date
    assert_eq!(
        kratos::erase_due(&db.pool, &api.kratos_admin)
            .await
            .expect("pass"),
        0
    );
    let (status, late) = api
        .delete_account(Some(kratos_claims(&user.to_string())))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(late["erase_after"], Value::Null);
    assert_eq!(events(&db.pool, "aret.user.deleted").await.len(), 1);
    db.drop_database().await;
}

#[tokio::test]
async fn refuses_without_a_recent_login() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db.pool).await;
    let user = Uuid::new_v4();
    users::record(&db.pool, &[user]).await.expect("record user");

    assert_eq!(api.delete_account(None).await.0, StatusCode::UNAUTHORIZED);

    let mut old_login = kratos_claims(&user.to_string());
    old_login["authenticated_at"] = json!("2026-01-01T08:00:00Z");
    assert_eq!(
        api.delete_account(Some(old_login)).await.0,
        StatusCode::FORBIDDEN
    );

    let mut no_login_time = kratos_claims(&user.to_string());
    no_login_time
        .as_object_mut()
        .expect("object")
        .remove("authenticated_at");
    assert_eq!(
        api.delete_account(Some(no_login_time)).await.0,
        StatusCode::FORBIDDEN
    );

    assert_eq!(
        deletion_state(&db.pool, user).await,
        Some((false, false, false))
    );
    assert_eq!(api.kratos.state_of(user), None);
    assert!(events(&db.pool, "aret.user.deleted").await.is_empty());
    db.drop_database().await;
}

#[tokio::test]
async fn retries_kratos_and_never_announces_the_account_again() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db.pool).await;
    let user = Uuid::new_v4();
    api.kratos
        .identities
        .lock()
        .expect("not poisoned")
        .push(user);
    users::record(&db.pool, &[user]).await.expect("record user");

    // Kratos is down: the request is accepted and recorded, disabling is retried later
    *api.kratos.broken.lock().expect("not poisoned") = true;
    let (status, _) = api
        .delete_account(Some(kratos_claims(&user.to_string())))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(api.kratos.state_of(user), None);
    *api.kratos.broken.lock().expect("not poisoned") = false;
    assert_eq!(
        kratos::finish_disables(&db.pool, &api.kratos_admin)
            .await
            .expect("retry"),
        1
    );
    assert_eq!(api.kratos.state_of(user).as_deref(), Some("inactive"));
    assert_eq!(
        kratos::finish_disables(&db.pool, &api.kratos_admin)
            .await
            .expect("retry"),
        0
    );

    // Kratos is down when the grace period ends: erased and announced, removal retried
    end_grace_period(&db.pool, user).await;
    *api.kratos.broken.lock().expect("not poisoned") = true;
    assert_eq!(
        kratos::erase_due(&db.pool, &api.kratos_admin)
            .await
            .expect("pass"),
        1
    );
    assert_eq!(
        deletion_state(&db.pool, user).await,
        Some((true, true, false))
    );
    assert_eq!(events(&db.pool, "aret.user.deleted").await.len(), 1);

    // The catch-up loop still sees the identity in Kratos, but must not announce it as new
    assert!(
        kratos::catch_up_once(&db.pool, &api.kratos_admin)
            .await
            .expect("catch-up")
            .is_empty()
    );
    assert_eq!(events(&db.pool, "aret.user.created").await.len(), 1);
    assert_eq!(
        usernames::current(&db.pool, user).await.expect("username"),
        None,
        "an erased account doesn't get its username back"
    );

    // Kratos is back: the catch-up loop finishes the removal
    *api.kratos.broken.lock().expect("not poisoned") = false;
    assert_eq!(
        kratos::finish_deletions(&db.pool, &api.kratos_admin)
            .await
            .expect("retry"),
        1
    );
    assert_eq!(
        deletion_state(&db.pool, user).await,
        Some((true, true, true))
    );
    assert_eq!(
        kratos::finish_deletions(&db.pool, &api.kratos_admin)
            .await
            .expect("retry"),
        0
    );
    db.drop_database().await;
}

#[tokio::test]
async fn support_restores_or_erases_at_once() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db.pool).await;
    let user = Uuid::new_v4();
    api.kratos
        .emails
        .lock()
        .expect("not poisoned")
        .insert("mario+aret@example.it".to_owned(), user);
    users::record(&db.pool, &[user]).await.expect("record user");

    // Nothing to restore before a request
    assert!(
        api.admin(&db.pool, "restore", &user.to_string())
            .await
            .is_err()
    );

    // Deleted in the app, then restored by support within the 30 days
    api.delete_account(Some(kratos_claims(&user.to_string())))
        .await;
    let restored = api
        .admin(&db.pool, "restore", "mario+aret@example.it")
        .await
        .expect("restore");
    assert!(restored.contains("restored"), "{restored}");
    assert_eq!(api.kratos.state_of(user).as_deref(), Some("active"));
    assert_eq!(
        deletion_state(&db.pool, user).await,
        Some((false, false, false))
    );
    // Restored: nothing is scheduled any more
    assert_eq!(
        kratos::erase_due(&db.pool, &api.kratos_admin)
            .await
            .expect("pass"),
        0
    );

    // A verified request by email: erased at once, no grace period
    let status = api
        .admin(&db.pool, "status", &user.to_string())
        .await
        .expect("status");
    assert!(status.contains("active"), "{status}");
    api.admin(&db.pool, "erase-now", "mario+aret@example.it")
        .await
        .expect("erase");
    assert_eq!(
        deletion_state(&db.pool, user).await.map(|s| s.1),
        Some(true)
    );
    assert_eq!(events(&db.pool, "aret.user.deleted").await.len(), 1);
    assert_eq!(
        *api.kratos.deleted.lock().expect("not poisoned"),
        vec![user]
    );

    // Erased accounts can't be restored; unknown emails are refused
    let refused = api
        .admin(&db.pool, "restore", &user.to_string())
        .await
        .expect_err("refused");
    assert!(refused.contains("already erased"), "{refused}");
    let unknown = api
        .admin(&db.pool, "erase-now", "nobody@example.it")
        .await
        .expect_err("unknown");
    assert!(unknown.contains("no account"), "{unknown}");
    db.drop_database().await;
}

#[tokio::test]
async fn tracks_purge_confirmations() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let user = Uuid::new_v4();
    users::mark_deleted(&db.pool, user)
        .await
        .expect("mark deleted");

    // Right after the deletion, every service with user data is still missing
    let overdue = users::overdue_purges(&db.pool, std::time::Duration::ZERO)
        .await
        .expect("query");
    assert_eq!(overdue.len(), 1);
    assert_eq!(overdue[0].user_id, user);
    assert_eq!(overdue[0].missing, vec!["tracks".to_owned()]);
    // ...but nothing is overdue before the warning delay
    let recent = users::overdue_purges(&db.pool, std::time::Duration::from_secs(3600))
        .await
        .expect("query");
    assert!(recent.is_empty());

    // tracks confirms (twice: JetStream delivers at least once)
    for _ in 0..2 {
        let confirmation = aret_events::Envelope::new(aret_events::Event::PurgeCompleted {
            user_id: user,
            service: Service::Tracks,
        });
        users::handle_purge_event(&db.pool, confirmation)
            .await
            .expect("record purge");
    }
    let overdue = users::overdue_purges(&db.pool, std::time::Duration::ZERO)
        .await
        .expect("query");
    assert!(overdue.is_empty());
    db.drop_database().await;
}

/// The value after `label` in an admin command's output, e.g. `username: pikachu`.
fn printed<'a>(output: &'a str, label: &str) -> &'a str {
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix(label))
        .unwrap_or_else(|| panic!("no {label} in {output}"))
        .trim()
}

#[tokio::test]
async fn closed_beta_accounts_are_created_and_reset_by_support() {
    let Some(db) = TestDb::try_create(&aret_identity::db::MIGRATOR).await else {
        return;
    };
    let api = TestApi::new(&db.pool).await;

    // A Pokémon name, a generated password, the email verified, recorded here at once
    let added = api
        .admin_args(&db.pool, &["add-tester", " Tester@Example.org "])
        .await
        .expect("add a tester");
    let username = printed(&added, "username:").to_owned();
    let password = printed(&added, "password:").to_owned();
    assert!(
        aret_identity::admin::TESTER_NAMES
            .split_whitespace()
            .any(|name| name == username),
        "{added}"
    );
    let id = api.kratos.emails.lock().expect("not poisoned")["tester@example.org"];
    assert_eq!(
        api.kratos.passwords.lock().expect("not poisoned")[&id],
        password
    );
    assert!(
        api.kratos.verified.lock().expect("not poisoned")[&id],
        "email already verified"
    );
    assert_eq!(
        usernames::current(&db.pool, id).await.expect("read"),
        Some(username.clone())
    );

    // The same email twice, a reserved word, a taken name: refused, nothing created
    let again = api
        .admin_args(&db.pool, &["add-tester", "tester@example.org"])
        .await;
    assert!(again.is_err_and(|e| e.contains("already has an account")));
    let reserved = api
        .admin_args(&db.pool, &["add-tester", "second@example.org", "admin"])
        .await;
    assert!(reserved.is_err_and(|e| e.contains("reserved")));
    let taken = api
        .admin_args(&db.pool, &["add-tester", "second@example.org", &username])
        .await;
    assert!(taken.is_err_and(|e| e.contains("taken")));
    assert_eq!(api.kratos.identities.lock().expect("not poisoned").len(), 1);

    // A name of our choice
    let chosen = if username == "eevee" {
        "ditto"
    } else {
        "eevee"
    };
    let second = api
        .admin_args(&db.pool, &["add-tester", "second@example.org", chosen])
        .await
        .expect("add with a name");
    assert_eq!(printed(&second, "username:"), chosen);

    // No recovery email yet: support gives a new password, and every session ends
    let reset = api
        .admin(&db.pool, "reset-password", &username)
        .await
        .expect("reset by username");
    let new_password = reset
        .split("new password ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("a new password");
    assert_ne!(new_password, password);
    assert_eq!(
        api.kratos.passwords.lock().expect("not poisoned")[&id],
        new_password
    );
    assert!(
        api.kratos
            .sessions_revoked
            .lock()
            .expect("not poisoned")
            .contains(&id)
    );
    db.drop_database().await;
}
