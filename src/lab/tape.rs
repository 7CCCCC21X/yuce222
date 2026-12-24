//! 一场的记录带：公开成交、盘口、几个价位上挂单量的变化；以及用它们回放一张假想的挂单能成交多少。
//!
//! 成交按“每一张被吃掉的挂单”记，方向统一折成“以什么价买哪一边”：卖涨 52¢ 和买跌 48¢ 是同一档。
//!
//! 回放分两种情景：
//! - 保守：挂上那一刻同价的量全排在自己前面，只有实际扫过这一档的成交才往前挪；
//! - 宽松：盘口上这一档减少的量里，成交解释不了的都当作排在前面的人撤了单。
//!
//! 还有一种成交在公开记录里看不到：我们挂着“买涨 51¢”，对面后来挂出“买跌 49¢”。真有我们这张单，它一来就
//! 凑成 100¢ 和我们成交；没有我们，它就停在盘口上。两种情景都按成交算，另外记一笔（[`Fill::quote`]）。

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::settings::Address;
use crate::order::pair::Side;
use crate::util::num::{parse_decimal_wei, Cents, WEI};
use crate::util::time::parse_rfc3339;

const ONE: u128 = WEI as u128;
/// 盘口时刻和撮合时刻对不齐的余量：这么近的成交都当作盘口已经反映了。
const SLACK_MS: i64 = 1_500;
/// 撮合时刻最多比上链早这么久；再早就不信编号里的时刻。
const SETTLE_MAX_MS: i64 = 120_000;

/// 一张被吃掉的挂单，折成“以 `price` 买 `side`”。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leg {
    pub side: Side,
    /// 每份多少 wei。
    pub price: u128,
    /// 被吃掉多少份（wei）。
    pub shares: u128,
    pub who: Address,
}

/// 接口里的一条成交记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trade {
    /// 去重用。
    pub id: String,
    /// 同一张吃单的几条记录归成一次扫单：一张单只在刚到的时候吃一次，拆成几笔上链也还是它。
    pub sweep: String,
    /// 撮合时刻：结算编号里带着；没有时用上链时刻。
    pub at: i64,
    /// 上链时刻（接口只写到秒）。
    pub done: i64,
    /// 本机第一次收到的时刻。
    pub seen: i64,
    pub legs: Vec<Leg>,
}

#[derive(Deserialize)]
struct Page<'a> {
    #[serde(default)]
    success: Option<bool>,
    #[serde(borrow, default)]
    data: Option<Vec<Row<'a>>>,
    #[serde(borrow, default)]
    cursor: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row<'a> {
    #[serde(borrow, default)]
    transaction_hash: Cow<'a, str>,
    #[serde(borrow, default)]
    settlement_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    executed_at: Cow<'a, str>,
    #[serde(borrow)]
    taker: Party<'a>,
    #[serde(borrow, default)]
    makers: Vec<Party<'a>>,
}

/// 新旧两套接口的写法不同：旧的写 quoteType 和 outcome，新的写 side 和 positionId。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Party<'a> {
    #[serde(borrow, default)]
    hash: Cow<'a, str>,
    #[serde(borrow, default)]
    signer: Cow<'a, str>,
    #[serde(borrow)]
    amount: Cow<'a, str>,
    #[serde(borrow)]
    price: Cow<'a, str>,
    #[serde(borrow, default)]
    side: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    quote_type: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    position_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    outcome: Option<Named<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Named<'a> {
    #[serde(borrow, default)]
    on_chain_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    position_id: Option<Cow<'a, str>>,
}

impl Party<'_> {
    fn token(&self) -> &str {
        let named = self.outcome.as_ref().and_then(|o| o.on_chain_id.as_deref().or(o.position_id.as_deref()));
        self.position_id.as_deref().or(named).unwrap_or("")
    }

    /// 折成“以什么价买哪一边”；`flip`：这是吃单方，被它吃掉的在对面。
    fn leg(&self, tokens: &[String; 2], flip: bool) -> Option<Leg> {
        let own = if self.token() == tokens[0] {
            Side::Up
        } else if self.token() == tokens[1] {
            Side::Down
        } else {
            return None;
        };
        let word = self.side.as_deref().or(self.quote_type.as_deref())?;
        let buys = if word.eq_ignore_ascii_case("bid") {
            true
        } else if word.eq_ignore_ascii_case("ask") {
            false
        } else {
            return None;
        };
        let (price, shares) = (self.price.parse::<u128>().ok().filter(|p| *p < ONE)?, self.amount.parse::<u128>().ok()?);
        let mut who = [0u8; 20];
        let _ = hex::decode_to_slice(self.signer.strip_prefix("0x").unwrap_or(""), &mut who);
        // 买涨 = 买涨；卖涨 = 以 1 − 价 买跌。被吃掉的一方和吃单方正好相反
        let (side, price) = match (buys, flip) {
            (true, false) => (own, price),
            (false, false) => (own.other(), ONE - price),
            (true, true) => (own.other(), ONE - price),
            (false, true) => (own, price),
        };
        Some(Leg { side, price, shares, who: if flip { [0; 20] } else { who } })
    }
}

/// 结算编号是带时刻的 UUID（第 7 版）：前 48 位是撮合时的毫秒。
fn matched_at(id: &str, done: i64) -> Option<i64> {
    let hex: String = id.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || hex.as_bytes()[12] != b'7' {
        return None;
    }
    let ms = i64::from_str_radix(hex.get(..12)?, 16).ok()?;
    // 上链时刻只写到秒，撮合可以显得晚不到一秒
    (done - SETTLE_MAX_MS..done + 2_000).contains(&ms).then_some(ms)
}

