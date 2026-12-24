//! 给控制台、Telegram、命令行看的：成绩从账本读，状态从正在跑的那份取。
//!
//! 读账本用单独的只读连接，在专门跑重活的线程里做；算好的留十秒。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use hdrhistogram::Histogram;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use super::links::{self, Feed};
use super::stats::{score, shared, verdict, Guess, Hits, Score, Sum, DAYS};
use super::world::{cents_of, Group, Holding, Order, Scene, NEAR_S};
use super::Session;
use crate::engine::Engine;
use crate::market::CardId;
use crate::order::pair::Outcome;
use crate::storage::backup::open as open_read;
use crate::util::num::{usd_signed, Shares, Usd};
use crate::util::time::{beijing_day, hm, DAY_MS};

/// 一天记下的场次到这个比例才算完整的一天。
const FULL_DAY: f64 = 0.8;
const KEEP_MS: i64 = 10_000;
const PAGE: usize = 40;

pub struct Cached {
    run: i64,
    at: i64,
    data: Arc<Value>,
}

pub const fn group_name(g: Group) -> &'static str {
    match g {
        Group::A => "A 双边",
        Group::Twin => "A 同时点对照",
        Group::B => "B 逆势 + 配对",
        Group::C => "C 顺势",
    }
}
pub const fn scene_name(s: Scene) -> &'static str {
    match s {
        Scene::Strict => "保守",
        Scene::Loose => "宽松",
    }
}

fn say(e: rusqlite::Error) -> String {
    format!("模拟账本没读出来：{e}")
}

fn sums(c: &Connection, run: i64, cycle: i64, g: Group, s: Scene) -> rusqlite::Result<Vec<Sum>> {
    let mut q = c.prepare_cached(
        "SELECT start, result, up, down, up_cost, down_cost, placed, late, late_fills, quoted, steps, rebate FROM stakes
         WHERE run=?1 AND grp=?2 AND scene=?3 AND result IS NOT NULL AND placed <> '0' ORDER BY start",
    )?;
    let rows = q.query_map(rusqlite::params![run, g.key(), s.key()], |r| {
        let text = |i: usize| r.get::<_, String>(i);
        let (shares, usd) = (|t: String| Shares::parse(&t).unwrap_or_default(), |t: String| Usd::parse(&t).unwrap_or_default());
        let start: i64 = r.get(0)?;
        Ok(Sum {
            start,
            over: start + cycle,
            outcome: Outcome::parse(&text(1)?).unwrap_or(Outcome::Split),
            holding: Holding { shares: [shares(text(2)?), shares(text(3)?)], cost: [usd(text(4)?), usd(text(5)?)] },
            placed: shares(text(6)?),
            late: shares(text(7)?),
            late_fills: r.get(8)?,
            quoted: shares(text(9)?),
            steps: Sum::read_steps(&text(10)?).unwrap_or_default(),
            rebate: r.get(11)?,
        })
    })?;
    rows.collect()
}

/// 没挂的原因，按类别数：括号里的细节不算。
fn skips(c: &Connection, run: i64, g: Group) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut q =
        c.prepare_cached("SELECT note, COUNT(*) FROM stakes WHERE run=?1 AND grp=?2 AND scene='strict' AND placed='0' GROUP BY note")?;
    let mut all: BTreeMap<String, i64> = BTreeMap::new();
    for row in q.query_map(rusqlite::params![run, g.key()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (note, n) = row?;
        let head = note.split('（').next().unwrap_or("").trim();
        *all.entry(if head.is_empty() { "没有轮到".into() } else { head.to_string() }).or_default() += n;
    }
    let mut out: Vec<_> = all.into_iter().collect();
    out.sort_by_key(|x| -x.1);
    out.truncate(6);
    Ok(out)
}

