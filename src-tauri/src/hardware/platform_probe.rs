// hardware/platform_probe.rs
// WeMM Spec v1.10.0 §2.2.5 / Ticket 03:
// 平台无关显存探针、进程树托管与电源/压力事件接缝（PlatformProbe）
//
// 硬性架构边界：
// - 本模块与上层框架（VramArbiter / FocusJob / WeMMRunner）严禁直接调用任何平台 API
//   （DXGI / PDH / D3DKMT / Job Object / Metal / kqueue）。
// - V4.2 仅提供 WindowsProbe；非 Windows 平台返回 None（未注册探针），供上层 fail-closed。

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 1.5 GiB 绝对保底安全水位（字节）
pub const PROBE_MIN_SAFETY_WATERMARK_BYTES: u64 = 1_610_612_736; // 1.5 * 1024^3
/// 15% 动态预算安全水位比例
pub const PROBE_SAFETY_WATERMARK_RATIO: f64 = 0.15;
/// 压力回落 NORMAL 迟滞确认窗口（秒，防止 NLE 正常负载振荡）
pub const PRESSURE_NORMAL_HYSTERESIS_SECS: u64 = 60;

/// 硬件探针数据来源
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeSource {
    Dxgi,
    Nvml,
    Metal,
    Unknown,
}

/// 硬件探针置信度（low 时上层必须 fail-closed 禁用 Stage 3）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeConfidence {
    High,
    Low,
}

/// 系统显存/内存压力分级
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressureLevel {
    Normal,
    Warn,
    Critical,
}

/// 引擎权威硬件内存/显存预算快照（GET /api/wemm/profile 输出契约）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryBudgetSnapshot {
    pub platform: String,
    pub probe_supported: bool,
    pub source: ProbeSource,
    pub confidence: ProbeConfidence,
    pub is_unified_memory: bool,
    pub budget_bytes: u64,
    pub current_usage_bytes: u64,
    pub safety_watermark_bytes: u64,
    pub net_vram_bytes: u64,
    pub net_vram_mb: u64,
    pub physical_vram_mb: u64,
    pub free_ram_mb: u64,
    pub pressure: MemoryPressureLevel,
    pub sampled_at_ms: u64,
    /// S4：异步探测超时回退到历史快照或保守降级值时标 `true`
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

/// 计算独立显卡净可用显存预算：
/// SafetyWatermark = max(1.5 GB, Budget * 15%)
/// netVram = max(0, Budget - CurrentUsage - SafetyWatermark)
pub fn compute_discrete_net_vram(budget_bytes: u64, current_usage_bytes: u64) -> (u64, u64) {
    let ratio_watermark = (budget_bytes as f64 * PROBE_SAFETY_WATERMARK_RATIO) as u64;
    let safety_watermark = ratio_watermark.max(PROBE_MIN_SAFETY_WATERMARK_BYTES);
    let net_vram = budget_bytes
        .saturating_sub(current_usage_bytes)
        .saturating_sub(safety_watermark);
    (safety_watermark, net_vram)
}

/// 当前单调可读时间戳（Unix 毫秒）
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 未注册探针平台的 fail-closed 快照（供非 Windows 平台统一出口使用）
pub fn unsupported_budget_snapshot() -> MemoryBudgetSnapshot {
    MemoryBudgetSnapshot {
        platform: std::env::consts::OS.to_string(),
        probe_supported: false,
        source: ProbeSource::Unknown,
        confidence: ProbeConfidence::Low,
        is_unified_memory: false,
        budget_bytes: 0,
        current_usage_bytes: 0,
        safety_watermark_bytes: PROBE_MIN_SAFETY_WATERMARK_BYTES,
        net_vram_bytes: 0,
        net_vram_mb: 0,
        physical_vram_mb: 0,
        free_ram_mb: 0,
        pressure: MemoryPressureLevel::Normal,
        sampled_at_ms: now_unix_ms(),
        stale: false,
    }
}

/// 跨平台物理显存回收实证结构（NEVER #5：严禁仅凭 RAII Drop 判定释放）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VramReclaimProof {
    pub process_tree_exited: bool,
    pub gpu_reclaim_observed: bool,
    pub consecutive_zero_samples: u32,
    pub probe_valid: bool,
}

