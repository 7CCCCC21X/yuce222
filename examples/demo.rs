//! 在本机起一个接着模拟交易所的控制台：看界面、跑浏览器操作测试用。不连任何外部服务，不花真钱。
//!
//! 用法：cargo run --example demo -- [端口] [倍速]
//! 管理员 admin / demo-password-1；只读口令 view-password-1。

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::life::Life;
use common::push::Push;
use common::rig::{env, Opts, Rig, NOON};
use preopen::notify::{LogRing, RingLayer};
use preopen::web::auth::hash_password;
use preopen::web::server::{serve, Web};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let port: u16 = args.first().and_then(|p| p.parse().ok()).unwrap_or(8787);
    let speed: f64 = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(20.0);
    let ring = Arc::new(LogRing::default());
    tracing_subscriber::registry().with(tracing_subscriber::EnvFilter::new("info")).with(RingLayer(ring.clone())).init();
    let (admin, viewer) = (hash_password("demo-password-1").unwrap(), hash_password("view-password-1").unwrap());
    let mut e = env(&[
        ("PREOPEN_MARKETS", "btc5,eth5,bnb5,btc,eth,btc1h,nvda,xau"),
        ("PREOPEN_LEVELS", "48x20,46x30"),
        ("PREOPEN_OWN_MARKETS", "btc"),
        ("PREOPEN_BTC_PRICE_CENTS", "47"),
        ("PREOPEN_US_HOURS", "23h"),
        ("PREOPEN_MAX_DAILY_LOSS_USD", "400"),
        ("PREOPEN_MAX_OPEN_USD", "3000"),
        ("LIVE_MAX_DAILY_LOSS_USD", "800"),
        ("LIVE_MAX_ORDER_USD", "200"),
        ("PREDICT_RATE_PER_MIN", "240"),
    ]);
    e.push(("WEB_PASSWORD_HASH", admin));
    e.push(("WEB_VIEWER_PASSWORD_HASH", viewer));
    let checked: preopen::config::Env = e.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    preopen::config::PreopenSettings::from_env(&checked, true).unwrap_or_else(|e| panic!("演示配置写错了：{e}"));
    let mut r = Rig::prepare(Opts { at: NOON, speed, lag_ms: 5_000, ahead_min: 90, env: e });
    // 三组模拟：模拟的盘口、成交、币安秒线
    r.sim.st.lock().floor_seed = 7;
    let push = r.rt.block_on(Push::start(r.sim.clone()));
    r.env.extend(push.env().into_iter().map(|(k, v)| (k.to_string(), v)));
    r.env.insert("LAB_DB".into(), r.dir.path().join("lab.sqlite3").display().to_string());
    r.env.insert("LAB_NODE".into(), "演示".into());
    r.start();
    r.sim.latency_us.store(1_500, std::sync::atomic::Ordering::Relaxed);
    *r.sim.limits.lock() = (500, 250, 40);
    let side = r.app().side().clone();
    let web = Web::new(r.app().control.clone(), ring, None);
    let at = side.block_on(serve(web, ([127, 0, 0, 1], port).into())).unwrap();
    println!("http://{at}");
    let mut life = Life::new(7, 3, 0);
    // 标准输入关掉就退出：测试脚本结束时不会留下进程
    let (quit, asked) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut line = String::new();
        while std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {}
        drop(quit);
    });
    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = asked.recv_timeout(Duration::from_millis(60)) {
        life.step(&r.sim);
    }
    r.stop();
}
