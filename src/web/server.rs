//! 控制台的 HTTP 服务。默认只监听本机；所有接口都要登录，改动还要管理员和防跨站校验。

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::IntoFuture;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{watch, Semaphore};

use super::auth::{verify_password, Role, Session, Sessions, FREE_TRIES};
use super::system::Probe;
use super::view;
use crate::config::{keys, WebAuth};
use crate::control::{Changes, Control, Pick};
use crate::engine::Engine;
use crate::notify::LogRing;
use crate::review::{self, Filter, Week};
use crate::util::time::beijing;

const COOKIE: &str = "preopen_sid";
/// 登录过的设备的编号，只在登录时带上。
const DEVICE: &str = "preopen_device";
pub const SESSIONS: &str = "web_sessions";
/// 登录最多排队这么久。
const LOGIN_WAIT: Duration = Duration::from_secs(3);
/// 状态推送的间隔。
const PUSH: Duration = Duration::from_millis(1_000);
/// 传上来的对比文件最大多少字节。
const UPLOAD_MAX: usize = 256 << 20;

pub struct Web {
    pub control: Arc<Control>,
    pub logs: Arc<LogRing>,
    auth: WebAuth,
    sessions: Sessions,
    pub probe: Probe,
    push: watch::Sender<Arc<str>>,
    /// 模拟账本的下载和上传，同时只做一件。
    files: Arc<Semaphore>,
}

type Shared = Arc<Web>;

fn say(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({"error": text.into()}))).into_response()
}

impl Web {
    pub fn new(control: Arc<Control>, logs: Arc<LogRing>, saved: Option<&Value>) -> Shared {
        let live = control.eng.live();
        let web = Web {
            auth: live.config.web.clone(),
            sessions: Sessions::default(),
            probe: Probe::default(),
            push: watch::Sender::new("{}".into()),
            files: Arc::new(Semaphore::new(1)),
            control,
            logs,
        };
        web.sessions.load(saved, web.control.eng.now(), &web.auth.user, &web.auth.password_hash, &web.auth.viewer_hash);
        web.probe.sample(web.data_dir().as_path());
        Arc::new(web)
    }

    fn eng(&self) -> &Arc<Engine> {
        &self.control.eng
    }

    fn data_dir(&self) -> std::path::PathBuf {
        self.eng().store.path().parent().map(|p| p.to_path_buf()).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| ".".into())
    }

    fn save_sessions(&self) {
        self.eng().store.set(SESSIONS, Some(&self.sessions.to_json()));
    }

    /// 只认写在配置里的主机名和本机地址，防止别的网站把域名解析到本机来冒用。
    fn host_ok(&self, headers: &HeaderMap) -> bool {
        let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else { return false };
        let name = if host.starts_with('[') {
            host.split(']').next().unwrap_or("").trim_start_matches('[')
        } else {
            host.split(':').next().unwrap_or("")
        };
        matches!(name, "localhost" | "127.0.0.1" | "::1")
            || self.auth.hosts.iter().any(|h| h.eq_ignore_ascii_case(name) || h.eq_ignore_ascii_case(host))
    }

    /// 后台：量系统状况、把最新状态推给打开着的页面。
    pub async fn pump(self: Arc<Self>) {
        let mut n = 0u32;
        while !self.eng().stopping() {
            if n.is_multiple_of(2) {
                self.probe.sample(self.data_dir().as_path());
            }
            n = n.wrapping_add(1);
            if self.push.receiver_count() > 0 {
                let text: Arc<str> = view::overview(self.eng(), &self.probe.read()).to_string().into();
                self.push.send_replace(text);
            }
            tokio::time::sleep(PUSH).await;
        }
    }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

