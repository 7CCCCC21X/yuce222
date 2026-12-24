//! 连接通道（Lane）：每条通道有自己的预热长连接（一主一备），互不排队。
//!
//! - 连接在后台建立并保活（HTTP/2 PING），请求到来时不做 DNS、TCP、TLS；
//! - 开 `TCP_NODELAY`，写出去迟迟没有确认的连接由内核和 PING 两路发现，换到备用连接；
//! - 只有“确定没发出去”的请求才换一条连接重发，绝不把可能已经到达对方的下单请求再发一遍；
//! - 记录每次请求真正写进套接字的时刻，用来区分本地耗时和网络耗时。

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use parking_lot::{Mutex, RwLock};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::runtime::Handle;

pub type Body = Full<Bytes>;

/// 单个应答最多读这么多。
const MAX_BODY: usize = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// 写出去这么久没有确认，内核就断开连接。
const USER_TIMEOUT_MS: u32 = 6_000;
const DNS_TTL: Duration = Duration::from_secs(60);

static BOOT: LazyLock<Instant> = LazyLock::new(Instant::now);

fn nanos() -> u64 {
    BOOT.elapsed().as_nanos() as u64
}

fn from_nanos(n: u64) -> Instant {
    *BOOT + Duration::from_nanos(n)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// 确定没有发出去。
    NotSent,
    /// 发出后规定时间内没有应答：结果未知。
    Timeout,
    /// 发出后连接断了：结果未知。
    Broken,
}

#[derive(Clone, Debug)]
pub struct NetError {
    pub fault: Fault,
    pub text: String,
    /// 请求写进套接字的时刻；没有写出过是 None。
    pub wire: Option<Instant>,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

fn not_sent(text: impl Into<String>) -> NetError {
    NetError { fault: Fault::NotSent, text: text.into(), wire: None }
}

/// 一次请求各阶段的时刻。
#[derive(Clone, Copy, Debug)]
pub struct Trip {
    pub called: Instant,
    /// 第一个字节写进套接字的时刻。
    pub wire: Instant,
    /// 收到应答头。
    pub head: Instant,
    pub done: Instant,
    /// 没有现成连接，临时新建的。
    pub cold: bool,
}

#[derive(Clone, Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
    pub trip: Trip,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scheme {
    Https,
    Http,
    /// 不加密的 HTTP/2，只用于本机测试。
    H2c,
}

/// 目标服务器。
#[derive(Clone, Debug)]
pub struct Endpoint {
    scheme: Scheme,
    pub host: String,
    pub port: u16,
    proxy: Option<Proxy>,
}

#[derive(Clone, Debug)]
struct Proxy {
    host: String,
    port: u16,
    auth: Option<String>,
}

impl Endpoint {
    /// 从地址里取协议、主机、端口；返回（目标, 剩下的路径）。
    pub fn parse(url: &str) -> Result<(Endpoint, String), String> {
        let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
            (Scheme::Https, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (Scheme::Http, r)
        } else if let Some(r) = url.strip_prefix("h2c://") {
            (Scheme::H2c, r)
        } else {
            return Err("地址必须以 https:// 或 http:// 开头".into());
        };
        let split = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(split);
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let default = if scheme == Scheme::Https { 443 } else { 80 };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') || h.ends_with(']') => (h, p.parse().map_err(|_| "地址里的端口无效".to_string())?),
            _ => (authority, default),
        };
        if host.is_empty() {
            return Err("地址里没有主机名".into());
        }
        let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
        let proxy = if scheme == Scheme::Https { env_proxy(&host)? } else { None };
        Ok((Endpoint { scheme, host, port, proxy }, path.to_string()))
    }

    pub fn authority(&self) -> String {
        let default = if self.scheme == Scheme::Https { 443 } else { 80 };
        if self.port == default {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn uri_scheme(&self) -> &'static str {
        if self.scheme == Scheme::Https {
            "https"
        } else {
            "http"
        }
    }
}

