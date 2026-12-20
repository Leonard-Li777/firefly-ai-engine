// lib.rs
// Tauri 应用入口（lib 供测试引用）

pub mod app_log;
pub mod config;
pub mod engine;
pub mod hardware;
pub mod resource_scope;
pub mod server;
pub mod stdin_guard;
pub mod win_proc;

use config::ConfigStore;
use engine::EngineCoordinator;
use hardware::{DriverComplianceService, HardwareDetector};
use server::proxy::ProxyState;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, TrayIconEvent};
use tauri::{Emitter, Manager};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

/// 停机总预算（4 秒，严格小于 5 秒独立 OS 线程硬看门狗）
pub const SHUTDOWN_TOTAL_BUDGET_SECS: u64 = 4;
/// 独立 OS 线程硬看门狗超时（5 秒）
pub const SHUTDOWN_WATCHDOG_SECS: u64 = 5;
/// 停机阶段子进程优雅停止上限（2.5 秒）
pub const SHUTDOWN_GUARD_STOP_CAP_MS: u64 = 2500;
/// 停机阶段日志刷盘超时（500 毫秒）
pub const SHUTDOWN_LOG_FLUSH_TIMEOUT_MS: u64 = 500;
/// S1：主窗口隐藏后无活跃任务时的空闲销毁延迟（10 分钟）
pub const WINDOW_IDLE_DESTROY_SECS: u64 = 600;
/// S1：主窗口空闲销毁遇到活跃任务时的顺延重查间隔（60 秒）
pub const WINDOW_IDLE_DEFER_SECS: u64 = 60;
/// S1：主窗口冷创建超时（8 秒，超时后于主线程亲和域清理半成品并复位 Absent）
pub const WINDOW_BUILD_TIMEOUT_SECS: u64 = 8;
/// S1：主窗口冷创建后等待 `PageLoadEvent::Finished` 的兜底显示超时（3 秒）
pub const WINDOW_PAGE_LOAD_FALLBACK_SECS: u64 = 3;
/// S1：主窗口销毁等待 `WindowEvent::Destroyed` 的超时（2 秒）
pub const WINDOW_DESTROY_WAIT_SECS: u64 = 2;
/// S1：`/api/engine/open-ui` 等待主窗口就绪的超时上限（5 秒）
pub const OPEN_UI_WAIT_TIMEOUT_SECS: u64 = 5;

/// S1：主窗口生命周期状态机相位
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowLifecyclePhase {
    Absent,
    Creating,
    Visible,
    Hidden,
    DestroyPending,
}

/// S1：主窗口生命周期状态（由全局异步 `tokio::sync::Mutex` 保护，绝不在主线程回调中 `blocking_lock`）
///
/// 使用 `tokio::sync::watch::Sender<WindowLifecyclePhase>` 电平触发广播相位变化，
/// 彻底消除 `Notify::notify_waiters()` 在释锁与 `notified().await` 之间的丢失唤醒竞态。
pub(crate) struct WindowLifecycleState {
    pub(crate) phase: WindowLifecyclePhase,
    pub(crate) generation: u64,
    pub(crate) idle_timer: Option<tauri::async_runtime::JoinHandle<()>>,
    pub(crate) phase_tx: tokio::sync::watch::Sender<WindowLifecyclePhase>,
}

impl WindowLifecycleState {
    pub(crate) fn new() -> Self {
        let (phase_tx, _) = tokio::sync::watch::channel(WindowLifecyclePhase::Absent);
        Self {
            phase: WindowLifecyclePhase::Absent,
            generation: 0,
            idle_timer: None,
            phase_tx,
        }
    }

    pub(crate) fn set_phase(&mut self, next: WindowLifecyclePhase) {
        self.phase = next;
        let _ = self.phase_tx.send(next);
    }

    pub(crate) fn subscribe_phase(&self) -> tokio::sync::watch::Receiver<WindowLifecyclePhase> {
        self.phase_tx.subscribe()
    }

    /// 取消当前待执行的空闲销毁计时器并递增单调代次
    pub(crate) fn bump_generation_and_cancel_timer(&mut self) -> u64 {
        if let Some(handle) = self.idle_timer.take() {
            handle.abort();
        }
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// 记录窗口隐藏：递增代次并返回捕获代次供 10 分钟计时器比对
    pub(crate) fn mark_hidden(&mut self) -> u64 {
        let gen = self.bump_generation_and_cancel_timer();
        self.set_phase(WindowLifecyclePhase::Hidden);
        gen
    }

    /// 判定空闲销毁计时器到期时是否允许进入 `DestroyPending`
    pub(crate) fn try_enter_destroy_pending(
        &mut self,
        captured_gen: u64,
    ) -> Option<tokio::sync::watch::Receiver<WindowLifecyclePhase>> {
        if self.generation != captured_gen || self.phase != WindowLifecyclePhase::Hidden {
            return None;
        }
        self.idle_timer = None;
        let rx = self.subscribe_phase();
        self.set_phase(WindowLifecyclePhase::DestroyPending);
        Some(rx)
    }

    /// 窗口已彻底销毁：复位至 `Absent` 并电平唤醒全部等待者
    pub(crate) fn mark_destroyed(&mut self) {
        if let Some(handle) = self.idle_timer.take() {
            handle.abort();
        }
        self.set_phase(WindowLifecyclePhase::Absent);
    }
}

static WINDOW_LIFECYCLE: OnceLock<Arc<Mutex<WindowLifecycleState>>> = OnceLock::new();
static IDLE_ACTIVITY_PROBE: OnceLock<server::api::IdleActivityProbe> = OnceLock::new();

pub(crate) fn window_lifecycle() -> &'static Arc<Mutex<WindowLifecycleState>> {
    WINDOW_LIFECYCLE.get_or_init(|| Arc::new(Mutex::new(WindowLifecycleState::new())))
}

/// 由 HTTP 服务初始化阶段注册空闲销毁门禁探针（检测活跃下载/解压/迁移/引擎 Starting/未过期 ui_intent）
pub(crate) fn register_idle_activity_probe(probe: server::api::IdleActivityProbe) {
    let _ = IDLE_ACTIVITY_PROBE.set(probe);
}

/// 停机上下文（在 `setup` 中注册，供跨线程退出枢纽与 5s 硬看门狗访问）
#[cfg_attr(test, allow(dead_code))]
struct ShutdownContext {
    coordinator: Arc<EngineCoordinator>,
    app_handle: Option<tauri::AppHandle>,
}

static RUNTIME_HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();
static SHUTDOWN_CONTEXT: OnceLock<ShutdownContext> = OnceLock::new();
static SHUTDOWN_STARTED: AtomicBool = AtomicBool::new(false);

/// 在 Tauri `setup` 阶段保存 Tokio runtime handle 与停机上下文，
/// 使非 Tokio 线程（托盘菜单、`stdin_guard`）也可非阻塞触发唯一异步关闭编排。
pub(crate) fn register_shutdown_context(
    coordinator: Arc<EngineCoordinator>,
    app_handle: Option<tauri::AppHandle>,
) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let _ = RUNTIME_HANDLE.set(handle);
    } else {
        let handle = tauri::async_runtime::handle();
        let _ = RUNTIME_HANDLE.set(handle.inner().clone());
    }
    let _ = SHUTDOWN_CONTEXT.set(ShutdownContext {
        coordinator,
        app_handle,
    });
}

