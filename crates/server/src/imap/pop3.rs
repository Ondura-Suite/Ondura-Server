//! POP3 server over the shared store, serving the inbox. Reuses the IMAP
//! connection types for TLS and line handling.

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use super::{Conn, MAX_CONNECTIONS_PER_ACCOUNT, Stream, TOO_MANY};
use crate::app::Shared;
use crate::auth;
use crate::netlimit::{self, Hold, Pool};

/// Run a POP3 listener. `implicit_tls` is true for port 995 (POP3S).
pub async fn serve(app: Shared, addr: SocketAddr, implicit_tls: bool) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await.map_err(|e| anyhow::anyhow!("bind POP3 {addr}: {e}"))?;
    info!(%addr, tls = implicit_tls, "POP3 listening");
    let pool = Pool::connections(512, 32);
    loop {
        let (tcp, peer) = netlimit::accept(&listener, "POP3").await;
        let Some(hold) = pool.admit(peer.ip()) else {
            debug!(%peer, "POP3 connection refused: limit reached");
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = hold.unless_ended(app.rooms.mail_turns.run(Some(&hold), session(app.clone(), tcp, implicit_tls, peer.ip(), &hold))).await {
                debug!(%peer, "POP3 session ended: {e}");
            }
        });
    }
}

/// The inbox as it was at the sign-in: the message numbered `n` is
/// `list[n - 1]`, with its size.
#[derive(Default)]
struct Inbox {
    folder: i64,
    list: Vec<(i64, i64)>,
    /// The numbers marked for deletion.
    deleted: HashSet<usize>,
}

/// The answer when the database can't be asked. Told that the inbox is empty,
/// a mail program would forget which messages it has, and fetch them all
/// again the next time.
const LATER: &[u8] = b"-ERR [SYS/TEMP] Try again later\r\n";

impl Inbox {
    fn open(app: &Shared, user_id: i64) -> anyhow::Result<Inbox> {
        let Some(inbox) = app.store.folder_by_role(user_id, "inbox")? else { return Ok(Inbox::default()) };
        let items = app.store.mailbox_items(inbox.id)?;
        Ok(Inbox { folder: inbox.id, list: items.iter().map(|i| (i.id, i.size.max(0))).collect(), deleted: HashSet::new() })
    }

    /// The numbers with their messages, but for the deleted ones.
    fn messages(&self) -> impl Iterator<Item = (usize, i64, i64)> + '_ {
        self.list.iter().enumerate().map(|(i, (id, size))| (i + 1, *id, *size)).filter(|(n, ..)| !self.deleted.contains(n))
    }

    /// The message with this number, given as text.
    fn message(&self, n: &str) -> Option<(usize, i64, i64)> {
        let n = n.parse::<usize>().ok().filter(|n| !self.deleted.contains(n))?;
        self.list.get(n.checked_sub(1)?).map(|(id, size)| (n, *id, *size))
    }

    /// Whether the message is still there (others may have moved it since).
    fn has(&self, app: &Shared, id: i64) -> anyhow::Result<bool> {
        Ok(app.store.item(id)?.is_some_and(|i| i.folder_id == self.folder))
    }

    /// The text of the message with this number.
    fn text(&self, app: &Shared, n: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match self.message(n) {
            Some((_, id, _)) if self.has(app, id)? => app.store.mime(id),
            _ => Ok(None),
        }
    }
}

