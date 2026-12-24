//! 端到端：真实的程序接在本机模拟交易所上，走真签名、真连接、真落盘。
mod common;

use common::rig::{env, Opts, Rig, NOON};
use common::sim::Fault;
use preopen::order::pair::{LegState, Phase, Side};

const MIN: i64 = 60_000;

fn slug(start: i64) -> String {
    format!("btc-updown-5m-{}", start / 1000)
}

/// 盯住一场：10 分钟后开场的那场，启动后半分钟发布（机器忙的时候启动也要一会儿）。
fn one(extra: &[(&'static str, &str)]) -> (Opts, String, i64) {
    let start = NOON + 10 * MIN;
    let mut e = env(&[("PREOPEN_AHEAD_MINUTES", "10")]);
    e.extend(env(extra));
    (Opts { at: NOON - 27_000, speed: 60.0, lag_ms: 3_000, ahead_min: 10, env: e }, slug(start), start)
}

fn placed(r: &Rig, s: &str) -> bool {
    r.pair(s).is_some_and(|p| p.placed_ms > 0)
}

#[test]
fn a_window_from_listing_to_settlement() {
    let (o, s, start) = one(&[]);
    let r = Rig::new(o);
    r.wait("新场次两边挂上", 10, || placed(&r, &s));
    let p = r.pair(&s).unwrap();
    assert!(p.fresh && p.miss_ms > 0 && p.phase == Phase::Active, "抓到了发布时刻");
    r.sim.fill(&s, 1, 10);
    r.wait("到点撤单", 30, || r.pair(&s).is_some_and(|p| p.phase != Phase::Active));
    r.wait("盘口上没有单了", 10, || r.sim.open_on(&s).is_empty());
    r.until(start + 5 * MIN);
    r.sim.resolve(&s, 1);
    r.wait("按官方结果结算", 30, || r.pair(&s).is_some_and(|p| p.accounted));
    assert_eq!(r.pair(&s).unwrap().pnl.to_string(), "5.10");
    r.eng().lock().book.audit().unwrap();
    assert_eq!(r.sim.st.lock().duplicates, 0);
}

#[test]
fn every_card_listed_together_is_placed_at_once() {
    // 整点：全部加密卡的 5 分钟、15 分钟、小时场同时发布
    let start = NOON + 60 * MIN;
    let mut o = Opts { at: NOON - 2_000, speed: 10.0, lag_ms: 3_000, ahead_min: 60, env: vec![] };
    o.env = env(&[("PREOPEN_MARKETS", "btc,eth,bnb,btc5,eth5,bnb5,btc1h,eth1h,bnb1h"), ("PREOPEN_LEVELS", "48x10,47x10")]);
    let r = Rig::new(o);
    let mine = |r: &Rig| r.pairs().into_iter().filter(|p| p.start_ms == start && p.level == 0 && p.placed_ms > 0).count();
    r.wait("九张卡的第一档都挂上", 20, || mine(&r) == 9);
    let first: Vec<i64> = r.pairs().iter().filter(|p| p.start_ms == start && p.level == 0).map(|p| p.placed_ms).collect();
    let spread = first.iter().max().unwrap() - first.iter().min().unwrap();
    assert!(spread < 5_000, "第一档前后差 {spread} 毫秒（模拟时间，10 倍速）");
    r.wait("更深的档随后挂上", 20, || r.pairs().iter().filter(|p| p.start_ms == start && p.placed_ms > 0).count() == 27);
    let st = r.sim.st.lock();
    let tokens: std::collections::HashSet<_> = st.orders.values().map(|o| (o.token.clone(), o.maker)).collect();
    assert_eq!((tokens.len(), st.duplicates), (st.orders.len(), 0), "同一边同一价位只挂一张");
}

#[test]
fn one_side_refused_takes_the_other_down() {
    let (o, s, _) = one(&[]);
    let r = Rig::prepare(o);
    r.sim.fault_on(&s, Fault::Status(400, "create_order_post_only_would_cross"), 1);
    let mut r = r;
    r.start();
    r.wait("一边被拒，另一边撤掉", 20, || r.pair(&s).is_some_and(|p| p.phase != Phase::Active) && r.sim.open_on(&s).is_empty());
    let p = r.pair(&s).unwrap();
    assert!(p.legs().any(|(_, l)| l.state == LegState::Rejected) && p.refused_ms > 0 && !p.free);
    r.pass(3 * MIN);
    assert_eq!(r.sim.orders_on(&s).len(), 1, "被拒的 10 分钟内不再试");
}

#[test]
fn a_lost_answer_is_looked_up_never_resent() {
    let (o, s, _) = one(&[]);
    let mut r = Rig::prepare(o);
    r.sim.fault_on(&s, Fault::Lost, 1); // 收下了，应答丢了
    r.start();
    r.wait("超时后记为结果未知，再按哈希找到并撤掉", 30, || {
        r.pair(&s).is_some_and(|p| p.phase != Phase::Active && p.legs().all(|(_, l)| !l.id.is_empty() && l.state.terminal()))
    });
    assert!(r.sim.open_on(&s).is_empty());
    assert_eq!((r.sim.orders_on(&s).len(), r.sim.st.lock().duplicates), (2, 0), "没有重发、没有第三张单");
}

#[test]
fn an_order_that_never_arrived_frees_its_money_only_after_the_window() {
    let (o, s, start) = one(&[]);
    let mut r = Rig::prepare(o);
    r.sim.fault_on(&s, Fault::Silent, 1);
    r.start();
    r.wait("一边结果未知", 30, || r.pair(&s).is_some_and(|p| p.legs().any(|(_, l)| l.state == LegState::Unknown)));
    r.until(start + 10 * MIN);
    let p = r.pair(&s).unwrap();
    assert!(!p.accounted && p.legs().any(|(_, l)| l.state == LegState::Unknown), "开场 15 分钟内一直占着钱");
    r.wait("过了 15 分钟才认定从未下成", 30, || r.pair(&s).is_some_and(|p| p.accounted));
    assert!(r.pair(&s).unwrap().legs().any(|(_, l)| l.state == LegState::NotFound));
}

#[test]
fn a_fill_that_shows_late_is_still_booked() {
    let (o, s, start) = one(&[]);
    let r = Rig::new(o);
    r.wait("挂上", 10, || placed(&r, &s));
    // 撤单前一秒成交 4 份，但订单记录 40 秒后才显示
    r.until(start - 21_000);
    {
        let mut st = r.sim.st.lock();
        let hide = r.clock.now_ms() + 40_000;
        let up = r.pair(&s).unwrap().up.as_ref().unwrap().hash.to_string();
        let o = st.orders.get_mut(&up).unwrap();
        (o.filled, o.hidden_until) = (4 * common::sim::E18, hide);
    }
    r.until(start + 5 * MIN);
    r.sim.resolve(&s, 2);
    r.wait("结算", 30, || r.pair(&s).is_some_and(|p| p.accounted));
    assert_eq!(r.pair(&s).unwrap().pnl.to_string(), "-1.96");
}

#[test]
fn refusals_and_errors_never_leave_an_order_behind() {
    // 限流、5xx、断线轮番来，最后盘口上什么都不剩，账也平
    let (o, s, start) = one(&[("PREOPEN_LEVELS", "48x10,47x10,46x10")]);
    let r = Rig::new(o);
    r.wait("四档都挂上", 20, || r.pairs().iter().filter(|p| *p.window == s && p.placed_ms > 0).count() == 4);
    r.until(start - 21_000);
    for f in [Fault::Status(502, "bad_gateway"), Fault::Silent, Fault::Status(500, "internal_server_error")] {
        r.sim.fault("remove", f, 1);
    }
    r.sim.fault("order", Fault::Status(503, "service_unavailable"), 5);
    r.wait("签名到期前全部撤掉", 20, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 9_000, "是撤掉的，不是等到期的");
    r.wait("这一场全部结清", 30, || r.pairs().iter().filter(|p| *p.window == s).all(|p| p.accounted));
    r.eng().lock().book.audit().unwrap();
}

#[test]
fn a_rate_limit_holds_new_orders_but_not_the_cancel() {
    let (o, s, start) = one(&[]);
    let r = Rig::new(o);
    r.wait("挂上", 10, || placed(&r, &s));
    // 读接口被限流：撤单照发
    r.until(start - 30_000);
    r.sim.fault("orders", Fault::Status(429, "too_many_requests"), 3);
    r.wait("快照被限流", 10, || r.eng().hold().is_some());
    r.wait("撤单照常", 10, || r.sim.open_on(&s).is_empty());
    let late = r.sim.seen("remove").iter().map(|x| x.at_us / 1000 - (start - 20_000)).filter(|d| *d >= 0).min().unwrap();
    assert!((0..1_500).contains(&late), "晚了 {late} 毫秒（60 倍速）");
}

#[test]
fn a_crash_loses_nothing() {
    let (o, s, start) = one(&[("PREOPEN_LEVELS", "48x10")]);
    let mut r = Rig::new(o);
    r.wait("两档都挂上", 20, || r.pairs().iter().filter(|p| *p.window == s && p.placed_ms > 0).count() == 2);
    r.wait("落盘", 10, || r.eng().store.backlog() == 0); // 还没落盘就崩溃的另有测试：重启后撤掉核对
    let before: Vec<_> = r.sim.open_on(&s).iter().map(|o| o.hash.clone()).collect();
    r.sim.fill(&s, 2, 3);
    r.crash();
    r.start();
    r.wait("重启后读到停机期间的成交", 20, || {
        r.pair(&s).is_some_and(|p| p.down.as_ref().unwrap().filled.0 == 3 * common::sim::E18)
    });
    let after: Vec<_> = r.sim.open_on(&s).iter().map(|o| o.hash.clone()).collect();
    assert_eq!((after.len(), r.sim.orders_on(&s).len()), (before.len(), 4), "原单都留着，没有重挂");
    r.wait("到点照撤", 30, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 9_000);
}

#[test]
fn a_crash_between_saving_and_sending() {
    // 记录落盘了、请求没发出去就崩溃：重启后按哈希核对，不重发，撤单时间前后都不留单
    let (o, s, _) = one(&[]);
    let mut r = Rig::prepare(o);
    r.sim.fault_on(&s, Fault::Silent, 2);
    r.start();
    r.wait("已落盘、正在发", 20, || r.pair(&s).is_some_and(|p| p.legs().all(|(_, l)| l.state == LegState::Placing)));
    r.crash();
    r.start();
    r.wait("重启后转为撤单核对", 10, || r.pair(&s).is_some_and(|p| p.phase != Phase::Active));
    assert_eq!(r.sim.orders_on(&s).len(), 0);
    r.pass(30_000);
    assert!(r.sim.orders_on(&s).is_empty(), "结果弄清之前不重挂");
}

#[test]
fn a_ledger_that_cannot_be_written_stops_new_orders_only() {
    let (o, s, start) = one(&[]);
    let r = Rig::new(o);
    r.wait("挂上", 10, || placed(&r, &s));
    r.eng().store.break_writes(true);
    r.eng().store.set("x", None);
    r.wait("写不进时不挂新的", 10, || r.eng().hold().is_some_and(|w| w.contains("账本写不进")));
    r.wait("撤单照常", 30, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 9_000);
    let placed_then = r.sim.orders().len();
    r.pass(2 * MIN);
    assert_eq!(r.sim.orders().len(), placed_then);
    r.eng().store.break_writes(false);
    r.wait("恢复后自动补记", 30, || !r.eng().store.is_failing() && r.eng().store.backlog() == 0);
    r.wait("接着挂新的", 60, || r.sim.orders().len() > placed_then);
}

#[test]
fn the_new_protocol_works_the_same() {
    let (o, s, start) = one(&[("PREOPEN_PREDICT_PROTOCOL", "on")]);
    let mut r = Rig::prepare(o);
    r.sim.st.lock().v2_cards = vec![preopen::market::CardId::of_key("BTC-5M").unwrap()];
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    assert!(r.pair(&s).unwrap().v2 && r.sim.open_on(&s).iter().all(|o| o.v2));
    r.sim.st.lock().pending_first = 1; // 第一次撤单只回“已受理”
    r.wait("待确认的接着催，直到确认撤掉", 30, || r.pair(&s).is_some_and(|p| p.legs().all(|(_, l)| l.state.terminal())));
    assert!(r.clock.now_ms() < start - 8_000 && r.sim.open_on(&s).is_empty());
}

#[test]
fn an_order_dropped_by_the_exchange_takes_the_other_side_down() {
    let (o, s, _) = one(&[]);
    let r = Rig::new(o);
    r.wait("挂上", 10, || placed(&r, &s));
    {
        let mut st = r.sim.st.lock();
        let up = r.pair(&s).unwrap().up.as_ref().unwrap().hash.to_string();
        let o = st.orders.get_mut(&up).unwrap();
        (o.status, o.reason) = ("INVALIDATED".into(), "post only would cross".into());
    }
    r.wait("另一边撤掉", 20, || r.sim.open_on(&s).is_empty());
    let p = r.pair(&s).unwrap();
    assert!(p.leg(Side::Up).unwrap().refused && p.reason.contains("一边未成交即结束"), "{p:?}");
}

#[test]
fn a_market_closed_early_is_withdrawn() {
    let (o, s, _) = one(&[]);
    let r = Rig::new(o);
    r.wait("挂上", 10, || placed(&r, &s));
    r.sim.set_market(&s, "PAUSED", "OPEN");
    r.wait("撤掉", 30, || r.sim.open_on(&s).is_empty());
    assert!(r.pair(&s).unwrap().reason.contains("市场状态 PAUSED"));
}
