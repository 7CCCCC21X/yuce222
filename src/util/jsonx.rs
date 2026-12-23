//! JSON 取值助手：接口字段有时是字符串、有时是数字，统一按需要的类型读。

use serde_json::Value;

use super::num::parse_wei_int;

/// 字符串原样，数字转成文本；空、null、其他类型返回 None。
pub fn text(v: &Value, key: &str) -> Option<String> {
    scalar(v.get(key)?)
}

pub fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 字符串字段；不是字符串时返回空。
pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn i64_of(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15).map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn bool_of(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// wei 数量（字符串或整数）。
pub fn wei(v: &Value, key: &str) -> Option<u128> {
    match v.get(key)? {
        Value::String(s) => parse_wei_int(s),
        Value::Number(n) => n.as_u64().map(u128::from).or_else(|| parse_wei_int(&n.to_string())),
        _ => None,
    }
}

/// Python 真值：null、false、0、空串、空表都是假。
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// 往 JSON 文本里写一个字符串（带引号和转义）。
pub fn push_str(out: &mut Vec<u8>, s: &str) {
    if s.bytes().all(|c| c >= 0x20 && c != b'"' && c != b'\\') {
        out.push(b'"');
        out.extend_from_slice(s.as_bytes());
        out.push(b'"');
    } else {
        serde_json::to_writer(&mut *out, s).expect("写入内存不会失败");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_loosely() {
        let v = json!({"a": "12", "b": 12, "c": null, "d": "", "e": "1000000000000000000", "f": 1.0});
        assert_eq!(text(&v, "a").as_deref(), Some("12"));
        assert_eq!(text(&v, "b").as_deref(), Some("12"));
        assert_eq!(text(&v, "c"), None);
        assert_eq!(i64_of(&v, "a"), Some(12));
        assert_eq!(i64_of(&v, "f"), Some(1));
        assert_eq!(wei(&v, "e"), Some(10u128.pow(18)));
        assert!(!truthy(v.get("d")) && !truthy(v.get("c")) && !truthy(None) && truthy(v.get("b")));
        let mut out = vec![];
        push_str(&mut out, "a\"b");
        assert_eq!(out, b"\"a\\\"b\"");
    }
}
