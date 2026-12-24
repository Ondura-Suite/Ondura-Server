//! Federation between two (or three) servers in one process: discovery and
//! calls go straight to the other server's handler, signatures and policy
//! are checked as on the network.

use std::sync::{Arc, Mutex, RwLock, Weak};

use axum::body::Bytes;
use serde_json::json;

use super::*;
use crate::app::{App, LiveConfig, SettingsOverrides};
use crate::webmail::chat_api;

/// The servers of the running tests. Only named here, not kept: each holds
/// several database connections until its test is over.
static SERVERS: Mutex<Vec<Weak<App>>> = Mutex::new(Vec::new());

fn servers() -> Vec<Shared> {
    let mut all = SERVERS.lock().unwrap();
    all.retain(|a| a.strong_count() > 0);
    all.iter().filter_map(Weak::upgrade).collect()
}

fn by_domain(domain: &str) -> Option<Shared> {
    servers().into_iter().find(|a| a.store.is_local_domain(domain).unwrap())
}

pub(super) fn fake_discover(domain: &str) -> Option<Remote> {
    let app = by_domain(domain)?;
    read_document(discovery(&app)?.to_string().as_bytes(), domain, false).ok()
}

/// Where all calls come from.
const THEM: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// Servers that take a call and never answer.
fn stuck() -> &'static Mutex<Vec<String>> {
    static S: Mutex<Vec<String>> = Mutex::new(Vec::new());
    &S
}

pub(super) async fn fake_call(base: &str, path: &str, _host: &str, time: i64, sig: &str, body: &[u8]) -> Option<Answer> {
    if stuck().lock().unwrap().iter().any(|h| base.ends_with(h.as_str())) {
        return std::future::pending().await;
    }
    let app = servers().into_iter().find(|a| format!("https://{}", a.hostname()) == base)?;
    let mut h = axum::http::HeaderMap::new();
    h.insert("ondura-fed-time", time.to_string().parse().unwrap());
    h.insert("ondura-fed-signature", sig.parse().unwrap());
    let res = handle(&app, &axum::http::Method::POST, path, &h, body, THEM).await;
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), MAX_BODY).await.ok()?;
    Some(Answer { status, body: serde_json::from_slice(&bytes).unwrap_or(Value::Null) })
}

