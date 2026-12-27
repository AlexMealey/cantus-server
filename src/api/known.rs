//! Finds songs and albums that are in the library already, before anyone
//! uploads them again.

use std::collections::{HashMap, HashSet};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, SqliteConnection, types::Json as SqlJson};
use utoipa::ToSchema;

use super::{
    AppState,
    browse::{CREDITED, SONG, Song},
    extract::Body,
    library::ReleaseKind,
};
use crate::{
    auth::{permissions::Permission, session::CurrentUser},
    error::{ApiError, ErrorBody},
    library::{
        fingerprint,
        names::{Names, plain},
    },
};

/// Different encodings of a song differ less than this, most other versions more.
const LENGTH_TOLERANCE_MS: i64 = 3000;
const MAX_TRACKS: usize = 1000;

#[derive(Deserialize, ToSchema)]
pub struct MaybeKnown {
    /// Of the album. Ignored for a song without one.
    #[serde(default)]
    title: String,
    #[serde(default)]
    artists: Vec<String>,
    kind: ReleaseKind,
    /// Whether this is a song without an album
    #[serde(default)]
    loose: bool,
    /// At most 1000
    tracks: Vec<MaybeKnownTrack>,
}

#[derive(Deserialize, ToSchema)]
pub struct MaybeKnownTrack {
    title: String,
    /// Everyone on it, also guests
    artists: Vec<String>,
    /// Without it, the song is not looked for.
    duration_ms: Option<i64>,
    /// See `setFingerprint`. Songs with the same name that sound different are left out.
    fingerprint: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Known {
    /// The same album
    album: Option<KnownAlbum>,
    /// One for each track that was sent, in the same order
    tracks: Vec<Option<KnownSong>>,
}

#[derive(Serialize, ToSchema)]
pub struct KnownAlbum {
    id: String,
    title: String,
    /// Whether you may add songs to it
    can_edit: bool,
}

#[derive(Serialize, ToSchema)]
pub struct KnownSong {
    song: Song,
    /// Whether you may replace its file with a better one
    can_replace: bool,
    /// Whether it is on `album`
    on_album: bool,
}

/// May replace the file of someone's song.
pub fn may_replace(user: &CurrentUser, owner: &str) -> bool {
    user.may_edit(owner) || user.require(Permission::Merge).is_ok()
}

/// How titles are compared. Some consist of nothing but signs.
fn key(title: &str) -> String {
    match plain(title) {
        key if key.is_empty() => title.trim().to_lowercase(),
        key => key,
    }
}

/// Who is meant, whatever they are called there
fn people(names: &Names, artists: &[String]) -> HashSet<String> {
    let known = artists.iter().filter_map(|name| names.known(name));
    known.cloned().collect()
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    title: String,
    owner: String,
    duration_ms: i64,
    /// 0 for lossy ones
    detail: i64,
    bitrate: i64,
}

/// A song that may be the one looked for
#[derive(Clone, PartialEq, PartialOrd)]
struct Candidate {
    /// Comparing two compares these first. Later ones are better.
    sounds: f32,
    detail: i64,
    bitrate: i64,
    id: String,
    owner: String,
}

/// Find out which songs of an album are in the library already
///
/// Compares title, artists and length, and what they sound like if that is known.
#[utoipa::path(
    post, path = "/library/match", operation_id = "matchLibrary", tag = "library",
    security(("bearer" = [])),
    request_body = MaybeKnown,
    responses(
        (status = 200, body = Known, description = "What is there already"),
        (status = "4XX", body = ErrorBody, description = "Too many songs, or needs `upload`"),
    )
)]
pub async fn match_library(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<MaybeKnown>,
) -> Result<Json<Known>, ApiError> {
    user.require(Permission::Upload)?;
    if input.tracks.len() > MAX_TRACKS {
        return Err(ApiError::invalid("These are too many songs."));
    }
    let mut db = state.db.begin().await?;
    let names: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT artist_aliases.key, name FROM artist_aliases
         JOIN artists ON artists.id = artist_id WHERE {CREDITED}
         UNION ALL SELECT key, name FROM artists WHERE {CREDITED}"
    )))
    .fetch_all(&mut *db)
    .await?;
    let names = Names::new(names);

    let candidates = candidates(&mut db, &names, &input.tracks).await?;
    let album = match input.loose {
        true => None,
        false => find_album(&mut db, &user, &names, &input, &candidates).await?,
    };
    let on_album: HashSet<String> = match &album {
        Some(album) => {
            sqlx::query_scalar("SELECT recording_id FROM release_tracks WHERE release_id = ?")
                .bind(&album.id)
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .collect()
        }
        None => HashSet::new(),
    };

    let mut taken = HashSet::new();
    let mut tracks = Vec::new();
    for candidates in candidates {
        let free = candidates.into_iter().filter(|c| !taken.contains(&c.id));
        let best = free.max_by(|a, b| {
            let on_it = |c: &Candidate| on_album.contains(&c.id);
            let order = on_it(a).cmp(&on_it(b));
            order.then(a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        });
        let Some(best) = best else {
            tracks.push(None);
            continue;
        };
        let song = sqlx::query_as(AssertSqlSafe(format!("{SONG} WHERE recordings.id = ?")));
        tracks.push(Some(KnownSong {
            song: song.bind(&best.id).fetch_one(&mut *db).await?,
            can_replace: may_replace(&user, &best.owner),
            on_album: on_album.contains(&best.id),
        }));
        taken.insert(best.id);
    }
    Ok(Json(Known { album, tracks }))
}

