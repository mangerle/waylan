//! 纯 Rust 声学特征提取模块（Fbank / Log-Mel / LFR / CMVN / STFT）
//!
//! # 设计原理
//! - **实现初衷**：替代原 C++ `kaldi-native-fbank` 与 ONNX 前端，为 `Qwen3-ASR`、`Fun-ASR-Nano`
//!   及 `SenseVoice` 提供纯 Rust 声学特征提取。
//! - **核心优势**：直接复用成熟的 `kaldi-fbank`、`mel_spec` 与 `rustfft` crate，零外部 C++ 依赖。
//! - **代价与局限**：需保证各模型参数（通道数、LFR 步长、CMVN 文件）与对应权重训练规范一致。

pub mod cmvn;
pub mod fbank;
pub mod stft;

pub use cmvn::{CmvnStats, apply_cmvn, apply_lfr};
pub use fbank::{extract_kaldi_fbank, extract_whisper_log_mel};
pub use stft::StftProcessor;
