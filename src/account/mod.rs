//! 账户：挂单和余额快照、授权额度、登录和账户归属核对、来历不明的挂单。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::OnceCell;

use crate::engine::Engine;
use crate::metrics::Stage;
use crate::network::api::{ApiError, ErrKind, OrderRow};
use crate::network::pacer::Group;
use crate::order::pair::{FillNews, LegState, Phase};
use crate::risk::{Snap, Stranger};
use crate::signing::contracts::Venue;
use crate::signing::order::salt;
use crate::util::num::{Cents, Shares, Usd, CENT_WEI, WEI};
use crate::util::text::brief;
use crate::util::time::beijing_day;

/// 快照每页的节奏。
const PAGE_MS: f64 = 1_500.0;
const PAGE_MIN_MS: f64 = 250.0;
const FAILED_WAIT_MS: i64 = 10_000;
/// 授权额度多新直接用，多旧就要先重读。
const ALLOWANCE_MS: i64 = 60_000;
const ALLOWANCE_STALE_MS: i64 = 1_800_000;
/// 本程序发过、账本里却没有的单，看到这么久之后撤掉。
const ORPHAN_MS: i64 = 120_000;
/// 模拟运行用的余额：模拟时签名用临时钱包，不碰真实账户。
pub const DRY_BALANCE: Usd = Usd::whole(10_000);

// --- 授权额度 -------------------------------------------------------------------------------------------------------------

type Read = Arc<OnceCell<Result<u128, String>>>;

#[derive(Default)]
pub struct Allowances {
    known: Mutex<HashMap<Venue, (i64, u128)>>,
    reading: Mutex<HashMap<Venue, Read>>,
    note: Mutex<String>,
}

impl Allowances {
    pub fn known(&self) -> Vec<(&'static str, i64, Usd)> {
        let mut out: Vec<_> =
            self.known.lock().iter().map(|(v, (at, n))| (v.name(), *at, Usd((*n).min(i128::MAX as u128) as i128))).collect();
        out.sort();
        out
    }
    pub fn note(&self) -> String {
        self.note.lock().clone()
    }
}

impl Engine {
    async fn read_allowance(self: &Arc<Self>, venue: Venue) -> Result<u128, String> {
        let cell = self.allowances.reading.lock().entry(venue).or_default().clone();
        let got = cell
            .get_or_init(|| async {
                let amount = self.chain.allowance(venue).await.map_err(|e| e.to_string())?;
                self.allowances.known.lock().insert(venue, (self.now(), amount));
                self.allowances.note.lock().clear();
                Ok(amount)
            })
            .await
            .clone();
        self.allowances.reading.lock().remove(&venue);
        got
    }

    /// 这个交易所的授权额度够不够挂一场；不够或读不到时返回原因。
    pub async fn allowance_ok(self: &Arc<Self>, venue: Venue, need: Usd) -> Result<(), String> {
        if self.api.is_dry() {
            return Ok(());
        }
        let (now, need) = (self.now(), need.0.max(0) as u128);
        let known = self.allowances.known.lock().get(&venue).copied();
        let amount = match known {
            Some((at, n)) if n >= need && now - at <= ALLOWANCE_STALE_MS => {
                if now - at > ALLOWANCE_MS {
                    // 先用旧读数，后台重读
                    let me = self.clone();
                    self.spawn(&self.core, "重读授权额度", async move {
                        if let Err(e) = me.read_allowance(venue).await {
                            *me.allowances.note.lock() =
                                format!("授权额度后台重读没成（{e}），先按 {} 分钟前读到的", (me.now() - at) / 60_000);
                        }
                    });
                }
                n
            }
            _ => self.read_allowance(venue).await.map_err(|e| format!("读不到 {} 的授权额度：{e}", venue.name()))?,
        };
        if amount < need {
            return Err(format!("{} 的 USDT 授权额度不足（{}），先用命令 predict-preopen approve 授权", venue.name(), Usd(amount as i128)));
        }
        Ok(())
    }
}

// --- 快照 -----------------------------------------------------------------------------------------------------------------

