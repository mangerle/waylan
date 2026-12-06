//! 束搜索单位置状态扩展与跨边界增量恢复辅助模块
//!
//! # 设计原理
//! - **实现初衷**：将 `PositionalBeamDecoder` 中单位置状态扩展（`expand_position_states`）
//!   以及增量缓存跨边界恢复逻辑（`init_beam_from_cache`）从 `beam.rs` 剥离，控制单文件体量。
//! - **核心优势**：保持 `beam.rs` 聚焦顶层束搜索调度与断链回退策略，扩展评分与转移细节独立内聚。

use super::beam::{BeamWorkspace, InitContext, collect_start_matches};
use super::beam_cache::{IncrementalBeamCache, MAX_PHRASE_SPAN_BYTES, merge_crossing_matches};
use super::beam_english::{AlphaRunPinyinCache, append_english_lexicon_edges};
use super::beam_scoring::{
    compute_edge_penalty, fnv1a_word_hash, mix_hash, rank_and_truncate_matches,
    unigram_log_score_with_scale,
};
use super::beam_types::{ArenaNode, BeamDecodeOptions, BeamState};
use super::language_model::BigramLanguageModel;
use super::matcher::{DatPhraseMatcher, PhraseMatch, RankedMatchParams};
use crate::custom_phrase::EnglishSuggestionManager;
use crate::table::LexiconTable;
use crate::user_adaptive::UserAdaptiveModel;

/// 单位置束搜索状态扩展上下文
pub(super) struct ExpandContext<'a> {
    pub(super) pos: usize,
    pub(super) beam_offset: usize,
    pub(super) raw_input: &'a str,
    pub(super) seed_word: &'a str,
    pub(super) spans_by_pos: &'a [Vec<PhraseMatch>],
    pub(super) table: &'a LexiconTable,
    pub(super) adaptive: Option<&'a UserAdaptiveModel>,
    pub(super) options: &'a BeamDecodeOptions<'a>,
    pub(super) fallback_mode: bool,
    pub(super) node_arena: &'a mut Vec<ArenaNode>,
    pub(super) beam: &'a mut [Vec<BeamState>],
}

fn restore_cached_workspace(
    ctx: &InitContext<'_>,
    c: &mut IncrementalBeamCache,
    freeze_pos: usize,
) -> BeamWorkspace {
    let len = ctx.lattice.len;
    let mut beam = std::mem::take(&mut c.beam_slots);
    for slot in beam.iter_mut().skip(freeze_pos + 1) {
        slot.clear();
    }
    if beam.len() < len + 1 {
        beam.resize_with(len + 1, Vec::new);
    } else {
        beam.truncate(len + 1);
    }

    let mut node_arena = std::mem::take(&mut c.node_arena);
    node_arena.truncate(c.arena_len_before_pos[freeze_pos]);
    let mut arena_len_before_pos = vec![0usize; len];
    arena_len_before_pos[..freeze_pos].copy_from_slice(&c.arena_len_before_pos[..freeze_pos]);

    let mut spans_by_pos = std::mem::take(&mut c.spans_by_pos);
    for slot in spans_by_pos.iter_mut().skip(freeze_pos) {
        slot.clear();
    }
    if spans_by_pos.len() < len {
        spans_by_pos.resize_with(len, Vec::new);
    } else {
        spans_by_pos.truncate(len);
    }

    let mut pos_max_reach = vec![0usize; len];
    pos_max_reach[..freeze_pos].copy_from_slice(&c.pos_max_reach[..freeze_pos]);

    BeamWorkspace {
        beam,
        node_arena,
        arena_len_before_pos,
        spans_by_pos,
        pos_max_reach,
        loop_start: freeze_pos,
    }
}

struct BridgeReplayEnv<'a> {
    ctx: &'a InitContext<'a>,
    freeze_pos: usize,
    english_suggester: &'a EnglishSuggestionManager,
    run_cache: &'a AlphaRunPinyinCache,
}

