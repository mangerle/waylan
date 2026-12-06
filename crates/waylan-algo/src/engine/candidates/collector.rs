//! 基于统一束搜索解码结果的候选词收集与提权器
//!
//! # 设计原理
//! - **实现初衷**：直接消费 `PositionalBeamDecoder` 产出的整词、整句与句首词段，
//!   统一完成专名保护、纯简拼缩写兜底、首音节单字补全与用户自适应学习提权。
//! - **核心优势**：彻底消除旧版多路冗余查表与孤立纠错猜测的冲突，所有变体共享同一份束搜索结果。
//! - **代价与局限**：整词单键默认拉取 Top-12，冷门同音单字由首音节单字兜底补全。

#[path = "reranker.rs"]
mod reranker;

use crate::decoder::alias::is_habitual_alias_key;
use crate::decoder::{
    BigramLanguageModel, DecodeResult, PhraseMatch, SyllableLattice, score_phrase_match,
    to_positive_score_with_offset,
};
use crate::engine::AlgoEngine;
use crate::pipeline::is_rare_ext_char_with_freq;
use crate::table::extract_raw_score;
use crate::types::{AlgoCandidate, CandidateTier};

/// 判断解码结果中是否存在全覆盖的严格精确整词锚点
///
/// 仅当整词表直接命中严格全拼精确词（`is_exact_all`）时才在收集阶段过滤容错候选，
/// 避免“低频单字乱拼句”或“末尾半成品句”误充当干净锚点并将高分 1-edit 纠错词一刀切出候选列表。
#[inline]
fn has_clean_decode_anchor(decode: &DecodeResult) -> bool {
    decode.whole_words.iter().any(|m| m.is_exact_all)
}

/// 检查规范拼音（忽略隔音符）是否与用户输入的对应切片存在拼音差异
#[inline]
fn is_pinyin_different_from_raw(pinyin: &str, raw: &str) -> bool {
    let p_iter = pinyin.bytes().filter(|&b| b != b'\'');
    let r_iter = raw.bytes().filter(|&b| b != b'\'');
    !p_iter.eq(r_iter)
}

impl AlgoEngine {
    /// 从统一解码结果及用户词库收集全量候选词到复用缓冲区
    pub(crate) fn collect_all_raw_candidates_into(
        &self,
        lattice: &SyllableLattice,
        decode: &DecodeResult,
        all_candidates: &mut Vec<AlgoCandidate>,
    ) {
        all_candidates.clear();
        let raw_input = self.composition.as_str();

        // 1. 专名保护与受保护实体匹配
        if let Some(protected) = self.resources.entity_manager.match_exact(raw_input) {
            all_candidates.push(AlgoCandidate {
                text: protected,
                pinyin: raw_input.to_string(),
                score: u32::MAX / 2,
                comment: None,
                tier: CandidateTier::ProtectedEntity,
                is_expandable: false,
                consumed_len: Some(raw_input.len()),
                sub_candidates: Vec::new(),
                word_id: None,
                typo_count: 0,
            });
        }

        // 2. 收集统一束搜索整词匹配
        self.collect_whole_word_candidates(raw_input, decode, all_candidates);

        // 3. 收集统一束搜索整句与句首词段（确保长句第 2 候选位稳定出现句首词段）
        self.collect_sentence_and_head_candidates(raw_input, decode, all_candidates);

        // 4. 用户自适应词典匹配
        self.collect_user_adaptive_candidates(raw_input, decode, all_candidates);

        // 5. 纯简拼缩写与单声母/首音节单字兜底补全
        self.collect_acronym_and_single_char_fallbacks(raw_input, lattice, all_candidates);

        // 5.5 未开启模糊音时，针对明显误拼的高频常用整词提供模糊音兜底（如 zidao -> 知道）
        self.collect_fuzzy_fallback_candidates(raw_input, decode, all_candidates);

        // 6. 叠加用户自适应词频权重、词对权重与上一轮上屏上下文
        self.apply_user_and_context_boost(all_candidates);

        // 7. 基于多维特征线性重排器统一校准候选得分
        reranker::CandidateReranker::rerank_with_weights(
            raw_input,
            all_candidates,
            &self.config.ranking_weights.rerank,
        );
    }

    /// 收集覆盖全输入的整词候选（精确整词、混简拼整词、半成品整词、容错整词）
    fn collect_whole_word_candidates(
        &self,
        raw_input: &str,
        decode: &DecodeResult,
        out: &mut Vec<AlgoCandidate>,
    ) {
        let has_exact_whole_or_sentence = decode.whole_words.iter().any(|m| m.is_exact_all)
            || decode.sentences.iter().any(|s| s.is_exact_all);
        let has_clean_anchor = has_clean_decode_anchor(decode);
        let has_positive_typo_word = decode
            .whole_words
            .iter()
            .any(|m| m.typo_count > 0 && score_phrase_match(m, &self.config.scoring_weights) > 0);

        for pm in &decode.whole_words {
            if pm.typo_count > 0 && has_clean_anchor {
                continue;
            }
            if let Some(cand) = self.phrase_match_to_candidate(
                pm,
                raw_input.len(),
                (has_exact_whole_or_sentence, has_positive_typo_word),
                raw_input,
            ) {
                out.push(cand);
            }
        }
    }

