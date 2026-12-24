//! 控制台能改的设置：名字、说明、可选值、分组，以及当前生效值的写法。
//! 密钥、账户、`DRY_RUN`、`LIVE_CONFIRM`、监听地址这些只能在服务器的配置文件里改，不在这张表里。

use std::sync::LazyLock;

use serde_json::{json, Value};

use super::app::Config;
use super::preopen::{ladder_text, own_table};
use crate::market::cards::{CardId, CARDS};
use crate::util::num::{decimal_text, WEI};

#[derive(Clone, Debug)]
pub enum Form {
    /// 几选一：（值, 说明）。
    Choice(Vec<(&'static str, &'static str)>),
    /// 多选卡片。
    Cards,
    /// 数字：常用值、单位、填 0 的含义。
    Number(Vec<&'static str>, &'static str, &'static str),
    /// 文本：常用值、留空的含义。
    Text(Vec<&'static str>, &'static str),
}

#[derive(Clone, Debug)]
pub struct Setting {
    pub key: String,
    pub label: String,
    pub hint: String,
    /// 所在页面：run / markets / global / levels / timing / cards / risk / limits / misc / lab。
    pub page: &'static str,
    pub form: Form,
    /// 单独属于哪张卡。
    pub card: Option<CardId>,
}

const ONOFF: [(&str, &str); 2] = [("on", "开"), ("off", "关")];
const SAME: &str = "跟所有卡一样";

fn general() -> Vec<Setting> {
    let s = |key: &str, page: &'static str, form: Form, label: &str, hint: &str| Setting {
        key: key.into(),
        label: label.into(),
        hint: hint.into(),
        page,
        form,
        card: None,
    };
    let onoff = || Form::Choice(ONOFF.to_vec());
    vec![
        s("PREOPEN_15M", "run", Form::Choice(vec![("on", "开"), ("off", "关（撤掉全部挂单后停下）")]), "预挂总开关",
          "开 = 场次一发布就在涨跌两边各挂一张只做挂单方（post-only）的限价买单，开场前撤掉。关 = 撤掉全部挂单、等已成交的结算完后停下。"),
        s("LIVE", "run", Form::Choice(vec![("on", "真实下单"), ("pause", "暂停：只登录和撤单，不开新单"), ("off", "关：不下单")]), "真实交易模式",
          "只有配置文件里 DRY_RUN=false、LIVE_TRADING_ALLOWED=on、LIVE_CONFIRM 写对下单地址时，选“真实下单”才会真的下单。"),
        s("PREOPEN_MARKETS", "markets", Form::Cards, "预挂哪几张卡",
          "点亮要挂的卡，默认只挂 BTC 15 分钟。一张都不点 = 不挂，已挂的撤掉，模式仍开着。"),
        s("PREOPEN_WEEKEND", "markets", Form::Choice(vec![("on", "周末照挂"), ("btc", "周末只挂 BTC"), ("off", "周末不挂")]), "周末也挂",
          "周末 = 北京时间周六 00:00 到周一 08:00 开始的场次。不挂的卡周五起就不挂周末的场次，已挂的撤掉（不算再报价次数），周一 08:00 起恢复。"),
        s("PREOPEN_WEEKEND_MARKETS", "markets", Form::Cards, "周末挂哪几张卡",
          "周末只挂这里点亮、并且在“预挂哪几张卡”里也点亮的卡；全部点亮 = 和平时一样。“周末也挂”选只挂 BTC 时只算这里的 BTC 卡，选不挂时这里不起作用。"),
        s("PREOPEN_US_HOURS", "markets",
          Form::Choice(vec![("23h", "Predict 开的 23 小时"), ("regular", "只挂常规时段（纽约 09:30–16:00）"), ("post", "只挂盘后（纽约 16:00–20:00）"),
                            ("regular,post", "常规 + 盘后"), ("night,regular,post", "盘前不挂（夜盘、常规、盘后照挂）")]),
          "美股卡挂哪些时段",
          "只管 12 张美股卡。夜盘 21:00–次日 04:00、盘前 04:00–09:30、常规 09:30–16:00、盘后 16:00–20:00（纽约时间）。\
           每天 20:00–21:00、周末、美国假日、半日市 13:00 以后不挂；每次重新开始后的第一场、09:30 开盘和 16:00 收盘竞价那两场固定不挂。"),
        s("PREOPEN_OPEN_QUIET_MINUTES", "markets", Form::Number(vec!["15", "30", "60"], "分钟", "按 15 算"), "开盘后几分钟内开始的场次不挂",
          "0～120。股票每个交易时段开始后、黄金原油休市后重新开盘后、美股重新开始后，这么多分钟内开始的场次不挂：休市期间的消息在指数动之前就已公开。第一场（15 分钟）固定不挂，这里只能加长。"),
        s("PREOPEN_LIMIT_GAP_PCT", "markets", Form::Number(vec!["0", "1", "2", "3", "5"], "%", "不管涨跌停和临停"), "股票卡距涨跌停不足几 % 时不挂",
          "0～20。海力士（±30%）、宇树（±20%）的交易所现价离当日涨停或跌停不到这么多时不新挂、撤掉 60 分钟内开场的；交易时段里成交时间 3 分钟没动（临停）同样处理。智谱没有涨跌停，只看临停。"),
        s("PREOPEN_PREDICT_PROTOCOL", "markets", Form::Choice(vec![("off", "跳过"), ("on", "也挂")]), "新协议的场次",
          "Predict 新协议（V2）的场次要不要挂。打开前要先给新协议交易所授权 USDT（在服务器上运行 predict-preopen approve，手动确认）。关掉以后已挂的新协议单照常撤、照常记账。"),
        s("PREOPEN_AHEAD_MINUTES", "global", Form::Number(vec!["60", "120", "240", "720", "1440"], "分钟", ""), "只挂几分钟内开始的场次",
          "3～1440。1440 = 24 小时内已发布的全部挂上，发布一场挂一场、最近的先。"),
        s("PREOPEN_DEEP_AHEAD_MINUTES", "global", Form::Number(vec!["0", "60", "120", "240", "1440"], "分钟", "和第一档一样"), "第 2 档起只挂几分钟内开始的场次",
          "3～上一项。第一档尽早挂占位置，更深的档离开场这么近才挂，少占资金。"),
        s("PREOPEN_BALANCE_CAP", "global", Form::Choice(vec![("on", "不超过余额"), ("off", "照挂")]), "一场挂单不超过余额",
          "同一场两边所有档的挂单合计不超过账户 USDT 余额：会超过的那一档先不挂，每分钟看一次。Predict 会作废同一场超过余额的挂单，作废满 5 次这一档就不再挂。"),
        s("PREOPEN_KEEP_PLACED", "global", Form::Choice(vec![("off", "不一样的撤掉重挂"), ("on", "已挂的不动，新挂的按新设置")]), "改设置只对新挂的生效",
          "关 = 改了价格、份数、档位或把签名到期改早，已挂的单里和新设置不一样的撤掉重挂（排队位置会丢）。开 = 已挂的留到各自开场，新设置只管之后新挂的。\
           撤单时间不签在单里，改了对已挂的单也马上生效。关掉一张卡、周末不挂这类“这场不该挂”的照样撤。"),
        s("PREOPEN_MAX_OPEN_USD", "global", Form::Number(vec!["0", "1000", "5000", "7000", "20000"], "$", "不限"), "预挂资金上限",
          "0～1000000。每场双边预留 价格 × 份数 × 2，合计不超过这个数；撤掉且没成交的场次立即释放。"),
        s("PREOPEN_PRICE_CENTS", "levels", Form::Number(vec!["45", "47", "48", "49", "50"], "¢", ""), "第一档价格", "1～50，整数分。涨跌两边都按这个价挂买单。"),
        s("PREOPEN_SHARES", "levels", Form::Number(vec!["5", "10", "20", "50", "100"], "份", ""), "第一档每边份数", "1～500，每边不少于 $1。"),
        s("PREOPEN_LEVELS", "levels", Form::Text(vec!["", "48x20", "48x20,47x40", "48x10,47x20,46x40", "48x10,47x20,46x40,43x40,40x40"], "只挂第一档"), "更深的价格档位",
          "第 2 档起，写成 价格x份数，逗号分隔、价格逐档递减、最多再 15 档，如 48x20,47x40。每档单独一条记录、单独结算。"),
        s("PREOPEN_CANCEL_SECONDS", "timing", Form::Number(vec!["3", "5", "10", "15", "20", "30", "60"], "秒", ""), "开场前几秒撤单",
          "2～900，至少比签名到期多 1 秒。到点发出撤单，之后到签名到期前每 2 秒催一次。改了对已挂的单马上生效。"),
        s("PREOPEN_EXPIRY_SECONDS", "timing", Form::Number(vec!["1", "2", "5", "10", "15", "30"], "秒", ""), "签名开场前几秒到期",
          "1～600，至少比撤单少 1 秒。撤单发不出去时的兜底：过了这一刻交易所合约不再撮合。到期时间签在单里：改小不撤已挂的单；改大会把已挂的撤掉重挂（“改设置只对新挂的生效”开着时不撤）。"),
        s("PREOPEN_ENTRY_SECONDS", "timing", Form::Number(vec!["150", "180", "240", "300"], "秒", ""), "距开场不足几秒不再新挂",
          "至少比撤单多 60 秒、至多 3600。Predict 不收有效期不足 2 分钟的单，所以最晚在签名到期前 125 秒新挂，填得更近也按这个算。"),
        s("PREOPEN_US_PRE_CANCEL_SECONDS", "timing", Form::Number(vec!["0", "10", "20", "30", "60", "120"], "秒", "跟各卡一样"), "美股盘前场次：开场前几秒撤单",
          "只管 12 张美股卡在纽约 04:00–09:30 开始的场次，比卡自己的撤单时间优先。"),
        s("PREOPEN_OWN_MARKETS", "cards", Form::Cards, "哪几张卡单独设置",
          "点亮的卡可以有自己的第一档价格和份数、更深的档位、撤单、到期、新挂截止、提前时间；没填的跟所有卡一样。取消点亮后它存的值留着但不起作用。"),
        s("LIVE_MAX_ORDER_USD", "risk", Form::Number(vec!["20", "50", "100", "200", "500"], "$", ""), "单笔上限", "1～1000000。一张单的 价格 × 份数 超过这个数就不下。"),
        s("LIVE_MAX_DAILY_LOSS_USD", "risk", Form::Number(vec!["0", "50", "100", "200", "500"], "$", "不限"), "账户当日亏损停机线",
          "北京时间当天已结算亏到这个数：停掉全部新单并撤掉挂单，北京时间 0 点自动恢复；想当天恢复就把线改大或改成 0。"),
        s("PREOPEN_MAX_DAILY_LOSS_USD", "risk", Form::Number(vec!["0", "50", "100", "200", "300", "500"], "$", "不设"), "预挂当日止损线",
          "只算预挂自己当天已结算的盈亏。触发后全部撤单、当天不再挂；后面赚回来也不会自己恢复。想当天恢复：改大（比原来的线和今天已亏的都大）或改成 0。"),
        s("PREOPEN_CARD_MAX_DAILY_LOSS_USD", "risk", Form::Number(vec!["0", "20", "50", "100", "200", "300"], "$", "不设"), "每张卡的当日止损线",
          "每张卡各算各的：亏到这条线只停这张卡今天的场次，明天的留着。各卡可以在下面的表里单独改，或设成“不停”。"),
        s("PREOPEN_APP_AUTO", "limits", Form::Choice(vec![("on", "自动（照 Predict 报的）"), ("off", "不自动")]), "按 Predict 报的限额自动定速",
          "照 Predict 每个应答里报的限额定速：下单、撤单和读订单按 Trading，读市场和分类按 General，只用八成，并给别的 Key 留出份额。"),
        s("PREOPEN_APP_TRADING_PER_MIN", "limits", Form::Number(vec!["0", "500", "2000", "5000"], "次/分钟", "不填"), "Predict 限额：Trading",
          "照抄 Predict 开发者后台 Rate limits 页上 Trading 的每分钟次数；一般不用填。和 General 两项都填了才生效；填得比 Predict 应答里报的大时按报的。"),
        s("PREOPEN_APP_GENERAL_PER_MIN", "limits", Form::Number(vec!["0", "250", "1000", "5000"], "次/分钟", "不填"), "Predict 限额：General", "同一页上 General 的每分钟次数。"),
        s("PREOPEN_APP_OTHER_KEYS", "limits", Form::Number(vec!["0", "1", "2", "3"], "把", "没有"), "同一个 App 里别的程序用几把 Key",
          "Predict 的限额按 App 共用。旧机器人或别的程序也用这个 App 时填它们的 Key 数，会按每把给它们留出额度；预挂单独用一个 App 时填 0。"),
        s("PREOPEN_RATE_PER_MIN", "limits", Form::Number(vec!["0", "220", "240", "300"], "次/分钟", "按默认节拍"), "预挂 Key 的最低节拍",
          "0 或 60～1000。没有限额信息时每把 Key 每分钟最多发多少个请求；默认 220。"),
        s("LIVE_AUTO_REDEEM", "misc", onoff(), "自动领取赢的持仓",
          "市场结算后自动在链上领取赢的一边：每 10 分钟查一次，刚结算赢了的约 20 秒内就领。签名钱包需要一点 BNB 付 gas。"),
        s("LIVE_REDEEM_MIN_USD", "misc", Form::Number(vec!["0", "0.5", "1", "2", "5"], "$", "都领"), "小额赢单暂不领取", "0～1000。价值低于这个数的先不领，省 gas；调低后下一轮就领。"),
        s("LIVE_REDEEM_MAX_GWEI", "misc", Form::Number(vec!["1", "3", "10", "20"], "gwei", "不限"), "领取时的 gas 价上限", "0～10000。链上 gas 价高于这个数时先不领。"),
        s("LIVE_NOTIFY", "misc", onoff(), "Telegram 普通通知", "关了以后仍会发重要提醒：止损触发、停住不动、领取失败、账本写不进、对账不符。"),
        s("LIVE_ORPHAN_CANCEL", "misc", onoff(), "自动撤掉没有记录的预挂单", "本程序自己发过、账本里却没有记录的挂单，2 分钟后自动撤掉。别的程序（比如旧机器人）挂的单从不自动撤，只提醒并先停止新挂。"),
        s("PREOPEN_RECONCILE", "misc", onoff(), "每小时对账", "拿 Predict 的成交记录和账本逐场核对，对不上就提醒；只提醒，不改账。"),
        s("LAB", "lab", Form::Choice(vec![("on", "开：只记账，不发真实订单"), ("off", "关")]), "三组模拟",
          "照《BTC 5 分钟盘前做市方案》跑 A、B、C 三组和 A 组的同时点对照，各记一本账。只读公开行情和成交，绝不发真实订单，和预挂互不影响。关掉再开，规则没变就接着记。"),
        s("LAB_SHARES", "lab", Form::Number(vec!["20", "40", "120"], "份", ""), "每一侧最多份数", "1～10000。四组都一样；已成交的和还挂着的一起算。"),
        s("LAB_A_CENTS", "lab", Form::Number(vec!["47", "48", "49"], "¢", ""), "A 组：双边价", "两边都按这个价挂。同时点对照用同一个价。"),
        s("LAB_B_CENTS", "lab", Form::Text(vec!["50,51", "50", "50,51,52"], "不能空"), "B 组：首单只挂哪几个价", "估价 = 两侧合计 − 反向参考价，落在这几个价里才挂；50～53¢ 里没写的只观察。"),
        s("LAB_PAIR_CENTS", "lab", Form::Number(vec!["98", "99"], "¢", ""), "B 组：两侧合计不超过", "50～100。反向单的限价 = 这个数 − 主侧成交价。"),
        s("LAB_Q_SECONDS", "lab", Form::Number(vec!["60", "120", "300"], "秒", ""), "B 组：参考价看最近几秒的成交", "10～3600。这段时间里没有反向成交就不挂。"),
        s("LAB_C_CENTS", "lab", Form::Number(vec!["46", "47", "48"], "¢", ""), "C 组：挂单价", "顺势那一边只挂一次。"),
        s("LAB_C_BP", "lab", Form::Text(vec!["5-25", "10-25"], "不能空"), "C 组：偏离范围", "单位 bp（0.01%），写成 5-25。快线比慢线高（低）这么多才挂。"),
        s("LAB_A_MAX_ROUNDS", "lab", Form::Number(vec!["100", "300"], "场", ""), "A 组：最多同时开着几场", "1～2000。提前 24 小时挂满是 288 场，再加等结果的几场。"),
        s("LAB_A_MAX_RISK_USD", "lab", Form::Number(vec!["2000", "6000"], "$", ""), "A 组：合计最差亏多少", "每场按只成交输的那一边算，48¢ × 40 份是 19.2。"),
        s("LAB_MAX_ROUNDS", "lab", Form::Number(vec!["3", "6", "10"], "场", ""), "B、C、同时点对照：最多同时开着几场", "三组各算各的。出了结果才算关掉。"),
        s("LAB_MAX_RISK_USD", "lab", Form::Number(vec!["60", "150", "300"], "$", ""), "B、C、同时点对照：合计最差亏多少", "三组各算各的。单边 51¢ × 40 份最差亏 20.4。"),
    ]
}

