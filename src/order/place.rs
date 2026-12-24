//! 下单：候选排队，过闸，算哈希，落盘，签名，两边并发发送，按应答记账。
//!
//! 顺序是安全的关键：先在账本里占住钱和位置 → 落盘成功 → 才允许把请求写进网络。
//! 应答说不清的（超时、断线、5xx）一律记“结果未知”，只按哈希去查，绝不重新签名再发。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::Map;

use crate::cancel;
use crate::engine::{Engine, Live, Seen, State};
use crate::market::listing::{Listing, Protocol};
use crate::market::rules::{candidate_problem, Window, PROTOCOL_WORDS};
use crate::metrics::{Count, Stage};
use crate::network::api::{ApiError, ErrKind, Placed};
use crate::network::conn::Trip;
use crate::network::pacer::Class;
use crate::order::book::Rid;
use crate::order::pair::{Leg, LegState, Pair, Phase, Side};
use crate::order::refusal::DUPLICATE_WORDS;
use crate::signing::contracts::Venue;
use crate::signing::order::{amounts, salt, Hashed, OrderDraft};
use crate::util::num::{Cents, Shares, Usd};

/// 暂时不能挂的，多久再试。
const HOLD_RETRY_MS: i64 = 5_000;
const BALANCE_RETRY_MS: i64 = 60_000;
const ERROR_RETRY_MS: i64 = 30_000;
/// 场次信息多新就直接用来下单。
const FRESH_MS: i64 = 15_000;
/// 离开场还远的，十分钟内的也可以用。
const REUSE_MS: i64 = 600_000;
const NEAR_MS: i64 = 1_800_000;
/// 发布时抓到的场次排在积压前面。
const FRESH_FIRST: i64 = 10_000_000_000_000;
/// 新发布场次更深的档让第一档先走这么久。
const FRESH_DEEP_WAIT_MS: i64 = 3_000;
/// 上一次查“还没有”到这次查到不超过这么久，才算抓到了发布时刻。
const FRESH_GAP_MS: i64 = 60_000;
/// 同时处理的第一档新单。
const FRESH_PARALLEL: usize = 64;

/// 排队等着挂的一档。
#[derive(Clone, Debug)]
pub struct Candidate {
    pub key: String,
    pub level: u32,
    pub price: Cents,
    pub shares: u32,
    pub listing: Arc<Listing>,
    /// 场次信息读到的时刻。
    pub read_ms: i64,
    pub read_at: Instant,
    /// 刚发布就被查到。
    pub fresh: bool,
    /// 最近一次查还没发布的时刻；0 = 不知道。
    pub miss_ms: i64,
    pub epoch: u64,
}

impl Candidate {
    /// 排队的先后，和原项目一样：发布时抓到的在积压前面，然后开场近的在前，同一场里浅的档在前。
    fn rank(&self) -> i64 {
        self.listing.start - if self.fresh { FRESH_FIRST } else { 0 } + self.level as i64
    }
    fn shares(&self) -> Shares {
        Shares::whole(self.shares as u64)
    }
    fn side_usd(&self) -> Usd {
        self.price.cost(self.shares())
    }
}

#[derive(Default)]
struct Inner {
    ready: BTreeMap<(i64, String), Candidate>,
    parked: BTreeMap<(i64, String), Candidate>,
    /// 排队、停放、正在下的全部键。
    keys: HashSet<String>,
    /// 等余额的：键 → （时刻, 原因, 场次名）。
    room: HashMap<String, (i64, String, String)>,
    /// 停放着的为什么在等。
    why: HashMap<String, String>,
    running: usize,
    fresh_running: usize,
}

#[derive(Default)]
pub struct Queue(Mutex<Inner>);

/// 队列现状，给状态页。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct QueueStatus {
    pub ready: usize,
    pub parked: usize,
    pub running: usize,
    pub waiting_balance: usize,
    pub balance_why: String,
}

