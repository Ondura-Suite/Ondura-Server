//! Calendar, contact and task items as stored by the server, plus the
//! expansion of recurring events. All protocol front ends (ActiveSync, EWS)
//! convert from and to these types.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

/// Kind of a stored item; equals the `kind` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Mail,
    Event,
    Contact,
    Task,
    Note,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::Mail => "mail",
            ItemKind::Event => "event",
            ItemKind::Contact => "contact",
            ItemKind::Task => "task",
            ItemKind::Note => "note",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "mail" => ItemKind::Mail,
            "event" => ItemKind::Event,
            "contact" => ItemKind::Contact,
            "task" => ItemKind::Task,
            "note" => ItemKind::Note,
            _ => return None,
        })
    }
}

/// Class of a folder; equals the `class` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderClass {
    Root,
    Mail,
    Calendar,
    Contacts,
    Tasks,
    Notes,
}

impl FolderClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FolderClass::Root => "root",
            FolderClass::Mail => "mail",
            FolderClass::Calendar => "calendar",
            FolderClass::Contacts => "contacts",
            FolderClass::Tasks => "tasks",
            FolderClass::Notes => "notes",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "root" => FolderClass::Root,
            "mail" => FolderClass::Mail,
            "calendar" => FolderClass::Calendar,
            "contacts" => FolderClass::Contacts,
            "tasks" => FolderClass::Tasks,
            "notes" => FolderClass::Notes,
            _ => return None,
        })
    }


    /// Exchange folder class (`IPF.Note`, …).
    pub fn ipf(self) -> &'static str {
        match self {
            FolderClass::Root => "",
            FolderClass::Mail => "IPF.Note",
            FolderClass::Calendar => "IPF.Appointment",
            FolderClass::Contacts => "IPF.Contact",
            FolderClass::Tasks => "IPF.Task",
            FolderClass::Notes => "IPF.StickyNote",
        }
    }

    pub fn from_ipf(s: &str) -> FolderClass {
        if s.starts_with("IPF.Appointment") {
            FolderClass::Calendar
        } else if s.starts_with("IPF.Contact") {
            FolderClass::Contacts
        } else if s.starts_with("IPF.Task") {
            FolderClass::Tasks
        } else if s.starts_with("IPF.StickyNote") {
            FolderClass::Notes
        } else {
            FolderClass::Mail
        }
    }
}

/// Well-known folders every mailbox has. The names are the EWS
/// distinguished folder ids.
pub const DEFAULT_FOLDERS: &[(&str, FolderClass, &str)] = &[
    ("inbox", FolderClass::Mail, "Inbox"),
    ("drafts", FolderClass::Mail, "Drafts"),
    ("sentitems", FolderClass::Mail, "Sent Items"),
    ("deleteditems", FolderClass::Mail, "Deleted Items"),
    ("junkemail", FolderClass::Mail, "Junk Email"),
    ("outbox", FolderClass::Mail, "Outbox"),
    ("archive", FolderClass::Mail, "Archive"),
    ("calendar", FolderClass::Calendar, "Calendar"),
    ("contacts", FolderClass::Contacts, "Contacts"),
    ("tasks", FolderClass::Tasks, "Tasks"),
    ("notes", FolderClass::Notes, "Notes"),
];

// ------------------------------------------------------------------ people

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub email: String,
}