/// 读 `/v1/orders/matches` 或 `/v2/orders/matches` 的一页。`tokens`：涨、跌的代币编号。返回（成交, 下一页）。
pub fn parse_matches(body: &[u8], tokens: &[String; 2], seen: i64) -> Result<(Vec<Trade>, Option<String>), String> {
    let page: Page = serde_json::from_slice(body).map_err(|e| format!("成交记录读不懂（{e}）"))?;
    let Some(rows) = page.data.filter(|_| page.success != Some(false)) else { return Err("成交记录里没有数据".into()) };
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let done = parse_rfc3339(&r.executed_at).ok_or("成交记录的时间读不懂")?;
        let settlement = r.settlement_id.as_deref().unwrap_or("");
        let mut legs: Vec<Leg> = r.makers.iter().map(|m| m.leg(tokens, false)).collect::<Option<_>>().ok_or("成交记录的挂单方读不懂")?;
        if legs.is_empty() {
            // 没有结算记录的成交不列挂单方：从吃单方倒推
            legs.push(r.taker.leg(tokens, true).ok_or("成交记录的吃单方读不懂")?);
        }
        let first = r.makers.first().map_or("", |m| m.hash.as_ref());
        let taker = if r.taker.hash.is_empty() { &r.transaction_hash } else { &r.taker.hash };
        out.push(Trade {
            id: format!("{}:{settlement}:{}:{first}", r.transaction_hash, r.taker.hash),
            sweep: taker.to_string(),
            at: matched_at(settlement, done).unwrap_or(done),
            done,
            seen,
            legs,
        });
    }
    Ok((out, page.cursor.map(|c| c.into_owned()).filter(|c| !c.is_empty())))
}

/// 盘口：两边都折成“买这一边”的价和份数，最好的价在前。买跌的单就是盘口上卖涨的单。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Book {
    /// 交易所写的更新时刻。
    pub at: i64,
    pub seen: i64,
    bids: [Vec<(u128, u128)>; 2],
}

const fn slot(side: Side) -> usize {
    match side {
        Side::Up => 0,
        Side::Down => 1,
    }
}

/// 数字或字符串 → 1e-18 为单位的整数。数字先写回最短的十进制，和原文一样，不带浮点误差。
fn decimal(v: &Value) -> Option<u128> {
    let text = match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    u128::try_from(parse_decimal_wei(&text)?).ok()
}

impl Book {
    /// 还没有任何挂单的盘口。
    pub fn empty(now: i64) -> Book {
        Book { at: now, seen: now, ..Default::default() }
    }

    /// `yes_up`：盘口按“是”标价，“是”是不是涨。
    pub fn parse(v: &Value, yes_up: bool, seen: i64) -> Option<Book> {
        let side = |key: &str, flip: bool| -> Option<Vec<(u128, u128)>> {
            let rows = v.get(key)?.as_array()?;
            let mut out: Vec<(u128, u128)> = rows
                .iter()
                .map(|r| {
                    let (p, n) = (decimal(r.get(0)?)?, decimal(r.get(1)?)?);
                    (p <= ONE).then(|| (if flip { ONE - p } else { p }, n))
                })
                .collect::<Option<_>>()?;
            out.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
            Some(out)
        };
        let (yes, no) = (side("bids", false)?, side("asks", true)?);
        let at = v.get("updateTimestampMs").and_then(Value::as_i64).unwrap_or(0);
        Some(Book { at, seen, bids: if yes_up { [yes, no] } else { [no, yes] } })
    }

    /// 买 `side` 的单，最好的价在前。
    pub fn bids(&self, side: Side) -> &[(u128, u128)] {
        &self.bids[slot(side)]
    }
    /// 这一档上挂着多少。
    pub fn size(&self, side: Side, price: Cents) -> u128 {
        let p = price.wei() as u128;
        self.bids(side).iter().filter(|x| x.0 == p).map(|x| x.1).sum()
    }
    /// 现在就能买到 `side` 的最低价（对面最高的买价折过来）。
    pub fn ask(&self, side: Side) -> Option<u128> {
        self.bids(side.other()).first().map(|x| ONE - x.0)
    }
    /// 对面挂着、和“以 `price` 买 `side`”凑得上 100¢ 的量。
    pub fn facing(&self, side: Side, price: Cents) -> u128 {
        let least = ONE - price.wei() as u128;
        self.bids(side.other()).iter().take_while(|x| x.0 >= least).map(|x| x.1).sum()
    }
    /// 以这个价挂买单会不会马上成交。
    pub fn crosses(&self, side: Side, price: Cents) -> bool {
        self.facing(side, price) > 0
    }
}

/// 一档挂单量的变化：（时刻, 那时的量）。一秒里变几次只留最后一次。
pub type Path = Vec<(i64, u128)>;
/// 对面会撞上来的量的变化：（时刻, 那时的量, 本机收到的时刻）。每次都留：一闪而过的也会和我们成交。
pub type Facing = Vec<(i64, u128, i64)>;

#[derive(Clone, Debug, Default)]
pub struct Tape {
    /// 按撮合时刻排好、去过重。
    pub trades: Vec<Trade>,
    pub book: Option<Book>,
    pub levels: BTreeMap<(Side, Cents), Path>,
    /// 模拟单挂着的那几档，对面撞上来过多少。没撞过的不记。
    pub facing: BTreeMap<(Side, Cents), Facing>,
}

