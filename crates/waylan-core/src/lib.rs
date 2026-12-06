//! 微澜 (WayLan) 核心数据类型、输入法状态与纯领域模型

pub mod candidate;
pub mod input;
pub mod state;
pub mod text;

pub use candidate::{
    CIRCLED_NUMBERS, Candidate, CandidateBoxState, CandidateBoxView, CandidateExpansion,
    CandidateIndexStyle, CandidateTier, CandidateViewMode, InputMode, TextAction, VoiceBoxState,
    VoiceVisualEffect, format_candidate_display, format_candidate_index,
};
pub use input::*;
pub use state::{GnomeExtensionIntent, InputStateSnapshot, SharedInputFlags};
pub use text::pangu::{
    DigitCjkSpacing, PanguSpacing, apply_pangu_spacing, apply_pangu_spacing_with_policy,
    should_insert_pangu_space, should_insert_pangu_space_with_policy,
};
pub use text::{
    FuzzyPinyinRules, TypoCorrectionRules, is_cjk_character, to_full_width_char,
    to_full_width_string,
};
