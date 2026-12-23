//! 按字节位置同步的统一束搜索解码器 (Positional Beam Decoder)
//!
//! # 设计原理
//! - **实现初衷**：在按字节索引的 `SyllableLattice` 上直接运行 `beam[0..=N]` 同步束搜索，
//!   使全拼、模糊音、四类容错（最大 `max_typos = 2`）、全拼混简拼与末尾半成品补全
//!   在同一束空间内直接竞争，消除旧版多路割裂与冗余路径枚举开销。
//! - **核心优势**：支持长句多处容错、自然产出精确字节偏移的句首词段 (`consumed_len`)，
//!   并在束内直接融合 `BigramLanguageModel` 与用户词对自适应提权。
//! - **代价与局限**：受束宽 `beam_width` 截断约束，极端同音长句可能剪枝低分尾部长句。

use super::beam_cache::{CacheSnapshot, IncrementalBeamCache};
use super::beam_english::{
    AlphaRunPinyinCache, EnglishEdgeContext, append_english_lexicon_edges, append_fallback_edges,
};
use super::beam_expand::{ExpandContext, expand_position_states, init_beam_from_cache};
use super::beam_finalize::{FinalizeContext, StartEdgeMatches, finalize_decode_result};
use super::beam_scoring::{
    BeamPruneContext, prune_beam_slot_with_scratch, rank_and_truncate_matches,
};
use super::beam_types::BeamPruneScratch;
use super::lattice::SyllableLattice;
use super::matcher::{DatPhraseMatcher, PhraseMatch, RankedMatchParams};
use crate::custom_phrase::EnglishSuggestionManager;
use crate::table::LexiconTable;
use crate::user_adaptive::UserAdaptiveModel;

pub(super) use super::beam_types::{ArenaNode, BeamState};
pub use super::beam_types::{
    BeamDecodeOptions, DecodeResult, DecodedSentence, SentenceHeadSegment,
};

/// 束搜索运行期工作缓冲区
pub(super) struct BeamWorkspace {
    pub(super) beam: Vec<Vec<BeamState>>,
    pub(super) node_arena: Vec<ArenaNode>,
    pub(super) arena_len_before_pos: Vec<usize>,
    pub(super) spans_by_pos: Vec<Vec<PhraseMatch>>,
    pub(super) pos_max_reach: Vec<usize>,
    pub(super) loop_start: usize,
}

/// 解码起始辅助上下文（不可变参数聚合）
pub(super) struct InitContext<'a> {
    pub(super) lattice: &'a SyllableLattice,
    pub(super) table: &'a LexiconTable,
    pub(super) adaptive: Option<&'a UserAdaptiveModel>,
    pub(super) options: &'a BeamDecodeOptions<'a>,
    pub(super) start_pos: usize,
    pub(super) seed_word: &'a str,
}

/// 首位置整词与句首词段输出集合
pub(super) struct StartMatchOutputs<'a> {
    pub(super) whole_words: &'a mut Vec<PhraseMatch>,
    pub(super) prefix_word_matches: &'a mut Vec<PhraseMatch>,
}

/// 统一从首位置匹配集合中收集整词与句首词段候选
pub(super) fn collect_start_matches(
    matches: &[PhraseMatch],
    total_len: usize,
    out: &mut StartMatchOutputs<'_>,
    include_whole: bool,
) {
    for m in matches {
        if include_whole && m.end == total_len {
            out.whole_words.push(m.clone());
        } else if m.end < total_len && m.syllable_count >= 2 && m.typo_count == 0 && !m.has_initial
        {
            out.prefix_word_matches.push(m.clone());
        }
    }
}

/// 束搜索解码输入上下文
pub struct BeamDecodeInput<'a> {
    pub lattice: &'a SyllableLattice,
    pub table: &'a LexiconTable,
    pub adaptive: Option<&'a UserAdaptiveModel>,
    pub options: &'a BeamDecodeOptions<'a>,
}

/// 按字节位置同步的统一束搜索解码器
pub struct PositionalBeamDecoder;

