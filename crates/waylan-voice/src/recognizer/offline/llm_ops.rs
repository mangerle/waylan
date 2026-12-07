//! 通用 Audio-LLM 底层算子、KV-Cache、RoPE 与量化辅助模块
//!
//! # 设计原理
//! - **实现初衷**：将通用解码器依赖的基础算子（RMSNorm、RoPE、GQA 注意力、KV 缓存、2D 权重块量化与大词表分块）
//!   独立于网络结构之外，控制单文件体积并避免 WGPU 在特定尺寸下（`M=1`、大维度规约、单 Buffer >256MB）的内核精度异常。
//! - **核心优势**：集中隔离硬件后端差异与规约补丁，使上层解码器与编码器代码保持高度简洁与架构无关性。
//! - **代价与局限**：Decode 单步 GQA 点积在 CPU 端执行，适合单路端侧自回归生成场景。

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::HashMap;

use burn::module::{Module, ModuleMapper, Param};
use burn::nn::Linear;
use burn::tensor::backend::Backend;
use burn::tensor::ops::QuantizedTensor;
use burn::tensor::quantization::{
    BlockSize, Calibration, QTensorPrimitive, QuantLevel, QuantParam, QuantScheme, QuantValue,
    compute_q_params, compute_range,
};
use burn::tensor::{DType, Tensor, TensorData};
use waylan_config::InferencePrecision;

/// 编译期判断当前后端是否为纯 CPU `NdArray` 后端（用于跳过仅针对 WGPU 的规约/小矩阵补丁）
#[inline]
pub(super) fn is_cpu_backend<B: Backend>() -> bool {
    TypeId::of::<B>() == TypeId::of::<crate::burn_rt::CpuBackend>()
}

thread_local! {
    /// 线程局部缓存 WGPU 规约常量列向量 `[d_model, 1]`，避免每层每步重复分配与 CPU->GPU 上传
    static REDUCE_COL_CACHE: RefCell<HashMap<(TypeId, usize), Box<dyn Any>>> =
        RefCell::new(HashMap::new());
}

/// 获取或创建并缓存 `[d_model, 1]` 的均值规约列向量（元素均为 `1.0 / d_model`）
pub(super) fn cached_reduce_col<B: Backend>(d_model: usize, device: &B::Device) -> Tensor<B, 2> {
    let key = (TypeId::of::<B>(), d_model);
    REDUCE_COL_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(boxed) = map.get(&key)
            && let Some(tensor) = boxed.downcast_ref::<Tensor<B, 2>>()
        {
            return tensor.clone();
        }
        let inv_d = 1.0 / (d_model.max(1) as f32);
        let tensor =
            Tensor::<B, 2>::from_data(TensorData::new(vec![inv_d; d_model], [d_model, 1]), device);
        map.insert(key, Box::new(tensor.clone()));
        tensor
    })
}

/// 通用 RMSNorm 层（权重字段名为 `weight`，直接对齐 PyTorch safetensors 命名）
#[derive(Module, Debug)]
pub(super) struct RmsNormLayer<B: Backend> {
    /// 缩放权重 `[d_model]`
    pub weight: Param<Tensor<B, 1>>,
    /// 数值稳定项
    pub epsilon: f64,
}

impl<B: Backend> RmsNormLayer<B> {
    /// 初始化全 1 权重的 RMSNorm 层
    pub fn new(d_model: usize, epsilon: f64, device: &B::Device) -> Self {
        Self {
            weight: Param::from_tensor(Tensor::ones([d_model], device)),
            epsilon,
        }
    }

    /// 前向归一化（CPU 走原生 `mean_dim`，WGPU 使用预缓存 `matmul` 规约规避驱动精度误差）
    pub fn forward<const D: usize>(&self, x: Tensor<B, D>) -> Tensor<B, D> {
        let dtype = x.dtype();
        let x_f32 = x.cast(DType::F32);
        if is_cpu_backend::<B>() {
            let var = x_f32.clone().square().mean_dim(D - 1);
            let normed = x_f32 * (var + self.epsilon).sqrt().recip();
            return normed.cast(dtype) * self.weight.val().unsqueeze();
        }
        let dims = x_f32.dims();
        let d_model = dims[D - 1];
        let rows: usize = dims[..D - 1].iter().product();
        let device = x_f32.device();
        let reduce_col = cached_reduce_col::<B>(d_model, &device);

        let sq_2d = x_f32.clone().square().reshape([rows, d_model]);
        let var_2d = if rows == 1 {
            let padded = Tensor::cat(vec![sq_2d, Tensor::zeros([1, d_model], &device)], 0);
            padded.matmul(reduce_col).slice([0..1, 0..1])
        } else {
            sq_2d.matmul(reduce_col)
        };
        let mut var_shape = dims;
        var_shape[D - 1] = 1;
        let var = var_2d.reshape(var_shape);
        let normed = x_f32 * (var + self.epsilon).sqrt().recip();
        normed.cast(dtype) * self.weight.val().unsqueeze()
    }
}

