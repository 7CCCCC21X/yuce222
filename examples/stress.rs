//! 压力和延迟测量：真实程序 + 本机模拟交易所，按真实时间跑。只在本机，不连任何外部服务。
//!
//! 用法：cargo run --release --example stress -- <场景> [张数]
//!   cancel N   先挂满约 N 张，再量零散到点和 800 张同一刻到点的撤单
//!   sparse N   约 N 张挂着、按官方限额，每 2.5 秒才到点一场（平时撤单就是这样：之前连接都闲着）
//!   listing    全部卡同时发布，按官方限额，量发布到双边挂上：先用一个 App 的 Key，再用两个
//!   pause N    约 N 张挂单一次全部撤掉，先不限额、再按官方限额
//!   quiet S    挂满后静置 S 秒，看 CPU 和内存
//!   locks N    约 N 张挂着时，抢账本那把锁最久要等多久：平时、改档位表、全部撤掉
//!   ledger 文件   跑一小会儿，把账本存成文件（给原项目的代码读，验证能退回去）
//!   soak S [倍速] [种子]   加速长跑 S 秒：随机成交、随机故障、中途杀进程，结束时逐单核对
//!   lab S [倍速] [种子]    三组模拟加速长跑 S 秒：随机断线、接口出错、中途杀进程，结束时和模拟交易所逐笔核对、用 Python 重算
//! 前面加 WITH_LAB=1：三组模拟同时开着，看它对撤单有没有影响

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::bench::Bench;
use common::life::{audit_calm, Dice, Life};
use common::push::Push;
use common::rig::{env, Opts, Rig, NOON};
use common::sim::Fault;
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
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |",
            s.label(),
            v["kind"].as_str().unwrap_or(""),
            x.count,
            ms("p50"),
            ms("p95"),
            ms("p99"),
            ms("p999"),
            ms("max")
        );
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
    let mut e =
        env(&[("PREOPEN_MARKETS", "btc5,eth5,bnb5"), ("PREOPEN_LEVELS", &ladder), ("LIVE_ORDERS_PAGE", "150"), ("CORE_THREADS", "2")]);
    e.push(("PREOPEN_AHEAD_MINUTES", ahead_text));
    e.extend(env(more));
    let mut r = Rig::prepare(Opts { at, speed: 1.0, lag_ms: 0, ahead_min: ahead, env: e });
    *r.sim.limits.lock() = LOOSE;
    r.sim.latency_us.store(2_000, Ordering::Relaxed);
    if std::env::var_os("WITH_LAB").is_some() {
        r.sim.st.lock().floor_seed = 11;
        let push = r.rt.block_on(Push::start(r.sim.clone()));
        r.env.extend(push.env().into_iter().map(|(k, v)| (k.to_string(), v)));
        r.env.insert("LAB_DB".into(), r.dir.path().join("lab.sqlite3").display().to_string());
    }
    r.start();
    if std::env::var_os("WITH_LAB").is_some() {
        r.wait("模拟跑起来", 60, || {
            r.eng().lab.session().is_some_and(|s| s.st.lock().rounds.len() > 10 && s.st.lock().avg.read().is_some())
        });
        println!("三组模拟同时开着：盯着 {} 场", r.eng().lab.session().unwrap().st.lock().rounds.len());
    }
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
        Some("sparse") => sparse(n),
        Some("listing") => {
            listing(false);
            listing(true);
        }
        Some("pause") => {
            pause(n, false);
            pause(n, true);
        }
        Some("quiet") => quiet(n as u64),
        Some("locks") => locks(n),
        Some("ledger") => ledger(args.get(1).expect("写上文件名")),
        Some("soak") => {
            let num = |i: usize, d: u64| args.get(i).and_then(|x| x.parse().ok()).unwrap_or(d);
            soak(n as u64, num(2, 200) as f64, num(3, 1));
        }
        Some("lab") => {
            let num = |i: usize, d: u64| args.get(i).and_then(|x| x.parse().ok()).unwrap_or(d);
            lab(n as u64, num(2, 60) as f64, num(3, 1));
        }
        _ => println!("场景：cancel N | sparse N | listing | pause N | quiet 秒 | locks N | soak 秒 [倍速] [种子] | lab 秒 [倍速] [种子]"),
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
            rows.iter().for_each(|p| drop(std::hint::black_box(preopen::review::row(p, me.now()))));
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
    let done = {
        let st = e.lock();
        many.iter().filter_map(|id| st.book.get(*id)).map(|p| p.cancel_done_ms - at).collect::<Vec<_>>()
    };
    println!(
        "\n同一刻 {} 张：{} 个请求，交易所收到时比计划晚 {:.2}～{:.2} 毫秒，全部确认用了 {} 毫秒，没撤成 {} 档",
        seen.iter().map(|s| s.ids).sum::<usize>(),
        seen.len(),
        *got.iter().min().unwrap_or(&0) as f64 / 1000.0,
        *got.iter().max().unwrap_or(&0) as f64 / 1000.0,
        done.iter().max().unwrap_or(&0),
        done.iter().filter(|d| **d < 0).count()
    );
    println!(
        "期间 CPU {:.0}%（含模拟交易所和控制台查询），内存 {:.0} MB",
        (cpu_seconds() - cpu) / wall.elapsed().as_secs_f64() * 100.0,
        memory_mb()
    );
    table(&r, &[Stage::Snapshot, Stage::DbCommit]);
}

