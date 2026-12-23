//! 按字节偏移索引的统一拼音音节格 (Syllable Lattice)
//!
//! # 设计原理
//! - **实现初衷**：替代旧版 `PrismEngine` 的整路径 DFS 枚举，将全拼、模糊音、习惯拼写、
//!   四类容错（邻键/倒置/漏按/多按，含跨音节倒置与边界共享漏按）、全拼混简拼声母以及
//!   末尾残余半成品全部统一生成到按字节位置索引的局部有向边中。
//! - **核心优势**：构建复杂度与输入长度呈线性关系，彻底消除长句组合爆炸；
//!   不同切分与纠错路径在同一张格上竞争，天然支持长句多处容错（`max_typos = 2`）。
//! - **代价与局限**：单边最多携带两个音节（用于表达跨音节倒置与边界共享漏按复合边）。

use super::alias::get_habitual_alias_targets;
use super::fsa::PrismFsa;
use super::fuzzy::PrismFuzzy;
pub use super::lattice_types::{
    EdgeKind, EdgeSyllables, InlineSyllable, LatticeOptions, SyllableEdge, TypoKind,
};
use super::lattice_typo::populate_typo_edges;
use crate::syllables::{has_strictly_longer_syllable, has_syllable_prefix, is_valid_syllable};

/// 按字节偏移组织的全量音节格
#[derive(Debug, Clone)]
pub struct SyllableLattice {
    /// 原始输入字符串
    pub raw: String,
    /// 原始输入总字节长度
    pub len: usize,
    /// 按起始字节偏移 `0..len` 索引的出边列表
    pub edges_from: Vec<Vec<SyllableEdge>>,
}

impl SyllableLattice {
    /// 构建统一音节格
    pub fn build(raw: &str, options: &LatticeOptions) -> Self {
        Self::build_incremental(raw, options, None)
    }

    /// 增量构建统一音节格（复用已有 `SyllableLattice` 所有权，前缀部分零堆分配零深拷贝）
    pub fn build_incremental_reuse(
        prev: Option<SyllableLattice>,
        raw: &str,
        options: &LatticeOptions,
    ) -> Self {
        const SAFE_MARGIN_BYTES: usize = 14;
        let len = raw.len();

        let Some(mut lattice) = prev else {
            return Self::build_incremental(raw, options, None);
        };

        let reuse_end = if !lattice.raw.is_empty() && raw.starts_with(&lattice.raw) {
            lattice.len.saturating_sub(SAFE_MARGIN_BYTES)
        } else {
            0
        };

        if lattice.edges_from.len() < len {
            lattice.edges_from.resize_with(len, Vec::new);
        } else {
            lattice.edges_from.truncate(len);
        }
        for slot in &mut lattice.edges_from[reuse_end..len] {
            slot.clear();
        }
        lattice.raw.clear();
        lattice.raw.push_str(raw);
        lattice.len = len;

        if len > 0 {
            lattice.populate_edges_from(reuse_end, options);
        }
        lattice
    }

    /// 增量构建统一音节格：当新输入是旧输入的前缀追加时，复用安全边界之前已计算的边
    pub fn build_incremental(
        raw: &str,
        options: &LatticeOptions,
        prev: Option<&SyllableLattice>,
    ) -> Self {
        let len = raw.len();
        let mut edges_from = vec![Vec::new(); len];
        if len == 0 {
            return Self {
                raw: raw.to_string(),
                len: 0,
                edges_from,
            };
        }

        // 覆盖最大跨度(12字节) + 零声母前向借用窗口(2字节)，保证复用区域与全量构建逐比特一致
        const SAFE_MARGIN_BYTES: usize = 14;
        let reuse_end = prev
            .filter(|p| !p.raw.is_empty() && raw.starts_with(&p.raw))
            .map(|p| p.len.saturating_sub(SAFE_MARGIN_BYTES))
            .unwrap_or(0);

        if let Some(p) = prev {
            edges_from[..reuse_end].clone_from_slice(&p.edges_from[..reuse_end]);
        }

        let mut lattice = Self {
            raw: raw.to_string(),
            len,
            edges_from,
        };
        lattice.populate_edges_from(reuse_end, options);
        lattice
    }