/// 单层动态 KV-Cache（基于第 2 维序列拼接，规避 WGPU 非零偏移 `slice_assign` 潜在布局异常）
pub(super) struct LayerKvCache<B: Backend> {
    k: Option<Tensor<B, 4>>,
    v: Option<Tensor<B, 4>>,
}

impl<B: Backend> LayerKvCache<B> {
    /// 初始化空的单层 KV 缓存
    pub fn new() -> Self {
        Self { k: None, v: None }
    }

    /// 将当前步的新增 K/V（形状 `[1, n_kv_heads, seq_len, head_dim]`）追加至缓存并返回全量视图
    pub fn append(
        &mut self,
        new_k: Tensor<B, 4>,
        new_v: Tensor<B, 4>,
    ) -> (Tensor<B, 4>, Tensor<B, 4>) {
        let k_all = match self.k.take() {
            Some(prev) => Tensor::cat(vec![prev, new_k], 2),
            None => new_k,
        };
        let v_all = match self.v.take() {
            Some(prev) => Tensor::cat(vec![prev, new_v], 2),
            None => new_v,
        };
        self.k = Some(k_all.clone());
        self.v = Some(v_all.clone());
        (k_all, v_all)
    }
}

/// 预计算的 1D RoPE 余弦/正弦频率表（采用 HuggingFace `rotate_half` 切分约定）
pub(super) struct RopeCache<B: Backend> {
    cos: Tensor<B, 2>,
    sin: Tensor<B, 2>,
    head_dim: usize,
}

impl<B: Backend> RopeCache<B> {
    /// 预计算 `[max_pos, head_dim]` 的余弦/正弦表
    pub fn new(max_pos: usize, head_dim: usize, rope_theta: f64, device: &B::Device) -> Self {
        let half = head_dim / 2;
        let mut inv_freq = Vec::with_capacity(half);
        for i in 0..half {
            let exp = (2 * i) as f64 / head_dim as f64;
            inv_freq.push((1.0 / rope_theta.powf(exp)) as f32);
        }
        let mut cos_buf = Vec::with_capacity(max_pos * head_dim);
        let mut sin_buf = Vec::with_capacity(max_pos * head_dim);
        for pos in 0..max_pos {
            let p = pos as f32;
            for &freq in &inv_freq {
                cos_buf.push((p * freq).cos());
            }
            for &freq in &inv_freq {
                cos_buf.push((p * freq).cos());
            }
            for &freq in &inv_freq {
                sin_buf.push((p * freq).sin());
            }
            for &freq in &inv_freq {
                sin_buf.push((p * freq).sin());
            }
        }
        let cos = Tensor::from_data(TensorData::new(cos_buf, [max_pos, head_dim]), device);
        let sin = Tensor::from_data(TensorData::new(sin_buf, [max_pos, head_dim]), device);
        Self { cos, sin, head_dim }
    }

    /// 对 `[B, n_heads, T, head_dim]` 张量施加 `[offset .. offset + T]` 位置的旋转编码
    pub fn apply(&self, x: Tensor<B, 4>, offset: usize) -> Tensor<B, 4> {
        let [b, h, t, d] = x.dims();
        let half = self.head_dim / 2;
        let cos = self
            .cos
            .clone()
            .slice([offset..offset + t, 0..d])
            .reshape([1, 1, t, d]);
        let sin = self
            .sin
            .clone()
            .slice([offset..offset + t, 0..d])
            .reshape([1, 1, t, d]);
        let x1 = x.clone().slice([0..b, 0..h, 0..t, 0..half]);
        let x2 = x.clone().slice([0..b, 0..h, 0..t, half..d]);
        let rotated = Tensor::cat(vec![x2.neg(), x1], 3);
        x * cos + rotated * sin
    }
}

