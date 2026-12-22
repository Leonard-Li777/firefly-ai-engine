pub mod backend_smoke;
pub mod competitor_detector;
pub mod detector;
pub mod driver_compliance;
pub mod gpu_info;
pub mod model_broker;
pub mod platform_probe;
pub mod vram_arbiter;
pub mod windows_probe;

pub use backend_smoke::{
    build_composite_smoke_cache_key, classify_exit_status, derive_backend_priority_ladder,
    detect_vendor_from_id, execute_probe_subprocess, handle_cli_probe_if_requested,
    should_prune_backend, BackendViability, GpuVendorType, SmokePersistenceManager,
};
pub use competitor_detector::{CompetitorDetector, GpuCompetitorInfo};
pub use detector::HardwareDetector;
pub use driver_compliance::{DowngradeInfo, DowngradeReason, DriverComplianceService, get_fallback_tier};
pub use gpu_info::{
    AccelerationTier, CpuInfo, GpuInfo, GpuVendor, MemoryInfo, SystemResources,
    VramFreeProbe, is_flash_attention_supported, is_pascal_arch_gpu,
};
pub use model_broker::{
    AcquireModelSlotGrant, AcquireModelSlotRequest, LanguageWorkerBackend, LlmModelSlotHeld,
    ModelBrokerError, ModelSlotPriority, NamedModelBroker, ReleaseModelSlotOutcome,
    RestoreBaseline, DEFAULT_DRAIN_TIMEOUT_MS, DEFAULT_MODEL_COOLDOWN_SECS,
    DEFAULT_MODEL_LEASE_TTL_SECS,
};
pub use platform_probe::{
    compute_discrete_net_vram, default_platform_probe, now_unix_ms, unsupported_budget_snapshot,
    ManagedProcessHandle, ManagedProcessSpec, MemoryBudgetSnapshot, MemoryPressureCallback,
    MemoryPressureLevel, PlatformProbe, PressureHysteresisTracker, ProbeConfidence, ProbeSource,
    ProbeSubscription, ResumeCallback, VramReclaimProof, PRESSURE_NORMAL_HYSTERESIS_SECS,
    PROBE_MIN_SAFETY_WATERMARK_BYTES, PROBE_SAFETY_WATERMARK_RATIO,
};
pub use vram_arbiter::{
    compute_soft_cancel_budget_ms, query_dxgi_vram, ArbiterPhase, ArbiterStatusSnapshot,
    DxgiVramInfo, EngineBusyReason, FocusLeaseError, FocusLeaseGrant, FocusLeaseKind,
    FocusLeaseState, LeaseSeq, TaskPriority, VramArbiter, VramLeaseToken,
    DEFAULT_IDLE_COOLDOWN_SECS, FOCUS_IDLE_RESIDENCY_SECS, FOCUS_LEASE_TTL_SECS,
    MIN_SAFETY_WATERMARK_BYTES, P0_BUDGET_MS, P0_REAP_RESERVE_MS, P0_RECLAIM_BARRIER_MS,
    QUARANTINE_POLL_INTERVAL_SECS, RECLAIM_PENDING_TIMEOUT_MS, RECLAIM_POLL_INTERVAL_MS,
    SAFETY_WATERMARK_RATIO, SWAP_BARRIER_MS,
};
pub use windows_probe::create_windows_probe;
