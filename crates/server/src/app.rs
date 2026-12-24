//! Shared state of the running server.

use std::sync::{Arc, RwLock};

use rustls::ServerConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::config::Config;
use crate::netlimit::{Pool, Turns};
use crate::store::Store;

/// Operational settings an admin can change at runtime from the Admin Center.
/// Each is an override; `None` means "use the value from the configuration
/// file". Persisted in the store's `meta` table so they survive restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activesync_provisioning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activesync_require_password: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collab_enabled: Option<bool>,
    /// How many days audit entries are kept; `0` keeps them forever.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_retention_days: Option<u32>,
    /// The name shown in place of "Ondura" (see [`crate::branding`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brand_name: Option<String>,
    /// The web app's colours for everyone who hasn't chosen their own:
    /// `""` (as the system), `light`, `dark` (see [`crate::branding::look`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_theme: Option<String>,
    /// The web app's accent colour for everyone who hasn't chosen their own
    /// (one of [`crate::i18n::ACCENTS`]; `""` is the Ondura blue).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_accent: Option<String>,
    /// How many days the mail traffic log is kept; `0` keeps it forever.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mail_log_days: Option<u32>,
    /// How long mail is kept (see [`crate::retention`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention: Option<crate::retention::Retention>,
    /// Single sign-on for the web app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oidc: Option<crate::oidc::OidcSettings>,
    /// Single sign-on with SAML 2.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saml: Option<crate::saml::SamlSettings>,
    /// STUN/TURN servers for calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ice: Option<crate::calls::IceSettings>,
    /// Virus scanning with ClamAV.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antivirus: Option<crate::antivirus::AntivirusSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scim: Option<crate::scim::ScimSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ldap: Option<crate::dirsync::LdapSettings>,
    /// Spam filter settings changed in the Admin Center; they take
    /// precedence over `[spam]` in the configuration file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spam: Option<SpamOverrides>,
    /// Features switched on or off in the Admin Center (see
    /// [`crate::features`]); features not listed follow the configuration file.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub features: std::collections::BTreeMap<String, bool>,
    /// What public share links may do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_links: Option<crate::cloud::LinkPolicy>,
    /// Working with other Ondura servers (see [`crate::federation`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub federation: Option<crate::federation::FederationSettings>,
    /// Rules for chat messages in Ondura Meet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meet: Option<crate::chat::MeetSettings>,
    /// GIFs in chats (GIPHY search).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gifs: Option<crate::chat::GifSettings>,
}

/// The spam filter settings that can be changed at runtime. Each `None`
/// keeps the value from `[spam]` in the configuration file. The rspamd URL
/// is infrastructure and stays in the file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpamOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub junk_score: Option<f64>,
    /// `Some(None)` would be ambiguous in JSON, so `0` turns the quarantine
    /// and reject thresholds off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_days: Option<u32>,
    /// `0` turns the notices off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_notice_hours: Option<u32>,
    /// `""` goes back to the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_notice_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_notice_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dnsbl: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dnsbl_reject: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_bl: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub greylisting: Option<crate::config::Greylisting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub greylist_delay: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_contacts: Option<bool>,
}

impl SpamOverrides {
    /// `self` with every field that `patch` sets replaced.
    pub fn merged(&self, patch: &SpamOverrides) -> SpamOverrides {
        SpamOverrides {
            builtin: patch.builtin.or(self.builtin),
            junk_score: patch.junk_score.or(self.junk_score),
            quarantine_score: patch.quarantine_score.or(self.quarantine_score),
            reject_score: patch.reject_score.or(self.reject_score),
            quarantine_days: patch.quarantine_days.or(self.quarantine_days),
            quarantine_notice_hours: patch.quarantine_notice_hours.or(self.quarantine_notice_hours),
            quarantine_notice_from: patch.quarantine_notice_from.clone().or_else(|| self.quarantine_notice_from.clone()),
            quarantine_notice_name: patch.quarantine_notice_name.clone().or_else(|| self.quarantine_notice_name.clone()),
            dnsbl: patch.dnsbl.clone().or_else(|| self.dnsbl.clone()),
            dnsbl_reject: patch.dnsbl_reject.clone().or_else(|| self.dnsbl_reject.clone()),
            domain_bl: patch.domain_bl.clone().or_else(|| self.domain_bl.clone()),
            greylisting: patch.greylisting.or(self.greylisting),
            greylist_delay: patch.greylist_delay.or(self.greylist_delay),
            trust_contacts: patch.trust_contacts.or(self.trust_contacts),
        }
    }

