//! 基于 sherpa-onnx 原生驱动的 GTCRN 卷积循环深度降噪器
//!
//! # 设计原理
//! - **实现初衷**：以 523KB 的轻量权重在端侧提供针对各类稳态白噪与混响声的深度抑制；
//! - **原生流式**：直接在 16kHz 单声道 PCM 浮点音频流上运行。

use std::collections::VecDeque;
use std::path::PathBuf;

use log::{info, warn};

use super::{NoiseSuppressor, drain_output_queue};

/// 基于 sherpa-onnx 原生驱动的 SOTA 级 GTCRN 卷积循环深度降噪器 (523KB)
pub struct GtcrnSuppressor {
    denoiser: Option<sherpa_onnx::OnlineSpeechDenoiser>,
    pub(crate) out_queue: VecDeque<f32>,
}

impl GtcrnSuppressor {
    /// 创建 GTCRN 降噪器实例
    pub fn new() -> Self {
        Self::with_model_path(None)
    }

    /// 使用可选已解析模型路径创建 GTCRN 降噪器实例
    pub fn with_model_path(custom_path: Option<&str>) -> Self {
        let model_path = resolve_gtcrn_model_path(custom_path);
        let denoiser = if let Some(ref p) = model_path {
            let mut cfg = sherpa_onnx::OnlineSpeechDenoiserConfig::default();
            cfg.model.gtcrn.model = Some(p.to_string_lossy().to_string());
            cfg.model.num_threads = 1;
            cfg.model.provider = Some("cpu".to_string());
            match sherpa_onnx::OnlineSpeechDenoiser::create(&cfg) {
                Some(d) => {
                    info!(
                        "[音频前端] 成功初始化系统内置 GTCRN 深度降噪神经网络引擎 (523KB, 模型: {:?})",
                        p
                    );
                    Some(d)
                }
                None => {
                    warn!("[音频前端] 初始化 GTCRN 降噪模型失败，将回退为直通模式");
                    None
                }
            }
        } else {
            warn!(
                "[音频前端] 未找到 GTCRN 降噪模型文件 (models/ns/gtcrn/gtcrn_simple.onnx)，将回退为直通模式"
            );
            None
        };

        Self {
            denoiser,
            out_queue: VecDeque::with_capacity(1600),
        }
    }
}

impl Default for GtcrnSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseSuppressor for GtcrnSuppressor {
    fn process(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }

        let Some(ref denoiser) = self.denoiser else {
            return;
        };

        // 将切片送入流式推理，GTCRN 原生在 16kHz 单声道下工作
        let denoised = denoiser.run(samples, 16000);
        if !denoised.samples.is_empty() {
            self.out_queue.extend(denoised.samples);
        }

        drain_output_queue(&mut self.out_queue, samples);
    }

    fn reset(&mut self) {
        if let Some(ref denoiser) = self.denoiser {
            denoiser.reset();
        }
        self.out_queue.clear();
    }
}

/// 解析 GTCRN 模型文件路径（优先使用已注入路径，其次探测本地 `models/`）
pub fn resolve_gtcrn_model_path(custom_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = custom_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        && p.exists()
    {
        return Some(p);
    }
    let rel = PathBuf::from("models/ns/gtcrn/gtcrn_simple.onnx");
    if rel.exists() {
        return Some(rel);
    }
    let up_rel = PathBuf::from("../../models/ns/gtcrn/gtcrn_simple.onnx");
    up_rel.exists().then_some(up_rel)
}
