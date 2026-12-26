//! Ondura Server: mail server with Exchange ActiveSync and Exchange Web
//! Services for mail, calendars, contacts and tasks.

pub mod activity;
pub mod admin;
pub mod agents;
pub mod api;
pub mod app;
pub mod app_login;
pub mod collab;
pub mod audit;
pub mod auth;
pub mod autodiscover;
pub mod caldav;
pub mod calendar;
pub mod cardpage;
pub mod channels;
pub mod clients;
pub mod chat;
pub mod presence;
pub mod polls;
pub mod deletions;
pub mod quarantine;
pub mod recall;
pub mod scim;
pub mod labels;
pub mod ldap;
pub mod login_flows;
pub mod mdn;
pub mod maillog;
pub mod meetings;
pub mod notebook_mirror;
pub mod plan_mirror;
pub mod cloud;
pub mod library;
pub mod config;
pub mod contacts;
pub mod copies;
pub mod dav_pim;
pub mod db;
pub mod directory;
pub mod digest;
pub mod dirsync;
pub mod dlp;
pub mod drive_changes;
pub mod drive_view;
pub mod dns;
pub mod dnssec;
pub mod docxbib;
pub mod docxfile;
pub mod mathlin;
pub mod pdfedit;
pub mod pptxfile;
pub mod sheetchart;
pub mod signin;
pub mod sandbox;
pub mod secrets;
pub mod sheetnotes;
pub mod sheetpivot;
pub mod sheetlook;
pub mod eas;
pub mod federation;
pub mod fetch;
pub mod filebody;
pub mod filestore;
pub mod filetext;
pub mod focused;
mod form;
pub mod ews;
pub mod http;

/// serde `default` helper for boolean fields that default to `true`.
pub(crate) fn serde_true() -> bool {
    true
}
pub mod ical;
pub mod imap;
pub mod keyfile;
pub mod images;
pub mod mime;
pub mod mimeparts;
pub mod plans;
pub mod qr;
pub mod calendar_mirror;
pub mod call_log;
pub mod calls;
pub mod retention;
pub mod rooms;
pub mod model;
pub mod netlimit;
pub mod nextcloud;
pub mod notebooks;
pub mod office;
pub mod odf;
pub mod odswrite;
pub mod odtwrite;
pub mod odpwrite;
pub mod officejob;
pub mod officeprev;
pub mod oidc;
pub mod saml;
pub mod setup;
pub mod certificate;
pub mod apphosts;
pub mod antispam;
pub mod bimi;
pub mod branding;
pub mod pwa;
pub mod services;
pub mod features;
pub mod sysmon;
pub mod i18n;
pub mod sheetfile;
pub mod signatures;
pub mod page_templates;
pub mod forms;
pub mod groups;
pub mod health;
pub mod bookings;
pub mod webauthn;
pub mod antivirus;
pub mod compliance;
pub mod docs;
pub mod dms;
pub mod ediscovery;
pub mod site_templates;
pub mod sites;
pub mod thumbs;
pub mod smime;
pub mod smtp;
pub mod store;
pub mod tickets;
pub mod tls;
pub mod totp;
pub mod transport;
pub mod turn;
pub mod tzinfo;
pub mod updates;
pub mod usage;
pub mod views;
pub mod webinars;
pub mod webpush;
pub mod websocket;
pub mod whiteboard;
pub mod zipread;
pub mod webmail;
pub mod xml;
pub mod xlsxkeep;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use tokio::sync::Notify;
use tracing::{info, warn};

use app::App;
use config::Config;
use store::Store;

