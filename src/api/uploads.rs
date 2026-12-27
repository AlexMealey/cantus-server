//! Resumable uploads with the tus protocol (https://tus.io), version 1.0.0,
//! with its creation and termination extensions.

use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    body::Body as RawBody,
    extract::{Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::IntoResponse,
};
use base64ct::{Base64, Encoding};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    AppState,
    library::{AudioInfo, Existing, find_existing},
};
use crate::{
    auth::{now, permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{
        audio::{self, InspectError},
        small::{BYTES_PER_MS, CONVERTIBLE},
    },
};

const MAX_SIZE: u64 = 1024 * 1024 * 1024;
/// A connection that sends nothing for this long is given up.
const IDLE: Duration = Duration::from_secs(30);

pub const LENGTH: HeaderName = HeaderName::from_static("upload-length");
pub const OFFSET: HeaderName = HeaderName::from_static("upload-offset");
pub const METADATA: HeaderName = HeaderName::from_static("upload-metadata");
pub const RESUMABLE: HeaderName = HeaderName::from_static("tus-resumable");
const VERSION: HeaderValue = HeaderValue::from_static("1.0.0");

#[derive(sqlx::FromRow)]
struct UploadRow {
    id: String,
    filename: String,
    size: i64,
    state: UploadState,
    error: Option<String>,
    audio_file_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum UploadState {
    /// Bytes are missing, or the finished file is being checked.
    Receiving,
    /// Can be published.
    Ready,
    /// Not usable; see `error`.
    Failed,
}

#[derive(Serialize, ToSchema)]
pub struct Upload {
    id: String,
    filename: String,
    size: i64,
    received: i64,
    state: UploadState,
    error: Option<String>,
    audio: Option<AudioInfo>,
    /// The song that already has exactly this audio. Publishing links to it.
    existing: Option<Existing>,
    /// About how large a smaller copy would be. Missing if it would not be smaller,
    /// there is one already, or this server cannot make one.
    smaller_size: Option<i64>,
    /// Whether the smaller copy can replace the original; see `keep_lossless` and `keep_lossy`
    original_optional: bool,
}

fn check_version(headers: &HeaderMap) -> Result<(), ApiError> {
    if headers.get(RESUMABLE) == Some(&VERSION) {
        Ok(())
    } else {
        Err(ApiError::invalid(
            "This needs version 1.0.0 of the tus protocol.",
        ))
    }
}

fn number(headers: &HeaderMap, name: &HeaderName) -> Result<u64, ApiError> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .ok_or_else(|| ApiError::invalid(format!("The {name} header is missing or invalid.")))
}

fn filename(headers: &HeaderMap) -> String {
    let name = || {
        let pairs = headers.get(METADATA)?.to_str().ok()?.split(',');
        let encoded = pairs
            .filter_map(|pair| pair.trim().split_once(' '))
            .find(|(key, _)| *key == "filename")?
            .1;
        String::from_utf8(Base64::decode_vec(encoded).ok()?).ok()
    };
    let name = name().unwrap_or_default();
    match name.trim() {
        "" => "Unnamed file".into(),
        name => name.chars().take(255).collect(),
    }
}

async fn find(state: &AppState, user: &CurrentUser, id: &str) -> Result<UploadRow, ApiError> {
    user.require(Permission::Upload)?;
    sqlx::query_as("SELECT * FROM uploads WHERE id = ? AND user_id = ?")
        .bind(id)
        .bind(&user.account.id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::NotFound)
}

/// The size of the file on disk is the truth, even after a crash.
async fn received(state: &AppState, upload: &UploadRow) -> Result<u64, ApiError> {
    if upload.state != UploadState::Receiving {
        return Ok(upload.size as u64);
    }
    fs::metadata(state.library.upload_path(&upload.id))
        .await
        .map(|file| file.len())
        .map_err(|error| ApiError::internal("cannot read upload", error))
}

/// Start an upload
///
/// Follows tus 1.0.0: send `Tus-Resumable`, `Upload-Length` and optionally
/// `Upload-Metadata` with a `filename`.
#[utoipa::path(
    post, path = "/uploads", operation_id = "createUpload", tag = "uploads",
    security(("bearer" = [])),
    responses(
        (status = 201, description = "`Location` holds the address for the data"),
        (status = "4XX", body = ErrorBody, description = "Not allowed or too large"),
        (status = 507, body = ErrorBody, description = "The disk is nearly full"),
    )
)]
pub async fn create_upload(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    user.require(Permission::Upload)?;
    check_version(&headers)?;
    let size = number(&headers, &LENGTH)?;
    if size == 0 {
        return Err(ApiError::invalid("This file is empty."));
    }
    if size > MAX_SIZE {
        return Err(ApiError::TooLarge);
    }

    let id = Uuid::new_v4().to_string();
    let _files = state.library.files.lock().await;
    let promised: i64 =
        sqlx::query_scalar("SELECT coalesce(sum(size), 0) FROM uploads WHERE state = 'receiving'")
            .fetch_one(&state.db)
            .await?;
    let space = state.library.has_space(size, promised as u64);
    if !space.map_err(|error| ApiError::internal("cannot read free space", error))? {
        tracing::warn!("upload refused: the disk is nearly full");
        return Err(ApiError::DiskFull);
    }
    fs::File::create(state.library.upload_path(&id))
        .await
        .map_err(|error| ApiError::internal("cannot create upload", error))?;
    sqlx::query("INSERT INTO uploads (id, user_id, filename, size) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(&user.account.id)
        .bind(filename(&headers))
        .bind(size as i64)
        .execute(&state.db)
        .await?;
    let location = HeaderValue::from_str(&format!("/api/v1/uploads/{id}")).expect("a valid path");
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, location), (RESUMABLE, VERSION)],
    ))
}

