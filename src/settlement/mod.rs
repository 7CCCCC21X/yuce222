//! 成交、结算和日常整理。
//!
//! 结算只认官方结果：市场状态写明已结算、赢家读得出来，而且两边订单的最终成交都读完，才记盈亏；从不用行情自己判断。

pub mod redeem;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use futures_util::stream::StreamExt;

use crate::account::{hopeless, uncovered, wait_reads};
use crate::cancel::read_leg;
use crate::engine::Engine;
use crate::market::listing::{resolution, settled};
use crate::network::api::{ApiError, Via};
use crate::network::pacer::{Class, Group};
use crate::order::book::Rid;
use crate::order::pair::{FillNews, LegState, Outcome, Pair, SettleWait, Side};
use crate::util::jsonx::str_of;
use crate::util::num::Usd;
use crate::util::text::brief;
use crate::util::time::DAY_MS;

/// 每个市场多久看一次结算没有。
const SETTLE_LOOK_MS: i64 = 60_000;
const ARCHIVE_AFTER_MS: i64 = 2 * DAY_MS;
/// 有成交的记录在内存里留这么久，之后移进历史表，复盘时再读。
pub const HISTORY_AFTER_MS: i64 = 7 * DAY_MS;
const ARCHIVE_EVERY_MS: i64 = 3_600_000;
const ARCHIVE_BATCH: usize = 200;
/// 归档明细保留多久。
const PURGE_AFTER_MS: i64 = 30 * DAY_MS;

impl Engine {
    /// 读到成交之后要做的事：记日志、重新等结算、把学到的亏损马上拿去判断止损。
    pub fn learned(self: &Arc<Self>, id: Rid, n: FillNews) {
        if n.still_open {
            tracing::warn!("Predict 回复撤单成功，但一分钟后订单仍挂着，重新撤");
            self.bells.cancel.notify_one();
        }
        if n.more.is_zero() {
            return;
        }
        let Some(p) = self.lock().book.get(id).cloned() else { return };
        if n.reopened {
            tracing::warn!("{p}：按没成交结清后又读到成交 {}，改为等结果结算", n.more);
        } else if !n.change.is_zero() {
            tracing::warn!("{p}：结算后又读到成交 {}，按原结果重算，盈亏变动 {}", n.more, n.change);
            if n.change < Usd::ZERO {
                self.check_stops();
            }
        } else {
            tracing::info!("{p}：成交 {}，花 {}", n.more, n.cost);
        }
        self.pulse.fills.fetch_add(1, Ordering::Relaxed);
    }
}

/// 盯着挂着的单，结算结束的场次。
pub async fn run(eng: Arc<Engine>) {
    while !eng.stopping() {
        let looks = uncovered(&eng);
        if !looks.is_empty() {
            futures_util::stream::iter(looks.into_iter().map(|id| look(eng.clone(), id))).buffer_unordered(8).collect::<Vec<_>>().await;
        }
        settle_due(&eng).await;
        eng.ring_or(&eng.bells.settle, 1_000).await;
    }
}

/// 读一对挂着的单：快照里看不到，可能成交完了、被作废了。
async fn look(eng: Arc<Engine>, id: Rid) {
    if eng.stopping() {
        return;
    }
    wait_reads(&eng).await;
    let now = eng.now();
    let Some(p) = eng.lock().book.get(id).cloned() else { return };
    let listed = |id: &str| eng.lock().gate.listed.contains(id);
    let sides: Vec<Side> = p
        .legs()
        .filter(|(_, l)| match l.state {
            LegState::Open => !listed(&l.id),
            LegState::Removed => now >= p.final_read_ms(l, now),
            _ => false,
        })
        .map(|(s, _)| s)
        .collect();
    let mut empty = false;
    for side in sides {
        match read_row(&eng, id, side).await {
            Ok(n) => empty |= n.ended_empty,
            Err(e) => {
                eng.note_error(format!("读订单 {p}：{e}"));
                if hopeless(&e) {
                    break;
                }
            }
        }
    }
    if empty {
        eng.withdraw(vec![id], "一边未成交即结束，撤掉另一边", false, None).await;
    }
}

