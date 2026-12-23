//! 给控制台和 Telegram 的状态数据。只读：先快速取出引用，再在锁外整理。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};

use crate::config::{Config, LiveMode, US_SESSIONS};
use crate::engine::Engine;
use crate::market::cards::{Group, CARDS};
use crate::market::rules::{on_weekend, weekend_words};
use crate::market::CardId;
use crate::metrics::{Count, Stage};
use crate::order::book::{open_part, traded_part};
use crate::order::pair::{level_key, LegState, Pair, Phase};
use crate::order::refusal::{refusal_words, refused_pair, refused_retry_due, MAX_ATTEMPTS};
use crate::review::{rebate, row};
use crate::util::num::{Shares, Usd};
use crate::util::time::{beijing_day, day_end_ms, day_start_ms};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 现在的状态，一个词和一句话。
#[derive(Clone, Debug, Serialize)]
pub struct Mode {
    /// dry / live / off
    pub kind: &'static str,
    /// ok / hold / stop
    pub level: &'static str,
    pub word: String,
    /// 不挂新单的原因；空 = 正在正常挂。
    pub why: String,
    pub paused: bool,
    pub emergency: bool,
    /// 要人工确认才能恢复。
    pub confirm: bool,
}

pub fn mode(eng: &Engine) -> Mode {
    let live = eng.live();
    let c = &live.config;
    let st = eng.lock();
    let (withdraw, hold) = eng.judge(&st, &live, |j| (j.withdrawing(), j.hold()));
    let paused = st.gate.paused.clone();
    let kind = if c.dry_run {
        "dry"
    } else if c.live_mode == LiveMode::On && live.trouble.is_empty() {
        "live"
    } else {
        "off"
    };
    let shut = !eng.closed.is_empty();
    let (level, word) = match (&withdraw, &hold) {
        _ if shut => ("stop", "账户没有打开"),
        (Some(_), _) if st.gate.winding => ("stop", "预挂已关闭"),
        (Some(_), _) if paused.as_ref().is_some_and(|p| p.emergency) => ("stop", "紧急停止"),
        (Some(_), _) if paused.is_some() => ("stop", "已暂停"),
        (Some(_), _) => ("stop", "已停止挂单"),
        (None, Some(_)) => ("hold", "暂不新挂"),
        (None, None) => ("ok", "正常运行"),
    };
    Mode {
        kind,
        level,
        word: word.into(),
        why: if shut { eng.closed.clone() } else { withdraw.or(hold).unwrap_or_default() },
        paused: paused.is_some(),
        emergency: paused.as_ref().is_some_and(|p| p.emergency),
        confirm: paused.as_ref().is_some_and(|p| p.emergency) || st.gate.kill.is_some(),
    }
}

/// 已发布、还有档没挂的场次和原因。
#[derive(Clone, Debug, Serialize)]
pub struct Unplaced {
    pub window: String,
    pub name: String,
    pub card: String,
    pub start: i64,
    pub levels: usize,
    pub why: String,
}

