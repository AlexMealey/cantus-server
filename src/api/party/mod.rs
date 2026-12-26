//! Listening parties. The server only holds what is playing and since when;
//! every device plays the song itself. Parties live in memory and end when the
//! server stops.
//!
//! A screen is a party of one device, such as the one at a television, that its
//! owner and invited people steer from their own devices.
//!
//! `friends` is about what people play outside of parties.

pub mod friends;
mod room;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::Bytes,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket, rejection::WebSocketUpgradeRejection},
    },
    response::Response,
};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use serde::{Deserialize, Serialize};
use sqlx::AssertSqlSafe;
use tokio::{
    sync::{Notify, watch},
    time::{interval, sleep_until, timeout},
};
use utoipa::ToSchema;
use uuid::Uuid;

use self::room::{Control, HostControl, Kind, MAX_SONGS, PartyPerson, PartyState, Room};
use super::{
    AppState,
    browse::{SONG, Song},
    library::text,
};
use crate::{
    auth::{
        permissions::Permission,
        session::{self, CurrentUser},
    },
    error::{ApiError, ErrorBody},
};

const MAX_PARTIES: usize = 50;
const MAX_MESSAGE: usize = 256 * 1024;
const HELLO_WITHIN: Duration = Duration::from_secs(10);
const SEND_WITHIN: Duration = Duration::from_secs(10);
/// Also keeps proxies from closing a quiet connection.
const BEAT: Duration = Duration::from_secs(20);
const SILENCE: Duration = Duration::from_secs(60);

/// What a device sends. The first message must be `hello`.
#[derive(Deserialize, ToSchema)]
#[serde(untagged)]
pub enum PartyCommand {
    Basic(Basic),
    Control(Control),
    Host(HostControl),
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = PartyBasicCommand)]
pub enum Basic {
    /// `token` is an access token.
    Hello {
        token: String,
        /// This device plays for a screen. Only its owner can say so.
        #[serde(default)]
        speaker: bool,
    },
    /// Answered with `pong`, to compare clocks. `sent` can be any number.
    Ping { sent: f64 },
    /// The song of this turn has loaded.
    Ready { turn: u64 },
    /// Replaces the queue. Needs control, like the next one.
    Play {
        recording_ids: Vec<String>,
        index: Option<usize>,
        #[serde(default)]
        position_ms: i64,
    },
    /// Adds songs after the current one, or at the end. Everyone may add songs
    /// to the end of a screen's queue.
    Enqueue {
        recording_ids: Vec<String>,
        next: bool,
    },
    /// Only for the host. Invited people see the party or screen, also if it is private.
    Invite { user_ids: Vec<String> },
    /// Leaves with all of this person's devices, or only this one if it is a screen. Just closing the connection
    /// allows coming back within 30 seconds unnoticed.
    Leave,
}

#[derive(Serialize, ToSchema)]
pub struct PartyEntry<'a> {
    id: u32,
    song: &'a Song,
}

/// What a device receives.
#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PartyMessage<'a> {
    State(PartyState),
    /// Sent before the first state that belongs to it
    Queue {
        #[schema(inline)]
        entries: Vec<PartyEntry<'a>>,
    },
    /// `time_ms` is the clock that `since_ms` refers to.
    Pong {
        sent: f64,
        time_ms: i64,
    },
    /// A command was not carried out.
    Refused {
        message: String,
    },
    /// The access token has expired or is wrong.
    Unauthorized,
    /// The party is over, or this person has left it.
    Ended,
}

fn json(message: &PartyMessage) -> String {
    serde_json::to_string(message).expect("messages serialise")
}

#[derive(Clone, Default)]
struct Snapshot {
    queue_version: u64,
    queue: Arc<str>,
    state: Arc<str>,
    ended: bool,
}

/// The one clock that all times in parties refer to.
struct Clock(Instant);

impl Clock {
    fn now(&self) -> i64 {
        self.0.elapsed().as_millis() as i64
    }

