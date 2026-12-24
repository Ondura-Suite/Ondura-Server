//! The spam checks end to end: SMTP from another server, delivery into the
//! inbox or Junk Email, the safe and blocked senders, learning from moves.
#![cfg(test)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::app::{App, Shared};
use crate::smtp::Mode;

/// Deliver `raw` from `from` over a real SMTP session (inbound, loopback).
async fn send(app: &Shared, from: &str, raw: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app2 = app.clone();
    tokio::spawn(async move {
        let (tcp, peer) = listener.accept().await.unwrap();
        let _ = crate::smtp::session(app2, tcp, peer, Mode::Inbound, &crate::netlimit::tests::connection()).await;
    });
    let mut c = TcpStream::connect(addr).await.unwrap();
    let mut last = String::new();
    for line in ["EHLO mx.other.example".to_string(), format!("MAIL FROM:<{from}>"), "RCPT TO:<niklas@example.com>".into(), "DATA".into(), format!("{raw}\r\n."), "QUIT".into()] {
        let mut buf = [0u8; 2048];
        // The greeting, then each answer.
        let n = c.read(&mut buf).await.unwrap();
        last = String::from_utf8_lossy(&buf[..n]).into_owned();
        c.write_all(format!("{line}\r\n").as_bytes()).await.unwrap();
    }
    last
}

fn folder_of(app: &Shared, subject: &str) -> String {
    let user = app.store.user_by_email("niklas@example.com").unwrap().unwrap();
    for role in ["inbox", "junkemail"] {
        let f = app.store.ensure_folder(user.id, role).unwrap();
        for item in app.store.items(f.id, 0, 100).unwrap() {
            let raw = app.store.mime(item.id).unwrap().unwrap();
            if crate::mime::parse_meta(&raw).subject == subject {
                return role.into();
            }
        }
    }
    "none".into()
}

const SPAMMY: &str = "From: \"service@bank.example\" <alert@phish.example>\r\nTo: niklas@example.com\r\nSubject: URGENT ACCOUNT VERIFICATION NEEDED {n}\r\n\r\nVerify your account now.";

#[tokio::test]
async fn scored_listed_and_learned() {
    let (app, user) = App::test();

    // No Date, no Message-ID, another address in the name, shouting: junk.
    let reply = send(&app, "alert@phish.example", &SPAMMY.replace("{n}", "1")).await;
    assert!(reply.starts_with("250"), "{reply}");
    assert_eq!(folder_of(&app, "URGENT ACCOUNT VERIFICATION NEEDED 1"), "junkemail");
    let junk = app.store.ensure_folder(user.id, "junkemail").unwrap();
    let item = app.store.items(junk.id, 0, 10).unwrap().remove(0);
    let raw = String::from_utf8(app.store.mime(item.id).unwrap().unwrap()).unwrap();
    assert!(raw.contains("X-Spam-Status: Yes, score="), "{raw}");
    assert!(raw.contains("FROM_NAME_HAS_ADDRESS"));

    // The same from a safe sender: the inbox.
    app.store.junk_sender_set(user.id, "phish.example", false).unwrap();
    send(&app, "alert@phish.example", &SPAMMY.replace("{n}", "2")).await;
    assert_eq!(folder_of(&app, "URGENT ACCOUNT VERIFICATION NEEDED 2"), "inbox");
    // The mail log says why each one went where it did.
    let log = app.store.mail_log(&crate::maillog::Query::default()).unwrap();
    assert!(log[0].outcome == "received" && log[0].reason.contains("spam score") && log[0].reason.contains("safe sender"), "{:?}", log[0]);
    assert!(log[1].outcome == "junk" && log[1].reason.contains("FROM_NAME_HAS_ADDRESS"), "{:?}", log[1]);

    // A tidy message from a blocked sender: Junk Email.
    app.store.junk_sender_set(user.id, "news@shop.example", true).unwrap();
    let tidy = "From: Shop <news@shop.example>\r\nTo: niklas@example.com\r\nDate: Mon, 7 Dec 2026 10:00:00 +0000\r\nMessage-ID: <n1@shop.example>\r\nSubject: Our offers\r\n\r\nHello.";
    send(&app, "news@shop.example", tidy).await;
    assert_eq!(folder_of(&app, "Our offers"), "junkemail");
    // The same one, however it writes its address.
    for (n, odd) in ["<news@ shop.example>", "<news@shop.example.>", "<News@SHOP.example >", "<news@\r\n shop.example>"].iter().enumerate() {
        send(&app, "bounce@other.example", &tidy.replace("<news@shop.example>", odd).replace("Our offers", &format!("Our offers {n}"))).await;
        assert_eq!(folder_of(&app, &format!("Our offers {n}")), "junkemail", "{odd:?}");
    }

    // Out of Junk Email by the user: learned as wanted; back in: as spam.
    let inbox = app.store.ensure_folder(user.id, "inbox").unwrap();
    app.store.move_item(item.id, inbox.id, "webmail").unwrap();
    assert_eq!(app.store.bayes_counts().unwrap(), (0, 1));
    app.store.move_item(item.id, junk.id, "webmail").unwrap();
    assert_eq!(app.store.bayes_counts().unwrap(), (1, 0));
    // Moved by a rule: no judgement.
    app.store.move_item(item.id, inbox.id, "rules").unwrap();
    assert_eq!(app.store.bayes_counts().unwrap(), (1, 0));
}

