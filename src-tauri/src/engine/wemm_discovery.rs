// engine/wemm_discovery.rs
// WeMM Spec v1.11.1 §2.2 / §3.2 / §3.4 (Tickets 01 & 02):
// - 外部 WeMM C++ 子进程端口物理隔离（38420..=38439 / 38440..=38459）
// - 显式环境变量白名单（剥离 FIREFLY_ENGINE_TOKEN，内置 ffmpeg 置 PATH 首位）
// - 双二进制精确音频 CLI 参数构造（--audio-gguf vs --audio-proj）
// - `/health` 全字段鉴证与慢盘冷加载超时（30s 进度停滞 / 300s 绝对上限）
// - `userData/run/wemm-{embed,video}-config.json` 原子写入、PID+instanceId 归属自删与孤儿自愈
// - `WeMMModelManifestV1` O(1) stat 级只读就绪探针（严禁计算 SHA-256，无陈旧缓存）

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::engine::wemm_runner::{WeMMServerSlot, ENGINE_TOKEN_ENV_VAR};
use crate::hardware::ManagedProcessHandle;

/// `wemm-embed-server` 端口滑动区间（共 20 个端口）
pub const WEMM_EMBED_PORT_START: u16 = 38420;
pub const WEMM_EMBED_PORT_END: u16 = 38439;
pub const WEMM_EMBED_PORT_ENV: &str = "WEMM_EMBED_PORT";

/// `wemm-video-server` 端口滑动区间（共 20 个端口）
pub const WEMM_VIDEO_PORT_START: u16 = 38440;
pub const WEMM_VIDEO_PORT_END: u16 = 38459;
pub const WEMM_VIDEO_PORT_ENV: &str = "WEMM_VIDEO_PORT";

/// `/health` 协议版本号（硬门禁 `apiVersion === 1`）
pub const WEMM_HEALTH_API_VERSION: u32 = 1;

/// `/health` 加载期进度停滞超时（有 `progress` 时生效）
pub const WEMM_HEALTH_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// `/health` 加载期绝对上限（缺省 `progress` 时自动退化为此上限）
pub const WEMM_HEALTH_MAX_TIMEOUT: Duration = Duration::from_secs(300);

/// `/health` 默认轮询间隔
pub const WEMM_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Windows 文件锁重命名退避序列（毫秒）
const RENAME_BACKOFF_MS: [u64; 5] = [20, 40, 80, 160, 320];

/// 允许透传给 WeMM C++ 子进程的显式环境变量白名单（全大写规范，Windows 下忽略大小写匹配）
const CHILD_ENV_WHITELIST: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "COMSPEC",
    "LOCALAPPDATA",
    "APPDATA",
    "CUDA_VISIBLE_DEVICES",
    "VK_ICD_FILENAMES",
    "GGML_VK_VISIBLE_DEVICES",
];

/// WeMM 计算后端类型（与 Spec §3.2 `WeMMComputeBackend` 对齐）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeMMComputeBackend {
    Vulkan,
    Cuda,
}

impl WeMMComputeBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            WeMMComputeBackend::Vulkan => "vulkan",
            WeMMComputeBackend::Cuda => "cuda",
        }
    }
}

/// `userData/run/wemm-{embed,video}-config.json` 服务发现契约（Spec §3.2）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeMMDiscoveryConfig {
    pub schema_version: u32,
    pub service: String,
    pub host: String,
    pub port: u16,
    pub base_url: String,
    pub pid: u32,
    pub instance_id: String,
    pub revision: u64,
    pub started_at: String,
    pub slot: String,
    pub backend: WeMMComputeBackend,
    pub user_data_dir: String,
}

impl WeMMDiscoveryConfig {
    pub fn new(
        slot: WeMMServerSlot,
        backend: WeMMComputeBackend,
        port: u16,
        pid: u32,
        instance_id: String,
        revision: u64,
        user_data_dir: String,
    ) -> Self {
        Self {
            schema_version: 1,
            service: slot.server_name().to_string(),
            host: "127.0.0.1".to_string(),
            port,
            base_url: format!("http://127.0.0.1:{}", port),
            pid,
            instance_id,
            revision,
            started_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            slot: slot.discovery_slot().to_string(),
            backend,
            user_data_dir,
        }
    }
}

