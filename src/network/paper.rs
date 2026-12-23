//! 模拟运行（DRY_RUN）的挂单簿：下单、撤单、读单都在本进程里完成，一个写请求也不发给 Predict。
//! 模拟单永远不会成交；场次、市场、限额这些读接口仍是真的。

use std::collections::HashMap;
use std::time::Instant;

use parking_lot::Mutex;
use serde_json::Value;

use super::api::{ApiError, ApiResult, ErrKind, OrderRow, Placed, Removed};
use super::conn::Trip;
use crate::util::jsonx::{scalar, str_of, wei};

#[derive(Default)]
pub struct Paper(Mutex<HashMap<String, OrderRow>>);

fn trip() -> Trip {
    let now = Instant::now();
    Trip { called: now, wire: now, head: now, done: now, cold: false }
}

impl Paper {
    pub fn place(&self, body: &[u8], v2: bool) -> ApiResult<(Placed, Trip)> {
        let bad = || ApiError::new(ErrKind::Refused, "模拟下单：正文读不懂");
        let v: Value = serde_json::from_slice(body).map_err(|_| bad())?;
        let order = v.get("order").or_else(|| v.pointer("/data/order")).ok_or_else(bad)?;
        let hash = str_of(order, "hash").to_lowercase();
        let row = OrderRow {
            id: format!("dry-{}", hash.get(2..18).ok_or_else(bad)?),
            hash: hash.clone(),
            status: "OPEN".into(),
            amount: wei(order, "takerAmount").ok_or_else(bad)?,
            bid: true,
            stake: wei(order, "makerAmount").ok_or_else(bad)?,
            token: ["positionId", "tokenId"].iter().find_map(|k| scalar(order.get(*k)?)).unwrap_or_default(),
            v2,
            ..Default::default()
        };
        let id = row.id.clone();
        self.0.lock().insert(hash.clone(), row);
        Ok((Placed { id, hash }, trip()))
    }

    /// 重启后把账本里还挂着的模拟单放回来。
    pub fn seed(&self, row: OrderRow) {
        self.0.lock().insert(row.hash.clone(), row);
    }

    pub fn remove(&self, body: &[u8], by_hash: bool) -> (Removed, Trip) {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let key = if by_hash { "hashes" } else { "ids" };
        let list = v.get(key).or_else(|| v.get("data").and_then(|d| d.get(key))).and_then(Value::as_array).cloned().unwrap_or_default();
        let mut out = Removed::default();
        let mut rows = self.0.lock();
        for want in list.iter().filter_map(scalar) {
            let found = rows.values_mut().find(|r| if by_hash { r.hash == want } else { r.id == want });
            match found.filter(|r| r.status == "OPEN") {
                Some(r) => {
                    r.status = "CANCELLED".into();
                    out.removed.push(want);
                }
                None => out.noop.push(want),
            }
        }
        (out, trip())
    }

    pub fn order(&self, hash: &str) -> Option<OrderRow> {
        self.0.lock().get(&hash.to_lowercase()).cloned()
    }

    pub fn open(&self, v2: bool) -> Vec<OrderRow> {
        let mut rows = self.0.lock();
        // 撤掉的留一阵供核对，太多时清掉
        if rows.len() > 50_000 {
            rows.retain(|_, r| r.status == "OPEN");
        }
        rows.values().filter(|r| r.status == "OPEN" && r.v2 == v2).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paper_order_lives_and_goes() {
        let p = Paper::default();
        let hash = format!("0x{}", "ab".repeat(32));
        let body = format!(r#"{{"data":{{"order":{{"hash":"{hash}","tokenId":"7","makerAmount":"49","takerAmount":"100"}}}}}}"#);
        let (placed, _) = p.place(body.as_bytes(), false).unwrap();
        assert_eq!((p.open(false).len(), p.open(true).len()), (1, 0));
        let ask = format!(r#"{{"data":{{"ids":["{}","没有这张"]}}}}"#, placed.id);
        let (r, _) = p.remove(ask.as_bytes(), false);
        assert_eq!((r.removed.len(), r.noop.len(), p.open(false).len()), (1, 1, 0));
        assert_eq!(p.order(&hash).unwrap().status, "CANCELLED");
        assert!(p.place(b"{}", false).is_err());
    }
}
