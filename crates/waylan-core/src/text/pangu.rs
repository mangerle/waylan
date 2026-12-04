//! 中西文排版盘古之白核心模块
//!
//! # 设计原理
//! - **实现初衷**：为输入法上屏与语音识别文本规整提供统一、确定、无静态词表依赖的排版空格规范。
//! - **核心优势**：彻底消除静态量词白名单导致的多字词与单字行为分裂（例如 `100个` vs `100 个苹果`），
//!   由 [`DigitCjkSpacing`] 枚举明确控制数字与汉字的排版策略。

use serde::{Deserialize, Serialize};

use crate::text::is_cjk_character;

/// 数字接续中文汉字时的盘古之白排版策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigitCjkSpacing {
    /// 标准盘古之白（W3C 中文排版需求）：汉字与英文、汉字与数字之间统一留白（如 `100 米`、`2026 年`）
    #[default]
    AlwaysSpace,
    /// 仅中英文之间留白，数字与汉字保持紧贴（如 `100米`、`2026年`、`100个苹果`）
    AlphaOnly,
}

/// 按指定数字间距策略检查两个相邻文本片段之间是否需要插入盘古之白空格
pub fn should_insert_pangu_space_with_policy(
    prev_context: &str,
    curr_commit: &str,
    digit_policy: DigitCjkSpacing,
) -> bool {
    let prev_text = prev_context.trim();
    let curr_text = curr_commit.trim();

    if prev_text.is_empty() || curr_text.is_empty() {
        return false;
    }

    let Some(prev_ch) = prev_text.chars().last() else {
        return false;
    };
    let Some(curr_ch) = curr_text.chars().next() else {
        return false;
    };

    if prev_context.ends_with(' ') || curr_commit.starts_with(' ') {
        return false;
    }

    // 1. 中文汉字接英文单词（如 "测试" + "Rust" => "测试 Rust"）
    if is_cjk_character(prev_ch) && curr_ch.is_ascii_alphabetic() {
        return true;
    }

    // 2. 英文单词接中文汉字（如 "Rust" + "代码" => "Rust 代码"）
    if prev_ch.is_ascii_alphabetic() && is_cjk_character(curr_ch) {
        return true;
    }

    // 3. 汉字与数字相邻（受 DigitCjkSpacing 策略控制）
    if digit_policy == DigitCjkSpacing::AlwaysSpace
        && ((is_cjk_character(prev_ch) && curr_ch.is_ascii_digit())
            || (prev_ch.is_ascii_digit() && is_cjk_character(curr_ch)))
    {
        return true;
    }

    false
}

/// 检查两个相邻文本片段之间是否需要插入盘古之白（默认遵循标准盘古之白 `AlwaysSpace`）
#[inline]
pub fn should_insert_pangu_space(prev_context: &str, curr_commit: &str) -> bool {
    should_insert_pangu_space_with_policy(prev_context, curr_commit, DigitCjkSpacing::AlwaysSpace)
}

/// 按指定数字间距策略对完整文本应用盘古之白空格规整
pub fn apply_pangu_spacing_with_policy(input: &str, digit_policy: DigitCjkSpacing) -> String {
    if input.is_empty() {
        return String::new();
    }

    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut result = String::with_capacity(input.len() + 16);

    for i in 0..n {
        let curr = chars[i];
        result.push(curr);

        if i + 1 < n {
            let next = chars[i + 1];
            let alpha_cjk = (is_cjk_character(curr) && next.is_ascii_alphabetic())
                || (curr.is_ascii_alphabetic() && is_cjk_character(next));
            let digit_cjk = digit_policy == DigitCjkSpacing::AlwaysSpace
                && ((is_cjk_character(curr) && next.is_ascii_digit())
                    || (curr.is_ascii_digit() && is_cjk_character(next)));

            if alpha_cjk || digit_cjk {
                result.push(' ');
            }
        }
    }

    result
}

/// 对完整文本应用标准盘古之白空格规整（适用于语音转录等全量文本后处理）
#[inline]
pub fn apply_pangu_spacing(input: &str) -> String {
    apply_pangu_spacing_with_policy(input, DigitCjkSpacing::AlwaysSpace)
}

/// 盘古之白门面类型
pub struct PanguSpacing;

impl PanguSpacing {
    /// 检查两个相邻文本片段之间是否需要插入盘古之白空格
    #[inline]
    pub fn should_insert_pangu_space(prev_context: &str, curr_commit: &str) -> bool {
        should_insert_pangu_space(prev_context, curr_commit)
    }

    /// 按指定策略检查两个相邻文本片段之间是否需要插入盘古之白空格
    #[inline]
    pub fn should_insert_pangu_space_with_policy(
        prev_context: &str,
        curr_commit: &str,
        digit_policy: DigitCjkSpacing,
    ) -> bool {
        should_insert_pangu_space_with_policy(prev_context, curr_commit, digit_policy)
    }

    /// 对完整文本应用盘古空格格式化
    #[inline]
    pub fn apply_pangu_spacing(input: &str) -> String {
        apply_pangu_spacing(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pangu_spacing_policies() {
        // 标准盘古之白（AlwaysSpace）：中英、中数统一留白，行为一致
        assert!(PanguSpacing::should_insert_pangu_space("100", "个"));
        assert!(PanguSpacing::should_insert_pangu_space("100", "个苹果"));
        assert!(PanguSpacing::should_insert_pangu_space("第", "10"));
        assert!(PanguSpacing::should_insert_pangu_space("测试", "Rust"));
        assert!(PanguSpacing::should_insert_pangu_space("Rust", "代码"));
        assert!(PanguSpacing::should_insert_pangu_space("二〇二六", "Rust"));

        // AlphaOnly 策略：仅中英文留白，数字与汉字紧贴
        assert!(!PanguSpacing::should_insert_pangu_space_with_policy(
            "100",
            "米",
            DigitCjkSpacing::AlphaOnly
        ));
        assert!(!PanguSpacing::should_insert_pangu_space_with_policy(
            "100",
            "个苹果",
            DigitCjkSpacing::AlphaOnly
        ));
        assert!(PanguSpacing::should_insert_pangu_space_with_policy(
            "测试",
            "Rust",
            DigitCjkSpacing::AlphaOnly
        ));
    }

    #[test]
    fn test_apply_pangu_spacing_full() {
        assert_eq!(apply_pangu_spacing("用Rust编写微澜"), "用 Rust 编写微澜");
        assert_eq!(
            apply_pangu_spacing("微澜WayLan输入法"),
            "微澜 WayLan 输入法"
        );
        assert_eq!(
            apply_pangu_spacing("使用Rust，编写WayLan。"),
            "使用 Rust，编写 WayLan。"
        );
        assert_eq!(
            apply_pangu_spacing("我在2026年买了1台电脑"),
            "我在 2026 年买了 1 台电脑"
        );
        assert_eq!(
            apply_pangu_spacing_with_policy("我在2026年买了1台电脑", DigitCjkSpacing::AlphaOnly),
            "我在2026年买了1台电脑"
        );
        assert_eq!(apply_pangu_spacing("降价了50%"), "降价了 50%");
        assert_eq!(apply_pangu_spacing("版本2发布"), "版本 2 发布");
        assert_eq!(apply_pangu_spacing("二〇二六年Rust"), "二〇二六年 Rust");
    }
}
