//! 只能在配置文件里写的变量，和拼错变量名的检查。控制台里能改的在 `keys.rs`。

use super::keys;
use super::read::Env;

/// （名字, 默认, 说明）。按这里的顺序写进参数说明。
pub const FILE_ONLY: &[(&str, &str, &str)] = &[
    ("DRY_RUN", "true", "模拟运行：照常发现场次、过风控、签名、记账，但任何写请求都不出这个进程。只有明确写 false 才关"),
    ("LIVE_TRADING_ALLOWED", "on", "真实交易的硬开关：off 时控制台打不开实盘"),
    ("LIVE_CONFIRM", "", "实盘二次确认：把下单地址完整抄一遍才会真实下单（check 命令会显示下单地址）"),
    ("PREDICT_PRIVATE_KEY", "", "签名钱包私钥。放在单独的文件里，见“密钥放哪里”"),
    ("PREDICT_ACCOUNT", "", "Predict 智能账户地址；直接用钱包交易时留空"),
    ("PREDICT_API_KEY", "", "Predict 接口 Key"),
    ("PREOPEN_API_KEY", "", "预挂专用的接口 Key；填了就只用它"),
    ("PREOPEN_API_KEYS", "", "多把 Key，逗号分隔，最多 8 把备用。限额按 App 共用，同一个 App 的多把 Key 不会变快"),
    ("PREDICT_CHAIN_ID", "56", "56 = 正式网，97 = 测试网（新开的场次、链接写法和正式网不同）"),
    ("PREDICT_API_BASE", "按链自动", "接口地址，一般不用填"),
    ("BSC_RPC_URL", "3 个公共节点", "BNB 链节点，几个用逗号隔开，一个不通自动换下一个"),
    ("PREDICT_RATE_PER_MIN", "220", "读不到限额信息时每把 Key 每分钟最多几个请求；0 = 不定速（官方窗口和给撤单留的额度照守）"),
    ("LIVE_ORDERS_PAGE", "50", "读挂单列表一页几条，10～150。单子上千时填 150，快照快三倍、省额度"),
    ("PREOPEN_POLL_SECONDS", "5", "几秒读一次账户快照，1～60；单子多时自动放慢"),
    ("PREOPEN_SERIES_SCAN", "on", "用系列接口补找漏掉的场次"),
    ("LIVE_REDEEM_ALL", "off", "on = 账户里全部赢的持仓都领；off = 只领本程序成交过的市场"),
    ("ADMIN_USER_ID", "0", "Telegram 管理员的数字编号，只认这一个人"),
    ("TELEGRAM_BOT_TOKEN", "", "Telegram Bot 的 Token。要给本程序单独建一个 Bot，不能和旧机器人共用"),
    ("WEB_BIND", "127.0.0.1:8787", "控制台监听的地址；off = 不开。远程访问的做法见部署说明，不要直接改成 0.0.0.0"),
    ("WEB_USER", "admin", "控制台用户名"),
    ("WEB_PASSWORD_HASH", "", "控制台口令的哈希，用 hash-password 命令生成；空 = 登录不了"),
    ("WEB_VIEWER_PASSWORD_HASH", "", "只读口令的哈希：能看不能改"),
    ("WEB_SESSION_HOURS", "168", "登录一次管多少小时"),
    ("WEB_ALLOWED_HOSTS", "", "从别的域名访问控制台时写上域名，逗号分隔"),
    ("WEB_ALLOW_PLAIN", "off", "允许控制台不加密地监听本机以外的地址；只在可信的内网里用"),
    ("DATA_DIR", "./data", "账本放哪个目录"),
    ("PREOPEN_DB", "DATA_DIR/preopen.sqlite3", "真实账本的文件"),
    ("PREOPEN_DRY_DB", "DATA_DIR/preopen.dry.sqlite3", "模拟运行的账本，永远和真实账本分开"),
    ("DB_SYNC", "full", "full = 每次提交等落盘，断电也不丢下单记录；normal = 快一点，断电可能丢最后几条"),
    ("BACKUP_DIR", "DATA_DIR/backups", "备份目录"),
    ("BACKUP_KEEP", "14", "留几份备份（每 6 小时一份）"),
    ("LOG_DIR", "", "按天写日志文件的目录；空 = 只写标准输出（systemd 会收）"),
    ("LOG_KEEP_DAYS", "14", "日志文件留几天"),
    ("LOG_LEVEL", "info", "日志级别：debug、info、warn、error"),
    ("SECRETS_DIR", "", "密钥目录：里面和变量同名的文件就是它的值"),
    ("CORE_THREADS", "0", "交易线程数；0 = 按核数自动（撤单另有专用线程）"),
    ("CANCEL_CPU", "", "把撤单线程绑在哪个核上（0 起）；空 = 不绑"),
    ("CANCEL_SPIN_US", "200", "撤单时刻前最后几微秒改成空转等，0～2000；越大越准、越费一点 CPU"),
    ("HOLIDAYS_CN", "内置到 2028-01-01", "上交所休市日，如 2026-10-01..2026-10-07,2027-01-01"),
    ("HOLIDAYS_HK", "内置到 2028-01-01", "港交所休市日"),
    ("HOLIDAYS_KR", "内置到 2028-01-01", "韩交所休市日"),
    ("HK_HALF_DAYS", "内置到 2027-12-31", "港股半日市"),
    ("KR_LATE_DAYS", "2026-11-19", "韩股整天推迟一小时的日子（高考日）"),
    ("KR_LATE_OPEN_DAYS", "auto", "韩股推迟开盘、收盘不变的日子；auto = 每年第一个交易日"),
    ("CME_EARLY_DAYS", "内置到 2027-11-26", "黄金、原油提前收盘的日子"),
    ("CME_CLOSED_DAYS", "内置到 2027-12-24", "黄金、原油整天休市的日子"),
    ("HOLIDAYS_US", "内置到 2027-12-24", "美股休市日"),
    ("US_HALF_DAYS", "内置到 2027-11-26", "美股 13:00 提前收盘的日子"),
    ("LAB_MARKET", "BTC-5M", "三组模拟看哪个市场，只能是比特币的卡。方案只针对 BTC 5 分钟；测试网没有 5 分钟场，可以写 BTC-1H 试跑"),
    ("LAB_API_KEY", "", "三组模拟单独用的接口 Key；空 = 和预挂共用，额度排在预挂后面"),
    ("LAB_DB", "DATA_DIR/lab.sqlite3", "三组模拟的账本，和实盘账本分开"),
    ("LAB_NODE", "", "这台机器叫什么（如 东京、新加坡），两地比延迟时用"),
    ("LAB_WATCH", "moonboi2、relentless3 的地址", "对照账户，写成 名字=0x地址，逗号分隔。只看它们的公开成交，核对预测说中没有"),
    ("LAB_OWN", "", "自己的账户地址，逗号分隔：算反向参考价时剔除。PREDICT_ACCOUNT 和实盘的下单地址自动算在内"),
    ("LAB_PREDICT_WS", "wss://ws.predict.fun/ws", "Predict 盘口推送的地址；off = 不用推送，改成每 5 秒查一次"),
    ("LAB_BINANCE_WS", "两个官方地址", "币安秒线推送的地址，几个用逗号隔开，一个不通换下一个"),
    ("LAB_BINANCE_API", "两个官方地址", "币安历史秒线的地址，补缺的几秒时用"),
];

