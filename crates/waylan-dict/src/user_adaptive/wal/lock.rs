//! WAL 跨进程文件锁抽象契约
//!
//! # 设计原理
//! - **实现初衷**：将具体操作系统的内核级文件锁（`flock`）原语从纯算法库 `waylan-algo` 剥离到 `waylan-sys`，
//!   避免纯算法包直接耦合 `rustix` 系统调用。
//! - **核心优势**：算法包通过 [`WalLockProvider`] 特型保持平台无关，上层运行时在初始化时注入真实系统锁即可。

use std::path::Path;
use std::sync::OnceLock;

/// 跨进程文件锁提供者特型（由上层运行时注入具体 OS 实现）
pub trait WalLockProvider: Send + Sync {
    /// 获取跨进程排他锁（写锁）
    fn acquire_exclusive(&self, path: &Path) -> std::io::Result<Box<dyn Send>>;
    /// 获取跨进程共享锁（读锁）
    fn acquire_shared(&self, path: &Path) -> std::io::Result<Box<dyn Send>>;
}

static WAL_LOCK_PROVIDER: OnceLock<&'static dyn WalLockProvider> = OnceLock::new();

/// 注册全局 WAL 跨进程文件锁提供者（幂等，仅首次注册生效）
pub fn register_wal_lock_provider(provider: &'static dyn WalLockProvider) {
    let _ = WAL_LOCK_PROVIDER.set(provider);
}

/// 跨进程文件锁 RAII 守卫抽象
pub(crate) struct ProcessFileLock {
    _guard: Option<Box<dyn Send>>,
}

impl ProcessFileLock {
    /// 获取跨进程排他锁（若未注入系统锁提供者，则降级为单进程内存安全放行）
    pub(crate) fn acquire_exclusive(path: &Path) -> std::io::Result<Self> {
        let guard = match WAL_LOCK_PROVIDER.get() {
            Some(provider) => Some(provider.acquire_exclusive(path)?),
            None => None,
        };
        Ok(Self { _guard: guard })
    }

    /// 获取跨进程共享锁（若未注入系统锁提供者，则降级为单进程放行）
    pub(crate) fn acquire_shared(path: &Path) -> std::io::Result<Self> {
        let guard = match WAL_LOCK_PROVIDER.get() {
            Some(provider) => Some(provider.acquire_shared(path)?),
            None => None,
        };
        Ok(Self { _guard: guard })
    }
}
