//! Global address list: all mailboxes of the server.

use crate::app::Shared;
use crate::store::User;

/// Mailboxes whose name or address contains every word of `query`.
/// Accounts hidden from the address list are left out.
pub fn search(app: &Shared, query: &str, limit: usize) -> Vec<User> {
    matching(&listed(app), query, limit)
}

/// The address list: all accounts that aren't hidden from it, by name.
pub fn listed(app: &Shared) -> Vec<User> {
    let mut all: Vec<User> = app.store.users().unwrap_or_default().into_iter().filter(|u| u.enabled && !u.hidden).collect();
    all.sort_by_cached_key(|a| a.name.to_lowercase());
    all
}

/// Those of the address list whose name or address contains every word of
/// `query`.
pub fn matching(list: &[User], query: &str, limit: usize) -> Vec<User> {
    let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
    let found = list.iter().filter(|u| {
        let hay = format!("{} {}", u.name.to_lowercase(), u.email);
        !words.is_empty() && words.iter().all(|w| hay.contains(w.as_str()))
    });
    found.take(limit).cloned().collect()
}

/// Exact match on an address (mailbox or alias).
pub fn resolve(app: &Shared, address: &str) -> Option<User> {
    app.store.user_of_address(address).ok().flatten()
}

/// First and last name guessed from a display name.
pub fn split_name(name: &str) -> (String, String) {
    match name.trim().rsplit_once(' ') {
        Some((f, l)) => (f.to_string(), l.to_string()),
        None => (String::new(), name.trim().to_string()),
    }
}

/// Work details an account shows in the organization directory. Everyone
/// edits their own in Settings; the admin center can edit anyone's.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Profile {
    pub title: String,
    pub department: String,
    pub office: String,
    pub phone: String,
    pub mobile: String,
    /// The manager's current primary address. Saved, it may also be an
    /// alias or the account id; the manager is kept by account, so it stays
    /// right when their primary address changes.
    pub manager: String,
    /// The manager's account id (0: none, or an address of no account).
    #[serde(rename = "managerId")]
    pub manager_id: i64,
}

impl Profile {
    /// Every field on one line, at most 120 characters.
    pub fn cleaned(mut self) -> Profile {
        for f in [&mut self.title, &mut self.department, &mut self.office, &mut self.phone, &mut self.mobile, &mut self.manager] {
            *f = crate::store::shown_name(f).chars().take(120).collect::<String>().trim_end().to_string();
        }
        self.manager = self.manager.to_lowercase();
        self
    }
}

fn profile_from_row(r: &crate::db::Row) -> anyhow::Result<Profile> {
    Ok(Profile { title: r.get(0)?, department: r.get(1)?, office: r.get(2)?, phone: r.get(3)?, mobile: r.get(4)?, manager: r.get(5)?, manager_id: r.get(6)? })
}

/// Profile columns, with the manager's address taken from their account
/// (so it follows a new primary address). A manager whose account is gone
/// reads as none.
const PROFILE_COLUMNS: &str = "p.title, p.department, p.office, p.phone, p.mobile, \
    CASE WHEN p.manager_id <> 0 THEN COALESCE(m.email, '') ELSE p.manager END, \
    CASE WHEN p.manager_id <> 0 AND m.id IS NULL THEN 0 ELSE p.manager_id END";
const PROFILE_FROM: &str = "user_profiles p LEFT JOIN users m ON m.id = p.manager_id";

impl crate::store::Store {
    pub fn profile(&self, user_id: i64) -> anyhow::Result<Profile> {
        use crate::db::OptionalExtension;
        Ok(self
            .db_read()
            .query_row(&format!("SELECT {PROFILE_COLUMNS} FROM {PROFILE_FROM} WHERE p.user_id = ?1"), [user_id], profile_from_row)
            .optional()?
            .unwrap_or_default())
    }

    /// The account a manager entry names: an account id, or an address
    /// (primary or alias, not a catch-all) of an account. `manager_id`
    /// wins over `manager` when both are given.
    pub fn manager_account(&self, p: &Profile) -> anyhow::Result<Option<i64>> {
        if p.manager_id > 0 {
            return Ok(self.user(p.manager_id)?.map(|u| u.id));
        }
        let m = p.manager.trim();
        if m.is_empty() {
            return Ok(None);
        }
        if let Ok(id) = m.parse::<i64>() {
            return Ok(self.user(id)?.map(|u| u.id));
        }
        Ok(self.resolve_address(m)?.filter(|(_, exact)| *exact).map(|(id, _)| id))
    }

