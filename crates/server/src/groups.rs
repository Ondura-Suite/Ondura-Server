//! Groups: distribution lists and team groups.
//!
//! A **distribution list** is an address of a local domain that stands for
//! its members (accounts here, other lists, or outside addresses): mail to
//! it is delivered to each of them. A **team group** is a shared mailbox of
//! its own (inbox and calendar) together with a library; its members get
//! full access and send-as on the mailbox and are editors of the library,
//! kept in step when members change.
//!
//! Who may send to a group (`who`): `anyone` (also from outside),
//! `org` (people of the organisation) or `members` (only its members).

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::cloud::{leave_library, owners_besides};
use crate::db::{OptionalExtension, params};
use crate::store::{Store, now, shown_name};

/// Members a list can have, and how many addresses an expansion may reach.
pub const MAX_MEMBERS: usize = 2000;
pub const MAX_EXPANDED: usize = 5000;

/// Names in front of the @ that others give a meaning: certificate
/// authorities send the mail that proves whose domain it is to the first
/// five, and trouble with a server is reported to the rest.
const SPECIAL: [&str; 14] =
    ["admin", "administrator", "hostmaster", "postmaster", "webmaster", "abuse", "mailer-daemon", "majordomo", "noc", "root", "secure", "security", "ssl-admin", "ssladmin"];

/// Whether an address is one of those. A list whose address comes from a
/// directory or an identity provider doesn't get it: in many organisations
/// everybody may make a group there and name it. In the Admin Center an
/// administrator can give a list any address.
pub fn is_special(address: &str) -> bool {
    let local = address.trim().split('@').next().unwrap_or_default();
    SPECIAL.iter().any(|s| local.eq_ignore_ascii_case(s))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: i64,
    pub address: String,
    pub name: String,
    /// `list` or `team`.
    pub kind: String,
    /// `anyone`, `org` or `members`.
    pub who: String,
    /// A team's shared mailbox and library (0 for lists).
    pub mailbox_id: i64,
    pub library_id: i64,
    pub created: i64,
}

/// An address on a list, and who it is here.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub address: String,
    pub who: Who,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Who {
    /// The account of a person (by any of its addresses).
    Person(i64),
    /// Another list.
    List(i64),
    /// Somebody outside, a shared mailbox, a room, a team.
    Other,
}

const COLUMNS: &str = "id, address, name, kind, who, mailbox_id, library_id, created";

const MEMBERS: &str = "SELECT m.address, p.id, p.kind, u.id, u.kind, g.id, g.kind FROM mail_group_members m \
     LEFT JOIN users p ON p.email = m.address \
     LEFT JOIN aliases a ON a.address = m.address LEFT JOIN users u ON u.id = a.user_id \
     LEFT JOIN mail_groups g ON g.address = m.address \
     WHERE m.group_id = ?1 ORDER BY m.address";

fn member_row(r: &crate::db::Row) -> Result<Member> {
    let account = match (r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(3)?) {
        (Some(id), _) => Some((id, r.get::<_, String>(2)?)),
        (None, Some(id)) => Some((id, r.get::<_, String>(4)?)),
        (None, None) => None,
    };
    let list = match r.get::<_, Option<i64>>(5)? {
        Some(id) if r.get::<_, String>(6)? == "list" => Some(id),
        _ => None,
    };
    let who = match (account, list) {
        (Some((id, kind)), _) if kind == "user" => Who::Person(id),
        (None, Some(id)) => Who::List(id),
        _ => Who::Other,
    };
    Ok(Member { address: r.get(0)?, who })
}

fn row(r: &crate::db::Row) -> Result<Group> {
    Ok(Group { id: r.get(0)?, address: r.get(1)?, name: r.get(2)?, kind: r.get(3)?, who: r.get(4)?, mailbox_id: r.get(5)?, library_id: r.get(6)?, created: r.get(7)? })
}

