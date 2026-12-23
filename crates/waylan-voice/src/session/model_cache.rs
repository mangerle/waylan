//! 语音会话工作线程常驻模型缓存与空闲回收管理
//!
//! # 设计原理
//! - **实现初衷**：统一纳管 ASR 语音识别器、VAD 端点检测与标点恢复模型的常驻权重与指纹校验。
//! - **核心优势**：在多次录音间复用内存模型消除 1 秒冷启动延迟；5 分钟持续空闲自动卸载释放 200MB+ 内存。
//! - **代价与局限**：需由单一常驻线程独占调用。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{info, warn};
use waylan_config::{
    AudioFrontEndConfig, CloudAsrConfig, OfflineAsrConfig, VadConfig, VadModelType, VoiceConfig,
    VoiceEngineType,
};

use super::types::IDLE_MODEL_UNLOAD_TIMEOUT;
use crate::afe::AudioFrontEndPipeline;
use crate::recognizer::{VoiceRecognizer, create_recognizer};
use crate::vad::{VadProcessor, create_vad};

/// 语音识别器配置缓存指纹
///
/// 由引擎类型、激活预设/模型标识、生效云端配置与完整离线 ASR 配置共同构成；
/// 包括离线架构 (`model_type`)、模型目录、识别语言与线程数在内的任意变更均触发识别器重建。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsrFingerprint {
    /// 识别引擎类型
    pub engine_type: VoiceEngineType,
    /// 当前选中识别器标识
    pub selected_asr: Option<String>,
    /// 生效的云端识别配置
    pub cloud: Option<CloudAsrConfig>,
    /// 完整的离线模型配置（含架构类型、目录、语言、推理线程数）
    pub offline: OfflineAsrConfig,
}

/// VAD 端点检测器配置缓存指纹
///
/// 通过 `speech_threshold` 位模式比较确保阈值微调也能精确触发 VAD 实例热更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VadFingerprint {
    /// VAD 算法类型
    pub vad_type: VadModelType,
    /// 自定义 VAD 模型文件路径
    pub model_path: Option<String>,
    /// 语音置信度阈值 IEEE-754 位表示
    pub speech_threshold_bits: u32,
    /// 静音判停超时时长（毫秒）
    pub silence_timeout_ms: u64,
}

/// 提取当前语音识别器的关键配置指纹，用于识别器缓存失效判定
pub fn compute_asr_fingerprint(cfg: &VoiceConfig) -> AsrFingerprint {
    AsrFingerprint {
        engine_type: cfg.engine_type,
        selected_asr: cfg.selected_asr.clone(),
        cloud: cfg.resolve_active_cloud_config(),
        offline: cfg.offline.clone(),
    }
}

/// 提取当前 VAD 检测器的关键配置指纹，用于 VAD 热更新缓存失效判定
pub fn compute_vad_fingerprint(cfg: &VadConfig) -> VadFingerprint {
    VadFingerprint {
        vad_type: cfg.vad_type,
        model_path: cfg.model_path.clone(),
        speech_threshold_bits: cfg.speech_threshold.to_bits(),
        silence_timeout_ms: cfg.silence_timeout_ms,
    }
}

/// 提取当前音频前端降噪管线配置指纹
pub fn compute_afe_fingerprint(cfg: &AudioFrontEndConfig) -> AudioFrontEndConfig {
    cfg.clone()
}

/// 异步模型加载结果状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPrepareState {
    /// ASR 与 VAD 模型均已就绪，可立即进入实时推理
    Ready,
    /// 模型仍在后台线程异步加载中
    Loading,
    /// 模型未就绪（缺失权重或未配置 API Key）
    Failed,
}

/// 后台加载线程回传的模型实例化结果
enum LoadedModelsOutcome {
    Ready {
        recognizer: Option<Box<dyn VoiceRecognizer>>,
        vad: Option<Box<dyn VadProcessor>>,
    },
    NotReady,
}

/// 后台线程句柄 RAII 守卫，确保加载任务在任何退出路径下都被 join 回收
struct LoaderThreadGuard(Option<JoinHandle<()>>);

impl Drop for LoaderThreadGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = handle.join();
        }
    }
}

/// 在途异步模型加载任务（支持 RAII 线程回收，杜绝孤儿线程）
struct PendingModelLoad {
    asr_fp: AsrFingerprint,
    vad_fp: VadFingerprint,
    result_rx: Receiver<LoadedModelsOutcome>,
    _guard: LoaderThreadGuard,
}