/// For each track, every song that it may be.
async fn candidates(
    db: &mut SqliteConnection,
    names: &Names,
    tracks: &[MaybeKnownTrack],
) -> Result<Vec<Vec<Candidate>>, ApiError> {
    // Titles are compared in a way that the database cannot.
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT recordings.id, titles.title, added_by AS owner, duration_ms,
            iif(format = 'flac', coalesce(bit_depth, 0) * sample_rate, 0) AS detail, bitrate
         FROM (SELECT id, title FROM recordings
               UNION SELECT recording_id, title FROM release_tracks WHERE title IS NOT NULL) AS titles
         JOIN recordings ON recordings.id = titles.id
         JOIN playable_files ON playable_files.id = audio_file_id",
    )
    .fetch_all(&mut *db)
    .await?;
    let mut by_title: HashMap<String, Vec<Row>> = HashMap::new();
    let wanted: HashSet<String> = tracks.iter().map(|track| key(&track.title)).collect();
    for row in rows {
        let title = key(&row.title);
        if wanted.contains(&title) {
            by_title.entry(title).or_default().push(row);
        }
    }

    let mut found = Vec::new();
    for track in tracks {
        let mut candidates: Vec<Candidate> = Vec::new();
        let print = track.fingerprint.as_deref().filter(|text| !text.is_empty());
        let print = match print.map(fingerprint::decode) {
            Some(None) => return Err(ApiError::invalid("The fingerprint is not valid.")),
            print => print.flatten(),
        };
        let people_here = people(names, &track.artists);
        for row in by_title.get(&key(&track.title)).into_iter().flatten() {
            let near = track
                .duration_ms
                .is_some_and(|length| (length - row.duration_ms).abs() <= LENGTH_TOLERANCE_MS);
            // It can be there twice, with the title of an album.
            if !near || candidates.iter().any(|known| known.id == row.id) {
                continue;
            }
            let artists: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM recording_credits JOIN artists ON artists.id = artist_id
                 WHERE recording_id = ?",
            )
            .bind(&row.id)
            .fetch_all(&mut *db)
            .await?;
            if !artists.iter().any(|name| people_here.contains(name)) {
                continue;
            }
            let mut sounds = 0.0;
            if let Some(mine) = &print {
                let theirs: Option<Vec<u8>> = sqlx::query_scalar(
                    "SELECT data FROM fingerprints JOIN recordings USING (audio_file_id)
                     WHERE recordings.id = ? AND length(data) > 0",
                )
                .bind(&row.id)
                .fetch_optional(&mut *db)
                .await?;
                if let Some(theirs) = theirs {
                    sounds = fingerprint::similarity(mine, &theirs);
                    if sounds < fingerprint::ALIKE {
                        continue;
                    }
                }
            }
            candidates.push(Candidate {
                sounds,
                detail: row.detail,
                bitrate: row.bitrate,
                id: row.id.clone(),
                owner: row.owner.clone(),
            });
        }
        found.push(candidates);
    }
    Ok(found)
}

/// The album with the same title, if it is by the same people or has the same songs.
async fn find_album(
    db: &mut SqliteConnection,
    user: &CurrentUser,
    names: &Names,
    input: &MaybeKnown,
    candidates: &[Vec<Candidate>],
) -> sqlx::Result<Option<KnownAlbum>> {
    let title = key(&input.title);
    if title.is_empty() {
        return Ok(None);
    }
    // A single is often called like the album that it is from. But one song with the
    // name of another album is more likely a part of that.
    let single = matches!(input.kind, ReleaseKind::Single);
    let own_name = input.tracks.iter().any(|track| key(&track.title) == title);
    let albums: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, title, added_by FROM releases
         WHERE NOT loose AND (?2 OR (kind = 'single') = ?1) ORDER BY created_at, id",
    )
    .bind(single)
    .bind(single && !own_name)
    .fetch_all(&mut *db)
    .await?;
    let people_here = people(names, &input.artists);
    let songs: HashSet<&String> = candidates.iter().flatten().map(|c| &c.id).collect();
    let mut best: Option<((usize, bool), KnownAlbum)> = None;
    for (id, name, owner) in albums {
        if key(&name) != title {
            continue;
        }
        let artists: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM release_credits JOIN artists ON artists.id = artist_id
             WHERE release_id = ?",
        )
        .bind(&id)
        .fetch_all(&mut *db)
        .await?;
        let shared: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT recording_id) FROM release_tracks
             WHERE release_id = ? AND recording_id IN (SELECT value FROM json_each(?))",
        )
        .bind(&id)
        .bind(SqlJson(&songs))
        .fetch_one(&mut *db)
        .await?;
        if shared == 0 && !artists.iter().any(|name| people_here.contains(name)) {
            continue;
        }
        let can_edit = user.may_edit(&owner);
        let rank = (shared as usize, can_edit);
        // The oldest one wins if there is nothing between them.
        if best.as_ref().is_none_or(|(other, _)| rank > *other) {
            let title = name;
            best = Some((
                rank,
                KnownAlbum {
                    id,
                    title,
                    can_edit,
                },
            ));
        }
    }
    Ok(best.map(|(_, album)| album))
}