impl PositionalBeamDecoder {
    /// 在统一音节格上执行端到端束搜索解码（无缓存全量路径）
    pub fn decode(
        lattice: &SyllableLattice,
        table: &LexiconTable,
        adaptive: Option<&UserAdaptiveModel>,
        options: &BeamDecodeOptions<'_>,
    ) -> DecodeResult {
        Self::decode_core(
            BeamDecodeInput {
                lattice,
                table,
                adaptive,
                options,
            },
            None,
            0,
        )
    }

    /// 在统一音节格上执行支持前缀增量缓存的端到端束搜索解码
    pub fn decode_with_cache(
        input: BeamDecodeInput<'_>,
        cache: &mut IncrementalBeamCache,
        config_sig: u64,
    ) -> DecodeResult {
        Self::decode_core(input, Some(cache), config_sig)
    }

    fn decode_core(
        input: BeamDecodeInput<'_>,
        mut cache: Option<&mut IncrementalBeamCache>,
        config_sig: u64,
    ) -> DecodeResult {
        let lattice = input.lattice;
        let table = input.table;
        let adaptive = input.adaptive;
        let options = input.options;
        let len = lattice.len;
        if len == 0 {
            return DecodeResult::default();
        }

        let seed_word = options.last_commit_context.unwrap_or("");
        let seed_word_id = (!seed_word.is_empty())
            .then(|| table.get_word_id(seed_word))
            .flatten();

        let start_pos = lattice.skip_separators(0);
        if start_pos >= len {
            return DecodeResult::default();
        }

        let mut whole_words: Vec<PhraseMatch> = Vec::with_capacity(16);
        let mut prefix_word_matches: Vec<PhraseMatch> = Vec::with_capacity(16);

        let init_ctx = InitContext {
            lattice,
            table,
            adaptive,
            options,
            start_pos,
            seed_word,
        };

        let mut start_out = StartMatchOutputs {
            whole_words: &mut whole_words,
            prefix_word_matches: &mut prefix_word_matches,
        };
        let mut ws = if let Some(c) = cache.as_deref_mut() {
            if let Some(freeze_pos) = c
                .compute_safe_freeze(lattice, options, config_sig)
                .filter(|&f| f > start_pos)
            {
                init_beam_from_cache(&init_ctx, c, freeze_pos, &mut start_out)
            } else {
                init_beam_reusing_cache(len, start_pos, seed_word_id, c)
            }
        } else {
            init_beam_cold(len, start_pos, seed_word_id)
        };

        advance_beam(
            &init_ctx,
            BeamAdvanceOptions {
                ws: &mut ws,
                out: start_out,
                fallback_mode: false,
            },
        );

        let result = if ws.beam[len].is_empty() && len >= 3 {
            decode_connected_fallback(&init_ctx, seed_word_id, whole_words, prefix_word_matches)
        } else {
            finalize_decode_result(
                &FinalizeContext {
                    lattice,
                    end_slot: &ws.beam[len],
                    node_arena: &ws.node_arena,
                    spans_by_pos: &ws.spans_by_pos,
                    options,
                },
                StartEdgeMatches {
                    whole_words,
                    prefix_word_matches,
                },
            )
        };

        if let Some(c) = cache {
            c.update(
                &lattice.raw,
                config_sig,
                options.last_commit_context,
                CacheSnapshot {
                    beam_slots: ws.beam,
                    node_arena: ws.node_arena,
                    arena_len_before_pos: ws.arena_len_before_pos,
                    spans_by_pos: ws.spans_by_pos,
                    pos_max_reach: ws.pos_max_reach,
                },
            );
        }

        result
    }
}

