use super::*;
use std::sync::mpsc::sync_channel;
use waylan_core::input::*;

#[test]
fn test_voice_interaction_manager_initial_state() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    assert!(!mgr.is_active());
    assert!(!mgr.is_recording());
    assert!(!mgr.is_finalizing());
    assert!(mgr.poll_events().is_none());

    mgr.clear_state();
    assert!(!mgr.is_active());
}

#[test]
fn test_voice_interaction_manager_poll_events() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    let (tx, rx) = sync_channel(16);
    mgr.state = VoiceSessionState::ToggleRecording { rx };

    // 1. 测试波形与文案更新
    tx.send(VoiceEvent::WaveformUpdated {
        volume: 0.5,
        waveform: "||||".to_string(),
    })
    .unwrap();
    assert!(mgr.poll_events().is_none());
    assert_eq!(mgr.waveform.as_deref(), Some("||||"));
    assert_eq!(mgr.display_text.as_deref(), Some("正在聆听中..."));

    // 2. 测试流式预览文字
    tx.send(VoiceEvent::PartialText("测试预览".to_string()))
        .unwrap();
    assert!(mgr.poll_events().is_none());
    assert_eq!(mgr.partial_text.as_deref(), Some("测试预览"));

    // 3. 测试自动分句提交
    tx.send(VoiceEvent::SegmentCommit("分句一".to_string()))
        .unwrap();
    assert_eq!(mgr.poll_events().as_deref(), Some("分句一"));
    assert!(mgr.partial_text.is_none());

    // 4. 测试最终完成结算：上屏后进入「识别完成」短暂展示态
    tx.send(VoiceEvent::FinalCommit("最终识别文本。".to_string()))
        .unwrap();
    assert_eq!(mgr.poll_events().as_deref(), Some("最终识别文本。"));
    assert!(mgr.is_active());
    assert!(mgr.is_completed());
    assert_eq!(mgr.display_text.as_deref(), Some("识别完成"));
    assert!(matches!(mgr.state, VoiceSessionState::Completed { .. }));
}

#[test]
fn test_voice_interaction_manager_finalize_and_fallback() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    let (tx, rx) = sync_channel(16);
    mgr.state = VoiceSessionState::Finalizing {
        rx,
        start_time: Instant::now(),
        fallback_committed: false,
    };
    mgr.partial_text = Some("保底预览文字".to_string());

    // 当最终结果为空时，自动启用流式预览作为保底上屏，并进入完成提示态
    tx.send(VoiceEvent::FinalCommit("   ".to_string())).unwrap();
    assert_eq!(mgr.poll_events().as_deref(), Some("保底预览文字"));
    assert!(mgr.is_active());
    assert!(mgr.is_completed());
    assert!(!mgr.is_finalizing());
}

#[test]
fn test_voice_interaction_manager_finalize_timeout_fallback() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    let (_tx, rx) = sync_channel(16);
    mgr.state = VoiceSessionState::Finalizing {
        rx,
        // 模拟 16 秒前进入结算（超过默认 Offline 引擎 15 秒超时限制）
        start_time: Instant::now() - Duration::from_secs(16),
        fallback_committed: false,
    };
    mgr.partial_text = Some("超时保底文本".to_string());

    assert_eq!(mgr.poll_events().as_deref(), Some("超时保底文本"));
    assert!(mgr.is_active());
    assert!(mgr.is_completed());
    assert!(!mgr.is_finalizing());
}

#[test]
fn test_voice_interaction_manager_key_interception_during_finalizing() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    let (_tx, rx) = sync_channel(16);
    mgr.config.enabled = true;
    mgr.state = VoiceSessionState::Finalizing {
        rx,
        start_time: Instant::now(),
        fallback_committed: false,
    };

    // 1. 转录结算期间按普通键应被静默拦截
    let action = mgr.handle_key_event(KEY_SPACE, true, 0);
    assert_eq!(action, VoiceKeyAction::Consumed);

    // 2. 转录结算期间按 Esc 键应取消并清理状态
    let action = mgr.handle_key_event(KEY_ESC, true, 0);
    assert_eq!(action, VoiceKeyAction::Consumed);
    assert!(!mgr.is_finalizing());
    assert!(!mgr.is_active());
}

