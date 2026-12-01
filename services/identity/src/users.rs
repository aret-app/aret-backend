//! Accounts identity-svc knows about: `user.created` for each new one, and the deletion state of
//! deleted ones.
//!
//! Deleting an account has two steps (ADR-0020):
//! 1. **Requested** ([`request_deletion`]): the account is disabled at once and its erasure
//!    scheduled after a grace period ([`GRACE_PERIOD`], 30 days), during which support can restore
//!    it ([`cancel_deletion`]). Nothing is announced to the other services yet.
//! 2. **Erased** ([`mark_deleted`]): when the grace period ends, or at once for a verified request
//!    by email: `user.deleted` is queued, every service purges its data, the row stays as a
//!    tombstone (ids and times only), the identity is removed from Kratos.

use std::time::Duration;

use aret_events::outbox;
use aret_events::{Envelope, Event, Service};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// How long a deleted account stays restorable before it is erased. Within GDPR's one month
/// (Art. 12(3)) to act on an erasure request.
pub const GRACE_PERIOD: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Where an account's deletion stands, after [`request_deletion`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeletionRequest {
    /// Disabled; erased at this time unless restored.
    Scheduled(OffsetDateTime),
    /// Already erased (or being erased).
    AlreadyErased,
}

/// Records a deletion request: the account will be erased after `grace`. Asking again keeps the
/// first date (a retry doesn't postpone the erasure).
pub async fn request_deletion(
    pool: &PgPool,
    user_id: Uuid,
    grace: Duration,
) -> Result<DeletionRequest, sqlx::Error> {
    // Inserts when the account was never recorded (deleted before the catch-up loop saw it)
    let scheduled: Option<OffsetDateTime> = sqlx::query_scalar(
        "INSERT INTO users (id, deletion_requested_at, erase_after) \
         VALUES ($1, now(), now() + $2 * interval '1 second') \
         ON CONFLICT (id) DO UPDATE SET \
            deletion_requested_at = COALESCE(users.deletion_requested_at, now()), \
            erase_after = COALESCE(users.erase_after, now() + $2 * interval '1 second') \
         WHERE users.deleted_at IS NULL \
         RETURNING erase_after",
    )
    .bind(user_id)
    .bind(grace.as_secs_f64())
    .fetch_optional(pool)
    .await?;
    Ok(scheduled.map_or(DeletionRequest::AlreadyErased, DeletionRequest::Scheduled))
}

/// Cancels a scheduled deletion (support restoring an account). Returns `false` when there was
/// nothing to cancel: no request, or the account is already erased.
pub async fn cancel_deletion(pool: &PgPool, user_id: Uuid) -> Result<bool, sqlx::Error> {
    let cancelled = sqlx::query(
        "UPDATE users SET deletion_requested_at = NULL, erase_after = NULL, kratos_disabled_at = NULL \
         WHERE id = $1 AND deleted_at IS NULL AND erase_after IS NOT NULL",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(cancelled.rows_affected() == 1)
}

/// Whether the account has been erased (or its erasure started).
pub async fn is_erased(pool: &PgPool, user_id: Uuid) -> Result<bool, sqlx::Error> {
    let erased: Option<bool> =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(erased.unwrap_or(false))
}

/// Records that the identity is disabled in Kratos (inactive, sessions revoked).
pub async fn mark_disabled_in_kratos(pool: &PgPool, user_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE users SET kratos_disabled_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Accounts waiting for erasure whose identity isn't disabled in Kratos yet (the first call failed).
pub async fn pending_kratos_disables(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM users WHERE erase_after IS NOT NULL AND deleted_at IS NULL \
           AND kratos_disabled_at IS NULL ORDER BY deletion_requested_at",
    )
    .fetch_all(pool)
    .await
}

/// Accounts whose grace period has ended and that aren't erased yet.
pub async fn due_erasures(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM users WHERE erase_after <= now() AND deleted_at IS NULL ORDER BY erase_after",
    )
    .fetch_all(pool)
    .await
}

