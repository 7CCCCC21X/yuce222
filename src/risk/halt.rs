//! 股票卡的涨跌停、临停保护：离涨跌停太近，或交易时段里成交时间不动了，就暂停这张卡。
//!
//! 行情来自公开接口（A 股、港股：腾讯，失败换新浪；韩股：Naver），只在它的交易时段里读。
//! 只有一分钟以内读到的行情才拿来判断；行情断了时，正在暂停的继续暂停，没暂停的不暂停。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use crate::cancel::withdraw_held;
use crate::engine::Engine;
use crate::market::calendar::{quiet_ms, Calendar, Exchange};
use crate::market::cards::Card;
use crate::market::CardId;
use crate::network::http_client::Http;
use crate::util::jsonx::{scalar, str_of};
use crate::util::num::{parse_decimal_wei, Usd};
use crate::util::text::brief;
use crate::util::time::{parse_rfc3339, Date, MINUTE_MS};

/// 行情多久读一次、多新才算数。
const READ_MS: i64 = 5_000;
const FRESH_MS: i64 = 60_000;
/// 成交时间这么久没动算停牌。
const HALT_MS: i64 = 180_000;
/// 开盘后头几分钟第一笔成交常常滞后，不判断。
const OPEN_QUIET_MS: i64 = 5 * MINUTE_MS;
const STALE_WORDS: &str = "（行情断了，先保持暂停）";

/// 一只股票的行情；价格按 1e18 定点。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Quote {
    pub last: i128,
    pub prev_close: i128,
    /// 交易所写的成交时间；0 = 没写。
    pub quoted_ms: i64,
    pub fetched_ms: i64,
    pub source: &'static str,
}

pub struct Quotes {
    http: Option<Arc<Http>>,
    known: Mutex<BTreeMap<CardId, Quote>>,
    error: Mutex<String>,
}

impl Quotes {
    pub fn new(http: Option<Arc<Http>>) -> Quotes {
        Quotes { http, known: Mutex::default(), error: Mutex::default() }
    }
    pub fn put(&self, card: CardId, q: Quote) {
        self.known.lock().insert(card, q);
    }
    pub fn all(&self) -> Vec<(CardId, Quote)> {
        self.known.lock().iter().map(|(k, v)| (*k, v.clone())).collect()
    }
    pub fn error(&self) -> String {
        self.error.lock().clone()
    }
}

fn price(text: &str) -> Option<i128> {
    parse_decimal_wei(&text.trim().replace(',', "")).filter(|n| *n > 0)
}

/// `20261223101500` 或 `2026/12/23 10:15:00` 这类当地时间 → 毫秒。
fn local_ms(text: &str, ex: Exchange) -> Option<i64> {
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let n = |a: usize, b: usize| digits.get(a..b)?.parse::<u32>().ok();
    let day = Date::checked(n(0, 4)? as i32, n(4, 6)?, n(6, 8)?)?;
    let (h, m, s) = (n(8, 10)?, n(10, 12)?, n(12, 14).unwrap_or(0));
    (h < 24 && m < 60 && s < 60).then(|| day.utc_ms() - ex.offset_ms() + ((h * 3600 + m * 60 + s) as i64) * 1000)
}

/// 腾讯的一条记录（`~` 分隔）。
pub fn parse_tencent(record: &str, ex: Exchange, now: i64) -> Option<Quote> {
    let f: Vec<&str> = record.split('~').collect();
    Some(Quote {
        last: price(f.get(3)?)?,
        prev_close: price(f.get(4)?).unwrap_or(0),
        quoted_ms: local_ms(f.get(30)?, ex)?,
        fetched_ms: now,
        source: "腾讯",
    })
}

/// 新浪的一条记录（`,` 分隔）；港股和 A 股的列不同。
pub fn parse_sina(record: &str, ex: Exchange, now: i64) -> Option<Quote> {
    let f: Vec<&str> = record.split(',').collect();
    let (last, prev, day, time) = if ex == Exchange::Hk { (6, 3, 17, 18) } else { (3, 2, 30, 31) };
    let at = format!("{} {}", f.get(day)?, f.get(time)?);
    Some(Quote {
        last: price(f.get(last)?)?,
        prev_close: price(f.get(prev)?).unwrap_or(0),
        quoted_ms: local_ms(&at, ex)?,
        fetched_ms: now,
        source: "新浪",
    })
}