    fn instant(&self, ms: i64) -> tokio::time::Instant {
        (self.0 + Duration::from_millis(ms.max(0) as u64)).into()
    }
}

struct Party {
    clock: Arc<Clock>,
    room: Mutex<Room<Song>>,
    snapshot: watch::Sender<Snapshot>,
    changed: Notify,
}

impl Party {
    /// Changes the room, does what is due and tells everyone what is new.
    /// Returns when something is due next.
    fn update<T>(&self, change: impl FnOnce(&mut Room<Song>, i64) -> T) -> (T, Option<i64>) {
        let mut room = self.room.lock().unwrap();
        let now = self.clock.now();
        let result = change(&mut room, now);
        let next = room.tick(now);
        self.snapshot.send_if_modified(|old| {
            let state = json(&PartyMessage::State(room.state()));
            let new_queue = old.queue.is_empty() || old.queue_version != room.queue_version;
            if *old.state == *state && !new_queue && old.ended == room.ended {
                return false;
            }
            if new_queue {
                let entries = room.items.iter().map(|entry| PartyEntry {
                    id: entry.id,
                    song: &entry.song,
                });
                let entries = entries.collect();
                old.queue = json(&PartyMessage::Queue { entries }).into();
                old.queue_version = room.queue_version;
            }
            old.state = state.into();
            old.ended = room.ended;
            true
        });
        (result, next)
    }

    fn change<T>(&self, change: impl FnOnce(&mut Room<Song>, i64) -> T) -> T {
        let (result, _) = self.update(change);
        self.changed.notify_one();
        result
    }

    /// Starts songs, moves on after them and lets people go, at the right time.
    async fn keep_time(&self) {
        loop {
            let (ended, next) = self.update(|room, _| room.ended);
            if ended {
                return;
            }
            let due = async {
                match next {
                    Some(at) => sleep_until(self.clock.instant(at)).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = due => {}
                () = self.changed.notified() => {}
            }
        }
    }
}

pub struct Parties {
    clock: Arc<Clock>,
    open: Mutex<HashMap<String, Arc<Party>>>,
    connections: AtomicU64,
    /// What people play on their own, by account. Locked before `open`.
    heard: Mutex<HashMap<String, Vec<friends::Report>>>,
}

impl Default for Parties {
    fn default() -> Self {
        Self {
            clock: Arc::new(Clock(Instant::now())),
            open: Default::default(),
            connections: AtomicU64::new(1),
            heard: Default::default(),
        }
    }
}

impl Parties {
    fn find(&self, id: &str) -> Option<Arc<Party>> {
        self.open.lock().unwrap().get(id).cloned()
    }

