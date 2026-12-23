//! 日期与时区换算。内部绝对时间一律是 UTC 毫秒；显示用北京时间；各交易所按自己的时区和夏令时推算。
//! 不依赖系统时区库：美东夏令时按固定规则计算，和原项目一致。

use std::fmt;

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 86_400_000;
/// 北京时间的 UTC 偏移（毫秒）。
pub const BEIJING_MS: i64 = 8 * HOUR_MS;

pub const MONTHS: [&str; 12] =
    ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

/// 日历日：自 1970-01-01 起的天数。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Date(pub i32);

impl Date {
    /// 年月日转天数（Howard Hinnant 算法）；不校验日期是否存在，校验用 [`Date::checked`]。
    pub const fn ymd(year: i32, month: u32, day: u32) -> Date {
        let y = if month <= 2 { year - 1 } else { year };
        let era = (if y >= 0 { y } else { y - 399 }) / 400;
        let yoe = y - era * 400;
        let mp = (month as i32 + 9) % 12;
        let doy = (153 * mp + 2) / 5 + day as i32 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        Date(era * 146_097 + doe - 719_468)
    }

    /// 日期不存在（如 2 月 30 日）时返回 None。
    pub fn checked(year: i32, month: u32, day: u32) -> Option<Date> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let date = Date::ymd(year, month, day);
        (date.parts() == (year, month, day)).then_some(date)
    }

    pub const fn parts(self) -> (i32, u32, u32) {
        let z = self.0 + 719_468;
        let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
        (year, month, day)
    }

    pub const fn year(self) -> i32 {
        self.parts().0
    }
    pub const fn month(self) -> u32 {
        self.parts().1
    }
    pub const fn day(self) -> u32 {
        self.parts().2
    }

    /// 星期：周一 = 0，周日 = 6。
    pub const fn weekday(self) -> u32 {
        (self.0 + 3).rem_euclid(7) as u32
    }

    pub const fn add(self, days: i32) -> Date {
        Date(self.0 + days)
    }

    /// 这一天 00:00（UTC）的毫秒数。
    pub const fn utc_ms(self) -> i64 {
        self.0 as i64 * DAY_MS
    }

    /// `YYYY-MM-DD`。
    pub fn parse(text: &str) -> Option<Date> {
        let b = text.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let num = |s: &str| s.bytes().all(|c| c.is_ascii_digit()).then(|| s.parse::<u32>().ok()).flatten();
        Date::checked(num(&text[0..4])? as i32, num(&text[5..7])?, num(&text[8..10])?)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = self.parts();
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

/// 某个固定偏移下的钟面时间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wall {
    pub date: Date,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Wall {
    pub fn at(ms: i64, offset_ms: i64) -> Wall {
        let local = ms + offset_ms;
        let day = local.div_euclid(DAY_MS);
        let s = local.rem_euclid(DAY_MS) / 1000;
        Wall { date: Date(day as i32), hour: (s / 3600) as u32, minute: (s / 60 % 60) as u32, second: (s % 60) as u32 }
    }
    /// 当天的第几分钟。
    pub const fn minutes(&self) -> u32 {
        self.hour * 60 + self.minute
    }
}

pub fn beijing(ms: i64) -> Wall {
    Wall::at(ms, BEIJING_MS)
}

/// 北京时间的日期，`YYYY-MM-DD`：账本、止损都按它分天。
pub fn beijing_day(ms: i64) -> String {
    beijing(ms).date.to_string()
}

/// 北京日 `day` 结束的时刻（次日 00:00）；不是日期时返回 0。
pub fn day_end_ms(day: &str) -> i64 {
    Date::parse(day).map_or(0, |d| d.add(1).utc_ms() - BEIJING_MS)
}

/// 北京日 `day` 开始的时刻；不是日期时返回 0。
pub fn day_start_ms(day: &str) -> i64 {
    Date::parse(day).map_or(0, |d| d.utc_ms() - BEIJING_MS)
}

/// `HH:MM:SS`（北京）。
pub fn hms(ms: i64) -> String {
    let w = beijing(ms);
    format!("{:02}:{:02}:{:02}", w.hour, w.minute, w.second)
}

/// `HH:MM`（北京）。
pub fn hm(ms: i64) -> String {
    let w = beijing(ms);
    format!("{:02}:{:02}", w.hour, w.minute)
}

/// `MM-DD HH:MM[:SS]`（北京）。
pub fn stamp(ms: i64, seconds: bool) -> String {
    let w = beijing(ms);
    let (_, m, d) = w.date.parts();
    if seconds {
        format!("{m:02}-{d:02} {:02}:{:02}:{:02}", w.hour, w.minute, w.second)
    } else {
        format!("{m:02}-{d:02} {:02}:{:02}", w.hour, w.minute)
    }
}

/// `HH:MM`，不是今天的带上日期（北京）。
pub fn when(ms: i64, now_ms: i64) -> String {
    if beijing(ms).date == beijing(now_ms).date {
        hm(ms)
    } else {
        stamp(ms, false)
    }
}

/// 美东的 UTC 偏移（小时）：三月第二个周日 02:00 EST 起 −4，十一月第一个周日 02:00 EDT 起 −5。
pub fn us_eastern_offset(ms: i64) -> i64 {
    let year = Date(ms.div_euclid(DAY_MS) as i32).year();
    let sunday = |day: Date| day.add(((6 - day.weekday() as i32) % 7 + 7) % 7);
    let starts = sunday(Date::ymd(year, 3, 8)).utc_ms() + 7 * HOUR_MS;
    let ends = sunday(Date::ymd(year, 11, 1)).utc_ms() + 6 * HOUR_MS;
    if starts <= ms && ms < ends {
        -4
    } else {
        -5
    }
}

/// 美东钟面时间。
pub fn et_clock(ms: i64) -> Wall {
    Wall::at(ms, us_eastern_offset(ms) * HOUR_MS)
}

pub fn et_date(ms: i64) -> Date {
    et_clock(ms).date
}

/// 美东某日的钟面时间 → UTC 毫秒。回拨夜重复的 01:00–01:59 取第一次（EDT）；拨快时跳过的钟点按拨快前的偏移读。
pub fn et_wall_ms(day: Date, hour: u32, minute: u32) -> i64 {
    let base = day.utc_ms() + hour as i64 * HOUR_MS + minute as i64 * MINUTE_MS;
    for offset in [-4, -5] {
        let ms = base - offset * HOUR_MS;
        if us_eastern_offset(ms) == offset {
            return ms;
        }
    }
    base + 5 * HOUR_MS
}

/// RFC 3339 时间（`2026-12-23T15:00:05.585Z`、带偏移、带/不带小数）→ 毫秒。
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let t = text.trim();
    if t.len() < 19 || !t.is_ascii() {
        return None;
    }
    let date = Date::parse(&t[0..10])?;
    let b = t.as_bytes();
    if !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let two = |a: usize| t[a..a + 2].parse::<i64>().ok();
    let (h, mi, s) = (two(11)?, two(14)?, two(17)?);
    if h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let mut rest = &t[19..];
    let mut milli = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let n = frac.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        let digits = &frac[..n.min(3)];
        milli = digits.parse::<i64>().ok()? * [100, 10, 1][digits.len() - 1];
        rest = &frac[n..];
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits: String = rest[1..].chars().filter(|c| *c != ':').collect();
            if digits.len() != 4 {
                return None;
            }
            sign * (digits[0..2].parse::<i64>().ok()? * 60 + digits[2..4].parse::<i64>().ok()?) * MINUTE_MS
        }
    };
    Some(date.utc_ms() + h * HOUR_MS + mi * MINUTE_MS + s * 1000 + milli - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        for n in (-800_000..800_000).step_by(37) {
            let (y, m, d) = Date(n).parts();
            assert_eq!(Date::ymd(y, m, d), Date(n));
        }
        assert_eq!(Date::ymd(1970, 1, 1).weekday(), 3); // 周四
        assert_eq!(Date::ymd(2026, 12, 23).weekday(), 2); // 周三
        assert_eq!(Date::parse("2026-02-30"), None);
        assert_eq!(Date::parse("2028-02-29").unwrap().to_string(), "2028-02-29");
        assert_eq!(Date::parse("2026-2-3"), None);
    }

    #[test]
    fn eastern_time_switches() {
        // 2026-03-08 02:00 EST 拨快、2026-11-01 02:00 EDT 拨慢
        let spring = Date::ymd(2026, 3, 8).utc_ms() + 7 * HOUR_MS;
        assert_eq!(us_eastern_offset(spring - 1), -5);
        assert_eq!(us_eastern_offset(spring), -4);
        let fall = Date::ymd(2026, 11, 1).utc_ms() + 6 * HOUR_MS;
        assert_eq!(us_eastern_offset(fall - 1), -4);
        assert_eq!(us_eastern_offset(fall), -5);
        assert_eq!(et_wall_ms(Date::ymd(2026, 11, 1), 1, 30), Date::ymd(2026, 11, 1).utc_ms() + 5 * HOUR_MS + 30 * MINUTE_MS);
        assert_eq!(et_wall_ms(Date::ymd(2026, 12, 23), 12, 0), Date::ymd(2026, 12, 23).utc_ms() + 17 * HOUR_MS);
    }

    #[test]
    fn beijing_days() {
        let ms = Date::ymd(2026, 12, 22).utc_ms() + 16 * HOUR_MS;
        assert_eq!(beijing_day(ms), "2026-12-23");
        assert_eq!(beijing_day(ms - 1), "2026-12-22");
        assert_eq!(day_end_ms("2026-12-22"), ms);
        assert_eq!(day_start_ms("2026-12-23"), ms);
        assert_eq!(day_end_ms("不是日期"), 0);
        assert_eq!(stamp(ms, true), "12-23 00:00:00");
    }

    #[test]
    fn rfc3339() {
        let t = Date::ymd(2026, 12, 23).utc_ms() + 15 * HOUR_MS + 5_585;
        assert_eq!(parse_rfc3339("2026-12-23T15:00:05.585Z"), Some(t));
        assert_eq!(parse_rfc3339("2026-12-23T15:00:05.585123456Z"), Some(t));
        assert_eq!(parse_rfc3339("2026-12-23T23:00:05.585+08:00"), Some(t));
        assert_eq!(parse_rfc3339("2026-12-23T15:00:05"), Some(t - 585));
        assert_eq!(parse_rfc3339("2026-12-23"), None);
        assert_eq!(parse_rfc3339("乱写"), None);
    }
}