/// 全部卡同一刻发布，按官方限额（纽约 12 月 23 日 11:00 = 16:00 UTC 是整点，美股、黄金、加密都有场次；提前 6 小时，所以 10:00 UTC 发布）。
/// `spare`：另有一把备用 Key，来自另一个 App。
fn listing(spare: bool) {
    let mut e = env(&[
        ("PREOPEN_MARKETS", "all"),
        ("PREOPEN_US_HOURS", "23h"),
        ("CORE_THREADS", "2"),
        ("PREOPEN_LEVELS", "48x10"),
        ("LIVE_ORDERS_PAGE", "150"),
    ]);
    e.push(("PREOPEN_AHEAD_MINUTES", "360".into()));
    if spare {
        e.push(("PREOPEN_API_KEY", "key-of-one-app".into()));
        e.push(("PREOPEN_API_KEYS", "key-of-another-app".into()));
    }
    let mut r = Rig::prepare(Opts { at: utc(9, 58, 45), speed: 1.0, lag_ms: 5_000, ahead_min: 360, env: e });
    *r.sim.limits.lock() = LOOSE;
    r.sim.latency_us.store(2_000, Ordering::Relaxed);
    r.start();
    r.wait("已发布的都挂上", 60, || r.sim.open().len() > 2_000 && r.eng().queue.is_empty());
    let had = r.sim.open().len();
    official(&r);
    let start = utc(16, 0, 0);
    let listed = start - 360 * MIN + 5_000;
    r.until(listed - 1_000);
    r.sim.st.lock().limited = 0;
    let on = |r: &Rig, level: u32| {
        r.pairs().iter().filter(|p| p.start_ms == start && p.level == level && p.placed_ms > 0).cloned().collect::<Vec<_>>()
    };
    r.until(listed + 9_000);
    let first = on(&r, 0);
    let mut late: Vec<i64> = first.iter().map(|p| p.placed_ms - listed).collect();
    late.sort_unstable();
    let within = late.iter().filter(|x| **x < 700).count();
    println!("\n{}：已挂 {had} 张；同一刻发布 {} 场，第一档两边都挂上：发布后 {} 毫秒起，{within} 场在 {} 毫秒内，最后一场 {} 毫秒；第 2 档 {} 场；被限流 {} 次",
        if spare { "两个 App 的 Key" } else { "一个 App 的 Key" }, first.len(), late.first().unwrap_or(&0), late.get(within.saturating_sub(1)).unwrap_or(&0), late.last().unwrap_or(&0), on(&r, 1).len(), r.sim.st.lock().limited);
    println!("  各场：{late:?}");
    table(
        &r,
        &[
            Stage::Publish,
            Stage::ListingRead,
            Stage::Verify,
            Stage::Risk,
            Stage::Build,
            Stage::Sign,
            Stage::Persist,
            Stage::PlaceWire,
            Stage::LocalPlace,
            Stage::PlaceAnswer,
        ],
    );
    println!("内存 {:.0} MB", memory_mb());
}

