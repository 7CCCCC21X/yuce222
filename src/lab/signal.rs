//! 信号：两条均线的偏离 D、反向参考价 Q、B 组和 C 组怎么选边。只用决策那一刻已经收到的数据。
//!
//! 这里的浮点数只用来判断方向，不参与任何金额计算。

use std::collections::VecDeque;

use serde::Serialize;

use super::settings::{Address, Rules};
use super::tape::Trade;
use crate::order::pair::Side;
use crate::util::num::{decimal_text, Cents, CENT_WEI};

/// 快线、慢线的半衰期（秒）。
pub const FAST_S: i32 = 15;
pub const SLOW_S: i32 = 450;
/// 先喂够这么多秒才用：慢线 10 个半衰期，起点的影响只剩千分之一。
pub const WARM_S: i64 = 10 * SLOW_S as i64;
/// 顺便记下过去这么多秒的涨跌。
const MOVE_S: i64 = 300;
/// B 组估价落在这些价、又不在可挂的价里时，只记录。
const WATCHED: [u8; 4] = [50, 51, 52, 53];

/// 每秒的权重：α = 1 − 2^(−1/h)。
fn alpha(half_life: i32) -> f64 {
    1.0 - 2f64.powf(-1.0 / half_life as f64)
}

/// 用币安 BTCUSDT 现货的 1 秒收盘价喂的两条均线。价格单位 1e-8。
#[derive(Clone, Default)]
pub struct Averages {
    fast: f64,
    slow: f64,
    count: i64,
    /// 最后一根已收盘的秒（UTC 秒）。
    last: i64,
    recent: VecDeque<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Reading {
    /// 偏离，单位 bp（0.01%）。
    pub d: f64,
    pub fast: f64,
    pub slow: f64,
    pub close: f64,
    /// 用到哪一秒的收盘价。
    pub second: i64,
    /// 过去 300 秒的涨跌（bp）；还不够 300 秒时没有。
    pub move300: Option<f64>,
}

impl Averages {
    /// 下一根要的是哪一秒；还没开始时返回 0。
    pub fn next(&self) -> i64 {
        if self.count == 0 {
            0
        } else {
            self.last + 1
        }
    }
    pub fn count(&self) -> i64 {
        self.count
    }

    /// 喂一根：必须正好接在上一根后面。重复的、更早的不算（返回假）；中间缺了的由调用方先补上。
    pub fn push(&mut self, second: i64, close: i64) -> bool {
        if close <= 0 || self.count > 0 && second != self.last + 1 {
            return false;
        }
        let price = close as f64 / 1e8;
        if self.count == 0 {
            (self.fast, self.slow) = (price, price);
        } else {
            self.fast += alpha(FAST_S) * (price - self.fast);
            self.slow += alpha(SLOW_S) * (price - self.slow);
        }
        (self.last, self.count) = (second, self.count + 1);
        self.recent.push_back(close);
        if self.recent.len() as i64 > MOVE_S + 1 {
            self.recent.pop_front();
        }
        true
    }

    /// 现在的偏离；还没热好时返回 None。
    pub fn read(&self) -> Option<Reading> {
        if self.count < WARM_S {
            return None;
        }
        let close = *self.recent.back()?;
        let old = self.recent.front().filter(|_| self.recent.len() as i64 == MOVE_S + 1);
        Some(Reading {
            d: 10_000.0 * (self.fast / self.slow - 1.0),
            fast: self.fast,
            slow: self.slow,
            close: close as f64 / 1e8,
            second: self.last,
            move300: old.map(|o| 10_000.0 * (close as f64 / *o as f64 - 1.0)),
        })
    }
}

/// 反向参考价：某一边最近一次成交的挂单价。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quote {
    /// 每份多少 wei。
    pub price: u128,
    pub at: i64,
    pub seen: i64,
}