/// 返回指定槽位的服务发现文件绝对路径：`<userData>/run/wemm-{embed,video}-config.json`
pub fn wemm_discovery_file_path(user_data_dir: &Path, slot: WeMMServerSlot) -> PathBuf {
    user_data_dir.join("run").join(slot.discovery_file_name())
}

/// 原子写入 `wemm-{embed,video}-config.json`（同目录临时文件 + Windows 锁退避 rename）
pub fn write_wemm_discovery_file_atomic(
    user_data_dir: &Path,
    slot: WeMMServerSlot,
    payload: &WeMMDiscoveryConfig,
) -> Result<PathBuf> {
    if user_data_dir.as_os_str().is_empty() {
        anyhow::bail!("user_data_dir 为空，跳过写入 WeMM 服务发现文件");
    }

    let target_path = wemm_discovery_file_path(user_data_dir, slot);
    let run_dir = target_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("无法解析 WeMM 发现文件父目录: {:?}", target_path))?;

    std::fs::create_dir_all(run_dir)?;

    let tmp_path = run_dir.join(format!(
        "{}.tmp.{}.{}",
        slot.discovery_file_name(),
        payload.pid,
        uuid::Uuid::new_v4()
    ));
    let json_bytes = serde_json::to_vec_pretty(payload)?;
    std::fs::write(&tmp_path, json_bytes)?;

    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..=RENAME_BACKOFF_MS.len() {
        match std::fs::rename(&tmp_path, &target_path) {
            Ok(()) => {
                debug!("WeMM 服务发现文件已原子写入: {:?}", target_path);
                return Ok(target_path);
            }
            Err(e) => {
                last_err = Some(e);
                if let Some(&delay_ms) = RENAME_BACKOFF_MS.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
            }
        }
    }

    let _ = std::fs::remove_file(&tmp_path);
    let err_msg = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "unknown rename error".to_string());
    warn!(
        "原子写入 WeMM 服务发现文件失败（已重试 {} 次）: target={:?}, err={}",
        RENAME_BACKOFF_MS.len(),
        target_path,
        err_msg
    );
    Err(anyhow::anyhow!(
        "原子替换 WeMM 服务发现文件失败 {:?}: {}",
        target_path,
        err_msg
    ))
}

fn is_retryable_remove_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    if matches!(e.raw_os_error(), Some(5) | Some(32)) {
        return true;
    }
    false
}

/// 停机/释放租约自清理：仅当发现文件内 `pid == expected_pid` 且 `instanceId == expected_instance_id` 时删除。
/// 防止误删随后新启动实例写出的发现文件。
pub fn remove_wemm_discovery_file_if_owned(
    user_data_dir: &Path,
    slot: WeMMServerSlot,
    expected_pid: u32,
    expected_instance_id: &str,
) -> bool {
    if user_data_dir.as_os_str().is_empty() {
        return false;
    }

    let target_path = wemm_discovery_file_path(user_data_dir, slot);
    let retry_delays = &RENAME_BACKOFF_MS[..3];

    for attempt in 0..=retry_delays.len() {
        let content = match std::fs::read_to_string(&target_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) if is_retryable_remove_error(&e) => {
                if let Some(&delay_ms) = retry_delays.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    continue;
                }
                return false;
            }
            Err(_) => return false,
        };

        let parsed: serde_json::Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(_) => return false,
        };

        let file_pid = parsed.get("pid").and_then(|v| v.as_u64());
        let file_instance = parsed.get("instanceId").and_then(|v| v.as_str());
        if file_pid != Some(expected_pid as u64) || file_instance != Some(expected_instance_id) {
            debug!(
                "WeMM 发现文件归属不匹配 (file_pid={:?}, expected_pid={}, file_inst={:?}, expected_inst={})，跳过自删",
                file_pid, expected_pid, file_instance, expected_instance_id
            );
            return false;
        }

        match std::fs::remove_file(&target_path) {
            Ok(()) => {
                debug!(
                    "已自删当前实例 WeMM 发现文件 (slot={:?}, pid={}, instanceId={})",
                    slot, expected_pid, expected_instance_id
                );
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) if is_retryable_remove_error(&e) => {
                if let Some(&delay_ms) = retry_delays.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    continue;
                }
                return false;
            }
            Err(_) => return false,
        }
    }

    false
}

