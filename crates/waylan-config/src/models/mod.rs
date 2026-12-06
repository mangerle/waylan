//! 微澜输入法配置模型定义（界面、快捷键、拼音、桌面与语音配置）

pub mod general;
pub mod groups;
pub mod voice;

pub use general::*;
pub use groups::*;
pub use voice::*;
