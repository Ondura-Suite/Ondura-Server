//! Sign-in rules: from which networks an account may sign in, whether it
//! needs two-step sign-in, and whether its mail apps need app passwords.
//! Set per account in the Admin Center, or once
//! for all accounts (the rule of account 0); an account's own rule replaces
//! the general one (table `signin_rules`).
//!
//! - **Networks** (IPv4/IPv6 addresses or CIDR ranges): sign-ins from
//!   elsewhere are refused — browser, passkey, single sign-on, mail apps and
//!   app passwords alike.
//! - **Two-step required**: an account without an authenticator app or a
//!   passkey can sign in to the web app only to set one up (everything else
//!   answers `403` with `setup2fa`), the Admin Center refuses it, and mail
//!   apps then need app passwords (the account password isn't accepted
//!   there).
//! - **App passwords required**: mail and sync apps (IMAP, SMTP, Exchange,
//!   ActiveSync, Nextcloud, the Ondura apps) sign in with app passwords
//!   only, also where two-step sign-in is not asked for. The account
//!   password then opens the web app and nothing else.

use std::net::IpAddr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::db::{OptionalExtension, params};
use crate::store::Store;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Rule {
    pub networks: Vec<String>,
    pub two_step: bool,
    pub app_passwords: bool,
}

/// What has to come with the account password at a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordStep {
    /// Nothing: the password signs in.
    Enough,
    /// A code from the authenticator app (or a recovery code).
    Code,
    /// Two-step sign-in is required and the account's second step is a
    /// passkey: it signs in with that, the password alone isn't accepted.
    Passkey,
    /// Two-step sign-in is required and not set up yet: the web app lets
    /// the account in to set it up and nothing else.
    SetUp,
}

/// An address or range as (network bytes, prefix length).
fn parse_net(s: &str) -> Option<(IpAddr, u8)> {
    let s = s.trim();
    let (a, p) = match s.split_once('/') {
        Some((a, p)) => (a, Some(p.parse::<u8>().ok()?)),
        None => (s, None),
    };
    let ip: IpAddr = a.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let p = p.unwrap_or(max);
    (p <= max).then_some((ip, p))
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v) => u32::from(v) as u128,
        IpAddr::V6(v) => u128::from(v),
    }
}

/// Whether `ip` is in `net` (an IPv4-mapped IPv6 address counts as IPv4).
pub fn in_net(ip: IpAddr, net: &str) -> bool {
    let Some((n, p)) = parse_net(net) else { return false };
    let ip = match ip {
        IpAddr::V6(v) => v.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v => v,
    };
    if ip.is_ipv4() != n.is_ipv4() {
        return false;
    }
    let width = if ip.is_ipv4() { 32 } else { 128 };
    if p == 0 {
        return true;
    }
    let shift = width - p as u32;
    (bits(ip) >> shift) == (bits(n) >> shift)
}

impl Rule {
    pub fn clean(mut self) -> Result<Rule> {
        let mut nets = Vec::new();
        for n in &self.networks {
            let n = n.trim();
            if n.is_empty() {
                continue;
            }
            if parse_net(n).is_none() {
                bail!("{n} is not an address or range (like 192.168.0.0/16).");
            }
            nets.push(n.to_string());
        }
        if nets.len() > 100 {
            bail!("At most 100 networks.");
        }
        self.networks = nets;
        Ok(self)
    }

    pub fn allows(&self, ip: Option<IpAddr>) -> bool {
        match ip {
            Some(ip) => self.networks.is_empty() || self.networks.iter().any(|n| in_net(ip, n)),
            None => true,
        }
    }
}

