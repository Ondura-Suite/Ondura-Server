//! Server configuration (`/etc/ondura-server/config.toml`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Public host name of the server: web app, Exchange, Autodiscover, TLS
    /// certificate, and the mail server unless `mail_hostname` names another.
    pub hostname: String,
    /// Host name of the mail server when mail is reached under another name
    /// than `hostname`: MX target, SMTP greeting and EHLO, SMTP/IMAP for mail
    /// programs. It must point to this server and be in the TLS certificate.
    #[serde(default)]
    pub mail_hostname: Option<String>,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// Default time zone (IANA name) for calendar items without one.
    #[serde(default = "default_tz")]
    pub time_zone: String,
    #[serde(default)]
    pub tls: Tls,
    #[serde(default)]
    pub http: Http,
    #[serde(default)]
    pub smtp: Smtp,
    #[serde(default)]
    pub imap: Imap,
    #[serde(default)]
    pub spam: Spam,
    #[serde(default)]
    pub activesync: ActiveSync,
    #[serde(default)]
    pub collab: Collab,
    #[serde(default)]
    pub cloud: Cloud,
    #[serde(default)]
    pub features: Features,
    #[serde(default)]
    pub database: Database,
    #[serde(default)]
    pub turn: Turn,
}

/// The built-in STUN/TURN server for Meet calls (see [`crate::turn`]): it
/// tells browsers their public address and relays a call's media when the
/// two sides can't reach each other directly.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Turn {
    /// UDP addresses to listen on; empty turns it off.
    pub listen: Vec<SocketAddr>,
    /// The public IPv4 address browsers reach the relay at. When not set, the
    /// address `hostname` resolves to.
    pub public_ip: Option<std::net::Ipv4Addr>,
    /// UDP ports for relayed media (one per relayed connection).
    pub min_port: u16,
    pub max_port: u16,
    /// Whether the relay sends to private addresses (10.x, 172.16.x,
    /// 192.168.x, 100.64.x): needed when people in calls sit in the
    /// server's own network. Off, a caller can't use the relay to reach
    /// that network's UDP services.
    pub private_peers: bool,
}

impl Default for Turn {
    fn default() -> Self {
        Turn { listen: vec![SocketAddr::from(([0, 0, 0, 0], 3478))], public_ip: None, min_port: 49160, max_port: 49260, private_peers: true }
    }
}

/// Which storage backend to use. SQLite is embedded and needs no setup;
/// PostgreSQL connects to a server (local or remote).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Database {
    pub backend: DbBackend,
    /// libpq connection string for `backend = "postgres"`, e.g.
    /// `host=/var/run/postgresql user=ondura dbname=ondura`. Ignored for SQLite.
    pub url: String,
}

impl Default for Database {
    fn default() -> Self {
        // PostgreSQL is the default backend; the Debian package provisions a
        // local database and the service connects over the socket as the
        // `ondura` role using peer authentication. SQLite is the fallback.
        Database { backend: DbBackend::Postgres, url: "host=/var/run/postgresql user=ondura dbname=ondura".into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DbBackend {
    Sqlite,
    Postgres,
}

/// IMAP and POP3 access for standard mail clients (Thunderbird, Apple Mail, …).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Imap {
    /// Port 143: IMAP with STARTTLS.
    pub imap: Vec<SocketAddr>,
    /// Port 993: IMAP over implicit TLS.
    pub imaps: Vec<SocketAddr>,
    /// Port 110: POP3 with STARTTLS.
    pub pop3: Vec<SocketAddr>,
    /// Port 995: POP3 over implicit TLS.
    pub pop3s: Vec<SocketAddr>,
}

impl Default for Imap {
    fn default() -> Self {
        Imap {
            imap: vec!["[::]:143".parse().expect("address")],
            imaps: vec!["[::]:993".parse().expect("address")],
            pop3: vec!["[::]:110".parse().expect("address")],
            pop3s: vec!["[::]:995".parse().expect("address")],
        }
    }
}

/// Optional real-time collaborative documents. Turn this off to run Ondura as a
/// mail-only server.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
pub struct Collab {
    pub enabled: bool,
}

impl Default for Collab {
    fn default() -> Self {
        Collab { enabled: true }
    }
}

/// Cloud storage: personal drives and shared libraries
/// (Sites), on which the collaborative documents live. An optional module that
/// can be turned off independently of mail and collab.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cloud {
    pub enabled: bool,
    /// Where uploaded files are stored on disk. Defaults to `<data_dir>/cloud`.
    pub files_dir: Option<PathBuf>,
}

impl Default for Cloud {
    fn default() -> Self {
        Cloud { enabled: true, files_dir: None }
    }
}

/// Which features (apps) are on by default (see [`crate::features`]); the
/// Admin Center can switch each of them. Mail is always on.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Features {
    /// Files; when not set, `[cloud] enabled`.
    pub files: Option<bool>,
    /// Sites (needs Files).
    pub sites: bool,
    /// Meet: chat, calls and meetings.
    pub meet: bool,
    pub tasks: bool,
    pub notes: bool,
    pub forms: bool,
    pub bookings: bool,
    /// The document archive (DMS).
    pub dms: bool,
}