/// 两个对照账户的预测说中了多少。
fn guesses(c: &Connection, run: i64) -> rusqlite::Result<Value> {
    let mut all: BTreeMap<String, [Hits; 3]> = BTreeMap::new();
    let mut q = c.prepare_cached("SELECT firsts, guess FROM rounds WHERE run=?1")?;
    for row in q.query_map([run], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (firsts, guess) = row?;
        let (Ok(firsts), Ok(g)) =
            (serde_json::from_str::<BTreeMap<String, Option<super::world::First>>>(&firsts), serde_json::from_str::<Guess>(&guess))
        else {
            continue;
        };
        for (name, first) in firsts {
            let known = g.known.get(&name).copied().unwrap_or_default();
            let hits = all.entry(name).or_default();
            let first = first.as_ref().map(|f| (f.side.key(), cents_of(f.price)));
            for (i, (what, seen)) in [(&g.lead, known.0), (&g.fifty, known.0), (&g.trend, known.1)].into_iter().enumerate() {
                if let Some((side, cents)) = what.as_ref().filter(|_| !seen) {
                    hits[i].note((side, *cents), first);
                }
            }
        }
    }
    Ok(all.into_iter().map(|(k, h)| json!({"name": k, "lead": h[0].to_json(), "fifty": h[1].to_json(), "trend": h[2].to_json()})).collect())
}

/// 各路数据的延迟和断线。
fn feeds(c: &Connection, now: i64) -> rusqlite::Result<Vec<Value>> {
    let today = beijing_day(now);
    let mut out = vec![];
    for f in Feed::ALL {
        let (mut day, mut all, mut odd) = (new_hist(), new_hist(), (0, 0));
        let mut q = c.prepare_cached("SELECT day, hist FROM delays WHERE kind=?1 ORDER BY day DESC LIMIT 14")?;
        for row in q.query_map([f.key()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (d, text) = row?;
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            if d == today {
                odd = links::unpack(&v, &mut day);
            }
            links::unpack(&v, &mut all);
        }
        let drops: (i64, i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(ms),0), COALESCE(MAX(ms),0) FROM links WHERE kind=?1 AND at > ?2",
            rusqlite::params![f.key(), now - DAY_MS],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        out.push(json!({"key": f.key(), "name": f.name(), "hint": f.hint(), "today": links::summary(&day), "all": links::summary(&all), "early": odd.0, "rough": odd.1,
                        "drops": drops.0, "down_ms": drops.1, "down_max_ms": drops.2}));
    }
    Ok(out)
}

fn new_hist() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 3_600_000_000, 3).expect("直方图范围")
}

/// 一轮的全部成绩。`run` = 0 取最新的一轮。
fn history(path: &Path, run: i64, now: i64) -> Result<Value, String> {
    let c = open_read(path)?;
    let mut q = c.prepare("SELECT id, started, ended, node, rules FROM runs ORDER BY id DESC LIMIT 50").map_err(say)?;
    let runs: Vec<Value> = q
        .query_map([], |r| {
            let rules: Value = serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null);
            Ok(json!({"id": r.get::<_, i64>(0)?, "started": r.get::<_, i64>(1)?, "ended": r.get::<_, Option<i64>>(2)?, "node": r.get::<_, String>(3)?, "rules": rules}))
        })
        .and_then(Iterator::collect)
        .map_err(say)?;
    let Some(this) = runs.iter().find(|r| run == 0 || r["id"] == json!(run)).cloned() else { return Ok(json!({"runs": runs})) };
    let run = this["id"].as_i64().unwrap_or(0);
    let read = || -> rusqlite::Result<Value> {
        // 每天记下多少场、其中三个时点都没错过的有多少
        let cycle = this["rules"]["market"].as_str().and_then(CardId::of_key).map_or(300_000, |c| c.get().cycle_ms());
        let whole = (DAY_MS / cycle).max(1);
        let mut days: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        let mut q = c.prepare("SELECT start, instr(marks, '\"missed\"') FROM rounds WHERE run=?1")?;
        for row in q.query_map([run], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (start, missed) = row?;
            let d = days.entry(beijing_day(start)).or_default();
            *d = (d.0 + 1, d.1 + i64::from(missed == 0));
        }
        let full = days.values().filter(|d| d.1 as f64 >= FULL_DAY * whole as f64).count();
        let mut groups = vec![];
        let mut twin: [Vec<Sum>; 2] = Default::default();
        for g in [Group::Twin, Group::A, Group::B, Group::C] {
            let mut one = json!({"key": g.key(), "name": group_name(g), "skips": skips(&c, run, g)?});
            for (i, s) in Scene::ALL.into_iter().enumerate() {
                let list = sums(&c, run, cycle, g, s)?;
                let sc = score(&list);
                // B、C 和同时点对照比回撤，只比两边都有成交的场次
                let both = matches!(g, Group::B | Group::C).then(|| shared(&list, &twin[i]));
                let (level, words) = verdict(&sc, both.as_ref(), full);
                let brief = |b: &Score| json!({"filled": b.filled, "pnl": b.pnl, "drawdown": b.drawdown, "drawdown_rate": b.drawdown_rate});
                one[s.key()] = json!({"score": sc, "level": level, "verdict": words, "both": both.map(|b| [brief(&b.0), brief(&b.1)])});
                if g == Group::Twin {
                    twin[i] = list;
                }
            }
            groups.push(one);
        }
        groups.sort_by_key(|g| g["key"].as_str().unwrap_or("").to_string());
        Ok(json!({
            "run": this, "runs": runs, "groups": groups, "guesses": guesses(&c, run)?, "feeds": feeds(&c, now)?,
            "progress": {"full": full, "need": DAYS, "rounds": days.values().map(|d| d.0).sum::<i64>(), "per_day": whole,
                         "days": days.iter().map(|(k, d)| json!([k, d.0, d.1])).collect::<Vec<_>>()},
        }))
    };
    read().map_err(say)
}

