//! SMTP: receiving mail from other servers (port 25), submission by mail
//! clients (587 with STARTTLS, 465 with implicit TLS) and the outbound queue.

pub mod author;
pub mod conn;
pub mod dane;
pub mod delivery;
pub mod dkim;
pub mod mtasts;
pub mod outbound;
pub mod spam;
pub mod submit;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hickory_resolver::config::{ResolverConfig, ResolverOpts};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::antispam;
use crate::app::Shared;
use crate::auth;
use crate::groups::Group;
use crate::mime;
use crate::store::{Store, User};
use crate::maillog::{self, Direction, Event, Outcome};
use crate::netlimit::{self, Hold, Pool, Tally};
use author::Author;
use conn::{Conn, DataError, Stream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Port 25: mail for local mailboxes from other servers.
    Inbound,
    /// Port 587: authenticated submission, STARTTLS.
    Submission,
    /// Port 465: authenticated submission, implicit TLS.
    Submissions,
}

/// Maximum simultaneous SMTP connections across all clients.
const MAX_CONNECTIONS: usize = 512;
/// Maximum simultaneous SMTP connections from a single remote IP, and of an
/// account once it has signed in.
const MAX_CONNECTIONS_PER_IP: usize = 20;
const MAX_CONNECTIONS_PER_ACCOUNT: usize = 100;
/// How long a mail program may take to sign in.
const SIGN_IN_WITHIN: Duration = Duration::from_secs(180);
/// Commands without a message, and refused recipients, that end a
/// connection: a stranger's, and that of someone signed in.
const MOST_FOR_NOTHING: [u32; 2] = [100, 1000];

pub async fn serve(app: Shared, addr: SocketAddr, mode: Mode) -> Result<()> {
    let listener = TcpListener::bind(addr).await.map_err(|e| anyhow::anyhow!("bind SMTP {addr}: {e}"))?;
    info!(%addr, ?mode, "SMTP listening");
    let pool = Pool::connections(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_IP);
    loop {
        let (tcp, peer) = netlimit::accept(&listener, "SMTP").await;
        let Some(hold) = pool.admit(peer.ip()) else {
            debug!(%peer, "SMTP connection refused: limit reached");
            // Drop without a banner; a well-behaved peer retries later.
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = hold.unless_ended(app.rooms.mail_turns.run(Some(&hold), session(app.clone(), tcp, peer, mode, &hold))).await {
                debug!(%peer, "SMTP session ended: {e}");
            }
        });
    }
}

/// Nothing is wrong with the message or the address, only the server can't
/// tell at the moment (a database that starts again): the other side keeps
/// the message and comes back. Anything with a 5 in front would send it back
/// to its sender for good.
const LATER: &str = "451 4.3.0 Try again later";

struct Rcpt {
    address: String,
    /// Local mailbox, if any.
    user_id: Option<i64>,
}

/// What an address stands for here.
enum Behind {
    Mailbox(User),
    List(Group),
    Nobody,
    /// The domain isn't one of this server's.
    Elsewhere,
}

impl Behind {
    fn of(store: &Store, address: &str) -> Result<Behind> {
        if !store.is_local_domain(address.rsplit_once('@').map(|(_, d)| d).unwrap_or_default())? {
            return Ok(Behind::Elsewhere);
        }
        if let Some((id, _)) = store.resolve_address(address)? {
            return Ok(store.user(id)?.map_or(Behind::Nobody, Behind::Mailbox));
        }
        Ok(store.group_by_address(address)?.filter(|g| g.kind == "list").map_or(Behind::Nobody, Behind::List))
    }
}

/// Messages that reached some of their recipients before the rest failed for
/// now, and who has them. The sending server only hears one answer for all
/// and repeats the message for everyone.
#[derive(Default)]
struct HalfDone(HashMap<[u8; 32], (Instant, HashSet<i64>)>);

impl HalfDone {
    const MOST: usize = 1000;
    /// Longer than servers keep trying.
    const KEPT: Duration = Duration::from_secs(6 * 86_400);

    fn all() -> std::sync::MutexGuard<'static, HalfDone> {
        static ALL: std::sync::LazyLock<Mutex<HalfDone>> = std::sync::LazyLock::new(Default::default);
        ALL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key(sender: &str, raw: &[u8]) -> [u8; 32] {
        let mut c = ring::digest::Context::new(&ring::digest::SHA256);
        c.update(sender.as_bytes());
        c.update(b"\0");
        c.update(raw);
        c.finish().as_ref().try_into().expect("32 bytes")
    }

    fn take(&mut self, key: &[u8; 32]) -> HashSet<i64> {
        self.0.remove(key).map(|(_, who)| who).unwrap_or_default()
    }

    fn keep(&mut self, key: [u8; 32], who: HashSet<i64>) {
        if who.is_empty() {
            return;
        }
        self.0.retain(|_, (at, _)| at.elapsed() < HalfDone::KEPT);
        if self.0.len() >= HalfDone::MOST
            && let Some(oldest) = self.0.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| *k)
        {
            self.0.remove(&oldest);
        }
        self.0.insert(key, (Instant::now(), who));
    }
}

struct Session {
    app: Shared,
    peer: SocketAddr,
    mode: Mode,
    helo: Option<String>,
    user: Option<User>,
    /// What the sign-in rests on; looked at again for every message.
    standing: Option<auth::Standing>,
    mail_from: Option<String>,
    rcpts: Vec<Rcpt>,
    bad_commands: u32,
    /// Commands since the last message, and recipients refused so far.
    commands: u32,
    refused: u32,
    auth_failures: u32,
    /// Why the last AUTH was refused for now (not a wrong password).
    later: Option<&'static str>,
    /// What the spam checks found out about the connecting server
    /// (inbound, once per connection).
    client: Option<antispam::Client>,
    /// What decided a refusal of the current message, in more detail than
    /// the SMTP reply tells the other server (for the mail log).
    refusal: Option<String>,
    /// SPF result for an envelope sender: (sender, pass).
    spf: Option<(String, Option<bool>)>,
}

const MAX_RCPTS: usize = 500;

