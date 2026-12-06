//! 基于 `burn` 的纯 Rust Silero VAD 神经网络实现
//!
//! # 设计原理
//! - **实现初衷**：彻底脱离 `sherpa-onnx` 与 `libonnxruntime`，以纯 Rust `burn-ndarray` 在 CPU 上运行 Silero VAD。
//! - **核心优势**：单帧推理（512 采样点 = 32ms）纯内存张量运算，无外部 C++ FFI 开销与 GPU 拷贝延迟。
//! - **代价与局限**：对应 Silero VAD 16kHz 架构（`stft -> adaptive_norm -> 4x DW/PW Conv -> 2x LSTM -> Conv Head`）。

use burn::module::{Module, Param};
use burn::nn::conv::{Conv1d, Conv1dConfig};
use burn::tensor::activation::{relu, sigmoid, tanh};
use burn::tensor::backend::Backend;
use burn::tensor::{Tensor, s};

/// 1D 反射填充（用于 STFT 边界与自适应归一化，对齐 ONNX `Pad(mode='reflect')`）
fn reflect_pad_1d<B: Backend>(x: Tensor<B, 3>, pad: usize) -> Tensor<B, 3> {
    if pad == 0 {
        return x;
    }
    let [batch, channels, len] = x.dims();
    let mut parts: Vec<Tensor<B, 3>> = Vec::with_capacity(3);

    if len > 1 && pad < len {
        // 左侧镜像: x[:, :, pad..0] 逆序（不含下标 0）
        let left_indices: Vec<i64> = (1..=pad as i64).rev().collect();
        let left_idx =
            Tensor::<B, 1, burn::tensor::Int>::from_ints(left_indices.as_slice(), &x.device());
        parts.push(x.clone().select(2, left_idx));
    }
    parts.push(x.clone());
    if len > 1 && pad < len {
        // 右侧镜像: x[:, :, len-2 .. len-1-pad]
        let right_indices: Vec<i64> = ((len as i64 - 1 - pad as i64)..(len as i64 - 1))
            .rev()
            .collect();
        let right_idx =
            Tensor::<B, 1, burn::tensor::Int>::from_ints(right_indices.as_slice(), &x.device());
        parts.push(x.select(2, right_idx));
    }

    if parts.len() == 1 {
        let _ = (batch, channels);
        parts.remove(0)
    } else {
        Tensor::cat(parts, 2)
    }
}

/// 深度可分离卷积残差块（支持可选的 1x1 投影分支）
#[derive(Module, Debug)]
pub struct SeparableConvBlock<B: Backend> {
    pub(super) dw: Conv1d<B>,
    pub(super) pw: Conv1d<B>,
    pub(super) proj: Option<Conv1d<B>>,
}

impl<B: Backend> SeparableConvBlock<B> {
    /// 创建深度可分离卷积残差块
    pub fn new(
        in_channels: usize,
        out_channels: usize,
        has_proj: bool,
        device: &B::Device,
    ) -> Self {
        let dw = Conv1dConfig::new(in_channels, in_channels, 5)
            .with_groups(in_channels)
            .with_padding(burn::nn::PaddingConfig1d::Explicit(2))
            .with_bias(true)
            .init(device);
        let pw = Conv1dConfig::new(in_channels, out_channels, 1)
            .with_bias(true)
            .init(device);
        let proj = if has_proj {
            Some(
                Conv1dConfig::new(in_channels, out_channels, 1)
                    .with_bias(true)
                    .init(device),
            )
        } else {
            None
        };
        Self { dw, pw, proj }
    }

    /// 执行前向传播
    pub fn forward(&self, x: Tensor<B, 3>) -> Tensor<B, 3> {
        let residual = match &self.proj {
            Some(p) => p.forward(x.clone()),
            None => x.clone(),
        };
        let y = relu(self.dw.forward(x));
        let y = self.pw.forward(y);
        relu(y + residual)
    }
}

/// 单向 LSTM 层（严格对齐 ONNX `[i, o, f, c]` 门控顺序，hidden_size = 64）
#[derive(Module, Debug)]
pub struct SileroLstmCellLayer<B: Backend> {
    /// 输入变换矩阵 `[64, 256]`
    pub(super) w_x: Param<Tensor<B, 2>>,
    /// 隐状态循环变换矩阵 `[64, 256]`
    pub(super) w_h: Param<Tensor<B, 2>>,
    /// 合并偏置向量 `[256]`
    pub(super) bias: Param<Tensor<B, 1>>,
}

impl<B: Backend> SileroLstmCellLayer<B> {
    /// 初始化 LSTM 层参数
    pub fn new(device: &B::Device) -> Self {
        Self {
            w_x: Param::from_tensor(Tensor::zeros([64, 256], device)),
            w_h: Param::from_tensor(Tensor::zeros([64, 256], device)),
            bias: Param::from_tensor(Tensor::zeros([256], device)),
        }
    }

