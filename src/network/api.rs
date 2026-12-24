//! Predict 接口客户端：登录、场次、市场、下单、撤单、读订单、持仓、成交。
//!
//! 错误分得很细，因为后续动作完全不同：
//! - 确定没发出去 / 被限流：什么都没发生，可以稍后重来；
//! - 被拒绝：Predict 明确说不收；
//! - 其余（超时、断线、5xx、应答读不懂）：结果未知，绝不重新下单，只按订单哈希去查。

use std::fmt;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use base64::Engine;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::runtime::Handle;

use super::conn::{Answer, Endpoint, Fault, Lane, LaneStatus, NetError, Route, Trip, ALERT};
use super::pacer::{Budget, Class, Group, Limits};
use super::paper::Paper;
use crate::market::listing::{parse_category, parse_rounds, Listing, Protocol};
use crate::metrics::{Count, Metrics, Stage};
use crate::signing::Wallet;
use crate::util::clock::{parse_http_date, Clock};
use crate::util::jsonx::{scalar, str_of, wei};
use crate::util::text::{brief, clean};

const API_TIMEOUT: Duration = Duration::from_secs(12);
const ORDER_TIMEOUT: Duration = Duration::from_secs(20);
/// 登录凭证离到期不到这么久，就当作已经过期。
const JWT_MARGIN_MS: i64 = 10_000;
/// 后台至少提前这么久换新的登录凭证（寿命过半也换）。
const JWT_REFRESH_MS: i64 = 900_000;
/// 等着用凭证时，登录的每一步最多等这么久。
const LOGIN_TIMEOUT: Duration = Duration::from_secs(3);
/// 登录刚失败过：这么久之内别的请求直接用这个结果，不排着队一个个再试。
const LOGIN_AGAIN_MS: i64 = 1_000;
/// 被拒绝访问的 Key 停用多久。
const KEY_OFF_US: i64 = 60_000_000;
/// 撤单这么久没有应答，换一条连接再发一份；再过一会儿还没有，新建一条连接再发。
const HEDGES: [Duration; 2] = [Duration::from_millis(500), Duration::from_millis(1_200)];
/// 接连这么多次 403，才认定是 Key 的问题。
const DENIED_MAX: u32 = 3;
/// 一次撤单请求最多几张（官方文档的上限）。
pub const REMOVE_MAX: usize = 100;

pub const AGENT: &str = concat!("predict-preopen/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrKind {
    /// 限流冷却中：没有发。
    Cooling,
    /// 连接失败：确定没有发出去。
    NotSent,
    /// 429：没有处理。
    Limited,
    /// Predict 明确拒绝。
    Refused,
    /// 权限、接口地址的问题：换一批也一样。
    Access,
    /// 登录没成：请求没有发出去。
    NoLogin,
    /// 404。
    Missing,
    /// 没等到应答、断线、5xx、应答读不懂：结果未知。
    Unknown,
    /// 模拟运行：写请求在这里拦下。
    DryRun,
    /// 排到额度之后、写出之前被本机的闸门拦下：没有发。
    Held,
}

/// 写出前的最后一问：返回原因就不发。
pub type LastCheck<'a> = &'a (dyn Fn() -> Option<String> + Send + Sync);

#[derive(Clone, Debug)]
pub struct ApiError {
    pub kind: ErrKind,
    pub status: u16,
    /// Predict 的错误代码，如 `create_order_post_only_would_cross`。
    pub code: String,
    pub text: String,
    /// 请求写进套接字的时刻；没有发出去是 None。
    pub wire: Option<Instant>,
    /// 走的哪条连接，重发时换一条；0 = 不知道。
    pub spot: usize,
}

impl ApiError {
    pub fn new(kind: ErrKind, text: impl Into<String>) -> ApiError {
        ApiError { kind, status: 0, code: String::new(), text: text.into(), wire: None, spot: 0 }
    }
    /// 请求确定没有被处理。
    pub fn unprocessed(&self) -> bool {
        matches!(self.kind, ErrKind::Cooling | ErrKind::NotSent | ErrKind::NoLogin | ErrKind::Limited | ErrKind::DryRun | ErrKind::Held)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}
impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

/// 走哪条连接通道。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Via {
    Cancel,
    Order,
    Scan,
    Bulk,
}

struct Jwt {
    token: String,
    /// 到期（毫秒）；0 = 没写。
    exp_ms: i64,
    /// 什么时候拿到的。
    got_ms: i64,
}

impl Jwt {
    /// 该在后台换新的了：离到期不远，或者寿命过半。留足余量，登录接口坏上几个小时也不影响撤单。
    fn aging(&self, now: i64) -> bool {
        self.exp_ms > 0 && (now >= self.exp_ms - JWT_REFRESH_MS || now >= self.got_ms + (self.exp_ms - self.got_ms) / 2)
    }
}

/// 分给一把 Key、还没轮到发的下单请求。轮到一个减一个；没发就算了的，丢掉时一起减。
pub struct Pledge {
    pub key: Arc<Key>,
    left: AtomicI64,
}

impl Pledge {
    /// 有一个轮到了（已经记进额度里）。
    pub fn taken(&self) {
        if self.left.fetch_sub(1, Relaxed) > 0 {
            self.key.budget.pledged.fetch_sub(1, Relaxed);
        }
    }
}

impl Drop for Pledge {
    fn drop(&mut self) {
        self.key.budget.pledged.fetch_sub(self.left.load(Relaxed).max(0), Relaxed);
    }
}

/// 一把接口 Key：自己的额度、自己的登录。
pub struct Key {
    key: String,
    pub budget: Arc<Budget>,
    jwt: ArcSwapOption<Jwt>,
    login: tokio::sync::Mutex<()>,
    login_error: parking_lot::Mutex<String>,
    /// 最近一次登录失败：（时刻, 错误）。
    login_failed: parking_lot::Mutex<Option<(i64, ApiError)>>,
    /// 被拒绝访问、登录不上的 Key 停用到这个时刻（微秒）：这段时间里换别的 Key。
    off_until: AtomicI64,
    off_why: parking_lot::Mutex<String>,
    /// 接连被拒绝访问几次。
    denied: std::sync::atomic::AtomicU32,
}

impl Key {
    /// 停用一会儿。不停用的话，它一次都没用成、用量总是最低，会一直排在最前面被挑中。
    pub fn put_aside(&self, now_us: i64, why: &str) {
        *self.off_why.lock() = why.to_string();
        self.off_until.store(now_us + KEY_OFF_US, Relaxed);
    }
    fn usable(&self, now_us: i64) -> bool {
        self.off_until.load(Relaxed) <= now_us
    }
    /// 停用着的话，为什么。
    pub fn off(&self, now_us: i64) -> Option<String> {
        (!self.usable(now_us)).then(|| self.off_why.lock().clone())
    }
    pub fn login_error(&self) -> String {
        self.login_error.lock().clone()
    }
}

