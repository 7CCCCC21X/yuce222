//! 挂单策略里只看设置和记录、不碰网络的判断：已挂的单和现在的设置差在哪里，档位表改动后哪一档挪到了哪。

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::config::PreopenSettings;
use crate::engine::State;
use crate::market::calendar::Calendar;
use crate::market::rules::window_ok;
use crate::order::book::Rid;
use crate::order::pair::{level_key, LegState, Pair, Phase};
use crate::signing::order::amounts;
use crate::util::jsonx::scalar;

/// 一对挂着的单和现在的设置差在哪里。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Differ {
    /// 根本不该挂：卡关了、已开场、休市、开盘第一场、周末、订单不在或金额对不上。
    Unwanted,
    /// 没有不同。
    Same,
    /// 只是签名到期比现在的设置晚。
    Expiry,
    /// 价格、份数变了，或这一档没有了。
    Ladder,
}

/// 签进单里的（付多少, 得多少）。
fn signed(body: &str) -> Option<(u128, u128)> {
    let v: Value = serde_json::from_str(body).ok()?;
    let o = v.pointer("/data/order").or_else(|| v.get("order"))?;
    let n = |k: &str| scalar(o.get(k)?)?.parse().ok();
    Some((n("makerAmount")?, n("takerAmount")?))
}

pub fn differs(p: &Pair, s: &PreopenSettings, cal: &Calendar, now: i64) -> Differ {
    let Some(card) = p.card else { return Differ::Unwanted };
    if !s.markets.contains(card) || now >= p.start_ms || !window_ok(cal, card, p.start_ms, s) || p.expires <= 0 {
        return Differ::Unwanted;
    }
    let legs: Vec<_> = p.legs().map(|x| x.1).collect();
    let ended: Vec<bool> = legs.iter().map(|l| matches!(l.state, LegState::Final | LegState::Removed) && !l.filled.is_zero()).collect();
    let open = |l: &&crate::order::pair::Leg| l.state == LegState::Open && !l.id.is_empty();
    if ended.iter().any(|e| *e) && !ended.iter().all(|e| *e) && legs.iter().zip(&ended).all(|(l, e)| *e || open(l)) {
        // 一边已成交：另一边是它的对冲，不管设置怎么变都留着
        return Differ::Same;
    }
    let late = p.expires > p.start_ms.div_euclid(1000) - s.timing(card, None).expiry_s;
    let same = s.levels_for(card).get(p.level as usize).is_some_and(|l| l.price == p.price && l.size() == p.shares);
    let Ok(money) = amounts(p.v2, p.price, p.shares) else { return Differ::Unwanted };
    if legs.len() != 2 || legs.iter().any(|l| !open(l) || signed(&l.body) != Some((money.maker, money.taker))) {
        return Differ::Unwanted;
    }
    match (same, late) {
        (false, _) => Differ::Ladder,
        (true, true) => Differ::Expiry,
        (true, false) => Differ::Same,
    }
}

/// 档位表里插了一档、删了一档：价格份数没变、只是换了位置的更深档，把记录挪到新位置，排队位置不丢。
/// 返回挪了几档。
pub fn relevel(st: &mut State, s: &PreopenSettings, cal: &Calendar, now: i64) -> usize {
    let rows: Vec<Rid> = st.book.active().filter(|(_, p)| new_place(p, s).is_some()).map(|x| x.0).collect();
    relevel_these(st, s, cal, now, &rows)
}

/// 这一档在新档位表里换到了第几档；没换、找不到、不该动的返回 None。
pub fn new_place(p: &Pair, s: &PreopenSettings) -> Option<usize> {
    let card = p.card.filter(|_| p.phase == Phase::Active && p.level > 0 && !p.accounted && !p.slug.contains('@'))?;
    let ladder = s.levels_for(card);
    let fits = |i: usize| ladder.get(i).is_some_and(|l| l.price == p.price && l.size() == p.shares);
    if fits(p.level as usize) {
        return None;
    }
    (1..ladder.len()).find(|i| fits(*i))
}

