//! 四本账、两种情景：八个互不相干的小世界，各自挂单、成交、占上限，不合计。
//!
//! 这里只有纯计算，不碰网络和磁盘；时刻都由外面传进来。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::settings::{Address, Cap, Rules};
use super::signal::{self, Averages, Pick, Quote, Reading};
use super::stats::Guess;
use super::tape::{replay, wei_text, Book, Fill, Path, Rest, Tape};
use crate::order::pair::{Outcome, Side};
use crate::util::num::{decimal_text, Cents, Shares, Usd, CENT_WEI, WEI};

/// 开场前这几个时点检查信号：第一次满足就挂，之后不追价。
pub const CHECKS: [i64; 3] = [300, 240, 180];
/// 只记录预测、盘口和已成交量的时点。
pub const LOOK_S: i64 = 120;
/// B、C、A 组同时点对照的撤单时刻。
pub const PULL_S: i64 = 60;
/// A 组的撤单时刻、签名到期（几组都一样）。
pub const FAR_PULL_S: i64 = 20;
pub const EXPIRE_S: i64 = 10;
/// 不足这么多秒不再发任何新委托。
pub const ENTRY_S: i64 = 180;
/// A 组提前多久挂。
pub const AHEAD_S: i64 = 86_400;
/// 从这时起盯着这一场的成交和盘口：第一个时点要用前 120 秒的成交。
pub const NEAR_S: i64 = 430;
/// 撤单没确认时多久再查一次。
pub const AGAIN_MS: i64 = 2_000;
/// 撤单确认之后再等这么久读到的成交，才算把上链慢的也读齐了。
pub const SETTLE_MS: i64 = 8_000;
/// 秒线、成交断了这么久就不拿来做决定。
pub const PRICE_STALE_MS: i64 = 5_000;
pub const TRADE_STALE_MS: i64 = 20_000;
/// 晚于计划时刻这么久才轮到的检查作废（重启、卡顿）。
pub const LATE_MS: i64 = 3_000;
/// 买单至少 1 U，份数按 0.01 份取整。
const LEAST: Usd = Usd::whole(1);
const LOT: u128 = WEI as u128 / 100;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Group {
    A,
    Twin,
    B,
    C,
}

impl Group {
    pub const ALL: [Group; 4] = [Group::A, Group::Twin, Group::B, Group::C];
    /// 按 B、C 的时点挂撤的几组。
    pub const NEAR: [Group; 3] = [Group::Twin, Group::B, Group::C];
    pub const fn key(self) -> &'static str {
        match self {
            Group::A => "A",
            Group::Twin => "A2",
            Group::B => "B",
            Group::C => "C",
        }
    }
    pub fn parse(key: &str) -> Option<Group> {
        Group::ALL.into_iter().find(|g| g.key() == key)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Scene {
    /// 保守：只有真扫过这一档的成交才往前排；撤单确认之前都可能成交。
    Strict,
    /// 宽松：前面的人撤单也让出位置；撤单一发出就算撤掉。
    Loose,
}

impl Scene {
    pub const ALL: [Scene; 2] = [Scene::Strict, Scene::Loose];
    pub const fn key(self) -> &'static str {
        match self {
            Scene::Strict => "strict",
            Scene::Loose => "loose",
        }
    }
    pub fn parse(key: &str) -> Option<Scene> {
        Scene::ALL.into_iter().find(|s| s.key() == key)
    }
}

/// 涨、跌写成 up / down。
pub mod side_text {
    use crate::order::pair::Side;
    pub fn serialize<S: serde::Serializer>(x: &Side, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(x.key())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Side, D::Error> {
        let t: std::borrow::Cow<'de, str> = serde::Deserialize::deserialize(d)?;
        Side::BOTH.into_iter().find(|x| x.key() == t).ok_or_else(|| serde::de::Error::custom("不是 up 或 down"))
    }
}

/// 一张模拟挂单。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Order {
    /// 首单；假 = B 组补的反向单。
    pub lead: bool,
    #[serde(with = "side_text")]
    pub side: Side,
    /// 整数分。
    pub price: u8,
    #[serde(with = "wei_text")]
    pub shares: u128,
    /// 决定挂的时刻、收到盘口回应的时刻（从这时起算挂上）。
    pub sent: i64,
    pub live: i64,
    /// 挂上时同价排在前面的量。
    #[serde(with = "wei_text")]
    pub ahead: u128,
    /// 发出撤单、确认撤掉的时刻；0 = 还没有。
    pub pulled: i64,
    pub gone: i64,
    pub fills: Vec<Fill>,
    /// 前面还剩多少。
    #[serde(with = "wei_text")]
    pub left: u128,
}

impl Order {
    pub fn filled(&self) -> Shares {
        Shares(self.fills.iter().map(|f| f.shares).sum())
    }
    /// 到什么时候为止还可能成交。
    pub fn off(&self, scene: Scene, start: i64) -> i64 {
        let expires = start - EXPIRE_S * 1000;
        let end = if scene == Scene::Strict { self.gone } else { self.pulled };
        if end > 0 {
            end.min(expires)
        } else {
            expires
        }
    }
    /// 还没成交、也还不能确定已经撤掉的份数：占着上限。没确认的撤单一直占着。
    pub fn resting(&self, now: i64, start: i64) -> Shares {
        if self.gone > 0 || now >= start - EXPIRE_S * 1000 {
            return Shares::ZERO;
        }
        Shares(self.shares).saturating_sub(self.filled())
    }
    /// 撤单发出之后才成交的。
    pub fn late(&self) -> Shares {
        Shares(self.fills.iter().filter(|f| self.pulled > 0 && f.at > self.pulled).map(|f| f.shares).sum())
    }
}

/// 一场里两边的仓位。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Holding {
    pub shares: [Shares; 2],
    pub cost: [Usd; 2],
}

const fn slot(side: Side) -> usize {
    match side {
        Side::Up => 0,
        Side::Down => 1,
    }
}

/// a × b ÷ c，中间用 256 位。
fn mul_div(a: u128, b: u128, c: u128) -> u128 {
    use alloy_primitives::U256;
    if c == 0 {
        return 0;
    }
    (U256::from(a) * U256::from(b) / U256::from(c)).try_into().unwrap_or(u128::MAX)
}

