//! 交易日历：各交易所假期、半日市、延后开市、CME 休市、美股时段。规则和默认日期表与原项目一致。

use std::collections::BTreeMap;

use crate::util::time::{et_clock, et_date, et_wall_ms, Date, Wall, DAY_MS, HOUR_MS, MINUTE_MS};

/// 股票卡跟随的交易所。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Exchange {
    Sh,
    Hk,
    Kr,
}

impl Exchange {
    pub const fn offset_ms(self) -> i64 {
        match self {
            Exchange::Sh | Exchange::Hk => 8 * HOUR_MS,
            Exchange::Kr => 9 * HOUR_MS,
        }
    }
    pub const fn name(self) -> &'static str {
        match self {
            Exchange::Sh => "上交所",
            Exchange::Hk => "港交所",
            Exchange::Kr => "韩交所",
        }
    }
    /// 连续交易时段（当地钟面，第几分钟）。
    const fn sessions(self) -> &'static [(u32, u32)] {
        match self {
            Exchange::Sh => &[(570, 690), (780, 900)],
            Exchange::Hk => &[(570, 720), (780, 960)],
            Exchange::Kr => &[(540, 930)],
        }
    }
    /// 收盘竞价开始的时刻（当地钟面，第几分钟）。
    const fn closing_auction(self) -> u32 {
        match self {
            Exchange::Sh => 14 * 60 + 57,
            Exchange::Hk => 16 * 60,
            Exchange::Kr => 15 * 60 + 20,
        }
    }
}

/// 一张日期表。`none` 表示“确认没有”，和“忘了填”的空表区分开。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DaySet {
    days: Vec<Date>,
    pub meant_empty: bool,
}

impl DaySet {
    pub fn contains(&self, day: Date) -> bool {
        self.days.binary_search(&day).is_ok()
    }
    pub fn is_empty(&self) -> bool {
        self.days.is_empty()
    }
    pub fn last(&self) -> Option<Date> {
        self.days.last().copied()
    }
    pub fn len(&self) -> usize {
        self.days.len()
    }
    pub fn iter(&self) -> impl Iterator<Item = Date> + '_ {
        self.days.iter().copied()
    }

    /// `YYYY-MM-DD` 或 `YYYY-MM-DD..YYYY-MM-DD`，逗号分隔；`none` = 确认没有。写反的区间按本意读。
    pub fn parse(spec: &str, label: &str) -> Result<DaySet, String> {
        if spec.trim().eq_ignore_ascii_case("none") {
            return Ok(DaySet { days: vec![], meant_empty: true });
        }
        let mut days = vec![];
        for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (start, end) = item.split_once("..").unwrap_or((item, ""));
            let end = if end.is_empty() { start } else { end };
            let (Some(mut first), Some(mut last)) = (Date::parse(start), Date::parse(end)) else {
                return Err(format!("{label} 日期格式应为 YYYY-MM-DD 或 YYYY-MM-DD..YYYY-MM-DD：{item}"));
            };
            if first > last {
                std::mem::swap(&mut first, &mut last);
            }
            while first <= last {
                days.push(first);
                first = first.add(1);
            }
        }
        days.sort_unstable();
        days.dedup();
        Ok(DaySet { days, meant_empty: false })
    }
}

