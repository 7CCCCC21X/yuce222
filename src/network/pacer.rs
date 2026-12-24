//! 接口额度：照 Predict 公布的规则限速，不去碰 429。
//!
//! Predict 按 App 分两类计数（Trading：下单、撤单、读订单、盘口；General：其余），固定分钟窗口，
//! 每个应答都带剩余次数和重置时间；下单另有每秒上限。这里：
//! - 平时按令牌桶匀速发，最多攒 8 个；
//! - 撤单可以预支一整桶，并且始终从窗口剩余里给它留出一份，别的请求动不了（不限速的设置下也一样）；
//! - 刚发布的场次的第一档，窗口剩余够就立刻发，不必一个一个等令牌；
//! - 被拒（429）时停这一类，并把节拍降到对方实际放行的量以下。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use hyper::HeaderMap;
use parking_lot::Mutex;
use serde::Serialize;

use crate::util::clock::Clock;

const BURST: f64 = 8.0;
/// 低优先级的读给别的请求留几个令牌。
const LOW_RESERVE: f64 = 2.0;
/// 429 之后至少停这么久（撤单除外）。
const BACKOFF_US: i64 = 20_000_000;
/// 撤单被 429、对方又没说几时重置：过这么久再发。
const CANCEL_BACKOFF_US: i64 = 1_000_000;
/// 只用到官方限额的这个比例，其余是双方计时误差的余量。
const SHARE: f64 = 0.8;
/// 限额低于这个数的不拿来定速。
const LIMIT_MIN: i64 = 240;
/// 每把别的 Key 按每分钟这么多次下单撤单预留。
const OTHER_TRADE: i64 = 120;
/// 应答里的限额半小时内有效。
const SAID_FRESH_US: i64 = 1_800_000_000;
/// 一次 429 引起的降速，这段时间内不重复降。
const CUT_EPISODE_US: i64 = 90_000_000;
const MINUTE_US: i64 = 60_000_000;
/// 官方每秒下单上限（应答里没写时按文档的 40 次）。
const BURST_PER_SECOND: i64 = 40;
/// 官方每分钟 Trading 上限，应答里从没写过限额时按它算。
const OFFICIAL_TRADING: i64 = 500;
/// 官方每分钟读取次数，新旧 App 里小的那个。
const OFFICIAL_GENERAL: i64 = 240;
/// 一次最多睡这么久就重新看一遍：额度、冷却、别人让出来的次数随时会变。
const LOOK_AGAIN_US: i64 = 150_000;

/// 请求的种类：决定算在哪一类额度里。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Serialize)]
pub enum Group {
    Place,
    Cancel,
    OrderRead,
    Book,
    Market,
    Category,
    Position,
    Auth,
    Other,
}

impl Group {
    pub const ALL: [Group; 9] = [
        Group::Place,
        Group::Cancel,
        Group::OrderRead,
        Group::Book,
        Group::Market,
        Group::Category,
        Group::Position,
        Group::Auth,
        Group::Other,
    ];

    /// 按方法和路径分类；`path` 带不带版本号都行。
    pub fn of(method: &str, path: &str) -> Group {
        let path = path.split('?').next().unwrap_or("");
        let tail = path.strip_prefix("/v1").or_else(|| path.strip_prefix("/v2")).unwrap_or(path).trim_end_matches('/');
        if tail == "/orders" || tail.starts_with("/orders/") {
            return match method {
                "POST" if tail.starts_with("/orders/remove") => Group::Cancel,
                "POST" => Group::Place,
                _ => Group::OrderRead,
            };
        }
        if tail.ends_with("/orderbook") || tail.ends_with("/quote") {
            return Group::Book;
        }
        for (prefix, g) in [
            ("/markets", Group::Market),
            ("/categories", Group::Category),
            ("/series", Group::Category),
            ("/positions", Group::Position),
            ("/auth", Group::Auth),
        ] {
            if tail.starts_with(prefix) {
                return g;
            }
        }
        Group::Other
    }

    /// 算在 Trading 里。
    pub const fn trading(self) -> bool {
        matches!(self, Group::Place | Group::Cancel | Group::OrderRead | Group::Book)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Group::Place => "下单",
            Group::Cancel => "撤单",
            Group::OrderRead => "读订单",
            Group::Book => "盘口",
            Group::Market => "市场",
            Group::Category => "场次",
            Group::Position => "持仓",
            Group::Auth => "登录",
            Group::Other => "其他",
        }
    }
}

/// 请求的急迫程度。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// 到点撤单、紧急撤单：可以预支整桶。
    Urgent,
    /// 刚发布的场次的第一档：窗口剩余够就立刻发。
    Fresh,
    /// 一般请求。
    Normal,
    /// 积压补挂、重读：给别的请求留余量。
    Low,
}

struct Bucket {
    per_min: f64,
    tokens: f64,
    at_us: i64,
    /// 最近两分钟发出的时刻。
    sent: VecDeque<i64>,
    /// 最近一秒发出的下单、撤单（官方对两者合计有每秒上限）。
    posts: VecDeque<i64>,
    waits: VecDeque<(i64, i64)>,
    refused: VecDeque<(i64, u32)>,
    /// 官方窗口：（限额, 剩余, 重置时刻, 取样时刻）。
    window: Option<(i64, i64, i64, i64)>,
    cut: f64,
    cut_at: i64,
}

impl Bucket {
    fn new(per_min: f64, now: i64) -> Bucket {
        // 刚启动时不知道上一个进程用掉了多少：从空桶开始
        Bucket {
            per_min,
            tokens: 0.0,
            at_us: now,
            sent: VecDeque::new(),
            posts: VecDeque::new(),
            waits: VecDeque::new(),
            refused: VecDeque::new(),
            window: None,
            cut: 1.0,
            cut_at: i64::MIN / 2,
        }
    }

    fn refill(&mut self, now: i64) {
        if now > self.at_us {
            self.tokens = (self.tokens + (now - self.at_us) as f64 * self.per_min / MINUTE_US as f64).min(BURST);
        }
        self.at_us = now;
    }

