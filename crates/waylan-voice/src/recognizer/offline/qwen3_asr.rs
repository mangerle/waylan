//! Qwen3-ASR 端到端语音识别运行时（组合音频编码器、通用自回归解码器与 `tokenizers` 分词器）
//!
//! # 设计原理
//! - **实现初衷**：将 128 维 Whisper Log-Mel 提取、[`Qwen3AudioEncoder`]、[`GenericCausalLmModel`] 与
//!   `tokenizers` BPE 解码串接为完整的端侧纯 Rust 推理流水线。
//! - **核心优势**：
//!   1. `Qwen3AsrNet` 字段树（`audio_tower`、`model`、`lm_head`）在 `KeyRemapper` 去除 `thinker.` 前缀后
//!      与 HuggingFace `model.safetensors` 权重精确一一对应；
//!   2. 当 `tie_word_embeddings = true` 时不额外分配独立的 `lm_head` 权重，节省数百 MB 内存/显存；
//!   3. 支持 `CpuBackend` (`NdArray`) 与 `GpuBackend` (`Wgpu` Vulkan) 双后端，并支持 2D 权重块量化 (`Int8`/`Int4`)。
//! - **代价与局限**：当前使用贪心解码，单次调用处理整段录音 PCM（适合端侧短语音交互）。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

use burn::module::Module;
use burn::nn::Linear;
use burn::tensor::backend::Backend;
use burn::tensor::ops::QuantizedTensor;
use burn::tensor::quantization::QTensorPrimitive;
use burn::tensor::{DType, Int, Tensor, TensorData};
use burn_store::{
    BurnpackStore, KeyRemapper, ModuleAdapter, ModuleSnapshot, PyTorchToBurnAdapter,
    SafetensorsStore, TensorSnapshot,
};
use log::{debug, info};
use serde::Deserialize;
use tokenizers::decoders::byte_level::ByteLevel as ByteLevelDecoder;
use tokenizers::models::bpe::BPE;
use tokenizers::pre_tokenizers::byte_level::ByteLevel;
use tokenizers::{AddedToken, Tokenizer};
use waylan_config::InferencePrecision;

use super::detector::TokenizerFiles;
use super::llm_config::ResolvedAudioLlmSpec;
use super::llm_decoder::{GenericCausalLmModel, GreedyDecodeParams, generate_greedy_tokens};
use super::llm_ops::{LinearWeightQuantizer, RopeCache, build_lm_head_chunks};
use super::qwen3_encoder::Qwen3AudioEncoder;
use crate::audio_feat::extract_whisper_log_mel;
use crate::burn_rt::{GpuBackend, ResolvedComputeDevice};
use crate::error::VoiceError;

/// Qwen3-ASR 默认对话提示前缀（对齐官方 `chat_template.json`）
const PROMPT_PREFIX: &str = "<|im_start|>system\n<|im_end|>\n<|im_start|>user\n<|audio_start|>";
/// Qwen3-ASR 默认对话提示后缀
const PROMPT_SUFFIX: &str = "<|audio_end|><|im_end|>\n<|im_start|>assistant\n";
/// 单次识别最大生成 Token 数（足以覆盖 5 分钟内的连续口述）
const MAX_NEW_TOKENS: usize = 512;

/// Qwen3-ASR 完整网络模块（字段布局精确对齐去掉 `thinker.` 前缀后的 safetensors 权重树）
#[derive(Module, Debug)]
pub(super) struct Qwen3AsrNet<B: Backend> {
    pub audio_tower: Qwen3AudioEncoder<B>,
    pub model: GenericCausalLmModel<B>,
    pub lm_head: Option<Linear<B>>,
}