/// Naver 的实时行情（JSON）。
pub fn parse_naver(body: &[u8], now: i64) -> Option<Quote> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let item = v.pointer("/datas/0")?;
    let last = price(&scalar(item.get("closePrice")?)?)?;
    let raw = item.get("compareToPreviousClosePrice").and_then(scalar).unwrap_or_default();
    let mut change = parse_decimal_wei(&raw.replace(',', ""));
    let falling = item.pointer("/compareToPreviousPrice/code").and_then(scalar).as_deref() == Some("5")
        || str_of(item, "fluctuationsRatio").starts_with('-');
    if falling {
        change = change.map(|c| -c.abs());
    }
    Some(Quote {
        last,
        prev_close: change.map_or(0, |c| last - c),
        quoted_ms: parse_rfc3339(str_of(item, "localTradedAt")).unwrap_or(0),
        fetched_ms: now,
        source: "Naver",
    })
}

/// `v_sh688836="..."; var hq_str_rt_hk02513="..."` → 代码和记录。
fn records(body: &[u8]) -> Vec<(String, String)> {
    // 名称是 GBK，用不到；数字和分隔符都是 ASCII
    let text: String = body.iter().map(|b| *b as char).collect();
    text.split(';')
        .filter_map(|part| {
            let (name, rest) = part.split_once("=\"")?;
            let name = name.trim().rsplit(' ').next()?.trim_start_matches("v_").trim_start_matches("hq_str_");
            Some((name.to_string(), rest.trim_end().trim_end_matches('"').to_string()))
        })
        .collect()
}

/// 现在是不是连续交易时段（开盘 5 分钟后、收盘竞价前）。
pub fn continuous(cal: &Calendar, ex: Exchange, now: i64) -> bool {
    let day = Calendar::local_day(ex, now);
    cal.segments(ex, day).iter().any(|(a, b)| *a <= now && now < *b && now - a >= OPEN_QUIET_MS && now < cal.closing_auction_ms(ex, day))
}

/// 这张卡现在为什么该暂停；不该时返回 None。`held`：正在暂停的原因。
pub fn judge(card: &Card, q: Option<&Quote>, held: Option<&str>, gap_milli: i64, cal: &Calendar, now: i64) -> Option<String> {
    let ex = card.exchange?;
    if gap_milli == 0 {
        return None;
    }
    let Some(q) = q.filter(|q| q.last > 0 && now - q.fetched_ms <= FRESH_MS) else {
        // 行情断了：交易时段里正在暂停的先别放开
        let held = held.filter(|_| continuous(cal, ex, now))?;
        return Some(if held.ends_with(STALE_WORDS) { held.into() } else { format!("{held}{STALE_WORDS}") });
    };
    let gap = gap_milli as i128;
    let words = |n: i128| Usd(n).to_string().trim_start_matches('$').to_string();
    let pct = format!("{}.{:01}", gap_milli / 1000, gap_milli % 1000 / 100);
    if card.limit_pct > 0 && q.prev_close > 0 {
        let limit = card.limit_pct as i128;
        let (up, down) = (q.prev_close * (100 + limit) / 100, q.prev_close * (100 - limit) / 100);
        if q.last >= up * (100_000 - gap) / 100_000 {
            return Some(format!("{} 现价 {} 距涨停 {} 不足 {pct}%", card.coin, words(q.last), words(up)));
        }
        if q.last <= down * (100_000 + gap) / 100_000 {
            return Some(format!("{} 现价 {} 距跌停 {} 不足 {pct}%", card.coin, words(q.last), words(down)));
        }
    }
    if q.quoted_ms > 0 && continuous(cal, ex, now) {
        let quiet = quiet_ms(q.quoted_ms, now, cal.lunch(ex, Calendar::local_day(ex, now)));
        if quiet > HALT_MS {
            return Some(format!("{} 交易时段里成交时间 {} 分钟没动（临停或 VI）", card.coin, quiet / MINUTE_MS));
        }
    }
    None
}

