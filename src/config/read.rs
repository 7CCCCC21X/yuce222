//! 读单个变量：数字、开关、带范围的数。报错一律点名是哪个变量。

use std::collections::BTreeMap;

use crate::util::num::{parse_decimal_wei, Usd, WEI};
use crate::util::text::brief;

pub type Env = BTreeMap<String, String>;

pub fn get<'a>(env: &'a Env, name: &str, default: &'a str) -> &'a str {
    env.get(name).map_or(default, |s| s.trim())
}

/// 整数；`blank`：留空按 0。
pub fn int(env: &Env, name: &str, default: &str, blank: bool) -> Result<i64, String> {
    let text = get(env, name, default);
    if blank && text.is_empty() {
        return Ok(0);
    }
    text.parse().map_err(|_| format!("{name} 要填整数（不带小数点和单位），现在是“{}”", brief(text, 24)))
}

/// 报错时带上现在填的值。
fn now(text: &str) -> String {
    if text.is_empty() {
        "（现在是空的：不用它就把这一行删掉）".into()
    } else {
        format!("（现在是“{}”）", brief(text, 24))
    }
}

pub fn bounded_int(env: &Env, name: &str, default: i64, low: i64, high: i64) -> Result<i64, String> {
    let default = default.to_string();
    let text = get(env, name, &default);
    let value: i64 = text.parse().map_err(|_| format!("{name} 必须是整数{}", now(text)))?;
    if !(low..=high).contains(&value) {
        return Err(format!("{name} 必须在 {low}～{high} 之间{}", now(text)));
    }
    Ok(value)
}

/// 金额，`low`～`high` 是整数美元。
pub fn bounded_usd(env: &Env, name: &str, default: &str, low: i64, high: i64) -> Result<Usd, String> {
    let text = get(env, name, default);
    let value = parse_decimal_wei(text).ok_or_else(|| format!("{name} 必须是数字{}", now(text)))?;
    if value < low as i128 * WEI || value > high as i128 * WEI {
        return Err(format!("{name} 必须在 {low}～{high} 之间{}", now(text)));
    }
    Ok(Usd(value))
}

/// 小数 → 千分之一为单位的整数（`2.5` → 2500）；多出来的位数截断。
pub fn milli(env: &Env, name: &str, default: &str) -> Result<i64, String> {
    let text = get(env, name, default);
    let wei = parse_decimal_wei(if text.is_empty() { "0" } else { text }).ok_or_else(|| format!("{name} 必须是数字"))?;
    i64::try_from(wei / (WEI / 1000)).map_err(|_| format!("{name} 太大"))
}

pub fn lower(env: &Env, name: &str, default: &str) -> String {
    get(env, name, default).to_lowercase()
}

const ON: [&str; 7] = ["on", "1", "true", "yes", "开", "打开", "是"];
const OFF: [&str; 7] = ["off", "0", "false", "no", "关", "关闭", "否"];

/// 默认关的开关：写明了开才算开。
pub fn is_on(env: &Env, name: &str) -> bool {
    ON.contains(&lower(env, name, "off").as_str())
}

/// 默认开的开关：写明了关才算关。
pub fn not_off(env: &Env, name: &str) -> bool {
    !OFF.contains(&lower(env, name, "on").as_str())
}

/// 开关的值看得懂（没写、留空也算）。
pub fn plain_switch(env: &Env, name: &str) -> bool {
    let v = lower(env, name, "");
    v.is_empty() || ON.contains(&v.as_str()) || OFF.contains(&v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn numbers() {
        let e = env(&[("A", " 12 "), ("B", "45.5"), ("C", ""), ("D", "2.5"), ("E", "0.25")]);
        assert_eq!(int(&e, "A", "0", false), Ok(12));
        assert_eq!(int(&e, "B", "0", false).unwrap_err(), "B 要填整数（不带小数点和单位），现在是“45.5”");
        assert_eq!(int(&e, "C", "0", true), Ok(0));
        assert!(int(&e, "C", "0", false).is_err());
        assert_eq!(milli(&e, "D", "0"), Ok(2500));
        assert_eq!(bounded_usd(&e, "E", "0", 0, 10), Ok(Usd::cents(25)));
        assert!(bounded_usd(&e, "A", "0", 0, 10).is_err());
        assert_eq!(bounded_int(&e, "Z", 7, 1, 9), Ok(7));
    }

    #[test]
    fn switches() {
        let e = env(&[("A", "YES"), ("B", "关"), ("C", "Off")]);
        assert!(is_on(&e, "A") && !is_on(&e, "B") && !is_on(&e, "Z"));
        assert!(!not_off(&e, "B") && !not_off(&e, "C") && not_off(&e, "Z"));
        let e = env(&[("A", "关掉"), ("B", ""), ("C", "是")]);
        assert!(!plain_switch(&e, "A") && plain_switch(&e, "B") && plain_switch(&e, "C") && is_on(&e, "C"));
    }
}
