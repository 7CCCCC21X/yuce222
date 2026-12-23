//! 一场该不该挂：交易时段、休市、开盘头几场、竞价场、偏向场、周末，以及接口给出的市场状态。
//! 判断顺序、文字与原项目一致。

use std::collections::HashMap;

use super::calendar::{Calendar, Hours};
use super::cards::{Card, CardId, CardKind};
use super::listing::{Listing, Protocol};
use super::title::title_problem;
use crate::config::{CardSet, PreopenSettings, UsHours, WeekendMode, US_SESSIONS};
use crate::util::time::{beijing, beijing_day, et_clock, MINUTE_MS};

/// 周末到北京时间周一这个钟点为止。
const WEEKEND_END_HOUR: u32 = 8;

/// 结果有偏向、两边都挂会被吃掉输的那边的场次：（卡, 纽约时, 分, 名称, 占多数的一边）。
const LEANING: [(&str, u32, u32, &str, &str); 4] = [
    ("XAU-15M", 5, 15, "黄金纽约 05:15", "跌"),
    ("XAU-15M", 5, 0, "黄金纽约 05:00", "涨"),
    ("XAU-15M", 16, 45, "黄金休市前一档", "涨"),
    ("CL-15M", 0, 45, "原油纽约 00:45", "跌"),
];

pub const PROTOCOL_WORDS: &str = "新协议场次：这一场在 Predict 新协议上，跳过（要挂就在控制台打开“新协议的场次”，并先给新协议交易所授权）";

/// 一张卡避开的休市时段：美股卡选了常规以外的时段时，按 Predict 开的 23 小时算。
pub fn card_hours(card: &Card, s: &PreopenSettings) -> Hours {
    if card.hours == Hours::Us && s.us_hours != UsHours::REGULAR {
        return Hours::Us23;
    }
    card.hours
}

/// 开盘或重新开盘后 `quiet` 之内开始的场次。
pub fn session_opening(cal: &Calendar, card: &Card, start: i64, quiet: i64, s: &PreopenSettings) -> bool {
    if quiet <= 0 {
        return false;
    }
    let hours = card_hours(card, s);
    if hours != Hours::None {
        return cal.reopened_within(hours, start, quiet);
    }
    card.exchange
        .is_some_and(|ex| cal.segments(ex, Calendar::local_day(ex, start)).iter().any(|(open, _)| *open <= start && start < open + quiet))
}

/// 休市、竞价场、没选的美股时段：不挂的原因；可以挂时返回 None。
pub fn market_shut(cal: &Calendar, card: &Card, start: i64, s: &PreopenSettings) -> Option<String> {
    let hours = card_hours(card, s);
    if hours == Hours::None {
        return None;
    }
    if !cal.shuts(hours, start, card.end_of(start)).is_empty() {
        return Some(format!("{}休市（{}）", card.coin, hours.shut_text()));
    }
    if hours != Hours::Us23 {
        return None;
    }
    if let Some((open, at)) = cal.us_auction(start) {
        return Some(format!(
            "{}{}竞价那一场（纽约 {:02}:{:02} 开始）不挂：竞价在开场那一刻成交、指数跟着跳，买卖失衡开场前就公开了",
            card.coin,
            if open { "开盘" } else { "收盘" },
            at.hour,
            at.minute
        ));
    }
    let part = UsHours::part_of(start);
    if s.us_hours.has(part) {
        return None;
    }
    let (_, name, span) = US_SESSIONS[part];
    Some(format!("{}{name}（纽约 {span}）的场次不挂（控制台“美股卡挂哪些时段”没选{name}）", card.coin))
}

/// 有偏向的场次。
pub fn leaning(cal: &Calendar, card: &Card, start: i64) -> Option<String> {
    let at = et_clock(start);
    let (_, _, _, name, word) =
        LEANING.iter().find(|(key, h, m, ..)| *key == card.key && (*h, *m) == (at.hour, at.minute) && at.date.weekday() <= 4)?;
    if !cal.cme_shuts(start, start + 15 * MINUTE_MS).is_empty() {
        return None;
    }
    Some(format!("{name} 这一场不挂：结果有偏向（回测{word}占多数），两边都挂只会被吃掉输的那边"))
}