impl Holding {
    pub fn add(&mut self, side: Side, price: Cents, shares: Shares) {
        self.shares[slot(side)] += shares;
        self.cost[slot(side)] += price.cost(shares);
    }
    pub fn total_cost(&self) -> Usd {
        self.cost[0] + self.cost[1]
    }
    pub fn total_shares(&self) -> Shares {
        self.shares[0] + self.shares[1]
    }
    pub fn is_empty(&self) -> bool {
        self.total_shares().is_zero()
    }
    /// 结算毛利 = 胜方派彩 − 两侧总成本；平局每份 0.5 U。
    pub fn pnl(&self, outcome: Outcome) -> Usd {
        let pay = |side: Side| Cents(outcome.pays(side) as u8).cost(self.shares[slot(side)]);
        pay(Side::Up) + pay(Side::Down) - self.total_cost()
    }
    /// 两侧份额的较小值。
    pub fn paired(&self) -> Shares {
        self.shares[0].min(self.shares[1])
    }
    /// 配对毛利 = 配对量 ×（1 U − 两侧成交均价之和）。
    pub fn paired_pnl(&self) -> Usd {
        let q = self.paired().0;
        let part = |i: usize| mul_div(q, self.cost[i].0 as u128, self.shares[i].0) as i128;
        Usd(q as i128 - part(0) - part(1))
    }
    /// 没配上对的份数，和它的成本。
    pub fn unpaired(&self) -> (Shares, Usd) {
        let i = usize::from(self.shares[1] > self.shares[0]);
        let n = self.shares[i].saturating_sub(self.shares[1 - i]);
        (n, Usd(mul_div(n.0, self.cost[i].0 as u128, self.shares[i].0) as i128))
    }
    /// 最差会亏多少。`rest`：两边还可能成交的挂单要花的钱——赢的那边没成交、输的那边全成交是最差的。
    pub fn worst(&self, rest: [Usd; 2]) -> Usd {
        let paid = self.total_cost();
        let if_wins = |i: usize| paid + rest[1 - i] - Usd(self.shares[i].0 as i128);
        if_wins(0).max(if_wins(1)).max(Usd::ZERO)
    }
}

/// 一场在一个小世界里的全部挂单。
#[derive(Clone, Debug, PartialEq)]
pub struct Stake {
    pub group: Group,
    pub scene: Scene,
    pub orders: Vec<Order>,
    /// 没挂、少挂的原因。
    pub note: String,
    /// 这一场这一组不再挂（上一场状态不明）。
    pub stop: bool,
}

impl Stake {
    pub fn holding(&self) -> Holding {
        let mut h = Holding::default();
        for o in &self.orders {
            h.add(o.side, Cents(o.price), o.filled());
        }
        h
    }
    fn rest(&self, now: i64, start: i64) -> [Usd; 2] {
        let mut out = [Usd::ZERO; 2];
        for o in &self.orders {
            out[slot(o.side)] += Cents(o.price).cost(o.resting(now, start));
        }
        out
    }
    /// 现在最差会亏多少；没有挂单也没有仓位时返回 None。
    pub fn risk(&self, now: i64, start: i64) -> Option<Usd> {
        let (h, rest) = (self.holding(), self.rest(now, start));
        (!h.is_empty() || rest != [Usd::ZERO; 2]).then(|| h.worst(rest))
    }
    /// 这一侧已成交的加上还挂着的。
    fn side_total(&self, side: Side, now: i64, start: i64) -> Shares {
        self.orders.iter().filter(|o| o.side == side).map(|o| o.filled() + o.resting(now, start)).sum()
    }
}

/// 要挂的一张单。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub group: Group,
    pub scene: Scene,
    pub lead: bool,
    pub side: Side,
    pub price: Cents,
    pub shares: Shares,
}

/// 一场。
#[derive(Clone, Debug)]
pub struct Round {
    pub run: i64,
    pub start: i64,
    pub slug: Arc<str>,
    pub market: String,
    /// 走新协议：成交接口不同。
    pub v2: bool,
    /// 涨、跌的代币编号和 indexSet。
    pub tokens: [String; 2],
    pub sets: [i64; 2],
    /// 盘口按哪一边标价。
    pub yes_up: bool,
    pub fee_bps: u32,
    /// 新协议手续费公式里的指数；旧协议不用。
    pub fee_exp: u32,
    /// 发布时刻、本程序查到的时刻。
    pub published: i64,
    pub found: i64,
    pub tape: Tape,
    pub stakes: Vec<Stake>,
    /// 各时点记下的东西。
    pub marks: Vec<Value>,
    /// 最近一次读成交成功的那次请求，是什么时候发出的；0 = 还没读过。
    pub read_at: i64,
    /// 成交全部读定了。
    pub done: bool,
    /// 收尾时才发现、盯着的时候漏掉的成交条数。
    pub missed: usize,
    /// 对照账户开场前的首笔：（名字, 时刻, 收到时刻, 方向, 价, 份数）。
    pub firsts: Vec<(String, Option<First>)>,
    /// 盘口里写的最近一张结算完的单：变了说明又有成交。
    pub last_settled: String,
    /// 有改动还没存。
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct First {
    pub at: i64,
    pub seen: i64,
    #[serde(with = "side_text")]
    pub side: Side,
    #[serde(with = "wei_text")]
    pub price: u128,
    #[serde(with = "wei_text")]
    pub shares: u128,
}

fn fresh_stakes() -> Vec<Stake> {
    Group::ALL
        .into_iter()
        .flat_map(|group| Scene::ALL.map(|scene| Stake { group, scene, orders: vec![], note: String::new(), stop: false }))
        .collect()
}

impl Round {
    pub fn new(run: i64, start: i64, slug: Arc<str>, market: String) -> Round {
        Round {
            run,
            start,
            slug,
            market,
            v2: false,
            tokens: Default::default(),
            sets: [1, 2],
            yes_up: true,
            fee_bps: 0,
            fee_exp: 1,
            published: 0,
            found: 0,
            tape: Tape::default(),
            stakes: fresh_stakes(),
            marks: vec![],
            read_at: 0,
            done: false,
            missed: 0,
            firsts: vec![],
            last_settled: String::new(),
            dirty: true,
        }
    }

    pub fn stake(&self, group: Group, scene: Scene) -> &Stake {
        self.stakes.iter().find(|s| s.group == group && s.scene == scene).expect("八个世界都在")
    }
    pub fn stake_mut(&mut self, group: Group, scene: Scene) -> &mut Stake {
        self.stakes.iter_mut().find(|s| s.group == group && s.scene == scene).expect("八个世界都在")
    }
    /// B 组有首单还没成交完：一成交就要补反向。
    pub fn awaits_pair(&self) -> bool {
        let leads = self.stakes.iter().filter(|s| s.group == Group::B).flat_map(|s| &s.orders).filter(|o| o.lead);
        leads.into_iter().any(|o| o.filled().0 < o.shares)
    }
    pub fn has_orders(&self) -> bool {
        self.stakes.iter().any(|s| !s.orders.is_empty())
    }

