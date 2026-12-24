//! 预挂能做的 29 张卡：15 分钟、5 分钟、小时、日涨跌。链接、场次边界、名字的规则与原项目一致。

use std::sync::atomic::{AtomicBool, Ordering};

use super::calendar::{Exchange, Hours};
use crate::util::time::{beijing, et_clock, et_date, et_wall_ms, Date, HOUR_MS, MINUTE_MS, MONTHS};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CardKind {
    /// `{stem}-updown-{m}m-{开始秒}`
    Window,
    /// `{stem}-up-or-down-{month}-{d}-{yyyy}-{h}am|pm-et`；测试网是 `{币}-updown-1h-{开始秒}`
    Hourly,
    /// `{stem}-up-or-down-on-{month}-{d}-{yyyy}`：前一天 12:00 ET 到当天 12:00 ET
    Daily,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Crypto,
    Us,
    Other,
}

#[derive(Debug)]
pub struct Card {
    /// 卡的代号：`BTC-15M`。账本、设置都用它。
    pub key: &'static str,
    pub kind: CardKind,
    /// 链接里的名字。
    pub stem: &'static str,
    /// 控制台和设置里的短名：`btc5`。
    pub short: &'static str,
    /// 单独设置的变量词干：`PREOPEN_{own}_*`。
    pub own: &'static str,
    /// 币 / 标的的中文名。
    pub coin: &'static str,
    /// 控制台上的名字。
    pub label: &'static str,
    pub minutes: i64,
    pub exchange: Option<Exchange>,
    /// 每日涨跌停幅度（百分数），0 = 没有。
    pub limit_pct: u32,
    pub hours: Hours,
    pub group: Group,
    /// 股票行情代码。
    pub ticker: &'static str,
    /// 控制台的排列顺序。
    pub order: u8,
}

/// 接的是测试网：那里小时场的链接和正式网写法不同（2026-12-23 在公开测试网核对过）。
static TESTNET: AtomicBool = AtomicBool::new(false);

/// 启动时按链编号设一次。
pub fn use_testnet_links(on: bool) {
    TESTNET.store(on, Ordering::Relaxed);
}

fn stamp(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()?.checked_mul(1000)
}

/// 卡在 [`CARDS`] 里的下标。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CardId(pub u8);

impl CardId {
    pub fn get(self) -> &'static Card {
        &CARDS[self.0 as usize]
    }
    pub fn all() -> impl Iterator<Item = CardId> {
        (0..CARDS.len() as u8).map(CardId)
    }
    pub fn of_key(key: &str) -> Option<CardId> {
        CARDS.iter().position(|c| c.key == key).map(|i| CardId(i as u8))
    }
    /// 短名（不分大小写）或代号。
    pub fn of_name(name: &str) -> Option<CardId> {
        let lower = name.trim().to_lowercase();
        CARDS.iter().position(|c| c.short == lower || c.key.eq_ignore_ascii_case(&lower)).map(|i| CardId(i as u8))
    }
    /// 按控制台顺序。
    pub fn page_order() -> Vec<CardId> {
        let mut all: Vec<CardId> = CardId::all().collect();
        all.sort_by_key(|c| c.get().order);
        all
    }
}

impl std::fmt::Debug for CardId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(CARDS.get(self.0 as usize).map_or("?", |c| c.key))
    }
}

pub fn card(key: &str) -> Option<&'static Card> {
    CARDS.iter().find(|c| c.key == key)
}

macro_rules! window {
    ($key:literal, $stem:literal, $short:literal, $own:literal, $coin:literal, $label:literal, $min:literal, $ex:expr, $limit:literal, $hours:expr, $group:ident, $ticker:literal, $order:literal) => {
        Card {
            key: $key,
            kind: CardKind::Window,
            stem: $stem,
            short: $short,
            own: $own,
            coin: $coin,
            label: $label,
            minutes: $min,
            exchange: $ex,
            limit_pct: $limit,
            hours: $hours,
            group: Group::$group,
            ticker: $ticker,
            order: $order,
        }
    };
}

