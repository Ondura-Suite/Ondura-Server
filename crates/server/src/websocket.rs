//! What the WebSockets have in common: whose they are, and that they end
//! when nobody is there any more.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::app::Shared;
use crate::http::{Line, MAX_CONNECTIONS_PER_ACCOUNT, Peer, one_client};
use crate::netlimit::{Hold, Pool};

/// How often the client is asked whether it is still there: a computer that
/// went away without a word is noticed only when something is sent to it.
const PING: Duration = Duration::from_secs(60);

/// What a WebSocket holds: its connection, which nothing else uses from now
/// on, and memory for what is on its way to the client.
pub struct Held {
    line: Arc<Hold>,
    room: Arc<Hold>,
    /// See [`Held::count`].
    more: Vec<Arc<Hold>>,
}

impl Held {
    /// For the signed-in `account` or a guest, coming from `ip` through
    /// `peer`; `None` when it has [`too_many`].
    pub fn new(app: &Shared, line: Line, ip: IpAddr, peer: Peer, account: Option<i64>) -> Option<Held> {
        let line = line.0;
        let room = app.web_room().begin(ip, one_client(app, ip, peer.0), Some(&line));
        if let Some(account) = account {
            if !line.signed_in(account, MAX_CONNECTIONS_PER_ACCOUNT) {
                return None;
            }
            room.belongs_to(account);
        }
        Some(Held { line, room, more: Vec::new() })
    }

    /// Counts it in another pool as well, of which an account gets `most`.
    pub fn count(mut self, app: &Shared, pool: &Arc<Pool>, ip: IpAddr, peer: Peer, account: Option<i64>, most: usize) -> Option<Held> {
        let hold = pool.begin(ip, one_client(app, ip, peer.0), Some(&self.line));
        if account.is_some_and(|a| !hold.signed_in(a, most)) || !hold.grow(1) {
            return None;
        }
        self.more.push(hold);
        Some(self)
    }

    /// Answers the request and runs `f` with the open WebSocket. Messages
    /// from the client may have `most` bytes.
    pub fn open<F: Future<Output = ()> + Send + 'static>(self, app: Shared, ws: WebSocketUpgrade, most: usize, f: impl FnOnce(Socket) -> F + Send + 'static) -> Response {
        ws.max_message_size(most).max_frame_size(most).on_upgrade(async move |ws| {
            let ping = tokio::time::interval_at(tokio::time::Instant::now() + PING, PING);
            // One message after the other, so there is no limit for each: in
            // a document others wait until a change has been taken in.
            app.rooms.socket_turns.run(None, f(Socket { ws, held: self, ping })).await;
        })
    }
}

/// Too many WebSockets are open. (Not a refusal, `4xx`: the apps would take
/// that for a server without them.)
pub fn too_many() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "60")], "Too many open connections").into_response()
}

/// An open WebSocket.
pub struct Socket {
    ws: WebSocket,
    held: Held,
    ping: tokio::time::Interval,
}

/// What comes next on a WebSocket.
pub enum Next<T> {
    /// A text from the client.
    Text(Utf8Bytes),
    /// What else was waited for.
    Other(T),
    /// The client is gone, or its connection was given to others.
    End,
}

impl Socket {
    pub fn room(&self) -> &Hold {
        &self.held.room
    }

    /// Waits for the client or for `other`, whichever comes first.
    pub async fn next<T>(&mut self, other: impl Future<Output = T>) -> Next<T> {
        tokio::pin!(other);
        loop {
            tokio::select! {
                message = self.ws.recv() => match message {
                    Some(Ok(Message::Text(text))) => return Next::Text(text),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Next::End,
                    Some(Ok(_)) => {}
                },
                _ = self.ping.tick() => if !self.pass(Message::Ping(Bytes::new()), 0).await {
                    return Next::End;
                },
                _ = self.held.line.ended() => return Next::End,
                v = &mut other => return Next::Other(v),
            }
        }
    }

    /// Sends a text; `false` when the client doesn't fetch it.
    pub async fn send(&mut self, text: impl Into<Utf8Bytes>) -> bool {
        let text = text.into();
        let size = text.len();
        self.pass(Message::Text(text), size).await
    }