impl Queue {
    pub fn has(&self, key: &str) -> bool {
        self.0.lock().keys.contains(key)
    }
    /// 这一档在排队的话，在等什么。
    pub fn why(&self, key: &str) -> Option<String> {
        let q = self.0.lock();
        q.keys.contains(key).then(|| q.why.get(key).cloned().unwrap_or_else(|| "排队下单中".into()))
    }
    pub fn len(&self) -> usize {
        let q = self.0.lock();
        q.ready.len() + q.parked.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// 真正在排队、马上能挂的。停放着等钱、等时间的不算：它们可能一等就是一天。
    pub fn backlog(&self) -> usize {
        self.0.lock().ready.len()
    }

    pub fn status(&self) -> QueueStatus {
        let q = self.0.lock();
        let why = q.room.values().max_by_key(|r| r.0).map(|(_, why, name)| format!("{name}：{why}")).unwrap_or_default();
        QueueStatus {
            ready: q.ready.len(),
            parked: q.parked.len(),
            running: q.running + q.fresh_running,
            waiting_balance: q.room.len(),
            balance_why: why,
        }
    }

    /// 设置变了、停止挂单：清空还没开始的。
    pub fn clear(&self) {
        let mut q = self.0.lock();
        let waiting: Vec<String> = q.ready.values().chain(q.parked.values()).map(|c| c.key.clone()).collect();
        for k in &waiting {
            q.keys.remove(k);
        }
        q.ready.clear();
        q.parked.clear();
        q.room.clear();
        q.why.clear();
    }

    /// 取下一个可以开始的，按 [`Candidate::rank`] 的先后；没有时返回最近一个停放到点的时刻。
    fn next(&self, now: i64, limit: usize) -> Result<Candidate, Option<i64>> {
        let mut q = self.0.lock();
        while let Some(e) = q.parked.first_entry().filter(|e| e.key().0 <= now) {
            let c = e.remove();
            q.ready.insert((c.rank(), c.key.clone()), c);
        }
        if q.running >= limit {
            return Err(None);
        }
        match q.ready.pop_first() {
            Some((_, c)) => {
                q.running += 1;
                Ok(c)
            }
            None => Err(q.parked.first_key_value().map(|(k, _)| k.0)),
        }
    }
}

/// 占着的一个下单位置。怎么结束都要还，中途崩溃也一样。
struct Slot {
    eng: Arc<Engine>,
    key: String,
    fresh_lane: bool,
    /// 过一会儿再试的：（候选, 时刻）。
    again: Option<(Candidate, i64)>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let epoch = self.eng.live().epoch;
        let mut q = self.eng.queue.0.lock();
        *(if self.fresh_lane { &mut q.fresh_running } else { &mut q.running }) -= 1;
        match self.again.take().filter(|(c, _)| c.epoch == epoch) {
            Some((c, until)) => drop(q.parked.insert((until, c.key.clone()), c)),
            None => {
                q.keys.remove(&self.key);
                q.room.remove(&self.key);
                q.why.remove(&self.key);
            }
        }
        drop(q);
        self.eng.bells.place.notify_one();
    }
}

/// 正在发送的一条记录。正常收尾时由 [`finish`] 放开；中途崩溃时当作结果未知，交给撤单循环去撤和核对。
struct Sending(Arc<Engine>, Rid);

impl Drop for Sending {
    fn drop(&mut self) {
        let mut st = self.0.lock();
        if !st.placing.remove(&self.1) {
            return;
        }
        st.book.edit(self.1, |p| {
            p.phase = Phase::Closing;
            p.reason = "下单中途出错，按哈希核对".into();
            p.retry_ms = 0;
            p.legs_mut().filter(|(_, l)| l.state == LegState::Placing).for_each(|(_, l)| l.state = LegState::Unknown);
        });
        drop(st);
        self.0.bells.cancel.notify_one();
    }
}

enum Done {
    Finished,
    Again(i64),
}

/// 现在不能挂的原因。
enum Stop {
    /// 不用挂了。
    Finished,
    /// 正在按新设置重新认领挂着的单，马上就好。
    Soon,
    /// 暂停、快照、冷却、卡片暂停。
    Held,
    /// 钱不够。
    Budget(String),
    /// 这一场的挂单合计会超过余额。
    Room(String),
}