/// 进程存活探活三态（严格区分存活、已死与权限受限）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLiveness {
    Alive,
    Dead,
    /// 例如 Windows `ERROR_ACCESS_DENIED (5)` 或 Unix `EPERM`：保守视为存活，严禁误回收
    AccessDenied,
}

/// 跨平台探测指定 PID 存活性（`ERROR_ACCESS_DENIED` 返回 `AccessDenied`，绝不误判已死）
pub fn probe_pid_liveness(pid: u32) -> ProcessLiveness {
    if pid == 0 {
        return ProcessLiveness::Dead;
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;

        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                let err = GetLastError();
                if err == ERROR_ACCESS_DENIED {
                    return ProcessLiveness::AccessDenied;
                }
                return ProcessLiveness::Dead;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            if ok == 0 {
                return ProcessLiveness::AccessDenied;
            }
            if exit_code == STILL_ACTIVE {
                ProcessLiveness::Alive
            } else {
                ProcessLiveness::Dead
            }
        }
    }

    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            ProcessLiveness::Alive
        } else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ESRCH) => ProcessLiveness::Dead,
                Some(libc::EPERM) => ProcessLiveness::AccessDenied,
                _ => ProcessLiveness::Alive,
            }
        }
    }

    #[cfg(not(any(windows, unix)))]
    {
        ProcessLiveness::Alive
    }
}

/// 清理 `<userData>/run/wemm-{embed,video}-config.json` 中对应 PID 已死的孤儿发现文件
pub fn cleanup_orphan_wemm_discovery_files(user_data_dir: &Path) -> Vec<PathBuf> {
    cleanup_orphan_wemm_discovery_files_with(user_data_dir, probe_pid_liveness)
}

/// 可注入进程探活器的孤儿发现文件清理（供单测确定性验证）
pub fn cleanup_orphan_wemm_discovery_files_with<F>(
    user_data_dir: &Path,
    mut liveness_fn: F,
) -> Vec<PathBuf>
where
    F: FnMut(u32) -> ProcessLiveness,
{
    if user_data_dir.as_os_str().is_empty() {
        return Vec::new();
    }

    let mut removed = Vec::new();
    for slot in [WeMMServerSlot::Embed, WeMMServerSlot::Video] {
        let path = wemm_discovery_file_path(user_data_dir, slot);
        if !path.exists() {
            continue;
        }
        let should_remove = match std::fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(parsed) => {
                    let pid = parsed.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    matches!(liveness_fn(pid), ProcessLiveness::Dead)
                }
                // JSON 损坏的残留发现文件视作孤儿清理
                Err(_) => true,
            },
            Err(_) => false,
        };

        if should_remove {
            if std::fs::remove_file(&path).is_ok() {
                debug!("已清理死 PID 孤儿 WeMM 发现文件: {:?}", path);
                removed.push(path);
            }
        }
    }
    removed
}

