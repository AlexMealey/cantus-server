//! Correcting and combining albums and artists.

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use sqlx::SqliteConnection;
use utoipa::ToSchema;

use super::{
    AppState,
    extract::Body,
    library::{
        ReleaseDetails, ReleaseInfo, check_cover, delete_unused_songs, load_release, song_credits,
        text,
    },
    tags::{NewTag, set_tags},
};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{history, search},
};

#[derive(Deserialize, ToSchema)]
pub struct EditRelease {
    #[serde(flatten)]
    info: ReleaseInfo,
    /// Every song that stays. Others leave the album, and are deleted if they
    /// are on no other one.
    tracks: Vec<EditTrack>,
}

#[derive(Deserialize, ToSchema)]
pub struct EditTrack {
    id: String,
    disc: i64,
    number: i64,
    title: String,
    artists: Vec<String>,
    /// Artists that the song only features
    #[serde(default)]
    guests: Vec<String>,
    /// Stay as they are if left out
    tags: Option<Vec<NewTag>>,
}

#[derive(sqlx::FromRow)]
struct OldTrack {
    id: String,
    disc: i64,
    number: i64,
    title: Option<String>,
    recording_id: String,
    song_title: String,
    added_by: String,
    albums: i64,
}

/// Replaces a list of credits if it differs.
pub async fn set_credits(
    db: &mut SqliteConnection,
    owner: &'static str,
    id: &str,
    artists: &[String],
    guests: &[String],
) -> Result<bool, ApiError> {
    let (select, delete, insert) = match owner {
        "release" => (
            "SELECT artist_id, 0 FROM release_credits WHERE release_id = ? ORDER BY position",
            "DELETE FROM release_credits WHERE release_id = ?",
            "INSERT INTO release_credits SELECT ?, ?, ? WHERE NOT ?",
        ),
        _ => (
            "SELECT artist_id, guest FROM recording_credits WHERE recording_id = ? ORDER BY guest, position",
            "DELETE FROM recording_credits WHERE recording_id = ?",
            "INSERT INTO recording_credits VALUES (?, ?, ?, ?)",
        ),
    };
    let wanted = song_credits(db, artists, guests).await?;
    let old: Vec<(String, bool)> = sqlx::query_as(select).bind(id).fetch_all(&mut *db).await?;
    if old == wanted {
        return Ok(false);
    }
    sqlx::query(delete).bind(id).execute(&mut *db).await?;
    for (position, (artist, guest)) in wanted.iter().enumerate() {
        sqlx::query(insert)
            .bind(id)
            .bind(position as i64)
            .bind(artist)
            .bind(guest)
            .execute(&mut *db)
            .await?;
    }
    Ok(true)
}