/// 一张卡自己的八项设置。
fn own(id: CardId) -> Vec<Setting> {
    let card = id.get();
    let (stem, name) = (card.own, card.own_name());
    let s = |part: &str, page: &'static str, form: Form, label: &str, hint: &str| Setting {
        key: format!("PREOPEN_{stem}_{part}"),
        label: format!("{name}：{label}"),
        hint: hint.into(),
        page,
        form,
        card: Some(id),
    };
    vec![
        s(
            "PRICE_CENTS",
            "cards",
            Form::Number(vec!["0", "45", "46", "47", "48", "49"], "¢", SAME),
            "第一档价格",
            "0 或 1～50。要比它后面的档位高。",
        ),
        s(
            "SHARES",
            "cards",
            Form::Number(vec!["0", "10", "20", "30", "50", "100"], "份", SAME),
            "第一档每边份数",
            "0 或 1～500，每边不少于 $1。",
        ),
        s(
            "DEEP_LEVELS",
            "cards",
            Form::Text(vec!["", "none", "43x40", "43x80,40x80"], SAME),
            "更深的价格档位",
            "第 2 档起，如 43x40,40x80；none = 只挂第一档。",
        ),
        s(
            "CANCEL_SECONDS",
            "cards",
            Form::Number(vec!["0", "3", "5", "10", "20", "30", "60"], "秒", SAME),
            "开场前几秒撤单",
            "0 或 2～900，至少比它自己的签名到期多 1 秒。",
        ),
        s(
            "EXPIRY_SECONDS",
            "cards",
            Form::Number(vec!["0", "1", "2", "5", "10", "15", "30"], "秒", SAME),
            "签名开场前几秒到期",
            "0 或 1～600，至少比它自己的撤单少 1 秒。",
        ),
        s(
            "ENTRY_SECONDS",
            "cards",
            Form::Number(vec!["0", "150", "180", "240", "300"], "秒", SAME),
            "距开场不足几秒不再新挂",
            "0，或至少比它自己的撤单多 60 秒、至多 3600。",
        ),
        s(
            "AHEAD_MINUTES",
            "cards",
            Form::Number(vec!["0", "30", "60", "120", "240", "1440"], "分钟", SAME),
            "只挂几分钟内开始的场次",
            "0 或 3～1440。",
        ),
        s(
            "MAX_DAILY_LOSS_USD",
            "risk",
            Form::Text(vec!["0", "off", "50", "100", "200", "300", "500", "1000"], SAME),
            "当日止损线",
            "0 = 跟所有卡一样；off = 这张卡不停；1～100000000 = 这张卡自己的线（$）。",
        ),
    ]
}

