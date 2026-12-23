//! 启动、重启和改设置时对已有挂单的处理：能留的原样接管（排队位置不丢），不能留的撤掉再按新设置报价。

pub mod watch;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use crate::engine::{Engine, Kept, Live, State};
use crate::order::book::{Book, Rid};
use crate::order::pair::{Pair, Phase};
use crate::risk::{Pause, Trip};
use crate::storage::{Loaded, Store};
use crate::strategy::{differs, new_place, relevel_these, Differ};

/// 一次接管处理了多少条。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// 原样留着的。
    pub kept: usize,
    /// 和设置不同、按“保持原样”留着的。
    pub as_placed: usize,
    /// 换到档位表里新位置的。
    pub moved: usize,
    /// 要撤掉重新报价的。
    pub withdrawn: usize,
    /// 上次没收尾、接着核对的。
    pub unfinished: usize,
}

/// 从账本文件恢复状态：止损、暂停照旧生效。
pub fn restore(loaded: Loaded, store: Store) -> (State, BTreeMap<String, Value>, Vec<String>) {
    let mut st = State { book: Book::new(Some(store)), ..Default::default() };
    let mut warnings = vec![];
    for p in loaded.pairs {
        let slug = p.slug.clone();
        if st.book.insert(p).is_none() {
            warnings.push(format!("账本里 {slug} 重复，只用第一条"));
        }
    }
    for (slug, why) in loaded.unreadable {
        warnings.push(format!("账本记录 {slug} 读不懂（{why}），原样留在库里没有接管，请人工核对这一场的挂单"));
    }
    let s = loaded.settings;
    st.gate.paused = s.get("paused").and_then(Pause::from_json);
    st.gate.loss = s.get("loss_stop").and_then(Trip::from_json);
    st.gate.kill = s.get("killed").and_then(Trip::from_json);
    if let Some(Value::Object(cards)) = s.get("card_stops") {
        st.gate.cards = cards.iter().filter_map(|(k, v)| Some((k.clone(), Trip::from_json(v)?))).collect();
    }
    st.gate.mark_cards();
    if let Some(ids) = s.get("handover_ok").and_then(Value::as_array) {
        st.gate.foreign_ok = ids.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    }
    (st, s, warnings)
}

/// 按现在的设置处理全部挂着的单。启动时、预挂设置或日历改变后调用。
pub fn adopt(eng: &Arc<Engine>) -> Report {
    let live = eng.live();
    let c = &live.config;
    let mut report = Report::default();
    {
        let mut st = eng.lock();
        st.kept.clear();
        st.frozen.clear();
    }
    // 换档：一场一场地换，每次只占一小会儿锁，不让到点的撤单等
    let mut moving = eng.pick_working(|_, id, p| new_place(p, &c.preopen).map(|_| (p.window.clone(), id)));
    moving.sort();
    let mut from = 0;
    for (i, (window, _)) in moving.iter().enumerate() {
        let last = moving.get(i + 1).is_none_or(|next| next.0 != *window);
        if last && (i + 1 - from >= 32 || i + 1 == moving.len()) {
            let part: Vec<Rid> = moving[from..=i].iter().map(|x| x.1).collect();
            from = i + 1;
            let mut st = eng.lock();
            report.moved += relevel_these(&mut st, &c.preopen, &c.calendar, eng.now(), &part);
            parking_lot::MutexGuard::unlock_fair(st);
        }
    }
    let rows: Vec<(Rid, Arc<Pair>)> = eng.pick_working(|st, id, p| (!st.placing.contains(&id)).then(|| (id, p.clone())));
    for part in rows.chunks(256) {
        // 判断在锁外做，写回时确认记录没变过
        let now = eng.now();
        let verdicts: Vec<Differ> = part
            .iter()
            .map(|(_, p)| if p.phase == Phase::Active { differs(p, &c.preopen, &c.calendar, now) } else { Differ::Unwanted })
            .collect();
        let mut st = eng.lock();
        for ((id, seen), verdict) in part.iter().zip(verdicts) {
            let same = st.book.get(*id).is_some_and(|p| Arc::ptr_eq(p, seen));
            let verdict = match st.book.get(*id) {
                None => continue,
                Some(p) if !same && p.phase == Phase::Active => differs(p, &c.preopen, &c.calendar, now),
                Some(_) => verdict,
            };
            apply(&mut st, &live, *id, verdict, &mut report);
        }
        parking_lot::MutexGuard::unlock_fair(st);
    }
    for (_, p) in rows.iter().filter(|(_, p)| p.phase == Phase::Active) {
        if let Some(card) = p.card {
            eng.disc.know(card, p.start_ms);
        }
    }
    eng.bells.cancel.notify_one();
    eng.bells.scan.notify_one();
    tracing::info!(
        "接管挂单：照留 {}（其中保持原样 {}），换档 {}，撤掉重报 {}，接着核对 {}",
        report.kept,
        report.as_placed,
        report.moved,
        report.withdrawn,
        report.unfinished
    );
    report
}

