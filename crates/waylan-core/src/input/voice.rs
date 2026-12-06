//! 语音与多模态按键拦截事件契约

use crate::VoiceBoxState;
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

/// 统一外部语音交互与多模态输入提供者纯运行时契约
///
/// # 设计原理
/// - **实现初衷**：将语音按键拦截、录音状态查询、事件轮询与渲染快照提取从具体配置系统
///   （`waylan-config`）与音频实现库（`waylan-voice`）中剥离，归位至核心领域层 `waylan-core`。
/// - **核心优势**：依赖倒置原则（DIP）；`display_text` 与 `partial_text` 直接返回借用切片
///   `Option<&str>`，彻底消除高频渲染/轮询路径下的无谓堆字符串克隆。
pub trait VoiceProvider: Send {
    /// 查询当前语音输入是否处于开启/启用状态
    fn is_enabled(&self) -> bool;

    /// 查询当前是否处于对讲机按键录音中
    fn is_push_to_talk_recording(&self) -> bool;

    /// 查询是否处于激活状态（录音中、等待识别结果或悬浮展示中）
    fn is_active(&self) -> bool;

    /// 查询当前是否正在录音
    fn is_recording(&self) -> bool;

    /// 取消语音录制会话
    fn cancel(&mut self);

    /// 清空语音状态与历史缓存
    fn clear_state(&mut self);

    /// 轮询异步识别事件流并返回提交文本（若有）
    fn poll_events(&mut self) -> Option<String>;

    /// 分发并拦截物理按键
    fn dispatch_key(&mut self, params: VoiceKeyDispatchParams<'_>) -> VoiceKeyAction;

    /// 获取展示文案借用切片（如 `"正在聆听中..."`），零堆分配
    fn display_text(&self) -> Option<&str>;

    /// 设置展示文案（用于测试模拟或前端注入）
    fn set_display_text(&mut self, text: Option<String>);

    /// 获取实时流式预览文字借用切片，零堆分配
    fn partial_text(&self) -> Option<&str>;

    /// 设置实时流式预览文字（用于测试模拟或前端注入）
    fn set_partial_text(&mut self, text: Option<String>);

    /// 设置当前音频振幅波形数据（用于测试模拟或前端注入）
    fn set_waveform(&mut self, waveform: Option<String>);

    /// 提取候选框渲染快照（用于构建统一候选框状态，零侵入性）
    fn render_state(&self) -> Option<VoiceBoxState>;
}
