//! 市场标题里写的时间必须和链接推算的场次一致，否则不挂。规则与原项目一致。

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::cards::{Card, CardKind};
use crate::util::time::{et_clock, Wall, MONTHS};

static WINDOW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\d{1,2}):(\d{2})\s*([AP]M)?\s*[-–—~至到]\s*(\d{1,2}):(\d{2})\s*([AP]M)?\s*(?:ET|EST|EDT)\b").expect("内置正则")
});
static RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(\d{1,2})(?::(\d{2}))?\s*([AP]M)?\s*[-–—~至到]\s*(\d{1,2})(?::(\d{2}))?\s*([AP]M)\s*(?:ET|EST|EDT)\b")
        .expect("内置正则")
});
static SINGLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\d{1,2})(?::(\d{2}))?\s*([AP]M)\s*(?:ET|EST|EDT)\b").expect("内置正则"));
/// 测试网的写法："December 23, 8PM UTC"。
static SINGLE_UTC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(\d{1,2})(?::(\d{2}))?\s*([AP]M)\s*UTC\b").expect("内置正则"));
static MONTH_DAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\b({})\s+(\d{{1,2}})\b", MONTHS.join("|"))).expect("内置正则"));

fn num(c: &Captures, i: usize) -> u32 {
    c.get(i).and_then(|m| m.as_str().parse().ok()).unwrap_or(0)
}

/// AM / PM；没写返回 None。
fn half(c: &Captures, i: usize) -> Option<bool> {
    c.get(i).map(|m| m.as_str().eq_ignore_ascii_case("PM"))
}

/// 12 小时制 → 0～23；没写上下午按 24 小时制。
fn hour(h: u32, pm: Option<bool>) -> u32 {
    match pm {
        Some(pm) => h % 12 + if pm { 12 } else { 0 },
        None => h,
    }
}

fn month_day(text: &str) -> Option<((u32, u32), String)> {
    let c = MONTH_DAY.captures(text)?;
    let name = c[1].to_lowercase();
    let month = MONTHS.iter().position(|m| *m == name)? as u32 + 1;
    Some(((month, num(&c, 2)), c[0].to_string()))
}

/// 标题和场次对不上的原因；一致或标题没写时间时返回空。
pub fn title_problem(card: &Card, question: &str, start: i64) -> String {
    match card.kind {
        CardKind::Window => window(card, question, start),
        CardKind::Hourly => hourly(question, start),
        CardKind::Daily => {
            let (_, m, d) = card.day_of(start).parts();
            match month_day(question) {
                Some((named, text)) if named != (m, d) => format!("Predict 市场写的日期（{text}）和链接（{m:02}-{d:02}）对不上"),
                _ => String::new(),
            }
        }
    }
}

fn window(card: &Card, question: &str, start: i64) -> String {
    let Some(c) = WINDOW.captures(question) else { return String::new() };
    let (h1, m1, h2, m2) = (num(&c, 1), num(&c, 2), num(&c, 4), num(&c, 5));
    let (mut half1, half2) = (half(&c, 3), half(&c, 6));
    let inherited = half1.is_none() && half2.is_some(); // "10:00-10:15PM"：上下午只写一次
    if inherited {
        half1 = half2;
    }
    let mut begin = hour(h1, half1) * 60 + m1;
    let finish = hour(h2, half2) * 60 + m2;
    if inherited && begin >= finish {
        // "11:45-12:00PM"：跨过正午或午夜，前半是另一半天
        begin = hour(h1, half1.map(|p| !p)) * 60 + m1;
    }
    let et = et_clock(start);
    let whole = &c[0];
    if begin != et.minutes() {
        return format!(
            "Predict 市场写的时间段（{whole}）和按链接推算的窗口（{:02}:{:02} ET 起）对不上，请核实；暂不给建议",
            et.hour, et.minute
        );
    }
    let end = et_clock(card.end_of(start));
    if (finish as i64 - end.minutes() as i64).rem_euclid(1440) != 0 {
        return format!(
            "Predict 市场写的时间段（{whole}）和按链接推算的窗口（{:02}:{:02}–{:02}:{:02} ET）对不上，请核实；暂不给建议",
            et.hour, et.minute, end.hour, end.minute
        );
    }
    let (_, m, d) = et.date.parts();
    match month_day(&question[..c.get(0).map_or(0, |x| x.start())]) {
        Some((named, text)) if named != (m, d) => {
            format!("Predict 市场写的日期（{text}）和按链接推算的窗口（{m:02}-{d:02} ET）对不上，请核实；暂不给建议")
        }
        _ => String::new(),
    }
}

