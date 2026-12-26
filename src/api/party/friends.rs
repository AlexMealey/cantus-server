//! What people listen to on their own, for others to see and to listen along.
//! Everyone else on the server is a friend. Nothing of this is stored, except
//! whether someone shares it.
//!
//! Listening along is a party that the friend's player leads without being in
//! it: it reports what it does, and the party mirrors that.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use utoipa::ToSchema;

use super::{
    NewParty, Parties, find_songs,
    room::{Kind, PartyPerson, Room},
};
use crate::{
    api::{AppState, browse::Song, extract::Body},
    auth::session::CurrentUser,
    error::{ApiError, ErrorBody},
};

/// A player that says nothing for this long after its song should have ended is gone.
const SILENCE_AFTER_SONG: i64 = 60_000;
/// How long a paused song counts.
const PAUSED: i64 = 10 * 60_000;

/// What one signed-in device plays.
pub struct Report {
    session: String,
    /// The current one, and the next if it is known. With their lengths.
    songs: Vec<(Song, i64)>,
    position: i64,
    since: i64,
    playing: bool,
    /// When this device last started, because the last one to do so counts.
    began: i64,
}

impl Report {
    fn expires(&self) -> i64 {
        let rest = (self.songs[0].1 - self.position).max(0);
        self.since
            + if self.playing {
                rest + SILENCE_AFTER_SONG
            } else {
                PAUSED
            }
    }

    fn position_at(&self, now: i64) -> i64 {
        let passed = if self.playing { now - self.since } else { 0 };
        (self.position + passed).clamp(0, self.songs[0].1)
    }
}

fn latest(reports: &[Report], now: i64) -> Option<&Report> {
    let current = reports.iter().filter(|report| now < report.expires());
    current.max_by_key(|report| (report.playing, report.began))
}

impl Parties {
    /// Takes note of what a device plays, or that it stopped if there are no songs.
    fn report(
        &self,
        user: &str,
        session: &str,
        songs: Vec<(Song, i64)>,
        position: i64,
        playing: bool,
    ) {
        let now = self.clock.now();
        let mut heard = self.heard.lock().unwrap();
        let reports = heard.entry(user.into()).or_default();
        let before = reports.iter().position(|report| report.session == session);
        let before = before.map(|index| reports.swap_remove(index));
        reports.retain(|report| now < report.expires());
        if let Some((_, duration)) = songs.first() {
            let went_on = before.filter(|before| before.playing || !playing);
            reports.push(Report {
                session: session.into(),
                position: position.clamp(0, *duration),
                since: now,
                playing,
                began: went_on.map_or(now, |before| before.began),
                songs,
            });
        }
        self.lead(user, latest(reports, now), now);
        if reports.is_empty() {
            heard.remove(user);
        }
    }

    /// Brings those who listen along to where this person is.
    fn lead(&self, user: &str, report: Option<&Report>, now: i64) {
        for party in self.open.lock().unwrap().values() {
            let theirs = |room: &Room<Song>| room.is_along() && room.host.id == user;
            if !theirs(&party.room.lock().unwrap()) {
                continue;
            }
            party.change(|room, _| match report {
                Some(report) => mirror(room, report, now),
                None => room.ended = true,
            });
        }
    }

    /// After someone stopped sharing
    fn forget(&self, user: &str) {
        let mut heard = self.heard.lock().unwrap();
        heard.remove(user);
        self.lead(user, None, self.clock.now());
    }

    /// After a device was signed out
    pub fn sign_out(&self, user: &str, session: &str) {
        self.report(user, session, Vec::new(), 0, false);
    }
}

fn mirror(room: &mut Room<Song>, report: &Report, now: i64) {
    room.mirror(
        report.songs.clone(),
        |a, b| a.recording_id == b.recording_id,
        report.position_at(now),
        report.playing,
        report.expires(),
        now,
    );
}

async fn shares(db: &SqlitePool, user: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT share_listening FROM users WHERE id = ?")
        .bind(user)
        .fetch_one(db)
        .await
}

#[derive(Serialize, ToSchema)]
pub struct FriendParty {
    id: String,
    kind: Kind,
    /// Who chooses the music
    host: PartyPerson,
}

#[derive(Serialize, ToSchema)]
pub struct FriendListening {
    song: Song,
    playing: bool,
    /// The party they are in, or whom they listen along with. Join that instead.
    party: Option<FriendParty>,
}

#[derive(Serialize, ToSchema)]
pub struct Friend {
    #[serde(flatten)]
    person: PartyPerson,
    /// Missing if they play nothing or do not share it
    listening: Option<FriendListening>,
}

#[derive(Serialize, ToSchema)]
pub struct Friends {
    /// Whether others see what you listen to
    sharing: bool,
    /// Everyone else with an active account
    friends: Vec<Friend>,
    /// Those who listen along with you
    followers: Vec<PartyPerson>,
}