macro_rules! coin {
    ($kind:ident, $key:literal, $stem:literal, $short:literal, $own:literal, $coin:literal, $label:literal, $min:literal, $order:literal) => {
        Card {
            key: $key,
            kind: CardKind::$kind,
            stem: $stem,
            short: $short,
            own: $own,
            coin: $coin,
            label: $label,
            minutes: $min,
            exchange: None,
            limit_pct: 0,
            hours: Hours::None,
            group: Group::Crypto,
            ticker: "",
            order: $order,
        }
    };
}

pub static CARDS: [Card; 29] = [
    window!(
        "UNITREE-15M",
        "unitree",
        "unitree",
        "UNITREE15",
        "宇树",
        "宇树",
        15,
        Some(Exchange::Sh),
        20,
        Hours::None,
        Other,
        "sh688836",
        15
    ),
    window!(
        "SKHYNIX-15M",
        "skhynix",
        "skhynix",
        "SKHYNIX15",
        "SK 海力士",
        "SK 海力士",
        15,
        Some(Exchange::Kr),
        30,
        Hours::None,
        Other,
        "000660",
        14
    ),
    window!("BTC-15M", "btc", "btc", "BTC15", "BTC", "BTC", 15, None, 0, Hours::None, Crypto, "", 0),
    window!("ETH-15M", "eth", "eth", "ETH15", "ETH", "ETH", 15, None, 0, Hours::None, Crypto, "", 1),
    window!("BNB-15M", "bnb", "bnb", "BNB15", "BNB", "BNB", 15, None, 0, Hours::None, Crypto, "", 2),
    window!("XAU-15M", "xau", "xau", "XAU15", "黄金", "黄金", 15, None, 0, Hours::Cme, Other, "", 12),
    window!("CL-15M", "cl", "cl", "CL15", "原油", "原油", 15, None, 0, Hours::Cme, Other, "", 13),
    window!("ZHIPU-15M", "zhipu", "zhipu", "ZHIPU15", "智谱", "智谱", 15, Some(Exchange::Hk), 0, Hours::None, Other, "hk02513", 16),
    window!("MU-15M", "mu", "mu", "MU15", "美光", "美光", 15, None, 0, Hours::Us, Us, "", 17),
    window!("SNDK-15M", "sndk", "sndk", "SNDK15", "闪迪", "闪迪", 15, None, 0, Hours::Us, Us, "", 18),
    window!("AVGO-15M", "avgo", "avgo", "AVGO15", "博通", "博通", 15, None, 0, Hours::Us, Us, "", 19),
    window!("SPCX-15M", "spcx", "spcx", "SPCX15", "SPCX", "SPCX", 15, None, 0, Hours::Us, Us, "", 20),
    window!("NVDA-15M", "nvda", "nvda", "NVDA15", "英伟达", "英伟达", 15, None, 0, Hours::Us, Us, "", 21),
    window!("GOOGL-15M", "googl", "googl", "GOOGL15", "谷歌", "谷歌", 15, None, 0, Hours::Us, Us, "", 22),
    window!("META-15M", "meta", "meta", "META15", "Meta", "Meta", 15, None, 0, Hours::Us, Us, "", 23),
    window!("TSM-15M", "tsm", "tsm", "TSM15", "台积电", "台积电", 15, None, 0, Hours::Us, Us, "", 24),
    window!("AMZN-15M", "amzn", "amzn", "AMZN15", "亚马逊", "亚马逊", 15, None, 0, Hours::Us, Us, "", 25),
    window!("QQQ-15M", "qqq", "qqq", "QQQ15", "纳指ETF", "纳指ETF", 15, None, 0, Hours::Us, Us, "", 26),
    window!("SPY-15M", "spy", "spy", "SPY15", "标普ETF", "标普ETF", 15, None, 0, Hours::Us, Us, "", 27),
    window!("MSFT-15M", "msft", "msft", "MSFT15", "微软", "微软", 15, None, 0, Hours::Us, Us, "", 28),
    window!("BTC-5M", "btc", "btc5", "BTC5", "BTC", "BTC 5分", 5, None, 0, Hours::None, Crypto, "", 3),
    window!("ETH-5M", "eth", "eth5", "ETH5", "ETH", "ETH 5分", 5, None, 0, Hours::None, Crypto, "", 4),
    window!("BNB-5M", "bnb", "bnb5", "BNB5", "BNB", "BNB 5分", 5, None, 0, Hours::None, Crypto, "", 5),
    coin!(Hourly, "BTC-1H", "bitcoin", "btc1h", "BTC1H", "BTC", "BTC 小时", 60, 6),
    coin!(Hourly, "ETH-1H", "ethereum", "eth1h", "ETH1H", "ETH", "ETH 小时", 60, 7),
    coin!(Hourly, "BNB-1H", "bnb", "bnb1h", "BNB1H", "BNB", "BNB 小时", 60, 8),
    coin!(Daily, "BTC-1D", "bitcoin", "btc1d", "BTC1D", "BTC", "BTC 日", 1440, 9),
    coin!(Daily, "ETH-1D", "ethereum", "eth1d", "ETH1D", "ETH", "ETH 日", 1440, 10),
    coin!(Daily, "BNB-1D", "bnb", "bnb1d", "BNB1D", "BNB", "BNB 日", 1440, 11),
];

