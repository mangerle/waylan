//! CPU 极速推理专用向量归一化、激活函数与卷积算子模块
//!
//! # 设计原理
//! - **实现初衷**：将逐元素向量算子与 2D 卷积（含 `im2col + Q8Matrix` 并行卷积）从 [`super::q8_kernel`] 剥离，
//!   保持各文件职责单一、体积精简。

use rayon::prelude::*;

use super::q8_kernel::Q8Matrix;

/// 原地 RMSNorm：`x = x / sqrt(mean(x^2) + eps) * weight`
pub(super) fn rmsnorm_inplace(x: &mut [f32], weight: &[f32], eps: f32) {
    let d = x.len();
    let sum_sq: f32 = x.iter().map(|&v| v * v).sum();
    let inv_rms = (sum_sq / d.max(1) as f32 + eps).sqrt().recip();
    for (v, &w) in x.iter_mut().zip(weight.iter()) {
        *v *= inv_rms * w;
    }
}

/// 原地 LayerNorm：`x = (x - mean) / sqrt(var + eps) * weight + bias`
pub(super) fn layernorm_inplace(x: &mut [f32], weight: &[f32], bias: &[f32], eps: f32) {
    let n = x.len().max(1) as f32;
    let mean = x.iter().sum::<f32>() / n;
    let var = x.iter().map(|&v| (v - mean) * (v - mean)).sum::<f32>() / n;
    let inv_std = (var + eps).sqrt().recip();
    for ((v, &w), &b) in x.iter_mut().zip(weight.iter()).zip(bias.iter()) {
        *v = (*v - mean) * inv_std * w + b;
    }
}

/// 原地 `rotate_half` 1D RoPE 旋转编码（`head` 长度 `head_dim`）
pub(super) fn rope_apply_head(head: &mut [f32], cos_row: &[f32], sin_row: &[f32]) {
    let half = head.len() / 2;
    for i in 0..half {
        let x1 = head[i];
        let x2 = head[half + i];
        let c = cos_row[i];
        let s = sin_row[i];
        head[i] = x1 * c - x2 * s;
        head[half + i] = x2 * c + x1 * s;
    }
}

/// 原地 SwiGLU 门控：`gate = silu(gate) * up`
pub(super) fn silu_mul_inplace(gate: &mut [f32], up: &[f32]) {
    for (g, &u) in gate.iter_mut().zip(up.iter()) {
        let sig = 1.0 / (1.0 + (-*g).exp());
        *g = (*g * sig) * u;
    }
}

/// 原地 GELU 激活（精确 `erf` 近似，与 PyTorch/Burn 默认 GELU 一致）
pub(super) fn gelu_inplace(x: &mut [f32]) {
    const INV_SQRT_2: f32 = std::f32::consts::FRAC_1_SQRT_2;
    for v in x.iter_mut() {
        let val = *v;
        *v = 0.5 * val * (1.0 + erff_approx(val * INV_SQRT_2));
    }
}

#[inline]
fn erff_approx(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let y = 1.0
        - (((((1.0614054 * t - 1.453152) * t) + 1.4214137) * t - 0.28449674) * t + 0.2548296)
            * t
            * (-ax * ax).exp();
    sign * y
}

/// 原地数值稳定 Softmax
pub(super) fn softmax_inplace(x: &mut [f32]) {
    let max_v = x.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.0_f32;
    for v in x.iter_mut() {
        let e = (*v - max_v).exp();
        *v = e;
        sum += e;
    }
    let inv = if sum > 0.0 { 1.0 / sum } else { 0.0 };
    for v in x.iter_mut() {
        *v *= inv;
    }
}

/// 2D 卷积参数（`kernel=3x3, stride=2, padding=1`）
pub(super) struct Conv2dParams<'a> {
    pub in_c: usize,
    pub out_c: usize,
    pub h_in: usize,
    pub w_in: usize,
    pub weight: &'a [f32],
    pub bias: &'a [f32],
}

