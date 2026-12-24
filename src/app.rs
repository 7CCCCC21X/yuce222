//! 组装和启停：配置、账本、运行时、各个循环。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::runtime::{Handle, Runtime};

use crate::config::{Config, Env};
use crate::control::{limits_of, merged, saved_env, Control, SAVED};
use crate::engine::{Engine, Parts};
use crate::metrics::Metrics;
use crate::network::api::{OrderRow, Predict};
use crate::network::http_client::Http;
use crate::network::rpc::Chain;
use crate::notify::Notes;
use crate::order::pair::{LegState, Phase};
use crate::recovery::{adopt, restore};
use crate::risk::halt::Quotes;
use crate::signing::order::amounts;
use crate::signing::Wallet;
use crate::storage::backup::stem_of;
use crate::storage::lock::{lock_path, InstanceLock};
use crate::storage::{Loaded, Store};
use crate::util::clock::Clock;

/// 撤单专用的单线程运行时，跑在自己的系统线程上。
struct Urgent {
    handle: Handle,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Urgent {
    fn start(cpu: Option<usize>) -> Result<Urgent, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let handle = rt.handle().clone();
        let (stop, wait) = tokio::sync::oneshot::channel::<()>();
        let run = move || {
            crate::scheduler::sharpen(cpu);
            let _ = rt.block_on(wait);
            rt.shutdown_timeout(Duration::from_millis(200));
        };
        let thread = std::thread::Builder::new().name("cancel".into()).spawn(run).map_err(|e| e.to_string())?;
        Ok(Urgent { handle, stop: Some(stop), thread: Some(thread) })
    }
}

impl Drop for Urgent {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 启动参数。`clock`、`quotes` 只有测试会换。
pub struct Boot {
    pub env: Env,
    pub clock: Clock,
    /// 读股票行情（测试时关掉）。
    pub quotes: bool,
}

pub struct App {
    pub eng: Arc<Engine>,
    pub control: Arc<Control>,
    /// 提醒的出口，交给 Telegram。
    pub inbox: Option<tokio::sync::mpsc::Receiver<String>>,
    /// 上次运行时还没过期的控制台登录。
    pub web_sessions: Option<Value>,
    core: Option<Runtime>,
    urgent: Urgent,
    side: Option<Runtime>,
    _lock: InstanceLock,
}

impl App {
    /// 读配置和账本，接管已有挂单，启动全部循环。
    pub fn start(boot: Boot) -> Result<App, String> {
        let base = boot.env;
        let first = Config::load(&base);
        let lock = InstanceLock::acquire(&lock_path(&first.db))?;
        let metrics = Arc::new(Metrics::default());
        let (store, loaded) = Store::open(&first.db, first.db_sync, boot.clock.clone(), metrics.clone())?;
        let saved = saved_env(loaded.settings.get(SAVED));
        let config = Config::load(&merged(&base, &saved));
        crate::market::cards::use_testnet_links(config.identity.chain_id == 97);
        let threads = |name: &str, n: usize| {
            // 算口令、复盘这些重活最多同时四件：再多就是有人在捣乱
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(n)
                .max_blocking_threads(4)
                .thread_name(name)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
        };
        // 0 = 按核数：至少两个（扫描在解析应答时下单不用等它），再多也用不上
        let auto = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 4);
        let core = threads("core", if config.core_threads == 0 { auto } else { config.core_threads })?;
        let side = threads("side", 2)?;
        let urgent = Urgent::start(config.cancel_cpu)?;

