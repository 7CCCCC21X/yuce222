//! 命令行：自检、交接核对、账本迁移、备份恢复、人工授权。除 `approve` 外都不写链、不下单。

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

use crate::config::{keys, read_secret_files, Config, Env, SECRET_NAMES};
use crate::control::{limits_of, merged, saved_env, SAVED};
use crate::metrics::Metrics;
use crate::network::api::{OrderRow, Predict};
use crate::network::http_client::Http;
use crate::network::rpc::{Chain, ChainError};
use crate::order::pair::{LegState, Pair, Phase};
use crate::signing::contracts::Venue;
use crate::signing::order::salt;
use crate::signing::Wallet;
use crate::storage::backup::{backup, list, verify};
use crate::storage::lock::{lock_path, InstanceLock};
use crate::storage::Store;
use crate::util::clock::Clock;
use crate::util::num::{Cents, Shares, Usd, CENT_WEI, WEI};
use crate::util::time::stamp;

type Done = Result<(), String>;

pub const USAGE: &str = "用法：predict-preopen [--env 文件] <命令>\n\
  run                       启动（默认）\n\
  check                     自检：配置、登录、余额、授权、挂单（只读）\n\
  settings                  列出全部能在控制台改的设置和现在的值\n\
  hash-password             生成控制台口令的哈希（从标准输入读口令）\n\
  handover-check            核对账户上的挂单和账本，找出旧机器人留下的单（只读）\n\
  migrate <旧账本> [旧状态库]  把旧机器人的预挂账本（和控制台保存的设置）复制过来；旧库只读\n\
  check-config              只检查配置能不能读通（不联网）\n\
  ledger-path               现在用的账本文件\n\
  next-cancel               离下一次到点撤单还有几秒，没有挂单时输出 -1\n\
  backup [标记]             备份账本\n\
  backups                   列出已有的备份\n\
  verify <文件>             检查一份账本或备份是否完整\n\
  restore <备份文件>        用备份换掉账本（程序必须已停止；现有账本先另存一份）\n\
  approve <standard|yield|predict>  人工确认后给交易所授权（会发链上交易、花 gas）\n\
  version                   版本号";

/// `KEY=值` 一行一个；`#` 开头是注释，值可以带引号。
pub fn read_env_file(path: &Path) -> Result<Env, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    let mut env = Env::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let (k, v) = line.split_once('=').ok_or_else(|| format!("{} 第 {} 行不是“名字=值”", path.display(), i + 1))?;
        let (k, v) = (k.trim().trim_start_matches("export ").trim(), v.trim());
        let quoted = v.len() >= 2 && (v.starts_with('"') && v.ends_with('"') || v.starts_with('\'') && v.ends_with('\''));
        env.insert(k.to_string(), if quoted { v[1..v.len() - 1].to_string() } else { v.to_string() });
    }
    Ok(env)
}

/// 进程变量盖上配置文件；密钥可以放在单独的文件里：`<名字>_FILE`，或 `SECRETS_DIR`（也认 systemd 的凭据目录）里的同名文件。
pub fn environment(file: Option<&Path>) -> Result<Env, String> {
    let mut env = file.map_or(Ok(Env::new()), read_env_file)?;
    env.extend(std::env::vars());
    for dir in ["CREDENTIALS_DIRECTORY", "SECRETS_DIR"].map(|d| env.get(d).filter(|d| !d.trim().is_empty()).map(|d| PathBuf::from(d.trim()))) {
        let Some(dir) = dir else { continue };
        for name in SECRET_NAMES {
            let path = dir.join(name);
            let set = |k: &str| env.get(k).is_some_and(|v| !v.trim().is_empty());
            if path.is_file() && !set(name) && !set(&format!("{name}_FILE")) {
                env.insert(format!("{name}_FILE"), path.display().to_string());
            }
        }
    }
    read_secret_files(&mut env)?;
    Ok(env)
}

/// 账本里保存的控制台设置也算上，得到真正生效的配置。
fn effective(env: &Env) -> Config {
    let base = Config::load(env);
    let saved = open_ledger(&base.db).ok().and_then(|c| kept(&c, SAVED)).map(|v| saved_env(Some(&v))).unwrap_or_default();
    Config::load(&merged(env, &saved))
}

