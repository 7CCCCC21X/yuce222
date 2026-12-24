//! 一组一种情景的成绩单。口径照方案第 11 页；各组独立，不合计。

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};

use super::world::{Holding, Order};
use crate::order::pair::Outcome;
use crate::util::num::{decimal_text, Cents, Shares, Usd};
use crate::util::time::beijing_day;

/// 方案要求至少记录这么多天。
pub const DAYS: usize = 14;

/// 一场在一个小世界里的结果，统计要用的都在这里。
#[derive(Clone, Debug, PartialEq)]
pub struct Sum {
    pub start: i64,
    /// 这一场什么时候结束：涨跌从这时起就定了，不再占风险。
    pub over: i64,
    pub outcome: Outcome,
    pub holding: Holding,
    /// 挂出多少份；没挂过是 0。
    pub placed: Shares,
    /// 撤单发出之后才成交的份数、笔数。
    pub late: Shares,
    pub late_fills: u32,
    /// 其中对面的报价撞上来的份数（公开成交里没有）。
    pub quoted: Shares,
    pub rebate: f64,
    /// 每次成交之后没配上对的：（时刻, 成本, 份数）。
    pub steps: Vec<(i64, Usd, Shares)>,
}

impl Sum {
    pub fn of(start: i64, over: i64, outcome: Outcome, orders: &[Order], rebate: f64) -> Sum {
        let mut fills: Vec<_> = orders.iter().flat_map(|o| o.fills.iter().map(move |f| (f.at, o, Shares(f.shares)))).collect();
        fills.sort_by_key(|x| x.0);
        let mut h = Holding::default();
        let steps = fills
            .into_iter()
            .map(|(at, o, n)| {
                h.add(o.side, Cents(o.price), n);
                let (shares, usd) = h.unpaired();
                (at, usd, shares)
            })
            .collect();
        let late = |o: &&Order| o.fills.iter().filter(|f| o.pulled > 0 && f.at > o.pulled).count() as u32;
        Sum {
            start,
            over,
            outcome,
            holding: h,
            placed: orders.iter().map(|o| Shares(o.shares)).sum(),
            late: orders.iter().map(Order::late).sum(),
            late_fills: orders.iter().map(|o| late(&o)).sum(),
            quoted: Shares(orders.iter().flat_map(|o| &o.fills).filter(|f| f.quote).map(|f| f.shares).sum()),
            rebate,
            steps,
        }
    }

