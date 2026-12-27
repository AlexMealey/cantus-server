use std::{collections::HashSet, path::Path as FilePath};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, types::Json as SqlJson};
use tokio::fs;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    AppState,
    extract::{Body, Query, RawImage},
    known::may_replace,
    lookup, lyrics, songs,
    tags::{NewTag, TAGS, Tags, set_tags},
};
use crate::{
    auth::{now, permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{hex, history, search, small},
};

#[derive(Clone, Serialize, Deserialize, ToSchema, sqlx::FromRow)]
pub struct AudioInfo {
    /// Use at `/media/audio/{id}`. It changes at most once: when only the smaller
    /// copy is kept, that is there instead.
    id: String,
    /// `flac`, `mp3`, `m4a`, or `opus` if only the smaller copy was kept
    format: String,
    /// Bytes
    size: i64,
    pub(super) duration_ms: i64,
    /// Kilobits per second
    bitrate: i64,
    sample_rate: i64,
    channels: i64,
    bit_depth: Option<i64>,
    /// Bytes of the smaller copy at `/media/small/{id}`, once there is one
    small_size: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct ArtistRef {
    id: String,
    name: String,
    /// Whether a song only features this artist. Never set for albums.
    #[serde(default)]
    guest: bool,
}

/// The artists of `recordings.id`, main ones first.
macro_rules! song_artists {
    () => {
        "(SELECT json_group_array(json_object('id', id, 'name', name,
            'guest', json(iif(guest, 'true', 'false')))) FROM
            (SELECT artists.id, artists.name, guest FROM recording_credits
             JOIN artists ON artists.id = artist_id
             WHERE recording_id = recordings.id ORDER BY guest, position))"
    };
}
pub(super) use song_artists;

