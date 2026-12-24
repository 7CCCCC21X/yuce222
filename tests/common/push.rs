//! 两个推送服务器：Predict 的盘口（要求协商压缩、有心跳），币安的 1 秒 K 线（也管历史查询）。
//! 协议部分是测试自己写的，不用程序里的客户端代码。

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use base64::Engine;
use flate2::{Compress, Compression, FlushCompress};
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

use super::sim::Sim;

pub struct Push {
    pub predict: SocketAddr,
    pub binance: SocketAddr,
    /// 断开并拒绝新连接。
    pub predict_down: AtomicBool,
    pub binance_down: AtomicBool,
    /// 连着，但不再推秒线。
    pub mute: AtomicBool,
    /// 盘口推送的毛病：1 = 握手完就断；2 = 订阅一律拒绝。
    pub sick: AtomicUsize,
    /// 盘口推送握手成功过几次。
    pub hands: AtomicUsize,
    kick: tokio::sync::Notify,
    pub connects: AtomicUsize,
    /// 推过几份盘口、心跳没人应的次数、没要压缩的连接数。
    pub sent: AtomicUsize,
    pub unanswered: AtomicUsize,
    pub plain: AtomicUsize,
    /// 订阅过的主题、最多同时订阅几个。
    pub topics: Mutex<Vec<String>>,
    pub most: AtomicUsize,
}

/// 某一秒的 BTC 收盘价（美元）：几个周期叠在一起，偏离在正负几十个 bp 之间来回。
pub fn price(second: i64) -> f64 {
    let t = second as f64;
    let wave = 26.0 * (t / 1_500.0).sin() + 13.0 * (t / 311.0).sin() + 3.0 * (t / 37.0).cos();
    (87_000.0 * (1.0 + wave / 10_000.0) * 100.0).round() / 100.0
}

struct Talk {
    out: OwnedWriteHalf,
    z: Compress,
}

impl Talk {
    async fn frame(&mut self, first: u8, body: &[u8]) -> std::io::Result<()> {
        let mut head = vec![first];
        match body.len() {
            n @ 0..=125 => head.push(n as u8),
            n @ 126..=65_535 => {
                head.push(126);
                head.extend((n as u16).to_be_bytes());
            }
            n => {
                head.push(127);
                head.extend((n as u64).to_be_bytes());
            }
        }
        head.extend(body);
        self.out.write_all(&head).await
    }
    async fn text(&mut self, text: &str) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(text.len() + 512);
        self.z.compress_vec(text.as_bytes(), &mut out, FlushCompress::Sync).unwrap();
        out.truncate(out.len() - 4);
        self.frame(0xc1, &out).await
    }
}

/// 读一帧客户端发的（都带掩码）。返回（类型, 内容）。
async fn heard(r: &mut OwnedReadHalf) -> std::io::Result<(u8, Vec<u8>)> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).await?;
    assert!(b[1] & 0x80 != 0, "客户端的帧必须带掩码");
    let len = match b[1] & 0x7f {
        126 => {
            let mut n = [0u8; 2];
            r.read_exact(&mut n).await?;
            u16::from_be_bytes(n) as usize
        }
        n => n as usize,
    };
    let mut mask = [0u8; 4];
    r.read_exact(&mut mask).await?;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    body.iter_mut().enumerate().for_each(|(i, x)| *x ^= mask[i % 4]);
    Ok((b[0] & 0x0f, body))
}

async fn head(io: &mut TcpStream) -> Option<(String, BTreeMap<String, String>)> {
    let (mut all, mut b) = (vec![], [0u8; 1]);
    while !all.ends_with(b"\r\n\r\n") {
        io.read_exact(&mut b).await.ok()?;
        all.push(b[0]);
    }
    let text = String::from_utf8(all).ok()?;
    let mut lines = text.lines();
    let path = lines.next()?.split_whitespace().nth(1)?.to_string();
    Some((path, lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect()))
}