    /// Saves a profile. The manager is linked to their account when the
    /// entry names one; an address of no account is kept as text.
    pub fn set_profile(&self, user_id: i64, p: &Profile) -> anyhow::Result<()> {
        let manager_id = self.manager_account(p)?.unwrap_or(0);
        let manager = match manager_id {
            0 => p.manager.trim().to_lowercase(),
            id => self.user(id)?.map(|u| u.email).unwrap_or_default(),
        };
        self.db().execute(
            "INSERT INTO user_profiles (user_id, title, department, office, phone, mobile, manager, manager_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT (user_id) DO UPDATE SET title = excluded.title, department = excluded.department, office = excluded.office, \
             phone = excluded.phone, mobile = excluded.mobile, manager = excluded.manager, manager_id = excluded.manager_id",
            crate::db::params![user_id, &p.title, &p.department, &p.office, &p.phone, &p.mobile, &manager, manager_id],
        )?;
        Ok(())
    }

    /// Links managers saved as an address (before managers were kept by
    /// account) to the account that address belongs to. Runs at every
    /// start; only rows not linked yet are looked at.
    pub fn link_managers(&self) -> anyhow::Result<()> {
        let rows: Vec<(i64, String)> = {
            let db = self.db_read();
            let st = db.prepare("SELECT user_id, manager FROM user_profiles WHERE manager_id = 0 AND manager <> ''")?;
            st.query_map(crate::db::params![], |r| Ok((r.get(0)?, r.get(1)?)))?
        };
        for (user_id, manager) in rows {
            if let Some((id, true)) = self.resolve_address(&manager)?
                && id != user_id
            {
                self.db().execute("UPDATE user_profiles SET manager_id = ?1 WHERE user_id = ?2", crate::db::params![id, user_id])?;
            }
        }
        Ok(())
    }

    /// The stored profiles of these accounts, keyed by account id.
    pub fn profiles_of(&self, ids: &[i64]) -> anyhow::Result<std::collections::HashMap<i64, Profile>> {
        let mut all = std::collections::HashMap::new();
        for some in ids.chunks(500) {
            let sql = format!("SELECT {PROFILE_COLUMNS}, p.user_id FROM {PROFILE_FROM} WHERE p.user_id IN ({})", crate::store::sql_list(some));
            all.extend(self.db_read().query_all(&sql, crate::db::params![], |r| Ok((r.get(7)?, profile_from_row(r)?)))?);
        }
        Ok(all)
    }

    /// Every stored profile, keyed by account id.
    pub fn profiles(&self) -> anyhow::Result<std::collections::HashMap<i64, Profile>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {PROFILE_COLUMNS}, p.user_id FROM {PROFILE_FROM}"))?;
        let rows: Vec<(i64, Profile)> = st.query_map(crate::db::params![], |r| Ok((r.get(7)?, profile_from_row(r)?)))?;
        Ok(rows.into_iter().collect())
    }
}

