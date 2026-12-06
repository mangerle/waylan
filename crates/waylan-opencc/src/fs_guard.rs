//! 简繁词库文件读取前的体积安全守卫

use std::path::{Path, PathBuf};

use crate::error::OpenCcError;

/// 校验文件体积是否处于安全上限内，超限返回 [`OpenCcError::FileTooLarge`]
pub(crate) fn ensure_within_limit(path: &Path, limit_bytes: u64) -> Result<(), OpenCcError> {
    let actual_bytes =
        path.metadata()
            .map(|meta| meta.len())
            .map_err(|e| OpenCcError::DictionaryIo {
                path: PathBuf::from(path),
                source: e,
            })?;

    if actual_bytes > limit_bytes {
        return Err(OpenCcError::FileTooLarge {
            path: PathBuf::from(path),
            actual_bytes,
            limit_bytes,
        });
    }
    Ok(())
}