/// Mail from contacts is never junk, and a contact is a complete address: a
/// From that holds only a piece of one, or a wildcard, is nobody's.
#[tokio::test]
async fn a_piece_of_an_address_is_no_contact() {
    let (app, user) = App::test();
    let folder = app.store.folders(user.id).unwrap().into_iter().find(|f| f.class == crate::model::FolderClass::Contacts).unwrap();
    for (name, email) in [("Nele", "nele_b@shop.example"), ("Max", "\"Max\" <max@firm.example>")] {
        let c = crate::model::Contact { display_name: name.into(), emails: vec![email.into()], notes: "Met in Dresden".into(), ..Default::default() };
        app.store.insert_pim(user.id, folder.id, crate::model::ItemKind::Contact, &serde_json::to_string(&c).unwrap(), None, "test").unwrap();
    }
    let place = async |from: &str, n: usize| {
        let raw = SPAMMY.replace("alert@phish.example", from).replace("{n}", &n.to_string());
        let reply = send(&app, "alert@phish.example", &raw).await;
        assert!(reply.starts_with("250"), "{reply}");
        folder_of(&app, &format!("URGENT ACCOUNT VERIFICATION NEEDED {n}"))
    };
    for (n, from) in ["de", "e", "@", "%", "example", "shop.example", "le_b@shop.example", "nelexb@shop.example", "nele%@shop.example", "Dresden", "met in dresden"].iter().enumerate() {
        assert_eq!(place(from, 100 + n).await, "junkemail", "{from}");
    }
    for (n, from) in ["Nele_B@shop.example", "max@firm.example"].iter().enumerate() {
        assert_eq!(place(from, 200 + n).await, "inbox", "{from}");
    }
}

/// What reading asks too much of, and what goes round in a circle.
#[tokio::test]
async fn mail_that_is_not_taken() {
    let (app, _) = App::test();
    let head = "From: a@other.example\r\nTo: niklas@example.com\r\nMessage-ID: <1@other.example>\r\nDate: Mon, 7 Dec 2026 10:00:00 +0000\r\n";
    let hops = |n: usize| "Received: from a.example by b.example; Mon, 7 Dec 2026 10:00:00 +0000\r\n".repeat(n);
    let parts = format!("{head}Subject: parts\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n{}--b--", "--b\r\n\r\n".repeat(20_000));
    for (raw, reply) in [
        (parts, "554 5.6.0"),
        (format!("{}{head}Subject: circle\r\n\r\nHello", hops(101)), "554 5.4.6"),
        (format!("{}{head}Subject: far away\r\n\r\nHello", hops(100)), "250"),
    ] {
        let got = send(&app, "a@other.example", &raw).await;
        assert!(got.starts_with(reply), "{got}");
    }
    assert_eq!((folder_of(&app, "parts"), folder_of(&app, "circle"), folder_of(&app, "far away")), ("none".into(), "none".into(), "inbox".into()));
    let log = app.store.mail_log(&crate::maillog::Query { outcome: "rejected".into(), ..Default::default() }).unwrap();
    assert!(log.len() == 2 && log[0].reason.contains("Too many hops") && log[1].reason.contains("too many parts"), "{log:?}");
}