    fn create(self: &Arc<Self>, room: Room<Song>) -> Result<String, ApiError> {
        let mut open = self.open.lock().unwrap();
        // Someone who starts a new party does not come back to one that everyone has left.
        for party in open.values() {
            party.change(|old, _| {
                let same = old.host.id == room.host.id && old.kind == room.kind;
                old.ended |= same && !old.is_running();
            });
        }
        if open.len() >= MAX_PARTIES {
            return Err(ApiError::invalid("Too many parties are running already."));
        }
        let id = Uuid::new_v4().to_string();
        let party = Arc::new(Party {
            room: Mutex::new(room),
            clock: self.clock.clone(),
            snapshot: Default::default(),
            changed: Notify::new(),
        });
        open.insert(id.clone(), party.clone());
        let (parties, key) = (self.clone(), id.clone());
        tokio::spawn(async move {
            party.keep_time().await;
            parties.open.lock().unwrap().remove(&key);
        });
        Ok(id)
    }
}

#[derive(Serialize, ToSchema)]
pub struct PartySummary {
    id: String,
    kind: Kind,
    /// Of a screen
    name: String,
    private: bool,
    /// Whether the host has invited you
    invited: bool,
    host: PartyPerson,
    listeners: usize,
    /// The current song
    song: Option<Song>,
}

/// List running parties and screens
///
/// Leaves out private parties and screens that you are not invited to.
#[utoipa::path(
    get, path = "/parties", operation_id = "listParties", tag = "parties",
    security(("bearer" = [])),
    responses((status = 200, body = Vec<PartySummary>, description = "Those with listeners"))
)]
pub async fn list_parties(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Json<Vec<PartySummary>> {
    let me = &user.account.id;
    let open = state.parties.open.lock().unwrap();
    let mut parties: Vec<_> = open
        .iter()
        .filter_map(|(id, party)| {
            let room = party.room.lock().unwrap();
            (room.is_running() && !room.is_along() && room.may_join(me)).then(|| PartySummary {
                id: id.clone(),
                kind: room.kind,
                name: room.name.clone(),
                private: room.private,
                invited: room.is_invited(me),
                host: room.host.clone(),
                listeners: room.listeners(),
                song: room.current().map(|entry| entry.song.clone()),
            })
        })
        .collect();
    parties.sort_by(|a, b| (&a.host.username, &a.id).cmp(&(&b.host.username, &b.id)));
    Json(parties)
}

#[derive(Default, Deserialize, ToSchema)]
#[serde(default)]
pub struct PartyOptions {
    #[schema(required = false)]
    kind: Kind,
    /// Of a screen
    #[schema(required = false)]
    name: String,
    /// Only invited people see it. Screens always are.
    #[schema(required = false)]
    private: bool,
    /// Account IDs
    #[schema(required = false)]
    invited: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct NewParty {
    id: String,
}

/// Start a party or share a screen
///
/// Connect to it afterwards, to join it as its host. It ends ten minutes after
/// the last person has left, or the screen's device.
#[utoipa::path(
    post, path = "/parties", operation_id = "createParty", tag = "parties",
    security(("bearer" = [])),
    request_body = Option<PartyOptions>,
    responses(
        (status = 200, body = NewParty, description = "Started, without songs"),
        (status = "4XX", body = ErrorBody, description = "Not permitted, or too many parties"),
    )
)]
pub async fn create_party(
    State(state): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> Result<Json<NewParty>, ApiError> {
    let options: Option<PartyOptions> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| ApiError::invalid(format!("Not what a party needs: {error}")))?
    };
    let options = options.unwrap_or_default();
    if options.kind == Kind::Along {
        return Err(ApiError::invalid("Listen along with a friend instead."));
    }
    // A screen only shares someone's own device.
    if options.kind == Kind::Party {
        user.require(Permission::CreateParty)?;
    }
    let mut room = Room::new(person(&user), state.parties.clock.now());
    room.kind = options.kind;
    room.private = options.private;
    if room.is_screen() {
        room.name = text(&options.name, "a name")?;
    }
    room.invite(find_people(&state, &options.invited).await?);
    let id = state.parties.create(room)?;
    Ok(Json(NewParty { id }))
}

/// Unknown and disabled accounts are left out.
async fn find_people(state: &AppState, ids: &[String]) -> Result<Vec<PartyPerson>, ApiError> {
    let people: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, username FROM users WHERE NOT disabled AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::json!(ids).to_string())
    .fetch_all(&state.db)
    .await?;
    let people = people.into_iter();
    Ok(people
        .map(|(id, username)| PartyPerson { id, username })
        .collect())
}

fn person(user: &CurrentUser) -> PartyPerson {
    PartyPerson {
        id: user.account.id.clone(),
        username: user.account.username.clone(),
    }
}

