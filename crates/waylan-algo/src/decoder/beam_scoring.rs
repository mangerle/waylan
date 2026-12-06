//! 束搜索解码评分、边转移惩罚与束槽剪枝模块

use super::beam_types::BeamState;
use super::matcher::PhraseMatch;
use super::weights::ScoringWeights;
use crate::ranking_weights::DecoderWeights;

/// 候选保留判定参数对象
pub(super) struct RetainMatchCheck {
    pub(super) freq: u32,
    pub(super) syllable_count: usize,
    pub(super) char_len: usize,
    pub(super) is_exact_whole_query: bool,
    pub(super) has_common_char_at_end: bool,
    pub(super) has_common_phrase_at_end: bool,
}

/// 统一的生僻单字与低频多字词过滤判定（供全量与轻量匹配两条路径复用）
#[inline]
pub(super) fn should_retain_match(check: RetainMatchCheck) -> bool {
    if check.is_exact_whole_query {
        return true;
    }
    if check.syllable_count == 1 && check.freq < 10 && check.char_len == 1 {
        return !check.has_common_char_at_end;
    }
    if check.syllable_count >= 2 && check.freq < 30 {
        if check.freq <= 5 {
            return false;
        }
        return !check.has_common_phrase_at_end;
    }
    true
}

/// 按局部得分对起始位置候选边排序并截取 Top-48（生僻字过滤已在 `DatPhraseMatcher` 阶段完成）
pub(super) fn rank_and_truncate_matches(matches: &mut Vec<PhraseMatch>, weights: &DecoderWeights) {
    matches.sort_by_key(|m| std::cmp::Reverse(score_phrase_match_with_decoder(m, weights)));
    matches.truncate(48);
}

/// 束槽剪枝上下文参数对象
pub(super) struct BeamPruneContext<'a> {
    pub(super) beam_width: usize,
    pub(super) spans_by_pos: &'a [Vec<PhraseMatch>],
    pub(super) seed_word: &'a str,
    pub(super) scratch: &'a mut super::beam_types::BeamPruneScratch,
}

/// 按 `(末词哈希与长度, 容错次数)` 去重并结合 `head2_hash`/`prev2_hash` 多尺度配额剪枝，
/// 使用 `BeamPruneScratch` 在位置间复用缓冲区以实现逐位置单次 `O(K)` 零分配去重。
pub(super) fn prune_beam_slot_with_scratch(
    slot: &mut Vec<BeamState>,
    ctx: &mut BeamPruneContext<'_>,
) {
    let beam_width = ctx.beam_width;
    let spans_by_pos = ctx.spans_by_pos;
    let seed_word = ctx.seed_word;
    let scratch = &mut *ctx.scratch;
    if slot.len() <= 1 {
        return;
    }
    slot.sort_unstable_by_key(|a| std::cmp::Reverse(a.score));

    let head2_quota = (beam_width / 2).max(4);
    let prev2_quota = 3usize;
    let seed_hash = fnv1a_word_hash(seed_word);
    scratch.prepare(slot.len());
    let mut write_idx = 0usize;

    for read_idx in 0..slot.len() {
        let state = &slot[read_idx];
        let (word_hash, word_len) = match state.last_word_ref {
            Some((p, idx)) => (state.prev1_hash, spans_by_pos[p][idx].word.len()),
            None => (seed_hash, seed_word.len()),
        };
        if !scratch
            .seen_keys
            .insert((word_hash, word_len, state.typo_count))
        {
            continue;
        }
        let h2_cnt = scratch
            .head2_counts
            .get(&state.head2_hash)
            .copied()
            .unwrap_or(0);
        let p2_cnt = scratch
            .prev2_counts
            .get(&state.prev2_hash)
            .copied()
            .unwrap_or(0);
        if state.word_count >= 2 && (h2_cnt >= head2_quota || p2_cnt >= prev2_quota) {
            scratch.overflow.push(read_idx);
            continue;
        }
        *scratch.head2_counts.entry(state.head2_hash).or_insert(0) += 1;
        *scratch.prev2_counts.entry(state.prev2_hash).or_insert(0) += 1;
        scratch.kept[read_idx] = 1;
        write_idx += 1;
        if write_idx >= beam_width {
            break;
        }
    }

    if write_idx < beam_width {
        for &idx in &scratch.overflow {
            scratch.kept[idx] = 1;
            write_idx += 1;
            if write_idx >= beam_width {
                break;
            }
        }
    }

    let mut dst = 0usize;
    for (src, &is_kept) in scratch.kept.iter().enumerate() {
        if is_kept != 0 {
            if dst != src {
                slot.swap(dst, src);
            }
            dst += 1;
        }
    }
    slot.truncate(dst);
}

/// 原始轻量词匹配打分参数（用于延迟物化前排序截断）
#[derive(Debug, Clone, Copy)]
pub(super) struct RawScoreParams {
    pub freq: u32,
    pub char_len: usize,
    pub edge_cost: u32,
    pub typo_count: u8,
    pub has_initial: bool,
    pub has_partial_tail: bool,
}