/// 快照循环：读完账户全部挂单和余额。节奏按页数定，从一轮开始算起。
pub async fn run(eng: Arc<Engine>) {
    while !eng.stopping() {
        let began = Instant::now();
        let ready = eng.lock().gate.not_ready.is_empty();
        let mut wait = 1_000;
        if ready {
            let done = snapshot(&eng).await;
            let every = eng.lock().gate.snap.every_ms;
            wait = match done {
                Ok(()) => (every - (began.elapsed().as_secs_f64() * 1000.0) as i64).max(1_000),
                Err(e) => {
                    eng.note_error(format!("账户快照：{e}"));
                    every.max(FAILED_WAIT_MS)
                }
            };
            if eng.blocked().is_some() {
                wait = wait.max(15_000); // 停着的时候不用这么勤
            }
        }
        eng.ring_or(&eng.bells.account, wait).await;
    }
}

async fn snapshot(eng: &Arc<Engine>) -> Result<(), String> {
    let live = eng.live();
    let started = eng.now();
    let began = Instant::now();
    eng.lock().gate.snap.started = started;
    let orders = async {
        let v2 = live.config.preopen.predict_protocol || !eng.pick_working(|_, _, p| p.v2.then_some(())).is_empty();
        let (mut rows, mut pages) = eng.api.open_orders(false).await.map_err(|e| e.to_string())?;
        if v2 {
            let (more, n) = eng.api.open_orders(true).await.map_err(|e| format!("新协议挂单：{e}"))?;
            rows.extend(more);
            pages += n;
        }
        if let Some(bad) = rows.iter().find(|r| r.bid && (r.amount == 0 || r.filled > r.amount)) {
            return Err(format!("账户订单 #{} 缺少有效数量", bad.id));
        }
        Ok((rows, pages))
    }
    .await;
    let failed = |e: String| {
        let mut st = eng.lock();
        st.gate.snap.at = 0;
        st.gate.snap.failed = e.clone();
        e
    };
    let (rows, pages) = orders.map_err(failed)?;
    // 挂单名单读到了就先用上：余额读不到只是不能挂新的，成交和作废照样要管
    apply(eng, &rows, started).await;
    let _old = {
        let listed: HashSet<String> = rows.iter().map(|r| r.id.clone()).collect();
        let mut st = eng.lock();
        st.gate.listed_at = started;
        std::mem::replace(&mut st.gate.listed, listed)
    };
    let balance_at = eng.now();
    let balance = balance(eng).await.map_err(failed)?;
    let read_ms = eng.now() - started;
    eng.metrics.record(Stage::Snapshot, began.elapsed());
    let strangers = strangers(eng, &rows).await;
    let reserved: Usd = rows.iter().filter(|r| r.bid).map(|r| Usd((r.stake as i128) - portion(r.stake, r.filled, r.amount))).sum();
    let pace = eng.api.main().budget.orders_pace();
    let page_ms = if pace > 220.0 { (PAGE_MS * 220.0 / pace).max(PAGE_MIN_MS) } else { PAGE_MS };
    let first = {
        let mut st = eng.lock();
        let done = st.gate.snap.done + 1;
        let snap = Snap {
            at: started,
            failed: String::new(),
            started,
            pages,
            read_ms,
            done,
            every_ms: live.config.preopen.poll_ms.max((pages as f64 * page_ms) as i64),
            balance,
            balance_at,
            reserved,
            orders: rows.len(),
            strangers,
        };
        st.gate.snap = snap;
        while st.gate.spent.front().is_some_and(|(at, _)| *at <= balance_at) {
            st.gate.spent.pop_front();
        }
        done == 1
    };
    if first {
        tracing::info!("第一次账户快照：挂单 {} 张（{pages} 页，{:.1} 秒），余额 {balance}", rows.len(), read_ms as f64 / 1000.0);
    }
    eng.pulse.snapshot.store(eng.now(), std::sync::atomic::Ordering::Relaxed);
    eng.bells.place.notify_one();
    sweep_orphans(eng).await;
    Ok(())
}

/// a × b / c。
fn portion(a: u128, b: u128, c: u128) -> i128 {
    if c == 0 || b == 0 {
        return 0;
    }
    use alloy_primitives::U256;
    (U256::from(a) * U256::from(b) / U256::from(c)).saturating_to::<u128>() as i128
}

async fn balance(eng: &Engine) -> Result<Usd, String> {
    if eng.api.is_dry() {
        return Ok(DRY_BALANCE);
    }
    eng.chain.usdt_balance().await.map(|b| Usd(b.min(i128::MAX as u128) as i128)).map_err(|e| format!("USDT 余额：{e}"))
}

