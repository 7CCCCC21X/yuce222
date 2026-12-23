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
    /// 场次 → 其中按旧档位表保持原样的记录：清完之前不往这一场加档。
    pub frozen: HashMap<Arc<str>, Vec<Rid>>,
}

impl State {
    /// 这一场还有按旧档位表留着的单。
    pub fn frozen_window(&mut self, window: &str) -> bool {
        let Some(rows) = self.frozen.get(window) else { return false };
        let held = rows.iter().any(|id| {
            self.kept.get(id) == Some(&Kept::Ladder)
                && self.book.get(*id).is_some_and(|p| p.phase == crate::order::pair::Phase::Active || !p.accounted)
        });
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
    /// 从来不响：只等时间的循环用。
    pub never: Notify,
}

/// 后台任务：统一停止、统一等待、崩溃有记录。
pub struct Tasks {
    stop: watch::Sender<bool>,
    running: Arc<AtomicUsize>,
    idle: Arc<Notify>,
    panics: AtomicU64,
}

impl Default for Tasks {
    fn default() -> Tasks {
        Tasks { stop: watch::Sender::new(false), running: Arc::default(), idle: Arc::default(), panics: AtomicU64::new(0) }
    }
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
    pub dropped: Dropped,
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
    /// 停摆监视用：各环节最近一次成功的时刻。
    pub pulse: crate::recovery::watch::Pulse,
    pub started_ms: i64,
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
            dropped: Dropped::default(),
            bnb: Mutex::default(),
            quotes: p.quotes,
            timer,
            bells: Bells::default(),
            tasks: Tasks::default(),
            latest: Mutex::default(),
            sweeps: Default::default(),
            redeem: Default::default(),
            recon: Default::default(),
            pulse: Default::default(),
            started_ms: now,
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

    /// 用当前状态做一次判断。
    pub fn judge<R>(&self, st: &State, live: &Live, f: impl FnOnce(&Judge) -> R) -> R {
        let cooling = self.api.pick_key(Group::Place).budget.cooling(Group::Place).map(|c| c.to_string());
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

    /// 起一个后台任务。崩溃时写日志，不影响其他任务。
    pub fn spawn(&self, on: &Handle, name: &'static str, f: impl Future<Output = ()> + Send + 'static) {
        self.tasks.running.fetch_add(1, Ordering::AcqRel);
        let guard = Running(self.tasks.running.clone(), self.tasks.idle.clone());
        on.spawn(async move {
            let _guard = guard;
            if AssertUnwindSafe(f).catch_unwind().await.is_err() {
                tracing::error!("任务“{name}”崩溃了，已单独停下，其余照常");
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
        self.spawn(on, name, async move {
            while !me.stopping() {
                let ended = AssertUnwindSafe(make(me.clone())).catch_unwind().await;
                if me.stopping() {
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

    /// 通知所有循环停下。
    pub fn begin_stop(&self) {
        self.lock().gate.stopping = true;
        self.tasks.stop.send_replace(true);
        self.timer.arm(None);
        let b = &self.bells;
        for bell in [&b.scan, &b.place, &b.cancel, &b.account, &b.settle, &b.redeem, &b.ready, &b.house, &b.watch] {
            bell.notify_waiters();
            bell.notify_one();
        }
    }

    /// 等后台任务收尾；返回还没停下的个数。
    pub async fn wait_idle(&self, limit: Duration) -> usize {
        let until = Instant::now() + limit;
        loop {
            let left = self.tasks.running.load(Ordering::Acquire);
            if left == 0 || Instant::now() >= until {
                return left;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), self.tasks.idle.notified()).await;
        }
    }

    /// 撤单循环最近转过（10 秒内）。
    pub fn cancel_alive(&self) -> bool {
        self.now() - self.pulse.cancel.load(Ordering::Relaxed) < 10_000
    }

    pub fn panics(&self) -> u64 {
        self.tasks.panics.load(Ordering::Relaxed)
    }
    pub fn tasks_running(&self) -> usize {
        self.tasks.running.load(Ordering::Relaxed)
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
        p.legs().for_each(|(_, l)| self.dropped.note(l.hash.clone()));
        Some(p)
    }
}