    /// 从指定字节偏移 `start_pos` 开始填充音节格出边
    fn populate_edges_from(&mut self, start_pos: usize, options: &LatticeOptions) {
        let len = self.len;
        let bytes = self.raw.as_bytes();
        let mut start = start_pos;
        while start < len {
            if bytes[start] == b'\'' {
                start += 1;
                continue;
            }
            let seg_end = find_segment_end(bytes, start);
            let seg = &self.raw[start..seg_end];
            let has_prev_letter = start > 0 && bytes[start - 1].is_ascii_alphabetic();

            populate_exact_and_fuzzy_edges(
                &EdgeProbeParams {
                    raw: &self.raw,
                    start,
                    seg,
                    has_prev_letter,
                    options,
                },
                &mut self.edges_from[start],
            );

            if options.enable_typo_edges {
                populate_typo_edges(start, seg, options, &mut self.edges_from[start]);
            }

            if options.enable_mixed_jianpin {
                populate_initial_edge(start, &self.raw, &mut self.edges_from[start]);
            }

            if seg_end == len {
                populate_partial_tail_edge(start, seg, &mut self.edges_from[start]);
            }

            sort_and_dedup_edges(&mut self.edges_from[start]);
            start += 1;
        }
    }

    /// 跳过从 `pos` 开始的连续显式隔音符 `'`，返回下一个有效字节位置
    #[inline]
    pub fn skip_separators(&self, mut pos: usize) -> usize {
        let bytes = self.raw.as_bytes();
        while pos < self.len && bytes[pos] == b'\'' {
            pos += 1;
        }
        pos
    }
}

/// 查找当前连续拼音段落结束位置（遇到 `'` 或非字母即停）
#[inline]
fn find_segment_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end] != b'\'' {
        end += 1;
    }
    end
}

/// 判断零声母音节是否是在撕裂前一个完整音节（如 ti'an -> tian, ti'ji'ao -> ti'jiao, ti'a'n -> tian）
#[inline]
fn is_syllable_split_borrowing(raw: &str, start: usize, syl: &str) -> bool {
    let mut buf = [0u8; 8];
    let raw_bytes = raw.as_bytes();
    let syl_bytes = syl.as_bytes();
    let syl_end = start + syl_bytes.len();
    if syl_bytes.len() > 4 || syl_end > raw_bytes.len() {
        return false;
    }
    let max_extra = 2.min(raw_bytes.len() - syl_end);
    for prev_len in 1..=4.min(start) {
        let prev = &raw[start - prev_len..start];
        if !prev.bytes().all(|b| b.is_ascii_lowercase()) || !is_valid_syllable(prev) {
            continue;
        }
        let base_total = prev_len + syl_bytes.len();
        if base_total > buf.len() {
            continue;
        }
        buf[..prev_len].copy_from_slice(prev.as_bytes());
        buf[prev_len..base_total].copy_from_slice(syl_bytes);
        for extra in 0..=max_extra {
            if extra > 0 && !raw_bytes[syl_end + extra - 1].is_ascii_lowercase() {
                break;
            }
            let total = base_total + extra;
            if total > buf.len() {
                break;
            }
            if extra > 0 {
                buf[total - 1] = raw_bytes[syl_end + extra - 1];
            }
            if let Ok(merged) = std::str::from_utf8(&buf[..total])
                && is_valid_syllable(merged)
            {
                return true;
            }
        }
    }
    false
}

struct EdgeProbeParams<'a> {
    raw: &'a str,
    start: usize,
    seg: &'a str,
    has_prev_letter: bool,
    options: &'a LatticeOptions,
}

