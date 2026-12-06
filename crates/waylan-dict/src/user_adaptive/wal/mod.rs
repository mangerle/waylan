//! 用户词库预写日志（WAL）持久化模块
//!
//! # 架构优势
//! 1. 采用追加写（Append-Only），每次选词仅产生数十字节文件尾部写入，耗时控制在微秒级；
//! 2. 彻底根除每次选词保存全量序列化造成的磁盘 I/O 停顿；
//! 3. 管理常驻文件追加写入句柄，消除高频选词时的重复 open/close 系统调用开销；
//! 4. 彻底解耦领域纯内存模型与底层物理文件描述符的生命周期管理。

pub mod appender;
pub mod compactor;
pub mod constants;
pub mod frame;
mod handle;
pub mod lock;
pub mod replay;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

use crate::error::DictError;
use crate::user_adaptive::UserAdaptiveModel;
use handle::OpenedWalFile;
use lock::ProcessFileLock;
pub use lock::{WalLockProvider, register_wal_lock_provider};

pub use appender::{SyncWalAppender, WalAppender};
pub use compactor::compact_model;
pub use constants::{
    WAL_APP_PREFIX, WAL_CHECKSUM_SEED, WAL_FORGET_PREFIX, WAL_MAGIC, WAL_MAGIC_V1, WAL_NEG_PREFIX,
    WAL_PAIR_PREFIX,
};
use frame::serialize_wal_frame;
pub use frame::{
    UserDictAppAffinityParams, UserDictAppendParams, UserDictForgetParams,
    UserDictNegativeFeedbackParams, UserDictPairParams,
};
pub use replay::load_or_replay;

/// 带前缀控制帧追加参数对象
pub struct WalPrefixedFrameParams<'a> {
    /// WAL 文件路径
    pub path: &'a Path,
    /// 控制帧前缀（如 `WAL_APP_PREFIX`、`WAL_NEG_PREFIX`）
    pub prefix: &'a str,
    /// 关联主键（应用 ID 或读音串）
    pub key: &'a str,
    /// 目标词条文本
    pub text: &'a str,
    /// 记录时间戳（秒级 UNIX 时间）
    pub timestamp: u64,
}

/// 用户词库预写日志（WAL）与磁盘文件持久化管理器
#[derive(Debug)]
pub struct UserAdaptiveWal {
    /// 常驻保持的 WAL 日志追加写入文件句柄（消除每次选词时的重复 open/fstat/close 系统调用）
    wal_file: Mutex<Option<OpenedWalFile>>,
    /// 运行期向 WAL 追加记录的计数器（用于触发周期性自动压缩）
    wal_append_counter: usize,
    /// 触发自动压缩的追加条数阈值（默认为 1000 条）
    compact_threshold: usize,
    /// 最近一次内部 WAL 归并压缩落盘完成的时间戳（毫秒级 UNIX 时间）
    last_compact_ms: Arc<AtomicU64>,
}

impl Default for UserAdaptiveWal {
    fn default() -> Self {
        Self::new()
    }
}

impl UserAdaptiveWal {
    /// 默认运行时触发自动压缩的追加阈值
    pub const DEFAULT_COMPACT_THRESHOLD: usize = 1000;