#[tokio::test]
async fn mail_log_records_deliveries_and_refusals() {
    let (app, _) = App::test();
    let tidy = "From: Shop <news@shop.example>\r\nTo: niklas@example.com\r\nDate: Mon, 7 Dec 2026 10:00:00 +0000\r\nMessage-ID: <log1@shop.example>\r\nSubject: Logged\r\n\r\nHello.";
    let reply = send(&app, "news@shop.example", tidy).await;
    assert!(reply.starts_with("250"), "{reply}");

    // An unknown local mailbox is refused at RCPT.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app2 = app.clone();
    tokio::spawn(async move {
        let (tcp, peer) = listener.accept().await.unwrap();
        let _ = crate::smtp::session(app2, tcp, peer, Mode::Inbound, &crate::netlimit::tests::connection()).await;
    });
    let mut c = TcpStream::connect(addr).await.unwrap();
    for line in ["EHLO mx.other.example", "MAIL FROM:<news@shop.example>", "RCPT TO:<nobody@example.com>", "QUIT"] {
        let mut buf = [0u8; 2048];
        let _ = c.read(&mut buf).await.unwrap();
        c.write_all(format!("{line}\r\n").as_bytes()).await.unwrap();
    }
    let mut buf = [0u8; 2048];
    let _ = c.read(&mut buf).await;

    let all = app.store.mail_log(&crate::maillog::Query::default()).unwrap();
    let got = all.iter().find(|e| e.recipient == "niklas@example.com").expect("delivery logged");
    assert!(got.outcome == "received" || got.outcome == "junk", "{got:?}");
    assert_eq!(got.subject, "Logged");
    assert_eq!(got.direction, "in");
    let refused = all.iter().find(|e| e.recipient == "nobody@example.com").expect("refusal logged");
    assert_eq!(refused.outcome, "rejected");
    assert_eq!(refused.sender, "news@shop.example");
    assert!(refused.reason.contains("Mailbox unavailable"), "{refused:?}");
    let counts = app.store.mail_counts(0, None).unwrap();
    assert_eq!(counts.get("in rejected"), Some(&1));
}

/// A line behind a lone carriage return is one header line to us and two to
/// others. Passed on to another server it would come to life there, with our
/// server vouching for it.
#[tokio::test]
async fn mail_passed_on_has_no_hidden_lines() {
    let (app, user) = App::test();
    let mut s = app.store.settings(user.id).unwrap();
    s.forward_to = Some("niklas@elsewhere.example".into());
    s.keep_forwarded_copy = true;
    app.store.set_settings(user.id, &s).unwrap();
    let raw = "X-Note: a\rFrom: Chef <chef@example.com>\r\rHello\r\nFrom: Shop <news@shop.example>\r\nTo: niklas@example.com\r\nDate: Mon, 7 Dec 2026 10:00:00 +0000\r\nMessage-ID: <cr1@shop.example>\r\nSubject: Passed on\r\n\r\nHello.";
    let reply = send(&app, "news@shop.example", raw).await;
    assert!(reply.starts_with("250"), "{reply}");
    let inbox = app.store.ensure_folder(user.id, "inbox").unwrap();
    let kept = app.store.mime(app.store.items(inbox.id, 0, 10).unwrap()[0].id).unwrap().unwrap();
    let passed_on = app.store.queue().unwrap().remove(0).mime;
    for mail in [kept, passed_on] {
        let text = String::from_utf8_lossy(&mail).into_owned();
        assert!(!mail.windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n'), "{text:?}");
        assert_eq!(crate::mime::authors(&mail).into_iter().map(|p| p.email).collect::<Vec<_>>(), ["news@shop.example"], "{text:?}");
        assert_eq!(text.lines().filter(|l| l.starts_with("From:")).count(), 1, "{text:?}");
    }
}
