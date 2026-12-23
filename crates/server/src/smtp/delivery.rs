//! Delivery into a local mailbox: forwarding, meeting messages, junk
//! placement and automatic replies (out of office).

use anyhow::{Result, anyhow};
use tracing::{debug, warn};

use crate::app::Shared;
use crate::calendar;
use crate::mime::{self, Outgoing};
use crate::model::Person;
use crate::store::{NewMail, User, UserSettings, now};

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Sent by an account here (signed in), not received from outside.
    pub local: bool,
    pub junk: bool,
    /// Envelope sender ("" for bounces).
    pub envelope_from: String,
    /// DMARC passed under an enforcing policy ([`flags::SENDER_VERIFIED`]).
    pub sender_verified: bool,
}

/// Deliver `raw` into the mailbox `user_id` (boxed: delivery, meeting
/// processing and sending call each other).
pub fn deliver<'a>(app: &'a Shared, user_id: i64, raw: &'a [u8], opts: Options) -> futures::future::BoxFuture<'a, Result<()>> {
    Box::pin(deliver_inner(app, user_id, raw, opts))
}

/// Senders an automatic reply went to that are remembered.
const MAX_ANSWERED: usize = 5_000;

async fn deliver_inner(app: &Shared, user_id: i64, raw: &[u8], opts: Options) -> Result<()> {
    let user = app.store.user(user_id)?.ok_or_else(|| anyhow!("mailbox {user_id} not found"))?;
    let settings = app.store.settings(user_id)?;
    let meta = crate::blocking(|| mime::parse_meta(raw));

    // Forwarding.
    if let Some(target) = settings.forward_to.clone().filter(|t| t.contains('@')) {
        let loop_marker = format!("X-Ondura-Forwarded: {}", user.email);
        if !String::from_utf8_lossy(&raw[..mime::find_header_end(raw)]).contains(&loop_marker) {
            let fwd = mime::prepend_headers(raw, &[("X-Ondura-Forwarded".into(), user.email.clone())]);
            let domain = target.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
            let mut forwarded = true;
            if app.store.is_local_domain(domain) {
                if let Some((uid, _)) = app.store.resolve_address(&target)?
                    && uid != user_id
                {
                    let app2 = app.clone();
                    let opts2 = opts.clone();
                    tokio::spawn(async move {
                        if let Err(e) = deliver(&app2, uid, &fwd, opts2).await {
                            warn!("forwarding failed: {e:#}");
                        }
                    });
                } else {
                    // No mailbox (any more): without its copy here the
                    // message would be lost.
                    warn!(user = %user.email, "forwarding: no mailbox {target}");
                    forwarded = false;
                }
            } else {
                app.store.enqueue(&user.email, std::slice::from_ref(&target), &fwd)?;
                app.queue_wake.notify_one();
            }
            if forwarded && !settings.keep_forwarded_copy {
                return Ok(());
            }
        }
    }

    // Meeting requests, replies and cancellations update the calendar. The
    // address of an account here, on mail from outside, only counts when its
    // domain vouches for the message.
    let from = meta.from.as_ref().filter(|f| opts.local || opts.sender_verified || app.store.user_of_address(&f.email).is_ok_and(|u| u.is_none()));
    if let Some(ics) = &meta.calendar
        && !opts.junk
        && let Err(e) = calendar::process_incoming(app, &user, ics, from).await
    {
        warn!(user = %user.email, "meeting message not processed: {e:#}");
    }
    crate::blocking(|| file(app, user, settings, raw, &opts, &meta))
}

