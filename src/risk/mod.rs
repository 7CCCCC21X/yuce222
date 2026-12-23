//! 风控闸门：什么时候撤、什么时候不挂、什么时候整个停。
//!
//! 全部判断都在 [`Judge`] 里，只读内存、不等任何东西，每张单发出前都要过一遍。
//! 止损触发后落盘，重启后接着生效；北京时间 0 点自动解除，或把线改大、改成 0 立即解除。

pub mod halt;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde_json::{json, Value};

use crate::config::LiveMode;
use crate::engine::Live;
use crate::market::CardId;
use crate::order::book::Book;
use crate::order::pair::{Pair, Phase};
use crate::util::jsonx::{i64_of, scalar, str_of};
use crate::util::num::{parse_decimal_wei, usd_short, usd_signed, Usd};
use crate::util::time::{beijing_day, day_end_ms, hm, hms};

/// 离签名到期不足这么久就不发了：Predict 不收 2 分钟以内到期的单。
pub const SEND_MIN_LEFT_MS: i64 = 121_000;
/// 股票卡暂停只管这么近的场次。
pub const CARD_HOLD_NEAR_MS: i64 = 3_600_000;

/// 一次止损触发的记录。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Trip {
    pub day: String,
    pub line: Usd,
    pub pnl: Usd,
    pub at: i64,
}

impl Trip {
    pub fn to_json(&self) -> Value {
        json!({"day": self.day, "line": self.line.to_f64_lossy(), "pnl": self.pnl.to_f64_lossy(), "at": self.at})
    }
    pub fn from_json(v: &Value) -> Option<Trip> {
        let usd = |k: &str| v.get(k).and_then(scalar).and_then(|t| parse_decimal_wei(&t)).map(Usd);
        let day = str_of(v, "day");
        (!day.is_empty()).then(|| Trip {
            day: day.into(),
            line: usd("line").unwrap_or(Usd::ZERO),
            pnl: usd("pnl").unwrap_or(Usd::ZERO),
            at: i64_of(v, "at").unwrap_or(0),
        })
    }
}

/// 手动暂停或紧急停止。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Pause {
    pub why: String,
    pub at: i64,
    pub emergency: bool,
}

impl Pause {
    pub fn to_json(&self) -> Value {
        json!({"why": self.why, "at": self.at, "emergency": self.emergency})
    }
    /// 原项目存的是 true / false。
    pub fn from_json(v: &Value) -> Option<Pause> {
        match v {
            Value::Bool(true) => Some(Pause { why: "手动暂停".into(), at: 0, emergency: false }),
            Value::Object(_) => Some(Pause {
                why: Some(str_of(v, "why")).filter(|w| !w.is_empty()).unwrap_or("手动暂停").into(),
                at: i64_of(v, "at").unwrap_or(0),
                emergency: v.get("emergency").and_then(Value::as_bool).unwrap_or(false),
            }),
            _ => None,
        }
    }
}