    /// 收到一份盘口：换上（比手上的旧就不换），记下这几档的变化。返回模拟单是不是因此又有了成交。
    pub fn show(&mut self, book: Book, prices: &[Cents]) -> bool {
        self.tape.show(book, prices);
        let mut held: Vec<(Side, u8)> =
            self.stakes.iter().flat_map(|s| &s.orders).filter(|o| o.gone == 0).map(|o| (o.side, o.price)).collect();
        held.sort_unstable();
        held.dedup();
        // 每一档都要记，不能遇到一个变多的就停
        let more = held.iter().filter(|(side, cents)| self.tape.face(*side, Cents(*cents))).count() > 0;
        if more {
            self.replay();
        }
        self.dirty = true;
        more
    }

    /// 用现在手上的成交和盘口，重算每张模拟单成交了多少。同一边、同一价的几张（B 组分几次补的反向）一起排队。
    pub fn replay(&mut self) {
        let empty: Path = vec![];
        for s in &mut self.stakes {
            let mut places: Vec<(Side, u8)> = s.orders.iter().map(|o| (o.side, o.price)).collect();
            places.sort_unstable();
            places.dedup();
            for (side, cents) in places {
                let (price, scene, start) = (Cents(cents), s.scene, self.start);
                // 挂单按先后记，顺序就是排队的顺序
                let mut mine: Vec<&mut Order> = s.orders.iter_mut().filter(|o| (o.side, o.price) == (side, cents)).collect();
                let rest = |o: &&mut Order| Rest { side, price, shares: o.shares, live: o.live, off: o.off(scene, start), ahead: o.ahead };
                let list: Vec<Rest> = mine.iter().map(rest).collect();
                let path = (scene == Scene::Loose).then(|| self.tape.levels.get(&(side, price)).unwrap_or(&empty).as_slice());
                let facing = self.tape.facing.get(&(side, price)).map_or(&[][..], Vec::as_slice);
                for (o, (fills, left)) in mine.iter_mut().zip(replay(&list, &self.tape.trades, facing, path)) {
                    if (&fills, left) != (&o.fills, o.left) {
                        (o.fills, o.left) = (fills, left);
                        self.dirty = true;
                    }
                }
            }
        }
    }

    /// 撤单后的状态核实了没有：确认撤掉，而且之后又完整读过一次成交。没挂过单的不用核实。
    pub fn verified(&self, group: Group, scene: Scene, now: i64) -> bool {
        self.stake(group, scene).orders.iter().all(|o| {
            let end = if o.gone > 0 { o.gone } else { self.start - EXPIRE_S * 1000 };
            o.filled().0 >= o.shares || now >= end && self.read_at >= end + SETTLE_MS
        })
    }

    /// 发出撤单：还没成交完、还没撤的都记下发出时刻。返回有没有。
    pub fn pull(&mut self, groups: &[Group], now: i64) -> bool {
        let start = self.start;
        let mut any = false;
        for o in self.stakes.iter_mut().filter(|s| groups.contains(&s.group)).flat_map(|s| &mut s.orders) {
            if o.gone == 0 && !o.resting(now, start).is_zero() {
                any = true;
                if o.pulled == 0 {
                    (o.pulled, self.dirty) = (now, true);
                }
            }
        }
        any
    }
    /// 撤单有了回应。
    pub fn confirm(&mut self, groups: &[Group], now: i64) {
        for o in self.stakes.iter_mut().filter(|s| groups.contains(&s.group)).flat_map(|s| &mut s.orders) {
            if o.pulled > 0 && o.gone == 0 {
                (o.gone, self.dirty) = (now, true);
            }
        }
    }

    /// 记下对照账户开场前的首笔成交。
    pub fn note_firsts(&mut self, watch: &[(String, Address)]) {
        let first = |who: &Address| {
            let mut legs = self.tape.trades.iter().filter(|t| t.at < self.start).flat_map(|t| t.legs.iter().map(move |l| (t, l)));
            let (t, l) = legs.find(|(_, l)| l.who == *who)?;
            Some(First { at: t.at, seen: t.seen, side: l.side, price: l.price, shares: l.shares })
        };
        self.firsts = watch.iter().map(|(name, who)| (name.clone(), first(who))).collect();
    }
}

impl Round {
    /// 从记下的时点里取出对两个对照账户的预测。
    pub fn guess(&self) -> Guess {
        let mark = |point: i64| self.marks.iter().find(|m| m["point"].as_i64() == Some(point) && m["at"].is_i64());
        let mut g = Guess::default();
        let (look, pull) = (mark(LOOK_S), mark(PULL_S));
        if let Some(m) = look {
            let (b, d) = (&m["b"], m["signal"]["d"].as_f64());
            if matches!(b["act"].as_str(), Some("go" | "watch")) {
                g.lead = b["side"].as_str().zip(b["cents"].as_u64()).map(|(s, c)| (s.to_string(), c as u8));
                g.fifty = d.and_then(signal::against).map(|s| (s.key().to_string(), 50));
            }
        }
        if let Some(d) = pull.and_then(|m| m["signal"]["d"].as_f64()).filter(|d| (10.0..=25.0).contains(&d.abs())) {
            g.trend = signal::against(d).map(|s| (s.other().key().to_string(), 47));
        }
        let at = |m: Option<&Value>| m.and_then(|m| m["at"].as_i64()).unwrap_or(i64::MAX);
        let (first, second) = (at(look), at(pull));
        g.known = self
            .firsts
            .iter()
            .map(|(name, f)| (name.clone(), f.as_ref().map_or((false, false), |f| (f.seen <= first, f.seen <= second))))
            .collect();
        g
    }
}

/// 全部状态：均线和还没结清的场次。
pub struct State {
    pub rules: Rules,
    pub own: Vec<Address>,
    pub avg: Averages,
    /// 最近一根秒线是什么时候收到的。
    pub price_seen: i64,
    pub rounds: BTreeMap<i64, Round>,
}

impl State {
    pub fn new(rules: Rules, own: Vec<Address>) -> State {
        State { rules, own, avg: Averages::default(), price_seen: 0, rounds: BTreeMap::new() }
    }

    /// 现在能用的偏离；断流或没热好时说明原因。
    pub fn reading(&self, now: i64) -> Result<Reading, String> {
        if self.avg.count() == 0 {
            return Err("还没有币安行情".into());
        }
        let Some(r) = self.avg.read() else {
            return Err(format!("均线还没热好（{} / {} 秒）", self.avg.count(), signal::WARM_S));
        };
        let age = now - (r.second + 1) * 1000;
        if age > PRICE_STALE_MS {
            return Err(format!("行情断流（最近一根秒线是 {:.0} 秒前的）", age as f64 / 1000.0));
        }
        Ok(r)
    }

