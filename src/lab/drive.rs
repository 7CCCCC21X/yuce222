//! 每一场的时间线：发现 → A 组挂上 → 三个检查时点 → 只记录 → 撤单 → 读定成交 → 等官方结果。
//!
//! 挂单、撤单都用一次真实的读请求代替：同样的来回时间，同样会超时、断线。回应到了才算挂上、撤掉。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use tokio::sync::mpsc::UnboundedSender;

use super::links::Feed;
use super::reader::{Miss, BOOKS_MAX};
use super::tape::Book;
use super::world::{Group, Round, Want, AGAIN_MS, AHEAD_S, CHECKS, ENTRY_S, EXPIRE_S, FAR_PULL_S, LATE_MS, LOOK_S, NEAR_S, PULL_S};
use super::{Session, FINISH_MS};
use crate::market::listing::{resolution, settled, Listing, Protocol};
use crate::network::pacer::Class;
use crate::order::pair::Outcome;
use crate::util::jsonx::str_of;
use crate::util::time::{DAY_MS, HOUR_MS, MINUTE_MS};

/// 每 5 秒看一次未来 24 小时有没有新场次。
const SCAN_MS: i64 = 5_000;
/// 盯着的时候最多隔这么久读一次成交；盘口显示有成交时，离上次读满 2 秒就读。
const READ_MS: i64 = 5_000;
const READ_LEAST_MS: i64 = 2_000;
/// B 组首单挂着、还能补反向的那两分钟：每 2 秒读一次，有动静时每秒读，早知道早补。
const HOT_MS: i64 = 2_000;
const HOT_LEAST_MS: i64 = 1_000;
/// 检查时点之前这么久先读一次成交，参考价用得上最新的。
const AHEAD_OF_CHECK_MS: i64 = 1_500;
/// 往回多读一段：上链慢、收录晚的也能补上。
const OVERLAP_MS: i64 = 20_000;
/// 开场前撮合的成交，最晚这个时候也该上链了。
const LATE_CHAIN_MS: i64 = 60_000;
/// 远处的场次多久看一次盘口；推送断了时，近处的多久看一次。
const FAR_MS: i64 = 60_000;
const FALLBACK_MS: i64 = 5_000;

// --- 发现场次、A 组挂单 ---------------------------------------------------------------------------------------------------

impl Session {
    /// 记下一场；能不能用在这里判断。
    fn meet(&self, l: &Listing) -> Result<bool, String> {
        let now = self.now();
        if l.start <= now || self.st.lock().rounds.contains_key(&l.start) {
            return Ok(false);
        }
        if l.card != Some(self.set.rules.card) || l.hidden || !l.status.eq_ignore_ascii_case("REGISTERED") {
            return Err(format!("状态 {}", if l.status.is_empty() { "?" } else { &l.status }));
        }
        if !matches!(l.maker_fee.as_str(), "0" | "0.0") {
            return Err(format!("挂单要收费（{} bps），和方案的前提不同", l.maker_fee));
        }
        let [up, down] = l.sides()?;
        let mut r = Round::new(self.run, l.start, l.slug.clone(), l.market_id.to_string());
        r.v2 = l.protocol == Protocol::Predict;
        r.tokens = [up.token.to_string(), down.token.to_string()];
        r.sets = [up.index_set, down.index_set];
        r.yes_up = up.index_set == 1;
        (r.fee_bps, r.fee_exp) = (l.fee_bps.unwrap_or(0), l.fee_exp);
        (r.published, r.found) = (l.published_ms, now);
        self.st.lock().rounds.insert(l.start, r);
        Ok(true)
    }

