//! 被拒单的分类，以及哪些撤单算“这一场自己的失败”。规则与原项目一致。

use serde_json::Value;

use super::pair::{LegState, Pair};
use crate::util::num::{parse_decimal_wei, CENT_WEI};
use crate::util::text::brief;

/// 一场的一档自己失败满这么多次就不再挂。
pub const MAX_ATTEMPTS: u32 = 5;
/// 被拒后这么久再挂。
pub const REFUSED_RETRY_MS: i64 = 600_000;
/// 而且离开场至少还有这么久。
pub const REFUSED_RETRY_AHEAD_MS: i64 = 1_800_000;

/// 这些原因的撤单不是这一场的问题。
const FREE_REASONS: [&str; 6] = ["设置不同", "预挂模式停止", "到时撤单或真实交易暂停", "距涨停", "距跌停", "临停"];

/// Predict 已经有这张单的说法：不是拒绝。
pub const DUPLICATE_WORDS: [&str; 4] = ["already exist", "already placed", "duplicate", "exists"];

/// 挂上后又被作废的状态。
pub fn deferred_refusal(status: &str, reason: &str, v2: bool) -> bool {
    matches!(status, "REJECTED" | "INVALIDATED" | "FAILED") || v2 && !matches!(reason.to_uppercase().as_str(), "" | "USER" | "ONCHAIN")
}

/// 拒单原因用中文说。
pub fn refusal_kind(text: &str) -> String {
    let low = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let kind = if low.contains("post") && low.contains("only") || has(&["cross", "would match", "would take"]) {
        "post-only 会吃单（挂价碰到了对面已有的卖价）"
    } else if has(&["insufficient", "balance", "collateral", "fund"]) {
        "余额不足"
    } else if has(&["allowance", "approv"]) {
        "授权额度不足"
    } else if low.contains("expir") {
        "到期时间不合规"
    } else if has(&[
        "not open",
        "closed",
        "paused",
        "halt",
        "resolved",
        "not active",
        "inactive",
        "not tradable",
        "trading is",
        "trading not",
        "not trading",
        "trading disabled",
    ]) {
        "市场现在不接受下单"
    } else if has(&["tick", "price"]) {
        "价格不合规"
    } else if has(&["signature", "nonce", "salt"]) {
        "订单签名或字段被拒"
    } else {
        let t = text.trim();
        return if t.is_empty() { "没说原因".into() } else { t.chars().take(60).collect() };
    };
    kind.into()
}

/// Predict 拒过这一对里的单（当场拒，或挂上后作废）。
pub fn refused_pair(p: &Pair) -> bool {
    p.legs().any(|(_, l)| l.state == LegState::Rejected && !l.limited || l.refused)
}

/// 作废时这一场的挂单合计超过了余额，且不是 post-only 会吃单。
pub fn balance_refused(p: &Pair) -> bool {
    p.legs().any(|(_, l)| {
        let Some(c) = l.refused_ctx.as_ref().filter(|_| l.refused) else { return false };
        let n = |k: &str| c.get(k).and_then(crate::util::jsonx::scalar).and_then(|t| parse_decimal_wei(&t)).unwrap_or(0);
        !c.get("crossing").and_then(Value::as_bool).unwrap_or(false) && n("balance") > 0 && n("usd") > n("balance") + CENT_WEI / 100
    })
}

/// 这条撤掉的记录算不算一次失败。
pub fn counts_against(p: &Pair) -> bool {
    if p.free || balance_refused(p) && !p.cap_off {
        return false;
    }
    !FREE_REASONS.iter().any(|w| p.reason.contains(w))
}

/// 被拒的可以再挂了：拒了 10 分钟以上、离开场还有 30 分钟以上。
pub fn refused_retry_due(p: &Pair, now: i64) -> bool {
    let since = if p.refused_ms > 0 { p.refused_ms } else { p.created_ms };
    now - since >= REFUSED_RETRY_MS && p.start_ms - now >= REFUSED_RETRY_AHEAD_MS
}

/// 给人看的拒单原因；没被拒过返回空。
pub fn refusal_words(p: &Pair) -> String {
    for (_, l) in p.legs() {
        if l.refused {
            let why = if l.refused_why.is_empty() { "没说原因" } else { &l.refused_why };
            return if balance_refused(p) {
                format!("挂上后被 Predict 作废（{why}；当时这一场两边挂单合计超过余额，不算次数）")
            } else {
                format!("挂上后被 Predict 作废（{why}，多半是 post-only 会吃单）")
            };
        }
    }
    p.legs().find(|(_, l)| l.state == LegState::Rejected && !l.limited).map_or(String::new(), |(_, l)| brief(&refusal_kind(&l.error), 60))
}

#[cfg(test)]
mod tests {
    use super::super::pair::tests::sample;
    use super::*;
    use serde_json::json;

    #[test]
    fn free_withdrawals_do_not_count() {
        let mut p = sample("btc-updown-5m-1798048800", 1_798_048_800_000);
        p.reason = "单边未确认或已到撤单时间".into();
        assert!(counts_against(&p));
        p.free = true;
        assert!(!counts_against(&p));
        p.free = false;
        p.reason = "设置不同，撤掉后重新报价".into();
        assert!(!counts_against(&p));
        p.reason = "市场状态 PAUSED / OPEN".into();
        assert!(counts_against(&p));
        // 超过余额被作废：不算，除非当时关着“不超过余额”
        let l = p.up.as_mut().unwrap();
        l.refused = true;
        l.refused_ctx = Some(json!({"usd": 120.5, "balance": 100.0}));
        assert!(!counts_against(&p) && balance_refused(&p));
        p.cap_off = true;
        assert!(counts_against(&p));
    }

    #[test]
    fn kinds() {
        assert!(refusal_kind("create_order_post_only_would_cross").starts_with("post-only"));
        assert_eq!(refusal_kind("create_order_insufficient_collateral_balance"), "余额不足");
        assert_eq!(refusal_kind("market is not open"), "市场现在不接受下单");
        assert_eq!(refusal_kind(""), "没说原因");
        assert!(deferred_refusal("CANCELLED", "REJECTED_POST_ONLY", true));
        assert!(!deferred_refusal("CANCELLED", "USER", true) && !deferred_refusal("CANCELLED", "REJECTED_POST_ONLY", false));
        assert!(deferred_refusal("INVALIDATED", "", false));
    }
}
