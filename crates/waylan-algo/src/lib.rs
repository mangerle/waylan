pub mod decoder;
pub mod engine;
pub mod entity;
pub mod error;
pub mod pipeline;
pub mod ranking_weights;
pub mod types;

#[cfg(feature = "dict-builder")]
pub use waylan_dict::builder;
pub use waylan_dict::{
    bigram, compact_key_encoder, compact_writer, custom_phrase, dat, dat_builder, syllables, table,
    user_adaptive, vocab,
};
pub use waylan_opencc as opencc;

pub use decoder::ScoringWeights;
pub use engine::{AlgoEngine, CandidateExtensionProvider, ExtensionContext, SpecialModeDispatcher};
pub use entity::EntityProtectionManager;
pub use ranking_weights::{
    DecoderWeights, PipelineWeights, RankingWeightsProfile, RecallWeights, RerankWeights,
};
pub use types::{AlgoCandidate, AlgoConfig, CandidateTier, DomainWeights};
pub use waylan_dict::{
    AuxiliaryDict, CompactMmapBigram, CompactMmapLexicon, DictError, EnglishSuggestionManager,
    LENGTH_BOOST_MULTIPLIER, LexiconTable, PhraseMacroExpander, SymbolSuggestionManager,
    UserAdaptiveModel, UserAdaptiveWal, Vocabulary, calculate_length_boost, extract_raw_score,
    load_auxiliary_managers_from_paths,
};
pub use waylan_opencc::{OpenCcDict, OpenCcError};