/// 最近一次账户快照。
#[derive(Clone, Debug, Default)]
pub struct Snap {
    /// 这份快照从什么时候开始读的；0 = 没有可用的快照。
    pub at: i64,
    pub failed: String,
    /// 正在读的那次从什么时候开始。
    pub started: i64,
    pub pages: usize,
    pub read_ms: i64,
    pub done: u32,
    /// 多久读一次。
    pub every_ms: i64,
    pub balance: Usd,
    /// 余额从什么时候开始读的。
    pub balance_at: i64,
    /// 账户上全部买单占的钱。
    pub reserved: Usd,
    pub orders: usize,
    /// 账户上不是本程序挂的单。
    pub strangers: Vec<Stranger>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stranger {
    pub id: String,
    pub hash: String,
    pub market_id: String,
    pub bid: bool,
    pub stake: Usd,
    pub v2: bool,
    /// 第一次看到的时刻。
    pub since: i64,
    /// 是本程序挂过的市场里的单（签名、市场都对得上）。
    pub ours: bool,
}

impl Snap {
    /// 快照多旧算过期。
    pub fn stale_ms(&self) -> i64 {
        30_000.max(2 * self.every_ms + self.read_ms + 10_000)
    }
}

/// 需要保存的停止状态和账户读数。
#[derive(Default)]
pub struct Gate {
    /// 进程正在停止。
    pub stopping: bool,
    pub paused: Option<Pause>,
    /// 预挂开关关掉了：撤完就停。
    pub winding: bool,
    pub loss: Option<Trip>,
    /// 账户日亏损停机。
    pub kill: Option<Trip>,
    pub cards: BTreeMap<String, Trip>,
    /// 停了的卡：在此之前开场的都不挂。
    card_until: HashMap<CardId, i64>,
    /// 涨跌停、临停：暂停的股票卡和原因。
    pub holds: BTreeMap<CardId, String>,
    /// 旧机器人可能还在挂单：先不挂新的。
    pub handover: String,
    /// 人工确认过可以不管的外来预挂单（订单号）。
    pub foreign_ok: HashSet<String>,
    /// 账户未就绪的原因；空 = 就绪。
    pub not_ready: String,
    pub snap: Snap,
    /// 最近一次读到的挂单名单，和它从什么时候开始读的（余额没读到时名单照样算数）。
    pub listed: HashSet<String>,
    pub listed_at: i64,
    /// 学到成交的时刻和花掉的钱。
    pub spent: VecDeque<(i64, Usd)>,
}

impl Gate {
    pub fn mark_cards(&mut self) {
        self.card_until = self.cards.iter().filter_map(|(k, t)| Some((CardId::of_key(k)?, day_end_ms(&t.day)))).collect();
    }

    /// 这张卡自己的止损线停了这一场：当天开场的不挂，第二天开场的照常。
    pub fn card_stopped(&self, card: CardId, start: i64) -> bool {
        self.card_until.get(&card).is_some_and(|until| start < *until)
    }
    pub fn card_stops_until(&self) -> &HashMap<CardId, i64> {
        &self.card_until
    }

    /// 股票卡因涨跌停、临停暂停了这一场。
    pub fn card_held(&self, card: CardId, start: i64, now: i64) -> Option<&str> {
        self.holds.get(&card).filter(|_| start - now <= CARD_HOLD_NEAR_MS).map(String::as_str)
    }

    pub fn note_spent(&mut self, now: i64, usd: Usd) {
        self.spent.push_back((now, usd));
        while self.spent.len() > 4096 {
            self.spent.pop_front();
        }
    }

    /// 余额减去读余额之后学到的成交。
    pub fn usable(&self) -> Usd {
        let spent: Usd = self.spent.iter().rev().take_while(|(at, _)| *at > self.snap.balance_at).map(|x| x.1).sum();
        self.snap.balance - spent
    }
}

/// 一次判断用到的全部内容。
pub struct Judge<'a> {
    pub gate: &'a Gate,
    pub book: &'a Book,
    pub live: &'a Live,
    pub now: i64,
    /// 下单接口在冷却。
    pub cooling: Option<String>,
    /// 账本写不进的原因。
    pub unwritten: Option<String>,
}

/// 止损判断后要做的事：保存什么、通知什么。
#[derive(Default, Debug, PartialEq)]
pub struct StopNews {
    pub changed: bool,
    pub said: Vec<(String, String)>,
}

fn over_line(rec: Option<&Trip>, line: Usd, pnl: Usd) -> (bool, bool) {
    // （解除, 触发）
    let lift = rec.is_some_and(|r| line.is_zero() || line > r.line && pnl > -line);
    let kept = rec.filter(|_| !lift);
    let trip = !line.is_zero() && pnl <= -line && kept.is_none_or(|r| line > r.line);
    (lift, trip)
}