    /// 写成一行文本存进账本：时刻:成本:份数，分号隔开。
    pub fn steps_text(&self) -> String {
        self.steps.iter().map(|(at, usd, n)| format!("{at}:{}:{n}", decimal_text(usd.0))).collect::<Vec<_>>().join(";")
    }
    pub fn read_steps(text: &str) -> Option<Vec<(i64, Usd, Shares)>> {
        let one = |t: &str| {
            let mut p = t.split(':');
            Some((p.next()?.parse().ok()?, Usd::parse(p.next()?)?, Shares::parse(p.next()?)?))
        };
        text.split(';').filter(|t| !t.is_empty()).map(one).collect()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Day {
    pub day: String,
    pub pnl: String,
    pub rounds: u32,
    pub filled: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Score {
    /// 挂过单的场次、有成交的场次、两侧都成交的、只成交一侧的。
    pub placed: u32,
    pub filled: u32,
    pub both: u32,
    pub single: u32,
    pub wins: u32,
    pub losses: u32,
    /// 平局的场次（有成交的）。
    pub ties: u32,
    pub shares_placed: String,
    pub shares_filled: String,
    /// 成交份数 ÷ 挂出份数（%）。
    pub fill_rate: f64,
    pub cost: String,
    /// 结算毛利。
    pub pnl: String,
    /// 可配对份额（%）、配对毛利、剩余方向仓的毛利。
    pub paired_share: f64,
    pub paired_pnl: String,
    pub rest_pnl: String,
    /// 最差、最好的一场：（毛利, 开场时刻）。
    pub worst: Option<(String, i64)>,
    pub best: Option<(String, i64)>,
    /// 最大回撤，和它占累计买入的比例（%）。
    pub drawdown: String,
    pub drawdown_rate: f64,
    /// 同一时刻没配上对的仓位最多压了多少钱、最多多少份。
    pub unpaired_usd: String,
    pub unpaired_shares: String,
    /// 撤单发出之后才成交的份数、笔数。
    pub late_shares: String,
    pub late_fills: u32,
    /// 对面的报价撞上来的份数，已经算在成交里。
    pub quoted_shares: String,
    pub best_day: Option<Day>,
    /// 去掉最好的一天之后。
    pub without_best: String,
    /// 返佣预估，单列，不在毛利里。
    pub rebate: f64,
    pub days: Vec<Day>,
    /// 累计毛利的走势（按天）。
    pub curve: Vec<(String, f64)>,
}

fn text(u: Usd) -> String {
    decimal_text(u.0)
}

/// 未配对峰值：每次成交、每场结束都会变，按时间顺序走一遍，取同时压着的最大值。
fn unpaired_peak(rows: &[&Sum]) -> (Usd, Shares) {
    let mut steps: Vec<(i64, i128, i128)> = vec![];
    for d in rows {
        let mut now = (0i128, 0i128);
        for (at, usd, shares) in &d.steps {
            let next = (usd.0, shares.0 as i128);
            steps.push((*at, next.0 - now.0, next.1 - now.1));
            now = next;
        }
        steps.push((d.over, -now.0, -now.1));
    }
    // 同一刻先减后加：前一场结束和后一场成交碰在一起时不重复算
    steps.sort_by_key(|x| (x.0, x.1));
    let (mut usd, mut shares, mut top) = (0, 0, (0, 0));
    for (_, a, b) in steps {
        (usd, shares) = (usd + a, shares + b);
        top = (top.0.max(usd), top.1.max(shares));
    }
    (Usd(top.0), Shares(top.1.max(0) as u128))
}

/// 按开场顺序统计。只有挂过单、出了结果的场次才算。
pub fn score(list: &[Sum]) -> Score {
    let mut rows: Vec<&Sum> = list.iter().filter(|d| !d.placed.is_zero()).collect();
    rows.sort_by_key(|d| d.start);
    let mut s = Score { placed: rows.len() as u32, ..Default::default() };
    let (mut cost, mut pnl, mut paired_pnl) = (Usd::ZERO, Usd::ZERO, Usd::ZERO);
    let (mut out, mut got, mut paired, mut late, mut quoted) = (Shares::ZERO, Shares::ZERO, Shares::ZERO, Shares::ZERO, Shares::ZERO);
    let (mut top, mut fall) = (Usd::ZERO, Usd::ZERO);
    let (mut worst, mut best): (Option<(Usd, i64)>, Option<(Usd, i64)>) = (None, None);
    let mut days: BTreeMap<String, (Usd, u32, u32)> = BTreeMap::new();
    for d in &rows {
        let h = &d.holding;
        let made = h.pnl(d.outcome);
        let filled = !h.is_empty();
        out += d.placed;
        got += h.total_shares();
        cost += h.total_cost();
        pnl += made;
        paired += h.paired();
        paired_pnl += h.paired_pnl();
        late += d.late;
        quoted += d.quoted;
        s.late_fills += d.late_fills;
        s.rebate += d.rebate;
        if filled {
            s.filled += 1;
            *(if h.paired().is_zero() { &mut s.single } else { &mut s.both }) += 1;
            s.wins += u32::from(made > Usd::ZERO);
            s.losses += u32::from(made < Usd::ZERO);
            s.ties += u32::from(d.outcome == Outcome::Split);
            if worst.is_none_or(|w| made < w.0) {
                worst = Some((made, d.start));
            }
            if best.is_none_or(|b| made > b.0) {
                best = Some((made, d.start));
            }
        }
        // 最大回撤：历史峰值（从 0 起）到后续低点
        top = top.max(pnl);
        fall = fall.max(top - pnl);
        let day = days.entry(beijing_day(d.start)).or_default();
        *day = (day.0 + made, day.1 + 1, day.2 + u32::from(filled));
    }
    let rate = |a: f64, b: f64| if b > 0.0 { a / b * 100.0 } else { 0.0 };
    let (usd, shares) = unpaired_peak(&rows);
    (s.shares_placed, s.shares_filled) = (out.to_string(), got.to_string());
    s.fill_rate = rate(got.to_f64_lossy(), out.to_f64_lossy());
    (s.cost, s.pnl) = (text(cost), text(pnl));
    s.paired_share = rate(2.0 * paired.to_f64_lossy(), got.to_f64_lossy());
    (s.paired_pnl, s.rest_pnl) = (text(paired_pnl), text(pnl - paired_pnl));
    (s.worst, s.best) = (worst.map(|(u, t)| (text(u), t)), best.map(|(u, t)| (text(u), t)));
    (s.drawdown, s.drawdown_rate) = (text(fall), rate(fall.to_f64_lossy(), cost.to_f64_lossy()));
    (s.unpaired_usd, s.unpaired_shares) = (text(usd), shares.to_string());
    (s.late_shares, s.quoted_shares) = (late.to_string(), quoted.to_string());
    let best_day = days.iter().max_by_key(|(_, d)| d.0);
    s.without_best = text(pnl - best_day.map_or(Usd::ZERO, |d| d.1 .0));
    let day = |(name, d): (&String, &(Usd, u32, u32))| Day { day: name.clone(), pnl: text(d.0), rounds: d.1, filled: d.2 };
    s.best_day = best_day.map(day);
    s.days = days.iter().map(day).collect();
    let mut sum = Usd::ZERO;
    s.curve = days
        .iter()
        .map(|(name, d)| {
            sum += d.0;
            (name.clone(), sum.to_f64_lossy())
        })
        .collect();
    s
}

/// 两组都有成交的那些场次，各自的成绩。回撤只能在这些场次上比：场次少的一组，回撤占买入的比例天生就大，
/// 哪一边少都会冤枉它。
pub fn shared(a: &[Sum], b: &[Sum]) -> (Score, Score) {
    let filled =
        |list: &[Sum]| -> std::collections::HashSet<i64> { list.iter().filter(|d| !d.holding.is_empty()).map(|d| d.start).collect() };
    let (x, y) = (filled(a), filled(b));
    let only = |list: &[Sum]| score(&list.iter().filter(|d| x.contains(&d.start) && y.contains(&d.start)).cloned().collect::<Vec<_>>());
    (only(a), only(b))
}

/// 按方案第 10 页的标准，一句话说这一组现在能不能往下走。`both`：和同时点对照都有成交的场次里，
/// 自己的和对照的成绩；不用比的组写 None。
pub fn verdict(s: &Score, both: Option<&(Score, Score)>, full_days: usize) -> (&'static str, String) {
    let n = |t: &str| Usd::parse(t).unwrap_or_default();
    if s.filled == 0 {
        return ("wait", "还没有成交".into());
    }
    let mut why = vec![];
    if n(&s.pnl) <= Usd::ZERO {
        why.push("累计没有赚钱".to_string());
    } else if s.days.len() > 1 && n(&s.without_best) <= Usd::ZERO {
        why.push("去掉最好的一天就不赚钱了".to_string());
    }
    let both = both.filter(|b| b.1.filled > 0);
    if let Some((mine, base)) = both.filter(|b| b.0.drawdown_rate > b.1.drawdown_rate) {
        why.push(format!(
            "两边都有成交的场次里，回撤占买入的比例比同时点对照大（{:.1}% 对 {:.1}%）",
            mine.drawdown_rate, base.drawdown_rate
        ));
    }
    if full_days < DAYS {
        let more = if why.is_empty() { String::new() } else { format!("；目前{}", why.join("，")) };
        return ("wait", format!("记满 {full_days} / {DAYS} 天，继续记{more}"));
    }
    if why.is_empty() {
        let calm = if both.is_some() { "，回撤也不比同时点对照大" } else { "" };
        ("ok", format!("记满 14 天，去掉最好的一天仍然赚钱{calm}。14 天只是初查，可以接着看更长时间"))
    } else {
        ("stop", format!("{}：继续模拟", why.join("，")))
    }
}

/// 一场对两个对照账户的预测：（方向, 分）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct Guess {
    /// 开场前 120 秒，逆势方向、价 = 合计 − Q，落在 50–53¢ 的。
    pub lead: Option<(String, u8)>,
    /// 同时点、同方向，固定猜 50¢。
    pub fifty: Option<(String, u8)>,
    /// 开场前 60 秒，偏离 10–25 bp 时顺势猜 47¢。
    pub trend: Option<(String, u8)>,
    /// 做这两次预测时，对方的首笔是不是已经看到了（看到了的不算预测）。
    pub known: std::collections::BTreeMap<String, (bool, bool)>,
}

/// 两个对照账户的预测说中了多少。口径见方案第 5、6 页，和各组盈亏分开记。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hits {
    /// 发出预测的场次、方向和价都中的、只有方向中的、对方开场前没有成交的。
    pub said: u32,
    pub hit: u32,
    pub side: u32,
    pub silent: u32,
}

impl Hits {
    /// `guess`：（方向, 分）；`first`：对方开场前首笔的（方向, 分）。
    pub fn note(&mut self, guess: (&str, u8), first: Option<(&str, Option<u8>)>) {
        self.said += 1;
        match first {
            None => self.silent += 1,
            Some((side, cents)) => {
                let right = side == guess.0;
                self.side += u32::from(right);
                self.hit += u32::from(right && cents == Some(guess.1));
            }
        }
    }
    pub fn to_json(self) -> Value {
        json!({"said": self.said, "hit": self.hit, "side": self.side, "silent": self.silent,
               "rate": if self.said > 0 { self.hit as f64 / self.said as f64 * 100.0 } else { 0.0 }})
    }
}

#[cfg(test)]
mod tests {
    use super::super::tape::Fill;
    use super::*;
    use crate::order::pair::Side;
    use crate::util::num::WEI;

