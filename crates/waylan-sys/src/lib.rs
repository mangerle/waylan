//! 微澜 (WayLan) 平台操作系统底层原语抽象模块
//!
//! # 设计原理
//! - **实现初衷**：将对特定操作系统底层原语（如 Linux inotify 文件变动监听、eventfd 跨线程事件循环唤醒）
//!   从纯粹的领域核心库 `waylan-core` 中彻底剥离解耦。
//! - **核心优势**：
//!   1. 纯粹性：保持 `waylan-core` 纯纯粹粹的领域数据模型与配置定义，零底层平台库依赖；
//!   2. 隔离性：将系统调用错误、文件描述符生命周期与平台原生能力内聚在此模块中；
//!   3. 可移植性：为未来适配多平台操作系统原语提供明确的抽象隔离边界。
//! - **代价与局限**：当前实现聚焦于现代 Linux 内核提供的系统原语。

pub mod assets;
pub mod desktop;
pub mod fs_guard;
pub mod fs_watcher;
pub mod lock;
pub mod loop_wakeup;
pub mod process;
pub mod shutdown;

pub use assets::{detect_default_assets_path, resolve_icon_path_or_name};
pub use fs_guard::{FileSizeGuardError, ensure_file_within_limit};
pub use fs_watcher::{
    DirEventFilter, FileSignature, InotifyWatcher, ReadFlags,
    check_reload_requested_or_files_changed, check_watched_paths_changed,
    compute_initial_signature, create_timed_file_event_filter, init_session_inotify_watcher,
    init_session_inotify_watcher_with_filter,
};
pub use lock::{
    ProcessFileLock, SingleInstanceLock, try_acquire_lock_at_path, try_acquire_user_runtime_lock,
};
pub use loop_wakeup::LoopWakeup;
pub use process::{
    DEFAULT_COMMAND_TIMEOUT, run_command_with_timeout, safe_gsettings_get, safe_gsettings_set,
    safe_gsettings_set_async, spawn_command_detached,
};
pub use shutdown::ShutdownSignal;

/// 读取非空环境变量（自动过滤空白字符串与未设置变量）
#[must_use]
pub fn env_var_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}
