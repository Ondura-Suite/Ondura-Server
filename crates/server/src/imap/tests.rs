//! IMAP integration tests driving the session over a real loopback socket.
#![cfg(test)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::app::App;
use crate::store::{NewMail, now};

/// Start a session bound to a loopback socket and return the client end.
async fn connect() -> (TcpStream, crate::store::User, crate::app::Shared) {
    let (app, user) = App::test();
    // Seed two messages into the inbox.
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    for n in 0..2 {
        let raw = format!("From: Max <max@other.org>\r\nTo: niklas@example.com\r\nSubject: Angebot {n}\r\nMessage-ID: <m{n}@x>\r\n\r\nHallo Niklas, Angebot Nummer {n}.");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now() + n, writer: "smtp" }).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app2 = app.clone();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = super::session(app2, tcp, false, "127.0.0.1".parse().unwrap(), &crate::netlimit::tests::connection()).await;
    });
    let client = TcpStream::connect(addr).await.unwrap();
    (client, user, app)
}

/// Send a line and read until a line beginning with `tag `.
async fn cmd(client: &mut TcpStream, line: &str) -> String {
    client.write_all(line.as_bytes()).await.unwrap();
    client.write_all(b"\r\n").await.unwrap();
    let tag = line.split(' ').next().unwrap().to_string();
    read_until_tag(client, &tag).await
}

