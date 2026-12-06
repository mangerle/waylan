//! 束搜索英文免切混输边与兜底连通边注入策略
//!
//! # 设计原理
//! - **实现初衷**：将英文词库混输、高频技术短词优先提权、全拼防截胡判定与断链兜底边注入
//!   从核心束搜索推进逻辑中剥离，保持位置束搜索调度器的单一职责。
//! - **核心优势**：集中管理中英混输与容错兜底的启发式规则；按连续字母段预计算可切分性，
//!   消除束搜索逐位置推进中的重复动态规划与堆分配。
//! - **代价与局限**：极少数恰好可被全拼切分的真实英文词需通过技术词表或显式分隔符触发。

use std::sync::Arc;

use super::english_typo::probe_english_typo_correction;
use super::lattice::SyllableLattice;
use super::matcher::PhraseMatch;
use crate::custom_phrase::EnglishSuggestionManager;
use crate::syllables::{
    can_segment_into_syllables, can_segment_into_syllables_unbounded, has_strictly_longer_syllable,
    is_valid_syllable,
};

use crate::ranking_weights::DecoderWeights;

/// 连续 ASCII 字母段的全拼可切分性与双向音节边界预计算缓存
///
/// 在单次束搜索开始前对输入一次性扫描：
/// 1. 各连续字母段 `[start, end)` 的全拼可切分性；
/// 2. 全串 `O(N)` 左可达/右可达规范音节边界掩码，防止在合法拼音音节内部误切英文短词。
pub(super) struct AlphaRunPinyinCache {
    runs: Vec<AlphaRunEntry>,
    left_boundary: Vec<bool>,
    right_boundary: Vec<bool>,
}

struct AlphaRunEntry {
    start: usize,
    end: usize,
    is_full_pinyin: bool,
    is_pinyin_prefix_run: bool,
}

/// 判断连续字母段是否处于“合法全拼 + 末尾未完结声母/音节前缀”状态（如 `meitianjianchip`）
fn is_pinyin_with_trailing_prefix(seg: &str) -> bool {
    let n = seg.len();
    if n == 0 {
        return false;
    }
    let max_tail = n.min(5);
    for tail_len in 1..=max_tail {
        let split = n - tail_len;
        let tail = &seg[split..];
        if (is_valid_syllable(tail) || has_strictly_longer_syllable(tail))
            && (split == 0 || can_segment_into_syllables_unbounded(&seg[..split]))
        {
            return true;
        }
    }
    false
}

