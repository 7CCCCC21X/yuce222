//! 签名钱包。
//!
//! 用 libsecp256k1 对 32 字节哈希做确定性签名（RFC 6979）；每次签完都从签名恢复地址核对一遍，不符就报错、不发送。
//! 使用 Predict 智能账户时按 Kernel 0.3.1 的格式包装，和官方 SDK 一致。

use std::sync::LazyLock;

use alloy_primitives::{keccak256, Address, B256};
use regex::Regex;
use secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
use secp256k1::{Message, SecretKey, SECP256K1};

use super::contracts::{Contracts, Venue};
use crate::config::{AccountIdentity, Secrets};

const DOMAIN_TYPE: &str = "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
/// 登录消息超过这么多字节不签。
const LOGIN_MAX_BYTES: usize = 4096;

static SIWE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(\S+) wants you to sign in with your Ethereum account").expect("内置正则"));

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SignError {
    #[error("签名自检没通过：恢复出的地址和签名钱包不一致，这张单不发")]
    Mismatch,
    #[error("{0}")]
    Refused(String),
}

pub struct Wallet {
    key: SecretKey,
    pub contracts: &'static Contracts,
    /// 私钥自己的地址。
    pub signer: Address,
    /// Predict 智能账户；None = 用私钥自己的地址下单。
    pub account: Option<Address>,
    /// 订单里的 maker：钱和份额都在它名下。
    pub maker: Address,
    maker_text: String,
    maker_lower: String,
    /// 各交易所的 EIP-712 域哈希，按 [`Venue::ALL`] 的顺序。
    domains: [B256; 5],
    kernel_domain: B256,
    kernel_type: B256,
}

impl Drop for Wallet {
    fn drop(&mut self) {
        self.key.non_secure_erase();
    }
}

/// 日志里只出现地址，绝不出现私钥。
impl std::fmt::Debug for Wallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Wallet {{ 下单地址: {}, 签名地址: {} }}", self.maker_text, self.signer)
    }
}

pub fn word_u128(n: u128) -> [u8; 32] {
    let mut w = [0; 32];
    w[16..].copy_from_slice(&n.to_be_bytes());
    w
}

pub fn word_address(a: Address) -> [u8; 32] {
    let mut w = [0; 32];
    w[12..].copy_from_slice(a.as_slice());
    w
}

fn domain(name: &str, version: &str, chain_id: u64, contract: Address) -> B256 {
    let mut buf = [0u8; 160];
    buf[..32].copy_from_slice(keccak256(DOMAIN_TYPE).as_slice());
    buf[32..64].copy_from_slice(keccak256(name).as_slice());
    buf[64..96].copy_from_slice(keccak256(version).as_slice());
    buf[96..128].copy_from_slice(&word_u128(chain_id as u128));
    buf[128..].copy_from_slice(&word_address(contract));
    keccak256(buf)
}

/// keccak(0x1901 ‖ 域哈希 ‖ 结构哈希)。
pub fn typed_digest(domain: &B256, structure: &B256) -> B256 {
    let mut buf = [0u8; 66];
    buf[..2].copy_from_slice(&[0x19, 0x01]);
    buf[2..34].copy_from_slice(domain.as_slice());
    buf[34..].copy_from_slice(structure.as_slice());
    keccak256(buf)
}

/// EIP-191 个人签名消息的哈希。
pub fn personal_digest(message: &[u8]) -> B256 {
    let mut buf = format!("\x19Ethereum Signed Message:\n{}", message.len()).into_bytes();
    buf.extend_from_slice(message);
    keccak256(buf)
}

