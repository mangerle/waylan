//! 微澜输入法全局配置系统模块
//!
//! 负责整合领域错误枚举、路径探测、数据校验与原子持久化存储。

pub mod constants;
mod error;
pub mod models;
mod paths;
mod storage;
pub mod voice_provider;

use std::path::PathBuf;

pub use constants::*;
pub use error::ConfigError;
pub use models::*;
pub use paths::{
    aux_dict_search_paths, base_dict_search_paths, config_path, env_var_non_empty,
    fallback_runtime_dir, filter_non_empty_str, opencc_dict_search_paths, resolve_model_path,
    resolve_voice_models, user_aux_dict_path, user_config_dir, user_data_dir, user_data_dir_opt,
    user_dict_path, user_models_dir, user_phrases_path, user_state_dir,
};
use serde::{Deserialize, Serialize};
pub use voice_provider::{ConfigurableVoiceProvider, VoiceProvider};

pub use waylan_core::{
    CandidateIndexStyle, FuzzyPinyinRules, GnomeExtensionIntent, KeyModifiers, ParsedShortcut,
    TypoCorrectionRules, VoiceVisualEffect, format_key_combination,
};

/// 微澜输入法全局分层配置
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct AppConfig {
    /// 界面视觉排版与候选框渲染配置
    pub ui: UiConfig,
    /// 快捷键与操作按键配置
    pub shortcuts: ShortcutConfig,
    /// 拼音算法、词库处理与字符输出配置
    pub pinyin: PinyinConfig,
    /// 桌面环境集成与系统托盘配置
    pub desktop: DesktopConfig,
    /// 语音输入功能配置
    pub voice: VoiceConfig,
}

impl AppConfig {
    /// 校验并钳制配置参数边界，防止手工修改出非法数值引发除零、线程爆炸或渲染异常
    pub fn sanitize(&mut self) {
        self.ui.sanitize();
        self.voice.sanitize();
    }

    /// 候选框是否交由微澜自定义渲染
    ///
    /// 该判定决定 GNOME Shell 扩展是否需要接管 IBus 候选弹窗，与"独占输入源"互不蕴含，
    /// 故集中在此处提供单一真相源，避免各调用点自行比较枚举造成语义漂移。
    #[inline]
    #[must_use]
    pub fn uses_custom_candidate_view(&self) -> bool {
        self.ui.candidate_window_mode == CandidateWindowMode::WaylanCustom
    }

    /// 获取无 HOME 环境下的受控运行时回退目录
    #[inline]
    pub fn fallback_runtime_dir() -> PathBuf {
        paths::fallback_runtime_dir()
    }

    /// 获取用户默认配置路径 (~/.config/waylan/config.toml)
    #[inline]
    pub fn config_path() -> Option<PathBuf> {
        paths::config_path()
    }

    /// 获取符合 XDG 规范的用户词库文件存储路径 (~/.local/share/waylan/user_dict.bin)
    #[inline]
    pub fn user_dict_path() -> PathBuf {
        paths::user_dict_path()
    }

    /// 获取默认系统基础词库的多级查找路径（环境变量 -> 用户数据目录 -> 系统公共目录 -> 相对路径）
    #[inline]
    pub fn base_dict_search_paths() -> Vec<PathBuf> {
        paths::base_dict_search_paths()
    }

    /// 获取符合 XDG 规范的用户辅助与混输词库存储路径 (~/.local/share/waylan/aux.dict.bin)
    #[inline]
    pub fn user_aux_dict_path() -> PathBuf {
        paths::user_aux_dict_path()
    }

    /// 获取辅助与混输词库（英文与符号表情）的多级查找路径
    #[inline]
    pub fn aux_dict_search_paths() -> Vec<PathBuf> {
        paths::aux_dict_search_paths()
    }

    /// 获取简繁转换词库（STPhrases + STCharacters）的多级查找路径
    #[inline]
    pub fn opencc_dict_search_paths() -> Vec<PathBuf> {
        paths::opencc_dict_search_paths()
    }

    /// 触发通知常驻输入法守护进程即时执行词库与配置热重载
    ///
    /// # 设计原理
    /// - **实现初衷**：在偏好设置中心（waylan-settings）或外部工具完成词库导入（拼音/英文/符号）后，
    ///   通过更新默认配置文件（`config.toml`）的修改时间戳，唤醒常驻守护进程的内核级 inotify 监听，
    ///   实现词库导入后即刻生效，无需手动重启守护进程。
    /// - **核心优势**：零外部 IPC/D-Bus 协议开销，利用现有的 inotify 基础设施精准触发。
    pub fn touch_config_for_reload() {
        if let Some(config_path) = Self::config_path() {
            Self::touch_file_for_reload(&config_path);
        }
    }

    /// 触碰指定文件以更新其修改时间戳触发外部文件监听
    pub fn touch_file_for_reload(path: &std::path::Path) {
        if path.exists() {
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
        } else {
            let _ = Self::default().save_to_file(path);
        }
    }
}

