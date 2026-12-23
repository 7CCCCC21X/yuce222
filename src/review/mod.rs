//! 复盘：盈亏、成交、预期对实际，按日期、市场卡、档位、钟点、成交时机拆开看。
//!
//! 每一场当成一次抛硬币：在 47¢ 买到的一份，下单时值 0.5 − 0.47 = 3¢。同一场各档、两边的成交先对冲，剩下的单边才有风险。
//! 统计只用来看，用浮点；记账的盈亏在账本里是精确整数。

pub mod queue;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::CardSet;
use crate::engine::Engine;
use crate::market::cards::CardId;
use crate::market::rules::on_weekend;
use crate::order::pair::{LegState, Outcome, Pair, Phase, Side};
use crate::settlement::HISTORY_AFTER_MS;
use crate::storage::Store;
use crate::util::jsonx::scalar;
use crate::util::num::{Cents, Usd};
use crate::util::time::{beijing, beijing_day, day_end_ms, day_start_ms, MINUTE_MS};

/// 挂单方返佣：吃单方手续费的四分之一。
const REBATE_SHARE: f64 = 0.25;
const FEE_BPS: u32 = 200;
const COUNTS: &str = "archive_counts";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Week {
    #[default]
    All,
    Weekend,
    Weekday,
}

/// 复盘看哪些记录。日期是场次开始的北京日期，含首尾。
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub first: String,
    pub last: String,
    pub cards: Option<CardSet>,
    pub week: Week,
}

impl Filter {
    fn keep(&self, p: &Pair, day: &str) -> bool {
        (self.first.is_empty() || day >= self.first.as_str())
            && (self.last.is_empty() || day <= self.last.as_str())
            && self.cards.is_none_or(|c| p.card.is_some_and(|k| c.contains(k)))
            && match self.week {
                Week::All => true,
                Week::Weekend => on_weekend(p.start_ms),
                Week::Weekday => !on_weekend(p.start_ms),
            }
    }
}

/// 开场日期在 [first, last]（北京日期，空 = 不限）里的全部记录：内存里的，加上移进历史的。
pub async fn rows_between(eng: &Engine, first: &str, last: &str) -> Result<Vec<Arc<Pair>>, String> {
    let from = if first.is_empty() { 0 } else { day_start_ms(first) };
    let to = if last.is_empty() { i64::MAX } else { day_end_ms(last) };
    // 先取内存再读历史：中途正好被移走的两边都有，按键去重，不会漏
    let mut rows = eng.pick_all(|_, _, p| (from..to).contains(&p.start_ms).then(|| p.clone()));
    if from < eng.now() - HISTORY_AFTER_MS {
        let old = eng.store.history(from, to).await?;
        let seen: HashSet<Arc<str>> = rows.iter().map(|p| p.slug.clone()).collect();
        rows.extend(old.into_iter().filter(|p| !seen.contains(&p.slug)));
    }
    Ok(rows)
}

/// 这张单签的吃单费率；没写的按 2% 估。
fn fee_bps(p: &Pair, side: Side) -> u32 {
    let Some(l) = p.leg(side) else { return FEE_BPS };
    if p.v2 {
        return l.fee_bps.unwrap_or(FEE_BPS);
    }
    let body: Value = serde_json::from_str(&l.body).unwrap_or(Value::Null);
    body.pointer("/data/order/feeRateBps")
        .and_then(scalar)
        .and_then(|t| t.parse().ok())
        .filter(|b| *b <= 1000)
        .or(l.fee_bps)
        .unwrap_or(FEE_BPS)
}

/// 一条记录两边的返佣预估（美元）。
pub fn rebate(p: &Pair) -> f64 {
    let price = p.price.0 as f64 / 100.0;
    p.legs()
        .filter(|(_, l)| !l.filled.is_zero())
        .map(|(s, l)| REBATE_SHARE * fee_bps(p, s) as f64 / 10_000.0 * price.min(1.0 - price) * l.filled.to_f64_lossy())
        .sum()
}

#[derive(Default, Clone)]
struct Toss {
    up: f64,
    down: f64,
    cost_up: f64,
    cost_down: f64,
    ev: f64,
    pnl: f64,
    result: Option<Outcome>,
}