/// 快照里的成交和订单号写进账本；分小段加锁，不挡撤单。`started`：这份名单从什么时候开始读的。
async fn apply(eng: &Arc<Engine>, rows: &[OrderRow], started: i64) {
    let mut learned: Vec<(u64, FillNews)> = vec![];
    let mut back = vec![];
    for part in rows.chunks(200) {
        apply_part(eng, part, started, &mut learned, &mut back);
        tokio::task::yield_now().await;
    }
    if !back.is_empty() {
        eng.notes.tell("db:back", format!("⚠️ {} 张单账本里以为已经了结，账户上却还挂着：马上重新撤。比如 {}", back.len(), back[0]));
        eng.bells.cancel.notify_one();
    }
    for (id, n) in learned {
        eng.learned(id, n);
    }
}

fn apply_part(eng: &Engine, part: &[OrderRow], started: i64, learned: &mut Vec<(u64, FillNews)>, back: &mut Vec<String>) {
    let now = eng.now();
    let today = beijing_day(now);
    let mut st = eng.lock();
    for r in part {
        let Some(id) = st.book.by_hash(&r.hash) else { continue };
        let found = st
            .book
            .get(id)
            .and_then(|p| p.legs().find(|(_, l)| *l.hash == *r.hash || *l.api_hash == *r.hash).map(|(s, l)| (s, l.id == r.id)));
        let Some((side, known)) = found else { continue };
        if st.book.get(id).is_some_and(|p| p.wrongly_done(side, started)) {
            back.push(
                st.book
                    .edit(id, |p| {
                        p.bring_back(side);
                        p.to_string()
                    })
                    .unwrap_or_default(),
            );
        }
        if known && r.filled == 0 {
            continue; // 绝大多数：挂着、没成交
        }
        let news = st.book.edit(id, |p| {
            if let Some(leg) = p.leg_mut(side).filter(|l| l.id.is_empty()) {
                leg.id = r.id.clone();
            }
            p.learn_fill(side, r.amount, r.filled_amount(), now, &today)
        });
        if let Some(Ok(n)) = news.filter(|n| n.as_ref().is_ok_and(|n| !n.more.is_zero())) {
            st.gate.note_spent(now, n.cost);
            learned.push((id, n));
        }
    }
}

/// 从单上写的字段反推：是不是预挂程序（本程序或原 Python 版）挂的。盐由市场、价格、份数、档位算出，对得上就是。
pub fn preopen_made(chain: u64, maker_lower: &str, r: &OrderRow) -> bool {
    let (Ok(want), true) = (r.salt.parse::<u64>(), r.bid && r.amount > 0 && r.expires > 0) else { return false };
    let price = portion(r.stake, WEI as u128, r.amount);
    if price <= 0 || price % CENT_WEI != 0 || price >= WEI {
        return false;
    }
    let (price, shares) = (Cents((price / CENT_WEI) as u8), Shares(r.amount).to_string());
    let hit = |level, attempt| salt(chain, maker_lower, &r.market_id, &r.token, r.expires, price, &shares, level, attempt) == want;
    (0..16).any(|level| (0..64).any(|attempt| hit(level, attempt)))
}

/// 账户上不在本程序账本里的单。
async fn strangers(eng: &Arc<Engine>, rows: &[OrderRow]) -> Vec<Stranger> {
    let now = eng.now();
    let mut unknown: Vec<&OrderRow> = vec![];
    for part in rows.chunks(500) {
        let st = eng.lock();
        unknown.extend(part.iter().filter(|r| st.book.by_hash(&r.hash).is_none() && st.book.by_order_id(r.v2, &r.id).is_none()));
    }
    // 认过的不再认一遍：每认一张最多试一千个盐，约一毫秒；第一次可能有几千张，放到后台线程算
    let before: HashMap<String, (i64, bool)> = eng.lock().gate.snap.strangers.iter().map(|s| (s.id.clone(), (s.since, s.ours))).collect();
    let fresh: Vec<OrderRow> = unknown.iter().filter(|r| !before.contains_key(&r.id)).map(|r| (*r).clone()).collect();
    let ours: HashSet<String> = if fresh.is_empty() {
        HashSet::new()
    } else {
        let (chain, maker) = (eng.wallet.contracts.chain_id, eng.wallet.maker_lower().to_string());
        let find = move || fresh.into_iter().filter(|r| preopen_made(chain, &maker, r)).map(|r| r.id).collect();
        // 算到一半出错时当作都是预挂的：先不开挂，等人看过
        tokio::task::spawn_blocking(find).await.unwrap_or_else(|_| unknown.iter().map(|r| r.id.clone()).collect())
    };
    unknown
        .into_iter()
        .map(|r| Stranger {
            id: r.id.clone(),
            hash: r.hash.clone(),
            market_id: r.market_id.clone(),
            bid: r.bid,
            stake: Usd(r.stake.min(i128::MAX as u128) as i128),
            v2: r.v2,
            since: before.get(&r.id).map_or(now, |b| b.0),
            ours: before.get(&r.id).map_or_else(|| ours.contains(&r.id), |b| b.1),
        })
        .collect()
}