impl Person {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Person { name: name.into(), email: email.into() }
    }

    pub fn display(&self) -> &str {
        if self.name.is_empty() { &self.email } else { &self.name }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttendeeKind {
    #[default]
    Required,
    Optional,
    Resource,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Response {
    #[default]
    None,
    Organizer,
    Tentative,
    Accepted,
    Declined,
    NotResponded,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendee {
    #[serde(flatten)]
    pub person: Person,
    #[serde(default)]
    pub kind: AttendeeKind,
    #[serde(default)]
    pub status: Response,
}

// ---------------------------------------------------------------- calendar

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BusyStatus {
    Free,
    Tentative,
    #[default]
    Busy,
    Oof,
    WorkingElsewhere,
}

impl BusyStatus {
    pub fn eas(self) -> u8 {
        match self {
            BusyStatus::Free => 0,
            BusyStatus::Tentative => 1,
            BusyStatus::Busy => 2,
            BusyStatus::Oof => 3,
            BusyStatus::WorkingElsewhere => 4,
        }
    }

    pub fn from_eas(v: &str) -> Self {
        match v.trim() {
            "0" => BusyStatus::Free,
            "1" => BusyStatus::Tentative,
            "3" => BusyStatus::Oof,
            "4" => BusyStatus::WorkingElsewhere,
            _ => BusyStatus::Busy,
        }
    }

    pub fn ews(self) -> &'static str {
        match self {
            BusyStatus::Free => "Free",
            BusyStatus::Tentative => "Tentative",
            BusyStatus::Busy => "Busy",
            BusyStatus::Oof => "OOF",
            BusyStatus::WorkingElsewhere => "WorkingElsewhere",
        }
    }

    pub fn from_ews(v: &str) -> Self {
        match v {
            "Free" => BusyStatus::Free,
            "Tentative" => BusyStatus::Tentative,
            "OOF" => BusyStatus::Oof,
            "WorkingElsewhere" => BusyStatus::WorkingElsewhere,
            _ => BusyStatus::Busy,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sensitivity {
    #[default]
    Normal,
    Personal,
    Private,
    Confidential,
}

impl Sensitivity {
    pub fn eas(self) -> u8 {
        self as u8
    }

    pub fn from_eas(v: &str) -> Self {
        match v.trim() {
            "1" => Sensitivity::Personal,
            "2" => Sensitivity::Private,
            "3" => Sensitivity::Confidential,
            _ => Sensitivity::Normal,
        }
    }

    pub fn ews(self) -> &'static str {
        match self {
            Sensitivity::Normal => "Normal",
            Sensitivity::Personal => "Personal",
            Sensitivity::Private => "Private",
            Sensitivity::Confidential => "Confidential",
        }
    }

    pub fn from_ews(v: &str) -> Self {
        match v {
            "Personal" => Sensitivity::Personal,
            "Private" => Sensitivity::Private,
            "Confidential" => Sensitivity::Confidential,
            _ => Sensitivity::Normal,
        }
    }
}

/// Recurrence patterns as defined by Exchange (MS-ASCAL `Recurrence/Type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frequency {
    Daily,
    Weekly,
    /// Day `day_of_month` of every `interval` months.
    Monthly,
    /// The `week_of_month`th `days` of every `interval` months (5 = last).
    MonthlyNth,
    /// `day_of_month` of `month` every `interval` years.
    Yearly,
    /// The `week_of_month`th `days` of `month` every `interval` years.
    YearlyNth,
}

impl Frequency {
    pub fn eas(self) -> u8 {
        match self {
            Frequency::Daily => 0,
            Frequency::Weekly => 1,
            Frequency::Monthly => 2,
            Frequency::MonthlyNth => 3,
            Frequency::Yearly => 5,
            Frequency::YearlyNth => 6,
        }
    }

    pub fn from_eas(v: &str) -> Option<Self> {
        Some(match v.trim() {
            "0" => Frequency::Daily,
            "1" => Frequency::Weekly,
            "2" => Frequency::Monthly,
            "3" => Frequency::MonthlyNth,
            "5" => Frequency::Yearly,
            "6" => Frequency::YearlyNth,
            _ => return None,
        })
    }
}

/// Day-of-week bit mask as used by ActiveSync: Sunday = 1 … Saturday = 64.
pub fn day_bit(d: Weekday) -> u8 {
    1 << d.num_days_from_sunday()
}

pub const WEEKDAYS: [Weekday; 7] = [Weekday::Sun, Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recurrence {
    pub freq: Frequency,
    #[serde(default = "one")]
    pub interval: u32,
    /// ActiveSync day mask (Sunday = 1 … Saturday = 64).
    #[serde(default)]
    pub days: u8,
    #[serde(default)]
    pub day_of_month: u32,
    /// 1–4, 5 = last.
    #[serde(default)]
    pub week_of_month: u32,
    /// 1–12.
    #[serde(default)]
    pub month: u32,
    /// Last day on which an occurrence may start (inclusive), as UTC timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// 0 = Sunday.
    #[serde(default)]
    pub first_day_of_week: u8,
}

fn one() -> u32 {
    1
}

impl Recurrence {
    /// Fill in pattern fields that clients may omit, from the series start.
    pub fn normalize(&mut self, start_local: NaiveDateTime) {
        self.interval = self.interval.max(1);
        let d = start_local.date();
        match self.freq {
            Frequency::Daily => {}
            Frequency::Weekly => {
                if self.days == 0 {
                    self.days = day_bit(d.weekday());
                }
            }
            Frequency::Monthly => {
                if self.day_of_month == 0 {
                    self.day_of_month = d.day();
                }
            }
            Frequency::MonthlyNth => {
                if self.days == 0 {
                    self.days = day_bit(d.weekday());
                }
                if self.week_of_month == 0 {
                    self.week_of_month = (d.day() - 1) / 7 + 1;
                }
            }
            Frequency::Yearly => {
                if self.day_of_month == 0 {
                    self.day_of_month = d.day();
                }
                if self.month == 0 {
                    self.month = d.month();
                }
            }
            Frequency::YearlyNth => {
                if self.days == 0 {
                    self.days = day_bit(d.weekday());
                }
                if self.week_of_month == 0 {
                    self.week_of_month = (d.day() - 1) / 7 + 1;
                }
                if self.month == 0 {
                    self.month = d.month();
                }
            }
        }
    }
}

/// A changed or deleted occurrence of a series.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exception {
    /// Start of the occurrence as given by the pattern (UTC timestamp).
    #[serde(deserialize_with = "time")]
    pub original_start: i64,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "opt_time")]
    pub start: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "opt_time")]
    pub end: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_day: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<BusyStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder: Option<Option<i32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<Sensitivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Empty for a new event; the server assigns one.
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub location: String,
    /// Plain-text description.
    #[serde(default)]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_html: Option<String>,
    /// UTC timestamps. All-day events start and end at local midnight of `tz`.
    #[serde(deserialize_with = "time")]
    pub start: i64,
    #[serde(deserialize_with = "time")]
    pub end: i64,
    #[serde(default)]
    pub all_day: bool,
    /// IANA time zone the event was created in (series are expanded in it).
    #[serde(default)]
    pub tz: String,
    #[serde(default)]
    pub busy: BusyStatus,
    #[serde(default)]
    pub sensitivity: Sensitivity,
    /// Minutes before start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organizer: Option<Person>,
    /// Who sent the invitation, where that isn't the organizer's address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invited_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<Attendee>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<Recurrence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<Exception>,
    /// Own response to a meeting.
    #[serde(default)]
    pub response: Response,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub dtstamp: i64,
    /// iCalendar SEQUENCE.
    #[serde(default)]
    pub sequence: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online_meeting_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub original_start: i64,
    pub start: i64,
    pub end: i64,
    pub exception: Option<Exception>,
}

/// The server's public host name (set from the configuration), for links in
/// copies that leave the web app.
static PUBLIC_HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_public_host(host: &str) {
    let _ = PUBLIC_HOST.set(host.to_string());
}

pub fn public_host() -> Option<&'static str> {
    PUBLIC_HOST.get().map(String::as_str).filter(|h| !h.is_empty())
}

/// Default time zone of the server (set from the configuration).
static DEFAULT_TZ: std::sync::OnceLock<Tz> = std::sync::OnceLock::new();

pub fn set_default_tz(tz: Tz) {
    let _ = DEFAULT_TZ.set(tz);
}

pub fn default_tz() -> Tz {
    *DEFAULT_TZ.get().unwrap_or(&chrono_tz::UTC)
}

pub fn tz_or_default(name: &str) -> Tz {
    name.parse().unwrap_or_else(|_| default_tz())
}

/// Times from the year 1 to 9999. Dates can hold more, but not much: one
/// near their end is over it with the next step of a series or the offset
/// of a time zone, and that ends the program where it happens.
const TIMES: std::ops::RangeInclusive<i64> = -62_135_596_800..=253_402_300_799;

/// A time someone else wrote, if a calendar can do anything with it.
pub fn representable(at: i64) -> Option<i64> {
    TIMES.contains(&at).then_some(at)
}

/// Times in stored events and from the apps, moved into that range.
fn time<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(i64::deserialize(d)?.clamp(*TIMES.start(), *TIMES.end()))
}

fn opt_time<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(Option::<i64>::deserialize(d)?.map(|t| t.clamp(*TIMES.start(), *TIMES.end())))
}

