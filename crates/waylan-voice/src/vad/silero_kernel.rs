//! 零堆分配纯 Rust Silero VAD 极速推理内核
//!
//! # 设计原理
//! - **实现初衷**：`burn-ndarray` 在 512 采样点（32ms）超小窗口上每帧会动态分配数十个小张量，
//!   导致单帧耗时约 3.55ms（慢于 ONNX Runtime 的 0.80ms）。
//! - **核心优势**：从 `burn` 模块提取已加载权重至紧凑连续数组，并配合预分配的固定工作区
//!   `SileroScratch` 执行零 `malloc` 前向推理，让编译器自动生成 AVX2/FMA 向量指令。
//! - **代价与局限**：权重提取仅在模型加载时执行一次（约 1ms），推理期仅支持固定 512 点窗口。

use burn::tensor::TensorData;
use burn::tensor::backend::Backend;

use super::silero_net::{SeparableConvBlock, SileroLstmCellLayer, SileroVadNet};
use super::silero_simd::{conv1x1_len8, lstm_dual_dot_64, stft_project_258x8};

/// 扁平化权重后的 Conv1d 参数
struct FlatConv1d {
    weight: Vec<f32>,
    bias: Vec<f32>,
    in_ch: usize,
    out_ch: usize,
    kernel: usize,
    stride: usize,
    padding: usize,
    groups: usize,
}

impl FlatConv1d {
    fn from_burn<B: Backend>(conv: &burn::nn::conv::Conv1d<B>, padding: usize) -> Self {
        let w_data: TensorData = conv.weight.val().into_data();
        let w_dims = w_data.shape.clone();
        let out_ch = w_dims[0];
        let in_per_group = w_dims[1];
        let kernel = w_dims[2];
        let weight = w_data.to_vec::<f32>().unwrap_or_default();

        let bias = conv
            .bias
            .as_ref()
            .and_then(|b| b.val().into_data().to_vec::<f32>().ok())
            .unwrap_or_else(|| vec![0.0; out_ch]);

        // Burn Conv1d 无公开 groups getter，通过 out_ch 与 in_per_group 推导
        let groups = if in_per_group == 1 && out_ch > 1 && kernel == 5 {
            out_ch
        } else {
            1
        };
        let in_ch = in_per_group * groups;

        Self {
            weight,
            bias,
            in_ch,
            out_ch,
            kernel,
            stride: conv.stride,
            padding,
            groups,
        }
    }

    #[inline]
    fn forward(&self, input: &[f32], in_len: usize, out: &mut [f32]) -> usize {
        if self.kernel == 1
            && self.stride == 1
            && self.padding == 0
            && self.groups == 1
            && in_len == 8
        {
            conv1x1_len8(
                input,
                &self.weight,
                &self.bias,
                self.in_ch,
                self.out_ch,
                out,
            );
            return 8;
        }
        let out_len = (in_len + 2 * self.padding - self.kernel) / self.stride + 1;
        let in_per_group = self.in_ch / self.groups;
        let out_per_group = self.out_ch / self.groups;

        for oc in 0..self.out_ch {
            let g = oc / out_per_group;
            let in_c_start = g * in_per_group;
            let w_oc_base = oc * in_per_group * self.kernel;
            let bias_val = self.bias[oc];
            let out_row = &mut out[oc * out_len..(oc + 1) * out_len];

            for (ot, out_slot) in out_row.iter_mut().enumerate() {
                let mut acc = bias_val;
                let in_t_base = ot * self.stride;
                for ic_local in 0..in_per_group {
                    let in_row_base = (in_c_start + ic_local) * in_len;
                    let w_base = w_oc_base + ic_local * self.kernel;
                    for k in 0..self.kernel {
                        let it = in_t_base + k;
                        if it >= self.padding && it < in_len + self.padding {
                            acc +=
                                input[in_row_base + (it - self.padding)] * self.weight[w_base + k];
                        }
                    }
                }
                *out_slot = acc;
            }
        }
        out_len
    }
}

struct FlatSeparableBlock {
    dw: FlatConv1d,
    pw: FlatConv1d,
    proj: Option<FlatConv1d>,
}

impl FlatSeparableBlock {
    fn from_burn<B: Backend>(block: &SeparableConvBlock<B>) -> Self {
        Self {
            dw: FlatConv1d::from_burn(&block.dw, 2),
            pw: FlatConv1d::from_burn(&block.pw, 0),
            proj: block.proj.as_ref().map(|p| FlatConv1d::from_burn(p, 0)),
        }
    }

