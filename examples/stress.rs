//! 压力和延迟测量：真实程序 + 本机模拟交易所，按真实时间跑。只在本机，不连任何外部服务。
//!
//! 用法：cargo run --release --example stress -- <场景> [张数]
//!   cancel N   先挂满约 N 张，再量零散到点和 800 张同一刻到点的撤单
//!   listing    29 张卡同时发布，量发现到双边挂上
//!   pause N    约 N 张挂单一次全部撤掉
//!   quiet S    挂满后静置 S 秒，看 CPU 和内存

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::rig::{env, Opts, Rig};
use preopen::metrics::Stage;
use preopen::util::time::Date;

const MIN: i64 = 60_000;

fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect();
    let n = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    (n(11) + n(12)) / 100.0
}

fn memory_mb() -> f64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    s.split_whitespace().nth(1).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) * 4096.0 / 1e6
}

fn table(r: &Rig, stages: &[Stage]) {
    println!("| 阶段 | 归属 | 次数 | P50 | P95 | P99 | P99.9 | 最大 |\n|---|---|--:|--:|--:|--:|--:|--:|");
    for s in stages {
        let x = r.eng().metrics.summary(*s);
        if x.count == 0 {
            continue;
        }
        let v = serde_json::to_value(&x).unwrap();
        let ms = |k: &str| v[k].as_f64().map_or("—".into(), |n| if n < 10.0 { format!("{n:.3}") } else { format!("{n:.1}") });
        println!("| {} | {} | {} | {} | {} | {} | {} | {} |", s.label(), v["kind"].as_str().unwrap_or(""), x.count, ms("p50"), ms("p95"), ms("p99"), ms("p999"), ms("max"));
    }
}

