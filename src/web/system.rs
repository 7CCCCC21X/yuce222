//! 进程和服务器的状况：CPU、内存、磁盘、网络。

use std::sync::atomic::Ordering;
use std::time::Instant;

use parking_lot::Mutex;
use serde::Serialize;

use crate::network::conn::{TOTAL_RX, TOTAL_TX};

#[derive(Clone, Debug, Default, Serialize)]
pub struct System {
    /// 本进程占用（100 = 一个核）。
    pub cpu: f64,
    /// 整机占用，百分比。
    pub host_cpu: f64,
    pub cores: usize,
    pub load: f64,
    pub memory_mb: f64,
    pub host_memory_used: f64,
    pub host_memory_mb: f64,
    pub disk_free_gb: f64,
    pub disk_used: f64,
    pub rx_kbps: f64,
    pub tx_kbps: f64,
    pub rx_mb: f64,
    pub tx_mb: f64,
    pub threads: usize,
    pub uptime_s: u64,
}

struct Last {
    at: Instant,
    own: f64,
    busy: f64,
    whole: f64,
    rx: u64,
    tx: u64,
}

pub struct Probe {
    last: Mutex<Option<Last>>,
    now: Mutex<System>,
    started: Instant,
}

impl Default for Probe {
    fn default() -> Probe {
        Probe { last: Mutex::default(), now: Mutex::default(), started: Instant::now() }
    }
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// 本进程用掉的 CPU 秒数。
fn own_cpu() -> f64 {
    let stat = read("/proc/self/stat");
    let f: Vec<&str> = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect();
    let n = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    (n(11) + n(12)) / 100.0
}

fn host_cpu() -> (f64, f64) {
    let stat = read("/proc/stat");
    let n: Vec<f64> = stat.lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let whole: f64 = n.iter().sum();
    (whole - n.get(3).unwrap_or(&0.0) - n.get(4).unwrap_or(&0.0), whole)
}

fn meminfo(key: &str) -> f64 {
    read("/proc/meminfo").lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok()).unwrap_or(0.0)
        / 1024.0
}

/// 要在 `dir` 那块盘上再写这么多字节：写完还得给实盘账本留 1 GB。
pub fn room_for(dir: &std::path::Path, bytes: u64) -> Result<(), String> {
    let free = disk(dir).map_or(f64::MAX, |d| d.0);
    if free < 1.0 + bytes as f64 / 1e9 {
        return Err(format!("磁盘只剩 {free:.1} GB，放不下"));
    }
    Ok(())
}

/// （剩余 GB, 已用百分比）。
pub fn disk(path: &std::path::Path) -> Option<(f64, f64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: 路径是有效的 C 字符串，结果写进栈上的结构。
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return None;
        }
        s
    };
    let unit = s.f_frsize as f64;
    let (whole, free) = (s.f_blocks as f64 * unit, s.f_bavail as f64 * unit);
    Some((free / 1e9, if whole > 0.0 { (1.0 - free / whole) * 100.0 } else { 0.0 }))
}

impl Probe {
    /// 量一次（每两秒由后台调用）。
    pub fn sample(&self, data: &std::path::Path) {
        let (own, (busy, whole), at) = (own_cpu(), host_cpu(), Instant::now());
        let (rx, tx) = (TOTAL_RX.load(Ordering::Relaxed), TOTAL_TX.load(Ordering::Relaxed));
        let mut s = self.now.lock().clone();
        if let Some(l) = self.last.lock().as_ref() {
            let secs = (at - l.at).as_secs_f64().max(0.001);
            s.cpu = ((own - l.own) / secs * 100.0).max(0.0);
            s.host_cpu = if whole > l.whole { (busy - l.busy) / (whole - l.whole) * 100.0 } else { s.host_cpu };
            s.rx_kbps = (rx - l.rx) as f64 / 1024.0 / secs;
            s.tx_kbps = (tx - l.tx) as f64 / 1024.0 / secs;
        }
        *self.last.lock() = Some(Last { at, own, busy, whole, rx, tx });
        s.cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        s.load = read("/proc/loadavg").split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
        s.memory_mb = read("/proc/self/statm").split_whitespace().nth(1).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) * 4096.0 / 1e6;
        let (total, free) = (meminfo("MemTotal"), meminfo("MemAvailable"));
        (s.host_memory_mb, s.host_memory_used) = (total, if total > 0.0 { (1.0 - free / total) * 100.0 } else { 0.0 });
        if let Some((free, used)) = disk(data) {
            (s.disk_free_gb, s.disk_used) = (free, used);
        }
        (s.rx_mb, s.tx_mb) = (rx as f64 / 1e6, tx as f64 / 1e6);
        s.threads = read("/proc/self/status").lines().find_map(|l| l.strip_prefix("Threads:")?.trim().parse().ok()).unwrap_or(0);
        s.uptime_s = self.started.elapsed().as_secs();
        *self.now.lock() = s;
    }

    pub fn read(&self) -> System {
        self.now.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_are_sane() {
        let p = Probe::default();
        p.sample(std::path::Path::new("/"));
        let until = Instant::now() + std::time::Duration::from_millis(60);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
        p.sample(std::path::Path::new("/"));
        let s = p.read();
        assert!(s.memory_mb > 1.0 && s.host_memory_mb > 100.0 && s.cores >= 1 && s.disk_free_gb > 0.0);
        assert!((0.0..=100.0).contains(&s.host_cpu) && s.cpu >= 0.0);
    }
}