async fn read_until_tag(client: &mut TcpStream, tag: &str) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = client.read(&mut tmp).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf);
        if text.lines().any(|l| l.starts_with(&format!("{tag} "))) {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn read_greeting(client: &mut TcpStream) {
    let mut tmp = [0u8; 1024];
    let n = client.read(&mut tmp).await.unwrap();
    let s = String::from_utf8_lossy(&tmp[..n]);
    assert!(s.contains("* OK"), "{s}");
}

#[tokio::test]
async fn login_select_fetch_flow() {
    let (mut c, _user, _app) = connect().await;
    read_greeting(&mut c).await;

    let r = cmd(&mut c, "a1 LOGIN niklas@example.com secret").await;
    assert!(r.contains("a1 OK"), "{r}");

    let r = cmd(&mut c, "a2 LIST \"\" \"*\"").await;
    assert!(r.contains("INBOX"), "{r}");

    let r = cmd(&mut c, "a3 SELECT INBOX").await;
    assert!(r.contains("2 EXISTS"), "{r}");
    assert!(r.contains("[UIDVALIDITY"), "{r}");
    assert!(r.contains("a3 OK"), "{r}");

    // FETCH flags + envelope by sequence.
    let r = cmd(&mut c, "a4 FETCH 1:2 (UID FLAGS ENVELOPE RFC822.SIZE)").await;
    assert!(r.contains("* 1 FETCH"), "{r}");
    assert!(r.contains("* 2 FETCH"), "{r}");
    assert!(r.contains("Angebot 0"), "{r}");
    assert!(r.contains("a4 OK"), "{r}");

    // UID FETCH body, which also marks \Seen.
    let r = cmd(&mut c, "a5 UID FETCH 1 (BODY[])").await;
    assert!(r.contains("Hallo Niklas"), "{r}");
    assert!(r.contains("a5 OK"), "{r}");

    // STORE a flag.
    let r = cmd(&mut c, "a6 STORE 2 +FLAGS (\\Flagged)").await;
    assert!(r.contains("\\Flagged"), "{r}");

    // SEARCH by body text.
    let r = cmd(&mut c, "a7 SEARCH BODY \"Nummer 1\"").await;
    assert!(r.contains("* SEARCH 2"), "{r}");

    // UID SEARCH ALL returns uids.
    let r = cmd(&mut c, "a8 UID SEARCH ALL").await;
    assert!(r.contains("* SEARCH"), "{r}");

    let r = cmd(&mut c, "a9 LOGOUT").await;
    assert!(r.contains("a9 OK") || r.contains("BYE"), "{r}");
}

/// Send a line and return the bytes up to the tagged answer.
async fn cmd_raw(client: &mut TcpStream, line: &str) -> Vec<u8> {
    client.write_all(format!("{line}\r\n").as_bytes()).await.unwrap();
    let done = format!("\r\n{} OK", line.split(' ').next().unwrap()).into_bytes();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while !buf.windows(done.len()).any(|w| w == done) || !buf.ends_with(b"\r\n") {
        let n = client.read(&mut tmp).await.unwrap();
        assert!(n > 0, "{:?}", String::from_utf8_lossy(&buf));
        buf.extend_from_slice(&tmp[..n]);
    }
    buf
}

/// Whatever a sender puts into a message stays inside the answer about it:
/// a subject or name that decodes to line breaks, and bytes that aren't
/// UTF-8, once let the end of the message pass for answers of the server.
#[tokio::test]
async fn what_a_sender_wrote_stays_inside_the_answer() {
    use base64::Engine;
    let (mut c, user, app) = connect().await;
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let lines = format!("From: =?utf-8?B?{}?= <ceo@partner.example>\r\nTo: niklas@example.com\r\nSubject: =?utf-8?B?{}?=\r\n\r\nHi", b64("Boss\r\n* 2 EXPUNGE"), b64("Bill\r\n* 1 FETCH (FLAGS (\\Deleted))\r\n* BYE"));
    let tail = b")\r\n* 1 EXPUNGE\r\n* BYE from the sender\r\n* OK (";
    let bytes = [b"From: ceo@partner.example\r\nSubject: Bytes\r\n\r\n".as_slice(), &vec![0xffu8; tail.len() / 2], tail].concat();
    for (n, raw) in [lines.as_bytes(), &bytes].into_iter().enumerate() {
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw, flags: 0, received: now() + 10 + n as i64, writer: "smtp" }).unwrap();
    }
    read_greeting(&mut c).await;
    cmd(&mut c, "a1 LOGIN niklas@example.com secret").await;
    let r = cmd(&mut c, "a2 SELECT INBOX").await;
    assert!(r.contains("* 4 EXISTS"), "{r}");
    // One answer about the message, and nothing else from the server.
    let r = String::from_utf8(cmd_raw(&mut c, "a3 FETCH 3 (ENVELOPE)").await).unwrap();
    let answers: Vec<&str> = r.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert_eq!(answers.len(), 2, "{r:?}");
    assert!(answers[0].starts_with("* 3 FETCH (ENVELOPE (") && answers[0].contains("\"Boss  * 2 EXPUNGE\"") && answers[1].starts_with("a3 OK"), "{r:?}");
    // The literal holds the message, byte for byte, and the answer ends
    // right behind it.
    let r = cmd_raw(&mut c, "a4 FETCH 4 (BODY.PEEK[])").await;
    let head = format!("* 4 FETCH (BODY[] {{{}}}\r\n", bytes.len()).into_bytes();
    assert!(r.starts_with(&head), "{:?}", String::from_utf8_lossy(&r));
    assert_eq!(&r[head.len()..head.len() + bytes.len()], &bytes[..]);
    assert_eq!(&r[head.len() + bytes.len()..], b")\r\na4 OK FETCH completed\r\n");
}