/// 探测单个环回端口在 `127.0.0.1` 上当前是否空闲
pub fn is_port_available_on_loopback(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// 计算指定槽位的候选端口列表（严格限定在 `[range_start, range_end]` 内，零越界）。
/// 若环境变量 `WEMM_EMBED_PORT` / `WEMM_VIDEO_PORT` 指定了区间内端口，则优先尝试该端口，其余按升序回绕。
pub fn plan_candidate_ports(slot: WeMMServerSlot, preferred_env_port: Option<u16>) -> Vec<u16> {
    let (start, end) = slot.port_range();
    let mut ports = Vec::with_capacity((end - start + 1) as usize);
    if let Some(pref) = preferred_env_port {
        if pref >= start && pref <= end {
            ports.push(pref);
        }
    }
    for p in start..=end {
        if !ports.contains(&p) {
            ports.push(p);
        }
    }
    ports
}

/// 构造受托管 WeMM 子进程的**显式环境变量白名单**：
/// - 仅透传 `CHILD_ENV_WHITELIST` 中的系统/GPU 必需变量；
/// - 彻底剥离 `FIREFLY_ENGINE_TOKEN` 及其他宿主敏感凭据；
/// - 将桌面端内置 ffmpeg 目录前置至 `PATH` 首位（优先取 `ffmpeg_dir` 参数，其次取 `host_env` 中的 `FIREFLY_FFMPEG_DIR` / `FFMPEG_BIN_DIR`）。
pub fn build_wemm_child_env_whitelist(
    ffmpeg_dir: Option<&Path>,
    host_env: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let mut result: Vec<(String, String)> = Vec::new();
    let mut existing_path: Option<String> = None;

    // 解析内置 ffmpeg 目录（显式参数优先，其次宿主传入的专用环境变量）
    let resolved_ffmpeg_dir: Option<String> = ffmpeg_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().to_string())
        .or_else(|| {
            host_env
                .iter()
                .find(|(k, v)| {
                    (k.eq_ignore_ascii_case("FIREFLY_FFMPEG_DIR")
                        || k.eq_ignore_ascii_case("FFMPEG_BIN_DIR"))
                        && !v.trim().is_empty()
                })
                .map(|(_, v)| v.trim().to_string())
        });

    let mut seen_keys: HashSet<String> = HashSet::new();

    for (k, v) in host_env {
        // 绝对禁止透传宿主鉴权令牌
        if k.eq_ignore_ascii_case(ENGINE_TOKEN_ENV_VAR) {
            continue;
        }
        let upper = k.to_ascii_uppercase();
        if !CHILD_ENV_WHITELIST.contains(&upper.as_str()) {
            continue;
        }
        if upper == "PATH" {
            existing_path = Some(v.clone());
            continue;
        }
        if seen_keys.insert(upper) {
            result.push((k.clone(), v.clone()));
        }
    }

    // 构造 PATH：内置 ffmpeg 目录强置首位
    let path_sep = if cfg!(windows) { ";" } else { ":" };
    let final_path = match (resolved_ffmpeg_dir, existing_path) {
        (Some(ff), Some(cur)) if !cur.is_empty() => format!("{}{}{}", ff, path_sep, cur),
        (Some(ff), _) => ff,
        (None, Some(cur)) => cur,
        (None, None) => String::new(),
    };
    if !final_path.is_empty() {
        result.push(("PATH".to_string(), final_path));
    }

    // 禁用 Windows 崩溃弹窗
    result.push(("WER_DONT_SHOW_UI".to_string(), "1".to_string()));
    result
}

/// 构造 WeMM 常驻 C++ Server CLI 参数（严格区分双二进制音频标志与必填 `--mmproj` / `--instance-id` / `--parent-pid`；
/// 当 `audio_path` 为 `None` 时省略音频投影权重参数，使 `wemm-video-server` 以纯视觉模式启动，节省 ~2 GiB 显存）
pub fn build_wemm_server_args(
    slot: WeMMServerSlot,
    port: u16,
    model_path: &Path,
    mmproj_path: &Path,
    audio_path: Option<&Path>,
    instance_id: &str,
    parent_pid: u32,
) -> Vec<String> {
    let mut args = vec![
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
        "--model".to_string(),
        model_path.to_string_lossy().to_string(),
        "--mmproj".to_string(),
        mmproj_path.to_string_lossy().to_string(),
    ];
    if let Some(audio) = audio_path {
        args.push(slot.audio_cli_flag().to_string());
        args.push(audio.to_string_lossy().to_string());
    }
    args.push("--instance-id".to_string());
    args.push(instance_id.to_string());
    args.push("--parent-pid".to_string());
    args.push(parent_pid.to_string());

    match slot {
        WeMMServerSlot::Embed => {
            args.push("--embeddings".to_string());
            args.push("--ubatch-size".to_string());
            args.push("512".to_string());
        }
        WeMMServerSlot::Video => {
            // Stage 3 固定关闭 Thinking 模式（Instruct 直出 JSON）
            args.push("--reasoning-budget".to_string());
            args.push("0".to_string());
            args.push("--ubatch-size".to_string());
            args.push("512".to_string());
        }
    }

    args
}

/// `/health` 响应载荷（Spec §2.2 / §3.4）
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeMMHealthResponse {
    pub status: String,
    pub api_version: Option<u32>,
    pub slot: Option<String>,
    pub backend: Option<String>,
    pub instance_id: Option<String>,
    pub progress: Option<f64>,
}

