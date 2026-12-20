// engine/focus_job.rs
// WeMM Spec v1.10.0 §2.2.5 / Ticket 03:
// 模型无关通用专注作业框架（FocusJob / FocusJobRegistry / FocusJobController / CancelToken）
//
// 职责边界：
// - 框架只管「借 GPU、还 GPU、证明真的还了、Wave 换入屏障、Quarantined 隔离、P0 抢占让位」，
//   不关心具体模型业务（分段、向量维度、摘要 Schema 均由作业层实现）。
// - 严禁直接调用任何平台 API（DXGI / PDH / Job Object 等），一律经 VramArbiter + PlatformProbe。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::hardware::{
    compute_soft_cancel_budget_ms, FocusLeaseError, FocusLeaseGrant, LeaseSeq, VramArbiter,
    FOCUS_IDLE_RESIDENCY_SECS, FOCUS_LEASE_TTL_SECS, P0_BUDGET_MS, P0_RECLAIM_BARRIER_MS,
    SWAP_BARRIER_MS,
};

/// 轻量协作式取消令牌（零额外 crate 特性依赖，支持跨线程与异步等待）
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelTokenInner>,
}

#[derive(Default)]
struct CancelTokenInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelTokenInner {
                cancelled: AtomicBool::new(false),
                notify: Notify::new(),
            }),
        }
    }

    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            self.inner.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.inner.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// 单个 Wave 阶段规格描述（模型无关）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveSpec {
    pub wave_idx: usize,
    pub name: String,
    pub server_slot: String,
    pub min_net_vram_mb: u64,
}

/// 专注作业调度时序与预算配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusJobProfile {
    pub swap_barrier_ms: u64,
    pub p0_budget_ms: u64,
    pub p0_reclaim_barrier_ms: u64,
    pub soft_cancel_budget_ms: u64,
    pub lease_ttl_sec: u64,
    pub idle_residency_sec: u64,
}

impl Default for FocusJobProfile {
    fn default() -> Self {
        Self {
            swap_barrier_ms: SWAP_BARRIER_MS,
            p0_budget_ms: P0_BUDGET_MS,
            p0_reclaim_barrier_ms: P0_RECLAIM_BARRIER_MS,
            soft_cancel_budget_ms: compute_soft_cancel_budget_ms(
                P0_BUDGET_MS,
                P0_RECLAIM_BARRIER_MS,
            ),
            lease_ttl_sec: FOCUS_LEASE_TTL_SECS,
            idle_residency_sec: FOCUS_IDLE_RESIDENCY_SECS,
        }
    }
}

/// 模型无关专注作业注册接口（Spec §2.2.5）
///
/// 对齐规范：`FocusJob { kind, waves: WaveSpec[], profile, onPreempt, onResume, onQuarantine }`
pub trait FocusJob: Send + Sync {
    /// 作业类型唯一标识（WeMM 首个接入方为 `"wemm_av"`）
    fn kind(&self) -> &'static str;

    /// 该作业包含的有序 Wave 列表
    fn waves(&self) -> Vec<WaveSpec>;

    /// 作业级屏障/预算配置
    fn profile(&self) -> FocusJobProfile {
        FocusJobProfile::default()
    }

    /// 当前由该作业托管、需在回收实证时核验显存归零的进程 PID 列表
    fn active_pids(&self) -> Vec<u32> {
        Vec::new()
    }

    /// 被 P0/P1 或休眠唤醒抢占时的回调
    fn on_preempt(&self, reason: &str);

    /// 抢占/压力解除后允许恢复时的回调
    fn on_resume(&self);

    /// 物理显存回收超时进入 Quarantined 时的回调（上层须置队列 paused_vram_busy 且禁止换入下个 Wave）
    fn on_quarantine(&self, reason: &str);
}

/// 注册制作业表（新增作业只注册 kind 与 profile，严禁复制租约代码）
#[derive(Default)]
pub struct FocusJobRegistry {
    jobs: RwLock<HashMap<String, Arc<dyn FocusJob>>>,
}

