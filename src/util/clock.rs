//! 时钟。
//!
//! 绝对时间（UTC）= 启动时的锚点 + 单调时钟走过的时间，所以系统时间被突然拨动时，
//! 撤单等定时不会跟着跳：小偏差（校时服务的正常微调）每秒跟随，大跳变要连续三次读到才采纳并告警。
//! 测试用 [`Clock::simulated`]：从任意时刻开始、可以加速，全部等待都按同一个倍速缩短。

use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

#[derive(Clone)]
pub struct Clock(Arc<Inner>);

struct Inner {
    base: Instant,
    /// 锚点时刻的 UTC 微秒；[`Clock::discipline`] 会微调它。
    base_us: AtomicI64,
    /// 本机时间比服务器慢时，另外往前拨这么多微秒；从不往后拨，撤单只会早不会晚。
    bias_us: AtomicI64,
    speed: f64,
    simulated: bool,
    /// 连续几次读到大跳变。
    jumps: AtomicU32,
    /// 采纳过几次大跳变。
    stepped: AtomicU64,
    /// 最近一次校准时看到的偏差（微秒）。
    last_diff_us: AtomicI64,
    /// 服务器时间减本机时间的可能范围（微秒），由应答里的 Date 头收窄。
    server: Mutex<ServerOffset>,
}

#[derive(Clone, Copy)]
struct ServerOffset {
    low: i64,
    high: i64,
    samples: u32,
    since_us: i64,
    /// 上一个统计周期的结果。
    settled: Option<(i64, i64)>,
}

/// 超过这么多就算跳变。
const JUMP_US: i64 = 500_000;
/// 比服务器慢这么多才往前拨：估计本身有几十毫秒的误差。
const SLOW_US: i64 = 250_000;
/// 差得比这还多就不跟了：更像是对方的时间不对，只提醒。
const TRUST_US: i64 = 60_000_000;
/// 服务器时间差每这么久重新估一次。
const SERVER_PERIOD_US: i64 = 600_000_000;

fn system_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
}

impl Clock {
    pub fn system() -> Clock {
        Clock::build(system_us(), 1.0, false)
    }

    /// 从 `start_ms` 开始、以 `speed` 倍速走的时钟（测试、压力测试用）。
    pub fn simulated(start_ms: i64, speed: f64) -> Clock {
        assert!(speed > 0.0);
        Clock::build(start_ms * 1000, speed, true)
    }

    fn build(us: i64, speed: f64, simulated: bool) -> Clock {
        Clock(Arc::new(Inner {
            base: Instant::now(),
            base_us: AtomicI64::new(us),
            bias_us: AtomicI64::new(0),
            speed,
            simulated,
            jumps: AtomicU32::new(0),
            stepped: AtomicU64::new(0),
            last_diff_us: AtomicI64::new(0),
            server: Mutex::new(ServerOffset { low: i64::MIN, high: i64::MAX, samples: 0, since_us: us, settled: None }),
        }))
    }

    pub fn is_simulated(&self) -> bool {
        self.0.simulated
    }

    pub fn now_us(&self) -> i64 {
        self.at(Instant::now())
    }

    pub fn now_ms(&self) -> i64 {
        self.now_us().div_euclid(1000)
    }

    /// 某个单调时刻对应的 UTC 微秒。
    pub fn at(&self, t: Instant) -> i64 {
        let base = self.0.base_us.load(Ordering::Relaxed) + self.0.bias_us.load(Ordering::Relaxed);
        let elapsed = match t.checked_duration_since(self.0.base) {
            Some(d) => d.as_nanos() as i64,
            None => -(self.0.base.duration_since(t).as_nanos() as i64),
        };
        if self.0.speed == 1.0 {
            base + elapsed.div_euclid(1000)
        } else {
            base + (elapsed as f64 * self.0.speed / 1000.0) as i64
        }
    }

    /// 时钟走到 `utc_us` 时的单调时刻；已经过去的返回现在之前的时刻（最早到启动锚点）。
    pub fn instant_at(&self, utc_us: i64) -> Instant {
        let delta = utc_us - self.0.base_us.load(Ordering::Relaxed) - self.0.bias_us.load(Ordering::Relaxed);
        if delta <= 0 {
            return self.0.base;
        }
        let nanos = if self.0.speed == 1.0 { delta as u64 * 1000 } else { (delta as f64 * 1000.0 / self.0.speed) as u64 };
        self.0.base + Duration::from_nanos(nanos)
    }

    /// 比计划时刻（UTC 毫秒）晚了多少现实微秒；早了是负数。
    pub fn late_us(&self, planned_ms: i64, t: Instant) -> i64 {
        let us = self.at(t) - planned_ms * 1000;
        if self.0.speed == 1.0 {
            us
        } else {
            (us as f64 / self.0.speed) as i64
        }
    }