static ALL: LazyLock<Vec<Setting>> = LazyLock::new(|| {
    let mut out = general();
    for id in own_table() {
        out.extend(own(id));
    }
    out.push(Setting {
        key: "PREOPEN_BTC5_LEVELS".into(),
        label: "BTC 5 分钟：整串价格档位（旧写法）".into(),
        hint: "留着兼容：第一档在前，如 47x10,43x40。上面三项填了的盖在它之上。".into(),
        page: "cards",
        form: Form::Text(vec!["", "47x10", "47x10,43x40"], "不用"),
        card: CardId::of_key("BTC-5M"),
    });
    out
});

pub fn all() -> &'static [Setting] {
    &ALL
}

pub fn find(key: &str) -> Option<&'static Setting> {
    ALL.iter().find(|s| s.key == key)
}

/// 这一项现在生效的值，写法和设置本身一样。
pub fn value_of(c: &Config, key: &str) -> String {
    let flag = |b: bool| if b { "on" } else { "off" }.to_string();
    let usd = |v: crate::util::num::Usd| decimal_text(v.0);
    let milli = |v: i64| decimal_text(v as i128 * (WEI / 1000));
    let p = &c.preopen;
    if let Some(v) = c.lab.value_of(key) {
        return v;
    }
    match key {
        "PREOPEN_15M" => flag(p.enabled),
        "LIVE" => c.live_mode.spec().into(),
        "PREOPEN_MARKETS" => p.markets.spec(),
        "PREOPEN_WEEKEND" => p.weekend_mode.spec().into(),
        "PREOPEN_WEEKEND_MARKETS" => p.weekend_pick.map_or("all".into(), |s| s.spec()),
        "PREOPEN_US_HOURS" => p.us_hours.spec(),
        "PREOPEN_OPEN_QUIET_MINUTES" => p.open_quiet_min.to_string(),
        "PREOPEN_LIMIT_GAP_PCT" => milli(p.limit_gap_milli),
        "PREOPEN_PREDICT_PROTOCOL" => flag(p.predict_protocol),
        "PREOPEN_AHEAD_MINUTES" => p.timing.ahead_min.to_string(),
        "PREOPEN_DEEP_AHEAD_MINUTES" => (if p.deep_ahead_min == p.timing.ahead_min { 0 } else { p.deep_ahead_min }).to_string(),
        "PREOPEN_BALANCE_CAP" => flag(p.balance_cap),
        "PREOPEN_KEEP_PLACED" => flag(p.keep_placed),
        "PREOPEN_MAX_OPEN_USD" => usd(p.max_open),
        "PREOPEN_PRICE_CENTS" => p.levels[0].price.to_string(),
        "PREOPEN_SHARES" => p.levels[0].shares.to_string(),
        "PREOPEN_LEVELS" => ladder_text(&p.levels[1..]),
        "PREOPEN_CANCEL_SECONDS" => p.timing.cancel_s.to_string(),
        "PREOPEN_EXPIRY_SECONDS" => p.timing.expiry_s.to_string(),
        "PREOPEN_ENTRY_SECONDS" => p.timing.entry_s.to_string(),
        "PREOPEN_US_PRE_CANCEL_SECONDS" => p.us_pre_cancel_s.to_string(),
        "PREOPEN_OWN_MARKETS" => p.own_picked.spec(),
        "LIVE_MAX_ORDER_USD" => usd(c.max_order),
        "LIVE_MAX_DAILY_LOSS_USD" => usd(c.max_daily_loss),
        "PREOPEN_MAX_DAILY_LOSS_USD" => usd(c.preopen_max_daily_loss),
        "PREOPEN_CARD_MAX_DAILY_LOSS_USD" => usd(c.card_max_daily_loss),
        "PREOPEN_APP_AUTO" => flag(p.app_auto),
        "PREOPEN_APP_TRADING_PER_MIN" => p.app_trading.to_string(),
        "PREOPEN_APP_GENERAL_PER_MIN" => p.app_general.to_string(),
        "PREOPEN_APP_OTHER_KEYS" => c.app_other_keys.to_string(),
        "PREOPEN_RATE_PER_MIN" => c.preopen_rate_per_min.to_string(),
        "LIVE_AUTO_REDEEM" => flag(c.auto_redeem),
        "LIVE_REDEEM_MIN_USD" => usd(c.redeem_min),
        "LIVE_REDEEM_MAX_GWEI" => milli(c.redeem_max_gwei_milli),
        "LIVE_NOTIFY" => flag(c.notify),
        "LIVE_ORPHAN_CANCEL" => flag(c.orphan_cancel),
        "PREOPEN_RECONCILE" => flag(c.reconcile),
        "PREOPEN_BTC5_LEVELS" => CardId::of_key("BTC-5M").and_then(|id| p.own_of(id)).map_or(String::new(), |o| ladder_text(&o.whole)),
        _ => own_value(c, key).unwrap_or_default(),
    }
}

