use std::{collections::HashMap, time::Duration};

use axum::{Json, extract::State};
use serde::Deserialize;
use sqlx::AssertSqlSafe;
use utoipa::ToSchema;

use super::{
    AppState,
    browse::{SONG, Song},
    extract::Body,
    lookup::similar_artists,
};
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::related,
};

const MOST_SONGS: usize = 10_000;
const MOST_ARTISTS: i64 = 5;
/// How long to wait for Last.fm. A later request has the answers.
const PATIENCE: Duration = Duration::from_millis(2500);

#[derive(Deserialize, ToSchema)]
pub struct RelatedQuery {
    /// Recordings that the others should go with
    songs: Vec<String>,
    /// More recordings to leave out
    #[serde(default)]
    exclude: Vec<String>,
    /// Only songs with this tag
    tag_id: Option<String>,
    /// Up to 50
    limit: usize,
    /// Add any other songs if too few are related
    #[serde(default)]
    fill: bool,
}

/// Find songs that go with others
#[utoipa::path(
    post, path = "/related", operation_id = "findRelated", tag = "library",
    security(("bearer" = [])),
    request_body = RelatedQuery,
    responses(
        (status = 200, body = Vec<Song>, description = "The best first, a little different each time"),
        (status = 422, body = ErrorBody, description = "Too many songs"),
    )
)]
pub async fn find_related(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<RelatedQuery>,
) -> Result<Json<Vec<Song>>, ApiError> {
    if input.songs.len() + input.exclude.len() > MOST_SONGS || !(1..=50).contains(&input.limit) {
        return Err(ApiError::invalid(
            "Ask for 1 to 50 songs, with at most 10000 others.",
        ));
    }
    let similar = tokio::time::timeout(PATIENCE, similar(&state, &input.songs)).await;
    // Without Last.fm, everything else still says enough.
    let similar = similar.unwrap_or_else(|_| Ok(HashMap::new()))?;
    let mut db = state.db.acquire().await?;
    let wanted = related::Wanted {
        user_id: &user.account.id,
        seeds: &input.songs,
        exclude: &input.exclude,
        tag_id: input.tag_id.as_deref(),
        similar: &similar,
        limit: input.limit,
        fill: input.fill,
    };
    let random = || getrandom::u32().unwrap_or(u32::MAX / 2) as f64 / u32::MAX as f64;
    let ids = related::find(&mut db, &wanted, random).await?;
    let mut songs: Vec<Song> = sqlx::query_as(AssertSqlSafe(format!(
        "{SONG} WHERE recordings.id IN (SELECT value FROM json_each(?))"
    )))
    .bind(serde_json::json!(ids).to_string())
    .fetch_all(&mut *db)
    .await?;
    songs.sort_by_key(|song| ids.iter().position(|id| *id == song.recording_id));
    Ok(Json(songs))
}

/// Artists like the most common ones of these songs
async fn similar(state: &AppState, songs: &[String]) -> Result<HashMap<String, f64>, ApiError> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM recording_credits JOIN artists ON artists.id = artist_id
         WHERE recording_id IN (SELECT value FROM json_each(?))
         GROUP BY artist_id ORDER BY count(*) DESC, artist_id LIMIT ?",
    )
    .bind(serde_json::json!(songs).to_string())
    .bind(MOST_ARTISTS)
    .fetch_all(&state.db)
    .await?;
    let asked: Vec<_> = names
        .into_iter()
        .map(|name| {
            let state = state.clone();
            // On its own, so that the answer is kept for the next time if it is slow.
            tokio::spawn(async move { similar_artists(&state, &name).await })
        })
        .collect();
    let mut found: HashMap<String, f64> = HashMap::new();
    for answer in asked {
        for (key, alike) in answer.await.unwrap_or_default() {
            let best = found.entry(key).or_default();
            *best = best.max(alike);
        }
    }
    Ok(found)
}
