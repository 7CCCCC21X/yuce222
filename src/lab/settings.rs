//! 三组模拟的参数。规则出自《BTC 5 分钟盘前做市方案》第 9 页：时点写死在代码里，价格、份数、偏离范围、上限可以改。
//! 改了规则就结束这一轮、另起一轮，两轮的结果不混在一起。

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::config::read::{bounded_int, bounded_usd, get, is_on, plain_switch, Env};
use crate::market::CardId;
use crate::util::num::{decimal_text, Cents, Usd};

pub type Address = [u8; 20];

/// 一组最多同时开着几场、最多可能亏多少。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cap {
    pub rounds: usize,
    pub risk: Usd,
}

/// 决定记账口径的规则：有一项变了就另起一轮。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Rules {
    pub card: CardId,
    /// 每一侧最多多少份。
    pub shares: u64,
    /// A 组两边的价。
    pub both: Cents,
    /// B 组首单只挂这几个价。
    pub lead: Vec<Cents>,
    /// B 组两边合计（分）：反向限价 = 合计 − 主侧成交价，估价 P = 合计 − Q。
    pub pair: u8,
    /// C 组的价。
    pub trend: Cents,
    /// C 组要求的偏离范围（bp，含两端）。
    pub trend_bp: (i64, i64),
    /// Q 只看最近多少秒的成交。
    pub quote_s: i64,
    /// A 组的上限：单子提前 24 小时就挂，同时开着的场次多。
    pub far: Cap,
    /// B、C、A 组同时点对照各自的上限。
    pub near: Cap,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LabSettings {
    pub on: bool,
    pub rules: Rules,
    /// 这台机器叫什么（东京、新加坡），两地比延迟时用。
    pub node: String,
    pub db: PathBuf,
    /// 单独的接口 Key；空 = 和预挂共用。
    pub api_key: String,
    pub predict_ws: String,
    pub binance_ws: Vec<String>,
    pub binance_api: Vec<String>,
    /// 对照账户：只看它们的公开成交，核对预测说中没有。
    pub watch: Vec<(String, Address)>,
    /// 自己的账户：算 Q 时剔除。
    pub own: Vec<Address>,
}

/// 里面有接口 Key：打印时不带出来。
impl std::fmt::Debug for LabSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LabSettings {{ on: {}, rules: {:?}, node: {}, db: {} }}", self.on, self.rules, self.node, self.db.display())
    }
}

const WATCH: &str = "moonboi2=0x31B562c51c4381464949Da9B6942386b7B4B6411,relentless3=0x5450c96e6d26Ac81f489dA7938c35cC0b59Cf8ad";

pub fn address(text: &str) -> Option<Address> {
    let mut out = [0u8; 20];
    hex::decode_to_slice(text.trim().strip_prefix("0x")?, &mut out).ok()?;
    Some(out)
}

fn list(env: &Env, name: &str, default: &str) -> Vec<String> {
    get(env, name, default).split([',', ' ']).map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect()
}

fn cents(name: &str, text: &str) -> Result<Cents, String> {
    text.trim()
        .parse::<u8>()
        .ok()
        .filter(|c| (1..=99).contains(c))
        .map(Cents)
        .ok_or_else(|| format!("{name} 要填 1～99 的整数分，现在是“{text}”"))
}

fn hosts(env: &Env, name: &str, default: &str, scheme: &str) -> Result<Vec<String>, String> {
    let all: Vec<String> = list(env, name, default).iter().map(|u| u.trim_end_matches('/').to_string()).collect();
    let local = |u: &str| u.starts_with(&format!("{}127.0.0.1", scheme.replace("s://", "://")));
    match all.iter().find(|u| !u.starts_with(scheme) && !local(u)) {
        Some(_) => Err(format!("{name} 要写 {scheme} 开头的地址")),
        None if all.is_empty() => Err(format!("{name} 不能是空的")),
        None => Ok(all),
    }
}

