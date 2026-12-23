//! Spam quarantine: incoming mail held on the server instead of being
//! delivered, until the recipient or an administrator releases or deletes
//! it.
//!
//! Mail lands here when rspamd scores it at or above `spam.quarantine_score`
//! (below `reject_score`) or when a transport rule says so. One entry per
//! recipient mailbox (table `quarantine`, with the whole message). Released
//! mail is delivered to the inbox as usual (rules, Focused Inbox) and the
//! entry removed; entries older than `spam.quarantine_days` (default 30) go
//! away once a day.
//!
//! Recipients are told by mail ([`notify`]): the first held message at once,
//! later ones at most every `spam.quarantine_notice_hours` (default 4, 0 =
//! never). The notice lists what is held now, each message with a release
//! link `/mail/release/<token>` (a page that asks before it releases, so
//! link scanners don't release anything) and a link to the quarantine in the
//! web app (`/mail/#quarantine`). People turn the notices off under Settings
//! → Mail → Junk Email (`UserSettings::no_quarantine_notice`).

use anyhow::Result;
use serde::Serialize;

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

pub const DEFAULT_DAYS: u32 = 30;
/// Hours between two notices to one mailbox.
pub const DEFAULT_NOTICE_HOURS: u32 = 4;
/// Messages listed in one notice at most.
pub const NOTICE_MAX: usize = 50;

/// Hours between notices as configured (0 = no notices).
pub fn notice_hours(spam: &crate::config::Spam) -> u32 {
    spam.quarantine_notice_hours.unwrap_or(DEFAULT_NOTICE_HOURS)
}
/// Entries listed at most (newest first).
pub const MAX_LIST: i64 = 500;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: i64,
    pub user_id: i64,
    pub mailbox: String,
    pub received: i64,
    pub sender: String,
    pub subject: String,
    /// Why it was held: `spam <score>` or `rule <name>`.
    pub reason: String,
    pub size: i64,
}

impl Store {
    /// Hold `raw` for the mailbox `user_id`.
    pub fn quarantine_add(&self, user_id: i64, raw: &[u8], reason: &str) -> Result<i64> {
        let meta = crate::mime::parse_meta(raw);
        let sender = meta.from.map(|p| p.email).unwrap_or_default();
        let subject: String = meta.subject.chars().take(300).collect();
        self.db().query_row(
            "INSERT INTO quarantine (user_id, received, sender, subject, reason, size, mime, token) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
            params![user_id, now(), sender, subject, reason, raw.len() as i64, raw, crate::meetings::new_token()],
            |r| r.get(0),
        )
    }

    /// Entries of one mailbox (or all), newest first; `query` matches sender,
    /// subject or mailbox.
    pub fn quarantine_list(&self, user_id: Option<i64>, query: &str) -> Result<Vec<Entry>> {
        let q = format!("%{}%", query.trim().to_lowercase().replace(['%', '_'], ""));
        let db = self.db_read();
        let st = db.prepare(
            "SELECT q.id, q.user_id, u.email, q.received, q.sender, q.subject, q.reason, q.size FROM quarantine q JOIN users u ON u.id = q.user_id
             WHERE (?1 = 0 OR q.user_id = ?1) AND (LOWER(q.sender) LIKE ?2 OR LOWER(q.subject) LIKE ?2 OR LOWER(u.email) LIKE ?2)
             ORDER BY q.received DESC, q.id DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![user_id.unwrap_or(0), q, MAX_LIST], |r| {
            Ok(Entry { id: r.get(0)?, user_id: r.get(1)?, mailbox: r.get(2)?, received: r.get(3)?, sender: r.get(4)?, subject: r.get(5)?, reason: r.get(6)?, size: r.get(7)? })
        })?;
        Ok(rows)
    }

    pub fn quarantine_count(&self, user_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT COUNT(*) FROM quarantine WHERE user_id = ?1", [user_id], |r| r.get(0))
    }