/// 第一层：同步幂等退出触发枢纽（托盘退出、`stdin_guard`、`/api/engine/shutdown` 三路唯一收口）。
///
/// - 经 `AtomicBool::compare_exchange` 保证仅首次请求胜出，后续重复调用直接返回 `false`；
/// - 绝不阻塞调用线程、绝不调用 `block_on`；
/// - 立即拉起 5s 独立 OS 线程硬看门狗（强退前持同步锁强杀本代次子进程，严禁广谱扫杀）；
/// - 优先在已保存的 Tokio runtime 派生唯一异步关闭编排（总预算 ≤ 4s）；若 runtime 不可用，
///   降级至独立 OS 线程执行最小同步停机序列。
pub fn request_shutdown(reason: &str) -> bool {
    if SHUTDOWN_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        debug!("停机流程已在进行中，忽略重复退出请求: reason={}", reason);
        return false;
    }

    let reason_owned = reason.to_string();
    let started_at = Instant::now();
    info!("退出枢纽已接管停机流程: reason={}", reason_owned);

    // 在单测环境下只验证幂等触发，不真正终止测试进程
    #[cfg(test)]
    {
        let _ = started_at;
        return true;
    }

    #[cfg(not(test))]
    {
        // 启动 5s 独立 OS 线程硬看门狗（严禁依赖 Tokio runtime）
        let watchdog_reason = reason_owned.clone();
        let _ = std::thread::Builder::new()
            .name("shutdown-hard-watchdog".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(SHUTDOWN_WATCHDOG_SECS));
                if let Some(ctx) = SHUTDOWN_CONTEXT.get() {
                    // 强退前在同步锁内强杀本代次子进程（绝不调用 kill_stale_llama_servers(None)）
                    ctx.coordinator.force_kill_all_sync();
                }
                eprintln!(
                    "[shutdown-watchdog] 优雅退出超过 {}s（reason={}），已同步清理子进程并强制退出",
                    SHUTDOWN_WATCHDOG_SECS, watchdog_reason
                );
                std::process::exit(0);
            });

        let rt_handle = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| RUNTIME_HANDLE.get().cloned());

        if let Some(handle) = rt_handle {
            handle.spawn(run_async_shutdown(reason_owned, started_at));
        } else {
            // 降级路径：Tokio runtime 已关闭或不可用时，由独立 OS 线程执行最小同步停机序列
            let _ = std::thread::Builder::new()
                .name("shutdown-sync-fallback".to_string())
                .spawn(move || {
                    if let Some(ctx) = SHUTDOWN_CONTEXT.get() {
                        if !ctx.coordinator.user_data_dir.is_empty() {
                            server::remove_discovery_file_if_owned(
                                std::path::Path::new(&ctx.coordinator.user_data_dir),
                                std::process::id(),
                            );
                        }
                        ctx.coordinator.trigger_shutdown();
                        ctx.coordinator.force_kill_all_sync();
                        ctx.coordinator
                            .flush_all_logs_sync(Duration::from_millis(SHUTDOWN_LOG_FLUSH_TIMEOUT_MS));
                    }
                    let _ = app_log::flush_app_log(Duration::from_millis(
                        SHUTDOWN_LOG_FLUSH_TIMEOUT_MS,
                    ));
                    std::process::exit(0);
                });
        }

        true
    }
}

/// 第二层：唯一异步关闭编排（总预算 ≤ 4s，严格小于 5s 看门狗）：
/// 1. 先删除本实例服务发现文件（防止新请求再连入）；
/// 2. 触发 `coordinator.trigger_shutdown()`（闭合 SSE 流并驱动 Axum `with_graceful_shutdown`）；
/// 3. 有界停止各推理子进程（`≤ 2.5s`）；
/// 4. 统一 deadline 并行刷盘 `app.log` 与各 `runtime.log`（`≤ 500ms`）；
/// 5. 清理托盘图标；
/// 6. 同步确认本代次子进程已终止；
/// 7. `std::process::exit(0)`（保留 `RunEvent::ExitRequested` 的 `prevent_exit()` 不变量）。
#[cfg(not(test))]
async fn run_async_shutdown(reason: String, started_at: Instant) {
    let total_deadline = started_at + Duration::from_secs(SHUTDOWN_TOTAL_BUDGET_SECS);
    info!("开始执行异步有序停机编排: reason={}", reason);

    if let Some(ctx) = SHUTDOWN_CONTEXT.get() {
        // 1. 先自删本实例发现文件
        if !ctx.coordinator.user_data_dir.is_empty() {
            let dir = std::path::PathBuf::from(&ctx.coordinator.user_data_dir);
            let pid = std::process::id();
            let _ = tokio::time::timeout(
                Duration::from_millis(300),
                tokio::task::spawn_blocking(move || {
                    server::remove_discovery_file_if_owned(&dir, pid);
                }),
            )
            .await;
        }

        // 2. 触发停机信号（闭合 SSE 流并让 axum::serve 优雅排空）
        ctx.coordinator.trigger_shutdown();

        // 3. 有界停止所有受管子进程（上限 2.5s，且留足 >= 700ms 给日志刷盘与收尾）
        let stop_budget = total_deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(Duration::from_millis(700))
            .min(Duration::from_millis(SHUTDOWN_GUARD_STOP_CAP_MS));
        if !stop_budget.is_zero() {
            let coord = ctx.coordinator.clone();
            let _ = tokio::time::timeout(stop_budget, async move {
                let _ = tokio::join!(
                    coord.guard.stop(),
                    coord.embedding_guard.stop(),
                    coord.diffusion_guard.stop(),
                    coord.audio_guard.stop(),
                );
            })
            .await;
        }

        // 4. 统一 deadline 并行刷盘 app.log 与 runtime.log（上限 500ms，下限保底 150ms 防前序超窗导致零刷盘）
        let flush_budget = total_deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(150))
            .min(Duration::from_millis(SHUTDOWN_LOG_FLUSH_TIMEOUT_MS));
        if !flush_budget.is_zero() {
            let coord = ctx.coordinator.clone();
            let app_flush = tokio::task::spawn_blocking(move || {
                let _ = app_log::flush_app_log(flush_budget);
            });
            let runtime_flush = tokio::task::spawn_blocking(move || {
                coord.flush_all_logs_sync(flush_budget);
            });
            let _ = tokio::time::timeout(flush_budget + Duration::from_millis(50), async {
                let _ = tokio::join!(app_flush, runtime_flush);
            })
            .await;
        }

        // 5. 清理系统托盘图标
        if let Some(app) = ctx.app_handle.as_ref() {
            let _ = app.remove_tray_by_id("firefly-ai-engine-tray");
        }

        // 6. 退出前在同步锁内最终确认本代次子进程已终止
        ctx.coordinator.force_kill_all_sync();
    } else {
        let _ = app_log::flush_app_log(Duration::from_millis(SHUTDOWN_LOG_FLUSH_TIMEOUT_MS));
    }

    std::process::exit(0);
}

/// 标记主窗口 WebView2 曾发生崩溃且尚未完成重载：
/// 若自动重载因退避限流或瞬时内存不足未能立即生效，用户下次点击托盘唤起窗口时补做一次 reload。
static WEBVIEW_NEEDS_RELOAD: AtomicBool = AtomicBool::new(false);

/// WebView2 崩溃自动重载限流器：防止持续 OOM 场景下陷入无限高频重载死循环。
///
/// 策略：两次自动重载之间至少间隔 `cooldown_ms`（默认 3s），且滑动窗口 `window_ms`（默认 60s）内
/// 最多自动重载 `max_reloads_in_window`（默认 5）次；超出后交由 `WEBVIEW_NEEDS_RELOAD` 在用户主动唤起时恢复。
#[derive(Debug)]
pub(crate) struct WebViewCrashRecoveryGate {
    cooldown_ms: u64,
    window_ms: u64,
    max_reloads_in_window: usize,
    recent_reloads_ms: Vec<u64>,
}

