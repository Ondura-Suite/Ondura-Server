//! Line-oriented SMTP connection that can switch to TLS (STARTTLS).

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::netlimit::{Hold, Pace};

pub enum Stream {
    Plain(TcpStream),
    ServerTls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    ClientTls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    /// Placeholder while switching to TLS.
    Gone,
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::ServerTls(s) => Pin::new(s).poll_read(cx, buf),
            Stream::ClientTls(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Gone => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::ServerTls(s) => Pin::new(s).poll_write(cx, buf),
            Stream::ClientTls(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Gone => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::ServerTls(s) => Pin::new(s).poll_flush(cx),
            Stream::ClientTls(s) => Pin::new(s).poll_flush(cx),
            Stream::Gone => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::ServerTls(s) => Pin::new(s).poll_shutdown(cx),
            Stream::ClientTls(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Gone => Poll::Ready(Ok(())),
        }
    }
}

/// Lines a server may answer a command with.
const MAX_REPLY_LINES: usize = 200;
/// Longer lines of a message are broken here.
const MAX_DATA_LINE: usize = 1_000_000;

pub struct Conn {
    pub stream: Stream,
    buf: Vec<u8>,
    /// How long the other side may take for a line, a whole reply or the
    /// next piece of a message.
    pub timeout: Duration,
}

pub enum DataError {
    TooLarge,
    /// Too much is being received at once.
    NoRoom,
    Io(io::Error),
}

/// A message being received. Its memory is counted before it is taken.
struct Incoming<'a> {
    data: Vec<u8>,
    max: usize,
    room: &'a Hold,
    refused: Option<DataError>,
}

impl Incoming<'_> {
    fn add(&mut self, piece: &[u8]) {
        let len = self.data.len() + piece.len();
        if self.refused.is_some() {
            return;
        }
        if len > self.max {
            return self.refuse(DataError::TooLarge);
        }
        if len > self.data.capacity() {
            let size = (2 * len).clamp(64 * 1024, self.max.max(64 * 1024));
            if !self.room.set(size) {
                return self.refuse(DataError::NoRoom);
            }
            self.data.reserve_exact(size - self.data.len());
        }
        self.data.extend_from_slice(piece);
    }

    /// The rest is read, but not kept.
    fn refuse(&mut self, why: DataError) {
        self.data = Vec::new();
        self.room.set(0);
        self.refused = Some(why);
    }
}

impl Conn {
    pub fn new(stream: Stream) -> Conn {
        Conn { stream, buf: Vec::with_capacity(4096), timeout: Duration::from_secs(300) }
    }

    pub fn is_tls(&self) -> bool {
        matches!(self.stream, Stream::ServerTls(_) | Stream::ClientTls(_))
    }

    async fn fill(&mut self, by: Instant) -> io::Result<usize> {
        let mut chunk = [0u8; 8192];
        let n = tokio::time::timeout_at(by, self.stream.read(&mut chunk)).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timeout"))??;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n)
    }

    /// Next line without CRLF. `None` at EOF.
    pub async fn read_line(&mut self, max: usize) -> io::Result<Option<String>> {
        self.read_line_by(max, Instant::now() + self.timeout).await
    }