impl Judge<'_> {
    fn today(&self) -> String {
        beijing_day(self.now)
    }

    // --- 整体停止：撤掉全部挂单 --------------------------------------------------------------------------

    /// 要把全部挂单撤下来的原因；None = 不用撤。
    pub fn withdrawing(&self) -> Option<String> {
        let c = &self.live.config;
        if self.gate.winding {
            return Some("预挂已关闭，撤单收尾中".into());
        }
        if let Some(p) = &self.gate.paused {
            return Some(if p.emergency { format!("紧急停止（{}）", p.why) } else { format!("已暂停（{}）", p.why) });
        }
        if !self.live.trouble.is_empty() {
            return Some(self.live.trouble.clone());
        }
        let today = self.today();
        let pnl = self.book.day_pnl(&today);
        if let Some(k) = self.gate.kill.as_ref().filter(|k| k.day == today) {
            return Some(format!(
                "账户日亏损停机：{} 已结算 {}，到了停机线 {}。要今天继续，把停机线改到大于 {} 或改成 0；不改的话北京时间 0 点自动恢复",
                hm(k.at),
                usd_signed(k.pnl),
                usd_short(k.line),
                usd_short(k.line.max(-pnl))
            ));
        }
        if !c.max_daily_loss.is_zero() && pnl <= -c.max_daily_loss {
            return Some(format!("已达到账户日亏损停机线 {}", usd_short(c.max_daily_loss)));
        }
        self.loss_stop(pnl)
    }

    /// 预挂整体止损线停着的说明。
    pub fn loss_stop(&self, pnl: Usd) -> Option<String> {
        let line = self.live.config.preopen_max_daily_loss;
        if line.is_zero() {
            return None;
        }
        let rec = self.gate.loss.as_ref().filter(|r| r.day == self.today());
        let tripped = rec.map_or(Usd::ZERO, |r| r.line);
        if pnl > -line && line > tripped {
            return None;
        }
        let how = format!("把“预挂当日止损线”改到大于 {} 或改成 0 就恢复，不改的话北京时间 0 点自动恢复", usd_short(tripped.max(-pnl)));
        Some(match rec.filter(|_| pnl > -line) {
            Some(r) => format!(
                "预挂止损：今天 {} 已结算亏到 {}，到了止损线 {}，今天不再挂（现在 {}）；{how}",
                hm(r.at),
                usd_signed(r.pnl),
                usd_short(tripped),
                usd_signed(pnl)
            ),
            None => format!("预挂止损：今日已结算 {}，到了止损线 {}，今天不再挂；{how}", usd_signed(pnl), usd_short(line)),
        })
    }

    // --- 不挂新单 ------------------------------------------------------------------------------------------

    pub fn blocked(&self) -> Option<String> {
        if self.gate.stopping {
            return Some("程序正在停止".into());
        }
        if let Some(why) = self.withdrawing() {
            return Some(why);
        }
        if !self.gate.handover.is_empty() {
            return Some(self.gate.handover.clone());
        }
        (!self.gate.not_ready.is_empty()).then(|| format!("账户未就绪：{}", self.gate.not_ready))
    }

    /// 暂时不挂新单的原因。
    pub fn hold(&self) -> Option<String> {
        if let Some(why) = self.blocked() {
            return Some(why);
        }
        if let Some(why) = &self.unwritten {
            return Some(format!("账本写不进（{why}），写得进去就继续"));
        }
        let s = &self.gate.snap;
        if s.at == 0 {
            return Some(if !s.failed.is_empty() {
                format!("账户快照上次读取失败（{}），正在重读", s.failed)
            } else {
                let since = if s.started > 0 { (self.now - s.started) / 1000 } else { 0 };
                format!("账户快照还没有读到（启动后第一次读取中：已 {since} 秒）")
            });
        }
        if let Some(why) = self.stale() {
            return Some(why);
        }
        self.cooling.clone()
    }

    fn stale(&self) -> Option<String> {
        let s = &self.gate.snap;
        (self.now - s.at > s.stale_ms())
            .then(|| format!("账户快照过期（{} 秒前读到，每 {} 秒读一次）", (self.now - s.at) / 1000, (s.every_ms + 500) / 1000))
    }

    /// 下一场的钱够不够：总资金上限、余额、单笔上限。
    pub fn budget_problem(&self, side: Usd) -> Option<String> {
        let (pair, limit) = (side + side, self.live.config.preopen.max_open);
        if !limit.is_zero() && self.book.reserved() + pair > limit {
            return Some(format!(
                "预挂资金上限不足：已预留 ${}，再挂一场双边要 {}，上限 {}",
                self.book.reserved(),
                usd_short(pair),
                usd_short(limit)
            ));
        }
        let usable = self.gate.usable();
        if usable < pair {
            return Some(format!("可用 USDT ${usable} 不够一场双边（{}）", usd_short(pair)));
        }
        if side > self.live.config.max_order {
            return Some(format!("每边 {} 超过单笔上限 {}", usd_short(side), usd_short(self.live.config.max_order)));
        }
        None
    }

    /// 同一场的挂单合计会不会超过余额（Predict 会把超过的作废）。`more`：准备再挂的钱。
    pub fn room_problem(&self, window: &str, market_id: &str, more: Usd) -> Option<String> {
        if !self.live.config.preopen.balance_cap || self.gate.snap.at == 0 || self.gate.snap.balance <= Usd::ZERO {
            return None;
        }
        let (bids, usable) = (self.book.market_bids(window, market_id, true), self.gate.usable());
        (bids + more > usable).then(|| format!("这一场挂单合计会到 {}，超过余额 {}", usd_short(bids + more), usd_short(usable)))
    }

    /// 单张卡止损停着的说明。
    pub fn card_stop_text(&self, card: CardId) -> String {
        let line = self.gate.cards.get(card.get().key).map_or(Usd::ZERO, |t| t.line);
        format!("{} 今天亏到了这张卡的止损线 {}，今天不再挂这张卡", card.get().label, usd_short(line))
    }

    /// 发出前的最后一道闸：记录已在账本里、钱已预留，签好名、马上写进套接字。
    pub fn before_send(&self, p: &Pair, epoch: u64) -> Option<String> {
        if let Some(why) = self.blocked().or_else(|| self.cooling.clone()) {
            return Some(why);
        }
        if epoch != self.live.epoch {
            return Some("设置刚改过，按新设置重新挂".into());
        }
        if p.phase != Phase::Active || self.now >= p.cancel_ms {
            return Some("这一场已进入撤单阶段，不再发送".into());
        }
        let Some(card) = p.card else { return Some("不认识的市场卡".into()) };
        let c = &self.live.config;
        if p.start_ms - self.now < c.preopen.timing(card, None).entry_cutoff() * 1000 {
            return Some("已过新挂的截止时间，不再发送".into());
        }
        if let Some(why) = self.gate.card_held(card, p.start_ms, self.now) {
            return Some(why.into());
        }
        if self.gate.card_stopped(card, p.start_ms) {
            return Some(self.card_stop_text(card));
        }
        if p.expires_ms() - self.now < SEND_MIN_LEFT_MS {
            return Some("距签名到期不足 2 分钟（Predict 不收），不再发送".into());
        }
        if self.gate.snap.at == 0 {
            return Some("账户快照读取失败，不再发送".into());
        }
        if let Some(why) = self.stale() {
            return Some(why);
        }
        if !c.preopen.max_open.is_zero() && self.book.reserved() > c.preopen.max_open {
            return Some(format!("预留 ${} 超过资金上限 {}，不再发送", self.book.reserved(), usd_short(c.preopen.max_open)));
        }
        let (side, usable) = (p.side_usd(), self.gate.usable());
        if usable < side + side {
            return Some(format!("可用 USDT ${usable} 不够一场双边（{}），不再发送", usd_short(side + side)));
        }
        if side > c.max_order {
            return Some(format!("每边 {} 超过单笔上限 {}，不再发送", usd_short(side), usd_short(c.max_order)));
        }
        self.room_problem(&p.window, &p.market_id, Usd::ZERO).map(|w| w + "，不再发送")
    }
}

