//! What a listening party is doing, as plain data without tasks or sockets.
//! A screen is a party of one device that others only steer.
//! Times are milliseconds on the server's own clock, passed in by the caller.

use std::collections::{BTreeMap, BTreeSet, HashMap};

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
/// How far a report from the person others listen along with may be off before
/// it counts as a jump. Smaller differences come from the way it took.
const TOLERANCE: i64 = 750;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = PartyKind)]
pub enum Kind {
    /// Every device plays along.
    #[default]
    Party,
    /// Only one device of the host plays, such as the one at a television. The
    /// others stay silent and choose the music.
    Screen,
    /// Every device plays along with someone who is not in it and just listens
    /// to music. Nobody else can control it.
    Along,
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
    /// How loud a screen is, from 0 to 1. Parties ignore it.
    Volume {
        level: f64,
    },
}

/// Something that only the host may do.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schema(as = PartyHostControl)]
pub enum HostControl {
    Allow {
        user_id: String,
        allowed: bool,
    },
    AllowEveryone {
        allowed: bool,
    },
    MakeHost {
        user_id: String,
    },
    /// Only invited people see a private party. Those who are in it can stay.
    SetPrivate {
        private: bool,
    },
    /// Also sends the person away from a screen or a private party.
    Uninvite {
        user_id: String,
    },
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
    kind: Kind,
    /// Of a screen
    name: String,
    private: bool,
    invited: Vec<PartyPerson>,
    /// Of a screen, from 0 to 1
    volume: f64,
    /// Whether the device that plays for a screen is connected
    speaker: bool,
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
    pub kind: Kind,
    pub name: String,
    pub private: bool,
    invited: BTreeMap<String, PartyPerson>,
    /// Were in it when it became private
    welcome: BTreeSet<String>,
    volume: f64,
    /// The connection that plays for a screen
    speaker: Option<u64>,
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
    /// When to end because the person others listen along with is gone
    expires: Option<i64>,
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
            kind: Kind::Party,
            name: String::new(),
            private: false,
            invited: BTreeMap::new(),
            welcome: BTreeSet::new(),
            volume: 1.0,
            speaker: None,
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
            expires: None,
            ended: false,
        }
    }

    pub fn state(&self) -> PartyState {
        PartyState {
            kind: self.kind,
            name: self.name.clone(),
            private: self.private,
            invited: self.invited.values().cloned().collect(),
            volume: self.volume,
            speaker: self.speaker.is_some(),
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

    pub fn is_screen(&self) -> bool {
        self.kind == Kind::Screen
    }

    pub fn is_along(&self) -> bool {
        self.kind == Kind::Along
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Whether this person is in it right now.
    pub fn hears(&self, user: &str) -> bool {
        let mut members = self.members.iter();
        members.any(|member| member.person.id == user && !member.connections.is_empty())
    }

    pub fn people(&self) -> Vec<PartyPerson> {
        let members = self.members.iter();
        members.map(|member| member.person.clone()).collect()
    }

    pub fn is_invited(&self, user: &str) -> bool {
        self.invited.contains_key(user)
    }

    pub fn may_join(&self, user: &str) -> bool {
        // Nobody can follow themselves.
        if self.is_along() {
            return self.host.id != user;
        }
        let open = !self.is_screen() && !self.private;
        open || self.host.id == user || self.is_invited(user) || self.welcome.contains(user)
    }

    /// Whether it should be offered to people: there is someone to listen to.
    pub fn is_running(&self) -> bool {
        let present = match self.kind {
            Kind::Party | Kind::Along => !self.members.is_empty(),
            Kind::Screen => self.speaker.is_some(),
        };
        present && !self.ended
    }

    pub fn invite(&mut self, people: Vec<PartyPerson>) {
        let people = people
            .into_iter()
            .filter(|person| person.id != self.host.id);
        let people: Vec<_> = people.map(|person| (person.id.clone(), person)).collect();
        self.invited.extend(people);
    }

    /// Makes one connection the only one that plays, if it belongs to the host.
    pub fn speak(&mut self, user: &str, connection: u64) {
        if self.is_screen() && self.host.id == user {
            self.speaker = Some(connection);
            self.empty_since = None;
        }
    }

    pub fn join(&mut self, person: PartyPerson, connection: u64) {
        if !self.is_screen() {
            self.empty_since = None;
        }
        let known = |member: &&mut Member| member.person.id == person.id;
        if let Some(member) = self.members.iter_mut().find(known) {
            member.connections.insert(connection, 0);
            member.gone_since = None;
        } else {
            // Nobody was left to take over when the host went.
            if !self.is_screen() && !self.is_here(&self.host.id) && self.may_control(&person.id) {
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
        if self.speaker == Some(connection) {
            self.speaker = None;
            self.empty_since = Some(now);
        }
        for member in &mut self.members {
            if member.connections.remove(&connection).is_some() && member.connections.is_empty() {
                member.gone_since = Some(now);
            }
        }
        self.start_if_ready(now);
    }

    /// Leaves with every device, or with this one if they only steer a screen.
    pub fn leave(&mut self, user: &str, connection: u64, now: i64) {
        if self.is_screen() {
            self.disconnect(connection, now);
            self.members
                .retain(|member| member.person.id != user || !member.connections.is_empty());
            return;
        }
        self.remove(user, now);
    }

    fn remove(&mut self, user: &str, now: i64) {
        self.members.retain(|member| member.person.id != user);
        self.after_leaving(now);
    }

    fn after_leaving(&mut self, now: i64) {
        // It goes on without people.
        if self.is_screen() {
            return;
        }
        if self.members.is_empty() {
            self.empty_since.get_or_insert(now);
        }
        // The one who leads it never was here.
        if self.is_along() {
            return;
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
        self.welcome.insert(self.host.id.clone());
        self.host = person;
    }

    pub fn may_control(&self, user: &str) -> bool {
        self.everyone_controls || self.host.id == user || self.controllers.contains(user)
    }

    /// Everyone who is let in may add songs to the end of a screen's queue.
    pub fn may_add(&self, user: &str) -> bool {
        self.may_control(user) || (self.is_screen() && self.may_join(user))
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
            HostControl::SetPrivate { private } => {
                self.private = private;
                if private {
                    let here = self.members.iter().map(|member| member.person.id.clone());
                    self.welcome.extend(here);
                }
            }
            HostControl::Uninvite { user_id } => {
                self.invited.remove(&user_id);
                self.welcome.remove(&user_id);
                if !self.may_join(&user_id) {
                    self.controllers.remove(&user_id);
                    self.remove(&user_id, now);
                }
            }
            // A screen belongs to the person whose device it is.
            HostControl::MakeHost { .. } if self.is_screen() => {}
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
        let mut connections = self.members.iter().flat_map(|m| &m.connections);
        let ready = |turn: &u64| *turn == self.turn;
        let ready = match self.kind {
            Kind::Party => {
                let connected = connections.clone().next().is_some();
                connected && connections.all(|(_, turn)| ready(turn))
            }
            // The music has started already.
            Kind::Along => return,
            Kind::Screen => connections.any(|(id, turn)| Some(*id) == self.speaker && ready(turn)),
        };
        if self
            .waiting
            .is_some_and(|deadline| ready || now >= deadline)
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
        if self.expires.is_some_and(|at| now >= at) {
            self.ended = true;
        }
        // Nobody hears a screen that has gone.
        if self.lost_speaker().is_some_and(|at| now >= at) {
            self.pause(now);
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
            .chain(self.expires)
            .chain(self.lost_speaker())
            .chain(self.waiting)
            .chain(self.song_end())
            .min()
    }

    /// When to pause because the screen's device did not come back
    fn lost_speaker(&self) -> Option<i64> {
        let gone = self
            .empty_since
            .filter(|_| self.is_screen() && self.playing);
        gone.map(|since| since + GRACE)
    }

    fn song_end(&self) -> Option<i64> {
        let entry = self
            .current()
            // Listening along, someone else's player decides what follows.
            .filter(|_| self.playing && self.waiting.is_none() && !self.is_along())?;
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

    /// Follows what someone else's player does: `songs` are its current song and
    /// those after it. `expires` is when to give up without hearing more.
    pub fn mirror(
        &mut self,
        songs: Vec<(S, i64)>,
        same: impl Fn(&S, &S) -> bool,
        position: i64,
        playing: bool,
        expires: i64,
        now: i64,
    ) {
        self.expires = Some(expires);
        let expected = self.position_at(now);
        let current = self.current().map(|entry| entry.id);
        let before: Vec<_> = self.items.iter().map(|entry| entry.id).collect();
        // Songs that were announced keep their entry, so that players know them again.
        let mut old = std::mem::take(&mut self.items);
        for (song, duration) in songs {
            let known = old.iter().position(|entry| same(&entry.song, &song));
            let id = match known {
                Some(index) => old.remove(index).id,
                None => {
                    self.next_entry += 1;
                    self.next_entry - 1
                }
            };
            self.items.push(Entry { id, duration, song });
        }
        self.index = 0;
        self.original = self.items.iter().map(|entry| entry.id).collect();
        if self.original != before {
            self.queue_version += 1;
        }
        let went_on = current == self.original.first().copied() && playing == self.playing;
        if went_on && (position - expected).abs() <= TOLERANCE {
            return;
        }
        self.position = position;
        self.since = now;
        self.playing = playing;
        self.turn += 1;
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
            Control::Volume { level } => {
                if level.is_finite() {
                    self.volume = level.clamp(0.0, 1.0);
                }
            }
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
    fn listening_along_mirrors_someone_who_is_not_there() {
        let mut room = Room::new(person("ana"), 0);
        room.kind = Kind::Along;
        let report = |room: &mut Room<char>, songs: &str, position, playing, now| {
            let songs = songs.chars().map(|song| (song, 10_000)).collect();
            room.mirror(songs, |a, b| a == b, position, playing, now + 70_000, now);
        };
        report(&mut room, "ab", 4_000, true, 0);
        room.join(person("ben"), 1);
        room.tick(0);
        // Nobody is waited for.
        assert!(!room.state().waiting);
        assert_eq!((playing(&room), room.position_at(1_000)), ('a', 5_000));
        assert!(!room.may_control("ben") && !room.may_add("ben") && !room.may_join("ana"));
        assert_eq!(room.host.id, "ana");

        // A report that took a moment changes nothing, a jump does.
        let turn = room.turn;
        report(&mut room, "ab", 5_500, true, 2_000);
        assert_eq!((room.turn, room.position_at(2_000)), (turn, 6_000));
        report(&mut room, "ab", 1_000, true, 2_000);
        assert_eq!((room.turn, room.position_at(2_000)), (turn + 1, 1_000));

        // It waits at the end for what comes next, which keeps its place.
        room.tick(15_000);
        assert_eq!((playing(&room), room.position_at(15_000)), ('a', 10_000));
        let next = room.items[1].id;
        report(&mut room, "bc", 0, true, 15_000);
        assert_eq!((playing(&room), room.items[0].id), ('b', next));
        // The same song twice in a row starts again.
        report(&mut room, "bb", 0, true, 25_000);
        report(&mut room, "bb", 0, true, 35_000);
        assert_eq!(room.position_at(35_000), 0);

        report(&mut room, "bb", 3_000, false, 38_000);
        assert_eq!((room.playing, room.position_at(50_000)), (false, 3_000));
        // Others can come and go.
        room.join(person("eve"), 2);
        room.leave("ben", 1, 51_000);
        assert_eq!((room.host.id.as_str(), room.ended), ("ana", false));
        room.tick(38_000 + 70_000);
        assert!(room.ended);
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
        room.leave("ana", 1, 200 + LEAD + 2_000);
        assert_eq!((room.playing, room.position), (false, 2_000));
        room.join(person("ana"), 3);
        room.control("ana", Control::Resume, 5_000).unwrap();
        assert_eq!(room.host.id, "ana");
        room.leave("ana", 3, 6_000);
        room.leave("ben", 2, 6_000);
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

    /// Ana's television is connection 1 and her phone 2. Ben is invited.
    fn screen() -> Room<char> {
        let mut room = Room::new(person("ana"), 0);
        room.kind = Kind::Screen;
        room.invite(vec![person("ben")]);
        room.join(person("ana"), 1);
        room.speak("ana", 1);
        room.join(person("ana"), 2);
        room.join(person("ben"), 3);
        room.play(vec![('a', 60_000), ('b', 60_000)], Some(0), 0, 0);
        room
    }

    #[test]
    fn only_the_speaker_of_a_screen_matters() {
        let mut room = screen();
        room.ready(2, 1, 10);
        assert!(room.state().waiting);
        room.speak("ben", 3);
        room.ready(3, 1, 20);
        assert!(room.state().waiting, "only the owner has a screen");
        room.ready(1, 1, 100);
        assert!(!room.state().waiting);
        // Phones come and go. Even without any, the music goes on.
        room.leave("ana", 2, 200);
        room.leave("ben", 3, 200);
        room.tick(50_000);
        assert!(room.playing && room.is_running());
        assert_eq!(room.host.id, "ana");

        room.disconnect(1, 50_000);
        assert!(!room.is_running());
        assert_eq!(room.tick(50_001), Some(60_000 + 100 + LEAD));
        room.tick(50_000 + GRACE);
        assert!(!room.playing && !room.ended);
        room.join(person("ana"), 4);
        room.speak("ana", 4);
        assert!(room.is_running());
        room.disconnect(4, 90_000);
        room.tick(90_000 + EMPTY);
        assert!(room.ended);
    }

    #[test]
    fn guests_of_a_screen_add_songs_and_leave_when_uninvited() {
        let mut room = screen();
        assert!(room.may_add("ben") && !room.may_control("ben"));
        assert!(!room.may_join("eva") && !room.may_add("eva"));
        let volume = |level| Control::Volume { level };
        assert!(room.control("ben", volume(0.2), 0).is_err());
        room.control("ana", volume(7.0), 0).unwrap();
        assert_eq!(room.volume, 1.0);
        let user_id = "ben".to_owned();
        room.host_control("ana", HostControl::MakeHost { user_id }, 0)
            .unwrap();
        assert_eq!(room.host.id, "ana");
        let user_id = "ben".to_owned();
        room.host_control("ana", HostControl::Uninvite { user_id }, 0)
            .unwrap();
        assert!(!room.may_join("ben"));
        assert_eq!(room.members.len(), 1);
    }

    #[test]
    fn a_private_party_keeps_who_is_in_it() {
        let mut room = started();
        assert!(room.may_join("eva"));
        room.host_control("ana", HostControl::SetPrivate { private: true }, 0)
            .unwrap();
        assert!(room.may_join("ben") && !room.may_join("eva"));
        room.invite(vec![person("eva"), person("ana")]);
        assert!(room.is_invited("eva") && !room.is_invited("ana"));
        // Someone who hands over the party can still come back.
        let user_id = "ben".to_owned();
        room.host_control("ana", HostControl::MakeHost { user_id }, 0)
            .unwrap();
        room.leave("ana", 1, 0);
        assert!(room.may_join("ana"));
    }
}