impl Engine {
    /// 收下一档候选。刚发布的第一档不排队，马上开始；启动时补读的按先后排队。
    pub fn enqueue(self: &Arc<Self>, c: Candidate) {
        // 真是刚发布的：上一次查还没有，或者交易所写着刚公开。启动时补读的不算
        let new = c.miss_ms > 0 || c.listing.published_ms > 0 && self.now() - c.listing.published_ms <= FRESH_GAP_MS;
        // 现在整个不挂（比如刚启动、快照还没读到）的话也去排队：放开时按先后来，不能让后读到的抢了先
        let now_first = new && c.fresh && c.level == 0 && self.hold().is_none();
        {
            let mut q = self.queue.0.lock();
            if !q.keys.insert(c.key.clone()) {
                return;
            }
            if now_first && q.fresh_running < FRESH_PARALLEL {
                q.fresh_running += 1;
            } else if c.fresh && c.level > 0 {
                q.why.insert(c.key.clone(), "更深的档晚几秒挂，让第一档先走".into());
                q.parked.insert((self.now() + FRESH_DEEP_WAIT_MS, c.key.clone()), c);
                drop(q);
                self.bells.place.notify_one();
                return;
            } else {
                q.ready.insert((c.rank(), c.key.clone()), c);
                drop(q);
                self.bells.place.notify_one();
                return;
            }
        }
        self.start(c, true);
    }

    fn start(self: &Arc<Self>, c: Candidate, fresh_lane: bool) {
        let me = self.clone();
        self.spawn(&self.core, "下单", async move {
            let mut slot = Slot { eng: me.clone(), key: c.key.clone(), fresh_lane, again: None };
            let again = match attempt(&me, &c).await {
                Ok(Done::Finished) => None,
                Ok(Done::Again(ms)) => Some(ms),
                Err(why) => {
                    me.queue.0.lock().why.insert(c.key.clone(), format!("上次没成（{}），马上再试", crate::util::text::brief(&why, 60)));
                    me.note_error(format!("挂单 {} 第 {} 档：{why}", c.listing.slug, c.level + 1));
                    Some(ERROR_RETRY_MS)
                }
            };
            slot.again = again.map(|ms| (c, me.now() + ms));
        });
    }

    fn place_workers(&self) -> usize {
        let pace: f64 = self.api.keys().iter().map(|k| k.budget.paces().0).sum();
        ((pace / 60.0).ceil() as usize).clamp(4, 24)
    }
}

/// 等钱、等条件的候选约在同一刻一起醒（每 5 秒一次），醒来按先后轮：空出来的钱给最近的场次，而不是谁碰巧先醒。
/// 返回离那一刻还有多久；`wait`：至少先等这么久。
fn next_round(now: i64, wait: i64) -> i64 {
    ((now + wait).div_euclid(HOLD_RETRY_MS) + 1) * HOLD_RETRY_MS - now
}

/// 排队候选的派发循环。
pub async fn run(eng: Arc<Engine>) {
    let mut looked = 0u32;
    // 这一轮里已经有排在前面的因为钱不够被拒：（第几轮, 每边多少钱起, 原因）。钱在轮到一半时空出来，也留到下一轮从头给
    let mut short: Option<(i64, Usd, String)> = None;
    while !eng.stopping() {
        // 暂停挂单时不取：取出来也只能放回去
        if eng.hold().is_some() {
            eng.ring_or(&eng.bells.place, 500).await;
            continue;
        }
        let now = eng.now();
        match eng.queue.next(now, eng.place_workers()) {
            Ok(c) => {
                // 先在这里一个一个按顺序看能不能挂：等钱的可能有几千个，不必每个都起一个任务，也不会互相抢先
                let live = eng.live();
                let mut stop = if c.epoch == live.epoch { admit(&eng, &eng.lock(), &live, &c).err() } else { None };
                let (round, side) = (now.div_euclid(HOLD_RETRY_MS), c.side_usd());
                let earlier = short.as_ref().filter(|x| x.0 == round);
                match &stop {
                    Some(Stop::Finished) => {}
                    Some(Stop::Budget(why)) if earlier.is_none_or(|x| side < x.1) => short = Some((round, side, why.clone())),
                    _ => {
                        if let Some(x) = earlier.filter(|x| side >= x.1) {
                            stop = Some(Stop::Budget(x.2.clone()));
                        }
                    }
                }
                match stop {
                    None => eng.start(c, false),
                    Some(stop) => {
                        let mut slot = Slot { eng: eng.clone(), key: c.key.clone(), fresh_lane: false, again: None };
                        if let Done::Again(ms) = eng.put_off(&c, stop) {
                            slot.again = Some((c, now + ms));
                        }
                    }
                }
                looked = looked.wrapping_add(1);
                if looked.is_multiple_of(32) {
                    tokio::task::yield_now().await;
                }
            }
            Err(at) => eng.ring_or(&eng.bells.place, at.map_or(1_000, |t| (t - now).clamp(1, 1_000))).await,
        }
    }
}