    /// Next line, which has to be complete by then: a byte now and then
    /// doesn't keep the connection open.
    pub async fn read_line_by(&mut self, max: usize, by: Instant) -> io::Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                return Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()));
            }
            if self.buf.len() > max {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
            if self.fill(by).await? == 0 {
                return Ok(None);
            }
        }
    }

    /// Message data up to the terminating "." line, dot-unstuffed; `room`
    /// counts the memory it takes.
    ///
    /// With `strict` (mail from other servers) the data ends at
    /// `<CRLF>.<CRLF>` only. A lone dot between bare line feeds is text
    /// there: a sending server that passes such a line through unchanged
    /// would otherwise let its user end the message early and add a second
    /// one with any sender behind it (SMTP smuggling). Signed-in programs
    /// may end their lines with a bare line feed, as some do.
    pub async fn read_data(&mut self, max: usize, strict: bool, room: &Hold) -> Result<Vec<u8>, DataError> {
        let mut msg = Incoming { data: Vec::new(), max, room, refused: None };
        let mut pace = Pace::start();
        let mut after_crlf = true;
        // How much of the line being received has been taken already.
        let mut taken = 0;
        // Up to here `buf` holds no line end.
        let mut seen = 0;
        loop {
            let mut at = 0;
            while let Some(n) = self.buf[seen..].iter().position(|b| *b == b'\n') {
                let line = &self.buf[at..seen + n];
                seen += n + 1;
                at = seen;
                let (line, crlf) = line.strip_suffix(b"\r").map_or((line, false), |l| (l, true));
                let dot = taken == 0 && line == b".";
                if dot && (!strict || (crlf && after_crlf)) {
                    self.buf.drain(..at);
                    return match msg.refused {
                        Some(why) => Err(why),
                        None => Ok(msg.data),
                    };
                }
                after_crlf = crlf;
                // A dot that didn't end the data stays as the line it is.
                msg.add(if dot || taken > 0 { line } else { line.strip_prefix(b".").unwrap_or(line) });
                msg.add(b"\r\n");
                taken = 0;
            }
            self.buf.drain(..at);
            // Of a long line what there is, but for the end of it: that may
            // be the first half of its line end.
            if self.buf.len() > 4096 {
                let piece = &self.buf[..self.buf.len() - 1];
                msg.add(if taken > 0 { piece } else { piece.strip_prefix(b".").unwrap_or(piece) });
                taken += piece.len();
                if taken >= MAX_DATA_LINE {
                    msg.add(b"\r\n");
                    taken = 1;
                }
                self.buf.drain(..self.buf.len() - 1);
            }
            seen = self.buf.len();
            match self.fill(Instant::now() + self.timeout).await {
                Ok(0) => return Err(DataError::Io(io::ErrorKind::UnexpectedEof.into())),
                Ok(n) => pace.keeps_up(n).map_err(DataError::Io)?,
                Err(e) => return Err(DataError::Io(e)),
            }
        }
    }

    pub async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        tokio::time::timeout(self.timeout, async {
            self.stream.write_all(data).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timeout"))?
    }

    pub async fn reply(&mut self, text: &str) -> io::Result<()> {
        let mut s = text.replace('\n', "\r\n");
        s.push_str("\r\n");
        self.write(s.as_bytes()).await
    }

    /// Bytes received after a STARTTLS command must be discarded (RFC 3207).
    pub fn has_buffered(&self) -> bool {
        !self.buf.is_empty()
    }

    pub async fn accept_tls(&mut self, acceptor: TlsAcceptor) -> io::Result<()> {
        let Stream::Plain(tcp) = std::mem::replace(&mut self.stream, Stream::Gone) else {
            return Err(io::Error::other("already TLS"));
        };
        self.buf.clear();
        let tls = tokio::time::timeout(Duration::from_secs(30), acceptor.accept(tcp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timeout"))??;
        self.stream = Stream::ServerTls(Box::new(tls));
        Ok(())
    }

    pub async fn connect_tls(&mut self, cfg: Arc<rustls::ClientConfig>, host: &str) -> io::Result<()> {
        let Stream::Plain(tcp) = std::mem::replace(&mut self.stream, Stream::Gone) else {
            return Err(io::Error::other("already TLS"));
        };
        self.buf.clear();
        let name = rustls::pki_types::ServerName::try_from(host.trim_end_matches('.').to_string()).map_err(io::Error::other)?;
        let tls = tokio::time::timeout(Duration::from_secs(30), TlsConnector::from(cfg).connect(name, tcp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timeout"))??;
        self.stream = Stream::ClientTls(Box::new(tls));
        Ok(())
    }

    /// Read a (possibly multi-line) SMTP reply: (code, lines).
    pub async fn read_reply(&mut self) -> io::Result<(u16, Vec<String>)> {
        let by = Instant::now() + self.timeout;
        let mut lines = Vec::new();
        loop {
            let line = self.read_line_by(8192, by).await?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
            let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{what}: {line}"));
            let code: u16 = line.get(..3).and_then(|c| c.parse().ok()).ok_or_else(|| bad("bad reply"))?;
            if lines.len() >= MAX_REPLY_LINES {
                return Err(bad("the reply doesn't end"));
            }
            let more = line.as_bytes().get(3) == Some(&b'-');
            lines.push(line.get(4..).unwrap_or("").to_string());
            if !more {
                return Ok((code, lines));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netlimit::tests::memory;

    /// Both ends of a connection.
    async fn pair() -> (Conn, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let there = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        there.set_nodelay(true).unwrap();
        (Conn::new(Stream::Plain(listener.accept().await.unwrap().0)), there)
    }

    fn room() -> Arc<Hold> {
        memory(1 << 30, 1 << 30).begin("203.0.113.1".parse().unwrap(), true, None)
    }

    /// What is received of `sent`, and what follows it.
    async fn received(sent: &[&[u8]], max: usize, strict: bool, room: &Hold) -> (Result<Vec<u8>, DataError>, String) {
        let (mut conn, mut there) = pair().await;
        let sent: Vec<Vec<u8>> = sent.iter().map(|p| p.to_vec()).collect();
        let sending = tokio::spawn(async move {
            for piece in sent {
                there.write_all(&piece).await.unwrap();
                tokio::task::yield_now().await;
            }
            there.write_all(b"\r\nQUIT\r\n").await.unwrap();
        });
        let got = conn.read_data(max, strict, room).await;
        sending.await.unwrap();
        let mut rest = String::new();
        while let Ok(Some(line)) = conn.read_line(100_000).await {
            rest.push_str(&line);
            if line == "QUIT" {
                break;
            }
            rest.push('|');
        }
        (got, rest)
    }

    #[tokio::test]
    async fn a_message_ends_at_its_dot() {
        let room = room();
        for (sent, strict, text, rest) in [
            ("a\r\n..b\r\n.c\r\n.\r\n", true, "a\r\n.b\r\nc\r\n", "|QUIT"),
            (".\r\n", true, "", "|QUIT"),
            ("\r\n\r\n.\r\n", true, "\r\n\r\n", "|QUIT"),
            // Between bare line feeds a dot is text from another server …
            ("a\n.\nMAIL\r\n.\r\n", true, "a\r\n.\r\nMAIL\r\n", "|QUIT"),
            ("a\r\n.\nMAIL\r\n.\r\n", true, "a\r\n.\r\nMAIL\r\n", "|QUIT"),
            ("a\n.\r\nMAIL\r\n.\r\n", true, "a\r\n.\r\nMAIL\r\n", "|QUIT"),
            // … and the end from a program.
            ("a\n.\nMAIL\r\n.", false, "a\r\n", "MAIL|.|QUIT"),
            ("a\r\r\n.\r\n", true, "a\r\r\n", "|QUIT"),
        ] {
            // However it is cut on its way.
            for cut in 0..=sent.len() {
                let (a, b) = sent.as_bytes().split_at(cut);
                let (got, after) = received(&[a, b], 1000, strict, &room).await;
                assert_eq!((String::from_utf8(got.ok().unwrap()).unwrap().as_str(), after.as_str()), (text, rest), "{sent:?} cut at {cut}");
            }
        }
    }

    #[tokio::test]
    async fn long_lines_arrive_in_pieces() {
        let room = room();
        for len in [4094, 4095, 4096, 4097, 8191, 8192, 8193, 100_000] {
            let line = format!(".{}", "x".repeat(len));
            let sent = format!("a\r\n.{line}\r\nb\r\n.\r\n");
            let (got, rest) = received(&[sent.as_bytes()], 1 << 20, true, &room).await;
            assert_eq!((got.ok().unwrap(), rest.as_str()), (format!("a\r\n{line}\r\nb\r\n").into_bytes(), "|QUIT"), "{len}");
        }
        // Without an end it is broken; a dot there ends nothing.
        let endless = [&b"x".repeat(MAX_DATA_LINE - 1)[..], &b".".repeat(MAX_DATA_LINE)[..], b"\r\n.\r\n"].concat();
        let (got, _) = received(&[&endless], 1 << 24, true, &room).await;
        let got = got.ok().unwrap();
        let dots = got.iter().filter(|b| **b == b'.').count();
        assert_eq!((dots, got.split(|b| *b == b'\n').all(|l| l.len() <= MAX_DATA_LINE + 10_000)), (MAX_DATA_LINE, true));
    }

    #[tokio::test]
    async fn what_is_too_large_is_read_to_its_end() {
        let ip = "203.0.113.1".parse().unwrap();
        let text = [&b"x".repeat(200_000)[..], b"\r\n.\r\n"].concat();
        let room = room();
        let (got, rest) = received(&[&text], 100_000, true, &room).await;
        assert!(matches!(got, Err(DataError::TooLarge)) && rest == "|QUIT");
        // Too much at once: the same, and nothing is kept.
        let pool = memory(1 << 20, 100_000);
        let little = pool.begin(ip, true, None);
        let (got, rest) = received(&[&text], 1 << 20, true, &little).await;
        assert!(matches!(got, Err(DataError::NoRoom)) && rest == "|QUIT" && pool.used() == 0);
        // Counted as long as it is there.
        let pool = memory(1 << 20, 1 << 20);
        let enough = pool.begin(ip, true, None);
        assert!(received(&[&text], 1 << 20, true, &enough).await.0.is_ok_and(|m| pool.used() >= m.len()));
        drop(enough);
        assert_eq!(pool.used(), 0);
    }
}