    async fn all_listed(&self, new: &UnboundedSender<i64>) -> Result<(), Miss> {
        let (series, mut after) = (self.set.rules.card.get().series(), String::new());
        for _ in 0..10 {
            let (list, next) = self.reader.rounds(&series, &after).await?;
            let last = list.last().map_or(i64::MAX, |l| l.start);
            for l in &list {
                match self.meet(l) {
                    Ok(true) => drop(new.send(l.start)),
                    Ok(false) => {}
                    Err(e) => tracing::info!("三组模拟：{} 不用（{e}）", l.slug),
                }
            }
            match next {
                Some(n) if last < self.now() + AHEAD_S * 1000 => after = n,
                _ => break,
            }
        }
        Ok(())
    }

    /// A 组：已发布、距开场 180 秒到 24 小时的，两边各挂一张。一次请求看最多 100 场的盘口。
    async fn place_far(&self, tried: &mut HashMap<i64, i64>) {
        let now = self.now();
        let wants: Vec<(i64, String, Vec<Want>)> = {
            let st = self.st.lock();
            let due = |start: &i64| tried.get(start).is_none_or(|t| now - t >= MINUTE_MS);
            let list = st.rounds.values().filter(|r| due(&r.start)).map(|r| (r.start, r.market.clone(), st.far_wants(r.start, now)));
            list.filter(|x| !x.2.is_empty()).collect()
        };
        if wants.is_empty() {
            return;
        }
        if let Some(why) = self.trouble() {
            for (start, ..) in &wants {
                self.st
                    .lock()
                    .rounds
                    .get_mut(start)
                    .into_iter()
                    .flat_map(|r| &mut r.stakes)
                    .filter(|s| s.group == Group::A && s.orders.is_empty())
                    .for_each(|s| s.note = why.clone());
            }
            return;
        }
        for part in wants.chunks(BOOKS_MAX) {
            let ids: Vec<String> = part.iter().map(|x| x.1.clone()).collect();
            let sent = self.now();
            let books = match self.reader.books(&ids).await {
                Ok(b) => b,
                Err(e) => return tracing::info!("三组模拟：A 组挂单时盘口没读到（{}），5 秒后再试", String::from(e)),
            };
            let now = self.now();
            let mut st = self.st.lock();
            for (start, id, list) in part {
                tried.insert(*start, now);
                // 接口里没有这个市场的盘口 = 还没有任何挂单
                let yes_up = st.rounds.get(start).is_none_or(|r| r.yes_up);
                let raw = books.iter().find(|b| b.0 == *id).map(|b| Book::parse(&b.1, yes_up, now));
                let Some(book) = raw.unwrap_or(Some(Book::empty(now))) else { continue };
                for w in list {
                    let _ = st.place(*start, w, sent, now, &book);
                }
                let prices = st.rules.prices();
                if let Some(r) = st.rounds.get_mut(start) {
                    r.show(book, &prices);
                    // 马上存：排在哪里是这一刻定的，丢了就只能重新排
                    r.dirty = !self.db.keep(r);
                }
            }
            tried.retain(|start, _| st.rounds.contains_key(start));
        }
    }
}