    /// 时钟上的一段时间在现实里有多长。
    pub fn real(&self, d: Duration) -> Duration {
        if self.0.speed == 1.0 {
            d
        } else {
            d.div_f64(self.0.speed)
        }
    }

    pub async fn sleep(&self, d: Duration) {
        tokio::time::sleep(self.real(d)).await;
    }

    pub async fn sleep_ms(&self, ms: i64) {
        if ms > 0 {
            self.sleep(Duration::from_millis(ms as u64)).await;
        }
    }

    /// 睡到时钟上的 `ms`；中途校时有变动时按新的时刻继续等。
    pub async fn sleep_until_ms(&self, ms: i64) {
        loop {
            let left = ms * 1000 - self.now_us();
            if left <= 0 {
                return;
            }
            // 分段睡：最多 30 秒看一次钟
            let part = Duration::from_micros(left as u64).min(Duration::from_secs(30));
            self.sleep(part).await;
        }
    }

    /// 跟随系统时间（每秒一次）。返回这次采纳的跳变（微秒），没有跳变时返回 None。
    pub fn discipline(&self) -> Option<i64> {
        if self.0.simulated {
            return None;
        }
        self.follow(system_us())
    }

    fn follow(&self, system: i64) -> Option<i64> {
        let diff = system - (self.now_us() - self.0.bias_us.load(Ordering::Relaxed));
        self.0.last_diff_us.store(diff, Ordering::Relaxed);
        if diff.abs() < JUMP_US {
            self.0.jumps.store(0, Ordering::Relaxed);
            self.0.base_us.fetch_add(diff, Ordering::Relaxed);
            return None;
        }
        if self.0.jumps.fetch_add(1, Ordering::Relaxed) + 1 < 3 {
            return None;
        }
        self.0.jumps.store(0, Ordering::Relaxed);
        self.0.stepped.fetch_add(1, Ordering::Relaxed);
        self.0.base_us.fetch_add(diff, Ordering::Relaxed);
        // 本机时间变了，之前估的服务器时间差作废
        self.forget_server();
        Some(diff)
    }

    fn forget_server(&self) {
        *self.0.server.lock() = ServerOffset { low: i64::MIN, high: i64::MAX, samples: 0, since_us: self.now_us(), settled: None };
    }

    /// 本机时间确实比服务器慢时跟着往前拨（校时好了再退回来）。返回拨动后的总量（微秒）；没有变动返回 None。
    pub fn follow_server(&self) -> Option<i64> {
        let (low, high) = {
            let s = self.0.server.lock();
            if s.samples < 20 {
                return None;
            }
            (s.low, s.high)
        };
        let bias = self.0.bias_us.load(Ordering::Relaxed);
        let next = if low > SLOW_US {
            bias + low
        } else if bias > 0 && high < -SLOW_US {
            (bias + high).max(0)
        } else {
            return None;
        };
        if next > TRUST_US {
            return None;
        }
        self.0.bias_us.store(next, Ordering::Relaxed);
        self.forget_server();
        Some(next)
    }

    /// 为了不比服务器慢，往前拨了多少毫秒。
    pub fn bias_ms(&self) -> i64 {
        self.0.bias_us.load(Ordering::Relaxed) / 1000
    }

    pub fn steps(&self) -> u64 {
        self.0.stepped.load(Ordering::Relaxed)
    }

    /// 用一次应答的 Date 头（整秒）收窄服务器时间差：服务器写下这个头的时刻在 [发出, 收到] 之间。
    pub fn note_server_date(&self, date_ms: i64, sent_us: i64, received_us: i64) {
        let (low, high) = (date_ms * 1000 - received_us, date_ms * 1000 + 1_000_000 - sent_us);
        let mut s = self.0.server.lock();
        if received_us - s.since_us > SERVER_PERIOD_US {
            if s.samples > 0 && s.low <= s.high {
                s.settled = Some((s.low, s.high));
            }
            (s.low, s.high, s.samples, s.since_us) = (i64::MIN, i64::MAX, 0, received_us);
        }
        s.low = s.low.max(low);
        s.high = s.high.min(high);
        s.samples += 1;
        if s.low > s.high {
            // 前后矛盾（换了边缘节点、本机时间变过）：从这一次重新开始
            (s.low, s.high, s.samples, s.since_us) = (low, high, 1, received_us);
        }
    }

