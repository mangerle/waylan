use super::pipeline::{
    extract_final_text, handle_stop_and_commit, handle_warmup_stop_and_commit,
    process_recognition_feed, push_bounded_samples, push_pre_speech_silence,
};
use super::types::{
    PRE_SPEECH_BUFFER_CAPACITY, RecognitionFeedContext, StopCommitContext, WarmupStopCommitContext,
};
use super::*;
use crate::afe::AudioFrontEndPipeline;
use crate::recognizer::{MockVoiceRecognizer, VoiceRecognizer};
use std::collections::VecDeque;
use waylan_config::VoiceConfig;

#[test]
fn test_voice_session_controller_degraded_mode() {
    // 手动构造一个工作线程派生失败时的降级控制器实例
    let (cmd_tx, _cmd_rx) = sync_channel::<WorkerCommand>(1);
    let mut controller = VoiceSessionController {
        active_session_id: Arc::new(AtomicU64::new(0)),
        next_session_id: 1,
        shutdown_requested: Arc::new(AtomicBool::new(false)),
        cmd_tx,
        worker_handle: None,
    };

    // 验证处于降级模式时的各项接口安全表现
    assert!(
        !controller.is_recording(),
        "降级状态下录音状态应始终为 false"
    );

    let (event_tx, _event_rx) = sync_channel::<VoiceEvent>(4);
    let start_res = controller.start(VoiceSessionOptions::default(), event_tx);
    assert!(
        start_res.is_err(),
        "后台线程缺失时 start 应返回安全降级错误"
    );

    // 验证 stop 和 cancel 操作在降级模式下安全无副作用、不引发 panic
    controller.stop_and_commit();
    controller.cancel();
}

#[test]
fn test_push_pre_speech_silence_capacity_limit() {
    let mut buffer = VecDeque::new();
    let chunk1 = vec![0.1; 2000];
    push_pre_speech_silence(&mut buffer, &chunk1);
    assert_eq!(buffer.len(), 2000);

    let chunk2 = vec![0.2; 12_000];
    push_pre_speech_silence(&mut buffer, &chunk2);
    // 总计 14000 采样，超过 12800，应被限制在 PRE_SPEECH_BUFFER_CAPACITY (12800)
    assert_eq!(buffer.len(), PRE_SPEECH_BUFFER_CAPACITY);
}

#[test]
fn test_process_recognition_feed_drains_buffer() {
    let mut recognizer = MockVoiceRecognizer::new();
    let mut pre_buffer = VecDeque::from(vec![0.05; 1000]);
    let mut last_partial = String::new();
    let (tx, _rx) = sync_channel(16);

    let chunk = vec![0.1; 500];
    let res = process_recognition_feed(
        RecognitionFeedContext {
            recognizer: &mut recognizer,
            pre_speech_buffer: &mut pre_buffer,
            last_partial_text: &mut last_partial,
            event_tx: &tx,
            real_time_preview: true,
        },
        &chunk,
    );

    assert!(res);
    // 预缓冲区应被全部取走注入识别器
    assert!(pre_buffer.is_empty());
}

#[test]
fn test_extract_final_text_punctuation() {
    let itn_cfg = waylan_config::VoiceItnConfig::default();
    let mut recognizer = MockVoiceRecognizer::new();
    let text = extract_final_text(&mut recognizer, true, &itn_cfg).expect("应返回正常识别文本");
    assert_eq!(text, "微澜语音输入");

    // 模拟自带标点的识别器输出验证自动标点与滤除标点
    struct PunctMockRecognizer;
    impl VoiceRecognizer for PunctMockRecognizer {
        fn feed_pcm(
            &mut self,
            _samples: &[f32],
        ) -> Result<Option<String>, crate::error::VoiceError> {
            Ok(None)
        }
        fn finish(&mut self) -> Result<String, crate::error::VoiceError> {
            Ok("你好，微澜语音输入！".to_string())
        }
        fn reset(&mut self) {}
    }

    let mut punct_rec = PunctMockRecognizer;
    let with_punct = extract_final_text(&mut punct_rec, true, &itn_cfg).expect("应保留原始标点");
    assert_eq!(with_punct, "你好，微澜语音输入！");

    let mut punct_rec2 = PunctMockRecognizer;
    let stripped = extract_final_text(&mut punct_rec2, false, &itn_cfg).expect("应滤除标点符号");
    assert_eq!(stripped, "你好微澜语音输入");
}

