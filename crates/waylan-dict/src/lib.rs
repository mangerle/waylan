//! 微澜词典存储、零拷贝检索索引与用户自适应持久化库

pub mod bigram;
#[cfg(any(feature = "dict-builder", test))]
pub mod builder;
pub mod compact_key_encoder;
pub mod compact_writer;
pub mod custom_phrase;
pub mod dat;
pub mod dat_builder;
pub mod error;
pub mod opencc;
pub mod syllables;
pub mod table;
pub mod user_adaptive;
pub mod vocab;

pub use bigram::CompactMmapBigram;
pub use custom_phrase::{
    AuxiliaryDict, EnglishSuggestionManager, PhraseMacroExpander, SymbolSuggestionManager,
    load_auxiliary_managers_from_paths,
};
pub use error::DictError;
pub use opencc::{OPENCC_DICT_MAGIC, OpenCcDict, OpenCcDictBuilder, OpenCcError};
pub use table::{
    CompactMmapLexicon, LENGTH_BOOST_MULTIPLIER, LexiconTable, calculate_length_boost,
    extract_raw_score,
};
pub use user_adaptive::{UserAdaptiveModel, UserAdaptiveWal};
pub use vocab::Vocabulary;

use serde::{Deserialize, Serialize};

/// 外部词库导入条目数据契约 (文本, 拼音序列, 基础频次权重)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedDictEntry {
    /// 词条文本内容
    pub text: String,
    /// 拼音序列（如 `"ni'hao"`）
    pub pinyin: String,
    /// 基础频次权重
    pub weight: u32,
}
