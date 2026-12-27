use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, types::Json as SqlJson};
use utoipa::{IntoParams, ToSchema};

use super::{
    AppState,
    extract::Query,
    library::{ArtistRef, Artists, AudioInfo, Paging, RELEASE, Release, song_artists},
    tags::{COUNTED, TagCount},
};
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::search,
};

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct SongAlbum {
    pub(super) id: String,
    title: String,
    cover_id: Option<String>,
    /// Whether the song has no album. Then this only holds its own cover, and is
    /// not to be shown.
    #[serde(default)]
    loose: bool,
}

/// A song outside the context of one album.
#[derive(Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct Song {
    pub(super) recording_id: String,
    title: String,
    #[schema(value_type = Vec<ArtistRef>)]
    artists: Artists,
    /// The album it is shown with, if it is on several
    #[schema(value_type = SongAlbum)]
    pub(super) album: SqlJson<SongAlbum>,
    #[schema(value_type = AudioInfo)]
    pub(super) audio: SqlJson<AudioInfo>,
    /// Account ID
    added_by: String,
}

/// The columns of `Song`, for a query on `recordings`.
pub const SONG: &str = concat!(
    "SELECT recordings.id AS recording_id, recordings.title AS title,
    recordings.added_by AS added_by, ",
    song_artists!(),
    " AS artists,
    (SELECT json_object('id', releases.id, 'title', releases.title, 'cover_id', cover_id,
        'loose', json(iif(loose, 'true', 'false')))
        FROM release_tracks JOIN releases ON releases.id = release_id
        WHERE release_tracks.recording_id = recordings.id
        ORDER BY loose, kind = 'compilation', releases.created_at, releases.id LIMIT 1) AS album,
    (SELECT json_object('id', id, 'format', format, 'size', size,
        'duration_ms', duration_ms, 'bitrate', bitrate, 'sample_rate', sample_rate,
        'channels', channels, 'bit_depth', bit_depth, 'small_size', small_size)
        FROM playable_files WHERE playable_files.id = audio_file_id) AS audio
    FROM recordings"
);

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Artist {
    id: String,
    name: String,
    /// Albums credited to this artist
    release_count: i64,
    song_count: i64,
}

const ARTIST: &str = "SELECT artists.id, artists.name,
    (SELECT count(*) FROM release_credits JOIN releases ON releases.id = release_id
        WHERE artist_id = artists.id AND NOT loose) AS release_count,
    (SELECT count(*) FROM recording_credits WHERE artist_id = artists.id) AS song_count
    FROM artists";

/// Others are only kept so that a change can be undone.
pub const CREDITED: &str = "(artists.id IN (SELECT artist_id FROM release_credits)
    OR artists.id IN (SELECT artist_id FROM recording_credits))";

#[derive(Serialize, ToSchema)]
pub struct ArtistPage {
    items: Vec<Artist>,
    total: i64,
}

#[derive(Serialize, ToSchema)]
pub struct ArtistDetails {
    artist: Artist,
    /// Newest first
    releases: Vec<Release>,
    /// Other people's albums with songs of this artist
    appears_on: Vec<Release>,
    /// At most 500
    songs: Vec<Song>,
    /// The ten most common ones of the songs
    tags: Vec<TagCount>,
}

#[derive(Serialize, ToSchema)]
pub struct SearchResults {
    artists: Vec<Artist>,
    releases: Vec<Release>,
    songs: Vec<Song>,
    tags: Vec<TagCount>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchQuery {
    /// Words, or beginnings of words. Accents and case do not matter.
    q: String,
}

/// Search artists, albums and songs
///
/// Returns the best 20 artists, 20 albums, 50 songs and 10 tags.
#[utoipa::path(
    get, path = "/search", operation_id = "search", tag = "library",
    security(("bearer" = [])),
    params(SearchQuery),
    responses((status = 200, body = SearchResults, description = "Best matches first"))
)]
pub async fn search(
    State(state): State<AppState>,
    _: CurrentUser,
    Query(input): Query<SearchQuery>,
) -> Result<Json<SearchResults>, ApiError> {
    let Some(query) = search::query(&input.q) else {
        return Ok(Json(SearchResults {
            artists: vec![],
            releases: vec![],
            songs: vec![],
            tags: vec![],
        }));
    };
    let ranked = |select: &str, table: &str, kind: &str, limit: i64| {
        AssertSqlSafe(format!(
            "{select} JOIN (SELECT id AS found, bm25(search, 0, 0, 10, 1) AS score FROM search
             WHERE search MATCH ? AND kind = '{kind}' ORDER BY score LIMIT {limit})
             ON found = {table}.id ORDER BY score, {table}.id"
        ))
    };
    let mut db = state.db.acquire().await?;
    Ok(Json(SearchResults {
        artists: sqlx::query_as(ranked(ARTIST, "artists", "artist", 20))
            .bind(&query)
            .fetch_all(&mut *db)
            .await?,
        releases: sqlx::query_as(ranked(RELEASE, "releases", "album", 20))
            .bind(&query)
            .fetch_all(&mut *db)
            .await?,
        songs: sqlx::query_as(ranked(SONG, "recordings", "song", 50))
            .bind(&query)
            .fetch_all(&mut *db)
            .await?,
        tags: sqlx::query_as(AssertSqlSafe(format!(
            "{COUNTED} WHERE tags.id IN (SELECT id FROM search WHERE search MATCH ? AND kind = 'tag')
             GROUP BY tags.id ORDER BY song_count DESC, key LIMIT 10"
        )))
        .bind(&query)
        .fetch_all(&mut *db)
        .await?,
    }))
}

