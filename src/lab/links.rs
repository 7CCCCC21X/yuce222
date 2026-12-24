//! 每一路数据的到达延迟和断线：从对方写的时刻到本机收到，按天统计分位数。
//!
//! 东京和新加坡各跑一份时，另外存下“哪条消息、什么时候收到”，拿两边的文件按同一条消息比先后。

use hdrhistogram::Histogram;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::db::LabDb;
use crate::util::time::beijing_day;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Feed {
    /// 币安秒线：币安写的发出时刻 → 收到。
    Price,
    /// Predict 盘口推送：盘口更新时刻 → 收到。
    Book,
    /// 公开成交：撮合时刻 → 第一次读到。
    Trade,
    /// Predict 接口一次往返。
    Answer,
}

impl Feed {
    pub const ALL: [Feed; 4] = [Feed::Price, Feed::Book, Feed::Trade, Feed::Answer];
    pub const fn key(self) -> &'static str {
        match self {
            Feed::Price => "price",
            Feed::Book => "book",
            Feed::Trade => "trade",
            Feed::Answer => "answer",
        }
    }
    pub const fn name(self) -> &'static str {
        match self {
            Feed::Price => "币安秒线",
            Feed::Book => "Predict 盘口推送",
            Feed::Trade => "Predict 公开成交",
            Feed::Answer => "Predict 接口往返",
        }
    }
    pub const fn hint(self) -> &'static str {
        match self {
            Feed::Price => "币安写的发出时刻到本机收到",
            Feed::Book => "盘口更新时刻到本机收到",
            Feed::Trade => "撮合时刻到本机第一次读到，含上链和轮询的间隔",
            Feed::Answer => "请求写出到读完应答",
        }
    }
}

struct Line {
    hist: Histogram<u64>,
    /// 收到时本机时间还没到对方写的时刻：两边时钟没对准。
    early: u64,
    /// 没带精确时刻、只好用别的时刻代替的。
    rough: u64,
    /// 连着没有；从什么时候起。
    up: bool,
    since: i64,
    last: i64,
    error: String,
}

pub struct Links {
    day: Mutex<String>,
    lines: Vec<Mutex<Line>>,
    /// 攒着待存的到达记录。
    seen: Mutex<Vec<(&'static str, i64, i64, i64)>>,
}

fn fresh() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 3_600_000_000, 3).expect("直方图范围")
}

/// 分布写成 [[微秒, 次数], …]。
fn pack(l: &Line) -> String {
    let rows: Vec<Value> = l.hist.iter_recorded().map(|x| json!([x.value_iterated_to(), x.count_at_value()])).collect();
    json!({"early": l.early, "rough": l.rough, "rows": rows}).to_string()
}

/// 读回来并进 `into`；返回（早到的次数, 时刻不精确的次数）。
pub fn unpack(v: &Value, into: &mut Histogram<u64>) -> (u64, u64) {
    for row in v.get("rows").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(us), Some(n)) = (row.get(0).and_then(Value::as_u64), row.get(1).and_then(Value::as_u64)) {
            let _ = into.record_n(us.max(1), n);
        }
    }
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    (n("early"), n("rough"))
}

/// 一份分布的分位数（毫秒）。
pub fn summary(h: &Histogram<u64>) -> Value {
    let ms = |q: f64| if h.is_empty() { 0.0 } else { h.value_at_quantile(q) as f64 / 1000.0 };
    json!({"count": h.len(), "p50": ms(0.5), "p95": ms(0.95), "p99": ms(0.99), "max": if h.is_empty() { 0.0 } else { h.max() as f64 / 1000.0 }})
}

impl Links {
    pub fn new(now: i64, kept: &[(String, Value)]) -> Links {
        let line = |f: Feed| {
            let mut hist = fresh();
            let (early, rough) = kept.iter().find(|k| k.0 == f.key()).map_or((0, 0), |k| unpack(&k.1, &mut hist));
            Mutex::new(Line { hist, early, rough, up: false, since: now, last: 0, error: String::new() })
        };
        Links { day: Mutex::new(beijing_day(now)), lines: Feed::ALL.map(line).into(), seen: Mutex::default() }
    }

    fn line(&self, f: Feed) -> &Mutex<Line> {
        &self.lines[f as usize]
    }