pub fn unplaced(eng: &Engine) -> Vec<Unplaced> {
    let live = eng.live();
    let s = &live.config.preopen;
    let now = eng.now();
    let skipped: HashMap<String, String> = eng.disc.skipped().into_iter().map(|(k, _, why)| (k, why)).collect();
    let hold = eng.hold().unwrap_or_default();
    let mut out = vec![];
    // 是不是已经在排队，要等放开账本的锁再问队列
    let mut queued: Vec<(usize, String)> = vec![];
    for part in eng.disc.windows(eng, &live).chunks(64) {
        let listed: Vec<bool> = part.iter().map(|(c, start)| *start <= eng.disc.listed(*c)).collect();
        let mut st = eng.lock();
        for ((card, start), listed) in part.iter().zip(listed) {
            if !listed {
                continue;
            }
            let slug = card.get().slug_of(*start);
            let mut add = |levels: usize, why: String| {
                out.push(Unplaced {
                    window: slug.clone(),
                    name: card.get().window_name(*start),
                    card: card.get().key.into(),
                    start: *start,
                    levels,
                    why,
                })
            };
            if st.gate.card_stopped(*card, *start) {
                add(s.levels_for(*card).len(), eng.judge(&st, &live, |j| j.card_stop_text(*card)));
                continue;
            }
            if let Some(why) = st.gate.card_held(*card, *start, now) {
                let why = why.to_string();
                add(s.levels_for(*card).len(), why);
                continue;
            }
            if st.frozen_window(&slug) {
                continue; // 按旧档位表保持原样：不算没挂
            }
            // 不再挂的：失败次数满了、被拒
            let mut blocked = None;
            for i in 0..s.levels_for(*card).len() as u32 {
                let key = level_key(&slug, i);
                if st.book.strikes(&key) >= MAX_ATTEMPTS {
                    blocked = Some(format!("第 {} 档失败满 {MAX_ATTEMPTS} 次，不再挂", i + 1));
                } else if let Some(p) = st.book.at(&key).filter(|p| p.phase != Phase::Active && refused_pair(p) && !p.filled_any()) {
                    let wait = if refused_retry_due(p, now) { "马上重挂" } else { "稍后再试" };
                    blocked = Some(format!("第 {} 档{}，{wait}", i + 1, refusal_words(p)));
                }
            }
            let (wanted, waiting) = st.book.wanted_levels(&slug, *card, *start, s, now, |_| false);
            if let Some(why) = blocked {
                add(wanted.len().max(1), why);
            } else if waiting > 0 && wanted.is_empty() {
                add(waiting as usize, "撤单后等核对成交".into());
            } else if !wanted.is_empty() {
                let why = skipped.get(&slug).cloned().or_else(|| (!hold.is_empty()).then(|| hold.clone()));
                add(wanted.len(), why.unwrap_or_default());
                if out.last().is_some_and(|x| x.why.is_empty()) {
                    queued.push((out.len() - 1, wanted[0].0.clone()));
                }
            }
        }
    }
    for (i, key) in queued {
        out[i].why = eng.queue.why(&key).unwrap_or_else(|| "等下一轮补挂".into());
    }
    out
}

/// 有问题的单：结果未知、撤单后很久没结清。
pub fn abnormal(eng: &Engine) -> Vec<Value> {
    let now = eng.now();
    let rows = eng.pick_working(|_, _, p| (p.stuck(now) || p.legs().any(|(_, l)| l.state == LegState::Unknown)).then(|| p.clone()));
    rows.iter()
        .take(50)
        .map(|p| {
            let why = if p.stuck(now) { "撤单后很久没结清" } else { "下单结果未知，按哈希核对中" };
            json!({"slug": &*p.slug, "name": p.name, "level": p.level_no(), "why": why, "start": p.start_ms,
                   "states": p.legs().map(|(s, l)| format!("{} {}", s.word(), l.state.word())).collect::<Vec<_>>()})
        })
        .collect()
}