impl Wallet {
    pub fn new(key: &[u8; 32], identity: &AccountIdentity) -> Result<Wallet, String> {
        let contracts = Contracts::of(identity.chain_id)
            .ok_or_else(|| format!("不支持的链 {}（56 = BNB 主网，97 = BNB 测试网）", identity.chain_id))?;
        let key = SecretKey::from_byte_array(*key).map_err(|_| "私钥无效".to_string())?;
        let signer = Address::from_raw_public_key(&key.public_key(SECP256K1).serialize_uncompressed()[1..]);
        let account = identity.account.map(Address::from).filter(|a| !a.is_zero());
        let maker = account.unwrap_or(signer);
        let chain = contracts.chain_id;
        let wallet = Wallet {
            domains: Venue::ALL.map(|v| {
                let name = if v == Venue::Predict { "predict.fun Exchange" } else { "predict.fun CTF Exchange" };
                domain(name, "1", chain, contracts.exchange(v))
            }),
            kernel_domain: domain("Kernel", "0.3.1", chain, maker),
            kernel_type: keccak256("Kernel(bytes32 hash)"),
            maker_text: maker.to_checksum(None),
            maker_lower: format!("{maker:#x}"),
            key,
            contracts,
            signer,
            account,
            maker,
        };
        wallet.sign_digest(&keccak256("自检")).map_err(|e| e.to_string())?;
        Ok(wallet)
    }

    pub fn from_config(secrets: &Secrets, identity: &AccountIdentity) -> Result<Option<Wallet>, String> {
        secrets.private_key.as_ref().map(|k| Wallet::new(k, identity)).transpose()
    }

    /// 临时随机钱包：模拟运行、没配私钥时用来走完签名流程，签出来的单永远不会发出去。
    pub fn ephemeral(chain_id: u64) -> Wallet {
        loop {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).expect("系统随机数");
            if let Ok(w) = Wallet::new(&key, &AccountIdentity { chain_id, account: None }) {
                return w;
            }
        }
    }

    pub fn kind(&self) -> &'static str {
        if self.account.is_some() {
            "Predict 账户（智能钱包）"
        } else {
            "普通钱包"
        }
    }

    /// 带校验大小写的下单地址。
    pub fn maker_text(&self) -> &str {
        &self.maker_text
    }

    pub fn maker_lower(&self) -> &str {
        &self.maker_lower
    }

    pub fn domain_of(&self, venue: Venue) -> &B256 {
        &self.domains[Venue::ALL.iter().position(|v| *v == venue).unwrap_or(0)]
    }

    /// 对 32 字节哈希签名：r ‖ s ‖ v（27 / 28），签完立刻恢复地址核对。
    pub fn sign_digest(&self, digest: &B256) -> Result<[u8; 65], SignError> {
        let message = Message::from_digest(digest.0);
        let signature = SECP256K1.sign_ecdsa_recoverable(message, &self.key);
        let (id, compact) = signature.serialize_compact();
        let id = i32::from(id);
        let mut out = [0u8; 65];
        out[..64].copy_from_slice(&compact);
        out[64] = 27 + id as u8;
        if recover(digest, &out) != Some(self.signer) {
            return Err(SignError::Mismatch);
        }
        Ok(out)
    }

    /// 订单、登录消息的最终签名：普通钱包直接签；智能账户先按 Kernel 包装，再加 0x01 和校验合约地址。
    pub fn sign_hash(&self, digest: &B256) -> Result<Vec<u8>, SignError> {
        if self.account.is_none() {
            return Ok(self.sign_digest(digest)?.to_vec());
        }
        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(self.kernel_type.as_slice());
        buf[32..].copy_from_slice(digest.as_slice());
        let wrapped = typed_digest(&self.kernel_domain, &keccak256(buf));
        let signature = self.sign_digest(&personal_digest(wrapped.as_slice()))?;
        let mut out = Vec::with_capacity(86);
        out.push(1);
        out.extend_from_slice(self.contracts.ecdsa_validator.as_slice());
        out.extend_from_slice(&signature);
        Ok(out)
    }

    /// 请求里的签名文本。智能账户那一段校验合约地址带校验大小写，和官方 SDK、原项目发出的写法一样。
    pub fn sign_text(&self, digest: &B256) -> Result<String, SignError> {
        let bytes = self.sign_hash(digest)?;
        if self.account.is_none() {
            return Ok(format!("0x{}", hex::encode(bytes)));
        }
        Ok(format!("0x01{}{}", &self.contracts.ecdsa_validator.to_checksum(None)[2..], hex::encode(&bytes[21..])))
    }

    /// Predict 的登录消息；不像登录消息的内容拒签。
    pub fn sign_login(&self, message: &str) -> Result<String, SignError> {
        if let Some(why) = login_refusal(message, self.account.is_some()) {
            return Err(SignError::Refused(why));
        }
        self.sign_text(&personal_digest(message.as_bytes()))
    }
}

