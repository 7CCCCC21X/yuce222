//! 撤单：独立运行时上的高优先级调度。
//!
//! 流程：账本按撤单时间排着序 → 提前 2 秒把这一刻要撤的单拼成批 → 精确定时线程到点叫醒 →
//! 先把请求全部写出去，再记账。查询、落盘、下单、控制台都在别的线程，挡不住它。
//! 没撤成的每 2 秒再催，直到签名到期；到期后只核对成交、按 15 秒起翻倍的间隔重试。

pub mod sweep;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::Semaphore;

use crate::engine::{Engine, Seen, State};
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
/// 没有别的事时，多久看一遍。
const LOOK_MS: i64 = 500;
/// 一批整批被拒这么多次之后，改成一张一张撤。
const REFUSED_MAX: u32 = 2;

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
fn answered(eng: &Arc<Engine>, removed: &[String], noop: &[String], planned: i64, trip: &Trip) {
    Sweeps::note_drift(eng, planned, trip);
    let now = eng.now();
    let today = beijing_day(now);
    let mut look: Vec<Rid> = vec![];
    let mut name = String::new();
    {
        let mut st = eng.lock();
        let mut touched: Vec<Rid> = vec![];
        for id in removed {
            let Some(rid) = st.book.by_order_id(id) else { continue };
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
            if let Some(rid) = st.book.by_order_id(id) {
                if look.last() != Some(&rid) {
                    look.push(rid);
                }
            }
        }
    }
    if !removed.is_empty() {
        let ms = if planned > 0 {
            eng.clock.at(trip.done) as f64 / 1000.0 - planned as f64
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
    let today = beijing_day(now);
    let unsent: HashSet<&str> = out.left.iter().map(String::as_str).collect();
    let many = out.removed.len() + out.noop.len() + out.missed() + out.unanswered.len() > BULK_MIN;
    let mut look = vec![];
    {
        let mut st = eng.lock();
        for id in rows {
            st.asking.remove(id);
            let mut held = false;
            st.book.edit(*id, |p| {
                if p.accounted {
                    return;
                }
                held = p.removable_ids().any(|i| unsent.contains(i));
                if held && out.halt == Halt::Refused {
                    p.bulk_refused += 1;
                }
                if p.legs().any(|(_, l)| !l.state.terminal()) {
                    p.bookkeep(now, &today, count);
                    if held && (many || out.halt == Halt::Limited) {
                        // 没发出去的由下一轮分批接着撤
                        p.retry_ms = p.retry_ms.min(now + SPRINT_MS);
                    }
                }
            });
            let open = st.book.get(*id).is_some_and(|p| !p.accounted && p.legs().any(|(_, l)| !l.state.terminal()));
            if open && !held {
                look.push(*id);
            }
        }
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
    {
        let mut st = eng.lock();
        if let Some(again) = st.busy.get_mut(&id) {
            *again = true;
            return;
        }
        st.busy.insert(id, false);
    }
    let me = eng.clone();
    let sprint = eng.lock().book.get(id).is_some_and(|p| p.in_sprint(now));
    let on = if sprint { &eng.urgent } else { &eng.core };
    eng.spawn(on, "核对订单", async move {
        let gate = if sprint { &me.sweeps.urgent_gate } else { &me.sweeps.gate };
        let _turn = gate.acquire().await;
        let error = tokio::select! {
            r = pass(&me, id, gone, nameless) => r.err(),
            _ = me.stopped() => None,
        };
        let (now, today) = (me.now(), beijing_day(me.now()));
        let mut st = me.lock();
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
        me.bells.cancel.notify_one();
        me.bells.scan.notify_one(); // 结清了的档位可以重新挂
        if let Some(e) = error {
            me.note_error(format!("核对订单：{e}"));
        }
    });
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
                Ok((said, _)) if said.removed.iter().any(|h| h.eq_ignore_ascii_case(leg.ask_hash())) => {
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
        let (said, _) = eng.api.remove(&key, p.v2, body, Class::Urgent, wait).await?;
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
    eng.lock().book.edit(id, |p| {
        if let Some(leg) = p.leg_mut(side).filter(|l| !l.state.terminal()) {
            Pair::off_book(leg, now);
        }
        if p.cancel_done_ms == 0 {
            p.cancel_done_ms = now;
        }
    });
}

/// 读一张单的记录并记账。
pub async fn read_leg(eng: &Arc<Engine>, id: Rid, side: Side, via: Via, class: Class) -> Result<FillNews, ApiError> {
    let Some((v2, hash)) = eng.lock().book.get(id).and_then(|p| p.leg(side).map(|l| (p.v2, l.ask_hash().to_string()))) else {
        return Ok(FillNews::default());
    };
    let row = eng.api.order(v2, &hash, via, class).await?;
    let (now, today) = (eng.now(), beijing_day(eng.now()));
    let news = {
        let mut st = eng.lock();
        let news = st.book.edit(id, |p| p.absorb(side, row.as_ref(), now, &today));
        if let Some(Ok(n)) = &news {
            if n.cost > crate::util::num::Usd::ZERO {
                st.gate.note_spent(now, n.cost);
            }
        }
        news
    };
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
        let (me, reason) = (self.clone(), reason.to_string());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.spawn(&self.urgent, "撤单", async move {
            let now = me.now();
            let mut g = Group2::default();
            {
                let mut st = me.lock();
                for id in rows {
                    if st.placing.contains(&id) {
                        continue; // 应答还没到：由下单那一路撤
                    }
                    let got = close(&mut st, id, &reason, free, now);
                    g.add(id, got);
                }
            }
            for id in &g.nameless {
                check_row(&me, *id, false, true);
            }
            let sprint = me.lock().book.next_cancel().is_some_and(|t| t <= now);
            let patient = g.len() > BULK_MIN;
            let how = How {
                deadline: deadline.map(|d| Instant::now() + d),
                answer: if sprint { ANSWER } else { FAR_ANSWER },
                ..if patient { How::patient() } else { How::on_time(0) }
            };
            let out = track(&me, g.len(), send_group(&me, &g, how)).await;
            after(&me, &g.rows, &out, true);
            let _ = tx.send(out);
        });
        rx.await.unwrap_or_default()
    }

    /// 没有编号、可能还挂着的单数。
    pub fn unknown_orders(&self) -> usize {
        let now = self.now();
        let st = self.lock();
        st.book
            .working()
            .filter(|(_, p)| p.phase != Phase::Closed && now < p.rest_until())
            .map(|(_, p)| p.legs().filter(|(_, l)| l.nameless()).count())
            .sum()
    }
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
    let mut nameless = vec![];
    {
        let mut st = eng.lock();
        for id in &r.rows {
            if close(&mut st, *id, ON_TIME, true, now).2 {
                nameless.push(*id);
            }
        }
    }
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

/// 这一刻要做的全部撤单：到点的、停止挂单的、单卡止损的、上次没撤成的。只安排任务，不等网络。
/// `seen`：上一轮是什么时候看的；撤单时间在那之后的才算调度误差（重启后补撤的不算）。
fn turn(eng: &Arc<Engine>, seen: i64) {
    let live = eng.live();
    let now = eng.now();
    let mut planned = 0;
    let (mut due, mut portion, mut sprint, mut bulk, mut single) =
        (Group2::default(), Group2::default(), Group2::default(), Group2::default(), vec![]);
    {
        let mut guard = eng.lock();
        let st = &mut *guard;
        let withdraw = eng.judge(st, &live, |j| j.withdrawing());
        let mut rows = if withdraw.is_some() { st.book.active().map(|(id, _)| id).collect() } else { st.book.cancel_due(now) };
        rows.retain(|id| !st.placing.contains(id));
        if withdraw.is_none() {
            planned = rows.iter().filter_map(|id| st.book.get(*id)).map(|p| p.cancel_ms).filter(|t| *t > seen).min().unwrap_or(0);
        }
        for id in rows {
            let got = close(st, id, ON_TIME, true, now);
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
        let mut heavy = vec![];
        for id in st.book.retry_due(now) {
            if st.placing.contains(&id) {
                continue;
            }
            let Some(p) = st.book.get(id).cloned() else { continue };
            let ids: Vec<String> = p.removable_ids().map(str::to_string).collect();
            if p.in_sprint(now) && !ids.is_empty() {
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
                // 还在排队核对：不重复安排
                st.book.touch(id, |p| p.retry_ms = p.try_by(now + RETRY_MAX_MS, now));
                continue;
            }
            if !ids.is_empty() && p.bulk_refused < REFUSED_MAX {
                heavy.push((id, p.v2, ids));
            } else {
                single.push(id);
            }
        }
        if heavy.iter().map(|h| h.2.len()).sum::<usize>() > BULK_MIN {
            if eng.sweeps.bulk.swap(true, Ordering::AcqRel) {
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
    }
    launch(eng, due, How::on_time(planned));
    launch(eng, portion, How { answer: FAR_ANSWER, ..How::on_time(0) });
    launch(eng, sprint, How::on_time(0));
    if !bulk.rows.is_empty() {
        let me = eng.clone();
        eng.spawn(&eng.urgent, "分批收尾", async move {
            let out = track(&me, bulk.len(), send_group(&me, &bulk, How::patient())).await;
            {
                let mut st = me.lock();
                for id in &bulk.rows {
                    st.bulk.remove(id);
                }
            }
            me.sweeps.bulk.store(false, Ordering::Release);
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
    while !eng.stopping() {
        let now = eng.now();
        eng.pulse.cancel.store(now, Ordering::Relaxed);
        turn(&eng, seen);
        seen = now;
        eng.sweeps.refresh(now);
        if now - reserved_at >= 1_000 {
            reserved_at = now;
            reserve(&eng, now);
        }
        let (cancel_at, retry_at) = {
            let st = eng.lock();
            (st.book.next_cancel(), st.book.next_retry())
        };
        // 已经过点还在这里的（请求还没应答完）由下单那一路收尾，不空转
        let look = |t: Option<i64>| t.map_or(now + LOOK_MS, |t| if t <= now { now + 20 } else { t }).min(now + LOOK_MS);
        let wake = look(retry_at);
        match cancel_at.filter(|t| *t > now) {
            Some(at) if at - now <= PREPARE_MS => {
                let r = rev.load(Ordering::Acquire);
                if ready.as_ref().is_none_or(|x| x.at != at || x.rev != r) {
                    ready = Some(prepare(&eng, at, r));
                }
                eng.timer.arm(Some(eng.clock.instant_at(at * 1000)));
                tokio::select! {
                    biased;
                    fired = eng.timer.fired() => {
                        if let Some(r) = ready.take().filter(|x| x.at == at && x.rev == rev.load(Ordering::Acquire)) {
                            eng.metrics.record_us(Stage::CancelTimer, eng.clock.at(fired) - at * 1000);
                            fire(&eng, r).await;
                        }
                    }
                    _ = eng.bells.cancel.notified() => {}
                    _ = eng.clock.sleep_ms(wake - now) => {}
                    _ = eng.stopped() => return,
                }
            }
            next => {
                let until = next.map_or(wake, |t| (t - PREPARE_MS).min(wake));
                tokio::select! {
                    _ = eng.bells.cancel.notified() => {}
                    _ = eng.clock.sleep_ms((until - now).max(1)) => {}
                    _ = eng.stopped() => return,
                }
            }
        }
    }
}

/// 接下来一分半里要发的撤单请求数：给它们留出额度。
fn reserve(eng: &Engine, now: i64) {
    let (orders, soon) = {
        let st = eng.lock();
        let due = st.book.cancel_due(now + 90_000);
        let orders: usize = due.iter().filter_map(|id| st.book.get(*id)).map(|p| p.removable_ids().count()).sum();
        (orders, st.book.next_cancel().is_some_and(|t| t <= now + 5_000))
    };
    // 每批可能要催两三次，再加逐张核对的余量
    let requests = (orders.div_ceil(REMOVE_MAX) * 3 + 10).min(150) as u32;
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
