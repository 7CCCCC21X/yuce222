//! 内存账本：全部工作记录和它们的索引。
//!
//! 每次改动都经过 [`Book::edit`]，索引随之更新，所以“下一个该撤的”“今天的盈亏”“占用多少钱”都是直接取，不用遍历。
//! 记录用 `Arc` 保存，交给写入线程时只加引用计数，序列化和落盘都不占锁。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::pair::{level_key, window_of, LegState, Pair, Phase};
use super::refusal::{counts_against, refused_pair, refused_retry_due, MAX_ATTEMPTS};
use crate::config::{PreopenSettings, MAX_LEVELS};
use crate::storage::Store;
use crate::util::num::{Cents, Shares, Usd};

/// 记录的内部编号，改键（重新报价、换档）也不变。
pub type Rid = u64;

/// 建索引时记下的值，下次改动时据此撤掉旧索引。
#[derive(Default, Clone, PartialEq)]
struct Marks {
    ids: Vec<Arc<str>>,
    hashes: Vec<Arc<str>>,
    working: bool,
    /// 挂着的：撤单时间。
    cancel: Option<i64>,
    /// 撤单中或待核对：下次再试的时间。
    retry: Option<i64>,
    /// 等结果：从什么时候起可以读。
    settle: Option<i64>,
    reserved: Usd,
    strike: bool,
    days: Vec<(String, Usd)>,
    filled: bool,
}

struct Row {
    p: Arc<Pair>,
    m: Marks,
}

fn id_mark(v2: bool, id: &str) -> Arc<str> {
    if v2 {
        format!("2:{id}").into()
    } else {
        id.into()
    }
}

/// 一条记录里确认挂着的：（张数, 本金）。
pub fn open_part(p: &Pair) -> (usize, Usd) {
    let open = p.legs().filter(|(_, l)| l.state == LegState::Open);
    open.map(|(_, l)| p.price.cost(p.shares.saturating_sub(l.filled))).fold((0, Usd::ZERO), |a, usd| (a.0 + 1, a.1 + usd))
}

/// 一条记录在 [from, to) 里看到的成交。
pub fn traded_part(p: &Pair, from: i64, to: i64) -> (Shares, Usd) {
    let (mut shares, mut usd) = (Shares::ZERO, Usd::ZERO);
    for (_, l) in p.legs() {
        let mut before = Shares::ZERO;
        for (at, total) in &l.fills_seen {
            if (from..to).contains(at) {
                let more = total.saturating_sub(before);
                shares += more;
                usd += p.price.cost(more);
            }
            before = *total;
        }
    }
    (shares, usd)
}

#[derive(Default)]
pub struct Book {
    rows: BTreeMap<Rid, Row>,
    next: Rid,
    by_slug: HashMap<Arc<str>, Rid>,
    by_window: HashMap<Arc<str>, Vec<Rid>>,
    by_hash: HashMap<Arc<str>, Rid>,
    by_id: HashMap<Arc<str>, Rid>,
    working: BTreeSet<Rid>,
    by_cancel: BTreeSet<(i64, Rid)>,
    by_retry: BTreeSet<(i64, Rid)>,
    by_settle: BTreeSet<(i64, Rid)>,
    /// 北京日 → 卡 → 盈亏。
    days: HashMap<String, HashMap<String, Usd>>,
    strikes: HashMap<String, u32>,
    filled: BTreeSet<Rid>,
    reserved: Usd,
    store: Option<Store>,
    /// 撤单时间表每变一次加一：提前准备好的撤单批次据此判断还作不作数。
    cancel_rev: Arc<AtomicU64>,
}

impl Book {
    pub fn new(store: Option<Store>) -> Book {
        Book { store, ..Default::default() }
    }