/// 下单成功的应答。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub id: String,
    pub hash: String,
}

/// 撤单应答：四类互不重叠。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub removed: Vec<String>,
    /// 已经不在盘口（成交、撤过、过期）。
    pub noop: Vec<String>,
    /// 还不能撤，稍后再试。
    pub rejected: Vec<String>,
    /// 新协议：已受理、盘口还没确认，确认前仍可能成交。
    pub pending: Vec<String>,
}

/// 一张订单的记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrderRow {
    pub id: String,
    pub hash: String,
    pub status: String,
    pub reason: String,
    pub amount: u128,
    pub filled: u128,
    pub bid: bool,
    /// 买单押的 USDT（wei）。
    pub stake: u128,
    pub market_id: String,
    pub token: String,
    pub salt: String,
    /// 签名到期（秒）；没写时是 0。
    pub expires: i64,
    pub v2: bool,
}

const FINAL: [&str; 13] = [
    "FILLED",
    "MATCHED",
    "CANCELLED",
    "CANCELED",
    "EXPIRED",
    "INVALIDATED",
    "REJECTED",
    "FAILED",
    "CLOSED",
    "COMPLETED",
    "DONE",
    "SETTLED",
    "RESOLVED",
];
const FILLED: [&str; 4] = ["FILLED", "COMPLETED", "DONE", "MATCHED"];
const REASONS: [&str; 6] = ["statusReason", "reason", "rejectReason", "rejectionReason", "cancelReason", "message"];

impl OrderRow {
    pub fn parse(row: &Value, v2: bool) -> OrderRow {
        let inner = row.get("order").filter(|o| o.is_object());
        let field = |k: &str| inner.and_then(|o| o.get(k)).or_else(|| row.get(k)).and_then(scalar);
        let (amount, filled) = (wei(row, "amount").unwrap_or(0), wei(row, "amountFilled").unwrap_or(0));
        let (bid, stake) = if v2 {
            let bid = str_of(row, "side").eq_ignore_ascii_case("BID");
            // 新协议没有 makerAmount：价格 × 份数
            let price = wei(row, "price").unwrap_or(0);
            (bid, mul_wei(price, amount))
        } else {
            let side = inner.and_then(|o| o.get("side")).map_or(0, |s| scalar(s).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0));
            (side == 0, inner.and_then(|o| wei(o, "makerAmount")).unwrap_or(0))
        };
        OrderRow {
            id: row.get("id").and_then(scalar).unwrap_or_default(),
            hash: ["hash", "orderHash"].iter().find_map(|k| field(k)).unwrap_or_default().to_lowercase(),
            status: str_of(row, "status").to_uppercase(),
            reason: REASONS.iter().map(|k| str_of(row, k)).find(|s| !s.is_empty()).map(|s| brief(s, 120)).unwrap_or_default(),
            amount,
            filled,
            bid,
            stake,
            market_id: row.get("marketId").and_then(scalar).unwrap_or_default(),
            token: ["tokenId", "positionId"].iter().find_map(|k| field(k)).unwrap_or_default(),
            salt: field("salt").unwrap_or_default(),
            expires: field("expiration").and_then(|t| t.parse().ok()).unwrap_or(0),
            v2,
        }
    }

    /// 已经是最终状态：不会再有新成交记到它头上（结算中的除外，见撤单后的二次核对）。
    pub fn is_final(&self) -> bool {
        self.amount > 0 && (self.filled >= self.amount || FINAL.contains(&self.status.as_str()))
    }

    /// 状态说全部成交、但没写成交数量的，按整张算。
    pub fn filled_amount(&self) -> u128 {
        if self.filled == 0 && FILLED.contains(&self.status.as_str()) {
            return self.amount;
        }
        self.filled.min(self.amount.max(self.filled))
    }
}

/// 价格（wei）× 份数（wei）/ 1e18。
pub fn mul_wei(price: u128, shares: u128) -> u128 {
    const E: u128 = 1_000_000_000_000_000_000;
    price / E * shares + price % E * (shares / E) + price % E * (shares % E) / E
}

/// 快照用的精简行：只解析要用的字段。
#[derive(Deserialize)]
struct PageRaw {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    cursor: Option<Value>,
}

pub struct Page {
    pub rows: Vec<Value>,
    pub cursor: String,
}

fn parse_page(body: &[u8]) -> ApiResult<Page> {
    let bad = |t: String| ApiError::new(ErrKind::Unknown, t);
    let raw: PageRaw = serde_json::from_slice(body).map_err(|e| bad(format!("Predict 列表应答读不懂（{e}）")))?;
    if raw.success == Some(false) {
        return Err(bad("Predict 接口返回 success=false".into()));
    }
    let rows = match raw.data {
        Some(Value::Array(a)) => a,
        Some(Value::Object(mut o)) => ["items", "orders", "positions", "results", "rows"]
            .iter()
            .find_map(|k| match o.remove(*k) {
                Some(Value::Array(a)) => Some(a),
                _ => None,
            })
            .unwrap_or_default(),
        Some(Value::Null) => vec![],
        // 什么都没说的应答不能当成“一张都没有”
        _ if raw.success != Some(true) => return Err(bad("Predict 列表应答是空的（没有任何内容），这次没读到".into())),
        _ => vec![],
    };
    let cursor = match raw.cursor {
        Some(Value::Object(o)) => ["after", "next", "endCursor"].iter().find_map(|k| o.get(*k).and_then(scalar)).unwrap_or_default(),
        Some(v) => scalar(&v).unwrap_or_default(),
        None => String::new(),
    };
    Ok(Page { rows: rows.into_iter().filter(Value::is_object).collect(), cursor })
}

/// 错误应答里的原因：（代码, 说明）。
fn error_words(body: &[u8]) -> (String, String) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return (String::new(), String::new()) };
    let code = str_of(&v, "error").to_string();
    for key in ["description", "msg", "message", "detail", "error"] {
        let text = match v.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => a.iter().filter_map(scalar).collect::<Vec<_>>().join("；"),
            Some(o @ Value::Object(_)) => {
                ["message", "msg", "detail"].iter().map(|k| str_of(o, k)).find(|s| !s.is_empty()).unwrap_or("").into()
            }
            _ => continue,
        };
        if !text.trim().is_empty() {
            return (code, brief(text.trim(), 200));
        }
    }
    (code, String::new())
}

