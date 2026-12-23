//! Audio and video calls in chat conversations and meeting rooms.
//!
//! A call belongs to a place: a conversation (its id) or a meeting room
//! (its id, negated). Guests in meeting rooms get negative ids of their own
//! and wait in the room's lobby until someone in the call lets them in.
//!
//! Browsers talk to each other directly over WebRTC (one connection between
//! every two people in a call); the server only keeps track of who is in a
//! call and passes the connection messages (offers, answers, ICE candidates)
//! between them. Calls live in memory: a restart ends them. Someone whose
//! browser stops asking for news for [`GONE_AFTER`] seconds is taken out of
//! the call.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// Seconds without a request after which someone has left a call.
pub const GONE_AFTER: i64 = 60;
/// Most people in one call (every two of them are connected directly).
pub const MAX_IN_CALL: usize = 16;
/// Seconds a call rings unanswered unless the Admin Center says otherwise.
pub const RING_SECONDS: i64 = 30;
/// Groups up to this size ring everyone; larger ones join from the conversation.
pub const RING_UP_TO: usize = 8;
/// Most messages kept for someone who isn't asking for them.
const MAX_WAITING: usize = 300;
/// Seconds a message waits to be picked up.
const KEEP_SIGNAL: i64 = 120;
/// Most guests known at once, and in one room (so whoever has the link of
/// one room can't use up the places of all others).
const MAX_GUESTS: usize = 2_000;
const MAX_GUESTS_HERE: usize = 400;
/// Seconds before the people in a call hear again of a guest who still waits.
const KNOCK_AGAIN: i64 = 20;
/// Seconds after which a guest's name is forgotten.
const FORGET_GUEST: i64 = 3_600;
/// Largest connection message passed on.
pub const MAX_SIGNAL: usize = 64 * 1024;
/// What the waiting messages of one person may take in memory. When it is
/// more, the oldest go.
const MAX_KEPT: usize = 4 << 20;
/// Most calls one person has running (each in a conversation of its own).
const MAX_CALLS: usize = 20;
/// Most entries of an attendance report.
const MAX_ATTENDANCE: usize = 5_000;
/// Most breakout rooms of one call.
pub const MAX_ROOMS: usize = 20;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Call {
    pub id: i64,
    pub chat: i64,
    pub started_by: i64,
    pub started: i64,
    pub video: bool,
    /// People in the call.
    pub members: Vec<i64>,
    /// People it rings for who haven't answered.
    pub ringing: Vec<i64>,
    /// For a breakout room: the main call it belongs to (0 for a main call).
    pub parent: i64,
    /// A breakout room's name.
    pub name: String,
    /// A main call's open breakout rooms.
    pub rooms: Vec<i64>,
    /// When the breakout rooms close by themselves (0 = when closed).
    pub rooms_until: i64,
    /// Someone answered or joined after it started.
    pub answered: bool,
    /// In a webinar: the members who only watch (see [`crate::webinars`]);
    /// they are connected to the others but not to each other.
    pub attendees: Vec<i64>,
}

/// A message for one person: `ring`, `ring-end`, `joined`, `left`,
/// `declined`, `ended` or `signal` (a WebRTC message from `from`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Signal {
    pub seq: i64,
    pub call: i64,
    pub chat: i64,
    pub from: i64,
    pub kind: String,
    pub data: Value,
    #[serde(skip)]
    at: i64,
    /// What it takes in memory.
    #[serde(skip)]
    size: usize,
}

/// About what a value in JSON takes in memory. Small ones take many times
/// their text.
pub fn weight(v: &Value) -> usize {
    32 + match v {
        Value::String(s) => s.len(),
        Value::Array(list) => list.iter().map(weight).sum(),
        Value::Object(o) => 600 + o.iter().map(|(k, v)| 32 + k.len() + weight(v)).sum::<usize>(),
        _ => 0,
    }
}

/// What ending someone's part in a call left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Left {
    /// The call is over.
    pub ended: bool,
    /// Who it rang for without an answer, when it ended.
    pub missed: Vec<i64>,
}

/// When someone was in a call (for the attendance report).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Attend {
    pub user: i64,
    pub joined: i64,
    /// 0 while still there.
    pub left: i64,
}

/// How long an attendance report stays available after the last change.
const KEEP_ATTENDANCE: i64 = 24 * 3600;

/// Someone without an account in a meeting room.
#[derive(Clone)]
struct Guest {
    name: String,
    /// Secret the guest's browser sends with each request.
    key: String,
    /// The room's place.
    place: i64,
    /// The call whose people last heard that this guest waits, and when.
    told: (i64, i64),
}

#[derive(Default)]
struct State {
    next: i64,
    seq: i64,
    calls: HashMap<i64, Call>,
    inbox: HashMap<i64, VecDeque<Signal>>,
    seen: HashMap<i64, i64>,
    guests: HashMap<i64, Guest>,
    next_guest: i64,
    /// Guests waiting to be let in, per place.
    lobby: HashMap<i64, Vec<i64>>,
    /// Guests let in, per place.
    admitted: HashMap<i64, Vec<i64>>,
    /// Guests the organizer took out of the running call, per place.
    sent_away: HashMap<i64, Vec<i64>>,
    /// Who came and went, per call (kept a day after the last change).
    attendance: HashMap<i64, (i64, Vec<Attend>)>,
    /// When it started ringing for someone, per (call, person).
    rung: HashMap<(i64, i64), i64>,
    /// Seconds a call rings before it stops (0: [`RING_SECONDS`]).
    ring_for: i64,
    /// When [`State::prune`] last ran.
    pruned: i64,
}

impl State {
    fn came(&mut self, call: i64, user: i64, now: i64) {
        let e = self.attendance.entry(call).or_default();
        e.0 = now;
        if e.1.len() < MAX_ATTENDANCE {
            e.1.push(Attend { user, joined: now, left: 0 });
        }
    }

    fn went(&mut self, call: i64, user: i64, now: i64) {
        if let Some(e) = self.attendance.get_mut(&call) {
            e.0 = now;
            for a in e.1.iter_mut().filter(|a| a.user == user && a.left == 0) {
                a.left = now;
            }
        }
    }

    fn send(&mut self, to: i64, call: &Call, from: i64, kind: &str, data: Value, now: i64) {
        self.seq += 1;
        let q = self.inbox.entry(to).or_default();
        let size = 200 + weight(&data);
        q.push_back(Signal { seq: self.seq, call: call.id, chat: call.chat, from, kind: kind.into(), data, at: now, size });
        let mut kept: usize = q.iter().map(|s| s.size).sum();
        while q.len() > 1 && (q.len() > MAX_WAITING || kept > MAX_KEPT || q[0].at < now - KEEP_SIGNAL) {
            kept -= q.pop_front().map_or(0, |s| s.size);
        }
    }

