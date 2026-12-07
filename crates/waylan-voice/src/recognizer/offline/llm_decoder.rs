//! 通用自回归文本解码器（配置驱动，支持 Qwen3 / Qwen2 系列 Audio-LLM 文本骨干）
//!
//! # 设计原理
//! - **实现初衷**：将因果自注意力、SwiGLU MLP 与自回归贪心解码封装为与具体模型尺寸解耦的通用解码器，
//!   由 [`TextDecoderConfig`] 动态驱动，避免为 0.6B/1.7B/3B 等不同规格重复编写网络代码。
//! - **核心优势**：
//!   1. Prefill 与 Decode 阶段仅对最后一个时间步执行 LM Head 投影，大幅降低 `[T, vocab_size]` 显存峰值；
//!   2. 配合 [`super::llm_ops`] 中的分块词表与块量化机制，在桌面级核显上兼顾低显存与精确数值输出。
//! - **代价与局限**：当前以贪心解码（Greedy Decoding）为主，并假设批大小固定为 1（端侧单路语音识别场景）。

use std::collections::HashSet;

use burn::module::Module;
use burn::nn::{Embedding, EmbeddingConfig, Linear, LinearConfig};
use burn::tensor::activation::silu;
use burn::tensor::backend::Backend;
use burn::tensor::{Int, Tensor, TensorData};

use super::llm_config::TextDecoderConfig;
use super::llm_ops::{
    GqaAttentionParams, LayerKvCache, RmsNormLayer, RopeCache, compute_gqa_attention,
    is_cpu_backend, safe_linear_3d,
};

/// Qwen3/Qwen2 分组查询注意力层（支持可选 QK-Norm 与线性层 bias）
#[derive(Module, Debug)]
pub(super) struct CausalSelfAttention<B: Backend> {
    pub q_proj: Linear<B>,
    pub k_proj: Linear<B>,
    pub v_proj: Linear<B>,
    pub o_proj: Linear<B>,
    pub q_norm: Option<RmsNormLayer<B>>,
    pub k_norm: Option<RmsNormLayer<B>>,
    n_heads: usize,
    n_kv_heads: usize,
    head_dim: usize,
}

impl<B: Backend> CausalSelfAttention<B> {
    /// 根据解码器配置初始化注意力层
    pub fn new(cfg: &TextDecoderConfig, has_qk_norm: bool, device: &B::Device) -> Self {
        let h = cfg.hidden_size;
        let d = cfg.effective_head_dim();
        let q_dim = cfg.num_attention_heads * d;
        let kv_dim = cfg.num_key_value_heads * d;
        Self {
            q_proj: LinearConfig::new(h, q_dim)
                .with_bias(cfg.attention_bias)
                .init(device),
            k_proj: LinearConfig::new(h, kv_dim)
                .with_bias(cfg.attention_bias)
                .init(device),
            v_proj: LinearConfig::new(h, kv_dim)
                .with_bias(cfg.attention_bias)
                .init(device),
            o_proj: LinearConfig::new(q_dim, h).with_bias(false).init(device),
            q_norm: has_qk_norm.then(|| RmsNormLayer::new(d, cfg.rms_norm_eps, device)),
            k_norm: has_qk_norm.then(|| RmsNormLayer::new(d, cfg.rms_norm_eps, device)),
            n_heads: cfg.num_attention_heads,
            n_kv_heads: cfg.num_key_value_heads,
            head_dim: d,
        }
    }

    /// 执行单步或整段带 KV-Cache 的因果自注意力计算
    pub fn forward(
        &self,
        x: Tensor<B, 3>,
        rope: &RopeCache<B>,
        cache: &mut LayerKvCache<B>,
        offset: usize,
        causal_mask: Option<&Tensor<B, 4>>,
    ) -> Tensor<B, 3> {
        let [b, t, _] = x.dims();
        let mut q =
            safe_linear_3d(&self.q_proj, x.clone()).reshape([b, t, self.n_heads, self.head_dim]);
        let mut k =
            safe_linear_3d(&self.k_proj, x.clone()).reshape([b, t, self.n_kv_heads, self.head_dim]);
        let v = safe_linear_3d(&self.v_proj, x)
            .reshape([b, t, self.n_kv_heads, self.head_dim])
            .swap_dims(1, 2);

        if let Some(ref qn) = self.q_norm {
            q = qn.forward(q);
        }
        if let Some(ref kn) = self.k_norm {
            k = kn.forward(k);
        }

        let q = rope.apply(q.swap_dims(1, 2), offset);
        let k = rope.apply(k.swap_dims(1, 2), offset);
        let (k_all, v_all) = cache.append(k, v);

        let attn_out = compute_gqa_attention(
            q,
            k_all,
            v_all,
            GqaAttentionParams {
                n_heads: self.n_heads,
                n_kv_heads: self.n_kv_heads,
                head_dim: self.head_dim,
                causal_mask,
            },
        );
        let merged = attn_out
            .swap_dims(1, 2)
            .reshape([b, t, self.n_heads * self.head_dim]);
        safe_linear_3d(&self.o_proj, merged)
    }
}

