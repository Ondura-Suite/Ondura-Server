//! Booking pages: people outside (or inside) pick a free time from
//! someone's calendar and book it.
//!
//! A booking page belongs to an account with a mailbox and has a title and a
//! JSON spec: `description`, `duration` (minutes), `step` (minutes between
//! possible starts), `buffer` (minutes kept free before and after other
//! appointments), `days` (weekly hours: `[weekday 0 = Monday, "09:00",
//! "17:00"]`, several per day allowed), `horizon` (days ahead that can be
//! booked), `notice` (hours ahead at least), `perDay` (bookings at most per
//! day through this page, 0 = any), `location`, `meet` (an Ondura Meet link
//! for each booking) and `enabled`. Hours are in the owner's time zone.
//!
//! Teams: `staff` lists the addresses of the accounts that take bookings
//! (none: the owner alone); `services` offers several kinds of appointment
//! (`id`, `name`, `duration`, `description`, and the `staff` addresses who
//! give it, none meaning everyone). With `pickStaff` people choose whom
//! they book; otherwise (or when they choose "anyone") the free person
//! with the fewest bookings that day takes it. A booking then goes into
//! that person's calendar, with them as organizer; the service it was for
//! is kept in `booking_services`. Nobody is put in a team without agreeing
//! (`booking_staff`): the page shows anyone with the link when they are
//! free, and sends invitations in their name.
//!
//! Free times are the weekly hours minus everything busy in the owner's
//! calendars (with the buffer). A booking becomes a meeting in the owner's
//! calendar with the person who booked as attendee, who gets the invitation
//! by mail with a link to cancel; the owner gets a notice. Nobody checks
//! whose address was entered, and the mail goes out in the owner's name: so
//! it says what was booked and the name given ([`booker`]), and nothing else
//! somebody typed. Their note is for the owner, in the owner's calendar.

use anyhow::{Result, bail};
use chrono::{Datelike, NaiveTime, TimeZone};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now, shown_name};

pub const MAX_PAGES: i64 = 50;
pub const MAX_UPCOMING: i64 = 1000;
/// How long the note to a booking can be.
pub const MAX_NOTE: usize = 2000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub id: i64,
    pub owner_id: i64,
    pub token: String,
    pub title: String,
    pub spec: Value,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Booking {
    pub id: i64,
    pub page_id: i64,
    pub owner_id: i64,
    pub item_id: i64,
    pub uid: String,
    pub name: String,
    pub email: String,
    pub note: String,
    pub start: i64,
    pub end: i64,
    #[serde(skip)]
    pub cancel_token: String,
    pub created: i64,
}

/// A booking as its page's owner and whoever takes it see it.
#[derive(Debug, Clone, Serialize)]
pub struct OpenBooking {
    #[serde(flatten)]
    pub booking: Booking,
    /// The service it is for (none for pages without).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Who takes it, when that isn't the page's owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staff: Option<String>,
}

/// Where a colleague named in the team of somebody's page stands. Only who
/// agreed takes bookings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    Asked,
    Yes,
    No,
}

impl Consent {
    pub fn as_str(self) -> &'static str {
        match self {
            Consent::Asked => "asked",
            Consent::Yes => "yes",
            Consent::No => "no",
        }
    }

    fn of(s: &str) -> Consent {
        match s {
            "yes" => Consent::Yes,
            "no" => Consent::No,
            _ => Consent::Asked,
        }
    }
}

/// The addresses in the team of a page.
pub fn team(spec: &Value) -> Vec<&str> {
    spec.get("staff").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
}

pub fn clip(s: &str, n: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control() || *c == '\n').take(n).collect()
}

/// The name somebody books under. It stands in the subject of a mail that
/// goes to whatever address they enter: no place for an advertisement.
pub fn booker(name: &str) -> Result<String> {
    let name: String = shown_name(name).chars().take(100).collect();
    if name.is_empty() {
        bail!("Please enter your name.");
    }
    let low = name.to_lowercase();
    if ["://", "www.", "http"].iter().any(|x| low.contains(x)) {
        bail!("Please enter your name without a web address.");
    }
    Ok(name)
}