pub type Artists = SqlJson<Vec<ArtistRef>>;

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Existing {
    recording_id: String,
    title: String,
    #[schema(value_type = Vec<ArtistRef>)]
    artists: Artists,
    /// Titles of the albums it is on, if any
    #[schema(value_type = Vec<String>)]
    releases: SqlJson<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum ReleaseKind {
    Album,
    Ep,
    Single,
    Compilation,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Release {
    id: String,
    title: String,
    kind: ReleaseKind,
    year: Option<i64>,
    /// Whether it only holds a song without an album. Lists leave these out.
    loose: bool,
    #[schema(value_type = Vec<ArtistRef>)]
    artists: Artists,
    /// Use at `/media/images/{id}`
    cover_id: Option<String>,
    track_count: i64,
    duration_ms: i64,
    /// Account ID
    added_by: String,
    /// Unix time in seconds
    created_at: i64,
}

/// The columns of `Release`, for a query on `releases`.
pub const RELEASE: &str = "SELECT releases.*,
    (SELECT json_group_array(json_object('id', id, 'name', name)) FROM
        (SELECT artists.id, artists.name FROM release_credits
         JOIN artists ON artists.id = artist_id
         WHERE release_id = releases.id ORDER BY position)) AS artists,
    (SELECT count(*) FROM release_tracks WHERE release_id = releases.id) AS track_count,
    (SELECT coalesce(sum(duration_ms), 0) FROM release_tracks
        JOIN recordings ON recordings.id = recording_id
        JOIN audio_files ON audio_files.id = audio_file_id
        WHERE release_id = releases.id) AS duration_ms
    FROM releases";

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Track {
    id: String,
    /// The song itself, which can be on several albums
    recording_id: String,
    disc: i64,
    number: i64,
    title: String,
    #[schema(value_type = Vec<ArtistRef>)]
    artists: Artists,
    #[schema(value_type = AudioInfo)]
    audio: SqlJson<AudioInfo>,
    /// Account ID of whoever added the song
    added_by: String,
    #[schema(value_type = Vec<super::tags::Tag>)]
    tags: Tags,
}

#[derive(Serialize, ToSchema)]
pub struct ReleaseDetails {
    release: Release,
    /// In playing order
    tracks: Vec<Track>,
    /// Songs on it that sound like others and are waiting for a decision
    possible_duplicates: i64,
}

#[derive(Serialize, ToSchema)]
pub struct ReleasePage {
    items: Vec<Release>,
    total: i64,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Paging {
    /// 1 to 200, 100 if left out
    limit: Option<i64>,
    offset: Option<i64>,
}

impl Paging {
    /// Limit and offset
    pub fn values(&self) -> (i64, i64) {
        (
            self.limit.unwrap_or(100).clamp(1, 200),
            self.offset.unwrap_or(0).max(0),
        )
    }
}

pub async fn find_existing(
    db: &mut SqliteConnection,
    audio_file_id: &str,
) -> sqlx::Result<Option<Existing>> {
    sqlx::query_as(concat!(
        "SELECT recordings.id AS recording_id, title, ",
        song_artists!(),
        " AS artists,
            (SELECT json_group_array(title) FROM
                (SELECT DISTINCT releases.title FROM release_tracks
                 JOIN releases ON releases.id = release_id
                 WHERE recording_id = recordings.id AND NOT loose ORDER BY releases.title)) AS releases
         FROM recordings WHERE audio_file_id = ?"
    ))
    .bind(audio_file_id)
    .fetch_optional(db)
    .await
}

/// Moves a finished file into place. Both paths are in the data directory.
pub async fn store(from: &FilePath, to: &FilePath) -> Result<(), ApiError> {
    let failed = |error| ApiError::internal("cannot store file", error);
    let folder = to.parent().expect("stored files are in a folder");
    fs::create_dir_all(folder).await.map_err(failed)?;
    fs::rename(from, to).await.map_err(failed)?;
    // Makes the new name itself survive a power cut.
    let folder = fs::File::open(folder).await.map_err(failed)?;
    folder.sync_all().await.map_err(failed)
}

/// Store a cover image
///
/// Send JPEG, PNG or WebP of at most 2 MB; the server does not resize it.
#[utoipa::path(
    post, path = "/images", operation_id = "createImage", tag = "library",
    security(("bearer" = [])),
    request_body(content = Vec<u8>, content_type = "image/*"),
    responses(
        (status = 200, body = NewImage, description = "Stored; unused images are removed after a day"),
        (status = "4XX", body = ErrorBody, description = "Not an image, too large or not allowed"),
    )
)]
pub async fn create_image(
    State(state): State<AppState>,
    user: CurrentUser,
    RawImage(bytes): RawImage,
) -> Result<Json<NewImage>, ApiError> {
    user.require(Permission::Upload)?;
    Ok(Json(save_image(&state, &bytes).await?))
}

pub async fn save_image(state: &AppState, bytes: &Bytes) -> Result<NewImage, ApiError> {
    let format = image_format(bytes)
        .ok_or_else(|| ApiError::invalid("The cover must be a JPEG, PNG or WebP image."))?;
    let id = hex(&Sha256::digest(bytes));
    let _files = state.library.files.lock().await;
    let path = state.library.image_path(&id, format);
    if !fs::try_exists(&path).await.unwrap_or(false) {
        let failed = |error| ApiError::internal("cannot store image", error);
        let temporary = state.library.upload_path(&format!("image-{id}"));
        fs::write(&temporary, bytes).await.map_err(failed)?;
        store(&temporary, &path).await?;
    }
    sqlx::query(
        "INSERT INTO images (id, format, created_at) VALUES (?, ?, ?)
         ON CONFLICT DO UPDATE SET created_at = excluded.created_at",
    )
    .bind(&id)
    .bind(format)
    .bind(now())
    .execute(&state.db)
    .await?;
    Ok(NewImage { id })
}

#[derive(Serialize, ToSchema)]
pub struct NewImage {
    id: String,
}

pub fn image_format(bytes: &Bytes) -> Option<&'static str> {
    match bytes.get(..12)? {
        [0xff, 0xd8, 0xff, ..] => Some("jpeg"),
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("png"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P'] => Some("webp"),
        _ => None,
    }
}

/// What a new and an edited album have in common.
#[derive(Deserialize, ToSchema)]
pub struct ReleaseInfo {
    title: String,
    pub kind: ReleaseKind,
    pub year: Option<i64>,
    /// Names in order; matching artists are reused
    pub artists: Vec<String>,
    pub cover_id: Option<String>,
}

pub fn check_year(year: Option<i64>) -> Result<(), ApiError> {
    match year {
        Some(year) if !(1000..=9999).contains(&year) => {
            Err(ApiError::invalid("Enter the year with four digits."))
        }
        _ => Ok(()),
    }
}

impl ReleaseInfo {
    /// Checks everything but the database, and returns the tidied title.
    pub fn check(&self, places: impl Iterator<Item = (i64, i64)>) -> Result<String, ApiError> {
        check_year(self.year)?;
        let mut seen = HashSet::new();
        for (disc, number) in places {
            if !(1..=999).contains(&disc) || !(1..=9999).contains(&number) {
                return Err(ApiError::invalid("Disc and track numbers start at 1."));
            }
            if !seen.insert((disc, number)) {
                return Err(ApiError::invalid(format!(
                    "Track {number} on disc {disc} is used twice."
                )));
            }
        }
        if seen.is_empty() || seen.len() > 1000 {
            return Err(ApiError::invalid("An album has 1 to 1000 songs."));
        }
        text(&self.title, "a title")
    }
}

#[derive(Deserialize, ToSchema)]
pub struct NewRelease {
    #[serde(flatten)]
    info: ReleaseInfo,
    tracks: Vec<NewTrack>,
    /// For one song without an album. Its title and artists count, not those of the album.
    #[serde(default)]
    loose: bool,
    /// Also make smaller copies of songs with a `smaller_size`, in the background
    #[serde(default)]
    make_smaller: bool,
    /// If false, the FLAC originals of uploads with `original_optional` are deleted
    /// once their smaller copy is stored. Needs `make_smaller`.
    #[serde(default = "yes")]
    keep_lossless: bool,
    /// The same for the originals in other formats
    #[serde(default = "yes")]
    keep_lossy: bool,
    /// Add the songs to this album of yours instead of making a new one. Songs that
    /// are on it already stay once. The album keeps its own details.
    release_id: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, ToSchema)]
