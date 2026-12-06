//! 微澜 (WayLan) 语音采集、静音端点检测与语音识别模块
//!
//! # 设计原理
//! - **实现初衷**：为微澜输入法提供独立的音频采集、端点检测 (VAD)、动态波形生成与语音识别 (ASR) 契约。
//! - **核心优势**：纯异步流式设计，与 IBus/Wayland 主输入管道完全解耦，提供零延迟的文字与波形上报通道。
//! - **代价与局限**：依赖 Linux ALSA/PulseAudio/PipeWire 系统音频输入服务。

#[cfg(feature = "full-runtime")]
pub mod afe;
#[cfg(feature = "full-runtime")]
pub mod audio_feat;
#[cfg(feature = "full-runtime")]
pub mod burn_rt;
#[cfg(feature = "full-runtime")]
pub mod capture;
pub mod error;
#[cfg(feature = "full-runtime")]
pub mod interaction;
#[cfg(feature = "full-runtime")]
pub mod itn;
pub mod recognizer;
#[cfg(feature = "full-runtime")]
pub mod ring_buffer;
#[cfg(feature = "full-runtime")]
pub mod session;
#[cfg(feature = "full-runtime")]
pub mod vad;

#[cfg(feature = "full-runtime")]
pub use afe::{AudioFrontEndPipeline, DigitalAgc, HighPassFilter};
#[cfg(feature = "full-runtime")]
pub use capture::{AudioCapture, LinearResampler, TARGET_SAMPLE_RATE};
pub use error::VoiceError;
#[cfg(feature = "full-runtime")]
pub use interaction::{VoiceInteractionManager, VoiceKeyAction};
#[cfg(feature = "full-runtime")]
pub use itn::{
    apply_pangu_spacing, convert_chinese_numbers, filter_filler_words, normalize_voice_text,
};
pub use recognizer::{
    CloudVoiceRecognizer, MockVoiceRecognizer, VoiceRecognizer, encode_pcm_to_wav,
    infer_offline_model_type, test_cloud_profile_connection,
};
#[cfg(feature = "full-runtime")]
pub use recognizer::{OfflineVoiceRecognizer, create_recognizer};
#[cfg(feature = "full-runtime")]
pub use ring_buffer::{
    DEFAULT_RING_CAPACITY, SpscConsumer, SpscProducer, SpscRecvResult, pcm_ring_buffer,
};
#[cfg(feature = "full-runtime")]
pub use session::{VoiceEvent, VoiceSessionController, VoiceSessionOptions};
#[cfg(feature = "full-runtime")]
pub use vad::{
    EnergyVad, ModelVad, VadDetector, VadProcessor, WaveformVisualizer, calculate_rms, create_vad,
};

pub use waylan_config::{
    AudioFrontEndConfig, CloudAsrConfig, CloudProfile, CloudProviderType, InferenceDevice,
    InferencePrecision, OfflineAsrConfig, OfflineModelType, VadConfig, VadModelType, VoiceConfig,
    VoiceEngineType, VoiceInteractionConfig, VoiceItnConfig,
};
pub use waylan_core::VoiceVisualEffect;
