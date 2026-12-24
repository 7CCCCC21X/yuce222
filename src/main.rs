//! 入口：命令行、日志、信号。

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use preopen::app::{App, Boot};
use preopen::cli;
use preopen::config::{Config, Env};
use preopen::network::http_client::Http;
use preopen::notify::{LogRing, RingLayer};
use preopen::telegram::Bot;
use preopen::util::clock::Clock;
use preopen::util::time::{beijing, stamp};
use preopen::web::server::{serve, Web};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

/// 日志时间写北京时间。
struct Beijing;

impl fmt::time::FormatTime for Beijing {
    fn format_time(&self, w: &mut fmt::format::Writer<'_>) -> std::fmt::Result {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        write!(w, "{} {}.{:03}", beijing(ms).date, stamp(ms, true).split(' ').nth(1).unwrap_or(""), ms % 1000)
    }
}

/// 写出去之前再过一遍脱敏：私钥、Key、令牌不管从哪条日志里冒出来都写不进磁盘。在写日志的线程里做，不占交易线程。
struct Masked<W>(W);

impl<W: std::io::Write> std::io::Write for Masked<W> {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.write_all(preopen::util::text::redact(&String::from_utf8_lossy(line)).as_bytes())?;
        Ok(line.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// 日志写到标准输出（journald 收）和按天滚动的文件；都在单独线程写，交易线程不等磁盘。
fn logging(env: &Env, ring: Arc<LogRing>) -> Vec<tracing_appender::non_blocking::WorkerGuard> {
    let filter = EnvFilter::try_new(env.get("LOG_LEVEL").map_or("info", String::as_str)).unwrap_or_else(|_| EnvFilter::new("info"));
    let (out, guard) = tracing_appender::non_blocking(Masked(std::io::stdout()));
    let mut guards = vec![guard];
    let file = env.get("LOG_DIR").filter(|d| !d.trim().is_empty()).and_then(|dir| {
        let keep = env.get("LOG_KEEP_DAYS").and_then(|k| k.parse().ok()).unwrap_or(14);
        let roll = tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("preopen")
            .filename_suffix("log")
            .max_log_files(keep);
        match roll.build(dir) {
            Ok(a) => {
                let (w, g) = tracing_appender::non_blocking(Masked(a));
                guards.push(g);
                Some(fmt::layer().with_timer(Beijing).with_ansi(false).with_target(false).with_writer(w))
            }
            Err(e) => {
                eprintln!("日志文件建不了（{e}），只写标准输出");
                None
            }
        }
    });
    let screen = fmt::layer().with_timer(Beijing).with_ansi(false).with_target(false).with_writer(out);
    tracing_subscriber::registry().with(filter).with(RingLayer(ring)).with(screen).with(file).init();
    guards
}

fn run(env: Env) -> Result<(), String> {
    let ring = Arc::new(LogRing::default());
    let _guards = logging(&env, ring.clone());
    tracing::info!("预挂机器人 {} 启动", preopen::web::view::VERSION);
    let first = Config::load(&env);
    let mut app = App::start(Boot { env, clock: Clock::system(), quotes: true })?;
    let live = app.eng.live();
    let c = &live.config;
    tracing::info!(
        "{}；预挂{}；下单地址 {}；账本 {}",
        if c.dry_run { "模拟运行：不发真实订单" } else { "真实环境" },
        if c.preopen.enabled { "开着" } else { "关着" },
        app.eng.wallet.maker_text(),
        app.eng.store.path().display()
    );
    if !live.trouble.is_empty() && !c.dry_run {
        tracing::warn!("现在不会下单：{}", live.trouble);
    }
    let odd = preopen::config::names::unknown(&first.env);
    if !odd.is_empty() {
        app.eng.notes.tell("env:unknown", format!("⚠️ 配置里有不认识的变量，写了也不起作用：{}", odd.join("、")));
    }
    let odd = preopen::config::names::odd_switches(&first.env);
    if !odd.is_empty() {
        app.eng.notes.tell("env:switch", format!("⚠️ 这些开关的值看不懂（要写 on 或 off）：{}", odd.join("、")));
    }
    let side = app.side().clone();
    if let Some(bind) = first.web.bind {
        let saved = app.web_sessions.take();
        let web = Web::new(app.control.clone(), ring, saved.as_ref());
        let at = side.block_on(serve(web, bind))?;
        tracing::info!(
            "控制台：http://{at}{}",
            if first.web.password_hash.is_empty() { "（还没设口令，登录不了：先运行 hash-password）" } else { "" }
        );
    }
    if let Some(inbox) = app.inbox.take() {
        if !c.secrets.telegram_token.is_empty() && c.admin_id != 0 {
            let api = std::env::var("TELEGRAM_API_BASE").unwrap_or_else(|_| "https://api.telegram.org".into());
            let bot = Bot::new(app.control.clone(), Http::new(&side), &api, &c.secrets.telegram_token, c.admin_id);
            app.eng.spawn(&side, "Telegram", bot.run(inbox));
        } else {
            tracing::info!("没有配置 Telegram（TELEGRAM_BOT_TOKEN 和管理员编号都要填），提醒只在控制台看");
        }
    }
    notify_ready();
    let why = side.block_on(async {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
            return "收不到信号";
        };
        let mut beat = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = term.recv() => return "收到停止信号",
                _ = int.recv() => return "收到中断信号",
                _ = beat.tick() => notify_alive(&app),
            }
        }
    });
    tracing::info!("{why}");
    let left = app.stop();
    if left > 0 {
        tracing::warn!("还有 {left} 个任务没来得及收尾");
    }
    tracing::info!("已停止");
    Ok(())
}

