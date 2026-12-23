//! Named Model Broker：事务性模型槽位租约与防乒乓仲裁（Spec §2.3 / §3.3 / Ticket 02）
//!
//! 职责边界：
//! - 作为 `VramArbiter` 的一等租约扩展（`LlmModelSlotHeld`），统一托管单语言模型槽位的切换、租约引用计数、
//!   心跳/TTL 过期回收、`restore_baseline` 成对不可变快照与自动回滚/恢复；
//! - 通过 `operation_lock` 串行化所有事务切换链路：
//!   `校验附属文件 -> 排空/中止在途 /v1/* 请求 -> 停止旧语言 Worker -> 以显式 LaunchProfile 拉起并校验目标模型 -> 刷新 30s 冷却`；
//! - 严格零全局配置污染：临时翻译模型（如 `Hy-MT3-1.8B`）绝不覆盖持久化 `active_language_model`；
//! - 与 WeMM 协同：存在活跃 `LlmModelSlotHeld` 租约时拒绝任何无租约驱逐（`ERR_ENGINE_BUSY` / HTTP 409），
//!   合法 WeMM Wave 驱逐空闲通用模型后通过 `mark_evicted_by_wemm()` 豁免下一次恢复的 30s 冷却。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};

use crate::engine::param_builder::{verify_launch_profile_aux_files, AuxFileValidationError, LaunchProfile};

/// 默认服务端共享防乒乓冷却窗口（秒，Spec §2.3）
pub const DEFAULT_MODEL_COOLDOWN_SECS: u64 = 30;
/// 默认单次模型租约心跳 TTL（秒）
pub const DEFAULT_MODEL_LEASE_TTL_SECS: u64 = 60;
/// 默认在途请求排空等待上限（毫秒）
pub const DEFAULT_DRAIN_TIMEOUT_MS: u64 = 3_000;

/// 模型槽位调度优先级
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelSlotPriority {
    /// 前台交互任务（P0/P1：实时字幕播放、前台对话）——豁免 30s 冷却，严禁被后台任务抢占
    #[default]
    Foreground,
    /// 后台任务（低优先级离线批处理/索引）——受 30s 冷却约束，且不可抢占活跃前台租约
    Background,
}

/// 不可变成对恢复基线快照：`{ model_id, launch_profile }`
///
/// 首次临时切换时原子捕获；嵌套临时切换绝不覆盖；若租约期间用户在设置页修改默认通用模型，
/// 则通过 `update_restore_baseline` 刷新，供租约归零后恢复到用户最新选择。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreBaseline {
    pub model_id: String,
    pub launch_profile: LaunchProfile,
}

/// 活跃模型槽位租约状态（对应 Spec §2.3 `LlmModelSlotHeld`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmModelSlotHeld {
    pub active_model: String,
    pub active_profile: LaunchProfile,
    pub holder: String,
    pub ref_count: usize,
    pub lease_ttl_secs: u64,
    pub model_generation: u64,
    pub pending_target: Option<String>,
    pub cooldown_remaining_ms: u64,
    pub restore_baseline: Option<RestoreBaseline>,
    pub is_reloading: bool,
    pub evicted_by_wemm: bool,
}

/// 申请命名模型槽位租约请求
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcquireModelSlotRequest {
    pub target_model: String,
    pub holder: String,
    #[serde(default)]
    pub launch_profile: LaunchProfile,
    #[serde(default)]
    pub priority: ModelSlotPriority,
    /// 是否为临时会话模型（如字幕翻译 `Hy-MT3-1.8B`）：为 true 时绝不写入全局 `active_language_model`
    #[serde(default = "default_true")]
    pub is_temporary: bool,
    /// 可选自定义租约 TTL（秒），默认 60s
    #[serde(default)]
    pub lease_ttl_secs: Option<u64>,
    /// 是否允许同 holder 嵌套切换临时模型（不覆盖 `restore_baseline`）
    #[serde(default)]
    pub allow_nested_override: bool,
    /// 仅暂停/卸载当前通用语言模型以释放显存（如单语实时字幕让路），不加载新模型；释放租约时自动恢复 `restore_baseline`
    #[serde(default)]
    pub suspend_only: bool,
    /// 允许引擎在显存余量充足（加载翻译模型后仍 >= 3GB 空闲）时走常驻共存路径，不驱逐通用语言模型
    #[serde(default)]
    pub allow_coexist: bool,
}

fn default_true() -> bool {
    true
}

/// 申请命名模型槽位成功回执
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcquireModelSlotGrant {
    pub active_model: String,
    pub holder: String,
    pub ref_count: usize,
    pub model_generation: u64,
    pub switched: bool,
    pub cooldown_exempted: bool,
    pub restore_baseline: Option<RestoreBaseline>,
    /// 实际生效模式："coexist"（常驻共存）或 "exclusive"（独占让路/切换）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// 翻译推理请求基础路径（共存时为 "/v1/translation"，独占时为 "/v1"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation_base_path: Option<String>,
    /// 评估得到的加载翻译模型后剩余可用显存（MB）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_vram_after_mt_mb: Option<u64>,
}

/// 释放租约回执
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseModelSlotOutcome {
    pub remaining_ref_count: usize,
    pub restored_baseline: Option<RestoreBaseline>,
    pub model_generation: u64,
}

/// Named Model Broker 确定性错误类型
///
/// 严格区分：
/// - `EngineBusy` / `CooldownActive` -> HTTP 409（资源忙 / 冷却中）
/// - `AuxFileMissing` / `LoadFailed` / `ModelMismatch` -> HTTP 500（确定性失败，严禁映射为 503 触发盲重试）
#[derive(Debug, thiserror::Error)]
pub enum ModelBrokerError {
    #[error("ERR_ENGINE_BUSY: {message}")]
    EngineBusy {
        holder: Option<String>,
        message: String,
    },
    #[error("ERR_MODEL_COOLDOWN: 模型切换处于冷却窗口，请 {retry_after_ms}ms 后重试")]
    CooldownActive { retry_after_ms: u64 },
    #[error("model_aux_file_missing: {detail}")]
    AuxFileMissing { detail: String },
    #[error("model_load_failed: {detail}")]
    LoadFailed {
        detail: String,
        rolled_back: bool,
    },
    #[error("model_mismatch: 期望模型 {expected}，实际加载 {actual}")]
    ModelMismatch {
        expected: String,
        actual: String,
        rolled_back: bool,
    },
    #[error("lease_not_found: 未找到匹配 holder={holder} 的活跃租约")]
    LeaseNotFound { holder: String },
}

