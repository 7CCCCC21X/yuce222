//! 落盘：SQLite（WAL），一个写线程、一个读线程。
//!
//! - 交易线程只把改动放进待写表就返回，序列化、提交、等磁盘都在写线程里；同一条记录的多次改动自动合并；
//! - 发单前的那一次写入用 [`Store::commit`] 等到真正提交成功，写不进就不发单；
//! - 写失败时改动留在内存里，0.5 秒起退避重试，写得进以后自动补齐；期间不挂新单、撤单照常；
//! - 库表和原项目的预挂账本完全一致：`pairs`、`settings`、`archive`。

pub mod backup;
pub mod lock;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::config::DbSync;
use crate::metrics::{Metrics, Stage};
use crate::order::pair::Pair;
use crate::util::clock::Clock;
use crate::util::text::brief;

const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(10);

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Default)]
struct Pending {
    rows: HashMap<Arc<str>, Option<Arc<Pair>>>,
    settings: BTreeMap<String, Option<String>>,
    /// 移进归档的：没成交的，只留条数，30 天后清掉。
    archive: Vec<Arc<Pair>>,
    /// 移进历史的：有成交或有备注的，一直留着，复盘时再读。
    history: Vec<Arc<Pair>>,
    waiters: Vec<oneshot::Sender<Result<(), String>>>,
    stop: bool,
    /// 写失败正在等的话，不等了，马上再试（测试用）。
    again: bool,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.settings.is_empty() && self.archive.is_empty() && self.history.is_empty() && self.waiters.is_empty()
    }
}

struct Shared {
    path: PathBuf,
    pending: Mutex<Pending>,
    wake: Condvar,
    reads: Mutex<(VecDeque<Job>, bool)>,
    read_wake: Condvar,
    /// 从什么时候起写不进（毫秒）；0 = 正常。
    failing: AtomicI64,
    error: Mutex<String>,
    commits: AtomicU64,
    clock: Clock,
    metrics: Arc<Metrics>,
    /// 测试用：让提交失败。
    broken: AtomicBool,
    /// 测试用：库文件最多几页，写满就是真正的“磁盘已满”；0 = 不限。
    pages: AtomicU32,
}

#[derive(Clone)]
pub struct Store(Arc<Shared>);

/// 库里现有的内容。
pub struct Loaded {
    pub pairs: Vec<Pair>,
    /// 读不懂的记录：原样留在库里，提醒人工看。
    pub unreadable: Vec<(String, String)>,
    pub settings: BTreeMap<String, Value>,
    pub archived: i64,
}

fn open(path: &Path, sync: DbSync) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    if conn.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))? == 0 {
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL")?;
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", if sync == DbSync::Full { "FULL" } else { "NORMAL" })?;
    // 检查点由读线程在空闲时做，不占用下单前的那次提交
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    conn.busy_timeout(Duration::from_millis(5000))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pairs (slug TEXT PRIMARY KEY, body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS archive (slug TEXT PRIMARY KEY, body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS history (slug TEXT PRIMARY KEY, start INTEGER NOT NULL, market TEXT NOT NULL, body TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS history_start ON history(start);
         CREATE INDEX IF NOT EXISTS history_market ON history(market);",
    )?;
    conn.set_prepared_statement_cache_capacity(32);
    Ok(conn)
}

/// 把一批改动写进一个事务。
fn write(conn: &mut Connection, p: &Pending) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut del = tx.prepare_cached("DELETE FROM pairs WHERE slug=?1")?;
        let mut put = tx.prepare_cached("INSERT INTO pairs VALUES (?1,?2) ON CONFLICT(slug) DO UPDATE SET body=excluded.body")?;
        for (slug, row) in &p.rows {
            match row {
                Some(pair) => put.execute(params![&**slug, pair.to_json()])?,
                None => del.execute(params![&**slug])?,
            };
        }
        if !p.archive.is_empty() {
            let mut arch = tx.prepare_cached("INSERT INTO archive VALUES (?1,?2) ON CONFLICT(slug) DO UPDATE SET body=excluded.body")?;
            for pair in &p.archive {
                arch.execute(params![&*pair.slug, pair.to_json()])?;
                del.execute(params![&*pair.slug])?;
            }
        }
        if !p.history.is_empty() {
            let mut old = tx.prepare_cached(
                "INSERT INTO history VALUES (?1,?2,?3,?4) ON CONFLICT(slug) DO UPDATE SET start=excluded.start, market=excluded.market, body=excluded.body",
            )?;
            for pair in &p.history {
                old.execute(params![&*pair.slug, pair.start_ms, &*pair.market_id, pair.to_json()])?;
                del.execute(params![&*pair.slug])?;
            }
        }
        for (key, body) in &p.settings {
            match body {
                Some(b) => tx
                    .prepare_cached("INSERT INTO settings VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET body=excluded.body")?
                    .execute(params![key, b])?,
                None => tx.prepare_cached("DELETE FROM settings WHERE key=?1")?.execute(params![key])?,
            };
        }
    }
    tx.commit()
}

