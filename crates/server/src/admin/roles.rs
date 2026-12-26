//! Delegated administration: admin roles.
//!
//! An account with `is_admin` is an organization admin and may do everything
//! in the Admin Center. Organization admins can define roles and give them to
//! other accounts. A role grants each area of the Admin Center at a level –
//! none, view or edit – and can be limited to some mail domains: then its
//! holders see and change only mailboxes, aliases, groups, devices, queued and
//! quarantined mail and mail traffic of those domains. Areas that concern the
//! whole server (transport rules, spam filter, settings, audit log, …) can
//! only be granted by a role without a domain limit. Holding several roles
//! adds their rights up. Only organization admins manage roles and give
//! administrator rights.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::params;
use crate::store::{Store, User, now};

/// The areas a role can grant, and whether an area's objects belong to a
/// domain (so a role limited to domains can grant it).
pub const AREAS: &[(&str, bool)] = &[
    ("mailboxes", true),
    ("aliases", true),
    ("groups", true),
    ("domains", true),
    ("traffic", true),
    ("queue", true),
    ("quarantine", true),
    ("devices", true),
    ("rules", false),
    ("spam", false),
    ("labels", false),
    ("smime", false),
    ("settings", false),
    ("audit", false),
    ("ediscovery", false),
];

pub fn scoped_area(area: &str) -> bool {
    AREAS.iter().any(|(a, s)| *a == area && *s)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    View,
    Edit,
}

impl Level {
    pub fn parse(s: &str) -> Level {
        match s {
            "edit" => Level::Edit,
            "view" => Level::View,
            _ => Level::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Level::None => "none",
            Level::View => "view",
            Level::Edit => "edit",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Role {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Area → `view` or `edit` (missing: none).
    #[serde(default)]
    pub permissions: BTreeMap<String, String>,
    /// Mail domains the role is limited to; empty: all.
    #[serde(default)]
    pub domains: Vec<String>,
    /// Holders' addresses.
    #[serde(default)]
    pub members: Vec<String>,
}

impl Role {
    pub fn level(&self, area: &str) -> Level {
        let l = self.permissions.get(area).map(|s| Level::parse(s)).unwrap_or(Level::None);
        // A role limited to domains doesn't reach areas of the whole server.
        if !self.domains.is_empty() && !scoped_area(area) { Level::None } else { l }
    }

    /// Checked and normalized for saving.
    fn clean(mut self, store: &Store) -> Result<Role> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            bail!("Give the role a name.");
        }
        self.description = self.description.trim().to_string();
        let limited = !self.domains.is_empty();
        self.permissions.retain(|a, l| AREAS.iter().any(|(x, _)| x == a) && Level::parse(l) != Level::None && !(limited && !scoped_area(a)));
        let known = store.domains()?;
        let mut domains = Vec::new();
        for d in self.domains {
            let d = d.trim().trim_end_matches('.').to_ascii_lowercase();
            if d.is_empty() || domains.contains(&d) {
                continue;
            }
            if !known.contains(&d) {
                bail!("{d} is not a domain of this server.");
            }
            domains.push(d);
        }
        self.domains = domains;
        Ok(self)
    }
}

impl Store {
    /// All roles with their holders.
    pub fn admin_roles(&self) -> Result<Vec<Role>> {
        let db = self.db_read();
        let mut roles = db.query_all("SELECT id, name, description, permissions, domains FROM admin_roles ORDER BY name, id", params![], |r| {
            // No domains means all of them, so a list that can't be read
            // leaves the role without rights.
            let domains: Option<Vec<String>> = serde_json::from_str(&r.get::<_, String>(4)?).ok();
            let permissions = if domains.is_some() { serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default() } else { BTreeMap::new() };
            Ok(Role { id: r.get(0)?, name: r.get(1)?, description: r.get(2)?, permissions, domains: domains.unwrap_or_default(), members: Vec::new() })
        })?;
        let members = db.query_all(
            "SELECT m.role_id, u.email FROM admin_role_members m JOIN users u ON u.id = m.user_id ORDER BY u.email",
            params![],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?;
        for (role, email) in members {
            if let Some(r) = roles.iter_mut().find(|r| r.id == role) {
                r.members.push(email);
            }
        }
        Ok(roles)
    }

    /// The roles an account holds.
    pub fn admin_roles_of(&self, user_id: i64) -> Result<Vec<Role>> {
        let ids = self.db_read().query_all("SELECT role_id FROM admin_role_members WHERE user_id = ?1", params![user_id], |r| r.get::<_, i64>(0))?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.admin_roles()?.into_iter().filter(|r| ids.contains(&r.id)).collect())
    }

