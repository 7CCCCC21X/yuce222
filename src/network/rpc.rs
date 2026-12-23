//! BNB 链节点：余额、授权额度，以及领取、授权交易。
//!
//! 节点可以配几个，读失败换下一个；一笔交易的全部步骤固定在同一个节点上。
//! 交易先写下哈希再广播；节点明确拒收才算“没发出去”，应答丢了按“可能已发出”处理，绝不重发。

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::SolCall;
use serde_json::{json, Value};

use super::http_client::Http;
use crate::metrics::{Metrics, Stage};
use crate::signing::contracts::Venue;
use crate::signing::tx::{self, tokens, LegacyTx};
use crate::signing::Wallet;
use crate::util::text::{brief, clean, redact};

const RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// 一笔交易最多签这么多 gas、花这么多 BNB。
const GAS_MAX: u64 = 5_000_000;
const FEE_MAX_WEI: u128 = 20_000_000_000_000_000; // 0.02 BNB

/// 节点明确拒收原始交易的说法：没广播、没花钱。
const TX_REFUSED: [&str; 5] = ["insufficient funds", "underpriced", "intrinsic gas too low", "exceeds block gas limit", "txpool is full"];

const REVERTS: [(&str, &str); 8] = [
    ("0xe237d922", "ERC1155MissingApprovalForAll：结果代币没授权给调用的合约"),
    ("0x03dee4c5", "ERC1155InsufficientBalance：链上份额少于要领的数量"),
    ("0xcd7769ff", "NotApprovedForAll：多结果适配器没有结果代币的操作权"),
    ("0x1c1f9e2e", "NotAllowedToTransfer：合约不允许这次转移"),
    ("0xfc220038", "Insolvent：收益金库资不抵债"),
    ("0x855bef1a", "VTokenCallFailed：收益金库（Venus）取款失败"),
    ("0xe2517d3f", "AccessControlUnauthorizedAccount：合约拒绝了这个调用方"),
    ("0x48f5c3ed", "InvalidCaller：Predict 账户不接受这个签名钱包的调用"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainError {
    /// 节点连不上、没应答、应答读不懂。
    Failed(String),
    /// 节点应答了一个错误。
    Refused { text: String, said: String },
    /// 交易确定没有广播。
    NotSent(String),
    /// gas 价高于上限，没有签。
    GasHigh(String),
    /// 已广播，还没上链。
    Pending { hash: String, text: String },
    /// 上链但回滚了。
    Reverted { hash: String, fee: Option<u128> },
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainError::Failed(t)
            | ChainError::NotSent(t)
            | ChainError::GasHigh(t)
            | ChainError::Refused { text: t, .. }
            | ChainError::Pending { text: t, .. } => f.write_str(t),
            ChainError::Reverted { hash, .. } => write!(f, "交易失败（已回滚）：{hash}"),
        }
    }
}
impl std::error::Error for ChainError {}

type Res<T> = Result<T, ChainError>;

/// 一笔已上链的交易。
#[derive(Clone, Debug)]
pub struct Mined {
    pub hash: String,
    pub receipt: Value,
    /// 实际花掉的 gas 费（wei）；回执没写清时为 None。
    pub fee: Option<u128>,
}

pub struct Chain {
    http: Arc<Http>,
    nodes: Vec<String>,
    good: AtomicUsize,
    pub wallet: Arc<Wallet>,
    sending: tokio::sync::Mutex<()>,
    /// 模拟运行：不广播任何交易。
    dry: bool,
    metrics: Arc<Metrics>,
    /// 等回执时多久看一次。
    pub poll: Duration,
}

fn hex_bytes(v: &Value) -> Option<Vec<u8>> {
    hex::decode(v.as_str()?.strip_prefix("0x")?).ok()
}

fn quantity(v: &Value) -> Option<u128> {
    let t = v.as_str()?.strip_prefix("0x")?;
    u128::from_str_radix(t, 16).ok()
}