/// `HTTPS_PROXY` / `NO_PROXY`。谷歌云服务器一般没有；有的话照用。
fn env_proxy(host: &str) -> Result<Option<Proxy>, String> {
    let var = |a: &str, b: &str| std::env::var(a).or_else(|_| std::env::var(b)).unwrap_or_default();
    proxy_for(host, &var("HTTPS_PROXY", "https_proxy"), &var("NO_PROXY", "no_proxy"))
}

fn proxy_for(host: &str, raw: &str, no: &str) -> Result<Option<Proxy>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    for item in no.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let item = item.trim_start_matches('*').trim_start_matches('.');
        if item.is_empty() || host == item || host.ends_with(&format!(".{item}")) {
            return Ok(None);
        }
    }
    let rest = raw.trim().strip_prefix("http://").unwrap_or(raw.trim()).trim_end_matches('/');
    let (auth, address) = match rest.rsplit_once('@') {
        Some((a, h)) => (Some(a.to_string()), h),
        None => (None, rest),
    };
    let read = || {
        let (host, port) = address.rsplit_once(':')?;
        Some(Proxy { host: host.to_string(), port: port.parse().ok()?, auth: auth.clone() })
            .filter(|p| !p.host.is_empty() && !p.host.contains('/'))
    };
    // 读不懂时不能悄悄直连，也不能拿错误的地址一直试
    read()
        .map(Some)
        .ok_or_else(|| "环境变量 HTTPS_PROXY 要写成 http://主机:端口（不支持 https:// 和 socks5:// 开头的）；不用代理就去掉它".into())
}

/// 套接字上的读写计量。
#[derive(Default)]
pub struct Meter {
    pub tx: AtomicU64,
    pub rx: AtomicU64,
    last_rx: AtomicU64,
    ring: Ring,
}

struct Ring {
    at: [AtomicU64; 256],
    next: AtomicUsize,
}

impl Default for Ring {
    fn default() -> Self {
        Ring { at: std::array::from_fn(|_| AtomicU64::new(0)), next: AtomicUsize::new(0) }
    }
}

impl Meter {
    fn wrote(&self, n: usize) {
        self.tx.fetch_add(n as u64, Ordering::Relaxed);
        let slot = self.ring.next.fetch_add(1, Ordering::Relaxed) % 256;
        self.ring.at[slot].store(nanos(), Ordering::Release);
    }
    /// `called` 之后第一次写套接字的时刻。
    fn first_write(&self, called: u64) -> Option<u64> {
        self.ring.at.iter().map(|a| a.load(Ordering::Acquire)).filter(|t| *t >= called).min()
    }
}

/// 全进程的网络收发量。
pub static TOTAL_TX: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_RX: AtomicU64 = AtomicU64::new(0);

struct Metered<S> {
    io: S,
    meter: Arc<Meter>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Metered<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.io).poll_read(cx, buf);
        if matches!(r, Poll::Ready(Ok(()))) {
            let n = (buf.filled().len() - before) as u64;
            self.meter.rx.fetch_add(n, Ordering::Relaxed);
            TOTAL_RX.fetch_add(n, Ordering::Relaxed);
            self.meter.last_rx.store(nanos(), Ordering::Relaxed);
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            self.meter.wrote(n);
            TOTAL_TX.fetch_add(n as u64, Ordering::Relaxed);
        }
        r
    }
    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = r {
            self.meter.wrote(n);
            TOTAL_TX.fetch_add(n as u64, Ordering::Relaxed);
        }
        r
    }
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// 解析结果缓存：（什么时候解析的, 地址）。后台建连接时用，热路径不碰。成功过的结果一直留着。
static DNS: LazyLock<Mutex<BTreeMap<String, (Instant, Vec<SocketAddr>)>>> = LazyLock::new(Default::default);

async fn look_up(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let mut list: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    list.sort_by_key(|a| a.is_ipv6()); // 谷歌云默认只有 IPv4 出口
    if list.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "域名没有解析结果"));
    }
    DNS.lock().insert(format!("{host}:{port}"), (Instant::now(), list.clone()));
    Ok(list)
}

/// 有以前的结果就先用，过期了在后台重新解析：解析服务器没反应时，不能让好好的地址也连不上。
async fn resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let known = DNS.lock().get(&format!("{host}:{port}")).cloned();
    match known {
        Some((at, list)) => {
            if at.elapsed() >= DNS_TTL {
                let host = host.to_string();
                tokio::spawn(async move { look_up(&host, port).await.map(drop) });
            }
            Ok(list)
        }
        None => look_up(host, port).await,
    }
}