/// 没有设过 `PREOPEN_OWN_MARKETS` 时能单独设置的六张卡。
pub const OWN_DEFAULT: [&str; 6] = ["BTC-5M", "BTC-15M", "ETH-5M", "ETH-15M", "BNB-5M", "BNB-15M"];

fn month_index(name: &str) -> Option<u32> {
    MONTHS.iter().position(|m| *m == name).map(|i| i as u32 + 1)
}

/// 不带前导零限制的一两位数字。
fn small(text: &str) -> Option<u32> {
    (matches!(text.len(), 1 | 2) && text.bytes().all(|c| c.is_ascii_digit())).then(|| text.parse().ok()).flatten()
}

impl Card {
    /// 单独设置里的名字：`黄金 15 分钟`、`BTC 小时`、`BTC 日`。
    pub fn own_name(&self) -> String {
        match self.kind {
            CardKind::Window => format!("{} {} 分钟", self.coin, self.minutes),
            CardKind::Hourly => format!("{} 小时", self.coin),
            CardKind::Daily => format!("{} 日", self.coin),
        }
    }

    /// 简短名字：`BTC 5分`、`BTC 小时`。
    pub fn tally_name(&self) -> String {
        match self.kind {
            CardKind::Window => format!("{} {}分", self.coin, self.minutes),
            CardKind::Hourly => format!("{} 小时", self.coin),
            CardKind::Daily => format!("{} 日", self.coin),
        }
    }

    pub const fn window_ms(&self) -> i64 {
        self.minutes * MINUTE_MS
    }

    /// 多久发布一场。
    pub const fn cycle_ms(&self) -> i64 {
        self.window_ms()
    }

    /// Series 接口里的系列名。小时、日卡在正式网是否用这个系列名未经验证，只当作补充线索。
    pub fn series(&self) -> String {
        let coin = self.coin.to_ascii_lowercase();
        match self.kind {
            CardKind::Window => format!("{}-updown-{}m", self.stem, self.minutes),
            CardKind::Hourly => format!("{coin}-updown-1h"),
            CardKind::Daily => format!("{coin}-updown-1d"),
        }
    }

    /// 某一场的链接。
    pub fn slug_of(&self, start: i64) -> String {
        match self.kind {
            CardKind::Window => format!("{}-updown-{}m-{}", self.stem, self.minutes, start.div_euclid(1000)),
            CardKind::Hourly if TESTNET.load(Ordering::Relaxed) => format!("{}-{}", self.series(), start.div_euclid(1000)),
            CardKind::Hourly => {
                let at = et_clock(start);
                let (y, m, d) = at.date.parts();
                let hour = if at.hour.is_multiple_of(12) { 12 } else { at.hour % 12 };
                format!("{}-up-or-down-{}-{d}-{y}-{hour}{}-et", self.stem, MONTHS[m as usize - 1], if at.hour < 12 { "am" } else { "pm" })
            }
            CardKind::Daily => {
                let (y, m, d) = self.day_of(start).parts();
                format!("{}-up-or-down-on-{}-{d}-{y}", self.stem, MONTHS[m as usize - 1])
            }
        }
    }