    /// Cleans the blocklist names and checks the values are sensible.
    pub fn validate(&mut self) -> anyhow::Result<()> {
        for list in [&mut self.dnsbl, &mut self.dnsbl_reject, &mut self.domain_bl].into_iter().flatten() {
            let clean: Vec<String> = list.iter().map(|z| z.trim().trim_end_matches('.').to_ascii_lowercase()).filter(|z| !z.is_empty()).collect();
            for z in &clean {
                let ok = z.contains('.') && z.len() <= 253 && z.split('.').all(|l| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
                if !ok {
                    anyhow::bail!("\"{z}\" is not a valid blocklist zone.");
                }
            }
            if clean.len() > 20 {
                anyhow::bail!("Use at most 20 blocklists.");
            }
            *list = clean;
        }
        let bad = |v: Option<f64>| v.is_some_and(|v| !v.is_finite() || !(0.0..=100.0).contains(&v));
        if bad(self.junk_score) || bad(self.quarantine_score) || bad(self.reject_score) {
            anyhow::bail!("Scores must be between 0 and 100.");
        }
        if self.junk_score.is_some_and(|v| v < 1.0) {
            anyhow::bail!("The junk score must be at least 1.");
        }
        let junk = self.junk_score.unwrap_or(crate::antispam::DEFAULT_JUNK_SCORE);
        if self.quarantine_score.is_some_and(|q| q > 0.0 && q <= junk) {
            anyhow::bail!("The quarantine score must be above the junk score.");
        }
        if self.reject_score.is_some_and(|r| r > 0.0 && r <= junk) {
            anyhow::bail!("The reject score must be above the junk score.");
        }
        if let (Some(q), Some(r)) = (self.quarantine_score, self.reject_score)
            && q > 0.0 && r > 0.0 && r <= q {
            anyhow::bail!("The reject score must be above the quarantine score.");
        }
        if self.quarantine_days.is_some_and(|d| !(1..=365).contains(&d)) {
            anyhow::bail!("Keep quarantined mail between 1 and 365 days.");
        }
        if self.quarantine_notice_hours.is_some_and(|h| h > 168) {
            anyhow::bail!("Send quarantine notices at least once a week (at most 168 hours apart).");
        }
        if let Some(a) = &mut self.quarantine_notice_from {
            *a = a.trim().to_ascii_lowercase();
            if !a.is_empty() && !crate::bookings::valid_email(a) {
                anyhow::bail!("\"{a}\" is not a valid sender address for quarantine notices.");
            }
        }
        if let Some(n) = &mut self.quarantine_notice_name {
            *n = n.trim().chars().filter(|c| !c.is_control()).take(80).collect();
        }
        if self.greylist_delay.is_some_and(|d| !(60..=3600).contains(&d)) {
            anyhow::bail!("The greylisting delay must be between 60 and 3600 seconds.");
        }
        Ok(())
    }

    /// Applies the overrides on top of the file configuration.
    pub fn apply(&self, base: &crate::config::Spam) -> crate::config::Spam {
        let off = |v: f64| if v > 0.0 { Some(v) } else { None };
        let mut s = base.clone();
        if let Some(v) = self.builtin { s.builtin = v; }
        if let Some(v) = self.junk_score { s.junk_score = Some(v); }
        if let Some(v) = self.quarantine_score { s.quarantine_score = off(v); }
        if let Some(v) = self.reject_score { s.reject_score = off(v); }
        if let Some(v) = self.quarantine_days { s.quarantine_days = Some(v); }
        if let Some(v) = self.quarantine_notice_hours { s.quarantine_notice_hours = Some(v); }
        if let Some(v) = &self.quarantine_notice_from { s.quarantine_notice_from = Some(v.clone()).filter(|v| !v.is_empty()); }
        if let Some(v) = &self.quarantine_notice_name { s.quarantine_notice_name = Some(v.clone()).filter(|v| !v.is_empty()); }
        if let Some(v) = &self.dnsbl { s.dnsbl = v.clone(); }
        if let Some(v) = &self.dnsbl_reject { s.dnsbl_reject = v.clone(); }
        if let Some(v) = &self.domain_bl { s.domain_bl = v.clone(); }
        if let Some(v) = self.greylisting { s.greylisting = v; }
        if let Some(v) = self.greylist_delay { s.greylist_delay = v; }
        if let Some(v) = self.trust_contacts { s.trust_contacts = v; }
        s
    }
}

/// The configuration, replaceable while the server runs. Reads hand out
/// `&Config` as before. A reload puts a new, leaked copy in place; the old
/// one stays valid for whoever still holds a reference (a few kilobytes per
/// reload, and reloads are rare).
pub struct LiveConfig(RwLock<&'static Config>);

impl LiveConfig {
    pub fn new(cfg: Config) -> Self {
        LiveConfig(RwLock::new(Box::leak(Box::new(cfg))))
    }

    pub(crate) fn replace(&self, cfg: Config) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Box::leak(Box::new(cfg));
    }
}

impl std::ops::Deref for LiveConfig {
    type Target = Config;
    fn deref(&self) -> &Config {
        *self.0.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a configuration reload did.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadReport {
    /// Sections whose values changed and now apply.
    pub changed: Vec<String>,
    /// Services restarted because their ports or settings changed.
    pub restarted: Vec<String>,
    /// Changes that only take effect after restarting the whole server.
    pub needs_restart: Vec<String>,
}

/// Key under which the overrides are stored in `meta`.
const SETTINGS_KEY: &str = "server_settings";

/// The passwords among them, which are sealed in the database (see
/// [`crate::secrets`]): section, field, and whether the section is off
/// without it.
const SEALED: [(&str, &str, bool); 4] = [("oidc", "clientSecret", true), ("ldap", "bindPassword", true), ("ice", "credential", false), ("gifs", "giphyKey", false)];

impl SettingsOverrides {
    /// The settings as stored.
    pub(crate) fn stored(store: &Store) -> anyhow::Result<SettingsOverrides> {
        let Some(mut raw) = store.get_meta(SETTINGS_KEY)? else { return Ok(Default::default()) };
        if let Ok(mut parts) = serde_json::from_str(&raw) {
            Self::each_password(&mut parts, |about, kept| store.unseal(about, kept))?;
            raw = parts.to_string();
        }
        crate::store::lenient(&raw, "settings of the Admin Center")
    }

    fn store(&self, store: &Store) -> anyhow::Result<()> {
        let mut parts = serde_json::to_value(self)?;
        Self::each_password(&mut parts, |about, plain| store.seal(about, plain))?;
        store.set_meta(SETTINGS_KEY, &parts.to_string())
    }

    /// Puts what `change` makes of it in the place of every password that is
    /// set.
    fn each_password(parts: &mut Value, mut change: impl FnMut(&str, &str) -> anyhow::Result<String>) -> anyhow::Result<()> {
        for (section, field, _) in SEALED {
            let Some(place) = parts.get_mut(section).and_then(|s| s.get_mut(field)) else { continue };
            if let Some(text) = place.as_str().filter(|t| !t.is_empty()) {
                *place = change(&format!("settings/{section}"), text)?.into();
            }
        }
        Ok(())
    }

    /// Seals the passwords a release up to 1.1.101 kept readable, and nothing
    /// else changes. Says how many.
    pub(crate) fn seal_stored(store: &Store) -> anyhow::Result<u64> {
        let Some(Ok(mut parts)) = store.get_meta(SETTINGS_KEY)?.map(|raw| serde_json::from_str::<Value>(&raw)) else { return Ok(0) };
        let mut sealed = 0;
        Self::each_password(&mut parts, |about, kept| {
            if crate::secrets::is_sealed(kept) {
                return Ok(kept.to_string());
            }
            sealed += 1;
            store.seal(about, kept)
        })?;
        if sealed > 0 {
            store.set_meta(SETTINGS_KEY, &parts.to_string())?;
        }
        Ok(sealed)
    }

    /// Removes the passwords that are sealed with a key which is lost, and
    /// turns off what can't do without. Says which sections had one.
    pub(crate) fn forget_sealed(store: &Store) -> anyhow::Result<Vec<&'static str>> {
        let Some(raw) = store.get_meta(SETTINGS_KEY)? else { return Ok(Vec::new()) };
        let mut parts: Value = serde_json::from_str(&raw)?;
        let mut gone = Vec::new();
        for (section, field, needed) in SEALED {
            let Some(s) = parts.get_mut(section).filter(|s| s[field].as_str().is_some_and(crate::secrets::is_sealed)) else { continue };
            s[field] = "".into();
            if needed {
                s["enabled"] = false.into();
            }
            gone.push(section);
        }
        if !gone.is_empty() {
            store.set_meta(SETTINGS_KEY, &parts.to_string())?;
        }
        Ok(gone)
    }
}

pub struct App {
    /// The configuration file's values; [`App::reload_config`] swaps them.
    pub cfg: LiveConfig,
    /// Where the configuration file is (none in tests).
    pub config_path: Option<std::path::PathBuf>,
    pub store: Store,
    /// Runtime settings overrides (see [`SettingsOverrides`]).
    pub settings: RwLock<SettingsOverrides>,
    /// TLS for SMTP (no ALPN).
    pub smtp_tls: Option<Arc<ServerConfig>>,
    /// TLS for HTTPS (ALPN h2 + http/1.1).
    pub https_tls: Option<Arc<ServerConfig>>,
    /// DNS for SPF/DKIM/DMARC and MX lookups.
    pub dns: Option<mail_auth::MessageAuthenticator>,
    /// DNS with signatures, for the mail servers of other domains.
    pub dnssec: Option<crate::dnssec::Dnssec>,
    /// Wakes the outbound queue worker.
    pub queue_wake: Notify,
    /// Running audio and video calls.
    pub calls: crate::calls::Hub,
    /// When the copies for mail apps were last compared, and whose are now.
    pub copies: std::sync::Mutex<crate::copies::Runs>,
    /// The services' states (see [`crate::services`]).
    pub services: crate::services::Registry,
    /// Memory for what is being received and sent.
    pub rooms: Rooms,
}

/// See [`App::mail_room`] and [`App::web_room`].
pub struct Rooms {
    mail: Arc<Pool>,
    web: Arc<Pool>,
    /// Who is worked for: mail programs and servers, requests to the web
    /// server, and what comes over WebSockets.
    pub mail_turns: Turns,
    pub web_turns: Turns,
    pub socket_turns: Turns,
}

impl Default for Rooms {
    fn default() -> Rooms {
        // Whatever one account asks for, one connection for reading the
        // database is left for the others.
        let web_turns = Turns::new(64, crate::store::reader_count() - 1);
        Rooms { mail: Pool::memory(), web: Pool::memory(), mail_turns: web_turns.beside(64), socket_turns: web_turns.beside(32), web_turns }
    }
}

pub type Shared = Arc<App>;

impl App {
    /// TLS configuration for IMAP/POP3 (shares the SMTP server certificate).
    pub fn imap_tls(&self) -> Option<Arc<ServerConfig>> {
        self.smtp_tls.clone()
    }

