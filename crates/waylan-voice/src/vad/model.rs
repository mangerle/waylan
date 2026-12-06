//! 基于纯 Rust `burn-ndarray` 的 Silero VAD 模型适配器
//!
//! # 设计原理
//! - **实现初衷**：彻底脱离 `sherpa-onnx` 与外部 C++ 推理库，使用纯 Rust `burn` 在 CPU 上运行 Silero VAD。
//! - **核心优势**：32ms 窗口（512 采样点）纯内存推理，无 GPU 显存传输开销，不与 ASR 抢占 GPU；
//!   模型文件缺失时自动优雅降级为 EnergyVad，保证零崩溃。
//! - **代价与局限**：需部署 `.safetensors` 或 `.bpk` 格式权重文件。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use burn::tensor::Tensor;
use burn_store::{BurnpackStore, IdentityAdapter, ModuleSnapshot, SafetensorsStore};
use log::{info, warn};

use super::VadProcessor;
use super::energy::EnergyVad;
use super::silero_net::SileroVadNet;
use crate::burn_rt::{CpuBackend, CpuDevice, resolve_burnpack_cache_path};

/// Silero VAD 单次推理窗口大小（16kHz 下 512 采样点 = 32ms）
const SILERO_WINDOW_SAMPLES: usize = 512;

/// 触发语音开始的最小连续高概率持续时长（120ms）
const MIN_SPEECH_DURATION: Duration = Duration::from_millis(120);

/// 神经网络概率阈值回退至能量 RMS 门限时的默认安全阈值
const FALLBACK_ENERGY_THRESHOLD: f32 = 0.02;

/// 将模型概率阈值安全映射为兜底 EnergyVad 使用的线性 RMS 门限，避免 `0.5` 等概率阈值导致能量检测永久失效
fn resolve_fallback_energy_threshold(speech_threshold: f32) -> f32 {
    if speech_threshold > 0.15 {
        FALLBACK_ENERGY_THRESHOLD
    } else {
        speech_threshold.max(0.005)
    }
}

