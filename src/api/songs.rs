//! Lyrics, fingerprints and songs that turn out to be the same.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, SqliteConnection};
use utoipa::ToSchema;

use super::{
    AppState,
    browse::{SONG, Song},
    edit::set_credits,
    extract::Body,
    library::{check_cover, check_year, text},
    tags::{NewTag, TAGS, Tags, set_tags},
};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{fingerprint, history, search, small},
};

type Reply<T> = Result<Json<T>, ApiError>;

const MAX_LYRICS: usize = 100_000;

#[derive(Serialize, ToSchema)]
pub struct Lyrics {
    /// Plain, or LRC with a time on each line. Empty if there are none.
    text: String,
    can_edit: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct NewLyrics {
    /// Empty removes them
    text: String,
}

/// Title, and whether this person may edit the song.
async fn find_song(
    db: &mut SqliteConnection,
    user: &CurrentUser,
    id: &str,
) -> Result<(String, bool), ApiError> {
    let song: Option<(String, String)> =
        sqlx::query_as("SELECT title, added_by FROM recordings WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?;
    let (title, owner) = song.ok_or(ApiError::NotFound)?;
    Ok((title, user.may_edit(&owner)))
}

#[derive(Serialize, ToSchema)]
pub struct SongDetails {
    #[serde(flatten)]
    song: Song,
    #[schema(value_type = Vec<super::tags::Tag>)]
    tags: Tags,
    /// Of the album it is shown with
    year: Option<i64>,
}

async fn load_song(db: &mut SqliteConnection, id: &str) -> Result<SongDetails, ApiError> {
    let sql = AssertSqlSafe(format!("{SONG} WHERE recordings.id = ?"));
    let song = sqlx::query_as(sql).bind(id).fetch_optional(&mut *db);
    let song: Song = song.await?.ok_or(ApiError::NotFound)?;
    let sql = AssertSqlSafe(format!("SELECT {TAGS} FROM recordings WHERE id = ?"));
    let tags = sqlx::query_scalar(sql).bind(id).fetch_one(&mut *db).await?;
    let year = sqlx::query_scalar("SELECT year FROM releases WHERE id = ?");
    let year = year.bind(&song.album.id).fetch_one(&mut *db).await?;
    Ok(SongDetails { song, tags, year })
}

/// Get a song
///
/// With its own title. Albums can name it differently.
#[utoipa::path(
    get, path = "/recordings/{id}", operation_id = "getSong", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = SongDetails, description = "The song"),
        (status = 404, body = ErrorBody, description = "No such song"),
    )
)]
pub async fn get_song(
    State(state): State<AppState>,
    _: CurrentUser,
    Path(id): Path<String>,
) -> Reply<SongDetails> {
    let mut db = state.db.acquire().await?;
    Ok(Json(load_song(&mut db, &id).await?))
}

#[derive(Deserialize, ToSchema)]
pub struct EditSong {
    title: String,
    /// Names in order; matching artists are reused
    artists: Vec<String>,
    /// Artists that the song only features
    #[serde(default)]
    guests: Vec<String>,
    /// For a song without an album; ignored for others. Stays as it is if left out.
    own: Option<OwnDetails>,
    /// Stay as they are if left out
    tags: Option<Vec<NewTag>>,
}

/// What belongs to an album otherwise
#[derive(Deserialize, ToSchema)]
pub struct OwnDetails {
    cover_id: Option<String>,
    year: Option<i64>,
}