/// Change an album and its songs
///
/// Titles belong to this album if a song is also on others; artists always
/// belong to the song itself. A song without an album becomes an album this way.
#[utoipa::path(
    put, path = "/releases/{id}", operation_id = "editRelease", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = EditRelease,
    responses(
        (status = 200, body = ReleaseDetails, description = "Changed; can be undone"),
        (status = "4XX", body = ErrorBody, description = "Invalid, not yours, or no such album"),
    )
)]
pub async fn edit_release(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<EditRelease>,
) -> Result<Json<ReleaseDetails>, ApiError> {
    let info = &input.info;
    let title = info.check(input.tracks.iter().map(|track| (track.disc, track.number)))?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let release: Option<(String, String)> =
        sqlx::query_as("SELECT title, added_by FROM releases WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *db)
            .await?;
    let (old_title, owner) = release.ok_or(ApiError::NotFound)?;
    if !user.may_edit(&owner) {
        return Err(ApiError::Forbidden);
    }
    check_cover(&mut db, info.cover_id.as_deref()).await?;
    let old: Vec<OldTrack> = sqlx::query_as(
        "SELECT release_tracks.id, disc, number, release_tracks.title, recording_id,
            recordings.title AS song_title, added_by,
            (SELECT count(*) FROM release_tracks AS other
             WHERE other.recording_id = recordings.id) AS albums
         FROM release_tracks JOIN recordings ON recordings.id = recording_id
         WHERE release_id = ?",
    )
    .bind(&id)
    .fetch_all(&mut *db)
    .await?;
    let mut old: HashMap<String, OldTrack> = old.into_iter().map(|t| (t.id.clone(), t)).collect();

    history::begin(&mut db, &user.account.id, "edit_album", &old_title).await?;
    sqlx::query(
        "UPDATE releases SET title = ?2, kind = ?3, year = ?4, cover_id = ?5, loose = 0
         WHERE id = ?1 AND (title, kind, year, cover_id, loose) IS NOT (?2, ?3, ?4, ?5, 0)",
    )
    .bind(&id)
    .bind(&title)
    .bind(info.kind)
    .bind(info.year)
    .bind(&info.cover_id)
    .execute(&mut *db)
    .await?;
    set_credits(&mut db, "release", &id, &info.artists, &[]).await?;

    let mut moves = Vec::new();
    for track in &input.tracks {
        let before = old
            .remove(&track.id)
            .ok_or_else(|| ApiError::invalid("This album changed meanwhile. Reload it."))?;
        let title = text(&track.title, "a title for every song")?;
        if before.albums == 1 {
            sqlx::query("UPDATE recordings SET title = ?2 WHERE id = ?1 AND title <> ?2")
                .bind(&before.recording_id)
                .bind(&title)
                .execute(&mut *db)
                .await?;
        }
        let own = (before.albums > 1 && title != before.song_title).then_some(title);
        if own != before.title {
            sqlx::query("UPDATE release_tracks SET title = ? WHERE id = ?")
                .bind(own)
                .bind(&track.id)
                .execute(&mut *db)
                .await?;
        }
        let song = &before.recording_id;
        let changed = set_credits(&mut db, "recording", song, &track.artists, &track.guests);
        let mut changed = changed.await?;
        if let Some(tags) = &track.tags {
            changed |= set_tags(&mut db, &before.recording_id, tags).await?;
        }
        if changed && !user.may_edit(&before.added_by) {
            return Err(ApiError::invalid(format!(
                "Someone else added \"{}\", so you cannot change its artists or tags.",
                track.title
            )));
        }
        if (track.disc, track.number) != (before.disc, before.number) {
            moves.push(track);
        }
    }
    let removed: Vec<OldTrack> = old.into_values().collect();
    for track in &removed {
        sqlx::query("DELETE FROM release_tracks WHERE id = ?")
            .bind(&track.id)
            .execute(&mut *db)
            .await?;
    }
    // Out of the way first, because songs can swap places.
    for track in &moves {
        sqlx::query("UPDATE release_tracks SET number = -number WHERE id = ?")
            .bind(&track.id)
            .execute(&mut *db)
            .await?;
    }
    for track in &moves {
        sqlx::query("UPDATE release_tracks SET disc = ?, number = ? WHERE id = ?")
            .bind(track.disc)
            .bind(track.number)
            .bind(&track.id)
            .execute(&mut *db)
            .await?;
    }
    delete_unused_songs(&mut db).await?;
    history::finish(&mut db).await?;
    search::index_release(&mut db, &id).await?;
    let removed: Vec<String> = removed.into_iter().map(|t| t.recording_id).collect();
    search::index_songs(&mut db, &removed).await?;
    search::prune(&mut db).await?;
    let details = load_release(&mut db, &id).await?;
    db.commit().await?;
    Ok(Json(details))
}

#[derive(Deserialize, ToSchema)]
pub struct Merge {
    /// IDs of the ones that disappear
    pub(super) from: Vec<String>,
}

impl Merge {
    pub(super) fn check(&self, keep: &str) -> Result<(), ApiError> {
        let different: HashSet<_> = self.from.iter().collect();
        if self.from.is_empty()
            || different.len() != self.from.len()
            || self.from.iter().any(|id| id == keep)
        {
            return Err(ApiError::invalid("Choose something else to combine."));
        }
        Ok(())
    }
}

/// Move all songs of other albums to this one
///
/// Songs that are on both stay once. If track numbers clash, the other album
/// becomes further discs.
#[utoipa::path(
    post, path = "/releases/{id}/merge", operation_id = "mergeReleases", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "The album to keep")),
    request_body = Merge,
    responses(
        (status = 200, body = ReleaseDetails, description = "Combined; can be undone"),
        (status = "4XX", body = ErrorBody, description = "No such album, or needs `merge`"),
    )
)]
pub async fn merge_releases(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<Merge>,
) -> Result<Json<ReleaseDetails>, ApiError> {
    user.require(Permission::Merge)?;
    input.check(&id)?;
    let title = "SELECT title FROM releases WHERE id = ?";
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let kept: Option<String> = sqlx::query_scalar(title)
        .bind(&id)
        .fetch_optional(&mut *db)
        .await?;
    let kept = kept.ok_or(ApiError::NotFound)?;
    history::begin(&mut db, &user.account.id, "merge_albums", &kept).await?;
    for from in &input.from {
        let known: Option<String> = sqlx::query_scalar(title)
            .bind(from)
            .fetch_optional(&mut *db)
            .await?;
        known.ok_or(ApiError::NotFound)?;
        for sql in [
            "DELETE FROM release_tracks WHERE release_id = ?2 AND recording_id IN
                (SELECT recording_id FROM release_tracks WHERE release_id = ?1)",
            // An independent song goes after the last one, not onto a disc of its own.
            "UPDATE release_tracks SET (disc, number) =
                (SELECT disc, number + 1 FROM release_tracks WHERE release_id = ?1
                 ORDER BY disc DESC, number DESC LIMIT 1)
             WHERE release_id = ?2 AND EXISTS (SELECT 1 FROM releases WHERE id = ?2 AND loose)
                AND EXISTS (SELECT 1 FROM release_tracks WHERE release_id = ?1)",
            "UPDATE release_tracks SET release_id = ?1, disc = disc + iif(
                EXISTS (SELECT 1 FROM release_tracks AS theirs JOIN release_tracks AS ours
                    ON ours.disc = theirs.disc AND ours.number = theirs.number
                    WHERE theirs.release_id = ?2 AND ours.release_id = ?1),
                (SELECT max(disc) FROM release_tracks WHERE release_id = ?1), 0)
             WHERE release_id = ?2",
            "UPDATE releases SET cover_id = coalesce(cover_id,
                (SELECT cover_id FROM releases WHERE id = ?2)) WHERE id = ?1",
            "DELETE FROM releases WHERE id = ?2 AND id <> ?1",
            "UPDATE releases SET loose = 0 WHERE id = ?1 AND loose",
        ] {
            sqlx::query(sql)
                .bind(&id)
                .bind(from)
                .execute(&mut *db)
                .await?;
        }
    }
    history::finish(&mut db).await?;
    search::rebuild(&mut db).await?;
    let details = load_release(&mut db, &id).await?;
    db.commit().await?;
    Ok(Json(details))
}