async fn read_row(eng: &Arc<Engine>, id: Rid, side: Side) -> Result<FillNews, ApiError> {
    let before = eng.lock().book.get(id).and_then(|p| p.leg(side).cloned());
    let news = read_leg(eng, id, side, Via::Bulk, Class::Low).await?;
    if news.ended_empty {
        // 作废时这一场的挂单合计和余额，日后判断是不是超过余额引起的
        let now = eng.now();
        let mut st = eng.lock();
        let Some(p) = st.book.get(id).cloned() else { return Ok(news) };
        if p.leg(side).is_some_and(|l| l.refused) {
            let left = before.filter(|l| l.state == LegState::Open).map_or(Usd::ZERO, |l| p.price.cost(p.shares.saturating_sub(l.filled)));
            let bids = st.book.market_bids(&p.window, &p.market_id, false) + left;
            let snap = &st.gate.snap;
            let ctx = serde_json::json!({
                "at": now, "usd": bids.to_f64_lossy(), "balance": snap.balance.to_f64_lossy(),
                "age_s": if snap.at > 0 { serde_json::json!((now - snap.at) / 1000) } else { serde_json::Value::Null },
                "name": p.name, "level": p.level, "placed_over": p.bids_over,
                "crossing": p.leg(side).is_some_and(|l| crate::order::refusal::refusal_kind(&l.refused_why).starts_with("post-only")),
            });
            st.book.edit(id, |p| {
                if let Some(l) = p.leg_mut(side) {
                    l.refused_ctx = Some(ctx);
                }
            });
            drop(st);
            tracing::warn!("{p} 的{}边挂上后被 Predict 作废", side.word());
        }
    }
    Ok(news)
}

// --- 结算 -----------------------------------------------------------------------------------------------------------------

/// 场次已结束、还没结清的：同一个市场只读一次，各档一起结。
async fn settle_due(eng: &Arc<Engine>) {
    let now = eng.now();
    let mut markets: BTreeMap<Arc<str>, Vec<Rid>> = BTreeMap::new();
    {
        let mut st = eng.lock();
        for id in st.book.settle_due(now) {
            let Some(p) = st.book.get(id).cloned() else { continue };
            if now - p.settle_checked < SETTLE_LOOK_MS || p.market_id.is_empty() || st.placing.contains(&id) {
                continue;
            }
            st.book.touch(id, |p| p.settle_checked = now);
            markets.entry(p.market_id.clone()).or_default().push(id);
        }
    }
    if markets.is_empty() {
        return;
    }
    if let Some(c) = eng.api.main().budget.cooling(Group::Market) {
        eng.note_error(format!("结算：{c}"));
        return;
    }
    let jobs = markets.into_iter().map(|(id, rows)| settle_market(eng.clone(), id, rows));
    futures_util::stream::iter(jobs).buffer_unordered(8).collect::<Vec<_>>().await;
}

async fn settle_market(eng: Arc<Engine>, market_id: Arc<str>, rows: Vec<Rid>) {
    if eng.stopping() {
        return;
    }
    let market = match eng.api.market_raw(&market_id, Class::Low).await {
        Ok(m) => m,
        Err(e) => return eng.note_error(format!("结算 市场 {market_id}：{e}")),
    };
    let status = str_of(&market, "status").to_string();
    let result = resolution(&market);
    let done = settled(&status);
    for id in rows {
        let Some(p) = eng.lock().book.get(id).cloned().filter(|p| !p.accounted) else { continue };
        let set = |s: Side| p.leg(s).map_or(0, |l| l.index_set);
        let outcome = result.and_then(|r| Outcome::of(r, set(Side::Up), set(Side::Down)));
        let (Some(outcome), true) = (outcome, done) else {
            let now = eng.now();
            let word = outcome.map(|o| o.word().to_string()).unwrap_or_default();
            eng.lock().book.edit(id, |p| {
                let since = p.settle_wait.as_ref().map_or(now, |w| w.since);
                p.settle_wait = Some(SettleWait { since, at: now, status: status.clone(), result: word });
            });
            continue;
        };
        eng.lock().book.touch(id, |p| p.settle_wait = None);
        if let Err(e) = settle_row(&eng, id, outcome).await {
            eng.note_error(format!("结算 {p}：{e}"));
        }
    }
}

/// 先把每张单的最终成交读定，再按官方结果记盈亏。
async fn settle_row(eng: &Arc<Engine>, id: Rid, outcome: Outcome) -> Result<(), ApiError> {
    for side in Side::BOTH {
        let state = |eng: &Engine| eng.lock().book.get(id).and_then(|p| p.leg(side).map(|l| l.state));
        if state(eng).is_none_or(LegState::never_placed) {
            continue;
        }
        read_leg(eng, id, side, Via::Bulk, Class::Low).await?;
        if !state(eng).is_none_or(LegState::verified) {
            return Ok(()); // 还不是最终记录：钱继续占着，一分钟后再看
        }
    }
    let now = eng.now();
    let settled = {
        let mut st = eng.lock();
        st.book.edit(id, |p| {
            let won = p.settle(outcome, now)?;
            Some((p.pnl, won, p.filled_any(), p.market_id.clone(), p.to_string()))
        })
    };
    let Some(Some((pnl, won, filled, market_id, name))) = settled else { return Ok(()) };
    if filled {
        tracing::info!("{name} 结算：结果{}，盈亏 {pnl}", outcome.word());
    }
    if pnl < Usd::ZERO {
        eng.check_stops();
    }
    if won {
        eng.redeem.soon(&market_id, now);
        eng.bells.redeem.notify_one();
    }
    Ok(())
}

// --- 日常整理 -------------------------------------------------------------------------------------------------------------

