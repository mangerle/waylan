//! 通用 Audio-LLM 配置解析模块（基于 HuggingFace `config.json` 与 `generation_config.json`）
//!
//! # 设计原理
//! - **实现初衷**：避免在代码中硬编码模型层数、隐藏维、词表大小与特殊 Token ID，
//!   使同一套 `GenericCausalLmDecoder` 可直接驱动 Qwen3-ASR-0.6B、Qwen3-ASR-1.7B 及同类 Qwen2/Qwen3 架构。
//! - **核心优势**：新增同系列变体模型时只需更换权重与 `config.json`，无需修改推理代码。
//! - **代价与局限**：假设文本解码器遵循 RMSNorm + RoPE + GQA + SwiGLU 的标准结构。

use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::error::VoiceError;

/// Audio-LLM 顶层配置（兼容 `thinker_config` 嵌套结构与扁平结构）
#[derive(Debug, Clone, Deserialize)]
pub(super) struct AudioLlmConfig {
    /// 模型架构标识（如 `qwen3_asr`）
    #[serde(default)]
    pub model_type: String,
    /// Qwen3-ASR 嵌套思考者配置
    #[serde(default)]
    pub thinker_config: Option<ThinkerConfig>,
    /// 扁平结构下的音频编码器配置
    #[serde(default)]
    pub audio_config: Option<AudioEncoderConfig>,
    /// 扁平结构下的文本解码器配置
    #[serde(default)]
    pub text_config: Option<TextDecoderConfig>,
}

/// `thinker_config` 嵌套配置
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ThinkerConfig {
    #[serde(default)]
    pub audio_config: Option<AudioEncoderConfig>,
    #[serde(default)]
    pub text_config: Option<TextDecoderConfig>,
}

/// 音频编码器配置（对应 `audio_config`）
#[derive(Debug, Clone, Deserialize)]
pub(super) struct AudioEncoderConfig {
    /// Mel 频带数（默认 128）
    #[serde(default = "default_num_mel_bins")]
    pub num_mel_bins: usize,
    /// 2D 卷积下采样隐藏通道数（默认 480）
    #[serde(default = "default_downsample_hidden_size")]
    pub downsample_hidden_size: usize,
    /// 编码器隐藏维度（默认 896）
    #[serde(default = "default_encoder_d_model")]
    pub d_model: usize,
    /// 编码器 Transformer 层数（默认 18）
    #[serde(default = "default_encoder_layers")]
    pub encoder_layers: usize,
    /// 编码器注意力头数（默认 14）
    #[serde(default = "default_encoder_attention_heads")]
    pub encoder_attention_heads: usize,
    /// 编码器 FFN 中间维度（默认 3584）
    #[serde(default = "default_encoder_ffn_dim")]
    pub encoder_ffn_dim: usize,
    /// 输出投影到 LLM 嵌入空间的维度（默认 1024）
    #[serde(default = "default_output_dim")]
    pub output_dim: usize,
    /// 最大源位置数（用于正弦位置编码，默认 1500）
    #[serde(default = "default_max_source_positions")]
    pub max_source_positions: usize,
    /// Conv2d 分块处理窗口大小（以 10ms 帧计，默认 50，即 2*50=100 帧/chunk）
    #[serde(default = "default_n_window")]
    pub n_window: usize,
    /// 注意力分块推理窗口（以 10ms 帧计，默认 800）
    #[serde(default = "default_n_window_infer")]
    pub n_window_infer: usize,
}

impl Default for AudioEncoderConfig {
    fn default() -> Self {
        Self {
            num_mel_bins: default_num_mel_bins(),
            downsample_hidden_size: default_downsample_hidden_size(),
            d_model: default_encoder_d_model(),
            encoder_layers: default_encoder_layers(),
            encoder_attention_heads: default_encoder_attention_heads(),
            encoder_ffn_dim: default_encoder_ffn_dim(),
            output_dim: default_output_dim(),
            max_source_positions: default_max_source_positions(),
            n_window: default_n_window(),
            n_window_infer: default_n_window_infer(),
        }
    }
}

/// 文本自回归解码器配置（对应 `text_config`）
#[derive(Debug, Clone, Deserialize)]
pub(super) struct TextDecoderConfig {
    /// 隐藏层维度（如 1024）
    #[serde(default = "default_hidden_size")]
    pub hidden_size: usize,
    /// SwiGLU FFN 中间维度（如 3072）
    #[serde(default = "default_intermediate_size")]
    pub intermediate_size: usize,
    /// Transformer 层数（如 28）
    #[serde(default = "default_num_hidden_layers")]
    pub num_hidden_layers: usize,
    /// Query 注意力头数（如 16）
    #[serde(default = "default_num_attention_heads")]
    pub num_attention_heads: usize,
    /// Key/Value 注意力头数（GQA，如 8）
    #[serde(default = "default_num_key_value_heads")]
    pub num_key_value_heads: usize,
    /// 单头维度（如 128；缺省时回退 `hidden_size / num_attention_heads`）
    #[serde(default)]
    pub head_dim: Option<usize>,
    /// 注意力线性层是否包含 bias（Qwen3 为 false，Qwen2 为 true）
    #[serde(default)]
    pub attention_bias: bool,
    /// RMSNorm epsilon（默认 1e-6）
    #[serde(default = "default_rms_norm_eps")]
    pub rms_norm_eps: f64,
    /// RoPE 频率基数（默认 1_000_000.0）
    #[serde(default = "default_rope_theta")]
    pub rope_theta: f64,
    /// 最大上下文位置数（默认 65536）
    #[serde(default = "default_max_position_embeddings")]
    pub max_position_embeddings: usize,
    /// 词表大小（如 151936）
    #[serde(default = "default_vocab_size")]
    pub vocab_size: usize,
    /// 是否共享输入嵌入与输出 LM Head 权重
    #[serde(default = "default_tie_word_embeddings")]
    pub tie_word_embeddings: bool,
}