/// 每个请求都过：主机名、安全响应头。
async fn guard(State(web): State<Shared>, req: Request, next: Next) -> Response {
    if !web.host_ok(req.headers()) {
        return say(StatusCode::MISDIRECTED_REQUEST, "这个地址不在允许的主机名里（WEB_ALLOWED_HOSTS）");
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    for (k, v) in [
        ("content-security-policy", "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    h.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    res
}

/// 登录后才能用的接口；改动类的还要管理员、同源和校验码。
async fn signed_in(State(web): State<Shared>, mut req: Request, next: Next) -> Response {
    let now = web.eng().now();
    let Some(session) = cookie(req.headers(), COOKIE).and_then(|t| web.sessions.find(&t, now)) else {
        return say(StatusCode::UNAUTHORIZED, "请先登录");
    };
    if req.method() != Method::GET {
        let text = |k: &str| req.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        // 退出登录谁都可以
        if session.role != Role::Admin && req.uri().path() != "/api/logout" {
            return say(StatusCode::FORBIDDEN, "只读账号不能操作");
        }
        if text("x-csrf") != session.csrf {
            return say(StatusCode::FORBIDDEN, "页面已过期，刷新后再试");
        }
        let origin = text("origin");
        if !origin.is_empty() && origin.split("://").nth(1) != Some(text("host").as_str()) {
            return say(StatusCode::FORBIDDEN, "来源不对");
        }
    }
    req.extensions_mut().insert(session);
    next.run(req).await
}

/// 请求从哪里来。直接连上的看对端地址；从本机的隧道或反向代理来的，看它转告的最后一个地址
/// （前面的可能是对方自己写上去的）。
fn address(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let told = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .next_back()
        .and_then(|v| v.rsplit(',').next()?.trim().parse().ok());
    told.filter(|_| peer.ip().to_canonical().is_loopback()).unwrap_or(peer.ip())
}

async fn login(
    State(web): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(v): Json<Value>,
) -> Response {
    let now = web.eng().now();
    if web.auth.password_hash.is_empty() {
        return say(
            StatusCode::SERVICE_UNAVAILABLE,
            "还没有设置口令：在服务器上运行 predict-preopen hash-password，把结果写进 WEB_PASSWORD_HASH",
        );
    }
    let at = address(peer, &headers);
    let from = web.sessions.source(cookie(&headers, DEVICE).as_deref(), at, now);
    let fails = match web.sessions.begin(&from, now) {
        Ok(n) => n,
        Err(wait) => return say(StatusCode::TOO_MANY_REQUESTS, format!("连续输错太多次，{} 秒后再试", wait / 1000 + 1)),
    };
    if fails >= FREE_TRIES {
        web.eng().notes.tell("web:guess", format!("⚠️ 有人连续输错控制台口令（来自 {at}，第 {fails} 次），这个来源要等一会儿才能再试。不是你的话，检查一下控制台是不是暴露在公网上"));
    }
    // 同时只算一个哈希，排不上的直接请他稍后再来：不能让一堆登录请求吃光内存
    let line = if from.known { &web.sessions.known } else { &web.sessions.strangers };
    let Ok(Ok(turn)) = tokio::time::timeout(LOGIN_WAIT, line.clone().acquire_owned()).await else {
        return say(StatusCode::SERVICE_UNAVAILABLE, "登录的人太多，稍后再试");
    };
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let (user, password) = (text("user"), text("password"));
    let (admin, viewer) = (web.auth.password_hash.clone(), web.auth.viewer_hash.clone());
    let right_user = user == web.auth.user;
    // 算哈希要一两百毫秒，放到专门的线程；用户名不对也照算，时间上看不出差别
    let role = tokio::task::spawn_blocking(move || {
        let _turn = turn; // 浏览器中途断开也要算完才放下一个进来
        if verify_password(&password, &admin) {
            Some(Role::Admin)
        } else if !viewer.is_empty() && verify_password(&password, &viewer) {
            Some(Role::Viewer)
        } else {
            None
        }
    })
    .await
    .unwrap_or(None)
    .filter(|_| right_user);
    let Some(role) = role else {
        tracing::warn!("控制台登录失败（来自 {at}，第 {fails} 次）");
        return say(StatusCode::UNAUTHORIZED, "用户名或口令不对");
    };
    web.sessions.passed(&from, role);
    let hash = if role == Role::Admin { &web.auth.password_hash } else { &web.auth.viewer_hash };
    let (token, s) = web.sessions.open(&user, role, hash, now, web.auth.session_hours);
    let device = (role == Role::Admin && !from.known).then(|| web.sessions.remember(now));
    web.save_sessions();
    tracing::info!("控制台登录：{user}{}（来自 {at}）", if role == Role::Viewer { "（只读）" } else { "" });
    if device.is_some() {
        web.eng().notes.tell_every(
            &format!("web:login:{}", s.id),
            0,
            format!("🔐 控制台有一台新设备登录（{user}，来自 {at}）。不是你的话：马上换口令，并在控制台点“全部退出”"),
        );
    }
    let secure = if headers.get("x-forwarded-proto").is_some_and(|p| p == "https") { "; Secure" } else { "" };
    let mut res = Json(me_json(&s)).into_response();
    let mut set = |text: String| HeaderValue::from_str(&text).map(|v| res.headers_mut().append(header::SET_COOKIE, v));
    let _ = set(format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}", web.auth.session_hours * 3600));
    if let Some(d) = device {
        let _ = set(format!("{DEVICE}={d}; Path=/api/login; HttpOnly; SameSite=Strict; Max-Age={}{secure}", 180 * 86_400));
    }
    res
}

fn me_json(s: &Session) -> Value {
    json!({"user": s.user, "admin": s.role == Role::Admin, "csrf": s.csrf, "until": s.until, "version": view::VERSION})
}

async fn logout(State(web): State<Shared>, Extension(s): Extension<Session>, Json(v): Json<Value>) -> Response {
    if v.get("all").and_then(Value::as_bool) == Some(true) {
        if s.role != Role::Admin {
            return say(StatusCode::FORBIDDEN, "只读账号不能让别人退出");
        }
        web.sessions.close_all();
        tracing::info!("控制台：{} 让全部设备退出登录", s.user);
    } else {
        web.sessions.close(&s.id);
    }
    web.save_sessions();
    let mut res = Json(json!({"ok": true})).into_response();
    let gone = format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    res.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&gone).expect("固定文本"));
    res
}

type Params = Query<HashMap<String, String>>;

fn param<'a>(q: &'a Params, k: &str) -> &'a str {
    q.get(k).map_or("", String::as_str)
}