/// SwiGLU 前馈网络层
#[derive(Module, Debug)]
pub(super) struct SwiGluMlp<B: Backend> {
    pub gate_proj: Linear<B>,
    pub up_proj: Linear<B>,
    pub down_proj: Linear<B>,
}

impl<B: Backend> SwiGluMlp<B> {
    /// 初始化 SwiGLU MLP
    pub fn new(hidden_size: usize, intermediate_size: usize, device: &B::Device) -> Self {
        Self {
            gate_proj: LinearConfig::new(hidden_size, intermediate_size)
                .with_bias(false)
                .init(device),
            up_proj: LinearConfig::new(hidden_size, intermediate_size)
                .with_bias(false)
                .init(device),
            down_proj: LinearConfig::new(intermediate_size, hidden_size)
                .with_bias(false)
                .init(device),
        }
    }

    /// 前向计算：`down_proj(silu(gate_proj(x)) * up_proj(x))`
    pub fn forward(&self, x: Tensor<B, 3>) -> Tensor<B, 3> {
        let gate = silu(safe_linear_3d(&self.gate_proj, x.clone()));
        let up = safe_linear_3d(&self.up_proj, x);
        safe_linear_3d(&self.down_proj, gate * up)
    }
}

/// 单层 Transformer 解码器块
#[derive(Module, Debug)]
pub(super) struct DecoderLayer<B: Backend> {
    pub input_layernorm: RmsNormLayer<B>,
    pub self_attn: CausalSelfAttention<B>,
    pub post_attention_layernorm: RmsNormLayer<B>,
    pub mlp: SwiGluMlp<B>,
}

impl<B: Backend> DecoderLayer<B> {
    /// 初始化单层解码器块
    pub fn new(cfg: &TextDecoderConfig, has_qk_norm: bool, device: &B::Device) -> Self {
        Self {
            input_layernorm: RmsNormLayer::new(cfg.hidden_size, cfg.rms_norm_eps, device),
            self_attn: CausalSelfAttention::new(cfg, has_qk_norm, device),
            post_attention_layernorm: RmsNormLayer::new(cfg.hidden_size, cfg.rms_norm_eps, device),
            mlp: SwiGluMlp::new(cfg.hidden_size, cfg.intermediate_size, device),
        }
    }

    /// 执行单层前向残差计算
    pub fn forward(
        &self,
        x: Tensor<B, 3>,
        rope: &RopeCache<B>,
        cache: &mut LayerKvCache<B>,
        offset: usize,
        causal_mask: Option<&Tensor<B, 4>>,
    ) -> Tensor<B, 3> {
        let residual = x.clone();
        let normed = self.input_layernorm.forward(x);
        let attn_out = self
            .self_attn
            .forward(normed, rope, cache, offset, causal_mask);
        let h = residual + attn_out;

        let residual2 = h.clone();
        let normed2 = self.post_attention_layernorm.forward(h);
        residual2 + self.mlp.forward(normed2)
    }
}

/// 通用自回归文本骨干网络（对齐 HuggingFace `thinker.model` 权重树结构）
#[derive(Module, Debug)]
pub(super) struct GenericCausalLmModel<B: Backend> {
    pub embed_tokens: Embedding<B>,
    pub layers: Vec<DecoderLayer<B>>,
    pub norm: RmsNormLayer<B>,
}

impl<B: Backend> GenericCausalLmModel<B> {
    /// 根据 [`TextDecoderConfig`] 动态构造完整解码器层堆叠
    pub fn new(cfg: &TextDecoderConfig, has_qk_norm: bool, device: &B::Device) -> Self {
        let mut layers = Vec::with_capacity(cfg.num_hidden_layers);
        for _ in 0..cfg.num_hidden_layers {
            layers.push(DecoderLayer::new(cfg, has_qk_norm, device));
        }
        Self {
            embed_tokens: EmbeddingConfig::new(cfg.vocab_size, cfg.hidden_size).init(device),
            layers,
            norm: RmsNormLayer::new(cfg.hidden_size, cfg.rms_norm_eps, device),
        }
    }

    /// 根据 Token ID 序列查询嵌入向量 `[B, T, hidden_size]`
    pub fn embed_ids(&self, ids: Tensor<B, 2, Int>) -> Tensor<B, 3> {
        self.embed_tokens.forward(ids)
    }