async fn read(http: &Http, cards: &[CardId], now: i64) -> (Vec<(CardId, Quote)>, String) {
    let mut out: Vec<(CardId, Quote)> = vec![];
    let mut error = String::new();
    let wait = Duration::from_secs(5);
    let china: Vec<CardId> = cards.iter().copied().filter(|c| c.get().exchange != Some(Exchange::Kr)).collect();
    for (source, base, referer) in
        [("腾讯", "https://qt.gtimg.cn/q=", "https://gu.qq.com/"), ("新浪", "https://hq.sinajs.cn/list=", "https://finance.sina.com.cn/")]
    {
        let need: Vec<CardId> = china.iter().copied().filter(|c| !out.iter().any(|x| x.0 == *c)).collect();
        if need.is_empty() {
            break;
        }
        // 港股要用实时那一路的代码
        let code = |c: &CardId| {
            let t = c.get().ticker;
            match (c.get().exchange, source) {
                (Some(Exchange::Hk), "腾讯") => format!("r_{t}"),
                (Some(Exchange::Hk), _) => format!("rt_{t}"),
                _ => t.to_string(),
            }
        };
        let url = format!("{base}{}", need.iter().map(code).collect::<Vec<_>>().join(","));
        match http.get(&url, &[("referer", referer.into())], wait).await {
            Ok(a) if a.status == 200 => {
                let rows = records(&a.body);
                for c in need {
                    let Some(ex) = c.get().exchange else { continue };
                    let Some((_, record)) = rows.iter().find(|r| r.0 == code(&c)) else { continue };
                    let q = if source == "腾讯" { parse_tencent(record, ex, now) } else { parse_sina(record, ex, now) };
                    out.extend(q.map(|q| (c, q)));
                }
            }
            Ok(a) => error = format!("{source}行情 HTTP {}", a.status),
            Err(e) => error = format!("{source}行情：{}", brief(&e.text, 120)),
        }
    }
    for c in cards.iter().filter(|c| c.get().exchange == Some(Exchange::Kr)) {
        let url = format!("https://polling.finance.naver.com/api/realtime/domestic/stock/{}", c.get().ticker);
        match http.get(&url, &[("referer", "https://finance.naver.com/".into())], wait).await {
            Ok(a) if a.status == 200 => out.extend(parse_naver(&a.body, now).map(|q| (*c, q))),
            Ok(a) => error = format!("Naver 行情 HTTP {}", a.status),
            Err(e) => error = format!("Naver 行情：{}", brief(&e.text, 120)),
        }
    }
    (out, error)
}

/// 盯着股票卡：每 5 秒判断一次，该暂停的撤掉一小时内开场的挂单。
pub async fn run(eng: Arc<Engine>) {
    while !eng.stopping() {
        let live = eng.live();
        let c = &live.config;
        let cards: Vec<CardId> = c.preopen.markets.iter().filter(|id| id.get().exchange.is_some()).collect();
        let now = eng.now();
        let wanted: Vec<CardId> = cards
            .iter()
            .copied()
            .filter(|id| c.preopen.limit_gap_milli > 0 && id.get().exchange.is_some_and(|ex| in_session(&c.calendar, ex, now)))
            .collect();
        if let (Some(http), false) = (&eng.quotes.http, wanted.is_empty()) {
            let (rows, error) = read(http, &wanted, now).await;
            rows.into_iter().for_each(|(id, q)| eng.quotes.put(id, q));
            *eng.quotes.error.lock() = error;
        }
        check(&eng);
        eng.ring_or(&eng.bells.watch, READ_MS).await;
    }
}

/// 开盘到收盘后一刻钟：行情值得读。
fn in_session(cal: &Calendar, ex: Exchange, now: i64) -> bool {
    let s = cal.segments(ex, Calendar::local_day(ex, now));
    s.first().zip(s.last()).is_some_and(|(a, b)| a.0 <= now && now < b.1 + 15 * MINUTE_MS)
}

