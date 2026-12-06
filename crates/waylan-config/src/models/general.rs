//! 通用配置枚举与翻页配置别名

use serde::{Deserialize, Serialize};
use waylan_core::PageKeyConfig;

/// 中英切换键选项
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SwitchKey {
    #[default]
    Shift,
    Ctrl,
}

/// 主题模式选项
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

/// 候选翻页快捷键配置别名（统一复用 `waylan_core::PageKeyConfig` 单一领域模型）
pub type PageKeys = PageKeyConfig;

/// 候选框排列方向
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CandidateOrientation {
    /// 水平排列（默认）
    #[default]
    Horizontal,
    /// 垂直排列
    Vertical,
}

/// 候选框渲染引擎模式（适用于 GNOME / IBus 桌面环境）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CandidateWindowMode {
    /// 微澜现代专属候选框（默认推荐，支持精致胶囊、色彩主题与排版密度）
    #[default]
    WaylanCustom,
    /// 桌面系统原生候选框（完全交由桌面环境与系统主题原生渲染，保留同基线与隐藏多余序号修复）
    Native,
}

/// 候选框排版空间密度
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CandidateDensity {
    /// 紧凑极简模式：极小留白，专为编码与小屏幕设计
    Compact,
    /// 标准平衡模式：舒适呼吸感（默认）
    #[default]
    Normal,
    /// 宽松舒缓模式：较大留白与圆角，适合高分大屏
    Spacious,
}

/// 候选框色彩主题预设
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CandidateThemePreset {
    /// 微澜翡翠绿（经典官方主题，浅色/深色自适应，默认）
    #[default]
    Emerald,
    /// 极简黑白墨韵（纯高对比黑白灰）
    Monochrome,
    /// 极客暗夜冰蓝（霓虹冰蓝高亮）
    IceBlue,
    /// 暖阳奶茶（温润暖色米杏与焦糖橙）
    WarmLatte,
}