impl TextDecoderConfig {
    /// 解析有效的单头维度
    pub fn effective_head_dim(&self) -> usize {
        self.head_dim
            .unwrap_or_else(|| self.hidden_size / self.num_attention_heads.max(1))
    }
}

/// 生成终止符配置（来自 `generation_config.json`）
#[derive(Debug, Clone, Deserialize)]
struct GenerationConfigFile {
    #[serde(default)]
    eos_token_id: EosTokenIds,
}

/// 支持单个或数组形式的 `eos_token_id`
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum EosTokenIds {
    Single(u32),
    Multiple(Vec<u32>),
}

impl Default for EosTokenIds {
    fn default() -> Self {
        Self::Multiple(vec![151643, 151645])
    }
}

/// 标准化提取后的运行时模型超参数集合
#[derive(Debug, Clone)]
pub(super) struct ResolvedAudioLlmSpec {
    pub audio: AudioEncoderConfig,
    pub text: TextDecoderConfig,
    pub eos_token_ids: Vec<u32>,
}

impl ResolvedAudioLlmSpec {
    /// 从模型目录加载 `config.json` 与可选 `generation_config.json`
    ///
    /// # Errors
    /// 当 `config.json` 读取失败、JSON 格式非法或缺少 `text_config` 时返回 `VoiceError::RecognizerInit`。
    pub fn from_model_dir(dir: &Path) -> Result<Self, VoiceError> {
        let config_path = dir.join("config.json");
        let raw =
            fs::read_to_string(&config_path).map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!("读取模型配置 {} 失败: {e}", config_path.display()),
            })?;
        let parsed: AudioLlmConfig =
            serde_json::from_str(&raw).map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!("解析模型配置 {} 失败: {e}", config_path.display()),
            })?;

        let (audio, text) = if let Some(thinker) = parsed.thinker_config {
            (
                thinker.audio_config.unwrap_or_default(),
                thinker
                    .text_config
                    .ok_or_else(|| VoiceError::RecognizerUnavailable {
                        reason: format!(
                            "模型配置 {} 的 thinker_config 缺少 text_config",
                            config_path.display()
                        ),
                    })?,
            )
        } else {
            (
                parsed.audio_config.unwrap_or_default(),
                parsed
                    .text_config
                    .ok_or_else(|| VoiceError::RecognizerUnavailable {
                        reason: format!("模型配置 {} 缺少 text_config", config_path.display()),
                    })?,
            )
        };

        let eos_token_ids = load_eos_token_ids(dir);
        let _ = &parsed.model_type;

        Ok(Self {
            audio,
            text,
            eos_token_ids,
        })
    }
}

/// 从 `generation_config.json` 读取终止 Token 列表，缺失时回退 Qwen 标准终止符 `[151643, 151645]`
fn load_eos_token_ids(dir: &Path) -> Vec<u32> {
    let gen_path = dir.join("generation_config.json");
    let Ok(raw) = fs::read_to_string(gen_path) else {
        return vec![151643, 151645];
    };
    let Ok(cfg) = serde_json::from_str::<GenerationConfigFile>(&raw) else {
        return vec![151643, 151645];
    };
    match cfg.eos_token_id {
        EosTokenIds::Single(id) => vec![id],
        EosTokenIds::Multiple(ids) if !ids.is_empty() => ids,
        EosTokenIds::Multiple(_) => vec![151643, 151645],
    }
}

const fn default_num_mel_bins() -> usize {
    128
}
const fn default_downsample_hidden_size() -> usize {
    480
}
const fn default_encoder_d_model() -> usize {
    896
}
const fn default_encoder_layers() -> usize {
    18
}
const fn default_encoder_attention_heads() -> usize {
    14
}
const fn default_encoder_ffn_dim() -> usize {
    3584
}
const fn default_output_dim() -> usize {
    1024
}
const fn default_max_source_positions() -> usize {
    1500
}
const fn default_n_window() -> usize {
    50
}
const fn default_n_window_infer() -> usize {
    800
}
const fn default_hidden_size() -> usize {
    1024
}
const fn default_intermediate_size() -> usize {
    3072
}
const fn default_num_hidden_layers() -> usize {
    28
}
const fn default_num_attention_heads() -> usize {
    16
}
const fn default_num_key_value_heads() -> usize {
    8
}
const fn default_rms_norm_eps() -> f64 {
    1e-6
}
const fn default_rope_theta() -> f64 {
    1_000_000.0
}
const fn default_max_position_embeddings() -> usize {
    65_536
}
const fn default_vocab_size() -> usize {
    151_936
}
const fn default_tie_word_embeddings() -> bool {
    true
}