pub fn random_bytes() -> [u8; 16] {
    let mut b = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("random bytes");
    b
}

fn token() -> String {
    hex::encode(random_bytes())
}

/// A start as the owner reads it, for notices: `2026-12-03 14:30`.
pub fn when_text(t: i64, tz: chrono_tz::Tz) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn hm(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M").ok()
}

/// The spec as kept: known fields, sensible ranges.
pub fn clean_spec(spec: &Value) -> Result<Value> {
    let num = |k: &str, d: i64, lo: i64, hi: i64| spec.get(k).and_then(Value::as_i64).unwrap_or(d).clamp(lo, hi);
    let mut out = Map::new();
    out.insert("description".into(), Value::from(clip(spec.get("description").and_then(Value::as_str).unwrap_or(""), 2000)));
    let duration = num("duration", 30, 5, 480);
    out.insert("duration".into(), Value::from(duration));
    out.insert("step".into(), Value::from(num("step", duration.min(60), 5, 480)));
    out.insert("buffer".into(), Value::from(num("buffer", 0, 0, 240)));
    out.insert("horizon".into(), Value::from(num("horizon", 30, 1, 365)));
    out.insert("notice".into(), Value::from(num("notice", 2, 0, 720)));
    out.insert("perDay".into(), Value::from(num("perDay", 0, 0, 100)));
    out.insert("location".into(), Value::from(clip(spec.get("location").and_then(Value::as_str).unwrap_or(""), 300)));
    out.insert("meet".into(), Value::from(spec.get("meet").and_then(Value::as_bool) == Some(true)));
    out.insert("enabled".into(), Value::from(spec.get("enabled").and_then(Value::as_bool) != Some(false)));
    // The team and what it offers.
    let mut staff: Vec<Value> = Vec::new();
    for e in spec.get("staff").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str).take(50) {
        let e = e.trim().to_ascii_lowercase();
        if e.is_empty() {
            continue;
        }
        if !valid_email(&e) {
            bail!("“{e}” isn't an email address.");
        }
        if !staff.iter().any(|x| x == &e) {
            staff.push(Value::from(e));
        }
    }
    out.insert("staff".into(), Value::Array(staff.clone()));
    out.insert("pickStaff".into(), Value::from(spec.get("pickStaff").and_then(Value::as_bool) == Some(true) && staff.len() > 1));
    let mut services: Vec<Value> = Vec::new();
    for (i, sv) in spec.get("services").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().take(20).enumerate() {
        let name = clip(sv.get("name").and_then(Value::as_str).unwrap_or(""), 200);
        if name.is_empty() {
            continue;
        }
        let mut id: String = sv.get("id").and_then(Value::as_str).unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).take(20).collect();
        if id.is_empty() || services.iter().any(|x| x["id"] == id.as_str()) {
            id = format!("s{}", i + 1);
        }
        let who: Vec<Value> = sv.get("staff").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str).map(|e| e.trim().to_ascii_lowercase()).filter(|e| staff.iter().any(|x| x == e.as_str())).map(Value::from).collect();
        services.push(serde_json::json!({
            "id": id, "name": name,
            "duration": sv.get("duration").and_then(Value::as_i64).unwrap_or(duration).clamp(5, 480),
            "description": clip(sv.get("description").and_then(Value::as_str).unwrap_or(""), 1000),
            "staff": who,
        }));
    }
    out.insert("services".into(), Value::Array(services));
    let mut days = Vec::new();
    for d in spec.get("days").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().take(50) {
        let (Some(wd), Some(from), Some(to)) = (d.get(0).and_then(Value::as_i64), d.get(1).and_then(Value::as_str).and_then(hm), d.get(2).and_then(Value::as_str).and_then(hm)) else { continue };
        if !(0..7).contains(&wd) || to <= from {
            bail!("Each time range needs a start before its end.");
        }
        days.push(Value::Array(vec![Value::from(wd), Value::from(from.format("%H:%M").to_string()), Value::from(to.format("%H:%M").to_string())]));
    }
    out.insert("days".into(), Value::Array(days));
    Ok(Value::Object(out))
}

