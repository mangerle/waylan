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
    assert!(!OfflineModelType::FireRedAsr2.has_native_punctuation());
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
    std::fs::write(sv_dir.join("model.int8.onnx"), b"stub").unwrap();
    assert!(!is_offline_model_dir_complete(
        &sv_dir,
        OfflineModelType::SenseVoice
    ));
    std::fs::write(sv_dir.join("tokens.txt"), b"stub").unwrap();
    assert!(is_offline_model_dir_complete(
        &sv_dir,
        OfflineModelType::SenseVoice
    ));

    let fr_dir = dir.path().join("firered");
    std::fs::create_dir_all(&fr_dir).unwrap();
    std::fs::write(fr_dir.join("tokens.txt"), b"stub").unwrap();
    std::fs::write(fr_dir.join("encoder.onnx"), b"stub").unwrap();
    assert!(!is_offline_model_dir_complete(
        &fr_dir,
        OfflineModelType::FireRedAsr2
    ));
    std::fs::write(fr_dir.join("decoder.onnx"), b"stub").unwrap();
    assert!(is_offline_model_dir_complete(
        &fr_dir,
        OfflineModelType::FireRedAsr2
    ));
}
