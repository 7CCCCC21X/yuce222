//! 自动领取：官方结算、赢了的持仓，在链上换回 USDT。
//!
//! - 默认只领本程序成交过的市场，不碰账户上别的策略的持仓；
//! - 每个结果只领一次：交易哈希先落盘再广播，应答丢了按哈希查回执，绝不重发；
//! - 一轮里只要有一笔还没确认，就不再发下一笔；
//! - gas 价高于上限、BNB 不够时先不领，只提醒。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Bytes, B256, U256};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::LiveMode;
use crate::engine::Engine;
use crate::market::listing::{resolution, settled, Listing, Protocol, Resolution};
use crate::network::api::ErrKind;
use crate::network::pacer::Class;
use crate::network::rpc::{condition_bytes, ChainError, Mined};
use crate::signing::tx::{self, tokens, RedeemAuth};
use crate::util::jsonx::{i64_of, scalar, str_of};
use crate::util::num::{Shares, Usd};
use crate::util::time::DAY_MS;

const EVERY_MS: i64 = 600_000;
const SOON_MS: i64 = 20_000;
/// 一轮最多读几个市场。
const READS: usize = 40;
const FAILED_MS: i64 = 3_600_000;
const UNSENT_FIRST_MS: i64 = 60_000;
const UNSENT_MS: i64 = 300_000;
/// 一小时没上链、节点两次都说不认识，才算这笔没有了。
const LOST_MS: i64 = 3_600_000;
const LOST_AGAIN_MS: i64 = 300_000;
/// 付 gas 至少要有的 BNB：0.0005。
const MIN_BNB: Usd = Usd(500_000_000_000_000);
const WAIT: Duration = Duration::from_secs(120);

pub const MARK: &str = "redeemed:";
/// 领过、输掉的标记，持仓里不再列出之后还留这么久。
const MARK_KEEP_MS: i64 = 30 * DAY_MS;
pub const SENT: &str = "redeem_sent:";
pub const GAS: &str = "redeem_gas";

#[derive(Default)]
struct Inner {
    /// 领过的、输掉的：键 `市场:结果编号`。
    marks: BTreeMap<String, Value>,
    /// 发出还没确认的。
    sent: BTreeMap<String, Value>,
    /// 失败后等到什么时候再试，和原因。
    failed: HashMap<String, (i64, String)>,
    /// 金额太小、暂不领的：每份能领多少（分）。
    small: HashMap<String, i64>,
    /// 上次读这个市场是第几轮。
    read: HashMap<String, u64>,
    /// 刚赢的市场：先看它。
    first: HashSet<String>,
    round: u64,
    due: i64,
    fees: Vec<(i64, u128, bool)>,
    last: Summary,
}

#[derive(Default)]
pub struct Redeem {
    inner: Mutex<Inner>,
    one: tokio::sync::Mutex<()>,
}

/// 最近一轮的情况。
#[derive(Clone, Debug, Default, Serialize)]
pub struct Summary {
    pub at: i64,
    pub positions: usize,
    pub counts: BTreeMap<String, usize>,
    pub claimable_usd: f64,
    pub note: String,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug)]
struct Position {
    market_id: String,
    title: String,
    outcome: String,
    index_set: i64,
    amount: u128,
    token: String,
}

impl Position {
    fn key(&self) -> String {
        format!("{}:{}", self.market_id, self.index_set)
    }

    fn read(row: &Value) -> Option<Position> {
        let null = Value::Null;
        let market = row.get("market").filter(|m| m.is_object()).unwrap_or(&null);
        let outcome = row.get("outcome").filter(|m| m.is_object()).unwrap_or(&null);
        let market_id = market.get("id").or_else(|| row.get("marketId")).and_then(scalar)?;
        let amount: u128 = row.get("amount").and_then(scalar)?.parse().ok()?;
        (amount > 0).then(|| Position {
            title: [str_of(market, "title"), str_of(market, "question")].into_iter().find(|s| !s.is_empty()).unwrap_or(&market_id).into(),
            outcome: str_of(outcome, "name").into(),
            index_set: i64_of(outcome, "indexSet").unwrap_or(0),
            amount,
            token: ["positionId", "onChainId", "tokenId"].iter().find_map(|k| scalar(outcome.get(*k)?)).unwrap_or_default(),
            market_id,
        })
    }
}

