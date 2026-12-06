//! 语音录制与实时推理流水线处理逻辑

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use log::{info, warn};

#[cfg(test)]
pub(super) use super::commit::extract_final_text;
pub(super) use super::commit::{
    extract_final_text_with_audit, handle_stop_and_commit, handle_warmup_stop_and_commit,
    process_recognition_feed, push_bounded_samples, push_pre_speech_silence,
};
use super::model_cache::ModelPrepareState;
use super::types::{
    ActiveRecordingContext, PRE_SPEECH_BUFFER_CAPACITY, RecognitionFeedContext, StopCommitContext,
    VoiceCaptureMode, VoiceEvent, WARMUP_BUFFER_CAPACITY, WarmupStopCommitContext, WorkerCommand,
    clear_session_if_matches, send_critical_event,
};
use crate::capture::AudioCapture;
use crate::ring_buffer::SpscRecvResult;
use crate::vad::calculate_rms;

/// 单次从无锁环形缓冲区批量拉取的最大 PCM 采样点数（16kHz 下约 256ms）
const PCM_READ_BATCH_SAMPLES: usize = 4096;

/// 录音流水线当前运行阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipelinePhase {
    /// 模型仍在后台异步加载中：实时执行 AFE 与波形刷新，并将音频无损暂存于预热队列
    WarmingUp,
    /// 模型已就绪：实时驱动 VAD 端点检测与 ASR 流式/整句识别
    Ready,
}

/// 活跃录音主循环内部运行时状态缓存
struct ActiveRecordingState {
    /// 当前流水线阶段
    phase: PipelinePhase,
    /// 上次刷新波形可视化条的时间戳（墙钟时间，控制 UI 刷新频率）
    last_visual_time: Instant,
    /// 上次流式识别的部分文本缓存
    last_partial_text: String,
    /// 当前录音会话启动时间戳（音频时间轴基准）
    session_start_time: Instant,
    /// 已送入 VAD/识别器的累计 16kHz 采样点数（用于推进精确音频时间轴）
    processed_samples: u64,
    /// 当前待提交段内是否检测到过有效人声（用于松手防幻觉守门）
    has_speech_in_segment: bool,
    /// 起音前静音样本环形预缓冲区
    pre_speech_buffer: VecDeque<f32>,
    /// 模型冷启动预热期间的无损音频缓冲队列
    warmup_buffer: VecDeque<f32>,
    /// 消费端复用的 PCM 临时读取缓冲，消除循环内堆分配
    pcm_buf: Vec<f32>,
}

impl ActiveRecordingState {
    /// 创建并初始化录音流水线状态
    fn new(initial_ready: bool) -> Self {
        Self {
            phase: if initial_ready {
                PipelinePhase::Ready
            } else {
                PipelinePhase::WarmingUp
            },
            last_visual_time: Instant::now(),
            last_partial_text: String::new(),
            session_start_time: Instant::now(),
            processed_samples: 0,
            has_speech_in_segment: false,
            pre_speech_buffer: VecDeque::with_capacity(PRE_SPEECH_BUFFER_CAPACITY),
            warmup_buffer: VecDeque::with_capacity(if initial_ready {
                0
            } else {
                PCM_READ_BATCH_SAMPLES * 16
            }),
            pcm_buf: Vec::with_capacity(PCM_READ_BATCH_SAMPLES),
        }
    }

    /// 根据已处理的 16kHz 采样总数推进虚拟音频时间轴，避免批量回放积压音频时墙钟失真
    #[inline]
    fn advance_audio_clock(&mut self, sample_count: usize) -> Instant {
        self.processed_samples = self.processed_samples.saturating_add(sample_count as u64);
        let nanos = self.processed_samples.saturating_mul(1_000_000_000) / 16_000;
        self.session_start_time + Duration::from_nanos(nanos)
    }
}

/// 录音循环接收外部命令后的控制流决策
enum RecordingCommandOutcome {
    /// 继续录音
    Continue,
    /// 结束本次录音（Stop/Cancel/Unload），但保持后台工作线程就绪待命
    StopRecording,
    /// 收到全局销毁指令，彻底终止录音并终止常驻工作线程
    Shutdown,
}

/// 轮询外部控制命令并返回录音控制流决策
fn poll_recording_command(
    ctx: &mut ActiveRecordingContext<'_>,
    state: &mut ActiveRecordingState,
) -> RecordingCommandOutcome {
    match ctx.cmd_rx.try_recv() {
        Ok(cmd) => handle_recording_command(cmd, state, ctx),
        Err(std::sync::mpsc::TryRecvError::Empty) => RecordingCommandOutcome::Continue,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            info!("[语音会话] 控制命令通道已断开，主动结束录音会话");
            drop(ctx.capture.take());
            RecordingCommandOutcome::StopRecording
        }
    }
}

