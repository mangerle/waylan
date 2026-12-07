//! CPU 极速推理权重读取器与 Qwen3 音频编码器实现
//!
//! # 设计原理
//! - **实现初衷**：通过轻量零拷贝 `safetensors` 头部解析与 `memmap2` 映射并行将 `BF16` 权重量化为 `Q8Matrix`，
//!   并实现基于 `im2col + Q8Matrix` 加速的音频编码器前向计算。

use std::collections::HashMap;

use rayon::prelude::*;
use serde::Deserialize;

use super::llm_config::AudioEncoderConfig;
use super::q8_kernel::{Q8Matrix, bf16_bytes_to_f32};
use super::q8_vec_ops::{
    Conv2dParams, conv2d_3x3_s2_p1_gelu, conv2d_q8_s2_p1_gelu, gelu_inplace, layernorm_inplace,
    softmax_inplace,
};
use crate::error::VoiceError;

#[derive(Deserialize)]
struct StTensorMeta {
    shape: Vec<usize>,
    data_offsets: [usize; 2],
}

/// 零拷贝 Safetensors 内存映射读取器
pub(super) struct StReader<'a> {
    data: &'a [u8],
    metas: HashMap<String, StTensorMeta>,
}

impl<'a> StReader<'a> {
    /// 解析 safetensors 文件头并建立张量索引表
    pub fn parse(mmap: &'a [u8]) -> Result<Self, VoiceError> {
        if mmap.len() < 8 {
            return Err(VoiceError::RecognizerUnavailable {
                reason: "safetensors 文件长度不足 8 字节".to_string(),
            });
        }
        let hdr_len = u64::from_le_bytes(mmap[..8].try_into().unwrap_or([0; 8])) as usize;
        if mmap.len() < 8 + hdr_len {
            return Err(VoiceError::RecognizerUnavailable {
                reason: "safetensors 头部长度越界".to_string(),
            });
        }
        let raw_hdr: HashMap<String, serde_json::Value> =
            serde_json::from_slice(&mmap[8..8 + hdr_len]).map_err(|e| {
                VoiceError::RecognizerUnavailable {
                    reason: format!("解析 safetensors JSON 头失败: {e}"),
                }
            })?;
        let mut metas = HashMap::with_capacity(raw_hdr.len());
        for (k, v) in raw_hdr {
            if k == "__metadata__" {
                continue;
            }
            if let Ok(meta) = serde_json::from_value::<StTensorMeta>(v) {
                metas.insert(k, meta);
            }
        }
        Ok(Self {
            data: &mmap[8 + hdr_len..],
            metas,
        })
    }

    pub fn tensor_bytes(&self, name: &str) -> Result<(&[usize], &'a [u8]), VoiceError> {
        let meta = self
            .metas
            .get(name)
            .ok_or_else(|| VoiceError::RecognizerUnavailable {
                reason: format!("缺少权重张量 {name}"),
            })?;
        let [s, e] = meta.data_offsets;
        if e > self.data.len() || s > e {
            return Err(VoiceError::RecognizerUnavailable {
                reason: format!("张量 {name} 数据偏移越界: [{s}, {e}]"),
            });
        }
        Ok((&meta.shape, &self.data[s..e]))
    }

    pub fn f32_vec(&self, name: &str) -> Result<Vec<f32>, VoiceError> {
        let (_, bytes) = self.tensor_bytes(name)?;
        Ok(bf16_bytes_to_f32(bytes))
    }

    pub fn q8_linear(&self, w_name: &str, b_name: Option<&str>) -> Result<Q8Matrix, VoiceError> {
        let (shape, bytes) = self.tensor_bytes(w_name)?;
        if shape.len() != 2 {
            return Err(VoiceError::RecognizerUnavailable {
                reason: format!("线性层 {w_name} 维度非 2D: {shape:?}"),
            });
        }
        let bias = match b_name {
            Some(bn) => Some(self.f32_vec(bn)?),
            None => None,
        };
        Ok(Q8Matrix::from_bf16_bytes(bytes, shape[0], shape[1], bias))
    }
}

pub(super) struct FastEncoderLayer {
    pub attn_ln_w: Vec<f32>,
    pub attn_ln_b: Vec<f32>,
    pub q_proj: Q8Matrix,
    pub k_proj: Q8Matrix,
    pub v_proj: Q8Matrix,
    pub out_proj: Q8Matrix,
    pub final_ln_w: Vec<f32>,
    pub final_ln_b: Vec<f32>,
    pub fc1: Q8Matrix,
    pub fc2: Q8Matrix,
}