    /// Take `user` out of a call; tells the others and ends an empty call.
    fn remove(&mut self, id: i64, user: i64, now: i64) -> Left {
        let Some(mut call) = self.calls.remove(&id) else { return Left::default() };
        call.members.retain(|m| *m != user);
        self.went(id, user, now);
        for m in call.members.clone() {
            self.send(m, &call, user, "left", json!({}), now);
        }
        if call.members.is_empty() && call.parent == 0 && !call.rooms.is_empty() {
            // People are in breakout rooms: the main call waits for them.
            self.calls.insert(id, call);
            return Left::default();
        }
        if call.members.is_empty() {
            if call.parent != 0 {
                // An empty breakout room goes; so does a main call left empty with no rooms.
                if let Some(mut main) = self.calls.remove(&call.parent) {
                    main.rooms.retain(|r| *r != id);
                    if main.rooms.is_empty() {
                        main.rooms_until = 0;
                    }
                    if !(main.members.is_empty() && main.rooms.is_empty()) {
                        self.calls.insert(main.id, main);
                    } else {
                        self.admitted.remove(&main.chat);
                    }
                }
                return Left { ended: true, missed: Vec::new() };
            }
            self.admitted.remove(&call.chat);
            let missed = std::mem::take(&mut call.ringing);
            for r in &missed {
                self.send(*r, &call, user, "ended", json!({}), now);
            }
            return Left { ended: true, missed };
        }
        self.calls.insert(id, call);
        Left::default()
    }

    /// Move someone from one call of a family (main call and its breakout
    /// rooms) to another: the people there connect anew. They get `moved`
    /// with the call, its people before them and the room's name.
    fn move_person(&mut self, user: i64, from: i64, to: i64, now: i64) {
        let Some(mut target) = self.calls.get(&to).cloned() else { return };
        if target.members.contains(&user) {
            return;
        }
        let before = target.members.clone();
        for m in &before {
            self.send(*m, &target, user, "joined", json!({}), now);
        }
        target.members.push(user);
        self.came(to, user, now);
        self.calls.insert(to, target.clone());
        self.remove(from, user, now);
        let main = if target.parent != 0 { target.parent } else { target.id };
        let until = self.calls.get(&main).map_or(0, |c| c.rooms_until);
        self.send(user, &target, user, "moved", json!({ "members": before, "name": target.name, "main": main, "until": until }), now);
    }

    /// The main call and its breakout rooms.
    fn family(&self, main: i64) -> Vec<i64> {
        let mut out = vec![main];
        out.extend(self.calls.get(&main).map(|c| c.rooms.clone()).unwrap_or_default());
        out
    }

    fn close_rooms(&mut self, main: i64, now: i64) {
        let Some(m) = self.calls.get(&main) else { return };
        for room in m.rooms.clone() {
            for p in self.calls.get(&room).map(|c| c.members.clone()).unwrap_or_default() {
                self.move_person(p, room, main, now);
            }
            self.calls.remove(&room);
        }
        if let Some(mut m) = self.calls.remove(&main) {
            m.rooms.clear();
            m.rooms_until = 0;
            for p in m.members.clone() {
                self.send(p, &m, 0, "rooms-closed", json!({}), now);
            }
            if m.members.is_empty() {
                self.admitted.remove(&m.chat);
            } else {
                self.calls.insert(main, m);
            }
        }
    }

    /// Stops ringing for whoever didn't answer in time. A call of one's own
    /// that nobody answered ends then (the caller gets `ended` with reason
    /// `noanswer`); in a running call only those rung stop ringing. Meetings
    /// go on. Returns the calls with those who missed them.
    fn unanswered(&mut self, now: i64) -> Vec<(Call, Left)> {
        let limit = if self.ring_for > 0 { self.ring_for } else { RING_SECONDS };
        let due: Vec<(i64, i64)> = self.rung.iter().filter(|(_, at)| **at <= now - limit).map(|(k, _)| *k).collect();
        let mut out: Vec<(Call, Left)> = Vec::new();
        for (id, user) in due {
            self.rung.remove(&(id, user));
            let Some(mut call) = self.calls.get(&id).cloned() else { continue };
            if !call.ringing.contains(&user) {
                continue;
            }
            call.ringing.retain(|r| *r != user);
            self.send(user, &call, user, "ring-end", json!({}), now);
            for m in call.members.clone() {
                self.send(m, &call, user, "declined", json!({ "noanswer": true }), now);
            }
            self.calls.insert(id, call.clone());
            match out.iter_mut().find(|(c, _)| c.id == id) {
                Some((_, l)) => l.missed.push(user),
                None => out.push((call, Left { ended: false, missed: vec![user] })),
            }
        }
        for (c, l) in out.iter_mut() {
            let Some(call) = self.calls.get(&c.id).cloned() else { continue };
            // Nobody took one's own call: it ends.
            if call.chat >= 0 && call.parent == 0 && !call.answered && call.ringing.is_empty() && call.members.len() == 1 {
                self.send(call.members[0], &call, 0, "ended", json!({ "reason": "noanswer" }), now);
                self.remove(call.id, call.members[0], now);
                l.ended = true;
            }
        }
        out
    }

    /// Guests who stopped asking for news, and what was kept for them.
    fn forget_guests(&mut self, now: i64) {
        let Self { guests, seen, inbox, lobby, .. } = self;
        for list in lobby.values_mut() {
            list.retain(|g| seen.get(g).is_some_and(|t| *t >= now - GONE_AFTER));
        }
        lobby.retain(|_, l| !l.is_empty());
        guests.retain(|g, _| seen.get(g).is_some_and(|t| *t >= now - FORGET_GUEST));
        seen.retain(|u, _| *u > 0 || guests.contains_key(u));
        inbox.retain(|u, _| *u > 0 || guests.contains_key(u));
    }

    /// Take out whoever stopped asking for news. Once a second is enough:
    /// everybody waiting looks whenever there is news for anybody.
    fn prune(&mut self, now: i64) -> Vec<(Call, Left)> {
        if self.pruned == now {
            return Vec::new();
        }
        self.pruned = now;
        self.forget_guests(now);
        self.inbox.retain(|_, q| q.back().is_some_and(|s| s.at >= now - KEEP_SIGNAL));
        let live: std::collections::HashSet<i64> = self.calls.keys().copied().collect();
        self.attendance.retain(|id, (at, _)| live.contains(id) || *at >= now - KEEP_ATTENDANCE);
        let due: Vec<i64> = self.calls.values().filter(|c| c.rooms_until > 0 && c.rooms_until <= now).map(|c| c.id).collect();
        for main in due {
            self.close_rooms(main, now);
        }
        let calls = &self.calls;
        self.sent_away.retain(|place, _| calls.values().any(|c| c.chat == *place));
        let gone: Vec<(i64, i64)> = self
            .calls
            .values()
            .flat_map(|c| c.members.iter().filter(|m| self.seen.get(m).is_none_or(|t| *t < now - GONE_AFTER)).map(|m| (c.id, *m)))
            .collect();
        let mut out = self.unanswered(now);
        for (id, m) in gone {
            let snapshot = self.calls.get(&id).cloned();
            let l = self.remove(id, m, now);
            if l.ended
                && let Some(c) = snapshot
            {
                out.push((c, l));
            }
        }
        out
    }
}

