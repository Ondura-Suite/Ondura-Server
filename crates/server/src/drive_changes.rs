//! Change notifications for drives, so sync clients (Ondura Drive) learn
//! about changes right away instead of polling: every change to an item of a
//! drive raises the drive's change number; `GET /cloud/wait` waits for it.
//!
//! The numbers live in memory. After a restart they start again from a new
//! base (the start time), so a client's old number never matches and it
//! syncs once.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tokio::sync::watch;

struct Changes {
    /// The number of a drive without changes since the start.
    start: u64,
    drives: Mutex<HashMap<i64, u64>>,
    next: Mutex<u64>,
    tick: watch::Sender<u64>,
}

static CHANGES: LazyLock<Changes> = LazyLock::new(|| {
    let base = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1) * 1000;
    Changes { start: base, drives: Mutex::new(HashMap::new()), next: Mutex::new(base), tick: watch::channel(0).0 }
});

/// Something in the drive changed.
pub fn bump(drive: i64) {
    let n = {
        let mut next = CHANGES.next.lock().unwrap();
        *next += 1;
        *next
    };
    CHANGES.drives.lock().unwrap().insert(drive, n);
    CHANGES.tick.send_replace(n);
}

/// The drive's change number now.
pub fn wait_now(drive: i64) -> u64 {
    CHANGES.drives.lock().unwrap().get(&drive).copied().unwrap_or(CHANGES.start)
}

/// Waits until the change number of one of `drives` differs from what the
/// client knows (`known`, per drive), at most `timeout`. Returns the current
/// numbers.
pub async fn wait(drives: &[i64], known: &HashMap<i64, u64>, timeout: Duration) -> HashMap<i64, u64> {
    let start = CHANGES.start;
    let current = |d: &i64| CHANGES.drives.lock().unwrap().get(d).copied().unwrap_or(start);
    let changed = || drives.iter().any(|d| known.get(d) != Some(&current(d)));
    let mut rx = CHANGES.tick.subscribe();
    if !changed() {
        let deadline = tokio::time::Instant::now() + timeout;
        while !changed() {
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => break,
            }
        }
    }
    drives.iter().map(|d| (*d, current(d))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_for_a_change() {
        let d = 987_654;
        let now = wait(&[d], &HashMap::new(), Duration::from_millis(10)).await;
        let known = now.clone();
        let quiet = wait(&[d], &known, Duration::from_millis(50)).await;
        assert_eq!(quiet, known);
        let waiter = tokio::spawn(async move { wait(&[d], &known, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        bump(d);
        let after = waiter.await.unwrap();
        assert_ne!(after[&d], now[&d]);
    }
}