/// `/health` 轮询配置（测试可覆盖缩短超时）
#[derive(Debug, Clone, Copy)]
pub struct HealthPollConfig {
    pub poll_interval: Duration,
    pub stall_timeout: Duration,
    pub max_timeout: Duration,
}

impl Default for HealthPollConfig {
    fn default() -> Self {
        Self {
            poll_interval: WEMM_HEALTH_POLL_INTERVAL,
            stall_timeout: WEMM_HEALTH_STALL_TIMEOUT,
            max_timeout: WEMM_HEALTH_MAX_TIMEOUT,
        }
    }
}

/// `/health` 启动等待失败分类（精确区分可滑端口重试、超时限次重试与立即快败）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthWaitFailure {
    /// 端口绑定冲突或端口被其他实例占用（允许在 20 端口段内递增重试）
    PortBindConflict(String),
    /// 加载超时（进度停滞 30s 或 300s 绝对上限；至多重试 1 次即置 `WEMM_START_FAILED`）
    Timeout(String),
    /// 非端口绑定致命失败（如 `0xc0000135` 缺 DLL、OOM、模型损坏等；立即快败，禁止空转 20 端口）
    FatalNonBind { code: String, message: String },
}

/// Windows 常见非端口绑定致命退出码（缺 DLL / 入口点缺失 / 非法指令 / 访问冲突）
pub fn is_fatal_non_bind_exit_code(code: i32) -> bool {
    const STATUS_DLL_NOT_FOUND: i32 = -1073741515; // 0xC0000135
    const STATUS_ENTRYPOINT_NOT_FOUND: i32 = -1073741511; // 0xC0000139
    const STATUS_ILLEGAL_INSTRUCTION: i32 = -1073741795; // 0xC000001D
    const STATUS_ACCESS_VIOLATION: i32 = -1073741819; // 0xC0000005
    matches!(
        code,
        STATUS_DLL_NOT_FOUND
            | STATUS_ENTRYPOINT_NOT_FOUND
            | STATUS_ILLEGAL_INSTRUCTION
            | STATUS_ACCESS_VIOLATION
    )
}

/// 约定端口绑定冲突专用退出码（如上游服务返回 `98` EADDRINUSE / `48`）
pub fn is_port_bind_conflict_exit_code(code: i32) -> bool {
    matches!(code, 48 | 98 | 10048)
}

/// 校验 `/health` 200 响应是否全字段与预期完全匹配
pub fn validate_health_ok_payload(
    payload: &WeMMHealthResponse,
    expected_slot: WeMMServerSlot,
    expected_backend: WeMMComputeBackend,
    expected_instance_id: &str,
) -> Result<(), String> {
    if payload.status != "ok" {
        return Err(format!("status 期望 ok，实际 {}", payload.status));
    }
    if payload.api_version != Some(WEMM_HEALTH_API_VERSION) {
        return Err(format!(
            "apiVersion 期望 {}，实际 {:?}",
            WEMM_HEALTH_API_VERSION, payload.api_version
        ));
    }
    if payload.slot.as_deref() != Some(expected_slot.discovery_slot()) {
        return Err(format!(
            "slot 期望 {}，实际 {:?}",
            expected_slot.discovery_slot(),
            payload.slot
        ));
    }
    if payload.backend.as_deref() != Some(expected_backend.as_str()) {
        return Err(format!(
            "backend 期望 {}，实际 {:?}",
            expected_backend.as_str(),
            payload.backend
        ));
    }
    if payload.instance_id.as_deref() != Some(expected_instance_id) {
        return Err(format!(
            "instanceId 期望 {}，实际 {:?}",
            expected_instance_id, payload.instance_id
        ));
    }
    Ok(())
}