/// 接收并处理一块重采样后的 PCM 音频切片，返回是否继续维持录音循环
fn poll_pcm_chunk(ctx: &mut ActiveRecordingContext<'_>, state: &mut ActiveRecordingState) -> bool {
    match ctx.pcm_rx.recv_timeout_into(
        &mut state.pcm_buf,
        PCM_READ_BATCH_SAMPLES,
        Duration::from_millis(50),
    ) {
        SpscRecvResult::Data(_) => process_pcm_chunk(state, ctx),
        SpscRecvResult::Timeout => !check_stream_dead(&ctx.capture, ctx.event_tx),
        SpscRecvResult::Disconnected => {
            info!("[语音会话] 麦克风音频流已断开");
            false
        }
    }
}

/// 活跃录音与实时推理循环
pub(super) fn active_recording_loop(
    mut ctx: ActiveRecordingContext<'_>,
    initial_ready: bool,
) -> bool {
    let mut state = ActiveRecordingState::new(initial_ready);
    let mut is_shutdown = false;

    loop {
        if ctx.shutdown_requested.load(Ordering::Acquire) {
            info!("[语音会话] 录音过程中收到全局停机请求，立即释放音频采集并退出");
            drop(ctx.capture.take());
            is_shutdown = true;
            break;
        }

        // 1. 优先检查外部主动停止、提交或取消命令
        match poll_recording_command(&mut ctx, &mut state) {
            RecordingCommandOutcome::Continue => {}
            RecordingCommandOutcome::StopRecording => break,
            RecordingCommandOutcome::Shutdown => {
                is_shutdown = true;
                break;
            }
        }

        // 2. 若仍处于预热阶段，非阻塞检查后台模型是否已就绪
        if state.phase == PipelinePhase::WarmingUp && !try_promote_to_ready(&mut state, &mut ctx) {
            break;
        }

        // 3. 接收重采样后的 16kHz PCM 音频切片（超时 50ms 防止阻塞）
        if !poll_pcm_chunk(&mut ctx, &mut state) {
            break;
        }
    }

    clear_session_if_matches(ctx.active_session_id, ctx.session_id);
    info!("[语音会话] 录音会话结束，音频捕获硬件已释放");
    is_shutdown
}

/// 释放音频采集句柄，并清空前置静音缓冲、预热缓冲与识别器内部状态
fn release_recording_resources(
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) {
    drop(ctx.capture.take());
    state.pre_speech_buffer.clear();
    state.warmup_buffer.clear();
    if let Some((recognizer, _vad, _afe)) = ctx.cache.active_parts_mut() {
        recognizer.reset();
    }
}

