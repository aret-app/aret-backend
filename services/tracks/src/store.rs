//! SQL for tracks. Every query is scoped to the owner: one user can never see another's tracks.

use std::fmt::Write as _;

use aret_events::outbox;
use aret_events::{Envelope, Event, Service};
use sqlx::{PgConnection, PgExecutor, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::model::{
    MAX_POINTS, PageCursor, RecordedPoint, TrackBreak, TrackSummary, ValidBatch, ValidTrack,
};
use crate::{gpx_format, stats};

/// Result of saving a track.
#[derive(Debug, Clone, PartialEq)]
pub enum SaveOutcome {
    /// New track stored.
    Created(TrackSummary),
    /// The same user already saved this id (a retried upload): nothing changed.
    AlreadySaved(TrackSummary),
    /// Another user's track has this id.
    IdTakenByAnotherUser,
    /// The owner deleted their account (their token is still valid for a few minutes).
    OwnerDeleted,
    /// The owner deleted this track ([`delete_track`]): it stays deleted.
    TrackDeleted,
}

/// How long a deleted track's tombstone is kept, in days: long enough for a phone that was offline
/// for weeks to learn that its pending uploads are gone (410), short enough not to keep even ids
/// forever (data minimisation). After that a very late upload of the same id would be a new track.
pub const TOMBSTONE_RETENTION_DAYS: i32 = 90;

/// Locks `owner`'s data until the transaction ends: shared for saving a track, exclusive for the
/// purge. A save that started before the purge finishes first (and is then purged); a save after
/// the purge sees the tombstone. Without it, a save racing the purge could leave a track behind.
async fn lock_owner(
    connection: &mut PgConnection,
    owner: Uuid,
    exclusive: bool,
) -> Result<(), sqlx::Error> {
    let query = if exclusive {
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1::text, 0))"
    };
    sqlx::query(query).bind(owner).execute(connection).await?;
    Ok(())
}

/// Deletes every track of a deleted user (and the tombstones of tracks they deleted), remembers the
/// deletion (so their still-valid tokens
/// can't add new ones) and queues `purge.completed`, all in one transaction. Idempotent: a repeated
/// `user.deleted` deletes nothing more and queues no new event. Returns the number of tracks
/// deleted.
pub async fn purge_user(pool: &PgPool, user_id: Uuid) -> Result<u64, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    lock_owner(&mut transaction, user_id, true).await?;
    sqlx::query("INSERT INTO deleted_users (user_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
    sqlx::query("DELETE FROM deleted_tracks WHERE owner_id = $1")
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
    let deleted = sqlx::query("DELETE FROM tracks WHERE owner_id = $1")
        .bind(user_id)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
    let confirmation = Envelope::new(Event::PurgeCompleted {
        user_id,
        service: Service::Tracks,
    });
    outbox::enqueue(&mut transaction, &confirmation).await?;
    transaction.commit().await?;
    Ok(deleted)
}

/// Handles one event from the `aret.user.deleted` consumer.
pub async fn handle_user_event(pool: &PgPool, envelope: Envelope) -> Result<(), sqlx::Error> {
    match envelope.event {
        Event::UserDeleted { user_id } => {
            let deleted = purge_user(pool, user_id).await?;
            tracing::info!(%user_id, tracks = deleted, "purged a deleted user's tracks");
            Ok(())
        }
        // The consumer only subscribes to user.deleted
        Event::UserCreated { .. } | Event::PurgeCompleted { .. } => Ok(()),
    }
}

/// Takes the shared owner lock for a write ([`lock_owner`]); true if the owner was purged.
async fn lock_owner_for_saving(
    connection: &mut PgConnection,
    owner: Uuid,
) -> Result<bool, sqlx::Error> {
    lock_owner(connection, owner, false).await?;
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM deleted_users WHERE user_id = $1)")
        .bind(owner)
        .fetch_one(connection)
        .await
}

/// Owner of track `id`'s tombstone, if the track was deleted ([`delete_track`]). Writes check it
/// after taking the owner lock, so they always see a deletion that committed before them.
async fn deleted_track_owner(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT owner_id FROM deleted_tracks WHERE id = $1")
        .bind(id)
        .fetch_optional(connection)
        .await
}