impl Store {
    /// 打开（没有就新建）账本，读出全部工作记录，启动读写线程。
    pub fn open(path: &Path, sync: DbSync, clock: Clock, metrics: Arc<Metrics>) -> Result<(Store, Loaded), String> {
        let say = |e: rusqlite::Error| format!("账本 {} 打不开：{e}", path.display());
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| format!("建不了目录 {}：{e}", dir.display()))?;
        }
        let conn = open(path, sync).map_err(say)?;
        let loaded = Store::load(&conn).map_err(say)?;
        let shared = Arc::new(Shared {
            path: path.to_path_buf(),
            pending: Mutex::new(Pending::default()),
            wake: Condvar::new(),
            reads: Mutex::new((VecDeque::new(), false)),
            read_wake: Condvar::new(),
            failing: AtomicI64::new(0),
            error: Mutex::new(String::new()),
            commits: AtomicU64::new(0),
            clock,
            metrics,
            broken: AtomicBool::new(false),
            pages: AtomicU32::new(0),
        });
        let s = shared.clone();
        std::thread::Builder::new().name("db-write".into()).spawn(move || writer(s, conn, sync)).map_err(|e| e.to_string())?;
        let s = shared.clone();
        std::thread::Builder::new().name("db-read".into()).spawn(move || reader(s)).map_err(|e| e.to_string())?;
        Ok((Store(shared), loaded))
    }

    fn load(conn: &Connection) -> rusqlite::Result<Loaded> {
        let (mut pairs, mut unreadable, mut settings) = (vec![], vec![], BTreeMap::new());
        let mut q = conn.prepare("SELECT slug, body FROM pairs ORDER BY rowid")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let (slug, body): (String, String) = (r.get(0)?, r.get(1)?);
            match Pair::from_json(&slug, &body) {
                Ok(p) => pairs.push(p),
                Err(e) => unreadable.push((slug, e)),
            }
        }
        let mut q = conn.prepare("SELECT key, body FROM settings")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let (key, body): (String, String) = (r.get(0)?, r.get(1)?);
            if let Ok(v) = serde_json::from_str(&body) {
                settings.insert(key, v);
            }
        }
        let archived = conn.query_row("SELECT COUNT(*) FROM archive", [], |r| r.get(0))?;
        Ok(Loaded { pairs, unreadable, settings, archived })
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// 记下一条改动，马上返回。
    pub fn put(&self, pair: Arc<Pair>) {
        self.0.pending.lock().rows.insert(pair.slug.clone(), Some(pair));
        self.0.wake.notify_one();
    }

    pub fn remove(&self, slug: Arc<str>) {
        self.0.pending.lock().rows.insert(slug, None);
        self.0.wake.notify_one();
    }

    /// 几条记录同时改键：删旧键和写新键在同一个事务里，中途被杀也不会只剩一半。
    pub fn swap(&self, gone: Vec<Arc<str>>, pairs: Vec<Arc<Pair>>) {
        let mut p = self.0.pending.lock();
        p.rows.extend(gone.into_iter().map(|k| (k, None)));
        p.rows.extend(pairs.into_iter().map(|x| (x.slug.clone(), Some(x))));
        drop(p);
        self.0.wake.notify_one();
    }

    /// 写入并等到提交成功：发单前用。返回错误时这条改动不会再写（由调用方把记录撤回）。
    pub fn commit(&self, pair: Arc<Pair>) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        let mut p = self.0.pending.lock();
        p.rows.insert(pair.slug.clone(), Some(pair));
        p.waiters.push(tx);
        drop(p);
        self.0.wake.notify_one();
        rx
    }

    /// 等到此刻之前的改动都提交。
    pub fn flush(&self) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        self.0.pending.lock().waiters.push(tx);
        self.0.wake.notify_one();
        rx
    }

    /// 存一个跨重启保留的值；None = 删除。写不进时留着重试，内存里的效力不变。
    pub fn set(&self, key: &str, value: Option<&Value>) {
        self.0.pending.lock().settings.insert(key.to_string(), value.map(Value::to_string));
        self.0.wake.notify_one();
    }

    /// 移出工作表（同一个事务里从工作表删掉）：没成交的进归档，其余的进历史。
    pub fn retire(&self, archive: Vec<Arc<Pair>>, history: Vec<Arc<Pair>>) {
        let mut p = self.0.pending.lock();
        for pair in archive.iter().chain(&history) {
            p.rows.remove(&pair.slug);
        }
        p.archive.extend(archive);
        p.history.extend(history);
        drop(p);
        self.0.wake.notify_one();
    }

    /// 历史里开场时刻在 [from, to) 的记录。
    pub async fn history(&self, from: i64, to: i64) -> Result<Vec<Arc<Pair>>, String> {
        let rows = self.read(move |c| {
            let mut q = c.prepare("SELECT slug, body FROM history WHERE start >= ?1 AND start < ?2")?;
            // 读到一半出错要报出来，不能悄悄只给一部分
            let rows =
                q.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.iter().filter_map(|(slug, body)| Pair::from_json(slug, body).ok()).map(Arc::new).collect())
        });
        rows.await.map_err(|_| "读线程已停止".to_string())?
    }

    /// 这些市场里，哪些在历史里有记录。
    pub async fn history_markets(&self, ids: Vec<String>) -> Result<HashSet<String>, String> {
        let known = self.read(move |c| {
            let mut q = c.prepare("SELECT 1 FROM history WHERE market = ?1 LIMIT 1")?;
            let mut out = HashSet::new();
            for id in ids {
                if q.exists([&id])? {
                    out.insert(id);
                }
            }
            Ok(out)
        });
        known.await.map_err(|_| "读线程已停止".to_string())?
    }

    /// 在读线程上查询，不影响写入。
    pub fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> oneshot::Receiver<Result<T, String>> {
        self.on_reader(move |c| f(c).map_err(|e| e.to_string()))
    }

    /// 在读线程上做维护（备份、清理归档）。
    pub fn on_reader<T: Send + 'static>(&self, f: impl FnOnce(&mut Connection) -> T + Send + 'static) -> oneshot::Receiver<T> {
        let (tx, rx) = oneshot::channel();
        self.0.reads.lock().0.push_back(Box::new(move |c| {
            let _ = tx.send(f(c));
        }));
        self.0.read_wake.notify_one();
        rx
    }

    /// 写不进有多久了（毫秒）和原因；正常时返回 None。
    pub fn failing(&self) -> Option<(i64, String)> {
        let since = self.0.failing.load(Ordering::Relaxed);
        (since != 0).then(|| (self.0.clock.now_ms() - since, self.0.error.lock().clone()))
    }

    pub fn is_failing(&self) -> bool {
        self.0.failing.load(Ordering::Relaxed) != 0
    }

    /// 等着写的改动数。
    pub fn backlog(&self) -> usize {
        let p = self.0.pending.lock();
        p.rows.len() + p.settings.len() + p.archive.len() + p.history.len()
    }

    pub fn commits(&self) -> u64 {
        self.0.commits.load(Ordering::Relaxed)
    }

    /// 停止前调用：写完剩下的，关闭线程。
    pub fn stop(&self) {
        self.0.pending.lock().stop = true;
        self.0.wake.notify_one();
        self.0.reads.lock().1 = true;
        self.0.read_wake.notify_one();
    }

    #[doc(hidden)]
    pub fn limit_pages(&self, pages: u32) {
        self.0.pages.store(pages, Ordering::Relaxed);
        self.0.pending.lock().again = true;
        self.0.wake.notify_one();
    }

    #[doc(hidden)]
    pub fn break_writes(&self, broken: bool) {
        self.0.broken.store(broken, Ordering::Relaxed);
        self.0.pending.lock().again = true;
        self.0.wake.notify_one();
    }
}

