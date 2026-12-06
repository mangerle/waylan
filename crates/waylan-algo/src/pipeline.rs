use crate::opencc::OpenCcDict;
use crate::syllables::can_segment_strict_orthography;
use crate::types::{AlgoCandidate, AlgoConfig};
use std::collections::HashSet;
use waylan_core::candidate::CandidateTier;

/// 生僻 CJK 扩展 B+ 单字词频过滤阈值（高于该词频视为常用扩展字，由词典数据驱动而非源码白名单）
const RARE_EXT_CHAR_MIN_FREQ: u32 = 50;

/// 判断文本是否为应当默认屏蔽的非常用 CJK 扩展 B+ 生僻单字
///
/// 多字词组放行；单字若码位 >= `U+20000` 且词频低于 `RARE_EXT_CHAR_MIN_FREQ`，则判定为非常用生僻扩展字。
pub fn is_rare_ext_char_with_freq(text: &str, freq: u32) -> bool {
    if text.len() != 4 || text.as_bytes()[0] < 0xF0 {
        return false;
    }
    let Some(ch) = text.chars().next() else {
        return false;
    };
    u32::from(ch) >= 0x20000 && freq < RARE_EXT_CHAR_MIN_FREQ
}

/// 判断原始输入拼音串是否包含无法切分为合法音节的非法分段
///
/// # 判定规则
/// 1. 按隔音符号 `'` 分割为若干子段；
/// 2. 若存在任意非空子段无法被标准音节表完全切分（例如 `xai`），则判定为包含非法音节；
/// 3. 若所有子段均可被合法切分（例如 `yi`、`xia`），则判定为不含非法音节。
pub fn has_illegal_syllable(input: &str) -> bool {
    let clean = input.trim();
    if clean.is_empty() {
        return false;
    }
    if clean.contains('\'') {
        clean
            .split('\'')
            .filter(|seg| !seg.is_empty())
            .any(|seg| !can_segment_strict_orthography(seg))
    } else {
        !can_segment_strict_orthography(clean)
    }
}

/// 检查是否满足“非法音节 + 单次纠错明显领先混拼”的竞价提权条件
///
/// # 判定规则
/// 1. 原始输入必须显式包含非法音节；
/// 2. 候选列表中必须实际存在混拼候选（`SentenceViterbi` 且非纠错、带有非一致拼音注音）；
/// 3. 候选列表中必须存在单次纠错候选（`TypoCorrection` 且 `typo_count == 1`）；
/// 4. 单次纠错候选的最佳得分必须高于混拼候选的最佳得分。
use crate::ranking_weights::PipelineWeights;

fn should_boost_single_typo(
    candidates: &[AlgoCandidate],
    raw_input: Option<&str>,
    weights: &PipelineWeights,
) -> bool {
    let Some(input) = raw_input else {
        return false;
    };

    // 单次线性扫描同时提取单次纠错最高分、正常句法最高分与精确整词存在性
    let mut best_typo: Option<u32> = None;
    let mut best_mixed: Option<u32> = None;
    let mut has_exact_word = false;

    for c in candidates {
        match c.tier {
            CandidateTier::TypoCorrection if c.typo_count == 1 => {
                best_typo = Some(best_typo.map_or(c.score, |m| m.max(c.score)));
            }
            CandidateTier::SentenceViterbi if c.typo_count == 0 => {
                best_mixed = Some(best_mixed.map_or(c.score, |m| m.max(c.score)));
            }
            CandidateTier::ExactWord => {
                has_exact_word = true;
            }
            _ => {}
        }
    }

    let (Some(typo_score), Some(mixed_score)) = (best_typo, best_mixed) else {
        return false;
    };

    if has_illegal_syllable(input) {
        // 要求至少领先阈值，避免中英混输合法句（如含 review）被微小误差的中文纠错抢位
        typo_score > mixed_score.saturating_add(weights.single_typo_lead_threshold)
    } else {
        // 合法全拼（如 nihaao -> ni'ha'ao 或 yingai -> yin'gai）下，若不存在精确整词且 1-edit 纠错
        // 显著碾压低分拆字/模糊句（默认 20,000+ 分），同样允许提权
        !has_exact_word
            && typo_score >= mixed_score.saturating_add(weights.single_typo_override_threshold)
    }
}