    fn cap(&self, group: Group) -> Cap {
        if group == Group::A {
            self.rules.far
        } else {
            self.rules.near
        }
    }

    /// 一个小世界现在开着几场、合计最差亏多少。
    pub fn exposure(&self, group: Group, scene: Scene, now: i64) -> (usize, Usd) {
        let open = self.rounds.values().filter_map(|r| r.stake(group, scene).risk(now, r.start));
        open.fold((0, Usd::ZERO), |(n, sum), x| (n + 1, sum + x))
    }

    /// 加上这张单会不会超过上限。
    fn room(&self, start: i64, w: &Want, now: i64) -> Result<(), String> {
        let cap = self.cap(w.group);
        let (mut n, mut risk) = self.exposure(w.group, w.scene, now);
        let s = self.rounds[&start].stake(w.group, w.scene);
        if let Some(own) = s.risk(now, start) {
            (n, risk) = (n - 1, risk - own);
        }
        if n + 1 > cap.rounds {
            return Err(format!("场次到上限（已经开着 {n} 场）"));
        }
        // 下新单前把同方向没成交完的一起算进来
        let whole = Shares::whole(self.rules.shares);
        if s.side_total(w.side, now, start) + w.shares > whole {
            return Err(format!("一侧的份数到上限（{}这边已经有 {} 份）", w.side.word(), s.side_total(w.side, now, start)));
        }
        let mut rest = s.rest(now, start);
        rest[slot(w.side)] += w.price.cost(w.shares);
        let after = risk + s.holding().worst(rest);
        if after > cap.risk {
            return Err(format!("总风险到上限（挂上后合计最差亏 {after} U，上限 {} U）", cap.risk));
        }
        Ok(())
    }

    /// 收到盘口回应：会马上成交的不挂（只做挂单方），其余从此刻起算挂上。
    pub fn place(&mut self, start: i64, w: &Want, sent: i64, now: i64, book: &Book) -> Result<(), String> {
        // 推送可能比这份回应还新：哪一份说会成交都不挂
        let newer = self.rounds.get(&start).and_then(|r| r.tape.book.as_ref()).filter(|b| b.at > book.at);
        let done = if start - now < ENTRY_S * 1000 - LATE_MS {
            Err(format!("轮到时已经过了截止（开场前不足 {ENTRY_S} 秒）"))
        } else if book.crosses(w.side, w.price) || newer.is_some_and(|b| b.crosses(w.side, w.price)) {
            Err(format!("会立刻成交，只挂不吃（{} {}¢）", w.side.word(), w.price))
        } else {
            self.room(start, w, now)
        };
        let r = self.rounds.get_mut(&start).ok_or("这一场已经不在了")?;
        let s = r.stake_mut(w.group, w.scene);
        match &done {
            Ok(()) => {
                let ahead = book.size(w.side, w.price);
                s.note.clear();
                s.orders.push(Order {
                    lead: w.lead,
                    side: w.side,
                    price: w.price.0,
                    shares: w.shares.0,
                    sent,
                    live: now,
                    ahead,
                    pulled: 0,
                    gone: 0,
                    fills: vec![],
                    left: ahead,
                });
            }
            Err(why) => s.note = why.clone(),
        }
        r.dirty = true;
        done
    }

    /// A 组还差哪几边没挂。
    pub fn far_wants(&self, start: i64, now: i64) -> Vec<Want> {
        let Some(r) = self.rounds.get(&start) else { return vec![] };
        let left = start - now;
        if r.done || !(ENTRY_S * 1000..=AHEAD_S * 1000).contains(&left) {
            return vec![];
        }
        self.missing(r, Group::A)
    }

    /// 双边 48¢ 的两组：哪几边还没挂过。
    fn missing(&self, r: &Round, group: Group) -> Vec<Want> {
        let both = Scene::ALL.iter().flat_map(|scene| Side::BOTH.map(|side| (*scene, side)));
        both.filter(|(scene, side)| !r.stake(group, *scene).orders.iter().any(|o| o.side == *side))
            .map(|(scene, side)| Want { group, scene, lead: true, side, price: self.rules.both, shares: Shares::whole(self.rules.shares) })
            .collect()
    }

    /// 一个时点看到的全部东西，和 B、C 各自的选择。
    fn look(&self, start: i64, point: i64, now: i64) -> (Value, Pick, Pick) {
        let r = &self.rounds[&start];
        let reading = self.reading(now);
        let q = |side: Side| signal::last_bid(&r.tape.trades, side, now, self.rules.quote_s, &self.own);
        let quotes = Side::BOTH.map(q);
        let side = reading.as_ref().ok().and_then(|x| signal::against(x.d));
        let q = side.and_then(|s| quotes[slot(s.other())]);
        let no = |why: &String| Pick::No(why.clone());
        let b = match &reading {
            Ok(x) => signal::lead(Some(x), q.as_ref(), &self.rules),
            Err(e) => no(e),
        };
        let c = match &reading {
            Ok(x) => signal::trend(Some(x), &self.rules),
            Err(e) => no(e),
        };
        let cents = |wei: u128| decimal_text(wei as i128 * 100);
        let quote = |q: &Option<Quote>| q.map(|q| json!({"cents": cents(q.price), "at": q.at, "seen": q.seen}));
        let pick = |p: &Pick| match p {
            Pick::Go(s, c) => json!({"act": "go", "side": s.key(), "cents": c.0}),
            Pick::Watch(s, c) => json!({"act": "watch", "side": s.key(), "cents": c.0}),
            Pick::No(why) => json!({"act": "no", "why": why}),
        };
        let traded = Side::BOTH.map(|s| {
            let legs = r.tape.trades.iter().filter(|t| t.at < start).flat_map(|t| &t.legs);
            decimal_text(legs.filter(|l| l.side == s).map(|l| l.shares).sum::<u128>() as i128)
        });
        let book = r.tape.book.as_ref().map(|b| {
            let top = |s: Side| b.bids(s).iter().take(5).map(|(p, n)| json!([cents(*p), decimal_text(*n as i128)])).collect::<Vec<_>>();
            json!({"at": b.at, "seen": b.seen, "up": top(Side::Up), "down": top(Side::Down)})
        });
        let filled = r.stakes.iter().filter(|s| !s.orders.is_empty()).map(|s| {
            let h = s.holding();
            json!([s.group.key(), s.scene.key(), h.shares[0].to_string(), h.shares[1].to_string()])
        });
        let mark = json!({
            "point": point, "at": now, "signal": reading.as_ref().ok(), "no_signal": reading.as_ref().err(), "price_seen": self.price_seen,
            "q": {"up": quote(&quotes[0]), "down": quote(&quotes[1])}, "b": pick(&b), "c": pick(&c), "read_at": r.read_at,
            "book": book, "traded": {"up": traded[0], "down": traded[1]}, "filled": filled.collect::<Vec<_>>(),
        });
        (mark, b, c)
    }

