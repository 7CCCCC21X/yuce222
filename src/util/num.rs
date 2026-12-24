//! 资金、价格、份数全部用整数定点表示，不经过浮点：
//! - 价格：整数分（1¢ = $0.01），档位只能是整分；
//! - 份数、美元：18 位小数的 wei（和链上、Predict 接口一致）。

use std::fmt;
use std::iter::Sum;
use std::ops::{Add, AddAssign, Neg, Sub, SubAssign};

/// 1 份 / 1 美元 = 10^18 wei。
pub const WEI: i128 = 1_000_000_000_000_000_000;
/// 1 分 = 10^16 wei。
pub const CENT_WEI: i128 = WEI / 100;

/// 美元（可为负），单位 wei。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Usd(pub i128);

impl Usd {
    pub const ZERO: Usd = Usd(0);

    pub const fn whole(n: i64) -> Usd {
        Usd(n as i128 * WEI)
    }
    pub const fn cents(n: i64) -> Usd {
        Usd(n as i128 * CENT_WEI)
    }
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
    pub const fn abs(self) -> Usd {
        Usd(self.0.abs())
    }
    /// 四舍五入到分（.5 远离零）。
    pub const fn rounded_cents(self) -> i128 {
        let half = CENT_WEI / 2;
        if self.0 >= 0 {
            (self.0 + half) / CENT_WEI
        } else {
            (self.0 - half) / CENT_WEI
        }
    }
    /// 仅用于显示和账本里兼容旧版的浮点字段，不参与任何判断。
    pub fn to_f64_lossy(self) -> f64 {
        wei_to_f64_lossy(self.0)
    }
    pub fn parse(text: &str) -> Option<Usd> {
        parse_decimal_wei(text).map(Usd)
    }
}

impl Add for Usd {
    type Output = Usd;
    fn add(self, o: Usd) -> Usd {
        Usd(self.0 + o.0)
    }
}
impl Sub for Usd {
    type Output = Usd;
    fn sub(self, o: Usd) -> Usd {
        Usd(self.0 - o.0)
    }
}
impl Neg for Usd {
    type Output = Usd;
    fn neg(self) -> Usd {
        Usd(-self.0)
    }
}
impl AddAssign for Usd {
    fn add_assign(&mut self, o: Usd) {
        self.0 += o.0;
    }
}
impl SubAssign for Usd {
    fn sub_assign(&mut self, o: Usd) {
        self.0 -= o.0;
    }
}
impl Sum for Usd {
    fn sum<I: Iterator<Item = Usd>>(iter: I) -> Usd {
        iter.fold(Usd::ZERO, Add::add)
    }
}
impl fmt::Debug for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "${}", decimal_text(self.0))
    }
}
/// `1,234.56`（两位小数，带千分位，负号在前）。
impl fmt::Display for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cents = self.rounded_cents();
        let sign = if cents < 0 { "-" } else { "" };
        let c = cents.unsigned_abs();
        write!(f, "{sign}{}.{:02}", group(c / 100), c % 100)
    }
}

/// 整数加千分位。
pub fn group(n: u128) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `$105`、`$105.37`、`$1,000`：小数为 .00 时省略。
pub fn usd_short(x: Usd) -> String {
    let t = x.to_string();
    format!("${}", t.strip_suffix(".00").unwrap_or(&t))
}

/// `+$1.23` / `−$1.23`。
pub fn usd_signed(x: Usd) -> String {
    let t = Usd(x.0.abs()).to_string();
    if x.rounded_cents() < 0 {
        format!("−${t}")
    } else {
        format!("+${t}")
    }
}

/// 份数（非负），单位 wei。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Shares(pub u128);

impl Shares {
    pub const ZERO: Shares = Shares(0);
    pub const fn whole(n: u64) -> Shares {
        Shares(n as u128 * WEI as u128)
    }
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
    pub fn parse(text: &str) -> Option<Shares> {
        parse_decimal_wei(text).and_then(|w| u128::try_from(w).ok()).map(Shares)
    }
    pub const fn min(self, o: Shares) -> Shares {
        if self.0 < o.0 {
            self
        } else {
            o
        }
    }
    pub const fn saturating_sub(self, o: Shares) -> Shares {
        Shares(self.0.saturating_sub(o.0))
    }
    pub fn to_f64_lossy(self) -> f64 {
        wei_to_f64_lossy(self.0 as i128)
    }
}
impl Add for Shares {
    type Output = Shares;
    fn add(self, o: Shares) -> Shares {
        Shares(self.0 + o.0)
    }
}
impl AddAssign for Shares {
    fn add_assign(&mut self, o: Shares) {
        self.0 += o.0;
    }
}
impl Sum for Shares {
    fn sum<I: Iterator<Item = Shares>>(iter: I) -> Shares {
        iter.fold(Shares::ZERO, Add::add)
    }
}
impl fmt::Debug for Shares {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}份", decimal_text(self.0 as i128))
    }
}
/// 去掉末尾 0 的十进制写法（`10`、`3.5`）。
impl fmt::Display for Shares {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&decimal_text(self.0 as i128))
    }
}

/// 价格：整数分，1～99。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cents(pub u8);

