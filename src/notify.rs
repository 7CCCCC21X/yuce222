//! 提醒和运行日志。
//!
//! 提醒发到 Telegram，同时留在控制台；同一件事 10 分钟内只说一次。
//! 运行日志由 tracing 写进内存环和滚动文件，写文件在单独线程，交易线程不等磁盘。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::util::clock::Clock;
use crate::util::text::{brief, redact};

const SAME_MS: i64 = 600_000;
const KEEP: usize = 300;

/// 这些事不受“通知开关”影响：止损、停摆、对不上账。
const MUST: [&str; 14] = [
    "clock",
    "key",
    "cancel",
    "web",
    "kill",
    "preopen:loss",
    "preopen:card",
    "stall",
    "preopen:reconcile",
    "predict:protocol",
    "redeem",
    "handover",
    "db",
    "safe",
];

#[derive(Clone, Debug, Serialize)]
pub struct Note {
    pub at: i64,
    pub key: String,
    pub text: String,
}

pub struct Notes {
    clock: Clock,
    recent: Mutex<VecDeque<Note>>,
    said: Mutex<HashMap<String, i64>>,
    out: mpsc::Sender<String>,
    on: AtomicBool,
    dropped: AtomicU64,
}

impl Notes {
    pub fn new(clock: Clock) -> (Arc<Notes>, mpsc::Receiver<String>) {
        let (out, inbox) = mpsc::channel(200);
        let notes =
            Notes { clock, recent: Mutex::default(), said: Mutex::default(), out, on: AtomicBool::new(true), dropped: AtomicU64::new(0) };
        (Arc::new(notes), inbox)
    }

    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    /// 说一件事；同一个 `key` 10 分钟内只说一次。返回这次有没有说。
    pub fn tell(&self, key: &str, text: impl Into<String>) -> bool {
        self.tell_every(key, SAME_MS, text)
    }

    pub fn tell_every(&self, key: &str, every_ms: i64, text: impl Into<String>) -> bool {
        let (now, text) = (self.clock.now_ms(), redact(&text.into()));
        {
            let mut said = self.said.lock();
            if said.get(key).is_some_and(|at| now - at < every_ms) {
                return false;
            }
            if said.len() > 2000 {
                said.retain(|_, at| now - *at < 86_400_000);
            }
            said.insert(key.to_string(), now);
        }
        tracing::info!(target: "notice", "{text}");
        {
            let mut r = self.recent.lock();
            r.push_back(Note { at: now, key: key.into(), text: text.clone() });
            while r.len() > KEEP {
                r.pop_front();
            }
        }
        if (self.on.load(Ordering::Relaxed) || MUST.iter().any(|m| key.starts_with(m))) && self.out.try_send(text).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// 忘掉说过这件事：下次马上再说。
    pub fn forget(&self, key: &str) {
        self.said.lock().remove(key);
    }

    pub fn recent(&self, n: usize) -> Vec<Note> {
        self.recent.lock().iter().rev().take(n).cloned().collect()
    }
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// 一行运行日志。
#[derive(Clone, Debug, Serialize)]
pub struct Line {
    pub n: u64,
    pub at: i64,
    pub level: &'static str,
    pub text: String,
}

/// 内存里的最近日志，给控制台看。
#[derive(Default)]
pub struct LogRing {
    lines: Mutex<VecDeque<Line>>,
    count: AtomicU64,
}

const LINES: usize = 3000;

impl LogRing {
    pub fn push(&self, at: i64, level: &'static str, text: String) {
        let n = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        let mut l = self.lines.lock();
        l.push_back(Line { n, at, level, text });
        while l.len() > LINES {
            l.pop_front();
        }
    }

    /// 编号大于 `after`、级别和文字都对得上的最近 `limit` 行，新的在前。
    pub fn read(&self, after: u64, level: &str, find: &str, limit: usize) -> Vec<Line> {
        let rank = |l: &str| ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"].iter().position(|x| *x == l).unwrap_or(9);
        let most = if level.is_empty() { 9 } else { rank(level) };
        let lines = self.lines.lock();
        lines
            .iter()
            .rev()
            .take_while(|l| l.n > after)
            .filter(|l| rank(l.level) <= most && (find.is_empty() || l.text.contains(find)))
            .take(limit)
            .cloned()
            .collect()
    }
}

/// 把 tracing 事件抄进 [`LogRing`]，抄之前去掉密钥样的文字。
pub struct RingLayer(pub Arc<LogRing>);

struct Words(String);

impl tracing::field::Visit for Words {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RingLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut words = Words(String::new());
        event.record(&mut words);
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        self.0.push(at, event.metadata().level().as_str(), brief(&redact(&words.0), 600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_thing_is_said_once() {
        let clock = Clock::simulated(1_798_048_800_000, 1.0);
        let (n, mut rx) = Notes::new(clock);
        assert!(n.tell("a", "一") && !n.tell("a", "一") && n.tell("b", "二"));
        assert_eq!((rx.try_recv().unwrap().as_str(), rx.try_recv().unwrap().as_str()), ("一", "二"));
        n.set_on(false);
        assert!(n.tell("c", "三") && n.tell("preopen:loss:stop:1", "止损"));
        assert_eq!(rx.try_recv().unwrap(), "止损", "关了通知也要说止损");
        assert_eq!(n.recent(10).len(), 4);
    }

    #[test]
    fn log_lines_are_filtered() {
        let r = LogRing::default();
        for i in 0..LINES + 10 {
            r.push(i as i64, if i % 2 == 0 { "INFO" } else { "ERROR" }, format!("第 {i} 行"));
        }
        let last = r.read(0, "", "", 1)[0].n;
        assert_eq!(last, LINES as u64 + 10);
        assert!(r.read(0, "ERROR", "", 50).iter().all(|l| l.level == "ERROR"));
        assert_eq!(r.read(last - 3, "", "", 50).len(), 3);
        assert_eq!(r.read(0, "", "第 3000 行", 50).len(), 1);
    }
}
