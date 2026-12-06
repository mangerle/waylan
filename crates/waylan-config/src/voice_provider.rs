//! 语音提供者的配置管理扩展契约
//!
//! # 设计原理
//! - **实现初衷**：纯运行时交互契约 [`waylan_core::VoiceProvider`] 已归位至领域层 `waylan-core`，
//!   本模块仅保留与 [`VoiceConfig`] 强绑定的配置读取与热更新扩展契约 [`ConfigurableVoiceProvider`]，
//!   避免配置包反向污染核心领域层的依赖边界。

pub use waylan_core::VoiceProvider;

use crate::VoiceConfig;

/// 支持配置读取与热更新的语音输入提供者扩展契约
pub trait ConfigurableVoiceProvider: VoiceProvider {
    /// 获取当前语音配置的只读引用
    fn config(&self) -> &VoiceConfig;

    /// 热重载语音配置
    fn update_config(&mut self, cfg: &VoiceConfig);
}