/// 第 `nth` 次建连接：从不同的地址试起，几条连接不挤在同一个节点上，坏掉的节点也不会反复撞。
fn spread(mut list: Vec<SocketAddr>, nth: usize) -> Vec<SocketAddr> {
    let v4 = list.iter().take_while(|a| a.is_ipv4()).count();
    let n = if v4 > 0 { v4 } else { list.len() };
    list[..n].rotate_left(nth % n.max(1));
    list
}

async fn dial(host: &str, port: u16, nth: usize) -> io::Result<TcpStream> {
    let list = spread(resolve(host, port).await?, nth);
    let mut last = io::Error::new(io::ErrorKind::NotFound, "没有可用地址");
    for address in list.iter().take(4) {
        match tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(address)).await {
            Ok(Ok(s)) => {
                s.set_nodelay(true)?;
                let sock = socket2::SockRef::from(&s);
                let _ = sock.set_keepalive(true);
                #[cfg(target_os = "linux")]
                let _ = sock.set_tcp_user_timeout(Some(Duration::from_millis(USER_TIMEOUT_MS as u64)));
                return Ok(s);
            }
            Ok(Err(e)) => last = e,
            Err(_) => last = io::Error::new(io::ErrorKind::TimedOut, "连接超时"),
        }
    }
    // 地址可能换了：下次在后台重新解析
    if let Some((at, _)) = DNS.lock().get_mut(&format!("{host}:{port}")) {
        *at = at.checked_sub(DNS_TTL).unwrap_or(*at);
    }
    Err(last)
}

/// 经代理建立到目标的隧道。
async fn tunnel(p: &Proxy, host: &str, port: u16, nth: usize) -> io::Result<TcpStream> {
    use base64::Engine;
    let mut s = dial(&p.host, p.port, nth).await?;
    let auth = p
        .auth
        .as_ref()
        .map_or(String::new(), |a| format!("Proxy-Authorization: Basic {}\r\n", base64::engine::general_purpose::STANDARD.encode(a)));
    s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}\r\n").as_bytes()).await?;
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 || s.read(&mut byte).await? == 0 {
            return Err(io::Error::other("代理没有正常应答"));
        }
        head.push(byte[0]);
    }
    let line = String::from_utf8_lossy(&head);
    let status = line.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        return Err(io::Error::other(format!("代理拒绝了到 {host} 的连接（{status}）")));
    }
    Ok(s)
}

static TLS: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| tls_config(&[b"h2", b"http/1.1"]));
/// WebSocket 用：只谈 HTTP/1.1。
static TLS_H1: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| tls_config(&[b"http/1.1"]));

fn tls_config(alpn: &[&[u8]]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS 版本")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(config)
}

enum Sender {
    H2(http2::SendRequest<Body>),
    H1(tokio::sync::Mutex<http1::SendRequest<Body>>),
}

struct Conn {
    sender: Sender,
    meter: Arc<Meter>,
    /// 出过可疑情况（连续超时），不再用于新请求。
    suspect: AtomicBool,
    timeouts: AtomicUsize,
    born: Instant,
    born_ns: u64,
}

impl Conn {
    fn usable(&self) -> bool {
        !self.suspect.load(Ordering::Relaxed)
            && match &self.sender {
                Sender::H2(s) => !s.is_closed(),
                Sender::H1(m) => m.try_lock().map_or(true, |s| !s.is_closed()),
            }
    }
}

/// 多久探一次、探了多久没回音就算断。
#[derive(Clone, Copy, Debug)]
pub struct Beat {
    pub every: Duration,
    pub wait: Duration,
}

/// 一般通道。
pub const CALM: Beat = Beat { every: Duration::from_secs(8), wait: Duration::from_secs(4) };
/// 撤单通道：悄悄断掉的连接要尽快发现，不能等到点了才知道。
pub const ALERT: Beat = Beat { every: Duration::from_millis(2_500), wait: Duration::from_millis(1_500) };

