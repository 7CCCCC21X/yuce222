//! 排队位置：新发布的场次挂上后读一次盘口，记下前面还有多少份；撮合开启时再读一次。
//! 走最低优先级，从不挡下单和撤单。

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::engine::Engine;
use crate::order::pair::{LegState, Pair, Phase, Side};
use crate::util::jsonx::scalar;
use crate::util::num::{parse_decimal_wei, Shares, WEI};

static LOOKING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// 盘口一侧的买单：（价格, 份数），按 1e18 定点。`priced`：盘口报的就是这一边；否则由对面的卖单换算。
fn bids(book: &Value, priced: bool) -> Vec<(i128, i128)> {
    let rows = book.get(if priced { "bids" } else { "asks" }).and_then(Value::as_array).cloned().unwrap_or_default();
    let field = |r: &Value, i: usize, names: &[&str]| {
        r.get(i).or_else(|| names.iter().find_map(|n| r.get(*n))).and_then(scalar).and_then(|t| parse_decimal_wei(&t))
    };
    rows.iter()
        .filter_map(|r| {
            let (price, size) = (field(r, 0, &["price"])?, field(r, 1, &["size", "quantity"])?);
            (price > 0 && price < WEI && size > 0).then(|| (if priced { price } else { WEI - price }, size))
        })
        .collect()
}

fn resting(p: &Pair, side: Side) -> i128 {
    p.leg(side).filter(|l| l.state.out()).map_or(0, |l| p.shares.saturating_sub(l.filled).0 as i128)
}

/// 每条记录两边各排在多少份后面：同价位的、更高价的。两边认不清时返回空。
pub fn figures(book: &Value, rows: &[Arc<Pair>]) -> Vec<(Arc<str>, Value)> {
    let Some(first) = rows.first() else { return vec![] };
    let set = |s: Side| first.leg(s).map_or(0, |l| l.index_set);
    let (up, down) = (set(Side::Up), set(Side::Down));
    if up == 0 || down == 0 || up == down {
        return vec![];
    }
    let priced = if up < down { Side::Up } else { Side::Down };
    let levels = Side::BOTH.map(|s| (s, bids(book, s == priced)));
    let number = |n: i128| Shares(n.max(0) as u128).to_f64_lossy();
    rows.iter()
        .map(|p| {
            let price = p.price.wei();
            let mut out = Map::new();
            for (side, list) in &levels {
                let there: i128 = list.iter().filter(|l| l.0 == price).map(|l| l.1).sum();
                let above: i128 = list.iter().filter(|l| l.0 > price).map(|l| l.1).sum();
                let mine = resting(p, *side);
                let ours: i128 = rows.iter().filter(|o| o.slug != p.slug && o.price > p.price).map(|o| resting(o, *side)).sum();
                // 盘口比自己挂的还少：读得比单子上簿早，那时在的都排在前面
                let early = there < mine;
                let best = list.iter().map(|l| l.0).max();
                let mut v = json!({"same": number(if early { there } else { there - mine }), "better": number(above - ours),
                                   "best": best.map(number)});
                if early {
                    v["early"] = json!(true);
                }
                out.insert(side.key().into(), v);
            }
            (p.slug.clone(), Value::Object(out))
        })
        .collect()
}

/// 挂上之后读一次盘口；一场几档陆续挂上的，隔一秒再补读，最多五次。
pub fn look_soon(eng: &Arc<Engine>, window: Arc<str>, market_id: Arc<str>) {
    if eng.api.is_dry() || !LOOKING.lock().insert(window.to_string()) {
        return;
    }
    let me = eng.clone();
    eng.spawn(&eng.core, "看排队位置", async move {
        for _ in 0..5 {
            me.clock.sleep(Duration::from_secs(1)).await;
            let asked = me.now();
            let answer = me.api.orderbook(&market_id).await;
            let took = me.now() - asked;
            let rows: Vec<Arc<Pair>> = {
                let st = me.lock();
                st.book
                    .window(&window)
                    .filter(|(_, p)| p.placed_ms > 0 && p.placed_ms <= asked && p.phase == Phase::Active)
                    .map(|x| x.1.clone())
                    .collect()
            };
            note(&me, &rows, answer, asked, took, false);
            let more = me.lock().book.window(&window).any(|(_, p)| p.fresh && p.queue.is_none() && p.phase == Phase::Active);
            if !more || me.stopping() {
                break;
            }
        }
        LOOKING.lock().remove(&*window);
    });
}