impl<B: Backend> Qwen3AsrNet<B> {
    /// 根据配置初始化未加载权重的网络骨架
    pub fn new(spec: &ResolvedAudioLlmSpec, device: &B::Device) -> Self {
        let lm_head = (!spec.text.tie_word_embeddings).then(|| {
            burn::nn::LinearConfig::new(spec.text.hidden_size, spec.text.vocab_size)
                .with_bias(false)
                .init(device)
        });
        Self {
            audio_tower: Qwen3AudioEncoder::new(&spec.audio, device),
            model: GenericCausalLmModel::new(&spec.text, true, device),
            lm_head,
        }
    }
}

/// 泛型后端上的 Qwen3-ASR 推理会话
pub(super) struct Qwen3AsrSession<B: Backend> {
    net: Qwen3AsrNet<B>,
    lm_chunks: Option<Vec<Tensor<B, 2>>>,
    rope: RopeCache<B>,
    spec: ResolvedAudioLlmSpec,
    tokenizer: Tokenizer,
    prefix_ids: Vec<u32>,
    suffix_ids: Vec<u32>,
    device: B::Device,
}

impl<B: Backend> Qwen3AsrSession<B>
where
    QuantizedTensor<B>: QTensorPrimitive,
{
    /// 加载模型权重、配置与分词器并构造推理会话
    pub fn load(
        model_path: &Path,
        tokenizer_files: &TokenizerFiles,
        spec: ResolvedAudioLlmSpec,
        precision: InferencePrecision,
        device: B::Device,
    ) -> Result<Self, VoiceError> {
        let start = Instant::now();
        let tokenizer = load_tokenizer(tokenizer_files)?;
        let prefix_ids = encode_prompt_ids(&tokenizer, PROMPT_PREFIX)?;
        let suffix_ids = encode_prompt_ids(&tokenizer, PROMPT_SUFFIX)?;

        let mut net = Qwen3AsrNet::<B>::new(&spec, &device);
        load_weights_into_net(&mut net, model_path)?;

        if let Some(mut quantizer) = LinearWeightQuantizer::for_precision::<B>(precision) {
            net = net.map(&mut quantizer);
            info!("[Qwen3-ASR] 已完成 {:?} 权重量化映射", precision);
        }

        let lm_chunks = if net.lm_head.is_none() {
            Some(build_lm_head_chunks(&net.model.embed_tokens.weight.val()))
        } else {
            None
        };

        let head_dim = spec.text.effective_head_dim();
        let rope_max_pos = spec.text.max_position_embeddings.min(4096);
        let rope = RopeCache::new(rope_max_pos, head_dim, spec.text.rope_theta, &device);

        info!(
            "[Qwen3-ASR] 权重与分词器加载完成，耗时 {:.2} ms (层数: {}+{})",
            start.elapsed().as_secs_f64() * 1000.0,
            spec.audio.encoder_layers,
            spec.text.num_hidden_layers
        );

        Ok(Self {
            net,
            lm_chunks,
            rope,
            spec,
            tokenizer,
            prefix_ids,
            suffix_ids,
            device,
        })
    }

    /// 对 16kHz 单声道 PCM 样本执行端到端识别并返回纯文本结果
    pub fn transcribe_pcm(&self, samples: &[f32]) -> Result<String, VoiceError> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let t0 = Instant::now();
        let n_mels = self.spec.audio.num_mel_bins;
        let (mel_flat, n_frames) = extract_whisper_log_mel(samples, n_mels)?;
        if n_frames == 0 {
            return Ok(String::new());
        }
        let mel_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t_enc = Instant::now();
        let mel_tensor =
            Tensor::<B, 2>::from_data(TensorData::new(mel_flat, [n_mels, n_frames]), &self.device);
        let audio_embeds = self.net.audio_tower.forward(mel_tensor);
        let [_, n_audio, _] = audio_embeds.dims();
        let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;

        let t_dec = Instant::now();
        let prefix_tensor = Tensor::<B, 2, Int>::from_data(
            TensorData::new(
                self.prefix_ids
                    .iter()
                    .map(|&id| id as i64)
                    .collect::<Vec<_>>(),
                [1, self.prefix_ids.len()],
            ),
            &self.device,
        );
        let suffix_tensor = Tensor::<B, 2, Int>::from_data(
            TensorData::new(
                self.suffix_ids
                    .iter()
                    .map(|&id| id as i64)
                    .collect::<Vec<_>>(),
                [1, self.suffix_ids.len()],
            ),
            &self.device,
        );
        let prefix_embeds = self.net.model.embed_ids(prefix_tensor);
        let suffix_embeds = self.net.model.embed_ids(suffix_tensor);
        let prompt_embeds = Tensor::cat(vec![prefix_embeds, audio_embeds, suffix_embeds], 1);

        let generated = generate_greedy_tokens(
            GreedyDecodeParams {
                model: &self.net.model,
                lm_head: self.net.lm_head.as_ref(),
                lm_chunks: self.lm_chunks.as_deref(),
                rope: &self.rope,
                cfg: &self.spec.text,
                eos_ids: &self.spec.eos_token_ids,
                max_new_tokens: MAX_NEW_TOKENS,
            },
            prompt_embeds,
        );
        let dec_ms = t_dec.elapsed().as_secs_f64() * 1000.0;

        let raw_text =
            self.tokenizer
                .decode(&generated, true)
                .map_err(|e| VoiceError::RecognizerFailed {
                    engine_type: "qwen3-asr".to_string(),
                    message: format!("Qwen3-ASR BPE 解码失败: {e}"),
                })?;
        let cleaned = extract_asr_text(&raw_text);
        info!(
            "[Qwen3-ASR] 耗时分解: mel={mel_ms:.1}ms, encoder={enc_ms:.1}ms, decode={dec_ms:.1}ms (tokens={}, n_audio={n_audio}), 总耗时={:.1}ms",
            generated.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
        #[cfg(test)]
        {
            // 测试中保持干净输出
        }
        debug!("[Qwen3-ASR] 识别输出: {cleaned:?}");
        Ok(cleaned)
    }
}