/// 复用已有缓存底层向量容量冷启动构造空束搜索工作区（零外层/内层重新堆分配）
fn init_beam_reusing_cache(
    len: usize,
    start_pos: usize,
    seed_word_id: Option<u32>,
    c: &mut IncrementalBeamCache,
) -> BeamWorkspace {
    let mut beam = std::mem::take(&mut c.beam_slots);
    if beam.len() < len + 1 {
        beam.resize_with(len + 1, Vec::new);
    } else {
        beam.truncate(len + 1);
    }
    for slot in &mut beam {
        slot.clear();
    }

    let mut node_arena = std::mem::take(&mut c.node_arena);
    node_arena.clear();

    let mut arena_len_before_pos = std::mem::take(&mut c.arena_len_before_pos);
    arena_len_before_pos.clear();
    arena_len_before_pos.resize(len, 0);

    let mut spans_by_pos = std::mem::take(&mut c.spans_by_pos);
    if spans_by_pos.len() < len {
        spans_by_pos.resize_with(len, Vec::new);
    } else {
        spans_by_pos.truncate(len);
    }
    for slot in &mut spans_by_pos {
        slot.clear();
    }

    let mut pos_max_reach = std::mem::take(&mut c.pos_max_reach);
    pos_max_reach.clear();
    pos_max_reach.resize(len, 0);

    let root_idx = node_arena.len();
    node_arena.push(ArenaNode {
        parent: None,
        word_ref: None,
    });
    beam[start_pos].push(BeamState {
        node_idx: root_idx,
        score: 0,
        typo_count: 0,
        has_initial: false,
        has_partial_tail: false,
        is_exact_all: true,
        word_count: 0,
        last_word_ref: None,
        last_word_id: seed_word_id,
        first_word_end: None,
        last_was_english: false,
        head2_hash: 0,
        prev2_hash: 0,
        prev1_hash: 0,
    });

    BeamWorkspace {
        beam,
        node_arena,
        arena_len_before_pos,
        spans_by_pos,
        pos_max_reach,
        loop_start: start_pos,
    }
}

/// 冷启动构造空束搜索工作区
fn init_beam_cold(len: usize, start_pos: usize, seed_word_id: Option<u32>) -> BeamWorkspace {
    let mut beam: Vec<Vec<BeamState>> = vec![Vec::new(); len + 1];
    let mut node_arena: Vec<ArenaNode> = Vec::with_capacity(len.saturating_mul(16).max(64));
    let arena_len_before_pos = vec![0usize; len];
    let spans_by_pos: Vec<Vec<PhraseMatch>> = vec![Vec::new(); len];
    let pos_max_reach = vec![0usize; len];

    let root_idx = node_arena.len();
    node_arena.push(ArenaNode {
        parent: None,
        word_ref: None,
    });
    beam[start_pos].push(BeamState {
        node_idx: root_idx,
        score: 0,
        typo_count: 0,
        has_initial: false,
        has_partial_tail: false,
        is_exact_all: true,
        word_count: 0,
        last_word_ref: None,
        last_word_id: seed_word_id,
        first_word_end: None,
        last_was_english: false,
        head2_hash: 0,
        prev2_hash: 0,
        prev1_hash: 0,
    });

    BeamWorkspace {
        beam,
        node_arena,
        arena_len_before_pos,
        spans_by_pos,
        pos_max_reach,
        loop_start: start_pos,
    }
}

/// 断链兜底连通解码：放宽多处简拼与容错次数限制，并注入英文及单字符透传兜底边
fn decode_connected_fallback(
    ctx: &InitContext<'_>,
    seed_word_id: Option<u32>,
    whole_words: Vec<PhraseMatch>,
    prefix_word_matches: Vec<PhraseMatch>,
) -> DecodeResult {
    let len = ctx.lattice.len;
    let mut fb_ws = init_beam_cold(len, ctx.start_pos, seed_word_id);
    let mut unused_whole = Vec::new();
    let mut unused_prefix = Vec::new();
    advance_beam(
        ctx,
        BeamAdvanceOptions {
            ws: &mut fb_ws,
            out: StartMatchOutputs {
                whole_words: &mut unused_whole,
                prefix_word_matches: &mut unused_prefix,
            },
            fallback_mode: true,
        },
    );
    finalize_decode_result(
        &FinalizeContext {
            lattice: ctx.lattice,
            end_slot: &fb_ws.beam[len],
            node_arena: &fb_ws.node_arena,
            spans_by_pos: &fb_ws.spans_by_pos,
            options: ctx.options,
        },
        StartEdgeMatches {
            whole_words,
            prefix_word_matches,
        },
    )
}

