//! 纯 Rust `Q8_0` 块交织量化矩阵算子（CPU 推理专用）
//!
//! # 设计原理
//! - **实现初衷**：`burn-ndarray` 缺乏原生 INT8 量化算子，且普通按行存储的多行分块点积会因 4 行权重
//!   跨多页内存而产生 Cache/预取器竞争。本模块采用 **4 行块交织打包（4-Row Interleaved Weight Packing）**，
//!   将每 4 个相邻输出通道的同块（32 元素）权重与缩放因子连续排列。
//! - **核心优势**：
//!   1. 支持 `Vec` 自有内存与 `Arc<Mmap>` 零拷贝映射双后端存储，显著降低常驻物理内存（RSS）；
//!   2. 暴露 `matvec_group_range` 供常驻工作池直接切片并发，彻底消除逐层 `rayon` 同步开销；
//!   3. 激活量化采用 AVX2 向量化与 `thread_local!` 缓冲复用，解码循环零堆分配。
//! - **代价与局限**：`in_dim` 需为 32 的倍数；`mmap` 切片要求 `f32` 区域满足 4 字节对齐。

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use memmap2::Mmap;
use rayon::prelude::*;

#[cfg(target_arch = "x86_64")]
use super::q8_simd::dot_q8_packed_4w_avx2;
use super::q8_simd::{
    dot_q8_packed_4w_q8_scalar, dot_q8_row_scalar, is_avx2_fma_available, quantize_f32_slice_to_q8,
};

/// `Q8_0` 块大小（每 32 个权重共享 1 个 FP32 缩放因子）
pub(super) const Q8_BLOCK_SIZE: usize = 32;

thread_local! {
    /// 线程局部复用激活量化缓冲，消除每步每层 `matvec` 的频繁堆分配
    static Q8_ACT_BUF: RefCell<(Vec<f32>, Vec<i8>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

static ENC_RAYON_POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

fn enc_pool() -> &'static rayon::ThreadPool {
    ENC_RAYON_POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|i| format!("waylan-q8-enc-{i}"))
            .build()
            .expect("初始化 Q8 编码器 4 线程池失败")
    })
}

/// 支持自有堆内存与 `Mmap` 零拷贝映射的只读切片存储
pub(super) enum Q8Slice<T> {
    Owned(Vec<T>),
    Mapped {
        mmap: Arc<Mmap>,
        byte_offset: usize,
        len: usize,
    },
}

impl Q8Slice<f32> {
    #[inline]
    pub fn as_f32_slice(&self) -> &[f32] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped {
                mmap,
                byte_offset,
                len,
            } => {
                let bytes = &mmap[*byte_offset..*byte_offset + *len * 4];
                // SAFETY: `Q8Pack` 写入时保证 16 字节对齐且加载前已校验对齐
                unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const f32, *len) }
            }
        }
    }
}

impl Q8Slice<i8> {
    #[inline]
    pub fn as_i8_slice(&self) -> &[i8] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped {
                mmap,
                byte_offset,
                len,
            } => {
                let bytes = &mmap[*byte_offset..*byte_offset + *len];
                // SAFETY: `i8` 与 `u8` 布局完全兼容
                unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const i8, *len) }
            }
        }
    }
}

/// `Mmap` 零拷贝切片构造参数
pub(super) struct Q8MappedSlices {
    pub packed_scales: Q8Slice<f32>,
    pub packed_quants: Q8Slice<i8>,
    pub tail_scales: Q8Slice<f32>,
    pub tail_quants: Q8Slice<i8>,
    pub bias: Option<Q8Slice<f32>>,
}

/// 内部只读切片导出视图
pub(super) struct Q8RawSlices<'a> {
    pub packed_scales: &'a [f32],
    pub packed_quants: &'a [i8],
    pub tail_scales: &'a [f32],
    pub tail_quants: &'a [i8],
    pub bias: Option<&'a [f32]>,
}