#[derive(Parser)]
#[command(name = "ondura-server", version, about = "Mail server with Exchange ActiveSync and EWS (mail, calendar, contacts, tasks)")]
struct Cli {
    /// Configuration file.
    #[arg(short, long, global = true, default_value = "/etc/ondura-server/config.toml", env = "ONDURA_CONFIG")]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum CertificateAction {
    /// Copy the certificate from certbot to the paths in [tls] (certbot's
    /// deploy hook; `--lineage` defaults to $RENEWED_LINEAGE or
    /// /etc/letsencrypt/live/<hostname>).
    Install {
        #[arg(long)]
        lineage: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (default).
    Serve,
    /// Write the documentation as static HTML pages into a folder (the
    /// server also serves it at /docs/).
    Docs {
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Write an example configuration file.
    Init {
        #[arg(long)]
        hostname: String,
        #[arg(long)]
        force: bool,
    },
    /// Manage mail domains.
    Domain {
        #[command(subcommand)]
        cmd: DomainCmd,
    },
    /// Manage accounts and mailboxes.
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Manage additional addresses of mailboxes.
    Alias {
        #[command(subcommand)]
        cmd: AliasCmd,
    },
    /// DKIM keys.
    Dkim {
        #[command(subcommand)]
        cmd: DkimCmd,
    },
    /// The keys and passwords that are sealed in the database.
    Secrets {
        #[command(subcommand)]
        cmd: SecretsCmd,
    },
    /// Provision a local PostgreSQL database and switch the configuration to
    /// it. Run as root after installing the `postgresql` package.
    SetupPostgres {
        /// PostgreSQL role to own the data. The service connects as this role
        /// over the local socket using peer authentication, so it must match
        /// the system user the service runs as. Defaults to "ondura".
        #[arg(long, default_value = "ondura")]
        role: String,
        /// Database name. Defaults to "ondura".
        #[arg(long, default_value = "ondura")]
        dbname: String,
        /// Connection string to store. Defaults to a local peer-auth socket URL
        /// built from --role and --dbname.
        #[arg(long)]
        url: Option<String>,
        /// Print the steps without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Get a Let's Encrypt certificate for the host name with certbot and
    /// keep it renewed. The running server answers the challenge itself, so
    /// port 80 stays with it. Run as root.
    Certificate {
        #[command(subcommand)]
        action: Option<CertificateAction>,
        /// Address for Let's Encrypt's expiry notices.
        #[arg(long)]
        email: Option<String>,
        /// More host names in the certificate (repeatable), e.g. autodiscover.example.com.
        #[arg(long = "domain")]
        domains: Vec<String>,
        /// Let's Encrypt's staging environment (untrusted test certificates).
        #[arg(long)]
        staging: bool,
        /// Test run with Let's Encrypt; nothing is saved.
        #[arg(long)]
        dry_run: bool,
        /// Don't check that the host name reaches this server first.
        #[arg(long)]
        skip_check: bool,
    },
    /// First-run setup: ensure a mail domain exists and create an admin
    /// mailbox. Safe to run again — existing domain and admin are kept.
    Bootstrap {
        /// Mail domain. Defaults to the server's host name with the first
        /// label removed (e.g. mail.example.com -> example.com).
        #[arg(long)]
        domain: Option<String>,
        /// Admin email address. Defaults to admin@<domain>.
        #[arg(long)]
        email: Option<String>,
        /// Admin password. A random one is generated and printed if omitted.
        #[arg(long)]
        password: Option<String>,
    },
    /// Show the DNS records a domain needs.
    Dns { domain: String },
    /// Show whether the DNS servers of this machine pass DNSSEC signatures on,
    /// and what other domains publish about their mail servers (DANE).
    Dane { domains: Vec<String> },
    /// Inspect the outbound queue.
    Queue {
        #[command(subcommand)]
        cmd: QueueCmd,
    },
}

#[derive(Subcommand)]
enum DomainCmd {
    Add { name: String },
    Remove { name: String },
    List,
}

#[derive(Subcommand)]
enum UserCmd {
    /// Create an account. Without --password a random one is printed.
    Add {
        email: String,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long)]
        password: Option<String>,
        /// May use the Admin Center.
        #[arg(long)]
        admin: bool,
        /// user, shared or room
        #[arg(long, default_value = "user")]
        kind: String,
        /// Create the account without a mailbox (no mail; Files, Sites,
        /// Tasks and Notes still work). A mailbox can be added later.
        #[arg(long)]
        no_mailbox: bool,
    },
    Passwd {
        email: String,
        #[arg(long)]
        password: Option<String>,
    },
    Admin {
        email: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Turn an account's mailbox on or off.
    Mailbox {
        email: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Hide an account from the address list (people search, pickers,
    /// recipient suggestions), or show it again. Mail still arrives.
    Hidden {
        email: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Turn off two-step sign-in for an account (lost phone); the person can
    /// then sign in with the password and set it up again.
    TwoStepReset { email: String },
    Delete { email: String },
    List,
}

#[derive(Subcommand)]
enum AliasCmd {
    /// `@example.com` is a catch-all address.
    Add { address: String, mailbox: String },
    Remove { address: String },
    List,
}

#[derive(Subcommand)]
enum DkimCmd {
    Generate { domain: String },
    Show { domain: String },
}

#[derive(Subcommand)]
enum SecretsCmd {
    /// Start over without `secrets.key` when it is lost for good. Domains get
    /// new DKIM keys; two-step sign-in and the passwords for other systems
    /// have to be set up again.
    Reset,
}

#[derive(Subcommand)]
enum QueueCmd {
    List,
    Retry { id: i64 },
    Delete { id: i64 },
}

fn open_store(cfg: &Config) -> Result<Store> {
    use crate::config::DbBackend;
    let (store, dir) = match cfg.database.backend {
        DbBackend::Sqlite => {
            let file = cfg.sqlite_path();
            (Store::open(&file)?, file.parent().map(Into::into))
        }
        // On another machine, or somewhere else on this one, it isn't there.
        DbBackend::Postgres => (connect_postgres_with_retry(&cfg.database.url)?, Some(PathBuf::from("/var/lib/postgresql"))),
    };
    if let Some(dir) = dir {
        store.is_in(dir);
    }
    store.secrets_in(&cfg.data_dir);
    Ok(store)
}

/// Connect to PostgreSQL, retrying for a while if it is not ready yet. On boot
/// the database server may still be starting when Ondura launches, so a single
/// failed connection must not keep the service down.
fn connect_postgres_with_retry(url: &str) -> Result<Store> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut attempt = 0u32;
    loop {
        match Store::connect_postgres(url) {
            Ok(store) => return Ok(store),
            Err(e) => {
                attempt += 1;
                if Instant::now() >= deadline {
                    return Err(e.context("PostgreSQL did not become reachable within 60s"));
                }
                warn!("PostgreSQL not ready yet (attempt {attempt}): {e:#}; retrying in 2s");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// Administrative commands usually run as root while the service runs as
/// its own user: hand files created by root over to the owner of the data
/// directory.
fn fix_ownership(cfg: &Config) {
    use std::os::unix::fs::MetadataExt;
    // Only the embedded SQLite database lives in data_dir; PostgreSQL manages
    // its own files.
    if cfg.database.backend != crate::config::DbBackend::Sqlite {
        return;
    }
    let Ok(dir) = std::fs::metadata(&cfg.data_dir) else { return };
    if dir.uid() == 0 {
        return;
    }
    let db = cfg.sqlite_path();
    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!("{}{suffix}", db.display()));
        if std::fs::metadata(&path).is_ok_and(|m| m.uid() == 0) {
            let _ = std::os::unix::fs::chown(&path, Some(dir.uid()), Some(dir.gid()));
        }
    }
}

/// Runs blocking work (password hashing, parsing a large file) from async
/// code without holding up the other tasks of this worker thread: on the
/// multi-threaded runtime the worker hands them to another thread while this
/// runs. On a single-threaded runtime (tests) it just runs.
pub fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// A tick every `seconds`, the first at once. After one that came late the
/// next is as far away as ever: what a loop didn't get to while the database
/// was away isn't made up for by running many times in a row.
pub(crate) fn every(seconds: u64) -> tokio::time::Interval {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(seconds));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

/// `s` on one line: line ends and other control characters written out
/// (`\n`, `\u{1b}`).
fn one_line(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains(char::is_control) {
        return s.into();
    }
    s.chars().fold(String::with_capacity(s.len() + 8), |mut out, c| {
        if c.is_control() { out.extend(c.escape_default()) } else { out.push(c) }
        out
    }).into()
}

/// What gets into the log: `ONDURA_LOG`, or from `info` on. The library
/// behind the call relay is left out unless it is asked for (`turn=debug`):
/// it writes a line for every packet a stranger sends to an open relay port,
/// and the journal drops everything of a service that says too much.
fn log_filter(wanted: &str) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_new(if wanted.trim().is_empty() { "info" } else { wanted }).unwrap_or_else(|_| EnvFilter::new("info"));
    if wanted.contains("turn=") { filter } else { filter.add_directive("turn=off".parse().expect("a directive")) }
}

/// Start the server log. One event is one line: log entries quote what
/// strangers sent (a sign-in name, an error about their message), which must
/// not add lines of its own or steer the terminal the log is read in.
fn log_lines(filter: tracing_subscriber::EnvFilter) {
    use tracing_subscriber::field::MakeExt;
    let fields = tracing_subscriber::fmt::format::debug_fn(|w, field, value| {
        let value = format!("{value:?}");
        match field.name() {
            "message" => write!(w, "{}", one_line(&value)),
            name => write!(w, "{name}={}", one_line(&value)),
        }
    });
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).fmt_fields(fields.delimited(" ")).init();
}

pub fn run() -> Result<()> {
    // Started by the server itself to run an external tool boxed in, or for
    // a job on an uploaded file.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == sandbox::LAUNCHER) {
        return Err(sandbox::launch(&args[2..]));
    }
    if args.get(1).is_some_and(|a| a == officejob::WORKER) {
        return officejob::worker();
    }
    let cli = Cli::parse();
    log_lines(log_filter(&std::env::var("ONDURA_LOG").unwrap_or_default()));
    let _ = rustls::crypto::ring::default_provider().install_default();

    if let Some(Command::Docs { out }) = &cli.command {
        let n = docs::export(out, env!("CARGO_PKG_VERSION"))?;
        println!("{n} pages written to {} (open index.html).", out.display());
        return Ok(());
    }
    if let Some(Command::Init { hostname, force }) = &cli.command {
        if cli.config.exists() && !force {
            bail!("{} already exists (use --force to overwrite)", cli.config.display());
        }
        if let Some(dir) = cli.config.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&cli.config, Config::example(hostname))?;
        println!("Wrote {}", cli.config.display());
        return Ok(());
    }
    let cfg = Config::load(&cli.config)?;
    sandbox::keep_out([Some(cli.config.clone()), Some(cfg.data_dir.clone()), Some(cfg.cloud.files_dir(&cfg.data_dir)), cfg.tls.key.clone()].into_iter().flatten().collect());
    model::set_default_tz(cfg.time_zone.parse().map_err(|_| anyhow!("invalid time zone"))?);
    model::set_public_host(&cfg.hostname);

    let command = cli.command.unwrap_or(Command::Serve);
    if let Command::SetupPostgres { role, dbname, url, dry_run } = command {
        return setup::setup_postgres(&cli.config, &role, &dbname, url, dry_run);
    }
    if let Command::Certificate { action, email, domains, staging, dry_run, skip_check } = command {
        return match action {
            Some(CertificateAction::Install { lineage }) => certificate::install(&cfg, lineage),
            None => certificate::obtain(&cli.config, &cfg, certificate::Request { email, domains, staging, dry_run, skip_check }),
        };
    }
    if let Command::Dane { domains } = command {
        let dnssec = dnssec::Dnssec::system();
        let report = smtp::outbound::dane_report(&cfg.smtp, &dnssec, &domains);
        print!("{}", tokio::runtime::Runtime::new()?.block_on(report)?);
        return Ok(());
    }
    if matches!(command, Command::Serve) {
        // Hand any root-created database files to the data-directory owner (in
        // case the server was ever started by hand as root), then fail early
        // with a clear message if the database still isn't writable — rather
        // than letting the first write log a cryptic "readonly database".
        fix_ownership(&cfg);
        preflight_storage(&cfg)?;
        // Every connection is an open file. Without a service unit the limit
        // is often 1,024, which is soon reached.
        #[cfg(target_os = "linux")]
        let _ = rlimit::increase_nofile_limit(1 << 16);
        return tokio::runtime::Builder::new_multi_thread().thread_stack_size(STACK).enable_all().build()?.block_on(serve(cfg, cli.config.clone()));
    }
    // Admin commands run by a person: with a local peer-authenticated
    // PostgreSQL database, connecting only works as the service user, so when
    // run as root re-run the command as that user.
    if let Some(code) = reexec_as_service_user(&cfg)? {
        std::process::exit(code);
    }
    let result = run_command(&cfg, command);
    fix_ownership(&cfg);
    result
}

/// The stack of each thread that works for clients. An ordinary request needs
/// some 300 KB of it (in a debug build several times that), and whatever is
/// nested in what it reads comes on top. A thread that runs out of its stack
/// takes the whole server with it. (Only what is used takes memory. The tests
/// get the same, see `.cargo/config.toml`.)
const STACK: usize = 8 << 20;

/// Whether the current process is running as root (real uid 0).
fn process_is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").map(|m| m.uid() == 0).unwrap_or(false)
}

/// The `user=` value of a libpq connection string.
fn url_user(url: &str) -> Option<&str> {
    url.split_whitespace().find_map(|kv| kv.strip_prefix("user="))
}

/// True when the URL points at a local Unix-socket PostgreSQL with no password,
/// i.e. a connection that relies on peer authentication (the OS user must match
/// the role).
fn is_local_peer_auth(url: &str) -> bool {
    let socket_host = url.split_whitespace().any(|kv| kv.strip_prefix("host=").is_some_and(|h| h.starts_with('/')));
    let has_password = url.split_whitespace().any(|kv| kv.starts_with("password="));
    socket_host && !has_password
}

/// When an admin command is run as root against a local peer-authenticated
/// PostgreSQL database, re-run the same command as the service user (the `user=`
/// role in the URL, which matches the OS user), so the connection succeeds.
/// Returns the child's exit code when it re-ran, or `None` when no re-exec was
/// needed (so the caller continues normally).
fn reexec_as_service_user(cfg: &Config) -> Result<Option<i32>> {
    if cfg.database.backend != crate::config::DbBackend::Postgres || !process_is_root() || !is_local_peer_auth(&cfg.database.url) {
        return Ok(None);
    }
    let Some(user) = url_user(&cfg.database.url) else { return Ok(None) };
    let exe = std::env::current_exe().context("find own executable")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let status = std::process::Command::new("runuser")
        .arg("-u")
        .arg(user)
        .arg("--")
        .arg(&exe)
        .args(&args)
        .status()
        .with_context(|| format!("re-run the command as user '{user}'. Run it directly as that user instead: sudo -u {user} ondura-server ..."))?;
    Ok(Some(status.code().unwrap_or(1)))
}

/// Derive the mail domain from the server host name: drop the first label when
/// there are three or more (mail.example.com -> example.com), otherwise keep the
/// host name (example.com -> example.com).
fn mail_domain_from_host(hostname: &str) -> String {
    let h = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = h.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() >= 3 { labels[1..].join(".") } else { h }
}

/// Check that the SQLite database and its directory are writable by the current
/// user before serving, turning a later "attempt to write a readonly database"
/// into an actionable error at startup.
fn preflight_storage(cfg: &Config) -> Result<()> {
    // Every backend keeps files in data_dir (cloud files, keys, thumbnails).
    data_dir_writable(cfg)?;
    if cfg.database.backend == crate::config::DbBackend::Postgres {
        // Serving by hand as root can't peer-authenticate as the service role;
        // the service is meant to run under systemd as that user.
        if process_is_root() && is_local_peer_auth(&cfg.database.url) && let Some(user) = url_user(&cfg.database.url) {
            bail!(
                "PostgreSQL uses peer authentication as the '{user}' role, but this process runs as root, so it cannot connect.\n  Start the server through systemd (it runs as '{user}'):\n    systemctl start ondura-server\n  Or, to run it by hand, run it as that user:\n    sudo -u {user} ondura-server serve"
            );
        }
        return Ok(());
    }
    if cfg.database.backend != crate::config::DbBackend::Sqlite {
        return Ok(());
    }
    let db = cfg.sqlite_path();
    if db.exists() && std::fs::OpenOptions::new().write(true).open(&db).is_err() {
        bail!(
            "database {} exists but is not writable by this user.\n  This usually means it was created while running as root. Fix ownership with:\n    sudo systemctl stop ondura-server\n    sudo chown -R ondura:ondura {}\n    sudo systemctl start ondura-server",
            db.display(),
            cfg.data_dir.display()
        );
    }
    Ok(())
}

/// The data directory (and a separate cloud files directory) must be writable.
/// A read-only file system usually means the systemd unit's sandbox doesn't
/// allow the path, so say how to allow it.
fn data_dir_writable(cfg: &Config) -> Result<()> {
    let mut dirs = vec![cfg.data_dir.clone()];
    let files = cfg.cloud.files_dir(&cfg.data_dir);
    if cfg.cloud.enabled && !files.starts_with(&cfg.data_dir) {
        dirs.push(files);
    }
    for dir in dirs {
        let _ = std::fs::create_dir_all(&dir);
        let probe = dir.join(".ondura-write-test");
        match std::fs::write(&probe, b"") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
            }
            Err(e) if e.raw_os_error() == Some(30) => bail!(
                "directory {d} is on a read-only file system for this service ({e}).\n  The systemd unit only allows writing to some paths. Allow this one with:\n    sudo systemctl edit ondura-server\n  and add:\n    [Service]\n    ReadWritePaths={d}\n  then: sudo systemctl restart ondura-server",
                d = dir.display()
            ),
            Err(e) => bail!(
                "directory {d} is not writable ({e}).\n  The service runs as the 'ondura' user. Fix ownership with:\n    sudo chown -R ondura:ondura {d}",
                d = dir.display()
            ),
        }
    }
    Ok(())
}