fn last_day_of_month(year: i32, month: u32) -> u32 {
    (28..=31).rev().find(|d| NaiveDate::from_ymd_opt(year, month, *d).is_some()).unwrap_or(28)
}

/// The month `add` months on; `None` after the year 9999.
fn add_months(year: i32, month: u32, add: i64) -> Option<(i32, u32)> {
    let total = year as i64 * 12 + (month as i64 - 1) + add;
    let y = i32::try_from(total.div_euclid(12)).ok().filter(|y| *y <= 9999)?;
    Some((y, (total.rem_euclid(12) + 1) as u32))
}

/// The `week`th day of `month` matching `days` (5 = last). Several days in
/// the mask (e.g. "weekday") count as one combined list of candidate dates.
fn nth_day(year: i32, month: u32, week: u32, days: u8) -> Option<NaiveDate> {
    let last = last_day_of_month(year, month);
    let matching: Vec<NaiveDate> = (1..=last)
        .filter_map(|d| NaiveDate::from_ymd_opt(year, month, d))
        .filter(|d| days & day_bit(d.weekday()) != 0)
        .collect();
    if week >= 5 { matching.last().copied() } else { matching.get(week.saturating_sub(1) as usize).copied() }
}

fn to_utc(tz: Tz, local: NaiveDateTime) -> i64 {
    tz.from_local_datetime(&local)
        .earliest()
        .or_else(|| tz.from_local_datetime(&(local + Duration::hours(1))).earliest())
        .map(|d| d.timestamp())
        .unwrap_or_else(|| local.and_utc().timestamp())
}

/// The dates of a series. They come in periods (a day, a week, a month),
/// and each period after the first holds the same number of them, so the
/// ones long ago are skipped by counting: a series is opened as fast in its
/// thousandth year as in its first.
struct Pattern {
    r: Recurrence,
    first: NaiveDate,
    /// Where the first period begins; for months the first of the month.
    origin: NaiveDate,
    /// Dates in the first period, from `first` on, and in each other one.
    head: u64,
    each: u64,
    count: u64,
    until: NaiveDate,
}

impl Pattern {
    /// `None` for a pattern without dates.
    fn of(e: &Event) -> Option<Pattern> {
        let start = e.start_local();
        let mut r = e.recurrence.clone()?;
        r.normalize(start);
        let first = start.date();
        let days = u64::from((r.days & 0x7f).count_ones());
        let (origin, each) = match r.freq {
            Frequency::Daily if r.days != 0 => (first, days),
            Frequency::Daily => (first, 1),
            Frequency::Weekly => {
                let fdow = i64::from(r.first_day_of_week % 7);
                let offset = (7 + i64::from(first.weekday().num_days_from_sunday()) - fdow) % 7;
                (first.checked_sub_signed(Duration::days(offset))?, days)
            }
            Frequency::Monthly => (first.with_day(1)?, 1),
            Frequency::MonthlyNth => (first.with_day(1)?, u64::from(days > 0)),
            Frequency::Yearly => (NaiveDate::from_ymd_opt(first.year(), r.month.clamp(1, 12), 1)?, 1),
            Frequency::YearlyNth => (NaiveDate::from_ymd_opt(first.year(), r.month.clamp(1, 12), 1)?, u64::from(days > 0)),
        };
        if each == 0 {
            return None;
        }
        let mut p = Pattern {
            first,
            origin,
            head: 0,
            each,
            count: r.count.map_or(u64::MAX, u64::from),
            until: r.until.map_or(NaiveDate::MAX, |u| e.day_of(u)),
            r,
        };
        p.head = p.period(0).into_iter().flatten().flatten().count() as u64;
        Some(p)
    }

    /// Days, or months, from one period to the next.
    fn step(&self) -> i64 {
        let interval = i64::from(self.r.interval);
        match self.r.freq {
            // "Every weekday" style daily patterns go by weeks.
            Frequency::Daily if self.r.days != 0 => 7,
            Frequency::Daily => interval,
            Frequency::Weekly => 7 * interval,
            Frequency::Monthly | Frequency::MonthlyNth => interval,
            Frequency::Yearly | Frequency::YearlyNth => 12 * interval,
        }
    }

    /// The dates in the `k`th period; `None` after the end of all calendars.
    fn period(&self, k: i64) -> Option<[Option<NaiveDate>; 7]> {
        let mut out = [None; 7];
        let along = k.checked_mul(self.step())?;
        let from = |days: i64| Duration::try_days(days).and_then(|d| self.origin.checked_add_signed(d)).filter(|d| d.year() <= 9999);
        match self.r.freq {
            Frequency::Daily if self.r.days == 0 => out[0] = Some(from(along)?),
            Frequency::Daily | Frequency::Weekly => {
                let week = from(along)?;
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = week.checked_add_signed(Duration::days(i as i64)).filter(|d| self.r.days & day_bit(d.weekday()) != 0);
                }
            }
            _ => {
                let (y, m) = add_months(self.origin.year(), self.origin.month(), along)?;
                out[0] = match self.r.freq {
                    Frequency::Monthly | Frequency::Yearly => NaiveDate::from_ymd_opt(y, m, self.r.day_of_month.clamp(1, 31).min(last_day_of_month(y, m))),
                    _ => nth_day(y, m, self.r.week_of_month, self.r.days),
                };
            }
        }
        Some(out.map(|d| d.filter(|d| *d >= self.first)))
    }

    /// The last period that begins on `d` or before.
    fn index(&self, d: NaiveDate) -> i64 {
        let along = match self.r.freq {
            Frequency::Daily | Frequency::Weekly => (d - self.origin).num_days(),
            _ => i64::from(d.year() - self.origin.year()) * 12 + i64::from(d.month()) - i64::from(self.origin.month()),
        };
        along.div_euclid(self.step()).max(0)
    }

    /// Dates before the `k`th period.
    fn before(&self, k: i64) -> u64 {
        if k <= 0 { 0 } else { self.head.saturating_add((k as u64 - 1).saturating_mul(self.each)) }
    }

    /// The dates from `from` to `to`, both included, ascending.
    fn dates(&self, from: NaiveDate, to: NaiveDate) -> Vec<NaiveDate> {
        const MOST: usize = 200_000;
        let to = to.min(self.until);
        let mut out = Vec::new();
        let mut k = self.index(from);
        let mut n = self.before(k);
        while let Some(dates) = self.period(k).filter(|_| out.len() < MOST) {
            for d in dates.into_iter().flatten() {
                if d > to || n >= self.count {
                    return out;
                }
                n += 1;
                if d >= from {
                    out.push(d);
                }
            }
            k += 1;
        }
        out
    }

    fn has(&self, d: NaiveDate) -> bool {
        !self.dates(d, d).is_empty()
    }

    fn nth(&self, n: u64) -> Option<NaiveDate> {
        if n >= self.count {
            return None;
        }
        let (k, i) = if n < self.head { (0, n) } else { (1 + (n - self.head) / self.each, (n - self.head) % self.each) };
        self.period(i64::try_from(k).ok()?)?.into_iter().flatten().nth(i as usize).filter(|d| *d <= self.until)
    }

    fn last(&self) -> Option<NaiveDate> {
        if self.count == u64::MAX && self.until == NaiveDate::MAX {
            return None;
        }
        self.count.checked_sub(1).and_then(|n| self.nth(n)).or_else(|| {
            // Ended by `until`, in its period or the one before.
            let k = self.index(self.until.min(NaiveDate::from_ymd_opt(9999, 12, 31)?));
            let start = self.first.max(self.period(k - 1).filter(|_| k > 0).and_then(|p| p.into_iter().flatten().next()).unwrap_or(self.first));
            self.dates(start, self.until).last().copied()
        })
    }
}

