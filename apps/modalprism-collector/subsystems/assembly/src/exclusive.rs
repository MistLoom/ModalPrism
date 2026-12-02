//! 单一写入进程（阶段 01，协作方案第 9 节）。
//!
//! 同一份数据只允许由一个采集服务进程写入。两个进程同时写同一份数据会各自推进
//! 采集位置、各自 flush，产出两套互不一致的结果，事后无法分辨哪一套是对的。
//! 因此在打开存储之前先对数据目录取进程级独占锁：拿不到锁说明已有进程在写，
//! 短命令应当发到那个进程，而不是再拉起一份。
//!
//! 释放时机与「谁在写」一致：正常停机（[`crate::Services::shutdown`]）即交还写入权，
//! 进程异常退出由操作系统回收。只读进程（`modalprism-agent`）不经过这里：它不写
//! 数据，不需要也不应持锁。

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fs4::fs_std::FileExt;

use crate::Error;

/// 锁文件名。放在数据目录根上，与元数据、blobs 同级，恢复出厂不涉及它。
const LOCK_FILE: &str = ".writer.lock";

/// 数据目录的写入租约。
///
/// 进程存活期间一直持有；停机时显式释放，避免同一进程重新拉起时被自己的锁挡住。
pub struct DataLock {
    file: Mutex<Option<File>>,
    path: PathBuf,
}

impl DataLock {
    /// 对数据目录取独占写锁。已被其他进程持有时返回错误，调用方据此改为附加已有进程。
    pub fn acquire(data: &Path) -> Result<Self, Error> {
        std::fs::create_dir_all(data)
            .map_err(|source| Error::with_source("创建数据目录", source))?;
        let path = data.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| Error::with_source("打开写入锁", source))?;
        match file.try_lock_exclusive() {
            Ok(true) => Ok(Self {
                file: Mutex::new(Some(file)),
                path,
            }),
            // 已有进程持锁：这就是「同一份数据只由一个进程写入」的拒绝点。
            Ok(false) => Err(Error::new(format!(
                "同一份数据已有采集服务进程在写入（{}）；短命令请发到该进程，或用 --data 指定另一份数据",
                data.display()
            ))),
            Err(source) => Err(Error::with_source("获取写入锁", source)),
        }
    }

    /// 交还写入权。重复调用是空操作。
    pub fn release(&self) {
        if let Ok(mut slot) = self.file.lock()
            && let Some(file) = slot.take()
        {
            let _ = FileExt::unlock(&file);
        }
    }

    /// 当前是否仍持有写入权。
    pub fn is_held(&self) -> bool {
        self.file.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }

    /// 锁文件位置，供启动日志与排障使用。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for DataLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataLock")
            .field("path", &self.path)
            .field("held", &self.is_held())
            .finish()
    }
}

impl Drop for DataLock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同一目录第二次取锁必须失败：两个进程写同一份数据会各自推进进度，事后无法分辨。
    #[test]
    fn second_writer_on_the_same_data_is_refused() {
        let data = tempfile::tempdir().unwrap();
        let held = DataLock::acquire(data.path()).expect("首个写入者应取到锁");
        let error = DataLock::acquire(data.path()).expect_err("第二个写入者必须被拒绝");
        assert!(
            error.to_string().contains("已有采集服务进程"),
            "拒绝原因应说明已有进程在写: {error}"
        );
        drop(held);
        // 释放后可以重新取到：进程退出不应留下无法回收的锁。
        DataLock::acquire(data.path()).expect("前一个写入者退出后应能再次取锁");
    }

    /// 显式交还写入权后就应能重新取锁：停机后同一进程要能重新拉起。
    #[test]
    fn released_lock_can_be_taken_again() {
        let data = tempfile::tempdir().unwrap();
        let held = DataLock::acquire(data.path()).expect("首个写入者应取到锁");
        assert!(held.is_held());
        held.release();
        assert!(!held.is_held());
        // 重复释放是空操作。
        held.release();
        DataLock::acquire(data.path()).expect("交还写入权后应能再次取锁");
    }
}