impl Gate {
    /// 账户日亏损停机：触发后当天有效，重启也不解除。亏损还在线下时只能改线或等到第二天；赢回线上之后可以人工恢复。
    pub fn check_kill(&mut self, book: &Book, live: &Live, now: i64) -> StopNews {
        let (mut news, today, line) = (StopNews::default(), beijing_day(now), live.config.max_daily_loss);
        if self.kill.as_ref().is_some_and(|k| k.day != today) {
            self.kill = None;
            news.changed = true;
        }
        let pnl = book.day_pnl(&today);
        let rec = self.kill.as_ref().filter(|k| k.day == today);
        let (lift, trip) = over_line(rec, line, pnl);
        if lift {
            self.kill = None;
            news.changed = true;
            news.said.push((
                format!("kill:lift:{now}"),
                format!("▶️ 账户日亏损停机已解除：停机线现在是 {}，今天已结算 {}", usd_short(line), usd_signed(pnl)),
            ));
        }
        if trip {
            self.kill = Some(Trip { day: today, line, pnl, at: now });
            news.changed = true;
            news.said.push((
                format!("kill:stop:{now}"),
                format!(
                    "🛑 账户日亏损停机：今天已结算 {}，到了停机线 {}。全部挂单撤掉，今天不再挂；已成交的等结果照常结算。\
                     北京时间 0 点自动恢复，或把停机线改到大于 {} 后恢复。",
                    usd_signed(pnl),
                    usd_short(line),
                    usd_short(-pnl)
                ),
            ));
        }
        news
    }

