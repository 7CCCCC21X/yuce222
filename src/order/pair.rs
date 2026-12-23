//! 一条记录 = 一场的一档：涨、跌两张单和它们的状态。
//!
//! 存盘格式和原项目的 `pairs` 表完全相同（字段同名、同义），所以账本文件可以直接拷过来用，也能拷回去。
//! 另外多写 `filled_wei` / `pnl_wei` 两个精确整数；原项目看不懂也不受影响。

use std::fmt;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::market::cards::CardId;
use crate::market::listing::Resolution;
use crate::network::api::OrderRow;
use crate::order::refusal::deferred_refusal;
use crate::util::jsonx::{bool_of, i64_of, push_str, scalar, str_of, truthy};
use crate::util::num::{parse_decimal_wei, Cents, Shares, Usd, CENT_WEI};
use crate::util::text::brief;

pub const MINUTE_MS: i64 = 60_000;
/// 开场后这么久 Predict 还查不到的单，视为从未下成（签名早已过期）。
pub const GIVE_UP_MS: i64 = 15 * MINUTE_MS;
/// 单子离开盘口后，至少隔这么久再读一次，才算它的最终成交数。
pub const LATE_FILL_MS: i64 = 60_000;
/// 最后关头（过了撤单时间、还没到签名到期）每这么久催一次撤单。
pub const SPRINT_MS: i64 = 2_000;
pub const RETRY_MS: i64 = 15_000;
pub const RETRY_MAX_MS: i64 = 120_000;
const FILLS_SEEN_MAX: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Side {
    Up,
    Down,
}

impl Side {
    pub const BOTH: [Side; 2] = [Side::Up, Side::Down];
    pub const fn key(self) -> &'static str {
        match self {
            Side::Up => "up",
            Side::Down => "down",
        }
    }
    pub const fn word(self) -> &'static str {
        match self {
            Side::Up => "涨",
            Side::Down => "跌",
        }
    }
    pub const fn other(self) -> Side {
        match self {
            Side::Up => Side::Down,
            Side::Down => Side::Up,
        }
    }
}

/// 一张单的状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum LegState {
    /// 已签名、已落盘，还没发。
    Prepared,
    /// 正在发送。
    Placing,
    /// Predict 确认收下。
    Open,
    /// 结果未知：只按哈希去查，绝不重发。
    Unknown,
    /// 明确被拒。
    Rejected,
    /// 确定没有发出去。
    NotSent,
    /// 签名过期后仍查不到：从未下成。
    NotFound,
    /// 已离开盘口，最终成交数还没读定。
    Removed,
    /// 最终记录已读定。
    Final,
}

impl LegState {
    pub const fn key(self) -> &'static str {
        match self {
            LegState::Prepared => "prepared",
            LegState::Placing => "placing",
            LegState::Open => "open",
            LegState::Unknown => "unknown",
            LegState::Rejected => "rejected",
            LegState::NotSent => "not_sent",
            LegState::NotFound => "not_found",
            LegState::Removed => "removed",
            LegState::Final => "final",
        }
    }
    pub const fn word(self) -> &'static str {
        match self {
            LegState::Prepared => "待发送",
            LegState::Placing => "发送中",
            LegState::Open => "挂着",
            LegState::Unknown => "结果未知",
            LegState::Rejected => "被拒",
            LegState::NotSent => "没发出",
            LegState::NotFound => "没下成",
            LegState::Removed => "已撤待核对",
            LegState::Final => "已了结",
        }
    }
    fn parse(s: &str) -> Option<LegState> {
        use LegState::*;
        [Prepared, Placing, Open, Unknown, Rejected, NotSent, NotFound, Removed, Final].into_iter().find(|x| x.key() == s)
    }
    /// 没有什么可撤的了。
    pub const fn terminal(self) -> bool {
        matches!(self, LegState::Removed | LegState::NotSent | LegState::Rejected | LegState::NotFound | LegState::Final)
    }
    /// 从来没占过钱。
    pub const fn never_placed(self) -> bool {
        matches!(self, LegState::NotSent | LegState::Rejected | LegState::NotFound)
    }
    /// 可能在盘口上。
    pub const fn may_rest(self) -> bool {
        matches!(self, LegState::Open | LegState::Placing | LegState::Unknown | LegState::Prepared)
    }
    /// 已发出、可能在盘口上。
    pub const fn out(self) -> bool {
        matches!(self, LegState::Open | LegState::Placing | LegState::Unknown)
    }
    /// 它的钱已经有定论。
    pub const fn verified(self) -> bool {
        self.never_placed() || matches!(self, LegState::Final)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Phase {
    Active,
    Closing,
    Closed,
}

impl Phase {
    pub const fn key(self) -> &'static str {
        match self {
            Phase::Active => "active",
            Phase::Closing => "closing",
            Phase::Closed => "closed",
        }
    }
}

/// 官方结果：涨那边每份赔多少。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Outcome {
    Up,
    Down,
    Split,
}