#[tokio::test]
async fn append_and_expunge() {
    let (mut c, user, app) = connect().await;
    read_greeting(&mut c).await;
    cmd(&mut c, "b1 LOGIN niklas@example.com secret").await;
    cmd(&mut c, "b2 SELECT INBOX").await;

    // APPEND a new message via literal.
    let msg = "From: a@b.com\r\nSubject: Appended\r\n\r\nbody";
    let r = cmd(&mut c, &format!("b3 APPEND INBOX {{{}}}\r\n{msg}", msg.len())).await;
    assert!(r.contains("b3 OK"), "{r}");
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    assert_eq!(app.store.mailbox_items(inbox.id).unwrap().len(), 3);
    // With a date-time, that is the arrival time (imapsync keeps dates).
    let r = cmd(&mut c, &format!("b3a APPEND INBOX (\\Seen) \" 3-Mar-2020 10:00:00 +0100\" {{{}}}\r\n{msg}", msg.len())).await;
    assert!(r.contains("b3a OK"), "{r}");
    let items = app.store.mailbox_items(inbox.id).unwrap();
    assert_eq!(items.last().unwrap().received, 1_583_226_000);
    app.store.delete_item(items.last().unwrap().id, "t").unwrap();

    // Folders: no mailbox root in LIST, CREATE keeps the hierarchy.
    let r = cmd(&mut c, "b3c CREATE INBOX/Projekte/2020").await;
    assert!(r.contains("b3c OK"), "{r}");
    let r = cmd(&mut c, "b3d LIST \"\" \"*\"").await;
    assert!(r.contains("\"INBOX/Projekte/2020\"") || r.contains("INBOX/Projekte/2020"), "{r}");
    assert!(!r.contains("Root") && !r.contains("Calendar"), "{r}");
    let sub = app.store.folders(user.id).unwrap().into_iter().find(|f| f.name == "2020").unwrap();
    let mid = app.store.folder(sub.parent_id.unwrap()).unwrap().unwrap();
    assert_eq!((mid.name.as_str(), mid.parent_id), ("Projekte", Some(inbox.id)));

    // Mark the first message deleted and expunge it (moves to Trash).
    cmd(&mut c, "b4 STORE 1 +FLAGS (\\Deleted)").await;
    let r = cmd(&mut c, "b5 EXPUNGE").await;
    assert!(r.contains("1 EXPUNGE"), "{r}");
    assert_eq!(app.store.mailbox_items(inbox.id).unwrap().len(), 2);
}

#[tokio::test]
async fn idle_reports_new_mail_without_polling() {
    let (mut c, user, app) = connect().await;
    read_greeting(&mut c).await;
    assert!(cmd(&mut c, "a1 LOGIN niklas@example.com secret").await.contains("a1 OK"));
    assert!(cmd(&mut c, "a2 SELECT INBOX").await.contains("* 2 EXISTS"));
    let s = cmd(&mut c, "a3 STATUS INBOX (MESSAGES UNSEEN)").await;
    assert!(s.contains("MESSAGES 2") && s.contains("UNSEEN 2"), "{s}");
    c.write_all(b"a4 IDLE\r\n").await.unwrap();
    let mut tmp = [0u8; 256];
    let n = c.read(&mut tmp).await.unwrap();
    assert!(tmp[..n].starts_with(b"+ "));
    // A new mail is reported right away (on the store's notice), long before
    // the fallback check a minute later.
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: b"Subject: neu\r\n\r\nhi", flags: 0, received: now(), writer: "smtp" }).unwrap();
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), c.read(&mut tmp)).await.expect("no EXISTS while idling").unwrap();
    assert_eq!(&tmp[..n], b"* 3 EXISTS\r\n");
    c.write_all(b"DONE\r\n").await.unwrap();
    assert!(read_until_tag(&mut c, "a4").await.contains("a4 OK IDLE terminated"));
}

/// A command can go on over many lines, but not for ever: a line may end in
/// an empty literal, which once let a stranger fill the server's memory.
#[tokio::test]
async fn a_command_has_an_end() {
    let (mut c, _user, _app) = connect().await;
    read_greeting(&mut c).await;
    let r = cmd(&mut c, "a1 LOGIN {19+}\r\nniklas@example.com {0+}\r\n").await;
    assert!(r.contains("a1 "), "{r}");
    for (signed_in, limit) in [(false, 40_000), (true, 400_000)] {
        let (mut c, _user, _app) = connect().await;
        read_greeting(&mut c).await;
        if signed_in {
            assert!(cmd(&mut c, "a1 LOGIN niklas@example.com secret").await.contains("a1 OK"));
        }
        let line = format!("{}{{0+}}\r\n", "a ".repeat(1000));
        let mut sent = 0;
        while sent < 2_000_000 && c.write_all(line.as_bytes()).await.is_ok() {
            sent += line.len();
            // Ended from the other side?
            let mut b = [0u8; 16];
            match tokio::time::timeout(std::time::Duration::from_millis(1), c.read(&mut b)).await {
                Ok(Ok(0)) | Ok(Err(_)) => break,
                _ => {}
            }
        }
        assert!(sent < limit, "still reading after {sent} bytes");
    }
}