    /// The entry and its message.
    pub fn quarantine_entry(&self, id: i64) -> Result<Option<(Entry, Vec<u8>)>> {
        self.db_read()
            .query_row(
                "SELECT q.id, q.user_id, u.email, q.received, q.sender, q.subject, q.reason, q.size, q.mime FROM quarantine q JOIN users u ON u.id = q.user_id WHERE q.id = ?1",
                [id],
                |r| {
                    Ok((
                        Entry { id: r.get(0)?, user_id: r.get(1)?, mailbox: r.get(2)?, received: r.get(3)?, sender: r.get(4)?, subject: r.get(5)?, reason: r.get(6)?, size: r.get(7)? },
                        r.get::<_, Vec<u8>>(8)?,
                    ))
                },
            )
            .optional()
    }

    pub fn quarantine_delete(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM quarantine WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The release token of an entry (made for entries from before tokens).
    pub fn quarantine_token(&self, id: i64) -> Result<String> {
        let t: String = self.db_read().query_row("SELECT token FROM quarantine WHERE id = ?1", [id], |r| r.get(0))?;
        if !t.is_empty() {
            return Ok(t);
        }
        let t = crate::meetings::new_token();
        self.db().execute("UPDATE quarantine SET token = ?2 WHERE id = ?1 AND token = ''", params![id, t])?;
        self.db().query_row("SELECT token FROM quarantine WHERE id = ?1", [id], |r| r.get(0))
    }

    /// The entry a release link stands for.
    pub fn quarantine_by_token(&self, token: &str) -> Result<Option<Entry>> {
        if !crate::meetings::is_token(token) {
            return Ok(None);
        }
        let id: Option<i64> = self.db_read().query_row("SELECT id FROM quarantine WHERE token = ?1", [token], |r| r.get(0)).optional()?;
        Ok(match id {
            Some(id) => self.quarantine_entry(id)?.map(|(e, _)| e),
            None => None,
        })
    }

    /// Mailboxes with held messages nobody told them about yet.
    pub fn quarantine_unnotified(&self) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT DISTINCT user_id FROM quarantine WHERE notified = 0")?;
        let rows = st.query_map(params![], |r| r.get(0))?;
        Ok(rows)
    }

    /// Ids of a mailbox's entries not reported yet.
    pub fn quarantine_new_ids(&self, user_id: i64) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id FROM quarantine WHERE user_id = ?1 AND notified = 0")?;
        let rows = st.query_map([user_id], |r| r.get(0))?;
        Ok(rows)
    }

    pub fn quarantine_mark_notified(&self, user_id: i64) -> Result<()> {
        self.db().execute("UPDATE quarantine SET notified = 1 WHERE user_id = ?1 AND notified = 0", [user_id])?;
        Ok(())
    }

    pub fn quarantine_notice_sent(&self, user_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT last_sent FROM quarantine_notices WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    pub fn set_quarantine_notice_sent(&self, user_id: i64, at: i64) -> Result<()> {
        self.db().execute(
            "INSERT INTO quarantine_notices (user_id, last_sent) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET last_sent = excluded.last_sent",
            params![user_id, at],
        )?;
        Ok(())
    }

    /// Remove entries held longer than `days`; returns how many.
    pub fn quarantine_purge(&self, days: u32) -> Result<u64> {
        self.db().execute("DELETE FROM quarantine WHERE received < ?1", [now() - i64::from(days.max(1)) * 86_400])
    }

}