impl Outcome {
    pub const fn key(self) -> &'static str {
        match self {
            Outcome::Up => "up",
            Outcome::Down => "down",
            Outcome::Split => "split",
        }
    }
    pub const fn word(self) -> &'static str {
        match self {
            Outcome::Up => "涨",
            Outcome::Down => "跌",
            Outcome::Split => "平（各一半）",
        }
    }
    pub fn parse(s: &str) -> Option<Outcome> {
        [Outcome::Up, Outcome::Down, Outcome::Split].into_iter().find(|x| x.key() == s)
    }
    /// 某一边每份的赔付（分）。
    pub const fn pays(self, side: Side) -> i64 {
        match (self, side) {
            (Outcome::Split, _) => 50,
            (Outcome::Up, Side::Up) | (Outcome::Down, Side::Down) => 100,
            _ => 0,
        }
    }
    /// 由赢的 indexSet 和两边的编号推出结果；对不上时返回 None。
    pub fn of(r: Resolution, up: i64, down: i64) -> Option<Outcome> {
        match r {
            Resolution::Split => Some(Outcome::Split),
            Resolution::Won(set) if set == up && set != down => Some(Outcome::Up),
            Resolution::Won(set) if set == down && set != up => Some(Outcome::Down),
            Resolution::Won(_) => None,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Leg {
    /// 本地算出的订单哈希。
    pub hash: Arc<str>,
    pub id: String,
    /// Predict 应答里的哈希，一般和 `hash` 相同。
    pub api_hash: String,
    pub state: LegState,
    pub filled: Shares,
    pub index_set: i64,
    pub token: Arc<str>,
    /// 请求正文（不含签名），JSON 文本。
    pub body: Arc<str>,
    pub fee_bps: Option<u32>,
    pub error: String,
    pub limited: bool,
    /// 挂上后被 Predict 作废。
    pub refused: bool,
    pub refused_why: String,
    /// 作废当时这一场的挂单合计和余额。
    pub refused_ctx: Option<Value>,
    pub fill_ms: i64,
    /// 每次看到成交增加的时刻和累计数。
    pub fills_seen: Vec<(i64, Shares)>,
    pub gone_ms: i64,
    pub note: String,
    pub extra: Map<String, Value>,
}

impl Leg {
    pub fn new(hash: String, token: Arc<str>, index_set: i64, body: String, fee_bps: Option<u32>) -> Leg {
        Leg {
            hash: hash.into(),
            id: String::new(),
            api_hash: String::new(),
            state: LegState::Prepared,
            filled: Shares::ZERO,
            index_set,
            token,
            body: body.into(),
            fee_bps,
            error: String::new(),
            limited: false,
            refused: false,
            refused_why: String::new(),
            refused_ctx: None,
            fill_ms: 0,
            fills_seen: vec![],
            gone_ms: 0,
            note: String::new(),
            extra: Map::new(),
        }
    }

    /// 查询用的哈希：Predict 给过就用它的。
    pub fn ask_hash(&self) -> &str {
        if self.api_hash.is_empty() {
            &self.hash
        } else {
            &self.api_hash
        }
    }

    /// 还能按编号撤。
    pub fn removable(&self) -> bool {
        !self.id.is_empty() && !self.state.terminal()
    }

    /// 没有订单号、但可能挂着：只能按哈希查。
    pub fn nameless(&self) -> bool {
        self.id.is_empty() && matches!(self.state, LegState::Unknown | LegState::Placing)
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SettleWait {
    pub since: i64,
    pub at: i64,
    pub status: String,
    pub result: String,
}

/// 结算之后才读到的成交：按学到的那一天计入盈亏。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Late {
    pub day: String,
    pub pnl: Usd,
    pub at: i64,
}

/// 读到一次成交之后发生了什么。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FillNews {
    /// 新增份数。
    pub more: Shares,
    /// 新增成交花掉的钱。
    pub cost: Usd,
    /// 已按没成交结清，又读到成交：重新等结算。
    pub reopened: bool,
    /// 已结算的盈亏因此变动多少。
    pub change: Usd,
    /// 说撤掉了、其实还挂着。
    pub still_open: bool,
    /// 没去撤它，它自己没成交就结束了：另一边不能单独留着。
    pub ended_empty: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Pair {
    /// 记录的键：链接、`链接#档`，被取代的带 `@次数`。
    pub slug: Arc<str>,
    pub window: Arc<str>,
    /// 卡的代号。
    pub key: String,
    pub card: Option<CardId>,
    pub market_id: Arc<str>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub cancel_ms: i64,
    /// 签名到期（秒）。
    pub expires: i64,
    pub day: String,
    pub name: String,
    /// 第几档，0 = 第一档。
    pub level: u32,
    pub attempt: u32,
    pub price: Cents,
    pub shares: Shares,
    pub phase: Phase,
    pub up: Option<Leg>,
    pub down: Option<Leg>,
    pub created_ms: i64,
    pub tries: u32,
    pub retry_ms: i64,
    pub open_seen_ms: i64,
    pub seen_ms: i64,
    pub placed_ms: i64,
    pub miss_ms: i64,
    pub listed_ms: i64,
    pub fresh: bool,
    pub v2: bool,
    pub cap_off: bool,
    /// 不是这一场自己的问题引起的撤单：不计入次数上限。
    pub free: bool,
    pub reason: String,
    pub cancel_sent_ms: i64,
    pub cancel_done_ms: i64,
    pub accounted: bool,
    pub accounted_day: String,
    pub pnl: Usd,
    pub result: Option<Outcome>,
    pub settle_checked: i64,
    pub settle_wait: Option<SettleWait>,
    pub late: Vec<Late>,
    pub refused_ms: i64,
    pub bids_over: Option<bool>,
    pub queue: Option<Value>,
    pub queue_open: Option<Value>,
    pub bulk_refused: u32,
    pub meta_ms: i64,
    pub checked_ms: i64,
    pub extra: Map<String, Value>,
}

/// 记录键去掉 `@次数`。
pub fn record_key(slug: &str) -> &str {
    slug.split('@').next().unwrap_or(slug)
}

/// 记录键对应的场次链接。
pub fn window_of(slug: &str) -> &str {
    record_key(slug).split('#').next().unwrap_or(slug)
}

/// 某一档的记录键。
pub fn level_key(window: &str, level: u32) -> String {
    if level == 0 {
        window.to_string()
    } else {
        format!("{window}#{level}")
    }
}

impl Pair {
    pub fn legs(&self) -> impl Iterator<Item = (Side, &Leg)> {
        [(Side::Up, self.up.as_ref()), (Side::Down, self.down.as_ref())].into_iter().filter_map(|(s, l)| l.map(|l| (s, l)))
    }
    pub fn legs_mut(&mut self) -> impl Iterator<Item = (Side, &mut Leg)> {
        [(Side::Up, self.up.as_mut()), (Side::Down, self.down.as_mut())].into_iter().filter_map(|(s, l)| l.map(|l| (s, l)))
    }
    pub fn leg(&self, side: Side) -> Option<&Leg> {
        match side {
            Side::Up => self.up.as_ref(),
            Side::Down => self.down.as_ref(),
        }
    }
    pub fn leg_mut(&mut self, side: Side) -> Option<&mut Leg> {
        match side {
            Side::Up => self.up.as_mut(),
            Side::Down => self.down.as_mut(),
        }
    }

    pub fn record_key(&self) -> &str {
        record_key(&self.slug)
    }

    /// 一边占用的钱。
    pub fn side_usd(&self) -> Usd {
        self.price.cost(self.shares)
    }

    /// 还预留着的钱：每张可能存在的单按全额算，直到这条记录结清。
    pub fn reserved(&self) -> Usd {
        if self.accounted {
            return Usd::ZERO;
        }
        let n = self.legs().filter(|(_, l)| !l.state.never_placed()).count();
        Usd(self.side_usd().0 * n as i128)
    }

    pub fn filled_any(&self) -> bool {
        self.legs().any(|(_, l)| !l.filled.is_zero())
    }

    /// 场次结束、可以读结果的时刻；老记录没写结束时间的按 15 分钟算。
    pub fn settle_from(&self) -> i64 {
        if self.end_ms > 0 {
            self.end_ms
        } else {
            self.start_ms + 15 * MINUTE_MS
        }
    }

    pub fn expires_ms(&self) -> i64 {
        self.expires * 1000
    }

    /// 可能挂在盘口上的最晚时刻。
    pub fn rest_until(&self) -> i64 {
        if self.expires > 0 {
            self.expires_ms()
        } else {
            self.start_ms
        }
    }

    /// 现在可能挂着几张。
    pub fn resting(&self, now: i64) -> usize {
        if self.accounted || now >= self.rest_until() {
            return 0;
        }
        self.legs().filter(|(_, l)| l.state.may_rest()).count()
    }

    pub fn removable_ids(&self) -> impl Iterator<Item = &str> {
        self.legs().filter(|(_, l)| l.removable()).map(|(_, l)| l.id.as_str())
    }

    /// 最后关头：过了撤单时间、签名还没到期，可能还有单挂着。
    pub fn in_sprint(&self, now: i64) -> bool {
        now >= self.cancel_ms && now < self.expires_ms() && self.legs().any(|(_, l)| l.state.out())
    }

    pub fn gave_up(&self, now: i64) -> bool {
        now >= self.start_ms + GIVE_UP_MS
    }

    /// 从什么时候起，再读一次记录就能当作最终成交数；0 = 随时。
    pub fn final_read_ms(&self, leg: &Leg, now: i64) -> i64 {
        if leg.gone_ms > 0 && !self.gave_up(now) {
            leg.gone_ms + LATE_FILL_MS
        } else {
            0
        }
    }

    /// 只剩最终成交数没读时，什么时候去读；还有别的事要做时返回 0。
    pub fn finals_wait(&self, now: i64) -> i64 {
        if self.legs().any(|(_, l)| !l.state.terminal()) {
            return 0;
        }
        self.legs().filter(|(_, l)| l.state == LegState::Removed).map(|(_, l)| self.final_read_ms(l, now)).max().unwrap_or(0)
    }

    /// 只剩最终成交数没读，而且可以读了。
    pub fn finals_only(&self, now: i64) -> bool {
        self.phase != Phase::Active
            && !self.accounted
            && !self.gave_up(now)
            && self.legs().all(|(_, l)| l.state.terminal())
            && self.legs().any(|(_, l)| l.state == LegState::Removed)
            && self.legs().filter(|(_, l)| l.state == LegState::Removed).all(|(_, l)| now >= self.final_read_ms(l, now))
    }

    /// 下次再试的时间：最后关头每 2 秒，此前不晚于撤单时间。
    pub fn try_by(&self, retry: i64, now: i64) -> i64 {
        if self.in_sprint(now) {
            return retry.min(now + SPRINT_MS);
        }
        if now < self.cancel_ms && self.legs().any(|(_, l)| l.state.out()) {
            return retry.min(self.cancel_ms);
        }
        retry
    }

    /// 撤单或核对过一轮之后记账：排下一次、该关闭的关闭、两边都有定论且没成交的结清。
    /// `count`：这一轮算一次尝试（15 秒起翻倍到 2 分钟）。返回是否刚刚结清。
    pub fn bookkeep(&mut self, now: i64, today: &str, count: bool) -> bool {
        if self.in_sprint(now) {
            self.retry_ms = now + SPRINT_MS;
        } else {
            self.tries = if count { self.tries + 1 } else { self.tries.max(1) };
            let pause = (RETRY_MS << (self.tries - 1).min(10)).min(RETRY_MAX_MS);
            self.retry_ms = self.try_by(now + pause, now);
        }
        if self.phase != Phase::Closed && self.legs().all(|(_, l)| l.state.terminal()) {
            self.phase = Phase::Closed;
        }
        self.retry_ms = self.retry_ms.max(self.finals_wait(now));
        if !self.accounted && self.legs().all(|(_, l)| l.state.verified()) && !self.filled_any() {
            self.accounted = true;
            self.accounted_day = today.to_string();
            self.pnl = Usd::ZERO;
            self.settle_wait = None;
            return true;
        }
        false
    }

    /// Predict 确认离开盘口。
    pub fn off_book(leg: &mut Leg, now: i64) {
        leg.state = LegState::Removed;
        leg.gone_ms = now;
    }

    /// 刚读到的记录说这张单结束了：够晚（或全部成交）就定为最终，否则一分钟后再读一次。
    pub fn ended(&mut self, side: Side, now: i64) {
        let whole = self.shares;
        let late = {
            let Some(leg) = self.leg_mut(side) else { return };
            if leg.state == LegState::Final {
                return;
            }
            if leg.gone_ms == 0 {
                leg.gone_ms = now;
            }
            leg.clone()
        };
        let done = late.filled >= whole || now >= self.final_read_ms(&late, now);
        if let Some(leg) = self.leg_mut(side) {
            leg.state = if done { LegState::Final } else { LegState::Removed };
        }
    }

    /// 写入读到的成交；成交只增不减。返回新增的份数。
    pub fn apply_fill(&mut self, side: Side, amount: u128, filled: u128, now: i64) -> Result<Shares, &'static str> {
        if amount == 0 || filled > amount {
            return Err("成交回报数量无效，保留风险额度");
        }
        let whole = self.shares;
        let Some(leg) = self.leg_mut(side) else { return Ok(Shares::ZERO) };
        // 按签名份数的比例折算（记录的数量单位不作假设）
        let seen = if amount == whole.0 { Shares(filled) } else { Shares(scale(whole.0, filled, amount)) };
        if seen <= leg.filled {
            return Ok(Shares::ZERO);
        }
        let (before, more) = (leg.filled, Shares(seen.0 - leg.filled.0));
        leg.filled = seen;
        if leg.fill_ms == 0 {
            leg.fill_ms = now;
        }
        if leg.fills_seen.is_empty() && !before.is_zero() {
            leg.fills_seen.push((leg.fill_ms, before));
        }
        if leg.fills_seen.len() < FILLS_SEEN_MAX {
            leg.fills_seen.push((now, seen));
        } else if let Some(last) = leg.fills_seen.last_mut() {
            last.1 = seen;
        }
        Ok(more)
    }

    /// 一份刚读到的成交对账目的影响。结清之后才读到的：没有结果的重新等结算，有结果的按原结果重算、计入今天。
    pub fn learn_fill(&mut self, side: Side, amount: u128, filled: u128, now: i64, today: &str) -> Result<FillNews, &'static str> {
        let more = self.apply_fill(side, amount, filled, now)?;
        let mut news = FillNews { more, cost: self.price.cost(more), ..Default::default() };
        if more.is_zero() || !self.accounted {
            return Ok(news);
        }
        match self.result {
            None => {
                self.accounted = false;
                self.accounted_day.clear();
                self.pnl = Usd::ZERO;
                news.reopened = true;
            }
            Some(result) => {
                let pnl = self.pnl_at(result);
                news.change = pnl - self.pnl;
                if !news.change.is_zero() {
                    if self.accounted_day != today && !self.accounted_day.is_empty() {
                        self.late.push(Late { day: today.into(), pnl: news.change, at: now });
                    }
                    self.pnl = pnl;
                }
            }
        }
        Ok(news)
    }

    /// 按刚读到的订单记录更新一张单：成交、是否了结。`row` 为 None = Predict 没有这张单。
    /// 过了补挂窗口（开场后 15 分钟）仍查不到的，有编号的按已知成交了结，没编号的视为从未下成。
    pub fn absorb(&mut self, side: Side, row: Option<&OrderRow>, now: i64, today: &str) -> Result<FillNews, &'static str> {
        let gave_up = self.gave_up(now);
        let Some(row) = row else {
            if let Some(leg) = self.leg_mut(side).filter(|_| gave_up) {
                (leg.state, leg.note) = if leg.id.is_empty() {
                    (LegState::NotFound, "按哈希查不到，签名已过期：视为从未下单".into())
                } else {
                    (LegState::Final, "撤单后按编号查不到记录，按已知成交记账".into())
                };
            }
            return Ok(FillNews::default());
        };
        if let Some(leg) = self.leg_mut(side).filter(|l| l.id.is_empty() && !row.id.is_empty()) {
            leg.id = row.id.clone();
        }
        let mut news = self.learn_fill(side, row.amount, row.filled_amount(), now, today)?;
        if row.is_final() {
            let resting = self.phase == Phase::Active;
            self.ended(side, now);
            let (v2, mut refused) = (self.v2, false);
            if let Some(leg) = self.leg_mut(side).filter(|l| resting && l.filled.is_zero()) {
                // 还挂着就自己结束了、一份都没成交
                news.ended_empty = true;
                if deferred_refusal(&row.status, &row.reason, v2) {
                    refused = true;
                    leg.refused = true;
                    let why = if row.reason.is_empty() { row.status.clone() } else { format!("{}：{}", row.status, row.reason) };
                    leg.refused_why = brief(&why, 120);
                }
            }
            if refused {
                self.refused_ms = now;
            }
        } else if gave_up {
            if let Some(leg) = self.leg_mut(side) {
                (leg.state, leg.note) = (LegState::Final, "开始后 15 分钟记录仍不是终态，签名早已过期：按已知成交记账".into());
            }
        } else if row.status == "OPEN" {
            let back = self.leg_mut(side).filter(|l| l.state == LegState::Removed && l.gone_ms > 0 && now >= l.gone_ms + LATE_FILL_MS);
            if let Some(leg) = back {
                // Predict 说撤掉了，一分钟后记录却还挂着：重新撤
                (leg.state, leg.gone_ms) = (LegState::Open, 0);
                if self.phase == Phase::Closed {
                    self.phase = Phase::Closing;
                }
                news.still_open = true;
            }
        }
        Ok(news)
    }

    /// 账本以为这张单已经了结，可一份从 `started` 起读的挂单名单里它还在：名单比“了结”晚得多才算数
    /// （刚撤的单在名单里可能晚几秒才消失）。开了场的不管：签名早就到期了。
    pub fn wrongly_done(&self, side: Side, started: i64) -> bool {
        const LAG_MS: i64 = 15_000;
        self.leg(side).is_some_and(|l| {
            matches!(l.state, LegState::Final | LegState::Rejected | LegState::NotFound | LegState::NotSent)
                && l.filled < self.shares
                && started > l.gone_ms.max(self.created_ms) + LAG_MS
                && started < self.rest_until()
        })
    }

    /// 重新当成挂着的，交给撤单循环去撤：钱重新占上，盈亏等撤完再算。
    pub fn bring_back(&mut self, side: Side) {
        if let Some(l) = self.leg_mut(side) {
            (l.state, l.gone_ms) = (LegState::Open, 0);
        }
        self.phase = Phase::Closing;
        self.reason = "账本以为已经了结，账户上还挂着".into();
        self.retry_ms = 0;
        if self.accounted {
            self.accounted = false;
            self.accounted_day.clear();
            (self.pnl, self.result) = (Usd::ZERO, None);
            self.late.clear();
        }
    }

    /// 按结果算盈亏：Σ（赔付 − 价格）× 成交份数。
    pub fn pnl_at(&self, result: Outcome) -> Usd {
        self.legs()
            .map(|(side, l)| {
                let each = result.pays(side) - self.price.0 as i64;
                Usd(l.filled.0 as i128 / 100 * each as i128 + (l.filled.0 % 100) as i128 * each as i128 / 100)
            })
            .sum()
    }

    /// 两边的最终成交都读定之后，按官方结果结清。返回有没有成交在赢的一边；已经结清过返回 None。
    pub fn settle(&mut self, result: Outcome, now: i64) -> Option<bool> {
        if self.accounted {
            return None;
        }
        self.accounted = true;
        self.accounted_day = crate::util::time::beijing_day(now);
        self.result = Some(result);
        self.pnl = self.pnl_at(result);
        if self.legs().all(|(_, l)| l.state.terminal()) {
            self.phase = Phase::Closed;
        }
        Some(self.legs().any(|(s, l)| !l.filled.is_zero() && result.pays(s) > 0))
    }

    /// 只等 Predict 结算市场：两边的最终成交都读完了，市场还没结算。
    pub fn waiting_settle(&self) -> bool {
        self.settle_wait.is_some() && self.legs().all(|(_, l)| l.state.verified())
    }

    /// 撤单后很久还没结清。
    pub fn stuck(&self, now: i64) -> bool {
        const STUCK_MS: i64 = 15 * MINUTE_MS;
        const FILL_SETTLE_MS: i64 = 45 * MINUTE_MS;
        const SETTLE_WAIT_MS: i64 = 6 * 60 * MINUTE_MS;
        if self.accounted || self.phase == Phase::Active {
            return false;
        }
        let until = if !self.filled_any() {
            self.cancel_ms + STUCK_MS
        } else if self.waiting_settle() {
            self.settle_from() + SETTLE_WAIT_MS
        } else {
            self.settle_from() + FILL_SETTLE_MS - 15 * MINUTE_MS
        };
        now > until
    }

    /// 只剩历史意义：结清了、没成交、正常结束、开场过去够久。
    pub fn archivable(&self, before: i64) -> bool {
        self.accounted
            && self.phase == Phase::Closed
            && self.start_ms > 0
            && self.settle_from() < before
            && self.pnl.is_zero()
            && self.result.is_none()
            && self.legs().all(|(_, l)| {
                matches!(l.state, LegState::Final | LegState::NotSent | LegState::Rejected) && l.filled.is_zero() && l.note.is_empty()
            })
    }

    /// 早就了结、只有复盘和领取还用得着的：移出内存，放进历史。
    pub fn aged(&self, before: i64) -> bool {
        self.accounted
            && self.phase == Phase::Closed
            && self.start_ms > 0
            && self.settle_from() < before
            && self.late.iter().all(|l| l.at < before)
    }

    /// 计入某个北京日的盈亏。
    pub fn day_parts(&self) -> Vec<(&str, Usd)> {
        let mut out: Vec<(&str, Usd)> = vec![];
        let late: Usd = self.late.iter().map(|l| l.pnl).sum();
        if self.accounted && !self.accounted_day.is_empty() && self.pnl != late {
            out.push((&self.accounted_day, self.pnl - late));
        }
        out.extend(self.late.iter().map(|l| (l.day.as_str(), l.pnl)));
        out
    }

    /// 平均下来第几档，给人看的：1 起。
    pub fn level_no(&self) -> u32 {
        self.level + 1
    }
}

