//! What there is only so much of: the connections of a listener, memory for
//! what is being received, threads and the database, things anyone may do
//! without signing in.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::task::{Poll, ready};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The next connection of a listener. When the server has run out of files
/// (or memory) every call fails at once until something is closed: then it
/// waits a little instead of filling the log and a processor with the error.
pub async fn accept(listener: &TcpListener, what: &str) -> (TcpStream, SocketAddr) {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    loop {
        match listener.accept().await {
            Ok(c) => return c,
            // Only this one caller is gone.
            Err(e) if matches!(e.kind(), ConnectionAborted | ConnectionRefused | ConnectionReset) => {}
            Err(e) => {
                tracing::warn!("{what} accept: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// The connections of a listener or bytes of memory, given out in fair
/// shares. Anyone can ask for them before a sign-in: open connections and
/// let them lie, begin messages and uploads that never end, ask for answers
/// and not fetch them. So when all is given out, whoever has the most loses
/// some of it to the one who asks: who takes much takes it from nobody else.
pub struct Pool {
    kind: Kind,
    size: AtomicUsize,
    /// The most one address gets while nobody has signed in.
    each: AtomicUsize,
    state: Mutex<State>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Counted one by one; an old one gives way to a new one.
    Connections,
    /// Counted in bytes; what has begun gives way only to someone with less.
    Memory,
}

#[derive(Default)]
struct State {
    used: usize,
    next: u64,
    shares: HashMap<u64, Share>,
    addresses: HashMap<IpAddr, usize>,
    accounts: HashMap<i64, usize>,
    /// What can be taken away, per network.
    loose: HashMap<IpAddr, Loose>,
    /// The networks by how much that is, then by the age of what goes first.
    ranks: BTreeSet<(usize, Reverse<u64>, IpAddr)>,
}

#[derive(Default)]
struct Loose {
    size: usize,
    /// The largest first, then the oldest.
    shares: BTreeSet<(Reverse<usize>, u64)>,
}

struct Share {
    /// The address it is counted for (`None`: many people share it).
    address: Option<IpAddr>,
    network: IpAddr,
    size: usize,
    /// The account it is counted for instead, and the most that one gets.
    account: Option<(i64, usize)>,
    /// Things going on that have to come to their end.
    busy: usize,
    end: Arc<End>,
}

/// Tells a connection that it ends.
#[derive(Default)]
struct End {
    ended: AtomicBool,
    notify: tokio::sync::Notify,
}

fn change<K: std::hash::Hash + Eq>(map: &mut HashMap<K, usize>, key: K, n: usize, add: bool) {
    let count = map.entry(key);
    if add {
        *count.or_default() += n;
    } else if let std::collections::hash_map::Entry::Occupied(mut e) = count {
        *e.get_mut() = e.get().saturating_sub(n);
        if *e.get() == 0 {
            e.remove();
        }
    }
}

impl State {
    /// Changes a share, and everything that is counted from it.
    fn change(&mut self, id: u64, f: impl FnOnce(&mut Share)) {
        let Some(mut h) = self.remove(id) else { return };
        f(&mut h);
        self.count(id, &h, true);
        self.shares.insert(id, h);
    }

    fn remove(&mut self, id: u64) -> Option<Share> {
        let h = self.shares.remove(&id)?;
        self.count(id, &h, false);
        Some(h)
    }

    fn count(&mut self, id: u64, h: &Share, add: bool) {
        self.used = if add { self.used + h.size } else { self.used.saturating_sub(h.size) };
        match (h.account, h.address) {
            (Some((a, _)), _) => change(&mut self.accounts, a, h.size, add),
            (None, Some(a)) => change(&mut self.addresses, a, h.size, add),
            (None, None) => {}
        }
        if h.size == 0 || h.account.is_some() || h.busy > 0 {
            return;
        }
        let mut l = self.loose.remove(&h.network).unwrap_or_default();
        if let Some((_, first)) = l.shares.first() {
            self.ranks.remove(&(l.size, Reverse(*first), h.network));
        }
        if add {
            l.size += h.size;
            l.shares.insert((Reverse(h.size), id));
        } else {
            l.size = l.size.saturating_sub(h.size);
            l.shares.remove(&(Reverse(h.size), id));
        }
        if let Some((_, first)) = l.shares.first() {
            self.ranks.insert((l.size, Reverse(*first), h.network));
            self.loose.insert(h.network, l);
        }
    }
}

/// The network fair shares are counted for. Whoever has one IPv6 address
/// often has 65,536 networks of the size of a home's.
fn network(ip: IpAddr, kind: Kind) -> IpAddr {
    match ip.to_canonical() {
        // For memory a few neighbours count together as well. For
        // connections they don't: large mail providers send from many.
        IpAddr::V4(v) if kind == Kind::Memory => {
            let o = v.octets();
            IpAddr::V4(Ipv4Addr::new(o[0], o[1], o[2], 0))
        }
        IpAddr::V4(v) => IpAddr::V4(v),
        IpAddr::V6(v) => {
            let s = v.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0))
        }
    }
}

impl Pool {
    fn new(kind: Kind, size: usize, each: usize) -> Arc<Pool> {
        Arc::new(Pool { kind, size: AtomicUsize::new(size.max(1)), each: AtomicUsize::new(each.max(1)), state: Default::default() })
    }

    /// `size` connections of a listener, `each` of them for one address
    /// before a sign-in.
    pub fn connections(size: usize, each: usize) -> Arc<Pool> {
        Pool::new(Kind::Connections, size, each)
    }

    /// Memory for what comes in and goes out, see [`Pool::fit`].
    pub fn memory() -> Arc<Pool> {
        Pool::new(Kind::Memory, 1 << 30, 1 << 28)
    }

    /// Sets the size after the largest message or upload there can be:
    /// eight of them (at least 1 GB, at most a quarter of the machine's
    /// memory), two and a half (256 MB) for one address or account.
    pub fn fit(self: &Arc<Self>, largest: usize) -> &Arc<Self> {
        static QUARTER: LazyLock<usize> = LazyLock::new(|| crate::sysmon::memory().map_or(usize::MAX, |m| m / 4));
        let size = (8 * largest).max(1 << 30).min(*QUARTER).max(2 * largest);
        self.size.store(size, Ordering::Relaxed);
        self.each.store((2 * largest + largest / 2).max(1 << 28).min(size / 2).max(largest), Ordering::Relaxed);
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection from `ip`; `None` when there is no room for it.
    pub fn admit(self: &Arc<Self>, ip: IpAddr) -> Option<Arc<Hold>> {
        let hold = self.begin(ip, true, None);
        hold.grow(1).then_some(hold)
    }

    /// Something for `ip` that nothing is counted for yet (see
    /// [`Hold::grow`]); when it has to give way, `connection` ends. `alone`:
    /// the address is one client's, which gets a part of the whole only.
    pub fn begin(self: &Arc<Self>, ip: IpAddr, alone: bool, connection: Option<&Hold>) -> Arc<Hold> {
        let end = connection.map(|c| c.end.clone()).unwrap_or_default();
        // Many people may come from one private address (a gateway, a
        // tunnel, a proxy).
        let address = (alone && !crate::auth::shared_address(ip)).then(|| crate::auth::limit_address(ip));
        let mut st = self.state();
        st.next += 1;
        let id = st.next;
        st.shares.insert(id, Share { address, network: network(ip, self.kind), size: 0, account: None, busy: 0, end: end.clone() });
        Arc::new(Hold { pool: self.clone(), id, end })
    }

    /// Takes from whoever has the most until there is room for `n` more for
    /// something from `own`.
    fn make_room(&self, st: &mut State, own: IpAddr, n: usize) -> bool {
        let size = self.size.load(Ordering::Relaxed);
        while st.used + n > size {
            let Some((most, Reverse(id), _)) = st.ranks.last().copied() else { return false };
            if self.kind == Kind::Memory && most <= st.loose.get(&own).map_or(0, |l| l.size) + n {
                return false;
            }
            let Some(h) = st.remove(id) else { return false };
            h.end.ended.store(true, Ordering::Release);
            h.end.notify.notify_waiters();
        }
        true
    }

    #[cfg(test)]
    pub fn used(&self) -> usize {
        self.state().used
    }
}

/// A share of a [`Pool`], given back when it is dropped.
pub struct Hold {
    pool: Arc<Pool>,
    id: u64,
    end: Arc<End>,
}

impl Hold {
    /// `n` more; `false` when there is no room for them, or not any more.
    pub fn grow(&self, n: usize) -> bool {
        let mut st = self.pool.state();
        let Some(h) = st.shares.get(&self.id) else { return false };
        let network = h.network;
        let (has, most) = match (h.account, h.address) {
            (Some((a, most)), _) => (st.accounts.get(&a), most),
            (None, Some(a)) => (st.addresses.get(&a), self.pool.each.load(Ordering::Relaxed)),
            (None, None) => (None, usize::MAX),
        };
        if n > most.saturating_sub(has.copied().unwrap_or(0)) || !self.pool.make_room(&mut st, network, n) {
            return false;
        }
        st.change(self.id, |h| h.size += n);
        true
    }

    /// `n` in all, more or less than before; `false` when there is no room.
    pub fn set(&self, n: usize) -> bool {
        let size = {
            let mut st = self.pool.state();
            let Some(size) = st.shares.get(&self.id).map(|h| h.size) else { return false };
            if n < size {
                st.change(self.id, |h| h.size = n);
            }
            size
        };
        n <= size || self.grow(n - size)
    }

    /// `n` less.
    pub fn shrink(&self, n: usize) {
        self.pool.state().change(self.id, |h| h.size = h.size.saturating_sub(n));
    }

    /// Someone signed in: from now on it counts for the account, no longer
    /// for the address (an office has one for everybody), and isn't taken
    /// away for others. `false` when the account has `most` already.
    pub fn signed_in(&self, account: i64, most: usize) -> bool {
        let mut st = self.pool.state();
        let Some(h) = st.shares.get(&self.id) else { return false };
        if h.account != Some((account, most)) {
            if h.size > most.saturating_sub(st.accounts.get(&account).copied().unwrap_or(0)) {
                return false;
            }
            st.change(self.id, |h| h.account = Some((account, most)));
        }
        true
    }

    /// Like [`Hold::signed_in`], for memory: an account gets as much as an address.
    pub fn belongs_to(&self, account: i64) -> bool {
        self.signed_in(account, self.pool.each.load(Ordering::Relaxed))
    }

    /// The account that signed in.
    pub fn account(&self) -> Option<i64> {
        self.pool.state().shares.get(&self.id)?.account.map(|(a, _)| a)
    }

    /// Who it is counted for.
    fn who(&self) -> Who {
        match self.pool.state().shares.get(&self.id) {
            Some(Share { account: Some((a, _)), .. }) => Who::Account(*a),
            Some(Share { address: Some(ip), .. }) => Who::Address(*ip),
            _ => Who::Many,
        }
    }

    /// Isn't taken away while the guard lives: for what shouldn't be left
    /// half done. `None` when that has happened already.
    pub fn busy(self: &Arc<Self>) -> Option<Busy> {
        let mut st = self.pool.state();
        st.shares.contains_key(&self.id).then(|| st.change(self.id, |h| h.busy += 1))?;
        Some(Busy(self.clone()))
    }

    /// Comes back when the connection has to end, to make room for others.
    pub async fn ended(&self) {
        loop {
            let note = self.end.notify.notified();
            if self.end.ended.load(Ordering::Acquire) {
                return;
            }
            note.await;
        }
    }

    /// Runs `f`, what a connection does, until it has to end.
    pub async fn unless_ended<T>(&self, f: impl Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
        tokio::select! {
            r = f => r,
            _ = self.ended() => Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "ended to make room for others")),
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.pool.state().remove(self.id);
    }
}

/// See [`Hold::busy`].
pub struct Busy(Arc<Hold>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.pool.state().change(self.0.id, |h| h.busy = h.busy.saturating_sub(1));
    }
}

/// Who is worked for at the same time. A request or a command takes a thread
/// and mostly a connection to the database while it is worked on, and anyone
/// can send hundreds at once: searches, long lists, previews. So everybody
/// gets a few places and waits until one is free. What waits for something
/// else, such as news, has none meanwhile.
pub struct Turns {
    all: Arc<Semaphore>,
    each: usize,
    places: Arc<Mutex<HashMap<Who, Arc<Semaphore>>>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Who {
    Account(i64),
    Address(IpAddr),
    /// People who can't be told apart.
    Many,
}

type Place = (Option<OwnedSemaphorePermit>, Option<OwnedSemaphorePermit>);

thread_local! {
    /// The place of what this thread is working on.
    static PLACE: Cell<Option<Place>> = const { Cell::new(None) };
}

/// Gives the place of this work back early, before a long wait for another
/// program.
pub fn give_back() {
    PLACE.take();
}

/// Gives it back in the end, whatever happens.
struct GiveBack;

impl Drop for GiveBack {
    fn drop(&mut self) {
        give_back();
    }
}

/// The places of one, forgotten when nobody works for them any more.
struct Own<'a> {
    turns: &'a Turns,
    who: Who,
    places: Option<Arc<Semaphore>>,
}

impl Turns {
    /// `all` places, `each` of them for one account or, before a sign-in,
    /// for one address.
    pub fn new(all: usize, each: usize) -> Turns {
        Turns { all: Arc::new(Semaphore::new(all.max(1))), each: each.max(1), places: Default::default() }
    }

    /// Others with `all` places, in which everybody has the same ones as here.
    pub fn beside(&self, all: usize) -> Turns {
        Turns { all: Arc::new(Semaphore::new(all.max(1))), each: self.each, places: self.places.clone() }
    }

    fn own(&self, who: Who) -> Own<'_> {
        let places = (who != Who::Many).then(|| {
            let mut all = self.places.lock().unwrap_or_else(|e| e.into_inner());
            all.entry(who).or_insert_with(|| Arc::new(Semaphore::new(self.each))).clone()
        });
        Own { turns: self, who, places }
    }

    /// Does `work` for whoever `hold` is counted for (`None`: only the places
    /// of all count): whenever it goes on it has a place, and works beside
    /// the threads that see to all connections.
    pub async fn run<T>(&self, hold: Option<&Hold>, work: impl Future<Output = T>) -> T {
        let mut work = pin!(work);
        let whose = move || hold.map_or(Who::Many, Hold::who);
        let mut own = self.own(whose());
        let mut waits: Option<Pin<Box<dyn Future<Output = Place> + Send>>> = None;
        std::future::poll_fn(move |cx| {
            let place = match &mut waits {
                Some(w) => ready!(w.as_mut().poll(cx)),
                None => {
                    // They may have signed in meanwhile.
                    let who = whose();
                    if who != own.who {
                        own = self.own(who);
                    }
                    let (its, all) = (own.places.clone(), self.all.clone());
                    let mut w = Box::pin(async move {
                        let its = match its {
                            Some(s) => s.acquire_owned().await.ok(),
                            None => None,
                        };
                        (its, all.acquire_owned().await.ok())
                    });
                    match w.as_mut().poll(cx) {
                        Poll::Ready(place) => place,
                        Poll::Pending => {
                            waits = Some(w);
                            return Poll::Pending;
                        }
                    }
                }
            };
            waits = None;
            crate::blocking(|| {
                PLACE.set(Some(place));
                let _back = GiveBack;
                work.as_mut().poll(cx)
            })
        })
        .await
    }
}

impl Drop for Own<'_> {
    fn drop(&mut self) {
        let Some(places) = self.places.take() else { return };
        let mut all = self.turns.places.lock().unwrap_or_else(|e| e.into_inner());
        drop(places);
        if all.get(&self.who).is_some_and(|p| Arc::strong_count(p) == 1) {
            all.remove(&self.who);
        }
    }
}