async fn events(State(web): State<Shared>, Extension(s): Extension<Session>) -> impl IntoResponse {
    let mut rx = web.push.subscribe();
    let first: Arc<str> = view::overview(web.eng(), &web.probe.read()).to_string().into();
    let stream = futures_util::stream::unfold((Some(first), rx.clone(), web, s.id), move |(first, mut r, web, id)| async move {
        let text = match first {
            Some(t) => t,
            None => {
                r.changed().await.ok()?;
                r.borrow_and_update().clone()
            }
        };
        // 开着的推送也要认登录：退出、过期之后马上断开
        if !web.sessions.alive(&id, web.eng().now()) {
            return None;
        }
        Some((Ok::<_, Infallible>(Event::default().data(&*text)), (None, r, web, id)))
    });
    rx.mark_unchanged();
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn review_page(State(web): State<Shared>, q: Params) -> Response {
    let eng = web.eng().clone();
    let archived = eng.archived.get(&eng.store).await;
    let cards = param(&q, "cards");
    let f = Filter {
        first: param(&q, "from").into(),
        last: param(&q, "to").into(),
        cards: (!cards.is_empty()).then(|| cards.split(',').filter_map(crate::market::CardId::of_key).collect()),
        week: match param(&q, "week") {
            "weekend" => Week::Weekend,
            "weekday" => Week::Weekday,
            _ => Week::All,
        },
    };
    let rows = match review::rows_between(&eng, &f.first, &f.last).await {
        Ok(r) => r,
        Err(e) => return say(StatusCode::INTERNAL_SERVER_ERROR, format!("历史记录没读出来：{e}")),
    };
    // 几万条记录要算一会儿，不占服务线程
    match tokio::task::spawn_blocking(move || serde_json::to_value(review::build(&rows, &archived, &f))).await {
        Ok(Ok(v)) => Json(v).into_response(),
        _ => say(StatusCode::INTERNAL_SERVER_ERROR, "复盘没算出来"),
    }
}

/// 三组模拟的总览；`run` 不写 = 最新的一轮。
async fn lab_page(State(web): State<Shared>, q: Params) -> Response {
    let (eng, run) = (web.eng().clone(), param(&q, "run").parse().unwrap_or(0));
    match tokio::task::spawn_blocking(move || crate::lab::view::page(&eng, run)).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => say(StatusCode::INTERNAL_SERVER_ERROR, "模拟的成绩没算出来"),
    }
}