fn http_error(status: u16, body: &[u8]) -> ApiError {
    let (code, why) = error_words(body);
    let kind = match status {
        429 => ErrKind::Limited,
        401 | 403 | 405 => ErrKind::Access,
        404 => ErrKind::Missing,
        408 => ErrKind::Unknown,
        400..=499 => ErrKind::Refused,
        _ => ErrKind::Unknown,
    };
    let mut text = format!("HTTP {status}");
    if !code.is_empty() && !why.contains(&code) {
        text += &format!("：{code}");
    }
    if !why.is_empty() {
        text += &format!("：{why}");
    }
    ApiError { status, code, ..ApiError::new(kind, clean(&text)) }
}

fn jwt_expiry_ms(token: &str) -> i64 {
    token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("exp").and_then(Value::as_i64))
        .map_or(0, |s| s * 1000)
}

/// 路径里的一段：只放行安全字符。
pub fn segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    if out == "." || out == ".." {
        out = out.replace('.', "%2E");
    }
    out
}

pub struct Lanes {
    pub cancel: Arc<Lane>,
    pub order: Arc<Lane>,
    pub scan: Arc<Lane>,
    pub bulk: Arc<Lane>,
}

pub struct Predict {
    pub clock: Clock,
    lanes: Lanes,
    keys: Vec<Arc<Key>>,
    wallet: Arc<Wallet>,
    /// 模拟运行：除登录外的写请求一律不发。
    dry: bool,
    /// 真实环境但账户打不开：什么写请求、登录后的读都不发，也绝不用模拟挂单簿代替。
    closed: std::sync::atomic::AtomicBool,
    /// 模拟运行时的挂单簿：只在本进程里，永远不成交。
    pub paper: Paper,
    metrics: Arc<Metrics>,
    page: usize,
}

/// 发一个请求要说明的事。
struct Ask<'a> {
    method: &'static str,
    path: String,
    body: Bytes,
    via: Via,
    class: Class,
    signed: bool,
    wait: Duration,
    key: &'a Arc<Key>,
    gzip: bool,
    /// 401 不代表登录失效（按哈希撤一张 Predict 不认识的单也回 401）。
    keep_login: bool,
    gate: Option<LastCheck<'a>>,
    route: Route,
}

impl Predict {
    pub fn new(
        base: &str,
        keys: &[String],
        wallet: Arc<Wallet>,
        dry: bool,
        limits: Limits,
        page: i64,
        clock: Clock,
        metrics: Arc<Metrics>,
        core: &Handle,
        cancel: &Handle,
    ) -> Result<Predict, String> {
        let (endpoint, _) = Endpoint::parse(base)?;
        let empty = [String::new()];
        let names: &[String] = if keys.is_empty() { &empty } else { keys };
        Ok(Predict {
            lanes: Lanes {
                cancel: Lane::start_with("撤单", endpoint.clone(), 2, cancel, ALERT),
                order: Lane::start("下单", endpoint.clone(), 2, core),
                scan: Lane::start("扫描", endpoint.clone(), 2, core),
                bulk: Lane::start("账户", endpoint, 1, core),
            },
            keys: names
                .iter()
                .map(|k| {
                    Arc::new(Key {
                        key: k.clone(),
                        budget: Arc::new(Budget::new(clock.clone(), limits)),
                        jwt: ArcSwapOption::empty(),
                        login: tokio::sync::Mutex::new(()),
                        login_error: Default::default(),
                        login_failed: Default::default(),
                        off_until: i64::MIN.into(),
                        off_why: Default::default(),
                        denied: Default::default(),
                    })
                })
                .collect(),
            clock,
            wallet,
            dry,
            closed: false.into(),
            paper: Paper::default(),
            metrics,
            page: page as usize,
        })
    }

    pub fn is_dry(&self) -> bool {
        self.dry
    }
    /// 账户打不开：从此只能读公开的市场信息。
    pub fn close(&self) {
        self.closed.store(true, Relaxed);
    }
    pub fn main(&self) -> &Arc<Key> {
        &self.keys[0]
    }
    pub fn keys(&self) -> &[Arc<Key>] {
        &self.keys
    }
    pub fn budget(&self) -> &Arc<Budget> {
        &self.keys[0].budget
    }
    pub fn lanes(&self) -> &Lanes {
        &self.lanes
    }
    pub fn lane_status(&self) -> Vec<LaneStatus> {
        [&self.lanes.cancel, &self.lanes.order, &self.lanes.scan, &self.lanes.bulk].iter().map(|l| l.status()).collect()
    }

    pub fn stop(&self) {
        for l in [&self.lanes.cancel, &self.lanes.order, &self.lanes.scan, &self.lanes.bulk] {
            l.stop();
        }
    }

    fn lane(&self, via: Via) -> &Arc<Lane> {
        match via {
            Via::Cancel => &self.lanes.cancel,
            Via::Order => &self.lanes.order,
            Via::Scan => &self.lanes.scan,
            Via::Bulk => &self.lanes.bulk,
        }
    }

    /// 几把 Key 里挑一把没停用、不在冷却的，越闲越先；都不行时用主 Key。
    pub fn pick_key(&self, group: Group) -> &Arc<Key> {
        if self.keys.len() == 1 {
            return &self.keys[0];
        }
        let now = self.clock.now_us();
        self.keys
            .iter()
            .filter(|k| k.usable(now) && k.budget.cooling(group).is_none())
            .min_by_key(|k| k.budget.load(group))
            .unwrap_or_else(|| self.home())
    }

    /// 给一场的两边挑一把 Key：这一秒还排得下的优先，其次才比这一分钟谁更闲。挑中就先占上，
    /// 免得同一刻发布的二十几场全挤到同一把上，后面的白等一秒。
    pub fn pick_for_pair(&self) -> Pledge {
        let now = self.clock.now_us();
        let free = |k: &&Arc<Key>| k.usable(now) && k.budget.cooling(Group::Place).is_none();
        let rank = |k: &&Arc<Key>| {
            let room = k.budget.room();
            (if room >= 2 { 0 } else { 2 - room }, k.budget.load(Group::Place))
        };
        let key = if self.keys.len() == 1 {
            &self.keys[0]
        } else {
            self.keys.iter().filter(free).min_by_key(rank).unwrap_or_else(|| self.home())
        };
        key.budget.pledged.fetch_add(2, Relaxed);
        Pledge { key: key.clone(), left: AtomicI64::new(2) }
    }

