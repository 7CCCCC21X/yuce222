//! 接口里的场次（category）和市场（market）解析，以及结算结果的读法。

use std::borrow::Cow;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::cards::{parse_slug, CardId};
use crate::util::jsonx::{i64_of, scalar, str_of, truthy};
use crate::util::time::parse_rfc3339;

/// 场次走哪套协议：旧协议（/v1 下单）或新的 Predict 协议（/v2 下单）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub enum Protocol {
    #[default]
    Legacy,
    Predict,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Outcome {
    pub name: String,
    pub index_set: i64,
    /// 结果代币编号（十进制 uint256）。
    pub token: Arc<str>,
}

/// 一场的市场：挂单要用的全部字段。
#[derive(Clone, PartialEq, Debug)]
pub struct Listing {
    pub slug: Arc<str>,
    pub card: Option<CardId>,
    pub start: i64,
    pub protocol: Protocol,
    pub market_id: Arc<str>,
    pub condition_id: String,
    pub status: String,
    pub trading: String,
    /// 接口明确说不可见。
    pub hidden: bool,
    pub question: String,
    /// 接口写的挂单方费率原文。
    pub maker_fee: String,
    pub fee_bps: Option<u32>,
    /// 新协议手续费公式里的指数；没写的按 1。
    pub fee_exp: u32,
    pub neg_risk: bool,
    pub yield_bearing: bool,
    /// 价格小数位（新协议）；读不懂为 None。
    pub decimals: Option<i64>,
    pub outcomes: Vec<Outcome>,
    pub created_ms: i64,
    pub published_ms: i64,
    /// 下单要的字段齐全：直接下单，不用再读市场详情。
    pub complete: bool,
}

/// 只取需要的字段，其余跳过：发现新场次的热路径。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCategory<'a> {
    #[serde(borrow, default)]
    slug: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    protocol: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    published_at: Option<Cow<'a, str>>,
    #[serde(default)]
    markets: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct RawAnswer<'a> {
    #[serde(default)]
    success: Option<bool>,
    #[serde(borrow, default)]
    data: Option<RawCategory<'a>>,
}

#[derive(Deserialize)]
struct RawRounds<'a> {
    #[serde(default)]
    success: Option<bool>,
    #[serde(borrow, default)]
    data: Option<Vec<RawCategory<'a>>>,
    #[serde(borrow, default)]
    cursor: Option<Cow<'a, str>>,
}

/// 必须写明的字段：缺一个就再读一次市场详情。
const FULL: [&str; 9] =
    ["id", "conditionId", "status", "tradingStatus", "question", "outcomes", "feeRateBps", "isNegRisk", "isYieldBearing"];

fn category(raw: RawCategory<'_>, asked: &str) -> Option<Listing> {
    let slug = if asked.is_empty() { raw.slug.as_deref().unwrap_or("").to_string() } else { asked.to_string() };
    let node = raw.markets?.into_iter().find(|m| m.get("id").is_some_and(|v| !v.is_null()) && m.get("conditionId").is_some())?;
    let protocol = if raw.protocol.as_deref().is_some_and(|p| p.trim().eq_ignore_ascii_case("PREDICT")) {
        Protocol::Predict
    } else {
        Protocol::Legacy
    };
    let mut l = Listing::from_market(&node, &slug, protocol);
    l.published_ms = raw.published_at.as_deref().and_then(parse_rfc3339).unwrap_or(0);
    Some(l)
}

/// `GET /categories/{slug}` 的应答：Ok(None) = 还没有市场；Err = 应答不是场次记录（读失败，不算“没发布”）。
pub fn parse_category(body: &[u8], slug: &str) -> Result<Option<Listing>, String> {
    let raw: RawAnswer = serde_json::from_slice(body).map_err(|e| format!("Predict 的类别应答读不懂（{e}）"))?;
    let Some(data) = raw.data.filter(|_| raw.success != Some(false)) else {
        return Err("Predict 的类别应答里没有类别记录".into());
    };
    if data.markets.is_none() && data.slug.is_none() {
        return Err("Predict 的类别应答里没有类别记录".into());
    }
    Ok(category(data, slug))
}