/// One connection; `hold` counts it (see [`Pool`]).
pub async fn session(app: Shared, tcp: tokio::net::TcpStream, peer: SocketAddr, mode: Mode, hold: &Arc<Hold>) -> std::io::Result<()> {
    let sign_in_by = tokio::time::Instant::now() + SIGN_IN_WITHIN;
    let _ = tcp.set_nodelay(true);
    // A dual-stack listener reports IPv4 clients as ::ffff:a.b.c.d. Reverse
    // DNS, SPF and the blocklists have to see the IPv4 address: as an IPv6
    // address it has no PTR record and matches no ip4: mechanism, so every
    // IPv4 server would look unknown.
    let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
    let mut conn = Conn::new(Stream::Plain(tcp));
    if mode == Mode::Submissions {
        let Some(tls) = app.smtp_tls.clone() else { return Ok(()) };
        conn.accept_tls(TlsAcceptor::from(tls)).await?;
    }
    // The message being received.
    let room = app.mail_room().begin(peer.ip(), true, Some(hold));
    let mut s = Session { app, peer, mode, helo: None, user: None, standing: None, mail_from: None, rcpts: Vec::new(), bad_commands: 0, commands: 0, refused: 0, auth_failures: 0, later: None, client: None, refusal: None, spf: None };
    conn.reply(&format!("220 {} ESMTP Ondura Server ready", s.app.mail_hostname())).await?;
    loop {
        let mut by = tokio::time::Instant::now() + conn.timeout;
        if s.mode != Mode::Inbound && s.user.is_none() {
            by = by.min(sign_in_by);
        }
        let Some(line) = conn.read_line_by(4096, by).await? else { return Ok(()) };
        let (verb, arg) = match line.split_once(' ') {
            Some((v, a)) => (v.to_ascii_uppercase(), a.trim().to_string()),
            None => (line.trim().to_ascii_uppercase(), String::new()),
        };
        let most = MOST_FOR_NOTHING[usize::from(s.user.is_some())];
        s.commands += u32::from(verb != "RCPT");
        if s.commands > most || s.refused > most {
            conn.reply("421 4.7.0 Too much for nothing, closing the connection").await?;
            return Ok(());
        }
        match verb.as_str() {
            "EHLO" | "HELO" | "LHLO" => {
                // The name goes into the Received line and to the spam
                // filter: no control character (a lone carriage return
                // passes for a line end in places) and nothing overlong.
                if arg.is_empty() || arg.len() > 255 || arg.chars().any(|c| c.is_control()) {
                    conn.reply("501 5.5.4 Syntax: EHLO hostname").await?;
                    continue;
                }
                s.helo = Some(arg.clone());
                s.reset();
                if verb == "HELO" {
                    conn.reply(&format!("250 {}", s.app.mail_hostname())).await?;
                    continue;
                }
                let mut ext = vec![
                    format!("{} Hello {arg} [{}]", s.app.mail_hostname(), s.peer.ip()),
                    "PIPELINING".into(),
                    format!("SIZE {}", s.app.cfg.smtp.max_message_size),
                    "8BITMIME".into(),
                    "ENHANCEDSTATUSCODES".into(),
                    "SMTPUTF8".into(),
                ];
                if !conn.is_tls() && s.app.smtp_tls.is_some() {
                    ext.push("STARTTLS".into());
                }
                if s.mode != Mode::Inbound && (conn.is_tls() || s.peer.ip().is_loopback()) {
                    ext.push("AUTH PLAIN LOGIN".into());
                }
                let n = ext.len();
                let text: Vec<String> = ext.iter().enumerate().map(|(i, e)| format!("250{}{e}", if i + 1 == n { ' ' } else { '-' })).collect();
                conn.reply(&text.join("\n")).await?;
            }
            "STARTTLS" => {
                let Some(tls) = s.app.smtp_tls.clone().filter(|_| !conn.is_tls()) else {
                    conn.reply("502 5.5.1 STARTTLS not available").await?;
                    continue;
                };
                if conn.has_buffered() {
                    conn.reply("501 5.5.4 No commands allowed after STARTTLS").await?;
                    return Ok(());
                }
                conn.reply("220 2.0.0 Ready to start TLS").await?;
                conn.accept_tls(TlsAcceptor::from(tls)).await?;
                s.helo = None;
                s.reset();
            }
            "AUTH" => {
                if s.mode == Mode::Inbound {
                    conn.reply("503 5.5.1 Authentication is only available on the submission ports").await?;
                    continue;
                }
                if !conn.is_tls() && !s.peer.ip().is_loopback() {
                    conn.reply("538 5.7.11 Encryption required for requested authentication mechanism").await?;
                    continue;
                }
                if s.user.is_some() {
                    conn.reply("503 5.5.1 Already authenticated").await?;
                    continue;
                }
                match s.auth(&mut conn, &arg).await? {
                    Some(u) if !hold.signed_in(u.id, MAX_CONNECTIONS_PER_ACCOUNT) => {
                        info!(user = %u.email, peer = %s.peer, "SMTP login refused: too many connections");
                        conn.reply("421 4.7.0 Too many connections for this account").await?;
                        return Ok(());
                    }
                    Some(u) => {
                        room.belongs_to(u.id);
                        info!(user = %u.email, peer = %s.peer, "SMTP login");
                        s.user = Some(u);
                        conn.reply("235 2.7.0 Authentication successful").await?;
                    }
                    // Temporary (RFC 4954), so the app doesn't ask for the password again.
                    None if s.later.is_some() => conn.reply(&format!("454 4.7.0 {}", s.later.unwrap_or_default())).await?,
                    None => {
                        s.auth_failures += 1;
                        conn.reply("535 5.7.8 Authentication credentials invalid").await?;
                        if s.auth_failures >= 3 {
                            return Ok(());
                        }
                    }
                }
            }
            "MAIL" => {
                if s.helo.is_none() {
                    conn.reply("503 5.5.1 Send EHLO first").await?;
                    continue;
                }
                if s.mode != Mode::Inbound && s.user.is_none() {
                    conn.reply("530 5.7.0 Authentication required").await?;
                    continue;
                }
                if s.mail_from.is_some() {
                    conn.reply("503 5.5.1 Sender already given").await?;
                    continue;
                }
                // The password changed, the account turned off …: no more mail
                // over a connection from before.
                if let Some(standing) = &s.standing {
                    match standing.mailbox_user(&s.app.store) {
                        Ok(Some(u)) => s.user = Some(u),
                        Ok(None) => {
                            conn.reply("421 4.7.0 Signed out, please sign in again").await?;
                            return Ok(());
                        }
                        Err(e) => {
                            warn!("sign-in not looked at again: {e:#}");
                            conn.reply(LATER).await?;
                            continue;
                        }
                    }
                }
                let Some((addr, params)) = parse_path(&arg, "FROM:") else {
                    conn.reply("501 5.5.4 Syntax: MAIL FROM:<address>").await?;
                    continue;
                };
                let size = params.iter().find_map(|p| p.strip_prefix("SIZE=").or_else(|| p.strip_prefix("size="))).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                if size > s.app.cfg.smtp.max_message_size {
                    conn.reply("552 5.3.4 Message too big").await?;
                    continue;
                }
                // It waits where it is until there is room again.
                if s.app.store.room_for(size).is_err() {
                    conn.reply("452 4.3.1 Not enough storage, try again later").await?;
                    continue;
                }
                if let Some(u) = &s.user {
                    let refused = match may_send_from(&s.app.store, u.id, &addr) {
                        Ok(true) => None,
                        Ok(false) => Some("553 5.7.1 Sender address not owned by user"),
                        Err(e) => {
                            warn!(user = %u.email, "sender address not looked up: {e:#}");
                            Some(LATER)
                        }
                    };
                    if let Some(reply) = refused {
                        conn.reply(reply).await?;
                        continue;
                    }
                }
                // Mail from other servers: blocklists and reverse DNS, once per connection.
                if s.mode == Mode::Inbound && s.app.spam().rspamd.is_none() {
                    if s.client.is_none() {
                        s.client = Some(antispam::check_client(&s.app, s.ip()).await);
                    }
                    if let Some(list) = s.client.as_ref().and_then(|c| c.rejected_by()) {
                        info!(peer = %s.peer, %list, "rejected: on a blocklist");
                        let reply = format!("554 5.7.1 Service unavailable; client host [{}] blocked using {list}", s.ip());
                        s.log_as(&addr, Outcome::Rejected, "", &reply, "");
                        conn.reply(&reply).await?;
                        continue;
                    }
                }
                s.mail_from = Some(addr);
                conn.reply("250 2.1.0 OK").await?;
            }
            "RCPT" => {
                if s.mail_from.is_none() {
                    conn.reply("503 5.5.1 Need MAIL first").await?;
                    continue;
                }
                let Some((addr, _)) = parse_path(&arg, "TO:") else {
                    conn.reply("501 5.5.4 Syntax: RCPT TO:<address>").await?;
                    continue;
                };
                if addr.is_empty() || !addr.contains('@') {
                    conn.reply("501 5.1.3 Invalid recipient address").await?;
                    continue;
                }
                if s.rcpts.len() >= MAX_RCPTS {
                    conn.reply("452 4.5.3 Too many recipients").await?;
                    continue;
                }
                let user_id = match s.recipient(&addr).await {
                    Ok(id) => id,
                    Err(reply) => {
                        s.refuse(&mut conn, &addr, reply).await?;
                        continue;
                    }
                };
                // Greylisting of mail from other servers (see antispam::greylist).
                if s.mode == Mode::Inbound && user_id.is_some() && s.greylisted(&addr).await {
                    s.refuse(&mut conn, &addr, "451 4.7.1 Greylisted, please try again in a few minutes").await?;
                    continue;
                }
                s.rcpts.push(Rcpt { address: addr, user_id });
                conn.reply("250 2.1.5 OK").await?;
            }
            "DATA" => {
                if s.rcpts.is_empty() {
                    conn.reply("503 5.5.1 Need RCPT first").await?;
                    continue;
                }
                conn.reply("354 Start mail input; end with <CRLF>.<CRLF>").await?;
                let data = conn.read_data(s.app.cfg.smtp.max_message_size, s.user.is_none(), &room).await;
                // From here on the message is seen through, up to the reply.
                let (Some(_line), Some(_message)) = (hold.busy(), room.busy()) else { return Ok(()) };
                let refused = match data {
                    Ok(raw) => {
                        let tls = conn.is_tls();
                        let reply = s.accept_message(raw, tls).await;
                        room.set(0);
                        conn.reply(&reply).await?;
                        None
                    }
                    Err(DataError::TooLarge) => Some((Outcome::Rejected, "552 5.3.4 Message too big")),
                    Err(DataError::NoRoom) => Some((Outcome::Deferred, "452 4.3.1 Too many large messages at once, try again later")),
                    Err(DataError::Io(e)) => return Err(e),
                };
                if let Some((outcome, reply)) = refused {
                    for r in &s.rcpts {
                        s.log(outcome, &r.address, reply, "");
                    }
                    conn.reply(reply).await?;
                }
                s.reset();
                s.commands = 0;
            }
            "BDAT" => conn.reply("502 5.5.1 CHUNKING not supported").await?,
            "RSET" => {
                s.reset();
                conn.reply("250 2.0.0 OK").await?;
            }
            "NOOP" => conn.reply("250 2.0.0 OK").await?,
            "VRFY" | "EXPN" => conn.reply("252 2.5.0 Cannot VRFY user").await?,
            "HELP" => conn.reply("214 2.0.0 See RFC 5321").await?,
            "QUIT" => {
                conn.reply("221 2.0.0 Bye").await?;
                return Ok(());
            }
            _ => {
                s.bad_commands += 1;
                conn.reply("500 5.5.2 Command not recognized").await?;
                if s.bad_commands > 10 {
                    return Ok(());
                }
            }
        }
    }
}

/// Whether an account may send mail from this address (empty: reports that
/// nobody is to answer).
fn may_send_from(store: &Store, user: i64, address: &str) -> Result<bool> {
    let own = |list: Vec<String>| list.iter().any(|a| a.eq_ignore_ascii_case(address));
    Ok(address.is_empty() || own(store.send_as_addresses(user)?) || own(store.on_behalf_addresses(user)?) || store.delivers_to(user, address)?)
}

/// `FROM:<a@b> SIZE=123` → ("a@b", ["SIZE=123"])
fn parse_path(arg: &str, prefix: &str) -> Option<(String, Vec<String>)> {
    let rest = arg.get(..prefix.len()).filter(|p| p.eq_ignore_ascii_case(prefix)).map(|_| &arg[prefix.len()..])?.trim_start();
    let (path, params) = if let Some(r) = rest.strip_prefix('<') {
        let end = r.find('>')?;
        (&r[..end], &r[end + 1..])
    } else {
        rest.split_once(' ').unwrap_or((rest, ""))
    };
    // Source routes (@a,@b:user@c) are ignored.
    let path = path.rsplit(':').next().unwrap_or(path).trim();
    // The address goes into commands to other servers later (a relayed
    // message, a bounce): nothing in it may end one there.
    if !outbound::wire_safe(path) {
        return None;
    }
    Some((path.to_ascii_lowercase(), params.split_whitespace().map(str::to_string).collect()))
}

impl Session {
    /// A line for the mail log about `rcpt` (see [`maillog`]).
    fn log(&self, outcome: Outcome, rcpt: &str, reason: &str, subject: &str) {
        self.log_as(self.mail_from.as_deref().unwrap_or(""), outcome, rcpt, reason, subject);
    }