    /// 刚才那次其实没有发出去：退回来。
    fn undo(&mut self, at: i64) {
        for q in [&mut self.sent, &mut self.posts] {
            if let Some(i) = q.iter().rposition(|t| *t == at) {
                q.remove(i);
            }
        }
        self.tokens = (self.tokens + 1.0).min(BURST);
    }

    /// 不看有没有令牌先扣一个，最多欠 `debt` 个。
    fn spend(&mut self, debt: f64) {
        self.tokens = (self.tokens - 1.0).max(-debt);
    }

    fn since(&self, moment: i64) -> u32 {
        self.sent.iter().rev().take_while(|t| **t >= moment).count() as u32
    }

    /// 估计官方这一分钟窗口还剩多少次；不知道限额时返回 None。
    fn left(&self, now: i64) -> Option<i64> {
        let (limit, remaining, reset, at) = self.window?;
        if now < reset {
            return Some(remaining - self.since(at + 1) as i64);
        }
        // 已经换了窗口：从满额减去这个窗口里自己发的
        let start = reset + (now - reset) / MINUTE_US * MINUTE_US;
        (now - at < SAID_FRESH_US).then(|| limit - self.since(start) as i64)
    }

    /// 最近一秒的下单、撤单数。
    fn posts(&mut self, now: i64) -> i64 {
        while self.posts.front().is_some_and(|t| *t <= now - 1_000_000) {
            self.posts.pop_front();
        }
        self.posts.len() as i64
    }

    fn go(&mut self, now: i64, post: bool) {
        if post {
            self.posts.push_back(now);
        }
        self.sent.push_back(now);
        while self.sent.front().is_some_and(|t| *t < now - 2 * MINUTE_US) {
            self.sent.pop_front();
        }
    }
}

/// 应答里写的限额。
#[derive(Clone, Copy, Default, Debug)]
struct Said {
    at: i64,
    minute: i64,
    /// 更短窗口的上限：（次数, 秒）。
    burst: Option<(i64, i64)>,
}

/// 每分钟节拍的来源。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Limits {
    /// 后台填的 Trading / General，0 = 没填。
    pub trading: i64,
    pub general: i64,
    pub auto: bool,
    /// 没有限额信息时的节拍。
    pub base: i64,
    /// 同一个 App 里别的 Key 数。
    pub others: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Trade,
    Read,
    Orders,
}

/// 拿到的一次额度。
#[derive(Clone, Copy, Debug)]
pub struct Turn {
    pub waited: Duration,
    at: i64,
}

/// 冷却中：多少秒后再试。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cooling(pub f64);

impl std::fmt::Display for Cooling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Predict 接口限流冷却中（{} 秒后重试）", self.0.ceil().max(1.0) as i64)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BucketStatus {
    pub name: &'static str,
    pub pace: f64,
    pub last_minute: u32,
    pub limit: Option<i64>,
    pub left: Option<i64>,
    pub waited: u32,
    pub waited_ms: i64,
    pub refused_hour: u32,
    pub cooling_s: f64,
    pub cut: f64,
}

/// 一把 Key 的额度。
pub struct Budget {
    clock: Clock,
    limits: Mutex<Limits>,
    trade: Mutex<Bucket>,
    read: Mutex<Bucket>,
    orders: Mutex<Bucket>,
    said: Mutex<[Said; 9]>,
    /// 读订单按自己的限额跑。
    orders_apart: std::sync::atomic::AtomicBool,
    trade_until: AtomicI64,
    /// 撤单自己的冷却：只等到官方窗口重置，不多等。
    cancel_until: AtomicI64,
    read_until: AtomicI64,
    orders_until: AtomicI64,
    /// 给撤单留的次数。
    reserve: AtomicU32,
    /// 几秒内有撤单要发：每秒上限里给它留出位置。
    cancel_soon: std::sync::atomic::AtomicBool,
    /// 正在等的第一档新单：别的请求先让一让。
    fresh_waiting: AtomicU32,
    /// 已经分给这把 Key、还没轮到的下单请求。
    pub pledged: AtomicI64,
    lines: [tokio::sync::Mutex<()>; 12],
    refusals: AtomicU64,
}

fn bucket_minute_budget(limits: &Limits, trade: i64, general: i64) -> (f64, f64) {
    let base = limits.base.max(1);
    let kept = |n: i64, other: i64| ((n as f64 * SHARE) as i64 - limits.others * other).max(base) as f64;
    (kept(trade, OTHER_TRADE.min(base)), kept(general, base))
}

impl Budget {
    pub fn new(clock: Clock, limits: Limits) -> Budget {
        let now = clock.now_us();
        let base = limits.base as f64;
        Budget {
            clock,
            limits: Mutex::new(limits),
            trade: Mutex::new(Bucket::new(base, now)),
            read: Mutex::new(Bucket::new(base, now)),
            orders: Mutex::new(Bucket::new(base, now)),
            said: Mutex::new([Said::default(); 9]),
            orders_apart: false.into(),
            trade_until: AtomicI64::new(i64::MIN),
            cancel_until: AtomicI64::new(i64::MIN),
            read_until: AtomicI64::new(i64::MIN),
            orders_until: AtomicI64::new(i64::MIN),
            reserve: AtomicU32::new(10),
            cancel_soon: false.into(),
            fresh_waiting: AtomicU32::new(0),
            pledged: AtomicI64::new(0),
            lines: Default::default(),
            refusals: AtomicU64::new(0),
        }
    }

    pub fn set_limits(&self, limits: Limits) {
        {
            let mut l = self.limits.lock();
            if *l != limits {
                *l = limits;
                for b in [&self.trade, &self.read] {
                    b.lock().cut = 1.0;
                }
            }
        }
        self.repace();
    }

    /// 接下来一两分钟里预计有多少个撤单请求：窗口剩余里给它们留足。
    /// `soon`：几秒内就有撤单要发。
    pub fn set_cancel_reserve(&self, requests: u32, soon: bool) {
        self.reserve.store(requests, Ordering::Relaxed);
        self.cancel_soon.store(soon, Ordering::Relaxed);
    }

