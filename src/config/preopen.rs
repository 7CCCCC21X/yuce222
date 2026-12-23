//! 预挂模式的全部参数（`PREOPEN_*`）。默认值、继承关系、校验规则和报错文字与原项目一致。

use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

use super::read::{get, int, is_on, lower, milli, Env};
use crate::market::cards::{CardId, CARDS, OWN_DEFAULT};
use crate::util::num::{Cents, Shares, Usd, WEI};
use crate::util::time::et_clock;

/// 一边的单子至少值这么多（Predict 的最小订单额）。
const MIN_SIDE_CENTS: i64 = 100;
/// 每边最多几档。
pub const MAX_LEVELS: usize = 16;
/// 签名到期最近只能到开场前几秒。
const EXPIRY_MIN: i64 = 1;
/// 撤单至少比签名到期早几秒。
const CANCEL_GAP: i64 = 1;
/// Predict 不收有效期不足 2 分钟的单，再留 5 秒余量。
pub const MIN_LIFE_S: i64 = 125;
/// 休市或收盘后重新开始的头 15 分钟固定不挂，设置里只能加长。
pub const OPEN_FIRST_MINUTES: i64 = 15;
const APP_MIN: i64 = 240;
const APP_MAX: i64 = 100_000;

/// 一组卡（29 张，按 [`CARDS`] 下标置位）。
#[derive(Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct CardSet(pub u32);

impl CardSet {
    pub const EMPTY: CardSet = CardSet(0);
    pub fn all() -> CardSet {
        CardId::all().collect()
    }
    pub const fn contains(self, id: CardId) -> bool {
        self.0 >> id.0 & 1 == 1
    }
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }
    pub fn insert(&mut self, id: CardId) {
        self.0 |= 1 << id.0;
    }
    pub const fn intersect(self, o: CardSet) -> CardSet {
        CardSet(self.0 & o.0)
    }
    pub fn iter(self) -> impl Iterator<Item = CardId> {
        CardId::all().filter(move |c| self.contains(*c))
    }
    /// 设置里的写法：all / none / 短名逗号分隔。
    pub fn spec(self) -> String {
        if self == CardSet::all() {
            "all".into()
        } else if self.is_empty() {
            "none".into()
        } else {
            self.iter().map(|c| c.get().short).collect::<Vec<_>>().join(",")
        }
    }
}

impl FromIterator<CardId> for CardSet {
    fn from_iter<I: IntoIterator<Item = CardId>>(iter: I) -> Self {
        let mut s = CardSet::EMPTY;
        iter.into_iter().for_each(|c| s.insert(c));
        s
    }
}

impl fmt::Debug for CardSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.spec())
    }
}

/// 一档：价格 × 每边份数。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Level {
    pub price: Cents,
    pub shares: u32,
}

impl Level {
    pub const fn size(self) -> Shares {
        Shares::whole(self.shares as u64)
    }
    /// 一边占用的钱。
    pub const fn side_usd(self) -> Usd {
        self.price.cost(self.size())
    }
    pub const fn pair_usd(self) -> Usd {
        Usd(self.side_usd().0 * 2)
    }
}

/// `43x40,40x80`。
pub fn ladder_text(levels: &[Level]) -> String {
    levels.iter().map(|l| format!("{}x{}", l.price.0, l.shares)).collect::<Vec<_>>().join(",")
}

/// 一张卡的时间参数。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Timing {
    /// 开场前几秒撤单。
    pub cancel_s: i64,
    /// 签名在开场前几秒到期。
    pub expiry_s: i64,
    /// 距开场不足几秒不再新挂。
    pub entry_s: i64,
    /// 只挂几分钟内开始的场次。
    pub ahead_min: i64,
}

impl Timing {
    /// 实际的新挂截止（秒）：设置值，和“签名到期 + Predict 最低有效期”里较远的那个。
    pub const fn entry_cutoff(self) -> i64 {
        let least = self.expiry_s + MIN_LIFE_S;
        if self.entry_s > least {
            self.entry_s
        } else {
            least
        }
    }
}

