//! 本地端侧离线语音识别器（基于纯 Rust `burn` 引擎支持 Qwen3-ASR / Fun-ASR-Nano / SenseVoice-Small）

#[cfg(feature = "full-runtime")]
mod builder;
mod detector;
#[cfg(feature = "full-runtime")]
mod llm_config;
#[cfg(feature = "full-runtime")]
mod llm_decoder;
#[cfg(feature = "full-runtime")]
mod llm_ops;
#[cfg(feature = "full-runtime")]
mod q8_kernel;
#[cfg(feature = "full-runtime")]
mod q8_pack;
#[cfg(feature = "full-runtime")]
mod q8_pool;
#[cfg(feature = "full-runtime")]
mod q8_simd;
#[cfg(feature = "full-runtime")]
mod q8_vec_ops;
#[cfg(feature = "full-runtime")]
mod qwen3_asr;
#[cfg(feature = "full-runtime")]
mod qwen3_cpu_fast;
#[cfg(feature = "full-runtime")]
mod qwen3_cpu_loader;
#[cfg(feature = "full-runtime")]
mod qwen3_encoder;
#[cfg(all(feature = "full-runtime", test))]
mod tests;

#[cfg(feature = "full-runtime")]
use std::path::PathBuf;

#[cfg(feature = "full-runtime")]
use builder::{BurnOfflineEngine, create_offline_recognizer};
#[cfg(feature = "full-runtime")]
use log::{info, warn};
#[cfg(feature = "full-runtime")]
use waylan_config::{OfflineAsrConfig, OfflineModelType};

#[cfg(feature = "full-runtime")]
use super::traits::VoiceRecognizer;
#[cfg(feature = "full-runtime")]
use crate::error::VoiceError;
#[cfg(feature = "full-runtime")]
use detector::detect_offline_files;

pub use detector::{
    infer_offline_model_type, is_offline_model_dir_complete, resolve_asr_model_dir,
};

/// 本地端侧离线语音识别器单次录音最大缓冲采样点数量（16kHz * 5分钟，与云端保持一致防止 OOM）
#[cfg(feature = "full-runtime")]
const MAX_OFFLINE_PCM_SAMPLES: usize = 16_000 * 60 * 5;

/// 本地端侧离线语音识别器（基于纯 Rust `burn` 引擎）
#[cfg(feature = "full-runtime")]
pub struct OfflineVoiceRecognizer {
    /// 配置参数
    config: OfflineAsrConfig,
    /// 模型所在根目录解析后的绝对路径
    resolved_model_dir: Option<PathBuf>,
    /// 是否检测到完整的模型权重文件集合
    models_ready: bool,
    /// 活跃的 Burn 离线识别器实例
    recognizer: Option<BurnOfflineEngine>,
    /// 录音期间累计采集的 16kHz 单声道 PCM 样本
    accumulated_pcm: Vec<f32>,
}

#[cfg(feature = "full-runtime")]
impl OfflineVoiceRecognizer {
    /// 创建本地离线识别器并校验模型权重完整性
    pub fn new(config: OfflineAsrConfig) -> Self {
        let resolved_dir = resolve_asr_model_dir(config.model_dir.as_deref(), config.model_type);
        let mut models_ready = false;
        let mut recognizer = None;

        if let Some(ref path) = resolved_dir {
            if let Some(detected) = detect_offline_files(path, config.model_type) {
                info!(
                    "[本地 ASR] 检测到完整本地离线模型 (类型: {}, 目录: {:?})",
                    config.model_type.as_str(),
                    path
                );
                models_ready = true;
                if let Some(rec) = create_offline_recognizer(&detected, &config) {
                    recognizer = Some(rec);
                } else {
                    warn!(
                        "[本地 ASR] 模型文件已找到，但当前离线推理网络尚未就绪；本次语音输入将明确报错而非伪造文本"
                    );
                }
            } else {
                warn!(
                    "[本地 ASR] 模型目录 {:?} 缺少 {} 必要权重文件",
                    path,
                    config.model_type.as_str()
                );
            }
        } else {
            info!("[本地 ASR] 未检测到已下载的本地 ASR 模型，语音输入将返回明确错误");
        }

        Self {
            config,
            resolved_model_dir: resolved_dir,
            models_ready,
            recognizer,
            accumulated_pcm: Vec::new(),
        }
    }

    /// 生成模型不可用错误
    fn unavailable_error(&self) -> VoiceError {
        let reason = match self.resolved_model_dir {
            Some(ref path) => format!(
                "模型目录 {} 缺少 {} 必要权重文件，或识别器初始化失败",
                path.display(),
                self.config.model_type.as_str()
            ),
            None => format!(
                "未找到本地离线 ASR 模型 ({})，请先在设置中心下载或导入模型",
                self.config.model_type.as_str()
            ),
        };
        VoiceError::RecognizerUnavailable { reason }
    }

    /// 模型文件是否已就绪
    pub fn is_models_ready(&self) -> bool {
        self.models_ready
    }

    /// 构造一个确定缺少模型的识别器实例（仅用于验证失败关闭契约）
    #[cfg(test)]
    pub(crate) fn unavailable_for_test() -> Self {
        Self {
            config: OfflineAsrConfig::default(),
            resolved_model_dir: None,
            models_ready: false,
            recognizer: None,
            accumulated_pcm: Vec::new(),
        }
    }

    /// 获取解析后的模型所在目录路径
    pub fn resolved_model_dir(&self) -> Option<&PathBuf> {
        self.resolved_model_dir.as_ref()
    }

    /// 获取当前加载的模型架构类型
    pub fn model_type(&self) -> OfflineModelType {
        self.config.model_type
    }
}

#[cfg(feature = "full-runtime")]
impl VoiceRecognizer for OfflineVoiceRecognizer {
    fn is_ready(&self) -> bool {
        self.recognizer.is_some()
    }

    fn feed_pcm(&mut self, samples: &[f32]) -> Result<Option<String>, VoiceError> {
        if self.recognizer.is_none() {
            return Err(self.unavailable_error());
        }
        // SenseVoice 与 Fun-ASR-Nano 均为整段非流式模型，录音期间缓冲累加样本（设 5 分钟防爆内存上限）
        let remaining = MAX_OFFLINE_PCM_SAMPLES.saturating_sub(self.accumulated_pcm.len());
        if remaining == 0 {
            return Ok(None);
        }
        let accept = remaining.min(samples.len());
        self.accumulated_pcm.extend_from_slice(&samples[..accept]);
        Ok(None)
    }

    fn finish(&mut self) -> Result<String, VoiceError> {
        let Some(recognizer) = &self.recognizer else {
            return Err(self.unavailable_error());
        };

        let result = recognizer.transcribe(&self.accumulated_pcm);
        self.accumulated_pcm.clear();
        result
    }

    fn reset(&mut self) {
        self.accumulated_pcm.clear();
    }
}