    /// 将 `PhraseMatch` 转换为带精确语义层级的 `AlgoCandidate`
    fn phrase_match_to_candidate(
        &self,
        pm: &PhraseMatch,
        raw_len: usize,
        anchor_flags: (bool, bool),
        raw_input: &str,
    ) -> Option<AlgoCandidate> {
        let (has_exact_anchor, has_positive_typo_word) = anchor_flags;
        let decoder_weights = self.config.effective_decoder_weights();
        let recall_weights = &self.config.ranking_weights.recall;
        let mut weighted = score_phrase_match(pm, &decoder_weights.to_scoring_weights());
        if let Some(prev) = self.composition.last_commit_context() {
            let bigram_bonus = self
                .resources
                .table
                .get_bigram_affinity(prev, &pm.word)
                .unwrap_or_else(|| BigramLanguageModel::estimate_bigram_affinity(prev, &pm.word));
            weighted = weighted.saturating_add(bigram_bonus);
        }
        let score = to_positive_score_with_offset(weighted, decoder_weights.positive_score_offset);

        let (tier, comment) = if pm.is_exact_all {
            (CandidateTier::ExactWord, None)
        } else if pm.typo_count > 0 {
            // 物理按键纠错：使用空字符串标记延迟格式化，避免在 Top-N 截断前分配大量注音字符串
            (CandidateTier::TypoCorrection, Some(String::new()))
        } else if pm.has_initial {
            let tier = if pm.has_partial_tail
                && has_positive_typo_word
                && score <= recall_weights.weak_score_threshold
            {
                CandidateTier::PrefixPartial
            } else {
                CandidateTier::SentenceViterbi
            };
            // 混拼候选：延迟至流水线截断后再格式化 (pinyin)
            let comment = if is_pinyin_different_from_raw(&pm.matched_key, raw_input) {
                Some(String::new())
            } else {
                None
            };
            (tier, comment)
        } else if pm.has_partial_tail {
            // 同时包含半成品补全与模糊音/规则归一等额外非精确转换的复合猜测路径降档处理，
            // 避免类似 zhe'g 下“责怪”压过精确全覆盖简拼词“这跟/这根”。
            let tier = if has_exact_anchor || pm.edge_cost > recall_weights.high_edge_cost_threshold
            {
                CandidateTier::PrefixPartial
            } else {
                CandidateTier::SentenceViterbi
            };
            (tier, None)
        } else {
            // 模糊音、习惯音或规则归一：延迟至流水线截断后再格式化 (pinyin)
            let comment = if is_pinyin_different_from_raw(&pm.matched_key, raw_input) {
                Some(String::new())
            } else {
                None
            };
            let tier = CandidateTier::RuleNormalization;
            (tier, comment)
        };

        Some(AlgoCandidate {
            text: pm.word.clone(),
            pinyin: pm.matched_key.to_string(),
            score,
            comment,
            tier,
            is_expandable: false,
            consumed_len: Some(raw_len),
            sub_candidates: Vec::new(),
            word_id: pm.word_id,
            typo_count: pm.typo_count,
        })
    }

    /// 收集整句候选与句首词段
    fn collect_sentence_and_head_candidates(
        &self,
        raw_input: &str,
        decode: &DecodeResult,
        out: &mut Vec<AlgoCandidate>,
    ) {
        let has_clean_anchor = has_clean_decode_anchor(decode);
        let has_positive_typo_word = decode
            .whole_words
            .iter()
            .any(|m| m.typo_count > 0 && score_phrase_match(m, &self.config.scoring_weights) > 0);
        let offset = self
            .config
            .effective_decoder_weights()
            .positive_score_offset;
        let weak_threshold = self.config.ranking_weights.recall.weak_score_threshold;
        for sent in &decode.sentences {
            if sent.typo_count > 0 && has_clean_anchor {
                continue;
            }
            let base_score = to_positive_score_with_offset(sent.score, offset);
            let tier = if sent.typo_count > 0 {
                CandidateTier::TypoCorrection
            } else if sent.has_initial
                && sent.has_partial_tail
                && has_positive_typo_word
                && base_score <= weak_threshold
            {
                CandidateTier::PrefixPartial
            } else {
                CandidateTier::SentenceViterbi
            };
            let comment = if sent.typo_count > 0
                || (sent.word_count <= 1
                    && !sent.is_exact_all
                    && is_pinyin_different_from_raw(&sent.pinyin, raw_input))
            {
                // 延迟至 Top-N 截断后再格式化精简拼音提示
                Some(String::new())
            } else {
                None
            };
            out.push(AlgoCandidate {
                text: sent.text.clone(),
                pinyin: sent.pinyin.clone(),
                score: base_score,
                comment,
                tier,
                is_expandable: false,
                consumed_len: Some(raw_input.len()),
                sub_candidates: Vec::new(),
                word_id: None,
                typo_count: sent.typo_count,
            });
        }

        let top_text = decode.sentences.first().map(|s| s.text.as_str());
        for head in &decode.prefix_heads {
            if top_text == Some(head.text.as_str()) {
                continue;
            }
            // 句首词段属于部分覆盖候选，统一归入 PrefixPartial，由管线在全覆盖排序后进行第 2 位结构化编排
            let head_score = to_positive_score_with_offset(head.score, offset);
            let head_slice = raw_input.get(..head.consumed_len).unwrap_or(raw_input);
            let comment = if is_pinyin_different_from_raw(&head.pinyin, head_slice) {
                Some(format!("({})", head.pinyin))
            } else {
                None
            };
            out.push(AlgoCandidate {
                text: head.text.clone(),
                pinyin: head.pinyin.clone(),
                score: head_score,
                comment,
                tier: CandidateTier::PrefixPartial,
                is_expandable: false,
                consumed_len: Some(head.consumed_len),
                sub_candidates: Vec::new(),
                word_id: None,
                typo_count: 0,
            });
        }
    }

