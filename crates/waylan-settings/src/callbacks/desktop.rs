//! 系统原生对话框交互与桌面集成
//!
//! # 设计原理
//! - **实现初衷**：封装 Linux 桌面原生 Zenity 文件/目录选择器与 GNOME 输入源扩展联动。
//! - **核心优势**：消除对桌面外部子进程调用的散乱分布，统一错误降级与路径提取契约。
//! - **代价与局限**：依赖宿主系统安装有 `zenity` 或 GNOME 桌面环境组件。

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use waylan_config::AppConfig;
pub use waylan_desktop::{GnomeExtensionIntent, sync_gnome_indicator_mode};
use waylan_sys::process::run_command_with_timeout;

/// 默认系统原生对话框等待超时时间（2分钟）
const DEFAULT_DIALOG_TIMEOUT: Duration = Duration::from_secs(120);

/// 由配置解析 GNOME 扩展启用意图
#[must_use]
pub fn gnome_extension_intent(cfg: &AppConfig) -> GnomeExtensionIntent {
    waylan_desktop::gnome_extension_intent(cfg, cfg.desktop.exclusive_input_source)
}

/// 统一执行 `zenity` 对话框子进程（含超时保护、取消/异常退出区分与结果类型校验）
fn run_zenity_picker(args: &[String], expect_dir: bool) -> Option<PathBuf> {
    let mut cmd = Command::new("zenity");
    cmd.args(args);

    let output = match run_command_with_timeout(cmd, DEFAULT_DIALOG_TIMEOUT) {
        Ok(out) => out,
        Err(e) => {
            log::warn!("[偏好设置 警告] 启动或等待 zenity 对话框失败: {e}");
            return None;
        }
    };

    if !output.status.success() {
        // zenity 退出码 1 为用户主动取消，5 为自动超时关闭；其余非 0 状态码记录告警便于排障
        if let Some(code) = output.status.code()
            && code != 1
            && code != 5
        {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::warn!(
                "[偏好设置 警告] zenity 对话框异常退出 (code={}): {}",
                code,
                stderr.trim()
            );
        }
        return None;
    }

    let selected_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if selected_str.is_empty() {
        return None;
    }

    let path = PathBuf::from(&selected_str);
    let valid = if expect_dir {
        path.is_dir()
    } else {
        path.is_file()
    };
    valid.then_some(path)
}

/// 使用可注入的任务派发器执行选择器，从契约上保证无论派发成功或失败 `on_selected` 必然且仅触发一次
fn spawn_zenity_picker_with<F, S, E>(
    thread_name: &str,
    spawner: S,
    picker: impl FnOnce() -> Option<PathBuf> + Send + 'static,
    on_selected: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
    S: FnOnce(&str, Box<dyn FnOnce() + Send>) -> Result<(), E>,
    E: std::fmt::Display,
{
    let callback_slot = Arc::new(Mutex::new(Some(on_selected)));
    let callback_for_worker = Arc::clone(&callback_slot);
    let task: Box<dyn FnOnce() + Send> = Box::new(move || {
        let selected = picker();
        if let Some(cb) = callback_for_worker.lock().take() {
            cb(selected);
        }
    });

    if let Err(e) = spawner(thread_name, task) {
        log::warn!("[偏好设置 警告] 派发 Zenity 选择器线程失败 ({thread_name}): {e}");
        if let Some(cb) = callback_slot.lock().take() {
            cb(None);
        }
    }
}

/// 在独立后台线程中异步执行 `zenity` 选择器并通知回调，防止阻塞 Slint 渲染主循环
fn spawn_zenity_picker<F>(
    thread_name: &str,
    picker: impl FnOnce() -> Option<PathBuf> + Send + 'static,
    on_selected: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    spawn_zenity_picker_with(
        thread_name,
        |name, task| crate::task_runner::global_task_runner().spawn_named(name, task),
        picker,
        on_selected,
    );
}

/// 调用系统原生对话框 (zenity) 选择外部词库文件（具备超时保护）
pub fn pick_file_dialog(title: &str, filter_desc: &str, filter_patterns: &str) -> Option<PathBuf> {
    let args = vec![
        "--file-selection".to_string(),
        format!("--file-filter={} | {}", filter_desc, filter_patterns),
        "--file-filter=所有文件 (*.*) | *".to_string(),
        format!("--title={}", title),
    ];
    run_zenity_picker(&args, false)
}

/// 调用系统原生对话框 (zenity) 选择外部目录（具备超时保护）
pub fn pick_directory_dialog(title: &str) -> Option<PathBuf> {
    let args = vec![
        "--file-selection".to_string(),
        "--directory".to_string(),
        format!("--title={}", title),
    ];
    run_zenity_picker(&args, true)
}

/// 异步调用系统原生对话框 (zenity) 选择外部文件，并通过回调接收路径结果（不阻塞当前 UI 线程）
pub fn pick_file_dialog_async<F>(
    title: &'static str,
    filter_desc: &'static str,
    filter_patterns: &'static str,
    on_selected: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    spawn_zenity_picker(
        "zenity-file-picker",
        move || pick_file_dialog(title, filter_desc, filter_patterns),
        on_selected,
    );
}

/// 异步调用系统原生对话框 (zenity) 选择外部目录（不阻塞当前 UI 线程）
pub fn pick_directory_dialog_async<F>(title: &'static str, on_selected: F)
where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    spawn_zenity_picker(
        "zenity-dir-picker",
        move || pick_directory_dialog(title),
        on_selected,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn test_spawn_zenity_picker_invokes_callback_none_when_spawn_fails() {
        let called = Arc::new(AtomicBool::new(false));
        let received_some = Arc::new(AtomicBool::new(true));
        let called_clone = Arc::clone(&called);
        let received_clone = Arc::clone(&received_some);

        spawn_zenity_picker_with(
            "test-fail-picker",
            |_name, _task| Err::<(), &str>("线程配额已满"),
            || Some(PathBuf::from("/tmp/should_not_run")),
            move |res| {
                called_clone.store(true, Ordering::Release);
                received_clone.store(res.is_some(), Ordering::Release);
            },
        );

        assert!(
            called.load(Ordering::Acquire),
            "线程派生失败时必须回调通知调用方复位防重入锁"
        );
        assert!(
            !received_some.load(Ordering::Acquire),
            "线程派生失败时回调参数必须为 None"
        );
    }
}