fn hourly(question: &str, start: i64) -> String {
    if let Some(c) = SINGLE_UTC.captures(question) {
        let at = Wall::at(start, 0);
        let (_, m, d) = at.date.parts();
        let same_day = month_day(question).is_none_or(|(named, _)| named == (m, d));
        if same_day && (hour(num(&c, 1), half(&c, 3)), num(&c, 2)) == (at.hour, at.minute) {
            return String::new();
        }
        return format!(
            "Predict 市场写的时间（{}）和按链接推算的这一小时（{m:02}-{d:02} {:02}:{:02} UTC 起）对不上",
            &c[0], at.hour, at.minute
        );
    }
    let at = et_clock(start);
    let (_, m, d) = at.date.parts();
    if let Some((named, text)) = month_day(question) {
        if named != (m, d) {
            return format!("Predict 市场写的日期（{text}）和链接（{m:02}-{d:02} ET）对不上");
        }
    }
    let (named, text) = if let Some(c) = RANGE.captures(question) {
        let (h1, m1, h2) = (num(&c, 1), num(&c, 2), num(&c, 4));
        let (mut half1, half2) = (half(&c, 3), half(&c, 6));
        if half1.is_none() {
            half1 = half2; // "2-3AM ET"
            if hour(h1, half1) >= hour(h2, half2) {
                half1 = half1.map(|p| !p); // "11-12PM"
            }
        }
        ((hour(h1, half1), m1), c[0].to_string())
    } else if let Some(c) = SINGLE.captures(question) {
        ((hour(num(&c, 1), half(&c, 3)), num(&c, 2)), c[0].to_string())
    } else {
        return String::new();
    };
    if named == (at.hour, at.minute) {
        return String::new();
    }
    format!("Predict 市场写的时间（{text}）和按链接推算的这一小时（{:02}:{:02} ET 起）对不上", at.hour, at.minute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::cards::card;
    use crate::util::time::{et_wall_ms, Date};

    fn at(h: u32, m: u32) -> i64 {
        et_wall_ms(Date::ymd(2026, 11, 7), h, m)
    }

    #[test]
    fn quarter_hours() {
        let c = card("BTC-15M").unwrap();
        let ok = |q: &str, h, m| title_problem(c, q, at(h, m)).is_empty();
        assert!(ok("Bitcoin Up or Down - November 7, 10:00PM-10:15PM ET", 22, 0));
        assert!(ok("Bitcoin Up or Down - November 7, 10:00-10:15PM ET", 22, 0));
        assert!(ok("Bitcoin Up or Down - November 7, 11:45-12:00PM ET", 11, 45));
        assert!(ok("Bitcoin Up or Down - November 7, 11:45PM-12:00AM ET", 23, 45));
        assert!(ok("没有写时间的标题", 9, 0));
        assert!(!ok("Bitcoin Up or Down - November 7, 10:00PM-10:15PM ET", 22, 15));
        assert!(!ok("Bitcoin Up or Down - November 7, 10:00PM-10:30PM ET", 22, 0), "时长不对");
        assert!(!ok("Bitcoin Up or Down - November 8, 10:00PM-10:15PM ET", 22, 0), "日期不对");
    }

    #[test]
    fn hours_and_days() {
        let h = card("BTC-1H").unwrap();
        assert_eq!(title_problem(h, "Bitcoin Up or Down - November 7, 2AM ET", at(2, 0)), "");
        assert_eq!(title_problem(h, "Bitcoin Up or Down - November 7, 2-3AM ET", at(2, 0)), "");
        assert_eq!(title_problem(h, "Bitcoin Up or Down - November 7, 11-12PM ET", at(11, 0)), "");
        assert!(!title_problem(h, "Bitcoin Up or Down - November 7, 3AM ET", at(2, 0)).is_empty());
        assert!(!title_problem(h, "Bitcoin Up or Down - November 6, 2AM ET", at(2, 0)).is_empty());
        // 测试网的标题写 UTC
        let utc = 1_798_056_000_000; // 2026-12-23 20:00 UTC
        assert_eq!(title_problem(h, "Bitcoin Up or Down - December 23, 8PM UTC", utc), "");
        assert!(!title_problem(h, "Bitcoin Up or Down - December 23, 9PM UTC", utc).is_empty());
        assert!(!title_problem(h, "Bitcoin Up or Down - December 24, 8PM UTC", utc).is_empty());
        let d = card("BTC-1D").unwrap();
        let start = et_wall_ms(Date::ymd(2026, 11, 6), 12, 0);
        assert_eq!(title_problem(d, "Bitcoin Up or Down on November 7?", start), "");
        assert!(!title_problem(d, "Bitcoin Up or Down on November 8?", start).is_empty());
    }
}
