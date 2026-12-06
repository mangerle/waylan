//! 基于 `kaldi-fbank` 与 `mel_spec` 的声学特征提取器

use kaldi_fbank::{FbankOptions, OnlineFbank};
use mel_spec::prelude::CpuMelSpectrogram;

use crate::error::VoiceError;

/// 默认 ASR 音频采样率 (16kHz)
const ASR_SAMPLE_RATE: f32 = 16_000.0;

/// 提取对齐 Kaldi / FunASR 规范的 Fbank 特征（用于 `Fun-ASR-Nano` 与 `SenseVoice`）
///
/// 返回 `(展平特征 [T * num_bins], 帧数 T)`。
/// 参数：16kHz、窗长 25ms、步长 10ms、预加重 0.97、Povey 窗、关闭随机抖动 (`dither = 0.0`)。
pub fn extract_kaldi_fbank(samples: &[f32], num_bins: usize) -> (Vec<f32>, usize) {
    if samples.is_empty() || num_bins == 0 {
        return (Vec::new(), 0);
    }

    let mut opts = FbankOptions::default();
    opts.frame_opts.samp_freq = ASR_SAMPLE_RATE;
    opts.frame_opts.frame_length_ms = 25.0;
    opts.frame_opts.frame_shift_ms = 10.0;
    opts.frame_opts.dither = 0.0;
    opts.frame_opts.preemph_coeff = 0.97;
    opts.mel_opts.num_bins = num_bins as i32;

    let mut fbank = OnlineFbank::new(opts);
    fbank.accept_waveform(ASR_SAMPLE_RATE, samples);
    fbank.input_finished();

    let num_frames = fbank.num_frames_ready().max(0);
    let num_frames_usize = num_frames as usize;
    let mut out = Vec::with_capacity(num_frames_usize * num_bins);
    for idx in 0..num_frames {
        out.extend_from_slice(fbank.get_frame(idx));
    }
    (out, num_frames_usize)
}

/// 对一维音频切片执行 Whisper 标准的 `n_fft / 2` 两端反射填充
fn reflect_pad_center(samples: &[f32], pad: usize) -> Vec<f32> {
    let len = samples.len();
    if len <= 1 || pad == 0 {
        return samples.to_vec();
    }
    let mut padded = Vec::with_capacity(len + pad * 2);
    for i in (1..=pad).rev() {
        padded.push(samples[i.min(len - 1)]);
    }
    padded.extend_from_slice(samples);
    for i in 1..=pad {
        let idx = len.saturating_sub(1 + i);
        padded.push(samples[idx]);
    }
    padded
}

/// 提取对齐 Whisper / PyTorch `WhisperFeatureExtractor` 规范的 Log-Mel 特征（用于 `Qwen3-ASR`）
///
/// 返回 `(展平特征 [n_mels * T], 帧数 T)`（行优先 `[n_mels, T]` 布局，已对齐 `log_spec[:, :-1]`）。
pub fn extract_whisper_log_mel(
    samples: &[f32],
    n_mels: usize,
) -> Result<(Vec<f32>, usize), VoiceError> {
    if samples.is_empty() || n_mels == 0 {
        return Ok((Vec::new(), 0));
    }

    const N_FFT: usize = 400;
    const HOP_LENGTH: usize = 160;
    let padded = reflect_pad_center(samples, N_FFT / 2);
    // Whisper 丢弃最后一帧 (`log_spec[:, :-1]`)，提前截去末尾 1 个 hop 确保帧数与全局归一化最大值严格一致
    let effective_len = padded.len().saturating_sub(HOP_LENGTH);
    if effective_len < N_FFT {
        return Ok((Vec::new(), 0));
    }

    let extractor = CpuMelSpectrogram::new(N_FFT, HOP_LENGTH, 16_000.0, n_mels);
    let (frame_major, cols) = extractor.compute_mel_spectrogram_flat(&padded[..effective_len]);
    if cols == 0 {
        return Ok((Vec::new(), 0));
    }

    // `CpuMelSpectrogram` 输出为帧优先 [cols, n_mels]，转置为 [n_mels, cols] 对齐模型 Conv1d 输入
    let mut out = vec![0.0_f32; n_mels * cols];
    for t in 0..cols {
        for m in 0..n_mels {
            out[m * cols + t] = frame_major[t * n_mels + m];
        }
    }
    Ok((out, cols))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kaldi_fbank_1s_sine_shape_and_validity() {
        // 1 秒 16kHz 440Hz 正弦波，标准 Kaldi 25ms/10ms 应输出 98 帧 x 80 维
        let samples: Vec<f32> = (0..16_000)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin() * 0.5)
            .collect();
        let (feats, frames) = extract_kaldi_fbank(&samples, 80);
        assert_eq!(frames, 98);
        assert_eq!(feats.len(), 98 * 80);
        assert!(feats.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn test_whisper_log_mel_1s_sine_shape_and_validity() {
        let samples: Vec<f32> = (0..16_000)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin() * 0.5)
            .collect();
        let (feats, cols) = extract_whisper_log_mel(&samples, 128).expect("Log-Mel 计算应成功");
        assert!(cols >= 98);
        assert_eq!(feats.len(), 128 * cols);
        assert!(feats.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn test_kaldi_fbank_matches_python_reference() {
        let samples: Vec<f32> = (0..16_000)
            .map(|i| {
                let t = (i as f32) / 16_000.0;
                0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + 0.1 * (2.0 * std::f32::consts::PI * 1000.0 * t).cos()
            })
            .collect();
        let (feats, frames) = extract_kaldi_fbank(&samples, 80);
        assert_eq!(frames, 98);
        let ref_frame0 = [
            -12.671_117_f32,
            -12.120_087,
            -12.769_882,
            -13.736_01,
            -11.442_527,
            -10.127_299,
            -9.203_382_5,
            -8.748_785,
        ];
        for (i, &expected) in ref_frame0.iter().enumerate() {
            let diff = (feats[i] - expected).abs();
            assert!(
                diff < 1e-4,
                "kaldi frame0[{i}] diff={diff} ({} vs {expected})",
                feats[i]
            );
        }
    }

    #[test]
    fn test_whisper_log_mel_matches_transformers_reference() {
        let samples: Vec<f32> = (0..16_000)
            .map(|i| {
                let t = (i as f32) / 16_000.0;
                0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + 0.1 * (2.0 * std::f32::consts::PI * 1000.0 * t).cos()
            })
            .collect();
        let (feats, cols) = extract_whisper_log_mel(&samples, 128).expect("Log-Mel 计算应成功");
        assert_eq!(cols, 100);
        let ref_mel0 = [
            0.796_595_2_f32,
            0.284_588_46,
            -0.625_569_6,
            -0.625_569_6,
            -0.625_569_6,
            -0.625_569_6,
            -0.625_569_6,
            -0.625_569_6,
        ];
        for (i, &expected) in ref_mel0.iter().enumerate() {
            let diff = (feats[i] - expected).abs();
            assert!(
                diff < 1e-4,
                "whisper mel[0][{i}] diff={diff} ({} vs {expected})",
                feats[i]
            );
        }
    }
}