impl Default for Features {
    fn default() -> Self {
        Features { files: None, sites: true, meet: true, tasks: true, notes: true, forms: true, bookings: true, dms: true }
    }
}

impl Cloud {
    /// The directory that holds uploaded file contents, resolved against the
    /// server's data directory when not set explicitly.
    pub fn files_dir(&self, data_dir: &std::path::Path) -> PathBuf {
        self.files_dir.clone().unwrap_or_else(|| data_dir.join("cloud"))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    /// PEM certificate chain (e.g. Let's Encrypt `fullchain.pem`). Reloaded
    /// automatically when the file changes.
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    /// HTTPS listeners (ActiveSync, EWS, Autodiscover, Admin Center).
    #[serde(default = "default_https")]
    pub https: Vec<SocketAddr>,
    /// Plain HTTP listeners. Without `behind_proxy` they only redirect to HTTPS.
    #[serde(default)]
    pub http: Vec<SocketAddr>,
    /// Serve everything on the plain HTTP listeners because a reverse proxy
    /// terminates TLS in front of the server.
    #[serde(default)]
    pub behind_proxy: bool,
    /// Proxies whose `X-Forwarded-For` is trusted.
    #[serde(default)]
    pub trusted_proxies: Vec<std::net::IpAddr>,
    /// Allow the Admin Center (`/admin`).
    #[serde(default = "crate::serde_true")]
    pub admin_center: bool,
    /// Allow webmail (`/mail`) for end users.
    #[serde(default = "crate::serde_true")]
    pub webmail: bool,
    /// Apps of the web app under host names of their own, e.g.
    /// `files = "files.example.com"` (see [`APPS`]). Optional: every app
    /// stays reachable under its path on the main host name, which then
    /// redirects to the app's host.
    #[serde(default)]
    pub apps: std::collections::BTreeMap<String, String>,
    /// Answer HTTP(S) only under the server's own names: the host name, the
    /// apps' host names, `autodiscover.<mail domain>`, [`Http::extra_hosts`]
    /// and, for checks on the machine itself, `localhost` and loopback
    /// addresses. Any other name (the IP address, a stranger's DNS record
    /// pointing here) gets `421 Misdirected Request`. Off by default for
    /// installations from before it existed; `init` writes it on.
    #[serde(default)]
    pub only_known_hosts: bool,
    /// More names the server answers under with `only_known_hosts`.
    #[serde(default)]
    pub extra_hosts: Vec<String>,
    /// Plain HTTP redirects to HTTPS (the default). Off: the web app and
    /// everything else only over HTTPS; on port 80 only what clients look up
    /// there is still redirected (`/autodiscover/…`, `/.well-known/…`: the
    /// server's identity, CalDAV/CardDAV) and Let's Encrypt's checks are
    /// answered, so certificates still renew. Without `behind_proxy`.
    #[serde(default = "crate::serde_true")]
    pub redirect_http: bool,
    /// Send `Strict-Transport-Security` over HTTPS: browsers then use only
    /// HTTPS for the host names for a year, even when a link says http.
    #[serde(default)]
    pub hsts: bool,
}

/// Apps of the web app that can have a host name of their own, with the
/// path they have on the main host. `auth` is the sign-in page.
pub const APPS: &[(&str, &str)] = &[("auth", "/auth"), ("mail", "/mail"), ("files", "/files"), ("sites", "/sites"), ("tasks", "/tasks"), ("notes", "/notes"), ("meet", "/meet"), ("forms", "/forms"), ("bookings", "/bookings"), ("dms", "/dms")];

impl Default for Http {
    fn default() -> Self {
        Http { https: default_https(), http: vec![], behind_proxy: false, trusted_proxies: vec![], admin_center: true, webmail: true, apps: Default::default(), only_known_hosts: false, extra_hosts: vec![], redirect_http: true, hsts: false }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Smtp {
    /// Port 25: mail from other servers to local mailboxes.
    #[serde(default = "default_inbound")]
    pub inbound: Vec<SocketAddr>,
    /// Port 587 (STARTTLS) for mail clients, authentication required.
    #[serde(default = "default_submission")]
    pub submission: Vec<SocketAddr>,
    /// Port 465 (implicit TLS) for mail clients, authentication required.
    #[serde(default = "default_submissions")]
    pub submissions: Vec<SocketAddr>,
    #[serde(default = "default_max_size")]
    pub max_message_size: usize,
    /// Send all outgoing mail through this host (`host:port`) instead of
    /// delivering directly via MX.
    #[serde(default)]
    pub relay: Option<String>,
    #[serde(default)]
    pub relay_username: Option<String>,
    #[serde(default)]
    pub relay_password: Option<String>,
    /// Check the certificates that other domains publish for their mail
    /// servers, signed with DNSSEC, before mail goes there (DANE).
    #[serde(default = "crate::serde_true")]
    pub dane: bool,
    /// Domains and mail servers for which that isn't done, with everything
    /// below them.
    #[serde(default)]
    pub dane_exceptions: Vec<String>,
    /// Check SPF, DKIM and DMARC of incoming mail.
    #[serde(default = "crate::serde_true")]
    pub verify_incoming: bool,
    /// Reject mail failing DMARC with policy `reject` (otherwise it goes to junk).
    #[serde(default = "crate::serde_true")]
    pub enforce_dmarc: bool,
    /// Days a message stays in the queue before it bounces.
    #[serde(default = "default_queue_days")]
    pub queue_lifetime_days: i64,
}

impl Default for Smtp {
    fn default() -> Self {
        Smtp {
            inbound: default_inbound(),
            submission: default_submission(),
            submissions: default_submissions(),
            max_message_size: default_max_size(),
            relay: None,
            relay_username: None,
            relay_password: None,
            dane: true,
            dane_exceptions: Vec::new(),
            verify_incoming: true,
            enforce_dmarc: true,
            queue_lifetime_days: default_queue_days(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spam {
    /// rspamd controller/normal worker URL, e.g. `http://127.0.0.1:11333`.
    pub rspamd: Option<String>,
    /// Score from which mail goes to the junk folder.
    #[serde(default)]
    pub junk_score: Option<f64>,
    /// Score from which mail is rejected.
    #[serde(default)]
    pub reject_score: Option<f64>,
    /// Score from which mail is held in the quarantine instead of being
    /// delivered (below `reject_score`).
    #[serde(default)]
    pub quarantine_score: Option<f64>,
    /// Days quarantined mail is kept (default 30).
    #[serde(default)]
    pub quarantine_days: Option<u32>,
    /// Hours between two quarantine notices to a mailbox (default 4, 0 = no
    /// notices). The first held message is reported at once.
    #[serde(default)]
    pub quarantine_notice_hours: Option<u32>,
    /// Sender address of the quarantine notices (default
    /// `postmaster@<hostname>`).
    #[serde(default)]
    pub quarantine_notice_from: Option<String>,
    /// Sender name of the quarantine notices (default `Ondura`).
    #[serde(default)]
    pub quarantine_notice_name: Option<String>,
    /// The built-in checks (see `antispam`): blocklists, reverse DNS, HELO,
    /// SPF/DKIM/DMARC, the message headers and the Bayesian filter. Used
    /// when no `rspamd` is configured.
    #[serde(default = "crate::serde_true")]
    pub builtin: bool,
    /// DNS blocklists that add to the score.
    #[serde(default = "default_dnsbl")]
    pub dnsbl: Vec<String>,
    /// DNS blocklists whose listing rejects the mail at once.
    #[serde(default = "default_dnsbl_reject")]
    pub dnsbl_reject: Vec<String>,
    /// Domain blocklists (URIBL) asked about the sender's domain and the
    /// domains of the links in the message.
    #[serde(default = "default_domain_bl")]
    pub domain_bl: Vec<String>,
    /// Greylisting: `off`, `suspicious` (servers without a confirmed reverse
    /// DNS name or on a blocklist; the default) or `all`.
    #[serde(default)]
    pub greylisting: Greylisting,
    /// Seconds a greylisted sender has to wait (default 300).
    #[serde(default = "default_greylist_delay")]
    pub greylist_delay: i64,
    /// Mail from a mailbox's contacts is never junk (unless DMARC fails).
    #[serde(default = "crate::serde_true")]
    pub trust_contacts: bool,
}

impl Default for Spam {
    fn default() -> Self {
        Spam {
            rspamd: None,
            junk_score: None,
            reject_score: None,
            quarantine_score: None,
            quarantine_days: None,
            quarantine_notice_hours: None,
            quarantine_notice_from: None,
            quarantine_notice_name: None,
            builtin: true,
            dnsbl: default_dnsbl(),
            dnsbl_reject: default_dnsbl_reject(),
            domain_bl: default_domain_bl(),
            greylisting: Greylisting::default(),
            greylist_delay: default_greylist_delay(),
            trust_contacts: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Greylisting {
    Off,
    #[default]
    Suspicious,
    All,
}

fn default_dnsbl() -> Vec<String> {
    vec!["bl.spamcop.net".into(), "psbl.surriel.com".into()]
}

fn default_dnsbl_reject() -> Vec<String> {
    vec!["zen.spamhaus.org".into()]
}

fn default_domain_bl() -> Vec<String> {
    vec!["dbl.spamhaus.org".into(), "multi.surbl.org".into()]
}

fn default_greylist_delay() -> i64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveSync {
    /// Require devices to accept the security policy (Provision).
    #[serde(default = "crate::serde_true")]
    pub provisioning: bool,
    /// Require a device PIN/password.
    #[serde(default)]
    pub require_password: bool,
    #[serde(default = "default_min_password")]
    pub min_password_length: u32,
    /// Longest heartbeat for Ping/Sync wait, seconds.
    #[serde(default = "default_heartbeat")]
    pub max_heartbeat: u64,
}

impl Default for ActiveSync {
    fn default() -> Self {
        ActiveSync { provisioning: true, require_password: false, min_password_length: default_min_password(), max_heartbeat: default_heartbeat() }
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("/var/lib/ondura-server")
}
fn default_tz() -> String {
    "Europe/Berlin".into()
}
/// A `Host` header without its port.
pub fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.split(']').next().map_or(host, |h| &host[..h.len() + 1]);
    }
    host.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h)
}

fn default_https() -> Vec<SocketAddr> {
    vec!["[::]:443".parse().expect("address")]
}
fn default_inbound() -> Vec<SocketAddr> {
    vec!["[::]:25".parse().expect("address")]
}
fn default_submission() -> Vec<SocketAddr> {
    vec!["[::]:587".parse().expect("address")]
}
fn default_submissions() -> Vec<SocketAddr> {
    vec!["[::]:465".parse().expect("address")]
}
fn default_max_size() -> usize {
    50 * 1024 * 1024
}
fn default_queue_days() -> i64 {
    5
}
fn default_min_password() -> u32 {
    4
}
fn default_heartbeat() -> u64 {
    1680
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        cfg.hostname = cfg.hostname.trim().to_ascii_lowercase();
        cfg.mail_hostname = cfg.mail_hostname.take().map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase()).filter(|h| !h.is_empty() && *h != cfg.hostname);
        for host in cfg.http.extra_hosts.iter_mut() {
            *host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        }
        for host in cfg.http.apps.values_mut() {
            *host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// The mail server's host name: `mail_hostname`, else `hostname`.
    pub fn mail_host(&self) -> &str {
        self.mail_hostname.as_deref().unwrap_or(&self.hostname)
    }

    pub fn validate(&self) -> Result<()> {
        if self.hostname.trim().is_empty() || !self.hostname.contains('.') {
            bail!("hostname must be the fully qualified name of the server, e.g. mail.example.com");
        }
        if let Some(m) = &self.mail_hostname
            && (!m.contains('.') || m.contains(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')))
        {
            bail!("mail_hostname must be the fully qualified name of the mail server, e.g. mail.example.com");
        }
        if self.time_zone.parse::<chrono_tz::Tz>().is_err() {
            bail!("unknown time_zone {:?} (use an IANA name like Europe/Berlin)", self.time_zone);
        }
        if self.tls.cert.is_some() != self.tls.key.is_some() {
            bail!("tls.cert and tls.key must be set together");
        }
        let mut seen = std::collections::HashSet::new();
        for (app, host) in &self.http.apps {
            if !APPS.iter().any(|(a, _)| a == app) {
                bail!("http.apps: unknown app {app:?} (known: {})", APPS.iter().map(|(a, _)| *a).collect::<Vec<_>>().join(", "));
            }
            let valid = host.contains('.') && host.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
            if !valid {
                bail!("http.apps.{app}: {host:?} is not a host name");
            }
            if host.eq_ignore_ascii_case(&self.hostname) || !seen.insert(host.to_ascii_lowercase()) {
                bail!("http.apps.{app}: {host} is already used (each app needs a host name of its own, other than hostname)");
            }
        }
        if !self.turn.listen.is_empty() && (self.turn.min_port < 1024 || self.turn.max_port < self.turn.min_port) {
            bail!("turn.min_port and turn.max_port must be a range of ports from 1024 up, e.g. 49160 and 49260");
        }
        if self.database.backend == DbBackend::Postgres && self.database.url.trim().is_empty() {
            bail!("database.url must be set when database.backend = \"postgres\"");
        }
        Ok(())
    }

    /// The app whose own host name `host` (a `Host` header, maybe with a port) is.
    pub fn app_of_host(&self, host: &str) -> Option<&'static str> {
        let host = strip_port(host);
        let (app, _) = self.http.apps.iter().find(|(_, h)| h.eq_ignore_ascii_case(host))?;
        APPS.iter().find(|(a, _)| a == app).map(|(a, _)| *a)
    }

    /// Whether `host` is one of the server's names: the host name or an app's.
    pub fn is_own_host(&self, host: &str) -> bool {
        let host = strip_port(host);
        host.eq_ignore_ascii_case(&self.hostname) || self.app_of_host(host).is_some()
    }

    /// Whether HTTP(S) requests for `host` (a `Host` header) are answered:
    /// always, unless `only_known_hosts` is on (see there). `local_domain`
    /// tells whether a mail domain is one of the server's.
    pub fn host_allowed(&self, host: &str, local_domain: impl Fn(&str) -> anyhow::Result<bool>) -> anyhow::Result<bool> {
        if !self.http.only_known_hosts {
            return Ok(true);
        }
        let host = strip_port(host).trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return Ok(false);
        }
        let this_machine = host == "localhost" || host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if this_machine || self.is_own_host(&host) || self.http.extra_hosts.contains(&host) {
            return Ok(true);
        }
        host.strip_prefix("autodiscover.").map_or(Ok(false), local_domain)
    }

    /// Domain of the web app's session cookie when apps have host names of
    /// their own: the longest domain shared by the host name and all app
    /// hosts (at least two labels), so one sign-in counts for all of them.
    /// `None` without app hosts (a host-only cookie, as always).
    pub fn cookie_domain(&self) -> Option<String> {
        if self.http.apps.is_empty() {
            return None;
        }
        let labels = |h: &str| h.split('.').rev().map(str::to_ascii_lowercase).collect::<Vec<_>>();
        let mut common = labels(&self.hostname);
        for host in self.http.apps.values() {
            let other = labels(host);
            let n = common.iter().zip(&other).take_while(|(a, b)| a == b).count();
            common.truncate(n);
        }
        (common.len() >= 2).then(|| common.into_iter().rev().collect::<Vec<_>>().join("."))
    }

    /// Path to the embedded SQLite database file (for `backend = "sqlite"`).
    pub fn sqlite_path(&self) -> PathBuf {
        self.data_dir.join("ondura.db")
    }

    /// Example configuration written by `ondura-server init`.
    pub fn example(hostname: &str) -> String {
        format!(
            r#"# Ondura Server configuration. See docs/admin.md for all options.

# Public name of the server: MX target, Autodiscover host, TLS certificate name.
hostname = "{hostname}"
# Name of the mail server (MX, SMTP, IMAP), if mail is reached under another
# name than hostname. It must be in the TLS certificate too.
# mail_hostname = "mail.example.com"
data_dir = "/var/lib/ondura-server"
time_zone = "Europe/Berlin"

# Storage backend. The default is PostgreSQL; the Debian package provisions a
# local database and the service connects over the socket as the "ondura" role.
# SQLite is the fallback: set backend = "sqlite" to store everything in a single
# file under data_dir, with no database server. See docs/admin.md.
[database]
backend = "postgres"
url = "host=/var/run/postgresql user=ondura dbname=ondura"
# For SQLite instead:
# backend = "sqlite"

[tls]
# Certificate and key in PEM format, e.g. from Let's Encrypt (certbot).
# Changed files are picked up automatically.
cert = "/etc/letsencrypt/live/{hostname}/fullchain.pem"
key = "/etc/letsencrypt/live/{hostname}/privkey.pem"

[http]
https = ["[::]:443"]
# Plain HTTP only redirects to HTTPS, unless behind_proxy = true.
http = ["[::]:80"]
behind_proxy = false
admin_center = true
# Browser webmail for end users at /mail.
webmail = true
# Answer only under the host name (and the names below), not under the IP
# address or names of others pointing here.
only_known_hosts = true
# extra_hosts = ["old-name.example.com"]
# Web app only over HTTPS: port 80 then only redirects Autodiscover and
# similar lookups and answers Let's Encrypt; browsers keep to HTTPS.
# redirect_http = false
# hsts = true
# Apps under host names of their own (optional):
# [http.apps]
# mail = "mail.{hostname}"
# files = "files.{hostname}"

[smtp]
inbound = ["[::]:25"]
submission = ["[::]:587"]
submissions = ["[::]:465"]
max_message_size = 52428800
verify_incoming = true
# relay = "smtp.provider.example:587"

[spam]
# rspamd = "http://127.0.0.1:11333"

[activesync]
provisioning = true
require_password = false

# Real-time collaborative documents. Set enabled = false for a mail-only server.
[collab]
enabled = true

# Built-in STUN/TURN server for Meet calls. Open UDP 3478 and the relay ports
# in the firewall. public_ip: the address browsers reach this server at, if
# hostname doesn't resolve to it (e.g. behind NAT). listen = [] turns it off.
[turn]
listen = ["0.0.0.0:3478"]
# public_ip = "203.0.113.10"
min_port = 49160
max_port = 49260
"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_parses() {
        let cfg: Config = toml::from_str(&Config::example("mail.example.com")).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.smtp.submission[0].port(), 587);
        assert!(cfg.activesync.provisioning);
    }

    #[test]
    fn mail_hostname_is_optional() {
        let dir = std::env::temp_dir().join(format!("ondura-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "hostname = \"Ondura.Example.com\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.mail_host(), "ondura.example.com");
        std::fs::write(&path, "hostname = \"ondura.example.com\"\nmail_hostname = \" MX.Example.com. \"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.mail_host(), "mx.example.com");
        assert_eq!(cfg.hostname, "ondura.example.com");
        // The same name as hostname, or empty: no separate mail host.
        std::fs::write(&path, "hostname = \"ondura.example.com\"\nmail_hostname = \"\"\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().mail_hostname, None);
        std::fs::write(&path, "hostname = \"ondura.example.com\"\nmail_hostname = \"not a host\"\n").unwrap();
        assert!(Config::load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dns_records_use_the_mail_host() {
        let (store, _) = crate::store::test_store();
        let recs = crate::dns::records(&store, "ondura.example.com", "mx.example.com", "example.com");
        let value = |k: &str| recs.iter().find(|r| r.key == k).unwrap().value.clone();
        assert_eq!(value("mx"), "10 mx.example.com.");
        assert!(value("spf").contains("a:mx.example.com"));
        assert_eq!(value("submission"), "0 1 587 mx.example.com.");
        assert_eq!(value("autodiscover"), "ondura.example.com.");
        // BIMI, as the only optional record.
        assert!(recs.iter().all(|r| r.optional == (r.key == "bimi")));
        let b = recs.iter().find(|r| r.key == "bimi").unwrap();
        assert_eq!((b.name.as_str(), b.value.as_str(), b.optional), ("default._bimi.example.com.", "v=BIMI1; l=https://ondura.example.com/.well-known/bimi.svg; a=", true));
    }
}
