//! HTTP handlers. Every handler takes an [`AuthenticatedUser`] first, so unauthenticated requests
//! are rejected before the body is read.

use aret_auth::AuthenticatedUser;
use aret_common::error::{ApiError, ProblemDetails};
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::IntoResponse;
use serde::Deserialize;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::gpx_format;
use crate::model::{
    NewTrack, PageCursor, PointBatch, TrackDetail, TrackPage, TrackSummary, TrackUpdate,
    ValidBatch, ValidTrack,
};
use crate::store::{self, AppendOutcome, SaveOutcome, UpdateOutcome};

/// Page size when the client doesn't ask for one.
const DEFAULT_PAGE_SIZE: u32 = 20;
/// Largest page size a client may ask for.
const MAX_PAGE_SIZE: u32 = 100;

/// `POST /v1/tracks`: 201 for a new track, 200 if this user already saved this id (retry),
/// 409 if another user's track has it.
#[utoipa::path(post, path = "/v1/tracks", tag = "tracks", security(("bearer" = [])),
    request_body = NewTrack,
    responses(
        (status = 201, description = "Saved", body = TrackSummary),
        (status = 200, description = "Already saved by this user (a retry)", body = TrackSummary),
        (status = 400, description = "Invalid track", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "Another user's track has this id", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 410, description = "The user deleted this track (DELETE): it stays deleted", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn create_track(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    body: Result<Json<NewTrack>, JsonRejection>,
) -> Result<(StatusCode, Json<TrackSummary>), ApiError> {
    let owner = owner_id(&user)?;
    let Json(new_track) =
        body.map_err(|rejection| ApiError::bad_request(&rejection.body_text()))?;
    save(&pool, owner, new_track).await
}

/// Query string of `POST /v1/tracks/gpx`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GpxUploadQuery {
    /// Client-generated track id (UUID v7), as for `POST /v1/tracks`: makes uploads idempotent.
    pub id: Uuid,
    /// Overrides the track name from the file.
    pub title: Option<String>,
}

/// `POST /v1/tracks/gpx?id=&title=` with a GPX file as the body: same rules and answers as
/// `POST /v1/tracks`.
#[utoipa::path(post, path = "/v1/tracks/gpx", tag = "tracks", security(("bearer" = [])),
    params(GpxUploadQuery),
    request_body(content = String, content_type = "application/gpx+xml", description = "A GPX 1.1 file"),
    responses(
        (status = 201, description = "Saved", body = TrackSummary),
        (status = 200, description = "Already saved by this user (a retry)", body = TrackSummary),
        (status = 400, description = "Invalid GPX or track", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "Another user's track has this id", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 410, description = "The user deleted this track (DELETE): it stays deleted", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn import_gpx(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    query: Result<Query<GpxUploadQuery>, QueryRejection>,
    body: Bytes,
) -> Result<(StatusCode, Json<TrackSummary>), ApiError> {
    let owner = owner_id(&user)?;
    let Query(query) = query.map_err(|rejection| ApiError::bad_request(&rejection.body_text()))?;
    let imported = gpx_format::parse_track(&body)?;
    let new_track = NewTrack {
        id: query.id,
        title: query.title.unwrap_or(imported.title),
        points: imported.points,
    };
    save(&pool, owner, new_track).await
}

/// `GET /v1/tracks/{id}/gpx`: one of the user's tracks as a GPX 1.1 download.
#[utoipa::path(get, path = "/v1/tracks/{id}/gpx", tag = "tracks", security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "Track id")),
    responses(
        (status = 200, description = "GPX 1.1 file (attachment)", body = String, content_type = "application/gpx+xml"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such track for this user", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn export_gpx(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(track) = get_track(State(pool), user, id).await?;
    let bytes: Vec<u8> = gpx_format::write_track(&track).map_err(|error| {
        tracing::error!(%error, "GPX export failed");
        ApiError::internal()
    })?;
    // The file name uses only the date and id: no user text in a response header
    let date = track.summary.started_at.date();
    let disposition = format!(
        "attachment; filename=\"aret-{date}-{}.gpx\"",
        track.summary.id
    );
    Ok((
        [
            (CONTENT_TYPE, "application/gpx+xml".to_owned()),
            (CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    ))
}

/// Validates and stores a track; 201 new, 200 already saved by this user, 409 id taken.
async fn save(
    pool: &PgPool,
    owner: Uuid,
    new_track: NewTrack,
) -> Result<(StatusCode, Json<TrackSummary>), ApiError> {
    let track = ValidTrack::try_from(new_track)?;

    match store::save_track(pool, owner, &track)
        .await
        .map_err(database_error)?
    {
        SaveOutcome::Created(summary) => Ok((StatusCode::CREATED, Json(summary))),
        SaveOutcome::AlreadySaved(summary) => Ok((StatusCode::OK, Json(summary))),
        SaveOutcome::IdTakenByAnotherUser => Err(ApiError::new(
            StatusCode::CONFLICT,
            "this track id is already in use",
        )),
        SaveOutcome::OwnerDeleted => Err(ApiError::unauthorized("this account was deleted")),
        SaveOutcome::TrackDeleted => Err(track_deleted()),
    }
}

/// Query string of `GET /v1/tracks`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListQuery {
    /// Page size, 1 to 100 (default 20).
    pub limit: Option<u32>,
    /// `next_cursor` from the previous page.
    pub cursor: Option<String>,
    /// Only completed tracks (`true`) or only resumable ones (`false`); all when absent.
    pub completed: Option<bool>,
}

/// `GET /v1/tracks?limit=&cursor=&completed=`: the user's tracks, newest first.
#[utoipa::path(get, path = "/v1/tracks", tag = "tracks", security(("bearer" = [])),
    params(ListQuery),
    responses(
        (status = 200, description = "One page, newest first", body = TrackPage),
        (status = 400, description = "Invalid cursor", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn list_tracks(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<TrackPage>, ApiError> {
    let owner = owner_id(&user)?;
    let Query(query) = query.map_err(|rejection| ApiError::bad_request(&rejection.body_text()))?;
    let limit: u32 = query
        .limit
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let after: Option<PageCursor> = query.cursor.as_deref().map(str::parse).transpose()?;

    // One extra row tells whether another page follows
    let mut items: Vec<TrackSummary> = store::list_summaries(
        &pool,
        owner,
        after.as_ref(),
        query.completed,
        i64::from(limit) + 1,
    )
    .await
    .map_err(database_error)?;
    let page_size = usize::try_from(limit).expect("page size fits in usize");
    let next_cursor = if items.len() > page_size {
        items.truncate(page_size);
        items.last().map(|last| {
            PageCursor {
                started_at: last.started_at,
                id: last.id,
            }
            .to_string()
        })
    } else {
        None
    };
    Ok(Json(TrackPage { items, next_cursor }))
}

/// `GET /v1/tracks/{id}`: one of the user's tracks with all points; 404 for anything else,
/// including other users' tracks (no hint that they exist).
#[utoipa::path(get, path = "/v1/tracks/{id}", tag = "tracks", security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "Track id")),
    responses(
        (status = 200, description = "The track with all its points and breaks", body = TrackDetail),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such track for this user", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn get_track(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<TrackDetail>, ApiError> {
    let owner = owner_id(&user)?;
    let Ok(Path(id)) = id else {
        return Err(ApiError::not_found("no such track"));
    };
    let Some(summary) = store::get_summary(&pool, owner, id)
        .await
        .map_err(database_error)?
    else {
        return Err(ApiError::not_found("no such track"));
    };
    let points = store::get_points(&pool, owner, id)
        .await
        .map_err(database_error)?;
    let breaks = store::get_breaks(&pool, owner, id)
        .await
        .map_err(database_error)?;
    Ok(Json(TrackDetail {
        summary,
        points,
        breaks,
    }))
}

/// `POST /v1/tracks/{id}/points`: appends a batch of a live recording, creating the track (not
/// completed) on its first batch with points. Idempotent, so the app can resend a batch.
#[utoipa::path(post, path = "/v1/tracks/{id}/points", tag = "tracks", security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "Track id, generated by the client (UUID v7)")),
    request_body = PointBatch,
    responses(
        (status = 200, description = "Stored; the track after this batch", body = TrackSummary),
        (status = 400, description = "Invalid batch, or the track would exceed 100,000 points", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such track for this user (a batch without points can't create one; another user's id)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "The track is completed; set completed to false to resume it", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 410, description = "The user deleted this track (DELETE): it stays deleted", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn append_points(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<PointBatch>, JsonRejection>,
) -> Result<Json<TrackSummary>, ApiError> {
    let owner = owner_id(&user)?;
    let Ok(Path(id)) = id else {
        return Err(ApiError::not_found("no such track"));
    };
    if id.is_nil() {
        return Err(ApiError::bad_request("id must not be the nil UUID"));
    }
    let Json(batch) = body.map_err(|rejection| ApiError::bad_request(&rejection.body_text()))?;
    let batch = ValidBatch::try_new(batch, OffsetDateTime::now_utc())?;

    match store::append_points(&pool, owner, id, &batch)
        .await
        .map_err(database_error)?
    {
        AppendOutcome::Appended(summary) => Ok(Json(summary)),
        AppendOutcome::NotFound => Err(ApiError::not_found("no such track")),
        AppendOutcome::Completed => Err(ApiError::new(
            StatusCode::CONFLICT,
            "this track is completed",
        )),
        AppendOutcome::TooManyPoints => Err(ApiError::bad_request(
            "a track can have at most 100000 points",
        )),
        AppendOutcome::OwnerDeleted => Err(ApiError::unauthorized("this account was deleted")),
        AppendOutcome::TrackDeleted => Err(track_deleted()),
    }
}

/// `PATCH /v1/tracks/{id}`: marks a track completed or resumable (and renames it).
#[utoipa::path(patch, path = "/v1/tracks/{id}", tag = "tracks", security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "Track id")),
    request_body = TrackUpdate,
    responses(
        (status = 200, description = "Updated", body = TrackSummary),
        (status = 400, description = "Invalid body", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such track for this user", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 410, description = "The user deleted this track (DELETE): it stays deleted", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn update_track(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<TrackUpdate>, JsonRejection>,
) -> Result<Json<TrackSummary>, ApiError> {
    let owner = owner_id(&user)?;
    let Ok(Path(id)) = id else {
        return Err(ApiError::not_found("no such track"));
    };
    let Json(update) = body.map_err(|rejection| ApiError::bad_request(&rejection.body_text()))?;
    let title: Option<String> = update.valid_title()?;
    match store::update_track(&pool, owner, id, update.completed, title.as_deref())
        .await
        .map_err(database_error)?
    {
        UpdateOutcome::Updated(summary) => Ok(Json(summary)),
        UpdateOutcome::NotFound => Err(ApiError::not_found("no such track")),
        UpdateOutcome::TrackDeleted => Err(track_deleted()),
    }
}

/// `DELETE /v1/tracks/{id}`: deletes one of the user's tracks with its points and breaks.
/// Idempotent: 204 again for a track this user already deleted. Unknown ids and other users'
/// tracks get the same 404, so nobody can probe ids. Later writes to the id answer 410.
#[utoipa::path(delete, path = "/v1/tracks/{id}", tag = "tracks", security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "Track id")),
    responses(
        (status = 204, description = "Deleted (now, or already by an earlier call)"),
        (status = 401, description = "Missing or invalid token", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such track for this user", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn delete_track(
    State(pool): State<PgPool>,
    user: AuthenticatedUser,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let owner = owner_id(&user)?;
    let Ok(Path(id)) = id else {
        return Err(ApiError::not_found("no such track"));
    };
    if store::delete_track(&pool, owner, id)
        .await
        .map_err(database_error)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("no such track"))
    }
}

/// 410: the user deleted this track; the app drops its pending uploads for it.
fn track_deleted() -> ApiError {
    ApiError::new(StatusCode::GONE, "this track was deleted")
}

/// The owner id for stored tracks: the Kratos identity id from the token.
fn owner_id(user: &AuthenticatedUser) -> Result<Uuid, ApiError> {
    Uuid::parse_str(&user.id).map_err(|_| ApiError::unauthorized("token subject is not a user id"))
}

/// Logs a database failure and hides it from the client.
fn database_error(error: sqlx::Error) -> ApiError {
    tracing::error!(%error, "database error");
    ApiError::internal()
}