    fn log_as(&self, sender: &str, outcome: Outcome, rcpt: &str, reason: &str, subject: &str) {
        // Anyone can have mail refused, as often as they like: that alone
        // would fill the disk.
        static REFUSED: Tally = Tally::new(Duration::from_secs(600), 100, 5000);
        let direction = if self.mode == Mode::Inbound { Direction::In } else { Direction::Out };
        if self.mode == Mode::Inbound && matches!(outcome, Outcome::Rejected | Outcome::Deferred) && !REFUSED.one_more(self.ip()) {
            debug!(peer = %self.peer, %rcpt, reason, "refused, not logged: too many");
            return;
        }
        let peer = self.ip().to_string();
        maillog::record(&self.app.store, Event { direction, outcome, sender, recipient: rcpt, subject, reason, peer: &peer });
    }

    /// Whether SPF of the envelope sender's domain authorizes the connecting
    /// server (once per sender and connection). `None` if the DNS has no
    /// answer at the moment.
    async fn spf_pass(&mut self) -> Option<bool> {
        let sender = self.mail_from.clone().unwrap_or_default();
        if sender.is_empty() {
            return Some(false);
        }
        if let Some((s, pass)) = &self.spf
            && *s == sender
        {
            return *pass;
        }
        let pass = match &self.app.dns {
            Some(dns) => {
                use mail_auth::spf::verify::SpfParameters;
                let helo = self.helo.clone().unwrap_or_default();
                let out = dns.verify_spf(SpfParameters::verify_mail_from(self.ip(), &helo, self.app.mail_hostname(), &sender)).await;
                (out.result() != mail_auth::SpfResult::TempError).then(|| out.result() == mail_auth::SpfResult::Pass)
            }
            None => Some(false),
        };
        self.spf = Some((sender, pass));
        pass
    }

