//! Windows 启动阶段：初始化 `CalendarWindowManager` 与首次弹窗展示策略。
use super::hook_runtime::start_taskbar_runtime;
use crate::window_manager::CalendarWindowManager;
use crate::AppState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, State};

/// 保证任务栏钩子运行时在整个进程生命周期内只启动一次。
///
/// 启动期「桌面组件 + 启动弹窗」需要同时启动钩子，设置页开关也会再次触发启动；
/// 消息泵线程与 `EVENT_SENDER` 都不是幂等的，重复启动会多装一份全局鼠标钩子并互相覆盖事件发送端。
static TASKBAR_RUNTIME_STARTED: AtomicBool = AtomicBool::new(false);

/// 幂等地启动任务栏钩子运行时；已启动时直接返回。
pub fn start_taskbar_runtime_once(app_handle: AppHandle, state: &State<'_, AppState>) {
    if TASKBAR_RUNTIME_STARTED.swap(true, Ordering::SeqCst) {
        log::debug!("任务栏钩子运行时已启动，跳过重复初始化");
        return;
    }
    start_taskbar_runtime(app_handle, state);
}

/// 根据功能开关初始化 Windows 端窗口管理器实例。
///
/// 管理器已在别处创建时保留原实例：向外发放的 `Arc`（`is_pinned` 等）必须与后续启动流程
/// 共用同一份，整体覆盖会让已持有旧 `Arc` 的窗口事件闭包与后端失去同步。
pub fn initialize_window_manager_for_windows(
    app_handle: &AppHandle,
    state: &State<'_, AppState>,
) -> Result<(), String> {
    let mut window_manager_guard =
        state.window_manager.lock().map_err(|_| "窗口管理器锁已损坏".to_string())?;
    if window_manager_guard.is_some() {
        return Ok(());
    }
    *window_manager_guard = Some(
        CalendarWindowManager::new(app_handle)
            .map_err(|error: Box<dyn std::error::Error>| error.to_string())?,
    );
    Ok(())
}

/// 从共享状态中取出并发 build 弹窗所需的三个 Arc（锁外使用）。
fn popup_build_arcs(
    window_manager: &Arc<Mutex<Option<CalendarWindowManager>>>,
) -> Option<(Arc<AtomicBool>, Arc<AtomicBool>, Arc<std::sync::atomic::AtomicU32>)> {
    window_manager.lock().ok().and_then(|guard| guard.as_ref().map(|wm| wm.popup_build_arcs()))
}

/// 托盘图标矩形中心坐标（仅当未启用任务栏替换时使用）。
fn tray_popup_position(app_handle: &AppHandle) -> Option<(i32, i32)> {
    app_handle
        .tray_by_id(super::tray::WINDOWS_TRAY_ID)
        .and_then(|t| t.rect().ok().flatten())
        .map(|rect| crate::app_runtime::shared::tray::normalize_click_position(rect.position))
}

/// 在后台线程中构建任务栏弹窗并挂起首次展示请求。
fn spawn_popup_init(
    app_handle: AppHandle,
    window_manager: Arc<Mutex<Option<CalendarWindowManager>>>,
    popup_arcs: (Arc<AtomicBool>, Arc<AtomicBool>, Arc<std::sync::atomic::AtomicU32>),
    tray_pos: Option<(i32, i32)>,
) {
    let (is_pinned, suppress_auto_hide, last_tick) = popup_arcs;
    std::thread::Builder::new()
        .name("taskbar-popup-init".into())
        .spawn(move || {
            let Some(popup_window) = CalendarWindowManager::build_popup_window(
                &app_handle,
                is_pinned,
                suppress_auto_hide,
                last_tick,
            ) else {
                log::error!("创建任务栏日历弹窗失败");
                return;
            };
            if let Ok(mut guard) = window_manager.lock() {
                if let Some(wm) = guard.as_mut() {
                    wm.attach_popup_window(popup_window);
                    wm.set_startup_popup_persistence(true);
                    if let Some((x, y)) = tray_pos {
                        wm.queue_show_at_position_on_ready(x, y);
                    } else {
                        wm.queue_show_near_clock_on_ready();
                    }
                }
            }
        })
        .ok();
}

