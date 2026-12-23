//! 分批撤单：一批最多 100 张，几批并行，每批的应答各自处理，互不等待。
//!
//! - 到点撤单（`patient = false`）：每张只试一次，不等冷却；没撤成的由撤单循环 2 秒后再催；
//! - 大批收尾（`patient = true`）：等冷却、超时拆半、漏答重发，最多试 3 次；
//! - 整批被拒时拆成两半各发一次：一张撤不掉的单不能连累同批的其他单。

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Serialize;

use super::{answered, Late, Sweeps, ANSWER};
use crate::engine::Engine;
use crate::metrics::{Count, Stage};
use crate::network::api::{ApiError, ErrKind, Key, Predict, Removed, REMOVE_MAX};
use crate::network::conn::Trip;
use crate::network::pacer::Group;

const TRIES: u8 = 3;
/// 整批没发出去、断线、5xx：马上换一条连接再发，最多补发这么多次。
const RESENDS: u8 = 2;
/// 失败来得比这慢的不马上补发：等应答的时候，撤单循环已经另外催过了。
const QUICK: Duration = Duration::from_millis(1_500);
const RETRY: Duration = Duration::from_secs(1);
/// 小于这么多的批超时了不再拆。
const SPLIT_MIN: usize = 20;

/// 一批待撤的单。
#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub ids: Vec<String>,
    /// 提前拼好的请求正文。
    pub body: Option<Bytes>,
    tries: u8,
    /// 马上补发过几次。
    again: u8,
    /// 上次走的连接：补发时换一条。
    avoid: usize,
    /// 从哪一批拆出来的。
    family: Option<usize>,
}

impl Batch {
    pub fn new(v2: bool, ids: Vec<String>, build: bool) -> Batch {
        let body = build.then(|| Predict::remove_body(v2, &ids));
        Batch { ids, body, ..Default::default() }
    }
}

#[derive(Clone, Copy)]
struct Family {
    size: usize,
    left: u8,
    whole: bool,
    refused: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize)]
pub enum Halt {
    #[default]
    None,
    /// 限流。
    Limited,
    /// 登录、权限、接口的问题：换一批也一样。
    Access,
    /// 拆开的两半都整批被拒：请求本身的问题。
    Refused,
    /// 到了时限或程序停止。
    Deadline,
}

/// 一次分批撤单的结果，六类互不重叠。
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub removed: Vec<String>,
    /// Predict 说没有可撤的：已经不在盘口。
    pub noop: Vec<String>,
    /// 应答里没提到、还不能撤、已受理待确认：结果未知。
    pub unanswered: Vec<String>,
    pub failed: Vec<String>,
    /// 没有发出去。
    pub left: Vec<String>,
    pub errors: Vec<String>,
    pub requests: u32,
    pub limited: u32,
    pub halt: Halt,
    /// 有整批被拒的（不是没有应答）：里面可能有一张撤不掉，要一张一张试。
    pub refused: bool,
    /// 停在 [`Halt::Access`] 时，是对方明确答复的（不是登录没成）。
    pub denied: bool,
    pub took: Duration,
}

