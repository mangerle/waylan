//! 四阶段候选排序统一权重模型 (`RankingWeightsProfile`)
//!
//! # 设计原理
//! - **实现初衷**：将原本分散在束搜索解码器、Bigram 语言模型、候选召回器、16 维线性重排器与
//!   流水线编排中的硬编码权重与阈值常数统一收口为单一分层强类型配置，彻底消除量纲黑盒与调参漂移。
//! - **核心优势**：
//!   1. 四阶段（解码 / 召回 / 重排 / 流水线）权重各归其位且全部支持 `#[serde(default)]` 反序列化容错；
//!   2. 与既有可训练超参 [`ScoringWeights`] 无缝桥接，`eval_bench` 与线上配置文件零迁移成本；
//!   3. 默认值严格对齐现网线上基线，确保零行为退化。
//! - **代价与局限**：因 `RerankWeights` 包含浮点权重，`RankingWeightsProfile` 实现 `PartialEq` 而非 `Eq`。

use serde::{Deserialize, Serialize};

use crate::decoder::ScoringWeights;

/// 阶段一：束搜索解码与语言模型打分权重
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecoderWeights {
    /// 切词惩罚基准（默认 18_000）
    pub base_word_penalty: i64,
    /// 多字词长度奖励系数（每多一个汉字增加的得分，默认 16_000）
    pub length_bonus_per_char: i64,
    /// 尾部半成品补全惩罚扣分（默认 50）
    pub partial_extension_penalty: u32,
    /// 纠错路径代价缩放倍率（默认 77）
    pub typo_cost_penalty: u32,
    /// 用户自适应词频提权缩放倍率（千分比，1000 表示 1.0x）
    pub user_boost_scale_permille: u32,
    /// v3 Bigram unigram 混合占比（0..=10，默认 3，即 `u*3 + curr*7`）
    pub v3_unigram_mix_ratio: i64,
    /// v3 Bigram 回退默认亲和度（默认 -2_000）
    pub v3_backoff_default: i64,
    /// 多字词接续平滑回退加分（默认 4_000）
    pub multi_char_bigram_smoothing: i64,
    /// 每次容错的固定基础惩罚分（默认 4_500）
    pub typo_base_penalty: i64,
    /// 混简拼路径的固定基础惩罚分（默认 8_000）
    pub initial_mix_penalty: i64,
    /// 末尾半成品补全的固定基础惩罚分（默认 2_500）
    pub partial_tail_base_penalty: i64,
    /// 纠错与简拼混合路径复合惩罚分（默认 36_000）
    pub typo_initial_compound_penalty: i64,
    /// 多次独立纠错的非线性额外惩罚（默认 12_000）
    pub multi_typo_penalty: i64,
    /// 束搜索对数似然平移至正整数域的安全偏置（默认 200_000）
    pub positive_score_offset: i64,
    /// 无分隔符连续英文拆分惩罚（默认 18_000）
    pub consecutive_english_split_penalty: i64,
    /// 词典中判定为高频技术词的最低词频阈值（默认 70_000）
    pub tech_word_min_freq: u32,
    /// 静态词频对数似然缩放倍率（默认 1_200.0）
    pub unigram_log_scale: f64,
}

impl Default for DecoderWeights {
    fn default() -> Self {
        let sw = ScoringWeights::default();
        Self {
            base_word_penalty: sw.base_word_penalty,
            length_bonus_per_char: sw.length_bonus_per_char,
            partial_extension_penalty: sw.partial_extension_penalty,
            typo_cost_penalty: sw.typo_cost_penalty,
            user_boost_scale_permille: sw.user_boost_scale_permille,
            v3_unigram_mix_ratio: 3,
            v3_backoff_default: -2_000,
            multi_char_bigram_smoothing: 4_000,
            typo_base_penalty: 4_500,
            initial_mix_penalty: 8_000,
            partial_tail_base_penalty: 2_500,
            typo_initial_compound_penalty: 36_000,
            multi_typo_penalty: 12_000,
            positive_score_offset: 200_000,
            consecutive_english_split_penalty: 18_000,
            tech_word_min_freq: 70_000,
            unigram_log_scale: 1_200.0,
        }
    }
}

impl DecoderWeights {
    /// 将可训练超参 [`ScoringWeights`] 同步覆盖到解码权重子集
    pub fn apply_scoring_weights(&mut self, sw: &ScoringWeights) {
        self.base_word_penalty = sw.base_word_penalty;
        self.length_bonus_per_char = sw.length_bonus_per_char;
        self.partial_extension_penalty = sw.partial_extension_penalty;
        self.typo_cost_penalty = sw.typo_cost_penalty;
        self.user_boost_scale_permille = sw.user_boost_scale_permille;
    }

