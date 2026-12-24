//! 模拟用的接口读取器：只会发 GET。
//!
//! 这里没有下单、撤单、登录的代码，也拿不到私钥；模拟模块对外只有这一个出口（加上两路只收行情的推送），
//! 所以不管上面怎么算，都发不出真实订单。

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde_json::Value;
use tokio::runtime::Handle;

use super::links::{Feed, Links};
use super::tape::{parse_matches, Book, Trade};
use crate::market::listing::{parse_category, parse_rounds, Listing, Protocol};
use crate::network::api::{segment, AGENT};
use crate::network::conn::{Endpoint, Fault, Lane};
use crate::network::pacer::{Budget, Class, Group};
use crate::util::clock::Clock;
use crate::util::jsonx::scalar;
use crate::util::text::clean;

/// 一次最多查多少个市场的盘口（官方文档的上限）。
pub const BOOKS_MAX: usize = 100;
/// 成交一页多少条、最多翻多少页。
const PAGE: usize = 150;
const PAGES: usize = 60;

pub struct Reader {
    lane: Arc<Lane>,
    key: String,
    budget: Arc<Budget>,
    clock: Clock,
    links: Arc<Links>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Miss {
    /// 404。
    Missing,
    Failed(String),
}

impl From<Miss> for String {
    fn from(m: Miss) -> String {
        match m {
            Miss::Missing => "Predict 说没有".into(),
            Miss::Failed(e) => e,
        }
    }
}

impl Reader {
    /// `budget`：和预挂共用一把 Key 时传预挂的额度，两边一起守限额、模拟让着下单撤单。
    pub fn new(base: &str, key: &str, budget: Arc<Budget>, clock: Clock, links: Arc<Links>, handle: &Handle) -> Result<Reader, String> {
        let (endpoint, _) = Endpoint::parse(base)?;
        Ok(Reader { lane: Lane::start("模拟", endpoint, 1, handle), key: key.into(), budget, clock, links })
    }

    pub fn stop(&self) {
        self.lane.stop();
    }

