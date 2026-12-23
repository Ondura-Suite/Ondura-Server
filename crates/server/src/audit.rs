//! The audit log: who did what and when — Admin Center changes, sign-ins
//! (including failed ones), two-step and app-password changes, sharing, and
//! work in mailboxes opened with full access. Entries are kept for the
//! retention set in the Admin Center (a year by default).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Serialize;

use crate::app::Shared;
use crate::auth::LoginError;
use crate::db::{like_literal, params};
use crate::store::{now, Store, User};
use crate::totp::CodeCheck;

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub id: i64,
    pub time: i64,
    pub actor: String,
    pub action: String,
    pub detail: String,
}

/// A search over the log, newest first.
#[derive(Debug, Clone)]
pub struct Filter {
    /// Words that must all appear in the actor or the detail.
    pub q: String,
    /// An action or an action prefix (`mailbox` matches `mailbox.create`).
    pub action: String,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// Only entries older than this id (for paging).
    pub before: Option<i64>,
    pub limit: i64,
}

impl Default for Filter {
    fn default() -> Self {
        Filter { q: String::new(), action: String::new(), from: None, to: None, before: None, limit: 200 }
    }
}

impl Filter {
    /// `?q=&action=&from=&to=&before=&limit=` (times in Unix seconds).
    pub fn from_query(query: &str) -> Filter {
        let mut f = Filter::default();
        for (k, v) in query.split('&').filter_map(|p| p.split_once('=')) {
            let v = crate::webmail::mail_api::decode(v);
            match k {
                "q" => f.q = v.trim().to_lowercase(),
                "action" => f.action = v.trim().to_lowercase(),
                "from" => f.from = v.parse().ok(),
                "to" => f.to = v.parse().ok(),
                "before" => f.before = v.parse().ok(),
                "limit" => f.limit = v.parse::<i64>().unwrap_or(200).clamp(1, 1000),
                _ => {}
            }
        }
        f
    }
}

impl Store {
    pub fn audit_search(&self, f: &Filter) -> Result<Vec<Entry>> {
        let mut sql = String::from("SELECT id, time, actor, action, detail FROM audit WHERE 1 = 1");
        let mut args: Vec<crate::db::Val> = Vec::new();
        let mut push = |sql: &mut String, cond: &str, v: crate::db::Val| {
            args.push(v);
            sql.push_str(&cond.replace("?", &format!("?{}", args.len())));
        };
        for w in f.q.split_whitespace().take(5) {
            push(&mut sql, " AND LOWER(actor || ' ' || detail) LIKE ? ESCAPE '\\'", format!("%{}%", like_literal(w)).as_str().into());
        }
        if !f.action.is_empty() {
            push(&mut sql, " AND (action = ? ", f.action.as_str().into());
            push(&mut sql, "OR action LIKE ? ESCAPE '\\')", format!("{}.%", like_literal(&f.action)).as_str().into());
        }
        if let Some(t) = f.from {
            push(&mut sql, " AND time >= ?", t.into());
        }
        if let Some(t) = f.to {
            push(&mut sql, " AND time < ?", t.into());
        }
        if let Some(b) = f.before {
            push(&mut sql, " AND id < ?", b.into());
        }
        push(&mut sql, " ORDER BY id DESC LIMIT ?", f.limit.clamp(1, 50_000).into());
        let db = self.db_read();
        let st = db.prepare(&sql)?;
        st.query_map(args, |r| Ok(Entry { id: r.get(0)?, time: r.get(1)?, actor: r.get(2)?, action: r.get(3)?, detail: r.get(4)? }))
    }

    /// The distinct action names in the log, for the filter list.
    pub fn audit_actions(&self) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT DISTINCT action FROM audit ORDER BY action")?;
        st.query_map(params![], |r| r.get(0))
    }

    /// Drop entries older than `days`; returns how many were removed.
    pub fn purge_audit(&self, days: u32) -> Result<u64> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = now() - i64::from(days) * 86_400;
        self.db().execute("DELETE FROM audit WHERE time < ?1", [cutoff])
    }
}