impl Redeem {
    /// 从保存的设置里读回领取记录。
    pub fn load(&self, settings: &BTreeMap<String, Value>) {
        let mut d = self.inner.lock();
        for (k, v) in settings {
            if let Some(key) = k.strip_prefix(MARK) {
                d.marks.insert(key.into(), v.clone());
            } else if let Some(key) = k.strip_prefix(SENT) {
                d.sent.insert(key.into(), v.clone());
            }
        }
        d.fees = settings
            .get(GAS)
            .and_then(|v| v.get("fees"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|f| Some((f.get(0)?.as_i64()?, scalar(f.get(1)?)?.parse().ok()?, f.get(2)?.as_i64() == Some(1))))
                    .collect()
            })
            .unwrap_or_default();
    }

    /// 刚赢了一场：20 秒后领，先看这个市场。
    pub fn soon(&self, market_id: &str, now: i64) {
        let mut d = self.inner.lock();
        d.first.insert(market_id.to_string());
        d.due = if d.due > now { d.due.min(now + SOON_MS) } else { now + SOON_MS };
    }

    pub fn summary(&self) -> Summary {
        self.inner.lock().last.clone()
    }

    /// 近 24 小时：（笔数, gas 合计 wei, 回滚的笔数）。
    pub fn gas_day(&self, now: i64) -> (usize, u128, usize) {
        let d = self.inner.lock();
        let day: Vec<_> = d.fees.iter().filter(|f| now - f.0 < DAY_MS).collect();
        (day.len(), day.iter().map(|f| f.1).sum(), day.iter().filter(|f| f.2).count())
    }

    /// 清掉一个市场“输掉的”标记和放弃的交易，下一轮重新判断。
    pub fn forget(&self, eng: &Engine, market_id: &str) -> usize {
        let mut d = self.inner.lock();
        let lost: Vec<String> = d
            .marks
            .iter()
            .filter(|(k, v)| k.split(':').next() == Some(market_id) && v.get("lost").is_some())
            .map(|x| x.0.clone())
            .collect();
        for k in &lost {
            d.marks.remove(k);
            eng.store.set(&format!("{MARK}{k}"), None);
        }
        lost.len()
    }

    fn mark(&self, eng: &Engine, key: &str, mark: Value) {
        eng.store.set(&format!("{MARK}{key}"), Some(&mark));
        self.inner.lock().marks.insert(key.into(), mark);
    }

    fn unsend(&self, eng: &Engine, key: &str) {
        eng.store.set(&format!("{SENT}{key}"), None);
        self.inner.lock().sent.remove(key);
    }

    fn fee(&self, eng: &Engine, fee: Option<u128>, reverted: bool) {
        let Some(fee) = fee else { return };
        let mut d = self.inner.lock();
        let now = eng.now();
        d.fees.push((now, fee, reverted));
        d.fees.retain(|f| now - f.0 < DAY_MS);
        let rows: Vec<Value> = d.fees.iter().map(|(at, fee, r)| json!([at, fee.to_string(), *r as i64])).collect();
        eng.store.set(GAS, Some(&json!({"fees": rows})));
    }
}

pub async fn run(eng: Arc<Engine>) {
    eng.redeem.inner.lock().due = eng.now() + 60_000;
    while !eng.stopping() {
        let now = eng.now();
        let due = eng.redeem.inner.lock().due;
        if now >= due && may_claim(&eng) {
            eng.redeem.inner.lock().due = now + EVERY_MS;
            if let Err(e) = round(&eng, false).await {
                eng.note_error(format!("自动领取：{e}"));
            }
            continue;
        }
        eng.ring_or(&eng.bells.redeem, (due - now).clamp(1_000, 30_000)).await;
    }
}

