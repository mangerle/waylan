//! 简繁转换与正向最大匹配消歧模块
//!
//! # 设计原理
//! - **实现初衷**：将构建期动态词表 (`OpenCcDictBuilder`) 与只读运行时紧凑词典 (`OpenCcDict`) 彻底分离，
//!   移除不可变全局 `OnceLock` 单例与硬编码相对路径，使简繁词典可随配置热重载安全替换。
//! - **核心优势**：运行时 `OpenCcDict` 仅保留 `CompactPhraseTable` 单一紧凑存储形态，
//!   消除 `Option<CompactPhraseTable>` + `HashMap` 双重查询分支与额外堆内存开销。

pub mod compact;
mod converter;
pub mod error;
mod storage;
pub mod tsv;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use log::info;

pub use compact::CompactPhraseTable;
pub use error::OpenCcError;
pub use tsv::OpenCcTsvParser;

/// 简繁转换二进制词库魔数标识（16 字节）
pub const OPENCC_DICT_MAGIC: &[u8; 16] = b"WAYLAN_OPENCC001";

/// 只读空简繁词典静态哨兵（仅在未挂载外部词典时作零分配空回退）
static EMPTY_OPENCC_DICT: OnceLock<OpenCcDict> = OnceLock::new();

/// 简繁词典构建器（仅用于 TSV 解析、离线编译或单元测试构造）
#[derive(Debug, Clone, Default)]
pub struct OpenCcDictBuilder {
    /// 简化字单字 -> 繁体字序列
    pub chars: HashMap<char, Vec<char>>,
    /// 简体短语 -> 繁体短语映射表
    pub phrases: HashMap<String, String>,
    /// 短语首字 -> 以该字开头的最长短语字符数
    pub first_char_max_len: HashMap<char, usize>,
}

impl OpenCcDictBuilder {
    /// 创建空的简繁词典构建器
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入一条单字简繁映射
    pub fn insert_char_mapping(&mut self, simp: char, trads: Vec<char>) {
        if !trads.is_empty() {
            self.chars.insert(simp, trads);
        }
    }

    /// 插入一条短语简繁映射并更新首字最大词长索引
    pub fn insert_phrase_mapping(&mut self, simp: String, trad: String) {
        let mut char_iter = simp.chars();
        if let Some(first_ch) = char_iter.next() {
            let char_len = 1 + char_iter.count();
            if char_len >= 2 {
                let entry = self.first_char_max_len.entry(first_ch).or_insert(0);
                if char_len > *entry {
                    *entry = char_len;
                }
                self.phrases.insert(simp, trad);
            }
        }
    }

    /// 冻结构建为只读紧凑运行时词典 [`OpenCcDict`]
    pub fn build(self) -> OpenCcDict {
        let compact_phrases = storage::build_compact_phrase_table(&self.phrases);
        OpenCcDict {
            chars: self.chars,
            compact_phrases,
            first_char_max_len: self.first_char_max_len,
        }
    }
}

/// 只读紧凑简繁转换词典（运行时单态存储，通过二分查找实现零堆分配极速查询）
#[derive(Debug, Clone, Default)]
pub struct OpenCcDict {
    /// 简化字单字 -> 繁体字序列（首元素为默认首选繁体字，后续元素为一简多繁备选字）
    pub chars: HashMap<char, Vec<char>>,
    /// 紧凑有序短语表（提供零堆分配二分检索）
    pub compact_phrases: CompactPhraseTable,
    /// 短语首字 -> 以该字开头的最长短语字符数（用于加速 FMM 剪枝）
    pub first_char_max_len: HashMap<char, usize>,
}

impl OpenCcDict {
    /// 创建空的只读简繁转换词典
    pub fn new() -> Self {
        Self::default()
    }

    /// 获取静态空词典只读引用（用于未注入词典时的安全空降级）
    #[inline]
    pub fn empty_ref() -> &'static Self {
        EMPTY_OPENCC_DICT.get_or_init(Self::new)
    }

    /// 获取短语总条目数
    #[inline]
    pub fn phrases_len(&self) -> usize {
        self.compact_phrases.len()
    }

    /// 基于紧凑有序字节表执行零堆分配二分检索
    #[inline]
    pub fn lookup_phrase(&self, simp: &str) -> Option<&str> {
        self.compact_phrases.lookup(simp)
    }

    /// 从显式传入的二进制词典候选路径列表加载简繁词典，均未命中时降级为空词典
    pub fn load_from_search_paths(bin_candidates: &[PathBuf]) -> Self {
        for path in bin_candidates {
            if path.exists()
                && let Ok(dict) = Self::load_from_file(path)
            {
                info!(
                    "[简繁词库] 成功载入二进制简繁转换词库: {:?} (单字映射: {} 个, 消歧短语: {} 组)",
                    path,
                    dict.chars.len(),
                    dict.phrases_len()
                );
                return dict;
            }
        }

        info!("[简繁词库] 候选路径中未检测到简繁二进制词库，降级为空简繁字典。");
        Self::new()
    }

    /// 从 OpenCC 标准 TSV 文本文件解析构建只读紧凑词典
    ///
    /// # Errors
    /// 当文件不存在、体积超限或读取失败时返回 [`OpenCcError`]。
    #[inline]
    pub fn from_tsv_files(
        chars_path: impl AsRef<Path>,
        phrases_path: impl AsRef<Path>,
    ) -> Result<Self, OpenCcError> {
        tsv::OpenCcTsvParser::from_tsv_files(chars_path, phrases_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_opencc_empty_and_manual_insert_conversion() {
        let mut builder = OpenCcDictBuilder::new();
        builder.insert_char_mapping('发', vec!['發', '髮']);
        builder.insert_phrase_mapping("发展".to_string(), "發展".to_string());
        let dict = builder.build();
        let converted = dict.convert_text("发展");
        assert_eq!(converted, "發展");
    }
}