/// 撤单、到期、新挂截止合起来有没有问题；没有问题返回空。
pub fn timing_problem(cancel: i64, expiry: i64, entry: i64) -> String {
    let least = EXPIRY_MIN + CANCEL_GAP;
    if !(EXPIRY_MIN..=600).contains(&expiry) {
        return format!("“签名开场前几秒到期”要 {EXPIRY_MIN}～600 秒，现在是 {expiry}");
    }
    if !(least..=900).contains(&cancel) {
        return format!("“开场前几秒撤单”要 {least}～900 秒，现在是 {cancel}");
    }
    if cancel < expiry + CANCEL_GAP {
        return format!(
            "“开场前几秒撤单”要比“签名开场前几秒到期”至少多 {CANCEL_GAP} 秒（先撤单、后到期），现在撤单 {cancel}、到期 {expiry}。\
             想撤得更晚：先把签名到期改成 {} 或更小并保存，再保存撤单；想让签名到期更早：先把撤单改成 {} 或更大并保存，再保存签名到期",
            cancel - CANCEL_GAP,
            expiry + CANCEL_GAP
        );
    }
    if !(cancel + 60..=3600).contains(&entry) {
        let fix = if entry < cancel + 60 {
            format!("——要这个撤单时间，先把新挂截止改成 {} 或更大并保存", cancel + 60)
        } else {
            String::new()
        };
        return format!(
            "“距开场不足几秒不再新挂”要比撤单至少多 60 秒、至多 3600；现在是撤单 {cancel}、到期 {expiry}、新挂截止 {entry} 秒{fix}"
        );
    }
    String::new()
}

/// 美股卡挂哪些时段：夜盘、盘前、常规、盘后（位集合）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct UsHours(pub u8);

/// （代号, 名称, 纽约时间段）。
pub const US_SESSIONS: [(&str, &str, &str); 4] = [
    ("night", "夜盘", "21:00–次日 04:00"),
    ("pre", "盘前", "04:00–09:30"),
    ("regular", "常规", "09:30–16:00"),
    ("post", "盘后", "16:00–20:00"),
];

impl UsHours {
    pub const ALL: UsHours = UsHours(0b1111);
    pub const REGULAR: UsHours = UsHours(0b0100);
    pub const PRE: usize = 1;

    pub const fn has(self, part: usize) -> bool {
        self.0 >> part & 1 == 1
    }

    /// 一场属于哪一段（按纽约时间的开始时刻）。
    pub fn part_of(start: i64) -> usize {
        match et_clock(start).minutes() {
            240..570 => 1,
            570..960 => 2,
            960..1200 => 3,
            _ => 0,
        }
    }

    /// 不认识的写法按 regular（挂得少的那种）。
    pub fn parse(raw: &str) -> UsHours {
        let text = raw.trim().to_lowercase();
        if matches!(text.as_str(), "" | "23h" | "23" | "23小时" | "all") {
            return UsHours::ALL;
        }
        let mut bits = 0;
        for word in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '+' | '、')).filter(|w| !w.is_empty()) {
            bits |= match word {
                "night" | "夜盘" | "overnight" => 1,
                "pre" | "盘前" | "premarket" | "pre-market" => 2,
                "regular" | "常规" => 4,
                "post" | "盘后" | "afterhours" | "after-hours" | "postmarket" => 8,
                _ => return UsHours::REGULAR,
            };
        }
        if bits == 0 {
            UsHours::REGULAR
        } else {
            UsHours(bits)
        }
    }

    pub fn spec(self) -> String {
        match self {
            UsHours::ALL => "23h".into(),
            _ => (0..4).filter(|i| self.has(*i)).map(|i| US_SESSIONS[i].0).collect::<Vec<_>>().join(","),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WeekendMode {
    On,
    Btc,
    Off,
}

impl WeekendMode {
    pub const fn spec(self) -> &'static str {
        match self {
            WeekendMode::On => "on",
            WeekendMode::Btc => "btc",
            WeekendMode::Off => "off",
        }
    }
}

/// 一张卡自己的设置；0 / 空 = 跟所有卡一样。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Own {
    pub cancel_s: i64,
    pub expiry_s: i64,
    pub entry_s: i64,
    pub ahead_min: i64,
    /// 合起来的整套档位；空 = 用所有卡的。
    pub levels: Vec<Level>,
    /// 第一档价格（¢），0 = 跟所有卡一样。
    pub price: u8,
    /// 第一档份数，0 = 跟所有卡一样。
    pub shares: u32,
    /// 更深的档位；None = 跟所有卡一样，空 = 不挂。
    pub deep: Option<Vec<Level>>,
    /// 旧写法 `PREOPEN_BTC5_LEVELS`：整串档位。
    pub whole: Vec<Level>,
}

