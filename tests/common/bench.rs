//! 三组模拟的测试台：起程序、走时间、出结果，和两层核对。
//!
//! 原始数据（成交、盘口）和模拟交易所生成的逐笔对；决定和成交用 Python 从原始数据重算一遍再对。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use preopen::lab::db::unsqueeze;
use preopen::lab::world::Order;
use preopen::order::pair::Side;

use super::floor::Move;
use super::push::Push;
use super::rig::{env, Opts, Rig, NOON};

pub const M: i64 = 60_000;
pub const ONE: u128 = 1_000_000_000_000_000_000;

/// 一套接在模拟交易所、模拟推送和模拟币安上的程序。
pub struct Bench {
    pub r: Rig,
    pub push: Arc<Push>,
}

impl Bench {
    /// 预挂关着，只跑模拟。
    pub fn new(speed: f64, more: &[(&'static str, &str)]) -> Bench {
        let mut b = Bench::prepare(speed, more);
        b.r.start();
        b
    }
    pub fn prepare(speed: f64, more: &[(&'static str, &str)]) -> Bench {
        let mut r = Rig::prepare(Opts {
            at: NOON + 20_000,
            speed,
            lag_ms: 5_000,
            ahead_min: 30,
            env: env(&[("PREOPEN_15M", "off"), ("LIVE", "off")]),
        });
        r.sim.st.lock().floor_seed = 20_261_224;
        let push = r.rt.block_on(Push::start(r.sim.clone()));
        for (k, v) in push.env() {
            r.env.insert(k.into(), v);
        }
        r.env.insert("LAB_DB".into(), r.dir.path().join("lab.sqlite3").display().to_string());
        for (k, v) in more {
            r.env.insert((*k).into(), v.to_string());
        }
        Bench { r, push }
    }
    /// 走到 `ms`，期间结束了的场次出结果。
    pub fn run_to(&self, ms: i64) {
        while self.r.clock.now_ms() < ms {
            self.resolve();
            std::thread::sleep(Duration::from_millis(3));
        }
        self.resolve();
    }
    pub fn resolve(&self) {
        let now = self.r.clock.now_ms();
        let ended: Vec<(String, i64)> = {
            let st = self.r.sim.st.lock();
            let done = st.markets.values().filter(|m| m.winner.is_none() && m.start + 5 * M + 20_000 < now);
            done.map(|m| (m.slug.clone(), 1 + (m.start / 300_000 * 7 % 5) % 2)).collect()
        };
        for (slug, w) in ended {
            self.r.sim.resolve(&slug, w);
        }
    }
    /// 等模拟账本写到磁盘。
    pub fn settle(&self) {
        if let Some(s) = self.r.eng().lab.session() {
            let _ = self.r.rt.block_on(s.db.flush());
        }
    }
    pub fn db(&self) -> rusqlite::Connection {
        preopen::storage::backup::open(&self.r.dir.path().join("lab.sqlite3")).unwrap()
    }
    pub fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |r| r.get(0)).unwrap()
    }
    pub fn texts(&self, sql: &str) -> Vec<String> {
        let c = self.db();
        let mut q = c.prepare(sql).unwrap();
        let out = q.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect();
        out
    }
    pub fn orders(&self, grp: &str, scene: &str) -> BTreeMap<i64, (Vec<Order>, String)> {
        let c = self.db();
        let mut q = c.prepare("SELECT start, orders, note FROM stakes WHERE grp=?1 AND scene=?2").unwrap();
        let rows = q
            .query_map([grp, scene], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .unwrap()
            .map(Result::unwrap);
        rows.map(|(start, o, note)| (start, (serde_json::from_str(&o).unwrap(), note))).collect()
    }

    /// 用 Python 从原始数据重算一遍（tools/lab/replay.py），全部一致才算过。
    pub fn recheck(&self) -> String {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/lab/replay.py");
        let out = std::process::Command::new("python3")
            .arg("-I")
            .arg(script)
            .arg(self.r.dir.path().join("lab.sqlite3"))
            .output()
            .expect("要装 python3");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
        text
    }

    /// 存下的原始数据和模拟交易所发生过的逐笔对：成交一笔不少、挂上时前面的量没算错、盘口记录没走样。
    pub fn against_the_floor(&self) -> usize {
        let (c, mut checked) = (self.db(), 0);
        let mut q = c.prepare("SELECT start, slug, tape FROM rounds WHERE run=(SELECT MAX(id) FROM runs)").unwrap();
        let rows: Vec<(i64, String, Vec<u8>)> =
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
        let st = self.r.sim.st.lock();
        for (start, slug, blob) in rows {
            let tape = unsqueeze(&blob).unwrap();
            let id = st.by_slug[&slug];
            let moves = &st.tales[&id].moves;
            // 某一刻某一档真正挂着多少
            let size = |side: Side, price: u8, at: i64| {
                let mut n = 0i64;
                for (_, m) in moves.iter().filter(|m| m.0 <= at) {
                    match m {
                        Move::Add(s, p, k) if (*s, *p) == (side, price) => n += *k as i64,
                        Move::Cut(s, p, k) if (*s, *p) == (side, price) => n -= *k as i64,
                        Move::Sweep(s, legs) if *s == side => n -= legs.iter().filter(|l| l.0 == price).map(|l| l.1 as i64).sum::<i64>(),
                        _ => {}
                    }
                }
                n as u128 * ONE
            };
            let mut first = i64::MAX;
            for (grp, scene) in [("A", "strict"), ("A2", "loose"), ("B", "strict"), ("B", "loose"), ("C", "strict")] {
                let list: String = c
                    .query_row(
                        "SELECT orders FROM stakes WHERE start=?1 AND grp=?2 AND scene=?3 ORDER BY run DESC",
                        rusqlite::params![start, grp, scene],
                        |r| r.get(0),
                    )
                    .unwrap();
                for o in serde_json::from_str::<Vec<Order>>(&list).unwrap() {
                    let near: Vec<u128> = moves
                        .iter()
                        .map(|m| m.0)
                        .filter(|t| (o.sent..=o.live).contains(t))
                        .chain([o.sent, o.live])
                        .map(|t| size(o.side, o.price, t))
                        .collect();
                    assert!(near.contains(&o.ahead), "{slug} {grp} {}¢ 前面的量：记的 {}，那时真有 {near:?}", o.price, o.ahead);
                    first = first.min(o.live);
                    checked += 1;
                }
            }
            // 每一笔扫单：时刻、方向、价、份数都一样
            let mut mine: BTreeMap<(i64, String, u8), u128> = BTreeMap::new();
            for t in tape["trades"].as_array().unwrap() {
                for l in t["legs"].as_array().unwrap() {
                    let price: u128 = l[1].as_str().unwrap().parse().unwrap();
                    *mine.entry((t["at"].as_i64().unwrap(), l[0].as_str().unwrap().into(), (price / (ONE / 100)) as u8)).or_default() +=
                        l[2].as_str().unwrap().parse::<u128>().unwrap();
                }
            }
            let mut real: BTreeMap<(i64, String, u8), u128> = BTreeMap::new();
            for (at, m) in moves {
                if let Move::Sweep(s, legs) = m {
                    legs.iter().for_each(|l| *real.entry((*at, s.key().into(), l.0)).or_default() += l.1 as u128 * ONE);
                }
            }
            let from = first.min(start - 430_000);
            real.retain(|k, _| k.0 > from);
            mine.retain(|k, _| k.0 > from);
            assert_eq!(mine, real, "{slug} 的成交");
            // 盘口上记下的每一次变化，都是那一刻真实的量
            for l in tape["levels"].as_array().unwrap() {
                let side = if l[0] == "up" { Side::Up } else { Side::Down };
                for p in l[2].as_array().unwrap() {
                    let (at, n) = (p[0].as_i64().unwrap(), p[1].as_str().unwrap().parse::<u128>().unwrap());
                    assert_eq!(n, size(side, l[1].as_u64().unwrap() as u8, at), "{slug} {} {}¢ 在 {at}", l[0], l[1]);
                    checked += 1;
                }
            }
            // 对面撞上来的量也是：那一刻对面不低于 100¢ − 我们的价的买单一共多少
            for l in tape["facing"].as_array().unwrap() {
                let side = if l[0] == "up" { Side::Up } else { Side::Down };
                let ours = l[1].as_u64().unwrap() as u8;
                for p in l[2].as_array().unwrap() {
                    let (at, n) = (p[0].as_i64().unwrap(), p[1].as_str().unwrap().parse::<u128>().unwrap());
                    assert_eq!(
                        n,
                        (100 - ours..=60).map(|c| size(side.other(), c, at)).sum::<u128>(),
                        "{slug} {} {ours}¢ 对面在 {at}",
                        l[0]
                    );
                    checked += 1;
                }
            }
        }
        checked
    }

    /// 一条写请求都没有。这里没开模拟运行（DRY_RUN=false），真发了就会被看到；登录是预挂自己做的。
    pub fn no_orders(&self) {
        for kind in ["place", "remove", "remove-hash", "authorize"] {
            assert!(self.r.sim.seen(kind).is_empty(), "模拟盘发了 {kind} 请求");
        }
        assert!(self.r.sim.orders().is_empty() && self.r.sim.st.lock().sent_tx.is_empty());
    }
}
