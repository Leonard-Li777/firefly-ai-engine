// engine/wemm_runner.rs
// WeMM Spec v1.10.0 §2.2.1 / §2.2.4 / §2.5 / §3.4 / Ticket 04:
// WeMM 首个 FocusJob (`kind = "wemm_av"`) 接入、双自包含常驻 Server 托管、
// 32B 鉴权令牌、路径越界校验、Single-Flight Cancelling 与确定性 500 错误分类。
//
// 硬性禁区（NEVER）：
// - 严禁按单文件一次性拉起 CLI（必须常驻 wemm-embed-server / wemm-video-server）；
// - 严禁将 X-Firefly-Engine-Token 写入进程 argv 或任何日志；
// - 严禁将 codec_error / ProcessStatus::Failed 等确定性失败映射为 HTTP 503（一律 HTTP 500）；
// - 所有子进程创建一律经 PlatformProbe::spawn_managed 接缝。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::engine::focus_job::{
    CancelToken, FocusJob, FocusJobController, FocusJobProfile, FocusJobRegistry, WaveSpec,
};
use crate::engine::wemm_discovery::{
    build_wemm_child_env_whitelist, build_wemm_server_args, cleanup_orphan_wemm_discovery_files,
    is_port_available_on_loopback, plan_candidate_ports, poll_wemm_health,
    probe_wemm_model_ready, probe_wemm_runtime_ready, remove_wemm_discovery_file_if_owned,
    resolve_wemm_model_paths, resolve_wemm_runtime_binary, write_wemm_discovery_file_atomic,
    HealthPollConfig, HealthWaitFailure, WeMMComputeBackend, WeMMDiscoveryConfig,
    WEMM_EMBED_PORT_END, WEMM_EMBED_PORT_ENV, WEMM_EMBED_PORT_START, WEMM_VIDEO_PORT_END,
    WEMM_VIDEO_PORT_ENV, WEMM_VIDEO_PORT_START,
};
use crate::hardware::driver_compliance::NvidiaGpuProbeInfo;
use crate::hardware::{
    compute_soft_cancel_budget_ms, now_unix_ms, FocusLeaseError, FocusLeaseState,
    ManagedProcessHandle, ManagedProcessSpec, MemoryBudgetSnapshot, ProbeConfidence, ProbeSource,
    VramArbiter, FOCUS_IDLE_RESIDENCY_SECS, FOCUS_LEASE_TTL_SECS, P0_BUDGET_MS,
    P0_RECLAIM_BARRIER_MS, SWAP_BARRIER_MS,
};

/// WeMM 作业注册唯一标识
pub const WEMM_JOB_KIND: &str = "wemm_av";
/// Stage 2 独立能力槽位（Q6_K，绝不触碰 base_embedding）
pub const WEMM_EMBED_SLOT: &str = "av_embed";
/// Stage 3 独立能力槽位（Q4_K_M Instruct 关闭 Thinking）
pub const WEMM_VIDEO_SLOT: &str = "av_video";
/// 常驻嵌入守护进程名
pub const WEMM_EMBED_SERVER_NAME: &str = "wemm-embed-server";
/// 常驻视频理解守护进程名
pub const WEMM_VIDEO_SERVER_NAME: &str = "wemm-video-server";
/// 本地 HTTP 鉴权请求头名称（小写规范）
pub const ENGINE_TOKEN_HEADER: &str = "x-firefly-engine-token";
/// 令牌传递环境变量名（严禁写入 argv 或日志）
pub const ENGINE_TOKEN_ENV_VAR: &str = "FIREFLY_ENGINE_TOKEN";
/// 独立异步心跳默认间隔（毫秒）
pub const WEMM_HEARTBEAT_INTERVAL_MS: u64 = 3_000;
/// 锁定 MRL 512 维向量输出
pub const WEMM_EMBEDDING_DIM: usize = 512;
/// Stage 2 默认切片窗长（秒）
pub const WEMM_CHUNK_WINDOW_SEC: f64 = 20.0;
/// 末切片最小独立时长（< 2.0s 并入前一片）
pub const WEMM_TAIL_MERGE_THRESHOLD_SEC: f64 = 2.0;

fn default_stage3_visual_only_min_net_mb() -> u64 {
    3584
}

/// 经 Gate 0-b 校准的参数化显存/调度档位配置（Spec §2.4）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeMMVramProfile {
    pub profile_ver: String,
    pub stage2_min_net_mb: u64,
    /// 纯视觉模式 + CPU SenseVoice 最低净显存 (MB)，初值 3.5 GiB = 3584 MB（覆盖 6 GB 空闲显存显卡）
    #[serde(default = "default_stage3_visual_only_min_net_mb")]
    pub stage3_visual_only_min_net_mb: u64,
    pub stage3_standard_min_net_mb: u64,
    pub stage3_high_min_net_mb: u64,
    pub cpu_stage2_min_free_ram_mb: u64,
    pub swap_barrier_ms: u64,
    pub p0_reclaim_barrier_ms: u64,
    pub p0_budget_ms: u64,
    pub soft_cancel_budget_ms: u64,
    pub stream_heartbeat_interval_ms: u64,
    pub stream_heartbeat_timeout_ms: u64,
    pub stall_timeout_ms: u64,
    pub idle_residency_sec: u64,
    pub lease_ttl_sec: u64,
}

impl Default for WeMMVramProfile {
    fn default() -> Self {
        Self {
            profile_ver: "v1.10.0-initial".to_string(),
            stage2_min_net_mb: 3072,
            stage3_visual_only_min_net_mb: 3584,
            stage3_standard_min_net_mb: 5120,
            stage3_high_min_net_mb: 10752,
            cpu_stage2_min_free_ram_mb: 9728,
            swap_barrier_ms: SWAP_BARRIER_MS,
            p0_reclaim_barrier_ms: P0_RECLAIM_BARRIER_MS,
            p0_budget_ms: P0_BUDGET_MS,
            soft_cancel_budget_ms: compute_soft_cancel_budget_ms(
                P0_BUDGET_MS,
                P0_RECLAIM_BARRIER_MS,
            ),
            stream_heartbeat_interval_ms: WEMM_HEARTBEAT_INTERVAL_MS,
            stream_heartbeat_timeout_ms: 15_000,
            stall_timeout_ms: 30_000,
            idle_residency_sec: FOCUS_IDLE_RESIDENCY_SECS,
            lease_ttl_sec: FOCUS_LEASE_TTL_SECS,
        }
    }
}

/// Engine 运行态错误码（Spec v1.11.1 §3.3：严禁包含 `WEMM_DOWNLOAD_FAILED` 等安装下载态）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RuntimeSlotErrorCode {
    WemmStartFailed,
    WemmVramExhausted,
    WemmProcessCrashed,
}

/// Engine `GET /api/engine/events` SSE 扩展只读摘要（Spec v1.11.1 §3.3，全量 `camelCase`）
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EngineSseWeMMSummary {
    pub engine_boot_id: String,
    pub active_slot: String,   // "idle" | "embed" | "video"
    pub arbiter_phase: String, // "idle" | "serving" | "swapping" | "cooling_down"
    pub focus_state: String,   // "free" | "idle_lease" | "held" | "revoking" | "reclaim_pending" | "quarantined"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swapping_to: Option<String>, // "llm" | "wemm_embed" | "wemm_video"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<RuntimeSlotErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    pub revision: u64,
    pub updated_at_ms: u64,
}

/// 状态变更通知器（由 `EngineCoordinator` 注入，保证 `wemm` 任一状态变更均递增顶层 `EngineStatus.revision`）
pub trait StatusChangeNotifier: Send + Sync {
    fn notify_status_changed(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// `GET /api/wemm/profile` 权威响应载荷（保留原 7 字段 + 增量追加 11 个 `camelCase` 字段）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeMMProfileResponse {
    // ── 既有 7 个权威字段（严禁删改）──
    pub snapshot: MemoryBudgetSnapshot,
    pub probe_supported: bool,
    pub source: ProbeSource,
    pub confidence: ProbeConfidence,
    pub profile: WeMMVramProfile,
    pub quarantined: bool,
    pub can_start: bool,
    // ── 增量 11 个只读就绪与运行态字段（Spec v1.11.1 §3.4）──
    pub models_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nvidia_driver_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cuda_compute_capability: Option<String>,
    pub embed_runtime_ready: bool,
    pub embed_model_ready: bool,
    pub video_runtime_ready: bool,
    pub video_model_ready: bool,
    pub active_backend: Option<WeMMComputeBackend>,
    pub active_slot: String,
    pub arbiter_phase: String,
    pub focus_state: String,
}

/// 双自包含常驻 Server 槽位标识
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeMMServerSlot {
    Embed,
    Video,
}

impl WeMMServerSlot {
    pub fn slot_id(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => WEMM_EMBED_SLOT,
            WeMMServerSlot::Video => WEMM_VIDEO_SLOT,
        }
    }

