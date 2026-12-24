//! 控制台接口：登录、权限、防跨站、不泄密、会话。用最原始的 HTTP 请求，不经过浏览器。
mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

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
    let paths = [
        "me",
        "overview",
        "events",
        "markets",
        "unplaced",
        "orders",
        "review",
        "risk",
        "limits",
        "latency",
        "health",
        "logs",
        "settings",
        "lab",
        "lab/rounds",
    ];
    for p in paths {
        assert_eq!(call(c.at, "GET", &format!("/api/{p}"), &[], "").status, 401, "{p}");
    }
    for p in ["settings/apply", "settings/preview", "act/pause", "act/emergency", "act/cancel", "act/redeem", "act/backup", "logout"] {
        assert_eq!(call(c.at, "POST", &format!("/api/{p}"), &[], "{}").status, 401, "{p}");
    }
    // 页面本身可以打开，带着安全响应头
    let page = call(c.at, "GET", "/", &[], "");
    assert_eq!(page.status, 200);
    assert!(
        page.header("content-security-policy").unwrap().contains("script-src 'self'") && page.header("x-frame-options") == Some("DENY")
    );
    assert_eq!(call(c.at, "GET", "/healthz", &[], "").body, "ok");
    // 别的域名解析到本机也不认
    assert_eq!(call(c.at, "GET", "/", &[("host", "evil.example.net")], "").status, 421);
    assert_eq!(call(c.at, "GET", "/", &[("host", "bot.example.com")], "").status, 200);
}

/// 登录一次；`from`：代理转告的来源地址。返回状态码和设备编号。
fn attempt(at: SocketAddr, password: &str, from: &str, device: &str) -> (u16, Option<String>) {
    let body = json!({"user": "admin", "password": password}).to_string();
    let a = call(at, "POST", "/api/login", &[("x-forwarded-for", from), ("cookie", device)], &body);
    let device = a
        .head
        .lines()
        .filter_map(|l| l.split_once(": "))
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("preopen_device="))
        .map(|(_, v)| v.split(';').next().unwrap().to_string());
    (a.status, device)
}

#[test]
fn guessing_is_slowed_down_without_locking_out_the_owner() {
    let c = console(&[]);
    let (ok, device) = attempt(c.at, "admin-password-1", "198.51.100.7", "");
    assert_eq!(ok, 200);
    let device = device.expect("新设备拿到编号");
    let seen: Vec<u16> = (0..7).map(|_| attempt(c.at, "wrong-password", "203.0.113.9", "").0).collect();
    assert_eq!(seen, [401, 401, 401, 401, 401, 429, 429]);
    assert_eq!(attempt(c.at, "admin-password-1", "203.0.113.9", "").0, 429, "锁定期间对的口令也要等");
    // 自己写在前面的假地址不算数，只认代理加上的最后一个
    assert_eq!(attempt(c.at, "wrong-password", "1.1.1.1, 203.0.113.9", "").0, 429);
    // 主人从别处、或者用登录过的设备，照样进得来
    assert_eq!(attempt(c.at, "admin-password-1", "198.51.100.8", "").0, 200);
    assert_eq!(attempt(c.at, "admin-password-1", "203.0.113.9", &device), (200, None));
    assert!(c.r.eng().notes.recent(20).iter().any(|n| n.text.contains("203.0.113.9")), "有人乱试时提醒");
}

