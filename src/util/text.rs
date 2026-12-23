//! 文本处理：错误信息脱敏、截断、长度限制。

use std::sync::LazyLock;

use regex::Regex;

/// 错误里可能带出的敏感内容：私钥、JWT、接口 Key、URL 里的凭据和查询串。
static SECRETS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        // JWT
        (r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}(?:\.[A-Za-z0-9_-]+)?", "<JWT>"),
        // 0x 开头的 65 字节签名、更长的数据
        (r"0x[0-9a-fA-F]{120,}", "0x<长数据>"),
        // Telegram bot token
        (r"\b\d{6,}:[A-Za-z0-9_-]{20,}", "<TOKEN>"),
        // 常见凭据字段
        (r"(?i)(x-api-key|api[_-]?key|authorization|bearer|private[_-]?key|password|secret)(\W{1,4})[^\s,;&'\x22}]{6,}", "$1$2<已隐藏>"),
        // URL 里的账号密码
        (r"(https?://)[^/\s@]+@", "$1<已隐藏>@"),
        // 查询串
        (r"(https?://[^\s?'\x22]+)\?[^\s'\x22]+", "$1?<已隐藏>"),
    ]
    .into_iter()
    .map(|(p, r)| (Regex::new(p).expect("内置正则"), r))
    .collect()
});

/// 节点服务商常把 Key 放在路径里（如 `/v2/<key>`）：只留主机名。
static LONG_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(https?://[^/\s'\x22]+)/[^\s'\x22]*[A-Za-z0-9_-]{20,}[^\s'\x22]*").expect("内置正则"));

/// 去掉文本里可能的密钥。日志、通知、控制台里的外来文字都先过这里。
pub fn redact(text: &str) -> String {
    let mut out = LONG_PATH.replace_all(text, "$1/<已隐藏>").into_owned();
    for (re, to) in SECRETS.iter() {
        if let std::borrow::Cow::Owned(s) = re.replace_all(&out, *to) {
            out = s;
        }
    }
    out
}

/// 脱敏并截到 280 个字符。
pub fn clean(text: &str) -> String {
    brief(&redact(text), 280)
}

/// 最多 `limit` 个字符，超出以省略号结尾。
pub fn brief(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 以 `、` 连接。
pub fn join<T: AsRef<str>>(items: impl IntoIterator<Item = T>, sep: &str) -> String {
    let mut out = String::new();
    for item in items {
        if !out.is_empty() {
            out.push_str(sep);
        }
        out.push_str(item.as_ref());
    }
    out
}

/// 秒数的中文说法：`45 秒`、`3 分 20 秒`、`2 小时 5 分`。
pub fn span(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 60 {
        format!("{s} 秒")
    } else if s < 3600 {
        if s % 60 == 0 {
            format!("{} 分钟", s / 60)
        } else {
            format!("{} 分 {} 秒", s / 60, s % 60)
        }
    } else {
        let m = s % 3600 / 60;
        if m == 0 {
            format!("{} 小时", s / 3600)
        } else {
            format!("{} 小时 {m} 分", s / 3600)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_hidden() {
        let jwt = "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcDEF123";
        assert!(!redact(jwt).contains("eyJ"));
        let r = redact("请求 https://bnb-mainnet.g.alchemy.com/v2/AbCdEfGhIjKlMnOpQrStUv 失败");
        assert_eq!(r, "请求 https://bnb-mainnet.g.alchemy.com/<已隐藏> 失败");
        assert!(!redact("x-api-key: 0123456789abcdef").contains("0123456789abcdef"));
        assert!(!redact("https://user:pw@host/x").contains("pw"));
        assert!(!redact("bot 123456789:AAabcdefghijklmnopqrstuvwxyz0123456 不可用").contains("AAabc"));
        assert_eq!(redact("普通错误：HTTP 429"), "普通错误：HTTP 429");
    }

    #[test]
    fn brevity() {
        assert_eq!(brief("一二三四五", 3), "一二…");
        assert_eq!(span(59), "59 秒");
        assert_eq!(span(200), "3 分 20 秒");
        assert_eq!(span(7500), "2 小时 5 分");
    }
}
