//! 模拟的账本：单独一个 SQLite 文件、单独一个写线程，和实盘账本互不影响。
//!
//! 写不进就一直重试，改动按顺序排着；期间模拟不再新增，实盘不受影响。Python 可以直接读这个文件复盘。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::settings::{address, Address};
use super::stats::Sum;
use super::tape::{Facing, Leg, Path as Level, Trade};
use super::world::{Group, Order, Round, Scene, Stake};
use crate::order::pair::{Outcome, Side};
use crate::storage::lock::{lock_path, InstanceLock};
use crate::util::num::{decimal_text, Cents};
use crate::util::text::brief;
use crate::util::time::DAY_MS;

/// 原始数据（秒线、成交、盘口变化）留这么久；成绩一直留着。
const RAW_KEEP_MS: i64 = 60 * DAY_MS;
const ARRIVAL_KEEP_MS: i64 = 7 * DAY_MS;
/// 排队超过这么多条时，不要紧的先不记。
const BUSY: usize = 5_000;
/// 一直写不进时，结清的场次最多在内存里等这么多场（三天多）；再多就丢，不能把实盘的内存占了。
const HELD: usize = 1_000;

type Job = Box<dyn Fn(&Connection) -> rusqlite::Result<()> + Send>;

enum Message {
    Write(Job),
    Flush(oneshot::Sender<()>),
}

/// 账本的格式：表改了就加一。
const FORMAT: i64 = 2;