/// `GET /series/{slug}/rounds` 的一页：（认得的场次，下一页游标）。
pub fn parse_rounds(body: &[u8]) -> Result<(Vec<Listing>, Option<String>), String> {
    let raw: RawRounds = serde_json::from_slice(body).map_err(|e| format!("Predict 的系列应答读不懂（{e}）"))?;
    let Some(rows) = raw.data.filter(|_| raw.success != Some(false)) else {
        return Err("Predict 的系列应答里没有场次".into());
    };
    let found = rows.into_iter().filter_map(|r| category(r, "")).filter(|l| l.card.is_some()).collect();
    Ok((found, raw.cursor.map(|c| c.into_owned()).filter(|c| !c.is_empty())))
}

impl Listing {
    /// 从市场对象读；`slug` 是它所属场次的链接。
    pub fn from_market(m: &Value, slug: &str, protocol: Protocol) -> Listing {
        let mut rows: Vec<&Value> =
            m.get("outcomes").and_then(Value::as_array).map_or(vec![], |a| a.iter().filter(|o| o.is_object()).collect());
        rows.sort_by_key(|o| i64_of(o, "indexSet").unwrap_or(0));
        let token = |o: &Value| ["onChainId", "positionId", "tokenId", "token_id"].iter().find_map(|k| scalar(o.get(k)?));
        let complete = FULL.iter().all(|k| m.get(k).is_some())
            && rows.len() >= 2
            && rows.iter().all(|o| truthy(o.get("onChainId")) && o.get("indexSet").is_some_and(|v| !v.is_null()));
        let outcomes = rows
            .iter()
            .enumerate()
            .map(|(i, o)| Outcome {
                name: str_of(o, "name").to_string(),
                index_set: i64_of(o, "indexSet").filter(|n| *n != 0).unwrap_or(i as i64 + 1),
                token: token(o).unwrap_or_default().into(),
            })
            .collect();
        let parsed = parse_slug(slug);
        Listing {
            slug: slug.into(),
            card: parsed.map(|p| p.0),
            start: parsed.map_or(0, |p| p.1),
            protocol,
            market_id: m.get("id").and_then(scalar).unwrap_or_default().into(),
            condition_id: m.get("conditionId").and_then(scalar).unwrap_or_default(),
            status: str_of(m, "status").to_string(),
            trading: str_of(m, "tradingStatus").to_string(),
            hidden: m.get("isVisible").and_then(Value::as_bool) == Some(false),
            question: [str_of(m, "question"), str_of(m, "title")].into_iter().find(|s| !s.is_empty()).unwrap_or("").to_string(),
            maker_fee: m.get("makerFeeBps").filter(|v| truthy(Some(v))).and_then(scalar).unwrap_or_else(|| "0".into()),
            fee_bps: i64_of(m, "feeRateBps").filter(|f| (0..=10_000).contains(f)).map(|f| f as u32),
            fee_exp: i64_of(m, "feeExponent").filter(|e| (1..=10).contains(e)).unwrap_or(1) as u32,
            neg_risk: truthy(m.get("isNegRisk")),
            yield_bearing: truthy(m.get("isYieldBearing")),
            decimals: match m.get("decimalPrecision") {
                None | Some(Value::Null) => Some(2),
                Some(_) => i64_of(m, "decimalPrecision"),
            },
            outcomes,
            created_ms: m.get("createdAt").and_then(Value::as_str).and_then(parse_rfc3339).unwrap_or(0),
            published_ms: 0,
            complete,
        }
    }

    /// 涨、跌各是哪个结果；认不准（不是两个结果、缺代币、同一个代币、名字对不上）时返回原因。
    /// 预挂两边都下单，名字含糊时宁可不挂，不按顺序猜。
    pub fn sides(&self) -> Result<[&Outcome; 2], &'static str> {
        let [a, b] = self.outcomes.as_slice() else { return Err("市场不是两个结果") };
        if a.token.is_empty() || b.token.is_empty() {
            return Err("市场缺少结果代币编号");
        }
        if a.token == b.token {
            return Err("涨跌结果指向相同代币");
        }
        match (direction(&a.name), direction(&b.name)) {
            (Some(true), Some(false)) | (Some(true), None) | (None, Some(false)) => Ok([a, b]),
            (Some(false), Some(true)) | (Some(false), None) | (None, Some(true)) => Ok([b, a]),
            _ => Err("开盘前市场的涨跌代币无法确认"),
        }
    }
}

