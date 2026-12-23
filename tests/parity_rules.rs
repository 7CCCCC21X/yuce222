//! 和原项目逐条对拍：场次清单、场次信息、挂单资格、标题核对、结算结果、设置解析。
//! 夹具由 `tools/parity/gen_rules.py` 从原项目生成。

use std::collections::BTreeMap;

use preopen::config::{Env, PreopenSettings};
use preopen::market::listing::{resolution, Listing, Protocol, Resolution};
use preopen::market::rules::{candidate_problem, leaning, market_shut, on_weekend, Window, WindowGrid};
use preopen::market::title::title_problem;
use preopen::market::{card, Calendar, CardId};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/rules.json")).unwrap()
}

fn env_of(v: &Value) -> Env {
    let mut e: Env = v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
    e.insert("PREOPEN_15M".into(), "on".into());
    e
}

fn settings(v: &Value) -> PreopenSettings {
    PreopenSettings::from_env(&env_of(v), true).unwrap()
}

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().unwrap()
}

#[test]
fn window_lists_are_identical() {
    let f = fixture();
    let cal = Calendar::default();
    let mut total = 0;
    for g in list(&f["grids"]) {
        let s = settings(&g["env"]);
        let rows = WindowGrid::default().starts(g["now"].as_i64().unwrap(), &cal, &s, 1);
        let text: String = rows.iter().map(|(c, t)| format!("{}:{t}\n", c.get().key)).collect();
        let sha = hex::encode(Sha256::digest(&text));
        assert_eq!(rows.len() as u64, g["n"].as_u64().unwrap(), "{} {}", g["env"], g["now"]);
        assert_eq!(sha, g["sha"].as_str().unwrap(), "{} {} 前几个应为 {}", g["env"], g["now"], g["first"]);
        total += rows.len();
    }
    assert!(total > 300_000, "{total}");
}

#[test]
fn window_details_are_identical() {
    let f = fixture();
    let cal = Calendar::default();
    let s = settings(
        &json!({"PREOPEN_MARKETS": "all", "PREOPEN_US_PRE_CANCEL_SECONDS": "60", "PREOPEN_OWN_MARKETS": "all", "PREOPEN_ETH5_CANCEL_SECONDS": "35"}),
    );
    for w in list(&f["windows"]) {
        let id = CardId::of_key(w["key"].as_str().unwrap()).unwrap();
        let (c, start) = (id.get(), w["start"].as_i64().unwrap());
        assert_eq!(c.slug_of(start), w["slug"], "{w}");
        assert_eq!(c.start_of(w["slug"].as_str().unwrap()), w["back"].as_i64(), "{w}");
        let got = Window::new(id, start, &s);
        assert_eq!(
            json!([got.end_ms, got.name, got.cancel_ms, got.expires, got.day]),
            json!([w["end"], w["name"], w["cancel"], w["expires"], w["day"]]),
            "{w}"
        );
        assert_eq!(market_shut(&cal, c, start, &s).unwrap_or_default(), w["shut"], "{w}");
        assert_eq!(leaning(&cal, c, start).unwrap_or_default(), w["lean"], "{w}");
        assert_eq!(on_weekend(start), w["weekend"].as_bool().unwrap(), "{w}");
    }
}

#[test]
fn candidate_verdicts_are_identical() {
    let f = fixture();
    let cal = Calendar::default();
    let pool: Vec<PreopenSettings> = list(&f["envs"])[..4].iter().map(settings).collect();
    let now = f["now"].as_i64().unwrap();
    let mut passed = 0;
    for c in list(&f["candidates"]) {
        let l = Listing::from_market(&c["market"], c["slug"].as_str().unwrap(), Protocol::Legacy);
        let got = candidate_problem(&l, now, &cal, &pool[c["env"].as_u64().unwrap() as usize]);
        assert_eq!(got.clone().unwrap_or_default(), c["why"], "{c}");
        passed += got.is_none() as u32;
    }
    assert!(passed > 100, "{passed}");
}

#[test]
fn titles_are_judged_alike() {
    for t in list(&fixture()["titles"]) {
        let c = card(t["key"].as_str().unwrap()).unwrap();
        assert_eq!(title_problem(c, t["q"].as_str().unwrap(), t["start"].as_i64().unwrap()), t["why"], "{t}");
    }
}

#[test]
fn results_are_read_alike() {
    for r in list(&fixture()["results"]) {
        let got = match resolution(&r["market"]) {
            None => Value::Null,
            Some(Resolution::Split) => json!("split"),
            Some(Resolution::Won(set)) => json!(set),
        };
        assert_eq!(got, r["result"], "{r}");
    }
}