pub struct NewTrack {
    /// A finished upload of yours. Can be left out with `recording_id`.
    upload_id: Option<String>,
    /// A song in the library to use, as `matchLibrary` finds it. If there is an
    /// upload too, that replaces the song's file everywhere, which can be undone.
    recording_id: Option<String>,
    disc: i64,
    number: i64,
    title: String,
    artists: Vec<String>,
    /// Artists that the song only features
    #[serde(default)]
    guests: Vec<String>,
    lyrics: Option<String>,
    /// Ignored if the song is in the library already, like the lyrics
    #[serde(default)]
    tags: Vec<NewTag>,
    /// Of the uploaded file; see `setFingerprint`
    fingerprint: Option<String>,
}

pub fn text(value: &str, what: &str) -> Result<String, ApiError> {
    let value = value.replace(char::is_control, " ");
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    match value.chars().count() {
        0 => Err(ApiError::invalid(format!("Enter {what}."))),
        1..=300 => Ok(value),
        _ => Err(ApiError::invalid(format!(
            "Shorten {what} to 300 characters."
        ))),
    }
}

/// Enough to name everyone on a compilation
const MAX_ARTISTS: usize = 200;

/// The artists of a song, each with whether they are only a guest.
pub async fn song_credits(
    db: &mut SqliteConnection,
    artists: &[String],
    guests: &[String],
) -> Result<Vec<(String, bool)>, ApiError> {
    let main = artist_ids(db, artists).await?;
    let guests = match guests {
        [] => vec![],
        guests => artist_ids(db, guests).await?,
    };
    let guests: Vec<_> = guests.into_iter().filter(|id| !main.contains(id)).collect();
    let main = main.into_iter().map(|id| (id, false));
    Ok(main
        .chain(guests.into_iter().map(|id| (id, true)))
        .collect())
}