/// Deletes one track of `owner` with its points and breaks (cascade), and keeps a tombstone (id,
/// owner, time) so that no later write can recreate it. True if the track is gone for this owner:
/// deleted now, or earlier (a retry); false if `owner` never had it (unknown, or another user's).
pub async fn delete_track(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<bool, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    // Exclusive: an upload, batch or rename of this owner still running finishes first (and is
    // deleted here); one arriving later sees the tombstone
    lock_owner(&mut transaction, owner, true).await?;
    let deleted = sqlx::query("DELETE FROM tracks WHERE id = $1 AND owner_id = $2")
        .bind(id)
        .bind(owner)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
    let gone: bool = if deleted > 0 {
        sqlx::query(
            "INSERT INTO deleted_tracks (id, owner_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(owner)
        .execute(&mut *transaction)
        .await?;
        true
    } else {
        deleted_track_owner(&mut transaction, id).await? == Some(owner)
    };
    transaction.commit().await?;
    Ok(gone)
}

/// Removes tombstones older than [`TOMBSTONE_RETENTION_DAYS`]; returns how many.
pub async fn expire_tombstones(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let expired = sqlx::query(
        "DELETE FROM deleted_tracks WHERE deleted_at < now() - make_interval(days => $1)",
    )
    .bind(TOMBSTONE_RETENTION_DAYS)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(expired)
}

/// Stores a validated track for `owner`, completed; idempotent on the track id.
pub async fn save_track(
    pool: &PgPool,
    owner: Uuid,
    track: &ValidTrack,
) -> Result<SaveOutcome, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    if lock_owner_for_saving(&mut transaction, owner).await? {
        return Ok(SaveOutcome::OwnerDeleted);
    }
    match deleted_track_owner(&mut transaction, track.id).await? {
        Some(deleted_by) if deleted_by == owner => return Ok(SaveOutcome::TrackDeleted),
        // Another user's deleted track: its id stays taken until the tombstone expires
        Some(_) => return Ok(SaveOutcome::IdTakenByAnotherUser),
        None => {}
    }
    // The summary columns are placeholders until `update_stats` below
    let created: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO tracks (id, owner_id, title, started_at, ended_at, distance_m, ascent_m, \
                             descent_m, point_count) \
         VALUES ($1, $2, $3, $4, $4, 0, 0, 0, 1) \
         ON CONFLICT (id) DO NOTHING \
         RETURNING id",
    )
    .bind(track.id)
    .bind(owner)
    .bind(&track.title)
    .bind(track.started_at())
    .fetch_optional(&mut *transaction)
    .await?;
    if created.is_none() {
        transaction.rollback().await?;
        return match get_summary(pool, owner, track.id).await? {
            Some(summary) => Ok(SaveOutcome::AlreadySaved(summary)),
            None => Ok(SaveOutcome::IdTakenByAnotherUser),
        };
    }
    let points: Vec<RecordedPoint> = track.points.iter().copied().map(Into::into).collect();
    insert_points(&mut transaction, track.id, &points).await?;
    // Read back: points with the same time were stored once
    let stored: Vec<RecordedPoint> = get_points(&mut *transaction, owner, track.id).await?;
    update_stats(&mut transaction, track.id, &stored).await?;
    let summary = get_summary(&mut *transaction, owner, track.id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    transaction.commit().await?;
    Ok(SaveOutcome::Created(summary))
}

/// Result of appending a batch to a live track.
#[derive(Debug, Clone, PartialEq)]
pub enum AppendOutcome {
    /// Batch stored (or already stored); the summary after it.
    Appended(TrackSummary),
    /// No track with this id for this owner, and the batch has no points to create it.
    NotFound,
    /// The track is marked completed: nothing appended.
    Completed,
    /// The track would have more than [`MAX_POINTS`] points: nothing appended.
    TooManyPoints,
    /// The owner deleted their account (their token is still valid for a few minutes).
    OwnerDeleted,
    /// The owner deleted this track ([`delete_track`]): nothing appended.
    TrackDeleted,
}