    const ONE: u128 = WEI as u128;
    const T: i64 = 1_798_030_800_000;
    const DAY: i64 = 86_400_000;

    /// 一场：每笔 =（方向, 价, 份数, 开场前几秒成交）。60 秒时发出撤单。
    fn done(start: i64, outcome: Outcome, list: &[(Side, u8, u64, i64)]) -> Sum {
        let order = |(side, price, n, lead): &(Side, u8, u64, i64)| Order {
            lead: true,
            side: *side,
            price: *price,
            shares: 40 * ONE,
            sent: 0,
            live: 0,
            ahead: 0,
            pulled: start - 60_000,
            gone: start - 59_000,
            fills: if *n > 0 { vec![Fill { at: start - lead * 1000, seen: 0, shares: *n as u128 * ONE, quote: false }] } else { vec![] },
            left: 0,
        };
        let orders: Vec<Order> = list.iter().map(order).collect();
        let s = Sum::of(start, start + 300_000, outcome, &orders, 0.01);
        assert_eq!(Sum::read_steps(&s.steps_text()), Some(s.steps.clone()), "存进账本再读回来一样");
        s
    }

    #[test]
    fn figures_follow_the_definitions() {
        use Side::*;
        let list = [
            done(T, Outcome::Up, &[(Up, 48, 40, 100), (Down, 48, 40, 90)]), // 配对赚 1.60
            done(T + 300_000, Outcome::Up, &[(Up, 48, 40, 100), (Down, 48, 0, 0)]), // 单边赢 20.80
            done(T + 600_000, Outcome::Down, &[(Up, 48, 40, 100)]),         // 单边输 19.20
            done(T + DAY, Outcome::Down, &[(Up, 50, 40, 59), (Down, 49, 10, 80)]), // −20 + 5.10 = −14.90，40 份在撤单后
            done(T + DAY + 300_000, Outcome::Split, &[(Up, 48, 10, 70)]),   // 平局 +0.20
            done(T + 2 * DAY, Outcome::Up, &[(Up, 48, 0, 0)]),              // 挂了没成交
        ];
        let s = score(&list);
        assert_eq!((s.placed, s.filled, s.both, s.single, s.wins, s.losses, s.ties), (6, 5, 2, 3, 3, 2, 1));
        assert_eq!((s.pnl.as_str(), s.cost.as_str()), ("-11.5", "106.5"));
        // 可配对份额：(40 + 10) × 2 ÷ 220
        assert_eq!((s.shares_filled.as_str(), s.shares_placed.as_str()), ("220", "360"));
        assert!((s.paired_share - 100.0 / 2.2).abs() < 1e-9 && (s.fill_rate - 220.0 / 3.6).abs() < 1e-9);
        // 40 × (1 − 0.96) + 10 × (1 − 0.99) = 1.70
        assert_eq!((s.paired_pnl.as_str(), s.rest_pnl.as_str()), ("1.7", "-13.2"));
        assert_eq!((s.worst.clone(), s.best.clone()), (Some(("-19.2".into(), T + 600_000)), Some(("20.8".into(), T + 300_000))));
        // 累计 1.6、22.4、3.2、−11.7、−11.5：峰值 22.4 到低点 −11.7
        assert_eq!(s.drawdown, "34.1");
        assert_eq!((s.late_shares.as_str(), s.late_fills), ("40", 1));
        assert_eq!(
            s.days.iter().map(|d| (d.pnl.as_str(), d.rounds, d.filled)).collect::<Vec<_>>(),
            [("3.2", 3, 3), ("-14.7", 2, 2), ("0", 1, 0)]
        );
        assert_eq!((s.best_day.as_ref().unwrap().pnl.as_str(), s.without_best.as_str()), ("3.2", "-14.7"));
        assert!((s.rebate - 0.06).abs() < 1e-12);
        assert_eq!(s.curve.last().unwrap().1, -11.5);
    }

