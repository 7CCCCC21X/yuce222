//! 控制台登录：scrypt 口令哈希、会话、防爆破、角色。
//!
//! 会话编号只在浏览器和内存里，落盘的是它的哈希；口令只存 scrypt 哈希。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

const LOG_N: u8 = 15;
const R: u32 = 8;
const P: u32 = 3;
/// 连续失败这么多次后开始等待。
pub const FREE_TRIES: u32 = 5;
const WAIT_MS: i64 = 30_000;
const WAIT_MAX_MS: i64 = 900_000;
const SESSIONS_MAX: usize = 50;
/// 最多记这么多个来源。
const SOURCES_MAX: usize = 2_000;
/// 登录过的设备记多久。
const DEVICE_DAYS: i64 = 180;

/// 看起来像本程序生成的口令哈希：`scrypt$<logN>$<r>$<p>$<盐>$<哈希>`。
pub fn looks_like_hash(text: &str) -> bool {
    let parts: Vec<&str> = text.split('$').collect();
    parts.len() == 6 && parts[0] == "scrypt" && parts[1..4].iter().all(|p| p.parse::<u32>().is_ok())
}

fn derive(password: &str, salt: &[u8], log_n: u8, r: u32, p: u32) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let params = scrypt::Params::new(log_n, r, p, out.len()).ok()?;
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut out).ok()?;
    Some(out)
}

pub fn hash_password(password: &str) -> Result<String, String> {
    if password.chars().count() < 10 {
        return Err("口令至少 10 个字符".into());
    }
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| e.to_string())?;
    let hash = derive(password, &salt, LOG_N, R, P).ok_or("算不出哈希")?;
    Ok(format!("scrypt${LOG_N}${R}${P}${}${}", B64.encode(salt), B64.encode(hash)))
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    let read = || {
        let (log_n, r, p) = (parts.get(1)?.parse().ok()?, parts.get(2)?.parse().ok()?, parts.get(3)?.parse().ok()?);
        // 参数过大的哈希不算：免得被拿来耗内存
        if parts[0] != "scrypt" || log_n > 18 || r > 16 || p > 4 {
            return None;
        }
        Some((derive(password, &B64.decode(parts.get(4)?).ok()?, log_n, r, p)?, B64.decode(parts.get(5)?).ok()?))
    };
    read().is_some_and(|(got, want)| want.len() == got.len() && bool::from(got.ct_eq(&want[..])))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Admin,
    /// 只能看，不能改。
    Viewer,
}

#[derive(Clone, Debug)]
pub struct Session {
    /// 浏览器手里那个编号的哈希。
    pub id: String,
    pub user: String,
    pub role: Role,
    pub csrf: String,
    pub until: i64,
    /// 登录时用的是哪个口令（口令哈希的指纹）：换了口令，旧登录就作废。
    pass: String,
}

/// 一个来源输错口令的情况。
#[derive(Clone, Copy, Default)]
struct Tries {
    fails: u32,
    until: i64,
    seen: i64,
}

pub struct Sessions {
    live: Mutex<HashMap<String, Session>>,
    /// 按来源分开记：外人在别处乱试，锁不住管理员自己。
    tries: Mutex<HashMap<String, Tries>>,
    /// 登录成功过的设备（编号的哈希 → 到期时刻）：单独计数，不受同一地址上别人的影响。
    devices: Mutex<HashMap<String, i64>>,
    /// 算一次口令哈希要 32 MB 内存：同时只算一个。认识的设备另走一条，不用排在陌生人后面。
    pub strangers: Arc<Semaphore>,
    pub known: Arc<Semaphore>,
}

impl Default for Sessions {
    fn default() -> Sessions {
        Sessions {
            live: Mutex::default(),
            tries: Mutex::default(),
            devices: Mutex::default(),
            strangers: Arc::new(Semaphore::new(1)),
            known: Arc::new(Semaphore::new(1)),
        }
    }
}

/// 从哪里来的登录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    mark: String,
    pub known: bool,
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// 口令哈希的指纹：存在登录记录里，用来发现口令换过。
pub fn fingerprint(password_hash: &str) -> String {
    digest(password_hash)[..16].to_string()
}