    #[inline]
    fn forward(
        &self,
        input: &[f32],
        in_len: usize,
        tmp_dw: &mut [f32],
        tmp_res: &mut [f32],
        out: &mut [f32],
    ) {
        let len = self.dw.forward(input, in_len, tmp_dw);
        let dw_total = self.dw.out_ch * len;
        for v in &mut tmp_dw[..dw_total] {
            if *v < 0.0 {
                *v = 0.0;
            }
        }
        let _ = self.pw.forward(tmp_dw, len, out);

        let total = self.pw.out_ch * len;
        if let Some(proj) = &self.proj {
            let _ = proj.forward(input, in_len, tmp_res);
            for (o, r) in out[..total].iter_mut().zip(&tmp_res[..total]) {
                let sum = *o + *r;
                *o = if sum > 0.0 { sum } else { 0.0 };
            }
        } else {
            for (o, r) in out[..total].iter_mut().zip(&input[..total]) {
                let sum = *o + *r;
                *o = if sum > 0.0 { sum } else { 0.0 };
            }
        }
    }
}

struct FlatLstmLayer {
    /// 权重矩阵 `[256, 64]`（按输出门控行主序存储，利于点积连续向量化）
    w_x_t: Vec<f32>,
    w_h_t: Vec<f32>,
    bias: Vec<f32>,
}

impl FlatLstmLayer {
    fn from_burn<B: Backend>(layer: &SileroLstmCellLayer<B>) -> Self {
        let wx = layer
            .w_x
            .val()
            .into_data()
            .to_vec::<f32>()
            .unwrap_or_default();
        let wh = layer
            .w_h
            .val()
            .into_data()
            .to_vec::<f32>()
            .unwrap_or_default();
        let bias = layer
            .bias
            .val()
            .into_data()
            .to_vec::<f32>()
            .unwrap_or_default();

        // 原矩阵 [64, 256] 转置为 [256, 64] 以实现连续访存点积
        let mut w_x_t = vec![0.0; 256 * 64];
        let mut w_h_t = vec![0.0; 256 * 64];
        for r in 0..64 {
            for c in 0..256 {
                w_x_t[c * 64 + r] = wx[r * 256 + c];
                w_h_t[c * 64 + r] = wh[r * 256 + c];
            }
        }

        Self { w_x_t, w_h_t, bias }
    }

    #[inline]
    fn step(&self, x: &[f32; 64], h: &mut [f32; 64], c: &mut [f32; 64]) {
        let mut gates = [0.0f32; 256];
        for g in 0..256 {
            let row = g * 64;
            gates[g] = lstm_dual_dot_64(
                x,
                h,
                &self.w_x_t[row..row + 64],
                &self.w_h_t[row..row + 64],
                self.bias[g],
            );
        }

        #[inline(always)]
        fn sig(v: f32) -> f32 {
            1.0 / (1.0 + (-v).exp())
        }

        for k in 0..64 {
            let i_g = sig(gates[k]);
            let o_g = sig(gates[64 + k]);
            let f_g = sig(gates[128 + k]);
            let c_cand = gates[192 + k].tanh();
            let new_c = f_g * c[k] + i_g * c_cand;
            c[k] = new_c;
            h[k] = o_g * new_c.tanh();
        }
    }
}

/// 零堆分配 Silero VAD 极速推理内核
pub struct SileroFastKernel {
    stft_basis: Vec<f32>,
    norm_filter: [f32; 7],
    enc0: FlatSeparableBlock,
    down0: FlatConv1d,
    enc1: FlatSeparableBlock,
    down1: FlatConv1d,
    enc2: FlatSeparableBlock,
    down2: FlatConv1d,
    enc3: FlatSeparableBlock,
    down3: FlatConv1d,
    lstm0: FlatLstmLayer,
    lstm1: FlatLstmLayer,
    head: FlatConv1d,
}

/// 预分配的可复用推理工作区（全程无堆分配）
pub struct SileroScratch {
    x_padded: [f32; 704],
    stft_out: [f32; 258 * 8],
    feats: [f32; 258 * 8],
    buf_a: [f32; 258 * 8],
    buf_b: [f32; 258 * 8],
    buf_res: [f32; 64 * 8],
    h: [[f32; 64]; 2],
    c: [[f32; 64]; 2],
}