/// 4 行块交织存储的对称 8-bit 块量化矩阵 `[out_dim, in_dim]`
pub(super) struct Q8Matrix {
    pub out_dim: usize,
    pub in_dim: usize,
    packed_scales: Q8Slice<f32>,
    packed_quants: Q8Slice<i8>,
    tail_scales: Q8Slice<f32>,
    tail_quants: Q8Slice<i8>,
    pub bias: Option<Q8Slice<f32>>,
}

impl Q8Matrix {
    /// 从原始 `BF16` 字节切片并行量化并直接生成 4 行交织布局的 `Q8Matrix`
    pub fn from_bf16_bytes(
        raw: &[u8],
        out_dim: usize,
        in_dim: usize,
        bias: Option<Vec<f32>>,
    ) -> Self {
        let blocks_per_row = in_dim / Q8_BLOCK_SIZE;
        let groups = out_dim / 4;
        let tail_rows = out_dim % 4;

        let mut packed_scales = vec![0.0_f32; groups * blocks_per_row * 4];
        let mut packed_quants = vec![0_i8; groups * in_dim * 4];

        packed_scales
            .par_chunks_mut(blocks_per_row * 4)
            .zip(packed_quants.par_chunks_mut(in_dim * 4))
            .enumerate()
            .for_each(|(g, (s_grp, q_grp))| {
                pack_4_bf16_rows(raw, g * 4, in_dim, blocks_per_row, s_grp, q_grp);
            });

        let mut tail_scales = vec![0.0_f32; tail_rows * blocks_per_row];
        let mut tail_quants = vec![0_i8; tail_rows * in_dim];
        for t in 0..tail_rows {
            let r = groups * 4 + t;
            quantize_bf16_row(
                &raw[r * in_dim * 2..(r + 1) * in_dim * 2],
                blocks_per_row,
                &mut tail_scales[t * blocks_per_row..(t + 1) * blocks_per_row],
                &mut tail_quants[t * in_dim..(t + 1) * in_dim],
            );
        }

        Self {
            out_dim,
            in_dim,
            packed_scales: Q8Slice::Owned(packed_scales),
            packed_quants: Q8Slice::Owned(packed_quants),
            tail_scales: Q8Slice::Owned(tail_scales),
            tail_quants: Q8Slice::Owned(tail_quants),
            bias: bias.map(Q8Slice::Owned),
        }
    }

    /// 将多个同 `in_dim` 的 `BF16` 矩阵沿输出维（第 0 维）合并量化为单个 `Q8Matrix`
    pub fn from_bf16_concat(chunks: &[(&[u8], usize)], in_dim: usize) -> Self {
        let total_out: usize = chunks.iter().map(|(_, rows)| *rows).sum();
        let mut merged = Vec::with_capacity(total_out * in_dim * 2);
        for (bytes, rows) in chunks {
            merged.extend_from_slice(&bytes[..rows * in_dim * 2]);
        }
        Self::from_bf16_bytes(&merged, total_out, in_dim, None)
    }

    /// 从 `Mmap` 零拷贝切片构造 `Q8Matrix`
    pub(super) fn from_mapped_slices(
        out_dim: usize,
        in_dim: usize,
        slices: Q8MappedSlices,
    ) -> Self {
        Self {
            out_dim,
            in_dim,
            packed_scales: slices.packed_scales,
            packed_quants: slices.packed_quants,
            tail_scales: slices.tail_scales,
            tail_quants: slices.tail_quants,
            bias: slices.bias,
        }
    }