impl LabSettings {
    /// `test_net`：测试网没有推送接口。`own`：本程序的下单地址。
    pub fn from_env(env: &Env, data: &std::path::Path, test_net: bool) -> Result<LabSettings, String> {
        if !plain_switch(env, "LAB") {
            return Err("LAB 只能是 on 或 off".into());
        }
        let card = get(env, "LAB_MARKET", "BTC-5M");
        let card = CardId::of_name(card).ok_or_else(|| format!("LAB_MARKET 不认识“{card}”，写法如 BTC-5M"))?;
        if !card.get().key.starts_with("BTC-") {
            return Err("LAB_MARKET 只能是比特币的卡：均线用的是币安 BTCUSDT".into());
        }
        let lead: Vec<Cents> = list(env, "LAB_B_CENTS", "50,51").iter().map(|t| cents("LAB_B_CENTS", t)).collect::<Result<_, _>>()?;
        if lead.is_empty() {
            return Err("LAB_B_CENTS 至少要写一个价".into());
        }
        let pair = bounded_int(env, "LAB_PAIR_CENTS", 99, 50, 100)? as u8;
        if lead.iter().any(|c| c.0 >= pair) {
            return Err(format!("LAB_B_CENTS 里的价都要小于 LAB_PAIR_CENTS（{pair}¢）"));
        }
        let range = get(env, "LAB_C_BP", "5-25");
        let trend_bp = range
            .split_once(['-', '~', '～'])
            .and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?)))
            .filter(|(a, b): &(i64, i64)| 0 <= *a && a < b && *b <= 1000)
            .ok_or_else(|| format!("LAB_C_BP 要写成 5-25 这样的范围，现在是“{range}”"))?;
        let cap = |rounds: &str, n: i64, risk: &str, usd: &str| -> Result<Cap, String> {
            Ok(Cap { rounds: bounded_int(env, rounds, n, 1, 2000)? as usize, risk: bounded_usd(env, risk, usd, 1, 1_000_000)? })
        };
        let rules = Rules {
            card,
            shares: bounded_int(env, "LAB_SHARES", 40, 1, 10_000)? as u64,
            both: cents("LAB_A_CENTS", get(env, "LAB_A_CENTS", "48"))?,
            lead,
            pair,
            trend: cents("LAB_C_CENTS", get(env, "LAB_C_CENTS", "47"))?,
            trend_bp,
            quote_s: bounded_int(env, "LAB_Q_SECONDS", 120, 10, 3600)?,
            far: cap("LAB_A_MAX_ROUNDS", 300, "LAB_A_MAX_RISK_USD", "6000")?,
            near: cap("LAB_MAX_ROUNDS", 6, "LAB_MAX_RISK_USD", "150")?,
        };
        let smallest = rules.lead.iter().map(|c| c.0).chain([rules.both.0, rules.trend.0]).min().unwrap_or(1);
        if rules.shares * (smallest as u64) < 100 {
            return Err(format!("LAB_SHARES 太少：{smallest}¢ × {} 不到 1 U，Predict 不收", rules.shares));
        }
        let watch = list(env, "LAB_WATCH", WATCH)
            .iter()
            .map(|t| {
                let (name, at) = t.split_once('=').unwrap_or((t, t));
                address(at).map(|a| (name.trim().to_string(), a)).ok_or_else(|| format!("LAB_WATCH 要写成 名字=0x地址，“{t}”读不懂"))
            })
            .collect::<Result<_, _>>()?;
        let own = list(env, "LAB_OWN", "")
            .iter()
            .chain(&list(env, "PREDICT_ACCOUNT", ""))
            .map(|t| address(t).ok_or_else(|| format!("LAB_OWN 里的“{t}”不是 0x 开头的地址")))
            .collect::<Result<_, _>>()?;
        let predict_ws = match get(env, "LAB_PREDICT_WS", if test_net { "off" } else { "wss://ws.predict.fun/ws" }) {
            "off" | "" => String::new(),
            _ => hosts(env, "LAB_PREDICT_WS", "wss://ws.predict.fun/ws", "wss://")?.remove(0),
        };
        Ok(LabSettings {
            on: is_on(env, "LAB"),
            rules,
            node: get(env, "LAB_NODE", "").to_string(),
            db: match get(env, "LAB_DB", "") {
                "" => data.join(if test_net { "lab.testnet.sqlite3" } else { "lab.sqlite3" }),
                p => PathBuf::from(p),
            },
            api_key: get(env, "LAB_API_KEY", "").to_string(),
            predict_ws,
            binance_ws: hosts(env, "LAB_BINANCE_WS", "wss://data-stream.binance.vision,wss://stream.binance.com:9443", "wss://")?,
            binance_api: hosts(env, "LAB_BINANCE_API", "https://data-api.binance.vision,https://api.binance.com", "https://")?,
            watch,
            own,
        })
    }

    /// 这一项的现值，写法和变量本身一样；不是模拟的设置时返回 None。
    pub fn value_of(&self, key: &str) -> Option<String> {
        let r = &self.rules;
        Some(match key {
            "LAB" => if self.on { "on" } else { "off" }.into(),
            "LAB_SHARES" => r.shares.to_string(),
            "LAB_A_CENTS" => r.both.to_string(),
            "LAB_B_CENTS" => join(&r.lead),
            "LAB_PAIR_CENTS" => r.pair.to_string(),
            "LAB_C_CENTS" => r.trend.to_string(),
            "LAB_C_BP" => format!("{}-{}", r.trend_bp.0, r.trend_bp.1),
            "LAB_Q_SECONDS" => r.quote_s.to_string(),
            "LAB_A_MAX_ROUNDS" => r.far.rounds.to_string(),
            "LAB_A_MAX_RISK_USD" => decimal_text(r.far.risk.0),
            "LAB_MAX_ROUNDS" => r.near.rounds.to_string(),
            "LAB_MAX_RISK_USD" => decimal_text(r.near.risk.0),
            _ => return None,
        })
    }
}