    /// The mailbox of a recipient (`None`: a distribution list, or an
    /// address elsewhere), or why there is nothing for it here.
    async fn recipient(&mut self, address: &str) -> std::result::Result<Option<i64>, &'static str> {
        let later = |e: anyhow::Error| {
            warn!(rcpt = %address, "recipient not looked up: {e:#}");
            LATER
        };
        match Behind::of(&self.app.store, address).map_err(later)? {
            Behind::Elsewhere if self.mode == Mode::Inbound => Err("554 5.7.1 Relay access denied"),
            Behind::Elsewhere => Ok(None),
            Behind::Nobody => Err("550 5.1.1 Mailbox unavailable"),
            Behind::Mailbox(u) if !u.enabled => Err("550 5.2.1 Mailbox disabled"),
            // The account exists but has no mailbox, so there is nowhere to
            // deliver.
            Behind::Mailbox(u) if !u.mailbox => Err("550 5.1.1 Mailbox unavailable"),
            Behind::Mailbox(u) => Ok(Some(u.id)),
            // A distribution list: whoever may send to it.
            Behind::List(g) => {
                let sender = self.mail_from.clone().unwrap_or_default();
                let mut may = self.app.store.may_send_to_group(&g, &sender, self.mode != Mode::Inbound).map_err(later)?;
                // Any server can name a member's address: the member's domain
                // has to vouch for it.
                if may && g.who == "members" && self.mode == Mode::Inbound && self.app.cfg.smtp.verify_incoming && self.app.dns.is_some() {
                    may = self.spf_pass().await.ok_or(LATER)?;
                }
                if may { Ok(None) } else { Err("550 5.7.1 You may not send to this group") }
            }
        }
    }

    /// Refuse a recipient: log it, then answer with `reply`.
    async fn refuse(&mut self, conn: &mut Conn, rcpt: &str, reply: &str) -> std::io::Result<()> {
        self.refused += 1;
        let outcome = if reply.starts_with('4') { Outcome::Deferred } else { Outcome::Rejected };
        self.log(outcome, rcpt, reply, "");
        conn.reply(reply).await
    }

    fn reset(&mut self) {
        self.mail_from = None;
        self.rcpts.clear();
    }

    fn ip(&self) -> IpAddr {
        self.peer.ip()
    }

    /// What a mailbox's lists say about the sender: its safe and blocked
    /// senders, then its contacts. Nobody is safe if the From may be forged,
    /// by what DMARC says.
    fn listed(&self, user_id: i64, sender: &str, forged: bool) -> antispam::senders::Listed {
        use antispam::senders::Listed;
        match self.app.store.junk_listed(user_id, sender) {
            Ok(Listed::No) => {}
            Ok(Listed::Safe) if forged => return Listed::No,
            Ok(l) => return l,
            Err(e) => warn!("junk senders: {e:#}"),
        }
        if forged || !self.app.spam().trust_contacts || sender.is_empty() {
            return Listed::No;
        }
        if delivery::is_known_contact(&self.app, user_id, sender) {
            Listed::Safe
        } else {
            Listed::No
        }
    }

    /// Whether this recipient's mail from this server has to wait.
    async fn greylisted(&mut self, rcpt: &str) -> bool {
        use crate::config::Greylisting;
        let spam = &self.app.spam();
        let client = self.client.clone().unwrap_or_default();
        let applies = match spam.greylisting {
            Greylisting::Off => false,
            Greylisting::Suspicious => client.suspicious(),
            Greylisting::All => !client.trusted,
        };
        if !applies || spam.rspamd.is_some() || !spam.builtin {
            return false;
        }
        // A server the sender's domain names in its SPF record is a real
        // mail server of that domain: large providers retry from ever other
        // networks, so greylisting would only hold their mail up for hours.
        if self.spf_pass().await == Some(true) {
            return false;
        }
        let sender = self.mail_from.clone().unwrap_or_default();
        match self.app.store.greylist_pass(self.ip(), &sender, rcpt, spam.greylist_delay, crate::store::now()) {
            Ok(pass) => {
                if !pass {
                    info!(peer = %self.peer, from = %sender, %rcpt, "greylisted");
                }
                !pass
            }
            Err(e) => {
                warn!("greylisting failed: {e:#}");
                false
            }
        }
    }

    async fn auth(&mut self, conn: &mut Conn, arg: &str) -> std::io::Result<Option<User>> {
        let (mech, initial) = match arg.split_once(' ') {
            Some((m, i)) => (m.to_ascii_uppercase(), Some(i.trim().to_string())),
            None => (arg.to_ascii_uppercase(), None),
        };
        let decode = |s: &str| B64.decode(s.trim()).ok().map(|v| String::from_utf8_lossy(&v).into_owned());
        let (login, password) = match mech.as_str() {
            "PLAIN" => {
                let data = match initial.filter(|i| i != "=") {
                    Some(i) => i,
                    None => {
                        conn.reply("334 ").await?;
                        conn.read_line(4096).await?.unwrap_or_default()
                    }
                };
                let Some(decoded) = decode(&data) else { return Ok(None) };
                let mut parts = decoded.split('\0');
                let _authzid = parts.next();
                let (Some(l), Some(p)) = (parts.next(), parts.next()) else { return Ok(None) };
                (l.to_string(), p.to_string())
            }
            "LOGIN" => {
                let user = match initial {
                    Some(i) => i,
                    None => {
                        conn.reply("334 VXNlcm5hbWU6").await?;
                        conn.read_line(4096).await?.unwrap_or_default()
                    }
                };
                conn.reply("334 UGFzc3dvcmQ6").await?;
                let pass = conn.read_line(4096).await?.unwrap_or_default();
                (decode(&user).unwrap_or_default(), decode(&pass).unwrap_or_default())
            }
            _ => {
                conn.reply("504 5.5.4 Unrecognized authentication type").await?;
                return Ok(None);
            }
        };
        let store = self.app.store.clone();
        let ip = self.ip();
        let name = login.clone();
        let res = tokio::task::spawn_blocking(move || {
            auth::login_connection(&store, &login, &password, Some(ip))
        })
        .await;
        if let Ok(Err(e)) = &res {
            crate::audit::mail_sign_in_failed(&self.app, "SMTP", &name, e, ip);
        }
        self.later = res.as_ref().ok().and_then(|r| r.as_ref().err()?.later());
        // Submission is a mail function, so an account without a mailbox can't use it.
        let Some((user, standing)) = res.ok().and_then(|r| r.ok()).filter(|(u, _)| u.mailbox) else { return Ok(None) };
        self.standing = Some(standing);
        Ok(Some(user))
    }

    fn received_header(&self, tls: bool, rcpt: Option<&str>) -> (String, String) {
        let with = match (tls, self.user.is_some()) {
            (true, true) => "ESMTPSA",
            (true, false) => "ESMTPS",
            (false, true) => "ESMTPA",
            (false, false) => "ESMTP",
        };
        let id = uuid::Uuid::new_v4().simple().to_string();
        let for_ = rcpt.map(|r| format!("\r\n\tfor <{r}>")).unwrap_or_default();
        (
            "Received".to_string(),
            format!(
                "from {} ([{}])\r\n\tby {} (Ondura Server) with {with} id {}{for_};\r\n\t{}",
                self.helo.as_deref().unwrap_or("unknown"),
                self.ip(),
                self.app.mail_hostname(),
                &id[..16],
                mime::rfc2822_now()
            ),
        )
    }

    /// Handle a complete message; returns the SMTP reply.
    async fn accept_message(&mut self, raw: Vec<u8>, tls: bool) -> String {
        let rcpts = std::mem::take(&mut self.rcpts);
        if let Some(reply) = crate::blocking(|| mime::refusal(&raw)) {
            info!(from = ?self.mail_from, peer = %self.peer, "refused: {reply}");
            for r in &rcpts {
                self.log(Outcome::Rejected, &r.address, reply, "");
            }
            return reply.into();
        }
        let mail_from = self.mail_from.clone().unwrap_or_default();
        if let Some(user) = self.user.clone() {
            let received = self.received_header(tls, None);
            let raw = mime::prepend_headers(&raw, &[received]);
            let addresses: Vec<String> = rcpts.iter().map(|r| r.address.clone()).collect();
            return match submit::send(&self.app, &user, raw, submit::Options { envelope_from: Some(mail_from), recipients: Some(addresses), save_copy: false }).await {
                Ok(()) => "250 2.0.0 OK queued".into(),
                Err(e) => {
                    warn!(user = %user.email, "submission rejected: {e:#}");
                    match crate::webmail::for_people(&e) {
                        Some(why) => format!("550 5.7.1 {}", first_line(&why)),
                        // Nothing is wrong with the message.
                        None => "451 4.3.0 The message can't be sent right now, try again later".into(),
                    }
                }
            };
        }

        // Inbound from another server.
        let addresses: Vec<String> = rcpts.iter().map(|r| r.address.clone()).collect();
        let subject = crate::blocking(|| mime::parse_meta(&raw).subject);
        self.refusal = None;
        let key = HalfDone::key(&mail_from, &raw);
        let mut have_it = HalfDone::all().take(&key);
        let reply = self.accept_inbound(raw, tls, rcpts, mail_from, &subject, &mut have_it).await;
        if reply.starts_with('4') {
            HalfDone::all().keep(key, have_it);
        }
        if !reply.starts_with('2') {
            let outcome = if reply.starts_with('4') { Outcome::Deferred } else { Outcome::Rejected };
            let reason = match self.refusal.take() {
                Some(d) => format!("{reply} ({d})"),
                None => reply.clone(),
            };
            for a in &addresses {
                self.log(outcome, a, &reason, &subject);
            }
        }
        reply
    }

    /// Mail from another server: checks, transport rules and delivery.
    /// Successful deliveries are logged here, refusals by the caller.
    /// `have_it`: the mailboxes it is in, some of them since an earlier try.
    async fn accept_inbound(&mut self, raw: Vec<u8>, tls: bool, rcpts: Vec<Rcpt>, mail_from: String, subject: &str, have_it: &mut HashSet<i64>) -> String {
        let own = match self.app.store.local_domains() {
            Ok(own) => own,
            Err(e) => {
                warn!("domains not looked up: {e:#}");
                return LATER.into();
            }
        };
        // Signatures cover the bytes as they came. Everything else reads the
        // mail the way it is kept and passed on.
        let received = raw;
        let raw = crate::blocking(|| mime::settle_lines(&received));
        let single = (rcpts.len() == 1).then(|| rcpts[0].address.as_str());
        let mut headers = vec![self.received_header(tls, single)];
        // `junk`/`held` because of the spam checks: a mailbox's safe senders
        // override them, unlike a transport rule's.
        let mut junk = false;
        let mut held: Option<String> = None;
        let mut auth = antispam::Auth::default();
        if self.app.cfg.smtp.verify_incoming
            && let Some(dns) = &self.app.dns
        {
            let verdict = verify_message(dns, &received, &raw, self.ip(), self.helo.as_deref().unwrap_or(""), &mail_from, self.app.mail_hostname()).await;
            headers.push(("Authentication-Results".into(), verdict.header));
            if verdict.unclear_from && self.app.cfg.smtp.enforce_dmarc {
                info!(from = %mail_from, peer = %self.peer, "rejected: no clear author");
                return "550 5.7.1 The From line has to name one sender with a valid address".into();
            }
            if verdict.reject && self.app.cfg.smtp.enforce_dmarc {
                info!(from = %mail_from, peer = %self.peer, "rejected by DMARC policy");
                return "550 5.7.1 Rejected by the DMARC policy of the sender domain".into();
            }
            if verdict.later && self.app.cfg.smtp.enforce_dmarc {
                info!(from = %mail_from, peer = %self.peer, "deferred: no answer from the DNS for DMARC");
                return "451 4.7.1 The DNS records of the sender domain can't be read right now, try again later".into();
            }
            junk |= verdict.quarantine;
            auth = verdict.auth;
        }
        // The built-in checks, when no rspamd is configured. `note` goes into
        // the mail log, so an admin sees why a message was let through.
        let mut points = 0.0;
        let mut note = String::new();
        if self.app.spam().rspamd.is_none() && self.app.spam().builtin {
            let spam = &self.app.spam();
            let mut score = antispam::Score::default();
            if let Some(client) = &self.client {
                antispam::score_client(client, self.helo.as_deref().unwrap_or(""), &self.app, &mut score);
            }
            antispam::score_auth(auth, &mut score);
            crate::blocking(|| {
                antispam::score_message(&raw, crate::store::now(), &mut score);
                antispam::score_addressing(&raw, &rcpts.iter().map(|r| r.address.clone()).collect::<Vec<_>>(), &|d: &str| own.has(d), &mut score);
            });
            if !spam.domain_bl.is_empty() {
                let domains = crate::blocking(|| antispam::message_domains(&raw, &mail_from));
                antispam::score_domains(&antispam::check_domains(&self.app, &domains).await, &mut score);
            }
            antispam::score_bayes(crate::blocking(|| self.app.store.bayes_score(&raw)).unwrap_or_else(|e| {
                warn!("spam filter: {e:#}");
                None
            }), &mut score);
            let junk_at = antispam::junk_at(spam);
            points = score.points;
            note = format!("spam score {:.1} of {junk_at:.1}: {}", score.points, if score.tests.is_empty() { "no tests hit".into() } else { score.tests.join(", ") });
            headers.push(("X-Spam-Score".into(), format!("{:.1}", score.points)));
            headers.push(("X-Spam-Status".into(), score.header(junk_at)));
            if spam.reject_score.is_some_and(|r| score.points >= r) {
                info!(from = %mail_from, peer = %self.peer, score = score.points, tests = %score.tests.join(","), "rejected as spam");
                self.refusal = Some(format!("spam score {:.1}: {}", score.points, score.tests.join(", ")));
                return "550 5.7.1 Message rejected as spam".into();
            }
            if spam.quarantine_score.is_some_and(|q| score.points >= q) {
                held = Some(format!("spam {:.1}", score.points));
            } else if score.points >= junk_at {
                junk = true;
            }
            if score.points >= junk_at {
                headers.push(("X-Spam-Flag".into(), "YES".into()));
            }
            debug!(from = %mail_from, score = score.points, tests = %score.tests.join(","), "spam score");
        }
        let spam_cfg = self.app.spam();
        if let Some(url) = &spam_cfg.rspamd {
            match spam::check(url, &received, self.ip(), self.helo.as_deref().unwrap_or(""), &mail_from, &rcpts.iter().map(|r| r.address.clone()).collect::<Vec<_>>(), &spam_cfg).await {
                Ok(spam::Verdict::Reject) => {
                    self.refusal = Some("rspamd".into());
                    return "550 5.7.1 Message rejected as spam".into();
                }
                Ok(spam::Verdict::Junk(score)) => {
                    junk = true;
                    note = format!("rspamd score {score:.1}");
                    headers.push(("X-Spam-Score".into(), format!("{score:.1}")));
                    headers.push(("X-Spam-Flag".into(), "YES".into()));
                }
                Ok(spam::Verdict::Quarantine(score)) => {
                    held = Some(format!("spam {score:.1}"));
                    note = format!("rspamd score {score:.1}");
                    headers.push(("X-Spam-Score".into(), format!("{score:.1}")));
                    headers.push(("X-Spam-Flag".into(), "YES".into()));
                }
                Ok(spam::Verdict::Clean(score)) => {
                    note = format!("rspamd score {score:.1}");
                    headers.push(("X-Spam-Score".into(), format!("{score:.1}")));
                }
                Err(e) => warn!("rspamd check failed: {e:#}"),
            }
        }
        match crate::antivirus::check_mail(&self.app, &mail_from, &format!("mail from {} ({})", mail_from, self.peer), &raw).await {
            crate::antivirus::Verdict::Pass => {}
            crate::antivirus::Verdict::Infected(name) => {
                info!(from = %mail_from, peer = %self.peer, %name, "rejected: virus");
                return format!("550 5.7.1 Message contains a virus ({})", ascii_reply(&name));
            }
            crate::antivirus::Verdict::Unavailable => return "451 4.7.1 Virus scanner unavailable, try again later".into(),
        }
        let raw = mime::prepend_headers(&without_our_results(&raw, self.app.mail_hostname()), &headers);
        // Organization-wide transport rules.
        let addresses: Vec<String> = rcpts.iter().map(|r| r.address.to_ascii_lowercase()).collect();
        let sender = crate::blocking(|| mime::parse_meta(&raw).from).map(|p| p.email).unwrap_or_else(|| mail_from.clone());
        let ruled = match crate::blocking(|| self.app.store.apply_transport_rules(crate::transport::Direction::Incoming, &sender, &addresses, &raw)) {
            Ok(o) => o,
            Err(e) => {
                warn!("transport rules failed: {e:#}");
                return LATER.into();
            }
        };
        if let Some(reason) = &ruled.reject {
            info!(from = %mail_from, rules = ?ruled.matched, "rejected by a transport rule");
            self.refusal = Some(format!("transport rule {}", ruled.matched.join(", ")));
            return format!("550 5.7.1 {}", ascii_reply(reason));
        }
        let spam_junk = junk;
        let spam_held = held.is_some();
        let held = held.or_else(|| ruled.quarantine.as_ref().map(|n| format!("rule {n}")));
        let raw = ruled.raw;
        // Recipients: the accepted ones, unless a rule redirected or added some.
        let mut targets: Vec<(String, Option<i64>)> = rcpts.iter().map(|r| (r.address.to_ascii_lowercase(), r.user_id)).collect();
        if ruled.recipients != addresses {
            targets = Vec::new();
            for a in &ruled.recipients {
                let uid = match self.app.store.resolve_address(a) {
                    Ok(r) => r.map(|(id, _)| id),
                    Err(e) => {
                        warn!("transport rules: {e:#}");
                        return LATER.into();
                    }
                };
                targets.push((a.clone(), uid));
            }
        }
        let mut remote = Vec::new();
        // Distribution lists stand for their members.
        let mut expanded: Vec<(String, Option<i64>)> = Vec::new();
        for (address, uid) in &targets {
            if uid.is_some() || !own.has_address(address) {
                expanded.push((address.clone(), *uid));
                continue;
            }
            match list_members(&self.app.store, address) {
                Ok(members) => expanded.extend(members),
                Err(e) => {
                    warn!(rcpt = %address, "members of the list not looked up: {e:#}");
                    return LATER.into();
                }
            }
        }
        for (address, uid) in &expanded {
            let Some(uid) = uid else {
                if !own.has_address(address) && !remote.contains(address) {
                    remote.push(address.clone());
                }
                continue;
            };
            if have_it.contains(uid) {
                continue;
            }
            // The mailbox's safe and blocked senders (and contacts) decide
            // before the spam checks, not before a transport rule.
            let listed = self.listed(*uid, &sender, auth.dmarc_fail || auth.dmarc_unknown);
            let junk = ruled.junk || listed == antispam::senders::Listed::Blocked || (spam_junk && listed != antispam::senders::Listed::Safe);
            let held = held.as_ref().filter(|_| !(spam_held && listed == antispam::senders::Listed::Safe) && listed != antispam::senders::Listed::Blocked);
            if let Some(reason) = held {
                if let Err(e) = self.app.store.quarantine_add(*uid, &raw, reason) {
                    warn!(rcpt = %address, "quarantine failed: {e:#}");
                    return LATER.into();
                }
                have_it.insert(*uid);
                self.log(Outcome::Quarantined, address, reason, subject);
                continue;
            }
            if let Err(e) = delivery::deliver(&self.app, *uid, &raw, delivery::Options { junk, envelope_from: mail_from.clone(), sender_verified: auth.dmarc_enforced_pass, local: false }).await {
                warn!(rcpt = %address, "local delivery failed: {e:#}");
                return "451 4.3.0 Local delivery failed, try again later".into();
            }
            have_it.insert(*uid);
            let mut why: Vec<String> = Vec::new();
            if !note.is_empty() {
                why.push(note.clone());
            }
            match listed {
                antispam::senders::Listed::Safe => why.push("safe sender".into()),
                antispam::senders::Listed::Blocked => why.push("blocked sender".into()),
                _ => {}
            }
            if ruled.junk {
                why.push(format!("transport rule {}", ruled.matched.join(", ")));
            }
            self.log(if junk { Outcome::Junk } else { Outcome::Received }, address, &why.join("; "), subject);
            // Mail from people the recipient knows teaches the filter what wanted mail looks like.
            if !junk && listed == antispam::senders::Listed::Safe && points < 2.0 && self.app.spam().builtin && self.app.spam().rspamd.is_none() {
                let (app, raw) = (self.app.clone(), raw.clone());
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = app.store.bayes_learn(&raw, antispam::bayes::Kind::Ham) {
                        warn!("spam filter: learning failed: {e:#}");
                    }
                });
            }
        }
        // Copies a rule sends to outside addresses go through the queue
        // (not for held mail).
        if !remote.is_empty() && held.is_none() {
            if let Err(e) = self.app.store.enqueue(&mail_from, &remote, &raw) {
                warn!("transport rules: queueing failed: {e:#}");
                return LATER.into();
            }
            self.app.queue_wake.notify_one();
        }
        info!(from = %mail_from, rcpts = rcpts.len(), junk, held = held.is_some(), "message received");
        "250 2.0.0 OK".into()
    }
}

