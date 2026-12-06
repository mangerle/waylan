//! 宿主应用词频亲和度与退格负反馈学习子模型
//!
//! # 设计原理
//! - **实现初衷**：不同应用（如代码编辑器、终端、社交软件）的用词分布差异显著；
//!   同时用户上屏后立即退格改字代表明确的负反馈信号，需要快速降权并支持时间衰减自愈。
//! - **核心优势**：按 `app_id` 与 `reading` 隔离记录，采用 30 天（亲和度）和 14 天（负反馈）
//!   指数半衰期衰减，且用户后续主动重新选择被拒词时自动清除负反馈惩罚。
//! - **代价与局限**：负反馈按 `(reading, text)` 精确匹配，需结合前端 20 秒退格改字窗口触发。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::UserAdaptiveModel;

/// 宿主应用词频亲和度记录
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserAppAffinityEntry {
    /// 在该应用下的累计上屏次数
    pub count: u32,
    /// 最后一次使用的时间戳（秒级 UNIX 时间）
    pub last_used_timestamp: u64,
}

/// 退格改字负反馈记录
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserNegativeFeedbackEntry {
    /// 被退格拒绝的次数
    pub count: u32,
    /// 最后一次触发退格拒绝的时间戳（秒级 UNIX 时间）
    pub last_used_timestamp: u64,
}