fn writer(s: Arc<Shared>, mut conn: Connection, sync: DbSync) {
    let mut pause = RETRY_FIRST;
    loop {
        let batch = {
            let mut p = s.pending.lock();
            while p.is_empty() && !p.stop {
                s.wake.wait(&mut p);
            }
            if p.is_empty() && p.stop {
                return;
            }
            let stop = p.stop;
            Pending { stop, ..std::mem::replace(&mut *p, Pending { stop, ..Default::default() }) }
        };
        let started = Instant::now();
        let pages = s.pages.load(Ordering::Relaxed);
        if pages > 0 {
            let _ = conn.pragma_update(None, "max_page_count", pages);
        }
        let result = if s.broken.load(Ordering::Relaxed) {
            Err("测试：写入被拦下".to_string())
        } else {
            write(&mut conn, &batch).map_err(|e| brief(&e.to_string(), 160))
        };
        match result {
            Ok(()) => {
                s.metrics.record(Stage::DbCommit, started.elapsed());
                s.commits.fetch_add(1, Ordering::Relaxed);
                if s.failing.swap(0, Ordering::Relaxed) != 0 {
                    s.error.lock().clear();
                    tracing::warn!("账本又写得进了，欠下的改动已补记");
                    let _ = conn.busy_timeout(Duration::from_millis(5000));
                }
                pause = RETRY_FIRST;
                batch.waiters.into_iter().for_each(|w| drop(w.send(Ok(()))));
            }
            Err(e) => {
                if s.failing.load(Ordering::Relaxed) == 0 {
                    s.failing.store(s.clock.now_ms(), Ordering::Relaxed);
                    tracing::error!("账本写不进（{e}）：挂着的单留着、撤单照常，先不挂新的，写得进时自动补记");
                    let _ = conn.busy_timeout(Duration::from_millis(50));
                }
                *s.error.lock() = e.clone();
                // 等提交的那几条由调用方撤回；其余改动放回去等下次，期间有更新的以新的为准
                {
                    let mut p = s.pending.lock();
                    for (k, v) in batch.rows {
                        p.rows.entry(k).or_insert(v);
                    }
                    for (k, v) in batch.settings {
                        p.settings.entry(k).or_insert(v);
                    }
                    let mut old = batch.archive;
                    old.append(&mut p.archive);
                    p.archive = old;
                    let mut old = batch.history;
                    old.append(&mut p.history);
                    p.history = old;
                }
                batch.waiters.into_iter().for_each(|w| drop(w.send(Err(e.clone()))));
                if batch.stop {
                    tracing::error!("停止时还有改动没写进账本（{e}）；下次启动时按 Predict 核对");
                    return;
                }
                // 磁盘出错后连接可能已经不可用：重新打开
                if let Ok(c) = open(&s.path, sync) {
                    conn = c;
                    let _ = conn.busy_timeout(Duration::from_millis(50));
                }
                // 等够了再试：期间来的新改动先攒着，不能每来一条就把全部欠账重写一遍。
                // 有人等着提交的（发单前、改设置）马上回他“写不进”，不让他干等
                let until = Instant::now() + s.clock.real(pause);
                let mut p = s.pending.lock();
                while !p.stop && !p.again && !s.wake.wait_until(&mut p, until).timed_out() {
                    let waiting = std::mem::take(&mut p.waiters);
                    waiting.into_iter().for_each(|w| drop(w.send(Err(e.clone()))));
                }
                pause = (pause * 2).min(RETRY_MAX);
            }
        }
    }
}