    /// 预挂整体止损线。
    pub fn check_loss(&mut self, book: &Book, live: &Live, now: i64) -> StopNews {
        let (mut news, today, line) = (StopNews::default(), beijing_day(now), live.config.preopen_max_daily_loss);
        let pnl = book.day_pnl(&today);
        let rec = self.loss.as_ref().filter(|r| r.day == today);
        let (lift, trip) = over_line(rec, line, pnl);
        if lift {
            self.loss = None;
            news.changed = true;
            let now_line = if line.is_zero() { "改成了 0（不设）".to_string() } else { format!("改成了 {}", usd_short(line)) };
            news.said.push((
                format!("preopen:loss:lift:{now}"),
                format!("▶️ 预挂止损已解除：止损线{now_line}，今天已结算 {}；恢复挂单，还没到新挂截止时间的场次会重新挂", usd_signed(pnl)),
            ));
        }
        if trip {
            self.loss = Some(Trip { day: today, line, pnl, at: now });
            news.changed = true;
            news.said.push((
                format!("preopen:loss:stop:{now}"),
                format!(
                    "🛑 预挂止损：今日已结算 {}，到了止损线 {}。预挂的挂单全部撤掉、今天不再挂（已成交的等结果照常结算）。\
                     想今天恢复：把“预挂当日止损线”改到大于 {} 或改成 0；不改的话北京时间 0 点自动恢复。",
                    usd_signed(pnl),
                    usd_short(line),
                    usd_short(-pnl)
                ),
            ));
        }
        news
    }

    /// 每张卡自己的止损线：只停这张卡今天开场的场次。
    pub fn check_cards(&mut self, book: &Book, live: &Live, now: i64) -> StopNews {
        let (mut news, today) = (StopNews::default(), beijing_day(now));
        let before = self.cards.len();
        self.cards.retain(|_, t| t.day == today);
        news.changed = self.cards.len() != before;
        let pnl: BTreeMap<String, Usd> = book.day_pnl_by_card(&today).into_iter().collect();
        let keys: std::collections::BTreeSet<String> = pnl.keys().chain(self.cards.keys()).cloned().collect();
        for key in keys {
            let Some(card) = CardId::of_key(&key) else { continue };
            let (line, pnl, name) = (live.config.card_line(card), pnl.get(&key).copied().unwrap_or(Usd::ZERO), card.get().label);
            let (lift, trip) = over_line(self.cards.get(&key), line, pnl);
            if lift {
                self.cards.remove(&key);
                news.changed = true;
                let now_line = if line.is_zero() { "不设".to_string() } else { usd_short(line) };
                news.said.push((
                    format!("preopen:card:lift:{key}:{now}"),
                    format!("▶️ {name} 的止损已解除：这张卡的止损线现在是 {now_line}，今天已结算 {}；恢复挂这张卡", usd_signed(pnl)),
                ));
            }
            if trip {
                self.cards.insert(key.clone(), Trip { day: today.clone(), line, pnl, at: now });
                news.changed = true;
                news.said.push((
                    format!("preopen:card:stop:{key}:{now}"),
                    format!(
                        "🛑 {name} 今天已结算 {}，到了这张卡的止损线 {}。只停这张卡：它今天开场的挂单撤掉、今天不再挂，明天开场的留着；别的卡照常。\
                         想今天恢复：把它的止损线改到大于 {} 或选“不停这张卡”；不改的话北京时间 0 点自动恢复。",
                        usd_signed(pnl),
                        usd_short(line),
                        usd_short(-pnl)
                    ),
                ));
            }
        }
        if news.changed {
            self.mark_cards();
        }
        news
    }

