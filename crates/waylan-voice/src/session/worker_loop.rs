//! 语音后台常驻工作线程主循环与事件驱动
//!
//! # 设计原理
//! - **实现初衷**：将常驻工作线程的命令监听、空闲超时回收与录音会话拉起逻辑从控制器门面中剥离。
//! - **核心优势**：职责单一（SRP），主会话控制器仅负责线程句柄纳管与对外 API，
//!   后台常驻循环独立负责模型复用与音频采集管道生命周期。
//! - **代价与局限**：线程间交互依赖强类型有界通道，需显式传递原子标志与接收端。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::{Duration, Instant};

use log::{info, warn};

use super::model_cache::{
    ModelPrepareState, WorkerModelCache, check_idle_timeout_and_calculate_deadline,
};
use super::pipeline::active_recording_loop;
use super::types::{
    ActiveRecordingContext, VoiceEvent, VoiceSessionOptions, WorkerCommand,
    clear_session_if_matches, send_critical_event,
};
use crate::capture::AudioCapture;
use crate::vad::WaveformVisualizer;

/// 空闲等待期间检查停机标志的最大间隔
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// 后台模型预热加载期间轮询收割的步长
const PREWARM_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// 语音后台常驻工作循环持久状态
struct VoiceWorkerLoopState<'a> {
    cache: &'a mut WorkerModelCache,
    visualizer: &'a mut WaveformVisualizer,
    cmd_rx: &'a Receiver<WorkerCommand>,
    active_session_id: &'a Arc<AtomicU64>,
    shutdown_requested: &'a Arc<AtomicBool>,
}

/// 等待控制命令的接收结果
enum WorkerCommandWait {
    /// 收到新的控制命令，附带刷新后的最近活动时间戳
    Received(WorkerCommand, Instant),
    /// 等待超时，应继续下一轮轮询
    TimedOut,
    /// 命令通道已断开，应退出常驻工作线程
    Disconnected,
}