    pub fn hostname(&self) -> &str {
        &self.cfg.hostname
    }

    /// Memory for the messages mail programs and other servers are sending.
    pub fn mail_room(&self) -> &Arc<Pool> {
        self.rooms.mail.fit(self.cfg.smtp.max_message_size)
    }

    /// The largest request the web server takes (a message as base64).
    pub fn largest_request(&self) -> usize {
        self.cfg.smtp.max_message_size * 2 + 1024 * 1024
    }

    /// Memory for requests being received and answers being fetched.
    pub fn web_room(&self) -> &Arc<Pool> {
        self.rooms.web.fit(self.largest_request())
    }

    /// The mail server's host name (MX, SMTP greeting and EHLO, SMTP/IMAP
    /// for mail programs): `mail_hostname`, else `hostname`.
    pub fn mail_hostname(&self) -> &str {
        self.cfg.mail_host()
    }

    fn overrides(&self) -> SettingsOverrides {
        self.settings.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    // --- effective settings: the runtime override, else the config value ---

    pub fn activesync_provisioning(&self) -> bool {
        self.overrides().activesync_provisioning.unwrap_or(self.cfg.activesync.provisioning)
    }
    pub fn activesync_require_password(&self) -> bool {
        self.overrides().activesync_require_password.unwrap_or(self.cfg.activesync.require_password)
    }
    pub fn collab_enabled(&self) -> bool {
        self.overrides().collab_enabled.unwrap_or(self.cfg.collab.enabled)
    }

    /// Days audit entries are kept (default one year; `0` = forever).
    pub fn audit_retention_days(&self) -> u32 {
        self.overrides().audit_retention_days.unwrap_or(365)
    }

    /// The brand name an admin set, if any.
    pub fn brand_name(&self) -> Option<String> {
        self.overrides().brand_name
    }

    /// Days the mail traffic log is kept (default
    /// [`crate::maillog::DEFAULT_KEEP_DAYS`]; `0` = forever).
    pub fn mail_log_days(&self) -> u32 {
        self.overrides().mail_log_days.unwrap_or(crate::maillog::DEFAULT_KEEP_DAYS)
    }

    /// The mail retention policy (off unless set).
    pub fn retention(&self) -> crate::retention::Retention {
        self.overrides().retention.unwrap_or_else(crate::retention::Retention::standard)
    }

    /// Single sign-on settings (off unless set).
    pub fn oidc(&self) -> crate::oidc::OidcSettings {
        self.overrides().oidc.unwrap_or_default()
    }

    /// SAML sign-in settings (off unless set).
    pub fn saml(&self) -> crate::saml::SamlSettings {
        self.overrides().saml.unwrap_or_default()
    }

    /// STUN/TURN servers for calls (none unless set).
    pub fn ice(&self) -> crate::calls::IceSettings {
        self.overrides().ice.unwrap_or_default()
    }

    /// Virus scanning settings (off unless set).
    pub fn antivirus(&self) -> crate::antivirus::AntivirusSettings {
        self.overrides().antivirus.unwrap_or_default()
    }

    /// What public share links may do (everything unless restricted).
    pub fn link_policy(&self) -> crate::cloud::LinkPolicy {
        self.overrides().share_links.unwrap_or_default()
    }

    /// What people may do with their chat messages (defaults unless set).
    pub fn meet(&self) -> crate::chat::MeetSettings {
        self.overrides().meet.unwrap_or_default().clean()
    }

    /// GIFs in chats (on, without a search key, unless set).
    pub fn gifs(&self) -> crate::chat::GifSettings {
        self.overrides().gifs.unwrap_or_default().clean()
    }

    /// Federation with other Ondura servers (open with requests unless set).
    pub fn federation(&self) -> crate::federation::FederationSettings {
        self.overrides().federation.unwrap_or_default()
    }

    /// Reads the configuration file again and applies it. Values read on
    /// use (host names, apps, limits, spam, cloud, …) apply at once;
    /// listeners whose ports or settings changed are restarted. The host
    /// name, time zone, data directory, database and TLS certificate paths
    /// are only changed by restarting the server – those changes are kept
    /// out and reported. An invalid file changes nothing.
    pub fn reload_config(self: &Arc<Self>) -> anyhow::Result<ReloadReport> {
        let path = self.config_path.clone().ok_or_else(|| anyhow::anyhow!("The server was started without a configuration file."))?;
        let mut new = Config::load(&path)?;
        let old: &Config = &self.cfg;
        let mut report = ReloadReport::default();
        let differs = |a: &dyn std::fmt::Debug, b: &dyn std::fmt::Debug| format!("{a:?}") != format!("{b:?}");
        // Fixed for the process: keep the running values.
        if new.hostname != old.hostname {
            report.needs_restart.push("hostname".into());
            new.hostname = old.hostname.clone();
        }
        if new.mail_hostname != old.mail_hostname {
            report.needs_restart.push("mail_hostname".into());
            new.mail_hostname = old.mail_hostname.clone();
        }
        if new.time_zone != old.time_zone {
            report.needs_restart.push("time_zone".into());
            new.time_zone = old.time_zone.clone();
        }
        if new.data_dir != old.data_dir {
            report.needs_restart.push("data_dir".into());
            new.data_dir = old.data_dir.clone();
        }
        if differs(&new.database, &old.database) {
            report.needs_restart.push("database".into());
            new.database = old.database.clone();
        }
        if differs(&new.tls, &old.tls) {
            report.needs_restart.push("tls".into());
            new.tls = old.tls.clone();
        }
        let sections: [(&str, bool); 9] = [
            ("http", differs(&new.http, &old.http)),
            ("smtp", differs(&new.smtp, &old.smtp)),
            ("imap", differs(&new.imap, &old.imap)),
            ("spam", differs(&new.spam, &old.spam)),
            ("activesync", differs(&new.activesync, &old.activesync)),
            ("collab", differs(&new.collab, &old.collab)),
            ("cloud", differs(&new.cloud, &old.cloud)),
            ("features", differs(&new.features, &old.features)),
            ("turn", differs(&new.turn, &old.turn)),
        ];
        report.changed = sections.iter().filter(|(_, c)| *c).map(|(n, _)| n.to_string()).collect();
        // Listeners take ports and some settings when they start.
        let mut restart = Vec::new();
        if format!("{:?}{:?}{}{}", new.http.https, new.http.http, new.http.behind_proxy, new.http.hsts) != format!("{:?}{:?}{}{}", old.http.https, old.http.http, old.http.behind_proxy, old.http.hsts) {
            restart.push("web");
        }
        if new.smtp.inbound != old.smtp.inbound {
            restart.push("smtp");
        }
        if new.smtp.submission != old.smtp.submission || new.smtp.submissions != old.smtp.submissions {
            restart.push("submission");
        }
        if new.imap.imap != old.imap.imap || new.imap.imaps != old.imap.imaps {
            restart.push("imap");
        }
        if new.imap.pop3 != old.imap.pop3 || new.imap.pop3s != old.imap.pop3s {
            restart.push("pop3");
        }
        if differs(&new.turn, &old.turn) {
            restart.push("turn");
        }
        self.cfg.replace(new);
        for id in restart {
            if crate::services::restart_if_wanted(self, id) {
                report.restarted.push(id.to_string());
            }
        }
        Ok(report)
    }

    /// The spam filter settings in effect: `[spam]` from the configuration
    /// file with the Admin Center's changes applied.
    pub fn spam(&self) -> crate::config::Spam {
        match self.overrides().spam {
            Some(o) => o.apply(&self.cfg.spam),
            None => self.cfg.spam.clone(),
        }
    }

    /// Directory sync from LDAP / AD (off unless set).
    pub fn ldap(&self) -> crate::dirsync::LdapSettings {
        self.overrides().ldap.unwrap_or_default()
    }

    /// SCIM provisioning (off unless set).
    pub fn scim(&self) -> crate::scim::ScimSettings {
        self.overrides().scim.unwrap_or_default()
    }

    /// The features switched in the Admin Center (see [`crate::features`]).
    pub fn feature_overrides(&self) -> std::collections::BTreeMap<String, bool> {
        self.settings.read().unwrap_or_else(|e| e.into_inner()).features.clone()
    }

    /// Replaces the features switched in the Admin Center and persists them.
    pub fn set_feature_overrides(&self, features: std::collections::BTreeMap<String, bool>) -> anyhow::Result<()> {
        self.change_overrides(|g| g.features = features)
    }

    /// Load persisted overrides from the store into memory (called at
    /// startup). An error stops the start: without them single sign-on, the
    /// directory or the virus scanner would silently be off, and the next
    /// change in the Admin Center would keep it that way.
    pub fn load_settings(&self) -> anyhow::Result<()> {
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = SettingsOverrides::stored(&self.store)?;
        Ok(())
    }

    /// Change the settings of the Admin Center, one change at a time: what
    /// can't be stored isn't used either.
    fn change_overrides(&self, change: impl FnOnce(&mut SettingsOverrides)) -> anyhow::Result<()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = self.overrides();
        change(&mut next);
        next.store(&self.store)?;
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = next;
        // Links, documents or an app may be turned off now.
        self.store.rights_changed();
        Ok(())
    }

