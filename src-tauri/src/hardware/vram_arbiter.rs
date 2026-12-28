// hardware/vram_arbiter.rs
// Issue 05 + WeMM Spec v1.10.0 §2.2.2 / §2.2.3 / §2.2.5 / Ticket 03:
// 统一 VRAM Arbiter 与模型无关单 GPU 槽位 focus_guard 租约仲裁器
//
// 硬性架构边界：
// - 本模块严禁直接调用任何平台 API（DXGI / PDH / Job Object / Metal / kqueue），
//   所有硬件探测与回收实证一律经 `PlatformProbe` 接缝执行。
// - `VramLeaseToken` 的 RAII `Drop` 仅作引用计数，绝不等同于物理显存已释放。

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore};
use tracing::{debug, info, warn};

use crate::hardware::model_broker::NamedModelBroker;
use crate::hardware::platform_probe::{
    default_platform_probe, now_unix_ms, unsupported_budget_snapshot, MemoryBudgetSnapshot,
    PlatformProbe, ProbeConfidence, ProbeSource, VramReclaimProof,
};

/// S4：显存异步探测单次超时上限（毫秒）
pub const BUDGET_PROBE_TIMEOUT_MS: u64 = 2_000;
/// S4：在途探针卡死超过 3×timeout 后标 poisoned 并允许至多 1 个替换探针恢复
const BUDGET_PROBE_POISON_MULTIPLIER: u32 = 3;

/// 1.5GB 绝对保底安全水位 (字节)
pub const MIN_SAFETY_WATERMARK_BYTES: u64 = (1.5 * 1024.0 * 1024.0 * 1024.0) as u64;
/// 15% 动态预算百分比
pub const SAFETY_WATERMARK_RATIO: f64 = 0.15;
/// 重算力 Worker 默认空闲防抖冷却时间 (30 秒)
pub const DEFAULT_IDLE_COOLDOWN_SECS: u64 = 30;

// ─────────────────────── FocusJob / focus_guard 规范常量 ───────────────────────

/// GPU 租约心跳存活性 TTL（秒）
pub const FOCUS_LEASE_TTL_SECS: u64 = 10;
/// 最后一个有效 GPU 请求结束后 IdleLease 热驻留时长（秒）
pub const FOCUS_IDLE_RESIDENCY_SECS: u64 = 30;
/// ReclaimPending 用户等待上限（毫秒）
pub const RECLAIM_PENDING_TIMEOUT_MS: u64 = 10_000;
/// ReclaimPending 退避重采样间隔（毫秒）
pub const RECLAIM_POLL_INTERVAL_MS: u64 = 250;
/// Quarantined 后台轮询回收间隔（秒）
pub const QUARANTINE_POLL_INTERVAL_SECS: u64 = 30;
/// 独立屏障 1：Wave 1 -> Wave 2 换入回收实证超时（毫秒）
pub const SWAP_BARRIER_MS: u64 = 10_000;
/// 独立屏障 2：P0 抢占让位墙钟总预算（毫秒，仅计让位与显存释放，不含冷载 LLM）
pub const P0_BUDGET_MS: u64 = 10_000;
/// 独立屏障 2：P0 抢占显存回收观察窗口（毫秒）
pub const P0_RECLAIM_BARRIER_MS: u64 = 3_000;
/// P0 进程树回收预留时间（毫秒）
pub const P0_REAP_RESERVE_MS: u64 = 1_500;
/// P0 协作软取消窗硬上限（毫秒）
pub const P0_SOFT_CANCEL_MAX_MS: u64 = 5_000;

/// 计算 P0 抢占软取消协作窗：
/// `softCancelBudgetMs = min(5000, p0BudgetMs - p0ReclaimBarrierMs - 1500)`
pub const fn compute_soft_cancel_budget_ms(p0_budget_ms: u64, p0_reclaim_barrier_ms: u64) -> u64 {
    let rem = p0_budget_ms
        .saturating_sub(p0_reclaim_barrier_ms)
        .saturating_sub(P0_REAP_RESERVE_MS);
    if rem < P0_SOFT_CANCEL_MAX_MS {
        rem
    } else {
        P0_SOFT_CANCEL_MAX_MS
    }
}

/// 任务执行优先级
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TaskPriority {
    /// P0 交互对话（最高优先级，允许打断冷却倒计时与抢占专注作业）
    P0InteractiveChat = 0,
    /// P1 主动生图 / Diffusion
    P1ActiveImageGen = 1,
    /// P2 后台批处理 / 离线索引 / GpuQuery
    P2BackgroundBatch = 2,
}

/// 仲裁器迁移状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArbiterPhase {
    Idle,
    Serving,
    Swapping,
    CoolingDown,
}

impl ArbiterPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArbiterPhase::Idle => "idle",
            ArbiterPhase::Serving => "serving",
            ArbiterPhase::Swapping => "swapping",
            ArbiterPhase::CoolingDown => "cooling_down",
        }
    }
}

/// DXGI 显存动态探测数据（兼容存量调用方）
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DxgiVramInfo {
    /// DXGI 可用预算 Budget（字节）
    pub budget_bytes: u64,
    /// 当前整卡显存使用量 CurrentUsage（字节）
    pub current_usage_bytes: u64,
    /// 是否来自真实 DXGI 1.4 原生探针
    pub is_dxgi_native: bool,
}

impl DxgiVramInfo {
    /// 计算动态安全水位 SafetyWatermark = max(1.5GB, Budget * 15%)
    pub fn safety_watermark_bytes(&self) -> u64 {
        let ratio_bytes = (self.budget_bytes as f64 * SAFETY_WATERMARK_RATIO) as u64;
        ratio_bytes.max(MIN_SAFETY_WATERMARK_BYTES)
    }

    /// 多 Worker 共驻准入公式：
    /// NewModelRequired <= Budget - CurrentUsage - SafetyWatermark
    pub fn can_coexist(&self, new_model_required_bytes: u64) -> bool {
        let watermark = self.safety_watermark_bytes();
        let free_budget = self
            .budget_bytes
            .saturating_sub(self.current_usage_bytes)
            .saturating_sub(watermark);
        new_model_required_bytes <= free_budget
    }

    /// 换出换入准入公式（扣除即将释放的目标 Worker 显存）：
    /// NewModelRequired <= Budget - (CurrentUsage - EvictingModelVRAM) - SafetyWatermark
    pub fn can_swap_in(&self, new_model_required_bytes: u64, evicting_vram_bytes: u64) -> bool {
        let watermark = self.safety_watermark_bytes();
        let adjusted_usage = self.current_usage_bytes.saturating_sub(evicting_vram_bytes);
        let free_budget = self
            .budget_bytes
            .saturating_sub(adjusted_usage)
            .saturating_sub(watermark);
        new_model_required_bytes <= free_budget
    }
}

/// 通过 `PlatformProbe` 接缝查询显存信息（框架层严禁直接调用 DXGI）
pub fn query_dxgi_vram() -> DxgiVramInfo {
    if let Some(probe) = default_platform_probe() {
        let snap = probe.sample_budget();
        if snap.budget_bytes > 0 {
            return DxgiVramInfo {
                budget_bytes: snap.budget_bytes,
                current_usage_bytes: snap.current_usage_bytes,
                is_dxgi_native: snap.source == ProbeSource::Dxgi,
            };
        }
    }
    fallback_static_vram()
}

/// 默认保底静态显存（8GB 显卡，已占用 2GB；仅作兼容存量快照兜底）
fn fallback_static_vram() -> DxgiVramInfo {
    DxgiVramInfo {
        budget_bytes: 8 * 1024 * 1024 * 1024,
        current_usage_bytes: 2 * 1024 * 1024 * 1024,
        is_dxgi_native: false,
    }
}