#[derive(Clone, Debug)]
pub struct PreopenSettings {
    pub enabled: bool,
    pub poll_ms: i64,
    pub timing: Timing,
    /// 预挂自己的资金上限，0 = 不限。
    pub max_open: Usd,
    /// 所有卡的档位，第一个是第一档。
    pub levels: Vec<Level>,
    pub deep_ahead_min: i64,
    /// 距涨跌停不足百分之几不挂，单位千分之一个百分点；0 = 不管。
    pub limit_gap_milli: i64,
    pub open_quiet_min: i64,
    pub markets: CardSet,
    pub app_trading: i64,
    pub app_general: i64,
    pub app_auto: bool,
    pub weekend: bool,
    /// 周末只挂这几张；空 = 不限制。
    pub weekend_only: CardSet,
    pub weekend_mode: WeekendMode,
    pub weekend_pick: Option<CardSet>,
    pub balance_cap: bool,
    pub keep_placed: bool,
    pub predict_protocol: bool,
    pub us_hours: UsHours,
    /// 美股盘前场次的撤单时间，0 = 跟各卡一样。
    pub us_pre_cancel_s: i64,
    pub own: Vec<(CardId, Own)>,
    /// 允许单独设置的卡；只影响读哪些变量，不算“设置变了”。
    pub own_picked: CardSet,
    // 按卡展开好的结果，热路径直接取
    timed: Vec<Timing>,
    ladders: Vec<std::sync::Arc<[Level]>>,
}

/// 比较时不看 `own_picked`：只点亮一张卡、没填值，什么都没变。
impl PartialEq for PreopenSettings {
    fn eq(&self, o: &Self) -> bool {
        self.enabled == o.enabled
            && self.poll_ms == o.poll_ms
            && self.timing == o.timing
            && self.max_open == o.max_open
            && self.levels == o.levels
            && self.deep_ahead_min == o.deep_ahead_min
            && self.limit_gap_milli == o.limit_gap_milli
            && self.open_quiet_min == o.open_quiet_min
            && self.markets == o.markets
            && self.app_trading == o.app_trading
            && self.app_general == o.app_general
            && self.app_auto == o.app_auto
            && self.weekend == o.weekend
            && self.weekend_only == o.weekend_only
            && self.weekend_mode == o.weekend_mode
            && self.weekend_pick == o.weekend_pick
            && self.balance_cap == o.balance_cap
            && self.keep_placed == o.keep_placed
            && self.predict_protocol == o.predict_protocol
            && self.us_hours == o.us_hours
            && self.us_pre_cancel_s == o.us_pre_cancel_s
            && self.own == o.own
    }
}

impl Default for PreopenSettings {
    fn default() -> Self {
        PreopenSettings::parse(&Env::new(), false).expect("默认设置")
    }
}

static RUNG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)\s*[xX×*:：]\s*(\d+)$").expect("内置正则"));

/// `价格x份数, …`。
fn ladder(env: &Env, name: &str, example: &str) -> Result<Vec<(i64, i64)>, String> {
    let text = env.get(name).map_or("", String::as_str).replace('，', ",");
    let mut out = vec![];
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let bad = || format!("{name} 的格式是 价格x份数，逗号分隔，如 {example}");
        let found = RUNG.captures(part).ok_or_else(bad)?;
        out.push((found[1].parse().map_err(|_| bad())?, found[2].parse().map_err(|_| bad())?));
    }
    Ok(out)
}

/// 档数、价格、份数、每边金额、递减顺序有没有问题。
fn bad_ladder(rungs: &[(i64, i64)]) -> bool {
    rungs.len() > MAX_LEVELS
        || rungs.iter().any(|(c, s)| !(1..=50).contains(c) || !(1..=500).contains(s) || c * s < MIN_SIDE_CENTS)
        || rungs.windows(2).any(|w| w[0].0 <= w[1].0)
}

/// 具体是哪一档不对，放在规则前面。
fn ladder_fault(rungs: &[(i64, i64)]) -> String {
    let mut out = vec![];
    if rungs.len() > MAX_LEVELS {
        out.push(format!("现在有 {} 档", rungs.len()));
    }
    for (i, (c, n)) in rungs.iter().enumerate() {
        let at = i + 1;
        if !(1..=50).contains(c) {
            out.push(format!("第 {at} 档价格是 {c}¢"));
        } else if !(1..=500).contains(n) {
            out.push(format!("第 {at} 档份数是 {n}"));
        } else if c * n < MIN_SIDE_CENTS {
            out.push(format!("第 {at} 档 {c}¢ × {n} 份只有 ${:.2}", (c * n) as f64 / 100.0));
        }
        if i > 0 && rungs[i - 1].0 <= *c {
            out.push(format!("第 {at} 档 {c}¢ 没有比上一档 {}¢ 低", rungs[i - 1].0));
        }
    }
    fault(out)
}

/// 「现在的问题」放在前面，后面接完整规则。
fn fault(list: Vec<String>) -> String {
    if list.is_empty() {
        String::new()
    } else {
        format!("{}。规则：", list.join("；"))
    }
}

fn unknown(names: &[String]) -> Option<String> {
    let odd: Vec<&str> = names.iter().filter(|w| CardId::of_name(w).is_none()).map(String::as_str).collect();
    (!odd.is_empty()).then(|| format!("不认识的卡：{}", odd.join("、")))
}

