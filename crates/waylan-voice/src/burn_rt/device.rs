//! `burn` 推理后端类型别名与计算设备探测初始化

use std::panic::{AssertUnwindSafe, catch_unwind};

use burn::backend::{NdArray, Wgpu, ndarray::NdArrayDevice, wgpu::WgpuDevice};
use log::{info, warn};
use waylan_config::InferenceDevice;

/// 轻量 CPU 后端（用于 Silero VAD 及无 GPU 环境回退）
pub type CpuBackend = NdArray<f32>;

/// 轻量 CPU 设备句柄
pub type CpuDevice = NdArrayDevice;

/// 通用 GPU 后端（Linux 下基于 Vulkan / WGPU）
pub type GpuBackend = Wgpu<f32, i32>;

/// 通用 GPU 设备句柄
pub type GpuDevice = WgpuDevice;

/// 运行期解析后的计算设备决策
#[derive(Debug, Clone)]
pub enum ResolvedComputeDevice {
    /// 使用 WGPU (Vulkan) GPU 推理
    Gpu(GpuDevice),
    /// 使用纯 CPU (NdArray) 推理
    Cpu(CpuDevice),
}

/// 探测宿主机是否可安全初始化 WGPU (Vulkan) 默认设备
fn try_init_wgpu_device() -> Option<GpuDevice> {
    let device = WgpuDevice::default();
    // 通过极小张量分配探测 Vulkan 适配器是否真实可用，防止无 GPU/驱动异常环境导致主进程 panic
    let probe = catch_unwind(AssertUnwindSafe(|| {
        let tensor = burn::tensor::Tensor::<GpuBackend, 1>::zeros([1], &device);
        let _ = tensor.into_data();
    }));
    match probe {
        Ok(()) => Some(device),
        Err(_) => None,
    }
}

/// 根据配置策略解析最终推理计算设备（支持 GPU 失败自动回退 CPU）
pub fn resolve_compute_device(strategy: InferenceDevice) -> ResolvedComputeDevice {
    match strategy {
        InferenceDevice::Cpu => {
            info!("[推理底座] 根据配置强制使用纯 CPU (NdArray) 推理设备");
            ResolvedComputeDevice::Cpu(CpuDevice::default())
        }
        InferenceDevice::Auto | InferenceDevice::Gpu => {
            if let Some(gpu_dev) = try_init_wgpu_device() {
                info!("[推理底座] 成功初始化 WGPU (Vulkan) GPU 推理设备");
                ResolvedComputeDevice::Gpu(gpu_dev)
            } else {
                if strategy == InferenceDevice::Gpu {
                    warn!("[推理底座] 未探测到可用的 WGPU/Vulkan 显卡设备，已安全降级回退至 CPU");
                } else {
                    info!("[推理底座] 未探测到可用的 WGPU/Vulkan 显卡设备，自动使用 CPU (NdArray)");
                }
                ResolvedComputeDevice::Cpu(CpuDevice::default())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_cpu_device_always_succeeds() {
        let dev = resolve_compute_device(InferenceDevice::Cpu);
        assert!(matches!(dev, ResolvedComputeDevice::Cpu(_)));
    }

    #[test]
    fn test_resolve_auto_device_never_panics() {
        let dev = resolve_compute_device(InferenceDevice::Auto);
        assert!(matches!(
            dev,
            ResolvedComputeDevice::Gpu(_) | ResolvedComputeDevice::Cpu(_)
        ));
    }
}