#[test]
fn test_voice_session_controller_unload_models() {
    let (cmd_tx, cmd_rx) = sync_channel::<WorkerCommand>(4);
    let dummy_handle = thread::spawn(|| {});
    let controller = VoiceSessionController {
        active_session_id: Arc::new(AtomicU64::new(0)),
        next_session_id: 1,
        shutdown_requested: Arc::new(AtomicBool::new(false)),
        cmd_tx,
        worker_handle: Some(dummy_handle),
    };

    controller.unload_models();
    // 验证通道已收到 UnloadModels 指令
    let received = cmd_rx.try_recv();
    assert!(matches!(received, Ok(WorkerCommand::UnloadModels)));
}

#[test]
fn test_handle_stop_and_commit_drains_audio_and_flushes_silence() {
    let (mut pcm_tx, mut pcm_rx) = crate::ring_buffer::pcm_ring_buffer(8192);
    // 模拟松开按键瞬间，环形缓冲区中积压了 2 帧有效音频
    assert_eq!(pcm_tx.push_slice(&vec![0.1; 1600]), 1600);
    assert_eq!(pcm_tx.push_slice(&vec![0.2; 1600]), 1600);
    drop(pcm_tx);

    let (event_tx, event_rx) = sync_channel::<VoiceEvent>(16);
    let mut recognizer = MockVoiceRecognizer::new();
    let voice_cfg = VoiceConfig::default();
    let mut afe = AudioFrontEndPipeline::new(&voice_cfg.afe);
    let mut pre_speech = VecDeque::new();
    let mut last_partial = String::new();
    let active_session_id = Arc::new(AtomicU64::new(7));

    let ctx = StopCommitContext {
        session_id: 7,
        capture: None,
        pcm_rx: &mut pcm_rx,
        recognizer: &mut recognizer,
        afe: &mut afe,
        pre_speech_buffer: &mut pre_speech,
        last_partial_text: &mut last_partial,
        has_speech_in_segment: true,
        capture_mode: VoiceCaptureMode::PushToTalk,
        audio_duration_ms: 200,
        voice_config: &voice_cfg,
        event_tx: &event_tx,
        active_session_id: &active_session_id,
    };

    handle_stop_and_commit(ctx);

    // 验证环形缓冲区内积压音频已被彻底排空
    assert!(pcm_rx.is_empty(), "音频环形缓冲区中的采样应已被全部排空");

    // 验证活跃标志已安全复位
    assert_eq!(active_session_id.load(Ordering::Acquire), 0);

    // 验证成功收到包含文本的 FinalCommit 事件
    let mut final_commit_received = false;
    while let Ok(evt) = event_rx.try_recv() {
        if let VoiceEvent::FinalCommit(text) = evt {
            assert!(!text.is_empty(), "结算文本不应为空");
            final_commit_received = true;
        }
    }
    assert!(final_commit_received, "必须收到 FinalCommit 终态事件");
}

#[test]
fn test_stale_session_cannot_clear_newer_active_session() {
    let active_session_id = Arc::new(AtomicU64::new(2));
    clear_session_if_matches(&active_session_id, 1);
    assert_eq!(active_session_id.load(Ordering::Acquire), 2);
    clear_session_if_matches(&active_session_id, 2);
    assert_eq!(active_session_id.load(Ordering::Acquire), 0);
}

#[test]
fn test_voice_session_controller_shutdown_without_deadlock() {
    // 构造控制器并在常驻工作线程中模拟收到 Shutdown 命令平滑退场
    let controller = VoiceSessionController::try_new();
    if let Ok(mut c) = controller {
        assert!(!c.is_recording());
        // 显式主动停机
        let start = std::time::Instant::now();
        c.shutdown();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "空闲语音工作线程的析构必须在 2 秒内完成"
        );
        assert!(!c.is_recording());
        // 验证多次 shutdown 具备幂等性
        c.shutdown();
        // drop 发生时自动委托 shutdown，测试其在微秒内顺利退场绝不死锁
        drop(c);
    }
}

#[test]
fn test_stop_and_commit_command_reaches_worker() {
    let (cmd_tx, cmd_rx) = sync_channel::<WorkerCommand>(4);
    let (seen_tx, seen_rx) = sync_channel::<u64>(1);
    let active_session_id = Arc::new(AtomicU64::new(42));
    let worker = thread::spawn(move || {
        if let Ok(WorkerCommand::StopAndCommit { session_id }) = cmd_rx.recv() {
            let _ = seen_tx.send(session_id);
        }
        // 模拟工作线程后续退出，避免控制器 Drop 时 join 永久阻塞
        let _ = cmd_rx.recv();
    });

    let mut controller = VoiceSessionController {
        active_session_id,
        next_session_id: 43,
        shutdown_requested: Arc::new(AtomicBool::new(false)),
        cmd_tx,
        worker_handle: Some(worker),
    };
    controller.stop_and_commit();
    assert_eq!(
        seen_rx.recv_timeout(std::time::Duration::from_secs(1)),
        Ok(42),
        "停止录音时必须先确保携带当前会话 ID 的 StopAndCommit 命令送达工作线程"
    );
    controller.shutdown();
}

