use super::*;

#[test]
fn test_missing_model_fails_closed_without_fake_text() {
    let mut recognizer = OfflineVoiceRecognizer::unavailable_for_test();
    assert!(!recognizer.is_ready());
    assert!(matches!(
        recognizer.feed_pcm(&[0.0; 160]),
        Err(VoiceError::RecognizerUnavailable { .. })
    ));
    assert!(matches!(
        recognizer.finish(),
        Err(VoiceError::RecognizerUnavailable { .. })
    ));
}

#[test]
fn test_offline_model_type_properties() {
    assert!(OfflineModelType::SenseVoice.has_native_punctuation());
    assert!(OfflineModelType::FunAsrNano.has_native_punctuation());
    assert!(OfflineModelType::Qwen3Asr.has_native_punctuation());
    assert_eq!(OfflineModelType::default(), OfflineModelType::SenseVoice);
}

#[test]
fn test_is_offline_model_dir_complete_matches_all_architectures() {
    let dir = tempfile::tempdir().unwrap();
    let sv_dir = dir.path().join("sensevoice");
    std::fs::create_dir_all(&sv_dir).unwrap();
    assert!(!is_offline_model_dir_complete(
        &sv_dir,
        OfflineModelType::SenseVoice
    ));
    std::fs::write(sv_dir.join("model.safetensors"), b"stub").unwrap();
    assert!(!is_offline_model_dir_complete(
        &sv_dir,
        OfflineModelType::SenseVoice
    ));
    std::fs::write(sv_dir.join("tokens.txt"), b"stub").unwrap();
    assert!(is_offline_model_dir_complete(
        &sv_dir,
        OfflineModelType::SenseVoice
    ));

    let qwen_dir = dir.path().join("qwen3-asr");
    std::fs::create_dir_all(&qwen_dir).unwrap();
    std::fs::write(qwen_dir.join("model.safetensors"), b"stub").unwrap();
    assert!(!is_offline_model_dir_complete(
        &qwen_dir,
        OfflineModelType::Qwen3Asr
    ));
    std::fs::write(qwen_dir.join("tokenizer.json"), b"stub").unwrap();
    assert!(is_offline_model_dir_complete(
        &qwen_dir,
        OfflineModelType::Qwen3Asr
    ));

    let qwen_bpe_dir = dir.path().join("qwen3-asr-bpe");
    std::fs::create_dir_all(&qwen_bpe_dir).unwrap();
    std::fs::write(qwen_bpe_dir.join("model.safetensors"), b"stub").unwrap();
    std::fs::write(qwen_bpe_dir.join("vocab.json"), b"{}").unwrap();
    assert!(!is_offline_model_dir_complete(
        &qwen_bpe_dir,
        OfflineModelType::Qwen3Asr
    ));
    std::fs::write(qwen_bpe_dir.join("merges.txt"), b"#version: 0.2\n").unwrap();
    assert!(is_offline_model_dir_complete(
        &qwen_bpe_dir,
        OfflineModelType::Qwen3Asr
    ));
}

#[test]
fn test_qwen3_asr_e2e_zh_wav_if_model_present() {
    let home = match std::env::var("HOME") {
        Ok(h) => PathBuf::from(h),
        Err(_) => return,
    };
    let model_dir = home.join(".local/share/waylan/models/asr/qwen3-asr-0.6b-hf");
    let wav_path = home.join(".local/share/waylan/models/asr/sensevoice-small/test_wavs/zh.wav");
    if !model_dir.join("model.safetensors").exists() || !wav_path.exists() {
        return;
    }

    let wav_bytes = std::fs::read(&wav_path).unwrap();
    assert!(wav_bytes.len() > 44);
    let pcm: Vec<f32> = wav_bytes[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c) as f32 / 32768.0)
        .collect();

    for (device, precision) in [
        (
            waylan_config::InferenceDevice::Cpu,
            waylan_config::InferencePrecision::Int8,
        ),
        (
            waylan_config::InferenceDevice::Gpu,
            waylan_config::InferencePrecision::Int8,
        ),
    ] {
        let cfg = OfflineAsrConfig {
            model_type: OfflineModelType::Qwen3Asr,
            model_dir: Some(model_dir.to_string_lossy().into_owned()),
            device,
            precision,
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        let mut rec = OfflineVoiceRecognizer::new(cfg);
        assert!(rec.is_ready(), "Qwen3-ASR 应成功初始化");
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        rec.feed_pcm(&pcm).unwrap();
        let text = rec.finish().unwrap();
        let infer_ms = t1.elapsed().as_secs_f64() * 1000.0;

        log::info!(
            "[Benchmark] device={device:?}, precision={precision:?}, load={load_ms:.1}ms, infer={infer_ms:.1}ms, text={text:?}"
        );
        assert_eq!(text, "開放時間：早上九點至下午五點。");
    }
}