fn run_command(cfg: &Config, command: Command) -> Result<()> {
    let cfg = cfg.clone();
    match command {
        Command::Serve | Command::SetupPostgres { .. } | Command::Certificate { .. } => unreachable!(),
        Command::Init { .. } | Command::Docs { .. } | Command::Dane { .. } => unreachable!(),
        Command::Domain { cmd } => {
            let s = open_store(&cfg)?;
            match cmd {
                DomainCmd::Add { name } => {
                    s.add_domain(&name)?;
                    if s.dkim(&name)?.is_none() {
                        smtp::dkim::generate(&s, &store::normalize_domain(&name)?)?;
                    }
                    println!("Domain {name} added. DNS records:\n");
                    print_dns(&s, &cfg, &store::normalize_domain(&name)?);
                }
                DomainCmd::Remove { name } => s.remove_domain(&name)?,
                DomainCmd::List => s.domains()?.iter().for_each(|d| println!("{d}")),
            }
            Ok(())
        }
        Command::User { cmd } => {
            let s = open_store(&cfg)?;
            let find = |email: &str| s.user_by_email(email)?.ok_or_else(|| anyhow!("no mailbox {email}"));
            match cmd {
                UserCmd::Add { email, name, password, admin, kind, no_mailbox } => {
                    if !matches!(kind.as_str(), "user" | "shared" | "room") {
                        bail!("kind must be user, shared or room");
                    }
                    let generated = password.is_none();
                    let password = password.unwrap_or_else(auth::random_password);
                    let u = s.create_user(&email, &name, &password, &kind)?;
                    if admin {
                        s.update_user(u.id, None, None, Some(true), None)?;
                    }
                    if no_mailbox {
                        s.set_mailbox(u.id, false)?;
                    }
                    println!("{} {} created.", if no_mailbox { "Account" } else { "Mailbox" }, u.email);
                    if generated && kind == "user" {
                        println!("Password: {password}");
                    }
                }
                UserCmd::Passwd { email, password } => {
                    let u = find(&email)?;
                    let generated = password.is_none();
                    let password = password.unwrap_or_else(auth::random_password);
                    s.set_password(u.id, &password)?;
                    // Whoever knew the old one is signed out (app passwords stay).
                    s.end_other_sessions(u.id, "")?;
                    if generated {
                        println!("New password: {password}");
                    }
                }
                UserCmd::Admin { email, state } => {
                    let u = find(&email)?;
                    s.update_user(u.id, None, None, Some(state == "on"), None)?;
                }
                UserCmd::Mailbox { email, state } => {
                    let u = find(&email)?;
                    s.set_mailbox(u.id, state == "on")?;
                    println!("Mailbox for {} turned {}.", u.email, state);
                }
                UserCmd::Hidden { email, state } => {
                    let u = find(&email)?;
                    s.set_hidden(u.id, state == "on")?;
                    println!("{} is {} the address list.", u.email, if state == "on" { "hidden from" } else { "shown in" });
                }
                UserCmd::TwoStepReset { email } => {
                    let u = find(&email)?;
                    s.totp_disable(u.id)?;
                    let n = s.delete_passkeys_of(u.id)?;
                    println!("Two-step sign-in turned off for {} ({n} passkeys removed).", u.email);
                }
                UserCmd::Delete { email } => {
                    let u = find(&email)?;
                    s.delete_user(u.id)?;
                }
                UserCmd::List => {
                    let stats = s.user_stats()?;
                    for u in s.users()? {
                        let (items, bytes) = stats.get(&u.id).copied().unwrap_or((0, 0));
                        println!(
                            "{:<40} {:<6} {:<25} {:>7} items {:>9} KB{}{}",
                            u.email,
                            u.kind,
                            u.name,
                            items,
                            bytes / 1024,
                            if u.is_admin { "  admin" } else { "" },
                            if u.enabled { "" } else { "  disabled" }
                        );
                    }
                }
            }
            Ok(())
        }
        Command::Alias { cmd } => {
            let s = open_store(&cfg)?;
            match cmd {
                AliasCmd::Add { address, mailbox } => {
                    let u = s.user_by_email(&mailbox)?.ok_or_else(|| anyhow!("no mailbox {mailbox}"))?;
                    s.add_alias(&address, u.id)?;
                }
                AliasCmd::Remove { address } => s.remove_alias(&address)?,
                AliasCmd::List => {
                    for (a, id) in s.aliases()? {
                        let target = s.user(id)?.map(|u| u.email).unwrap_or_default();
                        println!("{a:<40} -> {target}");
                    }
                }
            }
            Ok(())
        }
        Command::Dkim { cmd } => {
            let s = open_store(&cfg)?;
            let key = match cmd {
                DkimCmd::Generate { domain } => smtp::dkim::generate(&s, &store::normalize_domain(&domain)?)?,
                DkimCmd::Show { domain } => s.dkim(&domain)?.ok_or_else(|| anyhow!("no DKIM key for {domain}"))?,
            };
            println!("{}", smtp::dkim::dns_line(&key));
            Ok(())
        }
        Command::Secrets { cmd: SecretsCmd::Reset } => {
            let gone = open_store(&cfg)?.reset_secrets()?;
            for key in &gone.dkim {
                println!("New DKIM key for {}. Publish it in the DNS:\n  {}", key.domain, smtp::dkim::dns_line(key));
            }
            for email in &gone.two_step {
                println!("Two-step sign-in is off for {email}.");
            }
            for section in gone.settings {
                println!("Enter again in the Admin Center: {}.", match section {
                    "oidc" => "the client secret for single sign-on, which is off until then",
                    "ldap" => "the password for the directory, whose sync is off until then",
                    "ice" => "the password of the TURN server",
                    _ => "the GIPHY key",
                });
            }
            println!("What was sealed with the old key is gone. Start the server again: sudo systemctl start ondura-server");
            Ok(())
        }
        Command::Dns { domain } => {
            let s = open_store(&cfg)?;
            print_dns(&s, &cfg, &domain.to_ascii_lowercase());
            Ok(())
        }
        Command::Bootstrap { domain, email, password } => {
            let s = open_store(&cfg)?;
            let domain = domain
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| mail_domain_from_host(&cfg.hostname));
            let norm = store::normalize_domain(&domain)?;

            // Ensure the domain exists (idempotent) with a DKIM key.
            s.add_domain(&domain)?;
            if s.dkim(&domain)?.is_none() {
                smtp::dkim::generate(&s, &norm)?;
            }

            // Ensure an admin mailbox exists.
            let email = email.map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).unwrap_or_else(|| format!("admin@{norm}"));
            if let Some(existing) = s.user_by_email(&email)? {
                println!("Admin mailbox {} already exists; leaving it unchanged.", existing.email);
            } else {
                let generated = password.is_none();
                let password = password.unwrap_or_else(auth::random_password);
                let u = s.create_user(&email, "Administrator", &password, "user")?;
                s.update_user(u.id, None, None, Some(true), None)?;
                println!("Admin mailbox {} created.", u.email);
                if generated {
                    println!("Password: {password}");
                    println!("Write this down now — it is not stored anywhere and not shown again.");
                }
            }
            println!("\nDNS records for {norm}:\n");
            print_dns(&s, &cfg, &norm);
            Ok(())
        }
        Command::Queue { cmd } => {
            let s = open_store(&cfg)?;
            match cmd {
                QueueCmd::List => {
                    s.each_queued(|m, _| {
                        let when = chrono::DateTime::from_timestamp(m.next_attempt, 0).unwrap_or_default();
                        println!("#{:<6} {:<35} -> {}  attempts {}  next {}  {}", m.id, m.sender, m.recipients.join(", "), m.attempts, when.format("%Y-%m-%d %H:%M"), m.last_error);
                        true
                    })?;
                }
                QueueCmd::Retry { id } => s.retry_now(id)?,
                QueueCmd::Delete { id } => s.dequeue(id)?,
            }
            Ok(())
        }
    }
}