struct BeamAdvanceOptions<'a> {
    ws: &'a mut BeamWorkspace,
    out: StartMatchOutputs<'a>,
    fallback_mode: bool,
}

/// 从 `loop_start` 到输入末尾逐位置推进束搜索扩展
fn advance_beam(ctx: &InitContext<'_>, opts: BeamAdvanceOptions<'_>) {
    let BeamAdvanceOptions {
        ws,
        mut out,
        fallback_mode,
    } = opts;
    let len = ctx.lattice.len;
    let beam_width = if fallback_mode {
        ctx.options.beam_width.min(16)
    } else {
        ctx.options.beam_width
    };
    let default_en;
    let english_suggester = match ctx.options.english_suggester {
        Some(en) => en,
        None => {
            default_en = EnglishSuggestionManager::default_global();
            default_en.as_ref()
        }
    };
    let run_cache = AlphaRunPinyinCache::new(&ctx.lattice.raw);
    let mut prune_scratch = BeamPruneScratch::with_default_capacity();
    for pos in ws.loop_start..len {
        ws.arena_len_before_pos[pos] = ws.node_arena.len();
        let next_non_sep = ctx.lattice.skip_separators(pos);
        if next_non_sep > pos {
            if !ws.beam[pos].is_empty() {
                let carried = std::mem::take(&mut ws.beam[pos]);
                ws.beam[next_non_sep].extend(carried);
                let mut prune_ctx = BeamPruneContext {
                    beam_width,
                    spans_by_pos: &ws.spans_by_pos,
                    seed_word: ctx.seed_word,
                    scratch: &mut prune_scratch,
                };
                prune_beam_slot_with_scratch(&mut ws.beam[next_non_sep], &mut prune_ctx);
            }
            continue;
        }
        if ws.beam[pos].is_empty() {
            continue;
        }

        let mut prune_ctx = BeamPruneContext {
            beam_width,
            spans_by_pos: &ws.spans_by_pos,
            seed_word: ctx.seed_word,
            scratch: &mut prune_scratch,
        };
        prune_beam_slot_with_scratch(&mut ws.beam[pos], &mut prune_ctx);
        let (mut matches, reach) =
            DatPhraseMatcher::match_ranked_from_with_reach(RankedMatchParams {
                lattice: ctx.lattice,
                start_pos: pos,
                table: ctx.table,
                options: &ctx.options.matcher_options,
                weights: &ctx.options.decoder_weights,
                keep_start_extras: pos == ctx.start_pos,
            });
        ws.pos_max_reach[pos] = reach;
        let eng_ctx = EnglishEdgeContext {
            lattice: ctx.lattice,
            pos,
            eng: english_suggester,
            run_cache: &run_cache,
            tech_word_min_freq: ctx.options.decoder_weights.tech_word_min_freq,
        };
        append_english_lexicon_edges(&eng_ctx, &mut matches);
        if fallback_mode {
            append_fallback_edges(ctx.lattice, pos, &mut matches);
        }
        if matches.is_empty() {
            continue;
        }

        if pos == ctx.start_pos && !fallback_mode {
            collect_start_matches(&matches, len, &mut out, true);
            rank_and_truncate_matches(&mut matches, &ctx.options.decoder_weights);
        }

        ws.spans_by_pos[pos] = matches;

        let (left, right) = ws.beam.split_at_mut(pos + 1);
        let mut expand_ctx = ExpandContext {
            pos,
            beam_offset: pos + 1,
            raw_input: &ctx.lattice.raw,
            seed_word: ctx.seed_word,
            spans_by_pos: &ws.spans_by_pos,
            table: ctx.table,
            adaptive: ctx.adaptive,
            options: ctx.options,
            fallback_mode,
            node_arena: &mut ws.node_arena,
            beam: right,
        };
        expand_position_states(&left[pos], &mut expand_ctx, None);
    }
}