/// 北京时间周六 00:00 到周一 08:00。
pub fn on_weekend(ms: i64) -> bool {
    let at = beijing(ms);
    let day = at.date.weekday();
    day >= 5 || day == 0 && at.hour < WEEKEND_END_HOUR
}

pub fn weekend_ok(s: &PreopenSettings, id: CardId, start: i64) -> bool {
    !on_weekend(start) || s.weekend && (s.weekend_only.is_empty() || s.weekend_only.contains(id))
}

/// 周末的限制用一句话说；没有限制时返回空。
pub fn weekend_words(s: &PreopenSettings) -> String {
    if !s.weekend {
        return "周末不挂".into();
    }
    if s.weekend_only.is_empty() {
        return String::new();
    }
    if s.weekend_pick.is_none() {
        return "周末只挂 BTC".into();
    }
    let on: CardSet = s.weekend_only.intersect(s.markets);
    if on.is_empty() {
        return "周末一张都不挂（“周末挂哪几张卡”点亮的卡都没在“预挂哪几张卡”里点亮）".into();
    }
    format!("周末只挂 {}", on.iter().map(|c| c.get().tally_name()).collect::<Vec<_>>().join("、"))
}

fn weekend_knob(s: &PreopenSettings) -> &'static str {
    if s.weekend_pick.is_some() && s.weekend_mode != WeekendMode::Off {
        "PREOPEN_WEEKEND_MARKETS"
    } else {
        "PREOPEN_WEEKEND"
    }
}

/// 这张卡在这个时刻有没有场次（交易所时段内）。
pub fn exists(cal: &Calendar, card: &Card, start: i64) -> bool {
    match (card.kind, card.exchange) {
        (CardKind::Window, Some(ex)) => cal.in_segment(ex, start, card.window_ms()),
        (CardKind::Window, None) => true,
        _ => card.on_grid(start),
    }
}

/// 只看卡、开始时刻、设置、日历（不看现在几点）：这一场该不该挂。
pub fn window_ok(cal: &Calendar, id: CardId, start: i64, s: &PreopenSettings) -> bool {
    let card = id.get();
    exists(cal, card, start)
        && market_shut(cal, card, start, s).is_none()
        && !session_opening(cal, card, start, s.open_quiet_ms(), s)
        && leaning(cal, card, start).is_none()
        && weekend_ok(s, id, start)
}

/// 场次清单：每一场的判断结果记着，设置或日历变了才重算。
#[derive(Default)]
pub struct WindowGrid {
    ok: HashMap<(CardId, i64), bool>,
    epoch: u64,
}

impl WindowGrid {
    /// 现在要找的场次：每张卡从新挂截止之外到提前范围之内，按（开始, 卡代号）排序。`epoch` 是设置的版本号。
    pub fn starts(&mut self, now: i64, cal: &Calendar, s: &PreopenSettings, epoch: u64) -> Vec<(CardId, i64)> {
        if self.epoch != epoch {
            self.ok.clear();
            self.epoch = epoch;
        }
        let mut out = vec![];
        for id in s.markets.iter() {
            let (card, t) = (id.get(), s.timing(id, None));
            let mut start = card.first_start(now + t.entry_cutoff() * 1000);
            while start <= now + t.ahead_min * MINUTE_MS {
                if *self.ok.entry((id, start)).or_insert_with(|| window_ok(cal, id, start, s)) {
                    out.push((id, start));
                }
                start = card.next_start(start);
            }
        }
        out.sort_unstable_by(|a, b| (a.1, a.0.get().key).cmp(&(b.1, b.0.get().key)));
        if self.ok.len() > 20_000 {
            self.ok.retain(|(_, start), _| *start >= now);
        }
        out
    }
}