#[derive(Deserialize, ToSchema)]
pub struct EditArtist {
    name: String,
}

/// Rename an artist everywhere
///
/// Later uploads with the old name still find the artist.
#[utoipa::path(
    patch, path = "/artists/{id}", operation_id = "editArtist", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    request_body = EditArtist,
    responses(
        (status = 204, description = "Renamed; can be undone"),
        (status = "4XX", body = ErrorBody, description = "Name in use, no such artist, or needs `edit_any`"),
    )
)]
pub async fn edit_artist(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<EditArtist>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::EditAny)?;
    let name = text(&input.name, "a name")?;
    let key = name.to_lowercase();
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let (old_name, old_key) = find_artist(&mut db, &id).await?;
    let taken: Option<String> = sqlx::query_scalar(
        "SELECT id FROM artists WHERE key = ?1 AND id <> ?2
         UNION SELECT artist_id FROM artist_aliases WHERE key = ?1 AND artist_id <> ?2",
    )
    .bind(&key)
    .bind(&id)
    .fetch_optional(&mut *db)
    .await?;
    if taken.is_some() {
        return Err(ApiError::invalid(
            "Another artist has this name. Combine the two instead.",
        ));
    }
    history::begin(&mut db, &user.account.id, "edit_artist", &old_name).await?;
    sqlx::query("DELETE FROM artist_aliases WHERE key = ?")
        .bind(&key)
        .execute(&mut *db)
        .await?;
    sqlx::query("UPDATE artists SET name = ?2, key = ?3 WHERE id = ?1 AND name <> ?2")
        .bind(&id)
        .bind(&name)
        .bind(&key)
        .execute(&mut *db)
        .await?;
    if key != old_key {
        sqlx::query("INSERT INTO artist_aliases VALUES (?, ?)")
            .bind(&old_key)
            .bind(&id)
            .execute(&mut *db)
            .await?;
    }
    history::finish(&mut db).await?;
    search::rebuild(&mut db).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Name and key