impl WebViewCrashRecoveryGate {
    pub(crate) fn new(cooldown_ms: u64, window_ms: u64, max_reloads_in_window: usize) -> Self {
        Self {
            cooldown_ms,
            window_ms,
            max_reloads_in_window,
            recent_reloads_ms: Vec::new(),
        }
    }

    pub(crate) fn default_gate() -> Self {
        Self::new(3_000, 60_000, 5)
    }

    /// 判断当前时刻 `now_ms` 是否允许执行自动重载；允许则记录本次时间戳并返回 `true`。
    pub(crate) fn try_acquire(&mut self, now_ms: u64) -> bool {
        self.recent_reloads_ms
            .retain(|&ts| now_ms.saturating_sub(ts) <= self.window_ms);

        if let Some(&last) = self.recent_reloads_ms.last() {
            if now_ms.saturating_sub(last) < self.cooldown_ms {
                return false;
            }
        }

        if self.recent_reloads_ms.len() >= self.max_reloads_in_window {
            return false;
        }

        self.recent_reloads_ms.push(now_ms);
        true
    }
}

#[cfg(target_os = "windows")]
fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 主窗口可见性变化事件名（payload: bool，`true` 表示显示，`false` 表示隐藏到托盘）
const WINDOW_VISIBILITY_EVENT: &str = "engine:window-visibility";

/// 获取当前 Axum HTTP 服务实际绑定的端口
#[tauri::command]
async fn get_server_port(coordinator: tauri::State<'_, Arc<EngineCoordinator>>) -> Result<u16, String> {
    let port = *coordinator.active_port.lock().await;
    port.ok_or_else(|| "服务启动中，暂未分配端口".to_string())
}

/// 查询主窗口当前是否可见（供前端在静默启动 `--silent` 或热重载后同步初始可见性；
/// S1：改签名为 `AppHandle`，主窗口尚未创建或已空闲销毁时安全返回 `false`）
#[tauri::command]
fn is_main_window_visible(app: tauri::AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

/// 切换当前 WebView 窗口 DevTools 开关（与 desktop 端对齐：生产包 Ctrl+Shift+F12、开发态 F12 触发）。
/// 注：Windows WebView2 底层不支持编程关闭 DevTools（`is_devtools_open()` 恒返回 `false`），
/// Windows 端表现为打开 DevTools 窗口，关闭需点击 DevTools 窗口自身关闭按钮；macOS/Linux 支持双向切换。
#[tauri::command]
fn toggle_devtools(window: tauri::WebviewWindow) {
    #[cfg(any(debug_assertions, feature = "devtools"))]
    {
        if window.is_devtools_open() {
            window.close_devtools();
            debug!("开发者工具已关闭");
        } else {
            window.open_devtools();
            debug!("开发者工具已打开");
        }
    }
    #[cfg(not(any(debug_assertions, feature = "devtools")))]
    {
        let _ = window;
        debug!("当前构建未启用 devtools feature，忽略切换请求");
    }
}

/// 弹出系统原生目录选择对话框
#[tauri::command]
async fn select_directory(default_path: Option<String>) -> Result<Option<String>, String> {
    let mut dialog = rfd::AsyncFileDialog::new();
    if let Some(ref dp) = default_path {
        let p = std::path::Path::new(dp);
        if p.exists() {
            dialog = dialog.set_directory(p);
        }
    }
    let folder = dialog.set_title("选择模型存储目录").pick_folder().await;
    Ok(folder.map(|f| f.path().to_string_lossy().to_string()))
}

/// 在当前 UI 线程上还原、显示、前置聚焦主窗口并广播可见性事件（仅供主线程或 `on_page_load` 回调调用）
fn present_window_on_current_thread(window: &tauri::WebviewWindow) {
    if WEBVIEW_NEEDS_RELOAD.swap(false, Ordering::SeqCst) {
        warn!("检测到主窗口 WebView 曾崩溃待恢复，唤起时触发 reload");
        if let Err(e) = window.reload() {
            warn!("主窗口 reload 失败: {}", e);
            WEBVIEW_NEEDS_RELOAD.store(true, Ordering::SeqCst);
        }
    }
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();

    #[cfg(target_os = "windows")]
    bring_window_to_front_windows(window);

    let _ = window.emit(WINDOW_VISIBILITY_EVENT, true);
}

/// 通过 `run_on_main_thread` 将已存在的 `"main"` 窗口还原前置
fn present_existing_main_window(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = app_handle.get_webview_window("main") {
            present_window_on_current_thread(&window);
        } else {
            warn!("未找到主窗口，无法显示");
        }
    });
}

/// 为 Windows 主窗口设置原生高清晰度图标（修复任务栏图标模糊问题）
#[cfg(target_os = "windows")]
fn apply_windows_high_dpi_icon(window: &tauri::WebviewWindow) {
    if let Ok(hwnd) = window.hwnd() {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON,
            LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, WM_SETICON,
        };

        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            // 32512 是 tauri-winres 注入的主应用图标资源 ID (IDI_APPLICATION)
            let resource_id = 32512 as usize as *const u16;

            let cx_big = GetSystemMetrics(SM_CXICON);
            let cy_big = GetSystemMetrics(SM_CYICON);
            let hicon_big = LoadImageW(
                hinstance,
                resource_id,
                IMAGE_ICON,
                cx_big,
                cy_big,
                LR_DEFAULTCOLOR,
            );
            if !hicon_big.is_null() {
                SendMessageW(
                    hwnd.0 as HWND,
                    WM_SETICON,
                    ICON_BIG as usize,
                    hicon_big as isize,
                );
            }

            let cx_small = GetSystemMetrics(SM_CXSMICON);
            let cy_small = GetSystemMetrics(SM_CYSMICON);
            let hicon_small = LoadImageW(
                hinstance,
                resource_id,
                IMAGE_ICON,
                cx_small,
                cy_small,
                LR_DEFAULTCOLOR,
            );
            if !hicon_small.is_null() {
                SendMessageW(
                    hwnd.0 as HWND,
                    WM_SETICON,
                    ICON_SMALL as usize,
                    hicon_small as isize,
                );
            }
        }
    }
}