fn open_ledger(path: &Path) -> Result<Connection, String> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| format!("{} 打不开：{e}", path.display()))?;
    let _ = c.busy_timeout(Duration::from_secs(5));
    Ok(c)
}

fn kept(c: &Connection, key: &str) -> Option<Value> {
    c.query_row("SELECT body FROM settings WHERE key=?1", [key], |r| r.get::<_, String>(0)).ok().and_then(|t| serde_json::from_str(&t).ok())
}

fn records(c: &Connection) -> Result<(Vec<Pair>, Vec<(String, String)>), String> {
    let mut q = c.prepare("SELECT slug, body FROM pairs ORDER BY rowid").map_err(|e| format!("不是预挂账本：{e}"))?;
    let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
    let (mut ok, mut odd) = (vec![], vec![]);
    for r in rows {
        let (slug, body) = r.map_err(|e| e.to_string())?;
        match Pair::from_json(&slug, &body) {
            Ok(p) => ok.push(p),
            Err(e) => odd.push((slug, e)),
        }
    }
    Ok((ok, odd))
}

/// 只读命令用的一套连接。
struct Link {
    config: Config,
    wallet: Arc<Wallet>,
    api: Predict,
    chain: Chain,
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| e.to_string())
}

fn link(config: Config, rt: &tokio::runtime::Handle) -> Result<Link, String> {
    let wallet = Wallet::from_config(&config.secrets, &config.identity)?.ok_or("没有配置 PREDICT_PRIVATE_KEY")?;
    let wallet = Arc::new(wallet);
    let metrics = Arc::new(Metrics::default());
    let api = Predict::new(&config.api_base, &config.secrets.api_keys, wallet.clone(), false, limits_of(&config), config.orders_page, Clock::system(), metrics.clone(), rt, rt)?;
    let chain = Chain::new(Http::new(rt), config.secrets.rpc_urls.clone(), wallet.clone(), false, metrics);
    Ok(Link { config, wallet, api, chain })
}

fn line(ok: bool, name: &str, text: impl std::fmt::Display) {
    println!("{} {name}：{text}", if ok { "✅" } else { "❌" });
}

pub fn check(env: &Env) -> Done {
    let c = effective(env);
    line(c.safe.is_empty(), "配置", if c.safe.is_empty() { "全部变量读通".to_string() } else { format!("安全模式\n{}", c.safe) });
    warn_unknown(env);
    println!("   模式：{}；预挂开关 {}；接口 {}；账本 {}", if c.dry_run { "模拟运行（DRY_RUN=true）" } else { "真实环境" }, if c.preopen.enabled { "开" } else { "关" }, c.api_base, c.db.display());
    match open_ledger(&c.db) {
        Ok(db) => {
            let (rows, odd) = records(&db)?;
            let working = rows.iter().filter(|p| !p.accounted).count();
            line(odd.is_empty(), "账本", format!("{} 条记录，{working} 条没结清，{} 条读不懂", rows.len(), odd.len()));
        }
        Err(_) => println!("   账本还没有建（第一次启动时创建）"),
    }
    if c.secrets.private_key.is_none() {
        line(c.dry_run, "钱包", "没有配置私钥（模拟运行不需要）");
        return Ok(());
    }
    let rt = runtime()?;
    let l = link(c, rt.handle())?;
    line(true, "钱包", format!("{}，下单地址 {}，签名地址 {}", l.wallet.kind(), l.wallet.maker_text(), l.wallet.signer.to_checksum(None)));
    rt.block_on(async {
        match l.api.keep_signed_in().await {
            Ok(()) => line(true, "登录 Predict", "成功"),
            Err(e) => line(false, "登录 Predict", e),
        }
        if let Some(account) = l.config.identity.account {
            match l.chain.account_owner(account.into()).await {
                Ok(o) => line(o == l.wallet.signer, "账户归属", if o == l.wallet.signer { "私钥是这个账户的控制钥匙".to_string() } else { format!("链上记录的控制钥匙是 {}", o.to_checksum(None)) }),
                Err(e) => line(false, "账户归属", e),
            }
        }
        let usd = |r: Result<u128, ChainError>| r.map(|w| Usd(w.min(i128::MAX as u128) as i128));
        match usd(l.chain.usdt_balance().await) {
            Ok(b) => line(true, "USDT 余额", format!("${b}")),
            Err(e) => line(false, "USDT 余额", e),
        }
        match usd(l.chain.bnb_balance().await) {
            Ok(b) => line(true, "BNB（付 gas）", format!("{:.5}", b.to_f64_lossy())),
            Err(e) => line(false, "BNB", e),
        }
        for v in Venue::ALL {
            match l.chain.allowance(v).await {
                Ok(n) => line(n >= 100 * WEI as u128, &format!("授权 {}", v.name()), if n > 1_000_000 * WEI as u128 { "不限".to_string() } else { format!("${}", Usd(n as i128)) }),
                Err(e) => line(false, &format!("授权 {}", v.name()), e),
            }
        }
        match l.api.open_orders(false).await {
            Ok((rows, pages)) => line(true, "账户挂单", format!("{} 张（{pages} 页）", rows.len())),
            Err(e) => line(false, "账户挂单", e),
        }
        let why = l.config.live_problem(l.wallet.maker_text());
        line(why.is_empty(), "真实下单", if why.is_empty() { "条件齐全，启动后会用真实资金下单".to_string() } else { why });
    });
    Ok(())
}