/// Finds or creates artists, dropping repeated names.
pub async fn artist_ids(
    db: &mut SqliteConnection,
    names: &[String],
) -> Result<Vec<String>, ApiError> {
    if names.is_empty() || names.len() > MAX_ARTISTS {
        return Err(ApiError::invalid(format!(
            "Enter 1 to {MAX_ARTISTS} artists."
        )));
    }
    let mut ids = Vec::new();
    for name in names {
        let name = text(name, "an artist name")?;
        let key = name.to_lowercase();
        let alias: Option<String> =
            sqlx::query_scalar("SELECT artist_id FROM artist_aliases WHERE key = ?")
                .bind(&key)
                .fetch_optional(&mut *db)
                .await?;
        if let Some(id) = alias {
            if !ids.contains(&id) {
                ids.push(id);
            }
            continue;
        }
        sqlx::query("INSERT INTO artists (id, name, key) VALUES (?, ?, ?) ON CONFLICT DO NOTHING")
            .bind(Uuid::new_v4().to_string())
            .bind(&name)
            .bind(&key)
            .execute(&mut *db)
            .await?;
        let id: String = sqlx::query_scalar("SELECT id FROM artists WHERE key = ?")
            .bind(&key)
            .fetch_one(&mut *db)
            .await?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Publish uploads as an album, EP or single
#[utoipa::path(
    post, path = "/releases", operation_id = "createRelease", tag = "library",
    security(("bearer" = [])),
    request_body = NewRelease,
    responses(
        (status = 200, body = ReleaseDetails, description = "Published. Songs whose audio already exists are linked, not stored again"),
        (status = "4XX", body = ErrorBody, description = "Invalid, or not allowed"),
    )
)]
pub async fn create_release(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<NewRelease>,
) -> Result<Json<ReleaseDetails>, ApiError> {
    user.require(Permission::Upload)?;
    let info = &input.info;
    let title = info.check(input.tracks.iter().map(|track| (track.disc, track.number)))?;
    let uploads: Vec<&String> = input.tracks.iter().flat_map(|t| &t.upload_id).collect();
    if uploads.iter().collect::<HashSet<_>>().len() != uploads.len() {
        return Err(ApiError::invalid("Each upload can only be used once."));
    }

    if input.loose && input.tracks.len() != 1 {
        return Err(ApiError::invalid("Add songs without an album one by one."));
    }
    if input.loose && input.release_id.is_some() {
        return Err(ApiError::invalid("Choose an album or none, not both."));
    }
    let title = match input.loose {
        true => text(&input.tracks[0].title, "a title")?,
        false => title,
    };

    // Originals can come back into place.
    let _files = state.library.files.lock().await;
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut publishing = Publishing {
        state: &state,
        user: &user,
        title: &title,
        keep: (input.make_smaller && state.small.available).then_some(small::Keep {
            lossless: input.keep_lossless,
            lossy: input.keep_lossy,
        }),
        change: None,
    };
    let mut single = match input.loose {
        true => Some(publishing.source(&mut db, &input.tracks[0]).await?),
        false => None,
    };
    let known = match single.as_ref().and_then(|source| source.song.as_ref()) {
        Some((song, _)) => release_of_song(&mut db, song)
            .await?
            .map(|release| (release, song.clone())),
        None => None,
    };
    let mut songs = Vec::new();
    let mut new = Vec::new();
    let release_id = if let Some((release, song)) = known {
        // It is in the library already, so there is nothing to add.
        songs.push(song);
        release
    } else {
        let release_id = match &input.release_id {
            Some(id) => extend_release(&mut db, &user, id, info).await?,
            None => new_release(&mut db, &user, &input, &title).await?,
        };
        let find_lyrics = lookup::saved_contact(&state).await?.is_some();
        for track in &input.tracks {
            // One after the other, because an album can have the same audio twice.
            let source = match single.take() {
                Some(source) => source,
                None => publishing.source(&mut db, track).await?,
            };
            let is_new = source.song.is_none();
            let adding = input.release_id.is_some();
            let song = add_track(&mut db, &user, &release_id, track, source, adding).await?;
            if is_new {
                let lyrics = track.lyrics.as_deref().unwrap_or_default();
                if find_lyrics && lyrics.trim().is_empty() {
                    lyrics::request(&mut db, &song).await?;
                }
                new.push(song.clone());
            }
            songs.push(song);
        }
        search::index_release(&mut db, &release_id).await?;
        release_id
    };
    if let Some(keep) = &publishing.keep {
        small::request_songs(&mut db, &songs, &new, keep).await?;
    }
    let details = load_release(&mut db, &release_id).await?;
    db.commit().await?;
    for id in uploads {
        // Only there if it could have brought back an original
        let _ = fs::remove_file(state.library.upload_path(id)).await;
    }
    state.small.wake();
    state.lyrics.wake();
    state.library.wake_bucket();
    Ok(Json(details))
}