/// S1 单一真源：确保 `"main"` 窗口存在并可见前置（冷创建 / 隐藏态唤醒 / 并发建窗去重 / DestroyPending 等待）。
///
/// 线程亲和性实证（tauri-runtime-wry 2.11.4 Windows）：
/// `WebviewWindowBuilder::from_config().build()` 内部通过 `EventLoopProxy` 派发 `CreateWebview`
/// 并在当前线程同步等待回包，必须在独立后台线程（`tokio::task::spawn_blocking`）执行，
/// 严禁在 `run_on_main_thread` 内调用，否则触发事件循环通道死锁。
pub async fn ensure_main_window(app: &tauri::AppHandle) -> Result<tauri::WebviewWindow, String> {
    let lifecycle = window_lifecycle();

    // 1. 协调进入建窗/复用临界区：绝不跨越 `spawn_blocking` 长时间持锁，
    //    利用 `watch::Receiver<WindowLifecyclePhase>` 电平等待 `DestroyPending` / `Creating` 完成。
    let active_gen = loop {
        let wait_action = {
            let mut state = lifecycle.lock().await;
            match state.phase {
                WindowLifecyclePhase::DestroyPending => {
                    if app.get_webview_window("main").is_none() {
                        state.mark_destroyed();
                        continue;
                    }
                    Err((
                        state.subscribe_phase(),
                        WindowLifecyclePhase::DestroyPending,
                        Duration::from_secs(WINDOW_DESTROY_WAIT_SECS),
                    ))
                }
                WindowLifecyclePhase::Creating => Err((
                    state.subscribe_phase(),
                    WindowLifecyclePhase::Creating,
                    Duration::from_secs(WINDOW_BUILD_TIMEOUT_SECS),
                )),
                WindowLifecyclePhase::Absent
                | WindowLifecyclePhase::Visible
                | WindowLifecyclePhase::Hidden => {
                    let gen = state.bump_generation_and_cancel_timer();
                    if let Some(existing) = app.get_webview_window("main") {
                        state.set_phase(WindowLifecyclePhase::Visible);
                        drop(state);
                        present_existing_main_window(app);
                        return Ok(existing);
                    }
                    // 标记 Creating 后立刻释锁再进入 spawn_blocking，防止阻塞事件回调与并发唤起
                    state.set_phase(WindowLifecyclePhase::Creating);
                    Ok(gen)
                }
            }
        };

        match wait_action {
            Ok(gen) => break gen,
            Err((mut rx, waiting_phase, timeout_dur)) => {
                let timed_out = tokio::time::timeout(
                    timeout_dur,
                    rx.wait_for(|p| *p != waiting_phase),
                )
                .await
                .is_err();
                if timed_out && waiting_phase == WindowLifecyclePhase::DestroyPending {
                    let mut st = lifecycle.lock().await;
                    if st.phase == WindowLifecyclePhase::DestroyPending {
                        if app.get_webview_window("main").is_some() {
                            return Err("主窗口仍在销毁中，请稍后重试".to_string());
                        }
                        st.mark_destroyed();
                    }
                } else if timed_out && waiting_phase == WindowLifecyclePhase::Creating {
                    return Err(format!(
                        "等待并发主窗口创建超时（>{}s）",
                        WINDOW_BUILD_TIMEOUT_SECS
                    ));
                }
            }
        }
    };

    // 2. 冷建窗路径：读取 tauri.conf.json 中的 "main" 静态配置（单一真源）
    let main_config = match app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .cloned()
    {
        Some(cfg) => cfg,
        None => {
            let mut st = lifecycle.lock().await;
            if st.phase == WindowLifecyclePhase::Creating && st.generation == active_gen {
                st.set_phase(WindowLifecyclePhase::Absent);
            }
            return Err("tauri.conf.json 中缺少 label=\"main\" 的窗口配置".to_string());
        }
    };

    let page_loaded = Arc::new(AtomicBool::new(false));
    let page_loaded_for_cb = page_loaded.clone();
    let app_for_build = app.clone();

    // 在独立的后台线程执行 build()；若 8s 超时后仍晚到返回，由内部代次校验销毁孤儿窗口
    let (result_tx, result_rx) =
        tokio::sync::oneshot::channel::<Result<tauri::WebviewWindow, String>>();
    let app_for_late_cleanup = app.clone();
    tauri::async_runtime::spawn(async move {
        let build_res = tokio::task::spawn_blocking(move || {
            let builder = tauri::WebviewWindowBuilder::from_config(&app_for_build, &main_config)
                .map_err(|e| format!("WebviewWindowBuilder::from_config 失败: {}", e))?
                .visible(false)
                .background_color(tauri::window::Color(15, 23, 42, 255))
                .on_page_load(move |win, payload| {
                    if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished)
                        && !page_loaded_for_cb.swap(true, Ordering::SeqCst)
                    {
                        present_window_on_current_thread(&win);
                    }
                });

            match builder.build() {
                Ok(win) => Ok(win),
                Err(err) => {
                    // 并发重名兜底：若底层已存在 "main" 窗口则直接复用
                    if let Some(existing) = app_for_build.get_webview_window("main") {
                        warn!("建窗遇到并发重名（{}），直接复用现有 main 窗口", err);
                        Ok(existing)
                    } else {
                        Err(format!("创建 main WebviewWindow 失败: {}", err))
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|join_err| Err(format!("建窗 blocking 任务异常退出: {}", join_err)));

        if let Err(Ok(late_win)) = result_tx.send(build_res) {
            // 调用方已超时放弃本次建窗，检查代次后在主线程销毁晚到的孤儿窗口
            let is_stale = {
                let st = window_lifecycle().lock().await;
                st.phase != WindowLifecyclePhase::Creating || st.generation != active_gen
            };
            if is_stale {
                warn!("建窗任务在超时后晚到返回，于主线程销毁孤儿 main 窗口");
                let _ = app_for_late_cleanup.run_on_main_thread(move || {
                    let _ = late_win.destroy();
                });
            }
        }
    });

    let built_window = match tokio::time::timeout(
        Duration::from_secs(WINDOW_BUILD_TIMEOUT_SECS),
        result_rx,
    )
    .await
    {
        Ok(Ok(Ok(win))) => win,
        Ok(Ok(Err(err))) => {
            let mut st = lifecycle.lock().await;
            if st.phase == WindowLifecyclePhase::Creating && st.generation == active_gen {
                st.set_phase(WindowLifecyclePhase::Absent);
            }
            return Err(err);
        }
        Ok(Err(_closed)) => {
            let mut st = lifecycle.lock().await;
            if st.phase == WindowLifecyclePhase::Creating && st.generation == active_gen {
                st.set_phase(WindowLifecyclePhase::Absent);
            }
            return Err("建窗协程意外中止".to_string());
        }
        Err(_elapsed) => {
            // 超时：递增代次复位 Absent，并于主线程亲和域清理半成品窗口
            warn!(
                "创建 main 主窗口超过 {}s 超时，将在主线程清理半成品并复位 Absent",
                WINDOW_BUILD_TIMEOUT_SECS
            );
            {
                let mut st = lifecycle.lock().await;
                if st.phase == WindowLifecyclePhase::Creating && st.generation == active_gen {
                    st.bump_generation_and_cancel_timer();
                    st.set_phase(WindowLifecyclePhase::Absent);
                }
            }
            let ah = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(half_built) = ah.get_webview_window("main") {
                    let _ = half_built.destroy();
                }
            });
            return Err(format!(
                "创建 main 主窗口超时（>{}s）",
                WINDOW_BUILD_TIMEOUT_SECS
            ));
        }
    };

    // 3. Windows COM / Win32 亲和收尾：在主线程挂载 WebView2 崩溃恢复与高清图标
    #[cfg(target_os = "windows")]
    {
        let win_for_ui = built_window.clone();
        let app_for_ui = app.clone();
        let (ui_tx, ui_rx) = tokio::sync::oneshot::channel::<()>();
        if app
            .run_on_main_thread(move || {
                attach_webview2_crash_recovery(&win_for_ui, app_for_ui);
                apply_windows_high_dpi_icon(&win_for_ui);
                let _ = ui_tx.send(());
            })
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), ui_rx).await;
        }
    }

    {
        let mut st = lifecycle.lock().await;
        if st.phase == WindowLifecyclePhase::Creating && st.generation == active_gen {
            st.set_phase(WindowLifecyclePhase::Visible);
        }
    }

    // 4. 3s 兜底 show()：若页面加载回调未在 3s 内触发（例如慢速冷启或本地资源异常），强制展示保障可用性
    let app_fallback = app.clone();
    let page_loaded_fallback = page_loaded.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(WINDOW_PAGE_LOAD_FALLBACK_SECS)).await;
        if page_loaded_fallback.swap(true, Ordering::SeqCst) {
            return;
        }
        let should_show = {
            let st = window_lifecycle().lock().await;
            st.phase == WindowLifecyclePhase::Visible && st.generation == active_gen
        };
        if should_show {
            debug!("主窗口冷创建超过 {}s 尚未收到 PageLoadFinished，触发兜底显示", WINDOW_PAGE_LOAD_FALLBACK_SECS);
            present_existing_main_window(&app_fallback);
        }
    });

    Ok(built_window)
}

