//! `DELETE /v1/account`: the user deletes their account and all their data (GDPR Art. 17,
//! aret-backend#13), with a 30-day grace period (ADR-0020).
//!
//! 1. Requires a login from the last 15 minutes, so a stolen or forgotten-open session can't do it.
//! 2. Schedules the erasure in [`users::GRACE_PERIOD`] (30 days) and disables the account at once:
//!    the Kratos identity becomes inactive (nobody can sign in) and every session is revoked. The
//!    data stays untouched, and isn't shown or used, until then; support can restore the account.
//! 3. When the grace period ends the catch-up loop erases it ([`crate::kratos::erase_due`]):
//!    `user.deleted` goes out, every service purges its data and confirms with `purge.completed`,
//!    and the identity is removed from Kratos.
//!
//! A request by email, once support has checked it comes from the account owner, is erased at once
//! with `aret-identity admin erase-now` ([`crate::admin`]).
//!
//! Answers 202 Accepted with the erasure date. Repeating the call keeps the first date.

use aret_auth::AuthenticatedUser;
use aret_common::error::{ApiError, ProblemDetails};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;
use sqlx::PgPool;
use time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::kratos::KratosAdmin;
use crate::users::{self, DeletionRequest};

/// How recent the login must be; same as Kratos's `privileged_session_max_age`.
pub const FRESH_LOGIN_MAX_AGE: Duration = Duration::minutes(15);

/// Answer of `DELETE /v1/account`.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct DeletionScheduled {
    /// When the account and all its data will be erased (RFC 3339); `null` if that already
    /// happened. Until then the account is disabled and support can restore it.
    #[serde(with = "time::serde::rfc3339::option")]
    pub erase_after: Option<OffsetDateTime>,
}

/// `DELETE /v1/account`.
#[utoipa::path(delete, path = "/v1/account", tag = "account", security(("bearer" = [])),
    description = "Deletes the account and all its data (GDPR Art. 17). Needs a login from the last 15 \
        minutes. The account is disabled at once (no sign-in, every session revoked) and erased with all \
        its data 30 days later; until then support can restore it. Repeating the call keeps the first \
        date.",
    responses(
        (status = 202, description = "Account disabled, erasure scheduled", body = DeletionScheduled),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 403, description = "The login is older than 15 minutes: log in again first", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn delete_account(
    State(pool): State<PgPool>,
    State(kratos): State<KratosAdmin>,
    user: AuthenticatedUser,
) -> Result<(StatusCode, Json<DeletionScheduled>), ApiError> {
    let user_id = Uuid::parse_str(&user.id)
        .map_err(|_| ApiError::unauthorized("token subject is not a user id"))?;
    if !user.has_recent_login(FRESH_LOGIN_MAX_AGE) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "log in again: deleting your account needs a login from the last 15 minutes",
        ));
    }

    let request = users::request_deletion(&pool, user_id, users::GRACE_PERIOD)
        .await
        .map_err(|error| {
            tracing::error!(%error, "recording a deletion request failed");
            ApiError::internal()
        })?;
    let erase_after = match request {
        DeletionRequest::Scheduled(at) => {
            tracing::info!(%user_id, erase_after = %at, "account deletion requested");
            // Best effort now; the catch-up loop retries until it succeeds
            match kratos.disable_identity(user_id).await {
                Ok(()) => {
                    if let Err(error) = users::mark_disabled_in_kratos(&pool, user_id).await {
                        tracing::warn!(%error, %user_id, "recording the Kratos disable failed; will retry");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, %user_id, "disabling the identity in Kratos failed; will retry");
                }
            }
            Some(at)
        }
        DeletionRequest::AlreadyErased => None,
    };
    Ok((
        StatusCode::ACCEPTED,
        Json(DeletionScheduled { erase_after }),
    ))
}
