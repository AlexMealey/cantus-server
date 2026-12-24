//! Finds genres for albums that have no tags yet, one after another. Only
//! MusicBrainz is asked here, because its genres may be stored.

use std::{collections::HashSet, sync::Mutex, time::Duration};

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use utoipa::ToSchema;

use super::{
    AppState,
    lookup::{self, FoundTag},
    tags::{NewTag, set_tags},
};
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::{history, search},
};

/// Tries for one album while the service is busy
const TRIES: usize = 4;
const PAUSE: Duration = Duration::from_secs(15);

#[derive(Clone, Default, Serialize, ToSchema)]
pub struct TagSearch {
    running: bool,
    /// Albums looked at so far
    done: usize,
    total: usize,
    /// Albums that got tags
    tagged: usize,
    /// Why it stopped early
    error: Option<String>,
    #[serde(skip)]
    stop: bool,
}

pub type Tagging = Mutex<TagSearch>;

/// Get the progress of the search for tags
#[utoipa::path(
    get, path = "/tag-search", operation_id = "getTagSearch", tag = "tags",
    security(("bearer" = [])),
    responses(
        (status = 200, body = TagSearch, description = "The current or last one"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn get_search(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<TagSearch>, ApiError> {
    user.require_admin()?;
    Ok(Json(state.tagging.lock().unwrap().clone()))
}

/// Find tags for songs without any
///
/// Continues in the background. Everything it adds can be undone at once.
#[utoipa::path(
    post, path = "/tag-search", operation_id = "startTagSearch", tag = "tags",
    security(("bearer" = [])),
    responses(
        (status = 200, body = TagSearch, description = "Started, or running already"),
        (status = "4XX", body = ErrorBody, description = "Lookups are off, or not an administrator"),
    )
)]
pub async fn start_search(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<TagSearch>, ApiError> {
    user.require_admin()?;
    lookup::contact(&state, &user).await?;
    let albums: Vec<Album> = sqlx::query_as(
        "SELECT id, title, (SELECT count(*) FROM release_tracks WHERE release_id = releases.id) AS songs,
            coalesce((SELECT name FROM release_credits JOIN artists ON artists.id = artist_id
                WHERE release_id = releases.id ORDER BY position LIMIT 1), '') AS artist
         FROM releases WHERE id IN (SELECT release_id FROM release_tracks
            WHERE recording_id NOT IN (SELECT recording_id FROM song_tags))
         ORDER BY created_at DESC, id",
    )
    .fetch_all(&state.db)
    .await?;
    let status = {
        let mut search = state.tagging.lock().unwrap();
        if search.running {
            return Ok(Json(search.clone()));
        }
        *search = TagSearch {
            running: true,
            total: albums.len(),
            ..Default::default()
        };
        search.clone()
    };
    tokio::spawn(async move {
        let result = run(&state, &user, albums).await;
        let mut search = state.tagging.lock().unwrap();
        search.running = false;
        search.error = result.err().map(|error| error.to_string());
    });
    Ok(Json(status))
}

/// Stop looking for tags
#[utoipa::path(
    delete, path = "/tag-search", operation_id = "stopTagSearch", tag = "tags",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Stops after the current album"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn stop_search(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<StatusCode, ApiError> {
    user.require_admin()?;
    state.tagging.lock().unwrap().stop = true;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(sqlx::FromRow)]
struct Album {
    id: String,
    title: String,
    songs: i64,
    artist: String,
}

async fn run(state: &AppState, user: &CurrentUser, albums: Vec<Album>) -> Result<(), ApiError> {
    let mut change = None;
    for album in albums {
        if state.tagging.lock().unwrap().stop {
            break;
        }
        // Asked again for each album: an administrator can turn lookups off.
        let contact = lookup::contact(state, user).await?;
        let mut tries = 0;
        let found = loop {
            let found =
                lookup::album_genres(state, &album.title, &album.artist, album.songs, &contact);
            match found.await {
                Err(ApiError::LookupFailed(_)) if tries < TRIES => {
                    tries += 1;
                    tokio::time::sleep(PAUSE).await;
                }
                result => break result?,
            }
        };
        let tagged = !found.is_empty() && add(state, user, &album, found, &mut change).await?;
        let mut search = state.tagging.lock().unwrap();
        search.done += 1;
        search.tagged += usize::from(tagged);
    }
    Ok(())
}

/// Tags the album's songs that have none. Returns whether there were any.
async fn add(
    state: &AppState,
    user: &CurrentUser,
    album: &Album,
    found: Vec<FoundTag>,
    change: &mut Option<i64>,
) -> Result<bool, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    // The album may have changed while the service was thinking.
    let songs: HashSet<String> = sqlx::query_scalar(
        "SELECT recording_id FROM release_tracks WHERE release_id = ?
         AND recording_id NOT IN (SELECT recording_id FROM song_tags)",
    )
    .bind(&album.id)
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .collect();
    if songs.is_empty() {
        return Ok(false);
    }
    let id = history::resume(
        &mut db,
        *change,
        &user.account.id,
        "find_tags",
        "MusicBrainz",
    )
    .await?;
    let tags: Vec<NewTag> = found.into_iter().map(Into::into).collect();
    for song in &songs {
        set_tags(&mut db, song, &tags).await?;
    }
    history::finish(&mut db).await?;
    search::index_release(&mut db, &album.id).await?;
    db.commit().await?;
    *change = Some(id);
    Ok(true)
}