/// 同上，十秒内重复问的给同一份。
fn cached(eng: &Engine, path: &Path, run: i64) -> Result<Arc<Value>, String> {
    let now = eng.now();
    if let Some(c) = eng.lab.cache.lock().as_ref().filter(|c| c.run == run && (0..KEEP_MS).contains(&(now - c.at))) {
        return Ok(c.data.clone());
    }
    let data = Arc::new(history(path, run, now)?);
    *eng.lab.cache.lock() = Some(Cached { run, at: now, data: data.clone() });
    Ok(data)
}

fn order_json(o: &Order) -> Value {
    json!({"lead": o.lead, "side": o.side.word(), "price": o.price, "shares": Shares(o.shares).to_string(), "filled": o.filled().to_string(), "late": o.late().to_string(),
           "sent": o.sent, "live": o.live, "ahead": Shares(o.ahead).to_string(), "left": Shares(o.left).to_string(), "pulled": o.pulled, "gone": o.gone,
           "fills": o.fills.iter().map(|f| json!([f.at, f.seen, Shares(f.shares).to_string(), f.quote])).collect::<Vec<_>>()})
}

/// 正在跑的那份现在的样子。
fn live(s: &Session) -> Value {
    let now = s.now();
    let trouble = s.trouble();
    let links: Vec<Value> = Feed::ALL
        .iter()
        .map(|f| {
            let out = s.links.outage(*f, now);
            json!({"key": f.key(), "last": s.links.last(*f), "out_ms": out.as_ref().map(|o| o.0), "why": out.map(|o| o.1)})
        })
        .collect();
    let st = s.st.lock();
    let reading = st.reading(now);
    let open: Vec<Value> = Group::ALL
        .iter()
        .map(|g| {
            let e = Scene::ALL.map(|x| st.exposure(*g, x, now));
            let cap = if *g == Group::A { st.rules.far } else { st.rules.near };
            json!({"key": g.key(), "cap": [cap.rounds, cap.risk.to_string()], "strict": [e[0].0, e[0].1.to_string()], "loose": [e[1].0, e[1].1.to_string()]})
        })
        .collect();
    let near = st.rounds.values().filter(|r| (r.start - now).abs() <= NEAR_S * 1000 + 300_000).map(|r| {
        let stakes = r.stakes.iter().map(|x| {
            json!({"group": x.group.key(), "scene": x.scene.key(), "note": x.note, "orders": x.orders.iter().map(order_json).collect::<Vec<_>>()})
        });
        json!({"start": r.start, "slug": &*r.slug, "name": s.set.rules.card.get().window_name(r.start), "marks": r.marks, "stakes": stakes.collect::<Vec<_>>(),
               "trades": r.tape.trades.len(), "read_at": r.read_at, "done": r.done})
    });
    let near: Vec<Value> = near.collect();
    json!({"now": now, "started": s.started, "trouble": trouble, "signal": reading.as_ref().ok(), "no_signal": reading.err(), "open": open, "near": near,
           "waiting": st.rounds.len(), "links": links, "push": !s.set.predict_ws.is_empty()})
}