    fn which(&self, group: Group) -> Which {
        match group {
            Group::OrderRead if self.orders_apart.load(Ordering::Relaxed) => Which::Orders,
            g if g.trading() => Which::Trade,
            _ => Which::Read,
        }
    }

    fn bucket(&self, w: Which) -> &Mutex<Bucket> {
        match w {
            Which::Trade => &self.trade,
            Which::Read => &self.read,
            Which::Orders => &self.orders,
        }
    }

    /// 还要冷却多久（秒）；可以发时返回 None。撤单只被下单、撤单自己引起的冷却挡住。
    pub fn cooling(&self, group: Group) -> Option<Cooling> {
        let now = self.clock.now_us();
        let get = |a: &AtomicI64| a.load(Ordering::Relaxed);
        let until = if group == Group::Cancel {
            get(&self.cancel_until)
        } else if group == Group::Auth {
            return None; // 撤单可能正等着新的登录凭证
        } else {
            get(&self.trade_until).max(get(&self.read_until)).max(get(&self.orders_until))
        };
        (until > now).then(|| Cooling((until - now) as f64 / 1e6))
    }

    /// 等到可以发一个请求。最后没有发出去的，要用 [`Budget::refund`] 退掉。
    pub async fn take(&self, group: Group, class: Class) -> Result<Turn, Cooling> {
        if let Some(c) = self.cooling(group) {
            return Err(c);
        }
        let entered = self.clock.now_us();
        let w = self.which(group);
        // 同一个额度、同样急的排一条队，先来先走；不急的不挡急的
        let line = &self.lines[w as usize * 4 + class as usize];
        let fresh = class == Class::Fresh && w == Which::Trade;
        // 中途不等了也会减回去：否则别的请求会一直给它让路
        let _waiting = fresh.then(|| {
            self.fresh_waiting.fetch_add(1, Ordering::Relaxed);
            crate::engine::finally(|| {
                self.fresh_waiting.fetch_sub(1, Ordering::Relaxed);
            })
        });
        let done = async {
            let _queue = line.lock().await;
            loop {
                match self.try_take(w, group, class) {
                    Ok(at) => return Ok(at),
                    Err(us) => self.clock.sleep(Duration::from_micros(us.clamp(200, LOOK_AGAIN_US) as u64)).await,
                }
                if let Some(c) = self.cooling(group) {
                    return Err(c);
                }
            }
        }
        .await;
        drop(_waiting);
        let at = done?;
        let waited = self.clock.now_us() - entered;
        if waited > 500 {
            let mut b = self.bucket(w).lock();
            let now = self.clock.now_us();
            b.waits.push_back((now, waited));
            while b.waits.front().is_some_and(|x| x.0 < now - MINUTE_US) {
                b.waits.pop_front();
            }
        }
        Ok(Turn { waited: Duration::from_micros(waited.max(0) as u64), at })
    }

    /// 同一个请求换一条连接再发一份：对方也算一次，记下来，不等。
    pub fn also(&self, group: Group) {
        let post = matches!(group, Group::Place | Group::Cancel);
        self.bucket(self.which(group)).lock().go(self.clock.now_us(), post);
    }

    /// 拿到了额度、最后却没有发出去（闸门拦下、连不上）：退回去，免得断网几秒就以为这一分钟的次数用完了。
    pub fn refund(&self, group: Group, turn: &Turn) {
        self.bucket(self.which(group)).lock().undo(turn.at);
    }

    /// 拿得到就扣一次，返回扣的时刻；否则返回还要等的微秒数。
    fn try_take(&self, w: Which, group: Group, class: Class) -> Result<i64, i64> {
        let now = self.clock.now_us();
        let reserve = self.reserve.load(Ordering::Relaxed) as i64;
        let others_fresh = class != Class::Urgent && class != Class::Fresh && self.fresh_waiting.load(Ordering::Relaxed) > 0;
        let post = matches!(group, Group::Place | Group::Cancel);
        let per_second = self.per_second();
        let mut b = self.bucket(w).lock();
        b.refill(now);
        // 每秒上限：快到撤单时间时，下单最多用七成
        let share = if group == Group::Place && self.cancel_soon.load(Ordering::Relaxed) { 14 } else { 19 };
        if post && b.posts(now) >= per_second * share / 20 {
            return Err(15_000);
        }
        if w == Which::Trade {
            match (b.left(now), b.window) {
                (Some(left), Some((limit, _, reset, _))) => {
                    if group == Group::Cancel {
                        // 撤单：窗口里还有次数就立刻走，不看令牌；真用完了等重置（发出去也只会被拒）
                        if left > 0 || now >= reset {
                            b.spend(BURST);
                            b.go(now, post);
                            return Ok(now);
                        }
                        return Err((reset - now + 20_000).min(MINUTE_US));
                    }
                    // 官方窗口快用完：不是撤单的停到重置，再急也不能动给撤单留的那一份
                    let margin = reserve + limit / 50;
                    if left <= margin && now < reset {
                        return Err((reset - now + 50_000).min(MINUTE_US));
                    }
                }
                _ => {
                    // 应答里从没写过限额：按官方文档的数字守，撤单同样不看令牌、别的同样留出预留
                    let used = b.since(now - MINUTE_US) as i64;
                    if group == Group::Cancel && used < OFFICIAL_TRADING - 5 {
                        b.spend(BURST);
                        b.go(now, post);
                        return Ok(now);
                    }
                    if group != Group::Cancel && used >= OFFICIAL_TRADING - reserve - OFFICIAL_TRADING / 50 {
                        return Err(LOOK_AGAIN_US);
                    }
                }
            }
        }
        if w != Which::Trade {
            // 读取也不能把官方窗口用光：碰一次 429，新挂也得跟着停。越不急的停得越早，剩下的留给探测新场次
            let known = b.left(now).zip(b.window).map(|(left, (limit, _, reset, _))| (left, limit, reset));
            let (left, limit, reset) =
                known.unwrap_or_else(|| (OFFICIAL_GENERAL - b.since(now - MINUTE_US) as i64, OFFICIAL_GENERAL, i64::MAX));
            let margin = match class {
                Class::Urgent => 0,
                Class::Fresh => limit / 50 + 2,
                Class::Normal => limit / 12,
                Class::Low => limit / 5,
            };
            if left <= margin && now < reset {
                return Err((reset - now).saturating_add(50_000).min(if known.is_some() { MINUTE_US } else { LOOK_AGAIN_US }));
            }
        }
        if b.per_min <= 0.0 {
            b.go(now, post); // 不限速：只守官方窗口和给撤单的预留
            return Ok(now);
        }
        if w == Which::Trade && others_fresh {
            return Err(20_000);
        }
        let need = match class {
            Class::Urgent => 1.0 - BURST,
            Class::Fresh => {
                // 窗口里还很宽裕：直接发
                let limit = b.window.map_or(0, |x| x.0);
                let keep = if w == Which::Trade { reserve } else { 0 };
                if b.left(now).is_some_and(|left| left > keep + limit / 5) {
                    b.spend(BURST / 2.0);
                    b.go(now, post);
                    return Ok(now);
                }
                -2.0
            }
            Class::Normal => 1.0,
            Class::Low => 1.0 + LOW_RESERVE,
        };
        if b.tokens >= need - 1e-9 {
            b.tokens -= 1.0;
            b.go(now, post);
            return Ok(now);
        }
        Err(((need - b.tokens) * MINUTE_US as f64 / b.per_min) as i64 + 1)
    }