fn warn_unknown(env: &Env) {
    let odd = crate::config::names::unknown(env);
    if !odd.is_empty() {
        println!("⚠️ 没有这些变量，写了也不起作用：{}", odd.join("、"));
    }
}

/// 只读配置，不联网、不写任何文件（升级前用）。
pub fn check_config(env: &Env) -> Done {
    let c = effective(env);
    if !c.safe.is_empty() {
        return Err(format!("配置有问题，启动后会进入安全模式（不下单）：\n{}", c.safe));
    }
    println!("配置读通：{}，预挂开关 {}", if c.dry_run { "模拟运行" } else { "真实环境" }, if c.preopen.enabled { "开" } else { "关" });
    warn_unknown(env);
    Ok(())
}

/// 离下一次到点撤单还有几秒（升级、重启挑空档用）。
pub fn next_cancel(env: &Env) -> Done {
    let c = Config::load(env);
    let now = Clock::system().now_ms();
    let rows = if c.db.exists() { records(&open_ledger(&c.db)?)?.0 } else { vec![] };
    let next = rows.iter().filter(|p| p.phase == Phase::Active && p.cancel_ms > now).map(|p| p.cancel_ms).min();
    println!("{}", next.map_or(-1, |t| (t - now) / 1000));
    Ok(())
}

pub fn settings(env: &Env) -> Done {
    let c = effective(env);
    println!("| 变量 | 说明 | 现在的值 |\n|---|---|---|");
    for s in keys::all() {
        let v = keys::value_of(&c, &s.key);
        let shown = keys::inherited(&c, &s.key).map_or_else(|| if v.is_empty() { "（空）".into() } else { v }, |i| format!("跟共用（{i}）"));
        println!("| `{}` | {}。{} | {shown} |", s.key, s.label, s.hint.replace('\n', " ").replace("  ", ""));
    }
    Ok(())
}

pub fn hash_password() -> Done {
    if std::io::stdin().is_terminal() {
        eprint!("输入控制台口令（至少 10 个字符，会显示在屏幕上）：");
        let _ = std::io::stderr().flush();
    }
    let mut text = String::new();
    std::io::stdin().lock().read_line(&mut text).map_err(|e| e.to_string())?;
    println!("WEB_PASSWORD_HASH={}", crate::web::auth::hash_password(text.trim_end_matches(['\r', '\n']))?);
    eprintln!("把上面整行写进配置文件，重启后生效。");
    Ok(())
}

/// 单子的盐对得上预挂程序的算法。
fn by_preopen(wallet: &Wallet, r: &OrderRow) -> bool {
    let (Ok(want), true) = (r.salt.parse::<u64>(), r.bid && r.amount > 0 && r.expires > 0 && r.amount % WEI as u128 == 0) else { return false };
    let shares = r.amount / WEI as u128;
    if r.stake % shares != 0 || (r.stake / shares) % CENT_WEI as u128 != 0 || r.stake / shares >= WEI as u128 {
        return false;
    }
    let (price, text) = (Cents((r.stake / shares / CENT_WEI as u128) as u8), shares.to_string());
    let chain = wallet.contracts.chain_id;
    (0..16).any(|l| (0..8).any(|a| salt(chain, wallet.maker_lower(), &r.market_id, &r.token, r.expires, price, &text, l, a) == want))
}