        let wallet = match Wallet::from_config(&config.secrets, &config.identity)? {
            Some(w) if !config.dry_run => w,
            _ => Wallet::ephemeral(config.identity.chain_id), // 模拟运行、还没配私钥：临时钱包，签出来的单不会发出去
        };
        let wallet = Arc::new(wallet);
        let dry = config.dry_run;
        // 账户打不开、账本是别的账户或另一种模式的：只开控制台，账本不动
        let (closed, owner) = match config.closed() {
            Some(why) => (why, None),
            None => match owner(&loaded, dry, wallet.maker_text(), config.identity.chain_id) {
                Ok(o) => (String::new(), o),
                Err(why) => (why, None),
            },
        };
        let shut = !closed.is_empty();
        let http = Http::new(core.handle());
        let api = Predict::new(
            &config.api_base,
            &config.secrets.api_keys,
            wallet.clone(),
            dry,
            limits_of(&config),
            config.orders_page,
            boot.clock.clone(),
            metrics.clone(),
            core.handle(),
            &urgent.handle,
        )?;
        if shut {
            api.close();
        }
        let chain = Chain::new(http.clone(), config.secrets.rpc_urls.clone(), wallet.clone(), dry || shut, metrics.clone());
        let (notes, inbox) = Notes::new(boot.clock.clone());
        let (state, settings, warnings) = restore(loaded, store.clone());
        let safe = config.safe.clone();
        let enabled = config.preopen.enabled;
        let eng = Engine::new(Parts {
            clock: boot.clock,
            metrics,
            wallet,
            api: Arc::new(api),
            chain: Arc::new(chain),
            store,
            notes,
            config,
            state,
            quotes: Quotes::new(boot.quotes.then_some(http)),
            closed,
            core: core.handle().clone(),
            urgent: urgent.handle.clone(),
        })
        .map_err(|e| format!("定时线程起不来：{e}"))?;
        for w in warnings {
            eng.notes.tell(&format!("db:{w}"), format!("⚠️ {w}"));
        }
        if !safe.is_empty() && !shut {
            eng.notes.tell("safe", format!("⚠️ 安全模式：有变量读不通，不下单，已挂的照样撤。改好后重启：\n{safe}"));
        }
        eng.redeem.load(&settings);
        eng.recon.load(settings.get(crate::reconcile::TOLD));
        eng.lock().gate.winding = !enabled;
        if shut {
            eng.lock().gate.not_ready = format!("账户没有打开：{}", eng.closed);
            eng.notes.tell("safe:closed", format!("🛑 {}", eng.closed_words()));
        } else {
            if let Some(mark) = owner {
                eng.store.set(OWNER, Some(&mark));
            }
            if dry {
                seed_paper(&eng);
            } else {
                eng.lock().gate.not_ready = "正在登录".into();
            }
            adopt(&eng);
            eng.check_stops();
        }
        let control = Control::new(eng.clone(), base, saved, settings.get("control_log"));
        let web_sessions = settings.get("web_sessions").cloned();
        let app = App { eng, control, inbox: Some(inbox), web_sessions, core: Some(core), urgent, side: Some(side), _lock: lock };
        app.run_loops();
        Ok(app)
    }

    fn run_loops(&self) {
        let e = &self.eng;
        let core = &e.core.clone();
        e.supervise(self.side(), "停摆监视", crate::recovery::watch::run);
        e.supervise(self.side(), "备份", backup_loop);
        e.supervise(self.side(), "三组模拟", crate::lab::run);
        if !e.closed.is_empty() {
            return;
        }
        e.supervise(&e.urgent.clone(), "撤单", crate::cancel::run);
        e.supervise(core, "登录", crate::account::ready_loop);
        e.supervise(core, "账户快照", crate::account::run);
        e.supervise(core, "市场发现", crate::discovery::run);
        e.supervise(core, "下单派发", crate::order::place::run);
        e.supervise(core, "成交结算", crate::settlement::run);
        e.supervise(core, "日常整理", crate::settlement::housekeeping);
        e.supervise(core, "停牌保护", crate::risk::halt::run);
        e.supervise(core, "自动领取", redeem_loop);
        e.supervise(core, "对账", crate::reconcile::run);
    }

    /// 控制台、Telegram 用的运行时，和交易分开。
    pub fn side(&self) -> &Handle {
        self.side.as_ref().expect("运行中").handle()
    }

    /// 停止：挂着的单留在盘口（签名到期兜底，下次启动接管），账本写完再退出。
    pub fn stop(self) -> usize {
        self.halt(true)
    }

    /// 测试用：相当于进程被杀，不做任何收尾。
    #[doc(hidden)]
    pub fn kill(self) -> usize {
        self.halt(false)
    }

    fn halt(mut self, tidy: bool) -> usize {
        let eng = self.eng.clone();
        tracing::info!("正在停止：挂着的 {} 场留在盘口，下次启动时接管", eng.lock().book.active_count());
        eng.begin_stop();
        let side = self.side.take();
        let left = match &side {
            Some(rt) => rt.block_on(async {
                if !tidy {
                    eng.finish_stop();
                }
                // 撤单循环还在跑：收尾这几秒里到点的照撤
                let left = eng.wait_idle(Duration::from_secs(8), false).await;
                if tidy && eng.closed.is_empty() {
                    // 重启前后有十几秒没人看着：这期间就要到点的先撤掉
                    let now = eng.now();
                    let soon = eng.lock().book.cancel_due(now + RESTART_GAP_MS);
                    if !soon.is_empty() {
                        tracing::info!("程序要停了，马上到点的 {} 档先撤掉", soon.len());
                        eng.withdraw(soon, crate::cancel::ON_TIME, true, Some(Duration::from_secs(3))).await;
                    }
                }
                eng.finish_stop();
                let left = left + eng.wait_idle(Duration::from_secs(3), true).await;
                let _ = tokio::time::timeout(Duration::from_secs(10), eng.store.flush()).await;
                left
            }),
            None => 0,
        };
        eng.api.stop();
        eng.store.stop();
        for rt in [self.core.take(), side].into_iter().flatten() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
        let _ = &self.urgent;
        left
    }
}