pub fn overview(eng: &Engine, system: &super::system::System) -> Value {
    let now = eng.now();
    let live = eng.live();
    let today = beijing_day(now);
    let (from, to) = (day_start_ms(&today), day_end_ms(&today));
    let (mut open, mut resting, mut traded) = ((0, Usd::ZERO), 0, (Shares::ZERO, Usd::ZERO));
    eng.pick_working(|_, _, p| {
        let (n, usd) = open_part(p);
        open = (open.0 + n, open.1 + usd);
        resting += p.resting(now);
        None::<()>
    });
    let day_rows = eng.pick_filled(|_, _, p| {
        let (shares, usd) = traded_part(p, from, to);
        traded = (traded.0 + shares, traded.1 + usd);
        (p.accounted_day == today).then(|| p.clone())
    });
    let (reserved, pnl, cards, snap, usable, next_cancel) = {
        let st = eng.lock();
        let b = &st.book;
        (b.reserved(), b.day_pnl(&today), b.day_pnl_by_card(&today), st.gate.snap.clone(), st.gate.usable(), b.next_cancel())
    };
    let back: f64 = day_rows.iter().map(|p| rebate(p)).sum();
    let latest = eng.latest.lock().clone();
    let missing = unplaced(eng);
    let budget = eng.api.main().budget.clone();
    json!({
        "now": now, "version": VERSION, "mode": mode(eng), "started": eng.started_ms, "today": today,
        "account": {
            "address": if eng.closed.is_empty() { eng.wallet.maker_text() } else { "（没有打开）" }, "kind": eng.wallet.kind(), "dry": eng.api.is_dry(), "balance": snap.balance.to_string(), "usable": usable.to_string(),
            "bnb": eng.bnb.lock().map(|(_, b)| b.to_f64_lossy()), "age_s": if snap.at > 0 { Some((now - snap.at) / 1000) } else { None },
            "orders": snap.orders, "reserved_all": snap.reserved.to_string(), "strangers": snap.strangers.len(), "failed": snap.failed,
        },
        "orders": {"open": open.0, "usd": open.1.to_string(), "reserved": reserved.to_string(), "resting": resting, "limit": live.config.preopen.max_open.to_string(), "next_cancel": next_cancel},
        "day": {
            "shares": traded.0.to_string(), "usd": traded.1.to_string(), "pnl": pnl.to_string(), "rebate": back,
            "cards": cards.iter().map(|(k, v)| json!({"key": k, "name": card_name(k), "pnl": v.to_string()})).collect::<Vec<_>>(),
            "line": live.config.preopen_max_daily_loss.to_string(), "cap": live.config.max_daily_loss.to_string(),
        },
        "unplaced": {"count": missing.len(), "rows": missing.iter().take(12).collect::<Vec<_>>()},
        "latest": latest, "queue": eng.queue.status(),
        "limits": budget.status(), "refusals": budget.refusals(),
        "abnormal": abnormal(eng), "system": system, "sweep": eng.sweeps.status(), "notes": eng.notes.recent(8),
        "scan": eng.disc.status(now),
    })
}

pub fn card_name(key: &str) -> String {
    CardId::of_key(key).map_or(key.into(), |c| c.get().tally_name())
}

/// 全部市场卡：开没开、挂了多少、今天盈亏、为什么停。
pub fn markets(eng: &Engine) -> Value {
    let now = eng.now();
    let live = eng.live();
    let c = &live.config;
    let today = beijing_day(now);
    let (mut active, mut pnl): (HashMap<&str, (usize, usize, Option<i64>)>, BTreeMap<String, Usd>) = Default::default();
    for (key, open, start) in
        eng.pick_working(|_, _, p| (p.phase == Phase::Active).then(|| (p.card.map_or("", |c| c.get().key), open_part(p).0, p.start_ms)))
    {
        let e = active.entry(key).or_default();
        *e = (e.0 + 1, e.1 + open, Some(e.2.map_or(start, |x: i64| x.min(start))));
    }
    let (holds, stops) = {
        let st = eng.lock();
        pnl.extend(st.book.day_pnl_by_card(&today));
        (st.gate.holds.clone(), st.gate.cards.clone())
    };
    let missing = unplaced(eng);
    let quotes: HashMap<CardId, crate::risk::halt::Quote> = eng.quotes.all().into_iter().collect();
    let cards: Vec<Value> = CardId::page_order()
        .into_iter()
        .map(|id| {
            let card = id.get();
            let (rows, orders, next) = active.get(card.key).copied().unwrap_or_default();
            let t = c.preopen.timing(id, None);
            let on = c.preopen.markets.contains(id);
            json!({
                "key": card.key, "name": card.label, "short": card.short, "coin": card.coin, "minutes": card.minutes,
                "group": match card.group { Group::Crypto => "加密货币", Group::Us => "美股", Group::Other => "黄金、原油和亚洲股票" },
                "on": on, "records": rows, "orders": orders, "next": next, "pnl": pnl.get(card.key).map(|v| v.to_string()),
                "hold": holds.get(&id), "stopped": stops.get(card.key).filter(|s| s.day == today).map(|s| s.at),
                "listed": eng.disc.listed(id), "missing": missing.iter().filter(|m| m.card == card.key).count(),
                "ladder": c.preopen.levels_for(id).iter().map(|l| format!("{}¢×{}", l.price, l.shares)).collect::<Vec<_>>(),
                "timing": {"cancel": t.cancel_s, "expiry": t.expiry_s, "entry": t.entry_cutoff(), "ahead": t.ahead_min},
                "own": c.preopen.own_of(id).is_some(), "line": c.card_line(id).to_string(), "weekend": crate::market::rules::weekend_ok(&c.preopen, id, next_weekend(now)),
                "quote": quotes.get(&id).map(|q| json!({"last": Usd(q.last).to_string(), "at": q.quoted_ms, "source": q.source})),
            })
        })
        .collect();
    json!({
        "cards": cards, "weekend": {"now": on_weekend(now), "words": weekend_words(&c.preopen), "mode": c.preopen.weekend_mode.spec()},
        "us": US_SESSIONS.iter().enumerate().map(|(i, s)| json!({"name": s.0, "key": s.1, "on": c.preopen.us_hours.has(i)})).collect::<Vec<_>>(),
        "calendar": c.calendar.warning(crate::util::time::beijing(now).date), "quote_error": eng.quotes.error(), "total": CARDS.len(),
    })
}

