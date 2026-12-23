//! 记账对拍：原项目的 Controller / Ledger 处理过的随机事件，在这边重放，每一步的状态都要一样。
//! 夹具由 `tools/parity/gen_ledger.py` 从原项目生成。

use std::collections::BTreeMap;
use std::io::Read;

use preopen::config::{Env, PreopenSettings};
use preopen::engine::State;
use preopen::market::calendar::Calendar;
use preopen::market::CardId;
use preopen::network::api::OrderRow;
use preopen::order::book::{Book, Rid};
use preopen::order::pair::{LegState, Outcome, Pair, Phase, Side};
use preopen::order::refusal::{balance_refused, counts_against, refusal_words};
use preopen::review;
use preopen::strategy::{differs, relevel, Differ};
use preopen::util::num::Shares;
use preopen::util::time::beijing_day;
use serde_json::{json, Value};

fn fixture() -> Value {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ledger.json.gz")).unwrap();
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
fn near(a: f64, b: &Value) -> bool {
    (a - b.as_f64().unwrap()).abs() < 2e-6
}

/// 原项目测试里 `controller()` 的基本设置，加上这一局自己的。
fn settings(env: &Value) -> PreopenSettings {
    let mut e: Env =
        [("PREOPEN_15M", "on"), ("PREOPEN_OPEN_QUIET_MINUTES", "0")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    e.extend(env.as_object().unwrap().iter().map(|(k, v)| (k.clone(), text(v).to_string())));
    PreopenSettings::from_env(&e, true).unwrap()
}

fn side(v: &Value) -> Side {
    if v == "up" {
        Side::Up
    } else {
        Side::Down
    }
}

fn book(rows: &Value) -> Book {
    let mut b = Book::new(None);
    for r in list(rows) {
        b.insert(Pair::from_json(text(&r["slug"]), &r.to_string()).unwrap()).unwrap();
    }
    b
}

fn leg_digest(p: &Pair, s: Side) -> Value {
    let l = p.leg(s).unwrap();
    json!([l.state.key(), l.filled.to_f64_lossy(), l.id, l.gone_ms, l.fill_ms, l.refused, !l.note.is_empty(), l.fills_seen.len()])
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
        (Value::Number(x), Value::Number(_)) => near(x.as_f64().unwrap(), b),
        _ => a == b,
    }
}

fn digest(b: &Book, p: &Pair, s: &PreopenSettings, now: i64) -> Value {
    let late: Vec<Value> = p.late.iter().map(|l| json!([l.day, l.pnl.to_f64_lossy()])).collect();
    json!([
        p.phase.key(),
        [leg_digest(p, Side::Up), leg_digest(p, Side::Down)],
        p.accounted,
        p.accounted_day,
        p.result.map_or("", Outcome::key),
        p.pnl.to_f64_lossy(),
        p.tries,
        p.retry_ms,
        p.refused_ms,
        late,
        p.in_sprint(now),
        p.finals_wait(now),
        p.resting(now),
        counts_against(p),
        balance_refused(p),
        p.archivable(now),
        p.waiting_settle(),
        b.supersedable(p, s, now),
        refusal_words(p),
    ])
}

const FIELDS: [&str; 19] = [
    "阶段",
    "两边",
    "已结清",
    "结清日",
    "结果",
    "盈亏",
    "试了几次",
    "下次重试",
    "被拒时刻",
    "迟到变动",
    "最后关头",
    "等最终记录",
    "可能挂着几张",
    "算失败",
    "超余额作废",
    "可归档",
    "只等结算",
    "可重新挂",
    "拒单原因",
];

fn row(v: &Value) -> Option<OrderRow> {
    (!v.is_null()).then(|| OrderRow::parse(v, false))
}

/// 重放一步。返回（原项目报错没有, 这边报错没有）。
fn replay(b: &mut Book, e: &[Value], now: i64) -> (bool, bool) {
    let today = beijing_day(now);
    let find = |b: &Book, slug: &Value| -> Rid { b.find(text(slug)).unwrap() };
    match text(&e[0]) {
        "fill" => {
            let (id, n) = (find(b, &e[1]), |v: &Value| text(v).parse::<u128>().unwrap());
            let r = b.edit(id, |p| p.learn_fill(side(&e[2]), n(&e[3]), n(&e[4]), now, &today)).unwrap();
            (e[5] == true, r.is_err())
        }
        "monitor" => {
            let id = find(b, &e[1]);
            let (mut bad, mut empty) = (false, false);
            for s in Side::BOTH {
                let looks = b.edit(id, |p| {
                    let l = p.leg(s).unwrap();
                    l.state == LegState::Open || l.state == LegState::Removed && now >= p.final_read_ms(l, now)
                });
                let Some(r) = row(&e[2][s.key()]).filter(|_| looks == Some(true) && !bad) else { continue };
                match b.edit(id, |p| p.absorb(s, Some(&r), now, &today)).unwrap() {
                    Ok(news) => empty |= news.ended_empty,
                    Err(_) => bad = true,
                }
                if let Some(c) = e[5].get(s.key()) {
                    b.edit(id, |p| p.leg_mut(s).unwrap().refused_ctx = Some(c.clone()));
                }
            }
            if !bad {
                assert_eq!(empty, e[4] == true, "要不要撤另一边");
            }
            (e[3] == true, bad)
        }
        "read" => {
            let id = find(b, &e[1]);
            let r = b.edit(id, |p| p.absorb(side(&e[2]), row(&e[3]).as_ref(), now, &today)).unwrap();
            (e[4] == true, r.is_err())
        }
        "off" => {
            let id = find(b, &e[1]);
            b.edit(id, |p| Pair::off_book(p.leg_mut(side(&e[2])).unwrap(), now));
            (false, false)
        }
        "close" => {
            let id = find(b, &e[1]);
            b.edit(id, |p| {
                p.phase = Phase::Closing;
                p.reason = text(&e[2]).into();
                p.free |= e[3] == true;
            });
            (false, false)
        }
        "book" => {
            let id = find(b, &e[1]);
            b.edit(id, |p| p.bookkeep(now, &today, e[2] == true));
            (false, false)
        }
        "settle" => {
            let (id, mut bad, mut ready) = (find(b, &e[1]), false, true);
            for s in Side::BOTH {
                let state = b.get(id).unwrap().leg(s).unwrap().state;
                if state.never_placed() || !ready {
                    continue;
                }
                bad = b.edit(id, |p| p.absorb(s, row(&e[3][s.key()]).as_ref(), now, &today)).unwrap().is_err();
                ready = !bad && b.get(id).unwrap().leg(s).unwrap().state.verified();
            }
            if ready {
                let result = Outcome::parse(text(&e[2])).unwrap();
                b.edit(id, |p| p.settle(result, now));
            }
            (e[4] == true, bad)
        }
        "again" => {
            let id = find(b, &e[1]);
            assert_eq!(b.next_attempt(text(&e[1])) as i64, e[3].as_i64().unwrap(), "下一次的编号");
            assert!(b.step_aside(id) && *b.get(id).unwrap().slug == *text(&e[2]));
            if !e[4].is_null() {
                b.insert(Pair::from_json(text(&e[4]["slug"]), &e[4].to_string()).unwrap()).unwrap();
            }
            (false, false)
        }
        other => panic!("{other}"),
    }
}

fn review_alike(b: &Book, want: &Value, n: usize) {
    let rows: Vec<_> = b.iter().map(|x| x.1.clone()).collect();
    let r = review::build(&rows, &Default::default(), &Default::default());
    let t = &r.total;
    let close = |a: f64, v: &Value, eps: f64| (a - v.as_f64().unwrap()).abs() <= eps;
    let show = || format!("第 {n} 局复盘：{t:?}\n原项目 {want}");
    assert!(close(t.ev, &want["ev"], 6e-5), "{}", show());
    match (t.z, want["z"].as_f64()) {
        (Some(a), Some(z)) => assert!((a - z).abs() < 6e-3, "{}", show()),
        (a, z) => assert_eq!(a.is_none(), z.is_none(), "{}", show()),
    }
    let (one, both) = (&want["one"], &want["both"]);
    assert_eq!(json!([t.one, t.one_won, t.both]), json!([one["windows"], one["won"], both["windows"]]), "{}", show());
    assert!(close(t.one_pnl, &one["pnl"], 6e-5) && close(t.both_pnl, &both["pnl"], 6e-5), "{}", show());
    for (c, w) in r.cuts.iter().zip(list(&want["cuts"])) {
        let same = json!([c.seconds, c.kept, c.late]) == json!([w[0], w[1], w[4]]);
        assert!(
            same && close(c.pnl, &w[2], 6e-5) && close(c.avoided, &w[3], 6e-5) && close(c.late_pnl, &w[5], 6e-5),
            "第 {n} 局早撤 {c:?} {w}"
        );
    }
    for (d, v) in ["2026-11-06", "2026-11-07"].iter().zip(list(&want["rebate"])) {
        assert!(close(review::rebate_of(&rows, d), v, 2e-6), "返佣 {d} {v}");
    }
}

#[test]
fn every_step_of_the_books_is_alike() {
    let f = fixture();
    let days: Vec<&str> = list(&f["days"]).iter().map(text).collect();
    let (mut steps, mut stricter) = (0, 0);
    for (n, scene) in list(&f["scenes"]).iter().enumerate() {
        let s = settings(&scene["env"]);
        let mut b = book(&scene["rows"]);
        let mut now = scene["now"].as_i64().unwrap();
        for (i, step) in list(&scene["steps"]).iter().enumerate() {
            let (e, at) = (list(&step[0]), format!("第 {n} 局第 {i} 步 {}", step[0].to_string().chars().take(300).collect::<String>()));
            if e[0] == "tick" {
                now += e[1].as_i64().unwrap();
            } else {
                let before = b.find(text(&step[1])).and_then(|id| b.get(id)).map(|p| p.to_json());
                let (theirs, ours) = replay(&mut b, e, now);
                assert_eq!(theirs, ours, "拒不拒收：{at}");
                let p = b.at(text(&step[1]));
                assert_eq!(p.is_none(), step[2].is_null(), "有没有这条记录：{at}");
                if let Some(p) = p {
                    let got = digest(&b, p, &s, now);
                    for (k, (x, y)) in list(&got).iter().zip(list(&step[2])).enumerate() {
                        assert!(same(x, y), "{at}\n{}：这边 {x}，原项目 {y}\n之前 {before:?}", FIELDS[k]);
                    }
                }
            }
            b.audit().unwrap();
            steps += 1;
            if step[3].is_null() {
                continue;
            }
            let w = list(&step[3]);
            assert!(near(b.reserved().to_f64_lossy(), &w[0]), "预留的钱 {at}：{} {}", b.reserved(), w[0]);
            for (d, v) in days.iter().zip(list(&w[1])) {
                assert!(near(b.day_pnl(d).to_f64_lossy(), v), "{d} 盈亏 {at}：{} {v}", b.day_pnl(d));
            }
            let strikes: BTreeMap<String, i64> = serde_json::from_value(w[2].clone()).unwrap();
            let keys: std::collections::BTreeSet<&str> = b.iter().map(|(_, p)| p.record_key()).collect();
            for k in keys {
                assert_eq!(b.strikes(k) as i64, strikes.get(k).copied().unwrap_or(0), "失败次数 {k} {at}");
            }
            for (slug, v) in w[3].as_object().unwrap() {
                let p = b.at(slug).unwrap();
                let bids = b.market_bids(&p.window, &p.market_id, false).to_f64_lossy();
                assert!((bids - v.as_f64().unwrap()).abs() < 0.00501, "这一场挂着的钱 {at}：{bids} {v}");
            }
            let mut stuck: Vec<String> = b.iter().filter(|(_, p)| p.stuck(now)).map(|(_, p)| p.slug.to_string()).collect();
            stuck.sort();
            assert_eq!(json!(stuck), w[4], "卡住的 {at}");
            // 每一场现在该挂哪几档
            let card = CardId::of_key("BTC-5M").unwrap();
            let mut windows: Vec<&str> = list(&scene["rows"]).iter().map(|r| text(&r["window"])).collect();
            windows.dedup();
            for (slug, want) in windows.into_iter().zip(list(&w[5])) {
                let start = card.get().start_of(slug).unwrap();
                let ahead = start - now >= s.timing(card, None).entry_cutoff() * 1000;
                let (levels, waiting) = if ahead { b.wanted_levels(slug, card, start, &s, now, |_| false) } else { Default::default() };
                let got: Vec<Value> = levels.iter().map(|(k, l, c, n)| json!([k, l, format!("0.{:02}", c.0), n])).collect();
                // 唯一有意比原版严的地方：删掉的档让了位（键@次数），一分钟内又加回来，原版会在它旁边再挂一份；
                // 这里等旧的核对完，已经按这个价格和份数成交过的不再挂
                let mut waits = want[1].as_u64().unwrap() as u32;
                let want: Vec<&Value> = list(&want[0])
                    .iter()
                    .filter(|x| {
                        let (key, price, shares) = (text(&x[0]), text(&x[2]), x[3].as_u64().unwrap() as u32);
                        let aside: Vec<_> = b.iter().map(|(_, p)| p).filter(|p| p.slug.starts_with(&format!("{key}@"))).collect();
                        let open = aside.iter().any(|p| !p.accounted);
                        waits += open as u32;
                        let taken = open
                            || aside.iter().any(|p| {
                                p.filled_any() && format!("0.{:02}", p.price.0) == price && p.shares == Shares::whole(shares.into())
                            });
                        stricter += taken as usize;
                        !taken
                    })
                    .collect();
                assert_eq!(json!([got, waiting]), json!([want, waits]), "该挂的档 {at}");
            }
        }
        review_alike(&b, &scene["review"], n);
    }
    assert!(steps > 10_000 && stricter > 0 && stricter < steps / 50, "{steps} 步，其中 {stricter} 次比原版严");
}

#[test]
fn a_changed_setting_is_judged_alike() {
    let f = fixture();
    let cal = Calendar::default();
    let word = |d: Differ| match d {
        Differ::Unwanted => Value::Null,
        Differ::Same => json!(""),
        Differ::Expiry => json!("expiry"),
        Differ::Ladder => json!("ladder"),
    };
    let mut moved = 0;
    for (n, c) in list(&f["changes"]).iter().enumerate() {
        let (s, now) = (settings(&c["env"]), c["now"].as_i64().unwrap());
        let mut st = State { book: book(&c["rows"]), ..Default::default() };
        for (_, p) in st.book.iter() {
            assert_eq!(word(differs(p, &s, &cal, now)), c["differs"][&*p.slug], "第 {n} 组 {} {}", p.slug, c["env"]);
        }
        moved += relevel(&mut st, &s, &cal, now);
        st.book.audit().unwrap();
        let mut got: Vec<Value> = st
            .book
            .iter()
            .map(|(_, p)| json!([&*p.up.as_ref().unwrap().hash, &*p.slug, p.level, p.attempt, word(differs(p, &s, &cal, now))]))
            .collect();
        got.sort_by_key(|v| text(&v[0]).to_string());
        assert_eq!(json!(got), c["moved"], "第 {n} 组换档 {}", c["env"]);
    }
    assert!(moved > 30, "{moved}");
}