/// 跨 CPU / GPU 后端的 Qwen3-ASR 统一运行时枚举
pub(super) enum Qwen3AsrRuntime {
    CpuFast(Box<super::qwen3_cpu_fast::Qwen3CpuFastSession>),
    Gpu(Box<Qwen3AsrSession<GpuBackend>>),
}

impl Qwen3AsrRuntime {
    /// 根据设备策略构造 Qwen3-ASR 运行时（CPU 默认启用纯 Rust AVX2 Q8_0 极速引擎）
    pub fn load(
        model_path: &Path,
        tokenizer_files: &TokenizerFiles,
        spec: ResolvedAudioLlmSpec,
        precision: InferencePrecision,
        device: &ResolvedComputeDevice,
    ) -> Result<Self, VoiceError> {
        match device {
            ResolvedComputeDevice::Cpu(_cpu_dev) => {
                let tokenizer = load_tokenizer(tokenizer_files)?;
                let prefix_ids = encode_prompt_ids(&tokenizer, PROMPT_PREFIX)?;
                let suffix_ids = encode_prompt_ids(&tokenizer, PROMPT_SUFFIX)?;
                let sess = super::qwen3_cpu_fast::Qwen3CpuFastSession::load(
                    model_path, tokenizer, spec, prefix_ids, suffix_ids,
                )?;
                Ok(Self::CpuFast(Box::new(sess)))
            }
            ResolvedComputeDevice::Gpu(wgpu_dev) => {
                let sess = Qwen3AsrSession::<GpuBackend>::load(
                    model_path,
                    tokenizer_files,
                    spec,
                    precision,
                    wgpu_dev.clone(),
                )?;
                Ok(Self::Gpu(Box::new(sess)))
            }
        }
    }