/// 本次运行里发过、后来从账本删掉的单（被判定没发出去）的哈希。
#[derive(Default)]
pub struct Dropped(VecDeque<Arc<str>>);

impl Dropped {
    pub fn note(&mut self, hash: Arc<str>) {
        self.0.push_back(hash);
        while self.0.len() > 4096 {
            self.0.pop_front();
        }
    }
    fn has(&self, hash: &str) -> bool {
        self.0.iter().any(|h| **h == *hash)
    }
}

/// 处理账本里没有的预挂单：
/// 本程序刚发过、误以为没发出去的，2 分钟后撤掉；其余的说明另有一个预挂程序（多半是旧机器人）在用这个账户，先停止新挂并提醒，绝不擅自撤。
async fn sweep_orphans(eng: &Arc<Engine>) {
    let live = eng.live();
    let now = eng.now();
    let (lost, foreign): (Vec<Stranger>, Vec<Stranger>) = {
        let st = eng.lock();
        let (lost, mut foreign): (Vec<Stranger>, Vec<Stranger>) =
            st.gate.snap.strangers.iter().filter(|s| s.ours).cloned().partition(|s| st.dropped.has(&s.hash));
        foreign.retain(|s| !st.gate.foreign_ok.contains(&s.id));
        (lost, foreign)
    };
    let words = if foreign.is_empty() {
        String::new()
    } else {
        format!(
            "账户上有 {} 张预挂单不在本程序的账本里（比如 #{}）：旧机器人可能还在运行，或者账本没有迁移过来。先不挂新的；处理办法见切换方案",
            foreign.len(),
            foreign[0].id
        )
    };
    let changed = {
        let mut st = eng.lock();
        let changed = st.gate.handover != words;
        st.gate.handover = words.clone();
        (changed && !words.is_empty()).then_some(words)
    };
    if let Some(words) = changed {
        eng.notes.tell("handover", format!("⚠️ {words}"));
    }
    let due: Vec<Stranger> = lost.into_iter().filter(|s| now - s.since >= ORPHAN_MS).take(50).collect();
    if due.is_empty() || !live.config.orphan_cancel {
        return;
    }
    let out = remove_strangers(eng, &due).await;
    if !out.removed.is_empty() {
        eng.notes.tell("orphans", format!("🧹 撤掉 {} 张本程序发过、却没有记录的挂单（PREOPEN 孤儿单清理）", out.removed.len()));
    }
}

/// 撤掉一批账本里没有的单。
pub async fn remove_strangers(eng: &Arc<Engine>, list: &[Stranger]) -> crate::cancel::sweep::Outcome {
    use crate::cancel::sweep::{batches, sweep, How, Outcome};
    let mut out = Outcome::default();
    for v2 in [false, true] {
        let ids: Vec<String> = list.iter().filter(|s| s.v2 == v2).map(|s| s.id.clone()).collect();
        if !ids.is_empty() {
            out = out.merge(sweep(eng, v2, batches(v2, ids, 100, false), How::patient()).await);
        }
    }
    out
}

// --- 就绪 -----------------------------------------------------------------------------------------------------------------