/// 从签名恢复签名者地址。
pub fn recover(digest: &B256, signature: &[u8; 65]) -> Option<Address> {
    let id = RecoveryId::try_from(signature[64].checked_sub(27)? as i32).ok()?;
    let sig = RecoverableSignature::from_compact(&signature[..64], id).ok()?;
    let key = SECP256K1.recover_ecdsa(Message::from_digest(digest.0), &sig).ok()?;
    Some(Address::from_raw_public_key(&key.serialize_uncompressed()[1..]))
}

/// 登录消息为什么不签：太长、要登录的是别的网站、或者其实是一个 32 字节的任意哈希。
fn login_refusal(message: &str, kernel: bool) -> Option<String> {
    if message.len() > LOGIN_MAX_BYTES {
        return Some(format!("Predict 的登录消息有 {} 字节，超过 {LOGIN_MAX_BYTES}：不签", message.len()));
    }
    if let Some(c) = SIWE.captures(message) {
        let full = c[1].to_lowercase();
        let host = full.split_once("://").map_or(full.as_str(), |x| x.1);
        let host = host.split('/').next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("");
        if host != "predict.fun" && !host.ends_with(".predict.fun") {
            return Some(format!("登录消息要求登录别的网站（{}），不是 Predict 的：不签", if host.is_empty() { "?" } else { host }));
        }
    }
    if !kernel && message.len() == 32 && !message.to_lowercase().contains("predict") {
        return Some("登录消息正好 32 字节、又没提 Predict：签了它等于替人签一个任意的哈希，不签".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet(account: bool) -> Wallet {
        let account = account.then_some([0x11; 20]);
        Wallet::new(&[1; 32], &AccountIdentity { chain_id: 56, account }).unwrap()
    }

    #[test]
    fn known_address_and_recovery() {
        let w = wallet(false);
        // 私钥 0x0101…01 的公开地址
        assert_eq!(w.signer.to_checksum(None), "0x1a642f0E3c3aF545E7AcBD38b07251B3990914F1");
        let digest = keccak256("测试");
        let sig = w.sign_digest(&digest).unwrap();
        assert_eq!(recover(&digest, &sig), Some(w.signer));
        assert_eq!(sig, w.sign_digest(&digest).unwrap(), "同一个哈希签名固定不变");
        assert_eq!(w.sign_hash(&digest).unwrap(), sig);
        let k = wallet(true).sign_hash(&digest).unwrap();
        assert_eq!((k.len(), k[0]), (86, 1));
        assert!(!format!("{w:?}").contains("0101010101"));
    }

    #[test]
    fn login_messages() {
        let w = wallet(false);
        assert!(w.sign_login("Sign in to Predict\nTerms: docs.predict.fun").unwrap().starts_with("0x"));
        assert!(w.sign_login("evil.com wants you to sign in with your Ethereum account").is_err());
        assert!(w.sign_login("https://app.predict.fun wants you to sign in with your Ethereum account").is_ok());
        assert!(w.sign_login("https://predict.fun@evil.com wants you to sign in with your Ethereum account").is_err());
        assert!(w.sign_login(&"a".repeat(32)).is_err());
        assert!(w.sign_login(&"a".repeat(5000)).is_err());
        assert!(wallet(true).sign_login(&"a".repeat(32)).is_ok());
    }
}