/// 安全执行 `Linear` 前向计算：在 WGPU 上当 `b * t == 1` 时临时补齐至 `2` 行以规避 `M=1` matvec Bug；CPU 直接原样计算
pub(super) fn safe_linear_3d<B: Backend>(linear: &Linear<B>, x: Tensor<B, 3>) -> Tensor<B, 3> {
    if is_cpu_backend::<B>() {
        return linear.forward(x);
    }
    let [b, t, d] = x.dims();
    if b * t == 1 {
        let out_dim = linear.weight.shape().dims[1];
        let device = x.device();
        let padded = Tensor::cat(vec![x, Tensor::zeros([1, 1, d], &device)], 1);
        linear.forward(padded).slice([0..1, 0..1, 0..out_dim])
    } else {
        linear.forward(x)
    }
}

/// 分组查询注意力（GQA）参数集合
pub(super) struct GqaAttentionParams<'a, B: Backend> {
    pub n_heads: usize,
    pub n_kv_heads: usize,
    pub head_dim: usize,
    pub causal_mask: Option<&'a Tensor<B, 4>>,
}

/// 分组查询注意力（GQA）核心计算，自动按 `n_heads / n_kv_heads` 广播 KV 头
pub(super) fn compute_gqa_attention<B: Backend>(
    q: Tensor<B, 4>,
    k: Tensor<B, 4>,
    v: Tensor<B, 4>,
    params: GqaAttentionParams<'_, B>,
) -> Tensor<B, 4> {
    let GqaAttentionParams {
        n_heads,
        n_kv_heads,
        head_dim,
        causal_mask,
    } = params;
    let [b, _, t_q, _] = q.dims();
    let [_, _, t_k, _] = k.dims();
    let n_rep = (n_heads / n_kv_heads.max(1)).max(1);
    let scale = (head_dim as f32).sqrt().recip();

    // 自回归 Decode 单步（t_q == 1）留在设备端完成，避免 CPU 往返；WGPU 端避开 4D swap_dims 小矩阵乘法 Bug
    if b == 1 && t_q == 1 && causal_mask.is_none() {
        if is_cpu_backend::<B>() {
            let q_grouped = q.reshape([1, n_kv_heads, n_rep, head_dim]);
            let scores = q_grouped.matmul(k.swap_dims(2, 3)) * scale;
            let probs = safe_softmax_4d(scores);
            return probs.matmul(v).reshape([1, n_heads, 1, head_dim]);
        }
        let device = q.device();
        let q_b = q.reshape([n_kv_heads, n_rep, 1, head_dim]);
        let k_b = k.reshape([n_kv_heads, 1, t_k, head_dim]);
        let qk = (q_b * k_b).reshape([n_heads * t_k, head_dim]);
        let ones_d = Tensor::<B, 2>::ones([head_dim, 1], &device);
        let scores = (qk.matmul(ones_d) * scale).reshape([1, n_heads, 1, t_k]);
        let probs = safe_softmax_4d(scores).reshape([n_kv_heads, n_rep, t_k, 1]);
        let v_b = v.reshape([n_kv_heads, 1, t_k, head_dim]);
        let weighted = (probs * v_b)
            .swap_dims(2, 3)
            .reshape([n_heads * head_dim, t_k]);
        let ones_t = Tensor::<B, 2>::ones([t_k, 1], &device);
        return weighted.matmul(ones_t).reshape([1, n_heads, 1, head_dim]);
    }

    let (k_exp, v_exp) = if n_rep > 1 {
        let k_r = k
            .reshape([b, n_kv_heads, 1, t_k, head_dim])
            .repeat_dim(2, n_rep)
            .reshape([b, n_heads, t_k, head_dim]);
        let v_r = v
            .reshape([b, n_kv_heads, 1, t_k, head_dim])
            .repeat_dim(2, n_rep)
            .reshape([b, n_heads, t_k, head_dim]);
        (k_r, v_r)
    } else {
        (k, v)
    };
    let mut scores = q.matmul(k_exp.swap_dims(2, 3)) * scale;
    if let Some(mask) = causal_mask {
        scores = scores + mask.clone().slice([0..1, 0..1, 0..t_q, 0..t_k]);
    }
    let probs = safe_softmax_4d(scores);
    probs.matmul(v_exp)
}