/// Appends a batch to a live track of `owner`, creating the track (not completed) if the batch
/// has points and the id is new. Idempotent: points already stored (same time) are ignored, breaks
/// are upserted by start time. The summary is recomputed from all stored points.
pub async fn append_points(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    batch: &ValidBatch,
) -> Result<AppendOutcome, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    if lock_owner_for_saving(&mut transaction, owner).await? {
        return Ok(AppendOutcome::OwnerDeleted);
    }
    match deleted_track_owner(&mut transaction, id).await? {
        Some(deleted_by) if deleted_by == owner => return Ok(AppendOutcome::TrackDeleted),
        Some(_) => return Ok(AppendOutcome::NotFound),
        None => {}
    }
    if let Some(first) = batch.points.first() {
        // Title and route only count on creation; the summary columns are placeholders until
        // `update_stats` below. Another user's id stays theirs (and is answered as not found).
        sqlx::query(
            "INSERT INTO tracks (id, owner_id, title, started_at, ended_at, distance_m, \
                                 ascent_m, descent_m, point_count, completed, route_kind, \
                                 route_ref) \
             VALUES ($1, $2, $3, $4, $4, 0, 0, 0, 1, false, $5, $6) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(owner)
        .bind(&batch.title)
        .bind(first.time)
        .bind(batch.route.as_ref().map(|route| route.kind.as_str()))
        .bind(batch.route.as_ref().map(|route| route.reference.as_str()))
        .execute(&mut *transaction)
        .await?;
    }
    // Row lock: batches of one track are applied one after the other
    let completed: Option<bool> = sqlx::query_scalar(
        "SELECT completed FROM tracks WHERE id = $1 AND owner_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *transaction)
    .await?;
    match completed {
        None => return Ok(AppendOutcome::NotFound),
        Some(true) => return Ok(AppendOutcome::Completed),
        Some(false) => {}
    }

    insert_points(&mut transaction, id, &batch.points).await?;
    let started_at: Vec<OffsetDateTime> =
        batch.breaks.iter().map(|pause| pause.started_at).collect();
    let ended_at: Vec<Option<OffsetDateTime>> =
        batch.breaks.iter().map(|pause| pause.ended_at).collect();
    let lats: Vec<f64> = batch.breaks.iter().map(|pause| pause.lat).collect();
    let lons: Vec<f64> = batch.breaks.iter().map(|pause| pause.lon).collect();
    // A retried old batch (break still open) must not reopen a break a later batch closed
    sqlx::query(
        "INSERT INTO track_breaks (track_id, started_at, ended_at, lat, lon) \
         SELECT $1, * FROM UNNEST($2::timestamptz[], $3::timestamptz[], $4::float8[], \
                                  $5::float8[]) \
         ON CONFLICT (track_id, started_at) DO UPDATE \
         SET ended_at = COALESCE(EXCLUDED.ended_at, track_breaks.ended_at), \
             lat = EXCLUDED.lat, lon = EXCLUDED.lon",
    )
    .bind(id)
    .bind(started_at)
    .bind(ended_at)
    .bind(lats)
    .bind(lons)
    .execute(&mut *transaction)
    .await?;

    if !batch.points.is_empty() {
        let stored: Vec<RecordedPoint> = get_points(&mut *transaction, owner, id).await?;
        if stored.len() > MAX_POINTS {
            return Ok(AppendOutcome::TooManyPoints);
        }
        update_stats(&mut transaction, id, &stored).await?;
    }
    let summary = get_summary(&mut *transaction, owner, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    transaction.commit().await?;
    Ok(AppendOutcome::Appended(summary))
}

/// Result of updating a track.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateOutcome {
    /// Updated; the summary after it.
    Updated(TrackSummary),
    /// No track with this id for this owner.
    NotFound,
    /// The owner deleted this track ([`delete_track`]).
    TrackDeleted,
}

/// Sets the completed flag (and the title, if given) of one track of `owner`.
pub async fn update_track(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    completed: bool,
    title: Option<&str>,
) -> Result<UpdateOutcome, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    // A purged owner has no tracks left: not found, as before the purge check existed
    if lock_owner_for_saving(&mut transaction, owner).await? {
        return Ok(UpdateOutcome::NotFound);
    }
    if deleted_track_owner(&mut transaction, id).await? == Some(owner) {
        return Ok(UpdateOutcome::TrackDeleted);
    }
    let updated = sqlx::query(
        "UPDATE tracks SET completed = $3, title = COALESCE($4, title) \
         WHERE id = $1 AND owner_id = $2",
    )
    .bind(id)
    .bind(owner)
    .bind(completed)
    .bind(title)
    .execute(&mut *transaction)
    .await?
    .rows_affected();
    if updated == 0 {
        return Ok(UpdateOutcome::NotFound);
    }
    let summary = get_summary(&mut *transaction, owner, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    transaction.commit().await?;
    Ok(UpdateOutcome::Updated(summary))
}

/// Stores points of track `id`, ignoring those whose time is already stored.
async fn insert_points(
    connection: &mut PgConnection,
    id: Uuid,
    points: &[RecordedPoint],
) -> Result<(), sqlx::Error> {
    let times: Vec<OffsetDateTime> = points.iter().map(|point| point.time).collect();
    let lats: Vec<f64> = points.iter().map(|point| point.lat).collect();
    let lons: Vec<f64> = points.iter().map(|point| point.lon).collect();
    let elevations: Vec<Option<f64>> = points.iter().map(|point| point.ele).collect();
    let speeds: Vec<Option<f64>> = points.iter().map(|point| point.speed).collect();
    sqlx::query(
        "INSERT INTO track_points (track_id, time, lat, lon, ele, speed) \
         SELECT $1, * FROM UNNEST($2::timestamptz[], $3::float8[], $4::float8[], \
                                  $5::float8[], $6::float8[]) \
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(times)
    .bind(lats)
    .bind(lons)
    .bind(elevations)
    .bind(speeds)
    .execute(connection)
    .await?;
    Ok(())
}

/// Recomputes the summary, geometry and preview of track `id` from all its `points` (in time
/// order). The distance is computed by PostGIS on the WGS 84 ellipsoid; the preview by
/// `track_preview` (migration 0005).
async fn update_stats(
    connection: &mut PgConnection,
    id: Uuid,
    points: &[RecordedPoint],
) -> Result<(), sqlx::Error> {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return Ok(());
    };
    let gain = stats::elevation_gain(points);
    let point_count = i32::try_from(points.len()).expect("point count is limited to MAX_POINTS");
    // A line needs two points: NULL geometry and zero distance before that
    let wkt: Option<String> = (points.len() >= 2).then(|| line_string_zm(points));
    sqlx::query(
        "UPDATE tracks \
         SET started_at = $2, ended_at = $3, point_count = $4, ascent_m = $5, descent_m = $6, \
             geom = line.geom, preview = track_preview(line.geom), \
             distance_m = COALESCE(ST_Length(ST_Force2D(line.geom)::geography), 0) \
         FROM (SELECT ST_GeomFromText($7, 4326) AS geom) AS line \
         WHERE tracks.id = $1",
    )
    .bind(id)
    .bind(first.time)
    .bind(last.time)
    .bind(point_count)
    .bind(gain.ascent_m)
    .bind(gain.descent_m)
    .bind(wkt)
    .execute(connection)
    .await?;
    Ok(())
}

/// One track of `owner`, without points.
pub async fn get_summary<'connection>(
    executor: impl PgExecutor<'connection>,
    owner: Uuid,
    id: Uuid,
) -> Result<Option<TrackSummary>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM track_summaries WHERE id = $1 AND owner_id = $2")
        .bind(id)
        .bind(owner)
        .fetch_optional(executor)
        .await
}