/// One connection; `hold` counts it (see [`Pool`]).
async fn session(app: Shared, tcp: TcpStream, implicit_tls: bool, ip: std::net::IpAddr, hold: &Arc<Hold>) -> io::Result<()> {
    let mut conn = Conn::new(Stream::Plain(tcp));
    if implicit_tls {
        let Some(tls) = app.imap_tls() else { return Ok(()) };
        conn.start_tls(TlsAcceptor::from(tls)).await?;
    }
    conn.write(b"+OK Ondura POP3 ready\r\n").await?;

    let mut pending_login: Option<String> = None;
    let mut user: Option<crate::store::User> = None;
    // What the sign-in rests on, and when that was last looked at.
    let mut standing: Option<(auth::Standing, std::time::Instant)> = None;
    let mut inbox = Inbox::default();

    loop {
        // Ten minutes of silence end a signed-in session (RFC 1939), one a
        // connection that hasn't signed in.
        conn.idle = Duration::from_secs(if user.is_some() { 600 } else { 60 });
        if user.is_some() {
            conn.until = None;
        }
        let Some(line) = conn.read_line().await? else { return Ok(()) };
        let mut it = line.trim_end().splitn(2, ' ');
        let cmd = it.next().unwrap_or("").to_ascii_uppercase();
        let arg = it.next().unwrap_or("").trim().to_string();

        // The password changed, the account turned off …: the connection ends,
        // and what it marked for deletion stays.
        if let Some((s, checked)) = &mut standing
            && checked.elapsed() >= auth::Standing::RECHECK
        {
            match s.mailbox_user(&app.store) {
                Ok(Some(_)) => *checked = std::time::Instant::now(),
                Ok(None) => {
                    conn.write(b"-ERR [AUTH] signed out, please sign in again\r\n").await?;
                    return Ok(());
                }
                // Asked again with the next command.
                Err(e) => warn!("POP3: sign-in not looked at again: {e:#}"),
            }
        }

        match cmd.as_str() {
            // The last two: what is in brackets says why, and that a sign-in
            // that failed for another reason than the password is told so.
            "CAPA" => conn.write(b"+OK\r\nUSER\r\nUIDL\r\nTOP\r\nSTLS\r\nRESP-CODES\r\nAUTH-RESP-CODE\r\n.\r\n").await?,
            "STLS" => {
                if conn.is_tls() {
                    conn.write(b"-ERR already using TLS\r\n").await?;
                } else if let Some(tls) = app.imap_tls() {
                    conn.write(b"+OK begin TLS\r\n").await?;
                    conn.start_tls(TlsAcceptor::from(tls)).await?;
                } else {
                    conn.write(b"-ERR TLS unavailable\r\n").await?;
                }
            }
            // One sign-in per connection (RFC 1939).
            "USER" | "PASS" if user.is_some() => conn.write(b"-ERR already signed in\r\n").await?,
            "USER" => {
                if !conn.is_tls() && app.imap_tls().is_some() {
                    conn.write(b"-ERR [AUTH] STLS required first\r\n").await?;
                } else {
                    pending_login = Some(arg);
                    conn.write(b"+OK\r\n").await?;
                }
            }
            "PASS" => {
                let Some(login) = pending_login.take() else {
                    conn.write(b"-ERR USER first\r\n").await?;
                    continue;
                };
                let store = app.store.clone();
                let (l, p) = (login.clone(), arg.clone());
                let res = tokio::task::spawn_blocking(move || auth::login_connection(&store, &l, &p, Some(ip))).await;
                if let Ok(Err(e)) = &res {
                    crate::audit::mail_sign_in_failed(&app, "POP3", &login, e, ip);
                }
                match res {
                    Ok(Ok((u, _))) if u.mailbox && !hold.signed_in(u.id, MAX_CONNECTIONS_PER_ACCOUNT) => conn.write(format!("-ERR [SYS/TEMP] {TOO_MANY}\r\n").as_bytes()).await?,
                    // A valid account with no mailbox cannot use POP3.
                    Ok(Ok((u, s))) if u.mailbox => match Inbox::open(&app, u.id) {
                        Ok(found) => {
                            inbox = found;
                            user = Some(u);
                            standing = Some((s, std::time::Instant::now()));
                            conn.write(b"+OK mailbox ready\r\n").await?;
                        }
                        Err(e) => {
                            warn!(user = %u.email, "POP3: inbox not read: {e:#}");
                            conn.write(LATER).await?;
                            return Ok(());
                        }
                    },
                    // Temporary (RFC 3206), so the app doesn't ask for the password again.
                    Ok(Err(e)) if e.later().is_some() => conn.write(format!("-ERR [SYS/TEMP] {}\r\n", e.later().unwrap_or_default()).as_bytes()).await?,
                    _ => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        conn.write(b"-ERR [AUTH] authentication failed\r\n").await?;
                    }
                }
            }
            "QUIT" => {
                // UPDATE state: apply deletions, then close.
                let done = user.as_ref().map_or(Ok(()), |u| apply_deletions(&app, &inbox, u.id));
                if let Err(e) = &done {
                    warn!("POP3: messages not deleted: {e:#}");
                }
                conn.write(if done.is_ok() { b"+OK Ondura POP3 signing off\r\n" } else { b"-ERR [SYS/TEMP] some deleted messages not removed\r\n" }).await?;
                return Ok(());
            }
            _ if user.is_none() => conn.write(b"-ERR authenticate first\r\n").await?,
            "STAT" => {
                let (n, total) = inbox.messages().fold((0usize, 0i64), |(n, t), (_, _, s)| (n + 1, t + s));
                conn.write(format!("+OK {n} {total}\r\n").as_bytes()).await?;
            }
            "LIST" | "UIDL" => {
                let line = |(n, id, size): (usize, i64, i64)| format!("{n} {}\r\n", if cmd == "UIDL" { id } else { size });
                let out = if arg.is_empty() {
                    format!("+OK\r\n{}.\r\n", inbox.messages().map(line).collect::<String>())
                } else {
                    inbox.message(&arg).map_or_else(|| "-ERR no such message\r\n".into(), |m| format!("+OK {}", line(m)))
                };
                conn.write(out.as_bytes()).await?;
            }
            "RETR" | "TOP" => {
                let mut parts = arg.split_whitespace();
                let number = parts.next().unwrap_or_default();
                let lines = parts.next().and_then(|v| v.parse::<usize>().ok()).filter(|_| cmd == "TOP");
                match inbox.text(&app, number) {
                    Ok(Some(raw)) if cmd == "RETR" || lines.is_some() => {
                        let head = if lines.is_some() { "+OK\r\n".into() } else { format!("+OK {} octets\r\n", raw.len()) };
                        conn.write(head.as_bytes()).await?;
                        write_message(&mut conn, &raw, lines).await?;
                    }
                    Ok(_) => conn.write(b"-ERR no such message\r\n").await?,
                    Err(e) => {
                        warn!("POP3 {cmd}: {e:#}");
                        conn.write(LATER).await?;
                    }
                }
            }
            "DELE" => match inbox.message(&arg) {
                Some((n, ..)) => {
                    inbox.deleted.insert(n);
                    conn.write(format!("+OK message {n} deleted\r\n").as_bytes()).await?;
                }
                None => conn.write(b"-ERR no such message\r\n").await?,
            },
            "RSET" => {
                inbox.deleted.clear();
                conn.write(b"+OK\r\n").await?;
            }
            "NOOP" => conn.write(b"+OK\r\n").await?,
            _ => conn.write(b"-ERR unknown command\r\n").await?,
        }
    }
}