/// 节点的错误对象，用中文说清楚；带自定义错误时附上名字。
fn error_text(error: &Value) -> String {
    let mut text = match error.get("message").and_then(Value::as_str) {
        Some(m) => redact(m),
        None => redact(&error.to_string()),
    };
    let data = match error.get("data") {
        Some(Value::Object(o)) => o.get("data").and_then(Value::as_str),
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    };
    let mut blob = data.filter(|d| d.starts_with("0x")).unwrap_or("").to_string();
    if !blob.is_empty() {
        text = text.trim_end_matches(&format!(": {blob}")).to_string();
    } else if let Some((head, tail)) = text.clone().split_once(": 0x") {
        if head == "execution reverted" {
            blob = format!("0x{tail}");
            text = head.to_string();
        }
    }
    let selector = blob.get(..10).unwrap_or("").to_lowercase();
    if selector.len() < 10 || selector == "0x08c379a0" || selector == "0x4e487b71" {
        return brief(&text, 120);
    }
    let name = REVERTS.iter().find(|(s, _)| *s == selector).map(|(_, n)| format!(" {n}")).unwrap_or_default();
    format!("{}（合约错误 {selector}{name}）", brief(&text, 120))
}

impl Chain {
    pub fn new(http: Arc<Http>, nodes: Vec<String>, wallet: Arc<Wallet>, dry: bool, metrics: Arc<Metrics>) -> Chain {
        Chain {
            http,
            nodes,
            good: AtomicUsize::new(0),
            wallet,
            sending: tokio::sync::Mutex::new(()),
            dry,
            metrics,
            poll: Duration::from_millis(2500),
        }
    }

    /// 现在用的节点主机名（不带可能含 Key 的路径）。
    pub fn node(&self) -> String {
        let url = &self.nodes[self.good.load(Ordering::Relaxed) % self.nodes.len()];
        url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("").rsplit('@').next().unwrap_or("").to_string()
    }

