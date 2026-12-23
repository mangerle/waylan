//! 语音录制停止结算、流式音频喂入与文本提取规整
//!
//! # 设计原理
//! - **实现初衷**：将麦克风硬件停止后的在途 PCM 排空、静音补充、尾部标点恢复与 ITN 文本规整逻辑
//!   从录音主循环解耦。
//! - **核心优势**：职责清晰，将异步录音流与结束阶段的同步收尾清算分离，提升模块内聚度与可测性。
//! - **代价与局限**：跨文件调用需传递上下文借用参数。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use super::model_cache::ModelPrepareState;
use super::types::{
    PRE_SPEECH_BUFFER_CAPACITY, RecognitionFeedContext, StopCommitContext,
    TRAILING_SPEECH_MARGIN_SAMPLES, VoiceCaptureMode, VoiceEvent, WARMUP_BUFFER_CAPACITY,
    WarmupStopCommitContext, clear_session_if_matches, send_critical_event,
};
use crate::afe::AudioFrontEndPipeline;
use crate::capture::AudioCapture;
use crate::recognizer::VoiceRecognizer;
use crate::ring_buffer::SpscConsumer;

/// 无 VAD 起音触发时的最小短句兜底采样数（16kHz 下 150ms）
const MIN_FALLBACK_SPEECH_SAMPLES: usize = 16_000 * 150 / 1000;
/// 无 VAD 起音触发时的最小有效人声 RMS 能量门限，低于此值视为纯底噪/按键尾音
const MIN_FALLBACK_SPEECH_RMS: f32 = 0.015;

/// 校验缓冲样本是否满足最低语音时长与能量门限，防止纯底噪触发大模型英文幻觉
fn has_valid_speech_energy(samples: &VecDeque<f32>) -> bool {
    let len = samples.len();
    if len < MIN_FALLBACK_SPEECH_SAMPLES {
        return false;
    }
    let (head, tail) = samples.as_slices();
    let sum_sq: f32 = head.iter().chain(tail.iter()).map(|&s| s * s).sum();
    (sum_sq / (len as f32)).sqrt() >= MIN_FALLBACK_SPEECH_RMS
}

/// 处理主动停止录音与优雅排空提交
pub(super) fn handle_stop_and_commit(mut ctx: StopCommitContext<'_>) {
    info!("[语音会话] 收到外部主动提交指令，正在执行音频管道排空与整句结算");

    // 1. 排空麦克风硬件驱动与管道中的在途音频，并释放音频捕获硬件
    drain_pending_audio(&mut ctx);

    // 2. 防幻觉守门：若自会话/上次断句后 VAD 未检测到人声，且残留缓冲不满足短句能量门限，直接跳过推理
    if !ctx.has_speech_in_segment && !has_valid_speech_energy(ctx.pre_speech_buffer) {
        info!("[语音会话] 结算阶段未检测到有效人声（仅余极短底噪），跳过推理以防止幻觉输出");
        ctx.pre_speech_buffer.clear();
        let _ = send_critical_event(ctx.event_tx, VoiceEvent::FinalCommit(String::new()));
        clear_session_if_matches(ctx.active_session_id, ctx.session_id);
        return;
    }

    // 3. 注入起音/尾音缓冲：已说过话时仅保留 180ms 尾音安全余量，裁掉多余尾部死静音
    if !ctx.pre_speech_buffer.is_empty() {
        let take_len = if ctx.has_speech_in_segment {
            ctx.pre_speech_buffer
                .len()
                .min(TRAILING_SPEECH_MARGIN_SAMPLES)
        } else {
            ctx.pre_speech_buffer.len()
        };
        let buffered: Vec<f32> = ctx.pre_speech_buffer.drain(..take_len).collect();
        ctx.pre_speech_buffer.clear();
        let _ = ctx.recognizer.feed_pcm(&buffered);
    }

    // 4. 注入尾部静音并提取最终整句识别文字与标点预测
    finalize_commit_after_drain(&mut ctx);
}

