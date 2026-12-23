use axum::{Json, extract::Path, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, types::Json as SqlJson};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{AppState, extract::Body};
use crate::{
    auth::{
        DAY, now,
        permissions::{Overrides, Permission, Permissions, Role},
        session::{Account, CurrentUser, UserRow},
        token,
    },
    error::{ApiError, ErrorBody},
};

const RESET_LIFETIME: i64 = DAY;

/// Only administrators may manage administrators, and nobody can hand out or
/// take over permissions they do not have themselves.
fn may_manage(actor: &CurrentUser, role: Role, permissions: &Permissions) -> Result<(), ApiError> {
    actor.require(Permission::ManageUsers)?;
    if actor.account.role == Role::Admin
        || (role != Role::Admin && permissions.is_subset(&actor.account.permissions))
    {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

async fn find_user(db: &mut SqliteConnection, id: &str) -> Result<Account, ApiError> {
    let row: Option<UserRow> = sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    row.map(Account::from).ok_or(ApiError::NotFound)
}

/// List all accounts
#[utoipa::path(
    get, path = "/users", operation_id = "listUsers", tag = "people",
    security(("bearer" = [])),
    responses(
        (status = 200, body = Vec<Account>, description = "Sorted by username"),
        (status = 403, body = ErrorBody, description = "Needs `manage_users`"),
    )
)]
pub async fn list_users(
    State(state): State<AppState>,
    actor: CurrentUser,
) -> Result<Json<Vec<Account>>, ApiError> {
    actor.require(Permission::ManageUsers)?;
    let rows: Vec<UserRow> = sqlx::query_as("SELECT * FROM users ORDER BY username")
        .fetch_all(&state.db)
        .await?;
    Ok(Json(rows.into_iter().map(Account::from).collect()))
}

/// Fields that are left out stay as they are.
#[derive(Deserialize, ToSchema)]
pub struct UpdateUser {
    role: Option<Role>,
    /// Replaces all differences from the role's permissions.
    #[schema(inline)]
    overrides: Option<Overrides>,
    /// Disabling signs the person out everywhere.
    disabled: Option<bool>,
}

/// Change someone's role, permissions or access
#[utoipa::path(
    patch, path = "/users/{id}", operation_id = "updateUser", tag = "people",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = UpdateUser,
    responses(
        (status = 200, body = Account, description = "The updated account"),
        (status = "4XX", body = ErrorBody, description = "Not allowed, or no such account"),
    )
)]
pub async fn update_user(
    State(state): State<AppState>,
    actor: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<UpdateUser>,
) -> Result<Json<Account>, ApiError> {
    actor.require(Permission::ManageUsers)?;
    if id == actor.account.id {
        return Err(ApiError::invalid("You cannot change your own access."));
    }
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let before = find_user(&mut db, &id).await?;
    may_manage(&actor, before.role, &before.permissions)?;

    let role = input.role.unwrap_or(before.role);
    let overrides = role.normalise(input.overrides.unwrap_or(before.overrides));
    let permissions = role.effective(&overrides);
    let disabled = input.disabled.unwrap_or(before.disabled);
    may_manage(&actor, role, &permissions)?;

    sqlx::query("UPDATE users SET role = ?, overrides = ?, disabled = ? WHERE id = ?")
        .bind(role)
        .bind(SqlJson(&overrides))
        .bind(disabled)
        .bind(&id)
        .execute(&mut *db)
        .await?;
    // Two administrators could demote each other at the same moment.
    let admins: i64 =
        sqlx::query_scalar("SELECT count(*) FROM users WHERE role = 'admin' AND NOT disabled")
            .fetch_one(&mut *db)
            .await?;
    if admins == 0 {
        return Err(ApiError::invalid(
            "The server needs at least one administrator.",
        ));
    }
    if disabled {
        sqlx::query("DELETE FROM sessions WHERE user_id = ?")
            .bind(&id)
            .execute(&mut *db)
            .await?;
        sqlx::query("DELETE FROM links WHERE user_id = ?")
            .bind(&id)
            .execute(&mut *db)
            .await?;
    }
    // Links must not outlive the authority of the person who made them.
    if disabled || role != before.role || permissions != before.permissions {
        sqlx::query("DELETE FROM links WHERE created_by = ?")
            .bind(&id)
            .execute(&mut *db)
            .await?;
    }
    let after = find_user(&mut db, &id).await?;
    db.commit().await?;
    Ok(Json(after))
}

/// A new single-use link. The token cannot be shown again.
#[derive(Serialize, ToSchema)]
pub struct NewLink {
    id: String,
    token: String,
    /// Unix time in seconds.
    expires_at: i64,
}

struct LinkFor<'a> {
    kind: &'static str,
    role: Option<Role>,
    user_id: Option<&'a str>,
    note: &'a str,
    lifetime: i64,
}

