//! 延迟统计：每个阶段单独一条，区分本地处理、网络和交易所处理，只记真实测到的数字。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use parking_lot::Mutex;
use serde::Serialize;

macro_rules! stages {
    ($($name:ident => $label:literal, $kind:ident, $hint:literal;)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        #[repr(usize)]
        pub enum Stage { $($name),* }
        impl Stage {
            pub const ALL: &'static [Stage] = &[$(Stage::$name),*];
            pub const fn label(self) -> &'static str { match self { $(Stage::$name => $label),* } }
            pub const fn kind(self) -> Kind { match self { $(Stage::$name => Kind::$kind),* } }
            pub const fn hint(self) -> &'static str { match self { $(Stage::$name => $hint),* } }
        }
    };
}

/// 这段时间花在哪里。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
pub enum Kind {
    /// 本机计算、排队、落盘。
    #[serde(rename = "本地")]
    Local,
    /// 往返时间，含网络和对方处理，单从客户端分不开。
    #[serde(rename = "网络和交易所")]
    Remote,
    /// 两者相加。
    #[serde(rename = "合计")]
    Total,
}

stages! {
    Publish => "发布到查到", Remote, "交易所写的公开时刻到查到，按两边时钟可能的误差取上限；没写公开时刻时，用最后一次查还没有到查到的间隔";
    ListingRead => "查场次一次往返", Remote, "一次场次查询：发出到读完应答";
    Verify => "市场验证", Local, "解析应答、核对标题、代币、状态、交易时段";
    Risk => "风控检查", Local, "止损、余额、资金上限、限流、快照新旧等全部闸门";
    Build => "构建订单", Local, "金额、盐、请求正文";
    Sign => "签名", Local, "两边订单哈希、签名和签后核对";
    Persist => "落盘", Local, "下单记录提交到数据库（含等待磁盘）";
    PlaceQueue => "下单排队", Local, "等接口额度";
    PlaceWire => "下单写出", Local, "交给网络层到第一个字节写进套接字";
    PlaceAnswer => "下单应答", Remote, "写进套接字到读完应答";
    LocalPlace => "本地下单合计", Local, "拿到场次信息到请求写进套接字，不含等接口额度";
    SeenToPlaced => "查到到双边挂上", Total, "读到新场次到第一档两边都确认挂上（更深的档故意晚几秒，不算）";
    CancelDrift => "撤单调度误差", Local, "计划撤单时刻到请求写进套接字";
    CancelTimer => "撤单定时误差", Local, "计划撤单时刻到定时器触发";
    CancelAnswer => "撤单应答", Remote, "撤单请求写进套接字到读完应答";
    CancelDone => "撤单完成", Total, "计划撤单时刻到确认离开盘口";
    OrderRead => "读订单往返", Remote, "一次订单查询的往返";
    Snapshot => "账户快照", Remote, "读完全部挂单和余额";
    ChainRead => "链上读数", Remote, "一次节点查询的往返";
    DbCommit => "数据库提交", Local, "写入线程的一次事务";
}

const RECENT: usize = 4096;

struct Series {
    all: Histogram<u64>,
    recent: VecDeque<(Instant, u64)>,
    last: u64,
}

/// 不好用耗时表示的事，数次数。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Count {
    /// 撤单请求没成：超时、断线、5xx、被拒。
    CancelFailed,
    /// 没等到应答，换一条连接补发。
    CancelResent,
    /// 到签名到期都没能撤掉的单。
    CancelMissed,
    /// 比计划时刻提前写出去的撤单请求。
    CancelEarly,
    /// 下单结果未知的单。
    PlaceUnknown,
}

impl Count {
    pub const ALL: [Count; 5] = [Count::CancelFailed, Count::CancelResent, Count::CancelMissed, Count::CancelEarly, Count::PlaceUnknown];
    pub const fn label(self) -> &'static str {
        match self {
            Count::CancelFailed => "撤单请求没成",
            Count::CancelResent => "撤单换连接补发",
            Count::CancelMissed => "到期前没撤掉的单",
            Count::CancelEarly => "提前发出的撤单",
            Count::PlaceUnknown => "下单结果未知",
        }
    }
    /// 出现一次就值得看一眼的；其余是网络不好时的正常应对。
    pub const fn is_bad(self) -> bool {
        matches!(self, Count::CancelMissed | Count::CancelEarly)
    }
}

