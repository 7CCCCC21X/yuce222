//! Telegram：预挂相关的查询、控制和提醒。只认管理员一个人，要紧的操作要按按钮确认。
//!
//! 必须用单独的 Bot：两个程序轮询同一个 Bot 会互相打断。发现被占用就停止轮询，只保留发提醒。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::control::{Changes, Control, Pick};
use crate::market::CardId;
use crate::metrics::{Count, Stage};
use crate::network::http_client::Http;
use crate::review::{self, Archived, Filter};
use crate::util::num::{usd_short, usd_signed, Usd};
use crate::util::text::{brief, clean, span};
use crate::util::time::{beijing, beijing_day, hms, stamp};
use crate::web::view;

const POLL_S: u64 = 25;
/// 确认按钮多久失效。
const CONFIRM_MS: i64 = 90_000;
const TEXT_MAX: usize = 3_900;

pub struct Bot {
    control: Arc<Control>,
    http: Arc<Http>,
    /// 含令牌：绝不进日志。
    base: String,
    admin: i64,
    asks: Mutex<HashMap<String, (i64, Act)>>,
}

/// 等确认的操作。
#[derive(Clone, Debug, PartialEq)]
enum Act {
    Pause,
    Resume,
    Emergency,
    Cancel(Pick),
    Redeem,
    Set(String, String),
}

struct Reply {
    text: String,
    /// 要确认时带上按钮。
    ask: Option<Act>,
}

impl From<String> for Reply {
    fn from(text: String) -> Reply {
        Reply { text, ask: None }
    }
}

const HELP: &str = "预挂机器人：\n\
/preopen 状态　/check 体检　/orders 挂单　/fills 最近成交\n\
/pnl 盈亏　/risk 风控　/latency 延迟　/limits 接口额度　/queue 排队位置　/missing 没挂的场次\n\
/lab 三组模拟的成绩\n\
/pause 暂停并撤单　/resume 恢复　/cancel 全部撤单（/cancel BTC-5M 只撤一张卡）　/stop 紧急停止\n\
/on 打开预挂　/off 关闭预挂　/weekend on|btc|off 周末挂不挂　/redeem 领取\n\
改其他设置请用控制台。";

impl Bot {
    pub fn new(control: Arc<Control>, http: Arc<Http>, api: &str, token: &str, admin: i64) -> Arc<Bot> {
        Arc::new(Bot { control, http, base: format!("{}/bot{token}", api.trim_end_matches('/')), admin, asks: Mutex::default() })
    }

    /// 调用一个方法。出错时的说明里不带地址（地址里有令牌）。
    async fn call(&self, method: &str, body: Value, wait: u64) -> Result<Value, (u16, String, u64)> {
        let url = format!("{}/{method}", self.base);
        let a = self
            .http
            .post_json(&url, body.to_string(), Duration::from_secs(wait))
            .await
            .map_err(|e| (0, clean(&brief(&e.text, 120)), 5))?;
        let v: Value = serde_json::from_slice(&a.body).unwrap_or(Value::Null);
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
        let after = v.pointer("/parameters/retry_after").and_then(Value::as_u64).unwrap_or(5);
        Err((a.status, brief(v.get("description").and_then(Value::as_str).unwrap_or("没有说明"), 200), after))
    }

