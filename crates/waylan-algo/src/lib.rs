pub mod decoder;
pub mod engine;
pub mod entity;
pub mod error;
pub mod pipeline;
pub mod ranking_weights;
pub mod types;

// 仅在包内复用底层词典与简繁模块别名，严禁向外部透传底层存储实现
pub(crate) use waylan_dict::{bigram, custom_phrase, dat, syllables, table, user_adaptive};
pub(crate) use waylan_opencc as opencc;

pub use decoder::ScoringWeights;
pub use engine::{AlgoEngine, CandidateExtensionProvider, ExtensionContext, SpecialModeDispatcher};
pub use entity::EntityProtectionManager;
pub use ranking_weights::{
    DecoderWeights, PipelineWeights, RankingWeightsProfile, RecallWeights, RerankWeights,
};
pub use types::{AlgoCandidate, AlgoConfig, CandidateTier, DomainWeights};