    /// 对输入嵌入序列 `[1, T, hidden_size]` 运行全层前向，仅返回最后一步的词表 Logits `[1, vocab_size]`
    pub fn forward_embeds_last_logits(
        &self,
        mut hidden: Tensor<B, 3>,
        rope: &RopeCache<B>,
        caches: &mut [LayerKvCache<B>],
        offset: usize,
        lm_head: Option<&Linear<B>>,
        lm_chunks: Option<&[Tensor<B, 2>]>,
    ) -> Tensor<B, 2> {
        let [b, t, d] = hidden.dims();
        let causal_mask = if t > 1 {
            Some(build_causal_mask::<B>(t, offset, &hidden.device()))
        } else {
            None
        };

        for (layer, cache) in self.layers.iter().zip(caches.iter_mut()) {
            hidden = layer.forward(hidden, rope, cache, offset, causal_mask.as_ref());
        }

        let device = hidden.device();
        let last_hidden = hidden.slice([0..b, (t - 1)..t, 0..d]);
        let normed = self.norm.forward(last_hidden).reshape([b, d]);
        let pad_m2 = b == 1 && !is_cpu_backend::<B>();
        let normed_safe = if pad_m2 {
            Tensor::cat(vec![normed, Tensor::zeros([1, d], &device)], 0)
        } else {
            normed
        };
        let logits_full = match (lm_head, lm_chunks) {
            (Some(head), _) => head.forward(normed_safe),
            (None, Some(chunks)) => {
                let parts: Vec<Tensor<B, 2>> = chunks
                    .iter()
                    .map(|c| normed_safe.clone().matmul(c.clone()))
                    .collect();
                Tensor::cat(parts, 1)
            }
            (None, None) => normed_safe.matmul(self.embed_tokens.weight.val().transpose()),
        };
        if pad_m2 {
            let [_, vocab] = logits_full.dims();
            logits_full.slice([0..1, 0..vocab])
        } else {
            logits_full
        }
    }
}

/// 构造 `[1, 1, t_q, offset + t_q]` 上三角因果掩码（允许位置为 0.0，屏蔽未来位置为 -1e9）
fn build_causal_mask<B: Backend>(t_q: usize, offset: usize, device: &B::Device) -> Tensor<B, 4> {
    let t_k = offset + t_q;
    let mut data = Vec::with_capacity(t_q * t_k);
    for row in 0..t_q {
        let cur_pos = offset + row;
        for col in 0..t_k {
            if col <= cur_pos {
                data.push(0.0_f32);
            } else {
                data.push(-1e9_f32);
            }
        }
    }
    Tensor::from_data(TensorData::new(data, [1, 1, t_q, t_k]), device)
}

/// 自回归贪心解码调用参数对象
pub(super) struct GreedyDecodeParams<'a, B: Backend> {
    pub model: &'a GenericCausalLmModel<B>,
    pub lm_head: Option<&'a Linear<B>>,
    pub lm_chunks: Option<&'a [Tensor<B, 2>]>,
    pub rope: &'a RopeCache<B>,
    pub cfg: &'a TextDecoderConfig,
    pub eos_ids: &'a [u32],
    pub max_new_tokens: usize,
}

/// 贪心解码自回归生成循环，返回新生成的 Token ID 列表（不含输入 Prompt 与终止符）
pub(super) fn generate_greedy_tokens<B: Backend>(
    params: GreedyDecodeParams<'_, B>,
    prompt_embeds: Tensor<B, 3>,
) -> Vec<u32> {
    let GreedyDecodeParams {
        model,
        lm_head,
        lm_chunks,
        rope,
        cfg,
        eos_ids,
        max_new_tokens,
    } = params;
    let device = prompt_embeds.device();
    let [_, prompt_len, _] = prompt_embeds.dims();

    let mut caches: Vec<LayerKvCache<B>> = (0..cfg.num_hidden_layers)
        .map(|_| LayerKvCache::new())
        .collect();
    let eos_set: HashSet<u32> = eos_ids.iter().copied().collect();

    let t_prefill = std::time::Instant::now();
    let mut logits =
        model.forward_embeds_last_logits(prompt_embeds, rope, &mut caches, 0, lm_head, lm_chunks);
    let prefill_ms = t_prefill.elapsed().as_secs_f64() * 1000.0;
    let t_gen = std::time::Instant::now();
    let mut generated = Vec::with_capacity(max_new_tokens.min(128));

    for offset in (prompt_len..).take(max_new_tokens) {
        let next_id = argmax_token_id(logits);
        if eos_set.contains(&next_id) {
            break;
        }
        generated.push(next_id);

        let next_id_tensor =
            Tensor::<B, 2, Int>::from_data(TensorData::new(vec![next_id as i64], [1, 1]), &device);
        let next_embed = model.embed_ids(next_id_tensor);
        logits = model.forward_embeds_last_logits(
            next_embed,
            rope,
            &mut caches,
            offset,
            lm_head,
            lm_chunks,
        );
    }
    let gen_ms = t_gen.elapsed().as_secs_f64() * 1000.0;
    log::info!(
        "[Qwen3-ASR] 解码分解: prefill={prefill_ms:.1}ms (prompt_len={prompt_len}), auto_reg={gen_ms:.1}ms (steps={}, {:.1}ms/tok)",
        generated.len(),
        gen_ms / generated.len().max(1) as f64
    );

    generated
}

/// 提取 `[1, vocab_size]` Logits 中最大概率对应的 Token ID（规避 WGPU 15 万维 argmax 规约误差）
pub(super) fn argmax_token_id<B: Backend>(logits: Tensor<B, 2>) -> u32 {
    let Ok(vals) = logits.into_data().convert::<f32>().to_vec::<f32>() else {
        return 0;
    };
    vals.iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(idx, _)| idx as u32)
        .unwrap_or(0)
}