/// Deliver a held message to its mailbox and drop the entry.
pub async fn release(app: &Shared, id: i64) -> Result<Entry> {
    let (entry, raw) = app.store.quarantine_entry(id)?.ok_or_else(|| anyhow::anyhow!("not found"))?;
    let raw = crate::mime::prepend_headers(&raw, &[("X-Ondura-Released".into(), "quarantine".into())]);
    crate::smtp::delivery::deliver(app, entry.user_id, &raw, Default::default()).await?;
    app.store.quarantine_delete(id)?;
    Ok(entry)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn when(ts: i64, de: bool, tz: chrono_tz::Tz) -> String {
    let d = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default().with_timezone(&tz);
    if de { d.format("%d.%m.%Y %H:%M").to_string() } else { d.format("%Y-%m-%d %H:%M").to_string() }
}

fn why(reason: &str, de: bool) -> String {
    match reason.strip_prefix("rule ") {
        Some(rule) if de => format!("Regel „{rule}“"),
        Some(rule) => format!("rule “{rule}”"),
        None if de => "wahrscheinlich Spam".into(),
        None => "likely spam".into(),
    }
}

/// One held message as listed in a notice.
pub struct Listed {
    pub entry: Entry,
    pub token: String,
    pub new: bool,
}

/// Subject, plain text and HTML of a notice.
pub fn render(items: &[Listed], total: usize, days: u32, de: bool, base: &str, tz: chrono_tz::Tz) -> (String, String, String) {
    let fresh = items.iter().filter(|l| l.new).count();
    let subject = if de {
        if fresh == 1 { "1 neue Nachricht in deiner Quarantäne".to_string() } else { format!("{fresh} neue Nachrichten in deiner Quarantäne") }
    } else if fresh == 1 {
        "1 new message in your quarantine".to_string()
    } else {
        format!("{fresh} new messages in your quarantine")
    };
    let lead = if de {
        format!("Der Server hat Nachrichten an dich als wahrscheinlichen Spam zurückgehalten. In deiner Quarantäne liegen gerade {total}. Ist etwas dabei, das du haben willst, gib es frei: Es kommt dann in deinen Posteingang. Was nicht freigegeben wird, wird nach {days} Tagen gelöscht.")
    } else {
        format!("The server held back messages to you as likely spam. Your quarantine holds {total} right now. If one of them is something you want, release it and it goes to your inbox. Anything not released is deleted after {days} days.")
    };
    let (h_new, h_from, h_release, h_open, h_more) = if de {
        ("neu", "Von", "Freigeben", "Quarantäne öffnen", "Weitere Nachrichten siehst du in der Quarantäne.")
    } else {
        ("new", "From", "Release", "Open quarantine", "You'll find more messages in the quarantine.")
    };
    let open = format!("{base}/mail/#quarantine");
    let mut text = format!("{subject}\n\n{lead}\n\n");
    let mut html = format!(
        "<div style=\"font-family:-apple-system,Segoe UI,Roboto,Helvetica,Arial,sans-serif;max-width:640px;color:#161a2e\"><h1 style=\"font-size:20px;color:#304bb4\">{}</h1><p style=\"color:#3a3f55\">{}</p><table style=\"border-collapse:collapse;width:100%;font-size:14px\">",
        esc(&subject),
        esc(&lead)
    );
    for l in items {
        let e = &l.entry;
        let subj = if e.subject.trim().is_empty() { if de { "(kein Betreff)" } else { "(no subject)" } } else { e.subject.as_str() };
        let url = format!("{base}/mail/release/{}", l.token);
        let tag = if l.new { format!(" [{h_new}]") } else { String::new() };
        text.push_str(&format!("- {subj}{tag}\n  {h_from}: {} · {} · {}\n  {h_release}: {url}\n", e.sender, when(e.received, de, tz), why(&e.reason, de)));
        html.push_str(&format!(
            "<tr style=\"border-top:1px solid #e4e6ef\"><td style=\"padding:10px 8px 10px 0;vertical-align:top\"><b style=\"overflow-wrap:anywhere\">{}</b>{}<div style=\"color:#5e6580;font-size:12.5px;overflow-wrap:anywhere\">{} · {} · {}</div></td><td style=\"padding:10px 0;vertical-align:top;text-align:right;white-space:nowrap\"><a href=\"{}\" style=\"display:inline-block;padding:6px 12px;border-radius:8px;background:#304bb4;color:#fff;text-decoration:none;font-weight:600;font-size:13px\">{}</a></td></tr>",
            esc(subj),
            if l.new { format!(" <span style=\"background:#e8ecfb;color:#304bb4;border-radius:6px;padding:1px 6px;font-size:11px\">{h_new}</span>") } else { String::new() },
            esc(&e.sender),
            esc(&when(e.received, de, tz)),
            esc(&why(&e.reason, de)),
            esc(&url),
            h_release
        ));
    }
    html.push_str("</table>");
    if total > items.len() {
        text.push_str(&format!("\n{h_more}\n"));
        html.push_str(&format!("<p style=\"color:#5e6580\">{}</p>", esc(h_more)));
    }
    text.push_str(&format!("\n{h_open}: {open}\n"));
    html.push_str(&format!(
        "<p style=\"margin-top:18px\"><a href=\"{}\" style=\"color:#304bb4;font-weight:600\">{}</a></p>",
        esc(&open),
        h_open
    ));
    let off = if de {
        "Abbestellen: Einstellungen in der Web-App, Mail → Junk-E-Mail, „Per E-Mail über zurückgehaltene Nachrichten informieren“."
    } else {
        "To stop these mails: Settings in the web app, Mail → Junk Email, “Tell me by e-mail about held messages”."
    };
    text.push_str(&format!("--\n{off}\n"));
    html.push_str(&format!("<p style=\"color:#8a90a8;font-size:12px;margin-top:26px;border-top:1px solid #e4e6ef;padding-top:10px\">{}</p></div>", esc(off)));
    (subject, text, html)
}

/// Name and address the notices come from.
pub fn sender(app: &Shared) -> (String, String) {
    let s = app.spam();
    (s.quarantine_notice_name.unwrap_or_else(|| "Ondura".into()), s.quarantine_notice_from.unwrap_or_else(|| format!("postmaster@{}", app.hostname())))
}

/// Whether a mailbox gets a notice now: something new, and the last notice
/// at least `hours` ago.
pub fn due(last: Option<i64>, hours: u32, at: i64) -> bool {
    hours > 0 && last.is_none_or(|t| t <= at - i64::from(hours) * 3600)
}

/// Send the notices that are due (run every few minutes).
pub async fn notify(app: &Shared) {
    let hours = notice_hours(&app.spam());
    if hours == 0 {
        return;
    }
    let at = now();
    let Ok(boxes) = app.store.quarantine_unnotified() else { return };
    for uid in boxes {
        let Ok(Some(user)) = app.store.user(uid) else { continue };
        let settings = app.store.settings(uid).unwrap_or_default();
        if !user.enabled || !user.mailbox || settings.no_quarantine_notice {
            let _ = app.store.quarantine_mark_notified(uid);
            continue;
        }
        if !due(app.store.quarantine_notice_sent(uid).ok().flatten(), hours, at) {
            continue;
        }
        let Ok(fresh) = app.store.quarantine_new_ids(uid) else { continue };
        // Marked first, so a failure doesn't repeat the mail every few minutes.
        let _ = app.store.quarantine_mark_notified(uid);
        let _ = app.store.set_quarantine_notice_sent(uid, at);
        let Ok(all) = app.store.quarantine_list(Some(uid), "") else { continue };
        if fresh.is_empty() || all.is_empty() {
            continue;
        }
        let total = all.len();
        let items: Vec<Listed> = all
            .into_iter()
            .take(NOTICE_MAX)
            .filter_map(|entry| {
                let token = app.store.quarantine_token(entry.id).ok()?;
                Some(Listed { new: fresh.contains(&entry.id), entry, token })
            })
            .collect();
        let tz: chrono_tz::Tz = settings.time_zone.as_deref().and_then(|t| t.parse().ok()).or_else(|| app.cfg.time_zone.parse().ok()).unwrap_or(chrono_tz::UTC);
        let de = settings.language.as_deref().unwrap_or("en").starts_with("de");
        let days = app.spam().quarantine_days.unwrap_or(DEFAULT_DAYS);
        let (subject, text, html) = render(&items, total, days, de, &format!("https://{}", app.hostname()), tz);
        let (name, from) = sender(app);
        let raw = crate::digest::message_from(app, &user, &name, &from, &subject, &text, &html);
        if let Err(e) = crate::smtp::delivery::deliver(app, uid, &raw, Default::default()).await {
            tracing::warn!("quarantine notice for {} failed: {e:#}", user.email);
        }
    }
}

fn page(title: &str, body: &str) -> axum::response::Response {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{}</title>\
         <body style=\"font-family:system-ui,-apple-system,Segoe UI,sans-serif;background:#f4f6fb;color:#1b1f2b;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0\">\
         <div style=\"max-width:440px;width:100%;margin:16px;padding:28px;border-radius:16px;background:#fff;box-shadow:0 8px 30px rgba(20,30,70,.12)\"><h2 style=\"margin:0 0 12px;font-size:20px\">{}</h2>{body}</div></body>",
        esc(title),
        esc(title)
    );
    let mut r = (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    let h = r.headers_mut();
    h.insert("Content-Security-Policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    // Not "no-referrer": browsers then send "Origin: null" with the form, and
    // the release is refused.
    h.insert("Referrer-Policy", HeaderValue::from_static("same-origin"));
    h.insert("X-Robots-Tag", HeaderValue::from_static("noindex"));
    r
}

const BUTTON: &str = "padding:10px 18px;border:0;border-radius:10px;background:#304bb4;color:#fff;font-weight:600;font-size:15px;cursor:pointer";
const LINK: &str = "color:#304bb4;font-weight:600;text-decoration:none";

/// `GET|POST /mail/release/<token>`: the release link of a notice. GET asks,
/// POST releases (mail security scanners open links, but don't send forms).
pub async fn release_page(app: &Shared, token: &str, post: bool, headers: &axum::http::HeaderMap) -> axum::response::Response {
    let entry = app.store.quarantine_by_token(token).ok().flatten();
    let de_of = |uid: i64| app.store.settings(uid).ok().and_then(|s| s.language).unwrap_or_else(|| "en".into()).starts_with("de");
    let open = format!("<p style=\"margin:18px 0 0\"><a href=\"/mail/#quarantine\" style=\"{LINK}\">{{}}</a></p>");
    let Some(e) = entry else {
        let de = headers.get(axum::http::header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).is_some_and(|l| l.trim_start().starts_with("de"));
        return if de {
            page("Nicht mehr in der Quarantäne", &format!("<p>Diese Nachricht liegt nicht mehr in der Quarantäne: Sie wurde schon freigegeben oder gelöscht.</p>{}", open.replace("{}", "Quarantäne öffnen")))
        } else {
            page("No longer in the quarantine", &format!("<p>This message is no longer in the quarantine: it was released or deleted already.</p>{}", open.replace("{}", "Open quarantine")))
        };
    };
    let de = de_of(e.user_id);
    let tz: chrono_tz::Tz = app.store.settings(e.user_id).ok().and_then(|s| s.time_zone).and_then(|t| t.parse().ok()).or_else(|| app.cfg.time_zone.parse().ok()).unwrap_or(chrono_tz::UTC);
    let open = open.replace("{}", if de { "Quarantäne öffnen" } else { "Open quarantine" });
    let subj = if e.subject.trim().is_empty() { if de { "(kein Betreff)" } else { "(no subject)" } } else { e.subject.as_str() };
    let card = format!(
        "<div style=\"border:1px solid #e4e6ef;border-radius:10px;padding:12px;margin:0 0 16px\"><b style=\"overflow-wrap:anywhere\">{}</b><div style=\"color:#5e6580;font-size:13px;overflow-wrap:anywhere;margin-top:4px\">{} · {} · {}</div><div style=\"color:#5e6580;font-size:13px;margin-top:2px\">{} {}</div></div>",
        esc(subj),
        esc(&e.sender),
        esc(&when(e.received, de, tz)),
        esc(&why(&e.reason, de)),
        if de { "An" } else { "To" },
        esc(&e.mailbox)
    );
    if !post {
        let (title, ask, btn) = if de {
            ("Nachricht freigeben?", "Die Nachricht wird in deinen Posteingang zugestellt. Gib sie nur frei, wenn du dem Absender vertraust.", "Freigeben")
        } else {
            ("Release this message?", "The message is delivered to your inbox. Only release it if you trust the sender.", "Release")
        };
        return page(title, &format!("{card}<p style=\"color:#3a3f55\">{ask}</p><form method=post><button style=\"{BUTTON}\">{btn}</button></form>{open}"));
    }
    if !crate::http::origin_ok(headers) {
        return page("Ondura", if de { "<p>Die Anfrage kam nicht von dieser Seite.</p>" } else { "<p>The request didn't come from this page.</p>" });
    }
    match release(app, e.id).await {
        Ok(e) => {
            app.store.audit(&e.mailbox, "quarantine.release", &format!("{} \"{}\" from {} (notice link)", e.mailbox, e.subject, e.sender));
            let (title, done, inbox) = if de {
                ("Freigegeben", "Die Nachricht wurde in deinen Posteingang zugestellt.", "Posteingang öffnen")
            } else {
                ("Released", "The message was delivered to your inbox.", "Open inbox")
            };
            page(title, &format!("{card}<p>{done}</p><p style=\"margin:18px 0 0\"><a href=\"/mail/\" style=\"{LINK}\">{inbox}</a></p>"))
        }
        Err(err) => {
            tracing::warn!("release from the quarantine failed: {err:#}");
            page("Ondura", if de { "<p>Die Nachricht konnte gerade nicht zugestellt werden. Versuche es später noch einmal.</p>" } else { "<p>The message couldn't be delivered just now. Please try again later.</p>" })
        }
    }
}

/// The daily clean-up.
pub fn purge(app: &Shared) {
    let days = app.spam().quarantine_days.unwrap_or(DEFAULT_DAYS);
    match app.store.quarantine_purge(days) {
        Ok(n) if n > 0 => tracing::info!(removed = n, "old quarantined messages removed"),
        Ok(_) => {}
        Err(e) => tracing::warn!("quarantine clean-up failed: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn held_listed_released_and_purged() {
        let (app, user) = crate::app::App::test();
        let raw = b"From: Spammer <win@lotto.example>\r\nTo: niklas@example.com\r\nSubject: You won\r\n\r\nclick".to_vec();
        let id = app.store.quarantine_add(user.id, &raw, "spam 12.0").unwrap();
        app.store.quarantine_add(user.id, b"From: a@b.example\r\nSubject: Other\r\n\r\nx", "rule Block").unwrap();
        assert_eq!(app.store.quarantine_count(user.id).unwrap(), 2);
        let found = app.store.quarantine_list(Some(user.id), "lotto").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].subject, "You won");
        assert_eq!(found[0].reason, "spam 12.0");
        assert_eq!(app.store.quarantine_list(None, "").unwrap().len(), 2);
        super::release(&app, id).await.unwrap();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap()[0].subject, "You won");
        assert_eq!(app.store.quarantine_count(user.id).unwrap(), 1);
        app.store.db().execute("UPDATE quarantine SET received = 0", crate::db::params![]).unwrap();
        assert_eq!(app.store.quarantine_purge(30).unwrap(), 1);
        assert_eq!(app.store.quarantine_count(user.id).unwrap(), 0);
    }

    async fn body(r: axum::response::Response) -> String {
        String::from_utf8(axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn recipients_are_told_and_release_by_link() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let inbox = s.folder_by_role(user.id, "inbox").unwrap().unwrap();
        let a = s.quarantine_add(user.id, b"From: win@lotto.example\r\nSubject: You won\r\n\r\nclick", "spam 12.0").unwrap();
        s.quarantine_add(user.id, b"From: a@b.example\r\nSubject: Rechnung\r\n\r\nx", "rule Block").unwrap();
        super::notify(&app).await;
        let items = s.items(inbox.id, 0, 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].subject, "2 new messages in your quarantine");
        assert!(s.quarantine_unnotified().unwrap().is_empty());
        // Nothing new: no second mail; something new within the 4 hours: later.
        super::notify(&app).await;
        s.quarantine_add(user.id, b"From: c@d.example\r\nSubject: Third\r\n\r\nx", "spam 9.0").unwrap();
        super::notify(&app).await;
        assert_eq!(s.items(inbox.id, 0, 10).unwrap().len(), 1);
        s.set_quarantine_notice_sent(user.id, super::now() - 5 * 3600).unwrap();
        super::notify(&app).await;
        let items = s.items(inbox.id, 0, 10).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|i| i.subject == "1 new message in your quarantine"));
        // Turned off by the person: nothing.
        let mut set = s.settings(user.id).unwrap();
        set.no_quarantine_notice = true;
        s.set_settings(user.id, &set).unwrap();
        s.quarantine_add(user.id, b"From: e@f.example\r\nSubject: Fourth\r\n\r\nx", "spam 9.0").unwrap();
        s.set_quarantine_notice_sent(user.id, 0).unwrap();
        super::notify(&app).await;
        assert_eq!(s.items(inbox.id, 0, 10).unwrap().len(), 2);
        assert!(s.quarantine_unnotified().unwrap().is_empty());

        // The release link: opening it only asks, the form releases.
        let token = s.quarantine_token(a).unwrap();
        assert!(crate::meetings::is_token(&token));
        let h = axum::http::HeaderMap::new();
        let page = super::release_page(&app, &token, false, &h).await;
        assert_eq!(page.headers()["Referrer-Policy"], "same-origin");
        let page = body(page).await;
        assert!(page.contains("You won") && page.contains("<form method=post>"));
        assert_eq!(s.quarantine_count(user.id).unwrap(), 4);
        let page = body(super::release_page(&app, &token, true, &h).await).await;
        assert!(page.contains("delivered to your inbox"), "{page}");
        assert_eq!(s.quarantine_count(user.id).unwrap(), 3);
        assert!(s.items(inbox.id, 0, 10).unwrap().iter().any(|i| i.subject == "You won"));
        let page = body(super::release_page(&app, &token, true, &h).await).await;
        assert!(page.contains("no longer in the quarantine"));
        assert!(s.quarantine_by_token("").unwrap().is_none());
    }

    #[test]
    fn notice_text() {
        let e = |id, subject: &str, reason: &str| super::Entry { id, user_id: 1, mailbox: "n@example.com".into(), received: 1_796_626_800, sender: "x@spam.example".into(), subject: subject.into(), reason: reason.into(), size: 10 };
        let items = vec![
            super::Listed { entry: e(1, "Gewinn <b>", "spam 11"), token: "a".repeat(32), new: true },
            super::Listed { entry: e(2, "", "rule Sperre"), token: "b".repeat(32), new: false },
        ];
        let (subject, text, html) = super::render(&items, 2, 30, true, "https://mail.example.com", chrono_tz::Europe::Berlin);
        assert_eq!(subject, "1 neue Nachricht in deiner Quarantäne");
        assert!(text.contains(&format!("https://mail.example.com/mail/release/{}", "a".repeat(32))));
        assert!(text.contains("Regel „Sperre“") && text.contains("07.12.2026 08:00") && text.contains("(kein Betreff)"));
        assert!(html.contains("Gewinn &lt;b&gt;") && html.contains("https://mail.example.com/mail/#quarantine"));
        assert!(super::due(None, 4, 100) && !super::due(Some(0), 0, 1_000_000) && !super::due(Some(100), 4, 3600));
    }

    #[test]
    fn notice_sender() {
        let (app, user) = crate::app::App::test();
        assert_eq!(super::sender(&app), ("Ondura".to_string(), format!("postmaster@{}", app.hostname())));
        let mut o = crate::app::SpamOverrides { quarantine_notice_from: Some(" Spam@Example.com ".into()), quarantine_notice_name: Some("IT, Spamfilter".into()), ..Default::default() };
        o.validate().unwrap();
        let s = o.apply(&app.cfg.spam);
        assert_eq!((s.quarantine_notice_from.as_deref(), s.quarantine_notice_name.as_deref()), (Some("spam@example.com"), Some("IT, Spamfilter")));
        let raw = crate::digest::message_from(&app, &user, "IT, Spamfilter", "spam@example.com", "x", "t", "<p>h</p>");
        assert!(String::from_utf8_lossy(&raw).starts_with("From: \"IT, Spamfilter\" <spam@example.com>\r\n"));
        let raw = crate::digest::message_from(&app, &user, "Quarantäne", "spam@example.com", "x", "t", "h");
        assert_eq!(crate::mime::parse_meta(&raw).from.unwrap().name, "Quarantäne");
        // Empty goes back to the default; a broken address is refused.
        let mut o = crate::app::SpamOverrides { quarantine_notice_from: Some("".into()), ..Default::default() };
        o.validate().unwrap();
        assert!(o.apply(&app.cfg.spam).quarantine_notice_from.is_none());
        assert!(crate::app::SpamOverrides { quarantine_notice_from: Some("kein mail".into()), ..Default::default() }.validate().is_err());
    }
}
