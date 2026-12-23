//! 对账：每小时拿 Predict 上这个账户的成交，逐场和账本对一遍。只提醒，从不改账、不动止损。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::engine::Engine;
use crate::network::api::Via;
use crate::network::pacer::Class;
use crate::order::pair::{LegState, Pair, Side};
use crate::util::jsonx::{i64_of, scalar, str_of};
use crate::util::num::{parse_decimal_wei, Cents, Shares, CENT_WEI};
use crate::util::text::brief;
use crate::util::time::{parse_rfc3339, DAY_MS, HOUR_MS, MINUTE_MS};

const EVERY_MS: i64 = HOUR_MS;
const FIRST_MS: i64 = 300_000;
/// 启动时往回读多久。
const BACK_MS: i64 = 32 * HOUR_MS;
/// 开场前这么久就开始读，一场的成交才算读全。
const WHOLE_MS: i64 = 25 * HOUR_MS;
const OVERLAP_MS: i64 = 20 * MINUTE_MS;
const LAG_MS: i64 = 2 * MINUTE_MS;
const SETTLE_MS: i64 = 30 * MINUTE_MS;
const WAIT_MS: i64 = 6 * HOUR_MS;
const PAGES: usize = 200;
const KEEP_MS: i64 = 3 * DAY_MS;
/// 份数差在 0.01 以内算一样。
const TOLERANCE: u128 = CENT_WEI as u128;
pub const TOLD: &str = "reconcile_told";

/// 账户在 Predict 上的一笔成交。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fill {
    pub key: String,
    pub hash: String,
    pub window: String,
    pub market: String,
    pub index_set: i64,
    pub buy: bool,
    pub shares: u128,
    pub price: u128,
    pub at: i64,
}

fn units(v: Option<&Value>) -> u128 {
    // 整数是 wei，小数是普通写法
    let Some(t) = v.and_then(scalar) else { return 0 };
    if t.bytes().all(|c| c.is_ascii_digit()) {
        return t.parse().unwrap_or(0);
    }
    parse_decimal_wei(&t).unwrap_or(0).max(0) as u128
}

