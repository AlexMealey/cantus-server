//! Playlists belong to one person, who can share them for viewing or editing.
//! To everyone else, administrators included, they do not exist.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, SqliteConnection, types::Json as SqlJson};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    AppState,
    browse::{SONG, Song},
    extract::Body,
    library::text,
    tags::{COUNTED, TagCount},
};
use crate::{
    auth::{now, session::CurrentUser},
    error::{ApiError, ErrorBody},
};

const MAX_SONGS: usize = 10_000;

#[derive(Serialize, Deserialize, ToSchema, sqlx::FromRow)]
pub struct Person {
    id: String,
    username: String,
}

/// What the signed-in person may do. Editors change songs; only the owner
/// changes details and sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum Access {
    View,
    Edit,
    Owner,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct Share {
    user: Person,
    can_edit: bool,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Playlist {
    id: String,
    name: String,
    description: String,
    /// `#rrggbb`
    accent: Option<String>,
    #[schema(value_type = Person)]
    owner: SqlJson<Person>,
    access: Access,
    #[schema(value_type = Vec<Share>)]
    shares: SqlJson<Vec<Share>>,
    track_count: i64,
    duration_ms: i64,
    /// Up to four different covers of its songs
    #[schema(value_type = Vec<String>)]
    cover_ids: SqlJson<Vec<String>>,
    created_at: i64,
    updated_at: i64,
}

/// The playlists that person `?1` can see.
const PLAYLIST: &str = "SELECT playlists.*,
    json_object('id', owner.id, 'username', owner.username) AS owner,
    CASE WHEN owner_id = ?1 THEN 'owner' WHEN mine.can_edit THEN 'edit' ELSE 'view' END AS access,
    (SELECT json_group_array(json_object(
            'user', json_object('id', user_id, 'username', username),
            'can_edit', json(iif(can_edit, 'true', 'false')))) FROM
        (SELECT user_id, username, can_edit FROM playlist_shares
         JOIN users ON users.id = user_id
         WHERE playlist_id = playlists.id ORDER BY username)) AS shares,
    (SELECT count(*) FROM playlist_songs WHERE playlist_id = playlists.id) AS track_count,
    (SELECT coalesce(sum(duration_ms), 0) FROM playlist_songs
        JOIN recordings ON recordings.id = recording_id
        JOIN audio_files ON audio_files.id = audio_file_id
        WHERE playlist_id = playlists.id) AS duration_ms,
    (SELECT json_group_array(cover) FROM
        (SELECT cover FROM
            (SELECT position,
                (SELECT cover_id FROM release_tracks JOIN releases ON releases.id = release_id
                 WHERE release_tracks.recording_id = playlist_songs.recording_id
                 ORDER BY loose, kind = 'compilation', releases.created_at, releases.id LIMIT 1) AS cover
             FROM playlist_songs WHERE playlist_id = playlists.id)
         WHERE cover IS NOT NULL GROUP BY cover ORDER BY min(position) LIMIT 4)) AS cover_ids
    FROM playlists
    JOIN users AS owner ON owner.id = owner_id
    LEFT JOIN playlist_shares AS mine ON mine.playlist_id = playlists.id AND mine.user_id = ?1
    WHERE (owner_id = ?1 OR mine.user_id IS NOT NULL)";

#[derive(Serialize, ToSchema)]
pub struct PlaylistDetails {
    playlist: Playlist,
    /// In playing order
    songs: Vec<Song>,
    /// The ten most common ones of the songs
    tags: Vec<TagCount>,
}

type Reply<T> = Result<Json<T>, ApiError>;

async fn find(
    db: &mut SqliteConnection,
    user: &CurrentUser,
    id: &str,
    needed: Access,
) -> Result<Playlist, ApiError> {
    let sql = AssertSqlSafe(format!("{PLAYLIST} AND playlists.id = ?2"));
    let playlist: Playlist = sqlx::query_as(sql)
        .bind(&user.account.id)
        .bind(id)
        .fetch_optional(db)
        .await?
        .ok_or(ApiError::NotFound)?;
    if playlist.access < needed {
        return Err(ApiError::Forbidden);
    }
    Ok(playlist)
}

async fn touch(db: &mut SqliteConnection, id: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE playlists SET updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

async fn song_ids(db: &mut SqliteConnection, id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT recording_id FROM playlist_songs WHERE playlist_id = ? ORDER BY position",
    )
    .bind(id)
    .fetch_all(db)
    .await
}

/// List your playlists and those shared with you
#[utoipa::path(
    get, path = "/playlists", operation_id = "listPlaylists", tag = "playlists",
    security(("bearer" = [])),
    responses((status = 200, body = Vec<Playlist>, description = "Last changed first"))
)]
pub async fn list_playlists(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Reply<Vec<Playlist>> {
    let sql = format!("{PLAYLIST} ORDER BY updated_at DESC, playlists.id");
    let playlists = sqlx::query_as(AssertSqlSafe(sql))
        .bind(&user.account.id)
        .fetch_all(&state.db)
        .await?;
    Ok(Json(playlists))
}

#[derive(Deserialize, ToSchema)]
pub struct NewPlaylist {
    name: String,
}

/// Create an empty playlist
#[utoipa::path(
    post, path = "/playlists", operation_id = "createPlaylist", tag = "playlists",
    security(("bearer" = [])),
    request_body = NewPlaylist,
    responses(
        (status = 200, body = Playlist, description = "Created"),
        (status = 422, body = ErrorBody, description = "Invalid name"),
    )
)]
pub async fn create_playlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<NewPlaylist>,
) -> Reply<Playlist> {
    let id = Uuid::new_v4().to_string();
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT INTO playlists (id, owner_id, name) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(&user.account.id)
        .bind(text(&input.name, "a name")?)
        .execute(&mut *db)
        .await?;
    let playlist = find(&mut db, &user, &id, Access::Owner).await?;
    db.commit().await?;
    Ok(Json(playlist))
}