async fn new_release(
    db: &mut SqliteConnection,
    user: &CurrentUser,
    input: &NewRelease,
    title: &str,
) -> Result<String, ApiError> {
    let info = &input.info;
    let id = Uuid::new_v4().to_string();
    check_cover(db, info.cover_id.as_deref()).await?;
    sqlx::query(
        "INSERT INTO releases (id, title, kind, year, cover_id, added_by, loose)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(title)
    .bind(info.kind)
    .bind(info.year)
    .bind(&info.cover_id)
    .bind(&user.account.id)
    .bind(input.loose)
    .execute(&mut *db)
    .await?;
    let artists = match input.loose {
        true => &input.tracks[0].artists,
        false => &info.artists,
    };
    for (position, artist) in artist_ids(db, artists).await?.iter().enumerate() {
        sqlx::query("INSERT INTO release_credits VALUES (?, ?, ?)")
            .bind(&id)
            .bind(position as i64)
            .bind(artist)
            .execute(&mut *db)
            .await?;
    }
    Ok(id)
}

/// Prepares an album for more songs. Only what it lacks is filled in.
async fn extend_release(
    db: &mut SqliteConnection,
    user: &CurrentUser,
    id: &str,
    info: &ReleaseInfo,
) -> Result<String, ApiError> {
    let owner: Option<String> =
        sqlx::query_scalar("SELECT added_by FROM releases WHERE id = ? AND NOT loose")
            .bind(id)
            .fetch_optional(&mut *db)
            .await?;
    if !user.may_edit(&owner.ok_or(ApiError::NotFound)?) {
        return Err(ApiError::Forbidden);
    }
    check_cover(db, info.cover_id.as_deref()).await?;
    sqlx::query(
        "UPDATE releases SET cover_id = coalesce(cover_id, ?2), year = coalesce(year, ?3)
         WHERE id = ?1",
    )
    .bind(id)
    .bind(&info.cover_id)
    .bind(info.year)
    .execute(db)
    .await?;
    Ok(id.to_owned())
}

/// Where the audio of a track comes from
struct Source {
    /// ID and title, if it is in the library already
    song: Option<(String, String)>,
    /// The uploaded file. A new song always has one.
    audio: Option<String>,
}

struct Publishing<'a> {
    state: &'a AppState,
    user: &'a CurrentUser,
    title: &'a str,
    /// Set if smaller copies are made
    keep: Option<small::Keep>,
    /// All replaced files are one entry in the history.
    change: Option<i64>,
}