fn clean_address(a: &str) -> Option<String> {
    let a = a.trim().trim_matches(['<', '>']).to_ascii_lowercase();
    crate::bookings::valid_email(&a).then_some(a)
}

/// The members a request names for the list at `address`, each once.
pub fn checked_members(address: &str, members: &[String]) -> Result<BTreeSet<String>> {
    let mut clean = BTreeSet::new();
    for m in members.iter().filter(|m| !m.trim().is_empty()) {
        let Some(a) = clean_address(m) else { bail!("“{}” isn't an email address.", m.trim().chars().take(100).collect::<String>()) };
        if a.eq_ignore_ascii_case(address.trim()) {
            bail!("A group can't be a member of itself.");
        }
        clean.insert(a);
        if clean.len() > MAX_MEMBERS {
            bail!("A group has at most {MAX_MEMBERS} members.");
        }
    }
    Ok(clean)
}

impl Store {
    /// A new group; a team's mailbox and library are made by the caller
    /// (`mailbox`, `library`).
    pub fn add_group(&self, address: &str, name: &str, kind: &str, who: &str, mailbox: i64, library: i64) -> Result<Group> {
        let Some(address) = clean_address(address) else { bail!("“{}” isn't an email address.", address.chars().take(100).collect::<String>()) };
        let domain = address.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
        if !self.is_local_domain(domain)? {
            bail!("A group needs an address of one of this server's domains.");
        }
        if kind == "list" && self.resolve_address(&address)?.is_some_and(|(_, exact)| exact) {
            bail!("{address} is already used by a mailbox or alias.");
        }
        if self.group_by_address(&address)?.is_some() {
            bail!("There is already a group with this address.");
        }
        let kind = if kind == "team" { "team" } else { "list" };
        let who = if matches!(who, "anyone" | "members") { who } else { "org" };
        let name = shown_name(name);
        let id: i64 = self.db().query_row(
            "INSERT INTO mail_groups (address, name, kind, who, mailbox_id, library_id, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![&address, if name.is_empty() { address.clone() } else { name }, kind, who, mailbox, library, now()],
            |r| r.get(0),
        )?;
        self.group(id)?.ok_or_else(|| anyhow::anyhow!("group vanished"))
    }

    pub fn update_group(&self, id: i64, name: &str, who: &str) -> Result<()> {
        let who = if matches!(who, "anyone" | "members") { who } else { "org" };
        let name = shown_name(name);
        if name.is_empty() {
            bail!("A group needs a name.");
        }
        self.db().execute("UPDATE mail_groups SET name = ?2, who = ?3 WHERE id = ?1", params![id, name, who])?;
        Ok(())
    }

    pub fn group(&self, id: i64) -> Result<Option<Group>> {
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM mail_groups WHERE id = ?1"), [id], row).optional()
    }

    pub fn group_by_address(&self, address: &str) -> Result<Option<Group>> {
        let a = address.trim().trim_matches(['<', '>']).to_ascii_lowercase();
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM mail_groups WHERE address = ?1"), [a], row).optional()
    }