/// 发现场次：启动时整页读一遍，之后每 5 秒查还没见到的那几场。
pub async fn scan(s: Arc<Session>, new: UnboundedSender<i64>) {
    let card = s.set.rules.card.get();
    if let Err(e) = s.all_listed(&new).await {
        tracing::info!("三组模拟：场次列表没读到（{}），改为一场一场查", String::from(e));
    }
    // 每一场：第一次查的时刻、最近一次查的时刻；A 组最近一次试挂的时刻
    let (mut asked, mut tried) = (HashMap::<i64, (i64, i64)>::new(), HashMap::new());
    loop {
        s.place_far(&mut tried).await;
        let now = s.now();
        let mut due = vec![];
        {
            let st = s.st.lock();
            let (mut start, mut front) = (card.first_start(now + ENTRY_S * 1000), true);
            while start <= now + AHEAD_S * 1000 && due.len() < 3 {
                if !st.rounds.contains_key(&start) {
                    let (first, last) = asked.get(&start).copied().unwrap_or((now, 0));
                    // 场次按顺序发布：只勤查最早那一场还没发布的；查了十分钟还没有的多半漏发了，改查下一场。其余十分钟看一次
                    let young = now - first < 10 * MINUTE_MS;
                    let gap = if front && young { 0 } else { 10 * MINUTE_MS };
                    front &= !young;
                    if now - last >= gap {
                        due.push(start);
                    }
                }
                start = card.next_start(start);
            }
        }
        for start in due {
            let entry = asked.entry(start).or_insert((now, 0));
            entry.1 = s.now();
            let slug = card.slug_of(start);
            let got = match s.reader.category(&slug).await {
                // 场次记录里的字段不全：再读一次市场详情
                Ok(Some(l)) if !l.complete => s.reader.listing(&l.market_id, &slug, l.protocol).await.map(Some),
                other => other,
            };
            match got {
                Ok(Some(l)) => match s.meet(&l) {
                    Ok(true) => drop(new.send(start)),
                    Ok(false) => {}
                    Err(e) => tracing::debug!("三组模拟：{slug} 先不用（{e}）"),
                },
                Ok(None) => {}
                Err(_) => break, // 接口有问题：下一轮再说
            }
        }
        asked.retain(|start, _| *start > now);
        s.clock.sleep_ms(SCAN_MS).await;
    }
}

/// 不靠推送的盘口：远处的场次每分钟看一次；推送断了时，近处的每 5 秒看一次。
pub async fn snapshots(s: Arc<Session>) {
    let mut far_at = 0;
    loop {
        s.clock.sleep_ms(FALLBACK_MS).await;
        assert!(!s.crash.load(std::sync::atomic::Ordering::Relaxed), "测试：模拟的一路崩了");
        let now = s.now();
        let near_due = s.links.outage(Feed::Book, now).is_some_and(|(ms, _)| ms > FALLBACK_MS || s.set.predict_ws.is_empty());
        let far_due = now - far_at >= FAR_MS;
        let ids: Vec<(i64, String)> = {
            let st = s.st.lock();
            let list = st.rounds.values().filter(|r| r.start > now && !r.done).filter(|r| {
                let near = r.start - now <= NEAR_S * 1000;
                near && near_due || !near && far_due && r.has_orders()
            });
            list.map(|r| (r.start, r.market.clone())).collect()
        };
        if far_due {
            far_at = now;
        }
        for part in ids.chunks(BOOKS_MAX) {
            let list: Vec<String> = part.iter().map(|x| x.1.clone()).collect();
            let Ok(books) = s.reader.books(&list).await else { break };
            let now = s.now();
            let mut st = s.st.lock();
            let prices = st.rules.prices();
            for (start, id) in part {
                let Some(r) = st.rounds.get_mut(start) else { continue };
                if let Some(b) = books.iter().find(|b| b.0 == *id).and_then(|b| Book::parse(&b.1, r.yes_up, now)) {
                    r.show(b, &prices);
                }
            }
        }
    }
}

// --- 一场 -----------------------------------------------------------------------------------------------------------------

pub async fn round(s: Arc<Session>, start: i64) {
    tokio::join!(s.watch(start), s.act(start));
    s.bells.lock().remove(&start);
}

impl Session {
    /// 刚做过决定：马上存，崩溃了也不会忘。
    fn keep(&self, start: i64) {
        if let Some(r) = self.st.lock().rounds.get_mut(&start).filter(|r| r.dirty && !r.done) {
            r.dirty = !self.db.keep(r);
        }
    }

    fn alive(&self, start: i64) -> bool {
        self.st.lock().rounds.get(&start).is_some_and(|r| !r.done)
    }

    /// 三个检查时点要用的成交，最早从什么时候的开始。
    fn near_from(&self, start: i64) -> i64 {
        start - (NEAR_S + self.set.rules.quote_s + 10) * 1000
    }
    /// 这一场要用到的成交，最早从什么时候的开始：再早的既影响不了模拟单，也用不上。
    fn first_needed(&self, r: &Round) -> i64 {
        let first = r.stakes.iter().flat_map(|s| &s.orders).map(|o| o.live).min().unwrap_or(i64::MAX);
        first.min(self.near_from(r.start)) - OVERLAP_MS
    }