pub const DEFAULT_HOLIDAYS_CN: &str = "2026-09-25,2026-10-01..2026-10-07,\
2027-01-01..2027-01-03,2027-02-05..2027-02-13,2027-04-03..2027-04-05,2027-05-01..2027-05-05,2027-06-09,2027-09-15,\
2027-10-01..2027-10-07,2028-01-01";
pub const DEFAULT_HOLIDAYS_KR: &str = "2026-09-24,2026-09-25,2026-10-05,2026-10-09,2026-12-25,2026-12-31,\
2027-01-01,2027-02-08,2027-02-09,2027-03-01,2027-05-03,2027-05-05,2027-05-13,2027-07-19,2027-08-16,2027-09-14..2027-09-16,\
2027-10-04,2027-10-11,2027-12-27,2027-12-31,2028-01-01";
pub const DEFAULT_HOLIDAYS_HK: &str = "2026-10-01,2026-10-19,2026-12-25,\
2027-01-01,2027-02-08,2027-02-09,2027-03-26,2027-03-29,2027-04-05,2027-05-13,2027-06-09,2027-07-01,2027-09-16,2027-10-01,\
2027-10-08,2027-12-27,2028-01-01";
pub const DEFAULT_HK_HALF: &str = "2026-12-24,2026-12-31,2027-02-05,2027-12-24,2027-12-31";
pub const DEFAULT_KR_LATE: &str = "2026-11-19";
pub const DEFAULT_KR_LATE_OPEN: &str = "auto";
pub const DEFAULT_CME_EARLY: &str = "2026-11-26,2026-11-27,2026-12-24,2026-12-31,2027-01-18,2027-02-15,2027-05-31,2027-06-18,2027-07-05,\
2027-09-06,2027-11-25,2027-11-26";
pub const DEFAULT_CME_CLOSED: &str = "2026-12-25,2027-01-01,2027-03-26,2027-12-24";
/// 纽交所 / 纳斯达克全天休市（2026–2027）。
pub const DEFAULT_US_HOLIDAYS: &str = "2026-01-01,2026-01-19,2026-02-16,2026-04-03,2026-05-25,2026-06-19,2026-07-03,2026-09-07,2026-11-26,\
2026-12-25,2027-01-01,2027-01-18,2027-02-15,2027-03-26,2027-05-31,2027-06-18,2027-07-05,2027-09-06,2027-11-25,2027-12-24";
/// 美股 13:00 提前收盘的日子。
pub const DEFAULT_US_HALF: &str = "2026-11-27,2026-12-24,2027-11-26";

/// 提前这么多天提醒日历快用完。
const WARN_DAYS: i32 = 30;

/// 一张卡避开的休市时段按谁的算。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Hours {
    /// 全天候，或跟随股票交易所时段。
    None,
    /// CME Globex（黄金、原油）。
    Cme,
    /// 美股常规时段。
    Us,
    /// Predict 开的 23 小时美股时段。
    Us23,
}

impl Hours {
    /// 休市说明。
    pub const fn shut_text(self) -> &'static str {
        match self {
            Hours::None => "",
            Hours::Cme => "纽约时间每天 17:00–18:00、周五 17:00 到周日 18:00，CME 节假日从 12:00 起",
            Hours::Us => "美股常规交易时段以外：纽约时间 09:30–16:00 以外、周末、美国假日，半日市 13:00 后",
            Hours::Us23 => "Predict 的 23 小时以外：纽约时间每天 20:00–21:00、周五 20:00 到周日 21:00，美国假日从前一天 20:00 到当天 21:00，半日市 13:00 后",
        }
    }
}