fn replay_bridge_position(
    env: &BridgeReplayEnv<'_>,
    pos: usize,
    ws: &mut BeamWorkspace,
    start_matches: (&mut Vec<PhraseMatch>, &mut Vec<PhraseMatch>),
) {
    let len = env.ctx.lattice.len;
    let (whole_words, prefix_word_matches) = start_matches;
    if ws.beam[pos].is_empty() {
        if pos == env.ctx.start_pos {
            collect_start_matches(
                &ws.spans_by_pos[env.ctx.start_pos],
                len,
                whole_words,
                prefix_word_matches,
                true,
            );
        }
        return;
    }

    let need_probe = ws.pos_max_reach[pos] >= env.freeze_pos
        || env.run_cache.has_crossing_alpha_run(pos, env.freeze_pos);
    if need_probe {
        let (mut fresh, reach) =
            DatPhraseMatcher::match_ranked_from_with_reach(RankedMatchParams {
                lattice: env.ctx.lattice,
                start_pos: pos,
                table: env.ctx.table,
                options: &env.ctx.options.matcher_options,
                weights: &env.ctx.options.decoder_weights,
                keep_start_extras: pos == env.ctx.start_pos,
            });
        ws.pos_max_reach[pos] = reach;
        append_english_lexicon_edges(
            env.ctx.lattice,
            pos,
            env.english_suggester,
            env.run_cache,
            &mut fresh,
        );
        if pos == env.ctx.start_pos {
            collect_start_matches(&fresh, len, whole_words, prefix_word_matches, true);
            rank_and_truncate_matches(&mut fresh, &env.ctx.options.decoder_weights);
        }
        merge_crossing_matches(&mut ws.spans_by_pos[pos], fresh, env.freeze_pos);
    } else if pos == env.ctx.start_pos {
        collect_start_matches(
            &ws.spans_by_pos[env.ctx.start_pos],
            len,
            whole_words,
            prefix_word_matches,
            true,
        );
    }

    // Proposition 1 回放：只要 `spans_by_pos[pos]` 存在跨越 `freeze_pos` 且未超出新串长的出边，
    // 即使本次未重新探测 DAT，也必须将它们重新注入 `beam[freeze_pos + 1..=len]`。
    let has_crossing = ws.spans_by_pos[pos]
        .iter()
        .any(|m| m.end > env.freeze_pos && m.end <= len);
    if !has_crossing {
        return;
    }

    let (left, right) = ws.beam.split_at_mut(pos + 1);
    let mut expand_ctx = ExpandContext {
        pos,
        beam_offset: pos + 1,
        raw_input: &env.ctx.lattice.raw,
        seed_word: env.ctx.seed_word,
        spans_by_pos: &ws.spans_by_pos,
        table: env.ctx.table,
        adaptive: env.ctx.adaptive,
        options: env.ctx.options,
        fallback_mode: false,
        node_arena: &mut ws.node_arena,
        beam: right,
    };
    expand_position_states(&left[pos], &mut expand_ctx, Some(env.freeze_pos));
}

/// 从增量缓存冻结边界恢复束搜索工作区，并补充跨边界匹配边
pub(super) fn init_beam_from_cache(
    ctx: &InitContext<'_>,
    c: &mut IncrementalBeamCache,
    freeze_pos: usize,
    whole_words: &mut Vec<PhraseMatch>,
    prefix_word_matches: &mut Vec<PhraseMatch>,
) -> BeamWorkspace {
    let mut ws = restore_cached_workspace(ctx, c, freeze_pos);
    let default_en;
    let english_suggester = match ctx.options.english_suggester {
        Some(en) => en,
        None => {
            default_en = EnglishSuggestionManager::default_global();
            default_en.as_ref()
        }
    };
    let run_cache = AlphaRunPinyinCache::new(&ctx.lattice.raw);
    let env = BridgeReplayEnv {
        ctx,
        freeze_pos,
        english_suggester,
        run_cache: &run_cache,
    };

    let bridge_start = freeze_pos.saturating_sub(MAX_PHRASE_SPAN_BYTES);
    for pos in bridge_start..freeze_pos {
        replay_bridge_position(&env, pos, &mut ws, (whole_words, prefix_word_matches));
    }

    if ctx.start_pos < bridge_start {
        collect_start_matches(
            &ws.spans_by_pos[ctx.start_pos],
            ctx.lattice.len,
            whole_words,
            prefix_word_matches,
            false,
        );
    }
    ws
}

/// 仅依赖当前匹配边的循环不变量标量包（在扩展当前位置的束状态前一次性预计算）
#[derive(Clone, Copy)]
struct PrecomputedEdge {
    curr_unigram: i64,
    app_boost: i64,
    neg_penalty: i64,
    edge_penalty: i64,
    ctx_extras: i64,
    domain_english_bias: i64,
    word_hash: u64,
}

