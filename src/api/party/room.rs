//! What a listening party is doing, as plain data without tasks or sockets.
//! Times are milliseconds on the server's own clock, passed in by the caller.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// How long the others wait for someone whose song has not loaded yet.
const PATIENCE: i64 = 3_000;
/// Between announcing a start and starting, so that everyone has heard about it.
const LEAD: i64 = 400;
/// The same between songs, where nobody is asked whether they are ready.
const GAP: i64 = 500;
/// A lost connection within this time goes unnoticed by the others.
const GRACE: i64 = 30_000;
/// How long a party without anyone stays open.
const EMPTY: i64 = 10 * 60_000;
/// Further into a song than this, "previous" returns to its start.
const RESTART_AFTER: i64 = 3_000;
pub const MAX_SONGS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = PartyLoop)]
pub enum Loop {
    #[default]
    Off,
    All,
    One,
}

/// Something that only people in control may do. `entry` identifies a place in
/// the queue, because the same song can be queued twice.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = PartyControl)]
pub enum Control {
    Resume,
    Pause,
    Jump {
        entry: u32,
    },
    /// Next or previous song. Ignored unless `entry` is still the current one,
    /// so that two people pressing at once do not skip two songs.
    Skip {
        entry: u32,
        back: bool,
    },
    Seek {
        entry: u32,
        position_ms: i64,
    },
    Move {
        entry: u32,
        to: usize,
    },
    Remove {
        entries: Vec<u32>,
    },
    Shuffle {
        on: bool,
    },
    Loop {
        mode: Loop,
    },
}

/// Something that only the host may do.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = PartyHostControl)]
pub enum HostControl {
    Allow { user_id: String, allowed: bool },
    AllowEveryone { allowed: bool },
    MakeHost { user_id: String },
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PartyPerson {
    pub id: String,
    pub username: String,
}

#[derive(Serialize, ToSchema)]
pub struct PartyMember {
    #[serde(flatten)]
    person: PartyPerson,
    can_control: bool,
    /// False while the connection is lost
    connected: bool,
}

/// Everything but the queue. While `playing` and not `waiting`, the song was
/// at `position_ms` at the time `since_ms`, which can be slightly ahead.
#[derive(Serialize, ToSchema)]
pub struct PartyState {
    host: PartyPerson,
    members: Vec<PartyMember>,
    everyone_controls: bool,
    /// The current place in the queue
    entry: Option<u32>,
    playing: bool,
    /// About to start, once everyone has loaded the song and sent `ready`
    waiting: bool,
    position_ms: i64,
    since_ms: i64,
    /// Changes with every new start or jump
    turn: u64,
    shuffle: bool,
    #[serde(rename = "loop")]
    looping: Loop,
}

pub struct Entry<S> {
    pub id: u32,
    duration: i64,
    pub song: S,
}

struct Member {
    person: PartyPerson,
    /// Each open connection, with the last turn it was ready for
    connections: HashMap<u64, u64>,
    gone_since: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NotAllowed;

pub struct Room<S> {
    pub host: PartyPerson,
    members: Vec<Member>,
    everyone_controls: bool,
    controllers: BTreeSet<String>,
    /// In playing order
    pub items: Vec<Entry<S>>,
    /// The order without shuffle
    original: Vec<u32>,
    index: usize,
    /// Changes with `items`
    pub queue_version: u64,
    next_entry: u32,
    shuffle: bool,
    looping: Loop,
    playing: bool,
    /// When to stop waiting for people who are not ready
    waiting: Option<i64>,
    position: i64,
    since: i64,
    turn: u64,
    empty_since: Option<i64>,
    pub ended: bool,
}

fn mix<T>(items: &mut [T]) {
    for i in (1..items.len()).rev() {
        items.swap(i, random(i + 1));
    }
}

fn random(below: usize) -> usize {
    getrandom::u32().expect("the system has random numbers") as usize % below
}

impl<S> Room<S> {
    pub fn new(host: PartyPerson, now: i64) -> Self {
        Self {
            host,
            members: Vec::new(),
            everyone_controls: false,
            controllers: BTreeSet::new(),
            items: Vec::new(),
            original: Vec::new(),
            index: 0,
            queue_version: 0,
            next_entry: 1,
            shuffle: false,
            looping: Loop::Off,
            playing: false,
            waiting: None,
            position: 0,
            since: now,
            turn: 0,
            empty_since: Some(now),
            ended: false,
        }
    }

