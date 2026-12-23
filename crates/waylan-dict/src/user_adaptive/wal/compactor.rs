//! WAL 预写日志周期性归并与原子压缩落盘
//!
//! # 设计原理
//! - **实现初衷**：负责将内存模型中的全部去重聚合词条写入临时文件，并通过原子重命名替换原 WAL，
//!   清除冗余日志并回收磁盘空间。
//! - **核心优势**：
//!   1. 跨进程文件排他锁（flock）保护，彻底防止多实例同时压缩产生写冲突；
//!   2. RAII 模式临时文件守卫（TempFileGuard），任何环节异常自动清理垃圾文件；
//!   3. 原子重命名前后精确时间戳标记，避免外部监控事件误触发重复重载。

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::error::DictError;
use crate::user_adaptive::UserAdaptiveModel;
use crate::user_adaptive::wal::constants::{
    WAL_APP_PREFIX, WAL_MAGIC, WAL_NEG_PREFIX, WAL_PAIR_PREFIX,
};
use crate::user_adaptive::wal::lock::ProcessFileLock;

struct TempFileGuard<'a>(&'a Path, bool);

impl<'a> Drop for TempFileGuard<'a> {
    fn drop(&mut self) {
        if !self.1 {
            let _ = std::fs::remove_file(self.0);
        }
    }
}

/// 针对任意 UserAdaptiveModel 实例执行单次 WAL 归并压缩（无常驻句柄依赖）
pub fn compact_model<P: AsRef<Path>>(model: &UserAdaptiveModel, path: P) -> Result<(), DictError> {
    compact_model_with_callback(model, path.as_ref(), || {})
}

/// 执行 WAL 压缩落盘并回调标记时间戳（自动获取跨进程排他锁）
pub(crate) fn compact_model_with_callback<F: Fn()>(
    model: &UserAdaptiveModel,
    path_ref: &Path,
    mark_compact_fn: F,
) -> Result<(), DictError> {
    let _process_lock = ProcessFileLock::acquire_exclusive(path_ref).map_err(|e| {
        DictError::UserDictPersistFailed {
            path: path_ref.to_path_buf(),
            source: e,
        }
    })?;
    compact_model_internal(model, path_ref, mark_compact_fn)
}

/// 将模型去重词条按 WAL 二进制帧格式写入临时文件并同步落盘
fn write_compact_model_to_temp(
    model: &UserAdaptiveModel,
    temp_path: &Path,
) -> Result<(), DictError> {
    let file = open_wal_temp_file(temp_path)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);

    writer
        .write_all(WAL_MAGIC)
        .map_err(|e| DictError::UserDictPersistFailed {
            path: temp_path.to_path_buf(),
            source: e,
        })?;

    let mut frame_buf = Vec::with_capacity(128);
    let mut synthetic = String::with_capacity(64);

    for list in model.entries.values() {
        for entry in list {
            let record = super::frame::WalFrameRecord {
                text: &entry.text,
                pinyin: &entry.pinyin,
                timestamp: entry.last_used_timestamp,
                count: entry.commit_count,
            };
            write_prefixed_wal_frame(&mut writer, &mut frame_buf, temp_path, &record)?;
        }
    }

    for (prev, next_map) in &model.pairs {
        synthetic.clear();
        synthetic.push_str(WAL_PAIR_PREFIX);
        synthetic.push_str(prev);
        for (curr, pair_entry) in next_map {
            let record = super::frame::WalFrameRecord {
                text: curr,
                pinyin: &synthetic,
                timestamp: pair_entry.last_used_timestamp,
                count: pair_entry.count,
            };
            write_prefixed_wal_frame(&mut writer, &mut frame_buf, temp_path, &record)?;
        }
    }

    for (app_id, word_map) in &model.app_affinity {
        synthetic.clear();
        synthetic.push_str(WAL_APP_PREFIX);
        synthetic.push_str(app_id);
        for (word, entry) in word_map {
            let record = super::frame::WalFrameRecord {
                text: word,
                pinyin: &synthetic,
                timestamp: entry.last_used_timestamp,
                count: entry.count,
            };
            write_prefixed_wal_frame(&mut writer, &mut frame_buf, temp_path, &record)?;
        }
    }

    for (reading, word_map) in &model.negative_feedback {
        synthetic.clear();
        synthetic.push_str(WAL_NEG_PREFIX);
        synthetic.push_str(reading);
        for (rejected, entry) in word_map {
            let record = super::frame::WalFrameRecord {
                text: rejected,
                pinyin: &synthetic,
                timestamp: entry.last_used_timestamp,
                count: entry.count,
            };
            write_prefixed_wal_frame(&mut writer, &mut frame_buf, temp_path, &record)?;
        }
    }

    writer
        .flush()
        .map_err(|e| DictError::UserDictPersistFailed {
            path: temp_path.to_path_buf(),
            source: e,
        })?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|e| DictError::UserDictPersistFailed {
            path: temp_path.to_path_buf(),
            source: e,
        })
}

/// 将带合成前缀的 WAL 帧编码并写入压缩临时文件
fn write_prefixed_wal_frame(
    writer: &mut impl Write,
    frame_buf: &mut Vec<u8>,
    temp_path: &Path,
    record: &super::frame::WalFrameRecord<'_>,
) -> Result<(), DictError> {
    if !super::UserAdaptiveWal::serialize_wal_frame_into(frame_buf, record) {
        return Ok(());
    }
    writer
        .write_all(frame_buf)
        .map_err(|e| DictError::UserDictPersistFailed {
            path: temp_path.to_path_buf(),
            source: e,
        })
}

/// 以截断写入模式打开 WAL 临时文件（属主读写权限，杜绝临时文件被他人读取）
fn open_wal_temp_file(temp_path: &Path) -> Result<File, DictError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);

    options
        .open(temp_path)
        .map_err(|e| DictError::UserDictPersistFailed {
            path: temp_path.to_path_buf(),
            source: e,
        })
}

/// 在已持有排他锁的上下文中执行核心 WAL 压缩落盘与原子重命名
pub(crate) fn compact_model_internal<F: Fn()>(
    model: &UserAdaptiveModel,
    path_ref: &Path,
    mark_compact_fn: F,
) -> Result<(), DictError> {
    if let Some(parent) = path_ref.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let pid = std::process::id();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_stem = path_ref
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wal");
    let temp_file_name = format!("{}.{}.{}.tmp", file_stem, pid, timestamp);
    let temp_path = path_ref.with_file_name(temp_file_name);

    let mut guard = TempFileGuard(&temp_path, false);

    write_compact_model_to_temp(model, &temp_path)?;

    // 在原子重命名前即刻激活内部归并标记，防止内核派发重命名/删除事件与落盘标记产生竞态
    mark_compact_fn();

    std::fs::rename(&temp_path, path_ref).map_err(|e| DictError::UserDictPersistFailed {
        path: PathBuf::from(path_ref),
        source: e,
    })?;

    // 成功完成原子重命名后解除守卫删除并刷新内部落盘完成时间戳
    guard.1 = true;
    mark_compact_fn();

    Ok(())
}
