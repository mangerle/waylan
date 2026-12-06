//! 语音与多模态按键拦截事件契约

use crate::input::modifiers::ConsumedKeyTracker;

/// 语音按键交互事件的处理决策动作
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum VoiceKeyAction {
    /// 按键未触发语音交互，放行原生透传给输入法或宿主应用
    #[default]
    PassThrough,
    /// 按键已被语音模块拦截消费，无文本上屏
    Consumed,
    /// 触发语音识别文本上屏提交
    Commit(String),
}

/// 语音按键事件派发参数
///
/// # 设计原理
/// - **实现初衷**：按键分发需同时传递"物理键码、按键阶段、修饰键掩码与按键消费记账器"，
///   四项平铺传参易造成键码与按键阶段顺序颠倒，导致按下与释放事件记账错配。
/// - **核心优势**：以参数对象聚合同源事件上下文，调用点按名传参即可完成语义绑定；
///   记账器以可变引用随结构体传入，保证同一按键的按下与释放在同一次调用内完成成对记账。
/// - **代价与局限**：调用点需显式书写字段名。
pub struct VoiceKeyDispatchParams<'a> {
    /// evdev 原始物理键码
    pub key: u32,
    /// 是否为按下阶段事件（false 表示释放阶段）
    pub is_press: bool,
    /// 生效的修饰键位掩码（由 `MOD_*` 常量按位组合而成）
    pub modifiers: u32,
    /// 物理按键消费记账器（记录已被输入法消费的按键及其按下/释放配对状态）
    pub consumed_keys: &'a mut ConsumedKeyTracker,
}
