//! 轻量级 2-gram 统计语言模型与平滑算法 (Bigram Language Model)
//!
//! # 设计原理
//! - **实现初衷**：由相邻二元词对转移概率直接主导路径寻优，根除长句输入时同音词搭配失调（如“清华大雪” vs “清华大学”）。
//! - **核心优势**：优先命中紧凑二进制 Bigram 转移矩阵，未命中时平滑回退（Back-off）至单字似然与内置规则。
//! - **代价与局限**：内置回退规则覆盖词对有限，完整生产环境依赖外部 Bigram 统计表。

use crate::ranking_weights::DecoderWeights;
use crate::table::LexiconTable;

/// 轻量级 2-gram 统计语言模型与平滑算法
#[derive(Debug, Default)]
pub struct BigramLanguageModel;

impl BigramLanguageModel {
    /// 计算从前驱词 `prev_word` 转移到当前词 `curr_word` 的联合对数似然得分
    pub fn transition_score(
        prev_word: &str,
        curr_word: &str,
        curr_unigram: i64,
        table: &LexiconTable,
    ) -> i64 {
        let has_bigram = !prev_word.is_empty() && table.compact_bigram.is_some();
        let prev_id = has_bigram.then(|| table.get_word_id(prev_word)).flatten();
        let curr_id = has_bigram.then(|| table.get_word_id(curr_word)).flatten();
        let char_len = curr_word.chars().count() as i64;
        Self::transition_score_cached(
            (prev_word, prev_id),
            (curr_word, curr_id, char_len),
            curr_unigram,
            table,
        )
    }

    /// 使用预解析的词表 ID 与字符长度计算状态转移得分，消除内层循环重复查表与字符遍历
    #[inline]
    pub fn transition_score_cached(
        prev: (&str, Option<u32>),
        curr: (&str, Option<u32>, i64),
        curr_unigram: i64,
        table: &LexiconTable,
    ) -> i64 {
        Self::transition_score_with_weights(
            prev,
            curr,
            curr_unigram,
            (table, &DecoderWeights::default()),
        )
    }

    /// 基于可配置权重参数计算二元转移对数得分
    #[inline]
    pub fn transition_score_with_weights(
        prev: (&str, Option<u32>),
        curr: (&str, Option<u32>, i64),
        curr_unigram: i64,
        context: (&LexiconTable, &DecoderWeights),
    ) -> i64 {
        let (table, weights) = context;
        let (prev_word, prev_id) = prev;
        let (curr_word, curr_id, curr_char_len) = curr;
        let length_bonus = (curr_char_len - 1).saturating_mul(weights.length_bonus_per_char);

        let mix = weights.v3_unigram_mix_ratio.clamp(0, 10);
        let effective_unigram = match (&table.compact_bigram, curr_id) {
            (Some(bg), Some(cid)) if bg.version >= 3 => bg
                .get_unigram_score(cid)
                .map_or(curr_unigram, |u| (u * mix + curr_unigram * (10 - mix)) / 10),
            _ => curr_unigram,
        };

        if prev_word.is_empty() {
            return effective_unigram + length_bonus - weights.base_word_penalty;
        }

        let bigram_bonus = match (&table.compact_bigram, prev_id, curr_id) {
            (Some(bg), Some(pid), Some(cid)) => {
                if let Some(hit) = bg.get_affinity_by_id(pid, cid) {
                    hit
                } else if bg.version >= 3 {
                    Self::v3_backoff_affinity(bg, pid, weights.v3_backoff_default)
                } else {
                    Self::estimate_bigram_affinity_with_smoothing(
                        prev_word,
                        curr_word,
                        weights.multi_char_bigram_smoothing,
                    )
                }
            }
            _ => Self::estimate_bigram_affinity_with_smoothing(
                prev_word,
                curr_word,
                weights.multi_char_bigram_smoothing,
            ),
        };

        effective_unigram + length_bonus + bigram_bonus - weights.base_word_penalty
    }

    /// v3 绝对折扣动态回退亲和度：纯粹由前驱词真实出度回退权重决定
    #[inline]
    fn v3_backoff_affinity(
        bg: &crate::bigram::CompactMmapBigram,
        prev_id: u32,
        default_backoff: i64,
    ) -> i64 {
        bg.get_backoff_weight(prev_id).unwrap_or(default_backoff)
    }

    /// 按指定平滑分估算二元词对的接续亲和度
    #[inline]
    pub fn estimate_bigram_affinity_with_smoothing(
        prev: &str,
        curr: &str,
        multi_char_smoothing: i64,
    ) -> i64 {
        if prev.chars().count() >= 2 && curr.chars().count() >= 2 {
            multi_char_smoothing
        } else {
            0
        }
    }

    /// 估算二元词对的接续亲和度（未挂载大语料模型时的通用词长平滑回退）
    pub fn estimate_bigram_affinity(prev: &str, curr: &str) -> i64 {
        Self::estimate_bigram_affinity_with_smoothing(prev, curr, 4_000)
    }
}
