//! 市场发现：盯着每张卡的下一场，一发布就挂。
//!
//! - 同一周期、同一时刻开场的卡一起发布，每组轮流派一张去问（省额度），问到之后其余的马上并发去读；
//! - 记住每次“进入 24 小时范围 → 发布”隔了多久，快到时加密探测，平时 2 秒一次；
//! - 已发布的场次用系列接口一次读 100 场，补上还缺的档、顺带核对市场状态；
//! - 找到的第一档立刻开始下单，不进队列。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::OnceCell;

use crate::engine::{Engine, Live, Seen};
use crate::market::listing::{Listing, Protocol};
use crate::market::rules::{candidate_problem, WindowGrid, PROTOCOL_WORDS};
use crate::market::CardId;
use crate::metrics::Stage;
use crate::network::api::ApiError;
use crate::network::pacer::{Class, Group};
use crate::order::pair::Phase;
use crate::order::place::Candidate;
use crate::risk::CARD_HOLD_NEAR_MS;
use crate::util::num::Cents;

/// 上一次发布加一个周期，前后这么久算“快发布了”。
const EARLY_MS: i64 = 30_000;
const LATE_MS: i64 = 120_000;
/// 比学到的最短延迟提前这么久开始快查。
const LEAD_MS: i64 = 15_000;
/// 记住最近多少次发布延迟；至少这么多次才用。
const LAGS: usize = 40;
/// 晚得比这还多的不拿来学：不是正常的发布节奏。
const LEARN_MAX_MS: i64 = 600_000;
/// 比学到的最长延迟还晚这么多，当作这一场不发了，改成慢慢问。
const GIVE_UP_MS: i64 = 900_000;
/// 相邻两场的发布时刻和一个周期差在这以内，算准点。
const BEAT_MS: i64 = 1_500;
const PROBE_LATE_MS: i64 = 30_000;
/// 这么久等不到下一场，就往后多看几十场：可能只是中间缺了一段。每次隔这么久。
const GAP_MS: i64 = 300_000;
/// 往后多看时，连续这么多场没有才停。
const GAP_LOOK: usize = 40;
const MIN_LAGS: usize = 5;
const SPRINT_MS: i64 = 500;
const PROBE_MS: i64 = 2_000;
/// 最可能发布的几秒里最快这么久查一次。
const FOCUS_MS: i64 = 100;
const FOCUS_SPAN_MS: i64 = 20_000;
const FULL_SCAN_MS: i64 = 60_000;
/// 全扫时连续这么多场没发布就停。
const MISS_STOP: usize = 4;
/// 判过不能挂的，这么久后再看。
const SKIP_RETRY_MS: i64 = 60_000;
/// 队列里积压超过这么多时先不找旧场次。
const QUEUE_MAX: usize = 200;
/// 不用系列接口时，每轮逐场读几个。
const READS: usize = 8;
/// 一小时内开场的多久核对一次市场状态，更远的多久一次。
const REFRESH_MS: i64 = 30_000;
const REFRESH_FAR_MS: i64 = 900_000;
/// 一张卡两次整页读之间至少隔这么久。
const ROUNDS_GAP_MS: i64 = 15_000;
/// 落后超过这么多场就整页读，不逐场追。
const CATCH_UP: usize = 8;
const CATCH_UP_GAP_MS: i64 = 600_000;
/// 公开这么久还没被探测那一路接走的，系列接口读到时直接接。
const MISSED_MS: i64 = 30_000;

#[derive(Default)]
struct Probe {
    next: i64,
    flying: u32,
    turn: usize,
    /// 最近一次问还没发布的时刻（微秒）。
    missed_us: i64,
}

#[derive(Default)]
struct Inner {
    grid: WindowGrid,
    /// 各卡已知发布到哪一场。
    listed: HashMap<CardId, i64>,
    /// 各卡最近一次查到新发布的时刻。
    listed_at: HashMap<CardId, i64>,
    /// 每种周期：进入范围到发布的间隔。不同周期的发布延迟不一样，分开学。
    lags: BTreeMap<i64, Lags>,
    /// 迟迟等不到下一场的卡，最近一次往后多看是什么时候。
    gap_at: HashMap<CardId, i64>,
    probes: HashMap<(i64, i64), Probe>,
    missed: HashMap<String, i64>,
    skipped: HashMap<String, (i64, String)>,
    details: HashMap<Arc<str>, (i64, Arc<Listing>)>,
    protocol: BTreeMap<String, u32>,
    full_at: i64,
    known_at: i64,
    /// 各卡最近一次读系列接口的时刻：（第一页, 全部）。
    rounds_at: HashMap<CardId, (i64, i64)>,
    /// 系列接口不能用的卡：到这个时刻之前改为逐场读。
    no_series: HashMap<CardId, i64>,
    scanned_at: i64,
    note: String,
    probed: u64,
}

/// 一种周期学到的发布延迟。
#[derive(Default)]
struct Lags {
    seen: VecDeque<i64>,
    /// 学到哪一场了：同一场只学一次。
    upto: i64,
    /// 紧挨着的两场，发布时刻相隔多久、比一个周期多多少。
    beats: VecDeque<i64>,
}

type Reading = Arc<OnceCell<Result<Arc<Listing>, ApiError>>>;

#[derive(Default)]
pub struct Discovery {
    inner: Mutex<Inner>,
    /// 正在读的市场详情：同一场的几档共用一次。
    reading: Mutex<HashMap<Arc<str>, Reading>>,
    scanning: std::sync::atomic::AtomicBool,
    knowing: std::sync::atomic::AtomicBool,
}