/// 签名前准备好的两边。
struct Drafts {
    v2: bool,
    venue: Venue,
    window: Window,
    attempt: u32,
    fee_bps: u32,
    amounts: crate::signing::order::Amounts,
    sides: [(Arc<str>, i64, u64, Hashed); 2],
}

impl Drafts {
    fn order(&self, i: usize) -> OrderDraft<'_> {
        let (token, _, salt, _) = &self.sides[i];
        OrderDraft { venue: self.venue, token, amounts: self.amounts, expires: self.window.expires, salt: *salt, fee_bps: self.fee_bps }
    }
}

fn build(eng: &Engine, live: &Live, c: &Candidate, l: &Listing, attempt: u32) -> Result<Drafts, String> {
    let card = l.card.ok_or("不是涨跌卡")?;
    let sides = l.sides()?;
    let v2 = l.protocol == Protocol::Predict;
    let venue = if v2 { Venue::Predict } else { Venue::legacy(l.neg_risk, l.yield_bearing) };
    let window = Window::new(card, l.start, &live.config.preopen);
    let money = amounts(v2, c.price, c.shares())?;
    let fee_bps = l.fee_bps.unwrap_or(0);
    let shares = c.shares().to_string();
    let mut made = Vec::with_capacity(2);
    for o in sides {
        let salt = salt(
            live.config.identity.chain_id,
            eng.wallet.maker_lower(),
            &l.market_id,
            &o.token,
            window.expires,
            c.price,
            &shares,
            c.level,
            attempt,
        );
        let draft = OrderDraft { venue, token: &o.token, amounts: money, expires: window.expires, salt, fee_bps };
        let hashed = draft.hashed(&eng.wallet).map_err(|e| e.to_string())?;
        made.push((o.token.clone(), o.index_set, salt, hashed));
    }
    let sides: [_; 2] = made.try_into().map_err(|_| "缺少一边")?;
    Ok(Drafts { v2, venue, window, attempt, fee_bps, amounts: money, sides })
}

fn record(live: &Live, c: &Candidate, l: &Listing, d: &Drafts, now: i64) -> Pair {
    let w = &d.window;
    let leg = |i: usize| {
        let (token, set, _, h) = &d.sides[i];
        Leg::new(h.hash.clone(), token.clone(), *set, h.record.clone(), d.v2.then_some(d.fee_bps))
    };
    let caught = c.fresh && c.miss_ms > 0 && (0..=FRESH_GAP_MS).contains(&(c.read_ms - c.miss_ms));
    Pair {
        slug: c.key.as_str().into(),
        window: l.slug.clone(),
        key: w.card.get().key.into(),
        card: Some(w.card),
        market_id: l.market_id.clone(),
        start_ms: w.start_ms,
        end_ms: w.end_ms,
        cancel_ms: w.cancel_ms,
        expires: w.expires,
        day: w.day.clone(),
        name: w.name.clone(),
        level: c.level,
        attempt: d.attempt,
        price: c.price,
        shares: c.shares(),
        phase: Phase::Active,
        up: Some(leg(0)),
        down: Some(leg(1)),
        created_ms: now,
        tries: 0,
        retry_ms: 0,
        open_seen_ms: if l.trading.eq_ignore_ascii_case("OPEN") { now } else { 0 },
        seen_ms: c.read_ms,
        placed_ms: 0,
        miss_ms: if caught { c.miss_ms } else { 0 },
        listed_ms: if caught {
            if l.published_ms > 0 {
                l.published_ms
            } else {
                l.created_ms
            }
        } else {
            0
        },
        fresh: caught,
        v2: d.v2,
        cap_off: !live.config.preopen.balance_cap,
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
        meta_ms: c.read_ms,
        checked_ms: 0,
        extra: Map::new(),
    }
}

/// 现在能不能开始挂这一档；能的话给出这次的尝试编号。
fn admit(eng: &Engine, st: &State, live: &Live, c: &Candidate) -> Result<u32, Stop> {
    let l = &c.listing;
    let (now, Some(card)) = (eng.now(), l.card) else { return Err(Stop::Finished) };
    if st.adopting > 0 {
        return Err(Stop::Soon);
    }
    // 过了新挂截止就不用再等了；按旧档位表保持原样的场次不加档
    let late = l.start - now < live.config.preopen.timing(card, None).entry_cutoff() * 1000;
    let held = st.book.at(&c.key).is_some_and(|p| !st.book.supersedable(p, &live.config.preopen, now));
    if late || held || st.gate.card_stopped(card, l.start) || st.frozen_now(&l.slug) {
        return Err(Stop::Finished);
    }
    let side = c.side_usd();
    eng.judge(st, live, |j| {
        if j.hold().is_some() || st.gate.card_held(card, l.start, now).is_some() {
            return Err(Stop::Held);
        }
        j.budget_problem(side).map_or(Ok(()), |why| Err(Stop::Budget(why)))?;
        j.room_problem(&l.slug, &l.market_id, side + side).map_or(Ok(()), |why| Err(Stop::Room(why)))
    })?;
    Ok(st.book.next_attempt(&c.key))
}