impl Default for SileroScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl SileroScratch {
    /// 创建并清零推理工作区
    pub fn new() -> Self {
        Self {
            x_padded: [0.0; 704],
            stft_out: [0.0; 258 * 8],
            feats: [0.0; 258 * 8],
            buf_a: [0.0; 258 * 8],
            buf_b: [0.0; 258 * 8],
            buf_res: [0.0; 64 * 8],
            h: [[0.0; 64]; 2],
            c: [[0.0; 64]; 2],
        }
    }

    /// 重置 LSTM 隐状态
    pub fn reset_states(&mut self) {
        self.h = [[0.0; 64]; 2];
        self.c = [[0.0; 64]; 2];
    }
}

impl SileroFastKernel {
    /// 从已加载权重的 `SileroVadNet` 构造极速推理内核
    pub fn from_burn_net<B: Backend>(net: &SileroVadNet<B>) -> Self {
        let stft_basis = net
            .stft
            .basis
            .val()
            .into_data()
            .to_vec::<f32>()
            .unwrap_or_default();
        let nf_vec = net
            .norm
            .filter
            .val()
            .into_data()
            .to_vec::<f32>()
            .unwrap_or_default();
        let mut norm_filter = [0.0f32; 7];
        for (dst, src) in norm_filter.iter_mut().zip(nf_vec.iter()) {
            *dst = *src;
        }

        Self {
            stft_basis,
            norm_filter,
            enc0: FlatSeparableBlock::from_burn(&net.enc0),
            down0: FlatConv1d::from_burn(&net.down0, 0),
            enc1: FlatSeparableBlock::from_burn(&net.enc1),
            down1: FlatConv1d::from_burn(&net.down1, 0),
            enc2: FlatSeparableBlock::from_burn(&net.enc2),
            down2: FlatConv1d::from_burn(&net.down2, 0),
            enc3: FlatSeparableBlock::from_burn(&net.enc3),
            down3: FlatConv1d::from_burn(&net.down3, 0),
            lstm0: FlatLstmLayer::from_burn(&net.lstm0),
            lstm1: FlatLstmLayer::from_burn(&net.lstm1),
            head: FlatConv1d::from_burn(&net.head, 0),
        }
    }

