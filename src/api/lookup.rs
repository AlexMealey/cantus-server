use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    AppState,
    extract::{Body, Query},
    library::{NewImage, ReleaseKind, save_image},
};
use crate::{
    auth::{
        permissions::{Permission, Role},
        session::CurrentUser,
    },
    error::{ApiError, ErrorBody},
    lookup::PATIENCE,
};

type Reply<T> = Result<Json<T>, ApiError>;

const CONTACT: &str = "lookup_contact";

async fn saved_contact(state: &AppState) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(CONTACT)
        .fetch_optional(&state.db)
        .await
}

/// Checks the permission and returns whom the services can contact.
async fn contact(state: &AppState, user: &CurrentUser) -> Result<String, ApiError> {
    if user.require(Permission::EditAny).is_err() {
        user.require(Permission::Upload)?;
    }
    saved_contact(state).await?.ok_or(ApiError::LookupDisabled)
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct LookupSettings {
    /// Email or web address that MusicBrainz, the Cover Art Archive and LRCLIB
    /// receive with every request. Lookups are off without one.
    contact: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct LookupStatus {
    enabled: bool,
}

/// Ask whether online lookups are on
#[utoipa::path(
    get, path = "/lookup", operation_id = "getLookupStatus", tag = "lookup",
    security(("bearer" = [])),
    responses((status = 200, body = LookupStatus, description = "Status"))
)]
pub async fn lookup_status(State(state): State<AppState>, _: CurrentUser) -> Reply<LookupStatus> {
    let enabled = saved_contact(&state).await?.is_some();
    Ok(Json(LookupStatus { enabled }))
}

fn require_admin(user: &CurrentUser) -> Result<(), ApiError> {
    match user.account.role {
        Role::Admin => Ok(()),
        _ => Err(ApiError::Forbidden),
    }
}

/// Get the settings for online lookups
#[utoipa::path(
    get, path = "/settings/lookup", operation_id = "getLookupSettings", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 200, body = LookupSettings, description = "Settings"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn get_settings(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Reply<LookupSettings> {
    require_admin(&user)?;
    let contact = saved_contact(&state).await?;
    Ok(Json(LookupSettings { contact }))
}

/// Turn online lookups on or off
#[utoipa::path(
    put, path = "/settings/lookup", operation_id = "setLookupSettings", tag = "lookup",
    security(("bearer" = [])),
    request_body = LookupSettings,
    responses(
        (status = 200, body = LookupSettings, description = "Saved"),
        (status = "4XX", body = ErrorBody, description = "Invalid, or not an administrator"),
    )
)]
pub async fn set_settings(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<LookupSettings>,
) -> Reply<LookupSettings> {
    require_admin(&user)?;
    let contact = input.contact.as_deref().map(str::trim).unwrap_or_default();
    if contact.is_empty() {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(CONTACT)
            .execute(&state.db)
            .await?;
        return Ok(Json(LookupSettings { contact: None }));
    }
    // It becomes part of a request header.
    let safe = contact.len() <= 200
        && contact
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !b"()".contains(&byte));
    let web = contact.starts_with("https://") || contact.starts_with("http://");
    let email = contact
        .split_once('@')
        .is_some_and(|(name, host)| !name.is_empty() && host.contains('.'));
    if !safe || !(web || email) {
        return Err(ApiError::invalid(
            "Enter an email address or a web address.",
        ));
    }
    sqlx::query(
        "INSERT INTO settings VALUES (?, ?) ON CONFLICT DO UPDATE SET value = excluded.value",
    )
    .bind(CONTACT)
    .bind(contact)
    .execute(&state.db)
    .await?;
    Ok(Json(LookupSettings {
        contact: Some(contact.to_owned()),
    }))
}

// What MusicBrainz and LRCLIB send, as far as it is used.

