//! Directory sync from LDAP / Active Directory.
//!
//! On a schedule (and on demand in the Admin Center) the server reads the
//! people under a base DN that match a filter and keeps accounts in step:
//! people with an address on one of the server's domains get an account
//! (random password), name, directory profile (title, department, office,
//! phones, manager), extra addresses from `proxyAddresses` and the enabled
//! state (Active Directory's `userAccountControl`) follow the directory.
//! Accounts whose entry is gone can be switched off. Groups matching a second
//! filter become distribution lists of their members. Entries are matched by
//! `objectGUID` (AD) or `entryUUID` (OpenLDAP), else by DN, in `ldap_links`.
//!
//! With *sign-in against the directory* on, the passwords of synced
//! accounts are checked by binding as the person (their own password at the
//! server is not used).

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::ldap::{Conn, Entry, Target};
use crate::store::{Store, now};

pub const DEFAULT_USER_FILTER: &str = "(&(objectClass=person)(mail=*))";
const MAX_ENTRIES: usize = 50_000;
const LAST_KEY: &str = "ldap_last_run";

const USER_ATTRS: &[&str] = &[
    "mail",
    "displayName",
    "cn",
    "givenName",
    "sn",
    "title",
    "department",
    "departmentNumber",
    "physicalDeliveryOfficeName",
    "telephoneNumber",
    "mobile",
    "manager",
    "userAccountControl",
    "objectGUID",
    "entryUUID",
    "proxyAddresses",
];
const GROUP_ATTRS: &[&str] = &["mail", "cn", "displayName", "member", "objectGUID", "entryUUID"];

/// Kept in the server settings (Admin Center → Settings).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LdapSettings {
    pub enabled: bool,
    /// `ldap://host[:389]` or `ldaps://host[:636]`.
    pub url: String,
    /// Don't check the server's certificate (trusted networks only).
    pub skip_tls_check: bool,
    /// Certificate of the CA that issued the server's certificate (PEM), for
    /// in-house CAs.
    pub ca_pem: String,
    pub bind_dn: String,
    pub bind_password: String,
    pub base_dn: String,
    pub user_filter: String,
    /// Groups to keep as distribution lists (empty: none).
    pub group_filter: String,
    /// Check passwords of synced accounts against the directory.
    pub sign_in: bool,
    /// Switch off accounts whose entry is no longer found.
    pub disable_missing: bool,
    /// Minutes between runs (default 60).
    pub interval_minutes: u32,
}

impl LdapSettings {
    pub fn target(&self) -> Target {
        Target { url: self.url.clone(), verify: !self.skip_tls_check, ca_pem: self.ca_pem.clone() }
    }

    pub fn user_filter(&self) -> &str {
        if self.user_filter.trim().is_empty() { DEFAULT_USER_FILTER } else { self.user_filter.trim() }
    }

    pub fn validate(&mut self) -> Result<()> {
        self.url = self.url.trim().to_string();
        self.base_dn = self.base_dn.trim().to_string();
        self.bind_dn = self.bind_dn.trim().to_string();
        if self.enabled {
            if !self.url.starts_with("ldap://") && !self.url.starts_with("ldaps://") {
                anyhow::bail!("The address must start with ldap:// or ldaps://");
            }
            if self.base_dn.is_empty() {
                anyhow::bail!("A base DN is needed.");
            }
        }
        crate::ldap::parse_filter(self.user_filter()).map_err(|e| anyhow!("user filter: {e}"))?;
        if !self.group_filter.trim().is_empty() {
            crate::ldap::parse_filter(&self.group_filter).map_err(|e| anyhow!("group filter: {e}"))?;
        }
        if self.interval_minutes != 0 && !(5..=10_080).contains(&self.interval_minutes) {
            anyhow::bail!("Sync every 5 minutes to 7 days.");
        }
        Ok(())
    }
}