/// `side` 这一边最近一次“买”的成交价：别的挂单方买这一边的价，或者卖另一边的价折过来（100¢ − 卖价）。
/// 只看 `by` 之前已经收到、而且在最近 `quote_s` 秒里撮合的；自己的单不算。同一刻扫了几档时，取最后吃到的那一档。
pub fn last_bid(trades: &[Trade], side: Side, by: i64, quote_s: i64, own: &[Address]) -> Option<Quote> {
    trades
        .iter()
        .filter(|t| t.seen <= by && t.at <= by && t.at > by - quote_s * 1000)
        .flat_map(|t| t.legs.iter().filter(|l| l.side == side && !own.contains(&l.who)).map(move |l| (t, l)))
        .max_by(|(a, x), (b, y)| a.at.cmp(&b.at).then(y.price.cmp(&x.price)))
        .map(|(t, l)| Quote { price: l.price, at: t.at, seen: t.seen })
}

/// 选边的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    /// 挂这一边、这个价。
    Go(Side, Cents),
    /// 估出来的价不在可挂的范围里：只记下来。
    Watch(Side, Cents),
    No(String),
}

/// 逆势那一边：低于慢线猜涨，高于慢线猜跌。
pub fn against(d: f64) -> Option<Side> {
    (d != 0.0).then_some(if d < 0.0 { Side::Up } else { Side::Down })
}

/// B 组：逆势选边，买价 P = 合计 − Q。
pub fn lead(r: Option<&Reading>, q: Option<&Quote>, rules: &Rules) -> Pick {
    let Some(r) = r else { return Pick::No("没有可用的均线".into()) };
    let Some(side) = against(r.d) else { return Pick::No("偏离正好是 0，不选边".into()) };
    let Some(q) = q else {
        return Pick::No(format!("缺参考价 Q（近 {} 秒没有{}的成交）", rules.quote_s, side.other().word()));
    };
    let p = rules.pair as i128 * CENT_WEI - q.price as i128;
    if p <= 0 || p % CENT_WEI != 0 || p > 99 * CENT_WEI {
        return Pick::No(format!("参考价算不出整分的买价（Q {}¢）", decimal_text(q.price as i128 * 100)));
    }
    let price = Cents((p / CENT_WEI) as u8);
    if rules.lead.contains(&price) {
        Pick::Go(side, price)
    } else if WATCHED.contains(&price.0) {
        Pick::Watch(side, price)
    } else {
        Pick::No(format!("估价不在可挂的价里（{price}¢）"))
    }
}

