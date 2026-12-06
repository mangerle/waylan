//! 偏好设置窗口业务回调注册与装配
//!
//! # 设计原理
//! - **实现初衷**：收敛短语增删、词库异步导入挂载、配置持久化与桌面 GNOME 指示器同步等 UI 回调注册。
//! - **核心优势**：按职责领域裂变为子模块（desktop / dict / phrases / tasks），本模块仅保留轻量高层回调装配，复杂度严格受控。
//! - **代价与局限**：回调函数需捕获 Slint 窗口的 Weak 引用进行跨线程安全更新。

pub mod desktop;
pub mod dict;
pub mod phrases;
pub mod shared_aux;
pub mod tasks;

pub use desktop::{
    gnome_extension_intent, pick_directory_dialog, pick_directory_dialog_async, pick_file_dialog,
    pick_file_dialog_async, sync_gnome_indicator_mode,
};
pub use dict::{LexiconStatsBundle, populate_lexicon_statistics};
pub use shared_aux::SharedAuxDict;
pub(crate) use tasks::TaskRunningGuard;

use std::sync::Arc;

use parking_lot::Mutex;
use slint::{ComponentHandle, SharedString};
use waylan_config::AppConfig;

use crate::SettingsWindow;
use crate::sync::{sync_config_to_window, update_config_from_window};
use dict::register_dict_import_callbacks;
use phrases::register_phrase_callbacks;

/// 偏好设置回调注册上下文
pub struct SettingsCallbacksContext {
    /// 全局持久化应用配置原子锁
    pub loaded_config: Arc<Mutex<AppConfig>>,
    /// 词库与短语模型集合
    pub stats: LexiconStatsBundle,
}

/// 注册通用配置、自定义短语与外部词库导入回调事件
pub fn register_settings_callbacks(window: &SettingsWindow, context: SettingsCallbacksContext) {
    let SettingsCallbacksContext {
        loaded_config,
        stats:
            LexiconStatsBundle {
                aux_dict,
                phrases_model,
                phrase_path,
            },
    } = context;

    // 1. 注册配置保存与恢复默认设置回调
    register_persistence_callbacks(window, loaded_config);

    // 2. 注册外部词库文件选取与异步导入回调
    register_dict_import_callbacks(window, aux_dict);

    // 3. 注册自定义短语管理与自适应模型清空回调
    register_phrase_callbacks(window, phrases_model, phrase_path);
}

/// 配置持久化事务参数对象
pub(crate) struct ConfigTxParams<'a> {
    pub win: &'a SettingsWindow,
    pub current_cfg_cell: &'a Arc<Mutex<AppConfig>>,
    pub fail_prefix: &'a str,
    pub sync_ui: bool,
}

/// 持锁原子执行配置变更与磁盘落盘，并在释放互斥锁后再执行界面刷新与状态栏反馈（消除并发 Lost Update 与持锁刷 UI）
pub(crate) fn commit_config_transaction<F>(
    params: ConfigTxParams<'_>,
    mutate: F,
) -> Option<AppConfig>
where
    F: FnOnce(&mut AppConfig) -> Result<Option<String>, String>,
{
    let tx_outcome: Result<Option<(String, AppConfig)>, String> = {
        let mut guard = params.current_cfg_cell.lock();
        let mut next_cfg = guard.clone();
        match mutate(&mut next_cfg) {
            Ok(Some(msg)) => match next_cfg.save_default() {
                Ok(()) => {
                    *guard = next_cfg.clone();
                    Ok(Some((msg, next_cfg)))
                }
                Err(e) => Err(format!("{}: {e}", params.fail_prefix)),
            },
            Ok(None) => Ok(None),
            Err(err_msg) => Err(err_msg),
        }
    };

    match tx_outcome {
        Ok(Some((success_msg, saved_cfg))) => {
            if params.sync_ui {
                sync_config_to_window(params.win, &saved_cfg);
            }
            params.win.set_global_status_is_error(false);
            params
                .win
                .set_global_status(SharedString::from(success_msg));
            Some(saved_cfg)
        }
        Ok(None) => None,
        Err(err_msg) => {
            params.win.set_global_status_is_error(true);
            params.win.set_global_status(SharedString::from(err_msg));
            None
        }
    }
}

fn apply_save_settings(
    window_weak: &slint::Weak<SettingsWindow>,
    current_cfg_cell: &Arc<Mutex<AppConfig>>,
) {
    let Some(win) = window_weak.upgrade() else {
        return;
    };
    if let Some(saved_cfg) = commit_config_transaction(
        ConfigTxParams {
            win: &win,
            current_cfg_cell,
            fail_prefix: "保存失败",
            sync_ui: false,
        },
        |base_cfg| {
            update_config_from_window(&win, base_cfg);
            Ok(Some("配置已成功保存并同步！".to_string()))
        },
    ) {
        let intent = gnome_extension_intent(&saved_cfg);
        sync_gnome_indicator_mode(intent);
    }
}

/// 恢复默认配置到界面表单（不落盘，需用户随后点击保存）
fn apply_reset_defaults(window_weak: &slint::Weak<SettingsWindow>) {
    let Some(win) = window_weak.upgrade() else {
        return;
    };
    let default_cfg = AppConfig::default();
    sync_config_to_window(&win, &default_cfg);
    win.set_global_status_is_error(false);
    win.set_global_status(SharedString::from("已恢复为默认配置（点击保存后生效）"));
}

/// 注册配置持久化回调（保存设置、恢复默认设置）
///
/// 设计意图：将「写盘落盘 + 界面状态回写」这两段具体业务逻辑从主装配函数中剥离，
/// 使主装配函数仅保留回调注册顺序的编排职责，避免装配层与业务实现相互渗透。
fn register_persistence_callbacks(window: &SettingsWindow, loaded_config: Arc<Mutex<AppConfig>>) {
    // 1. 保存设置回调
    let window_weak = window.as_weak();
    let current_cfg_cell = loaded_config;
    window.on_save_settings(move || {
        apply_save_settings(&window_weak, &current_cfg_cell);
    });

    // 2. 恢复默认设置回调
    let window_weak = window.as_weak();
    window.on_reset_defaults(move || {
        apply_reset_defaults(&window_weak);
    });
}