/// Records Kratos identities. For each one not seen before, stores a `user.created` event in the
/// outbox in the same transaction, so every account is announced exactly once (the relay then
/// publishes it). Returns the ids that were new.
///
/// Both the registration web hook and the catch-up loop call this; whichever comes first wins.
pub async fn record(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut transaction = pool.begin().await?;
    let new_ids: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO users (id) SELECT unnest($1::uuid[]) ON CONFLICT (id) DO NOTHING RETURNING id",
    )
    .bind(ids)
    .fetch_all(&mut *transaction)
    .await?;
    for &user_id in &new_ids {
        outbox::enqueue(
            &mut transaction,
            &Envelope::new(Event::UserCreated { user_id }),
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(new_ids)
}

/// Erases the account: marks it deleted and queues `user.deleted`, in one transaction, so every
/// service purges its data. Returns `false` if it was already erased (nothing queued again). The
/// row stays as a tombstone, so the catch-up loop never announces the account again.
pub async fn mark_deleted(pool: &PgPool, user_id: Uuid) -> Result<bool, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    // Inserts when the account was never recorded (deleted before the catch-up loop saw it)
    let marked: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO users (id, deleted_at) VALUES ($1, now()) \
         ON CONFLICT (id) DO UPDATE SET deleted_at = now() WHERE users.deleted_at IS NULL \
         RETURNING id",
    )
    .bind(user_id)
    .fetch_optional(&mut *transaction)
    .await?;
    if marked.is_some() {
        outbox::enqueue(
            &mut transaction,
            &Envelope::new(Event::UserDeleted { user_id }),
        )
        .await?;
        // The username becomes free in Kratos with the identity; keep it reserved meanwhile
        crate::usernames::release_current(&mut transaction, user_id).await?;
    }
    transaction.commit().await?;
    Ok(marked.is_some())
}

/// Records that the identity is gone from Kratos.
pub async fn mark_removed_from_kratos(pool: &PgPool, user_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE users SET kratos_deleted_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Deleted accounts still present in Kratos (an earlier Kratos call failed).
pub async fn pending_kratos_deletions(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM users WHERE deleted_at IS NOT NULL AND kratos_deleted_at IS NULL \
         ORDER BY deleted_at",
    )
    .fetch_all(pool)
    .await
}

/// Records a service's `purge.completed`; repeats are ignored.
pub async fn record_purge(
    pool: &PgPool,
    user_id: Uuid,
    service: Service,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO purges (user_id, service) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(user_id)
        .bind(service.name())
        .execute(pool)
        .await?;
    Ok(())
}

/// A deleted account some services haven't confirmed purging yet.
#[derive(Debug, Clone, PartialEq)]
pub struct OverduePurge {
    /// Kratos identity id.
    pub user_id: Uuid,
    /// Services that haven't sent `purge.completed`.
    pub missing: Vec<String>,
}

/// Accounts deleted more than `older_than` ago that some service in
/// [`Service::ALL_WITH_USER_DATA`] hasn't confirmed purging.
pub async fn overdue_purges(
    pool: &PgPool,
    older_than: Duration,
) -> Result<Vec<OverduePurge>, sqlx::Error> {
    let expected: Vec<&str> = Service::ALL_WITH_USER_DATA
        .iter()
        .map(|s| s.name())
        .collect();
    let rows: Vec<(Uuid, Vec<String>)> = sqlx::query_as(
        "SELECT u.id, array_agg(s.name ORDER BY s.name) \
         FROM users u CROSS JOIN unnest($1::text[]) AS s(name) \
         WHERE u.deleted_at < now() - $2 * interval '1 second' \
           AND NOT EXISTS (SELECT 1 FROM purges p WHERE p.user_id = u.id AND p.service = s.name) \
         GROUP BY u.id ORDER BY u.id",
    )
    .bind(&expected)
    .bind(older_than.as_secs_f64())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(user_id, missing)| OverduePurge { user_id, missing })
        .collect())
}

/// Handles one event from the `aret.purge.completed` consumer.
pub async fn handle_purge_event(pool: &PgPool, envelope: Envelope) -> Result<(), sqlx::Error> {
    match envelope.event {
        Event::PurgeCompleted { user_id, service } => {
            tracing::info!(%user_id, service = service.name(), "purge confirmed");
            record_purge(pool, user_id, service).await
        }
        // The consumer only subscribes to purge.completed
        Event::UserCreated { .. } | Event::UserDeleted { .. } => Ok(()),
    }
}