    /// 创建新的 WAL 持久化管理器
    pub fn new() -> Self {
        Self {
            wal_file: Mutex::new(None),
            wal_append_counter: 0,
            compact_threshold: Self::DEFAULT_COMPACT_THRESHOLD,
            last_compact_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 获取当前管理器绑定的归并落盘时间戳共享原子句柄
    pub fn last_compact_time(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.last_compact_ms)
    }

    /// 查询当前是否处于刚刚完成 WAL 归并落盘的防重保护窗口内（毫秒）
    pub fn is_recent_compact(&self, window_ms: u64) -> bool {
        let last = self.last_compact_ms.load(Ordering::Acquire);
        if last == 0 {
            return false;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        now.saturating_sub(last) <= window_ms
    }

    /// 标记当前完成内部 WAL 归并压缩落盘
    pub fn mark_internal_compact(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.last_compact_ms.store(now, Ordering::Release);
    }

    /// 设置运行期触发自动压缩的 WAL 追加流水阈值
    pub fn set_compact_threshold(&mut self, threshold: usize) {
        self.compact_threshold = threshold;
    }

    /// 获取当前未压缩的 WAL 追加流水计数值
    pub fn wal_append_counter(&self) -> usize {
        self.wal_append_counter
    }

    /// 重置 WAL 追加流水计数值
    pub fn reset_append_counter(&mut self) {
        self.wal_append_counter = 0;
    }

    /// 原地编码单条用户上屏 WAL 帧二进制数据包写入复用的缓冲区（供追加与压缩模块共用）
    pub(super) fn serialize_wal_frame_into(
        buf: &mut Vec<u8>,
        record: &frame::WalFrameRecord<'_>,
    ) -> bool {
        frame::serialize_wal_frame_into(buf, record)
    }

    /// 将已序列化的 WAL 帧在跨进程排他锁保护下追加写入磁盘
    fn write_frame_locked(
        &mut self,
        model: Option<&mut UserAdaptiveModel>,
        path_ref: &Path,
        frame_buf: &[u8],
    ) -> Result<(), DictError> {
        let _process_lock = ProcessFileLock::acquire_exclusive(path_ref).map_err(|e| {
            DictError::UserDictPersistFailed {
                path: PathBuf::from(path_ref),
                source: e,
            }
        })?;

        self.ensure_wal_file_opened(model, path_ref)?;

        let mut guard = self.wal_file.lock();
        if let Some(ref mut opened) = *guard {
            opened
                .file
                .write_all(frame_buf)
                .map_err(|e| DictError::UserDictPersistFailed {
                    path: PathBuf::from(path_ref),
                    source: e,
                })?;
        }
        drop(guard);

        self.wal_append_counter = self.wal_append_counter.saturating_add(1);
        Ok(())
    }

    /// 仅向磁盘追加单条上屏记录帧（不修改内存模型，供异步后台写入器调用）
    pub fn append_frame_only(
        &mut self,
        params: &UserDictAppendParams<'_>,
    ) -> Result<(), DictError> {
        let Some(frame_buf) = serialize_wal_frame(params.text, params.pinyin, params.timestamp, 1)
        else {
            return Ok(());
        };
        self.write_frame_locked(None, params.path, &frame_buf)
    }

    /// 仅向磁盘追加单条词对搭配帧（不修改内存模型，供异步后台写入器调用）
    pub fn append_pair_frame_only(
        &mut self,
        params: &UserDictPairParams<'_>,
    ) -> Result<(), DictError> {
        if params.prev.is_empty() || params.curr.is_empty() {
            return Ok(());
        }
        let encoded_prev = format!("{WAL_PAIR_PREFIX}{}", params.prev);
        let Some(frame_buf) = serialize_wal_frame(params.curr, &encoded_prev, params.timestamp, 1)
        else {
            return Ok(());
        };
        self.write_frame_locked(None, params.path, &frame_buf)
    }

    /// 仅向磁盘追加单条精准忘词帧（不修改内存模型，供异步后台写入器调用）
    pub fn append_forget_frame_only(
        &mut self,
        params: &UserDictForgetParams<'_>,
    ) -> Result<(), DictError> {
        if params.text.is_empty() {
            return Ok(());
        }
        let encoded_py = match params.pinyin {
            Some(py) => format!("{WAL_FORGET_PREFIX}{py}"),
            None => WAL_FORGET_PREFIX.to_string(),
        };
        if let Some(frame_buf) = serialize_wal_frame(params.text, &encoded_py, params.timestamp, 0)
        {
            self.write_frame_locked(None, params.path, &frame_buf)?;
        }
        Ok(())
    }

    /// 仅向磁盘追加单条带前缀的控制帧（供异步后台写入器调用）
    pub fn append_prefixed_frame_only(
        &mut self,
        params: &WalPrefixedFrameParams<'_>,
    ) -> Result<(), DictError> {
        let Some(norm_key) =
            (!params.key.is_empty() && !params.text.is_empty()).then_some(params.key)
        else {
            return Ok(());
        };
        let encoded = format!("{}{norm_key}", params.prefix);
        let Some(frame_buf) = serialize_wal_frame(params.text, &encoded, params.timestamp, 1)
        else {
            return Ok(());
        };
        self.write_frame_locked(None, params.path, &frame_buf)
    }

    /// 追加单条用户上屏记录到 WAL 中，并同步更新传入的内存领域模型
    pub fn append(
        &mut self,
        model: &mut UserAdaptiveModel,
        params: &UserDictAppendParams<'_>,
    ) -> Result<(), DictError> {
        let Some(frame_buf) = serialize_wal_frame(params.text, params.pinyin, params.timestamp, 1)
        else {
            return Ok(());
        };

        self.write_frame_locked(Some(model), params.path, &frame_buf)?;
        model.record_commit(params.text, params.pinyin, params.timestamp);
        Ok(())
    }

    /// 追加单条用户词对搭配记录到 WAL 中，并同步更新传入的内存领域模型
    pub fn append_pair(
        &mut self,
        model: &mut UserAdaptiveModel,
        params: &UserDictPairParams<'_>,
    ) -> Result<(), DictError> {
        if params.prev.is_empty() || params.curr.is_empty() {
            return Ok(());
        }
        let encoded_prev = format!("{WAL_PAIR_PREFIX}{}", params.prev);
        let Some(frame_buf) = serialize_wal_frame(params.curr, &encoded_prev, params.timestamp, 1)
        else {
            return Ok(());
        };
        self.write_frame_locked(Some(model), params.path, &frame_buf)?;
        model.record_pair(params.prev, params.curr, params.timestamp);
        Ok(())
    }

    /// 追加单条精准忘词记录到 WAL 中，并同步从内存领域模型中擦除该词及其关联搭配
    pub fn append_forget(
        &mut self,
        model: &mut UserAdaptiveModel,
        params: &UserDictForgetParams<'_>,
    ) -> Result<bool, DictError> {
        if params.text.is_empty() {
            return Ok(false);
        }
        let encoded_py = match params.pinyin {
            Some(py) => format!("{WAL_FORGET_PREFIX}{py}"),
            None => WAL_FORGET_PREFIX.to_string(),
        };
        if let Some(frame_buf) = serialize_wal_frame(params.text, &encoded_py, params.timestamp, 0)
        {
            self.write_frame_locked(Some(model), params.path, &frame_buf)?;
        }
        Ok(model.forget_word(params.text, params.pinyin))
    }

    /// 检查并在达到压缩阈值时执行 WAL 文件的原子压缩归并 (Compaction)
    pub fn maybe_compact<P: AsRef<Path>>(
        &mut self,
        model: &UserAdaptiveModel,
        path: P,
    ) -> Result<bool, DictError> {
        if self.wal_append_counter >= self.compact_threshold {
            self.compact(model, path)?;
            self.wal_append_counter = 0;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 从 WAL 日志文件中重放还原用户词库模型，向下兼容旧版全量文件与旧版 V1 WAL
    pub fn load_or_replay<P: AsRef<Path>>(path: P) -> Result<UserAdaptiveModel, DictError> {
        replay::load_or_replay(path)
    }

    /// 对 WAL 文件执行压缩归并快照，清除冗余流水记录
    pub fn compact<P: AsRef<Path>>(
        &self,
        model: &UserAdaptiveModel,
        path: P,
    ) -> Result<(), DictError> {
        let path_ref = path.as_ref();
        // 压缩前主动释放常驻写入句柄，避免占用文件妨碍原子 rename
        *self.wal_file.lock() = None;

        compactor::compact_model_with_callback(model, path_ref, || {
            self.mark_internal_compact();
        })
    }

    /// 针对任意 UserAdaptiveModel 实例执行单次 WAL 归并压缩（无常驻句柄依赖）
    pub fn compact_model<P: AsRef<Path>>(
        model: &UserAdaptiveModel,
        path: P,
    ) -> Result<(), DictError> {
        compactor::compact_model(model, path)
    }
}