impl VramReclaimProof {
    /// 仅当进程树彻底退出、探针有效且观测到显存回收（连续 >= 2 次归零/消失）时成立
    pub fn is_reclaimed(&self) -> bool {
        self.process_tree_exited && self.gpu_reclaim_observed && self.probe_valid
    }
}

/// 受管子进程启动规格（严禁将敏感令牌放入 args；`clear_env = true` 时强制清空继承环境仅保留白名单 `envs`）
#[derive(Debug, Clone)]
pub struct ManagedProcessSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub current_dir: Option<PathBuf>,
    /// 是否清空父进程环境变量，仅注入 `envs` 白名单（WeMM 子进程强制为 `true`，彻底剥离 `FIREFLY_ENGINE_TOKEN` 等宿主凭据）
    pub clear_env: bool,
}

/// 受管进程域句柄（不可脱离进程域：Windows Job Object 等）
pub trait ManagedProcessHandle: Send + Sync {
    /// 主子进程 PID
    fn pid(&self) -> Option<u32>;
    /// 是否已确认纳入不可脱离受管进程域（未纳入时不得将 process_tree_exited 置 true）
    fn is_managed_domain(&self) -> bool;
    /// 整个受管进程树是否已彻底退出（如 Windows Job Object ActiveProcesses == 0）
    fn is_tree_exited(&self) -> bool;
    /// 进程树级强杀并等待回收（返回是否确认整树退出）
    fn terminate_and_reap(&self, timeout: Duration) -> Result<bool>;
    /// 非阻塞探测主子进程退出码（若已退出返回 `Some(exit_code)`，仍在运行或不可用返回 `None`）
    fn try_exit_code(&self) -> Option<i32> {
        None
    }
}

/// 休眠唤醒回调（OS 唤醒事件触发全量租约强制 revoke）
pub type ResumeCallback = Arc<dyn Fn() + Send + Sync>;
/// 显存/内存压力变化回调（WARN 软停 / CRITICAL 强收 / NORMAL 迟滞恢复）
pub type MemoryPressureCallback = Arc<dyn Fn(MemoryPressureLevel) + Send + Sync>;

/// 探针事件订阅句柄（Drop 时自动停止后台监听线程）
pub struct ProbeSubscription {
    stop_flag: Arc<AtomicBool>,
}

impl ProbeSubscription {
    pub fn new(stop_flag: Arc<AtomicBool>) -> Self {
        Self { stop_flag }
    }

