use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts},
};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    DAY, MINUTE, now,
    permissions::{Overrides, Permission, Permissions, Role},
    token,
};
use crate::{api::AppState, error::ApiError};

const ACCESS_LIFETIME: i64 = 15 * MINUTE;
const SESSION_LIFETIME: i64 = 90 * DAY;

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Account {
    pub id: String,
    pub username: String,
    pub role: Role,
    /// What this account may do: the role's permissions with overrides applied.
    #[schema(value_type = Vec<Permission>)]
    pub permissions: Permissions,
    /// Differences from the role's permissions.
    #[schema(inline)]
    pub overrides: Overrides,
    pub disabled: bool,
    /// Unix time in seconds.
    pub created_at: i64,
}

#[derive(sqlx::FromRow)]
pub struct UserRow {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub role: Role,
    pub overrides: Json<Overrides>,
    pub disabled: bool,
    pub created_at: i64,
}

impl From<UserRow> for Account {
    fn from(row: UserRow) -> Self {
        Self {
            permissions: row.role.effective(&row.overrides),
            id: row.id,
            username: row.username,
            role: row.role,
            overrides: row.overrides.0,
            disabled: row.disabled,
            created_at: row.created_at,
        }
    }
}

/// Tokens for one device. Keep the refresh token secret and store it safely.
#[derive(Serialize, ToSchema)]
pub struct SignedIn {
    /// Send as `Authorization: Bearer <token>`.
    pub access_token: String,
    /// Seconds until the access token expires.
    pub access_expires_in: i64,
    /// Works once, at `/auth/refresh`, to obtain the next pair of tokens.
    pub refresh_token: String,
    pub user: Account,
}

struct Tokens {
    access: String,
    refresh: String,
}

impl Tokens {
    fn new() -> Self {
        Self {
            access: token::generate(),
            refresh: token::generate(),
        }
    }

    fn signed_in(self, user: UserRow) -> SignedIn {
        SignedIn {
            access_token: self.access,
            access_expires_in: ACCESS_LIFETIME,
            refresh_token: self.refresh,
            user: user.into(),
        }
    }
}

/// Signs a device in. The caller has checked the person's identity.
pub async fn create(
    db: &mut SqliteConnection,
    user_id: &str,
    device_name: &str,
) -> Result<SignedIn, ApiError> {
    let user: UserRow = sqlx::query_as("SELECT * FROM users WHERE id = ? AND NOT disabled")
        .bind(user_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(ApiError::InvalidCredentials)?;
    let device: String = device_name.trim().chars().take(100).collect();
    let tokens = Tokens::new();
    let now = now();
    sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now)
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "INSERT INTO sessions
            (id, user_id, device_name, access_hash, access_expires_at, refresh_hash, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(if device.is_empty() {
        "Unknown device"
    } else {
        &device
    })
    .bind(token::hash(&tokens.access))
    .bind(now + ACCESS_LIFETIME)
    .bind(token::hash(&tokens.refresh))
    .bind(now + SESSION_LIFETIME)
    .execute(&mut *db)
    .await?;
    Ok(tokens.signed_in(user))
}

/// Swaps a refresh token for new tokens.
///
/// A device may repeat the previous token if it never used the new ones, since
/// the reply can get lost. After that, an old token means that someone copied
/// it, so the whole session ends.
pub async fn refresh(state: &AppState, refresh_token: &str) -> Result<SignedIn, ApiError> {
    #[derive(sqlx::FromRow)]
    struct Found {
        id: String,
        user_id: String,
        is_current: bool,
        confirmed: bool,
    }

    let presented = token::hash(refresh_token);
    let now = now();
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let found: Found = sqlx::query_as(
        "SELECT id, user_id, refresh_hash = ?1 AS is_current, confirmed FROM sessions
         WHERE (refresh_hash = ?1 OR previous_refresh_hash = ?1) AND expires_at > ?2",
    )
    .bind(&presented)
    .bind(now)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(ApiError::Unauthorized)?;

    if !found.is_current && found.confirmed {
        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(&found.id)
            .execute(&mut *db)
            .await?;
        db.commit().await?;
        tracing::warn!(
            user = found.user_id,
            "session ended: an old refresh token was reused"
        );
        return Err(ApiError::Unauthorized);
    }

    let user: UserRow = sqlx::query_as("SELECT * FROM users WHERE id = ? AND NOT disabled")
        .bind(&found.user_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    let tokens = Tokens::new();
    sqlx::query(
        "UPDATE sessions SET access_hash = ?, access_expires_at = ?, refresh_hash = ?,
            previous_refresh_hash = ?, confirmed = 0, last_used_at = ?, expires_at = ?
         WHERE id = ?",
    )
    .bind(token::hash(&tokens.access))
    .bind(now + ACCESS_LIFETIME)
    .bind(token::hash(&tokens.refresh))
    .bind(&presented)
    .bind(now)
    .bind(now + SESSION_LIFETIME)
    .bind(&found.id)
    .execute(&mut *db)
    .await?;
    db.commit().await?;
    Ok(tokens.signed_in(user))
}

/// The signed-in person making a request. Handlers that take this reject
/// everyone else.
pub struct CurrentUser {
    pub account: Account,
    pub password_hash: String,
    pub session_id: String,
}

impl CurrentUser {
    pub fn require(&self, permission: Permission) -> Result<(), ApiError> {
        if self.account.permissions.contains(&permission) {
            Ok(())
        } else {
            Err(ApiError::Forbidden)
        }
    }

    pub fn require_admin(&self) -> Result<(), ApiError> {
        match self.account.role {
            Role::Admin => Ok(()),
            _ => Err(ApiError::Forbidden),
        }
    }

    /// People can edit what they added themselves, while they may upload.
    pub fn may_edit(&self, owner: &str) -> bool {
        let own = owner == self.account.id && self.require(Permission::Upload).is_ok();
        own || self.require(Permission::EditAny).is_ok()
    }
}

/// Whether a device is still signed in.
pub async fn is_active(db: &SqlitePool, session_id: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sessions JOIN users ON users.id = user_id
         WHERE sessions.id = ? AND expires_at > ? AND NOT disabled)",
    )
    .bind(session_id)
    .bind(now())
    .fetch_one(db)
    .await
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .ok_or(ApiError::Unauthorized)?;
        Self::from_token(state, token).await
    }
}

impl CurrentUser {
    /// Finds out whose access token this is.
    pub async fn from_token(state: &AppState, token: &str) -> Result<Self, ApiError> {
        #[derive(sqlx::FromRow)]
        struct Found {
            session_id: String,
            confirmed: bool,
            #[sqlx(flatten)]
            user: UserRow,
        }

        let access = token::hash(token);
        let found: Found = sqlx::query_as(
            "SELECT sessions.id AS session_id, sessions.confirmed, users.*
             FROM sessions JOIN users ON users.id = sessions.user_id
             WHERE access_hash = ? AND access_expires_at > ? AND NOT users.disabled",
        )
        .bind(&access)
        .bind(now())
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::Unauthorized)?;
        if !found.confirmed {
            // Matching the token again keeps a simultaneous refresh unconfirmed.
            sqlx::query("UPDATE sessions SET confirmed = 1 WHERE access_hash = ?")
                .bind(&access)
                .execute(&state.db)
                .await?;
        }
        Ok(Self {
            session_id: found.session_id,
            password_hash: found.user.password_hash.clone(),
            account: found.user.into(),
        })
    }
}
