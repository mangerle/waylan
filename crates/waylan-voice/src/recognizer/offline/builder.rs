//! 基于 `burn` 的离线 ASR 识别器实例装配构建器（阶段四接入具体模型网络）

use log::info;
use waylan_config::OfflineAsrConfig;

use super::detector::DetectedOfflineModel;
use crate::burn_rt::{ResolvedComputeDevice, resolve_compute_device};

/// 离线 Burn 模型运行时句柄（阶段四接入 Qwen3-ASR / Fun-ASR-Nano / SenseVoice 网络实现）
pub(super) struct BurnOfflineEngine {
    #[allow(dead_code)]
    device: ResolvedComputeDevice,
}

/// 根据探测到的模型文件与设备策略准备 Burn 离线识别器底座
pub(super) fn create_offline_recognizer(
    detected: &DetectedOfflineModel,
    config: &OfflineAsrConfig,
) -> Option<BurnOfflineEngine> {
    let device = resolve_compute_device(config.device);
    match detected {
        DetectedOfflineModel::SenseVoice { .. }
        | DetectedOfflineModel::FunAsrNano { .. }
        | DetectedOfflineModel::Qwen3Asr { .. } => {
            info!(
                "[本地 ASR] 已探测到 {} safetensors/burnpack 权重并就绪计算设备 ({:?})，等待阶段四模型前向网络接入",
                config.model_type.as_str(),
                device
            );
            let _ = device;
            None
        }
    }
}
