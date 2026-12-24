use std::time::Duration;

use axum::{Json, extract::State};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::AppState;
use crate::{
    auth::{DAY, now, session::CurrentUser},
    error::{ApiError, ErrorBody},
};

#[derive(Debug, Serialize, ToSchema)]
pub struct Health {
    status: HealthStatus,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    Ok,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ServerInfo {
    /// Generated once per server; stays the same across restarts and updates.
    pub id: Uuid,
    pub name: String,
    pub version: String,
    /// Whether the first administrator still has to be created.
    pub setup_required: bool,
}

/// Check that the server can read its database
#[utoipa::path(
    get,
    path = "/health",
    operation_id = "getHealth",
    tag = "system",
    responses(
        (status = 200, body = Health, description = "The server is healthy"),
        (status = 503, body = ErrorBody, description = "The database is unavailable"),
    )
)]
pub async fn get_health(State(state): State<AppState>) -> Result<Json<Health>, ApiError> {
    // Reads a real table: `SELECT 1` succeeds without touching the file.
    let query = sqlx::query("SELECT id FROM server_identity").fetch_one(&state.db);
    match tokio::time::timeout(Duration::from_secs(2), query).await {
        Ok(Ok(_)) => Ok(Json(Health {
            status: HealthStatus::Ok,
        })),
        Ok(Err(error)) => {
            tracing::error!(%error, "health check query failed");
            Err(ApiError::DatabaseUnavailable)
        }
        Err(_) => {
            tracing::error!("health check query timed out");
            Err(ApiError::DatabaseUnavailable)
        }
    }
}

/// Identify this server
#[utoipa::path(
    get,
    path = "/server",
    operation_id = "getServer",
    tag = "system",
    responses((status = 200, body = ServerInfo, description = "Server identity"))
)]
pub async fn get_server(State(state): State<AppState>) -> Result<Json<ServerInfo>, ApiError> {
    let mut server = state.server;
    if server.setup_required {
        let mut db = state.db.acquire().await?;
        server.setup_required = !super::has_users(&mut db).await?;
    }
    Ok(Json(server))
}

#[derive(Serialize, ToSchema)]
pub struct LastBackup {
    /// Unix time in seconds
    created_at: i64,
    /// Bytes
    size: u64,
}

#[derive(Serialize, ToSchema)]
pub struct BackupStatus {
    /// Missing until the first night after setup
    last: Option<LastBackup>,
    /// The last one is older than it should be; the server's log says why.
    overdue: bool,
}

/// See when the database was last backed up
#[utoipa::path(
    get,
    path = "/settings/backup",
    operation_id = "getBackupStatus",
    tag = "system",
    security(("bearer" = [])),
    responses(
        (status = 200, body = BackupStatus, description = "The last nightly backup"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn get_backup(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<BackupStatus>, ApiError> {
    user.require_admin()?;
    let last = state
        .backups
        .latest_nightly()
        .map_err(|error| ApiError::internal("cannot read the backup folder", error))?;
    let overdue = |created_at| now() - created_at > 2 * DAY;
    Ok(Json(BackupStatus {
        overdue: last.as_ref().is_some_and(|last| overdue(last.created_at)),
        last: last.map(|last| LastBackup {
            created_at: last.created_at,
            size: last.size,
        }),
    }))
}