/// 交接的事只和真实账本有关，不管现在是不是模拟运行。
fn real(env: &Env) -> Env {
    let mut env = env.clone();
    env.insert("DRY_RUN".into(), "false".into());
    env
}

pub fn handover_check(env: &Env) -> Done {
    let c = effective(&real(env));
    let known: HashSet<String> = match open_ledger(&c.db).and_then(|d| records(&d)) {
        Ok((rows, _)) => rows.iter().flat_map(|p| p.legs().flat_map(|(_, l)| [l.hash.to_string(), l.api_hash.clone()]).collect::<Vec<_>>()).collect(),
        Err(_) => HashSet::new(),
    };
    println!("账本 {}：认得 {} 张单", c.db.display(), known.len());
    let rt = runtime()?;
    let l = link(c, rt.handle())?;
    let (mut rows, _) = rt.block_on(l.api.open_orders(false)).map_err(|e| e.to_string())?;
    if let Ok((more, _)) = rt.block_on(l.api.open_orders(true)) {
        rows.extend(more);
    }
    let mine = rows.iter().filter(|r| known.contains(&r.hash)).count();
    let old: Vec<&OrderRow> = rows.iter().filter(|r| !known.contains(&r.hash) && by_preopen(&l.wallet, r)).collect();
    println!("账户 {} 现在有 {} 张挂单：\n  账本里有的 {mine} 张\n  预挂程序挂的、账本里没有的 {} 张\n  其他策略或手动的 {} 张", l.wallet.maker_text(), rows.len(), old.len(), rows.len() - mine - old.len());
    for r in old.iter().take(20) {
        println!("    #{} 市场 {} {}¢ × {}，签名 {} 到期", r.id, r.market_id, Usd(r.stake as i128 * 100).0 / r.amount as i128, Shares(r.amount), stamp(r.expires * 1000, true));
    }
    if !old.is_empty() {
        println!("\n旧机器人的预挂还在挂单，或者它的账本还没有迁移过来。先按“切换方案”停掉旧预挂、迁移账本，再启动本程序。");
    }
    Ok(())
}

/// 用完就删的临时目录。
struct Scratch(PathBuf);

