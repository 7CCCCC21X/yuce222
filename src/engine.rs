//! 引擎：各部分共用的状态、设置的热更新、任务的启动和收尾。
//!
//! 锁的规矩：`state`（账本和闸门）是最里层的锁，拿着它时不再拿别的锁、不等待任何东西；
//! 大量记录的计算在锁外用快照做，写回时再核对。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use futures_util::FutureExt;
use parking_lot::{Mutex, MutexGuard};
use serde::Serialize;
use tokio::runtime::Handle;
use tokio::sync::{watch, Notify};

use crate::account::{Allowances, Dropped};
use crate::config::Config;
use crate::discovery::Discovery;
use crate::metrics::Metrics;
use crate::network::api::Predict;
use crate::network::pacer::Group;
use crate::network::rpc::Chain;
use crate::notify::Notes;
use crate::order::book::{Book, Rid};
use crate::order::pair::Pair;
use crate::order::place::Queue;
use crate::risk::halt::Quotes;
use crate::risk::{trading_trouble, Gate, Judge, StopNews};
use crate::scheduler::Timer;
use crate::signing::Wallet;
use crate::storage::Store;
use crate::util::clock::Clock;
use crate::util::num::Usd;

/// 走一遍全部记录时，一次加锁最多看这么多条。
const SLICE: usize = 256;

/// 一份生效中的设置。
pub struct Live {
    pub config: Config,
    /// 设置版本：预挂设置或日历每变一次加一。
    pub epoch: u64,
    /// 还不能挂单的原因（开关、确认、安全模式）；空 = 可以。
    pub trouble: String,
}

impl Live {
    pub fn new(config: Config, epoch: u64, maker: &str) -> Live {
        let trouble = trading_trouble(&config, maker);
        Live { config, epoch, trouble }
    }
}

/// 保持原样的挂单和设置差在哪里。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kept {
    /// 价格、份数或档位不同。
    Ladder,
    /// 只是签名到期比现在的设置晚。
    Expiry,
}

#[derive(Default)]
pub struct State {
    pub book: Book,
    pub gate: Gate,
    /// 两边请求还没全部应答：由下单那一路收尾，别处不动它。
    pub placing: HashSet<Rid>,
    /// 正在逐张核对；值为真 = 核对期间又有变化，结束后再来一遍。
    pub busy: HashMap<Rid, bool>,
    /// 撤单已发出、还没应答：最近一次发出的时刻。
    pub asking: HashMap<Rid, i64>,
    /// 正在分批慢慢撤的记录。
    pub bulk: HashSet<Rid>,
    pub kept: HashMap<Rid, Kept>,
    pub dropped: Dropped,
    /// 场次 → 其中按旧档位表保持原样的记录：清完之前不往这一场加档。
    pub frozen: HashMap<Arc<str>, Vec<Rid>>,
    /// 正在按新设置重新认领挂着的单：认完之前不知道哪几场要保持原样，先不挂新的。
    pub adopting: u32,
}

/// 从换上新设置之前拿到，认领完再放开；中途出错也会放开。
pub struct Adopting(Arc<Engine>);

impl Adopting {
    pub fn begin(eng: &Arc<Engine>) -> Adopting {
        eng.lock().adopting += 1;
        Adopting(eng.clone())
    }
}

impl Drop for Adopting {
    fn drop(&mut self) {
        self.0.lock().adopting -= 1;
        self.0.bells.scan.notify_one();
        self.0.bells.place.notify_one();
    }
}

impl State {
    /// 同 [`State::frozen_window`]，只看不改。
    pub fn frozen_now(&self, window: &str) -> bool {
        self.frozen.get(window).is_some_and(|rows| rows.iter().any(|id| self.holds_ladder(*id)))
    }
    fn holds_ladder(&self, id: Rid) -> bool {
        self.kept.get(&id) == Some(&Kept::Ladder)
            && self.book.get(id).is_some_and(|p| p.phase == crate::order::pair::Phase::Active || !p.accounted)
    }