fn own_part(key: &str) -> Option<(CardId, &str)> {
    let rest = key.strip_prefix("PREOPEN_")?;
    CARDS.iter().enumerate().find_map(|(i, c)| rest.strip_prefix(c.own)?.strip_prefix('_').map(|part| (CardId(i as u8), part)))
}

fn own_value(c: &Config, key: &str) -> Option<String> {
    let (id, part) = own_part(key)?;
    if part == "MAX_DAILY_LOSS_USD" {
        return Some(match c.card_lines[id.0 as usize] {
            None => "0".into(),
            Some(v) if v.is_zero() => "off".into(),
            Some(v) => decimal_text(v.0),
        });
    }
    let own = c.preopen.own_of(id).cloned().unwrap_or_default();
    Some(match part {
        "PRICE_CENTS" => own.price.to_string(),
        "SHARES" => own.shares.to_string(),
        "DEEP_LEVELS" => match own.deep {
            None => String::new(),
            Some(d) if d.is_empty() => "none".into(),
            Some(d) => ladder_text(&d),
        },
        "CANCEL_SECONDS" => own.cancel_s.to_string(),
        "EXPIRY_SECONDS" => own.expiry_s.to_string(),
        "ENTRY_SECONDS" => own.entry_s.to_string(),
        "AHEAD_MINUTES" => own.ahead_min.to_string(),
        _ => return None,
    })
}