/// However often a FETCH names a message or a part of it, that is sent once,
/// and it names only so many parts.
#[tokio::test]
async fn asking_twice_is_answered_once() {
    let (mut c, _user, _app) = connect().await;
    read_greeting(&mut c).await;
    cmd(&mut c, "a1 LOGIN niklas@example.com secret").await;
    cmd(&mut c, "a2 SELECT INBOX").await;
    let many = format!("a3 FETCH {}2 (BODY.PEEK[] BODY.PEEK[] BODY[] RFC822.HEADER RFC822.HEADER)", "1:*,".repeat(500));
    let r = cmd(&mut c, &many).await;
    assert_eq!((r.matches(" FETCH (").count(), r.matches("BODY[] {").count(), r.matches("RFC822.HEADER {").count(), r.matches("Hallo Niklas").count()), (2, 2, 2, 2), "{r}");
    let parts: Vec<String> = (0..101).map(|n| format!("BODY.PEEK[]<{n}.5>")).collect();
    let r = cmd(&mut c, &format!("a4 FETCH 1 ({})", parts.join(" "))).await;
    assert!(r.starts_with("a4 BAD"), "{r}");
    let r = cmd(&mut c, &format!("a5 FETCH 1 ({})", parts[..100].join(" "))).await;
    assert!(r.contains("BODY[]<99> {5}") && r.contains("a5 OK"), "{r}");
    // Header lines by name, with the name in the answer.
    let r = cmd(&mut c, "a6 UID FETCH 1 (BODY.PEEK[HEADER.FIELDS (From \"Subject\")] BODY.PEEK[HEADER.FIELDS.NOT (From Subject)]<0.10>)").await;
    assert!(r.contains("BODY[HEADER.FIELDS (From \"Subject\")] {49}\r\nFrom: Max <max@other.org>\r\nSubject: Angebot 0\r\n\r\n BODY[HEADER.FIELDS.NOT (From Subject)]<0> {10}\r\nTo: niklas)"), "{r}");
    // Beyond the end there is nothing.
    let r = cmd(&mut c, "a7 FETCH 1 (BODY.PEEK[TEXT]<18446744073709551615.18446744073709551615>)").await;
    assert!(r.contains(" {0}\r\n)"), "{r}");
    // A command cut short is an answer, not the end of the connection.
    for line in ["a8 STORE 1", "a8 STORE", "a8 FETCH 1", "a8 FETCH", "a8 COPY 1", "a8 UID", "a8 SEARCH", "a8 STATUS", "a8 LIST", "a8 APPEND INBOX"] {
        assert!(cmd(&mut c, line).await.contains("a8 "), "{line}");
    }
}

#[tokio::test]
async fn search_keys() {
    let (mut c, _user, _app) = connect().await;
    read_greeting(&mut c).await;
    cmd(&mut c, "a1 LOGIN niklas@example.com secret").await;
    cmd(&mut c, "a2 SELECT INBOX").await;
    cmd(&mut c, "a3 STORE 1 +FLAGS (\\Seen \\Deleted)").await;
    let nested = format!("{}ALL{}", "(".repeat(100), ")".repeat(100));
    let long = "ALL ".repeat(300);
    for (keys, found) in [
        ("ALL", Some("1 2")),
        ("1:* NOT DELETED", Some("2")),
        ("NOT SEEN", Some("2")),
        ("OR SEEN SUBJECT \"Angebot 1\"", Some("1 2")),
        ("OR (SEEN SUBJECT \"Angebot 1\") FROM nobody", Some("")),
        ("CHARSET UTF-8 FROM max@OTHER.org UNSEEN", Some("2")),
        ("HEADER Message-ID <m1@x>", Some("2")),
        ("HEADER To \"\"", Some("1 2")),
        ("HEADER X-None \"\"", Some("")),
        ("UID 2:9,2", Some("2")),
        ("2,1,1:2", Some("1 2")),
        ("SINCE 1-Jan-2020 BEFORE 1-Jan-2100", Some("1 2")),
        ("ON 1-Jan-2020", Some("")),
        ("LARGER 10 SMALLER 100000 TEXT \"nummer 0\"", Some("1")),
        ("KEYWORD x", Some("")),
        ("NOT", None),
        ("OR SEEN", None),
        ("(ALL", None),
        (")", None),
        ("SUBJECT", None),
        ("SINCE yesterday", None),
        ("NONSENSE", None),
        (&nested, None),
        (&long, None),
    ] {
        let r = cmd(&mut c, &format!("a4 SEARCH {keys}")).await;
        match found {
            Some(f) => assert_eq!(r, format!("* SEARCH {f}\r\na4 OK SEARCH completed\r\n"), "{keys}"),
            None => assert!(r.starts_with("a4 BAD"), "{keys}: {r}"),
        }
    }
}