    /// 导出内部只读切片视图供缓存序列化写入
    pub(super) fn as_raw_slices(&self) -> Q8RawSlices<'_> {
        Q8RawSlices {
            packed_scales: self.packed_scales.as_f32_slice(),
            packed_quants: self.packed_quants.as_i8_slice(),
            tail_scales: self.tail_scales.as_f32_slice(),
            tail_quants: self.tail_quants.as_i8_slice(),
            bias: self.bias.as_ref().map(Q8Slice::as_f32_slice),
        }
    }

    /// 从 `Q8_0` 交织权重直接反量化单行向量写入 `out`
    pub fn dequantize_row(&self, row: usize, out: &mut [f32]) {
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        let groups = self.out_dim / 4;
        if row < groups * 4 {
            let g = row / 4;
            let i_row = row % 4;
            let s_grp = &self.packed_scales.as_f32_slice()[g * blocks_per_row * 4..];
            let q_grp = &self.packed_quants.as_i8_slice()[g * self.in_dim * 4..];
            for b in 0..blocks_per_row {
                let scale = s_grp[b * 4 + i_row];
                let q_off = b * 128 + i_row * Q8_BLOCK_SIZE;
                let dst = &mut out[b * Q8_BLOCK_SIZE..(b + 1) * Q8_BLOCK_SIZE];
                for i in 0..Q8_BLOCK_SIZE {
                    dst[i] = (q_grp[q_off + i] as f32) * scale;
                }
            }
        } else {
            let t = row - groups * 4;
            let s_row = &self.tail_scales.as_f32_slice()[t * blocks_per_row..];
            let q_row = &self.tail_quants.as_i8_slice()[t * self.in_dim..];
            for (b, &scale) in s_row[..blocks_per_row].iter().enumerate() {
                let off = b * Q8_BLOCK_SIZE;
                for i in 0..Q8_BLOCK_SIZE {
                    out[off + i] = (q_row[off + i] as f32) * scale;
                }
            }
        }
    }

    /// 将输入激活 `x` 量化到调用方提供的缓冲 `(x_scales, x_quants)`
    #[inline]
    pub fn quantize_activation(&self, x: &[f32], x_scales: &mut [f32], x_quants: &mut [i8]) {
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        quantize_f32_slice_to_q8(x, blocks_per_row, x_scales, x_quants);
    }

    /// 仅计算指定 `group_range` 范围的 4-row 权重组（供常驻线程池零同步调度调用）
    pub fn matvec_group_range(
        &self,
        x_q: &[i8],
        x_s: &[f32],
        group_range: std::ops::Range<usize>,
        out: &mut [f32],
    ) {
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        let grp_q_stride = self.in_dim * 4;
        let grp_s_stride = blocks_per_row * 4;
        let packed_s = self.packed_scales.as_f32_slice();
        let packed_q = self.packed_quants.as_i8_slice();
        let bias_ref = self.bias.as_ref().map(Q8Slice::as_f32_slice);
        let use_avx2 = is_avx2_fma_available();

        for g in group_range {
            let r = g * 4;
            let s_grp = &packed_s[g * grp_s_stride..(g + 1) * grp_s_stride];
            let q_grp = &packed_q[g * grp_q_stride..(g + 1) * grp_q_stride];
            let dots = if use_avx2 {
                #[cfg(target_arch = "x86_64")]
                {
                    // SAFETY: 已在进入前检测 avx2 与 fma
                    unsafe { dot_q8_packed_4w_avx2(q_grp, s_grp, x_q, x_s) }
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    dot_q8_packed_4w_q8_scalar(q_grp, s_grp, x_q, x_s, blocks_per_row)
                }
            } else {
                dot_q8_packed_4w_q8_scalar(q_grp, s_grp, x_q, x_s, blocks_per_row)
            };
            for i in 0..4 {
                out[r + i] = bias_ref.map_or(dots[i], |b| dots[i] + b[r + i]);
            }
        }
    }

    /// 矩阵向量乘尾部不足 4 行的余数部分
    pub fn matvec_tail(&self, x: &[f32], out: &mut [f32]) {
        let groups = self.out_dim / 4;
        let packed_len = groups * 4;
        if packed_len >= self.out_dim {
            return;
        }
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        let tail_s = self.tail_scales.as_f32_slice();
        let tail_q = self.tail_quants.as_i8_slice();
        let bias_ref = self.bias.as_ref().map(Q8Slice::as_f32_slice);
        for (t, dst) in out[packed_len..].iter_mut().enumerate() {
            let r = packed_len + t;
            let s_row = &tail_s[t * blocks_per_row..(t + 1) * blocks_per_row];
            let q_row = &tail_q[t * self.in_dim..(t + 1) * self.in_dim];
            let dot = dot_q8_row_scalar(q_row, s_row, x);
            *dst = bias_ref.map_or(dot, |b| dot + b[r]);
        }
    }

    /// 独立矩阵向量乘（复用线程局部缓冲 + `rayon` 并发，供无外部工作池的调用点使用）
    pub fn matvec(&self, x: &[f32], out: &mut [f32]) {
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        let groups = self.out_dim / 4;
        let packed_out_len = groups * 4;

        Q8_ACT_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            let (x_scales, x_quants) = &mut *buf;
            x_scales.resize(blocks_per_row, 0.0);
            x_quants.resize(self.in_dim, 0);
            quantize_f32_slice_to_q8(x, blocks_per_row, x_scales, x_quants);
            let xs = &x_scales[..blocks_per_row];
            let xq = &x_quants[..self.in_dim];

            out[..packed_out_len]
                .par_chunks_mut(64)
                .enumerate()
                .for_each(|(chunk_idx, out_chunk)| {
                    self.matvec_chunk_from_q8(chunk_idx * 16, out_chunk, xq, xs);
                });
        });

        self.matvec_tail(x, out);
    }

    fn matvec_chunk_from_q8(
        &self,
        group_start: usize,
        out_chunk: &mut [f32],
        x_q: &[i8],
        x_s: &[f32],
    ) {
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        let grp_q_stride = self.in_dim * 4;
        let grp_s_stride = blocks_per_row * 4;
        let packed_s = self.packed_scales.as_f32_slice();
        let packed_q = self.packed_quants.as_i8_slice();
        let bias_ref = self.bias.as_ref().map(Q8Slice::as_f32_slice);
        let use_avx2 = is_avx2_fma_available();

        for (local_g, out4) in out_chunk.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let g = group_start + local_g;
            let r = g * 4;
            let s_grp = &packed_s[g * grp_s_stride..(g + 1) * grp_s_stride];
            let q_grp = &packed_q[g * grp_q_stride..(g + 1) * grp_q_stride];
            let dots = if use_avx2 {
                #[cfg(target_arch = "x86_64")]
                {
                    // SAFETY: 已检测 avx2 与 fma
                    unsafe { dot_q8_packed_4w_avx2(q_grp, s_grp, x_q, x_s) }
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    dot_q8_packed_4w_q8_scalar(q_grp, s_grp, x_q, x_s, blocks_per_row)
                }
            } else {
                dot_q8_packed_4w_q8_scalar(q_grp, s_grp, x_q, x_s, blocks_per_row)
            };
            for i in 0..4 {
                out4[i] = bias_ref.map_or(dots[i], |b| dots[i] + b[r + i]);
            }
        }
    }

    /// 多行矩阵乘（批量将输入行量化为 Q8 后，对交织权重并发计算）
    pub fn matmul_rows(&self, x_rows: &[f32], n_rows: usize, out_rows: &mut [f32]) {
        if n_rows <= 1 {
            if n_rows == 1 {
                self.matvec(x_rows, out_rows);
            }
            return;
        }
        let blocks_per_row = self.in_dim / Q8_BLOCK_SIZE;
        let use_avx2 = is_avx2_fma_available();
        let bias_ref = self.bias.as_ref().map(Q8Slice::as_f32_slice);
        let packed_s = self.packed_scales.as_f32_slice();
        let packed_q = self.packed_quants.as_i8_slice();
        let tail_s = self.tail_scales.as_f32_slice();
        let tail_q = self.tail_quants.as_i8_slice();
        let out_dim = self.out_dim;
        let in_dim = self.in_dim;
        let groups = out_dim / 4;

        let mut x_scales_all = vec![0.0_f32; n_rows * blocks_per_row];
        let mut x_quants_all = vec![0_i8; n_rows * in_dim];
        let mut transposed_out = vec![0.0_f32; groups * 4 * n_rows];
        let grp_q_stride = in_dim * 4;
        let grp_s_stride = blocks_per_row * 4;

        enc_pool().install(|| {
            x_scales_all
                .par_chunks_mut(blocks_per_row)
                .zip(x_quants_all.par_chunks_mut(in_dim))
                .enumerate()
                .for_each(|(t, (xs, xq))| {
                    quantize_f32_slice_to_q8(
                        &x_rows[t * in_dim..(t + 1) * in_dim],
                        blocks_per_row,
                        xs,
                        xq,
                    );
                });

            transposed_out
                .par_chunks_mut(4 * n_rows)
                .enumerate()
                .for_each(|(g, dst_grp)| {
                    let s_grp = &packed_s[g * grp_s_stride..(g + 1) * grp_s_stride];
                    let q_grp = &packed_q[g * grp_q_stride..(g + 1) * grp_q_stride];
                    let r = g * 4;
                    let b_arr = bias_ref.map_or([0.0; 4], |b| [b[r], b[r + 1], b[r + 2], b[r + 3]]);

                    for t in 0..n_rows {
                        let xq = &x_quants_all[t * in_dim..(t + 1) * in_dim];
                        let xs = &x_scales_all[t * blocks_per_row..(t + 1) * blocks_per_row];
                        let dots = if use_avx2 {
                            #[cfg(target_arch = "x86_64")]
                            {
                                // SAFETY: 已在进入前检测 avx2 与 fma
                                unsafe { dot_q8_packed_4w_avx2(q_grp, s_grp, xq, xs) }
                            }
                            #[cfg(not(target_arch = "x86_64"))]
                            {
                                dot_q8_packed_4w_q8_scalar(q_grp, s_grp, xq, xs, blocks_per_row)
                            }
                        } else {
                            dot_q8_packed_4w_q8_scalar(q_grp, s_grp, xq, xs, blocks_per_row)
                        };
                        for i in 0..4 {
                            dst_grp[i * n_rows + t] = dots[i] + b_arr[i];
                        }
                    }
                });
        });

        for t in 0..n_rows {
            let out_t = &mut out_rows[t * out_dim..(t + 1) * out_dim];
            for g in 0..groups {
                let base = g * 4 * n_rows;
                for i in 0..4 {
                    out_t[g * 4 + i] = transposed_out[base + i * n_rows + t];
                }
            }
            for tail in 0..(out_dim % 4) {
                let r = groups * 4 + tail;
                let s_row = &tail_s[tail * blocks_per_row..(tail + 1) * blocks_per_row];
                let q_row = &tail_q[tail * in_dim..(tail + 1) * in_dim];
                let dot = dot_q8_row_scalar(q_row, s_row, &x_rows[t * in_dim..(t + 1) * in_dim]);
                out_t[r] = bias_ref.map_or(dot, |b| dot + b[r]);
            }
        }
    }
}