/// Write a message body (optionally only its headers plus `top_lines` body
/// lines), CRLF-normalized and dot-stuffed, terminated by the `.` line.
async fn write_message(conn: &mut Conn, raw: &[u8], top_lines: Option<usize>) -> io::Result<()> {
    // Bytes, not text: a message is whatever its sender sent.
    let mut out: Vec<u8> = Vec::new();
    let mut body: Option<usize> = None;
    // What follows the last line end isn't a line of its own.
    for line in raw.strip_suffix(b"\n").unwrap_or(raw).split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        body = match body {
            Some(n) if top_lines.is_some_and(|most| n >= most) => break,
            Some(n) => Some(n + 1),
            None => line.is_empty().then_some(0),
        };
        // Dot-stuffing: a line starting with '.' gets an extra '.'.
        if line.starts_with(b".") {
            out.push(b'.');
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
        if out.len() > 64 * 1024 {
            conn.write_part(&out).await?;
            out.clear();
        }
    }
    out.extend_from_slice(b".\r\n");
    conn.write(&out).await
}

/// Move deleted messages to Deleted Items (or remove them if already there).
fn apply_deletions(app: &Shared, inbox: &Inbox, user_id: i64) -> anyhow::Result<()> {
    if inbox.deleted.is_empty() {
        return Ok(());
    }
    let trash = app.store.folder_by_role(user_id, "deleteditems")?.filter(|t| t.id != inbox.folder);
    for (_, (id, _)) in inbox.list.iter().enumerate().filter(|(i, _)| inbox.deleted.contains(&(i + 1))) {
        if inbox.has(app, *id)? {
            match &trash {
                Some(t) => app.store.move_item(*id, t.id, "pop3")?,
                None => app.store.delete_item(*id, "pop3")?,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::store::{NewMail, now};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn line(c: &mut TcpStream) -> String {
        let mut tmp = [0u8; 4096];
        let n = c.read(&mut tmp).await.unwrap();
        String::from_utf8_lossy(&tmp[..n]).into_owned()
    }
    async fn multiline(c: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = c.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if String::from_utf8_lossy(&buf).contains("\r\n.\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn an_account_turned_off_ends_the_connection() {
        let (app, user) = App::test();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: b"Subject: Hi\r\n\r\nText", flags: 0, received: now(), writer: "smtp" }).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app2 = app.clone();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = super::session(app2, tcp, false, "127.0.0.1".parse().unwrap(), &netlimit::tests::connection()).await;
        });
        let mut c = TcpStream::connect(addr).await.unwrap();
        assert!(line(&mut c).await.starts_with("+OK"));
        c.write_all(b"USER niklas@example.com\r\n").await.unwrap();
        assert!(line(&mut c).await.starts_with("+OK"));
        c.write_all(b"PASS secret\r\n").await.unwrap();
        assert!(line(&mut c).await.starts_with("+OK"));
        c.write_all(b"DELE 1\r\n").await.unwrap();
        assert!(line(&mut c).await.starts_with("+OK"));
        app.store.update_user(user.id, None, None, None, Some(false)).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        // Not even the deletions go through any more.
        c.write_all(b"QUIT\r\n").await.unwrap();
        assert!(line(&mut c).await.starts_with("-ERR [AUTH]"));
        assert_eq!(app.store.mailbox_items(inbox.id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_message_arrives_byte_for_byte() {
        let (app, user) = App::test();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        // Latin-1, not UTF-8; and long enough for several pieces.
        let mut mail = b"Subject: Gr\xfc\xdfe\r\n\r\n.M\xfcller \x80\xff\r\n".to_vec();
        (0..5000).for_each(|n| mail.extend_from_slice(format!("..Zeile {n} mit etwas Text darin\r\n").as_bytes()));
        let add = |mime: &[u8]| app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime, flags: 0, received: now(), writer: "smtp" }).unwrap();
        add(&mail);
        let second = add(b"Subject: b\r\n\r\nx");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut c = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let app2 = app.clone();
        tokio::spawn(async move { super::session(app2, tcp, false, "127.0.0.1".parse().unwrap(), &netlimit::tests::connection()).await });
        assert!(line(&mut c).await.starts_with("+OK"));
        for l in ["USER niklas@example.com", "PASS secret"] {
            c.write_all(format!("{l}\r\n").as_bytes()).await.unwrap();
            assert!(line(&mut c).await.starts_with("+OK"));
        }
        c.write_all(b"RETR 1\r\n").await.unwrap();
        let mut got = Vec::new();
        while !got.ends_with(b"\r\n.\r\n") {
            assert!(c.read_buf(&mut got).await.unwrap() > 0);
        }
        let start = got.windows(2).position(|w| w == b"\r\n").unwrap() + 2;
        let text: Vec<u8> = got[start..got.len() - 3].split_inclusive(|b| *b == b'\n').flat_map(|l| l.strip_prefix(b".").unwrap_or(l)).copied().collect();
        assert!(text == mail, "{} {}", text.len(), mail.len());
        // Moved away by another program: neither read nor deleted from here.
        let archive = app.store.folder_by_role(user.id, "archive").unwrap().unwrap();
        app.store.move_item(second, archive.id, "other").unwrap();
        for (l, answer) in [("RETR 2", "-ERR"), ("DELE 2", "+OK"), ("DELE 1", "+OK"), ("QUIT", "+OK")] {
            c.write_all(format!("{l}\r\n").as_bytes()).await.unwrap();
            let got = line(&mut c).await;
            assert!(got.starts_with(answer), "{l}: {got}");
        }
        while c.read(&mut [0u8; 64]).await.unwrap_or(0) > 0 {}
        assert!(app.store.item(second).unwrap().is_some_and(|i| i.folder_id == archive.id));
        assert!(app.store.mailbox_items(inbox.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn pop3_retrieve_and_delete() {
        let (app, user) = App::test();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        for n in 0..2 {
            let raw = format!("From: a@b.com\r\nSubject: Post {n}\r\n\r\nBody line {n}.\r\n.hidden dot line");
            app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now() + n, writer: "smtp" }).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app2 = app.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let a = app2.clone();
                tokio::spawn(async move {
                    let _ = session(a, tcp, false, "127.0.0.1".parse().unwrap(), &netlimit::tests::connection()).await;
                });
            }
        });

        let mut c = TcpStream::connect(addr).await.unwrap();
        assert!(line(&mut c).await.contains("+OK"));
        c.write_all(b"USER niklas@example.com\r\n").await.unwrap();
        assert!(line(&mut c).await.contains("+OK"));
        c.write_all(b"PASS secret\r\n").await.unwrap();
        assert!(line(&mut c).await.contains("+OK"));
        c.write_all(b"STAT\r\n").await.unwrap();
        assert!(line(&mut c).await.contains("+OK 2"));
        c.write_all(b"RETR 1\r\n").await.unwrap();
        let body = multiline(&mut c).await;
        assert!(body.contains("Body line 0"), "{body}");
        assert!(body.contains("..hidden dot line"), "dot-stuffing: {body}");
        c.write_all(b"DELE 1\r\n").await.unwrap();
        assert!(line(&mut c).await.contains("+OK"));
        c.write_all(b"QUIT\r\n").await.unwrap();
        assert!(line(&mut c).await.contains("+OK"));

        // The inbox now has one message (the other moved to Deleted Items).
        assert_eq!(app.store.mailbox_items(inbox.id).unwrap().len(), 1);
    }

    /// While the database can't answer: neither a wrong password nor a
    /// message without content, and what wasn't deleted isn't told so.
    #[tokio::test]
    async fn a_moment_without_the_database() {
        let (app, user) = App::test();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: b"Subject: Hi\r\n\r\nText", flags: 0, received: now(), writer: "smtp" }).unwrap();
        let talks = [
            // The inbox can't be read: the connection ends.
            vec![("", "USER niklas@example.com", "+OK"), ("items", "PASS secret", "-ERR [SYS/TEMP]")],
            vec![
                ("", "USER niklas@example.com", "+OK"),
                ("users", "PASS secret", "-ERR [SYS/TEMP]"),
                ("", "USER niklas@example.com", "+OK"),
                ("", "PASS wrong", "-ERR [AUTH]"),
                ("", "USER niklas@example.com", "+OK"),
                ("", "PASS secret", "+OK"),
                ("items", "RETR 1", "-ERR [SYS/TEMP]"),
                ("", "TOP 1 0", "+OK"),
                ("", "DELE 1", "+OK"),
                ("items", "QUIT", "-ERR [SYS/TEMP]"),
            ],
        ];
        for talk in talks {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut c = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (tcp, _) = listener.accept().await.unwrap();
            let app2 = app.clone();
            tokio::spawn(async move { super::session(app2, tcp, false, "127.0.0.1".parse().unwrap(), &netlimit::tests::connection()).await });
            assert!(line(&mut c).await.starts_with("+OK"));
            for (table, say, answer) in talk {
                let away = (!table.is_empty()).then(|| app.store.take_away(table));
                c.write_all(format!("{say}\r\n").as_bytes()).await.unwrap();
                let got = if say.starts_with("TOP") { multiline(&mut c).await } else { line(&mut c).await };
                drop(away);
                assert!(got.starts_with(answer), "{say}: {got}");
            }
            assert_eq!(app.store.mailbox_items(inbox.id).unwrap().len(), 1);
        }
    }
}
