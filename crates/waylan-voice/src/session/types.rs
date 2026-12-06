//! 语音会话状态机核心事件与通信指令类型

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::time::Duration;

use log::warn;
use waylan_config::VoiceConfig;

use super::model_cache::WorkerModelCache;
use crate::afe::AudioFrontEndPipeline;
use crate::capture::AudioCapture;
use crate::recognizer::VoiceRecognizer;
use crate::ring_buffer::SpscConsumer;
use crate::vad::WaveformVisualizer;

/// 起音前置环形预缓冲区容量（以 16kHz 单声道采样点计）：800ms = 12800 采样点
/// 用于在 VAD 判定为说话前的静音抑制期间暂存最近 800ms 音频，确保起音瞬间不被切断微弱辅音声母
pub const PRE_SPEECH_BUFFER_CAPACITY: usize = 16_000 * 800 / 1000;

/// 模型异步冷启动期间的无损音频预热缓冲上限（16kHz 单声道 15 秒 = 240000 采样点，约 937 KiB）
/// 用于在后台加载大模型（如 Qwen3-ASR）期间持续接收已完成前端增强的语音采样，避免丢字或环形缓冲溢出
pub const WARMUP_BUFFER_CAPACITY: usize = 16_000 * 15;

/// 语音模型空闲自动卸载超时阈值（5 分钟无录音活动自动释放权重，归还 250MB+ 系统内存）
pub const IDLE_MODEL_UNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// 语音输入会话对外发出的交互事件
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceEvent {
    /// 实时音量波形跳动（波形字符串如 " ▃▅▇▅▃"，音量 0.0 ~ 1.0）
    WaveformUpdated { waveform: String, volume: f32 },
    /// 流式部分识别文本更新
    PartialText(String),
    /// VAD 判定停顿自动断句提交（不中断录音，持续保持听写）
    SegmentCommit(String),
    /// 识别完毕，最终上屏文本（按快捷键或 Enter 触发会话完全结束）
    FinalCommit(String),
    /// 录音会话被用户取消或重置
    Cancelled,
    /// 录音或识别异常
    Error(String),
}

/// 尾音安全余量（16kHz 单声道 180ms = 2880 采样点）
/// 用于在 VAD 判定停顿后松手提交时仅保留紧邻人声的 180ms 尾音余量，裁掉多余尾部死静音
pub const TRAILING_SPEECH_MARGIN_SAMPLES: usize = 16_000 * 180 / 1000;

/// 语音采集交互模式（决定 VAD 在长按与连续听写下的断句策略）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceCaptureMode {
    /// 长按对讲机模式：VAD 仅负责裁剪首尾与句中长停顿死静音（保留安全余量），
    /// 不在说话中途切碎句子，松手后整句一次性送入模型以发挥完整上下文纠错优势
    #[default]
    PushToTalk,
    /// 连续听写模式：VAD 除裁剪静音外，在人声长停顿超时后自动分句上屏提交
    Continuous,
}

/// 语音控制器配置选项
#[derive(Debug, Clone, Default)]
pub struct VoiceSessionOptions {
    /// 语音全局配置参数（包含 VAD 配置、离线模型配置与云端配置）
    pub voice_config: VoiceConfig,
    /// 当前录音会话的交互采集模式
    pub capture_mode: VoiceCaptureMode,
}

/// 后台常驻工作线程内部控制指令
pub(super) enum WorkerCommand {
    /// 开始新一轮录音与识别会话
    Start {
        session_id: u64,
        options: Box<VoiceSessionOptions>,
        event_tx: SyncSender<VoiceEvent>,
    },
    /// 停止录音并确认提交最终文字
    StopAndCommit { session_id: u64 },
    /// 取消当前录音并丢弃
    Cancel { session_id: u64 },
    /// 卸载并释放已加载的模型权重，释放系统内存
    UnloadModels,
    /// 静默异步预热指定配置对应的识别器与 VAD 模型权重
    Prewarm { options: Box<VoiceSessionOptions> },
    /// 销毁常驻线程平滑退出
    Shutdown,
}