/// 生成标准精确边、模糊音边、习惯拼写别名边
fn populate_exact_and_fuzzy_edges(params: &EdgeProbeParams<'_>, out: &mut Vec<SyllableEdge>) {
    let raw = params.raw;
    let start = params.start;
    let seg = params.seg;
    let has_prev_letter = params.has_prev_letter;
    let options = params.options;
    PrismFsa::global().for_each_syllable(seg, 0, |syl, rel_end| {
        let end = start + rel_end;
        let borrowing_penalty = if has_prev_letter && PrismFuzzy::is_zero_initial_syllable(syl) {
            if is_syllable_split_borrowing(raw, start, syl) {
                240
            } else {
                20
            }
        } else {
            0
        };
        out.push(SyllableEdge {
            start,
            end,
            syllables: EdgeSyllables::from_one(syl),
            kind: EdgeKind::Exact,
            typo_count: 0,
            cost: borrowing_penalty,
        });

        // 儿化音专项边：如 wanr -> [wan, er]、zher -> [zhe, er]、nar -> [na, er]
        // 仅当 r 后不再紧跟元音（排除 wanren 误判为 wan'er'en）时生成低惩罚竞争边
        let seg_bytes = seg.as_bytes();
        if syl != "er"
            && syl != "r"
            && seg_bytes.get(rel_end) == Some(&b'r')
            && !matches!(
                seg_bytes.get(rel_end + 1),
                Some(b'a' | b'e' | b'i' | b'o' | b'u' | b'v')
            )
        {
            out.push(SyllableEdge {
                start,
                end: end + 1,
                syllables: EdgeSyllables::from_two(syl, "er"),
                kind: EdgeKind::RuleNormalized,
                typo_count: 0,
                cost: borrowing_penalty.saturating_add(16),
            });
        }

        if options.fuzzy.has_active_rules() {
            for variant in PrismFuzzy::expand_fuzzy_syllables(syl, &options.fuzzy) {
                out.push(SyllableEdge {
                    start,
                    end,
                    syllables: EdgeSyllables::from_one(&variant),
                    kind: EdgeKind::Fuzzy,
                    typo_count: 0,
                    cost: borrowing_penalty + 12,
                });
            }
        }

        if let Some((targets, alias_cost)) = get_habitual_alias_targets(syl) {
            for &target in targets {
                out.push(SyllableEdge {
                    start,
                    end,
                    syllables: EdgeSyllables::from_one(target),
                    kind: EdgeKind::RuleNormalized,
                    typo_count: 0,
                    cost: borrowing_penalty + alias_cost,
                });
            }
        }
    });

    // 处理自身非标准音节但开启模糊音后合法的切片（如开启 l/n 后的特殊组合）
    if options.fuzzy.has_active_rules() {
        let max_len = seg.len().min(7);
        for l in 2..=max_len {
            let slice = &seg[..l];
            if !is_valid_syllable(slice) && PrismFuzzy::is_fuzzy_valid(slice, &options.fuzzy) {
                for variant in PrismFuzzy::expand_fuzzy_syllables(slice, &options.fuzzy) {
                    out.push(SyllableEdge {
                        start,
                        end: start + l,
                        syllables: EdgeSyllables::from_one(&variant),
                        kind: EdgeKind::Fuzzy,
                        typo_count: 0,
                        cost: 12,
                    });
                }
            }
        }
    }
}