/// 轮询 `http://127.0.0.1:{port}/health` 直至全字段 200 就绪、进程提前退出或超时
pub async fn poll_wemm_health(
    port: u16,
    expected_slot: WeMMServerSlot,
    expected_backend: WeMMComputeBackend,
    expected_instance_id: &str,
    handle: &dyn ManagedProcessHandle,
    cfg: HealthPollConfig,
    mut on_progress: impl FnMut(f64),
) -> std::result::Result<(), HealthWaitFailure> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .map_err(|e| HealthWaitFailure::FatalNonBind {
            code: "WEMM_START_FAILED".to_string(),
            message: format!("构造 /health HTTP 客户端失败: {}", e),
        })?;

    let url = format!("http://127.0.0.1:{}/health", port);
    let started_at = Instant::now();
    let mut last_progress: Option<f64> = None;
    let mut last_progress_at: Option<Instant> = None;

    loop {
        // 1. 先检查子进程是否已提前退出
        if handle.is_tree_exited() {
            let exit_code = handle.try_exit_code();
            if let Some(code) = exit_code {
                if is_port_bind_conflict_exit_code(code) {
                    return Err(HealthWaitFailure::PortBindConflict(format!(
                        "子进程因端口 {} 绑定冲突退出 (exit_code={})",
                        port, code
                    )));
                }
                if is_fatal_non_bind_exit_code(code) {
                    return Err(HealthWaitFailure::FatalNonBind {
                        code: "WEMM_START_FAILED".to_string(),
                        message: format!(
                            "子进程非端口绑定致命退出 (exit_code=0x{:08x})",
                            code as u32
                        ),
                    });
                }
            }
            // 若退出码未明确标为端口冲突，检查端口是否被他人占用；否则视为非绑定失败立即快败
            if exit_code.is_none() && !is_port_available_on_loopback(port) {
                return Err(HealthWaitFailure::PortBindConflict(format!(
                    "子进程提前退出且端口 {} 已被其他进程占用",
                    port
                )));
            }
            return Err(HealthWaitFailure::FatalNonBind {
                code: "WEMM_START_FAILED".to_string(),
                message: format!("子进程在 /health 就绪前提前退出 (exit_code={:?})", exit_code),
            });
        }

        // 2. 检查绝对超时上限（300s）
        if started_at.elapsed() >= cfg.max_timeout {
            return Err(HealthWaitFailure::Timeout(format!(
                "等待 /health 就绪超过绝对上限 {:?}",
                cfg.max_timeout
            )));
        }

        // 3. 发起 /health 探针请求
        match client.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status == reqwest::StatusCode::OK {
                    let body = resp.json::<WeMMHealthResponse>().await.map_err(|e| {
                        HealthWaitFailure::PortBindConflict(format!(
                            "端口 {} /health 返回非预期 JSON（疑似端口被其他服务占用）: {}",
                            port, e
                        ))
                    })?;
                    match validate_health_ok_payload(
                        &body,
                        expected_slot,
                        expected_backend,
                        expected_instance_id,
                    ) {
                        Ok(()) => return Ok(()),
                        Err(mismatch) => {
                            // 若 instanceId 已命中本实例但其他协议字段不合规，属二进制不兼容，立即快败禁止 20 端口风暴
                            if body.instance_id.as_deref() == Some(expected_instance_id) {
                                return Err(HealthWaitFailure::FatalNonBind {
                                    code: "WEMM_START_FAILED".to_string(),
                                    message: format!(
                                        "端口 {} /health 协议不兼容（instanceId 已匹配本实例）: {}",
                                        port, mismatch
                                    ),
                                });
                            }
                            return Err(HealthWaitFailure::PortBindConflict(format!(
                                "端口 {} /health 全字段鉴证不匹配: {}",
                                port, mismatch
                            )));
                        }
                    }
                } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                    if let Ok(body) = resp.json::<WeMMHealthResponse>().await {
                        if body.status == "loading" {
                            if let Some(p) = body.progress.filter(|v| v.is_finite()) {
                                on_progress(p);
                                let advanced = match last_progress {
                                    None => true,
                                    Some(prev) => (p - prev).abs() > f64::EPSILON && p > prev,
                                };
                                if advanced {
                                    last_progress = Some(p);
                                    last_progress_at = Some(Instant::now());
                                } else if let Some(since) = last_progress_at {
                                    if since.elapsed() >= cfg.stall_timeout {
                                        return Err(HealthWaitFailure::Timeout(format!(
                                            "模型加载进度停滞在 {:.2} 超过 {:?}",
                                            p, cfg.stall_timeout
                                        )));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(_) => {
                // 尚未监听完成，继续轮询（若之前已收到 progress，则仍检查停滞超时）
                if let Some(since) = last_progress_at {
                    if since.elapsed() >= cfg.stall_timeout {
                        return Err(HealthWaitFailure::Timeout(format!(
                            "加载期 /health 进度停滞超过 {:?}",
                            cfg.stall_timeout
                        )));
                    }
                }
            }
        }

        tokio::time::sleep(cfg.poll_interval).await;
    }
}

// ─────────────────────── WeMMModelManifestV1 O(1) 只读探针 ───────────────────────

/// `WeMMModelManifestV1` 文件条目（Spec §3.4）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeMMModelManifestFileV1 {
    pub role: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// `{models_dir}/_wemm/{module_id}/manifest.json` 契约（Desktop 写入，Engine O(1) stat 只读核验）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeMMModelManifestV1 {
    pub schema_version: u32,
    pub module_id: String,
    pub revision: String,
    pub digest16: String,
    pub committed_at: String,
    pub files: Vec<WeMMModelManifestFileV1>,
}

/// 校验文件名是否为安全的单层相对 basename（禁止 `/`、`\`、`..`、`:`、空字节及空字符串）
pub fn is_safe_manifest_basename(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains(':')
        || name.contains('\0')
    {
        return false;
    }
    Path::new(name).file_name() == Some(OsStr::new(name))
}

/// 解析后的 WeMM 三伴随模型权重绝对路径（language / mmproj / audio）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeMMModelPaths {
    pub language: PathBuf,
    pub mmproj: PathBuf,
    pub audio: PathBuf,
}

/// 实时 O(1) stat 级核验并解析 `{models_dir}/_wemm/{module_id}/manifest.json` 与三伴随权重文件路径。
///
/// 硬性规则：
/// - 严禁计算 SHA-256（仅做 `metadata().len() == f.size` 核验）；
/// - 严禁内存缓存（文件被删或大小被改后下一次调用即时返回 `None`）；
/// - 必须满足：`schemaVersion === 1`、`moduleId === module_id`、3 个文件角色完整覆盖
///   `language` / `mmproj` / `audio`、所有 `name` 为安全相对 basename、且 3 文件真实存在且大小匹配。
pub fn resolve_wemm_model_paths(models_dir: &Path, module_id: &str) -> Option<WeMMModelPaths> {
    if models_dir.as_os_str().is_empty() || module_id.is_empty() {
        return None;
    }
    let wemm_root = models_dir.join("_wemm");
    let module_dir = wemm_root.join(module_id);
    let manifest_path = module_dir.join("manifest.json");

    // 拒绝符号链接伪造 _wemm 目录、模块目录或 manifest.json
    if !std::fs::symlink_metadata(&wemm_root)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
        || !std::fs::symlink_metadata(&module_dir)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false)
        || !std::fs::symlink_metadata(&manifest_path)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
    {
        return None;
    }

    let content = std::fs::read_to_string(&manifest_path).ok()?;
    let manifest: WeMMModelManifestV1 = serde_json::from_str(&content).ok()?;

    if manifest.schema_version != 1 || manifest.module_id != module_id {
        return None;
    }

    if manifest.files.len() != 3 {
        return None;
    }

    let mut language: Option<PathBuf> = None;
    let mut mmproj: Option<PathBuf> = None;
    let mut audio: Option<PathBuf> = None;

    for file in &manifest.files {
        if !is_safe_manifest_basename(&file.name) || file.size == 0 {
            return None;
        }
        let file_path = module_dir.join(&file.name);
        match std::fs::symlink_metadata(&file_path) {
            Ok(meta) if meta.file_type().is_file() && meta.len() == file.size => {}
            _ => return None,
        }
        match file.role.as_str() {
            "language" => {
                if language.replace(file_path).is_some() {
                    return None;
                }
            }
            "mmproj" => {
                if mmproj.replace(file_path).is_some() {
                    return None;
                }
            }
            "audio" => {
                if audio.replace(file_path).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }

    Some(WeMMModelPaths {
        language: language?,
        mmproj: mmproj?,
        audio: audio?,
    })
}

/// 实时 O(1) stat 级核验 `{models_dir}/_wemm/{module_id}/manifest.json` 与三伴随权重文件就绪态。
pub fn probe_wemm_model_ready(models_dir: &Path, module_id: &str) -> bool {
    resolve_wemm_model_paths(models_dir, module_id).is_some()
}

/// 从运行时目录中的 `build-manifest.json` / `.checkpoint.json` 或随包 CUDA DLL 推断计算后端
fn detect_runtime_backend(runtime_dir: &Path) -> WeMMComputeBackend {
    for meta_file in ["build-manifest.json", ".checkpoint.json"] {
        if let Ok(content) = std::fs::read_to_string(runtime_dir.join(meta_file)) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(backend) = val.get("backend").and_then(|v| v.as_str()) {
                    if backend.eq_ignore_ascii_case("cuda") {
                        return WeMMComputeBackend::Cuda;
                    }
                    if backend.eq_ignore_ascii_case("vulkan") {
                        return WeMMComputeBackend::Vulkan;
                    }
                }
            }
        }
    }
    if runtime_dir.join("ggml-cuda.dll").is_file() || runtime_dir.join("libggml-cuda.so").is_file()
    {
        WeMMComputeBackend::Cuda
    } else {
        WeMMComputeBackend::Vulkan
    }
}