impl Publishing<'_> {
    /// Uses up the upload of a track, and finds or updates the song that it is.
    async fn source(
        &mut self,
        db: &mut SqliteConnection,
        track: &NewTrack,
    ) -> Result<Source, ApiError> {
        let title = text(&track.title, "a title for every song")?;
        let wanted: Option<(String, String, String)> = match &track.recording_id {
            Some(id) => {
                let song =
                    sqlx::query_as("SELECT id, title, added_by FROM recordings WHERE id = ?")
                        .bind(id)
                        .fetch_optional(&mut *db)
                        .await?;
                Some(song.ok_or_else(|| {
                    ApiError::invalid(format!("\"{title}\" is no longer in the library."))
                })?)
            }
            None => None,
        };
        let Some(upload_id) = &track.upload_id else {
            let (id, name, _) = wanted.ok_or_else(|| {
                ApiError::invalid(format!("\"{title}\" needs an upload or a song."))
            })?;
            return Ok(Source {
                song: Some((id, name)),
                audio: None,
            });
        };
        let audio: Option<String> = sqlx::query_scalar(
            "DELETE FROM uploads WHERE id = ? AND user_id = ? AND state = 'ready' RETURNING audio_file_id",
        )
        .bind(upload_id)
        .bind(&self.user.account.id)
        .fetch_optional(&mut *db)
        .await?;
        let audio = audio.ok_or_else(|| {
            ApiError::invalid(format!(
                "\"{title}\" has not finished uploading, or expired."
            ))
        })?;
        // Exactly this audio
        let same: Option<(String, String, String)> =
            sqlx::query_as("SELECT id, title, added_by FROM recordings WHERE audio_file_id = ?")
                .bind(&audio)
                .fetch_optional(&mut *db)
                .await?;
        let stays = match &self.keep {
            Some(keep) => !keep.drops(db, &audio).await?,
            None => true,
        };
        let song = match (same, wanted) {
            (Some((id, name, owner)), _) => {
                if stays && may_replace(self.user, &owner) {
                    self.restore(db, &audio, upload_id).await?;
                }
                Some((id, name))
            }
            (None, Some((id, name, owner))) => {
                if !may_replace(self.user, &owner) {
                    return Err(ApiError::Forbidden);
                }
                // Of a FLAC whose original is not kept, only a smaller copy would be
                // left. Other files stay as they are, whatever happens to new songs.
                let stays = match &self.keep {
                    Some(small::Keep { lossless, .. }) => {
                        let keep = small::Keep {
                            lossless: *lossless,
                            lossy: true,
                        };
                        !keep.drops(db, &audio).await?
                    }
                    None => true,
                };
                if stays {
                    self.replace(db, &id, &audio).await?;
                }
                Some((id, name))
            }
            (None, None) => {
                // Such as one from the trash
                if stays {
                    self.restore(db, &audio, upload_id).await?;
                }
                None
            }
        };
        Ok(Source {
            song,
            audio: Some(audio),
        })
    }

    /// Gives a song another file. The old one waits in the trash.
    async fn replace(
        &mut self,
        db: &mut SqliteConnection,
        song: &str,
        audio: &str,
    ) -> Result<(), ApiError> {
        let user = &self.user.account.id;
        let change = history::resume(db, self.change, user, "replace_files", self.title).await?;
        self.change = Some(change);
        sqlx::query("UPDATE recordings SET audio_file_id = ? WHERE id = ?")
            .bind(audio)
            .bind(song)
            .execute(&mut *db)
            .await?;
        history::finish(db).await?;
        Ok(())
    }

    /// Brings back an original of which only the smaller copy was kept, if this
    /// upload is the very same file.
    async fn restore(
        &self,
        db: &mut SqliteConnection,
        audio: &str,
        upload_id: &str,
    ) -> Result<(), ApiError> {
        let library = &self.state.library;
        let file: Option<(String, String)> = sqlx::query_as(
            "SELECT sha256, format FROM audio_files WHERE id = ? AND original = 'gone'",
        )
        .bind(audio)
        .fetch_optional(&mut *db)
        .await?;
        let Some((sha256, format)) = file else {
            return Ok(());
        };
        let upload = library.upload_path(upload_id);
        if !fs::try_exists(&upload).await.unwrap_or(false) {
            return Ok(());
        }
        store(&upload, &library.audio_path(&sha256, &format)).await?;
        sqlx::query("UPDATE audio_files SET original = 'keep', in_bucket = 0 WHERE id = ?")
            .bind(audio)
            .execute(db)
            .await?;
        Ok(())
    }
}

