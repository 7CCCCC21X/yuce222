//! 模拟的 Predict 接口（h2c）和 BNB 链节点（JSON-RPC）。
//!
//! 行为照官方文档：下单先查重、只做挂单方；撤单分 removed / noop / rejected / pending；
//! 每分钟、每秒限额按请求计数并写在应答头里；按哈希撤单时有一张不认识就整批 401。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use parking_lot::Mutex;
use preopen::market::cards::parse_slug;
use preopen::market::CardId;
use preopen::util::clock::Clock;
use serde_json::{json, Value};

pub const E18: u128 = 1_000_000_000_000_000_000;

#[derive(Clone, Debug)]
pub struct Order {
    pub id: String,
    pub hash: String,
    pub market: u64,
    pub token: String,
    pub amount: u128,
    pub maker: u128,
    pub filled: u128,
    pub status: String,
    pub reason: String,
    pub expires: i64,
    pub salt: String,
    pub v2: bool,
    pub placed_ms: i64,
    pub removed_ms: i64,
    /// 记录里的成交晚一步才显示：到这个时刻之前显示旧数。
    pub hidden_until: i64,
    pub shown: u128,
}

#[derive(Clone, Debug)]
pub struct Market {
    pub id: u64,
    pub slug: String,
    pub card: CardId,
    pub start: i64,
    pub v2: bool,
    pub status: String,
    pub trading: String,
    pub winner: Option<i64>,
    pub listed_ms: i64,
}

/// 对接下来某类请求动手脚。
#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    /// 直接回这个状态码，不处理。
    Status(u16, &'static str),
    /// 处理了，但永远不应答。
    Lost,
    /// 不处理，也不应答。
    Silent,
    /// 晚这么多毫秒才处理和应答。
    Slow(i64),
    /// 断开连接。
    Cut,
    /// 撤单：嘴上说撤掉了，其实没撤。
    Lie,
}

#[derive(Clone, Debug)]
pub struct Seen {
    pub at_us: i64,
    pub kind: &'static str,
    pub ids: usize,
    pub status: u16,
}