/// 成交事件里属于 `account` 的部分；`windows`：新协议按市场编号找场次。
pub fn own_fills(events: &[Value], account: &str, v2: bool, windows: &HashMap<String, String>) -> Vec<Fill> {
    let mut out = vec![];
    for m in events {
        let null = Value::Null;
        let (market, taker) = (m.get("market").unwrap_or(&null), m.get("taker").unwrap_or(&null));
        let tx = str_of(m, "transactionHash").to_lowercase();
        let base = format!(
            "{}{tx}|{}|{}",
            if v2 { "v2|" } else { "" },
            str_of(taker, "hash").to_lowercase(),
            taker.get("amount").and_then(scalar).unwrap_or_default()
        );
        let at = parse_rfc3339(str_of(m, "executedAt")).unwrap_or(0);
        let makers = m.get("makers").and_then(Value::as_array).into_iter().flatten();
        for (n, x) in std::iter::once(taker).chain(makers).enumerate() {
            if !str_of(x, "signer").eq_ignore_ascii_case(account) {
                continue;
            }
            let id = if v2 { m.get("marketId") } else { market.get("id") }.and_then(scalar).unwrap_or_default();
            let index_set = if v2 {
                let last = x.get("positionId").and_then(scalar).and_then(|t| alloy_primitives::U256::from_str_radix(&t, 10).ok());
                last.map_or(0, |p| p.byte(0) as i64 + 1)
            } else {
                x.pointer("/outcome").and_then(|o| i64_of(o, "indexSet")).unwrap_or(0)
            };
            out.push(Fill {
                key: format!("{base}|{n}"),
                hash: str_of(x, "hash").to_lowercase(),
                window: if v2 { windows.get(&id).cloned().unwrap_or_default() } else { str_of(market, "categorySlug").to_string() },
                market: id,
                index_set,
                buy: if v2 { !str_of(x, "side").eq_ignore_ascii_case("ASK") } else { !str_of(x, "quoteType").eq_ignore_ascii_case("ask") },
                shares: units(x.get("amount")),
                price: units(x.get("price")),
                at,
            });
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Mismatch {
    pub key: String,
    pub at: i64,
    pub window: String,
    pub text: String,
}

/// 一场的成交和账本对得上几张、哪里对不上、几笔是别的程序或手动的。
pub fn judge_window(fills: &[Fill], rows: &[Arc<Pair>], now: i64) -> (usize, Vec<Mismatch>, usize) {
    let (mut ok, mut found, mut alone) = (0, vec![], 0);
    let mut by_hash: HashMap<&str, (usize, Side)> = HashMap::new();
    for (i, p) in rows.iter().enumerate() {
        for (side, l) in p.legs() {
            by_hash.entry(&l.hash).or_insert((i, side));
            if !l.api_hash.is_empty() {
                by_hash.entry(&l.api_hash).or_insert((i, side));
            }
        }
    }
    let mut got: BTreeMap<&str, Vec<&Fill>> = BTreeMap::new();
    fills.iter().for_each(|f| got.entry(&f.hash).or_default().push(f));
    let mut used: HashSet<(usize, Side)> = HashSet::new();
    let miss = |kind: &str, i: usize, side: Side, hash: &str, text: String| Mismatch {
        key: format!("{kind}|{hash}|{}", rows[i].leg(side).map(|l| l.hash.to_string()).unwrap_or_default()),
        at: now,
        window: rows[i].window.to_string(),
        text: format!("{} {} {}¢：{text}", rows[i].name, side.word(), rows[i].price),
    };
    let mut rest = vec![];
    for (hash, fs) in &got {
        let shares: u128 = fs.iter().map(|f| f.shares).sum();
        let Some((i, side)) = by_hash.get(hash).copied() else {
            rest.push((*hash, fs[0], shares));
            continue;
        };
        used.insert((i, side));
        let mine = rows[i].leg(side).map_or(0, |l| l.filled.0);
        if shares.abs_diff(mine) > TOLERANCE {
            found.push(miss("shares", i, side, hash, format!("Predict 成交 {}，账本 {}", Shares(shares), Shares(mine))));
        } else {
            ok += 1;
        }
    }
    for (hash, f, shares) in rest {
        // 单号对不上、价格和方向却和这一场的一档相同、那一档又没有成交：多半就是它
        let twin = rows.iter().enumerate().find_map(|(i, p)| {
            let price = Cents::parse(&crate::util::num::decimal_text(f.price as i128))?;
            let side = p.legs().find(|(s, l)| l.index_set == f.index_set && !used.contains(&(i, *s)) && l.filled.is_zero())?.0;
            (f.buy && p.price == price).then_some((i, side))
        });
        match twin {
            Some((i, side)) => {
                used.insert((i, side));
                let state = rows[i].leg(side).map_or("", |l| l.state.word());
                found.push(miss(
                    "twin",
                    i,
                    side,
                    hash,
                    format!("Predict 成交 {}，单号和账本里这一档的对不上（账本没有成交，状态 {state}）", Shares(shares)),
                ));
            }
            None => alone += 1,
        }
    }
    for (i, p) in rows.iter().enumerate() {
        for (side, l) in p.legs() {
            if !used.contains(&(i, side)) && l.filled.0 > TOLERANCE {
                found.push(miss("missing", i, side, &l.hash, format!("账本有成交 {}，Predict 上这张单没有成交", l.filled)));
            }
        }
    }
    (ok, found, alone)
}

#[derive(Default)]
struct Inner {
    pending: BTreeMap<String, Vec<Fill>>,
    seen: HashMap<String, i64>,
    read_from: i64,
    read_to: i64,
    done: HashMap<String, i64>,
    judged: VecDeque<(i64, usize)>,
    found: Vec<Mismatch>,
    told: HashMap<String, i64>,
    alone: usize,
    at: i64,
    error: String,
}

#[derive(Default)]
pub struct Reconcile(Mutex<Inner>);

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub at: i64,
    pub windows_day: usize,
    pub orders_day: usize,
    pub found: Vec<Mismatch>,
    pub others: usize,
    pub error: String,
}

impl Reconcile {
    pub fn load(&self, told: Option<&Value>) {
        if let Some(Value::Object(m)) = told {
            self.0.lock().told = m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_i64()?))).collect();
        }
    }

    pub fn status(&self) -> Status {
        let d = self.0.lock();
        let day: Vec<_> = d.judged.iter().filter(|j| d.at - j.0 < DAY_MS).collect();
        Status {
            at: d.at,
            windows_day: day.len(),
            orders_day: day.iter().map(|j| j.1).sum(),
            found: d.found.iter().rev().take(20).cloned().collect(),
            others: d.alone,
            error: d.error.clone(),
        }
    }
}

pub async fn run(eng: Arc<Engine>) {
    eng.ring_or(&eng.bells.never, FIRST_MS).await;
    while !eng.stopping() {
        let live = eng.live();
        if live.config.reconcile && !live.config.dry_run && eng.lock().gate.not_ready.is_empty() {
            if let Err(e) = pass(&eng).await {
                eng.recon.0.lock().error = brief(&e, 200);
                tracing::warn!("对账没做成：{e}");
            }
        }
        eng.ring_or(&eng.bells.never, EVERY_MS).await;
    }
}