/// The organization directory: every enabled account with its profile, sorted
/// by name. Rooms and shared mailboxes are included and marked by `kind`.
/// Accounts hidden from the address list are left out, except the viewer's
/// own (the web app looks up its own profile there).
pub fn listing(app: &Shared, viewer: i64) -> Vec<serde_json::Value> {
    let profiles = app.store.profiles().unwrap_or_default();
    let mut users: Vec<User> = app.store.users().unwrap_or_default().into_iter().filter(|u| u.enabled && (!u.hidden || u.id == viewer)).collect();
    users.sort_by_key(|u| (u.name.to_lowercase(), u.email.clone()));
    users
        .iter()
        .map(|u| {
            let p = profiles.get(&u.id).cloned().unwrap_or_default();
            serde_json::json!({
                "id": u.id, "name": u.name, "email": u.email, "kind": u.kind,
                "avatar": app.store.avatar_updated(u.id).ok().flatten(),
                "title": p.title, "department": p.department, "office": p.office,
                "phone": p.phone, "mobile": p.mobile, "manager": p.manager, "managerId": p.manager_id,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    #[test]
    fn profiles_round_trip_and_fill_the_listing() {
        let (app, user) = App::test();
        assert_eq!(app.store.profile(user.id).unwrap(), Profile::default());
        let p = Profile { title: "  Engineer ".into(), department: "IT".into(), manager: "Boss@Example.com".into(), ..Default::default() }.cleaned();
        app.store.set_profile(user.id, &p).unwrap();
        let again = Profile { phone: "+49 1".into(), ..p.clone() };
        app.store.set_profile(user.id, &again).unwrap();
        assert_eq!(app.store.profile(user.id).unwrap(), again);
        assert_eq!(again.title, "Engineer");
        assert_eq!(again.manager, "boss@example.com");

        let off = app.store.create_user("off@example.com", "Off", "pw", "user").unwrap();
        app.store.update_user(off.id, None, None, None, Some(false)).unwrap();
        let list = listing(&app, user.id);
        assert!(list.iter().all(|v| v["email"] != "off@example.com"));
        let me = list.iter().find(|v| v["id"] == user.id).unwrap();
        assert_eq!(me["department"], "IT");
        assert_eq!(me["phone"], "+49 1");
    }

    #[test]
    fn hidden_accounts_stay_out_of_search_and_listing() {
        let (app, user) = App::test();
        let bot = app.store.create_user("archive@example.com", "Archive", "pw", "user").unwrap();
        assert!(search(&app, "archive", 10).iter().any(|u| u.id == bot.id));
        app.store.set_hidden(bot.id, true).unwrap();
        assert!(app.store.user(bot.id).unwrap().unwrap().hidden);
        assert!(search(&app, "archive", 10).is_empty());
        assert!(listing(&app, user.id).iter().all(|v| v["id"] != bot.id));
        // The account itself still sees its own entry; its address still resolves.
        assert!(listing(&app, bot.id).iter().any(|v| v["id"] == bot.id));
        assert_eq!(resolve(&app, "archive@example.com").map(|u| u.id), Some(bot.id));
        app.store.set_hidden(bot.id, false).unwrap();
        assert!(listing(&app, user.id).iter().any(|v| v["id"] == bot.id));
    }

    #[test]
    fn the_manager_follows_a_new_primary_address() {
        let (app, user) = App::test();
        let boss = app.store.create_user("boss@example.com", "Boss", "pw", "user").unwrap();
        app.store.add_alias("chef@example.com", boss.id).unwrap();
        // Chosen by alias: kept by account, shown by primary address.
        app.store.set_profile(user.id, &Profile { manager: "Chef@Example.com".into(), ..Default::default() }.cleaned()).unwrap();
        let p = app.store.profile(user.id).unwrap();
        assert_eq!((p.manager.as_str(), p.manager_id), ("boss@example.com", boss.id));
        app.store.set_primary_address(boss.id, "chef@example.com").unwrap();
        assert_eq!(app.store.profile(user.id).unwrap().manager, "chef@example.com");
        assert_eq!(listing(&app, user.id).iter().find(|v| v["id"] == user.id).unwrap()["managerId"], boss.id);
        // By id; and an address of no account stays text.
        app.store.set_profile(user.id, &Profile { manager_id: boss.id, ..Default::default() }).unwrap();
        assert_eq!(app.store.profile(user.id).unwrap().manager, "chef@example.com");
        app.store.set_profile(user.id, &Profile { manager: "extern@other.org".into(), ..Default::default() }).unwrap();
        let p = app.store.profile(user.id).unwrap();
        assert_eq!((p.manager.as_str(), p.manager_id), ("extern@other.org", 0));
        // The manager's account removed: no manager.
        app.store.set_profile(user.id, &Profile { manager_id: boss.id, ..Default::default() }).unwrap();
        app.store.delete_user(boss.id).unwrap();
        let p = app.store.profile(user.id).unwrap();
        assert_eq!((p.manager.as_str(), p.manager_id), ("", 0));
    }

    #[test]
    fn managers_saved_as_addresses_are_linked_at_start() {
        let (app, user) = App::test();
        let boss = app.store.create_user("boss@example.com", "Boss", "pw", "user").unwrap();
        // As an older release stored it: the address only.
        app.store.db().execute("INSERT INTO user_profiles (user_id, manager) VALUES (?1, 'boss@example.com')", crate::db::params![user.id]).unwrap();
        assert_eq!(app.store.profile(user.id).unwrap().manager_id, 0);
        app.store.link_managers().unwrap();
        assert_eq!(app.store.profile(user.id).unwrap().manager_id, boss.id);
        app.store.set_primary_address(boss.id, { app.store.add_alias("lead@example.com", boss.id).unwrap(); "lead@example.com" }).unwrap();
        assert_eq!(app.store.profile(user.id).unwrap().manager, "lead@example.com");
    }
}