/// 排空管道中残留的在途音频并彻底终止麦克风硬件录入，每块经过前端增强后交由回调处理
fn drain_capture_with<F>(
    capture: &mut Option<AudioCapture>,
    pcm_rx: &mut SpscConsumer,
    afe: &mut AudioFrontEndPipeline,
    mut on_chunk: F,
) where
    F: FnMut(&[f32]),
{
    let mut pcm_buf = Vec::with_capacity(4096);
    // 1. 等待并排空麦克风硬件驱动与管道中的在途音频（最长 80ms，单次 40ms 无新数据即快速跳出）
    let drain_start = Instant::now();
    while drain_start.elapsed() < Duration::from_millis(80) {
        match pcm_rx.recv_timeout_into(&mut pcm_buf, 4096, Duration::from_millis(40)) {
            crate::ring_buffer::SpscRecvResult::Data(_) => {
                afe.process(&mut pcm_buf);
                on_chunk(&pcm_buf);
            }
            crate::ring_buffer::SpscRecvResult::Timeout
            | crate::ring_buffer::SpscRecvResult::Disconnected => break,
        }
    }

    // 2. 显式释放音频捕获硬件，彻底终止麦克风录入并触发 SpscProducer 析构置位
    drop(capture.take());

    // 3. 将环形缓冲区中可能剩余的任何采样彻底清空并处理
    loop {
        pcm_buf.clear();
        if pcm_rx.pop_into(&mut pcm_buf, 4096) == 0 {
            break;
        }
        afe.process(&mut pcm_buf);
        on_chunk(&pcm_buf);
    }
}

/// 排空管道中残留的在途音频并彻底终止麦克风硬件录入
fn drain_pending_audio(ctx: &mut StopCommitContext<'_>) {
    let mut capture = ctx.capture.take();
    let real_time_preview = ctx.voice_config.interaction.real_time_preview;
    let has_speech = ctx.has_speech_in_segment;
    let recognizer = &mut *ctx.recognizer;
    let pre_speech_buffer = &mut *ctx.pre_speech_buffer;
    let last_partial_text = &mut *ctx.last_partial_text;
    let event_tx = ctx.event_tx;

    drain_capture_with(&mut capture, ctx.pcm_rx, ctx.afe, |chunk| {
        if has_speech {
            let _ = process_recognition_feed(
                RecognitionFeedContext {
                    recognizer,
                    pre_speech_buffer,
                    last_partial_text,
                    event_tx,
                    real_time_preview,
                },
                chunk,
            );
        } else {
            push_pre_speech_silence(pre_speech_buffer, chunk);
        }
    });
}

/// 将采样切片压入有界预热缓冲区，超出容量时丢弃最早采样以防 OOM
#[inline]
pub(super) fn push_bounded_samples(
    buffer: &mut VecDeque<f32>,
    samples: &[f32],
    max_capacity: usize,
) {
    buffer.extend(samples.iter().copied());
    if buffer.len() > max_capacity {
        let excess = buffer.len() - max_capacity;
        buffer.drain(0..excess);
    }
}

/// 处理模型尚在异步加载阶段时收到的主动停止与排空提交指令
pub(super) fn handle_warmup_stop_and_commit(mut ctx: WarmupStopCommitContext<'_>) {
    info!("[语音会话] 模型尚在预热加载中收到停止指令，先排空麦克风并等待模型就绪后完成整句识别");

    if let Some(afe) = ctx.cache.afe_mut() {
        let warmup_buffer = &mut *ctx.warmup_buffer;
        drain_capture_with(&mut ctx.capture, ctx.pcm_rx, afe, |chunk| {
            push_bounded_samples(warmup_buffer, chunk, WARMUP_BUFFER_CAPACITY);
        });
    } else {
        drop(ctx.capture.take());
    }

    if !has_valid_speech_energy(ctx.warmup_buffer) {
        info!("[语音会话] 预热阶段提前停止且未检测到有效人声，跳过推理以防止幻觉输出");
        ctx.warmup_buffer.clear();
        let _ = send_critical_event(ctx.event_tx, VoiceEvent::FinalCommit(String::new()));
        clear_session_if_matches(ctx.active_session_id, ctx.session_id);
        return;
    }

    if ctx.cache.wait_for_pending_models(ctx.shutdown_requested) != ModelPrepareState::Ready {
        let message = "语音识别模型未就绪，无法完成本次识别；请检查本地模型文件或云端 API Key 配置";
        warn!("[语音会话] {}", message);
        let _ = send_critical_event(ctx.event_tx, VoiceEvent::Error(message.to_string()));
        clear_session_if_matches(ctx.active_session_id, ctx.session_id);
        return;
    }

    let Some((recognizer, _vad, afe)) = ctx.cache.active_parts_mut() else {
        clear_session_if_matches(ctx.active_session_id, ctx.session_id);
        return;
    };

    let buffered: Vec<f32> = ctx.warmup_buffer.drain(..).collect();
    let audio_duration_ms = (buffered.len() as u64).saturating_mul(1000) / 16_000;
    if !buffered.is_empty() {
        let _ = recognizer.feed_pcm(&buffered);
    }
    let mut empty_pre = VecDeque::new();
    let mut empty_partial = String::new();
    let mut commit_ctx = StopCommitContext {
        session_id: ctx.session_id,
        capture: None,
        pcm_rx: ctx.pcm_rx,
        recognizer,
        afe,
        pre_speech_buffer: &mut empty_pre,
        last_partial_text: &mut empty_partial,
        has_speech_in_segment: true,
        capture_mode: VoiceCaptureMode::PushToTalk,
        audio_duration_ms,
        voice_config: ctx.voice_config,
        event_tx: ctx.event_tx,
        active_session_id: ctx.active_session_id,
    };
    finalize_commit_after_drain(&mut commit_ctx);
}