    pub fn noop() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn cancel(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

impl Drop for ProbeSubscription {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

/// 压力迟滞防振荡状态机（WARN/CRITICAL 立即透传，回落 NORMAL 须持续 >= 60s）
#[derive(Debug, Clone)]
pub struct PressureHysteresisTracker {
    emitted: MemoryPressureLevel,
    normal_since: Option<std::time::Instant>,
    normal_hysteresis: Duration,
}

impl PressureHysteresisTracker {
    pub fn new(normal_hysteresis: Duration) -> Self {
        Self {
            emitted: MemoryPressureLevel::Normal,
            normal_since: None,
            normal_hysteresis,
        }
    }

    pub fn default_60s() -> Self {
        Self::new(Duration::from_secs(PRESSURE_NORMAL_HYSTERESIS_SECS))
    }

    pub fn current_level(&self) -> MemoryPressureLevel {
        self.emitted
    }

    /// 喂入一次采样，返回是否需要向外部发射新的压力等级事件
    pub fn observe(
        &mut self,
        raw: MemoryPressureLevel,
        now: std::time::Instant,
    ) -> Option<MemoryPressureLevel> {
        match raw {
            MemoryPressureLevel::Warn | MemoryPressureLevel::Critical => {
                self.normal_since = None;
                if self.emitted != raw {
                    self.emitted = raw;
                    Some(raw)
                } else {
                    None
                }
            }
            MemoryPressureLevel::Normal => {
                if self.emitted == MemoryPressureLevel::Normal {
                    self.normal_since = None;
                    return None;
                }
                match self.normal_since {
                    None => {
                        self.normal_since = Some(now);
                        None
                    }
                    Some(since) => {
                        if now.duration_since(since) >= self.normal_hysteresis {
                            self.emitted = MemoryPressureLevel::Normal;
                            self.normal_since = None;
                            Some(MemoryPressureLevel::Normal)
                        } else {
                            None
                        }
                    }
                }
            }
        }
    }
}

/// 平台探针统一抽象接缝（Spec §2.2.5）
///
/// 5 个核心方法严格对齐规范：
/// `sample_budget`, `prove_reclaim`, `spawn_managed`, `on_resume`, `on_memory_pressure`
pub trait PlatformProbe: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn is_supported(&self) -> bool;

    /// 采样当前真实显存/内存预算快照
    fn sample_budget(&self) -> MemoryBudgetSnapshot;

    /// 实证指定子进程 PID 列表已退出且物理显存连续 >= 2 次归零/消失
    fn prove_reclaim(&self, pids: &[u32]) -> VramReclaimProof;

    /// 在不可脱离的受管进程域内拉起子进程
    fn spawn_managed(&self, spec: &ManagedProcessSpec) -> Result<Box<dyn ManagedProcessHandle>>;

    /// 注册系统休眠唤醒回调
    fn on_resume(&self, cb: ResumeCallback) -> Result<ProbeSubscription>;

    /// 注册系统显存/内存压力看门狗回调（含 60s NORMAL 迟滞防振荡）
    fn on_memory_pressure(&self, cb: MemoryPressureCallback) -> Result<ProbeSubscription>;
}

/// 获取当前平台的默认探针实现。
/// V4.2 仅交付 WindowsProbe；非 Windows 平台明确返回 None（绝不实现 MacProbe）。
pub fn default_platform_probe() -> Option<Arc<dyn PlatformProbe>> {
    crate::hardware::windows_probe::create_windows_probe()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discrete_net_vram_applies_max_1_5gb_or_15pct_watermark() {
        // 8 GiB budget -> 15% = 1.2 GiB < 1.5 GiB => watermark = 1.5 GiB
        let budget_8g = 8 * 1024 * 1024 * 1024u64;
        let used_1g = 1024 * 1024 * 1024u64;
        let (wm, net) = compute_discrete_net_vram(budget_8g, used_1g);
        assert_eq!(wm, PROBE_MIN_SAFETY_WATERMARK_BYTES);
        assert_eq!(net, budget_8g - used_1g - PROBE_MIN_SAFETY_WATERMARK_BYTES);

        // 16 GiB budget -> 15% = 2.4 GiB > 1.5 GiB => watermark = 2.4 GiB
        let budget_16g = 16 * 1024 * 1024 * 1024u64;
        let (wm16, net16) = compute_discrete_net_vram(budget_16g, 0);
        assert_eq!(wm16, (budget_16g as f64 * 0.15) as u64);
        assert_eq!(net16, budget_16g - wm16);
    }

    #[test]
    fn pressure_hysteresis_requires_60s_normal_before_recovery() {
        let mut tracker = PressureHysteresisTracker::new(Duration::from_secs(60));
        let t0 = std::time::Instant::now();

        assert_eq!(tracker.observe(MemoryPressureLevel::Warn, t0), Some(MemoryPressureLevel::Warn));
        // 立刻回 NORMAL 不发射
        assert_eq!(tracker.observe(MemoryPressureLevel::Normal, t0 + Duration::from_secs(1)), None);
        // 59s 仍不发射
        assert_eq!(tracker.observe(MemoryPressureLevel::Normal, t0 + Duration::from_secs(60)), None);
        // 满 60s 发射 NORMAL
        assert_eq!(
            tracker.observe(MemoryPressureLevel::Normal, t0 + Duration::from_secs(61)),
            Some(MemoryPressureLevel::Normal)
        );
    }

    #[test]
    fn reclaim_proof_requires_all_three_invariants() {
        let ok = VramReclaimProof {
            process_tree_exited: true,
            gpu_reclaim_observed: true,
            consecutive_zero_samples: 2,
            probe_valid: true,
        };
        assert!(ok.is_reclaimed());

        let missing_gpu = VramReclaimProof {
            gpu_reclaim_observed: false,
            ..ok.clone()
        };
        assert!(!missing_gpu.is_reclaimed());

        let invalid_probe = VramReclaimProof {
            probe_valid: false,
            ..ok
        };
        assert!(!invalid_probe.is_reclaimed());
    }
}