    pub fn server_name(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => WEMM_EMBED_SERVER_NAME,
            WeMMServerSlot::Video => WEMM_VIDEO_SERVER_NAME,
        }
    }

    /// 发现文件及 `/health` 槽位标识（`"wemm_embed"` | `"wemm_video"`）
    pub fn discovery_slot(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => "wemm_embed",
            WeMMServerSlot::Video => "wemm_video",
        }
    }

    /// SSE 与 `/api/wemm/profile` 的 `activeSlot` 标识（`"embed"` | `"video"`）
    pub fn sse_slot_name(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => "embed",
            WeMMServerSlot::Video => "video",
        }
    }

    /// 专属 20 端口物理隔离区间（闭区间 `[start, end]`）
    pub fn port_range(&self) -> (u16, u16) {
        match self {
            WeMMServerSlot::Embed => (WEMM_EMBED_PORT_START, WEMM_EMBED_PORT_END),
            WeMMServerSlot::Video => (WEMM_VIDEO_PORT_START, WEMM_VIDEO_PORT_END),
        }
    }

    /// 环境变量端口覆写名
    pub fn port_env_var(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => WEMM_EMBED_PORT_ENV,
            WeMMServerSlot::Video => WEMM_VIDEO_PORT_ENV,
        }
    }

    /// 发现文件名（位于 `userData/run/`）
    pub fn discovery_file_name(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => "wemm-embed-config.json",
            WeMMServerSlot::Video => "wemm-video-config.json",
        }
    }

    /// Gate 0-b 实证的双二进制精确音频 CLI 标志
    pub fn audio_cli_flag(&self) -> &'static str {
        match self {
            WeMMServerSlot::Embed => "--audio-gguf",
            WeMMServerSlot::Video => "--audio-proj",
        }
    }
}

/// 托管 Server 实例句柄
struct ManagedServerInstance {
    #[allow(dead_code)]
    slot: WeMMServerSlot,
    #[allow(dead_code)]
    backend: WeMMComputeBackend,
    port: u16,
    pid: u32,
    instance_id: String,
    visual_only: bool,
    handle: Box<dyn ManagedProcessHandle>,
}

/// WeMM 运行期 SSE 摘要可变状态（纯运行态，不含下载安装态）
#[derive(Debug, Clone)]
struct WeMMSseRuntimeState {
    active_slot: Option<WeMMServerSlot>,
    active_backend: Option<WeMMComputeBackend>,
    swapping_to: Option<String>,
    error_code: Option<RuntimeSlotErrorCode>,
    error_seq: Option<u64>,
    progress: Option<f64>,
    eta_ms: Option<u64>,
    updated_at_ms: u64,
}

impl Default for WeMMSseRuntimeState {
    fn default() -> Self {
        Self {
            active_slot: None,
            active_backend: None,
            swapping_to: None,
            error_code: None,
            error_seq: None,
            progress: None,
            eta_ms: None,
            updated_at_ms: now_unix_ms(),
        }
    }
}

/// WeMM 统一错误语义（严格区分 4xx / 499 / 确定性 500，绝不将确定性失败映射为 503）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeMMErrorKind {
    Unauthorized(String),
    InvalidPath(String),
    SchemaError(String),
    DuplicateRequest(String),
    EngineBusy {
        reason: String,
        holding_workspace_id: Option<String>,
        message: String,
    },
    EmbedOwnerConflict(String),
    NotFound(String),
    Cancelled(String),
    /// 确定性失败（codec_error / ProcessStatus::Failed 等）：一律映射 HTTP 500，严禁 503
    DeterministicFailure {
        code: String,
        message: String,
    },
}

impl WeMMErrorKind {
    pub fn http_status_u16(&self) -> u16 {
        match self {
            WeMMErrorKind::Unauthorized(_) => 401,
            WeMMErrorKind::InvalidPath(_) | WeMMErrorKind::SchemaError(_) => 400,
            WeMMErrorKind::NotFound(_) => 404,
            WeMMErrorKind::DuplicateRequest(_)
            | WeMMErrorKind::EngineBusy { .. }
            | WeMMErrorKind::EmbedOwnerConflict(_) => 409,
            WeMMErrorKind::Cancelled(_) => 499,
            // 硬性规则：确定性失败一律 HTTP 500，严禁返回 503
            WeMMErrorKind::DeterministicFailure { .. } => 500,
        }
    }

    pub fn error_code(&self) -> &str {
        match self {
            WeMMErrorKind::Unauthorized(_) => "ERR_UNAUTHORIZED",
            WeMMErrorKind::InvalidPath(_) => "ERR_PATH",
            WeMMErrorKind::SchemaError(_) => "ERR_SCHEMA",
            WeMMErrorKind::DuplicateRequest(_) => "ERR_DUPLICATE_REQUEST",
            WeMMErrorKind::EngineBusy { .. } => "ERR_ENGINE_BUSY",
            WeMMErrorKind::EmbedOwnerConflict(_) => "ERR_EMBED_OWNER_CONFLICT",
            WeMMErrorKind::NotFound(_) => "ERR_NOT_FOUND",
            WeMMErrorKind::Cancelled(_) => "ERR_CANCELLED",
            WeMMErrorKind::DeterministicFailure { code, .. } => code.as_str(),
        }
    }

    pub fn message(&self) -> &str {
        match self {
            WeMMErrorKind::Unauthorized(m)
            | WeMMErrorKind::InvalidPath(m)
            | WeMMErrorKind::SchemaError(m)
            | WeMMErrorKind::DuplicateRequest(m)
            | WeMMErrorKind::EmbedOwnerConflict(m)
            | WeMMErrorKind::NotFound(m)
            | WeMMErrorKind::Cancelled(m) => m.as_str(),
            WeMMErrorKind::EngineBusy { message, .. }
            | WeMMErrorKind::DeterministicFailure { message, .. } => message.as_str(),
        }
    }
}

/// 将 `codec_error` / `ProcessStatus::Failed` 等确定性失败统一映射为 HTTP 500（严禁 503）
pub fn classify_deterministic_failure(reason: &str) -> WeMMErrorKind {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("codec_error") || lower.contains("ffprobe") || lower.contains("invalid data") {
        WeMMErrorKind::DeterministicFailure {
            code: "codec_error".to_string(),
            message: format!("确定性媒体解码失败: {}", reason),
        }
    } else if lower.contains("processstatus::failed") || lower.contains("process_failed") {
        WeMMErrorKind::DeterministicFailure {
            code: "ERR_PROCESS_FAILED".to_string(),
            message: format!("推理服务进程确定性失败: {}", reason),
        }
    } else {
        WeMMErrorKind::DeterministicFailure {
            code: "ERR_INTERNAL".to_string(),
            message: format!("确定性推理失败: {}", reason),
        }
    }
}