    /// 一个检查时点：记下当时看到的，决定几组各挂什么。`trouble`：整体不能新挂的原因。
    pub fn check(&mut self, start: i64, point: i64, now: i64, trouble: Option<&str>) -> Vec<Want> {
        let cycle = self.rules.card.get().cycle_ms();
        // 每个时点只看一次：刚看完就重启的不重来
        let seen = |r: &Round| r.marks.iter().any(|m| m["point"].as_i64() == Some(point));
        if self.rounds.get(&start).is_none_or(seen) {
            return vec![];
        }
        let (mark, b, c) = self.look(start, point, now);
        // 上一场撤单后的状态没核实：这一场整场不挂
        let unsure: Vec<(Group, Scene)> = match self.rounds.get(&(start - cycle)) {
            Some(last) => {
                let pairs = Group::NEAR.into_iter().flat_map(|g| Scene::ALL.map(|s| (g, s)));
                pairs.filter(|(g, s)| !last.verified(*g, *s, now) || last.missed > 0).collect()
            }
            None => vec![],
        };
        let stale = {
            let r = &self.rounds[&start];
            (now - r.read_at > TRADE_STALE_MS).then(|| "成交断流（这一场的公开成交没读到）".to_string())
        };
        let twin = self.missing(&self.rounds[&start], Group::Twin);
        let shares = Shares::whole(self.rules.shares);
        let mut out = vec![];
        let r = self.rounds.get_mut(&start).expect("刚看过");
        r.marks.push(mark);
        r.dirty = true;
        for s in r.stakes.iter_mut().filter(|s| s.group != Group::A) {
            if unsure.contains(&(s.group, s.scene)) && s.orders.is_empty() {
                s.stop = true;
            }
            let why =
                if s.stop { Some("上一场状态不明（撤单后没核实），这一场不挂") } else { trouble.or(stale.as_deref()) };
            if let Some(why) = why {
                if s.orders.is_empty() {
                    s.note = why.into();
                }
                continue;
            }
            let one = |side, price| Want { group: s.group, scene: s.scene, lead: true, side, price, shares };
            match (s.group, if s.group == Group::B { &b } else { &c }) {
                (Group::Twin, _) => out.extend(twin.iter().filter(|w| w.scene == s.scene)),
                // 只用第一次满足条件的信号：挂过就不再看
                _ if !s.orders.is_empty() => {}
                (_, Pick::Go(side, price)) => out.push(one(*side, *price)),
                (_, Pick::Watch(side, price)) => s.note = format!("只观察不挂（估价买{} {price}¢）", side.word()),
                (_, Pick::No(why)) => s.note = why.clone(),
            }
        }
        out
    }

    /// 只记录、不挂单的时点。
    pub fn observe(&mut self, start: i64, point: i64, now: i64) {
        if self.rounds.contains_key(&start) {
            let mark = self.look(start, point, now).0;
            let r = self.rounds.get_mut(&start).expect("刚看过");
            r.marks.push(mark);
            r.dirty = true;
        }
    }

    /// B 组：主侧又成交了，按成交量补反向。不足 180 秒不再补。
    pub fn pairs(&mut self, start: i64, now: i64) -> Vec<Want> {
        let pair = self.rules.pair;
        let Some(r) = self.rounds.get_mut(&start).filter(|_| start - now >= ENTRY_S * 1000) else { return vec![] };
        let mut out = vec![];
        for s in r.stakes.iter_mut().filter(|s| s.group == Group::B) {
            let Some(main) = s.orders.iter().find(|o| o.lead) else { continue };
            let placed: u128 = s.orders.iter().filter(|o| !o.lead).map(|o| o.shares).sum();
            let more = Shares(main.filled().0.saturating_sub(placed) / LOT * LOT);
            let price = Cents(pair - main.price);
            if more.is_zero() {
                continue;
            }
            if price.cost(more) < LEAST {
                s.note = format!("反向不到 1 U，攒够再补（主侧刚成交 {more} 份）");
                continue;
            }
            out.push(Want { group: Group::B, scene: s.scene, lead: false, side: main.side.other(), price, shares: more });
        }
        out
    }
}

/// 返佣预估（U）：涨跌市场返吃单费的 25%。只单列，不算进毛利。两种协议的手续费公式不同。
pub fn rebate(r: &Round, orders: &[Order]) -> f64 {
    let one = |o: &Order| {
        let p = o.price as f64 / 100.0;
        let curve = if r.v2 { (p * (1.0 - p)).powi(r.fee_exp as i32) } else { p.min(1.0 - p) };
        0.25 * r.fee_bps as f64 / 10_000.0 * curve * o.filled().to_f64_lossy()
    };
    orders.iter().map(one).sum()
}

/// 整分价；不是整分的返回 None。
pub fn cents_of(wei: u128) -> Option<u8> {
    (wei as i128 % CENT_WEI == 0).then_some((wei as i128 / CENT_WEI) as u8)
}

#[cfg(test)]
mod tests {
    use super::super::settings::LabSettings;
    use super::super::tape::{Leg, Trade};
    use super::*;
    use crate::config::Env;

    const ONE: u128 = WEI as u128;
    const T: i64 = 1_798_030_800_000;

