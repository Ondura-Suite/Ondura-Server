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

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

/// Members a list can have, and how many addresses an expansion may reach.
pub const MAX_MEMBERS: usize = 2000;
pub const MAX_EXPANDED: usize = 5000;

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

const COLUMNS: &str = "id, address, name, kind, who, mailbox_id, library_id, created";

fn row(r: &crate::db::Row) -> Result<Group> {
    Ok(Group { id: r.get(0)?, address: r.get(1)?, name: r.get(2)?, kind: r.get(3)?, who: r.get(4)?, mailbox_id: r.get(5)?, library_id: r.get(6)?, created: r.get(7)? })
}

fn clean_address(a: &str) -> Option<String> {
    let a = a.trim().trim_matches(['<', '>']).to_ascii_lowercase();
    crate::bookings::valid_email(&a).then_some(a)
}

impl Store {
    /// A new group; a team's mailbox and library are made by the caller
    /// (`mailbox`, `library`).
    pub fn add_group(&self, address: &str, name: &str, kind: &str, who: &str, mailbox: i64, library: i64) -> Result<Group> {
        let Some(address) = clean_address(address) else { bail!("“{address}” isn't an email address.") };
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
        let name: String = name.trim().chars().take(200).collect();
        let id: i64 = self.db().query_row(
            "INSERT INTO mail_groups (address, name, kind, who, mailbox_id, library_id, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![&address, if name.is_empty() { address.clone() } else { name }, kind, who, mailbox, library, now()],
            |r| r.get(0),
        )?;
        self.group(id)?.ok_or_else(|| anyhow::anyhow!("group vanished"))
    }

    pub fn update_group(&self, id: i64, name: &str, who: &str) -> Result<()> {
        let who = if matches!(who, "anyone" | "members") { who } else { "org" };
        let name: String = name.trim().chars().take(200).collect();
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

    pub fn group_members(&self, id: i64) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT address FROM mail_group_members WHERE group_id = ?1 ORDER BY address")?;
        st.query_map([id], |r| r.get(0))
    }

    /// Replace the members; answers those added and removed.
    pub fn set_group_members(&self, id: i64, members: &[String]) -> Result<(Vec<String>, Vec<String>)> {
        let g = self.group(id)?.ok_or_else(|| anyhow::anyhow!("no such group"))?;
        let mut clean: Vec<String> = Vec::new();
        for m in members.iter().filter(|m| !m.trim().is_empty()) {
            let Some(a) = clean_address(m) else { bail!("“{}” isn't an email address.", m.trim()) };
            if a == g.address {
                bail!("A group can't be a member of itself.");
            }
            if !clean.contains(&a) {
                clean.push(a);
            }
        }
        if clean.len() > MAX_MEMBERS {
            bail!("A group has at most {MAX_MEMBERS} members.");
        }
        let before = self.group_members(id)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM mail_group_members WHERE group_id = ?1", [id])?;
        for a in &clean {
            tx.execute("INSERT INTO mail_group_members (group_id, address) VALUES (?1, ?2)", params![id, a])?;
        }
        tx.commit()?;
        let added = clean.iter().filter(|a| !before.contains(a)).cloned().collect();
        let removed = before.into_iter().filter(|a| !clean.contains(a)).collect();
        Ok((added, removed))
    }

    pub fn delete_group(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM mail_group_members WHERE group_id = ?1", [id])?;
        tx.execute("DELETE FROM mail_groups WHERE id = ?1", [id])?;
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
    }
}