    pub fn cards_json(&self) -> Value {
        Value::Object(self.cards.iter().map(|(k, t)| (k.clone(), t.to_json())).collect())
    }
}

/// 还差什么才能挂单（不含当天止损、快照这些会自己变的）；空 = 可以。
pub fn trading_trouble(c: &crate::config::Config, maker: &str) -> String {
    if !c.safe.is_empty() {
        return "安全模式：有变量填错，不下单".into();
    }
    if c.dry_run {
        // 模拟运行时不看实盘开关，只看有没有人为暂停
        return if c.live_mode == LiveMode::Pause { "已暂停（LIVE=pause）".into() } else { String::new() };
    }
    c.live_problem(maker)
}

/// 停止时刻的说法。
pub fn at_words(ms: i64) -> String {
    hms(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Env};
    use crate::order::pair::tests::sample;
    use crate::order::pair::{LegState, Outcome, Side};

    const T: i64 = 1_798_048_800_000; // 2026-12-23 21:20 北京时间
    const W: &str = "btc-updown-5m-1798048800";

    fn live(extra: &[(&str, &str)]) -> Live {
        let mut e: Env = [("PREOPEN_15M", "on"), ("PREOPEN_MARKETS", "all"), ("PREOPEN_MAX_OPEN_USD", "100"), ("LIVE_MAX_ORDER_USD", "50")]
            .iter()
            .chain(extra)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        e.entry("DRY_RUN".into()).or_insert("true".into());
        Live::new(Config::from_env(&e).unwrap(), 1, "0xabc")
    }

    fn gate(now: i64) -> Gate {
        let mut g = Gate::default();
        (g.snap.at, g.snap.balance, g.snap.balance_at, g.snap.every_ms) = (now - 1000, Usd::whole(500), now - 1000, 5000);
        g
    }

    fn lost(day: &str, usd: Usd, n: i64) -> Pair {
        let mut p = sample(&format!("btc-updown-5m-{}", 1_798_000_000 + n * 300), T);
        p.phase = Phase::Closed;
        (p.accounted, p.accounted_day, p.pnl, p.result) = (true, day.into(), usd, Some(Outcome::Up));
        p
    }

    fn judge<'a>(gate: &'a Gate, book: &'a Book, live: &'a Live, now: i64) -> Judge<'a> {
        Judge { gate, book, live, now, cooling: None, unwritten: None }
    }

    #[test]
    fn a_pair_passes_only_when_every_gate_is_open() {
        let now = T - 3_600_000;
        let l = live(&[]);
        let mut b = Book::default();
        let id = b.insert(sample(W, T)).unwrap();
        let p = b.get(id).unwrap().clone();
        let ok = |g: &Gate, b: &Book, l: &Live, now| judge(g, b, l, now).before_send(&p, 1);
        assert_eq!(ok(&gate(now), &b, &l, now), None);
        type Break = (&'static str, Box<dyn Fn(&mut Gate)>);
        let breaks: Vec<Break> = vec![
            ("停止", Box::new(|g| g.stopping = true)),
            ("收尾", Box::new(|g| g.winding = true)),
            ("暂停", Box::new(|g| g.paused = Some(Pause { why: "手动".into(), at: 0, emergency: false }))),
            ("旧机器人", Box::new(|g| g.handover = "旧机器人还有挂单".into())),
            ("未就绪", Box::new(|g| g.not_ready = "没登录".into())),
            ("快照", Box::new(|g| g.snap.at = 0)),
            ("过期", Box::new(move |g| g.snap.at = now - 60_000)),
            ("可用", Box::new(|g| g.snap.balance = Usd::cents(979))),
            ("可用", Box::new(move |g| g.note_spent(now, Usd::cents(49_100)))),
            ("临停", Box::new(|g| drop(g.holds.insert(CardId::of_key("BTC-5M").unwrap(), "临停".into())))),
        ];
        for (word, f) in &breaks {
            let mut g = gate(now);
            f(&mut g);
            let why = ok(&g, &b, &l, now).unwrap_or_default();
            assert!(why.contains(word), "{word}：{why}");
        }
        // 时间到了
        let g = gate(p.cancel_ms);
        assert!(ok(&g, &b, &l, p.cancel_ms).unwrap().contains("撤单阶段"));
        let late = T - 170_000;
        assert!(ok(&gate(late), &b, &l, late).unwrap().contains("截止"));
        // 设置变过
        assert!(judge(&gate(now), &b, &l, now).before_send(&p, 0).unwrap().contains("设置"));
        // 单笔上限、资金上限
        assert!(ok(&gate(now), &b, &live(&[("LIVE_MAX_ORDER_USD", "4")]), now).unwrap().contains("单笔"));
        let tight = live(&[("PREOPEN_MAX_OPEN_USD", "9.79")]);
        assert!(ok(&gate(now), &b, &tight, now).unwrap().contains("资金上限"));
        assert!(judge(&gate(now), &Book::default(), &tight, now).budget_problem(Usd::cents(490)).unwrap().contains("资金上限"));
    }

    #[test]
    fn one_window_never_bids_past_the_balance() {
        let now = T - 3_600_000;
        let l = live(&[]);
        let mut b = Book::default();
        for n in 0..3 {
            b.insert(sample(&if n == 0 { W.to_string() } else { format!("{W}#{n}") }, T)).unwrap();
        }
        let mut g = gate(now);
        g.snap.balance = Usd::cents(3_920); // 正好 4 档
        assert_eq!(judge(&g, &b, &l, now).room_problem(W, "501", Usd::cents(980)), None);
        assert!(judge(&g, &b, &l, now).room_problem(W, "501", Usd::cents(981)).is_some());
        assert!(judge(&g, &b, &live(&[("PREOPEN_BALANCE_CAP", "off")]), now).room_problem(W, "501", Usd::whole(99)).is_none());
        // 成交的部分不再算挂单
        let id = b.find(W).unwrap();
        b.touch(id, |p| p.apply_fill(Side::Up, 10, 10, now).unwrap());
        assert_eq!(b.market_bids(W, "501", true), Usd::cents(2450));
        b.touch(id, |p| p.legs_mut().for_each(|(_, l)| l.state = LegState::Final));
        assert_eq!(b.market_bids(W, "501", true), Usd::cents(1960));
    }

    #[test]
    fn the_loss_line_holds_all_day_and_lifts_when_raised() {
        let now = T - 3_600_000;
        let today = beijing_day(now);
        let l = live(&[("PREOPEN_MAX_DAILY_LOSS_USD", "50")]);
        let mut b = Book::default();
        b.insert(lost(&today, Usd::whole(-49), 1)).unwrap();
        let mut g = gate(now);
        assert_eq!(g.check_loss(&b, &l, now), StopNews::default());
        b.insert(lost(&today, Usd::whole(-1), 2)).unwrap();
        // 还没记下触发，判断就已经停了
        assert!(judge(&g, &b, &l, now).withdrawing().unwrap().contains("预挂止损"));
        let news = g.check_loss(&b, &l, now);
        assert!(news.changed && news.said[0].1.contains("🛑"));
        // 后来赢回来也不恢复
        b.insert(lost(&today, Usd::whole(30), 3)).unwrap();
        assert!(judge(&g, &b, &l, now).withdrawing().unwrap().contains("现在 −$20.00"));
        assert_eq!(g.check_loss(&b, &l, now), StopNews::default());
        // 重启后读回来仍然停着
        let back = Trip::from_json(&g.loss.clone().unwrap().to_json()).unwrap();
        assert_eq!(Some(back), g.loss);
        // 改小不恢复，改大恢复，改成 0 恢复
        for (line, stops) in [("40", true), ("50", true), ("60", false), ("0", false)] {
            let l = live(&[("PREOPEN_MAX_DAILY_LOSS_USD", line)]);
            assert_eq!(judge(&g, &b, &l, now).withdrawing().is_some(), stops, "{line}");
        }
        assert!(g.check_loss(&b, &live(&[("PREOPEN_MAX_DAILY_LOSS_USD", "60")]), now).said[0].1.contains("解除"));
        // 跨过北京时间 0 点自动恢复
        let mut g2 = gate(now);
        g2.loss = Some(Trip { day: today, line: Usd::whole(50), pnl: Usd::whole(-50), at: now });
        let tomorrow = day_end_ms(&beijing_day(now)) + 1;
        assert_eq!(judge(&g2, &b, &l, tomorrow).withdrawing(), None);
    }

    #[test]
    fn a_card_line_stops_only_that_card_and_only_today() {
        let now = T - 3_600_000;
        let today = beijing_day(now);
        let l = live(&[("PREOPEN_CARD_MAX_DAILY_LOSS_USD", "20"), ("PREOPEN_ETH5_MAX_DAILY_LOSS_USD", "off")]);
        let mut b = Book::default();
        b.insert(lost(&today, Usd::whole(-20), 1)).unwrap();
        let mut eth = lost(&today, Usd::whole(-90), 2);
        eth.key = "ETH-5M".into();
        eth.card = CardId::of_key("ETH-5M");
        eth.slug = "eth-updown-5m-1798000600".into();
        b.insert(eth).unwrap();
        let mut g = gate(now);
        let news = g.check_cards(&b, &l, now);
        assert_eq!((news.said.len(), g.cards.len()), (1, 1), "ETH 选了不停");
        let btc = CardId::of_key("BTC-5M").unwrap();
        let end = day_end_ms(&today);
        assert!(g.card_stopped(btc, now) && g.card_stopped(btc, end - 1) && !g.card_stopped(btc, end));
        assert!(!g.card_stopped(CardId::of_key("BTC-15M").unwrap(), now));
        assert!(judge(&g, &b, &l, now).withdrawing().is_none());
        // 第二天丢掉昨天的触发
        assert!(g.check_cards(&b, &l, end + 1).changed && g.cards.is_empty());
    }

    #[test]
    fn the_account_line_is_the_last_resort() {
        let now = T - 3_600_000;
        let l = live(&[("LIVE_MAX_DAILY_LOSS_USD", "200")]);
        let mut b = Book::default();
        b.insert(lost(&beijing_day(now), Usd::whole(-200), 1)).unwrap();
        let mut g = gate(now);
        assert!(judge(&g, &b, &l, now).withdrawing().unwrap().contains("停机线"));
        assert!(g.check_kill(&b, &l, now).changed);
        b.insert(lost(&beijing_day(now), Usd::whole(150), 2)).unwrap();
        assert!(judge(&g, &b, &l, now).withdrawing().unwrap().contains("停机"), "赢回来也要等人工恢复或第二天");
        assert!(!g.check_kill(&b, &l, now).changed);
        let tomorrow = day_end_ms(&beijing_day(now)) + 1;
        assert!(g.check_kill(&b, &l, tomorrow).changed && g.kill.is_none(), "昨天的触发不留到今天");
        assert!(judge(&g, &b, &l, tomorrow).withdrawing().is_none());
    }

    #[test]
    fn pause_reads_both_formats() {
        assert!(Pause::from_json(&json!(true)).is_some() && Pause::from_json(&json!(false)).is_none());
        let p = Pause { why: "紧急停止".into(), at: 5, emergency: true };
        assert_eq!(Pause::from_json(&p.to_json()), Some(p));
    }
}
