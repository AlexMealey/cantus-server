//! Genres, moods and other tags of songs.

use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, SqliteConnection, types::Json as SqlJson};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    AppState,
    browse::{SONG, Song},
    library::{RELEASE, Release, text},
};
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::tags::{self, TagKind},
};

const MOST: usize = 30;

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Tag {
    id: String,
    name: String,
    kind: TagKind,
}

pub type Tags = SqlJson<Vec<Tag>>;

/// The tags of `recordings.id`, for a query.
pub const TAGS: &str =
    "(SELECT json_group_array(json_object('id', id, 'name', name, 'kind', kind)) FROM
    (SELECT tags.* FROM song_tags JOIN tags ON tags.id = tag_id
     WHERE recording_id = recordings.id ORDER BY kind, tags.key))";

/// A tag that may be new. A known one keeps its name and kind.
#[derive(Clone, Deserialize, ToSchema)]
pub struct NewTag {
    pub name: String,
    #[serde(default)]
    pub kind: TagKind,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct TagCount {
    id: String,
    name: String,
    kind: TagKind,
    song_count: i64,
}

pub const COUNTED: &str = "SELECT tags.id, tags.name, tags.kind, count(*) AS song_count
    FROM tags JOIN song_tags ON tag_id = tags.id";

/// Makes these the song's only tags. Returns whether that changed anything.
pub async fn set_tags(
    db: &mut SqliteConnection,
    recording_id: &str,
    wanted: &[NewTag],
) -> Result<bool, ApiError> {
    if wanted.len() > MOST {
        return Err(ApiError::invalid(format!(
            "A song can have up to {MOST} tags."
        )));
    }
    let mut ids = HashSet::new();
    for tag in wanted {
        let name = text(&tag.name, "a tag")?;
        let key = tags::key(&name);
        if key.is_empty() || name.chars().count() > 60 {
            return Err(ApiError::invalid("A tag has 1 to 60 characters."));
        }
        sqlx::query("INSERT INTO tags VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING")
            .bind(Uuid::new_v4().to_string())
            .bind(&name)
            .bind(&key)
            .bind(tag.kind)
            .execute(&mut *db)
            .await?;
        let id: String = sqlx::query_scalar("SELECT id FROM tags WHERE key = ?")
            .bind(&key)
            .fetch_one(&mut *db)
            .await?;
        ids.insert(id);
    }
    let old: Vec<String> =
        sqlx::query_scalar("SELECT tag_id FROM song_tags WHERE recording_id = ?")
            .bind(recording_id)
            .fetch_all(&mut *db)
            .await?;
    let old: HashSet<String> = old.into_iter().collect();
    for id in old.difference(&ids) {
        sqlx::query("DELETE FROM song_tags WHERE recording_id = ? AND tag_id = ?")
            .bind(recording_id)
            .bind(id)
            .execute(&mut *db)
            .await?;
    }
    for id in ids.difference(&old) {
        sqlx::query("INSERT INTO song_tags VALUES (?, ?)")
            .bind(recording_id)
            .bind(id)
            .execute(&mut *db)
            .await?;
    }
    Ok(old != ids)
}

/// List tags in use
#[utoipa::path(
    get, path = "/tags", operation_id = "listTags", tag = "tags",
    security(("bearer" = [])),
    responses((status = 200, body = Vec<TagCount>, description = "Most used first, at most 1000"))
)]
pub async fn list_tags(
    State(state): State<AppState>,
    _: CurrentUser,
) -> Result<Json<Vec<TagCount>>, ApiError> {
    let sql = format!("{COUNTED} GROUP BY tags.id ORDER BY song_count DESC, key LIMIT 1000");
    let tags = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_all(&state.db)
        .await?;
    Ok(Json(tags))
}

#[derive(Serialize, ToSchema)]
pub struct TagDetails {
    tag: TagCount,
    /// Albums where at least half of the songs have it, at most 100
    releases: Vec<Release>,
    /// At most 500
    songs: Vec<Song>,
}

/// Get a tag with albums and songs
#[utoipa::path(
    get, path = "/tags/{id}", operation_id = "getTag", tag = "tags",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = TagDetails, description = "The tag"),
        (status = 404, body = ErrorBody, description = "No song has such a tag"),
    )
)]
pub async fn get_tag(
    State(state): State<AppState>,
    _: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<TagDetails>, ApiError> {
    let mut db = state.db.acquire().await?;
    let sql = format!("{COUNTED} WHERE tags.id = ? GROUP BY tags.id");
    let tag = sqlx::query_as(AssertSqlSafe(sql))
        .bind(&id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let releases = sqlx::query_as(AssertSqlSafe(format!(
        "{RELEASE} WHERE NOT loose AND id IN (SELECT release_id FROM release_tracks
            LEFT JOIN song_tags ON song_tags.recording_id = release_tracks.recording_id AND tag_id = ?
            GROUP BY release_id HAVING count(tag_id) * 2 >= count(*))
         ORDER BY created_at DESC, id LIMIT 100"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    let songs = sqlx::query_as(AssertSqlSafe(format!(
        "{SONG} WHERE recordings.id IN (SELECT recording_id FROM song_tags WHERE tag_id = ?)
         ORDER BY recordings.title COLLATE NOCASE, recordings.id LIMIT 500"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    Ok(Json(TagDetails {
        tag,
        releases,
        songs,
    }))
}