fn random() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("系统随机数");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// 同一家网络能随便换的 IPv6 地址算一个来源（前 64 位）。
fn network(address: IpAddr) -> String {
    match address {
        IpAddr::V6(a) if a.to_ipv4_mapped().is_none() => {
            let s = a.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        a => a.to_canonical().to_string(),
    }
}

impl Sessions {
    pub fn source(&self, device: Option<&str>, address: IpAddr, now: i64) -> Source {
        let device = device.map(digest).filter(|d| self.devices.lock().get(d).is_some_and(|until| *until > now));
        match device {
            Some(d) => Source { mark: format!("设备 {}", &d[..8]), known: true },
            None => Source { mark: network(address), known: false },
        }
    }

    /// 准备验一次口令。先记一次失败、验对了再退：同时发来一大堆、发完就断开的也逃不掉。
    /// 还在等待时间里的返回要等多久（毫秒）。
    pub fn begin(&self, from: &Source, now: i64) -> Result<u32, i64> {
        let mut all = self.tries.lock();
        if all.len() >= SOURCES_MAX && !all.contains_key(&from.mark) {
            all.retain(|_, t| t.until > now || now - t.seen < 3_600_000);
            if all.len() >= SOURCES_MAX {
                let oldest = all.iter().min_by_key(|(_, t)| t.seen).map(|x| x.0.clone());
                oldest.map(|k| all.remove(&k));
            }
        }
        let t = all.entry(from.mark.clone()).or_default();
        if t.until > now {
            return Err(t.until - now);
        }
        t.fails += 1;
        t.seen = now;
        if t.fails >= FREE_TRIES {
            t.until = now + WAIT_MS.saturating_mul(1 << (t.fails - FREE_TRIES).min(10)).min(WAIT_MAX_MS);
        }
        Ok(t.fails)
    }

    /// 口令对了。管理员登录成功才清零；只读口令对了只退回这一次，不能拿它来给猜管理员口令的次数清零。
    pub fn passed(&self, from: &Source, role: Role) {
        let mut all = self.tries.lock();
        if role == Role::Admin {
            all.remove(&from.mark);
        } else if let Some(t) = all.get_mut(&from.mark) {
            t.fails = t.fails.saturating_sub(1);
            t.until = 0;
        }
    }

    /// 记住这台设备，返回交给它的编号；认识的设备不用再发。
    pub fn remember(&self, now: i64) -> String {
        let token = random();
        let mut all = self.devices.lock();
        all.retain(|_, until| *until > now);
        if all.len() >= SESSIONS_MAX {
            let oldest = all.iter().min_by_key(|x| *x.1).map(|x| x.0.clone());
            oldest.map(|k| all.remove(&k));
        }
        all.insert(digest(&token), now + DEVICE_DAYS * 86_400_000);
        token
    }

    /// 开一个会话，返回交给浏览器的编号。
    pub fn open(&self, user: &str, role: Role, password_hash: &str, now: i64, hours: i64) -> (String, Session) {
        let token = random();
        let s = Session {
            id: digest(&token),
            user: user.into(),
            role,
            csrf: random(),
            until: now + hours.max(1) * 3_600_000,
            pass: fingerprint(password_hash),
        };
        let mut live = self.live.lock();
        live.retain(|_, s| s.until > now);
        if live.len() >= SESSIONS_MAX {
            if let Some(oldest) = live.iter().min_by_key(|(_, s)| s.until).map(|x| x.0.clone()) {
                live.remove(&oldest);
            }
        }
        live.insert(s.id.clone(), s.clone());
        (token, s)
    }

    pub fn find(&self, token: &str, now: i64) -> Option<Session> {
        self.live.lock().get(&digest(token)).filter(|s| s.until > now).cloned()
    }
    /// 这个登录还有没有效（一直开着的推送每次发之前都要问）。
    pub fn alive(&self, id: &str, now: i64) -> bool {
        self.live.lock().get(id).is_some_and(|s| s.until > now)
    }
    pub fn close(&self, id: &str) {
        self.live.lock().remove(id);
    }
    /// 全部退出，认识的设备也一起忘掉。
    pub fn close_all(&self) {
        self.live.lock().clear();
        self.devices.lock().clear();
    }

    /// 重启后不用重新登录：只保存编号的哈希。
    pub fn to_json(&self) -> Value {
        let rows: Vec<Value> = self
            .live
            .lock()
            .iter()
            .map(
                |(k, s)| json!({"id": k, "user": s.user, "admin": s.role == Role::Admin, "csrf": s.csrf, "until": s.until, "pass": s.pass}),
            )
            .collect();
        json!({"live": rows, "devices": &*self.devices.lock()})
    }

    /// 读回上次的登录。用户名、口令换过的作废。
    pub fn load(&self, v: Option<&Value>, now: i64, user: &str, admin_hash: &str, viewer_hash: &str) {
        let Some(v) = v else { return };
        let mut live = self.live.lock();
        for r in v.get("live").and_then(Value::as_array).into_iter().flatten() {
            let text = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let until = r.get("until").and_then(Value::as_i64).unwrap_or(0);
            let (role, hash) =
                if r.get("admin").and_then(Value::as_bool) == Some(true) { (Role::Admin, admin_hash) } else { (Role::Viewer, viewer_hash) };
            let same = !hash.is_empty() && text("pass") == fingerprint(hash) && text("user") == user;
            if until > now && text("id").len() == 64 && same {
                live.insert(
                    text("id"),
                    Session { id: text("id"), user: text("user"), role, csrf: text("csrf"), until, pass: text("pass") },
                );
            }
        }
        let known = v.get("devices").and_then(Value::as_object).into_iter().flatten();
        self.devices.lock().extend(known.filter_map(|(k, t)| Some((k.clone(), t.as_i64().filter(|t| *t > now)?))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords() {
        let h = hash_password("一个足够长的口令123").unwrap();
        assert!(looks_like_hash(&h) && !h.contains("口令"));
        assert!(verify_password("一个足够长的口令123", &h));
        assert!(!verify_password("一个足够长的口令124", &h) && !verify_password("", &h));
        assert!(!verify_password("x", "") && !verify_password("x", "scrypt$30$8$1$AA$AA"));
        assert!(hash_password("太短").is_err());
    }

    const H: &str = "scrypt$15$8$1$AA$BB";

    fn from(s: &Sessions, address: &str) -> Source {
        s.source(None, address.parse().unwrap(), 0)
    }

    #[test]
    fn sessions_end_and_survive_a_restart() {
        let s = Sessions::default();
        let (token, session) = s.open("admin", Role::Admin, H, 0, 1);
        assert_eq!(s.find(&token, 1).unwrap().csrf, session.csrf);
        assert!(s.find(&token, 3_600_001).is_none() && s.find("别的", 1).is_none());
        let device = s.remember(0);
        let again = Sessions::default();
        again.load(Some(&s.to_json()), 1, "admin", H, "");
        assert_eq!(again.find(&token, 2).unwrap().role, Role::Admin);
        assert!(again.source(Some(&device), "1.2.3.4".parse().unwrap(), 2).known);
        let saved = s.to_json().to_string();
        assert!(!saved.contains(&token) && !saved.contains(&device), "落盘的只有哈希");
        again.close(&session.id);
        assert!(again.find(&token, 2).is_none() && !again.alive(&session.id, 2));
    }

    #[test]
    fn a_new_password_ends_old_sessions() {
        let s = Sessions::default();
        let (token, _) = s.open("admin", Role::Admin, H, 0, 1);
        for (user, hash) in [("admin", "scrypt$15$8$1$AA$CC"), ("root", H)] {
            let again = Sessions::default();
            again.load(Some(&s.to_json()), 1, user, hash, H);
            assert!(again.find(&token, 2).is_none(), "{user} {hash}");
        }
    }

    #[test]
    fn guessing_gets_slower() {
        let s = Sessions::default();
        let a = from(&s, "203.0.113.5");
        for i in 1..=5 {
            assert_eq!(s.begin(&a, 0), Ok(i));
        }
        assert_eq!(s.begin(&a, 0), Err(30_000), "没等到结果的也算一次");
        assert_eq!(s.begin(&a, 30_000), Ok(6));
        assert_eq!(s.begin(&a, 30_000), Err(60_000));
        // 别处来的不受影响；同一段 IPv6 算一个来源
        assert_eq!(s.begin(&from(&s, "203.0.113.6"), 0), Ok(1));
        assert_eq!(from(&s, "2001:db8:1:2::1"), from(&s, "2001:db8:1:2:ffff::9"));
        assert_eq!(from(&s, "::ffff:203.0.113.5"), a);
        // 登录过的设备单独算，不被同一地址上的人连累
        let device = s.remember(0);
        let mine = s.source(Some(&device), "203.0.113.5".parse().unwrap(), 1);
        assert!(mine.known && s.begin(&mine, 1).is_ok());
        s.passed(&mine, Role::Admin);
        assert_eq!(s.begin(&mine, 1), Ok(1));
    }

    #[test]
    fn the_viewer_password_never_clears_the_count() {
        let s = Sessions::default();
        let a = from(&s, "203.0.113.5");
        for _ in 0..4 {
            s.begin(&a, 0).unwrap();
        }
        s.begin(&a, 0).unwrap();
        s.passed(&a, Role::Viewer); // 第五次用只读口令登进去
        assert_eq!(s.begin(&a, 0), Ok(5));
        assert!(s.begin(&a, 0).is_err(), "前四次还算数");
        // 记不下无限多个来源
        for i in 0..3_000u32 {
            let _ = s.begin(&from(&s, &std::net::Ipv4Addr::from(i).to_string()), i as i64);
        }
        assert!(s.tries.lock().len() <= SOURCES_MAX);
    }
}