/// 官方限额：每分钟 500 / 250 次，下单撤单合计每秒 40 次。
const OFFICIAL: (u32, u32, u32) = (500, 250, 40);
/// 等于不限：只为了很快挂满，或者单看程序自己的速度。
const LOOSE: (u32, u32, u32) = (10_000_000, 10_000_000, 1_000_000);

/// 挂满以后换成官方限额和程序的默认节拍，等一个新的分钟窗口开始。
fn official(r: &Rig) {
    *r.sim.limits.lock() = OFFICIAL;
    let usual = preopen::network::pacer::Limits { trading: 0, general: 0, auto: true, base: 220, others: 0 };
    r.eng().api.keys().iter().for_each(|k| k.budget.set_limits(usual));
    r.until((r.clock.now_ms() / MIN + 1) * MIN + 1_000);
    r.sim.st.lock().limited = 0;
    r.sim.forget_seen();
}

/// 平时的样子：一场一场到点，中间几秒什么都不发。
fn sparse(n: usize) {
    let r = filled(n, utc(12, 0, 30), &[]);
    let e = r.eng();
    r.wait("快照", 30, || e.hold().is_none());
    official(&r);
    // 一场 = 三张卡、每张卡全部档
    let mut windows: std::collections::BTreeMap<i64, Vec<u64>> = Default::default();
    for (id, p) in e.lock().book.active() {
        windows.entry(p.start_ms).or_default().push(id);
    }
    let from = e.now() + 1_500;
    let picked: Vec<Vec<u64>> = windows.into_values().rev().take(20).collect();
    let orders = picked[0].len() * 2;
    {
        let mut st = e.lock();
        for (i, ids) in picked.iter().enumerate() {
            for id in ids {
                st.book.edit(*id, |p| p.cancel_ms = from + i as i64 * 2_500);
            }
        }
    }
    e.bells.cancel.notify_one();
    r.until(from + 20 * 2_500 + 500);
    let seen = r.sim.seen("remove");
    let asked: Vec<String> = seen
        .iter()
        .map(|x| {
            format!(
                "{:.1}s×{}{}",
                (x.at_us / 1000 - from) as f64 / 1000.0,
                x.ids,
                if x.status == 200 { String::new() } else { format!("({})", x.status) }
            )
        })
        .collect();
    println!("\n交易所收到的撤单请求：{}；被限流 {} 次", asked.join(" "), r.sim.st.lock().limited);
    println!("每 2.5 秒到点一场（{orders} 张），共 20 场，按官方限额：");
    table(&r, &[Stage::CancelTimer, Stage::CancelDrift, Stage::CancelAnswer, Stage::CancelDone]);
}

/// 一次全部撤掉。
fn pause(n: usize, by_the_book: bool) {
    let r = filled(n, utc(12, 0, 30), &[]);
    if by_the_book {
        official(&r);
        std::thread::sleep(Duration::from_secs(5));
    }
    let had = r.sim.open().len();
    let began = Instant::now();
    let said = r.block(r.app().control.pause("压力测试"));
    let asked = began.elapsed();
    r.wait("全部撤掉", 90, || r.sim.open().is_empty());
    println!(
        "{}：{had} 张，命令 {:.2} 秒返回，全部撤完 {:.2} 秒，{} 个撤单请求，被限流 {} 次。{said}",
        if by_the_book { "按官方限额" } else { "不限额" },
        asked.as_secs_f64(),
        began.elapsed().as_secs_f64(),
        r.sim.seen("remove").len(),
        r.sim.st.lock().limited
    );
}

/// 挂满以后什么都不发生时的开销。
fn quiet(secs: u64) {
    let n: usize = std::env::args().nth(3).and_then(|x| x.parse().ok()).unwrap_or(10_000);
    let r = filled(n, utc(12, 0, 30), &[]);
    std::thread::sleep(Duration::from_secs(5));
    let (cpu, mem, t) = (cpu_seconds(), memory_mb(), Instant::now());
    std::thread::sleep(Duration::from_secs(secs));
    println!(
        "{} 张挂着，{secs} 秒：CPU 平均 {:.1}%（含模拟交易所），内存 {mem:.0} → {:.0} MB，任务 {} 个",
        r.sim.open().len(),
        (cpu_seconds() - cpu) / t.elapsed().as_secs_f64() * 100.0,
        memory_mb(),
        r.eng().tasks_running()
    );
}