#[test]
fn test_push_bounded_samples_evicts_oldest() {
    let mut buf = VecDeque::new();
    push_bounded_samples(&mut buf, &[1.0, 2.0, 3.0], 4);
    assert_eq!(buf.iter().copied().collect::<Vec<_>>(), vec![1.0, 2.0, 3.0]);

    push_bounded_samples(&mut buf, &[4.0, 5.0, 6.0], 4);
    assert_eq!(
        buf.iter().copied().collect::<Vec<_>>(),
        vec![3.0, 4.0, 5.0, 6.0]
    );
}

#[test]
fn test_warmup_stop_and_commit_processes_buffered_audio_after_model_ready() {
    let (mut pcm_tx, mut pcm_rx) = crate::ring_buffer::pcm_ring_buffer(8192);
    assert_eq!(pcm_tx.push_slice(&vec![0.15; 1600]), 1600);
    drop(pcm_tx);

    let (event_tx, event_rx) = sync_channel::<VoiceEvent>(16);
    let mut voice_cfg = VoiceConfig {
        engine_type: waylan_config::VoiceEngineType::Mock,
        ..Default::default()
    };
    voice_cfg.vad.vad_type = waylan_config::VadModelType::Energy;

    let mut cache = super::model_cache::WorkerModelCache::default();
    cache.prepare_afe(&voice_cfg);
    let _ = cache.begin_or_poll_models(&voice_cfg);

    let mut warmup_buffer = VecDeque::from(vec![0.1; 1600]);
    let active_session_id = Arc::new(AtomicU64::new(9));
    let shutdown_requested = Arc::new(AtomicBool::new(false));

    handle_warmup_stop_and_commit(WarmupStopCommitContext {
        session_id: 9,
        capture: None,
        pcm_rx: &mut pcm_rx,
        cache: &mut cache,
        warmup_buffer: &mut warmup_buffer,
        voice_config: &voice_cfg,
        event_tx: &event_tx,
        active_session_id: &active_session_id,
        shutdown_requested: &shutdown_requested,
    });

    assert!(pcm_rx.is_empty(), "预热阶段收尾后环形缓冲区应已排空");
    assert_eq!(active_session_id.load(Ordering::Acquire), 0);

    let mut final_commit_received = false;
    while let Ok(evt) = event_rx.try_recv() {
        if let VoiceEvent::FinalCommit(text) = evt {
            assert!(!text.is_empty(), "预热阶段提前停止也应正常识别并上屏");
            final_commit_received = true;
        }
    }
    assert!(final_commit_received, "必须收到 FinalCommit 终态事件");
}

#[test]
fn test_handle_stop_and_commit_skips_pure_noise_without_speech() {
    let (mut pcm_tx, mut pcm_rx) = crate::ring_buffer::pcm_ring_buffer(8192);
    // 模拟仅余极微弱底噪采样（未达到有效语音能量门限）
    assert_eq!(pcm_tx.push_slice(&vec![0.0005; 1600]), 1600);
    drop(pcm_tx);

    let (event_tx, event_rx) = sync_channel::<VoiceEvent>(16);
    let mut recognizer = MockVoiceRecognizer::new();
    let voice_cfg = VoiceConfig::default();
    let mut afe = AudioFrontEndPipeline::new(&voice_cfg.afe);
    let mut pre_speech = VecDeque::from(vec![0.0005; 800]);
    let mut last_partial = String::new();
    let active_session_id = Arc::new(AtomicU64::new(11));

    handle_stop_and_commit(StopCommitContext {
        session_id: 11,
        capture: None,
        pcm_rx: &mut pcm_rx,
        recognizer: &mut recognizer,
        afe: &mut afe,
        pre_speech_buffer: &mut pre_speech,
        last_partial_text: &mut last_partial,
        has_speech_in_segment: false,
        capture_mode: VoiceCaptureMode::PushToTalk,
        audio_duration_ms: 100,
        voice_config: &voice_cfg,
        event_tx: &event_tx,
        active_session_id: &active_session_id,
    });

    assert!(pcm_rx.is_empty());
    assert_eq!(active_session_id.load(Ordering::Acquire), 0);
    let mut empty_commit_received = false;
    while let Ok(evt) = event_rx.try_recv() {
        if let VoiceEvent::FinalCommit(text) = evt {
            assert!(text.is_empty(), "纯底噪应被防幻觉守门拦截并提交空文本");
            empty_commit_received = true;
        }
    }
    assert!(empty_commit_received, "应发送空 FinalCommit 结束会话");
}