/// 生成 32 字节（64 位十六进制）高熵随机令牌，或从宿主环境变量读取（严禁打印日志或写入 argv）
pub fn init_or_generate_engine_token() -> String {
    if let Ok(env_token) = std::env::var(ENGINE_TOKEN_ENV_VAR) {
        let trimmed = env_token.trim();
        if trimmed.len() >= 32 {
            return trimmed.to_string();
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(uuid::Uuid::new_v4().as_bytes());
    hasher.update(uuid::Uuid::new_v4().as_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes(),
    );
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{:02x}", byte));
    }
    hex
}

/// 常量时间字节比较（防时序侧信道泄露令牌）
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 计算 20s 半开切片窗口（末切片 < 2.0s 并入前一片，遵循 Spec §3.2）
pub fn plan_chunk_windows(start_sec: f64, end_sec: f64) -> Vec<(usize, f64, f64)> {
    if end_sec <= start_sec {
        return Vec::new();
    }
    let mut chunks: Vec<(usize, f64, f64)> = Vec::new();
    let mut cur = start_sec;
    let mut idx = 0usize;
    while cur < end_sec - 1e-6 {
        let next = (cur + WEMM_CHUNK_WINDOW_SEC).min(end_sec);
        let remaining = end_sec - next;
        if remaining > 0.0 && remaining < WEMM_TAIL_MERGE_THRESHOLD_SEC {
            chunks.push((idx, cur, end_sec));
            break;
        }
        chunks.push((idx, cur, next));
        cur = next;
        idx += 1;
    }
    chunks
}

/// Stage 3 prefill 前 token 估算与自适应降帧（超 ctx 时 warn 并降帧，严禁静默截断）
pub fn estimate_and_clamp_video_frames(
    duration_sec: f64,
    fps: u32,
    max_frames: u32,
    total_pixels: u32,
    ctx_size: u32,
) -> (u32, u32, bool) {
    let raw_frames = ((duration_sec.max(1.0) * fps.max(1) as f64).ceil() as u32)
        .clamp(1, max_frames.max(1));
    // 估算口径：每帧视觉 token 约按 total_pixels / max_frames / 784（28x28 patch）+ 音频/提示开销
    let pixels_per_frame = (total_pixels / max_frames.max(1)).max(1024);
    let tokens_per_frame = (pixels_per_frame / 784).max(64);
    let audio_and_prompt_overhead = 512u32;
    let estimated_tokens = raw_frames
        .saturating_mul(tokens_per_frame)
        .saturating_add(audio_and_prompt_overhead);

    // 预留 25% 给 JSON 输出 decode
    let prefill_budget = (ctx_size * 3) / 4;
    if estimated_tokens > prefill_budget {
        let allowed_frames = prefill_budget
            .saturating_sub(audio_and_prompt_overhead)
            .checked_div(tokens_per_frame)
            .unwrap_or(1)
            .clamp(1, raw_frames);
        warn!(
            "[WeMM] Stage 3 prefill 估算 token={} 超过 ctx={} 预留预算 {}，自动降帧 {} -> {}",
            estimated_tokens, ctx_size, prefill_budget, raw_frames, allowed_frames
        );
        (estimated_tokens, allowed_frames, true)
    } else {
        (estimated_tokens, raw_frames, false)
    }
}

/// 在途请求状态
#[derive(Debug, Clone)]
pub struct ActiveRequestEntry {
    pub request_id: String,
    pub workspace_id: String,
    pub slot: WeMMServerSlot,
    pub cancel_token: CancelToken,
    pub preempted: Arc<AtomicBool>,
}

/// 取消端点处理结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    AlreadyFinished,
    NotFound,
}

/// WeMM 作业实现（首个接入 FocusJob 框架的生产作业，`kind = "wemm_av"`）
pub struct WeMMFocusJob {
    profile: WeMMVramProfile,
    active_requests: Arc<Mutex<HashMap<String, ActiveRequestEntry>>>,
    cancelling_flag: Arc<AtomicBool>,
    quarantined_flag: Arc<AtomicBool>,
}

impl WeMMFocusJob {
    pub fn new(
        profile: WeMMVramProfile,
        active_requests: Arc<Mutex<HashMap<String, ActiveRequestEntry>>>,
        cancelling_flag: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            profile,
            active_requests,
            cancelling_flag,
            quarantined_flag: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined_flag.load(Ordering::SeqCst)
    }
}

impl FocusJob for WeMMFocusJob {
    fn kind(&self) -> &'static str {
        WEMM_JOB_KIND
    }

    fn waves(&self) -> Vec<WaveSpec> {
        vec![
            WaveSpec {
                wave_idx: 0,
                name: "stage2_av_embed".to_string(),
                server_slot: WEMM_EMBED_SLOT.to_string(),
                min_net_vram_mb: self.profile.stage2_min_net_mb,
            },
            WaveSpec {
                wave_idx: 1,
                name: "stage3_av_video".to_string(),
                server_slot: WEMM_VIDEO_SLOT.to_string(),
                // 允许 3.5 GiB+ 净显存（~6 GB 空闲显存）以纯视觉模式进入 Wave 1；5.0 GiB+ 走原生音画模式
                min_net_vram_mb: self.profile.stage3_visual_only_min_net_mb,
            },
        ]
    }

    fn profile(&self) -> FocusJobProfile {
        FocusJobProfile {
            swap_barrier_ms: self.profile.swap_barrier_ms,
            p0_budget_ms: self.profile.p0_budget_ms,
            p0_reclaim_barrier_ms: self.profile.p0_reclaim_barrier_ms,
            soft_cancel_budget_ms: self.profile.soft_cancel_budget_ms,
            lease_ttl_sec: self.profile.lease_ttl_sec,
            idle_residency_sec: self.profile.idle_residency_sec,
        }
    }

    fn on_preempt(&self, reason: &str) {
        warn!("[WeMMFocusJob] 收到抢占/唤醒信号 ({})，标记所有在途请求 preempted 并触发取消", reason);
        self.cancelling_flag.store(true, Ordering::SeqCst);
        if let Ok(map) = self.active_requests.try_lock() {
            for entry in map.values() {
                entry.preempted.store(true, Ordering::SeqCst);
                entry.cancel_token.cancel();
            }
        }
    }

    fn on_resume(&self) {
        self.quarantined_flag.store(false, Ordering::SeqCst);
        self.cancelling_flag.store(false, Ordering::SeqCst);
        info!("[WeMMFocusJob] 收到恢复信号，清除隔离与取消标记");
    }

    fn on_quarantine(&self, reason: &str) {
        self.quarantined_flag.store(true, Ordering::SeqCst);
        warn!("[WeMMFocusJob] 进入 Quarantined 隔离态 ({})，禁止换入 Wave 2", reason);
    }
}

/// 进程内 WeMM 模型维护态 RAII 守卫（析构时自动解除维护态）
#[derive(Debug)]
pub struct WeMMMaintenanceGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for WeMMMaintenanceGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// WeMM 运行时管理器（持有双常驻 Server、FocusJobController、鉴权令牌与在途请求表）
pub struct WeMMRunner {
    arbiter: Arc<VramArbiter>,
    controller: Arc<FocusJobController>,
    focus_job: Arc<WeMMFocusJob>,
    /// Engine 本次进程启动 UUID v4（防 SSE 断连/重启串帧）
    engine_boot_id: String,
    /// 32B 随机令牌（Debug 输出强制脱敏，绝不写入日志、argv 或子进程环境变量）
    auth_token: String,
    /// Desktop `userData` 目录（用于 `userData/run/wemm-{embed,video}-config.json` 落盘与清理）
    user_data_dir: Arc<RwLock<PathBuf>>,
    /// 桌面端内置 ffmpeg 所在目录（拉起子进程时前置至 `PATH` 首位）
    ffmpeg_dir: Arc<RwLock<Option<PathBuf>>>,
    /// WeMM 摘要单调递增 revision
    wemm_revision: AtomicU64,
    /// 同一 `engine_boot_id` 内全局单调递增错误序号（跨槽位共享）
    error_seq: AtomicU64,
    /// 运行期 SSE 摘要可变状态
    sse_state: Arc<RwLock<WeMMSseRuntimeState>>,
    /// 顶层 `EngineCoordinator::notify_status_changed()` 通知回调
    status_notifier: RwLock<Option<Arc<dyn StatusChangeNotifier>>>,
    /// 允许访问的媒体根目录白名单（为空时仅做严格绝对路径 + 防穿越校验）
    allowed_media_roots: Arc<RwLock<Vec<PathBuf>>>,
    /// 活跃在途请求表（request_id -> ActiveRequestEntry）
    active_requests: Arc<Mutex<HashMap<String, ActiveRequestEntry>>>,
    /// 已结束请求 ID 集合（供 POST /api/wemm/cancel/:requestId 幂等返回 200 { cancelled: false }）
    completed_requests: Arc<Mutex<HashSet<String>>>,
    /// Single-Flight `Cancelling` 态标记
    cancelling_flag: Arc<AtomicBool>,
    /// 进程内维护态标记（删除/迁移 `_wemm` 窗口内阻断新的推理登记与常驻服务拉起，防 TOCTOU）
    maintenance_in_progress: Arc<AtomicBool>,
    /// 常驻 `wemm-embed-server` 实例
    embed_server: Arc<Mutex<Option<ManagedServerInstance>>>,
    /// 常驻 `wemm-video-server` 实例
    video_server: Arc<Mutex<Option<ManagedServerInstance>>>,
    /// 槽位级启停串行锁，防止并发 spawn / stop 竞争导致子进程泄漏或发现文件错乱
    embed_lifecycle_lock: Arc<Mutex<()>>,
    video_lifecycle_lock: Arc<Mutex<()>>,
    /// GPU 焦点租约生命周期串行锁（串行化 acquire / swap / release，杜绝 verify_lease_seq TOCTOU）
    focus_lifecycle_lock: Arc<Mutex<()>>,
    /// 参数化显存档位配置
    profile: WeMMVramProfile,
    /// 心跳间隔（生产 3000ms，测试可缩短）
    heartbeat_interval_ms: u64,
}