/// 能不能自动发链上交易：真实交易整个关着、硬开关关着、紧急停止时都不发。（暂停挂单时照常领，那是已经赢的钱。）
fn may_claim(eng: &Engine) -> bool {
    let c = &eng.live().config;
    let emergency = eng.lock().gate.paused.as_ref().is_some_and(|p| p.emergency);
    c.auto_redeem && !c.dry_run && c.live_mode != LiveMode::Off && c.live_allowed && !emergency
}

/// 领一轮。`manual`：人工触发，失败等待中的也试一次。
pub async fn round(eng: &Arc<Engine>, manual: bool) -> Result<Summary, String> {
    let _one = eng.redeem.one.lock().await;
    let live = eng.live();
    if live.config.dry_run {
        return Err("模拟运行：不领取".into());
    }
    if !eng.closed.is_empty() {
        return Err("账户没有打开：不领取".into());
    }
    if !live.config.safe.is_empty() {
        return Err("安全模式：不发链上交易".into());
    }
    let mut lines = vec![];
    let hanging = check_sent(eng, &mut lines).await;
    let rows = eng.api.positions().await.map_err(|e| format!("持仓没读到（{e}）"))?;
    let mut list: Vec<Position> = rows.iter().filter_map(Position::read).collect();
    if !live.config.redeem_all {
        // 只领本程序成交过的市场：内存里的，加上移进历史的
        let mut known: HashSet<String> = eng.pick_filled(|_, _, p| Some(p.market_id.to_string())).into_iter().collect();
        let others: Vec<String> = list.iter().map(|p| p.market_id.clone()).filter(|id| !known.contains(id)).collect();
        if !others.is_empty() {
            known.extend(eng.store.history_markets(others).await.map_err(|e| format!("历史记录没读出来（{e}）"))?);
        }
        list.retain(|p| known.contains(&p.market_id));
    }
    let now = eng.now();
    let round = {
        let mut d = eng.redeem.inner.lock();
        d.round += 1;
        list.sort_by_key(|p| (!d.first.contains(&p.market_id), d.read.get(&p.market_id).copied().unwrap_or(0)));
        d.round
    };
    let mut sum = Summary { at: now, positions: list.len(), ..Default::default() };
    let mut count = |k: &str| *sum.counts.entry(k.to_string()).or_default() += 1;
    let mut markets: HashMap<String, Option<(Value, Listing)>> = HashMap::new();
    let bnb = eng.chain.bnb_balance().await.ok().map(|w| Usd(w as i128));
    let mut stop = match bnb {
        Some(b) if b < MIN_BNB => Some("签名钱包的 BNB 不足 0.0005，付不了领取交易的 gas".to_string()),
        None => Some("签名钱包的 BNB 余额读不到".to_string()),
        _ => None,
    };
    if stop.is_none() && hanging > 0 {
        stop = Some("之前发出的领取交易还没上链，先等它".into());
    }
    let (mut claimable, mut limited) = (Usd::ZERO, false);
    for p in &list {
        let key = p.key();
        let (mark, sent, wait, small) = {
            let d = eng.redeem.inner.lock();
            (d.marks.get(&key).cloned(), d.sent.contains_key(&key), d.failed.get(&key).map(|f| f.0), d.small.get(&key).copied())
        };
        if let Some(m) = mark {
            count(if m.get("lost").is_some() { "输掉的" } else { "已领、Predict 仍列着" });
            continue;
        }
        if sent {
            count("已发出待确认");
            continue;
        }
        if !manual && wait.is_some_and(|t| now < t) {
            count("失败等重试");
            continue;
        }
        if p.index_set == 0 {
            count("缺字段");
            continue;
        }
        let worth = |cents: i64| Usd(p.amount as i128 / 100 * cents as i128);
        if small.is_some_and(|c| worth(c) < live.config.redeem_min) {
            count("小额暂不领");
            continue;
        }
        if !markets.contains_key(&p.market_id) {
            if limited || markets.len() >= READS {
                count("下一轮再看");
                continue;
            }
            let read = eng.api.market_raw(&p.market_id, Class::Low).await;
            limited |= read.as_ref().is_err_and(|e| matches!(e.kind, ErrKind::Limited | ErrKind::Cooling));
            let mut d = eng.redeem.inner.lock();
            d.read.insert(p.market_id.clone(), round);
            d.first.remove(&p.market_id);
            drop(d);
            markets.insert(p.market_id.clone(), read.ok().map(|m| (m.clone(), Listing::from_market(&m, "", Protocol::Legacy))));
        }
        let Some(Some((raw, info))) = markets.get(&p.market_id) else {
            count("没读到市场");
            continue;
        };
        let result = resolution(raw).filter(|_| settled(&info.status));
        let Some(result) = result else {
            count("未结算");
            continue;
        };
        let cents = match result {
            Resolution::Split => 50,
            Resolution::Won(set) if set == p.index_set => 100,
            Resolution::Won(_) => {
                eng.redeem.mark(eng, &key, json!({"at": now, "lost": true, "amount": p.amount.to_string(), "title": p.title}));
                count("输掉的");
                continue;
            }
        };
        let value = worth(cents);
        if value < live.config.redeem_min {
            eng.redeem.inner.lock().small.insert(key, cents);
            count("小额暂不领");
            continue;
        }
        claimable += value;
        if stop.is_some() {
            count("可领取");
            continue;
        }
        match claim(eng, p, info, &key).await {
            Ok(m) => {
                let paid = eng.chain.usdt_received(&m.receipt);
                book(eng, &key, &p.title, &p.outcome, p.amount, &m, paid, &mut lines);
                claimable -= value;
                count("领了");
            }
            Err(e) => {
                let first = !eng.redeem.inner.lock().failed.contains_key(&key);
                let wait = match &e {
                    ChainError::GasHigh(t) => {
                        stop = Some(t.clone());
                        count("可领取");
                        continue;
                    }
                    ChainError::NotSent(t) if t.to_lowercase().contains("insufficient funds") => {
                        stop = Some("签名钱包的 BNB 不够付领取交易的 gas".into());
                        count("可领取");
                        continue;
                    }
                    ChainError::NotSent(_) => {
                        if first {
                            UNSENT_FIRST_MS
                        } else {
                            UNSENT_MS
                        }
                    }
                    ChainError::Reverted { fee, .. } => {
                        eng.redeem.fee(eng, *fee, true);
                        eng.redeem.unsend(eng, &key);
                        FAILED_MS
                    }
                    _ => {
                        // 可能已经发出：这一轮不再发
                        stop = Some("上一笔领取交易还没确认，这一轮不再发".into());
                        FAILED_MS
                    }
                };
                if matches!(e, ChainError::NotSent(_)) {
                    eng.redeem.unsend(eng, &key);
                } else {
                    eng.notes.tell(&format!("redeem:fail:{key}"), format!("⚠️ 领取 {} 没成：{e}", p.title));
                }
                eng.redeem.inner.lock().failed.insert(key, (eng.now() + wait, e.to_string()));
                lines.push(format!("{}：{e}", p.title));
                count("领取失败");
            }
        }
    }
    if let Some(why) = stop.filter(|_| claimable > Usd::ZERO) {
        let text = format!(
            "⛽ {why}：约 {claimable} 已结算的持仓等着领取，条件恢复后自动领。签名钱包地址 {}",
            eng.wallet.signer.to_checksum(None)
        );
        if why.contains("BNB") {
            eng.notes.tell_every("redeem:gas", 6 * 3_600_000, text);
        }
        sum.note = why;
    }
    sum.claimable_usd = claimable.to_f64_lossy();
    sum.lines = lines;
    let mut d = eng.redeem.inner.lock();
    // 不再列出的持仓：忘掉它的等待和轮次；标记保留
    let listed: HashSet<String> = list.iter().map(Position::key).collect();
    d.failed.retain(|k, _| listed.contains(k));
    d.small.retain(|k, _| listed.contains(k));
    let ids: HashSet<&str> = list.iter().map(|p| p.market_id.as_str()).collect();
    d.read.retain(|k, _| ids.contains(k.as_str()));
    // 持仓里早就不列了的，标记也不用再留
    let old: Vec<String> = d
        .marks
        .iter()
        .filter(|(k, v)| !listed.contains(*k) && i64_of(v, "at").unwrap_or(0) < now - MARK_KEEP_MS)
        .map(|x| x.0.clone())
        .collect();
    for k in old {
        d.marks.remove(&k);
        eng.store.set(&format!("{MARK}{k}"), None);
    }
    d.last = sum.clone();
    Ok(sum)
}

