//! Silero VAD 底层 SIMD (AVX2 + FMA) 向量化计算内核（带标准标量回退）
//!
//! # 设计原理
//! - **实现初衷**：默认 `x86_64` 编译目标仅使用 SSE2（128 位无 FMA），在 STFT 投影、1x1 卷积与
//!   LSTM 门控点积上吞吐受限；通过运行期特性探测动态调度 AVX2 + FMA 可将单帧推理耗时压低至亚毫秒级。
//! - **核心优势**：保持全平台二进制可移植性（无 AVX2/FMA 的旧处理器或 ARM 平台自动回退标量路径）。
//! - **代价与局限**：包含局部 `unsafe` SIMD intrinsics 调用，均由外层切片边界校验严格守卫。

/// 计算长度相同的两个切片点积并加上偏置 `init`（自动运行期派发 AVX2 + FMA）
#[inline]
pub(super) fn dot_add_bias(a: &[f32], b: &[f32], init: f32) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            // SAFETY: 已在运行期确认宿主机支持 AVX2 与 FMA，且内部边界严格限制在 `a.len().min(b.len())` 内。
            return unsafe { dot_add_bias_avx2(a, b, init) };
        }
    }
    let mut sum = init;
    for (&x, &y) in a.iter().zip(b.iter()) {
        sum += x * y;
    }
    sum
}

/// 针对 `Conv1d(kernel=1, stride=1, padding=0, in_len=8)` 的极速向量化路径（如 `enc0.pw`/`proj`）
#[inline]
pub(super) fn conv1x1_len8(
    input: &[f32],
    weight: &[f32],
    bias: &[f32],
    in_ch: usize,
    out_ch: usize,
    out: &mut [f32],
) {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            // SAFETY: 已在运行期确认支持 AVX2+FMA，且调用前校验切片长度满足 `in_ch * 8` 与 `out_ch * 8`。
            if input.len() >= in_ch * 8
                && weight.len() >= out_ch * in_ch
                && bias.len() >= out_ch
                && out.len() >= out_ch * 8
            {
                unsafe {
                    conv1x1_len8_avx2(input, weight, bias, in_ch, out_ch, out);
                }
                return;
            }
        }
    }

    for oc in 0..out_ch {
        let w_base = oc * in_ch;
        let out_row = &mut out[oc * 8..(oc + 1) * 8];
        out_row.fill(bias[oc]);
        for ic in 0..in_ch {
            let w = weight[w_base + ic];
            let in_row = &input[ic * 8..(ic + 1) * 8];
            for t in 0..8 {
                out_row[t] += w * in_row[t];
            }
        }
    }
}

/// 批量计算 STFT 258 通道 × 8 时间步（每步 256 点卷积核投影）
#[inline]
pub(super) fn stft_project_258x8(x_padded: &[f32; 704], stft_basis: &[f32], stft_out: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("fma")
            && stft_basis.len() >= 258 * 256
            && stft_out.len() >= 258 * 8
        {
            // SAFETY: 已在运行期确认支持 AVX2+FMA，且长度校验保证 258*256 与 704 越界安全。
            unsafe {
                stft_project_258x8_avx2(x_padded, stft_basis, stft_out);
            }
            return;
        }
    }

    for oc in 0..258 {
        let w_row = &stft_basis[oc * 256..(oc + 1) * 256];
        let out_base = oc * 8;
        for t in 0..8 {
            let in_row = &x_padded[t * 64..t * 64 + 256];
            stft_out[out_base + t] = dot_add_bias(in_row, w_row, 0.0);
        }
    }
}

