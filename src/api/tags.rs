//! Genres, moods and other tags of songs.

use std::collections::HashSet;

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
    edit::Merge,
    extract::Body,
    library::{RELEASE, Release, text},
};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{
        history, search,
        tags::{self, TagKind},
    },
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

/// Tidies a name. Returns it with its key.
fn check_name(name: &str) -> Result<(String, String), ApiError> {
    let name = text(name, "a tag")?;
    let key = tags::key(&name);
    if key.is_empty() || name.chars().count() > 60 {
        return Err(ApiError::invalid("A tag has 1 to 60 characters."));
    }
    Ok((name, key))
}

/// Returns the ID.
async fn find_or_create(db: &mut SqliteConnection, tag: &NewTag) -> Result<String, ApiError> {
    let (name, key) = check_name(&tag.name)?;
    sqlx::query("INSERT INTO tags VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING")
        .bind(Uuid::new_v4().to_string())
        .bind(&name)
        .bind(&key)
        .bind(tag.kind)
        .execute(&mut *db)
        .await?;
    let id = sqlx::query_scalar("SELECT id FROM tags WHERE key = ?")
        .bind(&key)
        .fetch_one(db)
        .await?;
    Ok(id)
}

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
        ids.insert(find_or_create(db, tag).await?);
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

/// Only tags in use are found.
async fn find_tag(db: &mut SqliteConnection, id: &str) -> Result<TagCount, ApiError> {
    let sql = format!("{COUNTED} WHERE tags.id = ? GROUP BY tags.id");
    let tag = sqlx::query_as(AssertSqlSafe(sql)).bind(id);
    tag.fetch_optional(db).await?.ok_or(ApiError::NotFound)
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
    let tag = find_tag(&mut db, &id).await?;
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

/// Songs shown at once before they are changed
const MOST_SONGS: usize = 2000;

#[derive(Deserialize, ToSchema)]
pub struct TagMatch {
    /// IDs of tags that a song needs all of, at least one
    with: Vec<String>,
    /// IDs of tags that it must not have
    #[serde(default)]
    without: Vec<String>,
    /// IDs of tags that would be removed
    #[serde(default)]
    remove: Vec<String>,
    /// Names of tags that would be added
    #[serde(default)]
    add: Vec<String>,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct TaggedSong {
    #[serde(flatten)]
    #[sqlx(flatten)]
    song: Song,
    #[schema(value_type = Vec<Tag>)]
    tags: Tags,
}

#[derive(Serialize, ToSchema)]
pub struct TagMatches {
    /// Those that would change and that this person may edit, by album. At most 2000.
    songs: Vec<TaggedSong>,
    /// How many there are
    total: usize,
    /// Would change too, but only others may edit them
    locked: usize,
    /// The most common other tags of the songs with these tags, whether or not they would change
    others: Vec<TagCount>,
}

/// Find songs whose tags would change
///
/// Without anything to remove or add, it finds all songs with these tags.
#[utoipa::path(
    post, path = "/tags/match", operation_id = "matchTags", tag = "tags",
    security(("bearer" = [])),
    request_body = TagMatch,
    responses(
        (status = 200, body = TagMatches, description = "Nothing has changed yet"),
        (status = "4XX", body = ErrorBody, description = "No tags to look for"),
    )
)]
pub async fn match_tags(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<TagMatch>,
) -> Result<Json<TagMatches>, ApiError> {
    let with: HashSet<_> = input.with.iter().collect();
    if with.is_empty() {
        return Err(ApiError::invalid("Choose a tag to look for."));
    }
    let add: HashSet<_> = input.add.iter().map(|name| tags::key(name)).collect();
    // All queries see the same library.
    let mut db = state.db.begin().await?;
    let found: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT id, added_by,
            (json_array_length(?3) = 0 AND json_array_length(?4) = 0)
            OR EXISTS (SELECT 1 FROM song_tags JOIN tags ON tags.id = tag_id
                WHERE recording_id = recordings.id AND tag_id IN (SELECT value FROM json_each(?3))
                AND key NOT IN (SELECT value FROM json_each(?4)))
            OR (SELECT count(*) FROM song_tags JOIN tags ON tags.id = tag_id
                WHERE recording_id = recordings.id AND key IN (SELECT value FROM json_each(?4)))
                < json_array_length(?4)
         FROM recordings
         WHERE id IN (SELECT recording_id FROM song_tags WHERE tag_id IN (SELECT value FROM json_each(?1))
            GROUP BY recording_id HAVING count(*) = json_array_length(?1))
         AND id NOT IN (SELECT recording_id FROM song_tags WHERE tag_id IN (SELECT value FROM json_each(?2)))",
    )
    .bind(SqlJson(&with))
    .bind(SqlJson(&input.without))
    .bind(SqlJson(&input.remove))
    .bind(SqlJson(&add))
    .fetch_all(&mut *db)
    .await?;
    let (own, others): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|(_, owner, _)| user.may_edit(owner));
    let all: Vec<_> = own.iter().map(|(id, ..)| id).collect();
    let changing: Vec<_> = own
        .iter()
        .filter(|(.., changes)| *changes)
        .map(|(id, ..)| id)
        .collect();
    let songs = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT songs.*, {TAGS} AS tags
         FROM ({SONG} WHERE recordings.id IN (SELECT value FROM json_each(?))) AS songs
         JOIN recordings ON recordings.id = songs.recording_id
         ORDER BY album ->> 'loose', iif(album ->> 'loose', '', album ->> 'title') COLLATE NOCASE,
            iif(album ->> 'loose', '', album ->> 'id'),
            (SELECT min(disc * 10000 + number) FROM release_tracks
                WHERE release_id = album ->> 'id' AND release_tracks.recording_id = recordings.id
                AND NOT album ->> 'loose'),
            recordings.title COLLATE NOCASE, recordings.id
         LIMIT {MOST_SONGS}"
    )))
    .bind(SqlJson(&changing))
    .fetch_all(&mut *db)
    .await?;
    let common = sqlx::query_as(AssertSqlSafe(format!(
        "{COUNTED} WHERE recording_id IN (SELECT value FROM json_each(?))
            AND tag_id NOT IN (SELECT value FROM json_each(?))
         GROUP BY tags.id ORDER BY song_count DESC, key LIMIT 20"
    )))
    .bind(SqlJson(&all))
    .bind(SqlJson(&with))
    .fetch_all(&mut *db)
    .await?;
    Ok(Json(TagMatches {
        songs,
        total: changing.len(),
        locked: others.iter().filter(|(.., changes)| *changes).count(),
        others: common,
    }))
}

