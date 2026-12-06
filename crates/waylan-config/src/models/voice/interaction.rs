//! 语音输入界面交互展现与浮层动效配置模型

use serde::{Deserialize, Serialize};
use waylan_core::VoiceVisualEffect;

/// 阶段六：交互展现与流式上屏配置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceInteractionConfig {
    /// 是否在光标处实时文字预览（边说边出字；关闭后为松手/停顿后整句上屏）
    pub real_time_preview: bool,
    /// 是否显示录音浮动波形条
    pub show_floating_bar: bool,
    /// 语音浮动提示视觉风格
    pub visual_effect: VoiceVisualEffect,
}

impl Default for VoiceInteractionConfig {
    fn default() -> Self {
        Self {
            real_time_preview: true,
            show_floating_bar: true,
            visual_effect: VoiceVisualEffect::default(),
        }
    }
}
