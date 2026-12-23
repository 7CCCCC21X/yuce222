//! 控制台登录：scrypt 口令哈希、会话、防爆破、角色。
//!
//! 会话编号只在浏览器和内存里，落盘的是它的哈希；口令只存 scrypt 哈希。

use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const LOG_N: u8 = 15;
const R: u32 = 8;
const P: u32 = 1;
/// 连续失败这么多次后开始等待。
const FREE_TRIES: u32 = 5;
const WAIT_MS: i64 = 30_000;
const WAIT_MAX_MS: i64 = 900_000;
const SESSIONS_MAX: usize = 50;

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
    pub user: String,
    pub role: Role,
    pub csrf: String,
    pub until: i64,
}

#[derive(Default)]
struct Tries {
    fails: u32,
    until: i64,
}

#[derive(Default)]
pub struct Sessions {
    live: Mutex<HashMap<String, Session>>,
    tries: Mutex<Tries>,
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn random() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("系统随机数");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

impl Sessions {
    /// 还要等多久才能再试登录（毫秒）。
    pub fn wait_ms(&self, now: i64) -> i64 {
        (self.tries.lock().until - now).max(0)
    }

    pub fn note_try(&self, ok: bool, now: i64) {
        let mut t = self.tries.lock();
        if ok {
            *t = Tries::default();
            return;
        }
        t.fails += 1;
        if t.fails >= FREE_TRIES {
            let wait = WAIT_MS.saturating_mul(1 << (t.fails - FREE_TRIES).min(10)).min(WAIT_MAX_MS);
            t.until = now + wait;
        }
    }

    /// 开一个会话，返回交给浏览器的编号。
    pub fn open(&self, user: &str, role: Role, now: i64, hours: i64) -> (String, Session) {
        let token = random();
        let s = Session { user: user.into(), role, csrf: random(), until: now + hours.max(1) * 3_600_000 };
        let mut live = self.live.lock();
        live.retain(|_, s| s.until > now);
        if live.len() >= SESSIONS_MAX {
            if let Some(oldest) = live.iter().min_by_key(|(_, s)| s.until).map(|x| x.0.clone()) {
                live.remove(&oldest);
            }
        }
        live.insert(digest(&token), s.clone());
        (token, s)
    }

    pub fn find(&self, token: &str, now: i64) -> Option<Session> {
        self.live.lock().get(&digest(token)).filter(|s| s.until > now).cloned()
    }
    pub fn close(&self, token: &str) {
        self.live.lock().remove(&digest(token));
    }
    pub fn close_all(&self) {
        self.live.lock().clear();
    }

    /// 重启后不用重新登录：只保存编号的哈希。
    pub fn to_json(&self) -> Value {
        let live = self.live.lock();
        let rows: Vec<Value> =
            live.iter().map(|(k, s)| json!({"id": k, "user": s.user, "admin": s.role == Role::Admin, "csrf": s.csrf, "until": s.until})).collect();
        json!(rows)
    }
    pub fn load(&self, v: Option<&Value>, now: i64) {
        let mut live = self.live.lock();
        for r in v.and_then(Value::as_array).into_iter().flatten() {
            let text = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let until = r.get("until").and_then(Value::as_i64).unwrap_or(0);
            if until > now && text("id").len() == 64 {
                let role = if r.get("admin").and_then(Value::as_bool) == Some(true) { Role::Admin } else { Role::Viewer };
                live.insert(text("id"), Session { user: text("user"), role, csrf: text("csrf"), until });
            }
        }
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

    #[test]
    fn sessions_end_and_survive_a_restart() {
        let s = Sessions::default();
        let (token, session) = s.open("admin", Role::Admin, 0, 1);
        assert_eq!(s.find(&token, 1).unwrap().csrf, session.csrf);
        assert!(s.find(&token, 3_600_001).is_none() && s.find("别的", 1).is_none());
        let again = Sessions::default();
        again.load(Some(&s.to_json()), 1);
        assert_eq!(again.find(&token, 2).unwrap().role, Role::Admin);
        assert!(!s.to_json().to_string().contains(&token), "落盘的只有哈希");
        again.close(&token);
        assert!(again.find(&token, 2).is_none());
    }

    #[test]
    fn guessing_gets_slower() {
        let s = Sessions::default();
        for _ in 0..FREE_TRIES - 1 {
            s.note_try(false, 0);
        }
        assert_eq!(s.wait_ms(0), 0);
        s.note_try(false, 0);
        assert_eq!(s.wait_ms(0), WAIT_MS);
        for _ in 0..20 {
            s.note_try(false, 0);
        }
        assert_eq!(s.wait_ms(0), WAIT_MAX_MS);
        s.note_try(true, 0);
        assert_eq!(s.wait_ms(0), 0);
    }
}