#[test]
fn test_dispatch_voice_key_tracks_consumed_keys() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    let (_tx, rx) = sync_channel(16);
    mgr.config.enabled = true;
    mgr.state = VoiceSessionState::Finalizing {
        rx,
        start_time: Instant::now(),
        fallback_committed: false,
    };
    let mut tracker = ConsumedKeyTracker::new();

    // 结算期间按下空格键被消费，tracker 应记账为按下
    let action = mgr.dispatch_voice_key(VoiceKeyDispatchParams {
        key: KEY_SPACE,
        is_press: true,
        modifiers: 0,
        consumed_keys: &mut tracker,
    });
    assert_eq!(action, VoiceKeyAction::Consumed);
    assert!(tracker.is_consumed(KEY_SPACE));

    // 松开空格键被消费，tracker 应释放该键
    let action_rel = mgr.dispatch_voice_key(VoiceKeyDispatchParams {
        key: KEY_SPACE,
        is_press: false,
        modifiers: 0,
        consumed_keys: &mut tracker,
    });
    assert_eq!(action_rel, VoiceKeyAction::Consumed);
    assert!(!tracker.is_consumed(KEY_SPACE));
}

#[test]
fn test_voice_completed_state_expires_and_interrupts_on_key_press() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    mgr.config.enabled = true;

    // 1. 超过淡出停留窗口后轮询应自动回到 Idle
    mgr.state = VoiceSessionState::Completed {
        start_time: Instant::now() - Duration::from_millis(VOICE_COMPLETED_DISPLAY_MS + 50),
    };
    mgr.display_text = Some("识别完成".to_string());
    assert!(mgr.poll_events().is_none());
    assert!(!mgr.is_active());
    assert!(matches!(mgr.state, VoiceSessionState::Idle));

    // 2. 处于淡出展示期间按下普通按键，应立即打断淡出并放行按键
    mgr.enter_completed_state();
    assert!(mgr.is_completed());
    let action = mgr.handle_key_event(KEY_SPACE, true, 0);
    assert_eq!(action, VoiceKeyAction::PassThrough);
    assert!(!mgr.is_active());
    assert!(matches!(mgr.state, VoiceSessionState::Idle));
}

#[test]
fn test_voice_empty_final_commit_skips_completed_state() {
    let mut mgr = VoiceInteractionManager::new(VoiceConfig::default());
    let (tx, rx) = sync_channel(16);
    mgr.state = VoiceSessionState::Finalizing {
        rx,
        start_time: Instant::now(),
        fallback_committed: false,
    };

    tx.send(VoiceEvent::FinalCommit("   ".to_string())).unwrap();
    assert!(mgr.poll_events().is_none());
    assert!(!mgr.is_active());
    assert!(!mgr.is_completed());
    assert!(matches!(mgr.state, VoiceSessionState::Idle));
}

#[test]
fn test_voice_finalizing_timeout_respects_engine_type() {
    let cloud_cfg = VoiceConfig {
        engine_type: VoiceEngineType::Cloud,
        ..VoiceConfig::default()
    };
    let mut cloud_mgr = VoiceInteractionManager::new(cloud_cfg);
    assert_eq!(cloud_mgr.finalizing_timeout(), Duration::from_secs(47));

    // 云端模式下即使经过 2.5 秒也绝不应被提前清空，直到收到最终提交
    let (tx, rx) = sync_channel(16);
    cloud_mgr.state = VoiceSessionState::Finalizing {
        rx,
        start_time: Instant::now() - Duration::from_millis(2500),
        fallback_committed: false,
    };
    assert!(cloud_mgr.poll_events().is_none());
    assert!(cloud_mgr.is_finalizing());

    tx.send(VoiceEvent::FinalCommit("云端延迟到达结果".to_string()))
        .unwrap();
    assert_eq!(cloud_mgr.poll_events().as_deref(), Some("云端延迟到达结果"));

    let offline_cfg = VoiceConfig {
        engine_type: VoiceEngineType::Offline,
        ..VoiceConfig::default()
    };
    let offline_mgr = VoiceInteractionManager::new(offline_cfg);
    assert_eq!(offline_mgr.finalizing_timeout(), Duration::from_secs(15));

    let mock_cfg = VoiceConfig {
        engine_type: VoiceEngineType::Mock,
        ..VoiceConfig::default()
    };
    let mock_mgr = VoiceInteractionManager::new(mock_cfg);
    assert_eq!(mock_mgr.finalizing_timeout(), Duration::from_secs(2));
}