/// 旧机器人用、本程序用不到的：配置照搬过来时不用提醒。
const OLD: &[&str] = &[
    "LIVE_MAX_OPEN_USD",
    "LIVE_READ_LEND",
    "LIVE_TAKER_WAIT_SECONDS",
    "LIVE_WALLET_KEY",
    "PREDICT_BOOK_API_KEY",
    "PREDICT_COLD_POLL_SECONDS",
    "PREDICT_FEE_BPS",
    "PREDICT_GATEWAY",
    "PREDICT_GRAPHQL",
    "PREDICT_MIN_EDGE_CENTS",
    "PREDICT_ORDER_TYPES",
    "PREDICT_POLL_SECONDS",
    "PREDICT_REF_CODE",
    "PREDICT_SITE",
    "PREDICT_SLUGS",
    "PREDICT_TRADE_USD",
    "PREDICT_WS_URL",
    "PREOPEN_EXCLUSIVE",
    "WEB_BASE_URL",
    "WEB_CONTROL_KEY",
    "WEB_PORT",
    "WEB_TOKEN",
    "WEB_TRUST_PROXY",
];

fn known(name: &str) -> bool {
    let base = name.strip_suffix("_FILE").unwrap_or(name);
    keys::find(base).is_some() || FILE_ONLY.iter().any(|x| x.0 == base) || OLD.contains(&base)
}