/// 解析指定的 VAD 模型文件路径（优先使用已注入路径，其次回退相对目录 `models/vad/`）
pub fn resolve_vad_model_path(custom_path: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(p) = custom_path
        && p.exists()
    {
        return Some(p.clone());
    }

    for candidate in [
        "models/vad/silero_vad.bpk",
        "models/vad/silero_vad.safetensors",
        "../../models/vad/silero_vad.bpk",
        "../../models/vad/silero_vad.safetensors",
    ] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

/// 从 `.bpk` 或 `.safetensors` 加载 `SileroVadNet` 实例，并按需写出 `.bpk` 缓存
fn load_silero_net(path: &Path) -> Option<SileroVadNet<CpuBackend>> {
    let device = CpuDevice::default();
    let mut net = SileroVadNet::<CpuBackend>::new(&device);
    let bpk_path = if path.extension().and_then(|e| e.to_str()) == Some("bpk") {
        path.to_path_buf()
    } else {
        resolve_burnpack_cache_path(path)
    };

    if bpk_path.is_file() {
        let mut store = BurnpackStore::from_file(&bpk_path);
        if let Ok(res) = net.load_from(&mut store)
            && res.errors.is_empty()
            && res.missing.is_empty()
        {
            info!(
                "[VAD 模型] 已从 Burnpack 缓存加载 Silero VAD: {:?}",
                bpk_path
            );
            return Some(net);
        }
    }

    if path.extension().and_then(|e| e.to_str()) != Some("safetensors") {
        return None;
    }

    let mut store = SafetensorsStore::from_file(path).with_from_adapter(IdentityAdapter);
    match net.load_from(&mut store) {
        Ok(res) if res.errors.is_empty() && res.missing.is_empty() => {
            info!("[VAD 模型] 成功加载纯 Rust Burn Silero VAD: {:?}", path);
            let mut cache_store = BurnpackStore::from_file(&bpk_path);
            if let Err(e) = net.save_into(&mut cache_store) {
                warn!("[VAD 模型] 写入 Burnpack 缓存失败（目录可能只读）: {}", e);
            }
            Some(net)
        }
        Ok(res) => {
            warn!(
                "[VAD 模型] Silero VAD 权重结构不匹配 (missing={}, errors={})，回退能量检测器",
                res.missing.len(),
                res.errors.len()
            );
            None
        }
        Err(e) => {
            warn!("[VAD 模型] 加载 Silero VAD 失败 ({})，回退能量检测器", e);
            None
        }
    }
}

/// Burn Silero VAD 推理运行时状态
struct SileroRuntime {
    net: SileroVadNet<CpuBackend>,
    device: CpuDevice,
    h: Tensor<CpuBackend, 3>,
    c: Tensor<CpuBackend, 3>,
    pending_pcm: VecDeque<f32>,
    window_buf: Vec<f32>,
    speech_threshold: f32,
    speech_candidate_since: Option<Instant>,
}

impl SileroRuntime {
    fn new(net: SileroVadNet<CpuBackend>, speech_threshold: f32) -> Self {
        let device = CpuDevice::default();
        Self {
            net,
            device,
            h: Tensor::zeros([2, 1, 64], &device),
            c: Tensor::zeros([2, 1, 64], &device),
            pending_pcm: VecDeque::with_capacity(SILERO_WINDOW_SAMPLES * 2),
            window_buf: Vec::with_capacity(SILERO_WINDOW_SAMPLES),
            speech_threshold,
            speech_candidate_since: None,
        }
    }

    fn reset(&mut self) {
        self.h = Tensor::zeros([2, 1, 64], &self.device);
        self.c = Tensor::zeros([2, 1, 64], &self.device);
        self.pending_pcm.clear();
        self.window_buf.clear();
        self.speech_candidate_since = None;
    }

    fn feed_and_detect(&mut self, samples: &[f32]) -> Option<bool> {
        self.pending_pcm.extend(samples.iter().copied());
        let mut any_speech = false;
        let mut evaluated = false;

        while self.pending_pcm.len() >= SILERO_WINDOW_SAMPLES {
            self.window_buf.clear();
            self.window_buf
                .extend(self.pending_pcm.drain(..SILERO_WINDOW_SAMPLES));
            let x = Tensor::<CpuBackend, 1>::from_floats(self.window_buf.as_slice(), &self.device)
                .reshape([1, SILERO_WINDOW_SAMPLES]);
            let (prob, new_h, new_c) = self.net.forward(x, self.h.clone(), self.c.clone());
            self.h = new_h;
            self.c = new_c;
            evaluated = true;
            if prob >= self.speech_threshold {
                any_speech = true;
            }
        }

        evaluated.then_some(any_speech)
    }
}

/// 纯 Rust `burn-ndarray` Silero VAD 模型适配器
pub struct ModelVad {
    /// 模型文件路径
    model_path: Option<PathBuf>,
    /// Burn Silero VAD 推理状态
    runtime: Option<SileroRuntime>,
    /// 是否已开始说话
    has_speech_started: bool,
    /// 上一次听到人声的时间戳
    last_speech_time: Option<Instant>,
    /// 静音持续判定阈值
    silence_duration_threshold: Duration,
    /// 能量兜底检测器（模型文件未部署或加载失败时优雅降级）
    fallback_energy_vad: EnergyVad,
}

impl ModelVad {
    /// 创建模型端点检测器，支持自定义模型路径配置与自动多级路径探测
    pub fn new(
        model_path: Option<PathBuf>,
        speech_threshold: f32,
        silence_timeout: Duration,
    ) -> Self {
        let fallback_threshold = resolve_fallback_energy_threshold(speech_threshold);
        let fallback = EnergyVad::new(fallback_threshold, silence_timeout);
        let resolved_path = resolve_vad_model_path(model_path.as_ref());

        let runtime = resolved_path.as_ref().and_then(|path| {
            info!("[VAD 模型] 检测到神经网络 VAD 模型文件: {:?}", path);
            load_silero_net(path).map(|net| SileroRuntime::new(net, speech_threshold))
        });

        if runtime.is_none() {
            info!("[VAD 模型] 未加载 Silero VAD 模型，使用内置纯数学能量检测保底");
        }

        Self {
            model_path: resolved_path,
            runtime,
            has_speech_started: false,
            last_speech_time: None,
            silence_duration_threshold: silence_timeout,
            fallback_energy_vad: fallback,
        }
    }

    /// 获取当前加载的模型文件路径
    pub fn model_path(&self) -> Option<&PathBuf> {
        self.model_path.as_ref()
    }
}

impl VadProcessor for ModelVad {
    fn feed_chunk(&mut self, samples: &[f32], now: Instant) -> bool {
        let Some(rt) = &mut self.runtime else {
            return self.fallback_energy_vad.feed_chunk(samples, now);
        };

        let Some(is_speech) = rt.feed_and_detect(samples) else {
            return false;
        };

        if is_speech {
            let candidate_since = *rt.speech_candidate_since.get_or_insert(now);
            if !self.has_speech_started
                && now.duration_since(candidate_since) >= MIN_SPEECH_DURATION
            {
                self.has_speech_started = true;
            }
            if self.has_speech_started {
                self.last_speech_time = Some(now);
            }
            false
        } else if self.has_speech_started {
            rt.speech_candidate_since = None;
            if let Some(last_speech) = self.last_speech_time
                && now.duration_since(last_speech) >= self.silence_duration_threshold
            {
                self.has_speech_started = false;
                self.last_speech_time = None;
                rt.reset();
                return true;
            }
            false
        } else {
            rt.speech_candidate_since = None;
            false
        }
    }

    fn is_speech_started(&self) -> bool {
        if self.runtime.is_some() {
            self.has_speech_started
        } else {
            self.fallback_energy_vad.is_speech_started()
        }
    }

    fn reset(&mut self) {
        if let Some(rt) = &mut self.runtime {
            rt.reset();
        }
        self.has_speech_started = false;
        self.last_speech_time = None;
        self.fallback_energy_vad.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fallback_energy_threshold_mapping() {
        assert!((resolve_fallback_energy_threshold(0.5) - 0.02).abs() < f32::EPSILON);
        let mut vad = ModelVad::new(
            Some(PathBuf::from("/nonexistent/silero_vad.safetensors")),
            0.5,
            Duration::from_millis(800),
        );
        if vad.runtime.is_none() {
            let speech = vec![0.15f32; 512];
            assert!(!vad.feed_chunk(&speech, Instant::now()));
            assert!(vad.is_speech_started());
        }
    }
}
