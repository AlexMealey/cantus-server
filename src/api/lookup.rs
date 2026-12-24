use std::collections::HashSet;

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
    tags::NewTag,
};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::tags::{self, TagKind},
    lookup::PATIENCE,
};

type Reply<T> = Result<Json<T>, ApiError>;

const CONTACT: &str = "lookup_contact";

const LASTFM_KEY: &str = "lastfm_key";

async fn saved_contact(state: &AppState) -> sqlx::Result<Option<String>> {
    setting(state, CONTACT).await
}

async fn setting(state: &AppState, key: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(&state.db)
        .await
}

/// Checks the permission and returns whom the services can contact.
pub async fn contact(state: &AppState, user: &CurrentUser) -> Result<String, ApiError> {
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
    user.require_admin()?;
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
    user.require_admin()?;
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
    artist: Option<Tagged>,
}

/// Anything on MusicBrainz that people have given genres
#[derive(Deserialize)]
struct Tagged {
    #[serde(default)]
    genres: Vec<Counted>,
}

/// A genre of MusicBrainz or a tag of Last.fm, with how many people agree
#[derive(Clone, Deserialize)]
struct Counted {
    name: String,
    #[serde(default)]
    count: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Group {
    id: String,
    primary_type: Option<String>,
    #[serde(default)]
    secondary_types: Vec<String>,
    first_release_date: Option<String>,
    #[serde(default)]
    genres: Vec<Counted>,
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
    #[serde(default)]
    genres: Vec<Counted>,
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
    /// Genres of the album, or of its artists if it has none
    tags: Vec<FoundTag>,
}

async fn load(state: &AppState, id: Uuid, contact: &str) -> Result<MbRelease, ApiError> {
    let lookup = &state.lookup;
    let params = [
        ("inc", "artist-credits recordings release-groups genres"),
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
    let tags = genres(&release);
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
        tags,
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

#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct FoundTag {
    name: String,
    kind: TagKind,
    /// `musicbrainz` or `lastfm`
    source: &'static str,
}

impl From<FoundTag> for NewTag {
    fn from(FoundTag { name, kind, .. }: FoundTag) -> Self {
        Self { name, kind }
    }
}

/// The most agreed genres of an album.
fn genres(release: &MbRelease) -> Vec<FoundTag> {
    let mut found = release.genres.clone();
    if let Some(group) = &release.release_group {
        found.extend(group.genres.iter().cloned());
    }
    if found.is_empty() && release.artist_credit.len() <= 3 {
        let artists = release.artist_credit.iter();
        let artists = artists.filter_map(|credit| credit.artist.as_ref());
        found.extend(artists.flat_map(|artist| artist.genres.iter().cloned()));
    }
    found.sort_by_key(|genre| -genre.count);
    let mut seen = HashSet::new();
    found.retain(|genre| genre.count > 0 && seen.insert(tags::key(&genre.name)));
    let found = found.into_iter().take(5).map(|genre| FoundTag {
        name: genre.name,
        kind: TagKind::Genre,
        source: "musicbrainz",
    });
    found.collect()
}

/// Only words and numbers, so that punctuation does not matter
fn plain(text: &str) -> String {
    let text: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect();
    tags::key(&text)
}

/// Genres of an album that MusicBrainz knows for certain, or nothing.
pub async fn album_genres(
    state: &AppState,
    title: &str,
    artist: &str,
    songs: i64,
    contact: &str,
) -> Result<Vec<FoundTag>, ApiError> {
    let fields = [field("release", title), field("artist", artist)];
    let [Some(title_field), Some(artist_field)] = fields else {
        return Ok(vec![]);
    };
    let query = format!("{title_field} AND {artist_field}");
    let lookup = &state.lookup;
    let params = [("query", query.as_str()), ("fmt", "json"), ("limit", "25")];
    let url = lookup.musicbrainz.url(&["release", ""], &params);
    let found: Option<MbResults> = lookup.json(&lookup.musicbrainz, url, contact).await?;
    let sure = found
        .into_iter()
        .flat_map(|found| found.releases)
        .find(|release| {
            release.track_count == songs
                && plain(&release.title) == plain(title)
                && release
                    .artist_credit
                    .iter()
                    .any(|credit| plain(&credit.name) == plain(artist))
        });
    let Some(id) = sure.and_then(|release| release.id.parse().ok()) else {
        return Ok(vec![]);
    };
    match load(state, id, contact).await {
        Ok(release) => Ok(genres(&release)),
        Err(ApiError::NotFound) => Ok(vec![]),
        Err(error) => Err(error),
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TagQuery {
    artist: String,
    album: Option<String>,
    /// Number of songs on the album
    tracks: Option<i64>,
    /// For tags of one song
    title: Option<String>,
}

#[derive(Deserialize)]
struct TopTags {
    toptags: Option<TopTagList>,
}

#[derive(Deserialize)]
struct TopTagList {
    #[serde(default)]
    tag: Vec<Counted>,
}

/// Asks Last.fm. Replies are only shown, or kept in memory for a day.
async fn lastfm<T: serde::de::DeserializeOwned>(
    state: &AppState,
    key: &str,
    contact: &str,
    params: &[(&str, &str)],
) -> Result<Option<T>, ApiError> {
    let service = &state.lookup.lastfm;
    let common = [("api_key", key), ("format", "json"), ("autocorrect", "1")];
    let url = service.url(&[""], &[params, &common].concat());
    state.lookup.json(service, url, contact).await
}

async fn lastfm_tags(
    state: &AppState,
    contact: &str,
    query: &TagQuery,
) -> Result<Vec<FoundTag>, ApiError> {
    let Some(key) = setting(state, LASTFM_KEY).await? else {
        return Ok(vec![]);
    };
    let mut found: Vec<Counted> = vec![];
    let mut add = |reply: Option<TopTags>| {
        let tags = reply.and_then(|reply| reply.toptags);
        found.extend(tags.into_iter().flat_map(|tags| tags.tag));
    };
    if let Some(title) = &query.title {
        let params = [
            ("method", "track.gettoptags"),
            ("artist", query.artist.as_str()),
            ("track", title),
        ];
        add(lastfm(state, &key, contact, &params).await?);
    } else if let Some(album) = &query.album {
        let params = [
            ("method", "album.gettoptags"),
            ("artist", query.artist.as_str()),
            ("album", album),
        ];
        add(lastfm(state, &key, contact, &params).await?);
    }
    let params = [
        ("method", "artist.gettoptags"),
        ("artist", query.artist.as_str()),
    ];
    add(lastfm(state, &key, contact, &params).await?);
    // Counts go up to 100 for the most common tag.
    let mut seen = HashSet::from([tags::key(&query.artist)]);
    let artists = seen.clone();
    let found = found.into_iter().filter_map(|tag| {
        let kind = tags::sort(&tag.name, &artists)?;
        (tag.count >= 10 && seen.insert(tags::key(&tag.name))).then_some(FoundTag {
            name: tag.name,
            kind,
            source: "lastfm",
        })
    });
    Ok(found.take(12).collect())
}

/// Find tags for an album or a song
#[utoipa::path(
    get, path = "/lookup/tags", operation_id = "lookupTags", tag = "lookup",
    security(("bearer" = [])),
    params(TagQuery),
    responses(
        (status = 200, body = Vec<FoundTag>, description = "Suggestions from MusicBrainz, and from Last.fm if there is a key"),
        (status = "default", body = ErrorBody, description = "Off, busy or not allowed"),
    )
)]
pub async fn find_tags(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<TagQuery>,
) -> Reply<Vec<FoundTag>> {
    let contact = contact(&state, &user).await?;
    let genres = async {
        match (&query.album, query.tracks) {
            (Some(album), Some(songs)) => {
                album_genres(&state, album, &query.artist, songs, &contact).await
            }
            _ => Ok(vec![]),
        }
    };
    let (genres, tags) = tokio::join!(genres, lastfm_tags(&state, &contact, &query));
    // One service is better than none.
    let mut found = match (genres, tags) {
        (Ok(genres), Ok(tags)) => [genres, tags].concat(),
        (Ok(found), Err(_)) | (Err(_), Ok(found)) if !found.is_empty() => found,
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    let genres: HashSet<String> = sqlx::query_scalar("SELECT key FROM tags WHERE kind = 'genre'")
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .collect();
    let mut seen = HashSet::new();
    found.retain(|tag| seen.insert(tags::key(&tag.name)));
    for tag in &mut found {
        if genres.contains(&tags::key(&tag.name)) {
            tag.kind = TagKind::Genre;
        }
    }
    Ok(Json(found))
}

#[derive(Serialize, ToSchema)]
pub struct LastfmStatus {
    /// Whether there is a key. It is never shown again.
    enabled: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct LastfmKey {
    /// Empty removes it
    key: String,
}

/// Ask whether Last.fm is set up
#[utoipa::path(
    get, path = "/settings/lastfm", operation_id = "getLastfmStatus", tag = "lookup",
    security(("bearer" = [])),
    responses(
        (status = 200, body = LastfmStatus, description = "Status"),
        (status = 403, body = ErrorBody, description = "Only for administrators"),
    )
)]
pub async fn get_lastfm(State(state): State<AppState>, user: CurrentUser) -> Reply<LastfmStatus> {
    user.require_admin()?;
    let enabled = setting(&state, LASTFM_KEY).await?.is_some();
    Ok(Json(LastfmStatus { enabled }))
}

/// Set the API key for Last.fm
#[utoipa::path(
    put, path = "/settings/lastfm", operation_id = "setLastfmKey", tag = "lookup",
    security(("bearer" = [])),
    request_body = LastfmKey,
    responses(
        (status = 200, body = LastfmStatus, description = "Saved"),
        (status = "4XX", body = ErrorBody, description = "Not a key, or not an administrator"),
    )
)]
pub async fn set_lastfm(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<LastfmKey>,
) -> Reply<LastfmStatus> {
    user.require_admin()?;
    let key = input.key.trim();
    if key.is_empty() {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(LASTFM_KEY)
            .execute(&state.db)
            .await?;
        return Ok(Json(LastfmStatus { enabled: false }));
    }
    if key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ApiError::invalid(
            "A Last.fm API key has 32 letters and digits.",
        ));
    }
    sqlx::query(
        "INSERT INTO settings VALUES (?, ?) ON CONFLICT DO UPDATE SET value = excluded.value",
    )
    .bind(LASTFM_KEY)
    .bind(key)
    .execute(&state.db)
    .await?;
    Ok(Json(LastfmStatus { enabled: true }))
}