#[derive(Serialize, ToSchema)]
pub struct SongPage {
    items: Vec<Song>,
    total: i64,
}

/// List songs without an album, newest first
#[utoipa::path(
    get, path = "/loose-songs", operation_id = "listLooseSongs", tag = "library",
    security(("bearer" = [])),
    params(Paging),
    responses((status = 200, body = SongPage, description = "One page of songs"))
)]
pub async fn list_loose_songs(
    State(state): State<AppState>,
    _: CurrentUser,
    Query(paging): Query<Paging>,
) -> Result<Json<SongPage>, ApiError> {
    const LOOSE: &str = "recordings.id IN (SELECT recording_id FROM release_tracks
            JOIN releases ON releases.id = release_id WHERE loose)
        AND recordings.id NOT IN (SELECT recording_id FROM release_tracks
            JOIN releases ON releases.id = release_id WHERE NOT loose)";
    let (limit, offset) = paging.values();
    let items = sqlx::query_as(AssertSqlSafe(format!(
        "{SONG} WHERE {LOOSE} ORDER BY recordings.created_at DESC, recordings.rowid DESC LIMIT ? OFFSET ?"
    )))
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db)
    .await?;
    let total = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM recordings WHERE {LOOSE}"
    )))
    .fetch_one(&state.db)
    .await?;
    Ok(Json(SongPage { items, total }))
}

/// List artists by name
#[utoipa::path(
    get, path = "/artists", operation_id = "listArtists", tag = "library",
    security(("bearer" = [])),
    params(Paging),
    responses((status = 200, body = ArtistPage, description = "One page of artists"))
)]
pub async fn list_artists(
    State(state): State<AppState>,
    _: CurrentUser,
    Query(paging): Query<Paging>,
) -> Result<Json<ArtistPage>, ApiError> {
    let (limit, offset) = paging.values();
    let items = sqlx::query_as(AssertSqlSafe(format!(
        "{ARTIST} WHERE {CREDITED} ORDER BY key LIMIT ? OFFSET ?"
    )))
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db)
    .await?;
    let total = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM artists WHERE {CREDITED}"
    )))
    .fetch_one(&state.db)
    .await?;
    Ok(Json(ArtistPage { items, total }))
}

/// Get an artist with albums and songs
#[utoipa::path(
    get, path = "/artists/{id}", operation_id = "getArtist", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = ArtistDetails, description = "The artist"),
        (status = 404, body = ErrorBody, description = "No such artist"),
    )
)]
pub async fn get_artist(
    State(state): State<AppState>,
    _: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<ArtistDetails>, ApiError> {
    let mut db = state.db.acquire().await?;
    let artist = sqlx::query_as(AssertSqlSafe(format!(
        "{ARTIST} WHERE artists.id = ? AND {CREDITED}"
    )))
    .bind(&id)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(ApiError::NotFound)?;
    let releases = sqlx::query_as(AssertSqlSafe(format!(
        "{RELEASE} WHERE NOT loose AND id IN (SELECT release_id FROM release_credits WHERE artist_id = ?)
         ORDER BY year DESC, created_at DESC, id"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    let appears_on = sqlx::query_as(AssertSqlSafe(format!(
        "{RELEASE} WHERE NOT loose AND id IN (SELECT release_id FROM release_tracks
            JOIN recording_credits USING (recording_id) WHERE artist_id = ?1)
         AND id NOT IN (SELECT release_id FROM release_credits WHERE artist_id = ?1)
         ORDER BY year DESC, created_at DESC, id"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    let songs = sqlx::query_as(AssertSqlSafe(format!(
        "{SONG} WHERE recordings.id IN
            (SELECT recording_id FROM recording_credits WHERE artist_id = ?)
         ORDER BY recordings.title COLLATE NOCASE, recordings.id LIMIT 500"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    let tags = sqlx::query_as(AssertSqlSafe(format!(
        "{COUNTED} JOIN recording_credits USING (recording_id) WHERE artist_id = ?
         GROUP BY tags.id ORDER BY song_count DESC, key LIMIT 10"
    )))
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    Ok(Json(ArtistDetails {
        tags,
        artist,
        releases,
        appears_on,
        songs,
    }))
}
