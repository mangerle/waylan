//! 动态场景路由 (`DomainRouter`)：按宿主应用与上文语境实时计算领域权重
//!
//! # 设计原理
//! - **配置驱动**：所有开发者应用、社交软件及代码语境关键词均由 `AppConfig::desktop` 下发的
//!   [`DomainRouterConfig`] 驱动，支持用户配置文件自定义与运行时热更新，不在源码中硬编码应用清单。
//! - **开发者通道 (`tech_scale`)**：在终端/IDE 或代码上文中满权激活（`1.0`），
//!   在聊天软件中自动收敛（`0.25`），防止技术英语误劫持日常中文输入。

use serde::{Deserialize, Serialize};
use waylan_core::config::DesktopConfig;

/// 动态场景路由器配置（由 `AppConfig::desktop` 同步注入）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DomainRouterConfig {
    /// 开发者工具与 IDE 应用标识关键词
    pub dev_apps: Vec<String>,
    /// 社交聊天软件应用标识关键词
    pub chat_apps: Vec<String>,
    /// 代码语境特征关键词
    pub code_cues: Vec<String>,
}

impl Default for DomainRouterConfig {
    fn default() -> Self {
        let desktop = DesktopConfig::default();
        Self {
            dev_apps: desktop.dev_apps,
            chat_apps: desktop.chat_apps,
            code_cues: desktop.code_cues,
        }
    }
}

/// 当前输入会话的动态领域路由权重
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomainWeights {
    /// 技术开发者通道权重（`0.25..=1.0`）
    pub tech_scale: f32,
    /// 当前主导领域标签（便于日志追踪与调试）
    pub domain_label: &'static str,
}

impl Default for DomainWeights {
    fn default() -> Self {
        Self {
            tech_scale: 0.40,
            domain_label: "general",
        }
    }
}

/// 无状态动态场景路由器
pub struct DomainRouter;

impl DomainRouter {
    /// 根据宿主应用标识、光标左侧上文与路由配置实时评估场景权重
    pub fn evaluate(
        active_app: Option<&str>,
        surrounding_prefix: Option<&str>,
        config: &DomainRouterConfig,
    ) -> DomainWeights {
        let app = active_app.unwrap_or("").trim().to_ascii_lowercase();
        let ctx = surrounding_prefix.unwrap_or("");

        let is_dev_app = contains_any_keyword(&app, &config.dev_apps);
        let is_chat_app = contains_any_keyword(&app, &config.chat_apps);
        let has_code_cue = contains_any_cue(ctx, &config.code_cues);

        let tech_scale = if is_dev_app {
            1.0
        } else if has_code_cue {
            0.85
        } else if is_chat_app {
            0.25
        } else {
            0.40
        };

        let domain_label = if tech_scale >= 0.8 {
            "tech-developer"
        } else if is_chat_app {
            "social-chat"
        } else {
            "general"
        };

        DomainWeights {
            tech_scale,
            domain_label,
        }
    }
}

#[inline]
fn contains_any_keyword(app_lower: &str, keywords: &[String]) -> bool {
    if app_lower.is_empty() || keywords.is_empty() {
        return false;
    }
    keywords.iter().any(|kw| {
        let trimmed = kw.trim();
        !trimmed.is_empty() && app_lower.contains(&trimmed.to_ascii_lowercase())
    })
}

#[inline]
fn contains_any_cue(ctx: &str, cues: &[String]) -> bool {
    if ctx.is_empty() || cues.is_empty() {
        return false;
    }
    cues.iter()
        .any(|cue| !cue.is_empty() && ctx.contains(cue.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_domain_router_evaluation() {
        let cfg = DomainRouterConfig::default();
        let dev = DomainRouter::evaluate(Some("dev.zed.Zed"), None, &cfg);
        assert!((dev.tech_scale - 1.0).abs() < f32::EPSILON);
        assert_eq!(dev.domain_label, "tech-developer");

        let chat = DomainRouter::evaluate(Some("com.tencent.xinWeChat"), None, &cfg);
        assert!((chat.tech_scale - 0.25).abs() < f32::EPSILON);
        assert_eq!(chat.domain_label, "social-chat");
    }

    #[test]
    fn test_domain_router_supports_custom_config_override() {
        let cfg = DomainRouterConfig {
            dev_apps: vec!["my-custom-ide".to_string()],
            chat_apps: Vec::new(),
            code_cues: vec!["CUSTOM_CUE".to_string()],
        };
        let custom_dev = DomainRouter::evaluate(Some("my-custom-ide"), None, &cfg);
        assert_eq!(custom_dev.domain_label, "tech-developer");
        let custom_cue = DomainRouter::evaluate(None, Some("prefix CUSTOM_CUE "), &cfg);
        assert!((custom_cue.tech_scale - 0.85).abs() < f32::EPSILON);
    }
}
