//! 基于 `kaldi-fbank` 与 `mel_spec` 的声学特征提取器

use kaldi_fbank::{FbankOptions, OnlineFbank};
use mel_spec::prelude::{BatchLogMelConfig, BatchLogMelSpectrogram};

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

/// 提取对齐 Whisper / PyTorch 规范的 Log-Mel 特征（用于 `Qwen3-ASR`）
///
/// 返回 `(展平特征 [n_mels * T], 帧数 T)`（行优先 `[n_mels, T]` 布局）。
///
/// # Errors
/// 当 `BatchLogMelSpectrogram` 配置或计算失败时返回 `VoiceError::RecognizerFailed`。
pub fn extract_whisper_log_mel(
    samples: &[f32],
    n_mels: usize,
) -> Result<(Vec<f32>, usize), VoiceError> {
    if samples.is_empty() || n_mels == 0 {
        return Ok((Vec::new(), 0));
    }

    let config = BatchLogMelConfig {
        sample_rate: 16_000,
        n_fft: 400,
        win_length: 400,
        hop_length: 160,
        n_mels,
        f_min: 0.0,
        f_max: Some(8000.0),
        htk: false,
        norm: true,
        preemphasis: 0.0,
        center: true,
        log_zero_guard: 1e-10,
        pad_to: 0,
        normalize_per_feature: false,
    };

    let extractor =
        BatchLogMelSpectrogram::new(config).map_err(|e| VoiceError::RecognizerFailed {
            engine_type: "声学前端".to_string(),
            message: format!("初始化 Log-Mel 提取器失败: {}", e),
        })?;

    let output = extractor
        .compute_flat(samples)
        .map_err(|e| VoiceError::RecognizerFailed {
            engine_type: "声学前端".to_string(),
            message: format!("计算 Log-Mel 频谱特征失败: {}", e),
        })?;

    Ok((output.data, output.cols))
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
}