/// 下一个周六中午：用来说明周末规则。
fn next_weekend(now: i64) -> i64 {
    let at = crate::util::time::beijing(now);
    let ahead = (5 - at.date.weekday() as i64).rem_euclid(7);
    now - now.rem_euclid(crate::util::time::DAY_MS) + ahead * crate::util::time::DAY_MS + 4 * crate::util::time::HOUR_MS
}

/// 挂单列表：分组、筛选、分页。
pub fn orders(eng: &Engine, view: &str, card: &str, find: &str, page: usize) -> Value {
    const SIZE: usize = 60;
    let now = eng.now();
    let mut rows: Vec<Arc<Pair>> = match view {
        "filled" => eng.pick_filled(|_, _, p| Some(p.clone())),
        "all" => eng.pick_all(|_, _, p| Some(p.clone())),
        "closing" => eng.pick_working(|_, _, p| (p.phase != Phase::Active).then(|| p.clone())),
        _ => eng.pick_working(|_, _, p| (p.phase == Phase::Active).then(|| p.clone())),
    };
    rows.retain(|p| {
        (card.is_empty() || p.key == card)
            && (find.is_empty()
                || p.name.contains(find)
                || p.slug.contains(find)
                || p.legs().any(|(_, l)| l.id == find || *l.hash == *find))
    });
    let fill_at = |p: &Pair| p.legs().map(|(_, l)| l.fills_seen.last().map_or(l.fill_ms, |x| x.0)).max().unwrap_or(0);
    match view {
        "filled" => rows.sort_by_key(|p| std::cmp::Reverse(fill_at(p))),
        "all" => rows.sort_by_key(|p| std::cmp::Reverse((p.start_ms, p.level))),
        _ => rows.sort_by_key(|p| (p.start_ms, p.level)),
    }
    let total = rows.len();
    let usd: Usd = rows.iter().map(|p| p.reserved()).sum();
    let kept = eng.lock().kept.len();
    let shown: Vec<Value> = rows.iter().skip(page * SIZE).take(SIZE).map(|p| row(p, now)).collect();
    json!({"total": total, "page": page, "size": SIZE, "usd": usd.to_string(), "rows": shown, "kept": kept})
}