impl Outcome {
    pub fn merge(mut self, o: Outcome) -> Outcome {
        self.removed.extend(o.removed);
        self.noop.extend(o.noop);
        self.unanswered.extend(o.unanswered);
        self.failed.extend(o.failed);
        self.left.extend(o.left);
        self.errors.extend(o.errors);
        self.requests += o.requests;
        self.limited += o.limited;
        self.refused |= o.refused;
        self.denied |= o.denied;
        self.took = self.took.max(o.took);
        if self.halt == Halt::None {
            self.halt = o.halt;
        }
        self
    }
    pub fn missed(&self) -> usize {
        self.failed.len() + self.left.len()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct How {
    pub patient: bool,
    /// 计划撤单的时刻（毫秒），统计调度误差用；0 = 不是到点撤单。
    pub planned: i64,
    pub deadline: Option<Instant>,
    /// 同时几批。
    pub parallel: usize,
    /// 等应答多久。
    pub answer: Duration,
}

impl How {
    pub fn on_time(planned: i64) -> How {
        How { patient: false, planned, deadline: None, parallel: super::PARALLEL, answer: ANSWER }
    }
    pub fn patient() -> How {
        How { patient: true, planned: 0, deadline: None, parallel: super::BULK_WORKERS, answer: Duration::from_secs(13) }
    }
}

struct Run<'a> {
    eng: &'a Arc<Engine>,
    v2: bool,
    how: How,
    /// 重发、拆开的、漏答的。
    front: VecDeque<Batch>,
    pending: VecDeque<Batch>,
    families: Vec<Family>,
    allowed: usize,
    /// 到这个时刻之前不发（冷却、重试间隔）。
    hold: Option<Instant>,
    split: bool,
    out: Outcome,
}

/// 把 `batches` 撤掉。每个应答一到就写进账本。
pub async fn sweep(eng: &Arc<Engine>, v2: bool, batches: Vec<Batch>, how: How) -> Outcome {
    let started = Instant::now();
    let mut run = Run {
        eng,
        v2,
        how,
        front: VecDeque::new(),
        pending: batches.into(),
        families: vec![],
        allowed: how.parallel.max(1),
        hold: None,
        split: true,
        out: Outcome::default(),
    };
    let mut flying = FuturesUnordered::new();
    loop {
        run.check_time();
        while run.out.halt == Halt::None && flying.len() < run.allowed && run.hold.is_none_or(|t| Instant::now() >= t) {
            if let Some(cool) = eng.api.pick_key(Group::Cancel).budget.cooling(Group::Cancel) {
                run.out.limited += 1;
                if !how.patient {
                    run.halt(Halt::Limited, cool.to_string());
                } else {
                    run.hold = Some(Instant::now() + eng.clock.real(Duration::from_secs_f64(cool.0 + 0.05)));
                }
                break;
            }
            run.hold = None;
            let Some(batch) = run.next() else { break };
            run.out.requests += 1;
            flying.push(send(eng, v2, batch, how));
        }
        if flying.is_empty() {
            let waiting = !run.front.is_empty() || !run.pending.is_empty();
            match run.hold.filter(|_| waiting && run.out.halt == Halt::None) {
                Some(until) => {
                    let until = how.deadline.map_or(until, |d| until.min(d));
                    tokio::select! {
                        _ = tokio::time::sleep_until(until.into()) => {}
                        _ = eng.until_finished() => run.halt(Halt::Deadline, "程序正在停止".into()),
                    }
                    continue;
                }
                None => break,
            }
        }
        if let Some(Sent { batch, key, took, result }) = flying.next().await {
            match result {
                Ok((said, trip)) => run.answered(batch, said, trip),
                Err(e) => run.failed(batch, &key, took, e),
            }
            eng.sweeps.progress(&run.out);
        }
    }
    let mut out = run.out;
    out.left.extend(run.front.into_iter().chain(run.pending).flat_map(|b| b.ids));
    if how.planned > 0 && !out.left.is_empty() {
        eng.sweeps.note_wire(eng, out.left.iter(), how.planned, None);
    }
    out.took = started.elapsed();
    out
}

struct Sent {
    batch: Batch,
    key: Arc<Key>,
    took: Duration,
    result: Result<(Removed, Trip), ApiError>,
}

async fn send(eng: &Arc<Engine>, v2: bool, batch: Batch, how: How) -> Sent {
    let body = batch.body.clone().unwrap_or_else(|| Predict::remove_body(v2, &batch.ids));
    let key = eng.api.pick_key(Group::Cancel).clone();
    let began = Instant::now();
    let result = eng.api.remove(&key, v2, body, how.answer, batch.avoid).await;
    Sent { batch, key, took: began.elapsed(), result }
}

impl Run<'_> {
    fn check_time(&mut self) {
        if self.out.halt == Halt::None && (self.how.deadline.is_some_and(|d| Instant::now() >= d) || self.eng.finished()) {
            self.out.halt = Halt::Deadline;
        }
    }

