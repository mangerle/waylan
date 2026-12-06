//! `burn-store` 模型权重加载、键名重映射与 `.bpk` (Burnpack) 缓存管理

use std::path::{Path, PathBuf};

pub use burn_store::{BurnpackStore, KeyRemapper, ModuleSnapshot, SafetensorsStore};
use burn_store::{ModuleAdapter, PyTorchToBurnAdapter};
use log::{info, warn};

use crate::error::VoiceError;

/// 根据 `.safetensors` 路径推导同目录下对应的 `.bpk` (Burnpack) 缓存文件路径
pub fn resolve_burnpack_cache_path(safetensors_path: &Path) -> PathBuf {
    safetensors_path.with_extension("bpk")
}

/// 优先从 `.bpk` 缓存加载权重，若缓存不存在则从 `.safetensors` 加载并按需写出 `.bpk` 缓存
///
/// # 设计原理
/// - **实现初衷**：`.safetensors` 初次加载可能涉及正则键名映射与 PyTorch 权重转置，
///   缓存为 `.bpk`（256 字节对齐二进制）后可在下次冷启动时直接内存映射加载。
/// - **核心优势**：同时兼容直接分发 `.bpk` 或 `.safetensors` 模型文件。
/// - **代价与局限**：写出 `.bpk` 缓存需要目标模型目录具备可写权限；若无写权限（如 `/usr/share` 只读目录），
///   会记录警告日志并忽略缓存写出，不影响正常加载。
///
/// # Errors
/// 当权重文件不存在或加载失败时返回 `VoiceError::RecognizerUnavailable`。
pub fn load_weights_with_cache<B, M, F>(
    module: &mut M,
    model_path: &Path,
    configure_safetensors: F,
) -> Result<(), VoiceError>
where
    B: burn::tensor::backend::Backend,
    M: ModuleSnapshot<B>,
    F: FnOnce(SafetensorsStore) -> SafetensorsStore,
{
    let bpk_path = if model_path.extension().and_then(|e| e.to_str()) == Some("bpk") {
        model_path.to_path_buf()
    } else {
        resolve_burnpack_cache_path(model_path)
    };

    if bpk_path.is_file() {
        let mut store = BurnpackStore::from_file(&bpk_path);
        match module.load_from(&mut store) {
            Ok(res) if res.errors.is_empty() => {
                info!("[权重加载] 已从 Burnpack 缓存加载模型: {:?}", bpk_path);
                return Ok(());
            }
            Ok(res) => {
                warn!(
                    "[权重加载] Burnpack 缓存加载存在异常 ({} 处)，回退读取原始权重: {:?}",
                    res.errors.len(),
                    model_path
                );
            }
            Err(e) => {
                warn!(
                    "[权重加载] 读取 Burnpack 缓存失败 ({})，回退读取原始权重: {:?}",
                    e, model_path
                );
            }
        }
    }

    if !model_path.is_file() {
        return Err(VoiceError::RecognizerUnavailable {
            reason: format!("模型权重文件不存在: {}", model_path.display()),
        });
    }

    let raw_store = SafetensorsStore::from_file(model_path)
        .with_from_adapter(PyTorchToBurnAdapter)
        .allow_partial(false);
    let mut store = configure_safetensors(raw_store);
    let apply_res =
        module
            .load_from(&mut store)
            .map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!(
                    "加载 safetensors 权重失败 ({}): {}",
                    model_path.display(),
                    e
                ),
            })?;

    if !apply_res.errors.is_empty() || !apply_res.missing.is_empty() {
        return Err(VoiceError::RecognizerUnavailable {
            reason: format!(
                "模型权重与网络结构不匹配 ({}): missing={}, errors={}",
                model_path.display(),
                apply_res.missing.len(),
                apply_res.errors.len()
            ),
        });
    }

    info!(
        "[权重加载] 已成功加载 safetensors 权重: {:?} (已加载 {} 个张量)",
        model_path,
        apply_res.applied.len()
    );

    // 尝试写入 .bpk 缓存（只读系统目录失败时仅记告警，不影响运行）
    if model_path.extension().and_then(|e| e.to_str()) == Some("safetensors") {
        let mut cache_store = BurnpackStore::from_file(&bpk_path);
        if let Err(e) = module.save_into(&mut cache_store) {
            warn!(
                "[权重加载] 写入 Burnpack 缓存失败（目录可能只读）({:?}): {}",
                bpk_path, e
            );
        } else {
            info!(
                "[权重加载] 已生成 Burnpack 缓存以加速后续冷启动: {:?}",
                bpk_path
            );
        }
    }

    Ok(())
}

/// 辅助构造使用指定适配器与正则键名映射的 `SafetensorsStore`
pub fn safetensors_store_with_adapter<A: ModuleAdapter + 'static>(
    path: &Path,
    adapter: A,
) -> SafetensorsStore {
    SafetensorsStore::from_file(path).with_from_adapter(adapter)
}