/// 一轮里要做的事。
struct Job {
    group: (i64, i64),
    leader: (CardId, i64),
    followers: Vec<CardId>,
    /// 进入提前范围的时刻。
    entered: i64,
    class: Class,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ScanStatus {
    pub note: String,
    pub scanned_at: i64,
    pub probed: u64,
    pub sprinting: bool,
    pub waiting_groups: usize,
    pub lag_min_s: Option<f64>,
    pub lag_mid_s: Option<f64>,
    pub lag_max_s: Option<f64>,
    pub lags: usize,
    pub delta_mid_s: Option<f64>,
    pub protocol_skips: Vec<(String, u32)>,
    pub listed_until: Vec<(String, i64)>,
}

impl Inner {
    /// 学到的发布延迟：（最短, 中位, 最长）。`cycle` 为 None = 全部周期合在一起看。
    fn lag(&self, cycle: Option<i64>) -> Option<(i64, i64, i64)> {
        let mut v: Vec<i64> =
            self.lags.iter().filter(|(k, _)| cycle.is_none_or(|c| **k == c)).flat_map(|(_, l)| l.seen.iter().copied()).collect();
        v.sort_unstable();
        Some((*v.first()?, v[v.len() / 2], *v.last()?))
    }

    /// 记下一场进入范围后多久才发布。`entered`：进入提前范围的时刻；`at`：发布的时刻。
    fn learn(&mut self, cycle: i64, start: i64, entered: i64, at: i64) {
        let l = self.lags.entry(cycle).or_default();
        if start > l.upto && (0..=LEARN_MAX_MS).contains(&(at - entered)) {
            l.upto = start;
            push(&mut l.seen, at - entered);
        }
    }

    /// 这一组下一次探测隔多久、用什么优先级。
    fn pace(&self, now: i64, cards: &[CardId], entered: i64, poll_ms: i64, left: Option<i64>) -> (i64, Class) {
        let cycle = cards.first().map_or(0, |c| c.get().cycle_ms());
        let due = cards.iter().any(|c| {
            self.listed_at.get(c).is_some_and(|at| {
                let next = at + c.get().cycle_ms();
                (next - EARLY_MS..=next + LATE_MS).contains(&now)
            })
        });
        let since = now - entered;
        let enough = self.lags.get(&cycle).is_some_and(|l| l.seen.len() >= MIN_LAGS);
        let learned = enough.then(|| self.lag(Some(cycle))).flatten();
        let lead = learned.map_or(0, |(min, ..)| (min - LEAD_MS).max(0));
        let sprint = due || (lead..=lead + LATE_MS).contains(&since);
        if !sprint {
            // 早该发布了还没有，多半是这一场不发：慢慢问，省下的额度留给别的
            let overdue = since > learned.map_or(0, |(.., max)| max) + GIVE_UP_MS;
            return if overdue { (PROBE_LATE_MS, Class::Low) } else { (PROBE_MS.min(poll_ms), Class::Normal) };
        }
        let by_lag = learned.is_some_and(|(min, _, max)| (min - 1_500..=(max + 1_500).min(min + FOCUS_SPAN_MS)).contains(&since));
        if by_lag || self.on_beat(now, cards, cycle) {
            // 窗口里剩下的次数拿六成摊到这几秒
            let budget = left.map_or(60, |l| (l * 6 / 10).max(1));
            return ((FOCUS_SPAN_MS / budget).clamp(FOCUS_MS, SPRINT_MS), Class::Fresh);
        }
        (SPRINT_MS, Class::Fresh)
    }

    /// 照上一场的发布时刻加一个周期，下一场马上就到点；最近几场有不准点的就不凭它（还没有记录时先信一次）。
    /// 设置里的提前时间和交易所实际提前多久发布对不上时，靠这个对准。
    fn on_beat(&self, now: i64, cards: &[CardId], cycle: i64) -> bool {
        let steady = |l: &Lags| l.beats.iter().rev().take(5).all(|d| d.abs() <= BEAT_MS);
        self.lags.get(&cycle).is_none_or(steady)
            && cards.iter().any(|c| self.listed_at.get(c).is_some_and(|at| (-1_000..=3_000).contains(&(now - at - cycle))))
    }

    fn note_skip(&mut self, slug: &str, now: i64, why: String) {
        if self.skipped.len() > 4000 {
            let mut at: Vec<i64> = self.skipped.values().map(|v| v.0).collect();
            at.sort_unstable();
            let cut = at[at.len() / 2];
            self.skipped.retain(|_, v| v.0 > cut);
        }
        self.skipped.insert(slug.to_string(), (now, why));
    }

    fn keep(&mut self, l: &Arc<Listing>, now: i64) {
        self.details.insert(l.market_id.clone(), (now, l.clone()));
        if self.details.len() > 4000 {
            self.details.retain(|_, v| now - v.0 <= 600_000);
        }
    }

    /// 记下新发布：这张卡已发布到哪、比预计早晚多少。
    /// 一场刚查到。`at`：它是什么时候发布的；补读旧场次、说不清时为 None。
    fn note_listing(&mut self, card: CardId, start: i64, at: Option<i64>) {
        let known = self.listed.get(&card).copied().unwrap_or(0);
        if start <= known {
            return;
        }
        self.listed.insert(card, start);
        let Some(at) = at else {
            self.listed_at.remove(&card);
            return;
        };
        let cycle = card.get().cycle_ms();
        // 只有紧挨着的两场才能比：中间缺了的、补读的不算
        if let Some(before) = self.listed_at.insert(card, at).filter(|_| start - known == cycle) {
            push(&mut self.lags.entry(cycle).or_default().beats, at - (before + cycle));
        }
    }
}

fn push(q: &mut VecDeque<i64>, v: i64) {
    q.push_back(v);
    while q.len() > LAGS {
        q.pop_front();
    }
}

impl Discovery {
    /// 接管已有挂单时：这张卡至少发布到了这一场。
    pub fn know(&self, card: CardId, start: i64) {
        let mut d = self.inner.lock();
        let at = d.listed.entry(card).or_insert(0);
        *at = (*at).max(start);
    }