#[derive(Deserialize)]
struct SimilarReply {
    similarartists: Option<SimilarList>,
}

#[derive(Deserialize)]
struct SimilarList {
    #[serde(default)]
    artist: Vec<Similar>,
}

#[derive(Deserialize)]
struct Similar {
    name: String,
    /// From 0 to 1, sent as text
    #[serde(rename = "match")]
    alike: serde_json::Value,
}

/// Artists like this one, by their key in the library. Nothing if Last.fm is off or does not answer.
pub async fn similar_artists(state: &AppState, artist: &str) -> Vec<(String, f64)> {
    let ask = async {
        let (Some(contact), Some(key)) = (
            saved_contact(state).await?,
            setting(state, LASTFM_KEY).await?,
        ) else {
            return Ok(None);
        };
        let params = [
            ("method", "artist.getsimilar"),
            ("artist", artist),
            ("limit", "100"),
        ];
        lastfm::<SimilarReply>(state, &key, &contact, &params).await
    };
    let found = ask.await.unwrap_or_else(|error| {
        tracing::debug!(%error, "no similar artists");
        None
    });
    let found = found.and_then(|reply| reply.similarartists);
    let found = found.into_iter().flat_map(|list| list.artist);
    let found = found.filter_map(|Similar { name, alike }| {
        let alike = alike
            .as_f64()
            .or_else(|| alike.as_str()?.trim().parse().ok())?;
        let key = name.split_whitespace().collect::<Vec<_>>().join(" ");
        Some((key.to_lowercase(), alike.clamp(0.0, 1.0)))
    });
    found.collect()
}