/// 撮合开启时再读一次：前面最多还剩多少。
pub fn look_open(eng: &Arc<Engine>, window: Arc<str>, market_id: Arc<str>) {
    if eng.api.is_dry() {
        return;
    }
    let me = eng.clone();
    eng.spawn(&eng.core, "看排队位置", async move {
        let asked = me.now();
        let answer = me.api.orderbook(&market_id).await;
        let took = me.now() - asked;
        let rows: Vec<Arc<Pair>> = me
            .lock()
            .book
            .window(&window)
            .filter(|(_, p)| p.fresh && p.phase == Phase::Active && p.queue_open.is_none())
            .map(|x| x.1.clone())
            .collect();
        note(&me, &rows, answer, asked, took, true);
    });
}

fn note(eng: &Engine, rows: &[Arc<Pair>], answer: Result<Value, crate::network::api::ApiError>, at: i64, took: i64, open: bool) {
    let (list, error) = match &answer {
        Ok(book) => (figures(book, rows), "涨跌两边的结果编号认不出，盘口分不清哪边".to_string()),
        Err(e) => (vec![], e.text.clone()),
    };
    let mut st = eng.lock();
    for p in rows.iter().filter(|p| p.fresh) {
        let mut v = list.iter().find(|x| x.0 == p.slug).map_or(json!({"error": error}), |x| x.1.clone());
        v["at"] = json!(at);
        v["ms"] = json!(took);
        if open {
            left(p, &mut v);
        }
        let Some(id) = st.book.find(&p.slug) else { continue };
        st.book.edit(id, |p| {
            let slot = if open { &mut p.queue_open } else { &mut p.queue };
            if slot.is_none() {
                *slot = Some(v);
            }
        });
    }
}

/// 同价位里最多还剩多少在前面：不多于挂上时的，也不多于现在的；自己已有成交时是 0。
fn left(p: &Pair, v: &mut Value) {
    for side in Side::BOTH {
        let had = p.queue.as_ref().and_then(|q| q.pointer(&format!("/{}/same", side.key()))).and_then(Value::as_f64);
        let Some(node) = v.get_mut(side.key()) else { continue };
        let now = node.get("same").and_then(Value::as_f64).unwrap_or(0.0);
        let filled = p.leg(side).is_some_and(|l| !l.filled.is_zero() || l.state == LegState::Final);
        node["left"] = json!(if filled { 0.0 } else { had.map_or(now, |h| h.min(now)) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::pair::tests::sample;
    use crate::util::num::Cents;

    #[test]
    fn who_stands_ahead() {
        // 两档都是自己的：49¢×10、48¢×10；盘口 49¢ 有 35 份、50¢ 有 7 份
        let first = sample("w", 1_798_048_800_000);
        let mut deep = sample("w#1", 1_798_048_800_000);
        deep.price = Cents(48);
        let rows = vec![Arc::new(first), Arc::new(deep)];
        let book = json!({"bids": [["0.50", "7"], ["0.49", "35"], ["0.48", "10"]], "asks": [[0.51, 25.0], {"price": "0.52", "size": "4"}]});
        let f = figures(&book, &rows);
        assert_eq!(f[0].1["up"], json!({"same": 25.0, "better": 7.0, "best": 0.5}));
        assert_eq!(f[0].1["down"], json!({"same": 15.0, "better": 0.0, "best": 0.49}));
        // 更深的一档：上面 49¢ 里自己的 10 份不算别人；48¢ 只有自己
        assert_eq!(f[1].1["up"], json!({"same": 0.0, "better": 32.0, "best": 0.5}));
        assert_eq!(f[1].1["down"]["early"], json!(true));
        assert!(figures(&book, &[]).is_empty());
    }
}
