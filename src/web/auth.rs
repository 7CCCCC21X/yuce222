//! 控制台登录：scrypt 口令哈希、会话、登录限速。

/// 看起来像本程序生成的口令哈希：`scrypt$<logN>$<r>$<p>$<盐>$<哈希>`。
pub fn looks_like_hash(text: &str) -> bool {
    let parts: Vec<&str> = text.split('$').collect();
    parts.len() == 6 && parts[0] == "scrypt" && parts[1..4].iter().all(|p| p.parse::<u32>().is_ok())
}
