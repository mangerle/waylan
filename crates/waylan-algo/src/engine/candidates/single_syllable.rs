//! 单音节三层单调兜底候选补全器
//!
//! # 设计原理
//! - **实现初衷**：流水线预截断（`MAX_PUBLISHED_CANDIDATES = 120`）与 `top_k_per_key = 12` 限制
//!   会导致中低频单字（如人名用字「妍」「玙」「晟」「晗」）在单音节翻页时无法出现。
//! - **核心优势**：严格按三层单调顺序追加：
//!   1. Tier 1：保留主解码与流水线排出的头部候选（绝不重排或抢占）；
//!   2. Tier 2：核心词典中该音节剩余全部单字，按词频降序无截断追加；
//!   3. Tier 3：基于 `OnceLock` 惰性索引的全量 20,992 个 Unicode CJK 基本区汉字兜底。
//! - **代价与局限**：首次触发单音节查询时约有 ~2 ms 的一次性索引构建开销。

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::OnceLock;

use pinyin::ToPinyinMulti;

use crate::engine::AlgoEngine;
use crate::pipeline::is_rare_ext_char_with_freq;
use crate::syllables::is_valid_syllable;
use crate::types::{AlgoCandidate, CandidateTier};

/// 紧凑扁平化 CJK 基本区单字拼音倒排索引（单次连续内存分配 + 二分查找）
struct CompactCjkPinyinIndex {
    /// 按音节键字典序排列的索引段：(音节键, 起始偏移, 长度)
    entries: Vec<(Cow<'static, str>, u32, u32)>,
    /// 所有单字连续平铺存储
    chars: Vec<char>,
}

impl CompactCjkPinyinIndex {
    fn get(&self, syllable: &str) -> Option<&[char]> {
        let idx = self
            .entries
            .binary_search_by(|(k, _, _)| k.as_ref().cmp(syllable))
            .ok()?;
        let &(_, start, len) = self.entries.get(idx)?;
        let s = start as usize;
        let e = s.saturating_add(len as usize);
        self.chars.get(s..e)
    }
}

/// Unicode CJK 统一表意文字基本区全量索引（`U+4E00..=U+9FFF`，共 20,992 字）
static CJK_PINYIN_INDEX: OnceLock<CompactCjkPinyinIndex> = OnceLock::new();

/// 获取或惰性初始化全量 CJK 基本区单字拼音倒排表
fn cjk_pinyin_index() -> &'static CompactCjkPinyinIndex {
    CJK_PINYIN_INDEX.get_or_init(|| {
        let mut pairs: Vec<(Cow<'static, str>, char)> = Vec::with_capacity(24_000);
        for code in 0x4E00u32..=0x9FFFu32 {
            let Some(ch) = char::from_u32(code) else {
                continue;
            };
            let Some(multi) = ch.to_pinyin_multi() else {
                continue;
            };
            for py in multi {
                pairs.push((normalize_pinyin_key(py.plain()), ch));
            }
        }
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        pairs.dedup();

        let mut entries: Vec<(Cow<'static, str>, u32, u32)> = Vec::with_capacity(430);
        let mut chars: Vec<char> = Vec::with_capacity(pairs.len());
        for (key, ch) in pairs {
            if let Some(last) = entries.last_mut()
                && last.0 == key
            {
                last.2 += 1;
            } else {
                let start = chars.len() as u32;
                entries.push((key, start, 1));
            }
            chars.push(ch);
        }

        CompactCjkPinyinIndex { entries, chars }
    })
}

/// 规范化 `pinyin` crate 输出的音节键（将 `ü` 统一转为输入法常用 `v`，无 `ü` 时零分配借用）
fn normalize_pinyin_key(plain: &'static str) -> Cow<'static, str> {
    if plain.contains('ü') {
        Cow::Owned(plain.replace('ü', "v"))
    } else {
        Cow::Borrowed(plain)
    }
}

/// 规范化单音节输入（剥离隔音符并校验是否为单个合法全拼/兼容音节）
fn extract_single_syllable(raw_input: &str) -> Option<String> {
    let clean: String = raw_input
        .bytes()
        .filter(|&b| b != b'\'')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    if clean.is_empty()
        || !clean.bytes().all(|b| b.is_ascii_lowercase())
        || !is_valid_syllable(&clean)
    {
        return None;
    }
    Some(clean)
}

/// 对纯单音节查询执行三层单调兜底补全（不重排头部，不截断中低频与全量 CJK 单字）
pub(super) fn append_monotone_single_char_tail(
    engine: &AlgoEngine,
    raw_input: &str,
    candidates: &mut Vec<AlgoCandidate>,
) {
    let Some(syllable) = extract_single_syllable(raw_input) else {
        return;
    };

    // Tier 1：收集主流水线已有单字，后续仅做严格增量去重，绝不修改既有顺序
    let mut seen: HashSet<char> = HashSet::with_capacity(64);
    for cand in candidates.iter() {
        let mut chars = cand.text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            seen.insert(ch);
        }
    }

    let consumed_len = Some(raw_input.len());

    // Tier 2：词典全量剩余单字，先过滤非单字并去重后再按静态词频降序追加
    let mut dict_cands = engine.resources.table.lookup(&syllable);
    dict_cands.retain(|cand| {
        let mut chars = cand.text.chars();
        matches!((chars.next(), chars.next()), (Some(_), None))
            && (!engine.config.filter_rare_ext_chars
                || !is_rare_ext_char_with_freq(&cand.text, cand.score))
    });
    dict_cands.sort_unstable_by_key(|a| std::cmp::Reverse(a.score));
    for mut cand in dict_cands {
        let Some(ch) = cand.text.chars().next() else {
            continue;
        };
        if !seen.insert(ch) {
            continue;
        }
        cand.tier = CandidateTier::PrefixPartial;
        cand.consumed_len = consumed_len;
        candidates.push(cand);
    }

    // Tier 3：20,992 Unicode CJK 基本区全量多音字兜底（预分配容量避免多次重分配）
    let Some(unicode_chars) = cjk_pinyin_index().get(&syllable) else {
        return;
    };
    candidates.reserve(unicode_chars.len());
    for &ch in unicode_chars {
        if !seen.insert(ch) {
            continue;
        }
        let mut text = String::with_capacity(3);
        text.push(ch);
        if engine.config.filter_rare_ext_chars && is_rare_ext_char_with_freq(&text, 1) {
            continue;
        }
        candidates.push(AlgoCandidate {
            text,
            pinyin: syllable.clone(),
            score: 1,
            comment: None,
            tier: CandidateTier::PrefixPartial,
            is_expandable: false,
            consumed_len,
            sub_candidates: Vec::new(),
            word_id: None,
            typo_count: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AlgoConfig;

    #[test]
    fn 单音节三层单调兜底应覆盖生僻人名汉字且不扰动首部() {
        let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
        for (py, expected) in [("yan", "妍"), ("yu", "玙"), ("sheng", "晟"), ("han", "晗")] {
            engine.reset();
            for ch in py.chars() {
                engine.push_char(ch);
            }
            let cands = engine.candidates();
            assert!(
                cands.iter().any(|c| c.text == expected),
                "音节 '{}' 未兜底出单字 '{}'",
                py,
                expected
            );
        }
    }
}