async fn read(eng: &Engine, path: &str, query: &str, size: usize) -> Result<Vec<Value>, String> {
    let (mut rows, mut after) = (vec![], String::new());
    for _ in 0..PAGES {
        let page = eng.api.page(path, query, &after, size, false, Class::Low).await.map_err(|e| e.to_string())?;
        let empty = page.rows.is_empty();
        rows.extend(page.rows);
        if empty || page.cursor.is_empty() || page.cursor == after {
            return Ok(rows);
        }
        after = page.cursor;
    }
    Err(format!("成交超过 {} 笔，这次没读完，下个小时再读", PAGES * size))
}

async fn pass(eng: &Arc<Engine>) -> Result<(), String> {
    let now = eng.now();
    let read_to = eng.recon.0.lock().read_to;
    let start = (if read_to > 0 { read_to - OVERLAP_MS } else { 0 }).max(now - BACK_MS);
    let end = now - LAG_MS;
    let account = eng.wallet.maker_text().to_string();
    let query = format!("signerAddress={account}&executedAfter={start}&executedBefore={end}");
    let mut fills = own_fills(&read(eng, "/v1/orders/matches", &query, 50).await?, &account, false, &HashMap::new());
    let windows: HashMap<String, String> =
        eng.pick_all(|_, _, p| p.v2.then(|| (p.market_id.to_string(), p.window.to_string()))).into_iter().collect();
    if !windows.is_empty() || eng.live().config.preopen.predict_protocol {
        fills.extend(own_fills(&read(eng, "/v2/orders/matches", &query, 50).await?, &account, true, &windows));
    }
    let odd = compare(eng, fills, start, end, now);
    if !odd.is_empty() {
        let more = reread(eng, odd).await;
        if more > 0 {
            eng.notes.tell_every(
                "preopen:reconcile:fixed",
                0,
                format!("✅ 对账：重新读取后补记了 {more} 张单漏掉的成交，盈亏和止损已按它重算"),
            );
        }
    }
    Ok(())
}

/// 和账本比对，新发现的不一致说一声。返回对不上的场次。
fn compare(eng: &Engine, fills: Vec<Fill>, start: i64, end: i64, now: i64) -> HashSet<String> {
    let mut guard = eng.recon.0.lock();
    let d = &mut *guard;
    if d.read_to == 0 || start > d.read_to {
        d.read_from = start;
    }
    d.read_to = end;
    for f in fills {
        if d.seen.insert(f.key.clone(), if f.at > 0 { f.at } else { now }).is_none() {
            d.pending.entry(f.window.clone()).or_default().push(f);
        }
    }
    judge(eng, d, now);
    let cut = now - BACK_MS - HOUR_MS;
    d.seen.retain(|_, at| *at >= cut);
    d.pending.retain(|_, fs| fs.iter().any(|f| f.at >= cut));
    d.done.retain(|_, at| *at >= now - WAIT_MS - 3 * HOUR_MS);
    d.found.retain(|x| x.at >= now - KEEP_MS);
    d.told.retain(|_, at| *at >= now - KEEP_MS);
    while d.judged.len() > 5000 {
        d.judged.pop_front();
    }
    (d.at, d.error) = (now, String::new());
    let news: Vec<Mismatch> = d.found.iter().filter(|x| !d.told.contains_key(&x.key)).cloned().collect();
    if news.is_empty() {
        return HashSet::new();
    }
    let shown = news.iter().take(5).map(|x| format!("· {}", x.text)).collect::<Vec<_>>().join("\n");
    let more = if news.len() > 5 { format!("（共 {} 处，只列前 5 处）", news.len()) } else { String::new() };
    eng.notes.forget("preopen:reconcile");
    eng.notes.tell(
        "preopen:reconcile",
        format!("⚠️ 对账：Predict 上的成交和账本对不上{more}。正在重新读取这几场的订单记录，真有漏记的会补上：\n{shown}"),
    );
    let windows: HashSet<String> = news.iter().map(|x| x.window.clone()).collect();
    d.told.extend(news.into_iter().map(|x| (x.key, now)));
    eng.store.set(TOLD, Some(&json!(d.told)));
    windows
}

/// 对不上的场次：把每张单的记录重新读一遍。成交只增不减，读到漏掉的就按正常流程补记。返回补了几张。
async fn reread(eng: &Arc<Engine>, windows: HashSet<String>) -> usize {
    let legs: Vec<(u64, Side)> = {
        let st = eng.lock();
        let rows = windows.iter().flat_map(|w| st.book.window(w));
        rows.flat_map(|(id, p)| p.legs().filter(|(_, l)| !l.state.never_placed()).map(move |(side, _)| (id, side)).collect::<Vec<_>>())
            .collect()
    };
    let mut more = 0;
    for (id, side) in legs {
        if eng.stopping() {
            break;
        }
        match crate::cancel::read_leg(eng, id, side, Via::Bulk, Class::Low).await {
            Ok(n) => more += usize::from(!n.more.is_zero()),
            Err(e) if crate::account::hopeless(&e) => break,
            Err(_) => {}
        }
    }
    more
}