    /// 发给管理员；太长时分段。发不出去时按对方要求等一会儿再试，最多三次。
    async fn say(&self, text: &str, buttons: Option<Value>) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let parts: Vec<String> = chars.chunks(TEXT_MAX).map(|c| c.iter().collect()).collect();
        let last = parts.len().saturating_sub(1);
        for (i, part) in parts.iter().enumerate() {
            let mut body = json!({"chat_id": self.admin, "text": part, "disable_web_page_preview": true});
            if let Some(b) = buttons.as_ref().filter(|_| i == last) {
                body["reply_markup"] = b.clone();
            }
            let mut sent = false;
            for _ in 0..3 {
                match self.call("sendMessage", body.clone(), 15).await {
                    Ok(_) => {
                        sent = true;
                        break;
                    }
                    Err((status, why, after)) => {
                        tracing::warn!("Telegram 没发出去（{status}）：{why}");
                        if matches!(status, 400 | 401 | 403 | 404) {
                            return false;
                        }
                        tokio::time::sleep(Duration::from_secs(after.clamp(1, 60))).await;
                    }
                }
            }
            if !sent {
                return false;
            }
        }
        true
    }

    async fn answer(&self, r: Reply) {
        let buttons = r.ask.map(|act| {
            let mut id = [0u8; 9];
            let _ = getrandom::fill(&mut id);
            let id = hex::encode(id);
            let now = self.control.eng.now();
            let mut asks = self.asks.lock();
            asks.retain(|_, a| a.0 > now);
            asks.insert(id.clone(), (now + CONFIRM_MS, act));
            json!({"inline_keyboard": [[{"text": "确认", "callback_data": format!("y:{id}")}, {"text": "取消", "callback_data": format!("n:{id}")}]]})
        });
        self.say(&r.text, buttons).await;
    }

    // --- 命令 -------------------------------------------------------------------------------------------------

    async fn run_command(&self, text: &str) -> Reply {
        let mut words = text.split_whitespace();
        let first = words.next().unwrap_or("").split('@').next().unwrap_or("").to_lowercase();
        let rest: Vec<String> = words.map(str::to_string).collect();
        // 原来的写法 /preopen pause 也认
        let (cmd, args) = if first == "/preopen" && !rest.is_empty() {
            (format!("/{}", rest[0].to_lowercase()), rest[1..].to_vec())
        } else {
            (first, rest)
        };
        let eng = &self.control.eng;
        let resting = || eng.lock().book.resting(eng.now());
        let ask = |text: String, act: Act| Reply { text, ask: Some(act) };
        match cmd.as_str() {
            "/start" | "/help" | "帮助" => HELP.to_string().into(),
            "/preopen" | "/status" | "/live" | "状态" => self.status().into(),
            "/check" | "体检" => self.check().into(),
            "/orders" | "挂单" => self.orders().into(),
            "/fills" | "成交" => self.fills().into(),
            "/pnl" | "/profit" | "盈亏" => self.pnl().await.into(),
            "/risk" | "风控" => self.risk().into(),
            "/latency" | "延迟" => self.latency().into(),
            "/limits" | "额度" => self.limits().into(),
            "/queue" | "/排队" | "排队" => self.queue().into(),
            "/missing" | "/probe" | "没挂" => self.missing().into(),
            "/lab" | "模拟" => self.lab().await.into(),
            "/pause" | "暂停" => ask(format!("暂停预挂：马上撤掉 {} 张挂单，之后不挂新的，直到恢复。确认？", resting()), Act::Pause),
            "/resume" | "恢复" => ask(format!("恢复预挂。现在：{}。确认？", view::mode(eng).word), Act::Resume),
            "/stop" | "/emergency" | "紧急停止" => {
                ask(format!("紧急停止：马上撤掉 {} 张挂单并停止新挂。确认？", resting()), Act::Emergency)
            }
            "/cancel" | "撤单" => match args.first().map(|a| a.to_uppercase()) {
                None => ask(format!("撤掉全部 {} 张挂单（没有暂停的话随后会重新挂）。确认？", resting()), Act::Cancel(Pick::All)),
                Some(k) if k == "ALL" => {
                    ask(format!("撤掉全部 {} 张挂单（没有暂停的话随后会重新挂）。确认？", resting()), Act::Cancel(Pick::All))
                }
                Some(k) => match CardId::of_key(&k).or_else(|| CardId::of_name(&args[0].to_lowercase())) {
                    Some(c) => {
                        ask(format!("撤掉 {} 的全部挂单。确认？", c.get().tally_name()), Act::Cancel(Pick::Card(c.get().key.into())))
                    }
                    None => format!("不认识的卡：{}。写法如 BTC-5M、btc5", args[0]).into(),
                },
            },
            "/redeem" | "领取" => ask("领取已结算、赢了的持仓（花一点 BNB 作 gas）。确认？".into(), Act::Redeem),
            "/on" => self.set("PREOPEN_15M", "on"),
            "/off" => self.set("PREOPEN_15M", "off"),
            "/weekend" => match args.first().map(|a| a.to_lowercase()).as_deref() {
                Some(v @ ("on" | "btc" | "off")) => self.set("PREOPEN_WEEKEND", v),
                Some("cards") if args.len() > 1 => {
                    self.set("PREOPEN_WEEKEND_MARKETS", &args[1..].join(",").to_lowercase().replace('，', ","))
                }
                _ => "用法：/weekend on（照挂）｜btc（只挂 BTC）｜off（不挂）｜cards btc,btc5".to_string().into(),
            },
            _ => format!("不认识的命令。\n{HELP}").into(),
        }
    }

    /// 改一项设置：先说影响，确认后才改。
    fn set(&self, key: &str, value: &str) -> Reply {
        let changes = Changes::from([(key.to_string(), Some(value.to_string()))]);
        match self.control.preview(&changes) {
            Err(e) => format!("❌ {e}").into(),
            Ok(p) if p.changed.is_empty() => "和现在的一样，不用改。".to_string().into(),
            Ok(p) => {
                let list = p.changed.iter().map(|c| format!("{}：{} → {}", c.label, c.before, c.after)).collect::<Vec<_>>().join("\n");
                let warn = p.warnings.iter().map(|w| format!("\n⚠️ {w}")).collect::<String>();
                Reply { text: format!("{list}{warn}\n确认？"), ask: Some(Act::Set(key.into(), value.into())) }
            }
        }
    }

    async fn perform(&self, act: Act) -> String {
        let (c, who) = (&self.control, "Telegram");
        match act {
            Act::Pause => c.pause(who).await,
            Act::Emergency => c.emergency(who).await,
            Act::Resume => c.resume(who, true).unwrap_or_else(|e| format!("❌ {e}")),
            Act::Cancel(pick) => c.cancel(who, pick).await,
            Act::Redeem => match c.redeem(who).await {
                Ok(r) if r.lines.is_empty() => format!("没有可领取的。{}", r.note),
                Ok(r) => r.lines.join("\n"),
                Err(e) => format!("❌ {e}"),
            },
            Act::Set(k, v) => match c.apply(&Changes::from([(k, Some(v))]), who).await {
                Ok(_) => format!("已保存并生效。\n{}", self.status()),
                Err(e) => format!("❌ {e}"),
            },
        }
    }

    // --- 查询 -------------------------------------------------------------------------------------------------

    fn status(&self) -> String {
        let eng = &self.control.eng;
        let (m, now) = (view::mode(eng), eng.now());
        let today = beijing_day(now);
        let (open, reserved, pnl, balance, usable, next, windows) = {
            let st = eng.lock();
            (
                st.book.open_usd(),
                st.book.reserved(),
                st.book.day_pnl(&today),
                st.gate.snap.balance,
                st.gate.usable(),
                st.book.next_cancel(),
                st.book.active_count(),
            )
        };
        let kind = match m.kind {
            "dry" => "模拟运行",
            "live" => "实盘",
            _ => "未开实盘",
        };
        let missing = view::unplaced(eng);
        let latest = eng.latest.lock().clone();
        let mut out = format!(
            "{} {}（{kind}）{}\n",
            if m.level == "ok" {
                "🟢"
            } else if m.level == "hold" {
                "🟡"
            } else {
                "🔴"
            },
            m.word,
            if m.why.is_empty() { String::new() } else { format!("\n{}", m.why) }
        );
        out += &format!(
            "余额 ${balance}（可用 ${usable}）\n挂着 {} 张、{windows} 档，${}；已预留 ${reserved}\n今日已结算 {}",
            open.0,
            open.1,
            usd_signed(pnl)
        );
        if let Some(t) = next {
            out += &format!("\n下一次撤单 {}", hms(t));
        }
        if let Some(p) = latest.placed {
            out += &format!("\n最近挂上 {} {}（{:.0} 毫秒）", hms(p.at), p.name, p.ms);
        }
        if let Some(c) = latest.cancelled {
            out += &format!("\n最近撤单 {} {}（{:.0} 毫秒）", hms(c.at), c.name, c.ms);
        }
        if !missing.is_empty() {
            out += &format!("\n已发布没挂 {} 场，最近一场：{}（{}）", missing.len(), missing[0].name, missing[0].why);
        }
        out
    }

    fn check(&self) -> String {
        let eng = &self.control.eng;
        let probe = crate::web::system::Probe::default();
        probe.sample(eng.store.path().parent().unwrap_or(std::path::Path::new(".")));
        let h = view::health(eng, &probe.read());
        let mut lines = vec![];
        for x in h["items"].as_array().into_iter().flatten() {
            let mark = match x["state"].as_str() {
                Some("ok") => "✅",
                Some("warn") => "⚠️",
                _ => "❌",
            };
            lines.push(format!("{mark} {}：{}", x["name"].as_str().unwrap_or(""), brief(x["text"].as_str().unwrap_or(""), 120)));
        }
        let odd = view::abnormal(eng);
        for x in &odd {
            lines.push(format!("⚠️ {} 第 {} 档：{}", x["name"].as_str().unwrap_or(""), x["level"], x["why"].as_str().unwrap_or("")));
        }
        if let Some((at, e)) = &eng.latest.lock().error {
            lines.push(format!("最近的问题 {}：{e}", hms(*at)));
        }
        lines.join("\n")
    }

    fn orders(&self) -> String {
        let eng = &self.control.eng;
        let now = eng.now();
        let st = eng.lock();
        let rows: Vec<_> = st.book.active().take(15).map(|x| x.1.clone()).collect();
        let total = st.book.active_count();
        drop(st);
        if rows.is_empty() {
            return "现在没有挂单。".into();
        }
        let list = rows
            .iter()
            .map(|p| {
                let legs = p
                    .legs()
                    .map(|(s, l)| {
                        format!(
                            "{}{}",
                            s.word(),
                            if l.filled.is_zero() { l.state.word().to_string() } else { format!("成交 {}", l.filled) }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("、");
                format!("{} 第 {} 档 {}¢×{}：{legs}，{}后撤", p.name, p.level_no(), p.price, p.shares, span((p.cancel_ms - now) / 1000))
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("挂着 {total} 档，最近的：\n{list}")
    }

    fn fills(&self) -> String {
        let v = view::orders(&self.control.eng, "filled", "", "", 0);
        let rows: Vec<String> = v["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .take(15)
            .map(|r| {
                let f = |s: &str| r[s]["filled"].as_str().unwrap_or("0").to_string();
                let end = r["pnl"]
                    .as_str()
                    .map_or("等结算".to_string(), |p| format!("{} {}", r["result"].as_str().unwrap_or(""), signed_text(p)));
                format!(
                    "{} 第 {} 档 {}¢：涨 {} 跌 {}，{end}",
                    r["name"].as_str().unwrap_or(""),
                    r["level"],
                    r["price"].as_str().unwrap_or(""),
                    f("up"),
                    f("down")
                )
            })
            .collect();
        if rows.is_empty() {
            "还没有成交。".into()
        } else {
            format!("最近成交：\n{}", rows.join("\n"))
        }
    }

    async fn lab(&self) -> String {
        let eng = self.control.eng.clone();
        let work = move || crate::lab::view::text(Some(&eng), &eng.live().config.lab.db, eng.now());
        tokio::task::spawn_blocking(work).await.unwrap_or_else(|_| "模拟的成绩没算出来".into())
    }

    async fn pnl(&self) -> String {
        let eng = &self.control.eng;
        let now = eng.now();
        let day = |back: i64| beijing(now).date.add(-back as i32).to_string();
        let rows = match review::rows_between(eng, &day(29), &day(0)).await {
            Ok(r) => r,
            Err(e) => return format!("历史记录没读出来：{e}"),
        };
        let sum = |first: String, last: String| review::build(&rows, &Archived::new(), &Filter { first, last, ..Default::default() }).total;
        let line = |name: &str, l: review::Line| {
            format!("{name}：{}（{} 场成交，赢 {} 输 {}，返佣预估 ${:.2}）", dollars(l.pnl), l.filled_windows, l.wins, l.losses, l.rebate)
        };
        let cards = eng.lock().book.day_pnl_by_card(&day(0));
        let mut out = [
            line("今天", sum(day(0), day(0))),
            line("昨天", sum(day(1), day(1))),
            line("近 7 天", sum(day(6), day(0))),
            line("近 30 天", sum(day(29), day(0))),
        ]
        .join("\n");
        if !cards.is_empty() {
            out += &format!(
                "\n今天各市场（按结算时间）：{}",
                cards.iter().map(|(k, v)| format!("{} {}", view::card_name(k), usd_signed(*v))).collect::<Vec<_>>().join("，")
            );
        }
        out
    }

    fn risk(&self) -> String {
        let eng = &self.control.eng;
        let live = eng.live();
        let c = &live.config;
        let line = |v: Usd| if v.is_zero() { "不设".to_string() } else { usd_short(v) };
        let st = eng.lock();
        let stops: Vec<String> = st.gate.cards.keys().map(|k| view::card_name(k)).collect();
        let holds: Vec<String> = st.gate.holds.values().cloned().collect();
        format!(
            "今日已结算 {}\n预挂当日止损线 {}{}\n账户停机线 {}{}\n单卡止损线 {}{}\n资金上限 {}，已预留 ${}\n单笔上限 {}{}",
            usd_signed(st.book.day_pnl(&beijing_day(eng.now()))),
            line(c.preopen_max_daily_loss),
            if st.gate.loss.is_some() { "（今天已触发）" } else { "" },
            line(c.max_daily_loss),
            if st.gate.kill.is_some() { "（今天已触发）" } else { "" },
            line(c.card_max_daily_loss),
            if stops.is_empty() { String::new() } else { format!("（今天停了：{}）", stops.join("、")) },
            line(c.preopen.max_open),
            st.book.reserved(),
            line(c.max_order),
            if holds.is_empty() { String::new() } else { format!("\n暂停的股票卡：{}", holds.join("；")) }
        )
    }

    fn latency(&self) -> String {
        let m = &self.control.eng.metrics;
        [
            Stage::Publish,
            Stage::LocalPlace,
            Stage::Sign,
            Stage::Persist,
            Stage::PlaceAnswer,
            Stage::SeenToPlaced,
            Stage::CancelTimer,
            Stage::CancelDrift,
            Stage::CancelAnswer,
        ]
        .iter()
        .map(|s| {
            let x = m.summary(*s);
            if x.count == 0 {
                format!("{}：还没有样本", s.label())
            } else {
                format!("{}：中位 {:.2}，P99 {:.2}，最大 {:.2} 毫秒（{} 次）", s.label(), x.p50, x.p99, x.max, x.count)
            }
        })
        .chain(std::iter::once(Count::ALL.map(|c| format!("{} {}", c.label(), m.counted(c))).join("，")))
        .collect::<Vec<_>>()
        .join("\n")
    }

    fn limits(&self) -> String {
        let mut out = vec![];
        for (i, k) in self.control.eng.api.keys().iter().enumerate() {
            let b = &k.budget;
            for s in b.status() {
                let left = s.limit.map_or(String::new(), |l| format!("，这一分钟剩 {}/{l}", s.left.unwrap_or(0)));
                let cool = if s.cooling_s > 0.0 { format!("，冷却 {:.0} 秒", s.cooling_s) } else { String::new() };
                out.push(format!("Key {} {}：最近一分钟 {} 次，节拍 {:.0}{left}{cool}", i + 1, s.name, s.last_minute, s.pace));
            }
            out.push(format!("被限流 {} 次", b.refusals()));
        }
        out.join("\n")
    }

    fn queue(&self) -> String {
        let eng = &self.control.eng;
        let mut rows: Vec<_> =
            eng.lock().book.iter().filter(|(_, p)| p.fresh && p.level == 0 && p.queue.is_some()).map(|x| x.1.clone()).collect();
        rows.sort_by_key(|p| std::cmp::Reverse(p.start_ms));
        if rows.is_empty() {
            return "还没有读到新场次的排队位置。".into();
        }
        let side = |q: &Value, s: &str| {
            let n = |k: &str| q[s][k].as_f64().unwrap_or(0.0);
            format!("前面同价 {:.0} 份、更高价 {:.0} 份", n("same"), n("better"))
        };
        rows.iter()
            .take(8)
            .map(|p| {
                let q = p.queue.clone().unwrap_or(Value::Null);
                match q.get("error").and_then(Value::as_str) {
                    Some(e) => format!("{}：盘口没读到（{e}）", p.name),
                    None => format!("{}：涨 {}；跌 {}", p.name, side(&q, "up"), side(&q, "down")),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn missing(&self) -> String {
        let list = view::unplaced(&self.control.eng);
        if list.is_empty() {
            return "已发布、该挂的都挂上了。".into();
        }
        let shown = list.iter().take(15).map(|x| format!("{}：缺 {} 档，{}", x.name, x.levels, x.why)).collect::<Vec<_>>().join("\n");
        format!("已发布没挂 {} 场：\n{shown}", list.len())
    }

    // --- 轮询 -------------------------------------------------------------------------------------------------

    async fn on_update(self: &Arc<Self>, u: &Value) {
        if let Some(m) = u.get("message") {
            let from = m.pointer("/from/id").and_then(Value::as_i64).unwrap_or(0);
            let chat = m.pointer("/chat/id").and_then(Value::as_i64).unwrap_or(0);
            if from != self.admin || chat != self.admin {
                tracing::warn!("Telegram：忽略不是管理员发来的消息（{from}）");
                return;
            }
            if let Some(text) = m.get("text").and_then(Value::as_str) {
                self.answer(self.run_command(text).await).await;
            }
        } else if let Some(q) = u.get("callback_query") {
            let id = q.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let from = q.pointer("/from/id").and_then(Value::as_i64).unwrap_or(0);
            let data = q.get("data").and_then(Value::as_str).unwrap_or("").to_string();
            if from != self.admin {
                return;
            }
            let (yes, key) = data.split_once(':').map_or((false, ""), |(a, b)| (a == "y", b));
            let found = self.asks.lock().remove(key).filter(|a| a.0 > self.control.eng.now());
            let word = match (&found, yes) {
                (None, _) => "已过期，请重新发命令",
                (_, false) => "已取消",
                _ => "正在执行",
            };
            let _ = self.call("answerCallbackQuery", json!({"callback_query_id": id, "text": word}), 10).await;
            // 按钮用过就收掉，免得再点
            if let (Some(chat), Some(msg)) = (q.pointer("/message/chat/id"), q.pointer("/message/message_id")) {
                let _ = self.call("editMessageReplyMarkup", json!({"chat_id": chat, "message_id": msg}), 10).await;
            }
            match found {
                Some((_, act)) if yes => {
                    // 撤单要等一会儿：放到后台，不挡后面的命令
                    let me = self.clone();
                    let on = tokio::runtime::Handle::current();
                    self.control.eng.spawn(&on, "Telegram 操作", async move {
                        let text = me.perform(act).await;
                        me.say(&text, None).await;
                    });
                }
                Some(_) => {}
                None => {
                    self.say(word, None).await;
                }
            }
        }
    }

    async fn poll(self: Arc<Self>) {
        let eng = self.control.eng.clone();
        let mut offset = 0i64;
        // 停机期间积压的命令不执行：过时的“恢复”“撤单”可能不是现在想要的
        if let Ok(v) = self.call("getUpdates", json!({"offset": -1, "timeout": 0}), 15).await {
            offset = v.as_array().and_then(|a| a.last()).and_then(|u| u.get("update_id")).and_then(Value::as_i64).map_or(0, |n| n + 1);
        }
        while !eng.stopping() {
            let ask = self.call(
                "getUpdates",
                json!({"offset": offset, "timeout": POLL_S, "allowed_updates": ["message", "callback_query"]}),
                POLL_S + 10,
            );
            let got = tokio::select! {
                r = ask => r,
                _ = eng.stopped() => return,
            };
            match got {
                Ok(v) => {
                    for u in v.as_array().into_iter().flatten() {
                        offset = offset.max(u.get("update_id").and_then(Value::as_i64).unwrap_or(0) + 1);
                        self.on_update(u).await;
                    }
                }
                Err((409, ..)) => {
                    // 同一个 Bot 正被别的程序（多半是旧机器人）用着：让给它，绝不来回抢
                    eng.notes.tell("telegram:conflict", "⚠️ 这个 Telegram Bot 正被另一个程序使用（多半是旧机器人），已停止接收命令。请给本程序单独建一个 Bot，换好 TELEGRAM_BOT_TOKEN 后重启。");
                    return;
                }
                Err((401 | 404, why, _)) => {
                    eng.notes.tell("telegram:token", format!("⚠️ Telegram 不认这个 Token（{why}），命令和提醒都用不了；控制台照常。"));
                    return;
                }
                Err((status, why, after)) => {
                    tracing::warn!("Telegram 轮询（{status}）：{why}");
                    eng.ring_or(&eng.bells.never, (after.clamp(2, 60) * 1000) as i64).await;
                }
            }
        }
    }

    async fn relay(self: Arc<Self>, mut inbox: mpsc::Receiver<String>) {
        let eng = self.control.eng.clone();
        loop {
            let first = tokio::select! {
                t = inbox.recv() => match t { Some(t) => t, None => return },
                _ = eng.stopped() => return,
            };
            // 一起来的合成一条，免得刷屏
            let mut text = first;
            tokio::time::sleep(Duration::from_millis(300)).await;
            while let Ok(more) = inbox.try_recv() {
                if text.chars().count() + more.chars().count() > TEXT_MAX {
                    self.say(&text, None).await;
                    text = more;
                } else {
                    text += "\n\n";
                    text += &more;
                }
            }
            self.say(&text, None).await;
        }
    }

    /// 收命令和发提醒，直到程序停止。
    pub async fn run(self: Arc<Self>, inbox: mpsc::Receiver<String>) {
        let eng = self.control.eng.clone();
        let hello = format!("✅ 预挂机器人已启动 {}\n{}", stamp(eng.now(), true), self.status());
        let me = self.clone();
        let greet = async move {
            me.say(&hello, None).await;
        };
        tokio::join!(greet, self.clone().poll(), self.relay(inbox));
    }
}

fn dollars(x: f64) -> String {
    if x < 0.0 {
        format!("-${:.2}", -x)
    } else {
        format!("+${x:.2}")
    }
}

fn signed_text(x: &str) -> String {
    match x.strip_prefix('-') {
        Some(v) => format!("-${v}"),
        None => format!("+${x}"),
    }
}