/// Calls of the running server.
#[derive(Default)]
pub struct Hub {
    state: Mutex<State>,
    notify: Notify,
}

impl Hub {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        self.notify.notify_waiters();
    }

    /// Seconds a call rings unanswered (Admin Center → Settings → Meet).
    pub fn set_ring_seconds(&self, secs: u32) {
        self.lock().ring_for = i64::from(secs);
    }

    /// A guest with a name at a place; returns their id and secret key.
    /// Ends every call and lobby (when the Meet service is restarted).
    pub fn reset(&self) {
        *self.lock() = State::default();
        self.wake();
    }

    pub fn add_guest(&self, place: i64, name: &str, now: i64) -> Result<(i64, String)> {
        let mut s = self.lock();
        s.forget_guests(now);
        if s.guests.len() >= MAX_GUESTS || s.guests.values().filter(|g| g.place == place).count() >= MAX_GUESTS_HERE {
            bail!("Too many guests right now; try again later.");
        }
        s.next_guest -= 1;
        let id = s.next_guest;
        let key = crate::meetings::new_token();
        s.guests.insert(id, Guest { name: name.to_string(), key: key.clone(), place, told: (0, 0) });
        s.seen.insert(id, now);
        Ok((id, key))
    }

    pub fn guest_name(&self, id: i64) -> Option<String> {
        self.lock().guests.get(&id).map(|g| g.name.clone())
    }

    /// The guest a key belongs to at a place.
    pub fn guest_by_key(&self, place: i64, key: &str) -> Option<i64> {
        if key.is_empty() {
            return None;
        }
        self.lock().guests.iter().find(|(_, g)| g.place == place && g.key == key).map(|(id, _)| *id)
    }

    /// A guest asks to come in: they wait in the lobby, and the people in
    /// the call hear about it.
    pub fn knock(&self, place: i64, guest: i64, now: i64) {
        let mut s = self.lock();
        let list = s.lobby.entry(place).or_default();
        if !list.contains(&guest) {
            list.push(guest);
        }
        let (name, told) = s.guests.get(&guest).map(|g| (g.name.clone(), g.told)).unwrap_or_default();
        // Asking again and again doesn't ring again each time: it would push
        // what the call itself sends out of everyone's waiting messages.
        if let Some(call) = s.calls.values().find(|c| c.chat == place).cloned()
            && (told.0 != call.id || told.1 <= now - KNOCK_AGAIN)
        {
            if let Some(g) = s.guests.get_mut(&guest) {
                g.told = (call.id, now);
            }
            for m in call.members.iter().filter(|m| **m > 0) {
                s.send(*m, &call, guest, "lobby", json!({ "name": name }), now);
            }
        }
        drop(s);
        self.wake();
    }

    /// Guests waiting at a place.
    pub fn lobby(&self, place: i64) -> Vec<i64> {
        self.lock().lobby.get(&place).cloned().unwrap_or_default()
    }

    pub fn is_admitted(&self, place: i64, guest: i64) -> bool {
        self.lock().admitted.get(&place).is_some_and(|l| l.contains(&guest))
    }

    /// Whether the organizer took a guest out of the call running at a place.
    pub fn was_sent_away(&self, place: i64, guest: i64) -> bool {
        self.lock().sent_away.get(&place).is_some_and(|l| l.contains(&guest))
    }

    /// Someone in the call lets a waiting guest in (or turns them away).
    pub fn admit(&self, place: i64, by: i64, guest: i64, yes: bool, now: i64) -> Result<()> {
        let mut s = self.lock();
        let Some(call) = s.calls.values().find(|c| c.chat == place).cloned() else { bail!("The meeting has ended.") };
        if by <= 0 || !call.members.contains(&by) {
            bail!("Only people in the meeting can let guests in.");
        }
        let Some(list) = s.lobby.get_mut(&place) else { bail!("Nobody is waiting.") };
        if !list.contains(&guest) {
            bail!("Nobody is waiting.");
        }
        list.retain(|g| *g != guest);
        if yes {
            s.admitted.entry(place).or_default().push(guest);
            if let Some(l) = s.sent_away.get_mut(&place) {
                l.retain(|g| *g != guest);
            }
        }
        s.send(guest, &call, by, if yes { "admitted" } else { "denied" }, json!({}), now);
        // The others stop showing the request.
        for m in call.members.iter().filter(|m| **m > 0) {
            s.send(*m, &call, guest, "lobby-done", json!({}), now);
        }
        drop(s);
        self.wake();
        Ok(())
    }

    /// The running call of a conversation (its main call).
    pub fn active(&self, chat: i64) -> Option<Call> {
        self.lock().calls.values().find(|c| c.chat == chat && c.parent == 0).cloned()
    }

    /// The call (main or breakout room) someone is in at a place.
    pub fn call_with(&self, chat: i64, user: i64) -> Option<Call> {
        self.lock().calls.values().find(|c| c.chat == chat && c.members.contains(&user)).cloned()
    }

    /// The main call of a call: itself, or the call a breakout room belongs to.
    pub fn main_of(&self, id: i64) -> Option<Call> {
        let s = self.lock();
        let c = s.calls.get(&id)?;
        if c.parent == 0 { Some(c.clone()) } else { s.calls.get(&c.parent).cloned() }
    }

    /// The breakout rooms of a main call.
    pub fn rooms(&self, main: i64) -> Vec<Call> {
        let s = self.lock();
        s.calls.get(&main).map(|m| m.rooms.iter().filter_map(|r| s.calls.get(r).cloned()).collect()).unwrap_or_default()
    }

    /// Whether someone is in the main call or one of its rooms.
    pub fn in_family(&self, main: i64, user: i64) -> bool {
        let s = self.lock();
        s.family(main).iter().any(|c| s.calls.get(c).is_some_and(|c| c.members.contains(&user)))
    }

    /// Open breakout rooms: each gets a name and the people (from the main
    /// call) sent there; `minutes` > 0 closes them by themselves.
    pub fn open_rooms(&self, main: i64, rooms: &[(String, Vec<i64>)], minutes: i64, now: i64) -> Result<()> {
        let mut s = self.lock();
        let Some(m) = s.calls.get(&main).cloned() else { bail!("The call has ended.") };
        if m.parent != 0 {
            bail!("This is a breakout room.");
        }
        if !m.rooms.is_empty() {
            bail!("Breakout rooms are open already.");
        }
        if rooms.is_empty() || rooms.len() > MAX_ROOMS {
            bail!("Between 1 and {MAX_ROOMS} rooms.");
        }
        let mut seen = Vec::new();
        for (_, people) in rooms {
            for p in people {
                if !m.members.contains(p) {
                    bail!("Someone isn't in the call any more.");
                }
                if seen.contains(p) {
                    bail!("Everyone goes to one room only.");
                }
                seen.push(*p);
            }
        }
        let mut ids = Vec::new();
        for (i, (name, _)) in rooms.iter().enumerate() {
            s.next += 1;
            let name: String = name.trim().chars().filter(|c| !c.is_control()).take(60).collect();
            let name = if name.is_empty() { format!("{}", i + 1) } else { name };
            let room = Call { id: s.next, chat: m.chat, started_by: m.started_by, started: now, video: m.video, parent: main, name, ..Default::default() };
            ids.push(room.id);
            s.calls.insert(room.id, room);
        }
        if let Some(m) = s.calls.get_mut(&main) {
            m.rooms = ids.clone();
            m.rooms_until = if minutes > 0 { now + minutes.min(24 * 60) * 60 } else { 0 };
        }
        for (id, (_, people)) in ids.iter().zip(rooms) {
            for p in people {
                s.move_person(*p, main, *id, now);
            }
        }
        // Rooms nobody was sent to stay open for people to go to.
        let m = s.calls.get(&main).cloned().unwrap_or_default();
        for p in m.members.iter() {
            s.send(*p, &m, 0, "rooms-open", json!({}), now);
        }
        drop(s);
        self.wake();
        Ok(())
    }

    /// Everyone comes back from the breakout rooms.
    pub fn close_rooms(&self, main: i64, now: i64) {
        self.lock().close_rooms(main, now);
        self.wake();
    }

    /// Someone goes to another room of the family (or back to the main call).
    pub fn move_to(&self, main: i64, user: i64, to: i64, now: i64) -> Result<()> {
        let mut s = self.lock();
        let family = s.family(main);
        if !family.contains(&to) {
            bail!("There is no such room.");
        }
        let Some(from) = family.iter().copied().find(|c| s.calls.get(c).is_some_and(|c| c.members.contains(&user))) else { bail!("Not in this call.") };
        if from == to {
            return Ok(());
        }
        if s.calls.get(&to).is_some_and(|c| c.members.len() >= MAX_IN_CALL) {
            bail!("The call is full.");
        }
        s.move_person(user, from, to, now);
        drop(s);
        self.wake();
        Ok(())
    }

    /// A message from the host to everyone in the main call and the rooms.
    pub fn announce(&self, main: i64, from: i64, text: &str, now: i64) {
        let mut s = self.lock();
        let text: String = text.trim().chars().take(500).collect();
        for c in s.family(main) {
            if let Some(call) = s.calls.get(&c).cloned() {
                for p in &call.members {
                    s.send(*p, &call, from, "announce", json!({ "text": text }), now);
                }
            }
        }
        drop(s);
        self.wake();
    }

    /// A notice about a conversation (`typing`, `read`) for some people,
    /// outside any call.
    pub fn tell(&self, to: &[i64], chat: i64, from: i64, kind: &str, data: Value, now: i64) {
        let mut s = self.lock();
        let place = Call { chat, started_by: from, started: now, ..Default::default() };
        for t in to.iter().filter(|t| **t != from) {
            s.send(*t, &place, from, kind, data.clone(), now);
        }
        drop(s);
        self.wake();
    }

    /// Calls ringing for `user` right now.
    /// Whether someone is in a call right now (their presence shows busy).
    pub fn in_call(&self, user: i64) -> bool {
        self.lock().calls.values().any(|c| c.members.contains(&user))
    }

    /// What a call makes of someone's presence: in a meeting room (or one of
    /// its breakout rooms, or a webinar) a meeting, otherwise a call.
    pub fn doing(&self, user: i64) -> Option<crate::presence::Detail> {
        let s = self.lock();
        let c = s.calls.values().find(|c| c.members.contains(&user))?;
        Some(if c.chat < 0 { crate::presence::Detail::Meeting } else { crate::presence::Detail::Call })
    }

    pub fn ringing_for(&self, user: i64) -> Vec<Call> {
        self.lock().calls.values().filter(|c| c.ringing.contains(&user)).cloned().collect()
    }

    pub fn call(&self, id: i64) -> Option<Call> {
        self.lock().calls.get(&id).cloned()
    }

    /// Start a call in a conversation, ringing for its other `members`; if
    /// one is running already, join it. Returns the call and whether it is
    /// new.
    pub fn start(&self, chat: i64, by: i64, members: &[i64], video: bool, now: i64) -> Result<(Call, bool)> {
        if let Some(c) = self.active(chat) {
            return Ok((self.join(c.id, by, now)?, false));
        }
        let mut s = self.lock();
        if s.calls.values().filter(|c| c.started_by == by && c.parent == 0).count() >= MAX_CALLS {
            bail!("Too many calls are running already.");
        }
        s.next += 1;
        let ringing: Vec<i64> = members.iter().copied().filter(|m| *m != by).collect();
        let call = Call { id: s.next, chat, started_by: by, started: now, video, members: vec![by], ringing: ringing.clone(), ..Default::default() };
        s.seen.insert(by, now);
        s.came(call.id, by, now);
        for r in ringing {
            s.rung.insert((call.id, r), now);
            s.send(r, &call, by, "ring", json!({ "video": video }), now);
        }
        s.calls.insert(call.id, call.clone());
        drop(s);
        self.wake();
        Ok((call, true))
    }

    /// Someone in a call rings for more people (Teams' "Add people"). Those
    /// already in it are left out; someone rung before who didn't answer is
    /// rung again. Returns the call and the people it now rings for.
    pub fn invite(&self, id: i64, by: i64, people: &[i64], data: Value, now: i64) -> Result<(Call, Vec<i64>)> {
        let mut s = self.lock();
        let Some(mut call) = s.calls.get(&id).cloned() else { bail!("The call has ended.") };
        if !call.members.contains(&by) || call.attendees.contains(&by) {
            bail!("Not in this call.");
        }
        let mut new: Vec<i64> = people.iter().copied().filter(|p| *p != by && !call.members.contains(p)).collect();
        new.dedup();
        let more = new.iter().filter(|p| !call.ringing.contains(p)).count();
        if call.members.len() - call.attendees.len() + call.ringing.len() + more > MAX_IN_CALL {
            bail!("The call is full.");
        }
        for p in &new {
            if !call.ringing.contains(p) {
                call.ringing.push(*p);
            }
            s.rung.insert((id, *p), now);
            s.send(*p, &call, by, "ring", data.clone(), now);
        }
        s.calls.insert(id, call.clone());
        drop(s);
        self.wake();
        Ok((call, new))
    }

    /// Tells the people in `to` (not `by`) that `by` started a call that
    /// rings nobody (a meeting, a channel, a large group): `started`, for
    /// the "has started the meeting" notices of the apps.
    pub fn announce_start(&self, id: i64, by: i64, to: &[i64], data: Value, now: i64) {
        let mut s = self.lock();
        let Some(call) = s.calls.get(&id).cloned() else { return };
        for u in to.iter().copied().filter(|u| *u != by && *u > 0) {
            s.send(u, &call, by, "started", data.clone(), now);
        }
        drop(s);
        self.wake();
    }

    /// Join a call (answering it if it rang).
    pub fn join(&self, id: i64, user: i64, now: i64) -> Result<Call> {
        self.join_as(id, user, false, now)
    }

    /// Join a call, in a webinar as an attendee when `attendee`.
    pub fn join_as(&self, id: i64, user: i64, attendee: bool, now: i64) -> Result<Call> {
        let mut s = self.lock();
        let Some(mut call) = s.calls.get(&id).cloned() else { bail!("The call has ended.") };
        if call.members.contains(&user) {
            return Ok(call);
        }
        let speakers = call.members.len() - call.attendees.len();
        if (!attendee && speakers >= MAX_IN_CALL) || (attendee && call.attendees.len() >= crate::webinars::MAX_ATTENDEES) {
            bail!("The call is full.");
        }
        if attendee {
            call.attendees.push(user);
        }
        call.ringing.retain(|r| *r != user);
        s.rung.remove(&(id, user));
        call.answered = true;
        for m in call.members.clone() {
            // Attendees hear of the presenters only.
            if attendee && call.attendees.contains(&m) {
                continue;
            }
            s.send(m, &call, user, "joined", json!({ "attendee": attendee }), now);
        }
        // Other open windows of the same person stop ringing.
        s.send(user, &call, user, "ring-end", json!({}), now);
        call.members.push(user);
        s.seen.insert(user, now);
        s.came(id, user, now);
        s.calls.insert(id, call.clone());
        drop(s);
        self.wake();
        Ok(call)
    }

    /// Turn down a ringing call.
    pub fn decline(&self, id: i64, user: i64, now: i64) {
        let mut s = self.lock();
        if let Some(mut call) = s.calls.get(&id).cloned()
            && call.ringing.contains(&user)
        {
            call.ringing.retain(|r| *r != user);
            s.rung.remove(&(id, user));
            for m in call.members.clone() {
                s.send(m, &call, user, "declined", json!({}), now);
            }
            s.send(user, &call, user, "ring-end", json!({}), now);
            s.calls.insert(id, call);
        }
        drop(s);
        self.wake();
    }

    /// Leave a call.
    pub fn leave(&self, id: i64, user: i64, now: i64) -> Left {
        let l = self.lock().remove(id, user, now);
        self.wake();
        l
    }

    /// The organizer `by` takes someone out of a call (the caller checks
    /// that `by` may); they get `removed`, the others `left`. A guest has to
    /// be let in anew before they come back.
    pub fn remove_person(&self, id: i64, by: i64, user: i64, now: i64) -> Result<(Call, Left)> {
        let mut s = self.lock();
        let Some(call) = s.calls.get(&id).cloned() else { bail!("The call has ended.") };
        if user == by || !call.members.contains(&user) {
            bail!("Not in this call.");
        }
        s.send(user, &call, by, "removed", json!({}), now);
        if user < 0 {
            if let Some(l) = s.admitted.get_mut(&call.chat) {
                l.retain(|g| *g != user);
            }
            s.sent_away.entry(call.chat).or_default().push(user);
        }
        let l = s.remove(id, user, now);
        drop(s);
        self.wake();
        Ok((call, l))
    }

    /// Who came and went in a call (also for a while after it ended).
    pub fn attendance(&self, id: i64) -> Vec<Attend> {
        self.lock().attendance.get(&id).map(|e| e.1.clone()).unwrap_or_default()
    }

    /// Pass a WebRTC message from one person in a call to another.
    pub fn relay(&self, id: i64, from: i64, to: i64, data: Value, now: i64) -> Result<()> {
        let mut s = self.lock();
        let Some(call) = s.calls.get(&id).cloned() else { bail!("The call has ended.") };
        if from == to || !call.members.contains(&from) || !call.members.contains(&to) || (call.attendees.contains(&from) && call.attendees.contains(&to)) {
            bail!("Not in this call.");
        }
        s.send(to, &call, from, "signal", data, now);
        drop(s);
        self.wake();
        Ok(())
    }

    /// Messages for `user` after `after`. Asking counts as being there.
    /// Also returns calls that ended because everyone in them was gone.
    pub fn poll(&self, user: i64, after: i64, now: i64) -> (Vec<Signal>, i64, Vec<(Call, Left)>) {
        self.poll_as(user, after, now, true)
    }

    /// `present: false`: a client only watching for calls in the background
    /// (Ondura Meet without a window) asks without counting as being there,
    /// so a call it dropped out of still ends.
    pub fn poll_as(&self, user: i64, after: i64, now: i64, present: bool) -> (Vec<Signal>, i64, Vec<(Call, Left)>) {
        let mut s = self.lock();
        if present {
            s.seen.insert(user, now);
        }
        let ended = s.prune(now);
        let list: Vec<Signal> = s.inbox.get(&user).map(|q| q.iter().filter(|x| x.seq > after).cloned().collect()).unwrap_or_default();
        (list, s.seq, ended)
    }

    /// Wait up to `timeout` for messages for `user` after `after`.
    pub async fn wait(&self, user: i64, after: i64, timeout: Duration) -> (Vec<Signal>, i64, Vec<(Call, Left)>) {
        self.wait_as(user, after, timeout, true).await
    }

    /// [`Hub::wait`], `present` as in [`Hub::poll_as`].
    pub async fn wait_as(&self, user: i64, after: i64, timeout: Duration, present: bool) -> (Vec<Signal>, i64, Vec<(Call, Left)>) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            let r = self.poll_as(user, after, crate::store::now(), present);
            if !r.0.is_empty() || !r.2.is_empty() || tokio::time::Instant::now() >= deadline {
                return r;
            }
            // Looked at again every few seconds, so calls stop ringing on time.
            let _ = tokio::time::timeout_at(deadline.min(tokio::time::Instant::now() + Duration::from_secs(5)), notified).await;
        }
    }
}