impl ModelBrokerError {
    /// 机器可读错误码（严格遵循 Spec §2.3 / §3.3 契约）
    pub fn code(&self) -> &'static str {
        match self {
            ModelBrokerError::EngineBusy { .. } => "ERR_ENGINE_BUSY",
            ModelBrokerError::CooldownActive { .. } => "ERR_MODEL_COOLDOWN",
            ModelBrokerError::AuxFileMissing { .. } => "model_aux_file_missing",
            ModelBrokerError::LoadFailed { .. } => "model_load_failed",
            ModelBrokerError::ModelMismatch { .. } => "model_mismatch",
            ModelBrokerError::LeaseNotFound { .. } => "ERR_LEASE_NOT_FOUND",
        }
    }

    /// 建议 HTTP 状态码：
    /// - 确定性故障（附属文件缺失、加载失败、模型不匹配）严格返回 500（严禁 503）
    /// - 忙冲突/冷却返回 409
    /// - 未找到租约返回 404
    pub fn http_status_code(&self) -> u16 {
        match self {
            ModelBrokerError::EngineBusy { .. } | ModelBrokerError::CooldownActive { .. } => 409,
            ModelBrokerError::AuxFileMissing { .. }
            | ModelBrokerError::LoadFailed { .. }
            | ModelBrokerError::ModelMismatch { .. } => 500,
            ModelBrokerError::LeaseNotFound { .. } => 404,
        }
    }
}

impl From<AuxFileValidationError> for ModelBrokerError {
    fn from(err: AuxFileValidationError) -> Self {
        ModelBrokerError::AuxFileMissing {
            detail: err.to_string(),
        }
    }
}

/// 底层语言 Worker 事务操作接缝（生产由 `EngineCoordinator` 实现，单测可注入可控桩）
#[allow(async_fn_in_trait)]
pub trait LanguageWorkerBackend: Send + Sync {
    /// 将逻辑模型标识解析为规范化模型路径/标识（用于 `models_match` 与同模型重入判定；默认原样返回）
    async fn resolve_model_identity(&self, model_id: &str) -> String {
        model_id.to_string()
    }

    /// 查询当前实际运行的语言模型与启动参数快照（若冷启动未运行则返回 `None`）
    async fn current_running_baseline(&self) -> Option<RestoreBaseline>;

    /// 查询冷启动兜底的默认通用模型与默认启动参数（读取全局 `active_language_model`）
    async fn default_general_baseline(&self) -> Option<RestoreBaseline>;

    /// 当前是否有在途 `/v1/*` 语言推理请求
    fn in_flight_request_count(&self) -> usize;

    /// 排空或中止旧 Worker 上的在途 `/v1/*` 请求（在 `timeout` 内等待归零，超时前发出取消信号）
    async fn drain_in_flight_requests(&self, timeout: Duration);

    /// 仅停止语言 Worker 子进程（不触碰 Embedding Worker）
    async fn stop_language_worker(&self) -> anyhow::Result<()>;

    /// 以显式 `LaunchProfile` 拉起目标语言模型、等待健康就绪，并返回服务端实际报告加载的模型标识。
    /// 当 `is_temporary == true` 时，实现方严禁改写全局持久化 `active_language_model`。
    async fn start_and_verify_language_worker(
        &self,
        target_model: &str,
        launch_profile: &LaunchProfile,
        is_temporary: bool,
    ) -> Result<String, String>;

    /// 广播引擎状态变更（用于在 reload 窗口第一时间向外呈现 `"starting"`）
    async fn notify_status_changed(&self);
}

#[derive(Debug, Default)]
struct BrokerInnerState {
    active_model: Option<String>,
    active_profile: LaunchProfile,
    holder: Option<String>,
    /// 按 holder 维度记录的活跃租约引用计数（支持多 holder 同模型重入并各自安全释放）
    holder_counts: HashMap<String, usize>,
    ref_count: usize,
    lease_ttl: Duration,
    last_heartbeat_at: Option<Instant>,
    model_generation: u64,
    pending_target: Option<String>,
    cooldown_until: Option<Instant>,
    restore_baseline: Option<RestoreBaseline>,
    evicted_by_wemm: bool,
}

/// RAII 重载标志守卫：进入时置 `true`，无论正常返回、Future 被取消（drop）还是 panic 展开均自动复位 `false`
struct ReloadingGuard<'a>(&'a AtomicBool);

impl<'a> ReloadingGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for ReloadingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 事务性 Named Model Broker
pub struct NamedModelBroker {
    operation_lock: Arc<Mutex<()>>,
    state: RwLock<BrokerInnerState>,
    reloading: AtomicBool,
    cooldown_duration: Duration,
    drain_timeout: Duration,
}

impl NamedModelBroker {
    pub fn new() -> Arc<Self> {
        Self::with_config(
            Duration::from_secs(DEFAULT_MODEL_COOLDOWN_SECS),
            Duration::from_millis(DEFAULT_DRAIN_TIMEOUT_MS),
        )
    }