    pub fn skip(&self, slug: &str, why: impl Into<String>, now: i64) {
        self.inner.lock().note_skip(slug, now, why.into());
    }

    /// 新协议的场次、开关又关着：不挂，每个系列提醒一次。
    pub fn skip_protocol(&self, eng: &Engine, slug: &str) {
        let series = crate::market::cards::parse_slug(slug).map(|(c, _)| c.get().label.to_string()).unwrap_or_else(|| slug.into());
        let first = {
            let mut d = self.inner.lock();
            let fresh = !d.skipped.contains_key(slug);
            d.note_skip(slug, eng.now(), PROTOCOL_WORDS.into());
            let n = d.protocol.entry(series.clone()).or_insert(0);
            *n += fresh as u32;
            *n == 1 && fresh
        };
        if first {
            eng.notes.tell(
                &format!("predict:protocol:{series}"),
                format!(
                    "⚠️ {series} 出现了走 Predict 新协议的场次，已跳过不挂。要挂：先给新协议交易所授权，再在控制台打开“新协议的场次”。"
                ),
            );
        }
    }

    /// 最近读过的市场详情。
    pub fn kept(&self, market_id: &str, now: i64, ttl: i64) -> Option<Arc<Listing>> {
        self.inner.lock().details.get(market_id).filter(|(at, l)| l.complete && now - at <= ttl).map(|(_, l)| l.clone())
    }

    /// 读市场详情；同一场的几档同时要时只读一次。
    pub async fn details(&self, eng: &Arc<Engine>, l: &Arc<Listing>, class: Class) -> Result<Arc<Listing>, ApiError> {
        let cell = self.reading.lock().entry(l.market_id.clone()).or_default().clone();
        let got = cell
            .get_or_init(|| async {
                let mut fresh = eng.api.market(&l.market_id, &l.slug, l.protocol, class).await?;
                fresh.published_ms = l.published_ms;
                let fresh = Arc::new(fresh);
                self.inner.lock().keep(&fresh, eng.now());
                Ok(fresh)
            })
            .await
            .clone();
        self.reading.lock().remove(&l.market_id);
        got
    }

    /// 为什么没挂：已发布的场次里判过不能挂的。
    pub fn skipped(&self) -> Vec<(String, i64, String)> {
        self.inner.lock().skipped.iter().map(|(k, v)| (k.clone(), v.0, v.1.clone())).collect()
    }

    pub fn listed(&self, card: CardId) -> i64 {
        self.inner.lock().listed.get(&card).copied().unwrap_or(0)
    }

    pub fn scanned_at(&self) -> i64 {
        self.inner.lock().scanned_at
    }

    pub fn status(&self, now: i64) -> ScanStatus {
        let d = self.inner.lock();
        let lag = d.lag(None);
        let s = |v: i64| v as f64 / 1000.0;
        let mut deltas: Vec<i64> = d.lags.values().flat_map(|l| l.beats.iter().copied()).collect();
        deltas.sort_unstable();
        ScanStatus {
            note: d.note.clone(),
            scanned_at: d.scanned_at,
            probed: d.probed,
            sprinting: d.probes.values().any(|p| p.next - now <= SPRINT_MS && p.next > 0),
            waiting_groups: d.probes.len(),
            lag_min_s: lag.map(|l| s(l.0)),
            lag_mid_s: lag.map(|l| s(l.1)),
            lag_max_s: lag.map(|l| s(l.2)),
            lags: d.lags.values().map(|l| l.seen.len()).sum(),
            delta_mid_s: deltas.get(deltas.len() / 2).map(|v| s(*v)),
            protocol_skips: d.protocol.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            listed_until: d.listed.iter().map(|(c, t)| (c.get().key.to_string(), *t)).collect(),
        }
    }

    /// 设置变了：判过的都重新判。
    pub fn reset_verdicts(&self) {
        let mut d = self.inner.lock();
        d.skipped.clear();
        d.probes.clear();
        d.known_at = 0;
    }