    /// 固定用一把 Key 的事（翻页读账户）：主 Key，它停用时换下一把。
    pub fn home(&self) -> &Arc<Key> {
        let now = self.clock.now_us();
        self.keys.iter().find(|k| k.usable(now)).unwrap_or(&self.keys[0])
    }

    /// 现在一把 Key 都用不了的原因。只读原子数，不拿锁。
    pub fn trouble(&self, group: Group) -> Option<String> {
        let now = self.clock.now_us();
        if self.keys.iter().any(|k| k.usable(now) && k.budget.cooling(group).is_none()) {
            return None;
        }
        match self.keys.iter().find(|k| k.usable(now)).and_then(|k| k.budget.cooling(group)) {
            Some(c) => Some(c.to_string()),
            None => Some("接口 Key 被拒绝访问或登录不上，一分钟后再试".into()),
        }
    }

    async fn once(&self, a: &Ask<'_>, token: Option<&str>) -> ApiResult<Answer> {
        let group = Group::of(a.method, &a.path);
        // 模拟运行的总闸：除了登录，任何写请求都不出这个进程
        if self.dry && a.method != "GET" && a.path != "/v1/auth" {
            return Err(ApiError::new(ErrKind::DryRun, "模拟运行：没有发送真实请求"));
        }
        if (a.signed || a.method != "GET") && self.closed.load(Relaxed) {
            return Err(ApiError::new(ErrKind::Access, "账户没有打开，没有发送请求"));
        }
        let budget = &a.key.budget;
        let turn = budget.take(group, a.class).await.map_err(|c| ApiError::new(ErrKind::Cooling, c.to_string()))?;
        if group == Group::Place {
            self.metrics.record(Stage::PlaceQueue, turn.waited);
        }
        if let Some(why) = a.gate.and_then(|g| g()) {
            budget.refund(group, &turn);
            return Err(ApiError::new(ErrKind::Held, why));
        }
        let mut headers: Vec<(&'static str, String)> = vec![("accept", "application/json".into()), ("user-agent", AGENT.into())];
        if a.gzip {
            headers.push(("accept-encoding", "gzip".into()));
        }
        if !a.key.key.is_empty() {
            headers.push(("x-api-key", a.key.key.clone()));
        }
        if let Some(t) = token {
            headers.push(("authorization", format!("Bearer {t}")));
        }
        let sent = self.clock.now_us();
        let wait = self.clock.real(a.wait);
        let answer = if group == Group::Cancel {
            self.hedged(a, &headers, wait).await
        } else {
            self.lane(a.via).send_by(a.method, &a.path, &headers, a.body.clone(), wait, &a.route).await
        };
        let mut answer = answer.map_err(|e| {
            let kind = if e.fault == Fault::NotSent { ErrKind::NotSent } else { ErrKind::Unknown };
            if kind == ErrKind::NotSent {
                budget.refund(group, &turn);
            }
            ApiError { wire: e.wire, spot: a.route.used.load(Relaxed), ..ApiError::new(kind, clean(&e.text)) }
        })?;
        budget.note_answer_to(group, answer.status, &answer.headers, sent);
        if let Some(date) = answer.headers.get("date").and_then(|v| v.to_str().ok()).and_then(parse_http_date) {
            self.clock.note_server_date(date, sent, self.clock.at(answer.trip.head));
        }
        if answer.headers.get("content-encoding").is_some_and(|v| v == "gzip") {
            use std::io::Read;
            let mut out = Vec::with_capacity(answer.body.len() * 8);
            flate2::read::GzDecoder::new(&answer.body[..])
                .take(256 << 20)
                .read_to_end(&mut out)
                .map_err(|e| ApiError::new(ErrKind::Unknown, format!("应答解压失败：{e}")))?;
            answer.body = out.into();
        }
        if !(200..300).contains(&answer.status) {
            let spot = a.route.used.load(Relaxed);
            return Err(ApiError { wire: Some(answer.trip.wire), spot, ..http_error(answer.status, &answer.body) });
        }
        Ok(answer)
    }

    /// 撤单：一会儿没有应答，就在另一条连接上再发一份；还没有，就新建一条连接再发。哪份先有结果用哪份。
    /// 撤单重复发没有害处，悄悄断掉的连接却会让人白等好几秒。
    async fn hedged(&self, a: &Ask<'_>, headers: &[(&'static str, String)], wait: Duration) -> Result<Answer, NetError> {
        use futures_util::stream::{FuturesUnordered, StreamExt};
        let lane = self.lane(a.via);
        let began = Instant::now();
        let first = &a.route;
        let (second, third) = (Route::default(), Route::fresh());
        let send = |n: usize, route| async move {
            let left = wait.saturating_sub(began.elapsed());
            (n, lane.send_by(a.method, &a.path, headers, a.body.clone(), left, route).await)
        };
        let mut flying = FuturesUnordered::new();
        flying.push(send(0, first));
        // 测试里时钟走得快，补发的等待不能跟着缩得太短
        let due = HEDGES.map(|d| self.clock.real(d).max(d.mul_f64(0.2)));
        let (mut stage, mut failed) = (0, None);
        loop {
            let next = due.get(stage).map(|d| (began + *d).into());
            let got = match next {
                Some(at) => tokio::time::timeout_at(at, flying.next()).await,
                None => Ok(flying.next().await),
            };
            match got {
                Ok(Some((n, Ok(mut answer)))) => {
                    if n > 0 {
                        lane.doubt(first.used.load(Relaxed), began);
                    }
                    // 写出的时刻按最早那一份算：调度误差说的是第一次什么时候发出去
                    answer.trip.wire = lane.written(first).unwrap_or(answer.trip.wire).min(answer.trip.wire);
                    return Ok(answer);
                }
                // 没有别的在路上了：马上告诉上面，由它决定怎么重发
                Ok(Some((_, Err(e)))) => {
                    let e = failed.get_or_insert(e);
                    if flying.is_empty() {
                        return Err(e.clone());
                    }
                }
                Ok(None) => return Err(failed.unwrap_or(NetError { fault: Fault::Broken, text: "没有结果".into(), wire: None })),
                Err(_) => {
                    stage += 1;
                    a.key.budget.also(Group::Cancel);
                    self.metrics.add(Count::CancelResent, 1);
                    let route = if stage == 1 {
                        second.avoid.store(first.used.load(Relaxed), Relaxed);
                        &second
                    } else {
                        &third
                    };
                    flying.push(send(stage, route));
                }
            }
        }
    }

    async fn call(&self, a: Ask<'_>) -> ApiResult<Answer> {
        if !a.signed || self.closed.load(Relaxed) {
            return self.once(&a, None).await;
        }
        let jwt = self.token(a.key).await?;
        match self.once(&a, Some(&jwt.token)).await {
            Err(e) if e.status == 401 && !a.keep_login => {
                // 只作废被拒的那一个凭证；别的请求刚换的新凭证留着
                let current = a.key.jwt.load_full();
                if current.is_some_and(|c| Arc::ptr_eq(&c, &jwt)) {
                    a.key.jwt.store(None);
                }
                let jwt = self.token(a.key).await?;
                let again = self.once(&a, Some(&jwt.token)).await;
                if let Err(e) = again.as_ref().map_err(|e| e.clone()) {
                    if e.status == 401 {
                        // 刚换的凭证也不认：这把 Key 不能用了
                        a.key.put_aside(self.clock.now_us(), &e.text);
                    }
                }
                again
            }
            Err(e) if e.status == 403 => {
                // 一次 403 可能只是那一张单的问题；接连几次都是，就是这把 Key 被停了
                if a.key.denied.fetch_add(1, Relaxed) + 1 >= DENIED_MAX {
                    a.key.put_aside(self.clock.now_us(), &e.text);
                }
                Err(e)
            }
            Ok(answer) => {
                a.key.denied.store(0, Relaxed);
                Ok(answer)
            }
            r => r,
        }
    }

    fn get<'a>(&self, key: &'a Arc<Key>, path: String, via: Via, class: Class, signed: bool) -> Ask<'a> {
        Ask {
            method: "GET",
            path,
            body: Bytes::new(),
            via,
            class,
            signed,
            wait: API_TIMEOUT,
            key,
            gzip: false,
            keep_login: false,
            gate: None,
            route: Route::default(),
        }
    }

    fn post<'a>(&self, key: &'a Arc<Key>, path: &str, body: impl Into<Bytes>, via: Via, class: Class, wait: Duration) -> Ask<'a> {
        Ask {
            method: "POST",
            path: path.into(),
            body: body.into(),
            via,
            class,
            signed: true,
            wait,
            key,
            gzip: false,
            keep_login: false,
            gate: None,
            route: Route::default(),
        }
    }

    // --- 登录 -------------------------------------------------------------------------------------------------

    fn fresh(&self, key: &Key, margin: i64) -> Option<Arc<Jwt>> {
        key.jwt.load_full().filter(|j| j.exp_ms == 0 || self.clock.now_ms() < j.exp_ms - margin)
    }

    /// 发请求用的凭证。换新由后台提前做；这里只要还没过期就直接用，撤单不为换凭证等一个来回。
    async fn token(&self, key: &Arc<Key>) -> ApiResult<Arc<Jwt>> {
        if let Some(j) = self.fresh(key, JWT_MARGIN_MS) {
            return Ok(j);
        }
        let _one = key.login.lock().await;
        if let Some(j) = self.fresh(key, JWT_MARGIN_MS) {
            return Ok(j);
        }
        // 前面排队的刚试过：大家用同一个结果
        let failed = key.login_failed.lock().clone();
        if let Some((_, e)) = failed.filter(|(at, _)| self.clock.now_ms() - at < LOGIN_AGAIN_MS) {
            return Err(e);
        }
        self.sign_in(key, LOGIN_TIMEOUT).await
    }

    async fn sign_in(&self, key: &Arc<Key>, wait: Duration) -> ApiResult<Arc<Jwt>> {
        let done = async {
            let mut ask = self.get(key, "/v1/auth/message".into(), Via::Order, Class::Fresh, false);
            ask.wait = wait;
            let answer: Value = json_of(&self.once(&ask, None).await?)?;
            let message = answer.pointer("/data/message").and_then(Value::as_str).unwrap_or("");
            if message.is_empty() {
                return Err(ApiError::new(ErrKind::Unknown, "登录消息格式异常"));
            }
            let signature = self.wallet.sign_login(message).map_err(|e| ApiError::new(ErrKind::Access, e.to_string()))?;
            let body = json!({"signer": self.wallet.maker_text(), "signature": signature, "message": message}).to_string();
            let mut ask = self.post(key, "/v1/auth", body, Via::Order, Class::Fresh, wait);
            ask.signed = false;
            let answer: Value = json_of(&self.once(&ask, None).await?)?;
            // 应答本身绝不进日志：里面有凭证
            let token = answer.pointer("/data/token").and_then(Value::as_str).unwrap_or("").to_string();
            if token.is_empty() {
                return Err(ApiError::new(ErrKind::Unknown, "登录没有返回凭证"));
            }
            Ok(Arc::new(Jwt { exp_ms: jwt_expiry_ms(&token), token, got_ms: self.clock.now_ms() }))
        }
        .await;
        match done {
            Ok(jwt) => {
                key.login_error.lock().clear();
                *key.login_failed.lock() = None;
                key.off_until.store(i64::MIN, Relaxed);
                key.jwt.store(Some(jwt.clone()));
                Ok(jwt)
            }
            Err(e) => {
                *key.login_error.lock() = e.text.clone();
                // 不管登录为什么失败，要发的那个请求肯定没有发出去
                let e = ApiError::new(ErrKind::NoLogin, format!("登录没成：{}", e.text));
                *key.login_failed.lock() = Some((self.clock.now_ms(), e.clone()));
                if self.fresh(key, JWT_MARGIN_MS).is_none() {
                    key.put_aside(self.clock.now_us(), &e.text);
                }
                Err(e)
            }
        }
    }

    /// 后台保鲜：快到期时提前换，热路径上永远有现成的凭证。
    pub async fn keep_signed_in(&self) -> ApiResult<()> {
        if self.dry {
            return Ok(());
        }
        let mut failed = None;
        let aging = |k: &Key| k.jwt.load_full().is_none_or(|j| j.aging(self.clock.now_ms()));
        for key in &self.keys {
            if aging(key) {
                let _one = key.login.lock().await;
                if aging(key) {
                    // 一把登不上不耽误别的
                    if let Err(e) = self.sign_in(key, API_TIMEOUT).await {
                        failed.get_or_insert(e);
                    }
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// 至少有一把 Key 登录着、能用。
    pub fn signed_in(&self) -> bool {
        let now = self.clock.now_us();
        self.dry || self.keys.iter().any(|k| k.usable(now) && self.fresh(k, JWT_MARGIN_MS).is_some())
    }

    pub fn login_error(&self) -> String {
        self.keys.iter().map(|k| k.login_error()).find(|e| !e.is_empty()).unwrap_or_default()
    }

    // --- 市场 -------------------------------------------------------------------------------------------------

    /// 按链接查一场：Ok(None) = 还没发布。
    pub async fn category(&self, slug: &str, class: Class) -> ApiResult<(Option<Listing>, Trip)> {
        let key = self.pick_key(Group::Category);
        let ask = self.get(key, format!("/v1/categories/{}", segment(slug)), Via::Scan, class, false);
        let started = Instant::now();
        match self.once(&ask, None).await {
            Ok(a) => {
                self.metrics.record(Stage::ListingRead, a.trip.done - a.trip.wire);
                let found = parse_category(&a.body, slug).map_err(|e| ApiError::new(ErrKind::Unknown, e))?;
                Ok((found, a.trip))
            }
            Err(e) if e.kind == ErrKind::Missing => {
                let now = Instant::now();
                Ok((None, Trip { called: started, wire: started, head: now, done: now, cold: false }))
            }
            Err(e) => Err(e),
        }
    }

    /// 一个系列所有未结束的场次（一次一页，最多 100 场）。
    pub async fn rounds(&self, series: &str, after: &str) -> ApiResult<(Vec<Listing>, Option<String>)> {
        let mut path = format!("/v1/series/{}/rounds?first=100", segment(series));
        if !after.is_empty() {
            path += &format!("&after={}", segment(after));
        }
        let mut ask = self.get(self.pick_key(Group::Category), path, Via::Bulk, Class::Low, false);
        ask.gzip = true;
        let a = self.once(&ask, None).await?;
        parse_rounds(&a.body).map_err(|e| ApiError::new(ErrKind::Unknown, e))
    }

    /// 市场详情原文。
    pub async fn market_raw(&self, id: &str, class: Class) -> ApiResult<Value> {
        let ask = self.get(self.pick_key(Group::Market), format!("/v1/markets/{}", segment(id)), Via::Scan, class, false);
        let mut v: Value = json_of(&self.once(&ask, None).await?)?;
        if v.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(ApiError::new(ErrKind::Unknown, "Predict 接口返回 success=false"));
        }
        let market = if v.get("data").is_some() { v["data"].take() } else { v };
        if market.as_object().is_none_or(|o| o.is_empty()) {
            return Err(ApiError::new(ErrKind::Unknown, "Predict 市场详情格式异常"));
        }
        Ok(market)
    }

    pub async fn market(&self, id: &str, slug: &str, protocol: Protocol, class: Class) -> ApiResult<Listing> {
        Ok(Listing::from_market(&self.market_raw(id, class).await?, slug, protocol))
    }

    pub async fn orderbook(&self, id: &str) -> ApiResult<Value> {
        let ask = self.get(self.pick_key(Group::Book), format!("/v1/markets/{}/orderbook", segment(id)), Via::Scan, Class::Low, false);
        let mut v: Value = json_of(&self.once(&ask, None).await?)?;
        Ok(if v.get("data").is_some() { v["data"].take() } else { v })
    }

    // --- 订单 -------------------------------------------------------------------------------------------------

    /// 下一张单。返回应答和各阶段时刻；第二个数是等接口额度的时间。
    pub async fn place(&self, key: &Arc<Key>, v2: bool, body: Bytes, class: Class, gate: LastCheck<'_>) -> ApiResult<(Placed, Trip)> {
        if self.dry {
            return match gate() {
                Some(why) => Err(ApiError::new(ErrKind::Held, why)),
                None => self.paper.place(&body, v2),
            };
        }
        let mut ask = self.post(key, if v2 { "/v2/orders" } else { "/v1/orders" }, body, Via::Order, class, ORDER_TIMEOUT);
        ask.gate = Some(gate);
        let a = self.call(ask).await?;
        self.metrics.record(Stage::PlaceAnswer, a.trip.done - a.trip.wire);
        self.metrics.record(Stage::PlaceWire, a.trip.wire - a.trip.called);
        let v: Value = serde_json::from_slice(&a.body)
            .map_err(|_| ApiError::new(ErrKind::Unknown, "下单应答读不懂（订单可能已被接受，按哈希核对）"))?;
        if v.get("success").and_then(Value::as_bool) == Some(false) {
            let (code, why) = error_words(&a.body);
            let why = if why.is_empty() { "Predict 没有说明原因".into() } else { why };
            let head = if code.is_empty() || why.contains(&code) { String::new() } else { format!("{code}：") };
            let text = clean(&format!("下单被拒绝：{head}{why}"));
            return Err(ApiError { status: a.status, code, wire: Some(a.trip.wire), ..ApiError::new(ErrKind::Refused, text) });
        }
        let data = v.get("data").unwrap_or(&Value::Null);
        let pick = |names: &[&str]| names.iter().find_map(|k| data.get(*k).and_then(scalar)).unwrap_or_default();
        let id = pick(&["orderId", "id", "order_id"]);
        if id.is_empty() {
            return Err(ApiError::new(ErrKind::Unknown, "下单应答没有订单号（订单可能已被接受，按哈希核对）"));
        }
        Ok((Placed { id, hash: pick(&["orderHash", "hash"]).to_lowercase() }, a.trip))
    }

    /// 撤单请求的正文，可以提前准备好。
    pub fn remove_body(v2: bool, ids: &[String]) -> Bytes {
        let list = serde_json::to_string(ids).expect("字符串列表");
        if v2 { format!("{{\"ids\":{list}}}") } else { format!("{{\"data\":{{\"ids\":{list}}}}}") }.into()
    }

    /// 撤一批（最多 100 张）。`wait`：等应答多久；`avoid`：重发时要避开的那条连接，0 = 随意。
    pub async fn remove(&self, key: &Arc<Key>, v2: bool, body: Bytes, wait: Duration, avoid: usize) -> ApiResult<(Removed, Trip)> {
        if self.dry {
            return Ok(self.paper.remove(&body, false));
        }
        let ask = self.post(key, if v2 { "/v2/orders/remove" } else { "/v1/orders/remove" }, body, Via::Cancel, Class::Urgent, wait);
        ask.route.avoid.store(avoid, Relaxed);
        self.removed(ask).await
    }

    /// 按订单哈希撤：下单应答丢了、还不知道订单号时用。只要有一张 Predict 不认识，整个请求被拒，所以一次只撤一张。
    pub async fn remove_by_hash(&self, key: &Arc<Key>, v2: bool, hash: &str, wait: Duration) -> ApiResult<(Removed, Trip)> {
        let body = if v2 { json!({"hashes": [hash]}) } else { json!({"data": {"hashes": [hash]}}) }.to_string();
        if self.dry {
            return Ok(self.paper.remove(body.as_bytes(), true));
        }
        let path = if v2 { "/v2/orders/remove-by-hash" } else { "/v1/orders/remove-by-hash" };
        let mut ask = self.post(key, path, body, Via::Cancel, Class::Urgent, wait);
        ask.keep_login = true;
        self.removed(ask).await
    }

    async fn removed(&self, ask: Ask<'_>) -> ApiResult<(Removed, Trip)> {
        let a = self.call(ask).await.inspect_err(|e| {
            if !e.unprocessed() {
                self.metrics.add(Count::CancelFailed, 1);
            }
        })?;
        self.metrics.record(Stage::CancelAnswer, a.trip.done - a.trip.wire);
        let v: Value = json_of(&a)?;
        if !v.is_object() || v.get("success").and_then(Value::as_bool) == Some(false) {
            let (code, why) = error_words(&a.body);
            let why = [why, code.clone()].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| "Predict 没有说明原因".into());
            let text = clean(&format!("撤单被拒绝：{why}"));
            return Err(ApiError { status: a.status, code, wire: Some(a.trip.wire), ..ApiError::new(ErrKind::Refused, text) });
        }
        let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
        let list = |k: &str| data.get(k).and_then(Value::as_array).map_or(vec![], |a| a.iter().filter_map(scalar).collect());
        Ok((Removed { removed: list("removed"), noop: list("noop"), rejected: list("rejected"), pending: list("pending") }, a.trip))
    }

    /// 按哈希读一张单；Predict 说没有这张单时返回 None。
    pub async fn order(&self, v2: bool, hash: &str, via: Via, class: Class) -> ApiResult<Option<OrderRow>> {
        if self.dry {
            return Ok(self.paper.order(hash));
        }
        let path = format!("{}/{}", if v2 { "/v2/orders" } else { "/v1/orders" }, segment(hash));
        let key = self.pick_key(Group::OrderRead);
        let mut v: Value = match self.call(self.get(key, path, via, class, true)).await {
            Ok(a) => {
                self.metrics.record(Stage::OrderRead, a.trip.done - a.trip.wire);
                json_of(&a)?
            }
            Err(e) if e.kind == ErrKind::Missing => return Ok(None),
            Err(e) => return Err(e),
        };
        if v.get("success").and_then(Value::as_bool) == Some(false) || v.as_object().is_none_or(|o| o.is_empty()) {
            // 空应答不能当成“没有这张单”
            return Err(ApiError::new(ErrKind::Unknown, "Predict 订单应答是空的或说失败，这次没读到这张单"));
        }
        let data = if v.get("data").is_some() { v["data"].take() } else { v };
        let row = match data {
            Value::Array(list) => list.into_iter().find(|r| OrderRow::parse(r, v2).hash == hash.to_lowercase()),
            o @ Value::Object(_) => Some(o),
            _ => None,
        };
        Ok(row.filter(|r| r.get("id").is_some_and(|i| !i.is_null()) || r.get("status").is_some()).map(|r| OrderRow::parse(&r, v2)))
    }

    /// 读一个列表的一页。
    pub async fn page(&self, path: &str, query: &str, after: &str, size: usize, signed: bool, class: Class) -> ApiResult<Page> {
        let mut full = format!("{path}?{query}{}first={size}", if query.is_empty() { "" } else { "&" });
        if !after.is_empty() {
            full += &format!("&after={}", segment(after));
        }
        let mut ask = self.get(self.home(), full, Via::Bulk, class, signed);
        ask.gzip = true;
        ask.wait = Duration::from_secs(20);
        parse_page(&self.call(ask).await?.body)
    }

    /// 读完整个列表；翻到上限还没完时报错，不能把半份名单当全部。
    pub async fn all_pages(&self, path: &str, query: &str, max_pages: usize) -> ApiResult<(Vec<Value>, usize)> {
        let size = match path {
            "/v1/positions" => self.page.min(100),
            p if p.starts_with("/v2/") => self.page.min(150),
            _ => self.page,
        };
        let (mut rows, mut after) = (vec![], String::new());
        for n in 1..=max_pages {
            let page = self.page(path, query, &after, size, true, Class::Normal).await?;
            let empty = page.rows.is_empty();
            rows.extend(page.rows);
            if page.cursor.is_empty() || empty || page.cursor == after {
                return Ok((rows, n));
            }
            after = page.cursor;
        }
        Err(ApiError::new(ErrKind::Unknown, format!("账户列表没有读完整（读了 {} 条、{max_pages} 页还没到底）", rows.len())))
    }

    /// 账户全部挂单（每张单只留一行，翻页时名单移动会让边界上的单出现两次）。
    pub async fn open_orders(&self, v2: bool) -> ApiResult<(Vec<OrderRow>, usize)> {
        if self.dry {
            return Ok((self.paper.open(v2), 1));
        }
        let (rows, pages) = self.all_pages(if v2 { "/v2/orders" } else { "/v1/orders" }, "status=OPEN", 600).await?;
        let mut seen = std::collections::HashMap::with_capacity(rows.len());
        let mut out: Vec<OrderRow> = Vec::with_capacity(rows.len());
        for r in &rows {
            let row = OrderRow::parse(r, v2);
            let mark = if row.id.is_empty() { row.hash.clone() } else { row.id.clone() };
            match seen.entry(mark) {
                std::collections::hash_map::Entry::Occupied(e) => out[*e.get()] = row,
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(out.len());
                    out.push(row);
                }
            }
        }
        Ok((out, pages))
    }

    pub async fn positions(&self) -> ApiResult<Vec<Value>> {
        // 只要已经出结果的市场；输掉的默认不列。不加条件会把以前全部持仓都翻一遍
        Ok(self.all_pages("/v1/positions", "isResolved=true", 200).await?.0)
    }

    /// 新协议持仓的领取授权。
    pub async fn redeem_authorization(&self, positions: &[Vec<String>], amounts: &[Vec<String>]) -> ApiResult<Value> {
        let body = json!({"positionIds": positions, "amounts": amounts}).to_string();
        let a = self.call(self.post(self.home(), "/v1/gateway/authorize/redeem", body, Via::Bulk, Class::Normal, API_TIMEOUT)).await?;
        let mut v: Value = json_of(&a)?;
        let data = if v.get("data").is_some_and(Value::is_object) { v["data"].take() } else { v };
        if ["validFrom", "refBlock", "nonce", "signature"].iter().any(|k| data.get(*k).is_none_or(Value::is_null)) {
            return Err(ApiError::new(ErrKind::Unknown, "Predict 没有给出领取授权"));
        }
        Ok(data)
    }
}