impl AlphaRunPinyinCache {
    /// 扫描输入字符串并预计算连续字母段及双向规范音节边界掩码
    pub(super) fn new(raw: &str) -> Self {
        let bytes = raw.as_bytes();
        let mut runs = Vec::with_capacity(4);
        let mut i = 0;
        while i < bytes.len() {
            if !bytes[i].is_ascii_alphabetic() {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let seg = &raw[start..i];
            let is_full_pinyin = can_segment_into_syllables_unbounded(seg);
            let is_pinyin_prefix_run = is_full_pinyin || is_pinyin_with_trailing_prefix(seg);
            runs.push(AlphaRunEntry {
                start,
                end: i,
                is_full_pinyin,
                is_pinyin_prefix_run,
            });
        }
        let (left_boundary, right_boundary) = compute_canonical_boundary_masks(raw);
        Self {
            runs,
            left_boundary,
            right_boundary,
        }
    }

    /// 查找覆盖区间 `[pos, end)` 的连续字母段及其全拼可切分标志
    #[inline]
    fn find_run(&self, pos: usize, end: usize) -> Option<&AlphaRunEntry> {
        self.runs.iter().find(|r| r.start <= pos && end <= r.end)
    }

    /// 判断区间 `[pos, end)` 是否位于整段可切分拼音的非规范音节边界上（切裂了音节内部）
    #[inline]
    fn breaks_canonical_boundary(&self, pos: usize, end: usize) -> bool {
        let Some(run) = self.find_run(pos, end) else {
            return false;
        };
        if !run.is_full_pinyin {
            return false;
        }
        !self.left_boundary.get(pos).copied().unwrap_or(false)
            || !self.right_boundary.get(end).copied().unwrap_or(false)
    }

    /// 判断位置 `pos` 所在连续字母段是否延伸跨越冻结边界 `freeze_pos`
    #[inline]
    pub(super) fn has_crossing_alpha_run(&self, pos: usize, freeze_pos: usize) -> bool {
        self.runs
            .iter()
            .any(|r| r.start <= pos && pos < r.end && r.end > freeze_pos)
    }
}

/// 计算 `O(N)` 左可达与右可达规范拼音音节边界掩码
fn compute_canonical_boundary_masks(raw: &str) -> (Vec<bool>, Vec<bool>) {
    let n = raw.len();
    let bytes = raw.as_bytes();
    let mut left = vec![false; n + 1];
    left[0] = true;
    for i in 0..n {
        if !left[i] {
            continue;
        }
        if bytes[i] == b'\'' {
            left[i + 1] = true;
            continue;
        }
        let max_len = (n - i).min(6);
        for len in 1..=max_len {
            let sub = &raw[i..i + len];
            if sub.contains('\'') {
                break;
            }
            if is_valid_syllable(sub) {
                left[i + len] = true;
            }
        }
    }

    let mut right = vec![false; n + 1];
    right[n] = true;
    for i in (0..n).rev() {
        if bytes[i] == b'\'' {
            right[i] = right[i + 1];
            continue;
        }
        let max_len = (n - i).min(6);
        for len in 1..=max_len {
            if !right[i + len] {
                continue;
            }
            let sub = &raw[i..i + len];
            if sub.contains('\'') {
                break;
            }
            if is_valid_syllable(sub) {
                right[i] = true;
                break;
            }
        }
    }
    (left, right)
}

/// 判断英文词条是否为高频技术短词（忽略大小写）
/// 判断非技术短词的英文候选是否会误截胡可被中文完整切分的全拼区间
#[inline]
fn is_chinese_pinyin_hijack(
    raw: &str,
    pos: usize,
    end: usize,
    run_cache: &AlphaRunPinyinCache,
) -> bool {
    if can_segment_into_syllables(&raw[pos..end]) {
        return true;
    }
    if let Some(run) = run_cache.find_run(pos, end) {
        return end < run.end
            && ((pos == run.start && (run.is_full_pinyin || run.is_pinyin_prefix_run))
                || (pos > run.start
                    && (can_segment_into_syllables_unbounded(&raw[pos..run.end])
                        || is_pinyin_with_trailing_prefix(&raw[pos..run.end]))));
    }
    false
}

/// 判断技术词候选是否只是整段纯拼音串或全拼前缀中的一部分（如 `xiguapi` 中的 `api`、`meitianjianchip` 中的 `chip`）
#[inline]
fn is_tech_word_inside_pinyin_run(pos: usize, end: usize, run_cache: &AlphaRunPinyinCache) -> bool {
    let Some(run) = run_cache.find_run(pos, end) else {
        return false;
    };
    if run.start == pos && run.end == end {
        return false;
    }
    if !(run.is_full_pinyin || run.is_pinyin_prefix_run) {
        return false;
    }
    // 位于整串末尾且起点落在左可达规范拼音边界（如 chakan|api、xiugai|bug、anzhuang|linux），
    // 允许高权重技术词进入束搜索与同音中文词公平竞争
    if end == run.end && run_cache.left_boundary.get(pos).copied().unwrap_or(false) {
        return false;
    }
    true
}

/// 合成词图边构造参数对象
struct SyntheticMatchParams<'a> {
    pos: usize,
    end: usize,
    word: String,
    slice: &'a str,
    freq: u32,
    typo_count: u8,
    edge_cost: u32,
    is_english: bool,
}

/// 构造合成词图边（用于英文混输边与兜底单字/片段边）
#[inline]
fn build_synthetic_match(params: SyntheticMatchParams<'_>) -> PhraseMatch {
    let word_char_len = if params.is_english {
        // 英文单词在中文束搜索中按词跨度折算等效字长（1..=2），避免按字母数虚高叠加 length_bonus
        (params.slice.len() / 4).clamp(1, 2)
    } else {
        params.word.chars().count()
    };
    PhraseMatch {
        start: params.pos,
        end: params.end,
        word_char_len,
        word: params.word,
        word_id: None,
        freq: params.freq,
        matched_key: Arc::from(params.slice),
        syllable_count: 1,
        typo_count: params.typo_count,
        edge_cost: params.edge_cost,
        has_initial: false,
        has_partial_tail: false,
        is_exact_all: false,
        is_english: params.is_english,
    }
}