#[derive(Default)]
pub struct State {
    pub markets: BTreeMap<u64, Market>,
    pub by_slug: HashMap<String, u64>,
    pub orders: HashMap<String, Order>,
    pub by_id: HashMap<String, String>,
    /// 请求类别 → （只对哪一场的下单, 怎么坏）。
    pub faults: HashMap<&'static str, VecDeque<(String, Fault)>>,
    /// 用掉的故障：什么时候、哪类请求、什么故障。
    pub struck: Vec<(i64, &'static str, Fault)>,
    pub seen: Vec<Seen>,
    /// 同一个哈希收到第二次。
    pub duplicates: usize,
    /// 撤单先回 pending 的次数。
    pub pending_first: usize,
    pub balance: u128,
    pub allowance: u128,
    pub bnb: u128,
    pub positions: Vec<Value>,
    pub sent_tx: Vec<String>,
    /// 广播过的原始交易。
    pub raw_tx: Vec<Vec<u8>>,
    pub mine: bool,
    /// 走新协议的卡。
    pub v2_cards: Vec<CardId>,
    /// 每把 Key 各算各的（当作每把都来自不同的 App）。
    pub windows: HashMap<(String, &'static str), (i64, u32)>,
    pub second: HashMap<String, (i64, u32)>,
    pub limited: usize,
    /// 不认识系列接口（模拟旧版接口）。
    pub no_series: bool,
    /// 撤不掉的订单号：请求里带着它就整批被拒。
    pub poison: Vec<String>,
    /// 整批里有它就回 404（有的接口碰到不认识的编号就这样）。
    pub stranger_ids: Vec<String>,
    /// 停用了的接口 Key：登录和登录后的请求都拒绝。
    pub dead_keys: Vec<String>,
    /// 系列接口里的市场不写状态。
    pub bare_series: bool,
    /// 链节点全都只回“超过限额”。
    pub chain_down: bool,
    /// 开场在这段时间里的场次从来不发布。
    pub never_listed: (i64, i64),
    /// 登录凭证的有效期（毫秒）；0 = 一天。
    pub token_ms: i64,
    /// 这个时刻之前发的凭证作废了。
    pub revoked_before: i64,
    /// 别人的交易：种子；0 = 没有别人，盘口固定、成交记录是空的。
    pub floor_seed: u64,
    pub tales: BTreeMap<u64, super::floor::Tale>,
    /// 这几场的成交记录晚这么久才查得到。
    pub slow_index: HashMap<String, i64>,
}

/// 可以悄悄断掉的连接：断了之后写进去的石沉大海，也再读不到任何东西，但不报错。
struct Mutable {
    io: tokio::net::TcpStream,
    mute: Arc<AtomicBool>,
}

impl tokio::io::AsyncRead for Mutable {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.io).poll_read(cx, buf);
        let got = buf.filled().len() - before;
        if self.mute.load(Ordering::Relaxed) && got > 0 {
            // 读到的扔掉，继续等
            buf.set_filled(before);
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        r
    }
}
impl tokio::io::AsyncWrite for Mutable {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        if self.mute.load(Ordering::Relaxed) {
            return Poll::Ready(Ok(buf.len()));
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// 一条进来的连接：悄悄断掉的开关、处理过哪几类请求。
pub struct Wire {
    pub mute: Arc<AtomicBool>,
    pub kinds: Mutex<std::collections::BTreeSet<&'static str>>,
}

pub struct Sim {
    pub clock: Clock,
    pub addr: SocketAddr,
    pub rpc: SocketAddr,
    pub st: Mutex<State>,
    /// 进入提前范围后多久发布。
    pub lag_ms: i64,
    pub ahead_ms: i64,
    /// 应答延迟（现实微秒）。
    pub latency_us: AtomicU64,
    /// 每分钟 / 每秒限额；0 = 不限。
    pub limits: Mutex<(u32, u32, u32)>,
    next: AtomicU64,
    pub now_serving: AtomicUsize,
    pub busiest: AtomicUsize,
    /// 断网：已有连接全断，新连接一连上就断。
    pub down: AtomicBool,
    kick: tokio::sync::Notify,
    /// 链节点每次应答前等多久（现实毫秒）。
    pub chain_slow_ms: AtomicU64,
    pub wires: Mutex<Vec<Arc<Wire>>>,
}

fn kind_of(method: &str, path: &str) -> &'static str {
    let p = path.split('?').next().unwrap_or(path);
    match (method, p) {
        (_, "/v1/auth/message") | (_, "/v1/auth") => "auth",
        ("POST", "/v1/orders" | "/v2/orders") => "place",
        ("POST", "/v1/orders/remove" | "/v2/orders/remove") => "remove",
        ("POST", "/v1/orders/remove-by-hash" | "/v2/orders/remove-by-hash") => "remove-hash",
        ("GET", "/v1/orders" | "/v2/orders") => "orders",
        ("GET", "/v1/orders/matches" | "/v2/orders/matches") => "matches",
        ("GET", "/v1/positions") => "positions",
        ("POST", "/v1/gateway/authorize/redeem") => "authorize",
        ("GET", x) if x.starts_with("/v1/orders/") || x.starts_with("/v2/orders/") => "order",
        ("GET", x) if x.starts_with("/v1/categories/") => "category",
        ("GET", x) if x.starts_with("/v1/series/") => "series",
        ("GET", "/v1/markets/orderbooks") => "books",
        ("GET", x) if x.ends_with("/orderbook") => "book",
        ("GET", x) if x.starts_with("/v1/markets/") => "market",
        _ => "other",
    }
}

fn trading(kind: &str) -> bool {
    matches!(kind, "place" | "remove" | "remove-hash" | "orders" | "order" | "book" | "matches")
}

fn query(path: &str, key: &str) -> Option<String> {
    path.split_once('?')?.1.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v.to_string()))
}

struct Reply(u16, Value);