async fn create_link(
    db: &mut SqliteConnection,
    actor: &CurrentUser,
    link: LinkFor<'_>,
) -> Result<NewLink, ApiError> {
    let new = NewLink {
        id: Uuid::new_v4().to_string(),
        token: token::generate(),
        expires_at: now() + link.lifetime,
    };
    sqlx::query("DELETE FROM links WHERE expires_at <= ?")
        .bind(now())
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "INSERT INTO links (id, kind, token_hash, role, user_id, note, created_by, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&new.id)
    .bind(link.kind)
    .bind(token::hash(&new.token))
    .bind(link.role)
    .bind(link.user_id)
    .bind(link.note)
    .bind(&actor.account.id)
    .bind(new.expires_at)
    .execute(&mut *db)
    .await?;
    Ok(new)
}

/// Create a password reset link for someone, valid for one day
#[utoipa::path(
    post, path = "/users/{id}/reset-link", operation_id = "createResetLink", tag = "people",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = NewLink, description = "Earlier reset links for this person stop working"),
        (status = "4XX", body = ErrorBody, description = "Not allowed, or no such account"),
    )
)]
pub async fn create_reset_link(
    State(state): State<AppState>,
    actor: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<NewLink>, ApiError> {
    actor.require(Permission::ManageUsers)?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let user = find_user(&mut db, &id).await?;
    may_manage(&actor, user.role, &user.permissions)?;
    if user.disabled {
        return Err(ApiError::invalid("Enable this account first."));
    }
    sqlx::query("DELETE FROM links WHERE user_id = ?")
        .bind(&id)
        .execute(&mut *db)
        .await?;
    let link = LinkFor {
        kind: "reset",
        role: None,
        user_id: Some(&id),
        note: "",
        lifetime: RESET_LIFETIME,
    };
    let new = create_link(&mut db, &actor, link).await?;
    db.commit().await?;
    Ok(Json(new))
}

#[derive(Deserialize, ToSchema)]
pub struct CreateInvite {
    role: Role,
    /// Reminder of who it is for.
    #[serde(default)]
    note: String,
    #[schema(minimum = 1, maximum = 30)]
    expires_in_days: i64,
}

/// Create an invite link for one person
#[utoipa::path(
    post, path = "/invites", operation_id = "createInvite", tag = "people",
    security(("bearer" = [])),
    request_body = CreateInvite,
    responses(
        (status = 200, body = NewLink, description = "The new link"),
        (status = "4XX", body = ErrorBody, description = "Not allowed or invalid"),
    )
)]
pub async fn create_invite(
    State(state): State<AppState>,
    actor: CurrentUser,
    Body(input): Body<CreateInvite>,
) -> Result<Json<NewLink>, ApiError> {
    may_manage(&actor, input.role, &input.role.permissions())?;
    if !(1..=30).contains(&input.expires_in_days) {
        return Err(ApiError::invalid("An invite can last 1 to 30 days."));
    }
    let note: String = input.note.trim().chars().take(100).collect();
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let link = LinkFor {
        kind: "invite",
        role: Some(input.role),
        user_id: None,
        note: &note,
        lifetime: input.expires_in_days * DAY,
    };
    let new = create_link(&mut db, &actor, link).await?;
    db.commit().await?;
    Ok(Json(new))
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Invite {
    id: String,
    role: Role,
    note: String,
    /// Username of the person who created it.
    created_by: String,
    /// Unix time in seconds.
    expires_at: i64,
}

/// List invites that were not used yet
#[utoipa::path(
    get, path = "/invites", operation_id = "listInvites", tag = "people",
    security(("bearer" = [])),
    responses(
        (status = 200, body = Vec<Invite>, description = "Newest first"),
        (status = 403, body = ErrorBody, description = "Needs `manage_users`"),
    )
)]
pub async fn list_invites(
    State(state): State<AppState>,
    actor: CurrentUser,
) -> Result<Json<Vec<Invite>>, ApiError> {
    actor.require(Permission::ManageUsers)?;
    let invites = sqlx::query_as(
        "SELECT links.id, links.role, links.note, users.username AS created_by, links.expires_at
         FROM links JOIN users ON users.id = links.created_by
         WHERE kind = 'invite' AND expires_at > ? ORDER BY links.created_at DESC, links.id",
    )
    .bind(now())
    .fetch_all(&state.db)
    .await?;
    Ok(Json(invites))
}

/// Cancel an invite
#[utoipa::path(
    delete, path = "/invites/{id}", operation_id = "cancelInvite", tag = "people",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "The link no longer works"),
        (status = "4XX", body = ErrorBody, description = "Not allowed, or no such invite"),
    )
)]
pub async fn cancel_invite(
    State(state): State<AppState>,
    actor: CurrentUser,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    actor.require(Permission::ManageUsers)?;
    let removed = sqlx::query("DELETE FROM links WHERE id = ? AND kind = 'invite'")
        .bind(id)
        .execute(&state.db)
        .await?;
    match removed.rows_affected() {
        0 => Err(ApiError::NotFound),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}