/// Ask how much of an upload has arrived
#[utoipa::path(
    head, path = "/uploads/{id}", operation_id = "getUploadOffset", tag = "uploads",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses((status = 200, description = "See the `Upload-Offset` header"))
)]
pub async fn upload_offset(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let upload = find(&state, &user, &id).await?;
    let offset = received(&state, &upload).await?;
    Ok([
        (OFFSET, HeaderValue::from(offset)),
        (LENGTH, HeaderValue::from(upload.size)),
        (RESUMABLE, VERSION),
    ])
}

/// Send the next part of an upload
#[utoipa::path(
    patch, path = "/uploads/{id}", operation_id = "sendUpload", tag = "uploads",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body(content = Vec<u8>, content_type = "application/offset+octet-stream"),
    responses(
        (status = 204, description = "Stored; see the `Upload-Offset` header"),
        (status = "4XX", body = ErrorBody, description = "Wrong offset, or another connection is sending"),
    )
)]
pub async fn send_upload(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: RawBody,
) -> Result<impl IntoResponse, ApiError> {
    check_version(&headers)?;
    let offset = number(&headers, &OFFSET)?;
    if headers.get(header::CONTENT_TYPE).map(HeaderValue::as_bytes)
        != Some(b"application/offset+octet-stream")
    {
        return Err(ApiError::invalid(
            "The Content-Type must be application/offset+octet-stream.",
        ));
    }
    let guard = state
        .library
        .start_writing(&id)
        .ok_or(ApiError::UploadBusy)?;
    let upload = find(&state, &user, &id).await?;
    if received(&state, &upload).await? != offset {
        return Err(ApiError::UploadOffset);
    }
    // A task of its own finishes writing even if the connection breaks and
    // this request is dropped. Otherwise a retry could overlap with it.
    let task = tokio::spawn(async move {
        let _guard = guard;
        let size = upload.size as u64;
        let received = if upload.state == UploadState::Receiving {
            append(&state, &id, offset, size, body).await?
        } else {
            offset
        };
        if received == size {
            finish(&state, &id).await?;
        }
        Ok::<u64, ApiError>(received)
    });
    let received = task
        .await
        .map_err(|error| ApiError::internal("upload task failed", error))??;
    Ok((
        StatusCode::NO_CONTENT,
        [(OFFSET, HeaderValue::from(received)), (RESUMABLE, VERSION)],
    ))
}

async fn append(
    state: &AppState,
    id: &str,
    offset: u64,
    size: u64,
    body: RawBody,
) -> Result<u64, ApiError> {
    let failed = |error| ApiError::internal("cannot store upload", error);
    let mut file = OpenOptions::new()
        .append(true)
        .open(state.library.upload_path(id))
        .await
        .map_err(failed)?;
    let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, &mut file);
    let mut chunks = body.into_data_stream();
    let mut received = offset;
    let mut result = Ok(());
    // Whatever arrives before a problem is kept, so that the client can resume.
    loop {
        let chunk = match tokio::time::timeout(IDLE, chunks.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(None) => break,
            Ok(Some(Err(_))) | Err(_) => {
                result = Err(ApiError::invalid(
                    "The connection broke. Resume the upload.",
                ));
                break;
            }
        };
        if received + chunk.len() as u64 > size {
            result = Err(ApiError::TooLarge);
            break;
        }
        file.write_all(&chunk).await.map_err(failed)?;
        received += chunk.len() as u64;
    }
    file.flush().await.map_err(failed)?;
    sqlx::query("UPDATE uploads SET updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(&state.db)
        .await?;
    result.map(|()| received)
}