/// 每秒看一次止损线（跨日、改线），每分钟看卡住的，每小时归档，按时备份。
pub async fn housekeeping(eng: Arc<Engine>) {
    let (mut archived, mut stuck, mut purged) = (0, 0, 0);
    while !eng.stopping() {
        let now = eng.now();
        mind_the_clock(&eng);
        eng.check_stops();
        if now - stuck >= 60_000 {
            stuck = now;
            check_stuck(&eng, now);
        }
        if now - archived >= ARCHIVE_EVERY_MS {
            archived = now;
            archive(&eng, now).await;
        }
        if now - purged >= 6 * ARCHIVE_EVERY_MS {
            purged = now;
            purge(&eng, now).await;
        }
        eng.ring_or(&eng.bells.house, 1_000).await;
    }
}

/// 跟随系统时间；本机比 Predict 慢时把时刻往前拨，撤单才不会晚。
fn mind_the_clock(eng: &Engine) {
    if let Some(us) = eng.clock.discipline() {
        eng.notes.tell("clock", format!("⚠️ 系统时间跳了 {:.1} 秒，已跟上。请检查服务器的校时服务", us as f64 / 1e6));
        eng.bells.cancel.notify_one();
    }
    if let Some(us) = eng.clock.follow_server() {
        let text = if us > 0 {
            format!("⚠️ 本机时间比 Predict 慢 {:.1} 秒，撤单等时刻已按 Predict 的时间提前。请检查服务器的校时服务", us as f64 / 1e6)
        } else {
            "✅ 本机时间又和 Predict 对上了".into()
        };
        eng.notes.tell("clock:server", text);
        eng.bells.cancel.notify_one();
    }
    if let Some((low, high)) = eng.clock.server_offset_ms().filter(|(low, high)| *low > 60_000 || *high < -2_000) {
        let how = if low > 0 {
            format!("慢了至少 {} 秒，差得太多，没有自动调整", low / 1000)
        } else {
            format!("快了至少 {} 秒，撤单会偏早", -high / 1000)
        };
        eng.notes.tell_every("clock:far", 6 * 3_600_000, format!("⚠️ 本机时间比 Predict {how}。请马上检查服务器的校时服务"));
    }
}

fn check_stuck(eng: &Engine, now: i64) {
    let stuck = eng.pick_working(|_, _, p| p.stuck(now).then(|| p.clone()));
    for p in stuck.iter().take(3) {
        let states = p.legs().map(|(s, l)| format!("{} {}", s.word(), l.state.word())).collect::<Vec<_>>().join("、");
        let more = if stuck.len() > 3 { format!("（另有 {} 场同样没结清）", stuck.len() - 3) } else { String::new() };
        eng.notes.tell_every(
            &format!("stall:stuck:{}", p.slug),
            6 * 3_600_000,
            format!("⚠️ {p} 撤单 {} 分钟后仍未结清：{states}；{}{more}", (now - p.cancel_ms) / 60_000, brief(&p.reason, 80)),
        );
    }
}

/// 结清很久的记录移出内存和工作表：两天前没成交的进归档，七天前的（有成交、有备注的）进历史。
pub async fn archive(eng: &Arc<Engine>, now: i64) {
    let plain = |p: &Pair| p.archivable(now - ARCHIVE_AFTER_MS);
    let old = eng.pick_all(|_, id, p| (plain(p) || p.aged(now - HISTORY_AFTER_MS)).then_some(id));
    let (mut plains, mut others) = (0, 0);
    for part in old.chunks(ARCHIVE_BATCH) {
        if eng.stopping() {
            return;
        }
        let (archive, history): (Vec<_>, Vec<_>) = {
            let mut st = eng.lock();
            let rows: Vec<Arc<Pair>> = part
                .iter()
                .filter_map(|id| {
                    st.book.get(*id).filter(|p| plain(p) || p.aged(now - HISTORY_AFTER_MS))?;
                    st.kept.remove(id);
                    st.asking.remove(id);
                    st.book.remove(*id, false)
                })
                .collect();
            rows.into_iter().partition(|p| plain(p))
        };
        (plains, others) = (plains + archive.len(), others + history.len());
        eng.archived.moved(&archive);
        eng.store.retire(archive, history);
        let _ = eng.store.flush().await;
    }
    if plains + others > 0 {
        tracing::info!("移出内存：两天前没成交的 {plains} 条进归档，七天前的 {others} 条进历史");
    }
}

/// 删掉 30 天前的归档明细（先把计数并进复盘的累计）。
async fn purge(eng: &Arc<Engine>, now: i64) {
    let done = eng.store.on_reader(move |c| crate::review::purge_archive(c, now - PURGE_AFTER_MS)).await;
    match done {
        Ok(Ok(n)) if n > 0 => tracing::info!("清掉 30 天前的归档明细 {n} 条，计数已保留"),
        Ok(Err(e)) => eng.note_error(format!("清理归档：{e}")),
        _ => {}
    }
}