/// 解析指定 WeMM 槽位的常驻 HTTP Server 可执行文件路径与计算后端（O(1) 路径核验）。
/// 优先匹配 `{userData}/wemm-runtimes/{wemm-embed-server|wemm-video-server}`，
/// 严格仅识别常驻 HTTP Server 二进制，绝不回落至纯批处理 CLI（`wemm-native-embed.exe` / `wemm-native.exe`）。
pub fn resolve_wemm_runtime_binary(
    install_bin_dirs: &[PathBuf],
    user_data_dir: &Path,
    slot: WeMMServerSlot,
) -> Option<(PathBuf, WeMMComputeBackend)> {
    let exe_names: &[&str] = match slot {
        WeMMServerSlot::Embed => &["wemm-embed-server.exe", "wemm-embed-server"],
        WeMMServerSlot::Video => &["wemm-video-server.exe", "wemm-video-server"],
    };

    let mut candidate_roots: Vec<PathBuf> = Vec::new();
    if !user_data_dir.as_os_str().is_empty() {
        candidate_roots.push(user_data_dir.join("wemm-runtimes").join(slot.server_name()));
        candidate_roots.push(user_data_dir.join("plugins").join(slot.slot_id()));
        candidate_roots.push(user_data_dir.join("resources").join(slot.server_name()));
        candidate_roots.push(user_data_dir.join("bin").join(slot.server_name()));
    }
    candidate_roots.extend(install_bin_dirs.iter().cloned());

    for root in candidate_roots {
        for exe in exe_names {
            let direct = root.join(exe);
            if direct.is_file() {
                let backend = detect_runtime_backend(&root);
                return Some((direct, backend));
            }
            let nested_dir = root.join(slot.server_name());
            let nested = nested_dir.join(exe);
            if nested.is_file() {
                let backend = detect_runtime_backend(&nested_dir);
                return Some((nested, backend));
            }
        }
    }

    None
}