/// a × b / c，中间不溢出。
fn scale(a: u128, b: u128, c: u128) -> u128 {
    use alloy_primitives::U256;
    (U256::from(a) * U256::from(b) / U256::from(c)).saturating_to()
}

// --- 存盘格式 -------------------------------------------------------------------------------------------------------------

/// 逐个字段拼 JSON，避免中间对象。
struct Writer {
    out: Vec<u8>,
    first: bool,
}

impl Writer {
    fn new(cap: usize) -> Writer {
        Writer { out: Vec::with_capacity(cap), first: true }
    }
    fn open(&mut self) {
        self.out.push(b'{');
        self.first = true;
    }
    fn close(&mut self) {
        self.out.push(b'}');
        self.first = false;
    }
    fn key(&mut self, k: &str) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        push_str(&mut self.out, k);
        self.out.push(b':');
    }
    fn raw(&mut self, k: &str, v: &str) {
        self.key(k);
        self.out.extend_from_slice(v.as_bytes());
    }
    fn str(&mut self, k: &str, v: &str) {
        self.key(k);
        push_str(&mut self.out, v);
    }
    fn int(&mut self, k: &str, v: i64) {
        self.raw(k, &v.to_string());
    }
    /// 0 / 空 / false 不写。
    fn some_int(&mut self, k: &str, v: i64) {
        if v != 0 {
            self.int(k, v);
        }
    }
    fn some_str(&mut self, k: &str, v: &str) {
        if !v.is_empty() {
            self.str(k, v);
        }
    }
    fn some_flag(&mut self, k: &str, v: bool) {
        if v {
            self.raw(k, "true");
        }
    }
    fn value(&mut self, k: &str, v: &Value) {
        self.key(k);
        serde_json::to_writer(&mut self.out, v).expect("写内存不会失败");
    }
    fn float(&mut self, k: &str, v: f64) {
        self.value(k, &json!(v));
    }
    fn extra(&mut self, m: &Map<String, Value>) {
        for (k, v) in m {
            self.value(k, v);
        }
    }
}

