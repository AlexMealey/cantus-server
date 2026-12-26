use axum::{Json, extract::Path, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    AppState,
    extract::{Body, ClientIp},
};
use crate::{
    auth::{
        now, password,
        permissions::Role,
        session::{self, Account, CurrentUser, SignedIn},
        token,
    },
    error::{ApiError, ErrorBody},
};

type Reply<T> = Result<Json<T>, ApiError>;

/// Lower-cases a username and checks that it is allowed.
fn username(input: &str) -> Result<String, ApiError> {
    let name = input.trim().to_lowercase();
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if (2..=32).contains(&name.len()) && name.chars().all(allowed) {
        Ok(name)
    } else {
        Err(ApiError::invalid(
            "Use 2 to 32 letters, digits, dots, dashes or underscores for the username.",
        ))
    }
}

async fn insert_user(
    db: &mut sqlx::SqliteConnection,
    name: &str,
    password_hash: &str,
    role: Role,
) -> Result<String, ApiError> {
    let id = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO users (id, username, password_hash, role) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(name)
        .bind(password_hash)
        .bind(role)
        .execute(db)
        .await
        .map_err(|error| match error.as_database_error() {
            Some(cause) if cause.is_unique_violation() => ApiError::UsernameTaken,
            _ => error.into(),
        })?;
    Ok(id)
}

#[derive(Deserialize, ToSchema)]
pub struct SetupRequest {
    /// Printed in the server log while the server has no accounts.
    setup_token: String,
    username: String,
    password: String,
    device_name: String,
}

/// Create the first administrator
#[utoipa::path(
    post, path = "/setup", operation_id = "setUp", tag = "auth",
    request_body = SetupRequest,
    responses(
        (status = 200, body = SignedIn, description = "The administrator exists and is signed in"),
        (status = "4XX", body = ErrorBody, description = "Wrong token, invalid input or already set up"),
    )
)]
pub async fn set_up(
    State(state): State<AppState>,
    Body(input): Body<SetupRequest>,
) -> Reply<SignedIn> {
    let expected = state.setup_token.as_deref().ok_or(ApiError::AlreadySetUp)?;
    // Comparing hashes keeps timing from revealing how much of a guess matched.
    if token::hash(input.setup_token.trim()) != token::hash(expected) {
        return Err(ApiError::LinkInvalid);
    }
    let name = username(&input.username)?;
    let hash = password::hash(input.password).await?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    if super::has_users(&mut db).await? {
        return Err(ApiError::AlreadySetUp);
    }
    let id = insert_user(&mut db, &name, &hash, Role::Admin).await?;
    let signed_in = session::create(&mut db, &id, &input.device_name).await?;
    db.commit().await?;
    Ok(Json(signed_in))
}

#[derive(Deserialize, ToSchema)]
pub struct LoginRequest {
    username: String,
    password: String,
    /// Shown in the person's list of devices.
    device_name: String,
}

/// Sign in on a device
#[utoipa::path(
    post, path = "/auth/login", operation_id = "login", tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, body = SignedIn, description = "Signed in"),
        (status = "4XX", body = ErrorBody, description = "Wrong credentials or too many attempts"),
    )
)]
pub async fn login(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Body(input): Body<LoginRequest>,
) -> Reply<SignedIn> {
    let name = input.username.trim().to_lowercase();
    state.limiter.attempt(ip, &name)?;
    let user: Option<(String, String)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE username = ? AND NOT disabled")
            .bind(&name)
            .fetch_optional(&state.db)
            .await?;
    let (id, stored) = user.unzip();
    let matches = password::verify(input.password, stored.clone()).await?;
    let (Some(id), Some(stored), true) = (id, stored, matches) else {
        return Err(ApiError::InvalidCredentials);
    };
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    // A reset may have finished while this slow check was running.
    let unchanged: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM users WHERE id = ? AND password_hash = ?")
            .bind(&id)
            .bind(&stored)
            .fetch_optional(&mut *db)
            .await?;
    unchanged.ok_or(ApiError::InvalidCredentials)?;
    let signed_in = session::create(&mut db, &id, &input.device_name).await?;
    db.commit().await?;
    state.limiter.succeeded(ip, &name);
    Ok(Json(signed_in))
}