/// 英文词典边注入上下文
pub(super) struct EnglishEdgeContext<'a> {
    pub(super) lattice: &'a SyllableLattice,
    pub(super) pos: usize,
    pub(super) eng: &'a EnglishSuggestionManager,
    pub(super) run_cache: &'a AlphaRunPinyinCache,
}

/// 在词图当前位置注入高频英文词库边，实现免切中英混输（如 woxiangqugoogle -> 我想去google）
///
/// # 防截胡与提权策略
/// 1. 若同跨度已命中高频精确中文词（如 `pinyin` -> “拼音”），或区间切裂了规范拼音音节边界，禁止英文边截胡中文；
/// 2. 对非合法拼音的高频技术短词（如 `bug`、`api`、`git`）给予零边惩罚与高频提权，避免被中文碎词吞没。
pub(super) fn append_english_lexicon_edges(
    ctx: &EnglishEdgeContext<'_>,
    matches: &mut Vec<PhraseMatch>,
) {
    let EnglishEdgeContext {
        lattice,
        pos,
        eng,
        run_cache,
    } = *ctx;
    if eng.is_empty() {
        return;
    }
    let tech_word_min_freq = DecoderWeights::default().tech_word_min_freq;
    eng.for_each_exact_prefix(
        &lattice.raw[pos..],
        2,
        24,
        |orig_word, eng_freq, byte_len| {
            let is_tech = eng_freq >= tech_word_min_freq;
            if byte_len < 3 && !is_tech {
                return;
            }
            let end = pos + byte_len;
            let slice = &lattice.raw[pos..end];
            // 仅依据用户输入切片是否包含大写字母判断“大写提示”，避免词典专有名词（如 Ian）在纯小写拼音流中绕过门控
            let is_generic_lower = !is_tech && slice.bytes().all(|b| !b.is_ascii_uppercase());
            let inside_pinyin_run = run_cache
                .find_run(pos, end)
                .is_some_and(|r| r.is_full_pinyin || r.is_pinyin_prefix_run);
            if is_generic_lower
                && !(pos == 0 && end == lattice.len)
                && (slice.len() < 5 || inside_pinyin_run)
            {
                return;
            }
            if is_valid_syllable(slice)
                || run_cache.breaks_canonical_boundary(pos, end)
                || (!is_tech && is_chinese_pinyin_hijack(&lattice.raw, pos, end, run_cache))
                || (is_tech && is_tech_word_inside_pinyin_run(pos, end, run_cache))
            {
                return;
            }
            // 若同跨度已存在无容错、无简拼的高频精确中文词（如 pinyin -> 拼音），禁止英文边截胡
            let blocked_by_chinese = matches.iter().any(|m| {
                m.end == end
                    && m.is_exact_all
                    && m.typo_count == 0
                    && !m.has_initial
                    && m.freq >= 500
            });
            if blocked_by_chinese {
                return;
            }
            let freq = if is_tech {
                (eng_freq / 2).clamp(25_000, 40_000)
            } else {
                eng_freq.max(10_000)
            };
            let edge_cost = if is_tech { 0 } else { 12 };
            matches.push(build_synthetic_match(SyntheticMatchParams {
                pos,
                end,
                word: orig_word.to_string(),
                slice,
                freq,
                typo_count: 0,
                edge_cost,
                is_english: true,
            }));
        },
    );

    append_english_typo_edges(ctx, matches);
}