fn join(list: &[Cents]) -> String {
    list.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(",")
}

impl Rules {
    /// 存进每一轮的开头：以后看得出当时按什么规则记的。
    pub fn to_json(&self) -> Value {
        json!({
            "market": self.card.get().key, "shares": self.shares, "a": self.both.0, "b": self.lead.iter().map(|c| c.0).collect::<Vec<_>>(),
            "pair": self.pair, "c": self.trend.0, "c_bp": [self.trend_bp.0, self.trend_bp.1], "q_s": self.quote_s,
            "far": [self.far.rounds, decimal_text(self.far.risk.0)], "near": [self.near.rounds, decimal_text(self.near.risk.0)],
        })
    }
    /// 会挂到的价：记录这几档的盘口变化。
    pub fn prices(&self) -> Vec<Cents> {
        let mut all = vec![self.both, self.trend];
        for c in &self.lead {
            all.extend([*c, Cents(self.pair - c.0)]);
        }
        all.sort_unstable();
        all.dedup();
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, &str)]) -> Result<LabSettings, String> {
        let env: Env = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        LabSettings::from_env(&env, std::path::Path::new("d"), false)
    }

    #[test]
    fn defaults_follow_the_plan() {
        let s = read(&[]).unwrap();
        assert!(!s.on, "默认不开");
        let r = &s.rules;
        assert_eq!((r.card.get().key, r.shares, r.both, r.trend, r.pair, r.quote_s), ("BTC-5M", 40, Cents(48), Cents(47), 99, 120));
        assert_eq!((r.lead.as_slice(), r.trend_bp), ([Cents(50), Cents(51)].as_slice(), (5, 25)));
        assert_eq!(r.prices(), [47, 48, 49, 50, 51].map(Cents));
        assert_eq!(s.watch.iter().map(|w| w.0.as_str()).collect::<Vec<_>>(), ["moonboi2", "relentless3"]);
        assert_eq!((s.db.to_str(), s.predict_ws.as_str()), (Some("d/lab.sqlite3"), "wss://ws.predict.fun/ws"));
        let test = LabSettings::from_env(&Env::new(), std::path::Path::new("d"), true).unwrap();
        assert!(test.predict_ws.is_empty() && test.db != s.db, "测试网没有推送，账本也分开");
    }

    #[test]
    fn mistakes_are_named() {
        for (k, v) in [
            ("LAB", "maybe"),
            ("LAB_MARKET", "DOGE"),
            ("LAB_SHARES", "2"),
            ("LAB_SHARES", "1.5"),
            ("LAB_A_CENTS", "48.5"),
            ("LAB_B_CENTS", "50,99"),
            ("LAB_B_CENTS", ","),
            ("LAB_C_BP", "25-5"),
            ("LAB_WATCH", "x=0x12"),
            ("LAB_OWN", "abc"),
            ("LAB_PREDICT_WS", "http://example.com"),
            ("LAB_BINANCE_API", "http://example.com"),
            ("LAB_MAX_RISK_USD", "0"),
        ] {
            let e = read(&[(k, v)]).unwrap_err();
            assert!(e.contains(k), "{k}={v}：{e}");
        }
        let s = read(&[
            ("LAB", "on"),
            ("LAB_C_BP", "10 ~ 30"),
            ("LAB_WATCH", ""),
            ("LAB_PREDICT_WS", "off"),
            ("LAB_BINANCE_WS", "ws://127.0.0.1:9"),
        ])
        .unwrap();
        let key = read(&[("LAB_API_KEY", "abcdef-secret")]).unwrap();
        assert!(key.api_key == "abcdef-secret" && !format!("{key:?}").contains("secret"), "Key 不能出现在日志里");
        assert!(s.on && s.watch.is_empty() && s.predict_ws.is_empty() && s.rules.trend_bp == (10, 30));
    }
}