/// The page's spec for one of its services: its length instead of the page's.
pub fn for_service(spec: &Value, service: Option<&Value>) -> Value {
    let mut s = spec.clone();
    if let Some(d) = service.and_then(|sv| sv.get("duration")).and_then(Value::as_i64) {
        s["duration"] = Value::from(d);
    }
    s
}

/// A service of the page by its id.
pub fn service<'a>(spec: &'a Value, id: &str) -> Option<&'a Value> {
    spec.get("services").and_then(Value::as_array)?.iter().find(|s| s["id"] == id)
}

/// Possible starts (UTC) between `from` and `to`, before anything busy is
/// taken out: the weekly hours of each day in `tz`, every `step` minutes.
pub fn candidate_starts(spec: &Value, tz: chrono_tz::Tz, from: i64, to: i64) -> Vec<i64> {
    let duration = spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
    let step = spec.get("step").and_then(Value::as_i64).unwrap_or(30).max(5) * 60;
    let days: Vec<(u32, NaiveTime, NaiveTime)> = spec
        .get("days")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|d| Some((d.get(0)?.as_u64()? as u32, hm(d.get(1)?.as_str()?)?, hm(d.get(2)?.as_str()?)?))).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    let Some(first) = chrono::DateTime::from_timestamp(from, 0) else { return out };
    let mut day = first.with_timezone(&tz).date_naive();
    let last = chrono::DateTime::from_timestamp(to, 0).map(|d| d.with_timezone(&tz).date_naive()).unwrap_or(day);
    while day <= last && out.len() < 5000 {
        let wd = day.weekday().num_days_from_monday();
        for (_, a, b) in days.iter().filter(|(d, _, _)| *d == wd) {
            let (Some(s), Some(e)) = (tz.from_local_datetime(&day.and_time(*a)).earliest(), tz.from_local_datetime(&day.and_time(*b)).earliest()) else { continue };
            let (s, e) = (s.timestamp(), e.timestamp());
            let mut t = s;
            while t + duration <= e {
                if t >= from && t < to {
                    out.push(t);
                }
                t += step;
            }
        }
        let Some(next) = day.succ_opt() else { break };
        day = next;
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The starts still free: not too soon, not too far ahead, nothing busy
/// (with the buffer) and the day not full. `busy` are (start, end) pairs in
/// any order, `booked_on` counts this page's bookings on the day of a start.
pub fn free_starts(spec: &Value, candidates: &[i64], busy: &[(i64, i64)], booked_on: &dyn Fn(i64) -> i64, at: i64) -> Vec<i64> {
    let duration = spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
    let buffer = spec.get("buffer").and_then(Value::as_i64).unwrap_or(0) * 60;
    let notice = spec.get("notice").and_then(Value::as_i64).unwrap_or(2) * 3600;
    let horizon = spec.get("horizon").and_then(Value::as_i64).unwrap_or(30) * 86_400;
    let per_day = spec.get("perDay").and_then(Value::as_i64).unwrap_or(0);
    // Times that overlap or touch as one: a full calendar has thousands, and
    // each possible start only has to look at the next.
    let mut sorted = busy.to_vec();
    sorted.sort_unstable();
    let mut taken: Vec<(i64, i64)> = Vec::new();
    for (from, to) in sorted {
        match taken.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => taken.push((from, to)),
        }
    }
    let is_free = |s: i64| taken.get(taken.partition_point(|b| b.1 <= s - buffer)).is_none_or(|b| s + duration + buffer <= b.0);
    candidates
        .iter()
        .copied()
        .filter(|s| *s >= at + notice && *s <= at + horizon)
        .filter(|s| is_free(*s))
        .filter(|s| per_day == 0 || booked_on(*s) < per_day)
        .collect()
}

pub fn valid_email(e: &str) -> bool {
    let e = e.trim();
    let Some((local, domain)) = e.rsplit_once('@') else { return false };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && e.len() <= 254 && !e.contains(char::is_whitespace) && !e.contains(['<', '>', ',', ';', '"'])
}