/// Change a song
///
/// Albums that name it differently keep their title.
#[utoipa::path(
    put, path = "/recordings/{id}", operation_id = "editSong", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = EditSong,
    responses(
        (status = 200, body = SongDetails, description = "Changed; can be undone"),
        (status = "4XX", body = ErrorBody, description = "Invalid, not yours, or no such song"),
    )
)]
pub async fn edit_song(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<EditSong>,
) -> Reply<SongDetails> {
    let title = text(&input.title, "a title")?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let (old_title, can_edit) = find_song(&mut db, &user, &id).await?;
    if !can_edit {
        return Err(ApiError::Forbidden);
    }
    history::begin(&mut db, &user.account.id, "edit_song", &old_title).await?;
    sqlx::query("UPDATE recordings SET title = ?2 WHERE id = ?1 AND title <> ?2")
        .bind(&id)
        .bind(&title)
        .execute(&mut *db)
        .await?;
    let (artists, guests) = (&input.artists, &input.guests);
    set_credits(&mut db, "recording", &id, artists, guests).await?;
    let loose: Vec<String> = sqlx::query_scalar(
        "SELECT releases.id FROM releases JOIN release_tracks ON release_id = releases.id
         WHERE loose AND recording_id = ?",
    )
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    for release in &loose {
        sqlx::query("UPDATE releases SET title = ?2 WHERE id = ?1 AND title <> ?2")
            .bind(release)
            .bind(&title)
            .execute(&mut *db)
            .await?;
        set_credits(&mut db, "release", release, artists, &[]).await?;
        if let Some(own) = &input.own {
            check_year(own.year)?;
            check_cover(&mut db, own.cover_id.as_deref()).await?;
            sqlx::query(
                "UPDATE releases SET cover_id = ?2, year = ?3
                 WHERE id = ?1 AND (cover_id, year) IS NOT (?2, ?3)",
            )
            .bind(release)
            .bind(&own.cover_id)
            .bind(own.year)
            .execute(&mut *db)
            .await?;
        }
    }
    if let Some(tags) = &input.tags {
        set_tags(&mut db, &id, tags).await?;
    }
    history::finish(&mut db).await?;
    search::index_songs(&mut db, std::slice::from_ref(&id)).await?;
    search::prune(&mut db).await?;
    let song = load_song(&mut db, &id).await?;
    db.commit().await?;
    Ok(Json(song))
}

/// Stores lyrics, or removes them if there is only white space.
pub async fn save_lyrics(
    db: &mut SqliteConnection,
    recording_id: &str,
    text: &str,
) -> Result<(), ApiError> {
    let text = text.replace("\r\n", "\n").replace('\0', "");
    let text = text.trim();
    if text.len() > MAX_LYRICS {
        return Err(ApiError::invalid("These lyrics are too long."));
    }
    let query = if text.is_empty() {
        sqlx::query("DELETE FROM lyrics WHERE recording_id = ?").bind(recording_id)
    } else {
        sqlx::query(
            "INSERT INTO lyrics VALUES (?, ?)
             ON CONFLICT DO UPDATE SET text = excluded.text WHERE text <> excluded.text",
        )
        .bind(recording_id)
        .bind(text)
    };
    query.execute(db).await?;
    Ok(())
}