/// 结算结果。很早以前的记录没有存结果：只成交一边的可以从盈亏反推。
fn result_of(p: &Pair) -> Option<Outcome> {
    if p.result.is_some() || !p.accounted {
        return p.result;
    }
    let mut filled = p.legs().filter(|(_, l)| !l.filled.is_zero());
    let (Some((side, l)), None) = (filled.next(), filled.next()) else { return None };
    let payout = p.pnl.to_f64_lossy() / l.filled.to_f64_lossy() + p.price.0 as f64 / 100.0;
    let (own, other) = if side == Side::Up { (Outcome::Up, Outcome::Down) } else { (Outcome::Down, Outcome::Up) };
    [(0.5, Outcome::Split), (1.0, own), (0.0, other)].into_iter().find(|(x, _)| (payout - x).abs() < 0.01).map(|x| x.1)
}

/// 开场前多少分钟第一次看到成交。
fn lead_of(p: &Pair) -> Option<f64> {
    let first = p.legs().filter(|(_, l)| !l.filled.is_zero() && l.fill_ms > 0).map(|(_, l)| l.fill_ms).min()?;
    Some((p.start_ms - first) as f64 / MINUTE_MS as f64)
}

impl Toss {
    fn hedged(&self) -> f64 {
        let price = |cost: f64, n: f64| if n > 0.0 { cost / n } else { 0.0 };
        self.up.min(self.down) * (1.0 - price(self.cost_up, self.up) - price(self.cost_down, self.down))
    }
    fn excess(&self) -> f64 {
        let d = (self.up - self.down).abs();
        if d > 1e-6 {
            d
        } else {
            0.0
        }
    }
    fn one_sided(&self) -> bool {
        self.excess() > 0.0 && matches!(self.result, Some(Outcome::Up | Outcome::Down))
    }
    fn won(&self) -> bool {
        self.one_sided() && (self.result == Some(Outcome::Up)) == (self.up > self.down)
    }
}

/// 一行汇总。
#[derive(Clone, Debug, Default, Serialize)]
pub struct Line {
    pub name: String,
    pub key: String,
    /// 记录数（场 × 档）；含已归档的。
    pub records: usize,
    pub windows: usize,
    pub filled_windows: usize,
    pub shares: f64,
    pub volume: f64,
    pub settled: usize,
    pub pending: usize,
    pub wins: usize,
    pub losses: usize,
    pub pnl: f64,
    pub rebate: f64,
    /// 按抛硬币算的预期盈亏，和实际差几个标准差。
    pub ev: f64,
    pub z: Option<f64>,
    /// 只成交一边（或两边不等）的场次：场数、成交那边赢了几场、盈亏。
    pub one: usize,
    pub one_won: usize,
    pub one_pnl: f64,
    /// 两边都成交的场次：场数、对冲部分的盈亏。
    pub both: usize,
    pub both_pnl: f64,
}

#[derive(Default)]
struct Tally {
    records: usize,
    /// 场次 → 有没有成交。
    windows: HashMap<Arc<str>, bool>,
    shares: f64,
    volume: f64,
    /// 已结算的成交，一场算抛一次硬币。
    tosses: HashMap<Arc<str>, Toss>,
    pnls: Vec<f64>,
    pending: usize,
    rebate: f64,
    archived: usize,
}

impl Tally {
    fn add(&mut self, p: &Pair, rebate: f64) {
        self.records += 1;
        let filled = p.filled_any();
        *self.windows.entry(p.window.clone()).or_default() |= filled;
        if !filled {
            return;
        }
        let price = p.price.0 as f64 / 100.0;
        let whole: f64 = p.legs().map(|(_, l)| l.filled.to_f64_lossy()).sum();
        self.shares += whole;
        self.volume += whole * price;
        if !p.accounted {
            self.pending += 1; // 预期、返佣、对冲都等结算了再算
            return;
        }
        self.rebate += rebate;
        self.toss(p.window.clone(), p);
    }

    fn toss(&mut self, key: Arc<str>, p: &Pair) {
        let t = self.tosses.entry(key).or_default();
        let price = p.price.0 as f64 / 100.0;
        for (side, l) in p.legs() {
            let n = l.filled.to_f64_lossy();
            let (shares, cost) = if side == Side::Up { (&mut t.up, &mut t.cost_up) } else { (&mut t.down, &mut t.cost_down) };
            *shares += n;
            *cost += n * price;
            t.ev += (0.5 - price) * n;
        }
        let pnl = p.pnl.to_f64_lossy();
        t.pnl += pnl;
        t.result = t.result.or(result_of(p));
        self.pnls.push(pnl);
    }