/// 多核并行 NCHW 3x3 卷积（`stride=2, padding=1`）+ GELU
pub(super) fn conv2d_3x3_s2_p1_gelu(
    input: &[f32],
    params: Conv2dParams<'_>,
) -> (Vec<f32>, usize, usize) {
    let Conv2dParams {
        in_c,
        out_c,
        h_in,
        w_in,
        weight,
        bias,
    } = params;
    let h_out = h_in.div_ceil(2);
    let w_out = w_in.div_ceil(2);
    let out_plane = h_out * w_out;
    let in_plane = h_in * w_in;
    let mut output = vec![0.0_f32; out_c * out_plane];

    output
        .par_chunks_mut(out_plane)
        .enumerate()
        .for_each(|(oc, out_ch)| {
            let b_val = bias[oc];
            out_ch.fill(b_val);
            let w_oc = &weight[oc * in_c * 9..(oc + 1) * in_c * 9];
            for ic in 0..in_c {
                let in_ch = &input[ic * in_plane..(ic + 1) * in_plane];
                let w_k = &w_oc[ic * 9..(ic + 1) * 9];
                for oh in 0..h_out {
                    let ih_base = (oh * 2) as isize - 1;
                    for ow in 0..w_out {
                        let iw_base = (ow * 2) as isize - 1;
                        let mut acc = 0.0_f32;
                        for kh in 0..3_isize {
                            let ih = ih_base + kh;
                            if ih < 0 || ih >= h_in as isize {
                                continue;
                            }
                            let row_off = ih as usize * w_in;
                            for kw in 0..3_isize {
                                let iw = iw_base + kw;
                                if iw >= 0 && iw < w_in as isize {
                                    acc += in_ch[row_off + iw as usize]
                                        * w_k[(kh as usize) * 3 + (kw as usize)];
                                }
                            }
                        }
                        out_ch[oh * w_out + ow] += acc;
                    }
                }
            }
            gelu_inplace(out_ch);
        });

    (output, h_out, w_out)
}

/// 基于 `im2col + Q8Matrix` 并行加速 3x3 卷积（`stride=2, padding=1`）+ GELU
pub(super) fn conv2d_q8_s2_p1_gelu(
    input: &[f32],
    in_c: usize,
    h_in: usize,
    w_in: usize,
    weight_q8: &Q8Matrix,
) -> (Vec<f32>, usize, usize) {
    let h_out = h_in.div_ceil(2);
    let w_out = w_in.div_ceil(2);
    let n_pos = h_out * w_out;
    let in_plane = h_in * w_in;
    let k_dim = weight_q8.in_dim;
    let out_c = weight_q8.out_dim;

    let mut cols = vec![0.0_f32; n_pos * k_dim];
    cols.par_chunks_mut(k_dim)
        .enumerate()
        .for_each(|(pos, col_row)| {
            let oh = pos / w_out;
            let ow = pos % w_out;
            let ih_base = (oh * 2) as isize - 1;
            let iw_base = (ow * 2) as isize - 1;
            for ic in 0..in_c {
                let in_ch = &input[ic * in_plane..(ic + 1) * in_plane];
                let dst = &mut col_row[ic * 9..(ic + 1) * 9];
                for kh in 0..3_isize {
                    let ih = ih_base + kh;
                    if ih < 0 || ih >= h_in as isize {
                        continue;
                    }
                    let row_off = ih as usize * w_in;
                    for kw in 0..3_isize {
                        let iw = iw_base + kw;
                        if iw >= 0 && iw < w_in as isize {
                            dst[(kh as usize) * 3 + (kw as usize)] = in_ch[row_off + iw as usize];
                        }
                    }
                }
            }
        });

    let mut out_nhwc = vec![0.0_f32; n_pos * out_c];
    weight_q8.matmul_rows(&cols, n_pos, &mut out_nhwc);

    let mut out_nchw = vec![0.0_f32; out_c * n_pos];
    out_nchw
        .par_chunks_mut(n_pos)
        .enumerate()
        .for_each(|(oc, dst_ch)| {
            for pos in 0..n_pos {
                dst_ch[pos] = out_nhwc[pos * out_c + oc];
            }
            gelu_inplace(dst_ch);
        });

    (out_nchw, h_out, w_out)
}