impl Cents {
    /// 每份的价钱（wei）。
    pub const fn wei(self) -> i128 {
        self.0 as i128 * CENT_WEI
    }
    /// 价格 × 份数；份数是任意 wei，除不尽时向零取整（误差不足 1 wei）。
    pub const fn cost(self, shares: Shares) -> Usd {
        let whole = shares.0 / 100 * self.0 as u128;
        let rest = shares.0 % 100 * self.0 as u128 / 100;
        Usd((whole + rest) as i128)
    }
    /// 十进制写法，和 Python 的 `str(Decimal(分)/100)` 一致：0.49、0.5、0.05。
    pub fn text(self) -> String {
        let (tens, ones) = (self.0 / 10, self.0 % 10);
        if self.0 >= 100 {
            return decimal_text(self.wei());
        }
        if ones == 0 {
            format!("0.{tens}")
        } else {
            format!("0.{tens}{ones}")
        }
    }
    /// 只接受 1～99 的整分价（`0.49`、`.5`、`0.490`）。
    pub fn parse(text: &str) -> Option<Cents> {
        let wei = parse_decimal_wei(text)?;
        (wei > 0 && wei % CENT_WEI == 0 && wei < WEI).then_some(Cents((wei / CENT_WEI) as u8))
    }
}
impl fmt::Debug for Cents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}¢", self.0)
    }
}
impl fmt::Display for Cents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// wei → 去掉末尾 0 的十进制文本，精确。
pub fn decimal_text(wei: i128) -> String {
    let sign = if wei < 0 { "-" } else { "" };
    let n = wei.unsigned_abs();
    let (whole, frac) = (n / WEI as u128, n % WEI as u128);
    if frac == 0 {
        return format!("{sign}{whole}");
    }
    let digits = format!("{frac:018}");
    format!("{sign}{whole}.{}", digits.trim_end_matches('0'))
}

/// 十进制文本（可带符号、小数、科学计数法）→ wei；多于 18 位小数的部分截断。不是数字或超出范围时返回 None。
pub fn parse_decimal_wei(text: &str) -> Option<i128> {
    let t = text.trim();
    let (neg, body) = match t.as_bytes().first()? {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], body[i + 1..].parse::<i32>().ok()?),
        None => (body, 0),
    };
    if !(-60..=60).contains(&exp) {
        return None;
    }
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty() || !int.bytes().chain(frac.bytes()).all(|c| c.is_ascii_digit()) {
        return None;
    }
    // 小数点右移 18 + exp 位
    let shift = 18 + exp;
    let mut value: i128 = 0;
    let push = |v: i128, d: u8| v.checked_mul(10)?.checked_add((d - b'0') as i128);
    let digits = int.bytes().chain(frac.bytes());
    let keep = int.len() as i64 + shift as i64; // 留下多少位数字
    let mut n: i64 = 0;
    for d in digits {
        if n >= keep {
            break;
        }
        value = push(value, d)?;
        n += 1;
    }
    while n < keep {
        if value == 0 {
            break;
        }
        value = value.checked_mul(10)?;
        n += 1;
    }
    Some(if neg { -value } else { value })
}

/// 整数 wei 文本（接口里的 `"1000000000000000000"`）→ u128；带小数点的按十进制整数值读（`"0.0"` = 0）。
pub fn parse_wei_int(text: &str) -> Option<u128> {
    let t = text.trim();
    if !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit()) {
        return t.parse().ok();
    }
    // 形如 1e19 或 10.0：只接受整数值
    let scaled = parse_decimal_wei(t)?;
    (scaled >= 0 && scaled % WEI == 0).then_some((scaled / WEI) as u128)
}

fn wei_to_f64_lossy(wei: i128) -> f64 {
    decimal_text(wei).parse().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals() {
        assert_eq!(parse_decimal_wei("0.49"), Some(49 * CENT_WEI));
        assert_eq!(parse_decimal_wei("-12.5"), Some(-WEI * 25 / 2));
        assert_eq!(parse_decimal_wei("1e3"), Some(1000 * WEI));
        assert_eq!(parse_decimal_wei("1.5E-2"), Some(WEI * 15 / 1000));
        assert_eq!(parse_decimal_wei(".5"), Some(WEI / 2));
        assert_eq!(parse_decimal_wei("5."), Some(5 * WEI));
        assert_eq!(parse_decimal_wei("0.0000000000000000019"), Some(1));
        assert_eq!(parse_decimal_wei("1e-30"), Some(0));
        for bad in ["", ".", "-", "abc", "1.2.3", "1e", "0x10", "1e99", "nan", "inf", "99999999999999999999999999999"] {
            assert_eq!(parse_decimal_wei(bad), None, "{bad}");
        }
        assert_eq!(parse_wei_int("10000000000000000000"), Some(10 * WEI as u128));
        assert_eq!(parse_wei_int("0.0"), Some(0));
        assert_eq!(parse_wei_int("1.5"), None);
        assert_eq!(parse_wei_int("-1"), None);
    }

    #[test]
    fn money() {
        assert_eq!(Cents(49).cost(Shares::whole(10)), Usd::cents(490));
        assert_eq!(Cents(49).text(), "0.49");
        assert_eq!(Cents(50).text(), "0.5");
        assert_eq!(Cents(5).text(), "0.05");
        assert_eq!(Cents::parse("0.490"), Some(Cents(49)));
        assert_eq!(Cents::parse("0.495"), None);
        assert_eq!(Cents::parse("1"), None);
        assert_eq!(Shares::parse("3.5").unwrap().to_string(), "3.5");
        assert_eq!(usd_short(Usd::whole(1000)), "$1,000");
        assert_eq!(usd_short(Usd::cents(10537)), "$105.37");
        assert_eq!(usd_signed(Usd::cents(-5)), "−$0.05");
        assert_eq!(Usd::cents(-123456).to_string(), "-1,234.56");
        assert_eq!(Usd::parse("0.005").unwrap().rounded_cents(), 1);
        assert_eq!(Usd::parse("1234.5678").unwrap().to_f64_lossy(), 1234.5678);
    }

    #[test]
    fn cost_of_fractional_shares() {
        let s = Shares(1_234_567_890_123_456_789);
        assert_eq!(Cents(37).cost(s).0, 1_234_567_890_123_456_789 * 37 / 100);
    }
}
