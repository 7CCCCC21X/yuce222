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
use crate::storage::lock::{lock_path, InstanceLock};
use crate::storage::Store;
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
        let threads = |name: &str, n: usize| {
            tokio::runtime::Builder::new_multi_thread().worker_threads(n).thread_name(name).enable_all().build().map_err(|e| e.to_string())
        };
        let core = threads("core", config.core_threads.max(1))?;
        let side = threads("side", 2)?;
        let urgent = Urgent::start(config.cancel_cpu)?;

        let wallet = match Wallet::from_config(&config.secrets, &config.identity)? {
            Some(w) if !config.dry_run => w,
            _ => Wallet::ephemeral(config.identity.chain_id), // 模拟运行、还没配私钥：临时钱包，签出来的单不会发出去
        };
        let wallet = Arc::new(wallet);
        let dry = config.dry_run || config.secrets.private_key.is_none();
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
        let chain = Chain::new(http.clone(), config.secrets.rpc_urls.clone(), wallet.clone(), dry, metrics.clone());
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
            core: core.handle().clone(),
            urgent: urgent.handle.clone(),
        })
        .map_err(|e| format!("定时线程起不来：{e}"))?;
        for w in warnings {
            eng.notes.tell(&format!("db:{w}"), format!("⚠️ {w}"));
        }
        if !safe.is_empty() {
            eng.notes.tell("safe", format!("⚠️ 安全模式：有变量读不通，不下单，已挂的照样撤。改好后重启：\n{safe}"));
        }
        eng.redeem.load(&settings);
        eng.recon.load(settings.get(crate::reconcile::TOLD));
        if dry {
            seed_paper(&eng);
        } else {
            eng.lock().gate.not_ready = "正在登录".into();
        }
        eng.lock().gate.winding = !enabled;
        adopt(&eng);
        eng.check_stops();
        let control = Control::new(eng.clone(), base, saved, settings.get("control_log"));
        let app = App { eng, control, inbox: Some(inbox), core: Some(core), urgent, side: Some(side), _lock: lock };
        app.run_loops();
        Ok(app)
    }

    fn run_loops(&self) {
        let e = &self.eng;
        let core = &e.core.clone();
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
        e.supervise(self.side(), "停摆监视", crate::recovery::watch::run);
        e.supervise(self.side(), "备份", backup_loop);
    }

    /// 控制台、Telegram 用的运行时，和交易分开。
    pub fn side(&self) -> &Handle {
        self.side.as_ref().expect("运行中").handle()
    }

    /// 停止：挂着的单留在盘口（签名到期兜底，下次启动接管），账本写完再退出。
    pub fn stop(mut self) -> usize {
        let eng = self.eng.clone();
        tracing::info!("正在停止：挂着的 {} 场留在盘口，下次启动时接管", eng.lock().book.active_count());
        eng.begin_stop();
        let side = self.side.take();
        let left = match &side {
            Some(rt) => rt.block_on(async {
                let left = eng.wait_idle(Duration::from_secs(8)).await;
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

/// 模拟运行重启后，把账本里还挂着的模拟单放回模拟挂单簿。
fn seed_paper(eng: &Engine) {
    let st = eng.lock();
    for (_, p) in st.book.working().filter(|(_, p)| p.phase != Phase::Closed) {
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
    let newest = crate::storage::backup::list(&live.config.backup_dir).into_iter().next();
    let age = newest.and_then(|p| std::fs::metadata(p).ok()?.modified().ok()?.elapsed().ok()).map_or(EVERY_MS, |d| d.as_millis() as i64);
    eng.ring_or(&eng.bells.never, (EVERY_MS - age).clamp(60_000, EVERY_MS)).await;
    while !eng.stopping() {
        let c = eng.live();
        match backup_now(&eng, &c.config.backup_dir, "").await {
            Ok(_) => drop(crate::storage::backup::prune(&c.config.backup_dir, c.config.backup_keep.max(1) as usize)),
            Err(e) => drop(eng.notes.tell("db:backup", format!("⚠️ 账本备份没成：{e}"))),
        }
        eng.ring_or(&eng.bells.never, EVERY_MS).await;
    }
}

pub async fn backup_now(eng: &Engine, dir: &Path, tag: &str) -> Result<std::path::PathBuf, String> {
    let (dir, tag, now) = (dir.to_path_buf(), tag.to_string(), eng.now());
    eng.store.on_reader(move |c| crate::storage::backup::backup(c, &dir, now, &tag)).await.map_err(|_| "读线程已停止".to_string())?
}

/// 进程环境变量，加上 `<名字>_FILE` 指向的密钥文件。
pub fn process_env() -> Result<Env, String> {
    let mut env: Env = std::env::vars().collect();
    crate::config::read_secret_files(&mut env)?;
    Ok(env)
}

/// 设置表里的一个值（测试用）。
pub fn setting(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_string)
}
