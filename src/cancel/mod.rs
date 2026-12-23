//! 撤单：独立运行时上的高优先级调度。
//!
//! 流程：账本按撤单时间排着序 → 提前 2 秒把这一刻要撤的单拼成批 → 精确定时线程到点叫醒 →
//! 先把请求全部写出去，再记账。查询、落盘、下单、控制台都在别的线程，挡不住它。
//! 没撤成的每 2 秒再催，直到签名到期；到期后只核对成交、按 15 秒起翻倍的间隔重试。

pub mod sweep;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::Semaphore;

use crate::engine::{finally, Engine, Seen, State};
use crate::metrics::Stage;
use crate::network::api::{ApiError, ErrKind, Predict, Via, REMOVE_MAX};
use crate::network::conn::Trip;
use crate::network::pacer::{Class, Group};
use crate::order::book::Rid;
use crate::order::pair::{FillNews, LegState, Pair, Phase, Side, RETRY_MAX_MS, SPRINT_MS};
use crate::risk::CARD_HOLD_NEAR_MS;
use crate::util::time::beijing_day;
use sweep::{batches, sweep, Batch, Halt, How, Outcome};

/// 到点撤单同时最多几批。
pub const PARALLEL: usize = 8;
/// 大批收尾同时最多几批。
pub const BULK_WORKERS: usize = 4;
/// 超过这么多张就走分批收尾。
pub const BULK_MIN: usize = 40;
/// 最后关头一次撤单等应答多久。
pub const ANSWER: Duration = Duration::from_secs(4);
const FAR_ANSWER: Duration = Duration::from_secs(12);
/// 提前这么久把批次准备好。
const PREPARE_MS: i64 = 2_000;
/// 离到点只剩这么久时，撤单循环只等着发。
const IMMINENT_MS: i64 = 100;
/// 停止挂单时，离撤单时间还有这么久的可以分批慢慢撤。
const CALM_MS: i64 = 60_000;
/// 没有别的事时，多久看一遍。
const LOOK_MS: i64 = 500;
/// 一批整批被拒这么多次之后，改成一张一张撤。
const REFUSED_MAX: u32 = 2;
/// 没有明确答复的，超过这么多张就整批再发，不逐张去撤：几百张各发一次又慢，又会把这一分钟的额度用光。
const SINGLES_MAX: usize = 8;

pub const ON_TIME: &str = "到时撤单或停止挂单";
pub const ONE_SIDE: &str = "单边未确认或已到撤单时间";

/// 分批撤单的进度和批大小。
pub struct Sweeps {
    size: AtomicUsize,
    size_at: Mutex<i64>,
    bulk: AtomicBool,
    now: Mutex<Option<Progress>>,
    last: Mutex<Option<Progress>>,
    /// 逐张核对同时最多几条。
    gate: Semaphore,
    urgent_gate: Semaphore,
    /// 到点没有一次撤成的单：撤成时补记统计，不能只统计顺利的。
    late: Mutex<HashMap<String, Late>>,
}

#[derive(Clone, Copy, Debug)]
struct Late {
    planned: i64,
    /// 请求已经写出去过（调度误差记过了）。
    written: bool,
}

