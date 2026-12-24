//! 三组模拟的端到端测试：真程序接在模拟交易所、模拟推送和模拟币安上，时间加速。

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::bench::{Bench, M};
use common::rig::NOON;
use common::sim::Fault;
use preopen::control::Changes;
use preopen::lab::db::unsqueeze;
use serde_json::Value;

#[test]
fn the_groups_run_side_by_side_without_a_single_order() {
    let b = Bench::new(40.0, &[]);
    b.run_to(NOON + 41 * M);
    b.settle();
    let keep = std::env::var("KEEP_LAB").unwrap_or_default();
    if !keep.is_empty() {
        let _ = std::fs::remove_file(&keep);
        b.db().execute(&format!("VACUUM INTO '{keep}'"), []).unwrap();
    }
    let text = b.recheck();
    let checked = b.against_the_floor();
    println!("{text}\n和模拟交易所逐笔核对 {checked} 处");
    b.no_orders();
    assert!(b.count("SELECT COUNT(*) FROM rounds WHERE result IS NOT NULL") >= 6 && checked > 500);
    assert_eq!(
        b.count("SELECT COUNT(*) FROM rounds WHERE missed > 0 OR marks LIKE '%\"missed\"%'"),
        b.count("SELECT COUNT(*) FROM rounds WHERE start=1798031100000 AND marks LIKE '%\"missed\"%'"),
        "只有启动时已经过了时点的那一场有错过的"
    );
    // A 组和同时点对照每场两边都挂；A 组发布后就挂，对照开场前 300 秒才挂
    for (start, (a, _)) in b.orders("A", "strict") {
        assert_eq!(a.len(), 2, "{start}");
    }
    for (start, (o, note)) in b.orders("A2", "strict").into_iter().skip(1) {
        assert!(o.iter().all(|x| (start - x.sent - 300_000).abs() < 3_000 || start - x.sent <= 240_000), "{start} {o:?} {note}");
    }
    // 推送：要了压缩、心跳都应了、同时只订阅近处的几场
    let p = &b.push;
    assert_eq!((p.plain.load(Ordering::Relaxed), p.unanswered.load(Ordering::Relaxed)), (0, 0));
    assert!(p.sent.load(Ordering::Relaxed) > 200 && p.most.load(Ordering::Relaxed) <= 3 && p.connects.load(Ordering::Relaxed) == 2);
    assert_eq!(b.count("SELECT COUNT(*) FROM links WHERE kind <> 'start'"), 0);
    // 成绩页、文字版、导出都出得来
    let page = preopen::lab::view::page(&b.r.eng(), 0);
    assert_eq!(page["past"]["groups"].as_array().unwrap().len(), 4);
    assert!(page["past"]["feeds"][0]["today"]["count"].as_u64().unwrap() > 1_000, "{}", page["past"]["feeds"]);
    let dir = b.r.dir.path().join("out");
    let files = preopen::lab::view::export(&b.r.dir.path().join("lab.sqlite3"), &dir).unwrap();
    assert_eq!(files.len(), 7, "{files:?}");
    let same = preopen::lab::view::compare(&dir.join("lab.sqlite3"), &dir.join("lab.sqlite3")).unwrap();
    assert!(same["pairs"][0]["count"].as_u64().unwrap() > 1_000 && same["pairs"][0]["p99"] == 0.0, "{same}");
    assert!(same["pairs"][1]["count"].as_u64().unwrap() > 10, "盘口抽样存下的：{same}");
}

