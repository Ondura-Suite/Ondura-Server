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
/// Groups up to this size ring everyone; larger ones join from the conversation.
pub const RING_UP_TO: usize = 8;
/// Most messages kept for someone who isn't asking for them.
const MAX_WAITING: usize = 300;
/// Seconds a message waits to be picked up.
const KEEP_SIGNAL: i64 = 120;
/// Most guests known at once.
const MAX_GUESTS: usize = 2_000;
/// Seconds after which a guest's name is forgotten.
const FORGET_GUEST: i64 = 3_600;
/// Largest connection message passed on.
pub const MAX_SIGNAL: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize)]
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
}

/// What ending someone's part in a call left behind.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Left {
    /// The call is over.
    pub ended: bool,
    /// Who it rang for without an answer, when it ended.
    pub missed: Vec<i64>,
}

/// Someone without an account in a meeting room.
#[derive(Clone)]
struct Guest {
    name: String,
    /// Secret the guest's browser sends with each request.
    key: String,
    /// The room's place.
    place: i64,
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
}

impl State {
    fn send(&mut self, to: i64, call: &Call, from: i64, kind: &str, data: Value, now: i64) {
        self.seq += 1;
        let q = self.inbox.entry(to).or_default();
        q.push_back(Signal { seq: self.seq, call: call.id, chat: call.chat, from, kind: kind.into(), data, at: now });
        while q.len() > MAX_WAITING || q.front().is_some_and(|s| s.at < now - KEEP_SIGNAL) {
            q.pop_front();
        }
    }

    /// Take `user` out of a call; tells the others and ends an empty call.
    fn remove(&mut self, id: i64, user: i64, now: i64) -> Left {
        let Some(mut call) = self.calls.remove(&id) else { return Left::default() };
        call.members.retain(|m| *m != user);
        for m in call.members.clone() {
            self.send(m, &call, user, "left", json!({}), now);
        }
        if call.members.is_empty() {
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

    /// Take out whoever stopped asking for news.
    fn prune(&mut self, now: i64) -> Vec<(Call, Left)> {
        let seen = self.seen.clone();
        for list in self.lobby.values_mut() {
            list.retain(|g| seen.get(g).is_some_and(|t| *t >= now - GONE_AFTER));
        }
        self.lobby.retain(|_, l| !l.is_empty());
        self.guests.retain(|g, _| seen.get(g).is_some_and(|t| *t >= now - FORGET_GUEST));
        let gone: Vec<(i64, i64)> = self
            .calls
            .values()
            .flat_map(|c| c.members.iter().filter(|m| self.seen.get(m).is_none_or(|t| *t < now - GONE_AFTER)).map(|m| (c.id, *m)))
            .collect();
        let mut out = Vec::new();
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

    /// A guest with a name at a place; returns their id and secret key.
    pub fn add_guest(&self, place: i64, name: &str, now: i64) -> Result<(i64, String)> {
        let mut s = self.lock();
        s.prune(now);
        if s.guests.len() >= MAX_GUESTS {
            bail!("Too many guests right now; try again later.");
        }
        s.next_guest -= 1;
        let id = s.next_guest;
        let key = crate::meetings::new_token();
        s.guests.insert(id, Guest { name: name.to_string(), key: key.clone(), place });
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
        let name = s.guests.get(&guest).map(|g| g.name.clone()).unwrap_or_default();
        if let Some(call) = s.calls.values().find(|c| c.chat == place).cloned() {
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

    /// The running call of a conversation.
    pub fn active(&self, chat: i64) -> Option<Call> {
        self.lock().calls.values().find(|c| c.chat == chat).cloned()
    }

    /// A notice about a conversation (`typing`, `read`) for some people,
    /// outside any call.
    pub fn tell(&self, to: &[i64], chat: i64, from: i64, kind: &str, data: Value, now: i64) {
        let mut s = self.lock();
        let place = Call { id: 0, chat, started_by: from, started: now, video: false, members: Vec::new(), ringing: Vec::new() };
        for t in to.iter().filter(|t| **t != from) {
            s.send(*t, &place, from, kind, data.clone(), now);
        }
        drop(s);
        self.wake();
    }

    /// Calls ringing for `user` right now.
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
        s.next += 1;
        let ringing: Vec<i64> = members.iter().copied().filter(|m| *m != by).collect();
        let call = Call { id: s.next, chat, started_by: by, started: now, video, members: vec![by], ringing: ringing.clone() };
        s.seen.insert(by, now);
        for r in ringing {
            s.send(r, &call, by, "ring", json!({ "video": video }), now);
        }
        s.calls.insert(call.id, call.clone());
        drop(s);
        self.wake();
        Ok((call, true))
    }

    /// Join a call (answering it if it rang).
    pub fn join(&self, id: i64, user: i64, now: i64) -> Result<Call> {
        let mut s = self.lock();
        let Some(mut call) = s.calls.get(&id).cloned() else { bail!("The call has ended.") };
        if call.members.contains(&user) {
            return Ok(call);
        }
        if call.members.len() >= MAX_IN_CALL {
            bail!("The call is full.");
        }
        call.ringing.retain(|r| *r != user);
        for m in call.members.clone() {
            s.send(m, &call, user, "joined", json!({}), now);
        }
        // Other open windows of the same person stop ringing.
        s.send(user, &call, user, "ring-end", json!({}), now);
        call.members.push(user);
        s.seen.insert(user, now);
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

    /// Pass a WebRTC message from one person in a call to another.
    pub fn relay(&self, id: i64, from: i64, to: i64, data: Value, now: i64) -> Result<()> {
        let mut s = self.lock();
        let Some(call) = s.calls.get(&id).cloned() else { bail!("The call has ended.") };
        if from == to || !call.members.contains(&from) || !call.members.contains(&to) {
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
        let mut s = self.lock();
        s.seen.insert(user, now);
        let ended = s.prune(now);
        let list: Vec<Signal> = s.inbox.get(&user).map(|q| q.iter().filter(|x| x.seq > after).cloned().collect()).unwrap_or_default();
        (list, s.seq, ended)
    }

    /// Wait up to `timeout` for messages for `user` after `after`.
    pub async fn wait(&self, user: i64, after: i64, timeout: Duration) -> (Vec<Signal>, i64, Vec<(Call, Left)>) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            let r = self.poll(user, after, crate::store::now());
            if !r.0.is_empty() || !r.2.is_empty() || tokio::time::Instant::now() >= deadline {
                return r;
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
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