    async fn pass(&mut self, message: Message, size: usize) -> bool {
        // At 16 KB a second, and a minute more.
        let within = Duration::from_secs(60 + size as u64 / (16 << 10));
        tokio::select! {
            sent = tokio::time::timeout(within, self.ws.send(message)) => matches!(sent, Ok(Ok(()))),
            _ = self.held.line.ended() => false,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::app::Shared;
    use crate::netlimit::Pool;

    /// The client's end of a WebSocket.
    pub struct Client(TcpStream);

    impl Client {
        /// Asks for a WebSocket over a connection counted by `pool`; the
        /// status code when it is refused.
        pub async fn open(app: &Shared, pool: &std::sync::Arc<Pool>, path: &str, headers: &str) -> Result<Client, String> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (here, peer) = listener.accept().await.unwrap();
            tokio::spawn(crate::http::serve_conn(crate::http::router(app.clone()), here, peer, pool.admit(peer.ip()).unwrap()));
            let ask = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: MDEyMzQ1Njc4OTAxMjM0NQ==\r\n{headers}\r\n");
            tcp.write_all(ask.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                match tcp.read_u8().await {
                    Ok(b) => head.push(b),
                    Err(_) => return Err("closed".into()),
                }
            }
            let status = String::from_utf8_lossy(&head).split(' ').nth(1).unwrap_or_default().to_string();
            if status == "101" { Ok(Client(tcp)) } else { Err(status) }
        }

        /// Sends a frame (`1` text, `9` ping), masked as from a browser.
        pub async fn send(&mut self, kind: u8, data: &[u8]) {
            let mut frame = vec![0x80 | kind];
            match data.len() {
                n @ 0..126 => frame.push(0x80 | n as u8),
                n @ 126..65_536 => {
                    frame.push(0x80 | 126);
                    frame.extend_from_slice(&(n as u16).to_be_bytes());
                }
                n => {
                    frame.push(0x80 | 127);
                    frame.extend_from_slice(&(n as u64).to_be_bytes());
                }
            }
            frame.extend_from_slice(&[0; 4]);
            frame.extend_from_slice(data);
            let _ = self.0.write_all(&frame).await;
        }

        pub async fn say(&mut self, message: serde_json::Value) {
            self.send(1, message.to_string().as_bytes()).await;
        }

        /// The next frame: its kind (`8`: closed) and data.
        pub async fn frame(&mut self) -> (u8, Vec<u8>) {
            let read = async {
                let kind = self.0.read_u8().await? & 15;
                let len = match self.0.read_u8().await? {
                    126 => self.0.read_u16().await? as usize,
                    127 => self.0.read_u64().await? as usize,
                    n => n as usize,
                };
                let mut data = vec![0; len];
                self.0.read_exact(&mut data).await?;
                std::io::Result::Ok((kind, data))
            };
            tokio::time::timeout(Duration::from_secs(20), read).await.expect("nothing comes").unwrap_or((8, Vec::new()))
        }

        /// The next message of this type; `None` when the connection ends
        /// before there is one.
        pub async fn next(&mut self, kind: &str) -> Option<serde_json::Value> {
            loop {
                match self.frame().await {
                    (1, text) => {
                        let v: serde_json::Value = serde_json::from_slice(&text).unwrap();
                        if v["type"] == kind {
                            return Some(v);
                        }
                    }
                    (8, _) => return None,
                    _ => {}
                }
            }
        }
    }

    #[tokio::test]
    async fn the_push_socket_ends_for_others() {
        let (app, user) = crate::app::App::test();
        let pool = Pool::connections(10, 10);
        let basic = "X-Ondura-Client: test\r\nAuthorization: Basic bmlrbGFzQGV4YW1wbGUuY29tOnNlY3JldA==\r\n";
        assert_eq!(Client::open(&app, &pool, "/api/v1/ws", "X-Ondura-Client: test\r\n").await.err().as_deref(), Some("401"));
        let mut c = Client::open(&app, &pool, "/api/v1/ws", basic).await.ok().unwrap();
        assert!(c.next("sync").await.is_some());
        // A ping is answered, a text ignored; then a change is told.
        c.send(9, b"hi").await;
        assert_eq!(c.frame().await, (10, b"hi".to_vec()));
        c.send(1, b"whatever").await;
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        app.store.insert_mail(crate::store::NewMail { user_id: user.id, folder_id: inbox.id, mime: b"Subject: x\r\n\r\nx", flags: 0, received: 0, writer: "smtp" }).unwrap();
        assert_eq!(c.next("changed").await.unwrap()["folder"], inbox.id);
        // It counts as long as it is open, and no longer.
        assert_eq!(pool.used(), 1);
        // A database that is away for a moment signs nobody out, and who asks
        // meanwhile hears that it may work later.
        let away = app.store.take_away("users");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(Client::open(&app, &pool, "/api/v1/ws", "X-Ondura-Client: test\r\nAuthorization: Basic bmlrbGFzQGV4YW1wbGUuY29tOnNlY3JldDI=\r\n").await.err().as_deref(), Some("503"));
        drop(away);
        c.send(9, b"there?").await;
        while let (kind, data) = c.frame().await
            && data != b"there?"
        {
            assert_ne!(kind, 8, "it was closed");
        }
        app.store.set_password(user.id, "another").unwrap();
        assert!(c.next("never").await.is_none());
        while pool.used() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