    /// 读这一场新的公开成交，重算每张模拟单成交了多少。
    async fn read(&self, start: i64, class: Class) -> Result<(), Miss> {
        let (id, v2, tokens, after, first) = {
            let st = self.st.lock();
            let Some(r) = st.rounds.get(&start) else { return Err(Miss::Missing) };
            let newest = r.tape.newest();
            // 头一次从最早那张模拟单挂上时读起：A 组提前一天就挂着了，之前的成交也要算上
            let after = if r.read_at == 0 { self.first_needed(r) } else { (newest - OVERLAP_MS).max(self.near_from(start)) };
            (r.market.clone(), r.v2, r.tokens.clone(), after, r.read_at == 0)
        };
        let asked = self.now();
        let list = self.reader.matches(&id, v2, &tokens, after, None, class).await?;
        let mut st = self.st.lock();
        let Some(r) = st.rounds.get_mut(&start) else { return Err(Miss::Missing) };
        if !first {
            // 头一次读到的是以前的，不算延迟
            let known: HashSet<&str> = r.tape.trades.iter().map(|t| t.id.as_str()).collect();
            for t in list.iter().filter(|t| !known.contains(t.id.as_str())) {
                self.links.delay(Feed::Trade, (t.seen - t.at) * 1000);
                if t.at == t.done {
                    self.links.rough(Feed::Trade);
                }
            }
        }
        r.dirty |= r.tape.add(list) > 0;
        r.read_at = asked;
        r.replay();
        drop(st);
        self.links.up(Feed::Trade, self.now(), &self.db);
        Ok(())
    }

    async fn read_or_note(&self, start: i64, class: Class) -> bool {
        match self.read(start, class).await {
            Ok(()) => true,
            Err(e) => {
                self.links.down(Feed::Trade, self.now(), &String::from(e));
                false
            }
        }
    }

    /// 从开场前 430 秒盯到开场：读成交，B 组成交了就补反向。
    async fn watch(&self, start: i64) {
        self.clock.sleep_until_ms(start - NEAR_S * 1000).await;
        self.wanted.notify_one();
        let bell = self.bell(start);
        while self.now() < start && self.alive(start) {
            let began = self.now();
            // 平时的轮询排在最后，给预挂留余量；检查时点前的那一次要赶上
            let soon = CHECKS.iter().any(|p| (0..=AHEAD_OF_CHECK_MS).contains(&(start - p * 1000 - began)));
            if self.read_or_note(start, if soon { Class::Normal } else { Class::Low }).await {
                self.pair(start).await;
            }
            let now = self.now();
            let ahead = |p: &i64| start - p * 1000 - AHEAD_OF_CHECK_MS;
            let check = CHECKS.iter().chain(&[LOOK_S, PULL_S]).map(ahead).filter(|t| *t > now).min().unwrap_or(i64::MAX);
            let hot = now < start - ENTRY_S * 1000 && self.st.lock().rounds.get(&start).is_some_and(|r| r.awaits_pair());
            let (most, least) = if hot { (HOT_MS, HOT_LEAST_MS) } else { (READ_MS, READ_LEAST_MS) };
            let due = (began + most).min(check).min(start);
            tokio::select! {
                _ = self.clock.sleep_until_ms(due) => {}
                _ = async {
                    bell.notified().await;
                    self.clock.sleep_until_ms(began + least).await;
                } => {}
            }
        }
    }