/// Takes tags off songs and gives them others. The rest of their tags stay.
async fn swap(
    db: &mut SqliteConnection,
    songs: &[String],
    remove: &[String],
    add: &[String],
) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM song_tags WHERE recording_id IN (SELECT value FROM json_each(?1))
         AND tag_id IN (SELECT value FROM json_each(?2))
         AND tag_id NOT IN (SELECT value FROM json_each(?3))",
    )
    .bind(SqlJson(songs))
    .bind(SqlJson(remove))
    .bind(SqlJson(add))
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO song_tags
         SELECT songs.value, added.value FROM json_each(?1) AS songs, json_each(?2) AS added",
    )
    .bind(SqlJson(songs))
    .bind(SqlJson(add))
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Deserialize, ToSchema)]
pub struct ReplaceTags {
    recording_ids: Vec<String>,
    /// IDs of tags to take off the songs that have them
    #[serde(default)]
    remove: Vec<String>,
    /// Tags for all of the songs. One that is also in `remove` stays.
    #[serde(default)]
    add: Vec<NewTag>,
}

#[derive(Serialize, ToSchema)]
pub struct Replaced {
    /// Songs that are different now
    changed: i64,
}

/// Change tags of many songs at once
///
/// Their other tags stay. All of it can be undone at once.
#[utoipa::path(
    post, path = "/tags/replace", operation_id = "replaceTags", tag = "tags",
    security(("bearer" = [])),
    request_body = ReplaceTags,
    responses(
        (status = 200, body = Replaced, description = "Changed. Songs that no longer exist are left out."),
        (status = "4XX", body = ErrorBody, description = "Not all songs are yours, or one would get too many tags. Nothing has changed."),
    )
)]
pub async fn replace_tags(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<ReplaceTags>,
) -> Result<Json<Replaced>, ApiError> {
    if input.add.len() > MOST {
        return Err(ApiError::invalid(format!(
            "A song can have up to {MOST} tags."
        )));
    }
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let found: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, added_by FROM recordings WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(SqlJson(&input.recording_ids))
    .fetch_all(&mut *db)
    .await?;
    if !found.iter().all(|(_, owner)| user.may_edit(owner)) {
        return Err(ApiError::Forbidden);
    }
    let songs: Vec<String> = found.into_iter().map(|(id, _)| id).collect();
    let mut add = Vec::new();
    for tag in &input.add {
        add.push(find_or_create(&mut db, tag).await?);
    }
    let gone = names(&mut db, &input.remove, &add).await?;
    let new = names(&mut db, &add, &[]).await?;
    let summary = match (gone.is_empty(), new.is_empty()) {
        (false, false) => format!("{gone} → {new}"),
        (false, true) => format!("− {gone}"),
        _ => format!("+ {new}"),
    };
    let change = history::begin(&mut db, &user.account.id, "change_tags", &summary).await?;
    swap(&mut db, &songs, &input.remove, &add).await?;
    if !add.is_empty() {
        let full: Option<String> = sqlx::query_scalar(
            "SELECT title FROM recordings WHERE id IN (SELECT value FROM json_each(?))
             AND (SELECT count(*) FROM song_tags WHERE recording_id = recordings.id) > ? LIMIT 1",
        )
        .bind(SqlJson(&songs))
        .bind(MOST as i64)
        .fetch_optional(&mut *db)
        .await?;
        if let Some(title) = full {
            return Err(ApiError::invalid(format!(
                "\"{title}\" would have more than {MOST} tags. Leave it out, or remove some first."
            )));
        }
    }
    let changed = sqlx::query_scalar(
        "SELECT count(DISTINCT substr(row_key, 1, instr(row_key, '/'))) FROM undo_log
         WHERE change_id = ? AND tbl = 'song_tags'",
    )
    .bind(change)
    .fetch_one(&mut *db)
    .await?;
    history::finish(&mut db).await?;
    search::index_songs(&mut db, &songs).await?;
    search::prune(&mut db).await?;
    db.commit().await?;
    Ok(Json(Replaced { changed }))
}