/// 三组模拟的逐场明细。
async fn lab_rounds(State(web): State<Shared>, q: Params) -> Response {
    use crate::lab::world::{Group, Scene};
    let (Some(g), Some(s)) = (Group::parse(param(&q, "grp")), Scene::parse(param(&q, "scene"))) else {
        return say(StatusCode::BAD_REQUEST, "要写明是哪一组、哪种情景");
    };
    let path = web.eng().live().config.lab.db.clone();
    let (run, page, all) = (param(&q, "run").parse().unwrap_or(0), param(&q, "page").parse().unwrap_or(0), param(&q, "all") == "1");
    if !path.exists() {
        return Json(json!({"run": 0, "total": 0, "size": 1, "page": 0, "rows": []})).into_response();
    }
    match tokio::task::spawn_blocking(move || crate::lab::view::rounds(&path, run, g, s, all, page)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => say(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(_) => say(StatusCode::INTERNAL_SERVER_ERROR, "明细没读出来"),
    }
}

/// 放在模拟账本旁边的临时文件，用完就删。
struct Temp(std::path::PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 下载模拟账本。`what=all`：连原始数据的完整副本；否则是两地对比用的小文件。
async fn lab_file(State(web): State<Shared>, Extension(s): Extension<Session>, q: Params) -> Response {
    if s.role != Role::Admin {
        return say(StatusCode::FORBIDDEN, "只读账号不能下载");
    }
    let Ok(turn) = web.files.clone().try_acquire_owned() else {
        return say(StatusCode::TOO_MANY_REQUESTS, "正在准备另一份文件，稍后再试");
    };
    let (set, all) = (web.eng().live().config.lab.clone(), param(&q, "what") == "all");
    let day = beijing(web.eng().now()).date;
    let name = format!(
        "lab-{}{}{day}.sqlite3",
        if all { "all-" } else { "" },
        if set.node.is_empty() { String::new() } else { format!("{}-", set.node) }
    );
    // 名额跟着干活的线程走：页面关了，这份没做完也不放下一个进来
    let ready = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let db = set.db;
        if !db.exists() {
            return Err("还没有模拟账本：先开始模拟".into());
        }
        let temp = Temp(db.with_extension("download.tmp"));
        crate::lab::view::copy(&db, &temp.0, all)?;
        let read = || std::fs::File::open(&temp.0).and_then(|f| Ok((f.metadata()?.len(), f)));
        // 打开以后就从目录里删掉：传到一半断了也不会留下垃圾
        read().map(|(n, f)| (f, n, turn)).map_err(|e| format!("副本读不了：{e}"))
    });
    let (file, size, turn) = match ready.await {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return say(StatusCode::CONFLICT, e),
        Err(_) => return say(StatusCode::INTERNAL_SERVER_ERROR, "副本没做出来"),
    };
    let parts = futures_util::stream::try_unfold((tokio::fs::File::from_std(file), turn), |(mut f, turn)| async move {
        let mut part = bytes::BytesMut::with_capacity(256 << 10);
        let n = f.read_buf(&mut part).await?;
        Ok::<_, std::io::Error>((n > 0).then(|| (part.freeze(), (f, turn))))
    });
    let mut res = Response::new(Body::from_stream(parts));
    let kind = format!("attachment; filename=\"lab.sqlite3\"; filename*=UTF-8''{}", crate::network::api::segment(&name));
    let head = res.headers_mut();
    head.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/vnd.sqlite3"));
    head.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    head.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&kind).unwrap_or(HeaderValue::from_static("attachment")));
    res
}

/// 传上另一台机器的对比文件，和本机的比同一条消息谁先收到。
async fn lab_compare(State(web): State<Shared>, req: Request) -> Response {
    let Ok(turn) = web.files.clone().try_acquire_owned() else {
        return say(StatusCode::TOO_MANY_REQUESTS, "正在处理另一份文件，稍后再试");
    };
    let db = web.eng().live().config.lab.db.clone();
    if !db.exists() {
        return say(StatusCode::CONFLICT, "这台还没有模拟账本：先开始模拟");
    }
    if let Err(e) = super::system::room_for(&db, UPLOAD_MAX as u64) {
        return say(StatusCode::INSUFFICIENT_STORAGE, e);
    }
    let temp = Temp(db.with_extension("upload.tmp"));
    let mut parts = req.into_body().into_data_stream();
    let got = async {
        let mut f = tokio::fs::File::create(&temp.0).await.map_err(|e| format!("存不下来：{e}"))?;
        let mut n = 0;
        while let Some(part) = parts.next().await {
            let part = part.map_err(|_| "没传完就断了".to_string())?;
            n += part.len();
            if n > UPLOAD_MAX {
                return Err(format!("文件太大（最多 {} MB）：要传的是“下载对比文件”得到的那个", UPLOAD_MAX >> 20));
            }
            f.write_all(&part).await.map_err(|e| format!("存不下来：{e}"))?;
        }
        f.flush().await.map_err(|e| format!("存不下来：{e}"))
    };
    if let Err(e) = got.await {
        return say(StatusCode::BAD_REQUEST, e);
    }
    let work = move || {
        let _turn = turn; // 页面关了也要比完才放下一个进来
        crate::lab::view::compare(&db, &temp.0)
    };
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => say(StatusCode::BAD_REQUEST, e),
        Err(_) => say(StatusCode::INTERNAL_SERVER_ERROR, "没比出来"),
    }
}