#[test]
fn sets_name_each_message_once() {
    use super::{in_set, parse_set};
    assert_eq!(parse_set("5,1:3,2:4,*,9:7", 12), [(1, 5), (7, 9), (12, 12)]);
    assert_eq!(parse_set("3:*", 12), [(3, 12)]);
    assert_eq!(parse_set(&"1:*,".repeat(10_000), 12), [(0, 12)]);
    let s = parse_set("1:3,7,9:*", 12);
    assert_eq!((0..15).filter(|n| in_set(&s, *n)).collect::<Vec<i64>>(), [1, 2, 3, 7, 9, 10, 11, 12]);
    assert!(!in_set(&parse_set("x", 12), 1) && !in_set(&parse_set("", 0), 1));
}

#[test]
fn list_patterns() {
    use super::list_match as m;
    assert!(m("*", "INBOX") && m("*", "a/b/c") && m("%", "INBOX") && !m("%", "a/b"));
    assert!(m("a/%", "a/b") && !m("a/%", "a/b/c") && m("a/*", "a/b/c") && !m("a/%", "a"));
    assert!(m("inbox", "INBOX") && !m("INBOX", "INBOX2") && !m("", "x") && m("", ""));
    assert!(m("*x%", "a/bxc") && !m("*x%", "a/bx/c") && m("%/%x", "a/bx") && m("a%/b", "abc/b"));
    // Tens of thousands of wildcards neither overflow the stack nor take for ever.
    assert!(!m(&"*".repeat(60_000), "INBOX"));
    let t = std::time::Instant::now();
    assert!(!m(&format!("{}b", "*a".repeat(400)), &"a".repeat(2000)));
    assert!(t.elapsed().as_secs() < 5);
}

#[tokio::test]
async fn a_changed_password_ends_the_connection() {
    let (mut c, user, app) = connect().await;
    read_greeting(&mut c).await;
    let r = cmd(&mut c, "a1 LOGIN niklas@example.com secret").await;
    assert!(r.contains("a1 OK"), "{r}");
    let r = cmd(&mut c, "a2 SELECT INBOX").await;
    assert!(r.contains("a2 OK"), "{r}");
    // One sign-in per connection.
    let r = cmd(&mut c, "a3 LOGIN niklas@example.com secret").await;
    assert!(r.contains("a3 BAD"), "{r}");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let r = cmd(&mut c, "a4 NOOP").await;
    assert!(r.contains("a4 OK"), "{r}");

    app.store.set_password(user.id, "neu-und-lang").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let r = cmd(&mut c, "a5 FETCH 1 (BODY[])").await;
    assert!(r.starts_with("* BYE") && !r.contains("Hallo"), "{r}");
    assert_eq!(c.read(&mut [0u8; 16]).await.unwrap(), 0);
}

/// The number of a message is never given out again, not even that of the
/// newest one, and a message that is written over (a draft) gets a new one:
/// mail programs show what they have for a number they know.
#[tokio::test]
async fn a_number_stands_for_one_message() {
    let (_c, user, app) = connect().await;
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let uids = || app.store.mailbox_uids(inbox.id).unwrap().iter().map(|m| m.0).collect::<Vec<_>>();
    let deliver = |text: &str| {
        let raw = format!("From: max@other.org\r\nSubject: {text}\r\n\r\n{text}");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now(), writer: "smtp" }).unwrap()
    };
    assert_eq!((uids(), app.store.imap_uidnext(user.id).unwrap()), (vec![1, 2], 3));
    let third = deliver("Drei");
    assert_eq!(uids(), [1, 2, 3]);
    app.store.delete_item(third, "webmail").unwrap();
    assert_eq!(app.store.imap_uidnext(user.id).unwrap(), 4, "still the same with the message gone");
    let fourth = deliver("Vier");
    assert_eq!(uids(), [1, 2, 4]);
    app.store.replace_mime(fourth, b"Subject: Anders\r\n\r\nAnders", "webmail").unwrap();
    assert_eq!(uids(), [1, 2, 5]);
    // A mailbox from before the last number was kept.
    app.store.db().execute("UPDATE users SET last_imap_uid = 0 WHERE id = ?1", [user.id]).unwrap();
    assert_eq!(app.store.imap_uidnext(user.id).unwrap(), 6);
    deliver("Sechs");
    assert_eq!(uids(), [1, 2, 5, 6]);
}

