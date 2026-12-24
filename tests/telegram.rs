//! Telegram：对面是本机假的 Telegram 服务器。只认管理员、按钮确认、过期作废、旧消息不执行、提醒不丢、令牌不进日志。
mod common;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use common::rig::{env, Opts, Rig, NOON};
use parking_lot::Mutex;
use preopen::network::http_client::Http;
use preopen::notify::{LogRing, RingLayer};
use preopen::telegram::Bot;
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

const TOKEN: &str = "123456789:AAH-test-token-abcdefghijk";
const ADMIN: i64 = 42;

#[derive(Default)]
struct Fake {
    updates: Mutex<VecDeque<Value>>,
    next: Mutex<i64>,
    /// 收到的调用：（方法, 内容）。
    calls: Mutex<Vec<(String, Value)>>,
    /// 另一个程序占着这个 Bot。
    taken: Mutex<bool>,
    /// 接下来几次 sendMessage 先回 429。
    busy: Mutex<u32>,
    bell: tokio::sync::Notify,
}

impl Fake {
    fn push(&self, mut u: Value) {
        let mut n = self.next.lock();
        *n += 1;
        u["update_id"] = json!(*n);
        self.updates.lock().push_back(u);
        self.bell.notify_waiters();
    }
    fn say(&self, from: i64, text: &str) {
        self.push(json!({"message": {"from": {"id": from}, "chat": {"id": from}, "text": text}}));
    }
    fn press(&self, from: i64, data: &str) {
        self.push(
            json!({"callback_query": {"id": "cb", "from": {"id": from}, "data": data, "message": {"chat": {"id": from}, "message_id": 5}}}),
        );
    }
    fn sent(&self) -> Vec<Value> {
        self.calls.lock().iter().filter(|c| c.0 == "sendMessage").map(|c| c.1.clone()).collect()
    }
    fn said(&self, word: &str) -> bool {
        self.sent().iter().any(|m| m["text"].as_str().unwrap_or("").contains(word))
    }
    /// 最近一条带按钮的消息里，确认键的内容。
    fn button(&self) -> Option<String> {
        self.sent().iter().rev().find_map(|m| Some(m.pointer("/reply_markup/inline_keyboard/0/0/callback_data")?.as_str()?.to_string()))
    }
}

async fn api(State(f): State<Arc<Fake>>, Path((bot, method)): Path<(String, String)>, Json(body): Json<Value>) -> impl IntoResponse {
    if bot != format!("bot{TOKEN}") {
        return (StatusCode::UNAUTHORIZED, Json(json!({"ok": false, "description": "Unauthorized"})));
    }
    f.calls.lock().push((method.clone(), body.clone()));
    if method == "sendMessage" {
        let mut n = f.busy.lock();
        if *n > 0 {
            *n -= 1;
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"ok": false, "description": "Too Many Requests", "parameters": {"retry_after": 1}})),
            );
        }
    }
    if method != "getUpdates" {
        return (StatusCode::OK, Json(json!({"ok": true, "result": {}})));
    }
    if *f.taken.lock() {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "description": "Conflict: terminated by other getUpdates request"})));
    }
    let offset = body["offset"].as_i64().unwrap_or(0);
    let take = |f: &Fake| -> Vec<Value> {
        let mut q = f.updates.lock();
        if offset >= 0 {
            q.retain(|u| u["update_id"].as_i64().unwrap() >= offset);
            q.iter().cloned().collect()
        } else {
            q.back().cloned().into_iter().collect()
        }
    };
    let mut got = take(&f);
    if got.is_empty() && body["timeout"].as_u64().unwrap_or(0) > 0 {
        let _ = tokio::time::timeout(Duration::from_secs(3), f.bell.notified()).await;
        got = take(&f);
    }
    (StatusCode::OK, Json(json!({"ok": true, "result": got})))
}

struct Talk {
    r: Rig,
    f: Arc<Fake>,
    logs: Arc<LogRing>,
}

fn talk(before: impl FnOnce(&Fake)) -> Talk {
    let logs = Arc::new(LogRing::default());
    // 每个测试各记各的日志；程序的线程要继承它，所以设成全局（同一进程只有第一个生效）
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(RingLayer(logs.clone())));
    let mut r =
        Rig::new(Opts { at: NOON + 10_000, speed: 5.0, lag_ms: 3_000, ahead_min: 30, env: env(&[("PREOPEN_AHEAD_MINUTES", "30")]) });
    let f = Arc::new(Fake::default());
    before(&f);
    let side = r.app().side().clone();
    let router = Router::new().route("/{bot}/{method}", post(api)).with_state(f.clone());
    let listener = side.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    side.spawn(async move { axum::serve(listener, router).await });
    let inbox = r.app.as_mut().unwrap().inbox.take().unwrap();
    let bot = Bot::new(r.app().control.clone(), Http::new(&side), &base, TOKEN, ADMIN);
    r.app().eng.spawn(&side, "Telegram", bot.run(inbox));
    r.wait("启动时说一声", 10, || f.said("预挂机器人已启动"));
    Talk { r, f, logs }
}