impl Leg {
    fn write(&self, w: &mut Writer) {
        w.open();
        w.str("hash", &self.hash);
        w.str("id", &self.id);
        w.str("state", self.state.key());
        w.float("filled", self.filled.to_f64_lossy());
        if !self.filled.is_zero() {
            w.str("filled_wei", &self.filled.0.to_string());
        }
        w.int("index_set", self.index_set);
        if !self.body.is_empty() {
            w.raw("body", &self.body);
        }
        if let Some(f) = self.fee_bps {
            w.int("fee_bps", f as i64);
        }
        w.some_str("api_hash", &self.api_hash);
        w.some_str("error", &self.error);
        w.some_flag("limited", self.limited);
        w.some_flag("refused", self.refused);
        w.some_str("refused_why", &self.refused_why);
        if let Some(c) = &self.refused_ctx {
            w.value("refused_ctx", c);
        }
        w.some_int("fill_ms", self.fill_ms);
        if !self.fills_seen.is_empty() {
            w.value("fills_seen", &json!(self.fills_seen.iter().map(|(t, s)| json!([t, s.to_f64_lossy()])).collect::<Vec<_>>()));
            w.value("fills_wei", &json!(self.fills_seen.iter().map(|(_, s)| s.0.to_string()).collect::<Vec<_>>()));
        }
        w.some_int("gone_ms", self.gone_ms);
        w.some_str("note", &self.note);
        w.extra(&self.extra);
        w.close();
    }