/// All points of one track of `owner`, in time order.
pub async fn get_points<'connection>(
    executor: impl PgExecutor<'connection>,
    owner: Uuid,
    id: Uuid,
) -> Result<Vec<RecordedPoint>, sqlx::Error> {
    sqlx::query_as(
        "SELECT track_points.time, track_points.lat, track_points.lon, track_points.ele, \
                track_points.speed \
         FROM track_points JOIN tracks ON tracks.id = track_points.track_id \
         WHERE tracks.id = $1 AND tracks.owner_id = $2 \
         ORDER BY track_points.time",
    )
    .bind(id)
    .bind(owner)
    .fetch_all(executor)
    .await
}

/// All breaks of one track of `owner`, in time order.
pub async fn get_breaks(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
) -> Result<Vec<TrackBreak>, sqlx::Error> {
    sqlx::query_as(
        "SELECT track_breaks.started_at, track_breaks.ended_at, track_breaks.lat, \
                track_breaks.lon \
         FROM track_breaks JOIN tracks ON tracks.id = track_breaks.track_id \
         WHERE tracks.id = $1 AND tracks.owner_id = $2 \
         ORDER BY track_breaks.started_at",
    )
    .bind(id)
    .bind(owner)
    .fetch_all(pool)
    .await
}

/// Tracks of `owner`, newest first, starting after `after`; only completed or only not completed
/// ones if `completed` is given; at most `limit` rows.
pub async fn list_summaries(
    pool: &PgPool,
    owner: Uuid,
    after: Option<&PageCursor>,
    completed: Option<bool>,
    limit: i64,
) -> Result<Vec<TrackSummary>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM track_summaries \
         WHERE owner_id = $1 AND ($2::timestamptz IS NULL OR (started_at, id) < ($2, $3)) \
               AND ($4::boolean IS NULL OR completed = $4) \
         ORDER BY started_at DESC, id DESC \
         LIMIT $5",
    )
    .bind(owner)
    .bind(after.map(|cursor| cursor.started_at))
    .bind(after.map(|cursor| cursor.id))
    .bind(completed)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Well-known text for PostGIS: `LINESTRING ZM (lon lat ele unix_seconds, …)`. Missing elevations