/// Checks a complete file and moves it into the library's storage, or drops it
/// if the same audio is there already. Does nothing the second time.
async fn finish(state: &AppState, id: &str) -> Result<(), ApiError> {
    let library = &state.library;
    let _slot = library.processing.acquire().await.expect("never closed");
    let open: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM uploads WHERE id = ? AND state = 'receiving'")
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    if open.is_none() {
        return Ok(());
    }
    let path = Arc::new(library.upload_path(id));
    let task_path = path.clone();
    let inspected = tokio::task::spawn_blocking(move || {
        let inspected = audio::inspect(&task_path)?;
        // The file must survive a power cut before the database says it exists.
        std::fs::File::open(&*task_path)?.sync_all()?;
        Ok(inspected)
    })
    .await
    .map_err(|error| ApiError::internal("file check failed", error))?;

    let info = match inspected {
        Ok(info) => info,
        Err(InspectError::Io(error)) => {
            return Err(ApiError::internal("cannot read upload", error));
        }
        Err(InspectError::Unusable(reason)) => {
            sqlx::query("UPDATE uploads SET state = 'failed', error = ? WHERE id = ?")
                .bind(reason)
                .bind(id)
                .execute(&state.db)
                .await?;
            let _ = fs::remove_file(&*path).await;
            return Ok(());
        }
    };

    let _files = library.files.lock().await;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let known: Option<(String, bool)> = sqlx::query_as(
        "SELECT id, original = 'gone' AND sha256 = ?2 FROM audio_files
         WHERE audio_hash = ?1 OR sha256 = ?2",
    )
    .bind(&info.audio_hash)
    .bind(&info.sha256)
    .fetch_optional(&mut *db)
    .await?;
    let is_new = known.is_none();
    // Publishing can bring back an original of which only the smaller copy is left.
    let (audio_file_id, restores) = known.unwrap_or_else(|| (Uuid::new_v4().to_string(), false));
    if is_new {
        sqlx::query(
            "INSERT INTO audio_files (id, sha256, audio_hash, format, size, duration_ms, bitrate,
                sample_rate, channels, bit_depth)
             SELECT ?, ?, ?, ?, size, ?, ?, ?, ?, ? FROM uploads WHERE id = ?",
        )
        .bind(&audio_file_id)
        .bind(&info.sha256)
        .bind(&info.audio_hash)
        .bind(info.format)
        .bind(info.duration_ms)
        .bind(info.bitrate)
        .bind(info.sample_rate)
        .bind(info.channels)
        .bind(info.bit_depth)
        .bind(id)
        .execute(&mut *db)
        .await?;
    }
    let updated = sqlx::query("UPDATE uploads SET state = 'ready', audio_file_id = ? WHERE id = ?")
        .bind(&audio_file_id)
        .bind(id)
        .execute(&mut *db)
        .await?;
    if updated.rows_affected() == 0 {
        // Cancelled in the meantime.
        return Ok(());
    }
    if is_new {
        let target = library.audio_path(&info.sha256, info.format);
        super::library::store(&path, &target).await?;
    }
    db.commit().await?;
    if !is_new && !restores {
        let _ = fs::remove_file(&*path).await;
    }
    Ok(())
}

/// Get the result of an upload
#[utoipa::path(
    get, path = "/uploads/{id}", operation_id = "getUpload", tag = "uploads",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = Upload, description = "What is known about the file"),
        (status = 404, body = ErrorBody, description = "Expired, published or not yours"),
    )
)]
pub async fn get_upload(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<Upload>, ApiError> {
    let mut upload = find(&state, &user, &id).await?;
    let mut offset = received(&state, &upload).await?;
    if upload.state == UploadState::Receiving && offset == upload.size as u64 {
        // The server stopped between the last byte and the check.
        finish(&state, &id).await?;
        upload = find(&state, &user, &id).await?;
        offset = upload.size as u64;
    }
    let mut db = state.db.acquire().await?;
    let (audio, existing) = match &upload.audio_file_id {
        Some(file) => (
            sqlx::query_as("SELECT * FROM playable_files WHERE id = ?")
                .bind(file)
                .fetch_optional(&mut *db)
                .await?,
            find_existing(&mut db, file).await?,
        ),
        None => (None, None),
    };
    let smaller_size: Option<i64> = match &upload.audio_file_id {
        Some(file) if state.small.available => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT duration_ms * {BYTES_PER_MS} FROM audio_files WHERE id = ? AND {CONVERTIBLE}
                 AND id NOT IN (SELECT audio_file_id FROM small_files)"
            )))
            .bind(file)
            .fetch_optional(&mut *db)
            .await?
        }
        _ => None,
    };
    Ok(Json(Upload {
        original_optional: smaller_size.is_some() && existing.is_none(),
        id: upload.id,
        filename: upload.filename,
        size: upload.size,
        received: offset as i64,
        state: upload.state,
        error: upload.error,
        audio,
        existing,
        smaller_size,
    }))
}

/// Cancel an upload
#[utoipa::path(
    delete, path = "/uploads/{id}", operation_id = "cancelUpload", tag = "uploads",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "Removed"),
        (status = "4XX", body = ErrorBody, description = "Not yours, or data is arriving right now"),
    )
)]
pub async fn cancel_upload(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let upload = find(&state, &user, &id).await?;
    let _guard = state
        .library
        .start_writing(&id)
        .ok_or(ApiError::UploadBusy)?;
    sqlx::query("DELETE FROM uploads WHERE id = ?")
        .bind(&upload.id)
        .execute(&state.db)
        .await?;
    let _ = fs::remove_file(state.library.upload_path(&upload.id)).await;
    state.clean_up().await;
    Ok((StatusCode::NO_CONTENT, [(RESUMABLE, VERSION)]))
}