/// Get a playlist with its songs
#[utoipa::path(
    get, path = "/playlists/{id}", operation_id = "getPlaylist", tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = PlaylistDetails, description = "The playlist"),
        (status = 404, body = ErrorBody, description = "No such playlist, or not shared with you"),
    )
)]
pub async fn get_playlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Reply<PlaylistDetails> {
    let mut db = state.db.begin().await?;
    let playlist = find(&mut db, &user, &id, Access::View).await?;
    let songs = sqlx::query_as(AssertSqlSafe(format!(
        "{SONG} JOIN playlist_songs ON playlist_songs.recording_id = recordings.id
         WHERE playlist_id = ? ORDER BY playlist_songs.position"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    let tags = sqlx::query_as(AssertSqlSafe(format!(
        "{COUNTED} JOIN playlist_songs USING (recording_id) WHERE playlist_id = ?
         GROUP BY tags.id ORDER BY song_count DESC, key LIMIT 10"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    Ok(Json(PlaylistDetails {
        playlist,
        songs,
        tags,
    }))
}

/// Fields that are left out stay as they are.
#[derive(Deserialize, ToSchema)]
pub struct UpdatePlaylist {
    name: Option<String>,
    description: Option<String>,
    /// `#rrggbb`, or empty for none
    accent: Option<String>,
}

/// Change a playlist's name, description or colour
#[utoipa::path(
    patch, path = "/playlists/{id}", operation_id = "updatePlaylist", tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = UpdatePlaylist,
    responses(
        (status = 200, body = Playlist, description = "Changed"),
        (status = "4XX", body = ErrorBody, description = "Invalid, not yours, or no such playlist"),
    )
)]
pub async fn update_playlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<UpdatePlaylist>,
) -> Reply<Playlist> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let old = find(&mut db, &user, &id, Access::Owner).await?;
    let name = match input.name {
        Some(name) => text(&name, "a name")?,
        None => old.name,
    };
    let description = input.description.unwrap_or(old.description);
    if description.chars().count() > 1000 {
        return Err(ApiError::invalid(
            "Shorten the description to 1000 characters.",
        ));
    }
    let accent = match input.accent.as_deref() {
        None => old.accent,
        Some("") => None,
        Some(colour) if is_colour(colour) => Some(colour.to_lowercase()),
        Some(_) => return Err(ApiError::invalid("Write the colour as #rrggbb.")),
    };
    sqlx::query(
        "UPDATE playlists SET name = ?, description = ?, accent = ?, updated_at = ? WHERE id = ?",
    )
    .bind(name)
    .bind(description.trim())
    .bind(accent)
    .bind(now())
    .bind(&id)
    .execute(&mut *db)
    .await?;
    let playlist = find(&mut db, &user, &id, Access::Owner).await?;
    db.commit().await?;
    Ok(Json(playlist))
}

