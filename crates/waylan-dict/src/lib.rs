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
pub mod fs_guard;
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
pub use table::{
    CompactMmapLexicon, LENGTH_BOOST_MULTIPLIER, LexiconTable, calculate_length_boost,
    extract_raw_score,
};
pub use user_adaptive::{UserAdaptiveModel, UserAdaptiveWal};
pub use vocab::Vocabulary;
