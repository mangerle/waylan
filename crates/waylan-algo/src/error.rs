use std::path::PathBuf;
use thiserror::Error;

/// 微澜算法库领域强类型错误定义
///
/// # 设计原理
/// - **实现初衷**：根据 AGENTS.md 规范，底层算法库必须使用 `thiserror` 定义强类型、语义详尽的领域错误，
///   严禁抛出无类型的通用字符串或泄漏不稳定的底层第三方错误。
/// - **核心优势**：调用方可针对具体错误变体进行模式匹配，且所有错误变体均包含动态上下文定位参数。
/// - **代价与局限**：跨模块传递时需显式进行错误变体转换，较通用动态错误稍增类型声明成本。
#[derive(Debug, Error)]
pub enum AlgoError {
    /// 词库文件访问或 I/O 错误
    #[error("词库文件访问失败，路径: {path}，原因: {source}")]
    DictionaryIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// 词库文件体积超出安全读取上限
    #[error(
        "词库文件体积超过安全上限，路径: {path}，实际字节: {actual_bytes}，上限字节: {limit_bytes}"
    )]
    FileTooLarge {
        path: PathBuf,
        actual_bytes: u64,
        limit_bytes: u64,
    },

    /// 二进制反序列化解析错误
    #[error("二进制词库反序列化解析失败，路径: {path}，原因: {reason}")]
    DeserializeFailed { path: PathBuf, reason: String },

    /// 用户词典持久化失败
    #[error("用户词典持久化失败，路径: {path}，原因: {source}")]
    UserDictPersistFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// 状态机非法操作（如光标越界）
    #[error("状态机操作越界或非法，当前长度: {current_len}，目标位置: {target_pos}")]
    InvalidCursorPosition {
        current_len: usize,
        target_pos: usize,
    },
}

impl AlgoError {
    /// 构造二进制反序列化解析失败领域错误
    pub fn deserialize_failed(path: impl Into<PathBuf>, reason: impl Into<String>) -> Self {
        Self::DeserializeFailed {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

impl From<waylan_opencc::OpenCcError> for AlgoError {
    fn from(err: waylan_opencc::OpenCcError) -> Self {
        match err {
            waylan_opencc::OpenCcError::DictionaryIo { path, source } => {
                Self::DictionaryIo { path, source }
            }
            waylan_opencc::OpenCcError::FileTooLarge {
                path,
                actual_bytes,
                limit_bytes,
            } => Self::FileTooLarge {
                path,
                actual_bytes,
                limit_bytes,
            },
            waylan_opencc::OpenCcError::DeserializeFailed { path, reason } => {
                Self::DeserializeFailed { path, reason }
            }
        }
    }
}

impl From<waylan_dict::DictError> for AlgoError {
    fn from(err: waylan_dict::DictError) -> Self {
        match err {
            waylan_dict::DictError::DictionaryIo { path, source } => {
                Self::DictionaryIo { path, source }
            }
            waylan_dict::DictError::FileTooLarge {
                path,
                actual_bytes,
                limit_bytes,
            } => Self::FileTooLarge {
                path,
                actual_bytes,
                limit_bytes,
            },
            waylan_dict::DictError::DeserializeFailed { path, reason } => {
                Self::DeserializeFailed { path, reason }
            }
            waylan_dict::DictError::UserDictPersistFailed { path, source } => {
                Self::UserDictPersistFailed { path, source }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let cursor_err = AlgoError::InvalidCursorPosition {
            current_len: 5,
            target_pos: 10,
        };
        assert!(cursor_err.to_string().contains("状态机操作越界"));

        let de_err = AlgoError::deserialize_failed("dict.bin", "校验和损坏");
        assert!(de_err.to_string().contains("校验和损坏"));
    }
}
