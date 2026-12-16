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
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::engine::focus_job::{
    CancelToken, FocusJob, FocusJobController, FocusJobProfile, FocusJobRegistry, WaveSpec,
};
use crate::hardware::{
    compute_soft_cancel_budget_ms, FocusLeaseError, FocusLeaseState, ManagedProcessHandle,
    ManagedProcessSpec, MemoryBudgetSnapshot, ProbeConfidence, ProbeSource, VramArbiter,
    FOCUS_IDLE_RESIDENCY_SECS, FOCUS_LEASE_TTL_SECS, P0_BUDGET_MS, P0_RECLAIM_BARRIER_MS,
    SWAP_BARRIER_MS,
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

/// 经 Gate 0-b 校准的参数化显存/调度档位配置（Spec §2.4）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeMMVramProfile {
    pub profile_ver: String,
    pub stage2_min_net_mb: u64,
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
            stage3_standard_min_net_mb: 7372,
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

/// `GET /api/wemm/profile` 权威响应载荷
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeMMProfileResponse {
    pub snapshot: MemoryBudgetSnapshot,
    pub probe_supported: bool,
    pub source: ProbeSource,
    pub confidence: ProbeConfidence,
    pub profile: WeMMVramProfile,
    pub quarantined: bool,
    pub can_start: bool,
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
}

/// 托管 Server 实例句柄
struct ManagedServerInstance {
    #[allow(dead_code)]
    slot: WeMMServerSlot,
    port: u16,
    pid: u32,
    handle: Box<dyn ManagedProcessHandle>,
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
                min_net_vram_mb: self.profile.stage3_standard_min_net_mb,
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

/// WeMM 运行时管理器（持有双常驻 Server、FocusJobController、鉴权令牌与在途请求表）
pub struct WeMMRunner {
    arbiter: Arc<VramArbiter>,
    controller: Arc<FocusJobController>,
    focus_job: Arc<WeMMFocusJob>,
    /// 32B 随机令牌（Debug 输出强制脱敏，绝不写入日志或 argv）
    auth_token: String,
    /// 允许访问的媒体根目录白名单（为空时仅做严格绝对路径 + 防穿越校验）
    allowed_media_roots: Arc<RwLock<Vec<PathBuf>>>,
    /// 活跃在途请求表（request_id -> ActiveRequestEntry）
    active_requests: Arc<Mutex<HashMap<String, ActiveRequestEntry>>>,
    /// 已结束请求 ID 集合（供 POST /api/wemm/cancel/:requestId 幂等返回 200 { cancelled: false }）
    completed_requests: Arc<Mutex<HashSet<String>>>,
    /// Single-Flight `Cancelling` 态标记
    cancelling_flag: Arc<AtomicBool>,
    /// 常驻 `wemm-embed-server` 实例
    embed_server: Arc<Mutex<Option<ManagedServerInstance>>>,
    /// 常驻 `wemm-video-server` 实例
    video_server: Arc<Mutex<Option<ManagedServerInstance>>>,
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
            auth_token,
            allowed_media_roots: Arc::new(RwLock::new(Vec::new())),
            active_requests,
            completed_requests: Arc::new(Mutex::new(HashSet::new())),
            cancelling_flag,
            embed_server: Arc::new(Mutex::new(None)),
            video_server: Arc::new(Mutex::new(None)),
            heartbeat_interval_ms: profile.stream_heartbeat_interval_ms,
            profile,
        })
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

    /// 构造 `GET /api/wemm/profile` 权威响应
    pub async fn get_profile_snapshot(&self) -> WeMMProfileResponse {
        let snapshot = self.arbiter.sample_budget();
        let quarantined = matches!(
            self.arbiter.focus_state().await,
            FocusLeaseState::Quarantined { .. }
        );
        let can_start = self.arbiter.can_start_focus_job().await;
        WeMMProfileResponse {
            probe_supported: snapshot.probe_supported,
            source: snapshot.source,
            confidence: snapshot.confidence,
            snapshot,
            profile: self.profile.clone(),
            quarantined,
            can_start,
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

    /// 检查并登记新的活跃请求（拒绝重复活跃 request_id 与 Cancelling 态下的 P2/GpuQuery）
    pub async fn register_active_request(
        &self,
        request_id: String,
        workspace_id: String,
        slot: WeMMServerSlot,
    ) -> Result<ActiveRequestEntry, WeMMErrorKind> {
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

    /// 通过 `PlatformProbe::spawn_managed` 拉起常驻 `wemm-embed-server` 或 `wemm-video-server`。
    /// 令牌仅经环境变量 `FIREFLY_ENGINE_TOKEN` 传递，严禁写入命令行 `args` 或日志。
    pub async fn spawn_resident_server(
        &self,
        slot: WeMMServerSlot,
        binary_path: &Path,
        model_path: &Path,
        mmproj_path: Option<&Path>,
        port: u16,
    ) -> Result<u32, WeMMErrorKind> {
        let Some(probe) = self.arbiter.probe() else {
            return Err(WeMMErrorKind::DeterministicFailure {
                code: "ERR_HARDWARE_UNSUPPORTED".to_string(),
                message: "PlatformProbe 未注册，拒绝拉起 WeMM GPU 常驻服务".to_string(),
            });
        };

        let mut args = vec![
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--model".to_string(),
            model_path.to_string_lossy().to_string(),
        ];
        if let Some(mmp) = mmproj_path {
            args.push("--mmproj".to_string());
            args.push(mmp.to_string_lossy().to_string());
        }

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

        // 令牌仅通过环境变量传递，严禁出现在 args 中
        let envs = vec![
            (ENGINE_TOKEN_ENV_VAR.to_string(), self.auth_token.clone()),
            ("WER_DONT_SHOW_UI".to_string(), "1".to_string()),
        ];

        let spec = ManagedProcessSpec {
            program: binary_path.to_path_buf(),
            args,
            envs,
            current_dir: binary_path.parent().map(|p| p.to_path_buf()),
        };

        let handle = probe.spawn_managed(&spec).map_err(|e| {
            classify_deterministic_failure(&format!("ProcessStatus::Failed: {}", e))
        })?;

        let pid = handle.pid().unwrap_or(0);
        let inst = ManagedServerInstance {
            slot,
            port,
            pid,
            handle,
        };

        match slot {
            WeMMServerSlot::Embed => {
                *self.embed_server.lock().await = Some(inst);
            }
            WeMMServerSlot::Video => {
                *self.video_server.lock().await = Some(inst);
            }
        }

        info!(
            "[WeMMRunner] 常驻服务 {} 已通过 PlatformProbe::spawn_managed 启动 (port={}, pid={})",
            slot.server_name(),
            port,
            pid
        );
        Ok(pid)
    }

    /// 卸载/换出前停服并确认受管进程树退出（释放 Windows 文件锁），返回待实证回收的 PID 列表
    pub async fn stop_resident_server(
        &self,
        slot: WeMMServerSlot,
        timeout: Duration,
    ) -> Vec<u32> {
        let _ = self
            .arbiter
            .begin_revoke(&format!("stop_{}", slot.slot_id()))
            .await;

        let inst_opt = match slot {
            WeMMServerSlot::Embed => self.embed_server.lock().await.take(),
            WeMMServerSlot::Video => self.video_server.lock().await.take(),
        };

        let mut pids = Vec::new();
        if let Some(inst) = inst_opt {
            if inst.pid > 0 {
                pids.push(inst.pid);
            }
            let _ = tokio::task::spawn_blocking(move || {
                let _ = inst.handle.terminate_and_reap(timeout);
            })
            .await;
        }
        pids
    }

    /// 查询常驻服务当前监听端口（用于真实 HTTP 反代/转发）
    pub async fn resident_server_port(&self, slot: WeMMServerSlot) -> Option<u16> {
        match slot {
            WeMMServerSlot::Embed => self.embed_server.lock().await.as_ref().map(|s| s.port),
            WeMMServerSlot::Video => self.video_server.lock().await.as_ref().map(|s| s.port),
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
}