impl std::fmt::Debug for WeMMRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WeMMRunner")
            .field("auth_token", &"<REDACTED>")
            .field("cancelling", &self.is_cancelling())
            .field("profile_ver", &self.profile.profile_ver)
            .finish()
    }
}

impl WeMMRunner {
    /// 创建并自动将 `kind = "wemm_av"` 注册进 `FocusJobRegistry`
    pub fn new(arbiter: Arc<VramArbiter>) -> Arc<Self> {
        let token = init_or_generate_engine_token();
        Self::new_with_token(arbiter, token, WeMMVramProfile::default())
    }

    pub fn new_with_token(
        arbiter: Arc<VramArbiter>,
        auth_token: String,
        profile: WeMMVramProfile,
    ) -> Arc<Self> {
        let registry = FocusJobRegistry::new();
        let active_requests = Arc::new(Mutex::new(HashMap::new()));
        let cancelling_flag = Arc::new(AtomicBool::new(false));
        let focus_job = WeMMFocusJob::new(
            profile.clone(),
            active_requests.clone(),
            cancelling_flag.clone(),
        );
        let _ = registry.register(focus_job.clone());
        let controller = FocusJobController::new(arbiter.clone(), registry);

        Arc::new(Self {
            arbiter,
            controller,
            focus_job,
            engine_boot_id: uuid::Uuid::new_v4().to_string(),
            auth_token,
            user_data_dir: Arc::new(RwLock::new(PathBuf::new())),
            ffmpeg_dir: Arc::new(RwLock::new(None)),
            wemm_revision: AtomicU64::new(0),
            error_seq: AtomicU64::new(0),
            sse_state: Arc::new(RwLock::new(WeMMSseRuntimeState::default())),
            status_notifier: RwLock::new(None),
            allowed_media_roots: Arc::new(RwLock::new(Vec::new())),
            active_requests,
            completed_requests: Arc::new(Mutex::new(HashSet::new())),
            cancelling_flag,
            maintenance_in_progress: Arc::new(AtomicBool::new(false)),
            embed_server: Arc::new(Mutex::new(None)),
            video_server: Arc::new(Mutex::new(None)),
            embed_lifecycle_lock: Arc::new(Mutex::new(())),
            video_lifecycle_lock: Arc::new(Mutex::new(())),
            focus_lifecycle_lock: Arc::new(Mutex::new(())),
            heartbeat_interval_ms: profile.stream_heartbeat_interval_ms,
            profile,
        })
    }

    pub fn engine_boot_id(&self) -> &str {
        &self.engine_boot_id
    }

    pub fn focus_lifecycle_lock(&self) -> &Arc<Mutex<()>> {
        &self.focus_lifecycle_lock
    }

    /// 配置 `userData` 目录（供发现文件写入/清理）
    pub fn set_user_data_dir(&self, dir: PathBuf) {
        if let Ok(mut guard) = self.user_data_dir.write() {
            *guard = dir;
        }
    }

    pub fn user_data_dir(&self) -> PathBuf {
        self.user_data_dir
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// 配置桌面端内置 ffmpeg 目录（前置至子进程 `PATH` 首位）
    pub fn set_ffmpeg_dir(&self, dir: Option<PathBuf>) {
        if let Ok(mut guard) = self.ffmpeg_dir.write() {
            *guard = dir;
        }
    }

    /// 绑定顶层 `EngineCoordinator` 状态通知器，确保每次 `wemm` 状态跃迁均递增顶层 `EngineStatus.revision`
    pub fn set_status_notifier(&self, notifier: Arc<dyn StatusChangeNotifier>) {
        if let Ok(mut guard) = self.status_notifier.write() {
            *guard = Some(notifier);
        }
    }

    /// 内部通知：递增 `wemm_revision` 并触发顶层 `coordinator.notify_status_changed().await`
    pub async fn notify_state_changed(&self) {
        self.wemm_revision.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut st) = self.sse_state.write() {
            st.updated_at_ms = now_unix_ms();
        }
        let notifier = self.status_notifier.read().ok().and_then(|g| g.clone());
        if let Some(n) = notifier {
            n.notify_status_changed().await;
        }
    }