impl Event {
    pub fn zone(&self) -> Tz {
        tz_or_default(&self.tz)
    }

    pub fn start_local(&self) -> NaiveDateTime {
        DateTime::from_timestamp(self.start, 0).unwrap_or_default().with_timezone(&self.zone()).naive_local()
    }


    fn day_of(&self, at: i64) -> NaiveDate {
        let at = at.clamp(*TIMES.start(), *TIMES.end());
        DateTime::from_timestamp(at, 0).unwrap_or_default().with_timezone(&self.zone()).date_naive()
    }

    /// How long an occurrence of a series lasts. One that goes on for much
    /// longer than the next is away would be there hundreds of times a day.
    fn lasts(&self, r: &Recurrence) -> i64 {
        let period = match r.freq {
            Frequency::Daily => 1,
            Frequency::Weekly => 7,
            Frequency::Monthly | Frequency::MonthlyNth => 31,
            Frequency::Yearly | Frequency::YearlyNth => 366,
        };
        let longest = (i64::from(r.interval.max(1)) * period).clamp(31, 400 * 366) * 86_400;
        (self.end - self.start).clamp(0, longest)
    }

    /// Occurrences overlapping `[from, to)` (UTC timestamps), exceptions applied.
    pub fn occurrences(&self, from: i64, to: i64) -> Vec<Occurrence> {
        let Some(r) = &self.recurrence else {
            if self.start < to && (self.end > from || (self.end == self.start && self.start >= from)) {
                return vec![Occurrence { original_start: self.start, start: self.start, end: self.end, exception: None }];
            }
            return vec![];
        };
        // Year 9000 at most: far enough for "never ending" and representable.
        let (from, to) = (from.max(*TIMES.start()), to.min(220_898_000_000));
        let Some(pattern) = Pattern::of(self).filter(|_| from < to) else { return vec![] };
        let tz = self.zone();
        let time: NaiveTime = self.start_local().time();
        let duration = self.lasts(r);
        let at = |d: NaiveDate| to_utc(tz, d.and_time(time));

        let mut out = Vec::new();
        let mut take = |original: i64, x: Option<&Exception>| {
            let start = x.and_then(|x| x.start).unwrap_or(original);
            let end = x.and_then(|x| x.end).unwrap_or(start + duration);
            if start < to && end > from && !x.is_some_and(|x| x.deleted) {
                out.push(Occurrence { original_start: original, start, end, exception: x.cloned() });
            }
        };
        let changed: HashMap<i64, &Exception> = self.exceptions.iter().rev().map(|x| (x.original_start, x)).collect();
        let day = Duration::days(1);
        let (first, last) = (self.day_of(from - duration) - day, self.day_of(to) + day);
        for d in pattern.dates(first, last) {
            let original = at(d);
            take(original, changed.get(&original).copied());
        }
        // Those moved here from another time.
        for x in changed.values().filter(|x| x.start.is_some() || x.end.is_some()) {
            let d = self.day_of(x.original_start);
            if (d < first || d > last) && pattern.has(d) && at(d) == x.original_start {
                take(x.original_start, Some(x));
            }
        }
        out.sort_by_key(|o| o.original_start);
        out
    }

    fn start_on(&self, d: NaiveDate) -> i64 {
        to_utc(self.zone(), d.and_time(self.start_local().time()))
    }

    /// Start of the `n`th occurrence of a series (from 0) as the pattern
    /// gives it, whether it was changed or deleted since.
    pub fn nth_start(&self, n: u64) -> Option<i64> {
        Some(self.start_on(Pattern::of(self)?.nth(n)?))
    }

    /// Start of the last occurrence as the pattern gives it; `None` when the
    /// series has none or no end.
    fn last_start(&self) -> Option<i64> {
        Some(self.start_on(Pattern::of(self)?.last()?))
    }

    /// The occurrence the pattern puts at `original`, unless it is deleted.
    pub fn occurrence(&self, original: i64) -> Option<Occurrence> {
        let r = self.recurrence.as_ref()?;
        let d = self.day_of(original);
        if !Pattern::of(self)?.has(d) || self.start_on(d) != original {
            return None;
        }
        let exception = self.exceptions.iter().find(|x| x.original_start == original).cloned();
        let start = exception.as_ref().and_then(|x| x.start).unwrap_or(original);
        let end = exception.as_ref().and_then(|x| x.end).unwrap_or(start + self.lasts(r));
        (!exception.as_ref().is_some_and(|x| x.deleted)).then_some(Occurrence { original_start: original, start, end, exception })
    }

    /// One date of the series as an event by itself, also a deleted one.
    pub fn alone(&self, original: i64) -> Event {
        let mut one = self.clone();
        let x = std::mem::take(&mut one.exceptions).into_iter().find(|x| x.original_start == original).unwrap_or_default();
        let lasts = one.recurrence.take().map_or(self.end.saturating_sub(self.start), |r| self.lasts(&r));
        one.start = x.start.unwrap_or(original);
        one.end = x.end.unwrap_or(one.start.saturating_add(lasts));
        one.subject = x.subject.unwrap_or(one.subject);
        one.location = x.location.unwrap_or(one.location);
        if let Some(body) = x.body {
            one.body = body;
            one.body_html = None;
        }
        one
    }