    pub fn with_config(cooldown_duration: Duration, drain_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            operation_lock: Arc::new(Mutex::new(())),
            state: RwLock::new(BrokerInnerState {
                lease_ttl: Duration::from_secs(DEFAULT_MODEL_LEASE_TTL_SECS),
                ..Default::default()
            }),
            reloading: AtomicBool::new(false),
            cooldown_duration,
            drain_timeout,
        })
    }

    /// 是否正处于模型切换重载窗口（无锁 O(1)，供 `/api/engine/status` 强覆 `"starting"` 及 proxy 拦截）
    pub fn is_reloading(&self) -> bool {
        self.reloading.load(Ordering::SeqCst)
    }

    /// 当前是否存在活跃的 `LlmModelSlotHeld` 租约（或正在事务切换中）
    pub async fn has_active_lease(&self) -> bool {
        if self.is_reloading() {
            return true;
        }
        self.state.read().await.ref_count > 0
    }

    /// 获取当前活跃租约持有者名称（供 `ERR_ENGINE_BUSY` 诊断提示）
    pub async fn active_holder(&self) -> Option<String> {
        let st = self.state.read().await;
        if st.ref_count > 0 || self.is_reloading() {
            st.holder.clone()
        } else {
            None
        }
    }

    /// 标记通用模型已被 WeMM Wave 合法驱逐：下一次模型加载/切换豁免 30s 防乒乓冷却
    pub async fn mark_evicted_by_wemm(&self) {
        let mut st = self.state.write().await;
        st.evicted_by_wemm = true;
        st.active_model = None;
        tracing::info!("[ModelBroker] 已记录 WeMM 合法驱逐标记，下次模型加载将豁免 30s 冷却窗口");
    }

    /// 查询当前是否带有 WeMM 驱逐冷却豁免标记
    pub async fn is_evicted_by_wemm(&self) -> bool {
        self.state.read().await.evicted_by_wemm
    }

    /// 当用户在设置页修改默认通用模型时，若当前存在活跃临时租约，则刷新 `restore_baseline`
    /// 使其在临时租约归零后自动恢复到用户最新选定的默认模型，且不打断当前活跃租约。
    pub async fn update_restore_baseline_if_temporary(
        &self,
        new_model_id: String,
        new_profile: LaunchProfile,
    ) -> bool {
        let mut st = self.state.write().await;
        if st.ref_count > 0 && st.restore_baseline.is_some() {
            st.restore_baseline = Some(RestoreBaseline {
                model_id: new_model_id.clone(),
                launch_profile: new_profile,
            });
            tracing::info!(
                model_id = %new_model_id,
                "[ModelBroker] 临时租约期间用户变更默认模型，已刷新 restore_baseline 待租约释放后恢复"
            );
            true
        } else {
            false
        }
    }

    /// 导出当前租约状态快照（供 `/api/engine/broker/status` 及诊断面板消费）
    pub async fn snapshot(&self) -> Option<LlmModelSlotHeld> {
        let st = self.state.read().await;
        let is_reloading = self.is_reloading();
        if st.ref_count == 0 && !is_reloading && st.active_model.is_none() {
            return None;
        }
        let now = Instant::now();
        let cooldown_remaining_ms = st
            .cooldown_until
            .and_then(|until| until.checked_duration_since(now))
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Some(LlmModelSlotHeld {
            active_model: st.active_model.clone().unwrap_or_default(),
            active_profile: st.active_profile.clone(),
            holder: st.holder.clone().unwrap_or_default(),
            ref_count: st.ref_count,
            lease_ttl_secs: st.lease_ttl.as_secs(),
            model_generation: st.model_generation,
            pending_target: st.pending_target.clone(),
            cooldown_remaining_ms,
            restore_baseline: st.restore_baseline.clone(),
            is_reloading,
            evicted_by_wemm: st.evicted_by_wemm,
        })
    }

    /// 申请命名模型槽位并执行事务性切换（AC-1 / AC-2 / AC-3 / AC-4 / AC-5）
    pub async fn acquire_model_slot<B: LanguageWorkerBackend>(
        &self,
        req: AcquireModelSlotRequest,
        backend: &B,
    ) -> Result<AcquireModelSlotGrant, ModelBrokerError> {
        if req.target_model.trim().is_empty() {
            return Err(ModelBrokerError::LoadFailed {
                detail: "target_model 不能为空".to_string(),
                rolled_back: false,
            });
        }
        if req.holder.trim().is_empty() {
            return Err(ModelBrokerError::LoadFailed {
                detail: "holder 不能为空".to_string(),
                rolled_back: false,
            });
        }

        // 0. 切换前先做确定性附属文件校验（缺失/SHA-256 不匹配立即返回 model_aux_file_missing，绝不触碰运行中旧模型）
        if !req.suspend_only {
            verify_launch_profile_aux_files(&req.launch_profile)?;
        }

        let _op_guard = self.operation_lock.lock().await;
        let lease_ttl = Duration::from_secs(
            req.lease_ttl_secs
                .unwrap_or(DEFAULT_MODEL_LEASE_TTL_SECS)
                .max(1),
        );

        // 0.5 在获取 state 写锁前完成全部异步 backend 查询（已持 operation_lock 串行化，避免持锁跨 await 死锁）
        let resolved_target = backend.resolve_model_identity(&req.target_model).await;
        let current_running = backend.current_running_baseline().await;
        let default_general_if_cold = if req.is_temporary && current_running.is_none() {
            backend.default_general_baseline().await
        } else {
            None
        };

        // 1. 检查现有租约冲突、同模型复用、以及 30s 防乒乓冷却（纯内存短持锁）
        let (need_switch, cooldown_exempted, prev_running, captured_baseline) = {
            let mut st = self.state.write().await;

            // 同步真实运行态（例如外部首次冷启动加载了通用模型）
            if st.active_model.is_none() {
                if let Some(ref cur) = current_running {
                    st.active_model = Some(cur.model_id.clone());
                    st.active_profile = cur.launch_profile.clone();
                }
            }

            let same_model_and_profile = if req.suspend_only {
                st.active_model.as_deref() == Some(req.target_model.as_str())
                    && current_running.is_none()
            } else {
                st.active_model
                    .as_deref()
                    .map(|m| models_match(m, &resolved_target) || models_match(m, &req.target_model))
                    .unwrap_or(false)
                    && st.active_profile == req.launch_profile
                    && current_running
                        .as_ref()
                        .map(|cur| {
                            models_match(&cur.model_id, &resolved_target)
                                || models_match(&cur.model_id, &req.target_model)
                        })
                        .unwrap_or(false)
            };

            // 已有活跃租约时的准入检查
            if st.ref_count > 0 {
                if same_model_and_profile {
                    // 同模型同参数重入（支持同 holder 或多 holder 共用）：按 holder 维度记账，零重启
                    *st.holder_counts.entry(req.holder.clone()).or_insert(0) += 1;
                    st.ref_count += 1;
                    if st.holder.is_none() {
                        st.holder = Some(req.holder.clone());
                    }
                    st.lease_ttl = st.lease_ttl.max(lease_ttl);
                    st.last_heartbeat_at = Some(Instant::now());
                    return Ok(AcquireModelSlotGrant {
                        active_model: st.active_model.clone().unwrap_or_else(|| resolved_target.clone()),
                        holder: req.holder,
                        ref_count: st.ref_count,
                        model_generation: st.model_generation,
                        switched: false,
                        cooldown_exempted: false,
                        restore_baseline: st.restore_baseline.clone(),
                        mode: Some("exclusive".to_string()),
                        translation_base_path: if req.suspend_only { None } else { Some("/v1".to_string()) },
                        remaining_vram_after_mt_mb: None,
                    });
                }

                // 不同模型：Background 严禁抢占活跃租约；不同 holder 或多 holder 共存或未显式允许嵌套切换一律返回 ERR_ENGINE_BUSY
                let is_sole_same_holder = st.holder_counts.len() == 1
                    && st.holder_counts.contains_key(&req.holder);
                if req.priority == ModelSlotPriority::Background
                    || !is_sole_same_holder
                    || !req.allow_nested_override
                {
                    return Err(ModelBrokerError::EngineBusy {
                        holder: st.holder.clone(),
                        message: format!(
                            "语言模型槽位正被 {} 持有（ref_count={}），拒绝切换到 {}",
                            st.holder.as_deref().unwrap_or("unknown"),
                            st.ref_count,
                            req.target_model
                        ),
                    });
                }
            }

            // 无需切换（目标模型与参数已在运行且当前无租约）
            if same_model_and_profile {
                st.holder = Some(req.holder.clone());
                st.holder_counts.clear();
                st.holder_counts.insert(req.holder.clone(), 1);
                st.ref_count = 1;
                st.lease_ttl = lease_ttl;
                st.last_heartbeat_at = Some(Instant::now());
                st.evicted_by_wemm = false;
                return Ok(AcquireModelSlotGrant {
                    active_model: st.active_model.clone().unwrap_or_else(|| resolved_target.clone()),
                    holder: req.holder,
                    ref_count: st.ref_count,
                    model_generation: st.model_generation,
                    switched: false,
                    cooldown_exempted: false,
                    restore_baseline: st.restore_baseline.clone(),
                    mode: Some("exclusive".to_string()),
                    translation_base_path: if req.suspend_only { None } else { Some("/v1".to_string()) },
                    remaining_vram_after_mt_mb: None,
                });
            }

            // 需要物理切换：检查 30s 防乒乓冷却
            let now = Instant::now();
            let in_cooldown = st
                .cooldown_until
                .and_then(|until| until.checked_duration_since(now));
            let exempt = st.evicted_by_wemm || req.priority == ModelSlotPriority::Foreground;
            if let Some(remaining) = in_cooldown {
                if !exempt {
                    return Err(ModelBrokerError::CooldownActive {
                        retry_after_ms: remaining.as_millis() as u64,
                    });
                }
            }

            // 首次临时覆盖时原子捕获成对不可变 restore_baseline；嵌套临时切换绝不覆盖已有基线
            let newly_captured_baseline = if req.is_temporary && st.restore_baseline.is_none() {
                let baseline = current_running.clone().or(default_general_if_cold);
                if let Some(ref b) = baseline {
                    st.restore_baseline = Some(b.clone());
                }
                baseline
            } else {
                None
            };

            st.pending_target = Some(req.target_model.clone());
            (true, in_cooldown.is_some() && exempt, current_running, newly_captured_baseline)
        };

        debug_assert!(need_switch);

        // 2. 进入重载窗口：立即置 reloading = true 并广播状态变更（对外强覆 "starting"）
        // 使用 RAII 守卫确保 Future 被取消（drop）或 panic 时必然复位 reloading = false
        let reloading_guard = ReloadingGuard::new(&self.reloading);
        backend.notify_status_changed().await;

        // 3. 事务切换：排空在途请求 -> 停旧语言 Worker -> 拉起目标模型并核验实际加载模型
        backend.drain_in_flight_requests(self.drain_timeout).await;
        if let Err(stop_err) = backend.stop_language_worker().await {
            tracing::warn!(error = %stop_err, "[ModelBroker] 停止旧语言 Worker 返回错误，继续尝试拉起目标模型");
        }

        if req.suspend_only {
            let grant = {
                let mut st = self.state.write().await;
                st.model_generation += 1;
                st.active_model = Some(req.target_model.clone());
                st.active_profile = req.launch_profile.clone();
                st.holder = Some(req.holder.clone());
                *st.holder_counts.entry(req.holder.clone()).or_insert(0) += 1;
                st.ref_count += 1;
                st.lease_ttl = lease_ttl;
                st.last_heartbeat_at = Some(Instant::now());
                st.pending_target = None;
                st.evicted_by_wemm = false;
                st.cooldown_until = Some(Instant::now() + self.cooldown_duration);
                AcquireModelSlotGrant {
                    active_model: req.target_model,
                    holder: req.holder,
                    ref_count: st.ref_count,
                    model_generation: st.model_generation,
                    switched: true,
                    cooldown_exempted,
                    restore_baseline: st.restore_baseline.clone(),
                    mode: Some("exclusive".to_string()),
                    translation_base_path: None,
                    remaining_vram_after_mt_mb: None,
                }
            };
            drop(reloading_guard);
            backend.notify_status_changed().await;
            return Ok(grant);
        }

        let load_result = backend
            .start_and_verify_language_worker(&req.target_model, &req.launch_profile, req.is_temporary)
            .await;

        match load_result {
            Ok(actual_loaded)
                if models_match(&actual_loaded, &resolved_target)
                    || models_match(&actual_loaded, &req.target_model) =>
            {
                let grant = {
                    let mut st = self.state.write().await;
                    st.model_generation += 1;
                    st.active_model = Some(actual_loaded.clone());
                    st.active_profile = req.launch_profile.clone();
                    st.holder = Some(req.holder.clone());
                    *st.holder_counts.entry(req.holder.clone()).or_insert(0) += 1;
                    st.ref_count += 1;
                    st.lease_ttl = lease_ttl;
                    st.last_heartbeat_at = Some(Instant::now());
                    st.pending_target = None;
                    st.evicted_by_wemm = false;
                    st.cooldown_until = Some(Instant::now() + self.cooldown_duration);
                    AcquireModelSlotGrant {
                        active_model: actual_loaded,
                        holder: req.holder,
                        ref_count: st.ref_count,
                        model_generation: st.model_generation,
                        switched: true,
                        cooldown_exempted,
                        restore_baseline: st.restore_baseline.clone(),
                        mode: Some("exclusive".to_string()),
                        translation_base_path: Some("/v1".to_string()),
                        remaining_vram_after_mt_mb: None,
                    }
                };
                drop(reloading_guard);
                backend.notify_status_changed().await;
                Ok(grant)
            }
            Ok(actual_loaded) => {
                // 实际加载模型与目标不符 -> 事务回滚
                tracing::error!(
                    expected = %req.target_model,
                    actual = %actual_loaded,
                    "[ModelBroker] 目标模型核验不匹配，触发事务回滚"
                );
                let rolled_back = self
                    .rollback_after_failure(backend, prev_running, captured_baseline.is_some())
                    .await;
                drop(reloading_guard);
                backend.notify_status_changed().await;
                Err(ModelBrokerError::ModelMismatch {
                    expected: req.target_model,
                    actual: actual_loaded,
                    rolled_back,
                })
            }
            Err(err_detail) => {
                tracing::error!(
                    target = %req.target_model,
                    error = %err_detail,
                    "[ModelBroker] 目标模型加载失败，触发事务回滚"
                );
                let rolled_back = self
                    .rollback_after_failure(backend, prev_running, captured_baseline.is_some())
                    .await;
                drop(reloading_guard);
                backend.notify_status_changed().await;
                Err(ModelBrokerError::LoadFailed {
                    detail: err_detail,
                    rolled_back,
                })
            }
        }
    }

    /// 切换失败时自动回滚至切换前模型或 `restore_baseline`
    async fn rollback_after_failure<B: LanguageWorkerBackend>(
        &self,
        backend: &B,
        prev_running: Option<RestoreBaseline>,
        clear_newly_captured_baseline: bool,
    ) -> bool {
        let _ = backend.stop_language_worker().await;

        let rollback_target = {
            let st = self.state.read().await;
            prev_running.or_else(|| st.restore_baseline.clone())
        };

        let mut rolled_back = false;
        if let Some(ref baseline) = rollback_target {
            match backend
                .start_and_verify_language_worker(&baseline.model_id, &baseline.launch_profile, false)
                .await
            {
                Ok(actual) => {
                    let mut st = self.state.write().await;
                    st.active_model = Some(actual);
                    st.active_profile = baseline.launch_profile.clone();
                    st.pending_target = None;
                    if clear_newly_captured_baseline && st.ref_count == 0 {
                        st.restore_baseline = None;
                        st.holder = None;
                    }
                    rolled_back = true;
                }
                Err(rb_err) => {
                    tracing::error!(
                        baseline = %baseline.model_id,
                        error = %rb_err,
                        "[ModelBroker] 事务回滚恢复基线模型失败"
                    );
                    let mut st = self.state.write().await;
                    st.active_model = None;
                    st.pending_target = None;
                    if clear_newly_captured_baseline && st.ref_count == 0 {
                        st.restore_baseline = None;
                        st.holder = None;
                    }
                }
            }
        } else {
            let mut st = self.state.write().await;
            st.active_model = None;
            st.pending_target = None;
            if clear_newly_captured_baseline && st.ref_count == 0 {
                st.restore_baseline = None;
                st.holder = None;
            }
        }

        rolled_back
    }

    /// 租约续期心跳
    pub async fn heartbeat_lease(&self, holder: &str) -> Result<LlmModelSlotHeld, ModelBrokerError> {
        {
            let mut st = self.state.write().await;
            if st.ref_count == 0 || !st.holder_counts.contains_key(holder) {
                return Err(ModelBrokerError::LeaseNotFound {
                    holder: holder.to_string(),
                });
            }
            st.last_heartbeat_at = Some(Instant::now());
        }
        self.snapshot().await.ok_or_else(|| ModelBrokerError::LeaseNotFound {
            holder: holder.to_string(),
        })
    }

    /// 释放命名模型槽位租约：当 `ref_count` 归零且存在 `restore_baseline` 时，成对恢复基线模型与启动参数
    pub async fn release_model_slot<B: LanguageWorkerBackend>(
        &self,
        holder: &str,
        backend: &B,
    ) -> Result<ReleaseModelSlotOutcome, ModelBrokerError> {
        let _op_guard = self.operation_lock.lock().await;

        let baseline_to_restore = {
            let mut st = self.state.write().await;
            if st.ref_count == 0 {
                return Err(ModelBrokerError::LeaseNotFound {
                    holder: holder.to_string(),
                });
            }
            let Some(cnt) = st.holder_counts.get_mut(holder) else {
                return Err(ModelBrokerError::LeaseNotFound {
                    holder: holder.to_string(),
                });
            };
            if *cnt == 0 {
                return Err(ModelBrokerError::LeaseNotFound {
                    holder: holder.to_string(),
                });
            }
            *cnt -= 1;
            if *cnt == 0 {
                st.holder_counts.remove(holder);
            }
            st.ref_count -= 1;
            if st.ref_count > 0 {
                if st.holder.as_deref() == Some(holder) && !st.holder_counts.contains_key(holder) {
                    st.holder = st.holder_counts.keys().next().cloned();
                }
                return Ok(ReleaseModelSlotOutcome {
                    remaining_ref_count: st.ref_count,
                    restored_baseline: None,
                    model_generation: st.model_generation,
                });
            }
            st.holder = None;
            st.holder_counts.clear();
            st.last_heartbeat_at = None;
            // 不在此处提前 take，待 restore_baseline_locked 校验通过并提交后再清空，防止校验失败丢失基线
            st.restore_baseline.clone()
        };

        self.restore_baseline_locked(baseline_to_restore, backend).await
    }

    /// 检查并回收已超 `lease_ttl` 且持有方空闲（无在途请求）的过期租约
    ///
    /// 返回 `Ok(Some(outcome))` 表示已回收并恢复基线；返回 `Ok(None)` 表示未过期或仍有在途请求正在推理。
    pub async fn reap_expired_lease_if_idle<B: LanguageWorkerBackend>(
        &self,
        backend: &B,
    ) -> Result<Option<ReleaseModelSlotOutcome>, ModelBrokerError> {
        let _op_guard = self.operation_lock.lock().await;

        let baseline_to_restore = {
            let mut st = self.state.write().await;
            if st.ref_count == 0 {
                return Ok(None);
            }
            let expired = st
                .last_heartbeat_at
                .map(|ts| ts.elapsed() >= st.lease_ttl)
                .unwrap_or(false);
            if !expired {
                return Ok(None);
            }
            // 仅在持租约方确实空闲（无在途请求）时才回收，严禁误杀活跃 P0/P1 推理
            if backend.in_flight_request_count() > 0 {
                return Ok(None);
            }
            tracing::warn!(
                holder = ?st.holder,
                ref_count = st.ref_count,
                ttl_secs = st.lease_ttl.as_secs(),
                "[ModelBroker] 租约已超 lease_ttl 且持有方空闲，执行自动回收与基线恢复"
            );
            st.ref_count = 0;
            st.holder = None;
            st.holder_counts.clear();
            st.last_heartbeat_at = None;
            st.restore_baseline.clone()
        };

        let outcome = self.restore_baseline_locked(baseline_to_restore, backend).await?;
        Ok(Some(outcome))
    }

    async fn restore_baseline_locked<B: LanguageWorkerBackend>(
        &self,
        baseline_opt: Option<RestoreBaseline>,
        backend: &B,
    ) -> Result<ReleaseModelSlotOutcome, ModelBrokerError> {
        let Some(baseline) = baseline_opt else {
            let gen = self.state.read().await.model_generation;
            backend.notify_status_changed().await;
            return Ok(ReleaseModelSlotOutcome {
                remaining_ref_count: 0,
                restored_baseline: None,
                model_generation: gen,
            });
        };

        // 校验基线附属文件（若存在）；失败时保留 st.restore_baseline 不丢弃
        verify_launch_profile_aux_files(&baseline.launch_profile)?;

        {
            let mut st = self.state.write().await;
            st.pending_target = Some(baseline.model_id.clone());
        }
        let reloading_guard = ReloadingGuard::new(&self.reloading);
        backend.notify_status_changed().await;

        backend.drain_in_flight_requests(self.drain_timeout).await;
        let _ = backend.stop_language_worker().await;

        let restore_res = backend
            .start_and_verify_language_worker(&baseline.model_id, &baseline.launch_profile, false)
            .await;

        match restore_res {
            Ok(actual) => {
                let gen = {
                    let mut st = self.state.write().await;
                    st.model_generation += 1;
                    st.active_model = Some(actual);
                    st.active_profile = baseline.launch_profile.clone();
                    st.pending_target = None;
                    st.restore_baseline = None;
                    st.cooldown_until = Some(Instant::now() + self.cooldown_duration);
                    st.model_generation
                };
                // 严格在 state 提交完毕后再清除 reloading 标志并广播状态变更
                drop(reloading_guard);
                backend.notify_status_changed().await;
                Ok(ReleaseModelSlotOutcome {
                    remaining_ref_count: 0,
                    restored_baseline: Some(baseline),
                    model_generation: gen,
                })
            }
            Err(err_detail) => {
                {
                    let mut st = self.state.write().await;
                    st.active_model = None;
                    st.pending_target = None;
                    st.restore_baseline = None;
                }
                drop(reloading_guard);
                backend.notify_status_changed().await;
                Err(ModelBrokerError::LoadFailed {
                    detail: format!("恢复基线模型 {} 失败: {}", baseline.model_id, err_detail),
                    rolled_back: false,
                })
            }
        }
    }
}