/// 异步唤起主窗口（托盘点击 / 非静默启动入口，不阻塞调用方 UI 线程）
pub fn show_main_window(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = ensure_main_window(&app_handle).await {
            warn!("唤起主窗口失败: {}", e);
        }
    });
}

/// 窗口被用户关闭隐藏后的异步状态迁移与唯一 10 分钟空闲销毁计时器启动
async fn on_main_window_hidden(app: tauri::AppHandle) {
    let mut state = window_lifecycle().lock().await;
    // 复核窗口仍存在且确实处于隐藏态（防止 CloseRequested 与紧随其后的托盘唤起竞态）
    let still_hidden = app
        .get_webview_window("main")
        .map(|w| !w.is_visible().unwrap_or(false))
        .unwrap_or(false);
    if !still_hidden {
        return;
    }

    let captured_gen = state.mark_hidden();
    let app_for_timer = app.clone();
    let timer = tauri::async_runtime::spawn(async move {
        let mut wait_duration = Duration::from_secs(WINDOW_IDLE_DESTROY_SECS);
        loop {
            tokio::time::sleep(wait_duration).await;

            // 先检查活跃业务门禁：有下载/解压/迁移/引擎 Starting/未过期 ui_intent 时顺延 60s 重查
            if let Some(probe) = IDLE_ACTIVITY_PROBE.get() {
                if probe.is_busy_for_window_destroy().await {
                    debug!(
                        "主窗口空闲销毁门禁命中活跃任务，顺延 {}s 后复查 (gen={})",
                        WINDOW_IDLE_DEFER_SECS, captured_gen
                    );
                    wait_duration = Duration::from_secs(WINDOW_IDLE_DEFER_SECS);
                    continue;
                }
            }

            let destroy_ctx = {
                let mut st = window_lifecycle().lock().await;
                if st.generation != captured_gen || st.phase != WindowLifecyclePhase::Hidden {
                    return;
                }
                let Some(win) = app_for_timer.get_webview_window("main") else {
                    st.set_phase(WindowLifecyclePhase::Absent);
                    st.idle_timer = None;
                    return;
                };
                if win.is_visible().unwrap_or(false) {
                    st.set_phase(WindowLifecyclePhase::Visible);
                    st.idle_timer = None;
                    return;
                }
                st.try_enter_destroy_pending(captured_gen)
                    .map(|phase_rx| (win, phase_rx))
            };

            let Some((win, mut phase_rx)) = destroy_ctx else {
                return;
            };

            info!(
                "主窗口已隐藏满 {}s 且无活跃任务，执行空闲销毁以释放 WebView2 内存 (gen={})",
                WINDOW_IDLE_DESTROY_SECS, captured_gen
            );
            if let Err(e) = win.destroy() {
                warn!("空闲销毁主窗口失败，顺延 {}s 重试: {}", WINDOW_IDLE_DEFER_SECS, e);
                let still_exists = app_for_timer.get_webview_window("main").is_some();
                {
                    let mut st = window_lifecycle().lock().await;
                    if st.phase == WindowLifecyclePhase::DestroyPending {
                        if still_exists {
                            st.set_phase(WindowLifecyclePhase::Hidden);
                        } else {
                            st.mark_destroyed();
                            return;
                        }
                    } else {
                        return;
                    }
                }
                wait_duration = Duration::from_secs(WINDOW_IDLE_DEFER_SECS);
                continue;
            }

            // 等待 WindowEvent::Destroyed（watch 电平触发，上限 2s），超时则由本协程兜底复位 Absent
            let _ = tokio::time::timeout(
                Duration::from_secs(WINDOW_DESTROY_WAIT_SECS),
                phase_rx.wait_for(|p| *p != WindowLifecyclePhase::DestroyPending),
            )
            .await;
            let mut st = window_lifecycle().lock().await;
            if st.phase == WindowLifecyclePhase::DestroyPending
                && app_for_timer.get_webview_window("main").is_none()
            {
                st.mark_destroyed();
            }
            return;
        }
    });

    state.idle_timer = Some(timer);
}

/// 收到 `WindowEvent::Destroyed` 后的异步状态收敛（校验窗口确实不存在或处于 DestroyPending，防晚到旧事件误清新建窗口）
async fn on_main_window_destroyed(app: tauri::AppHandle) {
    let mut state = window_lifecycle().lock().await;
    if state.phase == WindowLifecyclePhase::DestroyPending
        || (state.phase != WindowLifecyclePhase::Creating
            && app.get_webview_window("main").is_none())
    {
        state.mark_destroyed();
    }
}

/// Windows 跨进程唤起主窗口前置兜底：
/// 依次执行 `SW_RESTORE`/`SW_SHOW`、临时 `AttachThreadInput` 提权 `SetForegroundWindow`，
/// 以及在仍被系统前台锁拦截时的瞬态 `HWND_TOPMOST -> HWND_NOTOPMOST` 置顶（不锁死置顶）。
#[cfg(target_os = "windows")]
fn bring_window_to_front_windows(window: &tauri::WebviewWindow) {
    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        SetForegroundWindow, SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW,
    };

    let raw_hwnd = hwnd.0 as HWND;
    unsafe {
        if IsIconic(raw_hwnd) != 0 {
            ShowWindow(raw_hwnd, SW_RESTORE);
        } else {
            ShowWindow(raw_hwnd, SW_SHOW);
        }

        let fg_hwnd = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg_hwnd.is_null() {
            GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut())
        } else {
            0
        };

        let attached =
            fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(fg_tid, cur_tid, 1) != 0;

        BringWindowToTop(raw_hwnd);
        let focused = SetForegroundWindow(raw_hwnd) != 0;

        if attached {
            AttachThreadInput(fg_tid, cur_tid, 0);
        }

        if !focused || GetForegroundWindow() != raw_hwnd {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
            SetWindowPos(raw_hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            SetWindowPos(raw_hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
            BringWindowToTop(raw_hwnd);
            SetForegroundWindow(raw_hwnd);
        }
    }
}

