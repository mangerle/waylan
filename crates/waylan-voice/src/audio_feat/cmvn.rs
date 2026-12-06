//! LFR (Low Frame Rate) 帧堆叠与 CMVN 均值方差归一化

/// CMVN 统计参数（均值取负与标准差倒数）
#[derive(Debug, Clone, PartialEq)]
pub struct CmvnStats {
    /// 负均值向量 `neg_mean`（长度等于特征维度）
    pub neg_mean: Vec<f32>,
    /// 标准差倒数向量 `inv_stddev`（长度等于特征维度）
    pub inv_stddev: Vec<f32>,
}

/// 对输入帧序列执行 FunASR / SenseVoice 标准的 LFR 帧堆叠 (`LFR(m, n)`)
///
/// # 规则（对齐 `funasr` / `sherpa-onnx` 实现）
/// - 在序列头部复制 `(lfr_m - 1) / 2` 帧首帧；
/// - 每隔 `lfr_n` 帧取连续 `lfr_m` 帧拼接成长度为 `feat_dim * lfr_m` 的新特征帧；
/// - 尾部不足 `lfr_m` 帧时用最后一帧复制补齐。
pub fn apply_lfr(
    frames: &[f32],
    num_frames: usize,
    feat_dim: usize,
    lfr_m: usize,
    lfr_n: usize,
) -> (Vec<f32>, usize) {
    if num_frames == 0 || feat_dim == 0 || lfr_m == 0 || lfr_n == 0 {
        return (Vec::new(), 0);
    }
    if frames.len() < num_frames * feat_dim {
        return (Vec::new(), 0);
    }

    let left_pad = (lfr_m - 1) / 2;
    let total_padded = num_frames + left_pad;
    let out_frames = total_padded.div_ceil(lfr_n);
    let out_dim = feat_dim * lfr_m;
    let mut out = Vec::with_capacity(out_frames * out_dim);

    let frame_slice = |logical_idx: usize| -> &[f32] {
        let actual_idx = if logical_idx < left_pad {
            0
        } else {
            (logical_idx - left_pad).min(num_frames - 1)
        };
        let start = actual_idx * feat_dim;
        &frames[start..start + feat_dim]
    };

    for step in 0..out_frames {
        let base = step * lfr_n;
        for offset in 0..lfr_m {
            out.extend_from_slice(frame_slice(base + offset));
        }
    }

    (out, out_frames)
}

/// 就地对特征序列执行 CMVN 归一化：`x = (x + neg_mean) * inv_stddev`
pub fn apply_cmvn(frames: &mut [f32], feat_dim: usize, cmvn: &CmvnStats) {
    if feat_dim == 0
        || cmvn.neg_mean.len() != feat_dim
        || cmvn.inv_stddev.len() != feat_dim
        || frames.is_empty()
    {
        return;
    }

    for frame in frames.chunks_exact_mut(feat_dim) {
        for i in 0..feat_dim {
            frame[i] = (frame[i] + cmvn.neg_mean[i]) * cmvn.inv_stddev[i];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_lfr_and_cmvn() {
        // 10 帧，每帧 2 维，LFR(7, 6): left_pad=3, total_padded=13, out_frames=ceil(13/6)=3
        let mut raw = Vec::with_capacity(20);
        for t in 0..10 {
            raw.push(t as f32);
            raw.push((t * 10) as f32);
        }

        let (mut lfr, out_frames) = apply_lfr(&raw, 10, 2, 7, 6);
        assert_eq!(out_frames, 3);
        assert_eq!(lfr.len(), 3 * 14);
        // 第 0 个 LFR 帧前 3 个子帧应为复制的帧 0 ([0.0, 0.0])，第 4 个子帧为帧 0，第 5 个子帧为帧 1 ([1.0, 10.0])
        assert_eq!(&lfr[0..8], &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(&lfr[8..10], &[1.0, 10.0]);

        let cmvn = CmvnStats {
            neg_mean: vec![-1.0; 14],
            inv_stddev: vec![0.5; 14],
        };
        apply_cmvn(&mut lfr, 14, &cmvn);
        // 原值 0.0 -> (0.0 - 1.0) * 0.5 = -0.5
        assert!((lfr[0] + 0.5).abs() < f32::EPSILON);
    }
}
