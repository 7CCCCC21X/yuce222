//! 风控对拍：同样的盈亏、改线、跨日、重启和余额，停不停、能不能挂，和原项目判断一致。
//! 夹具由 `tools/parity/gen_risk.py` 从原项目生成。

use std::collections::BTreeMap;
use std::io::Read;

use preopen::config::{Config, Env};
use preopen::engine::Live;
use preopen::market::CardId;
use preopen::order::book::Book;
use preopen::order::pair::Pair;
use preopen::risk::{Gate, Judge, Trip};
use preopen::util::num::{Cents, Shares, Usd};
use preopen::util::time::{beijing_day, day_end_ms};
use serde_json::{json, Value};

fn fixture() -> Value {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/risk.json.gz")).unwrap();
    let mut text = String::new();
    flate2::read::GzDecoder::new(&raw[..]).read_to_string(&mut text).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().unwrap()
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn live(env: &Value) -> Live {
    let mut e: Env =
        [("DRY_RUN", "true"), ("LIVE", "on"), ("PREOPEN_15M", "on"), ("PREOPEN_OPEN_QUIET_MINUTES", "0"), ("LIVE_MAX_DAILY_LOSS_USD", "0")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    e.extend(env.as_object().unwrap().iter().map(|(k, v)| (k.clone(), text(v).to_string())));
    Live::new(Config::from_env(&e).unwrap(), 1, "")
}

fn judge<'a>(gate: &'a Gate, book: &'a Book, live: &'a Live, now: i64) -> Judge<'a> {
    Judge { gate, book, live, now, cooling: None, unwritten: None }
}

fn trip(t: &Trip) -> Value {
    json!([t.line.to_f64_lossy(), t.pnl.to_f64_lossy(), t.at])
}

fn near(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| near(p, q)),
        (Value::Number(x), Value::Number(y)) => (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() < 2e-6,
        _ => a == b,
    }
}

#[test]
fn stop_lines_trip_hold_and_lift_alike() {
    let f = fixture();
    let (mut stopped, mut told) = (0, 0);
    for (n, run) in list(&f["stops"]).iter().enumerate() {
        let mut now = run["now"].as_i64().unwrap();
        let mut l = live(&run["env"]);
        let (mut gate, mut book) = (Gate::default(), Book::new(None));
        for (i, s) in list(&run["steps"]).iter().enumerate() {
            let (e, at) = (&s[0], format!("第 {n} 组第 {i} 步 {}", s[0]));
            match text(&e[0]) {
                "pnl" => {
                    let k = format!("btc-updown-5m-{}", 1_700_000_000 + n * 1000 + i);
                    let body = json!({"slug": k, "key": e[1], "market_id": k, "start_ms": now - 900_000, "end_ms": now - 600_000, "cancel_ms": now - 920_000,
                        "expires": now / 1000 - 910, "phase": "closed", "price": "0.49", "shares": "10", "accounted": true, "accounted_day": beijing_day(now),
                        "pnl": e[2], "result": "up", "orders": {
                            "up": {"hash": format!("0x{i}a"), "id": format!("{i}a"), "state": "final", "filled": 10.0},
                            "down": {"hash": format!("0x{i}b"), "id": format!("{i}b"), "state": "final", "filled": 10.0}}});
                    book.insert(Pair::from_json(&k, &body.to_string()).unwrap()).unwrap();
                }
                "now" => now = e[1].as_i64().unwrap(),
                "env" => l = live(&e[1]),
                "restart" => {
                    // 重启：只剩账本里存的
                    let kept = |t: &Trip| Trip::from_json(&t.to_json()).unwrap();
                    #[allow(clippy::field_reassign_with_default)]
                    let mut again = Gate::default();
                    again.loss = gate.loss.as_ref().map(kept);
                    again.cards = gate.cards.iter().map(|(k, t)| (k.clone(), kept(t))).collect();
                    again.mark_cards();
                    gate = again;
                }
                other => panic!("{other}"),
            }
            let mut said: Vec<String> = [gate.check_loss(&book, &l, now), gate.check_cards(&book, &l, now)]
                .iter()
                .flat_map(|x| x.said.iter())
                .map(|x| x.0.rsplit_once(':').unwrap().0.trim_start_matches("preopen:").to_string())
                .collect();
            said.sort();
            assert_eq!(json!(said), s[5], "通知 {at}");
            told += said.len();
            let today = beijing_day(now);
            let stop = judge(&gate, &book, &l, now).loss_stop(book.day_pnl(&today)).is_some();
            assert_eq!(json!(stop), s[1], "停不停 {at}");
            stopped += stop as usize;
            let rec = gate.loss.as_ref().filter(|t| t.day == today).map_or(Value::Null, trip);
            assert!(near(&rec, &s[2]), "触发记录 {at}：{rec} {}", s[2]);
            let cards: BTreeMap<&str, Value> = gate.cards.iter().map(|(k, t)| (k.as_str(), trip(t))).collect();
            let want: BTreeMap<&str, &Value> = s[3].as_object().unwrap().iter().map(|(k, v)| (k.as_str(), v)).collect();
            assert!(
                cards.len() == want.len() && cards.iter().all(|(k, v)| want.get(k).is_some_and(|w| near(v, w))),
                "单卡 {at}：{cards:?} {want:?}"
            );
            let edge = day_end_ms(&today);
            for c in list(&s[4]) {
                let card = CardId::of_key(text(&c[0])).unwrap();
                assert_eq!(
                    json!([gate.card_stopped(card, edge - 1), gate.card_stopped(card, edge)]),
                    json!([c[1], c[2]]),
                    "{} 今天明天 {at}",
                    c[0]
                );
            }
        }
    }
    assert!(stopped > 300 && told > 200, "{stopped} {told}");
}

#[test]
fn money_gates_are_alike() {
    let f = fixture();
    let mut refused = 0;
    for (n, run) in list(&f["money"]).iter().enumerate() {
        let now = run["now"].as_i64().unwrap();
        let mut book = Book::new(None);
        for r in list(&run["rows"]) {
            book.insert(Pair::from_json(text(&r["slug"]), &r.to_string()).unwrap()).unwrap();
        }
        for c in list(&run["checks"]) {
            let l = live(&c[0]);
            let usd = |v: &Value| Usd::cents((v.as_f64().unwrap() * 100.0).round() as i64);
            let mut gate = Gate::default();
            (gate.snap.at, gate.snap.balance, gate.snap.balance_at) = (now, usd(&c[1]), 1_000);
            gate.note_spent(500, Usd::whole(99));
            gate.note_spent(2_000, usd(&c[2]));
            let side = Cents(c[3].as_u64().unwrap() as u8).cost(Shares::whole(c[4].as_u64().unwrap()));
            let j = judge(&gate, &book, &l, now);
            let (window, market) = book.iter().next().map_or(("btc-updown-15m-1793930400".to_string(), "7".to_string()), |(_, p)| {
                (p.window.to_string(), p.market_id.to_string())
            });
            assert_eq!(json!(j.budget_problem(side).is_some()), c[5], "第 {n} 组 {c}：{:?}", j.budget_problem(side));
            assert_eq!(
                json!(j.room_problem(&window, &market, side + side).is_some()),
                c[6],
                "第 {n} 组 {c}：{:?}",
                j.room_problem(&window, &market, side + side)
            );
            refused += (c[5] == true) as usize;
        }
    }
    assert!(refused > 200, "{refused}");
}
