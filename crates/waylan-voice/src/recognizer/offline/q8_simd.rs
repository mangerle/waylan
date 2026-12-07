//! `Q8_0` 块量化 AVX2+FMA 底层向量化内核与标量回退实现
//!
//! # 设计原理
//! - **实现初衷**：将平台相关的 SIMD 内联指令与标量兜底实现从 `Q8Matrix` 结构中剥离，控制单文件体积。
//! - **核心优势**：激活量化与 4 行交织点积均使用 AVX2+FMA 指令集；非 x86_64 平台自动无缝回退标量实现。
//! - **代价与局限**：要求向量长度为 `Q8_BLOCK_SIZE` (32) 的整数倍。

use super::q8_kernel::Q8_BLOCK_SIZE;

#[inline]
pub(super) fn is_avx2_fma_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

pub(super) fn dot_q8_row_scalar(q_row: &[i8], s_row: &[f32], x: &[f32]) -> f32 {
    let mut sum = 0.0_f32;
    for (b, &scale) in s_row.iter().enumerate() {
        let off = b * Q8_BLOCK_SIZE;
        let mut block_sum = 0.0_f32;
        for i in 0..Q8_BLOCK_SIZE {
            block_sum += (q_row[off + i] as f32) * x[off + i];
        }
        sum += block_sum * scale;
    }
    sum
}

pub(super) fn dot_q8_packed_4w_q8_scalar(
    q_grp: &[i8],
    s_grp: &[f32],
    x_q: &[i8],
    x_s: &[f32],
    blocks_per_row: usize,
) -> [f32; 4] {
    let mut sums = [0.0_f32; 4];
    for (b, &xs_val) in x_s.iter().enumerate().take(blocks_per_row) {
        let x_off = b * Q8_BLOCK_SIZE;
        let q_blk = b * 4 * Q8_BLOCK_SIZE;
        let s_blk = b * 4;
        for i_row in 0..4 {
            let mut b_sum = 0_i32;
            let row_q = &q_grp[q_blk + i_row * Q8_BLOCK_SIZE..q_blk + (i_row + 1) * Q8_BLOCK_SIZE];
            for i in 0..Q8_BLOCK_SIZE {
                b_sum += (row_q[i] as i32) * (x_q[x_off + i] as i32);
            }
            sums[i_row] += (b_sum as f32) * s_grp[s_blk + i_row] * xs_val;
        }
    }
    sums
}