impl UserAdaptiveModel {
    /// 规范化宿主应用标识（去空白并转为小写，空串返回 None）
    #[inline]
    pub(crate) fn normalize_app_id(app_id: &str) -> Option<String> {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_ascii_lowercase())
        }
    }

    /// 记录一次在指定宿主应用下的词条上屏亲和度（支持 30 天半衰期衰减）
    pub fn record_app_affinity(&mut self, app_id: &str, text: &str, current_timestamp: u64) {
        let Some(norm_app) = Self::normalize_app_id(app_id) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.max_timestamp = self.max_timestamp.max(current_timestamp);
        let word_map = self.app_affinity.entry(norm_app).or_default();
        let entry = word_map
            .entry(text.to_string())
            .or_insert(UserAppAffinityEntry {
                count: 0,
                last_used_timestamp: current_timestamp,
            });
        let decayed = Self::decayed_count(
            entry.count,
            entry.last_used_timestamp,
            current_timestamp,
            30.0,
        )
        .round() as u32;
        entry.count = decayed.saturating_add(1);
        entry.last_used_timestamp = entry.last_used_timestamp.max(current_timestamp);
    }

    /// 预取指定宿主应用对应的词条亲和度映射表（空表直接短路，避免热路径重复小写规范化堆分配）
    pub fn app_affinity_map(&self, app_id: &str) -> Option<&HashMap<String, UserAppAffinityEntry>> {
        if self.app_affinity.is_empty() {
            return None;
        }
        let norm_app = Self::normalize_app_id(app_id)?;
        self.app_affinity.get(&norm_app)
    }

    /// 在已预取的宿主应用映射表上计算词条亲和度加分（零堆分配热路径版本）
    #[inline]
    pub fn app_affinity_boost_in_map(
        word_map: &HashMap<String, UserAppAffinityEntry>,
        text: &str,
        current_timestamp: u64,
    ) -> i64 {
        let Some(entry) = word_map.get(text) else {
            return 0;
        };
        let decayed = Self::decayed_count(
            entry.count,
            entry.last_used_timestamp,
            current_timestamp,
            30.0,
        );
        let raw_boost = ((1.0 + decayed).ln() * 14_000.0) as i64;
        raw_boost.min(32_000)
    }

    /// 查询宿主应用亲和度对当前词条的加分（封顶 `32_000`）
    pub fn app_affinity_boost_score(
        &self,
        app_id: &str,
        text: &str,
        current_timestamp: u64,
    ) -> i64 {
        let Some(word_map) = self.app_affinity_map(app_id) else {
            return 0;
        };
        Self::app_affinity_boost_in_map(word_map, text, current_timestamp)
    }

    /// 记录一次退格改字负反馈（14 天半衰期衰减）
    pub fn record_negative_feedback(
        &mut self,
        reading: &str,
        rejected: &str,
        current_timestamp: u64,
    ) {
        if reading.is_empty() || rejected.is_empty() {
            return;
        }
        self.max_timestamp = self.max_timestamp.max(current_timestamp);
        let word_map = self
            .negative_feedback
            .entry(reading.to_string())
            .or_default();
        let entry = word_map
            .entry(rejected.to_string())
            .or_insert(UserNegativeFeedbackEntry {
                count: 0,
                last_used_timestamp: current_timestamp,
            });
        let decayed = Self::decayed_count(
            entry.count,
            entry.last_used_timestamp,
            current_timestamp,
            14.0,
        )
        .round() as u32;
        entry.count = decayed.saturating_add(1);
        entry.last_used_timestamp = entry.last_used_timestamp.max(current_timestamp);
    }

    /// 记录一次对称退格改字反馈：惩罚 `rejected` 同时奖励用户改选的 `preferred`
    ///
    /// 对“单字同音替换”做惩罚豁免（仅奖励 `preferred`），防止误伤高频单字（如 `的`/`是`/`在`）。
    pub fn record_symmetric_feedback(
        &mut self,
        reading: &str,
        rejected: &str,
        preferred: &str,
        current_timestamp: u64,
    ) {
        if reading.is_empty()
            || rejected.is_empty()
            || preferred.is_empty()
            || rejected == preferred
        {
            return;
        }
        let both_single_char = rejected.chars().count() == 1 && preferred.chars().count() == 1;
        if !both_single_char {
            self.record_negative_feedback(reading, rejected, current_timestamp);
        }
        self.record_commit(preferred, reading, current_timestamp);
    }

    /// 当用户后续主动再次选择某个词条时，清除其在该拼音下的退格负反馈惩罚
    pub fn clear_negative_feedback(&mut self, reading: &str, text: &str) -> bool {
        let Some(word_map) = self.negative_feedback.get_mut(reading) else {
            return false;
        };
        let removed = word_map.remove(text).is_some();
        if word_map.is_empty() {
            self.negative_feedback.remove(reading);
        }
        removed
    }

    /// 查询退格负反馈对当前候选词的惩罚分（封顶 `800_000`，单次退格即可使误选高频词让位）
    pub fn negative_feedback_penalty_score(
        &self,
        reading: &str,
        text: &str,
        current_timestamp: u64,
    ) -> u32 {
        let Some(entry) = self
            .negative_feedback
            .get(reading)
            .and_then(|word_map| word_map.get(text))
        else {
            return 0;
        };
        let decayed = Self::decayed_count(
            entry.count,
            entry.last_used_timestamp,
            current_timestamp,
            14.0,
        );
        let penalty = ((1.0 + decayed).ln() * 300_000.0) as u32;
        penalty.min(800_000)
    }

    /// 合并另一个模型的应用亲和度与负反馈记录
    pub(super) fn merge_affinity_and_feedback(&mut self, other: &Self) {
        for (app_id, word_map) in &other.app_affinity {
            let dst: &mut HashMap<String, UserAppAffinityEntry> =
                self.app_affinity.entry(app_id.clone()).or_default();
            for (word, entry) in word_map {
                self.max_timestamp = self.max_timestamp.max(entry.last_used_timestamp);
                dst.entry(word.clone())
                    .and_modify(|existing| {
                        existing.count = existing.count.saturating_add(entry.count);
                        existing.last_used_timestamp =
                            existing.last_used_timestamp.max(entry.last_used_timestamp);
                    })
                    .or_insert(*entry);
            }
        }
        for (reading, word_map) in &other.negative_feedback {
            let dst: &mut HashMap<String, UserNegativeFeedbackEntry> =
                self.negative_feedback.entry(reading.clone()).or_default();
            for (word, entry) in word_map {
                self.max_timestamp = self.max_timestamp.max(entry.last_used_timestamp);
                dst.entry(word.clone())
                    .and_modify(|existing| {
                        existing.count = existing.count.saturating_add(entry.count);
                        existing.last_used_timestamp =
                            existing.last_used_timestamp.max(entry.last_used_timestamp);
                    })
                    .or_insert(*entry);
            }
        }
    }

    /// 遗忘指定词条在所有应用亲和度与负反馈表中的关联记录
    pub(super) fn forget_affinity_and_feedback(&mut self, text: &str) -> bool {
        let mut removed = false;
        for word_map in self.app_affinity.values_mut() {
            if word_map.remove(text).is_some() {
                removed = true;
            }
        }
        self.app_affinity.retain(|_, m| !m.is_empty());

        for word_map in self.negative_feedback.values_mut() {
            if word_map.remove(text).is_some() {
                removed = true;
            }
        }
        self.negative_feedback.retain(|_, m| !m.is_empty());
        removed
    }

    /// 通用指数半衰期衰减计算
    #[inline]
    fn decayed_count(count: u32, last_ts: u64, now_ts: u64, half_life_days: f64) -> f64 {
        let elapsed_days = now_ts.saturating_sub(last_ts) as f64 / 86_400.0;
        count as f64 * (0.5_f64).powf(elapsed_days / half_life_days)
    }
}