    fn line(&self, name: &str, key: &str) -> Line {
        let done: Vec<&Toss> = self.tosses.values().collect();
        let one: Vec<&&Toss> = done.iter().filter(|t| t.one_sided()).collect();
        let both: Vec<&&Toss> = done.iter().filter(|t| t.up > 0.0 && t.down > 0.0).collect();
        let (ev, pnl): (f64, f64) = (done.iter().map(|t| t.ev).sum(), done.iter().map(|t| t.pnl).sum());
        let var: f64 = done.iter().map(|t| (t.up - t.down).powi(2) / 4.0).sum();
        Line {
            name: name.into(),
            key: key.into(),
            records: self.records + self.archived,
            windows: self.windows.len(),
            filled_windows: self.windows.values().filter(|f| **f).count(),
            shares: self.shares,
            volume: self.volume,
            settled: self.pnls.len(),
            pending: self.pending,
            wins: self.pnls.iter().filter(|x| **x > 1e-9).count(),
            losses: self.pnls.iter().filter(|x| **x < -1e-9).count(),
            pnl,
            rebate: self.rebate,
            ev,
            z: (var > 1e-12).then(|| (pnl - ev) / var.sqrt()),
            one: one.len(),
            one_won: one.iter().filter(|t| t.won()).count(),
            one_pnl: one.iter().map(|t| t.pnl - t.hedged()).sum(),
            both: both.len(),
            both_pnl: both.iter().map(|t| t.hedged()).sum(),
        }
    }
}