    async fn get(&self, path: &str, class: Class, wait: Duration) -> Result<Bytes, Miss> {
        let group = Group::of("GET", path);
        let failed = |t: String| Miss::Failed(clean(&t));
        let turn = self.budget.take(group, class).await.map_err(|c| failed(c.to_string()))?;
        let mut headers: Vec<(&'static str, String)> =
            vec![("accept", "application/json".into()), ("user-agent", AGENT.into()), ("accept-encoding", "gzip".into())];
        if !self.key.is_empty() {
            headers.push(("x-api-key", self.key.clone()));
        }
        let sent = self.clock.now_us();
        let answer = self.lane.send("GET", path, &headers, Bytes::new(), self.clock.real(wait)).await.map_err(|e| {
            if e.fault == Fault::NotSent {
                self.budget.refund(group, &turn);
            }
            failed(e.text)
        })?;
        self.budget.note_answer_to(group, answer.status, &answer.headers, sent);
        self.links.delay(Feed::Answer, (answer.trip.done - answer.trip.wire).as_micros() as i64);
        let mut body = answer.body;
        if answer.headers.get("content-encoding").is_some_and(|v| v == "gzip") {
            use std::io::Read;
            let mut out = Vec::with_capacity(body.len() * 8);
            flate2::read::GzDecoder::new(&body[..])
                .take(64 << 20)
                .read_to_end(&mut out)
                .map_err(|e| failed(format!("应答解压失败：{e}")))?;
            body = out.into();
        }
        match answer.status {
            200..=299 => Ok(body),
            404 => Err(Miss::Missing),
            s => Err(Miss::Failed(format!("HTTP {s}"))),
        }
    }

    async fn data(&self, path: &str, class: Class, wait: Duration) -> Result<Value, Miss> {
        let body = self.get(path, class, wait).await?;
        let mut v: Value = serde_json::from_slice(&body).map_err(|_| Miss::Failed("Predict 的应答不是 JSON".into()))?;
        if v.get("success").and_then(Value::as_bool) == Some(false) || v.get("data").is_none_or(Value::is_null) {
            return Err(Miss::Failed("Predict 的应答里没有数据".into()));
        }
        Ok(v["data"].take())
    }

    /// 一个系列里还没结束的场次，一页最多 100 场。
    pub async fn rounds(&self, series: &str, after: &str) -> Result<(Vec<Listing>, Option<String>), Miss> {
        let more = if after.is_empty() { String::new() } else { format!("&after={}", segment(after)) };
        let body = self.get(&format!("/v1/series/{series}/rounds?first=100{more}"), Class::Low, Duration::from_secs(12)).await?;
        parse_rounds(&body).map_err(Miss::Failed)
    }

    /// 按链接查一场；还没发布时返回 None。
    pub async fn category(&self, slug: &str) -> Result<Option<Listing>, Miss> {
        match self.get(&format!("/v1/categories/{}", segment(slug)), Class::Low, Duration::from_secs(8)).await {
            Ok(body) => parse_category(&body, slug).map_err(Miss::Failed),
            Err(Miss::Missing) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn market(&self, id: &str) -> Result<Value, Miss> {
        self.data(&format!("/v1/markets/{}", segment(id)), Class::Low, Duration::from_secs(12)).await
    }
    pub async fn listing(&self, id: &str, slug: &str, protocol: Protocol) -> Result<Listing, Miss> {
        Ok(Listing::from_market(&self.market(id).await?, slug, protocol))
    }

    /// 一个市场的盘口。模拟挂单时用它代替下单请求：走一个真实的来回，拿到“单子到达时”的盘口。
    /// 还没人挂过单的市场，这个接口回 404（测试网 2026-12-24 就是这样）：当作空盘口。
    pub async fn book(&self, id: &str, yes_up: bool) -> Result<Book, Miss> {
        let v = match self.data(&format!("/v1/markets/{}/orderbook", segment(id)), Class::Normal, Duration::from_secs(4)).await {
            Err(Miss::Missing) => return Ok(Book::empty(self.clock.now_ms())),
            other => other?,
        };
        Book::parse(&v, yes_up, self.clock.now_ms()).ok_or_else(|| Miss::Failed("盘口读不懂".into()))
    }

    /// 几个市场的盘口原文，按编号对应；接口里没有的（还没有任何挂单）不在结果里。
    pub async fn books(&self, ids: &[String]) -> Result<Vec<(String, Value)>, Miss> {
        let v = self.data(&format!("/v1/markets/orderbooks?ids={}", ids.join(",")), Class::Low, Duration::from_secs(12)).await?;
        let Value::Array(rows) = v else { return Err(Miss::Failed("盘口列表读不懂".into())) };
        Ok(rows.into_iter().filter_map(|r| Some((r.get("marketId").and_then(scalar)?, r))).collect())
    }

    /// 一个市场在 (after, before) 之间上链的全部成交。没翻到底就算失败，不拿半份当全部。
    pub async fn matches(
        &self,
        id: &str,
        v2: bool,
        tokens: &[String; 2],
        after: i64,
        before: Option<i64>,
        class: Class,
    ) -> Result<Vec<Trade>, Miss> {
        let head = format!(
            "/v{}/orders/matches?marketId={id}&first={PAGE}&executedAfter={after}{}",
            if v2 { 2 } else { 1 },
            before.map_or(String::new(), |b| format!("&executedBefore={b}"))
        );
        let (mut out, mut next) = (vec![], String::new());
        for _ in 0..PAGES {
            let path = if next.is_empty() { head.clone() } else { format!("{head}&after={}", segment(&next)) };
            let body = self.get(&path, class, Duration::from_secs(8)).await?;
            let (list, cursor) = parse_matches(&body, tokens, self.clock.now_ms()).map_err(Miss::Failed)?;
            let last = list.is_empty();
            out.extend(list);
            match cursor {
                Some(c) if !last && c != next => next = c,
                _ => return Ok(out),
            }
        }
        Err(Miss::Failed(format!("成交记录翻了 {PAGES} 页还没到底")))
    }
}
