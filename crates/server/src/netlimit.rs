//! Connection admission control.
//!
//! Each listener shares a [`ConnLimiter`] that bounds the number of
//! simultaneously open connections, both globally and per remote IP. This keeps
//! a single host from exhausting sockets, worker tasks or memory by opening many
//! connections and holding them until the idle timeout fires.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

/// A permit that releases its slots when dropped.
pub struct ConnGuard {
    limiter: Arc<Inner>,
    ip: IpAddr,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut state = self.limiter.state.lock().expect("conn limiter poisoned");
        state.total = state.total.saturating_sub(1);
        if let Some(n) = state.per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                state.per_ip.remove(&self.ip);
            }
        }
    }
}

struct State {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

struct Inner {
    max_total: usize,
    max_per_ip: usize,
    state: Mutex<State>,
}

/// Admits or rejects new connections for one listener.
#[derive(Clone)]
pub struct ConnLimiter(Arc<Inner>);

impl ConnLimiter {
    pub fn new(max_total: usize, max_per_ip: usize) -> Self {
        ConnLimiter(Arc::new(Inner {
            max_total: max_total.max(1),
            max_per_ip: max_per_ip.max(1),
            state: Mutex::new(State { total: 0, per_ip: HashMap::new() }),
        }))
    }

    /// Try to admit a connection from `ip`. Returns a guard that must be held for
    /// the lifetime of the connection, or `None` when a limit is reached.
    pub fn admit(&self, ip: IpAddr) -> Option<ConnGuard> {
        // One count for a whole IPv6 /64, which a single host can send from.
        let ip = crate::auth::limit_address(ip);
        let mut state = self.0.state.lock().expect("conn limiter poisoned");
        if state.total >= self.0.max_total {
            return None;
        }
        let entry = state.per_ip.entry(ip).or_insert(0);
        if *entry >= self.0.max_per_ip {
            return None;
        }
        *entry += 1;
        state.total += 1;
        Some(ConnGuard { limiter: self.0.clone(), ip })
    }
}

/// Things anyone may do without signing in (book a time, answer a form,
/// register for a webinar) are counted per address: at most `max` in
/// `window`. They store data and send mail to an address the visitor names,
/// so without a count one host could fill the disk or have the server mail
/// strangers. Private addresses are not counted: behind a proxy that doesn't
/// pass the client's address on, everyone would share one count.
pub fn often(what: &'static str, ip: IpAddr, max: usize, window: std::time::Duration) -> bool {
    use std::sync::OnceLock;
    use std::time::Instant;
    if crate::auth::shared_address(ip) {
        return false;
    }
    type Seen = HashMap<(&'static str, IpAddr), Vec<Instant>>;
    static SEEN: OnceLock<Mutex<Seen>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if seen.len() > 50_000 {
        seen.retain(|_, v| v.last().is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3600)));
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
mod often_tests {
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