async fn find_artist(db: &mut SqliteConnection, id: &str) -> Result<(String, String), ApiError> {
    let artist = sqlx::query_as("SELECT name, key FROM artists WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    artist.ok_or(ApiError::NotFound)
}

/// Combine other artists into this one
///
/// Later uploads with their names count as this artist too.
#[utoipa::path(
    post, path = "/artists/{id}/merge", operation_id = "mergeArtists", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "The artist to keep")),
    request_body = Merge,
    responses(
        (status = 204, description = "Combined; can be undone"),
        (status = "4XX", body = ErrorBody, description = "No such artist, or needs `merge`"),
    )
)]
pub async fn merge_artists(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Body(input): Body<Merge>,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::Merge)?;
    input.check(&id)?;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let (name, _) = find_artist(&mut db, &id).await?;
    history::begin(&mut db, &user.account.id, "merge_artists", &name).await?;
    for from in &input.from {
        let (_, key) = find_artist(&mut db, from).await?;
        for sql in [
            // Who is a main artist under one name is no guest under the other.
            "UPDATE recording_credits SET guest = 0 WHERE artist_id = ?1 AND guest AND recording_id IN
                (SELECT recording_id FROM recording_credits WHERE artist_id = ?2 AND NOT guest)",
            "DELETE FROM recording_credits WHERE artist_id = ?2 AND recording_id IN
                (SELECT recording_id FROM recording_credits WHERE artist_id = ?1)",
            "UPDATE recording_credits SET artist_id = ?1 WHERE artist_id = ?2",
            "DELETE FROM release_credits WHERE artist_id = ?2 AND release_id IN
                (SELECT release_id FROM release_credits WHERE artist_id = ?1)",
            "UPDATE release_credits SET artist_id = ?1 WHERE artist_id = ?2",
            "UPDATE artist_aliases SET artist_id = ?1 WHERE artist_id = ?2",
            // The row stays until this can no longer be undone, but its name is free.
            "UPDATE artists SET key = 'merged ' || id || ?1 WHERE id = ?2",
        ] {
            sqlx::query(sql)
                .bind(&id)
                .bind(from)
                .execute(&mut *db)
                .await?;
        }
        sqlx::query("INSERT INTO artist_aliases VALUES (?, ?)")
            .bind(key)
            .bind(&id)
            .execute(&mut *db)
            .await?;
    }
    history::finish(&mut db).await?;
    search::rebuild(&mut db).await?;
    db.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
