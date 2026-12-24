//! 整机配置：运行模式、账户、接口 Key、风控线、控制台、通知。
//!
//! 安全默认：`DRY_RUN=true`（只模拟、不发任何写请求）；真实交易要同时满足四个条件，见 [`Config::live_problem`]。

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use zeroize::Zeroize;

use super::preopen::PreopenSettings;
use super::read::{bounded_int, bounded_usd, get, is_on, lower, not_off, plain_switch, Env};
use crate::lab::settings::LabSettings;
use crate::market::cards::{CardId, CARDS};
use crate::market::Calendar;
use crate::util::num::Usd;
use crate::util::text::{brief, redact};

/// 私钥必须小于 secp256k1 的阶。
const CURVE_ORDER: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48,
    0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

/// 决定“是谁的单”的变量：有一个不对就不打开账户。
const IDENTITY: [&str; 3] = ["PREDICT_PRIVATE_KEY", "PREDICT_ACCOUNT", "PREDICT_CHAIN_ID"];
const FIRST: [&str; 6] = ["PREDICT_PRIVATE_KEY", "PREDICT_ACCOUNT", "PREDICT_CHAIN_ID", "DRY_RUN", "LIVE", "PREOPEN_15M"];

/// 这些变量可以写成 `<名字>_FILE=<路径>`，从文件读（配合 systemd 凭据）。
pub const SECRET_NAMES: [&str; 8] = [
    "LAB_API_KEY",
    "PREDICT_PRIVATE_KEY",
    "PREOPEN_API_KEY",
    "PREOPEN_API_KEYS",
    "PREDICT_API_KEY",
    "TELEGRAM_BOT_TOKEN",
    "WEB_PASSWORD_HASH",
    "WEB_VIEWER_PASSWORD_HASH",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LiveMode {
    Off,
    Pause,
    On,
}

impl LiveMode {
    pub const fn spec(self) -> &'static str {
        match self {
            LiveMode::Off => "off",
            LiveMode::Pause => "pause",
            LiveMode::On => "on",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DbSync {
    /// 每次提交等磁盘落盘（默认）：断电也不丢下单记录。
    Full,
    /// 只保证进程崩溃不丢；断电可能丢最后几条。
    Normal,
}

/// 密钥类配置：不进 Debug、不进日志，用完清零。
#[derive(Clone, Default)]
pub struct Secrets {
    pub private_key: Option<[u8; 32]>,
    /// 预挂用的接口 Key，第一把是主 Key，其余是备用额度。
    pub api_keys: Vec<String>,
    pub telegram_token: String,
    pub rpc_urls: Vec<String>,
}

impl Drop for Secrets {
    fn drop(&mut self) {
        if let Some(k) = self.private_key.as_mut() {
            k.zeroize();
        }
        self.api_keys.iter_mut().for_each(Zeroize::zeroize);
        self.telegram_token.zeroize();
    }
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Secrets {{ 私钥: {}, 接口 Key: {} 把, Telegram: {}, 链节点: {} 个 }}",
            if self.private_key.is_some() { "已配置" } else { "没有" },
            self.api_keys.len(),
            if self.telegram_token.is_empty() { "没有" } else { "已配置" },
            self.rpc_urls.len()
        )
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AccountIdentity {
    pub chain_id: u64,
    /// Predict 智能账户地址；空 = 私钥自己的地址直接下单。
    pub account: Option<[u8; 20]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAuth {
    pub bind: Option<SocketAddr>,
    pub user: String,
    /// 管理员口令的 scrypt 哈希（`predict-preopen hash-password` 生成）。
    pub password_hash: String,
    /// 只读口令的哈希；空 = 没有只读登录。
    pub viewer_hash: String,
    pub session_hours: i64,
    /// 允许的 Host 头（防 DNS 重绑定）；本机地址总是允许。
    pub hosts: Vec<String>,
}

#[derive(Clone)]
pub struct Config {
    /// 合并后的变量（含密钥，不外传）。
    pub env: Env,
    pub preopen: PreopenSettings,
    pub calendar: Calendar,
    pub dry_run: bool,
    pub live_mode: LiveMode,
    pub live_allowed: bool,
    /// `LIVE_CONFIRM`：要用真实账户交易时，把下单地址原样写在这里。
    pub live_confirm: String,
    pub identity: AccountIdentity,
    pub secrets: Secrets,
    pub max_order: Usd,
    pub orders_page: i64,
    pub rate_per_min: i64,
    pub preopen_rate_per_min: i64,
    /// 同一个 App 里别的程序（比如仍在运行的旧机器人）的 Key 数，按它们可能用的量预留额度。
    pub app_other_keys: i64,
    pub max_daily_loss: Usd,
    pub preopen_max_daily_loss: Usd,
    pub card_max_daily_loss: Usd,
    /// 各卡自己的止损线：None = 跟所有卡一样，Some(0) = 这张卡不停。
    pub card_lines: Vec<Option<Usd>>,
    pub auto_redeem: bool,
    pub redeem_min: Usd,
    /// 领取账户上全部赢了的持仓；关着时只领本程序成交过的市场。
    pub redeem_all: bool,
    pub redeem_max_gwei_milli: i64,
    pub notify: bool,
    pub orphan_cancel: bool,
    pub reconcile: bool,
    pub admin_id: i64,
    pub api_base: String,
    pub db: PathBuf,
    pub db_sync: DbSync,
    pub backup_dir: PathBuf,
    pub backup_keep: i64,
    pub web: WebAuth,
    pub core_threads: usize,
    pub cancel_cpu: Option<usize>,
    pub cancel_spin_us: i64,
    pub series_scan: bool,
    /// 三组模拟的参数；读不通时不跑模拟，不影响交易。
    pub lab: LabSettings,
    pub lab_error: String,
    /// 安全模式：读不通的变量及原因，一行一个；空 = 正常。
    pub safe: String,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Config {{ dry_run: {}, live: {}, 预挂: {}, 卡: {:?}, {:?} }}",
            self.dry_run,
            self.live_mode.spec(),
            self.preopen.enabled,
            self.preopen.markets,
            self.secrets
        )
    }
}

fn parse_key(text: &str) -> Result<[u8; 32], String> {
    let hex = text.strip_prefix("0x").unwrap_or(text);
    let mut key = [0u8; 32];
    hex::decode_to_slice(hex, &mut key).map_err(|_| "PREDICT_PRIVATE_KEY 应为 64 位十六进制私钥".to_string())?;
    if key == [0; 32] || key >= CURVE_ORDER {
        return Err("PREDICT_PRIVATE_KEY 不是有效的私钥（超出曲线范围）".into());
    }
    Ok(key)
}

fn parse_address(name: &str, text: &str) -> Result<[u8; 20], String> {
    let mut out = [0u8; 20];
    text.strip_prefix("0x")
        .filter(|h| hex::decode_to_slice(h, &mut out).is_ok())
        .map(|_| out)
        .ok_or_else(|| format!("{name} 应为 0x 开头的 40 位十六进制地址"))
}

/// 接口 Key：主 Key 和更多的 Key；和别的用途的 Key 重复的不算。
fn api_keys(env: &Env) -> Result<Vec<String>, String> {
    let mut home = get(env, "PREOPEN_API_KEY", "").to_string();
    let mut more: Vec<String> = get(env, "PREOPEN_API_KEYS", "")
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect();
    if home.is_empty() && !more.is_empty() {
        home = more.remove(0);
    }
    if home.is_empty() {
        home = get(env, "PREDICT_API_KEY", "").to_string();
    }
    let mut out: Vec<String> = vec![];
    for key in std::iter::once(home).chain(more).filter(|k| !k.is_empty()) {
        if !key.bytes().all(|c| c.is_ascii_graphic()) {
            return Err("PREOPEN_API_KEY / PREOPEN_API_KEYS 里有不可见字符或中文，请重新复制".into());
        }
        if !out.contains(&key) {
            out.push(key);
        }
    }
    if out.len() > 9 {
        return Err(format!("PREOPEN_API_KEYS 最多 8 把（现在 {} 把）", out.len() - 1));
    }
    Ok(out)
}

/// 各卡自己的止损线：0 / 空 = 跟所有卡一样，off = 不停。
fn card_lines(env: &Env) -> Result<Vec<Option<Usd>>, String> {
    CARDS
        .iter()
        .map(|c| {
            let name = format!("PREOPEN_{}_MAX_DAILY_LOSS_USD", c.own);
            let raw = lower(env, &name, "");
            if matches!(raw.as_str(), "off" | "none") {
                return Ok(Some(Usd::ZERO));
            }
            let value = if raw.is_empty() { Some(Usd::ZERO) } else { Usd::parse(&raw) };
            match value {
                Some(v) if v.is_zero() => Ok(None),
                Some(v) if v.0 > 0 && v <= Usd::whole(100_000_000) => Ok(Some(v)),
                _ => Err(format!(
                    "{name}（{}自己的当日止损线）只能是 0 或留空（跟所有卡一样）、off（这张卡不停）或 1～100000000（$）",
                    c.own_name()
                )),
            }
        })
        .collect()
}

/// 两种写法是不是指同一个文件（`data/x` 和 `./data/x`）。文件不用已经存在。
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    let whole = |p: &std::path::Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    whole(a) == whole(b)
}

impl Config {
    pub fn from_env(env: &Env) -> Result<Config, String> {
        // 只有明确写了 false 才算关；写错字按“模拟”，不会误开真实交易
        let dry_run = !matches!(lower(env, "DRY_RUN", "true").as_str(), "false" | "0" | "off" | "no");
        let live_mode = match lower(env, "LIVE", "off").as_str() {
            "on" | "1" | "true" | "yes" => LiveMode::On,
            "pause" | "paused" | "test" => LiveMode::Pause,
            _ => LiveMode::Off,
        };
        let live_allowed = matches!(lower(env, "LIVE_TRADING_ALLOWED", "on").as_str(), "on" | "1" | "true" | "yes");
        let key_text = get(env, "PREDICT_PRIVATE_KEY", "");
        let private_key = if key_text.is_empty() { None } else { Some(parse_key(key_text)?) };
        let account_text = get(env, "PREDICT_ACCOUNT", "");
        let account = if account_text.is_empty() { None } else { Some(parse_address("PREDICT_ACCOUNT", account_text)?) };
        let chain_id = bounded_int(env, "PREDICT_CHAIN_ID", 56, 1, 1_000_000_000)?;
        if chain_id != 56 && chain_id != 97 {
            return Err("PREDICT_CHAIN_ID 只能是 56（BNB 主网）或 97（BNB 测试网）".into());
        }
        if !dry_run && live_mode != LiveMode::Off && private_key.is_none() {
            return Err("LIVE=on 需要 PREDICT_PRIVATE_KEY（签名钱包的私钥）".into());
        }
        let rpc_text = get(env, "BSC_RPC_URL", "");
        let mut rpc_urls: Vec<String> =
            rpc_text.split(',').map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty()).collect();
        if rpc_urls.iter().any(|u| !u.starts_with("https://") && !u.starts_with("http://")) {
            return Err("BSC_RPC_URL 必须是 http(s) 节点地址（几个节点用英文逗号隔开）".into());
        }
        if rpc_urls.is_empty() {
            rpc_urls = match chain_id {
                56 => ["https://bsc-dataseed.bnbchain.org", "https://bsc-rpc.publicnode.com", "https://bsc-dataseed-public.bnbchain.org"]
                    .map(String::from)
                    .to_vec(),
                _ => vec!["https://bsc-testnet-dataseed.bnbchain.org".into()],
            };
        }
        let default_base = if chain_id == 56 { "https://api.predict.fun" } else { "https://api-testnet.predict.fun" };
        let api_base = get(env, "PREDICT_API_BASE", default_base).trim_end_matches('/').to_string();
        let local = ["http://127.0.0.1", "http://localhost", "h2c://127.0.0.1"].iter().any(|p| api_base.starts_with(p));
        if !api_base.starts_with("https://") && !local {
            return Err("PREDICT_API_BASE 必须是 https 地址（只有本机测试可以用 http）".into());
        }
        let preopen_rate = bounded_int(env, "PREOPEN_RATE_PER_MIN", 0, 0, 1000)?;
        if preopen_rate != 0 && preopen_rate < 60 {
            return Err(
                "PREOPEN_RATE_PER_MIN 是 0（跟所有 Key 一样，按 PREDICT_RATE_PER_MIN）或 60～1000（预挂专用 Key 每分钟最多发多少个请求）"
                    .into(),
            );
        }
        let gwei = super::read::milli(env, "LIVE_REDEEM_MAX_GWEI", "10")?;
        if !(0..=10_000_000).contains(&gwei) {
            return Err("LIVE_REDEEM_MAX_GWEI 必须在 0～10000 之间".into());
        }
        let bind_text = get(env, "WEB_BIND", "127.0.0.1:8787");
        let bind = match bind_text.to_lowercase().as_str() {
            "off" | "none" | "" => None,
            t => Some(
                t.parse::<SocketAddr>().map_err(|_| "WEB_BIND 应写成 127.0.0.1:8787 这样的地址和端口（off = 不开控制台）".to_string())?,
            ),
        };
        let password_hash = get(env, "WEB_PASSWORD_HASH", "").to_string();
        let viewer_hash = get(env, "WEB_VIEWER_PASSWORD_HASH", "").to_string();
        for (name, hash) in [("WEB_PASSWORD_HASH", &password_hash), ("WEB_VIEWER_PASSWORD_HASH", &viewer_hash)] {
            if !hash.is_empty() && !crate::web::auth::looks_like_hash(hash) {
                return Err(format!("{name} 不是口令哈希：先运行 predict-preopen hash-password 生成，再把整行粘进来"));
            }
        }
        if bind.is_some_and(|b| !b.ip().is_loopback()) && (password_hash.is_empty() || !is_on(env, "WEB_ALLOW_PLAIN")) {
            return Err("WEB_BIND 不是本机地址：口令会不加密地在网上传。远程访问请照部署说明用 Tailscale、Cloudflare 隧道或 Caddy；\
                        确实只在可信的内网里用，就设好 WEB_PASSWORD_HASH，并写上 WEB_ALLOW_PLAIN=on"
                .into());
        }
        let web = WebAuth {
            bind,
            user: get(env, "WEB_USER", "admin").to_string(),
            password_hash,
            viewer_hash,
            session_hours: bounded_int(env, "WEB_SESSION_HOURS", 168, 1, 8760)?,
            hosts: get(env, "WEB_ALLOWED_HOSTS", "").split(',').map(|h| h.trim().to_lowercase()).filter(|h| !h.is_empty()).collect(),
        };
        let telegram_token = get(env, "TELEGRAM_BOT_TOKEN", "").to_string();
        if !telegram_token.is_empty()
            && !telegram_token.split_once(':').is_some_and(|(a, b)| a.bytes().all(|c| c.is_ascii_digit()) && b.len() >= 20)
        {
            return Err("TELEGRAM_BOT_TOKEN 不是 BotFather 给的格式（数字:字母）".into());
        }
        let data = PathBuf::from(get(env, "DATA_DIR", "./data"));
        // 模拟运行永远用单独的账本，绝不写进真实账本
        let books =
            [("PREOPEN_DRY_DB", "preopen.dry.sqlite3"), ("PREOPEN_DB", "preopen.sqlite3")].map(|(name, file)| match get(env, name, "") {
                "" => data.join(file),
                path => PathBuf::from(path),
            });
        let db = books[usize::from(!dry_run)].clone();
        let db_sync = match lower(env, "DB_SYNC", "full").as_str() {
            "full" => DbSync::Full,
            "normal" => DbSync::Normal,
            _ => return Err("DB_SYNC 只能是 full（每次等落盘）或 normal".into()),
        };
        let cancel_cpu = match get(env, "CANCEL_CPU", "") {
            "" | "off" => None,
            t => Some(t.parse().map_err(|_| "CANCEL_CPU 是撤单线程绑定的核心编号（0 起），留空 = 不绑定".to_string())?),
        };
        // 模拟的参数填错了只是不跑模拟，不能连累实盘进安全模式
        let (lab, lab_error) = match LabSettings::from_env(env, &data, chain_id == 97) {
            Ok(l) if books.iter().any(|b| same_file(b, &l.db)) => (l, "LAB_DB 不能和预挂的账本是同一个文件".into()),
            Ok(l) => (l, String::new()),
            Err(e) => (LabSettings::from_env(&Env::new(), &data, chain_id == 97).expect("默认的模拟参数"), e),
        };
        Ok(Config {
            preopen: PreopenSettings::from_env(env, false)?,
            calendar: Calendar::from_env(env)?,
            dry_run,
            live_mode: if live_mode == LiveMode::On && !live_allowed { LiveMode::Pause } else { live_mode },
            live_allowed,
            live_confirm: get(env, "LIVE_CONFIRM", "").to_string(),
            identity: AccountIdentity { chain_id: chain_id as u64, account },
            secrets: Secrets { private_key, api_keys: api_keys(env)?, telegram_token, rpc_urls },
            max_order: bounded_usd(env, "LIVE_MAX_ORDER_USD", "100", 1, 1_000_000)?,
            orders_page: bounded_int(env, "LIVE_ORDERS_PAGE", 50, 10, 500)?,
            rate_per_min: bounded_int(env, "PREDICT_RATE_PER_MIN", 220, 0, 100_000)?,
            preopen_rate_per_min: preopen_rate,
            app_other_keys: bounded_int(env, "PREOPEN_APP_OTHER_KEYS", 0, 0, 20)?,
            max_daily_loss: bounded_usd(env, "LIVE_MAX_DAILY_LOSS_USD", "200", 0, 100_000_000)?,
            preopen_max_daily_loss: bounded_usd(env, "PREOPEN_MAX_DAILY_LOSS_USD", "0", 0, 100_000_000)?,
            card_max_daily_loss: bounded_usd(env, "PREOPEN_CARD_MAX_DAILY_LOSS_USD", "0", 0, 100_000_000)?,
            card_lines: card_lines(env)?,
            // 会发链上交易：值写得看不懂时按关
            auto_redeem: not_off(env, "LIVE_AUTO_REDEEM") && plain_switch(env, "LIVE_AUTO_REDEEM"),
            redeem_min: bounded_usd(env, "LIVE_REDEEM_MIN_USD", "0", 0, 1000)?,
            redeem_all: is_on(env, "LIVE_REDEEM_ALL"),
            redeem_max_gwei_milli: gwei,
            notify: not_off(env, "LIVE_NOTIFY"),
            orphan_cancel: not_off(env, "LIVE_ORPHAN_CANCEL"),
            reconcile: not_off(env, "PREOPEN_RECONCILE"),
            admin_id: bounded_int(env, "ADMIN_USER_ID", 0, 0, 1_000_000_000_000_000)?,
            api_base,
            db,
            db_sync,
            backup_dir: match get(env, "BACKUP_DIR", "") {
                "" => data.join("backups"),
                p => PathBuf::from(p),
            },
            backup_keep: bounded_int(env, "BACKUP_KEEP", 14, 1, 365)?,
            web,
            core_threads: bounded_int(env, "CORE_THREADS", 0, 0, 64)? as usize,
            cancel_cpu,
            cancel_spin_us: bounded_int(env, "CANCEL_SPIN_US", 200, 0, 2000)?,
            series_scan: not_off(env, "PREOPEN_SERIES_SCAN"),
            lab,
            lab_error,
            safe: String::new(),
            env: env.clone(),
        })
    }

    /// 读不通时进安全模式：一个一个加回变量，找出是谁的问题；不对的留在外面并写明原因。
    /// 安全模式不下新单，已挂的照样撤，控制台和通知照常。身份变量有问题时连账户也不打开。
    pub fn load(env: &Env) -> Config {
        let error = match Config::from_env(env) {
            Ok(c) => return c,
            Err(e) => e,
        };
        let mut kept = Env::new();
        let mut waiting: Vec<&String> = env.keys().collect();
        waiting.sort_by_key(|k| FIRST.iter().position(|f| f == k).unwrap_or(FIRST.len()));
        let mut why: Vec<(String, String)>;
        loop {
            why = vec![];
            let before = waiting.len();
            waiting.retain(|key| {
                let mut trial = kept.clone();
                trial.insert((*key).clone(), env[*key].clone());
                match Config::from_env(&trial) {
                    Ok(_) => {
                        kept = trial;
                        false
                    }
                    Err(e) => {
                        why.push(((*key).clone(), e));
                        true
                    }
                }
            });
            if waiting.is_empty() || waiting.len() == before {
                break;
            }
        }
        if why.iter().any(|(k, _)| IDENTITY.contains(&k.as_str())) {
            for k in IDENTITY.iter().chain(&["LIVE"]) {
                kept.remove(*k);
            }
            why.retain(|(k, _)| k != "LIVE");
        }
        // 说法相同（只差数字）的合成一行：两个互相矛盾的值
        let mut lines: Vec<(Vec<String>, String)> = vec![];
        for (key, e) in why {
            let shape = |s: &str| s.chars().filter(|c| !c.is_ascii_digit()).collect::<String>();
            match lines.iter_mut().find(|(_, text)| shape(text) == shape(&e)) {
                Some((keys, _)) => keys.push(key),
                None => lines.push((vec![key], e)),
            }
        }
        let mut safe =
            lines.into_iter().map(|(keys, e)| format!("{}：{}", keys.join("、"), brief(&redact(&e), 300))).collect::<Vec<_>>().join("\n");
        if safe.is_empty() {
            safe = brief(&redact(&error), 300);
        }
        let mut config = Config::from_env(&kept).unwrap_or_else(|_| Config::from_env(&Env::new()).expect("默认配置"));
        config.safe = safe;
        if config.live_mode == LiveMode::On {
            config.live_mode = LiveMode::Pause;
        }
        config.auto_redeem = false;
        config
    }

    /// 真实交易还差哪个条件；空 = 可以真实下单。`maker` 是下单地址（`0x…`）。
    pub fn live_problem(&self, maker: &str) -> String {
        if !self.safe.is_empty() {
            return "安全模式：有变量填错，不下单".into();
        }
        if self.dry_run {
            return "模拟运行（DRY_RUN=true）：不发真实订单".into();
        }
        if !self.live_allowed {
            return "硬开关 LIVE_TRADING_ALLOWED 关着".into();
        }
        match self.live_mode {
            LiveMode::Off => return "真实交易没有打开（LIVE=off）".into(),
            LiveMode::Pause => return "真实交易已暂停（LIVE=pause）".into(),
            LiveMode::On => {}
        }
        if self.secrets.private_key.is_none() {
            return "没有配置签名私钥".into();
        }
        if self.live_confirm.is_empty() {
            return format!("还没确认实盘：把下单地址 {maker} 原样写进 LIVE_CONFIRM");
        }
        if !self.live_confirm.eq_ignore_ascii_case(maker) {
            return format!("LIVE_CONFIRM 写的地址和实际下单地址 {maker} 不一致，不下单");
        }
        String::new()
    }

    /// 真实环境下账户打不开的原因：没有可用的私钥。这时账本里的单撤不了也查不了，绝不能当成模拟运行去处理。
    pub fn closed(&self) -> Option<String> {
        (!self.dry_run && self.secrets.private_key.is_none()).then(|| {
            if self.safe.is_empty() {
                "没有配置 PREDICT_PRIVATE_KEY".into()
            } else {
                format!(
                    "PREDICT_PRIVATE_KEY、PREDICT_ACCOUNT 或 PREDICT_CHAIN_ID 填得不对，见安全模式的说明：{}",
                    self.safe.replace('\n', "；")
                )
            }
        })
    }

    /// 一张卡实际生效的止损线；0 = 不设。
    pub fn card_line(&self, id: CardId) -> Usd {
        self.card_lines[id.0 as usize].unwrap_or(self.card_max_daily_loss)
    }
}