impl Tape {
    /// 并进一批成交，返回其中新的有几条。
    pub fn add(&mut self, mut list: Vec<Trade>) -> usize {
        let known: std::collections::HashSet<&str> = self.trades.iter().map(|t| t.id.as_str()).collect();
        list.retain(|t| !known.contains(t.id.as_str()));
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list.dedup_by(|a, b| a.id == b.id);
        let n = list.len();
        self.trades.append(&mut list);
        self.trades.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
        n
    }

    /// 收到一份盘口：换上，并记下 `prices` 这几档的变化。比手上的旧就不要。
    pub fn show(&mut self, book: Book, prices: &[Cents]) -> bool {
        if self.book.as_ref().is_some_and(|b| book.at < b.at) {
            return false;
        }
        for side in Side::BOTH {
            for price in prices {
                note(self.levels.entry((side, *price)).or_default(), book.at, book.size(side, *price));
            }
        }
        self.book = Some(book);
        true
    }

    /// 按手上最新的盘口，记下对面撞上这一档的量。返回有没有变多。
    pub fn face(&mut self, side: Side, price: Cents) -> bool {
        let Some(b) = &self.book else { return false };
        let size = b.facing(side, price);
        let last = self.facing.get(&(side, price)).and_then(|p| p.last()).map_or(0, |l| l.1);
        if size != last {
            self.facing.entry((side, price)).or_default().push((b.at, size, b.seen));
        }
        size > last
    }

    /// 最近一条成交的上链时刻。
    pub fn newest(&self) -> i64 {
        self.trades.iter().map(|t| t.done).max().unwrap_or(0)
    }
}

fn note(path: &mut Path, at: i64, size: u128) {
    match path.last_mut() {
        Some(last) if last.1 == size => {}
        Some(last) if last.0.div_euclid(1000) == at.div_euclid(1000) => *last = (last.0.max(at), size),
        _ => path.push((at, size)),
    }
}

/// 一张假想的挂单。
#[derive(Clone, Copy, Debug)]
pub struct Rest {
    pub side: Side,
    pub price: Cents,
    pub shares: u128,
    /// 什么时候挂上、什么时候不再可能成交。
    pub live: i64,
    pub off: i64,
    /// 挂上那一刻，同价排在前面的量。
    pub ahead: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    pub at: i64,
    pub seen: i64,
    #[serde(with = "wei_text")]
    pub shares: u128,
    /// 对面的报价撞上来的，不是公开成交里扫到的。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quote: bool,
}

/// 大整数在 JSON 里写成字符串，Python 读回来不丢精度。
pub mod wei_text {
    pub fn serialize<S: serde::Serializer>(x: &u128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&x.to_string())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
        let t: std::borrow::Cow<'de, str> = serde::Deserialize::deserialize(d)?;
        t.parse().map_err(serde::de::Error::custom)
    }
}

/// 一次扫单在这一档、和更深（对吃单方更差）的档上各吃掉多少。
struct Sweep {
    at: i64,
    seen: i64,
    level: u128,
    deeper: u128,
}

fn sweeps(o: &Rest, trades: &[Trade]) -> Vec<Sweep> {
    let price = o.price.wei() as u128;
    let mut out: Vec<Sweep> = vec![];
    let mut index: HashMap<&str, usize> = HashMap::new();
    for t in trades {
        let (mut level, mut deeper) = (0, 0);
        for l in t.legs.iter().filter(|l| l.side == o.side) {
            match l.price.cmp(&price) {
                std::cmp::Ordering::Equal => level += l.shares,
                std::cmp::Ordering::Less => deeper += l.shares,
                std::cmp::Ordering::Greater => {}
            }
        }
        if level + deeper == 0 {
            continue;
        }
        // 时刻取最早的那条
        let i = *index.entry(&t.sweep).or_insert(out.len());
        match out.get_mut(i) {
            Some(s) => (s.level, s.deeper, s.seen) = (s.level + level, s.deeper + deeper, s.seen.max(t.seen)),
            None => out.push(Sweep { at: t.at, seen: t.seen, level, deeper }),
        }
    }
    out
}

/// 回放时一张单的进展。
struct Line<'a> {
    rest: &'a Rest,
    /// 前面还排着多少别人的量。
    ahead: u128,
    left: u128,
    /// 对面撞上来、说明前面已经没人了的时候，原来还排着多少。
    held: u128,
    fills: Vec<Fill>,
    /// 上一次看到的盘口：（时刻, 量）。
    before: (i64, u128),
}

impl Line<'_> {
    fn on(&self, at: i64) -> bool {
        self.rest.live < at && at <= self.rest.off
    }
    fn fill(&mut self, at: i64, seen: i64, shares: u128, quote: bool) {
        if shares > 0 {
            self.left -= shares;
            self.fills.push(Fill { at, seen, shares, quote });
        }
    }
}

/// 按时间发生的事。同一刻先算成交，再看盘口。
enum Event<'a> {
    Sweep(&'a Sweep),
    /// 对面会撞上来的量变成了多少、什么时候收到的。
    Facing(u128, i64),
    /// 我们这一档的量变成了多少。
    Level(u128),
}