async fn upgrade(mut io: TcpStream, h: &BTreeMap<String, String>) -> Option<(OwnedReadHalf, Talk)> {
    let accept = Sha1::digest(format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", h.get("sec-websocket-key")?));
    let accept = base64::engine::general_purpose::STANDARD.encode(accept);
    let said = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n");
    io.write_all(said.as_bytes()).await.ok()?;
    let (r, w) = io.into_split();
    Some((r, Talk { out: w, z: Compress::new(Compression::fast(), false) }))
}

fn kline(second: i64, closed: bool, now: i64) -> String {
    let p = format!("{:.8}", price(second));
    json!({"e": "kline", "E": now, "s": "BTCUSDT", "k": {"t": second * 1000, "T": second * 1000 + 999, "s": "BTCUSDT", "i": "1s", "f": 1, "L": 2, "o": p, "c": p, "h": p, "l": p,
           "v": "1", "n": 3, "x": closed, "q": "1", "V": "1", "Q": "1", "B": "0"}})
    .to_string()
}

impl Push {
    pub async fn start(sim: Arc<Sim>) -> Arc<Push> {
        let (a, b) = (TcpListener::bind("127.0.0.1:0").await.unwrap(), TcpListener::bind("127.0.0.1:0").await.unwrap());
        let p = Arc::new(Push {
            predict: a.local_addr().unwrap(),
            binance: b.local_addr().unwrap(),
            predict_down: false.into(),
            binance_down: false.into(),
            mute: false.into(),
            sick: 0.into(),
            hands: 0.into(),
            kick: Default::default(),
            connects: 0.into(),
            sent: 0.into(),
            unanswered: 0.into(),
            plain: 0.into(),
            topics: Mutex::default(),
            most: 0.into(),
        });
        for (listener, binance) in [(a, false), (b, true)] {
            let (p, sim) = (p.clone(), sim.clone());
            tokio::spawn(async move {
                while let Ok((io, _)) = listener.accept().await {
                    let (p, sim) = (p.clone(), sim.clone());
                    tokio::spawn(async move {
                        let down = if binance { &p.binance_down } else { &p.predict_down };
                        if down.load(Ordering::Relaxed) {
                            return;
                        }
                        let work = async {
                            if binance {
                                p.binance(io, &sim).await
                            } else {
                                p.predict(io, &sim).await
                            }
                        };
                        tokio::select! {
                            _ = work => {}
                            _ = async { loop { p.kick.notified().await; if down.load(Ordering::Relaxed) { return } } } => {}
                        }
                    });
                }
            });
        }
        p
    }

    pub fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("LAB", "on".into()),
            ("LAB_PREDICT_WS", format!("ws://{}/ws", self.predict)),
            ("LAB_BINANCE_WS", format!("ws://{}", self.binance)),
            ("LAB_BINANCE_API", format!("http://{}", self.binance)),
        ]
    }

    pub fn cut(&self, predict: Option<bool>, binance: Option<bool>) {
        if let Some(x) = predict {
            self.predict_down.store(x, Ordering::Relaxed);
        }
        if let Some(x) = binance {
            self.binance_down.store(x, Ordering::Relaxed);
        }
        self.kick.notify_waiters();
    }

    async fn binance(&self, mut io: TcpStream, sim: &Sim) -> Option<()> {
        let (path, h) = head(&mut io).await?;
        if let Some(q) = path.strip_prefix("/api/v3/klines?") {
            let get = |k: &str| q.split('&').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=')).and_then(|v| v.parse::<i64>().ok());
            let (from, to) = (get("startTime")? / 1000, get("endTime")? / 1000);
            assert!(q.contains("symbol=BTCUSDT") && q.contains("interval=1s") && get("limit")? <= 1000, "{q}");
            let now = sim.clock.now_ms() / 1000;
            // 每隔 97 秒有一秒没有成交，接口不给那一根
            let rows: Vec<Value> = (from..=to.min(now))
                .filter(|s| s % 97 != 0 || *s == from)
                .map(|s| json!([s * 1000, "1", "1", "1", format!("{:.2}", price(s)), "1", s * 1000 + 999, "1", 3, "1", "1", "0"]))
                .collect();
            let body = Value::Array(rows).to_string();
            let _ = io
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
            return None;
        }
        assert_eq!(path, "/ws/btcusdt@kline_1s");
        let (mut r, mut t) = upgrade(io, &h).await?;
        self.connects.fetch_add(1, Ordering::Relaxed);
        let mut second = sim.clock.now_ms().div_euclid(1000);
        let mut n = 0u32;
        loop {
            sim.clock.sleep_until_ms((second + 1) * 1000 + 15).await;
            let now = sim.clock.now_ms();
            // 睡过头时补上中间的
            while (second + 1) * 1000 <= now {
                if !self.mute.load(Ordering::Relaxed) {
                    t.text(&kline(second, true, (second + 1) * 1000 + 5)).await.ok()?;
                    t.text(&kline(second + 1, false, now)).await.ok()?;
                }
                second += 1;
            }
            n += 1;
            if n.is_multiple_of(20) {
                t.frame(0x89, b"beat").await.ok()?;
                loop {
                    if heard(&mut r).await.ok()? == (10, b"beat".to_vec()) {
                        break;
                    }
                }
            }
        }
    }

    async fn predict(&self, mut io: TcpStream, sim: &Sim) -> Option<()> {
        let (path, h) = head(&mut io).await?;
        assert!(path.starts_with("/ws"));
        if !h.get("sec-websocket-extensions").is_some_and(|e| e.contains("permessage-deflate"))
            || h.get("x-api-key").is_none_or(|k| k.is_empty())
        {
            self.plain.fetch_add(1, Ordering::Relaxed);
            let _ = io.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
            return None;
        }
        let (mut r, mut t) = upgrade(io, &h).await?;
        self.connects.fetch_add(1, Ordering::Relaxed);
        self.hands.fetch_add(1, Ordering::Relaxed);
        if self.sick.load(Ordering::Relaxed) == 1 {
            return None;
        }
        let (tx, mut asks) = tokio::sync::mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Ok(f) = heard(&mut r).await {
                if tx.send(f).is_err() {
                    return;
                }
            }
        });
        // 市场 → 上次推的时候改到什么时刻
        let (mut on, mut beat, mut echo) = (BTreeMap::<u64, i64>::new(), sim.clock.now_ms() + 15_000, 0i64);
        loop {
            tokio::select! {
                f = asks.recv() => {
                    let v: Value = serde_json::from_slice(&f?.1).ok()?;
                    match v["method"].as_str() {
                        Some("heartbeat") => echo = v["data"].as_i64()?,
                        Some(m) => {
                            let topic = v["params"][0].as_str()?;
                            let id: u64 = topic.strip_prefix("predictOrderbook/")?.parse().ok()?;
                            if self.sick.load(Ordering::Relaxed) == 2 {
                                let error = json!({"code": "internal_server_error", "message": "try again"});
                                t.text(&json!({"type": "R", "requestId": v["requestId"], "success": false, "error": error}).to_string()).await.ok()?;
                                continue;
                            }
                            t.text(&json!({"type": "R", "requestId": v["requestId"], "success": true}).to_string()).await.ok()?;
                            if m == "subscribe" {
                                self.topics.lock().push(topic.into());
                                on.insert(id, -1);
                                self.most.fetch_max(on.len(), Ordering::Relaxed);
                            } else {
                                on.remove(&id);
                            }
                        }
                        None => return None,
                    }
                }
                _ = sim.clock.sleep_ms(100) => {}
            }
            let now = sim.clock.now_ms();
            for (id, last) in &mut on {
                let Some(book) = sim.floor_book(*id) else { continue };
                let at = book["updateTimestampMs"].as_i64()?;
                if at != *last {
                    *last = at;
                    self.sent.fetch_add(1, Ordering::Relaxed);
                    t.text(&json!({"type": "M", "topic": format!("predictOrderbook/{id}"), "data": book}).to_string()).await.ok()?;
                }
            }
            if now >= beat {
                if echo == -1 {
                    self.unanswered.fetch_add(1, Ordering::Relaxed);
                    reader.abort();
                    return None;
                }
                echo = -1;
                beat = now + 15_000;
                t.text(&json!({"type": "M", "topic": "heartbeat", "data": now}).to_string()).await.ok()?;
            }
        }
    }
}