/// 另一个线程不停地去拿账本那把锁，量每次等多久：撤单线程要拿的就是它。
fn locks(n: usize) {
    let r = filled(n, utc(12, 0, 30), &[]);
    let e = r.eng();
    r.wait("快照", 30, || e.hold().is_none());
    let probe = |name: &str, f: &dyn Fn()| {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (me, end) = (e.clone(), stop.clone());
        let h = std::thread::spawn(move || {
            let mut waits = vec![];
            while !end.load(Ordering::Relaxed) {
                let t = Instant::now();
                drop(me.lock());
                waits.push(t.elapsed().as_nanos() as f64 / 1e6);
                std::thread::sleep(Duration::from_micros(100));
            }
            waits.sort_by(f64::total_cmp);
            waits
        });
        let t = Instant::now();
        f();
        stop.store(true, Ordering::Relaxed);
        let w = h.join().unwrap();
        let at = |q: f64| w[((w.len() - 1) as f64 * q) as usize];
        println!(
            "| {name} | {:.2} | {} | {:.4} | {:.3} | {:.3} | {:.3} |",
            t.elapsed().as_secs_f64(),
            w.len(),
            at(0.5),
            at(0.99),
            at(0.999),
            at(1.0)
        );
    };
    println!(
        "\n{} 张挂着，等锁的毫秒数：\n| 期间 | 秒 | 取锁次数 | P50 | P99 | P99.9 | 最大 |\n|---|--:|--:|--:|--:|--:|--:|",
        r.sim.open().len()
    );
    probe("平时（扫描、快照、核对都在跑）", &|| std::thread::sleep(Duration::from_secs(12)));
    let ladder: Vec<String> = e.live().config.preopen.levels.iter().skip(2).map(|l| format!("{}x{}", l.price.0, l.shares)).collect();
    let change = [("PREOPEN_LEVELS".to_string(), Some(ladder.join(",")))].into();
    probe("删掉第 2 档，后面的全部换档", &|| {
        r.block(r.app().control.apply(&change, "压力测试")).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    probe("一次全部撤掉", &|| {
        let _ = r.block(r.app().control.pause("压力测试"));
    });
}

/// 写一份有挂着的、撤掉的、成交的、结清的账本。
fn ledger(to: &str) {
    let e = env(&[("PREOPEN_MARKETS", "btc5,eth5"), ("PREOPEN_LEVELS", "48x20,47x30"), ("PREOPEN_AHEAD_MINUTES", "60")]);
    let mut r = Rig::new(Opts { at: NOON, speed: 120.0, lag_ms: 3_000, ahead_min: 60, env: e });
    let mut life = Life::new(3, 4, 0);
    r.wait("有结清的成交", 60, || {
        life.step(&r.sim);
        std::thread::sleep(Duration::from_millis(20));
        r.pairs().iter().filter(|p| p.accounted && p.filled_any()).count() >= 12
    });
    let now = r.clock.now_ms();
    r.stop();
    let _ = std::fs::remove_file(to);
    let from = rusqlite::Connection::open(r.dir.path().join("preopen.sqlite3")).unwrap();
    from.execute("VACUUM INTO ?1", [to]).unwrap();
    println!("{now}");
}

/// 加速长跑：随机成交和故障、中途被杀三次；最后停止新挂、等全部结清，逐单和交易所核对。
fn soak(secs: u64, speed: f64, seed: u64) {
    let e = env(&[
        ("PREOPEN_MARKETS", "btc5,eth5,bnb5,btc,eth,bnb"),
        ("PREOPEN_LEVELS", "48x10,47x10"),
        ("PREOPEN_AHEAD_MINUTES", "60"),
        ("LIVE_MAX_ORDER_USD", "100"),
    ]);
    let mut r = Rig::new(Opts { at: NOON, speed, lag_ms: 5_000, ahead_min: 60, env: e });
    r.sim.latency_us.store(1_000, Ordering::Relaxed);
    let mut life = Life::new(seed, 2, 150);
    let began = Instant::now();
    let (mut crashes, mut early) = (0, 0.0);
    let mut down: Vec<(i64, i64)> = vec![];
    while began.elapsed() < Duration::from_secs(secs) {
        life.step(&r.sim);
        std::thread::sleep(Duration::from_millis(40));
        let part = began.elapsed().as_secs_f64() / secs as f64;
        if crashes < 3 && part > 0.25 * (crashes + 1) as f64 {
            crashes += 1;
            if crashes == 1 {
                early = memory_mb();
            }
            let from = r.clock.now_ms();
            r.crash();
            r.start();
            r.wait("重启后读到第一份快照", 30, || r.eng().lock().gate.snap.done > 0);
            down.push((from, r.clock.now_ms()));
        }
    }
    let grown = memory_mb();
    r.sim.clear_faults();
    life.trouble = 0;
    // 停止新挂，等挂着的都到点、出结果、结清
    let calm = r.clock.now_ms();
    let _ = r.block(r.app().control.pause("长跑收尾"));
    let until = r.clock.now_ms() + 90 * MIN;
    while r.clock.now_ms() < until && r.pairs().iter().any(|p| !p.accounted) {
        life.step(&r.sim);
        std::thread::sleep(Duration::from_millis(40));
    }
    let a = audit_calm(&r, calm);
    let hours = (r.clock.now_ms() - NOON) as f64 / 3_600_000.0;
    let (markets, limited) = {
        let st = r.sim.st.lock();
        (st.markets.len(), st.limited)
    };
    let late = |q: f64| a.late.get(((a.late.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(0);
    println!(
        "长跑 {:.0} 秒，相当于 {hours:.1} 小时（{speed} 倍速，种子 {seed}）：{markets} 场市场、{} 张单、{} 张有成交、{} 次故障、{limited} 次限流、被杀 {crashes} 次、内部崩溃 {} 次",
        began.elapsed().as_secs_f64(),
        a.orders,
        a.filled,
        life.faults,
        r.eng().panics()
    );
    // 到期都没撤成的：正赶上进程被杀的（到期前十秒到重启完成），和别的
    let (killed, other): (Vec<_>, Vec<_>) =
        a.expired.iter().partition(|(_, t)| down.iter().any(|(from, to)| *t + 10_000 >= *from && *t <= *to));
    println!(
        "  到点撤掉 {} 张，交易所确认比计划晚：中位 {}、P99 {}、最大 {} 毫秒（模拟时间，含加速放大）",
        a.late.len(),
        late(0.5),
        late(0.99),
        late(1.0)
    );
    let took: Vec<i64> = down.iter().map(|(a, b)| (b - a) / 1000).collect();
    println!("  等到签名到期的 {} 张，其中 {} 张正赶上进程被杀（三次重启各用了 {took:?} 秒模拟时间）", a.expired.len(), killed.len());
    // 没赶上的每一刻：交易所那边收到了什么、碰上了哪些故障
    let mut moments: Vec<i64> = other.iter().map(|x| x.1).collect();
    moments.sort_unstable();
    moments.dedup();
    for at in moments {
        let st = r.sim.st.lock();
        let near = |t: i64| (-500..11_000).contains(&(t - at));
        let struck: Vec<String> = st
            .struck
            .iter()
            .filter(|x| near(x.0) && x.1.starts_with("remove"))
            .map(|x| format!("+{:.1} {:?}", (x.0 - at) as f64 / 1e3, x.2))
            .collect();
        let asked: Vec<String> = st
            .seen
            .iter()
            .filter(|x| near(x.at_us / 1000) && x.kind.starts_with("remove"))
            .map(|x| format!("+{:.1} {}张 {}", (x.at_us / 1000 - at) as f64 / 1e3, x.ids, x.status))
            .collect();
        println!(
            "    {} 没赶上 {} 张。撤单请求碰上的故障：{}。有应答的撤单请求：{}",
            preopen::util::time::hms(at),
            other.iter().filter(|x| x.1 == at).count(),
            struck.join("、"),
            asked.join("、")
        );
    }
    println!("  结清 {} 张，盈亏 {:.2}（和交易所记录一致）；没结清 {} 档；内存里的记录 {} 条；内存 {early:.0} → {grown:.0} MB（含模拟交易所的全部历史单）；任务 {} 个", a.settled, a.pnl, r.pairs().iter().filter(|p| !p.accounted).count(), r.pairs().len(), r.eng().tasks_running());
    if a.wrong.is_empty() {
        println!("  逐单核对：没有不一致");
    } else {
        println!("  ❌ 不一致 {} 处：", a.wrong.len());
        a.wrong.iter().take(20).for_each(|w| println!("    {w}"));
        std::process::exit(1);
    }
}

/// 三组模拟加速长跑：断线、接口出错、杀进程随机来；最后每一场都要和模拟交易所逐笔对得上，Python 重算也一致。
fn lab(secs: u64, speed: f64, seed: u64) {
    let mut b = Bench::prepare(speed, &[]);
    b.r.sim.st.lock().floor_seed = seed.wrapping_mul(7_919) + 3;
    b.r.start();
    let mut d = Dice::new(seed + 17);
    let (began, mut faults, mut cuts, mut kills, mut top) = (Instant::now(), 0, 0, 0, 0f64);
    let mut next = b.r.clock.now_ms() + 120_000;
    while began.elapsed().as_secs() < secs {
        let now = b.r.clock.now_ms();
        b.run_to(now + 1_000);
        if now < next {
            continue;
        }
        next = now + 20_000 + d.below(160_000) as i64;
        match d.below(12) {
            0..=3 => {
                let kind = ["matches", "book", "books", "category", "market"][d.below(5) as usize];
                let n = 1 + d.below(12) as usize;
                b.r.sim.fault(kind, [Fault::Status(503, "service_unavailable"), Fault::Lost, Fault::Cut][d.below(3) as usize].clone(), n);
                faults += n;
            }
            4..=6 => b.push.cut(Some(true), None),
            7..=8 => b.push.cut(None, Some(true)),
            9 => {
                if d.chance(500) {
                    b.r.restart();
                } else {
                    // 相当于断电：最多一分钟的东西没存
                    b.r.crash();
                    b.r.start();
                }
                kills += 1;
            }
            _ => {}
        }
        if d.chance(600) {
            cuts += 1;
            b.push.cut(Some(false), Some(false));
        }
        top = top.max(memory_mb());
    }
    b.push.cut(Some(false), Some(false));
    b.r.sim.clear_faults();
    b.run_to(b.r.clock.now_ms() + 15 * MIN);
    b.settle();
    println!(
        "\n跑了 {:.1} 小时（{speed} 倍速），接口故障 {faults} 次、恢复推送 {cuts} 次、杀进程或重启 {kills} 次；内存最多 {top:.0} MB；断线记录 {} 条",
        (b.r.clock.now_ms() - NOON) as f64 / 3_600_000.0,
        b.count("SELECT COUNT(*) FROM links WHERE kind <> 'start'")
    );
    let minutes = (b.r.clock.now_ms() - NOON) as f64 / 60_000.0;
    let per = |kinds: &[&str]| kinds.iter().map(|k| b.r.sim.seen(k).len()).sum::<usize>() as f64 / minutes;
    println!(
        "平均每分钟读 Predict {:.1} 次：Trading 类 {:.1}（成交、单场盘口），General 类 {:.1}（场次、批量盘口、结果）",
        per(&["matches", "book", "books", "category", "market", "series"]),
        per(&["matches", "book"]),
        per(&["books", "category", "market", "series"])
    );
    println!("{}", b.recheck());
    println!("和模拟交易所逐笔核对 {} 处，全部一致", b.against_the_floor());
    b.no_orders();
    let gone = b.count("SELECT COUNT(*) FROM rounds WHERE result IS NULL");
    println!(
        "结清 {} 场，作废 {gone} 场，收尾时发现漏读过的 {} 场",
        b.count("SELECT COUNT(*) FROM rounds"),
        b.count("SELECT COUNT(*) FROM rounds WHERE missed > 0")
    );
}