    fn read(v: Value) -> Result<Leg, String> {
        let Value::Object(mut m) = v else { return Err("订单不是对象".into()) };
        let state = m.get("state").and_then(Value::as_str).and_then(LegState::parse).ok_or("订单状态不认识")?;
        let mut body = m.remove("body").unwrap_or(Value::Null);
        // 老版本可能留下签名：读进来时去掉
        let order = if body.get("data").is_some() { body.pointer_mut("/data/order") } else { body.get_mut("order") };
        let mut token = String::new();
        if let Some(Value::Object(o)) = order {
            o.remove("signature");
            token = ["tokenId", "positionId"].iter().find_map(|k| scalar(o.get(*k)?)).unwrap_or_default();
        }
        let node = Value::Object(m.clone());
        let filled = amount(&node, "filled_wei", "filled");
        let leg = Leg {
            hash: str_of(&node, "hash").to_lowercase().into(),
            id: node.get("id").and_then(scalar).unwrap_or_default(),
            api_hash: str_of(&node, "api_hash").to_lowercase(),
            state,
            filled: Shares(filled.max(0) as u128),
            index_set: i64_of(&node, "index_set").unwrap_or(0),
            token: token.into(),
            body: if body.is_null() { "".into() } else { body.to_string().into() },
            fee_bps: i64_of(&node, "fee_bps").map(|f| f.clamp(0, 10_000) as u32),
            error: str_of(&node, "error").into(),
            limited: truthy(node.get("limited")),
            refused: truthy(node.get("refused")),
            refused_why: str_of(&node, "refused_why").into(),
            refused_ctx: node.get("refused_ctx").filter(|c| c.is_object()).cloned(),
            fill_ms: i64_of(&node, "fill_ms").unwrap_or(0),
            fills_seen: fills(&node),
            gone_ms: i64_of(&node, "gone_ms").unwrap_or(0),
            note: str_of(&node, "note").into(),
            extra: Map::new(),
        };
        const KNOWN: [&str; 19] = [
            "hash",
            "id",
            "api_hash",
            "state",
            "filled",
            "filled_wei",
            "index_set",
            "fee_bps",
            "error",
            "limited",
            "refused",
            "refused_why",
            "refused_ctx",
            "fill_ms",
            "fills_seen",
            "fills_wei",
            "gone_ms",
            "note",
            "body",
        ];
        m.retain(|k, _| !KNOWN.contains(&k.as_str()));
        Ok(Leg { extra: m, ..leg })
    }
}

/// 成交增加的时间线；精确数和浮点数对得上时用精确数。
fn fills(leg: &Value) -> Vec<(i64, Shares)> {
    let Some(rows) = leg.get("fills_seen").and_then(Value::as_array) else { return vec![] };
    let exact = leg.get("fills_wei").and_then(Value::as_array);
    let one = |(i, x): (usize, &Value)| {
        let plain = decimal(x.get(1)?)?;
        let wei = exact.and_then(|e| e.get(i)).and_then(scalar).and_then(|t| t.parse::<i128>().ok());
        Some((x.get(0)?.as_i64()?, Shares(wei.filter(|w| (w - plain).abs() <= CENT_WEI / 100).unwrap_or(plain).max(0) as u128)))
    };
    rows.iter().enumerate().filter_map(one).collect()
}

/// 数字或数字文本 → wei。
fn decimal(v: &Value) -> Option<i128> {
    parse_decimal_wei(&scalar(v)?)
}