fn apply(st: &mut State, live: &Live, id: Rid, verdict: Differ, report: &mut Report) {
    let s = &live.config.preopen;
    let Some(p) = st.book.get(id).cloned() else { return };
    let keep = p.phase == Phase::Active && (verdict == Differ::Same || verdict != Differ::Unwanted && s.keep_placed);
    if keep {
        let Some(card) = p.card else { return };
        // 撤单时间不在签名里：总是按现在的设置，且不晚于签名到期
        let cancel_ms = (p.start_ms - s.timing(card, Some(p.start_ms)).cancel_s * 1000).min(p.expires_ms());
        if p.cancel_ms != cancel_ms {
            st.book.edit(id, |p| p.cancel_ms = cancel_ms);
        }
        report.kept += 1;
        if verdict != Differ::Same {
            report.as_placed += 1;
            let how = if verdict == Differ::Ladder { Kept::Ladder } else { Kept::Expiry };
            st.kept.insert(id, how);
            if how == Kept::Ladder {
                st.frozen.entry(p.window.clone()).or_default().push(id);
            }
        }
    } else if p.phase != Phase::Closed && !p.accounted {
        let active = p.phase == Phase::Active;
        st.book.edit(id, |p| {
            p.phase = Phase::Closing;
            p.retry_ms = 0;
            if active {
                p.reason = "设置不同，撤掉后重新报价".into();
                p.free = true;
            }
        });
        if active {
            report.withdrawn += 1;
        } else {
            report.unfinished += 1;
        }
    }
}

/// 下单途中设置变了：应答回来之后按新设置重新判断这几条。
pub fn rejudge(eng: &Arc<Engine>, ids: &[Rid]) {
    let live = eng.live();
    let now = eng.now();
    let mut report = Report::default();
    let mut st = eng.lock();
    for id in ids {
        let Some(p) = st.book.get(*id).cloned().filter(|p| p.phase == Phase::Active) else { continue };
        let verdict = differs(&p, &live.config.preopen, &live.config.calendar, now);
        apply(&mut st, &live, *id, verdict, &mut report);
    }
    drop(st);
    eng.bells.cancel.notify_one();
}

/// 改设置之前：会撤掉、会原样留着多少场、多少张单。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Impact {
    /// 会撤掉重报的：（场次档数, 单数）。
    pub withdraw: (usize, usize),
    /// 和新设置不同、但按“保持原样”留着的。
    pub stay: (usize, usize),
    pub same: (usize, usize),
    /// 每张卡会撤掉几档。
    pub cards: BTreeMap<String, usize>,
}

pub fn impact(eng: &Engine, c: &crate::config::Config) -> Impact {
    let rows: Vec<Arc<Pair>> = eng.pick_working(|_, _, p| (p.phase == Phase::Active).then(|| p.clone()));
    let now = eng.now();
    let mut out = Impact::default();
    let stops = !crate::risk::trading_trouble(c, eng.wallet.maker_text()).is_empty() || !c.preopen.enabled;
    for p in rows {
        // 换档的不用撤：按价格份数在新档位表里还找得到就算照留
        let mut best = differs(&p, &c.preopen, &c.calendar, now);
        if best == Differ::Ladder && p.level > 0 {
            let ladder = p.card.map(|k| c.preopen.levels_for(k).clone());
            let moved = ladder.is_some_and(|l| l.iter().skip(1).any(|x| x.price == p.price && x.size() == p.shares));
            if moved {
                best = Differ::Same;
            }
        }
        let n = p.legs().filter(|(_, l)| l.state.may_rest()).count();
        let slot = match best {
            _ if stops => &mut out.withdraw,
            Differ::Same => &mut out.same,
            Differ::Unwanted => &mut out.withdraw,
            _ if c.preopen.keep_placed => &mut out.stay,
            _ => &mut out.withdraw,
        };
        slot.0 += 1;
        slot.1 += n;
        if stops || best == Differ::Unwanted || best != Differ::Same && !c.preopen.keep_placed {
            *out.cards.entry(p.key.clone()).or_default() += 1;
        }
    }
    out
}