    fn halt(&mut self, why: Halt, text: String) {
        self.out.halt = why;
        self.note(text);
    }

    fn note(&mut self, text: String) {
        if !self.out.errors.contains(&text) {
            self.out.errors.push(text);
        }
        if self.out.errors.len() > 5 {
            self.out.errors.remove(0);
        }
    }

    fn next(&mut self) -> Option<Batch> {
        // 每张只试一次的：没发过的先走，拆开的排在后面
        if self.how.patient || self.pending.is_empty() {
            if let Some(b) = self.front.pop_front() {
                return Some(b);
            }
        }
        let mut b = self.pending.pop_front()?;
        let cap = self.eng.sweeps.batch_size();
        if b.ids.len() > cap {
            let rest = b.ids.split_off(cap);
            b.body = None;
            self.pending.push_front(Batch { ids: rest, ..Default::default() });
        }
        Some(b)
    }

    fn family_done(&mut self, family: Option<usize>, whole: bool) {
        let Some(f) = family.and_then(|i| self.families.get_mut(i)) else { return };
        f.left -= 1;
        f.whole &= whole;
        if f.left == 0 && f.whole {
            // 两半都一次成功：原来那批太大
            self.eng.sweeps.too_big(f.size, self.eng.now());
        }
    }

    fn answered(&mut self, batch: Batch, said: Removed, trip: Trip) {
        let (removed, noop): (HashSet<&str>, HashSet<&str>) =
            (said.removed.iter().map(String::as_str).collect(), said.noop.iter().map(String::as_str).collect());
        let (mut gone, mut none, mut missing) = (vec![], vec![], vec![]);
        for id in batch.ids {
            if removed.contains(id.as_str()) {
                gone.push(id);
            } else if noop.contains(id.as_str()) {
                none.push(id);
            } else {
                missing.push(id);
            }
        }
        answered(self.eng, self.v2, &gone, &none, self.how.planned, &trip);
        self.eng.sweeps.note_wire(self.eng, missing.iter(), self.how.planned, Some(trip.wire));
        self.out.removed.extend(gone);
        self.out.noop.extend(none);
        self.family_done(batch.family, missing.is_empty());
        if missing.is_empty() {
            return;
        }
        if !self.how.patient || batch.tries + 1 >= TRIES {
            self.out.unanswered.extend(missing);
        } else {
            self.front.push_back(Batch { ids: missing, tries: batch.tries + 1, ..Default::default() });
        }
    }