/// 结果名字说的方向：涨 = true。
pub fn direction(name: &str) -> Option<bool> {
    match name.trim().to_lowercase().as_str() {
        "yes" | "up" | "涨" | "上涨" | "higher" | "above" => Some(true),
        "no" | "down" | "跌" | "下跌" | "lower" | "below" => Some(false),
        _ => None,
    }
}

/// 官方结果。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Resolution {
    /// 赢的结果的 indexSet。
    Won(i64),
    /// 各一半。
    Split,
}

/// 市场状态是否已结算。
pub fn settled(status: &str) -> bool {
    let s = status.to_uppercase();
    ["RESOLV", "SETTL", "FINAL"].iter().any(|w| s.contains(w))
}

/// 市场对象写明的结果；还没结果或读不懂时返回 None。
pub fn resolution(m: &Value) -> Option<Resolution> {
    let mut rows: Vec<&Value> =
        m.get("outcomes").and_then(Value::as_array).map_or(vec![], |a| a.iter().filter(|o| o.is_object()).collect());
    rows.sort_by_key(|o| i64_of(o, "indexSet").unwrap_or(0));
    let set_of = |i: usize| i64_of(rows[i], "indexSet").filter(|n| *n != 0).unwrap_or(1 << i);
    let won: Vec<usize> =
        (0..rows.len()).filter(|i| matches!(str_of(rows[*i], "status").trim().to_uppercase().as_str(), "WON" | "WIN" | "WINNER")).collect();
    if won.len() == 1 {
        return Some(Resolution::Won(set_of(won[0])));
    }
    if won.len() == 2 && rows.len() == 2 {
        return Some(Resolution::Split);
    }
    // 每个结果的赔付
    let pays: Vec<i128> = rows
        .iter()
        .filter_map(|o| ["payout", "payoutNumerator", "payoutPerShare"].iter().find_map(|k| scalar(o.get(k)?)))
        .filter_map(|t| crate::util::num::parse_decimal_wei(&t))
        .collect();
    if !rows.is_empty() && pays.len() == rows.len() && pays.iter().sum::<i128>() > 0 {
        let top = pays.iter().copied().max().unwrap_or(0);
        if pays.iter().all(|p| *p == top) {
            return Some(Resolution::Split);
        }
        if pays.iter().filter(|p| **p > 0).count() == 1 {
            return pays.iter().position(|p| *p == top).map(|i| Resolution::Won(set_of(i)));
        }
    }
    if !settled(str_of(m, "status")) {
        return None;
    }
    let res = ["resolution", "resolvedOutcome", "winningOutcome", "winner"].iter().find_map(|k| m.get(k).filter(|v| truthy(Some(v))))?;
    let name = match res {
        Value::Object(_) => [str_of(res, "name"), str_of(res, "outcome")].into_iter().find(|s| !s.is_empty()).unwrap_or(""),
        Value::String(s) => s,
        _ => "",
    };
    let by_set = res.get("indexSet").and_then(scalar).filter(|s| s.bytes().all(|c| c.is_ascii_digit()));
    let index = by_set
        .and_then(|set| rows.iter().position(|o| o.get("indexSet").and_then(scalar).as_deref() == Some(set.as_str())))
        .or_else(|| {
            let want = name.trim().to_lowercase();
            (!want.is_empty()).then(|| rows.iter().position(|o| str_of(o, "name").trim().to_lowercase() == want)).flatten()
        });
    index.map(|i| Resolution::Won(set_of(i)))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    fn market() -> Value {
        json!({"id": 5508191, "conditionId": "0x0004", "status": "REGISTERED", "tradingStatus": "OPEN", "question": "Bitcoin Up or Down",
               "feeRateBps": 200, "makerFeeBps": 0, "isNegRisk": false, "isYieldBearing": true, "createdAt": "2026-12-23T15:00:05.585Z",
               "outcomes": [{"indexSet": 2, "name": "Down", "onChainId": "33"}, {"indexSet": 1, "name": "Up", "onChainId": "32"}]})
    }

    /// 给别的模块的测试用：一场什么都齐全的市场。
    pub fn plain(slug: &str) -> Listing {
        let body = json!({"success": true, "data": {"slug": slug, "protocol": "LEGACY", "markets": [market()]}}).to_string();
        parse_category(body.as_bytes(), slug).unwrap().unwrap()
    }

    #[test]
    fn category_answers() {
        let body = json!({"success": true, "data": {"slug": "btc-updown-5m-1793986800", "protocol": "PREDICT",
                          "publishedAt": "2026-12-23T15:04:30.015Z", "markets": [market()]}})
        .to_string();
        let l = parse_category(body.as_bytes(), "btc-updown-5m-1793986800").unwrap().unwrap();
        assert_eq!((l.card.unwrap().get().key, l.start, l.protocol), ("BTC-5M", 1_793_986_800_000, Protocol::Predict));
        assert_eq!(&*l.market_id, "5508191");
        assert!(l.complete && l.yield_bearing && !l.neg_risk);
        assert_eq!(l.fee_bps, Some(200));
        let [up, down] = l.sides().unwrap();
        assert_eq!((&*up.token, up.index_set, &*down.token), ("32", 1, "33"));
        // 没有市场 = 还没发布；不是类别记录 = 读失败
        assert_eq!(parse_category(br#"{"success":true,"data":{"slug":"x","markets":[]}}"#, "x"), Ok(None));
        assert!(parse_category(br#"{"success":false,"error":"oops"}"#, "x").is_err());
        assert!(parse_category(b"null", "x").is_err());
        assert!(parse_category(b"[]", "x").is_err());
        assert!(parse_category(b"<html>", "x").is_err());
    }

    #[test]
    fn rounds_keep_known_slugs_only() {
        let body = json!({"success": true, "cursor": "abc", "data": [
            {"slug": "btc-updown-5m-1793986800", "protocol": "LEGACY", "markets": [market()]},
            {"slug": "btc-updown-1h-1798041600", "protocol": "PREDICT", "markets": [market()]}]})
        .to_string();
        let (rows, cursor) = parse_rounds(body.as_bytes()).unwrap();
        assert_eq!((rows.len(), cursor.as_deref()), (1, Some("abc")));
    }

    #[test]
    fn unsure_sides_are_refused() {
        let mut m = market();
        m["outcomes"][0]["name"] = json!("甲");
        m["outcomes"][1]["name"] = json!("乙");
        assert!(Listing::from_market(&m, "x", Protocol::Legacy).sides().is_err());
        let mut m = market();
        m["outcomes"][0]["onChainId"] = json!("32");
        assert!(Listing::from_market(&m, "x", Protocol::Legacy).sides().is_err());
        let mut m = market();
        m["outcomes"][0]["name"] = json!("乙");
        assert!(Listing::from_market(&m, "x", Protocol::Legacy).sides().is_ok(), "一边认得出就够");
    }

    #[test]
    fn results() {
        let mut m = market();
        assert_eq!(resolution(&m), None);
        m["outcomes"][1]["status"] = json!("WON");
        assert_eq!(resolution(&m), Some(Resolution::Won(1)));
        m["outcomes"][0]["status"] = json!("WON");
        assert_eq!(resolution(&m), Some(Resolution::Split));
        let mut m = market();
        m["status"] = json!("RESOLVED");
        assert_eq!(resolution(&m), None);
        m["resolution"] = json!({"name": "Down", "indexSet": 2});
        assert_eq!(resolution(&m), Some(Resolution::Won(2)));
        m["resolution"] = json!("up");
        assert_eq!(resolution(&m), Some(Resolution::Won(1)));
        let mut m = market();
        m["outcomes"][0]["payout"] = json!("0.5");
        m["outcomes"][1]["payout"] = json!(0.5);
        assert_eq!(resolution(&m), Some(Resolution::Split));
        assert!(settled("Resolved") && !settled("REGISTERED"));
    }
}