/// 为 Windows 主窗口挂载 WebView2 `ProcessFailed` 崩溃自恢复监听。
///
/// 背景：大批量文件分析触发系统虚拟内存紧张时，`msedgewebview2.exe` 渲染进程可能因
/// `STATUS_NO_MEMORY (0xe0000008)` 崩溃，而 Tauri Rust 宿主进程仍在运行，表现为窗口白屏/点击无响应。
/// 监听 `ProcessFailed` 后立即记录崩溃类型并在限流保护下自动 `Reload()` 拉起新渲染进程。
#[cfg(target_os = "windows")]
fn attach_webview2_crash_recovery(window: &tauri::WebviewWindow, app_handle: tauri::AppHandle) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PROCESS_FAILED_KIND,
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    };
    use webview2_com::ProcessFailedEventHandler;

    let gate = Arc::new(StdMutex::new(WebViewCrashRecoveryGate::default_gate()));

    let res = window.with_webview(move |platform_webview| {
        let controller = platform_webview.controller();
        let core_webview2 = match unsafe { controller.CoreWebView2() } {
            Ok(wv) => wv,
            Err(e) => {
                warn!("获取 CoreWebView2 失败，跳过崩溃自恢复监听挂载: {:?}", e);
                return;
            }
        };

        let handler = ProcessFailedEventHandler::create(Box::new(move |sender, args| {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(0);
            if let Some(ref a) = args {
                let _ = unsafe { a.ProcessFailedKind(&mut kind) };
            }

            let (kind_name, should_reload) = match kind {
                COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
                    ("BrowserProcessExited", true)
                }
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => {
                    ("RenderProcessExited", true)
                }
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
                    ("RenderProcessUnresponsive", true)
                }
                COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => {
                    ("FrameRenderProcessExited", true)
                }
                COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED => {
                    ("GpuProcessExited", false)
                }
                other => {
                    error!("WebView2 发生未分类进程异常: kind={:?}", other.0);
                    ("Other", false)
                }
            };

            error!(
                kind = kind_name,
                raw_kind = kind.0,
                "检测到 WebView2 进程崩溃或无响应（可能由系统虚拟内存不足/OOM 触发）"
            );

            if !should_reload {
                return Ok(());
            }

            let allow_now = gate
                .lock()
                .map(|mut g| g.try_acquire(now_epoch_ms()))
                .unwrap_or(false);

            if !allow_now {
                warn!(
                    kind = kind_name,
                    "WebView2 自动重载触发限流，已标记待用户唤起窗口时恢复"
                );
                WEBVIEW_NEEDS_RELOAD.store(true, Ordering::SeqCst);
                return Ok(());
            }

            // 优先通过 WebView2 原生 sender.Reload() 恢复；若失败则回退到 Tauri 主线程 window.reload()
            let reloaded = sender
                .as_ref()
                .map(|wv| unsafe { wv.Reload() }.is_ok())
                .unwrap_or(false);

            if reloaded {
                WEBVIEW_NEEDS_RELOAD.store(false, Ordering::SeqCst);
                info!(kind = kind_name, "WebView2 崩溃后已触发自动 Reload 恢复");
            } else {
                warn!(
                    kind = kind_name,
                    "WebView2 原生 Reload 失败，尝试通过 Tauri 主线程重新加载主窗口"
                );
                let ah = app_handle.clone();
                let _ = app_handle.run_on_main_thread(move || {
                    if let Some(win) = ah.get_webview_window("main") {
                        if let Err(e) = win.reload() {
                            warn!("Tauri 主窗口兜底 reload 失败: {}", e);
                            WEBVIEW_NEEDS_RELOAD.store(true, Ordering::SeqCst);
                        } else {
                            WEBVIEW_NEEDS_RELOAD.store(false, Ordering::SeqCst);
                        }
                    }
                });
            }

            Ok(())
        }));

        let mut token = 0i64;
        if let Err(e) = unsafe { core_webview2.add_ProcessFailed(&handler, &mut token) } {
            warn!("注册 WebView2 ProcessFailed 回调失败: {:?}", e);
        } else {
            debug!("已挂载 WebView2 ProcessFailed 崩溃自恢复监听 (token={})", token);
        }
    });

    if let Err(e) = res {
        warn!("挂载 WebView2 崩溃自恢复监听失败: {}", e);
    }
}

/// 按引擎权威语言返回系统托盘菜单「打开 / 退出」本地化文案（覆盖 10 语种白名单，未配置默认中文）
pub(crate) fn tray_menu_labels(locale: Option<engine::Locale>) -> (&'static str, &'static str) {
    match locale {
        Some(engine::Locale::EnUs) => ("Open", "Quit"),
        Some(engine::Locale::JaJp) => ("開く", "終了"),
        Some(engine::Locale::KoKr) => ("열기", "종료"),
        Some(engine::Locale::FrFr) => ("Ouvrir", "Quitter"),
        Some(engine::Locale::DeDe) => ("Öffnen", "Beenden"),
        Some(engine::Locale::EsEs) => ("Abrir", "Salir"),
        Some(engine::Locale::RuRu) => ("Открыть", "Выход"),
        Some(engine::Locale::PtPt) => ("Abrir", "Sair"),
        Some(engine::Locale::ArEg) => ("فتح", "خروج"),
        Some(engine::Locale::ZhCn) | None => ("打开", "退出"),
    }
}

/// 按指定语言刷新系统托盘右键菜单文案（启动期初始化与运行态 POST /api/engine/language 复用）
pub(crate) fn refresh_tray_menu(app: &tauri::AppHandle, locale: Option<engine::Locale>) -> bool {
    let (open_label, quit_label) = tray_menu_labels(locale);
    let open_item = match MenuItem::with_id(app, "open", open_label, true, None::<&str>) {
        Ok(item) => item,
        Err(e) => {
            warn!("创建托盘菜单项「{}」失败: {}", open_label, e);
            return false;
        }
    };
    let separator = match PredefinedMenuItem::separator(app) {
        Ok(item) => item,
        Err(e) => {
            warn!("创建托盘菜单分隔线失败: {}", e);
            return false;
        }
    };
    let quit_item = match MenuItem::with_id(app, "quit", quit_label, true, None::<&str>) {
        Ok(item) => item,
        Err(e) => {
            warn!("创建托盘菜单项「{}」失败: {}", quit_label, e);
            return false;
        }
    };
    let menu = match Menu::with_items(app, &[&open_item, &separator, &quit_item]) {
        Ok(menu) => menu,
        Err(e) => {
            warn!("组装托盘菜单失败: {}", e);
            return false;
        }
    };

    let Some(tray) = app.tray_by_id("firefly-ai-engine-tray") else {
        warn!("未找到托盘图标（id=firefly-ai-engine-tray），跳过菜单挂载");
        return false;
    };

    if let Err(e) = tray.set_menu(Some(menu)) {
        warn!("挂载托盘菜单失败: {}", e);
        return false;
    }
    true
}

/// 给托盘图标挂载「打开 / 退出」菜单并绑定事件。
///
/// `tauri.conf.json` 的 `trayIcon` 只负责图标与 tooltip，菜单项必须在运行时组装，
/// 否则托盘点开是空菜单。
/// 同时绑定左键双击直接唤起主窗口（menuOnLeftClick=false，避免单击弹菜单抢走双击）。
fn setup_tray_menu(app: &tauri::AppHandle, locale: Option<engine::Locale>) {
    if !refresh_tray_menu(app, locale) {
        return;
    }

    let Some(tray) = app.tray_by_id("firefly-ai-engine-tray") else {
        return;
    };

    // 菜单点击：打开主窗口 / 优雅退出
    let app_handle = app.clone();
    tray.on_menu_event(move |tray_app, event| {
        match event.id().as_ref() {
            "open" => {
                show_main_window(tray_app);
            }
            "quit" => {
                info!("收到托盘「退出」请求，经统一退出枢纽优雅关闭...");
                let _ = &app_handle;
                request_shutdown("tray_quit");
            }
            _ => {}
        }
    });

    // 左键单击/双击托盘图标：均直接唤起主窗口（菜单仅右键弹出，见 menuOnLeftClick=false）
    tray.on_tray_icon_event(|tray_app, event| {
        let is_left_activate = matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        );
        if is_left_activate {
            info!("托盘图标左键点击，显示主窗口");
            show_main_window(tray_app.app_handle());
        }
    });
}