/// Whom a distribution list reaches, with their mailboxes here.
fn list_members(store: &Store, address: &str) -> Result<Vec<(String, Option<i64>)>> {
    let mut out = Vec::new();
    for m in store.expand_group(address)?.unwrap_or_default() {
        let uid = store.resolve_address(&m)?.map(|(id, _)| id);
        out.push((m, uid));
    }
    Ok(out)
}

/// SMTP replies are ASCII: spell out umlauts and drop other characters.
fn ascii_reply(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'ä' => out.push_str("ae"),
            'ö' => out.push_str("oe"),
            'ü' => out.push_str("ue"),
            'Ä' => out.push_str("Ae"),
            'Ö' => out.push_str("Oe"),
            'Ü' => out.push_str("Ue"),
            'ß' => out.push_str("ss"),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            _ => out.push('?'),
        }
    }
    out
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Looks up in the DNS what domains say about their mail.
pub fn resolver((config, options): (ResolverConfig, ResolverOpts)) -> Option<mail_auth::MessageAuthenticator> {
    mail_auth::MessageAuthenticator::new(config, crate::dnssec::one_at_a_time(options)).ok()
}

pub struct Verdict {
    pub header: String,
    pub reject: bool,
    /// It would be refused if it is forged, and nobody can tell right now.
    pub later: bool,
    pub quarantine: bool,
    /// From doesn't name one domain for everybody who reads it (see
    /// [`author`]), so no check covers it.
    pub unclear_from: bool,
    /// The results that count for the spam score.
    pub auth: antispam::Auth,
}

/// DKIM signatures of a message that are looked at; a mailing list and a
/// forwarding server each add one.
const MAX_SIGNATURES: usize = 10;
/// The header fields one of them can cover.
const MAX_SIGNED_FIELDS: usize = 200;

/// The check results in a header field, if it names this server.
fn our_results(name: &str, value: &str, hostname: &str) -> Option<String> {
    // `(comment) host 1; spf=pass …`
    let mut depth = 0u32;
    let plain: String = value
        .chars()
        .filter(|c| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        })
        .collect();
    let by = plain.split([';', ' ']).find(|w| !w.is_empty()).unwrap_or_default();
    let ours = name.eq_ignore_ascii_case("Authentication-Results") && by.trim_matches('"').trim_end_matches('.').eq_ignore_ascii_case(hostname);
    ours.then_some(plain)
}

/// The message without check results that name this server (RFC 8601, 5):
/// only the line added here is from here.
fn without_our_results<'a>(raw: &'a [u8], hostname: &str) -> std::borrow::Cow<'a, [u8]> {
    mime::without_fields(raw, |name, value| our_results(name, value, hostname).is_some())
}

/// Whether the check at delivery found that the sender's domain doesn't
/// stand behind a stored message.
pub fn sender_refuted(raw: &[u8], hostname: &str) -> bool {
    mime::has_field(raw, |name, value| our_results(name, value, hostname).is_some_and(|r| r.split(';').any(|p| p.trim().starts_with("dmarc=fail"))))
}

/// SPF, DKIM and DMARC checks of an incoming message: `received` as it came,
/// `raw` as people get it.
pub async fn verify_message(dns: &mail_auth::MessageAuthenticator, received: &[u8], raw: &[u8], ip: IpAddr, helo: &str, mail_from: &str, hostname: &str) -> Verdict {
    use mail_auth::dmarc::Policy;
    use mail_auth::{AuthenticatedMessage, AuthenticationResults, DmarcResult, dmarc::verify::DmarcParameters, spf::verify::SpfParameters};
    // A header that this reader gives up on has no signatures, but may have an
    // author for others.
    let mut msg = AuthenticatedMessage::parse(received).unwrap_or_default();
    let author = author::author(raw, &msg.from);
    let unclear_from = author == Author::Unclear;
    msg.from = if let Author::Of(domain) = author { vec![format!("author@{domain}")] } else { vec![] };
    // Each signature asks a name server of the sender's choice for a key and
    // goes through the header for every field it names. One that leaves From
    // out says nothing about the author (RFC 6376, 6.1.1).
    msg.dkim_headers.retain(|s| s.header.h.len() <= MAX_SIGNED_FIELDS && s.header.h.iter().any(|h| h.eq_ignore_ascii_case("from")));
    msg.dkim_headers.truncate(MAX_SIGNATURES);
    msg.errors.truncate(MAX_SIGNATURES);
    let sender = if mail_from.is_empty() { format!("postmaster@{helo}") } else { mail_from.to_string() };
    let spf = dns.verify_spf(SpfParameters::verify_mail_from(ip, helo, hostname, &sender)).await;
    let dkim = dns.verify_dkim(&msg).await;
    let from_domain = sender.rsplit_once('@').map(|(_, d)| d).unwrap_or(helo);
    let params = || DmarcParameters::new(&msg, &dkim, from_domain, &spf);
    let mut dmarc = dns.verify_dmarc(params()).await;
    // Whoever forges a sender may pick names in its domain for which the DNS
    // has no answer. That must not get the message through.
    let mut unknown = matches!(dmarc.result(), DmarcResult::TempError(_));
    let mut policy = dmarc.policy();
    if dmarc.dmarc_record().is_none() && matches!(dmarc.result(), DmarcResult::TempError(_) | DmarcResult::PermError(_)) {
        let known = KnownPolicies::of(dns, dmarc.domain()).await;
        let again = dns.verify_dmarc(mail_auth::Parameters::from(params()).with_txt_cache(&known)).await;
        policy = again.policy();
        if !unknown || matches!(again.result(), DmarcResult::Pass) {
            dmarc = again;
            unknown = matches!(dmarc.result(), DmarcResult::TempError(_));
        }
    }
    let header_from = msg.from.first().cloned().unwrap_or_default();
    let header = AuthenticationResults::new(hostname)
        .with_spf_mailfrom_result(&spf, ip, &sender, helo)
        .with_dkim_results(&dkim, &header_from)
        .with_dmarc_result(&dmarc)
        .to_string();
    let header = header.trim_start_matches("Authentication-Results:").trim().trim_end_matches("\r\n").to_string();
    let failed = unclear_from || matches!(dmarc.result(), DmarcResult::Fail(_));
    let auth = antispam::Auth {
        spf_fail: spf.result() == mail_auth::SpfResult::Fail,
        spf_softfail: spf.result() == mail_auth::SpfResult::SoftFail,
        dkim_fail: !dkim.is_empty() && dkim.iter().all(|d| matches!(d.result(), mail_auth::DkimResult::Fail(_) | mail_auth::DkimResult::PermError(_))),
        dmarc_fail: failed,
        dmarc_unknown: unknown,
        dmarc_enforced_pass: !unclear_from && matches!(dmarc.result(), DmarcResult::Pass) && matches!(policy, Policy::Quarantine | Policy::Reject),
    };
    Verdict {
        header,
        reject: failed && policy == Policy::Reject,
        later: unknown && !failed && policy == Policy::Reject,
        quarantine: unclear_from || ((failed || unknown) && policy == Policy::Quarantine),
        unclear_from,
        auth,
    }
}

