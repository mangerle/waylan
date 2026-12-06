//! 基于 `burn` 的纯 Rust 推理运行时基础设施
//!
//! # 设计原理
//! - **实现初衷**：统一管理 `burn-wgpu`（Vulkan GPU）与 `burn-ndarray`（CPU）后端设备初始化、
//!   降级回退策略以及 `safetensors` / `burnpack (.bpk)` 模型权重加载与缓存。
//! - **核心优势**：彻底摆脱 C++ `sherpa-onnx` 与 `libonnxruntime` 外部依赖；GPU 不可用时平滑回退 CPU。
//! - **代价与局限**：首次从 `.safetensors` 转换并落盘 `.bpk` 缓存会占用少量磁盘写 I/O。

pub mod device;
pub mod weights;

pub use device::{
    CpuBackend, CpuDevice, GpuBackend, GpuDevice, ResolvedComputeDevice, resolve_compute_device,
};
pub use weights::{
    BurnpackStore, KeyRemapper, ModuleSnapshot, SafetensorsStore, load_weights_with_cache,
    resolve_burnpack_cache_path,
};