impl Engine {
    /// 记下为什么没挂，返回多久再试。
    fn put_off(&self, c: &Candidate, stop: Stop) -> Done {
        let now = self.now();
        match stop {
            Stop::Finished => Done::Finished,
            Stop::Soon => Done::Again(20),
            Stop::Held => Done::Again(next_round(now, 0)),
            Stop::Budget(why) => {
                self.queue.0.lock().why.insert(c.key.clone(), why.clone());
                self.latest.lock().budget = Some((now, why));
                Done::Again(next_round(now, 0))
            }
            Stop::Room(why) => {
                let name = c.listing.card.map(|k| k.get().window_name(c.listing.start)).unwrap_or_default();
                let mut q = self.queue.0.lock();
                q.why.insert(c.key.clone(), why.clone());
                q.room.insert(c.key.clone(), (now, why, name));
                Done::Again(next_round(now, BALANCE_RETRY_MS))
            }
        }
    }
}

/// 在一次加锁里完成：重新过闸、旧记录让位、占住钱和位置。返回 None = 编号变了，重来一次。
fn reserve(eng: &Engine, live: &Live, c: &Candidate, l: &Listing, d: &Drafts) -> Result<Option<(Rid, Arc<Pair>)>, Stop> {
    let mut guard = eng.lock();
    let st = &mut *guard;
    if admit(eng, st, live, c)? != d.attempt {
        return Ok(None);
    }
    if let Some(old) = st.book.find(&c.key) {
        if !st.book.step_aside(old) || st.book.next_attempt(&c.key) != d.attempt {
            return Ok(None);
        }
    }
    let mut p = record(live, c, l, d, eng.now());
    p.legs_mut().for_each(|(_, l)| l.state = LegState::Placing);
    let Some(id) = st.book.insert(p) else { return Err(Stop::Finished) };
    let p = st.book.get(id).expect("刚放进去").clone();
    if eng.judge(st, live, |j| j.before_send(&p, c.epoch)).is_some() {
        st.book.remove(id, false); // 还没落盘，直接拿掉
        return Err(Stop::Held);
    }
    st.placing.insert(id);
    Ok(Some((id, p)))
}