/// Get a song's lyrics
#[utoipa::path(
    get, path = "/recordings/{id}/lyrics", operation_id = "getLyrics", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = Lyrics, description = "The lyrics"),
        (status = 404, body = ErrorBody, description = "No such song"),
    )
)]
pub async fn get_lyrics(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Reply<Lyrics> {
    let mut db = state.db.acquire().await?;
    let (_, can_edit) = find_song(&mut db, &user, &id).await?;
    let text: Option<String> = sqlx::query_scalar("SELECT text FROM lyrics WHERE recording_id = ?")
        .bind(&id)
        .fetch_optional(&mut *db)
        .await?;
    let text = text.unwrap_or_default();
    Ok(Json(Lyrics { text, can_edit }))
}

/// Change a song's lyrics
#[utoipa::path(
    put, path = "/recordings/{id}/lyrics", operation_id = "setLyrics", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = NewLyrics,
    responses(
        (status = 204, description = "Saved"),
        (status = "4XX", body = ErrorBody, description = "Too long, not yours, or no such song"),
    )
)]
pub async fn set_lyrics(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<NewLyrics>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let (title, can_edit) = find_song(&mut db, &user, &id).await?;
    if !can_edit {
        return Err(ApiError::Forbidden);
    }
    history::begin(&mut db, &user.account.id, "edit_lyrics", &title).await?;
    save_lyrics(&mut db, &id, &input.text).await?;
    history::finish(&mut db).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Stores a fingerprint and notes which other songs sound the same.
pub async fn save_fingerprint(
    db: &mut SqliteConnection,
    audio_file_id: &str,
    text: &str,
) -> Result<(), ApiError> {
    let data = fingerprint::decode(text)
        .ok_or_else(|| ApiError::invalid("The fingerprint is not valid."))?;
    sqlx::query("INSERT INTO fingerprints VALUES (?, ?) ON CONFLICT DO NOTHING")
        .bind(audio_file_id)
        .bind(&data)
        .execute(&mut *db)
        .await?;
    if data.is_empty() {
        return Ok(());
    }
    let candidates: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT mine.id, other.id, fingerprints.data
         FROM recordings AS mine
         JOIN audio_files AS file ON file.id = mine.audio_file_id
         JOIN audio_files AS near ON near.duration_ms
            BETWEEN file.duration_ms - ?2 AND file.duration_ms + ?2 AND near.id <> file.id
         JOIN recordings AS other ON other.audio_file_id = near.id
         JOIN fingerprints ON fingerprints.audio_file_id = near.id
         WHERE mine.audio_file_id = ?1",
    )
    .bind(audio_file_id)
    .bind(fingerprint::LENGTH_TOLERANCE_MS)
    .fetch_all(&mut *db)
    .await?;
    let compared = tokio::task::spawn_blocking(move || {
        let scored = candidates.into_iter().map(|(mine, other, theirs)| {
            let score = fingerprint::similarity(&data, &theirs);
            (mine, other, score)
        });
        scored
            .filter(|(.., score)| *score >= fingerprint::ALIKE)
            .collect::<Vec<_>>()
    });
    let alike = compared
        .await
        .map_err(|error| ApiError::internal("comparison failed", error))?;
    for (mine, other, score) in alike {
        sqlx::query(
            "INSERT INTO duplicate_pairs (a, b, similarity) VALUES (min(?1, ?2), max(?1, ?2), ?3)
             ON CONFLICT DO NOTHING",
        )
        .bind(mine)
        .bind(other)
        .bind(score)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

#[derive(Serialize, ToSchema)]
pub struct DuplicatePair {
    /// From 0 to 1
    similarity: f64,
    first: Song,
    second: Song,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Unchecked {
    audio_file_id: String,
    title: String,
    duration_ms: i64,
}

#[derive(Serialize, ToSchema)]
pub struct Duplicates {
    /// Most alike first, at most 100
    pairs: Vec<DuplicatePair>,
    /// Songs nobody's device has listened to yet, at most 500
    unchecked: Vec<Unchecked>,
    /// Whether this server can make smaller copies; see `keep_small` of `mergeSongs`
    can_shrink: bool,
}

/// List songs that sound the same
#[utoipa::path(
    get, path = "/duplicates", operation_id = "listDuplicates", tag = "duplicates",
    security(("bearer" = [])),
    responses(
        (status = 200, body = Duplicates, description = "Pairs to decide about"),
        (status = 403, body = ErrorBody, description = "Needs `merge`"),
    )
)]
pub async fn list_duplicates(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Reply<Duplicates> {
    user.require(Permission::Merge)?;
    let mut db = state.db.begin().await?;
    let found: Vec<(String, String, f64)> = sqlx::query_as(
        "SELECT a, b, similarity FROM duplicate_pairs WHERE NOT dismissed
         ORDER BY similarity DESC, a, b LIMIT 100",
    )
    .fetch_all(&mut *db)
    .await?;
    let mut pairs = Vec::new();
    for (a, b, similarity) in found {
        let mut songs = Vec::new();
        for id in [a, b] {
            let sql = AssertSqlSafe(format!("{SONG} WHERE recordings.id = ?"));
            let song: Song = sqlx::query_as(sql).bind(id).fetch_one(&mut *db).await?;
            songs.push(song);
        }
        let second = songs.pop().expect("two songs");
        let first = songs.pop().expect("two songs");
        pairs.push(DuplicatePair {
            similarity,
            first,
            second,
        });
    }
    let unchecked = sqlx::query_as(
        "SELECT audio_file_id, title, duration_ms FROM recordings
         JOIN audio_files ON audio_files.id = audio_file_id
         WHERE audio_file_id NOT IN (SELECT audio_file_id FROM fingerprints)
            AND duration_ms BETWEEN 10000 AND 600000
         ORDER BY recordings.created_at DESC LIMIT 500",
    )
    .fetch_all(&mut *db)
    .await?;
    Ok(Json(Duplicates {
        pairs,
        unchecked,
        can_shrink: state.small.available,
    }))
}

#[derive(Deserialize, ToSchema)]
pub struct NewFingerprint {
    /// Base64 of little-endian 32-bit numbers, or empty if the song is unreadable
    data: String,
}

/// Say what a song sounds like
#[utoipa::path(
    put, path = "/audio/{id}/fingerprint", operation_id = "setFingerprint", tag = "duplicates",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "Audio file ID")),
    request_body = NewFingerprint,
    responses(
        (status = 204, description = "Compared with all other songs"),
        (status = "4XX", body = ErrorBody, description = "Invalid, not allowed or no such file"),
    )
)]
pub async fn set_fingerprint(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<NewFingerprint>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::Merge)?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM recordings WHERE audio_file_id = ?")
        .bind(&id)
        .fetch_optional(&mut *db)
        .await?;
    known.ok_or(ApiError::NotFound)?;
    save_fingerprint(&mut db, &id, &input.data).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct SongPair {
    first: String,
    second: String,
}