    /// 收到一条：晚了多少微秒。
    pub fn delay(&self, f: Feed, us: i64) {
        let mut l = self.line(f).lock();
        l.early += u64::from(us < 0);
        let _ = l.hist.record(us.clamp(1, 3_600_000_000) as u64);
    }
    /// 刚才那条没带精确时刻。
    pub fn rough(&self, f: Feed) {
        self.line(f).lock().rough += 1;
    }
    /// 有动静：最近一次收到东西的时刻。
    pub fn alive(&self, f: Feed, now: i64) {
        self.line(f).lock().last = now;
    }
    /// 存一条到达记录，给两地对比用。`server` 毫秒，`seen` 微秒。
    /// 盘口推送太多，只存八分之一：按对方写的时刻挑，两台机器挑中的是同一批。
    pub fn arrived(&self, f: Feed, id: i64, server: i64, seen: i64) {
        if f != Feed::Book || (server as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 61 == 0 {
            self.seen.lock().push((f.key(), id, server, seen));
        }
    }

    /// 连上了：断过的记下断了多久。
    pub fn up(&self, f: Feed, now: i64, db: &LabDb) {
        let mut l = self.line(f).lock();
        if !l.up {
            if !l.error.is_empty() {
                db.outage(l.since, f.key(), now - l.since, std::mem::take(&mut l.error));
            }
            (l.up, l.since) = (true, now);
        }
        l.last = now;
    }
    /// 断了，或者还是连不上。
    pub fn down(&self, f: Feed, now: i64, why: &str) {
        let mut l = self.line(f).lock();
        if l.up {
            tracing::info!("三组模拟：{}断了：{why}", f.name());
            (l.up, l.since) = (false, now);
        }
        l.error = why.to_string();
    }
    /// 断了多久；连着时返回 None。
    pub fn outage(&self, f: Feed, now: i64) -> Option<(i64, String)> {
        let l = self.line(f).lock();
        (!l.up).then(|| (now - l.since, l.error.clone()))
    }
    pub fn last(&self, f: Feed) -> i64 {
        self.line(f).lock().last
    }

    /// 每分钟存一次；过了北京时间零点重新开始数。
    pub fn save(&self, now: i64, db: &LabDb) {
        let today = beijing_day(now);
        let mut day = self.day.lock();
        db.delays(day.clone(), Feed::ALL.map(|f| (f.key(), pack(&self.line(f).lock()))).into());
        if *day != today {
            *day = today;
            for l in &self.lines {
                let mut l = l.lock();
                (l.hist, l.early, l.rough) = (fresh(), 0, 0);
            }
        }
        let list = std::mem::take(&mut *self.seen.lock());
        if !list.is_empty() {
            db.arrivals(list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_of_delays_survives_a_restart() {
        const T: i64 = 1_798_030_800_000;
        let l = Links::new(T, &[]);
        for i in 1..=1000 {
            l.delay(Feed::Book, i * 100);
        }
        l.delay(Feed::Book, -5);
        let text = pack(&l.line(Feed::Book).lock());
        let kept = vec![("book".to_string(), serde_json::from_str(&text).unwrap())];
        let l = Links::new(T, &kept);
        let line = l.line(Feed::Book).lock();
        let s = summary(&line.hist);
        assert_eq!((s["count"].as_u64(), line.early), (Some(1001), 1));
        assert!((s["p50"].as_f64().unwrap() - 50.0).abs() < 0.2 && (s["p99"].as_f64().unwrap() - 99.0).abs() < 0.3, "{s}");
        assert_eq!(summary(&fresh())["p50"], json!(0.0));
    }

    #[test]
    fn outages_are_timed() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = LabDb::open(&dir.path().join("l.sqlite3"), &json!({}), "", 1, "d", 10).unwrap();
        let l = Links::new(1_000, &[]);
        assert_eq!(l.outage(Feed::Price, 1_500), Some((500, String::new())));
        l.up(Feed::Price, 2_000, &db);
        assert!(l.outage(Feed::Price, 3_000).is_none());
        l.down(Feed::Price, 5_000, "对方断开");
        l.down(Feed::Price, 6_000, "连不上");
        assert_eq!(l.outage(Feed::Price, 9_000), Some((4_000, "连不上".into())));
        l.up(Feed::Price, 9_500, &db);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(db.flush()).unwrap();
        let c = crate::storage::backup::open(db.path()).unwrap();
        let rows: Vec<(i64, i64)> = c
            .prepare("SELECT at, ms FROM links WHERE kind='price'")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, [(5_000, 4_500)], "第一次连上不算断线");
        db.close();
    }
}