/// Where a song is in the library, preferably an album
async fn release_of_song(
    db: &mut SqliteConnection,
    recording_id: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT releases.id FROM release_tracks JOIN releases ON releases.id = release_id
         WHERE recording_id = ?
         ORDER BY loose, releases.created_at, releases.id LIMIT 1",
    )
    .bind(recording_id)
    .fetch_optional(db)
    .await
}

pub async fn check_cover(db: &mut SqliteConnection, id: Option<&str>) -> Result<(), ApiError> {
    let Some(id) = id else { return Ok(()) };
    let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM images WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    known
        .map(|_| ())
        .ok_or_else(|| ApiError::invalid("Upload the cover again."))
}

/// Deletes songs that left their last album.
pub async fn delete_unused_songs(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM recordings
         WHERE NOT EXISTS (SELECT 1 FROM release_tracks WHERE recording_id = recordings.id)",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Puts a song on an album, and stores it if it is new. Returns its ID.
async fn add_track(
    db: &mut SqliteConnection,
    user: &CurrentUser,
    release_id: &str,
    track: &NewTrack,
    source: Source,
    // The album was there before.
    adding: bool,
) -> Result<String, ApiError> {
    let title = text(&track.title, "a title for every song")?;
    let is_new = source.song.is_none();
    let (recording_id, different_title) = match source.song {
        Some((id, existing)) => (id, (existing != title).then_some(&title)),
        None => {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO recordings (id, title, audio_file_id, added_by) VALUES (?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&title)
            .bind(&source.audio)
            .bind(&user.account.id)
            .execute(&mut *db)
            .await?;
            let credits = song_credits(db, &track.artists, &track.guests).await?;
            for (position, (artist, guest)) in credits.iter().enumerate() {
                sqlx::query("INSERT INTO recording_credits VALUES (?, ?, ?, ?)")
                    .bind(&id)
                    .bind(position as i64)
                    .bind(artist)
                    .bind(guest)
                    .execute(&mut *db)
                    .await?;
            }
            (id, None)
        }
    };
    // On an album from before, the song may be there and its number may be taken.
    // Then it goes to the end of its disc.
    sqlx::query(
        "INSERT INTO release_tracks (id, release_id, disc, number, title, recording_id)
         SELECT ?1, ?2, ?3, iif(
            EXISTS (SELECT 1 FROM release_tracks WHERE release_id = ?2 AND disc = ?3 AND number = ?4),
            (SELECT max(number) + 1 FROM release_tracks WHERE release_id = ?2 AND disc = ?3),
            ?4), ?5, ?6
         WHERE NOT ?7 OR NOT EXISTS
            (SELECT 1 FROM release_tracks WHERE release_id = ?2 AND recording_id = ?6)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(release_id)
    .bind(track.disc)
    .bind(track.number)
    .bind(different_title)
    .bind(&recording_id)
    .bind(adding)
    .execute(&mut *db)
    .await?;
    if let (Some(fingerprint), Some(audio)) = (&track.fingerprint, &source.audio) {
        songs::save_fingerprint(db, audio, fingerprint).await?;
    }
    if is_new {
        if let Some(lyrics) = &track.lyrics {
            songs::save_lyrics(db, &recording_id, lyrics).await?;
        }
        set_tags(db, &recording_id, &track.tags).await?;
    }
    Ok(recording_id)
}

pub async fn load_release(db: &mut SqliteConnection, id: &str) -> Result<ReleaseDetails, ApiError> {
    let release = sqlx::query_as(sqlx::AssertSqlSafe(format!("{RELEASE} WHERE id = ?")))
        .bind(id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(ApiError::NotFound)?;
    let tracks = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT release_tracks.id, recording_id, disc, number,
            coalesce(release_tracks.title, recordings.title) AS title, added_by,
            {} AS artists,
            json_object('id', playable_files.id, 'format', format, 'size', size,
                'duration_ms', duration_ms, 'bitrate', bitrate, 'sample_rate', sample_rate,
                'channels', channels, 'bit_depth', bit_depth, 'small_size', small_size) AS audio,
            {TAGS} AS tags
         FROM release_tracks
         JOIN recordings ON recordings.id = recording_id
         JOIN playable_files ON playable_files.id = audio_file_id
         WHERE release_id = ? ORDER BY disc, number",
        song_artists!()
    )))
    .bind(id)
    .fetch_all(&mut *db)
    .await?;
    let possible_duplicates = sqlx::query_scalar(
        "SELECT count(DISTINCT recording_id) FROM release_tracks
         JOIN duplicate_pairs ON recording_id IN (a, b)
         WHERE release_id = ? AND NOT dismissed",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(ReleaseDetails {
        release,
        tracks,
        possible_duplicates,
    })
}