/// 某个撤单时间下还会成交多少、避开多少。
#[derive(Clone, Debug, Default, Serialize)]
pub struct Cut {
    pub seconds: i64,
    pub kept: usize,
    pub pnl: f64,
    pub avoided: f64,
    /// 自己撤单之后才读到的成交，不知道时刻：既不算留下也不算避开。
    pub late: usize,
    pub late_pnl: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Review {
    pub total: Line,
    pub days: Vec<Line>,
    pub cards: Vec<Line>,
    pub levels: Vec<Line>,
    pub hours: Vec<Line>,
    pub week: Vec<Line>,
    pub leads: Vec<Line>,
    pub cuts: Vec<Cut>,
    pub notes: Vec<String>,
}

const LEADS: [(f64, &str); 8] = [
    (0.0, "撤单后才读到"),
    (0.5, "开场前 30 秒内"),
    (1.0, "开场前 30–60 秒"),
    (3.0, "开场前 1–3 分钟"),
    (10.0, "开场前 3–10 分钟"),
    (60.0, "开场前 10–60 分钟"),
    (360.0, "开场前 1–6 小时"),
    (f64::INFINITY, "开场前 6 小时以上"),
];
const CUTS: [i64; 8] = [20, 30, 60, 90, 120, 180, 300, 600];

/// 归档记录的条数：（日期, 卡）→ 条数。它们都没有成交，只影响挂单数。
pub type Archived = BTreeMap<(String, String), usize>;

pub fn build(rows: &[Arc<Pair>], archived: &Archived, f: &Filter) -> Review {
    let mut total = Tally::default();
    let mut days: BTreeMap<String, Tally> = BTreeMap::new();
    let mut cards: BTreeMap<String, Tally> = BTreeMap::new();
    let mut levels: BTreeMap<(Cents, u128), Tally> = BTreeMap::new();
    let mut hours: BTreeMap<u32, Tally> = BTreeMap::new();
    let mut week: [Tally; 2] = Default::default();
    let mut kept: Vec<&Arc<Pair>> = vec![];
    for p in rows {
        if p.legs().all(|(_, l)| l.state.never_placed() || l.state == LegState::Prepared) {
            continue; // 一张都没真正挂上
        }
        let at = beijing(p.start_ms);
        let day = beijing_day(p.start_ms);
        if !f.keep(p, &day) {
            continue;
        }
        let r = if p.filled_any() { rebate(p) } else { 0.0 };
        for t in [
            &mut total,
            days.entry(day).or_default(),
            cards.entry(p.key.clone()).or_default(),
            levels.entry((p.price, p.shares.0)).or_default(),
            hours.entry(at.hour).or_default(),
            &mut week[on_weekend(p.start_ms) as usize],
        ] {
            t.add(p, r);
        }
        kept.push(p);
    }
    if f.week == Week::All {
        for ((day, key), n) in archived {
            let card = CardId::of_key(key);
            let inside = (f.first.is_empty() || *day >= f.first)
                && (f.last.is_empty() || *day <= f.last)
                && f.cards.is_none_or(|c| card.is_some_and(|k| c.contains(k)));
            if inside {
                total.archived += n;
                days.entry(day.clone()).or_default().archived += n;
                cards.entry(key.clone()).or_default().archived += n;
            }
        }
    }
    let name = |key: &str| CardId::of_key(key).map_or(key.to_string(), |c| c.get().tally_name());
    // 多早成交的：一条记录一个样本
    let mut leads = vec![];
    for (i, (bound, title)) in LEADS.iter().enumerate() {
        let low = if i == 0 { f64::NEG_INFINITY } else { LEADS[i - 1].0 };
        let mut t = Tally::default();
        for p in kept.iter().filter(|p| p.accounted && result_of(p).is_some() && lead_of(p).is_some_and(|l| low <= l && l < *bound)) {
            t.toss(p.slug.clone(), p);
        }
        if !t.pnls.is_empty() {
            leads.push(t.line(title, ""));
        }
    }
    let whole = total.line("全部", "");
    let hour_lines: Vec<Line> = hours.iter().map(|(h, t)| t.line(&format!("{h:02} 时"), &h.to_string())).collect();
    let mut card_lines: Vec<Line> = cards.iter().map(|(k, t)| t.line(&name(k), k)).collect();
    card_lines.sort_by(|a, b| b.records.cmp(&a.records).then(a.name.cmp(&b.name)));
    Review {
        notes: notes(&whole, &hour_lines, &leads),
        days: days.iter().rev().map(|(d, t)| t.line(d, d)).collect(),
        cards: card_lines,
        levels: levels
            .iter()
            .rev()
            .map(|((p, s), t)| {
                t.line(&format!("{p}¢ × {}", crate::util::num::Shares(*s)), &format!("{p}x{}", crate::util::num::Shares(*s)))
            })
            .collect(),
        hours: hour_lines,
        week: vec![week[1].line("周末（周六 0 点到周一 8 点）", "weekend"), week[0].line("工作日", "weekday")],
        leads,
        cuts: cuts(&kept),
        total: whole,
    }
}

/// 如果早一点撤单：看到得早于那个时刻的成交照样有，晚的避开。只算记下了成交时刻的已结算记录。
fn cuts(rows: &[&Arc<Pair>]) -> Vec<Cut> {
    let settled: Vec<(&&Arc<Pair>, Outcome)> =
        rows.iter().filter(|p| p.accounted && lead_of(p).is_some()).filter_map(|p| Some((p, result_of(p)?))).collect();
    CUTS.iter()
        .map(|s| {
            let mut c = Cut { seconds: *s, ..Default::default() };
            for (p, result) in &settled {
                // 自己的撤单：计划的和实际发出的取早的
                let gone = if p.cancel_sent_ms > 0 { p.cancel_ms.min(p.cancel_sent_ms) } else { p.cancel_ms };
                let own = (p.start_ms - gone) as f64 / 1000.0;
                let (mut any, mut late) = (false, false);
                for (side, l) in p.legs().filter(|(_, l)| !l.filled.is_zero()) {
                    let each = (result.pays(side) - p.price.0 as i64) as f64 / 100.0;
                    let whole = l.filled.to_f64_lossy();
                    let seen = if l.fills_seen.is_empty() { vec![(l.fill_ms, l.filled)] } else { l.fills_seen.clone() };
                    let by = |ms: i64| seen.iter().filter(|(at, _)| *at <= ms).map(|x| x.1.to_f64_lossy()).fold(0.0, f64::max).min(whole);
                    // 自己撤单之后才读到的那部分，不知道是什么时候成交的
                    let blind = whole - by(gone);
                    let kept = if *s as f64 <= own { whole } else { by(p.start_ms - s * 1000) };
                    any |= kept > 1e-6;
                    c.pnl += kept * each;
                    if *s as f64 > own {
                        c.avoided += (whole - blind - kept) * each;
                        c.late_pnl += blind * each;
                        late |= blind > 1e-6;
                    }
                }
                c.late += late as usize;
                c.kept += any as usize;
            }
            c
        })
        .collect()
}

/// 数字说明了什么；样本够才说。
fn notes(total: &Line, hours: &[Line], leads: &[Line]) -> Vec<String> {
    const MIN: usize = 5;
    let usd = |x: f64| if x < 0.0 { format!("-${:.2}", -x) } else { format!("+${x:.2}") };
    let side_z = |won: usize, n: usize| (won as f64 - n as f64 / 2.0) / (n as f64 / 4.0).sqrt();
    let mut out = vec![];
    if total.settled == 0 {
        return vec!["这段时间还没有结算的成交".into()];
    }
    if let Some(z) = total.z {
        let gap = usd(total.pnl - total.ev);
        out.push(match z {
            z if z <= -2.0 => format!("实际比五五开的预期差 {gap}（偏离 {z:.1}σ）：不像运气，往下看是哪几张卡、什么钟点、多早成交的"),
            z if z >= 2.0 => format!("实际比五五开的预期多 {gap}（偏离 {z:.1}σ）"),
            z => format!("实际和五五开的预期差 {gap}，偏离 {z:.1}σ，还在运气范围内（±2σ）{}", if total.one < 30 { "；样本少" } else { "" }),
        });
    }
    if total.one >= MIN {
        let (z, rate) = (side_z(total.one_won, total.one), total.one_won as f64 / total.one as f64 * 100.0);
        out.push(format!(
            "只成交一边的 {} 场里，成交那边赢 {} 场（{rate:.0}%），盈亏 {}{}",
            total.one,
            total.one_won,
            usd(total.one_pnl),
            if z <= -2.0 {
                format!("：明显少于一半（{z:.1}σ），吃单的人多半已经知道方向（逆向选择）")
            } else {
                String::new()
            }
        ));
    }
    for h in hours.iter().filter(|h| h.one >= MIN && side_z(h.one_won, h.one) <= -3.0) {
        out.push(format!("北京时间 {} 开始的场次，只成交一边的 {} 场只赢 {} 场：这个钟点常被知道方向的人挑着吃", h.name, h.one, h.one_won));
    }
    let sum = |names: &[usize]| {
        let g: Vec<&Line> = leads.iter().filter(|l| names.iter().any(|i| LEADS[*i].1 == l.name)).collect();
        (g.iter().map(|l| l.settled).sum::<usize>(), g.iter().map(|l| l.pnl).sum::<f64>())
    };
    let ((early_n, early), (late_n, late)) = (sum(&[6, 7]), sum(&[1, 2, 3, 4, 5]));
    if early_n >= MIN && late_n >= MIN && early / (early_n as f64) < late / late_n as f64 - 0.5 {
        out.push(format!("开场前 1 小时以上就成交的 {early_n} 场 {}，1 小时内成交的 {late_n} 场 {}：越早被吃越亏", usd(early), usd(late)));
    }
    out
}

/// 归档表里各日期、各卡的条数（含已清理、只留计数的）。
pub fn archived_counts(c: &Connection) -> rusqlite::Result<Archived> {
    let mut out = kept_counts(c)?;
    let mut q = c.prepare("SELECT json_extract(body,'$.day'), json_extract(body,'$.key'), COUNT(*) FROM archive GROUP BY 1, 2")?;
    let rows = q.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))?;
    for r in rows {
        let (day, key, n) = r?;
        *out.entry((day.unwrap_or_default(), key.unwrap_or_default())).or_default() += n as usize;
    }
    Ok(out)
}

