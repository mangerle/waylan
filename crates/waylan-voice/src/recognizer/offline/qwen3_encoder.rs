//! Qwen3-ASR 音频编码器实现（对应 `thinker.audio_tower`）
//!
//! # 设计原理
//! - **实现初衷**：严格复刻 Qwen3-ASR 音频编码器的三层 2D 卷积下采样（8x 时间压缩）、
//!   正弦位置编码、18 层双向 Transformer 编码块及双层投影头（`proj1 -> GELU -> proj2`）。
//! - **核心优势**：使用与 PyTorch safetensors 命名完全一致的 `LayerNormLayer`（`weight`/`bias`），
//!   避免权重加载期间的参数名失配；支持按 `n_window` 分块卷积与 `n_window_infer` 分块注意力掩码，
//!   在长音频下保持与官方推理一致的显存与数值表现。
//! - **代价与局限**：输入固定为 128 维 Whisper Log-Mel 频谱图。

use burn::module::{Module, Param};
use burn::nn::conv::{Conv2d, Conv2dConfig};
use burn::nn::{Linear, LinearConfig, PaddingConfig2d};
use burn::tensor::activation::gelu;
use burn::tensor::backend::Backend;
use burn::tensor::{DType, Tensor, TensorData};

use super::llm_config::AudioEncoderConfig;

/// 通用 LayerNorm 层（字段直接命名为 `weight` 与 `bias`，与 PyTorch safetensors 完全一致）
#[derive(Module, Debug)]
pub(super) struct LayerNormLayer<B: Backend> {
    pub weight: Param<Tensor<B, 1>>,
    pub bias: Param<Tensor<B, 1>>,
    pub epsilon: f64,
}

impl<B: Backend> LayerNormLayer<B> {
    /// 初始化标准 LayerNorm 层
    pub fn new(d_model: usize, epsilon: f64, device: &B::Device) -> Self {
        Self {
            weight: Param::from_tensor(Tensor::ones([d_model], device)),
            bias: Param::from_tensor(Tensor::zeros([d_model], device)),
            epsilon,
        }
    }

    /// 沿最后一维执行 LayerNorm（CPU 走原生 `var_mean_bias`，WGPU 使用预缓存 `matmul` 规约）
    pub fn forward<const D: usize>(&self, x: Tensor<B, D>) -> Tensor<B, D> {
        let dtype = x.dtype();
        let x_f32 = x.cast(DType::F32);
        if super::llm_ops::is_cpu_backend::<B>() {
            let (var, mean) = x_f32.clone().var_mean_bias(D - 1);
            let normed = (x_f32 - mean) / (var + self.epsilon).sqrt();
            return normed.cast(dtype) * self.weight.val().unsqueeze()
                + self.bias.val().unsqueeze();
        }
        let d_model = x_f32.dims()[D - 1];
        let device = x_f32.device();
        let reduce_col = super::llm_ops::cached_reduce_col::<B>(d_model, &device).unsqueeze::<D>();

        let mean = x_f32.clone().matmul(reduce_col.clone());
        let centered = x_f32 - mean;
        let var = centered.clone().square().matmul(reduce_col);
        let normed = centered * (var + self.epsilon).sqrt().recip();
        normed.cast(dtype) * self.weight.val().unsqueeze() + self.bias.val().unsqueeze()
    }
}

/// 编码器多头自注意力层（带 bias，无因果掩码，支持分块注意力掩码）
#[derive(Module, Debug)]
pub(super) struct AudioEncoderAttention<B: Backend> {
    pub q_proj: Linear<B>,
    pub k_proj: Linear<B>,
    pub v_proj: Linear<B>,
    pub out_proj: Linear<B>,
    n_heads: usize,
    head_dim: usize,
}

impl<B: Backend> AudioEncoderAttention<B> {
    /// 初始化编码器自注意力层
    pub fn new(d_model: usize, n_heads: usize, device: &B::Device) -> Self {
        let head_dim = d_model / n_heads.max(1);
        Self {
            q_proj: LinearConfig::new(d_model, d_model)
                .with_bias(true)
                .init(device),
            k_proj: LinearConfig::new(d_model, d_model)
                .with_bias(true)
                .init(device),
            v_proj: LinearConfig::new(d_model, d_model)
                .with_bias(true)
                .init(device),
            out_proj: LinearConfig::new(d_model, d_model)
                .with_bias(true)
                .init(device),
            n_heads,
            head_dim,
        }
    }