    /// 执行单层时间步序列前向计算，输入 `x` 形状为 `[B, T, 64]`
    pub fn forward(
        &self,
        x: Tensor<B, 3>,
        mut h: Tensor<B, 2>,
        mut c: Tensor<B, 2>,
    ) -> (Tensor<B, 3>, Tensor<B, 2>, Tensor<B, 2>) {
        let [batch, seq_len, _] = x.dims();
        let bias = self.bias.val().unsqueeze_dim::<2>(0);
        let mut outputs = Vec::with_capacity(seq_len);

        for t in 0..seq_len {
            let x_t = x.clone().slice(s![.., t..t + 1, ..]).reshape([batch, 64]);
            let gates = x_t.matmul(self.w_x.val()) + h.matmul(self.w_h.val()) + bias.clone();

            // ONNX LSTM 门控顺序为 [i, o, f, c]
            let i_gate = sigmoid(gates.clone().slice(s![.., 0..64]));
            let o_gate = sigmoid(gates.clone().slice(s![.., 64..128]));
            let f_gate = sigmoid(gates.clone().slice(s![.., 128..192]));
            let c_cand = tanh(gates.slice(s![.., 192..256]));

            c = f_gate * c + i_gate * c_cand;
            h = o_gate * tanh(c.clone());
            outputs.push(h.clone().unsqueeze_dim::<3>(1));
        }

        let seq_out = Tensor::cat(outputs, 1);
        (seq_out, h, c)
    }
}

/// STFT 卷积基与自适应归一化前端
#[derive(Module, Debug)]
pub struct StftExtractor<B: Backend> {
    pub(super) basis: Param<Tensor<B, 3>>,
}

#[derive(Module, Debug)]
pub struct AdaptiveNorm<B: Backend> {
    pub(super) filter: Param<Tensor<B, 3>>,
}

/// 纯 Rust `burn` Silero VAD 模型（16kHz / 512 采样窗口）
#[derive(Module, Debug)]
pub struct SileroVadNet<B: Backend> {
    pub(super) stft: StftExtractor<B>,
    pub(super) norm: AdaptiveNorm<B>,
    pub(super) enc0: SeparableConvBlock<B>,
    pub(super) down0: Conv1d<B>,
    pub(super) enc1: SeparableConvBlock<B>,
    pub(super) down1: Conv1d<B>,
    pub(super) enc2: SeparableConvBlock<B>,
    pub(super) down2: Conv1d<B>,
    pub(super) enc3: SeparableConvBlock<B>,
    pub(super) down3: Conv1d<B>,
    pub(super) lstm0: SileroLstmCellLayer<B>,
    pub(super) lstm1: SileroLstmCellLayer<B>,
    pub(super) head: Conv1d<B>,
}

impl<B: Backend> SileroVadNet<B> {
    /// 构造默认参数骨架（用于从 `.safetensors` / `.bpk` 填充真实权重）
    pub fn new(device: &B::Device) -> Self {
        let down = |ch: usize, stride: usize| {
            Conv1dConfig::new(ch, ch, 1)
                .with_stride(stride)
                .with_bias(true)
                .init(device)
        };

        Self {
            stft: StftExtractor {
                basis: Param::from_tensor(Tensor::zeros([258, 1, 256], device)),
            },
            norm: AdaptiveNorm {
                filter: Param::from_tensor(Tensor::zeros([1, 1, 7], device)),
            },
            enc0: SeparableConvBlock::new(258, 16, true, device),
            down0: down(16, 2),
            enc1: SeparableConvBlock::new(16, 32, true, device),
            down1: down(32, 2),
            enc2: SeparableConvBlock::new(32, 32, false, device),
            down2: down(32, 2),
            enc3: SeparableConvBlock::new(32, 64, true, device),
            down3: down(64, 1),
            lstm0: SileroLstmCellLayer::new(device),
            lstm1: SileroLstmCellLayer::new(device),
            head: Conv1dConfig::new(64, 1, 1).with_bias(true).init(device),
        }
    }