fn kept_counts(c: &Connection) -> rusqlite::Result<Archived> {
    let text: Option<String> =
        c.query_row("SELECT body FROM settings WHERE key=?1", [COUNTS], |r| r.get(0)).map(Some).or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    let v: Value = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let mut out = Archived::new();
    for (k, n) in v.as_object().into_iter().flatten() {
        if let Some((day, key)) = k.split_once('|') {
            out.insert((day.into(), key.into()), n.as_u64().unwrap_or(0) as usize);
        }
    }
    Ok(out)
}

/// 归档的条数：整张表只数一次，之后归档几条加几条。清理明细不改变条数。
#[derive(Default)]
pub struct ArchivedCount(parking_lot::Mutex<Option<Archived>>);

impl ArchivedCount {
    pub fn moved(&self, rows: &[Arc<Pair>]) {
        if let Some(all) = self.0.lock().as_mut() {
            for p in rows {
                *all.entry((p.day.clone(), p.key.clone())).or_default() += 1;
            }
        }
    }
    pub async fn get(&self, store: &Store) -> Archived {
        if let Some(all) = self.0.lock().clone() {
            return all;
        }
        let Ok(Ok(all)) = store.read(archived_counts).await else { return Archived::new() };
        self.0.lock().get_or_insert(all).clone()
    }
}