async fn open(ep: &Endpoint, nth: usize, beat: Beat) -> io::Result<Conn> {
    let work = async {
        let tcp = match &ep.proxy {
            Some(p) => tunnel(p, &ep.host, ep.port, nth).await?,
            None => dial(&ep.host, ep.port, nth).await?,
        };
        let meter = Arc::new(Meter::default());
        let metered = Metered { io: tcp, meter: meter.clone() };
        let (h2, io): (bool, Box<dyn Io>) = match ep.scheme {
            Scheme::Http => (false, Box::new(metered)),
            Scheme::H2c => (true, Box::new(metered)),
            Scheme::Https => {
                let name = ServerName::try_from(ep.host.clone()).map_err(io::Error::other)?;
                let tls = tokio_rustls::TlsConnector::from(TLS.clone()).connect(name, metered).await?;
                (tls.get_ref().1.alpn_protocol() == Some(b"h2"), Box::new(tls))
            }
        };
        let io = TokioIo::new(io);
        let sender = if h2 {
            let (tx, conn) = http2::Builder::new(TokioExecutor::new())
                .timer(TokioTimer::new())
                .keep_alive_interval(beat.every)
                .keep_alive_timeout(beat.wait)
                .keep_alive_while_idle(true)
                .initial_stream_window_size(2 << 20)
                .initial_connection_window_size(8 << 20)
                .handshake(io)
                .await
                .map_err(io::Error::other)?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Sender::H2(tx)
        } else {
            let (tx, conn) = http1::handshake(io).await.map_err(io::Error::other)?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Sender::H1(tokio::sync::Mutex::new(tx))
        };
        Ok(Conn { sender, meter, suspect: AtomicBool::new(false), timeouts: AtomicUsize::new(0), born: Instant::now(), born_ns: nanos() })
    };
    tokio::time::timeout(CONNECT_TIMEOUT, work).await.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "建立连接超时")))
}

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// 建一条只跑 HTTP/1.1 的连接（经代理、TLS 都办好），给 WebSocket 用。
pub async fn plain(ep: &Endpoint, nth: usize) -> io::Result<Box<dyn Io>> {
    let work = async {
        let tcp = match &ep.proxy {
            Some(p) => tunnel(p, &ep.host, ep.port, nth).await?,
            None => dial(&ep.host, ep.port, nth).await?,
        };
        let metered = Metered { io: tcp, meter: Arc::default() };
        if ep.scheme != Scheme::Https {
            return Ok(Box::new(metered) as Box<dyn Io>);
        }
        let name = ServerName::try_from(ep.host.clone()).map_err(io::Error::other)?;
        Ok(Box::new(tokio_rustls::TlsConnector::from(TLS_H1.clone()).connect(name, metered).await?) as Box<dyn Io>)
    };
    tokio::time::timeout(CONNECT_TIMEOUT, work).await.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "建立连接超时")))
}

/// 一次请求走哪条连接。
#[derive(Default, Debug)]
pub struct Route {
    /// 尽量不走这一条（重发时换路）；0 = 随意。
    pub avoid: AtomicUsize,
    /// 不用现成的，新建一条。
    fresh: bool,
    /// 实际走了哪一条。
    pub used: AtomicUsize,
    /// 什么时候交出去的。
    handed: AtomicU64,
}

impl Route {
    pub fn fresh() -> Route {
        Route { fresh: true, ..Default::default() }
    }
}

/// 一条通道的运行状况。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct LaneStatus {
    pub name: &'static str,
    pub warm: usize,
    pub want: usize,
    pub opened: u64,
    pub failed: u64,
    pub cold: u64,
    pub last_error: String,
    /// 最近一次收到对方字节距今（毫秒）。
    pub idle_ms: Option<u64>,
}

pub struct Lane {
    pub name: &'static str,
    endpoint: Endpoint,
    conns: RwLock<Vec<Arc<Conn>>>,
    want: usize,
    beat: Beat,
    /// 建过几次连接（含没建成的）：每次换一个地址试起。
    dials: AtomicUsize,
    turn: AtomicUsize,
    handle: Handle,
    wake: tokio::sync::Notify,
    stopped: AtomicBool,
    opened: AtomicU64,
    failed: AtomicU64,
    cold: AtomicU64,
    last_error: Mutex<String>,
}