#[test]
fn lost_feeds_stop_new_orders_and_come_back() {
    let b = Bench::new(40.0, &[]);
    let start = NOON + 15 * M;
    b.run_to(start - 330_000);
    // 币安断了：B、C 不挂，只看盘口的对照组照挂；盘口推送也断了：改成轮询
    b.push.cut(Some(true), Some(true));
    b.run_to(start - 170_000);
    b.push.cut(Some(false), Some(false));
    b.run_to(start + 17 * M);
    b.settle();
    let row = |g: &str| b.orders(g, "strict")[&start].clone();
    for g in ["B", "C"] {
        let (o, note) = row(g);
        assert!(o.is_empty() && note.starts_with("行情断流"), "{g}：{o:?} {note}");
    }
    assert_eq!(row("A2").0.len(), 2);
    // 断线记下了：两路各一次，都断了两分多钟
    let c = b.db();
    let mut q = c.prepare("SELECT kind, ms FROM links WHERE kind <> 'start' ORDER BY kind").unwrap();
    let drops: Vec<(String, i64)> = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(drops.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(), ["book", "price"], "{drops:?}");
    assert!(drops.iter().all(|d| (140_000..200_000).contains(&d.1)), "{drops:?}");
    // 回来以后均线接上了：缺的秒从历史接口补，下一场照常有信号
    let marks = b.texts(&format!("SELECT marks FROM rounds WHERE start={}", start + 10 * M));
    let marks: Value = serde_json::from_str(&marks[0]).unwrap();
    assert!(marks.as_array().unwrap().iter().all(|m| m["signal"]["d"].is_f64()), "{marks}");
    let gaps = b.count("SELECT MAX(second) - MIN(second) + 1 - COUNT(*) FROM prices");
    assert_eq!(gaps, 0, "秒线一秒不缺");
    b.recheck();
    b.against_the_floor();
    b.no_orders();
}

#[test]
fn a_restart_keeps_every_simulated_order() {
    let mut b = Bench::new(40.0, &[]);
    let start = NOON + 15 * M;
    b.run_to(start - 230_000);
    let live = |b: &Bench| {
        let s = b.r.eng().lab.session().unwrap();
        let st = s.st.lock();
        st.rounds
            .values()
            .flat_map(|r| {
                r.stakes.iter().map(move |k| {
                    (r.start, k.group, k.scene, k.orders.iter().map(|o| (o.sent, o.live, o.ahead, o.price)).collect::<Vec<_>>())
                })
            })
            .collect::<Vec<_>>()
    };
    let before = live(&b);
    assert!(before.iter().any(|x| x.0 == start && x.1.key() == "A2" && x.3.len() == 2), "{before:?}");
    b.r.restart();
    b.r.wait("模拟重新跑起来", 20, || b.r.eng().lab.session().is_some());
    let after = live(&b);
    for x in &before {
        assert!(after.contains(x), "重启后少了 {x:?}");
    }
    // 该撤的到点照撤，接着记同一轮
    b.run_to(start + 11 * M);
    b.settle();
    assert_eq!(b.count("SELECT COUNT(*) FROM runs"), 1);
    let (o, _) = b.orders("A2", "strict")[&start].clone();
    assert!(o.iter().all(|x| x.filled().0 == x.shares || (start - x.pulled - 60_000).abs() < 3_000), "{o:?}");
    b.recheck();
    b.against_the_floor();
    // 停着的时候撤单时刻过去了：没人撤，到签名到期为止都算挂着
    let start = NOON + 30 * M;
    b.run_to(start - 100_000);
    let before = live(&b).into_iter().find(|x| x.0 == start && x.1.key() == "A2").unwrap();
    assert_eq!(before.3.len(), 2);
    b.r.stop();
    while b.r.clock.now_ms() < start + 20_000 {
        std::thread::sleep(Duration::from_millis(3));
    }
    b.r.start();
    b.run_to(start + 11 * M);
    b.settle();
    let (o, _) = b.orders("A2", "strict")[&start].clone();
    assert!(o.len() == 2 && o.iter().all(|x| x.pulled == 0 && x.gone == 0), "{o:?}");
    b.recheck();
    b.against_the_floor();
    b.no_orders();
}