/// 整页的数据。要读账本：放在跑重活的线程里调用。
pub fn page(eng: &Engine, run: i64) -> Value {
    let c = &eng.live().config;
    let session = eng.lab.session();
    let p = &c.preopen;
    let card = c.lab.rules.card;
    let mut out = json!({
        // 真实的单也挂在这个市场上：排在模拟单前面，模拟的成交会偏少
        "crowded": !c.dry_run && p.enabled && p.markets.contains(card), "market": card.get().own_name(),
        "on": c.lab.on, "error": c.lab_error, "why": eng.lab.why(), "running": session.is_some(), "testnet": c.identity.chain_id == 97,
        "node": c.lab.node, "db": c.lab.db.display().to_string(), "live": session.as_deref().map(live), "rules": c.lab.rules.to_json(),
    });
    if c.lab.db.exists() {
        match cached(eng, &c.lab.db, run) {
            Ok(v) => out["past"] = (*v).clone(),
            Err(e) => out["past_error"] = json!(e),
        }
    }
    out
}

/// 一组一种情景的逐场明细，新的在前。`all`：没挂的也列。
pub fn rounds(path: &Path, run: i64, g: Group, s: Scene, all: bool, page: usize) -> Result<Value, String> {
    let c = open_read(path)?;
    let run = if run > 0 { run } else { c.query_row("SELECT COALESCE(MAX(id),0) FROM runs", [], |r| r.get(0)).map_err(say)? };
    let some = if all { "" } else { " AND placed <> '0'" };
    let total: i64 = c
        .query_row(
            &format!("SELECT COUNT(*) FROM stakes WHERE run=?1 AND grp=?2 AND scene=?3{some}"),
            rusqlite::params![run, g.key(), s.key()],
            |r| r.get(0),
        )
        .map_err(say)?;
    let market: Option<String> =
        c.query_row("SELECT json_extract(rules, '$.market') FROM runs WHERE id=?1", [run], |r| r.get(0)).unwrap_or(None);
    let card = market.as_deref().and_then(CardId::of_key);
    let sql = format!("SELECT start, result, up, down, up_cost, down_cost, pnl, late, note, orders FROM stakes WHERE run=?1 AND grp=?2 AND scene=?3{some} ORDER BY start DESC LIMIT {PAGE} OFFSET ?4");
    let mut q = c.prepare(&sql).map_err(say)?;
    let rows = q.query_map(rusqlite::params![run, g.key(), s.key(), (page * PAGE) as i64], |r| {
        let start: i64 = r.get(0)?;
        let orders: Vec<Order> = serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default();
        let result: Option<String> = r.get(1)?;
        Ok(json!({
            "start": start, "name": card.map_or(hm(start), |c| c.get().window_name(start)), "result": result.as_deref().and_then(Outcome::parse).map(Outcome::word),
            "up": r.get::<_, String>(2)?, "down": r.get::<_, String>(3)?, "up_cost": r.get::<_, String>(4)?, "down_cost": r.get::<_, String>(5)?,
            "pnl": r.get::<_, Option<String>>(6)?, "late": r.get::<_, String>(7)?, "note": r.get::<_, String>(8)?, "orders": orders.iter().map(order_json).collect::<Vec<_>>(),
        }))
    });
    let rows: Vec<Value> = rows.and_then(Iterator::collect).map_err(say)?;
    Ok(json!({"run": run, "total": total, "size": PAGE, "page": page, "rows": rows}))
}