/// 对 `[B, H, T_q, T_k]` 注意力分数沿最后一维执行数值稳定的 Softmax（WGPU 走 `max_dim` + 2D `matmul` 规约，避免 `sum_dim` 误差与 CPU 同步）
pub(super) fn safe_softmax_4d<B: Backend>(scores: Tensor<B, 4>) -> Tensor<B, 4> {
    if is_cpu_backend::<B>() {
        return burn::tensor::activation::softmax(scores, 3);
    }
    let [b, h, t_q, t_k] = scores.dims();
    let device = scores.device();
    let max_val = scores.clone().max_dim(3);
    let exp = (scores - max_val).exp();
    let rows = b * h * t_q;
    let ones = Tensor::<B, 2>::ones([t_k, 1], &device);
    let sum = exp
        .clone()
        .reshape([rows, t_k])
        .matmul(ones)
        .reshape([b, h, t_q, 1]);
    exp / sum
}

/// 自适应 2D 权重矩阵量化器（仅量化 Transformer 层内 2D 矩阵，跳过大词表与 1D Norm 参数）
pub(super) struct LinearWeightQuantizer {
    scheme: QuantScheme,
}

impl LinearWeightQuantizer {
    /// 按指定精度构建量化方案；对于 `Fp16` 返回 `None`
    pub fn for_precision<B: Backend>(precision: InferencePrecision) -> Option<Self>
    where
        QuantizedTensor<B>: QTensorPrimitive,
    {
        let value = match precision {
            InferencePrecision::Int8 => QuantValue::Q8S,
            InferencePrecision::Int4 => QuantValue::Q4S,
            InferencePrecision::Fp16 => return None,
        };
        let scheme = <QuantizedTensor<B> as QTensorPrimitive>::default_scheme()
            .with_value(value)
            .with_level(QuantLevel::Block(BlockSize::new([32])))
            .with_param(QuantParam::F32);
        Some(Self { scheme })
    }
}

impl<B: Backend> ModuleMapper<B> for LinearWeightQuantizer {
    fn map_float<const D: usize>(&mut self, param: Param<Tensor<B, D>>) -> Param<Tensor<B, D>> {
        if D != 2 {
            return param;
        }
        let dims = param.shape().dims;
        if dims[0] >= 50_000 {
            return param;
        }
        let last_dim = dims[D - 1];
        if !last_dim.is_multiple_of(self.scheme.num_quants()) || !last_dim.is_multiple_of(32) {
            return param;
        }
        let (id, tensor, mapper) = param.consume();
        let range = compute_range(&self.scheme, &tensor, &Calibration::MinMax);
        let qparams = compute_q_params(&self.scheme, range);
        let quantized = tensor.quantize(&self.scheme, qparams);
        Param::from_mapped_value(id, quantized, mapper)
    }
}

/// 将大词表嵌入矩阵 `[vocab_size, hidden_size]` 拆分为独立显存块（每块 `<= 32768` 行并预转置），
/// 规避 WGPU/Vulkan 单 Buffer 绑定上限（> 256MB）导致的矩阵乘精度异常
pub(super) fn build_lm_head_chunks<B: Backend>(embed_weight: &Tensor<B, 2>) -> Vec<Tensor<B, 2>> {
    const CHUNK_ROWS: usize = 32_768;
    let [vocab_size, hidden_size] = embed_weight.dims();
    if vocab_size <= CHUNK_ROWS {
        return vec![embed_weight.clone().transpose()];
    }
    let device = embed_weight.device();
    let Ok(all_data) = embed_weight
        .clone()
        .into_data()
        .convert::<f32>()
        .to_vec::<f32>()
    else {
        return vec![embed_weight.clone().transpose()];
    };
    let mut chunks = Vec::with_capacity(vocab_size.div_ceil(CHUNK_ROWS));
    let mut start = 0;
    while start < vocab_size {
        let end = (start + CHUNK_ROWS).min(vocab_size);
        let rows = end - start;
        let slice_vec = all_data[start * hidden_size..end * hidden_size].to_vec();
        let t = Tensor::<B, 2>::from_data(TensorData::new(slice_vec, [rows, hidden_size]), &device)
            .transpose();
        chunks.push(t);
        start = end;
    }
    chunks
}