    #[test]
    fn the_peak_counts_rounds_open_at_the_same_time() {
        use Side::*;
        // 第二场开场前成交时，第一场还没结束：两场的仓位同时压着
        let list = [done(T, Outcome::Up, &[(Up, 50, 40, 100)]), done(T + 300_000, Outcome::Up, &[(Down, 40, 40, 100)])];
        let s = score(&list);
        assert_eq!((s.unpaired_usd.as_str(), s.unpaired_shares.as_str()), ("36", "80"));
        // 隔开的不累加；配上对的部分不算
        let list = [done(T, Outcome::Up, &[(Up, 50, 40, 100), (Down, 48, 30, 80)]), done(T + DAY, Outcome::Up, &[(Down, 40, 40, 100)])];
        let s = score(&list);
        assert_eq!((s.unpaired_usd.as_str(), s.unpaired_shares.as_str()), ("20", "40"));
        assert_eq!(score(&[]).unpaired_usd, "0");
    }

    #[test]
    fn verdicts_say_why() {
        use Side::*;
        let lucky: Vec<Sum> =
            (0..15).map(|i| done(T + i * DAY, if i == 3 { Outcome::Up } else { Outcome::Down }, &[(Up, 5, 20, 100)])).collect();
        let s = score(&lucky);
        assert_eq!((s.pnl.as_str(), s.without_best.as_str()), ("5", "-14"));
        assert!(matches!(verdict(&s, None, 14), ("stop", t) if t.contains("去掉最好的一天")));
        assert!(matches!(verdict(&s, None, 3), ("wait", t) if t.contains("3 / 14")));
        let good: Vec<Sum> = (0..15).map(|i| done(T + i * DAY, Outcome::Up, &[(Up, 48, 40, 100)])).collect();
        let g = score(&good);
        assert_eq!(verdict(&g, None, 15).0, "ok");
        assert!(matches!(verdict(&s, Some(&(s.clone(), g.clone())), 20), ("stop", t) if t.contains("回撤占买入的比例比同时点对照大")));
        assert_eq!(verdict(&score(&[]), None, 20).0, "wait");
        // 没有拿去比的，不说“回撤没有放大”
        assert!(
            !verdict(&g, None, 15).1.contains("回撤")
                && verdict(&g, Some(&(g.clone(), g.clone())), 15).1.contains("回撤也不比同时点对照大")
        );
    }