fn print_dns(s: &Store, cfg: &Config, domain: &str) {
    for r in dns::records(s, &cfg.hostname, cfg.mail_host(), domain) {
        println!("{:<45} {:<6} {}\n    ; {}{}", r.name, r.kind, r.value, r.purpose, if r.optional { " (optional)" } else { "" });
    }
    println!("\n; {}", dns::host_hint(&cfg.hostname, cfg.mail_host()));
}

async fn serve(cfg: Config, config_path: std::path::PathBuf) -> Result<()> {
    let _ = admin::started();
    sysmon::spawn();
    let store = open_store(&cfg)?;
    store.seal_secrets().context("open the keys and passwords in the database")?;
    let mut reloaders = Vec::new();
    let (smtp_tls, https_tls) = match (&cfg.tls.cert, &cfg.tls.key) {
        (Some(cert), Some(key)) => {
            // Generate a self-signed certificate if none exists yet, so the
            // server always starts; a real certificate replaces it later.
            tls::ensure_self_signed(cert, key, &[cfg.hostname.as_str(), cfg.mail_host()]).context("ensure a TLS certificate exists")?;
            let (smtp, r1) = tls::server_config(cert, key, &[]).context("load TLS certificate")?;
            let (https, r2) = tls::server_config(cert, key, &[b"h2", b"http/1.1"])?;
            reloaders.push(r1);
            reloaders.push(r2);
            (Some(smtp), Some(https))
        }
        _ => {
            warn!("no TLS certificate configured: HTTPS, STARTTLS and port 465 are disabled");
            (None, None)
        }
    };
    tls::spawn_reloader(reloaders.clone());
    let dns = smtp::resolver(dnssec::system_dns());
    if dns.is_none() {
        warn!("no DNS resolver available: SPF/DKIM/DMARC checks and MX delivery will fail");
    }
    let app = Arc::new(App { cfg: crate::app::LiveConfig::new(cfg.clone()), config_path: Some(config_path), store, settings: std::sync::RwLock::new(crate::app::SettingsOverrides::default()), smtp_tls, https_tls, dns, dnssec: Some(dnssec::Dnssec::system()), queue_wake: Notify::new(), calls: Default::default(), copies: Default::default(), services: Default::default(), rooms: Default::default() });
    app.load_settings().context("read the settings of the Admin Center")?;
    if app.store.users()?.is_empty() {
        warn!("no mailboxes yet: run `ondura-server bootstrap` to create your mail domain and an admin mailbox in one step");
    }

    // Every listener and worker runs on its own (see `services`).
    services::start_all(&app)?;
    info!(hostname = %cfg.hostname, mail_hostname = %cfg.mail_host(), version = env!("CARGO_PKG_VERSION"), "Ondura Server started");

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
            // SIGHUP (`systemctl reload ondura-server`): read the configuration
            // again and take up a renewed certificate at once.
            _ = hup.recv() => {
                reloaders.iter().for_each(|r| r());
                match app.reload_config() {
                    Ok(r) => {
                        info!(changed = ?r.changed, restarted = ?r.restarted, needs_restart = ?r.needs_restart, "configuration reloaded");
                        app.store.audit("system", "config.reload", &serde_json::to_string(&r).unwrap_or_default());
                    }
                    Err(e) => warn!("configuration not reloaded: {e:#}"),
                }
            }
        }
    }
    info!("shutting down");
    Ok(())
}

