//! 打字时实时 Emoji 推荐引擎
//!
//! # 设计原理
//! - **实现初衷**：当用户输入包含情绪、动作或常用物品词句时，自动推荐匹配的 Emoji。
//! - **核心优势**：完全数据驱动，直接复用 `aux.dict.bin` 加载的 `SymbolSuggestionManager`
//!   全量表情倒排索引，不在源码中硬编码重复的 Emoji 词表。

use crate::custom_phrase::SymbolSuggestionManager;
use crate::types::{AlgoCandidate, CandidateTier};

/// 根据当前前两位候选拼音与原始输入从外部辅助词库检索最匹配的实时推荐 Emoji 候选
///
/// 命中后返回一个 `consumed_len == raw_input.len()` 的候选，若现有候选中已包含该表情则返回 `None`。
pub(crate) fn suggest_emoji_candidate(
    raw_input: &str,
    candidates: &[AlgoCandidate],
) -> Option<AlgoCandidate> {
    let sym_mgr = SymbolSuggestionManager::active_or_default();
    let emoji = candidates
        .iter()
        .take(2)
        .find_map(|c| sym_mgr.lookup_emoji(&c.pinyin))
        .or_else(|| sym_mgr.lookup_emoji(raw_input))?;

    if candidates.iter().any(|c| c.text == emoji) {
        return None;
    }

    let mut cand =
        AlgoCandidate::new(emoji, raw_input, 1).with_tier(CandidateTier::SentenceViterbi);
    cand.consumed_len = Some(raw_input.len());
    Some(cand)
}