// ─────────────────────── 单 GPU 槽位 focus_guard 状态机 ───────────────────────

/// `(boot_id, monotonic_counter)` 纪元栅栏序号，防止引擎重启后撞号
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseSeq {
    pub boot_id: String,
    pub seq: u64,
}

/// 注册制作业持有的租约类型（模型无关）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FocusLeaseKind {
    GpuWave { job_kind: String, wave_idx: usize },
    GpuQuery { job_kind: String },
}

/// 单 GPU 槽位 `focus_guard` 租约状态机（Spec §2.2.2 / §2.2.5）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FocusLeaseState {
    /// 空闲（严禁残留未登记的已加载 GPU 进程）
    Free,
    /// 热驻留 30s 闲置租约（仅允许原子升级为 GpuQuery）
    IdleLease {
        server: String,
        job_kind: String,
        lease_id: String,
        lease_seq: LeaseSeq,
        workspace_id: Option<String>,
        idle_since_ms: u64,
    },
    /// 活跃独占租约（GpuWave 或 GpuQuery）
    Held {
        kind: FocusLeaseKind,
        lease_id: String,
        lease_seq: LeaseSeq,
        workspace_id: Option<String>,
        last_heartbeat_ms: u64,
    },
    /// 正在撤销（原子阻断新 GpuQuery 与新 Wave）
    Revoking {
        lease_id: Option<String>,
        reason: String,
    },
    /// 等待物理显存回收实证（250ms 退避重采样，上限 10s）
    ReclaimPending {
        pids: Vec<u32>,
        started_at_ms: u64,
        reason: String,
    },
    /// 物理显存回收超时隔离态（拒绝冲突 GPU 加载、每 30s 轮询回收、仅实证回收或重启引擎可解除）
    Quarantined {
        pids: Vec<u32>,
        since_ms: u64,
        reason: String,
    },
}

impl FocusLeaseState {
    pub fn as_str(&self) -> &'static str {
        match self {
            FocusLeaseState::Free => "free",
            FocusLeaseState::IdleLease { .. } => "idle_lease",
            FocusLeaseState::Held { .. } => "held",
            FocusLeaseState::Revoking { .. } => "revoking",
            FocusLeaseState::ReclaimPending { .. } => "reclaim_pending",
            FocusLeaseState::Quarantined { .. } => "quarantined",
        }
    }
}

/// `ERR_ENGINE_BUSY` 具体冲突原因
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineBusyReason {
    LlmActive,
    AudioActive,
    WemmSlotHeld,
    Quarantined,
    Revoking,
    ReclaimPending,
}

impl EngineBusyReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            EngineBusyReason::LlmActive => "llm_active",
            EngineBusyReason::AudioActive => "audio_active",
            EngineBusyReason::WemmSlotHeld => "wemm_slot_held",
            EngineBusyReason::Quarantined => "quarantined",
            EngineBusyReason::Revoking => "revoking",
            EngineBusyReason::ReclaimPending => "reclaim_pending",
        }
    }
}

/// 专注作业租约错误类型
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FocusLeaseError {
    #[error("ERR_ENGINE_BUSY ({reason:?}): {message}")]
    EngineBusy {
        reason: EngineBusyReason,
        holding_workspace_id: Option<String>,
        message: String,
    },
    #[error("ERR_VRAM_BUSY: {message}")]
    VramBusy { message: String },
    #[error("ERR_HARDWARE_UNSUPPORTED: {message}")]
    ProbeUnsupported { message: String },
    #[error("ERR_STALE_LEASE: {message}")]
    StaleLease { message: String },
    #[error("INVALID_TRANSITION ({from} -> {to})")]
    InvalidTransition { from: String, to: String },
}

impl FocusLeaseError {
    pub fn code(&self) -> &'static str {
        match self {
            FocusLeaseError::EngineBusy { .. } => "ERR_ENGINE_BUSY",
            FocusLeaseError::VramBusy { .. } => "ERR_VRAM_BUSY",
            FocusLeaseError::ProbeUnsupported { .. } => "ERR_HARDWARE_UNSUPPORTED",
            FocusLeaseError::StaleLease { .. } => "ERR_STALE_LEASE",
            FocusLeaseError::InvalidTransition { .. } => "ERR_INVALID_TRANSITION",
        }
    }
}

/// 成功签发的专注租约凭证
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusLeaseGrant {
    pub lease_id: String,
    pub lease_seq: LeaseSeq,
    pub job_kind: String,
    pub kind: FocusLeaseKind,
    pub workspace_id: Option<String>,
}

/// 仲裁器状态快照对外输出
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbiterStatusSnapshot {
    pub phase: ArbiterPhase,
    pub eta_ms: u64,
    pub queue_position: usize,
    pub vram_budget_mb: u64,
    pub vram_used_mb: u64,
}

/// 单飞在途显存探针槽位（支持超时降级与 3×timeout poisoned 替换恢复）
struct InFlightBudgetProbe {
    started_at: Instant,
    notify: Notify,
    result: StdMutex<Option<MemoryBudgetSnapshot>>,
    poisoned: AtomicBool,
}

#[derive(Default)]
struct BudgetProbeState {
    last_snapshot: Option<MemoryBudgetSnapshot>,
    in_flight: Option<Arc<InFlightBudgetProbe>>,
}

/// 显存租约门禁（全引擎唯一 GPU 准入权威：通用 LLM + Audio + 单 GPU 槽位 focus_guard）
pub struct VramArbiter {
    current_phase: RwLock<ArbiterPhase>,
    active_leases: AtomicUsize,
    active_worker_id: RwLock<Option<String>>,
    cooldown_until: Mutex<Option<Instant>>,
    swapping_eta_ms: Mutex<u64>,
    // ── focus_guard 扩展字段 ──
    probe: Option<Arc<dyn PlatformProbe>>,
    boot_id: RwLock<String>,
    lease_counter: AtomicU64,
    focus_state: RwLock<FocusLeaseState>,
    audio_active: AtomicBool,
    reclaim_poll_interval_ms: AtomicU64,
    // ── S4 异步单飞探针状态 ──
    budget_probe_timeout_ms: AtomicU64,
    budget_probe_state: Arc<StdMutex<BudgetProbeState>>,
    budget_replacement_sem: Arc<Semaphore>,
    // ── Ticket 02: Named Model Broker（一等 LlmModelSlotHeld 租约扩展） ──
    model_broker: Arc<NamedModelBroker>,
}

impl VramArbiter {
    /// 默认构造函数：自动挂载当前平台默认探针（Windows => WindowsProbe，非 Windows => None）
    pub fn new() -> Arc<Self> {
        Self::new_with_probe(default_platform_probe())
    }

    /// 带注入探针的构造函数（供生产及单测注入桩探针使用）
    pub fn new_with_probe(probe: Option<Arc<dyn PlatformProbe>>) -> Arc<Self> {
        Arc::new(VramArbiter {
            current_phase: RwLock::new(ArbiterPhase::Idle),
            active_leases: AtomicUsize::new(0),
            active_worker_id: RwLock::new(None),
            cooldown_until: Mutex::new(None),
            swapping_eta_ms: Mutex::new(0),
            probe,
            boot_id: RwLock::new(uuid::Uuid::new_v4().to_string()),
            lease_counter: AtomicU64::new(0),
            focus_state: RwLock::new(FocusLeaseState::Free),
            audio_active: AtomicBool::new(false),
            reclaim_poll_interval_ms: AtomicU64::new(RECLAIM_POLL_INTERVAL_MS),
            budget_probe_timeout_ms: AtomicU64::new(BUDGET_PROBE_TIMEOUT_MS),
            budget_probe_state: Arc::new(StdMutex::new(BudgetProbeState::default())),
            budget_replacement_sem: Arc::new(Semaphore::new(1)),
            model_broker: NamedModelBroker::new(),
        })
    }