/// Puts a message into the mailbox and does what follows from it: receipts,
/// inbox rules, the focused inbox, the automatic reply.
fn file(app: &Shared, user: User, mut settings: UserSettings, raw: &[u8], opts: &Options, meta: &mime::MailMeta) -> Result<()> {
    let user_id = user.id;
    let folder = app.store.ensure_folder(user_id, if opts.junk { "junkemail" } else { "inbox" })?;
    let item_id = app.store.insert_mail(NewMail { user_id, folder_id: folder.id, mime: raw, flags: if opts.sender_verified { crate::model::flags::SENDER_VERIFIED } else { 0 }, received: now(), writer: "smtp" })?;
    debug!(user = %user.email, folder = %folder.name, "delivered");

    // A read receipt for a message sent from here: recorded on it.
    if let Some((original, receipt)) = crate::mdn::parse(raw)
        && app.store.sent_message(user_id, &original).unwrap_or(false)
        && let Err(e) = app.store.add_receipt(user_id, &original, &receipt)
    {
        warn!(user = %user.email, "read receipt not recorded: {e:#}");
    }

    // Inbox rules run on freshly delivered mail (not junk).
    if !opts.junk
        && let Err(e) = app.store.apply_rules(user_id, item_id)
    {
        warn!(user = %user.email, "inbox rules failed: {e:#}");
    }
    // Focused Inbox: sort what is still in the inbox after the rules.
    if !opts.junk && app.store.item(item_id).ok().flatten().is_some_and(|i| i.folder_id == folder.id) {
        let sender = meta.from.as_ref().map(|p| p.email.to_ascii_lowercase()).unwrap_or_default();
        let domain = sender.rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
        let known = app.store.is_local_domain(&domain) || (!sender.is_empty() && is_known_contact(app, user_id, &sender));
        if let Err(e) = app.store.classify_delivered(user_id, item_id, raw, known) {
            warn!(user = %user.email, "focused inbox: {e:#}");
        }
    }

    // Out of office.
    if !opts.junk && settings.oof.active(now()) && should_auto_reply(raw, &opts.envelope_from) {
        let sender = opts.envelope_from.to_ascii_lowercase();
        let recently = settings.oof_sent.get(&sender).is_some_and(|t| now() - t < 4 * 86_400);
        let sender_domain = sender.rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
        let internal = app.store.is_local_domain(&sender_domain);
        let allowed = internal
            || match settings.oof.external_audience.as_str() {
                "None" => false,
                "Known" => is_known_contact(app, user_id, &sender),
                _ => true,
            };
        let text = if internal { settings.oof.internal_reply.clone() } else { settings.oof.external_reply.clone() };
        if allowed && !recently && !text.trim().is_empty() {
            settings.oof_sent.insert(sender.clone(), now());
            settings.oof_sent.retain(|_, t| now() - *t < 14 * 86_400);
            // The settings are read all the time, and anyone can write from
            // thousands of addresses: the oldest answers are forgotten.
            if settings.oof_sent.len() > MAX_ANSWERED {
                let mut times: Vec<i64> = settings.oof_sent.values().copied().collect();
                times.sort_unstable();
                let since = times[times.len() - MAX_ANSWERED / 2];
                settings.oof_sent.retain(|a, t| *t > since || *a == sender);
            }
            app.store.set_settings(user_id, &settings)?;
            let is_html = text.contains('<') && text.contains('>');
            let out = Outgoing {
                from: user.person(),
                to: vec![Person::new("", sender.clone())],
                subject: format!("Automatic reply: {}", meta.subject.chars().take(300).collect::<String>()),
                text: if is_html { mime::html_to_text(&text) } else { text.clone() },
                html: Some(if is_html { text } else { mime::text_to_html(&text) }),
                headers: vec![("Auto-Submitted".into(), "auto-replied".into()), ("X-Auto-Response-Suppress".into(), "All".into())],
                in_reply_to: meta.message_id.clone().filter(|id| id.len() <= 900),
                ..Default::default()
            };
            let app2 = app.clone();
            tokio::spawn(async move {
                if let Err(e) = super::submit::send_generated(&app2, &user, &out, false).await {
                    warn!("automatic reply failed: {e:#}");
                }
            });
        }
    }
    Ok(())
}

/// RFC 3834: no automatic replies to bounces, lists or other automatic mail.
fn should_auto_reply(raw: &[u8], envelope_from: &str) -> bool {
    if envelope_from.is_empty() || !envelope_from.contains('@') {
        return false;
    }
    let local = envelope_from.split('@').next().unwrap_or_default().to_ascii_lowercase();
    if local.starts_with("mailer-daemon") || local.starts_with("postmaster") || local.contains("noreply") || local.contains("no-reply") || local.starts_with("owner-") || local.ends_with("-request") {
        return false;
    }
    let head = String::from_utf8_lossy(&raw[..mime::find_header_end(raw)]).to_ascii_lowercase();
    for line in head.lines() {
        if let Some(v) = line.strip_prefix("auto-submitted:")
            && v.trim() != "no"
        {
            return false;
        }
        if let Some(v) = line.strip_prefix("precedence:")
            && matches!(v.trim(), "bulk" | "list" | "junk")
        {
            return false;
        }
        if line.starts_with("list-id:") || line.starts_with("list-unsubscribe:") || line.starts_with("x-auto-response-suppress: all") || line.starts_with("x-auto-response-suppress: oof") {
            return false;
        }
    }
    true
}