/// Take part in a party, over a WebSocket
///
/// Send `PartyCommand` and receive `PartyMessage`, both as JSON text. The
/// first message must be `hello`, because browsers cannot send headers here.
#[utoipa::path(
    get, path = "/parties/{id}/socket", operation_id = "joinParty", tag = "parties",
    params(("id" = String, Path)),
    responses(
        (status = 101, description = "Connected. If the party is over or not for you, `ended` follows"),
        (status = 422, body = ErrorBody, description = "Not a WebSocket request"),
    )
)]
pub async fn join_party(
    State(state): State<AppState>,
    Path(id): Path<String>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    let upgrade = upgrade.map_err(|rejection| ApiError::invalid(rejection.body_text()))?;
    Ok(upgrade
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            // A closed connection is an ordinary way to leave.
            let _ = take_part(socket, state, id).await;
        }))
}

struct Closed;
type Sender = SplitSink<WebSocket, Message>;

async fn send(to: &mut Sender, text: &str) -> Result<(), Closed> {
    send_message(to, Message::text(text)).await
}

async fn send_message(to: &mut Sender, message: Message) -> Result<(), Closed> {
    match timeout(SEND_WITHIN, to.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Closed),
    }
}

/// Takes the connection out of the party however it ends.
struct Seat {
    party: Arc<Party>,
    connection: u64,
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.party
            .change(|room, now| room.disconnect(self.connection, now));
    }
}

async fn take_part(socket: WebSocket, state: AppState, id: String) -> Result<(), Closed> {
    let (mut sender, mut receiver) = socket.split();
    let first = timeout(HELLO_WITHIN, receiver.next()).await;
    let Ok(Some(Ok(Message::Text(first)))) = first else {
        return Err(Closed);
    };
    let Ok(PartyCommand::Basic(Basic::Hello { token, speaker })) = serde_json::from_str(&first)
    else {
        return Err(Closed);
    };
    let user = match CurrentUser::from_token(&state, &token).await {
        Ok(user) => user,
        Err(ApiError::Unauthorized) => {
            return send(&mut sender, &json(&PartyMessage::Unauthorized)).await;
        }
        Err(_) => return Err(Closed),
    };
    let me = person(&user);
    let party = state.parties.find(&id);
    // Uninvited people do not learn that a private party exists.
    let party = party.filter(|party| party.room.lock().unwrap().may_join(&me.id));
    let Some(party) = party else {
        return send(&mut sender, &json(&PartyMessage::Ended)).await;
    };

    let seat = Seat {
        connection: state.parties.connections.fetch_add(1, Ordering::Relaxed),
        party: party.clone(),
    };
    party.change(|room, _| {
        room.join(me.clone(), seat.connection);
        if speaker {
            room.speak(&me.id, seat.connection);
        }
    });
    let mut snapshots = party.snapshot.subscribe();
    snapshots.mark_changed();
    let mut queue_version = None;
    let mut beat = interval(BEAT);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            _ = snapshots.changed() => {
                let snapshot = snapshots.borrow_and_update().clone();
                if snapshot.ended || !party.room.lock().unwrap().may_join(&me.id) {
                    return send(&mut sender, &json(&PartyMessage::Ended)).await;
                }
                if queue_version != Some(snapshot.queue_version) {
                    queue_version = Some(snapshot.queue_version);
                    send(&mut sender, &snapshot.queue).await?;
                }
                send(&mut sender, &snapshot.state).await?;
            }
            message = receiver.next() => {
                heard = Instant::now();
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => return Err(Closed),
                };
                let reply = match serde_json::from_str(&text) {
                    Ok(PartyCommand::Basic(Basic::Leave)) => {
                        party.change(|room, now| room.leave(&me.id, seat.connection, now));
                        return send(&mut sender, &json(&PartyMessage::Ended)).await;
                    }
                    Ok(command) => run(&state, &seat, &user, command).await,
                    Err(_) => Err(ApiError::invalid("The server does not understand this command.")),
                };
                match reply {
                    Ok(None) => {}
                    Ok(Some(reply)) => send(&mut sender, &json(&reply)).await?,
                    Err(error) => {
                        let message = error.to_string();
                        send(&mut sender, &json(&PartyMessage::Refused { message })).await?;
                    }
                }
            }
            _ = beat.tick() => {
                if heard.elapsed() > SILENCE {
                    return Err(Closed);
                }
                // Signed out or disabled meanwhile
                if let Ok(false) = session::is_active(&state.db, &user.session_id).await {
                    party.change(|room, now| room.leave(&me.id, seat.connection, now));
                    return send(&mut sender, &json(&PartyMessage::Unauthorized)).await;
                }
                send_message(&mut sender, Message::Ping(Default::default())).await?;
            }
        }
    }
}