impl Lane {
    /// 在 `handle` 指定的运行时上建立并维护 `want` 条连接。
    pub fn start(name: &'static str, endpoint: Endpoint, want: usize, handle: &Handle) -> Arc<Lane> {
        Lane::start_with(name, endpoint, want, handle, CALM)
    }

    pub fn start_with(name: &'static str, endpoint: Endpoint, want: usize, handle: &Handle, beat: Beat) -> Arc<Lane> {
        let lane = Arc::new(Lane {
            name,
            endpoint,
            conns: RwLock::new(vec![]),
            want,
            beat,
            dials: AtomicUsize::new(0),
            turn: AtomicUsize::new(0),
            handle: handle.clone(),
            wake: tokio::sync::Notify::new(),
            stopped: AtomicBool::new(false),
            opened: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            cold: AtomicU64::new(0),
            last_error: Mutex::new(String::new()),
        });
        if want > 0 {
            handle.spawn(keep_warm(Arc::downgrade(&lane)));
        }
        lane
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.wake.notify_waiters();
        self.conns.write().clear();
    }

    /// 现成可用的连接数。
    pub fn warm(&self) -> usize {
        self.conns.read().iter().filter(|c| c.usable()).count()
    }

    /// 等到至少有 `n` 条现成连接或超时。
    pub async fn ready(&self, n: usize, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while self.warm() < n {
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    pub fn status(&self) -> LaneStatus {
        let last = self.conns.read().iter().map(|c| c.meter.last_rx.load(Ordering::Relaxed)).max().filter(|t| *t > 0);
        LaneStatus {
            name: self.name,
            warm: self.warm(),
            want: self.want,
            opened: self.opened.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            cold: self.cold.load(Ordering::Relaxed),
            last_error: self.last_error.lock().clone(),
            idle_ms: last.map(|t| nanos().saturating_sub(t) / 1_000_000),
        }
    }

    /// 轮流取一条现成连接；最近明显没动静的排在后面。
    fn pick(&self, skip: &[usize]) -> Option<Arc<Conn>> {
        let conns = self.conns.read();
        let n = conns.len();
        let start = self.turn.fetch_add(1, Ordering::Relaxed);
        // 正常的连接至少每次探活都会收到回音：比最新鲜的一条安静出两轮以上的，多半已经断了
        let heard = |c: &Conn| c.meter.last_rx.load(Ordering::Relaxed).max(c.born_ns);
        let newest = conns.iter().filter(|c| c.usable()).map(|c| heard(c)).max().unwrap_or(0);
        let quiet = (self.beat.every + self.beat.wait).as_nanos() as u64;
        let mut busy = None;
        let mut stale = None;
        for i in 0..n {
            let c = &conns[(start + i) % n];
            if skip.contains(&(Arc::as_ptr(c) as usize)) || !c.usable() {
                continue;
            }
            match &c.sender {
                Sender::H2(_) if heard(c) + quiet < newest => stale = Some(c.clone()),
                Sender::H2(_) => return Some(c.clone()),
                Sender::H1(m) if m.try_lock().is_ok() => return Some(c.clone()),
                Sender::H1(_) => busy = Some(c.clone()),
            }
        }
        // HTTP/1 的连接都忙着：没到上限就新建，否则排队
        if stale.is_some() || conns.iter().filter(|c| c.usable()).count() < 16 {
            stale
        } else {
            busy
        }
    }

    /// 走这条路的请求是什么时候写进套接字的。
    pub fn written(&self, route: &Route) -> Option<Instant> {
        let spot = route.used.load(Ordering::Relaxed);
        let conns = self.conns.read();
        let conn = conns.iter().find(|c| Arc::as_ptr(c) as usize == spot)?;
        conn.meter.first_write(route.handed.load(Ordering::Relaxed)).map(from_nanos)
    }

    /// 这条连接可疑（对方回了别的连接、它却没有动静）：不再用于新请求。
    pub fn doubt(&self, spot: usize, since: Instant) {
        let since = since.saturating_duration_since(*BOOT).as_nanos() as u64;
        for c in self.conns.read().iter().filter(|c| Arc::as_ptr(c) as usize == spot) {
            if c.meter.last_rx.load(Ordering::Relaxed) < since {
                c.suspect.store(true, Ordering::Relaxed);
                self.wake.notify_one();
            }
        }
    }

    async fn connect(&self) -> Result<Arc<Conn>, NetError> {
        let (ep, beat, nth) = (self.endpoint.clone(), self.beat, self.dials.fetch_add(1, Ordering::Relaxed));
        // 连接的读写任务要留在本通道的运行时上
        let made = self.handle.spawn(async move { open(&ep, nth, beat).await }).await;
        match made {
            Ok(Ok(c)) => {
                let c = Arc::new(c);
                self.opened.fetch_add(1, Ordering::Relaxed);
                let mut conns = self.conns.write();
                conns.retain(|c| c.usable()); // 没有保活任务的通道靠这里清掉断了的
                conns.push(c.clone());
                Ok(c)
            }
            Ok(Err(e)) => {
                self.failed.fetch_add(1, Ordering::Relaxed);
                let text = format!("连不上 {}：{e}", self.endpoint.host);
                *self.last_error.lock() = text.clone();
                Err(not_sent(text))
            }
            Err(_) => Err(not_sent("网络任务已停止")),
        }
    }

    /// 发一个请求。`path` 以 `/` 开头。
    pub async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&'static str, String)],
        body: Bytes,
        wait: Duration,
    ) -> Result<Answer, NetError> {
        self.send_by(method, path, headers, body, wait, &Route::default()).await
    }

    /// 同上，另外说明避开哪条连接，并记下用了哪条。
    pub async fn send_by(
        &self,
        method: &str,
        path: &str,
        headers: &[(&'static str, String)],
        body: Bytes,
        wait: Duration,
        route: &Route,
    ) -> Result<Answer, NetError> {
        let called = Instant::now();
        let deadline = called + wait;
        let h1 = self.endpoint.scheme == Scheme::Http;
        // 试过的连接，按地址记
        let mut tried: Vec<usize> = vec![];
        // 只有一条可用时，要避开的那条也比没有强
        let avoid = route.avoid.load(Ordering::Relaxed);
        if avoid != 0 && self.conns.read().iter().filter(|c| c.usable()).count() > 1 {
            tried.push(avoid);
        }
        let mut fresh = route.fresh;
        let mut cold = false;
        let build = |h2: bool| {
            let mut b = hyper::Request::builder().method(method);
            b = if h2 {
                b.uri(format!("{}://{}{path}", self.endpoint.uri_scheme(), self.endpoint.authority()))
            } else {
                b.uri(path).header("host", self.endpoint.authority())
            };
            for (k, v) in headers {
                b = b.header(*k, v.as_str());
            }
            if !body.is_empty() || method == "POST" {
                b = b.header("content-type", "application/json").header("content-length", body.len());
            }
            b.body(Full::new(body.clone())).map_err(|e| not_sent(format!("请求内容有误：{e}")))
        };
        loop {
            let conn = match (!std::mem::take(&mut fresh)).then(|| self.pick(&tried)).flatten() {
                Some(c) => c,
                None => {
                    cold = true;
                    self.cold.fetch_add(1, Ordering::Relaxed);
                    let left = deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(left, self.connect()).await {
                        Ok(made) => made?,
                        Err(_) => return Err(not_sent(format!("连不上 {}：超时", self.endpoint.host))),
                    }
                }
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(not_sent("排队超时，没有发出"));
            }
            let is_h2 = matches!(conn.sender, Sender::H2(_));
            debug_assert!(!(h1 && is_h2));
            let request = build(is_h2)?;
            let queued = nanos();
            route.used.store(Arc::as_ptr(&conn) as usize, Ordering::Relaxed);
            route.handed.store(queued, Ordering::Relaxed);
            match tokio::time::timeout(left, exchange(&conn, request)).await {
                Ok(Ok((status, headers, head, body))) => {
                    conn.timeouts.store(0, Ordering::Relaxed);
                    let wire = conn.meter.first_write(queued).map_or(head, |t| from_nanos(t).min(head));
                    return Ok(Answer { status, headers, body, trip: Trip { called, wire, head, done: Instant::now(), cold } });
                }
                Ok(Err(e)) if e.fault == Fault::NotSent && tried.len() < 4 => {
                    // 确定没发出去：换一条连接再发
                    self.wake.notify_one();
                    tried.push(Arc::as_ptr(&conn) as usize);
                }
                Ok(Err(mut e)) => {
                    self.wake.notify_one();
                    *self.last_error.lock() = e.text.clone();
                    e.wire = conn.meter.first_write(queued).filter(|_| e.fault != Fault::NotSent).map(from_nanos);
                    return Err(e);
                }
                Err(_) => {
                    // 这段时间里对方一个字节都没来过，或者接连超时：换连接
                    let silent = conn.meter.last_rx.load(Ordering::Relaxed) < queued;
                    if conn.timeouts.fetch_add(1, Ordering::Relaxed) + 1 >= 2 || silent {
                        conn.suspect.store(true, Ordering::Relaxed);
                        self.wake.notify_one();
                    }
                    // 哪怕还没看到写出，也可能留在发送缓冲里随后发出：一律当作结果未知
                    let text = format!("{} 秒内没有应答", wait.as_secs_f64().ceil() as u64);
                    *self.last_error.lock() = text.clone();
                    return Err(NetError { fault: Fault::Timeout, text, wire: conn.meter.first_write(queued).map(from_nanos) });
                }
            }
        }
    }
}

/// 对方明确说这个请求没有处理（REFUSED_STREAM）。
fn refused_stream(e: &hyper::Error) -> bool {
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        if let Some(h) = s.downcast_ref::<h2::Error>() {
            return h.reason() == Some(h2::Reason::REFUSED_STREAM);
        }
        source = s.source();
    }
    false
}

async fn exchange(conn: &Conn, request: hyper::Request<Body>) -> Result<(u16, hyper::HeaderMap, Instant, Bytes), NetError> {
    let judge = |mut e: hyper::client::conn::TrySendError<hyper::Request<Body>>| {
        let unsent = e.take_message().is_some() || refused_stream(e.error());
        NetError { fault: if unsent { Fault::NotSent } else { Fault::Broken }, text: format!("连接断开：{}", e.error()), wire: None }
    };
    let response = match &conn.sender {
        Sender::H2(s) => {
            let mut s = s.clone();
            s.ready().await.map_err(|e| not_sent(format!("连接不可用：{e}")))?;
            s.try_send_request(request).await.map_err(judge)?
        }
        Sender::H1(m) => {
            // 应答读完之前一直占着这条连接
            let mut s = m.lock().await;
            s.ready().await.map_err(|e| not_sent(format!("连接不可用：{e}")))?;
            let r = s.try_send_request(request).await.map_err(judge)?;
            return collect(r).await;
        }
    };
    collect(response).await
}

async fn collect(response: hyper::Response<hyper::body::Incoming>) -> Result<(u16, hyper::HeaderMap, Instant, Bytes), NetError> {
    let head = Instant::now();
    let (parts, body) = response.into_parts();
    let bytes = Limited::new(body, MAX_BODY)
        .collect()
        .await
        .map_err(|e| NetError { fault: Fault::Broken, text: format!("应答没有收完：{e}"), wire: None })?
        .to_bytes();
    Ok((parts.status.as_u16(), parts.headers, head, bytes))
}

/// 保持 `want` 条可用连接：断了马上补，连不上时退避到 5 秒一次；太老的趁空闲换新。
async fn keep_warm(lane: std::sync::Weak<Lane>) {
    let mut pause = Duration::from_millis(100);
    loop {
        let Some(l) = lane.upgrade() else { return };
        if l.stopped.load(Ordering::Relaxed) {
            return;
        }
        l.conns.write().retain(|c| c.usable());
        let mut fine = true;
        while l.warm() < l.want && !l.stopped.load(Ordering::Relaxed) {
            if l.connect().await.is_err() {
                fine = false;
                break;
            }
        }
        // 先建好新的再放下旧的
        let old = {
            let conns = l.conns.read();
            let oldest = conns.iter().min_by_key(|c| c.born).filter(|c| c.born.elapsed() > Duration::from_secs(3600)).cloned();
            oldest.filter(|_| conns.len() <= l.want)
        };
        if let Some(old) = old.filter(|_| fine) {
            if l.connect().await.is_ok() {
                l.conns.write().retain(|c| !Arc::ptr_eq(c, &old));
            }
        }
        pause = if fine { Duration::from_millis(500) } else { (pause * 2).min(Duration::from_secs(5)) };
        let _ = tokio::time::timeout(pause, l.wake.notified()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints() {
        let (e, path) = Endpoint::parse("h2c://127.0.0.1:8080/v1").unwrap();
        assert_eq!((e.authority().as_str(), path.as_str()), ("127.0.0.1:8080", "/v1"));
        let (e, path) = Endpoint::parse("https://api.predict.fun").unwrap();
        assert_eq!((e.port, path.as_str(), e.authority().as_str()), (443, "", "api.predict.fun"));
        let (e, _) = Endpoint::parse("https://user:pw@node.example:8443/key").unwrap();
        assert_eq!(e.authority(), "node.example:8443");
        assert!(Endpoint::parse("ftp://x").is_err() && Endpoint::parse("https:///x").is_err());
    }

    #[test]
    fn a_proxy_that_cannot_be_read_is_an_error() {
        let find = |raw: &str, no: &str| proxy_for("api.predict.fun", raw, no);
        assert!(find("", "").unwrap().is_none() && find("  ", "").unwrap().is_none());
        for raw in ["http://127.0.0.1:3128", "127.0.0.1:3128/", " http://me:pw@127.0.0.1:3128/ "] {
            let p = find(raw, "localhost,.example.com").unwrap().unwrap();
            assert_eq!((p.host.as_str(), p.port, p.auth.is_some()), ("127.0.0.1", 3128, raw.contains('@')), "{raw}");
        }
        for no in ["predict.fun", ".predict.fun", "*.predict.fun", "a,api.predict.fun", "*"] {
            assert!(find("http://127.0.0.1:3128", no).unwrap().is_none(), "{no}");
        }
        for raw in ["https://127.0.0.1:3128", "socks5://127.0.0.1:1080", "http://127.0.0.1", "http://:80", "http://主机:端口"] {
            assert!(find(raw, "").is_err(), "{raw}：读不懂不能悄悄直连");
        }
    }

    #[tokio::test]
    async fn an_old_address_is_used_while_names_cannot_be_looked_up() {
        // 解析结果过期了、解析服务器又答不出来：旧地址照用，不等，也不丢
        let host = "没有这个域名.invalid";
        let old: Vec<SocketAddr> = vec!["127.0.0.1:9".parse().unwrap(), "127.0.0.2:9".parse().unwrap()];
        let long_ago = Instant::now().checked_sub(DNS_TTL * 3).unwrap();
        DNS.lock().insert(format!("{host}:9"), (long_ago, old.clone()));
        let t = Instant::now();
        assert_eq!(resolve(host, 9).await.unwrap(), old);
        assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
        assert!(look_up(host, 9).await.is_err());
        assert_eq!(resolve(host, 9).await.unwrap(), old, "解析失败不能把旧地址弄丢");
        // 几条连接从不同的地址试起；IPv6 留在最后
        let six: SocketAddr = "[::1]:9".parse().unwrap();
        let list = vec![old[0], old[1], six];
        assert_eq!(spread(list.clone(), 0), vec![old[0], old[1], six]);
        assert_eq!(spread(list, 1), vec![old[1], old[0], six]);
    }

    #[tokio::test]
    async fn unreachable_is_certainly_not_sent() {
        let (e, _) = Endpoint::parse("h2c://127.0.0.1:1").unwrap();
        let lane = Lane::start("测试", e, 0, &Handle::current());
        let r = lane.send("POST", "/x", &[], Bytes::from_static(b"{}"), Duration::from_secs(2)).await;
        assert_eq!(r.unwrap_err().fault, Fault::NotSent);
    }
}