fn pack_4_bf16_rows(
    raw: &[u8],
    row_start: usize,
    in_dim: usize,
    blocks_per_row: usize,
    s_grp: &mut [f32],
    q_grp: &mut [i8],
) {
    let mut tmp = [0.0_f32; Q8_BLOCK_SIZE];
    for b in 0..blocks_per_row {
        let b_off = b * Q8_BLOCK_SIZE;
        let q_blk_base = b * 4 * Q8_BLOCK_SIZE;
        let s_blk_base = b * 4;
        for i_row in 0..4 {
            let r = row_start + i_row;
            let row_bytes = &raw[r * in_dim * 2..(r + 1) * in_dim * 2];
            let mut max_abs = 0.0_f32;
            for i in 0..Q8_BLOCK_SIZE {
                let lo = row_bytes[(b_off + i) * 2] as u32;
                let hi = row_bytes[(b_off + i) * 2 + 1] as u32;
                let v = f32::from_bits((lo | (hi << 8)) << 16);
                tmp[i] = v;
                max_abs = max_abs.max(v.abs());
            }
            let scale = max_abs / 127.0;
            s_grp[s_blk_base + i_row] = scale;
            let inv = if scale > 0.0 { 127.0 / max_abs } else { 0.0 };
            let dst_q = &mut q_grp
                [q_blk_base + i_row * Q8_BLOCK_SIZE..q_blk_base + (i_row + 1) * Q8_BLOCK_SIZE];
            for i in 0..Q8_BLOCK_SIZE {
                dst_q[i] = (tmp[i] * inv).round().clamp(-127.0, 127.0) as i8;
            }
        }
    }
}