impl Store {
    /// The rule set for an account itself (0: the one for all).
    pub fn signin_rule(&self, user_id: i64) -> Result<Option<Rule>> {
        let raw: Option<String> = self.db_read().query_row("SELECT spec FROM signin_rules WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()?;
        // One that can't be read is not the same as none.
        Ok(raw.map(|r| serde_json::from_str(&r)).transpose()?)
    }

    pub fn set_signin_rule(&self, user_id: i64, rule: Option<&Rule>) -> Result<()> {
        match rule {
            Some(r) => self.db().execute(
                "INSERT INTO signin_rules (user_id, spec) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET spec = excluded.spec",
                params![user_id, serde_json::to_string(r)?],
            )?,
            None => self.db().execute("DELETE FROM signin_rules WHERE user_id = ?1", [user_id])?,
        };
        crate::auth::forget(user_id);
        Ok(())
    }

    /// The rule that applies to an account.
    ///
    /// Administrators always need two-step sign-in, whatever the rules say:
    /// the Admin Center reaches every mailbox and setting, so its accounts
    /// must not hang on a password alone.
    pub fn effective_signin_rule(&self, user_id: i64) -> Result<Rule> {
        let mut rule = match self.signin_rule(user_id)? {
            Some(r) => r,
            None => self.signin_rule(0)?.unwrap_or_default(),
        };
        if !rule.two_step && self.is_administrator(user_id)? {
            rule.two_step = true;
        }
        Ok(rule)
    }

    /// An organization admin, or an account with an admin role that grants
    /// something.
    pub fn is_administrator(&self, user_id: i64) -> Result<bool> {
        let Some(user) = self.user(user_id)? else { return Ok(false) };
        Ok(crate::admin::roles::Access::read(self, &user)?.any())
    }

    /// Whether the account has a second step (authenticator app or passkey).
    pub fn has_two_step(&self, user_id: i64) -> Result<bool> {
        Ok(self.totp_enabled(user_id)? || !self.passkeys_of(user_id)?.is_empty())
    }

    /// Whether mail and sync apps may sign in to the account with an app
    /// password only. That is so wherever the account password alone no
    /// longer opens the web app (an authenticator app is set up, or a rule
    /// asks for two-step sign-in): an app cannot be asked for the second
    /// step, so the password would otherwise still open the mailbox. And
    /// for everyone whose rule asks for it or who chose it in the settings.
    pub fn apps_need_app_password(&self, user_id: i64) -> Result<bool> {
        Ok(self.password_step(user_id)? != PasswordStep::Enough || self.app_passwords_by_rule(user_id)? || self.settings(user_id)?.app_passwords_only)
    }

    /// Whether the account's sign-in rule asks for app passwords in apps.
    pub fn app_passwords_by_rule(&self, user_id: i64) -> Result<bool> {
        Ok(self.effective_signin_rule(user_id)?.app_passwords)
    }

    /// What a sign-in with the account password still needs. An error when
    /// that can't be told: a passkey that isn't found because of it would
    /// make the password alone enough.
    pub fn password_step(&self, user_id: i64) -> Result<PasswordStep> {
        if self.totp_enabled(user_id)? {
            return Ok(PasswordStep::Code);
        }
        if !self.effective_signin_rule(user_id)?.two_step {
            return Ok(PasswordStep::Enough);
        }
        Ok(if self.passkeys_of(user_id)?.is_empty() { PasswordStep::SetUp } else { PasswordStep::Passkey })
    }

    /// Whether the account must set up two-step sign-in before anything else.
    pub fn must_set_up_two_step(&self, user_id: i64) -> Result<bool> {
        Ok(self.effective_signin_rule(user_id)?.two_step && !self.has_two_step(user_id)?)
    }
}

/// Whether the account may sign in from `ip`.
pub fn allowed_from(store: &Store, user_id: i64, ip: Option<IpAddr>) -> Result<bool> {
    Ok(store.effective_signin_rule(user_id)?.allows(ip))
}

/// Web app calls an account that must set up two-step sign-in may still make.
pub fn setup_path(api: &str) -> bool {
    matches!(api, "/me" | "/logout" | "/settings" | "/security/2fa" | "/security/2fa/begin" | "/security/2fa/enable") || api.starts_with("/passkeys")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_and_rules() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(in_net(ip("192.168.4.7"), "192.168.0.0/16"));
        assert!(!in_net(ip("192.169.4.7"), "192.168.0.0/16"));
        assert!(in_net(ip("10.1.2.3"), "10.1.2.3"));
        assert!(in_net(ip("::ffff:10.1.2.3"), "10.0.0.0/8"));
        assert!(in_net(ip("2001:db8::1"), "2001:db8::/32"));
        assert!(!in_net(ip("2001:db9::1"), "2001:db8::/32"));
        assert!(in_net(ip("8.8.8.8"), "0.0.0.0/0"));
        assert!(Rule { networks: vec!["10.0.0.0/33".into()], ..Rule::default() }.clean().is_err());
        let (s, u) = crate::store::test_store();
        assert!(allowed_from(&s, u.id, Some(ip("1.2.3.4"))).unwrap());
        s.set_signin_rule(0, Some(&Rule { networks: vec!["10.0.0.0/8".into()], two_step: true, ..Rule::default() })).unwrap();
        assert!(!allowed_from(&s, u.id, Some(ip("1.2.3.4"))).unwrap());
        assert!(allowed_from(&s, u.id, Some(ip("10.9.9.9"))).unwrap());
        assert!(allowed_from(&s, u.id, None).unwrap());
        assert!(s.must_set_up_two_step(u.id).unwrap());
        assert_eq!(s.password_step(u.id).unwrap(), PasswordStep::SetUp);
        // The account's own rule replaces the general one.
        s.set_signin_rule(u.id, Some(&Rule::default())).unwrap();
        assert!(allowed_from(&s, u.id, Some(ip("1.2.3.4"))).unwrap());
        assert!(!s.must_set_up_two_step(u.id).unwrap());
        assert_eq!(s.password_step(u.id).unwrap(), PasswordStep::Enough);
        assert!(setup_path("/security/2fa/begin") && setup_path("/passkeys/register") && !setup_path("/messages"));
    }

