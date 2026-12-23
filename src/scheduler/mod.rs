//! 精确定时。
//!
//! 单独一个系统线程负责等：先用绝对时刻睡到目标前一点点，最后几百微秒自旋，误差在微秒级，
//! 不受异步运行时里其他任务影响。撤单循环把下一个时刻设进来，到点被叫醒。

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tokio::sync::Notify;

#[derive(Default)]
struct Armed {
    at: Option<Instant>,
    /// 最近一次到点的时刻。
    fired: Option<Instant>,
    stop: bool,
}

struct Shared {
    armed: Mutex<Armed>,
    changed: Condvar,
    ring: Notify,
}

pub struct Timer(Arc<Shared>);

/// 内核唤醒线程可能晚这么多：提前醒来改用自旋。
const EARLY: Duration = Duration::from_micros(120);

impl Timer {
    pub fn start(spin: Duration, cpu: Option<usize>) -> std::io::Result<Timer> {
        let shared = Arc::new(Shared { armed: Mutex::default(), changed: Condvar::new(), ring: Notify::new() });
        let s = shared.clone();
        std::thread::Builder::new().name("cancel-timer".into()).spawn(move || {
            sharpen(cpu);
            run(&s, spin);
        })?;
        Ok(Timer(shared))
    }

    /// 改成在 `at` 叫醒；None = 不用叫。以前响过、还没人理的作废：它说的不是这个时刻。
    pub fn arm(&self, at: Option<Instant>) {
        let mut a = self.0.armed.lock();
        if a.at != at {
            (a.at, a.fired) = (at, None);
            drop(a);
            self.0.changed.notify_one();
        }
    }

    /// 等到点；返回定时线程发现到点的时刻。被取消时不会丢掉已经到的点。
    pub async fn fired(&self) -> Instant {
        loop {
            let ring = self.0.ring.notified();
            if let Some(t) = self.0.armed.lock().fired.take() {
                return t;
            }
            ring.await;
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.armed.lock().stop = true;
        self.0.changed.notify_one();
    }
}

fn run(s: &Shared, spin: Duration) {
    let mut a = s.armed.lock();
    loop {
        if a.stop {
            return;
        }
        let Some(at) = a.at else {
            s.changed.wait(&mut a);
            continue;
        };
        let now = Instant::now();
        let near = spin + EARLY;
        if at > now + near {
            let _ = s.changed.wait_until(&mut a, at - near);
            continue;
        }
        if at > now {
            // 最后一小段放开锁自旋：期间改了时刻的，下一圈会看到
            parking_lot::MutexGuard::unlocked(&mut a, || {
                while Instant::now() < at {
                    std::hint::spin_loop();
                }
            });
            if a.at != Some(at) {
                continue;
            }
        }
        a.at = None;
        a.fired = Some(Instant::now());
        s.ring.notify_one();
    }
}

/// 让当前线程醒得更准：定时器松弛降到最低；指定了核就绑上去。
pub fn sharpen(cpu: Option<usize>) {
    // SAFETY: 两个调用都只影响当前线程，参数是普通整数和栈上的结构。
    unsafe {
        libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong, 0, 0, 0);
        if let Some(cpu) = cpu.filter(|c| *c < libc::CPU_SETSIZE as usize) {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu, &mut set);
            if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
                tracing::warn!("绑定到 CPU {cpu} 没成：{}", std::io::Error::last_os_error());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rings_on_time_and_follows_changes() {
        let t = Timer::start(Duration::from_micros(200), None).unwrap();
        let mut late = vec![];
        for _ in 0..50 {
            let at = Instant::now() + Duration::from_millis(3);
            t.arm(Some(at));
            let fired = t.fired().await;
            assert!(fired >= at, "不能提前");
            late.push(fired - at);
        }
        late.sort();
        assert!(late[25] < Duration::from_millis(1), "中位误差 {:?}", late[25]);
        // 上一个时刻响过、没人等：换了时刻之后不能马上当成到点
        t.arm(Some(Instant::now() + Duration::from_millis(2)));
        std::thread::sleep(Duration::from_millis(10));
        let next = Instant::now() + Duration::from_millis(30);
        t.arm(Some(next));
        assert!(t.fired().await >= next, "旧的响铃当成了新的");
        // 改早、取消
        t.arm(Some(Instant::now() + Duration::from_secs(60)));
        let soon = Instant::now() + Duration::from_millis(5);
        t.arm(Some(soon));
        assert!(t.fired().await >= soon);
        t.arm(Some(Instant::now() + Duration::from_millis(20)));
        t.arm(None);
        assert!(tokio::time::timeout(Duration::from_millis(60), t.fired()).await.is_err());
    }
}