    fn state(pairs: &[(&str, &str)]) -> State {
        let env: Env = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let s = LabSettings::from_env(&env, std::path::Path::new("d"), false).unwrap();
        State::new(s.rules, vec![])
    }
    /// 均线热好、偏离是 `d` 附近；最后一秒正好在 `now` 之前。
    fn warm(s: &mut State, now: i64, d: f64) {
        s.avg = Averages::default();
        let first = now.div_euclid(1000) - signal::WARM_S - 60;
        for i in 0..signal::WARM_S + 60 {
            // 最后一分钟匀速走，快线先跟上
            let k = (i - signal::WARM_S).max(0) as f64 / 60.0;
            s.avg.push(first + i, (1e13 * (1.0 + k * d * 1.35 / 10_000.0)) as i64);
        }
        s.price_seen = now;
    }
    fn book(up: &[(u8, u64)], down: &[(u8, u64)]) -> Book {
        let bids: Vec<Value> = up.iter().map(|(p, n)| json!([*p as f64 / 100.0, n])).collect();
        let asks: Vec<Value> = down.iter().map(|(p, n)| json!([(100 - *p) as f64 / 100.0, n])).collect();
        Book::parse(&json!({"updateTimestampMs": 1, "bids": bids, "asks": asks}), true, 1).unwrap()
    }
    /// 同一份盘口，换个时刻。
    fn stamped(mut b: Book, at: i64, seen: i64) -> Book {
        (b.at, b.seen) = (at, seen);
        b
    }
    fn deal(at: i64, side: Side, price: u8, shares: u64) -> Trade {
        let leg = Leg { side, price: Cents(price).wei() as u128, shares: shares as u128 * ONE, who: [7; 20] };
        Trade { id: format!("{at}{side:?}{price}{shares}"), sweep: format!("{at}"), at, done: at, seen: at + 400, legs: vec![leg] }
    }
    fn open(s: &mut State, start: i64) {
        s.rounds.insert(start, Round::new(1, start, format!("btc-updown-5m-{}", start / 1000).into(), "5".into()));
    }
    fn feed(s: &mut State, start: i64, now: i64, list: Vec<Trade>) {
        let r = s.rounds.get_mut(&start).unwrap();
        r.tape.add(list);
        r.read_at = now;
        r.replay();
    }
    fn place(s: &mut State, start: i64, wants: &[Want], now: i64, b: &Book) -> Vec<String> {
        wants.iter().filter_map(|w| s.place(start, w, now, now + 50, b).err()).collect()
    }

    #[test]
    fn money_adds_up_like_the_plan() {
        // 方案第 9 页：51¢ 和 48¢ 各 40 份配对赚 0.40，只成交 51¢ 最差亏 20.40，单边 47¢ 最差亏 18.80
        let mut h = Holding::default();
        h.add(Side::Up, Cents(51), Shares::whole(40));
        assert_eq!((h.worst([Usd::ZERO; 2]), h.unpaired()), (Usd::cents(2_040), (Shares::whole(40), Usd::cents(2_040))));
        h.add(Side::Down, Cents(48), Shares::whole(40));
        for o in [Outcome::Up, Outcome::Down, Outcome::Split] {
            assert_eq!(h.pnl(o), Usd::cents(40));
        }
        assert_eq!((h.paired(), h.paired_pnl(), h.unpaired().0), (Shares::whole(40), Usd::cents(40), Shares::ZERO));
        assert_eq!(h.worst([Usd::ZERO; 2]), Usd::ZERO);
        let mut c = Holding::default();
        c.add(Side::Down, Cents(47), Shares::whole(40));
        assert_eq!(
            (c.worst([Usd::ZERO; 2]), c.pnl(Outcome::Up), c.pnl(Outcome::Split)),
            (Usd::cents(1_880), Usd::cents(-1_880), Usd::cents(120))
        );
        // 两边挂着 48¢：只成交输的那一边最差
        let both = [Usd::cents(1_920); 2];
        assert_eq!(Holding::default().worst(both), Usd::cents(1_920));
        // 配对毛利加方向仓毛利 = 结算毛利
        let mut m = Holding::default();
        m.add(Side::Up, Cents(50), Shares::whole(30));
        m.add(Side::Up, Cents(47), Shares::whole(20));
        m.add(Side::Down, Cents(46), Shares::whole(35));
        let (n, cost) = m.unpaired();
        let alone = |o: Outcome| Cents(o.pays(Side::Up) as u8).cost(n) - cost;
        for o in [Outcome::Up, Outcome::Down, Outcome::Split] {
            assert!((m.paired_pnl() + alone(o) - m.pnl(o)).abs() <= Usd(4), "{o:?}");
        }
    }

    #[test]
    fn b_leads_against_the_move_then_pairs_what_filled() {
        let mut s = state(&[]);
        let now = T - 300_000;
        open(&mut s, T);
        warm(&mut s, now, -8.0);
        // 猜涨；跌这一边最近成交在 48¢ → 估价 51¢
        feed(&mut s, T, now, vec![deal(now - 5_000, Side::Down, 48, 10)]);
        let wants: Vec<Want> = s.check(T, 300, now, None).into_iter().filter(|w| w.group == Group::B).collect();
        assert_eq!(wants.len(), 2, "两种情景各一张");
        assert!(wants.iter().all(|w| w.lead && (w.side, w.price, w.shares) == (Side::Up, Cents(51), Shares::whole(40))));
        assert!(place(&mut s, T, &wants, now, &book(&[(51, 25), (50, 9)], &[(48, 70)])).is_empty());
        assert_eq!(s.rounds[&T].stake(Group::B, Scene::Strict).orders[0].ahead, 25 * ONE);
        // 再到下一个时点：已经挂过，不再看信号
        warm(&mut s, T - 240_000, 8.0);
        assert!(s.check(T, 240, T - 240_000, None).iter().all(|w| w.group != Group::B));
        // 还没成交：不补
        assert!(s.pairs(T, T - 230_000).is_empty());
        // 扫过 51¢ 一共 35 份：前面 25，自己 10；反向 48¢ 补 10 份
        feed(&mut s, T, T - 220_000, vec![deal(T - 221_000, Side::Up, 51, 35)]);
        let more = s.pairs(T, T - 220_000);
        assert_eq!(more.len(), 2);
        assert!(more.iter().all(|w| !w.lead && (w.side, w.price, w.shares) == (Side::Down, Cents(48), Shares::whole(10))), "{more:?}");
        assert!(place(&mut s, T, &more, T - 220_000, &book(&[(50, 9)], &[(48, 70)])).is_empty());
        assert!(s.pairs(T, T - 219_000).is_empty(), "补过的不重复补");
        // 又成交 1 份：反向不到 1 U，先攒着；再成交到够了一起补
        feed(&mut s, T, T - 210_000, vec![deal(T - 211_000, Side::Up, 51, 1)]);
        assert!(s.pairs(T, T - 210_000).is_empty());
        assert!(s.rounds[&T].stake(Group::B, Scene::Strict).note.contains("攒够"));
        feed(&mut s, T, T - 200_000, vec![deal(T - 201_000, Side::Up, 51, 5)]);
        assert_eq!(s.pairs(T, T - 200_000)[0].shares, Shares::whole(6));
        // 正好还剩 180 秒可以补，再晚一毫秒就冻结
        assert_eq!(s.pairs(T, T - 180_000).len(), 2);
        assert!(s.pairs(T, T - 179_999).is_empty(), "不足 180 秒连配对腿也不发");
    }