/// 两个名字差几个字母（增、删、改各算一）。
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut corner = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (row[j] + 1).min(row[j + 1] + 1).min(corner + usize::from(x != *y));
            corner = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[b.len()]
}

/// 看起来是写给本程序、却没有这个变量的名字，多半是拼错了：不提醒的话，写错的止损线会悄悄不起作用。
pub fn unknown(env: &Env) -> Vec<String> {
    const MINE: [&str; 8] = ["PREOPEN_", "LIVE_", "PREDICT_", "WEB_", "BACKUP_", "CANCEL_", "HOLIDAYS_", "LAB_"];
    env.keys()
        .filter(|k| MINE.iter().any(|p| k.starts_with(p)) && !known(k))
        .map(|k| {
            let all = keys::all().iter().map(|s| s.key.as_str()).chain(FILE_ONLY.iter().map(|x| x.0));
            match all.map(|n| (distance(k, n), n)).min().filter(|(d, _)| *d <= 3) {
                Some((_, near)) => format!("{k}（是不是 {near}？）"),
                None => k.clone(),
            }
        })
        .collect()
}

/// 值写得看不懂的开关：按默认处理，但要说出来。
pub fn odd_switches(env: &Env) -> Vec<String> {
    const SWITCHES: [&str; 12] = [
        "LAB",
        "WEB_ALLOW_PLAIN",
        "DRY_RUN",
        "LIVE_TRADING_ALLOWED",
        "LIVE_AUTO_REDEEM",
        "LIVE_REDEEM_ALL",
        "LIVE_NOTIFY",
        "LIVE_ORPHAN_CANCEL",
        "PREOPEN_RECONCILE",
        "PREOPEN_SERIES_SCAN",
        "PREOPEN_KEEP_PLACED",
        "PREOPEN_PREDICT_PROTOCOL",
    ];
    SWITCHES
        .iter()
        .filter(|n| !super::read::plain_switch(env, n))
        .map(|n| format!("{n}={}", crate::util::text::brief(env[*n].trim(), 24)))
        .collect()
}