impl Default for Sweeps {
    fn default() -> Sweeps {
        Sweeps {
            size: AtomicUsize::new(REMOVE_MAX),
            size_at: Mutex::new(0),
            bulk: AtomicBool::new(false),
            now: Mutex::default(),
            last: Mutex::default(),
            gate: Semaphore::new(8),
            urgent_gate: Semaphore::new(32),
            late: Mutex::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Progress {
    pub at: i64,
    pub total: usize,
    pub removed: usize,
    pub noop: usize,
    pub unknown: usize,
    pub missed: usize,
    pub requests: u32,
    pub limited: u32,
    pub seconds: f64,
    pub running: bool,
    pub why: String,
}

impl Sweeps {
    pub fn batch_size(&self) -> usize {
        self.size.load(Ordering::Relaxed)
    }
    /// 一批太大被整批拒绝：之后用小一半的批；一小时后再试大的。
    fn too_big(&self, size: usize, now: i64) {
        let half = (size / 2).max(1);
        if half < self.batch_size() {
            self.size.store(half, Ordering::Relaxed);
            *self.size_at.lock() = now;
            tracing::warn!("一次撤 {size} 张被整批拒绝，之后每批 {half} 张");
        }
    }
    fn refresh(&self, now: i64) {
        let mut at = self.size_at.lock();
        if *at > 0 && now - *at > 3_600_000 {
            *at = 0;
            self.size.store(REMOVE_MAX, Ordering::Relaxed);
        }
    }
    fn progress(&self, o: &Outcome) {
        if let Some(p) = self.now.lock().as_mut() {
            fill(p, o);
        }
    }
    pub fn status(&self) -> (Option<Progress>, Option<Progress>) {
        (self.now.lock().clone(), self.last.lock().clone())
    }
}

fn fill(p: &mut Progress, o: &Outcome) {
    (p.removed, p.noop, p.unknown, p.missed) = (o.removed.len(), o.noop.len(), o.unanswered.len(), o.missed());
    (p.requests, p.limited, p.why) = (o.requests, o.limited, o.errors.last().cloned().unwrap_or_default());
}

// --- 记账 -----------------------------------------------------------------------------------------------------------------

/// 一批撤单的应答写进账本：撤掉的记下离开盘口的时刻，说没有可撤的马上去读它的记录。
fn answered(eng: &Arc<Engine>, v2: bool, removed: &[String], noop: &[String], planned: i64, trip: &Trip) {
    eng.sweeps.note_wire(eng, removed.iter().chain(noop), planned, Some(trip.wire));
    eng.sweeps.note_done(eng, removed.iter().chain(noop), planned, trip.done);
    let now = eng.now();
    let today = beijing_day(now);
    let mut look: Vec<Rid> = vec![];
    let mut name = String::new();
    {
        let mut st = eng.lock();
        let mut touched: Vec<Rid> = vec![];
        for id in removed {
            let Some(rid) = st.book.by_order_id(v2, id) else { continue };
            st.book.touch(rid, |p| {
                let leg = p.legs_mut().map(|(_, l)| l).find(|l| l.id == *id && !l.state.terminal());
                if let Some(leg) = leg {
                    Pair::off_book(leg, now);
                    if p.cancel_done_ms == 0 {
                        p.cancel_done_ms = now;
                    }
                }
            });
            if touched.last() != Some(&rid) {
                touched.push(rid);
            }
        }
        for rid in touched {
            st.asking.remove(&rid);
            st.book.edit(rid, |p| p.bookkeep(now, &today, false));
            if name.is_empty() {
                name = st.book.get(rid).map(|p| p.name.clone()).unwrap_or_default();
            }
        }
        for id in noop {
            if let Some(rid) = st.book.by_order_id(v2, id) {
                if look.last() != Some(&rid) {
                    look.push(rid);
                }
            }
        }
    }
    if !removed.is_empty() {
        let ms = if planned > 0 {
            eng.clock.late_us(planned, trip.done) as f64 / 1000.0
        } else {
            (trip.done - trip.wire).as_secs_f64() * 1000.0
        };
        let note = if planned > 0 { "计划时刻到确认" } else { "发出到确认" };
        eng.latest.lock().cancelled = Some(Seen { at: now, name, ms, note: format!("{note}，{} 张", removed.len()) });
        eng.bells.settle.notify_one();
    }
    for rid in look {
        check_row(eng, rid, true, false);
    }
}

/// 从挂着变成撤单中。返回要撤的订单号，和没有编号、只能按哈希找的单。
fn close(st: &mut State, id: Rid, reason: &str, free: bool, now: i64) -> (bool, Vec<String>, bool) {
    let mut out = (false, vec![], false);
    st.book.edit(id, |p| {
        if p.phase == Phase::Closed {
            return;
        }
        p.phase = Phase::Closing;
        p.reason = reason.to_string();
        p.free |= free;
        for (_, l) in p.legs_mut() {
            if l.state == LegState::Prepared {
                l.state = LegState::NotSent;
            }
        }
        out = (p.v2, p.removable_ids().map(str::to_string).collect(), p.legs().any(|(_, l)| l.nameless()));
        if !out.1.is_empty() && p.cancel_sent_ms == 0 {
            p.cancel_sent_ms = now;
        }
        // 应答回来之前先按没撤成排下一次
        p.retry_ms = p.try_by(now + RETRY_MAX_MS, now);
        if p.legs().all(|(_, l)| l.state.terminal()) {
            p.bookkeep(now, &beijing_day(now), false);
        }
    });
    if !out.1.is_empty() {
        st.asking.insert(id, now);
    }
    out
}

/// 一组要一起撤的单，按协议分开。
#[derive(Default)]
struct Group2 {
    rows: Vec<Rid>,
    v1: Vec<String>,
    v2: Vec<String>,
    /// 有只能按哈希找的单。
    nameless: Vec<Rid>,
}

impl Group2 {
    fn add(&mut self, id: Rid, (v2, ids, nameless): (bool, Vec<String>, bool)) {
        self.rows.push(id);
        if v2 { &mut self.v2 } else { &mut self.v1 }.extend(ids);
        if nameless {
            self.nameless.push(id);
        }
    }
    fn len(&self) -> usize {
        self.v1.len() + self.v2.len()
    }
}

/// 发出一组撤单，等全部应答；应答一到就记账。
async fn send_group(eng: &Arc<Engine>, g: &Group2, how: How) -> Outcome {
    let size = eng.sweeps.batch_size();
    let one = |v2: bool, ids: &Vec<String>| {
        let list = batches(v2, ids.clone(), size, false);
        async move {
            if list.is_empty() {
                Outcome::default()
            } else {
                sweep(eng, v2, list, how).await
            }
        }
    };
    let (a, b) = tokio::join!(one(false, &g.v1), one(true, &g.v2));
    a.merge(b)
}

/// 一组撤完之后：没撤成的排下一次，说不清的逐张核对。
fn after(eng: &Arc<Engine>, rows: &[Rid], out: &Outcome, count: bool) {
    let now = eng.now();
    // 被限流的：额度一恢复就再发，不多等
    let cool = eng.api.pick_key(Group::Cancel).budget.cooling(Group::Cancel);
    let again = cool.filter(|_| out.halt == Halt::Limited).map_or(SPRINT_MS, |c| ((c.0 * 1000.0) as i64 + 10).clamp(20, SPRINT_MS));
    let today = beijing_day(now);
    let unsent: HashSet<&str> = out.left.iter().map(String::as_str).collect();
    let mute = if out.refused { 0 } else { out.failed.len() } + out.unanswered.len();
    let unheard: HashSet<&str> =
        if mute > SINGLES_MAX { out.failed.iter().chain(&out.unanswered).map(String::as_str).collect() } else { HashSet::new() };
    let many = out.removed.len() + out.noop.len() + out.missed() + out.unanswered.len() > BULK_MIN;
    let mut look = vec![];
    for part in rows.chunks(128) {
        let mut st = eng.lock();
        for id in part {
            st.asking.remove(id);
            let mut held = false;
            st.book.edit(*id, |p| {
                if p.accounted {
                    return;
                }
                held = p.removable_ids().any(|i| unsent.contains(i));
                if held && (out.halt == Halt::Refused || out.halt == Halt::Access && out.denied) {
                    p.bulk_refused += 1;
                }
                let deaf = p.removable_ids().any(|i| unheard.contains(i));
                if p.legs().any(|(_, l)| !l.state.terminal()) {
                    p.bookkeep(now, &today, count);
                    if deaf {
                        held = true;
                        p.retry_ms = p.retry_ms.min(now + SPRINT_MS);
                    } else if held && (many || out.halt == Halt::Limited) {
                        // 没发出去的由下一轮分批接着撤
                        p.retry_ms = p.retry_ms.min(now + again);
                    }
                }
            });
            let open = st.book.get(*id).is_some_and(|p| !p.accounted && p.legs().any(|(_, l)| !l.state.terminal()));
            if open && !held {
                look.push(*id);
            }
        }
        parking_lot::MutexGuard::unlock_fair(st);
    }
    if let Some(e) = out.errors.last() {
        eng.note_error(format!("撤单：{e}"));
    }
    for id in look {
        check_row(eng, id, false, false);
    }
    eng.bells.cancel.notify_one();
}

// --- 逐张核对 -------------------------------------------------------------------------------------------------------------

/// 核对一条记录：没有编号的按哈希找、找到就撤；撤掉的读最终成交；都有定论就结清。
/// `gone`：刚被告知已不在盘口，直接读记录。`nameless`：只处理没有编号的那几张（有编号的另有一批在撤）。
pub fn check_row(eng: &Arc<Engine>, id: Rid, gone: bool, nameless: bool) {
    let now = eng.now();
    let (sprint, beside) = {
        let mut st = eng.lock();
        let sprint = st.book.get(id).is_some_and(|p| p.in_sprint(now));
        let beside = st.busy.contains_key(&id);
        if let Some(again) = st.busy.get_mut(&id) {
            *again = true;
            // 到点了还没有订单号：不等前面那次普通核对（最长十几秒），旁边另起一路直接按哈希撤
            if !(nameless && sprint) {
                return;
            }
        } else {
            st.busy.insert(id, false);
        }
        (sprint, beside)
    };
    let me = eng.clone();
    let on = if sprint { &eng.urgent } else { &eng.core };
    eng.spawn(on, "核对订单", async move {
        let done = finally({
            let me = me.clone();
            move || if beside { me.bells.cancel.notify_one() } else { checked(&me, id) }
        });
        let gate = if sprint { &me.sweeps.urgent_gate } else { &me.sweeps.gate };
        let _turn = gate.acquire().await;
        let error = tokio::select! {
            r = pass(&me, id, gone, nameless) => r.err(),
            _ = me.until_finished() => None,
        };
        drop(done);
        if let Some(e) = error {
            me.note_error(format!("核对订单：{e}"));
        }
    });
}

/// 一条核对完了（或者中途崩溃了）：排下一次，让出位置。
fn checked(eng: &Engine, id: Rid) {
    let (now, today) = (eng.now(), beijing_day(eng.now()));
    let mut st = eng.lock();
    let again = st.busy.remove(&id).unwrap_or(false);
    st.book.edit(id, |p| {
        if !p.accounted {
            p.bookkeep(now, &today, false);
            if again {
                p.retry_ms = now;
            }
        }
    });
    drop(st);
    eng.bells.cancel.notify_one();
    eng.bells.scan.notify_one(); // 结清了的档位可以重新挂
}

async fn pass(eng: &Arc<Engine>, id: Rid, gone: bool, nameless: bool) -> Result<(), ApiError> {
    let row = || eng.lock().book.get(id).cloned();
    let Some(p) = row() else { return Ok(()) };
    if p.finals_only(eng.now()) {
        // 只剩最终成交数要读：两边一起读
        let waiting: Vec<Side> = p.legs().filter(|(_, l)| l.state == LegState::Removed).map(|(s, _)| s).collect();
        let reads = waiting.iter().map(|s| read_leg(eng, id, *s, Via::Bulk, Class::Low));
        return futures_util::future::join_all(reads).await.into_iter().collect::<Result<Vec<_>, _>>().map(drop);
    }
    let mut missed = None;
    // 有编号的先撤，按哈希找的其次，只差最终成交数的最后
    let mut sides: Vec<Side> = p.legs().map(|(s, _)| s).collect();
    sides.sort_by_key(|s| p.leg(*s).map(|l| (l.state == LegState::Removed, l.id.is_empty())));
    for side in sides {
        let Some(p) = row() else { return Ok(()) };
        let Some(leg) = p.leg(side).cloned() else { continue };
        if leg.state.never_placed() || leg.state == LegState::Final || nameless && !leg.id.is_empty() {
            continue;
        }
        let now = eng.now();
        let late = !p.gave_up(now);
        if leg.state == LegState::Removed {
            if now >= p.final_read_ms(&leg, now) {
                let (via, class) = if late { (Via::Bulk, Class::Low) } else { (Via::Scan, Class::Normal) };
                if let Err(e) = read_leg(eng, id, side, via, class).await {
                    missed.get_or_insert(e);
                    continue;
                }
            }
            if row().and_then(|p| p.leg(side).map(|l| l.state)) != Some(LegState::Open) {
                continue;
            }
        }
        if let Err(e) = withdraw_leg(eng, id, side, gone).await {
            missed.get_or_insert(e);
        }
    }
    missed.map_or(Ok(()), Err)
}

/// 撤一张单，再确认它的结果。
async fn withdraw_leg(eng: &Arc<Engine>, id: Rid, side: Side, gone: bool) -> Result<(), ApiError> {
    let row = || eng.lock().book.get(id).cloned();
    let Some(p) = row() else { return Ok(()) };
    let Some(leg) = p.leg(side).cloned() else { return Ok(()) };
    let sprint = p.in_sprint(eng.now());
    let key = eng.api.pick_key(Group::Cancel).clone();
    if leg.id.is_empty() {
        if sprint {
            // 还不知道编号：直接按哈希撤，省一次往返。Predict 不认识这张单时会拒绝，再去查
            match eng.api.remove_by_hash(&key, p.v2, leg.ask_hash(), ANSWER).await {
                Ok((said, trip)) if said.removed.iter().any(|h| h.eq_ignore_ascii_case(leg.ask_hash())) => {
                    eng.sweeps.note_wire(eng, std::iter::once(&leg.hash.to_string()), 0, Some(trip.wire));
                    off_book(eng, id, side);
                    return Ok(());
                }
                Err(e) if e.unprocessed() => return Err(e),
                _ => {}
            }
        }
        read_leg(eng, id, side, Via::Cancel, Class::Urgent).await?;
        match row().and_then(|p| p.leg(side).cloned()) {
            Some(l) if !l.id.is_empty() && !l.state.terminal() => return Box::pin(withdraw_leg(eng, id, side, false)).await,
            _ => return Ok(()),
        }
    }
    if !gone {
        eng.lock().book.edit(id, |p| {
            if p.cancel_sent_ms == 0 {
                p.cancel_sent_ms = eng.now();
            }
        });
        let body = Predict::remove_body(p.v2, std::slice::from_ref(&leg.id));
        let wait = if sprint { ANSWER } else { FAR_ANSWER };
        let answer = eng.api.remove(&key, p.v2, body, wait, 0).await;
        let wire = answer.as_ref().map_or_else(|e| e.wire, |(_, trip)| Some(trip.wire));
        eng.sweeps.note_wire(eng, std::iter::once(&leg.id), 0, wire);
        let (said, _) = answer?;
        if said.removed.contains(&leg.id) {
            off_book(eng, id, side);
            return Ok(());
        }
    }
    // 没说撤掉（已经结束、还不能撤、待确认）：看它的记录现在怎么说
    read_leg(eng, id, side, Via::Cancel, Class::Urgent).await.map(drop)
}

fn off_book(eng: &Engine, id: Rid, side: Side) {
    let now = eng.now();
    let marks = eng.lock().book.edit(id, |p| {
        if p.cancel_done_ms == 0 {
            p.cancel_done_ms = now;
        }
        let leg = p.leg_mut(side)?;
        if !leg.state.terminal() {
            Pair::off_book(leg, now);
        }
        Some(marks_of(leg))
    });
    if let Some(Some(marks)) = marks {
        eng.sweeps.note_done(eng, marks.iter(), 0, Instant::now());
    }
}

/// 统计里认一张单用的记号：订单号，还没有时用哈希。
fn marks_of(l: &crate::order::pair::Leg) -> Vec<String> {
    [l.id.clone(), l.hash.to_string()].into_iter().filter(|m| !m.is_empty()).collect()
}

/// 读一张单的记录并记账。
pub async fn read_leg(eng: &Arc<Engine>, id: Rid, side: Side, via: Via, class: Class) -> Result<FillNews, ApiError> {
    let Some((v2, hash)) = eng.lock().book.get(id).and_then(|p| p.leg(side).map(|l| (p.v2, l.ask_hash().to_string()))) else {
        return Ok(FillNews::default());
    };
    let row = eng.api.order(v2, &hash, via, class).await?;
    let (now, today) = (eng.now(), beijing_day(eng.now()));
    let mut gone = vec![];
    let news = {
        let mut st = eng.lock();
        let news = st.book.edit(id, |p| {
            let news = p.absorb(side, row.as_ref(), now, &today);
            gone = p.leg(side).filter(|l| l.state.terminal()).map(marks_of).unwrap_or_default();
            news
        });
        if let Some(Ok(n)) = &news {
            if n.cost > crate::util::num::Usd::ZERO {
                st.gate.note_spent(now, n.cost);
            }
        }
        news
    };
    eng.sweeps.note_done(eng, gone.iter(), 0, Instant::now());
    match news {
        Some(Ok(n)) => {
            eng.learned(id, n);
            Ok(n)
        }
        Some(Err(why)) => Err(ApiError::new(ErrKind::Unknown, why)),
        None => Ok(FillNews::default()),
    }
}

// --- 主动撤单 -------------------------------------------------------------------------------------------------------------

impl Engine {
    /// 撤下一批记录，等到都有应答。`free`：不是场次自己的问题，不计失败次数。
    pub async fn withdraw(self: &Arc<Self>, rows: Vec<Rid>, reason: &str, free: bool, deadline: Option<Duration>) -> Outcome {
        self.withdraw_from(|_| rows, reason, free, deadline).await
    }

    /// 同上；`pick` 在同一次加锁里先改状态（比如记下暂停）再选出要撤的，撤单循环就不会把同一批又撤一遍。
    /// 调用时马上生效并开始撤，返回的 future 只是等结果：不等也照撤。
    pub fn withdraw_from(
        self: &Arc<Self>,
        pick: impl FnOnce(&mut State) -> Vec<Rid>,
        reason: &str,
        free: bool,
        deadline: Option<Duration>,
    ) -> impl std::future::Future<Output = Outcome> + Send + 'static {
        let me = self.clone();
        let mut g = Group2::default();
        // 另一路正在撤、还没有应答的：不重复发，等它的结果
        let mut riding: Vec<(Rid, Vec<String>)> = vec![];
        {
            let mut guard = self.lock();
            let st = &mut *guard;
            let now = self.now();
            for id in pick(st) {
                if st.placing.contains(&id) {
                    continue; // 应答还没到：由下单那一路撤
                }
                if st.asking.get(&id).is_some_and(|t| now - t < FAR_ANSWER.as_millis() as i64) {
                    riding.extend(st.book.get(id).map(|p| (id, p.removable_ids().map(str::to_string).collect())));
                    st.book.edit(id, |p| p.free |= free);
                    continue;
                }
                let got = close(st, id, reason, free, now);
                g.add(id, got);
            }
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.spawn(&self.urgent, "撤单", async move {
            for id in &g.nameless {
                check_row(&me, *id, false, true);
            }
            let sprint = me.lock().book.next_cancel().is_some_and(|t| t <= me.now());
            let patient = g.len() > BULK_MIN;
            let how = How {
                deadline: deadline.map(|d| Instant::now() + d),
                answer: if sprint { ANSWER } else { FAR_ANSWER },
                ..if patient { How::patient() } else { How::on_time(0) }
            };
            let mut out = track(&me, g.len(), send_group(&me, &g, how)).await;
            after(&me, &g.rows, &out, true);
            if !riding.is_empty() {
                out = out.merge(ride(&me, riding, how.deadline).await);
            }
            let _ = tx.send(out);
        });
        async move { rx.await.unwrap_or_default() }
    }

    /// 没有编号、可能还挂着的单数：（下单结果未知的, 这一刻还在发送、应答没回来的）。
    pub fn unknown_orders(&self) -> (usize, usize) {
        let now = self.now();
        let count = |p: &Pair| p.legs().filter(|(_, l)| l.nameless()).count();
        let found = self.pick_working(|st, id, p| {
            (p.phase != Phase::Closed && now < p.rest_until()).then(|| if st.placing.contains(&id) { (0, count(p)) } else { (count(p), 0) })
        });
        found.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }
}

/// 等另一路正在撤的那几条出结果。
async fn ride(eng: &Arc<Engine>, rows: Vec<(Rid, Vec<String>)>, deadline: Option<Instant>) -> Outcome {
    let until = deadline.unwrap_or_else(|| Instant::now() + FAR_ANSWER);
    while Instant::now() < until && !eng.finished() {
        let waiting = {
            let st = eng.lock();
            rows.iter().any(|(id, _)| st.asking.contains_key(id))
        };
        if !waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut out = Outcome::default();
    let st = eng.lock();
    for (id, ids) in rows {
        for order in ids {
            // 记录没了就是已经结清
            let state = st.book.get(id).and_then(|p| p.legs().find(|(_, l)| l.id == order).map(|(_, l)| l.state));
            match state {
                Some(LegState::Removed) | None => out.removed.push(order),
                Some(s) if s.terminal() => out.noop.push(order),
                Some(_) => out.unanswered.push(order),
            }
        }
    }
    out
}

async fn track(eng: &Arc<Engine>, total: usize, f: impl std::future::Future<Output = Outcome>) -> Outcome {
    let show = total > BULK_MIN;
    if show {
        *eng.sweeps.now.lock() = Some(Progress { at: eng.now(), total, running: true, ..Default::default() });
    }
    let out = f.await;
    if show {
        let mut p = Progress { at: eng.now(), total, seconds: out.took.as_secs_f64(), ..Default::default() };
        fill(&mut p, &out);
        *eng.sweeps.last.lock() = Some(p);
        *eng.sweeps.now.lock() = None;
    }
    out
}

// --- 撤单循环 -------------------------------------------------------------------------------------------------------------

/// 提前准备好的一刻：到点只管发。
struct Ready {
    at: i64,
    rev: u64,
    rows: Vec<Rid>,
    v1: Vec<Batch>,
    v2: Vec<Batch>,
}

fn prepare(eng: &Arc<Engine>, at: i64, rev: u64) -> Ready {
    let rows: Vec<(Rid, Arc<Pair>)> = {
        let st = eng.lock();
        st.book
            .cancel_due(at)
            .into_iter()
            .filter(|id| !st.placing.contains(id))
            .filter_map(|id| st.book.get(id).map(|p| (id, p.clone())))
            .collect()
    };
    let (mut v1, mut v2) = (vec![], vec![]);
    for (_, p) in &rows {
        if p.v2 { &mut v2 } else { &mut v1 }.extend(p.removable_ids().map(str::to_string));
    }
    let size = eng.sweeps.batch_size();
    Ready { at, rev, rows: rows.into_iter().map(|r| r.0).collect(), v1: batches(false, v1, size, true), v2: batches(true, v2, size, true) }
}

/// 到点：先把请求全部写出去，再记账。
async fn fire(eng: &Arc<Engine>, r: Ready) {
    let mut jobs = vec![];
    for (v2, list) in [(false, r.v1), (true, r.v2)] {
        if !list.is_empty() {
            let me = eng.clone();
            jobs.push(eng.urgent.spawn(async move { sweep(&me, v2, list, How::on_time(r.at)).await }));
        }
    }
    // 让请求和连接任务先跑：写进套接字之后再做下面的事
    for _ in 0..3 {
        tokio::task::yield_now().await;
    }
    let now = eng.now();
    let (mut nameless, mut unnamed) = (vec![], vec![]);
    {
        let mut st = eng.lock();
        for id in &r.rows {
            if close(&mut st, *id, ON_TIME, true, now).2 {
                nameless.push(*id);
                unnamed.extend(st.book.get(*id).map(|p| nameless_hashes(p)).unwrap_or_default());
            }
        }
    }
    eng.sweeps.note_wire(eng, unnamed.iter(), r.at, None);
    for id in nameless {
        check_row(eng, id, false, true);
    }
    let (me, rows) = (eng.clone(), r.rows);
    eng.spawn(&eng.urgent, "到点撤单", async move {
        let mut out = Outcome::default();
        for j in jobs {
            out = out.merge(j.await.unwrap_or_default());
        }
        after(&me, &rows, &out, true);
    });
}

/// 没有订单号的那几张的哈希。
fn nameless_hashes(p: &Pair) -> Vec<String> {
    p.legs().filter(|(_, l)| l.nameless()).map(|(_, l)| l.hash.to_string()).collect()
}

/// 这一刻要做的全部撤单：到点的、停止挂单的、单卡止损的、上次没撤成的。只安排任务，不等网络。
/// `seen`：上一轮是什么时候看的；撤单时间在那之后的才算调度误差（重启后补撤的不算）。
fn turn(eng: &Arc<Engine>, seen: i64) {
    let live = eng.live();
    let now = eng.now();
    let mut planned = 0;
    let (mut due, mut portion, mut sprint, mut bulk, mut single) =
        (Group2::default(), Group2::default(), Group2::default(), Group2::default(), vec![]);
    // 分批收尾同时只跑一个；这一轮要用时才占
    let mut lane = None;
    let (mut missed, mut unnamed): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let unheard: Vec<Rid>;
    {
        let mut guard = eng.lock();
        let st = &mut *guard;
        let withdraw = eng.judge(st, &live, |j| j.withdrawing());
        let mut rows = if withdraw.is_some() { st.book.active().map(|(id, _)| id).collect() } else { st.book.cancel_due(now) };
        rows.retain(|id| !st.placing.contains(id));
        if withdraw.is_some() && rows.len() * 2 > BULK_MIN {
            // 停止挂单时单子很多：快到点的马上撤，其余分批撤（等冷却、超时重试）
            let (near, calm): (Vec<Rid>, Vec<Rid>) =
                rows.into_iter().partition(|id| st.book.get(*id).is_none_or(|p| p.cancel_ms - now < CALM_MS));
            rows = near;
            if !calm.is_empty() && *lane.get_or_insert_with(|| !eng.sweeps.bulk.swap(true, Ordering::AcqRel)) {
                for id in calm {
                    st.bulk.insert(id);
                    let got = close(st, id, ON_TIME, true, now);
                    bulk.add(id, got);
                }
            }
        }
        if withdraw.is_none() {
            planned = rows.iter().filter_map(|id| st.book.get(*id)).map(|p| p.cancel_ms).filter(|t| *t > seen).min().unwrap_or(0);
        }
        for id in rows {
            let got = close(st, id, ON_TIME, true, now);
            if got.2 && planned > 0 {
                unnamed.extend(st.book.get(id).map(|p| nameless_hashes(p)).unwrap_or_default());
            }
            due.add(id, got);
        }
        // 单卡止损：近的先撤，一次一轮的量，不挡别的卡到点
        if !st.gate.card_stops_until().is_empty() {
            let until = st.gate.card_stops_until().clone();
            let stopped: Vec<(Rid, String)> = st
                .book
                .active()
                .filter(|(id, p)| !st.placing.contains(id) && p.card.and_then(|c| until.get(&c)).is_some_and(|t| p.start_ms < *t))
                .take(BULK_WORKERS * REMOVE_MAX / 2)
                .map(|(id, p)| (id, p.card.map(|c| eng.judge(st, &live, |j| j.card_stop_text(c))).unwrap_or_default()))
                .collect();
            for (id, why) in stopped {
                let got = close(st, id, &why, true, now);
                portion.add(id, got);
            }
        }
        // 上次没撤成的、待核对的
        let (mut heavy, mut rush) = (vec![], vec![]);
        let hurry = &mut rush;
        for id in st.book.retry_due(now) {
            if st.placing.contains(&id) {
                continue;
            }
            let Some(p) = st.book.get(id).cloned() else { continue };
            let ids: Vec<String> = p.removable_ids().map(str::to_string).collect();
            if now >= p.expires_ms() {
                missed.extend(p.legs().filter(|(_, l)| l.state.out()).flat_map(|(_, l)| marks_of(l)));
            }
            if p.in_sprint(now) && !ids.is_empty() && p.bulk_refused < REFUSED_MAX {
                if st.asking.get(&id).is_some_and(|t| now - t < SPRINT_MS) {
                    st.book.touch(id, |p| p.retry_ms = now + 200);
                    continue;
                }
                st.asking.insert(id, now);
                st.book.touch(id, |p| p.retry_ms = now + SPRINT_MS);
                sprint.add(id, (p.v2, ids, p.legs().any(|(_, l)| l.nameless())));
                continue;
            }
            if now < p.finals_wait(now) {
                let at = p.finals_wait(now);
                st.book.touch(id, |p| p.retry_ms = at);
                continue;
            }
            if st.busy.contains_key(&id) || st.bulk.contains(&id) {
                // 还在排队核对：不重复安排；到点了还没有订单号的例外
                st.book.touch(id, |p| p.retry_ms = p.try_by(now + RETRY_MAX_MS, now));
                if p.in_sprint(now) && p.legs().any(|(_, l)| l.nameless()) {
                    hurry.push(id);
                }
                continue;
            }
            if !ids.is_empty() && p.bulk_refused < REFUSED_MAX {
                heavy.push((id, p.v2, ids));
            } else {
                single.push(id);
            }
        }
        if heavy.iter().map(|h| h.2.len()).sum::<usize>() > BULK_MIN {
            if !*lane.get_or_insert_with(|| !eng.sweeps.bulk.swap(true, Ordering::AcqRel)) {
                for (id, ..) in heavy {
                    st.book.touch(id, |p| p.retry_ms = p.try_by(now + SPRINT_MS, now));
                }
            } else {
                for (id, v2, ids) in heavy {
                    st.bulk.insert(id);
                    st.book.touch(id, |p| p.retry_ms = p.try_by(now + RETRY_MAX_MS, now));
                    bulk.add(id, (v2, ids, false));
                }
            }
        } else {
            single.extend(heavy.into_iter().map(|h| h.0));
        }
        for id in &single {
            st.book.edit(*id, |p| p.bookkeep(now, &beijing_day(now), true));
        }
        unheard = rush;
    }
    for id in unheard {
        check_row(eng, id, false, true);
    }
    if !unnamed.is_empty() {
        eng.sweeps.note_wire(eng, unnamed.iter(), planned, None);
    }
    if !missed.is_empty() {
        let n = eng.sweeps.note_missed(eng, &missed);
        if n > 0 {
            eng.notes.tell("cancel:missed", format!("⚠️ {n} 张单一直没能撤掉，签名已经到期、自动失效。开场前这段时间它们可能成交过，正在核对。看“延迟监控”和“接口额度”页找原因"));
        }
    }
    launch(eng, due, How::on_time(planned));
    launch(eng, portion, How { answer: FAR_ANSWER, ..How::on_time(0) });
    launch(eng, sprint, How::on_time(0));
    if bulk.rows.is_empty() {
        if lane == Some(true) {
            eng.sweeps.bulk.store(false, Ordering::Release);
        }
    } else {
        for id in &bulk.nameless {
            check_row(eng, *id, false, true);
        }
        let me = eng.clone();
        eng.spawn(&eng.urgent, "分批收尾", async move {
            let done = finally({
                let (me, rows) = (me.clone(), bulk.rows.clone());
                move || {
                    let mut st = me.lock();
                    st.bulk.retain(|id| !rows.contains(id));
                    drop(st);
                    me.sweeps.bulk.store(false, Ordering::Release);
                }
            });
            let out = track(&me, bulk.len(), send_group(&me, &bulk, How::patient())).await;
            drop(done);
            after(&me, &bulk.rows, &out, true);
        });
    }
    for id in single {
        check_row(eng, id, false, false);
    }
}

fn launch(eng: &Arc<Engine>, g: Group2, how: How) {
    for id in &g.nameless {
        check_row(eng, *id, false, true);
    }
    if g.len() == 0 {
        return;
    }
    let me = eng.clone();
    eng.spawn(&eng.urgent, "撤单", async move {
        let out = track(&me, g.len(), send_group(&me, &g, how)).await;
        after(&me, &g.rows, &out, true);
    });
}

/// 撤单循环，跑在自己的运行时上。
pub async fn run(eng: Arc<Engine>) {
    let rev = eng.lock().book.cancel_rev();
    let mut ready: Option<Ready> = None;
    let (mut reserved_at, mut seen) = (0, i64::MAX);
    while !eng.finished() {
        let now = eng.now();
        eng.pulse.cancel.store(now, Ordering::Relaxed);
        // 马上到点、批次也备好了：别的事都等发完再做，免得正好占着手
        let imminent = ready.as_ref().is_some_and(|x| (0..IMMINENT_MS).contains(&(x.at - now)) && x.rev == rev.load(Ordering::Acquire));
        if !imminent {
            turn(&eng, seen);
            seen = now;
            eng.sweeps.refresh(now);
            if now - reserved_at >= 1_000 {
                reserved_at = now;
                reserve(&eng, now);
            }
        }
        // 已经过点还在账上的（下单请求还没应答完）由下单那一路收尾，这里只看之后的
        let (cancel_at, retry_at) = {
            let st = eng.lock();
            (st.book.next_cancel_after(now), st.book.next_retry())
        };
        let look = |t: Option<i64>| t.map_or(now + LOOK_MS, |t| if t <= now { now + 20 } else { t }).min(now + LOOK_MS);
        let wake = look(retry_at);
        match cancel_at {
            Some(at) if at - now <= PREPARE_MS => {
                let r = rev.load(Ordering::Acquire);
                if ready.as_ref().is_none_or(|x| x.at != at || x.rev != r) {
                    ready = Some(prepare(&eng, at, r));
                }
                eng.timer.arm(Some(eng.clock.instant_at(at * 1000)));
                tokio::select! {
                    biased;
                    fired = eng.timer.fired() => {
                        let due = eng.clock.now_us() + 1_000 >= at * 1000;
                        if let Some(r) = ready.take().filter(|x| due && x.at == at && x.rev == rev.load(Ordering::Acquire)) {
                            eng.metrics.record_us(Stage::CancelTimer, eng.clock.late_us(at, fired));
                            fire(&eng, r).await;
                        }
                    }
                    _ = eng.bells.cancel.notified() => {}
                    _ = eng.clock.sleep_ms(wake - now) => {}
                    _ = eng.until_finished() => return,
                }
            }
            next => {
                eng.timer.arm(None);
                let until = next.map_or(wake, |t| (t - PREPARE_MS).min(wake));
                tokio::select! {
                    _ = eng.bells.cancel.notified() => {}
                    _ = eng.clock.sleep_ms((until - now).max(1)) => {}
                    _ = eng.until_finished() => return,
                }
            }
        }
    }
}

/// 给撤单留出额度：接下来一分半里到点的，和随时可能要的“全部撤掉”，取大的。
fn reserve(eng: &Engine, now: i64) {
    let (orders, all, soon) = {
        let st = eng.lock();
        let due = st.book.cancel_due(now + 90_000);
        let orders: usize = due.iter().filter_map(|id| st.book.get(*id)).map(|p| p.removable_ids().count()).sum();
        // 已经到点、还在催的一样要留额度、要优先
        let late: usize = st.book.sprinting(now).map(|p| p.removable_ids().count()).sum();
        (orders + late, st.book.active_count() * 2, late > 0 || st.book.next_cancel().is_some_and(|t| t <= now + 5_000))
    };
    // 每批可能要催两三次，再加逐张核对的余量
    let requests = (orders.div_ceil(REMOVE_MAX) * 3 + 10).max(all.div_ceil(REMOVE_MAX) + 5).min(150) as u32;
    for k in eng.api.keys() {
        k.budget.set_cancel_reserve(requests, soon);
    }
}

/// 股票卡暂停：撤掉它一小时内开场的挂单。
pub fn withdraw_held(eng: &Arc<Engine>, card: crate::market::CardId, why: &str) {
    let now = eng.now();
    let mut g = Group2::default();
    {
        let mut st = eng.lock();
        let rows: Vec<Rid> = st
            .book
            .active()
            .filter(|(id, p)| p.card == Some(card) && p.start_ms - now <= CARD_HOLD_NEAR_MS && !st.placing.contains(id))
            .map(|(id, _)| id)
            .collect();
        for id in rows {
            let got = close(&mut st, id, why, true, now);
            g.add(id, got);
        }
    }
    launch(eng, g, How { answer: FAR_ANSWER, ..How::on_time(0) });
}