    /// 获取 Named Model Broker（单语言模型槽位租约与事务切换仲裁器）
    pub fn model_broker(&self) -> Arc<NamedModelBroker> {
        self.model_broker.clone()
    }

    /// 供测试加速重采样轮询间隔（生产默认 250ms）
    #[cfg(test)]
    pub fn set_reclaim_poll_interval_ms(&self, interval_ms: u64) {
        self.reclaim_poll_interval_ms
            .store(interval_ms.max(1), Ordering::SeqCst);
    }

    /// 供测试覆盖异步显存探针超时上限（生产默认 2000ms）
    #[cfg(test)]
    pub fn set_budget_probe_timeout_ms(&self, timeout_ms: u64) {
        self.budget_probe_timeout_ms
            .store(timeout_ms.max(1), Ordering::SeqCst);
    }

    /// 获取已注册的平台探针（非 Windows 为 None）
    pub fn probe(&self) -> Option<Arc<dyn PlatformProbe>> {
        self.probe.clone()
    }

    /// 通过探针采样权威硬件预算快照；未注册探针时返回 fail-closed 快照
    pub fn sample_budget(&self) -> MemoryBudgetSnapshot {
        match &self.probe {
            Some(p) => p.sample_budget(),
            None => unsupported_budget_snapshot(),
        }
    }

    /// S4：非阻塞异步显存预算采样（单飞 + `spawn_blocking` + 2s 超时保守降级 + `3×timeout` poisoned 替换恢复）。
    ///
    /// - 并发请求共享同一个在途 `spawn_blocking` 探针，避免 DXGI/PDH 阻塞 Tokio worker 或堆积阻塞线程；
    /// - 单次等待超 `budget_probe_timeout` 时返回保守降级快照：若有历史快照则克隆并标 `stale=true, confidence=Low`
    ///   （不立即逐出在途槽），若尚无历史快照则返回 `net_vram_bytes=0, stale=true` 视作无空闲显存；
    /// - 若在途探针卡死超过 `3×timeout`，标记为 `poisoned` 并经 `Semaphore(1)` 至多放行 1 个替换探针恢复，
    ///   防止单次驱动抖动导致永久降级或无限创建后台线程。
    pub async fn sample_budget_async(&self) -> MemoryBudgetSnapshot {
        let Some(probe) = self.probe.clone() else {
            return unsupported_budget_snapshot();
        };

        let timeout_dur = Duration::from_millis(self.budget_probe_timeout_ms.load(Ordering::SeqCst).max(1));
        let poison_threshold = timeout_dur * BUDGET_PROBE_POISON_MULTIPLIER;

        let flight_to_wait: Option<Arc<InFlightBudgetProbe>> = {
            let mut st = self
                .budget_probe_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            let need_spawn_new: Option<Option<OwnedSemaphorePermit>> = match st.in_flight.as_ref() {
                None => Some(None),
                Some(existing) => {
                    if existing.started_at.elapsed() >= poison_threshold {
                        // 仅在成功获取替换名额并准备替换 in_flight 时才将旧探针标 poisoned，避免名额占满时丢弃有效样本
                        match self.budget_replacement_sem.clone().try_acquire_owned() {
                            Ok(permit) => {
                                if !existing.poisoned.swap(true, Ordering::SeqCst) {
                                    warn!(
                                        "[VRAM Arbiter] 在途显存探针持续超时 {:?}（>= 3×timeout），标为 poisoned 并放行单个替换探针",
                                        existing.started_at.elapsed()
                                    );
                                }
                                Some(Some(permit))
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    }
                }
            };

            if let Some(replacement_permit) = need_spawn_new {
                let flight = Arc::new(InFlightBudgetProbe {
                    started_at: Instant::now(),
                    notify: Notify::new(),
                    result: StdMutex::new(None),
                    poisoned: AtomicBool::new(false),
                });
                st.in_flight = Some(flight.clone());

                let state_arc = self.budget_probe_state.clone();
                let flight_bg = flight.clone();
                tokio::task::spawn_blocking(move || {
                    struct ProbeCleanupGuard {
                        state_arc: Arc<StdMutex<BudgetProbeState>>,
                        flight_bg: Arc<InFlightBudgetProbe>,
                    }
                    impl Drop for ProbeCleanupGuard {
                        fn drop(&mut self) {
                            let mut st_bg = self
                                .state_arc
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if st_bg
                                .in_flight
                                .as_ref()
                                .map(|cur| Arc::ptr_eq(cur, &self.flight_bg))
                                .unwrap_or(false)
                            {
                                st_bg.in_flight = None;
                            }
                            drop(st_bg);
                            self.flight_bg.notify.notify_waiters();
                        }
                    }

                    let _permit = replacement_permit;
                    let _cleanup = ProbeCleanupGuard {
                        state_arc: state_arc.clone(),
                        flight_bg: flight_bg.clone(),
                    };
                    let snap = probe.sample_budget();
                    if let Ok(mut res) = flight_bg.result.lock() {
                        *res = Some(snap.clone());
                    }
                    let mut st_bg = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                    // 仅未被标记 poisoned 的探针覆盖 last_snapshot
                    if !flight_bg.poisoned.load(Ordering::SeqCst) {
                        st_bg.last_snapshot = Some(snap);
                    }
                });

                Some(flight)
            } else {
                // 已有在途探针：若已 poisoned 且替换名额耗尽，直接走降级快照；否则复用等待
                st.in_flight
                    .as_ref()
                    .filter(|f| !f.poisoned.load(Ordering::SeqCst))
                    .cloned()
            }
        };

        if let Some(flight) = flight_to_wait {
            let notified = flight.notify.notified();
            tokio::pin!(notified);
            // 必须在读取 result 之前注册 waiter，彻底杜绝 notify_waiters() 丢失唤醒
            notified.as_mut().enable();
            if let Some(ready) = flight
                .result
                .lock()
                .ok()
                .and_then(|g| g.clone())
            {
                return ready;
            }
            if tokio::time::timeout(timeout_dur, notified).await.is_ok() {
                if let Some(ready) = flight
                    .result
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                {
                    return ready;
                }
            } else {
                warn!(
                    "[VRAM Arbiter] 异步显存探测超 {:?} 未返回，采用保守降级快照",
                    timeout_dur
                );
            }
        }

        // 超时或 poisoned 替换名额占用中：保守降级
        let cached = self
            .budget_probe_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_snapshot
            .clone();

        if let Some(mut last) = cached {
            last.stale = true;
            last.confidence = ProbeConfidence::Low;
            last.sampled_at_ms = now_unix_ms();
            last
        } else {
            let mut conservative = unsupported_budget_snapshot();
            conservative.probe_supported = true;
            conservative.stale = true;
            conservative.confidence = ProbeConfidence::Low;
            conservative
        }
    }

    /// 标记 Audio Worker 是否占用 GPU
    pub fn set_audio_active(&self, active: bool) {
        self.audio_active.store(active, Ordering::SeqCst);
    }

    pub fn is_audio_active(&self) -> bool {
        self.audio_active.load(Ordering::SeqCst)
    }

    /// 签发下一个单调递增的 `(boot_id, seq)` 纪元序号
    async fn next_lease_seq(&self) -> LeaseSeq {
        let boot_id = self.boot_id.read().await.clone();
        let seq = self.lease_counter.fetch_add(1, Ordering::SeqCst) + 1;
        LeaseSeq { boot_id, seq }
    }

    /// 获取当前 `focus_guard` 状态快照
    pub async fn focus_state(&self) -> FocusLeaseState {
        self.focus_state.read().await.clone()
    }

    /// 获取当前 `ArbiterPhase`
    pub async fn current_phase(&self) -> ArbiterPhase {
        *self.current_phase.read().await
    }

    /// 获取当前 `ArbiterPhase` 的 snake_case 字符串
    pub async fn arbiter_phase_str(&self) -> &'static str {
        self.current_phase.read().await.as_str()
    }

    /// 获取当前 `FocusLeaseState` 的 snake_case 字符串
    pub async fn focus_state_str(&self) -> &'static str {
        self.focus_state.read().await.as_str()
    }