/// are filled for the geometry only (see migration 0003).
fn line_string_zm(points: &[RecordedPoint]) -> String {
    let known: Vec<Option<f64>> = points.iter().map(|point| point.ele).collect();
    let elevations: Vec<f64> =
        gpx_format::fill_missing_elevations(&known).unwrap_or_else(|| vec![0.0; points.len()]);
    let mut wkt = String::with_capacity(points.len() * 56 + 16);
    wkt.push_str("LINESTRING ZM (");
    for (index, (point, ele)) in points.iter().zip(elevations).enumerate() {
        if index > 0 {
            wkt.push_str(", ");
        }
        let unix_seconds: f64 = point.time.unix_timestamp_nanos() as f64 / 1e9;
        write!(
            wkt,
            "{:.7} {:.7} {:.2} {:.3}",
            point.lon, point.lat, ele, unix_seconds
        )
        .expect("writing to a String cannot fail");
    }
    wkt.push(')');
    wkt
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    fn point(time: OffsetDateTime, lat: f64, ele: Option<f64>) -> RecordedPoint {
        RecordedPoint {
            time,
            lat,
            lon: 10.25,
            ele,
            speed: None,
        }
    }

    #[test]
    fn writes_longitude_first_with_elevation_and_time() {
        let points = [
            point(datetime!(2026-08-01 0:00 UTC), 44.0, Some(1000.0)),
            point(datetime!(2026-08-01 0:00:01.5 UTC), 44.001, Some(1002.5)),
        ];
        assert_eq!(
            line_string_zm(&points),
            "LINESTRING ZM (10.2500000 44.0000000 1000.00 1785542400.000, \
             10.2500000 44.0010000 1002.50 1785542401.500)"
        );
    }

    #[test]
    fn fills_missing_elevations_for_the_geometry() {
        let at = datetime!(2026-08-01 0:00 UTC);
        let points = [point(at, 44.0, None), point(at, 44.001, Some(1002.5))];
        assert_eq!(
            line_string_zm(&points),
            "LINESTRING ZM (10.2500000 44.0000000 1002.50 1785542400.000, \
             10.2500000 44.0010000 1002.50 1785542400.000)"
        );
        let unknown = [point(at, 44.0, None), point(at, 44.001, None)];
        assert!(line_string_zm(&unknown).contains("44.0010000 0.00 "));
    }
}