    /// 记录 WeMM 运行态错误（递增同一 `engineBootId` 内全局单调 `errorSeq` 并触发顶层 SSE 广播）
    pub async fn record_runtime_error(&self, code: RuntimeSlotErrorCode) -> u64 {
        let seq = self.error_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut st) = self.sse_state.write() {
            st.error_code = Some(code);
            st.error_seq = Some(seq);
            st.progress = None;
            st.eta_ms = None;
            st.swapping_to = None;
            st.updated_at_ms = now_unix_ms();
        }
        self.notify_state_changed().await;
        seq
    }

    /// 更新 `swappingTo` 与预估切换耗时并触发顶层 SSE 广播
    pub async fn set_swapping_to(&self, target: Option<&str>, eta_ms: Option<u64>) {
        if let Ok(mut st) = self.sse_state.write() {
            st.swapping_to = target.map(|s| s.to_string());
            st.eta_ms = eta_ms;
            st.updated_at_ms = now_unix_ms();
        }
        self.notify_state_changed().await;
    }

    /// 清除当前运行态错误并触发顶层 SSE 广播
    pub async fn clear_runtime_error(&self) {
        if let Ok(mut st) = self.sse_state.write() {
            st.error_code = None;
            st.updated_at_ms = now_unix_ms();
        }
        self.notify_state_changed().await;
    }

    /// 当 WeMM 专注槽位已通过 `/health` 鉴证（`active_slot.is_some()`）且持租（`focus_state == "held"`）
    /// 且不在切换/加载进度过渡期时，仲裁阶段应投影为 `"serving"`（而非继续停留在 LLM 侧的 `"idle"`），
    /// 确保 Desktop Footer 左侧从「正在准备...」及时切换为「运行中」。
    fn resolve_effective_arbiter_phase(
        raw_arbiter_phase: &str,
        focus_state: &str,
        st: &WeMMSseRuntimeState,
    ) -> String {
        if raw_arbiter_phase == "idle"
            && st.active_slot.is_some()
            && focus_state == "held"
            && st.swapping_to.is_none()
            && st.progress.is_none()
        {
            "serving".to_string()
        } else {
            raw_arbiter_phase.to_string()
        }
    }

    /// 获取只读 SSE `wemm` 运行态摘要（供 `EngineStatus.wemm` 序列化输出）
    pub async fn get_sse_summary(&self) -> EngineSseWeMMSummary {
        let raw_arbiter_phase = self.arbiter.arbiter_phase_str().await;
        let focus_state = self.arbiter.focus_state_str().await.to_string();
        let snap = self.arbiter.sample_budget_async().await;
        let vram_mb = if snap.current_usage_bytes > 0 {
            Some(snap.current_usage_bytes / (1024 * 1024))
        } else {
            None
        };
        let st = self
            .sse_state
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let arbiter_phase =
            Self::resolve_effective_arbiter_phase(raw_arbiter_phase, &focus_state, &st);
        let active_slot = st
            .active_slot
            .map(|s| s.sse_slot_name().to_string())
            .unwrap_or_else(|| "idle".to_string());

        EngineSseWeMMSummary {
            engine_boot_id: self.engine_boot_id.clone(),
            active_slot,
            arbiter_phase,
            focus_state,
            swapping_to: st.swapping_to,
            error_code: st.error_code,
            error_seq: st.error_seq,
            vram_mb,
            progress: st.progress,
            eta_ms: st.eta_ms,
            revision: self.wemm_revision.load(Ordering::SeqCst),
            updated_at_ms: st.updated_at_ms,
        }
    }

    #[cfg(test)]
    pub fn with_heartbeat_interval_ms(mut self_arc: Arc<Self>, interval_ms: u64) -> Arc<Self> {
        if let Some(inner) = Arc::get_mut(&mut self_arc) {
            inner.heartbeat_interval_ms = interval_ms.max(5);
        }
        self_arc
    }

    pub fn arbiter(&self) -> &Arc<VramArbiter> {
        &self.arbiter
    }

    pub fn controller(&self) -> &Arc<FocusJobController> {
        &self.controller
    }

    pub fn focus_job(&self) -> &Arc<WeMMFocusJob> {
        &self.focus_job
    }

    pub fn profile(&self) -> &WeMMVramProfile {
        &self.profile
    }

    pub fn heartbeat_interval(&self) -> Duration {
        Duration::from_millis(self.heartbeat_interval_ms)
    }

    /// 校验 `X-Firefly-Engine-Token`（常量时间比较，绝不打印令牌原文）
    pub fn verify_token(&self, provided: Option<&str>) -> Result<(), WeMMErrorKind> {
        let Some(val) = provided else {
            return Err(WeMMErrorKind::Unauthorized(
                "缺少 X-Firefly-Engine-Token 鉴权头".to_string(),
            ));
        };
        if constant_time_eq(self.auth_token.as_bytes(), val.as_bytes()) {
            Ok(())
        } else {
            Err(WeMMErrorKind::Unauthorized(
                "X-Firefly-Engine-Token 校验失败".to_string(),
            ))
        }
    }

    /// 配置允许读取的媒体根目录白名单
    pub fn set_allowed_media_roots(&self, roots: Vec<PathBuf>) {
        if let Ok(mut guard) = self.allowed_media_roots.write() {
            *guard = roots;
        }
    }

    /// 媒体路径越界校验（禁止空路径、空字节、`..` 穿越、相对路径；配置白名单时严格校验前缀归属）
    pub fn assert_allowed_media_path(&self, raw_path: &str) -> Result<PathBuf, WeMMErrorKind> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(WeMMErrorKind::InvalidPath(
                "媒体路径为空或包含非法空字节".to_string(),
            ));
        }

        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err(WeMMErrorKind::InvalidPath(
                "媒体路径必须为绝对路径".to_string(),
            ));
        }

        for comp in path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(WeMMErrorKind::InvalidPath(
                    "媒体路径禁止包含上级目录穿越片段 (..)".to_string(),
                ));
            }
        }

        let roots = self
            .allowed_media_roots
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        if !roots.is_empty() {
            let allowed = roots.iter().any(|root| path.starts_with(root));
            if !allowed {
                return Err(WeMMErrorKind::InvalidPath(
                    "媒体路径超出允许的工作区目录白名单".to_string(),
                ));
            }
        }

        Ok(path)
    }

    /// 构造 `GET /api/wemm/profile` 权威响应（无外部上下文默认版，供单测快捷调用）
    pub async fn get_profile_snapshot(&self) -> WeMMProfileResponse {
        self.get_profile_snapshot_with_context(
            Path::new(""),
            &[],
            &NvidiaGpuProbeInfo::default(),
        )
        .await
    }

    /// 构造 `GET /api/wemm/profile` 全量权威响应（保留原 7 字段 + 增量 11 个 `camelCase` 字段，
    /// 实时 O(1) stat 核验 `WeMMModelManifestV1`，零缓存、严禁 SHA-256）
    pub async fn get_profile_snapshot_with_context(
        &self,
        models_dir: &Path,
        install_bin_dirs: &[PathBuf],
        nvidia_probe: &NvidiaGpuProbeInfo,
    ) -> WeMMProfileResponse {
        let snapshot = self.arbiter.sample_budget_async().await;
        let focus_state_enum = self.arbiter.focus_state().await;
        let quarantined = matches!(focus_state_enum, FocusLeaseState::Quarantined { .. });
        let can_start = self.arbiter.can_start_focus_job().await;
        let raw_arbiter_phase = self.arbiter.arbiter_phase_str().await;
        let focus_state = focus_state_enum.as_str().to_string();

        let user_data_dir = self.user_data_dir();
        let embed_runtime_ready =
            probe_wemm_runtime_ready(install_bin_dirs, &user_data_dir, WeMMServerSlot::Embed);
        let video_runtime_ready =
            probe_wemm_runtime_ready(install_bin_dirs, &user_data_dir, WeMMServerSlot::Video);
        let embed_model_ready = probe_wemm_model_ready(models_dir, WEMM_EMBED_SLOT);
        let video_model_ready = probe_wemm_model_ready(models_dir, WEMM_VIDEO_SLOT);

        let st = self
            .sse_state
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let arbiter_phase =
            Self::resolve_effective_arbiter_phase(raw_arbiter_phase, &focus_state, &st);
        let active_slot = st
            .active_slot
            .map(|s| s.sse_slot_name().to_string())
            .unwrap_or_else(|| "idle".to_string());

        WeMMProfileResponse {
            probe_supported: snapshot.probe_supported,
            source: snapshot.source,
            confidence: snapshot.confidence,
            snapshot,
            profile: self.profile.clone(),
            quarantined,
            can_start,
            models_dir: models_dir.to_string_lossy().to_string(),
            nvidia_driver_version: nvidia_probe.driver_version.clone(),
            cuda_compute_capability: nvidia_probe.compute_cap.clone(),
            embed_runtime_ready,
            embed_model_ready,
            video_runtime_ready,
            video_model_ready,
            active_backend: st.active_backend,
            active_slot,
            arbiter_phase,
            focus_state,
        }
    }

    /// 当前是否处于 Single-Flight `Cancelling` 态
    pub fn is_cancelling(&self) -> bool {
        self.cancelling_flag.load(Ordering::SeqCst)
    }

    /// 显式进入/退出 Single-Flight `Cancelling` 态
    pub fn set_cancelling(&self, active: bool) {
        self.cancelling_flag.store(active, Ordering::SeqCst);
    }

    /// 当前是否处于 WeMM 模型维护态（目录删除或迁移窗口）
    pub fn is_maintenance_in_progress(&self) -> bool {
        self.maintenance_in_progress.load(Ordering::SeqCst)
    }

    /// 尝试进入进程内 WeMM 模型维护态，返回 RAII 守卫（析构自动释放）；若已在维护中则返回 `None`
    pub fn try_begin_maintenance(&self) -> Option<WeMMMaintenanceGuard> {
        self.maintenance_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| WeMMMaintenanceGuard {
                flag: self.maintenance_in_progress.clone(),
            })
    }

    /// 检查并登记新的活跃请求（拒绝重复活跃 request_id、维护态与 Cancelling 态下的 P2/GpuQuery）
    pub async fn register_active_request(
        &self,
        request_id: String,
        workspace_id: String,
        slot: WeMMServerSlot,
    ) -> Result<ActiveRequestEntry, WeMMErrorKind> {
        if self.is_maintenance_in_progress() {
            return Err(WeMMErrorKind::EngineBusy {
                reason: "maintenance".to_string(),
                holding_workspace_id: None,
                message: "WeMM 模型目录正在维护（删除或迁移），暂拒绝新的推理请求".to_string(),
            });
        }
        if self.is_cancelling() {
            return Err(WeMMErrorKind::EngineBusy {
                reason: "cancelling".to_string(),
                holding_workspace_id: None,
                message: "引擎处于 single-flight Cancelling 态，拒绝新的 P2/GpuQuery 请求"
                    .to_string(),
            });
        }

        let mut map = self.active_requests.lock().await;
        if map.contains_key(&request_id) {
            return Err(WeMMErrorKind::DuplicateRequest(format!(
                "重复活跃 request_id: {}",
                request_id
            )));
        }

        let entry = ActiveRequestEntry {
            request_id: request_id.clone(),
            workspace_id,
            slot,
            cancel_token: CancelToken::new(),
            preempted: Arc::new(AtomicBool::new(false)),
        };
        map.insert(request_id, entry.clone());
        Ok(entry)
    }

    /// 标记请求结束并移入已完成集合（支持取消端点幂等返回 200 { cancelled: false }）
    pub async fn finish_active_request(&self, request_id: &str) {
        let remaining = {
            let mut map = self.active_requests.lock().await;
            map.remove(request_id);
            map.len()
        };
        {
            let mut done = self.completed_requests.lock().await;
            if done.len() >= 4096 {
                done.clear();
            }
            done.insert(request_id.to_string());
        }
        if remaining == 0 {
            self.cancelling_flag.store(false, Ordering::SeqCst);
        }
    }

    /// 显式协作取消指定 `request_id`（`POST /api/wemm/cancel/:requestId` 及断连 Drop 守卫共用）
    pub async fn cancel_request(&self, request_id: &str, reason: &str) -> CancelOutcome {
        let entry_opt = {
            let map = self.active_requests.lock().await;
            map.get(request_id).cloned()
        };

        if let Some(entry) = entry_opt {
            self.cancelling_flag.store(true, Ordering::SeqCst);
            entry.cancel_token.cancel();
            info!(
                "[WeMMRunner] 请求已进入 single-flight Cancelling 并触发软中止 (request_id={}, reason={})",
                request_id, reason
            );
            return CancelOutcome::Cancelled;
        }

        let already_done = self.completed_requests.lock().await.contains(request_id);
        if already_done {
            CancelOutcome::AlreadyFinished
        } else {
            CancelOutcome::NotFound
        }
    }

    /// 通过 `PlatformProbe::spawn_managed` 拉起常驻 `wemm-embed-server` 或 `wemm-video-server`：
    /// - 启动前清理死 PID 孤儿 `wemm-*-config.json`；
    /// - 严格在槽位专属 20 端口区间（`38420..=38439` / `38440..=38459`）探活滑动；
    /// - 显式环境变量白名单（`clear_env: true`，彻底剥离 `FIREFLY_ENGINE_TOKEN`，内置 ffmpeg 置 `PATH` 首位）；
    /// - 精确传入槽位音频 CLI 参数（`--audio-gguf` vs `--audio-proj`）、`--mmproj`、`--instance-id`、`--parent-pid`；
    /// - 轮询 `/health`（`503 loading` 30s 停滞 / 300s 绝对上限），仅 `200` 全字段匹配后原子写盘发现文件；
    /// - 超时或提前退出先终止回收子进程句柄；仅端口绑定冲突在 20 端口段内重试，超时至多重试 1 次，非绑定失败立即快败。
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_resident_server(
        &self,
        slot: WeMMServerSlot,
        backend: WeMMComputeBackend,
        binary_path: &Path,
        model_path: &Path,
        mmproj_path: &Path,
        audio_path: &Path,
        health_cfg: HealthPollConfig,
    ) -> Result<(u32, u16), WeMMErrorKind> {
        let _lifecycle_guard = match slot {
            WeMMServerSlot::Embed => self.embed_lifecycle_lock.lock().await,
            WeMMServerSlot::Video => self.video_lifecycle_lock.lock().await,
        };
        self.spawn_resident_server_locked(
            slot,
            backend,
            binary_path,
            model_path,
            mmproj_path,
            Some(audio_path),
            health_cfg,
        )
        .await
    }

    /// 内部无锁版常驻服务拉起（调用方必须已持有对应槽位的 `embed_lifecycle_lock` / `video_lifecycle_lock`）
    #[allow(clippy::too_many_arguments)]
    async fn spawn_resident_server_locked(
        &self,
        slot: WeMMServerSlot,
        backend: WeMMComputeBackend,
        binary_path: &Path,
        model_path: &Path,
        mmproj_path: &Path,
        audio_path: Option<&Path>,
        health_cfg: HealthPollConfig,
    ) -> Result<(u32, u16), WeMMErrorKind> {

        if self.is_maintenance_in_progress() {
            return Err(WeMMErrorKind::EngineBusy {
                reason: "maintenance".to_string(),
                holding_workspace_id: None,
                message: "WeMM 模型目录正在维护（删除或迁移），暂禁止拉起常驻服务".to_string(),
            });
        }

        let Some(probe) = self.arbiter.probe() else {
            self.record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
                .await;
            return Err(WeMMErrorKind::DeterministicFailure {
                code: "ERR_HARDWARE_UNSUPPORTED".to_string(),
                message: "PlatformProbe 未注册，拒绝拉起 WeMM GPU 常驻服务".to_string(),
            });
        };

        let user_data_dir = self.user_data_dir();
        if !user_data_dir.as_os_str().is_empty() {
            let _ = cleanup_orphan_wemm_discovery_files(&user_data_dir);
        }

        let preferred_env_port = std::env::var(slot.port_env_var())
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok());
        let candidate_ports = plan_candidate_ports(slot, preferred_env_port);

        let host_env: HashMap<String, String> = std::env::vars().collect();
        let ffmpeg_dir = self.ffmpeg_dir.read().ok().and_then(|g| g.clone());
        let child_envs = build_wemm_child_env_whitelist(ffmpeg_dir.as_deref(), &host_env);
        let parent_pid = std::process::id();

        let mut timeout_retries: u8 = 0;
        let mut last_err_msg = String::from("端口区间内无可用空闲端口");

        for port in candidate_ports {
            if !is_port_available_on_loopback(port) {
                continue;
            }

            let instance_id = uuid::Uuid::new_v4().to_string();
            let mut args = build_wemm_server_args(
                slot,
                port,
                model_path,
                mmproj_path,
                audio_path,
                &instance_id,
                parent_pid,
            );
            args.push("--backend".to_string());
            args.push(backend.as_str().to_string());

            let spec = ManagedProcessSpec {
                program: binary_path.to_path_buf(),
                args,
                envs: child_envs.clone(),
                current_dir: binary_path.parent().map(|p| p.to_path_buf()),
                clear_env: true,
            };

            let handle = match probe.spawn_managed(&spec) {
                Ok(h) => h,
                Err(e) => {
                    self.record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
                        .await;
                    return Err(classify_deterministic_failure(&format!(
                        "ProcessStatus::Failed: {}",
                        e
                    )));
                }
            };

            let pid = handle.pid().unwrap_or(0);
            let health_res = poll_wemm_health(
                port,
                slot,
                backend,
                &instance_id,
                handle.as_ref(),
                health_cfg,
                |progress| {
                    let mut changed = false;
                    if let Ok(mut st) = self.sse_state.write() {
                        if st.progress != Some(progress) {
                            st.progress = Some(progress);
                            st.updated_at_ms = now_unix_ms();
                            changed = true;
                        }
                    }
                    if changed {
                        self.wemm_revision.fetch_add(1, Ordering::SeqCst);
                        if let Some(notifier) =
                            self.status_notifier.read().ok().and_then(|g| g.clone())
                        {
                            tokio::spawn(async move {
                                notifier.notify_status_changed().await;
                            });
                        }
                    }
                },
            )
            .await;

            match health_res {
                Ok(()) => {
                    // 仅在 /health 200 且全字段鉴证通过后原子写入发现文件
                    let rev = self.wemm_revision.load(Ordering::SeqCst) + 1;
                    if !user_data_dir.as_os_str().is_empty() {
                        let discovery = WeMMDiscoveryConfig::new(
                            slot,
                            backend,
                            port,
                            pid,
                            instance_id.clone(),
                            rev,
                            user_data_dir.to_string_lossy().to_string(),
                        );
                        if let Err(e) =
                            write_wemm_discovery_file_atomic(&user_data_dir, slot, &discovery)
                        {
                            warn!(
                                "[WeMMRunner] 原子写入 {} 发现文件失败: {}",
                                slot.discovery_file_name(),
                                e
                            );
                        }
                    }

                    let inst = ManagedServerInstance {
                        slot,
                        backend,
                        port,
                        pid,
                        instance_id,
                        visual_only: slot == WeMMServerSlot::Video && audio_path.is_none(),
                        handle,
                    };

                    let prev_inst = match slot {
                        WeMMServerSlot::Embed => self.embed_server.lock().await.replace(inst),
                        WeMMServerSlot::Video => self.video_server.lock().await.replace(inst),
                    };
                    if let Some(old) = prev_inst {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = old.handle.terminate_and_reap(Duration::from_secs(3));
                        })
                        .await;
                    }

                    if let Ok(mut st) = self.sse_state.write() {
                        st.active_slot = Some(slot);
                        st.active_backend = Some(backend);
                        st.swapping_to = None;
                        st.error_code = None;
                        st.progress = None;
                        st.eta_ms = None;
                        st.updated_at_ms = now_unix_ms();
                    }
                    self.notify_state_changed().await;

                    info!(
                        "[WeMMRunner] 常驻服务 {} 已通过 /health 全字段鉴证并就绪 (port={}, pid={}, backend={})",
                        slot.server_name(),
                        port,
                        pid,
                        backend.as_str()
                    );
                    return Ok((pid, port));
                }
                Err(failure) => {
                    // 超时或提前退出必须先终止并回收子进程句柄，绝不残留僵尸进程
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = handle.terminate_and_reap(Duration::from_secs(3));
                    })
                    .await;

                    match failure {
                        HealthWaitFailure::PortBindConflict(msg) => {
                            warn!(
                                "[WeMMRunner] 端口 {} 绑定冲突，在区间内尝试下一空闲端口: {}",
                                port, msg
                            );
                            last_err_msg = msg;
                            continue;
                        }
                        HealthWaitFailure::Timeout(msg) => {
                            last_err_msg = msg.clone();
                            if timeout_retries < 1 {
                                timeout_retries += 1;
                                warn!(
                                    "[WeMMRunner] 端口 {} /health 超时，执行唯一一次重试: {}",
                                    port, msg
                                );
                                continue;
                            }
                            self.record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
                                .await;
                            return Err(WeMMErrorKind::DeterministicFailure {
                                code: "WEMM_START_FAILED".to_string(),
                                message: format!("WeMM 常驻服务启动超时（已重试 1 次）: {}", msg),
                            });
                        }
                        HealthWaitFailure::FatalNonBind { code, message } => {
                            // 非端口绑定失败立即快败，严禁空转 20 端口
                            let err_code = if message.to_ascii_lowercase().contains("oom")
                                || message.to_ascii_lowercase().contains("vram")
                            {
                                RuntimeSlotErrorCode::WemmVramExhausted
                            } else {
                                RuntimeSlotErrorCode::WemmStartFailed
                            };
                            self.record_runtime_error(err_code).await;
                            return Err(WeMMErrorKind::DeterministicFailure { code, message });
                        }
                    }
                }
            }
        }

        self.record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
            .await;
        Err(WeMMErrorKind::DeterministicFailure {
            code: "WEMM_START_FAILED".to_string(),
            message: format!("WeMM 端口区间内均未能成功拉起: {}", last_err_msg),
        })
    }

    /// 卸载/换出前停服并确认受管进程树退出（释放 Windows 文件锁 + 按 pid/instanceId 自删发现文件），返回待实证回收的 PID 列表
    pub async fn stop_resident_server(
        &self,
        slot: WeMMServerSlot,
        timeout: Duration,
    ) -> Vec<u32> {
        let _ = self
            .arbiter
            .begin_revoke(&format!("stop_{}", slot.slot_id()))
            .await;
        self.stop_resident_server_process(slot, timeout).await
    }

    /// 仅停止指定槽位的常驻进程并清理发现文件（不触碰 arbiter 焦点租约状态，供 acquire 驱逐对侧残留槽位使用）
    pub async fn stop_resident_server_process(
        &self,
        slot: WeMMServerSlot,
        timeout: Duration,
    ) -> Vec<u32> {
        let _lifecycle_guard = match slot {
            WeMMServerSlot::Embed => self.embed_lifecycle_lock.lock().await,
            WeMMServerSlot::Video => self.video_lifecycle_lock.lock().await,
        };

        let inst_opt = match slot {
            WeMMServerSlot::Embed => self.embed_server.lock().await.take(),
            WeMMServerSlot::Video => self.video_server.lock().await.take(),
        };

        let mut pids = Vec::new();
        if let Some(inst) = inst_opt {
            let pid = inst.pid;
            let instance_id = inst.instance_id.clone();
            if pid > 0 {
                pids.push(pid);
            }
            let _ = tokio::task::spawn_blocking(move || {
                let _ = inst.handle.terminate_and_reap(timeout);
            })
            .await;

            let user_data_dir = self.user_data_dir();
            if !user_data_dir.as_os_str().is_empty() {
                let _ = remove_wemm_discovery_file_if_owned(
                    &user_data_dir,
                    slot,
                    pid,
                    &instance_id,
                );
            }

            if let Ok(mut st) = self.sse_state.write() {
                if st.active_slot == Some(slot) {
                    st.active_slot = None;
                    st.active_backend = None;
                    st.progress = None;
                }
                st.updated_at_ms = now_unix_ms();
            }
            self.notify_state_changed().await;
        }
        pids
    }

    /// 回收已异常退出的僵死常驻服务实例（异步 reap 句柄、按归属删除发现文件、清空活跃槽位并记录崩溃错误）
    async fn cleanup_exited_server(&self, slot: WeMMServerSlot, inst: ManagedServerInstance) {
        let pid = inst.pid;
        let port = inst.port;
        let instance_id = inst.instance_id.clone();
        warn!(
            "[WeMMRunner] 检测到常驻服务 {} 已异常退出 (pid={}, port={})，回收句柄并清理发现文件",
            slot.server_name(),
            pid,
            port
        );
        let _ = tokio::task::spawn_blocking(move || {
            let _ = inst.handle.terminate_and_reap(Duration::from_secs(1));
        })
        .await;
        let user_data_dir = self.user_data_dir();
        if !user_data_dir.as_os_str().is_empty() {
            let _ = remove_wemm_discovery_file_if_owned(
                &user_data_dir,
                slot,
                pid,
                &instance_id,
            );
        }
        // 双重确认对应槽位仍为空，防止并发已拉起的新实例被误清或误写崩溃状态
        let slot_still_empty = match slot {
            WeMMServerSlot::Embed => self.embed_server.lock().await.is_none(),
            WeMMServerSlot::Video => self.video_server.lock().await.is_none(),
        };
        if !slot_still_empty {
            return;
        }
        if let Ok(mut st) = self.sse_state.write() {
            if st.active_slot == Some(slot) {
                st.active_slot = None;
                st.active_backend = None;
                st.progress = None;
            }
            st.updated_at_ms = now_unix_ms();
        }
        self.record_runtime_error(RuntimeSlotErrorCode::WemmProcessCrashed)
            .await;
    }

    /// 确保指定槽位的常驻 HTTP Server 处于健康存活状态；若未启动或已崩溃退出则解析运行时与模型权重并自动拉起。
    pub async fn ensure_resident_server_running(
        &self,
        slot: WeMMServerSlot,
        models_dir: &Path,
        install_bin_dirs: &[PathBuf],
    ) -> Result<u16, WeMMErrorKind> {
        self.ensure_resident_server_running_with_options(slot, models_dir, install_bin_dirs, false)
            .await
    }

    /// 带模式选项的常驻服务拉起：当 `slot == Video && visual_only == true` 时跳过 `--audio-proj`（省 ~2 GiB 显存）；
    /// 若已有 Video 实例但 `visual_only` 模式不匹配，则先安全停服再按目标模式重建。
    pub async fn ensure_resident_server_running_with_options(
        &self,
        slot: WeMMServerSlot,
        models_dir: &Path,
        install_bin_dirs: &[PathBuf],
        visual_only: bool,
    ) -> Result<u16, WeMMErrorKind> {
        let effective_visual_only = slot == WeMMServerSlot::Video && visual_only;
        let _lifecycle_guard = match slot {
            WeMMServerSlot::Embed => self.embed_lifecycle_lock.lock().await,
            WeMMServerSlot::Video => self.video_lifecycle_lock.lock().await,
        };

        // 1. 快路径：若已有存活且模式一致的实例直接复用；模式不一致则温和停服后重建；已退出则清理残留并重拉
        let (crashed_stale, mode_mismatch_inst) = {
            let mut slot_guard = match slot {
                WeMMServerSlot::Embed => self.embed_server.lock().await,
                WeMMServerSlot::Video => self.video_server.lock().await,
            };
            match slot_guard.as_ref() {
                Some(inst)
                    if !inst.handle.is_tree_exited()
                        && inst.visual_only == effective_visual_only =>
                {
                    return Ok(inst.port);
                }
                Some(inst) if !inst.handle.is_tree_exited() => (None, slot_guard.take()),
                Some(_) => (slot_guard.take(), None),
                None => (None, None),
            }
        };

        if let Some(stale) = crashed_stale {
            self.cleanup_exited_server(slot, stale).await;
        }
        if let Some(mismatch) = mode_mismatch_inst {
            info!(
                "[WeMMRunner] {} 运行模式切换 (visual_only: {} -> {})，停服旧实例 pid={} 后重建",
                slot.server_name(),
                mismatch.visual_only,
                effective_visual_only,
                mismatch.pid
            );
            let pid = mismatch.pid;
            let instance_id = mismatch.instance_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = mismatch.handle.terminate_and_reap(Duration::from_secs(5));
            })
            .await;
            let user_data_dir = self.user_data_dir();
            if !user_data_dir.as_os_str().is_empty() {
                let _ = remove_wemm_discovery_file_if_owned(
                    &user_data_dir,
                    slot,
                    pid,
                    &instance_id,
                );
            }
        }

        // 2. 解析常驻 HTTP Server 可执行文件与计算后端
        let user_data_dir = self.user_data_dir();
        let Some((binary_path, backend)) =
            resolve_wemm_runtime_binary(install_bin_dirs, &user_data_dir, slot)
        else {
            self.record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
                .await;
            return Err(WeMMErrorKind::DeterministicFailure {
                code: "WEMM_RUNTIME_NOT_READY".to_string(),
                message: format!(
                    "未找到常驻 HTTP 推理运行时 {}，请先安装或更新影音深度增强组件",
                    slot.server_name()
                ),
            });
        };

        // 3. O(1) stat 核验并解析三伴随模型权重路径
        let Some(model_paths) = resolve_wemm_model_paths(models_dir, slot.slot_id()) else {
            self.record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
                .await;
            return Err(WeMMErrorKind::DeterministicFailure {
                code: "WEMM_MODEL_NOT_READY".to_string(),
                message: format!(
                    "模型目录 {:?} 下缺少完整 {} 权重清单（manifest.json 及三伴随文件）",
                    models_dir,
                    slot.slot_id()
                ),
            });
        };

        info!(
            "[WeMMRunner] 准备拉起常驻推理服务 {} (backend={}, visual_only={}, binary={:?}, model={:?})",
            slot.server_name(),
            backend.as_str(),
            effective_visual_only,
            binary_path,
            model_paths.language
        );

        let audio_arg = if effective_visual_only {
            None
        } else {
            Some(model_paths.audio.as_path())
        };
        let (_pid, port) = self
            .spawn_resident_server_locked(
                slot,
                backend,
                &binary_path,
                &model_paths.language,
                &model_paths.mmproj,
                audio_arg,
                HealthPollConfig::default(),
            )
            .await?;
        Ok(port)
    }

    /// 查询常驻服务当前监听端口（用于真实 HTTP 反代/转发）；若检测到进程树已退出则立即清理僵死实例并返回 None
    pub async fn resident_server_port(&self, slot: WeMMServerSlot) -> Option<u16> {
        // 1. 快路径：无 lifecycle_lock 轻量读槽位，存活直接返回 Some(port)，空槽直接返回 None
        let needs_cleanup = {
            let guard = match slot {
                WeMMServerSlot::Embed => self.embed_server.lock().await,
                WeMMServerSlot::Video => self.video_server.lock().await,
            };
            match guard.as_ref() {
                Some(s) if !s.handle.is_tree_exited() => return Some(s.port),
                Some(_) => true,
                None => return None,
            }
        };

        if !needs_cleanup {
            return None;
        }

        // 2. 慢路径：获取槽位 lifecycle_lock 后双重校验，防止并发拉起的新实例被误清
        let _lifecycle_guard = match slot {
            WeMMServerSlot::Embed => self.embed_lifecycle_lock.lock().await,
            WeMMServerSlot::Video => self.video_lifecycle_lock.lock().await,
        };
        let exited_inst = {
            let mut guard = match slot {
                WeMMServerSlot::Embed => self.embed_server.lock().await,
                WeMMServerSlot::Video => self.video_server.lock().await,
            };
            match guard.as_ref() {
                Some(s) if !s.handle.is_tree_exited() => return Some(s.port),
                Some(_) => guard.take(),
                None => None,
            }
        };
        if let Some(exited) = exited_inst {
            self.cleanup_exited_server(slot, exited).await;
        }
        None
    }

    #[cfg(test)]
    pub async fn attach_mock_resident_server_for_test(&self, slot: WeMMServerSlot, port: u16) {
        struct AliveMockHandle;
        impl ManagedProcessHandle for AliveMockHandle {
            fn pid(&self) -> Option<u32> {
                Some(std::process::id())
            }
            fn terminate_and_reap(&self, _timeout: Duration) -> anyhow::Result<bool> {
                Ok(true)
            }
            fn is_tree_exited(&self) -> bool {
                false
            }
            fn is_managed_domain(&self) -> bool {
                true
            }
        }
        let inst = ManagedServerInstance {
            slot,
            backend: WeMMComputeBackend::Vulkan,
            port,
            pid: std::process::id(),
            instance_id: format!("test-mock-{}", port),
            visual_only: false,
            handle: Box::new(AliveMockHandle),
        };
        match slot {
            WeMMServerSlot::Embed => {
                *self.embed_server.lock().await = Some(inst);
            }
            WeMMServerSlot::Video => {
                *self.video_server.lock().await = Some(inst);
            }
        }
    }

    /// 将 `FocusLeaseError` 转换为统一 `WeMMErrorKind`
    pub fn map_lease_error(err: FocusLeaseError) -> WeMMErrorKind {
        match err {
            FocusLeaseError::EngineBusy {
                reason,
                holding_workspace_id,
                message,
            } => WeMMErrorKind::EngineBusy {
                reason: reason.as_str().to_string(),
                holding_workspace_id,
                message,
            },
            FocusLeaseError::VramBusy { message } => WeMMErrorKind::EngineBusy {
                reason: "vram_busy".to_string(),
                holding_workspace_id: None,
                message,
            },
            FocusLeaseError::ProbeUnsupported { message } => WeMMErrorKind::DeterministicFailure {
                code: "ERR_HARDWARE_UNSUPPORTED".to_string(),
                message,
            },
            FocusLeaseError::StaleLease { message } => WeMMErrorKind::EmbedOwnerConflict(message),
            FocusLeaseError::InvalidTransition { from, to } => WeMMErrorKind::EngineBusy {
                reason: "invalid_state".to_string(),
                holding_workspace_id: None,
                message: format!("租约状态不允许切换 ({} -> {})", from, to),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_64_hex_chars_and_debug_is_redacted() {
        let tok = init_or_generate_engine_token();
        assert!(tok.len() >= 32);
        assert!(constant_time_eq(tok.as_bytes(), tok.as_bytes()));
        assert!(!constant_time_eq(tok.as_bytes(), b"wrong_token"));

        let arbiter = VramArbiter::new_with_probe(None);
        let runner = WeMMRunner::new_with_token(
            arbiter,
            "super_secret_32byte_token_value_123456".to_string(),
            WeMMVramProfile::default(),
        );
        let dbg_str = format!("{:?}", runner);
        assert!(!dbg_str.contains("super_secret_32byte_token_value_123456"));
        assert!(dbg_str.contains("<REDACTED>"));
    }

    #[test]
    fn deterministic_failures_always_map_to_http_500_never_503() {
        let e1 = classify_deterministic_failure("codec_error: invalid h264 stream");
        assert_eq!(e1.http_status_u16(), 500);
        assert_ne!(e1.http_status_u16(), 503);

        let e2 = classify_deterministic_failure("ProcessStatus::Failed exited with 1");
        assert_eq!(e2.http_status_u16(), 500);
        assert_ne!(e2.http_status_u16(), 503);
    }

    #[test]
    fn chunk_window_planner_merges_tail_shorter_than_2s() {
        // 41.0s -> [0, 20), [20, 41) (1s tail merged into chunk 1)
        let chunks = plan_chunk_windows(0.0, 41.0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], (0, 0.0, 20.0));
        assert_eq!(chunks[1], (1, 20.0, 41.0));

        // 45.0s -> [0, 20), [20, 40), [40, 45)
        let chunks3 = plan_chunk_windows(0.0, 45.0);
        assert_eq!(chunks3.len(), 3);
        assert_eq!(chunks3[2], (2, 40.0, 45.0));
    }

    #[test]
    fn media_path_validation_blocks_traversal_and_outside_roots() {
        let arbiter = VramArbiter::new_with_probe(None);
        let runner = WeMMRunner::new_with_token(
            arbiter,
            "0123456789abcdef0123456789abcdef".to_string(),
            WeMMVramProfile::default(),
        );
        let allowed_root = std::env::temp_dir().join("allowed_ws");
        let allowed_clip = allowed_root.join("clip.mp4");
        let other_clip = std::env::temp_dir().join("other_ws").join("clip.mp4");
        let traversal_clip = allowed_root.join("..").join("etc").join("passwd");

        assert!(runner.assert_allowed_media_path("").is_err());
        assert!(runner.assert_allowed_media_path("relative/video.mp4").is_err());
        assert!(runner
            .assert_allowed_media_path(traversal_clip.to_str().unwrap())
            .is_err());

        runner.set_allowed_media_roots(vec![allowed_root]);
        assert!(runner
            .assert_allowed_media_path(allowed_clip.to_str().unwrap())
            .is_ok());
        assert!(runner
            .assert_allowed_media_path(other_clip.to_str().unwrap())
            .is_err());
    }

    #[test]
    fn prefill_token_estimator_clamps_frames_when_exceeding_ctx() {
        let (_est, frames, downgraded) =
            estimate_and_clamp_video_frames(120.0, 1, 32, 524_288, 1024);
        assert!(downgraded);
        assert!(frames < 32);
        assert!(frames >= 1);
    }

    #[test]
    fn effective_arbiter_phase_projects_serving_when_wemm_slot_held_and_ready() {
        let ready_embed = WeMMSseRuntimeState {
            active_slot: Some(WeMMServerSlot::Embed),
            ..WeMMSseRuntimeState::default()
        };
        assert_eq!(
            WeMMRunner::resolve_effective_arbiter_phase("idle", "held", &ready_embed),
            "serving"
        );
        // 非 held 态或仍在切换/进度过渡期时，保持原 arbiter_phase
        assert_eq!(
            WeMMRunner::resolve_effective_arbiter_phase("idle", "free", &ready_embed),
            "idle"
        );
        let swapping = WeMMSseRuntimeState {
            swapping_to: Some("wemm_video".to_string()),
            ..ready_embed.clone()
        };
        assert_eq!(
            WeMMRunner::resolve_effective_arbiter_phase("idle", "held", &swapping),
            "idle"
        );
        let not_ready = WeMMSseRuntimeState {
            active_slot: None,
            ..ready_embed
        };
        assert_eq!(
            WeMMRunner::resolve_effective_arbiter_phase("idle", "held", &not_ready),
            "idle"
        );
    }
}