/// 候选词排序器 (Candidate Ranker)
///
/// # 设计原理
/// - **实现初衷**：统一候选词分级排序与精确词首位保护策略，
///   消除零散的层级重写与事后切片挪动。
/// - **核心优势**：
///   1. 语义分明：将“单次纠错提权”与“首位精确保护（方案 A）”显式表达为内聚算法；
///   2. 保护首位：确保在存在精确匹配时，空格首选永远忠实于用户敲击的原始音节，
///      同时高频模糊音词进入 Top 2+ 前列参与高效选词；
///   3. 零堆分配：就地利用排序与元素定位，避免无谓的内存分配与克隆。
/// - **代价与局限**：在首位出现模糊音且存在原生精确词时，执行一次常数时间的就地右旋（`rotate_right(1)`）。
pub struct CandidateRanker;

impl CandidateRanker {
    #[inline]
    fn cmp_candidates(
        a: &AlgoCandidate,
        b: &AlgoCandidate,
        enable_typo_boost: bool,
    ) -> std::cmp::Ordering {
        Self::effective_tier(b, enable_typo_boost)
            .cmp(&Self::effective_tier(a, enable_typo_boost))
            .then_with(|| b.score.cmp(&a.score))
    }

    /// 按有效层级与得分降序执行 $O(N)$ 部分选择，仅保留前 `limit` 个高价值候选
    pub fn partial_select_top(
        candidates: &mut Vec<AlgoCandidate>,
        enable_typo_boost: bool,
        limit: usize,
    ) {
        if limit == 0 {
            candidates.clear();
            return;
        }
        if candidates.len() <= limit {
            return;
        }
        candidates.select_nth_unstable_by(limit - 1, |a, b| {
            Self::cmp_candidates(a, b, enable_typo_boost)
        });
        candidates.truncate(limit);
    }

    /// 执行完整候选词分级排序与首位保护
    pub fn rank(candidates: &mut [AlgoCandidate], enable_typo_boost: bool) {
        if candidates.len() <= 1 {
            return;
        }

        // 1. 基于有效层级与综合得分降序排列
        candidates.sort_by(|a, b| Self::cmp_candidates(a, b, enable_typo_boost));

        // 2. 方案 A 首选保护：若排在首位的是模糊音/规则归一候选，且候选集中存在原生精确候选，
        //    则将最高分的精确候选提升至首位，后续候选保持既定得分降序。
        if let Some(first_cand) = candidates.first()
            && first_cand.tier == CandidateTier::RuleNormalization
            && let Some(exact_idx) = candidates.iter().position(|c| {
                matches!(
                    c.tier,
                    CandidateTier::ExactWord
                        | CandidateTier::UserHistory
                        | CandidateTier::ProtectedEntity
                )
            })
        {
            candidates[..=exact_idx].rotate_right(1);
        }
    }

    /// 计算候选的实际比较档位
    ///
    /// 拆掉 `UserHistory`、`SentenceViterbi` 与 `Acronym` 之间的跨档位硬隔离，
    /// 让同为全覆盖路径的候选统一按对数似然 `score` 公平竞争，仅保留 `ExactWord`
    /// 的精确首位保护与 `ProtectedEntity` 的受保护实体置顶。
    #[inline]
    fn effective_tier(cand: &AlgoCandidate, enable_typo_boost: bool) -> CandidateTier {
        if enable_typo_boost && cand.tier == CandidateTier::TypoCorrection && cand.typo_count == 1 {
            CandidateTier::SentenceViterbi
        } else if cand.tier == CandidateTier::RuleNormalization {
            // 模糊音与规则归一提升至与 ExactWord 同级竞技，由综合词频打分决定展现先后
            CandidateTier::ExactWord
        } else if matches!(
            cand.tier,
            CandidateTier::UserHistory | CandidateTier::Acronym
        ) {
            CandidateTier::SentenceViterbi
        } else {
            cand.tier
        }
    }
}

