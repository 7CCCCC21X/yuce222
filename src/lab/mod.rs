//! 三组模拟：BTC 5 分钟开盘前做市，照《BTC 5 分钟盘前做市方案》第 9 页。
//!
//! - A 组双边 48¢，提前 24 小时挂、开场前 20 秒撤；另有一份“同时点对照”，照 B、C 的时点挂撤；
//! - B 组逆势选边、按 99¢ 减反向参考价出价，成交多少补多少反向；
//! - C 组顺势挂一次 47¢。
//!
//! 只读公开行情和公开成交，按“假如当时挂了单”去算会成交多少，绝不发真实订单：整个模块对外只有
//! [`reader`]（只会发 GET）和两路只收行情的推送。它有自己的账本文件、自己的连接，跑在控制台那套线程上，
//! 和撤单、下单互不影响；接口额度和预挂共用时排在最后。

pub mod db;
pub mod drive;
pub mod feeds;
pub mod links;
pub mod reader;
pub mod settings;
pub mod signal;
pub mod stats;
pub mod tape;
pub mod view;
pub mod world;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use parking_lot::Mutex;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinSet;

use self::db::LabDb;
use self::links::Links;
use self::reader::Reader;
use self::settings::LabSettings;
use self::world::{State, FAR_PULL_S, NEAR_S};
use crate::control::limits_of;
use crate::engine::Engine;
use crate::network::http_client::Http;
use crate::network::pacer::Budget;
use crate::storage::backup;
use crate::util::clock::Clock;
use crate::util::time::{beijing_day, DAY_MS};

/// 磁盘剩余少于这么多（GB）就停：实盘的账本要紧。
const DISK_LEAST: f64 = 1.0;
/// 和 Predict 的时间差超过这么多，时点就不可信。
const CLOCK_OFF_MS: i64 = 2_000;
/// 系统时间跳过之后，这段时间里不新增。
const CLOCK_CALM_MS: i64 = 600_000;
/// 和实盘账本在同一块盘上：只留一份。
const BACKUPS: usize = 1;

/// 放在引擎里的把手：控制台、Telegram 从这里看。
#[derive(Default)]
pub struct Lab {
    now: ArcSwapOption<Session>,
    /// 没在跑的原因；空 = 在跑或没开。
    why: Mutex<String>,
    /// 算好的成绩留几秒：页面开着时不用每次都从头读账本。
    pub(crate) cache: Mutex<Option<view::Cached>>,
}

impl Lab {
    pub fn session(&self) -> Option<Arc<Session>> {
        self.now.load_full()
    }
    pub fn why(&self) -> String {
        self.why.lock().clone()
    }
}

/// 正在跑的一次模拟。
pub struct Session {
    eng: Arc<Engine>,
    pub clock: Clock,
    pub set: LabSettings,
    pub run: i64,
    pub st: Mutex<State>,
    pub db: LabDb,
    pub links: Arc<Links>,
    reader: Reader,
    /// 只用来读币安。
    http: Arc<Http>,
    /// 推送用的接口 Key。
    key: String,
    /// 要跟的场次变了：重新订阅盘口。
    wanted: Notify,
    bells: Mutex<BTreeMap<i64, Arc<Notify>>>,
    /// 还没存盘的秒线。
    seconds: Mutex<Vec<(i64, i64)>>,
    /// 收到最近一根秒线时，本机时间减币安写的时间（毫秒）。
    skew: AtomicI64,
    /// 系统时间跳过几次、最近一次什么时候看到的。
    steps: Mutex<(u64, i64)>,
    /// 磁盘快满了。
    full: Mutex<String>,
    /// 自己的账户：算 Q 时剔除。
    own: Vec<settings::Address>,
    pub started: i64,
    /// 测试用：让其中一路崩掉。
    #[doc(hidden)]
    pub crash: AtomicBool,
}