    /// 这一场还有按旧档位表留着的单。
    pub fn frozen_window(&mut self, window: &str) -> bool {
        let Some(rows) = self.frozen.get(window) else { return false };
        let held = rows.iter().any(|id| self.holds_ladder(*id));
        if !held {
            self.frozen.remove(window);
        }
        held
    }
}

/// 最近一次发现、下单、撤单的情况，首页显示。
#[derive(Clone, Debug, Default, Serialize)]
pub struct Latest {
    pub found: Option<Seen>,
    pub placed: Option<Seen>,
    pub cancelled: Option<Seen>,
    pub error: Option<(i64, String)>,
    /// 最近一次因为钱不够没挂的说明。
    pub budget: Option<(i64, String)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Seen {
    pub at: i64,
    pub name: String,
    pub ms: f64,
    pub note: String,
}

/// 各循环的叫醒铃。
#[derive(Default)]
pub struct Bells {
    pub scan: Notify,
    pub place: Notify,
    pub cancel: Notify,
    pub account: Notify,
    pub settle: Notify,
    pub redeem: Notify,
    pub ready: Notify,
    pub house: Notify,
    pub watch: Notify,
    /// 模拟的设置变了。
    pub lab: Notify,
    /// 从来不响：只等时间的循环用。
    pub never: Notify,
    /// 测试用：下一次下单在占住位置之后崩溃一次。
    #[doc(hidden)]
    pub trip_up: std::sync::atomic::AtomicBool,
}

/// 后台任务：统一停止、统一等待、崩溃有记录。
///
/// 停止分两步：先停挂单、扫描、结算这些；撤单那一套（跑在单线程的专用运行时上）最后才停，收尾期间到点的照撤。
pub struct Tasks {
    stop: watch::Sender<bool>,
    last: watch::Sender<bool>,
    running: Arc<AtomicUsize>,
    urgent: Arc<AtomicUsize>,
    idle: Arc<Notify>,
    panics: Arc<AtomicU64>,
}

impl Default for Tasks {
    fn default() -> Tasks {
        Tasks {
            stop: watch::Sender::new(false),
            last: watch::Sender::new(false),
            running: Arc::default(),
            urgent: Arc::default(),
            idle: Arc::default(),
            panics: Arc::default(),
        }
    }
}

/// 离开作用域时一定执行，中途崩溃也一样：占着的位置要还回去，不能让一张单从此没人管。
pub struct Finally<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Drop for Finally<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}
pub fn finally<F: FnOnce()>(f: F) -> Finally<F> {
    Finally(Some(f))
}

struct Running(Arc<AtomicUsize>, Arc<Notify>);
impl Drop for Running {
    fn drop(&mut self) {
        if self.0.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.1.notify_waiters();
        }
    }
}

pub struct Engine {
    pub clock: Clock,
    pub metrics: Arc<Metrics>,
    pub wallet: Arc<Wallet>,
    pub api: Arc<Predict>,
    pub chain: Arc<Chain>,
    pub store: Store,
    pub notes: Arc<Notes>,
    pub state: Mutex<State>,
    live: ArcSwap<Live>,
    pub queue: Queue,
    pub disc: Discovery,
    pub allowances: Allowances,
    /// 签名钱包的 BNB 余额和读到的时刻。
    pub bnb: Mutex<Option<(i64, Usd)>>,
    pub quotes: Quotes,
    pub timer: Timer,
    pub bells: Bells,
    pub tasks: Tasks,
    pub latest: Mutex<Latest>,
    pub sweeps: crate::cancel::Sweeps,
    pub redeem: crate::settlement::redeem::Redeem,
    pub recon: crate::reconcile::Reconcile,
    /// 归档了多少条（按天、按卡）。
    pub archived: crate::review::ArchivedCount,
    /// 停摆监视用：各环节最近一次成功的时刻。
    pub pulse: crate::recovery::watch::Pulse,
    /// 三组模拟：只读行情，不发订单。
    pub lab: crate::lab::Lab,
    pub started_ms: i64,
    /// 账户打不开的原因；空 = 正常。打不开时账本一个字都不改，也不跑任何交易循环。
    pub closed: String,
    /// 交易运行时。
    pub core: Handle,
    /// 撤单专用运行时。
    pub urgent: Handle,
}