fn is_colour(value: &str) -> bool {
    value.strip_prefix('#').is_some_and(|digits| {
        digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_hexdigit())
    })
}

/// Delete a playlist
#[utoipa::path(
    delete, path = "/playlists/{id}", operation_id = "deletePlaylist", tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "Deleted; its songs stay in the library"),
        (status = "4XX", body = ErrorBody, description = "Not yours, or no such playlist"),
    )
)]
pub async fn delete_playlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    find(&mut db, &user, &id, Access::Owner).await?;
    sqlx::query("DELETE FROM playlists WHERE id = ?")
        .bind(&id)
        .execute(&mut *db)
        .await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct AddSongs {
    recording_ids: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AddedSongs {
    /// How many were new to the playlist
    added: usize,
}

/// Add songs to the end of a playlist
///
/// Songs that are already on it, or no longer exist, are skipped.
#[utoipa::path(
    post, path = "/playlists/{id}/songs", operation_id = "addPlaylistSongs", tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = AddSongs,
    responses(
        (status = 200, body = AddedSongs, description = "Added"),
        (status = "4XX", body = ErrorBody, description = "Not editable by you, full, or no such playlist"),
    )
)]
pub async fn add_songs(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<AddSongs>,
) -> Reply<AddedSongs> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let playlist = find(&mut db, &user, &id, Access::Edit).await?;
    if playlist.track_count as usize + input.recording_ids.len() > MAX_SONGS {
        return Err(ApiError::invalid(format!(
            "A playlist can have at most {MAX_SONGS} songs."
        )));
    }
    let last: i64 = sqlx::query_scalar(
        "SELECT coalesce(max(position), 0) FROM playlist_songs WHERE playlist_id = ?",
    )
    .bind(&id)
    .fetch_one(&mut *db)
    .await?;
    let added = sqlx::query(
        "INSERT INTO playlist_songs (playlist_id, recording_id, position, added_by)
         SELECT ?1, recordings.id, ?2 + 1 + min(key), ?3 FROM json_each(?4)
         JOIN recordings ON recordings.id = value GROUP BY recordings.id
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(last)
    .bind(&user.account.id)
    .bind(SqlJson(&input.recording_ids))
    .execute(&mut *db)
    .await?
    .rows_affected() as usize;
    if added > 0 {
        touch(&mut db, &id).await?;
    }
    db.commit().await?;
    Ok(Json(AddedSongs { added }))
}