#[derive(Deserialize, ToSchema)]
pub struct RefreshRequest {
    refresh_token: String,
}

/// Replace a device's tokens
#[utoipa::path(
    post, path = "/auth/refresh", operation_id = "refresh", tag = "auth",
    request_body = RefreshRequest,
    responses(
        (status = 200, body = SignedIn, description = "New tokens; the old ones stop working"),
        (status = 401, body = ErrorBody, description = "The session ended; sign in again"),
    )
)]
pub async fn refresh(
    State(state): State<AppState>,
    Body(input): Body<RefreshRequest>,
) -> Reply<SignedIn> {
    Ok(Json(session::refresh(&state, &input.refresh_token).await?))
}

/// Sign out this device
#[utoipa::path(
    post, path = "/auth/logout", operation_id = "logout", tag = "auth",
    security(("bearer" = [])),
    responses((status = 204, description = "Signed out"))
)]
pub async fn logout(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<StatusCode, ApiError> {
    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(&user.session_id)
        .execute(&state.db)
        .await?;
    state.parties.sign_out(&user.account.id, &user.session_id);
    Ok(StatusCode::NO_CONTENT)
}

/// Get your own account
#[utoipa::path(
    get, path = "/me", operation_id = "getMe", tag = "me",
    security(("bearer" = [])),
    responses(
        (status = 200, body = Account, description = "Your account"),
        (status = 401, body = ErrorBody, description = "Not signed in"),
    )
)]
pub async fn me(user: CurrentUser) -> Json<Account> {
    Json(user.account)
}

#[derive(Deserialize, ToSchema)]
pub struct ChangePassword {
    current_password: String,
    new_password: String,
}

/// Change your password and sign out your other devices
#[utoipa::path(
    put, path = "/me/password", operation_id = "changePassword", tag = "me",
    security(("bearer" = [])),
    request_body = ChangePassword,
    responses(
        (status = 204, description = "Changed"),
        (status = "4XX", body = ErrorBody, description = "Wrong current password or invalid new one"),
    )
)]
pub async fn change_password(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    user: CurrentUser,
    Body(input): Body<ChangePassword>,
) -> Result<StatusCode, ApiError> {
    password::validate(&input.new_password)?;
    let name = &user.account.username;
    state.limiter.attempt(ip, name)?;
    if !password::verify(input.current_password, Some(user.password_hash.clone())).await? {
        return Err(ApiError::InvalidCredentials);
    }
    state.limiter.succeeded(ip, name);
    let hash = password::hash(input.new_password).await?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let changed =
        sqlx::query("UPDATE users SET password_hash = ? WHERE id = ? AND password_hash = ?")
            .bind(&hash)
            .bind(&user.account.id)
            .bind(&user.password_hash)
            .execute(&mut *db)
            .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::InvalidCredentials);
    }
    sqlx::query("DELETE FROM sessions WHERE user_id = ? AND id <> ?")
        .bind(&user.account.id)
        .bind(&user.session_id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM links WHERE user_id = ?")
        .bind(&user.account.id)
        .execute(&mut *db)
        .await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Device {
    id: String,
    device_name: String,
    /// Unix time in seconds.
    created_at: i64,
    /// Unix time in seconds, accurate to about 15 minutes.
    last_used_at: i64,
    /// Whether this is the device making the request.
    current: bool,
}

/// List the devices you are signed in on
#[utoipa::path(
    get, path = "/me/devices", operation_id = "listDevices", tag = "me",
    security(("bearer" = [])),
    responses((status = 200, body = Vec<Device>, description = "Most recently used first"))
)]
pub async fn list_devices(State(state): State<AppState>, user: CurrentUser) -> Reply<Vec<Device>> {
    let devices = sqlx::query_as(
        "SELECT id, device_name, created_at, last_used_at, id = ? AS current FROM sessions
         WHERE user_id = ? AND expires_at > ? ORDER BY last_used_at DESC, id",
    )
    .bind(&user.session_id)
    .bind(&user.account.id)
    .bind(now())
    .fetch_all(&state.db)
    .await?;
    Ok(Json(devices))
}

