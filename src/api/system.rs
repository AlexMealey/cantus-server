use std::time::Duration;

use axum::{Json, extract::State};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::AppState;
use crate::error::{ApiError, ErrorBody};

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