    #[test]
    fn a_later_quote_on_the_other_side_meets_the_lead() {
        let mut s = state(&[]);
        let now = T - 300_000;
        open(&mut s, T);
        warm(&mut s, now, -8.0);
        feed(&mut s, T, now, vec![deal(now - 5_000, Side::Down, 48, 10)]);
        let wants: Vec<Want> = s.check(T, 300, now, None).into_iter().filter(|w| w.group == Group::B).collect();
        let prices = s.rules.prices();
        let calm = book(&[(51, 25), (50, 9)], &[(48, 70)]);
        assert!(place(&mut s, T, &wants, now, &calm).is_empty());
        // 对面挂出买跌 49¢：和我们的买涨 51¢ 正好凑成 100¢。真有我们这张单就成交了，公开成交里不会有
        let quote = |at: i64, n: u64| stamped(book(&[(50, 9)], &[(49, n), (48, 70)]), at, at + 90);
        let r = s.rounds.get_mut(&T).unwrap();
        assert!(!r.show(stamped(calm.clone(), now + 1_000, now + 1_000), &prices), "没有对上的不算");
        assert!(r.show(quote(now + 20_000, 12), &prices));
        assert!(!r.show(quote(now + 21_000, 12), &prices) && !r.show(quote(now + 19_000, 90), &prices), "没变多的、比手上旧的不算");
        for scene in Scene::ALL {
            let o = &r.stake(Group::B, scene).orders[0];
            assert_eq!(o.fills, [Fill { at: now + 20_000, seen: now + 20_090, shares: 12 * ONE, quote: true }], "{scene:?}");
        }
        // 和扫到的一样：马上按 12 份补反向
        let more = s.pairs(T, now + 21_000);
        assert!(
            more.len() == 2 && more.iter().all(|w| (w.side, w.price, w.shares) == (Side::Down, Cents(48), Shares::whole(12))),
            "{more:?}"
        );
        // 撤掉以后再对上的不算
        let r = s.rounds.get_mut(&T).unwrap();
        r.pull(&Group::NEAR, now + 30_000);
        r.confirm(&Group::NEAR, now + 30_100);
        r.show(quote(now + 40_000, 500), &prices);
        assert_eq!(r.stake(Group::B, Scene::Strict).orders[0].filled(), Shares::whole(12));
    }

    #[test]
    fn late_or_crossing_orders_are_not_placed() {
        let mut s = state(&[]);
        open(&mut s, T);
        let w = Want { group: Group::Twin, scene: Scene::Strict, lead: true, side: Side::Up, price: Cents(48), shares: Shares::whole(40) };
        let calm = book(&[(47, 5)], &[(47, 5)]);
        // 检查时点正好是 180 秒，回应晚几百毫秒没关系；排队等到 177 秒以内就不挂了
        let why = s.place(T, &w, T - 180_000, T - 176_900, &calm).unwrap_err();
        assert!(why.starts_with("轮到时已经过了截止"), "{why}");
        // 推送过来的盘口比回应还新，而且已经会吃单：不挂
        let prices = s.rules.prices();
        s.rounds.get_mut(&T).unwrap().show(stamped(book(&[], &[(52, 3)]), 2, 2), &prices);
        assert!(s.place(T, &w, T - 180_000, T - 179_700, &calm).unwrap_err().starts_with("会立刻成交"));
        s.rounds.get_mut(&T).unwrap().show(stamped(calm.clone(), 3, 3), &prices);
        assert!(s.place(T, &w, T - 180_000, T - 179_700, &calm).is_ok());
    }

    #[test]
    fn rebates_follow_each_protocol() {
        let mut r = Round::new(1, T, "x".into(), "5".into());
        r.fee_bps = 200;
        let fills = vec![Fill { at: 5, seen: 6, shares: 40 * ONE, quote: false }];
        let o = Order {
            lead: true,
            side: Side::Up,
            price: 48,
            shares: 40 * ONE,
            sent: 1,
            live: 2,
            ahead: 0,
            pulled: 0,
            gone: 0,
            fills,
            left: 0,
        };
        // 旧协议：2% × min(p, 1 − p)；新协议：2% ×（p(1 − p)）^指数。返其中的 25%
        let near = |r: &Round, want: f64| {
            assert!((rebate(r, std::slice::from_ref(&o)) - want).abs() < 1e-12, "{}", rebate(r, std::slice::from_ref(&o)))
        };
        near(&r, 0.25 * 0.02 * 0.48 * 40.0);
        r.v2 = true;
        near(&r, 0.25 * 0.02 * 0.2496 * 40.0);
        r.fee_exp = 2;
        near(&r, 0.25 * 0.02 * 0.2496 * 0.2496 * 40.0);
    }

    #[test]
    fn c_places_once_and_never_chases() {
        let mut s = state(&[]);
        open(&mut s, T);
        let c = |w: &[Want]| w.iter().filter(|w| w.group == Group::C).copied().collect::<Vec<_>>();
        warm(&mut s, T - 300_000, 2.0);
        feed(&mut s, T, T - 300_000, vec![]);
        assert!(c(&s.check(T, 300, T - 300_000, None)).is_empty());
        assert!(s.rounds[&T].stake(Group::C, Scene::Loose).note.contains("不在 5～25 bp 之间"));
        warm(&mut s, T - 240_000, 12.0);
        feed(&mut s, T, T - 240_000, vec![]);
        let w = c(&s.check(T, 240, T - 240_000, None));
        assert!(w.len() == 2 && w.iter().all(|w| (w.side, w.price) == (Side::Up, Cents(47))), "顺势：高于慢线买涨 {w:?}");
        // 对面卖到 47¢：挂上去会立刻成交，不挂，下个时点还可以再试
        assert_eq!(place(&mut s, T, &w, T - 240_000, &book(&[(46, 5)], &[(53, 5)])).len(), 2);
        warm(&mut s, T - 180_000, 12.0);
        feed(&mut s, T, T - 180_000, vec![]);
        let w = c(&s.check(T, 180, T - 180_000, None));
        assert!(w.len() == 2 && place(&mut s, T, &w, T - 180_000, &book(&[(46, 5)], &[(52, 5)])).is_empty());
        assert_eq!(s.rounds[&T].marks.len(), 3);
    }

    #[test]
    fn the_control_group_quotes_both_sides_at_the_same_moments() {
        let mut s = state(&[]);
        open(&mut s, T);
        feed(&mut s, T, T - 300_000, vec![]);
        // 没有行情：B、C 不挂，A 的同时点对照照挂
        let w = s.check(T, 300, T - 300_000, None);
        assert!(w.len() == 4 && w.iter().all(|w| w.group == Group::Twin && w.price == Cents(48)));
        // 涨那边会吃单：只挂上跌那边，下个时点只补涨
        assert_eq!(place(&mut s, T, &w, T - 300_000, &book(&[], &[(52, 3)])).len(), 2);
        feed(&mut s, T, T - 240_000, vec![]);
        let w = s.check(T, 240, T - 240_000, None);
        assert!(w.len() == 2 && w.iter().all(|w| w.side == Side::Up));
        // 成交读不到、整体有问题：都不挂
        assert!(s.check(T, 180, T - 240_000 + TRADE_STALE_MS + 1, None).is_empty());
        feed(&mut s, T, T - 180_000, vec![]);
        assert!(s.check(T, 180, T - 180_000, Some("时钟异常")).is_empty());
    }