#[test]
fn only_the_admin_is_obeyed_and_big_steps_ask_first() {
    let t = talk(|f| f.say(ADMIN, "/stop")); // 停机期间积压的命令
    let (r, f) = (&t.r, &t.f);
    r.wait("都挂上", 20, || r.sim.open().len() >= 8);
    assert!(f.button().is_none() && r.eng().lock().gate.paused.is_none(), "启动前积压的命令不执行");
    // 陌生人
    f.say(777, "/pause");
    f.say(777, "/preopen");
    f.say(ADMIN, "/preopen");
    r.wait("状态", 10, || f.said("今日已结算"));
    assert!(f.sent().iter().all(|m| m["chat_id"] == ADMIN), "只跟管理员说话");
    // 要紧的先问
    f.say(ADMIN, "/pause");
    r.wait("出来确认按钮", 10, || f.button().is_some());
    assert!(r.eng().lock().gate.paused.is_none(), "还没确认");
    let yes = f.button().unwrap();
    f.press(777, &yes);
    std::thread::sleep(Duration::from_millis(400));
    assert!(r.eng().lock().gate.paused.is_none(), "别人按不算");
    f.press(ADMIN, &yes);
    r.wait("确认后暂停并撤单", 15, || r.eng().lock().gate.paused.is_some() && r.sim.open().is_empty());
    r.wait("说结果", 10, || f.said("已暂停"));
    // 同一个按钮只能用一次；取消不执行
    f.press(ADMIN, &yes);
    r.wait("按过的作废", 10, || f.said("已过期"));
    f.say(ADMIN, "/resume");
    r.wait("恢复也要确认", 10, || f.button().is_some_and(|b| b != yes));
    let no = f.button().unwrap().replacen("y:", "n:", 1);
    f.press(ADMIN, &no);
    std::thread::sleep(Duration::from_millis(400));
    assert!(r.eng().lock().gate.paused.is_some(), "点了取消");
    // 过了一分半的确认作废（5 倍速）
    f.say(ADMIN, "/preopen resume");
    r.wait("又一个按钮", 10, || f.button().is_some_and(|b| b != yes && !no.ends_with(&b[2..])));
    let late = f.button().unwrap();
    r.pass(95_000);
    f.press(ADMIN, &late);
    std::thread::sleep(Duration::from_millis(400));
    assert!(r.eng().lock().gate.paused.is_some(), "过期的确认不执行");
}

#[test]
fn every_question_is_answered() {
    let t = talk(|_| {});
    let (r, f) = (&t.r, &t.f);
    r.wait("都挂上", 20, || r.sim.open().len() >= 8);
    let s = r.sim.open()[0].market;
    let slug = r.sim.st.lock().markets[&s].slug.clone();
    r.sim.fill(&slug, 1, 4);
    r.pass(20_000);
    for (cmd, word) in [
        ("/check", "✅"),
        ("/orders", "挂着"),
        ("/fills", "成交"),
        ("/pnl", "近 7 天"),
        ("/risk", "止损线"),
        ("/latency", "撤单调度误差"),
        ("/limits", "最近一分钟"),
        ("/queue", "排队位置"),
        ("/missing", "挂"),
        ("/lab", "三组模拟没有打开"),
        ("/help", "/weekend"),
        ("/weekend", "用法"),
        ("/cancel 不存在", "不认识的卡"),
        ("/没有这个", "不认识的命令"),
    ] {
        f.calls.lock().clear();
        f.say(ADMIN, cmd);
        r.wait(cmd, 10, || !f.sent().is_empty());
        assert!(f.said(word), "{cmd}：{:?}", f.sent());
    }
    // 改设置：先说改什么，确认后生效
    f.say(ADMIN, "/weekend btc");
    r.wait("预告", 10, || f.said("周末照挂") || f.said("on → btc"));
    f.press(ADMIN, &f.button().unwrap());
    r.wait("生效", 10, || r.app().control.saved().get("PREOPEN_WEEKEND").is_some_and(|v| v == "btc"));
    // 只撤一张卡
    let had = r.sim.open().len();
    f.say(ADMIN, "/cancel btc5");
    // 上一条的“已保存并生效”可能晚一点才到，不要求这条排在最后
    r.wait("撤单确认", 10, || f.said("的全部挂单"));
    f.press(ADMIN, &f.button().unwrap());
    r.wait("撤了", 10, || f.said("撤掉"));
    assert!(had > 0);
}

#[test]
fn alerts_get_through_and_the_token_stays_out_of_the_logs() {
    let t = talk(|f| *f.busy.lock() = 1); // 第一条就碰上限流
    let (r, f) = (&t.r, &t.f);
    f.calls.lock().clear();
    r.eng().notes.tell("a", "🛑 第一条提醒");
    r.eng().notes.tell("b", "⚠️ 第二条提醒");
    let began = std::time::Instant::now();
    r.wait("提醒发出去（长轮询还挂着）", 5, || f.said("第一条提醒") && f.said("第二条提醒"));
    assert!(began.elapsed() < Duration::from_secs(3), "没有等长轮询结束");
    assert!(f.sent().len() <= 2, "一起来的合成一条");
    // 另一个程序占着这个 Bot：停止收命令，提醒照发
    *f.taken.lock() = true;
    f.bell.notify_waiters();
    r.wait("说明被占用", 15, || f.said("另一个程序使用"));
    let polls = f.calls.lock().iter().filter(|c| c.0 == "getUpdates").count();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(f.calls.lock().iter().filter(|c| c.0 == "getUpdates").count(), polls, "不来回抢");
    r.eng().notes.tell("c", "🛑 第三条提醒");
    r.wait("提醒照发", 10, || f.said("第三条提醒"));
    let all = serde_json::to_string(&t.logs.read(0, "", "", 5_000)).unwrap();
    assert!(!all.contains(TOKEN) && !all.contains("AAH-test-token"), "日志里有令牌");
}