/// 模型标识比对（兼容绝对路径、文件名与大小写不敏感匹配）
pub(crate) fn models_match(a: &str, b: &str) -> bool {
    let a_trim = a.trim();
    let b_trim = b.trim();
    if a_trim.eq_ignore_ascii_case(b_trim) {
        return true;
    }
    let a_name = std::path::Path::new(a_trim)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(a_trim);
    let b_name = std::path::Path::new(b_trim)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(b_trim);
    a_name.eq_ignore_ascii_case(b_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::param_builder::{compute_file_sha256_hex, AuxFileSpec};
    use std::sync::atomic::AtomicUsize;

    struct MockWorkerBackend {
        running: RwLock<Option<RestoreBaseline>>,
        default_baseline: RwLock<Option<RestoreBaseline>>,
        global_active_model: RwLock<String>,
        in_flight: AtomicUsize,
        drain_calls: AtomicUsize,
        stop_calls: AtomicUsize,
        start_calls: AtomicUsize,
        status_notifications: AtomicUsize,
        fail_next_model: RwLock<Option<String>>,
        mismatch_next_model: RwLock<Option<String>>,
        observed_reloading_during_start: AtomicBool,
        broker_ref: RwLock<Option<Arc<NamedModelBroker>>>,
        model_aliases: RwLock<HashMap<String, String>>,
    }

    impl MockWorkerBackend {
        fn new(initial_model: Option<&str>, default_general: &str) -> Self {
            let initial = initial_model.map(|m| RestoreBaseline {
                model_id: m.to_string(),
                launch_profile: LaunchProfile::default(),
            });
            Self {
                running: RwLock::new(initial),
                default_baseline: RwLock::new(Some(RestoreBaseline {
                    model_id: default_general.to_string(),
                    launch_profile: LaunchProfile::default(),
                })),
                global_active_model: RwLock::new(default_general.to_string()),
                in_flight: AtomicUsize::new(0),
                drain_calls: AtomicUsize::new(0),
                stop_calls: AtomicUsize::new(0),
                start_calls: AtomicUsize::new(0),
                status_notifications: AtomicUsize::new(0),
                fail_next_model: RwLock::new(None),
                mismatch_next_model: RwLock::new(None),
                observed_reloading_during_start: AtomicBool::new(false),
                broker_ref: RwLock::new(None),
                model_aliases: RwLock::new(HashMap::new()),
            }
        }
    }

    impl LanguageWorkerBackend for MockWorkerBackend {
        async fn resolve_model_identity(&self, model_id: &str) -> String {
            self.model_aliases
                .read()
                .await
                .get(model_id)
                .cloned()
                .unwrap_or_else(|| model_id.to_string())
        }

        async fn current_running_baseline(&self) -> Option<RestoreBaseline> {
            self.running.read().await.clone()
        }

        async fn default_general_baseline(&self) -> Option<RestoreBaseline> {
            self.default_baseline.read().await.clone()
        }

        fn in_flight_request_count(&self) -> usize {
            self.in_flight.load(Ordering::SeqCst)
        }

        async fn drain_in_flight_requests(&self, _timeout: Duration) {
            self.drain_calls.fetch_add(1, Ordering::SeqCst);
            self.in_flight.store(0, Ordering::SeqCst);
        }

        async fn stop_language_worker(&self) -> anyhow::Result<()> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            *self.running.write().await = None;
            Ok(())
        }

        async fn start_and_verify_language_worker(
            &self,
            target_model: &str,
            launch_profile: &LaunchProfile,
            is_temporary: bool,
        ) -> Result<String, String> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(broker) = self.broker_ref.read().await.as_ref() {
                if broker.is_reloading() {
                    self.observed_reloading_during_start.store(true, Ordering::SeqCst);
                }
            }
            if let Some(fail_m) = self.fail_next_model.write().await.take() {
                if models_match(&fail_m, target_model) {
                    return Err(format!("模拟加载 {} 失败", target_model));
                }
            }
            if let Some(mismatch) = self.mismatch_next_model.write().await.take() {
                return Ok(mismatch);
            }
            let resolved_target = self.resolve_model_identity(target_model).await;
            *self.running.write().await = Some(RestoreBaseline {
                model_id: resolved_target.clone(),
                launch_profile: launch_profile.clone(),
            });
            // 临时模型严禁改写全局 active_language_model
            if !is_temporary {
                *self.global_active_model.write().await = resolved_target.clone();
            }
            Ok(resolved_target)
        }

        async fn notify_status_changed(&self) {
            self.status_notifications.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn test_temporary_switch_preserves_global_config_and_restores_paired_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let tpl = dir.path().join("hy_mt3_chat_template.jinja");
        std::fs::write(&tpl, "{% for m in messages %}{{ m.content }}{% endfor %}").unwrap();
        let sha = compute_file_sha256_hex(&tpl).unwrap();

        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");
        *backend.broker_ref.write().await = Some(broker.clone());

        let subtitle_profile =
            LaunchProfile::subtitle_hymt3(tpl.to_string_lossy().to_string(), Some(sha), vec![]);

        let grant = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B-Q4_K_M.gguf".to_string(),
                    holder: "subtitle_translator".to_string(),
                    launch_profile: subtitle_profile.clone(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .expect("临时切换应成功");

        assert!(grant.switched);
        assert_eq!(grant.ref_count, 1);
        assert_eq!(grant.model_generation, 1);
        assert!(backend.observed_reloading_during_start.load(Ordering::SeqCst));
        assert!(!broker.is_reloading());
        // 全局持久化配置严禁被临时模型污染
        assert_eq!(*backend.global_active_model.read().await, "qwen3-8b.gguf");
        assert_eq!(
            grant.restore_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );
        assert_eq!(
            grant.restore_baseline.as_ref().unwrap().launch_profile,
            LaunchProfile::default()
        );

        // 重入 acquire 同模型同参数：ref_count 递增至 2，不触发重启
        let grant2 = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B-Q4_K_M.gguf".to_string(),
                    holder: "subtitle_translator".to_string(),
                    launch_profile: subtitle_profile,
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .expect("同模型重入应成功");
        assert!(!grant2.switched);
        assert_eq!(grant2.ref_count, 2);
        assert_eq!(backend.start_calls.load(Ordering::SeqCst), 1);

        // 第一次释放：ref_count -> 1，仍不恢复基线
        let rel1 = broker
            .release_model_slot("subtitle_translator", &backend)
            .await
            .unwrap();
        assert_eq!(rel1.remaining_ref_count, 1);
        assert!(rel1.restored_baseline.is_none());

        // 第二次释放：ref_count -> 0，自动成对恢复 qwen3-8b.gguf + 默认 LaunchProfile
        let rel2 = broker
            .release_model_slot("subtitle_translator", &backend)
            .await
            .unwrap();
        assert_eq!(rel2.remaining_ref_count, 0);
        assert_eq!(
            rel2.restored_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );
        let running_after = backend.current_running_baseline().await.unwrap();
        assert_eq!(running_after.model_id, "qwen3-8b.gguf");
        assert_eq!(running_after.launch_profile, LaunchProfile::default());
        assert!(!broker.has_active_lease().await);
    }

    #[tokio::test]
    async fn test_cold_start_and_settings_change_refreshes_restore_baseline_and_nested_preserves() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        // 冷启动：当前无运行中模型，默认通用模型为 qwen3-8b.gguf
        let backend = MockWorkerBackend::new(None, "qwen3-8b.gguf");

        let grant = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: true,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();
        assert_eq!(
            grant.restore_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );

        // 嵌套临时切换绝不覆盖原始 restore_baseline
        let nested = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B-v2.gguf".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: true,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();
        assert_eq!(
            nested.restore_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );

        // 租约期间用户在设置页修改默认模型为 llama3-8b.gguf -> 刷新 restore_baseline
        assert!(
            broker
                .update_restore_baseline_if_temporary(
                    "llama3-8b.gguf".to_string(),
                    LaunchProfile::default()
                )
                .await
        );

        // 释放两次归零 -> 恢复到用户最新设置的 llama3-8b.gguf
        let _ = broker.release_model_slot("subtitle", &backend).await.unwrap();
        let rel = broker.release_model_slot("subtitle", &backend).await.unwrap();
        assert_eq!(
            rel.restored_baseline.as_ref().unwrap().model_id,
            "llama3-8b.gguf"
        );
        assert_eq!(
            backend.current_running_baseline().await.unwrap().model_id,
            "llama3-8b.gguf"
        );
    }

    #[tokio::test]
    async fn test_rollback_on_load_failure_and_model_mismatch_returns_http_500() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");

        // 1. 目标模型加载失败 -> 自动回滚至 qwen3-8b.gguf，映射 HTTP 500
        *backend.fail_next_model.write().await = Some("Hy-MT3-1.8B.gguf".to_string());
        let err = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "model_load_failed");
        assert_eq!(err.http_status_code(), 500);
        assert_eq!(
            backend.current_running_baseline().await.unwrap().model_id,
            "qwen3-8b.gguf"
        );
        assert!(!broker.has_active_lease().await);

        // 2. 实际加载模型不匹配 -> 自动回滚，映射 HTTP 500
        *backend.mismatch_next_model.write().await = Some("wrong-model.gguf".to_string());
        let err2 = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap_err();
        assert_eq!(err2.code(), "model_mismatch");
        assert_eq!(err2.http_status_code(), 500);
        assert_eq!(
            backend.current_running_baseline().await.unwrap().model_id,
            "qwen3-8b.gguf"
        );
    }

    #[tokio::test]
    async fn test_missing_aux_file_maps_to_model_aux_file_missing_500_without_stopping_worker() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");

        let mut profile = LaunchProfile::default();
        profile.aux_files.push(AuxFileSpec {
            role: "chat_template".to_string(),
            path: "/nonexistent/hy_mt3_chat_template.jinja".to_string(),
            expected_sha256: None,
        });

        let err = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: profile,
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), "model_aux_file_missing");
        assert_eq!(err.http_status_code(), 500);
        // 校验前置拦截，绝不误杀旧模型
        assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            backend.current_running_baseline().await.unwrap().model_id,
            "qwen3-8b.gguf"
        );
    }

    #[tokio::test]
    async fn test_cooldown_enforced_for_background_and_exempted_after_wemm_eviction() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");

        // 首次切换建立 30s 冷却窗口，然后释放
        broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "model-a.gguf".to_string(),
                    holder: "bg".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Background,
                    is_temporary: false,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();
        broker.release_model_slot("bg", &backend).await.unwrap();

        // 冷却窗口内后台再次切换 -> 拒绝 ERR_MODEL_COOLDOWN (409)
        let err = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "model-b.gguf".to_string(),
                    holder: "bg".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Background,
                    is_temporary: false,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "ERR_MODEL_COOLDOWN");
        assert_eq!(err.http_status_code(), 409);

        // WeMM 合法驱逐空闲通用模型后，豁免 30s 冷却窗口
        broker.mark_evicted_by_wemm().await;
        assert!(broker.is_evicted_by_wemm().await);
        let grant = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "model-b.gguf".to_string(),
                    holder: "bg".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Background,
                    is_temporary: false,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .expect("WeMM 驱逐后应豁免 30s 冷却");
        assert!(grant.cooldown_exempted);
        assert!(!broker.is_evicted_by_wemm().await);
    }

    #[tokio::test]
    async fn test_background_cannot_preempt_active_lease_and_ttl_reaps_only_when_idle() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");

        broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(1),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();

        // 后台任务不得抢占活跃前台字幕租约
        let busy = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "other.gguf".to_string(),
                    holder: "indexer".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Background,
                    is_temporary: false,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap_err();
        assert_eq!(busy.code(), "ERR_ENGINE_BUSY");
        assert_eq!(busy.http_status_code(), 409);

        // 等待超 TTL 但仍有在途请求 -> 严禁误回收
        backend.in_flight.store(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1_050)).await;
        assert!(
            broker
                .reap_expired_lease_if_idle(&backend)
                .await
                .unwrap()
                .is_none(),
            "有在途请求时即使超 TTL 也不得误回收"
        );

        // 在途请求清零后 -> 自动回收并恢复基线
        backend.in_flight.store(0, Ordering::SeqCst);
        let reaped = broker
            .reap_expired_lease_if_idle(&backend)
            .await
            .unwrap()
            .expect("空闲且超 TTL 应自动回收");
        assert_eq!(reaped.remaining_ref_count, 0);
        assert_eq!(
            reaped.restored_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );
    }

    #[tokio::test]
    async fn test_multi_holder_same_model_reentry_tracks_holders_independently() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");

        let g1 = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle_tab_1".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();
        assert!(g1.switched);
        assert_eq!(g1.ref_count, 1);

        // 不同 holder 重入同模型同参数：不应重启，且两个 holder 均可独立续租和释放
        let g2 = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B.gguf".to_string(),
                    holder: "subtitle_tab_2".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();
        assert!(!g2.switched);
        assert_eq!(g2.ref_count, 2);
        assert_eq!(backend.start_calls.load(Ordering::SeqCst), 1);

        // 两个 holder 均可正常心跳续租
        assert!(broker.heartbeat_lease("subtitle_tab_1").await.is_ok());
        assert!(broker.heartbeat_lease("subtitle_tab_2").await.is_ok());
        assert!(broker.heartbeat_lease("unknown_holder").await.is_err());

        // 先释放 holder_1：ref_count -> 1，不恢复基线
        let r1 = broker
            .release_model_slot("subtitle_tab_1", &backend)
            .await
            .expect("holder_1 释放应成功");
        assert_eq!(r1.remaining_ref_count, 1);
        assert!(r1.restored_baseline.is_none());
        assert!(broker.heartbeat_lease("subtitle_tab_1").await.is_err());
        assert!(broker.heartbeat_lease("subtitle_tab_2").await.is_ok());

        // 再释放 holder_2：ref_count -> 0，自动恢复 qwen3-8b.gguf
        let r2 = broker
            .release_model_slot("subtitle_tab_2", &backend)
            .await
            .expect("holder_2 释放应成功");
        assert_eq!(r2.remaining_ref_count, 0);
        assert_eq!(
            r2.restored_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );
        assert!(!broker.has_active_lease().await);
    }

    #[tokio::test]
    async fn test_logical_model_id_resolves_to_gguf_path_without_false_mismatch() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");
        backend.model_aliases.write().await.insert(
            "Hy-MT3-1.8B".to_string(),
            "/models/hy-mt3-1.8b-q4_k_m.gguf".to_string(),
        );

        let g1 = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .expect("逻辑 ID 解析为实际 GGUF 路径后不应误判 ModelMismatch");
        assert!(g1.switched);
        assert_eq!(g1.active_model, "/models/hy-mt3-1.8b-q4_k_m.gguf");
        assert_eq!(backend.start_calls.load(Ordering::SeqCst), 1);

        // 再次以逻辑 ID 重入：命中同模型同参数，不触发重启
        let g2 = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "Hy-MT3-1.8B".to_string(),
                    holder: "subtitle".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: false,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .unwrap();
        assert!(!g2.switched);
        assert_eq!(g2.ref_count, 2);
        assert_eq!(backend.start_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_reloading_guard_resets_on_cancel_and_panic() {
        let flag = AtomicBool::new(false);

        // 1. 模拟 panic 展开：持有 ReloadingGuard 时 panic 必须将 flag 复位为 false
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ReloadingGuard::new(&flag);
            assert!(flag.load(Ordering::SeqCst));
            panic!("simulated panic while reloading");
        }));
        assert!(res.is_err());
        assert!(!flag.load(Ordering::SeqCst));

        // 2. 模拟 async Future 被取消（mid-await drop）：flag 必须复位为 false
        let flag_arc = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag_arc);
        let cancelled = tokio::time::timeout(Duration::from_millis(20), async move {
            let _guard = ReloadingGuard::new(&flag_clone);
            assert!(flag_clone.load(Ordering::SeqCst));
            std::future::pending::<()>().await;
        })
        .await;
        assert!(cancelled.is_err());
        assert!(!flag_arc.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_suspend_only_stops_worker_skips_start_and_restores_baseline() {
        let broker = NamedModelBroker::with_config(Duration::from_secs(30), Duration::from_millis(50));
        let backend = MockWorkerBackend::new(Some("qwen3-8b.gguf"), "qwen3-8b.gguf");

        let grant = broker
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "__subtitle_yield__".to_string(),
                    holder: "subtitle_monolingual".to_string(),
                    launch_profile: LaunchProfile {
                        chat_template_file: Some("/nonexistent/should_be_skipped.jinja".to_string()),
                        ..LaunchProfile::default()
                    },
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: true,
                    allow_coexist: false,
                },
                &backend,
            )
            .await
            .expect("suspend_only 应停用语言模型且跳过附属文件校验与启动");

        assert!(grant.switched);
        assert_eq!(grant.active_model, "__subtitle_yield__");
        assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.start_calls.load(Ordering::SeqCst), 0);
        assert!(broker.has_active_lease().await);

        let release = broker
            .release_model_slot("subtitle_monolingual", &backend)
            .await
            .expect("释放 suspend_only 租约应恢复基线模型");
        assert_eq!(release.remaining_ref_count, 0);
        assert_eq!(
            release.restored_baseline.as_ref().unwrap().model_id,
            "qwen3-8b.gguf"
        );
        assert_eq!(backend.start_calls.load(Ordering::SeqCst), 1);
        assert!(!broker.has_active_lease().await);
    }
}
