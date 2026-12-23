//! IMAP4rev1 server over the shared mailbox store, so standard mail clients
//! (Thunderbird, Apple Mail, K-9, mutt) can use an Ondura account.
//!
//! The implementation targets broad client compatibility rather than every
//! optional extension: CAPABILITY, STARTTLS, LOGIN/AUTHENTICATE PLAIN, LIST,
//! LSUB, SELECT/EXAMINE, STATUS, CREATE/DELETE/RENAME, SUBSCRIBE, APPEND,
//! CHECK/NOOP, FETCH (+UID), STORE (+UID), SEARCH (+UID), COPY/MOVE (+UID),
//! EXPUNGE, CLOSE, IDLE and LOGOUT.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::app::Shared;
use crate::auth;
use crate::model::{FolderClass, flags};
use crate::netlimit::{self, Hold, Pace, Pool};
use crate::store::{Folder, FolderRefused, Item, MAX_FOLDER_DEPTH, NewMail, now};

pub mod pop3;
mod tests;

const MAX_LINE: usize = 64 * 1024;
const MAX_LITERAL: usize = 64 * 1024 * 1024;
/// Before the sign-in a command carries a name and a password, nothing
/// large: strangers can't make the server hold more than this per connection.
const MAX_LITERAL_SIGNED_OUT: usize = 64 * 1024;
const MAX_LINE_SIGNED_OUT: usize = 8 * 1024;
/// Parts of a message one FETCH may ask for, and keys of one SEARCH: apps
/// send a handful, and each is work for every message.
const MAX_SECTIONS: usize = 100;
const MAX_SEARCH_KEYS: usize = 200;
/// How long the other side may take for the next 64 KB of an answer. The
/// message being sent stays in memory until then.
const WRITE_STALL: Duration = Duration::from_secs(180);
/// How long a connection may take to sign in, and how many an account can
/// have: a mail program opens about five, a shared mailbox has many people.
const SIGN_IN_WITHIN: Duration = Duration::from_secs(180);
const MAX_CONNECTIONS_PER_ACCOUNT: usize = 200;
const TOO_MANY: &str = "Too many connections for this account";

// ---------------------------------------------------------------- TLS-able stream

enum Stream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    Gone,
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Gone => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
        }
    }
}
impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Gone => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s).poll_flush(cx),
            Stream::Gone => Poll::Ready(Ok(())),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Gone => Poll::Ready(Ok(())),
        }
    }
}

struct Conn {
    stream: Stream,
    rbuf: Vec<u8>,
    rpos: usize,
    /// How long the connection may take for its next line before it is closed.
    idle: Duration,
    /// When it is closed anyway (it hasn't signed in).
    until: Option<Instant>,
    /// The longest line it may send.
    max_line: usize,
}

/// A connection that hasn't signed in gets a minute between its lines, so
/// strangers can't hold the listener's connections open for nothing; a
/// signed-in one the half hour (and a little) the protocol asks for.
const IDLE_SIGNED_OUT: Duration = Duration::from_secs(60);
const IDLE_SIGNED_IN: Duration = Duration::from_secs(35 * 60);

impl Conn {
    fn new(stream: Stream) -> Conn {
        Conn { stream, rbuf: Vec::with_capacity(8192), rpos: 0, idle: IDLE_SIGNED_OUT, until: Some(Instant::now() + SIGN_IN_WITHIN), max_line: MAX_LINE_SIGNED_OUT }
    }
    fn is_tls(&self) -> bool {
        matches!(self.stream, Stream::Tls(_))
    }
    /// More of what the other side sends: at most `most` bytes, until `by`.
    async fn read_more(&mut self, buf: &mut Vec<u8>, most: usize, by: Instant) -> io::Result<usize> {
        let by = self.until.map_or(by, |u| u.min(by));
        let mut stream = (&mut self.stream).take(most as u64);
        tokio::time::timeout_at(by, stream.read_buf(buf)).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "idle for too long"))?
    }
    fn compact(&mut self) {
        if self.rpos > 8192 {
            self.rbuf.drain(..self.rpos);
            self.rpos = 0;
        }
    }
    async fn read_line(&mut self) -> io::Result<Option<String>> {
        self.read_line_by(Instant::now() + self.idle).await
    }
    /// The next line, complete by then (what has come of it stays when the
    /// call is given up).
    async fn read_line_by(&mut self, by: Instant) -> io::Result<Option<String>> {
        loop {
            if let Some(off) = self.rbuf[self.rpos..].iter().position(|&b| b == b'\n') {
                let end = self.rpos + off;
                let mut line = self.rbuf[self.rpos..end].to_vec();
                self.rpos = end + 1;
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.compact();
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            if self.rbuf.len() - self.rpos > self.max_line {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
            let mut more = Vec::with_capacity(8192);
            if self.read_more(&mut more, 8192, by).await? == 0 {
                return Ok(None);
            }
            self.rbuf.extend_from_slice(&more);
        }
    }
    async fn read_n(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let take = (self.rbuf.len() - self.rpos).min(n);
        let mut data = self.rbuf[self.rpos..self.rpos + take].to_vec();
        self.rpos += take;
        self.compact();
        let mut pace = Pace::start();
        while data.len() < n {
            let left = n - data.len();
            if data.len() == data.capacity() {
                // As much memory as has come, not as was announced.
                data.reserve_exact(left.min(data.len().max(8192)));
            }
            let got = self.read_more(&mut data, left, Instant::now() + self.idle.min(Duration::from_secs(300))).await?;
            if got == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            pace.keeps_up(got)?;
        }
        Ok(data)
    }
    async fn write(&mut self, s: &[u8]) -> io::Result<()> {
        self.write_part(s).await?;
        tokio::time::timeout(WRITE_STALL, self.stream.flush()).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "reads nothing"))?
    }
    /// Part of an answer; the last one goes through [`Conn::write`].
    async fn write_part(&mut self, s: &[u8]) -> io::Result<()> {
        for piece in s.chunks(64 * 1024) {
            tokio::time::timeout(WRITE_STALL, self.stream.write_all(piece)).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "reads nothing"))??;
        }
        Ok(())
    }
    async fn start_tls(&mut self, acceptor: TlsAcceptor) -> io::Result<()> {
        let stream = std::mem::replace(&mut self.stream, Stream::Gone);
        let Stream::Plain(tcp) = stream else {
            self.stream = stream;
            return Ok(());
        };
        let tls = tokio::time::timeout(Duration::from_secs(30), acceptor.accept(tcp)).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timeout"))??;
        self.stream = Stream::Tls(Box::new(tls));
        self.rbuf.clear();
        self.rpos = 0;
        Ok(())
    }
}

// ---------------------------------------------------------------- tokenizer

fn is_root(f: &Folder) -> bool {
    matches!(f.role.as_deref(), Some("root" | "msgfolderroot"))
}

/// An IMAP date-time (`"15-Dec-2026 17:16:33 +0100"`, day possibly
/// space-padded) as Unix seconds.
fn append_date(s: &str) -> Option<i64> {
    let s = s.trim();
    chrono::DateTime::parse_from_str(s, "%d-%b-%Y %H:%M:%S %z").ok().map(|d| d.timestamp())
}

#[derive(Debug, Clone)]
enum Tok {
    Atom(String),
    Str(String),
    Literal(Vec<u8>),
    LParen,
    RParen,
}

impl Tok {
    fn text(&self) -> String {
        match self {
            Tok::Atom(s) | Tok::Str(s) => s.clone(),
            Tok::Literal(b) => String::from_utf8_lossy(b).into_owned(),
            Tok::LParen => "(".into(),
            Tok::RParen => ")".into(),
        }
    }
}

/// Tokenize one command line. Returns the tokens and, if the line ends in a
/// literal introducer `{n}` / `{n+}`, the (length, synchronizing?) of it.
fn tokenize_line(line: &str, out: &mut Vec<Tok>) -> Option<(usize, bool)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b' ' | b'\t' => i += 1,
            b'(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            b'"' => {
                let mut s = Vec::new();
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' && i + 1 < b.len() {
                        i += 1;
                    }
                    s.push(b[i]);
                    i += 1;
                }
                i += 1; // closing quote
                out.push(Tok::Str(String::from_utf8_lossy(&s).into_owned()));
            }
            b'{' => {
                // Literal introducer, must be at end of line.
                let mut j = i + 1;
                let mut n = 0usize;
                while j < b.len() && b[j].is_ascii_digit() {
                    n = n.saturating_mul(10).saturating_add((b[j] - b'0') as usize);
                    j += 1;
                }
                let sync = !(j < b.len() && b[j] == b'+');
                return Some((n, sync));
            }
            _ => {
                let start = i;
                // `BODY[HEADER.FIELDS (From To)]` is one item: what is in the
                // brackets belongs to it, spaces and all.
                let mut section = false;
                while i < b.len() && (section || !matches!(b[i], b' ' | b'\t' | b'(' | b')')) {
                    match b[i] {
                        b'[' if ["BODY", "BODY.PEEK"].iter().any(|k| line[start..i].eq_ignore_ascii_case(k)) => section = true,
                        b']' => section = false,
                        _ => {}
                    }
                    i += 1;
                }
                out.push(Tok::Atom(line[start..i].to_string()));
            }
        }
    }
    None
}

