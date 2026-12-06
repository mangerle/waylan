//! 用户词库预写日志（WAL）持久化调度抽象接口
//!
//! # 设计原理
//! - **实现初衷**：将纯算法库 `waylan-algo` 与具体的后台线程调度 (`std::thread::spawn`) 解耦。
//! - **核心优势**：算法核心默认提供零线程开销的同步 WAL 追加器 [`SyncWalAppender`]；
//!   中枢运行时 `waylan-engine` 可在装配引擎时注入基于后台线程的异步写入器 [`AsyncWalWriter`]，
//!   使算法包保持纯净无线程依赖。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use log::warn;
use parking_lot::Mutex;

use crate::error::DictError;
use crate::user_adaptive::UserAdaptiveModel;
use crate::user_adaptive::wal::{
    UserAdaptiveWal, UserDictAppendParams, UserDictForgetParams, UserDictPairParams,
    WAL_APP_PREFIX, WAL_NEG_PREFIX,
};

/// 用户词库预写日志持久化写入器抽象特型
pub trait WalAppender: Send + Sync + std::fmt::Debug {
    /// 投递单条选词上屏记录
    fn send_append(&self, path: &Path, text: &str, pinyin: &str, timestamp: u64);

    /// 投递单条词对搭配记录
    fn send_append_pair(&self, path: &Path, prev: &str, curr: &str, timestamp: u64);

    /// 投递单条忘词记录
    fn send_append_forget(&self, path: &Path, text: &str, pinyin: Option<&str>, timestamp: u64);

    /// 投递单条宿主应用词频亲和度记录
    fn send_append_app_affinity(&self, path: &Path, app_id: &str, text: &str, timestamp: u64);

    /// 投递单条退格负反馈记录
    fn send_append_negative_feedback(
        &self,
        path: &Path,
        reading: &str,
        rejected: &str,
        timestamp: u64,
    );

    /// 检查是否达到压缩阈值并按需执行归并
    fn maybe_compact(&self, path: &Path, model: &UserAdaptiveModel) -> bool;

    /// 同步执行归并压缩并等待在途写入完成
    ///
    /// # Errors
    /// 当底层磁盘归并压缩或刷盘失败时返回 [`DictError`]。
    fn compact_sync(&self, path: &Path, model: &UserAdaptiveModel) -> Result<(), DictError>;

    /// 获取最近一次内部 WAL 归并落盘时间戳共享原子句柄
    fn last_compact_time(&self) -> Arc<AtomicU64>;

    /// 判断磁盘上的 WAL 文件是否与当前持有的常驻句柄指向同一文件
    fn is_same_wal_file(&self, path: &Path) -> bool;
}

/// 纯同步用户词库 WAL 追加器（无后台线程，供纯算法库默认状态与单元测试使用）
#[derive(Debug, Default)]
pub struct SyncWalAppender {
    wal: Mutex<UserAdaptiveWal>,
}

impl SyncWalAppender {
    /// 创建纯同步 WAL 追加器
    pub fn new() -> Self {
        Self {
            wal: Mutex::new(UserAdaptiveWal::new()),
        }
    }
}

impl WalAppender for SyncWalAppender {
    fn send_append(&self, path: &Path, text: &str, pinyin: &str, timestamp: u64) {
        if let Err(e) = self.wal.lock().append_frame_only(&UserDictAppendParams {
            path,
            text,
            pinyin,
            timestamp,
        }) {
            warn!("[用户词库 WAL] 同步追加上屏记录失败: {}", e);
        }
    }

    fn send_append_pair(&self, path: &Path, prev: &str, curr: &str, timestamp: u64) {
        if let Err(e) = self.wal.lock().append_pair_frame_only(&UserDictPairParams {
            path,
            prev,
            curr,
            timestamp,
        }) {
            warn!("[用户词库 WAL] 同步追加词对记录失败: {}", e);
        }
    }

    fn send_append_forget(&self, path: &Path, text: &str, pinyin: Option<&str>, timestamp: u64) {
        if let Err(e) = self
            .wal
            .lock()
            .append_forget_frame_only(&UserDictForgetParams {
                path,
                text,
                pinyin,
                timestamp,
            })
        {
            warn!("[用户词库 WAL] 同步追加忘词记录失败: {}", e);
        }
    }

    fn send_append_app_affinity(&self, path: &Path, app_id: &str, text: &str, timestamp: u64) {
        let params = super::WalPrefixedFrameParams {
            path,
            prefix: WAL_APP_PREFIX,
            key: app_id,
            text,
            timestamp,
        };
        if let Err(e) = self.wal.lock().append_prefixed_frame_only(&params) {
            warn!("[用户词库 WAL] 同步追加应用亲和度记录失败: {}", e);
        }
    }

    fn send_append_negative_feedback(
        &self,
        path: &Path,
        reading: &str,
        rejected: &str,
        timestamp: u64,
    ) {
        let params = super::WalPrefixedFrameParams {
            path,
            prefix: WAL_NEG_PREFIX,
            key: reading,
            text: rejected,
            timestamp,
        };
        if let Err(e) = self.wal.lock().append_prefixed_frame_only(&params) {
            warn!("[用户词库 WAL] 同步追加退格负反馈记录失败: {}", e);
        }
    }

    fn maybe_compact(&self, path: &Path, model: &UserAdaptiveModel) -> bool {
        match self.wal.lock().maybe_compact(model, path) {
            Ok(compacted) => compacted,
            Err(e) => {
                warn!("[用户词库 WAL] 同步自动归并失败: {}", e);
                false
            }
        }
    }

    fn compact_sync(&self, path: &Path, model: &UserAdaptiveModel) -> Result<(), DictError> {
        let mut wal = self.wal.lock();
        let res = wal.compact(model, path);
        if res.is_ok() {
            wal.reset_append_counter();
        }
        res
    }

    fn last_compact_time(&self) -> Arc<AtomicU64> {
        self.wal.lock().last_compact_time()
    }

    fn is_same_wal_file(&self, path: &Path) -> bool {
        self.wal.lock().is_same_wal_file(path)
    }
}