/// 文字版：Telegram 和命令行用。
pub fn text(eng: Option<&Engine>, path: &Path, now: i64) -> String {
    let mut out = vec![];
    if let Some(eng) = eng {
        let c = &eng.live().config;
        out.push(match eng.lab.session() {
            Some(s) => {
                let st = s.st.lock();
                let sig = st.reading(now).map_or_else(|e| e, |r| format!("偏离 {:+.1} bp，BTC {:.2}", r.d, r.close));
                drop(st);
                format!(
                    "🧪 三组模拟在跑（第 {} 轮，不发真实订单）\n{sig}{}",
                    s.run,
                    s.trouble().map_or(String::new(), |t| format!("\n⚠️ {t}"))
                )
            }
            None if !c.lab_error.is_empty() => format!("🧪 三组模拟没有跑：{}", c.lab_error),
            None if c.lab.on => format!("🧪 三组模拟没有跑：{}", eng.lab.why()),
            None => "🧪 三组模拟没有打开（控制台“三组模拟”页可以打开）".into(),
        });
    }
    if !path.exists() {
        return out.join("\n");
    }
    let past = match history(path, 0, now) {
        Ok(v) => v,
        Err(e) => {
            out.push(e);
            return out.join("\n");
        }
    };
    let p = &past["progress"];
    out.push(format!("完整记满 {} / {} 天，一共 {} 场。各组独立，不能加起来", p["full"], p["need"], p["rounds"]));
    for g in past["groups"].as_array().into_iter().flatten() {
        let line = |s: Scene| {
            let x = &g[s.key()]["score"];
            let usd = |k: &str| usd_signed(x[k].as_str().and_then(Usd::parse).unwrap_or_default());
            format!(
                "  {}：毛利 {}，{} 场成交 / {} 场挂过，回撤 {}，去掉最好一天 {}",
                scene_name(s),
                usd("pnl"),
                x["filled"],
                x["placed"],
                x["drawdown"].as_str().and_then(Usd::parse).unwrap_or_default(),
                usd("without_best")
            )
        };
        out.push(format!("{}\n{}\n{}", g["name"].as_str().unwrap_or(""), line(Scene::Strict), line(Scene::Loose)));
    }
    out.join("\n")
}