fn rungs(list: &[(i64, i64)]) -> Vec<Level> {
    list.iter().map(|(c, s)| Level { price: Cents(*c as u8), shares: *s as u32 }).collect()
}

fn names(text: &str) -> Vec<String> {
    text.replace('，', ",").split(',').map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect()
}

/// 名字 → 卡；有不认识的返回 None。all / none 优先。
fn cards_of(names: &[String]) -> Option<CardSet> {
    if names.iter().any(|w| w == "all") {
        return Some(CardSet::all());
    }
    if names.iter().any(|w| w == "none") {
        return Some(CardSet::EMPTY);
    }
    names.iter().map(|w| CardId::of_name(w)).collect::<Option<CardSet>>()
}

fn sorted_shorts() -> String {
    let mut s: Vec<&str> = CARDS.iter().map(|c| c.short).collect();
    s.sort_unstable();
    s.join("、")
}

/// `PREOPEN_OWN_MARKETS`：哪几张卡单独设置；留空 = 原来那六张。
pub fn own_pick(env: &Env) -> Result<CardSet, String> {
    let named = names(env.get("PREOPEN_OWN_MARKETS").map_or("", String::as_str));
    if named.is_empty() {
        return Ok(OWN_DEFAULT.iter().filter_map(|k| CardId::of_key(k)).collect());
    }
    cards_of(&named).ok_or_else(|| {
        let what = fault(unknown(&named).into_iter().collect());
        format!("{what}PREOPEN_OWN_MARKETS（单独设置哪几张卡）只能是 {}（逗号分隔）、all 或 none", sorted_shorts())
    })
}

/// 单独设置表的顺序：原来那六张在前，其余按控制台顺序。
pub fn own_table() -> Vec<CardId> {
    let mut first: Vec<CardId> = OWN_DEFAULT.iter().filter_map(|k| CardId::of_key(k)).collect();
    let rest: Vec<CardId> = CardId::page_order().into_iter().filter(|c| !first.contains(c)).collect();
    first.extend(rest);
    first
}

impl PreopenSettings {
    /// 预挂关着时读不通的值退回默认（页面还能打开）；`force` 或开着时报错。
    pub fn from_env(env: &Env, force: bool) -> Result<PreopenSettings, String> {
        let enabled = lower(env, "PREOPEN_15M", "off") == "on";
        match PreopenSettings::parse(env, enabled) {
            Err(e) if enabled || force => Err(e),
            Err(_) => Ok(PreopenSettings::default()),
            ok => ok,
        }
    }