pub(super) struct FastAudioTower {
    pub conv1_w: Vec<f32>,
    pub conv1_b: Vec<f32>,
    pub conv2_q8: Q8Matrix,
    pub conv3_q8: Q8Matrix,
    pub conv_out: Q8Matrix,
    pub layers: Vec<FastEncoderLayer>,
    pub ln_post_w: Vec<f32>,
    pub ln_post_b: Vec<f32>,
    pub proj1: Q8Matrix,
    pub proj2: Q8Matrix,
}

pub(super) struct FastDecoderLayer {
    pub in_ln_w: Vec<f32>,
    pub qkv_proj: Q8Matrix,
    pub o_proj: Q8Matrix,
    pub q_norm_w: Vec<f32>,
    pub k_norm_w: Vec<f32>,
    pub post_ln_w: Vec<f32>,
    pub gate_up_proj: Q8Matrix,
    pub down_proj: Q8Matrix,
}

/// 并行加载音频编码器权重
pub(super) fn load_audio_tower(
    r: &StReader<'_>,
    n_layers: usize,
) -> Result<FastAudioTower, VoiceError> {
    let layers = (0..n_layers)
        .into_par_iter()
        .map(|i| {
            let p = format!("thinker.audio_tower.layers.{i}");
            Ok(FastEncoderLayer {
                attn_ln_w: r.f32_vec(&format!("{p}.self_attn_layer_norm.weight"))?,
                attn_ln_b: r.f32_vec(&format!("{p}.self_attn_layer_norm.bias"))?,
                q_proj: r.q8_linear(
                    &format!("{p}.self_attn.q_proj.weight"),
                    Some(&format!("{p}.self_attn.q_proj.bias")),
                )?,
                k_proj: r.q8_linear(
                    &format!("{p}.self_attn.k_proj.weight"),
                    Some(&format!("{p}.self_attn.k_proj.bias")),
                )?,
                v_proj: r.q8_linear(
                    &format!("{p}.self_attn.v_proj.weight"),
                    Some(&format!("{p}.self_attn.v_proj.bias")),
                )?,
                out_proj: r.q8_linear(
                    &format!("{p}.self_attn.out_proj.weight"),
                    Some(&format!("{p}.self_attn.out_proj.bias")),
                )?,
                final_ln_w: r.f32_vec(&format!("{p}.final_layer_norm.weight"))?,
                final_ln_b: r.f32_vec(&format!("{p}.final_layer_norm.bias"))?,
                fc1: r.q8_linear(&format!("{p}.fc1.weight"), Some(&format!("{p}.fc1.bias")))?,
                fc2: r.q8_linear(&format!("{p}.fc2.weight"), Some(&format!("{p}.fc2.bias")))?,
            })
        })
        .collect::<Result<Vec<_>, VoiceError>>()?;

    let (c2_shape, c2_bytes) = r.tensor_bytes("thinker.audio_tower.conv2d2.weight")?;
    let conv2_q8 = Q8Matrix::from_bf16_bytes(
        c2_bytes,
        c2_shape[0],
        c2_shape[1] * 9,
        Some(r.f32_vec("thinker.audio_tower.conv2d2.bias")?),
    );
    let (c3_shape, c3_bytes) = r.tensor_bytes("thinker.audio_tower.conv2d3.weight")?;
    let conv3_q8 = Q8Matrix::from_bf16_bytes(
        c3_bytes,
        c3_shape[0],
        c3_shape[1] * 9,
        Some(r.f32_vec("thinker.audio_tower.conv2d3.bias")?),
    );

    Ok(FastAudioTower {
        conv1_w: r.f32_vec("thinker.audio_tower.conv2d1.weight")?,
        conv1_b: r.f32_vec("thinker.audio_tower.conv2d1.bias")?,
        conv2_q8,
        conv3_q8,
        conv_out: r.q8_linear("thinker.audio_tower.conv_out.weight", None)?,
        layers,
        ln_post_w: r.f32_vec("thinker.audio_tower.ln_post.weight")?,
        ln_post_b: r.f32_vec("thinker.audio_tower.ln_post.bias")?,
        proj1: r.q8_linear(
            "thinker.audio_tower.proj1.weight",
            Some("thinker.audio_tower.proj1.bias"),
        )?,
        proj2: r.q8_linear(
            "thinker.audio_tower.proj2.weight",
            Some("thinker.audio_tower.proj2.bias"),
        )?,
    })
}