/// 一次加写锁最多删这么多条：下单前的那次提交不能等它。
const PURGE_STEP: usize = 500;

/// 删掉开场早于 `before` 的归档明细，条数并进累计。归档是按时间先后放进去的，从最早的看起，看到不用删的就停。
pub fn purge_archive(c: &mut Connection, before: i64) -> Result<usize, String> {
    let day = beijing_day(before);
    let mut step = |after: i64| -> rusqlite::Result<(i64, usize)> {
        // 先不加锁地找，找到了再开写事务删
        let rows: Vec<(i64, String, String)> = {
            let mut q = c.prepare_cached(
                "SELECT rowid, json_extract(body,'$.day'), json_extract(body,'$.key') FROM archive WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
            )?;
            let read = |r: &rusqlite::Row| {
                Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get::<_, Option<String>>(2)?.unwrap_or_default()))
            };
            let got = q.query_map((after, PURGE_STEP as i64), read)?.collect::<rusqlite::Result<_>>()?;
            got
        };
        let last = rows.last().map_or(after, |r| r.0);
        let old: Vec<_> = rows.into_iter().filter(|r| r.1 < day).collect();
        if old.is_empty() {
            return Ok((last, 0));
        }
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut counts = kept_counts(&tx)?;
        for (id, day, key) in &old {
            tx.prepare_cached("DELETE FROM archive WHERE rowid=?1")?.execute([id])?;
            *counts.entry((day.clone(), key.clone())).or_default() += 1;
        }
        let v: Value = counts.iter().map(|((d, k), n)| (format!("{d}|{k}"), json!(n))).collect::<serde_json::Map<_, _>>().into();
        tx.execute("INSERT INTO settings VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET body=excluded.body", (COUNTS, v.to_string()))?;
        tx.commit()?;
        Ok((last, old.len()))
    };
    let (mut after, mut total) = (0, 0);
    loop {
        let (last, n) = step(after).map_err(|e| e.to_string())?;
        (after, total) = (last, total + n);
        if n == 0 {
            return Ok(total);
        }
        std::thread::sleep(std::time::Duration::from_millis(5)); // 让写入线程先走
    }
}

/// 今天的汇总，首页用。
#[derive(Clone, Debug, Default, Serialize)]
pub struct Today {
    pub traded_usd: f64,
    pub traded_shares: f64,
    pub pnl: f64,
    pub rebate: f64,
    pub cards: Vec<(String, String, f64)>,
}

/// 一条记录给页面看的样子。
pub fn row(p: &Pair, now: i64) -> Value {
    let leg = |s: Side| {
        p.leg(s).map(|l| {
            json!({"state": l.state.word(), "key": l.state.key(), "id": l.id, "hash": &*l.hash, "filled": l.filled.to_string(), "error": l.error,
                   "refused": l.refused_why, "fill_ms": l.fill_ms})
        })
    };
    json!({
        "slug": &*p.slug, "window": &*p.window, "name": if p.name.is_empty() { &*p.slug } else { p.name.as_str() }, "card": p.key, "level": p.level_no(),
        "price": p.price.to_string(), "shares": p.shares.to_string(), "start": p.start_ms, "end": p.end_ms, "cancel": p.cancel_ms, "expires": p.expires_ms(),
        "phase": p.phase.key(), "up": leg(Side::Up), "down": leg(Side::Down), "created": p.created_ms, "placed": p.placed_ms, "reason": p.reason,
        "accounted": p.accounted, "pnl": p.accounted.then(|| p.pnl.to_string()), "result": p.result.map(|r| r.word()), "v2": p.v2,
        "usd": (p.side_usd() + p.side_usd()).to_string(), "attempt": p.attempt, "stuck": p.stuck(now), "queue": p.queue, "queue_open": p.queue_open,
        "rebate": if p.filled_any() { rebate(p) } else { 0.0 }, "resting": p.resting(now), "active": p.phase == Phase::Active,
    })
}

/// 某天返佣预估。
pub fn rebate_of(rows: &[Arc<Pair>], day: &str) -> f64 {
    rows.iter().filter(|p| p.accounted && p.accounted_day == day).map(|p| rebate(p)).sum()
}