    /// 下单、撤单合计的每秒上限。
    fn per_second(&self) -> i64 {
        let said = self.said.lock();
        let (n, s) = said[Group::Place as usize].burst.or(said[Group::Cancel as usize].burst).unwrap_or((BURST_PER_SECOND, 1));
        (n / s.max(1)).max(2)
    }

    pub fn note_answer(&self, group: Group, status: u16, headers: &HeaderMap) {
        self.note_answer_to(group, status, headers, self.clock.now_us());
    }

    /// 读应答里的限额；429 时进入冷却并降速。`sent`：这个请求是什么时候发出的——对方算剩余次数时，
    /// 在它之后才发的都还没算进去，要自己扣掉。
    pub fn note_answer_to(&self, group: Group, status: u16, headers: &HeaderMap, sent: i64) {
        let now = self.clock.now_us();
        let w = self.which(group);
        if let Some(f) = Figures::read(headers) {
            let mut said = self.said.lock();
            said[group as usize] = Said { at: now, minute: f.minute, burst: f.burst };
            drop(said);
            if let Some((limit, remaining, reset)) = f.window {
                self.bucket(w).lock().window = Some((limit, remaining, now + reset * 1_000_000, sent.min(now)));
            }
            self.repace();
        }
        if status != 429 {
            return;
        }
        self.refusals.fetch_add(1, Ordering::Relaxed);
        let after = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<i64>().ok());
        let window = Figures::read(headers).and_then(|f| f.window);
        let wait = after("retry-after").or(window.map(|w| w.2)).unwrap_or(0);
        let cell = match (group, w) {
            (Group::OrderRead | Group::Book, _) => &self.orders_until,
            (_, Which::Trade) => &self.trade_until,
            _ => &self.read_until,
        };
        if after("retry-after").is_none() && window.is_some_and(|w| w.1 > 0) {
            // 这一分钟明明还有剩余：碰到的是每秒上限。歇一秒就好，不用停二十秒，也不降速
            cell.fetch_max(now + CANCEL_BACKOFF_US, Ordering::Relaxed);
            if matches!(group, Group::Place | Group::Cancel) {
                self.cancel_until.fetch_max(now + CANCEL_BACKOFF_US, Ordering::Relaxed);
            }
            let mut b = self.bucket(w).lock();
            let count = b.since(now - MINUTE_US);
            b.refused.push_back((now, count));
            while b.refused.len() > 200 {
                b.refused.pop_front();
            }
            return;
        }
        let until = now + (wait.clamp(0, 120) * 1_000_000).max(BACKOFF_US);
        cell.fetch_max(until, Ordering::Relaxed);
        if matches!(group, Group::Place | Group::Cancel) {
            // 分钟窗口用完的等到重置；没用完的是碰到了每秒上限，或者对方没说：很快再试
            let rest = if wait > 0 && self.trade.lock().left(now).is_none_or(|left| left <= 0) {
                wait * 1_000_000 + 20_000
            } else {
                CANCEL_BACKOFF_US
            };
            self.cancel_until.fetch_max(now + rest.min(MINUTE_US), Ordering::Relaxed);
        }
        {
            let mut b = self.bucket(w).lock();
            let count = b.since(now - MINUTE_US);
            b.refused.push_back((now, count));
            while b.refused.len() > 200 {
                b.refused.pop_front();
            }
            if now - b.cut_at >= CUT_EPISODE_US {
                // 降到被拒前一分钟实际放行量的八成（不低于原节拍的一成）
                b.cut_at = now;
                let pace = b.per_min.max(1.0);
                let aim = (SHARE * count as f64).clamp(0.1 * pace, SHARE * pace);
                b.cut = (b.cut * aim / pace).max(0.05);
            }
        }
        if w == Which::Orders {
            self.orders_apart.store(false, Ordering::Relaxed);
        }
        self.repace();
    }

    /// 实际按哪两个限额跑：（Trading, General, 来源）。
    fn in_force(&self) -> (i64, i64, &'static str) {
        let l = *self.limits.lock();
        let now = self.clock.now_us();
        let said = self.said.lock();
        let lowest = |trading: bool| {
            Group::ALL
                .iter()
                .filter(|g| g.trading() == trading && !(trading && matches!(g, Group::OrderRead | Group::Book)))
                .map(|g| said[*g as usize])
                .filter(|s| s.at > 0 && now - s.at < SAID_FRESH_US && s.minute >= LIMIT_MIN)
                .map(|s| s.minute)
                .min()
                .unwrap_or(0)
        };
        let (trade, general) = (lowest(true), lowest(false));
        if l.trading > 0 && l.general > 0 {
            // 填得比对方报的大时按报的
            let cap = |mine: i64, theirs: i64| if theirs > 0 { mine.min(theirs) } else { mine };
            return (cap(l.trading, trade), cap(l.general, general), "后台填的");
        }
        if l.auto && trade > 0 && general > 0 {
            return (trade, general, "Predict 应答里报的");
        }
        (0, 0, "")
    }

    fn repace(&self) {
        let (trading, general, _) = self.in_force();
        let l = *self.limits.lock();
        let base = l.base as f64;
        let (trade, read) = if trading > 0 && general > 0 { bucket_minute_budget(&l, trading, general) } else { (base, base) };
        let set = |b: &Mutex<Bucket>, whole: f64| {
            let mut b = b.lock();
            let now = self.clock.now_us();
            b.refill(now);
            // 被拒后的降速：有限额信息时不低于基础节拍；连基础节拍都被拒，就继续往下降
            let floor = if whole > base { base } else { 1.0 };
            b.per_min = if whole <= 0.0 { 0.0 } else { (whole * b.cut).max(floor) };
            if b.cut < 1.0 && now - b.cut_at > 30 * MINUTE_US {
                b.cut = (b.cut * 1.25).min(1.0);
                b.cut_at = now;
            }
            b.per_min
        };
        let trade = set(&self.trade, trade);
        set(&self.read, read);
        // 读订单单独报了更高的限额：不和下单撤单抢
        let said = self.said.lock()[Group::OrderRead as usize];
        let now = self.clock.now_us();
        let orders = (said.minute as f64 * SHARE) - trade;
        let refused = self.orders.lock().refused.back().is_some_and(|(t, _)| now - t < 60 * MINUTE_US);
        let apart = trading > 0 && said.minute >= LIMIT_MIN && now - said.at < SAID_FRESH_US && orders >= trade && !refused;
        if apart {
            self.orders.lock().per_min = orders.floor();
        }
        self.orders_apart.store(apart, Ordering::Relaxed);
    }

    /// 这一秒还能发几个下单请求（已经分给这把、还没轮到的也算占着）；负数 = 已经排到下一秒了。
    pub fn room(&self) -> i64 {
        let share = if self.cancel_soon.load(Ordering::Relaxed) { 14 } else { 19 };
        let most = self.per_second() * share / 20;
        most - self.trade.lock().posts(self.clock.now_us()) - self.pledged.load(Ordering::Relaxed)
    }

    /// 这一分钟用掉的比例（千分之）：几把 Key 里越小越闲。
    pub fn load(&self, group: Group) -> i64 {
        let now = self.clock.now_us();
        let b = self.bucket(if group.trading() { Which::Trade } else { Which::Read }).lock();
        (b.since(now - MINUTE_US) as f64 / b.per_min.max(1.0) * 1000.0) as i64
    }

    /// 每分钟节拍：（下单撤单, 读取）。
    pub fn paces(&self) -> (f64, f64) {
        (self.trade.lock().per_min, self.read.lock().per_min)
    }

    /// 读订单每分钟的节拍：单独报了限额的按单独的，否则和下单撤单共用。
    pub fn orders_pace(&self) -> f64 {
        if self.orders_apart.load(Ordering::Relaxed) {
            self.orders.lock().per_min
        } else {
            self.trade.lock().per_min
        }
    }

    /// 撤后核对、重读能同时开几路：节拍越快越多。
    pub fn read_workers(&self) -> usize {
        ((self.paces().1 / 60.0).ceil() as usize).clamp(3, 32)
    }

    pub fn source(&self) -> &'static str {
        self.in_force().2
    }

    pub fn refusals(&self) -> u64 {
        self.refusals.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> Vec<BucketStatus> {
        let now = self.clock.now_us();
        let mut out = vec![];
        let rows = [
            ("下单撤单（Trading）", &self.trade, &self.trade_until),
            ("市场读取（General）", &self.read, &self.read_until),
            ("读订单", &self.orders, &self.orders_until),
        ];
        for (i, (name, bucket, until)) in rows.into_iter().enumerate() {
            if i == 2 && !self.orders_apart.load(Ordering::Relaxed) {
                continue;
            }
            let b = bucket.lock();
            let waits: Vec<i64> = b.waits.iter().filter(|x| x.0 >= now - MINUTE_US).map(|x| x.1).collect();
            out.push(BucketStatus {
                name,
                pace: b.per_min,
                last_minute: b.since(now - MINUTE_US),
                limit: b.window.map(|x| x.0),
                left: b.left(now).map(|l| l.max(0)),
                waited: waits.len() as u32,
                waited_ms: waits.iter().sum::<i64>() / 1000,
                refused_hour: b.refused.iter().filter(|x| now - x.0 < 60 * MINUTE_US).count() as u32,
                cooling_s: ((until.load(Ordering::Relaxed).saturating_sub(now)).max(0)) as f64 / 1e6,
                cut: b.cut,
            });
        }
        out
    }
}