/// 仅当全局活跃会话 ID 仍为指定 `session_id` 时才将其原子清零
#[inline]
pub(super) fn clear_session_if_matches(active_session_id: &Arc<AtomicU64>, session_id: u64) {
    if session_id != 0 {
        let _ =
            active_session_id.compare_exchange(session_id, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// 可靠发送不可丢失的语音终态/关键事件（分段提交、最终提交、取消、异常）
///
/// 在有界事件通道瞬时满载时进行短窗口退让重试，避免因波浪形预览积压而直接丢弃最终上屏结果；
/// 若对端接收通道已断开返回 `false`。
pub(super) fn send_critical_event(
    event_tx: &SyncSender<VoiceEvent>,
    mut event: VoiceEvent,
) -> bool {
    const MAX_RETRIES: usize = 10;
    for attempt in 0..=MAX_RETRIES {
        match event_tx.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(returned)) => {
                if attempt == MAX_RETRIES {
                    warn!("[语音会话] 外部事件通道持续满载，关键识别事件发送退让超时被丢弃");
                    return true;
                }
                event = returned;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    true
}

/// 语音会话主动停止与优雅排空提交参数上下文
pub(super) struct StopCommitContext<'a> {
    pub session_id: u64,
    pub capture: Option<AudioCapture>,
    pub pcm_rx: &'a mut SpscConsumer,
    pub recognizer: &'a mut dyn VoiceRecognizer,
    pub afe: &'a mut AudioFrontEndPipeline,
    pub pre_speech_buffer: &'a mut VecDeque<f32>,
    pub last_partial_text: &'a mut String,
    pub has_speech_in_segment: bool,
    pub capture_mode: VoiceCaptureMode,
    pub audio_duration_ms: u64,
    pub voice_config: &'a VoiceConfig,
    pub event_tx: &'a SyncSender<VoiceEvent>,
    pub active_session_id: &'a Arc<AtomicU64>,
}

/// 模型尚在异步预热加载阶段收到停止指令时的结算参数上下文
pub(super) struct WarmupStopCommitContext<'a> {
    pub session_id: u64,
    pub capture: Option<AudioCapture>,
    pub pcm_rx: &'a mut SpscConsumer,
    pub cache: &'a mut WorkerModelCache,
    pub warmup_buffer: &'a mut VecDeque<f32>,
    pub voice_config: &'a VoiceConfig,
    pub event_tx: &'a SyncSender<VoiceEvent>,
    pub active_session_id: &'a Arc<AtomicU64>,
    pub shutdown_requested: &'a Arc<AtomicBool>,
}

/// 活跃录音与实时推理运行上下文参数结构体
pub(super) struct ActiveRecordingContext<'a> {
    pub session_id: u64,
    pub capture: Option<AudioCapture>,
    pub pcm_rx: SpscConsumer,
    pub cmd_rx: &'a Receiver<WorkerCommand>,
    pub event_tx: &'a SyncSender<VoiceEvent>,
    pub visualizer: &'a mut WaveformVisualizer,
    pub cache: &'a mut WorkerModelCache,
    pub voice_config: &'a VoiceConfig,
    pub capture_mode: VoiceCaptureMode,
    pub active_session_id: &'a Arc<AtomicU64>,
    pub shutdown_requested: &'a Arc<AtomicBool>,
}

/// 识别流式馈送处理上下文参数结构体
pub(super) struct RecognitionFeedContext<'a> {
    pub recognizer: &'a mut dyn VoiceRecognizer,
    pub pre_speech_buffer: &'a mut VecDeque<f32>,
    pub last_partial_text: &'a mut String,
    pub event_tx: &'a SyncSender<VoiceEvent>,
    pub real_time_preview: bool,
}