    /// 执行单窗口（512 采样点 @ 16kHz）前向推理，返回 `(语音概率, 新状态 h, 新状态 c)`
    ///
    /// - `x`: `[1, 512]`
    /// - `h` / `c`: `[2, 1, 64]`
    pub fn forward(
        &self,
        x: Tensor<B, 2>,
        h: Tensor<B, 3>,
        c: Tensor<B, 3>,
    ) -> (f32, Tensor<B, 3>, Tensor<B, 3>) {
        // 1. STFT 卷积基特征提取
        let x_3d = x.unsqueeze_dim::<3>(1); // [1, 1, 512]
        let padded = reflect_pad_1d(x_3d, 96); // [1, 1, 704]
        let stft_out = burn::tensor::module::conv1d(
            padded,
            self.stft.basis.val(),
            None,
            burn::tensor::ops::ConvOptions::new([64], [0], [1], 1),
        ); // [1, 258, 8]

        let real = stft_out.clone().slice(s![.., 0..129, ..]);
        let imag = stft_out.slice(s![.., 129..258, ..]);
        let mag = (real.clone() * real + imag.clone() * imag).sqrt(); // [1, 129, 8]

        // 2. 自适应对数频谱归一化
        let log_mag = (mag.clone() * 1_048_576.0 + 1.0).log(); // [1, 129, 8]
        let mean_freq = log_mag.clone().mean_dim(1); // [1, 1, 8]
        let mean_padded = reflect_pad_1d(mean_freq, 3); // [1, 1, 14]
        let smoothed = burn::tensor::module::conv1d(
            mean_padded,
            self.norm.filter.val(),
            None,
            burn::tensor::ops::ConvOptions::new([1], [0], [1], 1),
        ); // [1, 1, 8]
        let norm_offset = smoothed.mean_dim(2); // [1, 1, 1]
        let norm_feat = log_mag - norm_offset;
        let feats = Tensor::cat(vec![mag, norm_feat], 1); // [1, 258, 8]

        // 3. 4 级编码器
        let e0 = relu(self.down0.forward(self.enc0.forward(feats)));
        let e1 = relu(self.down1.forward(self.enc1.forward(e0)));
        let e2 = relu(self.down2.forward(self.enc2.forward(e1)));
        let e3 = relu(self.down3.forward(self.enc3.forward(e2))); // [1, 64, 1]

        // 4. 2 层 LSTM 解码器
        let rnn_in = e3.swap_dims(1, 2); // [1, 1, 64]
        let h0 = h.clone().slice(s![0..1, .., ..]).reshape([1, 64]);
        let c0 = c.clone().slice(s![0..1, .., ..]).reshape([1, 64]);
        let (out0, new_h0, new_c0) = self.lstm0.forward(rnn_in, h0, c0);

        let h1 = h.slice(s![1..2, .., ..]).reshape([1, 64]);
        let c1 = c.slice(s![1..2, .., ..]).reshape([1, 64]);
        let (out1, new_h1, new_c1) = self.lstm1.forward(out0, h1, c1);

        let new_h = Tensor::cat(
            vec![new_h0.unsqueeze_dim::<3>(0), new_h1.unsqueeze_dim::<3>(0)],
            0,
        );
        let new_c = Tensor::cat(
            vec![new_c0.unsqueeze_dim::<3>(0), new_c1.unsqueeze_dim::<3>(0)],
            0,
        );

        // 5. 卷积分类头
        let dec_in = relu(out1.swap_dims(1, 2)); // [1, 64, T]
        let prob_map = sigmoid(self.head.forward(dec_in)); // [1, 1, T]
        let prob = prob_map
            .mean_dim(2)
            .into_data()
            .as_slice::<f32>()
            .ok()
            .and_then(|s| s.first().copied())
            .unwrap_or(0.0);

        (prob, new_h, new_c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::burn_rt::{CpuBackend, CpuDevice, SafetensorsStore};
    use burn_store::{IdentityAdapter, ModuleSnapshot};
    use std::path::PathBuf;

    fn resolve_test_safetensors() -> Option<PathBuf> {
        let p = PathBuf::from("models/vad/silero_vad.safetensors");
        if p.exists() {
            return Some(p);
        }
        let up = PathBuf::from("../../models/vad/silero_vad.safetensors");
        up.exists().then_some(up)
    }

    #[test]
    fn test_silero_burn_matches_onnxruntime_reference() {
        let Some(model_path) = resolve_test_safetensors() else {
            return;
        };

        let device = CpuDevice::default();
        let mut net = SileroVadNet::<CpuBackend>::new(&device);
        let mut store = SafetensorsStore::from_file(&model_path).with_from_adapter(IdentityAdapter);
        let res = net
            .load_from(&mut store)
            .expect("应成功加载 silero_vad.safetensors");
        assert!(res.errors.is_empty() && res.missing.is_empty());

        let h = Tensor::<CpuBackend, 3>::zeros([2, 1, 64], &device);
        let c = Tensor::<CpuBackend, 3>::zeros([2, 1, 64], &device);
        let x_zero = Tensor::<CpuBackend, 2>::zeros([1, 512], &device);

        let sine_vec: Vec<f32> = (0..512)
            .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin())
            .collect();
        let x_sine =
            Tensor::<CpuBackend, 1>::from_floats(sine_vec.as_slice(), &device).reshape([1, 512]);

        let (p0, h0, c0) = net.forward(x_zero, h, c);
        let (p1, h1, c1) = net.forward(x_sine.clone(), h0, c0);
        let (p2, _, _) = net.forward(x_sine, h1, c1);

        // 对照 ONNX Runtime 参考输出: zero=0.04147580, sine1=0.00946721, sine2=0.00784230
        assert!((p0 - 0.041_475_8f32).abs() < 5e-4, "p0={p0}");
        assert!((p1 - 0.009_467_2f32).abs() < 5e-4, "p1={p1}");
        assert!((p2 - 0.007_842_3f32).abs() < 5e-4, "p2={p2}");
    }
}