    pub fn groups(&self) -> Result<Vec<Group>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {COLUMNS} FROM mail_groups ORDER BY LOWER(name), id"))?;
        st.query_map(params![], row)
    }

    /// The groups a condition is true for.
    pub fn groups_where(&self, condition: &str, params: impl crate::db::IntoParams) -> Result<Vec<Group>> {
        self.db_read().query_all(&format!("SELECT {COLUMNS} FROM mail_groups WHERE {condition}"), params, row)
    }

    /// How many members each of these groups has.
    pub fn group_sizes(&self, ids: &[i64]) -> Result<HashMap<i64, usize>> {
        let mut all = HashMap::new();
        for some in ids.chunks(500) {
            let sql = format!("SELECT group_id, COUNT(*) FROM mail_group_members WHERE group_id IN ({}) GROUP BY group_id", crate::store::sql_list(some));
            all.extend(self.db_read().query_all(&sql, params![], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as usize)))?);
        }
        Ok(all)
    }

    pub fn group_members(&self, id: i64) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT address FROM mail_group_members WHERE group_id = ?1 ORDER BY address")?;
        st.query_map([id], |r| r.get(0))
    }

    /// Replace the members; answers those added and removed.
    pub fn set_group_members(&self, id: i64, members: &[String]) -> Result<(Vec<String>, Vec<String>)> {
        self.change_group_members(id, |_| members.to_vec())
    }

    /// Change the members in one step: `change` gets those the group has at
    /// that moment and names those it has afterwards. A team's rights on
    /// its mailbox and library change in the same step, so nobody keeps them
    /// who isn't a member any more. (`change` must not use the store.)
    pub fn change_group_members(&self, id: i64, change: impl FnOnce(&[Member]) -> Vec<String>) -> Result<(Vec<String>, Vec<String>)> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let Some(g) = tx.query_row(&format!("SELECT {COLUMNS} FROM mail_groups WHERE id = ?1"), [id], row).optional()? else { bail!("There is no such group any more.") };
        let before = tx.query_all(MEMBERS, [id], member_row)?;
        let had: BTreeSet<String> = before.iter().map(|m| m.address.clone()).collect();
        let has = checked_members(&g.address, &change(&before))?;
        let added: Vec<String> = has.difference(&had).cloned().collect();
        let removed: Vec<String> = had.difference(&has).cloned().collect();
        for a in &removed {
            tx.execute("DELETE FROM mail_group_members WHERE group_id = ?1 AND address = ?2", params![id, a])?;
        }
        for a in &added {
            tx.execute("INSERT INTO mail_group_members (group_id, address) VALUES (?1, ?2)", params![id, a])?;
        }
        let team = g.kind == "team" && !(added.is_empty() && removed.is_empty());
        if team {
            let people = |m: &[Member]| m.iter().filter_map(|m| if let Who::Person(p) = m.who { Some(p) } else { None }).collect::<BTreeSet<i64>>();
            let (were, are) = (people(&before), people(&tx.query_all(MEMBERS, [id], member_row)?));
            for p in were.difference(&are) {
                tx.execute("DELETE FROM permissions WHERE owner_id = ?1 AND grantee_id = ?2", params![g.mailbox_id, p])?;
                // The library's only owner stays: the administrator who made
                // the team.
                if owners_besides(&tx, g.library_id, *p)? > 0 {
                    leave_library(&tx, g.library_id, *p)?;
                }
            }
            for p in are.difference(&were) {
                tx.execute(
                    "INSERT INTO permissions (owner_id, grantee_id, full_access, send_as) VALUES (?1, ?2, 1, 1) ON CONFLICT(owner_id, grantee_id) DO UPDATE SET full_access = excluded.full_access, send_as = excluded.send_as",
                    params![g.mailbox_id, p],
                )?;
                tx.execute(
                    "INSERT INTO drive_members (drive_id, user_id, role) VALUES (?1, ?2, 'editor') ON CONFLICT (drive_id, user_id) DO UPDATE SET role = CASE drive_members.role WHEN 'owner' THEN 'owner' ELSE excluded.role END",
                    params![g.library_id, p],
                )?;
            }
        }
        tx.commit()?;
        drop(db);
        if team {
            crate::drive_changes::bump(g.library_id);
        }
        Ok((added, removed))
    }

    pub fn delete_group(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM mail_group_members WHERE group_id = ?1", [id])?;
        tx.execute("DELETE FROM mail_groups WHERE id = ?1", [id])?;
        // What a directory or an identity provider knew it as.
        tx.execute("DELETE FROM scim_links WHERE kind = 'group' AND local_id = ?1", [id])?;
        tx.execute("DELETE FROM ldap_links WHERE kind = 'group' AND local_id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// The addresses a distribution list reaches, lists in it expanded
    /// (each once, also when lists contain each other). `None`: not a list.
    pub fn expand_group(&self, address: &str) -> Result<Option<Vec<String>>> {
        let Some(g) = self.group_by_address(address)?.filter(|g| g.kind == "list") else { return Ok(None) };
        let mut seen: HashSet<String> = HashSet::from([g.address.clone()]);
        let mut out: Vec<String> = Vec::new();
        let mut todo = vec![g.id];
        while let Some(id) = todo.pop() {
            for m in self.group_members(id)? {
                if !seen.insert(m.clone()) {
                    continue;
                }
                match self.group_by_address(&m)?.filter(|x| x.kind == "list") {
                    Some(inner) => todo.push(inner.id),
                    None => out.push(m),
                }
                if out.len() >= MAX_EXPANDED {
                    return Ok(Some(out));
                }
            }
        }
        Ok(Some(out))
    }

    /// Whether `sender` may send to the group; `inside` when the sender is
    /// signed in here (not mail from another server).
    pub fn may_send_to_group(&self, g: &Group, sender: &str, inside: bool) -> Result<bool> {
        Ok(match g.who.as_str() {
            "anyone" => true,
            "members" => {
                let s = sender.trim().to_ascii_lowercase();
                // Members by any of their addresses.
                let own: Vec<String> = match self.resolve_address(&s)? {
                    Some((uid, _)) if inside => {
                        let mut v = self.aliases_of(uid)?;
                        v.extend(self.user(uid)?.map(|u| u.email));
                        v
                    }
                    _ => vec![s.clone()],
                };
                let members = if g.kind == "list" { self.expand_group(&g.address)?.unwrap_or_default() } else { self.group_members(g.id)? };
                own.iter().any(|a| members.contains(a))
            }
            _ => inside,
        })
    }

    /// The groups an address is a direct member of.
    pub fn groups_of_member(&self, address: &str) -> Result<Vec<Group>> {
        let a = address.trim().to_ascii_lowercase();
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {} FROM mail_groups g JOIN mail_group_members m ON m.group_id = g.id WHERE m.address = ?1 ORDER BY LOWER(g.name)", COLUMNS.split(", ").map(|c| format!("g.{c}")).collect::<Vec<_>>().join(", ")))?;
        st.query_map([a], row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_expand_and_check_senders() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        s.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        assert!(s.add_group("anna@example.com", "x", "list", "org", 0, 0).is_err(), "taken by a mailbox");
        assert!(s.add_group("team@other.org", "x", "list", "org", 0, 0).is_err(), "not our domain");
        let all = s.add_group("alle@example.com", "Alle", "list", "members", 0, 0).unwrap();
        let sales = s.add_group("Vertrieb@Example.com", "Vertrieb", "list", "anyone", 0, 0).unwrap();
        assert_eq!(sales.address, "vertrieb@example.com");
        // The address is the group's: no mailbox or alias takes its mail.
        assert!(s.create_user("vertrieb@example.com", "x", "pw", "user").is_err());
        assert!(s.add_alias("Vertrieb@example.com", anna.id).is_err());
        s.set_group_members(sales.id, &["ben@example.com".into(), "kunde@partner.de".into(), "alle@example.com".into()]).unwrap();
        let (added, _) = s.set_group_members(all.id, &["anna@example.com".into(), "vertrieb@example.com".into(), " ".into()]).unwrap();
        assert_eq!(added.len(), 2);
        assert!(s.set_group_members(all.id, &["alle@example.com".into()]).is_err());
        assert!(s.set_group_members(all.id, &["kein".into()]).is_err());
        // Lists in lists, each address once, no endless loop.
        let mut reach = s.expand_group("ALLE@example.com").unwrap().unwrap();
        reach.sort();
        assert_eq!(reach, ["anna@example.com", "ben@example.com", "kunde@partner.de"]);
        assert!(s.expand_group("anna@example.com").unwrap().is_none());
        // Senders.
        assert!(s.may_send_to_group(&sales, "fremd@web.de", false).unwrap());
        assert!(s.may_send_to_group(&all, "kunde@partner.de", false).unwrap(), "a member, from outside");
        assert!(!s.may_send_to_group(&all, "fremd@web.de", false).unwrap());
        s.add_alias("chefin@example.com", anna.id).unwrap();
        assert!(s.may_send_to_group(&all, "chefin@example.com", true).unwrap(), "by an alias");
        s.update_group(all.id, "Alle", "org").unwrap();
        let all = s.group(all.id).unwrap().unwrap();
        assert!(s.may_send_to_group(&all, "x@example.com", true).unwrap() && !s.may_send_to_group(&all, "x@web.de", false).unwrap());
        assert_eq!(s.groups_of_member("ben@example.com").unwrap().len(), 1);
        s.delete_group(sales.id).unwrap();
        assert!(s.group_by_address("vertrieb@example.com").unwrap().is_none() && s.group_members(sales.id).unwrap().is_empty());
        // Who gets the address of somebody who is gone isn't on their lists.
        s.set_group_members(all.id, &["ben@example.com".into(), "chefin@example.com".into(), "kunde@partner.de".into()]).unwrap();
        s.delete_user(anna.id).unwrap();
        assert_eq!(s.group_members(all.id).unwrap(), ["ben@example.com", "kunde@partner.de"]);
    }

    /// A team's rights change together with its members, or not at all.
    #[test]
    fn team_rights_follow_the_members() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let [anna, ben] = ["anna", "ben"].map(|n| s.create_user(&format!("{n}@example.com"), n, "pw", "user").unwrap());
        let mailbox = s.create_user("team@example.com", "Team", "pw", "shared").unwrap();
        let library = s.create_library(anna.id, "Team").unwrap();
        let team = s.add_group("team@example.com", "Team", "team", "org", mailbox.id, library).unwrap();
        s.add_alias("ben.b@example.com", ben.id).unwrap();
        let set = |m: &[&str]| s.set_group_members(team.id, &m.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let rights = || {
            let mut mail: Vec<i64> = s.permissions().unwrap().into_iter().filter(|(o, _, full, send)| *o == mailbox.id && *full && *send).map(|(_, p, ..)| p).collect();
            mail.sort();
            let files: Vec<(i64, String)> = s.drive_members(library).unwrap().into_iter().map(|m| (m.user_id, m.role)).collect();
            (mail, files)
        };
        set(&["anna@example.com", "ben@example.com", "kunde@partner.de"]).unwrap();
        let both = (vec![anna.id, ben.id], vec![(anna.id, "owner".to_string()), (ben.id, "editor".to_string())]);
        assert_eq!(rights(), both);
        // By another of his addresses, Ben is still the same.
        set(&["anna@example.com", "ben.b@example.com"]).unwrap();
        assert_eq!(rights(), both);
        // Ben is on the list of a folder that not everybody sees.
        let folder = s.create_drive_folder(library, None, "Leitung", anna.id).unwrap();
        s.set_restricted(folder, true).unwrap();
        assert_eq!(s.item_acl(folder).unwrap().len(), 1);
        // Taken out, but the rights can't be taken away: nothing changes.
        let away = s.take_away("drive_members");
        assert!(set(&["anna@example.com"]).is_err());
        drop(away);
        assert_eq!((rights(), s.group_members(team.id).unwrap().len()), (both, 2));
        set(&["anna@example.com"]).unwrap();
        assert_eq!(rights(), (vec![anna.id], vec![(anna.id, "owner".to_string())]));
        assert!(s.item_acl(folder).unwrap().is_empty());
        // An owner goes as well when there is another one.
        s.set_drive_member(library, ben.id, crate::cloud::Role::Owner).unwrap();
        set(&["ben@example.com"]).unwrap();
        assert_eq!(rights(), (vec![ben.id], vec![(ben.id, "owner".to_string())]));
        set(&[]).unwrap();
        assert_eq!(rights(), (vec![], vec![(ben.id, "owner".to_string())]));
        assert!(is_special("Postmaster@example.com") && is_special("root") && !is_special("post.master@example.com") && !is_special("info@example.com"));
    }
}
