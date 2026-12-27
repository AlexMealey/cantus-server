use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Serialize;
use sqlx::AssertSqlSafe;
use utoipa::ToSchema;

use super::AppState;
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{
        history::{self, BLOCKERS, LIFETIME},
        search,
    },
};

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Change {
    id: i64,
    /// `edit_album`, `delete_album`, `merge_albums`, `edit_artist`,
    /// `merge_artists`, `merge_songs`, `edit_song`, `edit_lyrics`,
    /// `find_tags`, `find_lyrics` or `fix_artists`
    kind: String,
    /// What it was about, such as an album's title
    summary: String,
    username: String,
    created_at: i64,
    /// It cannot be undone after this
    expires_at: i64,
    /// Newer changes to the same music that have to be undone first
    blockers: i64,
    /// Space that is freed when this is forgotten
    kept_bytes: i64,
}

/// List what can still be undone
///
/// Yours, or everyone's with `edit_any`.
#[utoipa::path(
    get, path = "/changes", operation_id = "listChanges", tag = "history",
    security(("bearer" = [])),
    responses((status = 200, body = Vec<Change>, description = "Newest first, at most 200"))
)]
pub async fn list_changes(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<Vec<Change>>, ApiError> {
    let changes = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT changes.id, kind, summary, username, changes.created_at,
            changes.created_at + {LIFETIME} AS expires_at, {BLOCKERS} AS blockers,
            (SELECT coalesce(sum(size), 0) FROM playable_files WHERE id IN
                (SELECT id FROM change_refs WHERE change_id = changes.id AND kind = 'audio')
             AND id NOT IN (SELECT audio_file_id FROM recordings)) AS kept_bytes
         FROM changes JOIN users ON users.id = user_id
         WHERE ?1 OR user_id = ?2 ORDER BY changes.id DESC LIMIT 200"
    )))
    .bind(user.require(Permission::EditAny).is_ok())
    .bind(&user.account.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(changes))
}

async fn check(
    db: &mut sqlx::SqliteConnection,
    user: &CurrentUser,
    id: i64,
    others: Permission,
) -> Result<(), ApiError> {
    let owner: Option<String> = sqlx::query_scalar("SELECT user_id FROM changes WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    match owner {
        Some(owner) if owner == user.account.id => Ok(()),
        Some(_) if user.require(others).is_ok() => Ok(()),
        _ => Err(ApiError::NotFound),
    }
}

/// Undo a change
#[utoipa::path(
    post, path = "/changes/{id}/undo", operation_id = "undoChange", tag = "history",
    security(("bearer" = [])),
    params(("id" = i64, Path)),
    responses(
        (status = 204, description = "Everything is as it was before"),
        (status = "4XX", body = ErrorBody, description = "Not yours, or something else changed since"),
    )
)]
pub async fn undo_change(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    check(&mut db, &user, id, Permission::EditAny).await?;
    history::undo(&mut db, id).await?;
    search::rebuild(&mut db).await?;
    db.commit().await.map_err(history::conflict)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Forget a change for good, freeing the space it uses
#[utoipa::path(
    delete, path = "/changes/{id}", operation_id = "forgetChange", tag = "history",
    security(("bearer" = [])),
    params(("id" = i64, Path)),
    responses(
        (status = 204, description = "It can no longer be undone"),
        (status = 404, body = ErrorBody, description = "No such change, or not yours"),
    )
)]
pub async fn forget_change(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    check(&mut db, &user, id, Permission::DeleteAny).await?;
    sqlx::query("DELETE FROM changes WHERE id = ?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    db.commit().await?;
    state.clean_up().await;
    Ok(StatusCode::NO_CONTENT)
}