    /// 当前是否允许启动新的专注作业（Quarantined 或探针不支持时强制 false）
    pub async fn can_start_focus_job(&self) -> bool {
        let probe_ok = self.probe.as_ref().map(|p| p.is_supported()).unwrap_or(false);
        if !probe_ok {
            return false;
        }
        !matches!(*self.focus_state.read().await, FocusLeaseState::Quarantined { .. })
    }

    /// 申请独占 GPU Wave 租约（非阻塞：冲突立即返回 ERR_ENGINE_BUSY）
    pub async fn acquire_focus_wave(
        &self,
        job_kind: &str,
        wave_idx: usize,
        workspace_id: Option<String>,
    ) -> Result<FocusLeaseGrant, FocusLeaseError> {
        if !self.probe.as_ref().map(|p| p.is_supported()).unwrap_or(false) {
            return Err(FocusLeaseError::ProbeUnsupported {
                message: "PlatformProbe 未注册，当前平台不支持专注 GPU 作业".to_string(),
            });
        }

        if self.has_active_leases() || self.model_broker.has_active_lease().await {
            return Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::LlmActive,
                holding_workspace_id: None,
                message: "通用 LLM 推理或命名模型租约正在占用 GPU".to_string(),
            });
        }
        if self.is_audio_active() {
            return Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::AudioActive,
                holding_workspace_id: None,
                message: "语音推理 Worker 正在占用 GPU".to_string(),
            });
        }

        let mut state = self.focus_state.write().await;
        match &*state {
            FocusLeaseState::Free => {}
            FocusLeaseState::IdleLease {
                workspace_id: holder,
                ..
            } => {
                // 若是另一工作区持有的热驻留，返回冲突；同工作区或无归属可先由上层停服转 Free
                if holder.is_some() && *holder != workspace_id {
                    return Err(FocusLeaseError::EngineBusy {
                        reason: EngineBusyReason::WemmSlotHeld,
                        holding_workspace_id: holder.clone(),
                        message: "GPU 专注槽位正被其他工作区热驻留占用".to_string(),
                    });
                }
            }
            FocusLeaseState::Held {
                workspace_id: holder,
                ..
            } => {
                return Err(FocusLeaseError::EngineBusy {
                    reason: EngineBusyReason::WemmSlotHeld,
                    holding_workspace_id: holder.clone(),
                    message: "GPU 专注槽位已被活跃任务持有".to_string(),
                });
            }
            FocusLeaseState::Revoking { .. } => {
                return Err(FocusLeaseError::EngineBusy {
                    reason: EngineBusyReason::Revoking,
                    holding_workspace_id: None,
                    message: "GPU 专注槽位正在撤销回收中".to_string(),
                });
            }
            FocusLeaseState::ReclaimPending { .. } => {
                return Err(FocusLeaseError::EngineBusy {
                    reason: EngineBusyReason::ReclaimPending,
                    holding_workspace_id: None,
                    message: "GPU 专注槽位正在等待物理显存回收实证".to_string(),
                });
            }
            FocusLeaseState::Quarantined { .. } => {
                return Err(FocusLeaseError::EngineBusy {
                    reason: EngineBusyReason::Quarantined,
                    holding_workspace_id: None,
                    message: "GPU 槽位处于 Quarantined 物理隔离态，拒绝冲突 GPU 加载".to_string(),
                });
            }
        }

        let lease_id = format!("lease_{}", uuid::Uuid::new_v4());
        let lease_seq = self.next_lease_seq().await;
        let kind = FocusLeaseKind::GpuWave {
            job_kind: job_kind.to_string(),
            wave_idx,
        };
        *state = FocusLeaseState::Held {
            kind: kind.clone(),
            lease_id: lease_id.clone(),
            lease_seq: lease_seq.clone(),
            workspace_id: workspace_id.clone(),
            last_heartbeat_ms: now_unix_ms(),
        };

        Ok(FocusLeaseGrant {
            lease_id,
            lease_seq,
            job_kind: job_kind.to_string(),
            kind,
            workspace_id,
        })
    }

    /// 续约心跳（校验 lease_id + lease_seq 纪元栅栏）
    pub async fn heartbeat_focus_lease(
        &self,
        lease_id: &str,
        lease_seq: &LeaseSeq,
    ) -> Result<(), FocusLeaseError> {
        let mut state = self.focus_state.write().await;
        match &mut *state {
            FocusLeaseState::Held {
                lease_id: cur_id,
                lease_seq: cur_seq,
                last_heartbeat_ms,
                ..
            } if cur_id == lease_id && cur_seq == lease_seq => {
                *last_heartbeat_ms = now_unix_ms();
                Ok(())
            }
            _ => Err(FocusLeaseError::StaleLease {
                message: "租约已失效或 lease_seq 不匹配".to_string(),
            }),
        }
    }

    /// 校验当前在途租约是否与调用方持有的 `(lease_id, lease_seq)` 一致
    pub async fn verify_lease_seq(&self, lease_id: &str, lease_seq: &LeaseSeq) -> bool {
        let state = self.focus_state.read().await;
        match &*state {
            FocusLeaseState::Held {
                lease_id: cur_id,
                lease_seq: cur_seq,
                ..
            } => cur_id == lease_id && cur_seq == lease_seq,
            _ => false,
        }
    }

    /// 检查 Held 租约是否已超过 `leaseTtlSec`（10s）未续约
    pub async fn is_held_lease_expired(&self, ttl_secs: u64) -> bool {
        let state = self.focus_state.read().await;
        match &*state {
            FocusLeaseState::Held {
                last_heartbeat_ms, ..
            } => now_unix_ms().saturating_sub(*last_heartbeat_ms) >= ttl_secs * 1000,
            _ => false,
        }
    }

    /// 将当前活跃 Wave 租约转为 30s 热驻留 `IdleLease`（Free 时严禁残留已加载 GPU 进程）
    pub async fn transition_to_idle_lease(
        &self,
        lease_id: &str,
        server: String,
    ) -> Result<LeaseSeq, FocusLeaseError> {
        let mut state = self.focus_state.write().await;
        match &*state {
            FocusLeaseState::Held {
                kind,
                lease_id: cur_id,
                lease_seq,
                workspace_id,
                ..
            } if cur_id == lease_id => {
                let job_kind = match kind {
                    FocusLeaseKind::GpuWave { job_kind, .. }
                    | FocusLeaseKind::GpuQuery { job_kind } => job_kind.clone(),
                };
                let seq = lease_seq.clone();
                let ws = workspace_id.clone();
                *state = FocusLeaseState::IdleLease {
                    server,
                    job_kind,
                    lease_id: cur_id.clone(),
                    lease_seq: seq.clone(),
                    workspace_id: ws,
                    idle_since_ms: now_unix_ms(),
                };
                Ok(seq)
            }
            _ => Err(FocusLeaseError::InvalidTransition {
                from: format!("{:?}", *state),
                to: "IdleLease".to_string(),
            }),
        }
    }

    /// 仅在 `IdleLease(expected_server)` 时原子升级为 `GpuQuery` 租约复用（Spec §2.2.4）
    /// 处于 `Free` / `GpuWave` / `Revoking` / `ReclaimPending` / `Quarantined` 一律拒绝
    pub async fn try_upgrade_idle_to_gpu_query(
        &self,
        expected_server: &str,
        job_kind: &str,
    ) -> Result<FocusLeaseGrant, FocusLeaseError> {
        let mut state = self.focus_state.write().await;
        match &*state {
            FocusLeaseState::IdleLease {
                server,
                lease_id,
                workspace_id,
                ..
            } if server == expected_server => {
                let lid = lease_id.clone();
                let ws = workspace_id.clone();
                let seq = self.next_lease_seq().await;
                let kind = FocusLeaseKind::GpuQuery {
                    job_kind: job_kind.to_string(),
                };
                *state = FocusLeaseState::Held {
                    kind: kind.clone(),
                    lease_id: lid.clone(),
                    lease_seq: seq.clone(),
                    workspace_id: ws.clone(),
                    last_heartbeat_ms: now_unix_ms(),
                };
                Ok(FocusLeaseGrant {
                    lease_id: lid,
                    lease_seq: seq,
                    job_kind: job_kind.to_string(),
                    kind,
                    workspace_id: ws,
                })
            }
            FocusLeaseState::Free => Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::WemmSlotHeld,
                holding_workspace_id: None,
                message: "当前无热驻留 IdleLease，GpuQuery 需 0ms 回退主检索路".to_string(),
            }),
            FocusLeaseState::Quarantined { .. } => Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::Quarantined,
                holding_workspace_id: None,
                message: "GPU 槽位处于 Quarantined 态，拒绝 GpuQuery".to_string(),
            }),
            _ => Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::WemmSlotHeld,
                holding_workspace_id: None,
                message: "GPU 槽位非 IdleLease 态，拒绝 GpuQuery".to_string(),
            }),
        }
    }

    /// 允许前台检索 `query_text` 在以下两种安全状态复用已热驻留的 `wemm-embed-server`：
    /// 1. `IdleLease(expected_server)`：原子升级为 `GpuQuery`，结束后需回退 `IdleLease` (`borrowed_from_wave = false`)；
    /// 2. `Held { kind: GpuWave { wave_idx: 0, .. } }`（Stage 2 音画联合检索后台波次）：
    ///    前台检索优先级高于后台分析，直接借用已加载的 `wemm-embed-server` 并刷新心跳，
    ///    不破坏原有 Wave 租约 (`borrowed_from_wave = true`)；
    /// 当处于 `Held { wave_idx: 1 }`（Stage 3 长视频深度理解）或 `Free`/`Revoking`/`Quarantined` 时仍然拒绝。
    pub async fn try_acquire_gpu_query_or_borrow_embed_wave(
        &self,
        expected_server: &str,
        job_kind: &str,
    ) -> Result<(FocusLeaseGrant, bool), FocusLeaseError> {
        let mut state = self.focus_state.write().await;
        match &mut *state {
            FocusLeaseState::IdleLease {
                server,
                lease_id,
                workspace_id,
                ..
            } if server == expected_server => {
                let lid = lease_id.clone();
                let ws = workspace_id.clone();
                let seq = self.next_lease_seq().await;
                let kind = FocusLeaseKind::GpuQuery {
                    job_kind: job_kind.to_string(),
                };
                *state = FocusLeaseState::Held {
                    kind: kind.clone(),
                    lease_id: lid.clone(),
                    lease_seq: seq.clone(),
                    workspace_id: ws.clone(),
                    last_heartbeat_ms: now_unix_ms(),
                };
                Ok((
                    FocusLeaseGrant {
                        lease_id: lid,
                        lease_seq: seq,
                        job_kind: job_kind.to_string(),
                        kind,
                        workspace_id: ws,
                    },
                    false,
                ))
            }
            FocusLeaseState::Held {
                kind:
                    FocusLeaseKind::GpuWave {
                        job_kind: cur_kind,
                        wave_idx: 0,
                    },
                lease_id,
                lease_seq,
                workspace_id,
                last_heartbeat_ms,
            } if cur_kind == job_kind => {
                *last_heartbeat_ms = now_unix_ms();
                Ok((
                    FocusLeaseGrant {
                        lease_id: lease_id.clone(),
                        lease_seq: lease_seq.clone(),
                        job_kind: job_kind.to_string(),
                        kind: FocusLeaseKind::GpuQuery {
                            job_kind: job_kind.to_string(),
                        },
                        workspace_id: workspace_id.clone(),
                    },
                    true,
                ))
            }
            FocusLeaseState::Free => Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::WemmSlotHeld,
                holding_workspace_id: None,
                message: "当前无热驻留 IdleLease，GpuQuery 需 0ms 回退主检索路".to_string(),
            }),
            FocusLeaseState::Quarantined { .. } => Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::Quarantined,
                holding_workspace_id: None,
                message: "GPU 槽位处于 Quarantined 态，拒绝 GpuQuery".to_string(),
            }),
            _ => Err(FocusLeaseError::EngineBusy {
                reason: EngineBusyReason::WemmSlotHeld,
                holding_workspace_id: None,
                message: "GPU 槽位非 IdleLease 或 Stage 2 Embed Wave 态，拒绝 GpuQuery".to_string(),
            }),
        }
    }

    /// `GpuQuery` 结束后原子回退为 `IdleLease`（重置 30s 闲置计时）
    pub async fn downgrade_gpu_query_to_idle(
        &self,
        lease_id: &str,
        server: String,
    ) -> Result<(), FocusLeaseError> {
        let mut state = self.focus_state.write().await;
        match &*state {
            FocusLeaseState::Held {
                kind: FocusLeaseKind::GpuQuery { job_kind },
                lease_id: cur_id,
                lease_seq,
                workspace_id,
                ..
            } if cur_id == lease_id => {
                *state = FocusLeaseState::IdleLease {
                    server,
                    job_kind: job_kind.clone(),
                    lease_id: cur_id.clone(),
                    lease_seq: lease_seq.clone(),
                    workspace_id: workspace_id.clone(),
                    idle_since_ms: now_unix_ms(),
                };
                Ok(())
            }
            _ => Err(FocusLeaseError::InvalidTransition {
                from: format!("{:?}", *state),
                to: "IdleLease".to_string(),
            }),
        }
    }

    /// 原子转入 `Revoking`（卸载/抢占/休眠前阻断新 GpuQuery 与新 Wave）
    pub async fn begin_revoke(&self, reason: &str) -> Option<String> {
        let mut state = self.focus_state.write().await;
        match &*state {
            FocusLeaseState::Held { lease_id, .. } | FocusLeaseState::IdleLease { lease_id, .. } => {
                let lid = lease_id.clone();
                // 递增序号立即作废在途 lease_seq
                self.lease_counter.fetch_add(1, Ordering::SeqCst);
                *state = FocusLeaseState::Revoking {
                    lease_id: Some(lid.clone()),
                    reason: reason.to_string(),
                };
                Some(lid)
            }
            FocusLeaseState::Revoking { lease_id, .. } => lease_id.clone(),
            _ => None,
        }
    }

    /// OS 休眠唤醒（PBT_APMRESUMEAUTOMATIC）：强制 revoke 全部在途/闲置租约并推进纪元序号
    pub async fn revoke_all_on_os_resume(&self) -> bool {
        let mut state = self.focus_state.write().await;
        match &*state {
            FocusLeaseState::Held { lease_id, .. } | FocusLeaseState::IdleLease { lease_id, .. } => {
                let lid = lease_id.clone();
                self.lease_counter.fetch_add(1, Ordering::SeqCst);
                *state = FocusLeaseState::Revoking {
                    lease_id: Some(lid),
                    reason: "os_resume".to_string(),
                };
                warn!("[VRAM Arbiter] 休眠唤醒事件触发：已强制 revoke 全部在途/闲置租约");
                true
            }
            _ => false,
        }
    }

    /// 进入 `ReclaimPending` 并按 250ms 退避重采样等待物理显存回收实证。
    /// - 实证成功（`process_tree_exited && gpu_reclaim_observed && probe_valid`）→ 回 `Free`；
    /// - 超时 `barrier_ms`（如 10s）仍未实证 → **绝不伪造回 `Free`**，转入 `Quarantined` 隔离态并返回 `Err(VramBusy)`。
    pub async fn await_reclaim_or_quarantine(
        &self,
        pids: Vec<u32>,
        barrier_ms: u64,
        reason: &str,
    ) -> Result<VramReclaimProof, FocusLeaseError> {
        {
            let mut state = self.focus_state.write().await;
            *state = FocusLeaseState::ReclaimPending {
                pids: pids.clone(),
                started_at_ms: now_unix_ms(),
                reason: reason.to_string(),
            };
        }

        let Some(probe) = self.probe.clone() else {
            // 探针能力缺失平台通用规则：若 pids 为空则保守退回 Free，否则 fail-closed 进 Quarantined
            if pids.is_empty() {
                *self.focus_state.write().await = FocusLeaseState::Free;
                return Ok(VramReclaimProof {
                    process_tree_exited: true,
                    gpu_reclaim_observed: true,
                    consecutive_zero_samples: 2,
                    probe_valid: false,
                });
            }
            *self.focus_state.write().await = FocusLeaseState::Quarantined {
                pids,
                since_ms: now_unix_ms(),
                reason: format!("probe_missing:{}", reason),
            };
            return Err(FocusLeaseError::VramBusy {
                message: "reclaim_degraded: 探针缺失无法实证显存回收，槽位已转入 Quarantined".to_string(),
            });
        };

        let poll_ms = self.reclaim_poll_interval_ms.load(Ordering::SeqCst).max(1);
        let deadline = Instant::now() + Duration::from_millis(barrier_ms);

        loop {
            let pids_for_probe = pids.clone();
            let probe_clone = probe.clone();
            let proof = tokio::task::spawn_blocking(move || probe_clone.prove_reclaim(&pids_for_probe))
                .await
                .unwrap_or(VramReclaimProof {
                    process_tree_exited: false,
                    gpu_reclaim_observed: false,
                    consecutive_zero_samples: 0,
                    probe_valid: false,
                });

            if proof.is_reclaimed() {
                *self.focus_state.write().await = FocusLeaseState::Free;
                info!(
                    "[VRAM Arbiter] 物理显存回收实证通过 (reason={}, consecutive_zero={})",
                    reason, proof.consecutive_zero_samples
                );
                return Ok(proof);
            }

            if Instant::now() >= deadline {
                warn!(
                    "[VRAM Arbiter] reclaim_degraded: 等待 {}ms 后仍未实证物理显存回收 (pids={:?}, proof={:?})，GPU 槽位转入 Quarantined",
                    barrier_ms, pids, proof
                );
                *self.focus_state.write().await = FocusLeaseState::Quarantined {
                    pids,
                    since_ms: now_unix_ms(),
                    reason: format!("reclaim_degraded:{}", reason),
                };
                return Err(FocusLeaseError::VramBusy {
                    message: format!(
                        "reclaim_degraded: 等待 {}ms 后物理显存未实证归零，GPU 槽位已隔离为 Quarantined",
                        barrier_ms
                    ),
                });
            }

            let sleep_dur = Duration::from_millis(poll_ms).min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    /// 单次 Quarantined 恢复轮询（每 30s 由后台任务调用，或由测试直接驱动）
    pub async fn poll_quarantine_recovery(&self) -> bool {
        let pids = {
            let state = self.focus_state.read().await;
            match &*state {
                FocusLeaseState::Quarantined { pids, .. } => pids.clone(),
                _ => return false,
            }
        };

        let Some(probe) = self.probe.clone() else {
            return false;
        };

        let proof = tokio::task::spawn_blocking(move || probe.prove_reclaim(&pids))
            .await
            .unwrap_or(VramReclaimProof {
                process_tree_exited: false,
                gpu_reclaim_observed: false,
                consecutive_zero_samples: 0,
                probe_valid: false,
            });

        if proof.is_reclaimed() {
            let mut state = self.focus_state.write().await;
            if matches!(*state, FocusLeaseState::Quarantined { .. }) {
                *state = FocusLeaseState::Free;
                info!("[VRAM Arbiter] Quarantined 后台轮询实证显存已回收，槽位恢复 Free");
                return true;
            }
        }
        false
    }

    /// 启动 Quarantined 每 30s 后台轮询任务
    pub fn spawn_quarantine_monitor(self: &Arc<Self>, poll_interval: Duration) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(poll_interval).await;
                let Some(arbiter) = weak.upgrade() else {
                    break;
                };
                if matches!(*arbiter.focus_state.read().await, FocusLeaseState::Quarantined { .. }) {
                    let _ = arbiter.poll_quarantine_recovery().await;
                }
            }
        })
    }

    /// 引擎重启恢复出口：重置 Quarantined 并刷新 boot_id，恢复 Free
    pub async fn reset_quarantine_on_engine_restart(&self) {
        *self.boot_id.write().await = uuid::Uuid::new_v4().to_string();
        self.lease_counter.store(0, Ordering::SeqCst);
        *self.focus_state.write().await = FocusLeaseState::Free;
        info!("[VRAM Arbiter] 引擎重启恢复出口触发：已刷新 boot_id 并重置槽位为 Free");
    }

    /// P0 交互抢占让位路径（独立屏障 `p0BudgetMs = 10000`, `p0ReclaimBarrierMs = 3000`,
    /// `softCancelBudgetMs = min(5000, p0BudgetMs - p0ReclaimBarrierMs - 1500)`）：
    /// 1. 原子置 `Revoking("p0_preempt")`
    /// 2. 经 `softCancelBudgetMs` 协作软取消窗
    /// 3. 超窗或未释放走进程树级 `teardown_pids_fn()`（`terminate_and_reap`）
    /// 4. 在 `p0ReclaimBarrierMs` 内观察回收实证；若未归零记 `reclaim_degraded`，并在 `p0BudgetMs` 硬上限内
    ///    按 250ms 重采样真实 Adapter 预算；超上限仍不达标立即 fail-fast 返回 `ERR_VRAM_BUSY`。
    pub async fn preempt_for_p0<F, Fut, T>(
        &self,
        required_vram_bytes: u64,
        p0_budget_ms: u64,
        p0_reclaim_barrier_ms: u64,
        soft_cancel_fn: F,
        teardown_pids_fn: T,
    ) -> Result<(), FocusLeaseError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
        T: FnOnce() -> Vec<u32>,
    {
        let start = Instant::now();
        let total_deadline = start + Duration::from_millis(p0_budget_ms);
        let soft_budget_ms = compute_soft_cancel_budget_ms(p0_budget_ms, p0_reclaim_barrier_ms);

        // 若当前本就空闲且非 Quarantined，直接检查真实预算
        let needs_preempt = !matches!(*self.focus_state.read().await, FocusLeaseState::Free);
        if needs_preempt {
            let _ = self.begin_revoke("p0_preempt").await;

            // 1. 协作软取消窗
            let soft_ok = if soft_budget_ms > 0 {
                tokio::time::timeout(Duration::from_millis(soft_budget_ms), soft_cancel_fn())
                    .await
                    .unwrap_or(false)
            } else {
                false
            };

            if !soft_ok {
                warn!(
                    "[VRAM Arbiter] P0 软取消超窗 ({}ms) 或未完成，升级进程树级 terminate_and_reap",
                    soft_budget_ms
                );
            }

            // 2. 进程树强杀与回收，拿到需要实证回收的 PIDs
            let pids = teardown_pids_fn();

            // 3. 在 p0ReclaimBarrierMs 窗口内尝试实证显存归零
            let remaining_ms = total_deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            let barrier_ms = p0_reclaim_barrier_ms.min(remaining_ms);

            if let Some(probe) = self.probe.clone() {
                let poll_ms = self.reclaim_poll_interval_ms.load(Ordering::SeqCst).max(1);
                let reclaim_deadline = Instant::now() + Duration::from_millis(barrier_ms);
                let mut reclaimed = false;

                while Instant::now() <= reclaim_deadline {
                    let pids_c = pids.clone();
                    let probe_c = probe.clone();
                    let proof = tokio::task::spawn_blocking(move || probe_c.prove_reclaim(&pids_c))
                        .await
                        .unwrap_or(VramReclaimProof {
                            process_tree_exited: false,
                            gpu_reclaim_observed: false,
                            consecutive_zero_samples: 0,
                            probe_valid: false,
                        });
                    if proof.is_reclaimed() {
                        reclaimed = true;
                        break;
                    }
                    if Instant::now() >= reclaim_deadline {
                        break;
                    }
                    let wait = Duration::from_millis(poll_ms)
                        .min(reclaim_deadline.saturating_duration_since(Instant::now()));
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                }

                if !reclaimed {
                    warn!(
                        "[VRAM Arbiter] P0 抢占 reclaim_degraded：{}ms 内未观测到完全归零，转为重采样真实 Adapter 预算直至 p0BudgetMs={}ms 上限",
                        barrier_ms, p0_budget_ms
                    );
                } else {
                    *self.focus_state.write().await = FocusLeaseState::Free;
                }
            }
        }

        // 4. P0 加载前重采样真实 Adapter 预算，超 p0BudgetMs 硬上限立即 fail-fast 返回 ERR_VRAM_BUSY
        let poll_ms = self.reclaim_poll_interval_ms.load(Ordering::SeqCst).max(1);
        loop {
            let snap = self.sample_budget_async().await;
            if snap.net_vram_bytes >= required_vram_bytes {
                // 若此前在 Revoking/ReclaimPending 且预算已达标，避免留在 Revoking 死锁
                let mut state = self.focus_state.write().await;
                if matches!(
                    *state,
                    FocusLeaseState::Revoking { .. } | FocusLeaseState::ReclaimPending { .. }
                ) {
                    *state = FocusLeaseState::Free;
                }
                return Ok(());
            }

            if Instant::now() >= total_deadline {
                warn!(
                    "[VRAM Arbiter] P0 抢占超 {}ms 硬上限仍预算不足 (net={}B < req={}B)，立即 fail-fast 返回 ERR_VRAM_BUSY",
                    p0_budget_ms, snap.net_vram_bytes, required_vram_bytes
                );
                return Err(FocusLeaseError::VramBusy {
                    message: format!(
                        "ERR_VRAM_BUSY: P0 让位超 {}ms 硬上限，当前净显存 {}MB 不足所需 {}MB",
                        p0_budget_ms,
                        snap.net_vram_mb,
                        required_vram_bytes / (1024 * 1024)
                    ),
                });
            }

            let wait = Duration::from_millis(poll_ms)
                .min(total_deadline.saturating_duration_since(Instant::now()));
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }

    // ─────────────────────── 既有兼容接口（全量保留） ───────────────────────

    /// 获取当前阶段
    pub async fn phase(&self) -> ArbiterPhase {
        *self.current_phase.read().await
    }

    /// 当前是否有活跃的任务租约正在执行 (in-flight)
    pub fn has_active_leases(&self) -> bool {
        self.active_leases.load(Ordering::SeqCst) > 0
    }

    /// 尝试进入原子状态迁移段 (Atomic Swapping Phase)
    /// 返回 Ok(()) 表示获准独占切换；如果当前正在 Swapping，返回 Err(eta_ms)
    pub async fn begin_atomic_swap(&self, eta_ms: u64) -> Result<(), u64> {
        let mut phase_guard = self.current_phase.write().await;
        if *phase_guard == ArbiterPhase::Swapping {
            let eta = *self.swapping_eta_ms.lock().await;
            return Err(eta);
        }

        // 永不强杀 in-flight
        if self.has_active_leases() {
            let eta = *self.swapping_eta_ms.lock().await;
            return Err(eta.max(3000));
        }

        *phase_guard = ArbiterPhase::Swapping;
        *self.swapping_eta_ms.lock().await = eta_ms;
        *self.cooldown_until.lock().await = None;
        info!("[VRAM Arbiter] 进入不可中断原子迁移段，预估 ETA: {}ms", eta_ms);
        Ok(())
    }

    /// 完成原子状态迁移
    pub async fn finish_atomic_swap(&self, new_worker_id: String) {
        let mut phase_guard = self.current_phase.write().await;
        *self.active_worker_id.write().await = Some(new_worker_id);
        *phase_guard = ArbiterPhase::Serving;
        *self.swapping_eta_ms.lock().await = 0;
        info!("[VRAM Arbiter] 原子迁移完成，进入 Serving 状态");
    }

    /// 启动重算力空闲防抖冷却 (默认 30s)
    pub async fn start_idle_cooldown(&self, cooldown_duration: Duration) {
        let mut phase_guard = self.current_phase.write().await;
        if *phase_guard == ArbiterPhase::Serving && !self.has_active_leases() {
            *phase_guard = ArbiterPhase::CoolingDown;
            *self.cooldown_until.lock().await = Some(Instant::now() + cooldown_duration);
            debug!("[VRAM Arbiter] 开启空闲冷却防抖倒计时: {:?}", cooldown_duration);
        }
    }

    /// 当有 P0 请求到达时，检查并允许提前中断空闲倒计时
    pub async fn check_and_interrupt_cooldown_for_p0(&self) -> bool {
        let mut phase_guard = self.current_phase.write().await;
        if *phase_guard == ArbiterPhase::CoolingDown && !self.has_active_leases() {
            *phase_guard = ArbiterPhase::Idle;
            *self.cooldown_until.lock().await = None;
            debug!("[VRAM Arbiter] P0 交互请求抢占，成功中断冷却倒计时");
            return true;
        }
        false
    }

    /// 申请租约：若是 P0 允许中断冷却；如果正在 swapping 或 Quarantined 则返回失败
    pub async fn acquire_lease(&self, priority: TaskPriority) -> Result<VramLeaseToken<'_>, u64> {
        if priority == TaskPriority::P0InteractiveChat {
            self.check_and_interrupt_cooldown_for_p0().await;
        }

        // Quarantined 隔离态下拒绝冲突 GPU 加载
        if matches!(*self.focus_state.read().await, FocusLeaseState::Quarantined { .. }) {
            return Err(QUARANTINE_POLL_INTERVAL_SECS * 1000);
        }

        let phase = *self.current_phase.read().await;
        if phase == ArbiterPhase::Swapping {
            let eta = *self.swapping_eta_ms.lock().await;
            return Err(eta.max(1000));
        }

        self.active_leases.fetch_add(1, Ordering::SeqCst);
        let mut phase_guard = self.current_phase.write().await;
        if *phase_guard != ArbiterPhase::Serving {
            *phase_guard = ArbiterPhase::Serving;
        }

        Ok(VramLeaseToken {
            leases_ref: &self.active_leases,
        })
    }

    /// 获取对外暴露的状态快照，并附带真实探测到的整卡已用显存（MB）。
    ///
    /// - 当平台无真实硬件探针或探针未拿到有效预算（`!probe_supported || budget_mb == 0`）时，
    ///   第二返回值严格为 `None`，避免将 `fallback_static_vram()` 的静态保底假值透出给 UI。
    /// - 若单次探测超时但 `sample_budget_async()` 回退到了上一次真实历史快照（`stale = true`
    ///   且 `budget_mb > 0`），仍沿用最近一次真实值，避免 UI 显存条因单次抖动瞬时归零闪烁；
    ///   首次探测即超时且无历史快照时 `budget_bytes == 0`，严格返回 `None`。
    pub async fn get_status_snapshot_with_real_usage(&self) -> (ArbiterStatusSnapshot, Option<u64>) {
        let phase = *self.current_phase.read().await;
        let eta_ms = if phase == ArbiterPhase::Swapping {
            *self.swapping_eta_ms.lock().await
        } else {
            0
        };

        let snap = self.sample_budget_async().await;
        let b_mb = snap.budget_bytes / (1024 * 1024);
        let (budget_mb, used_mb, real_used_mb) = if snap.probe_supported && b_mb > 0 {
            let u_mb = snap.current_usage_bytes / (1024 * 1024);
            (b_mb, u_mb, Some(u_mb))
        } else {
            let fb = fallback_static_vram();
            (
                fb.budget_bytes / (1024 * 1024),
                fb.current_usage_bytes / (1024 * 1024),
                None,
            )
        };

        (
            ArbiterStatusSnapshot {
                phase,
                eta_ms,
                queue_position: 0,
                vram_budget_mb: budget_mb,
                vram_used_mb: used_mb,
            },
            real_used_mb,
        )
    }

    /// 获取对外暴露的状态快照
    pub async fn get_status_snapshot(&self) -> ArbiterStatusSnapshot {
        self.get_status_snapshot_with_real_usage().await.0
    }
}