async fn run(
    state: &AppState,
    seat: &Seat,
    user: &CurrentUser,
    command: PartyCommand,
) -> Result<Option<PartyMessage<'static>>, ApiError> {
    let party = &seat.party;
    let id = &user.account.id;
    match command {
        PartyCommand::Basic(basic) => match basic {
            Basic::Ping { sent } => {
                let time_ms = party.clock.now();
                return Ok(Some(PartyMessage::Pong { sent, time_ms }));
            }
            Basic::Ready { turn } => {
                party.change(|room, now| room.ready(seat.connection, turn, now));
            }
            Basic::Play {
                recording_ids,
                index,
                position_ms,
            } => {
                let songs = find_songs(state, &recording_ids).await?;
                // Songs that are gone move the others along.
                let known: HashSet<_> = songs.iter().map(|(song, _)| &song.recording_id).collect();
                let before = |index| recording_ids.iter().take(index);
                let index =
                    index.map(|index| before(index).filter(|id| known.contains(id)).count());
                party.change(|room, now| {
                    if !room.may_control(id) {
                        return Err(ApiError::Forbidden);
                    }
                    room.play(songs, index, position_ms, now);
                    Ok(())
                })?;
            }
            Basic::Enqueue {
                recording_ids,
                next,
            } => {
                let songs = find_songs(state, &recording_ids).await?;
                party.change(|room, now| {
                    if !room.may_control(id) && (next || !room.may_add(id)) {
                        return Err(ApiError::Forbidden);
                    }
                    check_size(room.items.len() + songs.len())?;
                    room.enqueue(songs, next, now);
                    Ok(())
                })?;
            }
            Basic::Invite { user_ids } => {
                let people = find_people(state, &user_ids).await?;
                party.change(|room, _| {
                    if room.host.id != *id {
                        return Err(ApiError::Forbidden);
                    }
                    room.invite(people);
                    Ok(())
                })?;
            }
            // Leaving is handled by the caller, and a second `hello` changes nothing.
            Basic::Hello { .. } | Basic::Leave => {}
        },
        PartyCommand::Control(control) => party
            .change(|room, now| room.control(id, control, now))
            .map_err(|_| ApiError::Forbidden)?,
        PartyCommand::Host(control) => party
            .change(|room, now| room.host_control(id, control, now))
            .map_err(|_| ApiError::Forbidden)?,
    }
    Ok(None)
}

fn check_size(songs: usize) -> Result<(), ApiError> {
    if songs > MAX_SONGS {
        let message = format!("A party's queue can hold {MAX_SONGS} songs.");
        return Err(ApiError::invalid(message));
    }
    Ok(())
}

/// The songs in the given order, with their length. Unknown ones are left out.
async fn find_songs(state: &AppState, ids: &[String]) -> Result<Vec<(Song, i64)>, ApiError> {
    check_size(ids.len())?;
    let songs: Vec<Song> = sqlx::query_as(AssertSqlSafe(format!(
        "{SONG} JOIN json_each(?) AS wanted ON wanted.value = recordings.id ORDER BY wanted.key"
    )))
    .bind(serde_json::to_string(ids).expect("text serialises"))
    .fetch_all(&state.db)
    .await?;
    let with_length = songs.into_iter().map(|song| {
        // A broken file must not make the queue race ahead.
        let duration = song.audio.duration_ms.max(1_000);
        (song, duration)
    });
    Ok(with_length.collect())
}