#[test]
fn unanswered_cancels_hold_back_the_next_round() {
    // 份数开大：到撤单的时候一定还有没成交的
    let b = Bench::new(
        40.0,
        &[("LAB_PREDICT_WS", "off"), ("LAB_SHARES", "900"), ("LAB_MAX_RISK_USD", "5000"), ("LAB_A_MAX_RISK_USD", "50000")],
    );
    let start = NOON + 15 * M;
    b.run_to(start - 75_000);
    // 从撤单前到下一场的第一个时点，成交记录一直读不到：撤单没有回应、状态核实不了
    let count = b.r.sim.seen("matches").len();
    b.r.sim.fault("matches", Fault::Status(503, "service_unavailable"), 100_000);
    b.run_to(start + 20_000);
    b.r.sim.clear_faults();
    assert!(b.r.sim.seen("matches").len() > count + 20, "每 2 秒接着催");
    b.run_to(start + 17 * M);
    b.settle();
    let (o, _) = b.orders("A2", "strict")[&start].clone();
    assert!(o.iter().any(|x| x.pulled > 0 && x.gone == 0), "发出过撤单、一直没确认：{o:?}");
    // 下一场整场不挂，再下一场恢复
    let next = b.orders("A2", "strict");
    assert!(next[&(start + 5 * M)].0.is_empty() && next[&(start + 5 * M)].1.starts_with("上一场状态不明"), "{:?}", next[&(start + 5 * M)]);
    assert_eq!(next[&(start + 10 * M)].0.len(), 2);
    b.recheck();
    b.against_the_floor();
    b.no_orders();
}

#[test]
fn new_rules_start_a_new_book() {
    let b = Bench::new(40.0, &[]);
    let start = NOON + 10 * M;
    b.run_to(start + 30_000);
    let control = b.r.app().control.clone();
    let change = |k: &str, v: &str| b.r.rt.block_on(control.apply(&Changes::from([(k.to_string(), Some(v.to_string()))]), "测试"));
    // 填错的改不进去，正在跑的不受影响
    assert!(change("LAB_C_BP", "很多").unwrap_err().contains("LAB_C_BP"));
    let seen = control.preview(&Changes::from([("LAB_A_CENTS".into(), Some("47".into()))])).unwrap();
    assert!(seen.warnings.iter().any(|w| w.contains("重新开始记")), "{:?}", seen.warnings);
    change("LAB_A_CENTS", "47").unwrap();
    b.run_to(start + 17 * M);
    b.settle();
    // 上一轮只留下已经开场的；新一轮的 A 组按 47¢ 重新挂
    let c = b.db();
    let runs: Vec<(i64, i64, i64)> = c
        .prepare("SELECT run, MIN(start), MAX(start) FROM rounds GROUP BY run ORDER BY run")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(runs[0].2 == start && runs[1].1 == start + 5 * M, "{runs:?}");
    let prices = b.texts("SELECT orders FROM stakes WHERE run=2 AND grp='A' AND placed <> '0'");
    assert!(!prices.is_empty() && prices.iter().all(|o| o.contains("\"price\":47") && !o.contains("\"price\":48")));
    b.recheck();
    // 关掉：不再读行情；再打开接着同一轮
    change("LAB", "off").unwrap();
    b.r.wait("模拟停下", 20, || b.r.eng().lab.session().is_none());
    let quiet = b.r.sim.seen("matches").len();
    b.r.pass(60_000);
    assert_eq!(b.r.sim.seen("matches").len(), quiet);
    change("LAB", "on").unwrap();
    b.r.wait("模拟又跑起来", 20, || b.r.eng().lab.session().is_some());
    b.settle();
    assert_eq!(b.count("SELECT COUNT(*) FROM runs"), 2);
    b.no_orders();
}

#[test]
fn a_broken_book_file_stops_only_the_simulation() {
    let b = Bench::new(40.0, &[]);
    let start = NOON + 15 * M;
    b.run_to(start - 330_000);
    let s = b.r.eng().lab.session().unwrap();
    s.db.break_writes(true);
    s.db.outage(0, "price", 0, "测试：随便写一条".into());
    b.r.wait("发现写不进", 10, || s.trouble().is_some());
    b.run_to(start - 170_000);
    assert!(s.trouble().unwrap().contains("模拟账本写不进"));
    assert!(!b.r.eng().store.is_failing(), "实盘账本照常");
    s.db.break_writes(false);
    drop(s);
    b.run_to(start + 11 * M);
    b.settle();
    for g in ["A2", "B", "C"] {
        let (o, note) = b.orders(g, "strict")[&start].clone();
        assert!(o.is_empty() && note.contains("写不进"), "{g} {note}");
    }
    assert_eq!(b.orders("A2", "strict")[&(start + 5 * M)].0.len(), 2, "恢复后下一场照常");
    b.recheck();
    b.no_orders();
}

