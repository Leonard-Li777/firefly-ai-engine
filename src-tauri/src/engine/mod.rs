pub mod flag_detector;
pub mod focus_job;
pub mod gguf_parser;
pub mod log_store;
pub mod p0_gate;
pub mod param_builder;
pub mod process_guard;
pub mod scheduler;
pub mod wemm_discovery;
pub mod wemm_migration;
pub mod wemm_runner;

use std::sync::atomic::AtomicBool;

pub use flag_detector::{FlagDetector, ServerFeatureFlags};
pub use focus_job::{
    CancelToken, FocusJob, FocusJobController, FocusJobProfile, FocusJobRegistry, WaveSpec,
};
pub use gguf_parser::GgufMetadata;
pub use log_store::RuntimeLogStore;
pub use param_builder::{
    AuxFileSpec, AuxFileValidationError, EngineParams, LaunchProfile, ModelInfo, ParamBuilder,
};
pub use process_guard::{
    LogEntry, LogSnapshot, ProcessError, ProcessEvent, ProcessGuard, ProcessLifecycleState,
    ProcessRegistry, ProcessStatus, StopOutcome,
};
pub use scheduler::{EngineScheduler, InstalledEngine};
pub use wemm_runner::{
    EngineSseWeMMSummary, RuntimeSlotErrorCode, StatusChangeNotifier, WeMMErrorKind, WeMMFocusJob,
    WeMMProfileResponse, WeMMRunner, WeMMServerSlot, WeMMVramProfile, ENGINE_TOKEN_ENV_VAR,
    ENGINE_TOKEN_HEADER, WEMM_EMBED_SERVER_NAME, WEMM_EMBED_SLOT, WEMM_JOB_KIND,
    WEMM_VIDEO_SERVER_NAME, WEMM_VIDEO_SLOT,
};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::hardware::{DriverComplianceService, HardwareDetector};
use crate::config::{EngineConfig, find_available_port};
use crate::server::proxy::ProxyState;

/// llama-server 冷启动就绪预算（秒）。
///
/// 实测 MiniCPM-V-4.6-Q4_K_M + mmproj、ctx=131072 在 RTX 3060 上冷载约 **21.3s**；
/// 更大参数量的模型 / 更长上下文会更久。原预算 15s 会在模型真正就绪之前就判定超时，
/// 进而误杀一个健康的 llama-server 进程（并让状态落到 Failed）。此处给足冷载余量；
/// 子进程若中途退出，`wait_ready` 会通过 `is_running()` 提前失败，不会白等满整个预算。
const LLAMA_READY_TIMEOUT_SECS: u64 = 120;

/// API 工作态 RAII 卫士：请求进入时活跃计数+1，结束/中断析构时原子计数-1并在归零时广播状态变更
pub struct RequestGuard {
    active_requests: Arc<AtomicUsize>,
    coordinator: std::sync::Weak<EngineCoordinator>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let prev = self.active_requests.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            if let Some(coord) = self.coordinator.upgrade() {
                coord.in_flight_notify.notify_waiters();
                tokio::spawn(async move {
                    coord.notify_status_changed().await;
                });
            }
        }
    }
}

/// 解析服务发现与同源身份校验使用的 `user_data_dir`：
/// 优先级：`$FIREFLY_USER_DATA_DIR` > CLI `--discovery-dir` > 引擎自身 `fallback_data_dir`
pub fn resolve_user_data_dir(fallback_data_dir: &Path) -> String {
    let env_val = std::env::var("FIREFLY_USER_DATA_DIR").ok();
    let args: Vec<String> = std::env::args().collect();
    resolve_user_data_dir_with(env_val, &args, fallback_data_dir)
}

/// 可单测纯函数版 `user_data_dir` 解析逻辑（避免测试污染进程环境变量）
pub(crate) fn resolve_user_data_dir_with(
    env_val: Option<String>,
    args: &[String],
    fallback_data_dir: &Path,
) -> String {
    if let Some(val) = env_val {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--discovery-dir" {
            if let Some(next_val) = iter.next() {
                let trimmed = next_val.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        } else if let Some(rest) = arg.strip_prefix("--discovery-dir=") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    fallback_data_dir.to_string_lossy().to_string()
}

/// 解析启动时宿主透传的语言参数：
/// 优先级：CLI `--lang <locale>` / `--lang=<locale>` > 环境变量 `$FIREFLY_LANGUAGE`
/// 仅接受白名单 10 语种（经 `normalize_locale` 校验），非法或未传时返回 `None`
pub fn resolve_startup_language() -> Option<Locale> {
    let env_val = std::env::var("FIREFLY_LANGUAGE").ok();
    let args: Vec<String> = std::env::args().collect();
    resolve_startup_language_with(env_val, &args)
}

/// 可单测纯函数版启动语言解析逻辑（避免测试污染进程环境变量）
/// 跳过 `args[0]` 可执行文件名，采用 CLI 标准 last-wins 语义，避免畸形 `--lang --lang=en-US` 吞掉后续参数
pub(crate) fn resolve_startup_language_with(
    env_val: Option<String>,
    args: &[String],
) -> Option<Locale> {
    let mut resolved: Option<Locale> = None;
    let mut idx = 1; // 跳过 argv[0]
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--lang" {
            if let Some(next_val) = args.get(idx + 1) {
                if !next_val.starts_with("--") {
                    if let Some(locale) = normalize_locale(next_val) {
                        resolved = Some(locale);
                    }
                    idx += 2;
                    continue;
                }
            }
            idx += 1;
            continue;
        } else if let Some(rest) = arg.strip_prefix("--lang=") {
            if let Some(locale) = normalize_locale(rest) {
                resolved = Some(locale);
            }
        }
        idx += 1;
    }

    resolved.or_else(|| env_val.as_deref().and_then(normalize_locale))
}

/// `EngineStatus.last_stderr_tail` 默认字符上限（按 Unicode 标量值截断）
const ENGINE_STATUS_STDERR_TAIL_MAX_CHARS: usize = 300;

/// 引擎服务状态（对外暴露）
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineStatus {
    pub status: String,         // "starting" | "ready" | "processing" | "error" | "stopped" | "stopping"
    pub pid: u32,               // std::process::id()
    pub instance_id: String,    // 进程启动期生成的 UUID v4
    pub revision: u64,          // 每次状态变更单调递增 (AtomicU64)
    pub user_data_dir: String,  // 所属 Desktop userData 目录（供 isPathEqual 同源校验）
    pub language: Option<String>, // 当前权威语言代码（由启动参数或 POST /api/engine/language 写入）
    pub active_backend: String, // "cuda" | "vulkan" | "cpu" | ...
    pub current_model: Option<String>,
    pub current_model_name: Option<String>,
    pub active_language_model: Option<String>,
    pub active_embedding_model: Option<String>,
    pub models_dir: String,
    pub port: u16,
    pub vram_usage_mb: Option<u64>,
    pub hardware: HardwareSummary,
    pub downgrade_info: Option<crate::hardware::DowngradeInfo>,
    pub runtime_params: Option<serde_json::Value>,
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_stderr_tail: Option<String>,
    pub arbiter: Option<crate::hardware::ArbiterStatusSnapshot>,
    pub wemm: wemm_runner::EngineSseWeMMSummary,
}

/// 仅在异常/失败态（`status == "error"`）从 `ProcessGuard` 映射填充结构化错误码与 stderr 尾日志；
/// 正常态（`starting`/`ready`/`processing`/`stopped`/`stopping`）统一返回 `(None, None)` 以跳过 JSON 序列化。
async fn collect_status_fault_fields(
    guard: &ProcessGuard,
    status_str: &str,
) -> (Option<String>, Option<String>) {
    if status_str == "error" {
        (
            guard.last_error_code().await,
            guard
                .last_stderr_tail(ENGINE_STATUS_STDERR_TAIL_MAX_CHARS)
                .await,
        )
    } else {
        (None, None)
    }
}

/// 将 `WeMMRunner` 内部状态变更桥接到 `EngineCoordinator::notify_status_changed`，
/// 确保任意 `wemm` 槽位/错误/换出态变更均递增顶层 `EngineStatus.revision` 并触发 SSE 推送。
struct CoordinatorStatusNotifier(std::sync::Weak<EngineCoordinator>);

impl wemm_runner::StatusChangeNotifier for CoordinatorStatusNotifier {
    fn notify_status_changed(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let weak = self.0.clone();
        Box::pin(async move {
            if let Some(coord) = weak.upgrade() {
                coord.notify_status_changed().await;
            }
        })
    }
}

/// 硬件摘要（status 端点返回）
#[derive(Debug, Clone, serde::Serialize)]
pub struct HardwareSummary {
    pub gpu_name: String,
    pub total_vram_gb: f64,
    pub used_vram_gb: Option<f64>,
    pub best_tier: String,
    pub current_tier: String,
    pub is_integrated: bool,
    pub cpu_cores: Option<usize>,
    pub cpu_threads: Option<usize>,
    pub os_platform: Option<String>,
    pub total_ram_gb: Option<f64>,
    pub used_ram_gb: Option<f64>,
    pub has_avx2: Option<bool>,
    pub has_avx: Option<bool>,
}

impl HardwareSummary {
    /// 将 best_tier 字符串解析为层级枚举（无法识别时按 CPU 处理）
    pub fn best_tier_parsed(&self) -> crate::hardware::gpu_info::AccelerationTier {
        crate::hardware::gpu_info::AccelerationTier::from_str(&self.best_tier)
    }
}

/// 核心引擎协调器（单例）
pub struct EngineCoordinator {
    pub hardware: Arc<HardwareDetector>,
    pub scheduler: Arc<EngineScheduler>,
    pub compliance: Arc<DriverComplianceService>,
    pub guard: Arc<ProcessGuard>,
    pub config: Arc<Mutex<EngineConfig>>,
    /// 当前 Axum 网关正在使用的对外公开端口
    pub active_port: Arc<Mutex<Option<u16>>>,
    /// 反向代理状态管理
    pub proxy_state: ProxyState,
    /// 当前活跃引擎
    pub active_engine: Arc<Mutex<Option<InstalledEngine>>>,
    /// 当前预选或激活的模型路径/ID
    pub active_model: Arc<Mutex<Option<String>>>,
    /// 当前实际在子进程中运行的模型绝对路径
    pub running_model: Arc<Mutex<Option<String>>>,
    /// 当前加载的模型配置名（用于 --alias 与 api.rs:4439 精确匹配，严禁被多语言展示名覆盖破坏）
    pub active_model_name: Arc<Mutex<Option<String>>>,
    /// 当前运行模型的 10 语种不可变展示名快照（切换/加载时锁外预计算，热路径 O(1) 零磁盘 I/O 查表）
    pub active_model_names: Arc<Mutex<Option<Arc<ModelNamesSnapshot>>>>,
    /// 安装目录下的 bin 搜索目录（资源查找白名单）
    pub install_bin_dirs: Vec<PathBuf>,
    /// 操作互斥锁（防止并发启动、停止或模型热切换导致多进程竞态）
    pub operation_lock: Arc<Mutex<()>>,
    /// 活跃中的 API 推理/工作请求计数
    pub active_requests: Arc<AtomicUsize>,
    /// 状态快照变更广播频道（供 SSE 推送与订阅监听）
    pub status_broadcast: tokio::sync::broadcast::Sender<EngineStatus>,
    /// Tauri AppHandle 用于向引擎前端 WebView 广播状态事件
    pub app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
    /// 最新一次成功启动运行的真实自适应参数快照
    pub last_runtime_params: Arc<Mutex<Option<EngineParams>>>,
    /// 硬件摘要缓存 `(采集时刻, 摘要)`。
    ///
    /// `/api/engine/status` 是高频轮询接口（desktop 每 2~3s 一次），而真实探测要
    /// 拉起 fastfetch 子进程（数百 ms ~ 1s）。一旦探测耗时接近轮询周期，上层探活就会
    /// 超时并误判「引擎离线」，进而重复拉起新实例、顺手清掉正在服务的 llama-server——
    /// 这正是「一次 API 调用失败就导致引擎异常退出」的放大链条。
    /// 硬件信息本身变化极慢，缓存 15s 既保证首屏准确，也让 status 稳定在毫秒级。
    pub hardware_cache: Arc<Mutex<Option<(Instant, HardwareSummary)>>>,
    /// 崩溃自愈守护是否已启动（惰性启动，保证只在 Tokio 上下文里 spawn）
    watchdog_started: Arc<std::sync::atomic::AtomicBool>,
    /// 独立向量嵌入 Worker 子进程守护器（常驻 CPU，零抢占 GPU 显存）
    pub embedding_guard: Arc<ProcessGuard>,
    /// 当前在 Embedding Worker 子进程中运行的物理模型绝对路径
    pub running_embedding_model: Arc<Mutex<Option<String>>>,
    /// 嵌入 Worker 崩溃自愈看门狗启动状态
    embedding_watchdog_started: Arc<std::sync::atomic::AtomicBool>,
    /// 独立翻译侧车 Worker 子进程守护器（显存余量 >= 3GB 时与通用语言模型常驻共存）
    pub translation_guard: Arc<ProcessGuard>,
    /// 当前在 Translation 侧车中运行的物理模型绝对路径
    pub running_translation_model: Arc<Mutex<Option<String>>>,
    /// 翻译侧车生命周期状态机（含 `Stopping` 排他态与 `DegradedReclaimPending` 降级待回收态）
    pub translation_lifecycle: Arc<Mutex<TranslationSidecarState>>,
    /// 待回收证实的翻译侧车 PID（防止 `DegradedReclaimPending` 下重试误命空闲快速路径）
    pending_reclaim_translation_pid: Arc<Mutex<Option<u32>>>,
    /// 翻译侧车状态变更通知器（供新进 `P0` `admit` 串行短队列等待 `Stopping` 结束）
    translation_state_notify: Arc<tokio::sync::Notify>,
    /// 翻译侧车停机串行互斥锁（防并发 `stop-translation` 竞态）
    translation_stop_lock: Arc<Mutex<()>>,
    /// 引擎切换串行互斥锁（防并发 `POST /api/engine/switch` 交错写盘与启停竞态）
    pub engine_switch_lock: Arc<Mutex<()>>,
    pub arbiter: Arc<crate::hardware::VramArbiter>,
    /// WeMM 影音深度增强常驻服务与 FocusJob 运行时管理器
    pub wemm_runner: Arc<wemm_runner::WeMMRunner>,
    /// Diffusion 生图 Worker 子进程守护器
    pub diffusion_guard: Arc<ProcessGuard>,
    /// Audio 语音 Worker 子进程守护器
    pub audio_guard: Arc<ProcessGuard>,
    /// 进程启动期生成的唯一实例 ID（UUID v4，防 PID 复用与同端口快速重启串连）
    pub instance_id: String,
    /// 状态单调递增版本号（每次 `notify_status_changed` 或停机广播前原子递增）
    pub revision: Arc<AtomicU64>,
    /// 所属 Desktop `userData` 目录（用于服务发现文件落盘及同源身份核验）
    pub user_data_dir: String,
    /// 优雅停机广播信号（`false` -> `true` 时通知 SSE 端点立即下发 stopping 终帧并断流，释放 axum::serve）
    pub shutdown_tx: tokio::sync::watch::Sender<bool>,
    /// 在途 `/v1/*` 推理请求归零通知器（供 Named Model Broker 事务排空等待）
    pub in_flight_notify: Arc<tokio::sync::Notify>,
    /// 当前语言 Worker 反代请求的取消令牌（模型事务切换时立即触发中止旧 Worker 在途请求）
    language_cancel_token: Arc<tokio::sync::RwLock<tokio_util::sync::CancellationToken>>,
    /// 当前语言 Worker 实际生效的 LaunchProfile 快照（供 `restore_baseline` 成对捕获）
    pub active_launch_profile: Arc<Mutex<LaunchProfile>>,
    /// 统一子进程自注册表（所有 ProcessGuard 构造期自动入册，停机/强杀与日志刷盘唯一真源）
    pub process_registry: Arc<ProcessRegistry>,
    /// Named Model Broker 过期租约后台回收守护是否已启动（惰性单次启动）
    broker_reaper_started: Arc<AtomicBool>,
}

impl EngineCoordinator {
    pub fn new(
        hardware: Arc<HardwareDetector>,
        compliance: Arc<DriverComplianceService>,
        bin_dirs: Vec<PathBuf>,
        config: Arc<Mutex<EngineConfig>>,
        proxy_state: ProxyState,
    ) -> Arc<Self> {
        Self::new_with_log_dir(hardware, compliance, bin_dirs, config, proxy_state, None)
    }

    /// 带运行时日志目录的构造：`log_dir` 下的 `runtime.log` 会持久化 llama-server
    /// 的 stdout/stderr，崩溃 / 重启后仍可回看（见 [`RuntimeLogStore`]）。
    pub fn new_with_log_dir(
        hardware: Arc<HardwareDetector>,
        compliance: Arc<DriverComplianceService>,
        bin_dirs: Vec<PathBuf>,
        config: Arc<Mutex<EngineConfig>>,
        proxy_state: ProxyState,
        log_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let scheduler = Arc::new(EngineScheduler::new(bin_dirs.clone(), compliance.clone()));
        let process_registry = ProcessRegistry::new();
        let guard = ProcessGuard::new_registered(
            "language",
            process_registry.clone(),
            compliance.clone(),
            log_dir.clone(),
        );
        let embedding_log_dir = log_dir.as_ref().map(|d| d.join("embedding"));
        let embedding_guard = ProcessGuard::new_registered(
            "embedding",
            process_registry.clone(),
            compliance.clone(),
            embedding_log_dir,
        );
        let translation_log_dir = log_dir.as_ref().map(|d| d.join("translation"));
        let translation_guard = ProcessGuard::new_registered(
            "translation",
            process_registry.clone(),
            compliance.clone(),
            translation_log_dir,
        );
        let arbiter = crate::hardware::VramArbiter::new();
        let wemm_runner = wemm_runner::WeMMRunner::new(arbiter.clone());
        let diff_log_dir = log_dir.as_ref().map(|d| d.join("diffusion"));
        let diffusion_guard = ProcessGuard::new_registered(
            "diffusion",
            process_registry.clone(),
            compliance.clone(),
            diff_log_dir,
        );
        let aud_log_dir = log_dir.as_ref().map(|d| d.join("audio"));
        let audio_guard = ProcessGuard::new_registered(
            "audio",
            process_registry.clone(),
            compliance.clone(),
            aud_log_dir,
        );
        let (status_broadcast, _) = tokio::sync::broadcast::channel(32);
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        let instance_id = uuid::Uuid::new_v4().to_string();
        let fallback_data_dir = config
            .try_lock()
            .map(|c| c.data_dir.clone())
            .unwrap_or_default();
        let user_data_dir = resolve_user_data_dir(&fallback_data_dir);

        let coordinator = Arc::new(EngineCoordinator {
            hardware,
            scheduler,
            compliance,
            guard,
            config,
            active_port: Arc::new(Mutex::new(None)),
            proxy_state,
            active_engine: Arc::new(Mutex::new(None)),
            active_model: Arc::new(Mutex::new(None)),
            running_model: Arc::new(Mutex::new(None)),
            active_model_name: Arc::new(Mutex::new(None)),
            active_model_names: Arc::new(Mutex::new(None)),
            install_bin_dirs: bin_dirs,
            operation_lock: Arc::new(Mutex::new(())),
            active_requests: Arc::new(AtomicUsize::new(0)),
            status_broadcast,
            app_handle: Arc::new(Mutex::new(None)),
            last_runtime_params: Arc::new(Mutex::new(None)),
            hardware_cache: Arc::new(Mutex::new(None)),
            watchdog_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            embedding_guard,
            running_embedding_model: Arc::new(Mutex::new(None)),
            embedding_watchdog_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            translation_guard,
            running_translation_model: Arc::new(Mutex::new(None)),
            translation_lifecycle: Arc::new(Mutex::new(TranslationSidecarState::Idle)),
            pending_reclaim_translation_pid: Arc::new(Mutex::new(None)),
            translation_state_notify: Arc::new(tokio::sync::Notify::new()),
            translation_stop_lock: Arc::new(Mutex::new(())),
            engine_switch_lock: Arc::new(Mutex::new(())),
            arbiter,
            wemm_runner,
            diffusion_guard,
            audio_guard,
            instance_id,
            revision: Arc::new(AtomicU64::new(1)),
            user_data_dir,
            shutdown_tx,
            in_flight_notify: Arc::new(tokio::sync::Notify::new()),
            language_cancel_token: Arc::new(tokio::sync::RwLock::new(
                tokio_util::sync::CancellationToken::new(),
            )),
            active_launch_profile: Arc::new(Mutex::new(LaunchProfile::default())),
            process_registry,
            broker_reaper_started: Arc::new(AtomicBool::new(false)),
        });

        coordinator
            .wemm_runner
            .set_user_data_dir(PathBuf::from(&coordinator.user_data_dir));
        coordinator
            .wemm_runner
            .set_status_notifier(Arc::new(CoordinatorStatusNotifier(Arc::downgrade(
                &coordinator,
            ))));

        coordinator
    }