/// 签名、落盘、广播、等回执。
async fn claim(eng: &Arc<Engine>, p: &Position, info: &Listing, key: &str) -> Result<Mined, ChainError> {
    let bad = |t: &str| ChainError::NotSent(t.to_string());
    let condition = condition_bytes(&info.condition_id).ok_or_else(|| bad("市场没写 conditionId，领取交易填不出来"))?;
    let c = eng.wallet.contracts;
    let index = U256::from(p.index_set as u64);
    let token = U256::from_str_radix(&p.token, 10).unwrap_or(U256::ZERO);
    // 新协议的持仓编号 = 条件编号后面接一个字节的结果序号
    let predict = !token.is_zero() && (token >> 8) == U256::from_be_bytes(condition.0);
    let held = |contract, listed: u128| async move {
        // 以链上实际持有为准：多领会回滚
        if token.is_zero() {
            return listed;
        }
        eng.chain.token_balance(contract, token).await.ok().filter(|n| *n > 0).unwrap_or(listed)
    };
    let (to, data) = if predict {
        let amount = held(c.predict_position, p.amount).await;
        let auth = eng
            .api
            .redeem_authorization(&[vec![token.to_string()]], &[vec![amount.to_string()]])
            .await
            .map_err(|e| ChainError::NotSent(format!("Predict 的领取授权没拿到（{e}）")))?;
        let n = |k: &str| {
            auth.get(k).and_then(scalar).and_then(|t| U256::from_str_radix(&t, 10).ok()).ok_or_else(|| bad("Predict 的领取授权读不懂"))
        };
        let signature = hex::decode(str_of(&auth, "signature").trim_start_matches("0x")).map_err(|_| bad("Predict 的领取授权读不懂"))?;
        let auth =
            RedeemAuth { validFrom: n("validFrom")?, refBlock: n("refBlock")?, nonce: n("nonce")?, signature: Bytes::from(signature) };
        let call = tx::redeemCall { positionIds: vec![vec![token]], amounts: vec![vec![U256::from(amount)]], auth };
        (c.predict_gateway, tx::encode(&call))
    } else if info.neg_risk {
        let amount = U256::from(held(c.outcome_tokens(true, info.yield_bearing), p.amount).await);
        let amounts = match p.index_set {
            1 => vec![amount, U256::ZERO],
            2 => vec![U256::ZERO, amount],
            _ => return Err(bad("多结果市场的结果编号不是 1 或 2")),
        };
        (c.adapter(info.yield_bearing), tx::encode(&tx::redeemPositionsCall { conditionId: condition, amounts }))
    } else {
        let call = tokens::redeemPositionsCall { collateral: c.usdt, parent: B256::ZERO, conditionId: condition, indexSets: vec![index] };
        (c.outcome_tokens(false, info.yield_bearing), tx::encode(&call))
    };
    let max = (eng.live().config.redeem_max_gwei_milli.max(0) as u128) * 1_000_000;
    let note = |hash: String| {
        let v = json!({"at": eng.now(), "tx": hash, "amount": p.amount.to_string(), "title": p.title, "outcome": p.outcome});
        eng.redeem.inner.lock().sent.insert(key.to_string(), v.clone());
        eng.store.set(&format!("{SENT}{key}"), Some(&v));
        let flushed = eng.store.flush();
        async move { flushed.await.unwrap_or_else(|_| Err("写入线程已停止".into())) }
    };
    eng.chain.transact(to, data, max, note, WAIT).await
}

