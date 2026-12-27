//! Finds lyrics for new songs, and for the whole library if an administrator
//! wants that. The list is in the database, so it survives restarts.

use std::{sync::Mutex, time::Duration};

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use sqlx::SqliteConnection;
use tokio::{sync::Notify, time::sleep};
use utoipa::ToSchema;

use super::{AppState, lookup, songs::save_lyrics};
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::history,
};

/// While LRCLIB is busy, twice as long each time
const PAUSE: Duration = Duration::from_secs(15);
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub struct Finder {
    news: Notify,
    progress: Mutex<Progress>,
}

/// Of the search through the library, since it or the server started
#[derive(Clone, Default)]
struct Progress {
    done: i64,
    found: i64,
    problem: Option<String>,
    /// The entry in the history
    change: Option<i64>,
}

impl Finder {
    pub fn wake(&self) {
        self.news.notify_one();
    }
}

#[derive(Serialize, ToSchema)]
pub struct LyricsSearch {
    running: bool,
    /// Songs looked up so far
    done: i64,
    total: i64,
    /// Songs that got lyrics
    found: i64,
    /// Why it is waiting
    problem: Option<String>,
}

async fn progress(state: &AppState) -> Result<LyricsSearch, ApiError> {
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM lyrics_queue WHERE user_id IS NOT NULL")
            .fetch_one(&state.db)
            .await?;
    let progress = state.lyrics.progress.lock().unwrap().clone();
    Ok(LyricsSearch {
        running: left > 0,
        done: progress.done,
        total: progress.done + left,
        found: progress.found,
        problem: progress.problem.filter(|_| left > 0),
    })
}

/// Get the progress of the search for lyrics
#[utoipa::path(
    get, path = "/lyrics-search", operation_id = "getLyricsSearch", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 200, body = LyricsSearch, description = "The current or last one"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn get_search(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<LyricsSearch>, ApiError> {
    user.require_admin()?;
    Ok(Json(progress(&state).await?))
}

/// Find lyrics for all songs without any
///
/// Continues in the background. Everything it adds can be undone at once.
#[utoipa::path(
    post, path = "/lyrics-search", operation_id = "startLyricsSearch", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 200, body = LyricsSearch, description = "Started, or running already"),
        (status = "4XX", body = ErrorBody, description = "Lookups are off, or not an administrator"),
    )
)]
pub async fn start_search(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<LyricsSearch>, ApiError> {
    user.require_admin()?;
    lookup::contact(&state, &user).await?;
    if !progress(&state).await?.running {
        *state.lyrics.progress.lock().unwrap() = Default::default();
        sqlx::query(
            "INSERT INTO lyrics_queue SELECT id, ? FROM recordings
             WHERE id NOT IN (SELECT recording_id FROM lyrics)
             ORDER BY created_at DESC, id ON CONFLICT DO NOTHING",
        )
        .bind(&user.account.id)
        .execute(&state.db)
        .await?;
        state.lyrics.wake();
    }
    Ok(Json(progress(&state).await?))
}

/// Stop looking for lyrics
///
/// New songs still get theirs.
#[utoipa::path(
    delete, path = "/lyrics-search", operation_id = "stopLyricsSearch", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Stopped"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn stop_search(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<StatusCode, ApiError> {
    user.require_admin()?;
    sqlx::query("DELETE FROM lyrics_queue WHERE user_id IS NOT NULL")
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Puts a new song on the list. Call `wake` afterwards.
pub async fn request(db: &mut SqliteConnection, recording_id: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO lyrics_queue VALUES (?, NULL) ON CONFLICT DO NOTHING")
        .bind(recording_id)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Wanted {
    recording_id: String,
    user_id: Option<String>,
    title: String,
    artist: String,
    duration_ms: i64,
}

pub async fn work(state: &AppState) {
    let mut pause = PAUSE;
    loop {
        match next(state).await {
            Ok(true) => pause = PAUSE,
            Ok(false) => state.lyrics.news.notified().await,
            Err(error) => {
                if !matches!(error, ApiError::LookupFailed(_)) {
                    tracing::warn!(%error, "cannot look for lyrics");
                }
                state.lyrics.progress.lock().unwrap().problem = Some(error.to_string());
                sleep(pause).await;
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
        }
    }
}

/// Looks for one song's lyrics. Returns whether there was one on the list.
async fn next(state: &AppState) -> Result<bool, ApiError> {
    let wanted: Option<Wanted> = sqlx::query_as(
        "SELECT recording_id, user_id, title, duration_ms,
            coalesce((SELECT name FROM recording_credits JOIN artists ON artists.id = artist_id
                WHERE recording_id = recordings.id ORDER BY guest, position LIMIT 1), '') AS artist
         FROM lyrics_queue JOIN recordings ON recordings.id = recording_id
         JOIN audio_files ON audio_files.id = audio_file_id
         ORDER BY user_id IS NOT NULL, lyrics_queue.rowid LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await?;
    let Some(song) = wanted else {
        return Ok(false);
    };
    // Asked again for each song: an administrator can turn lookups off.
    let Some(contact) = lookup::saved_contact(state).await? else {
        sqlx::query("DELETE FROM lyrics_queue")
            .execute(&state.db)
            .await?;
        return Ok(true);
    };
    let (title, artist) = (&song.title, &song.artist);
    let found = lookup::exact_lyrics(state, title, artist, song.duration_ms, &contact).await?;

    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    // Someone may have stopped the search or written lyrics meanwhile.
    let still_wanted = sqlx::query("DELETE FROM lyrics_queue WHERE recording_id = ?")
        .bind(&song.recording_id)
        .execute(&mut *db)
        .await?
        .rows_affected()
        > 0;
    let has_some: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM lyrics WHERE recording_id = ?)")
            .bind(&song.recording_id)
            .fetch_one(&mut *db)
            .await?;
    let found = found.filter(|_| still_wanted && !has_some);
    let mut change = state.lyrics.progress.lock().unwrap().change;
    let mut saved = false;
    if let Some(text) = &found {
        if let Some(user) = &song.user_id {
            let id = history::resume(&mut db, change, user, "find_lyrics", "LRCLIB").await?;
            change = Some(id);
        }
        // Fails if they are too long, which is no reason to try again.
        saved = save_lyrics(&mut db, &song.recording_id, text).await.is_ok();
        history::finish(&mut db).await?;
    }
    db.commit().await?;
    let mut progress = state.lyrics.progress.lock().unwrap();
    progress.problem = None;
    if song.user_id.is_some() && still_wanted {
        progress.change = change;
        progress.done += 1;
        progress.found += i64::from(saved);
    }
    Ok(true)
}
