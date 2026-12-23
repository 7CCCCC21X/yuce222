//! 停摆监视：登录、快照、扫描、写账本哪一样停久了，主动提醒；恢复了再说一声。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use crate::engine::Engine;
use crate::util::text::span;

/// 各环节最近一次成功的时刻（毫秒）。
#[derive(Default)]
pub struct Pulse {
    pub login: AtomicI64,
    pub snapshot: AtomicI64,
    /// 撤单循环每转一圈记一次。
    pub cancel: AtomicI64,
    pub fills: AtomicU64,
}

/// 同一件事最多一小时说一次；说过“恢复了”又停的，一刻钟后可以再说。
const AGAIN_MS: i64 = 3_600_000;
const RETOLD_MS: i64 = 900_000;

struct Look {
    kind: &'static str,
    /// 最近一次正常的时刻。
    good: i64,
    /// 停多久算停摆。
    after: i64,
    words: String,
    back: &'static str,
}

fn looks(eng: &Engine) -> Vec<Look> {
    let now = eng.now();
    let live = eng.live();
    let (blocked, snap, not_ready) = {
        let st = eng.lock();
        (eng.judge(&st, &live, |j| j.withdrawing()).is_some(), st.gate.snap.clone(), st.gate.not_ready.clone())
    };
    let since = |at: i64| if at > 0 { at } else { eng.started_ms };
    let why = |t: &str| if t.is_empty() { String::new() } else { format!("（{t}）") };
    if !eng.closed.is_empty() {
        // 启动时说过一次；一直没人处理就每小时再说
        return vec![Look { kind: "closed", good: eng.started_ms, after: AGAIN_MS, words: eng.closed_words(), back: "" }];
    }
    let mut out = vec![];
    let failing = eng.store.failing();
    out.push(Look {
        kind: "ledger",
        good: failing.as_ref().map_or(now, |(ms, _)| now - ms),
        after: 60_000,
        words: format!(
            "写不进账本{}。挂着的单留着、到点照撤，先不挂新的；写得进去后自动补记。多半是磁盘满了",
            why(&failing.map(|f| f.1).unwrap_or_default())
        ),
        back: "账本又写得进了",
    });
    out.push(Look {
        kind: "login",
        good: if not_ready.is_empty() { now } else { since(eng.pulse.login.load(Ordering::Relaxed)) },
        after: 300_000,
        words: format!("账户没有就绪{}。就绪之前不挂新单，挂着的单可能撤不掉、成交可能读不到。每 15 秒自动重试", why(&not_ready)),
        back: "账户恢复就绪",
    });
    if !blocked && not_ready.is_empty() {
        let first = if snap.done == 0 { 600_000 } else { 180_000 };
        out.push(Look {
            kind: "snapshot",
            good: since(eng.pulse.snapshot.load(Ordering::Relaxed)),
            after: first.max(2 * snap.stale_ms()),
            words: format!("读不到账户的挂单和余额{}，先不挂新单；挂着的单到点照撤", why(&snap.failed)),
            back: "账户快照恢复了",
        });
        out.push(Look {
            kind: "scan",
            good: since(eng.disc.scanned_at()),
            after: 300_000,
            words: format!("读不到新场次{}，新场次挂不上；挂着的单到点照撤", why(&eng.disc.status(now).note)),
            back: "新场次读取恢复了",
        });
    }
    out
}

/// 哪把接口 Key 不能用了：马上说，好了也说一声。只有一把时由“登录”那一项管。
fn check_keys(eng: &Engine, out: &mut HashMap<usize, i64>) {
    let (now, us, keys) = (eng.now(), eng.clock.now_us(), eng.api.keys());
    for (i, k) in keys.iter().enumerate().filter(|_| keys.len() > 1) {
        let name = if i == 0 { "主 Key".to_string() } else { format!("备用 Key {i}") };
        if let Some(why) = k.off(us) {
            out.insert(i, now);
            eng.notes.tell_every(
                &format!("key:{i}"),
                AGAIN_MS,
                format!("⚠️ 接口{name}用不了，先停用它、改用别的 Key，每分钟再试一次：{why}。到 Predict 后台看看它是不是被删了或停了"),
            );
        } else if out.get(&i).is_some_and(|at| now - at > 180_000) {
            out.remove(&i);
            eng.notes.forget(&format!("key:{i}"));
            eng.notes.tell(&format!("key:back:{i}"), format!("✅ 接口{name}恢复了"));
        }
    }
}

pub async fn run(eng: Arc<Engine>) {
    // 说过的：（说的时刻, 从什么时候停的）
    let mut told: HashMap<&'static str, (i64, i64)> = HashMap::new();
    let mut last: HashMap<&'static str, i64> = HashMap::new();
    let mut keys = HashMap::new();
    while !eng.stopping() {
        eng.ring_or(&eng.bells.watch, 30_000).await;
        if eng.stopping() {
            return;
        }
        if eng.closed.is_empty() {
            check_keys(&eng, &mut keys);
        }
        let now = eng.now();
        for l in looks(&eng) {
            let idle = now - l.good;
            if idle >= l.after {
                let quiet = last.get(l.kind).is_some_and(|at| now - at < AGAIN_MS) && (told.contains_key(l.kind) || idle < RETOLD_MS);
                if quiet {
                    continue;
                }
                last.insert(l.kind, now);
                told.entry(l.kind).or_insert((now, l.good));
                eng.notes.forget(&format!("stall:{}", l.kind));
                eng.notes.tell(&format!("stall:{}", l.kind), format!("⚠️ 已经 {}{}", span(idle / 1000), l.words));
            } else if let Some((_, since)) = told.remove(l.kind) {
                eng.notes.forget(&format!("stall:back:{}", l.kind));
                eng.notes.tell(&format!("stall:back:{}", l.kind), format!("✅ {}（前后约 {}）", l.back, span((now - since) / 1000)));
            }
        }
    }
}
