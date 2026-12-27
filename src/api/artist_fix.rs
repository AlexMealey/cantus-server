//! Takes joint names such as "Ana & Ben" apart, one after another. The list is
//! in the database, so it survives restarts.

use std::{sync::Mutex, time::Duration};

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use sqlx::{AssertSqlSafe, SqliteConnection};
use tokio::{sync::Notify, time::sleep};
use utoipa::ToSchema;

use super::{AppState, browse::CREDITED, edit::set_credits, lookup};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{
        history,
        names::{Joint, Names},
        search,
    },
};

/// While MusicBrainz is busy, twice as long each time
const PAUSE: Duration = Duration::from_secs(15);
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);
/// Songs to ask about for one name
const SONGS: i64 = 3;

#[derive(Default)]
pub struct Fixer {
    news: Notify,
    progress: Mutex<Progress>,
}

/// Since it or the server started
#[derive(Clone, Default)]
struct Progress {
    done: i64,
    fixed: i64,
    problem: Option<String>,
    /// The entry in the history
    change: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct ArtistFix {
    running: bool,
    /// Names looked up so far
    done: i64,
    total: i64,
    /// Names that were taken apart
    fixed: i64,
    /// Why it is waiting
    problem: Option<String>,
}

async fn progress(state: &AppState) -> Result<ArtistFix, ApiError> {
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM artist_queue")
        .fetch_one(&state.db)
        .await?;
    let progress = state.artists.progress.lock().unwrap().clone();
    Ok(ArtistFix {
        running: left > 0,
        done: progress.done,
        total: progress.done + left,
        fixed: progress.fixed,
        problem: progress.problem.filter(|_| left > 0),
    })
}

/// Get the progress of fixing artist names
#[utoipa::path(
    get, path = "/artist-fix", operation_id = "getArtistFix", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 200, body = ArtistFix, description = "The current or last one"),
        (status = 403, body = ErrorBody, description = "Needs `edit_any`"),
    )
)]
pub async fn get_fix(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<ArtistFix>, ApiError> {
    user.require(Permission::EditAny)?;
    Ok(Json(progress(&state).await?))
}

/// Take apart names that stand for several artists
///
/// Continues in the background. Everything it changes can be undone at once.
#[utoipa::path(
    post, path = "/artist-fix", operation_id = "startArtistFix", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 200, body = ArtistFix, description = "Started, or running already"),
        (status = "4XX", body = ErrorBody, description = "Lookups are off, or needs `edit_any`"),
    )
)]
pub async fn start_fix(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<ArtistFix>, ApiError> {
    user.require(Permission::EditAny)?;
    lookup::contact(&state, &user).await?;
    if !progress(&state).await?.running {
        *state.artists.progress.lock().unwrap() = Default::default();
        let artists: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT id, name FROM artists WHERE {CREDITED} ORDER BY key"
        )))
        .fetch_all(&state.db)
        .await?;
        let joint = artists
            .into_iter()
            .filter(|(_, name)| Joint::new(name).is_some());
        let ids: Vec<String> = joint.map(|(id, _)| id).collect();
        sqlx::query(
            "INSERT INTO artist_queue SELECT value, ?2 FROM json_each(?1)
             WHERE value IN (SELECT id FROM artists) ORDER BY key ON CONFLICT DO NOTHING",
        )
        .bind(sqlx::types::Json(ids))
        .bind(&user.account.id)
        .execute(&state.db)
        .await?;
        state.artists.news.notify_one();
    }
    Ok(Json(progress(&state).await?))
}

