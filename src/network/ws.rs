//! 收行情用的 WebSocket 客户端（RFC 6455），带 permessage-deflate（RFC 7692）。
//!
//! Predict 从 2026-12-14 起拒绝没有协商压缩的连接。这里只做收行情要用的部分：发小段文本（不压缩）、
//! 收文本（可压缩、可分片）、自动回 PING。连接走自己的 TCP 和 TLS，和交易通道互不影响。

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use flate2::{Decompress, FlushDecompress, Status};
use http_body_util::{BodyExt, Empty};
use hyper::header::HeaderMap;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::api::AGENT;
use super::conn::{plain, Endpoint};
use crate::util::text::{brief, clean};

/// 一条消息（解压后）最多这么大。
const MESSAGE_MAX: usize = 16 << 20;
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

static DIALS: AtomicUsize = AtomicUsize::new(0);

pub struct Socket {
    io: TokioIo<Upgraded>,
    read: BytesMut,
    write: BytesMut,
    /// 正在拼的一条消息：（压缩过, 内容）。
    part: Option<(bool, BytesMut)>,
    inflate: Option<Inflate>,
}

struct Inflate {
    z: Decompress,
    /// 对方每条消息从头压缩：解完一条就清空。
    fresh: bool,
}

impl Inflate {
    fn run(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(input.len() * 6 + 256);
        for part in [input, &[0, 0, 0xff, 0xff]] {
            let start = self.z.total_in();
            loop {
                let used = (self.z.total_in() - start) as usize;
                if out.len() == out.capacity() {
                    out.reserve(out.capacity().max(4096));
                }
                if out.capacity() > MESSAGE_MAX * 2 {
                    return Err("消息太大".into());
                }
                let status =
                    self.z.decompress_vec(&part[used..], &mut out, FlushDecompress::Sync).map_err(|e| format!("消息解压失败：{e}"))?;
                let all = (self.z.total_in() - start) as usize == part.len();
                // 输入用完、输出还有空位，才算解完
                if all && out.len() < out.capacity() || status == Status::StreamEnd {
                    break;
                }
            }
        }
        if self.fresh {
            self.z.reset(false);
        }
        Ok(out)
    }
}

/// 应答头里协商出来的压缩：None = 没有压缩；Some(真) = 对方每条消息从头压缩。
fn deflate_terms(headers: &HeaderMap) -> Result<Option<bool>, String> {
    let Some(said) = headers.get("sec-websocket-extensions").and_then(|v| v.to_str().ok()) else { return Ok(None) };
    let mut parts = said.split(';').map(str::trim);
    if parts.next() != Some("permessage-deflate") {
        return Err(format!("对方用了没有要过的扩展：{}", brief(said, 60)));
    }
    Ok(Some(parts.any(|p| p == "server_no_context_takeover")))
}