/// Read a full command (tag + tokens), expanding literals: together at
/// most `max_literals` bytes. The lines have a limit together as well: each
/// can end in a literal, also an empty one, and the command goes on, so with
/// a limit per line only it would never have to end. `room` counts what is
/// large; without room for it the command is refused.
async fn read_command(conn: &mut Conn, max_literals: usize, room: &Hold) -> io::Result<Option<(String, Vec<Tok>)>> {
    let Some(mut line) = conn.read_line().await? else { return Ok(None) };
    let mut toks = Vec::new();
    let mut left = max_literals;
    let mut text_left = 2 * conn.max_line;
    while let Some((n, sync)) = tokenize_line(&line, &mut toks) {
        text_left = text_left.checked_sub(line.len()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "command too long"))?;
        if n > left {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "literal too large"));
        }
        left -= n;
        if n > MAX_LITERAL_SIGNED_OUT && !room.grow(n) {
            const LATER: &str = "[UNAVAILABLE] Too many large messages at once, try again later";
            if !sync {
                // It comes without being asked for, and as large as it is.
                conn.write(format!("* BYE {LATER}\r\n").as_bytes()).await?;
                return Ok(None);
            }
            let tag = toks.first().map(Tok::text).unwrap_or_default();
            conn.write(format!("{tag} NO {LATER}\r\n").as_bytes()).await?;
            return Ok(Some((String::new(), Vec::new())));
        }
        if sync {
            conn.write(b"+ OK\r\n").await?;
        }
        let data = conn.read_n(n).await?;
        toks.push(Tok::Literal(data));
        let Some(next) = conn.read_line().await? else { return Ok(None) };
        line = next;
    }
    if toks.is_empty() {
        // Blank line; treat as an empty command with no tag.
        return Ok(Some((String::new(), Vec::new())));
    }
    let tag = toks.remove(0).text();
    Ok(Some((tag, toks)))
}

// ---------------------------------------------------------------- server

/// Run an IMAP listener. `implicit_tls` is true for port 993 (IMAPS).
pub async fn serve(app: Shared, addr: SocketAddr, implicit_tls: bool) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await.map_err(|e| anyhow::anyhow!("bind IMAP {addr}: {e}"))?;
    info!(%addr, tls = implicit_tls, "IMAP listening");
    // The connections of mail programs stay open all day.
    let pool = Pool::connections(4096, 64);
    loop {
        let (tcp, peer) = netlimit::accept(&listener, "IMAP").await;
        let Some(hold) = pool.admit(peer.ip()) else {
            debug!(%peer, "IMAP connection refused: limit reached");
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = hold.unless_ended(app.rooms.mail_turns.run(Some(&hold), session(app.clone(), tcp, implicit_tls, peer.ip(), &hold))).await {
                debug!(%peer, "IMAP session ended: {e}");
            }
        });
    }
}

/// How often IDLE looks at the folder without a change notice.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
/// How long IDLE waits after a notice for the others of the same change.
const IDLE_SETTLE: Duration = Duration::from_millis(300);

struct Mailbox {
    folder: Folder,
    /// Messages in UID order: (uid, item id, flags).
    msgs: Vec<(i64, i64, i64)>,
    read_only: bool,
}

/// The mail folders of an account, each with its name in IMAP.
struct Folders(Vec<(String, Folder)>);

impl Folders {
    fn new(all: Vec<Folder>) -> Folders {
        // Without the mailbox root (stored as "msgfolderroot"), whose
        // children are the top-level mailboxes.
        let mail: Vec<Folder> = all.into_iter().filter(|f| !is_root(f) && f.class == FolderClass::Mail && !f.deleted).collect();
        let inbox = |f: &Folder| f.role.as_deref() == Some("inbox");
        let names: Vec<String> = {
            let by_id: HashMap<i64, &Folder> = mail.iter().map(|f| (f.id, f)).collect();
            let above = |f: &&Folder| f.parent_id.filter(|_| !inbox(f)).and_then(|id| by_id.get(&id).copied());
            mail.iter()
                .map(|f| {
                    let mut parts: Vec<&str> = std::iter::successors(Some(f), above).take(2 * MAX_FOLDER_DEPTH).map(|f| if inbox(f) { "INBOX" } else { &f.name }).collect();
                    parts.reverse();
                    parts.join("/")
                })
                .collect()
        };
        Folders(names.into_iter().zip(mail).collect())
    }

    fn find(&self, name: &str) -> Option<Folder> {
        self.0.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, f)| f.clone())
    }
}

/// The answer when a folder was to be made or renamed (codes of RFC 5530).
fn folder_answer(tag: &str, command: &str, done: anyhow::Result<Folder>) -> anyhow::Result<String> {
    let Err(e) = done else { return Ok(format!("{tag} OK {command} completed\r\n")) };
    let why = match e.downcast_ref::<FolderRefused>() {
        Some(FolderRefused::Taken(_)) => "[ALREADYEXISTS] Mailbox already exists",
        Some(FolderRefused::TooDeep | FolderRefused::TooMany) => "[LIMIT] Too many mailboxes, or too many inside each other",
        Some(FolderRefused::NoName | FolderRefused::LongName) => "[CANNOT] A mailbox can't have this name",
        Some(FolderRefused::IntoItself) => "[CANNOT] A mailbox can't be moved into itself",
        Some(FolderRefused::NoParent) => "The mailbox can't be changed right now",
        None => return Err(e),
    };
    Ok(format!("{tag} NO {why}\r\n"))
}

impl Mailbox {
    /// What `*` means in a set of UIDs.
    fn max_uid(&self) -> i64 {
        self.msgs.last().map(|(u, _, _)| *u).unwrap_or(0)
    }
}

/// The answer to a refused sign-in: the reason when it is only for a while
/// (RFC 5530 UNAVAILABLE: temporary, not a wrong password).
fn refusal(later: Option<&str>, command: &str) -> String {
    later.map_or_else(|| format!("{command} failed"), |why| format!("[UNAVAILABLE] {why}"))
}

/// The sign-in no longer stands: the connection ends.
const SIGNED_OUT_REPLY: &[u8] = b"* BYE Signed out, please sign in again\r\n";

/// Why a command isn't carried out.
enum Stop {
    /// The connection is gone.
    Gone(io::Error),
    /// Something the server needs for it failed (the database starts again).
    /// That is said: a mail program that hears of an empty folder instead
    /// removes its copies, and one that hears of a copy made removes the
    /// message.
    Failed(anyhow::Error),
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Stop {
        Stop::Gone(e)
    }
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Stop {
        Stop::Failed(e)
    }
}

type Done = std::result::Result<(), Stop>;

struct Session {
    app: Shared,
    user: Option<crate::store::User>,
    /// What the sign-in rests on, and when that was last looked at.
    standing: Option<(auth::Standing, std::time::Instant)>,
    mailbox: Option<Mailbox>,
    /// Message ids marked \Deleted this session.
    deleted: HashSet<i64>,
    ip: std::net::IpAddr,
    /// Why the last sign-in was refused for now (not a wrong password):
    /// answered as temporary, so apps don't ask for the password again.
    later: Option<&'static str>,
    /// Counts the connection, and the message being received.
    hold: Arc<Hold>,
    room: Arc<Hold>,
}

/// One connection; `hold` counts it (see [`Pool`]).
async fn session(app: Shared, tcp: TcpStream, implicit_tls: bool, ip: std::net::IpAddr, hold: &Arc<Hold>) -> io::Result<()> {
    let mut conn = Conn::new(Stream::Plain(tcp));
    if implicit_tls {
        let Some(tls) = app.imap_tls() else { return Ok(()) };
        conn.start_tls(TlsAcceptor::from(tls)).await?;
    }
    let room = app.mail_room().begin(ip, true, Some(hold));
    let mut s = Session { app, user: None, standing: None, mailbox: None, deleted: HashSet::new(), ip, later: None, hold: hold.clone(), room };
    conn.write(format!("* OK [CAPABILITY {}] Ondura IMAP ready\r\n", s.capability(&conn)).as_bytes()).await?;
    loop {
        let max_literals = if s.user.is_some() { MAX_LITERAL } else { MAX_LITERAL_SIGNED_OUT };
        conn.idle = if s.user.is_some() { IDLE_SIGNED_IN } else { IDLE_SIGNED_OUT };
        conn.max_line = if s.user.is_some() { MAX_LINE } else { MAX_LINE_SIGNED_OUT };
        if s.user.is_some() {
            conn.until = None;
        }
        s.room.set(0);
        let Some((tag, args)) = read_command(&mut conn, max_literals, &s.room).await? else { return Ok(()) };
        if tag.is_empty() {
            continue;
        }
        let cmd = args.first().map(|t| t.text().to_ascii_uppercase()).unwrap_or_default();
        let rest = &args[args.len().min(1)..];
        if s.signed_out() {
            conn.write(SIGNED_OUT_REPLY).await?;
            return Ok(());
        }
        if cmd == "LOGOUT" {
            conn.write(b"* BYE Ondura logging out\r\n").await?;
            conn.write(format!("{tag} OK LOGOUT completed\r\n").as_bytes()).await?;
            return Ok(());
        }
        match s.command(&mut conn, &tag, &cmd, rest).await {
            Ok(()) => {}
            Err(Stop::Gone(e)) => return Err(e),
            Err(Stop::Failed(e)) => {
                // The reasons that are meant for people; the others are for
                // the log (RFC 5530: UNAVAILABLE is temporary).
                let why = match crate::webmail::for_people(&e) {
                    Some(reason) => format!("[CANNOT] {}", reason.replace(['\r', '\n'], " ")),
                    None => {
                        warn!(user = %s.user.as_ref().map(|u| u.email.as_str()).unwrap_or_default(), "IMAP {cmd}: {e:#}");
                        "[UNAVAILABLE] Try again later".into()
                    }
                };
                conn.write(format!("{tag} NO {why}\r\n").as_bytes()).await?;
            }
        }
    }
}