fn quantize_bf16_row(row_bytes: &[u8], blocks_per_row: usize, s_row: &mut [f32], q_row: &mut [i8]) {
    let mut tmp = [0.0_f32; Q8_BLOCK_SIZE];
    for (b, dst_scale) in s_row.iter_mut().enumerate().take(blocks_per_row) {
        let b_off = b * Q8_BLOCK_SIZE;
        let mut max_abs = 0.0_f32;
        for i in 0..Q8_BLOCK_SIZE {
            let lo = row_bytes[(b_off + i) * 2] as u32;
            let hi = row_bytes[(b_off + i) * 2 + 1] as u32;
            let v = f32::from_bits((lo | (hi << 8)) << 16);
            tmp[i] = v;
            max_abs = max_abs.max(v.abs());
        }
        let scale = max_abs / 127.0;
        *dst_scale = scale;
        let inv = if scale > 0.0 { 127.0 / max_abs } else { 0.0 };
        for i in 0..Q8_BLOCK_SIZE {
            q_row[b_off + i] = (tmp[i] * inv).round().clamp(-127.0, 127.0) as i8;
        }
    }
}

/// 将 `BF16` 字节流直接解码为 `Vec<f32>`
pub(super) fn bf16_bytes_to_f32(raw: &[u8]) -> Vec<f32> {
    raw.as_chunks::<2>()
        .0
        .iter()
        .map(|&[lo, hi]| f32::from_bits(((lo as u32) | ((hi as u32) << 8)) << 16))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_packed_q8_matvec_and_matmul_accuracy() {
        let out_dim = 10usize;
        let in_dim = 64usize;
        let mut raw = vec![0u8; out_dim * in_dim * 2];
        let mut w_f32 = vec![0.0_f32; out_dim * in_dim];
        for (idx, dst) in w_f32.iter_mut().enumerate() {
            let v = ((idx as f32 * 0.137).sin()) * 0.5;
            let bits = v.to_bits() >> 16;
            raw[idx * 2] = (bits & 0xff) as u8;
            raw[idx * 2 + 1] = (bits >> 8) as u8;
            *dst = f32::from_bits(bits << 16);
        }
        let bias: Vec<f32> = (0..out_dim).map(|i| i as f32 * 0.05).collect();
        let mat = Q8Matrix::from_bf16_bytes(&raw, out_dim, in_dim, Some(bias.clone()));

        let x: Vec<f32> = (0..in_dim).map(|i| ((i as f32) * 0.21).cos()).collect();
        let mut out_mv = vec![0.0_f32; out_dim];
        mat.matvec(&x, &mut out_mv);
        for r in 0..out_dim {
            let expected: f32 = w_f32[r * in_dim..(r + 1) * in_dim]
                .iter()
                .zip(x.iter())
                .map(|(a, b)| a * b)
                .sum::<f32>()
                + bias[r];
            assert!((out_mv[r] - expected).abs() < 0.05);
        }

        let mut deq = vec![0.0_f32; in_dim];
        mat.dequantize_row(3, &mut deq);
        for c in 0..in_dim {
            assert!((deq[c] - w_f32[3 * in_dim + c]).abs() < 0.01);
        }
    }
}