/// 加载单层文本解码器权重（合并 Q/K/V 与 Gate/Up 投影矩阵）
pub(super) fn load_decoder_layer(
    r: &StReader<'_>,
    i: usize,
) -> Result<FastDecoderLayer, VoiceError> {
    let p = format!("thinker.model.layers.{i}");
    let (qs, qb) = r.tensor_bytes(&format!("{p}.self_attn.q_proj.weight"))?;
    let (ks, kb) = r.tensor_bytes(&format!("{p}.self_attn.k_proj.weight"))?;
    let (vs, vb) = r.tensor_bytes(&format!("{p}.self_attn.v_proj.weight"))?;
    let qkv_proj = Q8Matrix::from_bf16_concat(&[(qb, qs[0]), (kb, ks[0]), (vb, vs[0])], qs[1]);

    let (gs, gb) = r.tensor_bytes(&format!("{p}.mlp.gate_proj.weight"))?;
    let (us, ub) = r.tensor_bytes(&format!("{p}.mlp.up_proj.weight"))?;
    let gate_up_proj = Q8Matrix::from_bf16_concat(&[(gb, gs[0]), (ub, us[0])], gs[1]);

    Ok(FastDecoderLayer {
        in_ln_w: r.f32_vec(&format!("{p}.input_layernorm.weight"))?,
        qkv_proj,
        o_proj: r.q8_linear(&format!("{p}.self_attn.o_proj.weight"), None)?,
        q_norm_w: r.f32_vec(&format!("{p}.self_attn.q_norm.weight"))?,
        k_norm_w: r.f32_vec(&format!("{p}.self_attn.k_norm.weight"))?,
        post_ln_w: r.f32_vec(&format!("{p}.post_attention_layernorm.weight"))?,
        gate_up_proj,
        down_proj: r.q8_linear(&format!("{p}.mlp.down_proj.weight"), None)?,
    })
}

/// 执行 Qwen3 音频编码器前向推理（Conv2d 8x 下采样 + 18 层编码器 + 投影头）
pub(super) fn run_audio_tower(
    audio: &FastAudioTower,
    cfg: &AudioEncoderConfig,
    mel: &[f32],
    n_mels: usize,
    total_frames: usize,
) -> Vec<f32> {
    let chunk_frames = (cfg.n_window * 2).max(1);
    let d_model = cfg.d_model;
    let ch = cfg.downsample_hidden_size;

    let mut all_hidden = Vec::new();
    let mut chunk_lens = Vec::new();
    let mut start = 0;

    while start < total_frames {
        let end = (start + chunk_frames).min(total_frames);
        let len = end - start;
        let mut chunk = vec![0.0_f32; n_mels * len];
        for m in 0..n_mels {
            chunk[m * len..(m + 1) * len]
                .copy_from_slice(&mel[m * total_frames + start..m * total_frames + end]);
        }
        let (c1, h1, w1) = conv2d_3x3_s2_p1_gelu(
            &chunk,
            Conv2dParams {
                in_c: 1,
                out_c: ch,
                h_in: n_mels,
                w_in: len,
                weight: &audio.conv1_w,
                bias: &audio.conv1_b,
            },
        );
        let (c2, h2, w2) = conv2d_q8_s2_p1_gelu(&c1, ch, h1, w1, &audio.conv2_q8);
        let (c3, h3, w3) = conv2d_q8_s2_p1_gelu(&c2, ch, h2, w2, &audio.conv3_q8);

        let flat_dim = ch * h3;
        let mut perm = vec![0.0_f32; w3 * flat_dim];
        for t in 0..w3 {
            for c in 0..ch {
                for f in 0..h3 {
                    perm[t * flat_dim + c * h3 + f] = c3[(c * h3 + f) * w3 + t];
                }
            }
        }
        let mut proj = vec![0.0_f32; w3 * d_model];
        audio.conv_out.matmul_rows(&perm, w3, &mut proj);
        add_sinusoidal_pos(&mut proj, w3, d_model);
        all_hidden.extend_from_slice(&proj);
        chunk_lens.push(w3);
        start = end;
    }

    let total_tokens = all_hidden.len() / d_model;
    let chunks_per_win = (cfg.n_window_infer / chunk_frames).max(1);
    let spans = compute_window_spans(&chunk_lens, chunks_per_win, total_tokens);

    let n_heads = cfg.encoder_attention_heads;
    let head_dim = d_model / n_heads;
    let ffn_dim = cfg.encoder_ffn_dim;
    let mut norm_buf = vec![0.0_f32; total_tokens * d_model];
    let mut q_buf = vec![0.0_f32; total_tokens * d_model];
    let mut k_buf = vec![0.0_f32; total_tokens * d_model];
    let mut v_buf = vec![0.0_f32; total_tokens * d_model];
    let mut attn_out = vec![0.0_f32; total_tokens * d_model];
    let mut proj_buf = vec![0.0_f32; total_tokens * d_model];
    let mut ffn1 = vec![0.0_f32; total_tokens * ffn_dim];

    for layer in &audio.layers {
        norm_buf.copy_from_slice(&all_hidden);
        for t in 0..total_tokens {
            layernorm_inplace(
                &mut norm_buf[t * d_model..(t + 1) * d_model],
                &layer.attn_ln_w,
                &layer.attn_ln_b,
                1e-5,
            );
        }
        layer
            .q_proj
            .matmul_rows(&norm_buf, total_tokens, &mut q_buf);
        layer
            .k_proj
            .matmul_rows(&norm_buf, total_tokens, &mut k_buf);
        layer
            .v_proj
            .matmul_rows(&norm_buf, total_tokens, &mut v_buf);
        encoder_mha(
            &q_buf,
            &k_buf,
            &v_buf,
            &mut attn_out,
            EncoderMhaConfig {
                spans: &spans,
                total_tokens,
                n_heads,
                head_dim,
            },
        );
        layer
            .out_proj
            .matmul_rows(&attn_out, total_tokens, &mut proj_buf);
        for (h, &p) in all_hidden.iter_mut().zip(proj_buf.iter()) {
            *h += p;
        }

        norm_buf.copy_from_slice(&all_hidden);
        for t in 0..total_tokens {
            layernorm_inplace(
                &mut norm_buf[t * d_model..(t + 1) * d_model],
                &layer.final_ln_w,
                &layer.final_ln_b,
                1e-5,
            );
        }
        layer.fc1.matmul_rows(&norm_buf, total_tokens, &mut ffn1);
        gelu_inplace(&mut ffn1);
        layer.fc2.matmul_rows(&ffn1, total_tokens, &mut proj_buf);
        for (h, &p) in all_hidden.iter_mut().zip(proj_buf.iter()) {
            *h += p;
        }
    }

    for t in 0..total_tokens {
        layernorm_inplace(
            &mut all_hidden[t * d_model..(t + 1) * d_model],
            &audio.ln_post_w,
            &audio.ln_post_b,
            1e-5,
        );
    }
    let mut p1 = vec![0.0_f32; total_tokens * d_model];
    audio.proj1.matmul_rows(&all_hidden, total_tokens, &mut p1);
    gelu_inplace(&mut p1);
    let mut out = vec![0.0_f32; total_tokens * cfg.output_dim];
    audio.proj2.matmul_rows(&p1, total_tokens, &mut out);
    out
}