impl Sim {
    pub async fn start(clock: Clock, lag_ms: i64, ahead_min: i64) -> Arc<Sim> {
        let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sim = Arc::new(Sim {
            clock,
            addr: api.local_addr().unwrap(),
            rpc: rpc.local_addr().unwrap(),
            st: Mutex::new(State { balance: 1_000_000 * E18, allowance: u128::MAX, bnb: E18, mine: true, ..Default::default() }),
            lag_ms,
            ahead_ms: ahead_min * 60_000,
            latency_us: AtomicU64::new(0),
            limits: Mutex::new((0, 0, 0)),
            next: AtomicU64::new(1000),
            now_serving: AtomicUsize::new(0),
            busiest: AtomicUsize::new(0),
            down: false.into(),
            kick: Default::default(),
            chain_slow_ms: 0.into(),
            wires: Mutex::default(),
        });
        let s = sim.clone();
        tokio::spawn(async move {
            loop {
                let Ok((io, _)) = api.accept().await else { return };
                if s.down.load(Ordering::Relaxed) {
                    continue;
                }
                let _ = io.set_nodelay(true);
                let s = s.clone();
                let wire = Arc::new(Wire { mute: Arc::default(), kinds: Mutex::default() });
                s.wires.lock().push(wire.clone());
                let io = Mutable { io, mute: wire.mute.clone() };
                tokio::spawn(async move {
                    let cut = Arc::new(tokio::sync::Notify::new());
                    let (c, all) = (cut.clone(), s.clone());
                    let service = hyper::service::service_fn(move |r: Request<Incoming>| {
                        let (s, c, w) = (s.clone(), c.clone(), wire.clone());
                        async move {
                            w.kinds.lock().insert(kind_of(r.method().as_str(), r.uri().path()));
                            s.serve(r, c).await
                        }
                    });
                    let conn = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .max_concurrent_streams(2000)
                        .serve_connection(TokioIo::new(io), service);
                    tokio::select! { _ = conn => {}, _ = cut.notified() => {}, _ = all.kick.notified() => {} }
                });
            }
        });
        let s = sim.clone();
        tokio::spawn(async move {
            loop {
                let Ok((io, _)) = rpc.accept().await else { return };
                let s = s.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |r: Request<Incoming>| {
                        let s = s.clone();
                        async move {
                            let limited = r.uri().path().contains("limited") || s.st.lock().chain_down;
                            let body = r.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
                            let ask: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                            tokio::time::sleep(Duration::from_millis(s.chain_slow_ms.load(Ordering::Relaxed))).await;
                            let out = if limited {
                                json!({"jsonrpc": "2.0", "id": ask["id"], "error": {"code": -32005, "message": "limit exceeded"}})
                            } else {
                                json!({"jsonrpc": "2.0", "id": ask["id"], "result": s.chain(&ask)})
                            }
                            .to_string();
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(out))))
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(io), service).await;
                });
            }
        });
        sim
    }

    pub fn base(&self) -> String {
        format!("h2c://{}", self.addr)
    }
    pub fn rpc_url(&self) -> String {
        format!("http://{}", self.rpc)
    }

    pub fn fault(&self, kind: &'static str, f: Fault, times: usize) {
        self.st.lock().faults.entry(kind).or_default().extend(std::iter::repeat_n((String::new(), f), times));
    }
    /// 只对某一场的下单动手脚。
    pub fn fault_on(&self, slug: &str, f: Fault, times: usize) {
        self.st.lock().faults.entry("place").or_default().extend(std::iter::repeat_n((slug.to_string(), f), times));
    }
    /// 只对撤这一场的请求出错。
    pub fn fault_removing(&self, slug: &str, f: Fault, times: usize) {
        self.st.lock().faults.entry("remove").or_default().extend(std::iter::repeat_n((slug.to_string(), f), times));
    }
    /// 断网 / 恢复。
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::Relaxed);
        if down {
            self.kick.notify_waiters();
        }
    }
    /// 撤单专用的连接（只发过撤单、按哈希查单的），新的在后。
    pub fn cancel_wires(&self) -> Vec<Arc<Wire>> {
        let only = |k: &std::collections::BTreeSet<&str>| {
            k.contains("remove") && k.iter().all(|x| matches!(*x, "remove" | "remove-hash" | "order"))
        };
        self.wires.lock().iter().filter(|w| only(&w.kinds.lock()) && !w.mute.load(Ordering::Relaxed)).cloned().collect()
    }
    pub fn clear_faults(&self) {
        self.st.lock().faults.clear();
    }

    /// 某一场现在该不该已经发布。
    fn listed(&self, start: i64) -> Option<i64> {
        let at = start - self.ahead_ms + self.lag_ms;
        (self.clock.now_ms() >= at).then_some(at)
    }

    fn market(&self, st: &mut State, slug: &str) -> Option<Market> {
        if let Some(id) = st.by_slug.get(slug) {
            return st.markets.get(id).cloned();
        }
        let (card, start) = parse_slug(slug)?;
        if (st.never_listed.0..st.never_listed.1).contains(&start) {
            return None;
        }
        let listed_ms = self.listed(start)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let m = Market {
            id,
            slug: slug.into(),
            card,
            start,
            v2: st.v2_cards.contains(&card),
            status: "REGISTERED".into(),
            trading: "MATCHING_NOT_ENABLED".into(),
            winner: None,
            listed_ms,
        };
        st.markets.insert(id, m.clone());
        st.by_slug.insert(slug.into(), id);
        Some(m)
    }

    pub fn token(id: u64, set: i64) -> String {
        format!("{}", id as u128 * 1000 + set as u128)
    }
    pub fn condition(id: u64) -> String {
        format!("0x{id:064x}")
    }

    fn market_json(m: &Market) -> Value {
        let question = preopen_question(m.card, m.start);
        let outcome = |name: &str, set: i64| {
            let mut o = json!({"name": name, "indexSet": set, "onChainId": Sim::token(m.id, set), "status": null});
            if let Some(w) = m.winner {
                o["status"] = json!(if w == set { "WON" } else { "LOST" });
            }
            o
        };
        json!({
            "id": m.id, "title": question, "question": question, "conditionId": Sim::condition(m.id), "status": m.status, "tradingStatus": m.trading,
            "isVisible": true, "isNegRisk": false, "isYieldBearing": true, "feeRateBps": 200, "decimalPrecision": 2,
            "outcomes": [outcome("Up", 1), outcome("Down", 2)],
            "resolution": m.winner.map(|w| json!({"name": if w == 1 { "Up" } else { "Down" }, "indexSet": w, "status": "WON"})),
            "categorySlug": m.slug, "createdAt": "2026-12-22T00:00:00Z",
        })
    }

    fn category_json(m: &Market) -> Value {
        json!({"slug": m.slug, "protocol": if m.v2 { "PREDICT" } else { "LEGACY" }, "markets": [Sim::market_json(m)], "publishedAt": rfc3339(m.listed_ms)})
    }

    fn order_json(&self, o: &Order) -> Value {
        let filled = if self.clock.now_ms() < o.hidden_until { o.shown } else { o.filled };
        if o.v2 {
            let price = o.maker * E18 / o.amount;
            return json!({"id": o.id, "hash": o.hash, "marketId": o.market.to_string(), "status": o.status, "statusReason": if o.reason.is_empty() { Value::Null } else { json!(o.reason) },
                          "side": "BID", "price": price.to_string(), "amount": o.amount.to_string(), "amountFilled": filled.to_string(),
                          "salt": o.salt, "expiration": o.expires, "positionId": o.token});
        }
        json!({"id": o.id, "marketId": o.market, "status": o.status, "amount": o.amount.to_string(), "amountFilled": filled.to_string(), "statusReason": o.reason,
               "order": {"hash": o.hash, "side": 0, "makerAmount": o.maker.to_string(), "takerAmount": o.amount.to_string(), "tokenId": o.token,
                         "salt": o.salt, "expiration": o.expires.to_string()}})
    }

    fn sweep_expired(&self, st: &mut State) {
        let now = self.clock.now_ms();
        for o in st.orders.values_mut() {
            if o.status == "OPEN" && now >= o.expires * 1000 {
                o.status = "EXPIRED".into();
            }
        }
    }

    // --- 限额 -------------------------------------------------------------------------------------------------

    fn admit(&self, st: &mut State, kind: &'static str, key: &str) -> (bool, Vec<(&'static str, String)>) {
        let (trade, general, second) = *self.limits.lock();
        let (name, limit) = if trading(kind) { ("trade", trade) } else { ("general", general) };
        let now = self.clock.now_us();
        let minute = now / 60_000_000;
        let reset = 60 - (now / 1_000_000) % 60;
        let mut heads = vec![];
        let mut ok = true;
        let post = matches!(kind, "place" | "remove" | "remove-hash");
        if post && second > 0 {
            let sec = now / 1_000_000;
            let s = st.second.entry(key.to_string()).or_default();
            if s.0 != sec {
                *s = (sec, 0);
            }
            s.1 += 1;
            ok &= s.1 <= second;
        }
        if limit > 0 {
            let w = st.windows.entry((key.to_string(), name)).or_insert((minute, 0));
            if w.0 != minute {
                *w = (minute, 0);
            }
            if ok {
                w.1 += 1;
            }
            ok &= w.1 <= limit;
            let left = limit.saturating_sub(w.1);
            let burst = if post && second > 0 { format!("\"rps\";q={second};w=1, ") } else { String::new() };
            heads.push(("ratelimit-policy", format!("{burst}\"rpm\";q={limit};w=60")));
            heads.push(("ratelimit", format!("\"rpm\";r={left};t={reset}")));
            heads.push(("ratelimit-limit", limit.to_string()));
            heads.push(("ratelimit-remaining", left.to_string()));
            heads.push(("ratelimit-reset", reset.to_string()));
        }
        if !ok {
            st.limited += 1;
        }
        (ok, heads)
    }

    async fn serve(self: Arc<Self>, r: Request<Incoming>, cut: Arc<tokio::sync::Notify>) -> Result<Response<Full<Bytes>>, Infallible> {
        let method = r.method().as_str().to_string();
        let path = r.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
        let kind = kind_of(&method, &path);
        let word = |k: &str| r.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let (key, bearer) = (word("x-api-key"), word("authorization"));
        let signed = !bearer.is_empty();
        let body = r.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
        let at_us = self.clock.now_us();
        let busy = self.now_serving.fetch_add(1, Ordering::Relaxed) + 1;
        self.busiest.fetch_max(busy, Ordering::Relaxed);
        let latency = self.latency_us.load(Ordering::Relaxed);
        if latency > 0 {
            tokio::time::sleep(Duration::from_micros(latency / 2)).await;
        }
        let (fault, (ok, heads)) = {
            let mut st = self.st.lock();
            let slug = match kind {
                "place" => self.slug_of(&st, &body),
                "remove" => Sim::slug_removed(&st, &body),
                _ => String::new(),
            };
            let list = st.faults.entry(kind).or_default();
            let at = list.iter().position(|(on, _)| on.is_empty() || *on == slug);
            let fault = at.and_then(|i| list.remove(i)).map(|x| x.1);
            if let Some(f) = &fault {
                st.struck.push((at_us / 1000, kind, f.clone()));
            }
            let admit = self.admit(&mut st, kind, &key);
            (fault, admit)
        };
        let mut lost = false;
        let refused = {
            let st = self.st.lock();
            let dead = st.dead_keys.contains(&key) && (signed || kind == "auth");
            let made = bearer.rsplit('.').next().and_then(|t| t.parse::<i64>().ok()).unwrap_or(i64::MAX);
            dead || signed && made < st.revoked_before
        };
        let reply = match fault {
            _ if refused => Reply(401, json!({"success": false, "code": 401, "error": "unauthorized", "message": "unauthorized"})),
            Some(Fault::Status(code, error)) => Reply(code, json!({"success": false, "code": code, "error": error, "message": error})),
            Some(Fault::Silent) => {
                self.now_serving.fetch_sub(1, Ordering::Relaxed);
                std::future::pending::<()>().await;
                unreachable!()
            }
            Some(Fault::Cut) => {
                cut.notify_one();
                std::future::pending::<()>().await;
                unreachable!()
            }
            _ if !ok => Reply(429, json!({"success": false, "code": 429, "error": "too_many_requests", "message": "Rate limit exceeded"})),
            f => {
                if let Some(Fault::Slow(ms)) = f {
                    self.clock.sleep_ms(ms).await;
                }
                lost = f == Some(Fault::Lost);
                if f == Some(Fault::Lie) {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let ids = v.pointer("/data/ids").or_else(|| v.get("ids")).cloned().unwrap_or(json!([]));
                    Reply(200, json!({"success": true, "removed": ids, "noop": []}))
                } else {
                    self.handle(kind, &path, &body, signed)
                }
            }
        };
        let ids = match kind {
            "remove" | "remove-hash" => {
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let d = v.get("data").unwrap_or(&v);
                d.get("ids").or_else(|| d.get("hashes")).and_then(Value::as_array).map_or(0, Vec::len)
            }
            _ => 0,
        };
        self.st.lock().seen.push(Seen { at_us, kind, ids, status: reply.0 });
        self.now_serving.fetch_sub(1, Ordering::Relaxed);
        if lost {
            std::future::pending::<()>().await;
        }
        if latency > 0 {
            tokio::time::sleep(Duration::from_micros(latency / 2)).await;
        }
        let mut out =
            Response::builder().status(reply.0).header("content-type", "application/json").header("date", http_date(self.clock.now_ms()));
        for (k, v) in heads {
            out = out.header(k, v);
        }
        Ok(out.body(Full::new(Bytes::from(reply.1.to_string()))).unwrap())
    }

    /// 下单正文说的是哪一场。
    /// 撤单请求里第一张认得的单是哪一场的。
    fn slug_removed(st: &State, body: &[u8]) -> String {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let v = v.get("data").unwrap_or(&v);
        let listed = |k: &str| v.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        let (ids, hashes) = (listed("ids"), listed("hashes"));
        let has = |list: &[Value], x: &str| list.iter().any(|w| w.as_str().map_or(w.to_string(), str::to_string) == x);
        let found = st.orders.values().find(|o| has(&ids, &o.id) || has(&hashes, &o.hash));
        found.and_then(|o| st.markets.get(&o.market)).map(|m| m.slug.clone()).unwrap_or_default()
    }

    fn slug_of(&self, st: &State, body: &[u8]) -> String {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let node = v.get("order").unwrap_or(&v["data"]["order"]);
        let token = node.get("tokenId").or_else(|| node.get("positionId")).and_then(Value::as_str).unwrap_or("0");
        let id = token.parse::<u128>().unwrap_or(0) as u64 / 1000;
        st.markets.get(&id).map(|m| m.slug.clone()).unwrap_or_default()
    }

    fn handle(&self, kind: &'static str, path: &str, body: &[u8], signed: bool) -> Reply {
        let ok = |data: Value| Reply(200, json!({"success": true, "data": data}));
        let no = |code: u16, error: &str| Reply(code, json!({"success": false, "code": code, "error": error, "message": error}));
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let clean = path.split('?').next().unwrap_or(path);
        let last = clean.rsplit('/').next().unwrap_or("").to_string();
        let v2 = path.starts_with("/v2/");
        if matches!(kind, "place" | "remove" | "remove-hash" | "orders" | "order" | "positions") && !signed {
            return no(401, "unauthorized");
        }
        let mut st = self.st.lock();
        match kind {
            "auth" if path.ends_with("message") => ok(json!({"message": "登录模拟交易所"})),
            "auth" => {
                use base64::Engine as _;
                let now = self.clock.now_ms();
                let exp = (now + if st.token_ms > 0 { st.token_ms } else { 86_400_000 }) / 1000;
                let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
                ok(json!({"token": format!("sim.{body}.{now}")}))
            }
            "category" => match self.market(&mut st, &last) {
                Some(m) => ok(Sim::category_json(&m)),
                None => no(404, "not_found"),
            },
            "series" => {
                if st.no_series {
                    return no(404, "not_found");
                }
                let series = clean.split('/').nth(3).unwrap_or("");
                let Some(card) = CardId::all().find(|c| c.get().series() == series) else { return no(404, "not_found") };
                let now = self.clock.now_ms();
                let mut start = card.get().first_start(now - card.get().window_ms() + 1);
                let mut rows = vec![];
                while self.listed(start).is_some() && rows.len() < 400 {
                    rows.extend(self.market(&mut st, &card.get().slug_of(start)));
                    start = card.get().next_start(start);
                }
                let from: usize = query(path, "after").and_then(|a| a.parse().ok()).unwrap_or(0);
                let mut page: Vec<Value> = rows.iter().skip(from).take(100).map(Sim::category_json).collect();
                if st.bare_series {
                    page.iter_mut()
                        .filter_map(|c| c["markets"][0].as_object_mut())
                        .for_each(|m| m.retain(|k, _| k != "status" && k != "tradingStatus"));
                }
                let more = from + page.len() < rows.len();
                Reply(
                    200,
                    json!({"success": true, "data": page, "cursor": if more { json!((from + 100).to_string()) } else { Value::Null }}),
                )
            }
            "market" => match last.parse().ok().and_then(|id: u64| st.markets.get(&id)) {
                Some(m) => ok(Sim::market_json(m)),
                None => no(404, "not_found"),
            },
            "book" => match clean.split('/').nth(3).and_then(|id| id.parse().ok()).and_then(|id| self.tale_book(&mut st, id)) {
                Some(b) => ok(b),
                None => ok(json!({"bids": [["0.49", "35"]], "asks": [["0.51", "20"]]})),
            },
            "books" => {
                let ids: Vec<u64> = query(path, "ids").unwrap_or_default().split(',').filter_map(|x| x.parse().ok()).collect();
                if ids.len() > 100 {
                    return no(400, "bad_request");
                }
                ok(Value::Array(ids.into_iter().filter_map(|id| self.tale_book(&mut st, id)).collect()))
            }
            "place" => {
                let node = if v2 { &v["order"] } else { &v["data"]["order"] };
                let text = |k: &str| node.get(k).map(|x| x.as_str().map_or(x.to_string(), str::to_string)).unwrap_or_default();
                let token = if v2 { text("positionId") } else { text("tokenId") };
                let market = token.parse::<u128>().unwrap_or(0) as u64 / 1000;
                let hash = text("hash").to_lowercase();
                let expires: i64 = text("expiration").parse().unwrap_or(0);
                if text("signature").len() < 100 || hash.len() != 66 {
                    return no(400, "create_order_invalid_signature_hex");
                }
                if let Some(o) = st.orders.get(&hash) {
                    let id = o.id.clone();
                    st.duplicates += 1;
                    return Reply(
                        400,
                        json!({"success": false, "error": "create_order_already_exists", "message": format!("order already exists: {id}")}),
                    );
                }
                if !st.markets.get(&market).is_some_and(|m| m.status == "REGISTERED" && m.v2 == v2) {
                    return no(400, "create_order_market_not_trading");
                }
                if expires * 1000 < self.clock.now_ms() + 120_000 {
                    return no(400, "create_order_invalid_expiration_timestamp");
                }
                let id = self.next.fetch_add(1, Ordering::Relaxed).to_string();
                let o = Order {
                    id: id.clone(),
                    hash: hash.clone(),
                    market,
                    token,
                    amount: text("takerAmount").parse().unwrap_or(0),
                    maker: text("makerAmount").parse().unwrap_or(0),
                    filled: 0,
                    status: "OPEN".into(),
                    reason: String::new(),
                    expires,
                    salt: text("salt"),
                    v2,
                    placed_ms: self.clock.now_ms(),
                    removed_ms: 0,
                    hidden_until: 0,
                    shown: 0,
                };
                st.by_id.insert(id.clone(), hash.clone());
                st.orders.insert(hash.clone(), o);
                Reply(201, json!({"success": true, "data": {"orderId": id, "orderHash": hash, "code": "OK"}}))
            }
            "remove" | "remove-hash" => {
                self.sweep_expired(&mut st);
                let d = if v2 { &v } else { &v["data"] };
                let list: Vec<String> = d
                    .get("ids")
                    .or_else(|| d.get("hashes"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                if list.is_empty() || list.len() > 100 {
                    return no(400, "bad_request");
                }
                if list.iter().any(|id| st.poison.contains(id)) {
                    return no(400, "remove_orders_failed");
                }
                if list.iter().any(|id| st.stranger_ids.contains(id)) {
                    return no(404, "order_not_found");
                }
                let by_hash = kind == "remove-hash";
                if by_hash && list.iter().any(|h| !st.orders.contains_key(&h.to_lowercase())) {
                    return no(401, "unauthorized");
                }
                let (mut removed, mut noop, mut pending) = (vec![], vec![], vec![]);
                for key in list {
                    let hash = if by_hash { Some(key.to_lowercase()) } else { st.by_id.get(&key).cloned() };
                    let hold = v2 && st.pending_first > 0;
                    let now = self.clock.now_ms();
                    match hash.and_then(|h| st.orders.get_mut(&h)).filter(|o| o.status == "OPEN" && o.v2 == v2) {
                        Some(_) if hold => pending.push(key),
                        Some(o) => {
                            (o.status, o.removed_ms, o.reason) = ("CANCELLED".into(), now, "USER".into());
                            removed.push(key);
                        }
                        None => noop.push(key),
                    }
                }
                if !pending.is_empty() {
                    st.pending_first -= 1;
                }
                if v2 {
                    ok(json!({"removed": removed, "noop": noop, "rejected": [], "pending": pending}))
                } else {
                    Reply(200, json!({"success": true, "removed": removed, "noop": noop}))
                }
            }
            "order" => {
                self.sweep_expired(&mut st);
                match st.orders.get(&last.to_lowercase()).filter(|o| o.v2 == v2) {
                    Some(o) => ok(self.order_json(o)),
                    None => no(404, "not_found"),
                }
            }
            "orders" => {
                self.sweep_expired(&mut st);
                let size: usize = query(path, "first").and_then(|x| x.parse().ok()).unwrap_or(50);
                let after: u64 = query(path, "after").and_then(|x| x.parse().ok()).unwrap_or(u64::MAX);
                let mut rows: Vec<&Order> =
                    st.orders.values().filter(|o| o.status == "OPEN" && o.v2 == v2 && o.id.parse::<u64>().unwrap_or(0) < after).collect();
                rows.sort_by_key(|o| std::cmp::Reverse(o.id.parse::<u64>().unwrap_or(0)));
                let more = rows.len() > size;
                rows.truncate(size);
                let cursor = rows.last().filter(|_| more).map(|o| o.id.clone());
                let data: Vec<Value> = rows.into_iter().map(|o| self.order_json(o)).collect();
                Reply(200, json!({"success": true, "data": data, "cursor": cursor}))
            }
            "authorize" => ok(json!({"validFrom": "1", "refBlock": "2", "nonce": "3", "signature": format!("0x{}", "ab".repeat(65))})),
            "positions" => Reply(200, json!({"success": true, "data": st.positions, "cursor": null})),
            "matches" => {
                let int = |k: &str| query(path, k).and_then(|x| x.parse::<i64>().ok());
                let id = int("marketId").unwrap_or(0) as u64;
                let Some(m) = st.markets.get(&id).cloned().filter(|m| m.v2 == v2 && query(path, "signerAddress").is_none()) else {
                    return Reply(200, json!({"success": true, "data": [], "cursor": null}));
                };
                let late = st.slow_index.get(&m.slug).copied().unwrap_or(0);
                let now = self.clock.now_ms() - late;
                let (after, before) = (int("executedAfter").unwrap_or(0), int("executedBefore").unwrap_or(i64::MAX));
                let _ = self.tale_book(&mut st, id);
                let rows = st.tales.get(&id).map_or(vec![], |t| t.matches(id, v2, now, after, before));
                let (size, from) = (int("first").unwrap_or(50) as usize, int("after").unwrap_or(0) as usize);
                let page: Vec<Value> = rows.iter().skip(from).take(size).cloned().collect();
                let more = from + page.len() < rows.len();
                Reply(
                    200,
                    json!({"success": true, "data": page, "cursor": if more { json!((from + size).to_string()) } else { Value::Null }}),
                )
            }
            _ => no(404, "not_found"),
        }
    }

    // --- 链 ---------------------------------------------------------------------------------------------------

    fn chain(&self, ask: &Value) -> Value {
        let mut st = self.st.lock();
        let word = |n: u128| json!(format!("0x{n:064x}"));
        match ask["method"].as_str().unwrap_or("") {
            "eth_getBalance" => json!(format!("0x{:x}", st.bnb)),
            "eth_gasPrice" => json!("0x3b9aca00"),
            "eth_getTransactionCount" => json!(format!("0x{:x}", st.sent_tx.len())),
            "eth_estimateGas" => json!("0x30d40"),
            "eth_call" => {
                let data = ask["params"][0]["data"].as_str().unwrap_or("");
                match data.get(..10).unwrap_or("") {
                    "0x70a08231" => word(st.balance),
                    "0xdd62ed3e" => word(st.allowance),
                    _ => word(0),
                }
            }
            "eth_sendRawTransaction" => {
                let raw = hex::decode(ask["params"][0].as_str().unwrap_or("").trim_start_matches("0x")).unwrap_or_default();
                let hash = format!("0x{}", hex::encode(alloy_primitives::keccak256(&raw)));
                st.sent_tx.push(hash.clone());
                st.raw_tx.push(raw);
                json!(hash)
            }
            "eth_getTransactionReceipt" => {
                let hash = ask["params"][0].as_str().unwrap_or("").to_string();
                if st.mine && st.sent_tx.contains(&hash) {
                    json!({"transactionHash": hash, "blockNumber": "0x10", "status": "0x1", "gasUsed": "0x1d4c0", "effectiveGasPrice": "0x3b9aca00", "logs": []})
                } else {
                    Value::Null
                }
            }
            "eth_getTransactionByHash" => {
                let hash = ask["params"][0].as_str().unwrap_or("").to_string();
                if st.sent_tx.contains(&hash) {
                    json!({"hash": hash})
                } else {
                    Value::Null
                }
            }
            _ => Value::Null,
        }
    }

    // --- 别人的交易 -------------------------------------------------------------------------------------------

    fn tale_book(&self, st: &mut State, id: u64) -> Option<Value> {
        let (seed, now) = (st.floor_seed, self.clock.now_ms());
        let m = st.markets.get(&id).filter(|_| seed != 0)?;
        let (listed, start) = (m.listed_ms, m.start);
        Some(st.tales.entry(id).or_insert_with(|| super::floor::Tale::new(seed, id, listed, start)).book(id, now))
    }
    pub fn floor_book(&self, id: u64) -> Option<Value> {
        self.tale_book(&mut self.st.lock(), id)
    }

    // --- 测试里直接摆弄 ---------------------------------------------------------------------------------------

    /// 撮合开启、市场状态变化。
    pub fn set_market(&self, slug: &str, status: &str, trading: &str) {
        let mut st = self.st.lock();
        let id = st.by_slug[slug];
        let m = st.markets.get_mut(&id).unwrap();
        (m.status, m.trading) = (status.into(), trading.into());
    }

    pub fn resolve(&self, slug: &str, winner: i64) {
        let mut st = self.st.lock();
        let id = st.by_slug[slug];
        let m = st.markets.get_mut(&id).unwrap();
        (m.status, m.trading, m.winner) = ("RESOLVED".into(), "CLOSED".into(), Some(winner));
    }

    /// 某一场某一边（1 涨 2 跌）的挂单成交这么多份（按每张）。
    pub fn fill(&self, slug: &str, set: i64, shares: u64) -> usize {
        let mut st = self.st.lock();
        let token = Sim::token(st.by_slug[slug], set);
        let mut n = 0;
        for o in st.orders.values_mut().filter(|o| o.token == token && o.status == "OPEN") {
            o.filled = (o.filled + shares as u128 * E18).min(o.amount);
            if o.filled == o.amount {
                o.status = "FILLED".into();
            }
            n += 1;
        }
        n
    }

    pub fn open(&self) -> Vec<Order> {
        let mut st = self.st.lock();
        self.sweep_expired(&mut st);
        st.orders.values().filter(|o| o.status == "OPEN").cloned().collect()
    }
    /// 只看某一场。
    pub fn open_on(&self, slug: &str) -> Vec<Order> {
        let id = self.st.lock().by_slug.get(slug).copied().unwrap_or(0);
        self.open().into_iter().filter(|o| o.market == id).collect()
    }
    pub fn orders_on(&self, slug: &str) -> Vec<Order> {
        let st = self.st.lock();
        let id = st.by_slug.get(slug).copied().unwrap_or(0);
        st.orders.values().filter(|o| o.market == id).cloned().collect()
    }
    pub fn orders(&self) -> Vec<Order> {
        self.st.lock().orders.values().cloned().collect()
    }
    pub fn seen(&self, kind: &str) -> Vec<Seen> {
        self.st.lock().seen.iter().filter(|s| s.kind == kind).cloned().collect()
    }
    pub fn forget_seen(&self) {
        self.st.lock().seen.clear();
    }
}

fn http_date(ms: i64) -> String {
    use preopen::util::time::Wall;
    let w = Wall::at(ms, 0);
    let (y, m, d) = w.date.parts();
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let s = ms.div_euclid(1000).rem_euclid(60);
    format!("Mon, {d:02} {} {y} {:02}:{:02}:{s:02} GMT", months[m as usize - 1], w.hour, w.minute)
}

pub fn rfc3339(ms: i64) -> String {
    use preopen::util::time::Wall;
    let w = Wall::at(ms, 0);
    let (y, m, d) = w.date.parts();
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", w.hour, w.minute, ms.div_euclid(1000).rem_euclid(60))
}

/// 这一场在正式网上的标题写法。
fn preopen_question(card: CardId, start: i64) -> String {
    use preopen::market::cards::CardKind;
    use preopen::util::time::et_clock;
    const MONTHS: [&str; 12] =
        ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let clock = |ms: i64| {
        let w = et_clock(ms);
        let h = if w.hour.is_multiple_of(12) { 12 } else { w.hour % 12 };
        (h, w.minute, if w.hour < 12 { "AM" } else { "PM" })
    };
    let c = card.get();
    let (_, m, d) = et_clock(start).date.parts();
    match c.kind {
        CardKind::Window => {
            let ((h1, m1, p1), (h2, m2, p2)) = (clock(start), clock(c.end_of(start)));
            format!("{} Up or Down - {} {d}, {h1}:{m1:02}{p1}-{h2}:{m2:02}{p2} ET", c.coin, MONTHS[m as usize - 1])
        }
        CardKind::Hourly => {
            let (h, _, p) = clock(start);
            format!("{} Up or Down - {} {d}, {h}{p} ET", c.coin, MONTHS[m as usize - 1])
        }
        CardKind::Daily => {
            let (_, m, d) = c.day_of(start).parts();
            format!("{} Up or Down on {} {d}?", c.coin, MONTHS[m as usize - 1])
        }
    }
}
