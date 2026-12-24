//! 两路推送：币安的秒线（喂均线），Predict 的盘口。断了自己重连，断线时间和次数都记下来。

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};

use super::links::Feed;
use super::signal::WARM_S;
use super::tape::Book;
use super::world::NEAR_S;
use super::Session;
use crate::network::conn::NetError;
use crate::network::ws::Socket;
use crate::util::num::parse_decimal_wei;
use crate::util::text::{brief, clean};

/// 多久没有任何消息就当作断了：币安每秒都有，Predict 每 15 秒有一次心跳。
const PRICE_QUIET: Duration = Duration::from_secs(10);
const BOOK_QUIET: Duration = Duration::from_secs(40);
const CONNECT: Duration = Duration::from_secs(8);
/// 冷启动时往回补多少秒的秒线。
const HISTORY_S: i64 = 7_200;
const KLINES: i64 = 1_000;

/// 连接好好地用满这么久，下次断了才从头算等待：一连上就断的不能一秒连几次。
const CALM: Duration = Duration::from_secs(60);

/// 重连的等待：第一次马上，之后 1、2、4、8 秒，再往后每 10 秒，加一点随机。
struct Backoff {
    tries: u32,
    since: tokio::time::Instant,
}

impl Backoff {
    fn new() -> Backoff {
        Backoff { tries: 0, since: tokio::time::Instant::now() }
    }
    /// 刚连上。
    fn connected(&mut self) {
        self.since = tokio::time::Instant::now();
    }
    /// 收到了有用的数据。
    fn working(&mut self, s: &Session) {
        if self.since.elapsed() >= s.clock.real(CALM) {
            self.tries = 0;
        }
    }
    async fn wait(&mut self, s: &Session) {
        let base = if self.tries == 0 { 0 } else { (1_000 << (self.tries - 1).min(4)).min(10_000) };
        self.tries += 1;
        let mut r = [0u8; 2];
        let _ = getrandom::fill(&mut r);
        s.clock.sleep_ms(base + (u16::from_le_bytes(r) % 500) as i64).await;
    }
}

/// 价格文本 → 1e-8 为单位的整数。
fn e8(text: &str) -> Option<i64> {
    i64::try_from(parse_decimal_wei(text)? / 10_000_000_000).ok().filter(|p| *p > 0)
}

// --- 币安秒线 -------------------------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct Kline<'a> {
    #[serde(rename = "E")]
    event: i64,
    #[serde(borrow)]
    k: Bar<'a>,
}
#[derive(Deserialize)]
struct Bar<'a> {
    t: i64,
    #[serde(borrow)]
    c: std::borrow::Cow<'a, str>,
    x: bool,
}

pub async fn prices(s: Arc<Session>) {
    let mut pause = Backoff::new();
    for nth in 0.. {
        let host = &s.set.binance_ws[nth % s.set.binance_ws.len()];
        let why = match follow(&s, host, &mut pause).await {
            Ok(never) => match never {},
            Err(e) => e,
        };
        s.links.down(Feed::Price, s.now(), &why);
        pause.wait(&s).await;
    }
}

enum Never {}

async fn follow(s: &Session, host: &str, pause: &mut Backoff) -> Result<Never, String> {
    let mut sock = Socket::connect(&format!("{host}/ws/btcusdt@kline_1s"), &[], s.clock.real(CONNECT)).await?;
    pause.connected();
    loop {
        let text = tokio::time::timeout(s.clock.real(PRICE_QUIET), sock.next()).await.map_err(|_| "10 秒没有收到秒线".to_string())??;
        let seen = s.clock.now_us();
        let Ok(k) = serde_json::from_slice::<Kline>(&text) else { continue }; // 别的通知（比如服务器要重启）
        s.links.up(Feed::Price, seen / 1000, &s.db);
        if !k.k.x {
            continue; // 还没收盘的不用
        }
        let (second, close) = (k.k.t.div_euclid(1000), e8(&k.k.c).ok_or("秒线的价格读不懂")?);
        s.skew.store(seen / 1000 - k.event, Ordering::Relaxed);
        s.links.delay(Feed::Price, seen - k.event * 1000);
        s.links.arrived(Feed::Price, second, k.event, seen);
        feed(s, second, close, seen / 1000).await?;
        pause.working(s);
    }
}