    /// 执行单窗口（512 采样点 @ 16kHz）前向推理，返回语音置信度概率 `[0.0, 1.0]`
    pub fn forward_512(&self, x: &[f32], scratch: &mut SileroScratch) -> f32 {
        // 1. 两侧 reflect pad 96
        for i in 0..96 {
            scratch.x_padded[i] = x[96 - i];
        }
        scratch.x_padded[96..608].copy_from_slice(&x[..512]);
        for i in 0..96 {
            scratch.x_padded[608 + i] = x[510 - i];
        }

        // 2. STFT 卷积投影 [258, 8] (AVX2 + FMA 向量化)
        stft_project_258x8(&scratch.x_padded, &self.stft_basis, &mut scratch.stft_out);

        // 3. 幅度谱 + 自适应对数频谱归一化
        let mut mean_freq = [0.0f32; 8];
        for ch in 0..129 {
            let re_base = ch * 8;
            let im_base = (129 + ch) * 8;
            let norm_base = (129 + ch) * 8;
            for t in 0..8 {
                let re = scratch.stft_out[re_base + t];
                let im = scratch.stft_out[im_base + t];
                let mag = (re * re + im * im).sqrt();
                let log_mag = (1.0 + 1_048_576.0 * mag).ln();
                scratch.feats[re_base + t] = mag;
                scratch.feats[norm_base + t] = log_mag;
                mean_freq[t] += log_mag;
            }
        }
        for m in &mut mean_freq {
            *m /= 129.0;
        }

        // reflect pad 3 + 7-tap filter -> mean
        let mut mf_pad = [0.0f32; 14];
        mf_pad[0] = mean_freq[3];
        mf_pad[1] = mean_freq[2];
        mf_pad[2] = mean_freq[1];
        mf_pad[3..11].copy_from_slice(&mean_freq);
        mf_pad[11] = mean_freq[6];
        mf_pad[12] = mean_freq[5];
        mf_pad[13] = mean_freq[4];

        let mut offset_sum = 0.0f32;
        for t in 0..8 {
            let mut acc = 0.0f32;
            for k in 0..7 {
                acc += mf_pad[t + k] * self.norm_filter[k];
            }
            offset_sum += acc;
        }
        let norm_offset = offset_sum / 8.0;
        for v in &mut scratch.feats[129 * 8..258 * 8] {
            *v -= norm_offset;
        }

        // 4. 4 级编码器
        self.enc0.forward(
            &scratch.feats,
            8,
            &mut scratch.buf_a,
            &mut scratch.buf_res,
            &mut scratch.buf_b,
        );
        let l1 = self.down0.forward(&scratch.buf_b, 8, &mut scratch.buf_a);
        for v in &mut scratch.buf_a[..16 * l1] {
            if *v < 0.0 {
                *v = 0.0;
            }
        }

        self.enc1.forward(
            &scratch.buf_a,
            l1,
            &mut scratch.stft_out,
            &mut scratch.buf_res,
            &mut scratch.buf_b,
        );
        let l2 = self.down1.forward(&scratch.buf_b, l1, &mut scratch.buf_a);
        for v in &mut scratch.buf_a[..32 * l2] {
            if *v < 0.0 {
                *v = 0.0;
            }
        }

        self.enc2.forward(
            &scratch.buf_a,
            l2,
            &mut scratch.stft_out,
            &mut scratch.buf_res,
            &mut scratch.buf_b,
        );
        let l3 = self.down2.forward(&scratch.buf_b, l2, &mut scratch.buf_a);
        for v in &mut scratch.buf_a[..32 * l3] {
            if *v < 0.0 {
                *v = 0.0;
            }
        }

        self.enc3.forward(
            &scratch.buf_a,
            l3,
            &mut scratch.stft_out,
            &mut scratch.buf_res,
            &mut scratch.buf_b,
        );
        let _l4 = self.down3.forward(&scratch.buf_b, l3, &mut scratch.buf_a);

        // 5. 2 层 LSTM (T=1, C=64)
        let mut rnn_in = [0.0f32; 64];
        for (dst, &src) in rnn_in.iter_mut().zip(&scratch.buf_a[..64]) {
            *dst = if src > 0.0 { src } else { 0.0 };
        }
        self.lstm0
            .step(&rnn_in, &mut scratch.h[0], &mut scratch.c[0]);
        let h0_out = scratch.h[0];
        self.lstm1
            .step(&h0_out, &mut scratch.h[1], &mut scratch.c[1]);

        // 6. ReLU -> Conv1d(64->1) -> Sigmoid
        let mut dec_in = [0.0f32; 64];
        for (dst, &src) in dec_in.iter_mut().zip(&scratch.h[1]) {
            *dst = if src > 0.0 { src } else { 0.0 };
        }
        let mut logit = [0.0f32; 1];
        let _ = self.head.forward(&dec_in, 1, &mut logit);
        1.0 / (1.0 + (-logit[0]).exp())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::burn_rt::{CpuBackend, CpuDevice, SafetensorsStore};
    use burn_store::{IdentityAdapter, ModuleSnapshot};
    use std::path::PathBuf;

    #[test]
    fn test_silero_fast_kernel_matches_onnxruntime_reference() {
        let model_path = [
            PathBuf::from("models/vad/silero_vad.safetensors"),
            PathBuf::from("../../models/vad/silero_vad.safetensors"),
        ]
        .into_iter()
        .find(|p| p.exists());
        let Some(path) = model_path else {
            return;
        };

        let device = CpuDevice::default();
        let mut net = SileroVadNet::<CpuBackend>::new(&device);
        let mut store = SafetensorsStore::from_file(&path).with_from_adapter(IdentityAdapter);
        net.load_from(&mut store).expect("load safetensors");

        let kernel = SileroFastKernel::from_burn_net(&net);
        let mut scratch = SileroScratch::new();

        let zero = [0.0f32; 512];
        let sine: Vec<f32> = (0..512)
            .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin())
            .collect();

        let p0 = kernel.forward_512(&zero, &mut scratch);
        let p1 = kernel.forward_512(&sine, &mut scratch);
        let p2 = kernel.forward_512(&sine, &mut scratch);

        assert!((p0 - 0.041_475_8f32).abs() < 5e-4, "p0={p0}");
        assert!((p1 - 0.009_467_2f32).abs() < 5e-4, "p1={p1}");
        assert!((p2 - 0.007_842_3f32).abs() < 5e-4, "p2={p2}");
    }
}