/// 同上，只动这几条。换档只在一场里面发生，所以同一场的要一起给。
pub fn relevel_these(st: &mut State, s: &PreopenSettings, cal: &Calendar, now: i64, rows: &[Rid]) -> usize {
    let mut moves: Vec<(Rid, String, u32)> = vec![];
    for id in rows.iter().copied().filter(|id| !st.placing.contains(id)) {
        let Some((p, at)) = st.book.get(id).and_then(|p| Some((p, new_place(p, s)?))) else { continue };
        let mut there = (**p).clone();
        there.level = at as u32;
        if differs(&there, s, cal, now) == Differ::Same {
            moves.push((id, level_key(&p.window, at as u32), at as u32));
        }
    }
    let mut targets: HashMap<String, usize> = HashMap::new();
    for m in &moves {
        *targets.entry(m.1.clone()).or_default() += 1;
    }
    moves.retain(|m| targets[&m.1] == 1);
    // 目标位置上站着不动的挂单：照设置正常的，或者要保持原样的，都不让位
    loop {
        let moving: HashSet<Rid> = moves.iter().map(|m| m.0).collect();
        let before = moves.len();
        moves.retain(|m| {
            let Some((id, held)) = st.book.find(&m.1).and_then(|id| st.book.get(id).map(|p| (id, p))) else { return true };
            if moving.contains(&id) || held.phase != Phase::Active {
                return true;
            }
            match differs(held, s, cal, now) {
                Differ::Same => false,
                Differ::Unwanted => true,
                _ => !s.keep_placed,
            }
        });
        if moves.len() == before {
            break;
        }
    }
    let moving: HashSet<Rid> = moves.iter().map(|m| m.0).collect();
    for (_, key, _) in &moves {
        if let Some(id) = st.book.find(key).filter(|id| !moving.contains(id)) {
            st.book.step_aside(id);
        }
    }
    let mut renames = vec![];
    for (id, key, at) in moves {
        let attempt = st.book.next_attempt(&key);
        st.book.touch(id, |p| (p.level, p.attempt) = (at, attempt));
        renames.push((id, key));
    }
    if renames.is_empty() || !st.book.rename(&renames) {
        return 0;
    }
    renames.len()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::config::Env;
    use crate::order::pair::tests::sample;
    use crate::order::pair::{Leg, Side};
    use crate::util::num::{Cents, Shares};

    const T: i64 = 1_798_048_800_000; // 周三
    const W: &str = "btc-updown-5m-1798048800";

    pub fn settings(extra: &[(&str, &str)]) -> PreopenSettings {
        let mut e: Env = [("PREOPEN_15M", "on"), ("PREOPEN_MARKETS", "btc5,eth5"), ("PREOPEN_PRICE_CENTS", "49"), ("PREOPEN_SHARES", "10")]
            .iter()
            .chain(extra)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        e.entry("PREOPEN_OWN_MARKETS".into()).or_default();
        PreopenSettings::from_env(&e, true).unwrap()
    }

    /// 一档真实金额的挂单。
    pub fn quoted(window: &str, start: i64, level: u32, cents: u8, shares: u64) -> Pair {
        let mut p = sample(&level_key(window, level), start);
        (p.level, p.price, p.shares) = (level, Cents(cents), Shares::whole(shares));
        let money = amounts(false, p.price, p.shares).unwrap();
        for (side, l) in p.legs_mut() {
            let token = if side == Side::Up { "17" } else { "27" };
            let body = format!(
                r#"{{"data":{{"order":{{"tokenId":"{token}","makerAmount":"{}","takerAmount":"{}"}}}}}}"#,
                money.maker, money.taker
            );
            *l = Leg { body: body.into(), ..l.clone() };
        }
        p
    }

    fn how(p: &Pair, s: &PreopenSettings, now: i64) -> Differ {
        differs(p, s, &Calendar::default(), now)
    }

    #[test]
    fn what_makes_an_order_differ() {
        let now = T - 3_600_000;
        let s = settings(&[]);
        let p = quoted(W, T, 0, 49, 10);
        assert_eq!(how(&p, &s, now), Differ::Same);
        assert_eq!(how(&p, &s, T), Differ::Unwanted, "已开场");
        assert_eq!(how(&p, &settings(&[("PREOPEN_MARKETS", "eth5")]), now), Differ::Unwanted, "卡关了");
        assert_eq!(how(&p, &settings(&[("PREOPEN_PRICE_CENTS", "48")]), now), Differ::Ladder);
        // 到期设得更早：旧单留得太久；设得更晚：旧单更保守，照留
        assert_eq!(how(&p, &settings(&[("PREOPEN_CANCEL_SECONDS", "40"), ("PREOPEN_EXPIRY_SECONDS", "30")]), now), Differ::Expiry);
        assert_eq!(how(&p, &settings(&[("PREOPEN_CANCEL_SECONDS", "10"), ("PREOPEN_EXPIRY_SECONDS", "5")]), now), Differ::Same);
        // 金额和签名对不上、有一边状态不明
        let mut odd = p.clone();
        odd.shares = Shares::whole(11);
        assert_eq!(how(&odd, &s, now), Differ::Unwanted);
        let mut odd = p.clone();
        odd.up.as_mut().unwrap().state = LegState::Unknown;
        assert_eq!(how(&odd, &s, now), Differ::Unwanted);
        // 一边成交完了：另一边不管设置怎么变都留着
        let mut half = p.clone();
        half.apply_fill(Side::Up, 1, 1, now).unwrap();
        half.up.as_mut().unwrap().state = LegState::Final;
        assert_eq!(how(&half, &settings(&[("PREOPEN_PRICE_CENTS", "40")]), now), Differ::Same);
    }

    fn state(rows: Vec<Pair>) -> State {
        let mut st = State::default();
        for p in rows {
            st.book.insert(p).unwrap();
        }
        st
    }

    #[test]
    fn a_level_put_in_moves_the_rest_down_without_withdrawing() {
        let now = T - 3_600_000;
        // 原来 49, 47×20, 46×30；在 47 前面插一档 48×15
        let mut st = state(vec![quoted(W, T, 0, 49, 10), quoted(W, T, 1, 47, 20), quoted(W, T, 2, 46, 30)]);
        let s = settings(&[("PREOPEN_LEVELS", "48x15,47x20,46x30")]);
        assert_eq!(relevel(&mut st, &s, &Calendar::default(), now), 2);
        let at = |st: &State, n: u32| st.book.at(&level_key(W, n)).map(|p| (p.price.0, p.level));
        assert_eq!((at(&st, 1), at(&st, 2), at(&st, 3)), (None, Some((47, 2)), Some((46, 3))));
        st.book.audit().unwrap();
        // 再删掉 48：挪回去
        let s = settings(&[("PREOPEN_LEVELS", "47x20,46x30")]);
        assert_eq!(relevel(&mut st, &s, &Calendar::default(), now), 2);
        assert_eq!((at(&st, 1), at(&st, 2), at(&st, 3)), (Some((47, 1)), Some((46, 2)), None));
        st.book.audit().unwrap();
    }

    #[test]
    fn a_kept_level_does_not_give_way() {
        let now = T - 3_600_000;
        let rows = || vec![quoted(W, T, 1, 45, 5), quoted(W, T, 2, 46, 30)];
        let ladder = ("PREOPEN_LEVELS", "46x30,44x9");
        // 平常：45×5 不要了，让位改名；46×30 挪到第 2 档
        let mut st = state(rows());
        assert_eq!(relevel(&mut st, &settings(&[ladder]), &Calendar::default(), now), 1);
        assert_eq!(st.book.at(&format!("{W}#1")).unwrap().price.0, 46);
        assert_eq!(st.book.at(&format!("{W}#1@0")).unwrap().price.0, 45);
        // 选了保持原样：45×5 不动，46×30 也留在原来的键上
        let mut st = state(rows());
        assert_eq!(relevel(&mut st, &settings(&[ladder, ("PREOPEN_KEEP_PLACED", "on")]), &Calendar::default(), now), 0);
        assert_eq!(st.book.at(&format!("{W}#2")).unwrap().price.0, 46);
    }
}