    /// Create (`role.id == 0`) or replace a role and its holders.
    pub fn save_admin_role(&self, role: Role) -> Result<Role> {
        let role = role.clean(self)?;
        let mut ids = Vec::new();
        for m in &role.members {
            let m = m.trim();
            if m.is_empty() {
                continue;
            }
            let Some(u) = self.user_by_email(m)? else { bail!("{m} is not an account of this server.") };
            if u.kind != "user" {
                bail!("{m} is not a person's account.");
            }
            if !ids.contains(&u.id) {
                ids.push(u.id);
            }
        }
        let permissions = serde_json::to_string(&role.permissions)?;
        let domains = serde_json::to_string(&role.domains)?;
        let db = self.db();
        let id = if role.id > 0 {
            if db.execute("UPDATE admin_roles SET name = ?1, description = ?2, permissions = ?3, domains = ?4 WHERE id = ?5", params![role.name.clone(), role.description.clone(), permissions, domains, role.id])? == 0 {
                bail!("The role no longer exists.");
            }
            role.id
        } else {
            db.query_one(
                "INSERT INTO admin_roles (name, description, permissions, domains, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
                params![role.name.clone(), role.description.clone(), permissions, domains, now()],
                |r| r.get::<_, i64>(0),
            )?
        };
        db.execute("DELETE FROM admin_role_members WHERE role_id = ?1", params![id])?;
        for uid in ids {
            db.execute("INSERT INTO admin_role_members (role_id, user_id) VALUES (?1, ?2)", params![id, uid])?;
        }
        drop(db);
        Ok(self.admin_roles()?.into_iter().find(|r| r.id == id).unwrap_or_default())
    }

    pub fn delete_admin_role(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM admin_role_members WHERE role_id = ?1", params![id])?;
        db.execute("DELETE FROM admin_roles WHERE id = ?1", params![id])?;
        Ok(())
    }
}

/// What a signed-in admin may do.
#[derive(Debug, Clone, Default)]
pub struct Access {
    /// An organization admin: everything.
    pub org: bool,
    pub roles: Vec<Role>,
}

impl Access {
    pub fn of(store: &Store, user: &User) -> Access {
        Access::read(store, user).unwrap_or(Access { org: false, roles: Vec::new() })
    }

    /// The same, saying so when the roles can't be read (where no roles
    /// would mean fewer checks, not fewer rights).
    pub fn read(store: &Store, user: &User) -> Result<Access> {
        Ok(Access { org: user.is_admin, roles: if user.is_admin { Vec::new() } else { store.admin_roles_of(user.id)? } })
    }

    /// Whether the account may use the Admin Center at all.
    pub fn any(&self) -> bool {
        self.org || self.roles.iter().any(|r| AREAS.iter().any(|(a, _)| r.level(a) > Level::None))
    }

    /// The highest level any role grants for `area`.
    pub fn level(&self, area: &str) -> Level {
        if self.org {
            return Level::Edit;
        }
        self.roles.iter().map(|r| r.level(area)).max().unwrap_or(Level::None)
    }

    /// `area` at `need`, for at least some domains.
    pub fn can(&self, area: &str, need: Level) -> bool {
        self.level(area) >= need
    }

    /// `area` at `need` for everything (not limited to domains).
    pub fn global(&self, area: &str, need: Level) -> bool {
        self.org || self.roles.iter().any(|r| r.domains.is_empty() && r.level(area) >= need)
    }

    /// The domains `area` is granted at `need` for; `None`: all.
    pub fn domains(&self, area: &str, need: Level) -> Option<Vec<String>> {
        if self.global(area, need) {
            return None;
        }
        let mut out: Vec<String> = Vec::new();
        for r in self.roles.iter().filter(|r| r.level(area) >= need) {
            for d in &r.domains {
                if !out.contains(d) {
                    out.push(d.clone());
                }
            }
        }
        Some(out)
    }

    /// Whether an object of `domain` may be seen (`View`) or changed (`Edit`) in `area`.
    pub fn domain_ok(&self, area: &str, need: Level, domain: &str) -> bool {
        match self.domains(area, need) {
            None => true,
            Some(list) => list.iter().any(|d| d.eq_ignore_ascii_case(domain)),
        }
    }