    /// 挂几张：先去盘口走一个来回，回应到了才算挂上。
    async fn send(&self, start: i64, wants: &[Want]) {
        if wants.is_empty() {
            return;
        }
        let Some((id, yes_up)) = self.st.lock().rounds.get(&start).map(|r| (r.market.clone(), r.yes_up)) else { return };
        let sent = self.now();
        let answer = self.reader.book(&id, yes_up).await;
        let now = self.now();
        let mut st = self.st.lock();
        match answer {
            Ok(book) => {
                for w in wants {
                    if let Err(e) = st.place(start, w, sent, now, &book) {
                        tracing::debug!("三组模拟：{start} {}/{} 没挂：{e}", w.group.key(), w.scene.key());
                    }
                }
                let prices = st.rules.prices();
                if let Some(r) = st.rounds.get_mut(&start) {
                    r.show(book, &prices);
                }
            }
            Err(e) => {
                let why = format!("挂单的请求没有回应（{}）", String::from(e));
                if let Some(r) = st.rounds.get_mut(&start) {
                    wants.iter().for_each(|w| r.stake_mut(w.group, w.scene).note = why.clone());
                }
            }
        }
    }

    async fn pair(&self, start: i64) {
        let now = self.now();
        let wants = if self.trouble().is_none() { self.st.lock().pairs(start, now) } else { vec![] };
        if !wants.is_empty() {
            self.send(start, &wants).await;
            self.keep(start);
        }
    }

    /// 撤单：发出后等回应，没确认每 2 秒再发一次，直到签名到期。先发的不丢，哪一次先回来都算。
    async fn pull(&self, start: i64, groups: &[Group]) {
        let end = start - EXPIRE_S * 1000;
        let mut tries = FuturesUnordered::new();
        loop {
            let now = self.now();
            if now >= end || !self.st.lock().rounds.get_mut(&start).is_some_and(|r| r.pull(groups, now)) {
                return;
            }
            tries.push(self.read_or_note(start, Class::Normal));
            let again = self.clock.sleep_until_ms((now + AGAIN_MS).min(end));
            tokio::pin!(again);
            loop {
                tokio::select! {
                    Some(answered) = tries.next() => {
                        if answered {
                            let now = self.now();
                            if let Some(r) = self.st.lock().rounds.get_mut(&start) {
                                r.confirm(groups, now);
                                r.replay();
                            }
                            return self.keep(start);
                        }
                    }
                    _ = &mut again => break,
                }
            }
        }
    }

    /// 到点做事。中途重启的，过去的时点不补，该撤的马上撤。
    async fn act(&self, start: i64) {
        for point in CHECKS {
            let at = start - point * 1000;
            self.clock.sleep_until_ms(at).await;
            let now = self.now();
            if now - at > LATE_MS || !self.alive(start) {
                self.miss(start, point, now);
                continue;
            }
            let trouble = self.trouble();
            let wants = self.st.lock().check(start, point, now, trouble.as_deref());
            self.send(start, &wants).await;
            self.keep(start);
        }
        let look = |point: i64| async move {
            let at = start - point * 1000;
            self.clock.sleep_until_ms(at).await;
            let now = self.now();
            if now - at <= LATE_MS {
                self.st.lock().observe(start, point, now);
            } else {
                self.miss(start, point, now);
            }
        };
        look(LOOK_S).await;
        look(PULL_S).await;
        tokio::join!(self.pull(start, &Group::NEAR), async {
            self.clock.sleep_until_ms(start - FAR_PULL_S * 1000).await;
            self.pull(start, &[Group::A]).await;
        });
        self.clock.sleep_until_ms(start + FINISH_MS).await;
        if self.finish(start).await {
            self.settle(start).await;
        }
    }