    async fn rpc_at(&self, node: usize, method: &str, params: &Value) -> Res<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let a = self
            .http
            .post_json(&self.nodes[node], body, RPC_TIMEOUT)
            .await
            .map_err(|e| ChainError::Failed(format!("链节点：{}", clean(&e.text))))?;
        self.metrics.record(Stage::ChainRead, a.trip.done - a.trip.wire);
        let parsed: Option<Value> = serde_json::from_slice(&a.body).ok();
        let Some(mut v) = parsed.filter(Value::is_object) else {
            return Err(ChainError::Failed(format!("链节点没有返回有效 JSON（HTTP {}）", a.status)));
        };
        if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
            let said = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            return Err(ChainError::Refused { text: format!("RPC 错误：{}", error_text(e)), said });
        }
        // 没有 result 字段的应答不能当成“结果为空”
        match v.get_mut("result") {
            Some(r) => Ok(r.take()),
            None => Err(ChainError::Failed("链节点的应答里没有 result".into())),
        }
    }

    pub async fn rpc(&self, method: &str, params: Value) -> Res<Value> {
        let start = self.good.load(Ordering::Relaxed);
        let mut last = ChainError::Failed("没有配置链节点".into());
        for i in 0..self.nodes.len() {
            let node = (start + i) % self.nodes.len();
            match self.rpc_at(node, method, &params).await {
                Err(e @ ChainError::Failed(_)) => last = e,
                // 只有合约自己拒绝才是结论；限流、缺数据这些是这个节点的问题，换下一个再问
                Err(ChainError::Refused { text, said }) if !said.to_lowercase().contains("revert") => {
                    last = ChainError::Refused { text, said }
                }
                done => {
                    self.good.store(node, Ordering::Relaxed);
                    return done;
                }
            }
        }
        Err(last)
    }

    async fn read<C: SolCall>(&self, to: Address, call: C) -> Res<U256> {
        let data = format!("0x{}", hex::encode(call.abi_encode()));
        let out = self.rpc("eth_call", json!([{"to": to.to_checksum(None), "data": data}, "latest"])).await?;
        let bytes = hex_bytes(&out).unwrap_or_default();
        // 不足一个字的应答是节点出错，绝不能当成 0
        if bytes.len() < 32 {
            return Err(ChainError::Failed(format!("链上读数的应答不足一个字（{} 字节）", bytes.len())));
        }
        Ok(U256::from_be_slice(&bytes[..32]))
    }

    pub async fn usdt_balance(&self) -> Res<u128> {
        let v = self.read(self.wallet.contracts.usdt, tx::balanceOfCall { owner: self.wallet.maker }).await?;
        Ok(v.saturating_to())
    }

    /// 签名钱包的 BNB（付 gas 用）。
    pub async fn bnb_balance(&self) -> Res<u128> {
        let v = self.rpc("eth_getBalance", json!([self.wallet.signer.to_checksum(None), "latest"])).await?;
        quantity(&v).ok_or_else(|| ChainError::Failed("BNB 余额读不懂".into()))
    }

    /// 给某个交易所的 USDT 授权额度，超过 u128 的按最大值。
    pub async fn allowance(&self, venue: Venue) -> Res<u128> {
        let c = self.wallet.contracts;
        let v = self.read(c.usdt, tx::allowanceCall { owner: self.wallet.maker, spender: c.exchange(venue) }).await?;
        Ok(v.saturating_to())
    }

    pub async fn approved_for_all(&self, token: Address, operator: Address) -> Res<bool> {
        Ok(!self.read(token, tx::isApprovedForAllCall { owner: self.wallet.maker, operator }).await?.is_zero())
    }

    /// 智能账户登记的签名地址。
    pub async fn account_owner(&self, account: Address) -> Res<Address> {
        let v = self.read(self.wallet.contracts.ecdsa_validator, tx::ecdsaValidatorStorageCall { account }).await?;
        Ok(Address::from_slice(&v.to_be_bytes::<32>()[12..]))
    }

    /// 某个结果代币的链上余额。
    pub async fn token_balance(&self, contract: Address, id: U256) -> Res<u128> {
        Ok(self.read(contract, tokens::balanceOfCall { owner: self.wallet.maker, id }).await?.saturating_to())
    }

    /// 发一笔交易并等它上链。`note`：签好之后、广播之前先把哈希记下来，记不下来就不广播。
    pub async fn transact<F, Fut>(&self, to: Address, data: Vec<u8>, max_gas_price: u128, note: F, wait: Duration) -> Res<Mined>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let hash = self.broadcast(to, data, max_gas_price, note).await?;
        self.wait(&hash.0, hash.1, wait).await
    }

    async fn broadcast<F, Fut>(&self, to: Address, data: Vec<u8>, max_gas_price: u128, note: F) -> Res<(String, u128)>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        if self.dry {
            return Err(ChainError::NotSent("模拟运行：不发链上交易".into()));
        }
        // 智能账户：由签名钱包调用它的 execute
        let (to, data) = match self.wallet.account {
            Some(account) => (account, tx::kernel_execute(to, U256::ZERO, &data)),
            None => (to, data),
        };
        let from = self.wallet.signer.to_checksum(None);
        let _one = self.sending.lock().await;
        let node = self.good.load(Ordering::Relaxed);
        let unsent = |e: ChainError| ChainError::NotSent(e.to_string());
        let number = |v: Value| quantity(&v).ok_or_else(|| ChainError::NotSent("RPC 回答的不是数字".into()));
        let nonce = number(self.rpc_at(node, "eth_getTransactionCount", &json!([from, "pending"])).await.map_err(unsent)?)?;
        let price = number(self.rpc_at(node, "eth_gasPrice", &json!([])).await.map_err(unsent)?)?;
        let gwei = |p: u128| p as f64 / 1e9;
        if max_gas_price > 0 && price > max_gas_price {
            return Err(ChainError::GasHigh(format!(
                "节点报的 gas 价格 {} gwei 高于上限 {} gwei，交易没发出",
                gwei(price),
                gwei(max_gas_price)
            )));
        }
        let ask = json!([{"from": from, "to": to.to_checksum(None), "data": format!("0x{}", hex::encode(&data)), "value": "0x0"}]);
        let estimate = number(self.rpc_at(node, "eth_estimateGas", &ask).await.map_err(unsent)?)?;
        let gas = estimate.saturating_mul(125) / 100;
        if gas == 0 || gas > GAS_MAX as u128 || gas.saturating_mul(price) > FEE_MAX_WEI {
            return Err(ChainError::NotSent(format!(
                "节点估的 gas {gas} × 价格 {} gwei 超过上限（{GAS_MAX} gas、0.02 BNB 一笔），交易没发出",
                gwei(price)
            )));
        }
        let tx = LegacyTx { nonce: nonce as u64, gas_price: price, gas: gas as u64, to, value: U256::ZERO, data };
        let (raw, hash) = tx.sign(&self.wallet).map_err(|e| ChainError::NotSent(e.to_string()))?;
        let hash = format!("0x{}", hex::encode(hash));
        note(hash.clone()).await.map_err(|e| ChainError::NotSent(format!("交易记录没写下来，交易没发出（{e}）")))?;
        match self.rpc_at(node, "eth_sendRawTransaction", &json!([format!("0x{}", hex::encode(raw))])).await {
            Ok(_) => Ok((hash, price)),
            Err(ChainError::Refused { text, said }) => {
                let said = said.to_lowercase();
                if said.contains("already known") || said.contains("known transaction") {
                    return Ok((hash, price));
                }
                if said.contains("nonce too low") {
                    // 要么就是这一笔已经上链，要么别的交易用掉了这个 nonce：查一次就知道
                    let known = self.rpc_at(node, "eth_getTransactionByHash", &json!([hash])).await?;
                    return if known.is_null() { Err(ChainError::NotSent(text)) } else { Ok((hash, price)) };
                }
                if TX_REFUSED.iter().any(|w| said.contains(w)) {
                    return Err(ChainError::NotSent(text));
                }
                Err(ChainError::Pending { hash, text: format!("节点没有说明是否收下这笔交易：{text}") })
            }
            Err(e) => Err(ChainError::Pending { hash, text: format!("广播后应答丢了，可能已经发出：{e}") }),
        }
    }

    /// 等回执；读回执失败不等于交易失败，继续等到期限。
    pub async fn wait(&self, hash: &str, price: u128, limit: Duration) -> Res<Mined> {
        let until = Instant::now() + limit;
        let mut trouble = String::new();
        while Instant::now() < until {
            match self.receipt(hash).await {
                Ok(Some(receipt)) => {
                    let fee = receipt
                        .get("gasUsed")
                        .and_then(quantity)
                        .map(|used| used * receipt.get("effectiveGasPrice").and_then(quantity).unwrap_or(price));
                    if receipt.get("status").and_then(quantity) != Some(1) {
                        return Err(ChainError::Reverted { hash: hash.into(), fee });
                    }
                    return Ok(Mined { hash: hash.into(), receipt, fee });
                }
                Ok(None) => trouble.clear(),
                Err(e) => trouble = e.to_string(),
            }
            tokio::time::sleep(self.poll.min(until.saturating_duration_since(Instant::now()))).await;
        }
        let why = if trouble.is_empty() { String::new() } else { format!("（回执读取失败：{}）", brief(&trouble, 80)) };
        Err(ChainError::Pending { hash: hash.into(), text: format!("交易 {hash} 在 {} 秒内未上链{why}", limit.as_secs()) })
    }

    /// 回执；还没上链时返回 None。
    pub async fn receipt(&self, hash: &str) -> Res<Option<Value>> {
        let r = self.rpc("eth_getTransactionReceipt", json!([hash])).await?;
        Ok(Some(r).filter(|r| r.get("blockNumber").is_some_and(|b| !b.is_null())))
    }

    /// 节点认不认识这笔交易（在池里或已上链）。
    pub async fn knows(&self, hash: &str) -> Res<bool> {
        Ok(!self.rpc("eth_getTransactionByHash", json!([hash])).await?.is_null())
    }

    /// 回执里这个账户收到的 USDT（wei）；没有日志时返回 None。
    pub fn usdt_received(&self, receipt: &Value) -> Option<u128> {
        const TRANSFER: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
        let me = format!("0x{:0>64}", hex::encode(self.wallet.maker));
        let usdt = format!("{:#x}", self.wallet.contracts.usdt);
        let mut total = 0u128;
        for log in receipt.get("logs")?.as_array()? {
            let topic = |i: usize| log.pointer(&format!("/topics/{i}")).and_then(Value::as_str).unwrap_or("").to_lowercase();
            if log.get("address").and_then(Value::as_str).is_some_and(|a| a.eq_ignore_ascii_case(&usdt))
                && topic(0) == TRANSFER
                && topic(2) == me
            {
                total += log
                    .get("data")
                    .and_then(hex_bytes)
                    .filter(|b| b.len() == 32)
                    .map_or(0, |b| U256::from_be_slice(&b).saturating_to::<u128>());
            }
        }
        Some(total)
    }

    /// 一套市场要用的授权：（说明, 合约, 被授权方, 是否 USDT 额度）。
    pub fn approval_steps(&self, yield_bearing: bool, predict: bool) -> Vec<(String, Address, Address, bool)> {
        let c = self.wallet.contracts;
        if predict {
            return vec![("USDT 额度 → 新协议交易所".into(), c.usdt, c.predict_exchange, true)];
        }
        let word = if yield_bearing { "收益型" } else { "" };
        let (ex, nex) = (c.exchange(Venue::legacy(false, yield_bearing)), c.exchange(Venue::legacy(true, yield_bearing)));
        let nct = c.outcome_tokens(true, yield_bearing);
        vec![
            (format!("{word}结果代币 → 交易所"), c.outcome_tokens(false, yield_bearing), ex, false),
            (format!("{word}结果代币 → 多结果交易所"), nct, nex, false),
            (format!("{word}结果代币 → 多结果适配器"), nct, c.adapter(yield_bearing), false),
            (format!("{word}USDT 额度 → 交易所"), c.usdt, ex, true),
            (format!("{word}USDT 额度 → 多结果交易所"), c.usdt, nex, true),
        ]
    }

    /// 某一步授权是否已经有了。
    pub async fn has_approval(&self, contract: Address, spender: Address, money: bool) -> Res<bool> {
        if money {
            let v = self.read(contract, tx::allowanceCall { owner: self.wallet.maker, spender }).await?;
            return Ok(v >= U256::from(10u128.pow(24))); // 一百万 USDT 以上视为不限
        }
        self.approved_for_all(contract, spender).await
    }

    /// 发一笔授权。只由命令行在人工确认后调用，程序运行中绝不自动执行。
    pub async fn approve(&self, contract: Address, spender: Address, money: bool, max_gas_price: u128) -> Res<Mined> {
        let data = if money {
            tx::encode(&tx::approveCall { spender, amount: U256::MAX })
        } else {
            tx::encode(&tx::setApprovalForAllCall { operator: spender, approved: true })
        };
        self.transact(contract, data, max_gas_price, |_| async { Ok(()) }, Duration::from_secs(120)).await
    }
}

/// 条件编号 → 32 字节。
pub fn condition_bytes(text: &str) -> Option<B256> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(text.trim().strip_prefix("0x")?, &mut out).ok()?;
    Some(B256::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_errors_in_words() {
        let e = json!({"message": "execution reverted", "data": "0xcd7769ff00"});
        assert!(error_text(&e).contains("NotApprovedForAll"));
        let e = json!({"message": "execution reverted: 0x03dee4c5aabb"});
        assert!(error_text(&e).contains("ERC1155InsufficientBalance"));
        let e = json!({"message": "execution reverted: result for condition not received yet", "data": "0x08c379a0"});
        assert!(error_text(&e).ends_with("result for condition not received yet"));
        assert!(error_text(&json!({"message": "nonce too low"})) == "nonce too low");
    }

    #[test]
    fn quantities() {
        assert_eq!(quantity(&json!("0x10")), Some(16));
        assert_eq!(quantity(&json!(null)), None);
        assert_eq!(quantity(&json!("16")), None);
        assert!(condition_bytes(&format!("0x{}", "ab".repeat(32))).is_some());
        assert!(condition_bytes("0xab").is_none());
    }
}