/// A server for `<name>-<random>.test` with one person, `niklas@…`.
fn server(name: &str) -> (Shared, User, String) {
    let domain = format!("{name}-{}.test", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let store = Store::open_memory().unwrap();
    store.add_domain(&domain).unwrap();
    let user = store.create_user(&format!("niklas@{domain}"), &format!("Niklas {name}"), "pw", "user").unwrap();
    let dir = std::env::temp_dir().join(format!("ondura-fed-{}", uuid::Uuid::new_v4().simple()));
    let cfg: crate::config::Config = toml::from_str(&format!("hostname = \"mail.{domain}\"\ndata_dir = {:?}\n", dir.to_string_lossy())).unwrap();
    let app = Arc::new(App {
        cfg: LiveConfig::new(cfg),
        config_path: None,
        store,
        settings: RwLock::new(SettingsOverrides::default()),
        smtp_tls: None,
        https_tls: None,
        dns: None,
        dnssec: None,
        queue_wake: tokio::sync::Notify::new(),
        calls: Default::default(),
        copies: Default::default(),
        services: Default::default(), rooms: Default::default(),
    });
    SERVERS.lock().unwrap().push(Arc::downgrade(&app));
    (app, user, domain)
}

fn set_policy(app: &App, f: FederationSettings) {
    app.update_settings(&SettingsOverrides { federation: Some(f), ..Default::default() }).unwrap();
}

fn b(v: Value) -> Bytes {
    Bytes::from(serde_json::to_vec(&v).unwrap())
}

async fn post(app: &Shared, user: &User, chat: i64, text: &str, reply: Option<i64>) -> Result<Value, (axum::http::StatusCode, String)> {
    chat_api::post(app, user, &b(json!({ "chat": chat, "body": text, "reply_to": reply })))
}

fn messages(app: &Shared, user: &User, chat: i64) -> Vec<crate::chat::ChatMessage> {
    app.store.chat_messages(chat, 0, 0, 50).unwrap().into_iter().filter(|_| app.store.chat_joined(chat, user.id).unwrap().is_some()).collect()
}

#[tokio::test]
async fn messages_are_deleted_only_within_two_hours() {
    let (a, anna, dom) = server("gamma");
    let ben = a.store.create_user(&format!("ben@{dom}"), "Ben", "pw", "user").unwrap();
    let chat = a.store.direct_chat(anna.id, ben.id).unwrap();
    let old = post(&a, &anna, chat, "Alt", None).await.unwrap()["message"]["id"].as_i64().unwrap();
    let new = post(&a, &anna, chat, "Neu", None).await.unwrap()["message"]["id"].as_i64().unwrap();
    a.store.db().execute("UPDATE chat_messages SET created = created - 7300 WHERE id = ?1", [old]).unwrap();
    // Too old: refused, also for the server, and the message stays.
    let e = chat_api::edit(&a, &anna, &b(json!({ "id": old })), true).unwrap_err();
    assert_eq!(e.0, axum::http::StatusCode::FORBIDDEN);
    assert!(!a.store.chat_message(old).unwrap().unwrap().deleted);
    // Recent: deleted, and only once.
    chat_api::edit(&a, &anna, &b(json!({ "id": new })), true).unwrap();
    assert!(a.store.chat_message(new).unwrap().unwrap().deleted);
    assert!(chat_api::edit(&a, &anna, &b(json!({ "id": new })), true).is_err());
    // Someone else's message: never.
    let theirs = post(&a, &ben, chat, "Hallo", None).await.unwrap()["message"]["id"].as_i64().unwrap();
    assert!(chat_api::edit(&a, &anna, &b(json!({ "id": theirs })), true).is_err());
    // The Admin Center's rules: no limit, then no deleting or editing at all.
    let set = |m: crate::chat::MeetSettings| a.update_settings(&crate::app::SettingsOverrides { meet: Some(m), ..Default::default() }).unwrap();
    set(crate::chat::MeetSettings { delete_minutes: 0, ..Default::default() });
    chat_api::edit(&a, &anna, &b(json!({ "id": old })), true).unwrap();
    let next = post(&a, &anna, chat, "Noch eine", None).await.unwrap()["message"]["id"].as_i64().unwrap();
    set(crate::chat::MeetSettings { allow_delete: false, allow_edit: false, ..Default::default() });
    assert_eq!(chat_api::edit(&a, &anna, &b(json!({ "id": next })), true).unwrap_err().0, axum::http::StatusCode::FORBIDDEN);
    assert_eq!(chat_api::edit(&a, &anna, &b(json!({ "id": next, "body": "x" })), false).unwrap_err().0, axum::http::StatusCode::FORBIDDEN);
    // Polls, typing and read receipts follow the settings too.
    set(crate::chat::MeetSettings { allow_polls: false, read_receipts: false, max_group: 2, ..Default::default() });
    assert!(chat_api::poll(&a, &anna, &b(json!({ "chat": chat, "question": "?", "options": ["a", "b"] }))).is_err());
    chat_api::read(&a, &ben, &b(json!({ "chat": chat }))).unwrap();
    let got = chat_api::get(&a, &anna, &format!("id={chat}")).unwrap();
    assert!(got["members"].as_array().unwrap().iter().filter(|m| m["userId"] != anna.id).all(|m| m["lastRead"] == 0));
    assert_eq!(chat_api::list(&a, &anna).unwrap()["rules"]["maxGroup"], 2);
}

#[tokio::test]
async fn request_accept_chat_edit_block() {
    let (a, anna, _) = server("alpha");
    let (bsrv, ben, bdom) = server("beta");
    let ben_addr = ben.email.clone();

    // Found by the exact address; nobody else.
    let found = lookup(&a, &anna, &ben_addr).await.unwrap();
    assert_eq!((found["found"].as_bool(), found["name"].as_str()), (Some(true), Some("Niklas beta")));
    assert_eq!(lookup(&a, &anna, &format!("nobody@{bdom}")).await.unwrap()["found"], false);

    // Asking: waiting here, a request there.
    let chat_a = open_chat(&a, &anna, &ben_addr).await.unwrap();
    assert_eq!(a.store.fed_contact_of(anna.id, &ben_addr).unwrap().unwrap().state, "pending_out");
    let theirs = bsrv.store.fed_contact_of(ben.id, &anna.email).unwrap().unwrap();
    assert_eq!((theirs.state.as_str(), theirs.name.as_str()), ("pending_in", "Niklas alpha"));
    let chat_b = bsrv.store.chat_fed_contact_chat(theirs.id).unwrap().unwrap();
    // Asking again keeps the conversation.
    assert_eq!(open_chat(&a, &anna, &ben_addr).await.unwrap(), chat_a);

    // Writing before the answer: it waits in the request.
    let first = post(&a, &anna, chat_a, "Hallo Ben, hier Anna", None).await.unwrap();
    send_due(&a).await.unwrap();
    let got = messages(&bsrv, &ben, chat_b);
    assert_eq!(got.iter().map(|m| (m.author.as_str(), m.body.as_str())).collect::<Vec<_>>(), [("Niklas alpha", "Hallo Ben, hier Anna")]);
    assert_eq!(bsrv.store.chat_unread(ben.id).unwrap(), 1);
    let list = chat_api::list(&bsrv, &ben).unwrap();
    assert_eq!(list["chats"][0]["external"]["state"], "pending_in");
    assert_eq!(list["chats"][0]["members"].as_array().unwrap().iter().filter(|m| m["external"] == true).count(), 1);
    // Text only with other organisations.
    assert!(chat_api::react(&bsrv, &ben, &b(json!({ "id": got[0].id, "emoji": "👍" }))).is_err());

    // Answering accepts; the answer quotes Anna's message on both sides.
    post(&bsrv, &ben, chat_b, "Hallo Anna!", Some(got[0].id)).await.unwrap();
    assert_eq!(bsrv.store.fed_contact_of(ben.id, &anna.email).unwrap().unwrap().state, "accepted");
    send_due(&bsrv).await.unwrap();
    assert_eq!(a.store.fed_contact_of(anna.id, &ben_addr).unwrap().unwrap().state, "accepted");
    let at_a = messages(&a, &anna, chat_a);
    assert_eq!(at_a.len(), 2);
    assert_eq!((at_a[1].body.as_str(), at_a[1].user_id < 0), ("Hallo Anna!", true));
    assert_eq!(at_a[1].reply.as_ref().map(|q| q.id), Some(first["message"]["id"].as_i64().unwrap()));

    // Anna answers Ben's message: it quotes his on his side.
    post(&a, &anna, chat_a, "Schön!", Some(at_a[1].id)).await.unwrap();
    send_due(&a).await.unwrap();
    let at_b = messages(&bsrv, &ben, chat_b);
    assert_eq!(at_b[2].reply.as_ref().map(|q| q.author.as_str()), Some("Niklas beta"));

    // Edits and deletions follow.
    let id = first["message"]["id"].as_i64().unwrap();
    chat_api::edit(&a, &anna, &b(json!({ "id": id, "body": "Hallo Ben, hier ist Anna" })), false).unwrap();
    send_due(&a).await.unwrap();
    assert_eq!(messages(&bsrv, &ben, chat_b)[0].body, "Hallo Ben, hier ist Anna");
    chat_api::edit(&a, &anna, &b(json!({ "id": id })), true).unwrap();
    send_due(&a).await.unwrap();
    assert!(messages(&bsrv, &ben, chat_b)[0].deleted);

    // Ben blocks Anna: she can't write any more, and his server refuses.
    contact_action(&bsrv, &ben, &anna.email, "block").unwrap();
    send_due(&bsrv).await.unwrap();
    assert_eq!(a.store.fed_contact_of(anna.id, &ben_addr).unwrap().unwrap().state, "declined");
    assert!(post(&a, &anna, chat_a, "Hallo?", None).await.is_err());
    let msg = json!({ "from": anna.email, "to": ben_addr, "uid": "999", "body": "x" });
    assert_eq!(call(&a, &bdom, "message", &msg).await.unwrap().error(), "not accepted");
    // Unblocking forgets her; a new request starts over.
    contact_action(&bsrv, &ben, &anna.email, "unblock").unwrap();
    assert!(bsrv.store.fed_contact_of(ben.id, &anna.email).unwrap().is_none());
}

#[tokio::test]
async fn policy_trust_and_signatures() {
    let (a, anna, adom) = server("gamma");
    let (bsrv, ben, bdom) = server("delta");
    let (c, carla, cdom) = server("epsilon");

    // Delta trusts gamma: no request, and free/busy is shared.
    set_policy(&bsrv, FederationSettings { trusted: vec![TrustedDomain { domain: adom.clone(), host: String::new() }], ..Default::default() });
    let chat = open_chat(&a, &anna, &ben.email).await.unwrap();
    assert!(chat > 0);
    assert_eq!(a.store.fed_contact_of(anna.id, &ben.email).unwrap().unwrap().state, "accepted");
    assert_eq!(bsrv.store.fed_contact_of(ben.id, &anna.email).unwrap().unwrap().state, "accepted");
    let start = 1_800_000_000i64;
    let event = json!({ "uid": "f1", "subject": "Geheim", "start": start, "end": start + 3600, "tz": "UTC" });
    crate::webmail::calendar_api::save(&bsrv, &ben, &b(json!({ "event": event }))).await.unwrap();
    let fb = crate::webmail::calendar_api::freebusy(&a, &anna, &format!("from={}&to={}&emails={}", start - 3600, start + 7200, ben.email.replace('@', "%40"))).await.unwrap();
    let p = &fb["people"][0];
    assert_eq!((p["known"].as_bool(), p["external"].as_bool(), p["busy"][0]["start"].as_i64()), (Some(true), Some(true), Some(start)));
    assert!(p["busy"][0]["subject"].is_null());
    // Epsilon is no partner of delta and no contact of Ben: nothing shared.
    let fb = remote_free_busy(&c, &carla, std::slice::from_ref(&ben.email), start - 3600, start + 7200).await;
    assert_eq!(fb[&ben.email]["known"], false);

    // Only trusted domains: epsilon is refused, both ways.
    set_policy(&bsrv, FederationSettings { mode: Mode::TrustedOnly, trusted: vec![TrustedDomain { domain: adom.clone(), host: String::new() }], ..Default::default() });
    assert!(open_chat(&c, &carla, &ben.email).await.is_err());
    assert_eq!(lookup(&c, &carla, &ben.email).await.unwrap()["found"], false);
    // A blocked domain (and its subdomains) is refused here too.
    set_policy(&c, FederationSettings { blocked: vec![bdom.clone()], ..Default::default() });
    assert_eq!(access(&c.federation(), &format!("sub.{bdom}")), Access::Blocked);
    assert_eq!(lookup(&c, &carla, &ben.email).await.unwrap()["allowed"], false);
    // Off: no discovery document, no calls.
    set_policy(&c, FederationSettings { mode: Mode::Off, ..Default::default() });
    assert!(discovery(&c).is_none());
    assert!(open_chat(&c, &carla, &ben.email).await.is_err());

    // A call signed with another key, or replayed later, is refused.
    let raw = serde_json::to_vec(&json!({ "from": anna.email, "address": ben.email })).unwrap();
    let path = "/federation/v1/lookup";
    let t = now();
    let host = bsrv.hostname().to_string();
    let forged = sign(&c.store, "POST", path, &host, t, &raw).unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert("ondura-fed-time", t.to_string().parse().unwrap());
    h.insert("ondura-fed-signature", forged.parse().unwrap());
    assert_eq!(handle(&bsrv, &axum::http::Method::POST, path, &h, &raw, THEM).await.status(), 401);
    let good = sign(&a.store, "POST", path, &host, t - 600, &raw).unwrap();
    h.insert("ondura-fed-time", (t - 600).to_string().parse().unwrap());
    h.insert("ondura-fed-signature", good.parse().unwrap());
    assert_eq!(handle(&bsrv, &axum::http::Method::POST, path, &h, &raw, THEM).await.status(), 401);
    let good = sign(&a.store, "POST", path, &host, t, &raw).unwrap();
    h.insert("ondura-fed-time", t.to_string().parse().unwrap());
    h.insert("ondura-fed-signature", good.parse().unwrap());
    assert_eq!(handle(&bsrv, &axum::http::Method::POST, path, &h, &raw, THEM).await.status(), 200);
    let _ = cdom;
}

#[tokio::test]
async fn another_server_changes_only_what_its_people_wrote() {
    let (a, anna, _) = server("theta");
    let (bsrv, ben, bdom) = server("iota");
    let chat_a = open_chat(&a, &anna, &ben.email).await.unwrap();
    let chat_b = bsrv.store.fed_contact_chat(&bsrv.store.fed_contact_of(ben.id, &anna.email).unwrap().unwrap()).unwrap();
    post(&a, &anna, chat_a, "Kannst du liefern?", None).await.unwrap();
    send_due(&a).await.unwrap();
    post(&bsrv, &ben, chat_b, "Nein, leider nicht.", None).await.unwrap();
    // Without the number of one of Anna's messages nothing changes, above
    // all not what Ben wrote.
    for uid in [json!(""), json!(null), json!("2"), json!("999")] {
        let edit = json!({ "from": anna.email, "to": ben.email, "uid": uid, "body": "Ja, sofort!" });
        call(&a, &bdom, "edit", &edit).await.unwrap();
        call(&a, &bdom, "edit", &json!({ "from": anna.email, "to": ben.email, "uid": uid, "deleted": true })).await.unwrap();
    }
    let got = messages(&bsrv, &ben, chat_b);
    assert_eq!(got.iter().map(|m| (m.body.as_str(), m.deleted)).collect::<Vec<_>>(), [("Kannst du liefern?", false), ("Nein, leider nicht.", false)]);
}

#[tokio::test]
async fn nobody_accepts_their_own_request() {
    let (a, anna, _) = server("kappa");
    let (bsrv, ben, bdom) = server("lambda");
    let ask = |action: &str| json!({ "from": anna.email, "fromName": "Anna", "to": ben.email, "action": action });
    let state = || bsrv.store.fed_contact_of(ben.id, &anna.email).unwrap().map(|c| c.state).unwrap_or_default();
    // Asked, taken back and "accepted" by the one who asked.
    for action in ["accept", "request", "accept", "decline", "accept", "request", "accept"] {
        call(&a, &bdom, "contact", &ask(action)).await.unwrap();
        assert_ne!(state(), "accepted", "after {action}");
    }
    let fb = remote_free_busy(&a, &anna, std::slice::from_ref(&ben.email), 1_800_000_000, 1_800_003_600).await;
    assert_eq!(fb[&ben.email]["known"], false);
}

#[tokio::test]
async fn made_up_people_fill_nothing() {
    let (a, _, adom) = server("my");
    let (bsrv, ben, bdom) = server("ny");
    // One server's requests to a person end at some point, as requests and
    // as messages, and the person stays reachable for others.
    let mut taken = 0;
    for n in 0..2 * MAX_REQUESTS_FROM {
        let from = format!("p{n}@{adom}");
        let (op, body) = if n % 2 == 0 { ("contact", json!({ "from": from, "to": ben.email, "action": "request" })) } else { ("message", json!({ "from": from, "to": ben.email, "uid": "1", "body": "Hallo" })) };
        let answer = call(&a, &bdom, op, &body).await.unwrap();
        assert!(answer.ok() || answer.status == 429, "{answer:?}");
        taken += answer.ok() as i64;
    }
    assert_eq!((taken, bsrv.store.fed_contacts(ben.id).unwrap().len() as i64), (MAX_REQUESTS_FROM, MAX_REQUESTS_FROM));
    let (c, carla, _) = server("xi");
    assert!(open_chat(&c, &carla, &ben.email).await.is_ok());
    // An address nobody has leads to nobody, also where its mail is taken.
    bsrv.store.add_alias(&format!("@{bdom}"), ben.id).unwrap();
    assert_eq!(lookup(&c, &carla, &format!("chefin@{bdom}")).await.unwrap()["found"], false);
    assert!(open_chat(&c, &carla, &format!("chefin@{bdom}")).await.is_err());
}

#[test]
fn settings_are_cleaned() {
    let mut s = FederationSettings {
        trusted: vec![TrustedDomain { domain: " Partner.DE ".into(), host: "https://Mail.Partner.de/".into() }, TrustedDomain { domain: "partner.de".into(), host: String::new() }],
        blocked: vec!["Spam.example".into(), "spam.example".into()],
        ..Default::default()
    };
    s.validate().unwrap();
    assert_eq!(s.trusted, [TrustedDomain { domain: "partner.de".into(), host: "mail.partner.de".into() }]);
    assert_eq!(s.blocked, ["spam.example"]);
    assert_eq!(access(&s, "partner.de"), Access::Trusted);
    assert_eq!(access(&s, "other.org"), Access::Open);
    let mut both = FederationSettings { trusted: vec![TrustedDomain { domain: "x.de".into(), host: String::new() }], blocked: vec!["x.de".into()], ..Default::default() };
    assert!(both.validate().is_err());
    // The key stays the same once made.
    let (s, _) = crate::store::test_store();
    assert_eq!(public_key(&s).unwrap(), public_key(&s).unwrap());
}

#[test]
fn what_was_found_is_remembered_within_bounds() {
    let remote = |n: usize| Remote { base: format!("https://s{n}.example"), key: String::new(), configured: false };
    let mut map = HashMap::new();
    let t0 = Instant::now();
    let later = |secs: u64| t0 + Duration::from_secs(secs);
    remember(&mut map, "partner.example", Found::Server(remote(0)), t0);
    remember(&mut map, "nobody.example", Found::Nothing("no server".into()), t0);
    // Known for an hour; a forced new look only after five minutes.
    assert!(recall(&map, "partner.example", false, later(3000)).unwrap().is_ok());
    assert!(recall(&map, "partner.example", true, later(200)).unwrap().is_ok());
    assert!(recall(&map, "partner.example", true, later(400)).is_none());
    assert!(recall(&map, "partner.example", false, later(3700)).is_none());
    // "Nothing there" holds for five minutes, also against a forced look.
    assert!(recall(&map, "nobody.example", true, later(200)).unwrap().is_err());
    assert!(recall(&map, "nobody.example", false, later(400)).is_none());
    assert!(recall(&map, "other.example", false, t0).is_none());
    // Any number of made-up domains keeps the map at its size, and they
    // push each other out before a server that was found.
    for n in 0..3 * MAX_FOUND {
        remember(&mut map, &format!("d{n}.example"), Found::Nothing("no server".into()), later(10));
    }
    assert_eq!(map.len(), MAX_FOUND);
    assert!(recall(&map, "partner.example", false, later(20)).unwrap().is_ok());
    // When everything remembered is a server, the oldest goes.
    let mut map = HashMap::new();
    for n in 0..MAX_FOUND + 5 {
        remember(&mut map, &format!("d{n}.example"), Found::Server(remote(n)), later(n as u64));
    }
    assert_eq!(map.len(), MAX_FOUND);
    assert!(!map.contains_key("d0.example") && map.contains_key(&format!("d{}.example", MAX_FOUND + 4)));
}

/// A server that doesn't answer holds up only what goes there, and the
/// messages to one person arrive in their order.
#[tokio::test]
async fn a_slow_server_holds_up_nobody_else() {
    let (a, anna, _) = server("kappa");
    let (_slow, sam, slow_domain) = server("lambda");
    let (fast, ben, _) = server("my");
    let to_sam = open_chat(&a, &anna, &sam.email).await.unwrap();
    let to_ben = open_chat(&a, &anna, &ben.email).await.unwrap();
    let from_anna = fast.store.fed_contact_chat(&fast.store.fed_contact_of(ben.id, &anna.email).unwrap().unwrap()).unwrap();
    stuck().lock().unwrap().push(slow_domain);
    post(&a, &anna, to_sam, "Hallo Sam", None).await.unwrap();
    for text in ["eins", "zwei", "drei"] {
        post(&a, &anna, to_ben, text, None).await.unwrap();
    }
    let worker = tokio::spawn(run(a.clone()));
    let mut got = Vec::new();
    for _ in 0..100 {
        got = messages(&fast, &ben, from_anna).into_iter().map(|m| m.body).collect();
        if got.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    worker.abort();
    assert_eq!(got, ["eins", "zwei", "drei"]);
    assert_eq!(a.store.fed_outbox_state().unwrap().0, 1);

    // One that waits for its next try keeps the later ones behind it.
    let sam_id = a.store.fed_contact_of(anna.id, &sam.email).unwrap().unwrap().id;
    post(&a, &anna, to_sam, "Noch da?", None).await.unwrap();
    a.store.pause_fed(&[sam_id], 60, "no answer").unwrap();
    assert!(a.store.due_fed().unwrap().is_empty() && a.store.next_fed(sam_id).unwrap().is_none());
    a.store.pause_fed(&[sam_id], 0, "").unwrap();
    assert_eq!(a.store.next_fed(sam_id).unwrap().map(|p| (p.attempts, p.body.contains("Hallo Sam"))), Some((2, true)));
}

/// What another server says about itself makes one plain address, and
/// nothing in it ends the lookup.
#[test]
fn discovery_documents_are_checked() {
    let key = B64.encode([7u8; 32]);
    let read = |base: &str, server: &str, key: &str, domains: &[&str]| read_document(json!({ "protocol": 1, "server": server, "base": base, "key": key, "domains": domains, "capabilities": ["chat"] }).to_string().as_bytes(), "partner.example", false);
    let r = read("https://mail.partner.example/", "mail.partner.example", &format!(" {key}\n"), &["other.example", "Partner.Example"]).unwrap();
    assert_eq!((r.base.as_str(), r.key.as_str(), r.configured), ("https://mail.partner.example", key.as_str(), false));
    assert_eq!(read("https://[2001:db8::1]:8443", "", &key, &["partner.example"]).unwrap().base, "https://[2001:db8::1]:8443");
    // A long name that would be cut within a letter.
    assert!(read("https://mail.partner.example", &format!("{}ü", "x".repeat(299)), &key, &["partner.example"]).is_ok());
    for base in ["http://mail.partner.example", "https://", "https://mail.partner.example/elsewhere", "https://mail.partner.example?x=", "https://a@mail.partner.example", "https://mail.partner.example\r\nX: y", "https://mäil.partner.example"] {
        assert!(read(base, "", &key, &["partner.example"]).is_err(), "{base}");
    }
    assert!(read("https://mail.partner.example", "", "abc", &["partner.example"]).is_err());
    assert!(read("https://mail.partner.example", "", &key, &["other.example"]).is_err());
    assert!(read_document(b"<html>", "partner.example", false).is_err());
}

#[test]
fn servers_named_in_dns() {
    let r = |priority: u16, weight: u16, port: u16, name: &str| (priority, weight, port, name.to_string());
    assert_eq!(targets(vec![r(20, 0, 443, "b.example."), r(10, 5, 443, "a.example."), r(10, 50, 8443, "XN--A.example.")]), ["xn--a.example:8443", "a.example", "b.example"]);
    // No more than a few, and only names.
    assert_eq!(targets((0..50).map(|n| r(n, 0, 443, &format!("s{n}.example."))).collect()), ["s0.example", "s1.example", "s2.example"]);
    assert_eq!(targets(vec![r(0, 0, 443, "."), r(0, 0, 443, "a\\032b.example."), r(0, 0, 443, "x/y.example."), r(0, 0, 443, "ok.example.")]), ["ok.example"]);
}

/// Strangers' calls don't use up the lookups of the people here, and one
/// address not those of the others.
#[tokio::test]
async fn strangers_wait_among_themselves() {
    let ip = |n: u8| Asker::Stranger(IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, n)));
    let mut held = Vec::new();
    for n in 0..LOOKUPS_PER_ADDRESS {
        held.push(leave_to_look(ip(1)).await.unwrap_or_else(|| panic!("{n}")));
    }
    assert!(leave_to_look(ip(1)).await.is_none());
    for n in 2..100 {
        while let Some(l) = leave_to_look(ip(n)).await {
            held.push(l);
        }
    }
    assert_eq!(held.len(), LOOKUPS_AT_ONCE);
    assert!(leave_to_look(ip(200)).await.is_none());
    assert!(leave_to_look(Asker::Ours).await.is_some());
    held.clear();
    assert!(leave_to_look(ip(1)).await.is_some());
}

