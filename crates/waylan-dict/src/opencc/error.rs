//! 简繁转换库领域错误定义

use std::path::PathBuf;
use thiserror::Error;
use waylan_sys::FileSizeGuardError;

/// 简繁转换词库加载、解析与持久化错误
#[derive(Debug, Error)]
pub enum OpenCcError {
    /// 词库文件访问或 I/O 错误
    #[error("简繁词库文件访问失败，路径: {path}，原因: {source}")]
    DictionaryIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// 词库文件体积超出安全读取上限
    #[error(
        "简繁词库文件体积超过安全上限，路径: {path}，实际字节: {actual_bytes}，上限字节: {limit_bytes}"
    )]
    FileTooLarge {
        path: PathBuf,
        actual_bytes: u64,
        limit_bytes: u64,
    },

    /// 二进制词库反序列化解析失败
    #[error("简繁二进制词库反序列化失败，路径: {path}，原因: {reason}")]
    DeserializeFailed { path: PathBuf, reason: String },
}

impl OpenCcError {
    /// 构造二进制反序列化失败领域错误
    pub fn deserialize_failed(path: impl Into<PathBuf>, reason: impl Into<String>) -> Self {
        Self::DeserializeFailed {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

impl From<FileSizeGuardError> for OpenCcError {
    fn from(err: FileSizeGuardError) -> Self {
        match err {
            FileSizeGuardError::MetadataIo { path, source } => Self::DictionaryIo { path, source },
            FileSizeGuardError::FileTooLarge {
                path,
                actual_bytes,
                limit_bytes,
            } => Self::FileTooLarge {
                path,
                actual_bytes,
                limit_bytes,
            },
        }
    }
}