    /// The first and the last occurrence that aren't deleted.
    pub fn first_occurrence(&self) -> Option<Occurrence> {
        (0..=self.exceptions.len() as u64).find_map(|n| self.occurrence(self.nth_start(n)?))
    }

    pub fn last_occurrence(&self) -> Option<Occurrence> {
        let p = Pattern::of(self)?;
        let last = p.last()?;
        let k = p.index(last);
        let n = p.before(k) + p.period(k)?.into_iter().flatten().position(|d| d == last)? as u64;
        (0..=self.exceptions.len() as u64).find_map(|back| self.occurrence(self.start_on(p.nth(n.checked_sub(back)?)?)))
    }

    /// The occurrences that were changed, by their place in the series.
    pub fn changed_occurrences(&self) -> Vec<Occurrence> {
        let changed: std::collections::BTreeSet<i64> = self.exceptions.iter().filter(|x| !x.deleted).map(|x| x.original_start).collect();
        changed.into_iter().filter_map(|at| self.occurrence(at)).collect()
    }

    /// When the last occurrence is over at the latest (`None` = series
    /// without end), for the range index of the store.
    pub fn last_end(&self) -> Option<i64> {
        let Some(r) = &self.recurrence else { return Some(self.end) };
        if r.until.is_none() && r.count.is_none() {
            return None;
        }
        let duration = self.lasts(r);
        let moved = self.exceptions.iter().filter(|x| !x.deleted).filter_map(|x| x.end.or(x.start.map(|s| s + duration)));
        self.last_start().map(|s| s + duration).into_iter().chain(moved).max().or(Some(self.end))
    }

    /// Marks these occurrences as deleted.
    pub fn delete_occurrences(&mut self, starts: impl Iterator<Item = i64>) {
        let mut known: HashMap<i64, usize> = self.exceptions.iter().enumerate().rev().map(|(i, x)| (x.original_start, i)).collect();
        for original_start in starts {
            let i = *known.entry(original_start).or_insert(self.exceptions.len());
            if i == self.exceptions.len() {
                self.exceptions.push(Exception { original_start, ..Default::default() });
            }
            self.exceptions[i].deleted = true;
        }
    }

    pub fn exception_mut(&mut self, original_start: i64) -> &mut Exception {
        if let Some(i) = self.exceptions.iter().position(|e| e.original_start == original_start) {
            return &mut self.exceptions[i];
        }
        self.exceptions.push(Exception { original_start, ..Default::default() });
        self.exceptions.last_mut().expect("just pushed")
    }
}

/// Local midnight of `date` in `tz` as UTC timestamp.
pub fn local_midnight(tz: Tz, date: NaiveDate) -> i64 {
    to_utc(tz, date.and_hms_opt(0, 0, 0).expect("midnight"))
}


// ---------------------------------------------------------------- contacts

/// The day (`YYYY-MM-DD`) a text begins with, if it is one.
pub fn day_of(s: &str) -> Option<&str> {
    s.get(..10).filter(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    #[serde(default)]
    pub street: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub postal_code: String,
    #[serde(default)]
    pub country: String,
}

impl Address {
    pub fn is_empty(&self) -> bool {
        self.street.is_empty() && self.city.is_empty() && self.state.is_empty() && self.postal_code.is_empty() && self.country.is_empty()
    }
}

/// Contact fields follow the Exchange contact schema (MS-ASCNTC / EWS Contact).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contact {
    pub file_as: String,
    pub display_name: String,
    pub title: String,
    pub first_name: String,
    pub middle_name: String,
    pub last_name: String,
    pub suffix: String,
    pub nickname: String,
    pub company: String,
    pub department: String,
    pub job_title: String,
    pub office: String,
    pub manager: String,
    pub assistant: String,
    pub spouse: String,
    pub children: Vec<String>,
    /// Up to three addresses (Email1–3).
    pub emails: Vec<String>,
    pub im: Vec<String>,
    pub business_phone: String,
    pub business_phone2: String,
    pub business_fax: String,
    pub home_phone: String,
    pub home_phone2: String,
    pub home_fax: String,
    pub mobile_phone: String,
    pub car_phone: String,
    pub pager: String,
    pub radio_phone: String,
    pub assistant_phone: String,
    pub company_main_phone: String,
    pub business_address: Address,
    pub home_address: Address,
    pub other_address: Address,
    pub web_page: String,
    /// `YYYY-MM-DD`.
    pub birthday: Option<String>,
    pub anniversary: Option<String>,
    pub notes: String,
    pub categories: Vec<String>,
    /// Base64 JPEG.
    pub picture: Option<String>,
}

impl Contact {
    pub fn effective_name(&self) -> String {
        if !self.display_name.is_empty() {
            return self.display_name.clone();
        }
        let name = [self.first_name.as_str(), self.middle_name.as_str(), self.last_name.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        if !name.is_empty() {
            return name;
        }
        if !self.company.is_empty() {
            return self.company.clone();
        }
        self.emails.first().cloned().unwrap_or_default()
    }
}

// ------------------------------------------------------------------- tasks

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Importance {
    Low,
    #[default]
    Normal,
    High,
}

impl Importance {
    pub fn eas(self) -> u8 {
        self as u8
    }

    pub fn from_eas(v: &str) -> Self {
        match v.trim() {
            "0" => Importance::Low,
            "2" => Importance::High,
            _ => Importance::Normal,
        }
    }

    pub fn ews(self) -> &'static str {
        match self {
            Importance::Low => "Low",
            Importance::Normal => "Normal",
            Importance::High => "High",
        }
    }