    fn parse(env: &Env, enabled: bool) -> Result<PreopenSettings, String> {
        let poll_ms = milli(env, "PREOPEN_POLL_SECONDS", "5")?;
        let cap = Usd::parse(get(env, "PREOPEN_MAX_OPEN_USD", "0")).ok_or("PREOPEN_MAX_OPEN_USD 必须是数字")?;
        let whole = |name: &str, default: &str| int(env, name, default, false);
        let blank = |name: &str| int(env, name, "0", true);
        let (cents, shares, ahead) =
            (whole("PREOPEN_PRICE_CENTS", "49")?, whole("PREOPEN_SHARES", "10")?, whole("PREOPEN_AHEAD_MINUTES", "1440")?);
        let (cancel, expiry, entry) =
            (whole("PREOPEN_CANCEL_SECONDS", "20")?, whole("PREOPEN_EXPIRY_SECONDS", "10")?, whole("PREOPEN_ENTRY_SECONDS", "180")?);

        let mut wanted = names(env.get("PREOPEN_MARKETS").map_or("btc", String::as_str));
        if wanted.is_empty() {
            wanted.push("btc".into());
        }
        let markets = cards_of(&wanted);

        let weekend_mode = match lower(env, "PREOPEN_WEEKEND", "on").as_str() {
            "btc" => WeekendMode::Btc,
            "off" => WeekendMode::Off,
            _ => WeekendMode::On,
        };
        let mut only = (weekend_mode == WeekendMode::Btc).then(|| CardId::all().filter(|c| c.get().coin == "BTC").collect::<CardSet>());
        let picked = names(env.get("PREOPEN_WEEKEND_MARKETS").map_or("all", String::as_str));
        let weekend_pick =
            if picked.is_empty() || picked.iter().any(|w| w == "all") {
                None
            } else {
                Some(cards_of(&picked).ok_or_else(|| {
                    let what = fault(unknown(&picked).into_iter().collect());
                    format!("{what}PREOPEN_WEEKEND_MARKETS（周末挂哪几张卡）只能是 {}（逗号分隔）、all 或 none", sorted_shorts())
                })?)
            };
        if let Some(pick) = weekend_pick {
            only = Some(only.map_or(pick, |o| o.intersect(pick)));
        }
        let weekend = weekend_mode != WeekendMode::Off && only.is_none_or(|o| !o.is_empty());
        let weekend_only = if weekend { only.unwrap_or_default() } else { CardSet::EMPTY };

        let mut app = [0i64; 2];
        for (slot, name) in app.iter_mut().zip(["PREOPEN_APP_TRADING_PER_MIN", "PREOPEN_APP_GENERAL_PER_MIN"]) {
            let text = get(env, name, "0");
            *slot = if text.is_empty() {
                0
            } else {
                text.parse().map_err(|_| "PREOPEN_APP_TRADING_PER_MIN / PREOPEN_APP_GENERAL_PER_MIN 必须是整数".to_string())?
            };
            if *slot != 0 && !(APP_MIN..=APP_MAX).contains(slot) {
                return Err(format!(
                    "{name} 要么填 0（不用），要么填 Predict 后台 Rate limits 页上的每分钟次数（{APP_MIN}～{APP_MAX}）；现在是 {slot}"
                ));
            }
        }

        let mut levels = vec![(cents, shares)];
        levels.extend(ladder(env, "PREOPEN_LEVELS", "48x20,47x40（第一档是 PREOPEN_PRICE_CENTS × PREOPEN_SHARES）")?);

        // 单独设置：先读档位（报错顺序和原项目一致），时间在后面和所有卡的一起校验
        let own_picked = own_pick(env)?;
        let table: Vec<CardId> = own_table().into_iter().filter(|c| own_picked.contains(*c)).collect();
        struct OwnLadder {
            mine: Vec<(i64, i64)>,
            cents: i64,
            shares: i64,
            deep: Option<Vec<(i64, i64)>>,
            whole: Vec<(i64, i64)>,
        }
        let mut own_ladders = vec![];
        for id in &table {
            let (stem, name) = (id.get().own, id.get().own_name());
            let whole_ladder = if stem == "BTC5" {
                ladder(env, "PREOPEN_BTC5_LEVELS", "47x10,43x40（第一档在前；空 = 跟所有卡一样）")?
            } else {
                vec![]
            };
            if !whole_ladder.is_empty() && bad_ladder(&whole_ladder) {
                let what = ladder_fault(&whole_ladder);
                return Err(format!(
                    "{what}PREOPEN_{stem}_LEVELS（{name}自己的价格档位，含第一档）至多 {MAX_LEVELS} 档，每档价格 1～50¢、份数 1～500、\
                     每边不少于 $1，价格逐档递减；空 = 跟所有卡一样"
                ));
            }
            let o_cents = blank(&format!("PREOPEN_{stem}_PRICE_CENTS"))?;
            let o_shares = blank(&format!("PREOPEN_{stem}_SHARES"))?;
            let deep_name = format!("PREOPEN_{stem}_DEEP_LEVELS");
            let deep_text = get(env, &deep_name, "").to_lowercase();
            let o_deep = if deep_text.is_empty() {
                None
            } else if matches!(deep_text.as_str(), "none" | "无" | "不挂") {
                Some(vec![])
            } else {
                Some(ladder(env, &deep_name, "43x40,40x80（第 2 档起；none = 不挂更深的档；空 = 跟所有卡一样）")?)
            };
            let mut mine = whole_ladder.clone();
            if o_cents != 0 || o_shares != 0 || o_deep.is_some() {
                let base = if whole_ladder.is_empty() { &levels } else { &whole_ladder };
                let pick = |v: i64, d: i64| if v != 0 { v } else { d };
                mine = vec![(pick(o_cents, base[0].0), pick(o_shares, base[0].1))];
                mine.extend(o_deep.clone().unwrap_or_else(|| base[1..].to_vec()));
                if o_cents < 0 || o_shares < 0 || bad_ladder(&mine) {
                    let whole = mine.iter().map(|(c, n)| format!("{c}x{n}")).collect::<Vec<_>>().join(",");
                    let what = ladder_fault(&mine);
                    return Err(format!(
                        "{what}{name}的价格档位合起来是 {whole}（第一档 = “{name}：第一档价格” × “第一档每边份数”，0 = 跟所有卡一样；\
                         后面的 = “{name}：更深的价格档位”，留空 = 跟所有卡一样、none = 不挂）：至多 {MAX_LEVELS} 档，每档价格 1～50¢、\
                         份数 1～500、每边不少于 $1，价格要逐档递减——第一档不比后面的档高时，把“更深的价格档位”也单独填上"
                    ));
                }
            }
            if mine == levels {
                mine.clear();
            }
            own_ladders.push(OwnLadder { mine, cents: o_cents, shares: o_shares, deep: o_deep, whole: whole_ladder });
        }

        let deep_ahead = match blank("PREOPEN_DEEP_AHEAD_MINUTES")? {
            0 => ahead,
            n => n,
        };
        let limit_gap = milli(env, "PREOPEN_LIMIT_GAP_PCT", "2")?;
        if !(0..=20_000).contains(&limit_gap) {
            return Err("PREOPEN_LIMIT_GAP_PCT 0～20（0 = 不管涨跌停和临停）".into());
        }
        let open_quiet = int(env, "PREOPEN_OPEN_QUIET_MINUTES", "15", true)?;
        if !(0..=120).contains(&open_quiet) {
            return Err("PREOPEN_OPEN_QUIET_MINUTES 0～120（开盘后第一场固定不挂，这里只能再加长；0 按 15 算）".into());
        }
        if bad_ladder(&levels) || !(3..=ahead).contains(&deep_ahead) {
            let mut what = ladder_fault(&levels);
            if what.is_empty() {
                what = fault(vec![format!("更深的档提前 {deep_ahead} 分钟，第一档提前 {ahead} 分钟")]);
            }
            return Err(format!(
                "{what}PREOPEN_LEVELS 连第一档至多 {MAX_LEVELS} 档，每档价格 1～50¢、份数 1～500、每边不少于 $1，价格要比第一档低、逐档递减；\
                 PREOPEN_DEEP_AHEAD_MINUTES 3～PREOPEN_AHEAD_MINUTES（0 = 和第一档一样）"
            ));
        }
        let markets = match markets {
            Some(m) if (1000..=60_000).contains(&poll_ms) && cap.0 >= 0 && cap.0 <= 1_000_000 * WEI && (3..=1440).contains(&ahead) => m,
            _ => {
                let mut keys: Vec<&str> = CARDS.iter().map(|c| c.key).collect();
                keys.sort_unstable();
                let mut what: Vec<String> = unknown(&wanted).filter(|_| markets.is_none()).into_iter().collect();
                for (bad, name, now) in [
                    (!(1000..=60_000).contains(&poll_ms), "PREOPEN_POLL_SECONDS", get(env, "PREOPEN_POLL_SECONDS", "")),
                    (cap.0 < 0 || cap.0 > 1_000_000 * WEI, "PREOPEN_MAX_OPEN_USD", get(env, "PREOPEN_MAX_OPEN_USD", "")),
                    (!(3..=1440).contains(&ahead), "PREOPEN_AHEAD_MINUTES", get(env, "PREOPEN_AHEAD_MINUTES", "")),
                ] {
                    if bad {
                        what.push(format!("{name} 现在是 {now}"));
                    }
                }
                let what = fault(what);
                return Err(format!(
                    "{what}PREOPEN_POLL_SECONDS 1～60、PREOPEN_MAX_OPEN_USD 0～1000000（0 = 不限）、PREOPEN_PRICE_CENTS 1～50、PREOPEN_SHARES 1～500（每边不少于 \
                     Predict 最小订单 $1）、PREOPEN_AHEAD_MINUTES 3～1440、PREOPEN_MARKETS 只能是 {}、all 或 none",
                    keys.join("、")
                ));
            }
        };
        let why = timing_problem(cancel, expiry, entry);
        if !why.is_empty() {
            return Err(format!("所有卡的预挂时间（PREOPEN_CANCEL / EXPIRY / ENTRY_SECONDS）：{why}"));
        }

        let mut own = vec![];
        for (id, l) in table.iter().zip(own_ladders) {
            let (stem, name) = (id.get().own, id.get().own_name());
            let mut t = [0i64; 4];
            for (slot, part) in t.iter_mut().zip(["CANCEL_SECONDS", "EXPIRY_SECONDS", "ENTRY_SECONDS", "AHEAD_MINUTES"]) {
                *slot = blank(&format!("PREOPEN_{stem}_{part}"))?;
            }
            let head = format!("{name}自己的预挂时间（PREOPEN_{stem}_*，0 = 跟所有卡一样，按合起来的值算）：");
            if t.iter().any(|v| *v < 0) {
                return Err(format!("{head}不能是负数，现在是撤单 {}、到期 {}、新挂截止 {} 秒、{} 分钟", t[0], t[1], t[2], t[3]));
            }
            let or = |mine: i64, general: i64| if mine != 0 { mine } else { general };
            let why = timing_problem(or(t[0], cancel), or(t[1], expiry), or(t[2], entry));
            if !why.is_empty() {
                return Err(head + &why);
            }
            let o_ahead = or(t[3], ahead);
            if !(3..=1440).contains(&o_ahead) {
                return Err(format!("{head}只挂 3～1440 分钟内开始的场次，现在是 {o_ahead} 分钟"));
            }
            let item = Own {
                cancel_s: t[0],
                expiry_s: t[1],
                entry_s: t[2],
                ahead_min: t[3],
                levels: rungs(&l.mine),
                price: l.cents as u8,
                shares: l.shares as u32,
                deep: l.deep.map(|d| rungs(&d)),
                whole: rungs(&l.whole),
            };
            if item != Own::default() {
                own.push((*id, item));
            }
        }

        let us_pre = blank("PREOPEN_US_PRE_CANCEL_SECONDS")?;
        if us_pre < 0 {
            return Err(format!("美股盘前场次的撤单时间（PREOPEN_US_PRE_CANCEL_SECONDS）不能是负数，现在是 {us_pre}（0 = 跟各卡一样）"));
        }
        if us_pre != 0 {
            let general = Own::default();
            let us_own = own.iter().filter(|(id, _)| id.get().group == crate::market::cards::Group::Us);
            for (who, o) in std::iter::once(("所有卡".to_string(), &general)).chain(us_own.map(|(id, o)| (id.get().own_name(), o))) {
                let why = timing_problem(
                    us_pre,
                    if o.expiry_s != 0 { o.expiry_s } else { expiry },
                    if o.entry_s != 0 { o.entry_s } else { entry },
                );
                if !why.is_empty() {
                    return Err(format!(
                        "美股盘前场次的撤单时间（PREOPEN_US_PRE_CANCEL_SECONDS，0 = 跟各卡一样）按{who}的签名到期和新挂截止算：{why}"
                    ));
                }
            }
        }

        let timing = Timing { cancel_s: cancel, expiry_s: expiry, entry_s: entry, ahead_min: ahead };
        let levels: Vec<Level> = rungs(&levels);
        let general: std::sync::Arc<[Level]> = levels.clone().into();
        let of = |id: CardId| own.iter().find(|(k, _)| *k == id).map(|(_, o)| o);
        let pick = |mine: Option<i64>, d: i64| mine.filter(|v| *v != 0).unwrap_or(d);
        let timed = CardId::all()
            .map(|id| {
                let o = of(id);
                Timing {
                    cancel_s: pick(o.map(|o| o.cancel_s), cancel),
                    expiry_s: pick(o.map(|o| o.expiry_s), expiry),
                    entry_s: pick(o.map(|o| o.entry_s), entry),
                    ahead_min: pick(o.map(|o| o.ahead_min), ahead),
                }
            })
            .collect();
        let ladders = CardId::all()
            .map(|id| of(id).filter(|o| !o.levels.is_empty()).map_or_else(|| general.clone(), |o| o.levels.clone().into()))
            .collect();
        Ok(PreopenSettings {
            enabled,
            poll_ms,
            timing,
            max_open: cap,
            levels,
            deep_ahead_min: deep_ahead,
            limit_gap_milli: limit_gap,
            open_quiet_min: open_quiet,
            markets,
            app_trading: app[0],
            app_general: app[1],
            app_auto: lower(env, "PREOPEN_APP_AUTO", "on") != "off",
            weekend,
            weekend_only,
            weekend_mode,
            weekend_pick,
            balance_cap: lower(env, "PREOPEN_BALANCE_CAP", "on") != "off",
            keep_placed: is_on(env, "PREOPEN_KEEP_PLACED"),
            predict_protocol: is_on(env, "PREOPEN_PREDICT_PROTOCOL"),
            us_hours: UsHours::parse(env.get("PREOPEN_US_HOURS").map_or("", String::as_str)),
            us_pre_cancel_s: us_pre,
            own,
            own_picked,
            timed,
            ladders,
        })
    }