/// 等待下一条控制命令，并按空闲超时策略决定轮询截止时间
fn wait_for_worker_command(
    cmd_rx: &Receiver<WorkerCommand>,
    cache: &mut WorkerModelCache,
    last_activity_time: Instant,
) -> WorkerCommandWait {
    let idle_timeout = check_idle_timeout_and_calculate_deadline(cache, last_activity_time);
    let max_interval = if cache.has_pending_load() {
        PREWARM_POLL_INTERVAL
    } else {
        SHUTDOWN_POLL_INTERVAL
    };
    let timeout = idle_timeout.min(max_interval);
    match cmd_rx.recv_timeout(timeout) {
        Ok(cmd) => WorkerCommandWait::Received(cmd, Instant::now()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => WorkerCommandWait::TimedOut,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => WorkerCommandWait::Disconnected,
    }
}

/// 分发常驻工作线程收到的控制命令，返回是否应退出常驻工作线程
fn dispatch_worker_command(cmd: WorkerCommand, state: &mut VoiceWorkerLoopState<'_>) -> bool {
    match cmd {
        WorkerCommand::Start {
            session_id,
            options,
            event_tx,
        } => {
            if handle_start_command(state, session_id, *options, event_tx) {
                info!("[语音会话] 录音过程中收到销毁指令，后台常驻语音工作线程平滑退出");
                true
            } else {
                false
            }
        }
        WorkerCommand::StopAndCommit { session_id } | WorkerCommand::Cancel { session_id } => {
            clear_session_if_matches(state.active_session_id, session_id);
            false
        }
        WorkerCommand::UnloadModels => {
            state.cache.unload();
            info!("[语音会话] 已卸载内存中缓存的语音识别、VAD与标点模型权重，完全释放常驻内存");
            false
        }
        WorkerCommand::Prewarm { options } => {
            state.cache.prepare_afe(&options.voice_config);
            match state.cache.begin_or_poll_models(&options.voice_config) {
                ModelPrepareState::Ready => {
                    info!("[语音会话] 语音模型已完成后台静默预热并就绪");
                }
                ModelPrepareState::Loading => {
                    info!("[语音会话] 已触发后台异步预热加载语音模型");
                }
                ModelPrepareState::Failed => {
                    warn!("[语音会话] 后台预热语音模型未就绪，将在实际录音时重试或提示");
                }
            }
            false
        }
        WorkerCommand::Shutdown => {
            info!("[语音会话] 收到销毁指令，后台常驻语音工作线程平滑退出");
            true
        }
    }
}

/// 常驻工作线程主入口：纳管模型单例生命周期与会话状态机
pub(crate) fn run_worker_main(
    cmd_rx: Receiver<WorkerCommand>,
    active_session_id: Arc<AtomicU64>,
    shutdown_requested: Arc<AtomicBool>,
) {
    let mut visualizer = WaveformVisualizer::new();
    let mut cache = WorkerModelCache::default();
    let mut last_activity_time = Instant::now();
    let mut last_prewarm_config: Option<waylan_config::VoiceConfig> = None;

    info!("[语音会话] 后台常驻语音工作线程启动完成，进入就绪待命状态");

    let mut state = VoiceWorkerLoopState {
        cache: &mut cache,
        visualizer: &mut visualizer,
        cmd_rx: &cmd_rx,
        active_session_id: &active_session_id,
        shutdown_requested: &shutdown_requested,
    };

    loop {
        if state.shutdown_requested.load(Ordering::Acquire) {
            info!("[语音会话] 检测到全局停机标志，后台常驻语音工作线程退出");
            break;
        }

        match wait_for_worker_command(state.cmd_rx, state.cache, last_activity_time) {
            WorkerCommandWait::TimedOut => {
                if state.cache.has_pending_load()
                    && let Some(cfg) = last_prewarm_config.as_ref()
                    && state.cache.begin_or_poll_models(cfg) == ModelPrepareState::Ready
                {
                    last_activity_time = Instant::now();
                    info!("[语音会话] 后台静默预热语音模型已加载就绪");
                }
                continue;
            }
            WorkerCommandWait::Disconnected => break,
            WorkerCommandWait::Received(cmd, activity_time) => {
                last_activity_time = activity_time;
                if let WorkerCommand::Prewarm { ref options } = cmd {
                    last_prewarm_config = Some(options.voice_config.clone());
                } else if matches!(cmd, WorkerCommand::UnloadModels) {
                    last_prewarm_config = None;
                }
                if dispatch_worker_command(cmd, &mut state) {
                    break;
                }
            }
        }
    }

    active_session_id.store(0, Ordering::Release);
}

/// 处理 Start 指令并拉起活动录音事件循环，返回是否收到了全局销毁指令需要退出常驻工作线程
fn handle_start_command(
    state: &mut VoiceWorkerLoopState<'_>,
    session_id: u64,
    options: VoiceSessionOptions,
    event_tx: SyncSender<VoiceEvent>,
) -> bool {
    if state.shutdown_requested.load(Ordering::Acquire) {
        clear_session_if_matches(state.active_session_id, session_id);
        return true;
    }

    // 先初始化无锁环形缓冲区并立即启动麦克风采集，避免冷启动加载模型期间丢失用户语音
    let (pcm_tx, pcm_rx) =
        crate::ring_buffer::pcm_ring_buffer(crate::ring_buffer::DEFAULT_RING_CAPACITY);

    let capture = match AudioCapture::start_with_device(
        pcm_tx,
        options.voice_config.device_name.as_deref(),
    ) {
        Ok(c) => c,
        Err(e) => {
            warn!("[语音会话] 启动音频采集硬件失败: {}", e);
            let _ = send_critical_event(&event_tx, VoiceEvent::Error(e.to_string()));
            clear_session_if_matches(state.active_session_id, session_id);
            return false;
        }
    };

    state.cache.prepare_afe(&options.voice_config);
    let initial_ready = match state.cache.begin_or_poll_models(&options.voice_config) {
        ModelPrepareState::Ready => true,
        ModelPrepareState::Loading => {
            info!("[语音会话] 模型正在后台异步加载，先立即开启麦克风采集与实时波形反馈");
            false
        }
        ModelPrepareState::Failed => {
            // 模型未就绪时立即释放已开启的麦克风采集句柄
            drop(capture);
            let message =
                "语音识别模型未就绪，已取消本次录音；请检查本地模型文件或云端 API Key 配置";
            warn!("[语音会话] {}", message);
            let _ = send_critical_event(&event_tx, VoiceEvent::Error(message.to_string()));
            clear_session_if_matches(state.active_session_id, session_id);
            return false;
        }
    };
    state.visualizer.reset();

    info!("[语音会话] 录音捕获流与识别管道启动就绪，正在聆听用户语音...");
    active_recording_loop(
        ActiveRecordingContext {
            session_id,
            capture: Some(capture),
            pcm_rx,
            cmd_rx: state.cmd_rx,
            event_tx: &event_tx,
            visualizer: state.visualizer,
            cache: state.cache,
            voice_config: &options.voice_config,
            capture_mode: options.capture_mode,
            active_session_id: state.active_session_id,
            shutdown_requested: state.shutdown_requested,
        },
        initial_ready,
    )
}