pub fn usd(n: Usd) -> f64 {
    n.to_f64_lossy()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::pair::tests::sample;
    use crate::util::num::Shares;

    const T: i64 = 1_798_048_800_000;

    fn done(slug: &str, start: i64, up: u128, down: u128, result: Outcome) -> Arc<Pair> {
        let mut p = sample(slug, start);
        for (s, n) in [(Side::Up, up), (Side::Down, down)] {
            if n > 0 {
                p.apply_fill(s, 10, n, start - 90_000).unwrap();
            }
        }
        (p.accounted, p.result, p.phase) = (true, Some(result), Phase::Closed);
        p.accounted_day = beijing_day(start);
        p.pnl = p.pnl_at(result);
        Arc::new(p)
    }

    #[test]
    fn money_is_split_into_hedge_and_bet() {
        let rows = vec![
            done("btc-updown-5m-1", T, 10, 0, Outcome::Down),
            done("btc-updown-5m-2", T + 300_000, 10, 10, Outcome::Up),
            done("btc-updown-5m-3", T + 600_000, 10, 4, Outcome::Up),
            Arc::new(sample("btc-updown-5m-4", T)),
        ];
        let r = build(&rows, &Archived::from([(("2026-12-20".into(), "BTC-5M".into()), 7)]), &Filter::default());
        assert_eq!((r.total.records, r.total.windows, r.total.settled, r.total.wins, r.total.losses), (11, 4, 3, 2, 1));
        // −4.90、+0.20、+5.10 − 1.96
        assert!((r.total.pnl - (-4.9 + 0.2 + 5.1 - 1.96)).abs() < 1e-9);
        assert_eq!((r.total.one, r.total.one_won, r.total.both), (2, 1, 2));
        assert!((r.total.both_pnl - (0.2 + 0.08)).abs() < 1e-9, "{}", r.total.both_pnl);
        // 结算了 10 + 20 + 14 = 44 份，每份比 50¢ 便宜 1¢
        assert!((r.total.ev - 0.44).abs() < 1e-9);
        // 返佣：2% × 0.49 × 1/4 × 44 份
        assert!((r.total.rebate - 0.02 * 0.49 * 0.25 * 44.0).abs() < 1e-9);
        assert_eq!((r.days.len(), r.cards[0].records, r.levels.len()), (2, 11, 1));
        // 1 分半之前看到的成交：2 分钟撤单就避开了
        let at = |s: i64| r.cuts.iter().find(|c| c.seconds == s).unwrap().clone();
        assert_eq!((at(60).kept, at(90).kept, at(120).kept), (3, 3, 0));
        assert!((at(120).avoided - r.total.pnl).abs() < 1e-9);
        // 撤单之后才读到的 4 份不知道时刻：单列，不算避开
        let mut p = (*done("btc-updown-5m-9", T, 10, 0, Outcome::Down)).clone();
        let l = p.up.as_mut().unwrap();
        l.fills_seen = vec![(T - 200_000, Shares::whole(6)), (T - 5_000, Shares::whole(10))];
        let c = build(&[Arc::new(p)], &Archived::new(), &Filter::default()).cuts;
        let at = |s: i64| c.iter().find(|c| c.seconds == s).unwrap();
        assert_eq!((at(20).late, at(180).late, at(300).kept), (0, 1, 0));
        assert!((at(180).pnl + 2.94).abs() < 1e-9 && (at(300).avoided + 2.94).abs() < 1e-9 && (at(300).late_pnl + 1.96).abs() < 1e-9);
        // 只看某一天、某张卡
        let f = Filter { first: "2026-12-25".into(), ..Default::default() };
        assert_eq!(build(&rows, &Archived::new(), &f).total.records, 0);
    }

    #[test]
    fn purging_keeps_the_counts() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, body TEXT NOT NULL); CREATE TABLE archive (slug TEXT PRIMARY KEY, body TEXT NOT NULL);").unwrap();
        for i in 0..4 {
            let p = sample(&format!("btc-updown-5m-{i}"), T);
            let body = p.to_json().replace("2026-12-23", if i < 3 { "2026-11-01" } else { "2026-12-23" });
            c.execute("INSERT INTO archive VALUES (?1,?2)", (&*p.slug, body)).unwrap();
        }
        let before = archived_counts(&c).unwrap();
        assert_eq!(purge_archive(&mut c, T - 30 * 86_400_000).unwrap(), 3);
        assert_eq!(archived_counts(&c).unwrap(), before);
        assert_eq!(purge_archive(&mut c, T - 30 * 86_400_000).unwrap(), 0);
    }
}