    /// 日卡以哪天命名：开始那天的次日（美东）。
    pub fn day_of(&self, start: i64) -> Date {
        et_date(start).add(1)
    }

    /// 链接里写的开始时间；不是这张卡的链接返回 None。
    pub fn start_of(&self, slug: &str) -> Option<i64> {
        match self.kind {
            CardKind::Window => {
                let rest = slug.strip_prefix(self.stem)?.strip_prefix("-updown-")?;
                stamp(rest.strip_prefix(if self.minutes == 5 { "5m-" } else { "15m-" })?)
            }
            CardKind::Hourly if TESTNET.load(Ordering::Relaxed) => stamp(slug.strip_prefix(&self.series())?.strip_prefix('-')?),
            CardKind::Hourly => {
                // {stem}-up-or-down-{month}-{d}-{yyyy}-{h}am|pm-et
                let rest = slug.strip_prefix(self.stem)?.strip_prefix("-up-or-down-")?.strip_suffix("-et")?;
                let mut parts = rest.split('-');
                let (month, day, year, clock) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
                if parts.next().is_some() || year.len() != 4 {
                    return None;
                }
                let (hour, pm) = match (clock.strip_suffix("am"), clock.strip_suffix("pm")) {
                    (Some(h), _) => (small(h)?, false),
                    (_, Some(h)) => (small(h)?, true),
                    _ => return None,
                };
                if !(1..=12).contains(&hour) {
                    return None;
                }
                let date = Date::checked(year.parse().ok()?, month_index(month)?, small(day)?)?;
                let hour = hour % 12 + if pm { 12 } else { 0 };
                // 回拨夜的凌晨 1 点出现两次、链接相同，分不出是哪一个：都不取
                let base = date.utc_ms() + hour as i64 * HOUR_MS;
                let mut found = [4, 5].iter().map(|o| base + o * HOUR_MS).filter(|ms| self.slug_of(*ms) == slug);
                match (found.next(), found.next()) {
                    (Some(ms), None) => Some(ms),
                    _ => None,
                }
            }
            CardKind::Daily => {
                let rest = slug.strip_prefix(self.stem)?.strip_prefix("-up-or-down-on-")?;
                let mut parts = rest.split('-');
                let (month, day, year) = (parts.next()?, parts.next()?, parts.next()?);
                if parts.next().is_some() || year.len() != 4 {
                    return None;
                }
                let date = Date::checked(year.parse().ok()?, month_index(month)?, small(day)?)?;
                Some(et_wall_ms(date.add(-1), 12, 0))
            }
        }
    }

    /// 开始时间是否落在场次边界上。
    pub fn on_grid(&self, start: i64) -> bool {
        match self.kind {
            CardKind::Daily => start == et_wall_ms(et_date(start), 12, 0),
            _ => start.rem_euclid(self.window_ms()) == 0,
        }
    }

    /// 不早于 `ms` 的第一个场次边界。
    pub fn first_start(&self, ms: i64) -> i64 {
        match self.kind {
            CardKind::Daily => {
                let day = et_date(ms);
                let start = et_wall_ms(day, 12, 0);
                if start >= ms {
                    start
                } else {
                    et_wall_ms(day.add(1), 12, 0)
                }
            }
            _ => -(-ms).div_euclid(self.window_ms()) * self.window_ms(),
        }
    }

    pub fn next_start(&self, start: i64) -> i64 {
        match self.kind {
            CardKind::Daily => et_wall_ms(et_date(start).add(1), 12, 0),
            _ => start + self.window_ms(),
        }
    }

