//! Sending a message on behalf of a mailbox (SMTP submission, ActiveSync
//! SendMail, EWS CreateItem with SendAndSaveCopy, server-generated mails).

use anyhow::{Result, bail};
use tracing::info;

use crate::app::Shared;
use crate::maillog::{self, Direction, Event, Outcome};
use crate::mime;
use crate::model::flags;
use crate::store::{NewMail, User, now};

use super::{delivery, dkim};

#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Envelope sender (default: the From address).
    pub envelope_from: Option<String>,
    /// Envelope recipients (default: To, Cc and Bcc of the message).
    pub recipients: Option<Vec<String>>,
    /// Keep a copy in Sent Items.
    pub save_copy: bool,
}

/// The most addresses one message goes to. Each is delivered to, or gets a
/// mail server looked for, on its own.
const MOST_RECIPIENTS: usize = 2000;

/// Why a message doesn't go out that is larger than the server takes.
pub fn too_large(app: &Shared) -> String {
    format!("The message is larger than the allowed {} MB", app.cfg.smtp.max_message_size / 1024 / 1024)
}

/// Send `raw` as `user`. Local recipients get the message immediately,
/// remote ones through the outbound queue (DKIM-signed). A refused message
/// is written to the mail log for each recipient.
pub async fn send(app: &Shared, user: &User, raw: Vec<u8>, opts: Options) -> Result<()> {
    let subject = mime::parse_meta(&raw).subject;
    let recipients = opts.recipients.clone().unwrap_or_else(|| mime::recipients(&raw));
    let sender = opts.envelope_from.clone().unwrap_or_else(|| user.email.clone());
    let result = send_checked(app, user, raw, opts, &subject).await;
    if let Err(e) = &result {
        let reason = e.to_string();
        let reason = reason.lines().next().unwrap_or_default();
        for r in recipients.iter().take(MOST_RECIPIENTS) {
            log(app, &sender, Outcome::Rejected, r, &subject, reason);
        }
    }
    result
}

fn log(app: &Shared, sender: &str, outcome: Outcome, rcpt: &str, subject: &str, reason: &str) {
    maillog::record(&app.store, Event { direction: Direction::Out, outcome, sender, recipient: rcpt, subject, reason, peer: "" });
}

/// Look at a message that is about to be encrypted, for everybody it goes to:
/// afterwards neither the virus scanner nor the rules can see what is in it.
pub async fn check_open(app: &Shared, user: &User, raw: &[u8]) -> Result<()> {
    let meta = mime::parse_meta(raw);
    let from = meta.from.map_or_else(|| user.email.clone(), |f| f.email.to_ascii_lowercase());
    let recipients = mime::recipients(raw);
    let result = look_into(app, user, &from, &recipients, raw).await;
    if let Err(e) = &result {
        for r in &recipients {
            log(app, &from, Outcome::Rejected, r, &meta.subject, &e.to_string());
        }
    }
    result.map(|_| ())
}

/// The virus scanner and the organization-wide transport rules.
async fn look_into(app: &Shared, user: &User, from: &str, recipients: &[String], raw: &[u8]) -> Result<crate::transport::Outcome> {
    match crate::antivirus::check_mail(app, &user.email, "sent mail", raw).await {
        crate::antivirus::Verdict::Pass => {}
        crate::antivirus::Verdict::Infected(name) => bail!("The message contains a virus ({name}) and was not sent."),
        crate::antivirus::Verdict::Unavailable => bail!("Mail can't be checked for viruses right now; please try again later."),
    }
    let ruled = crate::blocking(|| app.store.apply_transport_rules(crate::transport::Direction::Outgoing, from, recipients, raw))?;
    match ruled.reject {
        Some(reason) => bail!("{reason}"),
        None => Ok(ruled),
    }
}

