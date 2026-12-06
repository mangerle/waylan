//! 拼音模糊音与纠错规则领域契约

use serde::{Deserialize, Serialize};

/// 模糊音细分规则配置（对应模糊音设置页面 10 项开关）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FuzzyPinyinRules {
    /// c <=> ch
    pub c_ch: bool,
    /// z <=> zh
    pub z_zh: bool,
    /// s <=> sh
    pub s_sh: bool,
    /// an <=> ang
    pub an_ang: bool,
    /// 前后鼻音: en <=> eng
    pub en_eng: bool,
    /// in <=> ing
    pub in_ing: bool,
    /// l <=> n
    pub l_n: bool,
    /// f <=> h
    pub f_h: bool,
    /// l <=> r
    pub r_l: bool,
    /// g <=> k
    pub g_k: bool,
}

impl FuzzyPinyinRules {
    /// 推荐常用模糊音预设组合（常用平翘舌、前后鼻音、边鼻音）
    pub fn recommended() -> Self {
        Self {
            c_ch: true,
            z_zh: true,
            s_sh: true,
            an_ang: true,
            en_eng: true,
            in_ing: true,
            l_n: true,
            f_h: true,
            r_l: false,
            g_k: false,
        }
    }

    /// 创建开启全部 10 类模糊音规则的配置
    pub fn all_enabled() -> Self {
        Self {
            c_ch: true,
            z_zh: true,
            s_sh: true,
            an_ang: true,
            en_eng: true,
            in_ing: true,
            l_n: true,
            f_h: true,
            r_l: true,
            g_k: true,
        }
    }

    /// 检查是否存在任一激活的模糊音规则
    pub fn has_active_rules(&self) -> bool {
        self.c_ch
            || self.z_zh
            || self.s_sh
            || self.an_ang
            || self.en_eng
            || self.in_ing
            || self.l_n
            || self.f_h
            || self.r_l
            || self.g_k
    }
}

/// 拼音纠错细分规则配置（对应拼音模式页面拼音纠错开关）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TypoCorrectionRules {
    /// 是否启用拼音纠错主开关
    pub enable: bool,
    /// gn => ng
    pub gn_ng: bool,
    /// mg => ng
    pub mg_ng: bool,
    /// iou => iu
    pub iou_iu: bool,
    /// uei => ui
    pub uei_ui: bool,
    /// uen => un
    pub uen_un: bool,
    /// ue => ve
    pub ue_ve: bool,
    /// v => u, ve => ue, van => uan 等
    pub v_u: bool,
    /// on => ong
    pub on_ong: bool,
}

impl Default for TypoCorrectionRules {
    fn default() -> Self {
        Self {
            enable: true,
            gn_ng: true,
            mg_ng: true,
            iou_iu: true,
            uei_ui: true,
            uen_un: true,
            ue_ve: true,
            v_u: true,
            on_ong: true,
        }
    }
}