    /// Whether an address's domain may be seen or changed in `area`.
    pub fn address_ok(&self, area: &str, need: Level, address: &str) -> bool {
        let domain = address.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
        self.domain_ok(area, need, domain)
    }

    /// For the Admin Center page: the level of every area and the domains
    /// the admin is limited to (`null`: none).
    pub fn to_json(&self) -> Value {
        let areas: serde_json::Map<String, Value> = AREAS.iter().map(|(a, _)| (a.to_string(), json!(self.level(a).as_str()))).collect();
        let limited: Option<Vec<String>> = if self.org || self.roles.iter().any(|r| r.domains.is_empty()) {
            None
        } else {
            let mut all: Vec<String> = self.roles.iter().flat_map(|r| r.domains.clone()).collect();
            all.sort();
            all.dedup();
            Some(all)
        };
        json!({ "orgAdmin": self.org, "areas": areas, "domains": limited })
    }
}

/// The Admin Center area of an API path (its first segment), `None` for
/// what every admin may use. `Some("roles")` is for organization admins only.
pub fn area_of(first: &str) -> Option<&'static str> {
    Some(match first {
        "mailboxes" | "permissions" => "mailboxes",
        "aliases" => "aliases",
        "groups" => "groups",
        "domains" => "domains",
        "mailflow" => "traffic",
        "queue" => "queue",
        "quarantine" => "quarantine",
        "devices" | "clients" | "client-releases" => "devices",
        "transport-rules" | "transport-rules-test" => "rules",
        "spam" => "spam",
        "labels" => "labels",
        "smime-crls" | "smime-ocsp" | "smime-roots" => "smime",
        "settings" | "health" | "updates" | "ldap" | "scim" | "antivirus" | "services" | "features" | "config" | "signin-rules" => "settings",
        "audit" => "audit",
        "ediscovery" => "ediscovery",
        "roles" => "roles",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_grant_by_area_and_domain() {
        let (store, admin) = crate::store::test_store();
        store.add_domain("other.org").unwrap();
        let anna = store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let role = store
            .save_admin_role(Role {
                name: " Helpdesk ".into(),
                permissions: [("mailboxes".to_string(), "edit".to_string()), ("traffic".into(), "view".into()), ("spam".into(), "edit".into())].into(),
                domains: vec!["Other.org".into()],
                members: vec!["anna@example.com".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(role.name, "Helpdesk");
        assert_eq!(role.domains, vec!["other.org".to_string()]);
        // Spam is for the whole server: dropped from a role limited to domains.
        assert!(!role.permissions.contains_key("spam"));
        assert_eq!(role.members, vec!["anna@example.com".to_string()]);

        let a = Access::of(&store, &store.user(anna.id).unwrap().unwrap());
        assert!(a.any() && !a.org);
        assert!(a.can("mailboxes", Level::Edit));
        assert!(a.can("traffic", Level::View) && !a.can("traffic", Level::Edit));
        assert!(!a.can("groups", Level::View));
        assert!(a.address_ok("mailboxes", Level::Edit, "max@other.org"));
        assert!(!a.address_ok("mailboxes", Level::Edit, "max@example.com"));
        assert!(!a.global("mailboxes", Level::View));
        assert_eq!(a.to_json()["domains"], json!(["other.org"]));

        store.update_user(admin.id, None, None, Some(true), None).unwrap();
        let org = Access::of(&store, &store.user(admin.id).unwrap().unwrap());
        assert!(org.org && org.global("spam", Level::Edit) && org.domains("mailboxes", Level::Edit).is_none());

        assert!(store.save_admin_role(Role { name: "X".into(), domains: vec!["nope.example".into()], ..Default::default() }).is_err());
        // Domains that can't be read don't make it a role for all of them.
        store.db().execute("UPDATE admin_roles SET domains = 'other.org' WHERE id = ?1", params![role.id]).unwrap();
        assert!(!Access::of(&store, &store.user(anna.id).unwrap().unwrap()).any());
        store.delete_admin_role(role.id).unwrap();
        assert!(!Access::of(&store, &store.user(anna.id).unwrap().unwrap()).any());
    }

    #[test]
    fn paths_map_to_areas() {
        assert_eq!(area_of("mailflow"), Some("traffic"));
        assert_eq!(area_of("ldap"), Some("settings"));
        assert_eq!(area_of("updates"), Some("settings"));
        assert_eq!(area_of("overview"), None);
    }
}