/// 跨边界复合词命中加分（上文末字 + 首词拼成词表收录双字词）
const CROSS_BOUNDARY_COMPOUND_BOOST: i64 = 6_500;

/// 计算句首跨边界双字复合词加分
#[inline]
fn compute_context_extras(pos: usize, pm: &PhraseMatch, ctx: &ExpandContext<'_>) -> i64 {
    let mut bonus = 0i64;
    if pos == 0
        && let Some(prev_ch) = ctx.seed_word.chars().last()
        && let Some(curr_ch) = pm.word.chars().next()
    {
        let mut buf = [0u8; 8];
        let p_len = prev_ch.encode_utf8(&mut buf).len();
        let c_len = curr_ch.encode_utf8(&mut buf[p_len..]).len();
        if let Ok(compound) = std::str::from_utf8(&buf[..p_len + c_len])
            && ctx.table.get_word_id(compound).is_some()
        {
            bonus += CROSS_BOUNDARY_COMPOUND_BOOST;
        }
    }

    bonus
}

fn compute_transition_score(
    state: &BeamState,
    pm: &PhraseMatch,
    edge: &PrecomputedEdge,
    ctx: &ExpandContext<'_>,
) -> i64 {
    let last_word = match state.last_word_ref {
        Some((p, idx)) => ctx.spans_by_pos[p][idx].word.as_str(),
        None => ctx.seed_word,
    };
    let pos = ctx.pos;
    let char_len = pm.word_char_len as i64;
    let lm_delta = BigramLanguageModel::transition_score_with_weights(
        (last_word, state.last_word_id),
        (&pm.word, pm.word_id, char_len),
        edge.curr_unigram,
        (ctx.table, &ctx.options.decoder_weights),
    );
    let pair_boost = ctx
        .adaptive
        .filter(|_| !last_word.is_empty())
        .map(|a| a.pair_boost_score(last_word, &pm.word, ctx.options.eval_ts))
        .unwrap_or(0);
    let next_typo = state.typo_count.saturating_add(pm.typo_count);
    let next_has_initial = state.has_initial || pm.has_initial;
    // 若路径跨词首次同时出现“纠错 + 简拼”（如 西安+高新），补齐复合惩罚（单边内部已扣过的不再重复扣）
    let compound_typo_initial_penalty = if !(state.typo_count > 0 && state.has_initial)
        && next_typo > 0
        && next_has_initial
        && !(pm.typo_count > 0 && pm.has_initial)
    {
        ctx.options.decoder_weights.typo_initial_compound_penalty
    } else {
        0
    };
    // 若跨词累加首次进入或递增到多次独立纠错（>=2），补齐非线性惩罚（单边内部已扣的差额不重复扣）
    let prev_multi_units = state.typo_count.saturating_sub(1) as i64;
    let edge_multi_units = pm.typo_count.saturating_sub(1) as i64;
    let next_multi_units = next_typo.saturating_sub(1) as i64;
    let delta_multi_units = (next_multi_units - prev_multi_units - edge_multi_units).max(0);
    let multi_typo_penalty = delta_multi_units * ctx.options.decoder_weights.multi_typo_penalty;
    let split_eng_penalty = if state.last_was_english
        && pm.is_english
        && pos > 0
        && ctx.raw_input.as_bytes().get(pos - 1) != Some(&b'\'')
    {
        ctx.options
            .decoder_weights
            .consecutive_english_split_penalty
    } else {
        0
    };

    state.score
        + lm_delta
        + pair_boost
        + edge.app_boost
        + edge.ctx_extras
        + edge.domain_english_bias
        - edge.edge_penalty
        - compound_typo_initial_penalty
        - multi_typo_penalty
        - split_eng_penalty
        - edge.neg_penalty
}

fn compute_adaptive_neg_penalty(
    ctx: &ExpandContext<'_>,
    pos: usize,
    next_pos: usize,
    pm: &PhraseMatch,
) -> i64 {
    ctx.adaptive
        .map(|a| {
            let p1 = a.negative_feedback_penalty_score(
                pm.matched_key.as_ref(),
                &pm.word,
                ctx.options.eval_ts,
            );
            let slice = &ctx.raw_input[pos..next_pos];
            let p2 = if slice != pm.matched_key.as_ref() {
                a.negative_feedback_penalty_score(slice, &pm.word, ctx.options.eval_ts)
            } else {
                0
            };
            p1.max(p2) as i64
        })
        .unwrap_or(0)
}

