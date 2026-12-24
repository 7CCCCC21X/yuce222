//! 端到端：原项目历次审计里出过问题的角落，逐个在模拟交易所上重演。
mod common;

use common::rig::{env, Opts, Rig, NOON};
use common::sim::{Fault, E18};
use preopen::control::Changes;
use preopen::market::CardId;
use preopen::order::pair::{LegState, Phase, Side};
use preopen::risk::halt::Quote;

const MIN: i64 = 60_000;

fn slug(start: i64) -> String {
    format!("btc-updown-5m-{}", start / 1000)
}

/// 盯住 10 分钟后开场的那一场，启动后 1 秒发布。
fn one(speed: f64, extra: &[(&'static str, &str)]) -> (Rig, String, i64) {
    let start = NOON + 10 * MIN;
    let mut e = env(&[("PREOPEN_AHEAD_MINUTES", "10")]);
    e.extend(env(extra));
    (Rig::prepare(Opts { at: NOON - 2_000, speed, lag_ms: 3_000, ahead_min: 10, env: e }), slug(start), start)
}

fn placed(r: &Rig, s: &str) -> bool {
    r.pair(s).is_some_and(|p| p.placed_ms > 0 && p.phase == Phase::Active)
}

fn change(pairs: &[(&str, &str)]) -> Changes {
    pairs.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect()
}

// --- 下单 -----------------------------------------------------------------------------------------------------------------

#[test]
fn a_pause_reaches_orders_still_waiting_for_a_slot() {
    // 每秒只准一个下单请求：三张卡六张单要排队；排到一半暂停，后面的一张都不许再发
    let (mut r, _, start) = one(2.0, &[("PREOPEN_MARKETS", "btc5,eth5,bnb5")]);
    *r.sim.limits.lock() = (10_000, 10_000, 2);
    r.start();
    r.wait("第一张发出去了", 20, || !r.sim.orders().is_empty());
    let _ = r.block(r.app().control.pause("测试"));
    r.wait("没有正在发的", 10, || r.eng().queue.status().running == 0);
    let sent = r.sim.orders().len();
    r.pass(8_000);
    assert_eq!(r.sim.orders().len(), sent, "暂停以后还有新单");
    assert!(sent < 6 && r.sim.open().is_empty() && r.clock.now_ms() < start - 5 * MIN, "发了 {sent} 张");
    // 一张都没发出去的场次不留记录：恢复后照常重新挂
    assert!(r.pairs().iter().all(|p| p.legs().any(|(_, l)| l.state != LegState::NotSent)));
    r.app().control.resume("测试", true).unwrap();
    r.wait("恢复后都挂上", 60, || r.sim.open().iter().filter(|o| o.market > 0).count() >= 4);
}

#[test]
fn a_rate_limited_placement_is_tried_again_and_costs_no_attempt() {
    let (mut r, s, _) = one(60.0, &[]);
    r.sim.fault_on(&s, Fault::Status(429, "too_many_requests"), 2);
    r.start();
    r.wait("限流过后挂上", 30, || placed(&r, &s));
    let p = r.pair(&s).unwrap();
    assert_eq!(
        (p.attempt, r.eng().lock().book.strikes(&s), r.sim.orders_on(&s).len()),
        (0, 0, 2),
        "两边都没下成：不留记录、不算失败、盐也不变"
    );
}

#[test]
fn an_order_held_up_past_the_cut_off_is_not_sent() {
    // 读授权额度慢了几分钟：轮到发送时已经过了新挂截止时间
    let (mut r, s, start) = one(120.0, &[("PREOPEN_ENTRY_SECONDS", "420")]);
    r.sim.chain_slow_ms.store(1_600, std::sync::atomic::Ordering::Relaxed);
    r.start();
    r.until(start - 2 * MIN);
    assert!(r.sim.orders_on(&s).is_empty(), "{}", r.describe());
}

// --- 成交和另一边 ---------------------------------------------------------------------------------------------------------

#[test]
fn a_fill_on_one_side_never_withdraws_the_other() {
    let (mut r, s, start) = one(60.0, &[]);
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    let down = r.pair(&s).unwrap().down.as_ref().unwrap().hash.to_string();
    let still = |r: &Rig| r.sim.open_on(&s).iter().any(|o| o.hash == down);
    r.sim.fill(&s, 1, 10);
    r.wait("看到涨的一边全部成交", 20, || r.pair(&s).is_some_and(|p| p.up.as_ref().unwrap().filled.0 == 10 * E18));
    r.pass(70_000);
    assert!(still(&r) && r.pair(&s).unwrap().phase == Phase::Active);
    // 重启、改价格都不撤它：那是成交那一边的对冲
    r.restart();
    r.pass(5_000);
    r.block(r.app().control.apply(&change(&[("PREOPEN_PRICE_CENTS", "48")]), "测试")).unwrap();
    r.pass(10_000);
    assert!(still(&r), "{}", r.describe());
    r.wait("到撤单时间才撤", 30, || !still(&r));
    let left = start - r.clock.now_ms();
    assert!((9_000..21_000).contains(&left), "撤的时候离开场 {left} 毫秒");
}

// --- 快照 -----------------------------------------------------------------------------------------------------------------

#[test]
fn a_snapshot_is_whole_or_not_at_all() {
    // 挂单列表分好几页，中间一页读不到：整份作废，旧的继续用，不会把没读到的当成没有
    let (mut r, _, _) =
        one(10.0, &[("PREOPEN_MARKETS", "btc5,eth5,bnb5"), ("PREOPEN_LEVELS", "48x10,47x10,46x10"), ("LIVE_ORDERS_PAGE", "10")]);
    r.start();
    let all = 2 * 3 * 4 * 2; // 两场、三张卡、四档、两边
    r.wait("都挂上", 30, || r.sim.open().len() == all);
    r.wait("快照里也有这么多", 20, || r.eng().lock().gate.listed.len() == all);
    let done = r.eng().lock().gate.snap.done;
    r.wait("第一页读过了", 20, || {
        let n = r.sim.seen("orders").len();
        r.sim.fault("orders", Fault::Status(500, "internal_server_error"), 1);
        r.pass(300);
        n > 0 && !r.eng().lock().gate.snap.failed.is_empty()
    });
    assert_eq!(r.eng().lock().gate.listed.len(), all, "没读全的不算数");
    r.sim.clear_faults();
    r.wait("之后照常", 20, || r.eng().lock().gate.snap.done > done && r.eng().lock().gate.snap.failed.is_empty());
    assert!(r.pairs().iter().all(|p| p.phase == Phase::Active) && r.sim.open().len() == all, "一张都没有误撤");
}

#[test]
fn an_order_known_only_by_its_hash_gets_its_number_from_the_snapshot() {
    // 下单应答丢了，按哈希查也一直失败：账户的挂单列表里有它，照样撤得掉
    let (mut r, s, start) = one(30.0, &[]);
    r.sim.fault_on(&s, Fault::Lost, 1);
    r.sim.fault("order", Fault::Status(503, "service_unavailable"), 400);
    r.sim.fault("remove-hash", Fault::Status(503, "service_unavailable"), 400);
    r.start();
    r.wait("两张都在盘口上", 10, || r.sim.orders_on(&s).len() == 2);
    r.wait("撤掉", 40, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 10_000, "是撤掉的，不是到期的");
    assert!(r.sim.orders_on(&s).iter().all(|o| o.status == "CANCELLED"));
}

#[test]
fn a_failed_look_up_does_not_keep_the_other_side_on_the_book() {
    // 一边结果未知、查询又一直失败：确定挂着的那一边马上撤，不等它
    let (mut r, s, _) = one(20.0, &[]);
    r.sim.fault_on(&s, Fault::Silent, 1);
    r.sim.fault("order", Fault::Status(503, "service_unavailable"), 400);
    r.sim.fault("remove-hash", Fault::Status(503, "service_unavailable"), 400);
    r.start();
    r.wait("挂上一边", 10, || r.sim.orders_on(&s).len() == 1);
    r.wait("超时后另一边撤掉", 30, || r.sim.open_on(&s).is_empty());
    assert!(r.pair(&s).unwrap().legs().any(|(_, l)| l.state == LegState::Unknown), "没弄清的照样占着钱");
}

// --- 撤单 -----------------------------------------------------------------------------------------------------------------

/// 三张卡同一场，改成先后到点。
fn staggered(speed: f64, gap: i64) -> (Rig, Vec<(String, i64)>) {
    let (mut r, _, start) = one(speed, &[("PREOPEN_MARKETS", "btc5,eth5,bnb5")]);
    r.start();
    let slugs: Vec<String> = ["btc", "eth", "bnb"].iter().map(|stem| format!("{stem}-updown-5m-{}", start / 1000)).collect();
    r.wait("三张卡都挂上", 20, || slugs.iter().all(|s| r.sim.open_on(s).len() == 2));
    r.pass(1_000);
    let from = r.clock.now_ms() + 3_000;
    let mut out = vec![];
    {
        let e = r.eng();
        let mut st = e.lock();
        for (i, s) in slugs.into_iter().enumerate() {
            let id = st.book.find(&s).unwrap();
            st.book.edit(id, |p| p.cancel_ms = from + i as i64 * gap);
            out.push((s, from + i as i64 * gap));
        }
    }
    r.eng().bells.cancel.notify_one();
    r.sim.forget_seen();
    (r, out)
}

#[test]
fn a_request_without_an_answer_holds_up_no_other_window() {
    let (r, plan) = staggered(1.0, 400);
    // 第一场的撤单，连同换连接补发的两次，都永远没有应答
    r.sim.fault_removing(&plan[0].0, Fault::Silent, 3);
    r.wait("后两场准时撤掉", 8, || r.sim.open_on(&plan[1].0).is_empty() && r.sim.open_on(&plan[2].0).is_empty());
    for (s, at) in &plan[1..] {
        let gone = r.sim.orders_on(s).iter().map(|o| o.removed_ms - at).max().unwrap();
        assert!((0..60).contains(&gone), "{s} 晚了 {gone} 毫秒");
    }
    r.wait("第一场两秒后再撤一次，成了", 8, || r.sim.open_on(&plan[0].0).is_empty());
    let late = r.sim.orders_on(&plan[0].0)[0].removed_ms - plan[0].1;
    assert!((1_800..3_000).contains(&late), "成的那次在 {late} 毫秒后");
}

#[test]
fn a_lost_request_is_sent_again_on_another_connection() {
    let (r, plan) = staggered(1.0, 5_000);
    r.sim.fault_removing(&plan[0].0, Fault::Silent, 1);
    r.wait("第一场撤掉", 8, || r.sim.open_on(&plan[0].0).is_empty());
    let late = r.sim.orders_on(&plan[0].0)[0].removed_ms - plan[0].1;
    assert!((450..900).contains(&late), "不等两秒，半秒没应答就换连接补发：{late} 毫秒");
}

#[test]
fn a_slow_answer_is_waited_for_not_asked_again() {
    let (r, plan) = staggered(1.0, 20_000);
    r.sim.fault("remove", Fault::Slow(1_300), 1);
    r.wait("撤掉", 10, || r.sim.open_on(&plan[0].0).is_empty());
    r.pass(1_500);
    assert_eq!(r.sim.seen("remove").len(), 1, "应答慢一点不重复发");
}

#[test]
fn a_quick_failure_is_asked_again_at_once() {
    let (r, plan) = staggered(1.0, 20_000);
    r.sim.fault("remove", Fault::Status(503, "service_unavailable"), 1);
    r.wait("撤掉", 10, || r.sim.open_on(&plan[0].0).is_empty());
    let late = r.sim.orders_on(&plan[0].0).iter().map(|o| o.removed_ms - plan[0].1).max().unwrap();
    assert!(late < 500, "失败后隔了 {late} 毫秒才撤成");
}

#[test]
fn a_removal_that_did_not_take_is_done_again() {
    // 交易所说撤掉了，一分钟后记录显示还挂着：重新撤
    let (mut r, s, _) = one(60.0, &[("PREOPEN_CANCEL_SECONDS", "240"), ("PREOPEN_ENTRY_SECONDS", "300")]);
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    r.sim.fault_removing(&s, Fault::Lie, 1);
    r.wait("以为撤掉了", 30, || r.pair(&s).is_some_and(|p| p.legs().all(|(_, l)| l.state == LegState::Removed)));
    assert_eq!(r.sim.open_on(&s).len(), 2);
    r.wait("发现没撤掉，又撤了一次", 30, || r.sim.open_on(&s).is_empty());
    assert!(r.sim.orders_on(&s).iter().all(|o| o.status == "CANCELLED"));
}

#[test]
fn one_order_that_cannot_be_removed_keeps_no_other_on_the_book() {
    let (r, plan) = staggered(1.0, 0); // 六张单同一刻到点，一批
    let bad = r.sim.open_on(&plan[1].0)[0].id.clone();
    r.sim.st.lock().poison = vec![bad.clone()];
    let mine = |r: &Rig| plan.iter().flat_map(|(s, _)| r.sim.orders_on(s)).collect::<Vec<_>>();
    let open = |r: &Rig| mine(r).iter().filter(|o| o.status == "OPEN").count();
    r.wait("其余五张撤掉", 6, || open(&r) == 1);
    let late = mine(&r).iter().filter(|o| o.id != bad).map(|o| o.removed_ms - plan[0].1).max().unwrap();
    assert!(late < 1_000, "整批被拒后拆开重发，{late} 毫秒内撤完");
    r.sim.st.lock().poison.clear();
    r.wait("能撤的时候那张也撤掉", 20, || open(&r) == 0);
}

// --- 新协议 ---------------------------------------------------------------------------------------------------------------

#[test]
fn a_new_protocol_order_closed_by_the_book_counts_as_refused() {
    let (mut r, s, _) = one(60.0, &[("PREOPEN_PREDICT_PROTOCOL", "on")]);
    r.sim.st.lock().v2_cards = vec![CardId::of_key("BTC-5M").unwrap()];
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    {
        // 201 之后马上 CANCELLED / REJECTED_POST_ONLY
        let mut st = r.sim.st.lock();
        let up = r.pair(&s).unwrap().up.as_ref().unwrap().hash.to_string();
        let o = st.orders.get_mut(&up).unwrap();
        (o.status, o.reason) = ("CANCELLED".into(), "REJECTED_POST_ONLY".into());
    }
    r.wait("另一边撤掉", 20, || r.sim.open_on(&s).is_empty());
    let p = r.pair(&s).unwrap();
    assert!(p.v2 && p.leg(Side::Up).unwrap().refused && p.refused_ms > 0, "{p:?}");
    r.pass(3 * MIN);
    assert_eq!(r.sim.orders_on(&s).len(), 2, "10 分钟内不再往同一个价位挂");
}

#[test]
fn new_protocol_orders_survive_a_restart() {
    let (mut r, s, start) = one(60.0, &[("PREOPEN_PREDICT_PROTOCOL", "on")]);
    r.sim.st.lock().v2_cards = vec![CardId::of_key("BTC-5M").unwrap()];
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    // 等“已挂上”落盘再杀：还没落盘的，重启后会当成没发完，撤掉核对（另有测试）
    r.wait("落盘", 10, || r.eng().store.backlog() == 0);
    let before: Vec<String> = r.sim.open_on(&s).iter().map(|o| o.hash.clone()).collect();
    r.crash();
    r.start();
    r.pass(20_000);
    assert_eq!((r.sim.open_on(&s).len(), r.sim.orders_on(&s).len()), (2, 2), "原单留着，没有重挂：{before:?}");
    r.wait("到点照撤", 30, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 9_000);
}

// --- 开关、日历、行情 -----------------------------------------------------------------------------------------------------

#[test]
fn switched_off_the_filled_windows_are_still_settled() {
    let (mut r, s, start) = one(60.0, &[]);
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    r.sim.fill(&s, 2, 4);
    r.pass(8_000);
    // 停机期间关掉预挂，挂着的单等到签名到期
    r.stop();
    let before = r.sim.orders().len();
    r.env.insert("PREOPEN_15M".into(), "off".into());
    r.until(start + 6 * MIN);
    r.sim.resolve(&s, 2);
    r.start();
    r.wait("开关关着也把账结清", 60, || r.pair(&s).is_some_and(|p| p.accounted));
    assert_eq!(r.pair(&s).unwrap().pnl.to_string(), "2.04");
    r.pass(5 * MIN);
    assert_eq!(r.sim.orders().len(), before, "关着的时候不挂新的");
}

#[test]
fn a_card_switched_off_while_down_is_withdrawn_at_the_start() {
    let (mut r, s, start) = one(20.0, &[("PREOPEN_MARKETS", "btc5,eth5")]);
    r.start();
    let eth = s.replace("btc", "eth");
    r.wait("两张卡都挂上", 10, || r.sim.open_on(&s).len() == 2 && r.sim.open_on(&eth).len() == 2);
    r.stop();
    r.env.insert("PREOPEN_MARKETS".into(), "eth5".into());
    r.start();
    r.wait("关掉的卡撤掉", 20, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 5 * MIN && r.sim.open_on(&eth).len() == 2 && r.sim.orders_on(&eth).len() == 2, "开着的卡原样留着");
    let p = r.pair(&s).unwrap();
    assert!(p.free, "不是场次自己的问题，不算失败：{}", p.reason);
}

#[test]
fn a_stock_near_its_limit_is_held_and_let_go() {
    // 首尔 10:00，海力士 15 分钟场
    let at = preopen::util::time::Date::ymd(2026, 12, 23).utc_ms() + 3_600_000;
    let start = at + 30 * MIN;
    let e = env(&[("PREOPEN_MARKETS", "skhynix"), ("PREOPEN_AHEAD_MINUTES", "30"), ("PREOPEN_CANCEL_SECONDS", "20")]);
    let r = Rig::new(Opts { at: at - 2_000, speed: 30.0, lag_ms: 3_000, ahead_min: 30, env: e });
    let s = format!("skhynix-updown-15m-{}", start / 1000);
    let (card, won) = (CardId::of_key("SKHYNIX-15M").unwrap(), 1_000_000_000_000_000_000i128);
    let quote = |last: i128| {
        let now = r.clock.now_ms();
        r.eng().quotes.put(card, Quote { last: last * won, prev_close: 200_000 * won, quoted_ms: now, fetched_ms: now, source: "测试" });
        preopen::risk::halt::check(&r.eng());
    };
    quote(210_000);
    r.wait("正常时挂上", 20, || r.sim.open_on(&s).len() == 2);
    quote(258_000); // 涨停价 260,000，只差 0.8%
    r.wait("快到涨停，一小时内开场的撤掉", 10, || r.sim.open_on(&s).is_empty());
    assert!(r.pair(&s).unwrap().reason.contains("涨停") && r.eng().lock().gate.holds.contains_key(&card));
    quote(230_000);
    assert!(r.eng().lock().gate.holds.is_empty(), "离开涨停就放开");
}

// --- 断网 -----------------------------------------------------------------------------------------------------------------

#[test]
fn a_dead_network_comes_back() {
    let (mut r, s, start) = one(20.0, &[]);
    r.start();
    r.wait("挂上", 10, || placed(&r, &s));
    r.until(start - 90_000);
    r.sim.set_down(true);
    r.pass(30_000);
    assert!(r.eng().hold().is_some() || !r.eng().lock().gate.snap.failed.is_empty(), "断着的时候不当成一切正常");
    assert_eq!(r.sim.open_on(&s).len(), 2);
    r.until(start - 21_000);
    // 到点时还断着，开场前 16 秒才恢复
    r.until(start - 16_000);
    r.sim.set_down(false);
    r.wait("网一通马上撤掉", 10, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 10_000, "赶在签名到期前撤的，剩 {} 毫秒", start - r.clock.now_ms());
    assert!(r.sim.orders_on(&s).iter().all(|o| o.status == "CANCELLED"));
    r.wait("快照恢复", 20, || r.eng().lock().gate.snap.failed.is_empty());
}

#[test]
fn a_refused_cancel_is_asked_again_every_second() {
    let (r, plan) = staggered(1.0, 9_000);
    // 对方连着三次说“太频繁”，又没说要等多久
    r.sim.fault_removing(&plan[0].0, Fault::Status(429, "too_many_requests"), 3);
    r.wait("第一场撤掉", 9, || r.sim.open_on(&plan[0].0).is_empty());
    let tries: Vec<i64> = r.sim.seen("remove").iter().map(|x| x.at_us / 1000 - plan[0].1).collect();
    let late = r.sim.orders_on(&plan[0].0)[0].removed_ms - plan[0].1;
    assert!((2_800..3_600).contains(&late), "每次歇一秒，第四次就成：{late} 毫秒，各次 {tries:?}");
}

#[test]
fn listings_are_met_on_time_whatever_the_horizon() {
    // 设置提前 60 分钟，交易所只提前 30 分钟发布：照着上一场的节拍对准，不用等半秒一次的探测
    let mut r =
        Rig::prepare(Opts { at: NOON - 14_000, speed: 1.0, lag_ms: 0, ahead_min: 30, env: env(&[("PREOPEN_AHEAD_MINUTES", "60")]) });
    r.start();
    let next = slug(NOON + 30 * MIN);
    r.wait("前面的都挂上", 10, || r.sim.open().len() >= 8);
    r.wait("准点发布的那场挂上", 18, || r.sim.open_on(&next).len() == 2);
    let late = r.sim.orders_on(&next).iter().map(|o| o.placed_ms - NOON).max().unwrap();
    assert!((0..350).contains(&late), "发布后 {late} 毫秒才挂上");
}

#[test]
fn a_new_listing_goes_ahead_of_the_backlog() {
    // 刚启动时几百场要补挂，按官方限额要好几分钟：这期间新发布的场次不能排在后面
    let mut r = Rig::prepare(Opts {
        at: NOON + 4 * MIN + 20_000,
        speed: 4.0,
        lag_ms: 3_000,
        ahead_min: 1440,
        env: env(&[("PREOPEN_AHEAD_MINUTES", "1440"), ("PREOPEN_MARKETS", "btc5,eth5,bnb5")]),
    });
    *r.sim.limits.lock() = (500, 250, 40);
    r.start();
    let listed = NOON + 5 * MIN + 3_000;
    let new = slug(NOON + 5 * MIN + 1440 * MIN);
    r.wait("新发布的挂上", 30, || r.sim.open_on(&new).len() == 2);
    let late = r.sim.orders_on(&new).iter().map(|o| o.placed_ms - listed).max().unwrap();
    let waiting = 3 * 285 - r.pairs().len() as i64;
    assert!((0..4_000).contains(&late), "发布后 {late} 毫秒才挂上，还有 {waiting} 场积压");
    assert!(waiting > 200, "这时积压还多着：{waiting}");
}

#[test]
fn a_cold_start_stays_inside_the_limits() {
    // 第一次启动，三张卡一整天八百多场要读、要挂。系列接口能用、不能用两种情况，都不许碰到一次 429
    for no_series in [false, true] {
        let mut r = Rig::prepare(Opts {
            at: NOON + 40_000,
            speed: 10.0,
            lag_ms: 3_000,
            ahead_min: 1440,
            env: env(&[("PREOPEN_AHEAD_MINUTES", "1440"), ("PREOPEN_MARKETS", "btc5,eth5,bnb5")]),
        });
        *r.sim.limits.lock() = (500, 250, 40);
        r.sim.st.lock().no_series = no_series;
        r.start();
        r.pass(170_000);
        // 加速十倍时，机器一卡就会把两秒的下单挤进一秒，碰到每秒上限：那只歇一秒，不算。别的一次都不许有
        let limited: Vec<&str> = r.sim.st.lock().seen.iter().filter(|x| x.status == 429 && x.kind != "place").map(|x| x.kind).collect();
        let (reads, placed) = (r.sim.seen("category").len(), r.sim.orders().len());
        assert!(limited.is_empty(), "系列接口不能用={no_series}：读场次 {reads} 次、挂单 {placed} 张，被限流的 {limited:?}");
        assert!(placed > 700, "系列接口不能用={no_series}：三分钟只挂了 {placed} 张，读场次 {reads} 次");
        assert!(no_series || reads < 400, "一次读一百场，不逐场问（逐场要八百多次）：{reads}");
    }
}