fn json_of(a: &Answer) -> ApiResult<Value> {
    if a.body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&a.body).map_err(|_| ApiError::new(ErrKind::Unknown, "Predict 接口未返回有效 JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_rows() {
        let v1 = json!({"id": 12, "marketId": 5, "status": "OPEN", "amount": "10000000000000000000", "amountFilled": "2500000000000000000",
                        "order": {"hash": "0xAB", "side": 0, "makerAmount": "4900000000000000000", "tokenId": "77"}});
        let r = OrderRow::parse(&v1, false);
        assert_eq!(
            (r.id.as_str(), r.hash.as_str(), r.bid, r.stake, r.token.as_str()),
            ("12", "0xab", true, 4_900_000_000_000_000_000, "77")
        );
        assert!(!r.is_final());
        let v2 = json!({"id": "9", "hash": "0xcd", "status": "CANCELLED", "statusReason": "REJECTED_POST_ONLY", "side": "BID", "price": "490000000000000000",
                        "amount": "10000000000000000000", "amountFilled": "0"});
        let r = OrderRow::parse(&v2, true);
        assert_eq!((r.stake, r.reason.as_str(), r.is_final()), (4_900_000_000_000_000_000, "REJECTED_POST_ONLY", true));
        let r = OrderRow::parse(&json!({"id": 1, "status": "FILLED", "amount": "5", "amountFilled": "0"}), false);
        assert_eq!(r.filled_amount(), 5);
        // 没写数量的记录不算最终
        assert!(!OrderRow::parse(&json!({"id": 1, "status": "CANCELLED"}), false).is_final());
    }

    #[test]
    fn lists_never_read_as_empty_by_mistake() {
        assert!(parse_page(b"{}").is_err());
        assert!(parse_page(br#"{"success":false}"#).is_err());
        assert!(parse_page(b"<html>").is_err());
        assert_eq!(parse_page(br#"{"success":true,"data":[]}"#).unwrap().rows.len(), 0);
        let p = parse_page(br#"{"success":true,"data":[{"id":1},3],"cursor":"abc"}"#).unwrap();
        assert_eq!((p.rows.len(), p.cursor.as_str()), (1, "abc"));
        assert_eq!(parse_page(br#"{"data":{"items":[{"id":1}]},"cursor":{"after":"x"}}"#).unwrap().cursor, "x");
    }

    #[test]
    fn errors_are_sorted() {
        let e = http_error(400, br#"{"success":false,"error":"create_order_insufficient_collateral_balance","message":"not enough USDT"}"#);
        assert_eq!((e.kind, e.code.as_str()), (ErrKind::Refused, "create_order_insufficient_collateral_balance"));
        assert_eq!(e.text, "HTTP 400：create_order_insufficient_collateral_balance：not enough USDT");
        assert_eq!(http_error(408, b"").kind, ErrKind::Unknown);
        assert_eq!(http_error(429, b"").kind, ErrKind::Limited);
        assert_eq!(http_error(403, b"").kind, ErrKind::Access);
        assert_eq!(http_error(502, b"<html>").kind, ErrKind::Unknown);
        assert_eq!(segment("a/../b?x"), "a%2F..%2Fb%3Fx");
        assert_eq!(segment(".."), "%2E%2E");
    }

    #[test]
    fn jwt_expiry() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":1798048790}"#);
        assert_eq!(jwt_expiry_ms(&format!("a.{payload}.c")), 1_798_048_790_000);
        assert_eq!(jwt_expiry_ms("坏的"), 0);
    }

    #[test]
    fn removal_bodies() {
        let ids = vec!["1".to_string(), "2".into()];
        assert_eq!(&Predict::remove_body(false, &ids)[..], br#"{"data":{"ids":["1","2"]}}"#);
        assert_eq!(&Predict::remove_body(true, &ids)[..], br#"{"ids":["1","2"]}"#);
        assert_eq!(mul_wei(490_000_000_000_000_000, 3_333_000_000_000_000_000), 1_633_170_000_000_000_000);
    }

    #[test]
    fn a_burst_of_pairs_spreads_over_the_keys() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let api = two_keys(&rt);
        // 同一刻发布 23 场 = 46 个请求，一把 Key 一秒只能发 38 个
        let mut picked: Vec<Pledge> = (0..23).map(|_| api.pick_for_pair()).collect();
        let on = |p: &[Pledge], i: usize| p.iter().filter(|x| Arc::ptr_eq(&x.key, &api.keys()[i])).count();
        assert_eq!((on(&picked, 0), on(&picked, 1)), (19, 4), "第一把排满了才用第二把，一场都不用等");
        picked.extend((0..20).map(|_| api.pick_for_pair()));
        assert!(on(&picked, 0).abs_diff(on(&picked, 1)) <= 1, "都排满以后平摊：{} {}", on(&picked, 0), on(&picked, 1));
        // 轮到的、算了的都退干净
        picked[0].taken();
        picked[0].taken();
        picked[0].taken();
        drop(picked);
        assert!(api.keys().iter().all(|k| k.budget.pledged.load(Relaxed) == 0 && k.budget.room() == 38));
        // 停用的不分
        api.keys()[0].put_aside(api.clock.now_us(), "测试");
        assert!(Arc::ptr_eq(&api.pick_for_pair().key, &api.keys()[1]));
        api.stop();
    }

    fn two_keys(rt: &tokio::runtime::Runtime) -> Predict {
        let limits = crate::network::pacer::Limits { trading: 0, general: 0, auto: true, base: 220, others: 0 };
        Predict::new(
            "http://127.0.0.1:9",
            &["主".to_string(), "备用".to_string()],
            Arc::new(Wallet::ephemeral(56)),
            false,
            limits,
            50,
            Clock::simulated(1_000_000, 1.0),
            Arc::default(),
            rt.handle(),
            rt.handle(),
        )
        .unwrap()
    }

    #[test]
    fn a_ready_key_carries_on_while_another_cools_down() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let api = two_keys(&rt);
        let picked = |g: Group| Arc::ptr_eq(api.pick_key(g), &api.keys()[1]);
        // 主 Key 下单被限流：下单、撤单都换到备用；读取类也不再用它
        api.keys()[0].budget.note_answer(Group::Place, 429, &hyper::HeaderMap::new());
        assert!(picked(Group::Place) && picked(Group::Cancel) && picked(Group::Category));
        // 备用只是读订单被限流：不挡撤单
        api.keys()[1].budget.note_answer(Group::OrderRead, 429, &hyper::HeaderMap::new());
        assert!(picked(Group::Cancel));
        api.stop();
    }
}