/// The settings as stored (sign-in only has the store at hand).
fn current(store: &Store) -> Result<LdapSettings> {
    let raw = store.get_meta(crate::app::SETTINGS_KEY)?;
    Ok(raw.and_then(|raw| serde_json::from_str::<crate::app::SettingsOverrides>(&raw).ok()).and_then(|o| o.ldap).unwrap_or_default())
}

/// What a run did.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Report {
    pub at: i64,
    pub entries: usize,
    pub created: usize,
    pub updated: usize,
    pub disabled: usize,
    /// Entries without an address on one of the server's domains.
    pub skipped: usize,
    pub groups: usize,
    pub error: Option<String>,
}

// ------------------------------------------------------------ links

impl Store {
    fn ldap_link_by_guid(&self, kind: &str, guid: &str) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT local_id FROM ldap_links WHERE kind = ?1 AND guid = ?2", params![kind, guid], |r| r.get(0)).optional()
    }

    fn set_ldap_link(&self, kind: &str, local: i64, guid: &str, dn: &str, at: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM ldap_links WHERE kind = ?1 AND guid = ?2 AND local_id <> ?3", params![kind, guid, local])?;
        db.execute(
            "INSERT INTO ldap_links (kind, local_id, guid, dn, synced) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (kind, local_id) DO UPDATE SET guid = excluded.guid, dn = excluded.dn, synced = excluded.synced",
            params![kind, local, guid, dn, at],
        )?;
        Ok(())
    }

    fn ldap_links(&self, kind: &str) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT local_id FROM ldap_links WHERE kind = ?1")?;
        let rows = st.query_map([kind], |r| r.get(0))?;
        Ok(rows)
    }

    fn drop_ldap_link(&self, kind: &str, local: i64) -> Result<()> {
        self.db().execute("DELETE FROM ldap_links WHERE kind = ?1 AND local_id = ?2", params![kind, local])?;
        Ok(())
    }

    /// The directory entry an account is linked to.
    fn ldap_guid(&self, user_id: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT guid FROM ldap_links WHERE kind = 'user' AND local_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    /// The directory entry (DN) of a synced account.
    pub fn ldap_dn(&self, user_id: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT dn FROM ldap_links WHERE kind = 'user' AND local_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    /// How many accounts are synced from the directory.
    pub fn ldap_linked(&self) -> Result<i64> {
        self.db_read().query_row("SELECT COUNT(*) FROM ldap_links WHERE kind = 'user'", crate::db::params![], |r| r.get(0))
    }
}

// ------------------------------------------------------------ sign-in

/// Whether the directory checks this account's password: its entry, and how
/// to reach the directory.
fn password_entry(store: &Store, user_id: i64) -> Result<Option<(String, LdapSettings)>> {
    // Only accounts that came from the directory.
    let Some(dn) = store.ldap_dn(user_id)? else { return Ok(None) };
    let s = current(store)?;
    Ok((s.enabled && s.sign_in).then_some((dn, s)))
}

/// Whether the account's password is kept in the directory (and can't be
/// changed here).
pub fn has_password(store: &Store, user_id: i64) -> bool {
    password_entry(store, user_id).map_or(true, |e| e.is_some())
}

/// The directory that couldn't be reached last, and when that was. Each try
/// holds a thread until its time is up, and the threads are there for every
/// account, also those the directory has nothing to do with: so for a few
/// seconds nobody tries again.
static UNREACHABLE: std::sync::Mutex<Option<(String, std::time::Instant)>> = std::sync::Mutex::new(None);
const PAUSE: std::time::Duration = std::time::Duration::from_secs(10);

/// For sign-in: `Some(result)` when this account's password is checked by
/// the directory, `None` when the local password counts. An error when the
/// directory can't be asked: that is no wrong password, so it doesn't count
/// as one and nobody is locked out over it.
pub fn check_password(store: &Store, user_id: i64, password: &str) -> Result<Option<bool>> {
    let Some((dn, s)) = password_entry(store, user_id)? else { return Ok(None) };
    if password.is_empty() {
        return Ok(Some(false));
    }
    let last = || UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner());
    if last().as_ref().is_some_and(|(url, at)| *url == s.url && at.elapsed() < PAUSE) {
        anyhow::bail!("the directory can't be reached");
    }
    let bound = Conn::connect(&s.target()).and_then(|mut c| {
        let r = c.bind(&dn, password);
        c.unbind();
        r
    });
    match bound {
        Ok(()) => Ok(Some(true)),
        Err(e) if e.is::<crate::ldap::Refused>() => {
            tracing::info!(%dn, "directory sign-in refused: {e:#}");
            Ok(Some(false))
        }
        Err(e) => {
            *last() = Some((s.url, std::time::Instant::now()));
            Err(e.context("the directory can't be reached"))
        }
    }
}

