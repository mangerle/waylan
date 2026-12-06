pub mod bigram;
#[cfg(any(feature = "dict-builder", test))]
pub mod builder;
pub(crate) mod compact_key_encoder;
pub(crate) mod compact_writer;
pub mod custom_phrase;
pub mod dat;
pub(crate) mod dat_builder;
pub mod decoder;
pub mod engine;
pub mod entity;
pub mod error;
mod fs_guard;
pub mod pipeline;
pub use waylan_opencc as opencc;
pub mod syllables;
pub mod table;
pub mod types;
pub mod user_adaptive;
pub mod vocab;

pub use bigram::CompactMmapBigram;
pub use custom_phrase::{
    AuxiliaryDict, EnglishSuggestionManager, PhraseMacroExpander, SymbolSuggestionManager,
    load_auxiliary_managers_from_paths,
};
pub use decoder::ScoringWeights;
pub use engine::{AlgoEngine, CandidateExtensionProvider, ExtensionContext, SpecialModeDispatcher};
pub use entity::EntityProtectionManager;
pub use table::{
    CompactMmapLexicon, LENGTH_BOOST_MULTIPLIER, LexiconTable, calculate_length_boost,
    extract_raw_score,
};
pub use types::{AlgoCandidate, AlgoConfig, CandidateTier, DomainWeights};
pub use user_adaptive::{UserAdaptiveModel, UserAdaptiveWal};
pub use vocab::Vocabulary;
pub use waylan_opencc::OpenCcDict;