pub(super) fn quantize_f32_slice_to_q8(
    x: &[f32],
    n_blocks: usize,
    scales: &mut [f32],
    quants: &mut [i8],
) {
    if is_avx2_fma_available() {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: 已在进入前检测 avx2 与 fma
            unsafe { quantize_f32_slice_avx2(x, n_blocks, scales, quants) };
            return;
        }
    }
    for (b, dst_scale) in scales.iter_mut().enumerate().take(n_blocks) {
        let off = b * Q8_BLOCK_SIZE;
        let mut max_abs = 0.0_f32;
        for i in 0..Q8_BLOCK_SIZE {
            max_abs = max_abs.max(x[off + i].abs());
        }
        let scale = max_abs / 127.0;
        *dst_scale = scale;
        let inv = if scale > 0.0 { 127.0 / max_abs } else { 0.0 };
        for i in 0..Q8_BLOCK_SIZE {
            quants[off + i] = (x[off + i] * inv).round().clamp(-127.0, 127.0) as i8;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn quantize_f32_slice_avx2(
    x: &[f32],
    n_blocks: usize,
    scales: &mut [f32],
    quants: &mut [i8],
) {
    use std::arch::x86_64::*;
    let sign_mask = _mm256_set1_ps(-0.0_f32);
    let min_q = _mm256_set1_ps(-127.0_f32);
    let max_q = _mm256_set1_ps(127.0_f32);
    let x_ptr = x.as_ptr();
    let q_ptr = quants.as_mut_ptr();

    for (b, dst_scale) in scales.iter_mut().enumerate().take(n_blocks) {
        let off = b * Q8_BLOCK_SIZE;
        unsafe {
            let v0 = _mm256_loadu_ps(x_ptr.add(off));
            let v1 = _mm256_loadu_ps(x_ptr.add(off + 8));
            let v2 = _mm256_loadu_ps(x_ptr.add(off + 16));
            let v3 = _mm256_loadu_ps(x_ptr.add(off + 24));
            let m01 = _mm256_max_ps(
                _mm256_andnot_ps(sign_mask, v0),
                _mm256_andnot_ps(sign_mask, v1),
            );
            let m23 = _mm256_max_ps(
                _mm256_andnot_ps(sign_mask, v2),
                _mm256_andnot_ps(sign_mask, v3),
            );
            let m = _mm256_max_ps(m01, m23);
            let hi = _mm256_extractf128_ps(m, 1);
            let lo = _mm256_castps256_ps128(m);
            let m128 = _mm_max_ps(lo, hi);
            let m64 = _mm_max_ps(m128, _mm_movehl_ps(m128, m128));
            let m32 = _mm_max_ss(m64, _mm_movehdup_ps(m64));
            let max_abs = _mm_cvtss_f32(m32);

            let scale = max_abs / 127.0;
            *dst_scale = scale;
            let inv = if scale > 0.0 { 127.0 / max_abs } else { 0.0 };
            let vinv = _mm256_set1_ps(inv);

            macro_rules! cvt8 {
                ($v:ident) => {
                    _mm256_cvtps_epi32(_mm256_min_ps(
                        _mm256_max_ps(
                            _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(
                                _mm256_mul_ps($v, vinv),
                            ),
                            min_q,
                        ),
                        max_q,
                    ))
                };
            }
            let i0 = cvt8!(v0);
            let i1 = cvt8!(v1);
            let i2 = cvt8!(v2);
            let i3 = cvt8!(v3);
            let p01 = _mm256_packs_epi32(i0, i1);
            let p23 = _mm256_packs_epi32(i2, i3);
            let p = _mm256_packs_epi16(
                _mm256_permute4x64_epi64::<0b11_01_10_00>(p01),
                _mm256_permute4x64_epi64::<0b11_01_10_00>(p23),
            );
            let ordered = _mm256_permute4x64_epi64::<0b11_01_10_00>(p);
            _mm256_storeu_si256(q_ptr.add(off) as *mut __m256i, ordered);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn hsum_m256(v: std::arch::x86_64::__m256) -> f32 {
    use std::arch::x86_64::*;
    let hi = _mm256_extractf128_ps(v, 1);
    let lo = _mm256_castps256_ps128(v);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(sums, sums);
    _mm_cvtss_f32(_mm_add_ss(sums, shuf2))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
pub(super) unsafe fn dot_q8_packed_4w_avx2(
    q_grp: &[i8],
    s_grp: &[f32],
    x_q: &[i8],
    x_s: &[f32],
) -> [f32; 4] {
    use std::arch::x86_64::*;
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let ones_16 = _mm256_set1_epi16(1);
    let x_ptr = x_q.as_ptr();
    let q_ptr = q_grp.as_ptr();
    let s_ptr = s_grp.as_ptr();

    for (b, &xs) in x_s.iter().enumerate() {
        let x_off = b * Q8_BLOCK_SIZE;
        let q_off = b * 128;
        let s_off = b * 4;
        unsafe {
            let vx = _mm256_loadu_si256(x_ptr.add(x_off) as *const __m256i);
            let ax = _mm256_abs_epi8(vx);
            macro_rules! step_row {
                ($idx:expr, $acc:ident) => {
                    let vw = _mm256_loadu_si256(q_ptr.add(q_off + $idx * 32) as *const __m256i);
                    let sw = _mm256_sign_epi8(vw, vx);
                    let p16 = _mm256_maddubs_epi16(ax, sw);
                    let p32 = _mm256_madd_epi16(p16, ones_16);
                    let ws = *s_ptr.add(s_off + $idx);
                    $acc = _mm256_fmadd_ps(_mm256_cvtepi32_ps(p32), _mm256_set1_ps(ws * xs), $acc);
                };
            }
            step_row!(0, acc0);
            step_row!(1, acc1);
            step_row!(2, acc2);
            step_row!(3, acc3);
        }
    }
    unsafe {
        [
            hsum_m256(acc0),
            hsum_m256(acc1),
            hsum_m256(acc2),
            hsum_m256(acc3),
        ]
    }
}