    pub fn own_of(&self, id: CardId) -> Option<&Own> {
        self.own.iter().find(|(k, _)| *k == id).map(|(_, o)| o)
    }

    /// 一张卡的时间参数；给了开始时刻时，美股盘前场次用它单独的撤单时间。
    pub fn timing(&self, id: CardId, start: Option<i64>) -> Timing {
        let mut t = self.timed[id.0 as usize];
        if self.us_pre_cancel_s != 0
            && id.get().group == crate::market::cards::Group::Us
            && start.is_some_and(|s| UsHours::part_of(s) == UsHours::PRE)
        {
            t.cancel_s = self.us_pre_cancel_s;
        }
        t
    }

    /// 一张卡挂的档位。
    pub fn levels_for(&self, id: CardId) -> &std::sync::Arc<[Level]> {
        &self.ladders[id.0 as usize]
    }

    /// 开盘 / 重新开盘后多久之内开始的场次不挂（毫秒）。
    pub fn open_quiet_ms(&self) -> i64 {
        self.open_quiet_min.max(OPEN_FIRST_MINUTES) * 60_000
    }

    /// 所有卡第一档一场双边占用的钱。
    pub fn pair_usd(&self) -> Usd {
        self.levels[0].pair_usd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::cards::card;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn id(key: &str) -> CardId {
        CardId::of_key(key).unwrap()
    }
    fn on(pairs: &[(&str, &str)]) -> Result<PreopenSettings, String> {
        let mut e = env(pairs);
        e.insert("PREOPEN_15M".into(), "on".into());
        PreopenSettings::from_env(&e, true)
    }

    #[test]
    fn defaults() {
        let s = PreopenSettings::default();
        assert!(!s.enabled);
        assert_eq!(s.timing, Timing { cancel_s: 20, expiry_s: 10, entry_s: 180, ahead_min: 1440 });
        assert_eq!(s.levels, vec![Level { price: Cents(49), shares: 10 }]);
        assert_eq!(s.markets.spec(), "btc");
        assert_eq!(s.pair_usd(), Usd::cents(980));
        assert!(s.weekend && s.balance_cap && !s.keep_placed && !s.predict_protocol && s.app_auto);
        assert_eq!(s.us_hours, UsHours::ALL);
        assert_eq!(s.open_quiet_ms(), 900_000);
    }

    #[test]
    fn cards_keep_their_own() {
        let s = on(&[
            ("PREOPEN_MARKETS", "all"),
            ("PREOPEN_LEVELS", "48x20"),
            ("PREOPEN_BTC5_PRICE_CENTS", "47"),
            ("PREOPEN_BTC5_DEEP_LEVELS", "43x40,40x80"),
            ("PREOPEN_ETH15_CANCEL_SECONDS", "30"),
            ("PREOPEN_XAU15_CANCEL_SECONDS", "60"),
        ])
        .unwrap();
        assert_eq!(s.levels_for(id("BTC-5M")).len(), 3);
        assert_eq!(s.levels_for(id("BTC-15M")).len(), 2);
        assert_eq!(s.timing(id("ETH-15M"), None).cancel_s, 30);
        assert_eq!(s.timing(id("XAU-15M"), None).cancel_s, 20, "黄金没点亮单独设置，存的值不起作用");
        let s = on(&[("PREOPEN_OWN_MARKETS", "xau"), ("PREOPEN_XAU15_CANCEL_SECONDS", "60")]).unwrap();
        assert_eq!(s.timing(id("XAU-15M"), None).cancel_s, 60);
        assert_eq!(card("XAU-15M").unwrap().own_name(), "黄金 15 分钟");
    }

    #[test]
    fn refusals_say_the_way_out() {
        let why = on(&[("PREOPEN_CANCEL_SECONDS", "3")]).unwrap_err();
        assert!(why.contains("先把签名到期改成 2 或更小"), "{why}");
        assert!(on(&[("PREOPEN_CANCEL_SECONDS", "3"), ("PREOPEN_EXPIRY_SECONDS", "2")]).is_ok());
        assert!(on(&[("PREOPEN_LEVELS", "49x20")]).is_err(), "价格要递减");
        assert!(on(&[("PREOPEN_LEVELS", "48x2")]).is_err(), "每边不足 $1");
        assert!(on(&[("PREOPEN_MARKETS", "doge")]).is_err());
        assert!(on(&[("PREOPEN_US_PRE_CANCEL_SECONDS", "150")]).is_err(), "盘前撤单要和新挂截止合得上");
        assert!(on(&[("PREOPEN_APP_TRADING_PER_MIN", "100")]).is_err());
        // 关着的时候读不通的值退回默认
        let s = PreopenSettings::from_env(&env(&[("PREOPEN_PRICE_CENTS", "abc")]), false).unwrap();
        assert_eq!(s.levels[0].price, Cents(49));
    }

    #[test]
    fn weekend_and_us_hours() {
        let s = on(&[("PREOPEN_WEEKEND", "btc"), ("PREOPEN_WEEKEND_MARKETS", "btc5,eth")]).unwrap();
        assert_eq!(s.weekend_only.spec(), "btc5");
        let s = on(&[("PREOPEN_WEEKEND_MARKETS", "none")]).unwrap();
        assert!(!s.weekend);
        assert_eq!(UsHours::parse("盘后，常规").spec(), "regular,post");
        assert_eq!(UsHours::parse("whatever"), UsHours::REGULAR);
        assert_eq!(UsHours::parse("night pre regular post").spec(), "23h");
    }

    #[test]
    fn entry_cutoff_respects_the_minimum_life() {
        let t = Timing { cancel_s: 20, expiry_s: 100, entry_s: 180, ahead_min: 60 };
        assert_eq!(t.entry_cutoff(), 225);
        assert_eq!(PreopenSettings::default().timing.entry_cutoff(), 180);
    }
}
