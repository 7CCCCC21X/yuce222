//! 控制台接口：登录、权限、防跨站、不泄密、会话。用最原始的 HTTP 请求，不经过浏览器。
mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use common::rig::{env, Opts, Rig, KEY, NOON};
use preopen::notify::LogRing;
use preopen::web::auth::hash_password;
use preopen::web::server::{serve, Web};
use serde_json::{json, Value};

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("不是 JSON：{} {}", self.status, self.body))
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()))
    }
}

fn call(at: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut s = TcpStream::connect(at).unwrap();
    let mut text = format!("{method} {path} HTTP/1.1\r\nconnection: close\r\ncontent-length: {}\r\n", body.len());
    if !headers.iter().any(|h| h.0 == "host") {
        text += &format!("host: {at}\r\n");
    }
    if !body.is_empty() {
        text += "content-type: application/json\r\n";
    }
    for (k, v) in headers {
        text += &format!("{k}: {v}\r\n");
    }
    s.write_all(format!("{text}\r\n{body}").as_bytes()).unwrap();
    let mut out = vec![];
    let _ = s.read_to_end(&mut out);
    let out = String::from_utf8_lossy(&out).to_string();
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    let status = head.split(' ').nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    // 分块编码的应答去掉长度行
    let body = if head.to_lowercase().contains("transfer-encoding: chunked") {
        let (mut rest, mut whole) = (body, String::new());
        while let Some((n, more)) = rest.split_once("\r\n") {
            let n = usize::from_str_radix(n.trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            whole += more.get(..n).unwrap_or(more);
            rest = more.get(n + 2..).unwrap_or("");
        }
        whole
    } else {
        body.to_string()
    };
    Answer { status, head: head.to_string(), body }
}

struct Console {
    r: Rig,
    at: SocketAddr,
}

fn console(extra: &[(&'static str, &str)]) -> Console {
    let mut e = env(&[("WEB_ALLOWED_HOSTS", "bot.example.com"), ("PREDICT_API_KEY", "sim-secret-key-123456")]);
    e.push(("WEB_PASSWORD_HASH", hash_password("admin-password-1").unwrap()));
    e.push(("WEB_VIEWER_PASSWORD_HASH", hash_password("viewer-password-1").unwrap()));
    e.extend(env(extra));
    let r = Rig::new(Opts { at: NOON + 10_000, speed: 5.0, lag_ms: 3_000, ahead_min: 30, env: e });
    let at = open(&r, None);
    Console { r, at }
}

fn open(r: &Rig, saved: Option<&Value>) -> SocketAddr {
    let web = Web::new(r.app().control.clone(), Arc::new(LogRing::default()), saved);
    r.app().side().block_on(serve(web, ([127, 0, 0, 1], 0).into())).unwrap()
}

/// 登录，返回（Cookie, 校验码）。
fn login(at: SocketAddr, password: &str) -> (String, String) {
    let a = call(at, "POST", "/api/login", &[], &json!({"user": "admin", "password": password}).to_string());
    assert_eq!(a.status, 200, "{}", a.body);
    let cookie = a.header("set-cookie").unwrap().split(';').next().unwrap().to_string();
    (cookie, a.json()["csrf"].as_str().unwrap().to_string())
}

#[test]
fn nothing_is_shown_before_signing_in() {
    let c = console(&[]);
    let paths = ["me", "overview", "events", "markets", "unplaced", "orders", "review", "risk", "limits", "latency", "health", "logs", "settings"];
    for p in paths {
        assert_eq!(call(c.at, "GET", &format!("/api/{p}"), &[], "").status, 401, "{p}");
    }
    for p in ["settings/apply", "settings/preview", "act/pause", "act/emergency", "act/cancel", "act/redeem", "act/backup", "logout"] {
        assert_eq!(call(c.at, "POST", &format!("/api/{p}"), &[], "{}").status, 401, "{p}");
    }
    // 页面本身可以打开，带着安全响应头
    let page = call(c.at, "GET", "/", &[], "");
    assert_eq!(page.status, 200);
    assert!(page.header("content-security-policy").unwrap().contains("script-src 'self'") && page.header("x-frame-options") == Some("DENY"));
    assert_eq!(call(c.at, "GET", "/healthz", &[], "").body, "ok");
    // 别的域名解析到本机也不认
    assert_eq!(call(c.at, "GET", "/", &[("host", "evil.example.net")], "").status, 421);
    assert_eq!(call(c.at, "GET", "/", &[("host", "bot.example.com")], "").status, 200);
}

#[test]
fn guessing_is_slowed_down() {
    let c = console(&[]);
    let bad = json!({"user": "admin", "password": "wrong-password"}).to_string();
    let seen: Vec<u16> = (0..7).map(|_| call(c.at, "POST", "/api/login", &[], &bad).status).collect();
    assert_eq!(seen, [401, 401, 401, 401, 401, 429, 429]);
    let right = json!({"user": "admin", "password": "admin-password-1"}).to_string();
    assert_eq!(call(c.at, "POST", "/api/login", &[], &right).status, 429, "锁定期间对的口令也要等");
}

#[test]
fn changes_need_an_admin_the_token_and_the_same_site() {
    let c = console(&[]);
    let (admin, csrf) = login(c.at, "admin-password-1");
    let (viewer, their) = login(c.at, "viewer-password-1");
    let act = |cookie: &str, token: &str, more: &[(&str, &str)], what: &str, body: &str| {
        let mut h = vec![("cookie", cookie), ("x-csrf", token)];
        h.extend_from_slice(more);
        call(c.at, "POST", &format!("/api/{what}"), &h, body)
    };
    assert_eq!(act(&viewer, &their, &[], "act/pause", r#"{"confirm":true}"#).status, 403, "只读账号");
    assert_eq!(act(&admin, "", &[], "act/pause", r#"{"confirm":true}"#).status, 403, "没带校验码");
    assert_eq!(act(&admin, &their, &[], "act/pause", r#"{"confirm":true}"#).status, 403, "别人的校验码");
    assert_eq!(act(&admin, &csrf, &[("origin", "https://evil.example.net")], "act/pause", r#"{"confirm":true}"#).status, 403, "别的网站发来的");
    for a in ["pause", "emergency", "cancel", "redeem", "foreign"] {
        assert_eq!(act(&admin, &csrf, &[], &format!("act/{a}"), "{}").status, 409, "{a} 要先确认");
    }
    assert!(c.r.eng().lock().gate.paused.is_none());
    let ok = act(&admin, &csrf, &[("origin", &format!("http://{}", c.at))], "act/pause", r#"{"confirm":true}"#);
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert!(c.r.eng().lock().gate.paused.is_some());
    // 身份、密钥、模拟开关只能在配置文件里改
    for k in ["PREDICT_PRIVATE_KEY", "PREDICT_API_KEY", "DRY_RUN", "LIVE_CONFIRM", "WEB_PASSWORD_HASH", "PATH"] {
        let a = act(&admin, &csrf, &[], "settings/apply", &json!({"changes": {k: "x"}}).to_string());
        assert_eq!(a.status, 400, "{k}：{}", a.body);
    }
    assert_eq!(act(&admin, &csrf, &[], "settings/apply", r#"{"changes":{"PREOPEN_SHARES":"0"}}"#).status, 400, "不合规的值");
    assert_eq!(act(&admin, &csrf, &[], "settings/apply", "不是 JSON").status, 400);
    assert_eq!(act(&admin, &csrf, &[], "settings/apply", &"x".repeat(100_000)).status, 413, "过大的请求");
}

#[test]
fn no_answer_carries_a_secret() {
    let c = console(&[("PREOPEN_MAX_DAILY_LOSS_USD", "50")]);
    c.r.wait("挂上一些", 20, || c.r.sim.open().len() >= 4);
    let (cookie, _) = login(c.at, "admin-password-1");
    let hash = c.r.env["WEB_PASSWORD_HASH"].clone();
    let secrets = [KEY.trim_start_matches("0x"), "sim-secret-key-123456", hash.as_str(), "sim.eyJ", "\"signature\":"];
    for p in ["me", "overview", "markets", "orders?view=all", "review", "risk", "limits", "latency", "health", "logs", "settings"] {
        let a = call(c.at, "GET", &format!("/api/{p}"), &[("cookie", &cookie)], "");
        assert_eq!(a.status, 200, "{p}");
        for s in secrets {
            assert!(!a.body.contains(s), "/api/{p} 里有 {}…", &s[..6]);
        }
    }
    // 账本文件里也没有签名和密钥
    c.r.block(c.r.eng().store.flush()).unwrap().unwrap();
    let mut raw = std::fs::read(c.r.eng().store.path()).unwrap();
    raw.extend(std::fs::read(c.r.dir.path().join("preopen.sqlite3-wal")).unwrap_or_default());
    let text = String::from_utf8_lossy(&raw);
    let found: Vec<&&str> = secrets.iter().filter(|s| text.contains(**s)).collect();
    assert!(found.is_empty() && text.contains("makerAmount"), "账本里有密钥或签名：{found:?}");
}

#[test]
fn a_login_lasts_through_a_restart_until_signed_out() {
    let mut c = console(&[]);
    let (cookie, csrf) = login(c.at, "admin-password-1");
    c.r.restart();
    let saved = c.r.app.as_mut().unwrap().web_sessions.take();
    c.at = open(&c.r, saved.as_ref());
    let me = call(c.at, "GET", "/api/me", &[("cookie", &cookie)], "");
    assert_eq!((me.status, me.json()["admin"].as_bool()), (200, Some(true)));
    assert_eq!(call(c.at, "POST", "/api/logout", &[("cookie", &cookie), ("x-csrf", &csrf)], r#"{"all":true}"#).status, 200);
    assert_eq!(call(c.at, "GET", "/api/me", &[("cookie", &cookie)], "").status, 401);
    // 经 HTTPS 反向代理时 Cookie 只走加密连接
    let a = call(c.at, "POST", "/api/login", &[("x-forwarded-proto", "https"), ("host", "bot.example.com")], r#"{"user":"admin","password":"admin-password-1"}"#);
    let set = a.header("set-cookie").unwrap();
    assert!(["HttpOnly", "SameSite=Strict", "Secure"].iter().all(|w| set.contains(w)), "{set}");
}

#[test]
fn the_health_check_tells_when_the_ledger_cannot_be_written() {
    let c = console(&[]);
    assert_eq!(call(c.at, "GET", "/healthz", &[], "").status, 200);
    c.r.eng().store.break_writes(true);
    c.r.eng().store.set("x", None);
    c.r.wait("报不健康", 10, || call(c.at, "GET", "/healthz", &[], "").status == 503);
    c.r.eng().store.break_writes(false);
    c.r.wait("恢复", 10, || call(c.at, "GET", "/healthz", &[], "").status == 200);
}