    /// Apply a patch of settings and persist it. Only the fields present in the
    /// patch change; the rest keep their current value.
    pub fn update_settings(&self, patch: &SettingsOverrides) -> anyhow::Result<()> {
        self.change_overrides(|g| {
            if patch.activesync_provisioning.is_some() {
                g.activesync_provisioning = patch.activesync_provisioning;
            }
            if patch.activesync_require_password.is_some() {
                g.activesync_require_password = patch.activesync_require_password;
            }
            if patch.collab_enabled.is_some() {
                g.collab_enabled = patch.collab_enabled;
            }
            if patch.audit_retention_days.is_some() {
                g.audit_retention_days = patch.audit_retention_days;
            }
            if patch.brand_name.is_some() {
                g.brand_name = patch.brand_name.clone();
            }
            if patch.default_theme.is_some() {
                g.default_theme = patch.default_theme.clone();
            }
            if patch.default_accent.is_some() {
                g.default_accent = patch.default_accent.clone();
            }
            if patch.mail_log_days.is_some() {
                g.mail_log_days = patch.mail_log_days;
            }
            if patch.retention.is_some() {
                g.retention = patch.retention;
            }
            if patch.oidc.is_some() {
                g.oidc = patch.oidc.clone();
            }
            if patch.saml.is_some() {
                g.saml = patch.saml.clone();
            }
            if patch.ice.is_some() {
                g.ice = patch.ice.clone();
            }
            if patch.antivirus.is_some() {
                g.antivirus = patch.antivirus.clone();
            }
            if patch.scim.is_some() {
                g.scim = patch.scim.clone();
            }
            if patch.ldap.is_some() {
                g.ldap = patch.ldap.clone();
            }
            if patch.spam.is_some() {
                g.spam = patch.spam.clone();
            }
            if patch.share_links.is_some() {
                g.share_links = patch.share_links.clone();
            }
            if patch.federation.is_some() {
                g.federation = patch.federation.clone();
            }
            if patch.meet.is_some() {
                g.meet = patch.meet;
            }
            if patch.gifs.is_some() {
                g.gifs = patch.gifs.clone();
            }
        })
    }