// ------------------------------------------------------------ sync

fn guid(e: &Entry) -> String {
    if let Some(g) = e.values("objectGUID").first().filter(|g| g.len() == 16) {
        return format!("guid:{}", g.iter().map(|b| format!("{b:02x}")).collect::<String>());
    }
    if let Some(u) = e.text("entryUUID") {
        return format!("uuid:{}", u.to_ascii_lowercase());
    }
    format!("dn:{}", e.dn.to_ascii_lowercase())
}

/// Connect and bind with the service account.
pub fn open(s: &LdapSettings) -> Result<Conn> {
    let mut c = Conn::connect(&s.target())?;
    c.bind(&s.bind_dn, &s.bind_password)?;
    Ok(c)
}

/// Check the settings: connect, bind and count the people found.
pub fn test(s: &LdapSettings) -> Result<(usize, usize)> {
    let mut c = open(s)?;
    let users = c.search(&s.base_dn, s.user_filter(), &["mail"], MAX_ENTRIES)?;
    let groups = if s.group_filter.trim().is_empty() { 0 } else { c.search(&s.base_dn, &s.group_filter, &["cn"], MAX_ENTRIES)?.len() };
    c.unbind();
    Ok((users.len(), groups))
}

fn name_of(e: &Entry) -> String {
    e.text("displayName").or_else(|| e.text("cn")).unwrap_or_else(|| format!("{} {}", e.text("givenName").unwrap_or_default(), e.text("sn").unwrap_or_default()).trim().to_string())
}

/// One run; the report is also kept for the Admin Center.
pub fn run(app: &Shared) -> Report {
    let s = app.ldap();
    let mut report = Report { at: now(), ..Default::default() };
    if let Err(e) = sync(app, &s, &mut report) {
        report.error = Some(format!("{e:#}"));
        tracing::warn!("directory sync failed: {e:#}");
    }
    let _ = app.store.set_meta(LAST_KEY, &serde_json::to_string(&report).unwrap_or_default());
    app.store.audit(
        "ldap",
        "ldap.sync",
        &format!("{} entries, {} created, {} updated, {} switched off, {} groups{}", report.entries, report.created, report.updated, report.disabled, report.groups, report.error.as_deref().map(|e| format!(", error: {e}")).unwrap_or_default()),
    );
    report
}

pub fn last_run(store: &Store) -> Option<Report> {
    store.get_meta(LAST_KEY).ok().flatten().and_then(|r| serde_json::from_str(&r).ok())
}

/// Run when it is time (called by the 5-minute job).
pub fn run_if_due(app: &Shared) {
    let s = app.ldap();
    if !s.enabled {
        return;
    }
    let every = i64::from(if s.interval_minutes == 0 { 60 } else { s.interval_minutes }) * 60;
    if last_run(&app.store).is_none_or(|r| now() - r.at >= every - 30) {
        run(app);
    }
}

fn is_local(store: &Store, address: &str) -> bool {
    address.rsplit_once('@').is_some_and(|(_, d)| store.is_local_domain(d))
}