async fn attempt(eng: &Arc<Engine>, c: &Candidate) -> Result<Done, String> {
    let began = Instant::now();
    let live = eng.live();
    if c.epoch != live.epoch {
        return Ok(Done::Finished);
    }
    let admitted = admit(eng, &eng.lock(), &live, c);
    let attempt = match admitted {
        Ok(n) => n,
        Err(stop) => return Ok(eng.put_off(c, stop)),
    };
    let mut risk = began.elapsed();

    // 场次信息：刚读到的直接用；放久了的重新读市场详情
    let age = eng.now() - c.read_ms;
    let near = c.listing.start - eng.now() <= NEAR_MS;
    let mut read_net = Duration::ZERO;
    let listing = if c.listing.complete && age <= FRESH_MS {
        c.listing.clone()
    } else if let Some(l) = eng.disc.kept(&c.listing.market_id, eng.now(), if near { FRESH_MS } else { REUSE_MS }) {
        l
    } else {
        let t = Instant::now();
        let class = if c.fresh { Class::Fresh } else { Class::Low };
        let l = eng.disc.details(eng, &c.listing, class).await.map_err(|e| e.to_string())?;
        read_net = t.elapsed();
        l
    };
    let t = Instant::now();
    if let Some(why) = candidate_problem(&listing, eng.now(), &live.config.calendar, &live.config.preopen) {
        if why == PROTOCOL_WORDS {
            eng.disc.skip_protocol(eng, &listing.slug);
        } else {
            eng.disc.skip(&listing.slug, why, eng.now());
        }
        return Ok(Done::Finished);
    }
    eng.metrics.record(Stage::Verify, t.elapsed());

    let t = Instant::now();
    let drafts = build(eng, &live, c, &listing, attempt)?;
    eng.metrics.record(Stage::Build, t.elapsed());

    // 授权额度：读数新的直接用，旧一点的先用着、后台重读
    let t = Instant::now();
    eng.allowance_ok(drafts.venue, c.side_usd() + c.side_usd()).await?;
    let waited = t.elapsed();

    // 占住：重新过一遍闸，进账本，两边先记成“正在发送”
    let t = Instant::now();
    let (id, pair) = match reserve(eng, &live, c, &listing, &drafts) {
        Ok(Some(x)) => x,
        Ok(None) => return Ok(Done::Again(1)),
        Err(stop) => return Ok(eng.put_off(c, stop)),
    };
    let _sending = Sending(eng.clone(), id);
    if eng.bells.trip_up.swap(false, std::sync::atomic::Ordering::Relaxed) {
        panic!("测试：下单中途崩溃");
    }
    risk += t.elapsed();
    eng.metrics.record(Stage::Risk, risk);

    // 落盘和签名同时进行；落盘成功才往外发
    let t = Instant::now();
    let saved = eng.store.commit(pair);
    let signed: Result<Vec<Bytes>, String> =
        (0..2).map(|i| drafts.order(i).request(&eng.wallet, &drafts.sides[i].3).map(Bytes::from).map_err(|e| e.to_string())).collect();
    eng.metrics.record(Stage::Sign, t.elapsed());
    let written = saved.await.unwrap_or_else(|_| Err("写入线程已停止".into()));
    eng.metrics.record(Stage::Persist, t.elapsed());
    let bodies = match (written, signed) {
        (Ok(()), Ok(b)) => b,
        (w, s) => {
            let mut st = eng.lock();
            st.placing.remove(&id);
            eng.drop_row(&mut st, id);
            return Err(w.err().map(|e| format!("记录没写进账本，没有发单：{e}")).or(s.err()).unwrap_or_default());
        }
    };
    let ready = began.elapsed() - read_net - waited;
    send_both(eng, c, id, drafts.v2, bodies, ready).await;
    Ok(Done::Finished)
}

/// 两边并发发出，记下应答，再收尾。
async fn send_both(eng: &Arc<Engine>, c: &Candidate, id: Rid, v2: bool, bodies: Vec<Bytes>, ready: Duration) {
    let class = if c.fresh && c.level == 0 { Class::Fresh } else { Class::Normal };
    let pledge = eng.api.pick_for_pair();
    let handed = Instant::now();
    let gate = || {
        pledge.taken();
        let live = eng.live();
        let st = eng.lock();
        let Some(p) = st.book.get(id).cloned() else { return Some("记录已经不在账本里，不发送".into()) };
        eng.judge(&st, &live, |j| j.before_send(&p, c.epoch))
    };
    let one = |side: Side, body: Bytes| {
        let (key, gate) = (&pledge.key, &gate);
        async move {
            let result = eng.api.place(key, v2, body, class, gate).await;
            if let Ok((_, trip)) = &result {
                // 本地耗时：拿到场次信息到写进套接字，去掉等额度的部分
                eng.metrics.record(Stage::LocalPlace, ready + (trip.wire - trip.called));
            }
            note_answer(eng, id, side, result)
        }
    };
    let mut bodies = bodies.into_iter();
    let (up, down) = (bodies.next().unwrap_or_default(), bodies.next().unwrap_or_default());
    tokio::join!(one(Side::Up, up), one(Side::Down, down));
    finish(eng, c, id, handed).await;
}

/// 一边的应答记进账本。
fn note_answer(eng: &Arc<Engine>, id: Rid, side: Side, result: Result<(Placed, Trip), ApiError>) {
    let now = eng.now();
    let unknown = {
        let mut st = eng.lock();
        st.book.edit(id, |p| {
            settle_answer(p, side, result, now);
            p.leg(side).is_some_and(|l| l.state == LegState::Unknown)
        })
    };
    if unknown == Some(true) {
        eng.metrics.add(Count::PlaceUnknown, 1);
    }
}

