use log::{error, info, warn};
use std::backtrace::Backtrace;
use std::env;
use std::panic;
use std::process;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;

use waylan_config::AppConfig;
use waylan_daemon::cli::{self, CliCommand, DaemonOptions};
use waylan_daemon::error::DaemonError;
use waylan_daemon::session_bundle::{
    IbusDispatchOptions, WaylandDispatchOptions, build_algo_engine, check_wayland_capabilities,
    dispatch_ibus_session, dispatch_wayland_session,
};
use waylan_daemon::system::{
    ShutdownCoordinator, SingleInstanceLock, SubprocessManager, check_another_instance_running,
    collect_watched_paths, determine_tray_should_spawn, launch_settings_gui,
    try_acquire_single_instance_lock,
};
use waylan_daemon::{desktop, logger, tray};
use waylan_ibus::{print_ibus_component_xml, print_ibus_engines_xml};
use waylan_sys::LoopWakeup;
use waylan_ui::{CandidateBoxRenderer, UiTheme};

fn main() {
    if let Err(e) = run() {
        eprintln!("错误: {}", e);
        process::exit(1);
    }
}

fn run() -> Result<(), DaemonError> {
    let args: Vec<String> = env::args().collect();
    let command = match CliCommand::parse(&args) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("错误: {}", e);
            cli::print_main_usage();
            process::exit(2);
        }
    };

    match command {
        CliCommand::Version => {
            println!("waylan {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        CliCommand::Help => {
            cli::print_main_usage();
            Ok(())
        }
        CliCommand::Settings => launch_settings_gui(),
        CliCommand::IbusEnginesXml => {
            print_ibus_engines_xml();
            Ok(())
        }
        CliCommand::IbusComponentXml => {
            print_ibus_component_xml();
            Ok(())
        }
        CliCommand::Daemon(opts) => run_daemon(opts),
    }
}

/// 判定当前进程是否处于系统登录管理器 (Greeter) 或受限系统级会话中
///
/// # 设计原理
/// - 微澜属于用户级图形桌面输入法，绝不应当在 GDM / LightDM 等系统登录管理器的密码界面驻留，
///   避免与登录界面原生英文密码输入产生状态冲突。
fn is_greeter_or_system_session() -> bool {
    // 1. UID < 1000 判定（系统服务用户，如 gdm、lightdm、systemd 等）
    if rustix::process::getuid().as_raw() < 1000 {
        return true;
    }

    // 2. 环境变量判定：XDG_SESSION_CLASS 明确标记为 greeter 或 lock-screen
    if let Ok(class) = env::var("XDG_SESSION_CLASS")
        && (class.eq_ignore_ascii_case("greeter") || class.eq_ignore_ascii_case("lock-screen"))
    {
        return true;
    }

    // 3. 用户名或会话名称敏感词过滤
    for var in &["USER", "USERNAME", "LOGNAME", "GDMSESSION"] {
        if let Ok(val) = env::var(var) {
            let lower = val.to_ascii_lowercase();
            if lower.contains("gdm")
                || lower.contains("greeter")
                || lower.contains("lightdm")
                || lower.contains("sddm")
            {
                return true;
            }
        }
    }

    false
}

/// 注册全局 Panic 日志钩子，确保后台线程发生异常时将完整堆栈写入 waylan.log
fn register_panic_logger_hook() {
    let prev_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let thread_name = thread::current().name().unwrap_or("unnamed").to_string();
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".to_string());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<非字符串 panic>");
        let bt = Backtrace::force_capture();
        error!("[致命异常] 线程 `{thread_name}` 在 {loc} 发生 panic: {msg}\n{bt}");
        prev_hook(info);
    }));
}

/// 启动并运行输入法常驻守护服务
fn run_daemon(opts: DaemonOptions) -> Result<(), DaemonError> {
    if is_greeter_or_system_session() {
        return Ok(());
    }

    // 在完成单例排他抢占后再初始化全局日志文件，防止重复唤起进程并发轮转损坏活跃守护进程的 waylan.log
    let (_single_instance_lock, lock_fallback_err) = match acquire_daemon_instance_lock(&opts) {
        InstanceLockOutcome::Acquired(lock) => (Some(lock), None),
        InstanceLockOutcome::ConflictHandled => return Ok(()),
        InstanceLockOutcome::FallbackContinue(err_msg) => (None, Some(err_msg)),
    };

    if let Err(e) = logger::init_logger() {
        eprintln!("[微澜] 日志系统初始化失败: {}", e);
    }
    register_panic_logger_hook();
    if let Some(err_msg) = lock_fallback_err {
        warn!(
            "[微澜] 单例文件锁获取异常 ({}) 且未检测到其他活跃实例，已降级继续启动",
            err_msg
        );
    }

    let loop_wakeup = LoopWakeup::new().ok();
    let coordinator = ShutdownCoordinator::new(loop_wakeup);
    coordinator.register_system_signals();

    info!("============================================================");
    info!(
        "  微澜 (WayLan) - 现代轻量纯 Rust 中文输入法服务 (版本: {})",
        env!("CARGO_PKG_VERSION")
    );
    info!("============================================================");

    let cfg = AppConfig::load_or_create();
    let Some(mut engine) = build_algo_engine(&cfg, &coordinator)? else {
        return Ok(());
    };

    if opts.self_check {
        cli::run_self_check(&mut engine)?;
        return Ok(());
    }

    if coordinator.is_shutting_down() {
        return Ok(());
    }

    dispatch_active_session(opts, cfg, engine, coordinator)
}

