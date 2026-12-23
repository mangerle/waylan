//! 前端呈现适配与候选框视图构建模块
//!
//! # 设计原理
//! - **实现初衷**：将对客户端界面契约 [`InputMethodFrontend`] 的刷新、重置与视图状态构建从主按键循环中解耦。
//! - **核心优势**：职责单一，统一根据核心会话与语音管理器的活跃态派生不可变的 [`CandidateBoxState`]。
//! - **代价与局限**：视图状态构建需聚合算法引擎的候选词、网格与语音胶囊条数据。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use waylan_core::CandidateBoxState;

use super::ImeRuntime;
use super::candidate_builder::{CandidateBoxBuildOptions, build_common_candidate_box_state};
use crate::frontend::InputMethodFrontend;

impl ImeRuntime {
    /// 重置会话与焦点上下文（在失焦 FocusOut 或客户端重置时调用）
    pub fn reset_context<F: InputMethodFrontend>(&mut self, frontend: &mut F) {
        if let Some(ref mut vm) = self.voice_manager {
            if vm.is_recording() {
                vm.cancel();
            }
            vm.clear_state();
        }
        self.core.reset_input_state();
        self.last_ui_snapshot_sig = None;
        self.ui_visible = false;
        frontend.hide_candidates();
        frontend.update_preedit("", 0);
    }

    /// 计算当前前端呈现状态快照的轻量指纹（用于同快照零重建）
    fn compute_ui_snapshot_sig(
        &self,
        is_voice: bool,
        preedit_text: &str,
        cursor_pos: usize,
        inline_preedit: bool,
    ) -> Option<u64> {
        // 语音录音或流式识别处于高频实时波形刷新态，不跳过重绘
        if is_voice {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        preedit_text.hash(&mut hasher);
        cursor_pos.hash(&mut hasher);
        inline_preedit.hash(&mut hasher);
        self.core
            .engine
            .config
            .show_pinyin_comment
            .hash(&mut hasher);
        self.core.engine.raw_input().hash(&mut hasher);
        std::mem::discriminant(&self.candidate_index_style).hash(&mut hasher);
        std::mem::discriminant(&self.candidate_orientation).hash(&mut hasher);
        std::mem::discriminant(&self.effective_input_mode()).hash(&mut hasher);
        self.core.page_size().hash(&mut hasher);
        self.core.page_index().hash(&mut hasher);
        self.core.selected_index().hash(&mut hasher);
        self.core.is_grid_expanded().hash(&mut hasher);
        self.core.grid_selected_index().hash(&mut hasher);
        self.core.is_card_expanded().hash(&mut hasher);
        self.core.card_selected_index().hash(&mut hasher);
        let cands = if self.core.is_grid_expanded() {
            let all = self.core.engine.candidates();
            &all[..all.len().min(30)]
        } else {
            self.core.current_page_candidates()
        };
        for cand in cands {
            cand.text.hash(&mut hasher);
            cand.comment.hash(&mut hasher);
            cand.pinyin.hash(&mut hasher);
            cand.is_expandable.hash(&mut hasher);
            cand.sub_candidates.hash(&mut hasher);
        }
        Some(hasher.finish())
    }

    /// 统一刷新前端 UI（包括客户端预编辑与候选框卡片）
    pub fn refresh_frontend_ui<F: InputMethodFrontend>(
        &mut self,
        frontend: &mut F,
        inline_preedit: bool,
    ) {
        let is_voice = self.is_voice_active();
        let is_composing = self.is_composing();

        if !is_voice && !is_composing {
            if self.ui_visible {
                self.ui_visible = false;
                self.last_ui_snapshot_sig = None;
                frontend.hide_candidates();
                frontend.update_preedit("", 0);
            }
            return;
        }

        // 1. 同步预编辑字符串给客户端
        let preedit_text = if is_composing {
            self.core.engine.formatted_preedit()
        } else {
            String::new()
        };
        let cursor_pos = if is_composing {
            self.core.engine.cursor()
        } else {
            0
        };

        let sig = self.compute_ui_snapshot_sig(is_voice, &preedit_text, cursor_pos, inline_preedit);
        if sig.is_some() && sig == self.last_ui_snapshot_sig {
            return;
        }
        self.last_ui_snapshot_sig = sig;

        frontend.update_preedit(&preedit_text, cursor_pos);

        // 2. 构建候选框状态并提交给前端呈现
        let box_state = self.build_candidate_box_state(true, inline_preedit);
        self.ui_visible = true;
        frontend.update_candidates(&box_state);
    }

    /// 构建不可变候选框渲染快照
    pub fn build_candidate_box_state(
        &self,
        is_active: bool,
        inline_preedit: bool,
    ) -> CandidateBoxState {
        let voice_state = self.voice_manager.as_ref().and_then(|vm| vm.render_state());

        build_common_candidate_box_state(
            &self.core.engine,
            CandidateBoxBuildOptions::from_session(
                &self.core,
                is_active,
                inline_preedit,
                voice_state,
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ImeCoreSession;
    use waylan_config::{AppConfig, CandidateIndexStyle, CandidateOrientation};

    #[test]
    fn test_ui_snapshot_sig_detects_style_and_orientation_changes() {
        let mut runtime = ImeRuntime::new(ImeCoreSession::default());
        let sig_a = runtime.compute_ui_snapshot_sig(false, "nihao", 5, true);

        let mut cfg = AppConfig::default();
        cfg.ui.candidate_index_style = CandidateIndexStyle::Circled;
        runtime.apply_initial_config(&cfg);
        let sig_b = runtime.compute_ui_snapshot_sig(false, "nihao", 5, true);
        assert_ne!(sig_a, sig_b, "序号风格变更必须使快照指纹失效");

        cfg.ui.candidate_orientation = CandidateOrientation::Vertical;
        runtime.apply_initial_config(&cfg);
        let sig_c = runtime.compute_ui_snapshot_sig(false, "nihao", 5, true);
        assert_ne!(sig_b, sig_c, "候选框排列方向变更必须使快照指纹失效");
    }
}