/// 候选词后处理流水线 (Candidate Pipeline)
///
/// # 设计原理
/// - **实现初衷**：将检索与解码产出的原始候选词列表，经过一系列标准过滤器（去重、字符集限制、简繁转换、注释修饰与分页），
///   形成最终交付给 UI 渲染的展示候选。
/// - **核心优势**：基于标准 Rust 迭代器链式转换，零运行时反射开销，流水线阶段清晰可控。
/// - **代价与局限**：对长候选列表排序与去重会产生局部内存分配，但在分页阈值（通常 50 条以内）下极为极速。
#[derive(Debug, Default)]
pub struct CandidatePipeline;

/// 格式化延迟拼音注释：短词展示完整 `(pinyin)`，长句仅提取与原输入不同的修正音节（最多 2 个）
fn format_compact_deferred_comment(pinyin: &str, raw_input: Option<&str>) -> Option<String> {
    let syl_count = pinyin.split('\'').filter(|s| !s.is_empty()).count();
    if syl_count <= 3 || pinyin.len() <= 14 {
        return Some(format!("({pinyin})"));
    }
    let Some(raw) = raw_input else {
        return Some(format!("({pinyin})"));
    };
    // 快速短路：绝大多数正常输入忽略隔音符后与拼音完全一致，零堆分配直接返回 None
    if raw
        .bytes()
        .filter(|&b| b != b'\'' && b.is_ascii_alphabetic())
        .map(|b| b.to_ascii_lowercase())
        .eq(pinyin.bytes().filter(|&b| b != b'\''))
    {
        return None;
    }
    let syls: Vec<&str> = pinyin.split('\'').filter(|s| !s.is_empty()).collect();
    let raw_clean: String = raw
        .bytes()
        .filter(|&b| b != b'\'' && b.is_ascii_alphabetic())
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    let mut cursor = 0usize;
    let mut diffs: Vec<&str> = Vec::with_capacity(2);
    for (idx, &syl) in syls.iter().enumerate() {
        let rest = &raw_clean[cursor..];
        if rest.starts_with(syl) {
            cursor += syl.len();
            continue;
        }
        // 末尾半音节补全属于正常预览，不作为纠错注释展开
        if idx + 1 == syls.len() && !rest.is_empty() && syl.starts_with(rest) {
            break;
        }
        diffs.push(syl);
        if diffs.len() >= 2 {
            break;
        }
        // 尝试用后续音节重新同步游标，容忍漏字/多字造成的 1~2 字节偏移
        let mut resynced = false;
        if let Some(next_syl) = syls.get(idx + 1) {
            let search_end = (cursor + syl.len() + 3).min(raw_clean.len());
            for pos in (cursor + 1)..=search_end.saturating_sub(next_syl.len()) {
                if raw_clean[pos..].starts_with(next_syl) {
                    cursor = pos;
                    resynced = true;
                    break;
                }
            }
        }
        if !resynced {
            cursor = (cursor + syl.len()).min(raw_clean.len());
        }
    }
    if diffs.is_empty() {
        return None;
    }
    Some(format!("({})", diffs.join("'")))
}

impl CandidatePipeline {
    /// 执行完整候选词清洗与排序流水线（使用默认全局简繁词典）
    pub fn process(
        raw_candidates: Vec<AlgoCandidate>,
        config: &AlgoConfig,
        page_index: usize,
    ) -> Vec<AlgoCandidate> {
        Self::process_with_opencc(raw_candidates, config, page_index, None)
    }

    /// 执行候选词核心清洗、排序与去重流水线（不挂载拼音注释，供按页延迟装饰）
    pub fn process_core_with_opencc(
        raw_candidates: Vec<AlgoCandidate>,
        config: &AlgoConfig,
        opencc: Option<&OpenCcDict>,
    ) -> Vec<AlgoCandidate> {
        Self::process_core_with_context(raw_candidates, config, opencc, None)
    }

