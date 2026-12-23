//! 端到端：真实的程序接在本机模拟交易所上。
mod common;

use common::rig::{env, Opts, Rig, NOON};
use preopen::order::pair::Phase;

const MIN: i64 = 60_000;

#[test]
fn a_window_from_listing_to_settlement() {
    let r = Rig::new(Opts::default());
    let start = NOON + 30 * MIN;
    let slug = format!("btc-updown-5m-{}", start / 1000);
    r.wait("新场次两边挂上", 10, || r.pair(&slug).is_some_and(|p| p.placed_ms > 0));
    let p = r.pair(&slug).unwrap();
    assert_eq!(p.phase, Phase::Active);
    // 先结算更近的一场
    let near = NOON + 10 * MIN;
    let near_slug = format!("btc-updown-5m-{}", near / 1000);
    r.wait("旧场次也补挂上", 10, || r.pair(&near_slug).is_some_and(|p| p.placed_ms > 0));
    r.sim.fill(&near_slug, 1, 10);
    r.wait("到点撤单", 60, || r.pair(&near_slug).is_some_and(|p| p.phase != Phase::Active));
    let removes = r.sim.seen("remove");
    let late = removes.iter().map(|s| s.at_us - (near - 20_000) * 1000).filter(|d| *d >= 0).min().unwrap();
    assert!(late < 2_000_000, "撤单请求晚了 {late} 微秒（模拟时间）");
    r.until(near + 5 * MIN);
    r.sim.resolve(&near_slug, 1);
    r.wait("按官方结果结算", 60, || r.pair(&near_slug).is_some_and(|p| p.accounted));
    let p = r.pair(&near_slug).unwrap();
    assert_eq!(p.pnl.to_string(), "5.10", "{p:?}");
    r.eng().lock().book.audit().unwrap();
    assert_eq!(r.sim.st.lock().duplicates, 0);
    let _ = env(&[]);
}