async fn send_checked(app: &Shared, user: &User, raw: Vec<u8>, opts: Options, subject: &str) -> Result<()> {
    // Everything below judges the message as it goes out.
    let mut raw = mime::complete_headers(&mime::settle_lines(&raw), app.hostname());
    let meta = mime::parse_meta(&raw);
    let allowed = app.store.send_as_addresses(user.id)?;
    // Only the server sets Sender: on behalf of someone, it names the person
    // who actually sent the message.
    raw = mime::remove_header(&raw, "Sender");
    // One author, checked here: of several, others would see one that wasn't.
    let authors = mime::authors(&raw).len();
    if authors > 1 {
        bail!("A message has one sender, this one names {authors} in From");
    }
    let from = match &meta.from {
        Some(f) => {
            if !allowed.iter().any(|a| a.eq_ignore_ascii_case(&f.email)) && !app.store.delivers_to(user.id, &f.email)? {
                if !app.store.on_behalf_addresses(user.id)?.iter().any(|a| a.eq_ignore_ascii_case(&f.email)) {
                    bail!("You are not allowed to send as {}", f.email);
                }
                raw = mime::prepend_headers(&raw, &[("Sender".into(), mime::format_person(&user.person()))]);
            }
            if !super::outbound::wire_safe(&f.email) {
                bail!("The address {:?} is not valid.", f.email);
            }
            f.clone()
        }
        None => user.person(),
    };
    // Written anew, so everyone reads from it the address checked here.
    raw = mime::prepend_headers(&mime::remove_header(&raw, "From"), &[("From".into(), mime::format_person(&from))]);
    let from = from.email.to_ascii_lowercase();
    let recipients: Vec<String> = match opts.recipients {
        Some(r) => r.into_iter().map(|a| a.to_ascii_lowercase()).collect(),
        None => mime::recipients(&raw),
    };
    if recipients.is_empty() {
        bail!("The message has no recipients");
    }
    if recipients.len() > MOST_RECIPIENTS {
        bail!("A message can go to at most {MOST_RECIPIENTS} addresses. A distribution list counts as one.");
    }
    if let Some(bad) = recipients.iter().find(|r| !super::outbound::wire_safe(r)) {
        bail!("The address {bad:?} is not valid.");
    }
    if raw.len() > app.cfg.smtp.max_message_size {
        bail!(too_large(app));
    }
    let ruled = look_into(app, user, &from, &recipients, &raw).await?;
    let recipients = ruled.recipients;
    let raw = ruled.raw;
    let envelope_from = opts.envelope_from.unwrap_or_else(|| from.clone());
    let transmit = mime::strip_bcc(&raw);

    let mut remote = Vec::new();
    let mut local_done = std::collections::HashSet::new();
    // Distribution lists stand for their members (when the sender may send to them).
    let mut recipients_all: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in &recipients {
        let domain = r.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
        if app.store.is_local_domain(domain)?
            && app.store.resolve_address(r)?.is_none()
            && let Some(g) = app.store.group_by_address(r)?.filter(|g| g.kind == "list")
        {
            if !app.store.may_send_to_group(&g, &from, true)? {
                log(app, &envelope_from, Outcome::Rejected, r, subject, "550 5.7.1 You may not send to this group");
                super::outbound::bounce(app, &envelope_from, &transmit, &[(r.clone(), "550 5.7.1 You may not send to this group".into())]).await;
                continue;
            }
            recipients_all.extend(app.store.expand_group(r)?.unwrap_or_default().into_iter().filter(|m| seen.insert(m.clone())));
        } else if seen.insert(r.clone()) {
            recipients_all.push(r.clone());
        }
    }
    let recipients = recipients_all;
    // What the message's sensitivity label allows.
    crate::labels::check_mail(&app.store, &raw, &recipients)?;
    for r in &recipients {
        let domain = r.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
        if app.store.is_local_domain(domain)? {
            match app.store.resolve_address(r)? {
                Some((uid, _)) => {
                    if local_done.insert(uid) {
                        delivery::deliver(app, uid, &transmit, delivery::Options { local: true, envelope_from: envelope_from.clone(), ..Default::default() }).await?;
                        log(app, &envelope_from, Outcome::Sent, r, subject, "");
                    }
                }
                None => {
                    // Unknown local address: bounce right away.
                    log(app, &envelope_from, Outcome::Rejected, r, subject, "550 5.1.1 Mailbox unavailable");
                    super::outbound::bounce(app, &envelope_from, &transmit, &[(r.clone(), "550 5.1.1 Mailbox unavailable".into())]).await;
                }
            }
        } else {
            remote.push(r.clone());
        }
    }
    if !remote.is_empty() {
        let domain = from.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
        let signed = match dkim::sign(&app.store, domain, &transmit)? {
            Some(header) => {
                let mut v = header.into_bytes();
                v.extend_from_slice(&transmit);
                v
            }
            None => transmit.clone(),
        };
        app.store.enqueue(&envelope_from, &remote, &signed)?;
        app.queue_wake.notify_one();
    }
    if opts.save_copy {
        let sent = app.store.ensure_folder(user.id, "sentitems")?;
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: sent.id, mime: &raw, flags: flags::READ, received: now(), writer: "submit" })?;
    }
    info!(user = %user.email, rcpts = recipients.len(), remote = remote.len(), "message sent");
    Ok(())
}