/// 守护进程单实例锁抢占结果
enum InstanceLockOutcome {
    /// 成功独占文件锁
    Acquired(SingleInstanceLock),
    /// 检测到已有活跃实例运行并已完成冲突唤起，当前进程应安全退出
    ConflictHandled,
    /// 文件锁系统调用异常，但经进程探测确认无其他实例存活，带错误信息降级启动
    FallbackContinue(String),
}

/// 尝试获取单实例运行文件锁并在冲突时优雅处理（异常回退未发现竞争实例时绝不静默退出）
fn acquire_daemon_instance_lock(opts: &DaemonOptions) -> InstanceLockOutcome {
    match try_acquire_single_instance_lock() {
        Ok(Some(lock)) => InstanceLockOutcome::Acquired(lock),
        Ok(None) => {
            handle_instance_conflict(opts);
            InstanceLockOutcome::ConflictHandled
        }
        Err(e) => {
            if check_another_instance_running() {
                handle_instance_conflict(opts);
                InstanceLockOutcome::ConflictHandled
            } else {
                InstanceLockOutcome::FallbackContinue(e.to_string())
            }
        }
    }
}

/// 处理单实例冲突唤起逻辑（激活输入法并唤起设置中心）
fn handle_instance_conflict(opts: &DaemonOptions) {
    if !opts.ibus_backend && !opts.self_check {
        info!("[微澜] 输入法守护进程已在后台常驻运行，正在为您唤起偏好设置中心并激活输入法...");
        activate_desktop_input_source();
        let _ = launch_settings_gui();
    } else {
        warn!("[微澜] 检测到已有另一个活跃的输入法守护进程正在运行，当前进程将安全退出。");
    }
}

/// 激活当前桌面会话的微澜输入源并置顶为首选
fn activate_desktop_input_source() {
    if waylan_ibus::desktop::is_gnome_desktop() {
        desktop::ensure_gnome_input_source_registered(false);
    }

    waylan_ibus::desktop::activate_ibus_engine(waylan_ibus::desktop::WAYLAN_IBUS_ENGINE_NAME);
}

/// 决策并派发 Wayland 或 IBus 前端会话
fn dispatch_active_session(
    opts: DaemonOptions,
    cfg: AppConfig,
    engine: waylan_algo::AlgoEngine,
    coordinator: ShutdownCoordinator,
) -> Result<(), DaemonError> {
    let caps = check_wayland_capabilities();
    let use_ibus = opts.ibus_backend || (!caps.has_input_method_v2 && !caps.has_input_method_v1);
    let (watched_paths, initial_mtime) = collect_watched_paths();
    let should_spawn_tray = determine_tray_should_spawn(&cfg, use_ibus);

    // 提升为会话级唯一子进程管理器与设置启动防重入锁，由托盘菜单与 IBus 原生菜单共同持有
    let subprocess_manager = Arc::new(SubprocessManager::new(coordinator.flag()));
    let settings_running = Arc::new(AtomicBool::new(false));

    let tray = if should_spawn_tray {
        Some(tray::TrayService::spawn_with_config(
            &cfg,
            coordinator.clone(),
            Arc::clone(&subprocess_manager),
            Arc::clone(&settings_running),
        ))
    } else {
        None
    };

    if use_ibus {
        dispatch_ibus_session(IbusDispatchOptions {
            engine,
            cfg: &cfg,
            is_ibus_arg: opts.ibus_backend,
            watched_paths,
            initial_mtime,
            tray: tray.as_ref(),
            subprocess_manager,
            settings_running,
            coordinator,
        })
    } else {
        let mut renderer = CandidateBoxRenderer::new(UiTheme::light());
        renderer.apply_ui_config(&cfg.ui, cfg.ui.theme);

        dispatch_wayland_session(WaylandDispatchOptions {
            engine,
            renderer,
            cfg: &cfg,
            caps: &caps,
            watched_paths,
            initial_mtime,
            tray: tray.as_ref(),
            coordinator: &coordinator,
        })
    }
}