fn add_sinusoidal_pos(proj: &mut [f32], seq_len: usize, d_model: usize) {
    let half = d_model / 2;
    let log_ts = 10_000.0_f64.ln() / (half.saturating_sub(1).max(1)) as f64;
    for pos in 0..seq_len {
        let p = pos as f64;
        for i in 0..half {
            let angle = p * (-log_ts * i as f64).exp();
            proj[pos * d_model + i] += angle.sin() as f32;
            proj[pos * d_model + half + i] += angle.cos() as f32;
        }
    }
}

fn compute_window_spans(
    chunk_lens: &[usize],
    chunks_per_win: usize,
    total: usize,
) -> Vec<(usize, usize)> {
    if chunk_lens.len() <= chunks_per_win {
        return vec![(0, total)];
    }
    let mut spans = Vec::new();
    let mut s = 0;
    for g in chunk_lens.chunks(chunks_per_win) {
        let len: usize = g.iter().sum();
        spans.push((s, s + len));
        s += len;
    }
    spans
}

struct EncoderMhaConfig<'a> {
    spans: &'a [(usize, usize)],
    total_tokens: usize,
    n_heads: usize,
    head_dim: usize,
}

fn encoder_mha(q: &[f32], k: &[f32], v: &[f32], out: &mut [f32], cfg: EncoderMhaConfig<'_>) {
    let EncoderMhaConfig {
        spans,
        total_tokens,
        n_heads,
        head_dim,
    } = cfg;
    let d_model = n_heads * head_dim;
    let scale = (head_dim as f32).sqrt().recip();
    out.fill(0.0);
    let mut scores = vec![0.0_f32; total_tokens];
    for &(ws, we) in spans {
        let win_len = we - ws;
        for t_q in ws..we {
            for h in 0..n_heads {
                let q_row = &q[t_q * d_model + h * head_dim..t_q * d_model + (h + 1) * head_dim];
                for t_k in ws..we {
                    let k_row =
                        &k[t_k * d_model + h * head_dim..t_k * d_model + (h + 1) * head_dim];
                    let dot: f32 = q_row.iter().zip(k_row.iter()).map(|(a, b)| a * b).sum();
                    scores[t_k - ws] = dot * scale;
                }
                softmax_inplace(&mut scores[..win_len]);
                let out_row =
                    &mut out[t_q * d_model + h * head_dim..t_q * d_model + (h + 1) * head_dim];
                for t_k in ws..we {
                    let p = scores[t_k - ws];
                    let v_row =
                        &v[t_k * d_model + h * head_dim..t_k * d_model + (h + 1) * head_dim];
                    for (dst, &val) in out_row.iter_mut().zip(v_row.iter()) {
                        *dst += p * val;
                    }
                }
            }
        }
    }
}
