//! 通用 HTTP：链节点、Telegram、股票行情。按主机各留一条长连接，和交易通道互不影响。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::runtime::Handle;

use super::conn::{Answer, Endpoint, Fault, Lane, NetError};

pub struct Http {
    lanes: Mutex<HashMap<String, Arc<Lane>>>,
    handle: Handle,
}

impl Http {
    pub fn new(handle: &Handle) -> Arc<Http> {
        Arc::new(Http { lanes: Mutex::new(HashMap::new()), handle: handle.clone() })
    }

    /// 发一个请求；不跟随跳转。
    pub async fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&'static str, String)],
        body: Bytes,
        wait: Duration,
    ) -> Result<Answer, NetError> {
        let (endpoint, path) = Endpoint::parse(url).map_err(|text| NetError { fault: Fault::NotSent, text, wire: None })?;
        let path = match path.as_str() {
            "" => "/".to_string(),
            p if p.starts_with('?') => format!("/{p}"),
            p => p.to_string(),
        };
        let mark = format!("{endpoint:?}");
        let lane = self.lanes.lock().entry(mark).or_insert_with(|| Lane::start("其他", endpoint, 0, &self.handle)).clone();
        lane.send(method, &path, headers, body, wait).await
    }

    pub async fn get(&self, url: &str, headers: &[(&'static str, String)], wait: Duration) -> Result<Answer, NetError> {
        self.request("GET", url, headers, Bytes::new(), wait).await
    }

    pub async fn post_json(&self, url: &str, body: String, wait: Duration) -> Result<Answer, NetError> {
        self.request("POST", url, &[("accept", "application/json".into())], body.into(), wait).await
    }
}