/// The DMARC records of a domain and those above it. One that can't be read
/// counts as missing, so that the others apply: a name below a domain that
/// has no answer from the DNS would be good for forging it otherwise.
struct KnownPolicies(Mutex<HashMap<Box<str>, mail_auth::Txt>>);

impl KnownPolicies {
    async fn of(dns: &mail_auth::MessageAuthenticator, domain: &str) -> KnownPolicies {
        use mail_auth::{DnsError, Txt, dmarc::Dmarc};
        let known = KnownPolicies(Default::default());
        let until = tokio::time::Instant::now() + Duration::from_secs(20);
        let labels: Vec<&str> = domain.split('.').collect();
        // The names that DMARC asks for (RFC 9989, 4.10), from the top down:
        // time runs out below, where the sender picks them.
        for n in (1..=labels.len()).filter(|n| *n < 8 || *n == labels.len()) {
            let key = format!("_dmarc.{}.", labels[labels.len() - n..].join("."));
            let record = tokio::time::timeout_at(until, dns.txt_lookup::<Dmarc>(key.as_str(), None::<&KnownPolicies>)).await;
            let missing = || Txt::Error(mail_auth::Error::Dns(DnsError::RecordNotFound(hickory_resolver::proto::op::ResponseCode::NoError)));
            let record = record.ok().and_then(Result::ok).map_or_else(missing, Txt::Dmarc);
            known.0.lock().unwrap().insert(key.into(), record);
        }
        known
    }
}

impl mail_auth::ResolverCache<Box<str>, mail_auth::Txt> for KnownPolicies {
    fn get<Q: std::hash::Hash + Eq + ?Sized>(&self, name: &Q) -> Option<mail_auth::Txt>
    where
        Box<str>: std::borrow::Borrow<Q>,
    {
        self.0.lock().unwrap().get(name).cloned()
    }

    fn remove<Q: std::hash::Hash + Eq + ?Sized>(&self, name: &Q) -> Option<mail_auth::Txt>
    where
        Box<str>: std::borrow::Borrow<Q>,
    {
        self.0.lock().unwrap().remove(name)
    }