/// 逐场判断：开场半小时后、订单都有定论的（最多等 6 小时），且这一场的成交从头读全了。
fn judge(eng: &Engine, d: &mut Inner, now: i64) {
    let (lo, hi) = (now - WAIT_MS - HOUR_MS, now - SETTLE_MS);
    let recent = eng.pick_filled(|_, _, p| (lo..=hi).contains(&p.start_ms).then(|| p.window.to_string()));
    let (windows, rows): (Vec<String>, HashMap<String, Vec<Arc<Pair>>>) = {
        let st = eng.lock();
        let mut names: HashSet<String> = d.pending.keys().cloned().collect();
        names.extend(recent);
        let mut names: Vec<String> = names.into_iter().filter(|w| !d.done.contains_key(w)).collect();
        names.sort();
        let rows = names.iter().map(|w| (w.clone(), st.book.window(w).map(|x| x.1.clone()).collect())).collect();
        (names, rows)
    };
    for w in windows {
        let rows = &rows[&w];
        let Some(begin) = rows.iter().map(|p| p.start_ms).min() else {
            d.alone += d.pending.remove(&w).map_or(0, |f| f.len()); // 别的程序、手动的市场
            continue;
        };
        if begin - WHOLE_MS < d.read_from {
            d.pending.remove(&w);
            d.done.insert(w, begin);
            continue;
        }
        let all = rows.iter().all(|p| p.legs().all(|(_, l)| l.state.never_placed() || l.state == LegState::Final));
        if now < begin + SETTLE_MS || !all && now < begin + WAIT_MS {
            continue;
        }
        let (ok, found, alone) = judge_window(&d.pending.remove(&w).unwrap_or_default(), rows, now);
        d.alone += alone;
        for x in found {
            if !d.found.iter().any(|y| y.key == x.key) {
                d.found.push(x);
            }
        }
        d.judged.push_back((now, ok));
        d.done.insert(w, begin);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::pair::tests::sample;

    const W: &str = "btc-updown-5m-1798048800";
    const ME: &str = "0xAbC0000000000000000000000000000000000001";

    fn event(tx: &str, hash: &str, set: i64, shares: u64, cents: u64, signer: &str) -> Value {
        json!({"transactionHash": tx, "executedAt": "2026-12-23T12:00:00Z", "market": {"id": 501, "categorySlug": W},
               "taker": {"hash": "0xother", "signer": "0x9", "amount": "1"},
               "makers": [{"hash": hash, "signer": signer, "quoteType": "Bid", "outcome": {"indexSet": set},
                           "amount": format!("{shares}000000000000000000"), "price": format!("{cents}0000000000000000")}]})
    }

    fn rows(filled: u64) -> Vec<Arc<Pair>> {
        let mut p = sample(W, 1_798_048_800_000);
        p.apply_fill(Side::Up, 10, filled as u128, 1).unwrap();
        vec![Arc::new(p)]
    }

    #[test]
    fn windows_are_held_against_the_fills() {
        let up = format!("0xa{W}");
        let fills = |events: &[Value]| own_fills(events, ME, false, &HashMap::new());
        // 两笔加起来对得上；别人的不算
        let f = fills(&[
            event("0x1", &up, 1, 4, 49, ME),
            event("0x2", &up, 1, 6, 49, &ME.to_lowercase()),
            event("0x3", "0xz", 1, 9, 49, "0x5"),
        ]);
        assert_eq!(f.len(), 2);
        assert_eq!(judge_window(&f, &rows(10), 0), (1, vec![], 0));
        // 份数不同、账本多记、单号对不上但价格方向相同
        assert!(judge_window(&f, &rows(4), 0).1[0].text.contains("账本 4"));
        assert!(judge_window(&[], &rows(4), 0).1[0].text.contains("没有成交"));
        let twin = fills(&[event("0x1", "0xlost", 2, 5, 49, ME)]);
        assert!(judge_window(&twin, &rows(0), 0).1[0].text.contains("单号"));
        // 价格对不上任何一档：别的程序或手动的，只计数
        let manual = fills(&[event("0x1", "0xhand", 2, 5, 30, ME)]);
        assert_eq!(judge_window(&manual, &rows(0), 0), (0, vec![], 1));
    }

    #[test]
    fn predict_protocol_fills() {
        let e = json!({"transactionHash": "0xT", "executedAt": "2026-12-23T12:00:00Z", "marketId": "77",
                       "taker": {"hash": "0x1", "signer": ME, "side": "ASK", "positionId": "257", "amount": "1000000000000000000", "price": "500000000000000000"}, "makers": []});
        let f = own_fills(&[e], ME, true, &HashMap::from([("77".to_string(), W.to_string())]));
        assert_eq!((f[0].window.as_str(), f[0].index_set, f[0].buy), (W, 2, false));
    }
}