pub fn risk(eng: &Engine) -> Value {
    let live = eng.live();
    let c: &Config = &live.config;
    let now = eng.now();
    let today = beijing_day(now);
    let (allowance, allowance_note) = (eng.allowances.known(), eng.allowances.note()); // 先取：拿着账本的锁时不碰别的锁
    let st = eng.lock();
    let pnl = st.book.day_pnl(&today);
    let by_card: BTreeMap<String, Usd> = st.book.day_pnl_by_card(&today).into_iter().collect();
    let cards: Vec<Value> = CardId::page_order()
        .into_iter()
        .filter(|id| c.preopen.markets.contains(*id) || by_card.contains_key(id.get().key))
        .map(|id| {
            let key = id.get().key;
            json!({"key": key, "name": id.get().tally_name(), "pnl": by_card.get(key).copied().unwrap_or(Usd::ZERO).to_string(), "line": c.card_line(id).to_string(),
                   "stopped": st.gate.cards.get(key).filter(|t| t.day == today).map(|t| t.at), "hold": st.gate.holds.get(&id)})
        })
        .collect();
    let trip = |t: &Option<crate::risk::Trip>| {
        t.as_ref().filter(|t| t.day == today).map(|t| json!({"at": t.at, "line": t.line.to_string(), "pnl": t.pnl.to_string()}))
    };
    json!({
        "pnl": pnl.to_string(), "line": c.preopen_max_daily_loss.to_string(), "loss": trip(&st.gate.loss), "cap": c.max_daily_loss.to_string(), "kill": trip(&st.gate.kill),
        "paused": st.gate.paused.as_ref().map(|p| p.to_json()), "reserved": st.book.reserved().to_string(), "limit": c.preopen.max_open.to_string(),
        "max_order": c.max_order.to_string(), "balance": st.gate.snap.balance.to_string(), "usable": st.gate.usable().to_string(), "balance_cap": c.preopen.balance_cap,
        "cards": cards, "handover": st.gate.handover, "strangers": st.gate.snap.strangers.iter().filter(|s| s.ours).count(),
        "allowance": allowance.iter().map(|(n, at, v)| json!({"name": n, "at": at, "usd": if *v >= Usd::whole(1_000_000) { "不限".to_string() } else { v.to_string() }})).collect::<Vec<_>>(),
        "allowance_note": allowance_note, "not_ready": st.gate.not_ready, "trouble": live.trouble, "safe": c.safe, "dry": c.dry_run,
    })
}

pub fn limits(eng: &Engine) -> Value {
    let keys: Vec<Value> = eng
        .api
        .keys()
        .iter()
        .enumerate()
        .map(|(i, k)| json!({"name": if i == 0 { "主 Key".to_string() } else { format!("备用 Key {i}") }, "source": k.budget.source(), "refusals": k.budget.refusals(), "buckets": k.budget.status()}))
        .collect();
    json!({"keys": keys, "lanes": eng.api.lane_status(), "sweep": eng.sweeps.status(), "batch": eng.sweeps.batch_size(), "signed_in": eng.api.signed_in(), "login_error": eng.api.login_error()})
}

pub fn latency(eng: &Engine) -> Value {
    let m = &eng.metrics;
    let focus = [Stage::CancelDrift, Stage::LocalPlace, Stage::Publish, Stage::SeenToPlaced].map(|s| m.summary(s));
    json!({
        "table": m.table(), "uptime_s": m.uptime().as_secs(), "scan": eng.disc.status(eng.now()),
        "note": "“本地”只算本机计算、排队和落盘；“网络和交易所”是一次往返，单从客户端分不开网络和对方处理；“合计”是两者相加",
        "focus": focus,
        // 耗时说明不了的事：没成的、补发的、没撤掉的
        "counts": Count::ALL.map(|c| json!([c.label(), m.counted(c), c.is_bad()])),
    })
}

