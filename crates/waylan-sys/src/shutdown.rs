//! 跨线程优雅停机、唤醒与平滑重启协调原语
//!
//! # 设计原理
//! - **实现初衷**：`waylan-daemon` 与 `waylan-ibus` 此前各自维护了一套几乎完全一致的
//!   `exit_requested + LoopWakeup + restart_hook` 协调器，导致适配层不得不手动拆装。
//!   将其下沉至基础平台库 `waylan-sys`，作为全工程唯一的跨线程停机信号原语。
//! - **核心优势**：轻量化可克隆句柄，将原子标志置位与 `eventfd` 脉冲唤醒绑定为原子语义，
//!   彻底消除挂起在 `poll`/`epoll` 上的事件循环遗漏唤醒导致退场卡顿的问题。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::LoopWakeup;

/// 跨线程停机与事件循环唤醒协调原语
#[derive(Clone, Default)]
pub struct ShutdownSignal {
    exit_requested: Arc<AtomicBool>,
    loop_wakeup: Option<LoopWakeup>,
    restart_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ShutdownSignal {
    /// 创建新的停机与唤醒协调原语
    pub fn new(
        exit_requested: Arc<AtomicBool>,
        loop_wakeup: Option<LoopWakeup>,
        restart_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            exit_requested,
            loop_wakeup,
            restart_hook,
        }
    }

    /// 查询当前是否处于退出或停机流程
    #[inline]
    pub fn is_shutting_down(&self) -> bool {
        self.exit_requested.load(Ordering::Acquire)
    }

    /// 请求优雅退出并立即唤醒事件循环
    pub fn request_shutdown(&self) {
        self.exit_requested.store(true, Ordering::Release);
        self.wake();
    }

    /// 触发平滑自重启（若宿主环境注册了重启钩子，否则回退为优雅退出）
    pub fn trigger_graceful_restart(&self) {
        if let Some(ref hook) = self.restart_hook {
            hook();
        } else {
            self.request_shutdown();
        }
    }

    /// 向事件循环发送唤醒脉冲
    pub fn wake(&self) {
        if let Some(ref wakeup) = self.loop_wakeup {
            wakeup.wake();
        }
    }

    /// 获取底层唤醒器引用
    pub fn loop_wakeup(&self) -> Option<&LoopWakeup> {
        self.loop_wakeup.as_ref()
    }

    /// 获取退出状态标志的共享原子引用
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.exit_requested)
    }
}