/// Whether something large still comes at a speed worth waiting for: after
/// ten minutes a kilobyte a second is the least.
pub struct Pace {
    since: Instant,
    bytes: u64,
}

impl Pace {
    pub fn start() -> Pace {
        Pace { since: Instant::now(), bytes: 0 }
    }

    /// `n` more bytes came; an error when it would take for ever.
    pub fn keeps_up(&mut self, n: usize) -> std::io::Result<()> {
        self.bytes += n as u64;
        self.check(self.since.elapsed())
    }

    fn check(&self, after: Duration) -> std::io::Result<()> {
        if after > Duration::from_secs(600) && self.bytes < after.as_secs() * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "too slow"));
        }
        Ok(())
    }
}

/// Slots for something that isn't broken off once it has begun.
#[derive(Clone)]
pub struct ConnLimiter(Arc<Slots>);

struct Slots {
    max_total: usize,
    max_per_ip: usize,
    /// In all, and for each address.
    state: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

/// A permit that releases its slot when dropped.
pub struct ConnGuard {
    slots: Arc<Slots>,
    ip: IpAddr,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut state = self.slots.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = state.0.saturating_sub(1);
        change(&mut state.1, self.ip, 1, false);
    }
}

impl ConnLimiter {
    pub fn new(max_total: usize, max_per_ip: usize) -> Self {
        ConnLimiter(Arc::new(Slots { max_total: max_total.max(1), max_per_ip: max_per_ip.max(1), state: Default::default() }))
    }