    /// 现在要找的全部场次。
    pub fn windows(&self, eng: &Engine, live: &Live) -> Vec<(CardId, i64)> {
        let c = &live.config;
        self.inner.lock().grid.starts(eng.now(), &c.calendar, &c.preopen, live.epoch)
    }
}

/// 发现循环。
pub async fn run(eng: Arc<Engine>) {
    while !eng.stopping() {
        let wait = if eng.blocked().is_some() { 1_000 } else { pass(&eng) };
        eng.ring_or(&eng.bells.scan, wait).await;
    }
}

/// 安排到点的探测，返回多久后再来。
fn pass(eng: &Arc<Engine>) -> i64 {
    let live = eng.live();
    let now = eng.now();
    let budget = &eng.api.pick_key(Group::Category).budget;
    if let Some(c) = budget.cooling(Group::Category) {
        eng.disc.inner.lock().note = format!("没有扫描：{c}");
        return ((c.0 * 1000.0) as i64).clamp(200, 5_000);
    }
    let left = budget.status().get(1).and_then(|b| b.left);
    let c = &live.config;
    let poll = c.preopen.poll_ms;
    // 停了的卡、暂停的卡先查出来，再进发现自己的锁
    let (held, stops) = {
        let st = eng.lock();
        (st.gate.holds.keys().copied().collect::<Vec<_>>(), st.gate.card_stops_until().clone())
    };
    let mut jobs = vec![];
    let mut next = now + PROBE_MS.min(poll);
    let (full, known);
    {
        let mut guard = eng.disc.inner.lock();
        let d = &mut *guard;
        let starts = d.grid.starts(now, &c.calendar, &c.preopen, live.epoch);
        let mut firsts: BTreeMap<CardId, i64> = BTreeMap::new();
        for (card, start) in starts {
            let known = d.listed.get(&card).copied().unwrap_or(0);
            let shut = held.contains(&card) && start - now <= CARD_HOLD_NEAR_MS || stops.get(&card).is_some_and(|t| start < *t);
            if start > known && !shut {
                firsts.entry(card).or_insert(start);
            }
        }
        let mut groups: BTreeMap<(i64, i64), Vec<CardId>> = BTreeMap::new();
        for (card, start) in firsts {
            groups.entry((card.get().cycle_ms(), start)).or_default().push(card);
        }
        d.probes.retain(|k, _| groups.contains_key(k));
        for (key, cards) in groups {
            let entered = key.1 - c.preopen.timing(cards[0], None).ahead_min * 60_000;
            let (gap, class) = d.pace(now, &cards, entered, poll, left);
            let p = d.probes.entry(key).or_default();
            if now >= p.next && p.flying < 3 {
                p.next = now + gap;
                p.flying += 1;
                p.turn += 1;
                let leader = cards[p.turn % cards.len()];
                jobs.push(Job {
                    group: key,
                    leader: (leader, key.1),
                    followers: cards.into_iter().filter(|x| *x != leader).collect(),
                    entered,
                    class,
                });
            }
            next = next.min(d.probes[&key].next);
        }
        full = now - d.full_at >= FULL_SCAN_MS;
        if full {
            d.full_at = now;
        }
        let sprinting = d.probes.values().any(|p| p.next - now <= SPRINT_MS);
        known = now - d.known_at >= poll && !sprinting;
        if known {
            d.known_at = now;
        }
    }
    for job in jobs {
        let me = eng.clone();
        eng.spawn(&eng.core, "探测新场次", async move { probe(&me, job).await });
    }
    let backlog = eng.queue.backlog() > QUEUE_MAX;
    if full {
        once(eng, "全扫", |e| &e.disc.scanning, full_scan);
    }
    if known && !backlog && eng.lock().gate.snap.done > 0 {
        once(eng, "补挂旧场次", |e| &e.disc.knowing, known_pass);
    }
    (next - now).max(5)
}

/// 同一种活同时只有一份在跑。
fn once<Fut>(eng: &Arc<Engine>, name: &'static str, flag: fn(&Engine) -> &std::sync::atomic::AtomicBool, f: fn(Arc<Engine>) -> Fut)
where
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    use std::sync::atomic::Ordering::AcqRel;
    if flag(eng).swap(true, AcqRel) {
        return;
    }
    struct Clear(Arc<Engine>, fn(&Engine) -> &std::sync::atomic::AtomicBool);
    impl Drop for Clear {
        fn drop(&mut self) {
            (self.1)(&self.0).store(false, std::sync::atomic::Ordering::Release);
        }
    }
    let guard = Clear(eng.clone(), flag);
    let me = eng.clone();
    eng.spawn(&eng.core, name, async move {
        let _guard = guard;
        f(me).await;
    });
}

/// 问一场：发布了没有。
async fn ask(eng: &Arc<Engine>, card: CardId, start: i64, class: Class) -> Result<Option<(Arc<Listing>, i64, Instant)>, ApiError> {
    let slug = card.get().slug_of(start);
    let asked = eng.now();
    let (found, trip) = eng.api.category(&slug, class).await?;
    let now = eng.now();
    let mut d = eng.disc.inner.lock();
    d.scanned_at = now;
    d.probed += 1;
    match found {
        None => {
            if d.missed.len() > 4000 {
                d.missed.retain(|_, at| now - *at < 3_600_000);
            }
            d.missed.insert(slug, asked);
            Ok(None)
        }
        Some(l) => {
            // 早就发布了的也能学到发布延迟：刚启动就能对准下一次
            if l.published_ms > 0 {
                let entered = start - eng.live().config.preopen.timing(card, None).ahead_min * 60_000;
                d.learn(card.get().cycle_ms(), start, entered, l.published_ms.min(now));
            }
            Ok(Some((Arc::new(l), now, trip.done)))
        }
    }
}

async fn probe(eng: &Arc<Engine>, job: Job) {
    let (card, start) = job.leader;
    let asked_us = eng.clock.now_us();
    let result = ask(eng, card, start, job.class).await;
    let now = eng.now();
    let mut found = None;
    let mut delay_us = 0;
    {
        let mut d = eng.disc.inner.lock();
        let mut missed_us = 0;
        if let Some(p) = d.probes.get_mut(&job.group) {
            p.flying = p.flying.saturating_sub(1);
            match &result {
                Ok(None) => p.missed_us = p.missed_us.max(asked_us),
                Ok(Some(_)) => missed_us = p.missed_us,
                Err(_) => p.next = p.next.max(now + 1_000),
            }
        }
        match result {
            Err(e) => {
                d.note = format!("{} 探测 {}：{e}", crate::util::time::hms(now), card.get().label);
                drop(d);
                eng.note_error(format!("探测新场次 {}：{e}", card.get().slug_of(start)));
            }
            Ok(None) => {
                d.note = format!("{} 等 {} 等 {} 张卡发布下一场", crate::util::time::hms(now), card.get().label, 1 + job.followers.len())
            }
            Ok(Some((l, read_ms, read_at))) => {
                // 另一次探测可能刚刚已经报过
                if d.listed.get(&card).copied().unwrap_or(0) >= start {
                    return;
                }
                if missed_us > 0 {
                    delay_us = since_publish(eng, l.published_ms, missed_us);
                    eng.metrics.record_us(Stage::Publish, delay_us);
                    if l.published_ms <= 0 {
                        d.learn(card.get().cycle_ms(), start, job.entered, now);
                    }
                }
                found = Some((l, read_ms, read_at, missed_us));
            }
        }
    }
    let Some((l, read_ms, read_at, missed_us)) = found else { return };
    take(eng, card, start, l.clone(), read_ms, read_at, missed_us / 1000);
    if missed_us > 0 {
        let note = if l.published_ms > 0 { "公开到查到" } else { "上次查还没有到查到" };
        eng.latest.lock().found =
            Some(Seen { at: now, name: card.get().window_name(start), ms: delay_us as f64 / 1000.0, note: note.into() });
    }
    tracing::info!("新场次发布：{}", card.get().window_name(start));
    // 同组其余的卡、这张卡再往后的场次：马上并发去读
    let mut all = vec![chase(eng.clone(), card, missed_us / 1000, 1)];
    all.extend(job.followers.into_iter().map(|c| chase(eng.clone(), c, missed_us / 1000, 1)));
    futures_util::future::join_all(all).await;
}

/// 从公开到现在过了多久（微秒），取上限：交易所写了公开时刻的，按两边时钟可能差的最大值算；
/// 没写的，用最近一次查还没有的时刻。
fn since_publish(eng: &Engine, published_ms: i64, missed_us: i64) -> i64 {
    let now = eng.clock.now_us();
    let since_miss = now - missed_us;
    if published_ms <= 0 {
        return since_miss;
    }
    let ahead = eng.clock.server_offset_ms().map_or(0, |(_, high)| high.clamp(0, 1_000));
    (now - published_ms * 1000 + ahead * 1000).clamp(0, since_miss.max(0))
}

/// 沿着一张卡往后读，直到连续 `stop` 场没发布。
async fn chase(eng: Arc<Engine>, card: CardId, missed_ms: i64, stop: usize) {
    let live = eng.live();
    let mut known = eng.disc.listed(card);
    // 差得多（第一次启动、停了很久）：先用系列接口一次读一百场，不要一场一场问，把读取额度留给探测
    let behind = |known: i64| eng.disc.windows(&eng, &live).into_iter().filter(|(c, s)| *c == card && *s > known).count();
    let usable = live.config.series_scan && {
        let d = eng.disc.inner.lock();
        // 交易所本来就没有提前那么久发布时，会一直“落后”：隔一阵才整页读一次
        d.no_series.get(&card).is_none_or(|t| eng.now() >= *t) && d.rounds_at.get(&card).is_none_or(|x| eng.now() - x.1 > CATCH_UP_GAP_MS)
    };
    if usable && behind(known) > CATCH_UP {
        match rounds(&eng, card, true).await {
            Ok(true) => known = eng.disc.listed(card),
            Ok(false) => drop(eng.disc.inner.lock().no_series.insert(card, eng.now() + 3_600_000)),
            Err(e) if e.unprocessed() => {
                eng.disc.inner.lock().note = format!("{} 的系列没读到：{e}", card.get().label);
                return;
            }
            Err(e) => {
                tracing::warn!("{} 的系列接口读不了（{e}），10 分钟内改为逐场读", card.get().label);
                eng.disc.inner.lock().no_series.insert(card, eng.now() + 600_000);
            }
        }
    }
    let ahead: Vec<i64> = eng.disc.windows(&eng, &live).into_iter().filter(|(c, s)| *c == card && *s > known).map(|x| x.1).collect();
    let mut misses = 0;
    for start in ahead {
        if misses >= stop || eng.stopping() {
            return;
        }
        let class = if stop == 1 { Class::Fresh } else { Class::Low };
        match ask(&eng, card, start, class).await {
            Ok(Some((l, read_ms, read_at))) => {
                misses = 0;
                let own = eng.disc.inner.lock().missed.remove(&*l.slug).unwrap_or(0);
                take(&eng, card, start, l, read_ms, read_at, own.max(missed_ms));
            }
            Ok(None) => misses += 1,
            Err(e) => {
                eng.disc.inner.lock().note = format!("{}：{e}", card.get().label);
                return;
            }
        }
    }
}

/// 一场刚查到已发布：记下，判断，要挂的档交出去。
fn take(eng: &Arc<Engine>, card: CardId, start: i64, l: Arc<Listing>, read_ms: i64, read_at: Instant, miss_ms: i64) {
    {
        let mut d = eng.disc.inner.lock();
        let at = if l.published_ms > 0 { Some(l.published_ms.min(read_ms)) } else { (miss_ms > 0).then_some(read_ms) };
        d.note_listing(card, start, at);
        d.keep(&l, read_ms);
    }
    offer(eng, card, l, read_ms, read_at, true, miss_ms);
}

/// 判断一场能不能挂，把缺的档交给下单。返回交出去几档。
fn offer(eng: &Arc<Engine>, card: CardId, l: Arc<Listing>, read_ms: i64, read_at: Instant, fresh: bool, miss_ms: i64) -> usize {
    let live = eng.live();
    let s = &live.config.preopen;
    let wanted = wanted(eng, &live, card, &l.slug, l.start);
    if wanted.is_empty() {
        return 0;
    }
    if let Some(why) = candidate_problem(&l, eng.now(), &live.config.calendar, s) {
        if why == PROTOCOL_WORDS {
            eng.disc.skip_protocol(eng, &l.slug);
        } else {
            eng.disc.skip(&l.slug, why, eng.now());
        }
        return 0;
    }
    let n = wanted.len();
    for (key, level, price, shares) in wanted {
        eng.enqueue(Candidate { key, level, price, shares, listing: l.clone(), read_ms, read_at, fresh, miss_ms, epoch: live.epoch });
    }
    n
}

/// 一场里现在该挂、还没挂的档。
fn wanted(eng: &Engine, live: &Live, card: CardId, slug: &str, start: i64) -> Vec<(String, u32, Cents, u32)> {
    let now = eng.now();
    let list = {
        let mut st = eng.lock();
        if st.adopting > 0 || st.gate.card_stopped(card, start) || st.gate.card_held(card, start, now).is_some() || st.frozen_window(slug) {
            return vec![];
        }
        st.book.wanted_levels(slug, card, start, &live.config.preopen, now, |_| false).0
    };
    list.into_iter().filter(|w| !eng.queue.has(&w.0)).collect()
}

/// 每分钟全扫：每张卡自己往后读，跳过中间没发布的，防止哨兵漏掉哪一张。
async fn full_scan(eng: Arc<Engine>) {
    let live = eng.live();
    let cards: Vec<CardId> = live.config.preopen.markets.iter().collect();
    let gaps = gaps(&eng, &live);
    use futures_util::StreamExt;
    futures_util::stream::iter(cards.into_iter().map(|c| chase(eng.clone(), c, 0, if gaps.contains(&c) { GAP_LOOK } else { MISS_STOP })))
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
}

/// 等下一场等了太久的卡：往后多看一段。每张卡隔几分钟才算一次，一轮最多两张：整类市场停发时不能把读取额度吃光。
fn gaps(eng: &Engine, live: &Live) -> Vec<CardId> {
    let now = eng.now();
    let windows = eng.disc.windows(eng, live);
    let mut d = eng.disc.inner.lock();
    let mut firsts: BTreeMap<CardId, i64> = BTreeMap::new();
    for (card, start) in windows {
        if start > d.listed.get(&card).copied().unwrap_or(0) {
            firsts.entry(card).or_insert(start);
        }
    }
    let ahead = |c: CardId| live.config.preopen.timing(c, None).ahead_min * 60_000;
    let mut out: Vec<(i64, CardId)> = vec![];
    for (card, start) in firsts {
        // 该发布的时刻：进入范围之后，也要离上一场发布过了一个周期（交易所提前多久发布不一定和设置一样）
        let cycle = card.get().cycle_ms();
        let due = (start - ahead(card) + d.lag(Some(cycle)).map_or(0, |l| l.2)).max(d.listed_at.get(&card).map_or(0, |at| at + cycle));
        let late = now - due > GAP_MS;
        let last = d.gap_at.get(&card).copied().unwrap_or(0);
        if late && now - last >= GAP_MS {
            out.push((last, card));
        }
    }
    out.sort();
    out.truncate(2);
    out.into_iter()
        .map(|(_, card)| {
            d.gap_at.insert(card, now);
            card
        })
        .collect()
}

// --- 已发布的场次 -----------------------------------------------------------------------------------------------------------

/// 已发布、还缺档的场次补上；挂着的场次核对市场状态。
async fn known_pass(eng: Arc<Engine>) {
    let live = eng.live();
    let now = eng.now();
    // 一张卡缺哪些场、哪些挂着的该核对了
    #[derive(Default)]
    struct Need {
        missing: Vec<i64>,
        near: bool,
        far: bool,
        /// 核对状态：市场编号 → 场次链接、协议。
        check: BTreeMap<Arc<str>, (Arc<str>, Protocol)>,
    }
    let mut needs: BTreeMap<CardId, Need> = BTreeMap::new();
    let windows = eng.disc.windows(&eng, &live);
    for part in windows.chunks(64) {
        for (card, start) in part {
            if *start > eng.disc.listed(*card) {
                continue;
            }
            let slug = card.get().slug_of(*start);
            if eng.disc.inner.lock().skipped.get(&slug).is_some_and(|(at, _)| now - at < SKIP_RETRY_MS) {
                continue;
            }
            if !wanted(&eng, &live, *card, &slug, *start).is_empty() {
                needs.entry(*card).or_default().missing.push(*start);
            }
        }
        tokio::task::yield_now().await;
    }
    let old = eng.pick_working(|st, id, p| {
        let near = p.start_ms - now <= 3_600_000;
        let due = p.phase == Phase::Active && now - p.meta_ms >= if near { REFRESH_MS } else { REFRESH_FAR_MS };
        (due && !st.placing.contains(&id)).then(|| (p.card, near, p.clone()))
    });
    for (card, near, p) in old {
        let Some(card) = card else { continue };
        let n = needs.entry(card).or_default();
        (n.near, n.far) = (n.near || near, n.far || !near);
        n.check.insert(p.market_id.clone(), (p.window.clone(), if p.v2 { Protocol::Predict } else { Protocol::Legacy }));
    }
    let mut single: Vec<(CardId, i64)> = vec![];
    let mut checks: Vec<(Arc<str>, Arc<str>, Protocol)> = vec![];
    for (card, need) in needs {
        if eng.stopping() || eng.blocked().is_some() {
            return;
        }
        let whole = need.missing.len() >= 4 || need.far;
        let (at, all_at) = eng.disc.inner.lock().rounds_at.get(&card).copied().unwrap_or((0, 0));
        let usable = live.config.series_scan && eng.disc.inner.lock().no_series.get(&card).is_none_or(|t| now >= *t);
        if usable && (whole || need.near || !need.missing.is_empty()) {
            if now - if whole { all_at } else { at } < ROUNDS_GAP_MS {
                continue;
            }
            match rounds(&eng, card, whole).await {
                Ok(true) => {
                    // 系列里没列出来、或者没写状态的场次，还是按编号单独读
                    let st = eng.lock();
                    let unread = |slug: &str| st.book.window(slug).any(|(_, p)| p.phase == Phase::Active && p.meta_ms < now);
                    checks.extend(need.check.into_iter().filter(|(_, (slug, _))| unread(slug)).map(|(id, (slug, p))| (id, slug, p)));
                    continue;
                }
                Ok(false) => {
                    // 系列接口里一场都没有，可明明有已发布的：这张卡先改用逐场读
                    eng.disc.inner.lock().no_series.insert(card, eng.now() + 3_600_000);
                }
                Err(e) => {
                    if e.unprocessed() {
                        eng.disc.inner.lock().note = format!("{} 的系列没读到：{e}", card.get().label);
                        return;
                    }
                    eng.disc.inner.lock().no_series.insert(card, eng.now() + 600_000);
                    tracing::warn!("{} 的系列接口读不了（{e}），10 分钟内改为逐场读", card.get().label);
                }
            }
        }
        single.extend(need.missing.into_iter().map(|s| (card, s)));
        checks.extend(need.check.into_iter().map(|(id, (slug, p))| (id, slug, p)));
    }
    // 逐场补读：近的先来，一轮几个
    single.sort_by_key(|x| x.1);
    for (card, start) in single.into_iter().take(READS) {
        match ask(&eng, card, start, Class::Low).await {
            Ok(Some((l, read_ms, read_at))) => {
                eng.disc.inner.lock().keep(&l, read_ms);
                offer(&eng, card, l, read_ms, read_at, false, 0);
            }
            Ok(None) => eng.disc.skip(&card.get().slug_of(start), "已发布的场次读不到（404）", eng.now()),
            Err(e) => {
                eng.disc.inner.lock().note = format!("补读 {}：{e}", card.get().label);
                return;
            }
        }
    }
    for (id, slug, protocol) in checks.into_iter().take(READS) {
        match eng.api.market(&id, &slug, protocol, Class::Low).await {
            Ok(l) => check_states(&eng, &[Arc::new(l)], true).await,
            Err(e) => {
                eng.disc.inner.lock().note = format!("核对市场状态：{e}");
                return;
            }
        }
    }
}

/// 读一张卡的系列；返回有没有读到场次。
async fn rounds(eng: &Arc<Engine>, card: CardId, whole: bool) -> Result<bool, ApiError> {
    let live = eng.live();
    let series = card.get().series();
    let (mut after, mut any) = (String::new(), false);
    for page in 0..if whole { 10 } else { 1 } {
        let (list, cursor) = eng.api.rounds(&series, &after).await?;
        let (read_ms, read_at) = (eng.now(), Instant::now());
        any |= !list.is_empty();
        let list: Vec<Arc<Listing>> = list.into_iter().filter(|l| l.card == Some(card)).map(Arc::new).collect();
        {
            let mut d = eng.disc.inner.lock();
            let at = d.rounds_at.entry(card).or_default();
            at.0 = read_ms;
            if whole {
                at.1 = read_ms;
            }
            d.scanned_at = read_ms;
            for l in &list {
                d.keep(l, read_ms);
                if l.published_ms > 0 {
                    let entered = l.start - live.config.preopen.timing(card, None).ahead_min * 60_000;
                    d.learn(card.get().cycle_ms(), l.start, entered, l.published_ms);
                }
            }
        }
        check_states(eng, &list, false).await;
        let last = list.last().map_or(0, |l| l.start);
        for l in list {
            if l.start > eng.disc.listed(card) {
                // 新发布的由探测那一路接，免得两边抢；公开了好一会儿还没人接，说明中间缺了一段、探测卡在缺的那场
                if l.published_ms > 0 && read_ms - l.published_ms >= MISSED_MS {
                    take(eng, card, l.start, l, read_ms, read_at, 0);
                }
                continue;
            }
            offer(eng, card, l, read_ms, read_at, false, 0);
        }
        match cursor {
            Some(c) if last <= eng.now() + live.config.preopen.timing(card, None).ahead_min * 60_000 => after = c,
            _ => break,
        }
        if page > 0 {
            eng.clock.sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(any)
}

/// 用刚读到的市场状态核对挂着的单：撮合开了的记下时刻，不再接受下单的撤掉。
/// `sure`：按编号单独读的那一场。系列接口里没写状态的不算读过，等单独读时再定。
async fn check_states(eng: &Arc<Engine>, list: &[Arc<Listing>], sure: bool) {
    let now = eng.now();
    let mut gone: Vec<(Vec<u64>, String)> = vec![];
    let mut opened = vec![];
    {
        let mut st = eng.lock();
        for l in list {
            let rows: Vec<u64> =
                st.book.window(&l.slug).filter(|(id, p)| p.phase == Phase::Active && !st.placing.contains(id)).map(|x| x.0).collect();
            if rows.is_empty() {
                continue;
            }
            if !sure && (l.status.is_empty() || l.trading.is_empty()) {
                continue;
            }
            let open = l.trading.eq_ignore_ascii_case("OPEN");
            for id in &rows {
                let first = open && st.book.get(*id).is_some_and(|p| p.open_seen_ms == 0);
                st.book.touch(*id, |p| p.meta_ms = now);
                if first {
                    st.book.edit(*id, |p| p.open_seen_ms = now);
                    if st.book.get(*id).is_some_and(|p| p.fresh) && opened.last() != Some(&(l.slug.clone(), l.market_id.clone())) {
                        opened.push((l.slug.clone(), l.market_id.clone()));
                    }
                }
            }
            let ok = l.status.eq_ignore_ascii_case("REGISTERED")
                && matches!(l.trading.to_ascii_uppercase().as_str(), "OPEN" | "MATCHING_NOT_ENABLED");
            if !ok {
                let word = |s: &str| if s.is_empty() { "?".to_string() } else { s.to_uppercase() };
                gone.push((rows, format!("市场状态 {} / {}", word(&l.status), word(&l.trading))));
            }
        }
    }
    for (slug, id) in opened {
        crate::review::queue::look_open(eng, slug, id);
    }
    for (rows, why) in gone {
        tracing::warn!("{why}：撤掉这一场的挂单");
        eng.withdraw(rows, &why, false, None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_798_048_800_000;

    fn btc() -> CardId {
        CardId::of_key("BTC-5M").unwrap()
    }

    #[test]
    fn probing_quickens_when_a_listing_is_near() {
        let mut d = Inner::default();
        let cards = [btc()];
        // 刚进入范围：没学到延迟之前从头快查
        assert_eq!(d.pace(T, &cards, T, 5_000, Some(200)).0, SPRINT_MS);
        assert_eq!(d.pace(T + LATE_MS + 1, &cards, T, 5_000, Some(200)).0, PROBE_MS);
        // 学到 85 秒左右发布之后：先慢查，快到时加密，最可能的几秒最密
        for (i, lag) in [84_000, 85_000, 85_200, 86_000, 85_500].into_iter().enumerate() {
            d.learn(300_000, 1 + i as i64, 0, lag);
        }
        assert_eq!(d.pace(T + 10_000, &cards, T, 5_000, Some(200)).0, PROBE_MS);
        assert_eq!(d.pace(T + 70_000, &cards, T, 5_000, Some(200)).0, SPRINT_MS);
        let (gap, class) = d.pace(T + 84_500, &cards, T, 5_000, Some(200));
        assert_eq!((gap, class), (166, Class::Fresh));
        // 额度快用完时自动放慢，不超过每 100 毫秒一次
        assert_eq!(d.pace(T + 84_500, &cards, T, 5_000, Some(10)).0, SPRINT_MS);
        assert_eq!(d.pace(T + 84_500, &cards, T, 5_000, Some(4_000)).0, FOCUS_MS);
        // 上次发布一个周期后也算快到了
        d.listed_at.insert(btc(), T);
        assert_eq!(d.pace(T + 300_000 - EARLY_MS, &cards, T - 900_000, 5_000, None).0, SPRINT_MS);
    }

    #[test]
    fn each_cycle_learns_its_own_delay() {
        let mut d = Inner::default();
        let hour = CardId::of_key("BTC-1H").unwrap();
        for i in 0..6i64 {
            d.learn(300_000, 1 + i, 0, 54_000 + i * 100);
            d.learn(3_600_000, 1 + i, 0, 264_000 + i * 100);
            d.learn(300_000, 1 + i, 0, 1); // 同一场只学一次
        }
        d.learn(300_000, 99, 0, 3_600_000); // 晚得离谱的不学
        assert_eq!(d.lag(Some(300_000)), Some((54_000, 54_300, 54_500)));
        assert_eq!(d.lag(Some(3_600_000)), Some((264_000, 264_300, 264_500)));
        // 五分钟卡在 54 秒附近最密，小时卡这时还不急
        assert_eq!(d.pace(T + 54_200, &[btc()], T, 5_000, Some(4_000)).0, FOCUS_MS);
        assert_eq!(d.pace(T + 54_200, &[hour], T, 5_000, Some(4_000)).0, PROBE_MS);
        assert_eq!(d.pace(T + 264_200, &[hour], T, 5_000, Some(4_000)).0, FOCUS_MS);
        // 早该发布了还没有：放慢，省下额度
        assert_eq!(d.pace(T + 54_500 + GIVE_UP_MS + 1, &[btc()], T, 5_000, Some(4_000)), (PROBE_LATE_MS, Class::Low));
    }

    #[test]
    fn listings_on_the_beat_are_met_on_time() {
        // 交易所只提前两小时发布，设置里却是一天：进入范围到发布隔了二十多个小时，学不到，只能照着上一场对准
        let hour = CardId::of_key("BTC-1H").unwrap();
        let mut d = Inner::default();
        let ask = |d: &Inner, now: i64| d.pace(now, &[hour], now - 79_200_000, 5_000, Some(4_000));
        d.note_listing(hour, T - 3_600_000, Some(T - 10_800_000));
        assert_eq!(ask(&d, T - 7_200_000 + 200), (FOCUS_MS, Class::Fresh), "只见过一场，也先照它试一次");
        for (i, late) in [0, 20, -300, 40].into_iter().enumerate() {
            d.note_listing(hour, T + i as i64 * 3_600_000, Some(T + i as i64 * 3_600_000 - 7_200_000 + late));
        }
        let next = d.listed_at[&hour] + 3_600_000;
        assert_eq!(ask(&d, next - 60_000), (PROBE_LATE_MS, Class::Low), "没到点时慢慢问");
        assert_eq!(ask(&d, next - 10_000), (SPRINT_MS, Class::Fresh));
        assert_eq!(ask(&d, next - 500), (FOCUS_MS, Class::Fresh), "到点前后最密");
        assert_eq!(ask(&d, next + 5_000), (SPRINT_MS, Class::Fresh));
        // 不准点的不凭它加密
        d.note_listing(hour, T + 4 * 3_600_000, Some(next + 9_000));
        assert_eq!(ask(&d, next + 9_000 + 3_600_000), (SPRINT_MS, Class::Fresh));
    }

    #[test]
    fn listings_move_the_horizon() {
        let mut d = Inner::default();
        // 启动时一口气补读的旧场次：不知道什么时候发布的，不能拿来算规律
        d.note_listing(btc(), T, None);
        d.note_listing(btc(), T + 300_000, None);
        assert_eq!((d.listed[&btc()], d.listed_at.len(), d.lags.len()), (T + 300_000, 0, 0));
        d.note_listing(btc(), T + 600_000, Some(1_000));
        d.note_listing(btc(), T + 900_000, Some(302_500));
        assert_eq!((d.listed[&btc()], d.lags[&300_000].beats.back()), (T + 900_000, Some(&1_500)));
        d.note_listing(btc(), T, Some(400_000));
        assert_eq!((d.listed[&btc()], d.listed_at[&btc()]), (T + 900_000, 302_500), "旧的场次不往回退");
        // 中间缺了几场的不比
        d.note_listing(btc(), T + 1_800_000, Some(900_000));
        assert_eq!((d.lags[&300_000].beats.len(), d.listed_at[&btc()]), (1, 900_000));
    }
}