/// The name someone typed at a sign-in, kept short: it comes from whoever
/// tried.
fn typed_name(login: &str) -> String {
    login.trim().chars().filter(|c| !c.is_control()).take(120).collect()
}

/// Record a failed or locked-out sign-in.
pub fn failed_sign_in(app: &Shared, email: &str, surface: &str, ip: IpAddr, locked: bool) {
    let who = typed_name(email);
    let once = locked.then(|| format!("{surface} {who}"));
    if worth_an_entry(once, ip) {
        app.store.audit(&who, if locked { "login.locked" } else { "login.failed" }, &format!("{surface} {ip}"));
    }
}

/// Checks the code given after the right password, and records a wrong one:
/// somebody else trying codes knows the password.
pub fn check_code(app: &Shared, user: &User, code: &str, surface: &str, ip: IpAddr) -> Result<CodeCheck> {
    let found = app.store.totp_check(user.id, code)?;
    match found {
        CodeCheck::Wrong => failed_sign_in(app, &user.email, &format!("{surface} (right password, wrong code)"), ip, false),
        CodeCheck::Locked(_) => failed_sign_in(app, &user.email, &format!("{surface} (right password, too many wrong codes)"), ip, true),
        CodeCheck::Ok | CodeCheck::Used => {}
    }
    Ok(found)
}

/// Record that a program was refused (`what`: which kind), with the reason,
/// so an administrator sees why a phone doesn't sync and whose password is
/// being guessed.
pub fn app_sign_in_failed(app: &Shared, what: &str, login: &str, e: &LoginError, ip: IpAddr) {
    let why = match e {
        LoginError::Invalid => "wrong user name or password",
        LoginError::Locked => "locked after failed attempts",
        LoginError::Disabled => "account disabled",
        LoginError::Network => "not allowed from this network",
        LoginError::AppPasswordNeeded => "needs an app password",
        LoginError::Internal(_) => return,
    };
    let who = typed_name(login);
    if worth_an_entry(Some(format!("{what} {why} {who}")), ip) {
        tracing::warn!(%ip, user = %who, "sign-in refused ({what}): {why}");
        app.store.audit(&who, if matches!(e, LoginError::Locked) { "login.locked" } else { "login.failed" }, &format!("{what} ({why}) {ip}"));
    }
}

/// The same for the mail ports. Those are probed with made-up names all day
/// long, so only names that lead to an account are recorded.
pub fn mail_sign_in_failed(app: &Shared, what: &str, login: &str, e: &LoginError, ip: IpAddr) {
    if app.store.user_for_login(login).is_ok_and(|u| u.is_some()) {
        app_sign_in_failed(app, what, login, e, ip);
    }
}

/// Whether a refused sign-in gets an entry. Anyone can cause them, with any
/// name, and would otherwise fill the log and the disk: the same refusal
/// (`once`; programs repeat theirs all the time) is written every ten
/// minutes at most, and an address causes a hundred entries in that time.
fn worth_an_entry(once: Option<String>, ip: IpAddr) -> bool {
    const FOR: Duration = Duration::from_secs(600);
    type Seen = HashMap<(IpAddr, Option<String>), (u32, Instant)>;
    static SEEN: OnceLock<Mutex<Seen>> = OnceLock::new();
    let ip = crate::auth::limit_address(ip);
    // Behind a proxy or a tunnel everyone may have the same address.
    let most = if crate::auth::shared_address(ip) { 5000 } else { 100 };
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    seen.retain(|_, (_, first)| first.elapsed() < FOR);
    if once.is_some() && seen.contains_key(&(ip, once.clone())) {
        return false;
    }
    let written = seen.entry((ip, None)).or_insert((0, Instant::now()));
    if written.0 >= most {
        return false;
    }
    written.0 += 1;
    if once.is_some() {
        seen.insert((ip, once), (1, Instant::now()));
    }
    true
}