/// 排空完成后注入尾部静音、提取最终文本并提交上屏事件
fn finalize_commit_after_drain(ctx: &mut StopCommitContext<'_>) {
    // 注入约 200ms 的尾部静音 padding（3200 个 16kHz 零采样点）
    const TRAILING_SILENCE_SAMPLES: usize = 16_000 * 200 / 1000;
    let silence = vec![0.0f32; TRAILING_SILENCE_SAMPLES];
    feed_recognition(ctx, &silence);

    let audit = match extract_final_text_with_audit(
        ctx.recognizer,
        ctx.voice_config.auto_punctuation,
        &ctx.voice_config.itn,
    ) {
        Ok(audit) => audit,
        Err(e) => {
            if !ctx.last_partial_text.is_empty() {
                warn!(
                    "[语音会话] finish 阶段异常 ({})，降级采用实时预览文本保底: \"{}\"",
                    e, ctx.last_partial_text
                );
                TextExtractionAudit {
                    raw_text: ctx.last_partial_text.clone(),
                    final_text: ctx.last_partial_text.clone(),
                    asr_ms: 0,
                    itn_ms: 0,
                }
            } else {
                warn!("[语音会话] 最终整句识别失败: {}", e);
                let _ = send_critical_event(ctx.event_tx, VoiceEvent::Error(e.to_string()));
                clear_session_if_matches(ctx.active_session_id, ctx.session_id);
                return;
            }
        }
    };

    let mut final_text = audit.final_text;
    if final_text.is_empty() && !ctx.last_partial_text.is_empty() {
        info!(
            "[语音会话] finish 结果为空，采用实时流式识别出的预览文本保底: \"{}\"",
            ctx.last_partial_text
        );
        final_text = ctx.last_partial_text.clone();
    }

    info!(
        "[语音审计] 会话 #{} | 阶段: 主动提交 | 模式: {:?} | 音频时长: {}ms | ASR推理: {}ms | ITN耗时: {}ms | 原文: \"{}\" -> 规整: \"{}\"",
        ctx.session_id,
        ctx.capture_mode,
        ctx.audio_duration_ms,
        audit.asr_ms,
        audit.itn_ms,
        audit.raw_text,
        final_text
    );
    info!("[语音会话] 主动提交识别结果: \"{}\"", final_text);
    let _ = send_critical_event(ctx.event_tx, VoiceEvent::FinalCommit(final_text));
    clear_session_if_matches(ctx.active_session_id, ctx.session_id);
}

/// 将音频采样喂入识别器并推进流式解码
fn feed_recognition(ctx: &mut StopCommitContext<'_>, samples: &[f32]) {
    let _ = process_recognition_feed(
        RecognitionFeedContext {
            recognizer: ctx.recognizer,
            pre_speech_buffer: ctx.pre_speech_buffer,
            last_partial_text: ctx.last_partial_text,
            event_tx: ctx.event_tx,
            real_time_preview: ctx.voice_config.interaction.real_time_preview,
        },
        samples,
    );
}