/// The background jobs: clean-ups, search indexing, directory sync,
/// retention, calendar subscriptions (service `jobs`).
pub(crate) async fn jobs_loop(feeds: Arc<App>) -> Result<()> {
    // Subscribed calendars due for a refresh (network fetches, so apart
    // from the jobs above).
    let mut tick = every(300);
    let mut rounds: u64 = 0;
    loop {
        tick.tick().await;
        rounds += 1;
        // Once a day (and shortly after start): drop pictures no note or
        // document uses any more, after 30 days.
        if rounds % 288 == 2 {
            match services::held("picture clean-up", || feeds.store.purge_unused_images(30 * 86_400)) {
                Some(Ok(n)) if n > 0 => tracing::info!(removed = n, "unused pictures removed"),
                Some(Err(e)) => tracing::warn!("picture clean-up failed: {e:#}"),
                _ => {}
            }
        }
        // Every hour: documents of opened files that were deleted.
        if rounds % 12 == 4 {
            match feeds.store.prune_office_sessions() {
                Ok(gone) => webmail::office_api::forget_originals(&feeds, &gone),
                Err(e) => tracing::warn!("clean-up of opened files failed: {e:#}"),
            }
        }
        // The text of new and changed files, for search.
        {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || filetext::index_files(&app, 200)).await;
        }
        // Edits in the browser nobody wrote to the file yet.
        {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || webmail::office_api::save_idle(&app)).await;
        }
        // Monday mornings: the weekly site digest.
        let app = feeds.clone();
        services::apart("the site digest", async move { digest::run(&app).await }).await;
        // Mail held in the quarantine: tell the recipients.
        let app = feeds.clone();
        services::apart("the quarantine notices", async move { quarantine::notify(&app).await }).await;
        // Many files deleted in a drive: tell its owner.
        let app = feeds.clone();
        services::apart("the notices about deleted files", async move { deletions::notify(&app).await }).await;
        // Directory sync from LDAP / AD when it is due.
        {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || dirsync::run_if_due(&app)).await;
        }
        // Once a day: old quarantined mail.
        if rounds % 288 == 2 {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || quarantine::purge(&app)).await;
        }
        // Chat messages deleted over an hour ago lose what was kept for undoing.
        {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || webmail::chat_api::purge_deleted(&app)).await;
        }
        // Once a day: form uploads never sent with an answer.
        if rounds % 288 == 2 {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || webmail::forms_api::purge_pending(&app)).await;
        }
        // Once a day: chunked uploads that were never finished, and what is
        // left of files that weren't stored when the server was stopped.
        if rounds % 288 == 2 {
            let app = feeds.clone();
            let _ = tokio::task::spawn_blocking(move || {
                nextcloud::chunks::purge(&app);
                filestore::tidy(&app);
            })
            .await;
        }
        // Once a day: old mail into the online archives.
        if rounds % 288 == 2 {
            let store = feeds.store.clone();
            match tokio::task::spawn_blocking(move || store.run_online_archive(None, store::now())).await {
                Ok(Ok(n)) if n > 0 => tracing::info!(moved = n, "messages moved into online archives"),
                Ok(Err(e)) => tracing::warn!("online archive failed: {e:#}"),
                _ => {}
            }
        }
        // Once a day: retention of mail and files.
        if rounds % 288 == 3 {
            let policy = feeds.retention();
            if !policy.is_off() {
                let store = feeds.store.clone();
                match tokio::task::spawn_blocking(move || store.apply_retention(&policy, store::now())).await {
                    Ok(Ok(n)) if n > 0 => {
                        tracing::info!(removed = n, "messages removed by the retention policy");
                        feeds.store.audit("system", "retention.purge", &n.to_string());
                    }
                    Ok(Err(e)) => tracing::warn!("retention failed: {e:#}"),
                    _ => {}
                }
                let store = feeds.store.clone();
                match tokio::task::spawn_blocking(move || store.apply_file_retention(&policy, store::now())).await {
                    Ok(Ok(r)) => {
                        webmail::drive_api::purge_retained(&feeds, &r);
                        if r.items > 0 || !r.versions.is_empty() {
                            tracing::info!(items = r.items, versions = r.versions.len(), "files removed by the retention policy");
                            feeds.store.audit("system", "retention.files", &format!("{} items, {} versions", r.items, r.versions.len()));
                        }
                    }
                    Ok(Err(e)) => tracing::warn!("file retention failed: {e:#}"),
                    _ => {}
                }
            }
        }
        let app = feeds.clone();
        services::apart("refreshing subscribed calendars", async move { webmail::calendar_api::refresh_subscriptions(&app).await }).await;
        let app = feeds.clone();
        services::apart("refreshing revocation lists", async move { smime::refresh_crls(&app.store).await }).await;
        if let Err(e) = crate::blocking(|| feeds.store.purge_audit(feeds.audit_retention_days())) {
            tracing::warn!("clean-up of the audit log failed: {e:#}");
        }
    }
}