/// 应答头里的限额数字。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Figures {
    /// 换算成每分钟的限额；只写了更短窗口时是 0。
    minute: i64,
    /// 更短窗口的上限：（次数, 秒）。
    burst: Option<(i64, i64)>,
    /// 分钟窗口的现状：（限额, 剩余, 几秒后重置）。
    window: Option<(i64, i64, i64)>,
}

#[derive(Default, Clone)]
struct Item {
    name: String,
    q: Option<i64>,
    w: Option<i64>,
    r: Option<i64>,
    t: Option<i64>,
}

/// `"rpm";q=240;w=60` 这类写法。
fn items(text: &str) -> Vec<Item> {
    let mut out = vec![];
    for part in text.split(',') {
        let mut item = Item::default();
        let mut any = false;
        for (i, token) in part.split(';').map(str::trim).enumerate() {
            any |= !token.is_empty();
            match token.split_once('=') {
                Some((k, v)) => {
                    let n = v.trim().trim_matches('"').parse().ok();
                    match k.trim().to_ascii_lowercase().as_str() {
                        "q" => item.q = n,
                        "w" => item.w = n,
                        "r" => item.r = n,
                        "t" => item.t = n,
                        _ => {}
                    }
                }
                None if i == 0 => match token.parse() {
                    Ok(n) => item.q = Some(n),
                    Err(_) => item.name = token.trim_matches('"').to_string(),
                },
                None => {}
            }
        }
        if any {
            out.push(item);
        }
    }
    out
}