    /// 前向计算：`x` 形状为 `[1, T, d_model]`
    pub fn forward(&self, x: Tensor<B, 3>, attn_mask: Option<&Tensor<B, 4>>) -> Tensor<B, 3> {
        let [b, t, _] = x.dims();
        let q = self
            .q_proj
            .forward(x.clone())
            .reshape([b, t, self.n_heads, self.head_dim])
            .swap_dims(1, 2);
        let k = self
            .k_proj
            .forward(x.clone())
            .reshape([b, t, self.n_heads, self.head_dim])
            .swap_dims(1, 2);
        let v = self
            .v_proj
            .forward(x)
            .reshape([b, t, self.n_heads, self.head_dim])
            .swap_dims(1, 2);

        let scale = (self.head_dim as f32).sqrt().recip();
        let mut scores = q.matmul(k.swap_dims(2, 3)) * scale;
        if let Some(mask) = attn_mask {
            scores = scores + mask.clone();
        }
        let probs = super::llm_ops::safe_softmax_4d(scores);
        let out = probs
            .matmul(v)
            .swap_dims(1, 2)
            .reshape([b, t, self.n_heads * self.head_dim]);
        self.out_proj.forward(out)
    }
}

/// 编码器单层 Transformer 块（Pre-LN 结构）
#[derive(Module, Debug)]
pub(super) struct AudioEncoderLayer<B: Backend> {
    pub self_attn_layer_norm: LayerNormLayer<B>,
    pub self_attn: AudioEncoderAttention<B>,
    pub final_layer_norm: LayerNormLayer<B>,
    pub fc1: Linear<B>,
    pub fc2: Linear<B>,
}

impl<B: Backend> AudioEncoderLayer<B> {
    /// 初始化单层编码器块
    pub fn new(cfg: &AudioEncoderConfig, device: &B::Device) -> Self {
        Self {
            self_attn_layer_norm: LayerNormLayer::new(cfg.d_model, 1e-5, device),
            self_attn: AudioEncoderAttention::new(cfg.d_model, cfg.encoder_attention_heads, device),
            final_layer_norm: LayerNormLayer::new(cfg.d_model, 1e-5, device),
            fc1: LinearConfig::new(cfg.d_model, cfg.encoder_ffn_dim)
                .with_bias(true)
                .init(device),
            fc2: LinearConfig::new(cfg.encoder_ffn_dim, cfg.d_model)
                .with_bias(true)
                .init(device),
        }
    }

    /// 前向计算
    pub fn forward(&self, x: Tensor<B, 3>, attn_mask: Option<&Tensor<B, 4>>) -> Tensor<B, 3> {
        let res1 = x.clone();
        let h1 = self
            .self_attn
            .forward(self.self_attn_layer_norm.forward(x), attn_mask);
        let h = res1 + h1;

        let res2 = h.clone();
        let ffn = self
            .fc2
            .forward(gelu(self.fc1.forward(self.final_layer_norm.forward(h))));
        res2 + ffn
    }
}

/// Qwen3-ASR 音频编码器（对齐 `thinker.audio_tower`）
#[derive(Module, Debug)]
pub(super) struct Qwen3AudioEncoder<B: Backend> {
    pub conv2d1: Conv2d<B>,
    pub conv2d2: Conv2d<B>,
    pub conv2d3: Conv2d<B>,
    pub conv_out: Linear<B>,
    pub layers: Vec<AudioEncoderLayer<B>>,
    pub ln_post: LayerNormLayer<B>,
    pub proj1: Linear<B>,
    pub proj2: Linear<B>,
    n_window: usize,
    n_window_infer: usize,
    d_model: usize,
    max_source_positions: usize,
}

impl<B: Backend> Qwen3AudioEncoder<B> {
    /// 根据 [`AudioEncoderConfig`] 初始化音频编码器权重结构
    pub fn new(cfg: &AudioEncoderConfig, device: &B::Device) -> Self {
        let ch = cfg.downsample_hidden_size;
        let conv_out_in = ch * (cfg.num_mel_bins / 8);
        let mut layers = Vec::with_capacity(cfg.encoder_layers);
        for _ in 0..cfg.encoder_layers {
            layers.push(AudioEncoderLayer::new(cfg, device));
        }

        Self {
            conv2d1: Conv2dConfig::new([1, ch], [3, 3])
                .with_stride([2, 2])
                .with_padding(PaddingConfig2d::Explicit(1, 1))
                .with_bias(true)
                .init(device),
            conv2d2: Conv2dConfig::new([ch, ch], [3, 3])
                .with_stride([2, 2])
                .with_padding(PaddingConfig2d::Explicit(1, 1))
                .with_bias(true)
                .init(device),
            conv2d3: Conv2dConfig::new([ch, ch], [3, 3])
                .with_stride([2, 2])
                .with_padding(PaddingConfig2d::Explicit(1, 1))
                .with_bias(true)
                .init(device),
            conv_out: LinearConfig::new(conv_out_in, cfg.d_model)
                .with_bias(false)
                .init(device),
            layers,
            ln_post: LayerNormLayer::new(cfg.d_model, 1e-5, device),
            proj1: LinearConfig::new(cfg.d_model, cfg.d_model)
                .with_bias(true)
                .init(device),
            proj2: LinearConfig::new(cfg.d_model, cfg.output_dim)
                .with_bias(true)
                .init(device),
            n_window: cfg.n_window,
            n_window_infer: cfg.n_window_infer,
            d_model: cfg.d_model,
            max_source_positions: cfg.max_source_positions,
        }
    }