/// Remove a song from a playlist
#[utoipa::path(
    delete, path = "/playlists/{id}/songs/{recording_id}", operation_id = "removePlaylistSong",
    tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path), ("recording_id" = String, Path)),
    responses(
        (status = 204, description = "It is not on the playlist any more"),
        (status = "4XX", body = ErrorBody, description = "Not editable by you, or no such playlist"),
    )
)]
pub async fn remove_song(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((id, recording_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    find(&mut db, &user, &id, Access::Edit).await?;
    sqlx::query("DELETE FROM playlist_songs WHERE playlist_id = ? AND recording_id = ?")
        .bind(&id)
        .bind(&recording_id)
        .execute(&mut *db)
        .await?;
    touch(&mut db, &id).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct MoveSong {
    /// The song it should follow; `null` moves it to the start
    after: Option<String>,
}

/// Move a song within a playlist
///
/// Naming a neighbour instead of a number keeps this correct while others edit.
#[utoipa::path(
    put, path = "/playlists/{id}/songs/{recording_id}/position", operation_id = "movePlaylistSong",
    tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path), ("recording_id" = String, Path)),
    request_body = MoveSong,
    responses(
        (status = 204, description = "Moved"),
        (status = "4XX", body = ErrorBody, description = "Not editable by you, or a song is not on it"),
    )
)]
pub async fn move_song(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((id, recording_id)): Path<(String, String)>,
    Body(input): Body<MoveSong>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    find(&mut db, &user, &id, Access::Edit).await?;
    let mut songs = song_ids(&mut db, &id).await?;
    let place = |songs: &[String], song: &str| {
        let found = songs.iter().position(|other| other == song);
        found.ok_or(ApiError::NotFound)
    };
    let from = place(&songs, &recording_id)?;
    if input.after.as_ref() != Some(&recording_id) {
        let song = songs.remove(from);
        let to = match &input.after {
            Some(after) => place(&songs, after)? + 1,
            None => 0,
        };
        songs.insert(to, song);
        sqlx::query(
            "UPDATE playlist_songs SET position = 1 + key FROM json_each(?2)
             WHERE playlist_id = ?1 AND recording_id = value AND position <> 1 + key",
        )
        .bind(&id)
        .bind(SqlJson(&songs))
        .execute(&mut *db)
        .await?;
        touch(&mut db, &id).await?;
    }
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// List people to share with
#[utoipa::path(
    get, path = "/people", operation_id = "listPeople", tag = "playlists",
    security(("bearer" = [])),
    responses((status = 200, body = Vec<Person>, description = "Everyone else with an active account"))
)]
pub async fn list_people(State(state): State<AppState>, user: CurrentUser) -> Reply<Vec<Person>> {
    let people = sqlx::query_as(
        "SELECT id, username FROM users WHERE NOT disabled AND id <> ? ORDER BY username",
    )
    .bind(&user.account.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(people))
}

#[derive(Deserialize, ToSchema)]
pub struct NewShare {
    can_edit: bool,
}

/// Share a playlist with someone, or change what they may do
#[utoipa::path(
    put, path = "/playlists/{id}/shares/{user_id}", operation_id = "sharePlaylist",
    tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path), ("user_id" = String, Path)),
    request_body = NewShare,
    responses(
        (status = 200, body = Playlist, description = "Shared"),
        (status = "4XX", body = ErrorBody, description = "Not yours, or no such playlist or person"),
    )
)]
pub async fn share_playlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((id, user_id)): Path<(String, String)>,
    Body(input): Body<NewShare>,
) -> Reply<Playlist> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    find(&mut db, &user, &id, Access::Owner).await?;
    let shared = sqlx::query(
        "INSERT INTO playlist_shares (playlist_id, user_id, can_edit)
         SELECT ?1, id, ?3 FROM users WHERE id = ?2 AND NOT disabled AND id <> ?4
         ON CONFLICT DO UPDATE SET can_edit = excluded.can_edit",
    )
    .bind(&id)
    .bind(&user_id)
    .bind(input.can_edit)
    .bind(&user.account.id)
    .execute(&mut *db)
    .await?;
    if shared.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    let playlist = find(&mut db, &user, &id, Access::Owner).await?;
    db.commit().await?;
    Ok(Json(playlist))
}

/// Stop sharing with someone, or leave a playlist shared with you
#[utoipa::path(
    delete, path = "/playlists/{id}/shares/{user_id}", operation_id = "unsharePlaylist",
    tag = "playlists",
    security(("bearer" = [])),
    params(("id" = String, Path), ("user_id" = String, Path)),
    responses(
        (status = 204, description = "Not shared with them any more"),
        (status = "4XX", body = ErrorBody, description = "Not yours, or no such playlist"),
    )
)]
pub async fn unshare_playlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((id, user_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let needed = if user_id == user.account.id {
        Access::View
    } else {
        Access::Owner
    };
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    find(&mut db, &user, &id, needed).await?;
    sqlx::query("DELETE FROM playlist_shares WHERE playlist_id = ? AND user_id = ?")
        .bind(&id)
        .bind(&user_id)
        .execute(&mut *db)
        .await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