/// List the others and what they listen to
#[utoipa::path(
    get, path = "/friends", operation_id = "listFriends", tag = "friends",
    security(("bearer" = [])),
    responses((status = 200, body = Friends, description = "In alphabetical order"))
)]
pub async fn list_friends(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<Friends>, ApiError> {
    let me = &user.account.id;
    let people: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT id, username, share_listening FROM users WHERE NOT disabled ORDER BY username",
    )
    .fetch_all(&state.db)
    .await?;
    let sharing = people.iter().any(|(id, _, shares)| id == me && *shares);

    let parties = &state.parties;
    let now = parties.clock.now();
    let heard = parties.heard.lock().unwrap();
    let open = parties.open.lock().unwrap();
    let in_party = |id: &str| {
        open.iter().find_map(|(party, entry)| {
            let room = entry.room.lock().unwrap();
            // I may not join those who listen along with me, but I may see them.
            let known = room.may_join(me) || room.host.id == *me;
            let there = !room.is_screen() && room.is_running() && known && room.hears(id);
            let current = room.current().filter(|_| there)?;
            Some(FriendListening {
                song: current.song.clone(),
                playing: room.is_playing(),
                party: Some(FriendParty {
                    id: party.clone(),
                    kind: room.kind,
                    host: room.host.clone(),
                }),
            })
        })
    };
    let alone = |id: &str| {
        let report = latest(heard.get(id)?, now)?;
        Some(FriendListening {
            song: report.songs[0].0.clone(),
            playing: report.playing,
            party: None,
        })
    };
    let followers = open.values().flat_map(|party| {
        let room = party.room.lock().unwrap();
        let mine = room.is_along() && room.host.id == *me && !room.ended;
        if mine { room.people() } else { Vec::new() }
    });
    let followers = followers.collect();
    let friends = people.into_iter().filter(|(id, ..)| id != me);
    let friends = friends.map(|(id, username, shares)| Friend {
        listening: shares
            .then(|| in_party(&id).or_else(|| alone(&id)))
            .flatten(),
        person: PartyPerson { id, username },
    });
    Ok(Json(Friends {
        sharing,
        friends: friends.collect(),
        followers,
    }))
}

/// Listen along with someone
///
/// Connect to the party in the answer. It follows what this person plays, song
/// after song, until they stop. Nobody in it can control the music.
#[utoipa::path(
    post, path = "/friends/{id}/along", operation_id = "listenAlong", tag = "friends",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "Account ID")),
    responses(
        (status = 200, body = NewParty, description = "Ready to be joined"),
        (status = 404, body = ErrorBody, description = "They play nothing, or do not share it"),
    )
)]
pub async fn listen_along(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Json<NewParty>, ApiError> {
    let friend: Option<(String, String)> = sqlx::query_as(
        "SELECT id, username FROM users WHERE id = ? AND share_listening AND NOT disabled",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await?;
    let (id, username) = friend
        .filter(|(id, _)| *id != user.account.id)
        .ok_or(ApiError::NotFound)?;

    let parties = &state.parties;
    let now = parties.clock.now();
    // Held until the party exists, so that no report is missed.
    let heard = parties.heard.lock().unwrap();
    let report = heard.get(&id).and_then(|reports| latest(reports, now));
    let report = report.ok_or(ApiError::NotFound)?;
    let running = parties
        .open
        .lock()
        .unwrap()
        .iter()
        .find_map(|(key, party)| {
            let room = party.room.lock().unwrap();
            let theirs = room.is_along() && room.host.id == id && !room.ended;
            theirs.then(|| key.clone())
        });
    if let Some(id) = running {
        return Ok(Json(NewParty { id }));
    }
    let mut room = Room::new(PartyPerson { id, username }, now);
    room.kind = Kind::Along;
    mirror(&mut room, report, now);
    let id = parties.create(room)?;
    Ok(Json(NewParty { id }))
}

#[derive(Deserialize, ToSchema)]
pub struct Listening {
    /// Nothing if this device has stopped
    recording_id: Option<String>,
    /// Lets those who listen along load it early
    next_id: Option<String>,
    #[serde(default)]
    position_ms: i64,
    #[serde(default)]
    playing: bool,
}

/// Report what this device plays
///
/// Send it when a song starts, pauses, goes on, jumps or stops, and every half
/// minute while it plays. It is ignored if you do not share it.
#[utoipa::path(
    put, path = "/me/listening", operation_id = "reportListening", tag = "friends",
    security(("bearer" = [])),
    request_body = Listening,
    responses((status = 204, description = "Noted"))
)]
pub async fn report_listening(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<Listening>,
) -> Result<StatusCode, ApiError> {
    let me = &user.account.id;
    let mut songs = Vec::new();
    if let Some(id) = input.recording_id {
        let ids: Vec<_> = [Some(id.clone()), input.next_id]
            .into_iter()
            .flatten()
            .collect();
        songs = find_songs(&state, &ids).await?;
        // Deleted meanwhile
        if songs
            .first()
            .is_none_or(|(song, _)| song.recording_id != id)
        {
            songs.clear();
        }
        // Asked last, so that nothing slips through while someone turns it off.
        if !shares(&state.db, me).await? {
            songs.clear();
        }
    }
    let (position, playing) = (input.position_ms, input.playing);
    let parties = &state.parties;
    parties.report(me, &user.session_id, songs, position, playing);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct Sharing {
    sharing: bool,
}

/// Choose whether others see what you listen to
///
/// Turning it off also ends listening along with you.
#[utoipa::path(
    put, path = "/me/sharing", operation_id = "setSharing", tag = "friends",
    security(("bearer" = [])),
    request_body = Sharing,
    responses((status = 204, description = "Saved"))
)]
pub async fn set_sharing(
    State(state): State<AppState>,
    user: CurrentUser,
    Body(input): Body<Sharing>,
) -> Result<StatusCode, ApiError> {
    sqlx::query("UPDATE users SET share_listening = ? WHERE id = ?")
        .bind(input.sharing)
        .bind(&user.account.id)
        .execute(&state.db)
        .await?;
    if !input.sharing {
        state.parties.forget(&user.account.id);
    }
    Ok(StatusCode::NO_CONTENT)
}