/// List albums, newest first
#[utoipa::path(
    get, path = "/releases", operation_id = "listReleases", tag = "library",
    security(("bearer" = [])),
    params(Paging),
    responses((status = 200, body = ReleasePage, description = "One page of albums"))
)]
pub async fn list_releases(
    State(state): State<AppState>,
    _: CurrentUser,
    Query(paging): Query<Paging>,
) -> Result<Json<ReleasePage>, ApiError> {
    let (limit, offset) = paging.values();
    let sql = format!("{RELEASE} WHERE NOT loose ORDER BY created_at DESC, id LIMIT ? OFFSET ?");
    let items = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db)
        .await?;
    let total = sqlx::query_scalar("SELECT count(*) FROM releases WHERE NOT loose")
        .fetch_one(&state.db)
        .await?;
    Ok(Json(ReleasePage { items, total }))
}

/// Get an album with its songs
#[utoipa::path(
    get, path = "/releases/{id}", operation_id = "getRelease", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 200, body = ReleaseDetails, description = "The album"),
        (status = 404, body = ErrorBody, description = "No such album"),
    )
)]
pub async fn get_release(
    State(state): State<AppState>,
    _: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<ReleaseDetails>, ApiError> {
    let mut db = state.db.acquire().await?;
    Ok(Json(load_release(&mut db, &id).await?))
}

/// Delete an album
///
/// Songs that are also on another album stay. The rest are deleted too, also
/// from playlists. This can be undone for 30 days.
#[utoipa::path(
    delete, path = "/releases/{id}", operation_id = "deleteRelease", tag = "library",
    security(("bearer" = [])),
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "Deleted"),
        (status = "4XX", body = ErrorBody, description = "Not yours, or no such album"),
    )
)]
pub async fn delete_release(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mut db = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let release: Option<(String, String, bool)> =
        sqlx::query_as("SELECT title, added_by, loose FROM releases WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *db)
            .await?;
    let (title, owner, loose) = release.ok_or(ApiError::NotFound)?;
    if owner != user.account.id || user.require(Permission::Upload).is_err() {
        user.require(Permission::DeleteAny)?;
    }
    let songs: Vec<String> =
        sqlx::query_scalar("SELECT recording_id FROM release_tracks WHERE release_id = ?")
            .bind(&id)
            .fetch_all(&mut *db)
            .await?;
    let kind = if loose { "delete_song" } else { "delete_album" };
    history::begin(&mut db, &user.account.id, kind, &title).await?;
    sqlx::query("DELETE FROM releases WHERE id = ?")
        .bind(&id)
        .execute(&mut *db)
        .await?;
    delete_unused_songs(&mut db).await?;
    history::finish(&mut db).await?;
    search::index_songs(&mut db, &songs).await?;
    db.commit().await?;
    state.clean_up().await;
    Ok(StatusCode::NO_CONTENT)
}