    #[test]
    fn drawdowns_are_compared_on_the_same_rounds() {
        use Side::*;
        // 两组每场的盈亏一模一样，只是一组有些场次没成交：哪一边少，都不能因此说谁的回撤放大
        let mut d = 7u64;
        let mut flip = || {
            d = d.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            if (d >> 33) % 100 < 52 {
                Outcome::Up
            } else {
                Outcome::Down
            }
        };
        let all: Vec<Sum> = (0..2_000).map(|i| done(T + i * 300_000, flip(), &[(Up, 48, 40, 100)])).collect();
        let mut few: Vec<Sum> = all.iter().step_by(5).cloned().collect();
        few.push(done(T + 300_000, Outcome::Up, &[(Up, 48, 0, 0)])); // 挂了没成交的不算
        let (whole, part) = (score(&all), score(&few));
        assert!(part.drawdown_rate > 1.5 * whole.drawdown_rate, "直接比就会冤枉它：{} 对 {}", part.drawdown_rate, whole.drawdown_rate);
        for (a, b) in [(&few, &all), (&all, &few)] {
            let both = shared(a, b);
            assert_eq!((both.0.filled, both.0.drawdown_rate), (400, both.1.drawdown_rate));
            assert!(!verdict(&score(a), Some(&both), 20).1.contains("比同时点对照大（"));
        }
        assert_eq!(shared(&few, &[]).1.filled, 0);
    }

    #[test]
    fn guesses_need_both_side_and_price() {
        let mut h = Hits::default();
        h.note(("up", 50), Some(("up", Some(50))));
        h.note(("up", 50), Some(("up", Some(49))));
        h.note(("up", 50), Some(("down", Some(50))));
        h.note(("up", 50), Some(("up", None)));
        h.note(("down", 51), None);
        assert_eq!(h, Hits { said: 5, hit: 1, side: 3, silent: 1 });
    }
}