// ------------------------------------------------------------ settings

/// STUN and TURN servers browsers use to reach each other across networks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IceSettings {
    /// `stun:`, `turn:` or `turns:` addresses.
    pub urls: Vec<String>,
    /// Account on the TURN server, if it needs one.
    pub username: String,
    pub credential: String,
}

impl IceSettings {
    pub fn validate(&self) -> Result<()> {
        if self.urls.len() > 8 {
            bail!("At most 8 servers.");
        }
        for u in &self.urls {
            let ok = ["stun:", "turn:", "turns:"].iter().any(|p| u.starts_with(p) && u.len() > p.len() + 2) && u.len() < 300 && !u.contains(char::is_whitespace);
            if !ok {
                bail!("{u} is not a stun:, turn: or turns: address.");
            }
        }
        if self.urls.iter().any(|u| u.starts_with("turn")) && (self.username.is_empty() || self.credential.is_empty()) {
            bail!("A TURN server needs a user name and password.");
        }
        Ok(())
    }

    /// The list browsers get (`RTCConfiguration.iceServers`).
    pub fn ice_servers(&self) -> Value {
        let stun: Vec<&String> = self.urls.iter().filter(|u| u.starts_with("stun:")).collect();
        let turn: Vec<&String> = self.urls.iter().filter(|u| u.starts_with("turn")).collect();
        let mut out = Vec::new();
        if !stun.is_empty() {
            out.push(json!({ "urls": stun }));
        }
        if !turn.is_empty() {
            out.push(json!({ "urls": turn, "username": self.username, "credential": self.credential }));
        }
        Value::Array(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_waits_has_an_end() {
        let hub = Hub::default();
        let (c, _) = hub.start(5, 1, &[1, 2], false, 100).unwrap();
        hub.join(c.id, 2, 100).unwrap();
        // Messages nobody fetches: the newest stay, up to a limit.
        let long = json!({ "sdp": "x".repeat(60_000) });
        for i in 0..200 {
            hub.relay(c.id, 1, 2, long.clone(), 100).unwrap();
            hub.relay(c.id, 1, 2, json!({ "n": i }), 100).unwrap();
        }
        let waiting = hub.poll(2, 0, 100).0;
        assert!(waiting.iter().map(|s| s.size).sum::<usize>() <= MAX_KEPT && waiting.len() > 60, "{}", waiting.len());
        assert_eq!(waiting.last().unwrap().data, json!({ "n": 199 }));
        // Small values are counted as what they take, not as their text.
        let many = |unit: &str| weight(&serde_json::from_str(&format!("[{}{unit}]", format!("{unit},").repeat(9_000))).unwrap());
        assert!(many("0") > 9_000 * 30 && many("{\"\":0}") > 9_000 * 600);
        // What nobody asked for goes after a while.
        hub.poll(1, 0, 100 + KEEP_SIGNAL + 1);
        assert!(!hub.lock().inbox.contains_key(&2));
        for chat in 0..MAX_CALLS as i64 {
            hub.start(100 + chat, 7, &[7], false, 500).unwrap();
        }
        assert!(hub.start(200, 7, &[7], false, 500).is_err());
        assert!(hub.start(200, 8, &[8], false, 500).is_ok());
        // Coming and going without end.
        let (c, _) = hub.start(300, 9, &[9], false, 500).unwrap();
        for _ in 0..MAX_ATTENDANCE {
            hub.join(c.id, 10, 500).unwrap();
            hub.leave(c.id, 10, 500);
        }
        assert_eq!(hub.attendance(c.id).len(), MAX_ATTENDANCE);
    }

    #[test]
    fn removing_people_and_attendance() {
        let hub = Hub::default();
        let (c, _) = hub.start(5, 1, &[1, 2, 3], false, 100).unwrap();
        hub.join(c.id, 2, 110).unwrap();
        hub.join(c.id, 3, 120).unwrap();
        hub.remove_person(c.id, 1, 3, 150).unwrap();
        assert!(hub.poll(3, 0, 150).0.iter().any(|s| s.kind == "removed"));
        assert_eq!(hub.call(c.id).unwrap().members, [1, 2]);
        assert!(hub.remove_person(c.id, 1, 1, 150).is_err());
        hub.leave(c.id, 2, 200);
        hub.leave(c.id, 1, 210);
        let a = hub.attendance(c.id);
        assert_eq!(a.iter().map(|x| (x.user, x.joined, x.left)).collect::<Vec<_>>(), [(1, 100, 210), (2, 110, 200), (3, 120, 150)]);
    }

    #[test]
    fn ringing_joining_and_leaving() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, new) = hub.start(5, 1, &[1, 2, 3], true, t).unwrap();
        assert!(new && c.members == [1] && c.ringing == [2, 3]);
        let (sig, seq, _) = hub.poll(2, 0, t);
        assert_eq!((sig.len(), sig[0].kind.as_str(), sig[0].data["video"].as_bool()), (1, "ring", Some(true)));
        // Starting again in the same conversation joins the running call.
        let (c2, new) = hub.start(5, 2, &[1, 2, 3], false, t).unwrap();
        assert!(!new && c2.id == c.id && c2.members == [1, 2] && c2.ringing == [3]);
        assert_eq!(hub.poll(1, 0, t).0.iter().map(|s| (s.kind.as_str(), s.from)).collect::<Vec<_>>(), [("joined", 2)]);
        assert_eq!(hub.poll(2, seq, t).0.iter().map(|s| s.kind.as_str()).collect::<Vec<_>>(), ["ring-end"]);
        // Messages only pass between people in the call.
        hub.relay(c.id, 1, 2, json!({ "sdp": "x" }), t).unwrap();
        assert!(hub.relay(c.id, 1, 3, json!({}), t).is_err());
        assert!(hub.relay(c.id, 3, 1, json!({}), t).is_err());
        assert_eq!(hub.poll(2, 0, t).0.last().map(|s| (s.kind.as_str(), s.data["sdp"].as_str())), Some(("signal", Some("x"))));
        // The last one out ends it; whoever it still rang for missed it.
        assert_eq!(hub.leave(c.id, 1, t), Left::default());
        assert_eq!(hub.leave(c.id, 2, t), Left { ended: true, missed: vec![3] });
        assert!(hub.active(5).is_none() && hub.join(c.id, 3, t).is_err());
        assert_eq!(hub.poll(3, 0, t).0.last().map(|s| s.kind.as_str()), Some("ended"));
    }