fn reader(s: Arc<Shared>) {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connect = || {
        Connection::open_with_flags(&s.path, flags).and_then(|c| {
            c.busy_timeout(Duration::from_millis(3000))?;
            c.pragma_update(None, "wal_autocheckpoint", 0)?;
            Ok(c)
        })
    };
    let mut conn = connect().ok();
    let mut seen = 0;
    loop {
        let job = {
            let mut q = s.reads.lock();
            if q.0.is_empty() && !q.1 {
                let _ = s.read_wake.wait_for(&mut q, Duration::from_secs(20));
            }
            if q.0.is_empty() && q.1 {
                break;
            }
            q.0.pop_front()
        };
        if conn.is_none() {
            conn = connect().ok();
        }
        let Some(c) = conn.as_mut() else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        match job {
            Some(job) => job(c),
            None => {
                // 空闲：把 WAL 并回主文件，不阻塞写入
                let now = s.commits.load(Ordering::Relaxed);
                if now > seen + 50 && s.pending.lock().is_empty() {
                    let _ = c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
                    seen = now;
                }
            }
        }
    }
    if let Some(c) = conn {
        let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::pair::tests::sample;
    use serde_json::json;

    fn store(path: &Path) -> (Store, Loaded) {
        Store::open(path, DbSync::Full, Clock::system(), Arc::default()).unwrap()
    }

    #[test]
    fn what_was_committed_is_there_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b.sqlite3");
        let (s, l) = store(&path);
        assert!(l.pairs.is_empty());
        let p = Arc::new(sample("btc-updown-5m-1798048800", 1_798_048_800_000));
        s.commit(p.clone()).blocking_recv().unwrap().unwrap();
        s.set("paused", Some(&json!(true)));
        s.put(Arc::new(sample("btc-updown-5m-1798049100", 1_798_049_100_000)));
        s.remove("btc-updown-5m-1798049100".into());
        s.flush().blocking_recv().unwrap().unwrap();
        // 不调用 stop，直接重新打开：相当于进程被杀
        let (_, l) = store(&path);
        assert_eq!((l.pairs.len(), &l.pairs[0], l.settings["paused"].clone()), (1, &*p, json!(true)));
    }

    #[test]
    fn a_failed_write_is_told_and_made_up_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sqlite3");
        let (s, _) = store(&path);
        s.break_writes(true);
        let slug = "btc-updown-5m-1798048800";
        assert!(s.commit(Arc::new(sample(slug, 1_798_048_800_000))).blocking_recv().unwrap().is_err());
        assert!(s.is_failing());
        s.remove(slug.into());
        s.set("loss_stop", Some(&json!({"day": "2026-12-23"})));
        s.break_writes(false);
        let until = Instant::now() + Duration::from_secs(5);
        while (s.is_failing() || s.backlog() > 0) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!s.is_failing());
        let (_, l) = store(&path);
        assert!(l.pairs.is_empty(), "没发出去的单不留记录");
        assert_eq!(l.settings["loss_stop"]["day"], "2026-12-23");
    }

    #[test]
    fn a_full_disk_loses_nothing_that_was_saved() {
        // 让 SQLite 真的报“database or disk is full”，再腾出空间
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sqlite3");
        let (s, _) = store(&path);
        let row = |i: i64| Arc::new(sample(&format!("btc-updown-5m-{}", 1_798_048_800 + i * 300), 1_798_048_800_000));
        assert_eq!(s.commit(row(0)).blocking_recv().unwrap(), Ok(()));
        s.limit_pages(12);
        let refused = (1..200).find(|i| s.commit(row(*i)).blocking_recv().unwrap().is_err()).expect("总会写满");
        let (_, why) = s.failing().expect("写不进时说得出原因");
        assert!(why.contains("full") && s.is_failing(), "{why}");
        // 已经提交过的都在；没提交成的由调用方撤回，其他改动欠着
        s.remove(row(refused).slug.clone());
        s.set("loss_stop", Some(&json!({"day": "2026-12-23"})));
        assert_eq!(crate::storage::backup::verify(&path).unwrap(), refused, "写满之前的一条都没丢");
        s.limit_pages(1 << 30);
        let until = Instant::now() + Duration::from_secs(8);
        while (s.is_failing() || s.backlog() > 0) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (_, l) = store(&path);
        assert_eq!((l.pairs.len() as i64, l.unreadable.len()), (refused, 0));
        assert_eq!(l.settings["loss_stop"]["day"], "2026-12-23");
    }

    #[test]
    fn a_locked_file_never_blocks_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sqlite3");
        let (s, _) = store(&path);
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let t = Instant::now();
        for i in 0..100 {
            s.put(Arc::new(sample(&format!("btc-updown-5m-{}", 1_798_048_800 + i * 300), 1_798_048_800_000)));
        }
        assert!(t.elapsed() < Duration::from_millis(100));
        other.execute_batch("ROLLBACK").unwrap();
        s.flush().blocking_recv().unwrap().unwrap();
        let n: i64 = s.read(|c| c.query_row("SELECT COUNT(*) FROM pairs", [], |r| r.get(0))).blocking_recv().unwrap().unwrap();
        assert_eq!(n, 100);
    }

    #[test]
    fn archiving_moves_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sqlite3");
        let (s, _) = store(&path);
        let p = Arc::new(sample("btc-updown-5m-1798048800", 1_798_048_800_000));
        s.put(p.clone());
        s.retire(vec![p], vec![]);
        s.flush().blocking_recv().unwrap().unwrap();
        s.stop();
        let (_, l) = store(&path);
        assert_eq!((l.pairs.len(), l.archived), (0, 1));
    }

    #[tokio::test]
    async fn history_is_there_as_soon_as_it_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _) = store(&dir.path().join("x.sqlite3"));
        for i in 0..300i64 {
            let start = 1_798_048_800_000 + i * 300_000;
            let p = Arc::new(sample(&format!("btc-updown-5m-{}", start / 1000), start));
            s.put(p.clone());
            s.retire(vec![], vec![p.clone()]);
            s.flush().await.unwrap().unwrap();
            let all = s.history(0, i64::MAX).await.unwrap();
            assert_eq!(all.len() as i64, i + 1, "第 {i} 次");
            assert_eq!(s.history(start, start + 1).await.unwrap()[0].slug, p.slug);
        }
        let known = s.history_markets(vec![sample("btc-updown-5m-1798048800", 1).market_id.to_string(), "没有".into()]).await.unwrap();
        assert_eq!(known.len(), 1);
    }

    #[test]
    fn an_odd_record_is_kept_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sqlite3");
        drop(store(&path));
        Connection::open(&path).unwrap().execute("INSERT INTO pairs VALUES ('odd','{\"phase\":\"?\"}')", []).unwrap();
        let (_, l) = store(&path);
        assert_eq!((l.pairs.len(), l.unreadable.len(), l.unreadable[0].0.as_str()), (0, 1, "odd"));
    }
}