impl Socket {
    /// `url` 以 `wss://` 或 `ws://` 开头。`headers` 可能带着 Key，出错的说明里不会写它。
    pub async fn connect(url: &str, headers: &[(&'static str, String)], wait: Duration) -> Result<Socket, String> {
        tokio::time::timeout(wait, Socket::open(url, headers)).await.unwrap_or_else(|_| Err("连接超时".into()))
    }

    async fn open(url: &str, headers: &[(&'static str, String)]) -> Result<Socket, String> {
        let http = match (url.strip_prefix("wss://"), url.strip_prefix("ws://")) {
            (Some(rest), _) => format!("https://{rest}"),
            (_, Some(rest)) => format!("http://{rest}"),
            _ => return Err("推送地址必须以 wss:// 开头".into()),
        };
        let (ep, path) = Endpoint::parse(&http)?;
        let io = plain(&ep, DIALS.fetch_add(1, Ordering::Relaxed)).await.map_err(|e| format!("连不上 {}：{e}", ep.host))?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake::<_, Empty<Bytes>>(TokioIo::new(io)).await.map_err(|e| e.to_string())?;
        tokio::spawn(conn.with_upgrades());
        let mut key = [0u8; 16];
        getrandom::fill(&mut key).map_err(|e| e.to_string())?;
        let key = base64::engine::general_purpose::STANDARD.encode(key);
        let mut ask = hyper::Request::get(if path.is_empty() { "/" } else { &path })
            .header("host", ep.authority())
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-key", &key)
            .header("sec-websocket-version", "13")
            .header("sec-websocket-extensions", "permessage-deflate")
            .header("user-agent", AGENT);
        for (k, v) in headers {
            ask = ask.header(*k, v.as_str());
        }
        let ask = ask.body(Empty::new()).map_err(|_| "推送的请求头有误".to_string())?;
        let mut answer = sender.send_request(ask).await.map_err(|e| format!("{} 没有应答：{e}", ep.host))?;
        if answer.status() != 101 {
            let status = answer.status().as_u16();
            let said = answer.body_mut().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
            let said = brief(clean(&String::from_utf8_lossy(&said)).trim(), 120);
            return Err(format!("{} 拒绝了推送连接（HTTP {status}）{said}", ep.host));
        }
        let want = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(format!("{key}{GUID}")));
        if answer.headers().get("sec-websocket-accept").and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
            return Err(format!("{} 的握手应答不对", ep.host));
        }
        let inflate = deflate_terms(answer.headers())?.map(|fresh| Inflate { z: Decompress::new(false), fresh });
        let io = hyper::upgrade::on(&mut answer).await.map_err(|e| e.to_string())?;
        Ok(Socket { io: TokioIo::new(io), read: BytesMut::with_capacity(64 << 10), write: BytesMut::new(), part: None, inflate })
    }

    /// 对方同意压缩了没有。
    pub fn compressed(&self) -> bool {
        self.inflate.is_some()
    }

    /// 排进发送缓冲；真正写出在 [`Socket::next`] 里做。
    pub fn say(&mut self, text: &str) {
        self.frame(1, text.as_bytes());
    }

    fn frame(&mut self, opcode: u8, body: &[u8]) {
        // 客户端发的每一帧都要掩码
        let mut mask = [0u8; 4];
        let _ = getrandom::fill(&mut mask);
        self.write.put_u8(0x80 | opcode);
        match body.len() {
            n @ 0..=125 => self.write.put_u8(0x80 | n as u8),
            n @ 126..=65_535 => {
                self.write.put_u8(0x80 | 126);
                self.write.put_u16(n as u16);
            }
            n => {
                self.write.put_u8(0x80 | 127);
                self.write.put_u64(n as u64);
            }
        }
        self.write.put_slice(&mask);
        self.write.extend(body.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    }

    /// 下一条文本消息。中途被取消（比如同时等定时器）不会丢数据，接着调用就行。
    pub async fn next(&mut self) -> Result<Bytes, String> {
        loop {
            if let Some(text) = self.take()? {
                return Ok(text);
            }
            while !self.write.is_empty() {
                let n = self.io.write(&self.write).await.map_err(|e| broken(&e))?;
                if n == 0 {
                    return Err("连接断开".into());
                }
                self.write.advance(n);
            }
            if self.io.read_buf(&mut self.read).await.map_err(|e| broken(&e))? == 0 {
                return Err("对方断开了连接".into());
            }
        }
    }

    /// 从已经收到的字节里取一条完整消息；PING 顺手回掉。
    fn take(&mut self) -> Result<Option<Bytes>, String> {
        loop {
            let b = &self.read[..];
            if b.len() < 2 {
                return Ok(None);
            }
            let (fin, packed, opcode) = (b[0] & 0x80 != 0, b[0] & 0x40 != 0, b[0] & 0x0f);
            if b[0] & 0x30 != 0 || b[1] & 0x80 != 0 || packed && self.inflate.is_none() {
                return Err("对方发来的帧不合规范".into());
            }
            let (head, len) = match b[1] & 0x7f {
                126 if b.len() < 4 => return Ok(None),
                127 if b.len() < 10 => return Ok(None),
                126 => (4, u16::from_be_bytes([b[2], b[3]]) as u64),
                127 => (10, u64::from_be_bytes(b[2..10].try_into().expect("八个字节"))),
                n => (2, n as u64),
            };
            if len > MESSAGE_MAX as u64 || opcode >= 8 && (len > 125 || !fin || packed) {
                return Err("对方发来的帧不合规范".into());
            }
            if b.len() < head + len as usize {
                return Ok(None);
            }
            self.read.advance(head);
            let body = self.read.split_to(len as usize);
            match opcode {
                1 | 2 if self.part.is_none() => self.part = Some((packed, body)),
                0 if !packed => match &mut self.part {
                    Some((_, whole)) if whole.len() + body.len() <= MESSAGE_MAX => whole.extend_from_slice(&body),
                    _ => return Err("对方发来的分片不合规范".into()),
                },
                8 => {
                    let code = if body.len() >= 2 { u16::from_be_bytes([body[0], body[1]]) } else { 1005 };
                    let why = brief(clean(&String::from_utf8_lossy(body.get(2..).unwrap_or(&[]))).trim(), 80);
                    return Err(format!("对方关闭了连接（{code}）{why}"));
                }
                9 => {
                    self.frame(10, &body);
                    continue;
                }
                10 => continue,
                _ => return Err("对方发来的帧不合规范".into()),
            }
            if fin {
                let (packed, body) = self.part.take().expect("刚放进去的");
                return match (&mut self.inflate, packed) {
                    (Some(z), true) => z.run(&body).map(|v| Some(v.into())),
                    _ => Ok(Some(body.freeze())),
                };
            }
        }
    }
}

fn broken(e: &io::Error) -> String {
    format!("连接断开：{e}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn inflate(fresh: bool) -> Inflate {
        Inflate { z: Decompress::new(false), fresh }
    }

    /// 服务器那边的压缩：去掉结尾的 00 00 ff ff。
    fn pack(z: &mut Compress, text: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len() + 1024);
        z.compress_vec(text, &mut out, FlushCompress::Sync).unwrap();
        assert!(out.ends_with(&[0, 0, 0xff, 0xff]));
        out.truncate(out.len() - 4);
        out
    }

    #[test]
    fn messages_share_one_window() {
        let (mut z, mut i) = (Compress::new(Compression::default(), false), inflate(false));
        let book = |n: u32| format!("{{\"asks\":[[0.5{n},1500]],\"bids\":[[0.48,{}]]}}", n * 977).repeat(40);
        let mut sizes = vec![];
        for n in 0..50 {
            let text = book(n);
            let small = pack(&mut z, text.as_bytes());
            sizes.push(small.len());
            assert_eq!(i.run(&small).unwrap(), text.as_bytes());
        }
        assert!(sizes[10] <= sizes[0], "后面的靠前面的窗口压得更小：{sizes:?}");
        // 每条从头压缩的
        let mut i = inflate(true);
        for n in 0..5 {
            let mut z = Compress::new(Compression::default(), false);
            assert_eq!(i.run(&pack(&mut z, book(n).as_bytes())).unwrap(), book(n).as_bytes());
        }
        // 大消息、空消息、坏数据
        let (mut z, mut i) = (Compress::new(Compression::fast(), false), inflate(false));
        let big: Vec<u8> = (0..3_000_000u32).map(|x| (x.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        assert_eq!(i.run(&pack(&mut z, &big)).unwrap(), big);
        assert_eq!(i.run(&pack(&mut z, b"")).unwrap(), b"");
        assert!(inflate(false).run(&[0xff, 0xff, 0xff]).is_err());
        // 一点点数据解出一大片：到上限就停
        let bomb = pack(&mut Compress::new(Compression::best(), false), &vec![0u8; MESSAGE_MAX * 3]);
        assert!(bomb.len() < 100_000 && inflate(false).run(&bomb).unwrap_err().contains("太大"));
    }

    #[test]
    fn terms() {
        let read = |t: &str| {
            let mut h = HeaderMap::new();
            h.insert("sec-websocket-extensions", t.parse().unwrap());
            deflate_terms(&h)
        };
        assert_eq!(deflate_terms(&HeaderMap::new()), Ok(None));
        assert_eq!(read("permessage-deflate"), Ok(Some(false)));
        assert_eq!(read("permessage-deflate; server_no_context_takeover; server_max_window_bits=12"), Ok(Some(true)));
        assert!(read("x-other").is_err());
    }
}