    pub fn state(&self) -> PartyState {
        PartyState {
            host: self.host.clone(),
            members: self
                .members
                .iter()
                .map(|member| PartyMember {
                    can_control: self.may_control(&member.person.id),
                    connected: !member.connections.is_empty(),
                    person: member.person.clone(),
                })
                .collect(),
            everyone_controls: self.everyone_controls,
            entry: self.current().map(|entry| entry.id),
            playing: self.playing,
            waiting: self.waiting.is_some(),
            position_ms: self.position,
            since_ms: self.since,
            turn: self.turn,
            shuffle: self.shuffle,
            looping: self.looping,
        }
    }

    pub fn current(&self) -> Option<&Entry<S>> {
        self.items.get(self.index)
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub fn listeners(&self) -> usize {
        self.members.len()
    }

    fn position_at(&self, now: i64) -> i64 {
        let duration = self.current().map_or(0, |entry| entry.duration);
        let passed = if self.playing && self.waiting.is_none() {
            (now - self.since).max(0)
        } else {
            0
        };
        (self.position + passed).clamp(0, duration)
    }

    // People

    pub fn join(&mut self, person: PartyPerson, connection: u64) {
        self.empty_since = None;
        let known = |member: &&mut Member| member.person.id == person.id;
        if let Some(member) = self.members.iter_mut().find(known) {
            member.connections.insert(connection, 0);
            member.gone_since = None;
        } else {
            // Nobody was left to take over when the host went.
            if !self.is_here(&self.host.id) && self.may_control(&person.id) {
                self.make_host(person.clone());
            }
            self.members.push(Member {
                person,
                connections: HashMap::from([(connection, 0)]),
                gone_since: None,
            });
        }
    }

    pub fn disconnect(&mut self, connection: u64, now: i64) {
        for member in &mut self.members {
            if member.connections.remove(&connection).is_some() && member.connections.is_empty() {
                member.gone_since = Some(now);
            }
        }
        self.start_if_ready(now);
    }

    /// Leaves with every device.
    pub fn leave(&mut self, user: &str, now: i64) {
        self.members.retain(|member| member.person.id != user);
        self.after_leaving(now);
    }

    fn after_leaving(&mut self, now: i64) {
        if self.members.is_empty() {
            self.empty_since.get_or_insert(now);
        }
        if !self.is_here(&self.host.id) {
            let next = self
                .members
                .iter()
                .filter(|member| self.may_control(&member.person.id))
                .max_by_key(|member| !member.connections.is_empty());
            match next.map(|member| member.person.clone()) {
                Some(person) => self.make_host(person),
                None => self.pause(now),
            }
        }
        self.start_if_ready(now);
    }

    fn is_here(&self, user: &str) -> bool {
        self.members.iter().any(|member| member.person.id == user)
    }

    /// The old host can still choose the music.
    fn make_host(&mut self, person: PartyPerson) {
        self.controllers.insert(self.host.id.clone());
        self.host = person;
    }

    pub fn may_control(&self, user: &str) -> bool {
        self.everyone_controls || self.host.id == user || self.controllers.contains(user)
    }

    pub fn host_control(
        &mut self,
        user: &str,
        control: HostControl,
        now: i64,
    ) -> Result<(), NotAllowed> {
        if self.host.id != user {
            return Err(NotAllowed);
        }
        match control {
            HostControl::Allow { user_id, allowed } => {
                if allowed {
                    self.controllers.insert(user_id);
                } else {
                    self.controllers.remove(&user_id);
                }
            }
            HostControl::AllowEveryone { allowed } => self.everyone_controls = allowed,
            HostControl::MakeHost { user_id } => {
                let found = self.members.iter().find(|m| m.person.id == user_id);
                if let Some(person) = found.map(|member| member.person.clone()) {
                    self.make_host(person);
                }
            }
            HostControl::End => {
                self.pause(now);
                self.ended = true;
            }
        }
        Ok(())
    }

    // Playback

    /// Goes to a place in a song and plays it once everyone is ready.
    fn start(&mut self, index: usize, position: i64, now: i64) {
        self.index = index;
        self.position = position;
        self.since = now;
        self.turn += 1;
        self.playing = !self.items.is_empty();
        self.waiting = self.playing.then_some(now + PATIENCE);
        self.start_if_ready(now);
    }

    fn pause(&mut self, now: i64) {
        self.position = self.position_at(now);
        self.since = now;
        self.playing = false;
        self.waiting = None;
    }

    pub fn ready(&mut self, connection: u64, turn: u64, now: i64) {
        for member in &mut self.members {
            if let Some(known) = member.connections.get_mut(&connection) {
                *known = turn;
            }
        }
        self.start_if_ready(now);
    }

    fn start_if_ready(&mut self, now: i64) {
        let mut turns = self.members.iter().flat_map(|m| m.connections.values());
        let everyone = turns.all(|turn| *turn == self.turn);
        let connected = self.members.iter().any(|m| !m.connections.is_empty());
        if self
            .waiting
            .is_some_and(|deadline| (everyone && connected) || now >= deadline)
        {
            self.waiting = None;
            self.since = now + LEAD;
        }
    }

    /// Does what is due, and returns when to look again.
    pub fn tick(&mut self, now: i64) -> Option<i64> {
        let before = self.members.len();
        self.members
            .retain(|member| member.gone_since.is_none_or(|since| now < since + GRACE));
        if self.members.len() < before {
            self.after_leaving(now);
        }
        if self.empty_since.is_some_and(|since| now >= since + EMPTY) {
            self.ended = true;
        }
        self.start_if_ready(now);
        if self.song_end().is_some_and(|end| now >= end) {
            if self.advance() {
                self.position = 0;
                self.since = now + GAP;
                self.turn += 1;
            } else {
                self.playing = false;
                self.position = 0;
                self.since = now;
            }
        }
        let members = self.members.iter();
        members
            .filter_map(|member| member.gone_since.map(|since| since + GRACE))
            .chain(self.empty_since.map(|since| since + EMPTY))
            .chain(self.waiting)
            .chain(self.song_end())
            .min()
    }

    fn song_end(&self) -> Option<i64> {
        let entry = self
            .current()
            .filter(|_| self.playing && self.waiting.is_none())?;
        Some(self.since + entry.duration - self.position)
    }

    /// Moves on after a song has ended. False at the end of the queue.
    fn advance(&mut self) -> bool {
        self.looping == Loop::One || self.go_to_next()
    }

    fn go_to_next(&mut self) -> bool {
        if self.index + 1 < self.items.len() {
            self.index += 1;
            return true;
        }
        if self.looping == Loop::Off || self.items.is_empty() {
            return false;
        }
        if self.shuffle && self.items.len() > 1 {
            // A new order each round, without the same song twice in a row.
            let last = self.items[self.index].id;
            mix(&mut self.items);
            if self.items[0].id == last {
                self.items.rotate_left(1);
            }
            self.queue_version += 1;
        }
        self.index = 0;
        true
    }

    // The queue

    fn entries(&mut self, songs: Vec<(S, i64)>) -> Vec<Entry<S>> {
        self.queue_version += 1;
        songs
            .into_iter()
            .map(|(song, duration)| {
                let id = self.next_entry;
                self.next_entry += 1;
                Entry { id, duration, song }
            })
            .collect()
    }

    /// Replaces the queue. Without an index it starts at the beginning, or
    /// anywhere when shuffling.
    pub fn play(&mut self, songs: Vec<(S, i64)>, index: Option<usize>, position: i64, now: i64) {
        if songs.is_empty() {
            return;
        }
        let last = songs.len() - 1;
        self.items = self.entries(songs);
        self.original = self.items.iter().map(|entry| entry.id).collect();
        let mut index = index.unwrap_or(0).min(last);
        if self.shuffle {
            index = self.shuffle_from(index);
        }
        let position = position.clamp(0, self.items[index].duration);
        self.start(index, position, now);
    }

    /// Puts one entry first and mixes the others behind it.
    fn shuffle_from(&mut self, index: usize) -> usize {
        self.items.swap(0, index);
        mix(&mut self.items[1..]);
        0
    }

    pub fn enqueue(&mut self, songs: Vec<(S, i64)>, next: bool, now: i64) {
        if self.items.is_empty() {
            return self.play(songs, Some(0), 0, now);
        }
        let added = self.entries(songs);
        let ids: Vec<_> = added.iter().map(|entry| entry.id).collect();
        let current = self.items[self.index].id;
        let place = self.original.iter().position(|id| *id == current);
        let (at, original_at) = match place {
            Some(place) if next => (self.index + 1, place + 1),
            _ => (self.items.len(), self.original.len()),
        };
        self.items.splice(at..at, added);
        self.original.splice(original_at..original_at, ids);
    }

    fn find(&self, entry: u32) -> Option<usize> {
        self.items.iter().position(|item| item.id == entry)
    }

    pub fn control(&mut self, user: &str, control: Control, now: i64) -> Result<(), NotAllowed> {
        if !self.may_control(user) {
            return Err(NotAllowed);
        }
        let current = self.current().map(|entry| entry.id);
        match control {
            Control::Resume if !self.playing => self.start(self.index, self.position, now),
            Control::Resume => {}
            Control::Pause => self.pause(now),
            Control::Jump { entry } => {
                if let Some(index) = self.find(entry) {
                    self.start(index, 0, now);
                }
            }
            Control::Skip { entry, .. } | Control::Seek { entry, .. } if current != Some(entry) => {
            }
            Control::Skip { back: false, .. } => {
                if self.go_to_next() {
                    self.start(self.index, 0, now);
                }
            }
            Control::Skip { .. } => {
                let restart = self.position_at(now) > RESTART_AFTER;
                let index = match self.index {
                    index if restart => index,
                    0 if self.looping != Loop::Off => self.items.len() - 1,
                    index => index.saturating_sub(1),
                };
                self.start(index, 0, now);
            }
            Control::Seek { position_ms, .. } => {
                let position = position_ms.clamp(0, self.items[self.index].duration);
                if self.playing {
                    self.start(self.index, position, now);
                } else {
                    self.position = position;
                    self.turn += 1;
                }
            }
            Control::Move { entry, to } => {
                if let Some(from) = self.find(entry) {
                    let item = self.items.remove(from);
                    self.items.insert(to.min(self.items.len()), item);
                    if !self.shuffle {
                        self.original = self.items.iter().map(|entry| entry.id).collect();
                    }
                    self.keep_current(current);
                }
            }
            Control::Remove { entries } => {
                // The current song stays, so that the music goes on.
                let keep = |id: u32| Some(id) == current || !entries.contains(&id);
                self.items.retain(|entry| keep(entry.id));
                self.original.retain(|id| keep(*id));
                self.keep_current(current);
            }
            Control::Shuffle { on } if on != self.shuffle => {
                self.shuffle = on;
                if on && !self.items.is_empty() {
                    self.shuffle_from(self.index);
                } else {
                    let order: HashMap<_, _> = self.original.iter().zip(0..).collect();
                    self.items.sort_by_key(|entry| order.get(&entry.id));
                }
                self.keep_current(current);
            }
            Control::Shuffle { .. } => {}
            Control::Loop { mode } => self.looping = mode,
        }
        Ok(())
    }

    /// After the queue changed around the current song.
    fn keep_current(&mut self, current: Option<u32>) {
        self.index = current.and_then(|id| self.find(id)).unwrap_or(0);
        self.queue_version += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(id: &str) -> PartyPerson {
        PartyPerson {
            id: id.into(),
            username: id.into(),
        }
    }

    /// Ana hosts and Ben listens to four songs of 10 seconds, from time 0.
    fn room() -> Room<char> {
        let mut room = Room::new(person("ana"), 0);
        room.join(person("ana"), 1);
        room.join(person("ben"), 2);
        let songs = "abcd".chars().map(|song| (song, 10_000)).collect();
        room.play(songs, Some(0), 0, 0);
        room
    }

    fn started() -> Room<char> {
        let mut room = room();
        room.ready(1, 1, 100);
        room.ready(2, 1, 200);
        room
    }

    fn songs(room: &Room<char>) -> String {
        room.items.iter().map(|entry| entry.song).collect()
    }

    fn playing(room: &Room<char>) -> char {
        room.current().unwrap().song
    }

    #[test]
    fn a_song_starts_once_everyone_is_ready_or_after_a_while() {
        let mut room = room();
        room.ready(1, 1, 100);
        assert!(room.state().waiting);
        assert_eq!(room.tick(100), Some(PATIENCE));
        room.ready(2, 1, 200);
        assert_eq!((room.state().waiting, room.since), (false, 200 + LEAD));
        assert_eq!(room.position_at(200), 0);
        assert_eq!(room.position_at(1200 + LEAD), 1000);

        room.control("ana", Control::Jump { entry: 3 }, 2000)
            .unwrap();
        room.ready(1, 2, 2100);
        // Being ready for an older song does not count.
        room.ready(2, 1, 2100);
        room.tick(2000 + PATIENCE - 1);
        assert!(room.state().waiting);
        room.tick(2000 + PATIENCE);
        assert!(!room.state().waiting);
        assert_eq!(playing(&room), 'c');
    }

    #[test]
    fn a_lost_connection_does_not_hold_up_the_others() {
        let mut room = room();
        room.ready(1, 1, 100);
        room.disconnect(2, 300);
        assert!(!room.state().waiting);
    }

    #[test]
    fn songs_follow_each_other() {
        let mut room = started();
        let end = 200 + LEAD + 10_000;
        assert_eq!(room.tick(end - 1), Some(end));
        assert_eq!(playing(&room), 'a');
        assert_eq!(room.tick(end), Some(end + GAP + 10_000));
        assert_eq!((playing(&room), room.since), ('b', end + GAP));

        room.control("ana", Control::Loop { mode: Loop::One }, end)
            .unwrap();
        let end = end + GAP + 10_000;
        room.tick(end);
        assert_eq!(playing(&room), 'b');

        room.control("ana", Control::Loop { mode: Loop::Off }, end)
            .unwrap();
        for _ in 0..3 {
            let next = room.tick(room.since).unwrap();
            room.tick(next);
        }
        assert_eq!(
            (playing(&room), room.playing, room.position),
            ('d', false, 0)
        );

        room.control("ana", Control::Loop { mode: Loop::All }, end)
            .unwrap();
        room.control(
            "ana",
            Control::Skip {
                entry: 4,
                back: false,
            },
            end,
        )
        .unwrap();
        assert_eq!(playing(&room), 'a');
    }

    #[test]
    fn pausing_and_seeking_keep_the_position() {
        let mut room = started();
        let at = 200 + LEAD + 4_000;
        room.control("ana", Control::Pause, at).unwrap();
        assert_eq!((room.position, room.playing), (4_000, false));
        room.control(
            "ana",
            Control::Seek {
                entry: 1,
                position_ms: 99_000,
            },
            at,
        )
        .unwrap();
        assert_eq!((room.position, room.playing), (10_000, false));
        room.control(
            "ana",
            Control::Seek {
                entry: 1,
                position_ms: 7_000,
            },
            at,
        )
        .unwrap();
        room.control("ana", Control::Resume, at).unwrap();
        assert!(room.state().waiting);
        assert_eq!(room.position_at(at + 1_000), 7_000);
        // Late in a song, back means its start.
        room.control(
            "ana",
            Control::Skip {
                entry: 1,
                back: true,
            },
            at,
        )
        .unwrap();
        assert_eq!((playing(&room), room.position), ('a', 0));
        // Someone else had skipped already.
        room.control(
            "ana",
            Control::Skip {
                entry: 9,
                back: false,
            },
            at,
        )
        .unwrap();
        assert_eq!(playing(&room), 'a');
    }

    #[test]
    fn the_queue_changes_around_the_current_song() {
        let mut room = started();
        let mut control = |control| {
            room.control("ana", control, 0).unwrap();
            assert_eq!(playing(&room), 'a');
            songs(&room)
        };
        assert_eq!(control(Control::Move { entry: 4, to: 0 }), "dabc");
        assert_eq!(
            control(Control::Remove {
                entries: vec![1, 2]
            }),
            "dac"
        );
        let shuffled = control(Control::Shuffle { on: true });
        assert!(shuffled.starts_with('a'), "{shuffled}");
        assert_eq!(control(Control::Shuffle { on: false }), "dac");
        room.enqueue(vec![('x', 1)], true, 0);
        room.enqueue(vec![('y', 1)], false, 0);
        assert_eq!(songs(&room), "daxcy");
        room.control("ana", Control::Shuffle { on: true }, 0)
            .unwrap();
        room.enqueue(vec![('z', 1)], true, 0);
        assert_eq!(&songs(&room)[..2], "az");
        room.control("ana", Control::Shuffle { on: false }, 0)
            .unwrap();
        assert_eq!(songs(&room), "dazxcy");
    }

    #[test]
    fn the_host_decides_who_controls() {
        let mut room = started();
        assert_eq!(room.control("ben", Control::Pause, 0), Err(NotAllowed));
        let everyone = HostControl::AllowEveryone { allowed: true };
        assert_eq!(
            room.host_control("ben", everyone.clone(), 0),
            Err(NotAllowed)
        );
        room.host_control("ana", everyone, 0).unwrap();
        assert!(room.may_control("ben"));
        let nobody = HostControl::AllowEveryone { allowed: false };
        room.host_control("ana", nobody, 0).unwrap();
        assert!(!room.may_control("ben"));
        let host = HostControl::MakeHost {
            user_id: "ben".into(),
        };
        room.host_control("ana", host, 0).unwrap();
        assert_eq!(room.host.id, "ben");
        assert!(room.may_control("ana"));
        room.host_control("ben", HostControl::End, 0).unwrap();
        assert!(room.ended);
    }

    #[test]
    fn someone_permitted_takes_over_from_a_host_who_leaves() {
        let mut room = started();
        let allow = HostControl::Allow {
            user_id: "ben".into(),
            allowed: true,
        };
        room.host_control("ana", allow, 0).unwrap();
        room.disconnect(1, 1_000);
        room.tick(1_000 + GRACE - 1);
        assert_eq!(room.host.id, "ana");
        room.tick(1_000 + GRACE);
        assert_eq!((room.host.id.as_str(), room.listeners()), ("ben", 1));
    }

    #[test]
    fn music_pauses_when_nobody_can_control_it() {
        let mut room = started();
        room.leave("ana", 200 + LEAD + 2_000);
        assert_eq!((room.playing, room.position), (false, 2_000));
        room.join(person("ana"), 3);
        room.control("ana", Control::Resume, 5_000).unwrap();
        assert_eq!(room.host.id, "ana");
        room.leave("ana", 6_000);
        room.leave("ben", 6_000);
        assert_eq!(room.tick(6_000), Some(6_000 + EMPTY));
        room.tick(6_000 + EMPTY);
        assert!(room.ended);
    }

    #[test]
    fn a_shuffled_queue_is_mixed_again_each_round() {
        let mut room = started();
        room.control("ana", Control::Shuffle { on: true }, 0)
            .unwrap();
        room.control("ana", Control::Loop { mode: Loop::All }, 0)
            .unwrap();
        for _ in 0..50 {
            let entry = room.current().unwrap().id;
            room.control("ana", Control::Skip { entry, back: false }, 0)
                .unwrap();
            assert_ne!(room.current().unwrap().id, entry);
            assert_eq!(room.items.len(), 4);
        }
    }
}
