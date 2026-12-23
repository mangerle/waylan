//! 语音输入生命周期会话控制器
//!
//! # 设计原理
//! - **实现初衷**：统一纳管音频捕获流、端点静音检测、Unicode 波形生成与识别引擎管道。
//! - **核心优势**：神经网络模型（Paraformer 与 Silero VAD）在后台专用工作线程常驻复用，避免每次录音重复加载
//!   高达 200MB 的模型权重文件；消除近 1 秒的冷启动延迟，实现快捷键按下后 0 延迟秒开录音与识别。
//! - **代价与局限**：后台常驻线程需通过命令通道安全纳管状态流转，并在 Drop 时平滑停机。

mod commit;
mod model_cache;
mod pipeline;
mod types;
mod worker_loop;

pub use types::{VoiceCaptureMode, VoiceEvent, VoiceSessionOptions};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use log::warn;

use self::types::{WorkerCommand, clear_session_if_matches};
use self::worker_loop::run_worker_main;

use crate::error::VoiceError;

/// 语音会话状态纳管器（长生命周期常驻控制器）
pub struct VoiceSessionController {
    /// 当前活跃会话代数 ID（0 表示空闲，非 0 为正在运行或交接中的会话编号，防跨会话状态覆盖）
    active_session_id: Arc<AtomicU64>,
    /// 下一个分配的单调递增会话编号（始终 >= 1）
    next_session_id: u64,
    /// 常驻工作线程停机请求标志（跨线程可靠传递销毁意图）
    shutdown_requested: Arc<AtomicBool>,
    /// 命令发送端
    cmd_tx: SyncSender<WorkerCommand>,
    /// 后台常驻工作线程句柄
    worker_handle: Option<JoinHandle<()>>,
}

impl Default for VoiceSessionController {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceSessionController {
    /// 尝试创建会话控制器并拉起常驻工作线程
    ///
    /// # Errors
    /// 当系统底层线程资源耗尽或创建工作线程失败时返回错误。
    pub fn try_new() -> Result<Self, VoiceError> {
        let active_session_id = Arc::new(AtomicU64::new(0));
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = sync_channel::<WorkerCommand>(16);

        let active_clone = Arc::clone(&active_session_id);
        let shutdown_clone = Arc::clone(&shutdown_requested);
        let handle = thread::Builder::new()
            .name("waylan-voice-worker".to_string())
            .spawn(move || {
                run_worker_main(cmd_rx, active_clone, shutdown_clone);
            })
            .map_err(|e| VoiceError::WorkerThreadSpawnFailed {
                message: e.to_string(),
            })?;

        Ok(Self {
            active_session_id,
            next_session_id: 1,
            shutdown_requested,
            cmd_tx,
            worker_handle: Some(handle),
        })
    }

    /// 创建会话控制器并拉起常驻工作线程
    ///
    /// # 容错降级
    /// 若系统资源紧张导致后台工作线程派生失败，记录错误日志并安全降级为禁用语音功能，
    /// 保证输入法核心守护进程不会意外崩溃。
    pub fn new() -> Self {
        Self::try_new().unwrap_or_else(Self::without_worker)
    }

    /// 构造未拉起后台工作线程的语音控制器（线程资源耗尽时的安全降级形态）
    ///
    /// # 设计原理
    /// - **实现初衷**：语音属于可选增强能力，线程派生失败绝不可拖垮输入法主进程，
    ///   必须降级为一个"永不可用"的控制器实例而非返回 `Option` 让每个调用点各自判空。
    /// - **核心优势**：`shutdown_requested` 预置为 true 且 `worker_handle` 为空，
    ///   使所有录音与查询入口在既有守卫下自然短路，无需额外分支。
    /// - **代价与局限**：保留一个仅用于类型一致的命令发送端，其后续发送会被立即丢弃。
    fn without_worker(err: VoiceError) -> Self {
        log::error!(
            "[微澜语音] 创建后台常驻语音工作线程失败，已安全降级为禁用语音功能: {}",
            err
        );
        let (cmd_tx, _cmd_rx) = sync_channel::<WorkerCommand>(1);
        Self {
            active_session_id: Arc::new(AtomicU64::new(0)),
            next_session_id: 1,
            shutdown_requested: Arc::new(AtomicBool::new(true)),
            cmd_tx,
            worker_handle: None,
        }
    }

    /// 当前是否正处于录音识别中
    pub fn is_recording(&self) -> bool {
        self.worker_handle.is_some() && self.active_session_id.load(Ordering::Acquire) != 0
    }