/// 边惩罚计算输入参数
struct EdgePenaltyInput {
    edge_cost: u32,
    typo_count: u8,
    has_initial: bool,
    has_partial_tail: bool,
}

/// 根据边代价与路径标记统一计算惩罚分（消除原始打分与束边打分重复）
#[inline]
fn compute_penalty_from_parts(input: EdgePenaltyInput, weights: &DecoderWeights) -> i64 {
    let mut penalty = (input.edge_cost as i64).saturating_mul(weights.typo_cost_penalty as i64);
    if input.typo_count > 0 {
        penalty = penalty.saturating_add((input.typo_count as i64) * weights.typo_base_penalty);
    }
    if input.typo_count >= 2 {
        penalty =
            penalty.saturating_add((input.typo_count as i64 - 1) * weights.multi_typo_penalty);
    }
    if input.has_initial {
        penalty = penalty.saturating_add(weights.initial_mix_penalty);
    }
    if input.has_partial_tail {
        penalty = penalty.saturating_add(
            (weights.partial_extension_penalty as i64) * 100 + weights.partial_tail_base_penalty,
        );
    }
    if input.typo_count > 0 && input.has_initial {
        penalty = penalty.saturating_add(weights.typo_initial_compound_penalty);
    }
    penalty
}

/// 在延迟物化前基于纯数值元数据计算词组匹配排序分
#[inline]
pub(super) fn compute_raw_match_score(params: RawScoreParams, weights: &DecoderWeights) -> i64 {
    let length_bonus = (params.char_len as i64 - 1).saturating_mul(weights.length_bonus_per_char);
    let penalty = compute_penalty_from_parts(
        EdgePenaltyInput {
            edge_cost: params.edge_cost,
            typo_count: params.typo_count,
            has_initial: params.has_initial,
            has_partial_tail: params.has_partial_tail,
        },
        weights,
    );
    unigram_log_score_with_scale(params.freq, weights.unigram_log_scale) + length_bonus - penalty
}

/// 计算单条词边的基础转移代价（纠错/混简拼/半成品惩罚）
#[inline]
pub(super) fn compute_edge_penalty(pm: &PhraseMatch, weights: &DecoderWeights) -> i64 {
    compute_penalty_from_parts(
        EdgePenaltyInput {
            edge_cost: pm.edge_cost,
            typo_count: pm.typo_count,
            has_initial: pm.has_initial,
            has_partial_tail: pm.has_partial_tail,
        },
        weights,
    )
}

/// 使用完整解码权重评估单条整词匹配的综合排序分
#[inline]
pub(super) fn score_phrase_match_with_decoder(pm: &PhraseMatch, weights: &DecoderWeights) -> i64 {
    let char_len = pm.word_char_len as i64;
    let length_bonus = (char_len - 1).saturating_mul(weights.length_bonus_per_char);
    unigram_log_score_with_scale(pm.freq, weights.unigram_log_scale) + length_bonus
        - compute_edge_penalty(pm, weights)
}

/// 评估单条整词匹配的综合排序分（用于单位置候选排序与整词排序）
#[inline]
pub fn score_phrase_match(pm: &PhraseMatch, weights: &ScoringWeights) -> i64 {
    let mut decoder_weights = DecoderWeights::default();
    decoder_weights.apply_scoring_weights(weights);
    score_phrase_match_with_decoder(pm, &decoder_weights)
}

/// 按指定缩放倍率将原始静态词频转换为与二元转移矩阵同量纲的对数似然得分
#[inline]
pub fn unigram_log_score_with_scale(raw_score: u32, scale: f64) -> i64 {
    ((raw_score as f64 + 1.0).ln() * scale) as i64
}

/// 将原始静态词频转换为与二元转移矩阵同量纲的对数似然得分
#[inline]
pub fn unigram_log_score(raw_score: u32) -> i64 {
    unigram_log_score_with_scale(raw_score, 1_200.0)
}

/// 按指定正数偏移将束搜索路径累计对数似然安全映射为正整数候选分
#[inline]
pub fn to_positive_score_with_offset(total_score: i64, positive_offset: i64) -> u32 {
    let shifted = total_score.saturating_add(positive_offset);
    if shifted <= 1 {
        1
    } else {
        shifted.min(u32::MAX as i64 - 1_000_000) as u32
    }
}

/// 将束搜索路径累计对数似然安全映射为正整数候选分
#[inline]
pub fn to_positive_score(total_score: i64) -> u32 {
    to_positive_score_with_offset(total_score, 200_000)
}

/// 轻量 FNV-1a 字符串哈希（用于零分配多尺度束多样性剪枝）
#[inline]
pub(super) fn fnv1a_word_hash(word: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in word.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// 合并两个词哈希
#[inline]
pub(super) fn mix_hash(h1: u64, h2: u64) -> u64 {
    h1.rotate_left(17) ^ h2.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}