/// 组装引擎需要的零件。
pub struct Parts {
    pub clock: Clock,
    pub metrics: Arc<Metrics>,
    pub wallet: Arc<Wallet>,
    pub api: Arc<Predict>,
    pub chain: Arc<Chain>,
    pub store: Store,
    pub notes: Arc<Notes>,
    pub config: Config,
    pub state: State,
    pub quotes: Quotes,
    pub closed: String,
    pub core: Handle,
    pub urgent: Handle,
}

impl Engine {
    pub fn new(p: Parts) -> std::io::Result<Arc<Engine>> {
        let spin = Duration::from_micros(p.config.cancel_spin_us as u64);
        let timer = Timer::start(spin, p.config.cancel_cpu)?;
        let now = p.clock.now_ms();
        let live = Live::new(p.config, 1, p.wallet.maker_text());
        p.notes.set_on(live.config.notify);
        Ok(Arc::new(Engine {
            clock: p.clock,
            metrics: p.metrics,
            wallet: p.wallet,
            api: p.api,
            chain: p.chain,
            store: p.store,
            notes: p.notes,
            state: Mutex::new(p.state),
            live: ArcSwap::from_pointee(live),
            queue: Queue::default(),
            disc: Discovery::default(),
            allowances: Allowances::default(),
            bnb: Mutex::default(),
            quotes: p.quotes,
            timer,
            bells: Bells::default(),
            tasks: Tasks::default(),
            latest: Mutex::default(),
            sweeps: Default::default(),
            redeem: Default::default(),
            recon: Default::default(),
            archived: Default::default(),
            pulse: Default::default(),
            lab: Default::default(),
            started_ms: now,
            closed: p.closed,
            core: p.core,
            urgent: p.urgent,
        }))
    }

    pub fn now(&self) -> i64 {
        self.clock.now_ms()
    }
    pub fn live(&self) -> Arc<Live> {
        self.live.load_full()
    }
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    /// 换上新的设置，返回新版本。预挂设置、日历没变时版本不变，已经排好的候选照旧有效。
    pub fn set_live(&self, config: Config) -> (Arc<Live>, bool) {
        let old = self.live();
        let changed = old.config.preopen != config.preopen || old.config.calendar != config.calendar;
        self.notes.set_on(config.notify);
        let live = Arc::new(Live::new(config, old.epoch + changed as u64, self.wallet.maker_text()));
        self.live.store(live.clone());
        (live, changed)
    }

    /// 分小段加锁走一遍记录，挑出 `pick` 要的。每段只占锁几十微秒，走完上万条也不会让撤单等它。
    /// `next`：从某个编号起的记录；`pick` 在锁里执行，只看这一条，别做重的事。
    fn walk<T>(
        &self,
        next: impl for<'a> Fn(&'a Book, Rid) -> Box<dyn Iterator<Item = (Rid, &'a Arc<Pair>)> + 'a>,
        mut pick: impl FnMut(&State, Rid, &Arc<Pair>) -> Option<T>,
    ) -> Vec<T> {
        let (mut out, mut from) = (vec![], 0);
        loop {
            let st = self.lock();
            let mut n = 0;
            for (id, p) in next(&st.book, from).take(SLICE) {
                (from, n) = (id + 1, n + 1);
                out.extend(pick(&st, id, p));
            }
            MutexGuard::unlock_fair(st);
            if n < SLICE {
                return out;
            }
        }
    }

    /// 没结清的记录里挑。
    pub fn pick_working<T>(&self, pick: impl FnMut(&State, Rid, &Arc<Pair>) -> Option<T>) -> Vec<T> {
        self.walk(|b, from| Box::new(b.working_from(from)), pick)
    }
    /// 有过成交的记录里挑。
    pub fn pick_filled<T>(&self, pick: impl FnMut(&State, Rid, &Arc<Pair>) -> Option<T>) -> Vec<T> {
        self.walk(|b, from| Box::new(b.filled_from(from)), pick)
    }
    /// 全部记录里挑。
    pub fn pick_all<T>(&self, pick: impl FnMut(&State, Rid, &Arc<Pair>) -> Option<T>) -> Vec<T> {
        self.walk(|b, from| Box::new(b.from(from)), pick)
    }