#[test]
fn only_times_come_from_other_servers() {
    let p = json!({
        "email": "Ben@Partner.example", "known": true, "name": format!("Ben\n{}", "ü".repeat(500)), "more": "x".repeat(1000),
        "busy": [
            { "start": 100, "end": 200, "status": "oof", "subject": "<b>hello</b>", "id": 7 },
            { "start": 150, "end": 160, "status": "<script>" },
            { "start": "100", "end": 200 }, { "start": 300, "end": 100 }, { "start": 5000, "end": 6000 }, { "end": 5 }, "x", null,
        ],
    });
    let got = busy_person("ben@partner.example", &p, 0, 1000);
    assert_eq!(got["busy"], json!([{ "start": 100, "end": 200, "status": "oof" }, { "start": 150, "end": 160, "status": "busy" }]));
    assert_eq!((got["email"].as_str(), got["known"].as_bool(), got["name"].as_str().map(|n| n.chars().count())), (Some("ben@partner.example"), Some(true), Some(200)));
    assert_eq!(got.as_object().unwrap().len(), 4);
    let odd = busy_person("x@y.example", &json!({ "known": "yes", "busy": { "start": 1 } }), 0, 10);
    assert_eq!((odd["known"].as_bool(), odd["busy"].as_array().map(Vec::len)), (Some(false), Some(0)));
    let a = Answer { status: 500, body: json!({ "error": format!("no\r\nway {}", "ä".repeat(5000)) }) };
    assert!(a.error().starts_with("noway ä") && a.error().chars().count() == 200);
}

/// A call that can't be checked just now comes again; one with a wrong
/// signature is refused.
#[tokio::test]
async fn a_sender_not_found_tries_again() {
    let (a, anna, _) = server("omikron");
    let (bsrv, ben, _) = server("pi");
    let raw = serde_json::to_vec(&json!({ "from": "x@nowhere.example", "address": ben.email })).unwrap();
    let t = now();
    let mut h = axum::http::HeaderMap::new();
    h.insert("ondura-fed-time", t.to_string().parse().unwrap());
    h.insert("ondura-fed-signature", sign(&a.store, "POST", "/federation/v1/lookup", bsrv.hostname(), t, &raw).unwrap().parse().unwrap());
    assert_eq!(handle(&bsrv, &axum::http::Method::POST, "/federation/v1/lookup", &h, &raw, THEM).await.status(), 503);
    let _ = anna;
}