async fn redeem_loop(eng: Arc<Engine>) {
    crate::settlement::redeem::run(eng).await
}

/// 停止再启动大约要这么久没人撤单。
const RESTART_GAP_MS: i64 = 15_000;

/// 账本归属的记号存在这个键下。
pub const OWNER: &str = "ledger_owner";

/// 核对账本是谁的：模拟的和真实的、不同账户的不能混着用。返回要新写的记号；对不上时返回原因。
fn owner(l: &Loaded, dry: bool, maker: &str, chain: u64) -> Result<Option<Value>, String> {
    let mode = |dry: bool| if dry { "模拟运行" } else { "真实环境" };
    let mine = serde_json::json!({"dry": dry, "maker": if dry { "" } else { maker }, "chain": chain});
    let Some(old) = l.settings.get(OWNER) else { return Ok(Some(mine)) };
    let text = |k: &str| old.get(k).and_then(Value::as_str).unwrap_or("");
    let was_dry = old.get("dry").and_then(Value::as_bool) == Some(true);
    if was_dry != dry {
        return Err(format!(
            "这份账本是{}写的，现在是{}，不能混用：检查 PREOPEN_DB / PREOPEN_DRY_DB，或恢复备份时是不是拿错了",
            mode(was_dry),
            mode(dry)
        ));
    }
    if dry || text("maker").eq_ignore_ascii_case(maker) && old.get("chain").and_then(Value::as_u64) == Some(chain) {
        return Ok(None);
    }
    let open = l.pairs.iter().filter(|p| !p.accounted).count();
    if open > 0 {
        return Err(format!(
            "账本里还有 {open} 档没结清的单是账户 {} 的，现在配置的是 {maker}：换回原来的私钥和账户等它们结清，或者给新账户另设一个 PREOPEN_DB",
            text("maker")
        ));
    }
    tracing::warn!("换了账户：{} → {maker}。当天盈亏里可能还有旧账户的", text("maker"));
    Ok(Some(mine))
}

/// 模拟运行重启后，把账本里还挂着的模拟单放回模拟挂单簿。
fn seed_paper(eng: &Engine) {
    if !eng.api.is_dry() {
        return; // 真实账本里的单绝不能进模拟挂单簿
    }
    for p in eng.pick_working(|_, _, p| (p.phase != Phase::Closed).then(|| p.clone())) {
        let Ok(money) = amounts(p.v2, p.price, p.shares) else { continue };
        for (_, l) in p.legs().filter(|(_, l)| l.state == LegState::Open) {
            eng.api.paper.seed(OrderRow {
                id: l.id.clone(),
                hash: l.hash.to_string(),
                status: "OPEN".into(),
                amount: money.taker,
                filled: l.filled.0,
                bid: true,
                stake: money.maker,
                market_id: p.market_id.to_string(),
                token: l.token.to_string(),
                v2: p.v2,
                ..Default::default()
            });
        }
    }
}

/// 每 6 小时备份一次账本。
async fn backup_loop(eng: Arc<Engine>) {
    const EVERY_MS: i64 = 6 * 3_600_000;
    let live = eng.live();
    let stem = stem_of(eng.store.path());
    let newest = crate::storage::backup::list(&live.config.backup_dir, &stem).into_iter().next();
    let age = newest.and_then(|p| std::fs::metadata(p).ok()?.modified().ok()?.elapsed().ok()).map_or(EVERY_MS, |d| d.as_millis() as i64);
    eng.ring_or(&eng.bells.never, (EVERY_MS - age).clamp(60_000, EVERY_MS)).await;
    while !eng.stopping() {
        let c = eng.live();
        match backup_now(&eng, &c.config.backup_dir, "").await {
            Ok(_) => drop(crate::storage::backup::prune(&c.config.backup_dir, &stem, c.config.backup_keep.max(1) as usize)),
            Err(e) => drop(eng.notes.tell("db:backup", format!("⚠️ 账本备份没成：{e}"))),
        }
        eng.ring_or(&eng.bells.never, EVERY_MS).await;
    }
}

pub async fn backup_now(eng: &Engine, dir: &Path, tag: &str) -> Result<std::path::PathBuf, String> {
    // 刚改的先落盘；拷贝用单独的连接和线程，读写线程都不占
    let _ = eng.store.flush().await;
    let (dir, tag, now, path) = (dir.to_path_buf(), tag.to_string(), eng.now(), eng.store.path().to_path_buf());
    let work = move || {
        let c = crate::storage::backup::open(&path)?;
        crate::storage::backup::backup(&c, &dir, &stem_of(&path), now, &tag)
    };
    tokio::task::spawn_blocking(work).await.map_err(|_| "备份线程出错".to_string())?
}