    /// 服务器时间减本机时间的范围（毫秒）；还没有样本时返回 None。
    pub fn server_offset_ms(&self) -> Option<(i64, i64)> {
        let s = self.0.server.lock();
        let (low, high) = if s.samples >= 20 { (s.low, s.high) } else { s.settled.or((s.samples > 0).then_some((s.low, s.high)))? };
        Some((low.div_euclid(1000), high.div_euclid(1000)))
    }
}

/// HTTP 的 Date 头（`Wed, 23 Dec 2026 16:57:43 GMT`）→ 毫秒。
pub fn parse_http_date(text: &str) -> Option<i64> {
    let mut parts = text.split_ascii_whitespace();
    parts.next()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    let month =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| *m == name)? as u32 + 1;
    let year: i32 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':').map(|x| x.parse::<i64>().ok());
    let (h, m, s) = (hms.next()??, hms.next()??, hms.next()??);
    Some(super::time::Date::checked(year, month, day)?.utc_ms() + (h * 3600 + m * 60 + s) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_clock_runs_faster() {
        let c = Clock::simulated(1_000_000, 1000.0);
        std::thread::sleep(Duration::from_millis(20));
        let now = c.now_ms();
        assert!((1_020_000..1_200_000).contains(&now), "{now}");
        assert_eq!(c.real(Duration::from_secs(10)), Duration::from_millis(10));
        let t = c.instant_at(c.now_us() + 5_000_000);
        let left = t.duration_since(Instant::now());
        assert!(left <= Duration::from_millis(5) && left > Duration::from_micros(3000), "{left:?}");
    }

    #[test]
    fn small_drift_is_followed_and_jumps_need_three_looks() {
        let c = Clock::build(system_us(), 1.0, false);
        assert_eq!(c.follow(c.now_us() + 20_000), None);
        assert!((c.now_us() - system_us() - 20_000).abs() < 5_000);
        let target = c.now_us() + 3_600_000_000;
        assert_eq!(c.follow(target), None);
        assert_eq!(c.follow(target), None);
        assert!(c.now_us() < target - 3_000_000_000, "两次还不采纳");
        assert!(c.follow(target).is_some());
        assert!((c.now_us() - target).abs() < 5_000);
        assert_eq!(c.steps(), 1);
        // 只闪了一下的跳变不采纳
        assert_eq!(c.follow(c.now_us() - 9_000_000), None);
        assert_eq!(c.follow(c.now_us()), None);
        assert_eq!(c.follow(c.now_us() - 9_000_000), None);
        assert_eq!(c.steps(), 1);
    }

    #[test]
    fn server_date_narrows_the_offset() {
        let c = Clock::simulated(1_000_000_000, 1.0);
        // 服务器比本机快 300ms，往返 40ms
        for i in 0..200i64 {
            let sent = 1_000_000_000_000 + i * 137_000;
            let server = sent + 20_000 + 300_000;
            c.note_server_date(server.div_euclid(1_000_000) * 1000, sent, sent + 40_000);
        }
        let (low, high) = c.server_offset_ms().unwrap();
        assert!(low <= 300 && 300 <= high && high - low <= 60, "{low}..{high}");
    }

    #[test]
    fn a_slow_clock_catches_up_with_the_server_and_never_falls_back_behind() {
        let c = Clock::build(system_us(), 1.0, false);
        // 对方比本机快 `ahead`；应答里只有整秒
        let hear = |ahead: i64| {
            for i in 0..60i64 {
                let at = c.now_us() + i * 137_000;
                c.note_server_date((at + 10_000 + ahead).div_euclid(1_000_000) * 1000, at, at + 20_000);
            }
        };
        let system = |c: &Clock| c.now_us() - system_us();
        hear(4_000_000);
        let moved = c.follow_server().expect("慢了四秒要跟上");
        assert!((3_900_000..4_010_000).contains(&moved) && (system(&c) - moved).abs() < 5_000, "{moved}");
        assert_eq!(c.follow(system_us()), None);
        assert!((system(&c) - moved).abs() < 5_000, "跟随本机时间时不会把这一段抹掉");
        hear(0);
        assert_eq!(c.follow_server(), None);
        // 本机校时好了，拨多了的退回来；但不会退到比本机还慢
        hear(-9_000_000);
        assert_eq!(c.follow_server(), Some(0));
        hear(-9_000_000);
        assert_eq!(c.follow_server(), None, "本机快不用管：只会早撤");
        // 差得离谱的不信
        hear(3_600_000_000);
        assert_eq!(c.follow_server(), None);
    }

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:10 GMT"), Some(10_000));
        assert_eq!(
            parse_http_date("Wed, 23 Dec 2026 16:57:43 GMT"),
            Some(super::super::time::Date::ymd(2026, 12, 23).utc_ms() + 61_063_000)
        );
        assert_eq!(parse_http_date("坏的"), None);
    }
}