/// 和 gen_rules.py 的 shown() 同一套字段。
fn shown(s: &PreopenSettings) -> BTreeMap<String, Value> {
    let lv = |l: &[preopen::config::Level]| json!(l.iter().map(|l| [l.price.0 as u32, l.shares]).collect::<Vec<_>>());
    let keys = |c: preopen::config::CardSet| {
        let mut k: Vec<&str> = c.iter().map(|c| c.get().key).collect();
        k.sort_unstable();
        json!(k)
    };
    let cards: BTreeMap<&str, Value> = CardId::all()
        .map(|id| {
            let t = s.timing(id, None);
            (id.get().key, json!([t.cancel_s, t.expiry_s, t.entry_s, t.ahead_min, t.entry_cutoff(), lv(s.levels_for(id))]))
        })
        .collect();
    let v = json!({
        "poll_ms": s.poll_ms, "cancel": s.timing.cancel_s, "expiry": s.timing.expiry_s, "entry": s.timing.entry_s, "ahead": s.timing.ahead_min, "deep": s.deep_ahead_min,
        "cap": s.max_open.to_f64_lossy(), "levels": lv(&s.levels), "gap": s.limit_gap_milli as f64 / 1000.0, "quiet": s.open_quiet_min, "markets": keys(s.markets),
        "app": [s.app_trading, s.app_general], "auto": s.app_auto, "weekend": s.weekend, "only": keys(s.weekend_only), "mode": s.weekend_mode.spec(),
        "pick": s.weekend_pick.map(keys), "balance": s.balance_cap, "keep": s.keep_placed, "v2": s.predict_protocol, "us": s.us_hours.spec(), "pre": s.us_pre_cancel_s,
        "picked": keys(s.own_picked), "cards": cards
    });
    serde_json::from_value(v).unwrap()
}

#[test]
fn settings_are_parsed_alike() {
    let f = fixture();
    let default = &f["default"];
    let (mut good, mut bad) = (0, 0);
    for p in list(&f["parses"]) {
        match PreopenSettings::from_env(&env_of(&p["env"]), true) {
            Ok(s) => {
                let ok = p.get("ok").unwrap_or_else(|| panic!("原项目拒绝、这边接受：{p}"));
                for (k, v) in shown(&s) {
                    assert_eq!(&v, ok.get(&k).unwrap_or(&default[&k]), "{k}：{}", p["env"]);
                }
                good += 1;
            }
            Err(e) => {
                // 前面可以多说一句具体哪里不对，后面的规则和原项目一字不差
                let want = p.get("error").and_then(Value::as_str).unwrap_or_else(|| panic!("原项目接受、这边拒绝：{e}"));
                assert!(e == want || e.ends_with(&format!("。规则：{want}")), "{}\n{e}\n{want}", p["env"]);
                bad += 1;
            }
        }
    }
    assert!(good > 300 && bad > 300, "{good} 通过 {bad} 拒绝");
}

/// 测试网的小时场链接（2026-12-23 在公开测试网看到的真实写法）。单独一个进程级开关，放在这里不影响别的测试。
#[test]
fn testnet_hourly_links() {
    use preopen::market::cards::{card, parse_slug, use_testnet_links};
    let (btc, at) = (card("BTC-1H").unwrap(), 1_798_056_000_000);
    assert_eq!(parse_slug("btc-updown-1h-1798056000"), None, "正式网不认这种写法");
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "testnet_hourly_links_inside", "--ignored"])
        .status()
        .unwrap()
        .success()
        .then_some(())
        .unwrap();
    assert_eq!(btc.slug_of(at), "bitcoin-up-or-down-december-23-2026-3pm-et");
    use_testnet_links(false);
}

#[test]
#[ignore = "由 testnet_hourly_links 在单独的进程里运行"]
fn testnet_hourly_links_inside() {
    use preopen::market::cards::{card, parse_slug, use_testnet_links};
    use_testnet_links(true);
    let (btc, at) = (card("BTC-1H").unwrap(), 1_798_056_000_000);
    assert_eq!(btc.slug_of(at), "btc-updown-1h-1798056000");
    assert_eq!(parse_slug("btc-updown-1h-1798056000").map(|(c, s)| (c.get().key, s)), Some(("BTC-1H", at)));
    assert_eq!(parse_slug("btc-updown-1h-"), None);
}