#[test]
#[ignore = "需要本地 Qwen3-ASR 模型权重与 /tmp/cs_wavs 测试音频"]
fn bench_qwen3_asr_codeswitch_samples() {
    let home = std::env::var("HOME").expect("读取 HOME 环境变量");
    let model_dir =
        std::path::PathBuf::from(&home).join(".local/share/waylan/models/asr/qwen3-asr-0.6b-hf");
    if !model_dir.exists() {
        return;
    }

    let mut samples = vec![
        (
            "zh.wav".to_string(),
            std::path::PathBuf::from(&home)
                .join(".local/share/waylan/models/asr/sensevoice-small/test_wavs/zh.wav"),
        ),
        (
            "cantonese.wav".to_string(),
            std::path::PathBuf::from(&home)
                .join(".local/share/waylan/models/asr/qwen3-asr/test_wavs/cantonese.wav"),
        ),
    ];

    for name in ["cs_dev.wav", "cs_meeting.wav", "cs_ai.wav", "cs_daily.wav"] {
        let path = std::path::PathBuf::from("/tmp/cs_wavs").join(name);
        if path.exists() {
            samples.push((name.to_string(), path));
        }
    }

    let mut lines = Vec::new();
    for (device, label) in [
        (waylan_config::InferenceDevice::Cpu, "Burn-CPU-Fast"),
        (waylan_config::InferenceDevice::Gpu, "Burn-GPU-Int8"),
    ] {
        let cfg = OfflineAsrConfig {
            model_type: OfflineModelType::Qwen3Asr,
            model_dir: Some(model_dir.to_string_lossy().into_owned()),
            device,
            precision: waylan_config::InferencePrecision::Int8,
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        let mut rec = OfflineVoiceRecognizer::new(cfg);
        assert!(rec.is_ready(), "{label} 应成功初始化");
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let load_line = format!("[CS-Bench] {label} load={load_ms:.1}ms");
        log::info!("{load_line}");
        lines.push(load_line);

        for (name, wav_path) in &samples {
            let Ok(bytes) = std::fs::read(wav_path) else {
                continue;
            };
            let (chunks, _) = bytes[44..].as_chunks::<2>();
            let pcm: Vec<f32> = chunks
                .iter()
                .map(|&c| i16::from_le_bytes(c) as f32 / 32768.0)
                .collect();
            let t1 = std::time::Instant::now();
            rec.feed_pcm(&pcm).expect("写入音频失败");
            let text = rec.finish().expect("识别失败");
            let infer_ms = t1.elapsed().as_secs_f64() * 1000.0;
            let row =
                format!("[CS-Bench] {label} | {name} | infer={infer_ms:.1}ms | text={text:?}");
            log::info!("{row}");
            lines.push(row);
        }
    }
    std::fs::write("/tmp/cs_bench_results.txt", lines.join("\n")).expect("写入基准结果文件失败");
}

#[test]
#[ignore = "仅测 Burn-CPU-Fast 耗时、RSS 与 CPU 占用"]
fn bench_qwen3_cpu_only_zh_wav() {
    let home = std::env::var("HOME").expect("读取 HOME 环境变量");
    let model_dir =
        std::path::PathBuf::from(&home).join(".local/share/waylan/models/asr/qwen3-asr-0.6b-hf");
    let wav_path = std::path::PathBuf::from(&home)
        .join(".local/share/waylan/models/asr/sensevoice-small/test_wavs/zh.wav");
    if !model_dir.exists() || !wav_path.exists() {
        return;
    }
    let bytes = std::fs::read(&wav_path).expect("读取音频失败");
    let (chunks, _) = bytes[44..].as_chunks::<2>();
    let pcm: Vec<f32> = chunks
        .iter()
        .map(|&c| i16::from_le_bytes(c) as f32 / 32768.0)
        .collect();

    let cfg = OfflineAsrConfig {
        model_type: OfflineModelType::Qwen3Asr,
        model_dir: Some(model_dir.to_string_lossy().into_owned()),
        device: waylan_config::InferenceDevice::Cpu,
        precision: waylan_config::InferencePrecision::Int8,
        ..Default::default()
    };
    let t0 = std::time::Instant::now();
    let mut rec = OfflineVoiceRecognizer::new(cfg);
    assert!(rec.is_ready(), "Burn-CPU-Fast 应初始化成功");
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = std::time::Instant::now();
    rec.feed_pcm(&pcm).expect("写入音频失败");
    let text = rec.finish().expect("识别失败");
    let infer_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(text, "開放時間：早上九點至下午五點。");
    std::fs::write(
        "/tmp/cpu_only_bench.txt",
        format!("load={load_ms:.1}ms, infer={infer_ms:.1}ms, text={text:?}\n"),
    )
    .expect("写入结果失败");
}