/// 系统健康：每一项好坏和原因。
pub fn health(eng: &Engine, system: &super::system::System) -> Value {
    let now = eng.now();
    let live = eng.live();
    let (snap, not_ready, handover) = {
        let st = eng.lock();
        (st.gate.snap.clone(), st.gate.not_ready.clone(), st.gate.handover.clone())
    };
    let mut items: Vec<Value> = vec![];
    let mut add = |name: &str, ok: bool, warn: bool, text: String| {
        items.push(json!({"name": name, "state": if ok { "ok" } else if warn { "warn" } else { "bad" }, "text": text}))
    };
    add(
        "配置",
        live.config.safe.is_empty(),
        false,
        if live.config.safe.is_empty() { "全部变量读通".into() } else { live.config.safe.clone() },
    );
    add(
        "账户",
        not_ready.is_empty(),
        false,
        if not_ready.is_empty() { format!("{} {}", eng.wallet.kind(), eng.wallet.maker_text()) } else { not_ready },
    );
    let fresh = snap.at > 0 && now - snap.at <= snap.stale_ms();
    let age = if snap.at > 0 {
        format!("{} 秒前读到，{} 张挂单，{} 页", (now - snap.at) / 1000, snap.orders, snap.pages)
    } else {
        "还没读到".into()
    };
    add("账户快照", fresh, snap.at > 0, if snap.failed.is_empty() { age } else { snap.failed });
    let failing = eng.store.failing();
    add(
        "账本",
        failing.is_none(),
        false,
        failing.map_or_else(
            || format!("{}，待写 {} 条，已提交 {} 次", eng.store.path().display(), eng.store.backlog(), eng.store.commits()),
            |(ms, e)| format!("{} 秒写不进：{e}", ms / 1000),
        ),
    );
    let scanned = eng.disc.scanned_at();
    let quiet = eng.blocked().is_some();
    add(
        "市场扫描",
        quiet || scanned > 0 && now - scanned < 120_000,
        true,
        if scanned > 0 { format!("{} 秒前；{}", (now - scanned) / 1000, eng.disc.status(now).note) } else { "还没扫过".into() },
    );
    for l in eng.api.lane_status() {
        let ok = l.warm > 0 || eng.api.is_dry() && l.name != "扫描";
        add(
            &format!("{}连接", l.name),
            ok,
            true,
            format!(
                "现成 {} / {}，新建 {} 次、失败 {} 次、临时建连 {} 次{}",
                l.warm,
                l.want,
                l.opened,
                l.failed,
                l.cold,
                if l.last_error.is_empty() { String::new() } else { format!("；{}", l.last_error) }
            ),
        );
    }
    let skew = eng.clock.server_offset_ms();
    let far = skew.is_some_and(|(a, b)| a > 1_500 || b < -1_500);
    add(
        "时间",
        !far && eng.clock.steps() == 0 && eng.clock.bias_ms() == 0,
        true,
        skew.map_or("还没和 Predict 对过时间".into(), |(a, b)| {
            let bias = match eng.clock.bias_ms() {
                0 => String::new(),
                ms => format!("；本机慢了，已把时刻往前拨 {ms} 毫秒，请检查服务器的时间同步"),
            };
            format!("Predict 服务器比本机快 {a}～{b} 毫秒；本次运行系统时间跳变 {} 次{bias}", eng.clock.steps())
        }),
    );
    add(
        "磁盘",
        system.disk_free_gb > 1.0,
        system.disk_free_gb > 0.2,
        format!("剩余 {:.1} GB（已用 {:.0}%）", system.disk_free_gb, system.disk_used),
    );
    add(
        "内存",
        system.host_memory_used < 90.0,
        true,
        format!("本程序 {:.0} MB，整机已用 {:.0}%", system.memory_mb, system.host_memory_used),
    );
    add("内部任务", eng.panics() == 0, true, format!("{} 个在运行，崩溃重启过 {} 次", eng.tasks_running(), eng.panics()));
    add("交接", handover.is_empty(), true, if handover.is_empty() { "账户上没有别的预挂程序的单".into() } else { handover });
    let recon = eng.recon.status();
    let words = if recon.at == 0 {
        if live.config.reconcile {
            "还没对过（启动 5 分钟后第一次）".into()
        } else {
            "关着".to_string()
        }
    } else {
        format!(
            "{} 秒前；近 24 小时对了 {} 场 {} 张单，{} 处对不上{}",
            (now - recon.at) / 1000,
            recon.windows_day,
            recon.orders_day,
            recon.found.len(),
            if recon.error.is_empty() { String::new() } else { format!("；{}", recon.error) }
        )
    };
    add("对账", recon.found.is_empty() && recon.error.is_empty(), true, words);
    let backups = crate::storage::backup::list(&live.config.backup_dir, &crate::storage::backup::stem_of(eng.store.path()));
    let last = backups.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
    add(
        "备份",
        last.is_some(),
        true,
        last.map_or("还没有备份（启动后每 6 小时一次）".into(), |n| format!("共 {} 份，最近 {n}", backups.len())),
    );
    json!({"items": items, "system": system, "recon": recon, "redeem": eng.redeem.summary(), "gas": eng.redeem.gas_day(now).1.to_string(), "version": VERSION, "started": eng.started_ms})
}