    /// A slot for `ip`, to be held as long as it is needed; `None` when a
    /// limit is reached.
    pub fn admit(&self, ip: IpAddr) -> Option<ConnGuard> {
        // One count for a whole IPv6 /64, which a single host can send from.
        let ip = crate::auth::limit_address(ip);
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 >= self.0.max_total || state.1.get(&ip).copied().unwrap_or(0) >= self.0.max_per_ip {
            return None;
        }
        *state.1.entry(ip).or_default() += 1;
        state.0 += 1;
        Some(ConnGuard { slots: self.0.clone(), ip })
    }
}

/// How often strangers may cause something that is written down (a line of
/// a log, an address to remember): `each` per address and `all` together in
/// every `window`. Whatever is above that would only fill the disk.
pub struct Tally {
    window: Duration,
    each: u32,
    all: u32,
    seen: Mutex<Option<Window>>,
}

/// Since when it counts, how many it were, and per address.
type Window = (Instant, u32, HashMap<IpAddr, u32>);

impl Tally {
    pub const fn new(window: Duration, each: u32, all: u32) -> Tally {
        Tally { window, each, all, seen: Mutex::new(None) }
    }

    /// Counts one more for `ip`; `false` when it is too many.
    pub fn one_more(&self, ip: IpAddr) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.as_ref().is_none_or(|s| s.0.elapsed() >= self.window) {
            *seen = Some((Instant::now(), 0, HashMap::new()));
        }
        let Some((_, all, each)) = seen.as_mut() else { return false };
        // Behind a proxy or a tunnel everyone may have the same address.
        let most = if crate::auth::shared_address(ip) { self.all } else { self.each };
        if *all >= self.all {
            return false;
        }
        let n = each.entry(crate::auth::limit_address(ip)).or_default();
        if *n >= most {
            return false;
        }
        *n += 1;
        *all += 1;
        true
    }
}