    /// 执行候选词核心清洗、排序与去重流水线（支持注入原始输入上下文用于非法音节提权判定）
    pub fn process_core_with_context(
        raw_candidates: Vec<AlgoCandidate>,
        config: &AlgoConfig,
        opencc: Option<&OpenCcDict>,
        raw_input: Option<&str>,
    ) -> Vec<AlgoCandidate> {
        let mut candidates = raw_candidates;

        // 1. 字符集过滤（先清除控制符与 PUA，再按需过滤无字体支持的扩展 B+ 非常用单字）
        if config.filter_uncommon_charset {
            candidates.retain(|c| Self::is_standard_chinese_charset(&c.text));
        }
        if config.filter_rare_ext_chars {
            candidates.retain(|c| !is_rare_ext_char_with_freq(&c.text, c.score));
        }

        // 2. 预截断并限制进入简繁转换与注释装饰的最大候选窗口，避免短拼长尾候选触发无谓开销
        //    先以 O(N) 部分选择保留前 160 条高价值候选，避免对全部长尾候选执行 O(N log N) 全量排序
        const MAX_PRE_OPENCC_CANDIDATES: usize = 160;
        const MAX_PUBLISHED_CANDIDATES: usize = 120;
        let enable_typo_boost =
            should_boost_single_typo(&candidates, raw_input, &config.ranking_weights.pipeline);
        CandidateRanker::partial_select_top(
            &mut candidates,
            enable_typo_boost,
            MAX_PRE_OPENCC_CANDIDATES,
        );

        // 3. 简繁体转换（基于 STPhrases 正向最大匹配 FMM + STCharacters 单字表及一简多繁展开）
        if config.traditional_chinese {
            if let Some(dict) = opencc {
                dict.convert_candidates(&mut candidates);
            } else {
                OpenCcDict::global().convert_candidates(&mut candidates);
            }
        }
        CandidateRanker::rank(&mut candidates, enable_typo_boost);

        // 4. 候选词去重（在有序列表中保留最高优先级与最高分者）
        if config.auto_dedup {
            candidates = Self::deduplicate(candidates);
        }
        if candidates.len() > MAX_PUBLISHED_CANDIDATES {
            candidates.truncate(MAX_PUBLISHED_CANDIDATES);
        }
        Self::promote_sentence_head_to_second(&mut candidates, raw_input);
        Self::materialize_deferred_comments(&mut candidates, raw_input);

        candidates
    }

    /// 结构化编排第 2 候选位：当首位为动态整句且次位非全覆盖整词时，将最高分的多字句首词段置入 #2
    fn promote_sentence_head_to_second(candidates: &mut [AlgoCandidate], raw_input: Option<&str>) {
        let Some(raw) = raw_input else {
            return;
        };
        if candidates.len() < 2 || raw.is_empty() {
            return;
        }
        let top_is_sentence = matches!(
            candidates[0].tier,
            CandidateTier::SentenceViterbi | CandidateTier::TypoCorrection
        );
        if !top_is_sentence {
            return;
        }
        if matches!(
            candidates[1].tier,
            CandidateTier::ExactWord | CandidateTier::UserHistory | CandidateTier::Acronym
        ) {
            return;
        }
        let Some(head_idx) = candidates.iter().enumerate().skip(1).find_map(|(idx, c)| {
            (c.tier == CandidateTier::PrefixPartial
                && c.consumed_len.is_some_and(|len| len < raw.len())
                && c.text != candidates[0].text
                && c.text.chars().count() >= 2)
                .then_some(idx)
        }) else {
            return;
        };
        candidates[1..=head_idx].rotate_right(1);
    }