pub struct Metrics {
    series: Vec<Mutex<Series>>,
    counts: [AtomicU64; Count::ALL.len()],
    started: Instant,
}

/// 一个阶段的分位数，单位毫秒。
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub stage: &'static str,
    pub kind: Kind,
    pub hint: &'static str,
    pub count: u64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub p999: f64,
    pub max: f64,
    pub last: f64,
    /// 最近一小时。
    pub hour_count: usize,
    pub hour_p50: f64,
    pub hour_p99: f64,
    pub hour_max: f64,
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics {
            series: Stage::ALL
                .iter()
                .map(|_| {
                    Mutex::new(Series {
                        // 1 微秒到 1 小时，三位有效数字
                        all: Histogram::new_with_bounds(1, 3_600_000_000, 3).expect("直方图范围"),
                        recent: VecDeque::new(),
                        last: 0,
                    })
                })
                .collect(),
            counts: Default::default(),
            started: Instant::now(),
        }
    }
}

impl Metrics {
    pub fn record(&self, stage: Stage, d: Duration) {
        let us = d.as_micros().min(3_600_000_000) as u64;
        let mut s = self.series[stage as usize].lock();
        let _ = s.all.record(us.max(1));
        if s.recent.len() >= RECENT {
            s.recent.pop_front();
        }
        s.recent.push_back((Instant::now(), us));
        s.last = us;
    }

    pub fn add(&self, what: Count, n: u64) {
        self.counts[what as usize].fetch_add(n, Ordering::Relaxed);
    }
    pub fn counted(&self, what: Count) -> u64 {
        self.counts[what as usize].load(Ordering::Relaxed)
    }

    /// 负数记成 0；撤单比计划早一毫秒以上的另外数出来，不能混在“零误差”里。
    pub fn record_us(&self, stage: Stage, us: i64) {
        if us < -1_000 && stage == Stage::CancelDrift {
            self.add(Count::CancelEarly, 1);
        }
        self.record(stage, Duration::from_micros(us.max(0) as u64));
    }

    /// 最近一次，毫秒。
    pub fn last_ms(&self, stage: Stage) -> Option<f64> {
        let s = self.series[stage as usize].lock();
        (!s.recent.is_empty()).then_some(s.last as f64 / 1000.0)
    }

    pub fn count(&self, stage: Stage) -> u64 {
        self.series[stage as usize].lock().all.len()
    }

    pub fn summary(&self, stage: Stage) -> Summary {
        let (all, recent, last) = {
            let s = self.series[stage as usize].lock();
            let hour = Duration::from_secs(3600);
            (s.all.clone(), s.recent.iter().filter(|x| x.0.elapsed() < hour).map(|x| x.1).collect::<Vec<_>>(), s.last)
        };
        let ms = |us: u64| us as f64 / 1000.0;
        let q = |p: f64| if all.is_empty() { 0.0 } else { ms(all.value_at_quantile(p)) };
        let mut recent = recent;
        recent.sort_unstable();
        let rq = |p: f64| recent.get(((recent.len() as f64 * p).ceil() as usize).clamp(1, recent.len().max(1)) - 1).map_or(0.0, |v| ms(*v));
        Summary {
            stage: stage.label(),
            kind: stage.kind(),
            hint: stage.hint(),
            count: all.len(),
            p50: q(0.5),
            p95: q(0.95),
            p99: q(0.99),
            p999: q(0.999),
            max: if all.is_empty() { 0.0 } else { ms(all.max()) },
            last: ms(last),
            hour_count: recent.len(),
            hour_p50: rq(0.5),
            hour_p99: rq(0.99),
            hour_max: recent.last().map_or(0.0, |v| ms(*v)),
        }
    }

    pub fn table(&self) -> Vec<Summary> {
        Stage::ALL.iter().map(|s| self.summary(*s)).collect()
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let m = Metrics::default();
        for i in 1..=1000 {
            m.record(Stage::Sign, Duration::from_micros(i));
        }
        let s = m.summary(Stage::Sign);
        assert_eq!(s.count, 1000);
        assert!((s.p50 - 0.5).abs() < 0.01 && (s.p99 - 0.99).abs() < 0.01 && s.max >= 1.0 && s.last == 1.0);
        assert!((s.hour_p50 - 0.5).abs() < 0.01 && s.hour_max == 1.0);
        assert_eq!(m.summary(Stage::Risk).max, 0.0);
        assert_eq!(Stage::ALL.len(), 20);
    }
}