impl FocusJobRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            jobs: RwLock::new(HashMap::new()),
        })
    }

    pub fn register(&self, job: Arc<dyn FocusJob>) -> Result<(), String> {
        let kind = job.kind().to_string();
        let mut map = self
            .jobs
            .write()
            .map_err(|_| "FocusJobRegistry lock poisoned".to_string())?;
        if map.contains_key(&kind) {
            return Err(format!("FocusJob kind '{}' 已注册", kind));
        }
        map.insert(kind, job);
        Ok(())
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn FocusJob>> {
        self.jobs.read().ok().and_then(|m| m.get(kind).cloned())
    }

    pub fn list_kinds(&self) -> Vec<String> {
        self.jobs
            .read()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn all_jobs(&self) -> Vec<Arc<dyn FocusJob>> {
        self.jobs
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

/// 专注作业统一控制器（封装 VramArbiter + FocusJobRegistry，驱动全生命周期）
pub struct FocusJobController {
    arbiter: Arc<VramArbiter>,
    registry: Arc<FocusJobRegistry>,
}

impl FocusJobController {
    pub fn new(arbiter: Arc<VramArbiter>, registry: Arc<FocusJobRegistry>) -> Arc<Self> {
        Arc::new(Self { arbiter, registry })
    }

    pub fn arbiter(&self) -> &Arc<VramArbiter> {
        &self.arbiter
    }

    pub fn registry(&self) -> &Arc<FocusJobRegistry> {
        &self.registry
    }

    /// 为指定已注册作业申请 `wave_idx` 独占 GPU 租约
    pub async fn start_wave(
        &self,
        kind: &str,
        wave_idx: usize,
        workspace_id: Option<String>,
    ) -> Result<FocusLeaseGrant, FocusLeaseError> {
        let job = self.registry.get(kind).ok_or_else(|| {
            FocusLeaseError::InvalidTransition {
                from: "unregistered".to_string(),
                to: format!("GpuWave({}:{})", kind, wave_idx),
            }
        })?;

        let waves = job.waves();
        let wave_spec = waves.get(wave_idx).ok_or_else(|| {
            FocusLeaseError::InvalidTransition {
                from: format!("kind={}", kind),
                to: format!("missing_wave_{}", wave_idx),
            }
        })?;

        // 准入前检查当前净显存预算（S4：经异步单飞探针，不阻塞 Tokio worker）
        let snap = self.arbiter.sample_budget_async().await;
        if !snap.probe_supported {
            return Err(FocusLeaseError::ProbeUnsupported {
                message: "PlatformProbe 未注册，当前平台拒绝启动 GPU Wave".to_string(),
            });
        }
        if snap.net_vram_mb < wave_spec.min_net_vram_mb {
            return Err(FocusLeaseError::VramBusy {
                message: format!(
                    "当前净显存 {}MB 低于 Wave {} ({}) 最低要求 {}MB",
                    snap.net_vram_mb, wave_idx, wave_spec.name, wave_spec.min_net_vram_mb
                ),
            });
        }

        self.arbiter
            .acquire_focus_wave(kind, wave_idx, workspace_id)
            .await
    }

    /// Wave N -> Wave N+1 换入屏障（独立常量 `swap_barrier_ms = 10000`）：
    /// 1. 原子置 `Revoking` 阻断新请求；
    /// 2. 严格等待 `process_tree_exited && gpu_reclaim_observed`；
    /// 3. 超时置 `reclaim_degraded` + 触发 `job.on_quarantine(...)` + 槽位转入 `Quarantined`，
    ///    **严禁降级放行换入下一个 Wave**；
    /// 4. 回收实证通过后重采样真实净显存，确认达标再签发下一 Wave 租约。
    pub async fn swap_wave(
        &self,
        kind: &str,
        to_wave_idx: usize,
        workspace_id: Option<String>,
        evicted_pids: Vec<u32>,
    ) -> Result<FocusLeaseGrant, FocusLeaseError> {
        let job = self.registry.get(kind).ok_or_else(|| {
            FocusLeaseError::InvalidTransition {
                from: "unregistered".to_string(),
                to: format!("swap_wave({}:{})", kind, to_wave_idx),
            }
        })?;
        let profile = job.profile();
        let waves = job.waves();
        let next_wave = waves.get(to_wave_idx).ok_or_else(|| {
            FocusLeaseError::InvalidTransition {
                from: format!("kind={}", kind),
                to: format!("missing_wave_{}", to_wave_idx),
            }
        })?;

        let _ = self.arbiter.begin_revoke("wave_swap").await;

        if let Err(err) = self
            .arbiter
            .await_reclaim_or_quarantine(evicted_pids, profile.swap_barrier_ms, "wave_swap")
            .await
        {
            warn!(
                "[FocusJobController] kind={} 换入 Wave {} 显存回收超时 (reclaim_degraded)，已隔离为 Quarantined 并严禁放行换入",
                kind, to_wave_idx
            );
            job.on_quarantine("reclaim_degraded_wave_swap");
            return Err(err);
        }

        // 回收实证通过后独立校验下一 Wave 所需净显存
        let snap = self.arbiter.sample_budget_async().await;
        if snap.net_vram_mb < next_wave.min_net_vram_mb {
            return Err(FocusLeaseError::VramBusy {
                message: format!(
                    "换入 Wave {} 前复检净显存不足: {}MB < {}MB",
                    to_wave_idx, snap.net_vram_mb, next_wave.min_net_vram_mb
                ),
            });
        }

        self.arbiter
            .acquire_focus_wave(kind, to_wave_idx, workspace_id)
            .await
    }

    /// 结束当前 Wave 并转入 30s `IdleLease` 热驻留
    pub async fn enter_idle_lease(
        &self,
        lease_id: &str,
        server: String,
    ) -> Result<LeaseSeq, FocusLeaseError> {
        self.arbiter.transition_to_idle_lease(lease_id, server).await
    }

    /// 仅在 `IdleLease(expected_server)` 时原子升级为 `GpuQuery`
    pub async fn acquire_gpu_query(
        &self,
        expected_server: &str,
        kind: &str,
    ) -> Result<FocusLeaseGrant, FocusLeaseError> {
        self.arbiter
            .try_upgrade_idle_to_gpu_query(expected_server, kind)
            .await
    }

    /// 前台搜索高优获取 `GpuQuery`：支持 `IdleLease(expected_server)` 升级，
    /// 以及在 Stage 2 (`wave_idx == 0`) 后台波次期间热借用已驻留的 `wemm-embed-server`
    pub async fn acquire_gpu_query_or_borrow_embed_wave(
        &self,
        expected_server: &str,
        kind: &str,
    ) -> Result<(FocusLeaseGrant, bool), FocusLeaseError> {
        self.arbiter
            .try_acquire_gpu_query_or_borrow_embed_wave(expected_server, kind)
            .await
    }

    /// `GpuQuery` 结束回退 `IdleLease`
    pub async fn release_gpu_query(
        &self,
        lease_id: &str,
        server: String,
    ) -> Result<(), FocusLeaseError> {
        self.arbiter.downgrade_gpu_query_to_idle(lease_id, server).await
    }

    /// P0 抢占让位：通知所有已注册作业 `on_preempt`，再执行 VramArbiter 10s 让位总预算路径
    pub async fn preempt_for_p0<F, Fut, T>(
        &self,
        active_kind: Option<&str>,
        required_vram_bytes: u64,
        soft_cancel_fn: F,
        teardown_pids_fn: T,
    ) -> Result<(), FocusLeaseError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
        T: FnOnce() -> Vec<u32>,
    {
        let profile = active_kind
            .and_then(|k| self.registry.get(k))
            .map(|j| j.profile())
            .unwrap_or_default();

        for job in self.registry.all_jobs() {
            job.on_preempt("p0_preempt");
        }

        self.arbiter
            .preempt_for_p0(
                required_vram_bytes,
                profile.p0_budget_ms,
                profile.p0_reclaim_barrier_ms,
                soft_cancel_fn,
                teardown_pids_fn,
            )
            .await
    }

    /// 系统休眠唤醒事件出口：强制 revoke 全部在途/闲置租约并通知所有注册作业
    pub async fn handle_os_resume(&self) -> bool {
        let revoked = self.arbiter.revoke_all_on_os_resume().await;
        for job in self.registry.all_jobs() {
            job.on_preempt("os_resume");
        }
        info!("[FocusJobController] OS 休眠唤醒处理完成 (revoked={})", revoked);
        revoked
    }

    /// 启动独立异步续约心跳任务（与推理阻塞线程彻底解耦，维持 leaseTtlSec = 10 存活）
    pub fn spawn_lease_heartbeat_task(
        &self,
        lease_id: String,
        lease_seq: LeaseSeq,
        interval: Duration,
        cancel: CancelToken,
    ) -> tokio::task::JoinHandle<()> {
        let arbiter = self.arbiter.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        debug!("[FocusJobController] 租约心跳任务收到取消信号退出 (lease_id={})", lease_id);
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {
                        if let Err(e) = arbiter.heartbeat_focus_lease(&lease_id, &lease_seq).await {
                            debug!("[FocusJobController] 租约心跳终止 ({}): {}", lease_id, e);
                            break;
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::{
        compute_discrete_net_vram, now_unix_ms, EngineBusyReason, FocusLeaseKind, FocusLeaseState,
        ManagedProcessHandle, ManagedProcessSpec, MemoryBudgetSnapshot, MemoryPressureCallback,
        MemoryPressureLevel, PlatformProbe, ProbeConfidence, ProbeSource, ProbeSubscription,
        ResumeCallback, VramReclaimProof,
    };
    use std::sync::atomic::{AtomicU32, AtomicU64};

    /// 测试用可控桩探针（不触碰任何真实 OS API）
    struct MockPlatformProbe {
        budget_bytes: AtomicU64,
        usage_bytes: AtomicU64,
        reclaim_succeeds: AtomicBool,
    }

    impl MockPlatformProbe {
        fn new(budget_gb: u64, usage_gb: u64, reclaim_succeeds: bool) -> Arc<Self> {
            Arc::new(Self {
                budget_bytes: AtomicU64::new(budget_gb * 1024 * 1024 * 1024),
                usage_bytes: AtomicU64::new(usage_gb * 1024 * 1024 * 1024),
                reclaim_succeeds: AtomicBool::new(reclaim_succeeds),
            })
        }

        fn set_reclaim(&self, ok: bool) {
            self.reclaim_succeeds.store(ok, Ordering::SeqCst);
        }

        fn set_usage_gb(&self, usage_gb: u64) {
            self.usage_bytes
                .store(usage_gb * 1024 * 1024 * 1024, Ordering::SeqCst);
        }
    }

    impl PlatformProbe for MockPlatformProbe {
        fn platform_name(&self) -> &'static str {
            "mock_windows"
        }

        fn is_supported(&self) -> bool {
            true
        }

        fn sample_budget(&self) -> MemoryBudgetSnapshot {
            let budget = self.budget_bytes.load(Ordering::SeqCst);
            let usage = self.usage_bytes.load(Ordering::SeqCst);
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
            let ok = self.reclaim_succeeds.load(Ordering::SeqCst);
            VramReclaimProof {
                process_tree_exited: true,
                gpu_reclaim_observed: ok,
                consecutive_zero_samples: if ok { 2 } else { 0 },
                probe_valid: true,
            }
        }

        fn spawn_managed(
            &self,
            _spec: &ManagedProcessSpec,
        ) -> anyhow::Result<Box<dyn ManagedProcessHandle>> {
            Err(anyhow::anyhow!("mock spawn unused in focus_job unit tests"))
        }

        fn on_resume(&self, _cb: ResumeCallback) -> anyhow::Result<ProbeSubscription> {
            Ok(ProbeSubscription::noop())
        }

        fn on_memory_pressure(
            &self,
            _cb: MemoryPressureCallback,
        ) -> anyhow::Result<ProbeSubscription> {
            Ok(ProbeSubscription::noop())
        }
    }

    /// 第二个桩作业 kind（Ticket 03 验收判据：测试目录内注册第二个桩作业 kind，零租约代码复制）
    struct StubSecondFocusJob {
        preempt_count: AtomicU32,
        quarantine_count: AtomicU32,
        swap_barrier_ms: u64,
        p0_budget_ms: u64,
        p0_reclaim_barrier_ms: u64,
    }

    impl StubSecondFocusJob {
        fn new(swap_barrier_ms: u64, p0_budget_ms: u64, p0_reclaim_barrier_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                preempt_count: AtomicU32::new(0),
                quarantine_count: AtomicU32::new(0),
                swap_barrier_ms,
                p0_budget_ms,
                p0_reclaim_barrier_ms,
            })
        }
    }

    impl FocusJob for StubSecondFocusJob {
        fn kind(&self) -> &'static str {
            "stub_second_job"
        }

        fn waves(&self) -> Vec<WaveSpec> {
            vec![
                WaveSpec {
                    wave_idx: 0,
                    name: "stub_wave_1".to_string(),
                    server_slot: "stub_slot_a".to_string(),
                    min_net_vram_mb: 3072,
                },
                WaveSpec {
                    wave_idx: 1,
                    name: "stub_wave_2".to_string(),
                    server_slot: "stub_slot_b".to_string(),
                    min_net_vram_mb: 7372,
                },
            ]
        }

        fn profile(&self) -> FocusJobProfile {
            FocusJobProfile {
                swap_barrier_ms: self.swap_barrier_ms,
                p0_budget_ms: self.p0_budget_ms,
                p0_reclaim_barrier_ms: self.p0_reclaim_barrier_ms,
                soft_cancel_budget_ms: compute_soft_cancel_budget_ms(
                    self.p0_budget_ms,
                    self.p0_reclaim_barrier_ms,
                ),
                lease_ttl_sec: 10,
                idle_residency_sec: 30,
            }
        }

        fn on_preempt(&self, _reason: &str) {
            self.preempt_count.fetch_add(1, Ordering::SeqCst);
        }

        fn on_resume(&self) {}

        fn on_quarantine(&self, _reason: &str) {
            self.quarantine_count.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn second_stub_job_reuses_full_focus_guard_lifecycle_without_duplicating_lease_code() {
        let probe = MockPlatformProbe::new(16, 2, true);
        let arbiter = VramArbiter::new_with_probe(Some(probe.clone()));
        arbiter.set_reclaim_poll_interval_ms(5);
        let registry = FocusJobRegistry::new();
        let stub = StubSecondFocusJob::new(80, 200, 50);
        registry.register(stub.clone()).unwrap();
        let ctrl = FocusJobController::new(arbiter.clone(), registry);

        // 1. 申请 Wave 0 租约
        let g0 = ctrl
            .start_wave("stub_second_job", 0, Some("ws_alpha".to_string()))
            .await
            .unwrap();
        assert_eq!(
            g0.kind,
            FocusLeaseKind::GpuWave {
                job_kind: "stub_second_job".to_string(),
                wave_idx: 0
            }
        );

        // 2. 第二工作区并发 start 立即返回 ERR_ENGINE_BUSY 且带 holding_workspace_id
        let busy_err = ctrl
            .start_wave("stub_second_job", 0, Some("ws_beta".to_string()))
            .await
            .unwrap_err();
        match busy_err {
            FocusLeaseError::EngineBusy {
                reason,
                holding_workspace_id,
                ..
            } => {
                assert_eq!(reason, EngineBusyReason::WemmSlotHeld);
                assert_eq!(holding_workspace_id.as_deref(), Some("ws_alpha"));
            }
            other => panic!("expected EngineBusy, got {:?}", other),
        }

        // 3. Wave 0 -> Wave 1 换入屏障（回收实证通过）
        let g1 = ctrl
            .swap_wave("stub_second_job", 1, Some("ws_alpha".to_string()), vec![4242])
            .await
            .unwrap();
        assert!(g1.lease_seq.seq > g0.lease_seq.seq);

        // 4. 转入 IdleLease 后允许原子升级 GpuQuery 并回退 IdleLease
        let _ = ctrl
            .enter_idle_lease(&g1.lease_id, "stub_slot_b".to_string())
            .await
            .unwrap();
        let q = ctrl
            .acquire_gpu_query("stub_slot_b", "stub_second_job")
            .await
            .unwrap();
        assert_eq!(
            q.kind,
            FocusLeaseKind::GpuQuery {
                job_kind: "stub_second_job".to_string()
            }
        );
        ctrl.release_gpu_query(&q.lease_id, "stub_slot_b".to_string())
            .await
            .unwrap();
        assert!(matches!(
            arbiter.focus_state().await,
            FocusLeaseState::IdleLease { .. }
        ));
    }

    #[tokio::test]
    async fn reclaim_timeout_quarantines_slot_blocks_wave2_until_poll_or_restart() {
        let probe = MockPlatformProbe::new(16, 2, false); // 显存无法实证归零
        let arbiter = VramArbiter::new_with_probe(Some(probe.clone()));
        arbiter.set_reclaim_poll_interval_ms(10);
        let registry = FocusJobRegistry::new();
        let stub = StubSecondFocusJob::new(40, 200, 50);
        registry.register(stub.clone()).unwrap();
        let ctrl = FocusJobController::new(arbiter.clone(), registry);

        let _g0 = ctrl
            .start_wave("stub_second_job", 0, Some("ws_1".to_string()))
            .await
            .unwrap();

        // Wave 1 -> Wave 2 换入超时：严禁降级放行，必转 Quarantined 且触发 on_quarantine
        let err = ctrl
            .swap_wave("stub_second_job", 1, Some("ws_1".to_string()), vec![9999])
            .await
            .unwrap_err();
        assert_eq!(err.code(), "ERR_VRAM_BUSY");
        assert_eq!(stub.quarantine_count.load(Ordering::SeqCst), 1);
        assert!(matches!(
            arbiter.focus_state().await,
            FocusLeaseState::Quarantined { .. }
        ));
        assert!(!arbiter.can_start_focus_job().await);

        // Quarantined 期间拒绝冲突 GPU 加载（包括通用 LLM acquire_lease 与新 Wave）
        assert!(arbiter.acquire_lease(crate::hardware::TaskPriority::P0InteractiveChat).await.is_err());
        assert!(ctrl.start_wave("stub_second_job", 0, None).await.is_err());

        // 后台轮询实证尚未回收时保持 Quarantined
        assert!(!arbiter.poll_quarantine_recovery().await);
        assert!(matches!(
            arbiter.focus_state().await,
            FocusLeaseState::Quarantined { .. }
        ));

        // 后台轮询实证物理显存回收后恢复 Free
        probe.set_reclaim(true);
        assert!(arbiter.poll_quarantine_recovery().await);
        assert_eq!(arbiter.focus_state().await, FocusLeaseState::Free);
        assert!(arbiter.can_start_focus_job().await);

        // 再次进入 Quarantined，验证引擎重启恢复出口
        probe.set_reclaim(false);
        let _ = arbiter
            .await_reclaim_or_quarantine(vec![8888], 30, "test_restart")
            .await;
        assert!(matches!(
            arbiter.focus_state().await,
            FocusLeaseState::Quarantined { .. }
        ));
        arbiter.reset_quarantine_on_engine_restart().await;
        assert_eq!(arbiter.focus_state().await, FocusLeaseState::Free);
    }

    #[tokio::test]
    async fn p0_preemption_fail_fast_returns_err_vram_busy_when_budget_never_recovers() {
        // 12GB 显存已用 10GB -> netVram = 0，永远不足 4GB 要求
        let probe = MockPlatformProbe::new(12, 10, false);
        let arbiter = VramArbiter::new_with_probe(Some(probe.clone()));
        arbiter.set_reclaim_poll_interval_ms(10);
        let registry = FocusJobRegistry::new();
        let stub = StubSecondFocusJob::new(50, 120, 30);
        registry.register(stub.clone()).unwrap();
        let ctrl = FocusJobController::new(arbiter.clone(), registry);

        // 临时给足显存启动 Wave 0，再模拟外部程序占满显存
        probe.set_usage_gb(2);
        let _ = ctrl
            .start_wave("stub_second_job", 0, Some("ws_p0".to_string()))
            .await
            .unwrap();
        probe.set_usage_gb(10);

        let err = ctrl
            .preempt_for_p0(
                Some("stub_second_job"),
                4 * 1024 * 1024 * 1024,
                || async { false }, // 软取消未完成 -> 走 teardown
                || vec![5555],
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), "ERR_VRAM_BUSY");
        assert_eq!(stub.preempt_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn os_resume_revokes_held_and_idle_leases() {
        let probe = MockPlatformProbe::new(16, 2, true);
        let arbiter = VramArbiter::new_with_probe(Some(probe));
        let registry = FocusJobRegistry::new();
        let stub = StubSecondFocusJob::new(50, 200, 50);
        registry.register(stub.clone()).unwrap();
        let ctrl = FocusJobController::new(arbiter.clone(), registry);

        let g = ctrl
            .start_wave("stub_second_job", 0, Some("ws_wake".to_string()))
            .await
            .unwrap();
        assert!(arbiter.verify_lease_seq(&g.lease_id, &g.lease_seq).await);

        // 休眠唤醒强制 revoke 并作废旧 lease_seq
        assert!(ctrl.handle_os_resume().await);
        assert!(matches!(
            arbiter.focus_state().await,
            FocusLeaseState::Revoking { .. }
        ));
        assert!(!arbiter.verify_lease_seq(&g.lease_id, &g.lease_seq).await);
        assert_eq!(stub.preempt_count.load(Ordering::SeqCst), 1);
    }
}
