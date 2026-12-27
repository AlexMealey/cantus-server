use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use sqlx::AssertSqlSafe;
use utoipa::ToSchema;

use super::{AppState, browse::CREDITED, extract::Body};
use crate::{
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
    library::names::Names,
};

const MAX_NAMES: usize = 500;

#[derive(Deserialize, ToSchema)]
pub struct ArtistNames {
    /// At most 500
    names: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ArtistMatch {
    /// As it was sent
    name: String,
    /// The artists that this name certainly stands for
    split: Option<Vec<String>>,
    /// Artists that it may stand for, best first
    suggestions: Vec<Vec<String>>,
}

/// Find out whom artist names mean
///
/// Compares them with the library only. Leaves out names that need no change.
#[utoipa::path(
    post, path = "/artists/match", operation_id = "matchArtists", tag = "library",
    security(("bearer" = [])),
    request_body = ArtistNames,
    responses(
        (status = 200, body = Vec<ArtistMatch>, description = "Names that may mean other artists"),
        (status = "4XX", body = ErrorBody, description = "Too many names"),
    )
)]
pub async fn match_artists(
    State(state): State<AppState>,
    _: CurrentUser,
    Body(input): Body<ArtistNames>,
) -> Result<Json<Vec<ArtistMatch>>, ApiError> {
    if input.names.len() > MAX_NAMES || input.names.iter().any(|name| name.len() > 2000) {
        return Err(ApiError::invalid("These are too many names."));
    }
    let known: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT artist_aliases.key, name FROM artist_aliases
         JOIN artists ON artists.id = artist_id WHERE {CREDITED}
         UNION ALL SELECT key, name FROM artists WHERE {CREDITED}"
    )))
    .fetch_all(&state.db)
    .await?;
    // A big library takes a moment to compare.
    let found = tokio::task::spawn_blocking(move || {
        let known = Names::new(known);
        let found = input.names.into_iter().filter_map(|name| {
            let meaning = known.meaning(&name)?;
            Some(ArtistMatch {
                name,
                split: meaning.split,
                suggestions: meaning.suggestions,
            })
        });
        found.collect()
    });
    let found = found.await;
    Ok(Json(found.map_err(|error| {
        ApiError::internal("comparison failed", error)
    })?))
}