    /// The spam filter section of the Admin Center settings.
    fn spam_json(&self) -> Value {
        let s = self.spam();
        let (spam, ham) = self.store.bayes_counts().unwrap_or((0, 0));
        json!({
            "rspamd": s.rspamd.is_some(),
            "builtin": s.builtin,
            "junkScore": crate::antispam::junk_at(&s),
            "quarantineScore": s.quarantine_score,
            "rejectScore": s.reject_score,
            "quarantineDays": s.quarantine_days.unwrap_or(crate::quarantine::DEFAULT_DAYS),
            "quarantineNoticeHours": crate::quarantine::notice_hours(&s),
            "quarantineNoticeFrom": s.quarantine_notice_from.clone().unwrap_or_default(),
            "quarantineNoticeName": s.quarantine_notice_name.clone().unwrap_or_default(),
            "quarantineNoticeDefault": format!("postmaster@{}", self.hostname()),
            "dnsbl": s.dnsbl,
            "dnsblReject": s.dnsbl_reject,
            "domainBl": s.domain_bl,
            // Blocklists that lately refused this server's DNS resolver.
            "refusedLists": crate::antispam::refused_lists(),
            "greylisting": s.greylisting,
            "greylistDelay": s.greylist_delay,
            "trustContacts": s.trust_contacts,
            "bayesSpam": spam,
            "bayesHam": ham,
            "bayesMinTrained": crate::antispam::bayes::MIN_TRAINED,
        })
    }