/// 新协议的场次为什么不挂；可以挂或是旧协议时返回 None。
pub fn protocol_problem(l: &Listing, s: &PreopenSettings) -> Option<String> {
    if l.protocol != Protocol::Predict {
        return None;
    }
    if !s.predict_protocol {
        return Some(PROTOCOL_WORDS.into());
    }
    if !l.decimals.is_some_and(|d| (2..=16).contains(&d)) {
        return Some("新协议市场的价位精度（decimalPrecision）不是整分以下，挂不了整分的价".into());
    }
    None
}

/// 查到的市场为什么不挂；可以挂时返回 None。
pub fn candidate_problem(l: &Listing, now: i64, cal: &Calendar, s: &PreopenSettings) -> Option<String> {
    let Some(id) = l.card else { return Some("不是涨跌卡（15 分钟、5 分钟、小时、日）的链接".into()) };
    let (card, start) = (id.get(), l.start);
    if !s.markets.contains(id) {
        return Some("不在 PREOPEN_MARKETS 里".into());
    }
    if let Some(why) = protocol_problem(l, s) {
        return Some(why);
    }
    if !weekend_ok(s, id, start) {
        return Some(format!("{}（{}）", weekend_words(s), weekend_knob(s)));
    }
    if !card.on_grid(start) {
        return Some("链接里的时间不在场次边界上".into());
    }
    let t = s.timing(id, None);
    if start - now < t.entry_cutoff() * 1000 {
        return Some(if t.entry_cutoff() == 180 {
            "已开始或不足 3 分钟".into()
        } else {
            format!("已开始或不足 {} 秒", t.entry_cutoff())
        });
    }
    if start - now > t.ahead_min * MINUTE_MS {
        return Some(format!("开始还在 {} 分钟之外（之后再扫）", t.ahead_min));
    }
    if !exists(cal, card, start) {
        return Some("不在交易时段内".into());
    }
    if let Some(why) = market_shut(cal, card, start, s).or_else(|| leaning(cal, card, start)) {
        return Some(why);
    }
    if !l.status.eq_ignore_ascii_case("REGISTERED") || l.hidden {
        let status = if l.status.is_empty() { "?" } else { &l.status };
        return Some(format!("状态 {status}{}", if l.hidden { "、不可见" } else { "" }));
    }
    if !matches!(l.trading.to_ascii_uppercase().as_str(), "OPEN" | "MATCHING_NOT_ENABLED") {
        return Some(format!("交易状态 {}", if l.trading.is_empty() { "缺失" } else { &l.trading }));
    }
    if !matches!(l.maker_fee.as_str(), "0" | "0.0") {
        return Some(format!("挂单费率 {} bps", l.maker_fee));
    }
    if l.market_id.is_empty() || l.condition_id.is_empty() {
        return Some("缺少 id 或 conditionId".into());
    }
    if !title_problem(card, &l.question, start).is_empty() {
        return Some("问题里的时间段和链接对不上".into());
    }
    None
}

/// 一场的固定信息：由链接和设置推算，挂单时写进记录。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Window {
    pub card: CardId,
    pub start_ms: i64,
    pub end_ms: i64,
    pub cancel_ms: i64,
    /// 签名到期（秒）。
    pub expires: i64,
    /// 北京日期。
    pub day: String,
    pub name: String,
}