impl Session {
    fn open(eng: &Arc<Engine>, set: LabSettings) -> Result<Arc<Session>, String> {
        let live = eng.live();
        let (c, now) = (&live.config, eng.now());
        let (db, kept) = LabDb::open(&set.db, &set.rules.to_json(), &set.node, now, &beijing_day(now), signal::WARM_S)?;
        let links = Arc::new(Links::new(now, &kept.delays));
        let on = tokio::runtime::Handle::current();
        // 没有单独的 Key 时和预挂共用一把，额度也算在一起
        let (key, budget) = if set.api_key.is_empty() {
            (c.secrets.api_keys.first().cloned().unwrap_or_default(), eng.api.main().budget.clone())
        } else {
            (set.api_key.clone(), Arc::new(Budget::new(eng.clock.clone(), limits_of(c))))
        };
        let reader = Reader::new(&c.api_base, &key, budget, eng.clock.clone(), links.clone(), &on)?;
        let mut own = set.own.clone();
        if !c.dry_run {
            // 模拟运行时的钱包是临时编的，不用剔除
            own.extend(settings::address(eng.wallet.maker_text()));
        }
        own.dedup();
        let mut st = State::new(set.rules.clone(), own.clone());
        st.rounds = kept.rounds.into_iter().map(|r| (r.start, r)).collect();
        let s = Arc::new(Session {
            clock: eng.clock.clone(),
            run: kept.run,
            st: Mutex::new(st),
            db,
            links,
            reader,
            http: Http::new(&on),
            key,
            wanted: Notify::new(),
            bells: Mutex::default(),
            seconds: Mutex::default(),
            skew: AtomicI64::new(0),
            steps: Mutex::new((eng.clock.steps(), 0)),
            full: Mutex::default(),
            own,
            started: now,
            crash: AtomicBool::new(false),
            set,
            eng: eng.clone(),
        });
        feeds::warm_from(&s, kept.prices.0, &kept.prices.1);
        Ok(s)
    }

    pub fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    /// 某一场的铃：盘口显示有成交时叫醒读成交的。
    fn bell(&self, start: i64) -> Arc<Notify> {
        self.bells.lock().entry(start).or_default().clone()
    }

    /// 现在要跟盘口的市场。
    fn near_markets(&self) -> BTreeSet<String> {
        let now = self.now();
        let st = self.st.lock();
        let near = st.rounds.values().filter(|r| r.start - now <= NEAR_S * 1000 && r.start > now);
        near.map(|r| r.market.clone()).collect()
    }

    /// 整体不能新挂的原因：账本写不进、磁盘快满、时钟不对。
    pub fn trouble(&self) -> Option<String> {
        if let Some(why) = self.db.failing() {
            return Some(format!("模拟账本写不进：{why}"));
        }
        let full = self.full.lock().clone();
        if !full.is_empty() {
            return Some(full);
        }
        let now = self.now();
        {
            let mut seen = self.steps.lock();
            let steps = self.clock.steps();
            if steps != seen.0 {
                *seen = (steps, now);
            }
            if seen.1 > 0 && now - seen.1 < CLOCK_CALM_MS {
                return Some("时钟异常：系统时间刚跳过，先等 10 分钟".into());
            }
        }
        if let Some((low, high)) = self.clock.server_offset_ms().filter(|(low, high)| *low > CLOCK_OFF_MS || *high < -CLOCK_OFF_MS) {
            let ms = if low > 0 { low } else { -high };
            return Some(format!("时钟异常：本机时间和 Predict 至少差 {:.1} 秒", ms as f64 / 1000.0));
        }
        let skew = self.skew.load(Ordering::Relaxed);
        if skew < -CLOCK_OFF_MS {
            return Some(format!("时钟异常：本机时间比币安慢 {:.1} 秒", -skew as f64 / 1000.0));
        }
        None
    }

    /// 跑到设置变了、关掉、或者程序要停。
    async fn work(self: &Arc<Self>) {
        let mut tasks = JoinSet::new();
        let (tx, mut found) = mpsc::unbounded_channel::<i64>();
        for start in self.st.lock().rounds.keys() {
            let _ = tx.send(*start);
        }
        tasks.spawn(feeds::prices(self.clone()));
        tasks.spawn(feeds::books(self.clone()));
        tasks.spawn(drive::scan(self.clone(), tx));
        tasks.spawn(drive::snapshots(self.clone()));
        tasks.spawn(chores(self.clone()));
        loop {
            tokio::select! {
                Some(start) = found.recv() => drop(tasks.spawn(drive::round(self.clone(), start))),
                Some(end) = tasks.join_next() => {
                    // 哪一路崩了就整个重来：账本里存着，接着算
                    if let Err(e) = end {
                        if e.is_panic() {
                            std::panic::resume_unwind(e.into_panic());
                        }
                    }
                }
                _ = self.eng.bells.lab.notified() => {
                    let live = self.eng.live();
                    if live.config.lab != self.set || !live.config.lab_error.is_empty() {
                        return;
                    }
                }
                _ = self.eng.stopped() => return,
            }
        }
    }