    /// The federation section of the Admin Center settings.
    fn federation_json(&self) -> Value {
        let (waiting, error) = self.store.fed_outbox_state().unwrap_or_default();
        let mut v = serde_json::to_value(self.federation()).unwrap_or_default();
        v["waiting"] = json!(waiting);
        v["lastError"] = json!(error);
        v["discovery"] = json!(format!("https://{}/.well-known/ondura-federation", self.hostname()));
        v["key"] = json!(crate::federation::public_key(&self.store).unwrap_or_default());
        v
    }

    /// Settings for the Admin Center: the editable (live) values, plus the
    /// read-only infrastructure values that require editing the config file.
    pub fn settings_json(&self) -> Value {
        json!({
            "editable": {
                "activesyncProvisioning": self.activesync_provisioning(),
                "activesyncRequirePassword": self.activesync_require_password(),
                "collabEnabled": self.collab_enabled(),
                "auditRetentionDays": self.audit_retention_days(),
                "mailLogDays": self.mail_log_days(),
                "brandName": self.brand_name().unwrap_or_default(),
                "brandLogo": crate::branding::logo(self).is_some(),
                "bimiLogo": crate::bimi::logo(&self.store).is_some(),
                "bimiUrl": crate::bimi::url(&self.cfg.hostname),
                "defaultTheme": self.overrides().default_theme.unwrap_or_default(),
                "defaultAccent": self.overrides().default_accent.unwrap_or_default(),
                "retention": self.retention(),
                // The client secret never goes back out.
                "oidc": {
                    "enabled": self.oidc().enabled,
                    "issuer": self.oidc().issuer,
                    "clientId": self.oidc().client_id,
                    "label": self.oidc().label,
                    "secretSet": !self.oidc().client_secret.is_empty(),
                    "redirectUri": crate::oidc::redirect_uri_for(&self.cfg.hostname),
                },
                "saml": {
                    "enabled": self.saml().enabled,
                    "ssoUrl": self.saml().sso_url,
                    "entityId": self.saml().entity_id,
                    "certificate": self.saml().certificate,
                    "emailAttribute": self.saml().email_attribute,
                    "label": self.saml().label,
                    "spEntityId": crate::saml::entity_id_for(&self.cfg.hostname),
                    "acsUrl": crate::saml::acs_for(&self.cfg.hostname),
                },
                // The TURN password never goes back out.
                "ice": { "urls": self.ice().urls, "username": self.ice().username, "credentialSet": !self.ice().credential.is_empty() },
                "turn": crate::turn::status(),
                "antivirus": self.antivirus(),
                "shareLinks": self.link_policy(),
                "federation": self.federation_json(),
                "meet": self.meet(),
                // The GIPHY key never goes back out.
                "gifs": { "enabled": self.gifs().enabled, "rating": self.gifs().rating, "keySet": !self.gifs().giphy_key.is_empty() },
                // Only whether a token exists goes out.
                // The bind password never goes back out.
                "ldap": {
                    "enabled": self.ldap().enabled, "url": self.ldap().url, "skipTlsCheck": self.ldap().skip_tls_check, "caPem": self.ldap().ca_pem,
                    "bindDn": self.ldap().bind_dn, "passwordSet": !self.ldap().bind_password.is_empty(), "baseDn": self.ldap().base_dn,
                    "userFilter": self.ldap().user_filter, "groupFilter": self.ldap().group_filter, "signIn": self.ldap().sign_in,
                    "disableMissing": self.ldap().disable_missing, "intervalMinutes": self.ldap().interval_minutes,
                    "defaultUserFilter": crate::dirsync::DEFAULT_USER_FILTER, "lastRun": crate::dirsync::last_run(&self.store), "linked": self.store.ldap_linked().unwrap_or(0),
                },
                "spam": self.spam_json(),
                "scim": { "enabled": self.scim().enabled, "tokenSet": !self.scim().token_hash.is_empty(), "url": format!("https://{}/scim/v2", self.cfg.hostname) },
            },
            "readonly": {
                "hostname": self.cfg.hostname,
                "mailHostname": self.cfg.mail_host(),
                "timeZone": self.cfg.time_zone,
                "backend": format!("{:?}", self.cfg.database.backend).to_ascii_lowercase(),
                "webmail": self.cfg.http.webmail,
                "adminCenter": self.cfg.http.admin_center,
                "maxMessageSize": self.cfg.smtp.max_message_size,
                "relay": self.cfg.smtp.relay.is_some(),
                "spamFilter": self.cfg.spam.rspamd.is_some() || self.spam().builtin,
                "verifyIncoming": self.cfg.smtp.verify_incoming,
            },
        })
    }