impl Window {
    pub fn new(id: CardId, start: i64, s: &PreopenSettings) -> Window {
        let t = s.timing(id, Some(start));
        Window {
            card: id,
            start_ms: start,
            end_ms: id.get().end_of(start),
            cancel_ms: start - t.cancel_s * 1000,
            expires: start.div_euclid(1000) - t.expiry_s,
            day: beijing_day(start),
            name: id.get().window_name(start),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Env;
    use crate::util::time::{et_wall_ms, Date};

    fn settings(pairs: &[(&str, &str)]) -> PreopenSettings {
        let mut e: Env = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        e.insert("PREOPEN_15M".into(), "on".into());
        PreopenSettings::from_env(&e, true).unwrap()
    }
    fn id(key: &str) -> CardId {
        CardId::of_key(key).unwrap()
    }
    fn et(day: (i32, u32, u32), h: u32, m: u32) -> i64 {
        et_wall_ms(Date::ymd(day.0, day.1, day.2), h, m)
    }

    #[test]
    fn gold_keeps_out_of_the_shut_and_leaning_windows() {
        let (cal, s) = (Calendar::default(), settings(&[("PREOPEN_MARKETS", "all")]));
        let d = (2026, 12, 22);
        let ok = |h, m| window_ok(&cal, id("XAU-15M"), et(d, h, m), &s);
        assert!(!ok(17, 0) && !ok(17, 45) && !ok(18, 0) && ok(18, 15));
        assert!(!ok(5, 0) && !ok(5, 15) && ok(5, 30) && !ok(16, 45));
        assert!(!window_ok(&cal, id("CL-15M"), et(d, 0, 45), &s));
        assert!(window_ok(&cal, id("CL-15M"), et(d, 5, 15), &s));
    }

    #[test]
    fn us_cards_follow_the_chosen_hours() {
        let cal = Calendar::default();
        let d = (2026, 12, 22);
        let all = settings(&[("PREOPEN_MARKETS", "all")]);
        let nv = id("NVDA-15M");
        assert!(!window_ok(&cal, nv, et(d, 9, 30), &all) && !window_ok(&cal, nv, et(d, 16, 0), &all));
        assert!(window_ok(&cal, nv, et(d, 9, 45), &all) && window_ok(&cal, nv, et(d, 4, 0), &all));
        assert!(!window_ok(&cal, nv, et(d, 21, 0), &all) && window_ok(&cal, nv, et(d, 21, 15), &all));
        let regular = settings(&[("PREOPEN_MARKETS", "all"), ("PREOPEN_US_HOURS", "regular")]);
        assert!(!window_ok(&cal, nv, et(d, 9, 30), &regular) && window_ok(&cal, nv, et(d, 9, 45), &regular));
        assert!(!window_ok(&cal, nv, et(d, 4, 0), &regular) && !window_ok(&cal, nv, et(d, 16, 0), &regular));
        let post = settings(&[("PREOPEN_MARKETS", "all"), ("PREOPEN_US_HOURS", "post")]);
        assert!(window_ok(&cal, nv, et(d, 16, 15), &post) && !window_ok(&cal, nv, et(d, 10, 0), &post));
    }

    #[test]
    fn grid_is_sorted_and_keeps_its_verdicts() {
        let (cal, s) = (Calendar::default(), settings(&[("PREOPEN_MARKETS", "all")]));
        let now = et((2026, 12, 22), 3, 7);
        let mut g = WindowGrid::default();
        let first = g.starts(now, &cal, &s, 1);
        assert!(first.windows(2).all(|w| (w[0].1, w[0].0.get().key) < (w[1].1, w[1].0.get().key)));
        assert!(first.iter().all(|(c, t)| window_ok(&cal, *c, *t, &s) && *t - now >= s.timing(*c, None).entry_cutoff() * 1000));
        assert_eq!(first, g.starts(now, &cal, &s, 1));
        assert!(first.len() > 2000, "{}", first.len());
    }

    #[test]
    fn weekend() {
        // 2026-12-26 是周六
        let sat = Date::ymd(2026, 12, 26).utc_ms() - 8 * 3_600_000;
        assert!(on_weekend(sat) && !on_weekend(sat - 1));
        assert!(on_weekend(sat + 56 * 3_600_000 - 1) && !on_weekend(sat + 56 * 3_600_000));
        let s = settings(&[("PREOPEN_MARKETS", "all"), ("PREOPEN_WEEKEND", "btc")]);
        assert!(weekend_ok(&s, id("BTC-5M"), sat) && !weekend_ok(&s, id("ETH-5M"), sat));
        assert_eq!(weekend_words(&s), "周末只挂 BTC");
    }
}