async fn settings(State(web): State<Shared>) -> Json<Value> {
    let live = web.eng().live();
    Json(json!({
        "settings": keys::describe(&live.config, &web.control.saved()), "safe": live.config.safe, "trouble": live.trouble, "dry": live.config.dry_run,
        "acts": web.control.acts().into_iter().take(60).collect::<Vec<_>>(),
    }))
}

fn changes(v: &Value) -> Result<Changes, String> {
    let m = v.get("changes").and_then(Value::as_object).ok_or("没有要改的内容")?;
    m.iter()
        .map(|(k, v)| match v {
            Value::Null => Ok((k.clone(), None)),
            Value::String(s) => Ok((k.clone(), Some(s.clone()))),
            Value::Number(n) => Ok((k.clone(), Some(n.to_string()))),
            _ => Err(format!("{k} 的值格式不对")),
        })
        .collect()
}

async fn preview(State(web): State<Shared>, Json(v): Json<Value>) -> Response {
    match changes(&v).and_then(|c| web.control.preview(&c)) {
        Ok(p) => Json(p).into_response(),
        Err(e) => say(StatusCode::BAD_REQUEST, e),
    }
}

async fn apply(State(web): State<Shared>, Extension(s): Extension<Session>, Json(v): Json<Value>) -> Response {
    let list = match changes(&v) {
        Ok(c) => c,
        Err(e) => return say(StatusCode::BAD_REQUEST, e),
    };
    if v.get("confirm").and_then(Value::as_bool) != Some(true) {
        return say(StatusCode::CONFLICT, "改设置要先看清影响再确认");
    }
    match web.control.apply(&list, &format!("控制台 {}", s.user)).await {
        Ok(p) => Json(p).into_response(),
        Err(e) => say(StatusCode::BAD_REQUEST, e),
    }
}

/// 人工操作。要紧的必须带 `confirm: true`。
async fn act(
    State(web): State<Shared>,
    Extension(s): Extension<Session>,
    axum::extract::Path(what): axum::extract::Path<String>,
    Json(v): Json<Value>,
) -> Response {
    let who = format!("控制台 {}", s.user);
    let c = &web.control;
    let sure = v.get("confirm").and_then(Value::as_bool) == Some(true);
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    if matches!(what.as_str(), "pause" | "emergency" | "cancel" | "redeem" | "foreign") && !sure {
        return say(StatusCode::CONFLICT, "这个操作要先确认");
    }
    let done: Result<String, String> = match what.as_str() {
        "pause" => Ok(c.pause(&who).await),
        "emergency" => Ok(c.emergency(&who).await),
        "resume" => c.resume(&who, sure),
        "cancel" => {
            let pick = match (text("card"), text("window"), text("slug")) {
                (k, _, _) if !k.is_empty() => Pick::Card(k),
                (_, w, _) if !w.is_empty() => Pick::Window(w),
                (_, _, p) if !p.is_empty() => Pick::Record(p),
                _ => Pick::All,
            };
            Ok(c.cancel(&who, pick).await)
        }
        "redeem" => {
            c.redeem(&who).await.map(|r| if r.lines.is_empty() { format!("没有可领取的。{}", r.note) } else { r.lines.join("\n") })
        }
        "foreign" => match text("how").as_str() {
            "remove" => c.settle_foreign(&who, true).await,
            "ignore" => c.settle_foreign(&who, false).await,
            _ => return say(StatusCode::BAD_REQUEST, "要写明怎么处理：remove 撤掉、ignore 不管"),
        },
        "backup" => {
            let dir = web.eng().live().config.backup_dir.clone();
            crate::app::backup_now(web.eng(), &dir, "manual").await.map(|p| format!("已备份到 {}", p.display()))
        }
        _ => return say(StatusCode::NOT_FOUND, "没有这个操作"),
    };
    match done {
        Ok(t) => Json(json!({"ok": true, "text": t})).into_response(),
        Err(e) => say(StatusCode::CONFLICT, e),
    }
}