/// 处理来自控制通道的外部指令，返回控制流决策
fn handle_recording_command(
    cmd: WorkerCommand,
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> RecordingCommandOutcome {
    match cmd {
        WorkerCommand::StopAndCommit { session_id } if session_id == ctx.session_id => {
            dispatch_stop_and_commit(state, ctx);
            RecordingCommandOutcome::StopRecording
        }
        WorkerCommand::Cancel { session_id } if session_id == ctx.session_id => {
            info!("[语音会话] 收到外部取消指令，放弃本次录音");
            release_recording_resources(state, ctx);
            let _ = send_critical_event(ctx.event_tx, VoiceEvent::Cancelled);
            clear_session_if_matches(ctx.active_session_id, ctx.session_id);
            RecordingCommandOutcome::StopRecording
        }
        WorkerCommand::StopAndCommit { session_id } | WorkerCommand::Cancel { session_id } => {
            warn!(
                "[语音会话] 忽略与当前会话编号不匹配的过期控制指令: cmd_session={}, current={}",
                session_id, ctx.session_id
            );
            RecordingCommandOutcome::Continue
        }
        WorkerCommand::Shutdown => {
            info!("[语音会话] 录音过程中收到销毁指令，准备彻底退出语音工作线程");
            release_recording_resources(state, ctx);
            clear_session_if_matches(ctx.active_session_id, ctx.session_id);
            RecordingCommandOutcome::Shutdown
        }
        WorkerCommand::UnloadModels => {
            info!("[语音会话] 录音过程中收到卸载指令，中止当前录音并退出");
            release_recording_resources(state, ctx);
            clear_session_if_matches(ctx.active_session_id, ctx.session_id);
            RecordingCommandOutcome::StopRecording
        }
        WorkerCommand::Start { .. } | WorkerCommand::Prewarm { .. } => {
            // 录音进行期间忽略重复 Start 或 Prewarm
            RecordingCommandOutcome::Continue
        }
    }
}

/// 根据当前流水线阶段分发 StopAndCommit 收尾逻辑
fn dispatch_stop_and_commit(
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) {
    if state.phase == PipelinePhase::WarmingUp {
        let warmup_ctx = WarmupStopCommitContext {
            session_id: ctx.session_id,
            capture: ctx.capture.take(),
            pcm_rx: &mut ctx.pcm_rx,
            cache: ctx.cache,
            warmup_buffer: &mut state.warmup_buffer,
            voice_config: ctx.voice_config,
            event_tx: ctx.event_tx,
            active_session_id: ctx.active_session_id,
            shutdown_requested: ctx.shutdown_requested,
        };
        handle_warmup_stop_and_commit(warmup_ctx);
        return;
    }

    if let Some((recognizer, _vad, afe)) = ctx.cache.active_parts_mut() {
        let audio_duration_ms = state.processed_samples.saturating_mul(1000) / 16_000;
        let commit_ctx = StopCommitContext {
            session_id: ctx.session_id,
            capture: ctx.capture.take(),
            pcm_rx: &mut ctx.pcm_rx,
            recognizer,
            afe,
            pre_speech_buffer: &mut state.pre_speech_buffer,
            last_partial_text: &mut state.last_partial_text,
            has_speech_in_segment: state.has_speech_in_segment,
            capture_mode: ctx.capture_mode,
            audio_duration_ms,
            voice_config: ctx.voice_config,
            event_tx: ctx.event_tx,
            active_session_id: ctx.active_session_id,
        };
        handle_stop_and_commit(commit_ctx);
    }
}

/// 刷新动态波形条并上报音量数据，返回外部事件通道是否仍然可用
fn refresh_waveform_visual(
    rms: f32,
    now: Instant,
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> bool {
    if !ctx.voice_config.interaction.show_floating_bar
        || now.duration_since(state.last_visual_time) < Duration::from_millis(80)
    {
        return true;
    }

    let wave = ctx.visualizer.update(rms);
    if let Err(std::sync::mpsc::TrySendError::Disconnected(_)) =
        ctx.event_tx.try_send(VoiceEvent::WaveformUpdated {
            waveform: wave,
            volume: rms,
        })
    {
        info!("[语音会话] 外部事件通道已关闭，退出录音循环");
        return false;
    }
    state.last_visual_time = now;
    true
}

/// 尝试将预热阶段晋升为模型就绪阶段，并回放预热期累积的无损音频；模型失败时返回 false 退出循环
fn try_promote_to_ready(
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> bool {
    match ctx.cache.begin_or_poll_models(ctx.voice_config) {
        ModelPrepareState::Loading => true,
        ModelPrepareState::Failed => {
            drop(ctx.capture.take());
            let message =
                "语音识别模型未就绪，已取消本次录音；请检查本地模型文件或云端 API Key 配置";
            warn!("[语音会话] {}", message);
            let _ = send_critical_event(ctx.event_tx, VoiceEvent::Error(message.to_string()));
            clear_session_if_matches(ctx.active_session_id, ctx.session_id);
            false
        }
        ModelPrepareState::Ready => {
            state.phase = PipelinePhase::Ready;
            info!("[语音会话] 异步加载模型已就绪，无缝接管并回放预热缓冲音频");
            flush_warmup_to_pipeline(state, ctx)
        }
    }
}

/// 将模型加载期间积压在预热缓冲中的音频按固定帧长推进 VAD 与识别器（遵循音频采样时间轴）
fn flush_warmup_to_pipeline(
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> bool {
    if state.warmup_buffer.is_empty() {
        return true;
    }
    let buffered: Vec<f32> = state.warmup_buffer.drain(..).collect();
    for chunk in buffered.chunks(PCM_READ_BATCH_SAMPLES) {
        let audio_now = state.advance_audio_clock(chunk.len());
        if !feed_vad_and_recognition(chunk, audio_now, state, ctx) {
            return false;
        }
    }
    true
}

/// 喂给 VAD 进行端点与人声活跃度判定，并按判定结果驱动识别推理或静音抑制
fn feed_vad_and_recognition(
    samples: &[f32],
    audio_now: Instant,
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> bool {
    let real_time_preview = ctx.voice_config.interaction.real_time_preview;
    let Some((recognizer, vad, _afe)) = ctx.cache.active_parts_mut() else {
        return false;
    };

    // 喂给 VAD 进行端点与人声活跃度判定（使用音频采样推进时间轴）
    let should_finish = vad.feed_chunk(samples, audio_now);

    if vad.is_speech_started() {
        state.has_speech_in_segment = true;
        let feed_ctx = RecognitionFeedContext {
            recognizer,
            pre_speech_buffer: &mut state.pre_speech_buffer,
            last_partial_text: &mut state.last_partial_text,
            event_tx: ctx.event_tx,
            real_time_preview,
        };
        if !process_recognition_feed(feed_ctx, samples) {
            return false;
        }
    } else {
        // 静音抑制期：麦克风切片仅存入前置环形队列，完全跳过 ASR 推理以极度节省 CPU 算力
        push_pre_speech_silence(&mut state.pre_speech_buffer, samples);
    }

    // 录音开启前 500ms 内不触发 VAD 停顿处理，防止环境初始微弱底噪导致瞬间误切
    if should_finish
        && audio_now.duration_since(state.session_start_time) >= Duration::from_millis(500)
    {
        match ctx.capture_mode {
            VoiceCaptureMode::Continuous => return handle_vad_segment(state, ctx),
            VoiceCaptureMode::PushToTalk => {
                // 长按对讲机模式下不中途切分提交，仅重置 VAD 使后续长停顿死静音落入预缓冲裁剪，
                // 保持整段话在同一个识别器中的完整上下文
                vad.reset();
            }
        }
    }
    true
}

/// 处理接收到的单块 16kHz PCM 音频切片，返回是否继续录音
fn process_pcm_chunk(
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> bool {
    // 执行前端音频增强流水线（80Hz高通滤波 + 动态处理）
    if let Some(afe) = ctx.cache.afe_mut() {
        afe.process(&mut state.pcm_buf);
    }

    let rms = calculate_rms(&state.pcm_buf);

    // 刷新动态波形条（约 80ms 间隔，无论模型是否仍在加载中均实时上报）
    if !refresh_waveform_visual(rms, Instant::now(), state, ctx) {
        return false;
    }

    if state.phase == PipelinePhase::WarmingUp {
        push_bounded_samples(
            &mut state.warmup_buffer,
            &state.pcm_buf,
            WARMUP_BUFFER_CAPACITY,
        );
        return try_promote_to_ready(state, ctx);
    }

    // 借用切片并在本函数返回后保留 state.pcm_buf 容量复用
    let samples = std::mem::take(&mut state.pcm_buf);
    let audio_now = state.advance_audio_clock(samples.len());
    let keep_running = feed_vad_and_recognition(&samples, audio_now, state, ctx);
    state.pcm_buf = samples;
    keep_running
}

/// 处理 VAD 检测到的人声停顿自动断句提交，返回是否继续录音
fn handle_vad_segment(
    state: &mut ActiveRecordingState,
    ctx: &mut ActiveRecordingContext<'_>,
) -> bool {
    info!("[语音会话] VAD 检测到人声停顿并超时，分句自动断句上屏提交（保持持续听写）");
    let auto_punctuation = ctx.voice_config.auto_punctuation;
    let itn_cfg = &ctx.voice_config.itn;
    let audio_duration_ms = state.processed_samples.saturating_mul(1000) / 16_000;
    let Some((recognizer, vad, afe)) = ctx.cache.active_parts_mut() else {
        return false;
    };

    match extract_final_text_with_audit(recognizer, auto_punctuation, itn_cfg) {
        Ok(audit) if !audit.final_text.is_empty() => {
            info!(
                "[语音审计] 会话 #{} | 阶段: 自动分句 | 模式: {:?} | 累计音频: {}ms | ASR推理: {}ms | ITN耗时: {}ms | 原文: \"{}\" -> 规整: \"{}\"",
                ctx.session_id,
                ctx.capture_mode,
                audio_duration_ms,
                audit.asr_ms,
                audit.itn_ms,
                audit.raw_text,
                audit.final_text
            );
            info!("[语音会话] 自动断句分句上屏结果: \"{}\"", audit.final_text);
            if !send_critical_event(ctx.event_tx, VoiceEvent::SegmentCommit(audit.final_text)) {
                info!("[语音会话] 外部事件通道已关闭，退出录音循环");
                return false;
            }
        }
        Ok(_) => {}
        Err(e) => {
            warn!("[语音会话] 分句识别结算失败: {}", e);
            if !send_critical_event(ctx.event_tx, VoiceEvent::Error(e.to_string())) {
                info!("[语音会话] 外部事件通道已关闭，退出录音循环");
                return false;
            }
        }
    }
    recognizer.reset();
    vad.reset();
    afe.reset();
    state.pre_speech_buffer.clear();
    state.last_partial_text.clear();
    state.has_speech_in_segment = false;
    true
}

/// 检查底层麦克风音频流是否发生异常中断，若中断则通知外部事件通道并返回 true
fn check_stream_dead(
    capture_opt: &Option<AudioCapture>,
    event_tx: &SyncSender<VoiceEvent>,
) -> bool {
    if capture_opt
        .as_ref()
        .map(|c| c.is_stream_dead())
        .unwrap_or(false)
    {
        warn!("[语音会话] 检测到底层麦克风音频流已异常中断（设备可能已拔出），立即终止会话");
        let _ = send_critical_event(
            event_tx,
            VoiceEvent::Error("麦克风音频设备已断开".to_string()),
        );
        true
    } else {
        false
    }
}