/// 探测并注入英文 1-edit 自动纠错边与原词保留边（如 `reivew -> review`）
fn append_english_typo_edges(ctx: &EnglishEdgeContext<'_>, matches: &mut Vec<PhraseMatch>) {
    let EnglishEdgeContext {
        lattice,
        pos,
        eng,
        run_cache,
    } = *ctx;
    let Some(run) = run_cache
        .runs
        .iter()
        .find(|r| r.start <= pos && pos < r.end)
    else {
        return;
    };
    if run.is_full_pinyin || run.is_pinyin_prefix_run {
        return;
    }
    // 若起点位于连续字母段内部且不在左可达规范拼音边界上，说明切裂了前序拼音音节（如 yon|grust、fenzh|uang），禁止纠错注入
    if pos > run.start && !run_cache.left_boundary.get(pos).copied().unwrap_or(false) {
        return;
    }
    let max_end = (pos + 16).min(run.end);
    if max_end < pos + 4 {
        return;
    }
    for end in (pos + 4..=max_end).rev() {
        // 若从当前起点 pos 已命中精确英文词（如 review），禁止向更长跨度做 1-edit 纠错吞并（如 reviewz -> reviews）
        let covered_by_exact_eng = matches
            .iter()
            .any(|m| m.is_english && m.typo_count == 0 && m.end <= end);
        let blocked_by_zh = matches.iter().any(|m| {
            !m.is_english && m.end == end && m.is_exact_all && m.typo_count == 0 && m.freq >= 500
        });
        // 若 [pos, end) 右侧紧邻字符无法作为合法音节/已知英文起点（例如 chon|gqissh 切裂了 chong），禁止吞并或截断音节
        let cuts_following_syllable = end < run.end
            && is_valid_syllable(&lattice.raw[pos..end + 1])
            && !run_cache.left_boundary.get(end).copied().unwrap_or(false);
        if covered_by_exact_eng
            || blocked_by_zh
            || cuts_following_syllable
            || run_cache.breaks_canonical_boundary(pos, end)
        {
            continue;
        }
        let slice = &lattice.raw[pos..end];
        if let Some((corrected, freq)) = probe_english_typo_correction(slice, eng) {
            // 1. 注入真实代价的 1-edit 自动纠错边，确保精确中文/英文路径永远优先于猜测纠错
            matches.push(build_synthetic_match(SyntheticMatchParams {
                pos,
                end,
                word: corrected,
                slice,
                freq: freq.min(60_000),
                typo_count: 1,
                edge_cost: 24,
                is_english: true,
            }));
            // 2. 注入极低权重的原词保留边作为次选，避免伪装词压倒合法中文拼音
            matches.push(build_synthetic_match(SyntheticMatchParams {
                pos,
                end,
                word: slice.to_string(),
                slice,
                freq: 100,
                typo_count: 1,
                edge_cost: 40,
                is_english: true,
            }));
            break;
        }
    }
}

/// 在兜底连通解码模式下追加英文单词兜底边与单字符防断链边
pub(super) fn append_fallback_edges(
    lattice: &SyllableLattice,
    pos: usize,
    matches: &mut Vec<PhraseMatch>,
) {
    let raw = lattice.raw.as_bytes();
    let len = lattice.len;
    let mut seg_end = pos;
    while seg_end < len && raw[seg_end].is_ascii_alphabetic() {
        seg_end += 1;
    }
    let seg_len = seg_end.saturating_sub(pos);
    if (2..=12).contains(&seg_len) && (seg_end == len || raw[seg_end] == b'\'') {
        let seg = &lattice.raw[pos..seg_end];
        if !is_valid_syllable(seg) {
            matches.push(build_synthetic_match(SyntheticMatchParams {
                pos,
                end: seg_end,
                word: seg.to_string(),
                slice: seg,
                freq: 1,
                typo_count: 1,
                edge_cost: 220,
                is_english: true,
            }));
        }
    }

    if !matches.iter().any(|m| m.end > pos) {
        let char_len = lattice.raw[pos..].chars().next().map_or(1, char::len_utf8);
        let next_pos = (pos + char_len).min(len);
        let ch_str = &lattice.raw[pos..next_pos];
        matches.push(build_synthetic_match(SyntheticMatchParams {
            pos,
            end: next_pos,
            word: ch_str.to_string(),
            slice: ch_str,
            freq: 1,
            typo_count: 1,
            edge_cost: 350,
            is_english: false,
        }));
    }
}

#[cfg(test)]
#[path = "beam_english_tests.rs"]
mod hijack_tests;