const PAGE_COLUMNS: &str = "id, owner_id, token, title, spec, created";
const BOOKING_COLUMNS: &str = "id, page_id, owner_id, item_id, uid, name, email, note, start_at, end_at, cancel_token, created";

fn page_row(r: &crate::db::Row) -> Result<Page> {
    let spec: String = r.get(4)?;
    Ok(Page { id: r.get(0)?, owner_id: r.get(1)?, token: r.get(2)?, title: r.get(3)?, spec: serde_json::from_str(&spec).unwrap_or(Value::Null), created: r.get(5)? })
}

fn booking_row(r: &crate::db::Row) -> Result<Booking> {
    Ok(Booking {
        id: r.get(0)?,
        page_id: r.get(1)?,
        owner_id: r.get(2)?,
        item_id: r.get(3)?,
        uid: r.get(4)?,
        name: r.get(5)?,
        email: r.get(6)?,
        note: r.get(7)?,
        start: r.get(8)?,
        end: r.get(9)?,
        cancel_token: r.get(10)?,
        created: r.get(11)?,
    })
}

impl Store {
    pub fn add_booking_page(&self, owner: i64, title: &str, spec: &Value) -> Result<Page> {
        let title = clip(title, 200);
        if title.is_empty() {
            bail!("A booking page needs a title.");
        }
        let spec = clean_spec(spec)?;
        let n: i64 = self.db().query_row("SELECT COUNT(*) FROM booking_pages WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        if n >= MAX_PAGES {
            bail!("There are too many booking pages.");
        }
        let id: i64 = self.db().query_row("INSERT INTO booking_pages (owner_id, token, title, spec, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id", params![owner, token(), &title, spec.to_string(), now()], |r| r.get(0))?;
        self.booking_page(id)?.ok_or_else(|| anyhow::anyhow!("page vanished"))
    }

    pub fn update_booking_page(&self, id: i64, title: &str, spec: &Value) -> Result<()> {
        let title = clip(title, 200);
        if title.is_empty() {
            bail!("A booking page needs a title.");
        }
        let spec = clean_spec(spec)?;
        self.db().execute("UPDATE booking_pages SET title = ?2, spec = ?3 WHERE id = ?1", params![id, &title, spec.to_string()])?;
        Ok(())
    }

    pub fn booking_page(&self, id: i64) -> Result<Option<Page>> {
        self.db_read().query_row(&format!("SELECT {PAGE_COLUMNS} FROM booking_pages WHERE id = ?1"), [id], page_row).optional()
    }

    pub fn booking_page_by_token(&self, token: &str) -> Result<Option<Page>> {
        self.db_read().query_row(&format!("SELECT {PAGE_COLUMNS} FROM booking_pages WHERE token = ?1"), [token], page_row).optional()
    }