fn book(eng: &Arc<Engine>, key: &str, title: &str, outcome: &str, amount: u128, m: &Mined, paid: Option<u128>, lines: &mut Vec<String>) {
    eng.redeem.mark(
        eng,
        key,
        json!({"at": eng.now(), "tx": m.hash, "amount": amount.to_string(), "title": title, "paid": paid.map(|p| p.to_string()), "fee_wei": m.fee.map(|f| f.to_string())}),
    );
    eng.redeem.unsend(eng, key);
    eng.redeem.fee(eng, m.fee, false);
    let what = format!("{title} {outcome} {}", Shares(amount));
    let line = match paid {
        Some(0) => format!("⚠️ 领取交易上链了，但没领到 USDT：{what}（{}）。多半之前已经领过", m.hash),
        Some(p) => format!("💵 已领取 {what}，到账 {}：{}", Usd(p as i128), m.hash),
        None => format!("💵 已领取 {what}：{}", m.hash),
    };
    eng.notes.tell(&format!("redeem:done:{key}"), line.clone());
    lines.push(line);
    eng.bells.account.notify_one();
}

/// 先弄清之前发出、还没确认的交易。返回仍然悬着的笔数。
async fn check_sent(eng: &Arc<Engine>, lines: &mut Vec<String>) -> usize {
    let list: Vec<(String, Value)> = eng.redeem.inner.lock().sent.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut hanging = 0;
    for (key, note) in list {
        let hash = str_of(&note, "tx").to_string();
        let (title, now) = (str_of(&note, "title").to_string(), eng.now());
        let age = now - i64_of(&note, "at").unwrap_or(now);
        match eng.chain.wait(&hash, 0, Duration::from_millis(1)).await {
            Ok(m) => {
                let amount = str_of(&note, "amount").parse().unwrap_or(0);
                let paid = eng.chain.usdt_received(&m.receipt);
                book(eng, &key, &title, str_of(&note, "outcome"), amount, &m, paid, lines);
                continue;
            }
            Err(ChainError::Reverted { fee, .. }) => {
                eng.redeem.fee(eng, fee, true);
                eng.redeem.unsend(eng, &key);
                eng.redeem.inner.lock().failed.insert(key, (now + FAILED_MS, format!("交易 {hash} 回滚了")));
                eng.notes.tell(&format!("redeem:fail:{hash}"), format!("⚠️ 领取 {title} 的交易回滚了：{hash}（一小时后再试）"));
                continue;
            }
            Err(_) => {}
        }
        hanging += 1;
        if age < LOST_MS {
            continue;
        }
        if let Ok(false) = eng.chain.knows(&hash).await {
            let first = i64_of(&note, "unknown_at").unwrap_or(0);
            if first > 0 && now - first >= LOST_AGAIN_MS {
                tracing::warn!("领取 {title} 的交易 {hash} 一小时没上链、节点两次都查不到：重新领取");
                eng.redeem.unsend(eng, &key);
                hanging -= 1;
            } else if first == 0 {
                let mut v = note.clone();
                v["unknown_at"] = json!(now);
                eng.store.set(&format!("{SENT}{key}"), Some(&v));
                eng.redeem.inner.lock().sent.insert(key, v);
            }
        } else if age > 2 * LOST_MS {
            eng.notes.tell_every(
                "redeem:out",
                6 * 3_600_000,
                format!(
                    "⚠️ 领取 {title} 的交易 {hash} 发出 {} 小时了还没确认，其余的领取先等它。可以到 bscscan.com 查这笔交易",
                    age / 3_600_000
                ),
            );
        }
    }
    hanging
}