/// 登录保鲜、账户归属核对、BNB 余额。
pub async fn ready_loop(eng: Arc<Engine>) {
    let mut checked = false;
    let mut told = false;
    while !eng.stopping() {
        let why = ready(&eng, &mut checked).await;
        let ok = why.is_none();
        let before = {
            let mut st = eng.lock();
            let why = why.clone().unwrap_or_default();
            std::mem::replace(&mut st.gate.not_ready, why)
        };
        if ok {
            eng.pulse.login.store(eng.now(), std::sync::atomic::Ordering::Relaxed);
            if !before.is_empty() || !told {
                tracing::info!("账户就绪：{}", eng.wallet.maker_text());
                for b in [&eng.bells.account, &eng.bells.scan, &eng.bells.place] {
                    b.notify_one();
                }
            }
            told = true;
        } else if let Some(why) = why {
            eng.note_error(format!("账户未就绪：{why}"));
        }
        if !eng.api.is_dry() {
            if let Ok(wei) = eng.chain.bnb_balance().await {
                *eng.bnb.lock() = Some((eng.now(), Usd(wei.min(i128::MAX as u128) as i128)));
            }
        }
        eng.ring_or(&eng.bells.ready, if ok { 60_000 } else { 15_000 }).await;
    }
}

async fn ready(eng: &Arc<Engine>, checked: &mut bool) -> Option<String> {
    if eng.api.is_dry() {
        return None;
    }
    if let Err(e) = eng.api.keep_signed_in().await {
        // 旧凭证还有效时不算没就绪
        if !eng.api.signed_in() {
            return Some(format!("登录 Predict 没成（{e}）"));
        }
    }
    let account = eng.live().config.identity.account?;
    match eng.chain.account_owner(account.into()).await {
        Ok(owner) if owner.is_zero() => {
            *checked = false;
            Some("链上没有这个 Predict 账户的签名记录：地址填错，或账户还没激活（先在网站交易一次）".into())
        }
        Ok(owner) if owner != eng.wallet.signer => {
            *checked = false;
            Some(format!("PREDICT_PRIVATE_KEY 不是这个 Predict 账户的控制钥匙（链上记录的是 {}）", owner.to_checksum(None)))
        }
        Ok(_) => {
            *checked = true;
            None
        }
        // 本次运行核对过的，重读失败不推翻
        Err(_) if *checked => None,
        Err(e) => Some(format!("没能在链上核对账户的控制钥匙：{}", brief(&e.to_string(), 160))),
    }
}

// --- 盯着挂着的单 ---------------------------------------------------------------------------------------------------------

/// 挂着的单：快照里看得到的不用管，看不到的单独读一次。
pub const LOOK_MS: i64 = 5_000;
const LOOK_FIRST_MS: i64 = 10_000;

/// 该单独读记录的挂单，开场近的在前。
pub fn uncovered(eng: &Engine) -> Vec<u64> {
    /// 名单一直读不到时，一轮最多逐张读这么多条：先顾快开场的，额度留给撤单。
    const MOST: usize = 60;
    let now = eng.now();
    let (at, stale) = {
        let st = eng.lock();
        (st.gate.listed_at, st.gate.snap.stale_ms())
    };
    if at == 0 && now - eng.started_ms < 60_000 {
        return vec![]; // 刚启动：第一份名单马上会一次覆盖全部
    }
    let covered = at > 0 && now - at <= stale;
    let mut read = eng.pick_working(|st, id, p| {
        if p.phase != Phase::Active || now - p.checked_ms < LOOK_MS || now - p.created_ms < LOOK_FIRST_MS || st.placing.contains(&id) {
            return None;
        }
        let needs = p.legs().any(|(_, l)| match l.state {
            LegState::Open => !(covered && st.gate.listed.contains(&l.id)),
            LegState::Removed => now >= p.final_read_ms(l, now),
            _ => false,
        });
        needs.then_some((p.start_ms, id))
    });
    read.sort_unstable();
    read.truncate(MOST);
    if !read.is_empty() {
        let mut st = eng.lock();
        for (_, id) in &read {
            st.book.touch(*id, |p| p.checked_ms = now);
        }
    }
    read.into_iter().map(|x| x.1).collect()
}

/// 限流或登录问题引起的失败，不必每张单都再试。
pub fn hopeless(e: &ApiError) -> bool {
    matches!(e.kind, ErrKind::Cooling | ErrKind::Limited | ErrKind::Access | ErrKind::NoLogin)
}

/// 现在能不能读订单。
pub async fn wait_reads(eng: &Engine) {
    while let Some(c) = eng.api.main().budget.cooling(Group::OrderRead) {
        if eng.stopping() {
            return;
        }
        eng.clock.sleep(Duration::from_secs_f64(c.0.min(1.0) + 0.02)).await;
    }
}
