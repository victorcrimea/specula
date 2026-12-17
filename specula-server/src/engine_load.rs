//! What each engine costs the host: load-style CPU averages and RSS, read
//! from /proc.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const WINDOWS: [f64; 3] = [60.0, 300.0, 900.0];

struct Averages {
    cpu: Duration,
    at: Instant,
    loads: [f64; 3],
}

static LOADS: LazyLock<Mutex<HashMap<u32, Averages>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The CPU time of every thread of a process, dead ones included: the
/// schedstat file counts only the main thread.
pub fn cpu(pid: u32) -> Option<Duration> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The comm field may hold spaces or parentheses, so count from the last
    // closing one; the first token after it is field 3 (state).
    let rest = &text[text.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    // USER_HZ is fixed at 100 in the Linux userspace ABI, whatever the
    // kernel's own tick rate, so no sysconf call is needed.
    Some(Duration::from_millis((utime + stime) * 10))
}

pub fn rss(pid: u32) -> Option<i64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = text.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kib: i64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

pub fn track(pid: u32) {
    LOADS.lock().unwrap().insert(
        pid,
        Averages {
            cpu: cpu(pid).unwrap_or_default(),
            at: Instant::now(),
            loads: [0.0; 3],
        },
    );
}

pub fn untrack(pid: u32) {
    LOADS.lock().unwrap().remove(&pid);
}

fn sample() {
    let now = Instant::now();
    for (pid, averages) in LOADS.lock().unwrap().iter_mut() {
        let Some(used) = cpu(*pid) else {
            continue;
        };
        let dt = now.saturating_duration_since(averages.at).as_secs_f64();
        if dt <= 0.0 {
            continue;
        }
        let busy = used.saturating_sub(averages.cpu).as_secs_f64() / dt;
        for (load, window) in averages.loads.iter_mut().zip(WINDOWS) {
            let decay = (-dt / window).exp();
            *load = *load * decay + busy * (1.0 - decay);
        }
        averages.cpu = used;
        averages.at = now;
    }
}

pub fn sample_forever() -> ! {
    loop {
        std::thread::sleep(SAMPLE_INTERVAL);
        sample();
    }
}

pub fn load(pid: u32) -> Option<[f64; 3]> {
    LOADS.lock().unwrap().get(&pid).map(|found| found.loads)
}