    /// 启动语音录制与识别会话
    ///
    /// # 参数
    /// - `options`: 会话配置参数；
    /// - `event_tx`: 向输入法核心发送事件的有界通道。
    pub fn start(
        &mut self,
        options: VoiceSessionOptions,
        event_tx: SyncSender<VoiceEvent>,
    ) -> Result<(), VoiceError> {
        if self.worker_handle.is_none() {
            return Err(VoiceError::WorkerThreadSpawnFailed {
                message: "语音后台工作线程未就绪（已被安全降级禁用）".to_string(),
            });
        }
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(VoiceError::WorkerThreadSpawnFailed {
                message: "语音后台工作线程正在退出，无法开始新的录音".to_string(),
            });
        }

        let session_id = self.next_session_id;
        if self
            .active_session_id
            .compare_exchange(0, session_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("[语音会话] 录音已在进行中，忽略重复启动请求");
            return Ok(());
        }
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);

        if let Err(e) = self.cmd_tx.try_send(WorkerCommand::Start {
            session_id,
            options: Box::new(options),
            event_tx,
        }) {
            clear_session_if_matches(&self.active_session_id, session_id);
            return Err(VoiceError::StreamStartFailed {
                message: format!("向语音工作线程发送启动指令失败: {}", e),
            });
        }

        Ok(())
    }

    /// 停止录音并请求最终提交识别结果
    pub fn stop_and_commit(&mut self) {
        if self.worker_handle.is_none() {
            return;
        }
        let session_id = self.active_session_id.load(Ordering::Acquire);
        if session_id == 0 {
            return;
        }
        // 使用非阻塞 try_send 防止工作线程加载模型或网络请求期间卡死输入法事件主循环
        match self
            .cmd_tx
            .try_send(WorkerCommand::StopAndCommit { session_id })
        {
            Ok(()) => clear_session_if_matches(&self.active_session_id, session_id),
            Err(e) => warn!("[语音会话] 发送停止并提交指令失败: {}", e),
        }
    }

    /// 取消当前录音并丢弃未完成的识别
    pub fn cancel(&mut self) {
        if self.worker_handle.is_none() {
            return;
        }
        let session_id = self.active_session_id.load(Ordering::Acquire);
        if session_id == 0 {
            return;
        }
        match self.cmd_tx.try_send(WorkerCommand::Cancel { session_id }) {
            Ok(()) => clear_session_if_matches(&self.active_session_id, session_id),
            Err(e) => warn!("[语音会话] 发送取消指令失败: {}", e),
        }
    }

    /// 卸载并释放常驻工作线程中已加载的全部模型权重，归还系统内存
    pub fn unload_models(&self) {
        if self.worker_handle.is_some() {
            let _ = self.cmd_tx.try_send(WorkerCommand::UnloadModels);
        }
    }

    /// 静默异步预热当前配置对应的语音识别与 VAD 模型（非阻塞）
    pub fn prewarm(&self, options: VoiceSessionOptions) {
        if self.worker_handle.is_some()
            && !self.shutdown_requested.load(Ordering::Acquire)
            && self.active_session_id.load(Ordering::Acquire) == 0
        {
            let _ = self.cmd_tx.try_send(WorkerCommand::Prewarm {
                options: Box::new(options),
            });
        }
    }

    /// 请求平滑终止后台常驻语音工作线程并等待线程资源完全回收（具备幂等性）
    ///
    /// # 设计原理
    /// - **实现初衷**：防止控制器析构时常驻工作线程沦为脱缰孤儿任务（Orphan Task）。
    /// - **核心优势**：先通过非阻塞 `try_send` 派发 `Shutdown` 指令（杜绝通道积压导致的析构死锁），
    ///   随后主动等待线程句柄 `join()` 彻底析构，确保 RAII 确定性资源释放与 Panic 感知。
    pub fn shutdown(&mut self) {
        self.active_session_id.store(0, Ordering::Release);
        self.shutdown_requested.store(true, Ordering::Release);
        if let Some(handle) = self.worker_handle.take() {
            // 命令通道可能已满，不能依赖 try_send 一定能送达；
            // 工作线程会周期性检查 shutdown_requested 原子标志，确保 join 不会长期阻塞。
            let _ = self.cmd_tx.try_send(WorkerCommand::Shutdown);
            if let Err(e) = handle.join() {
                log::error!("[微澜语音] 后台常驻语音工作线程析构异常 (Panic): {:?}", e);
            } else {
                log::info!("[微澜语音] 后台常驻语音工作线程已确定性平滑退出并完成资源回收");
            }
        }
    }
}

impl Drop for VoiceSessionController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests;