/// Scheduled sending and snoozed mail (service `scheduler`).
pub(crate) async fn scheduler_loop(later: Arc<App>) -> Result<()> {
    // Messages scheduled with "send later", and snoozed messages coming back.
    let mut tick = every(30);
    loop {
        tick.tick().await;
        webmail::mail_api::send_due(&later).await;
        webmail::mail_api::wake_snoozed(&later);
        webmail::chat_api::send_scheduled(&later);
    }
}

/// Database upkeep (service `maintenance`).
pub(crate) async fn maintenance_loop(maintenance: Arc<App>) -> Result<()> {
    let mut tick = every(6 * 3600);
    loop {
        tick.tick().await;
        if let Err(e) = maintenance.store.prune(60) {
            warn!("maintenance: {e:#}");
        }
        if let Err(e) = maintenance.store.greylist_prune(crate::store::now()) {
            warn!("maintenance: greylist: {e:#}");
        }
        let keep = i64::from(maintenance.mail_log_days());
        if keep > 0
            && let Err(e) = maintenance.store.mail_log_prune(crate::store::now() - keep * 86_400)
        {
            warn!("maintenance: mail log: {e:#}");
        }
    }
}

#[cfg(test)]
mod bootstrap_tests {
    use super::{is_local_peer_auth, mail_domain_from_host, one_line, url_user};