/// A message that is gone doesn't turn into the next one that somebody else
/// gets: SQLite gives the number of the newest row out again.
#[tokio::test]
async fn a_deleted_message_does_not_become_someone_elses() {
    let (mut c, user, app) = connect().await;
    let anna = app.store.create_user("anna@example.com", "Anna", "geheim-Anna-1", "user").unwrap();
    let hers = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let deliver = |user_id, folder_id, text: &str| {
        let raw = format!("From: bank@other.org\r\nSubject: Vertraulich\r\n\r\n{text}");
        app.store.insert_mail(NewMail { user_id, folder_id, mime: raw.as_bytes(), flags: 0, received: now(), writer: "smtp" }).unwrap()
    };
    let last = deliver(user.id, inbox.id, "Kurz da.");
    read_greeting(&mut c).await;
    assert!(cmd(&mut c, "a1 LOGIN niklas@example.com secret").await.contains("a1 OK"));
    assert!(cmd(&mut c, "a2 SELECT INBOX").await.contains("3 EXISTS"));
    app.store.delete_item(last, "webmail").unwrap();
    let id = deliver(anna.id, hers.id, "Nur fuer Anna.");
    println!("ids: {last} and {id}");
    let r = cmd(&mut c, "a3 FETCH 1:* (FLAGS BODY[])").await;
    assert!(!r.contains("Nur fuer Anna"), "{r}");
    cmd(&mut c, "a4 STORE 1:* +FLAGS (\\Seen \\Deleted)").await;
    cmd(&mut c, "a5 EXPUNGE").await;
    let left = app.store.item(id).unwrap().expect("still there");
    assert_eq!((left.user_id, left.folder_id, left.flags), (anna.id, hers.id, 0));
}

/// Signs in and opens the inbox.
async fn opened() -> (TcpStream, crate::store::User, crate::app::Shared, crate::store::Folder) {
    let (mut c, user, app) = connect().await;
    read_greeting(&mut c).await;
    cmd(&mut c, "o1 LOGIN niklas@example.com secret").await;
    let r = cmd(&mut c, "o2 SELECT INBOX").await;
    assert!(r.contains("2 EXISTS") && r.contains("o2 OK"), "{r}");
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    (c, user, app, inbox)
}

#[tokio::test]
async fn folders_move_when_renamed() {
    let (mut c, user, app, _) = opened().await;
    for (line, answer) in [
        ("a1 CREATE Projekte", "a1 OK"),
        ("a2 CREATE Alt/2025", "a2 OK"),
        ("a3 RENAME Projekte Alt/2026", "a3 OK"),
        // The folders above it are made.
        ("a4 RENAME Alt/2026 Archiv/Jahre/2026", "a4 OK"),
        // Not into itself, not over another, not the mailbox's own.
        ("a5 RENAME Alt Alt/2025/Alt", "a5 NO"),
        ("a6 RENAME Alt/2025 Archiv/Jahre/2026", "a6 NO"),
        ("a7 RENAME \"Sent Items\" Weg", "a7 NO"),
        ("a8 RENAME Gibtsnicht Weg", "a8 NO"),
        ("a9 RENAME Archiv/Jahre/2026 2026", "a9 OK"),
    ] {
        let r = cmd(&mut c, line).await;
        assert!(r.contains(answer), "{line}: {r}");
    }
    let list = cmd(&mut c, "b1 LIST \"\" \"*\"").await;
    for (name, there) in [("\"2026\"", true), ("\"Alt/2025\"", true), ("\"Archiv/Jahre\"", true), ("Projekte", false), ("Alt/2026", false), ("Weg", false), ("\"Sent Items\"", true)] {
        assert_eq!(list.contains(name), there, "{name}: {list}");
    }
    // Deeper than there can be folders.
    let deep = vec!["x"; 200].join("/");
    let before = app.store.folders(user.id).unwrap().len();
    let r = cmd(&mut c, &format!("b2 CREATE {deep}")).await;
    assert!(r.contains("b2 NO"), "{r}");
    assert_eq!(app.store.folders(user.id).unwrap().len(), before);
}

