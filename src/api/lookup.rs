use std::collections::HashSet;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    AppState,
    extract::{Body, Query},
    library::{NewImage, ReleaseKind, image_format, save_image},
    tags::NewTag,
};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{
        names::{plain, similar},
        tags::{self, TagKind},
    },
    lookup::PATIENCE,
};

type Reply<T> = Result<Json<T>, ApiError>;

const CONTACT: &str = "lookup_contact";

const LASTFM_KEY: &str = "lastfm_key";

pub async fn saved_contact(state: &AppState) -> sqlx::Result<Option<String>> {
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

#[derive(Serialize, Deserialize)]
struct Credit {
    name: String,
    /// What stands between this name and the next
    #[serde(default)]
    joinphrase: String,
    artist: Option<Tagged>,
}

/// Anything on MusicBrainz that people have given genres
#[derive(Serialize, Deserialize)]
struct Tagged {
    #[serde(default)]
    genres: Vec<Counted>,
}

/// A genre of MusicBrainz or a tag of Last.fm, with how many people agree
#[derive(Clone, Serialize, Deserialize)]
struct Counted {
    name: String,
    #[serde(default)]
    count: i64,
}

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
struct Medium {
    #[serde(default)]
    position: i64,
    format: Option<String>,
    #[serde(default)]
    tracks: Vec<MbTrack>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbTrack {
    title: String,
    position: i64,
    length: Option<i64>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
}

#[derive(Serialize, Deserialize)]
struct MbResults {
    releases: Vec<MbRelease>,
}

fn names(credits: Vec<Credit>) -> Vec<String> {
    credits.into_iter().map(|credit| credit.name).collect()
}

/// Main artists, and guests after a "feat."
fn main_and_guests(credits: Vec<Credit>) -> (Vec<String>, Vec<String>) {
    let feat = |credit: &Credit| {
        let phrase = credit.joinphrase.to_lowercase();
        phrase.contains("feat") || phrase.contains("ft.")
    };
    let main = credits.iter().position(feat);
    let mut names = names(credits);
    let guests = main.map_or(vec![], |last| names.split_off(last + 1));
    (names, guests)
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
    /// Artists that the song only features
    guests: Vec<String>,
    duration_ms: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct FoundReleaseDetails {
    id: String,
    /// MusicBrainz ID of all editions together, to find a cover
    group_id: Option<Uuid>,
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
    Ok(Json(describe(load(&state, id, &contact).await?)))
}

fn describe(release: MbRelease) -> FoundReleaseDetails {
    let tags = genres(&release);
    let group = release.release_group.as_ref();
    let first = group.and_then(|group| group.first_release_date.as_deref());
    let tracks = release.media.into_iter().flat_map(|medium| {
        medium.tracks.into_iter().map(move |track| {
            let (artists, guests) = main_and_guests(track.artist_credit);
            FoundTrack {
                disc: medium.position.max(1),
                number: track.position,
                title: track.title,
                artists,
                guests,
                duration_ms: track.length,
            }
        })
    });
    FoundReleaseDetails {
        group_id: group.and_then(|group| group.id.parse().ok()),
        kind: group.map_or(ReleaseKind::Album, Group::kind),
        year: year(first).or_else(|| year(release.date.as_deref())),
        tracks: tracks.collect(),
        tags,
        id: release.id,
        title: release.title,
        artists: main_and_guests(release.artist_credit).0,
    }
}

#[derive(Deserialize, ToSchema)]
pub struct MyRelease {
    title: String,
    /// The first one
    artist: String,
    /// The length of each song in playing order, as far as it is known
    #[schema(max_items = 1000)]
    durations_ms: Vec<Option<i64>>,
}

#[derive(Serialize, ToSchema)]
pub struct ReleaseMatch {
    /// Whether it is certainly the same album
    confident: bool,
    /// Nothing if no album is close enough
    release: Option<FoundReleaseDetails>,
}

/// In milliseconds. More is another version of a song.
const SAME_LENGTH: i64 = 3000;

fn same_length(mine: Option<i64>, found: Option<i64>) -> bool {
    match (mine, found) {
        (Some(mine), Some(found)) => (mine - found).abs() <= SAME_LENGTH,
        _ => true,
    }
}

/// Whether these are the title and one of the artists, and whether they are at least similar
fn compare((title, artist): (&str, &str), (found, credits): (&str, &[Credit])) -> (bool, bool) {
    let (title, artist, found) = (plain(title), plain(artist), plain(found));
    if title.is_empty() || artist.is_empty() {
        return (false, false);
    }
    let same = title == found && credits.iter().any(|c| plain(&c.name) == artist);
    let alike =
        similar(&title, &found) && credits.iter().any(|c| similar(&plain(&c.name), &artist));
    (same, same || alike)
}

/// The best album with this many songs, and whether its title and artist are the same.
async fn best_release(
    state: &AppState,
    title: &str,
    artist: &str,
    songs: i64,
    contact: &str,
) -> Result<Option<(MbRelease, bool)>, ApiError> {
    let fields = [field("release", title), field("artist", artist)];
    let [Some(title_field), Some(artist_field)] = fields else {
        return Ok(None);
    };
    let query = format!("{title_field} AND {artist_field}");
    let lookup = &state.lookup;
    let params = [("query", query.as_str()), ("fmt", "json"), ("limit", "25")];
    let url = lookup.musicbrainz.url(&["release", ""], &params);
    let found: Option<MbResults> = lookup.json(&lookup.musicbrainz, url, contact).await?;
    let mut best = None;
    for release in found.into_iter().flat_map(|found| found.releases) {
        let (same, alike) = compare((title, artist), (&release.title, &release.artist_credit));
        if release.track_count != songs {
            continue;
        }
        if same {
            best = Some((release, true));
            break;
        }
        if alike && release.score >= 90 && best.is_none() {
            best = Some((release, false));
        }
    }
    let Some((id, same)) = best.and_then(|(found, same)| Some((found.id.parse().ok()?, same)))
    else {
        return Ok(None);
    };
    match load(state, id, contact).await {
        Ok(release) => Ok(Some((release, same))),
        Err(ApiError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Find the album on MusicBrainz that someone is adding
#[utoipa::path(
    post, path = "/lookup/match-release", operation_id = "matchRelease", tag = "lookup",
    security(("bearer" = [])),
    request_body = MyRelease,
    responses(
        (status = 200, body = ReleaseMatch, description = "The same or a similar album, if there is one"),
        (status = "default", body = ErrorBody, description = "Off, busy or not allowed"),
    )
)]
pub async fn match_release(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(mine): Body<MyRelease>,
) -> Reply<ReleaseMatch> {
    let contact = contact(&state, &user).await?;
    let songs = mine.durations_ms.len() as i64;
    let found = best_release(&state, &mine.title, &mine.artist, songs, &contact).await?;
    let Some((release, same)) = found else {
        return Ok(Json(ReleaseMatch {
            confident: false,
            release: None,
        }));
    };
    let release = describe(release);
    let mut lengths = mine.durations_ms.iter().zip(&release.tracks);
    let confident = same
        && release.tracks.len() == mine.durations_ms.len()
        && lengths.all(|(mine, found)| same_length(*mine, found.duration_ms));
    Ok(Json(ReleaseMatch {
        confident,
        release: Some(release),
    }))
}

#[derive(Serialize, Deserialize)]
struct MbRecordings {
    recordings: Vec<MbRecording>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRecording {
    title: String,
    #[serde(default)]
    score: i64,
    length: Option<i64>,
    first_release_date: Option<String>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
    #[serde(default)]
    releases: Vec<MbAppearance>,
}

/// An album with the place of one song on it
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbAppearance {
    id: String,
    title: String,
    /// Missing if it is the same as the song's
    artist_credit: Option<Vec<Credit>>,
    release_group: Option<Group>,
    #[serde(default)]
    media: Vec<MbPlace>,
}

#[derive(Serialize, Deserialize)]
struct MbPlace {
    #[serde(default)]
    position: i64,
    #[serde(default)]
    track: Vec<MbNumber>,
}

#[derive(Serialize, Deserialize)]
struct MbNumber {
    /// Can be something like "A1"
    number: Option<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MySong {
    title: String,
    /// The first one
    artist: String,
    duration_ms: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct SongMatch {
    /// Whether it is certainly the same song
    confident: bool,
    /// Nothing if no song is close enough
    song: Option<FoundSong>,
}

#[derive(Serialize, ToSchema)]
pub struct FoundSong {
    title: String,
    artists: Vec<String>,
    /// Artists that the song only features
    guests: Vec<String>,
    /// When it first came out
    year: Option<i64>,
    /// An album or single with a cover for it, perhaps
    cover: Option<CoverSource>,
    /// Not for songs that only came out as a single
    album: Option<FoundPlace>,
}

#[derive(Serialize, ToSchema)]
pub struct CoverSource {
    id: String,
    group_id: Option<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct FoundPlace {
    id: String,
    title: String,
    artists: Vec<String>,
    kind: ReleaseKind,
    disc: i64,
    number: Option<i64>,
}

/// Albums of the artist come before compilations.
fn preference(place: &MbAppearance) -> i64 {
    let Some(group) = &place.release_group else {
        return 4;
    };
    match (group.kind(), group.secondary_types.is_empty()) {
        (ReleaseKind::Album, true) => 0,
        (ReleaseKind::Ep, true) => 1,
        (ReleaseKind::Single, _) => 2,
        _ => 3,
    }
}

/// Find a song on MusicBrainz that has no album
#[utoipa::path(
    get, path = "/lookup/match-song", operation_id = "matchSong", tag = "lookup",
    security(("bearer" = [])),
    params(MySong),
    responses(
        (status = 200, body = SongMatch, description = "The same or a similar song, if there is one"),
        (status = "default", body = ErrorBody, description = "Off, busy or not allowed"),
    )
)]
pub async fn match_song(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(mine): Query<MySong>,
) -> Reply<SongMatch> {
    let contact = contact(&state, &user).await?;
    let nothing = SongMatch {
        confident: false,
        song: None,
    };
    let fields = [
        field("recording", &mine.title),
        field("artist", &mine.artist),
    ];
    let [Some(title), Some(artist)] = fields else {
        return Ok(Json(nothing));
    };
    let query = format!("{title} AND {artist}");
    let params = [("query", query.as_str()), ("fmt", "json"), ("limit", "25")];
    let lookup = &state.lookup;
    let url = lookup.musicbrainz.url(&["recording", ""], &params);
    let found: Option<MbRecordings> = lookup.json(&lookup.musicbrainz, url, &contact).await?;
    let mut candidates: Vec<_> = found
        .into_iter()
        .flat_map(|found| found.recordings)
        .filter_map(|song| {
            let credits = &song.artist_credit;
            let (same, alike) = compare((&mine.title, &mine.artist), (&song.title, credits));
            let length = same_length(mine.duration_ms, song.length);
            (same || alike && length && song.score >= 90).then_some((same && length, song))
        })
        .collect();
    candidates.sort_by_key(|(sure, _)| !sure);
    let Some((confident, mut song)) = candidates.into_iter().next() else {
        return Ok(Json(nothing));
    };
    song.releases.sort_by_key(preference);
    let cover = song.releases.first().map(|place| CoverSource {
        id: place.id.clone(),
        group_id: place
            .release_group
            .as_ref()
            .and_then(|group| group.id.parse().ok()),
    });
    let (artists, guests) = main_and_guests(song.artist_credit);
    let place = song.releases.into_iter().next();
    let album = place.filter(|place| preference(place) < 2).map(|place| {
        let medium = place.media.first();
        let number = medium.and_then(|medium| medium.track.first()?.number.as_ref()?.parse().ok());
        FoundPlace {
            kind: place
                .release_group
                .as_ref()
                .map_or(ReleaseKind::Album, Group::kind),
            disc: medium.map_or(1, |medium| medium.position.max(1)),
            number,
            artists: match place.artist_credit {
                Some(credits) => main_and_guests(credits).0,
                None => artists.clone(),
            },
            id: place.id,
            title: place.title,
        }
    });
    Ok(Json(SongMatch {
        confident,
        song: Some(FoundSong {
            title: song.title,
            artists,
            guests,
            year: year(song.first_release_date.as_deref()),
            cover,
            album,
        }),
    }))
}

/// Whom MusicBrainz credits for songs with a title like this, one list for each song
pub async fn credited_artists(
    state: &AppState,
    title: &str,
    artists: &str,
    contact: &str,
) -> Result<Vec<Vec<String>>, ApiError> {
    let fields = [field("recording", title), field("artist", artists)];
    let [Some(title_field), Some(artist_field)] = fields else {
        return Ok(vec![]);
    };
    let query = format!("{title_field} AND {artist_field}");
    let params = [("query", query.as_str()), ("fmt", "json"), ("limit", "25")];
    let lookup = &state.lookup;
    let url = lookup.musicbrainz.url(&["recording", ""], &params);
    let found: Option<MbRecordings> = lookup.json(&lookup.musicbrainz, url, contact).await?;
    let songs = found.into_iter().flat_map(|found| found.recordings);
    let title = plain(title);
    let songs = songs.filter(|song| similar(&title, &plain(&song.title)));
    Ok(songs.map(|song| names(song.artist_credit)).collect())
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CoverQuery {
    /// MusicBrainz ID of all editions together. Saves a request if it is known.
    group: Option<Uuid>,
}

/// Where to look for a cover, best first
async fn cover_places(
    state: &AppState,
    id: Uuid,
    group: Option<Uuid>,
    contact: &str,
) -> Result<Vec<[String; 2]>, ApiError> {
    let group = match group {
        Some(group) => Some(group.to_string()),
        None => load(state, id, contact)
            .await?
            .release_group
            .map(|group| group.id),
    };
    let mut places = vec![["release".into(), id.to_string()]];
    // Often only another edition has a picture.
    places.extend(group.map(|group| ["release-group".into(), group]));
    Ok(places)
}

/// Several requests must not take longer than one may.
async fn patiently<T>(work: impl Future<Output = Result<T, ApiError>>) -> Result<T, ApiError> {
    match tokio::time::timeout(PATIENCE, work).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::LookupFailed(
            "The cover took too long to load. Try again in a moment.".into(),
        )),
    }
}

/// See an album's cover from the Cover Art Archive before using it
#[utoipa::path(
    get, path = "/lookup/releases/{id}/cover", operation_id = "previewCover", tag = "lookup",
    security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "MusicBrainz ID"), CoverQuery),
    responses(
        (status = 200, body = Vec<u8>, content_type = "image/*", description = "At most 250 pixels wide"),
        (status = "default", body = ErrorBody, description = "Off, busy, no cover or not allowed"),
    )
)]
pub async fn preview_cover(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Query(query): Query<CoverQuery>,
) -> Result<Response, ApiError> {
    let contact = contact(&state, &user).await?;
    let service = &state.lookup.cover_art;
    let picture = patiently(async {
        for [kind, id] in cover_places(&state, id, query.group, &contact).await? {
            let url = service.url(&[&kind, &id, "front-250"], &[]);
            if let Some(found) = state.lookup.small_file(service, url, &contact).await? {
                return Ok(Bytes::from(found));
            }
        }
        Err(ApiError::NotFound)
    });
    let picture = picture.await?;
    let format = image_format(&picture).ok_or(ApiError::NotFound)?;
    let headers = [
        (header::CONTENT_TYPE, format!("image/{format}")),
        (header::CACHE_CONTROL, "private, max-age=86400".into()),
    ];
    Ok((headers, picture).into_response())
}

/// Store an album's cover from the Cover Art Archive
#[utoipa::path(
    post, path = "/lookup/releases/{id}/cover", operation_id = "lookupCover", tag = "lookup",
    security(("bearer" = [])),
    params(("id" = Uuid, Path, description = "MusicBrainz ID"), CoverQuery),
    responses(
        (status = 200, body = NewImage, description = "Stored like an uploaded cover"),
        (status = "default", body = ErrorBody, description = "Off, busy, no cover or not allowed"),
    )
)]
pub async fn find_cover(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Query(query): Query<CoverQuery>,
) -> Reply<NewImage> {
    let contact = contact(&state, &user).await?;
    let cover = patiently(load_cover(&state, id, query.group, &contact)).await?;
    Ok(Json(cover))
}