/// 导出成几个 CSV，给 Python、Excel 用。列名用英文，数字不做取整。
pub fn export(path: &Path, dir: &Path) -> Result<Vec<String>, String> {
    let c = open_read(path)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("建不了目录 {}：{e}", dir.display()))?;
    // 账本所在的目录里可能还有别的账本（测试网、正式网各一份），导出的副本会把它盖掉
    let home = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if dir.canonicalize().ok() == home.canonicalize().ok() {
        return Err(format!("{} 是账本所在的目录：导出换一个单独的目录，比如 {}", dir.display(), home.join("lab-export").display()));
    }
    let whole = dir.join("lab.sqlite3");
    let mut done = vec![];
    let mut write = |name: &str, head: &str, rows: Vec<Vec<String>>| -> Result<(), String> {
        let cell = |t: &String| if t.contains([',', '"', '\n']) { format!("\"{}\"", t.replace('"', "\"\"")) } else { t.clone() };
        // 开头的标记让 Excel 认出是 UTF-8
        let mut text = format!("\u{feff}{head}\n");
        for r in &rows {
            text += &r.iter().map(cell).collect::<Vec<_>>().join(",");
            text.push('\n');
        }
        let file = dir.join(name);
        std::fs::write(&file, text).map_err(|e| format!("{} 写不了：{e}", file.display()))?;
        done.push(format!("{}（{} 行）", file.display(), rows.len()));
        Ok(())
    };
    let table = |sql: &str| -> Result<Vec<Vec<String>>, String> {
        let mut q = c.prepare(sql).map_err(say)?;
        let n = q.column_count();
        let cell = |r: &rusqlite::Row, i: usize| -> rusqlite::Result<String> {
            use rusqlite::types::ValueRef::*;
            Ok(match r.get_ref(i)? {
                Text(t) => String::from_utf8_lossy(t).into_owned(),
                Integer(x) => x.to_string(),
                Real(x) => x.to_string(),
                _ => String::new(),
            })
        };
        let rows = q.query_map([], |r| (0..n).map(|i| cell(r, i)).collect());
        rows.and_then(Iterator::collect).map_err(say)
    };
    let results = "run,grp,scene,start,result,up,down,up_cost,down_cost,pnl,placed,late,late_fills,quoted,rebate,note";
    write("results.csv", results, table(&format!("SELECT {results} FROM stakes ORDER BY run, grp, scene, start"))?)?;
    let (mut orders, mut fills) = (vec![], vec![]);
    for row in table("SELECT run, grp, scene, start, orders FROM stakes WHERE placed <> '0' ORDER BY run, grp, scene, start")? {
        let list: Vec<Order> = serde_json::from_str(&row[4]).map_err(|_| "挂单记录读不懂".to_string())?;
        for (i, o) in list.iter().enumerate() {
            let key: Vec<String> = row[..4].iter().cloned().chain([i.to_string()]).collect();
            let text = [
                o.lead.to_string(),
                o.side.key().into(),
                o.price.to_string(),
                Shares(o.shares).to_string(),
                o.sent.to_string(),
                o.live.to_string(),
                Shares(o.ahead).to_string(),
                o.pulled.to_string(),
                o.gone.to_string(),
                o.filled().to_string(),
            ];
            orders.push(key.iter().cloned().chain(text).collect());
            fills.extend(o.fills.iter().map(|f| {
                key.iter()
                    .cloned()
                    .chain([f.at.to_string(), f.seen.to_string(), Shares(f.shares).to_string(), f.quote.to_string()])
                    .collect()
            }));
        }
    }
    write("orders.csv", "run,grp,scene,start,n,lead,side,price,shares,sent,live,ahead,pulled,gone,filled", orders)?;
    write("fills.csv", "run,grp,scene,start,n,at,seen,shares,quote", fills)?;
    let mut signals = vec![];
    for row in table("SELECT run, start, marks FROM rounds ORDER BY run, start")? {
        let marks: Vec<Value> = serde_json::from_str(&row[2]).unwrap_or_default();
        for m in marks.iter().filter(|m| m.get("missed").is_none()) {
            let num = |p: &str| {
                m.pointer(p).map_or(String::new(), |v| {
                    if v.is_null() {
                        String::new()
                    } else {
                        v.as_str().map_or(v.to_string(), str::to_string)
                    }
                })
            };
            let keys = [
                "/point",
                "/at",
                "/signal/d",
                "/signal/fast",
                "/signal/slow",
                "/signal/close",
                "/signal/move300",
                "/signal/second",
                "/q/up/cents",
                "/q/down/cents",
                "/b/act",
                "/b/side",
                "/b/cents",
                "/b/why",
                "/c/act",
                "/c/side",
                "/c/cents",
                "/c/why",
                "/traded/up",
                "/traded/down",
            ];
            signals.push(row[..2].iter().cloned().chain(keys.map(num)).collect());
        }
    }
    write("signals.csv", "run,start,point,at,d_bp,ema15,ema450,close,move300_bp,second,q_up,q_down,b_act,b_side,b_cents,b_why,c_act,c_side,c_cents,c_why,traded_up,traded_down", signals)?;
    write("rounds.csv", "run,start,slug,market,protocol,fee_bps,fee_exp,published,found,result,settled,missed,firsts,guess", table("SELECT run,start,slug,market,protocol,fee_bps,fee_exp,published,found,result,settled,missed,firsts,guess FROM rounds ORDER BY run, start")?)?;
    write("links.csv", "at,kind,ms,why", table("SELECT at,kind,ms,why FROM links ORDER BY at")?)?;
    copy(path, &whole, true)?;
    done.push(format!("{}（完整副本）", whole.display()));
    Ok(done)
}

/// `to` 不能就是账本自己：先删旧副本那一步会把正在用的账本删掉。
fn apart(from: &Path, to: &Path) -> Result<(), String> {
    let whole = |p: &Path| p.canonicalize().ok();
    if whole(to).is_some_and(|t| Some(t) == whole(from)) {
        return Err(format!("{} 就是正在用的模拟账本：换一个目录", to.display()));
    }
    Ok(())
}