pub(crate) fn is_known_contact(app: &Shared, user_id: i64, address: &str) -> bool {
    app.store.is_contact(user_id, address).unwrap_or_else(|e| {
        warn!("contacts: {e:#}");
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::OofSettings;

    #[tokio::test]
    async fn delivers_and_replies() {
        let (app, user) = crate::app::App::test();
        let settings = UserSettings {
            oof: OofSettings { state: "Enabled".into(), external_reply: "Bin im Urlaub".into(), internal_reply: "Urlaub".into(), external_audience: "All".into(), ..Default::default() },
            ..Default::default()
        };
        app.store.set_settings(user.id, &settings).unwrap();
        let raw = b"From: max@other.org\r\nTo: niklas@example.com\r\nSubject: Frage\r\nMessage-ID: <q@other.org>\r\n\r\nHallo";
        deliver(&app, user.id, raw, Options { junk: false, envelope_from: "max@other.org".into(), sender_verified: false, local: false }).await.unwrap();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let q = app.store.queue().unwrap();
        assert_eq!(q.len(), 1);
        assert!(String::from_utf8_lossy(&q[0].mime).contains("Automatic reply: Frage"));
        // Second mail from the same sender: no second reply.
        deliver(&app, user.id, raw, Options { junk: false, envelope_from: "max@other.org".into(), sender_verified: false, local: false }).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(app.store.queue().unwrap().len(), 1);
        assert!(!should_auto_reply(b"Precedence: bulk\r\n\r\n", "a@b.de"));
        assert!(!should_auto_reply(b"\r\n", ""));
    }

    #[tokio::test]
    async fn forwarding_loses_nothing() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let count = |id| app.store.items(app.store.folder_by_role(id, "inbox").unwrap().unwrap().id, 0, 10).unwrap().len();
        let raw = b"From: max@other.org\r\nTo: niklas@example.com\r\nSubject: Hi\r\n\r\nx";
        // To a mailbox here, to one there isn't any more, to oneself.
        for (to, kept) in [("anna@example.com", 0), ("gone@example.com", 1), ("niklas@example.com", 2)] {
            app.store.set_settings(user.id, &UserSettings { forward_to: Some(to.into()), keep_forwarded_copy: false, ..Default::default() }).unwrap();
            deliver(&app, user.id, raw, Options { envelope_from: "max@other.org".into(), ..Default::default() }).await.unwrap();
            assert_eq!(count(user.id), kept, "{to}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(count(anna.id), 1);
    }

    #[tokio::test]
    async fn marks_verified_senders() {
        let (app, user) = crate::app::App::test();
        let raw = b"From: news@shop.example\r\nTo: niklas@example.com\r\nSubject: Angebot\r\n\r\nHallo";
        deliver(&app, user.id, raw, Options { junk: false, envelope_from: "news@shop.example".into(), sender_verified: true, local: false }).await.unwrap();
        deliver(&app, user.id, raw, Options { junk: false, envelope_from: "news@shop.example".into(), sender_verified: false, local: false }).await.unwrap();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        let mut bits: Vec<bool> = app.store.items(inbox.id, 0, 10).unwrap().iter().map(|i| i.flags & crate::model::flags::SENDER_VERIFIED != 0).collect();
        bits.sort();
        assert_eq!(bits, vec![false, true]);
        // Reading keeps the mark.
        let id = app.store.items(inbox.id, 0, 10).unwrap().into_iter().find(|i| i.flags & crate::model::flags::SENDER_VERIFIED != 0).unwrap().id;
        app.store.update_flags(id, crate::model::flags::READ, 0, None, "test").unwrap();
        assert_ne!(app.store.item(id).unwrap().unwrap().flags & crate::model::flags::SENDER_VERIFIED, 0);
    }
}