fn push_transition_state(
    ctx: &mut ExpandContext<'_>,
    state: &BeamState,
    match_idx: usize,
    (score, curr_hash): (i64, u64),
) {
    let pos = ctx.pos;
    let pm = &ctx.spans_by_pos[pos][match_idx];
    let slot = &mut ctx.beam[pm.end - ctx.beam_offset];
    let node_idx = ctx.node_arena.len();
    ctx.node_arena.push(ArenaNode {
        parent: Some(state.node_idx),
        word_ref: Some((pos, match_idx)),
    });

    let next_word_count = state.word_count + 1;
    let head2_hash = if next_word_count <= 2 {
        mix_hash(state.head2_hash, curr_hash)
    } else {
        state.head2_hash
    };
    let prev2_hash = mix_hash(state.prev1_hash, curr_hash);

    slot.push(BeamState {
        node_idx,
        score,
        typo_count: state.typo_count.saturating_add(pm.typo_count),
        has_initial: state.has_initial || pm.has_initial,
        has_partial_tail: state.has_partial_tail || pm.has_partial_tail,
        is_exact_all: state.is_exact_all && pm.is_exact_all,
        word_count: next_word_count,
        last_word_ref: Some((pos, match_idx)),
        last_word_id: pm.word_id,
        first_word_end: state.first_word_end.or(Some(pm.end)),
        last_was_english: pm.is_english,
        head2_hash,
        prev2_hash,
        prev1_hash: curr_hash,
    });
}

/// 为当前位置的所有有效出边预计算静态标量包，避免在内层束状态循环中重复计算
fn precompute_position_edges(
    ctx: &ExpandContext<'_>,
    min_next_pos: Option<usize>,
) -> Vec<Option<PrecomputedEdge>> {
    let pos = ctx.pos;
    let matches = &ctx.spans_by_pos[pos];
    let app_map = ctx
        .adaptive
        .zip(ctx.options.active_app)
        .and_then(|(a, app)| a.app_affinity_map(app));
    let domain_eng_bias = ((ctx.options.tech_scale - 0.40) * 4_000.0) as i64;
    let raw_len = ctx.raw_input.len();

    let mut edges = Vec::with_capacity(matches.len());
    for pm in matches {
        if pm.end > raw_len || min_next_pos.is_some_and(|freeze| pm.end <= freeze) {
            edges.push(None);
            continue;
        }
        let app_boost = app_map
            .map(|m| UserAdaptiveModel::app_affinity_boost_in_map(m, &pm.word, ctx.options.eval_ts))
            .unwrap_or(0);
        edges.push(Some(PrecomputedEdge {
            curr_unigram: unigram_log_score_with_scale(
                pm.freq,
                ctx.options.decoder_weights.unigram_log_scale,
            ),
            app_boost,
            neg_penalty: compute_adaptive_neg_penalty(ctx, pos, pm.end, pm),
            edge_penalty: compute_edge_penalty(pm, &ctx.options.decoder_weights),
            ctx_extras: compute_context_extras(pos, pm, ctx),
            domain_english_bias: if pm.is_english { domain_eng_bias } else { 0 },
            word_hash: fnv1a_word_hash(&pm.word),
        }));
    }
    edges
}

/// 在当前字节位置上扩展所有束状态与候选匹配边
pub(super) fn expand_position_states(
    cur_states: &[BeamState],
    ctx: &mut ExpandContext<'_>,
    min_next_pos: Option<usize>,
) {
    let pos = ctx.pos;
    if cur_states.is_empty() || ctx.spans_by_pos[pos].is_empty() {
        return;
    }
    let precomputed = precompute_position_edges(ctx, min_next_pos);
    let max_typos = if ctx.fallback_mode {
        u8::MAX
    } else {
        ctx.options.max_typos
    };
    for state in cur_states {
        for (idx, edge_opt) in precomputed.iter().enumerate() {
            let Some(edge) = edge_opt else {
                continue;
            };
            let pm = &ctx.spans_by_pos[pos][idx];
            if !ctx.fallback_mode && state.has_initial && pm.has_initial && state.word_count > 0 {
                continue;
            }
            if state.typo_count.saturating_add(pm.typo_count) > max_typos {
                continue;
            }
            let score = compute_transition_score(state, pm, edge, ctx);
            push_transition_state(ctx, state, idx, (score, edge.word_hash));
        }
    }
}
