//! 输入法业务扩展插件（V/U/I 模式、计算器、农历日期、动态短语宏）
//!
//! # 设计原理
//! - **实现初衷**：将与具体输入法业务功能强绑定的模式分流、时间/农历/金额求值与环境变量宏
//!   从纯算法库 `waylan-algo` 剥离到中枢调度层 `waylan-engine`，通过 Trait 注入算法引擎。

pub mod dispatcher;
pub mod dynamic_macro;
pub mod evaluator;

use std::sync::Arc;

use waylan_algo::{
    AlgoCandidate, AlgoConfig, AlgoEngine, CandidateExtensionProvider, ExtensionContext,
    SpecialModeDispatcher,
};
use waylan_dict::PhraseMacroExpander;

pub use dispatcher::ModeDispatcher;
pub use dynamic_macro::expand_dynamic_macros;
pub use evaluator::{DateTimeEvaluator, FinancialEvaluator, MathEvaluator};

/// 默认特殊前缀模式分流器（V 计算器/日期、U 拆字、I 符号）
#[derive(Debug, Default)]
pub struct DefaultSpecialModeDispatcher;

impl SpecialModeDispatcher for DefaultSpecialModeDispatcher {
    fn try_dispatch(&self, raw_input: &str, config: &AlgoConfig) -> Option<Vec<AlgoCandidate>> {
        ModeDispatcher::try_dispatch(raw_input, config)
    }
}

/// 动态扩展功能提供者（日期、时间、干支等强相关功能卡片）
#[derive(Debug, Default)]
pub struct DateTimeProvider;

impl CandidateExtensionProvider for DateTimeProvider {
    fn append_candidates(&self, ctx: &ExtensionContext<'_>, out: &mut Vec<AlgoCandidate>) {
        if let Some(mut dynamic_cand) = DateTimeEvaluator::try_evaluate(ctx.raw_input) {
            if let Some(opencc) = ctx.opencc {
                dynamic_cand.text = opencc.convert_text(&dynamic_cand.text);
                for sub in &mut dynamic_cand.sub_candidates {
                    *sub = opencc.convert_text(sub);
                }
            }
            dynamic_cand.consumed_len = Some(ctx.raw_input.len());
            out.push(dynamic_cand);
        }
    }
}

/// 自定义短语动态宏展开器（`#date`、`#time`、`#env` 等）
#[derive(Debug, Default)]
pub struct DynamicMacroExpander;

impl PhraseMacroExpander for DynamicMacroExpander {
    fn expand(&self, template: &str) -> String {
        expand_dynamic_macros(template)
    }
}

/// 为算法引擎装配标准业务扩展插件（V/U/I 模式分流、日期时间卡片、动态宏展开）
pub fn attach_standard_extensions(engine: &mut AlgoEngine) {
    engine.set_special_mode_dispatcher(Arc::new(DefaultSpecialModeDispatcher));
    engine.register_extension(Arc::new(DateTimeProvider));
    engine.set_phrase_macro_expander(Arc::new(DynamicMacroExpander));
}