/// 把 `<名字>_FILE` 指向的文件内容读进同名变量；变量本身有值时以变量为准。
pub fn read_secret_files(env: &mut Env) -> Result<(), String> {
    for name in SECRET_NAMES {
        let file = format!("{name}_FILE");
        let Some(path) = env.get(&file).map(|p| p.trim().to_string()).filter(|p| !p.is_empty()) else { continue };
        if env.get(name).is_some_and(|v| !v.trim().is_empty()) {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{file}：读不了 {path}（{e}）"))?;
        env.insert(name.to_string(), text.trim().to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试专用私钥（公开的示例值，不对应任何资金）。
    const TEST_KEY: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn defaults_are_safe() {
        let c = Config::from_env(&Env::new()).unwrap();
        assert!(c.dry_run && c.live_mode == LiveMode::Off && !c.preopen.enabled);
        assert!(c.db.ends_with("preopen.dry.sqlite3"));
        assert_eq!(c.web.bind.unwrap().to_string(), "127.0.0.1:8787");
        assert!(!c.live_problem("0xabc").is_empty());
        assert_eq!(c.max_daily_loss, Usd::whole(200));
        // 写错字也不会变成真实交易
        assert!(Config::from_env(&env(&[("DRY_RUN", "fals")])).unwrap().dry_run);
    }

    #[test]
    fn real_trading_needs_every_switch() {
        let maker = "0xAbCdefabcdefabcdefabcdefabcdefabcdefabcd";
        let mut e = env(&[("DRY_RUN", "false"), ("LIVE", "on"), ("PREDICT_PRIVATE_KEY", TEST_KEY)]);
        assert!(Config::from_env(&e).unwrap().live_problem(maker).contains("LIVE_CONFIRM"));
        e.insert("LIVE_CONFIRM".into(), "0x0000000000000000000000000000000000000001".into());
        assert!(Config::from_env(&e).unwrap().live_problem(maker).contains("不一致"));
        e.insert("LIVE_CONFIRM".into(), maker.to_lowercase());
        assert_eq!(Config::from_env(&e).unwrap().live_problem(maker), "");
        e.insert("LIVE_TRADING_ALLOWED".into(), "关".into());
        let c = Config::from_env(&e).unwrap();
        assert_eq!(c.live_mode, LiveMode::Pause);
        assert!(!c.live_problem(maker).is_empty());
        e.insert("LIVE_TRADING_ALLOWED".into(), "on".into());
        e.insert("DRY_RUN".into(), "true".into());
        assert!(Config::from_env(&e).unwrap().live_problem(maker).contains("模拟"));
    }

    #[test]
    fn a_wrong_simulation_setting_never_stops_real_trading() {
        for (k, v) in [
            ("LAB_SHARES", "x"),
            ("LAB_MARKET", "DOGE"),
            ("LAB_MARKET", "ETH-5M"),
            ("LAB_DB", "./data/preopen.dry.sqlite3"),
            ("LAB_DB", "data/preopen.sqlite3"),
        ] {
            let c = Config::load(&env(&[(k, v), ("LAB", "on")]));
            assert!(c.safe.is_empty() && c.lab_error.contains(k), "{k}：{} / {}", c.safe, c.lab_error);
        }
    }

    #[test]
    fn debug_never_shows_secrets() {
        let e = env(&[("PREDICT_PRIVATE_KEY", TEST_KEY), ("PREOPEN_API_KEY", "abcdef-secret-key")]);
        let text = format!("{:?}", Config::from_env(&e).unwrap());
        assert!(!text.contains("0101") && !text.contains("secret-key"), "{text}");
    }

    #[test]
    fn safe_mode_names_the_variable() {
        let e = env(&[
            ("DRY_RUN", "false"),
            ("LIVE", "on"),
            ("PREDICT_PRIVATE_KEY", TEST_KEY),
            ("PREOPEN_15M", "on"),
            ("PREOPEN_PRICE_CENTS", "45.5"),
            ("LIVE_MAX_ORDER_USD", "50"),
        ]);
        let c = Config::load(&e);
        assert!(c.safe.starts_with("PREOPEN_PRICE_CENTS："), "{}", c.safe);
        assert_eq!(c.live_mode, LiveMode::Pause, "安全模式不下单，但账户还在，能撤单");
        assert!(c.secrets.private_key.is_some());
        assert_eq!(c.max_order, Usd::whole(50));

        let e = env(&[("DRY_RUN", "false"), ("LIVE", "on"), ("PREDICT_PRIVATE_KEY", "0x12"), ("PREDICT_ACCOUNT", maker())]);
        let c = Config::load(&e);
        assert!(c.safe.contains("PREDICT_PRIVATE_KEY") && c.secrets.private_key.is_none() && c.identity.account.is_none());
        assert!(!c.safe.contains("0x12"));
    }

    fn maker() -> &'static str {
        "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd"
    }

    #[test]
    fn keys_and_lines() {
        let c = Config::from_env(&env(&[
            ("PREOPEN_API_KEYS", "k1, k2;k1\nk3"),
            ("PREOPEN_CARD_MAX_DAILY_LOSS_USD", "50"),
            ("PREOPEN_BTC5_MAX_DAILY_LOSS_USD", "off"),
            ("PREOPEN_ETH5_MAX_DAILY_LOSS_USD", "12.5"),
        ]))
        .unwrap();
        assert_eq!(c.secrets.api_keys, ["k1", "k2", "k3"]);
        let line = |k: &str| c.card_line(CardId::of_key(k).unwrap());
        assert_eq!((line("BTC-5M"), line("ETH-5M"), line("BNB-5M")), (Usd::ZERO, Usd::cents(1250), Usd::whole(50)));
        assert!(Config::from_env(&env(&[("PREOPEN_BTC5_MAX_DAILY_LOSS_USD", "-1")])).is_err());
        assert!(Config::from_env(&env(&[("PREDICT_API_BASE", "http://example.com")])).is_err());
        assert!(Config::from_env(&env(&[("WEB_BIND", "0.0.0.0:8787")])).is_err(), "对外监听必须有口令");
    }
}