/// 探测指定 WeMM 运行时常驻 HTTP Server 可执行文件是否已就绪（O(1) 路径存在性检查）
pub fn probe_wemm_runtime_ready(
    install_bin_dirs: &[PathBuf],
    user_data_dir: &Path,
    slot: WeMMServerSlot,
) -> bool {
    resolve_wemm_runtime_binary(install_bin_dirs, user_data_dir, slot).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_wemm_server_args_omits_audio_proj_in_visual_only_mode() {
        let model = Path::new("/models/language.gguf");
        let mmproj = Path::new("/models/mmproj.gguf");
        let audio = Path::new("/models/audio.gguf");

        let native_args = build_wemm_server_args(
            WeMMServerSlot::Video,
            19001,
            model,
            mmproj,
            Some(audio),
            "inst-1",
            1234,
        );
        assert!(native_args.iter().any(|a| a == "--audio-proj"));
        assert!(native_args.iter().any(|a| a == "/models/audio.gguf"));

        let visual_only_args = build_wemm_server_args(
            WeMMServerSlot::Video,
            19001,
            model,
            mmproj,
            None,
            "inst-1",
            1234,
        );
        assert!(!visual_only_args.iter().any(|a| a == "--audio-proj"));
        assert!(!visual_only_args.iter().any(|a| a == "/models/audio.gguf"));
        assert!(visual_only_args.iter().any(|a| a == "--mmproj"));
        assert!(visual_only_args.iter().any(|a| a == "--model"));
    }
}