/// 构建并运行 Tauri 应用
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 优先拦截 CLI 冒烟探测参数（--backend-check 或 --probe-backend <name>）
    // 命中时执行轻量子进程探测并直接退出，严禁进入 Tauri GUI 与主服务初始化
    if hardware::handle_cli_probe_if_requested() {
        return;
    }
    // 初始化 tracing 日志：控制台 + AppData/logs/app.log 双写。
    // 落盘是为了让进程崩溃 / 被重启后仍能回看启动与错误记录（仅控制台输出会随进程一起消失）。
    //
    // 环境感知级别门控（与 desktop/omni 对齐）：
    // - 开发模式（FIREFLY_ENGINE_DEV=1）：firefly_ai_engine_lib=debug，全量调试信息
    // - 生产模式（默认）：firefly_ai_engine_lib=info，仅关键节点 info/warn/error，debug 不落盘
    //   保留 info 是为了在崩溃后能回溯「引擎何时启动/停止」等关键生命周期事件
    //
    // 可通过 RUST_LOG 环境变量覆盖（tracing_subscriber 标准行为）。
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let default_filter = if std::env::var("FIREFLY_ENGINE_DEV").map(|v| v == "1").unwrap_or(false) {
        "firefly_ai_engine_lib=debug,tower_http=info".to_string()
    } else {
        "firefly_ai_engine_lib=info,tower_http=warn".to_string()
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_filter.parse().unwrap()),
        )
        .json()
        .with_writer(std::io::stdout.and(app_log::FileAppender))
        .init();

    // panic 现场写盘：release 为 panic=abort，hook 仍会先执行
    app_log::install_panic_hook();

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .setup(|app| {
            let app_handle = app.handle().clone();
            let data_dir = crate::resource_scope::user_data_root().unwrap_or_else(|| {
                app_handle
                    .path()
                    .app_data_dir()
                    .expect("无法获取 AppData 目录")
            });
            if let Err(e) = std::fs::create_dir_all(&data_dir) {
                warn!("创建引擎数据目录 {:?} 失败: {}", data_dir, e);
            }

            info!(
                "Firefly AI Engine 数据目录: {:?} (APP_ENV={:?}, FIREFLY_ENGINE_DEV={:?}, WORKTREE_NAME={:?})",
                data_dir,
                std::env::var(crate::resource_scope::ENV_APP_ENV).ok(),
                std::env::var(crate::resource_scope::ENV_ENGINE_DEV).ok(),
                std::env::var(crate::resource_scope::ENV_WORKTREE_NAME).ok()
            );

            // 应用级日志落盘（tracing + panic），崩溃后可追溯
            let log_dir = data_dir.join("logs");
            app_log::init(&log_dir);

            // 加载配置（失败时使用默认配置，但必须确保 data_dir 正确设置）
            // 注意：不能用 unwrap_or_default()，EngineConfig::default() 的 data_dir 是空 PathBuf，
            // 会导致后续 save_to_disk() 将配置写入相对路径 ./config.json 而非 AppData 目录
            let config_store = ConfigStore::new(data_dir.clone());
            let mut loaded_config = config_store.load().unwrap_or_else(|e| {
                warn!("加载配置文件失败，使用默认配置: {}", e);
                config_store.default_config_pub()
            });

            // 宿主启动透传语言参数（CLI --lang / env FIREFLY_LANGUAGE）：
            // 若 Desktop 显式传入合法语言，启动即覆盖 config.language 并尽力落盘，
            // 确保引擎前端挂载与后端状态快照均以 Desktop 当前语言启动，而非回落默认语言。
            if let Some(startup_locale) = engine::resolve_startup_language() {
                let startup_lang = startup_locale.as_str().to_string();
                let current_norm = loaded_config
                    .language
                    .as_deref()
                    .and_then(engine::normalize_locale)
                    .map(|l| l.as_str());
                if current_norm != Some(startup_lang.as_str()) {
                    loaded_config.language = Some(startup_lang.clone());
                    if let Err(e) = loaded_config.save_to_disk() {
                        warn!("持久化启动语言配置 ({}) 失败: {}", startup_lang, e);
                    }
                }
                info!("应用启动语言参数: {}", startup_lang);
            }

            let base_port = loaded_config.base_port;
            let models_dir = loaded_config.models_dir.clone();
            let initial_tray_locale = loaded_config
                .language
                .as_deref()
                .and_then(engine::normalize_locale);

            // 确保模型目录存在
            std::fs::create_dir_all(&models_dir).ok();

            let config = Arc::new(Mutex::new(loaded_config));

            // 资源查找范围：仅自身安装目录（锚定 exe）与用户数据目录
            // 禁止使用可能解析到宿主 desktop 共享 extraResources 的 resource_dir 作为安装根
            let tauri_resource_dir = app_handle.path().resource_dir().ok();
            let install_bin_dirs =
                resource_scope::allowed_install_bin_dirs(tauri_resource_dir.as_deref());
            debug!("资源查找安装目录 bin: {:?}", install_bin_dirs);
            let hardware = Arc::new(HardwareDetector::new(install_bin_dirs.clone()));

            // 初始化驱动合规服务
            let compliance = DriverComplianceService::new();

            let proxy_state = ProxyState::new();

            // 初始化引擎协调器
            // 传入日志目录：llama-server 输出会追加写入 <data_dir>/logs/runtime.log，
            // 并在启动时回灌上一轮尾部日志（崩溃现场不再随内存缓冲一起消失）
            let coordinator = EngineCoordinator::new_with_log_dir(
                hardware.clone(),
                compliance,
                install_bin_dirs,
                config.clone(),
                proxy_state.clone(),
                Some(log_dir.clone()),
            );

            // 启动期收敛 WeMM 迁移残片与死进程孤儿发现文件（严禁触碰 Desktop WAL 与有效模块）
            let migration_cleanup =
                engine::wemm_migration::cleanup_wemm_migration_artifacts(&models_dir);
            if !migration_cleanup.is_empty() {
                info!(
                    "[WeMMMigration] 启动期清理完成: removed={:?}",
                    migration_cleanup
                );
            }
            let orphan_discovery = engine::wemm_discovery::cleanup_orphan_wemm_discovery_files(
                std::path::Path::new(&coordinator.user_data_dir),
            );
            if !orphan_discovery.is_empty() {
                info!(
                    "[WeMMDiscovery] 启动期清理死进程孤儿发现文件: {:?}",
                    orphan_discovery
                );
            }
            let stale_model_temps = server::api::cleanup_stale_model_temp_artifacts(&models_dir);
            if !stale_model_temps.is_empty() {
                info!(
                    "[ModelsCleanup] 启动期清理模型目录临时迁移残留: removed={:?}",
                    stale_model_temps
                );
            }

            let coordinator_clone = coordinator.clone();
            let proxy_state_clone = proxy_state.clone();
            let app_handle_for_server = app_handle.clone();

            // 在后台启动 Axum HTTP 服务器（携带 AppHandle 以支持 open-ui 唤起窗口）
            tauri::async_runtime::spawn(async move {
                match server::start_server(
                    base_port,
                    coordinator_clone.clone(),
                    proxy_state_clone,
                    Some(app_handle_for_server),
                )
                .await
                {
                    Ok(actual_port) => {
                        info!("HTTP 服务绑定端口: {}", actual_port);
                        *coordinator_clone.active_port.lock().await = Some(actual_port);
                    }
                    Err(e) => {
                        tracing::error!("HTTP 服务启动失败: {}", e);
                    }
                }
            });

            app.manage(coordinator.clone());
            // 注册退出枢纽上下文与 Tokio runtime handle（供托盘/stdin_guard/HTTP shutdown 共用）
            register_shutdown_context(coordinator.clone(), Some(app_handle.clone()));

            // 宿主生命周期守护：桌面端以 ENGINE_WATCH_STDIN=1 + stdin 管道拉起本进程时，
            // 一旦宿主进程消失（含 taskkill /F 强杀），stdin 读到 EOF 即主动退出，
            // 并借由自身 Job Object 关闭带走 llama-server，杜绝孤儿进程占用端口与显存。
            stdin_guard::spawn_if_requested(app_handle.clone());

            // 检查是否 --silent / --tray 启动（S1：静默模式绝不创建主窗口，实现 0 WebView2 子进程冷驻留）
            let args: Vec<String> = std::env::args().collect();
            let is_silent = args.contains(&"--silent".to_string()) || args.contains(&"--tray".to_string());

            if !is_silent {
                show_main_window(&app_handle);
            } else {
                info!("以静默模式启动（--silent/--tray），主窗口延迟按需创建（当前 0 WebView2 子进程）");
            }

            // 托盘右键/左键菜单：打开主窗口 / 退出（按启动权威语言本地化）
            // （tauri.conf.json 仅声明托盘图标，菜单项需在此挂载并绑定事件）
            setup_tray_menu(app.handle(), initial_tray_locale);

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_server_port,
            select_directory,
            toggle_devtools,
            is_main_window_visible
        ])
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            match event {
                // 关闭窗口时最小化到托盘而不是退出，并异步启动唯一 10 分钟空闲销毁计时器（绝不在主线程 blocking_lock）
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.hide();
                    let _ = window.emit(WINDOW_VISIBILITY_EVENT, false);
                    let app_handle = window.app_handle().clone();
                    tauri::async_runtime::spawn(on_main_window_hidden(app_handle));
                }
                tauri::WindowEvent::Destroyed => {
                    let app_handle = window.app_handle().clone();
                    tauri::async_runtime::spawn(on_main_window_destroyed(app_handle));
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("构建 Tauri 应用失败")
        .run(|_app_handle, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod acl_capability_tests {
    //! 校验主窗口的 ACL 能力声明（`src-tauri/capabilities/default.json`）。
    //!
    //! 背景：Desktop 通过 `POST /api/engine/open-ui` 深链唤起引擎面板时，Rust 侧以
    //! `window.emit("engine:ui-intent")` 通知前端。Tauri 2 对 webview 默认零权限，
    //! 缺少 `core:event:allow-listen` 时前端 `listen()` 会抛
    //! `event.listen not allowed`，表现为「只前置窗口、不切换面板」。
    //!
    //! 本模块直接对**编译期解析后的 runtime authority** 调用 `resolve_access`，
    //! 因此无需启动 WebView2 即可确证 ACL 是否生效——避免依赖真实浏览器运行时。

    use tauri::ipc::Origin;

    /// 主窗口（label = `main`）必须被授予事件监听 / 取消监听权限。
    #[test]
    fn main_window_can_listen_and_unlisten_events() {
        let mut ctx: tauri::Context<tauri::Wry> = tauri::generate_context!();
        let authority = ctx.runtime_authority_mut();

        for command in ["plugin:event|listen", "plugin:event|unlisten"] {
            assert!(
                authority
                    .resolve_access(command, "main", "main", &Origin::Local)
                    .is_some(),
                "主窗口 main 未被授予 {command} 权限；\
                 请检查 src-tauri/capabilities/default.json 是否声明 core:event:allow-listen"
            );
        }
    }

    /// 反向断言：能力声明限定 `windows: ["main"]`，未声明的 label 不应获得该权限。
    ///
    /// 若本断言失败，说明能力被误声明为全局（缺少 windows 约束），
    /// 会把事件监听权限扩散到所有窗口。
    #[test]
    fn undeclared_window_labels_are_not_granted_event_permissions() {
        let mut ctx: tauri::Context<tauri::Wry> = tauri::generate_context!();
        let authority = ctx.runtime_authority_mut();

        assert!(
            authority
                .resolve_access(
                    "plugin:event|listen",
                    "not-a-declared-window",
                    "not-a-declared-webview",
                    &Origin::Local,
                )
                .is_none(),
            "未声明的窗口 label 不应获得事件监听权限，能力声明可能缺少 windows 约束"
        );
    }
}

#[cfg(test)]
mod webview_crash_recovery_tests {
    use super::WebViewCrashRecoveryGate;

    #[test]
    fn cooldown_blocks_rapid_reloads_and_allows_after_interval() {
        let mut gate = WebViewCrashRecoveryGate::new(3_000, 60_000, 5);
        assert!(gate.try_acquire(10_000));
        assert!(!gate.try_acquire(11_000));
        assert!(!gate.try_acquire(12_999));
        assert!(gate.try_acquire(13_000));
    }

    #[test]
    fn window_cap_stops_infinite_oom_loop_and_recovers_after_window() {
        let mut gate = WebViewCrashRecoveryGate::new(3_000, 60_000, 2);
        assert!(gate.try_acquire(10_000));
        assert!(gate.try_acquire(15_000));
        // 已达 60s 窗口内上限 2 次
        assert!(!gate.try_acquire(20_000));
        // 超过 60s 后旧记录滑出窗口，恢复允许
        assert!(gate.try_acquire(75_000));
    }
}

#[cfg(test)]
mod tray_menu_i18n_tests {
    use super::tray_menu_labels;
    use crate::engine::Locale;

    #[test]
    fn tray_menu_labels_covers_all_locales_and_fallback() {
        assert_eq!(tray_menu_labels(None), ("打开", "退出"));
        assert_eq!(tray_menu_labels(Some(Locale::ZhCn)), ("打开", "退出"));
        assert_eq!(tray_menu_labels(Some(Locale::EnUs)), ("Open", "Quit"));
        assert_eq!(tray_menu_labels(Some(Locale::JaJp)), ("開く", "終了"));
        assert_eq!(tray_menu_labels(Some(Locale::KoKr)), ("열기", "종료"));
        assert_eq!(tray_menu_labels(Some(Locale::FrFr)), ("Ouvrir", "Quitter"));
        assert_eq!(tray_menu_labels(Some(Locale::DeDe)), ("Öffnen", "Beenden"));
        assert_eq!(tray_menu_labels(Some(Locale::EsEs)), ("Abrir", "Salir"));
        assert_eq!(tray_menu_labels(Some(Locale::RuRu)), ("Открыть", "Выход"));
        assert_eq!(tray_menu_labels(Some(Locale::PtPt)), ("Abrir", "Sair"));
        assert_eq!(tray_menu_labels(Some(Locale::ArEg)), ("فتح", "خروج"));
    }
}

#[cfg(test)]
mod window_lifecycle_tests {
    use super::{WindowLifecyclePhase, WindowLifecycleState};

    /// S1：验证主窗口生命周期状态机代次单调递增、过期计时器拒绝销毁与 DestroyPending -> Absent 转换
    #[test]
    fn lifecycle_state_machine_rejects_stale_generation_and_handles_destroy() {
        let mut st = WindowLifecycleState::new();
        assert_eq!(st.phase, WindowLifecyclePhase::Absent);

        // 1. 首次隐藏捕获 gen1
        let gen1 = st.mark_hidden();
        assert_eq!(st.phase, WindowLifecyclePhase::Hidden);
        assert_eq!(gen1, 1);

        // 2. 用户在 10 分钟内重新唤起窗口（代次递增到 gen2），旧 gen1 到期必须被拒绝
        let gen2 = st.bump_generation_and_cancel_timer();
        st.phase = WindowLifecyclePhase::Visible;
        assert_eq!(gen2, 2);
        assert!(st.try_enter_destroy_pending(gen1).is_none());

        // 3. 再次隐藏捕获 gen3，到期匹配 gen3 允许进入 DestroyPending，随后 Destroyed 复位 Absent
        let gen3 = st.mark_hidden();
        assert_eq!(gen3, 3);
        assert!(st.try_enter_destroy_pending(gen3).is_some());
        assert_eq!(st.phase, WindowLifecyclePhase::DestroyPending);

        st.mark_destroyed();
        assert_eq!(st.phase, WindowLifecyclePhase::Absent);
    }

    /// S1：验证 tauri.conf.json 中 main 窗口静态配置为 create=false（静默启动 0 WebView2 子进程基础契约）
    #[test]
    fn tauri_conf_main_window_has_create_false() {
        let ctx: tauri::Context<tauri::Wry> = tauri::generate_context!();
        let main_win = ctx
            .config()
            .app
            .windows
            .iter()
            .find(|w| w.label == "main")
            .expect("tauri.conf.json 必须包含 label=main 窗口配置");
        assert!(!main_win.create, "S1 要求 main 窗口静态配置 create=false");
        assert!(!main_win.visible, "S1 要求 main 窗口初始 visible=false");
    }
}