/// 打开之前先看一眼：预挂的账本绝不能拿来当模拟账本，别的版本留下的也不能硬写。
fn usable(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let c = crate::storage::backup::open(path)?;
    let has = |table: &str| c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name=?1", [table], |r| r.get::<_, i64>(0)).map(|n| n > 0);
    let look = || -> rusqlite::Result<(bool, bool, i64)> {
        Ok((has("pairs")?, has("runs")?, c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
    };
    match look().map_err(|e| format!("模拟账本 {} 打不开：{e}", path.display()))? {
        (true, ..) => Err(format!("{} 是预挂的账本，不能当模拟账本用：LAB_DB 换一个文件", path.display())),
        (_, true, v) if v != FORMAT => Err(format!("模拟账本 {} 是别的版本记的，接不上：把它改名留着，程序会新建一份", path.display())),
        _ => Ok(()),
    }
}

pub struct LabDb {
    path: PathBuf,
    /// 同一个文件只让一个程序写；关掉时放开。
    lock: Mutex<Option<InstanceLock>>,
    tx: Mutex<Option<Sender<Message>>>,
    waiting: Arc<AtomicUsize>,
    /// 从什么时候起写不进（毫秒，单调的计数，只看是不是 0）和原因。
    failing: Arc<AtomicI64>,
    error: Arc<Mutex<String>>,
    /// 测试用：让写入失败。
    broken: Arc<AtomicBool>,
    skipped: AtomicUsize,
    /// 等着写的结清场次。
    held: Arc<AtomicUsize>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (id INTEGER PRIMARY KEY, started INTEGER NOT NULL, ended INTEGER, node TEXT NOT NULL, rules TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS rounds (run INTEGER NOT NULL, start INTEGER NOT NULL, slug TEXT NOT NULL, market TEXT NOT NULL, protocol TEXT NOT NULL,
  fee_bps INTEGER NOT NULL, fee_exp INTEGER NOT NULL, published INTEGER NOT NULL, found INTEGER NOT NULL, result TEXT, settled INTEGER NOT NULL, missed INTEGER NOT NULL,
  marks TEXT NOT NULL, firsts TEXT NOT NULL, guess TEXT NOT NULL, tape BLOB, PRIMARY KEY (run, start));
CREATE TABLE IF NOT EXISTS stakes (run INTEGER NOT NULL, grp TEXT NOT NULL, scene TEXT NOT NULL, start INTEGER NOT NULL, result TEXT, settled INTEGER NOT NULL,
  up TEXT NOT NULL, down TEXT NOT NULL, up_cost TEXT NOT NULL, down_cost TEXT NOT NULL, pnl TEXT, placed TEXT NOT NULL, late TEXT NOT NULL, late_fills INTEGER NOT NULL,
  quoted TEXT NOT NULL, steps TEXT NOT NULL, rebate REAL NOT NULL, note TEXT NOT NULL, orders TEXT NOT NULL,
  PRIMARY KEY (run, grp, scene, start)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS active (start INTEGER PRIMARY KEY, run INTEGER NOT NULL, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS prices (second INTEGER PRIMARY KEY, close INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS arrivals (kind TEXT NOT NULL, id INTEGER NOT NULL, server INTEGER NOT NULL, seen INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS arrivals_server ON arrivals (server);
CREATE TABLE IF NOT EXISTS delays (day TEXT NOT NULL, kind TEXT NOT NULL, hist TEXT NOT NULL, PRIMARY KEY (day, kind)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS links (at INTEGER NOT NULL, kind TEXT NOT NULL, ms INTEGER NOT NULL, why TEXT NOT NULL);
";

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    if c.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))? == 0 {
        c.execute_batch("PRAGMA auto_vacuum=INCREMENTAL")?;
    }
    c.pragma_update(None, "journal_mode", "WAL")?;
    // 断电最多丢最后几条模拟记录，换来不占磁盘的提交
    c.pragma_update(None, "synchronous", "NORMAL")?;
    c.busy_timeout(Duration::from_secs(5))?;
    // 表和格式号一起落盘：中途断电不会留下没有格式号的账本
    c.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version={FORMAT}; COMMIT;"))?;
    c.set_prepared_statement_cache_capacity(32);
    Ok(c)
}

fn writer(
    path: PathBuf,
    mut c: Connection,
    rx: Receiver<Message>,
    waiting: Arc<AtomicUsize>,
    failing: Arc<AtomicI64>,
    error: Arc<Mutex<String>>,
    broken: Arc<AtomicBool>,
) {
    let mut closed = false;
    while !closed {
        let Ok(first) = rx.recv() else { return };
        let (mut jobs, mut told) = (vec![], vec![]);
        let mut sort = |m: Message, jobs: &mut Vec<Job>| match m {
            Message::Write(j) => jobs.push(j),
            Message::Flush(t) => told.push(t),
        };
        sort(first, &mut jobs);
        while jobs.len() < 256 {
            match rx.recv_timeout(Duration::from_millis(0)) {
                Ok(m) => sort(m, &mut jobs),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        let mut pause = Duration::from_millis(200);
        loop {
            let done = if broken.load(Ordering::Relaxed) {
                Err(rusqlite::Error::InvalidQuery)
            } else {
                (|| {
                    let tx = c.unchecked_transaction()?;
                    jobs.iter().try_for_each(|j| j(&tx))?;
                    tx.commit()
                })()
            };
            match done {
                Ok(()) => break,
                Err(e) => {
                    *error.lock() = brief(&e.to_string(), 160);
                    if failing.swap(1, Ordering::Relaxed) == 0 {
                        tracing::warn!("模拟账本写不进（{e}）：先不挂新的模拟单，实盘不受影响");
                    }
                    if closed {
                        return; // 要停了还写不进：不拖着不退
                    }
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(5));
                    if let Ok(fresh) = open(&path) {
                        c = fresh;
                    }
                }
            }
        }
        waiting.fetch_sub(jobs.len(), Ordering::Relaxed);
        drop(jobs); // 占着的内存和名额先还，再回话
        if failing.swap(0, Ordering::Relaxed) != 0 {
            tracing::info!("模拟账本又写得进了");
        }
        for t in told {
            let _ = t.send(());
        }
    }
}

/// 现成的内容：重启后接着用。
pub struct Kept {
    pub run: i64,
    pub rounds: Vec<Round>,
    /// 存过的最后一段秒线：（第一秒, 收盘价…），中间不断。
    pub prices: (i64, Vec<i64>),
    /// 今天的延迟分布：（哪一路, 内容）。
    pub delays: Vec<(String, Value)>,
}

impl LabDb {
    /// 打开（没有就新建）。规则和上一轮一样就接着那一轮，不一样就另起一轮、还没开场的场次作废。
    pub fn open(path: &Path, rules: &Value, node: &str, now: i64, today: &str, warm_s: i64) -> Result<(LabDb, Kept), String> {
        let say = |e: rusqlite::Error| format!("模拟账本 {} 打不开：{e}", path.display());
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| format!("建不了目录 {}：{e}", dir.display()))?;
        }
        usable(path)?;
        let lock = InstanceLock::acquire(&lock_path(path)).map_err(|_| format!("另一个程序正在用这份模拟账本（{}）", path.display()))?;
        let c = open(path).map_err(say)?;
        let kept = Self::load(&c, rules, node, now, today, warm_s).map_err(say)?;
        let (tx, rx) = channel();
        let db = LabDb {
            path: path.to_path_buf(),
            lock: Mutex::new(Some(lock)),
            tx: Mutex::new(Some(tx)),
            waiting: Arc::default(),
            failing: Arc::default(),
            error: Arc::default(),
            broken: Arc::default(),
            skipped: AtomicUsize::new(0),
            held: Arc::default(),
        };
        let (p, w, f, e, b) = (db.path.clone(), db.waiting.clone(), db.failing.clone(), db.error.clone(), db.broken.clone());
        std::thread::Builder::new().name("lab-db".into()).spawn(move || writer(p, c, rx, w, f, e, b)).map_err(|e| e.to_string())?;
        Ok((db, kept))
    }

    fn load(c: &Connection, rules: &Value, node: &str, now: i64, today: &str, warm_s: i64) -> rusqlite::Result<Kept> {
        let last: Option<(i64, String)> = c
            .query_row("SELECT id, rules FROM runs WHERE ended IS NULL ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(Some)
            .or_else(|e| if e == rusqlite::Error::QueryReturnedNoRows { Ok(None) } else { Err(e) })?;
        let same = last.filter(|(_, text)| serde_json::from_str::<Value>(text).ok().as_ref() == Some(rules));
        let run = match same {
            Some((id, _)) => id,
            None => {
                c.execute("UPDATE runs SET ended=?1 WHERE ended IS NULL", [now])?;
                // 还没开场的场次算不进上一轮：作废
                c.execute("DELETE FROM active WHERE start > ?1", [now])?;
                c.execute("INSERT INTO runs (started, node, rules) VALUES (?1,?2,?3)", params![now, node, rules.to_string()])?;
                c.last_insert_rowid()
            }
        };
        // 记下每次开始的时刻：没在跑的时候错过了什么、晚做了什么，事后对得上
        c.execute("INSERT INTO links VALUES (?1,'start',0,?2)", params![now, node])?;
        let mut rounds = vec![];
        let mut q = c.prepare("SELECT start, run, body FROM active ORDER BY start")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let (start, of, body): (i64, i64, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            match serde_json::from_str(&body).ok().and_then(|v| read_round(of, start, &v)) {
                Some(x) => rounds.push(x),
                None => tracing::warn!("模拟账本里 {start} 这一场读不懂，作废"),
            }
        }
        // 从最新的一秒往回，直到断开的地方
        let mut q = c.prepare("SELECT second, close FROM prices WHERE second > ?1 ORDER BY second DESC LIMIT ?2")?;
        let mut list: Vec<i64> = vec![];
        let mut first = 0;
        let mut rows = q.query([now / 1000 - 2 * warm_s, 2 * warm_s])?;
        while let Some(r) = rows.next()? {
            let (second, close): (i64, i64) = (r.get(0)?, r.get(1)?);
            if first != 0 && second != first - 1 {
                break;
            }
            first = second;
            list.push(close);
        }
        list.reverse();
        let mut q = c.prepare("SELECT kind, hist FROM delays WHERE day=?1")?;
        let delays = q
            .query_map([today], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .filter_map(|x| x.ok())
            .filter_map(|(k, t)| Some((k, serde_json::from_str(&t).ok()?)))
            .collect();
        Ok(Kept { run, rounds, prices: (first, list), delays })
    }

    fn send(&self, job: Job) {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        if self.tx.lock().as_ref().is_none_or(|t| t.send(Message::Write(job)).is_err()) {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
    }
    /// 不要紧的：排队太长时不记，免得把内存占满。
    fn send_low(&self, job: Job) {
        if self.waiting.load(Ordering::Relaxed) < BUSY {
            self.send(job);
        } else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    /// 写不进的原因；正常时返回 None。
    pub fn failing(&self) -> Option<String> {
        (self.failing.load(Ordering::Relaxed) != 0).then(|| self.error.lock().clone())
    }
    #[doc(hidden)]
    pub fn break_writes(&self, broken: bool) {
        self.broken.store(broken, Ordering::Relaxed);
    }

    /// 等到此刻之前的都写完。
    pub fn flush(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        if let Some(t) = self.tx.lock().as_ref() {
            let _ = t.send(Message::Flush(tx));
        }
        rx
    }
    /// 不再收新的；写线程写完剩下的自己退出。
    pub fn close(&self) {
        self.tx.lock().take();
        self.lock.lock().take();
    }

    /// 还没结清的一场，重启后接着用。账本写不进时不排队，返回假：内存里那份最新，等写得进了再存。
    pub fn keep(&self, r: &Round) -> bool {
        if self.failing().is_some() {
            return false;
        }
        let (start, run, body) = (r.start, r.run, round_json(r).to_string());
        self.send(Box::new(move |c| {
            c.prepare_cached("INSERT INTO active VALUES (?1,?2,?3) ON CONFLICT(start) DO UPDATE SET run=excluded.run, body=excluded.body")?
                .execute(params![start, run, body])
                .map(drop)
        }));
        true
    }

    /// 结清的一场：成绩、原始数据一起存，同时从未结清里去掉。`result` 是 None = 一直没有结果，不计入成绩。
    pub fn finish(&self, r: &Round, result: Option<Outcome>, over: i64, now: i64, own: &[Address]) {
        if self.held.fetch_add(1, Ordering::Relaxed) >= HELD {
            self.held.fetch_sub(1, Ordering::Relaxed);
            self.skipped.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("模拟账本一直写不进，{} 这一场不记了", r.slug);
            return;
        }
        let held = Held(self.held.clone());
        let head = (
            r.run,
            r.start,
            r.slug.to_string(),
            r.market.clone(),
            if r.v2 { "PREDICT" } else { "LEGACY" },
            r.fee_bps,
            r.fee_exp,
            r.published,
            r.found,
            r.missed as i64,
        );
        let word = result.map(Outcome::key);
        let (marks, firsts) = (Value::Array(r.marks.clone()).to_string(), firsts_json(r).to_string());
        let (guess, tape) = (serde_json::to_string(&r.guess()).expect("预测能写成 JSON"), squeeze(&tape_json(r, own)));
        let stakes: Vec<_> = r
            .stakes
            .iter()
            .map(|s| {
                let sum = Sum::of(r.start, over, result.unwrap_or(Outcome::Split), &s.orders, super::world::rebate(r, &s.orders));
                let h = &sum.holding;
                let text = [
                    h.shares[0].to_string(),
                    h.shares[1].to_string(),
                    decimal_text(h.cost[0].0),
                    decimal_text(h.cost[1].0),
                    sum.placed.to_string(),
                    sum.late.to_string(),
                    sum.quoted.to_string(),
                    sum.steps_text(),
                    s.note.clone(),
                    serde_json::to_string(&s.orders).expect("挂单能写成 JSON"),
                ];
                (s.group.key(), s.scene.key(), result.map(|o| decimal_text(h.pnl(o).0)), sum.late_fills, sum.rebate, text)
            })
            .collect();
        self.send(Box::new(move |c| {
            let _ = &held;
            let (run, start, slug, market, protocol, fee, exp, published, found, missed) = &head;
            c.prepare_cached("INSERT OR REPLACE INTO rounds VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)")?.execute(
                params![run, start, slug, market, protocol, fee, exp, published, found, word, now, missed, marks, firsts, guess, tape],
            )?;
            for (g, s, pnl, late_fills, rebate, t) in &stakes {
                let mut q = c.prepare_cached(
                    "INSERT OR REPLACE INTO stakes VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
                )?;
                q.execute(params![
                    run, g, s, start, word, now, t[0], t[1], t[2], t[3], pnl, t[4], t[5], late_fills, t[6], t[7], rebate, t[8], t[9]
                ])?;
            }
            c.prepare_cached("DELETE FROM active WHERE start=?1")?.execute([start]).map(drop)
        }));
    }

    pub fn prices(&self, list: Vec<(i64, i64)>) {
        self.send_low(Box::new(move |c| {
            let mut q = c.prepare_cached("INSERT OR IGNORE INTO prices VALUES (?1,?2)")?;
            list.iter().try_for_each(|(s, p)| q.execute([s, p]).map(drop))
        }));
    }
    pub fn arrivals(&self, list: Vec<(&'static str, i64, i64, i64)>) {
        self.send_low(Box::new(move |c| {
            let mut q = c.prepare_cached("INSERT INTO arrivals VALUES (?1,?2,?3,?4)")?;
            list.iter().try_for_each(|(k, id, at, seen)| q.execute(params![k, id, at, seen]).map(drop))
        }));
    }
    pub fn delays(&self, day: String, list: Vec<(&'static str, String)>) {
        self.send_low(Box::new(move |c| {
            let mut q = c.prepare_cached("INSERT INTO delays VALUES (?1,?2,?3) ON CONFLICT(day,kind) DO UPDATE SET hist=excluded.hist")?;
            list.iter().try_for_each(|(k, h)| q.execute(params![day, k, h]).map(drop))
        }));
    }
    /// 一路数据断过一次：什么时候、多久、为什么。
    pub fn outage(&self, at: i64, kind: &'static str, ms: i64, why: String) {
        self.send(Box::new(move |c| c.execute("INSERT INTO links VALUES (?1,?2,?3,?4)", params![at, kind, ms, why]).map(drop)));
    }

    /// 清掉太旧的原始数据。成绩不动。
    pub fn prune(&self, now: i64) {
        self.send(Box::new(move |c| {
            c.execute("DELETE FROM arrivals WHERE server < ?1", [now - ARRIVAL_KEEP_MS])?;
            c.execute("DELETE FROM prices WHERE second < ?1", [(now - RAW_KEEP_MS) / 1000])?;
            c.execute("UPDATE rounds SET tape=NULL WHERE start < ?1 AND tape IS NOT NULL", [now - RAW_KEEP_MS]).map(drop)
        }));
    }
}

/// 这条写完（或者不要了）时，把占的名额还回去。
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

// --- 读写格式 -------------------------------------------------------------------------------------------------------------

fn squeeze(v: &Value) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default());
    z.write_all(v.to_string().as_bytes()).and_then(|_| z.finish()).expect("写入内存不会失败")
}

pub fn unsqueeze(blob: &[u8]) -> Option<Value> {
    let mut text = String::new();
    flate2::read::ZlibDecoder::new(blob).take(256 << 20).read_to_string(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

fn levels_json(r: &Round) -> Value {
    let path = |p: &Level| p.iter().map(|(t, n)| json!([t, n.to_string()])).collect::<Vec<_>>();
    r.tape.levels.iter().map(|((side, price), p)| json!([side.key(), price.0, path(p)])).collect()
}

/// 对面撞上来过的量：[边, 价, [[时刻, 量, 收到时刻]…]]。
fn facing_json(r: &Round) -> Value {
    let path = |p: &Facing| p.iter().map(|(t, n, seen)| json!([t, n.to_string(), seen])).collect::<Vec<_>>();
    r.tape.facing.iter().map(|((side, price), p)| json!([side.key(), price.0, path(p)])).collect()
}

fn trades_json(r: &Round) -> Value {
    let leg = |l: &Leg| json!([l.side.key(), l.price.to_string(), l.shares.to_string(), format!("0x{}", hex::encode(l.who))]);
    let trade = |t: &Trade| json!({"id": t.id, "at": t.at, "done": t.done, "seen": t.seen, "sweep": t.sweep, "legs": t.legs.iter().map(leg).collect::<Vec<_>>()});
    r.tape.trades.iter().map(trade).collect()
}

fn read_trades(v: &Value) -> Option<Vec<Trade>> {
    let leg = |l: &Value| {
        let side = Side::BOTH.into_iter().find(|x| Some(x.key()) == l.get(0).and_then(Value::as_str))?;
        Some(Leg {
            side,
            price: l.get(1)?.as_str()?.parse().ok()?,
            shares: l.get(2)?.as_str()?.parse().ok()?,
            who: address(l.get(3)?.as_str()?)?,
        })
    };
    let trade = |t: &Value| {
        let (text, int) = (|k: &str| Some(t.get(k)?.as_str()?.to_string()), |k: &str| t.get(k)?.as_i64());
        let legs = t.get("legs")?.as_array()?.iter().map(leg).collect::<Option<_>>()?;
        Some(Trade { id: text("id")?, sweep: text("sweep")?, at: int("at")?, done: int("done")?, seen: int("seen")?, legs })
    };
    v.as_array()?.iter().map(trade).collect()
}

/// 原始数据：公开成交、几个价位上挂单量的变化、算 Q 时剔除了哪些账户。
fn tape_json(r: &Round, own: &[Address]) -> Value {
    json!({"trades": trades_json(r), "levels": levels_json(r), "facing": facing_json(r),
           "own": own.iter().map(|a| format!("0x{}", hex::encode(a))).collect::<Vec<_>>()})
}

fn firsts_json(r: &Round) -> Value {
    r.firsts
        .iter()
        .map(|(name, first)| (name.clone(), serde_json::to_value(first).expect("能写成 JSON")))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn round_json(r: &Round) -> Value {
    let stake = |s: &Stake| json!({"g": s.group.key(), "s": s.scene.key(), "note": s.note, "stop": s.stop, "orders": s.orders});
    json!({
        "slug": &*r.slug, "market": r.market, "v2": r.v2, "tokens": r.tokens, "sets": r.sets, "yes_up": r.yes_up, "fee_bps": r.fee_bps, "fee_exp": r.fee_exp,
        "published": r.published, "found": r.found, "stakes": r.stakes.iter().map(stake).collect::<Vec<_>>(), "marks": r.marks, "levels": levels_json(r), "facing": facing_json(r),
        // 成交连同“什么时候收到的”一起存：重启后重读的话，收到时刻就不对了
        "trades": trades_json(r),
    })
}

fn read_round(run: i64, start: i64, v: &Value) -> Option<Round> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let mut r = Round::new(run, start, text("slug")?.into(), text("market")?);
    (r.v2, r.yes_up) = (v.get("v2")?.as_bool()?, v.get("yes_up")?.as_bool()?);
    r.tokens = serde_json::from_value(v.get("tokens")?.clone()).ok()?;
    r.sets = serde_json::from_value(v.get("sets")?.clone()).ok()?;
    (r.fee_bps, r.fee_exp) = (v.get("fee_bps")?.as_u64()? as u32, v.get("fee_exp")?.as_u64()? as u32);
    (r.published, r.found) = (v.get("published")?.as_i64()?, v.get("found")?.as_i64()?);
    r.marks = v.get("marks")?.as_array()?.clone();
    for s in v.get("stakes")?.as_array()? {
        let (g, scene) = (Group::parse(s.get("g")?.as_str()?)?, Scene::parse(s.get("s")?.as_str()?)?);
        let orders: Vec<Order> = serde_json::from_value(s.get("orders")?.clone()).ok()?;
        let at = r.stake_mut(g, scene);
        (at.orders, at.note, at.stop) = (orders, s.get("note")?.as_str()?.into(), s.get("stop")?.as_bool()?);
    }
    let key = |l: &Value| {
        let side = Side::BOTH.into_iter().find(|x| Some(x.key()) == l.get(0).and_then(Value::as_str))?;
        Some((side, Cents(l.get(1)?.as_u64()? as u8)))
    };
    for l in v.get("levels")?.as_array()? {
        let points = l.get(2)?.as_array()?.iter().map(|p| Some((p.get(0)?.as_i64()?, p.get(1)?.as_str()?.parse().ok()?)));
        r.tape.levels.insert(key(l)?, points.collect::<Option<_>>()?);
    }
    for l in v.get("facing")?.as_array()? {
        let points =
            l.get(2)?.as_array()?.iter().map(|p| Some((p.get(0)?.as_i64()?, p.get(1)?.as_str()?.parse().ok()?, p.get(2)?.as_i64()?)));
        r.tape.facing.insert(key(l)?, points.collect::<Option<_>>()?);
    }
    r.tape.add(read_trades(v.get("trades")?)?);
    r.dirty = false;
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::super::tape::Fill;
    use super::*;
    use crate::util::num::Shares;

    const T: i64 = 1_798_030_800_000;

    fn round() -> Round {
        let mut r = Round::new(1, T, "btc-updown-5m-1".into(), "77".into());
        (r.tokens, r.fee_bps, r.fee_exp, r.v2) = (["1".into(), "2".into()], 200, 2, true);
        r.marks.push(json!({"point": 300, "signal": {"d": -3.25}}));
        let o = Order {
            lead: true,
            side: Side::Up,
            price: 50,
            shares: Shares::whole(40).0,
            sent: 1,
            live: 2,
            ahead: 3,
            pulled: 4,
            gone: 5,
            fills: vec![
                Fill { at: 8, seen: 9, shares: Shares::whole(5).0, quote: true },
                Fill { at: 9, seen: 10, shares: Shares::whole(7).0, quote: false },
            ],
            left: 0,
        };
        r.stake_mut(Group::B, Scene::Strict).orders.push(o);
        r.stake_mut(Group::C, Scene::Loose).note = "没有信号".into();
        r.tape.levels.insert((Side::Down, Cents(49)), vec![(5, 7), (9, u128::MAX)]);
        r.tape.facing.insert((Side::Up, Cents(50)), vec![(8, Shares::whole(5).0, 9)]);
        let leg = Leg { side: Side::Down, price: Cents(49).wei() as u128, shares: 5, who: [0xab; 20] };
        r.tape.trades.push(Trade { id: "x".into(), sweep: "s".into(), at: 1, done: 2, seen: 3, legs: vec![leg] });
        r.firsts = vec![("甲".into(), None)];
        r
    }

    #[test]
    fn a_round_comes_back_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.sqlite3");
        let (rules, other) = (json!({"a": 48}), json!({"a": 47}));
        let reopen = |rules: &Value, now: i64| LabDb::open(&path, rules, "东京", now, "2026-12-23", 4_500).unwrap();
        let (db, kept) = reopen(&rules, T - 1_000);
        assert!(kept.run == 1 && kept.rounds.is_empty() && kept.prices.1.is_empty());
        let r = round();
        db.keep(&r);
        db.prices(vec![(T / 1000 - 9, 5), (T / 1000 - 4, 7), (T / 1000 - 3, 8)]);
        db.delays("2026-12-23".into(), vec![("price", "[[1,2]]".into())]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(db.flush()).unwrap();
        db.close();
        let (db, kept) = reopen(&rules, T - 500);
        assert_eq!(
            (kept.run, kept.rounds.len(), kept.prices, kept.delays.len()),
            (1, 1, (T / 1000 - 4, vec![7, 8]), 1),
            "同样的规则接着记"
        );
        let back = &kept.rounds[0];
        assert_eq!((&back.stakes, &back.tokens, back.v2, back.fee_bps, back.fee_exp), (&r.stakes, &r.tokens, true, 200, 2));
        assert_eq!((&back.marks, &back.tape.levels, &back.tape.facing), (&r.marks, &r.tape.levels, &r.tape.facing));
        assert_eq!(&back.tape.trades, &r.tape.trades, "成交的收到时刻不能变");
        // 结清：成绩和原始数据都在，未结清里没有了
        db.finish(&r, Some(Outcome::Up), T + 300_000, T + 400_000, &[[7; 20]]);
        rt.block_on(db.flush()).unwrap();
        let c = crate::storage::backup::open(&path).unwrap();
        let row: (String, String, String, String) = c
            .query_row("SELECT up, up_cost, pnl, quoted FROM stakes WHERE grp='B' AND scene='strict'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!(row, ("12".into(), "6".into(), "6".into(), "5".into()));
        let blob: Vec<u8> = c.query_row("SELECT tape FROM rounds", [], |r| r.get(0)).unwrap();
        let tape = unsqueeze(&blob).unwrap();
        assert_eq!((&tape["trades"][0]["legs"][0][1], tape["own"][0].as_str().unwrap().len()), (&json!("490000000000000000"), 42));
        let n: i64 = c.query_row("SELECT (SELECT COUNT(*) FROM active) * 100 + (SELECT COUNT(*) FROM stakes)", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 8);
        db.keep(&r);
        rt.block_on(db.flush()).unwrap();
        db.close();
        // 改了规则：另起一轮，没开场的作废
        let (db, kept) = reopen(&other, T - 100);
        assert!(kept.run == 2 && kept.rounds.is_empty());
        db.close();
    }

    #[test]
    fn failed_writes_wait_their_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = LabDb::open(&dir.path().join("lab.sqlite3"), &json!({}), "", T, "2026-12-23", 4_500).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        db.break_writes(true);
        db.outage(1, "price", 2, "测试".into());
        let told = db.flush();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while db.failing().is_none() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(db.failing().is_some());
        // 写不进时：没结清的不排队（内存里就是最新的），结清的最多等一千场
        let r = round();
        assert!(!db.keep(&r));
        for _ in 0..HELD + 7 {
            db.finish(&r, None, T, T, &[]);
        }
        assert!(db.held.load(Ordering::Relaxed) == HELD && db.waiting.load(Ordering::Relaxed) <= HELD + 1);
        db.break_writes(false);
        rt.block_on(told).unwrap();
        rt.block_on(db.flush()).unwrap();
        assert!(db.failing().is_none() && db.keep(&r));
        assert_eq!(db.held.load(Ordering::Relaxed), 0, "写完了名额要还回去");
        let c = crate::storage::backup::open(db.path()).unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM links WHERE kind='price'", [], |r| r.get::<_, i64>(0)).unwrap(),
            1,
            "恢复后补上，不丢也不重"
        );
        let copy = crate::storage::backup::backup_of(&c, dir.path(), "lab", T, "", "runs").unwrap();
        assert!(copy.exists());
        db.close();
    }

    #[test]
    fn the_real_book_and_a_second_program_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let open = |p: &Path| LabDb::open(p, &json!({}), "", T, "2026-12-23", 4_500).map(|x| x.0);
        // 预挂的账本：一个字节都不能动
        let real = dir.path().join("preopen.sqlite3");
        Connection::open(&real)
            .unwrap()
            .execute_batch("CREATE TABLE pairs (slug TEXT, body TEXT); INSERT INTO pairs VALUES ('a','b');")
            .unwrap();
        let before = std::fs::read(&real).unwrap();
        let why = open(&real).err().unwrap();
        assert!(why.contains("是预挂的账本") && std::fs::read(&real).unwrap() == before, "{why}");
        // 别的版本记的：不硬写，说清楚怎么办
        let old = dir.path().join("old.sqlite3");
        Connection::open(&old).unwrap().execute_batch("CREATE TABLE runs (id INTEGER PRIMARY KEY, node TEXT)").unwrap();
        assert!(open(&old).err().unwrap().contains("是别的版本记的"));
        // 同一份模拟账本：第二个打不开，第一个关掉以后才行
        let path = dir.path().join("lab.sqlite3");
        let first = open(&path).unwrap();
        assert!(open(&path).err().unwrap().contains("另一个程序"));
        first.close();
        open(&path).unwrap().close();
    }
}
