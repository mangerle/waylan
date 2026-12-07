//! 基于 `burn` 的离线 ASR 识别器实例装配构建器

use std::path::Path;
use std::sync::Mutex;

use log::{info, warn};
use waylan_config::OfflineAsrConfig;

use super::detector::DetectedOfflineModel;
use super::llm_config::ResolvedAudioLlmSpec;
use super::qwen3_asr::Qwen3AsrRuntime;
use crate::burn_rt::resolve_compute_device;
use crate::error::VoiceError;

/// 离线 Burn 模型运行时句柄（使用 `Mutex` 满足 `VoiceRecognizer: Sync` 约束）
pub(super) enum BurnOfflineEngine {
    /// Qwen3-ASR 端到端语音识别运行时
    Qwen3Asr(Mutex<Qwen3AsrRuntime>),
}

impl BurnOfflineEngine {
    /// 对累计采集的 16kHz 单声道 PCM 执行离线语音转录
    pub(super) fn transcribe(&self, pcm: &[f32]) -> Result<String, VoiceError> {
        match self {
            Self::Qwen3Asr(runtime) => {
                let guard = runtime.lock().map_err(|e| VoiceError::RecognizerFailed {
                    engine_type: "qwen3-asr".to_string(),
                    message: format!("获取推理运行时锁失败: {e}"),
                })?;
                guard.transcribe_pcm(pcm)
            }
        }
    }
}

/// 根据探测到的模型文件与设备策略装配离线识别器引擎
pub(super) fn create_offline_recognizer(
    detected: &DetectedOfflineModel,
    config: &OfflineAsrConfig,
) -> Option<BurnOfflineEngine> {
    let device = resolve_compute_device(config.device);
    match detected {
        DetectedOfflineModel::Qwen3Asr {
            model,
            tokenizer,
            config: cfg_path,
        } => {
            let model_dir = cfg_path
                .as_deref()
                .and_then(Path::parent)
                .or_else(|| model.parent())?;
            let spec = match ResolvedAudioLlmSpec::from_model_dir(model_dir) {
                Ok(s) => s,
                Err(e) => {
                    warn!("[本地 ASR] 解析 Qwen3-ASR 配置失败: {e}");
                    return None;
                }
            };
            match Qwen3AsrRuntime::load(model, tokenizer, spec, config.precision, &device) {
                Ok(runtime) => {
                    info!(
                        "[本地 ASR] Qwen3-ASR 引擎就绪 (设备: {:?}, 精度: {:?})",
                        device, config.precision
                    );
                    Some(BurnOfflineEngine::Qwen3Asr(Mutex::new(runtime)))
                }
                Err(e) => {
                    warn!("[本地 ASR] 初始化 Qwen3-ASR 运行时失败: {e}");
                    None
                }
            }
        }
        DetectedOfflineModel::SenseVoice { .. } | DetectedOfflineModel::FunAsrNano { .. } => {
            info!(
                "[本地 ASR] 已探测到 {} safetensors/burnpack 权重并就绪计算设备 ({:?})，等待后续网络接入",
                config.model_type.as_str(),
                device
            );
            None
        }
    }
}