/// 精确字段优先；和浮点字段对不上（被原项目改过）时以浮点字段为准。
fn amount(v: &Value, exact: &str, plain: &str) -> i128 {
    let plain = v.get(plain).and_then(decimal).unwrap_or(0);
    let exact = v.get(exact).and_then(scalar).and_then(|t| t.parse::<i128>().ok());
    match exact {
        Some(e) if (e - plain).abs() <= CENT_WEI / 100 => e,
        _ => plain,
    }
}

impl Pair {
    pub fn to_json(&self) -> String {
        let mut w = Writer::new(3000);
        w.open();
        w.str("slug", &self.slug);
        w.str("key", &self.key);
        w.str("market_id", &self.market_id);
        w.int("start_ms", self.start_ms);
        w.some_int("end_ms", self.end_ms);
        w.int("cancel_ms", self.cancel_ms);
        w.int("expires", self.expires);
        w.str("day", &self.day);
        w.str("name", &self.name);
        w.str("window", &self.window);
        w.int("level", self.level as i64);
        w.int("attempt", self.attempt as i64);
        if self.price.0 > 0 {
            w.str("price", &self.price.text());
            w.str("shares", &self.shares.to_string());
        }
        w.str("phase", self.phase.key());
        w.key("orders");
        w.open();
        for (side, leg) in self.legs() {
            w.key(side.key());
            leg.write(&mut w);
        }
        w.close();
        w.int("created_ms", self.created_ms);
        w.int("tries", self.tries as i64);
        w.int("retry_ms", self.retry_ms);
        w.int("open_seen_ms", self.open_seen_ms);
        w.int("seen_ms", self.seen_ms);
        w.some_int("placed_ms", self.placed_ms);
        w.some_int("miss_ms", self.miss_ms);
        w.some_int("listed_ms", self.listed_ms);
        w.some_flag("fresh", self.fresh);
        if self.v2 {
            w.str("protocol", "PREDICT");
        }
        w.some_flag("cap_off", self.cap_off);
        w.some_flag("free", self.free);
        w.some_str("reason", &self.reason);
        w.some_int("cancel_sent_ms", self.cancel_sent_ms);
        w.some_int("cancel_done_ms", self.cancel_done_ms);
        if self.accounted {
            w.raw("accounted", "true");
            w.str("accounted_day", &self.accounted_day);
            w.float("pnl", self.pnl.to_f64_lossy());
            if !self.pnl.is_zero() {
                w.str("pnl_wei", &self.pnl.0.to_string());
            }
        }
        if let Some(r) = self.result {
            w.str("result", r.key());
        }
        w.some_int("settle_checked", self.settle_checked);
        if let Some(s) = &self.settle_wait {
            w.value("settle_wait", &json!({"since": s.since, "at": s.at, "status": s.status, "result": s.result}));
        }
        if !self.late.is_empty() {
            let rows: Vec<Value> = self
                .late
                .iter()
                .map(|l| json!({"day": l.day, "pnl": l.pnl.to_f64_lossy(), "pnl_wei": l.pnl.0.to_string(), "at": l.at}))
                .collect();
            w.value("late", &json!(rows));
        }
        w.some_int("refused_ms", self.refused_ms);
        if let Some(b) = self.bids_over {
            w.raw("bids_over", if b { "true" } else { "false" });
        }
        if let Some(q) = &self.queue {
            w.value("queue", q);
        }
        if let Some(q) = &self.queue_open {
            w.value("queue_open", q);
        }
        w.some_int("bulk_refused", self.bulk_refused as i64);
        w.some_int("meta_ms", self.meta_ms);
        w.some_int("checked_ms", self.checked_ms);
        w.extra(&self.extra);
        w.close();
        String::from_utf8(w.out).expect("JSON 是 UTF-8")
    }