    /// 用当前状态做一次判断。
    pub fn judge<R>(&self, st: &State, live: &Live, f: impl FnOnce(&Judge) -> R) -> R {
        let cooling = self.api.trouble(Group::Place);
        let unwritten = self.store.failing().map(|(_, why)| why);
        f(&Judge { gate: &st.gate, book: &st.book, live, now: self.now(), cooling, unwritten })
    }

    /// 暂时不挂新单的原因。
    pub fn hold(&self) -> Option<String> {
        let live = self.live();
        let st = self.lock();
        self.judge(&st, &live, |j| j.hold())
    }

    /// 整个不挂的原因（停止、暂停、止损、未就绪）。
    pub fn blocked(&self) -> Option<String> {
        let live = self.live();
        let st = self.lock();
        self.judge(&st, &live, |j| j.blocked())
    }

    pub fn note_error(&self, text: impl Into<String>) {
        let text = text.into();
        tracing::warn!("{text}");
        self.latest.lock().error = Some((self.now(), text));
    }

    /// 重新判断三种止损线：触发的落盘、通知、马上撤单。每次记下亏损之后都要调用。
    pub fn check_stops(&self) {
        let live = self.live();
        let now = self.now();
        let mut news: Vec<StopNews> = vec![];
        {
            let mut guard = self.lock();
            let st = &mut *guard;
            for (key, n) in [
                ("killed", st.gate.check_kill(&st.book, &live, now)),
                ("loss_stop", st.gate.check_loss(&st.book, &live, now)),
                ("card_stops", st.gate.check_cards(&st.book, &live, now)),
            ] {
                if n.changed {
                    let value = match key {
                        "killed" => st.gate.kill.as_ref().map(|t| t.to_json()).unwrap_or(serde_json::json!({})),
                        "loss_stop" => st.gate.loss.as_ref().map(|t| t.to_json()).unwrap_or(serde_json::json!({})),
                        _ => st.gate.cards_json(),
                    };
                    self.store.set(key, Some(&value));
                }
                news.push(n);
            }
        }
        if news.iter().any(|n| n.changed) {
            self.bells.cancel.notify_one();
            self.bells.scan.notify_one();
        }
        for (key, text) in news.into_iter().flat_map(|n| n.said) {
            self.notes.tell(&key, text);
        }
    }

    // --- 任务 -------------------------------------------------------------------------------------------------

    pub fn stopping(&self) -> bool {
        *self.tasks.stop.borrow()
    }

    /// 等到程序停止。
    pub async fn stopped(&self) {
        let mut rx = self.tasks.stop.subscribe();
        let _ = rx.wait_for(|s| *s).await;
    }

    /// 停止的最后一步到了：只有撤单那一套看这个。
    pub fn finished(&self) -> bool {
        *self.tasks.last.borrow()
    }
    pub async fn until_finished(&self) {
        let mut rx = self.tasks.last.subscribe();
        let _ = rx.wait_for(|s| *s).await;
    }

    /// 起一个后台任务。崩溃时记数、提醒，不影响其他任务。
    pub fn spawn(&self, on: &Handle, name: &'static str, f: impl Future<Output = ()> + Send + 'static) {
        let urgent = on.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread;
        let count = if urgent { &self.tasks.urgent } else { &self.tasks.running };
        count.fetch_add(1, Ordering::AcqRel);
        let guard = Running(count.clone(), self.tasks.idle.clone());
        let (panics, notes) = (self.tasks.panics.clone(), self.notes.clone());
        on.spawn(async move {
            let _guard = guard;
            if AssertUnwindSafe(f).catch_unwind().await.is_err() {
                panics.fetch_add(1, Ordering::Relaxed);
                notes.tell(
                    &format!("stall:once:{name}"),
                    format!("⚠️ 内部任务“{name}”有一次崩溃了，其余照常；涉及的单由撤单循环接着核对。请把日志发给开发者"),
                );
            }
        });
    }

