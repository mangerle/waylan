//! 基于 `rustfft` 的通用短时傅里叶变换 (STFT) 处理器

use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

/// 通用短时傅里叶变换 (STFT) 处理器
pub struct StftProcessor {
    n_fft: usize,
    hop_length: usize,
    window: Vec<f32>,
    fft: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex<f32>>,
}

impl StftProcessor {
    /// 创建 STFT 处理器（使用周期 Hann 窗）
    pub fn new(n_fft: usize, hop_length: usize) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(n_fft);
        let window: Vec<f32> = (0..n_fft)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * (i as f32) / (n_fft as f32)).cos()))
            .collect();
        let scratch = vec![Complex::new(0.0, 0.0); n_fft];

        Self {
            n_fft,
            hop_length: hop_length.max(1),
            window,
            fft,
            scratch,
        }
    }

    /// 计算单帧幅度谱（输出长度 `n_fft / 2 + 1`）
    pub fn magnitude_frame(&mut self, frame: &[f32]) -> Vec<f32> {
        let bins = self.n_fft / 2 + 1;
        let copy_len = frame.len().min(self.n_fft);
        for i in 0..self.n_fft {
            let s = if i < copy_len { frame[i] } else { 0.0 };
            self.scratch[i] = Complex::new(s * self.window[i], 0.0);
        }
        self.fft.process(&mut self.scratch);

        self.scratch[..bins].iter().map(|c| c.norm()).collect()
    }

    /// 获取帧移步长
    pub fn hop_length(&self) -> usize {
        self.hop_length
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stft_magnitude_peak() {
        let mut stft = StftProcessor::new(256, 64);
        // 16kHz 下第 16 个 bin = 1000Hz
        let frame: Vec<f32> = (0..256)
            .map(|i| (2.0 * PI * 1000.0 * (i as f32) / 16_000.0).sin())
            .collect();
        let mag = stft.magnitude_frame(&frame);
        assert_eq!(mag.len(), 129);
        let peak_bin = mag
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        assert_eq!(peak_bin, 16);
    }
}