/// 回放同一边、同一价的几张单（按挂上的先后）：各在哪些时刻成交多少，最后前面还排着多少。
/// 一笔吃单的量只有一份：先到先得，前一张没吃满，后一张就轮不到。`path` 有值 = 宽松情景。
pub fn replay(orders: &[Rest], trades: &[Trade], facing: &[(i64, u128, i64)], path: Option<&[(i64, u128)]>) -> Vec<(Vec<Fill>, u128)> {
    let Some(first) = orders.first() else { return vec![] };
    let list = sweeps(first, trades);
    // 截至某个时刻，这一档一共被吃掉多少
    let mut sum = 0;
    let eaten: Vec<(i64, u128)> = list
        .iter()
        .map(|s| {
            sum += s.level;
            (s.at, sum)
        })
        .collect();
    let upto = |t: i64| match eaten.partition_point(|x| x.0 <= t) {
        0 => 0,
        i => eaten[i - 1].1,
    };
    let mut events: Vec<(i64, u8, Event)> = list.iter().map(|s| (s.at, 0, Event::Sweep(s))).collect();
    events.extend(facing.iter().map(|(at, size, seen)| (*at, 1, Event::Facing(*size, *seen))));
    for o in orders {
        // 挂上前一刻才停在那里、挂上以后才收到的：从挂上那一刻起就撞上了
        if let Some((_, size, seen)) = facing.iter().take_while(|f| f.0 <= o.live).last().filter(|f| f.1 > 0) {
            events.push((o.live + 1, 1, Event::Facing(*size, *seen)));
        }
    }
    events.extend(path.unwrap_or(&[]).iter().map(|(at, size)| (*at, 2, Event::Level(*size))));
    events.sort_by_key(|e| (e.0, e.1));

    let mut lines: Vec<Line> = orders
        .iter()
        .map(|o| Line { rest: o, ahead: o.ahead, left: o.shares, held: 0, fills: vec![], before: (o.live, o.ahead) })
        .collect();
    // 对面现在挂着多少、其中已经和我们成交掉的；最近一次还挂着是什么时候
    let (mut facing, mut met, mut faced) = (0, 0, i64::MIN);
    for (at, _, e) in events {
        let here = lines.iter_mut().filter(|l| l.on(at));
        match e {
            Event::Sweep(s) => {
                // 对面的单停在这个价时，我们这一档上不可能有别人的单。这时还扫到了，说明是它停下来之前先吃掉的那部分，
                // 只是撮合时刻记得晚一点：要算在原来排着的人头上，不能再给我们一遍
                let early = s.level > 0 && (facing > 0 || at <= faced.saturating_add(SLACK_MS));
                // 这一笔里还没分掉的量：自己前面的单吃掉多少，就少多少
                let mut whole = s.level + s.deeper;
                let mut full = true;
                for l in here {
                    // 前面还排着人的，是那之后才挂上的单：照常算
                    let early = early && l.ahead == 0;
                    let queue = if early { l.held } else { l.ahead };
                    // 扫到了更深的档：这一档别人的量一定已经全部吃完，更深那部分本来会先轮到我们
                    let others = if s.deeper > 0 { queue.min(s.level) } else { queue };
                    let got = if full { whole.saturating_sub(others).min(l.left) } else { 0 };
                    *(if early { &mut l.held } else { &mut l.ahead }) = others.saturating_sub(whole);
                    whole -= got;
                    l.fill(at, s.seen, got, false);
                    full &= l.left == 0;
                }
            }
            Event::Facing(size, seen) => {
                if facing > 0 || size > 0 {
                    faced = at;
                }
                (facing, met) = (size, size.min(met));
                for l in here.filter(|_| size > 0) {
                    // 对面的单能停在这个价，说明我们这一档上已经没有别人了
                    if l.ahead > 0 {
                        (l.held, l.ahead) = (l.ahead, 0);
                    }
                    let got = (size - met).min(l.left);
                    met += got;
                    l.fill(at, seen, got, true);
                }
            }
            Event::Level(size) => {
                for l in here {
                    // 少掉的量里，附近的成交解释不了的，都当作前面的人撤了单
                    let traded = upto(at + SLACK_MS) - upto(l.before.0 - SLACK_MS);
                    l.ahead = l.ahead.saturating_sub(l.before.1.saturating_sub(size).saturating_sub(traded));
                    // 排在前面的不可能比盘口上显示的还多
                    l.ahead = l.ahead.min(size + upto(at + SLACK_MS) - upto(at));
                    l.before = (at, size);
                }
            }
        }
    }
    lines.into_iter().map(|l| (l.fills, l.ahead)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tokens() -> [String; 2] {
        ["111".into(), "222".into()]
    }
    /// 一次扫单：（撮合时刻, [(价, 份数)]），都是买涨的挂单被吃。
    fn sweep(at: i64, legs: &[(u8, u64)]) -> Trade {
        let legs = legs.iter().map(|(p, n)| Leg { side: Side::Up, price: Cents(*p).wei() as u128, shares: *n as u128 * ONE, who: [1; 20] });
        Trade { id: format!("{at}{legs:?}"), sweep: at.to_string(), at, done: at, seen: at + 500, legs: legs.collect() }
    }
    fn rest(price: u8, shares: u64, ahead: u64) -> Rest {
        Rest { side: Side::Up, price: Cents(price), shares: shares as u128 * ONE, live: 1_000, off: 100_000, ahead: ahead as u128 * ONE }
    }
    fn run(o: &Rest, trades: &[Trade], path: Option<&[(i64, u64)]>) -> (Vec<(i64, u64)>, u64) {
        let path: Option<Path> = path.map(|p| p.iter().map(|(t, n)| (*t, *n as u128 * ONE)).collect());
        let (fills, ahead) = replay(&[*o], trades, &[], path.as_deref()).remove(0);
        (fills.iter().map(|f| (f.at, (f.shares / ONE) as u64)).collect(), (ahead / ONE) as u64)
    }

    #[test]
    fn the_queue_ahead_is_eaten_first() {
        let o = rest(48, 40, 100);
        let list = [
            sweep(500, &[(48, 90)]),
            sweep(2_000, &[(48, 70)]),
            sweep(3_000, &[(48, 50)]),
            sweep(4_000, &[(48, 100)]),
            sweep(5_000, &[(48, 9)]),
        ];
        // 挂上之前的不算；70 + 30 吃完前面的，剩下 20 归自己，再来 100 只剩 20 可成交
        assert_eq!(run(&o, &list, None), (vec![(3_000, 20), (4_000, 20)], 0));
        assert_eq!(run(&rest(48, 40, 1_000), &list, None), (vec![], 771));
        // 更好的价被吃和我们无关；撤掉之后的不算
        assert_eq!(run(&o, &[sweep(2_000, &[(49, 500)]), sweep(100_001, &[(47, 500)])], None), (vec![], 100));
        assert_eq!(run(&o, &[sweep(100_000, &[(47, 500)])], None).0, [(100_000, 40)], "正好在撤掉那一刻的算成交");
        assert_eq!(run(&o, &[sweep(1_000, &[(47, 500)])], None).0, [], "正好在挂上那一刻的不算");
    }

    #[test]
    fn sweeping_deeper_levels_fills_the_whole_order() {
        let o = rest(48, 40, 100);
        // 100 份吃完 48¢ 前面的，再往下吃了 15 份 47¢：这 15 份本来会先轮到我们
        assert_eq!(run(&o, &[sweep(2_000, &[(48, 100), (47, 15)])], None), (vec![(2_000, 15)], 0));
        assert_eq!(run(&o, &[sweep(2_000, &[(48, 130), (47, 15)])], None).0, [(2_000, 40)]);
        // 同一笔吃单拆成几条记录，先读到深的那条也一样
        let mut split = vec![sweep(2_000, &[(47, 5)]), sweep(2_000, &[(48, 110)])];
        assert_eq!(run(&o, &split, None).0, [(2_000, 15)]);
        split.reverse();
        assert_eq!(run(&o, &split, None).0, [(2_000, 15)]);
        // 盘口上我们这一档没人、直接吃了更深的
        assert_eq!(run(&rest(48, 40, 0), &[sweep(2_000, &[(46, 7)]), sweep(3_000, &[(46, 70)])], None).0, [(2_000, 7), (3_000, 33)]);
    }

    #[test]
    fn orders_at_one_price_share_each_sweep() {
        // 先后两张都在 48¢：一笔吃单的量先给第一张，剩下的才轮到第二张
        let (a, b) = (rest(48, 18, 10), Rest { live: 1_500, ..rest(48, 13, 10) });
        let go = |list: &[Trade], path: Option<&[(i64, u128)]>| -> Vec<Vec<u64>> {
            replay(&[a, b], list, &[], path).iter().map(|x| x.0.iter().map(|f| (f.shares / ONE) as u64).collect()).collect()
        };
        // 吃了 30 份：前面别人的 10，第一张 18，第二张只剩 2
        assert_eq!(go(&[sweep(2_000, &[(48, 30)])], None), [vec![18], vec![2]]);
        // 扫穿到 47¢ 再吃 15 份：不能两张各算一遍
        assert_eq!(go(&[sweep(2_000, &[(48, 10), (47, 15)])], None), [vec![15], vec![]]);
        assert_eq!(go(&[sweep(2_000, &[(48, 10), (47, 15)]), sweep(3_000, &[(48, 9)])], None), [vec![15, 3], vec![6]]);
        // 第二张挂上之前的成交只归第一张
        assert_eq!(go(&[sweep(1_200, &[(48, 14)]), sweep(2_000, &[(48, 14)])], None), [vec![4, 14], vec![]]);
        // 第一张吃掉的那部分，本来是别人的量：第二张前面还剩这么多没被吃掉
        let behind = Rest { ahead: 25 * ONE, ..b };
        let got = replay(&[a, behind], &[sweep(2_000, &[(48, 28)])], &[], None);
        assert_eq!((got[0].1, got[1].1), (0, 15 * ONE), "28 份里 10 份给了前面的别人、18 份给了第一张");
        // 扫穿了，但更深的量不够第一张吃：这一档还剩别人的一点
        let got = replay(&[a, behind], &[sweep(2_000, &[(48, 25), (47, 6)])], &[], None);
        assert_eq!((got[0].1, got[1].1, got[1].0.len()), (0, 12 * ONE, 0));
        // 前一张没满，后一张就算前面的量少也轮不到
        let late = Rest { ahead: 0, live: 1_500, ..b };
        let got = replay(&[rest(48, 18, 100), late], &[sweep(2_000, &[(48, 50)])], &[], None);
        assert!(got[0].0.is_empty() && got[1].0.is_empty());
        // 宽松情景也一样：别人的 5 份先被吃掉，更深的 12 份两张合起来只分一次
        let all: u64 = go(&[sweep(2_000, &[(48, 5), (46, 12)])], Some(&[(1_900, 5 * ONE)])).concat().iter().sum();
        assert_eq!(all, 12);
    }

    #[test]
    fn a_quote_from_the_other_side_would_have_met_us() {
        // 我们挂着买涨 51¢；对面挂出买跌 49¢，公开成交里什么都没有
        let o = rest(51, 40, 25);
        let go = |orders: &[Rest], trades: &[Trade], facing: &[(i64, u64)], path: Option<&[(i64, u128)]>| -> Vec<Vec<(i64, u64, bool)>> {
            let facing: Vec<(i64, u128, i64)> = facing.iter().map(|(t, n)| (*t, *n as u128 * ONE, t + 80)).collect();
            let out = replay(orders, trades, &facing, path);
            out.iter().map(|x| x.0.iter().map(|f| (f.at, (f.shares / ONE) as u64, f.quote)).collect()).collect()
        };
        assert_eq!(go(&[o], &[], &[(2_000, 30)], None), [[(2_000, 30, true)]], "能停在这个价，说明排在前面的都不在了");
        assert_eq!(go(&[o], &[], &[(2_000, 30)], Some(&[(2_000, 0)])), [[(2_000, 30, true)]], "两种情景一样");
        // 同一批量只成交一次：加到 35 只多 5；撤到 10 再加到 30，新来的只有 20
        assert_eq!(go(&[o], &[], &[(2_000, 30), (3_000, 35)], None), [[(2_000, 30, true), (3_000, 5, true)]]);
        assert_eq!(go(&[o], &[], &[(2_000, 12), (3_000, 10), (4_000, 30)], None), [[(2_000, 12, true), (4_000, 20, true)]]);
        // 挂上之前、撤掉之后的不算；吃满了就停
        assert_eq!(go(&[o], &[], &[(900, 30), (950, 0), (2_000, 90), (100_500, 200)], None), [[(2_000, 40, true)]]);
        // 对面的单先吃掉别人的 25 份（公开成交里有），剩下的才停在盘口上撞我们
        let ate = [sweep(2_000, &[(51, 25)])];
        assert_eq!(go(&[o], &ate, &[(2_000, 12)], None), [[(2_000, 12, true)]]);
        // 两张自己的单在同一档：先到先得
        let later = Rest { live: 1_500, ..rest(51, 10, 0) };
        assert_eq!(go(&[rest(51, 20, 0), later], &[], &[(2_000, 26)], None), [vec![(2_000, 20, true)], vec![(2_000, 6, true)]]);
        // 撞过以后前面就没人了：过一会儿再扫过来的先轮到我们
        assert_eq!(go(&[o], &[sweep(4_100, &[(51, 4)])], &[(2_000, 1), (2_500, 0)], None), [[(2_000, 1, true), (4_100, 4, false)]]);
        // 挂上前一刻才停在那里、挂上以后才收到的：从挂上那一刻起算；又撤走了的不算
        assert_eq!(go(&[o], &[], &[(990, 15)], None), [[(1_001, 15, true)]]);
        assert_eq!(go(&[o], &[], &[(980, 15), (990, 0)], None), [vec![]]);
    }

    #[test]
    fn a_taker_that_eats_the_queue_and_then_rests_counts_once() {
        // 买跌 49¢ × 37 到了：先吃掉排在我们前面的 25 份买涨 51¢，剩下 12 份停在盘口上。轮到我们的只有 12 份。
        // 成交的时刻和盘口的时刻不是一个钟写的，差几毫秒、谁先谁后都不能多算
        let o = rest(51, 40, 25);
        for late in [-1_500, -300, -1, 0, 1, 3, 300, 1_400] {
            for path in [None, Some(vec![(2_000, 0u128)])] {
                let got = replay(&[o], &[sweep(2_000 + late, &[(51, 25)])], &[(2_000, 12 * ONE, 2_050)], path.as_deref());
                let sum: u128 = got[0].0.iter().map(|f| f.shares).sum();
                assert_eq!(sum, 12 * ONE, "成交记晚了 {late} 毫秒：{:?}", got[0].0);
                // 停了 200 毫秒就被别人吃掉的也一样
                let gone = [(2_000, 12 * ONE, 2_050), (2_200, 0, 2_250)];
                let got = replay(&[o], &[sweep(2_000 + late, &[(51, 25)])], &gone, path.as_deref());
                assert_eq!(got[0].0.iter().map(|f| f.shares).sum::<u128>(), 12 * ONE, "{late}");
            }
        }
        // 前面本来就没人：吃的是排在我们后面的，那 25 份该先轮到我们
        let first = rest(51, 40, 0);
        for late in [-1, 0, 5] {
            let got = replay(&[first], &[sweep(2_000 + late, &[(51, 25)])], &[(2_000, 12 * ONE, 2_050)], None);
            assert_eq!(got[0].0.iter().map(|f| f.shares).sum::<u128>(), 37 * ONE, "{late}");
        }
        // 对面走了以后才挂上的单，前面又有别人排着：照常排队，不能当成前面没人
        let later = Rest { live: 2_400, ..rest(51, 40, 30) };
        let gone = [(2_000, 12 * ONE, 2_050), (2_200, 0, 2_250)];
        let got = replay(&[o, later], &[sweep(3_000, &[(51, 8)])], &gone, None);
        assert_eq!((got[1].0.len(), got[1].1), (0, 22 * ONE));
        // 对面停着的时候有人往更深处卖：真实的单先碰到我们
        let got = replay(&[o], &[sweep(9_000, &[(50, 9)])], &[(2_000, 12 * ONE, 2_050)], None);
        assert_eq!(got[0].0.iter().map(|f| (f.shares / ONE) as u64).collect::<Vec<_>>(), [12, 9]);
    }

    #[test]
    fn a_taker_settled_in_pieces_is_one_sweep() {
        // 测试网真实的样子（2026-12-24）：一张吃单在同一毫秒拆成两笔上链，更深的那笔排在前面
        let row = |tx: &str, settlement: &str, cents: u64, shares: &str| {
            json!({"amountFilled": shares, "executedAt": "2026-12-24T03:14:21.000Z", "marketId": 5, "priceExecuted": "1", "settlementId": settlement, "transactionHash": tx,
                   "makers": [{"amount": shares, "fee": "0", "hash": format!("0xm{cents}"), "positionId": "111", "price": format!("{cents}0000000000000000"), "side": "BID", "signer": "0x2cce9014b491FA1E231d05227C11813fDdC77208"}],
                   "taker": {"amount": shares, "fee": "1", "hash": "0x3a0d", "positionId": "222", "price": format!("{}0000000000000000", 100 - cents), "side": "BID", "signer": "0xD6F3DfeA85866118880705cCCC30e61F4882C0E9"}})
        };
        let body = json!({"success": true, "cursor": null, "data": [
            row("0x01", "01a2a60a-e0fe-7af1-a6ab-52f09b9d79b4", 47, "15000000000000000000"),
            row("0x02", "01a2a60a-e0fe-7af1-a6ab-52e334910487", 48, "100000000000000000000")]});
        let list = parse_matches(body.to_string().as_bytes(), &tokens(), 9).unwrap().0;
        assert!(list[0].id != list[1].id && list[0].sweep == list[1].sweep && list[0].at == list[1].at);
        let mut tape = Tape::default();
        tape.add(list);
        assert_eq!(tape.trades[0].legs[0].price, 47 * ONE / 100, "编号小的排在前面，正好是更深的那笔");
        // 前面 100 份、扫过 100 份 48¢ 和 15 份 47¢：轮到我们的只有 15 份，不是 15 + 25
        let o = Rest { live: tape.trades[0].at - 1_000, off: tape.trades[0].at + 1_000, ..rest(48, 40, 100) };
        assert_eq!(run(&o, &tape.trades, None).0.iter().map(|f| f.1).collect::<Vec<_>>(), [15]);
    }

    #[test]
    fn cancellations_ahead_count_only_in_the_loose_case() {
        let o = rest(48, 40, 100);
        let late = [sweep(50_000, &[(48, 30)])];
        // 盘口从 100 掉到 10，中间没有成交：前面的人撤了 90
        assert_eq!(run(&o, &late, Some(&[(20_000, 10)])), (vec![(50_000, 20)], 0));
        assert_eq!(run(&o, &late, None), (vec![], 70));
        // 掉下去的量是成交造成的：不能再当成撤单扣一次
        let ate = [sweep(20_300, &[(48, 60)]), sweep(50_000, &[(48, 50)])];
        assert_eq!(run(&o, &ate, Some(&[(20_000, 40)])), (vec![(50_000, 10)], 0), "成交时刻比盘口晚了 0.3 秒也对得上");
        assert_eq!(run(&o, &ate, None), (vec![(50_000, 10)], 0));
        // 后来又有人排进来：在我们后面，不影响
        assert_eq!(run(&o, &late, Some(&[(20_000, 500)])), (vec![], 70));
        // 先少后多：少的那次已经让出位置
        assert_eq!(run(&o, &late, Some(&[(20_000, 0), (30_000, 900)])).0, [(50_000, 30)]);
    }

    #[test]
    fn loose_never_fills_less_than_strict() {
        // 随机造几百种盘口和成交，宽松的成交量都不少于保守的，两种都不超过挂单量和扫过的总量
        let mut x = 88_172_645_463_325_252u64;
        let mut roll = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..500 {
            let mut trades = vec![];
            let (mut at, mut path, mut size) = (1_000i64, vec![], roll(400));
            let o = rest(48, 40, size);
            for _ in 0..roll(20) {
                at += 1 + roll(6_000) as i64;
                match roll(3) {
                    0 => {
                        let n = roll(size + 1);
                        trades.push(sweep(at, &[(48, n)]));
                        size -= n;
                    }
                    1 => size -= roll(size + 1),
                    _ => size += roll(200),
                }
                path.push((at + roll(900) as i64, size));
            }
            path.sort();
            let (strict, loose) = (run(&o, &trades, None).0, run(&o, &trades, Some(&path)).0);
            let sum = |f: &[(i64, u64)]| f.iter().map(|x| x.1).sum::<u64>();
            assert!(sum(&strict) <= sum(&loose) && sum(&loose) <= 40, "{strict:?} {loose:?}");
            let all: u128 = trades.iter().flat_map(|t| &t.legs).map(|l| l.shares / ONE).sum();
            assert!(sum(&loose) as u128 <= all);
        }
    }

    #[test]
    fn both_protocols_read_the_same() {
        // 真实接口（2026-12-24 公开测试网）的写法，换成短编号
        let v2 = json!({"success": true, "cursor": "abc", "data": [{
            "amountFilled": "6000000000000000000", "executedAt": "2026-12-22T06:51:07.000Z", "marketId": 5, "priceExecuted": "370000000000000000",
            "settlementId": "01a29c84-9db6-7151-88c2-d4310c56b8da", "transactionHash": "0xaa",
            "taker": {"amount": "6000000000000000000", "fee": "1", "hash": "0xt", "positionId": "111", "price": "370000000000000000", "side": "BID", "signer": "0xD6F3DfeA85866118880705cCCC30e61F4882C0E9"},
            "makers": [
                {"amount": "2000000000000000000", "fee": "0", "hash": "0xm", "positionId": "222", "price": "620000000000000000", "side": "BID", "signer": "0x2cce9014b491FA1E231d05227C11813fDdC77208"},
                {"amount": "4000000000000000000", "fee": "0", "hash": "0xn", "positionId": "111", "price": "370000000000000000", "side": "ASK", "signer": "0x2cce9014b491FA1E231d05227C11813fDdC77208"}]}]});
        let (list, next) = parse_matches(v2.to_string().as_bytes(), &tokens(), 9).unwrap();
        assert_eq!((list.len(), next.as_deref()), (1, Some("abc")));
        let t = &list[0];
        assert_eq!(t.done - t.at, 450, "撮合时刻从结算编号里读");
        assert!(t.legs.iter().all(|l| l.side == Side::Down), "卖涨 37¢ 就是买跌 63¢");
        assert_eq!(t.legs.iter().map(|l| (l.price / 10u128.pow(16), l.shares / ONE)).collect::<Vec<_>>(), [(62, 2), (63, 4)]);
        assert_eq!(t.legs[0].who[..2], [0x2c, 0xce]);
        let party = |kind: &str, token: &str, price: &str, amount: &str| {
            json!({"quoteType": kind, "amount": amount, "price": price, "signer": "0x2cce9014b491FA1E231d05227C11813fDdC77208", "hash": "0xm",
                   "outcome": {"name": "x", "indexSet": 1, "onChainId": token}, "fee": {"amount": "1", "type": "SHARES"}})
        };
        let row = |makers: Value| {
            json!({"success": true, "data": [{"market": {"id": 5, "description": "很长"}, "taker": party("Bid", "111", "520000000000000000", "7"), "makers": makers,
                   "amountFilled": "7", "priceExecuted": "1", "transactionHash": "0xbb", "settlementId": null, "executedAt": "2026-12-24T02:01:25.000Z"}]})
            .to_string()
        };
        let read = |body: String| parse_matches(body.as_bytes(), &tokens(), 9).map(|x| x.0);
        let a = read(row(json!([party("Bid", "222", "480000000000000000", "7")]))).unwrap();
        assert_eq!((a[0].at, a[0].done), (a[0].done, 1_798_077_685_000), "没有结算编号就用上链时刻");
        // 不列挂单方的：从吃单方倒推，除了是谁，其余一样
        let b = read(row(json!([]))).unwrap();
        assert_eq!((b[0].legs[0].side, b[0].legs[0].price, b[0].legs[0].shares), (a[0].legs[0].side, a[0].legs[0].price, 7));
        assert!(read(row(json!([party("Bid", "333", "1", "7")]))).is_err(), "不认识的代币不能当没看见");
        assert!(read("{}".into()).is_err() && read("{\"success\":false,\"data\":[]}".into()).is_err());
    }

    #[test]
    fn the_book_is_seen_from_both_sides() {
        let v = json!({"updateTimestampMs": 5, "asks": [[0.52, 30192.26], [0.53, "7"]], "bids": [["0.48", 100], [0.47, 0.1]]});
        let b = Book::parse(&v, true, 9).unwrap();
        assert_eq!((b.size(Side::Up, Cents(48)), b.size(Side::Down, Cents(48))), (100 * ONE, 30_192_260_000_000_000_000_000));
        assert_eq!((b.size(Side::Down, Cents(47)), b.size(Side::Up, Cents(46))), (7 * ONE, 0));
        assert_eq!((b.ask(Side::Up), b.ask(Side::Down)), (Some(52 * ONE / 100), Some(52 * ONE / 100)));
        assert!(!b.crosses(Side::Up, Cents(51)) && b.crosses(Side::Up, Cents(52)));
        assert_eq!((b.facing(Side::Up, Cents(51)), b.facing(Side::Up, Cents(53))), (0, 30_199_260_000_000_000_000_000));
        // “是”是跌的市场：左右对调
        let c = Book::parse(&v, false, 9).unwrap();
        assert_eq!((c.size(Side::Down, Cents(48)), c.size(Side::Up, Cents(47))), (100 * ONE, 7 * ONE));
        // 一边没单
        let one = Book::parse(&json!({"asks": [], "bids": [[0.5, 1]]}), true, 9).unwrap();
        assert!(one.ask(Side::Up).is_none() && !one.crosses(Side::Up, Cents(99)) && one.crosses(Side::Down, Cents(50)));
        assert!(
            Book::parse(&json!({"asks": []}), true, 9).is_none() && Book::parse(&json!({"asks": [[2, 1]], "bids": []}), true, 9).is_none()
        );
    }

    #[test]
    fn tapes_drop_repeats_and_stale_books() {
        let mut t = Tape::default();
        assert_eq!(t.add(vec![sweep(5, &[(48, 1)]), sweep(3, &[(48, 1)]), sweep(5, &[(48, 1)])]), 2);
        assert_eq!(t.add(vec![sweep(3, &[(48, 1)]), sweep(4, &[(48, 1)])]), 1);
        assert_eq!(t.trades.iter().map(|x| x.at).collect::<Vec<_>>(), [3, 4, 5]);
        let book = |at: i64, n: i64| Book::parse(&json!({"updateTimestampMs": at, "asks": [], "bids": [[0.48, n]]}), true, at).unwrap();
        for (at, n, taken) in [(1_000, 5, true), (1_200, 6, true), (900, 9, false), (2_500, 6, true), (3_000, 7, true)] {
            assert_eq!(t.show(book(at, n), &[Cents(48)]), taken);
        }
        assert_eq!(t.levels[&(Side::Up, Cents(48))], [(1_200, 6 * ONE), (3_000, 7 * ONE)]);
        assert_eq!(t.levels[&(Side::Down, Cents(48))], [(1_000, 0)]);
    }
}
