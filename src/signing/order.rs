//! 订单：金额、盐、EIP-712 哈希、签名和请求正文。旧协议（V1）和新协议（V2）各一种格式。

use std::sync::LazyLock;

use alloy_primitives::{keccak256, B256, U256};
use sha2::{Digest, Sha256};

use super::contracts::Venue;
use super::wallet::{typed_digest, word_address, word_u128, SignError, Wallet};
use crate::util::jsonx::push_str;
use crate::util::num::{Cents, Shares, CENT_WEI, WEI};

/// 盐小于它（和官方 SDK 一致）。
pub const MAX_SALT: u64 = 2_147_483_648;
/// 签进订单的费率上限（10%）：市场报得再高也不签。
const MAX_FEE_BPS: u32 = 1_000;

const LEGACY_TYPE: &str = "Order(uint256 salt,address maker,address signer,address taker,uint256 tokenId,uint256 makerAmount,uint256 takerAmount,uint256 expiration,uint256 nonce,uint256 feeRateBps,uint8 side,uint8 signatureType)";
const PREDICT_TYPE: &str =
    "Order(uint256 salt,address maker,uint256 positionId,uint256 makerAmount,uint256 takerAmount,uint8 side,uint256 expiration,bytes32 builder)";
static LEGACY_HASH: LazyLock<B256> = LazyLock::new(|| keccak256(LEGACY_TYPE));
static PREDICT_HASH: LazyLock<B256> = LazyLock::new(|| keccak256(PREDICT_TYPE));

const ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// 一张买单的金额（wei）：付多少 USDT、得多少份。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Amounts {
    pub price: u128,
    pub maker: u128,
    pub taker: u128,
}

/// 限价买单的金额。旧协议把份数留 5 位有效数字，新协议把份数取整到 0.01 份；价格都是整分，乘积都能整除。
pub fn amounts(v2: bool, price: Cents, shares: Shares) -> Result<Amounts, String> {
    let price = price.wei() as u128;
    if price == 0 {
        return Err("价格必须大于 0".into());
    }
    if price >= WEI as u128 {
        return Err("价格不低于 $1：买入必亏，不下单".into());
    }
    let hundredth = CENT_WEI as u128;
    let taker = if v2 { shares.0 / hundredth * hundredth } else { retain_significant(shares.0, 5) };
    if taker < hundredth {
        return Err("数量不足 0.01 份".into());
    }
    let product = price.checked_mul(taker).ok_or("数量太大")?;
    if v2 && product % WEI as u128 != 0 {
        return Err("买单的金额不是整数（价格 × 份数除不尽）".into());
    }
    Ok(Amounts { price, maker: product / WEI as u128, taker })
}

/// 保留 `digits` 位有效数字，其余清零。
fn retain_significant(n: u128, digits: u32) -> u128 {
    if n == 0 {
        return 0;
    }
    let len = n.ilog10() + 1;
    if len <= digits {
        return n;
    }
    let scale = 10u128.pow(len - digits);
    n / scale * scale
}

/// 一张待签的单。
#[derive(Clone, Copy, Debug)]
pub struct OrderDraft<'a> {
    pub venue: Venue,
    /// 结果代币编号（十进制）。
    pub token: &'a str,
    pub amounts: Amounts,
    /// 到期（秒）。
    pub expires: i64,
    pub salt: u64,
    /// 旧协议签进单里的费率。
    pub fee_bps: u32,
}

/// 确定性的盐：同一场、同一边、同一档、同一次尝试永远得到同一张单，重复发送也只会被判重。
/// 算法和原项目完全一致，所以两个程序对同一参数算出同一个订单哈希。
pub fn salt(
    chain_id: u64,
    maker_lower: &str,
    market_id: &str,
    token: &str,
    expires: i64,
    price: Cents,
    shares: &str,
    level: u32,
    attempt: u32,
) -> u64 {
    use std::fmt::Write;
    let mut text = String::with_capacity(220);
    let _ = write!(text, "preopen-v2|{chain_id}|{maker_lower}|{market_id}|{token}|{expires}|{}|{shares}", price.text());
    if level != 0 {
        let _ = write!(text, "|L{level}");
    }
    if attempt != 0 {
        let _ = write!(text, "|{attempt}");
    }
    let digest = Sha256::digest(text.as_bytes());
    u64::from_be_bytes(digest[..8].try_into().expect("32 字节")) % MAX_SALT
}