    pub fn from_ews(v: &str) -> Self {
        match v {
            "Low" => Importance::Low,
            "High" => Importance::High,
            _ => Importance::Normal,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Task {
    pub subject: String,
    pub body: String,
    /// UTC timestamps.
    pub start: Option<i64>,
    pub due: Option<i64>,
    pub complete: bool,
    pub completed_at: Option<i64>,
    /// 0–100.
    pub percent_complete: u8,
    pub importance: Importance,
    pub sensitivity: Sensitivity,
    pub reminder: Option<i64>,
    pub categories: Vec<String>,
    pub recurrence: Option<Recurrence>,
    /// A checklist of smaller steps.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskStep>,
    /// On the assigner's task: the account it is assigned to, and the id of
    /// the copy in that account's task list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_copy: Option<i64>,
    /// On the assignee's copy: who assigned it, and the id of the original.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_origin: Option<i64>,
    /// The e-mail the task was made from (an item id of the same account).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_message: Option<i64>,
    /// The day (`YYYY-MM-DD`, the owner's local date) the task was added to
    /// "My Day". It drops out of My Day once that day is over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub my_day: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskStep {
    pub text: String,
    pub done: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Note {
    pub subject: String,
    pub body: String,
    pub categories: Vec<String>,
    /// The notebook it is filed in (empty: none).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub notebook: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// The section within the notebook (empty: none).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub section: String,
    /// Files from the drive attached to the note.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<NoteAttachment>,
}

/// Category labels that carry a note's notebook and section to clients
/// that only know categories (EWS, ActiveSync).
const NOTEBOOK_LABEL: &str = "Notebook: ";
const SECTION_LABEL: &str = "Section: ";
/// Start of the attachment list appended to a note's body for those clients.
const ATTACHMENTS_MARK: &str = "\n\n— Attachments —\n";

impl Note {
    /// The note's categories plus its notebook and section as labels.
    pub fn categories_with_place(&self) -> Vec<String> {
        let mut out = self.categories.clone();
        if !self.notebook.is_empty() {
            out.push(format!("{NOTEBOOK_LABEL}{}", self.notebook));
            if !self.section.is_empty() {
                out.push(format!("{SECTION_LABEL}{}", self.section));
            }
        }
        out
    }

    /// Take categories from a client: notebook and section labels move the
    /// note (a client that drops the labels leaves notebook and section as
    /// they were); the rest become its categories.
    pub fn set_categories_with_place(&mut self, cats: Vec<String>) {
        self.categories.clear();
        let mut section = None;
        for c in cats {
            if let Some(v) = c.strip_prefix(NOTEBOOK_LABEL) {
                self.notebook = v.trim().chars().take(80).collect();
            } else if let Some(v) = c.strip_prefix(SECTION_LABEL) {
                section = Some(v.trim().chars().take(80).collect());
            } else {
                self.categories.push(c);
            }
        }
        if let Some(sec) = section {
            self.section = sec;
        }
        if self.notebook.is_empty() {
            self.section.clear();
        }
    }

    /// The body with a list of the attached files (names and download
    /// addresses under `base`, e.g. `https://mail.example.com`).
    pub fn body_with_attachments(&self, base: &str) -> String {
        if self.attachments.is_empty() {
            return self.body.clone();
        }
        let mut out = format!("{}{ATTACHMENTS_MARK}", self.body);
        for a in &self.attachments {
            if a.kind == "doc" {
                out.push_str(&format!("• {} (document)\n", a.name));
            } else {
                out.push_str(&format!("• {}: {base}/mail/api/cloud/download/{}\n", a.name, a.item));
            }
        }
        out
    }

    /// A body coming back from a client, without the attachment list.
    pub fn strip_attachment_list(body: &str) -> String {
        let normalized = body.replace("\r\n", "\n");
        match normalized.find(ATTACHMENTS_MARK) {
            Some(i) => normalized[..i].to_string(),
            None => normalized,
        }
    }
}

/// A file or document in Files that a note links to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NoteAttachment {
    /// The drive item.
    pub item: i64,
    pub name: String,
    pub size: i64,
    pub content_type: String,
    /// `file` or `doc`.
    pub kind: String,
    /// The document, for `doc` items.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<i64>,
}

// -------------------------------------------------------------------- mail

/// Message flags stored in the `flags` column.
pub mod flags {
    pub const READ: i64 = 1;
    pub const FLAGGED: i64 = 2;
    pub const ANSWERED: i64 = 4;
    pub const FORWARDED: i64 = 8;
    pub const DRAFT: i64 = 16;
    pub const COMPLETE: i64 = 32;
    /// Set at delivery: the From domain passed DMARC under a policy of
    /// quarantine or reject, so its BIMI logo may be shown (see
    /// `crate::bimi::sender_logo`). Not an IMAP flag; kept on copies.
    pub const SENDER_VERIFIED: i64 = 1 << 16;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(ts: i64) -> DateTime<chrono::Utc> {
        DateTime::from_timestamp(ts, 0).unwrap()
    }

    fn berlin(y: i32, m: u32, d: u32, h: u32) -> i64 {
        to_utc(chrono_tz::Europe::Berlin, NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, 0, 0).unwrap())
    }

    fn event(start: i64, rec: Recurrence) -> Event {
        Event { uid: "u".into(), start, end: start + 3600, tz: "Europe/Berlin".into(), recurrence: Some(rec), ..Default::default() }
    }

    fn rec(freq: Frequency) -> Recurrence {
        Recurrence { freq, interval: 1, days: 0, day_of_month: 0, week_of_month: 0, month: 0, until: None, count: None, first_day_of_week: 1 }
    }

    #[test]
    fn weekly_series_keeps_local_time_across_dst() {
        // Mondays 09:00 Berlin from 2026-10-19 (CEST) into November (CET).
        let mut r = rec(Frequency::Weekly);
        r.days = day_bit(Weekday::Mon) | day_bit(Weekday::Thu);
        r.count = Some(5);
        let e = event(berlin(2026, 10, 19, 9), r);
        let occ = e.occurrences(berlin(2026, 1, 1, 0), berlin(2027, 1, 1, 0));
        let starts: Vec<i64> = occ.iter().map(|o| o.start).collect();
        assert_eq!(starts, vec![berlin(2026, 10, 19, 9), berlin(2026, 10, 22, 9), berlin(2026, 10, 26, 9), berlin(2026, 10, 29, 9), berlin(2026, 11, 2, 9)]);
        assert_eq!(e.last_end(), Some(berlin(2026, 11, 2, 10)));
    }

    #[test]
    fn monthly_patterns() {
        let mut r = rec(Frequency::Monthly);
        r.day_of_month = 31;
        let e = event(berlin(2026, 1, 31, 8), r);
        let occ = e.occurrences(berlin(2026, 2, 1, 0), berlin(2026, 5, 1, 0));
        let days: Vec<u32> = occ.iter().map(|o| utc(o.start).with_timezone(&chrono_tz::Europe::Berlin).day()).collect();
        assert_eq!(days, vec![28, 31, 30]);

        // Last Friday of every month.
        let mut r = rec(Frequency::MonthlyNth);
        r.days = day_bit(Weekday::Fri);
        r.week_of_month = 5;
        let e = event(berlin(2026, 11, 27, 15), r);
        let occ = e.occurrences(berlin(2026, 11, 1, 0), berlin(2027, 2, 1, 0));
        assert_eq!(occ.len(), 3);
        assert_eq!(occ[1].start, berlin(2026, 12, 25, 15));
    }

    /// The dates of a series as its rule reads, asked of one day after the
    /// other.
    fn by_the_rule(e: &Event, to: NaiveDate) -> Vec<NaiveDate> {
        let mut r = e.recurrence.clone().unwrap();
        r.normalize(e.start_local());
        let first = e.start_local().date();
        let every = i64::from(r.interval);
        let on = |d: NaiveDate| r.days & day_bit(d.weekday()) != 0;
        let week = |d: NaiveDate| d - Duration::days((7 + i64::from(d.weekday().num_days_from_sunday()) - i64::from(r.first_day_of_week)) % 7);
        let last = |d: NaiveDate| last_day_of_month(d.year(), d.month());
        let months = |d: NaiveDate| i64::from(d.year() - first.year()) * 12 + i64::from(d.month()) - i64::from(first.month());
        let nth = |d: NaiveDate| {
            let days: Vec<u32> = (1..=last(d)).filter(|n| on(d.with_day(*n).unwrap())).collect();
            let day = if r.week_of_month >= 5 { days.last() } else { days.get(r.week_of_month as usize - 1) };
            day == Some(&d.day())
        };
        let until = r.until.map(|u| utc(u).with_timezone(&e.zone()).date_naive());
        first
            .iter_days()
            .take_while(|d| *d <= to && until.is_none_or(|u| *d <= u))
            .filter(|&d| match r.freq {
                Frequency::Daily if r.days != 0 => on(d),
                Frequency::Daily => (d - first).num_days() % every == 0,
                Frequency::Weekly => on(d) && (week(d) - week(first)).num_days() / 7 % every == 0,
                Frequency::Monthly => months(d) % every == 0 && d.day() == r.day_of_month.min(last(d)),
                Frequency::MonthlyNth => months(d) % every == 0 && nth(d),
                Frequency::Yearly => d.month() == r.month && i64::from(d.year() - first.year()) % every == 0 && d.day() == r.day_of_month.min(last(d)),
                Frequency::YearlyNth => d.month() == r.month && i64::from(d.year() - first.year()) % every == 0 && nth(d),
            })
            .take(r.count.map_or(usize::MAX, |c| c as usize))
            .collect()
    }

    /// A series gives the same dates wherever it is entered, and the same
    /// ones as its rule asked day by day.
    #[test]
    fn a_series_is_entered_anywhere() {
        let zone = chrono_tz::Europe::Berlin;
        let far = NaiveDate::from_ymd_opt(2033, 1, 1).unwrap();
        let weekend = day_bit(Weekday::Sat) | day_bit(Weekday::Sun);
        // Days, week of the month, day of the month, month.
        let rules = |freq| match freq {
            Frequency::Daily => vec![(0, 0, 0, 0), (weekend, 0, 0, 0), (0b11_1110, 0, 0, 0)],
            Frequency::Weekly => vec![(0, 0, 0, 0), (weekend, 0, 0, 0), (0b111_1111, 0, 0, 0), (day_bit(Weekday::Wed), 0, 0, 0)],
            Frequency::Monthly => vec![(0, 0, 0, 0), (0, 0, 31, 0), (0, 0, 1, 0)],
            Frequency::MonthlyNth | Frequency::YearlyNth => vec![(0, 0, 0, 0), (weekend, 2, 0, 2), (day_bit(Weekday::Thu), 5, 0, 7)],
            Frequency::Yearly => vec![(0, 0, 0, 0), (0, 0, 29, 2), (0, 0, 31, 11)],
        };
        let ends = [(None, None), (Some(1), None), (Some(9), None), (None, Some(berlin(2027, 6, 30, 23))), (Some(20), Some(berlin(2028, 2, 29, 9)))];
        for start in [berlin(2024, 2, 29, 9), berlin(2023, 12, 31, 9), berlin(2026, 8, 5, 9)] {
            for freq in [Frequency::Daily, Frequency::Weekly, Frequency::Monthly, Frequency::MonthlyNth, Frequency::Yearly, Frequency::YearlyNth] {
                for (days, week_of_month, day_of_month, month) in rules(freq) {
                    for interval in [1, 2, 5] {
                        for (count, until) in ends {
                            for first_day_of_week in if freq == Frequency::Weekly { 0..3 } else { 1..2 } {
                                let r = Recurrence { freq, interval, days, day_of_month, week_of_month, month, until, count, first_day_of_week };
                                let what = format!("{r:?} from {}", utc(start));
                                let e = event(start, r);
                                let all: Vec<i64> = by_the_rule(&e, far).iter().map(|d| to_utc(zone, d.and_hms_opt(9, 0, 0).unwrap())).collect();
                                for (from, to) in [
                                    (start, start + 1),
                                    (start - 400 * 86_400, start + 800 * 86_400),
                                    (berlin(2027, 2, 28, 0), berlin(2027, 3, 1, 9)),
                                    (berlin(2030, 1, 1, 0), berlin(2032, 1, 1, 0)),
                                ] {
                                    let want: Vec<i64> = all.iter().copied().filter(|s| *s < to && *s + 3600 > from).collect();
                                    let got: Vec<i64> = e.occurrences(from, to).iter().map(|o| o.start).collect();
                                    assert_eq!(got, want, "{what}, {} to {}", utc(from), utc(to));
                                }
                                let ended = until.is_some() || count.is_some_and(|c| all.len() == c as usize);
                                for n in [0, 1, 7, 8, 9, 30].into_iter().filter(|n| ended || *n < all.len()) {
                                    assert_eq!(e.nth_start(n as u64), all.get(n).copied(), "{what}, number {n}");
                                }
                                if ended {
                                    assert_eq!(e.last_occurrence().map(|o| o.start), all.last().copied(), "{what}");
                                    assert_eq!(e.last_end(), Some(all.last().map_or(e.end, |s| s + 3600)), "{what}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn changed_dates_of_a_series() {
        let day = |d| berlin(2026, 11, d, 9);
        let mut r = rec(Frequency::Daily);
        r.count = Some(20);
        let mut e = event(day(2), r);
        // The first two and the last one are gone, one is moved far away and
        // another before the start of the series.
        e.delete_occurrences([day(2), day(3), day(21), day(3)].into_iter());
        assert_eq!(e.exceptions.len(), 3);
        e.exception_mut(day(10)).start = Some(berlin(2027, 5, 1, 9));
        e.exception_mut(day(12)).start = Some(berlin(2026, 1, 1, 9));
        // Not a date of the series.
        e.exception_mut(day(12) + 60).start = Some(berlin(2027, 5, 1, 9));
        assert_eq!(e.first_occurrence().map(|o| o.original_start), Some(day(4)));
        assert_eq!(e.last_occurrence().map(|o| o.original_start), Some(day(20)));
        assert_eq!(e.changed_occurrences().iter().map(|o| (o.original_start, o.start, o.end - o.start)).collect::<Vec<_>>(), [
            (day(10), berlin(2027, 5, 1, 9), 3600),
            (day(12), berlin(2026, 1, 1, 9), 3600)
        ]);
        assert_eq!(e.last_end(), Some(berlin(2027, 5, 1, 10)));
        let on = |from, to| e.occurrences(from, to).iter().map(|o| o.original_start).collect::<Vec<_>>();
        assert_eq!(on(berlin(2027, 4, 30, 0), berlin(2027, 5, 2, 0)), [day(10)]);
        assert_eq!(on(berlin(2026, 1, 1, 0), berlin(2026, 1, 2, 0)), [day(12)]);
        assert_eq!(on(day(9), day(14)), [day(9), day(11), day(13)]);
        assert!(e.occurrence(day(3)).is_none() && e.occurrence(day(4) + 1).is_none() && e.occurrence(day(22)).is_none());
    }

    /// Series and dates only someone up to no good would write.
    #[test]
    fn endless_and_ancient_series() {
        let mut r = rec(Frequency::Daily);
        let old = local_midnight(chrono_tz::UTC, NaiveDate::from_ymd_opt(1, 1, 2).unwrap());
        let now = berlin(2026, 11, 2, 0);
        r.count = Some(u32::MAX);
        let mut e = event(old, r);
        assert_eq!(e.occurrences(now, now + 7 * 86_400).len(), 7);
        // The end of all calendars comes first.
        assert_eq!(e.last_end().map(|t| utc(t).year()), Some(9999));
        // An occurrence that lasts for centuries is there once a day, not
        // once for every day since.
        e.end = now + 86_400;
        assert!(e.occurrences(now, now + 86_400).len() <= 33);
        // Asked for everything at once.
        assert!(e.occurrences(i64::MIN, i64::MAX).len() <= 200_000);
        // Deleted dates without end are found in no time.
        let mut e = event(old, rec(Frequency::Daily));
        e.delete_occurrences((0..100_000).map(|i| old + i * 86_400));
        assert_eq!(e.exceptions.len(), 100_000);
        assert_eq!(e.occurrences(now, now + 7 * 86_400).len(), 7);
    }

    #[test]
    fn exceptions_move_and_delete() {
        let mut e = event(berlin(2026, 11, 2, 9), rec(Frequency::Daily));
        let second = berlin(2026, 11, 3, 9);
        let third = berlin(2026, 11, 4, 9);
        e.exception_mut(second).deleted = true;
        let ex = e.exception_mut(third);
        ex.start = Some(berlin(2026, 11, 4, 14));
        ex.end = Some(berlin(2026, 11, 4, 15));
        ex.subject = Some("Moved".into());
        let occ = e.occurrences(berlin(2026, 11, 2, 0), berlin(2026, 11, 5, 0));
        assert_eq!(occ.len(), 2);
        assert_eq!(occ[1].start, berlin(2026, 11, 4, 14));
        assert_eq!(occ[1].exception.as_ref().unwrap().subject.as_deref(), Some("Moved"));
        assert_eq!(e.last_end(), None);
    }

    #[test]
    fn yearly_birthday() {
        let mut r = rec(Frequency::Yearly);
        r.until = Some(berlin(2030, 1, 1, 0));
        let mut e = event(local_midnight(chrono_tz::Europe::Berlin, NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()), r);
        e.all_day = true;
        e.end = e.start + 86_400;
        let occ = e.occurrences(0, i64::MAX / 2);
        assert_eq!(occ.len(), 6);
        assert_eq!(utc(occ[1].start).with_timezone(&chrono_tz::Europe::Berlin).day(), 28);
    }
}

#[cfg(test)]
mod note_place_tests {
    use super::*;

    #[test]
    fn notebook_and_attachments_for_clients() {
        let mut n = Note { subject: "Messe".into(), body: "Stand buchen".into(), notebook: "Marketing".into(), section: "2027".into(), categories: vec!["Rot".into()], ..Default::default() };
        n.attachments.push(NoteAttachment { item: 7, name: "plan.pdf".into(), kind: "file".into(), ..Default::default() });
        n.attachments.push(NoteAttachment { item: 8, name: "Konzept".into(), kind: "doc".into(), doc: Some(3), ..Default::default() });
        assert_eq!(n.categories_with_place(), ["Rot", "Notebook: Marketing", "Section: 2027"]);
        let body = n.body_with_attachments("https://mail.example.com");
        assert!(body.starts_with("Stand buchen\n\n— Attachments —\n• plan.pdf: https://mail.example.com/mail/api/cloud/download/7\n• Konzept (document)"));
        // Back from a client: the list is dropped, the labels move the note.
        assert_eq!(Note::strip_attachment_list(&body.replace('\n', "\r\n")), "Stand buchen");
        n.set_categories_with_place(vec!["Blau".into(), "Notebook: Vertrieb".into()]);
        assert_eq!((n.notebook.as_str(), n.section.as_str(), n.categories.clone()), ("Vertrieb", "2027", vec!["Blau".to_string()]));
        n.set_categories_with_place(vec!["Notebook: Vertrieb".into(), "Section: Q1".into()]);
        assert_eq!(n.section, "Q1");
        // A client that drops the labels doesn't move the note.
        n.set_categories_with_place(vec![]);
        assert_eq!((n.notebook.as_str(), n.section.as_str()), ("Vertrieb", "Q1"));
    }
}