/// 解析生效的独占输入源意图：配置项与运维环境变量强制位取或
///
/// 环境变量通道供无人值守部署与故障排查使用，必须同时作用于托盘形态与 GNOME 扩展决策，
/// 否则会出现“环境变量已置位但扩展状态未对齐”的分裂。
#[must_use]
pub fn effective_exclusive_source(cfg: &AppConfig) -> bool {
    cfg.desktop.exclusive_input_source
        || env_var_non_empty("WAYLAN_EXCLUSIVE_INPUT_SOURCE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

/// 由应用配置解析 GNOME Shell 扩展启用意图
#[must_use]
pub fn gnome_extension_intent(cfg: &AppConfig) -> GnomeExtensionIntent {
    GnomeExtensionIntent {
        hide_indicator: effective_exclusive_source(cfg),
        custom_candidate_view: cfg.uses_custom_candidate_view(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_config_serialization() {
        let default_cfg = AppConfig::default();
        let serialized = toml::to_string_pretty(&default_cfg).expect("序列化应成功");
        assert!(serialized.contains("slash_to_dunhao = true"));
        assert!(serialized.contains("backslash_to_dunhao = true"));
        assert!(serialized.contains("font_size = 15.0"));

        let deserialized: AppConfig = toml::from_str(&serialized).expect("反序列化应成功");
        assert_eq!(deserialized.ui.page_size, 5);
        assert_eq!(
            deserialized.ui.candidate_index_style,
            CandidateIndexStyle::ModernSpace
        );
        assert_eq!(deserialized.shortcuts.switch_key, SwitchKey::Shift);
        assert_eq!(deserialized.shortcuts.page_keys, PageKeys::default());
        assert!(!deserialized.pinyin.auto_pangu_spacing);
        assert!(deserialized.pinyin.enable_u_mode);
        assert!(deserialized.pinyin.enable_i_mode);
        assert!(!deserialized.pinyin.filter_uncommon_charset);
        assert!(deserialized.ui.show_pinyin_comment);
        assert!(deserialized.pinyin.auto_dedup);
        assert!(deserialized.pinyin.backslash_to_dunhao);

        // 测试临时文件保存（使用 tempfile::tempdir() 确保多线程并发测试隔离与 RAII 自动清理）
        let temp_dir = tempfile::tempdir().expect("创建临时测试目录失败");
        let temp_file = temp_dir.path().join("test_config.toml");
        default_cfg
            .save_to_file(&temp_file)
            .expect("应能保存至文件");
        assert!(temp_file.exists());
    }

    #[test]
    fn test_touch_file_for_reload() {
        let temp_dir = tempfile::tempdir().expect("创建临时测试目录失败");
        let temp_file = temp_dir.path().join("reload_trigger.toml");

        // 目标文件不存在时，应当自动生成默认文件
        AppConfig::touch_file_for_reload(&temp_file);
        assert!(temp_file.exists(), "触发文件不存在时应当被自动创建");

        // 目标文件已存在时，更新时间戳成功
        let meta1 = fs::metadata(&temp_file).expect("应能读取元数据");
        let mtime1 = meta1.modified().expect("应能获取修改时间");

        // 短暂休眠后再次 touch
        std::thread::sleep(std::time::Duration::from_millis(15));
        AppConfig::touch_file_for_reload(&temp_file);

        let meta2 = fs::metadata(&temp_file).expect("应能读取元数据");
        let mtime2 = meta2.modified().expect("应能获取修改时间");
        assert!(mtime2 >= mtime1, "touch 后时间戳应当单调递增或保持最新");
    }

    #[test]
    fn test_fallback_runtime_dir_is_absolute() {
        let fallback = AppConfig::fallback_runtime_dir();
        assert!(
            fallback.is_absolute(),
            "无 HOME 回退目录必须为绝对路径，避免工作目录只读导致落盘失败"
        );
        let name = fallback.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(name.starts_with("waylan"));
    }

    #[test]
    fn test_env_var_non_empty_filtering() {
        assert_eq!(
            env_var_non_empty("THIS_VARIABLE_SHOULD_NOT_EXIST_XYZ"),
            None
        );
        assert_eq!(
            env_var_non_empty("CARGO_PKG_NAME"),
            Some("waylan-config".to_string())
        );
        assert_eq!(filter_non_empty_str("   "), None);
        assert_eq!(filter_non_empty_str("  valid_value  "), Some("valid_value"));
    }

    #[test]
    fn test_config_sanitize_clamps_values() {
        let mut cfg = AppConfig::default();
        cfg.ui.page_size = 1;
        cfg.ui.font_size = 5.0;
        cfg.sanitize();
        assert_eq!(cfg.ui.page_size, 5);
        assert_eq!(cfg.ui.font_size, 12.0);

        cfg.ui.page_size = 99;
        cfg.ui.font_size = 100.0;
        cfg.sanitize();
        assert_eq!(cfg.ui.page_size, 9);
        assert_eq!(cfg.ui.font_size, 24.0);

        cfg.ui.font_size = f32::NAN;
        cfg.voice.offline.num_threads = 0;
        cfg.voice.vad.speech_threshold = f32::NAN;
        cfg.voice.cloud.endpoint = "   ".to_string();
        cfg.sanitize();
        assert_eq!(cfg.ui.font_size, 15.0);
        assert_eq!(cfg.voice.offline.num_threads, 1);
        assert_eq!(cfg.voice.vad.speech_threshold, 0.5);
        assert_eq!(
            cfg.voice.cloud.endpoint,
            "https://api.openai.com/v1/audio/transcriptions"
        );
    }

    #[test]
    fn test_dict_search_paths() {
        let base_paths = AppConfig::base_dict_search_paths();
        assert!(!base_paths.is_empty());
        let aux_paths = AppConfig::aux_dict_search_paths();
        assert!(!aux_paths.is_empty());
        let opencc_paths = AppConfig::opencc_dict_search_paths();
        assert!(!opencc_paths.is_empty());
    }

    #[test]
    fn test_tolerant_merge_with_missing_and_extra_fields() {
        let partial_toml = r#"
[ui]
page_size = 6
font_size = 18.0
"#;
        let cfg = AppConfig::parse_tolerant(partial_toml).expect("缺失段落应平滑使用默认值补齐");
        assert_eq!(cfg.ui.page_size, 6);
        assert_eq!(cfg.ui.font_size, 18.0);
        // 其余段落应保持默认值
        assert_eq!(cfg.shortcuts.switch_key, SwitchKey::Shift);
        assert!(cfg.pinyin.v_mode);
    }

    #[test]
    fn test_rescue_from_broken_backups() {
        let temp_dir = tempfile::tempdir().expect("创建临时测试目录失败");
        let broken_path = temp_dir.path().join("config.toml.broken.123456789");
        let broken_content = r#"
[ui]
page_size = 9
font_size = 20.0

[pinyin]
fuzzy_pinyin = true
"#;
        fs::write(&broken_path, broken_content).expect("写入 broken 文件失败");

        let target_config = temp_dir.path().join("config.toml");
        let rescued = AppConfig::try_rescue_from_broken_backups(&target_config)
            .expect("应能成功从 broken 备份中恢复配置");
        assert_eq!(rescued.ui.page_size, 9);
        assert_eq!(rescued.ui.font_size, 20.0);
        assert!(rescued.pinyin.fuzzy_pinyin);
        assert!(rescued.shortcuts.page_keys.minus_equal);
        // 原 broken 文件应已被重命名为 restored
        assert!(!broken_path.exists());
        assert!(broken_path.with_extension("restored").exists());
    }

    #[test]
    fn test_standard_section_and_default_fill() {
        // 标准 TOML 分段解析与未提供段落自动默认值补齐
        let sectioned_toml = r#"
[ui]
page_size = 7
font_size = 16.0

[shortcuts]
switch_key = "Ctrl"

[pinyin]
slash_to_dunhao = false
"#;
        let cfg = AppConfig::parse_tolerant(sectioned_toml).expect("标准分段解析应成功");
        assert_eq!(cfg.ui.page_size, 7);
        assert_eq!(cfg.ui.font_size, 16.0);
        assert_eq!(cfg.shortcuts.switch_key, SwitchKey::Ctrl);
        assert!(!cfg.pinyin.slash_to_dunhao);
        assert!(cfg.pinyin.v_mode); // 默认值应补齐
        assert_eq!(cfg.desktop.enable_tray, TrayDisplayMode::Auto); // desktop 默认值应补齐
    }

    #[test]
    fn test_intent_requires_extension_for_custom_candidate_view() {
        let cfg = AppConfig::default();
        let intent = gnome_extension_intent(&cfg);
        assert!(intent.custom_candidate_view);
        assert!(
            intent.should_enable(),
            "默认配置为微澜自定义候选框，扩展必须处于加载状态"
        );
    }

    #[test]
    fn test_intent_disables_extension_when_both_duties_off() {
        let mut cfg = AppConfig::default();
        cfg.desktop.exclusive_input_source = false;
        cfg.ui.candidate_window_mode = CandidateWindowMode::Native;
        assert!(
            !gnome_extension_intent(&cfg).should_enable(),
            "两职责皆关时不应加载扩展"
        );
    }

    #[test]
    fn test_intent_keeps_indicator_hidden_only_when_exclusive() {
        let mut cfg = AppConfig::default();
        cfg.desktop.exclusive_input_source = true;
        let intent = gnome_extension_intent(&cfg);
        assert!(intent.hide_indicator, "独占模式才允许隐藏顶栏指示器");
    }
}