/// Say that two songs only sound alike
#[utoipa::path(
    post, path = "/duplicates/dismiss", operation_id = "dismissDuplicate", tag = "duplicates",
    security(("bearer" = [])),
    request_body = SongPair,
    responses(
        (status = 204, description = "They are not listed again"),
        (status = "4XX", body = ErrorBody, description = "Not listed, or needs `merge`"),
    )
)]
pub async fn dismiss_duplicate(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<SongPair>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::Merge)?;
    let done = sqlx::query(
        "UPDATE duplicate_pairs SET dismissed = 1 WHERE a = min(?1, ?2) AND b = max(?1, ?2)",
    )
    .bind(input.first)
    .bind(input.second)
    .execute(&state.db)
    .await?;
    if done.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct MergeSong {
    /// The song to replace, on every album and playlist
    from: String,
    /// Make sure that the kept song has its original and a smaller copy. For a copy
    /// in high quality and one in low: the song then has both.
    #[serde(default)]
    keep_small: bool,
}

/// Replace one song with another
///
/// Albums keep their own titles. The replaced file is deleted after 30 days.
#[utoipa::path(
    post, path = "/recordings/{id}/merge", operation_id = "mergeSongs", tag = "duplicates",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "The song to keep")),
    request_body = MergeSong,
    responses(
        (status = 204, description = "Merged"),
        (status = "4XX", body = ErrorBody, description = "No such song, or needs `merge`"),
    )
)]
pub async fn merge_songs(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(keep): Path<String>,
    Body(input): Body<MergeSong>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::Merge)?;
    if keep == input.from {
        return Err(ApiError::invalid("Choose two different songs."));
    }
    let _files = state.library.files.lock().await;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let (title, _) = find_song(&mut db, &user, &keep).await?;
    find_song(&mut db, &user, &input.from).await?;
    if input.keep_small && !small::keep_both(&mut db, &keep, state.small.available).await? {
        return Err(ApiError::invalid(
            "This server cannot make a smaller file of this song. Keep one of the two instead.",
        ));
    }
    history::begin(&mut db, &user.account.id, "merge_songs", &title).await?;
    for sql in [
        // The other one has a place in the library already.
        "DELETE FROM releases WHERE loose AND id IN
            (SELECT release_id FROM release_tracks WHERE recording_id = ?2) AND ?1 <> ?2",
        "UPDATE release_tracks SET recording_id = ?1, title = nullif(
            coalesce(title, (SELECT title FROM recordings WHERE id = ?2)),
            (SELECT title FROM recordings WHERE id = ?1)) WHERE recording_id = ?2",
        "DELETE FROM playlist_songs WHERE recording_id = ?2
            AND playlist_id IN (SELECT playlist_id FROM playlist_songs WHERE recording_id = ?1)",
        "UPDATE playlist_songs SET recording_id = ?1 WHERE recording_id = ?2",
        "INSERT INTO lyrics SELECT ?1, text FROM lyrics WHERE recording_id = ?2
            AND NOT EXISTS (SELECT 1 FROM lyrics WHERE recording_id = ?1)",
        "INSERT INTO song_tags SELECT ?1, tag_id FROM song_tags WHERE recording_id = ?2
            AND tag_id NOT IN (SELECT tag_id FROM song_tags WHERE recording_id = ?1)",
        "DELETE FROM recordings WHERE id = ?2 AND id <> ?1",
    ] {
        sqlx::query(sql)
            .bind(&keep)
            .bind(&input.from)
            .execute(&mut *db)
            .await?;
    }
    history::finish(&mut db).await?;
    search::index_songs(&mut db, &[keep, input.from]).await?;
    db.commit().await?;
    if input.keep_small {
        state.small.wake();
    }
    Ok(StatusCode::NO_CONTENT)
}