#[test]
fn nobody_gets_extra_guesses() {
    let c = console(&[]);
    // 拿只读口令也不能给猜管理员口令的次数清零
    let mut seen = vec![];
    for _ in 0..3 {
        seen.extend((0..2).map(|_| attempt(c.at, "wrong-password", "203.0.113.9", "").0));
        seen.push(attempt(c.at, "viewer-password-1", "203.0.113.9", "").0);
    }
    assert_eq!(seen[..5], [401, 401, 200, 401, 401], "{seen:?}");
    assert!(seen[6..].contains(&429), "{seen:?}");
    // 同时发来一堆，也只放行规定的次数
    let at = c.at;
    let all: Vec<_> = (0..16).map(|_| std::thread::spawn(move || attempt(at, "wrong-password", "203.0.113.10", "").0)).collect();
    let all: Vec<u16> = all.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(all.iter().filter(|s| **s == 429).count() >= 11, "{all:?}");
    // 发完就断开的也算次数
    for _ in 0..8 {
        let body = json!({"user": "admin", "password": "wrong-password"}).to_string();
        let mut s = TcpStream::connect(at).unwrap();
        let _ = s.write_all(format!("POST /api/login HTTP/1.1\r\nhost: {at}\r\nx-forwarded-for: 203.0.113.11\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes());
        std::thread::sleep(Duration::from_millis(30));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(attempt(at, "wrong-password", "203.0.113.11", "").0, 429);
}

#[test]
fn a_new_password_ends_old_logins() {
    let mut c = console(&[]);
    let (admin, _) = login(c.at, "admin-password-1");
    let (viewer, _) = login(c.at, "viewer-password-1");
    let i = c.r.env.insert("WEB_PASSWORD_HASH".into(), hash_password("another-password-2").unwrap());
    assert!(i.is_some());
    c.r.restart();
    let saved = c.r.app.as_mut().unwrap().web_sessions.take();
    c.at = open(&c.r, saved.as_ref());
    let me = |cookie: &str| call(c.at, "GET", "/api/me", &[("cookie", cookie)], "").status;
    assert_eq!((me(&admin), me(&viewer)), (401, 200), "只有换过口令的那个作废");
}

#[test]
fn an_open_page_stops_updating_after_signing_out() {
    let c = console(&[]);
    let (cookie, csrf) = login(c.at, "admin-password-1");
    let mut s = TcpStream::connect(c.at).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    s.write_all(format!("GET /api/events HTTP/1.1\r\nhost: {}\r\ncookie: {cookie}\r\n\r\n", c.at).as_bytes()).unwrap();
    let mut buf = [0u8; 4096];
    assert!(s.read(&mut buf).unwrap() > 0);
    assert_eq!(call(c.at, "POST", "/api/logout", &[("cookie", &cookie), ("x-csrf", &csrf)], r#"{"all":true}"#).status, 200);
    // 推送要在下一次之前断开：读到结束为止，而不是一直有新数据
    let until = std::time::Instant::now() + Duration::from_secs(6);
    let ended = loop {
        match s.read(&mut buf) {
            Ok(0) => break true,
            Ok(n) if String::from_utf8_lossy(&buf[..n]).contains("0\r\n\r\n") => break true,
            Ok(_) if std::time::Instant::now() < until => {}
            _ => break false,
        }
    };
    assert!(ended, "退出之后还在推送");
}

#[test]
fn a_viewer_can_sign_out_but_nothing_else() {
    let c = console(&[]);
    let (cookie, csrf) = login(c.at, "viewer-password-1");
    let post = |path: &str, body: &str| call(c.at, "POST", path, &[("cookie", &cookie), ("x-csrf", &csrf)], body).status;
    assert_eq!(post("/api/logout", r#"{"all":true}"#), 403, "不能让别人退出");
    assert_eq!(post("/api/logout", "{}"), 200);
    assert_eq!(call(c.at, "GET", "/api/me", &[("cookie", &cookie)], "").status, 401);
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
    assert_eq!(
        act(&admin, &csrf, &[("origin", "https://evil.example.net")], "act/pause", r#"{"confirm":true}"#).status,
        403,
        "别的网站发来的"
    );
    for a in ["pause", "emergency", "cancel", "redeem", "foreign"] {
        assert_eq!(act(&admin, &csrf, &[], &format!("act/{a}"), "{}").status, 409, "{a} 要先确认");
    }
    assert!(c.r.eng().lock().gate.paused.is_none());
    let ok = act(&admin, &csrf, &[("origin", &format!("http://{}", c.at))], "act/pause", r#"{"confirm":true}"#);
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert!(c.r.eng().lock().gate.paused.is_some());
    // 身份、密钥、模拟开关只能在配置文件里改
    for k in ["PREDICT_PRIVATE_KEY", "PREDICT_API_KEY", "DRY_RUN", "LIVE_CONFIRM", "WEB_PASSWORD_HASH", "PATH"] {
        let a = act(&admin, &csrf, &[], "settings/apply", &json!({"changes": {k: "x"}, "confirm": true}).to_string());
        assert_eq!(a.status, 400, "{k}：{}", a.body);
    }
    assert_eq!(act(&admin, &csrf, &[], "settings/apply", r#"{"changes":{"PREOPEN_SHARES":"0"},"confirm":true}"#).status, 400, "不合规的值");
    assert_eq!(act(&admin, &csrf, &[], "settings/apply", r#"{"changes":{"PREOPEN_SHARES":"20"}}"#).status, 409, "没有确认");
    assert_eq!(act(&admin, &csrf, &[], "act/foreign", r#"{"confirm":true}"#).status, 400, "要写明怎么处理");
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
    let a = call(
        c.at,
        "POST",
        "/api/login",
        &[("x-forwarded-proto", "https"), ("host", "bot.example.com")],
        r#"{"user":"admin","password":"admin-password-1"}"#,
    );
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

#[test]
fn the_simulation_page_answers_while_it_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("lab.sqlite3").display().to_string();
    let db: &'static str = Box::leak(db.into_boxed_str());
    let c = console(&[("LAB_DB", db), ("LAB_API_KEY", "lab-secret-key-654321")]);
    let (cookie, csrf) = login(c.at, "viewer-password-1");
    let get = |p: &str| call(c.at, "GET", p, &[("cookie", &cookie)], "");
    let page = get("/api/lab");
    let v = page.json();
    assert_eq!((v["on"].as_bool(), v["running"].as_bool(), v["past"].is_null()), (Some(false), Some(false), true), "{}", page.body);
    assert_eq!((v["rules"]["a"].as_u64(), v["rules"]["c"].as_u64()), (Some(48), Some(47)));
    assert!(!page.body.contains("lab-secret-key") && !get("/api/settings").body.contains("lab-secret-key"), "Key 不能出现在页面里");
    assert_eq!(get("/api/lab/rounds?grp=B&scene=strict").json()["total"], json!(0));
    assert_eq!(get("/api/lab/rounds?grp=X&scene=strict").status, 400);
    // 只读账号打不开、改不了
    let body = json!({"changes": {"LAB": "on"}, "confirm": true}).to_string();
    let change = |cookie: &str, csrf: &str, body: &str| {
        call(c.at, "POST", "/api/settings/apply", &[("cookie", cookie), ("x-csrf", csrf), ("content-type", "application/json")], body)
    };
    assert_eq!(change(&cookie, &csrf, &body).status, 403);
    let (cookie, csrf) = login(c.at, "admin-password-1");
    let bad = change(&cookie, &csrf, &json!({"changes": {"LAB_SHARES": "一点点"}, "confirm": true}).to_string());
    assert!(bad.status == 400 && bad.body.contains("LAB_SHARES"), "{}", bad.body);
    // 填错参数不影响实盘：没有进安全模式
    assert!(c.r.eng().live().config.safe.is_empty());
}

/// 应答原样留着字节：下载的文件不是文字。
fn raw(at: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(at).unwrap();
    let mut text = format!("{method} {path} HTTP/1.1\r\nhost: {at}\r\nconnection: close\r\ncontent-length: {}\r\n", body.len());
    headers.iter().for_each(|(k, v)| text += &format!("{k}: {v}\r\n"));
    s.write_all(format!("{text}\r\n").as_bytes()).unwrap();
    let _ = s.write_all(body);
    let mut out = vec![];
    let _ = s.read_to_end(&mut out);
    let cut = out.windows(4).position(|w| w == b"\r\n\r\n").expect("没有应答头");
    let head = String::from_utf8_lossy(&out[..cut]).to_string();
    let status = head.split(' ').nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    (status, head, out[cut + 4..].to_vec())
}

#[test]
fn two_machines_compare_through_the_console() {
    use preopen::lab::db::LabDb;
    let dir = tempfile::tempdir().unwrap();
    // 东京、新加坡各一本账：同样的两千条秒线，新加坡每条晚 30 毫秒收到；盘口只有东京有
    let book = |name: &str, node: &str, late_us: i64| {
        let path = dir.path().join(name);
        let (db, _) = LabDb::open(&path, &json!({}), node, NOON, "2026-12-23", 10).unwrap();
        db.arrivals((0..2_000).map(|i| ("price", i, NOON + i * 1000, (NOON + i * 1000) * 1000 + 40_000 + late_us)).collect());
        if late_us == 0 {
            db.arrivals(vec![("book", 7, NOON, NOON * 1000 + 5_000)]);
        }
        db.outage(NOON, "price", 61_000, "对方断开".into());
        db.delays("2026-12-23".into(), vec![("price", json!({"early": 0, "rows": [[40_000 + late_us, 2_000]]}).to_string())]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(db.flush()).unwrap();
        db.close();
        path
    };
    let leak = |p: std::path::PathBuf| -> &'static str { Box::leak(p.display().to_string().into_boxed_str()) };
    let tokyo = leak(book("tokyo.sqlite3", "东京", 0));
    let singapore = leak(book("singapore.sqlite3", "新加坡", 30_000));
    let far = console(&[("LAB_DB", singapore), ("LAB_NODE", "新加坡")]);
    let near = console(&[("LAB_DB", tokyo), ("LAB_NODE", "东京")]);

    // 只读账号不能下载；管理员从新加坡那台的页面下载
    let (cookie, _) = login(far.at, "viewer-password-1");
    assert_eq!(raw(far.at, "GET", "/api/lab/file?what=compare", &[("cookie", &cookie)], b"").0, 403);
    let (cookie, _) = login(far.at, "admin-password-1");
    let (status, head, file) = raw(far.at, "GET", "/api/lab/file?what=compare", &[("cookie", &cookie)], b"");
    assert!(status == 200 && file.starts_with(b"SQLite format 3"), "{head}");
    assert!(head.contains(&format!("content-length: {}", file.len())) && head.contains("filename*=UTF-8''lab-%E6%96%B0"), "{head}");
    let (status, _, whole) = raw(far.at, "GET", "/api/lab/file?what=all", &[("cookie", &cookie)], b"");
    assert!(status == 200 && whole.len() > file.len(), "完整副本里还有成绩和原始数据的表");

    // 传到东京那台比
    let (cookie, csrf) = login(near.at, "admin-password-1");
    let send = |body: &[u8], csrf: &str| {
        let (status, _, out) = raw(near.at, "POST", "/api/lab/compare", &[("cookie", &cookie), ("x-csrf", csrf)], body);
        (status, serde_json::from_slice::<Value>(&out).unwrap_or_default())
    };
    let (status, v) = send(&file, &csrf);
    assert_eq!((status, v["first"].as_str(), v["second"].as_str()), (200, Some("东京"), Some("新加坡")), "{v}");
    let price = &v["pairs"][0];
    assert_eq!((price["count"].as_u64(), price["p50"].as_f64(), price["ahead"].as_f64()), (Some(2_000), Some(-30.0), Some(1.0)), "{price}");
    assert_eq!(v["pairs"][1]["count"].as_u64(), Some(0), "盘口只有一台收到");
    let side = v["sides"].as_array().unwrap().iter().find(|x| x["node"] == "新加坡" && x["name"] == "币安秒线").unwrap();
    assert!((side["p99"].as_f64().unwrap() - 70.0).abs() < 0.2 && side["drops"] == 1 && side["down_ms"] == 61_000, "{side}");
    // 文字版（命令行用）说的是同一件事
    let text = preopen::lab::view::compare_text(&v);
    assert!(text.contains("2000 条，P50 -30.0 毫秒") && text.contains("东京 先到的占 100.0%"), "{text}");

    // 不是模拟账本的、没带口令牌的都不收；用完不留临时文件
    let (status, v) = send(b"PK not a database at all, just some bytes", &csrf);
    assert!(status == 400 && v["error"].as_str().unwrap().contains("不是模拟的对比文件"), "{v}");
    assert_eq!(send(&file, "wrong").0, 403);
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|f| f.unwrap().file_name()).collect();
    assert!(!left.iter().any(|f| f.to_string_lossy().ends_with(".tmp")), "{left:?}");
}