fn settle_answer(p: &mut Pair, side: Side, result: Result<(Placed, Trip), ApiError>, now: i64) {
    let Some(leg) = p.leg_mut(side) else { return };
    let mut refused = false;
    match result {
        Ok((placed, _)) => {
            leg.id = placed.id;
            leg.api_hash = placed.hash;
            if leg.state == LegState::Placing {
                leg.state = LegState::Open; // 期间被别处按哈希撤掉的保持撤掉
            }
            return;
        }
        Err(_) if leg.state != LegState::Placing || !leg.id.is_empty() => {
            // 请求还没应答时，别处已经按哈希查清了这张单：以那边为准
        }
        Err(e) => {
            let low = e.text.to_lowercase();
            (leg.state, leg.limited) = match e.kind {
                ErrKind::NotSent | ErrKind::NoLogin | ErrKind::DryRun | ErrKind::Held => (LegState::NotSent, false),
                ErrKind::Access if e.status == 401 => (LegState::NotSent, false), // 凭证不认：这张单根本没进去
                ErrKind::Cooling => (LegState::NotSent, true),
                ErrKind::Limited => (LegState::Rejected, true),
                ErrKind::Refused | ErrKind::Access | ErrKind::Missing
                    if e.status != 409 && !DUPLICATE_WORDS.iter().any(|w| low.contains(w)) =>
                {
                    refused = true;
                    (LegState::Rejected, false)
                }
                _ => (LegState::Unknown, false),
            };
            leg.error = e.text;
        }
    }
    if refused {
        p.refused_ms = now;
    }
    p.phase = Phase::Closing;
}