    /// While the database can't answer, a sign-in is neither let through nor
    /// refused: a passkey that isn't found because of it would make the
    /// password alone enough.
    #[test]
    fn what_cannot_be_looked_up_is_no_yes_and_no_no() {
        use crate::auth::{LoginError, login_app, login_connection};
        let (s, u) = crate::store::test_store();
        let inside = Some("10.1.1.1".parse().unwrap());
        let app = s.create_mail_app_password(u.id, "Outlook").unwrap();
        let (_, by_password) = login_connection(&s, &u.email, "secret", inside).unwrap();
        let (_, by_app) = login_connection(&s, &u.email, &app, inside).unwrap();
        for table in ["users", "totp", "signin_rules", "app_passwords"] {
            let away = s.take_away(table);
            for standing in [&by_password, &by_app] {
                let still = standing.user(&s);
                // An app password doesn't ask for a second step.
                assert!(still.is_err() || matches!(still, Ok(Some(_))), "{table}");
            }
            drop(away);
        }
        assert!(by_password.user(&s).unwrap().is_some() && by_app.user(&s).unwrap().is_some());
        s.set_signin_rule(u.id, Some(&Rule { two_step: true, networks: vec!["10.0.0.0/8".into()], ..Rule::default() })).unwrap();
        s.db().execute("INSERT INTO passkeys (user_id, cred_id, rp_id, cose, sign_count, name, created, last_used) VALUES (?1, 'a', 'example.com', '', 0, 'Key', 0, 0)", [u.id]).unwrap();
        assert_eq!(s.password_step(u.id).unwrap(), PasswordStep::Passkey);
        // Often enough to lock the account, if these counted as wrong guesses.
        for table in ["passkeys", "signin_rules", "totp", "users", "passkeys", "signin_rules", "totp", "users"] {
            let away = s.take_away(table);
            assert!(s.password_step(u.id).is_err() || table == "users", "{table}");
            let refused = login_app(&s, &u.email, "secret", inside);
            assert!(matches!(&refused, Err(LoginError::Internal(_))) && refused.unwrap_err().later().is_some(), "{table}");
            drop(away);
        }
        assert!(matches!(login_app(&s, &u.email, "secret", inside), Err(LoginError::AppPasswordNeeded)));
        assert!(login_app(&s, &u.email, &app, inside).is_ok());
        // Nor is a rule that can't be read the same as none.
        s.db().execute("UPDATE signin_rules SET spec = '{' WHERE user_id = ?1", [u.id]).unwrap();
        assert!(allowed_from(&s, u.id, Some("192.0.2.1".parse().unwrap())).is_err());
        assert!(matches!(login_app(&s, &u.email, &app, inside), Err(LoginError::Internal(_))));
    }

    #[test]
    fn a_rule_can_ask_for_app_passwords_alone() {
        use crate::auth::{LoginError, login, login_app};
        let (s, u) = crate::store::test_store();
        let app = s.create_mail_app_password(u.id, "Outlook").unwrap();
        // Without a rule the account password signs in to mail apps.
        assert!(!s.apps_need_app_password(u.id).unwrap());
        assert!(login_app(&s, &u.email, "secret", None).is_ok());
        // Rules stored before the option existed read as "not asked".
        s.db().execute("INSERT INTO signin_rules (user_id, spec) VALUES (?1, ?2)", params![0i64, r#"{"networks":[],"twoStep":false}"#]).unwrap();
        assert!(!s.apps_need_app_password(u.id).unwrap());
        // Asked for all: apps take app passwords only, the web app keeps
        // the account password, and no second step is forced.
        s.set_signin_rule(0, Some(&Rule { app_passwords: true, ..Rule::default() })).unwrap();
        assert!(s.apps_need_app_password(u.id).unwrap() && s.app_passwords_by_rule(u.id).unwrap());
        assert!(matches!(login_app(&s, &u.email, "secret", None), Err(LoginError::AppPasswordNeeded)));
        assert!(matches!(login_app(&s, &u.email, "wrong", None), Err(LoginError::Invalid)));
        assert!(login_app(&s, &u.email, &app, None).is_ok());
        assert!(login(&s, &u.email, "secret", None).is_ok());
        assert_eq!(s.password_step(u.id).unwrap(), PasswordStep::Enough);
        // The account's own rule replaces the general one, both ways.
        s.set_signin_rule(u.id, Some(&Rule::default())).unwrap();
        assert!(!s.apps_need_app_password(u.id).unwrap());
        assert!(login_app(&s, &u.email, "secret", None).is_ok());
        s.set_signin_rule(0, None).unwrap();
        s.set_signin_rule(u.id, Some(&Rule { app_passwords: true, ..Rule::default() })).unwrap();
        assert!(matches!(login_app(&s, &u.email, "secret", None), Err(LoginError::AppPasswordNeeded)));
    }
}