    #[test]
    fn started_meetings_are_announced() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, _) = hub.start(-4, 1, &[1], true, t).unwrap();
        hub.announce_start(c.id, 1, &[1, 2, 3], json!({ "title": "Planung" }), t);
        let (sig, _, _) = hub.poll(2, 0, t);
        assert_eq!((sig.len(), sig[0].kind.as_str(), sig[0].data["title"].as_str(), sig[0].from), (1, "started", Some("Planung"), 1));
        // Not to the one who started it, and nobody is rung.
        assert!(hub.poll(1, 0, t).0.is_empty());
        assert!(hub.call(c.id).unwrap().ringing.is_empty());
    }

    #[test]
    fn unanswered_calls_stop_ringing() {
        let hub = Hub::default();
        hub.set_ring_seconds(30);
        let t = 1_000;
        let (c, _) = hub.start(5, 1, &[1, 2], false, t).unwrap();
        assert!(hub.poll(1, 0, t + 29).2.is_empty() && hub.call(c.id).is_some());
        // Nobody answered: the call ends and counts as missed.
        let (_, _, ended) = hub.poll(1, 0, t + 30);
        assert_eq!(ended.iter().map(|(x, l)| (x.id, l.clone())).collect::<Vec<_>>(), [(c.id, Left { ended: true, missed: vec![2] })]);
        assert!(hub.call(c.id).is_none());
        assert_eq!(hub.poll(2, 0, t + 30).0.last().map(|s| s.kind.as_str()), Some("ring-end"));
        // In a running call only the one rung stops ringing.
        let (c, _) = hub.start(6, 1, &[1, 2, 3], false, t).unwrap();
        hub.join(c.id, 2, t + 5).unwrap();
        let (_, _, ended) = hub.poll(1, 0, t + 31);
        assert!(ended.len() == 1 && !ended[0].1.ended && ended[0].1.missed == [3]);
        assert!(hub.call(c.id).is_some_and(|x| x.ringing.is_empty() && x.members == [1, 2]));
    }

    #[test]
    fn adding_people_to_a_running_call() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, _) = hub.start(-4, 1, &[1], false, t).unwrap();
        // Only people in the call ring for others.
        assert!(hub.invite(c.id, 7, &[2], json!({}), t).is_err());
        let (c2, new) = hub.invite(c.id, 1, &[1, 2, 3], json!({ "room": "abc" }), t).unwrap();
        assert!(new == [2, 3] && c2.ringing == [2, 3]);
        assert_eq!(hub.poll(2, 0, t).0.iter().map(|s| (s.kind.as_str(), s.data["room"].as_str())).collect::<Vec<_>>(), [("ring", Some("abc"))]);
        hub.join(c.id, 2, t).unwrap();
        // Rung again: once, and not those in the call already.
        let (c3, new) = hub.invite(c.id, 1, &[2, 3], json!({}), t).unwrap();
        assert!(new == [3] && c3.ringing == [3]);
    }

    #[test]
    fn up_to_sixteen_people() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, _) = hub.start(9, 1, &[1], false, t).unwrap();
        for u in 2..=MAX_IN_CALL as i64 {
            hub.join(c.id, u, t).unwrap();
        }
        assert_eq!(hub.call(c.id).unwrap().members.len(), 16);
        assert!(hub.join(c.id, 17, t).is_err());
    }

    #[test]
    fn declining_and_dropping_out() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, _) = hub.start(7, 1, &[1, 2], false, t).unwrap();
        hub.decline(c.id, 2, t);
        assert_eq!(hub.poll(1, 0, t).0.iter().map(|s| s.kind.as_str()).collect::<Vec<_>>(), ["declined"]);
        assert!(hub.call(c.id).unwrap().ringing.is_empty());
        // Someone who stops asking is taken out; an empty call ends.
        let hub = Hub::default();
        let (c, _) = hub.start(8, 3, &[3, 4], false, t).unwrap();
        hub.join(c.id, 4, t).unwrap();
        hub.poll(4, 0, t + GONE_AFTER);
        assert_eq!(hub.call(c.id).unwrap().members, [3, 4]);
        let (_, _, ended) = hub.poll(4, 0, t + GONE_AFTER + 1);
        assert!(ended.is_empty());
        assert_eq!(hub.call(c.id).unwrap().members, [4]);
        let (_, _, ended) = hub.poll(9, 0, t + 3 * GONE_AFTER);
        assert_eq!(ended.iter().map(|(c, l)| (c.chat, l.ended)).collect::<Vec<_>>(), [(8, true)]);
        assert!(hub.call(c.id).is_none());
    }

    #[test]
    fn guests_wait_in_the_lobby() {
        let hub = Hub::default();
        let t = 1_000;
        let (g, key) = hub.add_guest(-4, "Gast", t).unwrap();
        assert!(g < 0 && hub.guest_name(g).as_deref() == Some("Gast"));
        assert_eq!((hub.guest_by_key(-4, &key), hub.guest_by_key(-5, &key), hub.guest_by_key(-4, "")), (Some(g), None, None));
        // Nobody there yet: the guest waits.
        hub.knock(-4, g, t);
        assert_eq!(hub.lobby(-4), [g]);
        assert!(hub.admit(-4, 1, g, true, t).is_err());
        let (c, _) = hub.start(-4, 1, &[1], false, t).unwrap();
        assert!(c.ringing.is_empty());
        // A guest can't let in, the person in the call can.
        assert!(hub.admit(-4, g, g, true, t).is_err());
        hub.admit(-4, 1, g, true, t).unwrap();
        assert!(hub.lobby(-4).is_empty() && hub.is_admitted(-4, g));
        assert_eq!(hub.poll(g, 0, t).0.last().map(|s| s.kind.as_str()), Some("admitted"));
        hub.join(c.id, g, t).unwrap();
        // Knocking while the call runs tells the people in it.
        let (g2, _) = hub.add_guest(-4, "Zweiter", t).unwrap();
        hub.knock(-4, g2, t);
        assert!(hub.poll(1, 0, t).0.iter().any(|s| s.kind == "lobby" && s.from == g2 && s.data["name"] == "Zweiter"));
        hub.admit(-4, 1, g2, false, t).unwrap();
        assert_eq!(hub.poll(g2, 0, t).0.last().map(|s| s.kind.as_str()), Some("denied"));
        // When the call ends, admissions end with it.
        hub.leave(c.id, 1, t);
        hub.leave(c.id, g, t);
        assert!(!hub.is_admitted(-4, g));
        // A guest who stops asking leaves the lobby.
        hub.knock(-4, g2, t);
        hub.poll(1, 0, t + GONE_AFTER + 5);
        assert!(hub.lobby(-4).is_empty());
    }

    #[test]
    fn a_guest_taken_out_waits_again() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, _) = hub.start(-4, 1, &[1], false, t).unwrap();
        let (g, _) = hub.add_guest(-4, "Gast", t).unwrap();
        hub.knock(-4, g, t);
        hub.admit(-4, 1, g, true, t).unwrap();
        hub.join(c.id, g, t).unwrap();
        assert!(!hub.was_sent_away(-4, g));
        hub.remove_person(c.id, 1, g, t).unwrap();
        assert!(hub.was_sent_away(-4, g) && !hub.is_admitted(-4, g));
        // Let in once more they are back, and nothing is held against them.
        hub.knock(-4, g, t);
        hub.admit(-4, 1, g, true, t).unwrap();
        assert!(!hub.was_sent_away(-4, g) && hub.is_admitted(-4, g));
        // It counts for the running call only.
        hub.join(c.id, g, t).unwrap();
        hub.remove_person(c.id, 1, g, t).unwrap();
        hub.leave(c.id, 1, t);
        hub.poll(1, 0, t);
        assert!(!hub.was_sent_away(-4, g));
    }

    #[test]
    fn guests_cannot_flood_a_call() {
        let hub = Hub::default();
        let t = 1_000;
        let (c, _) = hub.start(-4, 1, &[1, 2], false, t).unwrap();
        hub.join(c.id, 2, t).unwrap();
        let (g, _) = hub.add_guest(-4, "Gast", t).unwrap();
        // Knocking a thousand times rings once, and later again.
        for _ in 0..1_000 {
            hub.knock(-4, g, t);
        }
        let knocks = |now: i64| hub.poll(1, 0, now).0.iter().filter(|s| s.kind == "lobby").count();
        assert_eq!(knocks(t), 1);
        assert!(hub.poll(1, 0, t).0.iter().any(|s| s.kind == "joined"));
        hub.poll(g, 0, t + KNOCK_AGAIN);
        hub.knock(-4, g, t + KNOCK_AGAIN);
        assert_eq!(knocks(t + KNOCK_AGAIN), 2);
        // One room takes only its share of the guests.
        while hub.add_guest(-4, "x", t).is_ok() {}
        assert_eq!(hub.lock().guests.len(), MAX_GUESTS_HERE);
        assert!(hub.add_guest(-5, "y", t).is_ok());
        // What was kept for guests goes with them.
        hub.poll(1, 0, t + FORGET_GUEST + 100);
        assert!(hub.lock().guests.is_empty() && hub.lock().seen.keys().all(|u| *u > 0) && hub.lock().inbox.keys().all(|u| *u > 0));
    }

    #[test]
    fn breakout_rooms() {
        let hub = Hub::default();
        let t = 1_000;
        let (main, _) = hub.start(-3, 1, &[1], true, t).unwrap();
        for u in 2..=5 {
            hub.join(main.id, u, t).unwrap();
        }
        let seq = hub.poll(2, 0, t).1;
        assert!(hub.open_rooms(main.id, &[("A".into(), vec![2, 9])], 0, t).is_err());
        assert!(hub.open_rooms(main.id, &[("A".into(), vec![2]), ("B".into(), vec![2])], 0, t).is_err());
        hub.open_rooms(main.id, &[("A".into(), vec![2, 3]), ("B".into(), vec![4, 5])], 1, t).unwrap();
        let rooms = hub.rooms(main.id);
        assert_eq!(rooms.iter().map(|r| (r.name.as_str(), r.members.clone())).collect::<Vec<_>>(), [("A", vec![2, 3]), ("B", vec![4, 5])]);
        assert_eq!(hub.call(main.id).unwrap().members, [1]);
        assert_eq!(hub.active(-3).unwrap().id, main.id);
        assert_eq!(hub.call_with(-3, 3).unwrap().id, rooms[0].id);
        // 3 hears it moved after 2, so it connects to 2.
        let moved: Vec<_> = hub.poll(3, 0, t).0.into_iter().filter(|s| s.kind == "moved").collect();
        assert_eq!((moved[0].call, moved[0].data["members"].clone(), moved[0].data["name"].as_str()), (rooms[0].id, json!([2]), Some("A")));
        assert!(hub.poll(2, seq, t).0.iter().any(|s| s.kind == "joined" && s.from == 3 && s.call == rooms[0].id));
        // Connection messages stay inside a room.
        assert!(hub.relay(rooms[0].id, 2, 3, json!({}), t).is_ok());
        assert!(hub.relay(rooms[0].id, 2, 4, json!({}), t).is_err());
        // The host joins a room and comes back; everyone hears announcements.
        hub.move_to(main.id, 1, rooms[1].id, t).unwrap();
        assert_eq!(hub.call(rooms[1].id).unwrap().members, [4, 5, 1]);
        assert!(hub.call(main.id).is_some(), "the main call waits while people are in rooms");
        hub.move_to(main.id, 1, main.id, t).unwrap();
        assert!(hub.move_to(main.id, 1, 999, t).is_err());
        hub.announce(main.id, 1, "2 Minuten", t);
        assert!(hub.poll(5, 0, t).0.iter().any(|s| s.kind == "announce" && s.data["text"] == "2 Minuten"));
        // Leaving a room empty removes it.
        hub.leave(rooms[0].id, 2, t);
        hub.leave(rooms[0].id, 3, t);
        assert!(hub.call(rooms[0].id).is_none() && hub.rooms(main.id).len() == 1);
        // Time is up: everyone is back in the main call.
        for u in [1, 4, 5] {
            hub.poll(u, 0, t + 30);
        }
        hub.poll(1, 0, t + 61);
        assert!(hub.rooms(main.id).is_empty() && hub.call(rooms[1].id).is_none());
        assert_eq!(hub.call(main.id).unwrap().members, [1, 4, 5]);
        assert!(hub.poll(4, 0, t + 61).0.iter().any(|s| s.kind == "moved" && s.call == main.id));
        // A main call left empty while rooms are open ends with the last room.
        hub.open_rooms(main.id, &[("X".into(), vec![1, 4, 5])], 0, t + 70).unwrap();
        let x = hub.rooms(main.id)[0].id;
        assert!(hub.call(main.id).unwrap().members.is_empty());
        for u in [1, 4, 5] {
            hub.leave(x, u, t + 70);
        }
        assert!(hub.call(main.id).is_none() && hub.active(-3).is_none());
    }

    #[test]
    fn ice_settings() {
        let ok = IceSettings { urls: vec!["stun:stun.example.com:3478".into(), "turns:turn.example.com:5349".into()], username: "u".into(), credential: "p".into() };
        ok.validate().unwrap();
        let v = ok.ice_servers();
        assert_eq!(v[0]["urls"][0], "stun:stun.example.com:3478");
        assert_eq!((v[1]["urls"][0].as_str(), v[1]["username"].as_str()), (Some("turns:turn.example.com:5349"), Some("u")));
        assert!(IceSettings { urls: vec!["http://x".into()], ..Default::default() }.validate().is_err());
        assert!(IceSettings { urls: vec!["turn:t.example.com".into()], ..Default::default() }.validate().is_err());
        assert_eq!(IceSettings::default().ice_servers(), json!([]));
    }
}