    /// 为通过延迟标记（空字符串哨兵）保留的候选词统一格式化精简 `(pinyin)` 圆括号注释
    fn materialize_deferred_comments(candidates: &mut [AlgoCandidate], raw_input: Option<&str>) {
        for cand in candidates.iter_mut() {
            let Some(ref mut comment) = cand.comment else {
                continue;
            };
            if !comment.is_empty() || cand.pinyin.is_empty() {
                continue;
            }
            if let Some(formatted) = format_compact_deferred_comment(&cand.pinyin, raw_input) {
                *comment = formatted;
            } else {
                cand.comment = None;
            }
        }
    }

    /// 执行完整候选词清洗与排序流水线，返回全量排序列（不执行分页截断）
    pub fn process_all_with_opencc(
        raw_candidates: Vec<AlgoCandidate>,
        config: &AlgoConfig,
        opencc: Option<&OpenCcDict>,
    ) -> Vec<AlgoCandidate> {
        Self::process_all_with_context(raw_candidates, config, opencc, None)
    }

    /// 执行完整候选词清洗与排序流水线（支持注入原始输入上下文）
    pub fn process_all_with_context(
        raw_candidates: Vec<AlgoCandidate>,
        config: &AlgoConfig,
        opencc: Option<&OpenCcDict>,
        raw_input: Option<&str>,
    ) -> Vec<AlgoCandidate> {
        let mut candidates =
            Self::process_core_with_context(raw_candidates, config, opencc, raw_input);

        // 5. 拼音注释挂载（仅对截断保留的有效候选窗口执行格式化）
        if config.show_pinyin_comment {
            Self::decorate_comments(&mut candidates);
        }

        candidates
    }

    /// 执行完整候选词清洗与排序流水线（支持注入自定义简繁转换词典实例并进行单页截取）
    pub fn process_with_opencc(
        raw_candidates: Vec<AlgoCandidate>,
        config: &AlgoConfig,
        page_index: usize,
        opencc: Option<&OpenCcDict>,
    ) -> Vec<AlgoCandidate> {
        let candidates = Self::process_all_with_opencc(raw_candidates, config, opencc);

        // 6. 分页截取
        Self::paginate(candidates, config.page_size, page_index)
    }

    /// 候选词去重：按候选文字去重，保留最高分者（基于借用切片与就地保留消除无谓堆内存分配）
    fn deduplicate(mut candidates: Vec<AlgoCandidate>) -> Vec<AlgoCandidate> {
        let mut seen = HashSet::with_capacity(candidates.len());
        let mut keep = Vec::with_capacity(candidates.len());
        for item in &candidates {
            keep.push(seen.insert(item.text.as_str()));
        }
        drop(seen);

        let mut keep_iter = keep.into_iter();
        candidates.retain(|_| keep_iter.next().unwrap_or(false));
        candidates
    }

    /// 检查是否在标准通用汉字字符集内（过滤控制符、替换字符及 Unicode 私用区 PUA 字符，保留 CJK 扩展区汉字）
    fn is_standard_chinese_charset(text: &str) -> bool {
        for ch in text.chars() {
            if ch.is_control()
                || ch == '\u{FFFD}'
                || matches!(
                    ch,
                    '\u{E000}'..='\u{F8FF}'
                        | '\u{F0000}'..='\u{FFFFD}'
                        | '\u{100000}'..='\u{10FFFD}'
                )
            {
                return false;
            }
        }
        true
    }

    /// 挂载拼音注释
    pub(crate) fn decorate_comments(candidates: &mut [AlgoCandidate]) {
        for candidate in candidates.iter_mut() {
            if candidate.comment.is_none() && !candidate.pinyin.is_empty() {
                candidate.comment = Some(format!("[{}]", candidate.pinyin));
            }
        }
    }

    /// 分页提取
    fn paginate(
        candidates: Vec<AlgoCandidate>,
        page_size: usize,
        page_index: usize,
    ) -> Vec<AlgoCandidate> {
        let size = if page_size == 0 { 7 } else { page_size };
        let start = page_index.saturating_mul(size);
        if start >= candidates.len() {
            return Vec::new();
        }
        candidates.into_iter().skip(start).take(size).collect()
    }
}

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