/// 实盘预挂和模拟一起跑：实盘发的单一张不多，模拟一条写请求都不发，撤单照样准时。
#[test]
fn real_orders_are_left_alone() {
    let mut b = Bench::prepare(
        40.0,
        &[("PREOPEN_15M", "on"), ("LIVE", "on"), ("PREOPEN_MARKETS", "btc5"), ("PREOPEN_PRICE_CENTS", "48"), ("PREOPEN_SHARES", "10")],
    );
    *b.r.sim.limits.lock() = (500, 250, 40);
    b.r.start();
    b.run_to(NOON + 22 * M);
    let eng = b.r.eng();
    let ours: std::collections::BTreeSet<String> =
        b.r.pairs().iter().flat_map(|p| p.legs().map(|(_, l)| l.hash.to_string()).collect::<Vec<_>>()).collect();
    let there: std::collections::BTreeSet<String> = b.r.sim.orders().into_iter().map(|o| o.hash).collect();
    assert_eq!(ours, there, "交易所上的每一张单都在实盘账本里");
    assert!(there.len() >= 10 && b.r.sim.st.lock().duplicates == 0);
    // 到点的都在开场前 20 秒撤掉了
    let late: Vec<i64> = {
        let st = b.r.sim.st.lock();
        st.orders
            .values()
            .filter(|o| o.removed_ms > 0)
            .map(|o| st.markets[&o.market].start - o.removed_ms)
            .filter(|ms| !(18_000..=20_100).contains(ms))
            .collect()
    };
    assert!(late.is_empty(), "{late:?}");
    assert_eq!(b.r.sim.st.lock().limited, 0, "两边共用额度也没碰到限流");
    b.settle();
    assert!(b.count("SELECT COUNT(*) FROM stakes WHERE placed <> '0'") > 10);
    b.recheck();
    // 自己实盘账户的地址记下来了，算参考价时剔除
    let tape: Vec<u8> = b.db().query_row("SELECT tape FROM rounds LIMIT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(unsqueeze(&tape).unwrap()["own"][0].as_str().unwrap(), eng.wallet.maker_text().to_lowercase());
}

#[test]
fn a_push_that_never_works_is_not_hammered() {
    // 盘口推送握手能成、随后就断；后来换成订阅一律被拒：都不能一秒连几次，近处的盘口要改靠轮询
    let mut b = Bench::prepare(40.0, &[]);
    b.push.sick.store(1, Ordering::Relaxed);
    b.r.start();
    let start = NOON + 15 * M;
    b.run_to(start - 430_000);
    let hands = |b: &Bench| b.push.hands.load(Ordering::Relaxed);
    let (began, books) = (hands(&b), b.r.sim.seen("books").len());
    assert!((5..60).contains(&began), "七分多钟连了 {began} 次");
    b.push.sick.store(2, Ordering::Relaxed);
    b.run_to(start - 130_000);
    let more = hands(&b) - began;
    assert!((5..40).contains(&more), "五分钟连了 {more} 次");
    assert!(b.r.sim.seen("books").len() > books + 40, "近处的盘口每 5 秒查一次");
    // 好了以后接着用推送
    b.push.sick.store(0, Ordering::Relaxed);
    b.run_to(start + 17 * M);
    b.settle();
    assert!(b.push.sent.load(Ordering::Relaxed) > 100);
    assert_eq!(b.orders("A2", "strict")[&start].0.len(), 2, "没有推送也照挂");
    assert!(b.count("SELECT COUNT(*) FROM links WHERE kind='book'") <= 2, "连不上的这一段只算断了一次");
    b.recheck();
    b.against_the_floor();
    b.no_orders();
}

#[test]
fn a_hanging_answer_and_late_records_are_dealt_with() {
    let b = Bench::new(40.0, &[("LAB_SHARES", "900"), ("LAB_MAX_RISK_USD", "5000"), ("LAB_A_MAX_RISK_USD", "50000")]);
    let start = NOON + 15 * M;
    // 撤单那一刻的请求挂住不回：两秒后再发的那次先回来，就算撤掉了，不等前一次
    b.run_to(start - 60_900);
    b.r.sim.fault("matches", Fault::Slow(9_000), 100);
    b.run_to(start - 59_400);
    b.r.sim.clear_faults();
    // 开场前最后那几笔成交，接口过了一分钟才收录：收尾时还查不到，结算前再读一遍才有
    b.run_to(start - 15_000);
    let slug = format!("btc-updown-5m-{}", start / 1000);
    b.r.sim.st.lock().slow_index.insert(slug, 60_000);
    b.run_to(start + 12 * M);
    b.settle();
    let (o, _) = b.orders("A2", "strict")[&start].clone();
    assert!(!o.is_empty() && o.iter().all(|x| x.pulled == 0 || (1_500..4_500).contains(&(x.gone - x.pulled))), "{o:?}");
    b.recheck();
    b.against_the_floor();
    b.no_orders();
}

#[test]
fn a_crash_inside_the_simulation_picks_up_where_it_left() {
    use preopen::lab::world::{Group, Scene};
    let b = Bench::new(40.0, &[]);
    let start = NOON + 15 * M;
    b.run_to(start - 285_000);
    let lab = || b.r.eng().lab.session();
    let first = lab().expect("在跑");
    let mine = |s: &preopen::lab::Session| s.st.lock().rounds[&start].stake(Group::Twin, Scene::Strict).orders.clone();
    let before = mine(&first);
    assert_eq!(before.len(), 2);
    // 其中一路崩了：自己重新开始，接着同一轮、同样的模拟单，不会因为账本还被上一次占着就再也起不来
    first.crash.store(true, Ordering::Relaxed);
    b.r.wait("重新跑起来", 20, || lab().is_some_and(|s| !std::sync::Arc::ptr_eq(&s, &first)));
    let place = |o: &[preopen::lab::world::Order]| o.iter().map(|o| (o.side, o.sent, o.live, o.ahead)).collect::<Vec<_>>();
    assert_eq!(place(&mine(&lab().unwrap())), place(&before));
    b.run_to(start + 12 * M);
    b.settle();
    assert_eq!(b.count("SELECT COUNT(*) FROM runs"), 1);
    assert_eq!(place(&b.orders("A2", "strict")[&start].0), place(&before));
    b.recheck();
    b.against_the_floor();
    b.no_orders();
}

#[test]
fn a_market_nobody_has_quoted_yet_has_an_empty_book() {
    use preopen::lab::world::{Group, Scene};
    let b = Bench::new(40.0, &[]);
    let start = NOON + 10 * M;
    // 还没人挂过单的市场，单场盘口接口回 404：不是出错，是空的
    b.run_to(start - 320_000);
    b.r.sim.fault("book", Fault::Status(404, "not_found"), 1);
    b.run_to(start - 290_000);
    let s = b.r.eng().lab.session().unwrap();
    let st = s.st.lock();
    let twin = st.rounds[&start].stake(Group::Twin, Scene::Strict);
    assert!(twin.orders.len() == 2 && twin.orders.iter().all(|o| o.ahead == 0) && twin.note.is_empty(), "{twin:?}");
}

#[test]
fn a_cancel_missed_while_down_is_sent_right_after_the_restart() {
    let mut b = Bench::new(40.0, &[("LAB_SHARES", "900"), ("LAB_MAX_RISK_USD", "5000"), ("LAB_A_MAX_RISK_USD", "50000")]);
    let start = NOON + 10 * M;
    b.run_to(start - 63_000);
    b.r.crash();
    b.run_to(start - 45_000);
    b.r.start();
    b.run_to(start + 12 * M);
    b.settle();
    let (o, _) = b.orders("A2", "strict")[&start].clone();
    assert!(o.iter().any(|x| x.pulled > start - 45_000 && x.pulled < start - 30_000), "起来以后马上补撤：{o:?}");
    let said = b.recheck();
    assert!(said.contains("重启后补撤"), "{said}");
    b.against_the_floor();
    b.no_orders();
}