    pub fn end_of(&self, start: i64) -> i64 {
        self.next_start(start)
    }

    /// 场次的名字：`BTC 5分涨跌 13:00–13:05`（北京时间）、`BTC 日涨跌 12-24`。
    pub fn window_name(&self, start: i64) -> String {
        let hm = |ms| {
            let w = beijing(ms);
            format!("{:02}:{:02}", w.hour, w.minute)
        };
        let end = self.end_of(start);
        match self.kind {
            CardKind::Window => format!("{} {}分涨跌 {}–{}", self.coin, self.minutes, hm(start), hm(end)),
            CardKind::Hourly => format!("{} 小时涨跌 {}–{}", self.coin, hm(start), hm(end)),
            CardKind::Daily => {
                let (_, m, d) = self.day_of(start).parts();
                format!("{} 日涨跌 {m:02}-{d:02}", self.coin)
            }
        }
    }
}

/// 链接属于哪张卡、从什么时候开始。
pub fn parse_slug(slug: &str) -> Option<(CardId, i64)> {
    CARDS.iter().enumerate().find_map(|(i, c)| c.start_of(slug).map(|s| (CardId(i as u8), s)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_round_trip() {
        // 覆盖夏令时切换前后各一年
        let from = Date::ymd(2026, 1, 1).utc_ms();
        for card in &CARDS {
            let mut start = card.first_start(from);
            let step = if card.kind == CardKind::Window { 997 } else { 1 };
            let mut lost = 0;
            for i in 0..(if card.kind == CardKind::Daily { 730 } else { 17_520 }) {
                if i % step == 0 {
                    match card.start_of(&card.slug_of(start)) {
                        Some(back) => assert_eq!(back, start, "{} {}", card.key, card.slug_of(start)),
                        None => lost += 1,
                    }
                    assert!(card.on_grid(start));
                }
                start = card.next_start(start);
            }
            assert_eq!(lost, if card.kind == CardKind::Hourly { 4 } else { 0 }, "只有回拨夜重复的那一小时不取：{}", card.key);
        }
    }

    #[test]
    fn known_links() {
        let btc = card("BTC-1H").unwrap();
        let at = Date::ymd(2026, 11, 7).utc_ms() + 7 * HOUR_MS;
        assert_eq!(btc.slug_of(at), "bitcoin-up-or-down-november-7-2026-2am-et");
        assert_eq!(card("BTC-1D").unwrap().slug_of(et_wall_ms(Date::ymd(2026, 11, 6), 12, 0)), "bitcoin-up-or-down-on-november-7-2026");
        assert_eq!(parse_slug("btc-updown-5m-1793986800").map(|(c, s)| (c.get().key, s)), Some(("BTC-5M", 1_793_986_800_000)));
        assert_eq!(parse_slug("btc-updown-15m-1793867400").map(|(c, _)| c.get().key), Some("BTC-15M"));
        assert_eq!(parse_slug("btc-updown-1h-1798041600"), None);
        assert_eq!(parse_slug("bitcoin-up-or-down-november-7-2026-0am-et"), None);
        assert_eq!(parse_slug("btc-updown-15m-"), None);
        assert_eq!(parse_slug("doge-updown-15m-1793867400"), None);
        assert_eq!(card("BTC-5M").unwrap().window_name(1_793_986_800_000), "BTC 5分涨跌 01:40–01:45");
        assert_eq!(CardId::of_name("BTC5").unwrap().get().key, "BTC-5M");
        assert_eq!(CardId::page_order()[0].get().key, "BTC-15M");
    }

    #[test]
    fn series_names() {
        assert_eq!(card("BTC-5M").unwrap().series(), "btc-updown-5m");
        assert_eq!(card("XAU-15M").unwrap().series(), "xau-updown-15m");
        assert_eq!(card("ETH-1H").unwrap().series(), "eth-updown-1h");
        assert_eq!(card("BNB-1D").unwrap().series(), "bnb-updown-1d");
    }
}