/// The entries as CSV (time in UTC, RFC 3339).
pub fn to_csv(list: &[Entry]) -> String {
    let cell = |s: &str| {
        // Keep spreadsheet programs from treating a cell as a formula.
        let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
        format!("\"{}\"", s.replace('"', "\"\""))
    };
    let mut out = String::from("time,actor,action,detail\r\n");
    for e in list {
        let t = chrono::DateTime::from_timestamp(e.time, 0).map(|d| d.to_rfc3339()).unwrap_or_default();
        out.push_str(&format!("{},{},{},{}\r\n", cell(&t), cell(&e.actor), cell(&e.action), cell(&e.detail)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    #[test]
    fn strangers_cannot_fill_the_log() {
        let (app, user) = App::test();
        let s = &app.store;
        let count = || s.audit_search(&Filter { action: "login".into(), limit: 1000, ..Default::default() }).unwrap().len();
        let ip: IpAddr = "203.0.113.77".parse().unwrap();
        // The same refusal once, another one for itself.
        for _ in 0..5 {
            failed_sign_in(&app, &user.email, "webmail", ip, true);
            app_sign_in_failed(&app, "apps", &user.email, &LoginError::Invalid, ip);
        }
        assert_eq!(count(), 2);
        app_sign_in_failed(&app, "apps", &user.email, &LoginError::Locked, ip);
        assert_eq!(count(), 3);
        // Mail ports: only names of accounts.
        mail_sign_in_failed(&app, "IMAP", "admin@example.net", &LoginError::Invalid, ip);
        assert_eq!(count(), 3);
        mail_sign_in_failed(&app, "IMAP", &user.email, &LoginError::Invalid, ip);
        assert_eq!(count(), 4);
        // Made-up names from one address.
        for n in 0..500 {
            failed_sign_in(&app, &format!("x{n}@example.com"), "webmail", ip, false);
        }
        assert_eq!(count(), 100);
        // Another address still gets its entry.
        failed_sign_in(&app, &user.email, "webmail", "203.0.113.78".parse().unwrap(), false);
        assert_eq!(count(), 101);
    }

    #[test]
    fn search_filters_pages_and_purges() {
        let (app, _) = App::test();
        let s = &app.store;
        s.audit("admin@example.com", "mailbox.create", "anna@example.com");
        s.audit("admin@example.com", "mailbox.delete", "old@example.com");
        s.audit("anna@example.com", "webmail.login", "10.0.0.1");
        s.audit("x_y%@example.com", "login.failed", "webmail 10.0.0.9");
        let all = s.audit_search(&Filter::default()).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].action, "login.failed");
        let f = Filter::from_query("action=mailbox&q=ANNA");
        let hits = s.audit_search(&f).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].action, "mailbox.create");
        // `%` and `_` are literal.
        assert_eq!(s.audit_search(&Filter { q: "x_y%".into(), ..Default::default() }).unwrap().len(), 1);
        assert_eq!(s.audit_search(&Filter { q: "_".into(), ..Default::default() }).unwrap().len(), 1);
        // Exact action, and paging.
        assert_eq!(s.audit_search(&Filter { action: "webmail.login".into(), ..Default::default() }).unwrap().len(), 1);
        let page = s.audit_search(&Filter { before: Some(all[1].id), ..Default::default() }).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(s.audit_actions().unwrap().len(), 4);

        let csv = to_csv(&all[..1]);
        assert!(csv.contains("\"login.failed\""));
        assert!(to_csv(&[Entry { id: 1, time: 0, actor: "=cmd".into(), action: "a".into(), detail: "say \"hi\"".into() }]).contains("\"'=cmd\""));

        s.db().execute("UPDATE audit SET time = 0 WHERE action = 'mailbox.delete'", params![]).unwrap();
        assert_eq!(s.purge_audit(30).unwrap(), 1);
        assert_eq!(s.purge_audit(0).unwrap(), 0);
        assert_eq!(s.audit_search(&Filter::default()).unwrap().len(), 3);
    }
}
