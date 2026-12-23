//! 让模拟交易所“活”起来：随机成交、到点出结果、随机出故障。随机数按种子固定，跑出问题可以重来。

use std::collections::BTreeMap;

use preopen::cancel::ON_TIME;
use preopen::order::pair::{LegState, Pair, Side};

use super::rig::Rig;
use super::sim::{Fault, Order, Sim, E18};

pub struct Dice(u64);

impl Dice {
    pub fn new(seed: u64) -> Dice {
        Dice(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// 0..n
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    /// 千分之 p 的机会。
    pub fn chance(&mut self, p: u64) -> bool {
        self.below(1000) < p
    }
}

pub struct Life {
    pub dice: Dice,
    /// 每一步每张单成交的机会（千分之）。
    pub fill: u64,
    /// 每一步出一次故障的机会（千分之）。
    pub trouble: u64,
    pub faults: usize,
    pub fills: usize,
}

impl Life {
    pub fn new(seed: u64, fill: u64, trouble: u64) -> Life {
        Life { dice: Dice::new(seed), fill, trouble, faults: 0, fills: 0 }
    }

    pub fn step(&mut self, sim: &Sim) {
        let now = sim.clock.now_ms();
        {
            let mut st = sim.st.lock();
            let ends: Vec<(u64, i64, i64)> =
                st.markets.values().filter(|m| m.winner.is_none()).map(|m| (m.id, m.start, m.card.get().end_of(m.start))).collect();
            for (id, _, end) in &ends {
                // 结束后 20 秒～2 分钟出结果
                if now > end + 20_000 && (self.dice.chance(100) || now > end + 120_000) {
                    let w = 1 + self.dice.below(2) as i64;
                    let m = st.markets.get_mut(id).unwrap();
                    (m.status, m.trading, m.winner) = ("RESOLVED".into(), "CLOSED".into(), Some(w));
                }
            }
            let starts: BTreeMap<u64, i64> = ends.iter().map(|e| (e.0, e.1)).collect();
            for o in st.orders.values_mut().filter(|o| o.status == "OPEN" && now < o.expires * 1000) {
                // 离开场越近越容易成交
                let near = starts.get(&o.market).is_some_and(|s| s - now < 600_000);
                if self.dice.chance(if near { self.fill * 4 } else { self.fill }) {
                    let left = ((o.amount - o.filled) / E18) as u64;
                    let n = if self.dice.chance(500) { left } else { 1 + self.dice.below(left.max(1)) };
                    // 有时成交要过几秒才在记录里显示
                    if self.dice.chance(200) {
                        (o.shown, o.hidden_until) = (o.filled, now + 1_000 + self.dice.below(8_000) as i64);
                    }
                    o.filled = (o.filled + n as u128 * E18).min(o.amount);
                    if o.filled == o.amount {
                        o.status = "FILLED".into();
                    }
                    self.fills += 1;
                }
            }
        }
        if self.dice.chance(self.trouble) {
            let kind = ["place", "remove", "order", "orders", "category", "series", "market"][self.dice.below(7) as usize];
            let f = match self.dice.below(6) {
                0 => Fault::Status(500, "internal_server_error"),
                1 => Fault::Status(429, "too_many_requests"),
                2 => Fault::Lost,
                3 => Fault::Silent,
                4 => Fault::Slow(3_000),
                _ => Fault::Cut,
            };
            sim.fault(kind, f, 1 + self.dice.below(3) as usize);
            self.faults += 1;
        }
    }
}

/// 逐单核对账本和交易所。返回发现的全部不一致。
pub struct Audit {
    pub orders: usize,
    pub filled: usize,
    pub settled: usize,
    pub pnl: f64,
    /// 撤单确认比计划晚的毫秒数（模拟时间），从小到大。
    pub late: Vec<i64>,
    /// 等到签名到期都没撤掉的：（哪一场哪一档, 计划撤单时刻）。
    pub expired: Vec<(String, i64)>,
    pub wrong: Vec<String>,
}

pub fn audit(r: &Rig) -> Audit {
    audit_calm(r, 0)
}

/// `calm`：到这个时刻为止没有人暂停、停止过，撤单只会是按计划的，所以还要查有没有提前撤的。
pub fn audit_calm(r: &Rig, calm: i64) -> Audit {
    let now = r.clock.now_ms();
    let mut out = Audit { orders: 0, filled: 0, settled: 0, pnl: 0.0, late: vec![], expired: vec![], wrong: vec![] };
    if let Err(e) = r.eng().lock().book.audit() {
        out.wrong.push(format!("账本索引：{e}"));
    }
    let rows: Vec<Pair> = {
        let live = r.pairs();
        let old = r.block(r.eng().store.read(|c| {
            let mut q = c.prepare("SELECT slug, body FROM archive UNION ALL SELECT slug, body FROM history")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.filter_map(Result::ok).filter_map(|(s, b)| Pair::from_json(&s, &b).ok()).collect::<Vec<_>>())
        }));
        live.iter().map(|p| (**p).clone()).chain(old.unwrap().unwrap()).collect()
    };
    let st = r.sim.st.lock();
    if st.duplicates > 0 {
        out.wrong.push(format!("同一个哈希发了 {} 次", st.duplicates + 1));
    }
    let mut known: BTreeMap<&str, (&Pair, Side)> = BTreeMap::new();
    for p in &rows {
        for (s, l) in p.legs() {
            known.insert(&l.hash, (p, s));
        }
    }
    out.orders = st.orders.len();
    let mut same: BTreeMap<(&str, u128), Vec<&Order>> = BTreeMap::new();
    for o in st.orders.values() {
        let Some(m) = st.markets.get(&o.market) else { continue };
        same.entry((o.token.as_str(), o.maker)).or_default().push(o);
        let Some((p, side)) = known.get(o.hash.as_str()) else {
            out.wrong.push(format!("交易所有单 {}（{}），账本里没有", o.id, m.slug));
            continue;
        };
        let l = p.leg(*side).unwrap();
        if o.status == "OPEN" && now > p.cancel_ms + 15_000 {
            out.wrong.push(format!("{} 过了撤单时间还挂着", p.slug));
        }
        if o.status == "EXPIRED" {
            out.expired.push((format!("{} {}（{}）", p.slug, side.word(), p.reason), p.cancel_ms));
        }
        if o.removed_ms > 0 && o.removed_ms >= p.cancel_ms {
            out.late.push(o.removed_ms - p.cancel_ms);
        }
        // 按计划撤的，一毫秒也不许早（模拟时钟取整差一毫秒不算）
        if (1..calm).contains(&o.removed_ms) && o.removed_ms + 1 < p.cancel_ms && p.reason == ON_TIME {
            out.wrong.push(format!("{} 提前 {} 毫秒撤了", p.slug, p.cancel_ms - o.removed_ms));
        }
        out.filled += usize::from(o.filled > 0);
        if p.accounted {
            out.settled += 1;
            if l.filled.0 != o.filled {
                out.wrong.push(format!("{} {}：账本成交 {}，交易所 {}", p.slug, side.word(), l.filled, o.filled as f64 / 1e18));
            }
            if let (Some(w), true) = (m.winner, o.filled > 0) {
                let set = if *side == Side::Up { 1 } else { 2 };
                let cost = o.maker as f64 / o.amount as f64 * o.filled as f64 / 1e18;
                out.pnl += if w == set { o.filled as f64 / 1e18 } else { 0.0 } - cost;
            }
        } else if m.winner.is_some() && now > m.card.get().end_of(m.start) + 30 * 60_000 {
            out.wrong.push(format!(
                "{} 出结果半小时了还没结清：{:?} {}",
                p.slug,
                p.phase,
                p.legs().map(|(s, l)| format!("{}{}", s.word(), l.state.word())).collect::<Vec<_>>().join("、")
            ));
        }
    }
    // 同一边同一价位，任何时刻最多一张挂着
    for ((token, _), list) in same.iter_mut() {
        list.sort_by_key(|o| o.placed_ms);
        for w in list.windows(2) {
            let end = match w[0].status.as_str() {
                "CANCELLED" => w[0].removed_ms,
                "EXPIRED" => w[0].expires * 1000,
                "FILLED" => 0,
                _ => i64::MAX,
            };
            if w[1].placed_ms < end {
                out.wrong.push(format!("同一边同一价位同时挂了两张：{token}，{} 和 {}", w[0].id, w[1].id));
            }
            if w[0].filled > 0 {
                out.wrong.push(format!(
                    "成交过的价位又挂了一次：{token}，{}（成交 {}）之后是 {}",
                    w[0].id,
                    w[0].filled as f64 / 1e18,
                    w[1].id
                ));
            }
        }
    }
    let booked: f64 = rows.iter().filter(|p| p.accounted).map(|p| p.pnl.to_f64_lossy()).sum();
    if (booked - out.pnl).abs() > 0.005 {
        out.wrong.push(format!("盈亏对不上：账本 {booked:.4}，按交易所记录 {:.4}", out.pnl));
    }
    for p in &rows {
        for (s, l) in p.legs() {
            if l.state == LegState::Open && !st.orders.contains_key(&*l.hash) {
                out.wrong.push(format!("{} {}：账本说挂着，交易所没有", p.slug, s.word()));
            }
        }
    }
    out.late.sort_unstable();
    out
}