    pub fn booking_pages_of(&self, owner: i64) -> Result<Vec<Page>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {PAGE_COLUMNS} FROM booking_pages WHERE owner_id = ?1 ORDER BY LOWER(title), id"))?;
        st.query_map([owner], page_row)
    }

    /// The page goes; bookings made through it stay in the calendar.
    pub fn delete_booking_page(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM booking_services WHERE booking_id IN (SELECT id FROM bookings WHERE page_id = ?1)", [id])?;
        tx.execute("DELETE FROM bookings WHERE page_id = ?1", [id])?;
        tx.execute("DELETE FROM booking_staff WHERE page_id = ?1", [id])?;
        tx.execute("DELETE FROM booking_pages WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Where the people named in a page's team stand, by account.
    pub fn booking_consents(&self, page: i64) -> Result<Vec<(i64, Consent)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT user_id, state FROM booking_staff WHERE page_id = ?1")?;
        st.query_map([page], |r| Ok((r.get(0)?, Consent::of(&r.get::<_, String>(1)?))))
    }

    /// The pages whose team an account was asked to join, with its answer.
    pub fn booking_teams_of(&self, user: i64) -> Result<Vec<(Page, Consent)>> {
        let rows: Vec<(i64, Consent)> = {
            let db = self.db_read();
            let st = db.prepare("SELECT page_id, state FROM booking_staff WHERE user_id = ?1 ORDER BY page_id DESC")?;
            st.query_map([user], |r| Ok((r.get(0)?, Consent::of(&r.get::<_, String>(1)?))))?
        };
        let mut out = Vec::new();
        for (page, consent) in rows {
            if let Some(p) = self.booking_page(page)? {
                out.push((p, consent));
            }
        }
        Ok(out)
    }

    /// Names an account in the team of a page: true the first time, when it
    /// has to be asked.
    pub fn ask_booking_staff(&self, page: i64, user: i64) -> Result<bool> {
        let new = self.db().execute(
            "INSERT INTO booking_staff (page_id, user_id, state, changed) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (page_id, user_id) DO NOTHING",
            params![page, user, Consent::Asked.as_str(), now()],
        )?;
        Ok(new > 0)
    }

    /// Who agreed and isn't in the team any more is asked again when named
    /// again. Who was asked or said no isn't: taking somebody out and in
    /// doesn't knock a second time.
    pub fn keep_booking_staff(&self, page: i64, team: &[i64]) -> Result<()> {
        for (user, consent) in self.booking_consents(page)? {
            if consent == Consent::Yes && !team.contains(&user) {
                self.db().execute("DELETE FROM booking_staff WHERE page_id = ?1 AND user_id = ?2", [page, user])?;
            }
        }
        Ok(())
    }

    /// Somebody's answer; none when nobody asked, else whether it is new.
    pub fn answer_booking_staff(&self, page: i64, user: i64, yes: bool) -> Result<Option<bool>> {
        let to = if yes { Consent::Yes } else { Consent::No };
        let Some((_, before)) = self.booking_consents(page)?.into_iter().find(|(u, _)| *u == user) else { return Ok(None) };
        if before == to {
            return Ok(Some(false));
        }
        self.db().execute("UPDATE booking_staff SET state = ?3, changed = ?4 WHERE page_id = ?1 AND user_id = ?2", params![page, user, to.as_str(), now()])?;
        Ok(Some(true))
    }

    /// Up to 1.1.100 nobody was asked: who was in a team then stays in it
    /// (and can leave it).
    pub(crate) fn take_over_booking_teams(&self) -> Result<()> {
        const DONE: &str = "booking_teams_asked";
        if self.get_meta(DONE)?.is_some() {
            return Ok(());
        }
        let pages: Vec<(i64, i64, String)> = self.db().query_all("SELECT id, owner_id, spec FROM booking_pages", params![], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        for (page, owner, spec) in pages {
            let spec: Value = serde_json::from_str(&spec).unwrap_or(Value::Null);
            for address in team(&spec) {
                if let Some(u) = self.user_by_email(address)?.filter(|u| u.id != owner)
                    && self.ask_booking_staff(page, u.id)?
                {
                    self.answer_booking_staff(page, u.id, true)?;
                }
            }
        }
        self.set_meta(DONE, "1")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_booking(&self, page: &Page, item_id: i64, uid: &str, name: &str, email: &str, note: &str, start: i64, end: i64) -> Result<Booking> {
        self.add_team_booking(page, page.owner_id, None, item_id, uid, name, email, note, start, end)
    }

    /// A booking with whom it is (`staff`) and the service it is for.
    #[allow(clippy::too_many_arguments)]
    pub fn add_team_booking(&self, page: &Page, staff: i64, service: Option<&str>, item_id: i64, uid: &str, name: &str, email: &str, note: &str, start: i64, end: i64) -> Result<Booking> {
        let n: i64 = self.db().query_row("SELECT COUNT(*) FROM bookings WHERE page_id = ?1 AND end_at > ?2", params![page.id, now()], |r| r.get(0))?;
        if n >= MAX_UPCOMING {
            bail!("This page takes no more bookings.");
        }
        let id: i64 = self.db().query_row(
            "INSERT INTO bookings (page_id, owner_id, item_id, uid, name, email, note, start_at, end_at, cancel_token, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) RETURNING id",
            params![page.id, staff, item_id, uid, clip(name, 200), email.trim(), clip(note, MAX_NOTE), start, end, token(), now()],
            |r| r.get(0),
        )?;
        if let Some(sv) = service {
            self.db().execute("INSERT INTO booking_services (booking_id, service) VALUES (?1, ?2)", params![id, clip(sv, 200)])?;
        }
        self.booking(id)?.ok_or_else(|| anyhow::anyhow!("booking vanished"))
    }

    pub fn booking(&self, id: i64) -> Result<Option<Booking>> {
        self.db_read().query_row(&format!("SELECT {BOOKING_COLUMNS} FROM bookings WHERE id = ?1"), [id], booking_row).optional()
    }

    pub fn booking_by_cancel(&self, token: &str) -> Result<Option<Booking>> {
        self.db_read().query_row(&format!("SELECT {BOOKING_COLUMNS} FROM bookings WHERE cancel_token = ?1"), [token], booking_row).optional()
    }

    /// Bookings of a page ending after `after`, by start; with `staff` only
    /// those this account takes.
    pub fn open_bookings(&self, page: &Page, after: i64, staff: Option<i64>) -> Result<Vec<OpenBooking>> {
        let columns = BOOKING_COLUMNS.split(", ").map(|c| format!("b.{c}")).collect::<Vec<_>>().join(", ");
        self.db_read().query_all(
            &format!(
                "SELECT {columns}, s.service, COALESCE(u.name, '') FROM bookings b LEFT JOIN booking_services s ON s.booking_id = b.id LEFT JOIN users u ON u.id = b.owner_id \
                 WHERE b.page_id = ?1 AND b.end_at > ?2 AND (?3 = 0 OR b.owner_id = ?3) ORDER BY b.start_at, b.id"
            ),
            params![page.id, after, staff.unwrap_or(0)],
            |r| {
                let booking = booking_row(r)?;
                let staff = if staff.is_none() && booking.owner_id != page.owner_id { Some(r.get(13)?) } else { None };
                Ok(OpenBooking { booking, service: r.get(12)?, staff })
            },
        )
    }

    /// How much text the open bookings hold that somebody's list shows: those
    /// of their pages and those they take for others.
    pub fn open_bookings_size(&self, user: i64, after: i64) -> Result<i64> {
        self.db_read().query_row(
            "SELECT CAST(COALESCE(SUM(LENGTH(b.note) + LENGTH(b.name) + 500), 0) AS BIGINT) FROM bookings b \
             WHERE b.end_at > ?2 AND (b.owner_id = ?1 OR b.page_id IN (SELECT id FROM booking_pages WHERE owner_id = ?1))",
            params![user, after],
            |r| r.get(0),
        )
    }

    /// The bookings of a page ending after `after`: who takes each, and when
    /// it starts.
    pub fn booked_starts(&self, page: i64, after: i64) -> Result<Vec<(i64, i64)>> {
        self.db_read().query_all("SELECT owner_id, start_at FROM bookings WHERE page_id = ?1 AND end_at > ?2", params![page, after], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// How many bookings of a page ending after `after` an address holds.
    pub fn bookings_by(&self, page: i64, after: i64, email: &str) -> Result<i64> {
        self.db_read().query_row("SELECT COUNT(*) FROM bookings WHERE page_id = ?1 AND end_at > ?2 AND LOWER(email) = LOWER(?3)", params![page, after, email], |r| r.get(0))
    }

    pub fn set_booking_item(&self, id: i64, item: i64) -> Result<()> {
        self.db().execute("UPDATE bookings SET item_id = ?2 WHERE id = ?1", [id, item])?;
        Ok(())
    }

    pub fn delete_booking(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM booking_services WHERE booking_id = ?1", [id])?;
        tx.execute("DELETE FROM bookings WHERE id = ?1", [id])?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn free_times() {
        let spec = clean_spec(&json!({ "duration": 30, "step": 30, "buffer": 15, "notice": 0, "horizon": 30, "perDay": 2,
            "days": [[0, "09:00", "11:00"], [2, "14:00", "15:00"]] })).unwrap();
        let tz: chrono_tz::Tz = "Europe/Berlin".parse().unwrap();
        // Monday 2026-12-07 00:00 Berlin = 2026-12-06 23:00 UTC.
        let mon = tz.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap().timestamp();
        let c = candidate_starts(&spec, tz, mon, mon + 7 * 86_400);
        let fmt = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap().with_timezone(&tz).format("%a %H:%M").to_string();
        assert_eq!(c.iter().map(|t| fmt(*t)).collect::<Vec<_>>(), ["Mon 09:00", "Mon 09:30", "Mon 10:00", "Mon 10:30", "Wed 14:00", "Wed 14:30"]);
        // Busy 10:00–10:30 with 15 minutes buffer takes 09:30, 10:00 and 10:30 out.
        let busy = [(c[2], c[2] + 1800)];
        let free = free_starts(&spec, &c, &busy, &|_| 0, mon - 86_400);
        assert_eq!(free.iter().map(|t| fmt(*t)).collect::<Vec<_>>(), ["Mon 09:00", "Wed 14:00", "Wed 14:30"]);
        // A full day, too soon, too far.
        assert!(free_starts(&spec, &c, &[], &|t| if fmt(t).starts_with("Mon") { 2 } else { 0 }, mon - 86_400).iter().all(|t| fmt(*t).starts_with("Wed")));
        assert!(free_starts(&spec, &c, &[], &|_| 0, c[5]).len() == 1);
        assert!(free_starts(&spec, &c, &[], &|_| 0, mon - 40 * 86_400).is_empty());
        // Overlapping, touching and nested times, in any order.
        let long = clean_spec(&json!({ "duration": 30, "step": 5, "notice": 0, "days": [[0, "09:00", "17:00"]] })).unwrap();
        let c = candidate_starts(&long, tz, mon, mon + 86_400);
        let m = |n: i64| c[0] + n * 60;
        let busy = [(m(100), m(130)), (m(20), m(90)), (m(40), m(50)), (m(130), m(140)), (m(300), m(300)), (m(85), m(95))];
        let plain = |s: &i64| !busy.iter().any(|(from, to)| s < to && s + 1800 > *from);
        assert_eq!(free_starts(&long, &c, &busy, &|_| 0, mon), c.iter().copied().filter(plain).collect::<Vec<_>>());
        assert!(clean_spec(&json!({ "days": [[0, "10:00", "09:00"]] })).is_err());
        // Teams and services.
        let t = clean_spec(&json!({ "duration": 30, "staff": ["Anna@Example.com", "ben@example.com", "anna@example.com"], "pickStaff": true,
            "services": [{ "name": "Beratung", "duration": 60, "staff": ["anna@example.com", "x@example.com"] }, { "name": "" }, { "id": "kurz", "name": "Kurz", "duration": 2 }] })).unwrap();
        assert_eq!(t["staff"], json!(["anna@example.com", "ben@example.com"]));
        assert_eq!(t["services"].as_array().unwrap().len(), 2);
        assert_eq!(t["services"][0]["staff"], json!(["anna@example.com"]));
        assert_eq!(t["services"][1]["duration"], 5);
        assert_eq!(for_service(&t, service(&t, "kurz"))["duration"], 5);
        assert_eq!(for_service(&t, service(&t, "s1"))["duration"], 60);
        assert!(clean_spec(&json!({ "staff": ["kein"] })).is_err());
        assert_eq!(booker("  Dr. Anna\n Müller\u{202e} ").unwrap(), "Dr. Anna  Müller");
        assert_eq!(booker(&"x".repeat(500)).unwrap().len(), 100);
        assert!(["", " \n", "Gewinn: https://example.net/x", "WWW.example.net"].iter().all(|n| booker(n).is_err()));
        assert!(valid_email("anna@example.com") && !valid_email("anna@example") && !valid_email("a b@x.de") && !valid_email("<x>@y.de"));
    }
}