/// Keep one person's account in step with their entry `e`.
#[allow(clippy::too_many_arguments)]
fn person(
    store: &Store,
    e: &Entry,
    id: &str,
    started: i64,
    found: &std::collections::HashSet<String>,
    by_dn: &HashMap<String, String>,
    seen: &mut std::collections::HashSet<i64>,
    report: &mut Report,
) -> Result<()> {
    let Some(mail) = e.text("mail").map(|m| m.to_ascii_lowercase()).filter(|m| is_local(store, m)) else {
        report.skipped += 1;
        return Ok(());
    };
    let linked = store.ldap_link_by_guid("user", id)?.and_then(|uid| store.user(uid).ok().flatten());
    // An address that is entered twice stays with the entry the account
    // is linked to. Its password would open the account otherwise, and
    // whoever may write one entry could take over any other's account.
    if linked.is_none()
        && let Some((uid, true)) = store.resolve_address(&mail)?
        && let Some(other) = store.ldap_guid(uid)?
        && other != id
        && found.contains(&other)
    {
        tracing::warn!(address = %mail, dn = %e.dn, "directory entry skipped: another entry has the account with this address");
        report.skipped += 1;
        return Ok(());
    }
    let name = name_of(e);
    let user = match linked {
        Some(u) => u,
        None => match store.resolve_address(&mail)? {
            Some((uid, true)) => match store.user(uid)? {
                Some(u) if u.kind == "user" => u,
                _ => {
                    report.skipped += 1;
                    return Ok(());
                }
            },
            Some(_) | None => {
                let u = store.create_user(&mail, &name, &crate::auth::random_password(), "user")?;
                store.audit("ldap", "mailbox.create", &u.email);
                report.created += 1;
                u
            }
        },
    };
    store.set_ldap_link("user", user.id, id, &e.dn, started)?;
    seen.insert(user.id);
    let mut changed = false;
    if user.email != mail && store.resolve_address(&mail)?.is_none_or(|(uid, _)| uid == user.id) {
        if store.resolve_address(&mail)?.is_none() {
            store.add_alias(&mail, user.id)?;
        }
        store.set_primary_address(user.id, &mail)?;
        changed = true;
    }
    if !name.is_empty() && name != user.name {
        store.update_user(user.id, Some(&name), None, None, None)?;
        changed = true;
    }
    if let Some(uac) = e.text("userAccountControl").and_then(|v| v.parse::<u32>().ok()) {
        let enabled = uac & 2 == 0;
        if enabled != user.enabled {
            store.update_user(user.id, None, None, None, Some(enabled))?;
            if enabled {
                changed = true;
            } else {
                report.disabled += 1;
            }
        }
    }
    let old = store.profile(user.id)?;
    let mut p = old.clone();
    p.title = e.text("title").unwrap_or_default();
    p.department = e.text("department").or_else(|| e.text("departmentNumber")).unwrap_or_default();
    p.office = e.text("physicalDeliveryOfficeName").unwrap_or_default();
    p.phone = e.text("telephoneNumber").unwrap_or_default();
    p.mobile = e.text("mobile").unwrap_or_default();
    p.manager = e.text("manager").and_then(|m| by_dn.get(&m.to_ascii_lowercase()).cloned()).unwrap_or_default();
    let p = p.cleaned();
    if p != old {
        store.set_profile(user.id, &p)?;
        changed = true;
    }
    // Further addresses: `smtp:` entries of proxyAddresses (AD).
    for a in e.texts("proxyAddresses") {
        if let Some(addr) = a.strip_prefix("smtp:").map(|x| x.to_ascii_lowercase())
            && is_local(store, &addr)
            && store.resolve_address(&addr)?.is_none_or(|(_, exact)| !exact)
        {
            store.add_alias(&addr, user.id)?;
            changed = true;
        }
    }
    if changed {
        report.updated += 1;
    }
    Ok(())
}