    /// 收集用户自适应自造词与历史高频词汇匹配
    fn collect_user_adaptive_candidates(
        &self,
        raw_input: &str,
        decode: &DecodeResult,
        out: &mut Vec<AlgoCandidate>,
    ) {
        let eval_ts = self.adaptive.last_timestamp;
        let preedit_key = if decode.best_preedit.is_empty() {
            raw_input
        } else {
            decode.best_preedit.as_str()
        };

        let mut user_cands = Vec::new();
        self.adaptive
            .model
            .lookup_user_words_into(preedit_key, eval_ts, &mut user_cands);
        for mut cand in user_cands {
            if self.config.filter_rare_ext_chars
                && is_rare_ext_char_with_freq(&cand.text, cand.score)
            {
                continue;
            }
            cand.tier = CandidateTier::UserHistory;
            cand.consumed_len = Some(raw_input.len());
            out.push(cand);
        }
    }

    /// 叠加用户自适应词频权重、词对权重与上一轮上屏上下文
    fn apply_user_and_context_boost(&self, candidates: &mut [AlgoCandidate]) {
        if !self.config.dynamic_adjust_freq {
            return;
        }
        let eval_ts = self.adaptive.last_timestamp;
        let prev_ctx = self.composition.last_commit_context();
        let active_app = self.active_app.as_deref();
        let raw_input = self.composition.as_str();
        let scale = self
            .config
            .effective_decoder_weights()
            .user_boost_scale_permille as u64;
        let non_exact_divisor = self
            .config
            .ranking_weights
            .recall
            .non_exact_user_boost_divisor
            .max(1);

        for cand in candidates.iter_mut() {
            let before = cand.score;
            self.adaptive.model.apply_boost(cand, eval_ts);
            let boost_delta = cand.score.saturating_sub(before);
            let mut scaled_delta = ((boost_delta as u64 * scale) / 1000) as u32;
            // 非精确全拼路径（简拼/纠错/注释异读）收紧用户历史加权倍率，防止历史单字干扰整句与常规双字词
            if cand.comment.is_some()
                || matches!(
                    cand.tier,
                    CandidateTier::Acronym | CandidateTier::TypoCorrection
                )
            {
                scaled_delta /= non_exact_divisor;
            }
            cand.score = before.saturating_add(scaled_delta);
            if scaled_delta > 0
                && cand.tier == CandidateTier::RuleNormalization
                && is_habitual_alias_key(&cand.pinyin)
            {
                cand.tier = CandidateTier::ExactWord;
            }

            if let Some(prev) = prev_ctx {
                let pair_boost = self
                    .adaptive
                    .model
                    .pair_boost_score(prev, &cand.text, eval_ts);
                if pair_boost > 0 {
                    cand.score = cand.score.saturating_add(pair_boost as u32);
                }
            }

            if let Some(app_id) = active_app {
                let app_boost = self
                    .adaptive
                    .model
                    .app_affinity_boost_score(app_id, &cand.text, eval_ts);
                if app_boost > 0 {
                    cand.score = cand.score.saturating_add(app_boost as u32);
                }
            }

            if cand.tier == CandidateTier::ExactWord {
                let raw_freq = extract_raw_score(cand.score);
                if raw_freq > 0 {
                    cand.score = cand.score.max(raw_freq);
                }
            }

            let neg_by_raw = self
                .adaptive
                .model
                .negative_feedback_penalty_score(raw_input, &cand.text, eval_ts);
            let neg_by_py = if !cand.pinyin.is_empty() && cand.pinyin != raw_input {
                self.adaptive.model.negative_feedback_penalty_score(
                    &cand.pinyin,
                    &cand.text,
                    eval_ts,
                )
            } else {
                0
            };
            let neg_penalty = neg_by_raw.max(neg_by_py);
            if neg_penalty > 0 {
                cand.score = cand.score.saturating_sub(neg_penalty);
            }
        }
    }
}