    fn failed(&mut self, mut batch: Batch, key: &Arc<Key>, took: Duration, e: ApiError) {
        self.eng.sweeps.note_wire(self.eng, batch.ids.iter(), self.how.planned, e.wire);
        self.note(e.text.clone());
        match e.kind {
            ErrKind::Limited | ErrKind::Cooling => {
                self.out.limited += 1;
                self.allowed = (self.allowed / 2).max(1);
                if !self.how.patient {
                    self.out.halt = Halt::Limited;
                }
                self.front.push_front(batch); // 没被处理：不算一次尝试
            }
            ErrKind::Access | ErrKind::Missing | ErrKind::NoLogin => {
                self.front.push_front(batch);
                if e.kind != ErrKind::Missing && self.eng.api.keys().len() > 1 {
                    key.put_aside(self.eng.clock.now_us(), &e.text);
                }
                // 还有别的 Key 能用：马上换一把再发，不等下一轮
                if Arc::ptr_eq(self.eng.api.pick_key(Group::Cancel), key) {
                    self.out.halt = Halt::Access;
                    // 对方明确答复的，也可能是其中一张它不认识：多来几次就一张一张撤
                    self.out.denied |= e.status > 0;
                }
            }
            kind => {
                let refused = kind == ErrKind::Refused;
                self.out.refused |= refused;
                if !refused {
                    batch.avoid = e.spot;
                    if !self.how.patient && batch.again < RESENDS && took < QUICK {
                        // 不散成一张一张：几百张各发一次又慢又费额度
                        batch.again += 1;
                        self.front.push_front(batch);
                        return;
                    }
                }
                if let Some(f) = batch.family.filter(|_| refused).and_then(|i| self.families.get_mut(i)) {
                    f.refused += 1;
                    if f.refused >= 2 {
                        if self.how.patient {
                            self.front.push_front(batch);
                            self.out.halt = Halt::Refused;
                            return;
                        }
                        self.split = false;
                    }
                }
                let n = batch.ids.len();
                if n > 1 && (refused && self.split || !refused && self.how.patient && n > SPLIT_MIN) {
                    self.family_done(batch.family, false);
                    let mut head = batch.ids;
                    let tail = head.split_off(n / 2);
                    self.families.push(Family { size: n, left: 2, whole: true, refused: 0 });
                    let family = Some(self.families.len() - 1);
                    for ids in [head, tail] {
                        self.front.push_back(Batch { ids, family, ..Default::default() });
                    }
                } else if refused || !self.how.patient || batch.tries + 1 >= TRIES {
                    self.family_done(batch.family, false);
                    self.out.failed.extend(batch.ids);
                } else {
                    self.hold = Some(Instant::now() + self.eng.clock.real(RETRY * 2u32.pow(batch.tries as u32)));
                    self.front.push_back(Batch { tries: batch.tries + 1, ..batch });
                }
            }
        }
    }
}

/// 把一串订单号切成批。
pub fn batches(v2: bool, ids: Vec<String>, size: usize, build: bool) -> Vec<Batch> {
    let mut out = Vec::with_capacity(ids.len() / size + 1);
    let mut ids = ids.into_iter().peekable();
    while ids.peek().is_some() {
        out.push(Batch::new(v2, ids.by_ref().take(size.clamp(1, REMOVE_MAX)).collect(), build));
    }
    out
}

impl Sweeps {
    /// 一批到点撤单写出去了（`wire`），或者根本没写出去（None）。每批只在第一次写出时记一次调度误差：
    /// 被限流、断线拖晚的也按原来的计划时刻算。
    pub(super) fn note_wire<'a>(&self, eng: &Engine, ids: impl Iterator<Item = &'a String>, planned: i64, wire: Option<Instant>) {
        let mut late = self.late.lock();
        let mut first = i64::MAX;
        for id in ids {
            let known = late.get(id).copied();
            let Some(at) = known.map(|l| l.planned).or((planned > 0).then_some(planned)) else { continue };
            let written = known.is_some_and(|l| l.written);
            if !written {
                first = first.min(at);
            }
            late.insert(id.clone(), Late { planned: at, written: written || wire.is_some() });
        }
        if let Some(w) = wire.filter(|_| first < i64::MAX) {
            eng.metrics.record_us(Stage::CancelDrift, eng.clock.late_us(first, w));
        }
        if late.len() > 20_000 {
            let old = eng.now() - 3_600_000;
            late.retain(|_, l| l.planned > old);
        }
    }

    /// 到签名到期都没撤掉的：每张只算一次。返回这次新增几张。
    pub(super) fn note_missed(&self, eng: &Engine, ids: &[String]) -> usize {
        let mut late = self.late.lock();
        let n = ids.iter().filter(|id| late.remove(*id).is_some()).count();
        eng.metrics.add(Count::CancelMissed, n as u64);
        n
    }

    /// 一批确认离开盘口。
    pub(super) fn note_done<'a>(&self, eng: &Engine, ids: impl Iterator<Item = &'a String>, planned: i64, done: Instant) {
        let mut late = self.late.lock();
        let first = ids.filter_map(|id| late.remove(id)).map(|l| l.planned).min().or((planned > 0).then_some(planned));
        if let Some(at) = first {
            eng.metrics.record_us(Stage::CancelDone, eng.clock.late_us(at, done));
        }
    }
}