/// 租约句柄（RAII 仅维护引用计数，绝不单独等同于物理显存已释放）
#[derive(Debug)]
pub struct VramLeaseToken<'a> {
    leases_ref: &'a AtomicUsize,
}

impl<'a> Drop for VramLeaseToken<'a> {
    fn drop(&mut self) {
        self.leases_ref.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_cancel_budget_formula_matches_spec() {
        // default: min(5000, 10000 - 3000 - 1500) = min(5000, 5500) = 5000
        assert_eq!(compute_soft_cancel_budget_ms(10_000, 3_000), 5_000);
        // tighter budget: min(5000, 7000 - 3000 - 1500) = 2500
        assert_eq!(compute_soft_cancel_budget_ms(7_000, 3_000), 2_500);
        // saturated underflow
        assert_eq!(compute_soft_cancel_budget_ms(3_000, 3_000), 0);
    }

    #[tokio::test]
    async fn sample_budget_async_degrades_on_timeout_and_recovers_after_poison_window() {
        use crate::hardware::platform_probe::{
            compute_discrete_net_vram, MemoryPressureLevel, PlatformProbe,
        };
        use std::sync::atomic::AtomicUsize;

        struct HangThenHealthyProbe {
            calls: AtomicUsize,
            hang_first_ms: u64,
        }

        impl PlatformProbe for HangThenHealthyProbe {
            fn platform_name(&self) -> &'static str {
                "windows-test"
            }
            fn is_supported(&self) -> bool {
                true
            }
            fn sample_budget(&self) -> MemoryBudgetSnapshot {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // 第一次调用模拟驱动卡死
                    std::thread::sleep(Duration::from_millis(self.hang_first_ms));
                }
                let budget = 12 * 1024 * 1024 * 1024u64;
                let usage = 2 * 1024 * 1024 * 1024u64;
                let (wm, net) = compute_discrete_net_vram(budget, usage);
                MemoryBudgetSnapshot {
                    platform: "windows".to_string(),
                    probe_supported: true,
                    source: ProbeSource::Dxgi,
                    confidence: ProbeConfidence::High,
                    is_unified_memory: false,
                    budget_bytes: budget,
                    current_usage_bytes: usage,
                    safety_watermark_bytes: wm,
                    net_vram_bytes: net,
                    net_vram_mb: net / (1024 * 1024),
                    physical_vram_mb: budget / (1024 * 1024),
                    free_ram_mb: 16384,
                    pressure: MemoryPressureLevel::Normal,
                    sampled_at_ms: now_unix_ms(),
                    stale: false,
                }
            }
            fn prove_reclaim(&self, _pids: &[u32]) -> VramReclaimProof {
                VramReclaimProof {
                    process_tree_exited: true,
                    gpu_reclaim_observed: true,
                    consecutive_zero_samples: 2,
                    probe_valid: true,
                }
            }
            fn spawn_managed(
                &self,
                _spec: &crate::hardware::platform_probe::ManagedProcessSpec,
            ) -> anyhow::Result<Box<dyn crate::hardware::platform_probe::ManagedProcessHandle>> {
                anyhow::bail!("unused in test")
            }
            fn on_resume(
                &self,
                _cb: crate::hardware::platform_probe::ResumeCallback,
            ) -> anyhow::Result<crate::hardware::platform_probe::ProbeSubscription> {
                Ok(crate::hardware::platform_probe::ProbeSubscription::noop())
            }
            fn on_memory_pressure(
                &self,
                _cb: crate::hardware::platform_probe::MemoryPressureCallback,
            ) -> anyhow::Result<crate::hardware::platform_probe::ProbeSubscription> {
                Ok(crate::hardware::platform_probe::ProbeSubscription::noop())
            }
        }

        let probe = Arc::new(HangThenHealthyProbe {
            calls: AtomicUsize::new(0),
            hang_first_ms: 400,
        });
        let arbiter = VramArbiter::new_with_probe(Some(probe.clone()));
        arbiter.set_budget_probe_timeout_ms(50);

        // 1. 首次并发采样：触发超时，无历史快照 => 保守降级 (stale=true, net_vram_bytes=0)，单飞只调用 1 次
        let (s1, s2) = tokio::join!(arbiter.sample_budget_async(), arbiter.sample_budget_async());
        assert!(s1.stale && s2.stale, "超时应返回 stale 保守降级快照");
        assert_eq!(s1.net_vram_bytes, 0, "无历史快照时应视作无空闲显存");
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1, "并发请求应共享同一单飞探针");

        // 2. 等待超过 3×timeout (150ms)，触发 poisoned 替换探针立即恢复为健康快照
        tokio::time::sleep(Duration::from_millis(170)).await;
        let recovered = arbiter.sample_budget_async().await;
        assert!(!recovered.stale, "3×timeout 后替换探针应成功恢复");
        assert_eq!(recovered.confidence, ProbeConfidence::High);
        assert!(recovered.net_vram_bytes > 0);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    }
}