impl Scratch {
    fn new(near: &Path) -> Result<Scratch, String> {
        let dir = near.join(format!(".migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("{} 建不了：{e}", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 正在打开这个文件的进程（含 WAL 文件）。
fn holders(path: &Path) -> Vec<u32> {
    let Ok(real) = path.canonicalize() else { return vec![] };
    let own = std::process::id();
    let mut out = vec![];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()).filter(|p| *p != own) else { continue };
        let fds = std::fs::read_dir(e.path().join("fd")).into_iter().flatten().flatten();
        if fds.filter_map(|f| std::fs::read_link(f.path()).ok()).any(|l| l.to_string_lossy().starts_with(&*real.to_string_lossy())) {
            out.push(pid);
        }
    }
    out
}

/// 把别的程序的数据库整份复制到自己的目录再读：绝不用 SQLite 打开原文件，那样会在旁边建锁文件，
/// 换成别的用户建的，旧程序就打不开了。复制期间原文件变过就重来。
fn own_copy(from: &Path, dir: &Path, name: &str) -> Result<PathBuf, String> {
    let wal = |p: &Path| {
        let mut n = p.as_os_str().to_owned();
        n.push("-wal");
        PathBuf::from(n)
    };
    let stamp_of = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
    let to = dir.join(name);
    for _ in 0..5 {
        let before = stamp_of(from).ok_or_else(|| format!("找不到 {}", from.display()))?;
        std::fs::copy(from, &to).map_err(|e| format!("读不了 {}：{e}", from.display()))?;
        let _ = std::fs::remove_file(wal(&to));
        if wal(from).exists() {
            std::fs::copy(wal(from), wal(&to)).map_err(|e| format!("读不了 {}：{e}", wal(from).display()))?;
        }
        if stamp_of(from) == Some(before) {
            // 副本是自己的：可以正常打开，把 WAL 合进去
            let c = Connection::open(&to).map_err(|e| e.to_string())?;
            let ok: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0)).map_err(|e| format!("{} 不完整：{e}", from.display()))?;
            return if ok == "ok" { Ok(to) } else { Err(format!("{} 不完整：{ok}", from.display())) };
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err(format!("{} 一直在变，复制不出完整的一份：先停掉旧机器人", from.display()))
}

pub fn migrate(env: &Env, from: &Path, state: Option<&Path>, rehearse: bool) -> Done {
    let env = &real(env);
    let c = Config::load(env);
    let to = if rehearse { c.db.with_extension("rehearsal.sqlite3") } else { c.db.clone() };
    if rehearse {
        let _ = std::fs::remove_file(&to); // 演练的文件每次重来
    }
    if from.canonicalize().ok() == to.canonicalize().ok() && to.exists() {
        return Err("新旧账本是同一个文件：本程序要用自己的一份，请把 PREOPEN_DB 或 DATA_DIR 指到别处".into());
    }
    let _lock = InstanceLock::acquire(&lock_path(&to))?;
    let users = holders(from);
    if !users.is_empty() && !rehearse {
        return Err(format!("旧账本正被进程 {users:?} 打开：先停掉旧机器人（或它的预挂）再迁移。只想演练一遍可以加 --rehearse"));
    }
    if to.exists() {
        let n = verify(&to)?;
        if n > 0 {
            return Err(format!("{} 里已经有 {n} 条记录，不覆盖。确认不要了就先用 backup 存一份，再移走它", to.display()));
        }
    }
    let dir = to.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let copies = Scratch::new(dir)?;
    let old = open_ledger(&own_copy(from, &copies.0, "ledger.sqlite3")?)?;
    let (rows, odd) = records(&old)?;
    let temp = to.with_extension("migrating");
    let _ = std::fs::remove_file(&temp);
    {
        let mut new = Connection::open(&temp).map_err(|e| e.to_string())?;
        rusqlite::backup::Backup::new(&old, &mut new).and_then(|b| b.run_to_completion(1024, Duration::from_millis(1), None)).map_err(|e| format!("复制没成：{e}"))?;
        new.pragma_update(None, "journal_mode", "DELETE").map_err(|e| e.to_string())?;
    }
    if verify(&temp)? as usize != rows.len() + odd.len() {
        return Err("复制后的条数对不上，没有启用；旧账本没有变化".into());
    }
    let mut imported = 0;
    if let Some(state) = state {
        let s = open_ledger(&own_copy(state, &copies.0, "state.sqlite3")?)?;
        let text: Option<String> = s.query_row("SELECT v FROM records WHERE k='control:env'", [], |r| r.get(0)).ok();
        let all = text.and_then(|t| serde_json::from_str::<BTreeMap<String, Value>>(&t).ok()).unwrap_or_default();
        let mine: BTreeMap<String, String> = all
            .into_iter()
            .filter(|(k, _)| keys::find(k).is_some())
            .map(|(k, v)| (k, v.as_str().map_or_else(|| v.to_string(), str::to_string)))
            .collect();
        // 实盘开关不跟着搬：要在新程序里重新打开
        let mine: BTreeMap<String, String> = mine.into_iter().filter(|(k, _)| k != "LIVE").collect();
        Config::from_env(&merged(env, &mine)).map_err(|e| format!("旧控制台保存的设置读不通：{e}。先不带状态库迁移，再在新控制台里填"))?;
        imported = mine.len();
        let new = Connection::open(&temp).map_err(|e| e.to_string())?;
        new.execute("INSERT INTO settings VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET body=excluded.body", (SAVED, json!(mine).to_string())).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&temp, &to).map_err(|e| format!("改名没成：{e}"))?;
    let count = |f: &dyn Fn(&&Pair) -> bool| rows.iter().filter(f).count();
    let resting: usize = rows.iter().map(|p| p.legs().filter(|(_, l)| matches!(l.state, LegState::Open | LegState::Unknown | LegState::Placing)).count()).sum();
    println!("已复制到 {}：\n  记录 {} 条（挂着 {}、没结清 {}、已结清 {}），可能还挂着 {resting} 张单\n  读不懂 {} 条（原样保留，启动时会提醒）\n  控制台设置 {imported} 项（实盘开关 LIVE 不搬，要重新打开）",
        to.display(), rows.len(), count(&|p| p.phase == Phase::Active), count(&|p| !p.accounted), count(&|p| p.accounted), odd.len());
    for (slug, why) in odd.iter().take(10) {
        println!("    {slug}：{why}");
    }
    if rehearse {
        println!("这是演练，写在单独的文件里，不影响正式切换。正式切换时先停掉旧机器人，再不带 --rehearse 迁移一次。");
    }
    println!("旧账本没有任何改动。");
    Ok(())
}

pub fn backup_now(env: &Env, tag: &str) -> Done {
    let c = Config::load(env);
    let tag: String = tag.chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').take(24).collect();
    let p = backup(&open_ledger(&c.db)?, &c.backup_dir, Clock::system().now_ms(), &tag)?;
    println!("{}", p.display());
    Ok(())
}

pub fn verify_file(path: &Path) -> Done {
    let n = verify(path)?;
    let (rows, odd) = records(&open_ledger(path)?)?;
    println!("完整：{n} 条记录，{} 条没结清，{} 条读不懂", rows.iter().filter(|p| !p.accounted).count(), odd.len());
    Ok(())
}

pub fn restore(env: &Env, from: &Path) -> Done {
    let c = Config::load(env);
    verify(from)?;
    let _lock = InstanceLock::acquire(&lock_path(&c.db)).map_err(|e| format!("{e}；先停掉程序再恢复"))?;
    if c.db.exists() {
        let saved = backup(&open_ledger(&c.db)?, &c.backup_dir, Clock::system().now_ms(), "before-restore")?;
        println!("现有账本已另存为 {}", saved.display());
    }
    let temp = c.db.with_extension("restoring");
    std::fs::copy(from, &temp).map_err(|e| format!("复制没成：{e}"))?;
    std::fs::File::open(&temp).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
    for ext in ["-wal", "-shm"] {
        let mut name = c.db.as_os_str().to_owned();
        name.push(ext);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
    std::fs::rename(&temp, &c.db).map_err(|e| format!("改名没成：{e}"))?;
    println!("已恢复 {}。备份之后新挂的单不在这份账本里，启动后程序会认出来并先停止新挂，按提示处理。", c.db.display());
    Ok(())
}

pub fn list_backups(env: &Env) -> Done {
    for p in list(&Config::load(env).backup_dir) {
        println!("{}", p.display());
    }
    Ok(())
}

/// 链上授权：逐项列出，要人亲手输入确认。
pub fn approve(env: &Env, what: &str) -> Done {
    let (yield_bearing, predict) = match what {
        "standard" => (false, false),
        "yield" => (true, false),
        "predict" => (false, true),
        _ => return Err("要写明给哪一套授权：standard（普通市场）、yield（收益型市场）、predict（新协议）".into()),
    };
    if !std::io::stdin().is_terminal() {
        return Err("授权必须在终端里人工确认，不能用脚本代劳".into());
    }
    let c = effective(env);
    if !c.safe.is_empty() {
        return Err(format!("配置有问题，先改好：{}", c.safe));
    }
    let max = (c.redeem_max_gwei_milli.max(0) as u128) * 1_000_000;
    let rt = runtime()?;
    let l = link(c, rt.handle())?;
    println!("账户 {}（签名钱包 {}）", l.wallet.maker_text(), l.wallet.signer.to_checksum(None));
    for (name, contract, spender, usdt) in l.chain.approval_steps(yield_bearing, predict) {
        if rt.block_on(l.chain.has_approval(contract, spender, usdt)).map_err(|e| e.to_string())? {
            println!("✅ {name}：已经有了");
            continue;
        }
        print!("⚠️ {name}：要发一笔链上交易，允许合约 {} 动用这个账户的{}。输入“同意”继续，其他跳过：", spender.to_checksum(None), if usdt { " USDT（不限额度）" } else { "结果代币" });
        let _ = std::io::stdout().flush();
        let mut text = String::new();
        std::io::stdin().lock().read_line(&mut text).map_err(|e| e.to_string())?;
        if text.trim() != "同意" {
            println!("   跳过");
            continue;
        }
        match rt.block_on(l.chain.approve(contract, spender, usdt, max)) {
            Ok(m) => println!("   ✅ 已上链 {}", m.hash),
            Err(e) => return Err(format!("{name} 没成：{e}")),
        }
    }
    Ok(())
}

/// 开着的账本能不能正常写（部署脚本用）。
pub fn probe_ledger(env: &Env) -> Done {
    let c = Config::load(env);
    let _lock = InstanceLock::acquire(&lock_path(&c.db))?;
    let (s, _) = Store::open(&c.db, c.db_sync, Clock::system(), Arc::default())?;
    s.set("write_probe", Some(&json!(Clock::system().now_ms())));
    s.flush().blocking_recv().map_err(|_| "写入线程没有应答".to_string())??;
    s.stop();
    println!("账本可以读写：{}", c.db.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::pair::tests::sample;

    #[test]
    fn env_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.env");
        std::fs::write(&p, "# 注释\nA=1\nexport B = \"x y\"\nC='#z'\n\nD=\n").unwrap();
        let e = read_env_file(&p).unwrap();
        assert_eq!((e["A"].as_str(), e["B"].as_str(), e["C"].as_str(), e["D"].as_str()), ("1", "x y", "#z", ""));
        std::fs::write(&p, "坏的一行\n").unwrap();
        assert!(read_env_file(&p).unwrap_err().contains("第 1 行"));
    }

    #[test]
    fn a_ledger_moves_over_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (old, state) = (dir.path().join("bot.preopen.sqlite3"), dir.path().join("bot.sqlite3"));
        {
            let c = Connection::open(&old).unwrap();
            c.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE pairs (slug TEXT PRIMARY KEY, body TEXT NOT NULL);
                 CREATE TABLE settings (key TEXT PRIMARY KEY, body TEXT NOT NULL); CREATE TABLE archive (slug TEXT PRIMARY KEY, body TEXT NOT NULL);
                 INSERT INTO settings VALUES ('loss_stop', '{\"day\":\"2026-12-23\",\"line\":50.0,\"pnl\":-51.2,\"at\":5}');",
            )
            .unwrap();
            for i in 0..3 {
                let p = sample(&format!("btc-updown-5m-{}", 1_798_048_800 + i * 300), 1_798_048_800_000);
                c.execute("INSERT INTO pairs VALUES (?1,?2)", (&*p.slug, p.to_json())).unwrap();
            }
            c.execute("INSERT INTO pairs VALUES ('odd','{}')", []).unwrap();
            let s = Connection::open(&state).unwrap();
            s.execute_batch("CREATE TABLE records (k TEXT PRIMARY KEY, v TEXT NOT NULL);").unwrap();
            s.execute("INSERT INTO records VALUES ('control:env', ?1)", [r#"{"PREOPEN_SHARES":"20","LIVE":"on","EMA_FAST":"9"}"#]).unwrap();
        }
        let mut env = Env::new();
        env.insert("DATA_DIR".into(), dir.path().join("new").display().to_string());
        env.insert("DRY_RUN".into(), "false".into());
        let untouched: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|f| (f.file_name(), std::fs::read(f.path()).unwrap_or_default())).collect();
        // 演练写在单独的文件里，可以反复做
        migrate(&env, &old, Some(&state), true).unwrap();
        migrate(&env, &old, Some(&state), true).unwrap();
        let to = Config::load(&env).db;
        assert!(!to.exists() && to.with_extension("rehearsal.sqlite3").exists());
        migrate(&env, &old, Some(&state), false).unwrap();
        for (name, body) in &untouched {
            let at = dir.path().join(name);
            assert!(!at.is_file() || std::fs::read(&at).unwrap() == *body, "旧文件一个字节都没变：{name:?}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), untouched.len() + 1, "旧目录里没有多出锁文件，只有新程序自己的目录");
        let (_, loaded) = Store::open(&to, crate::config::DbSync::Full, Clock::system(), Arc::default()).unwrap();
        assert_eq!((loaded.pairs.len(), loaded.unreadable.len()), (3, 1));
        assert_eq!(loaded.settings["loss_stop"]["line"], 50.0);
        assert_eq!(loaded.settings[SAVED], json!({"PREOPEN_SHARES": "20"}), "实盘开关和无关的变量不搬");
        // 不覆盖已有的账本；旧文件原样
        assert!(migrate(&env, &old, None, false).unwrap_err().contains("不覆盖"));
        assert_eq!(verify(&old), Ok(4));
        // 备份、恢复
        backup_now(&env, "测试").unwrap();
        let copy = list(&Config::load(&env).backup_dir).remove(0);
        restore(&env, &copy).unwrap();
        assert_eq!(verify(&to), Ok(4));
    }
}