impl Session {
    fn capability(&self, conn: &Conn) -> String {
        let mut caps = vec!["IMAP4rev1", "IDLE", "UIDPLUS", "MOVE", "NAMESPACE", "LITERAL+"];
        if conn.is_tls() {
            caps.push("AUTH=PLAIN");
        } else if self.app.imap_tls().is_some() {
            caps.push("STARTTLS");
            caps.push("LOGINDISABLED");
        } else {
            caps.push("AUTH=PLAIN");
        }
        caps.join(" ")
    }

    async fn command(&mut self, conn: &mut Conn, tag: &str, cmd: &str, rest: &[Tok]) -> Done {
        match cmd {
            "CAPABILITY" => {
                conn.write(format!("* CAPABILITY {}\r\n{tag} OK CAPABILITY completed\r\n", self.capability(conn)).as_bytes()).await?;
            }
            "NOOP" | "CHECK" => {
                self.announce(conn).await?;
                conn.write(format!("{tag} OK {cmd} completed\r\n").as_bytes()).await?;
            }
            "STARTTLS" => {
                if conn.is_tls() {
                    conn.write(format!("{tag} NO already using TLS\r\n").as_bytes()).await?;
                } else if let Some(tls) = self.app.imap_tls() {
                    conn.write(format!("{tag} OK begin TLS negotiation\r\n").as_bytes()).await?;
                    conn.start_tls(TlsAcceptor::from(tls)).await?;
                } else {
                    conn.write(format!("{tag} NO TLS not available\r\n").as_bytes()).await?;
                }
            }
            // One sign-in per connection (RFC 3501): the open folder is the first one's.
            "LOGIN" | "AUTHENTICATE" if self.user.is_some() => {
                conn.write(format!("{tag} BAD Already signed in\r\n").as_bytes()).await?;
            }
            "LOGIN" => self.cmd_login(conn, tag, rest).await?,
            "AUTHENTICATE" => self.cmd_authenticate(conn, tag, rest).await?,
            _ if self.user.is_none() => {
                conn.write(format!("{tag} NO Please authenticate first\r\n").as_bytes()).await?;
            }
            "LIST" | "LSUB" => self.cmd_list(conn, tag, cmd, rest).await?,
            "NAMESPACE" => {
                conn.write(format!("* NAMESPACE ((\"\" \"/\")) NIL NIL\r\n{tag} OK NAMESPACE completed\r\n").as_bytes()).await?;
            }
            "SELECT" | "EXAMINE" => self.cmd_select(conn, tag, cmd, rest).await?,
            "STATUS" => self.cmd_status(conn, tag, rest).await?,
            "CREATE" => self.cmd_create(conn, tag, rest).await?,
            "DELETE" => self.cmd_delete(conn, tag, rest).await?,
            "RENAME" => self.cmd_rename(conn, tag, rest).await?,
            "SUBSCRIBE" | "UNSUBSCRIBE" => {
                conn.write(format!("{tag} OK {cmd} completed\r\n").as_bytes()).await?;
            }
            "APPEND" => self.cmd_append(conn, tag, rest).await?,
            "FETCH" => self.cmd_fetch(conn, tag, rest, false).await?,
            "STORE" => self.cmd_store(conn, tag, rest, false).await?,
            "SEARCH" => self.cmd_search(conn, tag, rest, false).await?,
            "COPY" => self.cmd_copy(conn, tag, rest, false).await?,
            "MOVE" => self.cmd_move(conn, tag, rest, false).await?,
            "EXPUNGE" => self.cmd_expunge(conn, tag).await?,
            "CLOSE" => {
                self.expunge()?;
                self.mailbox = None;
                conn.write(format!("{tag} OK CLOSE completed\r\n").as_bytes()).await?;
            }
            "UID" => self.cmd_uid(conn, tag, rest).await?,
            "IDLE" => self.cmd_idle(conn, tag).await?,
            _ => {
                conn.write(format!("{tag} BAD Command not recognized\r\n").as_bytes()).await?;
            }
        }
        Ok(())
    }

    fn uid(&self) -> i64 {
        self.user.as_ref().map(|u| u.id).unwrap_or(0)
    }

    /// Whether the sign-in of this connection no longer stands (the password
    /// was changed, the account turned off …), asked at most every
    /// [`auth::Standing::RECHECK`].
    fn signed_out(&mut self) -> bool {
        let Some((standing, checked)) = &mut self.standing else { return false };
        if checked.elapsed() < auth::Standing::RECHECK {
            return false;
        }
        // What can't be told now is asked again with the next command.
        let Ok(user) = standing.mailbox_user(&self.app.store) else { return false };
        *checked = std::time::Instant::now();
        user.is_none()
    }

    async fn authed(&mut self, conn: &mut Conn, login: &str, password: &str) -> io::Result<bool> {
        let store = self.app.store.clone();
        let (l, p, ip) = (login.to_string(), password.to_string(), self.ip);
        let res = tokio::task::spawn_blocking(move || auth::login_connection(&store, &l, &p, Some(ip))).await;
        if let Ok(Err(e)) = &res {
            crate::audit::mail_sign_in_failed(&self.app, "IMAP", login, e, ip);
        }
        self.later = res.as_ref().ok().and_then(|r| r.as_ref().err()?.later());
        match res {
            Ok(Ok((user, _))) if user.mailbox && !self.hold.signed_in(user.id, MAX_CONNECTIONS_PER_ACCOUNT) => {
                info!(user = %user.email, %ip, "IMAP login refused: too many connections");
                self.later = Some(TOO_MANY);
                Ok(false)
            }
            // A valid account with no mailbox cannot use IMAP.
            Ok(Ok((user, standing))) if user.mailbox => {
                self.room.belongs_to(user.id);
                self.user = Some(user);
                self.standing = Some((standing, std::time::Instant::now()));
                Ok(true)
            }
            _ => {
                // Slow down credential guessing a little.
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = conn;
                Ok(false)
            }
        }
    }

