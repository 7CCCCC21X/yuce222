//! 别人的交易：每一场从发布到开场，按固定的随机数生成挂单、撤单、吃单，盘口和成交记录都从这里来。
//! 同一个种子每次一样，可以拿来和程序算出来的逐笔核对。

use std::collections::BTreeMap;

use preopen::order::pair::Side;
use serde_json::{json, Value};

const ONE: u128 = 1_000_000_000_000_000_000;
/// 撮合到上链、上链到接口查得到。
pub const CHAIN_MS: i64 = 400;
pub const INDEX_MS: i64 = 500;
/// 对照账户（方案第 8 页）和几个路人。
const ACCOUNTS: [&str; 5] = [
    "0x31B562c51c4381464949Da9B6942386b7B4B6411",
    "0x5450c96e6d26Ac81f489dA7938c35cC0b59Cf8ad",
    "0x1111111111111111111111111111111111111111",
    "0x2222222222222222222222222222222222222222",
    "0x3333333333333333333333333333333333333333",
];

/// 被吃掉的一张挂单：（价, 份数, 谁的）。
pub type Eaten = (u8, u64, usize);

#[derive(Clone, Debug)]
pub enum Move {
    Add(Side, u8, u64),
    Cut(Side, u8, u64),
    /// 从最好的价往下吃：被吃的都是买 `Side` 的挂单。
    Sweep(Side, Vec<Eaten>),
}

pub struct Tale {
    pub moves: Vec<(i64, Move)>,
    /// 走到第几步、那时的盘口。
    at: usize,
    book: [BTreeMap<u8, u64>; 2],
    changed: i64,
}

pub struct Dice(pub u64);

impl Dice {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn slot(s: Side) -> usize {
    usize::from(s == Side::Down)
}

impl Tale {
    pub fn new(seed: u64, id: u64, listed: i64, start: i64) -> Tale {
        let mut d = Dice(seed ^ id.wrapping_mul(0x5851_f42d_4c95_7f2d));
        let mut book: [BTreeMap<u8, u64>; 2] = Default::default();
        let mut moves = vec![];
        let mut now = listed;
        let step = |book: &mut [BTreeMap<u8, u64>; 2], at: i64, m: Move, moves: &mut Vec<(i64, Move)>| {
            match &m {
                Move::Add(s, p, n) => *book[slot(*s)].entry(*p).or_default() += n,
                Move::Cut(s, p, n) => *book[slot(*s)].get_mut(p).unwrap() -= n,
                Move::Sweep(s, legs) => legs.iter().for_each(|(p, n, _)| *book[slot(*s)].get_mut(p).unwrap() -= n),
            }
            book.iter_mut().for_each(|b| b.retain(|_, n| *n > 0));
            moves.push((at, m));
        };
        for s in Side::BOTH {
            for p in 44..=49 {
                step(&mut book, now, Move::Add(s, p, 20 + d.below(200)), &mut moves);
            }
        }
        while now < start - 2_000 {
            let near = start - now < 600_000;
            now += if near { 200 + d.below(3_500) } else { 20_000 + d.below(180_000) } as i64;
            let s = Side::BOTH[d.below(2) as usize];
            let other = book[slot(s.other())].keys().next_back().copied().unwrap_or(0);
            match d.below(20) {
                0..=8 => {
                    // 两边最高的买价加起来不到 1 U，才不会自己成交；不超过 51¢，挂 48¢ 的那边就不会吃单
                    let top = (99 - other).min(51);
                    let p = 44 + d.below(top.saturating_sub(43).max(1) as u64) as u8;
                    step(&mut book, now, Move::Add(s, p.min(top), 1 + d.below(90)), &mut moves);
                }
                9..=16 => {
                    let list: Vec<(u8, u64)> = book[slot(s)].iter().map(|(p, n)| (*p, *n)).collect();
                    if let Some((p, n)) = list.get(d.below(list.len() as u64) as usize) {
                        step(&mut book, now, Move::Cut(s, *p, 1 + d.below((*n).min(70))), &mut moves);
                    }
                }
                _ => {
                    let most = if d.below(6) == 0 { 260 } else { 45 };
                    let mut left = 1 + d.below(most);
                    let mut legs: Vec<Eaten> = vec![];
                    for (p, n) in book[slot(s)].iter().rev() {
                        // 一档上有一两张不同的人的单
                        let n = (*n).min(left);
                        let first = if n > 3 && d.below(2) == 0 { 1 + d.below(n - 1) } else { n };
                        for part in [first, n - first] {
                            if part > 0 {
                                legs.push((*p, part, d.below(ACCOUNTS.len() as u64) as usize));
                            }
                        }
                        left -= n;
                        if left == 0 {
                            break;
                        }
                    }
                    if !legs.is_empty() {
                        step(&mut book, now, Move::Sweep(s, legs), &mut moves);
                    }
                }
            }
        }
        moves.retain(|m| m.0 < start);
        Tale { moves, at: 0, book: Default::default(), changed: listed }
    }