async fn load_cover(
    state: &AppState,
    id: Uuid,
    group: Option<Uuid>,
    contact: &str,
) -> Result<NewImage, ApiError> {
    let service = &state.lookup.cover_art;
    for [kind, id] in cover_places(state, id, group, contact).await? {
        // The next size is 1200 pixels, which takes several times the space.
        let url = service.url(&[&kind, &id, "front-500"], &[]);
        let found = state.lookup.file(service, url, contact).await?;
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

#[derive(Serialize, Deserialize)]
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

/// Lyrics of exactly this song, with times if there are any. Asks once.
pub async fn exact_lyrics(
    state: &AppState,
    title: &str,
    artist: &str,
    duration_ms: i64,
    contact: &str,
) -> Result<Option<String>, ApiError> {
    let service = &state.lookup.lrclib;
    // Compared with a tolerance of two seconds
    let seconds = (duration_ms as f64 / 1000.0).round() as i64;
    if title.is_empty() || artist.is_empty() || !(1..=3600).contains(&seconds) {
        return Ok(None);
    }
    let params = [
        ("track_name", title),
        ("artist_name", artist),
        ("duration", &seconds.to_string()),
    ];
    let url = service.url(&["get"], &params);
    let found: Option<LrcRecord> = state.lookup.json(service, url, contact).await?;
    let filled = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    Ok(found.and_then(|found| filled(found.synced_lyrics).or(filled(found.plain_lyrics))))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExactSong {
    title: String,
    artist: String,
    duration_ms: i64,
}

#[derive(Serialize, ToSchema)]
pub struct ExactLyrics {
    /// Nothing if LRCLIB has none for a song of this length
    text: Option<String>,
}

/// Find the lyrics of exactly this song on LRCLIB
#[utoipa::path(
    get, path = "/lookup/lyrics/exact", operation_id = "lookupExactLyrics", tag = "lookup",
    security(("bearer" = [])),
    params(ExactSong),
    responses(
        (status = 200, body = ExactLyrics, description = "With times if possible"),
        (status = "default", body = ErrorBody, description = "Off, busy or not allowed"),
    )
)]
pub async fn find_exact_lyrics(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(song): Query<ExactSong>,
) -> Reply<ExactLyrics> {
    let contact = contact(&state, &user).await?;
    let ExactSong {
        title,
        artist,
        duration_ms,
    } = song;
    let text = exact_lyrics(&state, &title, &artist, duration_ms, &contact).await?;
    Ok(Json(ExactLyrics { text }))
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

/// Genres of an album that MusicBrainz knows for certain, or nothing.
pub async fn album_genres(
    state: &AppState,
    title: &str,
    artist: &str,
    songs: i64,
    contact: &str,
) -> Result<Vec<FoundTag>, ApiError> {
    let found = best_release(state, title, artist, songs, contact).await?;
    let sure = found.filter(|(_, same)| *same);
    Ok(sure.map_or(vec![], |(release, _)| genres(&release)))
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

#[derive(Serialize, Deserialize)]
struct TopTags {
    toptags: Option<TopTagList>,
}

#[derive(Serialize, Deserialize)]
struct TopTagList {
    #[serde(default)]
    tag: Vec<Counted>,
}

/// Asks Last.fm. Replies are only shown, or kept in memory for a day.
async fn lastfm<T: Serialize + serde::de::DeserializeOwned>(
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

#[derive(Serialize, Deserialize)]
struct SimilarReply {
    similarartists: Option<SimilarList>,
}

#[derive(Serialize, Deserialize)]
struct SimilarList {
    #[serde(default)]
    artist: Vec<Similar>,
}

#[derive(Serialize, Deserialize)]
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
