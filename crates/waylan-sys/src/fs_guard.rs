//! 本地文件读取前的体积安全守卫
//!
//! # 设计原理
//! - **实现初衷**：词库与配置加载路径常需将文件读入内存解析，若文件损坏或异常膨胀，
//!   直接全量读取会引发 OOM 或主线程长停顿；将体积校验下沉至平台基础库 `waylan-sys`，
//!   消除 `waylan-dict` 与 `waylan-opencc` 之间的重复实现。
//! - **核心优势**：在读取前通过 `metadata` 将未知体量收敛为已知有界，统一错误语义与单元测试。
//! - **代价与局限**：`metadata` 与实际打开读取之间存在极短 TOCTOU 窗口，仅适用于静态数据文件。

use std::path::{Path, PathBuf};

use thiserror::Error;

/// 文件体积安全守卫强类型错误
#[derive(Debug, Error)]
pub enum FileSizeGuardError {
    /// 读取文件元数据失败
    #[error("读取文件元数据失败，路径: {path}，原因: {source}")]
    MetadataIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// 文件体积超过安全上限
    #[error(
        "文件体积超过安全上限，路径: {path}，实际字节: {actual_bytes}，上限字节: {limit_bytes}"
    )]
    FileTooLarge {
        path: PathBuf,
        actual_bytes: u64,
        limit_bytes: u64,
    },
}

/// 校验文件体积是否处于安全上限内
///
/// # Errors
/// 当无法读取文件元数据时返回 [`FileSizeGuardError::MetadataIo`]，
/// 当文件体积超过 `limit_bytes` 时返回 [`FileSizeGuardError::FileTooLarge`]。
pub fn ensure_file_within_limit(path: &Path, limit_bytes: u64) -> Result<(), FileSizeGuardError> {
    let actual_bytes = path.metadata().map(|meta| meta.len()).map_err(|source| {
        FileSizeGuardError::MetadataIo {
            path: PathBuf::from(path),
            source,
        }
    })?;

    if actual_bytes > limit_bytes {
        return Err(FileSizeGuardError::FileTooLarge {
            path: PathBuf::from(path),
            actual_bytes,
            limit_bytes,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rejects_file_over_limit() {
        let dir = tempfile::tempdir().expect("创建临时测试目录失败");
        let file = dir.path().join("oversize.bin");
        std::fs::write(&file, vec![0u8; 128]).expect("写入测试文件失败");

        let err = ensure_file_within_limit(&file, 64).expect_err("超限文件必须被拒绝");
        assert!(matches!(
            err,
            FileSizeGuardError::FileTooLarge {
                actual_bytes: 128,
                limit_bytes: 64,
                ..
            }
        ));
        assert!(err.to_string().contains("文件体积超过安全上限"));

        ensure_file_within_limit(&file, 1024).expect("未超限文件必须放行");
    }

    #[test]
    fn test_missing_file_returns_io_error() {
        let missing = Path::new("/nonexistent/waylan_fs_guard_missing.bin");
        let err = ensure_file_within_limit(missing, 1024).expect_err("缺失文件必须报错");
        assert!(matches!(err, FileSizeGuardError::MetadataIo { .. }));
    }
}