#[tokio::test]
async fn what_changed_elsewhere_is_told() {
    let (mut c, user, app, inbox) = opened().await;
    let ids: Vec<i64> = app.store.mailbox_items(inbox.id).unwrap().iter().map(|i| i.id).collect();
    let mail = |n: u32| {
        let raw = format!("Subject: Neu {n}\r\n\r\nx");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now() + 10, writer: "smtp" }).unwrap()
    };
    // New mail is announced to who only asks now and then.
    mail(1);
    let r = cmd(&mut c, "a1 NOOP").await;
    assert!(r.contains("* 3 EXISTS") && r.contains("a1 OK"), "{r}");
    assert!(!cmd(&mut c, "a2 NOOP").await.contains("EXISTS"));
    // Another program moved one and mail came: gone first, then the new count.
    let archive = app.store.folder_by_role(user.id, "archive").unwrap().unwrap();
    app.store.move_item(ids[0], archive.id, "other").unwrap();
    mail(2);
    let r = cmd(&mut c, "a3 NOOP").await;
    let (gone, count) = (r.find("* 1 EXPUNGE"), r.find("* 3 EXISTS"));
    assert!(gone.is_some() && count > gone, "{r}");
}

#[tokio::test]
async fn a_message_moved_elsewhere_is_left_alone() {
    let (mut c, user, app, inbox) = opened().await;
    let items = app.store.mailbox_items(inbox.id).unwrap();
    let archive = app.store.folder_by_role(user.id, "archive").unwrap().unwrap();
    app.store.move_item(items[0].id, archive.id, "other").unwrap();
    // This session still counts it as number 1.
    for line in ["a1 STORE 1 +FLAGS (\\Deleted \\Seen)", "a2 COPY 1 Drafts", "a3 MOVE 1 Trash", "a4 EXPUNGE"] {
        cmd(&mut c, line).await;
    }
    let it = app.store.item(items[0].id).unwrap().unwrap();
    assert_eq!((it.folder_id, it.flags & crate::model::flags::READ), (archive.id, 0));
    let drafts = app.store.folder_by_role(user.id, "drafts").unwrap().unwrap();
    assert!(app.store.mailbox_items(drafts.id).unwrap().is_empty());
    assert!(app.store.item(items[1].id).unwrap().is_some_and(|i| i.folder_id == inbox.id));
}

#[tokio::test]
async fn folders_that_hold_each_other_end_the_list() {
    let (mut c, user, app, _) = opened().await;
    for name in ["A", "A/B", "A/B/C"] {
        cmd(&mut c, &format!("a1 CREATE {name}")).await;
    }
    // Left over from a server before this was refused.
    let id = |name: &str| app.store.folders(user.id).unwrap().into_iter().find(|f| f.name == name).unwrap().id;
    app.store.db().execute("UPDATE folders SET parent_id = ?1 WHERE id = ?2", [id("C"), id("A")]).unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_secs(10), cmd(&mut c, "a2 LIST \"\" \"*\"")).await.unwrap();
    assert!(r.contains("INBOX") && r.contains("a2 OK") && r.len() < 100_000, "{}", r.len());
}