type Span = (i64, i64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Calendar {
    pub cn: DaySet,
    pub hk: DaySet,
    pub kr: DaySet,
    pub hk_half: DaySet,
    pub kr_late: DaySet,
    /// 韩国每年首个交易日晚开一小时是否自动推算。
    pub kr_late_auto: bool,
    pub kr_late_open: DaySet,
    pub cme_early: DaySet,
    pub cme_closed: DaySet,
    pub us_holidays: DaySet,
    pub us_half: DaySet,
}

impl Default for Calendar {
    fn default() -> Self {
        Calendar::from_env(&BTreeMap::new()).expect("内置日历")
    }
}

impl Calendar {
    /// 从环境变量读，变量名、默认值和原项目一致；美股假期表是新增的可覆盖项（原项目内置）。
    pub fn from_env(env: &BTreeMap<String, String>) -> Result<Calendar, String> {
        let table = |name: &str, default: &str| DaySet::parse(env.get(name).map_or(default, String::as_str), name);
        let (auto, days) = parse_auto_days(env.get("KR_LATE_OPEN_DAYS").map_or(DEFAULT_KR_LATE_OPEN, String::as_str), "KR_LATE_OPEN_DAYS")?;
        Ok(Calendar {
            cn: table("HOLIDAYS_CN", DEFAULT_HOLIDAYS_CN)?,
            hk: table("HOLIDAYS_HK", DEFAULT_HOLIDAYS_HK)?,
            kr: table("HOLIDAYS_KR", DEFAULT_HOLIDAYS_KR)?,
            hk_half: table("HK_HALF_DAYS", DEFAULT_HK_HALF)?,
            kr_late: table("KR_LATE_DAYS", DEFAULT_KR_LATE)?,
            kr_late_auto: auto,
            kr_late_open: days,
            cme_early: table("CME_EARLY_DAYS", DEFAULT_CME_EARLY)?,
            cme_closed: table("CME_CLOSED_DAYS", DEFAULT_CME_CLOSED)?,
            us_holidays: table("HOLIDAYS_US", DEFAULT_US_HOLIDAYS)?,
            us_half: table("US_HALF_DAYS", DEFAULT_US_HALF)?,
        })
    }

    fn holidays(&self, ex: Exchange) -> &DaySet {
        match ex {
            Exchange::Sh => &self.cn,
            Exchange::Hk => &self.hk,
            Exchange::Kr => &self.kr,
        }
    }

    /// 韩国某年首个交易日。
    fn krx_first_day(&self, year: i32) -> Date {
        let mut day = Date::ymd(year, 1, 2);
        while day.weekday() >= 5 || self.kr.contains(day) {
            day = day.add(1);
        }
        day
    }

    /// 某日的连续交易时段（当地钟面，第几分钟）；不管是不是交易日。
    fn sessions(&self, ex: Exchange, day: Date) -> Vec<(u32, u32)> {
        let base = ex.sessions();
        match ex {
            Exchange::Hk if self.hk_half.contains(day) => vec![base[0]],
            Exchange::Kr if self.kr_late.contains(day) => base.iter().map(|(a, b)| (a + 60, b + 60)).collect(),
            Exchange::Kr
                if self.kr_late_open.contains(day) || self.kr_late_auto && day.month() == 1 && day == self.krx_first_day(day.year()) =>
            {
                base.iter().map(|(a, b)| ((*a).max(600), *b)).collect()
            }
            _ => base.to_vec(),
        }
    }

    /// 某日的连续交易时段（毫秒，左闭右开）；周末、假日没有。
    pub fn segments(&self, ex: Exchange, day: Date) -> Vec<Span> {
        if day.weekday() >= 5 || self.holidays(ex).contains(day) {
            return vec![];
        }
        let base = day.utc_ms() - ex.offset_ms();
        self.sessions(ex, day).into_iter().map(|(a, b)| (base + a as i64 * MINUTE_MS, base + b as i64 * MINUTE_MS)).collect()
    }

    /// 某日的午休（毫秒）；没有午休的日子返回 None。
    pub fn lunch(&self, ex: Exchange, day: Date) -> Option<Span> {
        let s = self.sessions(ex, day);
        let base = day.utc_ms() - ex.offset_ms();
        (s.len() > 1).then(|| (base + s[0].1 as i64 * MINUTE_MS, base + s[1].0 as i64 * MINUTE_MS))
    }

    /// 某日收盘竞价开始的时刻（毫秒）。
    pub fn closing_auction_ms(&self, ex: Exchange, day: Date) -> i64 {
        let minute = match ex {
            Exchange::Hk => self.sessions(ex, day).last().map_or(960, |s| s.1),
            Exchange::Kr if self.kr_late.contains(day) => ex.closing_auction() + 60,
            _ => ex.closing_auction(),
        };
        day.utc_ms() - ex.offset_ms() + minute as i64 * MINUTE_MS
    }

    /// 交易所当地日期。
    pub fn local_day(ex: Exchange, ms: i64) -> Date {
        Wall::at(ms, ex.offset_ms()).date
    }

    /// 从 `start` 开始、长 `len` 的一场是否整个落在某个连续交易时段里。
    pub fn in_segment(&self, ex: Exchange, start: i64, len: i64) -> bool {
        self.segments(ex, Calendar::local_day(ex, start)).iter().any(|(a, b)| *a <= start && start + len <= *b)
    }

    // --- CME ------------------------------------------------------------------------------------------------

    /// 纽约某日带来的休市：每日 17:00–18:00（周五连到周日 18:00）；提前收市日从 12:00 起；全天休市日从前一晚 18:00 起。
    fn cme_day(&self, day: Date, out: &mut Vec<Span>) {
        let weekday = day.weekday();
        if weekday > 4 {
            return;
        }
        let close = et_wall_ms(day, 17, 0);
        out.push((close, et_wall_ms(day.add(if weekday == 4 { 2 } else { 0 }), 18, 0)));
        if self.cme_early.contains(day) {
            out.push((et_wall_ms(day, 12, 0), close));
        }
        if self.cme_closed.contains(day) {
            out.push((et_wall_ms(day.add(-1), 18, 0), close));
        }
    }

    /// 与 [from, to) 有交集的 CME 休市段，相连的合并成一段。
    pub fn cme_shuts(&self, from: i64, to: i64) -> Vec<Span> {
        let first = from.div_euclid(DAY_MS) as i32 - 5;
        let last = (from.max(to - 1)).div_euclid(DAY_MS) as i32 + 1;
        let mut raw = Vec::with_capacity(12);
        for d in first..=last {
            self.cme_day(Date(d), &mut raw);
        }
        let mut merged = merge(raw);
        merged.retain(|s| s.0 < to && from < s.1);
        merged
    }

    // --- 美股 -----------------------------------------------------------------------------------------------

    /// 纽约某日的常规时段：09:30–16:00，半日市到 13:00；周末、假日没有。
    pub fn us_session(&self, day: Date) -> Option<Span> {
        if day.weekday() >= 5 || self.us_holidays.contains(day) {
            return None;
        }
        Some((et_wall_ms(day, 9, 30), et_wall_ms(day, if self.us_half.contains(day) { 13 } else { 16 }, 0)))
    }

    /// Predict 的 23 小时：前一晚 21:00 到当天 20:00（半日市到 13:00）。
    pub fn us23_session(&self, day: Date) -> Option<Span> {
        self.us_session(day)?;
        Some((et_wall_ms(day.add(-1), 21, 0), et_wall_ms(day, if self.us_half.contains(day) { 13 } else { 20 }, 0)))
    }

    fn gaps(&self, from: i64, to: i64, session: impl Fn(Date) -> Option<Span>) -> Vec<Span> {
        let first = from.div_euclid(DAY_MS) as i32 - 1;
        let last = (from.max(to - 1)).div_euclid(DAY_MS) as i32;
        let mut out = vec![];
        let mut before: Option<Span> = None;
        for d in first - 7..last + 8 {
            let Some(s) = session(Date(d)) else { continue };
            if let Some(b) = before {
                if b.1 < to && from < s.0 {
                    out.push((b.1, s.0));
                }
            }
            before = Some(s);
        }
        out
    }

    /// 与 [from, to) 有交集的休市段。
    pub fn shuts(&self, hours: Hours, from: i64, to: i64) -> Vec<Span> {
        match hours {
            Hours::None => vec![],
            Hours::Cme => self.cme_shuts(from, to),
            Hours::Us => self.gaps(from, to, |d| self.us_session(d)),
            Hours::Us23 => self.gaps(from, to, |d| self.us23_session(d)),
        }
    }

    /// 是否在一段休市结束后的 `quiet` 毫秒之内开始。
    pub fn reopened_within(&self, hours: Hours, start: i64, quiet: i64) -> bool {
        quiet > 0 && self.shuts(hours, start - quiet, start + 1).iter().any(|(_, back)| *back <= start && start < back + quiet)
    }

    /// 从常规时段的开盘或收盘那一刻开始的一场：(是不是开盘竞价, 纽约钟面)。
    pub fn us_auction(&self, start: i64) -> Option<(bool, Wall)> {
        let utc = start.div_euclid(DAY_MS) as i32;
        let hit = [utc - 1, utc].iter().filter_map(|d| self.us_session(Date(*d))).any(|s| s.0 == start || s.1 == start);
        if !hit {
            return None;
        }
        let open = self.us_session(et_date(start)).is_some_and(|s| s.0 == start);
        Some((open, et_clock(start)))
    }

    /// 日历快用完时的提醒；都够用时返回空。
    pub fn warning(&self, today: Date) -> String {
        let tables: [(&str, &DaySet); 9] = [
            ("HOLIDAYS_CN", &self.cn),
            ("HOLIDAYS_HK", &self.hk),
            ("HOLIDAYS_KR", &self.kr),
            ("HK_HALF_DAYS", &self.hk_half),
            ("KR_LATE_DAYS", &self.kr_late),
            ("CME_EARLY_DAYS", &self.cme_early),
            ("CME_CLOSED_DAYS", &self.cme_closed),
            ("HOLIDAYS_US", &self.us_holidays),
            ("US_HALF_DAYS", &self.us_half),
        ];
        let mut parts = vec![];
        let empty: Vec<&str> = tables.iter().filter(|(_, t)| t.is_empty() && !t.meant_empty).map(|(n, _)| *n).collect();
        if !empty.is_empty() {
            parts.push(format!("{} 为空（一个休市日也没有）", empty.join("、")));
        }
        let mut ends: BTreeMap<Date, Vec<&str>> = BTreeMap::new();
        for (name, t) in tables {
            if let Some(end) = t.last() {
                // 韩国高考日一年一次（十一月）：当年的过了以后，到次年九月再提醒
                let soon = if name == "KR_LATE_DAYS" {
                    end < today && !(end.year() == today.year() || end.year() + 1 == today.year() && today.month() < 9)
                } else {
                    end.0 - today.0 < WARN_DAYS
                };
                if soon {
                    ends.entry(end).or_default().push(name);
                }
            }
        }
        for (end, names) in ends {
            parts.push(format!("{} 只配置到 {end}{}", names.join("、"), if end < today { "（已过期）" } else { "" }));
        }
        if parts.is_empty() {
            return String::new();
        }
        format!("⚠️ 假期表：{}。请在配置里补充休市日（确实没有休市日的写 none），否则假期会被当成交易日", parts.join("；"))
    }
}

/// `auto`、日期，或两者都写；`none` = 都不要；留空 = auto。
fn parse_auto_days(value: &str, label: &str) -> Result<(bool, DaySet), String> {
    let lower = value.trim().to_lowercase();
    let text = if lower.is_empty() { "auto" } else { lower.as_str() };
    let words: Vec<&str> = text.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|w| !w.is_empty()).collect();
    if words.iter().any(|w| matches!(*w, "none" | "off" | "no" | "false")) {
        if words.len() > 1 {
            return Err(format!("{label} 写了 none 就不要再写别的日子"));
        }
        return Ok((false, DaySet::default()));
    }
    let days: Vec<&str> = words.iter().filter(|w| **w != "auto").copied().collect();
    Ok((words.contains(&"auto"), if days.is_empty() { DaySet::default() } else { DaySet::parse(&days.join(","), label)? }))
}