/// 按最近的行情重新判断每张股票卡。
pub fn check(eng: &Arc<Engine>) {
    let live = eng.live();
    let c = &live.config;
    let now = eng.now();
    let quotes: BTreeMap<CardId, Quote> = eng.quotes.all().into_iter().collect();
    let mut news = vec![];
    {
        let mut st = eng.lock();
        let held = std::mem::take(&mut st.gate.holds);
        for id in c.preopen.markets.iter() {
            let before = held.get(&id).map(String::as_str);
            let why = judge(id.get(), quotes.get(&id), before, c.preopen.limit_gap_milli, &c.calendar, now);
            if why.is_some() != before.is_some() {
                news.push((id, why.clone()));
            }
            if let Some(w) = why {
                st.gate.holds.insert(id, w);
            }
        }
    }
    for (id, why) in &news {
        match why {
            Some(w) => {
                eng.notes.tell(&format!("hold:{}", id.get().key), format!("⏸️ {} 暂停挂单：{w}。一小时内开场的先撤掉", id.get().label))
            }
            None => eng.notes.tell(&format!("unhold:{}", id.get().key), format!("▶️ {} 恢复挂单", id.get().label)),
        };
    }
    let holds: Vec<(CardId, String)> = eng.lock().gate.holds.iter().map(|(k, v)| (*k, v.clone())).collect();
    for (id, why) in holds {
        withdraw_held(eng, id, &why);
    }
    if news.iter().any(|n| n.1.is_none()) {
        eng.bells.scan.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEI: i128 = 1_000_000_000_000_000_000;

    fn at(h: u32, m: u32) -> i64 {
        // 2026-12-23 周三，北京时间
        Date::ymd(2026, 12, 23).utc_ms() - 8 * 3_600_000 + ((h * 60 + m) as i64) * MINUTE_MS
    }
    fn card(key: &str) -> &'static Card {
        CardId::of_key(key).unwrap().get()
    }
    fn quote(last: i128, now: i64, still_min: i64) -> Quote {
        Quote { last: last * WEI / 100, prev_close: 100 * WEI, quoted_ms: now - still_min * MINUTE_MS, fetched_ms: now, source: "" }
    }

    #[test]
    fn near_the_limit_or_halted() {
        let cal = Calendar::default();
        let now = at(10, 30);
        let hold = |key: &str, last: i128, still: i64, now: i64| judge(card(key), Some(&quote(last, now, still)), None, 2_000, &cal, now);
        // 科创板 ±20%：涨停 120，2% 以内 = 117.6 以上
        assert!(hold("UNITREE-15M", 11_760, 0, now).unwrap().contains("涨停"));
        assert!(hold("UNITREE-15M", 11_759, 0, now).is_none());
        assert!(hold("UNITREE-15M", 8_160, 0, now).unwrap().contains("跌停"));
        // 港股没有涨跌停，只看停牌
        assert!(hold("ZHIPU-15M", 50_000, 3, now).is_none());
        assert!(hold("ZHIPU-15M", 50_000, 4, now).unwrap().contains("临停"));
        // 开盘 5 分钟内、收盘竞价、午休后不误判
        assert!(hold("UNITREE-15M", 10_000, 10, at(9, 33)).is_none());
        assert!(hold("UNITREE-15M", 10_000, 10, at(14, 58)).is_none());
        assert!(hold("UNITREE-15M", 10_000, 97, at(13, 6)).unwrap().contains("7 分钟"), "午休 90 分钟不算");
        // 设 0 = 不管
        assert!(judge(card("UNITREE-15M"), Some(&quote(12_000, now, 0)), None, 0, &cal, now).is_none());
        assert!(judge(card("BTC-15M"), None, None, 2_000, &cal, now).is_none());
    }

    #[test]
    fn a_dead_feed_keeps_a_hold_and_starts_none() {
        let cal = Calendar::default();
        let now = at(10, 30);
        let old = quote(12_000, now - 61_000, 0);
        let c = card("UNITREE-15M");
        assert!(judge(c, Some(&old), None, 2_000, &cal, now).is_none());
        let kept = judge(c, Some(&old), Some("距涨停"), 2_000, &cal, now).unwrap();
        assert_eq!(judge(c, None, Some(&kept), 2_000, &cal, now).unwrap(), kept, "说明不会越加越长");
        assert!(judge(c, None, Some(&kept), 2_000, &cal, at(20, 0)).is_none(), "收盘后放开");
    }

    #[test]
    fn feeds() {
        let mut f = vec!["x"; 40];
        (f[3], f[4], f[30]) = ("123.45", "120.00", "20261223101500");
        let now = at(10, 15);
        let q = parse_tencent(&f.join("~"), Exchange::Sh, now).unwrap();
        assert_eq!((q.last, q.prev_close, q.quoted_ms), (12_345 * WEI / 100, 120 * WEI, now));
        let mut f = vec!["x"; 33];
        (f[3], f[2], f[30], f[31]) = ("123.45", "120.00", "2026-12-23", "10:15:00");
        assert_eq!(parse_sina(&f.join(","), Exchange::Sh, now).unwrap().quoted_ms, now);
        let mut f = vec!["x"; 19];
        (f[6], f[3], f[17], f[18]) = ("80.5", "79", "2026/12/23", "10:15:00");
        assert_eq!(parse_sina(&f.join(","), Exchange::Hk, now).unwrap().last, 805 * WEI / 10);
        let body = r#"{"datas":[{"closePrice":"1,234,000","compareToPreviousClosePrice":"16,000","compareToPreviousPrice":{"code":"5"},"localTradedAt":"2026-12-23T11:15:00+09:00"}]}"#;
        let q = parse_naver(body.as_bytes(), now).unwrap();
        assert_eq!((q.last, q.prev_close, q.quoted_ms), (1_234_000 * WEI, 1_250_000 * WEI, now));
        let r = records(b"v_sh688836=\"1~\xd3\xee~3\";\nvar hq_str_rt_hk02513=\"a,b\";\n");
        assert_eq!((r[0].0.as_str(), r[1].0.as_str(), r[1].1.as_str()), ("sh688836", "rt_hk02513", "a,b"));
        // 停牌、没成交的 0 价不要
        assert!(price("0.00").is_none());
    }
}