impl Figures {
    /// `RateLimit-Policy` 列出适用的每个窗口，`RateLimit` 列出每个窗口的现状；
    /// 另外三个头只说最接近用完的那个窗口，两种写法都认。
    fn read(headers: &HeaderMap) -> Option<Figures> {
        let get = |name: &str| headers.get(name).or_else(|| headers.get(format!("x-{name}"))).and_then(|v| v.to_str().ok()).map(str::trim);
        let number = |name: &str| get(name).and_then(|t| t.parse::<i64>().ok());
        let mut policies: Vec<Item> =
            get("ratelimit-policy").map(items).unwrap_or_default().into_iter().filter(|i| i.q.is_some()).collect();
        let states = get("ratelimit").map(items).unwrap_or_default();
        let mut limit = number("ratelimit-limit");
        if let (None, Some(text)) = (limit, get("ratelimit-limit")) {
            let list = items(text); // 旧草案写法："10, 10;w=1, 50;w=60"
            limit = list.first().and_then(|i| i.q);
            policies.extend(list.into_iter().skip(1).filter(|i| i.q.is_some()));
        }
        let (remaining, reset) =
            (number("ratelimit-remaining"), number("ratelimit-reset").map(|t| if t > 1_000_000 { 60 } else { t.max(0) }));
        if policies.is_empty() {
            let limit = limit.filter(|l| *l > 0)?;
            return Some(Figures { minute: limit, burst: None, window: remaining.map(|r| (limit, r, reset.unwrap_or(60))) });
        }
        let span = |p: &Item| (p.q.unwrap_or(0), p.w.filter(|w| *w > 0).unwrap_or(60));
        let long = policies.iter().filter(|p| span(p).1 >= 60).min_by_key(|p| span(p).0 * 60 / span(p).1);
        let burst = policies.iter().map(span).filter(|(_, w)| *w < 60).min_by(|a, b| (a.0 * b.1).cmp(&(b.0 * a.1)));
        let window = long.and_then(|p| {
            let (q, _) = span(p);
            let state = states.iter().find(|s| s.name == p.name && !p.name.is_empty());
            // 没有逐窗口现状时，那三个头说的可能是另一个窗口：限额对得上才用
            let own = limit == Some(q);
            let left = state.and_then(|s| s.r).or(remaining.filter(|_| own))?;
            let back = state.and_then(|s| s.t).or(reset.filter(|_| own)).unwrap_or(60);
            Some((q, left, back))
        });
        Some(Figures { minute: long.map_or(0, |p| span(p).0 * 60 / span(p).1), burst, window })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn headers(pairs: &[(&'static str, String)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (hyper::header::HeaderName::from_static(k), v.parse().unwrap())).collect()
    }

    fn limits() -> Limits {
        Limits { trading: 0, general: 0, auto: true, base: 220, others: 0 }
    }

    #[test]
    fn groups() {
        assert_eq!(Group::of("POST", "/v1/orders"), Group::Place);
        assert_eq!(Group::of("POST", "/v2/orders/remove"), Group::Cancel);
        assert_eq!(Group::of("POST", "/v1/orders/remove-by-hash"), Group::Cancel);
        assert_eq!(Group::of("GET", "/v1/orders?status=OPEN"), Group::OrderRead);
        assert_eq!(Group::of("GET", "/v1/markets/5/orderbook"), Group::Book);
        assert_eq!(Group::of("GET", "/v1/categories/x"), Group::Category);
        assert_eq!(Group::of("GET", "/v1/series/x/rounds"), Group::Category);
        assert_eq!(Group::of("POST", "/v1/gateway/authorize/redeem"), Group::Other);
    }

    #[test]
    fn header_shapes() {
        let f = Figures::read(&headers(&[
            ("ratelimit-remaining", "239".into()),
            ("ratelimit-limit", "240".into()),
            ("ratelimit-reset", "17".into()),
            ("ratelimit-policy", "\"rpm\";q=240;w=60".into()),
            ("ratelimit", "\"rpm\";r=239;t=17".into()),
        ]))
        .unwrap();
        assert_eq!(f, Figures { minute: 240, burst: None, window: Some((240, 239, 17)) });
        // 下单同时受两个窗口限制，单独那三个头说的是快用完的每秒窗口
        let f = Figures::read(&headers(&[
            ("ratelimit-policy", "\"rps\";q=40;w=1, \"rpm\";q=500;w=60".into()),
            ("ratelimit", "\"rps\";r=2;t=1, \"rpm\";r=480;t=39".into()),
            ("ratelimit-limit", "40".into()),
            ("ratelimit-remaining", "2".into()),
            ("ratelimit-reset", "1".into()),
        ]))
        .unwrap();
        assert_eq!(f, Figures { minute: 500, burst: Some((40, 1)), window: Some((500, 480, 39)) });
        assert_eq!(Figures::read(&headers(&[])), None);
    }

    fn window(limit: i64, left: i64, reset: i64) -> HeaderMap {
        headers(&[
            ("ratelimit-limit", limit.to_string()),
            ("ratelimit-remaining", left.to_string()),
            ("ratelimit-reset", reset.to_string()),
            ("ratelimit-policy", format!("\"rpm\";q={limit};w=60")),
        ])
    }

    #[test]
    fn cancels_keep_their_share_even_unpaced() {
        // 速率设成 0（不限速）：窗口剩余到了给撤单的预留，别的请求全停，撤单照走
        let b = Budget::new(Clock::simulated(1_000_000, 1.0), Limits { base: 0, auto: false, ..limits() });
        b.set_cancel_reserve(55, false);
        assert!(b.try_take(Which::Trade, Group::OrderRead, Class::Low).is_ok());
        b.note_answer(Group::OrderRead, 200, &window(500, 66, 30));
        assert!(b.try_take(Which::Trade, Group::OrderRead, Class::Low).is_ok());
        for (g, c) in [(Group::OrderRead, Class::Low), (Group::OrderRead, Class::Urgent), (Group::Place, Class::Fresh)] {
            assert!(b.try_take(Which::Trade, g, c).is_err_and(|us| us > 20_000_000), "停到窗口重置");
        }
        let gone = (0..200).take_while(|_| b.try_take(Which::Trade, Group::Cancel, Class::Urgent).is_ok()).count();
        assert!((30..=65).contains(&gone), "撤单把剩下的用完才停：{gone}");
    }

    #[test]
    fn what_never_left_is_given_back() {
        // 断网时每次都没发出去：网络一恢复，撤单马上能走，不会以为这一分钟的次数用完了
        let b = Budget::new(Clock::simulated(1_000_000, 1_000.0), limits());
        b.note_answer(Group::Cancel, 200, &window(500, 20, 55));
        for _ in 0..100 {
            let at = loop {
                match b.try_take(Which::Trade, Group::Cancel, Class::Urgent) {
                    Ok(at) => break at,
                    Err(us) => std::thread::sleep(Duration::from_micros(us as u64 / 1_000 + 1)),
                }
            };
            b.refund(Group::Cancel, &Turn { waited: Duration::ZERO, at });
        }
        assert_eq!(b.trade.lock().left(b.clock.now_us()), Some(20));
    }

    #[test]
    fn without_any_figures_the_official_ones_hold() {
        // 应答里从没写过限额：撤单不排令牌，别的请求也不吃掉给撤单留的
        let b = Budget::new(Clock::simulated(1_000_000, 1_000.0), Limits { base: 0, ..limits() });
        b.set_cancel_reserve(100, false);
        let go = |g: Group, c: Class| {
            let mut n = 0;
            for _ in 0..3_000 {
                match b.try_take(Which::Trade, g, c) {
                    Ok(_) => n += 1,
                    Err(LOOK_AGAIN_US) => break,
                    Err(us) => std::thread::sleep(Duration::from_micros(us as u64 / 1_000 + 1)),
                }
            }
            n
        };
        let read = go(Group::OrderRead, Class::Normal);
        assert!((380..=391).contains(&read), "{read}");
        assert!((0..30).all(|_| b.try_take(Which::Trade, Group::Cancel, Class::Urgent).is_ok()), "撤单照走");
    }

    #[test]
    fn requests_still_on_their_way_are_counted() {
        // 对方慢了几秒才回：它写的剩余次数没算后面已经发出的
        let b = Budget::new(Clock::simulated(1_000_000, 1.0), Limits { base: 0, ..limits() });
        let first = b.try_take(Which::Trade, Group::OrderRead, Class::Normal).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        for _ in 0..30 {
            b.try_take(Which::Trade, Group::OrderRead, Class::Normal).unwrap();
        }
        b.note_answer_to(Group::OrderRead, 200, &window(500, 400, 30), first);
        assert_eq!(b.trade.lock().left(b.clock.now_us()), Some(370));
    }

    #[test]
    fn reads_never_use_up_the_official_window() {
        // 节拍设成不限，只看官方窗口这一道
        let free = Limits { trading: 0, general: 0, auto: false, base: 0, others: 0 };
        let b = Budget::new(Clock::simulated(1_798_048_800_000, 1.0), free);
        b.repace();
        b.note_answer(Group::Category, 200, &window(250, 249, 50));
        let drain = |class: Class| (0..400).take_while(|_| b.try_take(Which::Read, Group::Category, class).is_ok()).count();
        // 剩 50 次时不急的先停，剩 20 次时一般的停，探测新场次的用到剩 7 次
        let got = [Class::Low, Class::Normal, Class::Fresh].map(drain);
        assert!((195..=200).contains(&got[0]) && (28..=31).contains(&got[1]) && (12..=15).contains(&got[2]), "{got:?}");
        assert!(b.try_take(Which::Read, Group::Category, Class::Fresh).unwrap_err() > 1_000_000, "等官方窗口重置");
        // 应答里从没写过限额：按官方文档的数字守
        let b = Budget::new(Clock::simulated(1_798_048_800_000, 1.0), free);
        b.repace();
        let n = (0..400).take_while(|_| b.try_take(Which::Read, Group::Category, Class::Fresh).is_ok()).count();
        assert!((225..=240).contains(&n), "{n}");
    }

    #[test]
    fn a_refused_cancel_waits_no_longer_than_it_must() {
        let new = || Budget::new(Clock::simulated(1_000_000, 1.0), limits());
        let secs = |b: &Budget, g: Group| b.cooling(g).map_or(0.0, |c| c.0);
        // 分钟窗口用完：等到重置；其他请求至少停 20 秒
        let b = new();
        b.note_answer(Group::Cancel, 429, &window(500, 0, 3));
        assert!((2.5..3.2).contains(&secs(&b, Group::Cancel)), "{}", secs(&b, Group::Cancel));
        assert!(secs(&b, Group::Place) > 19.0);
        // 窗口还有剩余：碰到的是每秒上限，一秒后再发，也不降速
        let b = new();
        b.note_answer(Group::Place, 429, &window(500, 300, 40));
        assert!((0.5..1.1).contains(&secs(&b, Group::Cancel)));
        assert!((0.5..1.1).contains(&secs(&b, Group::Place)));
        assert_eq!(b.trade.lock().cut, 1.0);
        // 别的请求在冷却，登录照样能走
        assert!(b.cooling(Group::Auth).is_none());
        // 没有任何说明：也是一秒
        let b = new();
        b.note_answer(Group::Cancel, 429, &HeaderMap::new());
        assert!((0.5..1.1).contains(&secs(&b, Group::Cancel)));
        // 读订单被拒不挡撤单
        let b = new();
        b.note_answer(Group::OrderRead, 429, &HeaderMap::new());
        assert_eq!(secs(&b, Group::Cancel), 0.0);
    }

    #[test]
    fn paces_follow_the_answers() {
        let b = Budget::new(Clock::simulated(1_000_000, 1.0), limits());
        assert_eq!(b.paces(), (220.0, 220.0));
        let say = |limit: i64| {
            headers(&[
                ("ratelimit-limit", limit.to_string()),
                ("ratelimit-remaining", (limit - 1).to_string()),
                ("ratelimit-reset", "30".into()),
                ("ratelimit-policy", format!("\"rpm\";q={limit};w=60")),
            ])
        };
        b.note_answer(Group::Category, 200, &say(1000));
        assert_eq!(b.paces().0, 220.0, "只有一类时不动");
        b.note_answer(Group::Place, 200, &say(5000));
        assert_eq!(b.paces(), (4000.0, 800.0));
        assert_eq!(b.source(), "Predict 应答里报的");
        // 同一个 App 里还有两把别的 Key
        b.set_limits(Limits { others: 2, ..limits() });
        assert_eq!(b.paces(), (3760.0, 360.0));
        // 读订单单独报了更高的数
        b.note_answer(Group::OrderRead, 200, &say(12_000));
        assert!(b.orders_apart.load(Ordering::Relaxed));
        // 后台填了、但比报的大：按报的
        b.set_limits(Limits { trading: 9000, general: 9000, ..limits() });
        assert_eq!(b.paces(), (4000.0, 800.0));
        assert_eq!(b.source(), "后台填的");
    }

    #[test]
    fn a_refusal_cools_and_slows_only_its_own_kind() {
        let b = Budget::new(Clock::simulated(1_000_000, 1.0), limits());
        b.note_answer(Group::Market, 429, &headers(&[]));
        assert!(b.cooling(Group::Place).is_some() && b.cooling(Group::Cancel).is_none(), "读取被限流不挡撤单");
        b.note_answer(Group::OrderRead, 429, &headers(&[]));
        assert!(b.cooling(Group::Cancel).is_none());
        b.note_answer(Group::Place, 429, &headers(&[("retry-after", "45".into())]));
        assert!(b.cooling(Group::Cancel).unwrap().0 > 40.0);
        assert!(b.paces().0 < 220.0);
        assert_eq!(b.refusals(), 3);
    }

    /// 官方的固定分钟窗口 + 每秒上限：29 张卡同时发布时第一档很快发完，全程不碰上限，撤单随到随走。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_burst_of_listings_stays_inside_the_official_window() {
        let clock = Clock::simulated(1_000_000_000, 20.0);
        let b = Arc::new(Budget::new(clock.clone(), limits()));
        // 模拟的官方计数器
        let server = Arc::new(Mutex::new((0i64, 0i64, 0i64, 0i64))); // (分钟起点, 分钟计数, 秒起点, 秒计数)
        let hit = {
            let (server, clock, b) = (server.clone(), clock.clone(), b.clone());
            move |group: Group| {
                let now = clock.now_us();
                let mut s = server.lock();
                if now / MINUTE_US != s.0 {
                    (s.0, s.1) = (now / MINUTE_US, 0);
                }
                if now / 1_000_000 != s.2 {
                    (s.2, s.3) = (now / 1_000_000, 0);
                }
                s.1 += 1;
                s.3 += matches!(group, Group::Place | Group::Cancel) as i64;
                let ok = s.1 <= 500 && s.3 <= 40;
                let reset = 60 - now / 1_000_000 % 60;
                let h = headers(&[
                    ("ratelimit-limit", "500".into()),
                    ("ratelimit-remaining", (500 - s.1).max(0).to_string()),
                    ("ratelimit-reset", reset.to_string()),
                    ("ratelimit-policy", "\"rps\";q=40;w=1, \"rpm\";q=500;w=60".into()),
                ]);
                drop(s);
                b.note_answer(group, if ok { 200 } else { 429 }, &h);
                ok
            }
        };
        b.note_answer(
            Group::Category,
            200,
            &headers(&[("ratelimit-limit", "250".into()), ("ratelimit-remaining", "249".into()), ("ratelimit-reset", "30".into())]),
        );
        assert!(hit(Group::OrderRead));
        assert!(hit(Group::Place));
        b.set_cancel_reserve(20, false);
        let start = clock.now_us();
        let mut tasks = vec![];
        for _ in 0..58 {
            let (b, hit) = (b.clone(), hit.clone());
            tasks.push(tokio::spawn(async move {
                b.take(Group::Place, Class::Fresh).await.unwrap();
                hit(Group::Place)
            }));
        }
        for _ in 0..400 {
            let (b, hit) = (b.clone(), hit.clone());
            tasks.push(tokio::spawn(async move {
                b.take(Group::Place, Class::Low).await.unwrap();
                hit(Group::Place)
            }));
        }
        let fresh: Vec<_> = tasks.drain(..58).collect();
        for t in fresh {
            assert!(t.await.unwrap(), "第一档被限流");
        }
        let took = (clock.now_us() - start) as f64 / 1e6;
        assert!(took < 5.0, "58 张第一档用了 {took:.1} 秒");
        // 积压在跑的时候，撤单马上能走
        for _ in 0..8 {
            let waited = b.take(Group::Cancel, Class::Urgent).await.unwrap().waited;
            assert!(waited < Duration::from_millis(100), "{waited:?}");
            assert!(hit(Group::Cancel));
        }
        for t in tasks {
            assert!(t.await.unwrap(), "积压单被限流");
        }
        assert_eq!(b.refusals(), 0);
    }
}