fn merge(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// 从 `quoted` 到现在过去多久，午休不算（股票行情停没停的判断用）。
pub fn quiet_ms(quoted: i64, now: i64, lunch: Option<Span>) -> i64 {
    let mut age = now - quoted;
    if let Some((start, end)) = lunch {
        age -= (end.min(now) - start.max(quoted)).max(0);
    }
    age
}

#[cfg(test)]
mod tests {
    use super::*;

    fn et(day: &str, h: u32, m: u32) -> i64 {
        et_wall_ms(Date::parse(day).unwrap(), h, m)
    }

    #[test]
    fn cme_weekend_and_holidays() {
        let c = Calendar::default();
        // 平日 17:00–18:00
        let day = "2026-12-22";
        assert_eq!(c.cme_shuts(et(day, 17, 0), et(day, 17, 15)), vec![(et(day, 17, 0), et(day, 18, 0))]);
        assert!(c.cme_shuts(et(day, 16, 45), et(day, 17, 0)).is_empty());
        assert!(c.cme_shuts(et(day, 18, 0), et(day, 18, 15)).is_empty());
        // 12-24 提前收市 + 12-25 休市 + 周末连成一段
        let shut = c.cme_shuts(et("2026-12-26", 0, 0), et("2026-12-26", 1, 0));
        assert_eq!(shut, vec![(et("2026-12-24", 12, 0), et("2026-12-27", 18, 0))]);
    }

    #[test]
    fn us_sessions() {
        let c = Calendar::default();
        assert_eq!(c.us_session(Date::parse("2026-12-25").unwrap()), None);
        assert_eq!(c.us_session(Date::parse("2026-12-24").unwrap()), Some((et("2026-12-24", 9, 30), et("2026-12-24", 13, 0))));
        assert!(!c.shuts(Hours::Us23, et("2026-12-22", 20, 0), et("2026-12-22", 20, 15)).is_empty());
        assert!(c.shuts(Hours::Us23, et("2026-12-22", 21, 0), et("2026-12-22", 21, 15)).is_empty());
        assert!(c.reopened_within(Hours::Us23, et("2026-12-22", 21, 0), 15 * MINUTE_MS));
        assert!(!c.reopened_within(Hours::Us23, et("2026-12-22", 21, 15), 15 * MINUTE_MS));
        assert!(c.us_auction(et("2026-12-22", 9, 30)).unwrap().0);
        assert!(!c.us_auction(et("2026-12-22", 16, 0)).unwrap().0);
        assert!(c.us_auction(et("2026-12-22", 10, 0)).is_none());
    }

    #[test]
    fn asia_sessions() {
        let c = Calendar::default();
        let bj = |d: &str, h: i64, m: i64| Date::parse(d).unwrap().utc_ms() - 8 * HOUR_MS + h * HOUR_MS + m * MINUTE_MS;
        assert!(c.in_segment(Exchange::Sh, bj("2026-12-23", 11, 15), 15 * MINUTE_MS));
        assert!(!c.in_segment(Exchange::Sh, bj("2026-12-23", 11, 30), 15 * MINUTE_MS));
        assert!(!c.in_segment(Exchange::Hk, bj("2026-12-24", 13, 0), 15 * MINUTE_MS), "港股半日市");
        // 韩国 2027 首个交易日 01-04 晚开一小时：10:00 KST = 09:00 北京
        assert!(!c.in_segment(Exchange::Kr, bj("2027-01-04", 8, 0), 15 * MINUTE_MS));
        assert!(c.in_segment(Exchange::Kr, bj("2027-01-04", 9, 0), 15 * MINUTE_MS));
        assert!(c.in_segment(Exchange::Kr, bj("2027-01-05", 8, 0), 15 * MINUTE_MS));
    }

    #[test]
    fn tables_parse() {
        let t = DaySet::parse("2026-10-07..2026-10-01, 2026-12-25", "X").unwrap();
        assert_eq!(t.len(), 8);
        assert!(DaySet::parse("2026/10/01", "X").is_err());
        assert!(DaySet::parse("none", "X").unwrap().meant_empty);
        assert!(parse_auto_days("auto,none", "X").is_err());
        assert_eq!(Calendar::default().warning(Date::parse("2026-12-23").unwrap()), "");
        assert!(Calendar::default().warning(Date::parse("2027-12-10").unwrap()).contains("CME"));
    }
}