/// LSTM 单门控双点积：`bias + dot(x, wx) + dot(h, wh)`（`x.len() == 64`）
#[inline]
pub(super) fn lstm_dual_dot_64(
    x: &[f32; 64],
    h: &[f32; 64],
    wx_row: &[f32],
    wh_row: &[f32],
    bias: f32,
) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("fma")
            && wx_row.len() >= 64
            && wh_row.len() >= 64
        {
            // SAFETY: 已在运行期确认支持 AVX2+FMA，且切片长度至少为 64。
            return unsafe { lstm_dual_dot_64_avx2(x, h, wx_row, wh_row, bias) };
        }
    }
    let mut sum = bias;
    for k in 0..64 {
        sum += x[k] * wx_row[k] + h[k] * wh_row[k];
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn hsum_m256(v: std::arch::x86_64::__m256) -> f32 {
    use std::arch::x86_64::*;
    let hi = _mm256_extractf128_ps::<1>(v);
    let lo = _mm256_castps256_ps128(v);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(sums, sums);
    let sums2 = _mm_add_ss(sums, shuf2);
    _mm_cvtss_f32(sums2)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_add_bias_avx2(a: &[f32], b: &[f32], init: f32) -> f32 {
    use std::arch::x86_64::*;
    let len = a.len().min(b.len());
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0usize;
    let ap = a.as_ptr();
    let bp = b.as_ptr();

    while i + 16 <= len {
        // SAFETY: `i + 16 <= len` 保证指针读取完全在切片界内。
        unsafe {
            let va0 = _mm256_loadu_ps(ap.add(i));
            let vb0 = _mm256_loadu_ps(bp.add(i));
            acc0 = _mm256_fmadd_ps(va0, vb0, acc0);

            let va1 = _mm256_loadu_ps(ap.add(i + 8));
            let vb1 = _mm256_loadu_ps(bp.add(i + 8));
            acc1 = _mm256_fmadd_ps(va1, vb1, acc1);
        }
        i += 16;
    }
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len` 保证指针读取完全在切片界内。
        unsafe {
            let va = _mm256_loadu_ps(ap.add(i));
            let vb = _mm256_loadu_ps(bp.add(i));
            acc0 = _mm256_fmadd_ps(va, vb, acc0);
        }
        i += 8;
    }

    // SAFETY: `hsum_m256` 为纯寄存器规约。
    let mut sum = init + unsafe { hsum_m256(_mm256_add_ps(acc0, acc1)) };
    while i < len {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn conv1x1_len8_avx2(
    input: &[f32],
    weight: &[f32],
    bias: &[f32],
    in_ch: usize,
    out_ch: usize,
    out: &mut [f32],
) {
    use std::arch::x86_64::*;
    let inp = input.as_ptr();
    let outp = out.as_mut_ptr();

    for (oc, &b) in bias.iter().enumerate().take(out_ch) {
        let mut acc = _mm256_set1_ps(b);
        let w_base = oc * in_ch;
        for ic in 0..in_ch {
            let w = _mm256_set1_ps(weight[w_base + ic]);
            // SAFETY: 外层已校验 `input.len() >= in_ch * 8`。
            let x = unsafe { _mm256_loadu_ps(inp.add(ic * 8)) };
            acc = _mm256_fmadd_ps(w, x, acc);
        }
        // SAFETY: 外层已校验 `out.len() >= out_ch * 8`。
        unsafe { _mm256_storeu_ps(outp.add(oc * 8), acc) };
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn stft_project_258x8_avx2(x_padded: &[f32; 704], stft_basis: &[f32], stft_out: &mut [f32]) {
    use std::arch::x86_64::*;
    let xp = x_padded.as_ptr();
    let bp = stft_basis.as_ptr();

    for oc in 0..258 {
        let wb = unsafe { bp.add(oc * 256) };
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let mut acc4 = _mm256_setzero_ps();
        let mut acc5 = _mm256_setzero_ps();
        let mut acc6 = _mm256_setzero_ps();
        let mut acc7 = _mm256_setzero_ps();

        let mut k = 0usize;
        while k < 256 {
            // SAFETY: `t * 64 + k + 8 <= 7 * 64 + 256 = 704`，`wb + k` 处于 `258 * 256` 界内。
            unsafe {
                let w = _mm256_loadu_ps(wb.add(k));
                acc0 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(k)), acc0);
                acc1 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(64 + k)), acc1);
                acc2 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(128 + k)), acc2);
                acc3 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(192 + k)), acc3);
                acc4 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(256 + k)), acc4);
                acc5 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(320 + k)), acc5);
                acc6 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(384 + k)), acc6);
                acc7 = _mm256_fmadd_ps(w, _mm256_loadu_ps(xp.add(448 + k)), acc7);
            }
            k += 8;
        }

        let out_base = oc * 8;
        // SAFETY: 纯寄存器规约并写入固定界内。
        unsafe {
            stft_out[out_base] = hsum_m256(acc0);
            stft_out[out_base + 1] = hsum_m256(acc1);
            stft_out[out_base + 2] = hsum_m256(acc2);
            stft_out[out_base + 3] = hsum_m256(acc3);
            stft_out[out_base + 4] = hsum_m256(acc4);
            stft_out[out_base + 5] = hsum_m256(acc5);
            stft_out[out_base + 6] = hsum_m256(acc6);
            stft_out[out_base + 7] = hsum_m256(acc7);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn lstm_dual_dot_64_avx2(
    x: &[f32; 64],
    h: &[f32; 64],
    wx_row: &[f32],
    wh_row: &[f32],
    bias: f32,
) -> f32 {
    use std::arch::x86_64::*;
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let xp = x.as_ptr();
    let hp = h.as_ptr();
    let wxp = wx_row.as_ptr();
    let whp = wh_row.as_ptr();

    let mut k = 0usize;
    while k < 64 {
        // SAFETY: 外层已校验 `wx_row` / `wh_row` 长度 >= 64，`x`/`h` 固定长度 64。
        unsafe {
            let vx = _mm256_loadu_ps(xp.add(k));
            let vwx = _mm256_loadu_ps(wxp.add(k));
            acc0 = _mm256_fmadd_ps(vx, vwx, acc0);

            let vh = _mm256_loadu_ps(hp.add(k));
            let vwh = _mm256_loadu_ps(whp.add(k));
            acc1 = _mm256_fmadd_ps(vh, vwh, acc1);
        }
        k += 8;
    }

    // SAFETY: 纯寄存器规约。
    bias + unsafe { hsum_m256(_mm256_add_ps(acc0, acc1)) }
}
