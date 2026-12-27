use std::{path::PathBuf, time::Duration};

use axum::{
    Json,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderValue, header},
    response::{IntoResponse, Redirect, Response},
};
use serde::{Deserialize, Serialize};
use tower_http::services::ServeFile;
use utoipa::{IntoParams, ToSchema};

use super::{AppState, extract::Query};
use crate::{
    auth::{
        now,
        session::{self, CurrentUser},
    },
    error::{ApiError, ErrorBody},
    library::{bucket, mime, token},
};

#[derive(Serialize, ToSchema)]
pub struct MediaToken {
    token: String,
    /// Unix time in seconds
    expires_at: i64,
}

/// Get a token for media addresses
///
/// It only opens media, and stops working when this device signs out.
#[utoipa::path(
    get, path = "/me/media-token", operation_id = "getMediaToken", tag = "media",
    security(("bearer" = [])),
    responses((status = 200, body = MediaToken, description = "Valid for 12 to 24 hours"))
)]
pub async fn media_token(State(state): State<AppState>, user: CurrentUser) -> Json<MediaToken> {
    let (token, expires_at) = token::create(&state.library.secret, &user.session_id, now());
    Json(MediaToken { token, expires_at })
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Access {
    /// From `/me/media-token`
    token: String,
}

async fn authorize(state: &AppState, access: &Access) -> Result<(), ApiError> {
    let session = token::verify(&state.library.secret, &access.token, now());
    let session = session.ok_or(ApiError::Unauthorized)?;
    if session::is_active(&state.db, session).await? {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}

async fn serve(path: PathBuf, mime: &'static str, request: Request) -> Result<Response, ApiError> {
    // Larger reads mean fewer movements of the disk when several people listen.
    let response = ServeFile::new(&path)
        .with_buf_chunk_size(256 * 1024)
        .try_call(request)
        .await
        .map_err(|error| ApiError::internal("cannot read media", error))?;
    if response.status().as_u16() == 404 {
        return Err(ApiError::internal("media file is missing", path.display()));
    }
    let mut response = response.map(Body::new);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(response)
}

/// Stream a song
///
/// Supports byte ranges. The file may be at another address, which works for
/// 12 to 24 hours. If only the smaller copy was kept, this is that one.
#[utoipa::path(
    get, path = "/media/audio/{id}", operation_id = "getAudio", tag = "media",
    params(("id" = String, Path), Access),
    responses(
        (status = 200, description = "The whole file", content_type = "audio/*"),
        (status = 206, description = "The requested range", content_type = "audio/*"),
        (status = 307, description = "`Location` holds the address of the file"),
        (status = "4XX", body = ErrorBody, description = "Invalid token or no such file"),
    )
)]
pub async fn audio(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(access): Query<Access>,
    request: Request,
) -> Result<Response, ApiError> {
    authorize(&state, &access).await?;
    let (sha256, format, moved, duration): (String, String, bool, i64) = sqlx::query_as(
        "SELECT sha256, iif(original = 'gone', 'opus', format),
            iif(original = 'gone', small_files.in_bucket, audio_files.in_bucket),
            duration_ms
         FROM audio_files LEFT JOIN small_files ON audio_file_id = id
         WHERE id = ? AND (original <> 'gone' OR state = 'ready')",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    song(&state, &sha256, &format, moved, duration, request).await
}

/// Sends a file, or the address of one that moved to the bucket.
async fn song(
    state: &AppState,
    sha256: &str,
    format: &str,
    moved: bool,
    duration_ms: i64,
    request: Request,
) -> Result<Response, ApiError> {
    let path = state.library.audio_path(sha256, format);
    if let Some(bucket) = &state.library.bucket
        // It may have moved just now, or since the backup that this database comes from.
        && (moved || !path.is_file())
    {
        let mode = request.headers().get("sec-fetch-mode");
        let cors = mode.is_some_and(|mode| mode == "cors");
        let key = bucket::key(sha256, format);
        let link = bucket.storage.link(&key, now(), cors);
        return Ok(Redirect::temporary(&link).into_response());
    }
    // Not for downloads, which get the whole file at once.
    let player = request.headers().get("sec-fetch-dest");
    if player.is_some_and(|kind| kind == "audio") {
        let duration = Duration::from_millis(duration_ms.max(0) as u64);
        state.library.start_playing(&path, duration);
    }
    serve(path, mime(format), request).await
}

/// Stream the smaller copy of a song
///
/// Only for songs that have one. Supports byte ranges. The file may be at another
/// address, which works for 12 to 24 hours.
#[utoipa::path(
    get, path = "/media/small/{id}", operation_id = "getSmallAudio", tag = "media",
    params(("id" = String, Path, description = "The same as for the original"), Access),
    responses(
        (status = 200, description = "The whole file", content_type = "audio/ogg"),
        (status = 206, description = "The requested range", content_type = "audio/ogg"),
        (status = 307, description = "`Location` holds the address of the file"),
        (status = "4XX", body = ErrorBody, description = "Invalid token or no such file"),
    )
)]
pub async fn small(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(access): Query<Access>,
    request: Request,
) -> Result<Response, ApiError> {
    authorize(&state, &access).await?;
    let (sha256, moved, duration): (String, bool, i64) = sqlx::query_as(
        "SELECT sha256, small_files.in_bucket, duration_ms
         FROM small_files JOIN audio_files ON audio_files.id = audio_file_id
         WHERE audio_file_id = ? AND state = 'ready'",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    song(&state, &sha256, "opus", moved, duration, request).await
}

/// Get a cover image
#[utoipa::path(
    get, path = "/media/images/{id}", operation_id = "getImage", tag = "media",
    params(("id" = String, Path), Access),
    responses(
        (status = 200, description = "The image", content_type = "image/*"),
        (status = "4XX", body = ErrorBody, description = "Invalid token or no such image"),
    )
)]
pub async fn image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(access): Query<Access>,
    request: Request,
) -> Result<Response, ApiError> {
    authorize(&state, &access).await?;
    let (id, format): (String, String) =
        sqlx::query_as("SELECT id, format FROM images WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db)
            .await?
            .ok_or(ApiError::NotFound)?;
    let mime = match format.as_str() {
        "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "image/webp",
    };
    serve(state.library.image_path(&id, &format), mime, request).await
}