/// The names of these tags in one line, for the history.
async fn names(
    db: &mut SqliteConnection,
    ids: &[String],
    except: &[String],
) -> sqlx::Result<String> {
    sqlx::query_scalar(
        "SELECT coalesce(group_concat(name, ', '), '') FROM (SELECT name FROM tags
            WHERE id IN (SELECT value FROM json_each(?1))
            AND id NOT IN (SELECT value FROM json_each(?2)) ORDER BY key)",
    )
    .bind(SqlJson(ids))
    .bind(SqlJson(except))
    .fetch_one(db)
    .await
}

/// All songs with a tag, whoever added them
async fn songs_with(db: &mut SqliteConnection, id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT recording_id FROM song_tags WHERE tag_id = ?")
        .bind(id)
        .fetch_all(db)
        .await
}

/// Change a tag's name or kind everywhere
#[utoipa::path(
    patch, path = "/tags/{id}", operation_id = "editTag", tag = "tags",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = NewTag,
    responses(
        (status = 200, body = TagCount, description = "Changed; can be undone. It can have another ID now."),
        (status = "4XX", body = ErrorBody, description = "Name in use, no such tag, or needs `edit_any`"),
    )
)]
pub async fn edit_tag(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<NewTag>,
) -> Result<Json<TagCount>, ApiError> {
    user.require(Permission::EditAny)?;
    let (name, key) = check_name(&input.name)?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let old = find_tag(&mut db, &id).await?;
    let other: Option<(String, bool)> = sqlx::query_as(
        "SELECT id, id IN (SELECT tag_id FROM song_tags) FROM tags WHERE key = ? AND id <> ?",
    )
    .bind(&key)
    .bind(&id)
    .fetch_optional(&mut *db)
    .await?;
    history::begin(&mut db, &user.account.id, "edit_tag", &old.name).await?;
    let id = match other {
        Some((_, true)) => {
            return Err(ApiError::invalid(
                "Another tag has this name. Combine the two instead.",
            ));
        }
        // It is only kept so that a change can be undone, but it holds the name.
        Some((unused, false)) => {
            let songs = songs_with(&mut db, &id).await?;
            swap(&mut db, &songs, &[id], std::slice::from_ref(&unused)).await?;
            unused
        }
        None => id,
    };
    sqlx::query(
        "UPDATE tags SET name = ?2, key = ?3, kind = ?4
         WHERE id = ?1 AND (name, kind) IS NOT (?2, ?4)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&key)
    .bind(input.kind)
    .execute(&mut *db)
    .await?;
    history::finish(&mut db).await?;
    search::rebuild(&mut db).await?;
    let tag = find_tag(&mut db, &id).await?;
    db.commit().await?;
    Ok(Json(tag))
}

/// Combine other tags into this one
///
/// Every song that has one of them gets this one instead.
#[utoipa::path(
    post, path = "/tags/{id}/merge", operation_id = "mergeTags", tag = "tags",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "The tag to keep")),
    request_body = Merge,
    responses(
        (status = 204, description = "Combined; can be undone"),
        (status = "4XX", body = ErrorBody, description = "No such tag, or needs `edit_any`"),
    )
)]
pub async fn merge_tags(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<Merge>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::EditAny)?;
    input.check(&id)?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let keep = find_tag(&mut db, &id).await?;
    history::begin(&mut db, &user.account.id, "merge_tags", &keep.name).await?;
    for from in &input.from {
        find_tag(&mut db, from).await?;
        let songs = songs_with(&mut db, from).await?;
        let (from, keep) = (std::slice::from_ref(from), std::slice::from_ref(&id));
        swap(&mut db, &songs, from, keep).await?;
    }
    history::finish(&mut db).await?;
    search::rebuild(&mut db).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Take a tag off every song
#[utoipa::path(
    delete, path = "/tags/{id}", operation_id = "deleteTag", tag = "tags",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "No song has it any more; can be undone"),
        (status = "4XX", body = ErrorBody, description = "No such tag, or needs `edit_any`"),
    )
)]
pub async fn delete_tag(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::EditAny)?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let tag = find_tag(&mut db, &id).await?;
    history::begin(&mut db, &user.account.id, "delete_tag", &tag.name).await?;
    let songs = songs_with(&mut db, &id).await?;
    swap(&mut db, &songs, &[id], &[]).await?;
    history::finish(&mut db).await?;
    search::rebuild(&mut db).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