/// 告诉 systemd：启动好了 / 还活着（没用 systemd 时什么都不做）。
fn sd_notify(text: &str) {
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET") {
        if let Ok(s) = std::os::unix::net::UnixDatagram::unbound() {
            let _ = s.send_to(text.as_bytes(), PathBuf::from(path));
        }
    }
}
fn notify_ready() {
    sd_notify("READY=1");
}
/// 只有撤单线程还在转、锁没有卡死时才报平安；卡死了由 systemd 重启，重启后接管挂单。
fn notify_alive(app: &App) {
    if app.eng.state.try_lock_for(std::time::Duration::from_secs(2)).is_some() && app.eng.cancel_alive() {
        sd_notify("WATCHDOG=1");
    } else {
        tracing::error!("撤单循环没有动静，不再报平安：systemd 会重启本程序");
    }
}

fn main() -> ExitCode {
    // 内存里有私钥：崩溃时不写转储，同一账户的别的进程也不能来读
    // SAFETY: 只设置本进程的一个标志。
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut file = None;
    if args.first().is_some_and(|a| a == "--env") {
        args.remove(0);
        if args.is_empty() {
            eprintln!("--env 后面要写配置文件的路径");
            return ExitCode::from(2);
        }
        file = Some(PathBuf::from(args.remove(0)));
    }
    let mut flag = |name: &str| args.iter().position(|a| a == name).map(|i| args.remove(i)).is_some();
    let (rehearse, account) = (flag("--rehearse"), flag("--account"));
    let command = args.first().map_or("run", String::as_str).to_string();
    let arg = |i: usize| args.get(i).map(PathBuf::from);
    let need = |i: usize, what: &str| arg(i).ok_or_else(|| format!("少了{what}\n\n{}", cli::USAGE));
    let done = match command.as_str() {
        "version" | "--version" | "-V" => {
            println!("{}", preopen::web::view::VERSION);
            Ok(())
        }
        "help" | "--help" | "-h" => {
            println!("{}", cli::USAGE);
            Ok(())
        }
        "hash-password" => cli::hash_password(),
        "verify" => need(1, "要检查的文件").and_then(|p| cli::verify_file(&p)),
        "lab-compare" => need(1, "第一台机器的模拟账本").and_then(|a| cli::lab_compare(&a, &need(2, "第二台机器的模拟账本")?)),
        _ => cli::environment(file.as_deref()).and_then(|env| match command.as_str() {
            "run" => run(env),
            "check" => cli::check(&env, account),
            "check-config" => cli::check_config(&env),
            "next-cancel" => cli::next_cancel(&env),
            "ledger-path" => {
                println!("{}", Config::load(&env).db.display());
                Ok(())
            }
            "settings" => cli::settings(&env),
            "handover-check" => cli::handover_check(&env),
            "migrate" => cli::migrate(&env, &need(1, "旧账本的路径")?, arg(2).as_deref(), rehearse),
            "backup" => cli::backup_now(&env, args.get(1).map_or("manual", String::as_str)),
            "backups" => cli::list_backups(&env),
            "handback" => cli::handback(&env),
            "restore" => cli::restore(&env, &need(1, "备份文件")?),
            "lab-report" => cli::lab_report(&env),
            "lab-export" => cli::lab_export(&env, &need(1, "导出到哪个目录")?),
            "probe-ledger" => cli::probe_ledger(&env),
            "approve" => cli::approve(&env, args.get(1).map_or("", String::as_str)),
            other => Err(format!("没有“{other}”这个命令\n\n{}", cli::USAGE)),
        }),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("❌ {e}");
            ExitCode::FAILURE
        }
    }
}