    /// 把开场前撮合的成交从头到尾读全，重算一遍作数；`until`：看到什么时候上链的为止。这一场已经不在了时返回假。
    async fn read_all(&self, start: i64, until: i64) -> Result<bool, Miss> {
        let Some((id, v2, tokens, from)) =
            self.st.lock().rounds.get(&start).map(|r| (r.market.clone(), r.v2, r.tokens.clone(), self.first_needed(r)))
        else {
            return Ok(false);
        };
        let asked = self.now();
        let mut list = self.reader.matches(&id, v2, &tokens, from, Some(until), Class::Low).await?;
        list.retain(|t| t.at < start); // 开场以后的用不上
        let mut st = self.st.lock();
        let Some(r) = st.rounds.get_mut(&start) else { return Ok(false) };
        if !r.done {
            // 盯着的时候就该读到、却没有的：当时的决定可能用了不全的数据
            let known: HashSet<&str> = r.tape.trades.iter().map(|t| t.id.as_str()).collect();
            let window = start - NEAR_S * 1000..r.read_at - OVERLAP_MS;
            r.missed = list.iter().filter(|t| window.contains(&t.done) && !known.contains(t.id.as_str())).count();
            if r.missed > 0 {
                tracing::warn!("三组模拟：{} 有 {} 条成交是收尾时才读到的，下一场先不挂", r.slug, r.missed);
            }
        }
        r.tape.add(list);
        r.read_at = asked;
        r.replay();
        r.note_firsts(&self.set.watch);
        r.done = true;
        r.dirty = !self.db.keep(r);
        Ok(true)
    }

    /// 收尾：读不到就一直试，从开始试算起六个小时还不行才作废。
    async fn finish(&self, start: i64) -> bool {
        let began = self.now();
        loop {
            match self.read_all(start, start + FINISH_MS).await {
                Ok(there) => return there,
                Err(e) if self.now() - began > 6 * HOUR_MS => {
                    tracing::warn!("三组模拟：{start} 这一场的成交一直读不全（{}），作废", String::from(e));
                    self.drop_round(start, None);
                    return false;
                }
                Err(_) => self.clock.sleep_ms(10_000).await,
            }
        }
    }

    /// 这个时点错过了（没在跑、刚重启、卡住了）：记下来，不补做。
    fn miss(&self, start: i64, point: i64, now: i64) {
        if let Some(r) =
            self.st.lock().rounds.get_mut(&start).filter(|r| !r.done && !r.marks.iter().any(|m| m["point"].as_i64() == Some(point)))
        {
            r.marks.push(serde_json::json!({"point": point, "missed": now}));
            for s in r.stakes.iter_mut().filter(|s| s.group != Group::A && s.orders.is_empty()) {
                s.note = "错过了检查时点（没在跑或刚重启）".into();
            }
            r.dirty = true;
        }
    }

    fn drop_round(&self, start: i64, result: Option<Outcome>) {
        if let Some(r) = self.st.lock().rounds.remove(&start) {
            self.db.finish(&r, result, self.set.rules.card.get().end_of(start), self.now(), &self.own);
        }
    }

    /// 等官方结果。只认市场状态写明已结算、赢家读得出来的。
    async fn settle(&self, start: i64) {
        let end = self.set.rules.card.get().end_of(start);
        self.clock.sleep_until_ms(end + 10_000).await;
        let began = self.now();
        loop {
            let Some((id, sets)) = self.st.lock().rounds.get(&start).map(|r| (r.market.clone(), r.sets)) else { return };
            if let Ok(m) = self.reader.market(&id).await {
                let known = resolution(&m).filter(|_| settled(str_of(&m, "status")));
                if let Some(o) = known.and_then(|r| Outcome::of(r, sets[0], sets[1])) {
                    // 临结算前再读一遍：上链、收录得特别晚的成交这时也有了
                    if self.read_all(start, start + LATE_CHAIN_MS).await.is_ok() {
                        return self.drop_round(start, Some(o));
                    }
                }
            }
            let waited = self.now() - began;
            if waited > 2 * DAY_MS {
                tracing::warn!("三组模拟：{start} 这一场等了两天还没有官方结果，不计入成绩");
                return self.drop_round(start, None);
            }
            self.clock.sleep_ms(if waited < 10 * MINUTE_MS { 20_000 } else { 2 * MINUTE_MS }).await;
        }
    }
}