/// 留 0 / 留空的单独设置实际按什么跑；自己有值的返回 None。
pub fn inherited(c: &Config, key: &str) -> Option<String> {
    let (id, part) = own_part(key)?;
    let value = own_value(c, key)?;
    if !matches!(value.as_str(), "" | "0") {
        return None;
    }
    let (t, levels) = (c.preopen.timing(id, None), c.preopen.levels_for(id));
    Some(match part {
        "PRICE_CENTS" => levels[0].price.to_string(),
        "SHARES" => levels[0].shares.to_string(),
        "DEEP_LEVELS" if levels.len() == 1 => "none".into(),
        "DEEP_LEVELS" => ladder_text(&levels[1..]),
        "CANCEL_SECONDS" => t.cancel_s.to_string(),
        "EXPIRY_SECONDS" => t.expiry_s.to_string(),
        "ENTRY_SECONDS" => t.entry_s.to_string(),
        "AHEAD_MINUTES" => t.ahead_min.to_string(),
        "MAX_DAILY_LOSS_USD" => decimal_text(c.card_max_daily_loss.0),
        _ => return None,
    })
}

/// 给控制台的完整描述。
pub fn describe(c: &Config, saved: &super::Env) -> Value {
    Value::Array(
        ALL.iter()
            .map(|s| {
                let form = match &s.form {
                    Form::Choice(list) => json!({"kind": "choice", "options": list}),
                    Form::Cards => json!({"kind": "cards"}),
                    Form::Number(presets, unit, zero) => json!({"kind": "number", "presets": presets, "unit": unit, "zero": zero}),
                    Form::Text(presets, empty) => json!({"kind": "text", "presets": presets, "empty": empty}),
                };
                json!({
                    "key": s.key, "label": s.label, "hint": s.hint, "page": s.page, "form": form,
                    "card": s.card.map(|id| id.get().key),
                    "value": value_of(c, &s.key),
                    "inherited": inherited(c, &s.key),
                    "saved": saved.contains_key(&s.key),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Env;

    /// 每个设置的当前值和每个常用值都能读回去，含义不变。
    #[test]
    fn every_value_round_trips() {
        let base = Config::from_env(&Env::new()).unwrap();
        for s in all() {
            let now = value_of(&base, &s.key);
            let mut env = Env::new();
            env.insert(s.key.clone(), now.clone());
            env.insert("PREOPEN_15M".into(), if s.key == "PREOPEN_15M" { now.clone() } else { "on".into() });
            let c = Config::from_env(&env).unwrap_or_else(|e| panic!("{} = {now}: {e}", s.key));
            assert_eq!(value_of(&c, &s.key), now, "{}", s.key);
            let presets: Vec<&str> = match &s.form {
                Form::Choice(o) => o.iter().map(|(v, _)| *v).collect(),
                Form::Number(p, ..) | Form::Text(p, _) => p.clone(),
                Form::Cards => vec!["all", "none", "btc,btc5"],
            };
            for v in presets {
                let mut env = Env::new();
                env.insert("PREOPEN_15M".into(), "on".into());
                env.insert("PREOPEN_OWN_MARKETS".into(), "all".into());
                // 需要私钥、或要和别的值一起改才合得上的，不在这里单独试
                if s.key == "LIVE" {
                    continue;
                }
                if s.key.ends_with("_CANCEL_SECONDS") && v.parse::<i64>().is_ok_and(|n| n > 0 && n <= 10) {
                    env.insert("PREOPEN_EXPIRY_SECONDS".into(), "1".into());
                }
                if s.key.ends_with("EXPIRY_SECONDS") {
                    env.insert("PREOPEN_CANCEL_SECONDS".into(), "60".into());
                }
                if s.key.ends_with("_AHEAD_MINUTES") || s.key == "PREOPEN_AHEAD_MINUTES" {
                    env.insert("PREOPEN_DEEP_AHEAD_MINUTES".into(), "0".into());
                }
                env.insert(s.key.clone(), v.into());
                let c = Config::from_env(&env).unwrap_or_else(|e| panic!("{} = {v}: {e}", s.key));
                // 更深档位的提前时间和第一档相同时写成 0
                let want = if s.key == "PREOPEN_DEEP_AHEAD_MINUTES" && v == "1440" { "0" } else { v };
                assert_eq!(value_of(&c, &s.key), want, "{}", s.key);
            }
        }
    }

    #[test]
    fn inherited_values_show_what_is_in_force() {
        let mut env = Env::new();
        env.insert("PREOPEN_LEVELS".into(), "48x20".into());
        env.insert("PREOPEN_BTC5_CANCEL_SECONDS".into(), "30".into());
        let c = Config::from_env(&env).unwrap();
        assert_eq!(inherited(&c, "PREOPEN_BTC5_CANCEL_SECONDS"), None);
        assert_eq!(inherited(&c, "PREOPEN_BTC5_DEEP_LEVELS").as_deref(), Some("48x20"));
        assert_eq!(inherited(&c, "PREOPEN_ETH5_CANCEL_SECONDS").as_deref(), Some("20"));
        assert_eq!(inherited(&c, "PREOPEN_MARKETS"), None);
    }

    #[test]
    fn stems_do_not_collide() {
        // BTC1D / BTC1H / BTC15 / BTC5 互不为前缀冲突
        assert_eq!(own_part("PREOPEN_BTC15_SHARES").unwrap().0.get().key, "BTC-15M");
        assert_eq!(own_part("PREOPEN_BTC1D_SHARES").unwrap().0.get().key, "BTC-1D");
        assert_eq!(own_part("PREOPEN_BTC5_LEVELS").unwrap().1, "LEVELS");
        assert!(own_part("PREOPEN_MARKETS").is_none());
    }
}
