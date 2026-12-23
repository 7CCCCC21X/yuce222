//! 单实例保护：对锁文件加独占锁，进程退出（包括崩溃）时由内核释放。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub struct InstanceLock {
    _file: File,
    pub path: PathBuf,
}

impl InstanceLock {
    /// 拿不到锁说明已经有一个实例在用同一个账本。
    pub fn acquire(path: &Path) -> Result<InstanceLock, String> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| format!("建不了目录 {}：{e}", dir.display()))?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW) // 锁文件不该是链接：跟过去会清空别的文件
            .open(path)
            .map_err(|e| format!("锁文件 {} 打不开：{e}", path.display()))?;
        // SAFETY: 描述符来自仍然打开着的 file。
        let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if got != 0 {
            let mut who = String::new();
            let _ = file.read_to_string(&mut who);
            return Err(format!(
                "已经有一个实例在运行（{}），同一个账本只能有一个",
                if who.trim().is_empty() { "进程号未知" } else { who.trim() }
            ));
        }
        let _ = file.set_len(0);
        let _ = file.rewind();
        let _ = writeln!(file, "进程 {}", std::process::id());
        Ok(InstanceLock { _file: file, path: path.to_path_buf() })
    }
}

/// 某个账本对应的锁文件。
pub fn lock_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_instance() {
        let dir = tempfile::tempdir().unwrap();
        let path = lock_path(&dir.path().join("a.sqlite3"));
        let victim = dir.path().join("别的文件");
        std::fs::write(&victim, "不能动").unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        assert!(InstanceLock::acquire(&path).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "不能动");
        std::fs::remove_file(&path).unwrap();
        let first = InstanceLock::acquire(&path).unwrap();
        let why = InstanceLock::acquire(&path).err().unwrap();
        assert!(why.contains("已经有一个实例"), "{why}");
        drop(first);
        assert!(InstanceLock::acquire(&path).is_ok());
    }
}
