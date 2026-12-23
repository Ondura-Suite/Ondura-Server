//! Load figures for the Admin Center: the memory and CPU the Ondura process
//! uses, the machine's CPU and memory, and the network throughput of the
//! host. A thread samples them every few seconds from `/proc` and keeps the
//! last quarter of an hour, so the overview can draw a short history.
//!
//! Only Linux has `/proc`; elsewhere no samples are taken and the overview
//! says the figures are not available.

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Seconds between two samples.
pub const INTERVAL: u64 = 5;
/// Samples kept: 15 minutes.
const KEEP: usize = 180;

#[derive(Clone, Copy, Default)]
struct Sample {
    /// Unix time in seconds.
    t: i64,
    /// Resident memory of the Ondura process, in bytes.
    rss: u64,
    /// CPU used by the Ondura process, in percent of the whole machine.
    cpu: f64,
    /// CPU used by the whole machine, in percent.
    sys_cpu: f64,
    /// Memory in use on the machine (total minus available), in bytes.
    mem_used: u64,
    /// Bytes per second received and sent on the network (all interfaces but loopback).
    rx: f64,
    tx: f64,
}

/// Raw counters read from `/proc`, turned into rates between two reads.
#[derive(Clone, Copy)]
struct Counters {
    proc_ticks: u64,
    total_ticks: u64,
    idle_ticks: u64,
    rx: u64,
    tx: u64,
    at: std::time::Instant,
}

fn history() -> &'static Mutex<VecDeque<Sample>> {
    static H: OnceLock<Mutex<VecDeque<Sample>>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(VecDeque::with_capacity(KEEP)))
}

/// Starts the sampling thread (once).
pub fn spawn() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if read_counters().is_none() {
            return;
        }
        let _ = std::thread::Builder::new().name("sysmon".into()).spawn(|| {
            let mut last = read_counters();
            loop {
                std::thread::sleep(Duration::from_secs(INTERVAL));
                let now = read_counters();
                if let (Some(a), Some(b)) = (last, now) {
                    let s = sample(&a, &b);
                    let mut h = history().lock().unwrap_or_else(|e| e.into_inner());
                    if h.len() == KEEP {
                        h.pop_front();
                    }
                    h.push_back(s);
                }
                last = now;
            }
        });
    });
}

fn sample(a: &Counters, b: &Counters) -> Sample {
    let total = b.total_ticks.saturating_sub(a.total_ticks) as f64;
    let idle = b.idle_ticks.saturating_sub(a.idle_ticks) as f64;
    let mine = b.proc_ticks.saturating_sub(a.proc_ticks) as f64;
    let secs = b.at.duration_since(a.at).as_secs_f64().max(0.001);
    let pct = |x: f64| if total > 0.0 { (x / total * 100.0).clamp(0.0, 100.0) } else { 0.0 };
    let (mem_total, mem_avail) = meminfo().unwrap_or((0, 0));
    Sample {
        t: crate::store::now(),
        rss: rss().unwrap_or(0),
        cpu: pct(mine),
        sys_cpu: pct(total - idle),
        mem_used: mem_total.saturating_sub(mem_avail),
        rx: b.rx.saturating_sub(a.rx) as f64 / secs,
        tx: b.tx.saturating_sub(a.tx) as f64 / secs,
    }
}

fn read_counters() -> Option<Counters> {
    let (total_ticks, idle_ticks) = parse_proc_stat(&std::fs::read_to_string("/proc/stat").ok()?)?;
    let proc_ticks = parse_self_stat(&std::fs::read_to_string("/proc/self/stat").ok()?)?;
    let (rx, tx) = std::fs::read_to_string("/proc/net/dev").ok().map(|s| parse_net_dev(&s)).unwrap_or((0, 0));
    Some(Counters { proc_ticks, total_ticks, idle_ticks, rx, tx, at: std::time::Instant::now() })
}

/// All ticks and idle ticks (idle + iowait) from the `cpu` line of `/proc/stat`.
fn parse_proc_stat(s: &str) -> Option<(u64, u64)> {
    let line = s.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line.split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    Some((v.iter().sum(), v[3] + v[4]))
}

/// User plus system ticks of this process from `/proc/self/stat`. The name
/// field may contain spaces, so the fields are counted after its `)`.
fn parse_self_stat(s: &str) -> Option<u64> {
    let rest = &s[s.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state is field 3, utime field 14, stime field 15.
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

/// Received and sent bytes of all interfaces but loopback.
fn parse_net_dev(s: &str) -> (u64, u64) {
    let (mut rx, mut tx) = (0u64, 0u64);
    for line in s.lines().skip(2) {
        let Some((name, data)) = line.split_once(':') else { continue };
        if name.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = data.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if f.len() >= 9 {
            rx += f[0];
            tx += f[8];
        }
    }
    (rx, tx)
}

/// The machine's memory in bytes.
pub fn memory() -> Option<usize> {
    usize::try_from(meminfo()?.0).ok().filter(|m| *m > 0)
}

/// Total and available memory of the machine, in bytes.
fn meminfo() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = |key: &str| s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).map(|v| v * 1024);
    Some((kb("MemTotal:")?, kb("MemAvailable:")?))
}

/// Resident memory of this process, in bytes.
fn rss() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).map(|v| v * 1024)
}

/// The figures for `GET /admin/api/system`.
pub fn snapshot() -> Value {
    let h = history().lock().unwrap_or_else(|e| e.into_inner());
    let (mem_total, _) = meminfo().unwrap_or((0, 0));
    let available = read_counters().is_some();
    json!({
        "available": available,
        "interval": INTERVAL,
        "cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        "memTotal": mem_total,
        "rss": rss().unwrap_or(0),
        "samples": h.iter().map(|s| json!({
            "t": s.t,
            "rss": s.rss,
            "cpu": (s.cpu * 10.0).round() / 10.0,
            "sysCpu": (s.sys_cpu * 10.0).round() / 10.0,
            "memUsed": s.mem_used,
            "rx": s.rx.round(),
            "tx": s.tx.round(),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_files() {
        let stat = "cpu  100 5 50 800 20 1 2 3 0 0\ncpu0 1 2 3 4 5 6 7 8\n";
        assert_eq!(parse_proc_stat(stat), Some((981, 820)));
        let self_stat = "1234 (ondura server) S 1 1234 1234 0 -1 4194560 100 0 0 0 42 8 0 0 20 0 9 0 100 0 0";
        assert_eq!(parse_self_stat(self_stat), Some(50));
        let dev = "Inter-|   Receive\n face |bytes packets\n    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0\n  wg0: 5 1 0 0 0 0 0 0 7 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(dev), (1005, 2007));
    }

    #[test]
    fn rates_between_samples() {
        let at = std::time::Instant::now();
        let a = Counters { proc_ticks: 10, total_ticks: 1000, idle_ticks: 900, rx: 0, tx: 0, at };
        let b = Counters { proc_ticks: 30, total_ticks: 1200, idle_ticks: 1000, rx: 5000, tx: 1000, at: at + Duration::from_secs(5) };
        let s = sample(&a, &b);
        assert!((s.cpu - 10.0).abs() < 1e-9);
        assert!((s.sys_cpu - 50.0).abs() < 1e-9);
        assert!((s.rx - 1000.0).abs() < 1e-9);
        assert!((s.tx - 200.0).abs() < 1e-9);
    }
}
