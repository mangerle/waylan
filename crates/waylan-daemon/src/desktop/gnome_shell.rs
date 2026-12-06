//! GNOME 桌面环境原生输入源与隐藏指示器扩展集成管理
//!
//! # 设计原理
//! - **实现初衷**：统一委托桌面集成包 `waylan-desktop`，实现守护进程与设置界面的零差异共享。
//! - **核心优势**：消除重复代码，保障单一真相源，避免输入源覆盖与子进程超时隐患。
//!   守护进程仅负责结合环境变量覆盖计算 `effective_exclusive_source` 后透传。

use waylan_config::AppConfig;
pub use waylan_desktop::{
    GnomeExtensionIntent, ensure_gnome_input_source_registered, sync_gnome_extension_state_async,
    sync_gnome_hide_indicator_extension,
};

/// 由应用配置解析 GNOME 扩展启用意图
#[must_use]
pub fn gnome_extension_intent(cfg: &AppConfig) -> GnomeExtensionIntent {
    waylan_desktop::gnome_extension_intent(cfg, crate::system::effective_exclusive_source(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use waylan_config::CandidateWindowMode;

    #[test]
    fn test_intent_requires_extension_for_custom_candidate_view() {
        // 未开独占输入源但选择微澜候选框：扩展仍须加载，否则外观设置静默失效
        let cfg = AppConfig::default();
        let intent = gnome_extension_intent(&cfg);
        assert!(intent.custom_candidate_view);
        assert!(
            intent.should_enable(),
            "默认配置为微澜自定义候选框，扩展必须处于加载状态"
        );
    }

    #[test]
    fn test_intent_disables_extension_when_both_duties_off() {
        let mut cfg = AppConfig::default();
        cfg.desktop.exclusive_input_source = false;
        cfg.ui.candidate_window_mode = CandidateWindowMode::Native;
        assert!(
            !gnome_extension_intent(&cfg).should_enable(),
            "两职责皆关时不应加载扩展"
        );
    }

    #[test]
    fn test_intent_keeps_indicator_hidden_only_when_exclusive() {
        let mut cfg = AppConfig::default();
        cfg.desktop.exclusive_input_source = true;
        let intent = gnome_extension_intent(&cfg);
        assert!(intent.hide_indicator, "独占模式才允许隐藏顶栏指示器");
    }
}
