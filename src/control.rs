//! 人工操作的唯一入口：改设置、暂停、恢复、撤单、紧急停止、交接确认。控制台和 Telegram 都走这里。
//!
//! 改设置先整体校验、算清影响，保存成功后才生效；每次操作都记下谁在什么时候做了什么。

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::cancel::sweep::Outcome;
use crate::config::{keys, Config, Env, LiveMode};
use crate::engine::{Adopting, Engine, State};
use crate::network::pacer::Limits;
use crate::order::book::Rid;
use crate::order::pair::Phase;
use crate::recovery::{adopt, impact, Impact};
use crate::risk::{Pause, Stranger};
use crate::settlement::redeem;
use crate::util::text::brief;

pub const SAVED: &str = "control_env";
const LOG: &str = "control_log";

/// 改设置：值为 None = 去掉保存的值，回到部署变量或默认值。
pub type Changes = BTreeMap<String, Option<String>>;

#[derive(Clone, Debug, Serialize)]
pub struct Act {
    pub at: i64,
    pub who: String,
    pub what: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Changed {
    pub key: String,
    pub label: String,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Preview {
    pub changed: Vec<Changed>,
    pub impact: Impact,
    pub warnings: Vec<String>,
}

pub struct Control {
    pub eng: Arc<Engine>,
    /// 部署时的变量（配置文件），控制台保存的值盖在它上面。
    base: Env,
    saved: Mutex<Env>,
    log: Mutex<VecDeque<Act>>,
    one: tokio::sync::Mutex<()>,
}

/// 接口限额设置。
pub fn limits_of(c: &Config) -> Limits {
    let p = &c.preopen;
    let base = if c.preopen_rate_per_min > 0 { c.preopen_rate_per_min } else { c.rate_per_min };
    Limits { trading: p.app_trading, general: p.app_general, auto: p.app_auto, base, others: c.app_other_keys }
}

/// 部署变量盖上控制台保存的值；只认设置表里有的键。
pub fn merged(base: &Env, saved: &Env) -> Env {
    let mut env = base.clone();
    for (k, v) in saved {
        if keys::find(k).is_some() {
            env.insert(k.clone(), v.clone());
        }
    }
    env
}

pub fn saved_env(v: Option<&Value>) -> Env {
    v.and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default()
}

impl Control {
    pub fn new(eng: Arc<Engine>, base: Env, saved: Env, log: Option<&Value>) -> Arc<Control> {
        let acts = log.and_then(Value::as_array).into_iter().flatten().filter_map(|a| {
            Some(Act { at: a.get("at")?.as_i64()?, who: a.get("who")?.as_str()?.into(), what: a.get("what")?.as_str()?.into() })
        });
        Arc::new(Control { eng, base, saved: Mutex::new(saved), log: Mutex::new(acts.collect()), one: Default::default() })
    }

    pub fn saved(&self) -> Env {
        self.saved.lock().clone()
    }

    pub fn acts(&self) -> Vec<Act> {
        self.log.lock().iter().rev().cloned().collect()
    }

    fn note(&self, who: &str, what: impl Into<String>) {
        let act = Act { at: self.eng.now(), who: who.into(), what: brief(&what.into(), 300) };
        tracing::info!("人工操作（{}）：{}", act.who, act.what);
        let mut l = self.log.lock();
        l.push_back(act);
        while l.len() > 300 {
            l.pop_front();
        }
        self.eng.store.set(LOG, Some(&json!(l.iter().collect::<Vec<_>>())));
    }

    // --- 设置 ---------------------------------------------------------------------------------------------------

    fn plan(&self, changes: &Changes) -> Result<(Env, Config, Preview), String> {
        let live = self.eng.live();
        let mut saved = self.saved();
        for (k, v) in changes {
            let Some(s) = keys::find(k) else {
                return Err(format!("没有“{k}”这个设置，或者它只能在服务器的配置文件里改"));
            };
            match v {
                None => drop(saved.remove(k)),
                Some(v) if v.len() > 4000 || v.contains(['\n', '\0']) => return Err(format!("{}：值太长或带换行", s.label)),
                Some(v) => drop(saved.insert(k.clone(), v.trim().to_string())),
            }
        }
        let config = Config::from_env(&merged(&self.base, &saved))?;
        if !config.lab_error.is_empty() && changes.keys().any(|k| k.starts_with("LAB")) {
            return Err(config.lab_error);
        }
        let changed: Vec<Changed> = keys::all()
            .iter()
            .filter_map(|s| {
                let (before, after) = (keys::value_of(&live.config, &s.key), keys::value_of(&config, &s.key));
                (before != after).then(|| Changed { key: s.key.clone(), label: s.label.clone(), before, after })
            })
            .collect();
        let mut warnings = vec![];
        if live.config.live_mode != LiveMode::On && config.live_mode == LiveMode::On && !config.dry_run {
            let trouble = config.live_problem(self.eng.wallet.maker_text());
            warnings.push(if trouble.is_empty() {
                "保存后开始用真实资金下单".into()
            } else {
                format!("保存后仍不会下单：{trouble}")
            });
        }
        let (old, new) = (&live.config.lab, &config.lab);
        if old.on && new.on && old.rules != new.rules {
            warnings.push("三组模拟会结束这一轮、重新开始记：规则变了，前后不能放在一起比。还没开场的模拟单作废".into());
        } else if !old.on && new.on {
            warnings.push("开始模拟：只读公开行情和成交，不发真实订单。读取会占一点接口额度，排在预挂后面".into());
        }
        let impact = impact(&self.eng, &config);
        if impact.withdraw.1 > 0 {
            warnings.push(format!("会撤掉 {} 档、{} 张挂单再按新设置报价，这些单会失去排队位置", impact.withdraw.0, impact.withdraw.1));
        }
        if impact.stay.1 > 0 {
            warnings.push(format!("{} 档已挂的单和新设置不同，按“已挂的保持原样”留着，新设置只对之后挂的生效", impact.stay.0));
        }
        Ok((saved, config, Preview { changed, impact, warnings }))
    }

    /// 改之前看看：哪些值会变、影响多少挂单。不改动任何东西。
    pub fn preview(&self, changes: &Changes) -> Result<Preview, String> {
        self.plan(changes).map(|x| x.2)
    }

    /// 校验、保存、生效。保存不了就不生效。
    pub async fn apply(&self, changes: &Changes, who: &str) -> Result<Preview, String> {
        let _one = self.one.lock().await;
        let (saved, config, preview) = self.plan(changes)?;
        let eng = &self.eng;
        if eng.store.is_failing() {
            return Err("账本写不进，设置保存不了；磁盘恢复后再改".into());
        }
        eng.store.set(SAVED, Some(&json!(saved)));
        if let Err(e) = eng.store.flush().await.unwrap_or_else(|_| Err("写入线程已停止".into())) {
            // 没写成的改动会留着重试：换回旧的，否则磁盘一恢复就悄悄存进去，下次重启突然生效
            eng.store.set(SAVED, Some(&json!(self.saved())));
            return Err(format!("设置没保存成功，没有生效：{e}"));
        }
        *self.saved.lock() = saved;
        for k in eng.api.keys() {
            k.budget.set_limits(limits_of(&config));
        }
        let enabled = config.preopen.enabled;
        let adopting = Adopting::begin(eng);
        let (_, changed) = eng.set_live(config);
        eng.lock().gate.winding = !enabled;
        if eng.closed.is_empty() {
            if changed {
                eng.queue.clear();
                eng.disc.reset_verdicts();
                adopt(eng);
            }
            eng.check_stops();
        }
        drop(adopting);
        for b in [&eng.bells.cancel, &eng.bells.scan, &eng.bells.place, &eng.bells.account, &eng.bells.watch, &eng.bells.lab] {
            b.notify_one();
        }
        if !preview.changed.is_empty() {
            let list = preview.changed.iter().map(|c| format!("{} {} → {}", c.label, c.before, c.after)).collect::<Vec<_>>().join("；");
            self.note(who, format!("改设置：{list}"));
        }
        Ok(preview)
    }

    // --- 暂停、恢复、撤单 -------------------------------------------------------------------------------------

    /// 账户没有打开时，动不了任何一张单。
    fn shut(&self) -> Result<(), String> {
        if self.eng.closed.is_empty() {
            Ok(())
        } else {
            Err(self.eng.closed_words())
        }
    }

    async fn pause_with(&self, who: &str, emergency: bool) -> String {
        let eng = &self.eng;
        let pause = Pause { why: format!("{who}操作"), at: eng.now(), emergency };
        if let Err(why) = self.shut() {
            // 记下来：账户打开之后也不会接着挂
            eng.lock().gate.paused = Some(pause.clone());
            eng.store.set("paused", Some(&pause.to_json()));
            self.note(who, if emergency { "紧急停止" } else { "暂停预挂" });
            return format!("⚠️ 但一张单都没撤。{why}");
        }
        // 记下暂停和选出要撤的在同一次加锁里：撤单循环不会同时再撤一遍
        let mut flying: Vec<Rid> = vec![];
        let set = |st: &mut State| {
            st.gate.paused = Some(pause.clone());
            eng.store.set("paused", Some(&pause.to_json()));
            // 没关闭的都算：挂着的、撤单中的
            let rows: Vec<Rid> = st.book.working().filter(|(_, p)| p.phase != Phase::Closed).map(|x| x.0).collect();
            flying = rows.iter().copied().filter(|id| st.placing.contains(id)).collect();
            rows
        };
        let reason = if emergency { "紧急停止" } else { "人工暂停" };
        let sent = eng.withdraw_from(set, reason, true, Some(Duration::from_secs(25)));
        eng.queue.clear();
        self.note(who, if emergency { "紧急停止" } else { "暂停预挂" });
        let out = sent.await;
        let late = self.landed(&flying).await;
        let told = eng.store.flush().await.unwrap_or_else(|_| Err("写入线程已停止".into()));
        let mut text = self.removal_words(&out);
        if late > 0 {
            text += &format!("，按下时正在路上的 {late} 张也撤了");
        }
        if let Err(e) = told {
            text += &format!("。⚠️ 暂停没写进账本（{e}）：这次运行一直有效，但现在重启会恢复挂单");
        }
        text
    }

    /// 按下那一刻请求已经发出、应答还没回来的：下单那一路收到应答就撤。等它们撤完再回话，最多三秒。
    /// 返回其中挂上过、现在已经不在盘口的张数。
    async fn landed(&self, rows: &[Rid]) -> usize {
        let until = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let (now, mut busy, mut gone) = (self.eng.now(), false, 0);
            {
                let st = self.eng.lock();
                for p in rows.iter().filter_map(|id| st.book.get(*id).map(|p| (id, p))) {
                    let left = p.1.resting(now);
                    busy |= st.placing.contains(p.0) || left > 0;
                    gone += p.1.legs().filter(|(_, l)| !l.id.is_empty()).count().saturating_sub(left);
                }
            }
            if !busy || std::time::Instant::now() >= until {
                return gone;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 撤单结果的说法：撤了几张、没撤成几张、结果未知几张。
    fn removal_words(&self, out: &Outcome) -> String {
        let mut parts = vec![format!("撤掉 {} 张", out.removed.len())];
        if !out.noop.is_empty() {
            parts.push(format!("{} 张已不在盘口（成交或到期）", out.noop.len()));
        }
        if out.missed() > 0 {
            let why = out.errors.last().map(|e| format!("：{e}")).unwrap_or_default();
            parts.push(format!("⚠️ {} 张没撤成（{}），自动接着撤", out.missed(), why.trim_start_matches('：')));
        }
        if !out.unanswered.is_empty() {
            parts.push(format!("⚠️ {} 张结果未知（应答里没有它们），自动接着撤", out.unanswered.len()));
        }
        let (unknown, sending) = self.eng.unknown_orders();
        if sending > 0 {
            parts.push(format!("{sending} 张正在发送或排队，排队的不再发，发出去的应答一到就撤"));
        }
        if unknown > 0 {
            parts.push(format!("⚠️ 另有 {unknown} 张下单结果未知、没有订单号的，按哈希接着核对"));
        }
        parts.join("，")
    }

    /// 暂停：撤掉全部挂单，不挂新的；已成交的照常结算。重启后仍然暂停。
    pub async fn pause(&self, who: &str) -> String {
        format!("已暂停，{}", self.pause_with(who, false).await)
    }

    /// 紧急停止：和暂停一样撤单停挂，另外停掉自动领取，恢复时要再确认一次。
    pub async fn emergency(&self, who: &str) -> String {
        let text = self.pause_with(who, true).await;
        self.eng.notes.tell_every("kill:manual", 0, format!("🛑 紧急停止（{who}）：{text}"));
        format!("已紧急停止，{text}")
    }

    /// 恢复挂单。紧急停止、账户停机要明确确认（`confirm`），免得顺手点掉。
    pub fn resume(&self, who: &str, confirm: bool) -> Result<String, String> {
        self.shut()?;
        let eng = &self.eng;
        let mut lifted = vec![];
        {
            let mut st = eng.lock();
            // 亏损还在停机线以下：按钮解除不了，说清楚怎么办
            let (line, today) = (eng.live().config.max_daily_loss, crate::util::time::beijing_day(eng.now()));
            let over = !line.is_zero() && st.book.day_pnl(&today) <= -line;
            let emergency = st.gate.paused.as_ref().is_some_and(|p| p.emergency);
            if (emergency || st.gate.kill.is_some()) && !confirm {
                let what = if emergency { "紧急停止" } else { "账户日亏损停机" };
                return Err(format!("现在是{what}状态，恢复需要再确认一次"));
            }
            if st.gate.paused.take().is_some() {
                lifted.push(if emergency { "紧急停止" } else { "暂停" });
            }
            if over && lifted.is_empty() {
                drop(st);
                return Err(eng.blocked().unwrap_or_default());
            }
            if !over && st.gate.kill.take().is_some() {
                lifted.push("账户日亏损停机");
            }
            // 和内存一起改：另一个人同时按暂停时，不会内存是暂停、磁盘是没暂停
            eng.store.set("paused", Some(&json!(false)));
            if !over {
                eng.store.set("killed", Some(&json!({})));
            }
        }
        eng.check_stops();
        for b in [&eng.bells.scan, &eng.bells.place, &eng.bells.account] {
            b.notify_one();
        }
        self.note(who, format!("恢复预挂（解除{}）", if lifted.is_empty() { "：没有在暂停".into() } else { lifted.join("、") }));
        Ok(match eng.blocked() {
            None => "已恢复，撤掉的场次会按现在的设置重新挂".into(),
            Some(why) => format!("人工暂停已解除，但还不会挂单：{why}"),
        })
    }

    /// 撤掉一部分挂单，不改变暂停状态（还没到截止时间的会按设置重新挂）。
    pub async fn cancel(&self, who: &str, pick: Pick) -> String {
        if let Err(why) = self.shut() {
            return why;
        }
        let eng = &self.eng;
        let rows: Vec<Rid> = {
            let st = eng.lock();
            st.book.working().filter(|(_, p)| p.phase != Phase::Closed && pick.takes(&p.window, &p.key, &p.slug)).map(|x| x.0).collect()
        };
        if rows.is_empty() {
            return "没有可撤的挂单".into();
        }
        self.note(who, format!("撤单：{}（{} 档）", pick.words(), rows.len()));
        let out = eng.withdraw(rows, "人工撤单", true, Some(Duration::from_secs(25))).await;
        self.removal_words(&out)
    }

    /// 领取已结算的持仓。
    pub async fn redeem(&self, who: &str) -> Result<redeem::Summary, String> {
        self.shut()?;
        self.note(who, "手动领取");
        redeem::round(&self.eng, true).await
    }

    /// 处理账本里没有的预挂单：`remove` = 撤掉它们，否则只是不再拦着新挂。
    pub async fn settle_foreign(&self, who: &str, remove: bool) -> Result<String, String> {
        self.shut()?;
        let eng = &self.eng;
        let list: Vec<Stranger> = eng.lock().gate.snap.strangers.iter().filter(|s| s.ours).cloned().collect();
        if list.is_empty() {
            eng.lock().gate.handover.clear();
            return Ok("账户上没有账本之外的预挂单".into());
        }
        self.note(who, format!("交接：{} 张账本外的预挂单{}", list.len(), if remove { "撤掉" } else { "确认忽略" }));
        let text = if remove {
            let out = crate::account::remove_strangers(eng, &list).await;
            if out.missed() + out.unanswered.len() > 0 {
                return Err(format!("{}；还有没撤掉的，稍后再点一次", self.removal_words(&out)));
            }
            self.removal_words(&out)
        } else {
            let mut st = eng.lock();
            st.gate.foreign_ok.extend(list.iter().map(|s| s.id.clone()));
            let ids: Vec<String> = st.gate.foreign_ok.iter().take(20_000).cloned().collect();
            drop(st);
            eng.store.set("handover_ok", Some(&json!(ids)));
            format!("已确认：这 {} 张单不再拦着新挂（本程序不会动它们）", list.len())
        };
        eng.lock().gate.handover.clear();
        eng.bells.account.notify_one();
        eng.bells.place.notify_one();
        Ok(text)
    }
}

/// 撤哪些。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    All,
    Card(String),
    Window(String),
    Record(String),
}

impl Pick {
    fn takes(&self, window: &str, key: &str, slug: &str) -> bool {
        match self {
            Pick::All => true,
            Pick::Card(k) => k == key,
            Pick::Window(w) => w == window,
            Pick::Record(s) => s == slug,
        }
    }
    fn words(&self) -> String {
        match self {
            Pick::All => "全部".into(),
            Pick::Card(k) => format!("{k} 卡"),
            Pick::Window(w) => format!("场次 {w}"),
            Pick::Record(s) => format!("一档 {s}"),
        }
    }
}