#[derive(Deserialize)]
struct Credit {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Group {
    id: String,
    primary_type: Option<String>,
    #[serde(default)]
    secondary_types: Vec<String>,
    first_release_date: Option<String>,
}

impl Group {
    fn kind(&self) -> ReleaseKind {
        if self
            .secondary_types
            .iter()
            .any(|kind| kind == "Compilation")
        {
            return ReleaseKind::Compilation;
        }
        match self.primary_type.as_deref() {
            Some("EP") => ReleaseKind::Ep,
            Some("Single") => ReleaseKind::Single,
            _ => ReleaseKind::Album,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRelease {
    id: String,
    title: String,
    #[serde(default)]
    score: i64,
    #[serde(default)]
    artist_credit: Vec<Credit>,
    release_group: Option<Group>,
    date: Option<String>,
    country: Option<String>,
    #[serde(default)]
    track_count: i64,
    #[serde(default)]
    media: Vec<Medium>,
}

#[derive(Deserialize)]
struct Medium {
    #[serde(default)]
    position: i64,
    format: Option<String>,
    #[serde(default)]
    tracks: Vec<MbTrack>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbTrack {
    title: String,
    position: i64,
    length: Option<i64>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
}

#[derive(Deserialize)]
struct MbResults {
    releases: Vec<MbRelease>,
}

fn names(credits: Vec<Credit>) -> Vec<String> {
    credits.into_iter().map(|credit| credit.name).collect()
}

fn year(date: Option<&str>) -> Option<i64> {
    date?.get(..4)?.parse().ok()
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReleaseSearch {
    title: String,
    #[serde(default)]
    artist: String,
    /// Number of songs; matching albums come first
    tracks: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct FoundRelease {
    /// MusicBrainz ID
    id: String,
    title: String,
    artists: Vec<String>,
    kind: ReleaseKind,
    /// Of this edition; may be only a year
    date: Option<String>,
    country: Option<String>,
    /// Such as `CD`
    format: Option<String>,
    track_count: i64,
}

/// A field of a MusicBrainz query; without operators, which are words to people.
fn field(name: &str, text: &str) -> Option<String> {
    let words: String = text
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words: Vec<_> = words.split_whitespace().take(20).collect();
    (!words.is_empty()).then(|| format!("{name}:({})", words.join(" ").to_lowercase()))
}

/// Find an album on MusicBrainz
#[utoipa::path(
    get, path = "/lookup/releases", operation_id = "lookupReleases", tag = "lookup",
    security(("bearer" = [])),
    params(ReleaseSearch),
    responses(
        (status = 200, body = Vec<FoundRelease>, description = "Best matches first"),
        (status = "default", body = ErrorBody, description = "Off, busy or not allowed"),
    )
)]
pub async fn find_releases(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(input): Query<ReleaseSearch>,
) -> Reply<Vec<FoundRelease>> {
    let contact = contact(&state, &user).await?;
    let fields = [
        field("release", &input.title),
        field("artist", &input.artist),
    ];
    let query = fields
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" AND ");
    if query.is_empty() {
        return Err(ApiError::invalid("Enter a title or an artist."));
    }
    let lookup = &state.lookup;
    let params = [("query", query.as_str()), ("fmt", "json"), ("limit", "25")];
    let url = lookup.musicbrainz.url(&["release", ""], &params);
    let found: Option<MbResults> = lookup.json(&lookup.musicbrainz, url, &contact).await?;
    let mut releases = found.map_or(vec![], |found| found.releases);
    releases.sort_by_key(|release| {
        let other_length = input.tracks.is_some_and(|n| n != release.track_count);
        (-release.score / 10, other_length)
    });
    let found = releases.into_iter().map(|release| FoundRelease {
        kind: release
            .release_group
            .as_ref()
            .map_or(ReleaseKind::Album, Group::kind),
        format: release.media.into_iter().find_map(|medium| medium.format),
        id: release.id,
        title: release.title,
        artists: names(release.artist_credit),
        date: release.date.filter(|date| !date.is_empty()),
        country: release.country,
        track_count: release.track_count,
    });
    Ok(Json(found.collect()))
}

#[derive(Serialize, ToSchema)]
pub struct FoundTrack {
    disc: i64,
    number: i64,
    title: String,
    artists: Vec<String>,
    duration_ms: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct FoundReleaseDetails {
    id: String,
    title: String,
    artists: Vec<String>,
    kind: ReleaseKind,
    /// When the album first came out, not this edition
    year: Option<i64>,
    tracks: Vec<FoundTrack>,
}

async fn load(state: &AppState, id: Uuid, contact: &str) -> Result<MbRelease, ApiError> {
    let lookup = &state.lookup;
    let params = [
        ("inc", "artist-credits recordings release-groups"),
        ("fmt", "json"),
    ];
    let url = lookup
        .musicbrainz
        .url(&["release", &id.to_string()], &params);
    let found = lookup.json(&lookup.musicbrainz, url, contact).await?;
    found.ok_or(ApiError::NotFound)
}

/// Get an album's details from MusicBrainz
#[utoipa::path(
    get, path = "/lookup/releases/{id}", operation_id = "lookupRelease", tag = "lookup",
    security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "MusicBrainz ID")),
    responses(
        (status = 200, body = FoundReleaseDetails, description = "The album"),
        (status = "default", body = ErrorBody, description = "Off, busy, unknown or not allowed"),
    )
)]
pub async fn get_found_release(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> Reply<FoundReleaseDetails> {
    let contact = contact(&state, &user).await?;
    let release = load(&state, id, &contact).await?;
    let group = release.release_group.as_ref();
    let first = group.and_then(|group| group.first_release_date.as_deref());
    let tracks = release.media.into_iter().flat_map(|medium| {
        medium.tracks.into_iter().map(move |track| FoundTrack {
            disc: medium.position.max(1),
            number: track.position,
            title: track.title,
            artists: names(track.artist_credit),
            duration_ms: track.length,
        })
    });
    Ok(Json(FoundReleaseDetails {
        kind: group.map_or(ReleaseKind::Album, Group::kind),
        year: year(first).or_else(|| year(release.date.as_deref())),
        tracks: tracks.collect(),
        id: release.id,
        title: release.title,
        artists: names(release.artist_credit),
    }))
}

/// Store an album's cover from the Cover Art Archive
#[utoipa::path(
    post, path = "/lookup/releases/{id}/cover", operation_id = "lookupCover", tag = "lookup",
    security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "MusicBrainz ID")),
    responses(
        (status = 200, body = NewImage, description = "Stored like an uploaded cover"),
        (status = "default", body = ErrorBody, description = "Off, busy, no cover or not allowed"),
    )
)]
pub async fn find_cover(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> Reply<NewImage> {
    let contact = contact(&state, &user).await?;
    // Several requests must not take longer than one may.
    match tokio::time::timeout(PATIENCE, load_cover(&state, id, &contact)).await {
        Ok(cover) => Ok(Json(cover?)),
        Err(_) => Err(ApiError::LookupFailed(
            "The cover took too long to load. Try again in a moment.".into(),
        )),
    }
}

async fn load_cover(state: &AppState, id: Uuid, contact: &str) -> Result<NewImage, ApiError> {
    let release = load(state, id, contact).await?;
    let service = &state.lookup.cover_art;
    let mut places = vec![["release", &release.id, "front-1200"]];
    places.push(["release", &release.id, "front-500"]);
    // Often only another edition has a picture.
    if let Some(group) = &release.release_group {
        places.push(["release-group", &group.id, "front-1200"]);
        places.push(["release-group", &group.id, "front-500"]);
    }
    for place in places {
        let url = service.url(&place, &[]);
        let found = state.lookup.bytes(service, url, contact).await?;
        // The larger size can be too large, in which case the smaller one will do.
        if let Some(bytes) = found.filter(|bytes| bytes.len() <= 2 << 20) {
            return save_image(state, &bytes.into()).await;
        }
    }
    Err(ApiError::NotFound)
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LyricsSearch {
    title: String,
    artist: String,
    duration_ms: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcRecord {
    track_name: String,
    artist_name: String,
    album_name: Option<String>,
    #[serde(default)]
    duration: f64,
    plain_lyrics: Option<String>,
    synced_lyrics: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct FoundLyrics {
    title: String,
    artist: String,
    album: Option<String>,
    duration_ms: i64,
    /// Whether each line has a time
    synced: bool,
    /// Whether the song is as long as yours, give or take 3 seconds
    same_length: bool,
    text: String,
}

/// Find lyrics on LRCLIB
#[utoipa::path(
    get, path = "/lookup/lyrics", operation_id = "lookupLyrics", tag = "lookup",
    security(("bearer" = [])),
    params(LyricsSearch),
    responses(
        (status = 200, body = Vec<FoundLyrics>, description = "Best matches first"),
        (status = "default", body = ErrorBody, description = "Off, busy or not allowed"),
    )
)]
pub async fn find_lyrics(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(input): Query<LyricsSearch>,
) -> Reply<Vec<FoundLyrics>> {
    let contact = contact(&state, &user).await?;
    let service = &state.lookup.lrclib;
    let mut params = vec![("track_name", input.title.as_str())];
    if !input.artist.is_empty() {
        params.push(("artist_name", &input.artist));
    }
    let url = service.url(&["search"], &params);
    let found: Option<Vec<LrcRecord>> = state.lookup.json(service, url, &contact).await?;
    let filled = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    let mut lyrics: Vec<_> = found
        .unwrap_or_default()
        .into_iter()
        .filter_map(|record| {
            let synced = filled(record.synced_lyrics);
            let duration_ms = (record.duration * 1000.0) as i64;
            Some(FoundLyrics {
                title: record.track_name,
                artist: record.artist_name,
                album: record.album_name,
                duration_ms,
                synced: synced.is_some(),
                same_length: input
                    .duration_ms
                    .is_some_and(|wanted| (wanted - duration_ms).abs() <= 3000),
                text: synced.or(filled(record.plain_lyrics))?,
            })
        })
        .collect();
    lyrics.sort_by_key(|found| (!found.same_length, !found.synced));
    lyrics.truncate(10);
    Ok(Json(lyrics))
}