/// 接上一根；中间缺的先用历史接口补齐。
async fn feed(s: &Session, second: i64, close: i64, seen: i64) -> Result<(), String> {
    let next = s.st.lock().avg.next();
    if next > second {
        return Ok(()); // 重连后重复的
    }
    let from = if next == 0 || second - next > HISTORY_S { second - HISTORY_S } else { next };
    let mut list: Vec<(i64, i64)> = vec![];
    if from < second {
        list = history(s, from, second).await?;
        if from != next {
            s.st.lock().avg = Default::default(); // 断得太久：从头热
        }
    }
    list.push((second, close));
    {
        let mut st = s.st.lock();
        for (t, p) in &list {
            st.avg.push(*t, *p);
        }
        // 补历史花了时间的，收到时刻按现在算
        st.price_seen = seen.max(s.now());
        if st.avg.next() != second + 1 {
            return Err("秒线接不上".into());
        }
    }
    s.seconds.lock().extend(list);
    Ok(())
}

/// [from, to) 的秒线。某一秒没有成交、接口没给的，沿用前一秒的收盘价。
async fn history(s: &Session, from: i64, to: i64) -> Result<Vec<(i64, i64)>, String> {
    let mut out: Vec<(i64, i64)> = Vec::with_capacity((to - from) as usize);
    let mut at = from;
    while at < to {
        let last = (at + KLINES).min(to) - 1;
        let path =
            format!("/api/v3/klines?symbol=BTCUSDT&interval=1s&startTime={}&endTime={}&limit={KLINES}", at * 1000, last * 1000 + 999);
        let mut why = String::new();
        let mut page = None;
        for host in &s.set.binance_api {
            match s.http.get(&format!("{host}{path}"), &[], s.clock.real(Duration::from_secs(10))).await {
                Ok(a) if a.status == 200 => {
                    page = Some(a.body);
                    break;
                }
                Ok(a) => why = format!("HTTP {}", a.status),
                Err(NetError { text, .. }) => why = clean(&text),
            }
        }
        let body = page.ok_or_else(|| format!("币安的历史秒线读不到（{}）", brief(&why, 80)))?;
        let rows: Vec<Vec<Value>> = serde_json::from_slice(&body).map_err(|_| "币安的历史秒线读不懂".to_string())?;
        let mut known: BTreeMap<i64, i64> = BTreeMap::new();
        for r in &rows {
            if let (Some(t), Some(p)) = (r.first().and_then(Value::as_i64), r.get(4).and_then(Value::as_str).and_then(e8)) {
                known.insert(t.div_euclid(1000), p);
            }
        }
        for t in at..=last {
            match known.get(&t).copied().or_else(|| out.last().map(|x| x.1)) {
                Some(p) => out.push((t, p)),
                None => return Err("币安的历史秒线缺了开头".into()),
            }
        }
        at = last + 1;
    }
    Ok(out)
}

/// 重启时用存着的秒线接上，少补一点历史。
pub fn warm_from(s: &Session, first: i64, list: &[i64]) {
    if first + list.len() as i64 > s.now() / 1000 - WARM_S {
        let mut st = s.st.lock();
        for (i, p) in list.iter().enumerate() {
            st.avg.push(first + i as i64, *p);
        }
    }
}

// --- Predict 盘口 ---------------------------------------------------------------------------------------------------------

pub async fn books(s: Arc<Session>) {
    if s.set.predict_ws.is_empty() {
        s.links.down(Feed::Book, s.now(), "没有推送接口，改用轮询");
        std::future::pending::<()>().await;
    }
    let mut pause = Backoff::new();
    loop {
        let why = match watch(&s, &mut pause).await {
            Ok(never) => match never {},
            Err(e) => e,
        };
        s.links.down(Feed::Book, s.now(), &why);
        pause.wait(&s).await;
    }
}

async fn watch(s: &Session, pause: &mut Backoff) -> Result<Never, String> {
    let key = [("x-api-key", s.key.clone())];
    let headers = if s.key.is_empty() { &key[..0] } else { &key[..] };
    let mut sock = Socket::connect(&s.set.predict_ws, headers, s.clock.real(CONNECT)).await?;
    pause.connected();
    // 市场 → 是不是还在等订阅后的第一份（那一份是现状，不算延迟）
    let mut on: BTreeMap<String, bool> = BTreeMap::new();
    let mut asked = 0;
    let mut heard = tokio::time::Instant::now();
    loop {
        let want = s.near_markets();
        let mut ask = |method: &str, id: &str| {
            asked += 1;
            json!({"method": method, "requestId": asked, "params": [format!("predictOrderbook/{id}")]}).to_string()
        };
        for id in want.iter().filter(|id| !on.contains_key(*id)) {
            sock.say(&ask("subscribe", id));
        }
        for id in on.keys().filter(|id| !want.contains(*id)) {
            sock.say(&ask("unsubscribe", id));
        }
        on = want.into_iter().map(|id| (id.clone(), on.get(&id).copied().unwrap_or(true))).collect();
        let quiet = heard + s.clock.real(BOOK_QUIET);
        tokio::select! {
            got = sock.next() => {
                heard = tokio::time::Instant::now();
                if let Some(answer) = hear(s, &got?, &mut on)? {
                    sock.say(&answer);
                }
                // 收到第一条正常的消息才算通了：光连上不算，这时近处的盘口还靠轮询
                s.links.up(Feed::Book, s.now(), &s.db);
                pause.working(s);
            }
            _ = s.wanted.notified() => {}
            _ = tokio::time::sleep_until(quiet) => return Err("40 秒没有任何消息".into()),
        }
    }
}