/// 将静音音频采样压入前置环形队列，并维持最大容量限制
#[inline]
pub(super) fn push_pre_speech_silence(buffer: &mut VecDeque<f32>, samples: &[f32]) {
    push_bounded_samples(buffer, samples, PRE_SPEECH_BUFFER_CAPACITY);
}

/// 推进 ASR 解码流并向外部通道发送流式文字
pub(super) fn process_recognition_feed(ctx: RecognitionFeedContext<'_>, samples: &[f32]) -> bool {
    let feed_result = if !ctx.pre_speech_buffer.is_empty() {
        let mut combined = Vec::with_capacity(ctx.pre_speech_buffer.len() + samples.len());
        combined.extend(ctx.pre_speech_buffer.drain(..));
        combined.extend_from_slice(samples);
        ctx.recognizer.feed_pcm(&combined)
    } else {
        ctx.recognizer.feed_pcm(samples)
    };

    match feed_result {
        Ok(Some(partial)) => {
            if !partial.is_empty() && partial != *ctx.last_partial_text {
                debug!("[语音会话] 实时流式识别出字: \"{}\"", partial);
                *ctx.last_partial_text = partial.clone();
                if ctx.real_time_preview
                    && let Err(std::sync::mpsc::TrySendError::Disconnected(_)) =
                        ctx.event_tx.try_send(VoiceEvent::PartialText(partial))
                {
                    info!("[语音会话] 外部事件通道已关闭，退出录音循环");
                    return false;
                }
            }
        }
        Ok(None) => {}
        Err(e) => {
            warn!("[语音会话] 语音识别推理遇到异常: {}", e);
            let _ = send_critical_event(ctx.event_tx, VoiceEvent::Error(e.to_string()));
            return false;
        }
    }

    true
}

/// 文本提取与 ITN 规整全链路审计指标
pub(super) struct TextExtractionAudit {
    /// ASR 模型推理输出的原始文本
    pub raw_text: String,
    /// 经标点策略与 ITN 规整后的最终输出文本
    pub final_text: String,
    /// ASR 模型 `finish()` 推理耗时（毫秒）
    pub asr_ms: u128,
    /// 标点过滤与 ITN 规则清洗耗时（毫秒）
    pub itn_ms: u128,
}

/// 提取最终整句识别文字、执行 ITN 规整并收集全链路审计指标
pub(super) fn extract_final_text_with_audit(
    recognizer: &mut dyn VoiceRecognizer,
    auto_punctuation: bool,
    itn_config: &waylan_config::VoiceItnConfig,
) -> Result<TextExtractionAudit, crate::VoiceError> {
    let asr_start = Instant::now();
    let raw_text = recognizer.finish()?;
    let asr_ms = asr_start.elapsed().as_millis();

    if raw_text.is_empty() {
        return Ok(TextExtractionAudit {
            raw_text,
            final_text: String::new(),
            asr_ms,
            itn_ms: 0,
        });
    }

    let itn_start = Instant::now();
    // SenseVoice-Small 与 Fun-ASR-Nano 端到端原生自带标点；
    // 若用户显式关闭自动标点，则滤除标点符号直接输出纯字符
    let punct_filtered = if auto_punctuation {
        raw_text.clone()
    } else {
        raw_text
            .chars()
            .filter(|c| {
                !matches!(
                    c,
                    '。' | '，' | '！' | '？' | '；' | '：' | ',' | '.' | '?' | '!' | ';' | ':'
                )
            })
            .collect()
    };

    let final_text = crate::itn::normalize_voice_text(&punct_filtered, itn_config);
    let itn_ms = itn_start.elapsed().as_millis();

    Ok(TextExtractionAudit {
        raw_text,
        final_text,
        asr_ms,
        itn_ms,
    })
}

/// 提取最终整句识别文字并按需进行 ITN 规整（供单元测试直接校验）
#[cfg(test)]
pub(super) fn extract_final_text(
    recognizer: &mut dyn VoiceRecognizer,
    auto_punctuation: bool,
    itn_config: &waylan_config::VoiceItnConfig,
) -> Result<String, crate::VoiceError> {
    extract_final_text_with_audit(recognizer, auto_punctuation, itn_config).map(|a| a.final_text)
}