/// 把模拟账本拷一份到 `to`。`all`：连原始数据的完整副本，给 Python 复盘；否则只要两地对比用得上的几张表，小得多。
/// 先写临时文件，写好了才换上。
pub fn copy(from: &Path, to: &Path, all: bool) -> Result<(), String> {
    apart(from, to)?;
    let size = std::fs::metadata(from).map_err(|e| format!("模拟账本读不了：{e}"))?.len();
    crate::web::system::room_for(to.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")), size)?;
    let mut name = to.as_os_str().to_owned();
    name.push(".part");
    let part = std::path::PathBuf::from(name);
    let _ = std::fs::remove_file(&part);
    let done = if all {
        open_read(from)?.execute("VACUUM INTO ?1", [part.display().to_string()]).map(drop)
    } else {
        Connection::open(&part).and_then(|c| {
            c.busy_timeout(std::time::Duration::from_secs(5))?;
            c.execute("ATTACH DATABASE ?1 AS src", [from.display().to_string()])?;
            c.execute_batch(
                "PRAGMA main.synchronous=OFF; BEGIN;
                 CREATE TABLE runs AS SELECT id, started, ended, node FROM src.runs;
                 CREATE TABLE delays AS SELECT * FROM src.delays;
                 CREATE TABLE links AS SELECT * FROM src.links;
                 CREATE TABLE arrivals AS SELECT * FROM src.arrivals;
                 CREATE INDEX arrivals_server ON arrivals (server);
                 COMMIT; DETACH src;",
            )
        })
    };
    let put = done.map_err(say).and_then(|_| std::fs::rename(&part, to).map_err(|e| format!("副本改名失败：{e}")));
    if put.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    put
}

/// 东京、新加坡各跑一份：同一条消息谁先收到、差多少。`a`、`b` 是两台机器的模拟账本，或者各自下载的对比文件。
pub fn compare(a: &Path, b: &Path) -> Result<Value, String> {
    let c = open_read(a)?;
    if !b.exists() {
        return Err(format!("没有这个文件：{}", b.display()));
    }
    let odd = |_| "这不是模拟的对比文件".to_string();
    // 另一台的文件是传过来的：里面写了什么都不能让它跑起来
    c.execute_batch("PRAGMA trusted_schema=OFF").map_err(say)?;
    c.execute("ATTACH DATABASE ?1 AS other", [b.display().to_string()]).map_err(odd)?;
    let node = |db: &str, or: &str| -> Result<String, String> {
        let sql = format!("SELECT node FROM {db}.runs ORDER BY id DESC LIMIT 1");
        let name: Option<String> = c.query_row(&sql, [], |r| r.get(0)).optional().map_err(odd)?;
        Ok(name.filter(|n| !n.is_empty()).unwrap_or_else(|| or.to_string()))
    };
    let (first, second) = (node("main", "第一台")?, node("other", "第二台")?);
    let mut pairs = vec![];
    for f in [Feed::Price, Feed::Book] {
        let mut q = c
            .prepare("SELECT x.seen - y.seen FROM main.arrivals x JOIN other.arrivals y ON x.kind=y.kind AND x.id=y.id AND x.server=y.server WHERE x.kind=?1")
            .map_err(odd)?;
        let mut list: Vec<i64> = q.query_map([f.key()], |r| r.get(0)).and_then(Iterator::collect).map_err(odd)?;
        list.sort_unstable();
        let at = |p: f64| match list.len() {
            0 => 0.0,
            n => list[((n as f64 * p).ceil() as usize).clamp(1, n) - 1] as f64 / 1000.0,
        };
        let ahead = list.iter().filter(|x| **x < 0).count() as f64 / list.len().max(1) as f64;
        pairs.push(json!({"name": f.name(), "count": list.len(), "p50": at(0.5), "p95": at(0.95), "p99": at(0.99), "ahead": ahead}));
    }
    let mut sides = vec![];
    for (db, name) in [("main", &first), ("other", &second)] {
        for f in Feed::ALL {
            let mut h = new_hist();
            let mut q = c.prepare(&format!("SELECT hist FROM {db}.delays WHERE kind=?1")).map_err(odd)?;
            for t in q.query_map([f.key()], |r| r.get::<_, String>(0)).map_err(odd)?.flatten() {
                if let Ok(v) = serde_json::from_str(&t) {
                    links::unpack(&v, &mut h);
                }
            }
            let sql = format!("SELECT COUNT(*), COALESCE(SUM(ms),0) FROM {db}.links WHERE kind=?1");
            let (drops, down): (i64, i64) = c.query_row(&sql, [f.key()], |r| Ok((r.get(0)?, r.get(1)?))).map_err(odd)?;
            let mut row = links::summary(&h);
            (row["node"], row["name"], row["drops"], row["down_ms"]) = (json!(name), json!(f.name()), json!(drops), json!(down));
            sides.push(row);
        }
    }
    Ok(json!({"first": first, "second": second, "pairs": pairs, "sides": sides}))
}

/// 同上，写成一段文字。
pub fn compare_text(v: &Value) -> String {
    let (first, second) = (v["first"].as_str().unwrap_or(""), v["second"].as_str().unwrap_or(""));
    let mut out =
        vec![format!("{first} 和 {second}：同一条消息收到的时刻差（{first} 减 {second}，负数 = {first} 先收到）。两台机器的时间要先对准")];
    let num = |x: &Value, k: &str| x[k].as_f64().unwrap_or(0.0);
    for x in v["pairs"].as_array().into_iter().flatten() {
        let name = x["name"].as_str().unwrap_or("");
        out.push(match x["count"].as_u64() {
            Some(0) | None => format!("{name}：没有两边都收到的消息"),
            Some(n) => format!(
                "{name}：{n} 条，P50 {:+.1} 毫秒，P95 {:+.1}，P99 {:+.1}，{first} 先到的占 {:.1}%",
                num(x, "p50"),
                num(x, "p95"),
                num(x, "p99"),
                num(x, "ahead") * 100.0
            ),
        });
    }
    for x in v["sides"].as_array().into_iter().flatten() {
        out.push(format!(
            "{} {}：{} 条，P50 {:.1} 毫秒，P95 {:.1}，P99 {:.1}；断线 {} 次，共 {:.0} 秒",
            x["node"].as_str().unwrap_or(""),
            x["name"].as_str().unwrap_or(""),
            x["count"],
            num(x, "p50"),
            num(x, "p95"),
            num(x, "p99"),
            x["drops"],
            num(x, "down_ms") / 1000.0
        ));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab::db::LabDb;

    #[test]
    fn copies_never_touch_the_book_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.sqlite3");
        let (db, _) = LabDb::open(&path, &json!({"market": "BTC-5M"}), "东京", 1_798_030_800_000, "2026-12-23", 10).unwrap();
        db.arrivals(vec![("price", 1, 2, 3)]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(db.flush()).unwrap();
        let rows = |p: &Path| open_read(p).unwrap().query_row("SELECT COUNT(*) FROM arrivals", [], |r| r.get::<_, i64>(0)).unwrap();
        // 导出到账本自己的目录、换个写法、用链接绕过去：都拒绝，账本还在
        let link = dir.path().join("另一个名字");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        for own in [dir.path().to_path_buf(), dir.path().join("./x/.."), link] {
            std::fs::create_dir_all(dir.path().join("x")).unwrap();
            let why = export(&path, &own).unwrap_err();
            assert!(why.contains("是账本所在的目录"), "{why}");
        }
        assert!([true, false].iter().all(|all| copy(&path, &path, *all).unwrap_err().contains("就是正在用的模拟账本")));
        assert_eq!(rows(&path), 1);
        // 别的目录：能导出、能再导出一次盖上去，不留半份
        let out = dir.path().join("导出");
        for _ in 0..2 {
            assert_eq!(export(&path, &out).unwrap().len(), 7);
        }
        assert_eq!(rows(&out.join("lab.sqlite3")), 1);
        let small = out.join("小的.sqlite3");
        copy(&path, &small, false).unwrap();
        assert_eq!(rows(&small), 1);
        assert!(!std::fs::read_dir(&out).unwrap().any(|f| f.unwrap().file_name().to_string_lossy().ends_with(".part")));
        db.close();
    }
}
