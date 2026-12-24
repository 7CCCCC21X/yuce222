//! 最后一轮审查查出来的故障：坏掉的 Key、登录不上、整批失败、悄悄断掉的连接、停止和暂停的时机。
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::rig::{env, Opts, Rig, KEY, NOON};
use common::sim::{Fault, Sim};
use preopen::config::AccountIdentity;
use preopen::metrics::Count;
use preopen::network::api::Predict;
use preopen::network::pacer::{Group, Limits};
use preopen::order::pair::{LegState, Phase};
use preopen::signing::Wallet;
use preopen::util::clock::Clock;

const MIN: i64 = 60_000;

fn slug(start: i64) -> String {
    format!("btc-updown-5m-{}", start / 1000)
}

fn rig(speed: f64, extra: &[(&'static str, &str)]) -> Rig {
    let mut e = env(&[("PREOPEN_AHEAD_MINUTES", "30")]);
    e.extend(env(extra));
    Rig::new(Opts { at: NOON + 10_000, speed, lag_ms: 3_000, ahead_min: 30, env: e })
}

/// 这一场的单实际离开盘口，比计划晚多少毫秒（模拟时间）；还有挂着的返回 None。
fn lateness(r: &Rig, start: i64) -> Option<i64> {
    let s = slug(start);
    let gone: Vec<i64> =
        r.sim.orders_on(&s).iter().filter(|o| o.status != "OPEN").map(|o| if o.removed_ms > 0 { o.removed_ms } else { i64::MAX }).collect();
    (!gone.is_empty() && r.sim.open_on(&s).is_empty()).then(|| gone.iter().max().unwrap() - (start - 20_000))
}

// --- 坏掉的 Key ------------------------------------------------------------------------------------------------------------

fn with_a_dead_key(dead: &str) {
    let r = rig(20.0, &[("PREOPEN_API_KEY", "sim-key"), ("PREOPEN_API_KEYS", "second-key")]);
    assert_eq!(r.eng().api.keys().len(), 2);
    r.wait("都挂上", 20, || r.sim.open().len() >= 10);
    // 运行当中有一把 Key 在后台被停用了
    {
        let mut st = r.sim.st.lock();
        st.dead_keys = vec![dead.into()];
    }
    let start = NOON + 5 * MIN;
    r.until(start - 19_000);
    r.wait("到点照样撤得掉", 2, || lateness(&r, start).is_some());
    let late = lateness(&r, start).unwrap();
    assert!(late < 4_000, "晚了 {late} 毫秒（20 倍速）");
    // 新场次照挂，也不会因为坏 Key 被记成一次次“被拒”
    r.until(NOON + 10 * MIN - 19_000);
    let next = NOON + 10 * MIN;
    r.wait("下一场也准时", 2, || lateness(&r, next).is_some());
    assert!(lateness(&r, next).unwrap() < 2_000);
    r.wait("新场次照挂", 20, || !r.sim.open_on(&slug(NOON + 40 * MIN)).is_empty());
    let refused = r.pairs().iter().filter(|p| p.legs().any(|(_, l)| l.state == LegState::Rejected)).count();
    assert!(refused <= 1, "被拒 {refused} 场");
    r.wait("提醒哪把 Key 不行", 5, || r.eng().notes.recent(30).iter().any(|n| n.text.contains("Key") && n.text.contains("停用")));
}

#[test]
fn a_dead_spare_key_is_never_picked_again() {
    with_a_dead_key("second-key");
}

#[test]
fn a_dead_main_key_hands_over_to_the_spare() {
    with_a_dead_key("sim-key");
}

// --- 登录 ------------------------------------------------------------------------------------------------------------------

#[test]
fn cancels_never_wait_for_a_login_that_fails() {
    // 凭证 30 分钟到期；登录接口从第 5 分钟起一直坏着
    let mut r =
        Rig::prepare(Opts { at: NOON + 10_000, speed: 60.0, lag_ms: 3_000, ahead_min: 60, env: env(&[("PREOPEN_AHEAD_MINUTES", "60")]) });
    r.sim.st.lock().token_ms = 30 * MIN;
    r.start();
    r.wait("都挂上", 20, || r.sim.open().len() >= 20);
    r.until(NOON + 5 * MIN);
    r.sim.fault("auth", Fault::Status(503, "unavailable"), 100_000);
    // 凭证只剩一两分钟时到点的那一场
    let start = NOON + 30 * MIN;
    r.until(start - 21_000);
    let waiting = r.sim.open_on(&slug(start)).len();
    r.until(start - 15_000);
    assert_eq!((waiting, r.sim.open_on(&slug(start)).len()), (2, 0), "凭证没过期就一直能撤");
    assert!(lateness(&r, start).unwrap() < 3_000, "{:?}", lateness(&r, start));
    // 过期以后：没发出去的单不能记成“结果未知”
    r.until(NOON + 40 * MIN);
    let odd = r.pairs().iter().filter(|p| p.legs().any(|(_, l)| l.state == LegState::Unknown)).count();
    assert_eq!(odd, 0, "登录不上时没发出去的单记成了结果未知");
    r.sim.clear_faults();
    r.wait("登录恢复后接着挂", 20, || r.sim.open().len() >= 10 && r.eng().hold().is_none());
}

#[test]
fn a_revoked_login_is_renewed_even_while_reads_cool_down() {
    let r = rig(20.0, &[]);
    r.wait("都挂上", 20, || r.sim.open().len() >= 10);
    let start = NOON + 5 * MIN;
    r.until(start - 24_000);
    // 读取接口刚被限流，这时凭证又被服务器作废
    r.eng().api.budget().note_answer(Group::Category, 429, &Default::default());
    assert!(r.eng().api.budget().cooling(Group::Category).is_some());
    r.sim.st.lock().revoked_before = r.clock.now_ms();
    r.until(start - 15_000);
    assert!(lateness(&r, start).is_some_and(|l| l < 4_000), "{:?}", lateness(&r, start));
}

// --- 整批失败 ---------------------------------------------------------------------------------------------------------------

/// 三张卡 × 16 档 × 两边 = 同一刻到点 96 张。
fn many() -> Rig {
    let ladder: Vec<String> = (1..16).map(|i| format!("{}x10", 49 - i)).collect();
    let ladder = ladder.join(",");
    let r = rig(10.0, &[("PREOPEN_MARKETS", "btc5,eth5,bnb5"), ("PREOPEN_LEVELS", &ladder), ("PREOPEN_AHEAD_MINUTES", "6")]);
    r.wait("第一场全挂上", 40, || r.sim.open().iter().filter(|o| o.expires == (NOON + 5 * MIN) / 1000 - 10).count() == 96);
    r
}

fn a_whole_batch_fails(fault: Fault, times: usize) {
    let r = many();
    let start = NOON + 5 * MIN;
    r.until(start - 21_000);
    r.sim.forget_seen();
    r.sim.fault("remove", fault.clone(), times);
    r.wait("全部撤掉", 5, || r.clock.now_ms() > start - 20_000 && r.sim.open().iter().all(|o| o.expires != start / 1000 - 10));
    let took = r.clock.now_ms() - (start - 20_000);
    let asks = r.sim.seen("remove");
    assert!(took < 9_000, "{fault:?}：用了 {took} 毫秒（10 倍速）");
    let small = asks.iter().filter(|a| a.ids < 5).count();
    assert!(
        asks.len() <= times + 4 && small == 0,
        "{fault:?}：发了 {} 次，其中 {small} 次是一张一张撤：{:?}",
        asks.len(),
        asks.iter().map(|a| a.ids).collect::<Vec<_>>()
    );
}

#[test]
fn a_batch_that_fails_is_sent_again_whole() {
    a_whole_batch_fails(Fault::Status(502, "bad gateway"), 1);
}

#[test]
fn a_batch_whose_connection_breaks_is_sent_again_whole() {
    a_whole_batch_fails(Fault::Cut, 1);
}

#[test]
fn an_exchange_that_keeps_failing_is_not_flooded() {
    // 连着坏十几次：每次都整批重来，不把一分钟的额度耗在一张一张上
    a_whole_batch_fails(Fault::Status(503, "unavailable"), 5);
}

#[test]
fn an_id_the_exchange_does_not_know_never_blocks_the_others() {
    let r = rig(20.0, &[("PREOPEN_LEVELS", "48x10,47x10,46x10")]);
    let start = NOON + 10 * MIN;
    r.wait("都挂上", 30, || r.sim.open_on(&slug(start)).len() == 8);
    // 同一批里有一张它回“不认识”，整批 404
    let bad = r.sim.open_on(&slug(start))[0].id.clone();
    r.sim.st.lock().stranger_ids = vec![bad];
    r.until(start - 11_000);
    assert_eq!(r.sim.open_on(&slug(start)).len(), 1, "其余的在签名到期前都撤掉");
}

// --- 悄悄断掉的连接 ----------------------------------------------------------------------------------------------------------

fn client(sim: &Arc<Sim>, rt: &tokio::runtime::Runtime) -> Predict {
    let mut key = [1u8; 32];
    hex::decode_to_slice(&KEY[2..], &mut key).unwrap();
    let wallet = Arc::new(Wallet::new(&key, &AccountIdentity { chain_id: 56, account: None }).unwrap());
    let limits = Limits { trading: 0, general: 0, auto: false, base: 0, others: 0 };
    let clock = Clock::system();
    Predict::new(&sim.base(), &["k".to_string()], wallet, false, limits, 50, clock, Arc::default(), rt.handle(), rt.handle()).unwrap()
}

#[test]
fn a_connection_that_dies_silently_costs_half_a_second() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async {
        let sim = Sim::start(Clock::system(), 0, 30).await;
        let api = client(&sim, &rt);
        let ask = |n: usize| {
            let api = &api;
            async move {
                let t = Instant::now();
                let r = api.remove(&api.keys()[0], false, Predict::remove_body(false, &[n.to_string()]), Duration::from_secs(4), 0).await;
                (r.is_ok(), t.elapsed())
            }
        };
        api.lanes().cancel.ready(2, Duration::from_secs(3)).await;
        for n in 0..4 {
            assert!(ask(n).await.0);
        }
        // 两条里断一条：轮到它的那次只多等半秒，之后不再用它
        let wires = sim.cancel_wires();
        assert_eq!(wires.len(), 2);
        wires[0].mute.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut slow = 0;
        for n in 10..14 {
            let (ok, took) = ask(n).await;
            assert!(ok && took < Duration::from_millis(900), "{took:?}");
            slow += usize::from(took > Duration::from_millis(400));
        }
        assert!(slow <= 1, "同一条断掉的连接只坑一次");
        // 两条一起断：新建一条，一秒半左右撤掉，不等四秒超时
        tokio::time::sleep(Duration::from_millis(700)).await;
        for w in sim.cancel_wires() {
            w.mute.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let (ok, took) = ask(20).await;
        assert!(ok && took < Duration::from_millis(2_000), "{took:?}");
        api.stop();
    });
}

// --- 停止、暂停的时机 --------------------------------------------------------------------------------------------------------

#[test]
fn a_restart_right_before_the_moment_still_withdraws() {
    let mut r = rig(20.0, &[]);
    let start = NOON + 5 * MIN;
    r.wait("都挂上", 20, || r.sim.open().len() >= 10);
    r.until(start - 27_000); // 离撤单还有 7 秒
    let others = r.sim.open().len() - 2;
    r.stop();
    assert!(r.sim.open_on(&slug(start)).is_empty(), "重启期间没人看着，先撤掉");
    assert_eq!(r.sim.open().len(), others, "别的场次留在盘口");
    r.start();
    r.wait("接管", 20, || r.eng().hold().is_none());
    assert_eq!(r.sim.st.lock().duplicates, 0);
}

#[test]
fn a_withdrawn_moment_never_makes_the_next_one_early() {
    // 到点前一秒，这一刻的单被手动撤光：定时器照响，但不能让下一场跟着提前撤
    let r = rig(30.0, &[]);
    r.wait("都挂上", 20, || r.sim.open().len() >= 10);
    for i in 1..=3 {
        let start = NOON + i * 5 * MIN;
        r.until(start - 21_000);
        r.block(r.app().control.cancel("测试", preopen::control::Pick::Window(slug(start))));
    }
    let start = NOON + 20 * MIN;
    r.until(start - 15_000);
    let late = lateness(&r, start).expect("准时撤");
    assert!((0..2_500).contains(&late), "{late}");
    assert_eq!(r.eng().metrics.counted(Count::CancelEarly), 0);
    assert!(r.pairs().iter().any(|p| p.phase == Phase::Active));
}

// --- 审查查出来的 P1 --------------------------------------------------------------------------------------------------------

#[test]
fn a_full_budget_never_stops_the_market_checks() {
    // 资金只够挂几场，其余一两百场都停放着等钱：市场出问题照样要撤
    let e = env(&[("PREOPEN_MAX_OPEN_USD", "60"), ("PREOPEN_AHEAD_MINUTES", "1440")]);
    let r = Rig::new(Opts { at: NOON + 10_000, speed: 30.0, lag_ms: 3_000, ahead_min: 1440, env: e });
    r.wait("钱挂满了，其余停放着", 30, || r.sim.open().len() >= 10 && r.eng().queue.status().parked > 200);
    let start = NOON + 20 * MIN;
    let s = slug(start);
    r.wait("最近几场挂着", 10, || r.sim.open_on(&s).len() == 2);
    r.sim.set_market(&s, "PAUSED", "OPEN");
    r.wait("市场暂停了，撤掉", 20, || r.sim.open_on(&s).is_empty());
    assert!(r.pair(&s).unwrap().reason.contains("市场状态"));
    // 过了截止的候选不会一直占着位置
    let waiting = |start: i64| r.eng().queue.has(&slug(start));
    let far = (0..12).map(|i| NOON + (30 + i * 5) * MIN).filter(|s| waiting(*s)).collect::<Vec<_>>();
    assert!(!far.is_empty());
    r.until(NOON + 32 * MIN);
    assert!(far.iter().filter(|s| **s - r.clock.now_ms() < 2 * MIN).all(|s| !waiting(*s)));
}

#[test]
fn orders_are_watched_even_when_the_balance_cannot_be_read() {
    let r = rig(20.0, &[]);
    r.wait("都挂上", 20, || r.sim.open().len() >= 10 && r.eng().lock().gate.snap.done > 0);
    // 链节点全都读不到余额，这时一边被交易所作废
    r.sim.st.lock().chain_down = true;
    r.wait("快照失败", 20, || r.eng().lock().gate.snap.at == 0);
    let s = slug(NOON + 25 * MIN);
    {
        let mut st = r.sim.st.lock();
        let up = r.pair(&s).unwrap().up.as_ref().unwrap().hash.to_string();
        let o = st.orders.get_mut(&up).unwrap();
        (o.status, o.reason) = ("INVALIDATED".into(), "insufficient balance".into());
    }
    r.wait("另一边马上撤掉，不留单边", 20, || r.sim.open_on(&s).is_empty());
    assert!(r.eng().hold().is_some_and(|w| w.contains("快照")), "余额不知道，不挂新的");
}

#[test]
fn a_node_that_only_says_it_is_busy_is_passed_over() {
    // 第一个节点永远回“超过限额”，第二个是好的
    let mut r =
        Rig::prepare(Opts { at: NOON + 10_000, speed: 20.0, lag_ms: 3_000, ahead_min: 30, env: env(&[("PREOPEN_AHEAD_MINUTES", "30")]) });
    let good = r.env["BSC_RPC_URL"].clone();
    r.env.insert("BSC_RPC_URL".into(), format!("{good}/limited,{good}"));
    r.start();
    r.wait("余额读得到，照常挂单", 20, || r.sim.open().len() >= 8);
}

#[test]
fn an_order_the_ledger_gave_up_on_is_taken_back() {
    let r = rig(20.0, &[]);
    r.wait("都挂上", 20, || r.sim.open().len() >= 10);
    let s = slug(NOON + 30 * MIN);
    r.wait("这场也挂上", 10, || r.pair(&s).is_some_and(|p| p.placed_ms > 0));
    // 账本以为它们没成交就了结了（比如以前的版本记错了），其实还挂着
    let now = r.clock.now_ms();
    {
        let eng = r.eng();
        let mut st = eng.lock();
        let id = st.book.find(&s).unwrap();
        st.book.edit(id, |p| {
            p.legs_mut().for_each(|(_, l)| (l.state, l.gone_ms) = (LegState::Final, now));
            (p.phase, p.accounted, p.accounted_day) = (Phase::Closed, true, "2026-12-23".into());
        });
    }
    r.wait("认出来并撤掉", 30, || r.sim.orders_on(&s).iter().filter(|o| o.status == "CANCELLED").count() >= 2);
    r.wait("有提醒", 5, || r.eng().notes.recent(20).iter().any(|n| n.text.contains("却还挂着")));
    r.pass(10_000);
    assert!(r.sim.open_on(&s).len() <= 2, "最多只剩重新挂的那一对");
}

#[test]
fn a_setting_that_was_not_saved_never_shows_up_later() {
    let mut r = rig(20.0, &[]);
    r.wait("都挂上", 20, || r.sim.open().len() >= 8);
    let change = [("PREOPEN_SHARES".to_string(), Some("50".to_string()))].into();
    r.eng().store.break_writes(true);
    let said = r.block(r.app().control.apply(&change, "测试")).unwrap_err();
    assert!(said.contains("没有生效") || said.contains("保存不了"), "{said}");
    r.eng().store.break_writes(false);
    r.wait("写回去了", 20, || r.eng().store.backlog() == 0 && !r.eng().store.is_failing());
    r.restart();
    assert!(r.app().control.saved().is_empty(), "{:?}", r.app().control.saved());
    r.pass(30_000);
    assert!(r.pairs().iter().all(|p| p.shares == preopen::util::num::Shares::whole(10)));
}

#[test]
fn a_gap_in_the_listings_is_looked_past() {
    // 中间 40 分钟的场次从来不发布，之后的照常
    let mut r =
        Rig::prepare(Opts { at: NOON + 10_000, speed: 60.0, lag_ms: 3_000, ahead_min: 30, env: env(&[("PREOPEN_AHEAD_MINUTES", "30")]) });
    let gap = (NOON + 35 * MIN, NOON + 75 * MIN);
    r.sim.st.lock().never_listed = gap;
    r.start();
    r.wait("前面的都挂上", 20, || r.sim.open().len() >= 10);
    // 缺口过后的第一场，在 NOON+45 分发布；不能等到缺口快过完才看见
    r.until(NOON + 53 * MIN);
    assert!(!r.sim.open_on(&slug(gap.1)).is_empty(), "缺口后面的场次没挂上：{}", r.describe());
}

#[test]
fn old_fills_leave_memory_but_not_the_books() {
    let r = rig(60.0, &[]);
    let start = NOON + 10 * MIN;
    let s = slug(start);
    r.wait("这一场挂上", 20, || r.sim.open_on(&s).len() == 2);
    assert_eq!(r.sim.fill(&s, 1, 10), 1);
    r.until(start + 5 * MIN);
    r.sim.resolve(&s, 1);
    r.wait("结算", 30, || r.pair(&s).is_some_and(|p| p.accounted));
    let (p, later) = (r.pair(&s).unwrap(), r.clock.now_ms() + 8 * 24 * 60 * MIN);
    r.block(preopen::settlement::archive(&r.eng(), later));
    assert!(r.pair(&s).is_none(), "八天后移出内存");
    let eng = r.eng();
    let rows = r.block(preopen::review::rows_between(&eng, "", "")).unwrap();
    let same: Vec<_> = rows.iter().filter(|x| x.window == p.window).map(|x| (x.slug.clone(), x.pnl, x.accounted)).collect();
    assert!(
        rows.iter().any(|x| x.slug == p.slug && x.pnl == p.pnl),
        "复盘照样看得到，数字不变：{} 条，这一场 {same:?}，原来 {}",
        rows.len(),
        p.pnl
    );
    let old = r.block(eng.store.history(0, i64::MAX)).unwrap();
    assert!(old.iter().any(|x| x.slug == p.slug && x.pnl == p.pnl && x.result == p.result));
    // 赢的那场还没领：领取时仍认得它
    let known = r.block(eng.store.history_markets(vec![p.market_id.to_string(), "999".into()])).unwrap();
    assert_eq!(known.len(), 1);
}

#[test]
fn a_list_without_states_is_not_a_reason_to_withdraw() {
    let r = rig(20.0, &[]);
    r.wait("都挂上", 20, || r.sim.open().len() >= 8);
    r.sim.st.lock().bare_series = true;
    let before = r.sim.orders().iter().filter(|o| o.status == "CANCELLED").count();
    let from = r.sim.seen("series").len();
    r.wait("系列接口又读了几次", 60, || r.sim.seen("series").len() >= from + 2);
    r.pass(5_000);
    let early: Vec<_> = r.sim.orders().iter().filter(|o| o.status == "CANCELLED").map(|o| o.reason.clone()).collect();
    assert!(early.len() <= before + 2, "没写状态不等于出了问题：{} → {}，{}", before, early.len(), r.describe());
    // 单独读到真的停了，照样撤
    let s = slug(NOON + 30 * MIN);
    r.wait("这一场挂着", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.set_market(&s, "PAUSED", "OPEN");
    r.wait("撤掉", 60, || r.sim.open_on(&s).is_empty());
}

#[test]
fn freed_money_goes_to_the_nearest_windows() {
    // 资金只够 6 场，后面一整天的场次都在等钱：空出来的钱要给最近的几场，不能被很久以后的场次占住
    let e = env(&[("PREOPEN_MAX_OPEN_USD", "60"), ("PREOPEN_AHEAD_MINUTES", "1440")]);
    let r = Rig::new(Opts { at: NOON + 10_000, speed: 60.0, lag_ms: 3_000, ahead_min: 1440, env: e });
    r.wait("钱挂满了，其余等着", 30, || r.sim.open().len() == 12 && r.eng().queue.status().parked > 200);
    let farthest =
        |r: &Rig| r.pairs().iter().filter(|p| p.phase == Phase::Active).map(|p| (p.start_ms - r.clock.now_ms()) / MIN).max().unwrap_or(0);
    // 同时处理 4 个候选（和原项目一样），所以拿到钱的是排在最前的几场之一：最近 6 场是 5～30 分钟后
    let limit = 30 + 4 * 5 + 5;
    assert!(farthest(&r) <= limit, "刚启动时 {} 分钟后的场次占着钱", farthest(&r));
    // 一小时里陆续有场次到点撤掉、钱空出来
    for i in 1..=12 {
        r.until(NOON + (i * 5 + 3) * MIN);
        let far = farthest(&r);
        assert!(far <= limit, "第 {i} 次：{far} 分钟后的场次占着钱");
    }
}