/// 语音会话工作线程常驻模型与指纹缓存容器
#[derive(Default)]
pub struct WorkerModelCache {
    recognizer: Option<Box<dyn VoiceRecognizer>>,
    vad: Option<Box<dyn VadProcessor>>,
    afe: Option<AudioFrontEndPipeline>,
    last_asr_fingerprint: Option<AsrFingerprint>,
    last_vad_fingerprint: Option<VadFingerprint>,
    last_afe_fingerprint: Option<AudioFrontEndConfig>,
    pending_load: Option<PendingModelLoad>,
}

impl WorkerModelCache {
    /// 清空所有模型权重缓存以释放常驻内存（同时安全回收在途异步加载线程）
    pub fn unload(&mut self) {
        self.pending_load = None;
        self.recognizer = None;
        self.vad = None;
        self.afe = None;
        self.last_asr_fingerprint = None;
        self.last_vad_fingerprint = None;
        self.last_afe_fingerprint = None;
    }

    /// 查询是否有任何模型权重驻留在内存中
    #[inline]
    pub fn has_cached_models(&self) -> bool {
        self.recognizer.is_some() || self.vad.is_some() || self.afe.is_some()
    }

    /// 查询当前是否存在正在后台异步加载的任务
    #[inline]
    pub fn has_pending_load(&self) -> bool {
        self.pending_load.is_some()
    }

    /// 就地准备并重置前端音频增强管线（纯内存 DSP 构造，微秒级无阻塞）
    pub fn prepare_afe(&mut self, voice_config: &VoiceConfig) -> &mut AudioFrontEndPipeline {
        let current_afe_fp = compute_afe_fingerprint(&voice_config.afe);
        if self.last_afe_fingerprint.as_ref() != Some(&current_afe_fp) {
            self.afe = None;
            self.last_afe_fingerprint = Some(current_afe_fp);
        }
        let afe = self
            .afe
            .get_or_insert_with(|| AudioFrontEndPipeline::new(&voice_config.afe));
        afe.reset();
        afe
    }

    /// 获取已初始化的前端音频增强管线可变引用
    #[inline]
    pub fn afe_mut(&mut self) -> Option<&mut AudioFrontEndPipeline> {
        self.afe.as_mut()
    }

    /// 获取已就绪的识别器、VAD 与前端管线可变引用（需在 `Ready` 状态下调用）
    pub fn active_parts_mut(
        &mut self,
    ) -> Option<(
        &mut (dyn VoiceRecognizer + 'static),
        &mut (dyn VadProcessor + 'static),
        &mut AudioFrontEndPipeline,
    )> {
        let recognizer = self.recognizer.as_mut()?;
        let vad = self.vad.as_mut()?;
        let afe = self.afe.as_mut()?;
        Some((recognizer.as_mut(), vad.as_mut(), afe))
    }

    /// 非阻塞触发或轮询 ASR 与 VAD 模型异步加载状态
    pub fn begin_or_poll_models(&mut self, voice_config: &VoiceConfig) -> ModelPrepareState {
        let asr_fp = compute_asr_fingerprint(voice_config);
        let vad_fp = compute_vad_fingerprint(&voice_config.vad);

        let asr_valid = self.last_asr_fingerprint.as_ref() == Some(&asr_fp)
            && self.recognizer.as_ref().is_some_and(|r| r.is_ready());
        let vad_valid = self.last_vad_fingerprint.as_ref() == Some(&vad_fp) && self.vad.is_some();

        if asr_valid && vad_valid {
            self.pending_load = None;
            if let Some(r) = self.recognizer.as_mut() {
                r.reset();
            }
            if let Some(v) = self.vad.as_mut() {
                v.reset();
            }
            return ModelPrepareState::Ready;
        }

        if let Some(pending) = &self.pending_load
            && pending.asr_fp == asr_fp
            && pending.vad_fp == vad_fp
        {
            return self.poll_pending_load();
        }

        // 配置已失效或尚无在途加载任务：清理旧模型并派生异步加载线程
        self.pending_load = None;
        if !asr_valid {
            self.recognizer = None;
            self.last_asr_fingerprint = None;
        }
        if !vad_valid {
            self.vad = None;
            self.last_vad_fingerprint = None;
        }

        self.spawn_async_loader(voice_config.clone(), asr_fp, vad_fp, !asr_valid, !vad_valid);
        self.poll_pending_load()
    }

    /// 阻塞等待在途异步模型加载完成（仅用于用户提前松开按键时的最终结算收尾）
    pub fn wait_for_pending_models(
        &mut self,
        shutdown_requested: &Arc<AtomicBool>,
    ) -> ModelPrepareState {
        if self.recognizer.as_ref().is_some_and(|r| r.is_ready()) && self.vad.is_some() {
            return ModelPrepareState::Ready;
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if shutdown_requested.load(Ordering::Acquire) {
                self.pending_load = None;
                return ModelPrepareState::Failed;
            }
            let Some(pending) = self.pending_load.as_ref() else {
                return ModelPrepareState::Failed;
            };
            match pending.result_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(outcome) => return self.apply_loaded_outcome(outcome),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.pending_load = None;
                    return ModelPrepareState::Failed;
                }
            }
        }
        warn!("[语音会话] 等待模型异步加载超时（超过 15 秒），放弃本次加载");
        self.pending_load = None;
        ModelPrepareState::Failed
    }

