//! 端到端：改设置、暂停、紧急停止、止损、交接、领取、模拟运行。
mod common;

use std::sync::Arc;

use common::rig::{env, Opts, Rig, KEY, MAKER, NOON};
use common::sim::{Fault, Sim, E18};
use preopen::app::App;
use preopen::control::{Changes, Pick};
use preopen::order::pair::{LegState, Outcome, Pair, Phase};
use preopen::util::num::Usd;

const MIN: i64 = 60_000;

fn slug(start: i64) -> String {
    format!("btc-updown-5m-{}", start / 1000)
}

fn rig(speed: f64, extra: &[(&'static str, &str)]) -> Rig {
    let mut e = env(&[("PREOPEN_AHEAD_MINUTES", "30")]);
    e.extend(env(extra));
    Rig::new(Opts { at: NOON + 10_000, speed, lag_ms: 3_000, ahead_min: 30, env: e })
}

/// 五场都挂着（5～30 分钟后开场的）。
fn settled(r: &Rig, levels: usize) {
    r.wait("能挂的场次都挂上", 20, || r.sim.open().len() >= 5 * 2 * levels && r.eng().queue.status().running == 0);
}

fn change(pairs: &[(&str, &str)]) -> Changes {
    pairs.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect()
}

fn hashes(r: &Rig) -> Vec<String> {
    let mut v: Vec<String> = r.sim.open().into_iter().map(|o| o.hash).collect();
    v.sort();
    v
}

#[test]
fn settings_change_without_a_restart() {
    let r = rig(5.0, &[("PREOPEN_LEVELS", "47x20")]);
    settled(&r, 2);
    let before = hashes(&r);
    let c = r.app().control.clone();
    // 撤单时间：不动挂单
    let p = c.preview(&change(&[("PREOPEN_CANCEL_SECONDS", "15")])).unwrap();
    assert_eq!((p.impact.withdraw.1, p.changed.len()), (0, 1));
    r.block(c.apply(&change(&[("PREOPEN_CANCEL_SECONDS", "15")]), "测试")).unwrap();
    assert_eq!(hashes(&r), before);
    assert!(r.pairs().iter().all(|p| p.cancel_ms == p.start_ms - 15_000));
    // 在上面插一档：原来的 47×20 挪到第 3 档，不撤
    let p = c.preview(&change(&[("PREOPEN_LEVELS", "48x15,47x20")])).unwrap();
    assert_eq!(p.impact.withdraw.1, 0, "{p:?}");
    r.block(c.apply(&change(&[("PREOPEN_LEVELS", "48x15,47x20")]), "测试")).unwrap();
    r.wait("只补新的一档", 20, || r.sim.open().len() >= 5 * 2 * 3);
    assert!(before.iter().all(|h| hashes(&r).contains(h)), "原来的单一张都没撤");
    // 改第一档价格：预告会撤多少，撤掉后按新价格重挂
    let p = c.preview(&change(&[("PREOPEN_PRICE_CENTS", "50")])).unwrap();
    assert!(p.impact.withdraw.1 >= 10 && !p.warnings.is_empty());
    r.block(c.apply(&change(&[("PREOPEN_PRICE_CENTS", "50")]), "测试")).unwrap();
    let priced = |r: &Rig, cents: u128| r.sim.open().iter().filter(|o| o.maker * 100 / o.amount == cents).count();
    r.wait("旧价撤光、新价挂上", 60, || priced(&r, 49) == 0 && priced(&r, 50) >= 8);
    assert_eq!(r.sim.st.lock().duplicates, 0);
    // 不合规的值整体拒绝，什么都不变
    let e = c.preview(&change(&[("PREOPEN_EXPIRY_SECONDS", "300")])).unwrap_err();
    assert!(!e.is_empty());
    assert!(c.preview(&change(&[("DRY_RUN", "false")])).unwrap_err().contains("配置文件"));
    r.eng().lock().book.audit().unwrap();
}

#[test]
fn placed_orders_can_stay_as_they_are() {
    let r = rig(20.0, &[("PREOPEN_KEEP_PLACED", "on")]);
    settled(&r, 1);
    let before = hashes(&r);
    let c = r.app().control.clone();
    let p = c.preview(&change(&[("PREOPEN_PRICE_CENTS", "45")])).unwrap();
    assert!(p.impact.withdraw.1 == 0 && p.impact.stay.1 >= 10);
    r.block(c.apply(&change(&[("PREOPEN_PRICE_CENTS", "45")]), "测试")).unwrap();
    let next = NOON + 35 * MIN;
    r.wait("新发布的场次按新价格挂", 90, || r.sim.orders_on(&slug(next)).len() == 2);
    assert!(r.sim.orders_on(&slug(next)).iter().all(|o| o.maker * 100 / o.amount == 45));
    let now = r.clock.now_ms();
    let still = r.sim.open().iter().filter(|o| before.contains(&o.hash)).count();
    let due = r.pairs().iter().filter(|p| p.cancel_ms > now && before.contains(&p.up.as_ref().unwrap().hash.to_string())).count();
    assert_eq!(still, due * 2, "没到撤单时间的旧单都原样留着");
}

#[test]
fn windows_kept_as_placed_never_get_another_level() {
    // 已挂的保持原样：换了档位表以后，旧场次一档都不能加，连改设置那一瞬间也不行
    let env = [("PREOPEN_KEEP_PLACED", "on"), ("PREOPEN_MARKETS", "btc5,eth5,bnb5"), ("PREOPEN_LEVELS", "48x10,47x10")];
    let r = rig(5.0, &env);
    r.wait("都挂上", 30, || r.sim.open().len() >= 3 * 4 * 6);
    r.wait("没有正在发的", 20, || r.eng().queue.status().running == 0 && r.eng().queue.is_empty());
    let count = |r: &Rig| {
        let mut m = std::collections::BTreeMap::new();
        r.sim.st.lock().orders.values().for_each(|o| *m.entry(o.market).or_insert(0) += 1);
        m
    };
    let before = count(&r);
    let c = r.app().control.clone();
    for (price, ladder) in [("46", "45x10,44x10"), ("47", "46x20,45x20,44x20,43x20"), ("46", "44x30"), ("45", "44x10,43x10,42x10,41x10")] {
        r.eng().bells.scan.notify_one(); // 正好在扫描的时候改
        r.block(c.apply(&change(&[("PREOPEN_PRICE_CENTS", price), ("PREOPEN_LEVELS", ladder)]), "测试")).unwrap();
        r.eng().bells.scan.notify_one();
        r.pass(4_000);
        let now = count(&r);
        for (market, n) in &before {
            assert_eq!(now[market], *n, "换成 {ladder} 以后，市场 {market} 多了单");
        }
    }
}

#[test]
fn settings_survive_a_restart() {
    let mut r = rig(5.0, &[]);
    settled(&r, 1);
    r.block(r.app().control.apply(&change(&[("PREOPEN_SHARES", "12"), ("PREOPEN_MAX_DAILY_LOSS_USD", "77")]), "测试")).unwrap();
    r.restart();
    let live = r.eng().live();
    assert_eq!((live.config.preopen.levels[0].shares, live.config.preopen_max_daily_loss), (12, Usd::whole(77)));
    assert!(r.app().control.acts().iter().any(|a| a.what.contains("10 → 12")));
}

#[test]
fn pause_resume_and_emergency_stop() {
    let mut r = rig(5.0, &[("PREOPEN_LEVELS", "48x10,47x10,46x10,45x10,44x10")]);
    settled(&r, 6);
    let c = r.app().control.clone();
    let said = r.block(c.pause("测试"));
    assert!(said.contains("撤掉") && !said.contains('⚠'), "{said}");
    assert!(r.sim.open().is_empty());
    r.pass(10_000);
    assert!(r.sim.open().is_empty() && r.eng().hold().unwrap().contains("暂停"));
    // 重启后仍然暂停
    r.restart();
    r.pass(20_000);
    assert!(r.sim.open().is_empty());
    let c = r.app().control.clone();
    c.resume("测试", false).unwrap();
    r.wait("恢复后重新挂上（撤单不算失败次数）", 40, || r.sim.open().len() >= 4 * 2 * 6);
    assert_eq!(r.sim.st.lock().duplicates, 0, "重挂用了新的盐");
    let said = r.block(c.emergency("测试"));
    assert!(said.contains("紧急停止") && r.sim.open().is_empty(), "{said}");
    assert!(c.resume("测试", false).unwrap_err().contains("再确认"));
    assert!(c.resume("测试", true).is_ok());
}

#[test]
fn a_pause_says_what_it_could_not_withdraw() {
    let r = rig(5.0, &[]);
    settled(&r, 1);
    r.sim.fault("remove", Fault::Status(503, "service_unavailable"), 3);
    let said = r.block(r.app().control.pause("测试"));
    assert!(said.contains("没撤成"), "{said}");
    r.wait("之后自动接着撤完", 30, || r.sim.open().is_empty());
}

#[test]
fn picked_orders_are_withdrawn_alone() {
    let r = rig(5.0, &[]);
    settled(&r, 1);
    let s = slug(NOON + 20 * MIN);
    let said = r.block(r.app().control.cancel("测试", Pick::Window(s.clone())));
    assert!(said.contains("撤掉 2 张"), "{said}");
    assert!(r.sim.open().len() >= 8 && r.sim.open_on(&s).is_empty());
}

#[test]
fn the_loss_line_trips_and_survives_a_restart() {
    let mut r = rig(60.0, &[("PREOPEN_MAX_DAILY_LOSS_USD", "9"), ("PREOPEN_SHARES", "20")]);
    let s = slug(NOON + 10 * MIN);
    r.wait("挂上", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.fill(&s, 1, 20);
    r.until(NOON + 15 * MIN);
    r.sim.resolve(&s, 2); // 涨 20 份全亏：−$9.80
    r.wait("触发止损，撤掉全部挂单", 40, || {
        r.eng().blocked().is_some_and(|w| w.contains("预挂止损")) && r.sim.open().is_empty()
    });
    let placed = r.sim.orders().len();
    r.restart();
    r.pass(MIN);
    assert_eq!(r.sim.orders().len(), placed, "重启绕不过止损");
    // 把线改大：马上恢复
    r.block(r.app().control.apply(&change(&[("PREOPEN_MAX_DAILY_LOSS_USD", "50")]), "测试")).unwrap();
    r.wait("恢复挂单", 40, || r.sim.orders().len() > placed);
}

#[test]
fn a_card_line_stops_that_card_alone() {
    let r = rig(60.0, &[("PREOPEN_MARKETS", "btc5,eth5"), ("PREOPEN_CARD_MAX_DAILY_LOSS_USD", "9"), ("PREOPEN_SHARES", "20")]);
    let s = slug(NOON + 10 * MIN);
    r.wait("两张卡都挂上", 20, || r.sim.open_on(&s).len() == 2 && r.sim.open_on(&s.replace("btc", "eth")).len() == 2);
    r.sim.fill(&s, 1, 20);
    r.until(NOON + 15 * MIN);
    r.sim.resolve(&s, 2);
    let resting = |r: &Rig, key: &str| r.pairs().iter().filter(|p| p.key == key && p.phase == Phase::Active).count();
    r.wait("只停 BTC", 40, || resting(&r, "BTC-5M") == 0 && resting(&r, "ETH-5M") > 0);
    r.pass(6 * MIN);
    assert!(resting(&r, "BTC-5M") == 0 && resting(&r, "ETH-5M") > 0);
    let live = r.eng().live();
    let why = {
        let e = r.eng();
        let st = e.lock();
        e.judge(&st, &live, |j| j.withdrawing())
    };
    assert_eq!(why, None, "整体没有停");
}

#[test]
fn the_old_robot_and_this_one_never_share_an_account() {
    // 另一个预挂程序（同一账户、同样的盐）已经挂着单，本程序的账本是空的
    let mut first = rig(5.0, &[]);
    settled(&first, 1);
    let orders: Vec<_> = first.sim.open();
    first.stop();
    let env = first.env.clone();
    let mut r = Rig::prepare(Opts { at: first.clock.now_ms(), speed: 5.0, lag_ms: 3_000, ahead_min: 30, env: vec![] });
    {
        // 把那些单搬到新的模拟交易所里，账本换成新的
        let from = first.sim.st.lock();
        let mut to = r.sim.st.lock();
        (to.markets, to.by_slug, to.orders, to.by_id) =
            (from.markets.clone(), from.by_slug.clone(), from.orders.clone(), from.by_id.clone());
    }
    for (k, v) in env {
        if !matches!(k.as_str(), "PREDICT_API_BASE" | "BSC_RPC_URL" | "PREOPEN_DB" | "BACKUP_DIR") {
            r.env.insert(k, v);
        }
    }
    r.start();
    r.wait("认出别的预挂程序的单，先不挂", 30, || r.eng().hold().is_some_and(|w| w.contains("旧机器人")));
    r.pass(20_000);
    assert_eq!(r.sim.orders().len(), orders.len(), "一张都没多挂");
    assert_eq!(r.sim.open().len(), orders.len(), "也绝不擅自撤它的单");
    // 人工确认撤掉之后才开始
    let said = r.block(r.app().control.settle_foreign("测试", true)).unwrap();
    assert!(said.contains("撤掉"), "{said}");
    r.wait("开始挂自己的", 40, || r.sim.open().len() >= 8 && r.eng().hold().is_none());
}

#[test]
fn an_adopted_ledger_keeps_the_orders() {
    // 账本一起搬过来：原单接管，排队位置不丢
    let mut r = rig(5.0, &[]);
    settled(&r, 1);
    let before = hashes(&r);
    r.stop();
    r.start();
    r.wait("接管完成", 20, || r.eng().hold().is_none());
    r.pass(10_000);
    assert!(before.iter().all(|h| hashes(&r).contains(h)));
    assert_eq!(r.sim.st.lock().duplicates, 0);
}

#[test]
fn a_win_is_redeemed_once() {
    let r = rig(60.0, &[("LIVE_AUTO_REDEEM", "on")]);
    let s = slug(NOON + 10 * MIN);
    r.wait("挂上", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.fill(&s, 1, 10);
    let id = r.sim.st.lock().by_slug[&s];
    r.until(NOON + 15 * MIN);
    r.sim.resolve(&s, 1);
    {
        let row = |market: u64, set: i64, shares: u128| {
            serde_json::json!({"amount": (shares * E18).to_string(), "market": {"id": market, "title": "一场"},
                               "outcome": {"indexSet": set, "name": "Up", "onChainId": Sim::token(market, set)}})
        };
        let mut st = r.sim.st.lock();
        // 另一个市场不是本程序成交的：不碰
        st.positions = vec![row(id, 1, 10), row(id, 2, 3), row(999_999, 1, 50)];
    }
    r.wait("赢了的自动领取", 60, || r.sim.st.lock().sent_tx.len() == 1);
    r.pass(25 * MIN);
    assert_eq!(r.sim.st.lock().sent_tx.len(), 1, "同一份持仓只领一次");
    let sum = r.eng().redeem.summary();
    assert_eq!(sum.counts.get("已领、Predict 仍列着"), Some(&1), "{sum:?}");
}

#[test]
fn an_emergency_stop_also_stops_the_redeeming() {
    let r = rig(60.0, &[("LIVE_AUTO_REDEEM", "on")]);
    let s = slug(NOON + 10 * MIN);
    r.wait("挂上", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.fill(&s, 1, 10);
    let id = r.sim.st.lock().by_slug[&s];
    r.until(NOON + 14 * MIN);
    let said = r.block(r.app().control.emergency("测试"));
    assert!(said.contains("紧急停止"), "{said}");
    r.sim.resolve(&s, 1);
    r.sim.st.lock().positions = vec![serde_json::json!({"amount": (10 * E18).to_string(), "market": {"id": id, "title": "一场"},
        "outcome": {"indexSet": 1, "name": "Up", "onChainId": Sim::token(id, 1)}})];
    r.wait("照常结算", 60, || r.pair(&s).is_some_and(|p| p.accounted));
    r.pass(30 * MIN);
    assert!(r.sim.st.lock().sent_tx.is_empty(), "紧急停止期间不发链上交易");
    r.app().control.resume("测试", true).unwrap();
    r.wait("恢复以后再领", 60, || r.sim.st.lock().sent_tx.len() == 1);
}

#[test]
fn a_dry_run_sends_nothing() {
    let mut o = Opts {
        at: NOON + 10_000,
        speed: 20.0,
        lag_ms: 3_000,
        ahead_min: 30,
        env: env(&[("DRY_RUN", "true"), ("PREOPEN_LEVELS", "47x10")]),
    };
    o.env.push(("PREOPEN_AHEAD_MINUTES", "30".into()));
    let mut r = Rig::prepare(o);
    r.env.insert("PREOPEN_DRY_DB".into(), r.dir.path().join("dry.sqlite3").display().to_string());
    r.start();
    let resting = |r: &Rig| r.pairs().iter().filter(|p| p.phase == Phase::Active && p.placed_ms > 0).count();
    r.wait("模拟挂上", 20, || resting(&r) >= 10);
    r.restart();
    r.pass(30_000);
    assert!(resting(&r) >= 8, "重启后接管模拟单");
    r.until(NOON + 15 * MIN);
    let kinds: std::collections::BTreeSet<&str> = r.sim.st.lock().seen.iter().map(|s| s.kind).collect();
    assert!(!kinds.contains("place") && !kinds.contains("remove") && !kinds.contains("auth"), "{kinds:?}");
    assert!(r.sim.orders().is_empty() && r.sim.st.lock().sent_tx.is_empty());
    assert!(r.pairs().iter().any(|p| p.phase != Phase::Active), "到点照样走撤单流程");
}

#[test]
fn only_one_instance_uses_a_ledger() {
    let r = rig(1.0, &[]);
    let second = App::start(preopen::app::Boot { env: r.env.clone(), clock: r.clock.clone(), quotes: false });
    assert!(second.err().unwrap().contains("已经有一个实例"));
}

#[test]
fn a_wrong_confirmation_never_trades() {
    for (k, v) in [("LIVE_CONFIRM", "0x0000000000000000000000000000000000000001"), ("LIVE_TRADING_ALLOWED", "off"), ("LIVE", "pause")] {
        let r = rig(20.0, &[(k, v)]);
        r.pass(30_000);
        assert!(r.sim.orders().is_empty(), "{k}={v} 时不下单");
    }
    let _ = (KEY, MAKER);
}

#[test]
fn a_database_locked_by_someone_else() {
    let r = rig(20.0, &[]);
    settled(&r, 1);
    let other = rusqlite::Connection::open(r.eng().store.path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let s = slug(NOON + 10 * MIN);
    r.wait("锁着的时候照样到点撤单", 60, || {
        r.clock.now_ms() > NOON + 10 * MIN - 9_000 || r.sim.open_on(&s).is_empty() && r.sim.orders_on(&s).len() == 2
    });
    assert!(r.sim.open_on(&s).is_empty() && r.clock.now_ms() < NOON + 10 * MIN - 9_000);
    other.execute_batch("ROLLBACK").unwrap();
    r.wait("放开后写回去", 20, || r.eng().store.backlog() == 0 && !r.eng().store.is_failing());
}

/// 结算口径：同一场里两边都成交时先对冲。
#[test]
fn both_sides_filled_is_a_sure_small_win() {
    let r = rig(60.0, &[]);
    let s = slug(NOON + 10 * MIN);
    r.wait("挂上", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.fill(&s, 1, 10);
    r.sim.fill(&s, 2, 10);
    r.until(NOON + 15 * MIN);
    r.sim.resolve(&s, 2);
    let done = |r: &Rig| r.pair(&s).filter(|p| p.accounted);
    r.wait("结算", 40, || done(&r).is_some());
    let p: Arc<Pair> = done(&r).unwrap();
    assert_eq!((p.pnl, p.result), (Usd::cents(20), Some(Outcome::Down)));
}

#[test]
fn pausing_asks_once_for_each_order() {
    // 撤单循环和暂停命令同时看到同一批单：每张只撤一次，不白费额度
    let r = rig(5.0, &[("PREOPEN_MARKETS", "btc5,eth5,bnb5"), ("PREOPEN_LEVELS", "48x10,47x10,46x10")]);
    r.wait("一百张以上都挂上", 30, || r.sim.open().len() >= 110 && r.eng().queue.status().running == 0);
    r.sim.forget_seen();
    let had = r.sim.open().len();
    let said = r.block(r.app().control.pause("测试"));
    r.pass(3_000);
    let asked: usize = r.sim.seen("remove").iter().map(|s| s.ids).sum();
    assert!(r.sim.open().is_empty() && asked <= had + 8, "挂着 {had} 张，请求里一共 {asked} 张；{said}");
    assert!(!said.contains("已不在盘口"), "{said}");
}

#[test]
fn a_cancel_held_up_by_the_limit_is_sent_again_soon_and_counted() {
    let start = NOON + 10 * MIN;
    let r = Rig::new(Opts { at: NOON - 2_000, speed: 60.0, lag_ms: 3_000, ahead_min: 10, env: env(&[("PREOPEN_AHEAD_MINUTES", "10")]) });
    let s = slug(start);
    r.wait("挂上", 10, || r.pair(&s).is_some_and(|p| p.placed_ms > 0));
    // 早点设好：60 倍速下一秒只有 17 毫秒，机器一忙，撤单会赶在前面
    r.until(start - 70_000);
    use preopen::metrics::Stage;
    let m = r.eng().metrics.clone();
    let had = m.count(Stage::CancelDone); // 前一场正常撤的已经记过了，等的是自己这一场
    r.sim.fault("remove", Fault::Status(429, "too_many_requests"), 2);
    r.until(start - 20_000);
    r.wait("撤掉", 20, || r.sim.open_on(&s).is_empty());
    assert!(r.clock.now_ms() < start - 12_000, "被限流两次也在到期前撤掉，剩 {} 毫秒", start - r.clock.now_ms());
    r.wait("晚撤成的也算进统计", 5, || m.count(Stage::CancelDone) > had);
    // 60 倍速：现实的 1 毫秒是模拟的 60 毫秒；两次各等一秒 = 现实 33 毫秒以上
    assert!(m.count(Stage::CancelDrift) >= 1 && m.summary(Stage::CancelDone).max > 30.0, "{:?}", m.summary(Stage::CancelDone));
}

#[test]
fn a_new_protocol_win_is_redeemed_through_the_gateway() {
    let start = NOON + 10 * MIN;
    let mut r = Rig::prepare(Opts {
        at: NOON - 2_000,
        speed: 60.0,
        lag_ms: 3_000,
        ahead_min: 10,
        env: env(&[("PREOPEN_AHEAD_MINUTES", "10"), ("PREOPEN_PREDICT_PROTOCOL", "on"), ("LIVE_AUTO_REDEEM", "on")]),
    });
    r.sim.st.lock().v2_cards = vec![preopen::market::CardId::of_key("BTC-5M").unwrap()];
    r.start();
    let s = slug(start);
    r.wait("挂上", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.fill(&s, 1, 10);
    let id = r.sim.st.lock().by_slug[&s];
    r.until(start + 5 * MIN);
    r.sim.resolve(&s, 1);
    // 新协议的持仓编号 = 条件编号后面接一个字节的结果序号
    let position = alloy_primitives::U256::from(id) * alloy_primitives::U256::from(256u64) + alloy_primitives::U256::from(1u64);
    r.sim.st.lock().positions = vec![serde_json::json!({"amount": (10 * E18).to_string(), "market": {"id": id, "title": "一场"},
        "outcome": {"indexSet": 1, "name": "Up", "positionId": position.to_string()}})];
    r.wait("自动领取", 60, || r.sim.st.lock().sent_tx.len() == 1);
    let gateway = r.eng().wallet.contracts.predict_gateway;
    let raw = r.sim.st.lock().raw_tx[0].clone();
    assert!(raw.windows(20).any(|w| w == gateway.as_slice()), "发给 Gateway 合约");
}

/// 账本文件里现在的内容。
fn on_disk(r: &Rig) -> std::collections::BTreeMap<String, String> {
    let c = rusqlite::Connection::open(r.dir.path().join("preopen.sqlite3")).unwrap();
    let mut q = c.prepare("SELECT slug, body FROM pairs").unwrap();
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn a_lost_key_never_touches_the_real_ledger() {
    let mut r = rig(60.0, &[]);
    r.wait("挂上", 20, || r.sim.open().len() >= 10);
    r.stop();
    let (before, resting, good) = (on_disk(&r), r.sim.open().len(), r.env.clone());
    assert!(before.values().any(|b| b.contains("\"open\"")));
    // 忘了放私钥、私钥抄错、账户地址写错：都打不开账户，但绝不能把真实账本当成模拟的去“撤”
    for (name, value) in [("PREDICT_PRIVATE_KEY", ""), ("PREDICT_PRIVATE_KEY", "0x1234"), ("PREDICT_ACCOUNT", "不是地址")] {
        r.env.insert(name.into(), value.into());
        r.start();
        let eng = r.eng();
        assert!(!eng.closed.is_empty(), "{name}={value}");
        r.pass(3 * MIN); // 期间有场次过了撤单时间
        assert_eq!(on_disk(&r), before, "{name}={value}：账本一个字都不能改");
        assert!(r.sim.seen("remove").is_empty() && r.sim.seen("remove-hash").is_empty(), "什么都没发");
        let told = eng.notes.recent(5).iter().any(|n| n.text.contains("账户没有打开") && n.text.contains("撤不了"));
        assert!(told, "{:?}", eng.notes.recent(5));
        assert!(eng.cancel_alive(), "看门狗不会反复重启它");
        r.stop();
        r.env = good.clone();
    }
    assert!(r.sim.open().len() <= resting);
    // 打不开时按暂停：说清楚没撤成，并且记下来
    r.env.insert("PREDICT_PRIVATE_KEY".into(), "".into());
    r.start();
    let said = r.block(r.app().control.pause("测试"));
    assert!(said.contains("一张单都没撤"), "{said}");
    assert!(r.app().control.resume("测试", true).is_err());
    r.stop();
    // 改好以后：接管原来的单，不重复挂；刚才按的暂停还算数
    r.env = good;
    r.start();
    r.wait("接管后按暂停撤掉", 20, || r.sim.open().is_empty());
    r.app().control.resume("测试", true).unwrap();
    r.wait("恢复挂单", 20, || r.sim.open().len() >= 6);
    let a = common::life::audit(&r);
    assert!(a.wrong.is_empty(), "{:?}", a.wrong);
}

#[test]
fn a_ledger_belongs_to_one_account_and_one_mode() {
    let mut r = rig(60.0, &[]);
    r.wait("挂上", 20, || r.sim.open().len() >= 4);
    r.stop();
    let (before, good) = (on_disk(&r), r.env.clone());
    // 换了钱包，旧账户的单还没结清
    r.env.insert("PREDICT_PRIVATE_KEY".into(), format!("0x{}", "02".repeat(32)));
    r.start();
    assert!(r.eng().closed.contains(common::rig::MAKER), "{}", r.eng().closed);
    assert_eq!(on_disk(&r), before);
    r.stop();
    // 模拟运行指到了真实账本
    r.env = good.clone();
    r.env.insert("DRY_RUN".into(), "true".into());
    r.env.insert("PREOPEN_DRY_DB".into(), good["PREOPEN_DB"].clone());
    r.start();
    assert!(r.eng().closed.contains("不能混用"), "{}", r.eng().closed);
    assert_eq!(on_disk(&r), before);
    r.stop();
    r.env = good;
    r.start();
    assert!(r.eng().closed.is_empty());
}

#[test]
fn a_crash_in_the_middle_of_placing_leaves_nothing_unattended() {
    let r = rig(60.0, &[]);
    r.wait("挂上", 20, || r.sim.open().len() >= 4);
    let n = r.eng().panics();
    r.eng().bells.trip_up.store(true, std::sync::atomic::Ordering::Relaxed);
    r.wait("崩溃一次", 30, || r.eng().panics() == n + 1);
    r.wait("位置还回来了", 5, || r.eng().lock().placing.is_empty() && r.eng().queue.status().running == 0);
    let odd = |r: &Rig| r.pairs().iter().filter(|p| p.reason.contains("中途出错")).cloned().collect::<Vec<_>>();
    assert_eq!(odd(&r).len(), 1, "留着记录、交给撤单循环核对");
    assert!(odd(&r)[0].legs().all(|(_, l)| l.state == LegState::Unknown));
    r.wait("有提醒", 5, || r.eng().notes.recent(10).iter().any(|n| n.text.contains("崩溃")));
    // 别的场次照挂；这一场等签名过期后确认从未下成
    let (had, slug) = (r.pairs().len(), odd(&r)[0].slug.clone());
    r.wait("接着挂别的", 30, || r.pairs().len() > had + 1);
    r.wait("核对清楚", 60, || r.pair(&slug).is_some_and(|p| p.accounted));
}

#[test]
fn resuming_under_the_account_line_says_what_to_do() {
    let r = rig(60.0, &[("LIVE_MAX_DAILY_LOSS_USD", "9"), ("PREOPEN_SHARES", "20")]);
    let c = &r.app().control;
    r.wait("挂上", 20, || r.sim.open().len() >= 8);
    let start = NOON + 10 * MIN;
    let s = slug(start);
    r.wait("这一场挂上", 20, || r.sim.open_on(&s).len() == 2);
    r.sim.fill(&s, 1, 20);
    r.until(start + 5 * MIN);
    r.sim.resolve(&s, 2);
    r.wait("亏到线，全部撤掉", 40, || r.eng().lock().gate.kill.is_some() && r.sim.open().is_empty());
    // 还在线下：按恢复解除不了，要说清楚怎么办，记录也不能丢
    let said = c.resume("测试", true).unwrap_err();
    assert!(said.contains("停机线改到大于") && said.contains("0 点自动恢复"), "{said}");
    assert!(r.eng().lock().gate.kill.is_some());
    // 同时按过暂停的：暂停解除，但说明还停着
    r.block(c.pause("测试"));
    let said = c.resume("测试", true).unwrap();
    assert!(said.contains("还不会挂单") && said.contains("停机线"), "{said}");
    // 改线之后恢复挂单
    r.block(c.apply(&change(&[("LIVE_MAX_DAILY_LOSS_USD", "50")]), "测试")).unwrap();
    r.wait("重新挂上", 30, || r.eng().lock().gate.kill.is_none() && r.sim.open().len() >= 6);
}

#[test]
fn the_hard_switch_withdraws_everything_whatever_the_console_saved() {
    // 控制台进不去时的后备办法：在配置文件里关掉硬开关再重启
    let mut r = rig(10.0, &[]);
    settled(&r, 1);
    r.block(r.app().control.apply(&change(&[("LIVE", "on"), ("PREOPEN_MAX_DAILY_LOSS_USD", "50")]), "测试")).unwrap();
    r.wait("都挂着", 40, || r.sim.open().len() >= 8);
    r.stop();
    assert!(r.sim.open().len() >= 6, "停止时留在盘口");
    r.env.insert("LIVE_TRADING_ALLOWED".into(), "off".into());
    r.start();
    r.wait("全部撤掉", 30, || r.sim.open().is_empty());
    let sent = r.sim.orders().len();
    r.pass(MIN);
    assert_eq!(r.sim.orders().len(), sent, "不再挂新的");
    assert!(r.eng().blocked().is_some_and(|w| w.contains("LIVE_TRADING_ALLOWED")), "{:?}", r.eng().blocked());
}