    #[test]
    fn unknown_cancels_stop_the_next_round() {
        let mut s = state(&[]);
        let next = T + 300_000;
        open(&mut s, T);
        open(&mut s, next);
        feed(&mut s, T, T - 300_000, vec![]);
        let w = s.check(T, 300, T - 300_000, None);
        place(&mut s, T, &w, T - 300_000, &book(&[(48, 10)], &[(48, 10)]));
        let r = s.rounds.get_mut(&T).unwrap();
        assert!(r.pull(&Group::NEAR, T - 60_000));
        assert!(r.pull(&Group::NEAR, T - 58_000), "没确认就接着催，发出时刻按第一次算");
        assert_eq!(r.stake(Group::Twin, Scene::Strict).orders[0].pulled, T - 60_000);
        feed(&mut s, next, T, vec![]);
        // 一直没确认：到下一场的第一个时点还不知道状态
        let risky = s.exposure(Group::Twin, Scene::Strict, T - 30_000);
        assert_eq!(risky, (1, Usd::cents(1_920)), "没确认撤掉的一直占着上限");
        let mut stuck = State { rounds: s.rounds.clone(), avg: Averages::default(), rules: s.rules.clone(), own: vec![], price_seen: 0 };
        assert!(stuck.check(next, 300, T, None).is_empty());
        assert!(stuck.rounds[&next].stake(Group::Twin, Scene::Strict).note.contains("状态不明"));
        // 就算之后核实了，这一整场也不挂
        feed(&mut stuck, T, T + 30_000, vec![]);
        feed(&mut stuck, next, T + 60_000, vec![]);
        assert!(stuck.check(next, 240, T + 60_000, None).is_empty());
        // 确认了、之后又读过一次成交：照常挂
        s.rounds.get_mut(&T).unwrap().confirm(&Group::NEAR, T - 59_900);
        assert!(!s.rounds[&T].verified(Group::Twin, Scene::Strict, T - 55_000));
        feed(&mut s, T, T - 50_000, vec![]);
        assert!(s.rounds[&T].verified(Group::Twin, Scene::Strict, T - 50_000));
        assert_eq!(s.exposure(Group::Twin, Scene::Strict, T - 50_000), (0, Usd::ZERO));
        assert_eq!(s.check(next, 300, T, None).len(), 4);
    }

    #[test]
    fn fills_after_the_cancel_was_sent() {
        let mut s = state(&[]);
        open(&mut s, T);
        feed(&mut s, T, T - 300_000, vec![]);
        let w = s.check(T, 300, T - 300_000, None);
        place(&mut s, T, &w, T - 300_000, &book(&[], &[]));
        let r = s.rounds.get_mut(&T).unwrap();
        r.pull(&Group::NEAR, T - 60_000);
        r.confirm(&Group::NEAR, T - 59_000);
        feed(&mut s, T, T, vec![deal(T - 59_500, Side::Up, 48, 15), deal(T - 58_999, Side::Up, 48, 15)]);
        let r = &s.rounds[&T];
        let up = |scene| r.stake(Group::Twin, scene).orders.iter().find(|o| o.side == Side::Up).unwrap().clone();
        assert_eq!(
            (up(Scene::Strict).filled(), up(Scene::Strict).late()),
            (Shares::whole(15), Shares::whole(15)),
            "确认之前被吃掉的算撤单后成交"
        );
        assert_eq!(up(Scene::Loose).filled(), Shares::ZERO);
        // 一直没确认的，到签名到期为止都可能成交
        let mut o = up(Scene::Strict);
        o.gone = 0;
        assert_eq!((o.off(Scene::Strict, T), o.off(Scene::Loose, T)), (T - 10_000, T - 60_000));
    }

    #[test]
    fn caps_count_rounds_and_worst_loss() {
        let mut s = state(&[("LAB_A_MAX_ROUNDS", "2"), ("LAB_MAX_RISK_USD", "30")]);
        let now = T - 3_600_000;
        let b = book(&[], &[]);
        for i in 0..3 {
            open(&mut s, T + i * 300_000);
        }
        for i in 0..3 {
            let start = T + i * 300_000;
            let w = s.far_wants(start, now);
            assert_eq!(w.len(), 4);
            let bad = place(&mut s, start, &w, now, &b);
            assert_eq!(bad.len(), if i < 2 { 0 } else { 4 }, "第三场超过 2 场的上限");
        }
        assert_eq!(s.exposure(Group::A, Scene::Strict, now), (2, Usd::cents(3_840)), "一场两边都挂着，最差只亏一边");
        assert!(s.far_wants(T, T - 179_000).is_empty() && s.far_wants(T + 86_400_000, now).is_empty(), "不足 180 秒、超过 24 小时都不挂");
        // 近的几组：每场最差 19.2，上限 30，第二场挂不上
        for start in [T, T + 300_000] {
            feed(&mut s, start, start - 300_000, vec![]);
            let w = s.check(start, 300, start - 300_000, None);
            let bad = place(&mut s, start, &w, start - 300_000, &b);
            assert_eq!(bad.len(), if start == T { 0 } else { 4 }, "{bad:?}");
            // 第一场只成交了涨那边，仓位一直占着上限，直到出结果
            feed(&mut s, start, start - 1_000, vec![deal(start - 100_000, Side::Up, 48, 500)]);
        }
        assert!(s.rounds[&(T + 300_000)].stake(Group::Twin, Scene::Loose).note.contains("总风险到上限"));
    }

    #[test]
    fn orders_survive_the_trip_to_disk() {
        let o = Order {
            lead: false,
            side: Side::Down,
            price: 48,
            shares: 10 * ONE,
            sent: 1,
            live: 2,
            ahead: 7 * ONE + 1,
            pulled: 3,
            gone: 4,
            fills: vec![Fill { at: 5, seen: 6, shares: ONE / 3, quote: true }, Fill { at: 7, seen: 8, shares: 1, quote: false }],
            left: 0,
        };
        let text = serde_json::to_string(&o).unwrap();
        assert!(text.contains("\"ahead\":\"7000000000000000001\"") && text.contains("\"side\":\"down\""), "{text}");
        assert_eq!(text.matches("quote").count(), 1, "只有撞上来的才写");
        assert_eq!(serde_json::from_str::<Order>(&text).unwrap(), o);
    }
}