    /// 执行整段音频转录
    pub fn transcribe_pcm(&self, samples: &[f32]) -> Result<String, VoiceError> {
        match self {
            Self::CpuFast(sess) => sess.transcribe_pcm(samples),
            Self::Gpu(sess) => sess.transcribe_pcm(samples),
        }
    }
}

/// 包装 `PyTorchToBurnAdapter`，在懒加载阶段将 `BF16` 张量按需转换为 `F32`（兼容 WGPU/WGSL）
struct Bf16ToF32PyTorchAdapter;

impl ModuleAdapter for Bf16ToF32PyTorchAdapter {
    fn adapt(&self, snapshot: &TensorSnapshot) -> TensorSnapshot {
        let adapted = PyTorchToBurnAdapter.adapt(snapshot);
        if adapted.dtype != DType::BF16 {
            return adapted;
        }
        let shape = adapted.shape.clone();
        let path_stack = adapted.path_stack.clone().unwrap_or_default();
        let container_stack = adapted.container_stack.clone().unwrap_or_default();
        let tensor_id = adapted.tensor_id.unwrap_or_default();
        let inner = adapted.clone();
        TensorSnapshot::from_closure(
            Rc::new(move || inner.to_data().map(|d| d.convert::<f32>())),
            DType::F32,
            shape,
            path_stack,
            container_stack,
            tensor_id,
        )
    }

    fn get_alternative_param_name(&self, param_name: &str, container_type: &str) -> Option<String> {
        PyTorchToBurnAdapter.get_alternative_param_name(param_name, container_type)
    }

    fn clone_box(&self) -> Box<dyn ModuleAdapter> {
        Box::new(Self)
    }
}

/// 从 `.bpk` 或 `.safetensors` 文件加载参数到 `Qwen3AsrNet`
fn load_weights_into_net<B: Backend>(
    net: &mut Qwen3AsrNet<B>,
    model_path: &Path,
) -> Result<(), VoiceError> {
    let ext = model_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if ext.eq_ignore_ascii_case("bpk") {
        let mut store = BurnpackStore::from_file(model_path);
        let res = net
            .load_from(&mut store)
            .map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!("加载 burnpack 权重 {} 失败: {e}", model_path.display()),
            })?;
        if !res.errors.is_empty() {
            return Err(VoiceError::RecognizerUnavailable {
                reason: format!("加载 burnpack 权重存在张量错误: {:?}", res.errors),
            });
        }
        return Ok(());
    }

    let remapper = KeyRemapper::new()
        .add_pattern(r"^thinker\.", "")
        .map_err(|e| VoiceError::RecognizerUnavailable {
            reason: format!("构造张量名称重映射正则失败: {e}"),
        })?;
    let mut store = SafetensorsStore::from_file(model_path)
        .with_from_adapter(Bf16ToF32PyTorchAdapter)
        .remap(remapper)
        .allow_partial(true);
    let res = net
        .load_from(&mut store)
        .map_err(|e| VoiceError::RecognizerUnavailable {
            reason: format!("加载 safetensors 权重 {} 失败: {e}", model_path.display()),
        })?;
    if !res.errors.is_empty() {
        return Err(VoiceError::RecognizerUnavailable {
            reason: format!("加载 safetensors 权重存在张量错误: {:?}", res.errors),
        });
    }
    info!(
        "[Qwen3-ASR] 已从 safetensors 成功加载 {} 个张量 (跳过 {} 个, 缺失 {} 个)",
        res.applied.len(),
        res.skipped.len(),
        res.missing.len()
    );
    if !res.missing.is_empty() {
        log::warn!(
            "[Qwen3-ASR] 缺失张量示例: {:?}",
            &res.missing[..res.missing.len().min(10)]
        );
    }
    Ok(())
}

/// `tokenizer_config.json` 中 `added_tokens_decoder` 条目结构
#[derive(Deserialize)]
struct TokenizerConfigFile {
    #[serde(default)]
    added_tokens_decoder: BTreeMap<String, AddedTokenEntry>,
}