    async fn cmd_login(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> io::Result<()> {
        if !conn.is_tls() && self.app.imap_tls().is_some() {
            conn.write(format!("{tag} NO [PRIVACYREQUIRED] Use STARTTLS first\r\n").as_bytes()).await?;
            return Ok(());
        }
        if args.len() < 2 {
            conn.write(format!("{tag} BAD LOGIN needs a user and password\r\n").as_bytes()).await?;
            return Ok(());
        }
        let user = args[0].text();
        let pass = args[1].text();
        if self.authed(conn, &user, &pass).await? {
            conn.write(format!("{tag} OK [CAPABILITY {}] LOGIN completed\r\n", self.capability(conn)).as_bytes()).await?;
        } else {
            conn.write(format!("{tag} NO {}\r\n", refusal(self.later, "LOGIN")).as_bytes()).await?;
        }
        Ok(())
    }

    async fn cmd_authenticate(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> io::Result<()> {
        let mech = args.first().map(|t| t.text().to_ascii_uppercase()).unwrap_or_default();
        if mech != "PLAIN" {
            conn.write(format!("{tag} NO Unsupported authentication mechanism\r\n").as_bytes()).await?;
            return Ok(());
        }
        // Initial response may be inline (SASL-IR) or requested with a challenge.
        let b64 = if args.len() >= 2 {
            args[1].text()
        } else {
            conn.write(b"+ \r\n").await?;
            conn.read_line().await?.unwrap_or_default()
        };
        if b64.trim() == "*" {
            conn.write(format!("{tag} BAD authentication cancelled\r\n").as_bytes()).await?;
            return Ok(());
        }
        let decoded = base64::engine::general_purpose::STANDARD.decode(b64.trim()).unwrap_or_default();
        // authzid \0 authcid \0 passwd
        let parts: Vec<&[u8]> = decoded.split(|&b| b == 0).collect();
        if parts.len() == 3 {
            let user = String::from_utf8_lossy(parts[1]).into_owned();
            let pass = String::from_utf8_lossy(parts[2]).into_owned();
            if self.authed(conn, &user, &pass).await? {
                conn.write(format!("{tag} OK [CAPABILITY {}] AUTHENTICATE completed\r\n", self.capability(conn)).as_bytes()).await?;
                return Ok(());
            }
        }
        conn.write(format!("{tag} NO {}\r\n", refusal(self.later, "AUTHENTICATE")).as_bytes()).await?;
        Ok(())
    }

    // --------------------------------------------------------- folder mapping

    fn folders(&self) -> anyhow::Result<Folders> {
        Ok(Folders::new(self.app.store.folders(self.uid())?))
    }

    /// The folder that `parents` (`["A", "B"]` for `A/B`) lead to, made where
    /// it is missing; none for the top.
    fn folder_above(&self, folders: &Folders, parents: &[&str]) -> anyhow::Result<Option<i64>> {
        if parents.len() >= MAX_FOLDER_DEPTH {
            anyhow::bail!(FolderRefused::TooDeep);
        }
        let mut above = None;
        for (i, name) in parents.iter().enumerate() {
            above = Some(match folders.find(&parents[..=i].join("/")) {
                Some(f) => f.id,
                None => self.app.store.create_folder(self.uid(), above, name, FolderClass::Mail, "imap")?.id,
            });
        }
        Ok(above)
    }

    fn special_use(f: &Folder) -> &'static str {
        match f.role.as_deref() {
            Some("sentitems") => " \\Sent",
            Some("drafts") => " \\Drafts",
            Some("deleteditems") => " \\Trash",
            Some("junkemail") => " \\Junk",
            Some("archive") => " \\Archive",
            _ => "",
        }
    }

    async fn cmd_list(&mut self, conn: &mut Conn, tag: &str, cmd: &str, args: &[Tok]) -> Done {
        let folders = self.folders()?;
        let pattern = args.get(1).map(|t| t.text()).unwrap_or_default();
        let parents: HashSet<i64> = folders.0.iter().filter_map(|(_, f)| f.parent_id).collect();
        let mut out = String::new();
        for (name, f) in &folders.0 {
            if list_match(&pattern, name) {
                let kids = if parents.contains(&f.id) { "\\HasChildren" } else { "\\HasNoChildren" };
                out.push_str(&format!("* {cmd} ({kids}{}) \"/\" \"{}\"\r\n", Self::special_use(f), imap_escape(name)));
            }
        }
        conn.write(format!("{out}{tag} OK {cmd} completed\r\n").as_bytes()).await?;
        Ok(())
    }

    async fn cmd_select(&mut self, conn: &mut Conn, tag: &str, cmd: &str, args: &[Tok]) -> Done {
        // The folder open so far is closed, also when this one can't be opened.
        self.mailbox = None;
        let folders = self.folders()?;
        let Some(name) = args.first().map(|t| t.text()) else {
            conn.write(format!("{tag} BAD {cmd} needs a mailbox\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(folder) = folders.find(&name) else {
            conn.write(format!("{tag} NO [NONEXISTENT] Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        let read_only = cmd == "EXAMINE";
        let msgs = self.app.store.mailbox_uids(folder.id)?;
        let exists = msgs.len();
        let unseen = msgs.iter().position(|(_, _, fl)| fl & flags::READ == 0).map(|p| p + 1);
        let uidnext = self.app.store.imap_uidnext(self.uid())?;
        let uidvalidity = folder.id as u32;
        self.mailbox = Some(Mailbox { folder, msgs, read_only });
        conn.write(b"* FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)\r\n").await?;
        conn.write(format!("* {exists} EXISTS\r\n").as_bytes()).await?;
        conn.write(b"* 0 RECENT\r\n").await?;
        if let Some(u) = unseen {
            conn.write(format!("* OK [UNSEEN {u}] First unseen\r\n").as_bytes()).await?;
        }
        conn.write(format!("* OK [UIDVALIDITY {uidvalidity}] UIDs valid\r\n").as_bytes()).await?;
        conn.write(format!("* OK [UIDNEXT {uidnext}] Predicted next UID\r\n").as_bytes()).await?;
        let perm = if read_only { "* OK [PERMANENTFLAGS ()] Read-only\r\n" } else { "* OK [PERMANENTFLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)] Limited\r\n" };
        conn.write(perm.as_bytes()).await?;
        let resp = if read_only { "READ-ONLY" } else { "READ-WRITE" };
        conn.write(format!("{tag} OK [{resp}] {cmd} completed\r\n").as_bytes()).await?;
        Ok(())
    }

    async fn cmd_status(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> Done {
        let folders = self.folders()?;
        let Some(name) = args.first().map(|t| t.text()) else {
            conn.write(format!("{tag} BAD STATUS needs a mailbox\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(folder) = folders.find(&name) else {
            conn.write(format!("{tag} NO Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        let msgs = self.app.store.mailbox_uids(folder.id)?;
        let messages = msgs.len();
        let unseen = msgs.iter().filter(|(_, _, fl)| fl & flags::READ == 0).count();
        let uidnext = self.app.store.imap_uidnext(self.uid())?;
        let uidvalidity = folder.id as u32;
        let wants: Vec<String> = args.iter().skip(1).map(|t| t.text().to_ascii_uppercase()).collect();
        let mut parts = Vec::new();
        for w in &wants {
            match w.as_str() {
                "MESSAGES" => parts.push(format!("MESSAGES {messages}")),
                "RECENT" => parts.push("RECENT 0".to_string()),
                "UIDNEXT" => parts.push(format!("UIDNEXT {uidnext}")),
                "UIDVALIDITY" => parts.push(format!("UIDVALIDITY {uidvalidity}")),
                "UNSEEN" => parts.push(format!("UNSEEN {unseen}")),
                _ => {}
            }
        }
        conn.write(format!("* STATUS \"{}\" ({})\r\n{tag} OK STATUS completed\r\n", imap_escape(&name), parts.join(" ")).as_bytes()).await?;
        Ok(())
    }

    async fn cmd_create(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> Done {
        let Some(name) = args.first().map(|t| t.text()) else {
            conn.write(format!("{tag} BAD CREATE needs a name\r\n").as_bytes()).await?;
            return Ok(());
        };
        // "A/B/C" creates C below A/B, and A and B first where missing.
        let parts: Vec<&str> = name.trim_matches('/').split('/').filter(|p| !p.is_empty()).collect();
        let Some((leaf, parents)) = parts.split_last() else {
            conn.write(format!("{tag} BAD CREATE needs a name\r\n").as_bytes()).await?;
            return Ok(());
        };
        let folders = self.folders()?;
        if folders.find(&parts.join("/")).is_some() {
            conn.write(format!("{tag} NO [ALREADYEXISTS] Mailbox already exists\r\n").as_bytes()).await?;
            return Ok(());
        }
        let made = self.folder_above(&folders, parents).and_then(|above| self.app.store.create_folder(self.uid(), above, leaf, FolderClass::Mail, "imap"));
        conn.write(folder_answer(tag, "CREATE", made)?.as_bytes()).await?;
        Ok(())
    }

    async fn cmd_delete(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> Done {
        let folders = self.folders()?;
        let Some(folder) = args.first().and_then(|t| folders.find(&t.text())) else {
            conn.write(format!("{tag} NO Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        if folder.role.is_some() {
            conn.write(format!("{tag} NO Cannot delete a system mailbox\r\n").as_bytes()).await?;
            return Ok(());
        }
        self.app.store.delete_folder(folder.id, "imap")?;
        conn.write(format!("{tag} OK DELETE completed\r\n").as_bytes()).await?;
        Ok(())
    }

    async fn cmd_rename(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> Done {
        let folders = self.folders()?;
        let (Some(from), Some(to)) = (args.first().map(|t| t.text()), args.get(1).map(|t| t.text())) else {
            conn.write(format!("{tag} BAD RENAME needs two names\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(folder) = folders.find(&from) else {
            conn.write(format!("{tag} NO [NONEXISTENT] Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        if folder.role.is_some() {
            conn.write(format!("{tag} NO [CANNOT] A system mailbox keeps its name\r\n").as_bytes()).await?;
            return Ok(());
        }
        // "A/B" to "C/D" moves the folder to C under the name D, "A/B" to
        // "B" to the top.
        let parts: Vec<&str> = to.split('/').filter(|p| !p.is_empty()).collect();
        let Some((leaf, parents)) = parts.split_last() else {
            conn.write(format!("{tag} BAD RENAME needs two names\r\n").as_bytes()).await?;
            return Ok(());
        };
        // Said before the folders above it are made.
        let refused = if folders.find(&parts.join("/")).is_some_and(|f| f.id != folder.id) {
            Some(FolderRefused::Taken(String::new()))
        } else if (0..parents.len()).any(|i| folders.find(&parts[..=i].join("/")).is_some_and(|f| f.id == folder.id)) {
            Some(FolderRefused::IntoItself)
        } else {
            None
        };
        if let Some(e) = refused {
            conn.write(folder_answer(tag, "RENAME", Err(e.into()))?.as_bytes()).await?;
            return Ok(());
        }
        let moved = self.folder_above(&folders, parents).and_then(|above| {
            let above = above.map_or_else(|| self.app.store.folder_by_role(self.uid(), "root").map(|f| f.map(|f| f.id)), |id| Ok(Some(id)))?;
            self.app.store.update_folder(folder.id, Some(leaf), above)
        });
        conn.write(folder_answer(tag, "RENAME", moved)?.as_bytes()).await?;
        Ok(())
    }

    async fn cmd_append(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> Done {
        let folders = self.folders()?;
        let Some(name) = args.first().map(|t| t.text()) else {
            conn.write(format!("{tag} BAD APPEND needs a mailbox\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(folder) = folders.find(&name) else {
            conn.write(format!("{tag} NO [TRYCREATE] Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        // The message is the last literal; optional flag list / date precede it.
        let Some(Tok::Literal(raw)) = args.iter().rev().find(|t| matches!(t, Tok::Literal(_))) else {
            conn.write(format!("{tag} BAD APPEND needs a message literal\r\n").as_bytes()).await?;
            return Ok(());
        };
        let mut set = 0i64;
        let mut in_flags = false;
        for t in args {
            match t {
                Tok::LParen => in_flags = true,
                Tok::RParen => in_flags = false,
                Tok::Atom(a) if in_flags => set |= flag_bit(a),
                _ => {}
            }
        }
        let who = self.user.as_ref().map(|u| u.email.clone()).unwrap_or_default();
        if let Err(m) = crate::antivirus::check_stored_mail(&self.app, &who, "IMAP APPEND", raw).await {
            let m = m.replace(['\r', '\n'], " ");
            conn.write(format!("{tag} NO [CANNOT] {m}\r\n").as_bytes()).await?;
            return Ok(());
        }
        // The optional date-time ("15-Dec-2026 17:16:33 +0100") becomes the
        // arrival time, so migrated mail keeps its original date.
        let received = args.iter().find_map(|t| match t {
            Tok::Str(s) => append_date(s),
            _ => None,
        });
        let received = received.filter(|t| *t > 0).map(|t| t.min(now() + 86_400)).unwrap_or_else(now);
        let id = self.app.store.insert_mail(NewMail { user_id: self.uid(), folder_id: folder.id, mime: raw, flags: set, received, writer: "imap" })?;
        // The message is there; only its number may not be known.
        let uid = self.app.store.item(id).ok().flatten().and_then(|i| i.imap_uid);
        let code = uid.map(|uid| format!("[APPENDUID {} {uid}] ", folder.id as u32)).unwrap_or_default();
        conn.write(format!("{tag} OK {code}APPEND completed\r\n").as_bytes()).await?;
        Ok(())
    }

    // --------------------------------------------------------- fetch/store/search

    fn require_mailbox(&self) -> Option<&Mailbox> {
        self.mailbox.as_ref()
    }

    /// A message of the open folder. Since that was opened, others may have
    /// deleted it or moved it somewhere else: there it is left alone.
    fn here(&self, id: i64) -> anyhow::Result<Option<Item>> {
        let Some(mb) = &self.mailbox else { return Ok(None) };
        Ok(self.app.store.item(id)?.filter(|i| i.folder_id == mb.folder.id))
    }

    /// Tells the mail program what has come and gone in the open folder.
    async fn announce(&mut self, conn: &mut Conn) -> Done {
        let Some(mb) = &mut self.mailbox else { return Ok(()) };
        let fresh = self.app.store.mailbox_uids(mb.folder.id)?;
        let still: HashSet<(i64, i64)> = fresh.iter().map(|(uid, id, _)| (*uid, *id)).collect();
        let mut out = String::new();
        // From the end, so the numbers of those before stay as they are.
        for (i, _) in mb.msgs.iter().enumerate().rev().filter(|(_, (uid, id, _))| !still.contains(&(*uid, *id))) {
            out.push_str(&format!("* {} EXPUNGE\r\n", i + 1));
        }
        let left = mb.msgs.iter().filter(|(uid, id, _)| still.contains(&(*uid, *id))).count();
        if fresh.len() != left {
            out.push_str(&format!("* {} EXISTS\r\n", fresh.len()));
        }
        mb.msgs = fresh;
        if !out.is_empty() {
            conn.write(out.as_bytes()).await?;
        }
        Ok(())
    }

    /// Resolve a sequence/UID set against the current mailbox to a list of
    /// (seqno, uid, id). `by_uid` selects UID vs sequence numbering.
    fn resolve_set(&self, set: &str, by_uid: bool) -> Vec<(usize, i64, i64)> {
        let Some(mb) = &self.mailbox else { return Vec::new() };
        let n = mb.msgs.len();
        if n == 0 {
            return Vec::new();
        }
        let set = parse_set(set, if by_uid { mb.max_uid() } else { n as i64 });
        mb.msgs.iter().enumerate().filter(|(idx, (uid, _, _))| in_set(&set, if by_uid { *uid } else { (idx + 1) as i64 })).map(|(idx, (uid, id, _))| (idx + 1, *uid, *id)).collect()
    }

    async fn cmd_fetch(&mut self, conn: &mut Conn, tag: &str, args: &[Tok], by_uid: bool) -> Done {
        if self.require_mailbox().is_none() {
            conn.write(format!("{tag} NO No mailbox selected\r\n").as_bytes()).await?;
            return Ok(());
        }
        let Some(set) = args.first().map(|t| t.text()) else {
            conn.write(format!("{tag} BAD FETCH needs a set\r\n").as_bytes()).await?;
            return Ok(());
        };
        let want = fetch_items(&args[1..]);
        if want.sections.len() > MAX_SECTIONS {
            conn.write(format!("{tag} BAD Too many parts\r\n").as_bytes()).await?;
            return Ok(());
        }
        let targets = self.resolve_set(&set, by_uid);
        for (seq, uid, id) in targets {
            self.fetch_one(conn, seq, uid, id, &want, by_uid).await?;
        }
        conn.write(format!("{tag} OK FETCH completed\r\n").as_bytes()).await?;
        Ok(())
    }

    /// The answer about one message. Its parts go out one after the other,
    /// straight from the one copy of the message, so asking for many of them
    /// doesn't multiply it.
    async fn fetch_one(&self, conn: &mut Conn, seq: usize, uid: i64, id: i64, want: &FetchWant, by_uid: bool) -> Done {
        let Some(item) = self.here(id)? else { return Ok(()) };
        let raw = if want.needs_body {
            // Gone since; an empty one would be kept as what it says.
            let Some(raw) = self.app.store.mime(id)? else { return Ok(()) };
            raw
        } else {
            Vec::new()
        };
        let mut parts: Vec<String> = Vec::new();
        // UID is always returned for UID FETCH.
        if want.uid || by_uid {
            parts.push(format!("UID {uid}"));
        }
        if want.flags {
            parts.push(format!("FLAGS ({})", self.flags_string(id, item.flags)));
        }
        if want.internaldate {
            parts.push(format!("INTERNALDATE \"{}\"", internal_date(item.received)));
        }
        if want.size {
            parts.push(format!("RFC822.SIZE {}", item.size.max(raw.len() as i64)));
        }
        if want.envelope {
            parts.push(format!("ENVELOPE {}", envelope(&item)));
        }
        if want.bodystructure {
            parts.push(format!("BODYSTRUCTURE {}", bodystructure(&raw)));
        }
        let mut out = format!("* {seq} FETCH ({}", parts.join(" ")).into_bytes();
        let mut first = parts.is_empty();
        let whole = |key: &str, part: &str| (key.to_string(), section_data(&raw, part));
        let literals = want
            .sections
            .iter()
            .map(|sec| {
                let off = sec.partial.map(|(o, _)| format!("<{o}>")).unwrap_or_default();
                (format!("BODY[{}]{off}", sec.part), apply_partial(section_data(&raw, &sec.part), sec.partial))
            })
            .chain(want.rfc822.iter().map(|r| if r.is_empty() { whole("RFC822", "") } else { whole(&format!("RFC822.{r}"), r) }));
        for (key, data) in literals {
            if !std::mem::take(&mut first) {
                out.push(b' ');
            }
            // Bytes, not text: a literal says how many bytes follow, and a
            // message is whatever its sender sent. Turned into text, every
            // byte that isn't UTF-8 would grow to three, and the end of the
            // message would spill out of the literal as answers of the server.
            out.extend_from_slice(format!("{key} {{{}}}\r\n", data.len()).as_bytes());
            if out.len() + data.len() > 64 * 1024 {
                conn.write_part(&out).await?;
                conn.write_part(&data).await?;
                out.clear();
            } else {
                out.extend_from_slice(&data);
            }
        }
        out.extend_from_slice(b")\r\n");
        conn.write(&out).await?;
        // \Seen is set implicitly by a non-peek BODY[...] fetch.
        if want.sets_seen && !self.mailbox.as_ref().map(|m| m.read_only).unwrap_or(true) && item.flags & flags::READ == 0 {
            let _ = self.app.store.update_flags(id, flags::READ, 0, None, "imap");
        }
        Ok(())
    }

    fn flags_string(&self, id: i64, bits: i64) -> String {
        let mut out = Vec::new();
        if bits & flags::READ != 0 {
            out.push("\\Seen");
        }
        if bits & flags::FLAGGED != 0 {
            out.push("\\Flagged");
        }
        if bits & flags::ANSWERED != 0 {
            out.push("\\Answered");
        }
        if bits & flags::DRAFT != 0 {
            out.push("\\Draft");
        }
        if self.deleted.contains(&id) {
            out.push("\\Deleted");
        }
        out.join(" ")
    }

    async fn cmd_store(&mut self, conn: &mut Conn, tag: &str, args: &[Tok], by_uid: bool) -> Done {
        if self.mailbox.as_ref().map(|m| m.read_only).unwrap_or(true) {
            conn.write(format!("{tag} NO Mailbox is read-only\r\n").as_bytes()).await?;
            return Ok(());
        }
        let Some(set) = args.first().map(|t| t.text()) else {
            conn.write(format!("{tag} BAD STORE needs a set\r\n").as_bytes()).await?;
            return Ok(());
        };
        let op = args.get(1).map(|t| t.text().to_ascii_uppercase()).unwrap_or_default();
        let silent = op.ends_with(".SILENT");
        let mode = if op.starts_with('+') { 1 } else if op.starts_with('-') { -1 } else { 0 };
        let mut new_bits = 0i64;
        let mut set_deleted = false;
        let mut in_list = false;
        for t in args.iter().skip(2) {
            match t {
                Tok::LParen => in_list = true,
                Tok::RParen => in_list = false,
                Tok::Atom(a) | Tok::Str(a) => {
                    let _ = in_list;
                    if a.eq_ignore_ascii_case("\\Deleted") {
                        set_deleted = true;
                    } else {
                        new_bits |= flag_bit(a);
                    }
                }
                _ => {}
            }
        }
        let targets = self.resolve_set(&set, by_uid);
        for (seq, uid, id) in targets {
            let Some(item) = self.here(id)? else { continue };
            let (set_b, clear_b) = match mode {
                1 => (new_bits, 0),
                -1 => (0, new_bits),
                _ => (new_bits, !new_bits & (flags::READ | flags::FLAGGED | flags::ANSWERED | flags::DRAFT)),
            };
            if set_b != 0 || clear_b != 0 {
                self.app.store.update_flags(id, set_b, clear_b, None, "imap")?;
            }
            match mode {
                1 if set_deleted => {
                    self.deleted.insert(id);
                }
                -1 if set_deleted => {
                    self.deleted.remove(&id);
                }
                0 => {
                    if set_deleted {
                        self.deleted.insert(id);
                    } else {
                        self.deleted.remove(&id);
                    }
                }
                _ => {}
            }
            if !silent {
                let bits = (item.flags | set_b) & !clear_b;
                let uidpart = if by_uid { format!(" UID {uid}") } else { String::new() };
                conn.write(format!("* {seq} FETCH (FLAGS ({}){uidpart})\r\n", self.flags_string(id, bits)).as_bytes()).await?;
            }
        }
        // Refresh the cached flags snapshot.
        self.reload_flags()?;
        conn.write(format!("{tag} OK STORE completed\r\n").as_bytes()).await?;
        Ok(())
    }

    fn reload_flags(&mut self) -> anyhow::Result<()> {
        if let Some(mb) = &mut self.mailbox {
            let now: HashMap<i64, i64> = self.app.store.mailbox_uids(mb.folder.id)?.into_iter().map(|(_, id, fl)| (id, fl)).collect();
            for m in &mut mb.msgs {
                if let Some(fl) = now.get(&m.1) {
                    m.2 = *fl;
                }
            }
        }
        Ok(())
    }

    async fn cmd_search(&mut self, conn: &mut Conn, tag: &str, args: &[Tok], by_uid: bool) -> Done {
        let Some(mb) = self.require_mailbox() else {
            conn.write(format!("{tag} NO No mailbox selected\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(key) = SearchParser { toks: args, at: 0, keys: 0, max_seq: mb.msgs.len() as i64, max_uid: mb.max_uid() }.all() else {
            conn.write(format!("{tag} BAD Search keys not understood\r\n").as_bytes()).await?;
            return Ok(());
        };
        // Reads message after message when it looks for text.
        let results: anyhow::Result<Vec<String>> = crate::blocking(|| {
            let mut found = Vec::new();
            for (idx, (uid, id, fl)) in mb.msgs.iter().enumerate() {
                let m = Candidate { store: &self.app.store, seq: (idx + 1) as i64, uid: *uid, id: *id, bits: *fl, deleted: self.deleted.contains(id), item: Default::default(), raw: Default::default(), text: Default::default(), failed: Default::default() };
                let matches = m.matches(&key);
                // Not looked at isn't the same as not found.
                if let Some(e) = m.failed.into_inner() {
                    return Err(e);
                }
                if matches {
                    found.push(if by_uid { uid.to_string() } else { (idx + 1).to_string() });
                }
            }
            Ok(found)
        });
        let results = results?;
        conn.write(format!("* SEARCH {}\r\n{tag} OK SEARCH completed\r\n", results.join(" ")).as_bytes()).await?;
        Ok(())
    }

    async fn cmd_copy(&mut self, conn: &mut Conn, tag: &str, args: &[Tok], by_uid: bool) -> Done {
        let folders = self.folders()?;
        let (Some(set), Some(name)) = (args.first().map(|t| t.text()), args.get(1).map(|t| t.text())) else {
            conn.write(format!("{tag} BAD COPY needs a set and mailbox\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(target) = folders.find(&name) else {
            conn.write(format!("{tag} NO [TRYCREATE] Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        // All of them or none (RFC 3501): to many programs a move is a copy
        // and then a deletion, and only a refused copy stops the deletion.
        let mut made = Vec::new();
        for (_, _, id) in self.resolve_set(&set, by_uid) {
            let copied = self.here(id).and_then(|there| there.map(|_| self.app.store.copy_item(id, target.id, "imap")).transpose());
            match copied {
                Ok(copy) => made.extend(copy),
                Err(e) => {
                    for copy in made {
                        let _ = self.app.store.delete_item(copy, "imap");
                    }
                    return Err(e.into());
                }
            }
        }
        conn.write(format!("{tag} OK COPY completed\r\n").as_bytes()).await?;
        Ok(())
    }

    async fn cmd_move(&mut self, conn: &mut Conn, tag: &str, args: &[Tok], by_uid: bool) -> Done {
        let folders = self.folders()?;
        let (Some(set), Some(name)) = (args.first().map(|t| t.text()), args.get(1).map(|t| t.text())) else {
            conn.write(format!("{tag} BAD MOVE needs a set and mailbox\r\n").as_bytes()).await?;
            return Ok(());
        };
        let Some(target) = folders.find(&name) else {
            conn.write(format!("{tag} NO [TRYCREATE] Mailbox does not exist\r\n").as_bytes()).await?;
            return Ok(());
        };
        let moved = self.resolve_set(&set, by_uid).into_iter().try_for_each(|(_, _, id)| match self.here(id)? {
            Some(_) => self.app.store.move_item(id, target.id, "imap"),
            None => Ok(()),
        });
        // Those that went before one didn't are said to have gone.
        self.announce(conn).await?;
        moved?;
        conn.write(format!("{tag} OK MOVE completed\r\n").as_bytes()).await?;
        Ok(())
    }

    /// Removes the messages marked \Deleted from the open folder.
    fn expunge(&mut self) -> anyhow::Result<()> {
        let Some(mb) = self.mailbox.as_ref().filter(|m| !m.read_only) else { return Ok(()) };
        let gone: Vec<i64> = mb.msgs.iter().map(|(_, id, _)| *id).filter(|id| self.deleted.contains(id)).collect();
        let trash = self.app.store.folder_by_role(self.uid(), "deleteditems")?.filter(|t| t.id != mb.folder.id);
        for id in gone {
            // In Trash already (or no Trash): hard-delete; otherwise move to Trash.
            if self.here(id)?.is_some() {
                match &trash {
                    Some(t) => self.app.store.move_item(id, t.id, "imap")?,
                    None => self.app.store.delete_item(id, "imap")?,
                }
            }
            self.deleted.remove(&id);
        }
        Ok(())
    }

    async fn cmd_expunge(&mut self, conn: &mut Conn, tag: &str) -> Done {
        if self.mailbox.as_ref().map(|m| m.read_only).unwrap_or(true) {
            conn.write(format!("{tag} NO Mailbox is read-only\r\n").as_bytes()).await?;
            return Ok(());
        }
        let expunged = self.expunge();
        self.announce(conn).await?;
        expunged?;
        conn.write(format!("{tag} OK EXPUNGE completed\r\n").as_bytes()).await?;
        Ok(())
    }

    async fn cmd_uid(&mut self, conn: &mut Conn, tag: &str, args: &[Tok]) -> Done {
        let sub = args.first().map(|t| t.text().to_ascii_uppercase()).unwrap_or_default();
        let rest = &args[args.len().min(1)..];
        match sub.as_str() {
            "FETCH" => self.cmd_fetch(conn, tag, rest, true).await,
            "STORE" => self.cmd_store(conn, tag, rest, true).await,
            "SEARCH" => self.cmd_search(conn, tag, rest, true).await,
            "COPY" => self.cmd_copy(conn, tag, rest, true).await,
            "MOVE" => self.cmd_move(conn, tag, rest, true).await,
            "EXPUNGE" => self.cmd_expunge(conn, tag).await,
            _ => {
                conn.write(format!("{tag} BAD Unknown UID command\r\n").as_bytes()).await?;
                Ok(())
            }
        }
    }

    /// [`Session::announce`] while a program idles: what can't be looked up
    /// now is with the next look.
    async fn announce_idle(&mut self, conn: &mut Conn) -> io::Result<()> {
        match self.announce(conn).await {
            Err(Stop::Gone(e)) => Err(e),
            Err(Stop::Failed(e)) => {
                warn!("IMAP IDLE: {e:#}");
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    async fn cmd_idle(&mut self, conn: &mut Conn, tag: &str) -> Done {
        // Woken by the store's change notices instead of asking the database
        // every few seconds: an app idles all day, often on several folders.
        let mut changes = self.app.store.subscribe();
        conn.write(b"+ idling\r\n").await?;
        let folder_id = self.mailbox.as_ref().map(|m| m.folder.id);
        let user_id = self.uid();
        self.announce_idle(conn).await?;
        // Now and then anyway, for changes made without a notice.
        let mut fallback = tokio::time::interval(IDLE_RECHECK);
        fallback.tick().await;
        // A program that is still there begins a new one every half hour
        // (RFC 2177); without that the connection of one that has gone,
        // a telephone out of reach, would stay for good.
        let until = Instant::now() + IDLE_SIGNED_IN;
        loop {
            let check = tokio::select! {
                line = conn.read_line_by(until) => {
                    match line? {
                        Some(l) if l.trim().eq_ignore_ascii_case("DONE") => break,
                        Some(_) => false,
                        None => return Ok(()),
                    }
                }
                notice = changes.recv() => match notice {
                    Ok(n) => n.user_id == user_id && (Some(n.folder_id) == folder_id || n.folder_id == 0),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                    // The store is going away (shutdown): end like a lost connection.
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                },
                _ = fallback.tick() => {
                    if self.signed_out() {
                        conn.write(SIGNED_OUT_REPLY).await?;
                        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "signed out").into());
                    }
                    true
                }
            };
            if !check {
                continue;
            }
            // A delivery or a move raises several notices at once: look once.
            tokio::time::sleep(IDLE_SETTLE).await;
            while changes.try_recv().is_ok() {}
            self.announce_idle(conn).await?;
        }
        conn.write(format!("{tag} OK IDLE terminated\r\n").as_bytes()).await?;
        Ok(())
    }
}

// ---------------------------------------------------------------- helpers

fn flag_bit(name: &str) -> i64 {
    match name.to_ascii_lowercase().as_str() {
        "\\seen" => flags::READ,
        "\\flagged" => flags::FLAGGED,
        "\\answered" => flags::ANSWERED,
        "\\draft" => flags::DRAFT,
        _ => 0,
    }
}

/// A set (`1:4,7,9:*`) as ranges in order, those that meet put together:
/// however often a set names the same messages, they are gone through once.
fn parse_set(set: &str, max: i64) -> Vec<(i64, i64)> {
    let mut ranges: Vec<(i64, i64)> = set
        .split(',')
        .map(|part| {
            let (a, b) = part.split_once(':').unwrap_or((part, part));
            let (a, b) = (parse_point(a, max), parse_point(b, max));
            (a.min(b), a.max(b))
        })
        .collect();
    ranges.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (lo, hi) in ranges {
        match out.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// Whether `n` is in a set from [`parse_set`].
fn in_set(set: &[(i64, i64)], n: i64) -> bool {
    set.get(set.partition_point(|r| r.1 < n)).is_some_and(|r| r.0 <= n)
}

fn parse_point(s: &str, max: i64) -> i64 {
    let s = s.trim();
    if s == "*" {
        max
    } else {
        s.parse().unwrap_or(0)
    }
}

/// IMAP LIST wildcard match: `*` matches anything, `%` matches within a level.
/// Done by stepping through the name once with the set of places in the
/// pattern reached so far: a pattern of many wildcards (clients send what
/// they like) takes neither a call inside a call for each character nor
/// time that doubles with every wildcard.
fn list_match(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    if p.len() > 1024 {
        return false;
    }
    // After a wildcard the place behind it is reached as well.
    let spread = |at: &mut [bool]| {
        for i in 0..p.len() {
            if at[i] && matches!(p[i], b'*' | b'%') {
                at[i + 1] = true;
            }
        }
    };
    let mut at = vec![false; p.len() + 1];
    at[0] = true;
    spread(&mut at);
    for &c in n {
        let mut next = vec![false; p.len() + 1];
        for i in 0..p.len() {
            if !at[i] {
                continue;
            }
            match p[i] {
                b'*' => next[i] = true,
                b'%' if c != b'/' => next[i] = true,
                x if x == c || x.eq_ignore_ascii_case(&c) => next[i + 1] = true,
                _ => {}
            }
        }
        spread(&mut next);
        at = next;
    }
    at[p.len()]
}

fn internal_date(ts: i64) -> String {
    use chrono::{Datelike, Timelike};
    let dt = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default();
    const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{:02}-{}-{:04} {:02}:{:02}:{:02} +0000",
        dt.day(),
        MON[(dt.month() as usize - 1).min(11)],
        dt.year(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn parse_imap_date(s: &str) -> Option<i64> {
    // dd-Mon-yyyy
    let s = s.trim_matches('"');
    let mut it = s.split('-');
    let d: u32 = it.next()?.parse().ok()?;
    let mon = it.next()?;
    let y: i32 = it.next()?.parse().ok()?;
    const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = MON.iter().position(|x| x.eq_ignore_ascii_case(mon))? as u32 + 1;
    let date = chrono::NaiveDate::from_ymd_opt(y, m, d)?.and_hms_opt(0, 0, 0)?;
    Some(date.and_utc().timestamp())
}

/// What a SEARCH asks for (RFC 3501, 6.4.4).
enum Key {
    All,
    Never,
    /// Any of these flags set, or none.
    Flag(i64, bool),
    Deleted(bool),
    Seq(Vec<(i64, i64)>),
    Uid(Vec<(i64, i64)>),
    From(String),
    To(String),
    Cc(String),
    Bcc(String),
    Subject(String),
    Text(String),
    Header(String, String),
    Larger(i64),
    Smaller(i64),
    /// Arrived at or after, and before.
    Arrived(i64, i64),
    Not(Box<Key>),
    Or(Box<Key>, Box<Key>),
    And(Vec<Key>),
}

struct SearchParser<'a> {
    toks: &'a [Tok],
    at: usize,
    keys: usize,
    max_seq: i64,
    max_uid: i64,
}

impl SearchParser<'_> {
    /// Everything asked for; `None` when it can't be understood.
    fn all(mut self) -> Option<Key> {
        if self.toks.first().is_some_and(|t| t.text().eq_ignore_ascii_case("CHARSET")) {
            self.at = 2;
        }
        let mut keys = Vec::new();
        while self.at < self.toks.len() {
            keys.push(self.key(0)?);
        }
        (!keys.is_empty()).then_some(Key::And(keys))
    }

    fn word(&mut self) -> Option<String> {
        let t = self.toks.get(self.at)?;
        self.at += 1;
        (!matches!(t, Tok::LParen | Tok::RParen)).then(|| t.text())
    }

    fn lower(&mut self) -> Option<String> {
        self.word().map(|w| w.to_lowercase())
    }

    fn day(&mut self) -> Option<i64> {
        self.word().and_then(|w| parse_imap_date(&w))
    }

    fn key(&mut self, depth: usize) -> Option<Key> {
        self.keys += 1;
        if self.keys > MAX_SEARCH_KEYS || depth > 20 {
            return None;
        }
        if matches!(self.toks.get(self.at)?, Tok::LParen) {
            self.at += 1;
            let mut keys = Vec::new();
            while !matches!(self.toks.get(self.at)?, Tok::RParen) {
                keys.push(self.key(depth + 1)?);
            }
            self.at += 1;
            return Some(Key::And(keys));
        }
        let word = self.word()?;
        const DAY: i64 = 86_400;
        Some(match word.to_ascii_uppercase().as_str() {
            "ALL" | "OLD" => Key::All,
            "SEEN" => Key::Flag(flags::READ, true),
            "UNSEEN" => Key::Flag(flags::READ, false),
            "FLAGGED" => Key::Flag(flags::FLAGGED, true),
            "UNFLAGGED" => Key::Flag(flags::FLAGGED, false),
            "ANSWERED" => Key::Flag(flags::ANSWERED, true),
            "UNANSWERED" => Key::Flag(flags::ANSWERED, false),
            "DRAFT" => Key::Flag(flags::DRAFT, true),
            "UNDRAFT" => Key::Flag(flags::DRAFT, false),
            "DELETED" => Key::Deleted(true),
            "UNDELETED" => Key::Deleted(false),
            "NEW" | "RECENT" => Key::Never,
            // There are no keywords.
            "KEYWORD" => {
                self.word()?;
                Key::Never
            }
            "UNKEYWORD" => {
                self.word()?;
                Key::All
            }
            "UID" => Key::Uid(parse_set(&self.word()?, self.max_uid)),
            "FROM" => Key::From(self.lower()?),
            "TO" => Key::To(self.lower()?),
            "CC" => Key::Cc(self.lower()?),
            "BCC" => Key::Bcc(self.lower()?),
            "SUBJECT" => Key::Subject(self.lower()?),
            "BODY" | "TEXT" => Key::Text(self.lower()?),
            "HEADER" => Key::Header(self.lower()?, self.lower()?),
            "LARGER" => Key::Larger(self.word()?.parse().ok()?),
            "SMALLER" => Key::Smaller(self.word()?.parse().ok()?),
            "SINCE" | "SENTSINCE" => Key::Arrived(self.day()?, i64::MAX),
            "BEFORE" | "SENTBEFORE" => Key::Arrived(i64::MIN, self.day()?),
            "ON" | "SENTON" => {
                let d = self.day()?;
                Key::Arrived(d, d + DAY)
            }
            "NOT" => Key::Not(Box::new(self.key(depth + 1)?)),
            "OR" => Key::Or(Box::new(self.key(depth + 1)?), Box::new(self.key(depth + 1)?)),
            set if set.starts_with(|c: char| c.is_ascii_digit() || c == '*') => Key::Seq(parse_set(set, self.max_seq)),
            _ => return None,
        })
    }
}

/// A message looked at by a SEARCH; what it takes from the store is read
/// once, however many keys look at it.
struct Candidate<'a> {
    store: &'a crate::store::Store,
    seq: i64,
    uid: i64,
    id: i64,
    bits: i64,
    deleted: bool,
    item: std::cell::OnceCell<Option<Item>>,
    raw: std::cell::OnceCell<Vec<u8>>,
    text: std::cell::OnceCell<String>,
    /// Why it couldn't be looked at.
    failed: std::cell::OnceCell<anyhow::Error>,
}

impl Candidate<'_> {
    fn looked_up<T>(&self, found: anyhow::Result<Option<T>>) -> Option<T> {
        found.unwrap_or_else(|e| {
            let _ = self.failed.set(e);
            None
        })
    }

    fn item(&self) -> Option<&Item> {
        self.item.get_or_init(|| self.looked_up(self.store.item(self.id))).as_ref()
    }

    fn raw(&self) -> &[u8] {
        self.raw.get_or_init(|| self.looked_up(self.store.mime(self.id)).unwrap_or_default())
    }

    fn matches(&self, key: &Key) -> bool {
        let person = |p: &crate::model::Person, s: &str| format!("{} {}", p.name, p.email).to_lowercase().contains(s);
        let people = |of: fn(&Item) -> &Vec<crate::model::Person>, s: &str| self.item().is_some_and(|i| of(i).iter().any(|p| person(p, s)));
        match key {
            Key::All => true,
            Key::Never => false,
            Key::Flag(bits, on) => (self.bits & bits != 0) == *on,
            Key::Deleted(on) => self.deleted == *on,
            Key::Seq(set) => in_set(set, self.seq),
            Key::Uid(set) => in_set(set, self.uid),
            Key::From(s) => self.item().is_some_and(|i| i.sender.as_ref().is_some_and(|p| person(p, s))),
            Key::To(s) => people(|i| &i.recipients.to, s),
            Key::Cc(s) => people(|i| &i.recipients.cc, s),
            Key::Bcc(s) => people(|i| &i.recipients.bcc, s),
            Key::Subject(s) => self.item().is_some_and(|i| i.subject.to_lowercase().contains(s)),
            Key::Text(s) => self.text.get_or_init(|| String::from_utf8_lossy(self.raw()).to_lowercase()).contains(s),
            Key::Header(name, s) => {
                let head = header_fields(self.raw(), std::slice::from_ref(name), false);
                String::from_utf8_lossy(&head).split_once(':').is_some_and(|(_, v)| v.to_lowercase().contains(s))
            }
            Key::Larger(n) => self.item().is_some_and(|i| i.size > *n),
            Key::Smaller(n) => self.item().is_some_and(|i| i.size < *n),
            Key::Arrived(from, to) => self.item().is_some_and(|i| (*from..*to).contains(&i.received)),
            Key::Not(k) => !self.matches(k),
            Key::Or(a, b) => self.matches(a) || self.matches(b),
            Key::And(all) => all.iter().all(|k| self.matches(k)),
        }
    }
}

#[derive(PartialEq)]
struct Section {
    part: String,
    partial: Option<(usize, usize)>,
}

#[derive(Default)]
struct FetchWant {
    uid: bool,
    flags: bool,
    internaldate: bool,
    size: bool,
    envelope: bool,
    bodystructure: bool,
    needs_body: bool,
    sets_seen: bool,
    sections: Vec<Section>,
    rfc822: Vec<String>,
}

/// Parse FETCH data items from the token stream (flattened, parentheses ignored).
fn fetch_items(toks: &[Tok]) -> FetchWant {
    let mut w = FetchWant::default();
    let flat: Vec<String> = toks.iter().filter(|t| !matches!(t, Tok::LParen | Tok::RParen)).map(|t| t.text()).collect();
    // Expand macros.
    let mut items: Vec<String> = Vec::new();
    for it in &flat {
        match it.to_ascii_uppercase().as_str() {
            "ALL" => items.extend(["FLAGS", "INTERNALDATE", "RFC822.SIZE", "ENVELOPE"].map(String::from)),
            "FAST" => items.extend(["FLAGS", "INTERNALDATE", "RFC822.SIZE"].map(String::from)),
            "FULL" => items.extend(["FLAGS", "INTERNALDATE", "RFC822.SIZE", "ENVELOPE", "BODY"].map(String::from)),
            _ => items.push(it.clone()),
        }
    }
    for it in items {
        let up = it.to_ascii_uppercase();
        if up == "UID" {
            w.uid = true;
        } else if up == "FLAGS" {
            w.flags = true;
        } else if up == "INTERNALDATE" {
            w.internaldate = true;
        } else if up == "RFC822.SIZE" {
            w.size = true;
        } else if up == "ENVELOPE" {
            w.envelope = true;
        } else if up == "BODYSTRUCTURE" || up == "BODY" {
            w.bodystructure = true;
            w.needs_body = true;
        } else if up == "RFC822" || up == "RFC822.HEADER" || up == "RFC822.TEXT" {
            let part = up.strip_prefix("RFC822.").unwrap_or_default().to_string();
            w.needs_body = true;
            w.sets_seen |= part != "HEADER";
            if !w.rfc822.contains(&part) {
                w.rfc822.push(part);
            }
        } else if up.starts_with("BODY.PEEK[") || up.starts_with("BODY[") {
            let peek = up.starts_with("BODY.PEEK[");
            if !peek {
                w.sets_seen = true;
            }
            // Recover original-case section between [ and ].
            let open = it.find('[').unwrap_or(0);
            let close = it.find(']').unwrap_or(it.len());
            let part = it.get(open + 1..close).unwrap_or("").to_string();
            let partial = it[close.min(it.len())..].strip_prefix(']').and_then(parse_partial);
            let section = Section { part, partial };
            // One too many is enough to see that there are.
            if w.sections.len() <= MAX_SECTIONS && !w.sections.contains(&section) {
                w.sections.push(section);
            }
            w.needs_body = true;
        }
    }
    w
}

fn parse_partial(s: &str) -> Option<(usize, usize)> {
    let s = s.strip_prefix('<')?.strip_suffix('>')?;
    let (a, b) = s.split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn apply_partial(data: Cow<'_, [u8]>, partial: Option<(usize, usize)>) -> Cow<'_, [u8]> {
    let Some((off, len)) = partial else { return data };
    let range = off.min(data.len())..off.saturating_add(len).min(data.len());
    match data {
        Cow::Borrowed(d) => Cow::Borrowed(&d[range]),
        Cow::Owned(d) => Cow::Owned(d[range].to_vec()),
    }
}

/// The bytes a `BODY[...]` section names.
fn section_data<'a>(raw: &'a [u8], part: &str) -> Cow<'a, [u8]> {
    let up = part.to_ascii_uppercase();
    let names = |fields: &str| -> Vec<String> { fields.trim().trim_start_matches('(').trim_end_matches(')').split_whitespace().map(|s| s.trim_matches('"').to_ascii_lowercase()).collect() };
    if up == "HEADER" {
        Cow::Borrowed(split_headers(raw).0)
    } else if up == "TEXT" {
        Cow::Borrowed(split_headers(raw).1)
    } else if let Some(fields) = up.strip_prefix("HEADER.FIELDS.NOT") {
        Cow::Owned(header_fields(raw, &names(fields), true))
    } else if let Some(fields) = up.strip_prefix("HEADER.FIELDS") {
        Cow::Owned(header_fields(raw, &names(fields), false))
    } else {
        Cow::Borrowed(raw)
    }
}

fn split_headers(raw: &[u8]) -> (&[u8], &[u8]) {
    // Find the blank line that ends the header block.
    let mut i = 0;
    while i + 1 < raw.len() {
        if raw[i] == b'\n' && (raw[i + 1] == b'\n' || (raw[i + 1] == b'\r' && i + 2 < raw.len() && raw[i + 2] == b'\n')) {
            let body_start = if raw[i + 1] == b'\r' { i + 3 } else { i + 2 };
            return (&raw[..body_start], &raw[body_start..]);
        }
        i += 1;
    }
    (raw, &[])
}

fn header_fields(raw: &[u8], names: &[String], exclude: bool) -> Vec<u8> {
    let head = split_headers(raw).0;
    let text = String::from_utf8_lossy(head);
    let mut out = String::new();
    let mut keep = false;
    for line in text.split_inclusive('\n') {
        let continuation = line.starts_with(' ') || line.starts_with('\t');
        if !continuation {
            let name = line.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
            let listed = names.iter().any(|n| n == &name);
            keep = if exclude { !listed } else { listed };
        }
        if keep && !line.trim().is_empty() {
            out.push_str(line);
        }
    }
    out.push_str("\r\n");
    out.into_bytes()
}

/// IMAP ENVELOPE from a stored item: date, subject, from, sender, reply-to, to,
/// cc, bcc, in-reply-to, message-id.
fn envelope(item: &Item) -> String {
    let nstr = |s: &str| if s.is_empty() { "NIL".to_string() } else { format!("\"{}\"", imap_escape(s)) };
    let addr = |p: &crate::model::Person| {
        let (user, host) = p.email.split_once('@').unwrap_or((p.email.as_str(), ""));
        format!("({} NIL {} {})", nstr(&p.name), nstr(user), nstr(host))
    };
    let addr_list = |ps: &[crate::model::Person]| {
        if ps.is_empty() {
            "NIL".to_string()
        } else {
            format!("({})", ps.iter().map(addr).collect::<Vec<_>>().join(""))
        }
    };
    let from = item.sender.as_slice();
    format!(
        "({} {} {} {} {} {} {} NIL {} {})",
        nstr(&internal_date(item.received)),
        nstr(&item.subject),
        addr_list(from),
        addr_list(from),
        addr_list(from),
        addr_list(&item.recipients.to),
        addr_list(&item.recipients.cc),
        nstr(item.in_reply_to.as_deref().unwrap_or("")),
        nstr(item.message_id.as_deref().unwrap_or("")),
    )
}

/// Text for a quoted string. A quoted string can't hold a line break, and
/// one sent as it is would end the answer there and pass the rest off as
/// answers of the server: subjects and names are the sender's, and folder
/// names in a shared mailbox someone else's.
fn imap_escape(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().replace('\\', "\\\\").replace('"', "\\\"")
}

/// A simplified but valid single-part BODYSTRUCTURE. Clients fetch BODY[] for
/// the full message; attachment part structure is not broken out.
fn bodystructure(raw: &[u8]) -> String {
    let body = split_headers(raw).1;
    let lines = body.iter().filter(|&&b| b == b'\n').count();
    format!("(\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"8bit\" {} {})", body.len(), lines)
}