/// 参数说明的正文（Markdown），由程序自己生成，保证和代码一致。
pub fn document() -> String {
    let mut out = String::from(
        "# 参数说明\n\n\
         这一页由程序生成（`UPDATE_DOCS=1 cargo test --test docs`），和代码保持一致。\n\n\
         - 变量写在 `/etc/predict-preopen/preopen.env`，一行一个 `名字=值`。\n\
         - 第二部分的设置都能在控制台里改，改了马上生效并存进账本；**控制台保存的值盖过文件里的值**，点“恢复默认”就回到文件里的值。\n\
         - 变量名、默认值、继承关系和校验规则沿用原项目，旧的配置可以直接搬过来；标 ★ 的是新增的。\n\
         - 有变量读不通时进安全模式：不下新单，已挂的照样撤，控制台和提醒照常。\n\n\
         ## 一、只能在文件里写的\n\n| 变量 | 默认 | 说明 |\n|---|---|---|\n",
    );
    const NEW: [&str; 24] = [
        "WEB_ALLOW_PLAIN",
        "DRY_RUN",
        "LIVE_CONFIRM",
        "PREDICT_API_BASE",
        "PREOPEN_SERIES_SCAN",
        "LIVE_REDEEM_ALL",
        "WEB_BIND",
        "WEB_USER",
        "WEB_PASSWORD_HASH",
        "WEB_VIEWER_PASSWORD_HASH",
        "WEB_SESSION_HOURS",
        "WEB_ALLOWED_HOSTS",
        "DATA_DIR",
        "PREOPEN_DRY_DB",
        "DB_SYNC",
        "BACKUP_DIR",
        "BACKUP_KEEP",
        "LOG_DIR",
        "LOG_KEEP_DAYS",
        "SECRETS_DIR",
        "CORE_THREADS",
        "CANCEL_CPU",
        "CANCEL_SPIN_US",
        "HOLIDAYS_US",
    ];
    for (name, default, hint) in FILE_ONLY {
        let star = if NEW.contains(name) || *name == "US_HALF_DAYS" || name.starts_with("LAB_") { " ★" } else { "" };
        let shown = if default.is_empty() { "（空）".to_string() } else { format!("`{default}`") };
        out += &format!("| `{name}`{star} | {shown} | {hint} |\n");
    }
    out += "\n## 二、控制台里也能改的\n";
    let base = super::Config::from_env(&Env::new()).expect("默认配置");
    let pages = [
        ("run", "开关"),
        ("markets", "挂哪些市场、哪些时段"),
        ("global", "范围和资金"),
        ("levels", "价格档位"),
        ("timing", "撤单时间"),
        ("cards", "单独设置"),
        ("risk", "风控"),
        ("limits", "接口额度"),
        ("misc", "其他"),
        ("lab", "三组模拟"),
    ];
    let clean = |t: &str| t.replace('\n', " ").replace('|', "｜");
    for (page, title) in pages {
        out += &format!("\n### {title}\n\n| 变量 | 默认 | 说明 |\n|---|---|---|\n");
        for s in keys::all().iter().filter(|s| s.page == page && s.card.is_none()) {
            let v = keys::value_of(&base, &s.key);
            let star = if s.key == "PREOPEN_APP_OTHER_KEYS" || s.key.starts_with("LAB") { " ★" } else { "" };
            out += &format!(
                "| `{}`{star} | {} | {}。{} |\n",
                s.key,
                if v.is_empty() { "（空）".into() } else { format!("`{v}`") },
                clean(&s.label),
                clean(&s.hint)
            );
        }
    }
    out += "\n### 每张卡自己的\n\n先在 `PREOPEN_OWN_MARKETS` 里点亮这张卡，下面的才起作用（止损线除外）。`<卡>` 换成右边表里的名字。\n\n| 变量 | 默认 | 说明 |\n|---|---|---|\n";
    let sample = keys::all().iter().filter(|s| s.key.starts_with("PREOPEN_ETH5_"));
    for s in sample {
        let v = keys::value_of(&base, &s.key);
        let label = s.label.split('：').nth(1).unwrap_or(&s.label);
        out += &format!(
            "| `{}` | {} | {}。{} |\n",
            s.key.replace("_ETH5_", "_<卡>_"),
            if v.is_empty() { "（空）".into() } else { format!("`{v}`") },
            clean(label),
            clean(&s.hint)
        );
    }
    out += "\n| 市场 | 设置里的短名 | 变量里的 `<卡>` |\n|---|---|---|\n";
    for id in crate::market::CardId::page_order() {
        let c = id.get();
        out += &format!("| {} | `{}` | `{}` |\n", c.tally_name(), c.short, c.own);
    }
    out += "\n`PREOPEN_BTC5_LEVELS` 是旧写法（BTC 5 分钟整串档位，第一档在前），留着兼容。\n\n\
            ## 三、旧机器人里有、这里不用的\n\n配置照搬过来不用删，程序会忽略：";
    out += &OLD.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join("、");
    out += "，以及模型、EMA、规则吃单（`RULE_*`）、行情提醒的全部变量。\n";
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misspelt_names_are_pointed_out() {
        let env: Env = [
            "PREOPEN_MAX_DAILY_LOS_USD",
            "PREOPEN_BTC5_SHARES",
            "PREDICT_PRIVATE_KEY_FILE",
            "PREOPEN_EXCLUSIVE",
            "RULE_TAKER",
            "PATH",
            "LIVE_XYZZY_ABCDEF",
        ]
        .iter()
        .map(|k| (k.to_string(), "1".to_string()))
        .collect();
        assert_eq!(unknown(&env), ["LIVE_XYZZY_ABCDEF", "PREOPEN_MAX_DAILY_LOS_USD（是不是 PREOPEN_MAX_DAILY_LOSS_USD？）"]);
        let env: Env = [("LIVE_NOTIFY", "off # 不要"), ("DRY_RUN", "true"), ("LIVE_AUTO_REDEEM", "关")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(odd_switches(&env), ["LIVE_NOTIFY=off # 不要"]);
        assert_eq!((distance("abc", "abc"), distance("abc", "abd"), distance("ab", "abcd")), (0, 1, 2));
    }
}