    /// 对 `[n_mels, n_frames]` Mel 频谱编码为 `[1, N_audio_tokens, output_dim]` 音频特征向量
    pub fn forward(&self, mel: Tensor<B, 2>) -> Tensor<B, 3> {
        let [n_mels, total_frames] = mel.dims();
        let device = mel.device();
        let chunk_frames = (self.n_window * 2).max(1);

        let mut chunk_outputs = Vec::new();
        let mut chunk_lengths = Vec::new();
        let mut start = 0;

        while start < total_frames {
            let end = (start + chunk_frames).min(total_frames);
            let len = end - start;
            let chunk = mel
                .clone()
                .slice([0..n_mels, start..end])
                .reshape([1, 1, n_mels, len]);

            let x = gelu(self.conv2d1.forward(chunk));
            let x = gelu(self.conv2d2.forward(x));
            let x = gelu(self.conv2d3.forward(x));

            // [1, C, F/8, T_out] -> [1, T_out, C, F/8] -> [T_out, C * F/8]
            let [_, c, f_out, t_out] = x.dims();
            let flat = x.permute([0, 3, 1, 2]).reshape([t_out, c * f_out]);
            let proj = self.conv_out.forward(flat);

            let pos_emb = build_sinusoidal_pos_emb::<B>(
                t_out.min(self.max_source_positions),
                self.d_model,
                &device,
            );
            let proj = if t_out <= self.max_source_positions {
                proj + pos_emb
            } else {
                proj
            };
            chunk_outputs.push(proj);
            chunk_lengths.push(t_out);
            start = end;
        }

        let seq = Tensor::cat(chunk_outputs, 0).unsqueeze::<3>();
        let [_, total_tokens, _] = seq.dims();
        let attn_mask = build_window_attention_mask::<B>(
            &chunk_lengths,
            self.n_window,
            self.n_window_infer,
            total_tokens,
            &device,
        );

        let mut h = seq;
        for layer in &self.layers {
            h = layer.forward(h, attn_mask.as_ref());
        }

        let h = self.ln_post.forward(h);
        let h = gelu(self.proj1.forward(h));
        self.proj2.forward(h)
    }
}

/// 构造 Whisper 风格的正弦位置编码 `[seq_len, d_model]`
fn build_sinusoidal_pos_emb<B: Backend>(
    seq_len: usize,
    d_model: usize,
    device: &B::Device,
) -> Tensor<B, 2> {
    let half = d_model / 2;
    let log_timescale = 10_000.0_f64.ln() / (half.saturating_sub(1).max(1)) as f64;
    let mut data = vec![0.0_f32; seq_len * d_model];
    for pos in 0..seq_len {
        let p = pos as f64;
        for i in 0..half {
            let inv = (-log_timescale * i as f64).exp();
            let angle = p * inv;
            data[pos * d_model + i] = angle.sin() as f32;
            data[pos * d_model + half + i] = angle.cos() as f32;
        }
    }
    Tensor::from_data(TensorData::new(data, [seq_len, d_model]), device)
}

/// 按 `n_window_infer` 分组构造分块对角注意力掩码（同一推理窗口内互不可见为 0.0，跨窗口为 -1e9）
fn build_window_attention_mask<B: Backend>(
    chunk_out_lens: &[usize],
    n_window: usize,
    n_window_infer: usize,
    total_tokens: usize,
    device: &B::Device,
) -> Option<Tensor<B, 4>> {
    let chunks_per_window = (n_window_infer / (n_window * 2).max(1)).max(1);
    if chunk_out_lens.len() <= chunks_per_window {
        return None;
    }

    let mut group_spans = Vec::new();
    let mut cur_start = 0;
    for group in chunk_out_lens.chunks(chunks_per_window) {
        let len: usize = group.iter().sum();
        group_spans.push((cur_start, cur_start + len));
        cur_start += len;
    }

    let mut mask = vec![-1e9_f32; total_tokens * total_tokens];
    for (s, e) in group_spans {
        for r in s..e {
            for c in s..e {
                mask[r * total_tokens + c] = 0.0;
            }
        }
    }
    Some(Tensor::from_data(
        TensorData::new(mask, [1, 1, total_tokens, total_tokens]),
        device,
    ))
}