    /// 订阅优雅停机信号（供 SSE 流与 `axum::serve(...).with_graceful_shutdown(...)` 监听）
    pub fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// 当前是否已进入优雅停机流程
    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// 获取当前最新状态版本号
    pub fn current_revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// 触发优雅停机：递增状态版本号并广播停机信号，令所有 SSE 流下发 `stopping` 终帧并立即断开
    pub fn trigger_shutdown(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
        if let Ok(token) = self.language_cancel_token.try_read() {
            token.cancel();
        }
    }

    /// 惰性启动 Named Model Broker 过期租约后台回收守护（仅在 async 上下文启动一次，随 `shutdown_tx` 优雅退出）
    fn ensure_broker_lease_reaper(self: &Arc<Self>) {
        if self.broker_reaper_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak_coord = Arc::downgrade(self);
        let mut shutdown_rx = self.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let Some(coord) = weak_coord.upgrade() else {
                            break;
                        };
                        let backend = CoordinatorBrokerBackend(coord.clone());
                        if let Err(err) = coord
                            .arbiter
                            .model_broker()
                            .reap_expired_lease_if_idle(&backend)
                            .await
                        {
                            tracing::warn!(error = %err, "[ModelBroker] 后台回收过期租约并恢复基线失败");
                        }
                    }
                }
            }
        });
    }

    /// 惰性启动崩溃自愈守护。
    ///
    /// 不能在构造函数里直接 `tokio::spawn`：Tauri 的 setup 回调是同步上下文，
    /// 此时没有 Tokio reactor，`spawn` 会 panic「there is no reactor running」。
    /// 首次 `start_service()`（必然在 async handler 内）时启动即可——
    /// 没有子进程时本来也无需自愈。
    fn ensure_crash_watchdog(self: &Arc<Self>) {
        if self
            .watchdog_started
            .swap(true, Ordering::SeqCst)
        {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            // 极端情况：仍不在运行时内，回滚标记等待下次
            self.watchdog_started.store(false, Ordering::SeqCst);
            return;
        }
        Self::spawn_crash_watchdog(self);
    }

    /// 崩溃自愈守护任务
    /// 同步强杀全部托管子进程（统一委派给 `ProcessRegistry` 自注册表遍历，
    /// 供 S5 5 秒硬看门狗、runtime 关闭回退及退出兜底调用，严禁手写枚举或无差别 `kill_stale_llama_servers(None)`）
    // @pitfall: 新增任何 ProcessGuard 必须经由 ProcessGuard::new_registered(..., process_registry, ...) 构造，
    // 禁止在此处重新手写枚举，避免再次漏杀 translation_guard 或新增侧车子进程。
    pub fn force_kill_all_sync(&self) {
        self.process_registry.force_kill_all_sync();
    }

    /// 同步有界刷盘全部运行时日志存储（统一委派给 `ProcessRegistry` 遍历，供 S5 优雅停机编排器调用）
    pub fn flush_all_logs_sync(&self, timeout: Duration) -> bool {
        self.process_registry.flush_all_logs_sync(timeout)
    }

    /// 后台崩溃自愈守护任务（事件驱动：先 `subscribe()` 再查状态，彻底移除 2s 轮询）。
    ///
    /// 目标：**任何一次请求失败或 llama-server 崩溃，都不应升级为「整个引擎不可用」**。
    /// 宿主进程保持存活，只重建失败的子进程；连续崩溃到上限才停在 Failed，
    /// 并把原因写进 `last_error` 交给 UI 呈现，避免无限重启刷屏。
    ///
    /// 与手动停止的边界：只有 `status == Failed`（崩溃后落库的失败态）才自愈；
    /// 用户主动停止后状态是 `Stopped`，绝不擅自拉起。
    fn spawn_crash_watchdog(this: &Arc<Self>) {
        /// 连续自动重启上限
        const MAX_AUTO_RESTARTS: u32 = 3;
        /// 稳定运行多久后把重试计数清零
        const STABLE_RUN: Duration = Duration::from_secs(60);

        let weak = Arc::downgrade(this);
        // 铁律：先 subscribe() 再查初始状态，避免间隙漏事件
        let mut rx = this.guard.subscribe();

        tokio::spawn(async move {
            let mut attempts: u32 = 0;
            let mut last_attempt: Option<Instant> = None;
            let mut stable_since: Option<Instant> = None;

            loop {
                let Some(coord) = weak.upgrade() else { break };
                let status = coord.guard.status().await;

                if status == ProcessStatus::Running {
                    match stable_since {
                        None => stable_since = Some(Instant::now()),
                        Some(since) if attempts > 0 && since.elapsed() >= STABLE_RUN => {
                            tracing::debug!(
                                "llama-server 已稳定运行 {}s，重置崩溃自愈计数",
                                STABLE_RUN.as_secs()
                            );
                            attempts = 0;
                            stable_since = Some(Instant::now());
                        }
                        _ => {}
                    }
                } else {
                    stable_since = None;

                    if coord.guard.is_crashed() {
                        if status != ProcessStatus::Failed {
                            coord.guard.clear_crash_flag();
                        } else if attempts >= MAX_AUTO_RESTARTS {
                            tracing::warn!(
                                "llama-server 连续异常退出 {} 次，已停止自动重启（请查看运行日志定位原因）",
                                attempts
                            );
                            coord.guard.clear_crash_flag();
                        } else {
                            let backoff = Duration::from_secs(match attempts {
                                0 => 3,
                                1 => 8,
                                _ => 20,
                            });
                            let need_wait = last_attempt
                                .map(|t| backoff.saturating_sub(t.elapsed()))
                                .unwrap_or(Duration::ZERO);
                            if !need_wait.is_zero() {
                                tokio::time::sleep(need_wait).await;
                            }

                            coord.guard.clear_crash_flag();
                            attempts += 1;
                            last_attempt = Some(Instant::now());
                            tracing::warn!(
                                "检测到 llama-server 意外退出，{}s 后自动重启（第 {}/{} 次）",
                                backoff.as_secs(),
                                attempts,
                                MAX_AUTO_RESTARTS
                            );
                            coord
                                .guard
                                .append_log(format!(
                                    "[guard] 检测到推理进程意外退出，{}s 后自动重启（第 {}/{} 次）",
                                    backoff.as_secs(),
                                    attempts,
                                    MAX_AUTO_RESTARTS
                                ))
                                .await;

                            tokio::time::sleep(backoff).await;

                            if coord.guard.status().await == ProcessStatus::Failed {
                                match coord.start_service().await {
                                    Ok(()) => {
                                        tracing::info!("崩溃自愈成功：llama-server 已重新拉起");
                                        stable_since = None;
                                    }
                                    Err(e) => {
                                        tracing::warn!("崩溃自愈失败（第 {} 次）: {}", attempts, e);
                                    }
                                }
                            }
                            continue;
                        }
                    }
                }

                // 释放强引用再进入事件等待，避免阻塞 EngineCoordinator 析构；
                // 使用固定 sleep Future 在内层循环过滤高频 ProcessEvent::Log(_)，避免日志刷屏时反复重查状态或抖动定时器
                let stable_reset_wait = if status == ProcessStatus::Running && attempts > 0 {
                    stable_since.map(|since| STABLE_RUN.saturating_sub(since.elapsed()))
                } else {
                    None
                };
                drop(coord);

                let channel_closed = if let Some(wait_dur) = stable_reset_wait {
                    let sleep = tokio::time::sleep(wait_dur);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            r = rx.recv() => {
                                match r {
                                    Ok(ProcessEvent::Log(_)) => continue,
                                    Ok(ProcessEvent::Ready | ProcessEvent::Exited | ProcessEvent::FatalError(_)) => break false,
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                        tracing::debug!(
                                            "llama-server 崩溃看门狗广播滞后 {} 条，主动回查状态兜底",
                                            skipped
                                        );
                                        break false;
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break true,
                                }
                            }
                            _ = &mut sleep => {
                                // 稳定运行重置窗口到期，下一轮循环清零 attempts
                                break false;
                            }
                        }
                    }
                } else {
                    loop {
                        match rx.recv().await {
                            Ok(ProcessEvent::Log(_)) => continue,
                            Ok(ProcessEvent::Ready | ProcessEvent::Exited | ProcessEvent::FatalError(_)) => break false,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::debug!(
                                    "llama-server 崩溃看门狗广播滞后 {} 条，主动回查状态兜底",
                                    skipped
                                );
                                break false;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break true,
                        }
                    }
                };
                if channel_closed {
                    break;
                }
            }
        });
    }

    /// 进入 API 工作态并返回生命周期 Guard（计数+1，并在由 0 变 1 时主动广播变更）
    pub fn begin_request(self: &Arc<Self>) -> RequestGuard {
        let prev = self.active_requests.fetch_add(1, Ordering::SeqCst);
        if prev == 0 {
            let coord = self.clone();
            tokio::spawn(async move {
                coord.notify_status_changed().await;
            });
        }
        RequestGuard {
            active_requests: self.active_requests.clone(),
            coordinator: Arc::downgrade(self),
        }
    }

    /// 向所有订阅方（SSE 连接、前端 WebView）实时广播最新状态快照
    pub async fn notify_status_changed(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        let status = self.get_status().await;
        let _ = self.status_broadcast.send(status.clone());
        if let Some(ref handle) = *self.app_handle.lock().await {
            use tauri::Emitter;
            let _ = handle.emit("engine:status-changed", &status);
        }
    }

    /// 纯内存 O(1) 解析当前运行模型的本地化展示名（零磁盘 I/O）
    /// 优先级：`query_lang`（合法时）> `config.language`（合法时）> `zh-CN` 默认回退链
    pub async fn resolve_current_model_name_in_memory(&self, query_lang: Option<&str>) -> Option<String> {
        let config_lang = self.config.lock().await.language.clone();
        let effective_locale = query_lang
            .and_then(normalize_locale)
            .or_else(|| config_lang.as_deref().and_then(normalize_locale));
        let snapshot_opt = self.active_model_names.lock().await.clone();
        if let Some(snapshot) = snapshot_opt {
            if let Some(name) = snapshot.resolve(effective_locale) {
                return Some(name);
            }
        }
        self.active_model_name.lock().await.clone()
    }

    /// 获取当前引擎状态（用于 /api/engine/status 默认端点与 SSE 广播）
    pub async fn get_status(&self) -> EngineStatus {
        self.get_status_for_lang(None).await
    }

    /// 获取指定语言的当前引擎状态（用于 GET /api/engine/status?lang=<locale>；非法或未支持 lang 软回退，100% 零磁盘 I/O）
    pub async fn get_status_for_lang(&self, query_lang: Option<&str>) -> EngineStatus {
        let proc_status = self.guard.status().await;
        let status_str = if self.is_shutting_down() {
            "stopping"
        } else if self.arbiter.model_broker().is_reloading() {
            // AC-3: 模型重载事务窗口内对外状态强制呈现 "starting"，屏蔽中间瞬态
            "starting"
        } else {
            match proc_status {
                ProcessStatus::Starting => "starting",
                ProcessStatus::Running => {
                    if self.active_requests.load(Ordering::Relaxed) > 0 {
                        "processing"
                    } else {
                        "ready"
                    }
                }
                ProcessStatus::Failed => "error",
                ProcessStatus::Stopped => "stopped",
            }
        };

        let config = self.config.lock().await;
        let models_dir = config.models_dir.to_string_lossy().to_string();
        let preferred_backend = config.preferred_backend.clone();
        let active_language_model = config.active_language_model.clone();
        let active_embedding_model = config.active_embedding_model.clone();
        let config_language = config.language.clone();
        drop(config);

        // 获取硬件信息（best_tier 仅供前端展示"最佳适配"，不参与当前引擎判定）
        // 走 15s 缓存：status 被高频轮询，真实探测要拉起 fastfetch，慢到会让上层误判离线
        const HW_CACHE_TTL: Duration = Duration::from_secs(15);
        let cached_hw = {
            let cache = self.hardware_cache.lock().await;
            cache
                .as_ref()
                .filter(|(at, _)| at.elapsed() < HW_CACHE_TTL)
                .map(|(_, summary)| summary.clone())
        };
        let hardware = match cached_hw {
            Some(summary) => summary,
            None => {
                let fresh = match self.hardware.detect(false).await {
                    Ok(resources) => {
                        let gpu = resources.primary_gpu();
                        let best = resources.best_acceleration_tier.as_str().to_string();
                        HardwareSummary {
                            gpu_name: gpu.map(|g| g.name.clone()).unwrap_or_default(),
                            total_vram_gb: gpu.map(|g| g.memory_gb()).unwrap_or(0.0),
                            used_vram_gb: None,
                            best_tier: best,
                            current_tier: String::new(), // 下方统一填入
                            is_integrated: gpu.map(|g| g.is_integrated).unwrap_or(false),
                            cpu_cores: Some(resources.cpu.cores as usize),
                            cpu_threads: Some(resources.cpu.threads as usize),
                            os_platform: Some(std::env::consts::OS.to_string()),
                            total_ram_gb: Some(resources.memory.total_gb()),
                            used_ram_gb: Some(((resources.memory.total_mb.saturating_sub(resources.memory.available_mb)) as f64) / 1024.0),
                            has_avx2: Some(resources.cpu.has_avx2),
                            has_avx: Some(resources.cpu.has_avx),
                        }
                    }
                    Err(_) => HardwareSummary {
                        gpu_name: String::new(),
                        total_vram_gb: 0.0,
                        used_vram_gb: None,
                        best_tier: "cpu".to_string(),
                        current_tier: String::new(),
                        is_integrated: false,
                        cpu_cores: None,
                        cpu_threads: None,
                        os_platform: Some(std::env::consts::OS.to_string()),
                        total_ram_gb: None,
                        used_ram_gb: None,
                        has_avx2: None,
                        has_avx: None,
                    },
                };
                // 只缓存成功探测的结果：失败态（如 fastfetch 暂不可用）下一轮立刻重试
                if fresh.total_ram_gb.is_some() || !fresh.gpu_name.is_empty() {
                    *self.hardware_cache.lock().await = Some((Instant::now(), fresh.clone()));
                }
                fresh
            }
        };

        // 当前引擎只反映真实状态：
        // 1. 引擎实际运行中 → 运行引擎的层级；
        // 2. 引擎未运行但用户显式选择过 → 仅当该引擎确实已安装时才上报（否则视为未选定）；
        // 3. 其余情况（如首次使用、无用户偏好）→ 默认选中「已下载引擎中的最佳引擎」：
        //    从硬件最佳层级沿降级链（CUDA→Vulkan→CPU）找到第一个已安装的层级，
        //    与调度器 select_engine 无偏好时的实际选择一致，UI 即可预标记即将生效的引擎。
        // 4. 一个引擎都未下载 → 空串，UI 不得标记任何"当前引擎"。
        let active_engine = self.active_engine.lock().await.clone();
        let active_backend = if proc_status == ProcessStatus::Running || proc_status == ProcessStatus::Starting {
            active_engine
                .as_ref()
                .map(|e| e.backend_id())
                .unwrap_or_default()
        } else {
            let installed = self.scheduler.scan_installed_engines().await;

            // 仅当用户首选后端在磁盘上「精确已安装」（严格区分 cuda134 与 cuda 12.4）时才采纳；
            // 否则自动回落到已下载引擎中的最佳引擎，杜绝把未安装的引擎标为「当前引擎」。
            let resolved_preferred = preferred_backend.as_deref().and_then(|pref| {
                if crate::engine::scheduler::is_exact_backend_installed(&installed, pref) {
                    Some(match pref.to_lowercase().as_str() {
                        "cuda13" | "cuda134" => "cuda134".to_string(),
                        "cuda" | "cuda12" => "cuda".to_string(),
                        "rocm" | "hip" => "hip".to_string(),
                        _ => pref.to_string(),
                    })
                } else {
                    None
                }
            });

            if let Some(pref_id) = resolved_preferred {
                pref_id
            } else {
                crate::engine::scheduler::resolve_best_installed_backend_id(
                    &installed,
                    &hardware.best_tier_parsed(),
                )
            }
        };

        let active_port = self.active_port.lock().await.unwrap_or(38400);
        // 运行态与「启动中」都要上报模型：
        // `active_model` 在 start_service_inner 里于拉起子进程之前就已解析落库，
        // 是「正在加载的模型」的唯一真相。若 Starting 期间不报，前端无从判断该给哪一行
        // 打「启动中」徽标，只能退化用槽位激活态 / 列表首项瞎猜（曾把列表第一行误标为启动中）。
        // 停止态（Stopped / Failed）仍然严格置空，避免用残留值假装有模型在跑。
        let is_model_lifecycle = proc_status == ProcessStatus::Running || proc_status == ProcessStatus::Starting;

        let current_model = if is_model_lifecycle {
            let rm = self.running_model.lock().await.clone();
            if rm.is_some() {
                rm
            } else {
                self.active_model.lock().await.clone()
            }
        } else {
            None
        };

        let current_model_name = if is_model_lifecycle {
            let effective_locale = query_lang
                .and_then(normalize_locale)
                .or_else(|| config_language.as_deref().and_then(normalize_locale));
            let snapshot_opt = self.active_model_names.lock().await.clone();
            if let Some(snapshot) = snapshot_opt {
                snapshot
                    .resolve(effective_locale)
                    .or_else(|| None)
            } else {
                self.active_model_name.lock().await.clone()
            }
        } else {
            None
        };

        let (arbiter_snapshot, real_vram_used_mb) =
            self.arbiter.get_status_snapshot_with_real_usage().await;

        let mut hardware = hardware;
        hardware.current_tier = active_backend.clone();
        // 实时覆写已用显存（不污染 15s hardware_cache），无真实探针时保持 None
        hardware.used_vram_gb = real_vram_used_mb.map(|mb| (mb as f64) / 1024.0);

        let downgrade_info = self.compliance.get_downgrade_info().await;

        let runtime_params = if let Some(ref p) = *self.last_runtime_params.lock().await {
            let effective_parallel = p.effective_parallel(1);
            Some(serde_json::json!({
                "n_gpu_layers": p.gpu_layers,
                "threads": p.threads,
                "ctx_size": p.ctx_size,
                "parallel": effective_parallel,
                "per_slot_ctx_size": p.ctx_size / effective_parallel.max(1),
                "batch_size": p.batch_size,
                "ubatch_size": p.ubatch_size,
            }))
        } else {
            None
        };

        let last_error = self.guard.last_error().await;
        let (last_error_code, last_stderr_tail) =
            collect_status_fault_fields(&self.guard, status_str).await;

        EngineStatus {
            status: status_str.to_string(),
            pid: std::process::id(),
            instance_id: self.instance_id.clone(),
            revision: self.revision.load(Ordering::SeqCst),
            user_data_dir: self.user_data_dir.clone(),
            language: config_language
                .as_deref()
                .and_then(normalize_locale)
                .map(|l| l.as_str().to_string()),
            active_backend,
            current_model,
            current_model_name,
            active_language_model,
            active_embedding_model,
            models_dir,
            port: active_port,
            vram_usage_mb: real_vram_used_mb,
            hardware,
            downgrade_info,
            runtime_params,
            last_error,
            last_error_code,
            last_stderr_tail,
            arbiter: Some(arbiter_snapshot),
            wemm: self.wemm_runner.get_sse_summary().await,
        }
    }

    /// 启动引擎子进程服务
    ///
    /// 失败时把原因写入 `guard.last_error`，使 `/api/engine/status` 能把它带给引擎前端
    /// （Footer 错误行 / 错误分析侧边栏）。**校验类失败**（未检测到 GGUF 模型、
    /// 引擎二进制缺失、模型文件不存在等）在拉起子进程之前就已返回，不会进入
    /// 子进程监控循环，若不显式落库，前端将完全看不到失败原因。
    ///
    /// # 取消安全（Cancellation Safety）
    ///
    /// 启动过程**必须脱离调用方 Future 的生命周期**。`/api/engine/start` 是 axum handler，
    /// 当 HTTP 客户端（Desktop EngineBridge 的 `AbortSignal.timeout`、浏览器刷新、
    /// `curl -m` 等）超时或断开连接时，hyper 会 drop 掉该 handler 的 Future。
    /// 若启动逻辑直接跑在这个 Future 上，就会出现「`guard.start()` 已把状态置为
    /// `Starting`、llama-server 已被拉起」之后被中途丢弃的窗口，后果是：
    /// 状态永久卡在 `starting`（引擎 Footer 恒显「启动中...」）、llama-server 沦为
    /// 无人认领的孤儿进程、且后续 `/api/engine/start` 会因 `Starting` 早返回而**再也无法自愈**。
    ///
    /// 因此这里把实际启动派发到独立 task，调用方只 `await` 其 `JoinHandle`：
    /// drop `JoinHandle` 只会 **detach** 任务而不会取消它，启动必定走完并落到
    /// `Running` / `Failed`，状态机不会残留中间态。
    pub async fn start_service(self: &Arc<Self>) -> anyhow::Result<()> {
        // 首次启动服务时拉起崩溃自愈守护（此处必在 Tokio 上下文内）
        self.ensure_crash_watchdog();
        let coordinator = self.clone();
        let handle = tokio::spawn(async move {
            let _op_lock = coordinator.operation_lock.lock().await;
            match coordinator.start_service_inner().await {
                Ok(()) => Ok(()),
                Err(e) => {
                    if crate::server::api::check_no_engine(&e) {
                        tracing::info!("未安装或无兼容计算引擎，保持 Stopped 待命态: {}", e);
                    } else if crate::server::api::check_no_model(&e) {
                        tracing::warn!("未找到可用语言模型，保持 Stopped 待命态: {:#}", e);
                    } else {
                        let message = e.to_string();
                        tracing::error!("引擎服务启动失败: {}", message);
                        coordinator.guard.set_last_error(message).await;
                    }
                    Err(e)
                }
            }
        });

        match handle.await {
            Ok(result) => result,
            // JoinHandle 出错仅可能是任务 panic / 被 abort；此处显式落库，避免状态机静默悬空
            Err(join_err) => Err(anyhow::anyhow!("[I18N:ENGINE_START_TASK_ABORTED|detail={}]", join_err)),
        }
    }

    /// `start_service` 的实际实现；错误由调用方统一落库
    async fn start_service_inner(&self) -> anyhow::Result<()> {
        self.start_service_inner_with_profile(None, None, false).await
    }

    /// 带显式 `LaunchProfile` 的语言 Worker 启动实现；当 `is_temporary == true` 时绝不改写全局 `active_model` / `active_language_model`
    async fn start_service_inner_with_profile(
        &self,
        target_model_override: Option<&str>,
        launch_profile: Option<&LaunchProfile>,
        is_temporary: bool,
    ) -> anyhow::Result<()> {
        if let Some(profile) = launch_profile {
            crate::engine::param_builder::verify_launch_profile_aux_files(profile)
                .map_err(|e| anyhow::anyhow!("{}: {}", e.error_code(), e))?;
        }
        let current_status = self.guard.status().await;
        if current_status == ProcessStatus::Running || current_status == ProcessStatus::Starting {
            tracing::debug!("引擎服务已经在运行或启动中，无需重复启动");
            return Ok(());
        }

        // 清除上一次的失败错误记录
        self.guard.clear_last_error().await;

        // 1. 扫描与探测引擎
        let resources = self.hardware.detect(false).await
            .map_err(|e| anyhow::anyhow!("[I18N:HARDWARE_DETECT_FAILED|detail={}]", e))?;

        let (models_dir, preferred_backend, active_lang_pref, custom_models) = {
            let config = self.config.lock().await;
            (
                config.models_dir.clone(),
                config.preferred_backend.clone(),
                config.active_language_model.clone(),
                config.custom_models.clone(),
            )
        };

        let mut selected_engine = self
            .scheduler
            .select_engine_with_recovery(&resources, preferred_backend.as_deref())
            .await?;

        // 若未配置首选后端或首选后端已不在磁盘上，主动将实际选中的已安装引擎持久化为首选后端
        {
            let installed = self.scheduler.scan_installed_engines().await;
            let pref_valid = preferred_backend
                .as_deref()
                .map(|pref| crate::engine::scheduler::is_exact_backend_installed(&installed, pref))
                .unwrap_or(false);
            if !pref_valid {
                let resolved_id = selected_engine.backend_id();
                let mut config = self.config.lock().await;
                if config.preferred_backend.as_deref() != Some(resolved_id.as_str()) {
                    tracing::info!(
                        "首选后端 ({:?}) 未安装或未设置，自动切换并持久化为已安装引擎: {}",
                        config.preferred_backend,
                        resolved_id
                    );
                    config.preferred_backend = Some(resolved_id);
                    if let Err(e) = config.save_to_disk() {
                        tracing::warn!("自动持久化首选引擎配置失败: {}", e);
                    }
                }
            }
        }

        // 2. 确定模型文件（优先使用本次显式 target_model_override，其次内存 active_model，最后持久化主语言模型）
        let active_model_lock = target_model_override
            .map(str::to_string)
            .or_else(|| None)
            .or(self.active_model.lock().await.clone())
            .or(active_lang_pref);
        let scan_dir = models_dir.clone();
        let all_ggufs = tokio::task::spawn_blocking(move || {
            crate::server::api::collect_all_ggufs(&scan_dir)
        })
        .await
        .unwrap_or_default();

        let model_path = if let Some(ref m) = active_model_lock {
            if let Some(matched_p) = crate::server::api::find_model_file(m, &models_dir, &all_ggufs) {
                matched_p
            } else {
                return Err(anyhow::anyhow!("[I18N:MODEL_FILE_NOT_FOUND_BY_ID|model={}]", m));
            }
        } else {
            // 没有指定激活模型时，从模型目录中挑选第一个已下载就绪的非伴随模型、非 wemm 的主语言模型
            all_ggufs.iter().find(|(_, name)| {
                let nl = name.to_lowercase();
                !crate::server::api::is_companion_gguf_file(name) && !nl.contains("wemm")
            })
            .or_else(|| all_ggufs.iter().find(|(_, name)| !crate::server::api::is_companion_gguf_file(name)))
            .map(|(p, _)| p.clone())
            .ok_or_else(|| anyhow::anyhow!("[I18N:MODEL_NO_GGUF_IN_DIR]"))?
        };

        if !model_path.exists() {
            return Err(anyhow::anyhow!("[I18N:MODEL_PATH_NOT_EXISTS|path={}]", model_path.display()));
        }

        let model_str = model_path.to_string_lossy().to_string();
        if !is_temporary {
            *self.active_model.lock().await = Some(model_str.clone());
        }

        // 提取模型专属参数（若用户在前端配置并保存；临时槽位切换严禁继承基线模型名，避免 Hy-MT3 被误报为基线视觉模型）
        let active_name_lock = if is_temporary {
            None
        } else {
            self.active_model_name.lock().await.clone()
        };
        let fallback_stem = model_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("default")
            .to_string();

        let model_meta_dirs = crate::resource_scope::allowed_install_model_meta_dirs(None);
        // 锁外一次性预计算 10 语种不可变展示名快照，随后短持锁原子换指针（捍卫探活热路径零磁盘 I/O）
        let precomputed_names = Arc::new(ModelNamesSnapshot::precompute(
            &model_path,
            active_name_lock.as_deref(),
            &custom_models,
            &model_meta_dirs,
        ));
        *self.active_model_names.lock().await = Some(precomputed_names.clone());

        let resolved_model_name = precomputed_names.resolve(None);
        let model_alias = resolved_model_name
            .clone()
            .unwrap_or_else(|| active_name_lock.clone().unwrap_or_else(|| fallback_stem.clone()));

        if !is_temporary && resolved_model_name.is_some() && active_name_lock.is_none() {
            *self.active_model_name.lock().await = resolved_model_name.clone();
        }

        // 2. 实时探测 NVIDIA 可用空闲显存（毫秒级）
        let mut resources = resources;
        if let Some(primary_gpu) = resources.gpus.first_mut() {
            if primary_gpu.supports_cuda {
                if let Some(free_mb) = crate::hardware::VramFreeProbe::probe_free_mb(primary_gpu).await {
                    tracing::debug!("实时探测 NVIDIA 可用显存: {} MB", free_mb);
                    primary_gpu.memory_free_mb = Some(free_mb);
                }
            }
        }

        // 3. 后台异步非阻塞探测是否存在高显存竞争进程（>= 512MB），绝不阻塞启动链路
        let app_handle_competitor = self.app_handle.clone();
        tokio::spawn(async move {
            let competitors = crate::hardware::CompetitorDetector::scan_competitors(512, None).await;
            if !competitors.is_empty() {
                tracing::warn!("检测到系统存在显存竞态进程: {:?}", competitors);
                if let Some(ref handle) = *app_handle_competitor.lock().await {
                    use tauri::Emitter;
                    let _ = handle.emit("engine:gpu_competitor_detected", &competitors);
                }
            }
        });

        // 4. 解析基础 ModelInfo（引擎切换重试时仅刷新 server_flags / force_cpu 与运行参数）
        let base_model_info = self.resolve_model_info(&model_str).await?;

        // 如果用户配置了线程数，覆盖 ParamBuilder 计算的 threads
        let user_threads = {
            let config = self.config.lock().await;
            config.model_custom_params.get(&model_str)
                .or_else(|| active_name_lock.as_ref().and_then(|n| config.model_custom_params.get(n)))
                .or_else(|| config.model_custom_params.get(&fallback_stem))
                .and_then(|p| if p.threads > 0 { Some(p.threads) } else { None })
        };

        // 5. 启动子进程并等待就绪；若当前引擎启动/探活失败且磁盘上仍有其他兼容已安装引擎，
        //    自动标记失败引擎不合规并按降级链切换到备选引擎重试（有界重试，杜绝死循环）。
        const MAX_ENGINE_FALLBACK_ATTEMPTS: usize = 4;
        for attempt in 0..MAX_ENGINE_FALLBACK_ATTEMPTS {
            let mut model_info = base_model_info.clone();
            let server_flags = Some(crate::engine::FlagDetector::detect(&selected_engine.binary_path).await);
            model_info.server_flags = server_flags;
            model_info.force_cpu = selected_engine.tier == crate::hardware::gpu_info::AccelerationTier::Cpu;

            let backend_str = selected_engine.tier.as_str();
            let mut params = ParamBuilder::compute(&resources, &model_info, backend_str);
            if let Some(ut) = user_threads {
                params.threads = ut;
            }

            // 端口隔离：llama-server 使用独立内部端口，避免与 Axum HTTP 网关冲突
            let gateway_port = self.active_port.lock().await.unwrap_or(38400);
            let llama_internal_port = find_available_port(gateway_port + 1).await;

            let args = ParamBuilder::to_args_with_profile(
                &params,
                llama_internal_port,
                &model_str,
                &model_alias,
                Some(&model_info),
                launch_profile,
            );

            // 记录活跃引擎
            *self.active_engine.lock().await = Some(selected_engine.clone());

            // 启动子进程并等待就绪
            let start_err = match self.guard.start(&selected_engine, &args, &[]).await {
                Ok(()) => match self.guard.wait_ready(llama_internal_port, LLAMA_READY_TIMEOUT_SECS).await {
                    Ok(_) => {
                        // 成功就绪：向反向代理注册内部目标端口，并标记进程状态为 Running
                        self.proxy_state.set_target_port(llama_internal_port).await;
                        self.guard.mark_running().await;
                        *self.running_model.lock().await = Some(model_str.clone());
                        *self.last_runtime_params.lock().await = Some(params.clone());
                        *self.active_launch_profile.lock().await =
                            launch_profile.cloned().unwrap_or_default();
                        tracing::info!(
                            "引擎服务启动并反代就绪: backend={}, dir={}, internal_port={}, gateway_port={}, temporary={}",
                            selected_engine.backend_id(),
                            selected_engine.dir_name,
                            llama_internal_port,
                            gateway_port,
                            is_temporary
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        let err_msg = self.guard.last_error().await.unwrap_or_else(|| e.to_string());
                        tracing::error!("引擎 {} 就绪探测失败: {}", selected_engine.dir_name, err_msg);
                        let _ = self.guard.stop().await;
                        err_msg
                    }
                },
                Err(e) => {
                    tracing::error!("引擎 {} 启动子进程失败: {}", selected_engine.dir_name, e);
                    e.to_string()
                }
            };

            // 仅当失败原因属于「引擎二进制/驱动/指令集不兼容」时，才拉黑当前引擎并尝试切换备选引擎；
            // 显存 OOM 或未知模型加载失败属于单次加载问题，绝不拉黑当前已安装的 GPU 引擎。
            if attempt + 1 < MAX_ENGINE_FALLBACK_ATTEMPTS {
                let reason = classify_fallback_downgrade_reason(&start_err);

                if !reason.is_engine_incompatibility() {
                    tracing::warn!(
                        "引擎 {} 启动失败（原因 {:?} 非引擎不兼容），保留当前引擎不拉黑不降级",
                        selected_engine.dir_name,
                        reason
                    );
                } else if let Some(fallback_engine) = self
                    .scheduler
                    .handle_engine_failure(&selected_engine, reason, &resources)
                    .await
                {
                    if fallback_engine.binary_path != selected_engine.binary_path {
                        let next_backend_id = fallback_engine.backend_id();
                        tracing::warn!(
                            "引擎 {} 启动失败，自动切换至备选已安装引擎 {} ({}) 重试（第 {} 次回退）",
                            selected_engine.dir_name,
                            next_backend_id,
                            fallback_engine.dir_name,
                            attempt + 1
                        );
                        {
                            let mut config = self.config.lock().await;
                            config.preferred_backend = Some(next_backend_id);
                            if let Err(e) = config.save_to_disk() {
                                tracing::warn!("自动回退引擎时持久化首选配置失败: {}", e);
                            }
                        }
                        self.guard.clear_last_error().await;
                        selected_engine = fallback_engine;
                        continue;
                    }
                }
            }

            *self.running_model.lock().await = None;
            *self.active_model_names.lock().await = None;
            return Err(anyhow::anyhow!("{}", start_err));
        }

        *self.running_model.lock().await = None;
        *self.active_model_names.lock().await = None;
        Err(anyhow::anyhow!("[I18N:ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE]"))
    }

    /// 获取当前语言反代请求的取消令牌（供 `proxy_handler` 在上游转发期间监听事务切模中断）
    pub async fn current_language_cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.language_cancel_token.read().await.clone()
    }

    /// 排空并中止旧语言 Worker 上的在途 `/v1/*` 推理请求
    pub async fn drain_language_requests(&self, timeout: Duration) {
        // 1. 立即取消旧令牌并换入新令牌，确保旧请求迅速中断而新请求不受影响
        {
            let mut token_guard = self.language_cancel_token.write().await;
            token_guard.cancel();
            *token_guard = tokio_util::sync::CancellationToken::new();
        }
        // 2. 等待活跃推理计数归零（先注册 notified 再复检，杜绝丢失唤醒）
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.in_flight_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_requests.load(Ordering::SeqCst) == 0 {
                return;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                tracing::warn!(
                    in_flight = self.active_requests.load(Ordering::SeqCst),
                    "[EngineCoordinator] 排空在途语言推理请求超时，继续执行旧 Worker 停服"
                );
                return;
            };
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// 仅停止语言 Worker 子进程（不触碰 Embedding Worker，供 Named Model Broker 事务切模使用）
    pub async fn stop_language_worker_only(&self) -> anyhow::Result<()> {
        let _op_lock = self.operation_lock.lock().await;
        self.proxy_state
            .unregister_worker(crate::server::proxy::Capability::Language)
            .await;
        self.guard.stop().await?;
        *self.running_model.lock().await = None;
        *self.active_model_names.lock().await = None;
        Ok(())
    }

    /// 切换引擎后端前执行 500ms 排空等待 + 租约与活跃请求检查 + `prove_reclaim` 校验。
    /// 若仍有活跃租约、在途请求未排空或旧进程显存未完成物理回收，返回带 `ERR_ENGINE_BUSY` 的错误（HTTP 409）。
    pub async fn prepare_engine_switch(&self, drain_timeout: Duration) -> anyhow::Result<()> {
        if self.arbiter.model_broker().has_active_lease().await {
            let holder = self
                .arbiter
                .model_broker()
                .active_holder()
                .await
                .unwrap_or_else(|| "active_lease".to_string());
            return Err(anyhow::anyhow!(
                "ERR_ENGINE_BUSY: active model lease held during engine switch (holder={})",
                holder
            ));
        }

        // 先等待在途推理请求排空（默认 500ms）
        self.drain_language_requests(drain_timeout).await;
        if self.active_requests.load(Ordering::SeqCst) > 0 {
            return Err(anyhow::anyhow!(
                "ERR_ENGINE_BUSY: in-flight inference requests did not drain within {}ms",
                drain_timeout.as_millis()
            ));
        }

        let prev_pid = self.guard.current_pid().await;
        self.stop_service().await?;

        if let (Some(pid), Some(probe)) = (prev_pid, self.arbiter.probe()) {
            let mut reclaimed = false;
            for attempt in 1..=3u32 {
                let probe_clone = probe.clone();
                let proof = tokio::task::spawn_blocking(move || probe_clone.prove_reclaim(&[pid]))
                    .await
                    .map_err(|e| anyhow::anyhow!("ERR_ENGINE_BUSY: prove_reclaim join error: {}", e))?;
                if proof.is_reclaimed() {
                    reclaimed = true;
                    break;
                }
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            if !reclaimed {
                return Err(anyhow::anyhow!(
                    "ERR_ENGINE_BUSY: previous engine pid={} VRAM not reclaimed yet",
                    pid
                ));
            }
        }
        Ok(())
    }

    /// 停止引擎子进程服务（带原子租约门禁：持 `operation_lock` 内检查活跃 `LlmModelSlotHeld` 租约或在途请求，杜绝 TOCTOU）
    pub async fn stop_service(&self) -> anyhow::Result<()> {
        let _op_lock = self.operation_lock.lock().await;
        if self.arbiter.model_broker().has_active_lease().await
            || self.active_requests.load(Ordering::SeqCst) > 0
        {
            let holder = self
                .arbiter
                .model_broker()
                .active_holder()
                .await
                .unwrap_or_else(|| "active_request".to_string());
            return Err(anyhow::anyhow!(
                "ERR_ENGINE_BUSY: active model lease or in-flight inference request (holder={}), refusing unleased stop/eviction",
                holder
            ));
        }
        self.force_stop_service_locked().await
    }

    /// 强制停止全部引擎子进程服务（仅限优雅停机/显式系统级重置路径使用）
    pub async fn force_stop_service(&self) -> anyhow::Result<()> {
        let _op_lock = self.operation_lock.lock().await;
        self.force_stop_service_locked().await
    }

    async fn force_stop_service_locked(&self) -> anyhow::Result<()> {
        self.guard.stop().await?;
        *self.running_model.lock().await = None;
        *self.active_model_names.lock().await = None;
        let _ = self.stop_embedding_worker().await;
        let _ = self.stop_translation_worker().await;
        let _ = self.diffusion_guard.stop().await;
        let _ = self.audio_guard.stop().await;
        tracing::info!("引擎服务全部子进程已停止");
        Ok(())
    }

    /// 确保主语言模型 Worker 运行且加载指定目标模型与显式 `LaunchProfile`（不干扰 Embedding Worker）
    pub async fn ensure_language_worker_with_profile(
        self: &Arc<Self>,
        target_model: Option<String>,
        launch_profile: Option<&LaunchProfile>,
        is_temporary: bool,
    ) -> anyhow::Result<()> {
        let _op_lock = self.operation_lock.lock().await;
        let current_status = self.guard.status().await;
        let running_m = self.running_model.lock().await.clone();
        let current_profile = self.active_launch_profile.lock().await.clone();
        let target_profile = launch_profile.cloned().unwrap_or_default();

        if current_status == ProcessStatus::Running {
            let same_model = match (&target_model, &running_m) {
                (Some(target), Some(running)) => crate::server::api::is_same_model(target, running),
                (None, Some(_)) => true,
                _ => false,
            };
            if same_model && current_profile == target_profile {
                return Ok(());
            }
            // 模型或启动参数不一致需要切换，仅停止语言 Worker，绝对不触碰 Embedding Worker
            let _ = self.guard.stop().await;
            *self.running_model.lock().await = None;
            *self.active_model_names.lock().await = None;
        }

        self.ensure_crash_watchdog();
        self.start_service_inner_with_profile(
            target_model.as_deref(),
            launch_profile,
            is_temporary,
        )
        .await
    }

    /// 确保主语言模型 Worker 运行且加载指定目标模型（不干扰 Embedding Worker）
    pub async fn ensure_language_worker(self: &Arc<Self>, target_model: Option<String>) -> anyhow::Result<()> {
        self.ensure_language_worker_with_profile(target_model, None, false)
            .await
    }

    /// 评估当前显存余量是否允许「通用语言模型 + 翻译模型」常驻共存（加载翻译模型后仍 >= 3GB 空闲显存）
    pub async fn evaluate_subtitle_coexistence(&self, mt_model: Option<&str>) -> serde_json::Value {
        const MIN_COEXIST_HEADROOM_MB: u64 = 3072;
        const DEFAULT_MT_VRAM_MB: u64 = 2048;

        let resources = match self.hardware.detect(false).await {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "[ModelBroker] 硬件探测失败，显存共存评估保守降级为方案 A"
                );
                return serde_json::json!({
                    "canCoexist": false,
                    "isDiscreteGpu": false,
                    "freeVramMb": 0,
                    "mtEstimatedVramMb": DEFAULT_MT_VRAM_MB,
                    "remainingAfterMtMb": 0,
                    "minHeadroomMb": MIN_COEXIST_HEADROOM_MB,
                    "translationWorkerRunning": false,
                });
            }
        };

        let primary_gpu = resources.gpus.first();
        let is_discrete_gpu = primary_gpu.map(|g| !g.is_integrated).unwrap_or(false);
        let translation_worker_running = self.translation_guard.status().await == ProcessStatus::Running;

        let free_vram_mb = if is_discrete_gpu {
            if let Some(gpu) = primary_gpu {
                match crate::hardware::VramFreeProbe::probe_free_mb(gpu).await {
                    Some(mb) => mb,
                    None => {
                        let snap = self.arbiter.get_status_snapshot().await;
                        snap.vram_budget_mb.saturating_sub(snap.vram_used_mb)
                    }
                }
            } else {
                0
            }
        } else {
            0
        };

        let mt_estimated_vram_mb = if let Some(m) = mt_model {
            let models_dir = self.config.lock().await.models_dir.clone();
            let model_owned = m.to_string();
            tokio::task::spawn_blocking(move || {
                let all_ggufs = crate::server::api::collect_all_ggufs(&models_dir);
                if let Some(path) =
                    crate::server::api::find_model_file(&model_owned, &models_dir, &all_ggufs)
                {
                    if let Ok(meta) = std::fs::metadata(&path) {
                        let size_mb = meta.len() / (1024 * 1024);
                        return ((size_mb * 13) / 10 + 512).max(1536);
                    }
                }
                DEFAULT_MT_VRAM_MB
            })
            .await
            .unwrap_or(DEFAULT_MT_VRAM_MB)
        } else {
            DEFAULT_MT_VRAM_MB
        };

        let additional_mt_mb = if translation_worker_running { 0 } else { mt_estimated_vram_mb };
        let remaining_after_mt_mb = free_vram_mb.saturating_sub(additional_mt_mb);
        let can_coexist = is_discrete_gpu && remaining_after_mt_mb >= MIN_COEXIST_HEADROOM_MB;

        serde_json::json!({
            "canCoexist": can_coexist,
            "isDiscreteGpu": is_discrete_gpu,
            "freeVramMb": free_vram_mb,
            "mtEstimatedVramMb": mt_estimated_vram_mb,
            "remainingAfterMtMb": remaining_after_mt_mb,
            "minHeadroomMb": MIN_COEXIST_HEADROOM_MB,
            "translationWorkerRunning": translation_worker_running,
        })
    }

    /// 驱逐运行中的 WeMM 双槽位（Embed / Video），供显存余量不足 3GB 的方案 A 让路路径释放显存
    pub async fn evict_wemm_slots_for_broker(&self) {
        let timeout = Duration::from_secs(5);
        let (embed_pids, video_pids) = tokio::join!(
            self.wemm_runner
                .stop_resident_server(wemm_runner::WeMMServerSlot::Embed, timeout),
            self.wemm_runner
                .stop_resident_server(wemm_runner::WeMMServerSlot::Video, timeout),
        );
        if !embed_pids.is_empty() || !video_pids.is_empty() {
            tracing::info!(
                embed_pids = ?embed_pids,
                video_pids = ?video_pids,
                "[ModelBroker] 方案 A 让路：已驱逐运行中的 WeMM 槽位以释放 GPU 显存"
            );
        }
    }

    /// 停止独立翻译侧车 Worker
    pub async fn stop_translation_worker(&self) -> anyhow::Result<()> {
        let stop_res = self.translation_guard.stop().await;
        *self.running_translation_model.lock().await = None;
        self.proxy_state.unregister_worker(crate::server::proxy::Capability::Translation).await;
        *self.translation_lifecycle.lock().await = TranslationSidecarState::Idle;
        self.translation_state_notify.notify_waiters();
        stop_res
    }

    /// 等待翻译侧车 `Stopping` 排他态排空（供新进 `P0` `admit` 串行短队列等待；超时返回 409 `EngineBusy`）
    pub async fn wait_for_translation_stop_drain(
        &self,
        timeout: Duration,
    ) -> Result<(), crate::hardware::ModelBrokerError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.translation_state_notify.notified();
            tokio::pin!(notified);
            {
                let state = self.translation_lifecycle.lock().await;
                if *state != TranslationSidecarState::Stopping {
                    return Ok(());
                }
                // 持锁期间显式注册 waiter，杜绝释放锁与 poll 之间的 Lost Wakeup
                notified.as_mut().enable();
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(crate::hardware::ModelBrokerError::EngineBusy {
                    holder: Some("translation_sidecar_stopping".to_string()),
                    message: "translation sidecar is currently stopping; retry after reclaim completes".to_string(),
                });
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                let state = self.translation_lifecycle.lock().await;
                if *state != TranslationSidecarState::Stopping {
                    return Ok(());
                }
                return Err(crate::hardware::ModelBrokerError::EngineBusy {
                    holder: Some("translation_sidecar_stopping".to_string()),
                    message: "translation sidecar did not finish stopping within drain timeout".to_string(),
                });
            }
        }
    }

    /// 显式回收独立翻译侧车并执行有限退避 `prove_reclaim` 校验（供 `POST /api/model-broker/stop-translation` 调用）。
    pub async fn stop_translation_sidecar_with_reclaim(
        &self,
        max_retries: u32,
        retry_backoff: Duration,
    ) -> Result<TranslationSidecarStopReport, crate::hardware::ModelBrokerError> {
        let probe = self.arbiter.probe();
        self.stop_translation_sidecar_with_probe(max_retries, retry_backoff, move |pid| {
            let probe_opt = probe.clone();
            async move {
                if let Some(p) = probe_opt {
                    match tokio::task::spawn_blocking(move || p.prove_reclaim(&[pid])).await {
                        Ok(proof) => (proof.is_reclaimed(), None),
                        Err(_) => (false, None),
                    }
                } else {
                    (true, None)
                }
            }
        })
        .await
    }

    /// 带可注入探针闭包的翻译侧车回收核心实现（供生产探针与单元测试复用）
    pub async fn stop_translation_sidecar_with_probe<F, Fut>(
        &self,
        max_retries: u32,
        retry_backoff: Duration,
        prove_fn: F,
    ) -> Result<TranslationSidecarStopReport, crate::hardware::ModelBrokerError>
    where
        F: FnMut(u32) -> Fut,
        Fut: std::future::Future<Output = (bool, Option<i64>)>,
    {
        self.stop_translation_sidecar_with_probe_inner(max_retries, retry_backoff, None, prove_fn)
            .await
    }

    async fn stop_translation_sidecar_with_probe_inner<F, Fut>(
        &self,
        max_retries: u32,
        retry_backoff: Duration,
        pid_override: Option<u32>,
        mut prove_fn: F,
    ) -> Result<TranslationSidecarStopReport, crate::hardware::ModelBrokerError>
    where
        F: FnMut(u32) -> Fut,
        Fut: std::future::Future<Output = (bool, Option<i64>)>,
    {
        let _stop_lock = self.translation_stop_lock.lock().await;

        if self.arbiter.model_broker().has_active_lease().await {
            let holder = self.arbiter.model_broker().active_holder().await;
            let is_subtitle_holder = holder
                .as_deref()
                .map(|h| h.to_lowercase().contains("subtitle") || h.to_lowercase().contains("translation"))
                .unwrap_or(false);
            if is_subtitle_holder {
                return Err(crate::hardware::ModelBrokerError::EngineBusy {
                    holder,
                    message: "ERR_SUBTITLE_ACTIVE: active subtitle translation lease refuses sidecar stop".to_string(),
                });
            }
        }

        let current_state = *self.translation_lifecycle.lock().await;
        let saved_pending_pid = *self.pending_reclaim_translation_pid.lock().await;
        let prev_pid = pid_override
            .or(self.translation_guard.current_pid().await)
            .or(saved_pending_pid);
        let running_model_present = self.running_translation_model.lock().await.is_some();
        let guard_status = self.translation_guard.status().await;

        // 仅当状态为 Idle 且无待回收 PID / 无活跃进程时才走空闲快速路径；
        // 若处于 DegradedReclaimPending，严禁跳过 prove_reclaim 伪造 reclaimed: true。
        if current_state == TranslationSidecarState::Idle
            && prev_pid.is_none()
            && !running_model_present
            && guard_status == ProcessStatus::Stopped
        {
            *self.translation_lifecycle.lock().await = TranslationSidecarState::Idle;
            self.translation_state_notify.notify_waiters();
            return Ok(TranslationSidecarStopReport {
                stopped: true,
                reclaimed: true,
                attempts: 0,
                state: TranslationSidecarState::Idle,
                vram_delta_mb: Some(0),
                detail: "translation sidecar already stopped".to_string(),
            });
        }

        if let Some(pid) = prev_pid {
            *self.pending_reclaim_translation_pid.lock().await = Some(pid);
        }
        *self.translation_lifecycle.lock().await = TranslationSidecarState::Stopping;

        let stop_res = self.translation_guard.stop().await;
        *self.running_translation_model.lock().await = None;
        self.proxy_state
            .unregister_worker(crate::server::proxy::Capability::Translation)
            .await;

        let retries = max_retries.max(1);
        let mut reclaimed = false;
        let mut attempts = 0u32;
        let mut last_delta: Option<i64> = None;

        if let Some(pid) = prev_pid {
            for attempt in 1..=retries {
                attempts = attempt;
                let (ok, delta) = prove_fn(pid).await;
                last_delta = delta;
                if ok {
                    reclaimed = true;
                    break;
                }
                if attempt < retries && !retry_backoff.is_zero() {
                    tokio::time::sleep(retry_backoff).await;
                }
            }
        } else {
            reclaimed = current_state != TranslationSidecarState::DegradedReclaimPending && stop_res.is_ok();
        }

        let final_state = if reclaimed {
            *self.pending_reclaim_translation_pid.lock().await = None;
            TranslationSidecarState::Idle
        } else {
            TranslationSidecarState::DegradedReclaimPending
        };
        *self.translation_lifecycle.lock().await = final_state;
        self.translation_state_notify.notify_waiters();

        let detail = if reclaimed {
            "translation sidecar stopped and VRAM reclaimed".to_string()
        } else {
            format!(
                "translation sidecar stopped but prove_reclaim remained false after {} attempt(s); keeping gpu:heavy lease placeholder",
                attempts
            )
        };

        Ok(TranslationSidecarStopReport {
            stopped: stop_res.is_ok(),
            reclaimed,
            attempts,
            state: final_state,
            vram_delta_mb: last_delta,
            detail,
        })
    }

    /// 确保独立翻译侧车 Worker 运行（供显存余量 >= 3GB 时与主语言模型常驻共存）
    pub async fn ensure_translation_worker(
        &self,
        target_model: &str,
        launch_profile: &LaunchProfile,
    ) -> anyhow::Result<String> {
        let models_dir = self.config.lock().await.models_dir.clone();
        let scan_dir = models_dir.clone();
        let all_ggufs = match tokio::task::spawn_blocking(move || {
            crate::server::api::collect_all_ggufs(&scan_dir)
        })
        .await
        {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "[TranslationWorker] 扫描 GGUF 阻塞任务异常，按空列表处理"
                );
                Vec::new()
            }
        };

        let model_path = crate::server::api::find_model_file(target_model, &models_dir, &all_ggufs)
            .ok_or_else(|| anyhow::anyhow!("translation model file not found: {}", target_model))?;
        let model_str = model_path.to_string_lossy().to_string();

        if self.translation_guard.status().await == ProcessStatus::Running {
            let running = self.running_translation_model.lock().await.clone();
            if running.as_deref().map(|r| crate::server::api::is_same_model(r, &model_str)).unwrap_or(false) {
                return Ok(model_str);
            }
            let _ = self.stop_translation_worker().await;
        }

        let model_alias = model_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("translation-model")
            .to_string();

        let resources = self.hardware.detect(false).await
            .map_err(|e| anyhow::anyhow!("hardware detect failed: {}", e))?;
        let selected_engine = self.scheduler.select_engine_with_recovery(&resources, None).await?;

        let gateway_port = self.active_port.lock().await.unwrap_or(38400);
        let mt_internal_port = find_available_port(gateway_port + 3).await;

        let ctx_size = launch_profile.ctx_size.unwrap_or(8192);
        let parallel = launch_profile.parallel.unwrap_or(1);
        let mut args = vec![
            "--port".to_string(), mt_internal_port.to_string(),
            "-m".to_string(), model_str.clone(),
            "--alias".to_string(), model_alias.clone(),
            "--n-gpu-layers".to_string(), "-1".to_string(),
            "-c".to_string(), ctx_size.to_string(),
            "--parallel".to_string(), parallel.to_string(),
        ];
        if launch_profile.jinja == Some(true) {
            args.push("--jinja".to_string());
        }
        if let Some(ref tpl) = launch_profile.chat_template_file {
            args.push("--chat-template-file".to_string());
            args.push(tpl.clone());
        }

        tracing::info!(
            "[Translation Sidecar] 启动常驻翻译侧车: model={}, port={}",
            model_str, mt_internal_port
        );
        self.translation_guard.start(&selected_engine, &args, &[]).await?;

        match self.translation_guard.wait_ready(mt_internal_port, LLAMA_READY_TIMEOUT_SECS).await {
            Ok(_) => {
                self.translation_guard.mark_running().await;
                *self.running_translation_model.lock().await = Some(model_str.clone());
                *self.translation_lifecycle.lock().await = TranslationSidecarState::Running;
                self.translation_state_notify.notify_waiters();
                self.proxy_state.register_worker(
                    crate::server::proxy::Capability::Translation,
                    crate::server::proxy::WorkerSlot {
                        port: mt_internal_port,
                        status: ProcessStatus::Running,
                        model_id: model_alias,
                        last_active_at: std::time::Instant::now(),
                    },
                ).await;
                Ok(model_str)
            }
            Err(e) => {
                let err_msg = self.translation_guard.last_error().await.unwrap_or_else(|| e.to_string());
                let _ = self.stop_translation_worker().await;
                Err(anyhow::anyhow!("translation sidecar failed to start: {}", err_msg))
            }
        }
    }

    /// 通过 Named Model Broker 申请命名模型槽位并执行事务性切换（支持显存 >= 3GB 时的常驻共存路径）
    pub async fn acquire_named_model_slot(
        self: &Arc<Self>,
        req: crate::hardware::AcquireModelSlotRequest,
    ) -> Result<crate::hardware::AcquireModelSlotGrant, crate::hardware::ModelBrokerError> {
        self.ensure_broker_lease_reaper();
        // 若翻译侧车正处于 Stopping 排他回收态，串行短队列等待其收敛（超时返回 409）
        self.wait_for_translation_stop_drain(Duration::from_secs(3)).await?;

        let mut remaining_after_mt_mb: Option<u64> = None;
        if req.allow_coexist {
            let mt_ref = if req.suspend_only { None } else { Some(req.target_model.as_str()) };
            let decision = self.evaluate_subtitle_coexistence(mt_ref).await;
            let can_coexist = decision.get("canCoexist").and_then(|v| v.as_bool()).unwrap_or(false);
            let rem = decision.get("remainingAfterMtMb").and_then(|v| v.as_u64());
            remaining_after_mt_mb = rem;

            if can_coexist {
                if req.suspend_only {
                    return Ok(crate::hardware::AcquireModelSlotGrant {
                        active_model: "__coexist_resident__".to_string(),
                        holder: req.holder,
                        ref_count: 1,
                        model_generation: 0,
                        switched: false,
                        cooldown_exempted: false,
                        restore_baseline: None,
                        mode: Some("coexist".to_string()),
                        translation_base_path: None,
                        remaining_vram_after_mt_mb: rem,
                    });
                }
                match self.ensure_translation_worker(&req.target_model, &req.launch_profile).await {
                    Ok(actual_model) => {
                        return Ok(crate::hardware::AcquireModelSlotGrant {
                            active_model: actual_model,
                            holder: req.holder,
                            ref_count: 1,
                            model_generation: 0,
                            switched: false,
                            cooldown_exempted: false,
                            restore_baseline: None,
                            mode: Some("coexist".to_string()),
                            translation_base_path: Some("/v1/translation".to_string()),
                            remaining_vram_after_mt_mb: rem,
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            "[ModelBroker] 常驻翻译侧车启动失败，回退独占切换模式: {}",
                            err
                        );
                    }
                }
            }
        }

        let backend = CoordinatorBrokerBackend(self.clone());
        let mut grant = self
            .arbiter
            .model_broker()
            .acquire_model_slot(req, &backend)
            .await?;
        if grant.remaining_vram_after_mt_mb.is_none() {
            grant.remaining_vram_after_mt_mb = remaining_after_mt_mb;
        }
        Ok(grant)
    }

    /// 续期 Named Model Broker 活跃租约心跳
    pub async fn heartbeat_named_model_slot(
        &self,
        holder: &str,
    ) -> Result<crate::hardware::LlmModelSlotHeld, crate::hardware::ModelBrokerError> {
        self.arbiter.model_broker().heartbeat_lease(holder).await
    }

    /// 释放 Named Model Broker 租约；`ref_count == 0` 时自动成对恢复 `restore_baseline`
    pub async fn release_named_model_slot(
        self: &Arc<Self>,
        holder: &str,
    ) -> Result<crate::hardware::ReleaseModelSlotOutcome, crate::hardware::ModelBrokerError> {
        let backend = CoordinatorBrokerBackend(self.clone());
        self.arbiter
            .model_broker()
            .release_model_slot(holder, &backend)
            .await
    }

    /// 获取 Named Model Broker 当前槽位租约状态快照
    pub async fn broker_status(&self) -> Option<crate::hardware::LlmModelSlotHeld> {
        self.arbiter.model_broker().snapshot().await
    }

    /// 停止向量嵌入 Worker 子进程
    pub async fn stop_embedding_worker(&self) -> anyhow::Result<()> {
        self.proxy_state.unregister_worker(crate::server::proxy::Capability::Embedding).await;
        *self.running_embedding_model.lock().await = None;
        self.embedding_guard.stop().await
    }

    /// 确保独立常驻向量嵌入 Worker 运行且加载指定目标模型（常驻 CPU，零抢占 GPU 显存，不干扰语言 Worker）
    pub async fn ensure_embedding_worker(self: &Arc<Self>, target_model: Option<String>) -> anyhow::Result<()> {
        let current_status = self.embedding_guard.status().await;
        let running_m = self.running_embedding_model.lock().await.clone();

        if current_status == ProcessStatus::Running {
            if let (Some(target), Some(running)) = (&target_model, &running_m) {
                if crate::server::api::is_same_model(target, running) {
                    return Ok(());
                }
            } else if target_model.is_none() && running_m.is_some() {
                return Ok(());
            }
            // 模型不一致需要切换，仅停止向量 Worker
            let _ = self.stop_embedding_worker().await;
        }

        if current_status == ProcessStatus::Starting {
            return Ok(());
        }

        self.ensure_embedding_crash_watchdog();
        self.start_embedding_worker_inner(target_model).await
    }

    /// 确保 Diffusion (sd-server) 生图 Worker 运行且加载模型
    /// 强制开启 VAE Tiling 避免 Windows WDDM TDR 崩溃
    pub async fn ensure_diffusion_worker(self: &Arc<Self>, model_path: Option<String>) -> anyhow::Result<u16> {
        let status = self.diffusion_guard.status().await;
        if status == ProcessStatus::Running {
            if let Some(slot) = self.proxy_state.get_worker(crate::server::proxy::Capability::Diffusion).await {
                return Ok(slot.port);
            }
        }

        // 寻找 sd-server 可执行文件
        let server_name = if cfg!(windows) { "sd-server.exe" } else { "sd-server" };
        let mut found_path = None;
        for bin_dir in &self.install_bin_dirs {
            let candidate = bin_dir.join(server_name);
            if candidate.exists() {
                found_path = Some(candidate);
                break;
            }
        }

        let exe_path = found_path.unwrap_or_else(|| PathBuf::from(server_name));
        let free_port = crate::config::find_available_port(38430).await;

        let mut args = vec![
            "--port".to_string(), free_port.to_string(),
            "--vae-tiling".to_string(), // 强制注入 VAE Tiling 防 TDR
        ];

        if let Some(ref m) = model_path {
            args.push("-m".to_string());
            args.push(m.clone());
        }

        tracing::info!("[Diffusion Worker] 启动 sd-server: exe={:?}, port={}", exe_path, free_port);
        let installed = crate::engine::scheduler::InstalledEngine {
            dir_name: "diffusion-worker".to_string(),
            binary_path: exe_path,
            tier: crate::hardware::gpu_info::AccelerationTier::Vulkan,
            build_num: None,
        };
        let _ = self.diffusion_guard.start(&installed, &args, &[]).await;

        // 注册到 ProxyState 槽位
        self.proxy_state.register_worker(
            crate::server::proxy::Capability::Diffusion,
            crate::server::proxy::WorkerSlot {
                port: free_port,
                status: ProcessStatus::Running,
                model_id: model_path.unwrap_or_else(|| "default-diffusion".to_string()),
                last_active_at: std::time::Instant::now(),
            },
        ).await;

        Ok(free_port)
    }

    /// 确保 Audio (audiocpp_server) 语音 Worker 运行
    /// 默认分配 CPU (AVX2)，严格按照 min(4, max(1, cores / 2)) 分配线程，杜绝 CPU 超订
    pub async fn ensure_audio_worker(self: &Arc<Self>, model_path: Option<String>) -> anyhow::Result<u16> {
        let status = self.audio_guard.status().await;
        if status == ProcessStatus::Running {
            if let Some(slot) = self.proxy_state.get_worker(crate::server::proxy::Capability::Audio).await {
                return Ok(slot.port);
            }
        }

        let server_name = if cfg!(windows) { "audiocpp_server.exe" } else { "audiocpp_server" };
        let mut found_path = None;
        for bin_dir in &self.install_bin_dirs {
            let candidate = bin_dir.join(server_name);
            if candidate.exists() {
                found_path = Some(candidate);
                break;
            }
        }

        let exe_path = found_path.unwrap_or_else(|| PathBuf::from(server_name));
        let free_port = crate::config::find_available_port(38440).await;

        // 防超订线程计算公式: min(4, max(1, cores / 2))
        let physical_cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let alloc_threads = std::cmp::min(4, std::cmp::max(1, (physical_cores / 2) as u32));

        let mut args = vec![
            "--port".to_string(), free_port.to_string(),
            "--backend".to_string(), "cpu".to_string(), // 默认分配 CPU
            "--threads".to_string(), alloc_threads.to_string(),
        ];

        if let Some(ref m) = model_path {
            args.push("-m".to_string());
            args.push(m.clone());
        }

        tracing::info!("[Audio Worker] 启动 audiocpp_server: exe={:?}, port={}, threads={}", exe_path, free_port, alloc_threads);
        let installed = crate::engine::scheduler::InstalledEngine {
            dir_name: "audio-worker".to_string(),
            binary_path: exe_path,
            tier: crate::hardware::gpu_info::AccelerationTier::Cpu,
            build_num: None,
        };
        let _ = self.audio_guard.start(&installed, &args, &[]).await;

        self.proxy_state.register_worker(
            crate::server::proxy::Capability::Audio,
            crate::server::proxy::WorkerSlot {
                port: free_port,
                status: ProcessStatus::Running,
                model_id: model_path.unwrap_or_else(|| "default-audio".to_string()),
                last_active_at: std::time::Instant::now(),
            },
        ).await;

        Ok(free_port)
    }

    /// 实际拉起独立常驻 Embedding Worker 子进程
    async fn start_embedding_worker_inner(&self, target_model: Option<String>) -> anyhow::Result<()> {
        let models_dir = {
            let config = self.config.lock().await;
            config.models_dir.clone()
        };
        let scan_dir = models_dir.clone();
        let all_ggufs = tokio::task::spawn_blocking(move || {
            crate::server::api::collect_all_ggufs(&scan_dir)
        })
        .await
        .unwrap_or_default();

        // 1. 寻找物理模型文件
        let model_path = if let Some(ref m) = target_model {
            crate::server::api::find_model_file(m, &models_dir, &all_ggufs)
                .ok_or_else(|| anyhow::anyhow!("[I18N:EMBEDDING_MODEL_FILE_NOT_FOUND|model={}]", m))?
        } else {
            let active_emb = {
                let config = self.config.lock().await;
                config.active_embedding_model.clone()
            };
            if let Some(ref m) = active_emb {
                crate::server::api::find_model_file(m, &models_dir, &all_ggufs)
                    .unwrap_or_else(|| PathBuf::from(m))
            } else {
                all_ggufs.iter().find(|(_, name)| {
                    let nl = name.to_lowercase();
                    !crate::server::api::is_companion_gguf_file(name) && (nl.contains("wemm") || nl.contains("embedding") || nl.contains("bge"))
                })
                .map(|(p, _)| p.clone())
                .ok_or_else(|| anyhow::anyhow!("[I18N:EMBEDDING_MODEL_NOT_FOUND]"))?
            }
        };

        if !model_path.exists() {
            return Err(anyhow::anyhow!("[I18N:EMBEDDING_MODEL_PATH_NOT_EXISTS|path={}]", model_path.display()));
        }

        let model_str = model_path.to_string_lossy().to_string();
        let model_alias = model_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("embedding-model")
            .to_string();

        // 2. 选择 CPU / 通用引擎二进制
        let resources = self.hardware.detect(false).await
            .map_err(|e| anyhow::anyhow!("[I18N:HARDWARE_DETECT_FAILED|detail={}]", e))?;
        let selected_engine = match self.scheduler.select_engine(&resources, Some("cpu")).await {
            Ok(eng) => eng,
            Err(_) => self.scheduler.select_engine_with_recovery(&resources, None).await?,
        };

        // 3. 显式分配确定性回环端口（严禁传 --port 0）
        let gateway_port = self.active_port.lock().await.unwrap_or(38400);
        let emb_internal_port = find_available_port(gateway_port + 2).await;

        // 4. 构建纯 CPU Embedding 启动参数：优先 `--device none` + `--n-gpu-layers 0`（老版本不支持 `--device` 时自动回退仅 `-ngl 0`）
        let engine_bin = selected_engine.binary_path.clone();
        let supports_device_none = tokio::task::spawn_blocking(move || engine_supports_device_flag(&engine_bin))
            .await
            .unwrap_or(false);
        let args = ParamBuilder::build_cpu_embedding_args(
            emb_internal_port,
            &model_str,
            &model_alias,
            2048,
            4,
            supports_device_none,
        );

        tracing::debug!(
            "正在启动独立常驻 Embedding Worker: model={}, port={}",
            model_str, emb_internal_port
        );

        // 5. 启动子进程（通过 win_proc 自动纳入 Windows Job Object 守护）
        self.embedding_guard.start(&selected_engine, &args, &[]).await?;

        // 6. 等待端口就绪探活
        match self.embedding_guard.wait_ready(emb_internal_port, LLAMA_READY_TIMEOUT_SECS).await {
            Ok(_) => {
                self.embedding_guard.mark_running().await;
                *self.running_embedding_model.lock().await = Some(model_str.clone());
                self.proxy_state.register_worker(
                    crate::server::proxy::Capability::Embedding,
                    crate::server::proxy::WorkerSlot {
                        port: emb_internal_port,
                        status: ProcessStatus::Running,
                        model_id: model_alias.clone(),
                        last_active_at: std::time::Instant::now(),
                    }
                ).await;
                tracing::debug!(
                    "Embedding Worker 启动并反代就绪: port={}, model={}",
                    emb_internal_port, model_alias
                );
                Ok(())
            }
            Err(e) => {
                let err_msg = self.embedding_guard.last_error().await.unwrap_or_else(|| e.to_string());
                tracing::error!("Embedding Worker 就绪探测失败: {}", err_msg);
                let _ = self.embedding_guard.stop().await;
                *self.running_embedding_model.lock().await = None;
                self.proxy_state.unregister_worker(crate::server::proxy::Capability::Embedding).await;
                Err(anyhow::anyhow!("[I18N:EMBEDDING_WORKER_START_FAILED|detail={}]", err_msg))
            }
        }
    }

    /// 惰性启动 Embedding 崩溃自愈守护
    fn ensure_embedding_crash_watchdog(self: &Arc<Self>) {
        if self.embedding_watchdog_started.swap(true, Ordering::SeqCst) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.embedding_watchdog_started.store(false, Ordering::SeqCst);
            return;
        }
        Self::spawn_embedding_crash_watchdog(self);
    }

    /// 独立的 Embedding Worker 崩溃自愈守护任务（事件驱动：先 `subscribe()` 再查状态，彻底移除 2s 轮询）
    fn spawn_embedding_crash_watchdog(this: &Arc<Self>) {
        const MAX_AUTO_RESTARTS: u32 = 3;
        const STABLE_RUN: Duration = Duration::from_secs(60);

        let weak = Arc::downgrade(this);
        // 铁律：先 subscribe() 再查初始状态，避免间隙漏事件
        let mut rx = this.embedding_guard.subscribe();

        tokio::spawn(async move {
            let mut attempts: u32 = 0;
            let mut stable_since: Option<Instant> = None;

            loop {
                let Some(coord) = weak.upgrade() else { break };
                let status = coord.embedding_guard.status().await;

                if status == ProcessStatus::Running {
                    match stable_since {
                        None => stable_since = Some(Instant::now()),
                        Some(since) if attempts > 0 && since.elapsed() >= STABLE_RUN => {
                            tracing::info!("Embedding Worker 已稳定运行，重置崩溃自愈计数");
                            attempts = 0;
                            stable_since = Some(Instant::now());
                        }
                        _ => {}
                    }
                } else {
                    stable_since = None;

                    if coord.embedding_guard.is_crashed() {
                        if status != ProcessStatus::Failed {
                            coord.embedding_guard.clear_crash_flag();
                        } else if attempts >= MAX_AUTO_RESTARTS {
                            tracing::warn!(
                                "Embedding Worker 连续异常退出 {} 次，已停止自动重启",
                                attempts
                            );
                            coord.embedding_guard.clear_crash_flag();
                        } else {
                            attempts += 1;
                            tracing::warn!(
                                "检测到 Embedding Worker 崩溃，正在尝试第 {}/{} 次独立重启自愈...",
                                attempts,
                                MAX_AUTO_RESTARTS
                            );
                            coord.embedding_guard.clear_crash_flag();
                            let last_model = coord.running_embedding_model.lock().await.clone();
                            let _ = coord.start_embedding_worker_inner(last_model).await;
                            continue;
                        }
                    }
                }

                let stable_reset_wait = if status == ProcessStatus::Running && attempts > 0 {
                    stable_since.map(|since| STABLE_RUN.saturating_sub(since.elapsed()))
                } else {
                    None
                };
                drop(coord);

                let channel_closed = if let Some(wait_dur) = stable_reset_wait {
                    let sleep = tokio::time::sleep(wait_dur);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            r = rx.recv() => {
                                match r {
                                    Ok(ProcessEvent::Log(_)) => continue,
                                    Ok(ProcessEvent::Ready | ProcessEvent::Exited | ProcessEvent::FatalError(_)) => break false,
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                        tracing::debug!(
                                            "Embedding 崩溃看门狗广播滞后 {} 条，主动回查状态兜底",
                                            skipped
                                        );
                                        break false;
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break true,
                                }
                            }
                            _ = &mut sleep => break false,
                        }
                    }
                } else {
                    loop {
                        match rx.recv().await {
                            Ok(ProcessEvent::Log(_)) => continue,
                            Ok(ProcessEvent::Ready | ProcessEvent::Exited | ProcessEvent::FatalError(_)) => break false,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::debug!(
                                    "Embedding 崩溃看门狗广播滞后 {} 条，主动回查状态兜底",
                                    skipped
                                );
                                break false;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break true,
                        }
                    }
                };
                if channel_closed {
                    break;
                }
            }
        });
    }

    /// 根据 model_id 解析物理文件；若未下载，基于元数据构建保底 ModelInfo。
    /// （单一事实源 SSOT，供 start_engine 与 GET /api/models/params 共同复用）
    pub async fn resolve_model_info(&self, model_id: &str) -> anyhow::Result<ModelInfo> {
        let (models_dir, custom_models) = {
            let config = self.config.lock().await;
            (config.models_dir.clone(), config.custom_models.clone())
        };

        let scan_dir = models_dir.clone();
        let all_ggufs = tokio::task::spawn_blocking(move || {
            crate::server::api::collect_all_ggufs(&scan_dir)
        })
        .await
        .unwrap_or_default();
        let model_path_opt = crate::server::api::find_model_file(model_id, &models_dir, &all_ggufs);

        if let Some(model_path) = model_path_opt {
            let model_str = model_path.to_string_lossy().to_string();
            let fallback_stem = model_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("default")
                .to_string();

            let model_meta_dirs = crate::resource_scope::allowed_install_model_meta_dirs(None);
            let resolved_model_name = resolve_model_name_by_path(
                &model_path,
                Some(model_id),
                &custom_models,
                &model_meta_dirs,
            );
            let model_alias = resolved_model_name
                .clone()
                .unwrap_or_else(|| fallback_stem.clone());

            let (user_model_params, custom_layers, custom_ctx, enable_thinking) = {
                let config = self.config.lock().await;
                let found = config.model_custom_params.get(&model_str)
                    .or_else(|| config.model_custom_params.get(model_id))
                    .or_else(|| resolved_model_name.as_ref().and_then(|n| config.model_custom_params.get(n)))
                    .or_else(|| config.model_custom_params.get(&fallback_stem))
                    .cloned();
                (found, config.custom_gpu_layers, config.custom_context_window, config.enable_thinking)
            };

            let enable_vision = user_model_params.as_ref().and_then(|p| p.enable_vision).unwrap_or(true);
            let enable_draft = user_model_params.as_ref().and_then(|p| p.enable_draft).unwrap_or(true);

            let gguf_meta = GgufMetadata::parse_file(&model_path).ok();
            let expected_n_embd = gguf_meta.as_ref().and_then(|m| m.n_embd);

            let declared_multimodal = resolve_model_multimodal_declaration(
                &model_path,
                Some(model_id),
                resolved_model_name.as_deref(),
                &custom_models,
                &model_meta_dirs,
            );

            let detected_mmproj = if enable_vision && declared_multimodal != Some(false) {
                scan_mmproj_candidate(&all_ggufs, &model_path, &models_dir, expected_n_embd)
            } else {
                None
            };
            let is_multimodal = detected_mmproj.is_some() || declared_multimodal == Some(true);

            // 伴随加速模型严格分流：dspark_path 仅匹配 DSpark 模型，draft_path 仅匹配标准 Draft/MTP/Assistant 模型；
            // 若伴随文件物理不存在则优雅降级为 None，绝不误传错旗标。
            let (detected_dspark, detected_draft) =
                classify_companion_draft_paths(&model_path, &all_ggufs);

            let model_size_gb = std::fs::metadata(&model_path)
                .map(|m| m.len() as f64 / (1024.0 * 1024.0 * 1024.0))
                .unwrap_or(1.0);

            let model_lower = model_str.to_lowercase();
            let is_minicpm5 = model_lower.contains("minicpm5") || model_alias.to_lowercase().contains("minicpm5");
            let is_nanbeige4 = model_lower.contains("nanbeige4") || model_alias.to_lowercase().contains("nanbeige4");

            let tolerant_template_path = if enable_thinking {
                if let Some(ref meta) = gguf_meta {
                    if meta.has_strict_role_alternation {
                        if let Some(ref raw_template) = meta.chat_template {
                            let tolerant_content = ParamBuilder::sanitize_tolerant_jinja(raw_template);
                            let tolerant_file = model_path.with_extension("tolerant.jinja");
                            if let Err(e) = std::fs::write(&tolerant_file, &tolerant_content) {
                                tracing::warn!("写入宽容 Jinja 模板失败: {}", e);
                                None
                            } else {
                                tracing::debug!("生成宽容 Jinja 模板就绪: {:?}", tolerant_file);
                                Some(tolerant_file.to_string_lossy().to_string())
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let force_gpu_layers = user_model_params.as_ref().map(|p| p.n_gpu_layers).or(custom_layers);
            let context_window = user_model_params
                .as_ref()
                .map(|p| p.ctx_size)
                .or(custom_ctx)
                .filter(|&c| c > 0);
            let force_batch_size = user_model_params.as_ref().map(|p| p.batch_size);
            let force_ubatch_size = user_model_params.as_ref().map(|p| p.ubatch_size);
            let draft_max_tokens = user_model_params.as_ref().and_then(|p| p.draft_max_tokens);

            let param_b = if let Some(ref meta) = gguf_meta {
                if meta.n_layer >= 36 { 7.0 } else if meta.n_layer >= 28 { 4.0 } else if model_size_gb < 1.0 { 0.8 } else if model_size_gb < 2.0 { 1.5 } else { 2.5 }
            } else if model_size_gb < 1.0 {
                0.8
            } else if model_size_gb < 2.0 {
                1.5
            } else if model_size_gb < 5.0 {
                4.0
            } else {
                7.0
            };

            Ok(ModelInfo {
                param_b,
                size_gb: model_size_gb,
                quantization: "Q4_K_M".to_string(),
                is_multimodal,
                enable_vision,
                enable_draft,
                draft_max_tokens,
                context_window,
                recommended_ctx: None,
                supports_device_none: None,
                force_gpu_layers,
                force_batch_size,
                force_ubatch_size,
                force_cpu: false,
                enable_thinking,
                is_minicpm5,
                is_nanbeige4,
                mmproj_path: detected_mmproj.clone(),
                mmproj_size_gb: detected_mmproj.as_ref().and_then(|p| file_size_gb(p)),
                dspark_path: detected_dspark.clone(),
                draft_size_gb: detected_dspark
                    .as_ref()
                    .or(detected_draft.as_ref())
                    .and_then(|p| file_size_gb(p)),
                draft_path: detected_draft.clone(),
                draft_gguf_meta: detected_dspark
                    .as_ref()
                    .or(detected_draft.as_ref())
                    .and_then(|p| GgufMetadata::parse_file(p).ok()),
                cache_type_k: user_model_params.as_ref().map(|p| p.cache_type_k.clone()),
                cache_type_v: user_model_params.as_ref().map(|p| p.cache_type_v.clone()),
                parallel: user_model_params.as_ref().map(|p| p.parallel),
                temp: user_model_params.as_ref().map(|p| p.temp),
                top_p: user_model_params.as_ref().map(|p| p.top_p),
                top_k: user_model_params.as_ref().map(|p| p.top_k),
                repeat_penalty: user_model_params.as_ref().map(|p| p.repeat_penalty),
                is_embedding: model_str.to_lowercase().contains("wemm") || model_str.to_lowercase().contains("embedding"),
                gguf_meta,
                server_flags: None,
                tolerant_template_path,
                is_downloaded: true,
            })
        } else {
            // 未下载模型：构建保底 ModelInfo（AC 8: 未下载模型返回轻量 recommended，budget 为 null）
            let (user_model_params, custom_layers, custom_ctx, enable_thinking) = {
                let config = self.config.lock().await;
                let found = config.model_custom_params.get(model_id).cloned();
                (found, config.custom_gpu_layers, config.custom_context_window, config.enable_thinking)
            };
            let enable_vision = user_model_params.as_ref().and_then(|p| p.enable_vision).unwrap_or(true);
            let enable_draft = user_model_params.as_ref().and_then(|p| p.enable_draft).unwrap_or(true);
            let force_gpu_layers = user_model_params.as_ref().map(|p| p.n_gpu_layers).or(custom_layers);
            let context_window = user_model_params
                .as_ref()
                .map(|p| p.ctx_size)
                .or(custom_ctx)
                .filter(|&c| c > 0);
            let force_batch_size = user_model_params.as_ref().map(|p| p.batch_size);
            let force_ubatch_size = user_model_params.as_ref().map(|p| p.ubatch_size);
            let draft_max_tokens = user_model_params.as_ref().and_then(|p| p.draft_max_tokens);

            Ok(ModelInfo {
                param_b: 1.5,
                size_gb: 2.0,
                quantization: "Q4_K_M".to_string(),
                is_multimodal: false,
                enable_vision,
                enable_draft,
                draft_max_tokens,
                context_window,
                recommended_ctx: None,
                supports_device_none: None,
                force_gpu_layers,
                force_batch_size,
                force_ubatch_size,
                force_cpu: false,
                enable_thinking,
                is_minicpm5: false,
                is_nanbeige4: false,
                mmproj_path: None,
                mmproj_size_gb: None,
                dspark_path: None,
                draft_size_gb: None,
                draft_path: None,
                draft_gguf_meta: None,
                cache_type_k: user_model_params.as_ref().map(|p| p.cache_type_k.clone()),
                cache_type_v: user_model_params.as_ref().map(|p| p.cache_type_v.clone()),
                parallel: user_model_params.as_ref().map(|p| p.parallel),
                temp: user_model_params.as_ref().map(|p| p.temp),
                top_p: user_model_params.as_ref().map(|p| p.top_p),
                top_k: user_model_params.as_ref().map(|p| p.top_k),
                repeat_penalty: user_model_params.as_ref().map(|p| p.repeat_penalty),
                is_embedding: model_id.to_lowercase().contains("wemm") || model_id.to_lowercase().contains("embedding"),
                gguf_meta: None,
                server_flags: None,
                tolerant_template_path: None,
                is_downloaded: false,
            })
        }
    }
}

/// 判断当前启动模型是否为多模态模型
/// 1. 优先比对用户自定义模型列表（通过 ID 或文件名命中，以其 mmproj_file_name 判定）
/// 2. 匹配预设模型元数据文件（model_{lang}.json），若命中则以预设的 isMultiModal 为权威依据
/// 3. 若均未命中（未知本地模型），检查文件名是否具备明确多模态特征（如含 vl、vision）
/// 解析「模型元数据对是否多模态的显式声明」。
///
/// - `Some(true)`  —— 目录/自定义配置显式声明为多模态
/// - `Some(false)` —— 显式声明为纯文本（**只有这种情况才允许否决 mmproj 挂载**）
/// - `None`        —— 未收录 / 无法判定
///
/// 必须区分 `Some(false)` 与 `None`：历史实现把「未收录」也当成 false，
/// 于是自命名或非官方仓库模型（如 `MiniCPM-V-4.7-1B-CRACK`）明明下载了 mmproj，
/// 却因文件名不含 `-vl` 被判为非多模态 ⇒ 视觉塔不加载；而 `/api/models`
/// 又按「文件是否存在」返回 `isMultiModal: true`，Footer 于是谎报「支持: 图片」。
/// 用户裁定：默认下载（自带 mmproj）即应默认识图，只有显式声明纯文本才否决。
pub fn resolve_model_multimodal_declaration(
    model_path: &std::path::Path,
    active_id: Option<&str>,
    active_name: Option<&str>,
    custom_models: &[crate::config::CustomModelEntry],
    meta_dirs: &[std::path::PathBuf],
) -> Option<bool> {
    let file_name = model_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let name_lower = file_name.to_lowercase();

    // 1. 检查自定义模型
    for custom in custom_models {
        if custom.file_name.eq_ignore_ascii_case(&file_name)
            || active_id.map(|id| id.eq_ignore_ascii_case(&custom.id)).unwrap_or(false)
        {
            return Some(custom.mmproj_file_name.is_some());
        }
    }

    // 2. 检查预设模型元数据（统一走安全 Locale 候选清单读取，防符号链接逃逸）
    let path_str_lower = model_path.to_string_lossy().to_lowercase();
    let file_quant = crate::server::api::extract_quant_tag_from_name(&name_lower);
    for val in iter_model_meta_jsons(meta_dirs, None) {
        if let Some(models) = val.get("models").and_then(|m| m.as_array()) {
            for m in models {
                let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let (repo_part, id_tag) = match id.split_once(':') {
                    Some((r, t)) => (r, Some(t)),
                    None => (id, None),
                };
                let id_lower = id.to_lowercase();
                let repo_lower = repo_part.to_lowercase();
                let expected_quant = m.get("quantization").and_then(|v| v.as_str()).or(id_tag);
                let tag_clean = expected_quant
                    .map(|q| q.trim_start_matches("UD-").to_lowercase());

                let tag_ok = match (&tag_clean, &file_quant) {
                    (Some(expected), Some(actual)) => expected == actual,
                    (Some(expected), None) => name_lower.contains(expected.as_str()),
                    (None, _) => true,
                };

                // 与 server/api.rs 对齐：剥离 `:quant` 后缀后再取 repo 尾段，避免 `OpenBMB/MiniCPM5-15B-A2.5B-GGUF:Q4_K_M` 失配
                let id_tail = repo_lower.split('/').last().unwrap_or(&repo_lower);
                let id_tail_clean = id_tail.trim_end_matches("-gguf");
                let id_matched = active_id
                    .map(|aid| {
                        let aid_lower = aid.to_lowercase();
                        let aid_no_src = aid_lower.split('@').next().unwrap_or(&aid_lower);
                        let aid_repo = aid_no_src.split(':').next().unwrap_or(aid_no_src);
                        aid_no_src == id_lower
                            || aid_no_src.starts_with(&id_lower)
                            || id_lower.starts_with(aid_no_src)
                            || (tag_ok && (aid_repo == repo_lower || aid_repo == id_tail))
                    })
                    .unwrap_or(false);

                let name_matched = active_name
                    .and_then(|an| m.get("name").and_then(|v| v.as_str()).map(|mn| an.eq_ignore_ascii_case(mn)))
                    .unwrap_or(false);

                let repo_matched = path_str_lower.contains(&repo_lower)
                    || path_str_lower.contains(&repo_lower.replace('/', "\\"))
                    || path_str_lower.contains(&repo_lower.replace('/', "--"));

                let file_matched = name_lower.contains(id_tail)
                    || name_lower.replace(".gguf", "").contains(id_tail_clean);

                if id_matched || name_matched || (tag_ok && (repo_matched || file_matched)) {
                    return Some(
                        m.get("isMultiModal").and_then(|v| v.as_bool()).unwrap_or(false),
                    );
                }
            }
        }
    }

    // 3. 未匹配到任何预设或自定义模型：元数据层面「无法判定」，返回 None。
    //    由调用方按「物理 mmproj 文件是否存在」决定（默认下载自带投影器 ⇒ 默认识图）。
    None
}

/// 元数据是否声明为多模态（保留旧语义：未收录时用名称特征兜底）。
///
/// 注意：返回 `false` 只代表「没有声明为多模态」，**不可**据此否决 mmproj 挂载 ——
/// 加载路径请用 `resolve_model_multimodal_declaration`，以区分「显式纯文本」与「未收录」。
pub fn detect_model_is_multimodal(
    model_path: &std::path::Path,
    active_id: Option<&str>,
    active_name: Option<&str>,
    custom_models: &[crate::config::CustomModelEntry],
    meta_dirs: &[std::path::PathBuf],
) -> bool {
    if let Some(declared) = resolve_model_multimodal_declaration(
        model_path,
        active_id,
        active_name,
        custom_models,
        meta_dirs,
    ) {
        return declared;
    }
    // 兜底：名称含明确多模态特征
    let name_lower = model_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    name_lower.contains("-vl") || name_lower.contains("_vl") || name_lower.contains("vision")
}

/// 扫描当前模型的多模态投影器（mmproj）物理文件。
///
/// 1. 优先同目录匹配（一个模型目录配一个投影器，语义确定）；严禁将 `models_dir` 根目录里
///    其它模型的 mmproj 无条件跨层级挂给子目录模型。
/// 2. 挂载前校验 GGUF 投影输出维度（`clip.vision.projection_dim`）必须与主模型 `n_embd` 一致，
///    不一致时打 WARN 并跳过，防止 `llama-server` 触发 `mtmd_init_from_file` 维度错配硬崩。
pub fn scan_mmproj_candidate(
    all_ggufs: &[(std::path::PathBuf, String)],
    model_path: &std::path::Path,
    models_dir: &std::path::Path,
    expected_n_embd: Option<u32>,
) -> Option<String> {
    let parent_dir = model_path.parent();
    let is_mmproj = |name: &str| name.to_lowercase().contains("mmproj");

    let is_dim_compatible = |candidate_path: &std::path::Path| -> bool {
        let Some(expected) = expected_n_embd else {
            return true;
        };
        match GgufMetadata::parse_mmproj_projection_dim_file(candidate_path) {
            Ok(Some(proj_dim)) if proj_dim != expected => {
                tracing::warn!(
                    "[mmproj 维度门禁] 跳过不匹配的视觉投影器 {:?}: mmproj projection_dim={} != text model n_embd={}",
                    candidate_path, proj_dim, expected
                );
                false
            }
            _ => true,
        }
    };

    let is_quant_tag = |seg: &str| {
        let s = seg.to_uppercase();
        (s.starts_with('Q') && s.chars().nth(1).map_or(false, |c| c.is_ascii_digit()))
            || (s.starts_with("IQ") && s.chars().nth(2).map_or(false, |c| c.is_ascii_digit()))
            || s == "UD"
            || s.starts_with("UD_")
            || s == "F16"
            || s == "F32"
            || s == "BF16"
            || s == "GGUF"
    };
    let stem_prefix = model_path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| {
            let clean = s.split(':').next().unwrap_or(s);
            let parts: Vec<&str> = clean.split('-')
                .filter(|seg| !is_quant_tag(seg))
                .take(3)
                .collect();
            parts.join("-").to_lowercase()
        });

    // 1. 同目录匹配（优先匹配前缀相符且维度兼容的 mmproj）
    let same_dir_candidates: Vec<&(std::path::PathBuf, String)> = all_ggufs
        .iter()
        .filter(|(p, n)| is_mmproj(n) && p.parent() == parent_dir && is_dim_compatible(p))
        .collect();

    if !same_dir_candidates.is_empty() {
        if let Some(ref prefix) = stem_prefix {
            if !prefix.is_empty() {
                if let Some((p, _)) = same_dir_candidates
                    .iter()
                    .find(|(_, n)| n.to_lowercase().contains(prefix))
                {
                    return Some(p.to_string_lossy().to_string());
                }
            }
        }
        // 独立模型子目录内直接采纳首个维度兼容的 mmproj；若主模型平铺在 models_dir 根目录，
        // 仅在文件名不含其它模型特征（通用名如 mmproj.gguf / mmproj-f16.gguf）时兜底采纳。
        let in_flat_root = parent_dir == Some(models_dir);
        if !in_flat_root {
            return Some(same_dir_candidates[0].0.to_string_lossy().to_string());
        }
        if let Some((p, _)) = same_dir_candidates.iter().find(|(_, n)| {
            let nl = n.to_lowercase();
            let base = nl.trim_end_matches(".gguf");
            matches!(
                base,
                "mmproj" | "mmproj-f16" | "mmproj-bf16" | "mmproj-f32" | "mmproj-q8_0" | "mmproj-model-f16"
            )
        }) {
            return Some(p.to_string_lossy().to_string());
        }
    }

    // 2. 跨仓库/跨目录投影器支持：仅当文件名/快照目录名包含当前模型家族前缀且维度兼容时采纳
    if let Some(prefix) = stem_prefix {
        if !prefix.is_empty() {
            if let Some((p, _)) = all_ggufs.iter().find(|(p, n)| {
                if !is_mmproj(n) { return false; }
                let local_scope = format!("{}/{}", p.parent().and_then(|d| d.file_name()).and_then(|x| x.to_str()).unwrap_or(""), n).to_lowercase();
                local_scope.contains(&prefix) && is_dim_compatible(p)
            }) {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }

    None
}

/// 读取文件体积（GB），用于显存预算；读取失败返回 None
pub fn file_size_gb(path: &str) -> Option<f64> {
    std::fs::metadata(path)
        .ok()
        .map(|m| m.len() as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// 受支持的 10 语种白名单枚举（#221）：仅允许 `Locale::as_str()` 拼入元数据文件名与内存表键
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Locale {
    ZhCn,
    EnUs,
    JaJp,
    KoKr,
    FrFr,
    DeDe,
    EsEs,
    RuRu,
    PtPt,
    ArEg,
}

impl Locale {
    pub const ALL: [Locale; 10] = [
        Locale::ZhCn,
        Locale::EnUs,
        Locale::JaJp,
        Locale::KoKr,
        Locale::FrFr,
        Locale::DeDe,
        Locale::EsEs,
        Locale::RuRu,
        Locale::PtPt,
        Locale::ArEg,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Locale::ZhCn => "zh-CN",
            Locale::EnUs => "en-US",
            Locale::JaJp => "ja-JP",
            Locale::KoKr => "ko-KR",
            Locale::FrFr => "fr-FR",
            Locale::DeDe => "de-DE",
            Locale::EsEs => "es-ES",
            Locale::RuRu => "ru-RU",
            Locale::PtPt => "pt-PT",
            Locale::ArEg => "ar-EG",
        }
    }

    pub fn meta_filename(&self) -> String {
        format!("model_{}.json", self.as_str())
    }

    /// 决策 D3 回退链：
    /// - `Some(lang)`：`model_<lang>.json` → `model_en-US.json` → `model_zh-CN.json`（去重保序）
    /// - `None`（存量默认）：`model_zh-CN.json` → `model_en-US.json`
    pub fn fallback_chain(preferred: Option<Locale>) -> Vec<Locale> {
        let mut chain = Vec::with_capacity(3);
        let candidates: &[Locale] = match preferred {
            Some(loc) => &[loc, Locale::EnUs, Locale::ZhCn],
            None => &[Locale::ZhCn, Locale::EnUs],
        };
        for &c in candidates {
            if !chain.contains(&c) {
                chain.push(c);
            }
        }
        chain
    }
}

/// 统一 Locale 规范化与白名单校验（#221）：
/// - 长度限定 `1..=35` 字节，且严格匹配 `^[a-zA-Z0-9_-]{1,35}$`（天然阻断 `../`、路径分隔符与控制字符）
/// - 将 `_` 归并为 `-` 并大小写折叠后映射至 10 语种枚举 `Locale`
pub fn normalize_locale(raw: &str) -> Option<Locale> {
    if raw.is_empty() || raw.len() > 35 {
        return None;
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let folded = raw.replace('_', "-").to_ascii_lowercase();
    if folded == "zh" || folded.starts_with("zh-") {
        Some(Locale::ZhCn)
    } else if folded == "en" || folded.starts_with("en-") {
        Some(Locale::EnUs)
    } else if folded == "ja" || folded.starts_with("ja-") {
        Some(Locale::JaJp)
    } else if folded == "ko" || folded.starts_with("ko-") {
        Some(Locale::KoKr)
    } else if folded == "fr" || folded.starts_with("fr-") {
        Some(Locale::FrFr)
    } else if folded == "de" || folded.starts_with("de-") {
        Some(Locale::DeDe)
    } else if folded == "es" || folded.starts_with("es-") {
        Some(Locale::EsEs)
    } else if folded == "ru" || folded.starts_with("ru-") {
        Some(Locale::RuRu)
    } else if folded == "pt" || folded.starts_with("pt-") {
        Some(Locale::PtPt)
    } else if folded == "ar" || folded.starts_with("ar-") {
        Some(Locale::ArEg)
    } else {
        None
    }
}

/// 安全读取白名单目录内的 `model_<lang>.json`（读盘前经 `canonicalize().starts_with(&canonical_dir)` 防符号链接逃逸）
pub(crate) fn read_model_meta_json_safely(
    dir: &std::path::Path,
    locale: Locale,
) -> Option<serde_json::Value> {
    let canonical_dir = std::fs::canonicalize(dir).ok()?;
    let candidate = dir.join(locale.meta_filename());
    let canonical_file = std::fs::canonicalize(&candidate).ok()?;
    if !canonical_file.starts_with(&canonical_dir) {
        tracing::warn!(
            dir = %canonical_dir.display(),
            target = %canonical_file.display(),
            "拒绝读取越界/符号链接逃逸的模型元数据文件"
        );
        return None;
    }
    if !canonical_file.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(&canonical_file).ok()?;
    serde_json::from_str::<serde_json::Value>(&content).ok()
}

/// 按决策 D3 回退链收集白名单目录内的模型元数据 JSON（供名称反查、多模态判定、量化查表统一复用）
pub(crate) fn iter_model_meta_jsons(
    meta_dirs: &[std::path::PathBuf],
    preferred: Option<Locale>,
) -> Vec<serde_json::Value> {
    let chain = Locale::fallback_chain(preferred);
    let mut results = Vec::new();
    for locale in chain {
        for dir in meta_dirs {
            if let Some(val) = read_model_meta_json_safely(dir, locale) {
                results.push(val);
            }
        }
    }
    results
}

/// 当前运行模型的 10 语种不可变展示名快照（#221）
/// 在 `switch_model` / 模型加载完成时于锁外一次性预解析全部 10 语种，
/// 供 `GET /api/engine/status?lang=` 与 SSE 推送执行 O(1) 纯内存查表（零磁盘 I/O）。
#[derive(Debug, Clone)]
pub struct ModelNamesSnapshot {
    pub names: std::collections::HashMap<Locale, String>,
}

impl ModelNamesSnapshot {
    /// 锁外一次性预计算 10 语种展示名
    pub fn precompute(
        model_path: &std::path::Path,
        fallback_name: Option<&str>,
        custom_models: &[crate::config::CustomModelEntry],
        meta_dirs: &[std::path::PathBuf],
    ) -> Self {
        let mut names = std::collections::HashMap::with_capacity(Locale::ALL.len());
        let fallback_clean = fallback_name
            .map(str::trim)
            .filter(|s| !s.is_empty());

        for locale in Locale::ALL {
            let resolved = resolve_model_name_by_path_for_locale(
                model_path,
                None,
                custom_models,
                meta_dirs,
                Some(locale),
            )
            .or_else(|| fallback_clean.map(|s| s.to_string()));

            if let Some(name) = resolved {
                names.insert(locale, name);
            }
        }

        Self { names }
    }

    /// O(1) 纯内存查表，遵循 D3 回退链（`preferred == None` 时默认优先 `zh-CN`）
    pub fn resolve(&self, preferred: Option<Locale>) -> Option<String> {
        for locale in Locale::fallback_chain(preferred) {
            if let Some(name) = self.names.get(&locale) {
                return Some(name.clone());
            }
        }
        None
    }
}

/// 根据模型物理路径反查规范的模型展示名称（默认遵循 D3 存量兼容回退链：优先 `zh-CN`，其次 `en-US`）
pub fn resolve_model_name_by_path(
    model_path: &std::path::Path,
    active_name: Option<&str>,
    custom_models: &[crate::config::CustomModelEntry],
    meta_dirs: &[std::path::PathBuf],
) -> Option<String> {
    resolve_model_name_by_path_for_locale(model_path, active_name, custom_models, meta_dirs, None)
}

/// 根据模型物理路径与外部语言字符串反查规范的模型本地化展示名称（经 `normalize_locale` 规范化，非法/空串软回退至默认链）
pub fn resolve_model_name_by_path_with_locale(
    model_path: &std::path::Path,
    active_name: Option<&str>,
    custom_models: &[crate::config::CustomModelEntry],
    meta_dirs: &[std::path::PathBuf],
    preferred_lang: Option<&str>,
) -> Option<String> {
    let locale = preferred_lang.and_then(normalize_locale);
    resolve_model_name_by_path_for_locale(model_path, active_name, custom_models, meta_dirs, locale)
}

/// 根据模型物理路径与白名单 `Locale` 反查规范的模型本地化展示名称
pub fn resolve_model_name_by_path_for_locale(
    model_path: &std::path::Path,
    active_name: Option<&str>,
    custom_models: &[crate::config::CustomModelEntry],
    meta_dirs: &[std::path::PathBuf],
    preferred_locale: Option<Locale>,
) -> Option<String> {
    if let Some(name) = active_name {
        if !name.trim().is_empty() {
            return Some(name.to_string());
        }
    }
    let file_name = model_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let name_lower = file_name.to_lowercase();
    let path_str_lower = model_path.to_string_lossy().to_lowercase();

    // 1. 检查自定义模型
    for custom in custom_models {
        if custom.file_name.eq_ignore_ascii_case(&file_name) {
            return Some(custom.name.clone());
        }
    }

    // 2. 检查预设模型元数据（按 D3 回退链安全读取，防符号链接逃逸）
    let file_quant = crate::server::api::extract_quant_tag_from_name(&name_lower);
    for val in iter_model_meta_jsons(meta_dirs, preferred_locale) {
        if let Some(models) = val.get("models").and_then(|m| m.as_array()) {
            for m in models {
                let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let (repo_part, id_tag) = match id.split_once(':') {
                    Some((r, t)) => (r, Some(t)),
                    None => (id, None),
                };
                let id_lower = repo_part.to_lowercase();
                let model_name = m.get("name").and_then(|v| v.as_str());

                // 检查文件路径是否包含 repo id 片段（例如 zensignGG/MiniCPM5-1B...）
                let id_tail = id_lower.split('/').last().unwrap_or(&id_lower);
                let id_tail_clean = id_tail.trim_end_matches("-gguf");
                let repo_match = path_str_lower.contains(&id_lower)
                    || path_str_lower.contains(id_tail)
                    || path_str_lower.contains(&id_lower.replace('/', "\\"))
                    || path_str_lower.contains(&id_lower.replace('/', "--"));

                let expected_quant = m.get("quantization").and_then(|v| v.as_str()).or(id_tag);
                let tag_clean = expected_quant
                    .map(|q| q.trim_start_matches("UD-").to_lowercase());

                let tag_ok = match (&tag_clean, &file_quant) {
                    (Some(expected), Some(actual)) => expected == actual,
                    (Some(expected), None) => name_lower.contains(expected.as_str()),
                    (None, _) => true,
                };

                let file_match = name_lower.contains(id_tail)
                    || name_lower.contains(&id_tail_clean)
                    || (tag_ok && (
                        (name_lower.contains("minicpm5") && id_lower.contains("minicpm5") && (name_lower.contains("1b") == id_lower.contains("1b")))
                        || (name_lower.contains("qwen") && id_lower.contains("qwen"))
                        || (name_lower.contains("nanbeige") && id_lower.contains("nanbeige"))
                    ));

                if (repo_match || file_match) && tag_ok {
                    if let Some(nm) = model_name {
                        return Some(nm.to_string());
                    }
                }
            }
        }
    }

    // 3. 核心模型语义兜底映射（严禁向用户直接透传冰冷的物理文件名；兜底名保持中立不含硬编码中文后缀）
    if name_lower.contains("minicpm5") {
        if name_lower.contains("1b") {
            return Some("MiniCPM5 1B".to_string());
        }
        if name_lower.contains("2b") {
            return Some("MiniCPM5 2B".to_string());
        }
    }
    if name_lower.contains("qwen3.5") || name_lower.contains("qwen3_5") {
        if name_lower.contains("0.8b") || name_lower.contains("0_8b") {
            return Some("Qwen 3.5 0.8B".to_string());
        }
    }
    None
}

/// `EngineCoordinator` 对 `LanguageWorkerBackend` 接缝的生产实现
struct CoordinatorBrokerBackend(Arc<EngineCoordinator>);

impl crate::hardware::LanguageWorkerBackend for CoordinatorBrokerBackend {
    async fn resolve_model_identity(&self, model_id: &str) -> String {
        let models_dir = self.0.config.lock().await.models_dir.clone();
        let all_ggufs = crate::server::api::collect_all_ggufs(&models_dir);
        crate::server::api::find_model_file(model_id, &models_dir, &all_ggufs)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| model_id.to_string())
    }

    async fn current_running_baseline(&self) -> Option<crate::hardware::RestoreBaseline> {
        if self.0.guard.status().await != ProcessStatus::Running {
            return None;
        }
        let running = self.0.running_model.lock().await.clone()?;
        let profile = self.0.active_launch_profile.lock().await.clone();
        Some(crate::hardware::RestoreBaseline {
            model_id: running,
            launch_profile: profile,
        })
    }

    async fn default_general_baseline(&self) -> Option<crate::hardware::RestoreBaseline> {
        let model_id = {
            let cfg = self.0.config.lock().await;
            cfg.active_language_model.clone()
        }?;
        Some(crate::hardware::RestoreBaseline {
            model_id,
            launch_profile: LaunchProfile::default(),
        })
    }

    fn in_flight_request_count(&self) -> usize {
        self.0.active_requests.load(Ordering::SeqCst)
    }

    async fn drain_in_flight_requests(&self, timeout: Duration) {
        self.0.drain_language_requests(timeout).await;
    }

    async fn stop_language_worker(&self) -> anyhow::Result<()> {
        self.0.evict_wemm_slots_for_broker().await;
        // 若此前以共存模式拉起过独立翻译侧车，进入方案 A 独占前一并停止回收显存
        if let Err(e) = self.0.stop_translation_worker().await {
            tracing::warn!(
                error = %e,
                "[ModelBroker] 方案 A 停用语言模型时释放并存翻译侧车失败"
            );
        }
        self.0.stop_language_worker_only().await
    }

    async fn start_and_verify_language_worker(
        &self,
        target_model: &str,
        launch_profile: &LaunchProfile,
        is_temporary: bool,
    ) -> Result<String, String> {
        // 先解析目标模型绝对路径，确保临时切换不改写全局 config.active_language_model
        let resolved_target = {
            let models_dir = self.0.config.lock().await.models_dir.clone();
            let all_ggufs = crate::server::api::collect_all_ggufs(&models_dir);
            crate::server::api::find_model_file(target_model, &models_dir, &all_ggufs)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| target_model.to_string())
        };

        self.0
            .ensure_language_worker_with_profile(
                Some(resolved_target.clone()),
                Some(launch_profile),
                is_temporary,
            )
            .await
            .map_err(|e| e.to_string())?;

        // 核验实际运行模型与目标一致
        let actual_running = self
            .0
            .running_model
            .lock()
            .await
            .clone()
            .ok_or_else(|| "ERR_WORKER_STATE: language worker started without recording running_model".to_string())?;
        Ok(actual_running)
    }

    async fn notify_status_changed(&self) {
        self.0.notify_status_changed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_detect_model_is_multimodal_preset_text_only() {
        // 测试预设纯文本模型（OpenBMB/MiniCPM5-15B-A2.5B-GGUF:Q4_K_M，SSOT 声明 isMultiModal: false）：必须判定为 false
        let model_path = PathBuf::from("D:\\models\\hub\\models\\OpenBMB\\MiniCPM5-15B-A2.5B-GGUF\\MiniCPM5-15B-A2.5B-Q4_K_M.gguf");
        let active_id = "OpenBMB/MiniCPM5-15B-A2.5B-GGUF:Q4_K_M";
        let meta_dirs = crate::resource_scope::allowed_install_model_meta_dirs(None);

        let is_mm = detect_model_is_multimodal(&model_path, Some(active_id), None, &[], &meta_dirs);
        assert!(!is_mm, "预设纯文本模型即使同目录有投影文件，也绝不能被判定为多模态");

        // 预设多模态模型（unsloth/Qwen3.5-0.8B-GGUF:Q4_K_XL，SSOT 声明 isMultiModal: true）必须准确识别为 true
        let vl_path = PathBuf::from("D:\\models\\hub\\models\\unsloth\\Qwen3.5-0.8B-GGUF\\qwen3.5-0.8b-instruct-ud-q4_k_xl.gguf");
        let vl_id = "unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL";
        assert!(
            detect_model_is_multimodal(&vl_path, Some(vl_id), None, &[], &meta_dirs),
            "预设多模态模型（Qwen3.5-0.8B）必须准确匹配 SSOT 声明返回 true"
        );
    }

    #[test]
    fn test_detect_model_is_multimodal_custom_text_only() {
        let model_path = PathBuf::from("D:\\models\\my-text-model.gguf");
        let custom = crate::config::CustomModelEntry {
            id: "custom/my-text-model".to_string(),
            name: "My Text Model".to_string(),
            author: None,
            source: "modelscope".to_string(),
            quant: Some("Q4_K_M".to_string()),
            file_name: "my-text-model.gguf".to_string(),
            resolve_url: "https://example.com".to_string(),
            main_file_size: Some(100),
            mmproj_file_name: None, // 无投影
            mmproj_file_size: None,
            total_size: Some(100),
        };

        let is_mm = detect_model_is_multimodal(&model_path, Some("custom/my-text-model"), None, &[custom], &[]);
        assert!(!is_mm, "自定义无投影模型必须判定为 false");
    }

    #[test]
    fn test_detect_model_is_multimodal_custom_with_mmproj() {
        let model_path = PathBuf::from("D:\\models\\my-vl-model.gguf");
        let custom = crate::config::CustomModelEntry {
            id: "custom/my-vl-model".to_string(),
            name: "My VL Model".to_string(),
            author: None,
            source: "modelscope".to_string(),
            quant: Some("Q4_K_M".to_string()),
            file_name: "my-vl-model.gguf".to_string(),
            resolve_url: "https://example.com".to_string(),
            main_file_size: Some(100),
            mmproj_file_name: Some("mmproj.gguf".to_string()), // 有投影
            mmproj_file_size: Some(50),
            total_size: Some(150),
        };

        let is_mm = detect_model_is_multimodal(&model_path, Some("custom/my-vl-model"), None, &[custom], &[]);
        assert!(is_mm, "自定义多模态模型必须判定为 true");
    }

    #[tokio::test]
    async fn test_operation_lock_prevents_concurrent_operations() {
        let detector = Arc::new(HardwareDetector::new(vec![]));
        let compliance = DriverComplianceService::new();
        let cfg = Arc::new(Mutex::new(EngineConfig::default()));
        let proxy = ProxyState::new();
        let coord = EngineCoordinator::new(detector, compliance, vec![], cfg, proxy);

        // 验证并发互斥性
        let lock_guard = coord.operation_lock.try_lock();
        assert!(lock_guard.is_ok(), "首次应成功获取操作锁");

        // 当一个操作在执行中，另一个并发尝试必须被阻断
        let second_try = coord.operation_lock.try_lock();
        assert!(second_try.is_err(), "操作锁生效中，并发操作必须被互斥阻断");
        drop(lock_guard);

        // 释放后可再次获取
        let third_try = coord.operation_lock.try_lock();
        assert!(third_try.is_ok(), "前一操作完成后，后续操作应能正常获取锁");
    }

    #[test]
    fn test_resolve_model_name_by_path_matches_preset() {
        let model_path = PathBuf::from("C:\\Users\\lilun\\AppData\\Roaming\\com.firefly.ai-engine\\models\\hub\\models\\zensignGG\\MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF\\minicpm5_1b_heretic_q4km.gguf");
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let meta_dirs = vec![manifest_dir.join("../build/extraResources/model")];
        let resolved = resolve_model_name_by_path(&model_path, None, &[], &meta_dirs);
        assert_eq!(resolved, Some("MiniCPM5 1B（较好•越狱）".to_string()), "必须正确解析出 MiniCPM5 1B 的友好中文展示名");

        // 验证即使 meta_dirs 为空，兜底逻辑也能正确识别
        let fallback_resolved = resolve_model_name_by_path(&model_path, None, &[], &[]);
        assert_eq!(fallback_resolved, Some("MiniCPM5 1B".to_string()), "空元数据兜底应返回中立模型名称 MiniCPM5 1B");
    }

    #[test]
    fn test_resolve_model_name_i18n_en_us_ja_jp_and_underscore_normalization() {
        let model_path = PathBuf::from("C:\\Users\\test\\models\\zensignGG\\MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF\\minicpm5_1b_heretic_q4km.gguf");
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let meta_dirs = vec![manifest_dir.join("../build/extraResources/model")];

        let zh = resolve_model_name_by_path_with_locale(&model_path, None, &[], &meta_dirs, Some("zh_cn"));
        let en = resolve_model_name_by_path_with_locale(&model_path, None, &[], &meta_dirs, Some("en-US"));
        let ja = resolve_model_name_by_path_with_locale(&model_path, None, &[], &meta_dirs, Some("ja-JP"));

        assert_eq!(zh, Some("MiniCPM5 1B（较好•越狱）".to_string()), "zh_cn 归一后应返回中文展示名");
        assert!(en.is_some() && en != zh, "en-US 应返回英文展示名而非中文: {:?}", en);
        assert!(ja.is_some() && ja != zh, "ja-JP 应返回日文展示名而非中文: {:?}", ja);

        // 验证各类短码与下划线归一
        assert_eq!(normalize_locale("zh_cn"), Some(Locale::ZhCn));
        assert_eq!(normalize_locale("zh"), Some(Locale::ZhCn));
        assert_eq!(normalize_locale("en_GB"), Some(Locale::EnUs));
        assert_eq!(normalize_locale("pt-BR"), Some(Locale::PtPt));
        assert_eq!(normalize_locale("JA_jp"), Some(Locale::JaJp));
    }

    #[test]
    fn test_resolve_model_name_none_empty_fallback_and_config_deser() {
        // 1. EngineConfig 空串反序列化归为 None
        let cfg_empty: EngineConfig = serde_json::from_str(r#"{"language": ""}"#).unwrap();
        assert_eq!(cfg_empty.language, None, "空串 language 必须反序列化为 None");
        let cfg_ws: EngineConfig = serde_json::from_str(r#"{"language": "   "}"#).unwrap();
        assert_eq!(cfg_ws.language, None, "纯空白 language 必须反序列化为 None");
        let cfg_valid: EngineConfig = serde_json::from_str(r#"{"language": "ja-JP"}"#).unwrap();
        assert_eq!(cfg_valid.language.as_deref(), Some("ja-JP"));

        // 2. 回退链：缺失 model_ja-JP.json 时应回退 model_en-US.json，缺失 en-US 再回退 zh-CN
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("model_en-US.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 1B (EN)","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("model_zh-CN.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 1B (ZH)","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();
        let model_path = PathBuf::from("MiniCPM5-1B-heretic-Q4_K_M.gguf");
        let meta_dirs = vec![tmp.path().to_path_buf()];

        assert_eq!(
            resolve_model_name_by_path_with_locale(&model_path, None, &[], &meta_dirs, Some("ja-JP")),
            Some("MiniCPM5 1B (EN)".to_string()),
            "缺失 model_ja-JP.json 应回退 model_en-US.json"
        );
        assert_eq!(
            resolve_model_name_by_path_with_locale(&model_path, None, &[], &meta_dirs, None),
            Some("MiniCPM5 1B (ZH)".to_string()),
            "None 默认优先 zh-CN"
        );
        assert_eq!(
            resolve_model_name_by_path_with_locale(&model_path, None, &[], &meta_dirs, Some("")),
            Some("MiniCPM5 1B (ZH)".to_string()),
            "空串软回退默认优先 zh-CN"
        );
    }

    #[test]
    fn test_resolve_model_name_path_traversal_and_symlink_blocked() {
        // 路径穿越、非法字符、超长字符串与未知语种均必须被 normalize_locale 拒绝
        assert_eq!(normalize_locale(""), None);
        assert_eq!(normalize_locale("../etc/passwd"), None);
        assert_eq!(normalize_locale("..\\model_zh-CN"), None);
        assert_eq!(normalize_locale("en-US/../../secret"), None);
        assert_eq!(normalize_locale("xx-YY"), None);
        assert_eq!(normalize_locale(&"a".repeat(36)), None);

        // 符号链接逃逸校验：若目录内 model_en-US.json 指向目录外文件，必须被 canonicalize 拦截
        let outer = tempfile::tempdir().unwrap();
        let inner = tempfile::tempdir().unwrap();
        let outside_file = outer.path().join("secret.json");
        std::fs::write(
            &outside_file,
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"ESCAPED","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();

        let link_path = inner.path().join("model_en-US.json");
        #[cfg(unix)]
        let symlink_res = std::os::unix::fs::symlink(&outside_file, &link_path);
        #[cfg(windows)]
        let symlink_res = std::os::windows::fs::symlink_file(&outside_file, &link_path);

        if symlink_res.is_ok() {
            let loaded = read_model_meta_json_safely(inner.path(), Locale::EnUs);
            assert!(loaded.is_none(), "指向白名单目录外部的符号链接必须被 canonicalize 拦截");
        }
    }

    #[test]
    fn test_resolve_model_name_snapshot_zero_disk_io() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("model_zh-CN.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 中文快照","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("model_en-US.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 EN Snapshot","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("model_ja-JP.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 JA スナップショット","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();

        let model_path = PathBuf::from("MiniCPM5-1B-heretic-Q4_K_M.gguf");
        let snapshot = Arc::new(ModelNamesSnapshot::precompute(
            &model_path,
            None,
            &[],
            &[tmp.path().to_path_buf()],
        ));

        // 彻底删除磁盘元数据目录，证明后续 O(1) 查表 100% 零磁盘 I/O
        drop(tmp);

        assert_eq!(snapshot.resolve(None), Some("MiniCPM5 中文快照".to_string()));
        assert_eq!(snapshot.resolve(Some(Locale::EnUs)), Some("MiniCPM5 EN Snapshot".to_string()));
        assert_eq!(snapshot.resolve(Some(Locale::JaJp)), Some("MiniCPM5 JA スナップショット".to_string()));
        // 未提供 model_ko-KR.json 时按 D3 预计算已回退 en-US
        assert_eq!(snapshot.resolve(Some(Locale::KoKr)), Some("MiniCPM5 EN Snapshot".to_string()));
    }

    #[test]
    fn resolve_startup_language_handles_cli_env_and_priority() {
        // CLI --lang=<locale> 优先于环境变量
        let args = vec![
            "firefly-ai-engine.exe".to_string(),
            "--silent".to_string(),
            "--lang=en-US".to_string(),
        ];
        assert_eq!(
            resolve_startup_language_with(Some("ja-JP".to_string()), &args),
            Some(Locale::EnUs)
        );

        // CLI 分离形式 --lang <locale>（兼容下划线与大小写）
        let args_split = vec![
            "firefly-ai-engine.exe".to_string(),
            "--lang".to_string(),
            "ja_jp".to_string(),
        ];
        assert_eq!(
            resolve_startup_language_with(None, &args_split),
            Some(Locale::JaJp)
        );

        // 无 CLI 参数时回退 FIREFLY_LANGUAGE 环境变量
        let args_empty = vec!["firefly-ai-engine.exe".to_string(), "--silent".to_string()];
        assert_eq!(
            resolve_startup_language_with(Some("fr-FR".to_string()), &args_empty),
            Some(Locale::FrFr)
        );

        // 非法 CLI 值不污染结果，继续回退合法环境变量
        let args_invalid = vec!["firefly-ai-engine.exe".to_string(), "--lang=xx-INVALID".to_string()];
        assert_eq!(
            resolve_startup_language_with(Some("de-DE".to_string()), &args_invalid),
            Some(Locale::DeDe)
        );

        // 全部缺失或非法时返回 None
        assert_eq!(resolve_startup_language_with(None, &args_empty), None);
        assert_eq!(
            resolve_startup_language_with(Some("invalid".to_string()), &args_invalid),
            None
        );

        // 多次传入 --lang 遵循 CLI 标准 last-wins
        let args_multi = vec![
            "firefly-ai-engine.exe".to_string(),
            "--lang=en-US".to_string(),
            "--lang".to_string(),
            "zh-CN".to_string(),
        ];
        assert_eq!(
            resolve_startup_language_with(None, &args_multi),
            Some(Locale::ZhCn)
        );

        // 孤立 --lang 后紧跟 --lang=en-US 不吞掉后续 flag
        let args_dangling = vec![
            "firefly-ai-engine.exe".to_string(),
            "--lang".to_string(),
            "--lang=en-US".to_string(),
        ];
        assert_eq!(
            resolve_startup_language_with(None, &args_dangling),
            Some(Locale::EnUs)
        );
    }

    #[test]
    fn classify_fallback_downgrade_reason_avoids_bare_dll_false_positive() {
        use crate::hardware::DowngradeReason;

        // 正常包含 .dll / cuda / room / bloom 路径的常规错误严禁误判为 DllMissing / GpuDriverOutdated / GpuOom
        assert_eq!(
            classify_fallback_downgrade_reason(
                "0.00.162.357 I load_backend: loaded RPC backend from C:\\engines\\ggml-rpc.dll"
            ),
            DowngradeReason::Unknown
        );
        assert_eq!(
            classify_fallback_downgrade_reason(
                "0.00.162.357 I load_backend: loaded CUDA backend from C:\\engines\\ggml-cuda.dll"
            ),
            DowngradeReason::Unknown
        );
        assert_eq!(
            classify_fallback_downgrade_reason("llama-server-cuda.exe: port already in use"),
            DowngradeReason::Unknown
        );
        assert_eq!(
            classify_fallback_downgrade_reason("no room left on device for bloom-7b cache"),
            DowngradeReason::Unknown
        );
        assert_eq!(
            classify_fallback_downgrade_reason("timeout waiting for PScript5.dll metadata"),
            DowngradeReason::Unknown
        );

        // 真实缺 DLL / 结构化错误码准确归类为 DllMissing
        assert_eq!(
            classify_fallback_downgrade_reason("[I18N:GUARD_MISSING_DLL]"),
            DowngradeReason::DllMissing
        );
        assert_eq!(
            classify_fallback_downgrade_reason("cannot find cublas64_12.dll"),
            DowngradeReason::DllMissing
        );
        assert_eq!(
            classify_fallback_downgrade_reason("Process exited with 0xC0000135"),
            DowngradeReason::DllMissing
        );

        // 非法指令 / OOM / 驱动过旧（含结构化守卫错误码）
        assert_eq!(
            classify_fallback_downgrade_reason("[I18N:GUARD_ILLEGAL_INSTRUCTION]"),
            DowngradeReason::CpuInstructionUnsupported
        );
        assert_eq!(
            classify_fallback_downgrade_reason("[I18N:GUARD_VRAM_OOM]"),
            DowngradeReason::GpuOom
        );
        assert_eq!(
            classify_fallback_downgrade_reason("[I18N:GUARD_VULKAN_OOM]"),
            DowngradeReason::GpuOom
        );
        assert_eq!(
            classify_fallback_downgrade_reason("[I18N:GUARD_NVIDIA_DRIVER_LOW]"),
            DowngradeReason::GpuDriverOutdated
        );
        assert_eq!(
            classify_fallback_downgrade_reason("CUDA out of memory while loading model"),
            DowngradeReason::GpuOom
        );
        assert_eq!(
            classify_fallback_downgrade_reason("insufficient driver version"),
            DowngradeReason::GpuDriverOutdated
        );

        // 仅引擎不兼容类原因允许拉黑，OOM 与 Unknown 绝不允许拉黑引擎
        assert!(DowngradeReason::GpuDriverOutdated.is_engine_incompatibility());
        assert!(DowngradeReason::DllMissing.is_engine_incompatibility());
        assert!(DowngradeReason::CpuInstructionUnsupported.is_engine_incompatibility());
        assert!(!DowngradeReason::GpuOom.is_engine_incompatibility());
        assert!(!DowngradeReason::Unknown.is_engine_incompatibility());
    }

    #[test]
    fn test_resolve_model_multimodal_declaration_strips_quant_tag_for_minicpm5_15b() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("model_zh-CN.json"),
            r#"{"models":[{"id":"OpenBMB/MiniCPM5-15B-A2.5B-GGUF:Q4_K_M","name":"MiniCPM5-15B-A2.5B（最强）","quantization":"Q4_K_M","isMultiModal":false}]}"#,
        )
        .unwrap();
        let meta_dirs = vec![tmp.path().to_path_buf()];
        let model_path = PathBuf::from(
            "D:\\llama.cpp\\models\\hub\\models\\OpenBMB\\MiniCPM5-15B-A2.5B-GGUF\\MiniCPM5-15B-A2.5B-Q4_K_M.gguf",
        );

        // 即使 active_id 仅为文件名 stem 或 None，也必须剥离 id 中的 :Q4_K_M 后精准命中 isMultiModal: false
        assert_eq!(
            resolve_model_multimodal_declaration(&model_path, Some("MiniCPM5-15B-A2.5B-Q4_K_M"), None, &[], &meta_dirs),
            Some(false)
        );
        assert_eq!(
            resolve_model_multimodal_declaration(&model_path, None, None, &[], &meta_dirs),
            Some(false)
        );
        assert_eq!(
            resolve_model_name_by_path(&model_path, None, &[], &meta_dirs),
            Some("MiniCPM5-15B-A2.5B（最强）".to_string())
        );
    }

    #[test]
    fn test_scan_mmproj_rejects_unrelated_root_mmproj_and_mismatched_dim() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path();
        let sub_dir = models_dir
            .join("hub")
            .join("models")
            .join("OpenBMB")
            .join("MiniCPM5-15B-A2.5B-GGUF");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let model_path = sub_dir.join("MiniCPM5-15B-A2.5B-Q4_K_M.gguf");
        let root_mmproj = models_dir.join("PaddleOCR-VL-1.8-GGUF-mmproj.gguf");

        let build_mmproj_gguf = |proj_dim: u32| -> Vec<u8> {
            let mut data = Vec::new();
            data.extend_from_slice(b"GGUF");
            data.extend_from_slice(&3u32.to_le_bytes());
            data.extend_from_slice(&1u64.to_le_bytes());
            data.extend_from_slice(&2u64.to_le_bytes());
            let write_str = |buf: &mut Vec<u8>, s: &str| {
                buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
                buf.extend_from_slice(s.as_bytes());
            };
            write_str(&mut data, "general.architecture");
            data.extend_from_slice(&8u32.to_le_bytes());
            write_str(&mut data, "clip");
            write_str(&mut data, "clip.vision.projection_dim");
            data.extend_from_slice(&4u32.to_le_bytes());
            data.extend_from_slice(&proj_dim.to_le_bytes());
            data
        };

        std::fs::write(&root_mmproj, build_mmproj_gguf(1024)).unwrap();

        // 场景 1：根目录存在唯一无关 mmproj，子目录模型绝不可跨层级盲挂
        let all_ggufs = vec![
            (model_path.clone(), "MiniCPM5-15B-A2.5B-Q4_K_M.gguf".to_string()),
            (root_mmproj.clone(), "PaddleOCR-VL-1.8-GGUF-mmproj.gguf".to_string()),
        ];
        assert_eq!(
            scan_mmproj_candidate(&all_ggufs, &model_path, models_dir, Some(2048)),
            None,
            "子目录模型绝不可盲挂根目录无关 mmproj"
        );
        assert_eq!(
            scan_mmproj_candidate(&all_ggufs, &model_path, models_dir, None),
            None,
            "即便未解析 n_embd，子目录模型也不得盲挂根目录无关 mmproj"
        );

        // 场景 2：同目录混入维度不匹配的 mmproj (1024 vs 2048) 必须被维度门禁拒绝
        let bad_same_dir_mmproj = sub_dir.join("mmproj-wrong-1024.gguf");
        std::fs::write(&bad_same_dir_mmproj, build_mmproj_gguf(1024)).unwrap();
        let ggufs_bad = vec![
            (model_path.clone(), "MiniCPM5-15B-A2.5B-Q4_K_M.gguf".to_string()),
            (bad_same_dir_mmproj.clone(), "mmproj-wrong-1024.gguf".to_string()),
        ];
        assert_eq!(
            scan_mmproj_candidate(&ggufs_bad, &model_path, models_dir, Some(2048)),
            None,
            "projection_dim=1024 与主模型 n_embd=2048 不匹配时必须拒绝挂载"
        );

        // 场景 3：同目录同时有错误维度 (1024) 与正确维度 (2048) 时，应精准跳过错误的并选中 2048
        let good_same_dir_mmproj = sub_dir.join("mmproj-right-2048.gguf");
        std::fs::write(&good_same_dir_mmproj, build_mmproj_gguf(2048)).unwrap();
        let ggufs_mixed = vec![
            (model_path.clone(), "MiniCPM5-15B-A2.5B-Q4_K_M.gguf".to_string()),
            (bad_same_dir_mmproj.clone(), "mmproj-wrong-1024.gguf".to_string()),
            (good_same_dir_mmproj.clone(), "mmproj-right-2048.gguf".to_string()),
        ];
        assert_eq!(
            scan_mmproj_candidate(&ggufs_mixed, &model_path, models_dir, Some(2048)),
            Some(good_same_dir_mmproj.to_string_lossy().to_string()),
            "维度门禁应跳过 1024 并选中匹配的 2048 mmproj"
        );
    }

    /// AC-7(Rust): `EngineStatus` 在两字段为 `None` 时跳过序列化（100% 向后兼容），为 `Some` 时正常透传
    #[test]
    fn test_engine_status_optional_fault_fields_serialization() {
        let base_hardware = HardwareSummary {
            gpu_name: "RTX 4090".to_string(),
            total_vram_gb: 24.0,
            used_vram_gb: None,
            best_tier: "cuda".to_string(),
            current_tier: "cuda".to_string(),
            is_integrated: false,
            cpu_cores: Some(16),
            cpu_threads: Some(32),
            os_platform: Some("windows".to_string()),
            total_ram_gb: Some(64.0),
            used_ram_gb: None,
            has_avx2: Some(true),
            has_avx: Some(true),
        };

        let healthy = EngineStatus {
            status: "ready".to_string(),
            pid: 1001,
            instance_id: "inst-1".to_string(),
            revision: 1,
            user_data_dir: "C:\\data".to_string(),
            language: Some("zh-CN".to_string()),
            active_backend: "cuda".to_string(),
            current_model: None,
            current_model_name: None,
            active_language_model: None,
            active_embedding_model: None,
            models_dir: "C:\\models".to_string(),
            port: 38400,
            vram_usage_mb: None,
            hardware: base_hardware.clone(),
            downgrade_info: None,
            runtime_params: None,
            last_error: None,
            last_error_code: None,
            last_stderr_tail: None,
            arbiter: None,
            wemm: wemm_runner::EngineSseWeMMSummary::default(),
        };

        let healthy_json = serde_json::to_value(&healthy).expect("序列化健康状态失败");
        let healthy_obj = healthy_json.as_object().expect("应序列化为 JSON 对象");
        assert!(
            !healthy_obj.contains_key("last_error_code"),
            "None 时不应序列化 last_error_code 键"
        );
        assert!(
            !healthy_obj.contains_key("last_stderr_tail"),
            "None 时不应序列化 last_stderr_tail 键"
        );

        let failed = EngineStatus {
            status: "error".to_string(),
            last_error: Some("[I18N:GUARD_VRAM_OOM]".to_string()),
            last_error_code: Some("GUARD_VRAM_OOM".to_string()),
            last_stderr_tail: Some("CUDA out of memory".to_string()),
            ..healthy
        };
        let failed_json = serde_json::to_value(&failed).expect("序列化异常状态失败");
        assert_eq!(failed_json["last_error_code"], "GUARD_VRAM_OOM");
        assert_eq!(failed_json["last_stderr_tail"], "CUDA out of memory");
    }

    /// AC-7(Rust): 仅在 `"error"` 态从 `ProcessGuard` 映射填充故障字段，`starting`/`ready`/`stopped` 均返回 `None`
    #[tokio::test]
    async fn test_collect_status_fault_fields_only_populates_in_error_state() {
        let guard = ProcessGuard::new(DriverComplianceService::new());
        guard
            .append_log("[stderr] ggml_cuda_init: CUDA out of memory".to_string())
            .await;
        guard.set_last_error("[I18N:GUARD_VRAM_OOM]").await;

        let (code_err, tail_err) = collect_status_fault_fields(&guard, "error").await;
        assert_eq!(code_err.as_deref(), Some("GUARD_VRAM_OOM"));
        assert_eq!(
            tail_err.as_deref(),
            Some("ggml_cuda_init: CUDA out of memory")
        );

        for non_error_status in ["starting", "ready", "processing", "stopped", "stopping"] {
            let (code, tail) = collect_status_fault_fields(&guard, non_error_status).await;
            assert_eq!(code, None, "{} 态不应填充 last_error_code", non_error_status);
            assert_eq!(tail, None, "{} 态不应填充 last_stderr_tail", non_error_status);
        }
    }
}

/// 启动失败回退原因分类：优先匹配结构化守卫错误码，其余统一委托
/// `DriverComplianceService::classify_error` 权威规则，杜绝裸 `.dll` / `cuda` / `oom` 宽泛子串误判。
pub(crate) fn classify_fallback_downgrade_reason(
    start_err: &str,
) -> crate::hardware::DowngradeReason {
    let err_lower = start_err.to_lowercase();
    if err_lower.contains("guard_vram_oom") || err_lower.contains("guard_vulkan_oom") {
        return crate::hardware::DowngradeReason::GpuOom;
    }
    if err_lower.contains("guard_nvidia_driver_low") {
        return crate::hardware::DowngradeReason::GpuDriverOutdated;
    }
    if err_lower.contains("missing_dll") {
        return crate::hardware::DowngradeReason::DllMissing;
    }
    if err_lower.contains("illegal_instruction") {
        return crate::hardware::DowngradeReason::CpuInstructionUnsupported;
    }
    crate::hardware::DriverComplianceService::classify_error(start_err)
        .unwrap_or(crate::hardware::DowngradeReason::Unknown)
}

/// 临时图片受控目录 500MB LRU 淘汰清理器 (Issue 06 AC 2)
pub fn clean_image_cache_lru(cache_dir: &std::path::Path, max_bytes: u64) -> std::io::Result<u64> {
    if !cache_dir.exists() {
        return Ok(0);
    }

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;

    for entry in std::fs::read_dir(cache_dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_file() {
            let size = metadata.len();
            total_bytes += size;
            let modified = metadata.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            entries.push((entry.path(), size, modified));
        }
    }

    if total_bytes <= max_bytes {
        return Ok(0);
    }

    // 按修改时间升序排列（最旧的排在前面优先删除）
    entries.sort_by_key(|(_, _, modified)| *modified);

    let mut deleted_bytes = 0u64;
    for (path, size, _) in entries {
        if total_bytes.saturating_sub(deleted_bytes) <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            deleted_bytes += size;
        }
    }

    tracing::debug!("[LRU 缓存清理] 成功回收临时图片占用: {} MB", deleted_bytes / (1024 * 1024));
    Ok(deleted_bytes)
}

/// 翻译侧车显存回收生命周期状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslationSidecarState {
    Idle,
    Running,
    Stopping,
    DegradedReclaimPending,
}

/// `POST /api/model-broker/stop-translation` 执行结果
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslationSidecarStopReport {
    pub stopped: bool,
    pub reclaimed: bool,
    pub attempts: u32,
    pub state: TranslationSidecarState,
    pub vram_delta_mb: Option<i64>,
    pub detail: String,
}

/// 严格分流伴随加速模型路径：`dspark_path`（仅 `dspark`）与 `draft_path`（`draft`/`mtp`/`assistant`），
/// 并校验物理文件存在性，不存在时优雅降级为 `None`。
pub fn classify_companion_draft_paths(
    model_path: &std::path::Path,
    all_ggufs: &[(PathBuf, String)],
) -> (Option<String>, Option<String>) {
    let parent_dir = model_path.parent();
    let is_quant_tag = |seg: &str| {
        let s = seg.to_uppercase();
        (s.starts_with('Q') && s.chars().nth(1).map_or(false, |c| c.is_ascii_digit()))
            || (s.starts_with("IQ") && s.chars().nth(2).map_or(false, |c| c.is_ascii_digit()))
            || s == "UD"
            || s.starts_with("UD_")
            || s == "F16"
            || s == "F32"
            || s == "BF16"
            || s == "GGUF"
    };
    let stem_prefix = model_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| {
            let clean = s.split(':').next().unwrap_or(s);
            let parts: Vec<&str> = clean
                .split('-')
                .filter(|seg| !is_quant_tag(seg))
                .take(3)
                .collect();
            parts.join("-").to_lowercase()
        });

    let find_matching = |predicate: fn(&str) -> bool| -> Option<String> {
        all_ggufs
            .iter()
            .find(|(p, name)| {
                let n_lower = name.to_lowercase();
                predicate(&n_lower)
                    && !n_lower.contains("mmproj")
                    && p != model_path
                    && p.parent() == parent_dir
                    && p.exists()
            })
            .or_else(|| {
                all_ggufs.iter().find(|(p, name)| {
                    let n_lower = name.to_lowercase();
                    if !predicate(&n_lower) || n_lower.contains("mmproj") || p == model_path || !p.exists() {
                        return false;
                    }
                    let local_scope = format!(
                        "{}/{}",
                        p.parent()
                            .and_then(|d| d.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or(""),
                        name
                    )
                    .to_lowercase();
                    stem_prefix
                        .as_ref()
                        .map_or(false, |prefix| !prefix.is_empty() && local_scope.contains(prefix))
                })
            })
            .map(|(p, _)| p.to_string_lossy().to_string())
    };

    let dspark_path = find_matching(|n| n.contains("dspark"));
    let draft_path = find_matching(|n| {
        !n.contains("dspark") && (n.contains("draft") || n.contains("mtp") || n.contains("assistant"))
    });

    (dspark_path, draft_path)
}

/// 探测给定 `llama-server` 二进制是否支持 `--device` 参数（结果按路径进程内缓存）。
/// 老版本二进制不支持时返回 `false`，由调用方优雅回退仅 `--n-gpu-layers 0`。
pub fn engine_supports_device_flag(engine_bin: &std::path::Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex as StdMutex, OnceLock};

    static CACHE: OnceLock<StdMutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| StdMutex::new(HashMap::new()));

    if let Ok(guard) = cache.lock() {
        if let Some(&cached) = guard.get(engine_bin) {
            return cached;
        }
    }

    let mut cmd = std::process::Command::new(engine_bin);
    cmd.arg("--help");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let supported = match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            stdout.contains("--device") || stderr.contains("--device")
        }
        Err(_) => false,
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(engine_bin.to_path_buf(), supported);
    }
    supported
}

#[cfg(test)]
mod lane_b_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    struct StubLangBackend;

    impl crate::hardware::LanguageWorkerBackend for StubLangBackend {
        async fn current_running_baseline(&self) -> Option<crate::hardware::RestoreBaseline> {
            None
        }

        async fn default_general_baseline(&self) -> Option<crate::hardware::RestoreBaseline> {
            None
        }

        fn in_flight_request_count(&self) -> usize {
            0
        }

        async fn drain_in_flight_requests(&self, _timeout: Duration) {}

        async fn stop_language_worker(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn start_and_verify_language_worker(
            &self,
            target_model: &str,
            _launch_profile: &LaunchProfile,
            _is_temporary: bool,
        ) -> Result<String, String> {
            Ok(target_model.to_string())
        }

        async fn notify_status_changed(&self) {}
    }

    fn make_test_coordinator() -> Arc<EngineCoordinator> {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().to_path_buf();
        std::mem::forget(dir);
        let hardware = Arc::new(HardwareDetector::new(vec![]));
        let compliance = DriverComplianceService::new();
        let mut cfg = EngineConfig::default();
        cfg.data_dir = data_dir;
        let config = Arc::new(Mutex::new(cfg));
        let proxy_state = ProxyState::new();
        EngineCoordinator::new(hardware, compliance, vec![], config, proxy_state)
    }

    #[test]
    fn test_classify_companion_draft_paths_separates_dspark_and_draft_with_existence_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main_model = dir.path().join("Qwen3-7B-Q4_K_M.gguf");
        let dspark_file = dir.path().join("Qwen3-7B-dspark.gguf");
        let draft_file = dir.path().join("Qwen3-7B-draft-Q4_K_M.gguf");
        let missing_draft = dir.path().join("Qwen3-7B-assistant.gguf");

        std::fs::write(&main_model, b"main").unwrap();
        std::fs::write(&dspark_file, b"dspark").unwrap();
        std::fs::write(&draft_file, b"draft").unwrap();

        let all_ggufs = vec![
            (main_model.clone(), "Qwen3-7B-Q4_K_M.gguf".to_string()),
            (dspark_file.clone(), "Qwen3-7B-dspark.gguf".to_string()),
            (draft_file.clone(), "Qwen3-7B-draft-Q4_K_M.gguf".to_string()),
        ];

        let (dspark, draft) = classify_companion_draft_paths(&main_model, &all_ggufs);
        assert_eq!(dspark.as_deref(), Some(dspark_file.to_string_lossy().as_ref()));
        assert_eq!(draft.as_deref(), Some(draft_file.to_string_lossy().as_ref()));

        let missing_only = vec![
            (main_model.clone(), "Qwen3-7B-Q4_K_M.gguf".to_string()),
            (missing_draft, "Qwen3-7B-assistant.gguf".to_string()),
        ];
        let (dspark2, draft2) = classify_companion_draft_paths(&main_model, &missing_only);
        assert!(dspark2.is_none());
        assert!(draft2.is_none());
    }

    #[tokio::test]
    async fn test_stopping_state_serializes_p0_admit_and_times_out_with_409() {
        let coord = make_test_coordinator();

        *coord.translation_lifecycle.lock().await = TranslationSidecarState::Stopping;
        let err = coord
            .wait_for_translation_stop_drain(Duration::from_millis(60))
            .await
            .expect_err("Stopping 超时应返回 409 EngineBusy");
        assert_eq!(err.http_status_code(), 409);

        let coord_bg = coord.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            *coord_bg.translation_lifecycle.lock().await = TranslationSidecarState::Idle;
            coord_bg.translation_state_notify.notify_waiters();
        });
        coord
            .wait_for_translation_stop_drain(Duration::from_millis(300))
            .await
            .expect("Stopping 在短队列内恢复 Idle 应放行");
    }

    #[tokio::test]
    async fn test_stop_translation_active_lease_rejects_with_409_and_idle_fast_path() {
        let coord = make_test_coordinator();

        let idle_report = coord
            .stop_translation_sidecar_with_probe(3, Duration::from_millis(5), |_| async { (false, None) })
            .await
            .expect("already stopped should succeed");
        assert!(idle_report.stopped);
        assert!(idle_report.reclaimed);
        assert_eq!(idle_report.state, TranslationSidecarState::Idle);

        let backend = StubLangBackend;
        let lease_req = crate::hardware::AcquireModelSlotRequest {
            holder: "subtitle-live-session".to_string(),
            target_model: "hy-mt3".to_string(),
            priority: crate::hardware::ModelSlotPriority::Foreground,
            is_temporary: true,
            lease_ttl_secs: Some(30),
            allow_nested_override: false,
            launch_profile: LaunchProfile::default(),
            allow_coexist: false,
            suspend_only: false,
        };
        coord
            .arbiter
            .model_broker()
            .acquire_model_slot(lease_req, &backend)
            .await
            .expect("stub lease acquire should succeed");
        let active_err = coord
            .stop_translation_sidecar_with_probe(3, Duration::from_millis(5), |_| async { (true, Some(0)) })
            .await
            .expect_err("活跃字幕租约存在时必须拒绝停机");
        assert_eq!(active_err.http_status_code(), 409);
        assert!(active_err.to_string().contains("ERR_SUBTITLE_ACTIVE"));
        let _ = coord
            .arbiter
            .model_broker()
            .release_model_slot("subtitle-live-session", &backend)
            .await;
    }

    #[tokio::test]
    async fn test_stop_translation_prove_reclaim_false_bounded_retries_and_keeps_degraded_state() {
        let coord = make_test_coordinator();
        let probe_calls = Arc::new(AtomicU32::new(0));
        let probe_calls_ref = probe_calls.clone();

        let report = coord
            .stop_translation_sidecar_with_probe_inner(
                3,
                Duration::from_millis(5),
                Some(42424),
                move |_pid| {
                    let calls = probe_calls_ref.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        (false, Some(0))
                    }
                },
            )
            .await
            .expect("bounded retry failure should return degraded report, not error");

        assert_eq!(probe_calls.load(Ordering::SeqCst), 3);
        assert_eq!(report.attempts, 3);
        assert!(!report.reclaimed);
        assert_eq!(report.state, TranslationSidecarState::DegradedReclaimPending);
        assert!(report.detail.contains("gpu:heavy"));
        assert_eq!(
            *coord.translation_lifecycle.lock().await,
            TranslationSidecarState::DegradedReclaimPending
        );

        // Second attempt WITHOUT pid_override must NOT hit idle fast path while DegradedReclaimPending:
        // it must reuse the saved pending_reclaim_translation_pid and re-verify via prove_reclaim!
        let recover_calls = Arc::new(AtomicU32::new(0));
        let recover_calls_ref = recover_calls.clone();
        let recovered = coord
            .stop_translation_sidecar_with_probe(
                3,
                Duration::from_millis(5),
                move |pid| {
                    let calls = recover_calls_ref.clone();
                    async move {
                        assert_eq!(pid, 42424, "DegradedReclaimPending 重试必须复用待回收 PID");
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        (n >= 2, Some(-1400))
                    }
                },
            )
            .await
            .expect("recovery should succeed");

        assert_eq!(recovered.attempts, 2);
        assert!(recovered.reclaimed);
        assert_eq!(recovered.state, TranslationSidecarState::Idle);
    }

    #[tokio::test]
    async fn test_prepare_engine_switch_returns_err_engine_busy_when_inflight_not_drained() {
        let coord = make_test_coordinator();
        coord.active_requests.store(1, Ordering::SeqCst);
        let err = coord
            .prepare_engine_switch(Duration::from_millis(40))
            .await
            .expect_err("在途请求未排空时必须返回 ERR_ENGINE_BUSY");
        assert!(err.to_string().contains("ERR_ENGINE_BUSY"));
        coord.active_requests.store(0, Ordering::SeqCst);
    }
}