    pub fn from_json(slug: &str, body: &str) -> Result<Pair, String> {
        let v: Value = serde_json::from_str(body).map_err(|e| format!("记录不是有效 JSON（{e}）"))?;
        let Value::Object(mut m) = v else { return Err("记录不是对象".into()) };
        let orders = m.remove("orders").unwrap_or(Value::Null);
        let v = Value::Object(m);
        let phase = match str_of(&v, "phase") {
            "active" => Phase::Active,
            "closing" => Phase::Closing,
            "closed" => Phase::Closed,
            other => return Err(format!("记录阶段不认识：{other}")),
        };
        let (mut up, mut down) = (None, None);
        // 老记录没写价格、份数：从请求正文里读
        let mut quoted = None;
        if let Value::Object(mut o) = orders {
            for (key, slot) in [("up", &mut up), ("down", &mut down)] {
                if let Some(leg) = o.remove(key) {
                    if quoted.is_none() {
                        quoted = quote_of(leg.get("body").unwrap_or(&Value::Null));
                    }
                    *slot = Some(Leg::read(leg)?);
                }
            }
        }
        let own = v.get("price").and_then(scalar).zip(v.get("shares").and_then(scalar));
        let (price, shares) = match own {
            Some((p, s)) => (
                Cents::parse(&p).ok_or_else(|| format!("记录的价格不是整分：{p}"))?,
                Shares::parse(&s).ok_or_else(|| format!("记录的份数读不懂：{s}"))?,
            ),
            None => quoted.unwrap_or((Cents(0), Shares::ZERO)),
        };
        let int = |k: &str| i64_of(&v, k).unwrap_or(0);
        let key = str_of(&v, "key").to_string();
        let start_ms = int("start_ms");
        let mut pair = Pair {
            slug: slug.into(),
            window: [str_of(&v, "window"), window_of(slug)].into_iter().find(|s| !s.is_empty()).unwrap_or("").into(),
            card: CardId::of_key(&key),
            key,
            market_id: v.get("market_id").and_then(scalar).unwrap_or_default().into(),
            start_ms,
            end_ms: int("end_ms"),
            cancel_ms: int("cancel_ms"),
            expires: int("expires"),
            day: str_of(&v, "day").into(),
            name: str_of(&v, "name").into(),
            level: int("level").max(0) as u32,
            attempt: int("attempt").max(0) as u32,
            price,
            shares,
            phase,
            up,
            down,
            created_ms: int("created_ms"),
            tries: int("tries").clamp(0, 1000) as u32,
            retry_ms: int("retry_ms"),
            open_seen_ms: int("open_seen_ms"),
            seen_ms: int("seen_ms"),
            placed_ms: int("placed_ms"),
            miss_ms: int("miss_ms"),
            listed_ms: int("listed_ms"),
            fresh: bool_of(&v, "fresh"),
            v2: str_of(&v, "protocol") == "PREDICT",
            cap_off: bool_of(&v, "cap_off"),
            free: bool_of(&v, "free"),
            reason: str_of(&v, "reason").into(),
            cancel_sent_ms: int("cancel_sent_ms"),
            cancel_done_ms: int("cancel_done_ms"),
            accounted: bool_of(&v, "accounted"),
            accounted_day: str_of(&v, "accounted_day").into(),
            pnl: Usd(amount(&v, "pnl_wei", "pnl")),
            result: Outcome::parse(str_of(&v, "result")),
            settle_checked: int("settle_checked"),
            settle_wait: v.get("settle_wait").filter(|s| truthy(Some(s))).map(|s| SettleWait {
                since: i64_of(s, "since").unwrap_or(0),
                at: i64_of(s, "at").unwrap_or(0),
                status: str_of(s, "status").into(),
                result: str_of(s, "result").into(),
            }),
            late: v
                .get("late")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter(|l| !str_of(l, "day").is_empty())
                        .map(|l| Late {
                            day: str_of(l, "day").into(),
                            pnl: Usd(amount(l, "pnl_wei", "pnl")),
                            at: i64_of(l, "at").unwrap_or(0),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            refused_ms: int("refused_ms"),
            bids_over: v.get("bids_over").and_then(Value::as_bool),
            queue: v.get("queue").filter(|q| q.is_object()).cloned(),
            queue_open: v.get("queue_open").filter(|q| q.is_object()).cloned(),
            bulk_refused: int("bulk_refused").clamp(0, 100) as u32,
            meta_ms: int("meta_ms"),
            checked_ms: int("checked_ms"),
            extra: Map::new(),
        };
        let Value::Object(mut m) = v else { unreachable!() };
        const KNOWN: [&str; 44] = [
            "slug",
            "window",
            "key",
            "market_id",
            "start_ms",
            "end_ms",
            "cancel_ms",
            "expires",
            "day",
            "name",
            "level",
            "attempt",
            "price",
            "shares",
            "phase",
            "created_ms",
            "tries",
            "retry_ms",
            "open_seen_ms",
            "seen_ms",
            "placed_ms",
            "miss_ms",
            "listed_ms",
            "fresh",
            "protocol",
            "cap_off",
            "free",
            "reason",
            "cancel_sent_ms",
            "cancel_done_ms",
            "accounted",
            "accounted_day",
            "pnl",
            "pnl_wei",
            "result",
            "settle_checked",
            "settle_wait",
            "late",
            "refused_ms",
            "bids_over",
            "queue",
            "queue_open",
            "bulk_refused",
            "recancel",
        ];
        m.retain(|k, _| !KNOWN.contains(&k.as_str()) && k != "meta_ms" && k != "checked_ms");
        pair.extra = m;
        Ok(pair)
    }
}

/// 请求正文里的价格和份数。
fn quote_of(body: &Value) -> Option<(Cents, Shares)> {
    let (order, price) = match body.get("data") {
        Some(d) => (d.get("order")?, d.get("pricePerShare")?),
        None => (body.get("order")?, body.get("price")?),
    };
    let price: i128 = scalar(price)?.parse().ok()?;
    let shares: u128 = scalar(order.get("takerAmount")?)?.parse().ok()?;
    (price > 0 && price % CENT_WEI == 0 && price < 100 * CENT_WEI).then_some((Cents((price / CENT_WEI) as u8), Shares(shares)))
}

impl fmt::Display for Pair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} 第 {} 档 {}¢×{}",
            if self.name.is_empty() { &*self.slug } else { self.name.as_str() },
            self.level_no(),
            self.price,
            self.shares
        )
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// 一条两边都挂着的记录。
    pub fn sample(slug: &str, start: i64) -> Pair {
        let window = window_of(slug);
        let leg = |h: &str, id: &str, set: i64| {
            let token = format!("{set}7");
            let body = format!(r#"{{"data":{{"order":{{"tokenId":"{token}"}}}}}}"#);
            let mut l = Leg::new(format!("0x{h}{slug}"), token.into(), set, body, None);
            (l.id, l.state) = (id.into(), LegState::Open);
            l
        };
        Pair {
            slug: slug.into(),
            window: window.into(),
            key: "BTC-5M".into(),
            card: CardId::of_key("BTC-5M"),
            market_id: "501".into(),
            start_ms: start,
            end_ms: start + 300_000,
            cancel_ms: start - 20_000,
            expires: start / 1000 - 10,
            day: "2026-12-23".into(),
            name: "BTC 5分涨跌 13:00–13:05".into(),
            level: 0,
            attempt: 0,
            price: Cents(49),
            shares: Shares::whole(10),
            phase: Phase::Active,
            up: Some(leg("a", &format!("1{slug}"), 1)),
            down: Some(leg("b", &format!("2{slug}"), 2)),
            created_ms: start - 3_600_000,
            tries: 0,
            retry_ms: 0,
            open_seen_ms: 0,
            seen_ms: 0,
            placed_ms: 0,
            miss_ms: 0,
            listed_ms: 0,
            fresh: false,
            v2: false,
            cap_off: false,
            free: false,
            reason: String::new(),
            cancel_sent_ms: 0,
            cancel_done_ms: 0,
            accounted: false,
            accounted_day: String::new(),
            pnl: Usd::ZERO,
            result: None,
            settle_checked: 0,
            settle_wait: None,
            late: vec![],
            refused_ms: 0,
            bids_over: None,
            queue: None,
            queue_open: None,
            bulk_refused: 0,
            meta_ms: 0,
            checked_ms: 0,
            extra: Map::new(),
        }
    }

    const T: i64 = 1_798_048_800_000;

    #[test]
    fn json_round_trip_keeps_everything() {
        let mut p = sample("btc-updown-5m-1798048800#2@1", T);
        p.apply_fill(Side::Up, 10 * 10u128.pow(18), 3_333_333_333_333_333_333, T - 60_000).unwrap();
        p.late.push(Late { day: "2026-12-24".into(), pnl: Usd(-123_456_789_012_345_678), at: 5 });
        p.accounted = true;
        p.accounted_day = "2026-12-23".into();
        p.pnl = Usd(1_700_000_000_000_000_001);
        p.result = Some(Outcome::Up);
        p.extra.insert("sniff".into(), json!({"at": 1}));
        p.up.as_mut().unwrap().extra.insert("rechecked_ms".into(), json!(7));
        let text = p.to_json();
        assert_eq!(Pair::from_json(&p.slug, &text).unwrap(), p);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["price"], "0.49");
        assert_eq!(v["orders"]["up"]["filled"], json!(3.3333333333333335));
        assert_eq!(v["orders"]["up"]["filled_wei"], "3333333333333333333");
    }

    #[test]
    fn a_figure_changed_by_the_old_program_wins() {
        let mut p = sample("btc-updown-5m-1798048800", T);
        p.apply_fill(Side::Up, 100, 50, T).unwrap();
        let text = p.to_json().replace("\"filled\":5.0", "\"filled\":8.0");
        assert_eq!(Pair::from_json(&p.slug, &text).unwrap().up.unwrap().filled, Shares::whole(8));
    }

    #[test]
    fn signatures_never_stay_in_a_record() {
        let body = r#"{"slug":"x","key":"BTC-5M","phase":"closed","start_ms":1,"orders":{"up":{"hash":"0xAB","state":"open","filled":0.0,"index_set":1,
            "body":{"data":{"order":{"tokenId":"17","takerAmount":"10000000000000000000","signature":"0xsecret"},"pricePerShare":"490000000000000000"}}}}}"#;
        let p = Pair::from_json("x", body).unwrap();
        assert_eq!((p.price, p.shares), (Cents(49), Shares::whole(10)));
        assert!(!p.to_json().contains("secret"));
        assert_eq!((&*p.up.as_ref().unwrap().token, &*p.up.as_ref().unwrap().hash), ("17", "0xab"));
    }

    #[test]
    fn withdrawal_is_tried_every_two_seconds_then_backs_off() {
        let mut p = sample("btc-updown-5m-1798048800", T);
        p.phase = Phase::Closing;
        let now = p.cancel_ms;
        p.bookkeep(now, "d", true);
        assert_eq!(p.retry_ms, now + SPRINT_MS);
        // 撤单时间之前失败的，最晚在撤单时间再试
        let early = p.cancel_ms - 5_000;
        p.tries = 0;
        p.bookkeep(early, "d", true);
        assert_eq!(p.retry_ms, p.cancel_ms);
        // 签名到期后逐次加倍，最多 2 分钟
        let late = p.expires_ms() + 1;
        for want in [30_000, 60_000, 120_000, 120_000] {
            p.bookkeep(late, "d", true);
            assert_eq!(p.retry_ms, late + want);
        }
    }

    #[test]
    fn a_withdrawn_order_is_final_only_after_a_second_look() {
        let mut p = sample("btc-updown-5m-1798048800", T);
        let gone = p.cancel_ms + 100;
        p.phase = Phase::Closing;
        for (_, l) in p.legs_mut() {
            Pair::off_book(l, gone);
        }
        assert!(!p.bookkeep(gone, "2026-12-23", true));
        assert_eq!((p.phase, p.retry_ms), (Phase::Closed, gone + LATE_FILL_MS));
        assert!(!p.finals_only(gone + LATE_FILL_MS - 1) && p.finals_only(gone + LATE_FILL_MS));
        p.ended(Side::Up, gone + 1000);
        assert_eq!(p.up.as_ref().unwrap().state, LegState::Removed, "太早的读数不算最终");
        let t = gone + LATE_FILL_MS;
        p.ended(Side::Up, t);
        p.ended(Side::Down, t);
        assert!(p.bookkeep(t, "2026-12-23", true) && p.accounted && p.reserved().is_zero());
        // 全部成交的不用等
        let mut p = sample("x", T);
        p.apply_fill(Side::Up, 100, 100, T).unwrap();
        p.ended(Side::Up, gone);
        assert_eq!(p.up.as_ref().unwrap().state, LegState::Final);
    }

    #[test]
    fn records_read_back_settle_each_order() {
        let e = 10u128.pow(18);
        let row =
            |status: &str, filled: u128| OrderRow { id: "9".into(), status: status.into(), amount: 10 * e, filled, ..Default::default() };
        let gone = T - 20_000;
        let mut p = sample("x", T);
        p.phase = Phase::Closed;
        p.legs_mut().for_each(|(_, l)| Pair::off_book(l, gone));
        // 说撤掉了、一分钟后还挂着：重新变成挂单
        assert!(!p.absorb(Side::Up, Some(&row("OPEN", 0)), gone + 59_000, "d").unwrap().still_open);
        assert!(p.absorb(Side::Up, Some(&row("OPEN", 0)), gone + 60_000, "d").unwrap().still_open);
        assert_eq!((p.phase, p.up.as_ref().unwrap().state), (Phase::Closing, LegState::Open));
        // 撤后才显示的成交照样记上
        let news = p.absorb(Side::Down, Some(&row("CANCELLED", 3 * e)), gone + 60_000, "d").unwrap();
        assert_eq!((news.more, news.cost, p.down.as_ref().unwrap().state), (Shares::whole(3), Usd::cents(147), LegState::Final));
        // 查不到：过了 15 分钟才下结论
        let mut p = sample("x", T);
        p.up.as_mut().unwrap().id.clear();
        p.up.as_mut().unwrap().state = LegState::Unknown;
        for (now, up, down) in
            [(T + GIVE_UP_MS - 1, LegState::Unknown, LegState::Open), (T + GIVE_UP_MS, LegState::NotFound, LegState::Final)]
        {
            p.absorb(Side::Up, None, now, "d").unwrap();
            p.absorb(Side::Down, None, now, "d").unwrap();
            assert_eq!((p.up.as_ref().unwrap().state, p.down.as_ref().unwrap().state), (up, down));
        }
    }

    #[test]
    fn a_fill_learned_after_the_books_closed() {
        let e = 10u128.pow(18);
        let mut p = sample("x", T);
        p.legs_mut().for_each(|(_, l)| l.state = LegState::Final);
        p.bookkeep(T, "2026-12-23", true);
        assert!(p.accounted);
        // 按没成交结清后又见成交：重新等结果
        let news = p.learn_fill(Side::Up, 10 * e, 10 * e, T, "2026-12-23").unwrap();
        assert!(news.reopened && !p.accounted && p.reserved() == Usd::cents(980));
        // 结算后又见成交：按原结果重算，变动记到学到的那天
        (p.accounted, p.accounted_day, p.result) = (true, "2026-12-23".into(), Some(Outcome::Up));
        p.pnl = p.pnl_at(Outcome::Up);
        let news = p.learn_fill(Side::Down, 10 * e, 10 * e, T, "2026-12-24").unwrap();
        assert_eq!((news.change, p.pnl), (Usd::cents(-490), Usd::cents(20)));
        assert_eq!(p.day_parts(), [("2026-12-23", Usd::cents(510)), ("2026-12-24", Usd::cents(-490))]);
    }

    #[test]
    fn fills_only_grow_and_pnl_is_exact() {
        let mut p = sample("x", T);
        assert_eq!(p.apply_fill(Side::Up, 1000, 400, 1).unwrap(), Shares::whole(4));
        assert_eq!(p.apply_fill(Side::Up, 1000, 300, 2).unwrap(), Shares::ZERO);
        assert_eq!(p.apply_fill(Side::Up, 1000, 1000, 3).unwrap(), Shares::whole(6));
        assert!(p.apply_fill(Side::Up, 1000, 1001, 3).is_err() && p.apply_fill(Side::Up, 0, 0, 3).is_err());
        assert_eq!(p.up.as_ref().unwrap().fills_seen.len(), 2);
        assert_eq!(p.pnl_at(Outcome::Up), Usd::cents(510));
        assert_eq!(p.pnl_at(Outcome::Down), Usd::cents(-490));
        assert_eq!(p.pnl_at(Outcome::Split), Usd::cents(10));
        p.apply_fill(Side::Down, 10, 10, 4).unwrap();
        assert_eq!(p.pnl_at(Outcome::Up), Usd::cents(20));
        assert_eq!(p.reserved(), Usd::cents(980));
    }
}
