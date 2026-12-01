//! Kratos web hooks. Internal: the gateway never routes `/internal/*` (dev/gateway/Caddyfile).
//!
//! - `POST /internal/kratos/registration`: after Kratos saved a new account, without waiting for
//!   the answer (`response.ignore`), so sign-ups never fail because of identity-svc. Records the
//!   account (`user.created`) and its username. If a call is lost, the catch-up loop
//!   ([`crate::kratos`]) finds the account later.
//! - `POST /internal/kratos/username/check`: before Kratos saves a username (registration or a
//!   change in settings); answers 400 with a message Kratos shows next to the field when the
//!   username breaks a 30-day rule ([`crate::usernames`]).
//! - `POST /internal/kratos/username/changed`: after Kratos saved a changed username; records it.

use aret_common::error::ApiError;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{usernames, users};

/// Header carrying the shared secret (Kratos `auth.type: api_key`).
pub const SECRET_HEADER: &str = "x-aret-webhook-secret";
/// Environment variable with the shared secret.
pub const SECRET_ENV: &str = "ARET_KRATOS_WEBHOOK_SECRET";
/// Shortest accepted secret; `scripts/dev-env.sh` generates 64 hex characters.
const MIN_SECRET_LEN: usize = 32;

/// The secret Kratos sends with every web hook call.
#[derive(Clone)]
pub struct WebhookSecret(String);

/// The web hook secret is missing or too short.
#[must_use]
#[derive(Debug, thiserror::Error)]
#[error(
    "{SECRET_ENV} must be set to at least {MIN_SECRET_LEN} characters (run scripts/dev-env.sh)"
)]
pub struct WebhookSecretError;

impl WebhookSecret {
    /// Wraps `secret`, which must be at least 32 characters long.
    pub fn try_new(secret: &str) -> Result<Self, WebhookSecretError> {
        if secret.len() < MIN_SECRET_LEN {
            return Err(WebhookSecretError);
        }
        Ok(Self(secret.to_owned()))
    }

    /// Reads the secret from `ARET_KRATOS_WEBHOOK_SECRET`.
    pub fn try_from_env() -> Result<Self, WebhookSecretError> {
        let secret: String = std::env::var(SECRET_ENV).map_err(|_| WebhookSecretError)?;
        Self::try_new(&secret)
    }

    /// Whether `headers` carry this secret; compares in constant time.
    fn accepts(&self, headers: &HeaderMap) -> bool {
        use subtle::ConstantTimeEq;

        headers
            .get(SECRET_HEADER)
            .is_some_and(|value| bool::from(value.as_bytes().ct_eq(self.0.as_bytes())))
    }
}

/// Body sent by `dev/kratos/webhook-registration.jsonnet` and `webhook-username.jsonnet`.
#[derive(Debug, Deserialize)]
struct IdentityHook {
    /// Nil while registering (the account isn't saved yet).
    identity_id: Uuid,
    /// The username being saved.
    #[serde(default)]
    username: Option<String>,
}

fn parse_hook(body: &Bytes) -> Result<IdentityHook, ApiError> {
    serde_json::from_slice(body).map_err(|_| {
        ApiError::bad_request("expected {\"identity_id\": \"<uuid>\", \"username\": \"<name>\"}")
    })
}

fn database_error(error: sqlx::Error) -> ApiError {
    tracing::error!(%error, "database error in a Kratos web hook");
    ApiError::internal()
}

/// `POST /internal/kratos/registration`: records the new account and queues `user.created`.
/// The secret is checked before the body is read, so callers without it learn nothing.
pub async fn registration(
    State(secret): State<WebhookSecret>,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    if !secret.accepts(&headers) {
        return Err(ApiError::unauthorized("missing or wrong web hook secret"));
    }
    let hook = parse_hook(&body)?;
    users::record(&pool, &[hook.identity_id])
        .await
        .map_err(database_error)?;
    if let Some(name) = &hook.username {
        usernames::record(&pool, hook.identity_id, name)
            .await
            .map_err(database_error)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /internal/kratos/username/check`: may this account take this username? 200 if so;
/// otherwise 400 in Kratos's "interrupt" format, so the person sees why next to the field.
pub async fn username_check(
    State(secret): State<WebhookSecret>,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !secret.accepts(&headers) {
        return Err(ApiError::unauthorized("missing or wrong web hook secret"));
    }
    let hook = parse_hook(&body)?;
    let Some(name) = hook.username else {
        return Ok((StatusCode::OK, Json(json!({}))));
    };
    let user = (!hook.identity_id.is_nil()).then_some(hook.identity_id);
    match usernames::check(&pool, user, &name)
        .await
        .map_err(database_error)?
    {
        None => Ok((StatusCode::OK, Json(json!({})))),
        Some(refusal) => Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "messages": [{
                    "instance_ptr": "#/traits/username",
                    "messages": [{
                        "id": 4_000_100 + refusal as u32,
                        "text": refusal.message(),
                        "type": "error",
                        "context": {},
                    }],
                }],
            })),
        )),
    }
}

/// `POST /internal/kratos/username/changed`: records a username Kratos just saved in settings.
pub async fn username_changed(
    State(secret): State<WebhookSecret>,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    if !secret.accepts(&headers) {
        return Err(ApiError::unauthorized("missing or wrong web hook secret"));
    }
    let hook = parse_hook(&body)?;
    if let (false, Some(name)) = (hook.identity_id.is_nil(), &hook.username) {
        usernames::record(&pool, hook.identity_id, name)
            .await
            .map_err(database_error)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