/// 生成单字母混简拼边
///
/// 通用音节完整性约束：
/// 1. 排除永远不作汉语拼音声母的 `i/u/v`；
/// 2. 若当前字符与前序字母共同构成合法音节（如 `pin+g=ping`、`she+n=shen`、`sha+n=shan`）且去掉该字符后仍为合法音节，
///    说明该字符是前序音节的韵尾而非独立声母，禁止在无隔音符时将其撕裂为 `Initial` 边。
fn populate_initial_edge(start: usize, raw: &str, out: &mut Vec<SyllableEdge>) {
    let bytes = raw.as_bytes();
    let byte = bytes[start];
    if !byte.is_ascii_lowercase() || matches!(byte, b'i' | b'u' | b'v') {
        return;
    }
    let mut alpha_begin = start;
    while alpha_begin > 0 && bytes[alpha_begin - 1].is_ascii_alphabetic() {
        alpha_begin -= 1;
    }
    let rel_start = start - alpha_begin;
    if rel_start >= 1 {
        let min_len = 2usize;
        let max_len = (rel_start + 1).min(6);
        for syl_len in min_len..=max_len {
            let begin = start + 1 - syl_len;
            if is_valid_syllable(&raw[begin..=start])
                && is_valid_syllable(&raw[begin..start])
                && (begin == alpha_begin
                    || crate::syllables::can_segment_into_syllables_unbounded(
                        &raw[alpha_begin..begin],
                    ))
            {
                return;
            }
        }
    }
    // 3. 若当前单字母声母与紧邻的后续小写字母直接构成合法音节（如 me、de、le、ge），
    //    禁止在无隔音符分隔时将其撕裂为 Initial + 零声母/半成品尾元音（避免 shen'me 拆出 什么恶/什么诶）
    if start + 1 < bytes.len()
        && bytes[start + 1].is_ascii_lowercase()
        && is_valid_syllable(&raw[start..=start + 1])
    {
        return;
    }
    // 4. 若当前字母为 s/c/z 且紧邻后续为 h，并且从 start 起能构成完整翘舌音节（如 shao、cheng、zhong），
    //    禁止在无隔音符分隔时将其撕裂为 s/c/z(Initial) + h*（如 shao 拆成 上好）
    if matches!(byte, b's' | b'c' | b'z') && start + 2 < bytes.len() && bytes[start + 1] == b'h' {
        let max_syl_end = (start + 6).min(bytes.len());
        for end in (start + 3)..=max_syl_end {
            if !bytes[end - 1].is_ascii_lowercase() {
                break;
            }
            if is_valid_syllable(&raw[start..end]) {
                return;
            }
        }
    }
    let ch = [byte];
    let s = std::str::from_utf8(&ch).unwrap_or("");
    out.push(SyllableEdge {
        start,
        end: start + 1,
        syllables: EdgeSyllables::from_one(s),
        kind: EdgeKind::Initial,
        typo_count: 0,
        cost: 200,
    });
}

/// 在输入末尾生成残余半成品前缀边（如 shux -> shu + x, niha -> ni + ha）
fn populate_partial_tail_edge(start: usize, tail: &str, out: &mut Vec<SyllableEdge>) {
    if tail.is_empty() || tail.len() > 5 {
        return;
    }
    if is_valid_syllable(tail) && !has_strictly_longer_syllable(tail) {
        return;
    }
    if has_syllable_prefix(tail) {
        out.push(SyllableEdge {
            start,
            end: start + tail.len(),
            syllables: EdgeSyllables::from_one(tail),
            kind: EdgeKind::PartialTail,
            typo_count: 0,
            cost: 110,
        });
    }
}

/// 对同一位置出发的边按代价升序排序并对同目标音节序列去重保留最优边
fn sort_and_dedup_edges(edges: &mut Vec<SyllableEdge>) {
    if edges.len() <= 1 {
        return;
    }
    let edge_dedup_key = |e: &SyllableEdge| {
        let is_partial = matches!(e.kind, EdgeKind::Initial | EdgeKind::PartialTail);
        (e.end, e.syllables, is_partial)
    };
    edges.sort_by(|a, b| {
        edge_dedup_key(a)
            .cmp(&edge_dedup_key(b))
            .then_with(|| a.cost.cmp(&b.cost))
            .then_with(|| a.typo_count.cmp(&b.typo_count))
    });
    edges.dedup_by(|later, kept| edge_dedup_key(later) == edge_dedup_key(kept));

    edges.sort_by(|a, b| {
        a.cost
            .cmp(&b.cost)
            .then_with(|| a.typo_count.cmp(&b.typo_count))
            .then_with(|| b.end.cmp(&a.end))
    });
}