/// C 组：偏离在范围里时顺势，固定价。
pub fn trend(r: Option<&Reading>, rules: &Rules) -> Pick {
    let Some(r) = r else { return Pick::No("没有可用的均线".into()) };
    let (low, high) = rules.trend_bp;
    if r.d.abs() < low as f64 || r.d.abs() > high as f64 {
        return Pick::No(format!("偏离不在 {low}～{high} bp 之间（{:.1} bp）", r.d));
    }
    match against(r.d) {
        Some(side) => Pick::Go(side.other(), rules.trend),
        None => Pick::No("偏离正好是 0，不选边".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::settings::LabSettings;
    use super::super::tape::Leg;
    use super::*;
    use crate::config::Env;

    fn rules() -> Rules {
        LabSettings::from_env(&Env::new(), std::path::Path::new("d"), false).unwrap().rules
    }
    fn at(d: f64) -> Reading {
        Reading { d, fast: 0.0, slow: 0.0, close: 0.0, second: 0, move300: None }
    }
    fn trade(at: i64, seen: i64, legs: &[(Side, u8, u8)]) -> Trade {
        let legs =
            legs.iter().map(|(side, cents, who)| Leg { side: *side, price: Cents(*cents).wei() as u128, shares: 1, who: [*who; 20] });
        Trade { id: String::new(), sweep: String::new(), at, done: at, seen, legs: legs.collect() }
    }

    #[test]
    fn half_lives() {
        // 价格跳一下之后，过一个半衰期正好走完一半
        for (h, fast) in [(FAST_S, true), (SLOW_S, false)] {
            let mut a = Averages::default();
            for s in 0..1000 {
                a.push(s, 100_00000000);
            }
            for s in 0..h as i64 {
                assert!(a.push(1000 + s, 110_00000000));
            }
            let now = if fast { a.fast } else { a.slow };
            assert!((now - 105.0).abs() < 1e-9, "{h}：{now}");
        }
    }

    #[test]
    fn prices_must_follow_each_other() {
        let mut a = Averages::default();
        assert_eq!(a.next(), 0);
        assert!(a.push(50, 7) && !a.push(50, 7) && !a.push(52, 7) && !a.push(51, 0) && a.push(51, 7));
        assert_eq!((a.next(), a.count()), (52, 2));
        assert!(a.read().is_none(), "没热好不给数");
        for s in 52..50 + WARM_S {
            a.push(s, 7);
        }
        let r = a.read().unwrap();
        assert_eq!((r.d, r.second, r.move300), (0.0, 49 + WARM_S, Some(0.0)));
        a.push(50 + WARM_S, 8);
        assert!(a.read().unwrap().d > 0.0, "涨了：快线在慢线上面");
        assert!((a.read().unwrap().move300.unwrap() - 10_000.0 / 7.0).abs() < 1e-9);
    }

    #[test]
    fn b_goes_against_the_move() {
        let (r, q) = (rules(), |c: u8| Some(Quote { price: Cents(c).wei() as u128, at: 0, seen: 0 }));
        let ask = |d: f64, c: u8| lead(Some(&at(d)), q(c).as_ref(), &r);
        assert_eq!(ask(-3.0, 49), Pick::Go(Side::Up, Cents(50)));
        assert_eq!(ask(3.0, 48), Pick::Go(Side::Down, Cents(51)));
        assert_eq!((ask(3.0, 47), ask(3.0, 46)), (Pick::Watch(Side::Down, Cents(52)), Pick::Watch(Side::Down, Cents(53))));
        assert!(matches!(ask(3.0, 45), Pick::No(_)) && matches!(ask(3.0, 50), Pick::No(_)));
        assert!(matches!(ask(0.0, 49), Pick::No(w) if w.contains("正好是 0")));
        assert!(matches!(lead(Some(&at(-1.0)), None, &r), Pick::No(w) if w.contains("跌的成交")));
        assert!(matches!(lead(None, q(49).as_ref(), &r), Pick::No(_)));
        let odd = Quote { price: 495_000_000_000_000_000, at: 0, seen: 0 };
        assert!(matches!(lead(Some(&at(-1.0)), Some(&odd), &r), Pick::No(w) if w.contains("整分") && w.contains("49.5¢")));
    }

    #[test]
    fn c_follows_the_move_inside_its_range() {
        let r = rules();
        assert_eq!(trend(Some(&at(5.0)), &r), Pick::Go(Side::Up, Cents(47)));
        assert_eq!(trend(Some(&at(-25.0)), &r), Pick::Go(Side::Down, Cents(47)));
        for d in [4.99, -4.99, 25.01, 0.0] {
            assert!(matches!(trend(Some(&at(d)), &r), Pick::No(_)), "{d}");
        }
    }

    #[test]
    fn reference_price_uses_only_what_was_known() {
        let (up, down) = (Side::Up, Side::Down);
        let list = [
            trade(10_000, 10_500, &[(down, 49, 1)]),
            trade(20_000, 20_500, &[(down, 47, 2), (down, 48, 2), (up, 50, 3)]),
            trade(30_000, 36_000, &[(down, 46, 3)]),
            trade(40_000, 40_100, &[(down, 45, 9)]),
        ];
        let q = |by: i64| last_bid(&list, down, by, 120, &[[9; 20]]).map(|q| q.price / CENT_WEI as u128);
        assert_eq!((q(10_400), q(10_500)), (None, Some(49)));
        assert_eq!(q(21_000), Some(47), "一次扫了两档，取最后吃到的");
        assert_eq!(q(35_000), Some(47), "撮合了但还没收到的不能用");
        assert_eq!(q(36_000), Some(46));
        assert_eq!(q(50_000), Some(46), "自己的单不算");
        assert_eq!((q(149_999), q(150_000)), (Some(46), None), "超过 120 秒的不算");
        assert_eq!(last_bid(&list, up, 50_000, 120, &[]).unwrap().price, Cents(50).wei() as u128);
    }
}