    /// 起一个常驻循环：意外结束或崩溃后 1 秒重新开始，并提醒。
    pub fn supervise<F, Fut>(self: &Arc<Self>, on: &Handle, name: &'static str, make: F)
    where
        F: Fn(Arc<Engine>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let me = self.clone();
        let urgent = on.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread;
        let over = move |e: &Engine| if urgent { e.finished() } else { e.stopping() };
        self.spawn(on, name, async move {
            while !over(&me) {
                let ended = AssertUnwindSafe(make(me.clone())).catch_unwind().await;
                if over(&me) {
                    return;
                }
                me.tasks.panics.fetch_add(ended.is_err() as u64, Ordering::Relaxed);
                me.notes.tell(
                    &format!("stall:task:{name}"),
                    format!(
                        "⚠️ 内部任务“{name}”意外{}，1 秒后自动重新开始。挂着的单到点照撤。",
                        if ended.is_err() { "崩溃" } else { "结束" }
                    ),
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// 通知各循环停下；撤单照跑，等到 [`Engine::finish_stop`]。
    pub fn begin_stop(&self) {
        self.lock().gate.stopping = true;
        self.tasks.stop.send_replace(true);
        let b = &self.bells;
        for bell in [&b.scan, &b.place, &b.account, &b.settle, &b.redeem, &b.ready, &b.house, &b.watch, &b.lab] {
            bell.notify_waiters();
            bell.notify_one();
        }
    }

    /// 最后一步：撤单那一套也停下。
    pub fn finish_stop(&self) {
        self.tasks.last.send_replace(true);
        self.timer.arm(None);
        self.bells.cancel.notify_one();
    }

    /// 等后台任务收尾；`urgent` = 等撤单那一套，否则等其余的。返回还没停下的个数。
    pub async fn wait_idle(&self, limit: Duration, urgent: bool) -> usize {
        let until = Instant::now() + limit;
        let count = if urgent { &self.tasks.urgent } else { &self.tasks.running };
        loop {
            let left = count.load(Ordering::Acquire);
            if left == 0 || Instant::now() >= until {
                return left;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), self.tasks.idle.notified()).await;
        }
    }

    /// 撤单循环最近转过（10 秒内）。
    pub fn cancel_alive(&self) -> bool {
        !self.closed.is_empty() || self.now() - self.pulse.cancel.load(Ordering::Relaxed) < 10_000
    }

    /// 账户打不开时的说明：还有多少单没人管、最晚什么时候自动失效。
    pub fn closed_words(&self) -> String {
        let now = self.now();
        let left = self.pick_working(|_, _, p| Some((p.resting(now), p.rest_until())).filter(|x| x.0 > 0));
        let rest = match left.iter().map(|x| x.1).max() {
            Some(last) => format!(
                "账本里还有 {} 张单可能挂着，本程序现在撤不了，要靠签名到期自动失效（最晚 {}）",
                left.iter().map(|x| x.0).sum::<usize>(),
                crate::util::time::stamp(last, false)
            ),
            None => "账本里没有挂着的单".into(),
        };
        format!("账户没有打开：{}。不会挂新单，账本原样没动；{rest}。改好配置后马上重启本程序", self.closed)
    }

    pub fn panics(&self) -> u64 {
        self.tasks.panics.load(Ordering::Relaxed)
    }
    pub fn tasks_running(&self) -> usize {
        self.tasks.running.load(Ordering::Relaxed) + self.tasks.urgent.load(Ordering::Relaxed)
    }

    /// 等一只铃，最多等 `ms`；停止时马上返回。
    pub async fn ring_or(&self, bell: &Notify, ms: i64) {
        tokio::select! {
            _ = bell.notified() => {}
            _ = self.clock.sleep_ms(ms.max(0)) => {}
            _ = self.stopped() => {}
        }
    }

    /// 从账本删掉一条从没发出去的记录。
    pub fn drop_row(&self, st: &mut State, id: Rid) -> Option<Arc<Pair>> {
        st.kept.remove(&id);
        st.asking.remove(&id);
        let p = st.book.remove(id, true)?;
        p.legs().for_each(|(_, l)| st.dropped.note(l.hash.clone()));
        Some(p)
    }
}