/// 两边都有应答之后：从没发出去的删掉；单边的、过了点的马上撤。
async fn finish(eng: &Arc<Engine>, c: &Candidate, id: Rid, handed: Instant) {
    let live;
    let now = eng.now();
    let mut withdraw: Option<(String, bool)> = None;
    let mut placed = None;
    {
        let mut guard = eng.lock();
        let st = &mut *guard;
        st.placing.remove(&id);
        // 从“正在发送”里拿掉之后再看设置：改设置的那一路从此会照顾到它，两边不会都漏
        live = eng.live();
        let Some(p) = st.book.get(id).cloned() else { return };
        let nothing = p.legs().all(|(_, l)| matches!(l.state, LegState::Prepared | LegState::NotSent) || l.limited);
        if nothing && p.reason.is_empty() {
            let why = p.legs().map(|(_, l)| l.error.clone()).find(|e| !e.is_empty()).unwrap_or_default();
            eng.drop_row(st, id);
            drop(guard);
            tracing::warn!("{p} 没有发出：{why}");
            eng.latest.lock().error = Some((now, format!("{p} 没有发出：{why}")));
            eng.bells.scan.notify_one();
            return;
        }
        if p.legs().any(|(_, l)| l.state == LegState::Open) {
            let over = st.book.market_bids(&p.window, &p.market_id, false) > st.gate.snap.balance;
            st.book.edit(id, |p| {
                p.placed_ms = now;
                p.bids_over = Some(over);
            });
            if p.phase == Phase::Active {
                placed = Some(p.clone());
            }
        }
        let card_stop = p.card.filter(|k| st.gate.card_stopped(*k, p.start_ms));
        let stopped = eng.judge(st, &live, |j| j.withdrawing());
        let active = p.phase == Phase::Active;
        if !active || now >= p.cancel_ms || stopped.is_some() || card_stop.is_some() {
            let why = match card_stop.filter(|_| active) {
                Some(k) => eng.judge(st, &live, |j| j.card_stop_text(k)),
                None => stopped.filter(|_| active).unwrap_or_else(|| cancel::ONE_SIDE.into()),
            };
            withdraw = Some((why, active));
        }
    }
    if let Some(p) = &placed {
        // 更深的档故意晚几秒才挂，不算进这个数
        let chain = c.fresh && p.level == 0;
        if chain {
            eng.metrics.record(Stage::SeenToPlaced, c.read_at.elapsed());
        }
        eng.latest.lock().placed = Some(Seen {
            at: now,
            name: p.name.clone(),
            ms: if chain { c.read_at } else { handed }.elapsed().as_secs_f64() * 1000.0,
            note: if chain { "查到到双边挂上" } else { "发出到双边挂上" }.into(),
        });
        tracing::info!("{p} 两边已挂上");
        if p.fresh {
            crate::review::queue::look_soon(eng, p.window.clone(), p.market_id.clone());
        }
    }
    match withdraw {
        Some((why, free)) => {
            tracing::warn!("{} 马上撤：{why}", c.key);
            eng.withdraw(vec![id], &why, free, None).await;
        }
        None if live.epoch != c.epoch => crate::recovery::rejudge(eng, &[id]),
        None => {}
    }
    eng.bells.cancel.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::pair::tests::sample;

    fn sent() -> Pair {
        let mut p = sample("btc-updown-5m-1798048800", 1_798_048_800_000);
        p.legs_mut().for_each(|(_, l)| {
            l.state = LegState::Placing;
            l.id.clear();
        });
        p
    }

    fn err(kind: ErrKind, status: u16, text: &str) -> Result<(Placed, Trip), ApiError> {
        Err(ApiError { status, ..ApiError::new(kind, text) })
    }

    #[test]
    fn the_queue_goes_as_the_original_does() {
        let base = 1_798_048_800_000i64;
        let of = |minutes: i64, level: u32, fresh: bool| {
            let slug = format!("btc-updown-5m-{}", base / 1000 + minutes * 60);
            let listing = crate::market::listing::tests::plain(&slug);
            Candidate {
                key: format!("{slug}#{level}"),
                level,
                price: Cents(49),
                shares: 10,
                listing: Arc::new(listing),
                read_ms: 0,
                read_at: Instant::now(),
                fresh,
                miss_ms: 0,
                epoch: 0,
            }
        };
        // 发布时抓到的（深档也算）在积压前面；然后近的在前；同一场里浅的在前
        let mut list = [of(5, 0, false), of(1440, 0, true), of(10, 1, true), of(10, 0, true), of(5, 1, false), of(60, 2, true)];
        list.sort_by_key(|c| c.rank());
        let order: Vec<(i64, u32, bool)> = list.iter().map(|c| ((c.listing.start - base) / 60_000, c.level, c.fresh)).collect();
        assert_eq!(order, [(10, 0, true), (10, 1, true), (60, 2, true), (1440, 0, true), (5, 0, false), (5, 1, false)]);
        // 等钱的都约在同一刻醒
        let wake: Vec<i64> = [1, 1_234, 4_999].map(|ms| base + ms + next_round(base + ms, 0)).to_vec();
        assert_eq!(wake, [base + 5_000; 3]);
        assert_eq!(next_round(base, 0), 5_000);
        assert!((60_000..=65_000).contains(&next_round(base + 777, BALANCE_RETRY_MS)));
    }

    #[test]
    fn an_unclear_answer_is_never_a_refusal() {
        use ErrKind::*;
        for (r, state, limited, refused) in [
            (err(Unknown, 0, "超时"), LegState::Unknown, false, false),
            (err(Unknown, 502, "HTTP 502"), LegState::Unknown, false, false),
            (err(Refused, 409, "HTTP 409"), LegState::Unknown, false, false),
            (err(Refused, 400, "order already exists"), LegState::Unknown, false, false),
            (err(Refused, 400, "post only would cross"), LegState::Rejected, false, true),
            (err(Access, 403, "HTTP 403"), LegState::Rejected, false, true),
            (err(Access, 401, "HTTP 401"), LegState::NotSent, false, false),
            (err(NoLogin, 0, "登录没成"), LegState::NotSent, false, false),
            (err(Limited, 429, "HTTP 429"), LegState::Rejected, true, false),
            (err(Cooling, 0, "限流冷却中"), LegState::NotSent, true, false),
            (err(NotSent, 0, "连不上"), LegState::NotSent, false, false),
            (err(Held, 0, "已暂停"), LegState::NotSent, false, false),
        ] {
            let mut p = sent();
            settle_answer(&mut p, Side::Up, r, 7);
            let l = p.up.as_ref().unwrap();
            assert_eq!((l.state, l.limited, p.refused_ms == 7, p.phase), (state, limited, refused, Phase::Closing));
        }
    }

    #[test]
    fn a_side_settled_meanwhile_stays_settled() {
        let mut p = sent();
        p.up.as_mut().unwrap().state = LegState::Removed;
        settle_answer(&mut p, Side::Up, err(ErrKind::Unknown, 0, "超时"), 7);
        assert_eq!(p.up.as_ref().unwrap().state, LegState::Removed);
        let now = Instant::now();
        let trip = Trip { called: now, wire: now, head: now, done: now, cold: false };
        settle_answer(&mut p, Side::Up, Ok((Placed { id: "5".into(), hash: "0xq".into() }, trip)), 7);
        assert_eq!((p.up.as_ref().unwrap().state, p.up.as_ref().unwrap().id.as_str()), (LegState::Removed, "5"));
    }
}
