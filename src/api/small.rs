//! Lets administrators have smaller copies made of what is in the library.

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use sqlx::AssertSqlSafe;
use utoipa::ToSchema;

use super::AppState;
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::small::{self, WORTHWHILE},
};

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct SmallFiles {
    /// Whether this server can make them
    #[sqlx(default)]
    available: bool,
    /// Large songs that nobody asked a copy of
    missing: i64,
    waiting: i64,
    ready: i64,
    failed: i64,
    /// Bytes that the copies use
    size: i64,
    /// Bytes of the originals of these copies
    original_size: i64,
}

async fn load(state: &AppState) -> Result<Json<SmallFiles>, ApiError> {
    let sql = format!(
        "SELECT count(*) FILTER (WHERE state = 'waiting') AS waiting,
            count(*) FILTER (WHERE state = 'ready') AS ready,
            count(*) FILTER (WHERE state = 'failed') AS failed,
            count(*) FILTER (WHERE state IS NULL AND {WORTHWHILE}) AS missing,
            coalesce(sum(small_files.size), 0) AS size,
            coalesce(sum(audio_files.size) FILTER (WHERE state = 'ready'), 0) AS original_size
         FROM recordings JOIN audio_files ON audio_files.id = recordings.audio_file_id
         LEFT JOIN small_files ON small_files.audio_file_id = audio_files.id"
    );
    let mut found: SmallFiles = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_one(&state.db)
        .await?;
    found.available = state.small.available;
    Ok(Json(found))
}

/// Get the progress of making smaller files
#[utoipa::path(
    get, path = "/small-files", operation_id = "getSmallFiles", tag = "system",
    security(("bearer" = [])),
    responses(
        (status = 200, body = SmallFiles, description = "Counts of songs in the library"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn get_small_files(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<SmallFiles>, ApiError> {
    user.require_admin()?;
    load(&state).await
}

/// Make smaller files for all large songs that have none
///
/// Continues in the background, also after a restart.
#[utoipa::path(
    post, path = "/small-files", operation_id = "makeSmallFiles", tag = "system",
    security(("bearer" = [])),
    responses(
        (status = 200, body = SmallFiles, description = "They are waiting now"),
        (status = "4XX", body = ErrorBody, description = "Not available, or not an administrator"),
    )
)]
pub async fn make_small_files(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<SmallFiles>, ApiError> {
    user.require_admin()?;
    if !state.small.available {
        return Err(ApiError::invalid(
            "This server cannot make smaller files, because ffmpeg is missing.",
        ));
    }
    small::request_all(&state.db).await?;
    state.small.wake();
    load(&state).await
}

/// Stop making smaller files
///
/// Forgets all songs that are waiting, and keeps their originals. Finished files stay.
#[utoipa::path(
    delete, path = "/small-files", operation_id = "stopSmallFiles", tag = "system",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Nothing is waiting any more"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn stop_small_files(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<StatusCode, ApiError> {
    user.require_admin()?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM small_files WHERE state = 'waiting'")
        .execute(&mut *db)
        .await?;
    small::keep_originals(&mut db).await?;
    db.commit().await?;
    state.library.wake_bucket();
    Ok(StatusCode::NO_CONTENT)
}