/// 给监控脚本的健康检查：不用登录，只回一个词。
async fn healthz(State(web): State<Shared>) -> Response {
    let e = web.eng();
    let bad = e.store.is_failing() || e.stopping() || !e.closed.is_empty();
    (if bad { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK }, if bad { "bad" } else { "ok" }).into_response()
}

fn asset(kind: &'static str, body: &'static str) -> Response {
    let mut res = Response::new(Body::from(body));
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    res
}

pub fn router(web: Shared) -> Router {
    let inside = Router::new()
        .route("/api/me", get(|Extension(s): Extension<Session>| async move { Json(me_json(&s)) }))
        .route("/api/overview", get(|State(w): State<Shared>| async move { Json(view::overview(w.eng(), &w.probe.read())) }))
        .route("/api/events", get(events))
        .route("/api/markets", get(|State(w): State<Shared>| async move { Json(view::markets(w.eng())) }))
        .route("/api/unplaced", get(|State(w): State<Shared>| async move { Json(view::unplaced(w.eng())) }))
        .route(
            "/api/orders",
            get(|State(w): State<Shared>, q: Params| async move {
                Json(view::orders(w.eng(), param(&q, "view"), param(&q, "card"), param(&q, "find"), param(&q, "page").parse().unwrap_or(0)))
            }),
        )
        .route("/api/review", get(review_page))
        .route("/api/lab", get(lab_page))
        .route("/api/lab/rounds", get(lab_rounds))
        .route("/api/lab/file", get(lab_file))
        .route("/api/lab/compare", post(lab_compare))
        .route("/api/risk", get(|State(w): State<Shared>| async move { Json(view::risk(w.eng())) }))
        .route("/api/limits", get(|State(w): State<Shared>| async move { Json(view::limits(w.eng())) }))
        .route("/api/latency", get(|State(w): State<Shared>| async move { Json(view::latency(w.eng())) }))
        .route("/api/health", get(|State(w): State<Shared>| async move { Json(view::health(w.eng(), &w.probe.read())) }))
        .route(
            "/api/logs",
            get(|State(w): State<Shared>, q: Params| async move {
                let rows = w.logs.read(param(&q, "after").parse().unwrap_or(0), param(&q, "level"), param(&q, "find"), 400);
                Json(json!({"rows": rows, "notes": w.eng().notes.recent(100), "today": beijing(w.eng().now()).date.to_string()}))
            }),
        )
        .route("/api/settings", get(settings))
        .route("/api/settings/preview", post(preview))
        .route("/api/settings/apply", post(apply))
        .route("/api/act/{what}", post(act))
        .route("/api/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(web.clone(), signed_in));
    Router::new()
        .route("/", get(|| async { asset("text/html; charset=utf-8", include_str!("assets/index.html")) }))
        .route("/app.js", get(|| async { asset("text/javascript; charset=utf-8", include_str!("assets/app.js")) }))
        .route("/app.css", get(|| async { asset("text/css; charset=utf-8", include_str!("assets/app.css")) }))
        .route("/icon.svg", get(|| async { asset("image/svg+xml", include_str!("assets/icon.svg")) }))
        .route("/healthz", get(healthz))
        .route("/api/login", post(login))
        .merge(inside)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(web.clone(), guard))
        .with_state(web)
}

/// 监听并服务到程序停止。返回实际监听的地址。
pub async fn serve(web: Shared, bind: SocketAddr) -> Result<SocketAddr, String> {
    let listener = tokio::net::TcpListener::bind(bind).await.map_err(|e| format!("控制台监听 {bind} 没成：{e}"))?;
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    let eng = web.eng().clone();
    let on = tokio::runtime::Handle::current();
    let pump = web.clone();
    eng.supervise(&on, "控制台推送", move |_| pump.clone().pump());
    let app = router(web).into_make_service_with_connect_info::<SocketAddr>();
    let (me, last) = (eng.clone(), eng.clone());
    eng.spawn(&on, "控制台", async move {
        let done = axum::serve(listener, app).with_graceful_shutdown(async move { me.stopped().await }).into_future();
        // 打开着的推送连接不会自己结束：停止时最多等一会儿
        let stop = async {
            last.stopped().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        tokio::select! { _ = done => {}, _ = stop => {} }
    });
    Ok(at)
}