/// 签好的单。
#[derive(Clone, Debug)]
pub struct SignedOrder {
    /// `0x` 开头的小写订单哈希。
    pub hash: String,
    /// 完整请求正文（带签名），只在内存里、发送后丢弃。
    pub request: Vec<u8>,
    /// 存进账本的正文（不带签名）。
    pub record: String,
}

/// 算好哈希、还没签名的单。
#[derive(Clone, Debug)]
pub struct Hashed {
    digest: B256,
    pub hash: String,
    /// 存进账本的正文（不带签名）。
    pub record: String,
}

impl OrderDraft<'_> {
    fn check(&self) -> Result<U256, SignError> {
        let refuse = |s: &str| SignError::Refused(s.into());
        let token = self.token.trim();
        if token.is_empty() || !token.bytes().all(|c| c.is_ascii_digit()) {
            return Err(refuse("订单缺少结果代币编号"));
        }
        let token = U256::from_str_radix(token, 10).map_err(|_| refuse("结果代币编号超出范围"))?;
        if token.is_zero() || self.amounts.maker == 0 || self.amounts.taker == 0 {
            return Err(refuse("订单金额必须大于 0"));
        }
        if self.expires <= 0 {
            return Err(refuse("订单到期时间无效"));
        }
        if self.venue != Venue::Predict && self.fee_bps > MAX_FEE_BPS {
            return Err(SignError::Refused(format!("市场的手续费率 {} 个基点超过上限 {MAX_FEE_BPS}（10%），不下单", self.fee_bps)));
        }
        Ok(token)
    }

    /// 订单哈希。
    pub fn digest(&self, wallet: &Wallet) -> Result<B256, SignError> {
        let token = self.check()?.to_be_bytes::<32>();
        let maker = word_address(wallet.maker);
        let (a, zero) = (&self.amounts, [0u8; 32]);
        let structure = if self.venue == Venue::Predict {
            let words: [[u8; 32]; 9] = [
                PREDICT_HASH.0,
                word_u128(self.salt as u128),
                maker,
                token,
                word_u128(a.maker),
                word_u128(a.taker),
                zero, // side：买
                word_u128(self.expires as u128),
                zero, // builder：没有
            ];
            keccak256(words.as_flattened())
        } else {
            let words: [[u8; 32]; 13] = [
                LEGACY_HASH.0,
                word_u128(self.salt as u128),
                maker,
                maker, // signer 和 maker 相同
                zero,  // taker：任何人
                token,
                word_u128(a.maker),
                word_u128(a.taker),
                word_u128(self.expires as u128),
                zero, // nonce
                word_u128(self.fee_bps as u128),
                zero, // side：买
                zero, // signatureType：EOA
            ];
            keccak256(words.as_flattened())
        };
        Ok(typed_digest(wallet.domain_of(self.venue), &structure))
    }

    pub fn sign(&self, wallet: &Wallet) -> Result<SignedOrder, SignError> {
        let h = self.hashed(wallet)?;
        Ok(SignedOrder { request: self.request(wallet, &h)?, hash: h.hash, record: h.record })
    }

    /// 只算哈希和要存的正文：很快，签名可以和落盘同时进行。
    pub fn hashed(&self, wallet: &Wallet) -> Result<Hashed, SignError> {
        let digest = self.digest(wallet)?;
        let hash = format!("0x{}", hex::encode(digest));
        let record = String::from_utf8(self.body(wallet, &hash, None)).expect("JSON 是 UTF-8");
        Ok(Hashed { digest, hash, record })
    }

    /// 签名并拼出完整请求正文。
    pub fn request(&self, wallet: &Wallet, h: &Hashed) -> Result<Vec<u8>, SignError> {
        Ok(self.body(wallet, &h.hash, Some(&wallet.sign_text(&h.digest)?)))
    }

    /// 请求正文：限价、只做挂单方、自成交时撤掉吃单方。
    fn body(&self, wallet: &Wallet, hash: &str, signature: Option<&str>) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(1100);
        let mut text = |s: &str| out.extend_from_slice(s.as_bytes());
        let (a, maker) = (&self.amounts, wallet.maker_text());
        if self.venue == Venue::Predict {
            text(&format!(
                r#"{{"order":{{"salt":"{}","maker":"{maker}","positionId":"{}","makerAmount":"{}","takerAmount":"{}","side":0,"expiration":{},"builder":null,"#,
                self.salt, self.token, a.maker, a.taker, self.expires
            ));
        } else {
            text(&format!(
                r#"{{"data":{{"order":{{"salt":"{}","maker":"{maker}","signer":"{maker}","taker":"{ZERO_ADDRESS}","tokenId":"{}","makerAmount":"{}","takerAmount":"{}","expiration":"{}","nonce":"0","feeRateBps":"{}","side":0,"signatureType":0,"#,
                self.salt, self.token, a.maker, a.taker, self.expires, self.fee_bps
            ));
        }
        if let Some(s) = signature {
            text(r#""signature":"#);
            push_str(&mut out, s);
            out.push(b',');
        }
        let tail = if self.venue == Venue::Predict {
            format!(
                r#""hash":"{hash}"}},"price":"{}","timeInForce":"GTD","isPostOnly":true,"selfTradePrevention":"CANCEL_TAKER"}}"#,
                a.price
            )
        } else {
            format!(
                r#""hash":"{hash}"}},"strategy":"LIMIT","pricePerShare":"{}","isPostOnly":true,"selfTradePrevention":"CANCEL_TAKER"}}}}"#,
                a.price
            )
        };
        out.extend_from_slice(tail.as_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AccountIdentity;

    fn draft(venue: Venue) -> OrderDraft<'static> {
        OrderDraft {
            venue,
            token: "1812536888926613252510221829658968599839108385024111301927821890015390072832",
            amounts: amounts(venue == Venue::Predict, Cents(49), Shares::whole(10)).unwrap(),
            expires: 1_798_048_790,
            salt: 12345,
            fee_bps: 200,
        }
    }

    #[test]
    fn money_is_exact() {
        let a = amounts(false, Cents(49), Shares::whole(10)).unwrap();
        assert_eq!((a.price, a.maker, a.taker), (49 * 10u128.pow(16), 49 * 10u128.pow(17), 10 * 10u128.pow(18)));
        for v2 in [false, true] {
            for c in 1..=50u8 {
                for n in [1u64, 3, 7, 99, 101, 333, 499, 500] {
                    let a = amounts(v2, Cents(c), Shares::whole(n)).unwrap();
                    assert_eq!(a.maker, c as u128 * n as u128 * 10u128.pow(16));
                    assert_eq!(a.taker, n as u128 * 10u128.pow(18));
                }
            }
        }
        assert!(amounts(false, Cents(0), Shares::whole(1)).is_err());
        assert!(amounts(false, Cents(100), Shares::whole(1)).is_err());
        assert!(amounts(true, Cents(49), Shares(1)).is_err());
        assert_eq!(retain_significant(123_456_789, 5), 123_450_000);
    }

    #[test]
    fn requests_are_well_formed() {
        let w = Wallet::new(&[1; 32], &AccountIdentity { chain_id: 56, account: None }).unwrap();
        let v1 = draft(Venue::YieldStandard).sign(&w).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&v1.request).unwrap();
        assert_eq!(body["data"]["order"]["hash"], v1.hash.as_str());
        assert_eq!(body["data"]["isPostOnly"], true);
        assert_eq!(body["data"]["order"]["expiration"], "1798048790");
        let saved: serde_json::Value = serde_json::from_str(&v1.record).unwrap();
        assert!(saved["data"]["order"].get("signature").is_none() && !v1.record.contains("signature\""));
        let v2 = draft(Venue::Predict).sign(&w).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&v2.request).unwrap();
        assert_eq!(
            (&body["timeInForce"], &body["order"]["expiration"], &body["order"]["builder"]),
            (&"GTD".into(), &1_798_048_790i64.into(), &serde_json::Value::Null)
        );
        assert_ne!(v1.hash, v2.hash);
    }

    #[test]
    fn refuses_nonsense() {
        let w = Wallet::new(&[1; 32], &AccountIdentity { chain_id: 56, account: None }).unwrap();
        let mut d = draft(Venue::Standard);
        d.fee_bps = 1001;
        assert!(d.sign(&w).is_err());
        let mut d = draft(Venue::Standard);
        d.token = "0x12";
        assert!(d.sign(&w).is_err());
        let mut d = draft(Venue::Standard);
        d.expires = 0;
        assert!(d.sign(&w).is_err());
    }
}