    /// App for tests: in-memory store, no TLS, no DNS, and a data directory
    /// of its own under the system's temp folder (so tests that write files
    /// never touch the real one and run without special rights).
    #[cfg(test)]
    pub fn test() -> (Shared, crate::store::User) {
        Self::test_in(std::env::temp_dir().join(format!("ondura-test-{}", uuid::Uuid::new_v4().simple())))
    }

    /// Like [`App::test`], but with a given data directory (so tests that store
    /// files on disk, such as the cloud/WebDAV ones, write to a temp folder).
    #[cfg(test)]
    pub fn test_in(data_dir: std::path::PathBuf) -> (Shared, crate::store::User) {
        let (store, user) = crate::store::test_store();
        let cfg: Config = toml::from_str(&format!("hostname = \"mail.example.com\"\ndata_dir = {:?}\n", data_dir.to_string_lossy())).expect("config");
        (Arc::new(App { cfg: LiveConfig::new(cfg), config_path: None, store, settings: RwLock::new(SettingsOverrides::default()), smtp_tls: None, https_tls: None, dns: None, dnssec: None, queue_wake: Notify::new(), calls: Default::default(), copies: Default::default(), services: Default::default(), rooms: Default::default() }), user)
    }
}

/// The data directory [`App::test`] made goes away with the app.
#[cfg(test)]
impl Drop for App {
    fn drop(&mut self) {
        let dir = &self.cfg.data_dir;
        if dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("ondura-test-")) && dir.starts_with(std::env::temp_dir()) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_override_persists_and_reloads() {
        let (app, _u) = App::test();
        let before = app.collab_enabled();

        // Overriding flips the effective value.
        app.update_settings(&SettingsOverrides { collab_enabled: Some(!before), ..Default::default() }).unwrap();
        assert_eq!(app.collab_enabled(), !before);

        // A patch touches only the fields it sets.
        app.update_settings(&SettingsOverrides { activesync_provisioning: Some(false), ..Default::default() }).unwrap();
        assert_eq!(app.collab_enabled(), !before);
        assert!(!app.activesync_provisioning());

        // The override was persisted to the store and reloads after a restart.
        *app.settings.write().unwrap() = SettingsOverrides::default();
        assert_eq!(app.collab_enabled(), before); // back to config default in memory
        app.load_settings().unwrap();
        assert_eq!(app.collab_enabled(), !before); // restored from the store
        assert!(!app.activesync_provisioning());
    }