/// Things anyone may do without signing in (book a time, answer a form,
/// register for a webinar) are counted per address: at most `max` in
/// `window`. They store data and send mail to an address the visitor names,
/// so without a count one host could fill the disk or have the server mail
/// strangers. Private addresses are not counted: behind a proxy that doesn't
/// pass the client's address on, everyone would share one count.
pub fn often(what: &'static str, ip: IpAddr, max: usize, window: Duration) -> bool {
    if crate::auth::shared_address(ip) {
        return false;
    }
    /// The times per address, and how many addresses there may be before
    /// the old ones are looked for again.
    type Seen = (HashMap<(&'static str, IpAddr), Vec<Instant>>, usize);
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    let (seen, full) = seen.get_or_insert_with(|| (HashMap::new(), 50_000));
    if seen.len() > *full {
        seen.retain(|_, v| v.last().is_some_and(|t| t.elapsed() < Duration::from_secs(3600)));
        *full = (2 * seen.len()).max(50_000);
    }
    let times = seen.entry((what, crate::auth::limit_address(ip))).or_default();
    times.retain(|t| t.elapsed() < window);
    if times.len() >= max {
        return true;
    }
    times.push(Instant::now());
    false
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A connection for tests of a protocol.
    pub fn connection() -> Arc<Hold> {
        Pool::connections(1, 1).admit(ip("127.0.0.1")).unwrap()
    }

    /// Memory of `size`, `each` for one address.
    pub fn memory(size: usize, each: usize) -> Arc<Pool> {
        Pool::new(Kind::Memory, size, each)
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// Whether the hold's connection was told to end.
    fn ended(h: &Hold) -> bool {
        h.end.ended.load(Ordering::Acquire)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn everybody_gets_a_few_places() {
        use std::sync::mpsc::channel;
        let pool = Pool::connections(30, 30);
        let turns = Arc::new(Turns::new(3, 2));
        let (begun, begins) = channel();
        let begins = || begins.recv_timeout(Duration::from_secs(10)).unwrap();
        // Work that says when it has begun and ends when `end` is dropped.
        let work = |account: i64, gives_back: bool| {
            let (end, ends) = channel::<()>();
            let (turns, begun, hold) = (turns.clone(), begun.clone(), pool.admit(ip("203.0.113.1")).unwrap());
            assert!(hold.signed_in(account, 30));
            tokio::spawn(async move {
                let work = async move {
                    if gives_back {
                        give_back();
                    }
                    begun.send(account).unwrap();
                    let _ = ends.recv();
                };
                turns.run(Some(&hold), work).await
            });
            end
        };
        // One account has two of the three places …
        let (first, second) = (work(1, false), work(1, false));
        assert_eq!((begins(), begins()), (1, 1));
        let third = work(1, false);
        let other = work(2, false);
        assert_eq!(begins(), 2);
        // … and waits for them behind the others.
        let more = work(2, false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(turns.all.available_permits(), 0);
        drop(first);
        assert_eq!(begins(), 2);
        drop(other);
        assert_eq!(begins(), 1);
        // A long wait for another program takes no place, nor does one for
        // something that happens.
        drop((third, more));
        let long: Vec<_> = (0..5).map(|_| work(1, true)).collect();
        assert_eq!((0..5).map(|_| begins()).sum::<i64>(), 5);
        let waiting: Vec<_> = (0..5)
            .map(|_| {
                let (turns, hold) = (turns.clone(), pool.admit(ip("203.0.113.1")).unwrap());
                tokio::spawn(async move { turns.run(Some(&hold), std::future::pending::<()>()).await })
            })
            .collect();
        let last = work(1, false);
        assert_eq!(begins(), 1);
        // Of the other account nothing is left as soon as its work has ended.
        let by = Instant::now() + Duration::from_secs(10);
        while turns.places.lock().unwrap().len() != 2 {
            assert!(Instant::now() < by);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop((second, long, last));
        for w in waiting {
            w.abort();
            assert!(w.await.is_err());
        }
        // Nothing is kept of those who are gone.
        let by = Instant::now() + Duration::from_secs(10);
        while !turns.places.lock().unwrap().is_empty() || turns.all.available_permits() < 3 {
            assert!(Instant::now() < by);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn who_has_the_most_connections_gives_way() {
        let pool = Pool::connections(10, 8);
        let greedy: Vec<_> = (0..8).map(|_| pool.admit(ip("203.0.113.1")).unwrap()).collect();
        // One address gets eight …
        assert!(pool.admit(ip("203.0.113.1")).is_none());
        let others: Vec<_> = (2..4).map(|n| pool.admit(ip(&format!("203.0.113.{n}"))).unwrap()).collect();
        // … and loses its oldest when others need room.
        let more: Vec<_> = (4..8).map(|n| pool.admit(ip(&format!("203.0.113.{n}"))).unwrap()).collect();
        assert_eq!(greedy.iter().map(|h| ended(h)).collect::<Vec<_>>(), [true, true, true, true, false, false, false, false]);
        assert!(others.iter().chain(&more).all(|h| !ended(h)));
        assert_eq!(pool.used(), 10);
        // With the same for everyone the oldest of all goes.
        drop(greedy);
        let full: Vec<_> = (8..12).map(|n| pool.admit(ip(&format!("203.0.113.{n}"))).unwrap()).collect();
        let last = pool.admit(ip("203.0.113.20")).unwrap();
        assert!(ended(&others[0]) && !ended(&others[1]) && !ended(&last));
        drop((others, more, full, last));
        let st = pool.state();
        assert!(st.used == 0 && st.shares.is_empty() && st.addresses.is_empty() && st.loose.is_empty() && st.ranks.is_empty());
    }

    #[test]
    fn a_signed_in_connection_stays() {
        let pool = Pool::connections(4, 2);
        let office = ip("203.0.113.1");
        let a: Vec<_> = (0..2).map(|_| pool.admit(office).unwrap()).collect();
        assert!(pool.admit(office).is_none());
        // Signed in, they no longer count for the office's address.
        assert!(a[0].signed_in(7, 2) && a[1].signed_in(7, 2) && a[1].signed_in(7, 2));
        let c = pool.admit(office).unwrap();
        assert!(!c.signed_in(7, 2), "the account has two");
        let d = pool.admit(ip("203.0.113.2")).unwrap();
        let e = pool.admit(ip("203.0.113.3")).unwrap();
        assert!(ended(&c) && !ended(&a[0]) && !ended(&d));
        // What is being done comes to its end first.
        let busy = d.busy().unwrap();
        let f = pool.admit(ip("203.0.113.4")).unwrap();
        assert!(ended(&e) && !ended(&d));
        drop(busy);
        let _g = pool.admit(ip("203.0.113.5")).unwrap();
        assert!(ended(&d) && !ended(&f) && d.busy().is_none());
        // Nobody left who could give way.
        let full = Pool::connections(1, 1);
        let h = full.admit(office).unwrap();
        assert!(h.signed_in(7, 1) && full.admit(ip("203.0.113.2")).is_none());
    }

    #[test]
    fn neighbours_count_together() {
        // One host has a whole IPv6 network, and /48s can be had for free.
        let pool = Pool::connections(4, 2);
        assert!(pool.admit(ip("2001:db8:1:1::1")).is_some_and(|a| { let b = pool.admit(ip("2001:db8:1:1::2")); let c = pool.admit(ip("2001:db8:1:1::3")); drop(a); b.is_some() && c.is_none() }));
        let six: Vec<_> = (0..4).map(|n| pool.admit(ip(&format!("2001:db8:1:{n}::1"))).unwrap()).collect();
        let v4 = pool.admit(ip("203.0.113.1")).unwrap();
        let other = pool.admit(ip("2001:db8:2::1")).unwrap();
        assert!(ended(&six[0]) && ended(&six[1]) && !ended(&six[2]) && !ended(&v4) && !ended(&other));
        // Everyone may come through one private address.
        let pool = Pool::connections(4, 1);
        let gateway: Vec<_> = (0..6).filter_map(|_| pool.admit(ip("10.0.0.1"))).collect();
        assert!(gateway.len() == 6 && ended(&gateway[1]) && !ended(&gateway[2]));
    }

    #[test]
    fn memory_goes_to_who_has_less() {
        let pool = memory(1000, 400);
        let line = Pool::connections(10, 10);
        let from = |s: &str| line.admit(ip(s)).unwrap();
        let (a, b, c) = (from("203.0.113.1"), from("198.51.100.1"), from("192.0.2.1"));
        let hold = |c: &Hold, s: &str| pool.begin(ip(s), true, Some(c));
        let (a1, a2) = (hold(&a, "203.0.113.1"), hold(&a, "203.0.113.1"));
        assert!(a1.grow(100) && a2.grow(300) && !a1.grow(1), "one address gets 400");
        let b1 = hold(&b, "198.51.100.1");
        assert!(b1.grow(400) && pool.used() == 800);
        // Room for a third is taken from the larger ones, not the other way.
        let c1 = hold(&c, "192.0.2.1");
        assert!(c1.grow(200) && c1.grow(100));
        assert!(ended(&a) && !ended(&b) && !ended(&c) && pool.used() == 800, "{}", pool.used());
        assert!(!a2.grow(1), "it is gone");
        assert!(c1.grow(100) && !c1.grow(1));
        // Less than before frees it at once.
        assert!(b1.set(10) && b1.set(20) && pool.used() == 520, "{}", pool.used());
        // What an account keeps isn't taken away, and has its own limit.
        assert!(c1.belongs_to(5) && c1.account() == Some(5) && !c1.grow(1));
        let d = from("203.0.113.9");
        let d1 = hold(&d, "203.0.113.9");
        assert!(d1.grow(400));
        let e = from("192.0.2.77");
        let e1 = hold(&e, "192.0.2.77");
        assert!(e1.grow(150) && ended(&d) && !ended(&c));
        drop((a1, a2, b1, c1, d1, e1));
        let st = pool.state();
        assert!(st.used == 0 && st.accounts.is_empty() && st.loose.is_empty() && st.ranks.is_empty());
    }

    #[tokio::test]
    async fn a_connection_learns_that_it_ends() {
        let pool = Pool::connections(1, 1);
        let a = pool.admit(ip("203.0.113.1")).unwrap();
        let run = tokio::spawn(async move { a.unless_ended(std::future::pending::<std::io::Result<()>>()).await });
        tokio::task::yield_now().await;
        let _b = pool.admit(ip("203.0.113.2")).unwrap();
        assert!(run.await.unwrap().is_err());
    }

    #[test]
    fn what_never_ends_is_noticed() {
        let mut p = Pace::start();
        assert!(p.keeps_up(10).is_ok() && p.check(Duration::from_secs(600)).is_ok() && p.check(Duration::from_secs(601)).is_err());
        assert!(p.keeps_up(1 << 20).is_ok() && p.check(Duration::from_secs(1024)).is_ok() && p.check(Duration::from_secs(1025)).is_err());
    }

    #[test]
    fn strangers_write_down_only_so_much() {
        let t = Tally::new(Duration::from_secs(3600), 2, 5);
        assert!(t.one_more(ip("203.0.113.1")) && t.one_more(ip("203.0.113.1")) && !t.one_more(ip("203.0.113.1")));
        // Behind a gateway only the whole counts.
        assert!((0..3).all(|_| t.one_more(ip("10.0.0.1"))) && !t.one_more(ip("203.0.113.2")));
        let t = Tally::new(Duration::ZERO, 1, 1);
        assert!(t.one_more(ip("203.0.113.1")) && t.one_more(ip("203.0.113.1")));
    }

    #[test]
    fn public_actions_are_counted_per_address() {
        let ip = "203.0.113.9".parse().unwrap();
        let hour = std::time::Duration::from_secs(3600);
        assert!((0..3).all(|_| !super::often("test", ip, 3, hour)));
        assert!(super::often("test", ip, 3, hour));
        assert!(!super::often("test", "203.0.113.10".parse().unwrap(), 3, hour));
        assert!(!super::often("other", ip, 3, hour));
        // A private address may be a proxy in front of everyone.
        assert!((0..10).all(|_| !super::often("test", "10.0.0.1".parse().unwrap(), 3, hour)));
    }
}