    pub fn cancel_rev(&self) -> Arc<AtomicU64> {
        self.cancel_rev.clone()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn get(&self, id: Rid) -> Option<&Arc<Pair>> {
        self.rows.get(&id).map(|r| &r.p)
    }
    pub fn find(&self, slug: &str) -> Option<Rid> {
        self.by_slug.get(slug).copied()
    }
    pub fn at(&self, slug: &str) -> Option<&Arc<Pair>> {
        self.find(slug).and_then(|id| self.get(id))
    }
    pub fn iter(&self) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.rows.iter().map(|(id, r)| (*id, &r.p))
    }
    /// 还没结清的记录。
    pub fn working(&self) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.working.iter().filter_map(|id| self.get(*id).map(|p| (*id, p)))
    }
    /// 从编号 `from` 起还没结清的记录，按编号排。
    pub fn working_from(&self, from: Rid) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.working.range(from..).filter_map(|id| self.get(*id).map(|p| (*id, p)))
    }
    pub fn filled_from(&self, from: Rid) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.filled.range(from..).filter_map(|id| self.get(*id).map(|p| (*id, p)))
    }
    pub fn from(&self, from: Rid) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.rows.range(from..).map(|(id, r)| (*id, &r.p))
    }
    /// 有过成交的记录。
    pub fn filled(&self) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.filled.iter().filter_map(|id| self.get(*id).map(|p| (*id, p)))
    }
    pub fn by_hash(&self, hash: &str) -> Option<Rid> {
        self.by_hash.get(hash).copied()
    }
    /// 两种协议各有各的订单号，可能碰巧一样，所以要说明是哪一种。
    pub fn by_order_id(&self, v2: bool, id: &str) -> Option<Rid> {
        self.by_id.get(&id_mark(v2, id)).copied()
    }
    /// 一场的全部记录（各档、各次）。
    pub fn window(&self, window: &str) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.by_window.get(window).into_iter().flatten().filter_map(|id| self.get(*id).map(|p| (*id, p)))
    }
    pub fn windows(&self) -> usize {
        self.by_window.len()
    }

    // --- 写入 -------------------------------------------------------------------------------------------------

    fn marks(p: &Pair) -> Marks {
        let mut m = Marks { working: !p.accounted, reserved: p.reserved(), filled: p.filled_any(), ..Default::default() };
        for (_, l) in p.legs() {
            if !l.id.is_empty() {
                m.ids.push(id_mark(p.v2, &l.id));
            }
            if !l.hash.is_empty() {
                m.hashes.push(l.hash.clone());
            }
            if !l.api_hash.is_empty() && *l.api_hash != *l.hash {
                m.hashes.push(l.api_hash.as_str().into());
            }
        }
        if !p.accounted {
            if p.phase == Phase::Active {
                m.cancel = Some(p.cancel_ms);
            } else {
                m.retry = Some(p.retry_ms);
            }
            m.settle = Some(p.settle_from());
        }
        m.strike = p.accounted && p.phase != Phase::Active && counts_against(p);
        m.days = p.day_parts().into_iter().map(|(d, v)| (d.to_string(), v)).collect();
        m
    }

    fn unindex(&mut self, id: Rid, slug: &str, key: &str, m: &Marks) {
        for i in &m.ids {
            if self.by_id.get(i) == Some(&id) {
                self.by_id.remove(i);
            }
        }
        for h in &m.hashes {
            if self.by_hash.get(h) == Some(&id) {
                self.by_hash.remove(h);
            }
        }
        if m.working {
            self.working.remove(&id);
        }
        for (set, at) in [(&mut self.by_cancel, m.cancel), (&mut self.by_retry, m.retry), (&mut self.by_settle, m.settle)] {
            if let Some(t) = at {
                set.remove(&(t, id));
            }
        }
        self.reserved -= m.reserved;
        if m.filled {
            self.filled.remove(&id);
        }
        if m.strike {
            let k = super::pair::record_key(slug);
            if let Some(n) = self.strikes.get_mut(k) {
                *n -= 1;
                if *n == 0 {
                    self.strikes.remove(k);
                }
            }
        }
        for (day, v) in &m.days {
            if let Some(cards) = self.days.get_mut(day) {
                if let Some(sum) = cards.get_mut(key) {
                    *sum -= *v;
                }
            }
        }
    }

    fn index(&mut self, id: Rid, slug: &str, key: &str, m: &Marks) {
        for i in &m.ids {
            self.by_id.insert(i.clone(), id);
        }
        for h in &m.hashes {
            self.by_hash.insert(h.clone(), id);
        }
        if m.working {
            self.working.insert(id);
        }
        for (set, at) in [(&mut self.by_cancel, m.cancel), (&mut self.by_retry, m.retry), (&mut self.by_settle, m.settle)] {
            if let Some(t) = at {
                set.insert((t, id));
            }
        }
        self.reserved += m.reserved;
        if m.filled {
            self.filled.insert(id);
        }
        if m.strike {
            *self.strikes.entry(super::pair::record_key(slug).to_string()).or_default() += 1;
        }
        for (day, v) in &m.days {
            *self.days.entry(day.clone()).or_default().entry(key.to_string()).or_default() += *v;
        }
    }

    /// 放进一条记录（不落盘）；同键已有时返回 None，什么都不改。
    pub fn insert(&mut self, p: Pair) -> Option<Rid> {
        if self.by_slug.contains_key(&p.slug) {
            return None;
        }
        let id = self.next;
        self.next += 1;
        let m = Book::marks(&p);
        if m.cancel.is_some() {
            self.cancel_rev.fetch_add(1, Ordering::Release);
        }
        self.by_slug.insert(p.slug.clone(), id);
        self.by_window.entry(p.window.clone()).or_default().push(id);
        self.index(id, &p.slug, &p.key, &m);
        self.rows.insert(id, Row { p: Arc::new(p), m });
        Some(id)
    }

    /// 改一条记录并更新索引（不落盘）；记录已不在时返回 None。`f` 万一崩溃，记录仍在原处、照样到点撤。
    pub fn touch<R>(&mut self, id: Rid, f: impl FnOnce(&mut Pair) -> R) -> Option<R> {
        let row = self.rows.get_mut(&id)?;
        let slug = row.p.slug.clone();
        let r = f(Arc::make_mut(&mut row.p));
        debug_assert_eq!(*slug, *row.p.slug, "改键要用 rename");
        let m = Book::marks(&row.p);
        if m != row.m {
            if m.cancel != row.m.cancel || m.cancel.is_some() && m.ids != row.m.ids {
                self.cancel_rev.fetch_add(1, Ordering::Release);
            }
            let (key, old) = (row.p.key.clone(), std::mem::take(&mut row.m));
            self.unindex(id, &slug, &key, &old);
            self.index(id, &slug, &key, &m);
            if let Some(row) = self.rows.get_mut(&id) {
                row.m = m;
            }
        }
        Some(r)
    }

    /// 改一条记录并交给写入线程。
    pub fn edit<R>(&mut self, id: Rid, f: impl FnOnce(&mut Pair) -> R) -> Option<R> {
        let r = self.touch(id, f)?;
        self.save(id);
        Some(r)
    }

    /// 交给写入线程（马上返回，写不进时由它负责重试）。
    pub fn save(&self, id: Rid) {
        if let (Some(store), Some(p)) = (&self.store, self.get(id)) {
            store.put(p.clone());
        }
    }

    /// 从内存拿掉一条；`disk`：磁盘上的也删掉。
    pub fn remove(&mut self, id: Rid, disk: bool) -> Option<Arc<Pair>> {
        let row = self.rows.remove(&id)?;
        if row.m.cancel.is_some() {
            self.cancel_rev.fetch_add(1, Ordering::Release);
        }
        self.unindex(id, &row.p.slug, &row.p.key, &row.m);
        self.by_slug.remove(&row.p.slug);
        if let Some(list) = self.by_window.get_mut(&row.p.window) {
            list.retain(|x| *x != id);
            if list.is_empty() {
                self.by_window.remove(&row.p.window);
            }
        }
        if disk {
            if let Some(store) = &self.store {
                store.remove(row.p.slug.clone());
            }
        }
        Some(row.p)
    }

    /// 几条记录同时换键（一条腾位、另一条占位也行）；目标键冲突时一条都不动。
    pub fn rename(&mut self, moves: &[(Rid, String)]) -> bool {
        let moving: Vec<Rid> = moves.iter().map(|m| m.0).collect();
        let mut taken = std::collections::HashSet::new();
        for (id, to) in moves {
            if !self.rows.contains_key(id)
                || !taken.insert(to.as_str())
                || self.by_slug.get(to.as_str()).is_some_and(|x| !moving.contains(x))
            {
                return false;
            }
        }
        let (mut gone, mut fresh) = (vec![], vec![]);
        for (id, _) in moves {
            let row = &self.rows[id];
            let (slug, key, m) = (row.p.slug.clone(), row.p.key.clone(), row.m.clone());
            self.unindex(*id, &slug, &key, &m);
            self.by_slug.remove(&slug);
            gone.push(slug);
        }
        for (id, to) in moves {
            let mut row = self.rows.remove(id).expect("刚查过");
            Arc::make_mut(&mut row.p).slug = to.as_str().into();
            row.m = Book::marks(&row.p);
            let (slug, key, m) = (row.p.slug.clone(), row.p.key.clone(), row.m.clone());
            self.index(*id, &slug, &key, &m);
            self.by_slug.insert(slug, *id);
            fresh.push(row.p.clone());
            self.rows.insert(*id, row);
        }
        if let Some(store) = &self.store {
            store.swap(gone, fresh);
        }
        true
    }

    /// 给同一档的下一次报价让出键：改名成 `键@次数`，名字用过时取下一个编号。
    pub fn step_aside(&mut self, id: Rid) -> bool {
        let Some(p) = self.get(id) else { return false };
        let key = p.record_key().to_string();
        let mut name = format!("{key}@{}", p.attempt);
        if self.by_slug.contains_key(name.as_str()) {
            let n = self.next_attempt(&key);
            self.touch(id, |p| p.attempt = n);
            name = format!("{key}@{n}");
        }
        self.rename(&[(id, name)])
    }

    // --- 查询 -------------------------------------------------------------------------------------------------

    /// 预留着的钱：每张可能存在的单按全额。
    pub fn reserved(&self) -> Usd {
        self.reserved
    }

    pub fn day_pnl(&self, day: &str) -> Usd {
        self.days.get(day).map_or(Usd::ZERO, |c| c.values().copied().sum())
    }

    pub fn day_pnl_by_card(&self, day: &str) -> Vec<(String, Usd)> {
        let mut out: Vec<(String, Usd)> =
            self.days.get(day).into_iter().flatten().filter(|(_, v)| !v.is_zero()).map(|(k, v)| (k.clone(), *v)).collect();
        out.sort();
        out
    }

    /// 最早的撤单时间。
    pub fn next_cancel(&self) -> Option<i64> {
        self.by_cancel.first().map(|x| x.0)
    }

    /// `now` 之后最早的撤单时间。
    pub fn next_cancel_after(&self, now: i64) -> Option<i64> {
        self.by_cancel.range((now + 1, 0)..).next().map(|x| x.0)
    }

    /// 撤单时间不晚于 `until` 的、还挂着的记录，早的在前。
    pub fn cancel_due(&self, until: i64) -> Vec<Rid> {
        self.by_cancel.iter().take_while(|x| x.0 <= until).map(|x| x.1).collect()
    }

    /// 全部还挂着的（阶段为 active）记录，撤单时间早的在前。
    pub fn active(&self) -> impl Iterator<Item = (Rid, &Arc<Pair>)> {
        self.by_cancel.iter().filter_map(|(_, id)| self.get(*id).map(|p| (*id, p)))
    }
    pub fn active_count(&self) -> usize {
        self.by_cancel.len()
    }

    /// 撤单中、待核对的记录里，下次再试时间已到的。
    pub fn retry_due(&self, now: i64) -> Vec<Rid> {
        self.by_retry.iter().take_while(|x| x.0 <= now).map(|x| x.1).collect()
    }
    /// 过了撤单时间、还没撤成的（最后关头每两秒催一次，所以重试时间都在眼前）。
    pub fn sprinting(&self, now: i64) -> impl Iterator<Item = &Arc<Pair>> {
        self.by_retry.iter().take_while(move |x| x.0 <= now + 3_000).filter_map(|x| self.get(x.1)).filter(move |p| p.in_sprint(now))
    }
    pub fn next_retry(&self) -> Option<i64> {
        self.by_retry.first().map(|x| x.0)
    }

    /// 场次已结束、还没结清的记录。
    pub fn settle_due(&self, now: i64) -> Vec<Rid> {
        self.by_settle.iter().take_while(|x| x.0 <= now).map(|x| x.1).collect()
    }

    /// 一档自己失败过几次。
    pub fn strikes(&self, key: &str) -> u32 {
        self.strikes.get(key).copied().unwrap_or(0)
    }

    /// 一档的下一次尝试编号（用过的编号不再用：盐会相同）。
    pub fn next_attempt(&self, key: &str) -> u32 {
        self.window(window_of(key)).filter(|(_, p)| p.record_key() == key).map(|(_, p)| p.attempt + 1).max().unwrap_or(0)
    }

    /// 同一个市场里本模式两边所有档还挂着的钱；`pending`：待发送的也算。
    pub fn market_bids(&self, window: &str, market_id: &str, pending: bool) -> Usd {
        self.window(window)
            .filter(|(_, p)| !p.accounted && *p.market_id == *market_id)
            .flat_map(|(_, p)| {
                p.legs().map(move |(_, l)| {
                    let out = l.state.out() || pending && l.state == LegState::Prepared;
                    if out {
                        p.price.cost(p.shares.saturating_sub(l.filled))
                    } else {
                        Usd::ZERO
                    }
                })
            })
            .sum()
    }

    /// 撤下来、已结清、离开场还够远的记录可以腾出键来重新报价。
    pub fn supersedable(&self, p: &Pair, s: &PreopenSettings, now: i64) -> bool {
        if p.phase == Phase::Active || !p.accounted {
            return false;
        }
        let cutoff = p.card.map_or(s.timing, |c| s.timing(c, None)).entry_cutoff() * 1000;
        if p.start_ms - now < cutoff || refused_pair(p) && !refused_retry_due(p, now) {
            return false;
        }
        // 有成交的不再挂：那一份已经是持仓
        !p.filled_any() && self.strikes(p.record_key()) < MAX_ATTEMPTS
    }

    /// 一场里现在该挂的档：（记录键, 第几档, 价格, 份数）；第二个数是在等撤单核对的档数。
    pub fn wanted_levels(
        &self,
        window: &str,
        card: crate::market::CardId,
        start: i64,
        s: &PreopenSettings,
        now: i64,
        busy: impl Fn(&str) -> bool,
    ) -> (Vec<(String, u32, Cents, u32)>, u32) {
        let (mut out, mut waiting) = (vec![], 0);
        let ladder = s.levels_for(card).clone();
        for (i, level) in ladder.iter().enumerate().take(MAX_LEVELS) {
            if i > 0 && start - now > s.deep_ahead_min * 60_000 {
                break; // 更深的档等场次临近
            }
            let key = level_key(window, i as u32);
            if busy(&key) || self.strikes(&key) >= MAX_ATTEMPTS {
                continue;
            }
            if let Some(p) = self.at(&key) {
                if !self.supersedable(p, s, now) {
                    waiting += (p.phase != Phase::Active && !p.accounted) as u32;
                    continue;
                }
            }
            // 这一档让位的旧记录（`键@次数`）：还没核对完的先等；已经成交过这个价格和份数的，那一份就是持仓，不再挂
            let aside = || self.window(window).map(|(_, p)| p).filter(|p| p.record_key() == key && *p.slug != *key);
            if aside().any(|p| !p.accounted) {
                waiting += 1;
                continue;
            }
            if aside().any(|p| p.filled_any() && p.price == level.price && p.shares == level.size()) {
                continue;
            }
            // 同一场里别的键上已经有这个价格和份数（改过档位表）：不能再挂一份
            let same: Vec<&Arc<Pair>> = self
                .window(window)
                .map(|(_, p)| p)
                .filter(|p| p.record_key() != key && p.price == level.price && p.shares == level.size() && !self.supersedable(p, s, now))
                .collect();
            if !same.is_empty() {
                waiting += same.iter().any(|p| p.phase != Phase::Active && !p.accounted) as u32;
                continue;
            }
            out.push((key, i as u32, level.price, level.shares));
        }
        (out, waiting)
    }

    /// 可能还挂着的张数。
    pub fn resting(&self, now: i64) -> usize {
        self.working().map(|(_, p)| p.resting(now)).sum()
    }

    /// 占用的本金按“确认挂着”的单算（控制台显示用）。
    pub fn open_usd(&self) -> (usize, Usd) {
        self.working().map(|(_, p)| open_part(p)).fold((0, Usd::ZERO), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    /// 某天成交的金额（按看到成交的时刻）。
    pub fn traded_between(&self, from: i64, to: i64) -> (Shares, Usd) {
        self.filled().map(|(_, p)| traded_part(p, from, to)).fold((Shares::ZERO, Usd::ZERO), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    /// 核对索引和逐条重算的一致（测试和自检用）。
    pub fn audit(&self) -> Result<(), String> {
        let mut fresh = Book::default();
        for (_, p) in self.iter() {
            fresh.insert((**p).clone()).ok_or("键重复")?;
        }
        let days = |b: &Book| {
            let mut v: Vec<(String, String, Usd)> =
                b.days.iter().flat_map(|(d, c)| c.iter().filter(|x| !x.1.is_zero()).map(|(k, u)| (d.clone(), k.clone(), *u))).collect();
            v.sort();
            v
        };
        let checks = [
            ("预留", fresh.reserved == self.reserved),
            ("撤单索引", fresh.by_cancel.iter().map(|x| x.0).eq(self.by_cancel.iter().map(|x| x.0))),
            ("重试索引", fresh.by_retry.iter().map(|x| x.0).eq(self.by_retry.iter().map(|x| x.0))),
            ("结算索引", fresh.by_settle.len() == self.by_settle.len()),
            ("哈希索引", fresh.by_hash.len() == self.by_hash.len() && fresh.by_id.len() == self.by_id.len()),
            ("失败次数", fresh.strikes == self.strikes),
            ("盈亏", days(&fresh) == days(self)),
            ("场次", fresh.by_window.len() == self.by_window.len()),
            ("成交", fresh.filled.len() == self.filled.len() && fresh.working.len() == self.working.len()),
        ];
        match checks.iter().find(|c| !c.1) {
            Some((name, _)) => Err(format!("{name}和逐条重算的不一致")),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::pair::tests::sample;
    use super::super::pair::{Late, Outcome, Side};
    use super::*;
    use crate::market::CardId;

    const T: i64 = 1_798_048_800_000;
    const W: &str = "btc-updown-5m-1798048800";

    #[test]
    fn indexes_follow_every_change() {
        let mut b = Book::default();
        let a = b.insert(sample(W, T)).unwrap();
        let mut deep = sample(&format!("{W}#1"), T);
        deep.cancel_ms -= 5_000;
        let d = b.insert(deep).unwrap();
        assert!(b.insert(sample(W, T)).is_none(), "同一个键只能有一条");
        assert_eq!((b.next_cancel(), b.cancel_due(T).len(), b.reserved()), (Some(T - 25_000), 2, Usd::cents(1960)));
        b.touch(d, |p| {
            p.phase = Phase::Closing;
            p.retry_ms = 77;
            p.up.as_mut().unwrap().state = LegState::NotSent;
        });
        assert_eq!((b.next_cancel(), b.next_retry(), b.reserved()), (Some(T - 20_000), Some(77), Usd::cents(1470)));
        b.touch(a, |p| {
            p.apply_fill(Side::Up, 10, 10, T - 100).unwrap();
            p.phase = Phase::Closed;
            p.accounted = true;
            p.accounted_day = "2026-12-23".into();
            p.result = Some(Outcome::Down);
            p.pnl = p.pnl_at(Outcome::Down);
        });
        assert_eq!(b.day_pnl("2026-12-23"), Usd::cents(-490));
        b.touch(a, |p| {
            p.late.push(Late { day: "2026-12-24".into(), pnl: Usd::cents(-10), at: 1 });
            p.pnl = Usd::cents(-500);
        });
        assert_eq!((b.day_pnl("2026-12-23"), b.day_pnl("2026-12-24")), (Usd::cents(-490), Usd::cents(-10)));
        b.audit().unwrap();
        b.remove(a, false).unwrap();
        assert_eq!(b.day_pnl("2026-12-23"), Usd::ZERO);
        b.audit().unwrap();
    }

    #[test]
    fn a_crash_while_editing_loses_no_record() {
        let mut b = Book::default();
        let a = b.insert(sample(W, T)).unwrap();
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            b.touch(a, |p| {
                p.tries = 7;
                panic!("测试");
            })
        }));
        assert!(crash.is_err());
        assert_eq!((b.next_cancel(), b.get(a).map(|p| p.record_key().to_string())), (Some(T - 20_000), Some(W.to_string())), "到点照样撤");
    }

    #[test]
    fn a_level_put_back_waits_for_the_old_order() {
        // 47¢×20 这一档删掉又加回来：让了位的旧单还没核对完、或者已经成交，都不能再挂一份
        let s = quoted(&[("PREOPEN_PRICE_CENTS", "49"), ("PREOPEN_SHARES", "10"), ("PREOPEN_LEVELS", "47x20")]);
        let card = CardId::of_key("BTC-5M").unwrap();
        let now = T - 3_600_000;
        let old = |f: &dyn Fn(&mut Pair)| {
            let mut b = Book::default();
            let mut p = sample(&format!("{W}#1@0"), T);
            (p.level, p.price, p.shares, p.phase) = (1, Cents(47), Shares::whole(20), Phase::Closing);
            f(&mut p);
            b.insert(p).unwrap();
            let (list, waiting) = b.wanted_levels(W, card, T, &s, now, |_| false);
            (list.iter().any(|x| x.0 == format!("{W}#1")), waiting)
        };
        assert_eq!(old(&|_| {}), (false, 1), "还没核对完：先等");
        let done = |p: &mut Pair| (p.phase, p.accounted) = (Phase::Closed, true);
        assert_eq!(old(&done), (true, 0), "核对完、没成交：可以挂");
        let filled = |p: &mut Pair| {
            p.up.as_mut().unwrap().filled = Shares::whole(20);
            done(p);
        };
        assert_eq!(old(&filled), (false, 0), "成交过的那一份就是持仓");
        // 很久以前被拒的旧记录不拦着
        let refused = |p: &mut Pair| {
            done(p);
            p.refused_ms = now - 60_000;
            p.legs_mut().for_each(|(_, l)| l.state = LegState::Rejected);
        };
        assert_eq!(old(&refused), (true, 0));
    }

    #[test]
    fn the_two_protocols_number_their_orders_separately() {
        let mut b = Book::default();
        let old = b.insert(sample(W, T)).unwrap();
        let mut p = sample(&format!("{W}#1"), T);
        p.v2 = true;
        let new = b.insert(p).unwrap();
        for id in [old, new] {
            b.touch(id, |p| p.up.as_mut().unwrap().id = "1017".into());
        }
        assert_eq!((b.by_order_id(false, "1017"), b.by_order_id(true, "1017")), (Some(old), Some(new)));
        b.remove(new, false).unwrap();
        assert_eq!((b.by_order_id(false, "1017"), b.by_order_id(true, "1017")), (Some(old), None));
        b.audit().unwrap();
    }

    #[test]
    fn records_can_trade_places() {
        let mut b = Book::default();
        let (k1, k2) = (format!("{W}#1"), format!("{W}#2"));
        let (x, y) = (b.insert(sample(&k1, T)).unwrap(), b.insert(sample(&k2, T)).unwrap());
        assert!(b.rename(&[(x, k2.clone()), (y, k1.clone())]));
        assert_eq!((b.find(&k1), b.find(&k2)), (Some(y), Some(x)));
        let z = b.insert(sample(W, T)).unwrap();
        assert!(!b.rename(&[(z, k1.clone())]), "目标键上有不动的记录");
        assert_eq!(b.find(W), Some(z));
        b.audit().unwrap();
    }

    fn quoted(env: &[(&str, &str)]) -> PreopenSettings {
        let mut e: crate::config::Env = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        e.insert("PREOPEN_15M".into(), "on".into());
        e.insert("PREOPEN_MARKETS".into(), "btc5".into());
        PreopenSettings::from_env(&e, true).unwrap()
    }

    #[test]
    fn levels_wanted() {
        let card = CardId::of_key("BTC-5M").unwrap();
        let s = quoted(&[("PREOPEN_LEVELS", "48x20,47x40"), ("PREOPEN_DEEP_AHEAD_MINUTES", "60")]);
        let mut b = Book::default();
        let near = T - 30 * 60_000;
        let far = T - 120 * 60_000;
        let want = |b: &Book, now| b.wanted_levels(W, card, T, &s, now, |_| false).0.iter().map(|x| x.1).collect::<Vec<_>>();
        assert_eq!((want(&b, far), want(&b, near)), (vec![0], vec![0, 1, 2]));
        // 挂着的不再要
        let id = b.insert(sample(W, T)).unwrap();
        assert_eq!(want(&b, near), [1, 2]);
        // 撤下来、在等核对：先不挂，计入等待
        b.touch(id, |p| p.phase = Phase::Closing);
        assert_eq!(b.wanted_levels(W, card, T, &s, near, |_| false).1, 1);
        // 核对完没成交：可以重新挂；失败满 5 次就不挂了
        b.touch(id, |p| {
            (p.phase, p.accounted) = (Phase::Closed, true);
            p.legs_mut().for_each(|(_, l)| l.state = LegState::Final);
        });
        assert_eq!(want(&b, near), [0, 1, 2]);
        for n in 1..5 {
            let mut old = (**b.get(id).unwrap()).clone();
            old.slug = format!("{W}@{n}").into();
            old.attempt = n;
            b.insert(old).unwrap();
        }
        assert_eq!((want(&b, near), b.strikes(W), b.next_attempt(W)), (vec![1, 2], 5, 5));
        b.audit().unwrap();
    }

    #[test]
    fn the_same_price_is_never_quoted_twice() {
        let card = CardId::of_key("BTC-5M").unwrap();
        let mut b = Book::default();
        // 第一档成交后留在 49¢；档位表在上面插了一档，49¢×10 变成第 2 档
        let id = b.insert(sample(W, T)).unwrap();
        b.touch(id, |p| p.apply_fill(Side::Up, 10, 10, 1).unwrap());
        let s = quoted(&[("PREOPEN_PRICE_CENTS", "50"), ("PREOPEN_SHARES", "10"), ("PREOPEN_LEVELS", "49x10,48x20")]);
        let got: Vec<u32> = b.wanted_levels(W, card, T, &s, T - 1_800_000, |_| false).0.iter().map(|x| x.1).collect();
        assert_eq!(got, [2]);
        assert_eq!(b.market_bids(W, "501", false), Usd::cents(490));
        assert_eq!(b.traded_between(0, 2), (Shares::whole(10), Usd::cents(490)));
    }
}