    /// 存下没结清的场次，等写完（最多几秒）。
    async fn close(&self) {
        self.save(true);
        let done = self.db.flush();
        self.db.close();
        let _ = tokio::time::timeout(Duration::from_secs(4), done).await;
        self.reader.stop();
    }

    /// 存一次。远处的场次变得少、又多，十分钟才存一回；`all` 全部存。
    fn save(&self, all: bool) {
        let now = self.now();
        let list = std::mem::take(&mut *self.seconds.lock());
        if !list.is_empty() {
            self.db.prices(list);
        }
        self.links.save(now, &self.db);
        let mut st = self.st.lock();
        for r in st.rounds.values_mut().filter(|r| r.dirty && (all || r.start - now <= NEAR_S * 1000 + 60_000)) {
            r.dirty = !self.db.keep(r);
        }
    }
}

/// 每分钟存盘、看磁盘；每天清理旧的原始数据、备份一次。
async fn chores(s: Arc<Session>) {
    let (mut minutes, mut cleaned) = (0u64, 0);
    loop {
        let dir = s.db.path().parent().map(Path::to_path_buf).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| ".".into());
        let free = crate::web::system::disk(&dir).map_or(f64::MAX, |d| d.0);
        *s.full.lock() =
            if free < DISK_LEAST { format!("磁盘只剩 {free:.1} GB：模拟先停，给实盘账本留地方") } else { String::new() };
        if free >= DISK_LEAST / 2.0 {
            s.save(minutes.is_multiple_of(10));
        }
        let now = s.now();
        if now - cleaned > DAY_MS {
            if cleaned != 0 {
                back_up(&s, now).await;
            }
            cleaned = now;
            s.db.prune(now);
        }
        minutes += 1;
        s.clock.sleep_ms(60_000).await;
    }
}

async fn back_up(s: &Session, now: i64) {
    let (path, dir) = (s.db.path().to_path_buf(), s.eng.live().config.backup_dir.clone());
    let work = move || {
        // 旧的那份等新的写好才删，要多留一份的地方；不够就不备份
        crate::web::system::room_for(&path, std::fs::metadata(&path).map_or(0, |m| m.len()))?;
        let stem = backup::stem_of(&path);
        backup::backup_of(&backup::open(&path)?, &dir, &stem, now, "", "runs")?;
        backup::prune(&dir, &stem, BACKUPS);
        Ok::<_, String>(())
    };
    if let Ok(Err(e)) = tokio::task::spawn_blocking(work).await {
        tracing::warn!("模拟账本备份没成：{e}");
    }
}

/// 常驻循环：开着就跑，关了、改了规则就重来。
pub async fn run(eng: Arc<Engine>) {
    let lab = &eng.lab;
    // 上一次是崩掉的：它还占着账本，先放开。不再存它内存里的东西，账本里有上一次存好的
    if let Some(old) = lab.now.swap(None) {
        tracing::warn!("三组模拟中途出错，从账本里上一次存的接着来");
        old.db.close();
    }
    let mut told = String::new();
    while !eng.stopping() {
        let live = eng.live();
        let (set, bad) = (live.config.lab.clone(), live.config.lab_error.clone());
        if !set.on || !bad.is_empty() {
            *lab.why.lock() = bad;
            eng.ring_or(&eng.bells.lab, 60_000).await;
            continue;
        }
        let c = &live.config;
        if c.identity.chain_id == 56 && set.api_key.is_empty() && c.secrets.api_keys.is_empty() {
            *lab.why.lock() = "没有接口 Key：正式网每个请求都要带 Key（PREDICT_API_KEY 或 LAB_API_KEY）".into();
            eng.ring_or(&eng.bells.lab, 60_000).await;
            continue;
        }
        let why = match Session::open(&eng, set) {
            Ok(s) => {
                lab.why.lock().clear();
                told.clear();
                tracing::info!("三组模拟开始：第 {} 轮，账本 {}。只读行情，不发任何订单", s.run, s.db.path().display());
                lab.now.store(Some(s.clone()));
                s.work().await;
                lab.now.store(None);
                s.close().await;
                continue;
            }
            Err(e) => e,
        };
        if told != why {
            eng.notes.tell("lab:open", format!("⚠️ 三组模拟没有跑起来：{why}"));
            told = why.clone();
        }
        *lab.why.lock() = why;
        eng.ring_or(&eng.bells.lab, 60_000).await;
    }
}

/// 开场前多久这一场的模拟单都到期了、可以收尾：最后一次撤单之后再等成交上链。
const FINISH_MS: i64 = 15_000;
const _: () = assert!(FAR_PULL_S > world::EXPIRE_S);