/// Send a message built by the server (invitations, replies) as `user`.
pub async fn send_generated(app: &Shared, user: &User, out: &mime::Outgoing, save_copy: bool) -> Result<()> {
    let raw = out.build(app.hostname());
    send(app, user, raw, Options { save_copy, ..Default::default() }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_and_remote() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let raw = b"From: Niklas <niklas@example.com>\r\nTo: anna@example.com, max@other.org\r\nBcc: hidden@other.org\r\nSubject: Test\r\n\r\nHallo".to_vec();
        send(&app, &user, raw, Options { save_copy: true, ..Default::default() }).await.unwrap();
        let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        let items = app.store.items(inbox.id, 0, 10).unwrap();
        assert_eq!(items.len(), 1);
        let delivered = app.store.mime(items[0].id).unwrap().unwrap();
        assert!(!String::from_utf8_lossy(&delivered).contains("hidden@"));
        let q = app.store.queue().unwrap();
        assert_eq!(q[0].recipients, vec!["max@other.org".to_string(), "hidden@other.org".to_string()]);
        let sent = app.store.folder_by_role(user.id, "sentitems").unwrap().unwrap();
        assert_eq!(app.store.items(sent.id, 0, 10).unwrap().len(), 1);

        let spoof = b"From: boss@example.com\r\nTo: anna@example.com\r\n\r\nx".to_vec();
        assert!(send(&app, &user, spoof, Options::default()).await.is_err());
        // Nobody else next to one's own address either, in whatever way.
        for from in [
            "From: niklas@example.com, boss@example.com",
            "From: boss@example.com, niklas@example.com",
            "From: boss@example.com\r\nFrom: niklas@example.com",
            "From: niklas@example.com\r\nFrom: boss@example.com",
            "From : boss@example.com\r\nFrom: niklas@example.com",
            "From: niklas@example.com\r\nfrom : boss@example.com",
        ] {
            let raw = format!("{from}\r\nTo: anna@example.com\r\n\r\nx").into_bytes();
            assert!(send(&app, &user, raw, Options::default()).await.is_err(), "{from}");
        }
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
        // What was checked is what everyone reads.
        let raw = "Subject: Hi\r\nFROM : =?utf-8?q?J=C3=B6rg=2C?=\r\n =?utf-8?q?_M=2E?= <Niklas@example.com>\r\nTo: anna@example.com\r\n\r\nx".as_bytes().to_vec();
        send(&app, &user, raw, Options::default()).await.unwrap();
        let last = app.store.items(inbox.id, 0, 10).unwrap().into_iter().max_by_key(|i| i.id).unwrap();
        let text = String::from_utf8_lossy(&app.store.mime(last.id).unwrap().unwrap()).into_owned();
        assert_eq!(text.lines().filter(|l| l.to_ascii_lowercase().starts_with("from")).count(), 1, "{text}");
        assert_eq!(crate::mime::parse_meta(text.as_bytes()).from.unwrap(), crate::model::Person { name: "Jörg, M.".into(), email: "Niklas@example.com".into() });
        // Nothing is left of a From that names nobody, or that only some read.
        for from in ["From: The boss", "From\0: boss@example.com", "From\0: boss@example.com\r\nFrom: niklas@example.com"] {
            let raw = format!("{from}\r\nTo: anna@example.com\r\nSubject: Hi\r\n\r\nx").into_bytes();
            send(&app, &user, raw, Options::default()).await.unwrap();
            let last = app.store.items(inbox.id, 0, 10).unwrap().into_iter().max_by_key(|i| i.id).unwrap();
            let raw = app.store.mime(last.id).unwrap().unwrap();
            assert_eq!(crate::mime::from_lines(&raw).len(), 1, "{from:?}");
            assert_eq!(crate::smtp::author::author(&raw, &[]), crate::smtp::author::Author::Of("example.com".into()));
            assert!(!String::from_utf8_lossy(&raw).to_lowercase().contains("boss"), "{from:?}");
        }
    }

    #[tokio::test]
    async fn one_message_has_only_so_many_recipients() {
        let (app, user) = crate::app::App::test();
        let to = |n: usize| Some((0..n).map(|i| format!("u{i}@other.org")).collect::<Vec<_>>());
        let raw = b"From: niklas@example.com\r\nTo: all\r\n\r\nx".to_vec();
        let err = send(&app, &user, raw.clone(), Options { recipients: to(MOST_RECIPIENTS + 1), ..Default::default() }).await.unwrap_err();
        assert!(err.to_string().contains("at most 2000"), "{err}");
        assert!(app.store.queue().unwrap().is_empty());
        let mut most = to(MOST_RECIPIENTS);
        // Named twice, sent once.
        most.as_mut().unwrap()[1] = "U0@other.org".into();
        send(&app, &user, raw, Options { recipients: most, ..Default::default() }).await.unwrap();
        assert_eq!(app.store.queue().unwrap().iter().map(|q| q.recipients.len()).sum::<usize>(), MOST_RECIPIENTS - 1);
    }

    #[tokio::test]
    async fn a_list_keeps_its_mail_in_a_catch_all_domain() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        app.store.add_alias("@example.com", user.id).unwrap();
        let g = app.store.add_group("team@example.com", "Team", "list", "org", 0, 0).unwrap();
        app.store.set_group_members(g.id, &["anna@example.com".into()]).unwrap();
        let raw = b"From: niklas@example.com\r\nTo: team@example.com\r\nSubject: List\r\n\r\nx".to_vec();
        send(&app, &user, raw, Options::default()).await.unwrap();
        let count = |u: i64| app.store.items(app.store.folder_by_role(u, "inbox").unwrap().unwrap().id, 0, 10).unwrap().len();
        assert_eq!((count(anna.id), count(user.id)), (1, 0));
        // Its address isn't one the owner of the catch-all sends from.
        assert!(!app.store.delivers_to(user.id, "team@example.com").unwrap() && app.store.delivers_to(user.id, "anything@example.com").unwrap());
    }

    #[tokio::test]
    async fn distribution_lists_reach_their_members() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let g = app.store.add_group("team@example.com", "Team", "list", "members", 0, 0).unwrap();
        app.store.set_group_members(g.id, &["anna@example.com".into(), "max@other.org".into()]).unwrap();
        let raw = || b"From: niklas@example.com\r\nTo: team@example.com\r\nSubject: Alle\r\n\r\nx".to_vec();
        // Not a member: refused (bounced), nothing delivered.
        send(&app, &user, raw(), Options::default()).await.unwrap();
        let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 0);
        app.store.update_group(g.id, "Team", "org").unwrap();
        send(&app, &user, raw(), Options::default()).await.unwrap();
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
        assert!(app.store.queue().unwrap().iter().any(|q| q.recipients.contains(&"max@other.org".to_string())));
    }

    #[tokio::test]
    async fn recall_removes_unread_copies() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let jonas = app.store.create_user("jonas@example.com", "Jonas", "pw", "user").unwrap();
        let raw = b"From: niklas@example.com\r\nTo: anna@example.com, jonas@example.com, max@other.org\r\nMessage-ID: <r1@example.com>\r\nSubject: Oops\r\n\r\nx".to_vec();
        send(&app, &user, raw.clone(), Options::default()).await.unwrap();
        let sent_folder = app.store.folder_by_role(user.id, "sentitems").unwrap().unwrap();
        let sent_id = app
            .store
            .insert_mail(crate::store::NewMail { user_id: user.id, folder_id: sent_folder.id, mime: &raw, flags: crate::model::flags::READ, received: 0, writer: "test" })
            .unwrap();
        let inbox = |id| app.store.folder_by_role(id, "inbox").unwrap().unwrap().id;
        let jonas_copy = app.store.items(inbox(jonas.id), 0, 10).unwrap()[0].id;
        app.store.update_flags(jonas_copy, crate::model::flags::READ, 0, None, "test").unwrap();
        // Someone else can't recall it.
        let sent = app.store.item(sent_id).unwrap().unwrap();
        assert!(crate::recall::recall(&app.store, &anna, &sent).is_err());
        let out = crate::recall::recall(&app.store, &user, &sent).unwrap();
        let status = |e: &str| out.iter().find(|o| o.email == e).map(|o| o.status);
        assert_eq!(status("anna@example.com"), Some(crate::recall::Status::Removed));
        assert_eq!(status("jonas@example.com"), Some(crate::recall::Status::Read));
        assert_eq!(status("max@other.org"), Some(crate::recall::Status::Outside));
        assert_eq!(app.store.items(inbox(anna.id), 0, 10).unwrap().len(), 0);
        assert_eq!(app.store.items(inbox(jonas.id), 0, 10).unwrap().len(), 1);
        assert!(app.store.item(sent_id).unwrap().is_some());
    }

    #[tokio::test]
    async fn read_receipts_are_sent_and_recorded() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let raw = b"From: niklas@example.com\r\nTo: anna@example.com\r\nDisposition-Notification-To: niklas@example.com\r\nMessage-ID: <rr1@example.com>\r\nSubject: Lesen\r\n\r\nx".to_vec();
        send(&app, &user, raw.clone(), Options { save_copy: true, ..Default::default() }).await.unwrap();
        let inbox = |id| app.store.folder_by_role(id, "inbox").unwrap().unwrap().id;
        let copy = app.store.items(inbox(anna.id), 0, 10).unwrap()[0].id;
        let body = axum::body::Bytes::from(format!("{{\"id\":{copy},\"send\":true}}"));
        crate::webmail::mail_api::answer_receipt(&app, &anna, &body).await.unwrap();
        assert!(app.store.mdn_answered(anna.id, "<rr1@example.com>").unwrap());
        // The receipt reached Niklas and is recorded on his sent message.
        let got = app.store.receipts(user.id, "<rr1@example.com>").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].recipient, "anna@example.com");
        assert_eq!(got[0].disposition, "displayed");
        // Asking twice sends nothing more.
        crate::webmail::mail_api::answer_receipt(&app, &anna, &body).await.unwrap();
        assert_eq!(app.store.items(inbox(user.id), 0, 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sensitivity_labels_keep_mail_inside() {
        let (app, user) = crate::app::App::test();
        app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        app.store.save_label(&crate::labels::Label { name: "Intern".into(), internal_only: true, ..Default::default() }).unwrap();
        let raw = |to: &str| format!("From: niklas@example.com\r\nTo: {to}\r\nX-Ondura-Label: Intern\r\nSubject: Zahlen\r\n\r\nx").into_bytes();
        assert!(send(&app, &user, raw("anna@example.com"), Options::default()).await.is_ok());
        let e = send(&app, &user, raw("anna@example.com, max@other.org"), Options::default()).await.unwrap_err();
        assert!(e.to_string().contains("max@other.org"));
        assert!(app.store.queue().unwrap().is_empty());
        // Not through a list with outside members either.
        let g = app.store.add_group("alle@example.com", "Alle", "list", "anyone", 0, 0).unwrap();
        app.store.set_group_members(g.id, &["anna@example.com".into(), "max@other.org".into()]).unwrap();
        assert!(send(&app, &user, raw("alle@example.com"), Options::default()).await.is_err());
    }

    #[tokio::test]
    async fn on_behalf_sets_the_sender() {
        let (app, user) = crate::app::App::test();
        let team = app.store.create_user("team@example.com", "Team", "pw", "shared").unwrap();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let raw = || b"From: Team <team@example.com>\r\nSender: forged@evil.org\r\nTo: anna@example.com\r\nSubject: Hi\r\n\r\nx".to_vec();
        assert!(send(&app, &user, raw(), Options::default()).await.is_err());
        app.store.set_send_on_behalf(team.id, user.id, true).unwrap();
        assert!(app.store.can_send_on_behalf(user.id, team.id));
        send(&app, &user, raw(), Options::default()).await.unwrap();
        let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        let got = app.store.mime(app.store.items(inbox.id, 0, 10).unwrap()[0].id).unwrap().unwrap();
        let text = String::from_utf8_lossy(&got);
        assert!(!text.contains("forged@evil.org"));
        assert_eq!(crate::mime::sender(&got).unwrap().email, "niklas@example.com");
        app.store.set_send_on_behalf(team.id, user.id, false).unwrap();
        assert!(send(&app, &user, raw(), Options::default()).await.is_err());
    }

    /// A lone carriage return becomes a line end on the way to the next
    /// server: whatever stands behind one has to be there for the checks.
    #[tokio::test]
    async fn what_is_checked_is_what_goes_out() {
        use crate::transport::{Actions, Conditions};
        let (app, user) = crate::app::App::test();
        let raw = b"From: niklas@example.com\r\nTo: max@other.org\r\nX-Note: a\rFrom: boss@example.com\r\nSubject: Hi\r\n\r\none\rtwo\nthree".to_vec();
        send(&app, &user, raw, Options::default()).await.unwrap();
        let queued = app.store.queue().unwrap().remove(0).mime;
        let text = String::from_utf8_lossy(&queued).into_owned();
        assert!(!queued.windows(2).any(|w| (w[0] == b'\r') != (w[1] == b'\n')), "{text:?}");
        assert_eq!(text.lines().filter(|l| l.to_ascii_lowercase().starts_with("from:")).count(), 1, "{text:?}");
        assert!(text.contains("X-Note: a From: boss@example.com\r\n") && text.ends_with("one\r\ntwo\r\nthree"), "{text:?}");

        // Nor does a file get past a rule that way.
        let files = Conditions { has_attachment: true, ..Default::default() };
        app.store.save_transport_rule(None, "files", true, false, &files, &Actions { reject: "No files, please".into(), ..Default::default() }).unwrap();
        let hidden = b"From: niklas@example.com\r\nTo: max@other.org\r\nSubject: Hi\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\nText\r--b\rContent-Type: application/zip\rContent-Disposition: attachment; filename=\"a.zip\"\r\rPK\r--b--\r\n".to_vec();
        let refused = send(&app, &user, hidden, Options::default()).await.unwrap_err();
        assert!(refused.to_string().contains("No files"), "{refused}");
    }
}