/// Stop fixing artist names
#[utoipa::path(
    delete, path = "/artist-fix", operation_id = "stopArtistFix", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Stopped. What was changed stays"),
        (status = 403, body = ErrorBody, description = "Needs `edit_any`"),
    )
)]
pub async fn stop_fix(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<StatusCode, ApiError> {
    user.require(Permission::EditAny)?;
    sqlx::query("DELETE FROM artist_queue")
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn work(state: &AppState) {
    let mut pause = PAUSE;
    loop {
        match next(state).await {
            Ok(true) => pause = PAUSE,
            Ok(false) => state.artists.news.notified().await,
            Err(error) => {
                if !matches!(error, ApiError::LookupFailed(_)) {
                    tracing::warn!(%error, "cannot fix artist names");
                }
                state.artists.progress.lock().unwrap().problem = Some(error.to_string());
                sleep(pause).await;
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
        }
    }
}

/// Main artists and guests
type Credits = (Vec<String>, Vec<String>);

/// Looks up one name. Returns whether there was one on the list.
async fn next(state: &AppState) -> Result<bool, ApiError> {
    let wanted: Option<(String, String, String)> = sqlx::query_as(
        "SELECT artist_id, user_id, name FROM artist_queue JOIN artists ON artists.id = artist_id
         ORDER BY artist_queue.rowid LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await?;
    let Some((id, user, name)) = wanted else {
        return Ok(false);
    };
    // Asked again for each name: an administrator can turn lookups off.
    let Some(contact) = lookup::saved_contact(state).await? else {
        sqlx::query("DELETE FROM artist_queue")
            .execute(&state.db)
            .await?;
        return Ok(true);
    };
    let credits = match Joint::new(&name) {
        Some(joint) => Some(take_apart(state, &id, &joint, &contact).await?),
        None => None,
    };
    // One artist after all, or nobody knows
    let credits = credits.filter(|(main, guests)| main.len() + guests.len() > 1);

    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    // Someone may have stopped this or renamed the artist meanwhile.
    let still_wanted = sqlx::query(
        "DELETE FROM artist_queue WHERE artist_id = ?1
         RETURNING (SELECT name FROM artists WHERE id = ?1) = ?2",
    )
    .bind(&id)
    .bind(&name)
    .fetch_optional(&mut *db)
    .await?;
    let still_wanted = match still_wanted {
        Some(row) => sqlx::Row::try_get::<bool, _>(&row, 0)?,
        None => false,
    };
    let mut change = state.artists.progress.lock().unwrap().change;
    let mut fixed = false;
    if let Some(credits) = credits.filter(|_| still_wanted) {
        change = Some(history::resume(&mut db, change, &user, "fix_artists", "MusicBrainz").await?);
        fixed = replace(&mut db, &id, &name, &credits).await?;
        history::finish(&mut db).await?;
    }
    db.commit().await?;
    let mut progress = state.artists.progress.lock().unwrap();
    progress.problem = None;
    if still_wanted {
        progress.change = change;
        progress.done += 1;
        progress.fixed += i64::from(fixed);
    }
    Ok(true)
}

/// Finds out who is meant, from how MusicBrainz credits the songs. If it does not
/// know them, artists in the library count, as they do for new music.
async fn take_apart(
    state: &AppState,
    id: &str,
    joint: &Joint,
    contact: &str,
) -> Result<Credits, ApiError> {
    let songs: Vec<String> = sqlx::query_scalar(
        "SELECT title FROM recording_credits JOIN recordings ON recordings.id = recording_id
         WHERE artist_id = ? ORDER BY guest, created_at, recordings.id LIMIT ?",
    )
    .bind(id)
    .bind(SONGS)
    .fetch_all(&state.db)
    .await?;
    let sides: Vec<&String> = [&joint.main].into_iter().chain(&joint.guests).collect();
    let mut found: Vec<Option<Vec<String>>> = sides
        .iter()
        .map(|side| (!Names::has_parts(side)).then(|| vec![side.to_string()]))
        .collect();
    for title in &songs {
        if found.iter().all(Option::is_some) {
            break;
        }
        let artists = sides.iter().map(|side| side.as_str());
        let artists = artists.collect::<Vec<_>>().join(" ");
        let credited = lookup::credited_artists(state, title, &artists, contact).await?;
        let everyone = Names::called(credited.concat());
        let credited: Vec<Names> = credited.into_iter().map(Names::called).collect();
        for (side, found) in sides.iter().zip(&mut found) {
            if found.is_none() {
                // One credit for the whole name means that it is a band.
                *found = match everyone.known(side) {
                    Some(_) => Some(vec![side.to_string()]),
                    None => credited.iter().find_map(|names| names.split(side)),
                };
            }
        }
    }
    let known: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT artist_aliases.key, name FROM artist_aliases
         JOIN artists ON artists.id = artist_id WHERE artists.id <> ?1 AND {CREDITED}
         UNION ALL SELECT key, name FROM artists WHERE id <> ?1 AND {CREDITED}"
    )))
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let library = Names::new(known);
    let mut found = sides.iter().zip(found).map(|(side, found)| {
        let names = found.or_else(|| library.split(side));
        let names = names.unwrap_or_else(|| vec![side.to_string()]);
        // Artists that are there already keep their spelling.
        let names = names.into_iter();
        names
            .map(|name| library.known(&name).cloned().unwrap_or(name))
            .collect::<Vec<_>>()
    });
    let main = found.next().unwrap_or_default();
    Ok((main, found.flatten().collect()))
}

/// Credits others wherever this artist is. Returns whether that was anywhere.
async fn replace(
    db: &mut SqliteConnection,
    id: &str,
    name: &str,
    (main, guests): &Credits,
) -> Result<bool, ApiError> {
    let mut changed = false;
    let songs: Vec<String> =
        sqlx::query_scalar("SELECT recording_id FROM recording_credits WHERE artist_id = ?")
            .bind(id)
            .fetch_all(&mut *db)
            .await?;
    for song in &songs {
        let old: Vec<(String, bool)> = sqlx::query_as(
            "SELECT name, guest FROM recording_credits JOIN artists ON artists.id = artist_id
             WHERE recording_id = ? ORDER BY guest, position",
        )
        .bind(song)
        .fetch_all(&mut *db)
        .await?;
        let (mut artists, mut featured) = (vec![], vec![]);
        for (old, guest) in old {
            let list = if guest { &mut featured } else { &mut artists };
            if old == name {
                list.extend_from_slice(main);
                featured.extend_from_slice(guests);
            } else {
                list.push(old);
            }
        }
        changed |= set_credits(db, "recording", song, &artists, &featured).await?;
    }
    let releases: Vec<String> =
        sqlx::query_scalar("SELECT release_id FROM release_credits WHERE artist_id = ?")
            .bind(id)
            .fetch_all(&mut *db)
            .await?;
    for release in &releases {
        let old: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM release_credits JOIN artists ON artists.id = artist_id
             WHERE release_id = ? ORDER BY position",
        )
        .bind(release)
        .fetch_all(&mut *db)
        .await?;
        let artists = old.into_iter().flat_map(|old| match old == name {
            true => main.clone(),
            false => vec![old],
        });
        let artists: Vec<String> = artists.collect();
        changed |= set_credits(db, "release", release, &artists, &[]).await?;
        search::index_release(db, release).await?;
    }
    search::index_songs(db, &songs).await?;
    search::prune(db).await?;
    Ok(changed)
}