/// 在后台线程中构建桌面日历组件并挂载到桌面层。
fn spawn_desktop_widget_init(
    app_handle: AppHandle,
    window_manager: Arc<Mutex<Option<CalendarWindowManager>>>,
    desktop_initial_pos: Option<(i32, i32)>,
) {
    std::thread::Builder::new()
        .name("desktop-widget-init".into())
        .spawn(move || {
            match CalendarWindowManager::build_desktop_window(&app_handle, desktop_initial_pos) {
                Ok(window) => {
                    if let Ok(mut guard) = window_manager.lock() {
                        if let Some(wm) = guard.as_mut() {
                            wm.attach_desktop_window(window);
                        }
                    }
                }
                Err(e) => log::error!("创建桌面日历窗口失败: {e}"),
            }
        })
        .ok();
}

/// 启动桌面组件与任务栏/托盘弹窗。
///
/// 仅当「桌面 + 启动弹窗」同时需要时，在同一后台线程内**顺序**创建两个 Webview（先桌面后弹窗），
/// 避免 WebView2 并发初始化与 `popup_ready` 过早 `show`+`set_focus` 导致桌面组件无法显示。
/// 其余情况仍采用「锁外 build、锁内 attach」；仅桌面或仅弹窗时与原先一致。
pub fn spawn_windows_concurrently(
    app_handle: AppHandle,
    state: &State<'_, AppState>,
    should_show_startup_popup: bool,
    desktop_widget_enabled: bool,
    taskbar_widget_enabled: bool,
    desktop_initial_pos: Option<(i32, i32)>,
) {
    let wm_arc = state.window_manager.clone();

    // 未启用任务栏替换时，弹窗改为在托盘图标位置弹出
    let tray_pos = if taskbar_widget_enabled { None } else { tray_popup_position(&app_handle) };

    // ── 弹窗构建参数只取一次，后面两个分支复用，避免重复 build 出同名窗口 ──
    let popup_arcs = if should_show_startup_popup { popup_build_arcs(&wm_arc) } else { None };

    // ── 桌面 + 启动弹窗：单线程顺序 build，避免与桌面并发冲突 ──────────────
    if desktop_widget_enabled && should_show_startup_popup {
        if let Some(arcs) = popup_arcs {
            state.desktop_init_started.store(true, Ordering::SeqCst);

            if taskbar_widget_enabled {
                start_taskbar_runtime_once(app_handle.clone(), state);
            }

            let app_handle_seq = app_handle.clone();
            let wm_arc_seq = wm_arc.clone();
            std::thread::Builder::new()
                .name("desktop-then-popup-init".into())
                .spawn(move || {
                    match CalendarWindowManager::build_desktop_window(
                        &app_handle_seq,
                        desktop_initial_pos,
                    ) {
                        Ok(window) => {
                            if let Ok(mut guard) = wm_arc_seq.lock() {
                                if let Some(wm) = guard.as_mut() {
                                    wm.attach_desktop_window(window);
                                }
                            }
                        }
                        Err(e) => log::error!("创建桌面日历窗口失败: {e}"),
                    }

                    let (is_pinned, suppress_auto_hide, last_tick) = arcs;
                    let Some(popup_window) = CalendarWindowManager::build_popup_window(
                        &app_handle_seq,
                        is_pinned,
                        suppress_auto_hide,
                        last_tick,
                    ) else {
                        log::error!("创建任务栏日历弹窗失败");
                        return;
                    };
                    if let Ok(mut guard) = wm_arc_seq.lock() {
                        if let Some(wm) = guard.as_mut() {
                            wm.attach_popup_window(popup_window);
                            wm.set_startup_popup_persistence(true);
                            if let Some((x, y)) = tray_pos {
                                wm.queue_show_at_position_on_ready(x, y);
                            } else {
                                wm.queue_show_near_clock_on_ready();
                            }
                        }
                    }
                })
                .ok();
            return;
        }
    }

    // ── 仅桌面组件 ─────────────────────────────────────────────────────
    if desktop_widget_enabled {
        state.desktop_init_started.store(true, Ordering::SeqCst);
        spawn_desktop_widget_init(app_handle.clone(), wm_arc.clone(), desktop_initial_pos);
    }

    if taskbar_widget_enabled {
        // 钩子运行时在当前线程启动（幂等）
        start_taskbar_runtime_once(app_handle.clone(), state);
    }

    // ── 弹窗（任务栏模式或仅托盘模式）────────────────────────────────────
    if let Some(arcs) = popup_arcs {
        spawn_popup_init(app_handle, wm_arc, arcs, tray_pos);
    }
}