    #[test]
    fn log_values_stay_on_their_line() {
        assert_eq!(one_line("niklas@example.com"), "niklas@example.com");
        assert_eq!(one_line("bot\r\nINFO sign-in user=ä\u{1b}[2J"), "bot\\r\\nINFO sign-in user=ä\\u{1b}[2J");
    }

    #[test]
    fn the_relay_library_stays_out_of_the_log() {
        let set = |wanted: &str| super::log_filter(wanted).to_string();
        assert!(set("").contains("info") && set("").contains("turn=off"));
        assert!(set("debug").contains("debug") && set("debug").contains("turn=off"));
        assert!(!set("info,turn=debug").contains("turn=off") && set("no[t a filter").contains("info"));
    }

    #[test]
    fn domain_derived_from_host() {
        assert_eq!(mail_domain_from_host("mail.mirranet.de"), "mirranet.de");
        assert_eq!(mail_domain_from_host("mx1.sub.example.com"), "sub.example.com");
        assert_eq!(mail_domain_from_host("example.com"), "example.com");
        assert_eq!(mail_domain_from_host("MAIL.Example.COM"), "example.com");
    }

    #[test]
    fn peer_auth_detection() {
        assert!(is_local_peer_auth("host=/var/run/postgresql user=ondura dbname=ondura"));
        // A password means password auth, which works for any OS user.
        assert!(!is_local_peer_auth("host=/var/run/postgresql user=ondura password=x dbname=ondura"));
        // A TCP host is not peer auth.
        assert!(!is_local_peer_auth("host=localhost user=ondura dbname=ondura"));
        assert_eq!(url_user("host=/var/run/postgresql user=ondura dbname=ondura"), Some("ondura"));
    }
}

#[cfg(test)]
mod hostile_text;
#[cfg(test)]
mod office_robustness;