    /// 同步准备并校验识别器、VAD 与前端降噪管线实例（仅供单元测试验证指纹热更新）
    #[cfg(test)]
    pub fn prepare_models(
        &mut self,
        voice_config: &VoiceConfig,
    ) -> Option<(
        &mut (dyn VoiceRecognizer + 'static),
        &mut (dyn VadProcessor + 'static),
        &mut AudioFrontEndPipeline,
    )> {
        self.prepare_afe(voice_config);
        let dummy_shutdown = Arc::new(AtomicBool::new(false));
        match self.begin_or_poll_models(voice_config) {
            ModelPrepareState::Ready => self.active_parts_mut(),
            ModelPrepareState::Loading => {
                if self.wait_for_pending_models(&dummy_shutdown) == ModelPrepareState::Ready {
                    self.active_parts_mut()
                } else {
                    None
                }
            }
            ModelPrepareState::Failed => None,
        }
    }

    /// 非阻塞轮询在途异步加载任务通道
    fn poll_pending_load(&mut self) -> ModelPrepareState {
        let Some(pending) = self.pending_load.as_ref() else {
            return ModelPrepareState::Failed;
        };
        match pending.result_rx.try_recv() {
            Ok(outcome) => self.apply_loaded_outcome(outcome),
            Err(TryRecvError::Empty) => ModelPrepareState::Loading,
            Err(TryRecvError::Disconnected) => {
                self.pending_load = None;
                ModelPrepareState::Failed
            }
        }
    }

    /// 应用后台加载线程返回的模型实例化结果并回收线程句柄
    fn apply_loaded_outcome(&mut self, outcome: LoadedModelsOutcome) -> ModelPrepareState {
        let Some(pending) = self.pending_load.take() else {
            return ModelPrepareState::Failed;
        };
        match outcome {
            LoadedModelsOutcome::Ready { recognizer, vad } => {
                if let Some(mut new_recognizer) = recognizer {
                    new_recognizer.reset();
                    self.recognizer = Some(new_recognizer);
                    self.last_asr_fingerprint = Some(pending.asr_fp);
                } else if let Some(existing) = self.recognizer.as_mut() {
                    existing.reset();
                }
                if let Some(mut new_vad) = vad {
                    new_vad.reset();
                    self.vad = Some(new_vad);
                    self.last_vad_fingerprint = Some(pending.vad_fp);
                } else if let Some(existing) = self.vad.as_mut() {
                    existing.reset();
                }
                if self.recognizer.as_ref().is_some_and(|r| r.is_ready()) && self.vad.is_some() {
                    ModelPrepareState::Ready
                } else {
                    ModelPrepareState::Failed
                }
            }
            LoadedModelsOutcome::NotReady => ModelPrepareState::Failed,
        }
    }

    /// 启动受控后台线程按需异步实例化 ASR 与 VAD 模型
    fn spawn_async_loader(
        &mut self,
        voice_config: VoiceConfig,
        asr_fp: AsrFingerprint,
        vad_fp: VadFingerprint,
        need_asr: bool,
        need_vad: bool,
    ) {
        let (tx, rx) = sync_channel::<LoadedModelsOutcome>(1);
        let spawn_res = thread::Builder::new()
            .name("waylan-voice-loader".to_string())
            .spawn(move || {
                let recognizer = if need_asr {
                    let created = create_recognizer(&voice_config);
                    if !created.is_ready() {
                        warn!(
                            "[语音会话] 识别器未就绪（本地模型缺失或云端 API Key 未配置），拒绝启动录音"
                        );
                        let _ = tx.send(LoadedModelsOutcome::NotReady);
                        return;
                    }
                    Some(created)
                } else {
                    None
                };
                let vad = if need_vad {
                    Some(create_vad(&voice_config.vad))
                } else {
                    None
                };
                let _ = tx.send(LoadedModelsOutcome::Ready { recognizer, vad });
            });

        match spawn_res {
            Ok(handle) => {
                self.pending_load = Some(PendingModelLoad {
                    asr_fp,
                    vad_fp,
                    result_rx: rx,
                    _guard: LoaderThreadGuard(Some(handle)),
                });
            }
            Err(e) => {
                warn!("[语音会话] 派生异步模型加载线程失败: {}", e);
            }
        }
    }
}

/// 计算下一次接收命令的等待超时并执行模型空闲超时自动卸载
pub fn check_idle_timeout_and_calculate_deadline(
    cache: &mut WorkerModelCache,
    last_activity: Instant,
) -> Duration {
    if cache.has_cached_models() {
        let elapsed = last_activity.elapsed();
        if elapsed >= IDLE_MODEL_UNLOAD_TIMEOUT {
            cache.unload();
            info!("[语音会话] 语音模块已持续空闲超过 5 分钟，自动卸载模型权重以释放常驻内存");
            Duration::from_secs(3600)
        } else {
            IDLE_MODEL_UNLOAD_TIMEOUT.saturating_sub(elapsed)
        }
    } else {
        Duration::from_secs(3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use waylan_config::OfflineModelType;

    #[test]
    fn test_asr_and_vad_fingerprints_detect_all_relevant_changes() {
        let mut cfg = VoiceConfig {
            engine_type: VoiceEngineType::Mock,
            ..Default::default()
        };
        cfg.vad.vad_type = VadModelType::Energy;

        let mut cache = WorkerModelCache::default();
        assert!(cache.prepare_models(&cfg).is_some());
        let first_asr = cache.last_asr_fingerprint.clone();
        let first_vad = cache.last_vad_fingerprint.clone();
        let first_afe = cache.last_afe_fingerprint.clone();

        // 变更离线架构、语言与线程数均应刷新 ASR 指纹
        cfg.offline.model_type = OfflineModelType::Qwen3Asr;
        cfg.offline.language = "en".to_string();
        cfg.offline.num_threads = 4;
        assert!(cache.prepare_models(&cfg).is_some());
        assert_ne!(cache.last_asr_fingerprint, first_asr);

        // 变更 VAD 参数应刷新 VAD 指纹
        cfg.vad.speech_threshold = 0.72;
        cfg.vad.silence_timeout_ms = 1200;
        assert!(cache.prepare_models(&cfg).is_some());
        assert_ne!(cache.last_vad_fingerprint, first_vad);

        // 变更 AFE 参数应刷新 AFE 指纹
        cfg.afe.high_pass_filter = !cfg.afe.high_pass_filter;
        assert!(cache.prepare_models(&cfg).is_some());
        assert_ne!(cache.last_afe_fingerprint, first_afe);

        cache.unload();
        assert!(cache.last_asr_fingerprint.is_none());
        assert!(cache.last_vad_fingerprint.is_none());
        assert!(cache.last_afe_fingerprint.is_none());
        assert!(!cache.has_cached_models());
    }

    #[test]
    fn test_async_model_loading_lifecycle_and_prewarm() {
        let mut cfg = VoiceConfig {
            engine_type: VoiceEngineType::Mock,
            ..Default::default()
        };
        cfg.vad.vad_type = VadModelType::Energy;

        let mut cache = WorkerModelCache::default();
        cache.prepare_afe(&cfg);
        assert!(cache.afe_mut().is_some());

        let shutdown = Arc::new(AtomicBool::new(false));
        let state = cache.begin_or_poll_models(&cfg);
        if state == ModelPrepareState::Loading {
            assert_eq!(
                cache.wait_for_pending_models(&shutdown),
                ModelPrepareState::Ready
            );
        } else {
            assert_eq!(state, ModelPrepareState::Ready);
        }

        // 再次调用应直接命中缓存并立即返回 Ready
        assert_eq!(cache.begin_or_poll_models(&cfg), ModelPrepareState::Ready);
        assert!(cache.active_parts_mut().is_some());

        cache.unload();
        assert!(!cache.has_cached_models());
        assert!(!cache.has_pending_load());
    }
}
