//! The weekly site digest: on Monday morning (in the person's time zone)
//! everyone with a mailbox who belongs to sites gets one mail with what is
//! new there — news of the past week, events of the coming week and unread
//! channel posts. Nothing new, no mail. People turn it off in Settings
//! (`UserSettings::no_site_digest`); the mail says how.

use anyhow::Result;
use chrono::{Datelike, Timelike};

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::store::{Store, User, now};

/// What is new in one site.
#[derive(Debug, Default)]
pub struct SiteNews {
    pub id: i64,
    pub name: String,
    /// (page id, title, excerpt, author)
    pub news: Vec<(i64, String, String, String)>,
    /// (start, title, all day)
    pub events: Vec<(i64, String, bool)>,
    /// (channel, name, unread posts)
    pub channels: Vec<(i64, String, i64)>,
}

impl Store {
    pub fn digest_sent(&self, user_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT last_sent FROM site_digests WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    pub fn set_digest_sent(&self, user_id: i64, at: i64) -> Result<()> {
        self.db().execute(
            "INSERT INTO site_digests (user_id, last_sent) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET last_sent = excluded.last_sent",
            params![user_id, at],
        )?;
        Ok(())
    }
}

/// What is new for someone in their sites since `since`, as of `at`.
pub fn collect(store: &Store, user: &User, since: i64, at: i64) -> Result<Vec<SiteNews>> {
    let chats = store.chats_for(user.id)?;
    let mut out = Vec::new();
    for (site, _) in store.sites_for(user.id)? {
        let mut s = SiteNews { id: site.id, name: site.name.clone(), ..Default::default() };
        for p in store.site_pages(site.id)?.into_iter().filter(|p| p.news && p.created > since && p.created <= at) {
            s.news.push((p.id, p.title.clone(), crate::sites::excerpt(&p.body, 160), p.created_by.clone()));
        }
        s.news.sort_by_key(|n| std::cmp::Reverse(n.0));
        s.news.truncate(10);
        for e in store.site_events(site.id, at, at + 7 * 86_400)?.into_iter().take(10) {
            s.events.push((e.start, e.title.clone(), e.all_day));
        }
        for (id, name) in store.site_channels(site.id)? {
            if let Some(c) = chats.iter().find(|c| c.chat.id == id).filter(|c| c.unread > 0) {
                s.channels.push((id, name, c.unread));
            }
        }
        if !(s.news.is_empty() && s.events.is_empty() && s.channels.is_empty()) {
            out.push(s);
        }
    }
    Ok(out)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Subject, plain text and HTML of the digest.
pub fn render(sites: &[SiteNews], de: bool, base: &str, tz: chrono_tz::Tz) -> (String, String, String) {
    let when = |ts: i64, all_day: bool| {
        let d = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default().with_timezone(&tz);
        let days_de = ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"];
        let days_en = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        let wd = d.weekday().num_days_from_monday() as usize;
        let day = if de { format!("{} {}.{}.", days_de[wd], d.day(), d.month()) } else { format!("{} {}/{}", days_en[wd], d.month(), d.day()) };
        if all_day { day } else { format!("{day} {:02}:{:02}", d.hour(), d.minute()) }
    };
    let subject = if de { "Neues aus deinen Websites".to_string() } else { "What's new in your sites".to_string() };
    let (h_news, h_events, h_channels) = if de { ("Neuigkeiten", "Termine dieser Woche", "Ungelesen in Kanälen") } else { ("News", "Events this week", "Unread in channels") };
    let mut text = format!("{subject}\n\n");
    let mut html = format!(
        "<div style=\"font-family:-apple-system,Segoe UI,Roboto,Helvetica,Arial,sans-serif;max-width:640px;color:#161a2e\"><h1 style=\"font-size:20px;color:#304bb4\">{}</h1>",
        esc(&subject)
    );
    for s in sites {
        let site_url = format!("{base}/sites/site/{}", s.id);
        text.push_str(&format!("== {} ==\n{site_url}\n", s.name));
        html.push_str(&format!(
            "<h2 style=\"font-size:17px;margin:22px 0 6px\"><a href=\"{}\" style=\"color:#161a2e;text-decoration:none\">{}</a></h2>",
            esc(&site_url),
            esc(&s.name)
        ));
        if !s.news.is_empty() {
            text.push_str(&format!("{h_news}:\n"));
            html.push_str(&format!("<div style=\"font-weight:600;color:#5e6580;font-size:13px;margin-top:8px\">{h_news}</div>"));
            for (id, title, excerpt, by) in &s.news {
                let url = format!("{base}/sites/page/{id}");
                text.push_str(&format!("- {title} ({by})\n  {excerpt}\n  {url}\n"));
                html.push_str(&format!(
                    "<div style=\"margin:6px 0 10px\"><a href=\"{}\" style=\"color:#304bb4;font-weight:600\">{}</a> <span style=\"color:#5e6580\">· {}</span><div style=\"color:#3a3f55\">{}</div></div>",
                    esc(&url),
                    esc(title),
                    esc(by),
                    esc(excerpt)
                ));
            }
        }
        if !s.events.is_empty() {
            text.push_str(&format!("{h_events}:\n"));
            html.push_str(&format!("<div style=\"font-weight:600;color:#5e6580;font-size:13px;margin-top:8px\">{h_events}</div><ul style=\"margin:4px 0;padding-left:18px\">"));
            for (start, title, all_day) in &s.events {
                text.push_str(&format!("- {}: {title}\n", when(*start, *all_day)));
                html.push_str(&format!("<li><b>{}</b> {}</li>", esc(&when(*start, *all_day)), esc(title)));
            }
            html.push_str("</ul>");
        }
        if !s.channels.is_empty() {
            text.push_str(&format!("{h_channels}:\n"));
            html.push_str(&format!("<div style=\"font-weight:600;color:#5e6580;font-size:13px;margin-top:8px\">{h_channels}</div><ul style=\"margin:4px 0;padding-left:18px\">"));
            for (id, name, n) in &s.channels {
                let url = format!("{base}/meet/{id}");
                text.push_str(&format!("- #{name}: {n}  {url}\n"));
                html.push_str(&format!("<li><a href=\"{}\" style=\"color:#304bb4\">#{}</a> · {n}</li>", esc(&url), esc(name)));
            }
            html.push_str("</ul>");
        }
        text.push('\n');
    }
    let off = if de {
        "Du bekommst diese Zusammenfassung jeden Montag. Abbestellen: Einstellungen in der Web-App, „Wöchentliche Zusammenfassung meiner Websites“."
    } else {
        "You get this summary every Monday. To stop it: Settings in the web app, “Weekly summary of my sites”."
    };
    text.push_str(&format!("--\n{off}\n"));
    html.push_str(&format!("<p style=\"color:#8a90a8;font-size:12px;margin-top:26px;border-top:1px solid #e4e6ef;padding-top:10px\">{}</p></div>", esc(off)));
    (subject, text, html)
}

/// The complete message for someone's inbox.
pub fn message(app: &Shared, user: &User, subject: &str, text: &str, html: &str) -> Vec<u8> {
    message_from(app, user, "Ondura", &format!("postmaster@{}", app.hostname()), subject, text, html)
}

/// The same from another sender.
pub fn message_from(app: &Shared, user: &User, from_name: &str, from: &str, subject: &str, text: &str, html: &str) -> Vec<u8> {
    let b = format!("alt-{}", uuid::Uuid::new_v4().simple());
    let date = chrono::Utc::now().to_rfc2822();
    let to = crate::mime::encode_word(if user.name.is_empty() { &user.email } else { &user.name });
    format!(
        "From: {fname} <{from}>\r\nTo: {to} <{email}>\r\nSubject: {subj}\r\nDate: {date}\r\nMessage-ID: <digest-{id}@{host}>\r\nMIME-Version: 1.0\r\nAuto-Submitted: auto-generated\r\nPrecedence: bulk\r\n\
         Content-Type: multipart/alternative; boundary=\"{b}\"\r\n\r\n--{b}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{t}--{b}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{h}--{b}--\r\n",
        host = app.hostname(),
        fname = {
            let w = crate::mime::encode_word(from_name);
            if w == from_name && from_name.contains(['(', ')', '<', '>', '@', ',', ';', ':', '\\', '"', '.', '[', ']']) { format!("\"{}\"", from_name.replace(['"', '\\'], "")) } else { w }
        },
        email = user.email,
        subj = crate::mime::encode_word(subject),
        id = uuid::Uuid::new_v4().simple(),
        t = crate::mime::wrap_base64(text.as_bytes()),
        h = crate::mime::wrap_base64(html.as_bytes()),
    )
    .into_bytes()
}

/// Whether it is digest time for someone: Monday 07:00–11:59 in their time
/// zone, and none sent in the last six days.
pub fn due(store: &Store, user: &User, tz: chrono_tz::Tz, at: i64) -> Result<bool> {
    let local = chrono::DateTime::from_timestamp(at, 0).unwrap_or_default().with_timezone(&tz);
    if local.weekday() != chrono::Weekday::Mon || !(7..12).contains(&local.hour()) {
        return Ok(false);
    }
    Ok(store.digest_sent(user.id)?.is_none_or(|t| t < at - 6 * 86_400))
}

/// Send the digests that are due (run every few minutes).
pub async fn run(app: &Shared) {
    if !crate::features::on(app, "sites") {
        return;
    }
    let at = now();
    let Ok(users) = app.store.users() else { return };
    for user in users.into_iter().filter(|u| u.enabled && u.mailbox && u.kind == "user") {
        let settings = app.store.settings(user.id).unwrap_or_default();
        if settings.no_site_digest {
            continue;
        }
        let tz: chrono_tz::Tz = settings.time_zone.as_deref().and_then(|t| t.parse().ok()).or_else(|| app.cfg.time_zone.parse().ok()).unwrap_or(chrono_tz::UTC);
        if !matches!(due(&app.store, &user, tz, at), Ok(true)) {
            continue;
        }
        // Marked first, so a failure doesn't repeat the mail every few minutes.
        let since = app.store.digest_sent(user.id).ok().flatten().unwrap_or(at - 7 * 86_400).max(at - 14 * 86_400);
        let _ = app.store.set_digest_sent(user.id, at);
        let Ok(sites) = collect(&app.store, &user, since, at) else { continue };
        if sites.is_empty() {
            continue;
        }
        let de = settings.language.as_deref().unwrap_or("en").starts_with("de");
        let (subject, text, html) = render(&sites, de, &format!("https://{}", app.hostname()), tz);
        let raw = message(app, &user, &subject, &text, &html);
        if let Err(e) = crate::smtp::delivery::deliver(app, user.id, &raw, Default::default()).await {
            tracing::warn!("site digest for {} failed: {e:#}", user.email);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::Role;

    #[tokio::test]
    async fn weekly_site_digest() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let site = s.create_site(user.id, "Messe", "").unwrap();
        s.set_site_member(site, anna.id, Role::Viewer).unwrap();
        let at = now();
        // Nothing new: nothing to tell.
        assert!(collect(s, &anna, at - 7 * 86_400, at).unwrap().is_empty());
        let page = s.save_site_page(site, None, &crate::sites::PageInput { title: "Stand steht", body: "Halle 3, **Stand B12** ist fertig aufgebaut.", news: true, layout: None }, "Niklas").unwrap();
        s.save_site_page(site, None, &crate::sites::PageInput { title: "Handbuch", body: "x", news: false, layout: None }, "Niklas").unwrap();
        let body = serde_json::json!({ "site": site, "title": "Eröffnung", "start": at + 86_400, "end": at + 90_000 }).to_string();
        crate::webmail::site_api::save_event(&app, &user, &axum::body::Bytes::from(body)).await.unwrap();
        let ch = s.create_site_channel(site, user.id, "Allgemein").unwrap();
        s.post_chat_message(ch, user.id, "Hallo").unwrap();
        let news = collect(s, &anna, at - 7 * 86_400, at + 10).unwrap();
        assert_eq!(news.len(), 1);
        assert_eq!((news[0].news.len(), news[0].news[0].0, news[0].events.len(), news[0].channels.len()), (1, page, 1, 1));
        assert!(news[0].news[0].2.contains("Stand B12") && !news[0].news[0].2.contains("**"));
        let (subject, text, html) = render(&news, true, "https://mail.example.com", chrono_tz::Europe::Berlin);
        assert_eq!(subject, "Neues aus deinen Websites");
        assert!(text.contains("Stand steht") && text.contains("Eröffnung") && text.contains("#Allgemein: 1"));
        assert!(html.contains(&format!("https://mail.example.com/sites/page/{page}")) && html.contains(&format!("/meet/{ch}")));
        let raw = message(&app, &anna, &subject, &text, &html);
        let meta = crate::mime::parse_meta(&raw);
        assert_eq!(meta.subject, "Neues aus deinen Websites");
        // Monday morning only, and once a week.
        let tz = chrono_tz::Europe::Berlin;
        let monday_8 = 1_796_626_800; // Mon 2026-12-07 08:00 Berlin
        assert!(due(s, &anna, tz, monday_8).unwrap());
        assert!(!due(s, &anna, tz, monday_8 - 2 * 3600).unwrap());
        assert!(!due(s, &anna, tz, monday_8 + 86_400).unwrap());
        s.set_digest_sent(anna.id, monday_8).unwrap();
        assert!(!due(s, &anna, tz, monday_8 + 3600).unwrap());
        assert!(due(s, &anna, tz, monday_8 + 7 * 86_400).unwrap());
    }
}