/// 处理一条消息；要回话时返回回什么。
fn hear(s: &Session, text: &Bytes, on: &mut BTreeMap<String, bool>) -> Result<Option<String>, String> {
    let seen = s.clock.now_us();
    let v: Value = serde_json::from_slice(text).map_err(|_| "推送的消息不是 JSON".to_string())?;
    s.links.alive(Feed::Book, seen / 1000);
    let topic = v.get("topic").and_then(Value::as_str).unwrap_or("");
    match topic {
        "heartbeat" => return Ok(Some(json!({"method": "heartbeat", "data": v.get("data")}).to_string())),
        "system" => return Err("服务器要重启，换一条连接".into()),
        _ => {}
    }
    if v.get("type").and_then(Value::as_str) == Some("R") {
        if v.get("success").and_then(Value::as_bool) == Some(false) {
            // 订不上就没有数据：当作断线，换成轮询，过会儿重连再试
            let code = v.pointer("/error/code").and_then(Value::as_str).unwrap_or("?");
            let what = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
            return Err(format!("盘口订阅被拒（{}：{}）", brief(code, 40), brief(&clean(what), 120)));
        }
        return Ok(None);
    }
    let (Some(id), Some(data)) = (topic.strip_prefix("predictOrderbook/"), v.get("data")) else { return Ok(None) };
    let Some(first) = on.get_mut(id) else { return Ok(None) };
    let (now, prices) = (seen / 1000, s.set.rules.prices());
    let mut st = s.st.lock();
    let Some(r) = st.rounds.values_mut().find(|r| r.market == id) else { return Ok(None) };
    let Some(book) = Book::parse(data, r.yes_up, now) else { return Err("推送的盘口读不懂".into()) };
    if !std::mem::take(first) && book.at > 0 {
        s.links.delay(Feed::Book, seen - book.at * 1000);
        s.links.arrived(Feed::Book, id.parse().unwrap_or(0), book.at, seen);
    }
    // 有成交正在结算、对面撞上了模拟单：马上去读成交记录、该补反向就补，不等下一次轮询
    let settling = ["/settlementsPending/asks", "/settlementsPending/bids"]
        .iter()
        .any(|p| data.pointer(p).and_then(Value::as_array).is_some_and(|a| !a.is_empty()));
    let last = data.pointer("/lastOrderSettled/id").and_then(Value::as_str).unwrap_or("").to_string();
    let moved = std::mem::replace(&mut r.last_settled, last.clone()) != last;
    let met = r.show(book, &prices);
    let (start, poke) = (r.start, settling || moved || met);
    drop(st);
    if poke && start - now < NEAR_S * 1000 {
        s.bell(start).notify_one();
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn klines_as_binance_writes_them() {
        let text = r#"{"e":"kline","E":1672515782136,"s":"BTCUSDT","k":{"t":1672515781000,"T":1672515781999,"s":"BTCUSDT","i":"1s","f":100,"L":200,"o":"16500.10","c":"16500.12000000","h":"1","l":"1","v":"1000","n":100,"x":true,"q":"1","V":"5","Q":"0.5","B":"1"}}"#;
        let k: Kline = serde_json::from_str(text).unwrap();
        assert_eq!((k.event, k.k.t, e8(&k.k.c), k.k.x), (1_672_515_782_136, 1_672_515_781_000, Some(1_650_012_000_000), true));
        assert!(serde_json::from_str::<Kline>(r#"{"e":"serverShutdown","E":1}"#).is_err());
        assert_eq!((e8("0"), e8("-1"), e8("x"), e8("87654.32")), (None, None, None, Some(8_765_432_000_000)));
    }
}