    /// 导出兼容 [`ScoringWeights`] 的 5 维核心超参
    pub fn to_scoring_weights(&self) -> ScoringWeights {
        ScoringWeights {
            base_word_penalty: self.base_word_penalty,
            length_bonus_per_char: self.length_bonus_per_char,
            partial_extension_penalty: self.partial_extension_penalty,
            typo_cost_penalty: self.typo_cost_penalty,
            user_boost_scale_permille: self.user_boost_scale_permille,
        }
    }
}

/// 阶段二：候选召回与用户自适应加权边界配置
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecallWeights {
    /// 混简拼半成品弱分降档阈值（默认 100）
    pub weak_score_threshold: u32,
    /// 半成品复合非精确路径降档边代价阈值（默认 110）
    pub high_edge_cost_threshold: u32,
    /// 非精确路径用户历史提权缩减除数（默认 4）
    pub non_exact_user_boost_divisor: u32,
    /// 未开模糊音时模糊整词兜底领先阈值（默认 6_000）
    pub fuzzy_fallback_lead: i64,
    /// 模糊音兜底整词最低静态词频门槛（默认 500）
    pub fuzzy_fallback_min_freq: u32,
}

impl Default for RecallWeights {
    fn default() -> Self {
        Self {
            weak_score_threshold: 100,
            high_edge_cost_threshold: 110,
            non_exact_user_boost_divisor: 4,
            fuzzy_fallback_lead: 6_000,
            fuzzy_fallback_min_freq: 500,
        }
    }
}

/// 阶段三：16 维线性特征重排权重参数（支持序列化持久化与 Pairwise 训练校准）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RerankWeights {
    /// 16 维特征线性系数
    pub weights: [f64; 16],
    /// 线性特征分映射到整型候选分的缩放倍率（默认 500.0）
    pub score_scale: f64,
}

impl Default for RerankWeights {
    fn default() -> Self {
        Self {
            weights: [
                2.5,  // coverage_ratio
                3.0,  // is_full_coverage
                6.0,  // is_exact_word
                5.5,  // is_user_history
                4.0,  // is_rule_norm
                3.5,  // is_sentence
                1.5,  // is_acronym
                0.8,  // is_typo
                -1.5, // is_partial
                1.2,  // char_len_norm
                1.8,  // base_score_norm
                1.0,  // is_multi_char_phrase
                0.4,  // has_english_mix
                -0.6, // is_single_char
                -1.2, // has_typo_comment
                -0.8, // has_mixed_comment
            ],
            score_scale: 500.0,
        }
    }
}

/// 阶段四：流水线档位竞争、扩展编排与插槽位置权重
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PipelineWeights {
    /// 非法音节输入下 1-edit 纠错领先正常句法所需的最小分差（默认 1_000）
    pub single_typo_lead_threshold: u32,
    /// 合法音节输入下 1-edit 纠错覆盖非精确句所需的分差（默认 20_000）
    pub single_typo_override_threshold: u32,
    /// 前缀音节词混排时保留的头部全长词数量（默认 3）
    pub prefix_blend_full_word_keep: usize,
    /// 实时 Emoji 推荐插入槽位索引（0-indexed，默认 2 即第 3 候选位）
    pub emoji_slot_index: usize,
}

impl Default for PipelineWeights {
    fn default() -> Self {
        Self {
            single_typo_lead_threshold: 1_000,
            single_typo_override_threshold: 20_000,
            prefix_blend_full_word_keep: 3,
            emoji_slot_index: 2,
        }
    }
}

/// 统一的四阶段候选排序权重配置全集
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RankingWeightsProfile {
    /// 阶段一：解码与语言模型权重
    pub decoder: DecoderWeights,
    /// 阶段二：召回与自适应边界权重
    pub recall: RecallWeights,
    /// 阶段三：16 维线性特征重排权重
    pub rerank: RerankWeights,
    /// 阶段四：流水线档位竞争与位置编排权重
    pub pipeline: PipelineWeights,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AlgoConfig;

    #[test]
    fn test_ranking_weights_profile_defaults_and_scoring_override() {
        let mut cfg = AlgoConfig::default();
        let eff = cfg.effective_decoder_weights();
        assert_eq!(eff, DecoderWeights::default());
        assert_eq!(eff.base_word_penalty, 18_000);
        assert_eq!(eff.length_bonus_per_char, 16_000);
        assert_eq!(eff.positive_score_offset, 200_000);
        assert_eq!(cfg.ranking_weights.recall.fuzzy_fallback_lead, 6_000);
        assert_eq!(cfg.ranking_weights.rerank.score_scale, 500.0);
        assert_eq!(cfg.ranking_weights.pipeline.emoji_slot_index, 2);

        // 外部通过 scoring_weights 注入训练超参时应平滑覆盖 effective_decoder_weights
        cfg.scoring_weights.base_word_penalty = 22_000;
        let overridden = cfg.effective_decoder_weights();
        assert_eq!(overridden.base_word_penalty, 22_000);
        assert_eq!(overridden.length_bonus_per_char, 16_000);
    }
}