    /// 走到 `now`；返回这一路上有没有变化。
    pub fn play(&mut self, now: i64) -> bool {
        let before = self.at;
        while let Some((at, m)) = self.moves.get(self.at).filter(|m| m.0 <= now) {
            match m {
                Move::Add(s, p, n) => *self.book[slot(*s)].entry(*p).or_default() += n,
                Move::Cut(s, p, n) => *self.book[slot(*s)].get_mut(p).unwrap() -= n,
                Move::Sweep(s, legs) => legs.iter().for_each(|(p, n, _)| *self.book[slot(*s)].get_mut(p).unwrap() -= n),
            }
            self.changed = *at;
            self.at += 1;
        }
        self.book.iter_mut().for_each(|b| b.retain(|_, n| *n > 0));
        self.at > before
    }

    /// 接口写法的盘口：按涨标价，买跌的单写成卖涨。
    pub fn book(&mut self, id: u64, now: i64) -> Value {
        self.play(now);
        let bids: Vec<Value> = self.book[0].iter().rev().map(|(p, n)| json!([*p as f64 / 100.0, n])).collect();
        let asks: Vec<Value> = self.book[1].iter().rev().map(|(p, n)| json!([(100 - *p) as f64 / 100.0, n])).collect();
        let done = self.moves[..self.at].iter().filter(|m| matches!(m.1, Move::Sweep(..))).count();
        json!({"version": 1, "marketId": id, "updateTimestampMs": self.changed, "orderCount": 9, "bids": bids, "asks": asks,
               "lastOrderSettled": {"id": done.to_string(), "price": "0.48", "kind": "LIMIT", "marketId": id, "side": "Bid", "outcome": "Yes"},
               "settlementsPending": {"asks": [], "bids": []}})
    }

    /// 接口写法的成交记录，新的在前：到 `now` 为止查得到、上链时刻在 (after, before) 之间的。
    pub fn matches(&self, id: u64, v2: bool, now: i64, after: i64, before: i64) -> Vec<Value> {
        let mut out = vec![];
        for (i, (at, m)) in self.moves.iter().enumerate() {
            let Move::Sweep(side, legs) = m else { continue };
            let done = (at + CHAIN_MS).div_euclid(1000) * 1000;
            if at + CHAIN_MS + INDEX_MS > now || done <= after || done >= before {
                continue;
            }
            let hex = format!("{at:012x}7{:03x}8{:03x}{id:012x}", i % 4096, i / 4096);
            let settlement = format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]);
            let set = |s: Side| if s == Side::Up { 1 } else { 2 };
            let token = |s: Side| super::sim::Sim::token(id, set(s));
            let whole: u64 = legs.iter().map(|l| l.1).sum();
            // 吃单方卖 `side`；一半的记录写成买对面，两种写法是一回事
            let party = |s: Side, bid: bool, cents: u64, n: u64, who: &str, hash: String| {
                let (price, amount) = ((cents as u128 * ONE / 100).to_string(), (n as u128 * ONE).to_string());
                if v2 {
                    json!({"hash": hash, "signer": who, "side": if bid { "BID" } else { "ASK" }, "positionId": token(s), "amount": amount, "price": price, "fee": "0"})
                } else {
                    json!({"hash": hash, "signer": who, "quoteType": if bid { "Bid" } else { "Ask" }, "amount": amount, "price": price,
                           "outcome": {"name": s.word(), "indexSet": set(s), "onChainId": token(s), "positionId": token(s)}, "fee": {"amount": "0", "type": "SHARES"}})
                }
            };
            let maker = |k: usize, l: &Eaten| {
                let hash = format!("0xm{id}-{i}-{k}");
                if (i + k).is_multiple_of(2) {
                    party(*side, true, l.0 as u64, l.1, ACCOUNTS[l.2], hash)
                } else {
                    party(side.other(), false, 100 - l.0 as u64, l.1, ACCOUNTS[l.2], hash)
                }
            };
            let taker = party(
                *side,
                false,
                legs.last().unwrap().0 as u64,
                whole,
                "0x9999999999999999999999999999999999999999",
                format!("0xt{id}-{i}"),
            );
            let row = |makers: Vec<Value>, piece: usize| {
                let settlement = format!("{}{piece:x}", &settlement[..settlement.len() - 1]);
                let mut v = json!({"transactionHash": format!("0x{:x}{id:x}{i:060x}", 9 - piece.min(8)), "settlementId": settlement, "executedAt": super::sim::rfc3339(done).replace('Z', ".000Z"),
                                   "amountFilled": (whole as u128 * ONE).to_string(), "priceExecuted": "480000000000000000", "taker": taker.clone(), "makers": makers});
                if v2 {
                    v["marketId"] = json!(id);
                } else {
                    v["market"] = json!({"id": id, "title": "BTC", "description": "很长的说明".repeat(40)});
                }
                v
            };
            let list: Vec<Value> = legs.iter().enumerate().map(|(k, l)| maker(k, l)).collect();
            if !v2 {
                // 旧协议的记录一张挂单一条
                out.extend(list.into_iter().map(|m| row(vec![m], 0)));
            } else if i % 3 == 0 {
                out.push(row(list, 0));
            } else {
                // 一张吃单按价位拆成几笔上链；交易哈希没有先后，更深的那笔反而排在前面
                let mut pieces: BTreeMap<u8, Vec<Value>> = BTreeMap::new();
                for (l, m) in legs.iter().zip(list) {
                    pieces.entry(l.0).or_default().push(m);
                }
                out.extend(pieces.into_values().rev().enumerate().map(|(k, part)| row(part, k)));
            }
        }
        out.reverse();
        out
    }
}
