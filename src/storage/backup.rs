//! 账本备份：在线备份到单独的文件，只留最近几份；恢复前先检查备份是否完整。

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use crate::util::time::{beijing, stamp};

/// 备份文件名的开头跟账本文件名走：模拟的（`preopen.dry-`）和真实的（`preopen-`）分得开，也分开清理。
pub fn stem_of(db: &Path) -> String {
    db.file_stem().and_then(|s| s.to_str()).unwrap_or("preopen").to_string()
}

/// 只读地打开一个账本。
pub fn open(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = Connection::open_with_flags(path, flags).map_err(|e| format!("{} 打不开：{e}", path.display()))?;
    let _ = c.busy_timeout(Duration::from_secs(5));
    Ok(c)
}

/// 在线备份：在一个只读快照里一口气拷完，不挡写入（分批拷的话，期间每写一次都会从头再来）。
/// 先写临时文件，检查通过再改名。
pub fn backup(from: &Connection, dir: &Path, stem: &str, now_ms: i64, tag: &str) -> Result<PathBuf, String> {
    backup_of(from, dir, stem, now_ms, tag, "pairs")
}

/// 同上；`table`：检查备份时这张表必须在。
pub fn backup_of(from: &Connection, dir: &Path, stem: &str, now_ms: i64, tag: &str, table: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("建不了备份目录 {}：{e}", dir.display()))?;
    let day = beijing(now_ms).date;
    let clock: String = stamp(now_ms, true).chars().skip(6).filter(|c| *c != ':').collect();
    let name = format!("{stem}-{day}-{clock}{}{tag}.sqlite3", if tag.is_empty() { "" } else { "-" });
    let (temp, path) = (dir.join(format!(".{name}.tmp")), dir.join(name));
    let done = (|| {
        let mut to = Connection::open(&temp)?;
        let b = Backup::new(from, &mut to)?;
        for _ in 0..50 {
            match b.step(-1)? {
                StepResult::Done => break,
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        drop(b);
        to.pragma_update(None, "journal_mode", "DELETE")?;
        check(&to, table)
    })();
    if let Err(e) = done {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("备份失败：{e}"));
    }
    std::fs::File::open(&temp).and_then(|f| f.sync_all()).map_err(|e| format!("备份落盘失败：{e}"))?;
    std::fs::rename(&temp, &path).map_err(|e| format!("备份改名失败：{e}"))?;
    Ok(path)
}

fn check(conn: &Connection, table: &str) -> rusqlite::Result<()> {
    let said: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if said != "ok" {
        return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT), Some(said)));
    }
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |_| Ok(()))
}

/// 一个账本文件是否完整可用；返回工作记录数。
pub fn verify(path: &Path) -> Result<i64, String> {
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| format!("{} 打不开：{e}", path.display()))?;
    check(&conn, "pairs").map_err(|e| format!("{} 不完整：{e}", path.display()))?;
    conn.query_row("SELECT COUNT(*) FROM pairs", [], |r| r.get(0)).map_err(|e| e.to_string())
}

/// 某个账本的全部备份，新的在前。
pub fn list(dir: &Path, stem: &str) -> Vec<PathBuf> {
    // 名字后面接的是日期：`preopen-2026…`
    let mine = |n: &str| {
        n.strip_prefix(stem)
            .and_then(|r| r.strip_prefix('-'))
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()) && r.ends_with(".sqlite3"))
    };
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(mine))
        .collect();
    out.sort();
    out.reverse();
    out
}

/// 只留最近 `keep` 份（带标记的手动备份不算在内、也不删）。
pub fn prune(dir: &Path, stem: &str, keep: usize) -> usize {
    let auto = |p: &PathBuf| p.file_stem().and_then(|n| n.to_str()).is_some_and(|n| n.len() == stem.len() + 18);
    let old: Vec<PathBuf> = list(dir, stem).into_iter().filter(auto).skip(keep).collect();
    old.iter().filter(|p| std::fs::remove_file(p).is_ok()).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backups_are_whole_and_rotate() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("a.sqlite3")).unwrap();
        conn.execute_batch("CREATE TABLE pairs(slug TEXT, body TEXT); INSERT INTO pairs VALUES('a','{}');").unwrap();
        let out = dir.path().join("backups");
        for i in 0..5 {
            let p = backup(&conn, &out, "preopen", 1_798_048_800_000 + i * 1000, "").unwrap();
            assert_eq!(verify(&p), Ok(1));
        }
        backup(&conn, &out, "preopen", 1_798_048_900_000, "升级前").unwrap();
        backup(&conn, &out, "preopen.dry", 1_798_048_900_000, "").unwrap();
        assert_eq!(list(&out, "preopen").len(), 6);
        assert_eq!(prune(&out, "preopen", 2), 3);
        assert_eq!((list(&out, "preopen").len(), list(&out, "preopen.dry").len()), (3, 1), "模拟的和真实的各清各的");
        std::fs::write(out.join("preopen-坏.sqlite3"), "不是数据库").unwrap();
        assert!(verify(&out.join("preopen-坏.sqlite3")).is_err());
    }
}
