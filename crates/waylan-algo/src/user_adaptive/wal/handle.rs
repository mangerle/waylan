//! WAL 文件句柄打开、inode 重开检测与旧版格式升级管理

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::error::AlgoError;
use crate::user_adaptive::UserAdaptiveModel;

use super::constants::WAL_MAGIC;
use super::{UserAdaptiveWal, compactor, replay};

/// 已打开的 WAL 追加句柄及其底层文件标识（缓存 dev/ino 以省去每次写入时的 fstat 调用）
#[derive(Debug)]
pub(super) struct OpenedWalFile {
    pub(super) path: PathBuf,
    pub(super) file: File,
    #[cfg(unix)]
    pub(super) dev: u64,
    #[cfg(unix)]
    pub(super) ino: u64,
}

impl UserAdaptiveWal {
    /// 获取当前已打开 WAL 文件的底层物理标识 `(path, dev, ino, len)`
    pub(super) fn current_opened_identity(&self) -> Option<(PathBuf, u64, u64, u64)> {
        let guard = self.wal_file.lock();
        let opened = guard.as_ref()?;
        let len = opened.file.metadata().map(|m| m.len()).unwrap_or(0);
        #[cfg(unix)]
        let (dev, ino) = (opened.dev, opened.ino);
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);
        Some((opened.path.clone(), dev, ino, len))
    }

    /// 显式关闭常驻追加句柄
    pub(super) fn close_handle(&self) {
        *self.wal_file.lock() = None;
    }

    /// 判断磁盘上的 WAL 文件是否与当前管理器持有的常驻追加句柄指向同一底层文件（相同 inode 且长度一致）
    pub fn is_same_wal_file(&self, path: &Path) -> bool {
        let guard = self.wal_file.lock();
        let Some(ref opened) = *guard else {
            return false;
        };
        if opened.path != path {
            return false;
        }
        let (Ok(opened_meta), Ok(disk_meta)) = (opened.file.metadata(), std::fs::metadata(path))
        else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            opened.dev == disk_meta.dev()
                && opened.ino == disk_meta.ino()
                && opened_meta.len() == disk_meta.len()
        }
        #[cfg(not(unix))]
        {
            opened_meta.len() == disk_meta.len()
        }
    }

    /// 判断已打开的文件是否与目标磁盘文件一致，需要重新打开（仅需单次路径 stat 对比缓存 inode）
    fn check_need_reopen(current_opt: Option<&OpenedWalFile>, target_path: &Path) -> bool {
        let Some(opened) = current_opt else {
            return true;
        };
        if opened.path != target_path {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match std::fs::metadata(target_path) {
                Ok(disk_meta) => opened.dev != disk_meta.dev() || opened.ino != disk_meta.ino(),
                Err(_) => true,
            }
        }
        #[cfg(not(unix))]
        {
            !target_path.exists()
        }
    }

    /// 校验并初始化打开 WAL 追加写文件句柄（支持旧格式升级与跨进程排他锁）
    pub(super) fn ensure_wal_file_opened(
        &mut self,
        mut model: Option<&mut UserAdaptiveModel>,
        path_ref: &Path,
    ) -> Result<(), AlgoError> {
        {
            let guard = self.wal_file.lock();
            if !Self::check_need_reopen(guard.as_ref(), path_ref) {
                return Ok(());
            }
        }

        if let Some(parent) = path_ref.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| AlgoError::UserDictPersistFailed {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }

        if Self::is_legacy_wal_format(path_ref) {
            if let Some(ref mut m) = model {
                self.upgrade_legacy_wal(m, path_ref)?;
            } else {
                let mut temp_model = UserAdaptiveModel::new();
                self.upgrade_legacy_wal(&mut temp_model, path_ref)?;
            }
        }

        let file = Self::open_wal_append_file(path_ref)?;
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            let meta = file
                .metadata()
                .map_err(|e| AlgoError::UserDictPersistFailed {
                    path: PathBuf::from(path_ref),
                    source: e,
                })?;
            (meta.dev(), meta.ino())
        };

        let mut guard = self.wal_file.lock();
        *guard = Some(OpenedWalFile {
            path: PathBuf::from(path_ref),
            file,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        });
        Ok(())
    }

    /// 判断目标路径上的 WAL 文件是否为待升级的旧格式（非空且不带 V2 魔数头）
    fn is_legacy_wal_format(path_ref: &Path) -> bool {
        if !path_ref.exists() {
            return false;
        }
        let Ok(mut existing_file) = File::open(path_ref) else {
            return false;
        };
        let len = existing_file.metadata().map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return false;
        }
        let mut magic = [0u8; 16];
        existing_file.read_exact(&mut magic).is_err() || &magic != WAL_MAGIC
    }

    /// 将旧格式 WAL 中的历史词条合并入内存模型并归并升级为标准 V2 WAL
    fn upgrade_legacy_wal(
        &self,
        model: &mut UserAdaptiveModel,
        path_ref: &Path,
    ) -> Result<(), AlgoError> {
        if let Ok(old_model) = replay::load_or_replay_without_lock(path_ref) {
            model.merge(&old_model);
        }
        compactor::compact_model_internal(model, path_ref, || {
            self.mark_internal_compact();
        })
    }

    /// 以追加模式打开 WAL 日志文件并按需写入 V2 魔数头（受跨进程排他锁保护）
    fn open_wal_append_file(path_ref: &Path) -> Result<File, AlgoError> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);

        let mut file = options
            .open(path_ref)
            .map_err(|e| AlgoError::UserDictPersistFailed {
                path: PathBuf::from(path_ref),
                source: e,
            })?;

        if file.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            file.write_all(WAL_MAGIC)
                .map_err(|e| AlgoError::UserDictPersistFailed {
                    path: PathBuf::from(path_ref),
                    source: e,
                })?;
        }

        Ok(file)
    }
}