/// While the database can't answer, a program is told just that. If it were
/// told that nothing is there, it would drop its copies; if it were told that
/// something is done, it would delete what it believes to be copied.
#[tokio::test]
async fn nothing_looks_gone_or_done_while_the_database_is_away() {
    let (mut c, user, app, inbox) = opened().await;
    let ids = || app.store.mailbox_items(inbox.id).unwrap().iter().map(|i| i.id).collect::<Vec<_>>();
    let before = ids();
    cmd(&mut c, "a0 STORE 1 +FLAGS (\\Deleted)").await;
    let lines = [
        ("folders", "LIST \"\" \"*\""),
        ("folders", "STATUS INBOX (MESSAGES)"),
        ("items", "STATUS INBOX (MESSAGES)"),
        ("items", "FETCH 1:2 (UID BODY[])"),
        ("items", "SEARCH BODY Nummer"),
        ("items", "COPY 1:2 Drafts"),
        ("folders", "COPY 1:2 Drafts"),
        ("items", "MOVE 1:2 Drafts"),
        ("folders", "MOVE 1:2 Drafts"),
        ("folders", "EXPUNGE"),
        ("items", "EXPUNGE"),
        ("items", "STORE 2 +FLAGS (\\Seen)"),
        ("folders", "CREATE Neu"),
    ];
    for (n, (table, line)) in lines.into_iter().enumerate() {
        let away = app.store.take_away(table);
        let r = cmd(&mut c, &format!("b{n} {line}")).await;
        drop(away);
        assert_eq!(r, format!("b{n} NO [UNAVAILABLE] Try again later\r\n"), "{line}");
        assert_eq!(ids(), before, "{line}");
    }
    // The connection goes on as if nothing had been.
    let r = cmd(&mut c, "c1 FETCH 1:2 (FLAGS BODY[TEXT])").await;
    assert!(r.contains("Nummer 0") && r.contains("Nummer 1") && r.contains("c1 OK"), "{r}");
    for folder in ["drafts", "deleteditems"] {
        assert!(app.store.mailbox_items(app.store.folder_by_role(user.id, folder).unwrap().unwrap().id).unwrap().is_empty(), "{folder}");
    }
    // A folder that can't be opened isn't an empty one.
    let away = app.store.take_away("items");
    let r = cmd(&mut c, "c2 SELECT INBOX").await;
    drop(away);
    assert!(r.contains("c2 NO [UNAVAILABLE]") && !r.contains("EXISTS"), "{r}");
    assert!(!cmd(&mut c, "c3 FETCH 1 (FLAGS)").await.contains("c3 OK"));
    assert!(cmd(&mut c, "c4 SELECT INBOX").await.contains("* 2 EXISTS"));
    let r = cmd(&mut c, "c5 EXPUNGE").await;
    assert!(r.contains("* 1 EXPUNGE") && r.contains("c5 OK"), "{r}");
}

#[tokio::test]
async fn waiting_for_mail_goes_on_when_the_database_is_back() {
    let (mut c, user, app, inbox) = opened().await;
    let new = |n: u32| {
        let raw = format!("Subject: Neu {n}\r\n\r\nx");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now() + 10, writer: "smtp" }).unwrap()
    };
    c.write_all(b"a1 IDLE\r\n").await.unwrap();
    let mut tmp = [0u8; 256];
    let n = c.read(&mut tmp).await.unwrap();
    assert!(tmp[..n].starts_with(b"+ "));
    // Woken by a mail, it can't look.
    new(1);
    let away = app.store.take_away("items");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(away);
    new(2);
    let mut heard = String::new();
    while !heard.contains("* 4 EXISTS") {
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), c.read(&mut tmp)).await.expect("no news while idling").unwrap();
        assert!(n > 0, "it ended: {heard}");
        heard.push_str(&String::from_utf8_lossy(&tmp[..n]));
    }
    c.write_all(b"DONE\r\n").await.unwrap();
    assert!(read_until_tag(&mut c, "a1").await.contains("a1 OK"));
}

#[tokio::test]
async fn a_sign_in_that_cannot_be_checked_is_no_wrong_password() {
    let (mut c, _, app) = connect().await;
    read_greeting(&mut c).await;
    let away = app.store.take_away("users");
    let r = cmd(&mut c, "a1 LOGIN niklas@example.com secret").await;
    drop(away);
    assert!(r.contains("a1 NO [UNAVAILABLE]"), "{r}");
    assert!(cmd(&mut c, "a2 LOGIN niklas@example.com wrong").await.contains("a2 NO LOGIN failed"));
    assert!(cmd(&mut c, "a3 LOGIN niklas@example.com secret").await.contains("a3 OK"));
}