/// Sign out one of your devices
#[utoipa::path(
    delete, path = "/me/devices/{id}", operation_id = "removeDevice", tag = "me",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "Signed out"),
        (status = 404, body = ErrorBody, description = "Not one of your devices"),
    )
)]
pub async fn remove_device(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let removed = sqlx::query("DELETE FROM sessions WHERE id = ? AND user_id = ?")
        .bind(id)
        .bind(&user.account.id)
        .execute(&state.db)
        .await?;
    match removed.rows_affected() {
        0 => Err(ApiError::NotFound),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct LinkToken {
    token: String,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LinkInfo {
    /// The person chooses a username and password.
    Invite { role: Role },
    /// The person chooses a new password.
    Reset { username: String },
}

#[derive(sqlx::FromRow)]
struct LinkRow {
    role: Option<Role>,
    user_id: Option<String>,
    username: Option<String>,
}

async fn find_link(db: &mut sqlx::SqliteConnection, token: &str) -> Result<LinkRow, ApiError> {
    sqlx::query_as(
        "SELECT links.role, links.user_id, users.username
         FROM links LEFT JOIN users ON users.id = links.user_id
         WHERE token_hash = ? AND expires_at > ?",
    )
    .bind(token::hash(token.trim()))
    .bind(now())
    .fetch_optional(db)
    .await?
    .ok_or(ApiError::LinkInvalid)
}

/// See what an invite or reset link is for, without using it
#[utoipa::path(
    post, path = "/links/inspect", operation_id = "inspectLink", tag = "auth",
    request_body = LinkToken,
    responses(
        (status = 200, body = LinkInfo, description = "The link works"),
        (status = 404, body = ErrorBody, description = "Expired, used or unknown"),
    )
)]
pub async fn inspect_link(
    State(state): State<AppState>,
    Body(input): Body<LinkToken>,
) -> Reply<LinkInfo> {
    let mut db = state.db.acquire().await?;
    match find_link(&mut db, &input.token).await? {
        LinkRow {
            role: Some(role), ..
        } => Ok(Json(LinkInfo::Invite { role })),
        LinkRow {
            username: Some(username),
            ..
        } => Ok(Json(LinkInfo::Reset { username })),
        _ => Err(ApiError::LinkInvalid),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct AcceptLink {
    token: String,
    /// Required for invites, ignored for resets.
    username: Option<String>,
    password: String,
    device_name: String,
}

/// Use an invite or reset link, and sign in
#[utoipa::path(
    post, path = "/links/accept", operation_id = "acceptLink", tag = "auth",
    request_body = AcceptLink,
    responses(
        (status = 200, body = SignedIn, description = "Signed in; the link no longer works"),
        (status = "4XX", body = ErrorBody, description = "Unusable link, invalid input or taken username"),
    )
)]
pub async fn accept_link(
    State(state): State<AppState>,
    Body(input): Body<AcceptLink>,
) -> Reply<SignedIn> {
    // Checked before the expensive hash, so that strangers cannot cause that work.
    let mut db = state.db.acquire().await?;
    let link = find_link(&mut db, &input.token).await?;
    drop(db);
    let name = match link.role {
        Some(_) => username(input.username.as_deref().unwrap_or_default())?,
        None => String::new(),
    };
    let hash = password::hash(input.password).await?;

    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    // Checked again: someone may have used or cancelled it in the meantime.
    find_link(&mut db, &input.token).await?;
    sqlx::query("DELETE FROM links WHERE token_hash = ?")
        .bind(token::hash(input.token.trim()))
        .execute(&mut *db)
        .await?;
    let id = match (link.role, link.user_id) {
        (Some(role), _) => insert_user(&mut db, &name, &hash, role).await?,
        (None, Some(id)) => {
            sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
                .bind(&hash)
                .bind(&id)
                .execute(&mut *db)
                .await?;
            for statement in [
                "DELETE FROM sessions WHERE user_id = ?",
                "DELETE FROM links WHERE user_id = ?",
            ] {
                sqlx::query(statement).bind(&id).execute(&mut *db).await?;
            }
            id
        }
        _ => return Err(ApiError::LinkInvalid),
    };
    let signed_in = session::create(&mut db, &id, &input.device_name).await?;
    db.commit().await?;
    Ok(Json(signed_in))
}