/// 三种 5 分钟卡铺满 24 小时；档数凑到约 n 张。
fn filled(n: usize, at: i64, more: &[(&'static str, &str)]) -> Rig {
    let levels = (n as f64 / (287.0 * 3.0 * 2.0)).ceil().max(1.0) as usize;
    let hours = ((n as f64 / (levels * 3 * 2) as f64 / 12.0) * 60.0).ceil() as i64;
    let ahead = hours.clamp(10, 1440);
    let ladder: Vec<String> = (1..levels).map(|i| format!("{}x10", 49 - i)).collect();
    let ladder = ladder.join(",");
    let ahead_text = ahead.to_string();
    let mut e = env(&[("PREOPEN_MARKETS", "btc5,eth5,bnb5"), ("PREOPEN_LEVELS", &ladder), ("LIVE_ORDERS_PAGE", "150"), ("CORE_THREADS", "2")]);
    e.push(("PREOPEN_AHEAD_MINUTES", ahead_text));
    e.extend(env(more));
    let r = Rig::new(Opts { at, speed: 1.0, lag_ms: 0, ahead_min: ahead, env: e });
    r.sim.latency_us.store(2_000, Ordering::Relaxed);
    let began = Instant::now();
    let want = n * 97 / 100;
    r.wait("挂满", 180, || r.sim.open().len() >= want);
    println!("挂满 {} 张（{levels} 档，提前 {ahead} 分钟）用 {:.1} 秒", r.sim.open().len(), began.elapsed().as_secs_f64());
    r
}

/// 2026-12-23 周三，某个 UTC 时刻。
fn utc(h: i64, m: i64, s: i64) -> i64 {
    Date::ymd(2026, 12, 23).utc_ms() + ((h * 60 + m) * 60 + s) * 1000
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let n: usize = args.get(1).and_then(|x| x.parse().ok()).unwrap_or(1000);
    match args.first().map(String::as_str) {
        Some("cancel") => cancel(n),
        Some("listing") => listing(),
        Some("pause") => pause(n),
        Some("quiet") => quiet(n as u64),
        _ => println!("场景：cancel N | listing | pause N | quiet 秒"),
    }
}

/// 约 n 张挂着时，到点撤单准不准、快不快。期间控制台查询、快照、结算都照常在跑。
fn cancel(n: usize) {
    let r = filled(n, utc(12, 0, 30), &[]);
    let e = r.eng();
    std::thread::sleep(Duration::from_secs(2));
    let mut far: Vec<u64> = {
        let st = e.lock();
        let mut rows: Vec<(i64, u64)> = st.book.active().map(|(id, p)| (p.start_ms, id)).collect();
        rows.sort_unstable();
        rows.into_iter().rev().map(|x| x.1).collect()
    };
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (me, end) = (e.clone(), stop.clone());
    let busy = std::thread::spawn(move || {
        // 相当于几个人同时开着控制台不停刷新
        while !end.load(Ordering::Relaxed) {
            let rows: Vec<_> = me.lock().book.iter().map(|x| x.1.clone()).collect();
            std::hint::black_box(rows.iter().map(|p| preopen::review::row(p, me.now())).count());
            std::hint::black_box(preopen::web::view::unplaced(&me).len());
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let (cpu, wall) = (cpu_seconds(), Instant::now());
    let from = e.now() + 500;
    let single = far.len().min(n / 4).min(400);
    {
        let mut st = e.lock();
        for i in 0..single {
            let id = far.pop().unwrap();
            st.book.edit(id, |p| p.cancel_ms = from + i as i64 * 50);
        }
    }
    e.bells.cancel.notify_one();
    r.until(from + single as i64 * 50 + 1_500);
    println!("\n零散到点 {single} 次（每 50 毫秒一场，两张），同时有控制台查询在跑：");
    table(&r, &[Stage::CancelTimer, Stage::CancelDrift, Stage::CancelAnswer, Stage::CancelDone]);
    // 同一刻到点 800 张：8 批并发
    r.sim.forget_seen();
    let at = e.now() + 1_500;
    let many: Vec<u64> = far.iter().rev().take(400).copied().collect();
    {
        let mut st = e.lock();
        for id in &many {
            st.book.edit(*id, |p| p.cancel_ms = at);
        }
    }
    e.bells.cancel.notify_one();
    r.until(at + 2_500);
    stop.store(true, Ordering::Relaxed);
    busy.join().unwrap();
    let seen = r.sim.seen("remove");
    let got: Vec<i64> = seen.iter().map(|s| s.at_us - at * 1000).collect();
    let done = { let st = e.lock(); many.iter().filter_map(|id| st.book.get(*id)).map(|p| p.cancel_done_ms - at).collect::<Vec<_>>() };
    println!("\n同一刻 {} 张：{} 个请求，交易所收到时比计划晚 {:.2}～{:.2} 毫秒，全部确认用了 {} 毫秒，没撤成 {} 档", seen.iter().map(|s| s.ids).sum::<usize>(), seen.len(),
        *got.iter().min().unwrap_or(&0) as f64 / 1000.0, *got.iter().max().unwrap_or(&0) as f64 / 1000.0, done.iter().max().unwrap_or(&0), done.iter().filter(|d| **d < 0).count());
    println!("期间 CPU {:.0}%（含模拟交易所和控制台查询），内存 {:.0} MB", (cpu_seconds() - cpu) / wall.elapsed().as_secs_f64() * 100.0, memory_mb());
    table(&r, &[Stage::Snapshot, Stage::DbCommit]);
}

/// 29 张卡同一刻发布（纽约 12 月 23 日 10:00 = 15:00 UTC 是整点，美股、黄金、加密都有场次）。
fn listing() {
    let mut e = env(&[("PREOPEN_MARKETS", "all"), ("PREOPEN_US_HOURS", "23h"), ("CORE_THREADS", "2"), ("PREOPEN_LEVELS", "48x10")]);
    e.push(("PREOPEN_AHEAD_MINUTES", "60".into()));
    let r = Rig::new(Opts { at: utc(14, 59, 40), speed: 1.0, lag_ms: 5_000, ahead_min: 60, env: e });
    r.sim.latency_us.store(2_000, Ordering::Relaxed);
    let start = utc(16, 0, 0);
    let listed = start - 60 * MIN + 5_000;
    r.until(listed - 200);
    let on = |r: &Rig, level: u32| r.pairs().iter().filter(|p| p.start_ms == start && p.level == level && p.placed_ms > 0).cloned().collect::<Vec<_>>();
    r.until(listed + 8_000);
    let first = on(&r, 0);
    let mut late: Vec<i64> = first.iter().map(|p| p.placed_ms - listed).collect();
    late.sort_unstable();
    println!("同一刻发布 {} 场，第一档全部挂上：发布后 {}～{} 毫秒；第 2 档 {} 场", first.len(), late.first().unwrap_or(&0), late.last().unwrap_or(&0), on(&r, 1).len());
    table(&r, &[Stage::Publish, Stage::ListingRead, Stage::Verify, Stage::Risk, Stage::Build, Stage::Sign, Stage::Persist, Stage::PlaceQueue, Stage::PlaceWire, Stage::LocalPlace, Stage::PlaceAnswer, Stage::SeenToPlaced]);
    println!("内存 {:.0} MB", memory_mb());
}

/// 一次全部撤掉。
fn pause(n: usize) {
    let r = filled(n, utc(12, 0, 30), &[]);
    let had = r.sim.open().len();
    let began = Instant::now();
    let said = r.block(r.app().control.pause("压力测试"));
    let asked = began.elapsed();
    r.wait("全部撤掉", 60, || r.sim.open().is_empty());
    println!("{had} 张：命令 {:.2} 秒返回，全部撤完 {:.2} 秒，{} 个撤单请求。{said}", asked.as_secs_f64(), began.elapsed().as_secs_f64(), r.sim.seen("remove").len());
}

/// 挂满以后什么都不发生时的开销。
fn quiet(secs: u64) {
    let n: usize = std::env::args().nth(3).and_then(|x| x.parse().ok()).unwrap_or(10_000);
    let r = filled(n, utc(12, 0, 30), &[]);
    std::thread::sleep(Duration::from_secs(5));
    let (cpu, mem, t) = (cpu_seconds(), memory_mb(), Instant::now());
    std::thread::sleep(Duration::from_secs(secs));
    println!("{} 张挂着，{secs} 秒：CPU 平均 {:.1}%（含模拟交易所），内存 {mem:.0} → {:.0} MB，任务 {} 个", r.sim.open().len(), (cpu_seconds() - cpu) / t.elapsed().as_secs_f64() * 100.0, memory_mb(), r.eng().tasks_running());
}
