//! 一套完整的程序，接在模拟交易所上：真实的下单路径（真签名、真连接、真落盘），只是对面是本机。

use std::sync::Arc;
use std::time::{Duration, Instant};

use preopen::app::{App, Boot};
use preopen::config::Env;
use preopen::engine::Engine;
use preopen::order::pair::Pair;
use preopen::util::clock::Clock;

use super::sim::Sim;

/// 公开的测试私钥，不对应任何资金。
pub const KEY: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";
pub const MAKER: &str = "0x1a642f0E3c3aF545E7AcBD38b07251B3990914F1";
/// 2026-12-23 周三 13:00 UTC（北京时间 21:00，纽约 08:00）。
pub const NOON: i64 = 1_798_030_800_000;

pub struct Opts {
    pub at: i64,
    pub speed: f64,
    /// 进入提前范围后多久发布。
    pub lag_ms: i64,
    pub ahead_min: i64,
    pub env: Vec<(&'static str, String)>,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { at: NOON, speed: 20.0, lag_ms: 5_000, ahead_min: 30, env: vec![] }
    }
}

pub struct Rig {
    pub rt: tokio::runtime::Runtime,
    pub sim: Arc<Sim>,
    pub app: Option<App>,
    pub env: Env,
    pub dir: tempfile::TempDir,
    pub clock: Clock,
}

pub fn env(pairs: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    pairs.iter().map(|(k, v)| (*k, v.to_string())).collect()
}

impl Rig {
    /// 只起模拟交易所，还不启动程序。
    pub fn prepare(o: Opts) -> Rig {
        let _ = tracing_subscriber::fmt().with_env_filter(std::env::var("SIM_LOG").unwrap_or("off".into())).with_test_writer().try_init();
        let clock = Clock::simulated(o.at, o.speed);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let sim = rt.block_on(Sim::start(clock.clone(), o.lag_ms, o.ahead_min));
        let dir = tempfile::tempdir().unwrap();
        let mut env: Env = [
            ("DRY_RUN", "false"),
            ("LIVE", "on"),
            ("LIVE_TRADING_ALLOWED", "on"),
            ("LIVE_CONFIRM", MAKER),
            ("PREDICT_PRIVATE_KEY", KEY),
            ("PREDICT_API_KEY", "sim-key"),
            ("PREOPEN_15M", "on"),
            ("PREOPEN_MARKETS", "btc5"),
            ("PREOPEN_PRICE_CENTS", "49"),
            ("PREOPEN_SHARES", "10"),
            ("PREOPEN_MAX_OPEN_USD", "0"),
            ("LIVE_MAX_ORDER_USD", "1000"),
            ("LIVE_MAX_DAILY_LOSS_USD", "0"),
            ("PREOPEN_APP_AUTO", "off"),
            ("PREDICT_RATE_PER_MIN", "0"),
            ("WEB_BIND", "off"),
            ("CORE_THREADS", "2"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        env.insert("PREOPEN_AHEAD_MINUTES".into(), o.ahead_min.to_string());
        env.insert("PREDICT_API_BASE".into(), sim.base());
        env.insert("BSC_RPC_URL".into(), sim.rpc_url());
        env.insert("PREOPEN_DB".into(), dir.path().join("preopen.sqlite3").display().to_string());
        env.insert("BACKUP_DIR".into(), dir.path().join("backups").display().to_string());
        for (k, v) in o.env {
            env.insert(k.into(), v);
        }
        Rig { rt, sim, app: None, env, dir, clock }
    }

    pub fn new(o: Opts) -> Rig {
        let mut r = Rig::prepare(o);
        r.start();
        r
    }

    pub fn start(&mut self) {
        let app = App::start(Boot { env: self.env.clone(), clock: self.clock.clone(), quotes: false });
        self.app = Some(app.unwrap_or_else(|e| panic!("启动失败：{e}")));
    }

    pub fn stop(&mut self) -> usize {
        self.app.take().map_or(0, App::stop)
    }

    pub fn restart(&mut self) {
        self.stop();
        self.start();
    }

    /// 相当于进程被杀：不收尾、不写剩下的改动。
    pub fn crash(&mut self) {
        let app = self.app.take().unwrap();
        app.eng.store.break_writes(true);
        app.kill();
    }

    pub fn app(&self) -> &App {
        self.app.as_ref().unwrap()
    }
    pub fn eng(&self) -> Arc<Engine> {
        self.app().eng.clone()
    }

    /// 等到条件成立；`secs` 是现实时间的上限。
    pub fn wait(&self, what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(secs);
        while !ok() {
            if Instant::now() > until {
                panic!("等不到：{what}\n{}", self.describe());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// 走到模拟时钟上的某个时刻。
    pub fn until(&self, ms: i64) {
        while self.clock.now_ms() < ms {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
    pub fn pass(&self, ms: i64) {
        self.until(self.clock.now_ms() + ms);
    }

    pub fn pairs(&self) -> Vec<Arc<Pair>> {
        self.eng().lock().book.iter().map(|x| x.1.clone()).collect()
    }
    pub fn pair(&self, slug: &str) -> Option<Arc<Pair>> {
        self.eng().lock().book.at(slug).cloned()
    }

    pub fn block<T>(&self, f: impl std::future::Future<Output = T>) -> T {
        self.rt.block_on(f)
    }

    pub fn describe(&self) -> String {
        let Some(app) = &self.app else { return "程序没有在运行".into() };
        let e = &app.eng;
        let mut out = format!("模拟时间 {}\n", preopen::util::time::stamp(e.now(), true));
        {
            let st = e.lock();
            let g = &st.gate;
            out += &format!(
                "快照：{} 张在列、第 {} 份、{} 页、每 {} 毫秒一次、失败“{}”；交易所上 {} 张\n",
                g.listed.len(),
                g.snap.done,
                g.snap.pages,
                g.snap.every_ms,
                g.snap.failed,
                self.sim.open().len()
            );
        }
        out += &format!(
            "为什么不挂：{:?}\n最近：{:?}\n发现：{:?}\n排队：{:?}\n",
            e.hold(),
            e.latest.lock(),
            e.disc.status(e.now()),
            e.queue.status()
        );
        for p in self.pairs().iter().take(12) {
            let legs: Vec<String> = p.legs().map(|(s, l)| format!("{} {}({}) {}", s.word(), l.state.word(), l.filled, l.error)).collect();
            out += &format!("{} {:?} {} 原因：{} 重试 {}\n", p.slug, p.phase, legs.join("｜"), p.reason, p.retry_ms - e.now());
        }
        out
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
    }
}