    fn insert(&self, name: Box<str>, record: mail_auth::Txt, _until: Instant) {
        self.0.lock().unwrap().insert(name, record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(parse_path("FROM:<Max@Example.com> SIZE=100", "FROM:").unwrap(), ("max@example.com".into(), vec!["SIZE=100".into()]));
        assert_eq!(parse_path("from: <>", "FROM:").unwrap().0, "");
        assert_eq!(parse_path("TO:<@relay:anna@x.de>", "TO:").unwrap().0, "anna@x.de");
        assert!(parse_path("TO anna", "TO:").is_none());
        // Nothing that would end the address in a command sent on later.
        for bad in ["TO:<a@x.de\rRSET>", "TO:<a b@x.de>", "FROM:<a@x.de\u{0}>", "TO:a@x.de\rRSET", "FROM:<a<b@x.de>"] {
            assert!(parse_path(bad, &bad[..bad.find(':').unwrap() + 1]).is_none(), "{bad:?}");
        }
    }

    /// Whom DMARC recognizes, also where the records of a domain are too long
    /// for one packet or can't be read at the moment.
    #[tokio::test]
    async fn forged_senders() {
        use crate::dnssec::testzone::{Dns, Kind, options};
        use hickory_resolver::proto::{op::ResponseCode, rr::RecordType};
        use sha2::{Digest, Sha256};
        let many: String = (0..30).map(|n| format!("@ TXT \"some-verification={n:040}\"\n")).collect();
        let zone = |policy: &str| format!("{many}@ TXT \"v=spf1 ip4:192.0.2.1 -all\"\n_dmarc TXT \"v=DMARC1; p={policy}\"");
        let (bank, shop, club) = (zone("reject"), zone("quarantine"), zone("none"));
        let near = bank.replace("192.0.2.1", "127.0.0.1");
        let zones = [(".", Kind::Nsec, ""), ("tld.", Kind::Unsigned, ""), ("bank.tld.", Kind::Unsigned, &bank), ("shop.tld.", Kind::Unsigned, &shop), ("club.tld.", Kind::Unsigned, &club), ("near.tld.", Kind::Unsigned, &near)];
        let dns = Dns::new(&zones);
        let verdict = async |servers: usize, domain: &str, signed: bool, ip: [u8; 4]| {
            let servers = futures::future::join_all((0..servers).map(|_| dns.serve())).await;
            let resolver = resolver((ResolverConfig::from_parts(None, vec![], servers), options())).unwrap();
            let body = "Hi\r\n";
            let signature = format!("DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d={domain}; s=lost; h=from; bh={}; b=AAAA\r\n", B64.encode(Sha256::digest(body)));
            let raw = format!("{}From: <service@{domain}>\r\n\r\n{body}", if signed { &signature } else { "" });
            let v = verify_message(&resolver, raw.as_bytes(), raw.as_bytes(), ip.into(), "mail.evil.tld", &format!("service@{domain}"), "mx.us.tld").await;
            let done = if v.reject { "refused" } else if v.later { "later" } else if v.quarantine { "junk" } else { "taken" };
            (done, v.auth.dmarc_fail || v.auth.dmarc_unknown, v.header.contains("dmarc=pass"))
        };
        let (real, forger) = ([192, 0, 2, 1], [198, 51, 100, 7]);
        for servers in 1..=3 {
            for (domain, done) in [("bank.tld", "refused"), ("shop.tld", "junk"), ("club.tld", "taken")] {
                assert_eq!(verdict(servers, domain, false, real).await, ("taken", false, true), "{domain}, {servers} DNS servers");
                assert_eq!(verdict(servers, domain, true, forger).await, (done, true, false), "{domain}, {servers} DNS servers");
            }
        }
        // The same all the way into a mailbox that calls the sender safe.
        let server = async || {
            let (mut app, user) = crate::app::App::test();
            let servers = futures::future::join_all((0..2).map(|_| dns.serve())).await;
            Arc::get_mut(&mut app).unwrap().dns = resolver((ResolverConfig::from_parts(None, vec![], servers), options()));
            let list = app.store.add_group("list@example.com", "List", "list", "members", 0, 0).unwrap();
            app.store.set_group_members(list.id, &["service@near.tld".into(), "service@bank.tld".into()]).unwrap();
            (app, user)
        };
        // Whether a list takes mail that names one of its members as sender.
        let from_member = async |app: &Shared, domain: &str, code: &str| {
            let mut c = Talk::new(app, Mode::Inbound).await;
            c.answer().await;
            c.expect("EHLO mail.evil.tld", "250").await;
            c.expect(&format!("MAIL FROM:<service@{domain}>"), "250").await;
            c.expect("RCPT TO:<list@example.com>", code).await;
        };
        let (app, user) = server().await;
        from_member(&app, "near.tld", "250").await;
        from_member(&app, "bank.tld", "550").await;
        for (domain, code, folder) in [("near.tld", "250", "inbox"), ("bank.tld", "550", ""), ("shop.tld", "250", "junkemail"), ("club.tld", "250", "junkemail")] {
            app.store.junk_sender_set(user.id, domain, false).unwrap();
            let count = || ["inbox", "junkemail"].map(|role| app.store.items(app.store.folder_by_role(user.id, role).unwrap().unwrap().id, 0, 50).unwrap().len());
            let before = count();
            let mut c = Talk::new(&app, Mode::Inbound).await;
            c.answer().await;
            c.expect("EHLO mail.evil.tld", "250").await;
            c.expect(&format!("MAIL FROM:<service@{domain}>"), "250").await;
            c.expect("RCPT TO:<niklas@example.com>", "250").await;
            c.expect("DATA", "354").await;
            c.expect(&format!("From: <service@{domain}>\r\nSubject: Hi\r\n\r\nHi\r\n."), code).await;
            let after = count();
            assert_eq!([after[0] - before[0], after[1] - before[1]], [usize::from(folder == "inbox"), usize::from(folder == "junkemail")], "{domain}");
        }
        // Nobody knows whether these are forged: the SPF record, or the key
        // that a signature names, is out of reach.
        for lost in ["", "lost._domainkey."] {
            dns.lie(move |_, asked, m| {
                let name = asked.name().to_string();
                if asked.query_type() == RecordType::TXT && ["bank.tld.", "shop.tld.", "club.tld."].iter().any(|d| name == format!("{lost}{d}")) {
                    m.answers.clear();
                    m.metadata.response_code = ResponseCode::ServFail;
                }
            });
            for (domain, done) in [("bank.tld", "later"), ("shop.tld", "junk"), ("club.tld", "taken")] {
                assert_eq!(verdict(1, domain, true, forger).await, (done, true, false), "{domain} without {lost}");
            }
            from_member(&server().await.0, "bank.tld", if lost.is_empty() { "451" } else { "550" }).await;
        }
        assert_eq!(verdict(1, "bank.tld", true, real).await, ("taken", false, true));
    }

    /// However the address is written: what people read as one of the bank's
    /// is checked as such.
    #[tokio::test]
    async fn forged_senders_written_oddly() {
        use crate::dnssec::testzone::{Dns, Kind, options};
        use hickory_resolver::proto::op::ResponseCode;
        let bank = "@ TXT \"v=spf1 ip4:192.0.2.1 -all\"\n_dmarc TXT \"v=DMARC1; p=reject\"";
        let shop = "@ TXT \"v=spf1 -all\"\n_dmarc TXT \"v=DMARC1; p=quarantine\"";
        let zones = [(".", Kind::Nsec, ""), ("tld.", Kind::Unsigned, ""), ("bank.tld.", Kind::Unsigned, bank), ("shop.tld.", Kind::Unsigned, shop), ("evil.tld.", Kind::Unsigned, "@ TXT \"v=spf1 ip4:198.51.100.7 -all\"")];
        let dns = Dns::new(&zones);
        dns.lie(|_, asked, m| {
            let name = asked.name().to_string();
            if name.contains("lost.") {
                m.answers.clear();
                m.metadata.response_code = if name.contains("never.") { ResponseCode::Refused } else { ResponseCode::ServFail };
            }
        });
        let resolver = resolver((ResolverConfig::from_parts(None, vec![], vec![dns.serve().await]), options())).unwrap();
        let verdict = async |from: &str, sender: &str, ip: [u8; 4]| {
            let raw = format!("From: {from}\r\nSubject: Hi\r\n\r\nHi\r\n");
            let v = verify_message(&resolver, raw.as_bytes(), raw.as_bytes(), ip.into(), "mail.evil.tld", sender, "mx.us.tld").await;
            (if v.unclear_from { "unclear" } else if v.reject { "refused" } else if v.later { "later" } else if v.quarantine { "junk" } else { "taken" }, v.header)
        };
        let long = format!("Bank <service@{}.bank.tld>", ["abcdefgh"; 26].join("."));
        for (from, done) in [
            ("Bank <service@bank.tld>", "refused"),
            ("Bank <service@ bank.tld>", "refused"),
            ("Bank <service@\r\n bank.tld>", "refused"),
            ("Bank <service@bank.tld.>", "refused"),
            ("Bank <service@.bank.tld>", "refused"),
            ("Bank <service@bank.tld..>", "refused"),
            ("Bank <service@\"bank.tld\">", "refused"),
            ("Bank <service@bank\u{3002}tld>", "refused"),
            ("\"service@bank.tld\"", "refused"),
            ("Bank <service@mail.bank.tld>", "refused"),
            (&long, "refused"),
            ("Bank <service@bank..tld>", "unclear"),
            ("Bank <service@bank .tld>", "unclear"),
            ("Bank <service@bank.tld>, x@evil.tld", "unclear"),
            // Names in the bank's domain about which the DNS says nothing.
            ("Bank <service@lost.bank.tld>", "later"),
            ("Bank <service@never.lost.bank.tld>", "later"),
            ("Shop <service@ shop.tld.>", "junk"),
            ("Shop <service@lost.shop.tld>", "junk"),
            ("Me <x@evil.tld>", "taken"),
        ] {
            assert_eq!(verdict(from, "x@evil.tld", [198, 51, 100, 7]).await.0, done, "{from:?}");
        }
        // The bank's own mail arrives, tidy or not.
        for from in ["Bank <service@bank.tld>", "Bank <service@ bank.tld>", "service@bank.tld.", "Bank <service@Mail.bank.tld >", "Bank <service@lost.bank.tld>"] {
            let (done, header) = verdict(from, "service@bank.tld", [192, 0, 2, 1]).await;
            assert!(done == "taken" && header.contains("dmarc=pass"), "{from:?}: {done}, {header}");
        }
    }

    /// Who has a signed message from the bank can't show it to others as one
    /// from somebody else there.
    #[tokio::test]
    async fn signatures_are_about_the_author() {
        use crate::dnssec::testzone::{Dns, Kind, options};
        let (store, _) = crate::store::test_store();
        let key = dkim::generate(&store, "bank.tld").unwrap();
        let record = dkim::dns_record(&key);
        let bank = format!("@ TXT \"v=spf1 -all\"\n_dmarc TXT \"v=DMARC1; p=reject\"\n{}._domainkey TXT \"{}\" \"{}\"", key.selector, &record[..200], &record[200..]);
        let dns = Dns::new(&[(".", Kind::Nsec, ""), ("tld.", Kind::Unsigned, ""), ("bank.tld.", Kind::Unsigned, &bank)]);
        let resolver = resolver((ResolverConfig::from_parts(None, vec![], vec![dns.serve().await]), options())).unwrap();
        let mail = "From: Bank <service@bank.tld>\r\nSubject: Hi\r\n\r\nHi\r\n";
        let verdict = async |fields: &[&str], added: &str| {
            let signature = dkim::sign_fields(&store, "bank.tld", fields, mail.as_bytes()).unwrap().unwrap();
            let raw = format!("{added}{signature}{mail}");
            let v = verify_message(&resolver, raw.as_bytes(), raw.as_bytes(), [198, 51, 100, 7].into(), "mail.evil.tld", "x@evil.tld", "mx.us.tld").await;
            if v.unclear_from { "unclear" } else if v.reject { "refused" } else { "taken" }
        };
        assert_eq!(verdict(&["From", "Subject"], "").await, "taken");
        assert_eq!(verdict(&["Subject", "FROM"], "").await, "taken");
        assert_eq!(verdict(&["Subject"], "").await, "refused");
        assert_eq!(verdict(&["From", "Subject"], "From: The boss <boss@bank.tld>\r\n").await, "unclear");
    }

    #[tokio::test]
    async fn an_account_turned_off_sends_nothing_more() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (app, user) = crate::app::App::test();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app2 = app.clone();
        tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            let _ = session(app2, tcp, peer, Mode::Submission, &netlimit::tests::connection()).await;
        });
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        async fn say(c: &mut tokio::net::TcpStream, line: &str) -> String {
            if !line.is_empty() {
                c.write_all(format!("{line}\r\n").as_bytes()).await.unwrap();
            }
            let mut tmp = [0u8; 2048];
            let n = c.read(&mut tmp).await.unwrap();
            String::from_utf8_lossy(&tmp[..n]).into_owned()
        }
        assert!(say(&mut c, "").await.starts_with("220"));
        assert!(say(&mut c, "EHLO pc").await.starts_with("250"));
        let auth = B64.encode("\0niklas@example.com\0secret");
        assert!(say(&mut c, &format!("AUTH PLAIN {auth}")).await.starts_with("235"));
        assert!(say(&mut c, "MAIL FROM:<niklas@example.com>").await.starts_with("250"));
        assert!(say(&mut c, "RSET").await.starts_with("250"));
        app.store.update_user(user.id, None, None, None, Some(false)).unwrap();
        assert!(say(&mut c, "MAIL FROM:<niklas@example.com>").await.starts_with("421"));
        assert_eq!(c.read(&mut [0u8; 16]).await.unwrap(), 0);
    }

    /// A new session, talked to line by line.
    struct Talk(tokio::io::BufReader<tokio::net::TcpStream>);

    impl Talk {
        async fn new(app: &Shared, mode: Mode) -> Talk {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let c = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (tcp, peer) = listener.accept().await.unwrap();
            let app = app.clone();
            tokio::spawn(async move { session(app, tcp, peer, mode, &netlimit::tests::connection()).await });
            Talk(tokio::io::BufReader::new(c))
        }

        /// The next answer; `None` when the session has ended.
        async fn answer(&mut self) -> Option<String> {
            use tokio::io::AsyncBufReadExt;
            let mut answer = String::new();
            loop {
                let from = answer.len();
                if !matches!(self.0.read_line(&mut answer).await, Ok(n) if n > 0) {
                    return None;
                }
                if answer.as_bytes().get(from + 3) != Some(&b'-') {
                    return Some(answer);
                }
            }
        }

        async fn say(&mut self, line: &str) -> Option<String> {
            use tokio::io::AsyncWriteExt;
            let _ = self.0.write_all(format!("{line}\r\n").as_bytes()).await;
            self.answer().await
        }

        /// Says it and expects this answer.
        async fn expect(&mut self, line: &str, code: &str) {
            let answer = self.say(line).await.unwrap_or_default();
            assert!(answer.starts_with(code), "{line}: {answer}");
        }

        /// Sends a message from outside; the code it is answered with.
        async fn mail(&mut self, to: &[&str], text: &str) -> String {
            self.expect("MAIL FROM:<max@other.org>", "250").await;
            for to in to {
                self.expect(&format!("RCPT TO:<{to}@example.com>"), "250").await;
            }
            self.expect("DATA", "354").await;
            self.say(&format!("From: max@other.org\r\nSubject: Hi\r\n\r\n{text}\r\n.")).await.unwrap()[..3].into()
        }
    }

    /// Sends lines to a new session and gives its answers.
    async fn talk(app: &Shared, mode: Mode, lines: Vec<String>) -> Vec<String> {
        let mut c = Talk::new(app, mode).await;
        let mut answers = Vec::from_iter(c.answer().await);
        for line in lines {
            let Some(answer) = c.say(&line).await else { break };
            answers.push(answer);
        }
        answers
    }

    /// How many messages are in somebody's inbox.
    fn got(app: &Shared, user: i64) -> usize {
        app.store.items(app.store.folder_by_role(user, "inbox").unwrap().unwrap().id, 0, 50).unwrap().len()
    }

    /// While the disk has no room mail waits at the server it comes from.
    #[tokio::test]
    async fn mail_waits_for_room_on_the_disk() {
        let (app, _user) = crate::app::App::test();
        let mut cfg = app.cfg.clone();
        cfg.smtp.max_message_size = 1 << 50;
        app.cfg.replace(cfg);
        let mail = |size: u64| vec!["EHLO x".to_string(), format!("MAIL FROM:<max@other.org> SIZE={size}")];
        for (watched, code) in [(false, "250"), (true, "452")] {
            if watched {
                app.store.is_in(std::env::temp_dir());
            }
            assert!(talk(&app, Mode::Inbound, mail(1 << 49)).await[2].starts_with(code));
        }
        assert!(talk(&app, Mode::Inbound, mail(1000)).await[2].starts_with("250"));
    }

    /// While the database can't answer nothing is refused for good, and no
    /// member of a list is left out quietly: the other server comes back.
    #[tokio::test]
    async fn mail_waits_for_the_database() {
        let (app, niklas) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let team = app.store.add_group("team@example.com", "Team", "list", "anyone", 0, 0).unwrap();
        app.store.set_group_members(team.id, &["anna@example.com".into(), "niklas@example.com".into()]).unwrap();
        let mut c = Talk::new(&app, Mode::Inbound).await;
        c.answer().await;
        c.expect("EHLO x", "250").await;
        c.expect("MAIL FROM:<max@other.org>", "250").await;
        for (table, to) in [("domains", "anna"), ("users", "anna"), ("aliases", "nobody"), ("mail_groups", "team")] {
            let away = app.store.take_away(table);
            c.expect(&format!("RCPT TO:<{to}@example.com>"), "451").await;
            drop(away);
        }
        c.expect("RCPT TO:<nobody@example.com>", "550").await;
        c.expect("RCPT TO:<team@example.com>", "250").await;
        c.expect("DATA", "354").await;
        let away = app.store.take_away("mail_group_members");
        c.expect("Subject: An alle\r\n\r\nHallo\r\n.", "451").await;
        drop(away);
        assert_eq!((got(&app, anna.id), got(&app, niklas.id)), (0, 0));
        assert_eq!(c.mail(&["team"], "Hallo").await, "250");
        assert_eq!((got(&app, anna.id), got(&app, niklas.id)), (1, 1));
        // The same for someone here who sends.
        let mut c = Talk::new(&app, Mode::Submission).await;
        c.answer().await;
        c.expect("EHLO x", "250").await;
        let auth = format!("AUTH PLAIN {}", B64.encode("\0niklas@example.com\0secret"));
        for (table, line, code) in [("users", auth.as_str(), "454"), ("", &auth, "235"), ("aliases", "MAIL FROM:<niklas@example.com>", "451"), ("", "MAIL FROM:<niklas@example.com>", "250"), ("domains", "RCPT TO:<anna@example.com>", "451"), ("", "RCPT TO:<anna@example.com>", "250")] {
            let away = (!table.is_empty()).then(|| app.store.take_away(table));
            c.expect(line, code).await;
            drop(away);
        }
    }

    /// A message for two that reached one of them before the database went
    /// away is sent again for both, and is there once.
    #[tokio::test]
    async fn a_message_sent_again_is_there_once() {
        let (app, niklas) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        // A trigger as SQLite has them.
        if app.store.db().backend() != crate::db::Backend::Sqlite {
            return;
        }
        let mut c = Talk::new(&app, Mode::Inbound).await;
        c.answer().await;
        c.expect("EHLO x", "250").await;
        let to = ["anna", "niklas"];
        app.store.db().execute_batch(&format!("CREATE TRIGGER away BEFORE INSERT ON items WHEN NEW.user_id = {} BEGIN SELECT RAISE(ABORT, 'away'); END", niklas.id)).unwrap();
        assert_eq!(c.mail(&to, "Eins").await, "451");
        assert_eq!(c.mail(&to, "Eins").await, "451");
        assert_eq!((got(&app, anna.id), got(&app, niklas.id)), (1, 0));
        app.store.db().execute_batch("DROP TRIGGER away").unwrap();
        // Another message has nothing to do with it.
        assert_eq!(c.mail(&to, "Zwei").await, "250");
        assert_eq!((got(&app, anna.id), got(&app, niklas.id)), (2, 1));
        assert_eq!(c.mail(&to, "Eins").await, "250");
        assert_eq!((got(&app, anna.id), got(&app, niklas.id)), (2, 2));
        // The same text sent once more is a new message.
        assert_eq!(c.mail(&to, "Eins").await, "250");
        assert_eq!((got(&app, anna.id), got(&app, niklas.id)), (3, 3));
    }

    #[tokio::test]
    async fn a_connection_has_to_be_for_something() {
        let (app, _) = crate::app::App::test();
        let last = |a: &Vec<String>| a.last().unwrap()[..3].to_string();
        // Nothing but commands.
        let noop = |n: usize| std::iter::once("EHLO x".to_string()).chain((0..n).map(|_| "NOOP".to_string())).collect::<Vec<_>>();
        let a = talk(&app, Mode::Inbound, noop(300)).await;
        assert!(a.len() < 110 && last(&a) == "421", "{} {:?}", a.len(), a.last());
        // Trying out addresses.
        let ask: Vec<String> = ["EHLO x", "MAIL FROM:<a@other.org>"].map(String::from).into_iter().chain((0..300).map(|n| format!("RCPT TO:<nobody{n}@example.com>"))).collect();
        let a = talk(&app, Mode::Inbound, ask).await;
        assert!(a.len() < 110 && last(&a) == "421", "{} {:?}", a.len(), a.last());
        // Mail after mail may go on.
        let mut mail = vec!["EHLO x".to_string()];
        for _ in 0..40 {
            mail.extend(["MAIL FROM:<a@other.org>", "RCPT TO:<niklas@example.com>", "DATA", "Subject: x\r\n\r\nHallo\r\n."].map(String::from));
        }
        mail.push("QUIT".into());
        let a = talk(&app, Mode::Inbound, mail).await;
        assert_eq!((a.len(), last(&a).as_str()), (1 + 1 + 160 + 1, "221"), "{a:?}");
    }

    #[test]
    fn a_message_has_one_author_domain() {
        let check = |head: &str| {
            let raw = format!("{head}To: a@example.com\r\n\r\nx");
            let checked = mail_auth::AuthenticatedMessage::parse(raw.as_bytes()).map(|m| m.from.clone()).unwrap_or_default();
            author::author(raw.as_bytes(), &checked) == Author::Unclear
        };
        for clear in [
            "From: Chef <chef@bank.example>\r\n",
            "From: \"chef@bank.example\" <x@other.example>\r\n",
            "From: Chef <chef@bank.example>, Info <info@BANK.example>\r\n",
            "From: =?utf-8?q?M=C3=BCller=2C_Eva?= <eva@bank.example>\r\n",
            "From: Eva\r\n <eva@bank.example>\r\n",
            "From: MAILER-DAEMON\r\n",
            "Subject: none\r\n",
        ] {
            assert!(!check(clear), "{clear}");
        }
        for unclear in [
            "From: Chef <chef@bank.example>, x@other.example\r\n",
            "From: x@other.example\r\nFrom: Chef <chef@bank.example>\r\n",
            "From: Chef <chef@bank.example>\r\nFROM: x@other.example\r\n",
            "From : Chef <chef@bank.example>\r\nFrom: x@other.example\r\n",
            "From: Team: chef@bank.example, x@other.example;\r\n",
        ] {
            assert!(check(unclear), "{unclear}");
        }
    }

    #[test]
    fn check_results_of_this_server_come_from_this_server() {
        let mail = |line: &str| format!("Received: from x\r\n{line}Subject: Hi\r\n\r\nAuthentication-Results: mail.example.com; in the text\r\n");
        let clean = |line: &str| String::from_utf8(without_our_results(mail(line).as_bytes(), "mail.example.com").into_owned()).unwrap();
        for forged in [
            "Authentication-Results: mail.example.com; dmarc=pass\r\n",
            "authentication-results : MAIL.example.com. 1;\r\n\tdmarc=pass\r\n",
            "Authentication-Results:\r\n (checked (twice)) \"mail.example.com\"; spf=pass\r\n",
        ] {
            assert_eq!(clean(forged), mail(""), "{forged}");
        }
        // Those of servers on the way stay.
        for other in ["Authentication-Results: mx.other.example; dkim=pass (mail.example.com)\r\n", "X-Note: mail.example.com; dmarc=pass\r\n"] {
            assert_eq!(clean(other), mail(other));
        }
        // The rest stays as it came, whatever charset it is in.
        let latin = b"Authentication-Results: mail.example.com; spf=pass\r\nSubject: Gr\xfc\xdfe\r\n\r\nx";
        assert_eq!(without_our_results(latin, "mail.example.com").as_ref(), b"Subject: Gr\xfc\xdfe\r\n\r\nx");
    }

    #[test]
    fn a_refuted_sender_is_found_again() {
        let refuted = |line: &str| sender_refuted(format!("Received: from x\r\n{line}Subject: dmarc=fail\r\n\r\nAuthentication-Results: mail.example.com; dmarc=fail\r\n").as_bytes(), "mail.example.com");
        assert!(refuted("Authentication-Results: mail.example.com;\r\n\tspf=pass smtp.mailfrom=x@y.example;\r\n\tdmarc=fail (policy not aligned) header.from=bank.example policy.dmarc=none\r\n"));
        for fine in [
            "",
            "Authentication-Results: mail.example.com; spf=fail; dmarc=pass header.from=bank.example policy.dmarc=reject\r\n",
            "Authentication-Results: mail.example.com; dkim=pass header.i=dmarc=fail\r\n",
            "Authentication-Results: mx.other.example; dmarc=fail\r\n",
        ] {
            assert!(!refuted(fine), "{fine}");
        }
    }

    #[test]
    fn replies_are_ascii() {
        assert_eq!(ascii_reply("Ausführbare Dateien – nein"), "Ausfuehrbare Dateien ? nein");
    }
}