    /// Settings that can't be read are not the same as none: the next change
    /// would keep single sign-on, the directory and the scanner switched off.
    #[test]
    fn settings_that_cannot_be_read_stop_the_start() {
        let (app, _u) = App::test();
        app.load_settings().unwrap();
        let off = |on: bool| SettingsOverrides { collab_enabled: Some(on), ..Default::default() };
        app.update_settings(&off(false)).unwrap();
        let away = app.store.take_away("meta");
        assert!(app.load_settings().is_err());
        // What can't be stored isn't used either.
        assert!(app.update_settings(&off(true)).is_err());
        drop(away);
        assert!(!app.collab_enabled());
        app.store.set_meta(SETTINGS_KEY, "{\"collabEnabled\"").unwrap();
        assert!(app.load_settings().is_err());
        assert!(!app.collab_enabled());
    }

    #[test]
    fn changes_at_the_same_moment_are_all_kept() {
        let (app, _u) = App::test();
        std::thread::scope(|s| {
            s.spawn(|| app.update_settings(&SettingsOverrides { collab_enabled: Some(false), ..Default::default() }).unwrap());
            s.spawn(|| app.update_settings(&SettingsOverrides { activesync_provisioning: Some(false), ..Default::default() }).unwrap());
            s.spawn(|| app.update_settings(&SettingsOverrides { audit_retention_days: Some(77), ..Default::default() }).unwrap());
        });
        app.load_settings().unwrap();
        assert!(!app.collab_enabled() && !app.activesync_provisioning());
        assert_eq!(app.overrides().audit_retention_days, Some(77));
    }
}