fn sync(app: &Shared, s: &LdapSettings, report: &mut Report) -> Result<()> {
    let store = &app.store;
    let started = report.at;
    let mut c = open(s)?;
    let entries = c.search(&s.base_dn, s.user_filter(), USER_ATTRS, MAX_ENTRIES)?;
    let groups = if s.group_filter.trim().is_empty() { vec![] } else { c.search(&s.base_dn, &s.group_filter, GROUP_ATTRS, MAX_ENTRIES)? };
    c.unbind();
    report.entries = entries.len();
    // Accounts and lists found in this run.
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut seen_groups: std::collections::HashSet<i64> = std::collections::HashSet::new();
    // DN → address, for managers and group members.
    let mut by_dn: HashMap<String, String> = HashMap::new();
    for e in &entries {
        if let Some(m) = e.text("mail").map(|m| m.to_ascii_lowercase()).filter(|m| is_local(store, m)) {
            by_dn.insert(e.dn.to_ascii_lowercase(), m);
        }
    }
    let found: std::collections::HashSet<String> = entries.iter().map(guid).collect();
    // One entry that can't be taken over (an address with a space in it)
    // doesn't keep the others from being kept in step, least of all those
    // who left.
    let mut failed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in &entries {
        let id = guid(e);
        if let Err(why) = person(store, e, &id, started, &found, &by_dn, &mut seen, report) {
            tracing::warn!(dn = %e.dn, "directory entry skipped: {why:#}");
            report.skipped += 1;
            failed.insert(id);
        }
    }
    // Entries that are gone (not when nothing at all was found: that is
    // more likely a wrong filter than everyone leaving).
    if s.disable_missing && !entries.is_empty() {
        for uid in store.ldap_links("user")?.into_iter().filter(|u| !seen.contains(u)) {
            if store.ldap_guid(uid)?.is_some_and(|g| failed.contains(&g)) {
                continue;
            }
            if let Some(u) = store.user(uid)?
                && u.enabled
            {
                store.update_user(uid, None, None, None, Some(false))?;
                store.audit("ldap", "mailbox.disable", &format!("{} (not in the directory)", u.email));
                report.disabled += 1;
            }
            store.drop_ldap_link("user", uid)?;
        }
    }
    // Groups as distribution lists.
    if !s.group_filter.trim().is_empty() {
        let domain = store.domains()?.into_iter().next();
        for g in &groups {
            let id = guid(g);
            let cn = g.text("cn").unwrap_or_default();
            let address = match g.text("mail").map(|m| m.to_ascii_lowercase()) {
                Some(m) if is_local(store, &m) => m,
                Some(_) => continue,
                None => match &domain {
                    Some(d) if !cn.is_empty() => format!("{}@{d}", cn.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '-' }).collect::<String>().trim_matches('-')),
                    _ => continue,
                },
            };
            let name = g.text("displayName").unwrap_or(cn);
            let members: Vec<String> = g.texts("member").iter().filter_map(|dn| by_dn.get(&dn.to_ascii_lowercase()).cloned()).collect();
            let existing = store.ldap_link_by_guid("group", &id)?.and_then(|gid| store.group(gid).ok().flatten()).or_else(|| store.group_by_address(&address).ok().flatten());
            let group = match existing {
                Some(x) => {
                    if x.name != name {
                        store.update_group(x.id, &name, &x.who)?;
                    }
                    x
                }
                None => {
                    if store.resolve_address(&address)?.is_some_and(|(_, exact)| exact) {
                        continue;
                    }
                    let x = store.add_group(&address, &name, "list", "org", 0, 0)?;
                    store.audit("ldap", "group.create", &x.address);
                    x
                }
            };
            store.set_group_members(group.id, &members)?;
            store.set_ldap_link("group", group.id, &id, &g.dn, started)?;
            seen_groups.insert(group.id);
            report.groups += 1;
        }
        for gid in store.ldap_links("group")?.into_iter().filter(|g| !seen_groups.contains(g)) {
            if let Some(g) = store.group(gid)? {
                store.delete_group(gid)?;
                store.audit("ldap", "group.delete", &g.address);
            }
            store.drop_ldap_link("group", gid)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