#[derive(Deserialize)]
struct AddedTokenEntry {
    content: String,
    #[serde(default)]
    special: bool,
}

/// 加载 `Tokenizer`（优先 `tokenizer.json`，其次基于 `vocab.json + merges.txt` 与 `tokenizer_config.json` 构造 Qwen BPE 分词器）
fn load_tokenizer(files: &TokenizerFiles) -> Result<Tokenizer, VoiceError> {
    match files {
        TokenizerFiles::Json(path) => {
            Tokenizer::from_file(path).map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!("加载分词器 {} 失败: {e}", path.display()),
            })
        }
        TokenizerFiles::Bpe { vocab, merges } => {
            let vocab_str = vocab
                .to_str()
                .ok_or_else(|| VoiceError::RecognizerUnavailable {
                    reason: format!("vocab.json 路径包含非 UTF-8 字符: {}", vocab.display()),
                })?;
            let merges_str = merges
                .to_str()
                .ok_or_else(|| VoiceError::RecognizerUnavailable {
                    reason: format!("merges.txt 路径包含非 UTF-8 字符: {}", merges.display()),
                })?;
            let bpe = BPE::from_file(vocab_str, merges_str).build().map_err(|e| {
                VoiceError::RecognizerUnavailable {
                    reason: format!("构建 Qwen BPE 分词器失败: {e}"),
                }
            })?;
            let mut tokenizer = Tokenizer::new(bpe);
            tokenizer.with_pre_tokenizer(Some(ByteLevel::new(false, true, false)));
            tokenizer.with_decoder(Some(ByteLevelDecoder::new(false, true, false)));
            register_added_tokens(&mut tokenizer, vocab.parent());
            Ok(tokenizer)
        }
    }
}

/// 按 `tokenizer_config.json` 中记录的 ID 顺序注册全部特殊 Token，保证与训练词表 ID 严格一致
fn register_added_tokens(tokenizer: &mut Tokenizer, model_dir: Option<&Path>) {
    if let Some(dir) = model_dir
        && let Ok(raw) = fs::read_to_string(dir.join("tokenizer_config.json"))
        && let Ok(cfg) = serde_json::from_str::<TokenizerConfigFile>(&raw)
        && !cfg.added_tokens_decoder.is_empty()
    {
        let mut entries: Vec<(u32, AddedTokenEntry)> = cfg
            .added_tokens_decoder
            .into_iter()
            .filter_map(|(k, v)| k.parse::<u32>().ok().map(|id| (id, v)))
            .collect();
        entries.sort_by_key(|(id, _)| *id);
        let added: Vec<AddedToken> = entries
            .into_iter()
            .map(|(_, entry)| AddedToken::from(entry.content, entry.special))
            .collect();
        tokenizer.add_special_tokens(&added);
        return;
    }

    let specials = [
        "<|endoftext|>",
        "<|im_start|>",
        "<|im_end|>",
        "<|audio_start|>",
        "<|audio_end|>",
        "<|audio_pad|>",
    ];
    let added: Vec<AddedToken> = specials
        .iter()
        .map(|&s| AddedToken::from(s, true))
        .collect();
    tokenizer.add_special_tokens(&added);
}

/// 使用分词器编码提示文本（包含特殊控制 Token）
fn encode_prompt_ids(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>, VoiceError> {
    let enc = tokenizer
        .encode(text, false)
        .map_err(|e| VoiceError::RecognizerUnavailable {
            reason: format!("编码提示词失败: {e}"),
        })?;
    Ok(enc.get_ids().to_vec())
}

/// 从 Qwen3-ASR 原生输出（如 `language Chinese<asr_text>你好`）中提取纯识别文本
pub(super) fn extract_asr_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, content)) = trimmed.split_once("<asr_text>") {
        content.trim().to_string()
    } else {
        trimmed.to_string()
    }
}
