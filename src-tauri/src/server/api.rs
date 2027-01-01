// server/api.rs
// 管理端点：/api/engine/* 路由
// 真实模型下载、引擎下载、目录迁移 完整实现

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::config::CustomModelEntry;
use crate::engine::param_builder::ParamBuilder;
use crate::engine::EngineCoordinator;

use super::custom_model;

// ─────────────────────── 代理安全共享 HTTP 客户端池（S7） ───────────────────────

/// 共享默认 HTTP 客户端池重建最小冷却间隔（5 秒）
const HTTP_POOL_REBUILD_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);

struct SharedHttpClientState {
    client: Arc<reqwest::Client>,
    last_rebuilt: std::time::Instant,
    rebuild_count: u64,
}

/// 代理变更安全的共享 `reqwest::Client` 池（`RwLock<Arc<Client>>` + 5s 重建冷却）
///
/// - 正常请求走读锁 O(1) 复用连接池与 TLS 会话；
/// - 遇到连接/代理异常允许触发重建（满足 5s 冷却后重新读取系统/环境变量代理并新建池）；
/// - `probe_huggingface_direct` 保持完全隔离的 `.no_proxy()` 轻量客户端，不共用本池。
pub(crate) struct SharedHttpClientPool {
    inner: std::sync::RwLock<SharedHttpClientState>,
    cooldown: std::time::Duration,
}

impl SharedHttpClientPool {
    fn build_client() -> reqwest::Client {
        let proxy_url = std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("https_proxy"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .or_else(|_| std::env::var("http_proxy"))
            .ok();

        let mut builder = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(ENGINE_DOWNLOAD_READ_TIMEOUT_SECS));

        if let Some(ref p) = proxy_url {
            if let Ok(proxy) = reqwest::Proxy::all(p) {
                debug!("[HTTP 池] 启用环境变量代理: {}", p);
                builder = builder.proxy(proxy);
            }
        }

        builder.build().unwrap_or_else(|_| reqwest::Client::new())
    }

    fn new_with_cooldown(cooldown: std::time::Duration) -> Self {
        Self {
            inner: std::sync::RwLock::new(SharedHttpClientState {
                client: Arc::new(Self::build_client()),
                // 首次构造后即可立即响应首次代理变更重建（减去 cooldown 避免冷启动首错被冷却阻塞）
                last_rebuilt: std::time::Instant::now()
                    .checked_sub(cooldown)
                    .unwrap_or_else(std::time::Instant::now),
                rebuild_count: 0,
            }),
            cooldown,
        }
    }

    pub(crate) fn get(&self) -> Arc<reqwest::Client> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .client
            .clone()
    }

    /// 遇到连接/代理错误时，在满足最小冷却间隔后重建共享客户端池
    pub(crate) fn rebuild_if_cooled_down(&self) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if guard.last_rebuilt.elapsed() < self.cooldown {
            return false;
        }
        guard.client = Arc::new(Self::build_client());
        guard.last_rebuilt = std::time::Instant::now();
        guard.rebuild_count = guard.rebuild_count.saturating_add(1);
        debug!(
            "[HTTP 池] 已触发代理安全重建 (rebuild_count={})",
            guard.rebuild_count
        );
        true
    }

    #[cfg(test)]
    fn rebuild_count(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rebuild_count
    }
}

static SHARED_HTTP_POOL: std::sync::OnceLock<SharedHttpClientPool> = std::sync::OnceLock::new();

pub(crate) fn shared_http_pool() -> &'static SharedHttpClientPool {
    SHARED_HTTP_POOL.get_or_init(|| SharedHttpClientPool::new_with_cooldown(HTTP_POOL_REBUILD_COOLDOWN))
}

pub(crate) fn shared_http_client() -> Arc<reqwest::Client> {
    shared_http_pool().get()
}

pub(crate) fn maybe_rebuild_shared_http_client(err: &reqwest::Error) -> bool {
    // 仅针对连接/超时类传输故障触发冷却重建，避免非法 URL 等请求参数错误抖动全局连接池
    if err.is_connect() || err.is_timeout() {
        shared_http_pool().rebuild_if_cooled_down()
    } else {
        false
    }
}

// ─────────────────────── 下载任务状态 ───────────────────────

/// 下载任务状态
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DownloadStatus {
    Pending,
    Downloading,
    Completed,
    Error,
    Canceled,
}

/// 下载任务条目（模型或引擎）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTask {
    pub task_id: String,
    pub model_id: String,
    pub source: String,
    pub status: DownloadStatus,
    pub percent: f64,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
    pub current_file_name: Option<String>,
    pub file_index: u32,
    pub total_files: u32,
    pub error: Option<String>,
}

/// 全局下载任务表
pub type DownloadTaskStore = Arc<Mutex<HashMap<String, DownloadTask>>>;
/// 活跃下载子进程 PID 映射 (taskId -> pid)
pub type ChildPidStore = Arc<Mutex<HashMap<String, u32>>>;
/// 待消费的 UI 导航意图存储（open-ui 深链补偿）
pub type UiIntentStore = Arc<Mutex<Option<UiIntentRecord>>>;

/// S1：`UiIntentRecord` 纯内存有效期（60 秒 TTL）
pub const UI_INTENT_TTL_SECS: u64 = 60;

/// open-ui 深链意图记录
///
/// Tauri 的 `window.emit` 只在 WebView 前端已挂载监听器时才能送达。Desktop 的
/// 引导条会**并行**发起「静默拉起引擎」与 `openUI({panel:'models'})`，此时引擎可能
/// 刚启动、前端尚未挂载，事件必然丢失。故 open-ui 除 emit 外还把意图写入本记录，
/// 由前端在挂载后调用 `POST /api/engine/ui-intent/consume` 一次性补偿取回。
#[derive(Debug, Clone, Serialize)]
pub struct UiIntentRecord {
    /// 目标面板：error / logs / models / default
    pub panel: String,
    /// 目标模型关键词（模型面板滚动聚焦 + 呼吸高亮，见 Issue 0046 §3）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_model: Option<String>,
    /// 推荐模型源（modelscope / huggingface）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 单调递增序号，便于前端识别「比已应用更新」的意图
    pub seq: u64,
    /// S1：纯内存记录时间（用于 60s TTL 校验，不向前端序列化）
    #[serde(skip)]
    pub recorded_at: std::time::Instant,
}

/// S1：供主窗口 10 分钟空闲销毁计时器使用的活跃任务门禁探针
#[derive(Clone)]
pub struct IdleActivityProbe {
    pub coordinator: Arc<EngineCoordinator>,
    pub download_tasks: DownloadTaskStore,
    pub models_dir_op_lock: Arc<Mutex<()>>,
    pub engine_extract_lock: Arc<Mutex<()>>,
    pub ui_intent: UiIntentStore,
}

impl IdleActivityProbe {
    /// 任一条件满足（活跃下载、模型目录迁移、引擎解压、主引擎 Starting、未过期 ui_intent）均返回 `true` 阻止空闲销毁
    pub async fn is_busy_for_window_destroy(&self) -> bool {
        let has_active_download = {
            let tasks = self.download_tasks.lock().await;
            tasks.values().any(|t| {
                matches!(
                    t.status,
                    DownloadStatus::Pending | DownloadStatus::Downloading
                )
            })
        };
        if has_active_download {
            return true;
        }
        if self.models_dir_op_lock.try_lock().is_err() {
            return true;
        }
        if self.engine_extract_lock.try_lock().is_err() {
            return true;
        }
        if self.coordinator.guard.status().await == crate::engine::ProcessStatus::Starting {
            return true;
        }
        if has_unexpired_ui_intent(&self.ui_intent).await {
            return true;
        }
        false
    }
}

// ─────────────────────── 应用状态 ───────────────────────

/// S4：按 `(models_dir, custom_models_rev)` 合并并发只读扫盘的 Singleflight 协调器，
/// 同时为 `rescan_models` 提供尾随重扫语义（已有在途扫描时等待其完成后再启动一轮全新扫描）。
#[derive(Default)]
pub struct ModelScanCoordinator {
    in_flight: std::sync::Mutex<
        HashMap<
            (PathBuf, u64),
            (
                u64,
                tokio::sync::watch::Receiver<Option<Arc<Vec<serde_json::Value>>>>,
            ),
        >,
    >,
    gen_seq: std::sync::atomic::AtomicU64,
}

impl ModelScanCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    fn start_or_join_scan(
        self: &Arc<Self>,
        models_dir: PathBuf,
        custom_models_rev: u64,
        custom_models: Vec<CustomModelEntry>,
    ) -> (
        u64,
        tokio::sync::watch::Receiver<Option<Arc<Vec<serde_json::Value>>>>,
    ) {
        let key = (models_dir.clone(), custom_models_rev);
        let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((gen, rx)) = map.get(&key) {
            return (*gen, rx.clone());
        }

        let gen = self
            .gen_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let (tx, rx) = tokio::sync::watch::channel::<Option<Arc<Vec<serde_json::Value>>>>(None);
        map.insert(key.clone(), (gen, rx.clone()));
        drop(map);

        let coord = self.clone();
        tokio::spawn(async move {
            // RAII 清理守卫：即使 spawn_blocking 发生 panic 或任务被取消，也必定移除同 gen 的 in_flight 条目防永久卡死
            struct ScanCleanupGuard {
                coord: Arc<ModelScanCoordinator>,
                key: (PathBuf, u64),
                gen: u64,
            }
            impl Drop for ScanCleanupGuard {
                fn drop(&mut self) {
                    let mut map_bg = self
                        .coord
                        .in_flight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if map_bg.get(&self.key).map(|(g, _)| *g == self.gen).unwrap_or(false) {
                        map_bg.remove(&self.key);
                    }
                }
            }

            let cleanup = ScanCleanupGuard {
                coord,
                key,
                gen,
            };
            let scanned = tokio::task::spawn_blocking(move || {
                scan_and_merge_models(&models_dir, None, &custom_models)
            })
            .await
            .unwrap_or_default();
            let result = Arc::new(scanned);
            drop(cleanup);
            let _ = tx.send(Some(result));
        });

        (gen, rx)
    }

    /// 并发共享扫盘（`GET /api/models` 使用）：同 `(models_dir, custom_models_rev)` 合并为单次 `spawn_blocking`
    pub async fn scan_shared(
        self: &Arc<Self>,
        models_dir: PathBuf,
        custom_models_rev: u64,
        custom_models: Vec<CustomModelEntry>,
    ) -> Vec<serde_json::Value> {
        let (_gen, mut rx) = self.start_or_join_scan(models_dir, custom_models_rev, custom_models);
        if rx.wait_for(|v| v.is_some()).await.is_ok() {
            if let Some(res) = rx.borrow().as_ref() {
                return (**res).clone();
            }
        }
        Vec::new()
    }

    /// 尾随重扫（`POST /api/models/rescan` 使用）：若已有在途扫描则等待其完成后再启动一轮全新扫描，
    /// 确保返回结果反映调用发起时刻之后的最新磁盘状态。
    pub async fn rescan_trailing(
        self: &Arc<Self>,
        models_dir: PathBuf,
        custom_models_rev: u64,
        custom_models: Vec<CustomModelEntry>,
    ) -> Vec<serde_json::Value> {
        let key = (models_dir.clone(), custom_models_rev);
        let existing_rx = {
            let map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).map(|(_, rx)| rx.clone())
        };
        if let Some(mut rx) = existing_rx {
            let _ = rx.wait_for(|v| v.is_some()).await;
        }
        self.scan_shared(models_dir, custom_models_rev, custom_models)
            .await
    }
}

/// 应用状态（共享给所有 handler）
#[derive(Clone)]
pub struct AppState {
    pub coordinator: Arc<EngineCoordinator>,
    /// 下载任务总表（模型 + 引擎）
    pub download_tasks: DownloadTaskStore,
    /// 活跃子进程 PID 表
    pub active_child_pids: ChildPidStore,
    /// llama-model-download 可执行文件路径
    pub model_downloader_path: Arc<PathBuf>,
    /// 模型元数据目录搜索路径（build/extraResources/model 等，generate:dims 权威落点）
    pub model_meta_dirs: Arc<Vec<PathBuf>>,
    /// Tauri AppHandle：open-ui 显示主窗口并向前端 emit 导航意图（错误分析侧边栏等）
    pub app_handle: Option<tauri::AppHandle>,
    /// 待消费的 UI 导航意图（前端尚未挂载时的事件补偿，见 `UiIntentRecord`）
    pub ui_intent: UiIntentStore,
    /// S4：模型目录迁移游离任务独占 RAII 锁（`try_lock_owned()` 失败返 409）
    pub models_dir_op_lock: Arc<tokio::sync::Mutex<()>>,
    /// S4：引擎压缩包解压游离任务独占 RAII 锁（`try_lock_owned()` 失败拒并发解压）
    pub engine_extract_lock: Arc<tokio::sync::Mutex<()>>,
    /// S4：custom_models 变更版本号（供只读扫盘 singleflight 缓存键失效）
    pub custom_models_rev: Arc<std::sync::atomic::AtomicU64>,
    /// S4：只读扫盘 singleflight + rescan 尾随重扫协调器
    pub model_scan_coordinator: Arc<ModelScanCoordinator>,
}

impl AppState {
    /// 构造供 S1 主窗口空闲销毁门禁使用的轻量探针
    pub fn idle_activity_probe(&self) -> IdleActivityProbe {
        IdleActivityProbe {
            coordinator: self.coordinator.clone(),
            download_tasks: self.download_tasks.clone(),
            models_dir_op_lock: self.models_dir_op_lock.clone(),
            engine_extract_lock: self.engine_extract_lock.clone(),
            ui_intent: self.ui_intent.clone(),
        }
    }
}

// ─────────────────────── 请求结构 ───────────────────────

#[derive(Debug, Deserialize)]
pub struct ModelQuery {
    pub source: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SwitchEngineReq {
    pub backend: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateModelsDirReq {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateParamsReq {
    #[serde(alias = "nGpuLayers")]
    pub n_gpu_layers: Option<i32>,
    pub threads: Option<u32>,
    #[serde(alias = "ctxSize", alias = "contextSize", alias = "contextWindow")]
    pub ctx_size: Option<u32>,
    #[serde(alias = "batchSize")]
    pub batch_size: Option<u32>,
    #[serde(alias = "ubatchSize")]
    pub ubatch_size: Option<u32>,
}

/// 设置全局思考模式请求体
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetThinkingReq {
    pub enable_thinking: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StartEngineReq {
    pub mode: Option<String>,
    pub model_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartModelDownloadReq {
    pub model_id: String,
    pub source: Option<String>,
    pub force_restart: Option<bool>,
    pub quantization: Option<String>,
    #[serde(alias = "isMultiModal")]
    pub is_multimodal: Option<bool>,
    pub mmproj: Option<String>,
    pub dspark: Option<String>,
    pub draft_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveModelParamsReq {
    pub model_id: String,
    pub params: crate::config::store::ModelCustomParams,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetModelParamsQuery {
    pub model_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchModelReq {
    pub model_id: String,
    pub model_name: Option<String>,
    pub source: Option<String>,
    pub local_path: Option<String>,
    pub is_embedding: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct DownloadEngineReq {
    pub backend: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteEngineReq {
    pub backend: String,
}

/// 自由添加任意模型请求（url 为托管站点文件页/直链地址）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddCustomModelReq {
    pub url: String,
}

/// 删除本地模型请求（删除该模型所在的目录，或经封闭白名单删除内部 WeMM 模型子目录）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteModelReq {
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub local_path: Option<String>,
    /// 封闭白名单枚举：仅允许 `"_wemm/av_embed"` 或 `"_wemm/av_video"`，与 `model_id` 严格互斥
    #[serde(default)]
    pub target_subdir: Option<String>,
}

// ─────────────────────── 辅助函数 ───────────────────────

/// 生成唯一任务 ID（毫秒时间戳 + 进程内单调原子序号，杜绝同毫秒并发提交模型与引擎下载导致 task_id 撞车覆写）
fn new_task_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static TASK_SEQ: AtomicU64 = AtomicU64::new(1);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("task_{}_{}", ts, seq)
}

/// 从文件名中提取标准化量化标识（如 q4_k_m, q4km, ptq1_0, pq2_0 等，去除 ud- 前缀，纯小写）
pub(crate) fn extract_quant_tag_from_name(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    // 优先匹配包含下划线的标准量化（按特异性从长到短排列，防止子串误匹配）
    let patterns = [
        "q4_k_xl", "q5_k_xl", "q6_k_xl",
        "q4_k_m", "q4_k_s", "q5_k_m", "q5_k_s", "q6_k_m", "q6_k_s", "q3_k_l", "q3_k_m", "q3_k_s",
        "q4km", "q4ks", "q5km", "q5ks", "q6km", "q6ks", "q3kl", "q3km", "q3ks", "q2k",
        "ptq1_0", "ptq2_0", "pq2_0",
        "iq4_nl", "iq4_xs", "iq3_xxs", "iq2_xxs", "iq2_xs", "iq1_s", "iq1_m", "iq3_s", "iq3_m", "iq2_s",
        "q8_0", "q8_1", "q4_0", "q4_1", "q5_0", "q5_1", "q6_k", "q5_k", "q4_k", "q3_k", "q2_k",
        "bf16", "fp16", "f16", "f32"
    ];
    for p in patterns {
        if lower.contains(p) {
            return Some(p.to_string());
        }
    }
    None
}

/// 判定一个 .gguf 文件名是否属于伴随辅助模型（视觉投影 mmproj / 投机采样草稿 DSpark / DFlash / Draft）。
/// 伴随模型只能通过 `--mmproj` 或 `--model-draft` 挂载到主模型上下文，绝不可作为独立 `--model` 启动或被扫描为主模型。
/// 注：`draft` 采用分隔符词边界匹配，避免误杀名称含 `draft` 子串的合法主模型（如 `Draftsman-7B.gguf`）。
pub fn is_companion_gguf_file(file_name: &str) -> bool {
    let nl = file_name.to_ascii_lowercase();
    if nl.contains("mmproj") || nl.contains("dspark") || nl.contains("dflash") {
        return true;
    }
    let stem = nl.strip_suffix(".gguf").unwrap_or(&nl);
    stem.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "draft")
}

/// 仅剥离末尾显式已知来源后缀 `@modelscope` / `@huggingface`（大小写不敏感）
fn split_known_source_suffix(raw: &str) -> (&str, Option<&'static str>) {
    let trimmed = raw.trim();
    if let Some((head, tail)) = trimmed.rsplit_once('@') {
        if tail.eq_ignore_ascii_case("modelscope") {
            return (head.trim(), Some("modelscope"));
        }
        if tail.eq_ignore_ascii_case("huggingface") {
            return (head.trim(), Some("huggingface"));
        }
    }
    (trimmed, None)
}

/// 规范化仓库段名：统一小写、先将 `_` 替换为 `-`，再剥离末尾 `-gguf`（保留 heretic/uncensored 等变体后缀）
fn normalize_repo_segment(repo: &str) -> String {
    let hyphenated = repo.trim().to_lowercase().replace('_', "-");
    hyphenated
        .strip_suffix("-gguf")
        .unwrap_or(&hyphenated)
        .to_string()
}

/// 判断两个可选结构化 `(owner, repo)` 身份是否发生冲突
fn has_conflicting_structured_identity(
    a: &Option<(String, String)>,
    b: &Option<(String, String)>,
) -> bool {
    if let (Some((a_owner, a_repo)), Some((b_owner, b_repo))) = (a, b) {
        return a_owner != b_owner || a_repo != b_repo;
    }
    false
}

/// 从模型 ID（owner/repo[:quant][@source]）中提取结构化 (owner, normalized_repo) 身份
fn extract_structured_repo_identity_from_id(raw: &str) -> Option<(String, String)> {
    let (id_clean_source, _) = split_known_source_suffix(raw);
    let norm = id_clean_source.replace('\\', "/");
    let is_windows_drive = norm.len() >= 2
        && norm.as_bytes()[1] == b':'
        && norm.as_bytes()[0].is_ascii_alphabetic();
    if is_windows_drive || norm.starts_with('/') {
        return None;
    }
    let repo_part = match norm.rfind(':') {
        Some(idx) if !norm[idx + 1..].contains('/') => norm[..idx].trim(),
        _ => norm.as_str(),
    };
    if repo_part.contains(':') {
        return None;
    }
    let segs: Vec<&str> = repo_part
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() == 2 {
        let owner = segs[0].trim().to_lowercase();
        let repo = normalize_repo_segment(segs[1]);
        if !owner.is_empty() && !repo.is_empty() {
            return Some((owner, repo));
        }
    }
    None
}

/// 从模型物理路径中提取结构化 (owner, normalized_repo) 身份，防止不同 owner 同名仓库误匹配
fn extract_structured_repo_identity_from_path(path_str: &str) -> Option<(String, String)> {
    let norm = format!(
        "/{}",
        path_str.replace('\\', "/").trim_start_matches('/').to_lowercase()
    );
    if let Some(pos) = norm.find("/hub/models/") {
        let rest = &norm[pos + "/hub/models/".len()..];
        let mut parts = rest.split('/').filter(|s| !s.is_empty());
        if let (Some(owner), Some(repo)) = (parts.next(), parts.next()) {
            let repo_clean = normalize_repo_segment(repo);
            if !owner.is_empty() && !repo_clean.is_empty() {
                return Some((owner.to_string(), repo_clean));
            }
        }
    }
    if let Some(pos) = norm.find("/models--") {
        let rest = &norm[pos + "/models--".len()..];
        let dir_seg = rest.split('/').next().unwrap_or("");
        if let Some((owner, repo)) = dir_seg.split_once("--") {
            let repo_clean = normalize_repo_segment(repo);
            if !owner.is_empty() && !repo_clean.is_empty() {
                return Some((owner.to_string(), repo_clean));
            }
        }
    }
    None
}

/// 从模型 ID 或物理路径提取标准化量化标签（去除下划线，供跨量化隔离守卫使用）
fn extract_quant_from_id_or_path(raw: &str) -> Option<String> {
    let (base, _) = split_known_source_suffix(raw);
    let norm = base.replace('\\', "/");
    let is_windows_drive = norm.len() >= 2
        && norm.as_bytes()[1] == b':'
        && norm.as_bytes()[0].is_ascii_alphabetic();
    if !is_windows_drive {
        if let Some(idx) = norm.rfind(':') {
            let suffix = norm[idx + 1..].trim();
            if !suffix.is_empty() && !suffix.contains('/') {
                if let Some(q) = extract_quant_tag_from_name(suffix) {
                    return Some(q.replace('_', ""));
                }
            }
        }
    }
    let last_seg = norm.rsplit('/').next().unwrap_or(&norm);
    extract_quant_tag_from_name(last_seg).map(|q| q.replace('_', ""))
}

/// 统一深度查找模型物理文件（支持绝对路径、相对路径、ModelScope/HuggingFace 仓库目录与量化标签精准匹配）
pub fn find_model_file(
    model_identifier: &str,
    models_dir: &std::path::Path,
    found_ggufs: &[(PathBuf, String)],
) -> Option<PathBuf> {
    let trimmed = model_identifier.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. 若已经是存在且非伴随模型（mmproj/dspark/dflash/draft）的物理绝对路径或相对路径，直接采用
    let p = PathBuf::from(trimmed);
    if p.is_absolute() && p.is_file() {
        let nl = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !is_companion_gguf_file(nl) {
            return Some(p);
        }
    }
    let joined = models_dir.join(trimmed);
    if joined.is_file() {
        let nl = joined.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !is_companion_gguf_file(nl) {
            return Some(joined);
        }
    }

    // 若在已扫描的 found_ggufs 列表中已包含此路径（适配 Windows/Linux 路径分隔符与大小写规范化）
    let trimmed_norm = trimmed.replace('\\', "/").to_lowercase();
    if let Some((matched, _)) = found_ggufs.iter().find(|(path, _)| {
        let path_norm = path.to_string_lossy().replace('\\', "/").to_lowercase();
        path_norm == trimmed_norm
    }) {
        let nl = matched.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !is_companion_gguf_file(nl) {
            return Some(matched.clone());
        }
    }

    // 2. 清理 @source 后缀
    let id_clean_source = trimmed.split('@').next().unwrap_or(trimmed).trim();
    let is_windows_drive = id_clean_source.len() >= 2
        && id_clean_source.chars().nth(1) == Some(':')
        && id_clean_source.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false);

    let (repo_part, tag_part) = if is_windows_drive {
        (id_clean_source, None)
    } else {
        match id_clean_source.split_once(':') {
            Some((r, t)) => (r, Some(t)),
            None => (id_clean_source, None),
        }
    };

    // 提取请求中的结构化 (owner, repo) 身份（如 LiquidAI/LFM3-VL-2B-GGUF -> ("liquidai", "lfm3-vl-2b")）
    let requested_identity = extract_structured_repo_identity_from_id(trimmed);

    let has_conflicting_owner_repo = |p: &std::path::Path| -> bool {
        has_conflicting_structured_identity(
            &requested_identity,
            &extract_structured_repo_identity_from_path(&p.to_string_lossy()),
        )
    };

    // 3. 优先检查冒号后是否直接指定了物理文件名（以 .gguf 结尾，大小写不敏感）
    if let Some(exact_file) = tag_part {
        if exact_file.to_ascii_lowercase().ends_with(".gguf") {
            if let Some((p, _)) = found_ggufs.iter().find(|(p, name)| {
                !is_companion_gguf_file(name)
                    && !has_conflicting_owner_repo(p)
                    && name.eq_ignore_ascii_case(exact_file)
            }) {
                return Some(p.clone());
            }
        }
    }

    let clean_tag = tag_part.map(|t| {
        t.trim_start_matches("ud-")
            .trim_start_matches("UD-")
            .to_lowercase()
            .replace('_', "")
    });

    // 4. 按仓库目录路径结构深度匹配（涵盖 ModelScope 与 HuggingFace 现代/传统规范，双侧 '/' 边界防前缀误中）
    let repo_norm = repo_part
        .replace('\\', "/")
        .trim_matches('/')
        .to_lowercase();
    if !repo_norm.is_empty() {
        let repo_nogguf = repo_norm.strip_suffix("-gguf").unwrap_or(&repo_norm);
        let dir_patterns: Vec<String> = if !repo_nogguf.is_empty() {
            let hf_base = repo_nogguf.replace('/', "--");
            vec![
                format!("/{}/", repo_nogguf),
                format!("/{}-gguf/", repo_nogguf),
                format!("/models--{}/", hf_base),
                format!("/models--{}-gguf/", hf_base),
            ]
        } else {
            vec![
                format!("/{}/", repo_norm),
                format!("/models--{}/", repo_norm.replace('/', "--")),
            ]
        };

        let matched_by_dir = found_ggufs.iter().find(|(p, name)| {
            if is_companion_gguf_file(name) {
                return false;
            }
            let nl = name.to_lowercase();

            let p_raw = p.to_string_lossy().replace('\\', "/").to_lowercase();
            let p_norm = format!("/{}", p_raw.trim_start_matches('/'));
            let in_repo = dir_patterns.iter().any(|pat| p_norm.contains(pat));

            if !in_repo {
                return false;
            }

            match &clean_tag {
                Some(tag) => {
                    if let Some(fq) = extract_quant_tag_from_name(&nl) {
                        return fq.replace('_', "") == *tag;
                    }
                    nl.replace('_', "").contains(tag)
                }
                None => true,
            }
        });

        if let Some((p, _)) = matched_by_dir {
            return Some(p.clone());
        }
    }

    // 5. 宽松匹配：文件名或路径中包含仓库短名（tail，兼容 `-`/`_`/`.` 分隔符差异，如 `-i1` vs `.i1`）并量化标签一致
    let repo_tail_lower = repo_part.split('/').last().unwrap_or(repo_part).to_lowercase();
    let repo_tail_clean = repo_tail_lower
        .strip_suffix("-gguf")
        .unwrap_or(&repo_tail_lower);
    let repo_tail_sep_norm = repo_tail_clean.replace(['_', '.'], "-");

    let matched_by_tail = if repo_tail_clean.is_empty() {
        None
    } else {
        found_ggufs.iter().find(|(p, name)| {
            if is_companion_gguf_file(name) || has_conflicting_owner_repo(p) {
                return false;
            }
            let nl = name.to_lowercase();
            let nl_sep_norm = nl.replace(['_', '.'], "-");

            let p_norm = p.to_string_lossy().replace('\\', "/").to_lowercase();
            let p_sep_norm = p_norm.replace(['_', '.'], "-");
            let hit_tail = p_norm.contains(repo_tail_clean)
                || p_sep_norm.contains(&repo_tail_sep_norm)
                || nl.contains(repo_tail_clean)
                || nl_sep_norm.contains(&repo_tail_sep_norm);

            if !hit_tail {
                return false;
            }

            match &clean_tag {
                Some(tag) => {
                    if let Some(fq) = extract_quant_tag_from_name(&nl) {
                        return fq.replace('_', "") == *tag;
                    }
                    nl.replace('_', "").contains(tag)
                }
                None => true,
            }
        })
    };

    if let Some((p, _)) = matched_by_tail {
        return Some(p.clone());
    }

    // 6. 精确文件名（不含 .gguf）匹配
    found_ggufs.iter().find(|(_, name)| {
        !is_companion_gguf_file(name)
            && name.trim_end_matches(".gguf").eq_ignore_ascii_case(id_clean_source)
    }).map(|(p, _)| p.clone())
}

/// 优先从模型列表（官方预设元数据 + 用户自定义模型）中按 model_id 查找 quantization 字段
pub(crate) fn lookup_model_quantization(
    model_id: &str,
    meta_dirs: &[PathBuf],
    custom_models: &[CustomModelEntry],
) -> Option<String> {
    let id_clean = model_id.split('@').next().unwrap_or(model_id).trim();

    // 1. 优先查自定义模型中的 quant 字段
    for custom in custom_models {
        if custom.id.eq_ignore_ascii_case(id_clean) {
            if let Some(ref q) = custom.quant {
                let q_trim = q.trim();
                if !q_trim.is_empty() {
                    return Some(q_trim.to_string());
                }
            }
        }
    }

    // 2. 查官方预设模型列表中的 quantization 字段（统一走安全 Locale 候选清单读取）
    for val in crate::engine::iter_model_meta_jsons(meta_dirs, None) {
        let list = val.get("models").and_then(|m| m.as_array())
            .or_else(|| val.as_array());
        if let Some(models) = list {
            for m in models {
                let mid = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if mid.eq_ignore_ascii_case(id_clean) {
                    if let Some(q) = m.get("quantization").and_then(|v| v.as_str()) {
                        let q_trim = q.trim();
                        if !q_trim.is_empty() {
                            return Some(q_trim.to_string());
                        }
                    }
                }
            }
        }
    }

    None
}

/// 为 llama-model-download 构造命令行参数
/// 优先级策略：
/// 1. 优先使用模型列表的 quantization 字段获取量化参数 (explicit_quant)
/// 2. 从文件名提取标准化量化标识只是 fallback
/// 3. 若均无法获取量化参数且以 .gguf 结尾，fallback 走 -msf / -hff 精确文件名参数
/// 4. 其余情况直接传递 target_id
/// 5. mmproj 严格排他门禁：多模态时使用短标签或 auto，非多模态一律强制传递 none
/// 6. dspark 伴随模型：存在且非空时追加 --dspark 参数
pub(crate) fn build_downloader_args(
    source_flag: &str,
    target_id: &str,
    explicit_quant: Option<&str>,
    is_multimodal: Option<bool>,
    mmproj: Option<&str>,
    dspark: Option<&str>,
    draft_id: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    let file_flag = if source_flag == "-hf" { "-hff" } else { "-msf" };

    // 1. 主模型参数
    if let Some((repo, tag_or_file)) = target_id.split_once(':') {
        let tag_or_file_lower = tag_or_file.to_lowercase();
        if tag_or_file_lower.ends_with(".gguf") {
            if let Some(quant) = explicit_quant.filter(|q| !q.trim().is_empty()) {
                args.extend_from_slice(&[source_flag.to_string(), format!("{}:{}", repo, quant.trim().to_uppercase())]);
            } else if let Some(quant) = extract_quant_tag_from_name(&tag_or_file_lower) {
                args.extend_from_slice(&[source_flag.to_string(), format!("{}:{}", repo, quant.to_uppercase())]);
            } else {
                args.extend_from_slice(&[source_flag.to_string(), repo.to_string(), file_flag.to_string(), tag_or_file.to_string()]);
            }
        } else {
            args.extend_from_slice(&[source_flag.to_string(), format!("{}:{}", repo, tag_or_file)]);
        }
    } else {
        args.extend_from_slice(&[source_flag.to_string(), target_id.to_string()]);
    }

    // 2. mmproj 强排他门禁
    if is_multimodal == Some(true) {
        if let Some(m) = mmproj.filter(|s| !s.trim().is_empty()) {
            args.push("--mmproj".to_string());
            args.push(m.trim().to_string());
        } else {
            args.push("--mmproj".to_string());
            args.push("auto".to_string());
        }
    } else {
        args.push("--mmproj".to_string());
        args.push("none".to_string());
    }

    // 3. dspark 伴随模型
    if let Some(d) = dspark.filter(|s| !s.trim().is_empty()) {
        args.push("--dspark".to_string());
        args.push(d.trim().to_string());
    }

    // 4. draft MTP 伴随模型
    if let Some(dr) = draft_id.filter(|s| !s.trim().is_empty()) {
        args.push("--draft".to_string());
        args.push(dr.trim().to_string());
    }

    // 5. json 交互协议
    args.push("--json".to_string());
    args
}

/// 扫描本地模型目录（支持 HuggingFace 和 ModelScope 两种目录结构）
/// - HuggingFace: {models_dir}/models--{org}--{repo}/snapshots/{hash}/*.gguf
/// - ModelScope:  {models_dir}/hub/models/{org}/{repo}/*.gguf
/// - 直接 GGUF:  {models_dir}/*.gguf
/// - custom_models：用户自由添加的模型条目，同样按磁盘文件判定 isDownloaded
fn scan_and_merge_models(
    models_dir: &std::path::Path,
    source_filter: Option<&str>,
    custom_models: &[CustomModelEntry],
) -> Vec<serde_json::Value> {
    // 未下载的推荐模型展示由前端推荐底表（modelMetadataService）负责，
    // 后端只返回磁盘实际扫描到的模型，避免硬编码预设混入列表
    let mut default_models: Vec<serde_json::Value> = Vec::new();

    // 收集所有发现的 .gguf 文件（包括子目录深度扫描），目录不存在时为空
    let found_ggufs: Vec<(PathBuf, String)> = if models_dir.exists() {
        collect_all_ggufs(models_dir)
    } else {
        Vec::new()
    };

    // 自由添加的自定义模型条目：先做磁盘存在性认领（精确文件名匹配优先，仓库尾段+量化 tag 宽松匹配次之）
    let mut claimed_files: Vec<PathBuf> = Vec::new();
    let mut custom_jsons: Vec<serde_json::Value> = Vec::new();
    for entry in custom_models {
        let exact = found_ggufs
            .iter()
            .find(|(_, n)| n.to_lowercase() == entry.file_name.to_lowercase());
        let loose = || {
            let repo_tail = entry
                .id
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("")
                .to_lowercase();
            let repo_tail_nogguf = repo_tail.strip_suffix("-gguf").unwrap_or(&repo_tail);
            let repo_tail_sep_norm = repo_tail_nogguf.replace(['_', '.'], "-");
            let entry_identity = extract_structured_repo_identity_from_id(&entry.id);
            found_ggufs.iter().find(|(p, n)| {
                if is_companion_gguf_file(n) {
                    return false;
                }
                if has_conflicting_structured_identity(
                    &entry_identity,
                    &extract_structured_repo_identity_from_path(&p.to_string_lossy()),
                ) {
                    return false;
                }
                let nl = n.to_lowercase();
                let nl_sep_norm = nl.replace(['_', '.'], "-");
                !repo_tail_nogguf.is_empty()
                    && (nl.contains(repo_tail_nogguf) || nl_sep_norm.contains(&repo_tail_sep_norm))
                    && match &entry.quant {
                        Some(q) => {
                            let q_compact = q.to_lowercase().replace('_', "");
                            extract_quant_tag_from_name(&nl)
                                .map(|fq| fq.replace('_', "") == q_compact)
                                .unwrap_or(false)
                        }
                        None => false,
                    }
            })
        };
        let hit = exact.or_else(loose);
        let mut mmproj_path = None;
        let mut draft_path = None;
        if let Some((p, _)) = hit {
            claimed_files.push(p.clone());
            let parent_dir = p.parent();
            mmproj_path = parent_dir.and_then(|dir| {
                found_ggufs.iter().find(|(gp, n)| {
                    n.to_lowercase().contains("mmproj") && gp.parent() == Some(dir)
                }).map(|(gp, _)| gp.to_string_lossy().to_string())
            });
            draft_path = parent_dir.and_then(|dir| {
                found_ggufs.iter().find(|(gp, n)| {
                    let nl = n.to_lowercase();
                    (nl.contains("dspark") || nl.contains("draft"))
                        && !nl.contains("mmproj")
                        && gp.parent() == Some(dir)
                }).map(|(gp, _)| gp.to_string_lossy().to_string())
            });
        }
        let mut custom_val = custom_model::entry_to_model_json(
            entry,
            hit.is_some(),
            hit.map(|(p, _)| p.to_string_lossy().to_string()).as_deref(),
        );
        if let Some(mmp) = mmproj_path {
            custom_val["mmprojLocalPath"] = json!(mmp);
        }
        if let Some(dp) = draft_path {
            custom_val["draftLocalPath"] = json!(dp);
        }
        custom_jsons.push(custom_val);
    }

    if models_dir.exists() {
        for (file_path, file_name) in &found_ggufs {
            // 伴随模型（mmproj / dspark / dflash / draft）永远只是辅助投影器或投机草稿头，
            // 绝不能作为独立的主模型被扫描、匹配或展示
            if is_companion_gguf_file(file_name) {
                continue;
            }
            let file_size = std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0);
            let mut matched = false;

            // 尝试与预设模型列表匹配
            for model in default_models.iter_mut() {
                if let Some(id) = model.get("id").and_then(|v| v.as_str()) {
                    // 解析 repo:tag 结构（对齐 desktop ModelResolver）：
                    // tag 存在时文件名必须同时包含 repo 尾段与量化 tag，防止同 repo 不同量化误判
                    let (repo_part, tag_part) = match id.split_once(':') {
                        Some((r, t)) => (r, Some(t)),
                        None => {
                            let quant = model.get("quant").and_then(|v| v.as_str());
                            (id, quant)
                        },
                    };
                    let id_lower = repo_part.to_lowercase();
                    let name_lower = file_name.to_lowercase();
                    // tag 标准化：去除 UD- 前缀后小写比较
                    let tag_clean = tag_part.map(|t| t.to_lowercase().trim_start_matches("ud-").to_string());
                    
                    // 从物理文件名中提取量化标记
                    let file_quant = extract_quant_tag_from_name(&name_lower);
                    let tag_ok = match (&tag_clean, &file_quant) {
                        (Some(expected), Some(actual)) => expected == actual,
                        (Some(expected), None) => name_lower.contains(expected.as_str()),
                        (None, _) => true,
                    };

                    // 多种匹配策略：文件名包含模型 id 的最后一段，或 id 包含文件名前缀
                    let id_tail = id_lower.split('/').last().unwrap_or(&id_lower);
                    if tag_ok
                        && (name_lower.contains(id_tail)
                            || name_lower.replace(".gguf", "").contains(&id_tail.replace("-gguf", "")))
                    {
                        let is_multimodal = model.get("isMultiModal").and_then(|v| v.as_bool()).unwrap_or(false);
                        let is_complete = if is_multimodal {
                            // 检查同目录中是否存在 mmproj 文件
                            let parent_dir = file_path.parent();
                            if let Some(dir) = parent_dir {
                                found_ggufs.iter().any(|(p, n)| {
                                    p.parent() == Some(dir) && n.to_lowercase().contains("mmproj")
                                })
                            } else {
                                false
                            }
                        } else {
                            true
                        };

                        if is_complete {
                            model["isDownloaded"] = json!(true);
                            model["localPath"] = json!(file_path.to_string_lossy().to_string());
                            matched = true;
                            break;
                        }
                    }
                }
            }

            // 未被自定义条目认领的物理文件作为扫描探针记录保留（供前端匹配官方注册模型是否已下载）
            if !matched && !claimed_files.iter().any(|c| c == file_path) {
                // 从文件名提取真实量化标记，避免硬编码 Q4_K_M 与物理文件不符
                let real_quant = extract_quant_tag_from_name(&file_name.to_lowercase())
                    .unwrap_or_else(|| "Q4_K_M".to_string());
                let parent_dir = file_path.parent();
                let mmproj_path = parent_dir.and_then(|dir| {
                    found_ggufs.iter().find(|(p, n)| {
                        n.to_lowercase().contains("mmproj") && p.parent() == Some(dir)
                    }).map(|(p, _)| p.to_string_lossy().to_string())
                });
                let draft_path = parent_dir.and_then(|dir| {
                    found_ggufs.iter().find(|(p, n)| {
                        let nl = n.to_lowercase();
                        (nl.contains("dspark") || nl.contains("draft"))
                            && !nl.contains("mmproj")
                            && p.parent() == Some(dir)
                    }).map(|(p, _)| p.to_string_lossy().to_string())
                });

                default_models.push(json!({
                    "id": file_name.trim_end_matches(".gguf"),
                    "name": file_name.trim_end_matches(".gguf"),
                    "author": "Local",
                    "source": "modelscope",
                    "quant": real_quant,
                    "fileSize": file_size,
                    "params": "Unknown",
                    "isMultiModal": mmproj_path.is_some(),
                    "isDownloaded": true,
                    "localPath": file_path.to_string_lossy().to_string(),
                    "mmprojLocalPath": mmproj_path,
                    "draftLocalPath": draft_path,
                    "scanned_only": true,
                }));
            }
        }
    }

    // 合并用户自由添加的模型条目
    default_models.extend(custom_jsons);

    if let Some(src) = source_filter {
        default_models
            .into_iter()
            .filter(|m| m.get("source").and_then(|s| s.as_str()) == Some(src))
            .collect()
    } else {
        default_models
    }
}

/// 判断文件名是否属于跨卷迁移/临时写入残留（`*.part`、`*.tmp-*` 或 `*.migrating`），扫盘时必须忽略
pub(crate) fn is_temp_migration_artifact(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".part") || lower.contains(".tmp-") || lower.ends_with(".migrating")
}

/// 启动期清扫模型目录及子目录内残留的 `*.part` / `*.tmp-*` 临时迁移文件
pub(crate) fn cleanup_stale_model_temp_artifacts(root: &std::path::Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    cleanup_stale_model_temp_artifacts_recursive(root, 0, &mut removed);
    removed
}

fn cleanup_stale_model_temp_artifacts_recursive(
    dir: &std::path::Path,
    depth: usize,
    removed: &mut Vec<PathBuf>,
) {
    if depth > 6 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.filter_map(|e| e.ok()) {
        if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if name.starts_with('_') {
                continue;
            }
            cleanup_stale_model_temp_artifacts_recursive(&path, depth + 1, removed);
        } else if path.is_file() && is_temp_migration_artifact(&name) {
            if std::fs::remove_file(&path).is_ok() {
                removed.push(path);
            }
        }
    }
}

/// 深度递归收集目录下所有 .gguf 文件（含 HuggingFace/ModelScope 子目录结构）
/// 显式忽略 `*.part` / `*.tmp-*` 临时残留文件；返回 (文件绝对路径, 文件名) 列表
pub(crate) fn collect_all_ggufs(root: &std::path::Path) -> Vec<(PathBuf, String)> {
    let mut result = Vec::new();
    collect_ggufs_recursive(root, root, 0, &mut result);
    result
}

fn collect_ggufs_recursive(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    result: &mut Vec<(PathBuf, String)>,
) {
    // 最大递归深度限制（HuggingFace 最深约 4 层：models--org--repo/snapshots/hash/file.gguf）
    if depth > 6 {
        return;
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
            continue;
        }
        if path.is_dir() {
            // 跳过内部保留目录（所有以 `_` 开头的目录，如 `_wemm`），严禁泄漏到通用语言模型列表
            if entry.file_name().to_string_lossy().starts_with('_') {
                continue;
            }
            collect_ggufs_recursive(root, &path, depth + 1, result);
        } else if path.is_file() {
            if let Some(name) = path.file_name() {
                let name_str = name.to_string_lossy();
                if is_temp_migration_artifact(&name_str) {
                    continue;
                }
                if let Some(ext) = path.extension() {
                    if ext.to_string_lossy().to_lowercase() == "gguf" {
                        result.push((path.clone(), name_str.to_string()));
                    }
                }
            }
        }
    }
}

/// 检查指定模型的主模型与多模态投影文件是否真实落盘就绪
/// 返回元组: (主模型是否存在且大小有效, 多模态投影文件是否存在且大小有效)
pub(crate) fn verify_model_artifacts(
    models_dir: &std::path::Path,
    model_id: &str,
    is_multimodal: bool,
) -> (bool, bool) {
    const MIN_MAIN_MODEL_BYTES: u64 = 10 * 1024 * 1024;
    if !models_dir.exists() {
        return (false, false);
    }
    let found_ggufs = collect_all_ggufs(models_dir);
    let model_id_lower = model_id.to_lowercase();
    let id_clean_source = model_id_lower.split('@').next().unwrap_or(&model_id_lower);
    let repo_part = id_clean_source.split_once(':').map(|(r, _)| r).unwrap_or(id_clean_source);
    let id_tail = repo_part.split('/').last().unwrap_or(repo_part);
    let id_clean = id_tail.replace("-gguf", "");

    // 1. 查找主模型（必须大于 10MB 且非伴随模型 mmproj/dspark/dflash/draft）
    // 复用 find_model_file 统一口径：支持 ModelScope/HuggingFace 仓库目录结构、跨 owner 隔离、
    // 紧凑量化归一（Q4_K_M vs q4km）以及 `-`/`_`/`.` 分隔符差异（如 `-i1-GGUF` vs `.i1-Q4_K_M.gguf`）。
    let valid_main_ggufs: Vec<(PathBuf, String)> = found_ggufs
        .iter()
        .filter(|(p, name)| {
            let nl = name.to_lowercase();
            !is_companion_gguf_file(name)
                && nl.ends_with(".gguf")
                && std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) >= MIN_MAIN_MODEL_BYTES
        })
        .cloned()
        .collect();

    let main_model_path = find_model_file(model_id, models_dir, &valid_main_ggufs).filter(|p| {
        let is_valid_gguf_name = p
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase().ends_with(".gguf") && !is_companion_gguf_file(n))
            .unwrap_or(false);
        is_valid_gguf_name
            && std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) >= MIN_MAIN_MODEL_BYTES
    });

    let main_exists = main_model_path.is_some();
    if !main_exists {
        return (false, false);
    }

    // 2. 若非多模态模型，无需检测 mmproj
    if !is_multimodal {
        return (true, true);
    }

    // 3. 多模态模型：检测同目录或 models_dir 下是否存在有效的 mmproj 投影文件
    let parent_dir = main_model_path.as_ref().and_then(|p| p.parent());
    let mmproj_exists = found_ggufs.iter().any(|(p, name)| {
        let nl = name.to_lowercase();
        if !nl.contains("mmproj") || !nl.ends_with(".gguf") {
            return false;
        }
        let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if size < 1024 * 1024 {
            return false;
        }
        if let Some(dir) = parent_dir {
            if p.parent() == Some(dir) {
                return true;
            }
        }
        let id_clean_sep_norm = id_clean.replace(['_', '.'], "-");
        let nl_sep_norm = nl.replace(['_', '.'], "-");
        nl.contains(&id_clean)
            || nl_sep_norm.contains(&id_clean_sep_norm)
            || (id_clean.contains("bonsai") && nl.contains("bonsai"))
    });

    (main_exists, mmproj_exists)
}

/// 模型下载终态裁决结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelDownloadVerdict {
    Completed,
    Failed,
}

/// 模型下载终态裁决（纯函数，便于确定性回归测试）
///
/// 判定铁律：只有「下载进程成功退出」+「无流内错误上报」+「主模型真实落盘」三者同时成立才算完成。
/// 严禁单独以「磁盘上存在同名 GGUF」兜底为成功——否则半截下载、旧版本残留或本次直接失败都会被伪装成已完成。
pub(crate) fn judge_model_download_outcome(
    process_succeeded: bool,
    stream_error_reported: bool,
    main_model_exists: bool,
) -> ModelDownloadVerdict {
    if process_succeeded && !stream_error_reported && main_model_exists {
        ModelDownloadVerdict::Completed
    } else {
        ModelDownloadVerdict::Failed
    }
}

/// 解析多模态模型所配套的视觉投影器文件名（mmproj）
#[allow(dead_code)]
pub(crate) fn resolve_mmproj_filename(model_id: &str, source_flag: &str) -> Option<String> {
    let lower = model_id.to_lowercase();
    if lower.contains("bonsai") {
        if source_flag == "-ms" {
            Some("Ternary-Bonsai-2-27B-mmproj-Q8_0.gguf".to_string())
        } else {
            Some("mmproj-Q8_0.gguf".to_string())
        }
    } else if lower.contains("wemm") {
        Some("mmproj-WeMM-Embedding-2B-BF16.gguf".to_string())
    } else {
        None
    }
}

/// 获取 llama-model-download 可执行文件路径
/// 资源查找范围仅限：自身安装目录与用户数据目录，禁止向上逐级探测
/// 查找顺序：
/// 1. 安装目录 bin（resource_scope 白名单，不含宿主 desktop 共享根）
/// 2. 用户数据目录
pub fn resolve_model_downloader(install_bin_dirs: &[PathBuf]) -> PathBuf {
    let exe_name = if cfg!(windows) { "llama-model-download.exe" } else { "llama-model-download" };

    // 收集某个 bin 目录下所有可用的下载器版本绝对路径（子目录名形如 llama-model-download-<version>）
    // 关键约束：不同版本能力不同 —— 1.0.0 不支持 --mmproj / --dspark / --draft 伴随模型参数，
    // master-v1.0.2+ 才支持。若沿用「read_dir 第一个命中即返回」，在多版本并存的安装目录里
    // 会随机选中旧版，导致下载命令带上 --mmproj 时报 "Unknown argument '--mmproj'" 而整个下载失败。
    // 因此这里必须收集全部版本，交由调用方按版本号降序择优。
    let collect_in_bin_dir = |bin_dir: &PathBuf, out: &mut Vec<PathBuf>| {
        if !bin_dir.exists() {
            return;
        }
        if let Ok(entries) = std::fs::read_dir(bin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let dir_name = path.file_name().unwrap_or_default().to_string_lossy();
                    if dir_name == "llama-model-download" || dir_name.starts_with("llama-model-download-") {
                        let target = path.join(exe_name);
                        if target.exists() {
                            out.push(target);
                        }
                    }
                }
            }
        }
        // 兜底：直接存放在 bin 根目录（无版本目录，无法判定版本，按最低优先级追加）
        let direct = bin_dir.join(exe_name);
        if direct.exists() {
            out.push(direct);
        }
    };

    // 从版本子目录名（llama-model-download-<version>）提取可比较的版本段
    // 返回 (是否具备版本信息, 版本段字符串)。带版本的条目恒优先于无版本条目。
    let version_key = |p: &PathBuf| -> (bool, String) {
        let dir = p
            .parent()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(v) = dir.strip_prefix("llama-model-download-") {
            // master 视为最新主线，排序时置于所有数字版本之上
            (true, v.to_string())
        } else {
            (false, String::new())
        }
    };

    // 依次收集：自身安装目录 bin → 用户数据目录
    let mut candidates: Vec<PathBuf> = Vec::new();
    for bin_dir in install_bin_dirs {
        collect_in_bin_dir(bin_dir, &mut candidates);
    }
    for bin_dir in crate::resource_scope::allowed_user_data_bin_dirs() {
        collect_in_bin_dir(&bin_dir, &mut candidates);
    }

    if candidates.is_empty() {
        // 未命中时返回裸文件名（调用方按错误路径处理），不再向上探测
        return PathBuf::from(exe_name);
    }

    // 择优：带版本 > 无版本；同类内按版本段降序（master / 更高语义版本优先）
    // 稳定排序保证同版本段时保持收集顺序（自身安装目录优先于用户数据目录）。
    candidates.sort_by(|a, b| {
        let ka = version_key(a);
        let kb = version_key(b);
        kb.0.cmp(&ka.0).then_with(|| kb.1.cmp(&ka.1))
    });

    let chosen = candidates[0].clone();
    if candidates.len() > 1 {
        debug!(
            "[downloader] 检测到多个 llama-model-download 版本，按版本降序选用: {:?}（候选 {:?}）",
            chosen,
            candidates
        );
    }
    chosen
}

// ─────────────────────── 路由 Handler ───────────────────────

#[derive(Debug, Deserialize, Default)]
pub struct EngineStatusQuery {
    pub lang: Option<String>,
}

/// GET /api/engine/status?lang=<locale>
/// 返回引擎当前状态（主程序用于感知 Tier 2 是否就绪；支持可选 ?lang= 按请求覆盖展示名，非法/未支持值软回退不返 400）
async fn engine_status(
    State(state): State<AppState>,
    Query(query): Query<EngineStatusQuery>,
) -> impl IntoResponse {
    let status = state.coordinator.get_status_for_lang(query.lang.as_deref()).await;
    Json(status)
}

#[derive(Debug, Deserialize)]
pub struct SetEngineLanguageReq {
    pub language: String,
}

/// POST /api/engine/language
/// 校验并持久化引擎界面语言：
/// - 非白名单/非法输入返回 400 `{ "ok": false, "error": "invalid_language" }`
/// - 规范化后与当前语种一致则幂等直返 200
/// - 先执行原子磁盘持久化，失败直返 500 且零内存副作用；成功后再更新内存并广播状态
async fn set_engine_language(
    State(state): State<AppState>,
    Json(payload): Json<SetEngineLanguageReq>,
) -> impl IntoResponse {
    let Some(locale) = crate::engine::normalize_locale(payload.language.trim()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_language" })),
        )
            .into_response();
    };
    let normalized = locale.as_str().to_string();

    let mut candidate_config = {
        let config = state.coordinator.config.lock().await;
        let current_norm = config
            .language
            .as_deref()
            .and_then(crate::engine::normalize_locale)
            .map(|l| l.as_str());
        if current_norm == Some(normalized.as_str()) {
            return (
                StatusCode::OK,
                Json(json!({ "ok": true, "language": normalized })),
            )
                .into_response();
        }
        config.clone()
    };

    candidate_config.language = Some(normalized.clone());
    if let Err(e) = candidate_config.save_to_disk() {
        warn!("持久化引擎语言配置失败: {}", e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": "persist_failed" })),
        )
            .into_response();
    }

    {
        let mut config = state.coordinator.config.lock().await;
        config.language = Some(normalized.clone());
    }
    state.coordinator.notify_status_changed().await;

    // 通知已挂载的 Tauri 前端窗口实时切换界面语言，并同步刷新系统托盘菜单文案（#244）
    if let Some(app_handle) = state.app_handle.as_ref() {
        crate::refresh_tray_menu(app_handle, Some(locale));
        use tauri::{Emitter, Manager};
        if let Some(window) = app_handle.get_webview_window("main") {
            if let Err(e) = window.emit(
                "engine:language-changed",
                json!({ "language": normalized }),
            ) {
                tracing::warn!("推送 engine:language-changed 事件失败: {}", e);
            }
        }
    }

    (
        StatusCode::OK,
        Json(json!({ "ok": true, "language": normalized })),
    )
        .into_response()
}

/// 构造引擎状态 SSE 帧流（返回原始 JSON 文本帧，供路由 handler 与单元测试共用）：
/// 1. 先 `subscribe()` 再取 `get_status().await` 作为首帧，消除首帧与广播间隙丢帧；
/// 2. 循环内 `tokio::select!` 同时监听广播与停机信号：
///    - 收到新状态：仅当 `status.revision > last_sent_revision` 时下发（防乱序/重复）；
///    - 遇到 `RecvError::Lagged(skipped)`：`tracing::warn!` 记录并立即重新拉取权威快照补发；
///    - 收到停机信号：立即下发 `status = "stopping"` 终帧并返回 `None` 闭合流，保障 `axum::serve` `<500ms` 优雅退出。
pub(crate) async fn build_engine_status_json_stream(
    coordinator: Arc<EngineCoordinator>,
) -> impl futures::Stream<Item = String> {
    // 铁律：先订阅广播与停机信号，再抓取权威初始快照，避免间隙漏帧
    let rx = coordinator.status_broadcast.subscribe();
    let shutdown_rx = coordinator.subscribe_shutdown();
    let initial = coordinator.get_status().await;
    let initial_rev = initial.revision;
    let initial_is_stopping = initial.status == "stopping" || *shutdown_rx.borrow();
    let initial_data = serde_json::to_string(&initial).unwrap_or_default();

    futures::stream::unfold(
        (
            coordinator,
            rx,
            shutdown_rx,
            Some((initial_data, initial_is_stopping)),
            initial_rev,
            false,
        ),
        |(coordinator, mut rx, mut shutdown_rx, pending_initial, mut last_sent_revision, terminated)| async move {
            if terminated {
                return None;
            }
            if let Some((first, is_stopping)) = pending_initial {
                return Some((
                    first,
                    (
                        coordinator,
                        rx,
                        shutdown_rx,
                        None,
                        last_sent_revision,
                        is_stopping,
                    ),
                ));
            }

            loop {
                if *shutdown_rx.borrow() {
                    let mut stopping = coordinator.get_status().await;
                    stopping.status = "stopping".to_string();
                    let data = serde_json::to_string(&stopping).unwrap_or_default();
                    return Some((
                        data,
                        (
                            coordinator,
                            rx,
                            shutdown_rx,
                            None,
                            stopping.revision.max(last_sent_revision),
                            true,
                        ),
                    ));
                }

                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() || changed.is_err() {
                            let mut stopping = coordinator.get_status().await;
                            stopping.status = "stopping".to_string();
                            let data = serde_json::to_string(&stopping).unwrap_or_default();
                            return Some((
                                data,
                                (
                                    coordinator,
                                    rx,
                                    shutdown_rx,
                                    None,
                                    stopping.revision.max(last_sent_revision),
                                    true,
                                ),
                            ));
                        }
                    }
                    recv = rx.recv() => {
                        match recv {
                            Ok(mut status) => {
                                if status.revision > last_sent_revision {
                                    last_sent_revision = status.revision;
                                    if status.current_model.is_some() {
                                        // 实时读取当前 config.language 并执行 O(1) 纯内存查表，零磁盘 I/O
                                        status.current_model_name = coordinator
                                            .resolve_current_model_name_in_memory(None)
                                            .await;
                                    }
                                    let is_stopping = status.status == "stopping";
                                    let data = serde_json::to_string(&status).unwrap_or_default();
                                    return Some((
                                        data,
                                        (
                                            coordinator,
                                            rx,
                                            shutdown_rx,
                                            None,
                                            last_sent_revision,
                                            is_stopping,
                                        ),
                                    ));
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!("SSE 状态订阅滞后 {} 条广播，立即重取最新权威快照补发", skipped);
                                let fresh = coordinator.get_status().await;
                                let next_rev = fresh.revision.max(last_sent_revision);
                                let is_stopping = fresh.status == "stopping";
                                let data = serde_json::to_string(&fresh).unwrap_or_default();
                                return Some((
                                    data,
                                    (
                                        coordinator,
                                        rx,
                                        shutdown_rx,
                                        None,
                                        next_rev,
                                        is_stopping,
                                    ),
                                ));
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                return None;
                            }
                        }
                    }
                }
            }
        },
    )
}

/// GET /api/engine/events
/// SSE 实时事件流：实时向连接端（如 Desktop）广播状态变更快照
async fn engine_status_events(
    State(state): State<AppState>,
) -> Sse<impl futures::Stream<Item = Result<Event, std::convert::Infallible>>> {
    use futures::StreamExt;
    let json_stream = build_engine_status_json_stream(state.coordinator.clone()).await;
    let stream = json_stream.map(|data| Ok(Event::default().data(data)));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// GET /api/engine/list
/// 返回计算引擎管理列表（含已安装、未安装与推荐适配类型）
async fn engine_list(State(state): State<AppState>) -> impl IntoResponse {
    let installed = state.coordinator.scheduler.scan_installed_engines().await;
    let status = state.coordinator.get_status().await;
    let active_backend = status.active_backend;
    let best_tier = status.hardware.best_tier;
    let gpu_name = status.hardware.gpu_name.to_lowercase();
    let is_darwin = cfg!(target_os = "macos") || status.hardware.os_platform.as_deref() == Some("darwin");

    let has_cuda13 = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Cuda && e.dir_name.contains("cuda-13"));
    let has_cuda12 = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Cuda && !e.dir_name.contains("cuda-13"));
    let has_vulkan = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Vulkan);
    let has_cpu = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Cpu);
    let has_metal = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Metal);
    let has_hip = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Hip || e.tier == crate::hardware::gpu_info::AccelerationTier::Rocm);
    let has_sycl = installed.iter().any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Sycl);

    let is_nvidia = best_tier == "cuda" || gpu_name.contains("nvidia") || gpu_name.contains("geforce");
    let is_amd = best_tier == "hip" || best_tier == "rocm" || gpu_name.contains("amd") || gpu_name.contains("radeon");
    let is_intel = best_tier == "sycl" || gpu_name.contains("intel") || gpu_name.contains("arc");

    // 探测显卡驱动版本与 CUDA 最大支持
    let (driver_ver, cuda_max_ver) = if is_nvidia {
        crate::hardware::driver_compliance::detect_nvidia_driver_info().await
    } else {
        (None, None)
    };

    let is_cn = true; // 默认国内加速源，对齐系统环境
    let nvidia_update_url = crate::hardware::driver_compliance::get_vendor_driver_update_url("nvidia", is_cn);
    let amd_update_url = crate::hardware::driver_compliance::get_vendor_driver_update_url("amd", is_cn);
    let intel_update_url = crate::hardware::driver_compliance::get_vendor_driver_update_url("intel", is_cn);

    // CUDA 13 要求 Windows 驱动 >= 560.00
    let cuda13_compliant = match driver_ver {
        Some(ver) => ver >= 560.0,
        None => match cuda_max_ver {
            Some(cuda_v) => cuda_v >= 12.6,
            None => true, // 无法确定时默认允许
        },
    };

    // CUDA 12 要求驱动 >= 525.60
    let cuda12_compliant = match driver_ver {
        Some(ver) => ver >= 525.0,
        None => true,
    };

    // 根据当前 CPU 指令集特征动态决策最适 CPU 编译变体 (AVX2 -> AVX -> SSE4.2/NoAVX)
    // 展示文案由 UI 层通过 nameCode / performanceCode 经 t() 本地化，后端严禁硬编码中文
    let (cpu_id, cpu_name, cpu_name_code, cpu_backend, cpu_perf_code) =
        if status.hardware.has_avx2.unwrap_or(false) {
            ("cpu", "CPU (AVX2)", "cpu", "cpu", "cpu_avx2")
        } else if status.hardware.has_avx.unwrap_or(false) {
            ("cpu-avx", "CPU (AVX)", "cpu-avx", "cpu-avx", "cpu_avx")
        } else {
            ("cpu-noavx", "CPU (SSE4.2)", "cpu-noavx", "cpu-noavx", "cpu_noavx")
        };

    // 检查已安装 CPU 引擎是否与当前 CPU 指令集真正兼容，杜绝 0xC000001D 假就绪
    let has_compatible_cpu = installed.iter().any(|e| {
        if e.tier != crate::hardware::gpu_info::AccelerationTier::Cpu {
            return false;
        }
        crate::engine::scheduler::EngineScheduler::is_cpu_engine_compatible(&e.dir_name, &crate::hardware::CpuInfo {
            model: "query".to_string(),
            cores: status.hardware.cpu_cores.unwrap_or(4) as u32,
            threads: status.hardware.cpu_threads.unwrap_or(4) as u32,
            speed_mhz: 3000,
            has_avx2: status.hardware.has_avx2.unwrap_or(false),
            has_avx: status.hardware.has_avx.unwrap_or(false),
            has_fma: false,
        })
    });

    // 异步拉取或从缓存获取最新 manifest.json，用于提取精确下载包体积
    let manifest = get_cached_manifest().await;

    let mut list = Vec::new();

    if is_darwin {
        // macOS 平台：输出 Metal (Apple Silicon) 与 CPU
        let metal_size = resolve_package_size_mb(manifest.as_ref(), "metal");
        let cpu_size = resolve_package_size_mb(manifest.as_ref(), "cpu");
        // 推荐与适配类型基于硬件最佳层级判定，与是否已下载无关
        let metal_recommended = best_tier == "metal";

        list.push(json!({
            "id": "metal",
            "name": "Apple Metal",
            "backend": "metal",
            "matchType": if metal_recommended { "best" } else { "compatible" },
            "matchCode": if metal_recommended { "best" } else { "compatible" },
            "matchText": if metal_recommended { "best" } else { "compatible" },
            "isRecommended": metal_recommended,
            "performanceCode": "metal_100",
            "performance": "metal_100",
            "isCurrent": active_backend == "metal",
            "isInstalled": has_metal,
            "downloadSizeMb": metal_size,
            "driverCompliant": true
        }));
        list.push(json!({
            "id": "cpu",
            "name": "CPU",
            "backend": "cpu",
            "matchType": if !metal_recommended { "best" } else { "fallback" },
            "matchCode": if !metal_recommended { "best" } else { "fallback" },
            "matchText": if !metal_recommended { "best" } else { "fallback" },
            "isRecommended": !metal_recommended,
            "performanceCode": "cpu_fallback",
            "performance": "cpu_fallback",
            "isCurrent": active_backend == "cpu",
            "isInstalled": has_cpu,
            "downloadSizeMb": cpu_size,
            "driverCompliant": true
        }));
    } else {
        // Windows / Linux 平台：绝对不展示 Apple Metal
        let vulkan_size = resolve_package_size_mb(manifest.as_ref(), "vulkan");
        let cpu_size = resolve_package_size_mb(manifest.as_ref(), cpu_backend);

        if is_nvidia {
            let cuda13_size = resolve_package_size_mb(manifest.as_ref(), "cuda134");
            let cuda12_size = resolve_package_size_mb(manifest.as_ref(), "cuda");

            // 推荐与适配类型基于驱动合规性判定，与是否已下载无关：
            // 驱动合规的 CUDA 就是"最佳适配"，即使它尚未下载；Vulkan 仅在驱动不达标时推荐
            let recommend_cuda13 = cuda13_compliant;
            let recommend_cuda12 = !cuda13_compliant && cuda12_compliant;
            let recommend_vulkan = !cuda13_compliant && !cuda12_compliant;

            // CUDA 13.x（最新驱动，具体小版本随官方 Toolkit 升级前进）
            list.push(json!({
                "id": "cuda134",
                "name": "CUDA 13.x",
                "backend": "cuda134",
                "matchType": if recommend_cuda13 { "best" } else { "compatible" },
                "matchCode": if recommend_cuda13 { "best_latest" } else { "compatible" },
                "matchText": if recommend_cuda13 { "best_latest" } else { "compatible" },
                "isRecommended": recommend_cuda13,
                "performanceCode": "cuda13_100",
                "performance": "cuda13_100",
                "isCurrent": active_backend == "cuda134",
                "isInstalled": has_cuda13,
                "downloadSizeMb": cuda13_size,
                "driverCompliant": cuda13_compliant,
                "driverUpdateUrl": nvidia_update_url
            }));
            // CUDA 12.4（主流驱动，驱动合规即为正确适配）
            list.push(json!({
                "id": "cuda",
                "name": "CUDA 12.4",
                "backend": "cuda",
                "matchType": if cuda12_compliant { "best" } else { "compatible" },
                "matchCode": if cuda12_compliant { "compliant" } else { "compatible" },
                "matchText": if cuda12_compliant { "compliant" } else { "compatible" },
                "isRecommended": recommend_cuda12,
                "performanceCode": "cuda12_95",
                "performance": "cuda12_95",
                "isCurrent": active_backend == "cuda",
                "isInstalled": has_cuda12,
                "downloadSizeMb": cuda12_size,
                "driverCompliant": cuda12_compliant,
                "driverUpdateUrl": nvidia_update_url
            }));
            // Vulkan 通用加速 (NVIDIA 卡下属于跨平台兼容模式)
            list.push(json!({
                "id": "vulkan",
                "name": "Vulkan",
                "backend": "vulkan",
                "matchType": if recommend_vulkan { "best" } else { "compatible" },
                "matchCode": if recommend_vulkan { "best" } else { "compatible" },
                "matchText": if recommend_vulkan { "best" } else { "compatible" },
                "isRecommended": recommend_vulkan,
                "performanceCode": "vulkan_70",
                "performance": "vulkan_70",
                "isCurrent": active_backend == "vulkan",
                "isInstalled": has_vulkan,
                "downloadSizeMb": vulkan_size,
                "driverCompliant": true
            }));
            // CPU 保底
            list.push(json!({
                "id": cpu_id,
                "name": cpu_name,
                "nameCode": cpu_name_code,
                "backend": cpu_backend,
                "matchType": "fallback",
                "matchCode": "fallback",
                "matchText": "fallback",
                "isRecommended": false,
                "performanceCode": cpu_perf_code,
                "performance": cpu_perf_code,
                "isCurrent": active_backend == cpu_backend || active_backend == "cpu",
                "isInstalled": has_compatible_cpu,
                "downloadSizeMb": cpu_size,
                "driverCompliant": true
            }));
        } else if is_amd {
            let hip_size = resolve_package_size_mb(manifest.as_ref(), "hip");
            // 推荐与适配类型基于硬件最佳层级判定，与是否已下载无关
            let hip_recommended = best_tier == "hip" || best_tier == "rocm";

            list.push(json!({
                "id": "hip",
                "name": "ROCm / HIP",
                "backend": "hip",
                "matchType": if hip_recommended { "best" } else { "compatible" },
                "matchCode": if hip_recommended { "best" } else { "compatible" },
                "matchText": if hip_recommended { "best" } else { "compatible" },
                "isRecommended": hip_recommended,
                "performanceCode": "hip_100",
                "performance": "hip_100",
                "isCurrent": active_backend == "hip" || active_backend == "rocm",
                "isInstalled": has_hip,
                "downloadSizeMb": hip_size,
                "driverCompliant": true,
                "driverUpdateUrl": amd_update_url
            }));
            list.push(json!({
                "id": "vulkan",
                "name": "Vulkan",
                "backend": "vulkan",
                "matchType": if !hip_recommended { "best" } else { "compatible" },
                "matchCode": if !hip_recommended { "best" } else { "compatible" },
                "matchText": if !hip_recommended { "best" } else { "compatible" },
                "isRecommended": !hip_recommended,
                "performanceCode": "vulkan_70",
                "performance": "vulkan_70",
                "isCurrent": active_backend == "vulkan",
                "isInstalled": has_vulkan,
                "downloadSizeMb": vulkan_size,
                "driverCompliant": true
            }));
            list.push(json!({
                "id": cpu_id,
                "name": cpu_name,
                "nameCode": cpu_name_code,
                "backend": cpu_backend,
                "matchType": "fallback",
                "matchCode": "fallback",
                "matchText": "fallback",
                "isRecommended": false,
                "performanceCode": cpu_perf_code,
                "performance": cpu_perf_code,
                "isCurrent": active_backend == cpu_backend || active_backend == "cpu",
                "isInstalled": has_compatible_cpu,
                "downloadSizeMb": cpu_size,
                "driverCompliant": true
            }));
        } else if is_intel {
            let sycl_size = resolve_package_size_mb(manifest.as_ref(), "sycl");
            // 推荐与适配类型基于硬件最佳层级判定，与是否已下载无关
            let sycl_recommended = best_tier == "sycl";

            list.push(json!({
                "id": "sycl",
                "name": "Intel SYCL",
                "backend": "sycl",
                "matchType": if sycl_recommended { "best" } else { "compatible" },
                "matchCode": if sycl_recommended { "best" } else { "compatible" },
                "matchText": if sycl_recommended { "best" } else { "compatible" },
                "isRecommended": sycl_recommended,
                "performanceCode": "sycl_80",
                "performance": "sycl_80",
                "isCurrent": active_backend == "sycl",
                "isInstalled": has_sycl,
                "downloadSizeMb": sycl_size,
                "driverCompliant": true,
                "driverUpdateUrl": intel_update_url
            }));
            list.push(json!({
                "id": "vulkan",
                "name": "Vulkan",
                "backend": "vulkan",
                "matchType": if !sycl_recommended { "best" } else { "compatible" },
                "matchCode": if !sycl_recommended { "best" } else { "compatible" },
                "matchText": if !sycl_recommended { "best" } else { "compatible" },
                "isRecommended": !sycl_recommended,
                "performanceCode": "vulkan_70",
                "performance": "vulkan_70",
                "isCurrent": active_backend == "vulkan",
                "isInstalled": has_vulkan,
                "downloadSizeMb": vulkan_size,
                "driverCompliant": true
            }));
            list.push(json!({
                "id": cpu_id,
                "name": cpu_name,
                "nameCode": cpu_name_code,
                "backend": cpu_backend,
                "matchType": "fallback",
                "matchCode": "fallback",
                "matchText": "fallback",
                "isRecommended": false,
                "performanceCode": cpu_perf_code,
                "performance": cpu_perf_code,
                "isCurrent": active_backend == cpu_backend || active_backend == "cpu",
                "isInstalled": has_compatible_cpu,
                "downloadSizeMb": cpu_size,
                "driverCompliant": true
            }));
        } else {
            // 通用/纯 CPU 情况：若检测到 Vulkan 则列出 Vulkan，否则 CPU 为最佳推荐
            // 推荐与适配类型基于硬件最佳层级判定，与是否已下载无关
            let has_gpu = !status.hardware.gpu_name.is_empty();
            let recommend_vulkan = has_gpu;
            let recommend_cpu = !has_gpu;

            list.push(json!({
                "id": "vulkan",
                "name": "Vulkan",
                "nameCode": "vulkan_generic",
                "backend": "vulkan",
                "matchType": if recommend_vulkan { "best" } else { "compatible" },
                "matchCode": if recommend_vulkan { "best" } else { "compatible" },
                "matchText": if recommend_vulkan { "best" } else { "compatible" },
                "isRecommended": recommend_vulkan,
                "performanceCode": "vulkan_70",
                "performance": "vulkan_70",
                "isCurrent": active_backend == "vulkan",
                "isInstalled": has_vulkan,
                "downloadSizeMb": vulkan_size,
                "driverCompliant": true
            }));
            list.push(json!({
                "id": cpu_id,
                "name": cpu_name,
                "nameCode": cpu_name_code,
                "backend": cpu_backend,
                "matchType": if recommend_cpu { "best" } else { "fallback" },
                "matchCode": if recommend_cpu { "best" } else { "fallback" },
                "matchText": if recommend_cpu { "best" } else { "fallback" },
                "isRecommended": recommend_cpu,
                "performanceCode": cpu_perf_code,
                "performance": cpu_perf_code,
                "isCurrent": active_backend == cpu_backend || active_backend == "cpu",
                "isInstalled": has_compatible_cpu,
                "downloadSizeMb": cpu_size,
                "driverCompliant": true
            }));
        }
    }

    // 解析云端最新版本构建号（如 "b11095" -> 11095）用于版本更新对比
    let latest_version_str = manifest.as_ref().and_then(|m| m.latest_version.clone());
    let latest_build_num = latest_version_str.as_deref().and_then(|v| {
        let trimmed = v.trim_start_matches('b');
        trimmed.parse::<u64>().ok()
    });

    // 针对每个条目，对比本地安装构建版本与云端最新版本
    for item in list.iter_mut() {
        let is_installed = item.get("isInstalled").and_then(|v| v.as_bool()).unwrap_or(false);
        let backend_str = item.get("backend").and_then(|v| v.as_str()).unwrap_or("");

        let mut max_installed_build: Option<u64> = None;
        if is_installed {
            // 从 installed 列表中找到与当前条目匹配的所有引擎项，选取最大构建号
            for eng in &installed {
                let eng_tier_str = match eng.tier {
                    crate::hardware::gpu_info::AccelerationTier::Cuda => {
                        if eng.dir_name.contains("cuda-13") {
                            "cuda134"
                        } else {
                            "cuda"
                        }
                    }
                    crate::hardware::gpu_info::AccelerationTier::Vulkan => "vulkan",
                    crate::hardware::gpu_info::AccelerationTier::Cpu => "cpu",
                    crate::hardware::gpu_info::AccelerationTier::Metal => "metal",
                    crate::hardware::gpu_info::AccelerationTier::Rocm | crate::hardware::gpu_info::AccelerationTier::Hip => "hip",
                    crate::hardware::gpu_info::AccelerationTier::Sycl => "sycl",
                };
                if eng_tier_str == backend_str || (backend_str.starts_with("cpu") && eng_tier_str == "cpu") {
                    if let Some(ref bn) = eng.build_num {
                        if let Ok(num) = bn.parse::<u64>() {
                            max_installed_build = Some(max_installed_build.map_or(num, |curr| curr.max(num)));
                        }
                    }
                }
            }
        }

        let has_update = match (is_installed, max_installed_build, latest_build_num) {
            (true, Some(inst_b), Some(latest_b)) => latest_b > inst_b,
            _ => false,
        };

        if let Some(obj) = item.as_object_mut() {
            obj.insert("hasUpdate".to_string(), json!(has_update));
            if let Some(ref lv) = latest_version_str {
                obj.insert("latestVersion".to_string(), json!(lv));
            }
            if let Some(inst_b) = max_installed_build {
                obj.insert("installedVersion".to_string(), json!(format!("b{}", inst_b)));
            }
        }
    }

    Json(list)
}

/// POST /api/engine/switch
/// 切换 AI 计算后端（同时持久化配置；若服务正在运行则自动热重启生效）
async fn switch_engine(
    State(state): State<AppState>,
    Json(payload): Json<SwitchEngineReq>,
) -> impl IntoResponse {
    info!("请求切换计算后端至: {}", payload.backend);

    // 1. 验证目标后端对应引擎是否已在本地安装
    let installed = state.coordinator.scheduler.scan_installed_engines().await;
    let backend_installed = installed.iter().any(|eng| {
        let eng_tier_str = match eng.tier {
            crate::hardware::gpu_info::AccelerationTier::Cuda => {
                if eng.dir_name.contains("cuda-13") {
                    "cuda134"
                } else {
                    "cuda"
                }
            }
            crate::hardware::gpu_info::AccelerationTier::Vulkan => "vulkan",
            crate::hardware::gpu_info::AccelerationTier::Cpu => "cpu",
            crate::hardware::gpu_info::AccelerationTier::Metal => "metal",
            crate::hardware::gpu_info::AccelerationTier::Rocm | crate::hardware::gpu_info::AccelerationTier::Hip => "hip",
            crate::hardware::gpu_info::AccelerationTier::Sycl => "sycl",
        };
        eng_tier_str == payload.backend || (payload.backend.starts_with("cpu") && eng_tier_str == "cpu")
    });

    if !backend_installed {
        warn!("请求切换的目标后端未安装: {}", payload.backend);
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "success": false,
                "error": format!("[I18N:ENGINE_BACKEND_NOT_INSTALLED|backend={}]", payload.backend)
            })),
        );
    }

    // 2. 串行化引擎切换并执行 500ms 排空与 prove_reclaim 校验（严禁在写入新配置前强杀或静默吞错）
    let _switch_lock = state.coordinator.engine_switch_lock.lock().await;
    let proc_status = state.coordinator.guard.status().await;
    let was_running = proc_status == crate::engine::ProcessStatus::Running
        || proc_status == crate::engine::ProcessStatus::Starting;
    if was_running {
        debug!("当前引擎服务运行中，执行 500ms 排空与显存回收校验后切换至新后端: {}", payload.backend);
        if let Err(e) = state
            .coordinator
            .prepare_engine_switch(std::time::Duration::from_millis(500))
            .await
        {
            let err_str = e.to_string();
            warn!("切换后端前排空/回收失败: {}", err_str);
            if err_str.contains("ERR_ENGINE_BUSY") {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "success": false,
                        "code": "ERR_ENGINE_BUSY",
                        "error": err_str
                    })),
                );
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "success": false,
                    "error": err_str
                })),
            );
        }
    }

    // 3. 更新首选后端配置并持久化到磁盘
    {
        let mut config = state.coordinator.config.lock().await;
        config.preferred_backend = Some(payload.backend.clone());
        if let Err(e) = config.save_to_disk() {
            warn!("持久化切换引擎配置失败: {}", e);
        }
    }

    // 4. 用户显式切换引擎，重置历史降级记录与合规性缓存
    state.coordinator.scheduler.reset_degradation().await;

    // 5. 若此前服务运行中，则以新后端重启；否则清除缓存待下次启动生效
    let res = if was_running {
        if let Err(e) = state.coordinator.start_service().await {
            let err_msg = format!("[I18N:ENGINE_SWITCH_START_FAILED|detail={}]", e);
            error!("{}", err_msg);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "success": false,
                    "error": err_msg
                })),
            );
        }
        info!("引擎服务热重启成功，已生效后端: {}", payload.backend);
        (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "message": format!("[I18N:ENGINE_SWITCHED_RESTARTED|backend={}]", payload.backend)
            })),
        )
    } else {
        // 未在运行，清除活跃引擎缓存与历史启动失败残态，下次启动时读取最新配置
        *state.coordinator.active_engine.lock().await = None;
        state.coordinator.guard.reset_failed_to_stopped().await;
        info!("首选引擎已切换为: {}（将在启动服务时生效）", payload.backend);
        (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "message": format!("[I18N:ENGINE_SWITCHED_PENDING|backend={}]", payload.backend)
            })),
        )
    };
    state.coordinator.notify_status_changed().await;
    res
}

/// POST /api/engine/delete
/// 删除指定的本地已安装引擎目录（拒绝删除当前正在激活运行的引擎）
async fn delete_engine(
    State(state): State<AppState>,
    Json(payload): Json<DeleteEngineReq>,
) -> impl IntoResponse {
    let backend = payload.backend;
    info!("请求删除计算引擎目录: {}", backend);

    let status = state.coordinator.get_status().await;
    if status.active_backend == backend {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "error": "[I18N:ENGINE_DELETE_ACTIVE_FORBIDDEN]"
            })),
        );
    }

    let installed = state.coordinator.scheduler.scan_installed_engines().await;
    let target_engine = installed.into_iter().find(|eng| {
        let eng_tier_str = match eng.tier {
            crate::hardware::gpu_info::AccelerationTier::Cuda => {
                if eng.dir_name.contains("cuda-13") {
                    "cuda134"
                } else {
                    "cuda"
                }
            }
            crate::hardware::gpu_info::AccelerationTier::Vulkan => "vulkan",
            crate::hardware::gpu_info::AccelerationTier::Cpu => "cpu",
            crate::hardware::gpu_info::AccelerationTier::Metal => "metal",
            crate::hardware::gpu_info::AccelerationTier::Rocm | crate::hardware::gpu_info::AccelerationTier::Hip => "hip",
            crate::hardware::gpu_info::AccelerationTier::Sycl => "sycl",
        };
        eng_tier_str == backend || (backend.starts_with("cpu") && eng_tier_str == "cpu")
    });

    let Some(target) = target_engine else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "success": false,
                "error": format!("[I18N:ENGINE_DIR_NOT_FOUND_FOR_BACKEND|backend={}]", backend)
            })),
        );
    };

    let target_dir = target.binary_path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| {
        let base_engine_dir = crate::resource_scope::user_data_root()
            .map(|root| root.join("engines"))
            .unwrap_or_else(|| PathBuf::from("engines"));
        base_engine_dir.join(&target.dir_name)
    });

    info!("定位到待删除引擎目录: {:?}", target_dir);

    if !target_dir.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "[I18N:ENGINE_DIR_NOT_EXISTS]" })),
        );
    }

    // 安全检查：目录名必须以 llama- 开头，且必须归属于当前隔离环境的 <user_data_root>/engines
    // （杜绝开发态误删生产目录或宿主安装目录内的随包引擎）
    let dir_name = target_dir.file_name().unwrap_or_default().to_string_lossy();
    if !dir_name.to_lowercase().starts_with("llama-")
        || !crate::resource_scope::is_under_user_data_engines(&target_dir)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "success": false, "error": "[I18N:ENGINE_DELETE_NON_LLAMA_FORBIDDEN]" })),
        );
    }

    match std::fs::remove_dir_all(&target_dir) {
        Ok(_) => {
            info!("已成功删除引擎目录: {:?}", target_dir);
            // 重新扫描已安装引擎（绕过 TTL 缓存，否则前端 30s 内仍会看到已删除的引擎）
            let _ = state.coordinator.scheduler.refresh_installed_engines().await;
            (StatusCode::OK, Json(json!({ "success": true })))
        }
        Err(e) => {
            error!("删除引擎目录失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": format!("[I18N:ENGINE_DELETE_FAILED|detail={}]", e) })),
            )
        }
    }
}

/// 硬件最佳计算引擎解析结果（与 GET /api/engine/list 推荐规则单一事实源对齐）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BestEngineResolution {
    pub backend: String,
    pub is_installed: bool,
}

/// 纯函数：根据硬件信息、平台、驱动合规性与已安装状态，计算当前机器的最佳计算引擎及其安装态。
/// 规则与 `engine_list()` 保持完全同源（NVIDIA 按驱动合规优先 CUDA 13.x -> CUDA 12.4 -> Vulkan；
/// AMD 优先 HIP -> Vulkan；Intel 优先 SYCL -> Vulkan；macOS 优先 Metal -> CPU；其余按 GPU/CPU 指令集判定）。
#[allow(clippy::too_many_arguments)]
pub fn resolve_best_engine_for_hardware(
    is_darwin: bool,
    best_tier: &str,
    gpu_name: &str,
    has_avx2: Option<bool>,
    has_avx: Option<bool>,
    cuda13_compliant: bool,
    cuda12_compliant: bool,
    has_metal: bool,
    has_cuda13: bool,
    has_cuda12: bool,
    has_hip: bool,
    has_sycl: bool,
    has_vulkan: bool,
    has_cpu: bool,
    has_compatible_cpu: bool,
) -> BestEngineResolution {
    let gpu_lower = gpu_name.to_lowercase();
    let is_nvidia = best_tier == "cuda" || gpu_lower.contains("nvidia") || gpu_lower.contains("geforce");
    let is_amd = best_tier == "hip" || best_tier == "rocm" || gpu_lower.contains("amd") || gpu_lower.contains("radeon");
    let is_intel = best_tier == "sycl" || gpu_lower.contains("intel") || gpu_lower.contains("arc");

    let cpu_backend = if has_avx2.unwrap_or(false) {
        "cpu"
    } else if has_avx.unwrap_or(false) {
        "cpu-avx"
    } else {
        "cpu-noavx"
    };

    if is_darwin {
        if best_tier == "metal" {
            BestEngineResolution {
                backend: "metal".to_string(),
                is_installed: has_metal,
            }
        } else {
            BestEngineResolution {
                backend: "cpu".to_string(),
                is_installed: has_cpu,
            }
        }
    } else if is_nvidia {
        if cuda13_compliant {
            BestEngineResolution {
                backend: "cuda134".to_string(),
                is_installed: has_cuda13,
            }
        } else if cuda12_compliant {
            BestEngineResolution {
                backend: "cuda".to_string(),
                is_installed: has_cuda12,
            }
        } else {
            BestEngineResolution {
                backend: "vulkan".to_string(),
                is_installed: has_vulkan,
            }
        }
    } else if is_amd {
        if best_tier == "hip" || best_tier == "rocm" {
            BestEngineResolution {
                backend: "hip".to_string(),
                is_installed: has_hip,
            }
        } else {
            BestEngineResolution {
                backend: "vulkan".to_string(),
                is_installed: has_vulkan,
            }
        }
    } else if is_intel {
        if best_tier == "sycl" {
            BestEngineResolution {
                backend: "sycl".to_string(),
                is_installed: has_sycl,
            }
        } else {
            BestEngineResolution {
                backend: "vulkan".to_string(),
                is_installed: has_vulkan,
            }
        }
    } else if !gpu_name.is_empty() {
        BestEngineResolution {
            backend: "vulkan".to_string(),
            is_installed: has_vulkan,
        }
    } else {
        BestEngineResolution {
            backend: cpu_backend.to_string(),
            is_installed: has_compatible_cpu,
        }
    }
}

/// 异步解析当前运行环境的最佳计算引擎及其安装态，并返回同一次采样的快照（消除跨 TTL 双读漂移）
async fn resolve_best_engine_with_snapshot(
    state: &AppState,
) -> (
    BestEngineResolution,
    crate::engine::EngineStatus,
    Vec<crate::engine::scheduler::InstalledEngine>,
) {
    let installed = state.coordinator.scheduler.scan_installed_engines().await;
    let status = state.coordinator.get_status().await;
    let best_tier = status.hardware.best_tier.as_str();
    let gpu_name = status.hardware.gpu_name.as_str();
    let gpu_lower = gpu_name.to_lowercase();
    let is_darwin = cfg!(target_os = "macos") || status.hardware.os_platform.as_deref() == Some("darwin");

    let has_cuda13 = installed.iter().any(|e| {
        e.tier == crate::hardware::gpu_info::AccelerationTier::Cuda && e.dir_name.contains("cuda-13")
    });
    let has_cuda12 = installed.iter().any(|e| {
        e.tier == crate::hardware::gpu_info::AccelerationTier::Cuda && !e.dir_name.contains("cuda-13")
    });
    let has_vulkan = installed
        .iter()
        .any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Vulkan);
    let has_cpu = installed
        .iter()
        .any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Cpu);
    let has_metal = installed
        .iter()
        .any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Metal);
    let has_hip = installed.iter().any(|e| {
        e.tier == crate::hardware::gpu_info::AccelerationTier::Hip
            || e.tier == crate::hardware::gpu_info::AccelerationTier::Rocm
    });
    let has_sycl = installed
        .iter()
        .any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Sycl);

    let has_compatible_cpu = installed.iter().any(|e| {
        if e.tier != crate::hardware::gpu_info::AccelerationTier::Cpu {
            return false;
        }
        crate::engine::scheduler::EngineScheduler::is_cpu_engine_compatible(
            &e.dir_name,
            &crate::hardware::CpuInfo {
                model: "query".to_string(),
                cores: status.hardware.cpu_cores.unwrap_or(4) as u32,
                threads: status.hardware.cpu_threads.unwrap_or(4) as u32,
                speed_mhz: 3000,
                has_avx2: status.hardware.has_avx2.unwrap_or(false),
                has_avx: status.hardware.has_avx.unwrap_or(false),
                has_fma: false,
            },
        )
    });

    let is_nvidia =
        best_tier == "cuda" || gpu_lower.contains("nvidia") || gpu_lower.contains("geforce");
    let (driver_ver, cuda_max_ver) = if is_nvidia {
        crate::hardware::driver_compliance::detect_nvidia_driver_info().await
    } else {
        (None, None)
    };

    let cuda13_compliant = match driver_ver {
        Some(ver) => ver >= 560.0,
        None => match cuda_max_ver {
            Some(cuda_v) => cuda_v >= 12.6,
            None => true,
        },
    };
    let cuda12_compliant = match driver_ver {
        Some(ver) => ver >= 525.0,
        None => true,
    };

    let resolution = resolve_best_engine_for_hardware(
        is_darwin,
        best_tier,
        gpu_name,
        status.hardware.has_avx2,
        status.hardware.has_avx,
        cuda13_compliant,
        cuda12_compliant,
        has_metal,
        has_cuda13,
        has_cuda12,
        has_hip,
        has_sycl,
        has_vulkan,
        has_cpu,
        has_compatible_cpu,
    );
    (resolution, status, installed)
}

/// 异步解析当前运行环境的最佳计算引擎及其安装态
async fn resolve_best_engine_for_state(state: &AppState) -> BestEngineResolution {
    resolve_best_engine_with_snapshot(state).await.0
}

/// 原子查重并注册引擎下载任务（单次加锁消除 Check-then-Act TOCTOU 竞态）。
/// 返回 `(task_id, total_bytes, reused_existing)`。
fn reserve_or_reuse_engine_download_task(
    tasks: &mut HashMap<String, DownloadTask>,
    backend: &str,
) -> (String, u64, bool) {
    let engine_model_id = format!("engine-{}", backend);
    if let Some(existing) = tasks.values().find(|t| {
        t.model_id == engine_model_id
            && (t.status == DownloadStatus::Pending || t.status == DownloadStatus::Downloading)
    }) {
        return (existing.task_id.clone(), existing.total_bytes, true);
    }

    let task_id = new_task_id();
    let target_initial_name = if cfg!(windows) {
        match backend {
            "cuda" | "cuda12" => Some("llama-bin-win-cuda-12.4-x64.zip".to_string()),
            // 仅作为下载任务的首帧占位名：真实文件名由候选链解析后覆盖，勿在此写死某一个小版本。
            "cuda13" | "cuda134" => Some(format!(
                "llama-bin-win-cuda-{}-x64.zip",
                CUDA13_WIN_VERSION_SUFFIXES[0]
            )),
            "vulkan" => Some("llama-bin-win-vulkan-x64.zip".to_string()),
            "vulkan-compat" => Some("llama-bin-win-vulkan-compat-x64.zip".to_string()),
            "rocm" | "hip" => Some("llama-bin-win-rocm-10.0-x64.zip".to_string()),
            "sycl" => Some("llama-bin-win-sycl-x64.zip".to_string()),
            "cpu-avx" => Some("llama-bin-win-cpu-avx-x64.zip".to_string()),
            "cpu-noavx" => Some("llama-bin-win-cpu-noavx-x64.zip".to_string()),
            _ => Some("llama-bin-win-cpu-x64.zip".to_string()),
        }
    } else {
        Some("llama-bin-ubuntu-x64.tar.gz".to_string())
    };

    tasks.insert(
        task_id.clone(),
        DownloadTask {
            task_id: task_id.clone(),
            model_id: engine_model_id,
            source: "github_official_connecting".to_string(),
            status: DownloadStatus::Downloading,
            percent: 0.0,
            received_bytes: 0,
            total_bytes: 0,
            speed_bps: 0.0,
            current_file_name: target_initial_name,
            file_index: 0,
            total_files: 1,
            error: None,
        },
    );

    (task_id, 0, false)
}

/// 内部统一入口：发起 AI 计算引擎下载任务（单次临界区原子幂等去重）
pub(crate) async fn spawn_engine_download_task(
    state: AppState,
    requested_backend: String,
) -> (String, String, u64) {
    let backend = if requested_backend == "auto" {
        resolve_best_engine_for_state(&state).await.backend
    } else {
        let status = state.coordinator.get_status().await;
        correct_cpu_backend(
            &requested_backend,
            status.hardware.has_avx2,
            status.hardware.has_avx,
        )
    };

    // 单次加锁完成查重与插入，彻底消除启动自检与前端并发调用的 TOCTOU 竞态
    let (task_id, total_bytes, reused) = {
        let mut tasks = state.download_tasks.lock().await;
        reserve_or_reuse_engine_download_task(&mut tasks, &backend)
    };

    if reused {
        debug!(
            "引擎 {} 已有进行中的下载任务: {}，直接复用",
            backend, task_id
        );
        return (task_id, backend, total_bytes);
    }

    info!("请求下载 AI 计算引擎: {} 任务ID: {}", backend, task_id);

    let tasks_store = state.download_tasks.clone();
    let task_id_spawn = task_id.clone();
    let backend_spawn = backend.clone();
    let app_state = state.clone();

    tokio::spawn(async move {
        run_engine_download(task_id_spawn, backend_spawn, tasks_store, app_state).await;
    });

    (task_id, backend, total_bytes)
}

/// 双显卡笔记本独显临时离线保护：
/// 当本次启动仅探测到核显或无显卡（如拔电切纯集显/Eco 模式、休眠唤醒 D3Cold），
/// 但本机磁盘已安装更高优先级的独显引擎（例如 CUDA）时，跳过后台自动下载核显/保底引擎，
/// 避免误下 ROCm/HIP 造成「核显下载 + CUDA 首选」状态分裂。
pub(crate) fn should_skip_startup_download_for_dgpu_offline(
    is_integrated: bool,
    gpu_name: &str,
    best_tier: &str,
    target_backend: &str,
    preferred_backend: Option<&str>,
    installed: &[crate::engine::scheduler::InstalledEngine],
) -> bool {
    let detected_is_igpu_or_cpu =
        is_integrated || gpu_name.trim().is_empty() || best_tier.eq_ignore_ascii_case("cpu");
    if !detected_is_igpu_or_cpu {
        return false;
    }

    let target_tier = crate::hardware::gpu_info::AccelerationTier::from_str(target_backend);

    // 1. 用户配置的首选引擎已在磁盘精确安装，且层级高于本次探测到的目标引擎（如 cuda134 > hip/vulkan/cpu）
    if let Some(pref) = preferred_backend {
        if crate::engine::scheduler::is_exact_backend_installed(installed, pref) {
            let pref_tier = crate::hardware::gpu_info::AccelerationTier::from_str(pref);
            if pref_tier.is_higher_than(&target_tier) {
                return true;
            }
        }
    }

    // 2. 即使未显式保存 preferred_backend，只要本机已安装 CUDA 独显引擎且本次降级为核显/CPU，
    //    大概率是双显卡本独显临时离线，绝不静默拉起核显引擎下载
    let has_installed_cuda = installed
        .iter()
        .any(|e| e.tier == crate::hardware::gpu_info::AccelerationTier::Cuda);
    if has_installed_cuda
        && crate::hardware::gpu_info::AccelerationTier::Cuda.is_higher_than(&target_tier)
    {
        return true;
    }

    false
}

/// 引擎启动时主动自检：无论是否下载模型，只要当前硬件的最佳引擎未安装（含上次中途中断），
/// 立即在后台触发最佳引擎下载（底层支持 HTTP Range 断点续传）。
#[cfg_attr(test, allow(dead_code))]
pub(crate) async fn ensure_best_engine_on_startup(state: AppState) -> Option<String> {
    let (resolution, status, installed) = resolve_best_engine_with_snapshot(&state).await;
    if resolution.is_installed {
        // 若配置的首选后端为空或指向未安装的旧引擎，主动对齐到已安装的硬件最佳引擎
        let should_align = {
            let config = state.coordinator.config.lock().await;
            config
                .preferred_backend
                .as_deref()
                .map(|pref| !crate::engine::scheduler::is_exact_backend_installed(&installed, pref))
                .unwrap_or(true)
        };
        if should_align {
            {
                let mut config = state.coordinator.config.lock().await;
                config.preferred_backend = Some(resolution.backend.clone());
                if let Err(e) = config.save_to_disk() {
                    warn!("[启动引擎自检] 持久化首选最佳引擎失败: {}", e);
                }
            }
            state.coordinator.notify_status_changed().await;
            info!(
                "[启动引擎自检] 硬件最佳引擎 {} 已安装，已自动对齐首选引擎",
                resolution.backend
            );
        } else {
            info!(
                "[启动引擎自检] 硬件最佳引擎 {} 已安装，跳过自动下载",
                resolution.backend
            );
        }
        return None;
    }

    let preferred_backend = {
        let config = state.coordinator.config.lock().await;
        config.preferred_backend.clone()
    };
    if should_skip_startup_download_for_dgpu_offline(
        status.hardware.is_integrated,
        &status.hardware.gpu_name,
        &status.hardware.best_tier,
        &resolution.backend,
        preferred_backend.as_deref(),
        &installed,
    ) {
        warn!(
            "[启动引擎自检] 当前仅探测到核显/无独显 (gpu={}, is_integrated={}, best_tier={})，但本机已安装更高优先级独显引擎 (preferred={:?})；疑似双显卡笔记本处于省电/纯集显模式或独显休眠，跳过自动下载 {}",
            status.hardware.gpu_name,
            status.hardware.is_integrated,
            status.hardware.best_tier,
            preferred_backend,
            resolution.backend
        );
        return None;
    }

    info!(
        "[启动引擎自检] 硬件最佳引擎 {} 尚未安装，主动启动后台下载",
        resolution.backend
    );
    let (task_id, _, _) = spawn_engine_download_task(state, resolution.backend).await;
    Some(task_id)
}

/// POST /api/engine/download/start
/// 发起 AI 计算引擎包下载（如 Windows CUDA 12.4 套件）
/// 支持双轨故障转移（GitHub Releases 直连 -> EdgeOne R2 加速）与 HTTP Range 断点续传
async fn start_engine_download(
    State(state): State<AppState>,
    Json(payload): Json<DownloadEngineReq>,
) -> impl IntoResponse {
    let (task_id, _backend, total_bytes) =
        spawn_engine_download_task(state, payload.backend).await;

    Json(json!({
        "taskId": task_id,
        "totalBytes": total_bytes,
        "status": "downloading"
    }))
}

/// 零试探自动后端路由：根据硬件摘要解析最终下载 backend（Package Flavor，PRD Tier 1-6）
/// GPU 层级直接命中官方包；CPU 层级按 AVX2 -> AVX -> noAVX 阶梯唯一映射定制补全包
pub fn resolve_auto_backend(best_tier: &str, has_avx2: Option<bool>, has_avx: Option<bool>) -> String {
    match best_tier {
        "cuda" => "cuda".to_string(),
        "vulkan" => "vulkan".to_string(),
        "hip" | "rocm" => "hip".to_string(),
        "sycl" => "sycl".to_string(),
        "metal" => "metal".to_string(),
        _ => {
            // Tier 4/5/6: 无可用 GPU 时按 CPU 指令集阶梯精准命中补全包
            if has_avx2.unwrap_or(false) {
                "cpu".to_string()
            } else if has_avx.unwrap_or(false) {
                "cpu-avx".to_string()
            } else {
                "cpu-noavx".to_string()
            }
        }
    }
}

/// 显式请求 cpu 后端时的指令集兼容修正：杜绝在无 AVX2 机器上误下官方 AVX2 包导致 0xC000001D
pub fn correct_cpu_backend(backend: &str, has_avx2: Option<bool>, has_avx: Option<bool>) -> String {
    if backend == "cpu" && !has_avx2.unwrap_or(true) {
        if has_avx.unwrap_or(false) {
            "cpu-avx".to_string()
        } else {
            "cpu-noavx".to_string()
        }
    } else {
        backend.to_string()
    }
}

/// 判断已安装引擎目录名是否属于指定的后端架构（用于版本升级淘汰旧目录，杜绝同类遗留与异类误删）
pub fn is_engine_dir_matching_backend(dir_name: &str, backend: &str) -> bool {
    let d_lower = dir_name.to_lowercase();
    if !d_lower.starts_with("llama-") {
        return false;
    }
    match backend {
        "cuda13" | "cuda134" => d_lower.contains("cuda-13"),
        "cuda" | "cuda12" => {
            d_lower.contains("cuda-12") || (d_lower.contains("cuda") && !d_lower.contains("cuda-13"))
        }
        "vulkan" => d_lower.contains("vulkan") && !d_lower.contains("vulkan-compat"),
        "vulkan-compat" => d_lower.contains("vulkan-compat"),
        "rocm" | "hip" => d_lower.contains("rocm") || d_lower.contains("hip"),
        "sycl" => d_lower.contains("sycl"),
        "metal" => d_lower.contains("metal") || d_lower.contains("macos"),
        "cpu-avx" => d_lower.contains("cpu-avx") && !d_lower.contains("cpu-avx2"),
        "cpu-noavx" => d_lower.contains("cpu-noavx"),
        "cpu" | "cpu-avx2" => {
            (d_lower.contains("cpu") || d_lower.contains("ubuntu") || d_lower.contains("win-x64"))
                && !d_lower.contains("cpu-avx")
                && !d_lower.contains("cpu-noavx")
                && !d_lower.contains("cuda")
                && !d_lower.contains("vulkan")
                && !d_lower.contains("rocm")
                && !d_lower.contains("hip")
                && !d_lower.contains("sycl")
                && !d_lower.contains("metal")
        }
        _ => false,
    }
}

/// 针对 Windows 下可能存在的短时文件句柄占用（进程退出延迟），带重试清理旧目录
pub async fn remove_engine_dir_with_retry(dir: &std::path::Path) -> std::io::Result<()> {
    crate::win_proc::atomic_retire_and_remove_dir(dir).await
}

/// 解析指定 backend 在当前平台的推荐文件名
fn resolve_engine_target_package(backend: &str) -> Option<(&'static str, Vec<&'static str>)> {
    let is_win = cfg!(windows);
    let is_linux = cfg!(target_os = "linux");
    let is_darwin = cfg!(target_os = "macos");

    if is_win {
        match backend {
            "cuda" | "cuda12" => Some(("cuda-12.4", vec![
                "llama-*-bin-win-cuda-12.4-x64.zip",
                "cudart-llama-bin-win-cuda-12.4-x64.zip"
            ])),
            // CUDA 13.x 家族：小版本随 Toolkit 升级前进（13.5 → 13.4 → 13.3），
            // 这里的 tier 仅是「包名解析失败」时的兜底目录名，正常路径以实际包名反解为准。
            "cuda13" | "cuda134" => Some(("cuda-13.5", vec![
                "llama-*-bin-win-cuda-13.5-x64.zip",
                "cudart-llama-bin-win-cuda-13.5-x64.zip",
                "llama-*-bin-win-cuda-13.4-x64.zip",
                "cudart-llama-bin-win-cuda-13.4-x64.zip",
                "llama-*-bin-win-cuda-13.3-x64.zip",
                "cudart-llama-bin-win-cuda-13.3-x64.zip"
            ])),
            "vulkan" => Some(("vulkan", vec!["llama-*-bin-win-vulkan-x64.zip"])),
            "vulkan-compat" => Some(("vulkan-compat", vec!["llama-*-bin-win-vulkan-compat-x64.zip"])),
            "rocm" | "hip" => Some(("rocm", vec!["llama-*-bin-win-rocm-*-x64.zip"])),
            "sycl" => Some(("sycl", vec!["llama-*-bin-win-sycl-x64.zip"])),
            "cpu" | "cpu-avx2" => Some(("cpu", vec!["llama-*-bin-win-cpu-x64.zip", "llama-*-bin-win-x64.zip", "llama-*-bin-win-avx2-x64.zip"])),
            "cpu-avx" => Some(("cpu-avx", vec!["llama-*-bin-win-cpu-avx-x64.zip"])),
            "cpu-noavx" => Some(("cpu-noavx", vec!["llama-*-bin-win-cpu-noavx-x64.zip"])),
            _ => None,
        }
    } else if is_linux {
        match backend {
            "vulkan" => Some(("vulkan", vec!["llama-*-bin-ubuntu-vulkan-x64.tar.gz"])),
            "rocm" | "hip" => Some(("rocm", vec!["llama-*-bin-ubuntu-rocm-*-x64.tar.gz"])),
            "cpu" => Some(("cpu", vec!["llama-*-bin-ubuntu-x64.tar.gz"])),
            _ => None,
        }
    } else if is_darwin {
        match backend {
            "metal" => Some(("metal", vec!["llama-*-bin-macos-arm64.tar.gz", "llama-*-bin-macos-x64.tar.gz"])),
            "cpu" => Some(("cpu", vec!["llama-*-bin-macos-arm64.tar.gz", "llama-*-bin-macos-x64.tar.gz"])),
            _ => None,
        }
    } else {
        None
    }
}

/// 候选下载项定义
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineDownloadCandidate {
    pub version: String,
    pub filename: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ManifestPackageInfo {
    pub file: Option<String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ManifestVersionInfo {
    #[serde(default)]
    pub packages: HashMap<String, ManifestPackageInfo>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RemoteManifest {
    #[serde(rename = "latestVersion")]
    pub latest_version: Option<String>,
    #[serde(rename = "previousVersion")]
    pub previous_version: Option<String>,
    #[serde(default)]
    pub versions: HashMap<String, ManifestVersionInfo>,
}

/// 内存缓存 manifest.json 结果（TTL 5分钟）
static MANIFEST_CACHE: Mutex<Option<(RemoteManifest, std::time::Instant)>> = Mutex::const_new(None);

/// 获取 manifest.json，优先使用内存缓存
pub async fn get_cached_manifest() -> Option<RemoteManifest> {
    {
        let guard = MANIFEST_CACHE.lock().await;
        if let Some((manifest, instant)) = guard.as_ref() {
            if instant.elapsed() < std::time::Duration::from_secs(300) {
                return Some(manifest.clone());
            }
        }
    }

    if let Some(manifest) = fetch_latest_manifest().await {
        let mut guard = MANIFEST_CACHE.lock().await;
        *guard = Some((manifest.clone(), std::time::Instant::now()));
        return Some(manifest);
    }

    let guard = MANIFEST_CACHE.lock().await;
    guard.as_ref().map(|(m, _)| m.clone())
}

/// Windows CUDA 13 官方包小版本候选链（新 → 旧）
///
/// llama.cpp 只对 Windows 产出 CUDA 12.x 与 13.x 两档，而 13.x 的具体小版本会随 CUDA Toolkit
/// 升级前进（13.3 → 13.4 → 13.5）。下载候选必须沿这条链依次尝试，禁止再把单一小版本
/// （如 13.4）写死在下载/清单逻辑里，否则官方一升级就整档失效。
pub const CUDA13_WIN_VERSION_SUFFIXES: &[&str] = &["13.5", "13.4", "13.3"];

/// Windows CUDA 12 官方包小版本（官方长期稳定在 12.4）
pub const CUDA12_WIN_VERSION_SUFFIX: &str = "12.4";

/// 按清单键查找包：精确键优先；`allow_family` 为真时再按「家族前缀」回落。
///
/// 镜像清单既可能用统一家族键登记（`cuda13` / `cudart-cuda13`），也可能用具体小版本键登记
/// （`cuda134` / `cuda135`），读侧必须同时兼容；同族多键时取字典序最大者（13.5 > 13.4 > 13.3）。
fn find_manifest_package<'a>(
    packages: &'a HashMap<String, ManifestPackageInfo>,
    key: &str,
    allow_family: bool,
) -> Option<&'a ManifestPackageInfo> {
    if let Some(pkg) = packages.get(key) {
        return Some(pkg);
    }
    if !allow_family {
        return None;
    }
    packages
        .iter()
        .filter(|(k, _)| k.starts_with(key))
        .max_by(|a, b| a.0.cmp(b.0))
        .map(|(_, v)| v)
}

/// 根据 backend 与 manifest 计算精确的文件大小（MB，保留 1 位小数）
///
/// 返回值语义严格：清单缺失、版本缺失或对应包未登记时一律返回 `None`（前端展示「-」）。
/// 严禁再用硬编码常量（150.2 / 254.7 等）兜底——那会把「清单没这个包」的真实故障
/// 伪装成一个看似精确的体积，并让两个后端的体积对比彻底失真。
pub fn resolve_package_size_mb(manifest: Option<&RemoteManifest>, backend: &str) -> Option<f64> {
    let manifest = manifest?;
    let ver = manifest.latest_version.as_deref()?;
    let ver_info = manifest.versions.get(ver)?;

    // 返回 (清单键, 是否允许按家族前缀回落)
    let (key, allow_family) = match backend {
        "cuda134" | "cuda13" => ("cuda13", true),
        "cuda" | "cuda12" | "cuda124" => ("cuda12", true),
        "vulkan" => ("vulkan", false),
        "vulkan-compat" => ("vulkan-compat", false),
        "rocm" | "hip" => ("rocm", false),
        "sycl" => ("sycl", false),
        "metal" => (
            if cfg!(target_arch = "aarch64") { "metal-arm64" } else { "metal-x64" },
            false,
        ),
        "cpu-avx" => ("cpu-avx", false),
        "cpu-noavx" => ("cpu-noavx", false),
        "cpu" | "cpu-avx2" => ("cpu", false),
        _ => (backend, false),
    };

    let pkg = find_manifest_package(&ver_info.packages, key, allow_family)?;
    let mut total_bytes = pkg.size?;

    // Windows 下 CUDA 引擎包含配套的 cudart 运行库包，合并计算精确总大小
    if cfg!(windows) {
        let cudart_key = match key {
            "cuda13" => Some("cudart-cuda13"),
            "cuda12" => Some("cudart-cuda12"),
            _ => None,
        };
        if let Some(cudart_key) = cudart_key {
            if let Some(cudart_pkg) = find_manifest_package(&ver_info.packages, cudart_key, true) {
                if let Some(cb) = cudart_pkg.size {
                    total_bytes += cb;
                }
            }
        }
    }

    let mb = (total_bytes as f64) / (1024.0 * 1024.0);
    Some((mb * 10.0).round() / 10.0)
}

/// 构造候选下载源列表（严格遵循：GitHub 优先，国内 EdgeOne R2 故障转移降级）
pub fn build_candidate_urls(version: &str, filename: &str) -> Vec<(&'static str, String)> {
    let is_compat_flavor = filename.contains("cpu-avx") || filename.contains("cpu-noavx") || filename.contains("vulkan-compat");
    if is_compat_flavor {
        vec![
            (
                "github_compat",
                format!("https://github.com/Leonard-Li777/firefly-ai-engine/releases/download/llama-compat-{}/{}", version, filename)
            ),
            (
                "r2_cn_mirror",
                format!("https://download.iocn.cn/llama-cpp/{}/{}", version, filename)
            ),
        ]
    } else {
        vec![
            (
                "github_official",
                format!("https://github.com/ggml-org/llama.cpp/releases/download/{}/{}", version, filename)
            ),
            (
                "r2_cn_mirror",
                format!("https://download.iocn.cn/llama-cpp/{}/{}", version, filename)
            ),
        ]
    }
}

/// 尝试从 EdgeOne R2 加速节点拉取最新 manifest.json（带时间戳参数穿透缓存）
pub async fn fetch_latest_manifest() -> Option<RemoteManifest> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let url = format!("https://download.iocn.cn/llama-cpp/manifest.json?t={}", now);
    let client = shared_http_client();

    match client
        .get(&url)
        .header("User-Agent", "firefly-ai-engine")
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            resp.json::<RemoteManifest>().await.ok()
        }
        Err(e) => {
            maybe_rebuild_shared_http_client(&e);
            None
        }
        _ => None,
    }
}

/// 动态生成候选版本下载文件列表
pub fn resolve_download_candidates(backend: &str, versions: &[String]) -> Vec<EngineDownloadCandidate> {
    let mut candidates = Vec::new();
    let is_win = cfg!(windows);
    let is_darwin = cfg!(target_os = "macos");

    for ver in versions {
        if is_win {
            let filenames: Vec<String> = match backend {
                // CUDA 13.x 小版本随 Toolkit 升级前进，沿候选链（13.5 → 13.4 → 13.3）依次尝试
                "cuda13" | "cuda134" => CUDA13_WIN_VERSION_SUFFIXES
                    .iter()
                    .map(|suffix| format!("llama-{}-bin-win-cuda-{}-x64.zip", ver, suffix))
                    .collect(),
                "cuda" | "cuda12" => vec![format!(
                    "llama-{}-bin-win-cuda-{}-x64.zip",
                    ver, CUDA12_WIN_VERSION_SUFFIX
                )],
                "vulkan" => vec![format!("llama-{}-bin-win-vulkan-x64.zip", ver)],
                "vulkan-compat" => vec![format!("llama-{}-bin-win-vulkan-compat-x64.zip", ver)],
                "rocm" | "hip" => vec![format!("llama-{}-bin-win-rocm-10.0-x64.zip", ver)],
                "sycl" => vec![format!("llama-{}-bin-win-sycl-x64.zip", ver)],
                "cpu-avx" => vec![format!("llama-{}-bin-win-cpu-avx-x64.zip", ver)],
                "cpu-noavx" => vec![format!("llama-{}-bin-win-cpu-noavx-x64.zip", ver)],
                _ => vec![format!("llama-{}-bin-win-cpu-x64.zip", ver)],
            };
            for filename in filenames {
                candidates.push(EngineDownloadCandidate {
                    version: ver.clone(),
                    filename,
                });
            }
        } else if is_darwin {
            if cfg!(target_arch = "aarch64") {
                candidates.push(EngineDownloadCandidate {
                    version: ver.clone(),
                    filename: format!("llama-{}-bin-macos-arm64.tar.gz", ver),
                });
                candidates.push(EngineDownloadCandidate {
                    version: ver.clone(),
                    filename: format!("llama-{}-bin-macos-x64.tar.gz", ver),
                });
            } else {
                // Intel Mac 无法运行 arm64 二进制，仅拉取 x64 包
                candidates.push(EngineDownloadCandidate {
                    version: ver.clone(),
                    filename: format!("llama-{}-bin-macos-x64.tar.gz", ver),
                });
            }
        } else {
            let filename = match backend {
                "vulkan" => format!("llama-{}-bin-ubuntu-vulkan-x64.tar.gz", ver),
                _ => format!("llama-{}-bin-ubuntu-x64.tar.gz", ver),
            };
            candidates.push(EngineDownloadCandidate {
                version: ver.clone(),
                filename,
            });
        }
    }

    candidates
}

/// 从官方主包文件名反解 CUDA 小版本（`llama-b12345-bin-win-cuda-13.5-x64.zip` → `13.5`）
pub fn extract_win_cuda_version(filename: &str) -> Option<String> {
    let pos = filename.find("cuda-")?;
    let rest = &filename[pos + "cuda-".len()..];
    let version: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let version = version.trim_end_matches('.').to_string();
    if version.is_empty() {
        None
    } else {
        Some(version)
    }
}

/// 生成 CUDA 配套 cudart 运行时包的候选链：同小版本优先，其次按同族候选链降级。
///
/// 之前这里按 `cuda-13.4` / `cuda-13.3` 两个字符串分支硬判断，官方一旦出 13.5 就直接
/// 落到 12.4 的 cudart 分支（下载错版本运行库），必须改为从实际主包名反解小版本。
pub fn resolve_cudart_candidates(version: &str, main_filename: &str) -> Vec<EngineDownloadCandidate> {
    let main_cuda_version = extract_win_cuda_version(main_filename);
    let is_cuda13 = main_cuda_version
        .as_deref()
        .map(|v| v.starts_with("13."))
        .unwrap_or(false);

    let mut suffixes: Vec<String> = Vec::new();
    if let Some(v) = main_cuda_version.clone() {
        suffixes.push(v);
    }
    if is_cuda13 {
        for suffix in CUDA13_WIN_VERSION_SUFFIXES {
            if !suffixes.iter().any(|s| s == suffix) {
                suffixes.push((*suffix).to_string());
            }
        }
    } else if !suffixes.iter().any(|s| s == CUDA12_WIN_VERSION_SUFFIX) {
        suffixes.push(CUDA12_WIN_VERSION_SUFFIX.to_string());
    }

    suffixes
        .into_iter()
        .map(|suffix| EngineDownloadCandidate {
            version: version.to_string(),
            filename: format!("cudart-llama-bin-win-cuda-{}-x64.zip", suffix),
        })
        .collect()
}

/// 从官方包文件名解析 Windows 引擎目录的 tier 片段
/// （`llama-b12345-bin-win-cuda-13.5-x64.zip` → `cuda-13.5`），解析失败返回 `None`。
pub fn resolve_win_tier_from_filename(filename: &str) -> Option<String> {
    let tail = filename.split_once("-bin-win-")?.1;
    let tail = tail
        .strip_suffix(".zip")
        .or_else(|| tail.strip_suffix(".tar.gz"))?;
    let tier = tail.strip_suffix("-x64")?;
    if tier.is_empty() {
        None
    } else {
        Some(tier.to_string())
    }
}

/// 分块下载元数据（伴随 .part.meta.json）
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadBlockMeta {
    pub version: u32,
    pub total_bytes: u64,
    pub block_size: u64,
    pub total_blocks: usize,
    pub completed_blocks: Vec<usize>,
}

/// 解析 HTTP 响应头 Content-Range 中的总字节数 (例如 "bytes 0-0/12345678" -> 12345678)
pub fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let parts: Vec<&str> = header_val.split('/').collect();
    if parts.len() == 2 {
        parts[1].trim().parse::<u64>().ok()
    } else {
        None
    }
}

/// 4MiB 固定分块网格与 6 线程并发控制常量
const ENGINE_DOWNLOAD_BLOCK_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB
const ENGINE_DOWNLOAD_CONCURRENCY: usize = 6;
const ENGINE_DOWNLOAD_MAX_RETRIES: usize = 3;
/// 连续分块重试耗尽达到该阈值时立即中止当前慢源，保留已落盘分块并快速切源续传
const ENGINE_DOWNLOAD_FAILOVER_THRESHOLD: usize = 3;
/// 单源累计分块重试耗尽上限，防止偶发成功重置连续计数导致在劣质慢源上无限滞留
const ENGINE_DOWNLOAD_TOTAL_FAILURE_THRESHOLD: usize = 5;
/// 单次分块读取超时（秒），防止慢源/僵死连接无限卡死
const ENGINE_DOWNLOAD_READ_TIMEOUT_SECS: u64 = 20;
/// 单个 4MiB 分块墙钟超时（秒），捕获 5-30 KB/s 慢速滴流（每次 read 未超时但整体极慢）
const ENGINE_DOWNLOAD_BLOCK_TIMEOUT_SECS: u64 = 60;

/// 引擎多包串行下载时的单调进度窗口（如 Windows CUDA 主包 0..38%，cudart 运行库 38..96%）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgressWindow {
    pub start_pct: f64,
    pub span_pct: f64,
}

impl ProgressWindow {
    pub const FULL: Self = Self {
        start_pct: 0.0,
        span_pct: 100.0,
    };

    /// 将当前文件的 0..=100 百分比映射到全局单调进度（保留 1 位小数，NaN/无穷大安全回退）
    pub fn map_percent(&self, file_pct: f64) -> f64 {
        let safe_file_pct = if file_pct.is_finite() {
            file_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let mapped = (self.start_pct + (safe_file_pct / 100.0) * self.span_pct).clamp(0.0, 100.0);
        (mapped * 10.0).round() / 10.0
    }
}

/// 若上一包已通过某镜像源成功下载，将该健康源置顶（其余源保持原有优先级顺序），
/// 避免 Windows CUDA 第二包（cudart）重新撞上已失败的慢源。
pub fn reorder_candidate_urls_with_preferred_source(
    mut urls: Vec<(&'static str, String)>,
    preferred_source: Option<&str>,
) -> Vec<(&'static str, String)> {
    if let Some(pref) = preferred_source {
        if let Some(pos) = urls.iter().position(|(name, _)| *name == pref) {
            if pos > 0 {
                let item = urls.remove(pos);
                urls.insert(0, item);
            }
        }
    }
    urls
}

/// 单流顺序追加下载（作为不支持 Range 或小文件的保底降级逻辑）
async fn download_single_stream(
    resp: reqwest::Response,
    part_path: &std::path::Path,
    total_bytes: u64,
    is_partial: bool,
    existing_len: u64,
    task_id: &str,
    tasks: &DownloadTaskStore,
    progress_window: ProgressWindow,
) -> Result<bool, String> {
    use tokio::io::AsyncWriteExt;
    use futures::StreamExt;

    let mut file = match tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(is_partial)
        .truncate(!is_partial)
        .open(part_path)
        .await
    {
        Ok(f) => f,
        Err(e) => return Err(format!("open single-stream file failed: {}", e)),
    };

    let mut stream = resp.bytes_stream();
    let mut received = if is_partial { existing_len } else { 0 };
    let mut last_instant = std::time::Instant::now();
    let mut speed_prev_bytes = received;

    while let Some(chunk_result) = stream.next().await {
        {
            let lock = tasks.lock().await;
            if let Some(task) = lock.get(task_id) {
                if task.status == DownloadStatus::Canceled {
                    return Err("[I18N:DOWNLOAD_CANCELED]".to_string());
                }
            }
        }

        match chunk_result {
            Ok(bytes) => {
                if let Err(e) = file.write_all(&bytes).await {
                    return Err(format!("write to disk failed: {}", e));
                }
                received += bytes.len() as u64;

                let elapsed = last_instant.elapsed().as_secs_f64();
                if elapsed >= 0.5 {
                    let instant_speed = (received.saturating_sub(speed_prev_bytes)) as f64 / elapsed;
                    let pct = if total_bytes > 0 {
                        (received as f64 / total_bytes as f64 * 100.0).min(100.0)
                    } else {
                        0.0
                    };

                    let mut lock = tasks.lock().await;
                    if let Some(task) = lock.get_mut(task_id) {
                        task.received_bytes = received;
                        task.percent = progress_window.map_percent(pct);
                        task.speed_bps = instant_speed;
                    }

                    speed_prev_bytes = received;
                    last_instant = std::time::Instant::now();
                }
            }
            Err(e) => {
                return Err(format!("single-stream transfer interrupted: {}", e));
            }
        }
    }

    let _ = file.flush().await;
    Ok(true)
}

/// 执行 4MiB 网格多线程并发断点续传下载
async fn download_concurrent_blocks(
    client: &reqwest::Client,
    url: &str,
    total_bytes: u64,
    part_path: &std::path::Path,
    meta_path: &std::path::Path,
    task_id: &str,
    tasks: &DownloadTaskStore,
    progress_window: ProgressWindow,
) -> Result<bool, String> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let total_blocks = ((total_bytes + ENGINE_DOWNLOAD_BLOCK_SIZE - 1) / ENGINE_DOWNLOAD_BLOCK_SIZE) as usize;

    // 1. 尝试从 meta_path 恢复已有分块状态
    let mut completed_blocks: std::collections::HashSet<usize> = std::collections::HashSet::new();
    if meta_path.exists() {
        if let Ok(content) = tokio::fs::read_to_string(meta_path).await {
            if let Ok(meta) = serde_json::from_str::<DownloadBlockMeta>(&content) {
                if meta.total_bytes == total_bytes && meta.block_size == ENGINE_DOWNLOAD_BLOCK_SIZE && meta.total_blocks == total_blocks {
                    completed_blocks = meta.completed_blocks.into_iter().collect();
                    debug!("[引擎下载] 命中断点续传元数据: 已完成 {}/{} 块", completed_blocks.len(), total_blocks);
                }
            }
        }
    }

    // 计算已完成分块的总字节数
    let mut initial_received = 0u64;
    for &idx in &completed_blocks {
        let start = idx as u64 * ENGINE_DOWNLOAD_BLOCK_SIZE;
        let end = std::cmp::min(start + ENGINE_DOWNLOAD_BLOCK_SIZE, total_bytes);
        initial_received += end.saturating_sub(start);
    }

    // 初始化任务状态上的进度与已接收字节
    {
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(task_id) {
            task.total_bytes = total_bytes;
            task.received_bytes = initial_received;
            let file_pct = if total_bytes > 0 {
                (initial_received as f64 / total_bytes as f64 * 100.0).min(100.0)
            } else {
                0.0
            };
            task.percent = progress_window.map_percent(file_pct);
        }
    }

    if completed_blocks.len() == total_blocks {
        debug!("[引擎下载] 所有 {} 块分片均已完成，跳过网络下载直接就绪", total_blocks);
        return Ok(true);
    }

    // 打开或创建 part 文件，并预分配文件大小
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(part_path)
        .await
        .map_err(|e| format!("open temp block file failed: {}", e))?;

    if let Err(e) = file.set_len(total_bytes).await {
        warn!("[引擎下载] 预分配分块文件大小失败 (将按需写入扩展): {}", e);
    }

    let shared_file = Arc::new(Mutex::new(file));
    let pending_blocks: std::collections::VecDeque<usize> = (0..total_blocks)
        .filter(|i| !completed_blocks.contains(i))
        .collect();

    let shared_queue = Arc::new(Mutex::new(pending_blocks));
    let shared_completed = Arc::new(Mutex::new(completed_blocks));
    let received_counter = Arc::new(std::sync::atomic::AtomicU64::new(initial_received));
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let consecutive_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let total_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // 启动独立定时器上报进度和速率
    let progress_counter = received_counter.clone();
    let progress_cancel = cancel_flag.clone();
    let progress_tasks = tasks.clone();
    let progress_task_id = task_id.to_string();

    let progress_handle = tokio::spawn(async move {
        let mut last_instant = std::time::Instant::now();
        let mut speed_prev_bytes = progress_counter.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if progress_cancel.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }

            let cur_received = progress_counter.load(std::sync::atomic::Ordering::Relaxed);
            let elapsed = last_instant.elapsed().as_secs_f64();
            if elapsed >= 0.4 {
                let instant_speed = (cur_received.saturating_sub(speed_prev_bytes)) as f64 / elapsed;
                let pct = if total_bytes > 0 {
                    (cur_received as f64 / total_bytes as f64 * 100.0).min(100.0)
                } else {
                    0.0
                };

                let mut lock = progress_tasks.lock().await;
                if let Some(task) = lock.get_mut(&progress_task_id) {
                    if task.status == DownloadStatus::Canceled {
                        progress_cancel.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                    task.received_bytes = cur_received;
                    task.percent = progress_window.map_percent(pct);
                    task.speed_bps = instant_speed;
                }

                speed_prev_bytes = cur_received;
                last_instant = std::time::Instant::now();
            }
        }
    });

    // 启动多 worker 并发拉取分块
    let mut worker_handles = Vec::new();
    let worker_count = ENGINE_DOWNLOAD_CONCURRENCY.min(total_blocks);

    for worker_idx in 0..worker_count {
        let w_client = client.clone();
        let w_url = url.to_string();
        let w_queue = shared_queue.clone();
        let w_completed = shared_completed.clone();
        let w_file = shared_file.clone();
        let w_counter = received_counter.clone();
        let w_cancel = cancel_flag.clone();
        let w_consecutive_failures = consecutive_failures.clone();
        let w_total_failures = total_failures.clone();
        let w_meta_path = meta_path.to_path_buf();

        let handle = tokio::spawn(async move {
            loop {
                if w_cancel.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }

                let block_idx = {
                    let mut q = w_queue.lock().await;
                    q.pop_front()
                };

                let block_idx = match block_idx {
                    Some(idx) => idx,
                    None => break,
                };

                let start = block_idx as u64 * ENGINE_DOWNLOAD_BLOCK_SIZE;
                let end = std::cmp::min(start + ENGINE_DOWNLOAD_BLOCK_SIZE - 1, total_bytes - 1);
                let expected_len = (end - start + 1) as usize;

                let mut success = false;
                for attempt in 1..=ENGINE_DOWNLOAD_MAX_RETRIES {
                    if w_cancel.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }

                    let req = w_client
                        .get(&w_url)
                        .header(reqwest::header::USER_AGENT, "firefly-ai-engine")
                        .header(reqwest::header::RANGE, format!("bytes={}-{}", start, end));

                    match req.send().await {
                        Ok(resp) if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT || resp.status() == reqwest::StatusCode::OK => {
                            let mut block_data = Vec::with_capacity(expected_len);
                            let mut stream = resp.bytes_stream();
                            use futures::StreamExt;
                            let mut stream_failed = false;
                            let mut chunk_loaded = 0u64;

                            let read_res = tokio::time::timeout(
                                std::time::Duration::from_secs(ENGINE_DOWNLOAD_BLOCK_TIMEOUT_SECS),
                                async {
                                    while let Some(chunk_res) = stream.next().await {
                                        if w_cancel.load(std::sync::atomic::Ordering::Acquire) {
                                            stream_failed = true;
                                            break;
                                        }
                                        match chunk_res {
                                            Ok(chunk) => {
                                                chunk_loaded += chunk.len() as u64;
                                                w_counter.fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
                                                block_data.extend_from_slice(&chunk);
                                            }
                                            Err(e) => {
                                                warn!("[Worker-{}] 分块 {} 读取流出错: {}", worker_idx, block_idx, e);
                                                stream_failed = true;
                                                break;
                                            }
                                        }
                                    }
                                },
                            )
                            .await;

                            if read_res.is_err() {
                                warn!(
                                    "[Worker-{}] 分块 {} 超过 {}s 墙钟超时（慢速滴流），中止本次尝试",
                                    worker_idx, block_idx, ENGINE_DOWNLOAD_BLOCK_TIMEOUT_SECS
                                );
                                stream_failed = true;
                            }

                            if !stream_failed && block_data.len() == expected_len {
                                let mut f = w_file.lock().await;
                                if let Err(e) = f.seek(std::io::SeekFrom::Start(start)).await {
                                    warn!("[Worker-{}] 分块 {} seek 失败: {}", worker_idx, block_idx, e);
                                    w_counter.fetch_sub(chunk_loaded, std::sync::atomic::Ordering::Relaxed);
                                    break;
                                }
                                if let Err(e) = f.write_all(&block_data).await {
                                    warn!("[Worker-{}] 分块 {} 写入失败: {}", worker_idx, block_idx, e);
                                    w_counter.fetch_sub(chunk_loaded, std::sync::atomic::Ordering::Relaxed);
                                    break;
                                }

                                {
                                    let mut comp = w_completed.lock().await;
                                    comp.insert(block_idx);
                                    let meta = DownloadBlockMeta {
                                        version: 1,
                                        total_bytes,
                                        block_size: ENGINE_DOWNLOAD_BLOCK_SIZE,
                                        total_blocks,
                                        completed_blocks: comp.iter().copied().collect(),
                                    };
                                    if let Ok(meta_json) = serde_json::to_string(&meta) {
                                        let _ = tokio::fs::write(&w_meta_path, meta_json).await;
                                    }
                                }

                                w_consecutive_failures.store(0, std::sync::atomic::Ordering::Release);
                                success = true;
                                break;
                            } else {
                                // 本次读取失败，扣回已统计的未完成字节数并重试
                                w_counter.fetch_sub(chunk_loaded, std::sync::atomic::Ordering::Relaxed);
                                warn!("[Worker-{}] 分块 {} 长度不符合预期 (收到 {}/期望 {})，第 {}/{} 次重试",
                                    worker_idx, block_idx, block_data.len(), expected_len, attempt, ENGINE_DOWNLOAD_MAX_RETRIES);
                            }
                        }
                        Ok(resp) => {
                            warn!("[Worker-{}] 分块 {} 请求返回异常状态码: HTTP {}，第 {}/{} 次重试",
                                worker_idx, block_idx, resp.status(), attempt, ENGINE_DOWNLOAD_MAX_RETRIES);
                        }
                        Err(e) => {
                            warn!("[Worker-{}] 分块 {} 网络请求失败: {}，第 {}/{} 次重试",
                                worker_idx, block_idx, e, attempt, ENGINE_DOWNLOAD_MAX_RETRIES);
                        }
                    }

                    tokio::time::sleep(std::time::Duration::from_millis(200 * attempt as u64)).await;
                }

                if !success && !w_cancel.load(std::sync::atomic::Ordering::Acquire) {
                    warn!("[Worker-{}] 分块 {} 重试超限，重新压回队列尾部", worker_idx, block_idx);
                    {
                        let mut q = w_queue.lock().await;
                        q.push_back(block_idx);
                    }
                    let fails = w_consecutive_failures.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                    let total_fails = w_total_failures.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                    if fails >= ENGINE_DOWNLOAD_FAILOVER_THRESHOLD
                        || total_fails >= ENGINE_DOWNLOAD_TOTAL_FAILURE_THRESHOLD
                    {
                        warn!(
                            "[引擎下载] 当前源分块重试超限（连续 {} 次 / 累计 {} 次），立即中止慢源并触发故障转移续传",
                            fails, total_fails
                        );
                        w_cancel.store(true, std::sync::atomic::Ordering::Release);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    break;
                }
            }
        });

        worker_handles.push(handle);
    }

    for h in worker_handles {
        let _ = h.await;
    }

    cancel_flag.store(true, std::sync::atomic::Ordering::Release);
    progress_handle.abort();

    {
        let lock = tasks.lock().await;
        if let Some(task) = lock.get(task_id) {
            if task.status == DownloadStatus::Canceled {
                return Err("[I18N:DOWNLOAD_CANCELED]".to_string());
            }
        }
    }

    {
        let mut f = shared_file.lock().await;
        let _ = f.flush().await;
    }

    let comp = shared_completed.lock().await;
    if comp.len() == total_blocks {
        debug!("[引擎下载] 并发分块下载成功完成: 全部 {}/{} 块已安全落盘", comp.len(), total_blocks);
        let _ = tokio::fs::remove_file(meta_path).await;
        Ok(true)
    } else {
        warn!("[引擎下载] 并发分块未完全成功: 已完成 {}/{} 块，将故障转移切换下一源", comp.len(), total_blocks);
        Ok(false)
    }
}

/// 执行带有并发断点续传的引擎包下载（支持多候选包匹配、健康源亲和与双轨故障转移：GitHub -> EdgeOne R2）
async fn download_engine_with_resume_and_failover(
    task_id: &str,
    candidates: &[EngineDownloadCandidate],
    base_engine_dir: &std::path::Path,
    tasks: &DownloadTaskStore,
    preferred_source: Option<&str>,
    progress_window: ProgressWindow,
) -> Result<(PathBuf, String, String, &'static str), String> {
    let mut client = shared_http_client();

    let mut attempt_logs = Vec::new();

    for candidate in candidates {
        let version = &candidate.version;
        let filename = &candidate.filename;
        let dest_path = base_engine_dir.join(filename);
        let part_path = dest_path.with_extension(format!("{}.part", dest_path.extension().and_then(|s| s.to_str()).unwrap_or("zip")));
        let meta_path = part_path.with_extension("part.meta.json");

        if let Some(parent) = dest_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        // 双轨候选源：默认 GitHub 优先，遇超时或网络阻断自动降级 EdgeOne R2；若前序包已锁定健康源则优先沿用
        let candidate_urls = reorder_candidate_urls_with_preferred_source(
            build_candidate_urls(version, filename),
            preferred_source,
        );

        for (source_name, url) in candidate_urls {
            debug!("[引擎下载] 尝试数据源: {} [{}/{}] URL: {}", source_name, version, filename, url);

            // 更新任务当前正在尝试的文件与通道
            {
                let mut lock = tasks.lock().await;
                if let Some(task) = lock.get_mut(task_id) {
                    if task.status == DownloadStatus::Canceled {
                        return Err("[I18N:DOWNLOAD_CANCELED]".to_string());
                    }
                    task.source = format!("{}_connecting", source_name);
                    task.current_file_name = Some(filename.clone());
                }
            }

            // 发起轻量 Range 探测获取 total_bytes 与服务端 Range 支持能力
            let probe_req = client.get(&url)
                .header(reqwest::header::USER_AGENT, "firefly-ai-engine")
                .header(reqwest::header::RANGE, "bytes=0-0");

            let probe_resp = match probe_req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if maybe_rebuild_shared_http_client(&e) {
                        client = shared_http_client();
                    }
                    let err_msg = format!("connect {} failed: {}", source_name, e);
                    warn!("[引擎下载] {}，准备切换下一个源...", err_msg);
                    attempt_logs.push(format!("{}[{}: {}]", source_name, filename, err_msg));
                    continue;
                }
            };

            let probe_status = probe_resp.status();
            let is_partial = probe_status == reqwest::StatusCode::PARTIAL_CONTENT;
            let is_ok = probe_status == reqwest::StatusCode::OK;

            if !is_partial && !is_ok {
                let err_msg = format!("source {} probe returned status: {}", source_name, probe_status);
                warn!("[引擎下载] {}，准备切换下一个源...", err_msg);
                attempt_logs.push(format!("{}[{}: HTTP {}]", source_name, filename, probe_status.as_u16()));
                continue;
            }

            // 解析资源真实总字节数
            let total_bytes = if is_partial {
                if let Some(cr) = probe_resp.headers().get(reqwest::header::CONTENT_RANGE) {
                    if let Ok(cr_str) = cr.to_str() {
                        parse_content_range_total(cr_str).unwrap_or(0)
                    } else {
                        0
                    }
                } else {
                    probe_resp.content_length().unwrap_or(0)
                }
            } else {
                probe_resp.content_length().unwrap_or(0)
            };

            // 更新任务基础元数据
            {
                let mut lock = tasks.lock().await;
                if let Some(task) = lock.get_mut(task_id) {
                    task.status = DownloadStatus::Downloading;
                    task.source = source_name.to_string();
                    task.current_file_name = Some(filename.clone());
                    task.total_bytes = total_bytes;
                }
            }

            // 策略选择：支持 Range 且体积 ≥ 4MiB 时启用 6 线程并发网格分块断点续传
            let use_concurrent = is_partial && total_bytes >= ENGINE_DOWNLOAD_BLOCK_SIZE;

            let download_success = if use_concurrent {
                debug!("[引擎下载] 启用固定 4MiB 块网格 6 线程并发断点续传下载器 (源: {}, 期望: {} 字节)", source_name, total_bytes);
                // 释放探测连接
                drop(probe_resp);
                match download_concurrent_blocks(
                    &client,
                    &url,
                    total_bytes,
                    &part_path,
                    &meta_path,
                    task_id,
                    tasks,
                    progress_window,
                ).await {
                    Ok(ok) => ok,
                    Err(e) => {
                        warn!("[引擎下载] 并发下载异常中断: {}，准备故障转移...", e);
                        attempt_logs.push(format!("{}: concurrent download error: {}", source_name, e));
                        false
                    }
                }
            } else {
                debug!("[引擎下载] 服务端不支持 Range 或文件较小，执行单流断点续传 (源: {})", source_name);
                if !is_partial {
                    // 服务端返回 200 OK，复用已有 probe_resp 流进行全量写入
                    match download_single_stream(probe_resp, &part_path, total_bytes, false, 0, task_id, tasks, progress_window).await {
                        Ok(ok) => ok,
                        Err(e) => {
                            warn!("[引擎下载] 单流下载失败: {}，准备切换下一个源...", e);
                            attempt_logs.push(format!("{}: single-stream error: {}", source_name, e));
                            false
                        }
                    }
                } else {
                    // 读取已有文件长度断点重拉
                    drop(probe_resp);
                    let existing_len = if part_path.exists() {
                        tokio::fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0)
                    } else {
                        0
                    };
                    let single_req = client.get(&url)
                        .header(reqwest::header::USER_AGENT, "firefly-ai-engine")
                        .header(reqwest::header::RANGE, format!("bytes={}-", existing_len));
                    match single_req.send().await {
                        Ok(s_resp) if s_resp.status().is_success() => {
                            match download_single_stream(s_resp, &part_path, total_bytes, true, existing_len, task_id, tasks, progress_window).await {
                                Ok(ok) => ok,
                                Err(e) => {
                                    attempt_logs.push(format!("{}: single-stream resume failed: {}", source_name, e));
                                    false
                                }
                            }
                        }
                        _ => {
                            attempt_logs.push(format!("{}: single-stream retry request failed", source_name));
                            false
                        }
                    }
                }
            };

            if download_success {
                // 下载完成，原子重命名为目标文件
                if let Err(e) = tokio::fs::rename(&part_path, &dest_path).await {
                    return Err(format!("rename completed file failed: {}", e));
                }
                debug!("[引擎下载] 成功下载文件: {} (版本: {}, 来源: {})", filename, version, source_name);
                return Ok((dest_path, version.clone(), filename.clone(), source_name));
            } else {
                warn!("[引擎下载] 源 {} 未完整完成，保留已有片段与元数据，切换下一源断点续传", source_name);
            }
        }
    }

    let detail = if attempt_logs.is_empty() {
        "[I18N:DOWNLOAD_ALL_SOURCES_FAILED]".to_string()
    } else {
        format!("[I18N:DOWNLOAD_ATTEMPTS_FAILED|detail={}]", attempt_logs.join(" -> "))
    };
    Err(detail)
}

/// S4：在独立 `tokio::spawn` 游离任务中执行 `extract_engine_archive`（阻塞解压迁入 `spawn_blocking`），
/// 将 `OwnedMutexGuard` 移入阻塞闭包再交回异步收尾段，避免阻塞 Tokio worker 且在 panic 时 RAII 自动释放锁。
async fn extract_engine_archive_detached(
    extract_lock: Arc<tokio::sync::Mutex<()>>,
    archive_path: PathBuf,
    dest_dir: PathBuf,
    remove_archive_on_success: bool,
) -> Result<(), String> {
    let op_guard = extract_lock
        .try_lock_owned()
        .map_err(|_| "another engine archive extraction is already in progress".to_string())?;

    let handle = tokio::spawn(async move {
        let archive_for_remove = archive_path.clone();
        let blocking_res = tokio::task::spawn_blocking(move || {
            let res = extract_engine_archive(&archive_path, &dest_dir);
            (op_guard, res)
        })
        .await;

        match blocking_res {
            Ok((op_guard, Ok(()))) => {
                if remove_archive_on_success {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = std::fs::remove_file(&archive_for_remove);
                    })
                    .await;
                }
                drop(op_guard);
                Ok(())
            }
            Ok((op_guard, Err(e))) => {
                drop(op_guard);
                Err(e)
            }
            Err(join_err) => Err(format!("extract blocking task panicked or cancelled: {}", join_err)),
        }
    });

    handle
        .await
        .map_err(|e| format!("extract detached task join failed: {}", e))?
}
/// 根据实际下载到的引擎安装包文件名推导本地部署目录名（跨 Windows / Linux / macOS）
///
/// 优先直接剥离官方包名后缀（`.tar.gz` / `.tgz` / `.zip`），确保目录名与实际平台、架构及小版本一致
/// （例如 `llama-b11095-bin-ubuntu-vulkan-x64.tar.gz` -> `llama-b11095-bin-ubuntu-vulkan-x64`），
/// 避免 Linux/macOS 被错误命名为 `llama-*-bin-win-*-x64` 或 CUDA 小版本错位。
pub fn resolve_engine_dest_dir_name(
    final_filename: &str,
    final_version: &str,
    fallback_tier: &str,
) -> String {
    resolve_engine_dest_dir_name_for_platform(
        final_filename,
        final_version,
        fallback_tier,
        cfg!(windows),
        cfg!(target_os = "macos"),
        cfg!(target_arch = "aarch64"),
    )
}

fn resolve_engine_dest_dir_name_for_platform(
    final_filename: &str,
    final_version: &str,
    fallback_tier: &str,
    is_win: bool,
    is_darwin: bool,
    is_arm64: bool,
) -> String {
    let base_name = std::path::Path::new(final_filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(final_filename);

    let lower = base_name.to_ascii_lowercase();
    let stem = if lower.ends_with(".tar.gz") {
        &base_name[..base_name.len() - ".tar.gz".len()]
    } else if lower.ends_with(".tgz") {
        &base_name[..base_name.len() - ".tgz".len()]
    } else if lower.ends_with(".zip") {
        &base_name[..base_name.len() - ".zip".len()]
    } else {
        base_name
    };

    if stem.starts_with("llama-")
        && stem.contains("-bin-")
        && !stem.contains('/')
        && !stem.contains('\\')
        && !stem.contains("..")
    {
        return stem.to_string();
    }

    if is_win {
        let tier_name =
            resolve_win_tier_from_filename(final_filename).unwrap_or_else(|| fallback_tier.to_string());
        format!("llama-{}-bin-win-{}-x64", final_version, tier_name)
    } else if is_darwin {
        if is_arm64 {
            format!("llama-{}-bin-macos-arm64", final_version)
        } else {
            format!("llama-{}-bin-macos-x64", final_version)
        }
    } else if fallback_tier.to_ascii_lowercase().contains("vulkan") {
        format!("llama-{}-bin-ubuntu-vulkan-x64", final_version)
    } else {
        format!("llama-{}-bin-ubuntu-x64", final_version)
    }
}

/// 校验目标相对路径的所有祖先目录（及可选自身）在 `dest_dir` 内均不含符号链接，
/// 防御通过「先建目录软链接、再经由该软链接写入文件」逃逸出解压目录的攻击。
fn ensure_no_symlink_in_ancestors(
    dest_dir: &std::path::Path,
    rel_path: &std::path::Path,
    check_self: bool,
) -> Result<(), String> {
    let components: Vec<_> = rel_path.components().collect();
    let check_len = if check_self {
        components.len()
    } else {
        components.len().saturating_sub(1)
    };
    let mut cur = dest_dir.to_path_buf();
    for comp in components.into_iter().take(check_len) {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "unsafe archive entry path: symlink or non-dir ancestor {:?}",
                    cur
                ));
            }
        }
    }
    Ok(())
}

/// 校验归档内部相对路径，防御 Zip/Tar Slip 路径穿越攻击
fn sanitize_archive_rel_path(raw: &std::path::Path) -> Result<Option<PathBuf>, String> {
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => clean.push(part),
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(format!("unsafe archive entry path: {:?}", raw));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(clean))
    }
}

/// 校验符号链接目标是否安全停留在目标解压目录内（拒绝绝对路径、跨盘前缀或任何 `..` 级联逃逸）
fn is_safe_relative_symlink(
    dest_dir: &std::path::Path,
    link_parent: &std::path::Path,
    target: &std::path::Path,
) -> bool {
    if target.is_absolute() || link_parent.strip_prefix(dest_dir).is_err() {
        return false;
    }
    let mut has_normal = false;
    for comp in target.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return false,
        }
    }
    has_normal
}

/// 若压缩包存在单一顶层包装目录（例如 `llama-b11095/llama-server` 或 `build/bin/llama-server`），
/// 将其内部文件提升至 `dest_dir` 根目录，保证核心可执行文件位于 `dest_dir/llama-server(.exe)`。
fn unwrap_single_root_dir(dest_dir: &std::path::Path) -> Result<(), String> {
    let binary_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };

    for _ in 0..3 {
        if std::fs::symlink_metadata(dest_dir.join(binary_name))
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Ok(());
        }

        let mut dirs_found = Vec::new();
        let mut files_found = 0usize;

        let entries = std::fs::read_dir(dest_dir)
            .map_err(|e| format!("read extracted dir failed: {}", e))?;
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".DS_Store" || name_str == "__MACOSX" {
                continue;
            }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("stat extracted entry failed: {}", e))?;
            if meta.is_dir() {
                dirs_found.push(path);
            } else {
                files_found += 1;
            }
        }

        if files_found > 0 || dirs_found.len() != 1 {
            return Ok(());
        }

        // 先将单一子目录重命名为唯一临时目录名，避免子目录内部存在同名目录或并发/重试冲突
        let single_dir = &dirs_found[0];
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_dir = dest_dir.join(format!(".unwrap_tmp_{}_{}", std::process::id(), nonce));
        std::fs::rename(single_dir, &tmp_dir)
            .map_err(|e| format!("rename wrapper dir failed: {}", e))?;

        let inner_entries = std::fs::read_dir(&tmp_dir)
            .map_err(|e| format!("read wrapper dir failed: {}", e))?;
        for entry in inner_entries.filter_map(|e| e.ok()) {
            let from = entry.path();
            let to = dest_dir.join(entry.file_name());
            if let Ok(to_meta) = std::fs::symlink_metadata(&to) {
                let _ = if to_meta.is_dir() {
                    std::fs::remove_dir_all(&to)
                } else {
                    std::fs::remove_file(&to)
                };
            }
            std::fs::rename(&from, &to)
                .map_err(|e| format!("promote extracted entry failed: {}", e))?;
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    Ok(())
}

/// 解压 ZIP 归档到目标目录
fn extract_zip_archive(archive_path: &std::path::Path, dest_dir: &std::path::Path) -> Result<(), String> {
    let file = std::fs::File::open(archive_path).map_err(|e| format!("open archive failed: {}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("parse ZIP archive failed: {}", e))?;

    std::fs::create_dir_all(dest_dir).map_err(|e| format!("create target dir failed: {}", e))?;

    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| format!("read archive entry failed: {}", e))?;
        let rel_path = match file.enclosed_name() {
            Some(path) => path.to_path_buf(),
            None => continue,
        };
        let outpath = dest_dir.join(&rel_path);

        if file.name().ends_with('/') {
            ensure_no_symlink_in_ancestors(dest_dir, &rel_path, true)?;
            std::fs::create_dir_all(&outpath).map_err(|e| format!("create subdir failed: {}", e))?;
        } else {
            ensure_no_symlink_in_ancestors(dest_dir, &rel_path, false)?;
            if let Some(p) = outpath.parent() {
                if !p.exists() {
                    std::fs::create_dir_all(p).map_err(|e| format!("create parent dir failed: {}", e))?;
                }
            }
            let mut outfile = std::fs::File::create(&outpath).map_err(|e| format!("create extracted file failed: {}", e))?;
            std::io::copy(&mut file, &mut outfile).map_err(|e| format!("extract file content failed: {}", e))?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = file.unix_mode() {
                let _ = std::fs::set_permissions(&outpath, std::fs::Permissions::from_mode(mode & 0o777));
            }
        }
    }

    unwrap_single_root_dir(dest_dir)?;
    Ok(())
}

/// 解压 `.tar.gz` / `.tgz` 归档到目标目录（含 Tar Slip 防护、安全相对软链接与顶层目录自动剥离）
fn extract_tar_gz_archive(archive_path: &std::path::Path, dest_dir: &std::path::Path) -> Result<(), String> {
    let file = std::fs::File::open(archive_path).map_err(|e| format!("open archive failed: {}", e))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);

    std::fs::create_dir_all(dest_dir).map_err(|e| format!("create target dir failed: {}", e))?;

    let entries = archive
        .entries()
        .map_err(|e| format!("read TAR.GZ entries failed: {}", e))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("read TAR.GZ entry failed: {}", e))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("read TAR.GZ entry path failed: {}", e))?
            .into_owned();
        let rel_path = match sanitize_archive_rel_path(&raw_path)? {
            Some(p) => p,
            None => continue,
        };
        let outpath = dest_dir.join(&rel_path);
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            ensure_no_symlink_in_ancestors(dest_dir, &rel_path, true)?;
            std::fs::create_dir_all(&outpath).map_err(|e| format!("create subdir failed: {}", e))?;
        } else if entry_type.is_symlink() {
            ensure_no_symlink_in_ancestors(dest_dir, &rel_path, false)?;
            if let Some(link_target) = entry
                .link_name()
                .map_err(|e| format!("read symlink target failed: {}", e))?
            {
                let parent = outpath.parent().unwrap_or(dest_dir);
                if !is_safe_relative_symlink(dest_dir, parent, &link_target) {
                    return Err(format!("unsafe symlink target: {:?}", link_target));
                }
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create parent dir failed: {}", e))?;
                #[cfg(unix)]
                {
                    if std::fs::symlink_metadata(&outpath).is_ok() {
                        let _ = std::fs::remove_file(&outpath);
                    }
                    std::os::unix::fs::symlink(&link_target, &outpath)
                        .map_err(|e| format!("create symlink failed: {}", e))?;
                }
            }
        } else if entry_type.is_hard_link() {
            ensure_no_symlink_in_ancestors(dest_dir, &rel_path, false)?;
            if let Some(link_target) = entry
                .link_name()
                .map_err(|e| format!("read hardlink target failed: {}", e))?
            {
                if let Some(clean_target) = sanitize_archive_rel_path(&link_target)? {
                    ensure_no_symlink_in_ancestors(dest_dir, &clean_target, false)?;
                    let target_path = dest_dir.join(&clean_target);
                    if let Some(parent) = outpath.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| format!("create parent dir failed: {}", e))?;
                    }
                    if std::fs::symlink_metadata(&target_path)
                        .map(|m| m.is_file())
                        .unwrap_or(false)
                    {
                        if std::fs::symlink_metadata(&outpath).is_ok() {
                            let _ = std::fs::remove_file(&outpath);
                        }
                        std::fs::hard_link(&target_path, &outpath)
                            .map_err(|e| format!("create hardlink failed: {}", e))?;
                    }
                }
            }
        } else if entry_type.is_file() {
            ensure_no_symlink_in_ancestors(dest_dir, &rel_path, false)?;
            if let Some(p) = outpath.parent() {
                if !p.exists() {
                    std::fs::create_dir_all(p)
                        .map_err(|e| format!("create parent dir failed: {}", e))?;
                }
            }
            if std::fs::symlink_metadata(&outpath).is_ok() {
                let _ = std::fs::remove_file(&outpath);
            }
            let mut outfile = std::fs::File::create(&outpath)
                .map_err(|e| format!("create extracted file failed: {}", e))?;
            std::io::copy(&mut entry, &mut outfile)
                .map_err(|e| format!("extract file content failed: {}", e))?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(mode) = entry.header().mode() {
                    let _ = std::fs::set_permissions(
                        &outpath,
                        std::fs::Permissions::from_mode(mode & 0o777),
                    );
                }
            }
        }
    }

    unwrap_single_root_dir(dest_dir)?;
    Ok(())
}

/// 执行引擎安装包解压缩部署到目标目录（自动识别 `.tar.gz` / `.tgz` 与 `.zip`）
fn extract_engine_archive(archive_path: &std::path::Path, dest_dir: &std::path::Path) -> Result<(), String> {
    let lower_name = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        return extract_tar_gz_archive(archive_path, dest_dir);
    }
    if lower_name.ends_with(".zip") {
        return extract_zip_archive(archive_path, dest_dir);
    }

    // 后缀缺失或非标准时按魔数兜底识别（gzip: 1F 8B；zip: 50 4B）
    let mut magic = [0u8; 2];
    if let Ok(mut f) = std::fs::File::open(archive_path) {
        use std::io::Read;
        if f.read_exact(&mut magic).is_ok() && magic == [0x1f, 0x8b] {
            return extract_tar_gz_archive(archive_path, dest_dir);
        }
    }

    extract_zip_archive(archive_path, dest_dir)
}

/// 实际执行 AI 引擎下载完整工作流
async fn run_engine_download(
    task_id: String,
    backend: String,
    tasks: DownloadTaskStore,
    app_state: AppState,
) {
    let (tier_name, _patterns) = match resolve_engine_target_package(&backend) {
        Some(res) => res,
        None => {
            let mut lock = tasks.lock().await;
            if let Some(task) = lock.get_mut(&task_id) {
                task.status = DownloadStatus::Error;
                task.error = Some(format!("[I18N:ENGINE_BACKEND_UNSUPPORTED|backend={}]", backend));
            }
            return;
        }
    };

    // 动态请求云端 Manifest 确定活跃版本（带 5s 超时与内置版本兜底，?t=timestamp 规避 CDN 缓存）
    let manifest = fetch_latest_manifest().await;
    let mut active_versions = Vec::new();
    if let Some(m) = manifest {
        if let Some(v) = m.latest_version {
            active_versions.push(v);
        }
        if let Some(v) = m.previous_version {
            active_versions.push(v);
        }
    }
    if active_versions.is_empty() {
        active_versions = vec![
            "b11095".to_string(),
            "b11063".to_string(),
            "b11011".to_string(),
        ];
    }

    let candidates = resolve_download_candidates(&backend, &active_versions);

    // 目标本地路径定位：<引擎数据目录>/engines/llama-{version}-bin-...
    let base_engine_dir = crate::resource_scope::user_data_root()
        .map(|root| root.join("engines"))
        .unwrap_or_else(|| PathBuf::from("engines"));

    debug!("[引擎下载] 启动引擎下载工作流: 任务ID={} 候选数量={}", task_id, candidates.len());

    // Windows CUDA 引擎由主程序包 + 配套 cudart 运行库两包组成，采用单调进度窗口避免第二包归零回跳
    let needs_cudart = cfg!(windows) && backend.starts_with("cuda");
    let main_window = if needs_cudart {
        ProgressWindow { start_pct: 0.0, span_pct: 38.0 }
    } else {
        ProgressWindow::FULL
    };
    let cudart_window = ProgressWindow { start_pct: 38.0, span_pct: 58.0 };
    {
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.file_index = 0;
            task.total_files = if needs_cudart { 2 } else { 1 };
        }
    }

    // 1. 下载阶段 (支持候选包探测、双轨故障转移与断点续传)
    let (downloaded_archive_path, final_version, final_filename, main_winning_source) = match download_engine_with_resume_and_failover(
        &task_id,
        &candidates,
        &base_engine_dir,
        &tasks,
        None,
        main_window,
    ).await {
        Ok(res) => res,
        Err(e) => {
            error!("[引擎下载] 任务 {} 下载失败: {}", task_id, e);
            let mut lock = tasks.lock().await;
            if let Some(task) = lock.get_mut(&task_id) {
                task.status = DownloadStatus::Error;
                task.error = Some(e);
            }
            return;
        }
    };

    // 目录名以「实际下载到的包」为准按平台推导（Windows/Linux/macOS 各自保留正确命名），
    // 避免 Linux/macOS 目录名被错拼成 win-*-x64 或 CUDA 小版本错位。
    let target_dir_name = resolve_engine_dest_dir_name(&final_filename, &final_version, tier_name);
    let target_dest_dir = base_engine_dir.join(target_dir_name);
    debug!("[引擎下载] 成功获取包: {}，准备部署至 {:?}", final_filename, target_dest_dir);

    // 2. 解压部署主包
    {
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.percent = main_window.map_percent(100.0);
            task.current_file_name = Some("extracting_engine".to_string());
        }
    }

    debug!("[引擎下载] 正在解压主包至目标目录: {:?}", target_dest_dir);
    if let Err(e) = extract_engine_archive_detached(
        app_state.engine_extract_lock.clone(),
        downloaded_archive_path.clone(),
        target_dest_dir.clone(),
        false,
    )
    .await
    {
        error!("[引擎下载] 解压主包部署失败: {}", e);
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.status = DownloadStatus::Error;
            task.error = Some(format!("[I18N:ENGINE_EXTRACT_FAILED|detail={}]", e));
        }
        return;
    }

    // 3. 针对 Windows CUDA 引擎，自动下载并解压配套的 cudart 运行时依赖包合并到同一目录
    if needs_cudart {
        let cudart_candidates = resolve_cudart_candidates(&final_version, &final_filename);

        debug!("[引擎下载] Windows CUDA 引擎需要配套 cudart 库，开始连带下载: {:?}", cudart_candidates);
        {
            let mut lock = tasks.lock().await;
            if let Some(task) = lock.get_mut(&task_id) {
                task.file_index = 1;
                task.percent = cudart_window.map_percent(0.0);
                task.status = DownloadStatus::Downloading;
                task.current_file_name = Some("downloading_cudart".to_string());
            }
        }

        match download_engine_with_resume_and_failover(
            &task_id,
            &cudart_candidates,
            &base_engine_dir,
            &tasks,
            Some(main_winning_source),
            cudart_window,
        ).await {
            Ok((cudart_path, _cudart_ver, cudart_file, _cudart_source)) => {
                debug!("[引擎下载] 成功下载 cudart 运行时包: {}，正在解压合并至 {:?}", cudart_file, target_dest_dir);
                {
                    let mut lock = tasks.lock().await;
                    if let Some(task) = lock.get_mut(&task_id) {
                        task.percent = 98.0;
                        task.current_file_name = Some("extracting_cudart".to_string());
                    }
                }
                if let Err(e) = extract_engine_archive_detached(
                    app_state.engine_extract_lock.clone(),
                    cudart_path.clone(),
                    target_dest_dir.clone(),
                    true,
                )
                .await
                {
                    warn!("[引擎下载] 解压 cudart 运行时包失败 (尝试继续): {}", e);
                } else {
                    debug!("[引擎下载] 成功合并解压 cudart 运行时包到 {:?}", target_dest_dir);
                }
            }
            Err(e) => {
                warn!("[引擎下载] 下载 cudart 运行时包失败: {} (引擎主程序已就绪，如系统已全局安装 CUDA 驱动/Toolkit 仍可运行)", e);
            }
        }
    }

    // 4. 验证新引擎完整性并清理主安装包（校验核心可执行程序为真实文件而非符号链接）
    let binary_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
    let new_binary = target_dest_dir.join(binary_name);
    let new_binary_meta = std::fs::symlink_metadata(&new_binary).ok();
    if !new_binary_meta.as_ref().map(|m| m.is_file()).unwrap_or(false) {
        error!("[引擎下载] 解压后未找到核心可执行程序: {:?}", new_binary);
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.status = DownloadStatus::Error;
            task.error = Some("[I18N:ENGINE_EXTRACT_INCOMPLETE]".to_string());
        }
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(meta) = new_binary_meta {
            let mode = meta.permissions().mode();
            if mode & 0o100 == 0 {
                let _ = std::fs::set_permissions(&new_binary, std::fs::Permissions::from_mode(mode | 0o100));
            }
        }
    }
    let _ = std::fs::remove_file(&downloaded_archive_path);

    // 5. 扫描属于当前 backend 的同类旧版本引擎目录
    let mut old_dirs_to_clean = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&base_engine_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_dir() || path == target_dest_dir {
                continue;
            }
            let d_name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
            if is_engine_dir_matching_backend(&d_name, &backend) {
                old_dirs_to_clean.push(path);
            }
        }
    }

    // 6. 先刷新已安装引擎扫描缓存（绕过 30s TTL），再决策热重启或自动切换
    let installed_after_extract = app_state.coordinator.scheduler.refresh_installed_engines().await;
    let status = app_state.coordinator.get_status().await;
    let proc_status = app_state.coordinator.guard.status().await;
    let is_running = proc_status == crate::engine::ProcessStatus::Running || proc_status == crate::engine::ProcessStatus::Starting;
    let is_failed = proc_status == crate::engine::ProcessStatus::Failed;
    let is_current_backend = status.active_backend == backend;
    let mut should_recover_start = false;

    if is_running && is_current_backend {
        debug!("[引擎更新] 当前更新的后端 {} 正在运行，执行热切换流程...", backend);
        // 停止旧引擎服务
        if let Err(e) = app_state.coordinator.stop_service().await {
            warn!("[引擎更新] 切换时停止旧引擎服务失败: {}", e);
        }
        // 更新首选后端配置并持久化
        {
            let mut config = app_state.coordinator.config.lock().await;
            config.preferred_backend = Some(backend.clone());
            if let Err(e) = config.save_to_disk() {
                warn!("[引擎更新] 持久化配置失败: {}", e);
            }
        }
        // 清理活跃引擎引用与降级状态
        *app_state.coordinator.active_engine.lock().await = None;
        app_state.coordinator.scheduler.reset_degradation().await;

        // 启动新版本引擎服务
        if let Err(e) = app_state.coordinator.start_service().await {
            error!("[引擎更新] 热重启新版本引擎服务失败: {}", e);
        } else {
            debug!("[引擎更新] 新版本引擎服务热重启成功！");
        }

        // 旧引擎进程已完全退出，带重试安全清理旧版本目录（规避 Windows 短时文件句柄释放延迟）
        for old_dir in old_dirs_to_clean {
            debug!("[引擎更新] 清理旧版本引擎目录: {:?}", old_dir);
            if let Err(e) = remove_engine_dir_with_retry(&old_dir).await {
                warn!("[引擎更新] 清理旧引擎目录失败: {:?}", e);
            }
        }
    } else {
        // 当前未运行该引擎，先清理历史旧版本目录
        debug!("[引擎更新] 当前未运行后端 {}，清理历史旧版本目录", backend);
        for old_dir in old_dirs_to_clean {
            debug!("[引擎更新] 清理旧版本引擎目录: {:?}", old_dir);
            if let Err(e) = remove_engine_dir_with_retry(&old_dir).await {
                warn!("[引擎更新] 清理旧引擎目录失败: {:?}", e);
            }
        }

        // 未运行且满足以下任一条件时，主动切换到刚下载部署的新引擎：
        // 1. 从未设置过首选后端（首次安装 / 启动自动下载最佳引擎）；
        // 2. 当前首选后端实际未安装（历史失效配置，如仅装了 cuda134 但偏好仍是 cuda）；
        // 3. 引擎处于启动失败态（Failed），自动切到新引擎消除报错并尝试恢复启动。
        let should_auto_switch = if is_running {
            false
        } else {
            let config = app_state.coordinator.config.lock().await;
            match config.preferred_backend.as_deref() {
                None => true,
                Some(pref) => {
                    is_failed
                        || !crate::engine::scheduler::is_exact_backend_installed(
                            &installed_after_extract,
                            pref,
                        )
                }
            }
        };

        if should_auto_switch {
            info!(
                "[引擎下载] 自动切换首选引擎至新下载的 {} (原状态: {:?})",
                backend, proc_status
            );
            {
                let mut config = app_state.coordinator.config.lock().await;
                config.preferred_backend = Some(backend.clone());
                if let Err(e) = config.save_to_disk() {
                    warn!("[引擎下载] 自动切换持久化配置失败: {}", e);
                }
            }
            *app_state.coordinator.active_engine.lock().await = None;
            app_state.coordinator.scheduler.reset_degradation().await;

            // 若先前处于启动失败态，先复位错误并登记在下载任务标记完成后异步恢复启动，
            // 避免同步等待大模型加载阻塞下载终态上报。
            if is_failed {
                app_state.coordinator.guard.reset_failed_to_stopped().await;
                should_recover_start = true;
            }
        }
    }

    // 7. 完成并标记
    {
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.status = DownloadStatus::Completed;
            task.percent = 100.0;
            task.current_file_name = None;
        }
    }

    // 重新扫描已安装引擎（绕过 TTL 缓存，确保新部署的引擎立刻可见）
    let _ = app_state.coordinator.scheduler.refresh_installed_engines().await;
    // 通知所有 SSE 订阅者（如 Desktop engine-bridge）新引擎已安装就绪，触发自动拉起推理服务
    app_state.coordinator.notify_status_changed().await;

    // 异步恢复启动：不阻塞下载进度条完结
    if should_recover_start {
        let coordinator = app_state.coordinator.clone();
        let backend_name = backend.clone();
        tokio::spawn(async move {
            if let Err(e) = coordinator.start_service().await {
                if !check_no_model(&e) {
                    warn!("[引擎下载] 自动切换至 {} 后尝试恢复启动失败: {}", backend_name, e);
                }
            } else {
                info!("[引擎下载] 自动切换至 {} 并恢复启动成功！", backend_name);
            }
            coordinator.notify_status_changed().await;
        });
    }
    info!("[引擎下载] 任务 {} 全部执行完成！引擎已就绪部署。", task_id);
}

/// POST /api/models/download/start
/// 发起模型下载（真实 spawn llama-model-download，进度通过轮询获取）
async fn start_model_download(
    State(state): State<AppState>,
    Json(payload): Json<StartModelDownloadReq>,
) -> impl IntoResponse {
    let source = payload.source.clone().unwrap_or_else(|| "modelscope".to_string());
    let task_id = new_task_id();
    let model_id = payload.model_id.clone();

    info!("开始真实下载模型: {} 来源: {} 任务ID: {}", model_id, source, task_id);

    // 防重复提交：若同一个模型已有正在下载中的任务，直接复用其 taskId
    {
        let tasks = state.download_tasks.lock().await;
        if let Some(existing) = tasks.values().find(|t| t.model_id == payload.model_id && (t.status == DownloadStatus::Pending || t.status == DownloadStatus::Downloading)) {
            debug!("模型 {} 已有进行中的下载任务: {}，直接复用", payload.model_id, existing.task_id);
            return Json(json!({
                "taskId": existing.task_id,
                "totalBytes": existing.total_bytes,
                "status": "pending"
            }));
        }
    }

    // 初始化任务条目
    {
        let mut tasks = state.download_tasks.lock().await;
        tasks.insert(task_id.clone(), DownloadTask {
            task_id: task_id.clone(),
            model_id: model_id.clone(),
            source: source.clone(),
            status: DownloadStatus::Pending,
            percent: 0.0,
            received_bytes: 0,
            total_bytes: 0,
            speed_bps: 0.0,
            current_file_name: None,
            file_index: 0,
            total_files: 1,
            error: None,
        });
    }

    // 获取模型目录和 downloader 路径
    let (models_dir, custom_models) = {
        let config = state.coordinator.config.lock().await;
        (config.models_dir.clone(), config.custom_models.clone())
    };
    let downloader_path = state.model_downloader_path.as_ref().clone();
    let tasks_store = state.download_tasks.clone();
    let child_pids_store = state.active_child_pids.clone();
    let task_id_spawn = task_id.clone();

    // 优先从客户端传入获取 quantization，未传入则从服务端模型列表（预设及自定义模型）查找
    let quantization = payload.quantization.clone()
        .filter(|q| !q.trim().is_empty())
        .or_else(|| lookup_model_quantization(&model_id, &state.model_meta_dirs, &custom_models));

    let is_multimodal = payload.is_multimodal;
    let mmproj = payload.mmproj.clone();
    let dspark = payload.dspark.clone();
    let draft_id = payload.draft_id.clone();

    // 后台 spawn 真实下载进程
    tokio::spawn(async move {
        run_model_download(
            task_id_spawn,
            model_id,
            source,
            quantization,
            is_multimodal,
            mmproj,
            dspark,
            draft_id,
            models_dir,
            downloader_path,
            tasks_store,
            child_pids_store,
        ).await;
    });

    Json(json!({
        "taskId": task_id,
        "totalBytes": 0,
        "status": "pending"
    }))
}

/// HuggingFace 官方直连不可达时的国内镜像端点
const HF_MIRROR_ENDPOINT: &str = "https://hf-mirror.com";
/// HuggingFace 官方直连探测 URL（须绕过系统代理，对齐 llama-model-download 内部 cpp-httplib 直连行为）
const HF_OFFICIAL_PROBE_URL: &str = "https://huggingface.co/";

/// 决定传给 llama-model-download 的 HF_ENDPOINT：
/// 1. 环境变量已显式配置非空 `HF_ENDPOINT` 时严格尊重（去除末尾 `/`）
/// 2. 未配置且直连 `huggingface.co` 可达时返回 `None`（沿用下载器默认官方源）
/// 3. 未配置且直连不可达时自动回退到 `https://hf-mirror.com`
///    （cpp-httplib 不读取 HTTP_PROXY/HTTPS_PROXY，系统代理开启但未开 TUN 时直连会超时）
pub(crate) fn resolve_hf_endpoint(
    existing_env: Option<&str>,
    direct_hf_reachable: bool,
) -> Option<String> {
    if let Some(custom) = existing_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(custom.trim_end_matches('/').to_string());
    }
    if direct_hf_reachable {
        None
    } else {
        Some(HF_MIRROR_ENDPOINT.to_string())
    }
}

/// 探测本机不经过代理能否直连 huggingface.co（与 cpp-httplib 行为一致）
/// 与默认共享代理池完全隔离，显式 `.no_proxy()` + `.pool_max_idle_per_host(0)`
/// 仅 2xx 且最终响应域名仍归属 huggingface.co 视为直连健康，避免透明代理/网关 502/503/403 或 Captive Portal 重定向误判
async fn probe_huggingface_direct() -> bool {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(4))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    matches!(
        client.head(HF_OFFICIAL_PROBE_URL).send().await,
        Ok(resp)
            if resp.status().is_success()
                && resp
                    .url()
                    .host_str()
                    .map(|h| h == "huggingface.co" || h.ends_with(".huggingface.co"))
                    .unwrap_or(false)
    )
}

/// 瞬时上游故障最大自动重试次数（不含首次尝试；共最多 3 次）
const MAX_TRANSIENT_DOWNLOAD_RETRIES: u32 = 2;
/// 瞬时上游故障退避等待秒数（按重试轮次递增）
const TRANSIENT_DOWNLOAD_RETRY_BACKOFF_SECS: [u64; 2] = [2, 5];

/// 从下载器 stderr / 流错误文本中提取瞬时上游 HTTP 状态码（500/502/503/504/429/408/520-524）
/// 仅匹配明确的 HTTP 错误上下文（如 `failed (502)` / `http 503` / `status 504`），防止误匹配文件体积或端口号
pub(crate) fn extract_transient_upstream_http_status(text: &str) -> Option<u16> {
    const TRANSIENT_CODES: &[u16] = &[502, 503, 504, 429, 408, 500, 520, 521, 522, 523, 524];
    let lower = text.to_lowercase();
    for &code in TRANSIENT_CODES {
        let code_str = code.to_string();
        let patterns = [
            format!("failed ({})", code_str),
            format!("http {}", code_str),
            format!("http/{}", code_str),
            format!("status {}", code_str),
            format!("status: {}", code_str),
            format!("status={}", code_str),
            format!("{} bad gateway", code_str),
            format!("{} service unavailable", code_str),
            format!("{} gateway timeout", code_str),
            format!("{} too many requests", code_str),
            format!("{} request timeout", code_str),
        ];
        if patterns.iter().any(|p| lower.contains(p)) {
            return Some(code);
        }
    }
    None
}

/// 判断下载失败文本中是否包含明确的永久性 4xx 客户端错误（如 400/401/403/404/410/422/451）
fn has_permanent_http_4xx(text: &str) -> bool {
    const PERMANENT_CODES: &[u16] = &[400, 401, 403, 404, 410, 422, 451];
    const PERMANENT_PHRASES: &[&str] = &[
        "400 bad request",
        "401 unauthorized",
        "403 forbidden",
        "404 not found",
        "410 gone",
        "422 unprocessable",
        "451 unavailable",
    ];
    let lower = text.to_lowercase();
    if PERMANENT_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    for &code in PERMANENT_CODES {
        let code_str = code.to_string();
        if lower.contains(&format!("failed ({})", code_str))
            || lower.contains(&format!("http {}", code_str))
            || lower.contains(&format!("status {}", code_str))
            || lower.contains(&format!("status: {}", code_str))
            || lower.contains(&format!("status={}", code_str))
        {
            return true;
        }
    }
    false
}

/// 判断本次下载失败是否属于可自动重试的瞬时上游/网络故障
pub(crate) fn is_transient_download_failure(
    exit_code: Option<i32>,
    stderr_summary: &str,
    stream_error: Option<&str>,
) -> bool {
    // Windows 0xC0000005 运行库不兼容崩溃绝不重试
    if exit_code == Some(-1073741819) {
        return false;
    }
    let combined = match stream_error {
        Some(se) if !se.trim().is_empty() => format!("{} {}", stderr_summary, se),
        _ => stderr_summary.to_string(),
    };
    if has_permanent_http_4xx(&combined) {
        return false;
    }
    if extract_transient_upstream_http_status(&combined).is_some() {
        return true;
    }
    let lower = combined.to_lowercase();
    const TRANSIENT_TRANSPORT_PATTERNS: &[&str] = &[
        "connection reset",
        "connection refused",
        "connection closed",
        "timed out",
        "timeout",
        "broken pipe",
        "unexpected eof",
        "ssl_error_syscall",
    ];
    TRANSIENT_TRANSPORT_PATTERNS.iter().any(|p| lower.contains(p))
}

/// 将模型下载最终失败归类为面向前端的受控 I18N 消息串
pub(crate) fn format_download_failure_i18n(
    source: &str,
    exit_code: Option<i32>,
    exit_desc: &str,
    stderr_summary: &str,
    stream_error: Option<&str>,
    process_succeeded: bool,
    stream_error_reported: bool,
) -> String {
    let normalized_source = match source.trim().to_lowercase().as_str() {
        "huggingface" | "hf" => "huggingface",
        "modelscope" | "ms" => "modelscope",
        _ => "unknown",
    };
    let is_access_violation = exit_code == Some(-1073741819);
    let combined = match stream_error {
        Some(se) if !se.trim().is_empty() => format!("{} {}", stderr_summary, se),
        _ => stderr_summary.to_string(),
    };
    let upstream_status = if has_permanent_http_4xx(&combined) {
        None
    } else {
        extract_transient_upstream_http_status(&combined)
    };
    let detail_with_stderr = if stderr_summary.is_empty() {
        exit_desc.to_string()
    } else {
        format!("{}; {}", exit_desc, stderr_summary)
    };

    if !process_succeeded {
        if is_access_violation {
            format!("[I18N:DOWNLOAD_RUNTIME_OUTDATED|detail={}]", detail_with_stderr)
        } else if let Some(status) = upstream_status {
            format!(
                "[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE|source={}|status={}]",
                normalized_source, status
            )
        } else {
            format!(
                "[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|source={}|detail={}]",
                normalized_source, detail_with_stderr
            )
        }
    } else if stream_error_reported {
        if let Some(status) = upstream_status {
            format!(
                "[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE|source={}|status={}]",
                normalized_source, status
            )
        } else {
            format!("[I18N:DOWNLOAD_REPORTED_FAILURE|source={}]", normalized_source)
        }
    } else {
        "[I18N:DOWNLOAD_MODEL_INCOMPLETE]".to_string()
    }
}

/// 实际执行模型下载（spawn llama-model-download --json，移植桌面端完整健壮性逻辑）
async fn run_model_download(
    task_id: String,
    model_id: String,
    source: String,
    quantization: Option<String>,
    is_multimodal_opt: Option<bool>,
    mmproj: Option<String>,
    dspark: Option<String>,
    draft_id: Option<String>,
    models_dir: PathBuf,
    downloader_path: PathBuf,
    tasks: DownloadTaskStore,
    child_pids: ChildPidStore,
) {
    // 确保模型目录存在
    if let Err(e) = std::fs::create_dir_all(&models_dir) {
        error!("创建模型目录失败: {}", e);
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.status = DownloadStatus::Error;
            task.error = Some(format!("[I18N:DOWNLOAD_CREATE_MODEL_DIR_FAILED|detail={}]", e));
        }
        return;
    }

    // 硬性前置门禁：下载器缺失一律判定失败，严禁伪造进度欺骗用户。
    // （历史上此处在开发态用「模拟下载」兜底并标记 Completed，导致磁盘上实际没有任何模型却提示下载成功）
    if !downloader_path.exists() {
        error!(
            "[模型下载] 未找到模型下载组件: {:?}（请重装引擎扩展或检查安装包完整性）",
            downloader_path
        );
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.status = DownloadStatus::Error;
            task.percent = 0.0;
            task.error = Some(format!("[I18N:DOWNLOAD_COMPONENT_MISSING|detail={:?}]", downloader_path));
        }
        return;
    }

    // 构造下载命令参数与模型标识标准化（对齐桌面端 LlamacppAdapter）
    let source_flag = match source.to_lowercase().as_str() {
        "huggingface" | "hf" => "-hf",
        _ => "-ms",
    };

    // 对特殊连字符格式的 DSpark 模型做下载目标 ID 标准化（如 LFM2.5-...-DSpark-Q4_K_M -> ...-DSpark-GGUF:Q4_K_M）
    let mut download_target_id = model_id.clone();
    if !download_target_id.contains(':') {
        let parts: Vec<&str> = download_target_id.split('_').collect();
        if parts.len() > 1 && download_target_id.contains("DSpark") {
            let last_part = parts[parts.len() - 1];
            if last_part.starts_with('Q') {
                let base = &download_target_id[..download_target_id.rfind('_').unwrap()];
                download_target_id = format!("{}-GGUF:{}", base, last_part);
            }
        }
    }

    // 动态预估流水线需下载的文件总数
    let is_multimodal = is_multimodal_opt == Some(true);
    let mut total_files: u32 = 1;
    if is_multimodal && mmproj.as_deref() != Some("none") {
        total_files += 1;
    }
    if let Some(ref d) = dspark {
        if !d.trim().is_empty() && d.trim() != "none" {
            total_files += 1;
        }
    }

    // 更新任务初始状态为下载中并初始化多文件计数
    {
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            task.status = DownloadStatus::Downloading;
            task.total_files = total_files;
            task.file_index = 0;
        }
    }

    // Windows App-Local VC++ 14.40+ 运行库兜底水合：
    // 若安装目录已随包部署 >= 14.40 CRT DLL，此处直接命中快速路径；若下载器位于可写目录且缺失 CRT，自动补齐。
    if let Some(downloader_dir) = downloader_path.parent().map(|d| d.to_path_buf()) {
        match tokio::task::spawn_blocking(move || crate::win_proc::ensure_vc_runtime_for_dir(&downloader_dir)).await {
            Ok(Err(e)) => warn!("[模型下载] 下载器目录 VC++ 运行库水合未完成（继续尝试启动）: {}", e),
            Err(e) => warn!("[模型下载] 下载器目录 VC++ 运行库水合任务异常（继续尝试启动）: {}", e),
            Ok(Ok(_)) => {}
        }
    }

    let downloader_args = build_downloader_args(
        source_flag,
        &download_target_id,
        quantization.as_deref(),
        is_multimodal_opt,
        mmproj.as_deref(),
        dspark.as_deref(),
        draft_id.as_deref(),
    );

    // 智能代理与镜像端点处理（在重试循环外预先解析，避免重复探测）：
    // - ModelScope (-ms)：配置 NO_PROXY 确保直连阿里 CDN
    // - HuggingFace (-hf)：llama-model-download 底层 cpp-httplib 不支持 HTTP_PROXY/HTTPS_PROXY，
    //   仅读取 HF_ENDPOINT；若未显式设置且直连 huggingface.co 不可达，自动回退到 hf-mirror.com
    let is_modelscope = source_flag == "-ms";
    let resolved_hf_endpoint = if source_flag == "-hf" {
        let existing_hf_endpoint = std::env::var("HF_ENDPOINT").ok();
        let has_custom = existing_hf_endpoint
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let direct_reachable = if has_custom {
            true
        } else {
            probe_huggingface_direct().await
        };
        let endpoint = resolve_hf_endpoint(existing_hf_endpoint.as_deref(), direct_reachable);
        if let Some(ref ep) = endpoint {
            if has_custom {
                info!("[模型下载] 使用环境变量指定的 HF_ENDPOINT={}", ep);
            } else {
                info!(
                    "[模型下载] 直连 huggingface.co 不可达（llama-model-download 不走系统代理），自动切换 HF_ENDPOINT={}",
                    ep
                );
            }
        }
        endpoint
    } else {
        None
    };

    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut attempt: u32 = 0;
    loop {
        // 每次尝试前检查是否已被用户取消
        {
            let lock = tasks.lock().await;
            if let Some(task) = lock.get(&task_id) {
                if task.status == DownloadStatus::Canceled {
                    return;
                }
            }
        }

        let mut cmd = tokio::process::Command::new(&downloader_path);
        for arg in &downloader_args {
            cmd.arg(arg);
        }

        // 继承系统环境变量并设置 LLAMA_CACHE 模型存储位置
        cmd.env("LLAMA_CACHE", models_dir.to_string_lossy().as_ref());

        // 诱导变量（对齐 desktop model-download-manager，防止 Windows 管道块缓冲死锁）
        cmd.env("PYTHONUNBUFFERED", "1")
            .env("CLICOLOR_FORCE", "1")
            .env("FORCE_COLOR", "1")
            .env("TERM", "cygwin")
            .env("DEBIAN_FRONTEND", "noninteractive")
            .env("STDBUF_OUT", "0")
            .env("STDBUF_ERR", "0");

        if is_modelscope {
            let domains = "modelscope.cn,*.modelscope.cn,aliyun.com,*.aliyun.com,aliyuncs.com,*.aliyuncs.com,hf-mirror.com";
            cmd.env("no_proxy", domains);
            cmd.env("NO_PROXY", domains);
        } else if let Some(ref endpoint) = resolved_hf_endpoint {
            cmd.env("HF_ENDPOINT", endpoint);
        }

        // 关闭输入，重定向输出
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        // 抑制 llama-model-download 控制台窗口闪烁
        crate::win_proc::apply_no_window(&mut cmd);

        debug!(
            "启动原生真实下载进程(attempt={}/{}): {:?} 参数: {:?}",
            attempt + 1,
            MAX_TRANSIENT_DOWNLOAD_RETRIES + 1,
            downloader_path,
            downloader_args
        );

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                error!("启动 llama-model-download 进程失败: {}", e);
                let mut lock = tasks.lock().await;
                if let Some(task) = lock.get_mut(&task_id) {
                    task.status = DownloadStatus::Error;
                    task.error = Some(format!("[I18N:DOWNLOAD_LAUNCH_TOOL_FAILED|detail={}]", e));
                }
                return;
            }
        };

        // 记录子进程 PID 供取消时强制终止，并绑定 Job Object 防孤儿泄漏
        if let Some(pid) = child.id() {
            crate::win_proc::assign_pid_to_job(pid);
            let mut pids = child_pids.lock().await;
            pids.insert(task_id.clone(), pid);
        }

        // 取消双检：如果外部在 spawn 期间已请求取消，立即清理并退出
        {
            let lock = tasks.lock().await;
            if let Some(task) = lock.get(&task_id) {
                if task.status == DownloadStatus::Canceled {
                    let _ = child.kill().await;
                    let mut pids = child_pids.lock().await;
                    pids.remove(&task_id);
                    return;
                }
            }
        }

        // 异步排空并收集 stderr 输出，防止 Windows 匿名管道缓冲区填满导致子进程死锁，同时保留错误诊断信息
        let stderr_lines = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let stderr_task = child.stderr.take().map(|stderr| {
            let stderr_lines_clone = stderr_lines.clone();
            tokio::spawn(async move {
                let reader = BufReader::new(stderr);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim().to_string();
                    if !trimmed.is_empty() {
                        let mut lock = stderr_lines_clone.lock().await;
                        if lock.len() < 50 {
                            lock.push(trimmed);
                        }
                    }
                }
            })
        });

        // 状态统计闭包变量（用于跨文件累加和速度滑动平均）
        let mut completed_bytes: u64 = 0;
        let mut current_file: Option<String> = None;
        let mut current_file_idx: u32 = 0;
        let mut speed_prev_bytes: Option<u64> = None;
        let mut speed_prev_time = std::time::Instant::now();
        let mut last_speed_bps: f64 = 0.0;
        // 下载器在 JSON 流中显式上报的错误（即使进程随后以 0 退出，也不得翻转为成功）
        let mut stream_error_reported = false;
        let mut stream_error_msg: Option<String> = None;

        // 读取 stdout 解析 JSON 进度流
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();

            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }

                // 尝试解析 JSON 进度（llama-model-download --json 输出格式）
                if let Ok(progress) = serde_json::from_str::<serde_json::Value>(&line) {
                    let mut lock = tasks.lock().await;
                    if let Some(task) = lock.get_mut(&task_id) {
                        // 若外部已取消，跳过更新
                        if task.status == DownloadStatus::Canceled {
                            break;
                        }

                        // 1. 跟踪多文件流切换与单调索引流转
                        if let Some(fname) = progress.get("file").and_then(|v| v.as_str()).or_else(|| progress.get("filename").and_then(|v| v.as_str())) {
                            let fname_str = fname.to_string();
                            if !fname_str.is_empty() {
                                if let Some(ref cur) = current_file {
                                    if cur != &fname_str {
                                        current_file_idx = (current_file_idx + 1).min(total_files.saturating_sub(1));
                                        if task.total_bytes > 0 {
                                            completed_bytes = task.received_bytes;
                                        }
                                    }
                                }
                                current_file = Some(fname_str.clone());
                                task.current_file_name = Some(fname_str.clone());
                                task.file_index = current_file_idx;
                                task.total_files = total_files;
                            }
                        }

                        // 2. 进度计算与阶段加权（主模型 70%，伴随模型平分 30%）
                        let raw_percent = progress.get("percent").and_then(|v| v.as_f64())
                            .or_else(|| progress.get("progress").and_then(|v| v.as_f64()).map(|p| p * 100.0));

                        if let Some(pct) = raw_percent {
                            let weighted_percent = if total_files <= 1 {
                                pct
                            } else {
                                let companion_files = total_files - 1;
                                let companion_weight = 30.0 / (companion_files as f64);
                                if current_file_idx == 0 {
                                    pct * 0.7
                                } else {
                                    let base = 70.0 + ((current_file_idx - 1) as f64) * companion_weight;
                                    base + pct * (companion_weight / 100.0)
                                }
                            };
                            task.percent = (weighted_percent.clamp(0.0, 100.0) * 10.0).round() / 10.0;
                        }

                        // 3. 字节累加计算
                        if let Some(downloaded) = progress.get("downloaded").and_then(|v| v.as_u64()) {
                            task.received_bytes = completed_bytes + downloaded;

                            // 平滑下载速率计算 (瞬时 + 滑动平均加权)
                            let now = std::time::Instant::now();
                            let elapsed = now.duration_since(speed_prev_time).as_secs_f64();
                            if elapsed >= 0.5 {
                                if let Some(prev) = speed_prev_bytes {
                                    if downloaded >= prev {
                                        let instant_speed = (downloaded - prev) as f64 / elapsed;
                                        last_speed_bps = if last_speed_bps > 0.0 {
                                            last_speed_bps * 0.6 + instant_speed * 0.4
                                        } else {
                                            instant_speed
                                        };
                                        task.speed_bps = last_speed_bps;
                                    }
                                }
                                speed_prev_bytes = Some(downloaded);
                                speed_prev_time = now;
                            }
                        }

                        if let Some(total) = progress.get("total").and_then(|v| v.as_u64()) {
                            task.total_bytes = completed_bytes + total;
                        }

                        if let Some(status) = progress.get("status").and_then(|v| v.as_str()) {
                            match status {
                                "error" | "failed" => {
                                    // 仅记录流错误，不提前翻转 task.status=Error，避免可重试的瞬时故障提前终止前端轮询
                                    stream_error_reported = true;
                                    stream_error_msg = progress
                                        .get("error")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string());
                                }
                                _ => {}
                            }
                        }
                    }
                } else {
                    debug!("[llama-model-download] {}", line);
                }
            }
        }

        // 等待进程结束
        let exit_status = child.wait().await;

        // 限时等待 stderr 读取任务收口，避免末尾诊断行尚未写入即读取；超时显式 abort 防止后台任务与管道 fd 泄漏
        if let Some(mut handle) = stderr_task {
            if tokio::time::timeout(std::time::Duration::from_millis(500), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }

        // 清理 child_pids
        {
            let mut pids = child_pids.lock().await;
            pids.remove(&task_id);
        }

        // 检查是否已被用户主动取消
        {
            let lock = tasks.lock().await;
            if let Some(task) = lock.get(&task_id) {
                if task.status == DownloadStatus::Canceled {
                    return;
                }
            }
        }

        // 检查主模型落盘状态
        let (main_exists, mmproj_exists) = verify_model_artifacts(&models_dir, &model_id, is_multimodal);

        // 进程退出状态：只要子进程非 0 退出即视为本次下载失败，绝不因磁盘上残留旧文件而改判成功
        let process_succeeded = matches!(&exit_status, Ok(status) if status.success());
        let verdict = judge_model_download_outcome(process_succeeded, stream_error_reported, main_exists);

        if verdict == ModelDownloadVerdict::Completed {
            if is_multimodal && !mmproj_exists {
                // 伴随投影文件缺失不阻断主模型可用性（历史产品口径），但必须留痕，禁止静默吞掉
                warn!(
                    "[模型下载] 多模态投影文件未落盘，仅主模型可用: model={} dir={:?}",
                    model_id, models_dir
                );
            }
            let mut lock = tasks.lock().await;
            if let Some(task) = lock.get_mut(&task_id) {
                if task.status == DownloadStatus::Canceled {
                    return;
                }
                task.status = DownloadStatus::Completed;
                task.percent = 100.0;
                task.error = None;
                task.file_index = total_files.saturating_sub(1);
                debug!("主模型下载就绪并校验完整: {}", task.model_id);
            }
            return;
        }

        let exit_code = match &exit_status {
            Ok(status) => status.code(),
            Err(_) => None,
        };
        let exit_desc = match &exit_status {
            Ok(status) => format!("exit={:?}", status.code()),
            Err(e) => format!("wait_err={}", e),
        };
        let stderr_summary = {
            let lock = stderr_lines.lock().await;
            if !lock.is_empty() {
                // 仅保留末尾 3 行，避免整段 stderr 淹没日志与诊断
                let tail: Vec<String> = lock.iter().rev().take(3).rev().cloned().collect();
                tail.join("; ")
            } else {
                String::new()
            }
        };

        // 瞬时上游/网络故障（如 hf-mirror 502/503/504、429、连接重置）在剩余配额内自动退避重试
        if attempt < MAX_TRANSIENT_DOWNLOAD_RETRIES
            && is_transient_download_failure(exit_code, &stderr_summary, stream_error_msg.as_deref())
        {
            let delay_secs = TRANSIENT_DOWNLOAD_RETRY_BACKOFF_SECS
                .get(attempt as usize)
                .copied()
                .unwrap_or(5);
            attempt += 1;
            warn!(
                "[模型下载] 上游瞬时故障（{}; stderr={}），{}s 后自动第 {}/{} 次重试: model={}",
                exit_desc,
                stderr_summary,
                delay_secs,
                attempt,
                MAX_TRANSIENT_DOWNLOAD_RETRIES,
                model_id
            );
            // 退避前复位瞬时速率与错误字段，避免前端在等待重试期间展示陈旧速率
            {
                let mut lock = tasks.lock().await;
                if let Some(task) = lock.get_mut(&task_id) {
                    if task.status == DownloadStatus::Canceled {
                        return;
                    }
                    task.speed_bps = 0.0;
                    task.error = None;
                }
            }
            // 分片休眠（200ms 步进），确保用户在退避期间点击取消能够立即响应
            let total_slices = delay_secs * 5;
            for _ in 0..total_slices {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let lock = tasks.lock().await;
                if let Some(task) = lock.get(&task_id) {
                    if task.status == DownloadStatus::Canceled {
                        return;
                    }
                }
            }
            continue;
        }

        let detail = format_download_failure_i18n(
            &source,
            exit_code,
            &exit_desc,
            &stderr_summary,
            stream_error_msg.as_deref(),
            process_succeeded,
            stream_error_reported,
        );
        let mut lock = tasks.lock().await;
        if let Some(task) = lock.get_mut(&task_id) {
            if task.status == DownloadStatus::Canceled {
                return;
            }
            task.status = DownloadStatus::Error;
            task.error = Some(detail.clone());
            error!(
                "模型下载失败: {} 原因: {} 原始诊断: exit={} stderr={} stream_error={:?} attempts={} main_exists={}",
                task.model_id,
                detail,
                exit_desc,
                stderr_summary,
                stream_error_msg,
                attempt + 1,
                main_exists
            );
        }
        return;
    }
}

/// GET /api/models/download/status/:task_id
/// 轮询下载任务状态
async fn get_download_status(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    let tasks = state.download_tasks.lock().await;
    if let Some(task) = tasks.get(&task_id) {
        (StatusCode::OK, Json(serde_json::to_value(task).unwrap()))
    } else {
        (StatusCode::NOT_FOUND, Json(json!({ "error": "[I18N:TASK_NOT_FOUND]" })))
    }
}

/// GET /api/models/download/tasks
/// 获取所有下载任务列表（供前端跨 Tab 保持与状态自愈恢复）
async fn get_all_download_tasks(
    State(state): State<AppState>,
) -> impl IntoResponse {
    let tasks = state.download_tasks.lock().await;
    let list: Vec<DownloadTask> = tasks.values().cloned().collect();
    (StatusCode::OK, Json(serde_json::to_value(list).unwrap()))
}


/// POST /api/models/download/cancel/:task_id
/// 取消下载任务（真实杀死系统级子进程）
async fn cancel_model_download(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    // 1. 标记任务为取消
    {
        let mut tasks = state.download_tasks.lock().await;
        if let Some(task) = tasks.get_mut(&task_id) {
            task.status = DownloadStatus::Canceled;
        }
    }

    // 2. 如果存在活跃子进程 PID，真实杀死该进程
    let pid_opt = {
        let mut pids = state.active_child_pids.lock().await;
        pids.remove(&task_id)
    };

    if let Some(pid) = pid_opt {
        debug!("取消下载任务: {}，真实终止 PID: {}", task_id, pid);
        #[cfg(windows)]
        {
            let mut kill_cmd = std::process::Command::new("taskkill");
            kill_cmd.args(["/PID", &pid.to_string(), "/F", "/T"]);
            // 抑制 taskkill 控制台窗口闪烁
            crate::win_proc::apply_no_window_std(&mut kill_cmd);
            let _ = kill_cmd.output();
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    } else {
        debug!("取消下载任务: {} (无活跃关联子进程)", task_id);
    }

    Json(json!({ "success": true }))
}

/// POST /api/models/switch
/// 激活/切换当前运行的模型
async fn switch_model(
    State(state): State<AppState>,
    Json(payload): Json<SwitchModelReq>,
) -> impl IntoResponse {
    debug!("切换模型: {} 来源: {:?}", payload.model_id, payload.source);

    let models_dir = {
        let config = state.coordinator.config.lock().await;
        config.models_dir.clone()
    };

    // 1. 若前端显式传递了已就绪的 localPath 且文件真实存在，直接采用（排除投影文件 mmproj）
    let model_path = if let Some(ref lp) = payload.local_path {
        let p = PathBuf::from(lp);
        let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.exists() && !is_companion_gguf_file(file_name) {
            Some(p.to_string_lossy().to_string())
        } else {
            None
        }
    } else {
        None
    };

    // 2. 否则在模型目录中深度查找最匹配的 .gguf 文件（排除 mmproj）
    let model_path = model_path.or_else(|| {
        let found_ggufs = collect_all_ggufs(&models_dir);
        find_model_file(&payload.model_id, &models_dir, &found_ggufs)
            .map(|p| p.to_string_lossy().to_string())
    });

    let current_model = model_path.clone().unwrap_or_else(|| payload.model_id.clone());

    // 在锁外一次性预计算 10 语种不可变展示名快照，随后短持锁原子换指针；
    // 同时保留既有 active_model_name 供 api.rs:4439 精确匹配。
    let precomputed_snapshot = if let Some(ref mp) = model_path {
        let custom_models = state.coordinator.config.lock().await.custom_models.clone();
        let meta_dirs = if state.model_meta_dirs.is_empty() {
            crate::resource_scope::allowed_install_model_meta_dirs(None)
        } else {
            state.model_meta_dirs.as_ref().clone()
        };
        let path_buf = PathBuf::from(mp);
        Some(Arc::new(crate::engine::ModelNamesSnapshot::precompute(
            &path_buf,
            payload.model_name.as_deref(),
            &custom_models,
            &meta_dirs,
        )))
    } else {
        None
    };

    // 判断是否为嵌入向量模型（如 WeMM）
    let is_embedding = payload.is_embedding.unwrap_or_else(|| {
        let id_lower = payload.model_id.to_lowercase();
        let name_lower = payload.model_name.as_deref().unwrap_or("").to_lowercase();
        id_lower.contains("wemm") || id_lower.contains("embedding") || name_lower.contains("wemm") || name_lower.contains("embedding")
    });

    // 若当前存在活跃临时模型租约（如实时字幕 Hy-MT3-1.8B）且用户正在变更主语言默认模型，
    // 仅持久化 active_language_model 并刷新 restore_baseline 待租约释放后恢复，绝不打断活跃租约。
    let refreshed_restore_baseline = if !is_embedding {
        state
            .coordinator
            .arbiter
            .model_broker()
            .update_restore_baseline_if_temporary(
                current_model.clone(),
                crate::engine::LaunchProfile::default(),
            )
            .await
    } else {
        false
    };

    if !refreshed_restore_baseline {
        // 更新活跃模型内存锁（短持锁原子替换）
        let mut active_model = state.coordinator.active_model.lock().await;
        *active_model = model_path.clone();

        let mut active_model_name = state.coordinator.active_model_name.lock().await;
        *active_model_name = payload.model_name.clone();

        let mut active_model_names = state.coordinator.active_model_names.lock().await;
        *active_model_names = precomputed_snapshot;
    }

    let model_key = match &payload.source {
        Some(src) => format!("{}@{}", payload.model_id, src),
        None => payload.model_id.clone(),
    };

    // 持久化双槽位解耦配置：
    // 若为嵌入模型，只持久化 active_embedding_model，绝不改写 active_language_model；
    // 若为主语言模型，持久化 active_language_model。
    {
        let mut config = state.coordinator.config.lock().await;
        if is_embedding {
            config.active_embedding_model = Some(model_key);
        } else {
            config.active_language_model = Some(model_key);
        }
        if let Err(e) = config.save_to_disk() {
            warn!("持久化模型激活配置失败: {}", e);
        }
    }

    info!("模型已切换至: {} (名称: {:?})", current_model, payload.model_name);
    state.coordinator.notify_status_changed().await;
    Json(json!({
        "success": true,
        "currentModel": current_model
    }))
}

/// GET /api/models
/// 获取所有可用模型列表（S4：持短锁快照配置后立刻释放，并发只读扫盘经 ModelScanCoordinator singleflight 合并到 spawn_blocking）
async fn list_models(
    State(state): State<AppState>,
    Query(query): Query<ModelQuery>,
) -> impl IntoResponse {
    let (models_dir, custom_models, rev) = {
        let config = state.coordinator.config.lock().await;
        (
            config.models_dir.clone(),
            config.custom_models.clone(),
            state
                .custom_models_rev
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    };
    let mut models = state
        .model_scan_coordinator
        .scan_shared(models_dir, rev, custom_models)
        .await;
    if let Some(src) = query.source.as_deref() {
        models.retain(|m| m.get("source").and_then(|s| s.as_str()) == Some(src));
    }
    Json(models)
}

/// GET /api/models/meta?lang=zh-CN
/// 返回官方推荐模型元数据目录（model_{lang}.json 权威落点：engine build/extraResources/model）
/// desktop / 外部消费方一律经本端点查询模型信息，不再读取 desktop 侧 model_*.json
#[derive(Debug, Deserialize)]
pub struct ModelMetaQuery {
    pub lang: Option<String>,
}

fn resolve_model_meta_file(lang: &str, meta_dirs: &[PathBuf]) -> Option<PathBuf> {
    let file_name = format!("model_{}.json", lang);
    for dir in meta_dirs {
        let candidate = dir.join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // 语言缺省回退 zh-CN，保证桌面端始终可取到目录
    if lang != "zh-CN" {
        for dir in meta_dirs {
            let candidate = dir.join("model_zh-CN.json");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

async fn get_model_meta(
    State(state): State<AppState>,
    Query(query): Query<ModelMetaQuery>,
) -> impl IntoResponse {
    let lang = query
        .lang
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("zh-CN")
        .to_string();

    let Some(file_path) = resolve_model_meta_file(&lang, &state.model_meta_dirs) else {
        warn!("[API] 未找到模型元数据文件: lang={}", lang);
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("model metadata not found: {}", lang) })),
        )
            .into_response();
    };

    match std::fs::read_to_string(&file_path) {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) => Json(value).into_response(),
            Err(e) => {
                error!("[API] 模型元数据 JSON 解析失败: {:?} {}", file_path, e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "model metadata parse failed" })),
                )
                    .into_response()
            }
        },
        Err(e) => {
            error!("[API] 模型元数据读取失败: {:?} {}", file_path, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "model metadata read failed" })),
            )
                .into_response()
        }
    }
}

/// 规范化路径用于等价与父子包含比较（防 Windows 大小写/斜杠/`\\?\` 变体误判导致同目录误删）
fn normalize_path_for_compare(path: &std::path::Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if cfg!(windows) {
        PathBuf::from(stripped.replace('/', "\\").to_ascii_lowercase())
    } else {
        PathBuf::from(stripped)
    }
}

/// POST /api/engine/models-dir
/// 更新模型存放目录（S4：进程内写操作互斥锁 `try_lock_owned` + 独立 `tokio::spawn` 游离任务 + `spawn_blocking` RAII 锁管理；
/// 任何迁移失败立即中止配置切换并清理 `.part` 残留，保留源文件与旧 `models_dir`）
async fn update_models_dir(
    State(state): State<AppState>,
    Json(payload): Json<UpdateModelsDirReq>,
) -> impl IntoResponse {
    let Ok(op_guard) = state.models_dir_op_lock.clone().try_lock_owned() else {
        warn!("检测到并发模型目录变更/迁移操作，拒绝重入并返回 409");
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "success": false,
                "code": "MODELS_DIR_OP_IN_PROGRESS",
                "error": "Another models directory operation is currently in progress"
            })),
        );
    };

    let new_path = PathBuf::from(&payload.path);
    let state_bg = state.clone();

    // S4：游离任务独立执行完整迁移事务，即使客户端断连导致 handler future 被取消，
    // 仍能将当前原子事务收敛完毕并由 OwnedMutexGuard RAII 释放写锁。
    let task_handle = tokio::spawn(async move {
        let mut op_guard = op_guard;
        let old_path = {
            let config = state_bg.coordinator.config.lock().await;
            config.models_dir.clone()
        };

        // 创建新目录并做路径规范化校验（迁入 spawn_blocking，避免阻塞 Tokio worker）
        let old_for_prep = old_path.clone();
        let new_for_prep = new_path.clone();
        let prep_res = tokio::task::spawn_blocking(move || -> Result<(PathBuf, PathBuf, bool), String> {
            std::fs::create_dir_all(&new_for_prep)
                .map_err(|e| format!("[I18N:CREATE_DIR_FAILED|detail={}]", e))?;
            let old_norm = normalize_path_for_compare(&old_for_prep);
            let new_norm = normalize_path_for_compare(&new_for_prep);
            let is_different_dir = old_norm != new_norm;
            Ok((old_norm, new_norm, is_different_dir))
        })
        .await;

        let (old_norm, new_norm, is_different_dir) = match prep_res {
            Ok(Ok(v)) => v,
            Ok(Err(err_msg)) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "success": false, "error": err_msg })),
                );
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "success": false, "error": format!("models dir prep task failed: {}", e) })),
                );
            }
        };

        if is_different_dir
            && old_path.exists()
            && (new_norm.starts_with(&old_norm) || old_norm.starts_with(&new_norm))
        {
            warn!(
                "拒绝父子嵌套模型目录迁移: old={:?} new={:?}",
                old_path, new_path
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "success": false,
                    "code": "INVALID_MODELS_DIR_MIGRATION",
                    "error": "New models directory must not be a parent or child of the old models directory"
                })),
            );
        }

        let mut wemm_lock_guard = None;
        let mut wemm_maint_guard = None;
        let mut migrated_wemm_modules: Vec<String> = Vec::new();

        // 如果路径不同，先获取跨进程锁，再校验 FocusJob 并发门禁并执行 Copy-Verify 迁移
        if is_different_dir && old_path.exists() {
            // 0a. 固定锚点跨进程互斥锁 `{userData}/run/wemm-models.lock`
            let user_data_dir = PathBuf::from(&state_bg.coordinator.user_data_dir);
            let lock_res = tokio::task::spawn_blocking(move || {
                crate::engine::wemm_migration::acquire_wemm_models_lock(&user_data_dir, "migrate")
            })
            .await;
            match lock_res {
                Ok(Ok(guard)) => {
                    wemm_lock_guard = Some(guard);
                }
                Ok(Err(crate::engine::wemm_migration::WeMMModelsLockError::ActiveLock(reason))) => {
                    warn!("检测到活跃 wemm-models.lock，拒绝目录迁移: {}", reason);
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "success": false,
                            "code": "WEMM_MODELS_LOCKED",
                            "error": format!("Models directory is currently in use by another task: {}", reason)
                        })),
                    );
                }
                Ok(Err(crate::engine::wemm_migration::WeMMModelsLockError::AccessDenied(reason))) => {
                    warn!(
                        "无法判定 wemm-models.lock 持有进程存活状态 (ACCESS_DENIED)，保守拒绝目录迁移: {}",
                        reason
                    );
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "success": false,
                            "code": "WEMM_MODELS_LOCKED",
                            "error": format!("Unable to verify models lock holder liveness; migration conservatively rejected: {}", reason)
                        })),
                    );
                }
                Ok(Err(e)) => {
                    error!("获取 wemm-models.lock 失败: {}", e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "success": false,
                            "error": format!("Failed to acquire models migration lock: {}", e)
                        })),
                    );
                }
                Err(e) => {
                    error!("获取 wemm-models.lock 任务异常: {}", e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "success": false,
                            "error": format!("Failed to acquire models migration lock: {}", e)
                        })),
                    );
                }
            }

            // 0a-2. 进入进程内维护态门控，阻断迁移窗口期并发拉起常驻服务或新推理请求（防 TOCTOU）
            match state_bg.coordinator.wemm_runner.try_begin_maintenance() {
                Some(guard) => {
                    wemm_maint_guard = Some(guard);
                }
                None => {
                    warn!("检测到并发 WeMM 模型维护任务，拒绝目录迁移");
                    drop(wemm_lock_guard);
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "success": false,
                            "code": "WEMM_MODELS_LOCKED",
                            "error": "WeMM models directory is currently under another maintenance task; please retry later"
                        })),
                    );
                }
            }

            // 0b. 持锁内校验 FocusJob 并发门禁：Held / Revoking / ReclaimPending / Quarantined 均禁止迁移，返回 409
            let focus_state = state_bg.coordinator.arbiter.focus_state().await;
            if matches!(
                focus_state,
                crate::hardware::FocusLeaseState::Held { .. }
                    | crate::hardware::FocusLeaseState::Revoking { .. }
                    | crate::hardware::FocusLeaseState::ReclaimPending { .. }
                    | crate::hardware::FocusLeaseState::Quarantined { .. }
            ) {
                warn!(
                    "当前 VramArbiter 处于 {:?} 状态，拒绝模型目录迁移",
                    focus_state
                );
                drop(wemm_maint_guard);
                drop(wemm_lock_guard);
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "success": false,
                        "code": "WEMM_MIGRATION_CONFLICT",
                        "error": "FocusJob is currently active, revoking, or quarantined; retry migration after completion"
                    })),
                );
            }

            debug!("开始模型目录迁移: {:?} -> {:?}", old_path, new_path);

            // 1. 停止当前主引擎与 WeMM 常驻服务（释放 Windows 文件锁）
            if let Err(e) = state_bg.coordinator.guard.stop().await {
                warn!("停止引擎失败（继续迁移）: {}", e);
            }
            let mut reclaim_pids = state_bg
                .coordinator
                .wemm_runner
                .stop_resident_server(
                    crate::engine::WeMMServerSlot::Embed,
                    std::time::Duration::from_secs(5),
                )
                .await;
            reclaim_pids.extend(
                state_bg
                    .coordinator
                    .wemm_runner
                    .stop_resident_server(
                        crate::engine::WeMMServerSlot::Video,
                        std::time::Duration::from_secs(5),
                    )
                    .await,
            );

            // 1b. 若原状态为 IdleLease 或存在被停服的常驻 PID，必须完成显存回收实证将 Revoking 复位回 Free，防止状态机卡死在 Revoking
            if matches!(
                focus_state,
                crate::hardware::FocusLeaseState::IdleLease { .. }
            ) || !reclaim_pids.is_empty()
            {
                if let Err(e) = state_bg
                    .coordinator
                    .arbiter
                    .await_reclaim_or_quarantine(
                        reclaim_pids,
                        crate::hardware::SWAP_BARRIER_MS,
                        "update_models_dir",
                    )
                    .await
                {
                    warn!("迁移前回收 WeMM 常驻服务显存失败，中止目录迁移: {:?}", e);
                    drop(wemm_maint_guard);
                    drop(wemm_lock_guard);
                    state_bg.coordinator.notify_status_changed().await;
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "success": false,
                            "code": "WEMM_MIGRATION_CONFLICT",
                            "error": "WeMM resident service VRAM reclaim did not complete; models directory migration aborted"
                        })),
                    );
                }
            }

            // 2. 将 `op_guard` 移入 `spawn_blocking` 并串行执行 `_wemm/` Copy-Verify 与通用模型文件迁移，
            //    完成后归还 `op_guard`（若闭包 panic，OwnedMutexGuard 随栈展开自动释放，绝不死锁）。
            let old_for_mig = old_path.clone();
            let new_for_mig = new_path.clone();
            let mig_join = tokio::task::spawn_blocking(move || {
                let guard = op_guard;
                let wemm_res = crate::engine::wemm_migration::copy_verify_wemm_modules(
                    &old_for_mig,
                    &new_for_mig,
                );
                let modules = match wemm_res {
                    Ok(m) => m,
                    Err(e) => return (guard, Err(("WEMM_MIGRATION_FAILED", format!("WeMM models migration failed: {}", e)))),
                };
                if let Err(e) = migrate_model_files(&old_for_mig, &new_for_mig) {
                    let _ = cleanup_stale_model_temp_artifacts(&new_for_mig);
                    let _ = std::fs::remove_file(old_for_mig.join("_wemm").join(".migrating"));
                    return (
                        guard,
                        Err((
                            "MODELS_MIGRATION_FAILED",
                            format!("Models file migration failed: {}", e),
                        )),
                    );
                }
                (guard, Ok(modules))
            })
            .await;

            match mig_join {
                Ok((returned_guard, Ok(modules))) => {
                    op_guard = returned_guard;
                    migrated_wemm_modules = modules;
                }
                Ok((returned_guard, Err((code, msg)))) => {
                    op_guard = returned_guard;
                    error!("模型目录迁移失败，已中止配置切换并保留旧目录与源文件: code={} err={}", code, msg);
                    drop(wemm_maint_guard);
                    drop(wemm_lock_guard);
                    drop(op_guard);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "success": false,
                            "code": code,
                            "error": msg
                        })),
                    );
                }
                Err(e) => {
                    error!("模型目录迁移 blocking 任务异常终止（写锁已由 RAII 释放）: {}", e);
                    drop(wemm_maint_guard);
                    drop(wemm_lock_guard);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "success": false,
                            "code": "MODELS_MIGRATION_FAILED",
                            "error": format!("Migration task execution failed: {}", e)
                        })),
                    );
                }
            }
        }

        // 3. 更新并持久化配置（必须在删除旧 `_wemm` 目录前完成切换）
        {
            let mut config = state_bg.coordinator.config.lock().await;
            config.models_dir = new_path.clone();
            let data_dir = config.data_dir.clone();
            if !data_dir.as_os_str().is_empty() {
                let store = crate::config::ConfigStore::new(data_dir);
                if let Err(e) = store.save(&config) {
                    config.models_dir = old_path.clone();
                    error!("持久化模型目录配置失败，已回滚内存配置并保留旧目录以防数据丢失: {}", e);
                    if is_different_dir {
                        let _ = std::fs::remove_file(old_path.join("_wemm").join(".migrating"));
                    }
                    drop(wemm_maint_guard);
                    drop(wemm_lock_guard);
                    drop(op_guard);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "success": false,
                            "error": format!("Failed to persist models directory config: {}", e)
                        })),
                    );
                }
            }
        }

        // 3b. 配置成功切换后，清理旧目录 `_wemm/{module}` 与 `.migrating` 标记并释放锁
        if is_different_dir && !migrated_wemm_modules.is_empty() {
            let old_for_clean = old_path.clone();
            let mods_for_clean = migrated_wemm_modules.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::engine::wemm_migration::finalize_wemm_migration_cleanup(
                    &old_for_clean,
                    &mods_for_clean,
                );
            })
            .await;
        } else if is_different_dir {
            let old_mig_marker = old_path.join("_wemm").join(".migrating");
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_file(old_mig_marker);
            })
            .await;
        }
        drop(wemm_maint_guard);
        drop(wemm_lock_guard);
        drop(op_guard);
        state_bg.coordinator.notify_status_changed().await;

        // 4. 通过 ModelScanCoordinator 异步扫描新目录（严禁在 Tokio worker 同步扫盘）
        let (custom_models, rev) = {
            let config = state_bg.coordinator.config.lock().await;
            (
                config.custom_models.clone(),
                state_bg
                    .custom_models_rev
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
        };
        let models = state_bg
            .model_scan_coordinator
            .rescan_trailing(new_path, rev, custom_models)
            .await;
        let downloaded_count = models
            .iter()
            .filter(|m| m.get("isDownloaded").and_then(|v| v.as_bool()) == Some(true))
            .count();

        info!("模型目录更新完成，发现已下载模型: {}", downloaded_count);

        (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "scannedModelsCount": downloaded_count
            })),
        )
    });

    match task_handle.await {
        Ok(resp) => resp,
        Err(e) => {
            error!("模型目录更新后台任务异常终止: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "success": false,
                    "error": format!("models dir update task panicked: {}", e)
                })),
            )
        }
    }
}

/// 迁移模型文件（支持 models-- 与 hub/models 目录树及根目录 .gguf 完整迁移，1:1 移植 Desktop 逻辑）
fn migrate_model_files(old_dir: &std::path::Path, new_dir: &std::path::Path) -> std::io::Result<()> {
    // 1. 迁移 models-- 开头的目录（HuggingFace 规范树）
    if let Ok(entries) = std::fs::read_dir(old_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = entry.file_name();
            let name_str = file_name.to_string_lossy();
            if path.is_dir() && name_str.starts_with("models--") {
                let target = new_dir.join(&*name_str);
                robust_move_or_copy_dir(&path, &target)?;
            }
        }
    }

    // 2. 迁移 hub/models 目录（ModelScope 规范树）
    let old_ms_dir = old_dir.join("hub").join("models");
    if old_ms_dir.exists() {
        let new_ms_dir = new_dir.join("hub").join("models");
        std::fs::create_dir_all(&new_ms_dir)?;
        if let Ok(orgs) = std::fs::read_dir(&old_ms_dir) {
            for org in orgs.flatten() {
                let org_path = org.path();
                if org_path.is_dir() {
                    let org_name = org.file_name();
                    let target_org = new_ms_dir.join(&org_name);
                    std::fs::create_dir_all(&target_org)?;
                    if let Ok(repos) = std::fs::read_dir(&org_path) {
                        for repo in repos.flatten() {
                            let repo_path = repo.path();
                            if repo_path.is_dir() {
                                let target_repo = target_org.join(repo.file_name());
                                robust_move_or_copy_dir(&repo_path, &target_repo)?;
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. 迁移根目录下孤立平铺的 .gguf 文件
    let old_ggufs = collect_all_ggufs(old_dir);
    for (old_path, file_name) in old_ggufs {
        if !old_path.exists() {
            continue; // 已在上述目录迁移中移走
        }
        let new_file_path = new_dir.join(&file_name);

        if new_file_path.exists() {
            let old_size = std::fs::metadata(&old_path).map(|m| m.len()).unwrap_or(0);
            let new_size = std::fs::metadata(&new_file_path).map(|m| m.len()).unwrap_or(0);
            if old_size == new_size && old_size > 0 {
                debug!("跳过已存在文件: {}", file_name);
                std::fs::remove_file(&old_path).ok();
                continue;
            }
        }

        debug!("迁移平铺模型文件: {} -> {:?}", file_name, new_file_path);
        robust_move_or_copy_file(&old_path, &new_file_path)?;
    }

    Ok(())
}

/// 目录树的健壮移动或复制（同盘秒移，异盘递归复制+核验大小+删除源）
fn robust_move_or_copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if !src.exists() {
        return Ok(());
    }
    // 尝试直接 rename（同盘秒移）
    if std::fs::rename(src, dst).is_ok() {
        debug!("同盘秒移目录成功: {:?} -> {:?}", src, dst);
        return Ok(());
    }

    // 异盘：递归复制并校验
    copy_dir_recursive(src, dst)?;
    std::fs::remove_dir_all(src)?;
    debug!("异盘迁移目录成功并已清理源: {:?}", src);
    Ok(())
}

/// 递归复制目录
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target_path)?;
        } else {
            robust_move_or_copy_file(&entry.path(), &target_path)?;
        }
    }
    Ok(())
}

/// 单文件的健壮移动或复制（S4：异盘复制先写目标目录 `.<filename>.<pid>.part` → 核验大小 → 原子 rename → 删源；
/// 任何失败清理 `.part` 且保留源文件不丢数据）
fn robust_move_or_copy_file(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    cross_volume_copy_atomic(src, dst)
}

/// 异盘原子复制：`src -> .<filename>.<pid>.part` → 核验字节大小 → 原子 rename 到 `dst` → 删除 `src`。
/// 失败时自动清理 `.part` 残留并完整保留 `src`。
fn cross_volume_copy_atomic(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "model".to_string());
    let tmp_part = parent.join(format!(".{}.{}.part", file_name, std::process::id()));

    let src_size = std::fs::metadata(src)?.len();
    if let Err(e) = std::fs::copy(src, &tmp_part) {
        let _ = std::fs::remove_file(&tmp_part);
        return Err(e);
    }
    let tmp_size = match std::fs::metadata(&tmp_part) {
        Ok(m) => m.len(),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_part);
            return Err(e);
        }
    };
    if src_size != tmp_size {
        let _ = std::fs::remove_file(&tmp_part);
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("copied file size mismatch: {} != {}", src_size, tmp_size),
        ));
    }

    // 落盘刷盘后再执行原子替换（防断电/崩溃后 dst 为空文件而 src 已被删）
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&tmp_part) {
        let _ = f.sync_all();
    }

    // std::fs::rename 在 Windows 上通过 ReplaceIfExists 原子覆盖已存在目标；
    // 遇杀软/索引器短暂 sharing violation 时短暂退避重试，严禁先 remove_file(dst) 破坏原子性
    let mut last_rename_err = None;
    for delay_ms in [0u64, 50, 150] {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match std::fs::rename(&tmp_part, dst) {
            Ok(()) => {
                last_rename_err = None;
                break;
            }
            Err(e) => {
                last_rename_err = Some(e);
            }
        }
    }
    if let Some(rename_err) = last_rename_err {
        let _ = std::fs::remove_file(&tmp_part);
        return Err(rename_err);
    }

    std::fs::remove_file(src)?;
    Ok(())
}

/// POST /api/models/rescan
/// 重新扫描当前模型目录（S4：释放 config 锁后经 ModelScanCoordinator 尾随重扫，确保反映最新磁盘状态）
async fn rescan_models(State(state): State<AppState>) -> impl IntoResponse {
    let (models_dir, custom_models, rev) = {
        let config = state.coordinator.config.lock().await;
        (
            config.models_dir.clone(),
            config.custom_models.clone(),
            state
                .custom_models_rev
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    };
    let models = state
        .model_scan_coordinator
        .rescan_trailing(models_dir, rev, custom_models)
        .await;
    debug!("重新扫描模型目录，发现 {} 个模型", models.len());
    Json(models)
}

/// GET /api/engine/thinking
/// 读取全局模型思考模式开关（持久化于 config.json）
async fn get_thinking_mode(
    State(state): State<AppState>,
) -> impl IntoResponse {
    let config = state.coordinator.config.lock().await;
    Json(json!({ "enableThinking": config.enable_thinking }))
}

/// POST /api/engine/thinking
/// 设置全局模型思考模式开关并持久化（下次启动 llama-server 时生效）
async fn set_thinking_mode(
    State(state): State<AppState>,
    Json(payload): Json<SetThinkingReq>,
) -> impl IntoResponse {
    let mut config = state.coordinator.config.lock().await;
    config.enable_thinking = payload.enable_thinking;
    let data_dir = config.data_dir.clone();
    let store = crate::config::ConfigStore::new(data_dir);
    if let Err(e) = store.save(&config) {
        error!("持久化思考模式开关失败: {}", e);
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "success": false, "error": e.to_string() })));
    }
    debug!("已持久化模型思考模式开关: enable_thinking={}", payload.enable_thinking);
    (StatusCode::OK, Json(json!({ "success": true, "enableThinking": config.enable_thinking })))
}

/// POST /api/engine/params
/// 更新引擎运行时启动参数并持久化（支持 `ctx_size=0` 清除覆写以恢复默认推荐窗口）
async fn update_params(
    State(state): State<AppState>,
    Json(payload): Json<UpdateParamsReq>,
) -> impl IntoResponse {
    let mut config = state.coordinator.config.lock().await;
    let data_dir = config.data_dir.clone();

    // 更新配置中的参数
    if let Some(layers) = payload.n_gpu_layers {
        config.custom_gpu_layers = Some(layers);
    }
    if let Some(ctx) = payload.ctx_size {
        config.custom_context_window = if ctx == 0 { None } else { Some(ctx) };
    }

    let store = crate::config::ConfigStore::new(data_dir);
    if let Err(e) = store.save(&config) {
        error!("持久化引擎参数失败: {}", e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": e.to_string() })),
        );
    }

    debug!(
        "更新并持久化引擎参数: gpu_layers={:?}, ctx_size={:?}",
        payload.n_gpu_layers, config.custom_context_window
    );

    (
        StatusCode::OK,
        Json(json!({
            "success": true,
            "ctx_size": config.custom_context_window,
            "n_gpu_layers": config.custom_gpu_layers,
        })),
    )
}

/// POST /api/models/params
/// 保存特定模型的专属启动配置至 config.json
async fn save_model_params(
    State(state): State<AppState>,
    Json(payload): Json<SaveModelParamsReq>,
) -> impl IntoResponse {
    let mut config = state.coordinator.config.lock().await;
    let data_dir = config.data_dir.clone();
    config.model_custom_params.insert(payload.model_id.clone(), payload.params);
    let store = crate::config::ConfigStore::new(data_dir);
    if let Err(e) = store.save(&config) {
        error!("持久化模型专属参数失败 [{}]: {}", payload.model_id, e);
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "success": false, "error": e.to_string() })));
    }
    debug!("已成功持久化保存模型专属参数 [{}] 至 config.json", payload.model_id);
    (StatusCode::OK, Json(json!({ "success": true })))
}

/// GET /api/models/params
/// 查询特定模型的专属启动配置与推荐配置 (SSOT)
async fn get_model_params(
    State(state): State<AppState>,
    Query(query): Query<GetModelParamsQuery>,
) -> impl IntoResponse {
    let (found, preferred_backend) = {
        let config = state.coordinator.config.lock().await;
        (
            config.model_custom_params.get(&query.model_id).cloned(),
            config.preferred_backend.clone(),
        )
    };

    // 探测硬件与当前介质池
    let mut resources = match state.coordinator.hardware.detect(false).await {
        Ok(r) => r,
        Err(e) => {
            warn!("获取推荐参数时硬件探测失败: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": format!("[I18N:HARDWARE_DETECT_FAILED|detail={}]", e) })),
            )
                .into_response();
        }
    };

    // 运行态自占用回补 (Self-Allocation Compensation)
    let is_running_this_model = if query.model_id.trim().is_empty() {
        false
    } else {
        let running = state.coordinator.running_model.lock().await;
        let active_name = state.coordinator.active_model_name.lock().await;
        active_name.as_deref().map(|n| n.eq_ignore_ascii_case(&query.model_id)).unwrap_or(false)
            || running.as_deref().map(|r| {
                let r_stem = std::path::Path::new(r).file_stem().and_then(|s| s.to_str()).unwrap_or("");
                r_stem.eq_ignore_ascii_case(&query.model_id) || r == &query.model_id
            }).unwrap_or(false)
    };

    if is_running_this_model {
        if let Some(ref last_params) = *state.coordinator.last_runtime_params.lock().await {
            let self_allocated_gb = last_params.fixed_overhead_gb + (last_params.usable_memory_gb - last_params.fixed_overhead_gb).max(0.0) * (last_params.ctx_size as f64 / last_params.budget_ctx.max(1) as f64).min(1.0);
            if last_params.is_cpu_mode {
                let total_ram_mb = resources.memory.total_mb;
                let avail_ram_mb = resources.memory.available_mb;
                let self_ram_mb = (self_allocated_gb * 1024.0) as u64;
                // 系统可用内存上限物理受限于总内存，不可在此提前二次扣除 reserve_mb 导致失真
                resources.memory.available_mb = (avail_ram_mb + self_ram_mb).min(total_ram_mb);
            } else if let Some(gpu) = resources.gpus.iter_mut().find(|g| !g.is_integrated) {
                let total_mb = gpu.memory_mb;
                let free_mb = gpu.memory_free_mb.unwrap_or(total_mb);
                let self_mb = (self_allocated_gb * 1024.0) as u64;
                let max_usable_mb = total_mb.saturating_sub(1536);
                gpu.memory_free_mb = Some((free_mb + self_mb).min(max_usable_mb));
            }
        }
    }

    let selected_engine = state.coordinator.scheduler.select_engine(&resources, preferred_backend.as_deref()).await.ok();
    let tier = selected_engine.as_ref().map(|e| e.tier.clone()).unwrap_or_else(|| resources.best_acceleration_tier.clone());
    let backend_str = tier.as_str();

    match state.coordinator.resolve_model_info(&query.model_id).await {
        Ok(model_info) => {
            let file_exists = model_info.is_downloaded;
            let params = ParamBuilder::compute(&resources, &model_info, backend_str);
            let recommended = params.to_recommended_json();
            let budget = if file_exists {
                serde_json::json!({
                    "budget_ctx": params.budget_ctx,
                    "max_train_ctx": params.max_train_ctx,
                    "usable_memory_gb": params.usable_memory_gb,
                    "fixed_overhead_gb": params.fixed_overhead_gb,
                    "tier": backend_str
                })
            } else {
                serde_json::Value::Null
            };
            Json(json!({
                "success": true,
                "params": found,
                "recommended": recommended,
                "budget": budget
            }))
            .into_response()
        }
        Err(e) => {
            warn!("resolve_model_info 失败: {}", e);
            Json(json!({
                "success": true,
                "params": found,
                "recommended": serde_json::json!({
                    "n_gpu_layers": -1,
                    "threads": 4,
                    "ctx_size": 4096,
                    "batch_size": 512,
                    "ubatch_size": 256,
                    "cache_type_k": "f16",
                    "cache_type_v": "f16",
                    "parallel": 1,
                    "enableVision": true,
                    "enableDraft": true,
                    "draftMaxTokens": 6
                }),
                "budget": serde_json::Value::Null
            }))
            .into_response()
        }
    }
}

/// POST /api/models/custom/add
/// 自由添加任意模型：解析 URL → 网络嗅探（主模型大小 + 同目录最小投影大小，不下载）
/// → 持久化至 config.json → 返回标准 ModelItem 结构供前端立即展示
async fn add_custom_model(
    State(state): State<AppState>,
    Json(payload): Json<AddCustomModelReq>,
) -> impl IntoResponse {
    // 1. 解析 URL（不支持的形态直接 400 返回原因）
    let parsed = match custom_model::parse_model_url(&payload.url) {
        Ok(p) => p,
        Err(e) => {
            warn!("自由添加模型 URL 解析失败: {} ({})", e, payload.url);
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "success": false, "error": e })),
            );
        }
    };
    let resolve_url = custom_model::build_resolve_url(&parsed);
    let quant = extract_quant_tag_from_name(&parsed.file_name);

    // 2. 网络嗅探：复用代理安全共享 HTTP 客户端池，探测失败不阻断添加流程
    let client = shared_http_client();
    let (main_size, mmproj) = custom_model::sniff_model(&client, &parsed, &resolve_url).await;
    debug!(
        "嗅探自定义模型完成: {} 主模型={:?} 投影={:?}",
        parsed.file_name, main_size, mmproj
    );

    // 3. 构造条目并持久化（同 ID 覆盖旧条目）；S4：释放 config 锁后再于 spawn_blocking 判定磁盘存在性
    let entry = custom_model::build_entry(&parsed, resolve_url, quant, main_size, mmproj);
    let models_dir = {
        let mut config = state.coordinator.config.lock().await;
        let data_dir = config.data_dir.clone();
        if let Some(existing) = config.custom_models.iter_mut().find(|m| m.id == entry.id) {
            *existing = entry.clone();
        } else {
            config.custom_models.push(entry.clone());
        }
        let store = crate::config::ConfigStore::new(data_dir);
        if let Err(e) = store.save(&config) {
            error!("持久化自定义模型失败 [{}]: {}", entry.id, e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": e.to_string() })),
            );
        }
        state
            .custom_models_rev
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        config.models_dir.clone()
    };
    let expected_name_lower = entry.file_name.to_lowercase();
    let disk_hit = tokio::task::spawn_blocking(move || {
        collect_all_ggufs(&models_dir)
            .into_iter()
            .find(|(_, n)| n.to_lowercase() == expected_name_lower)
            .map(|(p, _)| p.to_string_lossy().to_string())
    })
    .await
    .unwrap_or(None);
    info!("已成功持久化自定义模型 [{}] total_size={:?}", entry.id, entry.total_size);

    // 4. 返回标准 ModelItem JSON 供前端立即入列
    let model_json = custom_model::entry_to_model_json(&entry, disk_hit.is_some(), disk_hit.as_deref());
    (
        StatusCode::OK,
        Json(json!({ "success": true, "model": model_json })),
    )
}

/// 判断待删除/移除的模型 ID 是否命中了指定的激活槽位（支持带@来源后缀、不同大小写或 repo/quant 片段匹配，禁止跨 owner/变体/量化/来源误判）
pub(crate) fn is_model_matching_active(model_id: &str, active_slot: Option<&str>) -> bool {
    let Some(active) = active_slot else { return false; };
    let (target_raw, target_source) = split_known_source_suffix(model_id);
    let (active_raw, active_source) = split_known_source_suffix(active);
    if let (Some(ts), Some(asrc)) = (target_source, active_source) {
        if ts != asrc {
            return false;
        }
    }

    let target_id = target_raw.to_lowercase();
    let act_id = active_raw.to_lowercase();
    if act_id == target_id {
        return true;
    }

    let target_identity = extract_structured_repo_identity_from_id(&target_id)
        .or_else(|| extract_structured_repo_identity_from_path(&target_id));
    let active_identity = extract_structured_repo_identity_from_id(&act_id)
        .or_else(|| extract_structured_repo_identity_from_path(&act_id));
    if has_conflicting_structured_identity(&target_identity, &active_identity) {
        return false;
    }

    if let (Some(tq), Some(aq)) = (
        extract_quant_from_id_or_path(&target_id),
        extract_quant_from_id_or_path(&act_id),
    ) {
        if tq != aq {
            return false;
        }
    }

    let target_tail_raw = target_id
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    let target_tail = target_tail_raw
        .strip_suffix("-gguf")
        .unwrap_or(target_tail_raw);
    let target_tail_sep_norm = target_tail.replace(['_', '.'], "-");
    let act_id_sep_norm = act_id.replace(['_', '.'], "-");
    !target_tail.is_empty()
        && (act_id.contains(target_tail) || act_id_sep_norm.contains(&target_tail_sep_norm))
}

/// 判断运行态记录的模型路径/标识是否指向待删除的模型文件或其所在目录。
/// 遵循 ADR-0022 路径同源纪律：物理路径比对优先通过操作系统原生 `std::fs::canonicalize`
/// 完成真实路径等价判断（原生处理 Windows 盘符大小写、8.3 短路径、符号链接），禁止手工 `/` 替换。
fn is_running_model_in_dir(
    candidate: &str,
    model_id: &str,
    model_file: &std::path::Path,
    canonical_file: Option<&std::path::Path>,
    model_dir: &std::path::Path,
    canonical_dir: Option<&std::path::Path>,
) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return false;
    }

    let cand_path = std::path::Path::new(trimmed);

    // 1. 优先走操作系统原生 canonicalize 比对（同源真实 PathBuf）
    if let Ok(cand_canon) = std::fs::canonicalize(cand_path) {
        if let Some(cf) = canonical_file {
            if cand_canon == cf {
                return true;
            }
        }
        if let Some(cd) = canonical_dir {
            if cand_canon.starts_with(cd) {
                return true;
            }
        }
    }

    // 2. 文件已被移走或尚未落盘时的原生 Path 同源兜底（Windows 仅容忍大小写与末尾分隔符，不改写分隔符）
    if cand_path == model_file || cand_path.starts_with(model_dir) {
        return true;
    }
    #[cfg(windows)]
    {
        let trim_sep = |s: &str| s.trim_end_matches(['\\', '/']).to_lowercase();
        let cand_l = trim_sep(trimmed);
        let file_l = trim_sep(&model_file.to_string_lossy());
        let dir_l = trim_sep(&model_dir.to_string_lossy());
        if cand_l == file_l
            || cand_l == dir_l
            || cand_l.starts_with(&format!("{}\\", dir_l))
        {
            return true;
        }
    }

    // 3. 若 candidate 存的是逻辑模型 ID（而非磁盘路径），通过激活模型匹配规则兜底
    if !trimmed.contains('\\') && !trimmed.contains('/') {
        return is_model_matching_active(model_id, Some(trimmed));
    }

    false
}

/// POST /api/models/delete
/// 删除指定模型所在目录（含 GGUF 文件与附属文件），或经封闭白名单删除内部 WeMM 模型子目录（需鉴权 + Free 租约门禁）
async fn delete_model(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<DeleteModelReq>,
) -> impl IntoResponse {
    let model_id_opt = payload
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let target_subdir_opt = payload
        .target_subdir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let local_path_non_empty = payload
        .local_path
        .as_deref()
        .map(str::trim)
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    // 强制 XOR 互斥校验：modelId 与 targetSubdir 必须且只能传其一，且 targetSubdir 禁止与 localPath 共存
    match (&model_id_opt, &target_subdir_opt) {
        (Some(_), Some(_)) | (None, None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "success": false,
                    "code": "INVALID_DELETE_REQUEST",
                    "error": "Exactly one of modelId or targetSubdir must be provided"
                })),
            );
        }
        (None, Some(_)) if local_path_non_empty => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "success": false,
                    "code": "INVALID_DELETE_REQUEST",
                    "error": "targetSubdir and localPath are mutually exclusive"
                })),
            );
        }
        (None, Some(subdir)) => {
            // 1. 强鉴权：`_wemm/*` 删除必须携带有效 X-Firefly-Engine-Token
            let token = headers
                .get(crate::engine::ENGINE_TOKEN_HEADER)
                .and_then(|v| v.to_str().ok());
            if let Err(err) = state.coordinator.wemm_runner.verify_token(token) {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "success": false,
                        "code": err.error_code(),
                        "error": err.message()
                    })),
                );
            }

            // 2. 封闭枚举白名单：仅允许 `_wemm/av_embed` 与 `_wemm/av_video`
            let slot_opt = match subdir.as_str() {
                "_wemm/av_embed" => Some(crate::engine::WeMMServerSlot::Embed),
                "_wemm/av_video" => Some(crate::engine::WeMMServerSlot::Video),
                _ => None,
            };
            let Some(slot) = slot_opt else {
                warn!("拒绝非法 targetSubdir 删除请求: {}", subdir);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "success": false,
                        "code": "INVALID_TARGET_SUBDIR",
                        "error": format!("Unsupported targetSubdir: {}", subdir)
                    })),
                );
            };

            // 3. 获取固定锚点跨进程互斥锁，防止与 Desktop 下载或目录迁移并发冲突
            let user_data_dir = PathBuf::from(&state.coordinator.user_data_dir);
            let _wemm_lock_guard = match crate::engine::wemm_migration::acquire_wemm_models_lock(
                &user_data_dir,
                "delete",
            ) {
                Ok(guard) => guard,
                Err(crate::engine::wemm_migration::WeMMModelsLockError::ActiveLock(reason))
                | Err(crate::engine::wemm_migration::WeMMModelsLockError::AccessDenied(reason)) => {
                    warn!("检测到活跃 wemm-models.lock，拒绝删除 {}: {}", subdir, reason);
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "success": false,
                            "code": "WEMM_MODELS_LOCKED",
                            "error": format!("Models directory is currently in use by another task: {}", reason)
                        })),
                    );
                }
                Err(e) => {
                    error!("删除 {} 时获取 wemm-models.lock 失败: {}", subdir, e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "success": false,
                            "error": format!("Failed to acquire models lock: {}", e)
                        })),
                    );
                }
            };

            // 3b. 进入进程内维护态门控，阻断删除窗口期并发拉起常驻服务或新推理请求（防 TOCTOU）
            let Some(_wemm_maint_guard) = state.coordinator.wemm_runner.try_begin_maintenance()
            else {
                warn!("检测到并发 WeMM 模型维护任务，拒绝删除 {}", subdir);
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "success": false,
                        "code": "WEMM_MODELS_LOCKED",
                        "error": "WeMM models directory is currently under another maintenance task; please retry later"
                    })),
                );
            };

            // 4. 锁内租约门禁：必须处于 FocusLeaseState::Free 才允许删除 WeMM 模型目录
            let focus_state = state.coordinator.arbiter.focus_state().await;
            if focus_state != crate::hardware::FocusLeaseState::Free {
                warn!(
                    "拒绝在非 Free 租约态 ({:?}) 下删除 WeMM 模型目录: {}",
                    focus_state, subdir
                );
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "success": false,
                        "code": "WEMM_LEASE_BUSY",
                        "error": "WeMM has an active lease or is reclaiming; models directory deletion is blocked"
                    })),
                );
            }

            // 5. 停止对应槽位常驻服务以释放 Windows 文件锁（无常驻实例时为 no-op）
            let _ = state
                .coordinator
                .wemm_runner
                .stop_resident_server(slot, std::time::Duration::from_secs(5))
                .await;

            let models_dir = {
                let config = state.coordinator.config.lock().await;
                config.models_dir.clone()
            };

            // 6. 精确拼装白名单目标目录（不经 collect_all_ggufs），校验非符号链接后直接清理
            let wemm_root = models_dir.join("_wemm");
            let target_dir = match subdir.as_str() {
                "_wemm/av_embed" => wemm_root.join("av_embed"),
                "_wemm/av_video" => wemm_root.join("av_video"),
                _ => unreachable!(),
            };

            if wemm_root
                .symlink_metadata()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
                || target_dir
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
            {
                warn!("拒绝删除符号链接目标目录: {:?}", target_dir);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "success": false,
                        "code": "INVALID_TARGET_SUBDIR",
                        "error": "Target models directory must not be a symbolic link"
                    })),
                );
            }

            if !target_dir.exists() {
                debug!("WeMM 目标子目录已不存在，幂等返回成功: {:?}", target_dir);
                return (StatusCode::OK, Json(json!({ "success": true })));
            }

            let target_for_rm = target_dir.clone();
            let rm_res = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&target_for_rm))
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
                .and_then(|r| r);
            match rm_res {
                Ok(_) => {
                    info!("已删除 WeMM 模型子目录: {:?}", target_dir);
                    drop(_wemm_maint_guard);
                    drop(_wemm_lock_guard);
                    state.coordinator.notify_status_changed().await;
                    return (StatusCode::OK, Json(json!({ "success": true })));
                }
                Err(e) => {
                    error!("删除 WeMM 模型子目录失败 [{:?}]: {}", target_dir, e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "success": false, "error": e.to_string() })),
                    );
                }
            }
        }
        (Some(_), None) => {}
    }

    let model_id = model_id_opt.unwrap();
    debug!("删除模型: {} localPath: {:?}", model_id, payload.local_path);

    let models_dir = {
        let mut config = state.coordinator.config.lock().await;
        let models_dir = config.models_dir.clone();
        // 清理自定义模型条目与专属参数（普通模型无对应条目时为无操作）
        config.custom_models.retain(|m| m.id != model_id);
        config.model_custom_params.remove(&model_id);

        // 同步清空激活槽位（语言模型或嵌入模型槽位若指向被删除模型，同步置空）
        if is_model_matching_active(&model_id, config.active_language_model.as_deref()) {
            debug!("待删除模型处于 active_language_model 激活槽位，清空配置槽位");
            config.active_language_model = None;
        }
        if is_model_matching_active(&model_id, config.active_embedding_model.as_deref()) {
            debug!("待删除模型处于 active_embedding_model 激活槽位，清空配置槽位");
            config.active_embedding_model = None;
        }

        let data_dir = config.data_dir.clone();
        let store = crate::config::ConfigStore::new(data_dir);
        if let Err(e) = store.save(&config) {
            error!("持久化配置失败 [{}]: {}", model_id, e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": e.to_string() })),
            );
        }
        state
            .custom_models_rev
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        models_dir
    };

    // 定位模型所在目录：优先 localPath，其次经 find_model_file 按 owner/repo + 量化精准匹配，严禁跨 owner 误删
    let model_file: Option<PathBuf> = payload
        .local_path
        .as_ref()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            let found_ggufs = collect_all_ggufs(&models_dir);
            find_model_file(&model_id, &models_dir, &found_ggufs)
        });

    let Some(model_file) = model_file else {
        warn!("未找到模型 [{}] 对应的文件，已清理配置条目", model_id);
        return (StatusCode::OK, Json(json!({ "success": true })));
    };

    // 模型所在目录 = 模型文件的父目录（如 .../models/hub/models/unsloth/Qwen3.5-0.8B-GGUF）
    let Some(model_dir) = model_file.parent().map(|p| p.to_path_buf()) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": "[I18N:MODEL_DIR_NOT_LOCATED]" })),
        );
    };

    // 安全防线：常规删除路径严禁旁路触及 `<models_dir>/_wemm` 内部子目录
    let wemm_root_norm = normalize_path_for_compare(&models_dir.join("_wemm"));
    let model_dir_norm = normalize_path_for_compare(&model_dir);
    if model_dir_norm.starts_with(&wemm_root_norm) {
        warn!(
            "拒绝通过常规删除路径旁路删除 WeMM 内部目录: {:?}",
            model_dir
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "success": false,
                "code": "INVALID_DELETE_REQUEST",
                "error": "WeMM models directory must be deleted via the targetSubdir allowlist channel"
            })),
        );
    }

    // 安全防线：仅允许删除模型目录内部的路径，且目录必须包含 .gguf 文件
    let canonical_dir = std::fs::canonicalize(&model_dir).map_err(|e| e.to_string()).ok();
    let within_models = std::fs::canonicalize(&models_dir)
        .ok()
        .zip(canonical_dir.as_ref())
        .map(|(root, dir)| dir.starts_with(&root))
        .unwrap_or(false);
    let has_gguf = collect_all_ggufs(&model_dir).is_empty() == false;
    if !within_models || !has_gguf {
        error!("拒绝删除模型目录 [{}]：越界或不含 GGUF 文件", model_dir.display());
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "success": false, "error": "[I18N:MODEL_DELETE_REJECTED]" })),
        );
    }

    // 若删除的模型当前正在运行中（同时检查主语言模型 running_model/active_model 与独立向量模型 running_embedding_model），
    // 必须先停止对应服务以释放 Windows 进程文件锁，避免模型已删除但首页仍显示「停止服务」。
    let canonical_file = std::fs::canonicalize(&model_file).ok();
    let is_lang_model_running = {
        let running_model = state.coordinator.running_model.lock().await;
        let active_model = state.coordinator.active_model.lock().await;
        let hit_running = running_model.as_deref().map_or(false, |cur| {
            is_running_model_in_dir(
                cur,
                &model_id,
                &model_file,
                canonical_file.as_deref(),
                &model_dir,
                canonical_dir.as_deref(),
            )
        });
        let hit_active = active_model.as_deref().map_or(false, |cur| {
            is_running_model_in_dir(
                cur,
                &model_id,
                &model_file,
                canonical_file.as_deref(),
                &model_dir,
                canonical_dir.as_deref(),
            )
        });
        hit_running || hit_active
    };

    let is_embedding_model_running = {
        let running_emb = state.coordinator.running_embedding_model.lock().await;
        running_emb.as_deref().map_or(false, |cur| {
            is_running_model_in_dir(
                cur,
                &model_id,
                &model_file,
                canonical_file.as_deref(),
                &model_dir,
                canonical_dir.as_deref(),
            )
        })
    };

    if is_lang_model_running {
        let proc_status = state.coordinator.guard.status().await;
        if proc_status == crate::engine::ProcessStatus::Running
            || proc_status == crate::engine::ProcessStatus::Starting
        {
            debug!("被删除的主语言模型当前正在运行中，先停止引擎服务以释放文件句柄: {}", model_dir.display());
            if let Err(e) = state.coordinator.stop_service().await {
                warn!("停止运行中引擎服务遇到错误（继续尝试删除）: {}", e);
            }
        }
    } else if is_embedding_model_running {
        debug!("被删除的向量嵌入模型当前正在运行中，先停止向量 Worker 以释放文件句柄: {}", model_dir.display());
        if let Err(e) = state.coordinator.stop_embedding_worker().await {
            warn!("停止运行中向量 Worker 遇到错误（继续尝试删除）: {}", e);
        }
    }

    // 重置内存中的主语言模型运行态字段（避免旧模型名残留在首页或下次启动）
    if is_lang_model_running {
        *state.coordinator.active_model.lock().await = None;
        *state.coordinator.active_model_name.lock().await = None;
        *state.coordinator.active_model_names.lock().await = None;
        debug!("已重置运行态 active_model / active_model_name / active_model_names");
    }

    match std::fs::remove_dir_all(&model_dir) {
        Ok(_) => {
            debug!("已删除模型目录: {}", model_dir.display());
            (StatusCode::OK, Json(json!({ "success": true })))
        }
        Err(e) => {
            error!("删除模型目录失败 [{}]: {}", model_dir.display(), e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": e.to_string() })),
            )
        }
    }
}

/// POST /api/models/custom/remove
/// 移除自定义模型条目：仅删除 config.json 中的自定义配置与专属参数，不删除磁盘上的任何模型文件
async fn remove_custom_model(
    State(state): State<AppState>,
    Json(payload): Json<DeleteModelReq>,
) -> impl IntoResponse {
    let target_subdir_non_empty = payload
        .target_subdir
        .as_deref()
        .map(str::trim)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let model_id = match payload
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) if !target_subdir_non_empty => id.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "success": false,
                    "code": "INVALID_REMOVE_CUSTOM_MODEL_REQUEST",
                    "error": "remove_custom_model requires a non-empty modelId and forbids targetSubdir"
                })),
            );
        }
    };

    debug!("移除自定义模型条目: {}", model_id);
    let mut config = state.coordinator.config.lock().await;
    let before = config.custom_models.len();
    config.custom_models.retain(|m| m.id != model_id);
    config.model_custom_params.remove(&model_id);

    // 同步清空激活槽位
    if is_model_matching_active(&model_id, config.active_language_model.as_deref()) {
        debug!("移除的自定义模型处于 active_language_model 激活槽位，清空配置槽位");
        config.active_language_model = None;
    }
    if is_model_matching_active(&model_id, config.active_embedding_model.as_deref()) {
        debug!("移除的自定义模型处于 active_embedding_model 激活槽位，清空配置槽位");
        config.active_embedding_model = None;
    }

    if config.custom_models.len() == before {
        warn!("移除自定义模型条目未命中: {}", model_id);
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "[I18N:CUSTOM_MODEL_NOT_FOUND]" })),
        );
    }
    let data_dir = config.data_dir.clone();
    let store = crate::config::ConfigStore::new(data_dir);
    if let Err(e) = store.save(&config) {
        error!("持久化移除自定义模型条目失败 [{}]: {}", model_id, e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": e.to_string() })),
        );
    }
    state
        .custom_models_rev
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    debug!("已移除自定义模型条目: {}", model_id);
    (StatusCode::OK, Json(json!({ "success": true })))
}

/// POST /api/engine/open-ui
/// 唤醒 Tauri 主窗口（Desktop 错误弹层「在引擎中查看」或主程序调用）
/// body 可选：{"panel":"error"|"logs"|"models"|"default"}
/// - error：打开错误分析侧边栏（llama.cpp 错误解读与解决建议）
/// - logs：跳转运行日志
/// - models：跳转模型列表页（Desktop 下载引导流深链，见 PRD-0043）
/// - default/缺省：仅显示并聚焦主窗口
#[derive(Debug, Deserialize)]
struct OpenUiPayload {
    panel: Option<String>,
    /// 目标模型关键词（Issue 0046 §3）：前端据此滚动聚焦并呼吸高亮对应模型行
    focus_model: Option<String>,
    /// 推荐模型源（modelscope / huggingface）：前端据此预选可顺畅下载的源
    source: Option<String>,
}

async fn open_ui(
    State(state): State<AppState>,
    payload: Option<Json<OpenUiPayload>>,
) -> impl IntoResponse {
    let parsed = payload.map(|Json(p)| p);
    let panel = parsed
        .as_ref()
        .and_then(|p| p.panel.clone())
        .filter(|p| p == "error" || p == "logs" || p == "models" || p == "default")
        .unwrap_or_else(|| "default".to_string());
    // 空串与纯空白视为未指定，避免前端拿到无意义的高亮目标
    let focus_model = parsed
        .as_ref()
        .and_then(|p| p.focus_model.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let source = parsed
        .as_ref()
        .and_then(|p| p.source.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    debug!(
        "收到 open-ui 请求，准备显示主窗口 panel={} focus_model={:?} source={:?}",
        panel, focus_model, source
    );

    // 先记录「待消费意图」，再 emit：
    // 前端若已挂载则立即收到事件、随后调用 consume 端点清空；若尚未挂载（引擎冷启动），
    // 则由前端挂载后通过 consume 端点补偿取回，避免深链事件丢失。
    let seq = record_ui_intent(
        &state.ui_intent,
        &panel,
        focus_model.as_deref(),
        source.as_deref(),
    )
    .await;

    // 显示、还原并前置聚焦主窗口（S1：等待 ensure_main_window，上限 5s；
    // 仅确认建窗失败时按 seq compare-and-clear 返 5xx，超时返 504 不清槽以允许冷建窗完成后补偿消费）
    if let Some(app_handle) = state.app_handle.as_ref() {
        use tauri::Emitter;
        let ah = app_handle.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tauri::async_runtime::spawn(async move {
            let _ = tx.send(crate::ensure_main_window(&ah).await);
        });
        match tokio::time::timeout(
            std::time::Duration::from_secs(crate::OPEN_UI_WAIT_TIMEOUT_SECS),
            rx,
        )
        .await
        {
            Ok(Ok(Ok(window))) => {
                let _ = window.emit(
                    "engine:ui-intent",
                    json!({
                        "panel": panel,
                        "focus_model": focus_model,
                        "source": source,
                        "seq": seq
                    }),
                );
            }
            Ok(Ok(Err(err))) => {
                warn!(
                    "open-ui 确认建窗失败，按 seq={} 执行 compare-and-clear 并返回 500: {}",
                    seq, err
                );
                clear_ui_intent_if_seq(&state.ui_intent, seq).await;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "success": false,
                        "code": "WINDOW_CREATE_FAILED",
                        "error": err,
                        "seq": seq
                    })),
                );
            }
            Ok(Err(_recv_err)) => {
                warn!("open-ui 建窗任务通道异常中断，按 seq={} 执行 compare-and-clear", seq);
                clear_ui_intent_if_seq(&state.ui_intent, seq).await;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "success": false,
                        "code": "WINDOW_CREATE_FAILED",
                        "error": "window creation channel dropped",
                        "seq": seq
                    })),
                );
            }
            Err(_elapsed) => {
                warn!(
                    "open-ui 等待主窗口创建超时（>{}s），保留 ui_intent(seq={}) 供延迟就绪后补偿消费并返回 504",
                    crate::OPEN_UI_WAIT_TIMEOUT_SECS, seq
                );
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    Json(json!({
                        "success": false,
                        "code": "WINDOW_BUILD_TIMEOUT",
                        "panel": panel,
                        "focus_model": focus_model,
                        "source": source,
                        "seq": seq
                    })),
                );
            }
        }
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "panel": panel,
            "focus_model": focus_model,
            "source": source,
            "seq": seq
        })),
    )
}

/// POST /api/engine/ui-intent/consume
/// 一次性取回并清空「待消费的 UI 导航意图」（见 `UiIntentRecord`）。
/// 前端挂载后调用，用于补偿 open-ui 早于前端就绪而丢失的事件；
/// 事件通道正常送达时前端也会调用本端点以清空，避免 WebView 重载后重复跳转。
async fn consume_ui_intent(State(state): State<AppState>) -> impl IntoResponse {
    match take_ui_intent(&state.ui_intent).await {
        Some(record) => {
            debug!("前端补偿消费 UI 意图 panel={} seq={}", record.panel, record.seq);
            (StatusCode::OK, Json(json!({ "intent": record })))
        }
        None => (StatusCode::OK, Json(json!({ "intent": null }))),
    }
}

/// 写入待消费的 UI 导航意图，返回本次递增序号（保留 last-wins 语义与 60s 内存 TTL）
async fn record_ui_intent(
    store: &UiIntentStore,
    panel: &str,
    focus_model: Option<&str>,
    source: Option<&str>,
) -> u64 {
    let mut slot = store.lock().await;
    let next = slot.as_ref().map(|r| r.seq).unwrap_or(0) + 1;
    *slot = Some(UiIntentRecord {
        panel: panel.to_string(),
        focus_model: focus_model.map(|s| s.to_string()),
        source: source.map(|s| s.to_string()),
        seq: next,
        recorded_at: std::time::Instant::now(),
    });
    next
}

/// 按 `expected_seq` 原子比对清槽（仅当槽内仍是本次写入的意图时清空，绝不误伤并发更新的较新意图）
pub(crate) async fn clear_ui_intent_if_seq(store: &UiIntentStore, expected_seq: u64) -> bool {
    let mut slot = store.lock().await;
    if slot.as_ref().map(|r| r.seq) == Some(expected_seq) {
        *slot = None;
        return true;
    }
    false
}

/// 检查当前是否存在尚未过期的待消费 UI 意图（用于 S1 主窗口 10 分钟空闲销毁门禁）
pub(crate) async fn has_unexpired_ui_intent(store: &UiIntentStore) -> bool {
    let mut slot = store.lock().await;
    match slot.as_ref() {
        Some(r) if r.recorded_at.elapsed() <= std::time::Duration::from_secs(UI_INTENT_TTL_SECS) => {
            true
        }
        Some(_) => {
            *slot = None;
            false
        }
        None => false,
    }
}

/// 取回并清空待消费的 UI 导航意图（一次性消费语义；超过 60s TTL 自动丢弃）
async fn take_ui_intent(store: &UiIntentStore) -> Option<UiIntentRecord> {
    let record = store.lock().await.take()?;
    if record.recorded_at.elapsed() > std::time::Duration::from_secs(UI_INTENT_TTL_SECS) {
        debug!("丢弃已超过 {}s TTL 的过期 UI 意图 seq={}", UI_INTENT_TTL_SECS, record.seq);
        return None;
    }
    Some(record)
}

/// 响应体发送完成（Drop）回调：确保 `/api/engine/shutdown` 的 `200 OK` + `Connection: close`
/// 响应发回客户端后再触发统一退出枢纽，避免任意 sleep 竞态。
struct ShutdownOnResponseComplete {
    triggered: bool,
}

impl Drop for ShutdownOnResponseComplete {
    fn drop(&mut self) {
        if !self.triggered {
            self.triggered = true;
            crate::request_shutdown("http_api");
        }
    }
}

enum ShutdownBodyState {
    SendChunk(bytes::Bytes, ShutdownOnResponseComplete),
    Finishing(ShutdownOnResponseComplete),
}

/// POST /api/engine/shutdown
/// 优雅关闭引擎服务：返回带 `Connection: close` 的 `200 OK`，在响应体发送完成后触发统一退出枢纽
async fn shutdown(State(_state): State<AppState>) -> impl IntoResponse {
    info!("收到 shutdown 请求，准备在响应发送完成后触发优雅关闭...");
    let payload = bytes::Bytes::from_static(br#"{"status":"shutting_down"}"#);
    let guard = ShutdownOnResponseComplete { triggered: false };
    let body_stream = futures::stream::unfold(
        ShutdownBodyState::SendChunk(payload, guard),
        |state| async move {
            match state {
                ShutdownBodyState::SendChunk(chunk, guard) => Some((
                    Ok::<bytes::Bytes, std::convert::Infallible>(chunk),
                    ShutdownBodyState::Finishing(guard),
                )),
                ShutdownBodyState::Finishing(guard) => {
                    // Hyper 完成 chunk 写出后再次 poll 到 None 时释放 guard，再触发停机
                    drop(guard);
                    None
                }
            }
        },
    );
    let mut resp = axum::response::Response::new(axum::body::Body::from_stream(body_stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    resp.headers_mut().insert(
        axum::http::header::CONNECTION,
        axum::http::HeaderValue::from_static("close"),
    );
    resp
}

/// GET /api/engine/hardware
/// 返回硬件信息（用于主程序跳过自己的硬件检测）
async fn hardware_info(State(state): State<AppState>) -> impl IntoResponse {
    match state.coordinator.hardware.detect(false).await {
        Ok(resources) => (StatusCode::OK, Json(serde_json::to_value(&resources).unwrap())),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// POST /api/engine/reset-downgrade
/// 清除降级记录（用户手动触发重试最高层级）
async fn reset_downgrade(State(state): State<AppState>) -> impl IntoResponse {
    state.coordinator.scheduler.reset_degradation().await;
    Json(json!({ "status": "ok" }))
}

/// 判断目标意图模型与当前运行模型是否为同一模型（支持模型 ID、别名、包含文件名及物理绝对路径的比对，严禁跨 owner/变体/量化/来源误判）
pub fn is_same_model(target: &str, running: &str) -> bool {
    let (t_no_source, t_source) = split_known_source_suffix(target);
    let (r_no_source, r_source) = split_known_source_suffix(running);
    if let (Some(ts), Some(rs)) = (t_source, r_source) {
        if ts != rs {
            return false;
        }
    }

    let t_base = t_no_source.replace('\\', "/").to_lowercase();
    let r_base = r_no_source.replace('\\', "/").to_lowercase();
    if t_base == r_base {
        return true;
    }

    let t_identity = extract_structured_repo_identity_from_id(&t_base)
        .or_else(|| extract_structured_repo_identity_from_path(&t_base));
    let r_identity = extract_structured_repo_identity_from_id(&r_base)
        .or_else(|| extract_structured_repo_identity_from_path(&r_base));
    if has_conflicting_structured_identity(&t_identity, &r_identity) {
        return false;
    }

    if let (Some(tq), Some(rq)) = (
        extract_quant_from_id_or_path(&t_base),
        extract_quant_from_id_or_path(&r_base),
    ) {
        if tq != rq {
            return false;
        }
    }

    // 提取核心文件名或仓库主干（绝不将 `:Q4_K_M` 裸量化标签或多余冒号段当作独立 stem）
    let extract_stem = |s: &str| -> String {
        let is_drive = s.len() >= 2 && s.as_bytes()[1] == b':' && s.as_bytes()[0].is_ascii_alphabetic();
        let part = if !is_drive {
            if let Some(idx) = s.rfind(':') {
                let after = s[idx + 1..].trim();
                if !after.contains('/') && after.ends_with(".gguf") {
                    after
                } else {
                    let tail = s.rsplit('/').next().unwrap_or(s);
                    tail.split(':').next().unwrap_or(tail)
                }
            } else {
                s.rsplit('/').next().unwrap_or(s)
            }
        } else {
            s.rsplit('/').next().unwrap_or(s)
        };
        let without_ext = part.strip_suffix(".gguf").unwrap_or(part);
        without_ext.strip_suffix("-gguf").unwrap_or(without_ext).to_string()
    };

    let t_stem = extract_stem(&t_base);
    let r_stem = extract_stem(&r_base);
    let t_stem_sep_norm = t_stem.replace(['_', '.'], "-");
    let r_stem_sep_norm = r_stem.replace(['_', '.'], "-");
    let t_base_sep_norm = t_base.replace(['_', '.'], "-");
    let r_base_sep_norm = r_base.replace(['_', '.'], "-");

    if !t_stem.is_empty()
        && !r_stem.is_empty()
        && (t_stem == r_stem || t_stem_sep_norm == r_stem_sep_norm)
    {
        return true;
    }

    if !t_stem.is_empty()
        && (r_base.contains(&t_stem) || r_base_sep_norm.contains(&t_stem_sep_norm))
    {
        return true;
    }
    if !r_stem.is_empty()
        && (t_base.contains(&r_stem) || t_base_sep_norm.contains(&r_stem_sep_norm))
    {
        return true;
    }

    false
}

/// 缺失语言/嵌入模型文件的确定性错误键（用于收敛为 HTTP 422 `no_model_installed`）
pub(crate) const NO_MODEL_ERROR_KEYS: &[&str] = &[
    "[I18N:MODEL_NO_GGUF_IN_DIR]",
    "[I18N:MODEL_FILE_NOT_FOUND_BY_ID",
    "[I18N:MODEL_PATH_NOT_EXISTS",
    "[I18N:EMBEDDING_MODEL_NOT_FOUND]",
    "[I18N:EMBEDDING_MODEL_FILE_NOT_FOUND",
    "[I18N:EMBEDDING_MODEL_PATH_NOT_EXISTS",
];

/// 判断错误链（含 `.context()` 包装）是否属于缺失语言/嵌入模型的确定性前置条件错误
pub(crate) fn check_no_model(e: &anyhow::Error) -> bool {
    let full_chain = format!("{:#}", e);
    NO_MODEL_ERROR_KEYS.iter().any(|key| full_chain.contains(key))
}

/// 判断错误是否属于未安装或无兼容 llama-server 计算引擎
pub(crate) fn check_no_engine(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::engine::scheduler::SchedulerError>()
        .map(|se| {
            matches!(
                se,
                crate::engine::scheduler::SchedulerError::NoEngineInstalled
                    | crate::engine::scheduler::SchedulerError::NoCompatibleEngine
            )
        })
        .unwrap_or(false)
        || e.to_string().contains("未发现任何 llama-server 引擎")
        || e.to_string().contains("硬件指令集兼容")
}

/// `POST /api/engine/start` 在 embedding 模式下自动发现后仍无可用模型的统一 422 响应
fn no_embedding_model_precheck_response() -> (StatusCode, Json<serde_json::Value>) {
    warn!("未找到可用的嵌入模型文件，返回 422 引导客户端冷却处理");
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "success": false,
            "code": "no_model_installed",
            "mode": "embedding",
            "error": "[I18N:EMBEDDING_MODEL_NOT_FOUND]"
        })),
    )
}

/// 统一映射语言/嵌入 Worker 启动失败错误到 HTTP 状态码与 JSON 契约
fn map_worker_start_error(mode: &str, e: anyhow::Error) -> (StatusCode, Json<serde_json::Value>) {
    if check_no_engine(&e) {
        warn!("未安装或无兼容计算引擎，返回 422 引导客户端降级: {}", e);
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "success": false,
                "code": "no_engine_installed",
                "mode": mode,
                "error": "[I18N:ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE]"
            })),
        )
    } else if check_no_model(&e) {
        warn!("未找到可用的 {} 模型文件，返回 422 引导客户端冷却处理: {:#}", mode, e);
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "success": false,
                "code": "no_model_installed",
                "mode": mode,
                "error": e.to_string()
            })),
        )
    } else if e.to_string().contains("model_aux_file_missing") {
        error!("启动 {} Worker 失败（附属文件缺失/损坏）: {}", mode, e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "success": false,
                "code": "model_aux_file_missing",
                "mode": mode,
                "error": e.to_string()
            })),
        )
    } else {
        let worker_label = if mode == "embedding" { "Embedding" } else { "Language" };
        error!("启动 {} Worker 失败: {}", worker_label, e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "mode": mode, "error": e.to_string() })),
        )
    }
}

/// POST /api/engine/start
/// 启动 llama.cpp 推理服务子进程（支持 mode: "language" | "embedding" 意图调度）
async fn start_engine_service(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let req: StartEngineReq = if !body.is_empty() {
        serde_json::from_slice(&body).unwrap_or_default()
    } else {
        StartEngineReq::default()
    };
    debug!("收到 start_engine_service 请求，mode: {:?}, model_id: {:?}", req.mode, req.model_id);

    // 0. 活跃模型租约保护（与 stop_engine_service / wemm focus/acquire 对齐）：
    //    前景租约（如实时字幕方案 A）持有期间，拒绝无租约启服请求，防止后台自动启服驱逐正在使用的临时模型
    if let Some(active_lease) = state.coordinator.broker_status().await {
        warn!(
            "拒绝无租约启服请求（存在活跃模型租约 holder={}，mode={:?}），防止驱逐前景模型",
            active_lease.holder, req.mode
        );
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "success": false,
                "code": "ERR_ENGINE_BUSY",
                "error": format!(
                    "ERR_ENGINE_BUSY: active model lease (holder={}), refusing unleased start",
                    active_lease.holder
                )
            })),
        );
    }

    // 1. 计算本次请求的目标意图模型 target_model
    let target_model = if let Some(ref m) = req.model_id {
        let config = state.coordinator.config.lock().await;
        let all_ggufs = collect_all_ggufs(&config.models_dir);
        let resolved = find_model_file(m, &config.models_dir, &all_ggufs)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| m.clone());
        Some(resolved)
    } else if req.mode.as_deref() == Some("embedding") {
        let mut config = state.coordinator.config.lock().await;
        if let Some(ref m) = config.active_embedding_model {
            Some(m.clone())
        } else {
            let all_ggufs = collect_all_ggufs(&config.models_dir);
            let found_wemm = all_ggufs.iter().find(|(_, name)| {
                let nl = name.to_lowercase();
                !is_companion_gguf_file(name) && (nl.contains("wemm") || nl.contains("embedding") || nl.contains("bge"))
            }).map(|(p, _)| p.to_string_lossy().to_string());

            if let Some(ref wemm) = found_wemm {
                debug!("自动检测并绑定已安装的嵌入向量模型: {}", wemm);
                config.active_embedding_model = Some(wemm.clone());
                if let Err(e) = config.save_to_disk() {
                    warn!("持久化 active_embedding_model 失败: {}", e);
                }
            }
            found_wemm
        }
    } else if req.mode.as_deref() == Some("language") {
        let mut config = state.coordinator.config.lock().await;
        if let Some(ref m) = config.active_language_model {
            Some(m.clone())
        } else {
            let all_ggufs = collect_all_ggufs(&config.models_dir);
            let found_lang = all_ggufs.iter().find(|(_, name)| {
                let nl = name.to_lowercase();
                !is_companion_gguf_file(name) && !nl.contains("wemm") && !nl.contains("embedding") && !nl.contains("bge")
            }).map(|(p, _)| p.to_string_lossy().to_string());

            if let Some(ref lang) = found_lang {
                debug!("自动检测并绑定已安装的主语言模型: {}", lang);
                config.active_language_model = Some(lang.clone());
                if let Err(e) = config.save_to_disk() {
                    warn!("持久化 active_language_model 失败: {}", e);
                }
            }
            found_lang
        }
    } else {
        None
    };

    if req.mode.as_deref() == Some("embedding") && target_model.is_none() {
        return no_embedding_model_precheck_response();
    }

    // 2. 独立 Worker 调度：向量与语言模型互不杀进程，彻底根除互相踩踏抖动
    let res = if req.mode.as_deref() == Some("embedding") {
        match state.coordinator.ensure_embedding_worker(target_model).await {
            Ok(_) => (StatusCode::OK, Json(json!({ "success": true, "mode": "embedding", "message": "[I18N:EMBEDDING_WORKER_READY]" }))),
            Err(e) => map_worker_start_error("embedding", e),
        }
    } else {
        match state.coordinator.ensure_language_worker(target_model).await {
            Ok(_) => (StatusCode::OK, Json(json!({ "success": true, "mode": "language", "message": "[I18N:LANGUAGE_WORKER_READY]" }))),
            Err(e) => map_worker_start_error("language", e),
        }
    };

    state.coordinator.notify_status_changed().await;
    res
}

/// POST /api/engine/stop
/// 停止 llama.cpp 推理服务子进程
async fn stop_engine_service(State(state): State<AppState>) -> impl IntoResponse {
    debug!("收到 stop_engine_service 请求");
    let res = match state.coordinator.stop_service().await {
        Ok(_) => (StatusCode::OK, Json(json!({ "success": true, "message": "[I18N:SERVICE_STOPPED]" }))),
        Err(e) => {
            let err_str = e.to_string();
            if err_str.contains("ERR_ENGINE_BUSY") {
                warn!("拒绝无租约停服请求（存在活跃模型租约或推理请求）: {}", err_str);
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "success": false,
                        "code": "ERR_ENGINE_BUSY",
                        "error": err_str
                    })),
                )
            } else {
                error!("停止服务失败: {}", err_str);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "success": false, "error": err_str })),
                )
            }
        }
    };
    state.coordinator.notify_status_changed().await;
    res
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrokerHolderReq {
    holder: String,
}

fn map_model_broker_error(err: crate::hardware::ModelBrokerError) -> (StatusCode, Json<serde_json::Value>) {
    let status = StatusCode::from_u16(err.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let code = err.code();
    let msg = err.to_string();
    (
        status,
        Json(json!({
            "success": false,
            "code": code,
            "error": msg,
        })),
    )
}

/// POST /api/engine/broker/acquire
/// 通过 Named Model Broker 申请命名模型槽位并执行事务性切换
/// 在独立 tokio::spawn 任务中执行，避免客户端超时断开时取消 Future 导致 llama-server 卡在 ProcessStatus::Starting
async fn broker_acquire_model_slot(
    State(state): State<AppState>,
    Json(req): Json<crate::hardware::AcquireModelSlotRequest>,
) -> impl IntoResponse {
    let coordinator = state.coordinator.clone();
    match tokio::spawn(async move { coordinator.acquire_named_model_slot(req).await }).await {
        Ok(Ok(grant)) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "grant": grant,
            })),
        ),
        Ok(Err(err)) => map_model_broker_error(err),
        Err(join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "success": false,
                "error": format!("ModelBroker acquire task failed: {}", join_err),
            })),
        ),
    }
}

/// POST /api/engine/broker/heartbeat
/// 续期活跃模型槽位租约心跳
async fn broker_heartbeat_model_slot(
    State(state): State<AppState>,
    Json(req): Json<BrokerHolderReq>,
) -> impl IntoResponse {
    match state.coordinator.heartbeat_named_model_slot(&req.holder).await {
        Ok(lease) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "lease": lease,
            })),
        ),
        Err(err) => map_model_broker_error(err),
    }
}

/// POST /api/engine/broker/release
/// 释放命名模型槽位租约（ref_count == 0 时自动成对恢复 restore_baseline）
/// 在独立 tokio::spawn 任务中执行，避免客户端超时断开时取消基线恢复导致引擎卡在 starting
async fn broker_release_model_slot(
    State(state): State<AppState>,
    Json(req): Json<BrokerHolderReq>,
) -> impl IntoResponse {
    let coordinator = state.coordinator.clone();
    let holder = req.holder;
    match tokio::spawn(async move { coordinator.release_named_model_slot(&holder).await }).await {
        Ok(Ok(outcome)) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "outcome": outcome,
            })),
        ),
        Ok(Err(err)) => map_model_broker_error(err),
        Err(join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "success": false,
                "error": format!("ModelBroker release task failed: {}", join_err),
            })),
        ),
    }
}

/// GET /api/engine/broker/status
/// 查询当前 Named Model Broker 槽位租约状态快照
async fn broker_get_status(State(state): State<AppState>) -> impl IntoResponse {
    let lease = state.coordinator.broker_status().await;
    (
        StatusCode::OK,
        Json(json!({
            "success": true,
            "lease": lease,
        })),
    )
}

#[derive(Debug, Default, Deserialize)]
struct BrokerCoexistenceQuery {
    #[serde(rename = "targetModel")]
    target_model: Option<String>,
}

/// POST /api/model-broker/stop-translation
/// 显式停机并经 `prove_reclaim` 回收独立翻译侧车显存（空闲 60s 后由 Desktop SubtitleRuntimeService 调用）
async fn broker_stop_translation(State(state): State<AppState>) -> impl IntoResponse {
    let coordinator = state.coordinator.clone();
    match tokio::spawn(async move {
        coordinator
            .stop_translation_sidecar_with_reclaim(3, std::time::Duration::from_millis(500))
            .await
    })
    .await
    {
        Ok(Ok(report)) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "stopped": report.stopped,
                "reclaimed": report.reclaimed,
                "attempts": report.attempts,
                "state": report.state,
                "vramDeltaMb": report.vram_delta_mb,
                "detail": report.detail,
            })),
        ),
        Ok(Err(err)) => {
            let status = StatusCode::from_u16(err.http_status_code())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let msg = err.to_string();
            let code = if msg.contains("ERR_SUBTITLE_ACTIVE") {
                "ERR_SUBTITLE_ACTIVE"
            } else {
                err.code()
            };
            (
                status,
                Json(json!({
                    "success": false,
                    "stopped": false,
                    "reclaimed": false,
                    "code": code,
                    "error": msg,
                })),
            )
        }
        Err(join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "success": false,
                "stopped": false,
                "reclaimed": false,
                "error": format!("stop-translation task failed: {}", join_err),
            })),
        ),
    }
}

/// GET /api/engine/broker/coexistence
/// 评估当前显存余量是否允许通用语言模型与翻译模型常驻共存（加载翻译模型后仍 >= 3GB 空闲）
async fn broker_check_coexistence(
    State(state): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<BrokerCoexistenceQuery>,
) -> impl IntoResponse {
    let decision = state
        .coordinator
        .evaluate_subtitle_coexistence(query.target_model.as_deref())
        .await;
    (
        StatusCode::OK,
        Json(json!({
            "success": true,
            "decision": decision,
        })),
    )
}

/// `GET /api/engine/logs` 查询参数（S6 增量日志协议）
#[derive(Debug, Default, Deserialize)]
pub struct EngineLogsQuery {
    pub since_seq: Option<u64>,
    pub since_epoch: Option<String>,
}

/// `GET /api/engine/logs` 响应体
///
/// - 旧客户端（完全不带参数）：返回全量 `logs`、`entries`、`next_seq`、`epoch`、`file`、`reset: false`。
/// - 新客户端（任一 `since_*` 参数存在）：恒返 `logs: []` 防止双份载荷；增量路径省略 `file` 字段，空增量 body ≤ 200 B。
#[derive(Debug, Serialize)]
pub struct EngineLogsResponse {
    pub logs: Vec<String>,
    pub entries: Vec<crate::engine::LogEntry>,
    pub next_seq: u64,
    /// 跨进程唯一字符串 epoch（禁止裸数字，避免 JS 53 位精度丢失）
    pub epoch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<Option<String>>,
    pub reset: bool,
}

/// 构造 `GET /api/engine/logs` 响应体（纯函数，便于单测直接覆盖全部分支）
pub(crate) fn build_engine_logs_response(
    snap: crate::engine::LogSnapshot,
    file_path: Option<String>,
    query: &EngineLogsQuery,
) -> EngineLogsResponse {
    let has_since_param = query.since_seq.is_some() || query.since_epoch.is_some();

    // 1. 旧客户端完全无参兼容
    if !has_since_param {
        let logs = snap.entries.iter().map(|e| e.line.clone()).collect();
        return EngineLogsResponse {
            logs,
            entries: snap.entries,
            next_seq: snap.next_seq,
            epoch: snap.epoch,
            file: Some(file_path),
            reset: false,
        };
    }

    // 2. 新协议（恒返 logs: [] 防双份翻倍）
    let since_seq = query.since_seq.unwrap_or(0);

    // 2a. 首拉 since_seq == 0：无 since_epoch 或 epoch 一致时返回全量 + file，reset: false；
    //     若客户端携带了过期/失配的 since_epoch（如重启后传 ?since_seq=0&since_epoch=old），必须返回 reset: true。
    if since_seq == 0 {
        let stale_epoch = query
            .since_epoch
            .as_deref()
            .map(|ep| ep != snap.epoch.as_str())
            .unwrap_or(false);
        return EngineLogsResponse {
            logs: Vec::new(),
            entries: snap.entries,
            next_seq: snap.next_seq,
            epoch: snap.epoch,
            file: Some(file_path),
            reset: stale_epoch,
        };
    }

    // 2b. 缺 since_epoch / epoch 失配 / seq 倒流 / 环形溢出缺口（checked_add(1) 防 u64::MAX 溢出）：全量回退 + reset: true
    let epoch_mismatch = query.since_epoch.as_deref() != Some(snap.epoch.as_str());
    let seq_ahead = since_seq > snap.next_seq;
    let ring_gap = since_seq
        .checked_add(1)
        .map_or(true, |next_expected| next_expected < snap.oldest_retained);

    if epoch_mismatch || seq_ahead || ring_gap {
        return EngineLogsResponse {
            logs: Vec::new(),
            entries: snap.entries,
            next_seq: snap.next_seq,
            epoch: snap.epoch,
            file: Some(file_path),
            reset: true,
        };
    }

    // 2c. 正常增量：只返回 entry.seq > since_seq，省略 file 字段
    let delta_entries = snap
        .entries
        .into_iter()
        .filter(|e| e.seq > since_seq)
        .collect();

    EngineLogsResponse {
        logs: Vec::new(),
        entries: delta_entries,
        next_seq: snap.next_seq,
        epoch: snap.epoch,
        file: None,
        reset: false,
    }
}

/// GET /api/engine/logs
/// 获取 llama.cpp 最近运行日志（兼容全量与 S6 增量契约）
async fn get_engine_logs(
    State(state): State<AppState>,
    Query(query): Query<EngineLogsQuery>,
) -> impl IntoResponse {
    let snap = state.coordinator.guard.get_logs_snapshot().await;
    let file = state
        .coordinator
        .guard
        .log_file_path()
        .map(|p| p.to_string_lossy().to_string());
    Json(build_engine_logs_response(snap, file, &query))
}

/// POST /api/engine/logs/clear
/// 清空当前日志缓冲区
async fn clear_engine_logs(State(state): State<AppState>) -> impl IntoResponse {
    state.coordinator.guard.clear_logs().await;
    Json(json!({ "success": true }))
}

/// 注册管理端点路由

/// GET /v1/engine/metrics
/// 暴露统一的指标与显存仲裁活性状态
async fn engine_metrics(State(state): State<AppState>) -> impl IntoResponse {
    let snapshot = state.coordinator.arbiter.get_status_snapshot().await;
    Json(json!({
        "arbiter": snapshot,
    }))
}

pub fn management_routes() -> Router<AppState> {
    Router::new()
        .route("/api/engine/status", get(engine_status))
        .route("/api/engine/language", post(set_engine_language))
        .route("/api/engine/events", get(engine_status_events))
        .route("/api/engine/start", post(start_engine_service))
        .route("/api/engine/stop", post(stop_engine_service))
        .route("/api/engine/broker/acquire", post(broker_acquire_model_slot))
        .route("/api/engine/broker/heartbeat", post(broker_heartbeat_model_slot))
        .route("/api/engine/broker/release", post(broker_release_model_slot))
        .route("/api/engine/broker/status", get(broker_get_status))
        .route("/api/engine/broker/coexistence", get(broker_check_coexistence))
        .route("/api/model-broker/stop-translation", post(broker_stop_translation))
        .route("/api/engine/logs", get(get_engine_logs))
        .route("/api/engine/logs/clear", post(clear_engine_logs))
        .route("/api/engine/list", get(engine_list))
        .route("/api/engine/switch", post(switch_engine))
        .route("/api/engine/delete", post(delete_engine))
        .route("/api/engine/download/start", post(start_engine_download))
        .route("/api/engine/download/status/{task_id}", get(get_download_status))
        .route("/api/engine/download/cancel/{task_id}", post(cancel_model_download))
        .route("/api/models", get(list_models))
        .route("/api/models/meta", get(get_model_meta))
        .route("/api/models/switch", post(switch_model))
        .route("/api/engine/models-dir", post(update_models_dir))
        .route("/api/models/rescan", post(rescan_models))
        .route("/api/models/params", post(save_model_params).get(get_model_params))
        .route("/api/models/custom/add", post(add_custom_model))
        .route("/api/models/custom/remove", post(remove_custom_model))
        .route("/api/models/delete", post(delete_model))
        .route("/api/models/download/start", post(start_model_download))
        .route("/api/models/download/tasks", get(get_all_download_tasks))
        .route("/api/models/download/status/{task_id}", get(get_download_status))
        .route("/api/models/download/cancel/{task_id}", post(cancel_model_download))
        .route("/api/engine/params", post(update_params))
        .route("/api/engine/thinking", get(get_thinking_mode).post(set_thinking_mode))
        .route("/api/engine/hardware", get(hardware_info))
        .route("/api/engine/open-ui", post(open_ui))
        .route("/api/engine/ui-intent/consume", post(consume_ui_intent))
        .route("/api/engine/shutdown", post(shutdown))
        .route("/api/engine/reset-downgrade", post(reset_downgrade))
        .route("/v1/engine/metrics", get(engine_metrics))
        .merge(super::wemm_routes::wemm_routes())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 模型下载终态裁决：失败绝不允许被磁盘残留文件兜底成「下载成功」 ──

    /// 只有「进程成功 + 无流内错误 + 主模型落盘」三者齐备才算完成
    #[test]
    fn model_download_verdict_requires_all_three_conditions() {
        assert_eq!(
            judge_model_download_outcome(true, false, true),
            ModelDownloadVerdict::Completed
        );
        // 进程非 0 退出：即使磁盘上残留了旧的同名 GGUF，也必须判失败
        assert_eq!(
            judge_model_download_outcome(false, false, true),
            ModelDownloadVerdict::Failed
        );
        // 下载器在 JSON 流中显式报错：即使进程 0 退出且文件存在，也不得翻转成功
        assert_eq!(
            judge_model_download_outcome(true, true, true),
            ModelDownloadVerdict::Failed
        );
        // 进程成功但主模型未落盘（如分片未写完、量化命名不匹配）
        assert_eq!(
            judge_model_download_outcome(true, false, false),
            ModelDownloadVerdict::Failed
        );
        assert_eq!(
            judge_model_download_outcome(false, true, false),
            ModelDownloadVerdict::Failed
        );
    }

    #[test]
    fn hf_endpoint_respects_custom_env_and_falls_back_to_mirror_when_direct_unreachable() {
        // 显式环境变量优先（去除末尾斜杠），不受直连探测结果影响
        assert_eq!(
            resolve_hf_endpoint(Some(" https://my-mirror.example.com/ "), false),
            Some("https://my-mirror.example.com".to_string())
        );
        assert_eq!(
            resolve_hf_endpoint(Some("https://huggingface.co/"), true),
            Some("https://huggingface.co".to_string())
        );
        // 空串/空白视作未配置
        assert_eq!(resolve_hf_endpoint(Some("   "), true), None);
        assert_eq!(
            resolve_hf_endpoint(Some("   "), false),
            Some(HF_MIRROR_ENDPOINT.to_string())
        );
        // 未配置时：直连可达沿用官方默认（None），不可达自动回退 hf-mirror
        assert_eq!(resolve_hf_endpoint(None, true), None);
        assert_eq!(
            resolve_hf_endpoint(None, false),
            Some(HF_MIRROR_ENDPOINT.to_string())
        );
    }

    #[test]
    fn transient_download_failure_classifies_upstream_5xx_and_rejects_permanent_4xx() {
        let stderr_502 = "get_repo_commit: error: GET failed (502):; get_repo_files: failed to resolve commit for saidutta69/LFM3-VL-2B-heretic";
        assert_eq!(extract_transient_upstream_http_status(stderr_502), Some(502));
        assert!(is_transient_download_failure(Some(1), stderr_502, None));
        assert_eq!(
            format_download_failure_i18n("huggingface", Some(1), "exit=Some(1)", stderr_502, None, false, false),
            "[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE|source=huggingface|status=502]"
        );
        assert_eq!(
            format_download_failure_i18n("modelscope", Some(1), "exit=Some(1)", stderr_502, None, false, false),
            "[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE|source=modelscope|status=502]"
        );

        // 404 仓库不存在也会带 failed to resolve commit，必须判定为不可重试
        let stderr_404 = "get_repo_commit: error: GET failed (404):; get_repo_files: failed to resolve commit for foo/bar";
        assert_eq!(extract_transient_upstream_http_status(stderr_404), None);
        assert!(!is_transient_download_failure(Some(1), stderr_404, None));
        assert!(format_download_failure_i18n("huggingface", Some(1), "exit=Some(1)", stderr_404, None, false, false)
            .starts_with("[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|source=huggingface|detail="));

        // 0xC0000005 运行库不兼容崩溃绝不重试且优先归类 DOWNLOAD_RUNTIME_OUTDATED
        assert!(!is_transient_download_failure(Some(-1073741819), stderr_502, None));
        assert!(format_download_failure_i18n(
            "huggingface",
            Some(-1073741819),
            "exit=Some(-1073741819)",
            stderr_502,
            None,
            false,
            false
        )
        .starts_with("[I18N:DOWNLOAD_RUNTIME_OUTDATED|detail="));

        // 传输层瞬时超时/连接重置可重试
        assert!(is_transient_download_failure(Some(1), "curl: connection reset by peer", None));
        assert!(is_transient_download_failure(Some(1), "HTTP 503 Service Unavailable", None));
        assert!(is_transient_download_failure(Some(1), "GET failed (408): Request Timeout", None));
        // 混合出现 502 与永久 404 时，永久 4xx 优先否决重试，且最终文案不得误报为上游瞬时不可用
        let mixed_502_404 = "mirror GET failed (502); fallback GET failed (404)";
        assert!(!is_transient_download_failure(Some(1), mixed_502_404, None));
        assert!(format_download_failure_i18n("modelscope", Some(1), "exit=Some(1)", mixed_502_404, None, false, false)
            .starts_with("[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|source=modelscope|detail="));
        // 404 Not Found 英文短语伴随 timeout 字样时同样否决重试
        assert!(!is_transient_download_failure(Some(1), "404 Not Found (after timeout)", None));
        // 普通数字不应误匹配 HTTP 状态码
        assert_eq!(extract_transient_upstream_http_status("downloaded 502 bytes from port 503"), None);
    }

    /// 零试探 Package Flavor 路由：6 种典型软硬件画像端到端推导 ──

    /// 画像 1：二代酷睿 / 初代至强 E5（仅 AVX1，无独显）→ 定制补全 cpu-avx
    #[test]
    fn profile_sandy_bridge_routes_to_cpu_avx() {
        let backend = resolve_auto_backend("cpu", Some(false), Some(true));
        assert_eq!(backend, "cpu-avx");
        // 显式请求 cpu 也应被修正为 cpu-avx，杜绝误下 AVX2 官方包
        assert_eq!(correct_cpu_backend("cpu", Some(false), Some(true)), "cpu-avx");
    }

    /// 画像 2：老奔腾 / 赛扬（无任何 AVX）→ 定制补全 cpu-noavx 纯 SSE4.2 兜底
    #[test]
    fn profile_pentium_celeron_routes_to_cpu_noavx() {
        let backend = resolve_auto_backend("cpu", Some(false), Some(false));
        assert_eq!(backend, "cpu-noavx");
        assert_eq!(correct_cpu_backend("cpu", Some(false), Some(false)), "cpu-noavx");
        // has_avx2 / has_avx 均缺失（探测失败）时同样兜底 noavx
        assert_eq!(resolve_auto_backend("cpu", None, None), "cpu-noavx");
    }

    /// 画像 3：现代 AVX2 CPU（无可用 GPU）→ 官方 CPU-AVX2 包
    #[test]
    fn profile_modern_avx2_routes_to_cpu() {
        assert_eq!(resolve_auto_backend("cpu", Some(true), Some(true)), "cpu");
        // 显式 cpu 请求 + 已有 AVX2 → 保持 cpu 不变
        assert_eq!(correct_cpu_backend("cpu", Some(true), Some(true)), "cpu");
    }

    /// 画像 4：NVIDIA 现代独显（CUDA 驱动合规）→ 官方 CUDA 12.4 包
    #[test]
    fn profile_modern_nvidia_routes_to_cuda() {
        assert_eq!(resolve_auto_backend("cuda", Some(true), Some(true)), "cuda");
        // 非 CPU 后端不被指令集修正逻辑改写
        assert_eq!(correct_cpu_backend("cuda", Some(false), Some(false)), "cuda");
    }

    /// 画像 5：GTX 1060 Pascal / 驱动过旧 → 平滑路由到官方 Vulkan 包
    #[test]
    fn profile_pascal_or_outdated_driver_routes_to_vulkan() {
        assert_eq!(resolve_auto_backend("vulkan", Some(true), Some(true)), "vulkan");
        assert_eq!(correct_cpu_backend("vulkan", None, None), "vulkan");
    }

    /// 画像 6：双显卡笔记本核显 / 无加速 → 按 CPU 指令集阶梯唯一命中补全包
    #[test]
    fn profile_dual_gpu_or_cpu_fallback_is_unique() {
        // 驱动均不合规落入 cpu 层级后，仍按 AVX 阶梯唯一映射
        assert_eq!(resolve_auto_backend("hip", Some(true), Some(true)), "hip");
        assert_eq!(resolve_auto_backend("sycl", Some(false), Some(true)), "sycl");
        assert_eq!(resolve_auto_backend("metal", Some(false), Some(false)), "metal");
        // 未知/空 best_tier 视作 CPU 阶梯
        assert_eq!(resolve_auto_backend("", Some(false), Some(true)), "cpu-avx");
    }

    /// 下载目标文件名与 Package Flavor 一一对应（cpu-avx / cpu-noavx 长尾补全包）
    #[test]
    fn resolve_target_package_maps_cpu_flavors() {
        if cfg!(windows) {
            let (_, patterns) = resolve_engine_target_package("cpu-avx").expect("cpu-avx 必须可解析");
            assert!(patterns.iter().any(|p| p.contains("cpu-avx-x64")));

            let (_, patterns) = resolve_engine_target_package("cpu-noavx").expect("cpu-noavx 必须可解析");
            assert!(patterns.iter().any(|p| p.contains("cpu-noavx-x64")));

            let (_, patterns) = resolve_engine_target_package("cuda").expect("cuda 必须可解析");
            assert!(patterns.iter().any(|p| p.contains("cuda-12.4")));

            let (_, patterns) = resolve_engine_target_package("vulkan").expect("vulkan 必须可解析");
            assert!(patterns.iter().any(|p| p.contains("vulkan-x64")));

            let (_, patterns) = resolve_engine_target_package("vulkan-compat").expect("vulkan-compat 必须可解析");
            assert!(patterns.iter().any(|p| p.contains("vulkan-compat-x64")));
        }
    }

    /// 双轨候选源优先级强制：无论官方包还是增补包，第一源必为 GitHub，第二源必为 EdgeOne R2
    #[test]
    fn test_candidate_urls_github_first_and_edgeone_fallback() {
        // 1. 增补包 (cpu-avx / cpu-noavx / vulkan-compat)
        let compat_urls = build_candidate_urls("b11095", "llama-b11095-bin-win-cpu-avx-x64.zip");
        assert_eq!(compat_urls.len(), 2);
        assert_eq!(compat_urls[0].0, "github_compat");
        assert!(compat_urls[0].1.contains("github.com/Leonard-Li777/firefly-ai-engine/releases/download/llama-compat-b11095"));
        assert_eq!(compat_urls[1].0, "r2_cn_mirror");
        assert!(compat_urls[1].1.contains("download.iocn.cn/llama-cpp/b11095"));

        // 2. 官方包 (cuda / vulkan / cpu 等)
        let official_urls = build_candidate_urls("b11095", "llama-b11095-bin-win-cuda-12.4-x64.zip");
        assert_eq!(official_urls.len(), 2);
        assert_eq!(official_urls[0].0, "github_official");
        assert!(official_urls[0].1.contains("github.com/ggml-org/llama.cpp/releases/download/b11095"));
        assert_eq!(official_urls[1].0, "r2_cn_mirror");
        assert!(official_urls[1].1.contains("download.iocn.cn/llama-cpp/b11095"));
    }

    /// 双包单调进度窗口测试：Windows CUDA 主包 (0..38%) 与 cudart (38..96%) 连续递增不归零，且 NaN/无穷大安全回退
    #[test]
    fn test_progress_window_monotonic_mapping() {
        let main_win = ProgressWindow { start_pct: 0.0, span_pct: 38.0 };
        let cudart_win = ProgressWindow { start_pct: 38.0, span_pct: 58.0 };

        assert_eq!(main_win.map_percent(0.0), 0.0);
        assert_eq!(main_win.map_percent(50.0), 19.0);
        assert_eq!(main_win.map_percent(100.0), 38.0);
        assert_eq!(cudart_win.map_percent(0.0), 38.0);
        assert_eq!(cudart_win.map_percent(50.0), 67.0);
        assert_eq!(cudart_win.map_percent(100.0), 96.0);
        // 越界与非有限输入安全夹紧/回退
        assert_eq!(ProgressWindow::FULL.map_percent(-10.0), 0.0);
        assert_eq!(ProgressWindow::FULL.map_percent(150.0), 100.0);
        assert_eq!(cudart_win.map_percent(f64::NAN), 38.0);
        assert_eq!(cudart_win.map_percent(f64::INFINITY), 38.0);
        assert_eq!(cudart_win.map_percent(f64::NEG_INFINITY), 38.0);
    }

    /// 镜像源亲和重排测试：上一包通过 r2_cn_mirror 成功时，cudart 阶段应将 r2_cn_mirror 置顶
    #[test]
    fn test_reorder_candidate_urls_with_preferred_source() {
        let urls = build_candidate_urls("b13171", "cudart-llama-bin-win-cuda-13.5-x64.zip");
        let reordered = reorder_candidate_urls_with_preferred_source(urls.clone(), Some("r2_cn_mirror"));
        assert_eq!(reordered.len(), 2);
        assert_eq!(reordered[0].0, "r2_cn_mirror");
        assert_eq!(reordered[1].0, "github_official");

        // 无偏好或未知偏好时保持默认 GitHub 优先
        let default_order = reorder_candidate_urls_with_preferred_source(urls.clone(), None);
        assert_eq!(default_order[0].0, "github_official");
        let unknown_order = reorder_candidate_urls_with_preferred_source(urls, Some("unknown_source"));
        assert_eq!(unknown_order[0].0, "github_official");
    }

    /// 动态候选版本构建测试：根据活跃版本列表推导各架构候选包
    #[test]
    fn test_resolve_download_candidates_dynamic() {
        let versions = vec!["b11120".to_string(), "b11095".to_string()];
        if cfg!(windows) {
            let candidates = resolve_download_candidates("cuda12", &versions);
            assert_eq!(candidates.len(), 2);
            assert_eq!(candidates[0].version, "b11120");
            assert_eq!(candidates[0].filename, "llama-b11120-bin-win-cuda-12.4-x64.zip");
            assert_eq!(candidates[1].version, "b11095");
            assert_eq!(candidates[1].filename, "llama-b11095-bin-win-cuda-12.4-x64.zip");

            let vulkan_compat = resolve_download_candidates("vulkan-compat", &versions);
            assert_eq!(vulkan_compat[0].filename, "llama-b11120-bin-win-vulkan-compat-x64.zip");
        }
    }

    // ── UI 导航意图（open-ui 深链）待消费存储 ──

    fn new_ui_intent_store() -> UiIntentStore {
        Arc::new(Mutex::new(None))
    }

    /// 无待消费意图时消费返回 None（前端正常挂载、无深链）
    #[tokio::test]
    async fn ui_intent_consume_returns_none_when_empty() {
        let store = new_ui_intent_store();
        assert!(take_ui_intent(&store).await.is_none());
    }

    /// 一次性消费语义：取回后清空，避免 WebView 重载后重复跳转
    #[tokio::test]
    async fn ui_intent_is_consumed_exactly_once() {
        let store = new_ui_intent_store();
        let seq = record_ui_intent(&store, "models", None, None).await;
        assert_eq!(seq, 1);

        let taken = take_ui_intent(&store).await.expect("应取回待消费意图");
        assert_eq!(taken.panel, "models");
        assert_eq!(taken.seq, 1);

        assert!(
            take_ui_intent(&store).await.is_none(),
            "二次消费必须为空，否则重载会重复跳转"
        );
    }

    /// 序号单调递增，且仅保留最新意图（冷启动期间连续多次 open-ui 时以最后一次为准）
    #[tokio::test]
    async fn ui_intent_seq_monotonic_and_latest_wins() {
        let store = new_ui_intent_store();
        assert_eq!(record_ui_intent(&store, "logs", None, None).await, 1);
        assert_eq!(record_ui_intent(&store, "models", None, None).await, 2);

        let taken = take_ui_intent(&store).await.expect("应取回待消费意图");
        assert_eq!(taken.panel, "models");
        assert_eq!(taken.seq, 2);

        // 消费后序号从 0 重新计数（store 已空）
        assert_eq!(record_ui_intent(&store, "error", None, None).await, 1);
    }

    /// Issue 0046 §3：模型深链意图必须完整携带 focus_model 与推荐源
    #[tokio::test]
    async fn ui_intent_carries_focus_model_and_source() {
        let store = new_ui_intent_store();
        let seq = record_ui_intent(
            &store,
            "models",
            Some("WeMM-Embedding-2B"),
            Some("modelscope"),
        )
        .await;
        assert_eq!(seq, 1);

        let taken = take_ui_intent(&store).await.expect("应取回待消费意图");
        assert_eq!(taken.panel, "models");
        assert_eq!(taken.focus_model.as_deref(), Some("WeMM-Embedding-2B"));
        assert_eq!(taken.source.as_deref(), Some("modelscope"));
    }

    /// 前端契约：序列化字段名为 panel / seq（前端 UiIntentRecord 依赖该形状，recorded_at 不得泄露到 JSON）
    #[test]
    fn ui_intent_record_serializes_to_panel_and_seq() {
        let record = UiIntentRecord {
            panel: "models".to_string(),
            focus_model: Some("WeMM-Embedding-2B".to_string()),
            source: Some("modelscope".to_string()),
            seq: 3,
            recorded_at: std::time::Instant::now(),
        };
        let value = serde_json::to_value(&record).expect("序列化失败");
        assert_eq!(value["panel"], "models");
        assert_eq!(value["seq"], 3);
        assert_eq!(value["focus_model"], "WeMM-Embedding-2B");
        assert_eq!(value["source"], "modelscope");
        assert!(value.get("recorded_at").is_none());
    }

    /// 未指定 focus_model / source 时字段应被省略，避免前端拿到 null 造成误判
    #[test]
    fn ui_intent_record_omits_absent_focus_fields() {
        let record = UiIntentRecord {
            panel: "logs".to_string(),
            focus_model: None,
            source: None,
            seq: 1,
            recorded_at: std::time::Instant::now(),
        };
        let value = serde_json::to_value(&record).expect("序列化失败");
        assert!(value.get("focus_model").is_none());
        assert!(value.get("source").is_none());
    }

    /// S1：ui_intent 60s TTL 过期自动丢弃与按 seq compare-and-clear 并发保护
    #[tokio::test]
    async fn ui_intent_ttl_expiry_and_compare_and_clear_by_seq() {
        let store = new_ui_intent_store();
        let seq1 = record_ui_intent(&store, "models", None, None).await;
        let seq2 = record_ui_intent(&store, "logs", None, None).await;
        assert_eq!(seq1, 1);
        assert_eq!(seq2, 2);

        // 旧 seq1 尝试清槽不得误伤较新 seq2
        assert!(!clear_ui_intent_if_seq(&store, seq1).await);
        assert!(has_unexpired_ui_intent(&store).await);
        // 匹配 seq2 清槽成功
        assert!(clear_ui_intent_if_seq(&store, seq2).await);
        assert!(!has_unexpired_ui_intent(&store).await);

        // 模拟超过 60s TTL 过期记录：has_unexpired 与 take_ui_intent 均应丢弃
        {
            let mut slot = store.lock().await;
            *slot = Some(UiIntentRecord {
                panel: "error".to_string(),
                focus_model: None,
                source: None,
                seq: 9,
                recorded_at: std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(UI_INTENT_TTL_SECS + 5))
                    .unwrap(),
            });
        }
        assert!(!has_unexpired_ui_intent(&store).await);
        assert!(take_ui_intent(&store).await.is_none());
    }

    /// S4：跨卷原子复制 `.part` 落盘与清理、扫描忽略 `*.part` / `*.tmp-*`、ModelScanCoordinator 共享与尾随重扫
    #[tokio::test]
    async fn s4_temp_artifacts_atomic_copy_and_scan_coordinator() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src_models");
        let dst_dir = tmp.path().join("dst_models");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        // 1. 扫盘忽略 *.part 与 *.tmp-*，且启动清理可清除它们
        let valid_gguf = dst_dir.join("valid-Q4_K_M.gguf");
        let part_gguf = dst_dir.join(".valid-Q4_K_M.gguf.123.part");
        let tmp_gguf = dst_dir.join("valid-Q4_K_M.gguf.tmp-999");
        std::fs::write(&valid_gguf, b"gguf-bytes").unwrap();
        std::fs::write(&part_gguf, b"partial").unwrap();
        std::fs::write(&tmp_gguf, b"temp").unwrap();

        let scanned_before = collect_all_ggufs(&dst_dir);
        assert_eq!(scanned_before.len(), 1);
        assert_eq!(scanned_before[0].1, "valid-Q4_K_M.gguf");

        let removed = cleanup_stale_model_temp_artifacts(&dst_dir);
        assert_eq!(removed.len(), 2);
        assert!(valid_gguf.exists());
        assert!(!part_gguf.exists());
        assert!(!tmp_gguf.exists());

        // 2. 异盘原子复制路径：先写 .part 再原子 rename 到目标并删除源文件
        let src_file = src_dir.join("move-me.gguf");
        let dst_file = dst_dir.join("move-me.gguf");
        std::fs::write(&src_file, b"hello-gguf-payload").unwrap();
        cross_volume_copy_atomic(&src_file, &dst_file).unwrap();
        assert!(!src_file.exists());
        assert_eq!(std::fs::read(&dst_file).unwrap(), b"hello-gguf-payload");

        // 3. ModelScanCoordinator 并发共享与尾随重扫
        let coord = Arc::new(ModelScanCoordinator::new());
        let (r1, r2) = tokio::join!(
            coord.scan_shared(dst_dir.clone(), 0, vec![]),
            coord.scan_shared(dst_dir.clone(), 0, vec![])
        );
        assert_eq!(r1.len(), r2.len());
        let r3 = coord.rescan_trailing(dst_dir.clone(), 1, vec![]).await;
        assert_eq!(r3.len(), r1.len());
    }

    /// 双槽位解耦验证：修改 embedding 模型不污染 active_language_model
    #[test]
    fn test_dual_slot_config_independence() {
        let mut config = crate::config::EngineConfig::default();
        config.active_language_model = Some("qwen2.5-7b@modelscope".to_string());

        // 模拟切换至 WeMM
        let is_embedding = true;
        let wemm_key = "wemm-2b@modelscope".to_string();
        if is_embedding {
            config.active_embedding_model = Some(wemm_key);
        } else {
            config.active_language_model = Some(wemm_key);
        }

        assert_eq!(config.active_language_model.as_deref(), Some("qwen2.5-7b@modelscope"), "主语言模型绝不能被 embedding 覆盖");
        assert_eq!(config.active_embedding_model.as_deref(), Some("wemm-2b@modelscope"));
    }

    /// 验证：未配置 active_embedding_model 时，扫描目录中包含 wemm 的模型能自动识别
    #[test]
    fn test_auto_detect_wemm_when_active_embedding_model_none() {
        let temp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let wemm_file = temp_dir.path().join("WeMM-Embedding-2B-Q8_0.gguf");
        std::fs::write(&wemm_file, b"dummy").expect("写入模型文件失败");

        let all_ggufs = collect_all_ggufs(temp_dir.path());
        let found_wemm = all_ggufs.iter().find(|(_, name)| {
            let nl = name.to_lowercase();
            !nl.contains("mmproj") && (nl.contains("wemm") || nl.contains("embedding"))
        }).map(|(p, _)| p.to_string_lossy().to_string());

        assert!(found_wemm.is_some(), "应自动匹配到已下载的 WeMM 模型");
        assert!(found_wemm.unwrap().contains("WeMM-Embedding-2B-Q8_0.gguf"));
    }

    /// 状态端点验证：未启动（current_model 为 None）时依然稳定输出 dual slots
    #[test]
    fn test_engine_status_serializes_dual_slots() {
        let status = crate::engine::EngineStatus {
            status: "stopped".to_string(),
            pid: 4242,
            instance_id: "test-instance-uuid".to_string(),
            revision: 3,
            user_data_dir: "C:\\Users\\test\\firefly-ai-folder".to_string(),
            language: None,
            active_backend: "cuda".to_string(),
            current_model: None,
            current_model_name: None,
            active_language_model: Some("qwen2.5-7b@modelscope".to_string()),
            active_embedding_model: Some("wemm-2b@modelscope".to_string()),
            models_dir: "C:\\models".to_string(),
            port: 38400,
            vram_usage_mb: None,
            hardware: crate::engine::HardwareSummary {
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
            },
            downgrade_info: None,
            runtime_params: None,
            last_error: None,
            last_error_code: None,
            last_stderr_tail: None,
            arbiter: None,
            wemm: crate::engine::EngineSseWeMMSummary::default(),
        };

        let val = serde_json::to_value(&status).expect("序列化失败");
        assert_eq!(val["status"], "stopped");
        assert_eq!(val["pid"], 4242);
        assert_eq!(val["instance_id"], "test-instance-uuid");
        assert_eq!(val["revision"], 3);
        assert_eq!(val["user_data_dir"], "C:\\Users\\test\\firefly-ai-folder");
        assert_eq!(val["current_model"], serde_json::Value::Null);
        assert_eq!(val["active_language_model"], "qwen2.5-7b@modelscope");
        assert_eq!(val["active_embedding_model"], "wemm-2b@modelscope");
    }

    /// 验证：即使目录下存在带前缀的投影模型（如 Ternary-Bonsai-2-27B-mmproj-BF16.gguf），
    /// scan_and_merge_models 绝不将其当成独立模型返回，也不会误将未下载主模型的预设标记为已下载！
    #[test]
    fn test_scan_and_merge_models_ignores_standalone_mmproj() {
        let unique_suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("test_mmproj_scan_{}", unique_suffix));
        let model_sub_dir = temp_dir.join("hub").join("models").join("prism-ml").join("Ternary-Bonsai-2-27B-gguf");
        std::fs::create_dir_all(&model_sub_dir).unwrap();

        // 仅创建投影模型文件，不创建主模型
        let mmproj_file = model_sub_dir.join("Ternary-Bonsai-2-27B-mmproj-BF16.gguf");
        std::fs::write(&mmproj_file, b"dummy mmproj content").unwrap();

        let scanned = scan_and_merge_models(&temp_dir, None, &[]);

        // 验证：绝对不能包含任何 mmproj 模型条目
        assert!(!scanned.iter().any(|m| {
            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("");
            id.to_lowercase().contains("mmproj") || name.to_lowercase().contains("mmproj")
        }), "包含 mmproj 的投影文件绝不能被作为独立模型返回");

        // 清理临时目录
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// 验证：is_model_matching_active 对各种模型 ID（含 tag、@来源后缀、大小写）均能精准识别激活槽位
    #[test]
    fn test_is_model_matching_active() {
        // 1. 完全相同或带 @来源 后缀
        assert!(is_model_matching_active(
            "prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf",
            Some("prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf@modelscope")
        ));

        // 2. 简略 ID 命中完整包含 tag 的槽位
        assert!(is_model_matching_active(
            "Ternary-Bonsai-2-27B-gguf",
            Some("prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf@modelscope")
        ));

        // 3. 不同模型绝不误判
        assert!(!is_model_matching_active(
            "qwen2.5-7b-instruct",
            Some("prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf@modelscope")
        ));

        // 4. 空槽位
        assert!(!is_model_matching_active("some-model", None));

        // 5. 跨 owner 同名仓库、跨量化、跨 @source 均严禁误判
        assert!(!is_model_matching_active(
            "LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M",
            Some("seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope")
        ));
        assert!(!is_model_matching_active(
            "seaeye/LFM3-VL-2B-GGUF:Q8_0",
            Some("seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope")
        ));
        assert!(!is_model_matching_active(
            "seaeye/LFM3-VL-2B-GGUF:Q4_K_M@huggingface",
            Some("seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope")
        ));
        assert!(is_model_matching_active(
            "seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope",
            Some("seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope")
        ));
    }

    /// 验证：resolve_model_downloader 在多版本并存时按版本降序选中新版（支持 --mmproj 的下载器）
    /// 防回归：曾因「read_dir 第一个命中即返回」随机选中 1.0.0，导致下载带 --mmproj 时报 Unknown argument。
    #[test]
    fn test_resolve_downloader_prefers_newer_version() {
        let temp = tempfile::tempdir().expect("临时目录");
        let bin_dir = temp.path().join("bin");
        let v1 = bin_dir.join("llama-model-download-1.0.0-win32-x64");
        let v2 = bin_dir.join("llama-model-download-master-v1.0.2-win32-x64");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        // 1.0.0 先创建，master 后创建，模拟 read_dir 任意顺序
        std::fs::write(v1.join("llama-model-download.exe"), b"old").unwrap();
        std::fs::write(v2.join("llama-model-download.exe"), b"new").unwrap();

        let chosen = resolve_model_downloader(&[bin_dir]);
        let chosen_str = chosen.to_string_lossy().to_string();
        assert!(
            chosen_str.contains("master-v1.0.2"),
            "应选中支持 --mmproj 的新版下载器，实际选中: {chosen_str}"
        );
    }

    /// 验证：build_downloader_args 优先使用模型列表的 quantization 字段，文件名提取仅作为 fallback
    #[test]
    fn test_build_downloader_args() {
        // 1. 优先：显式传入模型列表中的 quantization（如 "PTQ1_0"），非多模态强排他门禁追加 --mmproj none
        let args_explicit = build_downloader_args(
            "-ms",
            "prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf",
            Some("PTQ1_0"),
            Some(false),
            None,
            None,
            None,
        );
        assert_eq!(args_explicit, vec!["-ms", "prism-ml/Ternary-Bonsai-2-27B-gguf:PTQ1_0", "--mmproj", "none", "--json"]);

        // 2. 优先：自定义或非常规命名文件，但模型列表存在 quantization 字段时，优先按 quantization 构造
        let args_non_standard = build_downloader_args(
            "-ms",
            "prism-ml/Ternary-Bonsai-2-27B-gguf:custom_arbitrary_name.gguf",
            Some("PQ2_0"),
            None, // 缺省为非多模态
            None,
            None,
            None,
        );
        assert_eq!(args_non_standard, vec!["-ms", "prism-ml/Ternary-Bonsai-2-27B-gguf:PQ2_0", "--mmproj", "none", "--json"]);

        // 3. Fallback：未传入 explicit_quant 时，从文件名中提取标准量化标识
        let args_fallback_filename = build_downloader_args(
            "-ms",
            "prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf",
            None,
            Some(false),
            None,
            None,
            None,
        );
        assert_eq!(args_fallback_filename, vec!["-ms", "prism-ml/Ternary-Bonsai-2-27B-gguf:PTQ1_0", "--mmproj", "none", "--json"]);

        // 4. 常规量化模型 (如 Q4_K_M)：直接保持 repo:quant 格式
        let args_qwen = build_downloader_args("-ms", "Qwen/Qwen2.5-7B-Instruct-GGUF:Q4_K_M", None, Some(false), None, None, None);
        assert_eq!(args_qwen, vec!["-ms", "Qwen/Qwen2.5-7B-Instruct-GGUF:Q4_K_M", "--mmproj", "none", "--json"]);

        // 5. 多模态且显式指定 mmproj 短标签 (如 "f16")
        let args_vl_mmproj = build_downloader_args(
            "-ms",
            "OpenBMB/MiniCPM-V-2_6-gguf:Q4_K_M",
            None,
            Some(true),
            Some("f16"),
            Some("DSpark-BF16"),
            None,
        );
        assert_eq!(args_vl_mmproj, vec![
            "-ms", "OpenBMB/MiniCPM-V-2_6-gguf:Q4_K_M",
            "--mmproj", "f16",
            "--dspark", "DSpark-BF16",
            "--json"
        ]);

        // 6. 多模态但未指定 mmproj 短标签：自动推导为 auto
        let args_vl_auto = build_downloader_args(
            "-ms",
            "OpenBMB/MiniCPM-V-2_6-gguf:Q4_K_M",
            None,
            Some(true),
            None,
            None,
            None,
        );
        assert_eq!(args_vl_auto, vec![
            "-ms", "OpenBMB/MiniCPM-V-2_6-gguf:Q4_K_M",
            "--mmproj", "auto",
            "--json"
        ]);

        // 7. 定向补偿加速模型：非多模态但携带 dspark 短标签
        let args_dspark_only = build_downloader_args(
            "-ms",
            "OpenBMB/MiniCPM-V-2_6-gguf:Q4_K_M",
            None,
            Some(false),
            None,
            Some("DSpark-BF16"),
            None,
        );
        assert_eq!(args_dspark_only, vec![
            "-ms", "OpenBMB/MiniCPM-V-2_6-gguf:Q4_K_M",
            "--mmproj", "none",
            "--dspark", "DSpark-BF16",
            "--json"
        ]);

        // 8. Fallback：无模型列表 quantization 且文件名中提取不到量化 tag 时，拆分为精确文件参数 -ms repo -msf file
        let args_custom = build_downloader_args("-ms", "my-org/my-model:custom_weights.gguf", None, None, None, None, None);
        assert_eq!(args_custom, vec!["-ms", "my-org/my-model", "-msf", "custom_weights.gguf", "--mmproj", "none", "--json"]);

        // 9. HuggingFace 来源精确文件名：应使用 -hff
        let args_hf_file = build_downloader_args("-hf", "my-org/my-model:custom_weights.gguf", None, None, None, None, None);
        assert_eq!(args_hf_file, vec!["-hf", "my-org/my-model", "-hff", "custom_weights.gguf", "--mmproj", "none", "--json"]);

        // 10. MTP 草稿模型: 携带 draft_id 参数
        let args_draft = build_downloader_args(
            "-hf",
            "unsloth/gemma-4-E2B-it-qat-MTP-GGUF:UD-Q4_K_XL",
            None,
            Some(true),
            None,
            None,
            Some("NicklausCairns/gemma-4-E2B-it-qat-assistant-MTP-Q8_0"),
        );
        assert_eq!(args_draft, vec![
            "-hf", "unsloth/gemma-4-E2B-it-qat-MTP-GGUF:UD-Q4_K_XL",
            "--mmproj", "auto",
            "--draft", "NicklausCairns/gemma-4-E2B-it-qat-assistant-MTP-Q8_0",
            "--json"
        ]);
    }

    /// 验证 is_same_model 正确识别相同/不同模型，防止平滑重启逻辑误判
    #[test]
    fn test_is_same_model() {
        // 场景 1：完全不同模型（Bonsai vs Qwen）必须判定为不同模型（需要重启）
        let target_bonsai = "prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf@modelscope";
        let running_qwen = "C:\\Users\\test\\models\\hub\\models\\Qwen\\Qwen3.5-0.8B-GGUF\\Qwen3.5-0.8B-Q4_K_M.gguf";
        assert!(!is_same_model(target_bonsai, running_qwen), "Bonsai 与 Qwen 绝不能视为同一模型");

        // 场景 2：相同模型（ID 带文件名 vs 磁盘实际绝对路径）必须判定为同一模型（无需重启）
        let running_bonsai = "C:\\Users\\test\\models\\hub\\models\\prism-ml\\Ternary-Bonsai-2-27B-gguf\\Ternary-Bonsai-2-27B-PTQ1_0.gguf";
        assert!(is_same_model(target_bonsai, running_bonsai), "目标 Bonsai 与运行中的 Bonsai 绝对路径应判定为同一模型");

        // 场景 3：相同模型（repo 形式带 @source vs 物理文件路径）
        let target_qwen = "Qwen/Qwen3.5-0.8B-GGUF@modelscope";
        assert!(is_same_model(target_qwen, running_qwen), "Qwen 目标 ID 与 Qwen 物理文件应判定为同一模型");

        // 场景 4：同一绝对路径直接比对（路径分隔符规范化）
        let p_slash = "C:/Users/test/model.gguf";
        let p_backslash = "C:\\Users\\test\\model.gguf";
        assert!(is_same_model(p_slash, p_backslash));

        // 场景 5：不同 owner 同名仓库与同名 GGUF（seaeye vs LiquidAI）绝不可误判为同一模型
        let running_seaeye = "D:\\Firefly\\models\\hub\\models\\seaeye\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf";
        assert!(
            is_same_model("seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope", running_seaeye),
            "同 owner 应判定为同一模型"
        );
        assert!(
            !is_same_model("LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M@modelscope", running_seaeye),
            "不同 owner 同名仓库/同名 GGUF 绝不可误判为同一模型"
        );
        assert!(
            !is_same_model("seaeye/LFM3-VL-2B-GGUF:Q8_0@modelscope", running_seaeye),
            "同 owner 同仓库但不同量化绝不可误判为同一模型"
        );
        assert!(
            !is_same_model(
                "seaeye/LFM3-VL-2B-GGUF:Q4_K_M@huggingface",
                "seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope"
            ),
            "显式不同 @source 绝不可误判为同一模型"
        );
        // 场景 6：UNC 路径、多冒号及冒号前缀不被误判为结构化 (owner, repo)，且 _GGUF 后缀与 -GGUF 规范化等价
        assert_eq!(extract_structured_repo_identity_from_id("\\\\server\\share"), None);
        assert_eq!(extract_structured_repo_identity_from_id("seaeye/LFM3-VL-2B-GGUF:Q4_K_M:extra"), None);
        assert_eq!(extract_structured_repo_identity_from_id("foo:owner/repo"), None);
        assert_eq!(
            extract_structured_repo_identity_from_id("seaeye/LFM3_VL_2B_GGUF:Q4_K_M"),
            Some(("seaeye".to_string(), "lfm3-vl-2b".to_string()))
        );
        // 场景 7：同 owner 下不同变体仓库（-Heretic vs 官方）绝不可误判为同一模型
        assert!(
            !is_same_model(
                "sameorg/Demo-2B-GGUF:Q4_K_M",
                "D:\\Firefly\\models\\hub\\models\\sameorg\\Demo-2B-Heretic-GGUF\\Demo-2B-Q4_K_M.gguf"
            ),
            "同 owner 下不同变体仓库绝不可误判为同一模型"
        );
    }

    /// 验证 verify_model_artifacts 在跨 owner 同名仓库与同名 GGUF 场景下严格隔离
    #[test]
    fn test_verify_model_artifacts_cross_owner_isolation() {
        let unique = format!(
            "ff_verify_cross_owner_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let seaeye_dir = root.join("hub").join("models").join("seaeye").join("LFM3-VL-2B-GGUF");
        std::fs::create_dir_all(&seaeye_dir).expect("create temp seaeye model dir");

        let gguf_path = seaeye_dir.join("LFM3-VL-2B-Q4_K_M.gguf");
        let file = std::fs::File::create(&gguf_path).expect("create temp gguf");
        // verify_model_artifacts 要求主模型文件大于 10MB
        file.set_len(11 * 1024 * 1024).expect("set temp gguf len");
        drop(file);

        let (seaeye_main, _) =
            verify_model_artifacts(&root, "seaeye/LFM3-VL-2B-GGUF:Q4_K_M", false);
        let (liquid_main, _) =
            verify_model_artifacts(&root, "LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M", false);

        let _ = std::fs::remove_dir_all(&root);

        assert!(seaeye_main, "seaeye 自身落盘文件应判定主模型就绪");
        assert!(
            !liquid_main,
            "LiquidAI 绝不可借用 seaeye 目录下同名 LFM3-VL-2B-Q4_K_M.gguf 判定主模型就绪"
        );
    }

    /// 回归测试：verify_model_artifacts 必须正确识别 ModelScope/HF 仓库中文件名与仓库名存在
    /// 分隔符差异（如 `-i1-GGUF` 对应 `.i1-Q4_K_M.gguf`）、短文件名或紧凑量化（`q4km` vs `Q4_K_M`）的主模型文件
    #[test]
    fn test_verify_model_artifacts_imatrix_dot_and_repo_dir() {
        let unique = format!(
            "ff_verify_imatrix_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);

        // 1. ModelScope 真实仓库场景：仓库名含 `-i1-GGUF`，落盘文件名含 `.i1-Q4_K_M.gguf`
        let repo_dir = root
            .join("hub")
            .join("models")
            .join("seaeye")
            .join("MiniCPM5-1B-Flawless-Peymandc-i1-GGUF");
        std::fs::create_dir_all(&repo_dir).expect("create temp repo dir");
        let gguf_path = repo_dir.join("MiniCPM5-1B-Flawless-Peymandc.i1-Q4_K_M.gguf");
        let file = std::fs::File::create(&gguf_path).expect("create temp gguf");
        file.set_len(11 * 1024 * 1024).expect("set temp gguf len");
        drop(file);

        let (matched_ms, _) = verify_model_artifacts(
            &root,
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q4_K_M",
            false,
        );
        let (wrong_quant, _) = verify_model_artifacts(
            &root,
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q8_0",
            false,
        );

        // 2. 短文件名 + 紧凑量化（q4km vs Q4_K_M）
        let heretic_dir = root
            .join("hub")
            .join("models")
            .join("zensignGG")
            .join("MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF");
        std::fs::create_dir_all(&heretic_dir).expect("create heretic dir");
        let heretic_path = heretic_dir.join("minicpm5_1b_heretic_q4km.gguf");
        let hf = std::fs::File::create(&heretic_path).expect("create heretic gguf");
        hf.set_len(11 * 1024 * 1024).expect("set heretic len");
        drop(hf);

        let (matched_compact, _) = verify_model_artifacts(
            &root,
            "zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4_K_M",
            false,
        );

        // 3. 根目录平铺文件（无 hub/models/owner/repo 层级，仅靠分隔符归一匹配）
        let flat_root = root.join("flat_only");
        std::fs::create_dir_all(&flat_root).expect("create flat dir");
        let flat_path = flat_root.join("MiniCPM5-1B-Flawless-Peymandc.i1-Q4_K_M.gguf");
        let ff = std::fs::File::create(&flat_path).expect("create flat gguf");
        ff.set_len(11 * 1024 * 1024).expect("set flat len");
        drop(ff);

        let (matched_flat, _) = verify_model_artifacts(
            &flat_root,
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q4_K_M",
            false,
        );

        // 4. 小于 10MB 的残缺文件必须继续拦截
        let tiny_root = root.join("tiny_only");
        let tiny_dir = tiny_root
            .join("hub")
            .join("models")
            .join("seaeye")
            .join("MiniCPM5-1B-Flawless-Peymandc-i1-GGUF");
        std::fs::create_dir_all(&tiny_dir).expect("create tiny dir");
        let tiny_path = tiny_dir.join("MiniCPM5-1B-Flawless-Peymandc.i1-Q4_K_M.gguf");
        let tf = std::fs::File::create(&tiny_path).expect("create tiny gguf");
        tf.set_len(1024 * 1024).expect("set tiny len");
        drop(tf);

        let (matched_tiny, _) = verify_model_artifacts(
            &tiny_root,
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q4_K_M",
            false,
        );

        // 5. 同名目录绝不可被 Step 1 误命中为文件（锁死 is_file()）
        let dir_only_root = root.join("dir_only");
        let fake_dir = dir_only_root.join("seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF");
        std::fs::create_dir_all(&fake_dir).expect("create fake model dir");
        let found_dir = find_model_file(
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF",
            &dir_only_root,
            &[],
        );

        // 6. 仅存在 >=10MB 伴生文件（mmproj / dspark）时不可判定主模型就绪
        let comp_root = root.join("companion_only");
        let comp_dir = comp_root
            .join("hub")
            .join("models")
            .join("seaeye")
            .join("MiniCPM5-1B-Flawless-Peymandc-i1-GGUF");
        std::fs::create_dir_all(&comp_dir).expect("create companion dir");
        for cname in [
            "mmproj-MiniCPM5-1B-Flawless-Peymandc.i1-Q4_K_M.gguf",
            "MiniCPM5-1B-dspark-Q4_K_M.gguf",
        ] {
            let cf = std::fs::File::create(comp_dir.join(cname)).expect("create companion gguf");
            cf.set_len(11 * 1024 * 1024).expect("set companion len");
            drop(cf);
        }
        let (matched_companion_only, _) = verify_model_artifacts(
            &comp_root,
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q4_K_M",
            false,
        );

        // 7. 同目录多量化并存时精确选择目标量化
        let q8_path = repo_dir.join("MiniCPM5-1B-Flawless-Peymandc.i1-Q8_0.gguf");
        let q8f = std::fs::File::create(&q8_path).expect("create q8 gguf");
        q8f.set_len(11 * 1024 * 1024).expect("set q8 len");
        drop(q8f);
        let all_in_root = collect_all_ggufs(&root);
        let found_q8 = find_model_file(
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q8_0",
            &root,
            &all_in_root,
        );

        // 8. 孪生门禁 is_model_matching_active / is_same_model 兼容平铺 `.i1` 与逻辑 `-i1`
        let active_matches_dot = is_model_matching_active(
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q4_K_M",
            Some("D:\\models\\MiniCPM5-1B-Flawless-Peymandc.i1-Q4_K_M.gguf"),
        );
        let same_model_dot = is_same_model(
            "seaeye/MiniCPM5-1B-Flawless-Peymandc-i1-GGUF:Q4_K_M",
            "D:\\models\\MiniCPM5-1B-Flawless-Peymandc.i1-Q4_K_M.gguf",
        );

        let _ = std::fs::remove_dir_all(&root);

        assert!(matched_ms, "ModelScope 仓库下 .i1-Q4_K_M.gguf 应判定主模型就绪");
        assert!(!wrong_quant, "量化不匹配（Q8_0 vs Q4_K_M）绝不可误判就绪");
        assert!(matched_compact, "仓库内短文件名 + 紧凑量化 q4km 应匹配 Q4_K_M");
        assert!(matched_flat, "平铺目录下 .i1 与 -i1 分隔符差异应正确匹配");
        assert!(!matched_tiny, "小于 10MB 的残缺文件必须判定未完成");
        assert!(found_dir.is_none(), "同名目录不可被 find_model_file 误命中");
        assert!(!matched_companion_only, "仅含 >=10MB 伴生文件时不可误判主模型就绪");
        assert_eq!(found_q8, Some(q8_path), "同目录多量化并存时应精确命中 Q8_0");
        assert!(active_matches_dot, "is_model_matching_active 应兼容平铺 .i1 与逻辑 -i1");
        assert!(same_model_dot, "is_same_model 应兼容平铺 .i1 与逻辑 -i1");
    }

    /// 验证 is_engine_dir_matching_backend 精准匹配后端，避免淘汰旧版本时误伤或遗漏
    #[test]
    fn test_is_engine_dir_matching_backend() {
        // Vulkan 与 Vulkan-Compat 严格隔离
        assert!(is_engine_dir_matching_backend("llama-b11063-bin-win-vulkan-x64", "vulkan"));
        assert!(!is_engine_dir_matching_backend("llama-b11095-bin-win-vulkan-compat-x64", "vulkan"), "vulkan 不应误伤 vulkan-compat");
        assert!(is_engine_dir_matching_backend("llama-b11095-bin-win-vulkan-compat-x64", "vulkan-compat"));

        // AMD ROCm 与 HIP 兼容匹配
        assert!(is_engine_dir_matching_backend("llama-b11063-bin-win-rocm-10.0-x64", "rocm"));
        assert!(is_engine_dir_matching_backend("llama-b10152-bin-win-hip-x64", "hip"));
        assert!(is_engine_dir_matching_backend("llama-b10152-bin-win-hip-x64", "rocm"));
        assert!(is_engine_dir_matching_backend("llama-b11063-bin-win-rocm-10.0-x64", "hip"));

        // CUDA 12 与 13 隔离
        assert!(is_engine_dir_matching_backend("llama-b11063-bin-win-cuda-12.4-x64", "cuda"));
        assert!(is_engine_dir_matching_backend("llama-b11063-bin-win-cuda-12.4-x64", "cuda12"));
        assert!(!is_engine_dir_matching_backend("llama-b11095-bin-win-cuda-13.4-x64", "cuda12"));
        assert!(is_engine_dir_matching_backend("llama-b11095-bin-win-cuda-13.4-x64", "cuda134"));
        assert!(!is_engine_dir_matching_backend("llama-b11063-bin-win-cuda-12.4-x64", "cuda134"));

        // Metal (macOS)
        assert!(is_engine_dir_matching_backend("llama-b11063-bin-macos-arm64", "metal"));

        // CPU 指令集阶梯匹配与隔离
        assert!(is_engine_dir_matching_backend("llama-b11011-bin-win-cpu-x64", "cpu"));
        assert!(!is_engine_dir_matching_backend("llama-b11095-bin-win-cpu-avx-x64", "cpu"), "通用 cpu 不应误伤定制 cpu-avx");
        assert!(!is_engine_dir_matching_backend("llama-b11095-bin-win-cpu-noavx-x64", "cpu"), "通用 cpu 不应误伤定制 cpu-noavx");
        assert!(is_engine_dir_matching_backend("llama-b11095-bin-win-cpu-avx-x64", "cpu-avx"));
        assert!(is_engine_dir_matching_backend("llama-b11095-bin-win-cpu-noavx-x64", "cpu-noavx"));

        // 非 llama 目录绝不匹配
        assert!(!is_engine_dir_matching_backend("fastfetch-2.62.0-win32-x64", "vulkan"));
        assert!(!is_engine_dir_matching_backend("llama-model-download-1.0.0-win32-x64", "cpu"));
    }

    /// 验证 compact 量化类型（如 q4km）与标准量化类型（如 q4_k_m）的正确提取及规范化等价
    #[test]
    fn test_extract_quant_tag_compact() {
        let raw_cpm = extract_quant_tag_from_name("minicpm5_1b_heretic_q4km.gguf");
        assert_eq!(raw_cpm, Some("q4km".to_string()));
        assert_eq!(extract_quant_tag_from_name("Q4KM"), Some("q4km".to_string()));
        assert_eq!(extract_quant_tag_from_name("Q4_K_M"), Some("q4_k_m".to_string()));
        assert_eq!(extract_quant_tag_from_name("q4ks"), Some("q4ks".to_string()));
        assert_eq!(extract_quant_tag_from_name("q5km"), Some("q5km".to_string()));
        assert_eq!(extract_quant_tag_from_name("q8_0"), Some("q8_0".to_string()));

        // 验证去下划线后 compact 与标准格式判定完全等价
        assert_eq!(
            raw_cpm.as_deref().unwrap().replace('_', ""),
            "q4_k_m".replace('_', "")
        );
    }

    /// 验证 find_model_file 精准匹配 MiniCPM5，杜绝误匹配到 Bonsai 等其他模型
    #[test]
    fn test_find_model_file_minicpm5() {
        let models_dir = std::path::PathBuf::from("C:\\Users\\test\\AppData\\Roaming\\com.firefly.ai-engine\\models");
        let minicpm5_path = models_dir.join("hub\\models\\zensignGG\\MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF\\minicpm5_1b_heretic_q4km.gguf");
        let bonsai_path = models_dir.join("hub\\models\\prism-ml\\Ternary-Bonsai-2-27B-gguf\\Ternary-Bonsai-2-27B-PQ2_0.gguf");

        let all_ggufs = vec![
            (bonsai_path.clone(), "Ternary-Bonsai-2-27B-PQ2_0.gguf".to_string()),
            (minicpm5_path.clone(), "minicpm5_1b_heretic_q4km.gguf".to_string()),
        ];

        // 场景 1：使用标准 ModelScope ID 带量化后缀:Q4KM@modelscope
        let model_id_with_source = "zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM@modelscope";
        let found = find_model_file(model_id_with_source, &models_dir, &all_ggufs);
        assert_eq!(found, Some(minicpm5_path.clone()), "必须精准匹配到 MiniCPM5，绝不可落到 Bonsai");

        // 场景 2：使用标准 ModelScope ID 带量化后缀:Q4KM
        let model_id = "zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM";
        let found2 = find_model_file(model_id, &models_dir, &all_ggufs);
        assert_eq!(found2, Some(minicpm5_path.clone()), "无源后缀 ID 也必须精准匹配 MiniCPM5");

        // 场景 3：直接传物理文件绝对路径
        let found_abs = find_model_file(minicpm5_path.to_str().unwrap(), &models_dir, &all_ggufs);
        assert_eq!(found_abs, Some(minicpm5_path.clone()));

        // 场景 4：不存在的模型 ID 必须返回 None，不能误匹配到任何其它模型
        let not_exist = "non-existent-author/NonExistentModel-GGUF:Q4KM";
        let found_none = find_model_file(not_exist, &models_dir, &all_ggufs);
        assert_eq!(found_none, None, "未下载的模型必须返回 None");

        // 场景 5：不同 owner 同名仓库（seaeye vs LiquidAI）绝不可跨 owner 串台
        let seaeye_lfm3 = models_dir.join("hub\\models\\seaeye\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf");
        let lfm3_ggufs = vec![
            (seaeye_lfm3.clone(), "LFM3-VL-2B-Q4_K_M.gguf".to_string()),
        ];
        assert_eq!(
            find_model_file("seaeye/LFM3-VL-2B-GGUF:Q4_K_M", &models_dir, &lfm3_ggufs),
            Some(seaeye_lfm3.clone()),
            "同 owner 仓库应精准命中"
        );
        assert_eq!(
            find_model_file("LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M", &models_dir, &lfm3_ggufs),
            None,
            "不同 owner 同名仓库绝不可跨 owner 误命中 seaeye 物理文件"
        );
    }

    /// 验证 HTTP Content-Range 报头解析与容错
    #[test]
    fn test_parse_content_range_total() {
        assert_eq!(parse_content_range_total("bytes 0-0/12345678"), Some(12345678));
        assert_eq!(parse_content_range_total("bytes 0-4194303/52428800"), Some(52428800));
        assert_eq!(parse_content_range_total("bytes 100-200/9999"), Some(9999));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("invalid_header"), None);
    }

    /// 验证并发分块元数据 JSON 序列化与断点恢复往返
    #[test]
    fn test_download_block_meta_serialization() {
        let meta = DownloadBlockMeta {
            version: 1,
            total_bytes: 104857600,
            block_size: 4194304,
            total_blocks: 25,
            completed_blocks: vec![0, 1, 2, 5, 8],
        };
        let json = serde_json::to_string(&meta).expect("序列化应成功");
        let decoded: DownloadBlockMeta = serde_json::from_str(&json).expect("反序列化应成功");
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.total_bytes, 104857600);
        assert_eq!(decoded.total_blocks, 25);
        assert_eq!(decoded.completed_blocks, vec![0, 1, 2, 5, 8]);
    }

    /// 验证 4MiB 分块网格边界与封顶计算
    #[test]
    fn test_block_grid_range_clamping() {
        let total_bytes: u64 = 10 * 1024 * 1024; // 10 MiB
        let block_size = ENGINE_DOWNLOAD_BLOCK_SIZE; // 4 MiB
        let total_blocks = ((total_bytes + block_size - 1) / block_size) as usize;
        assert_eq!(total_blocks, 3); // 4 + 4 + 2 = 10 MiB

        // Block 0: 0 .. 4MiB - 1
        let s0 = 0 * block_size;
        let e0 = std::cmp::min(s0 + block_size - 1, total_bytes - 1);
        assert_eq!(s0, 0);
        assert_eq!(e0, 4 * 1024 * 1024 - 1);

        // Block 1: 4MiB .. 8MiB - 1
        let s1 = 1 * block_size;
        let e1 = std::cmp::min(s1 + block_size - 1, total_bytes - 1);
        assert_eq!(s1, 4 * 1024 * 1024);
        assert_eq!(e1, 8 * 1024 * 1024 - 1);

        // Block 2: 8MiB .. 10MiB - 1 (封顶截断)
        let s2 = 2 * block_size;
        let e2 = std::cmp::min(s2 + block_size - 1, total_bytes - 1);
        assert_eq!(s2, 8 * 1024 * 1024);
        assert_eq!(e2, 10 * 1024 * 1024 - 1);
        assert_eq!(e2 - s2 + 1, 2 * 1024 * 1024);
    }

    /// 回归测试：同毫秒并发调用 new_task_id 必须产出严格唯一的任务 ID，防止模型与引擎下载任务互相覆写
    #[test]
    fn test_new_task_id_unique_in_same_millisecond() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..100 {
            let id = new_task_id();
            assert!(id.starts_with("task_"));
            assert!(ids.insert(id), "new_task_id 在连续调用中发生了重复碰撞");
        }
        assert_eq!(ids.len(), 100);
    }

    /// 验证启动自检最佳引擎判定与 engine_list 规则严格同源（含仅装保底 CPU 时仍判定最佳 GPU 未安装）
    #[test]
    fn test_resolve_best_engine_for_hardware() {
        // NVIDIA 驱动 >= 560：最佳为 cuda134；即使已装 cpu，cuda134 未装仍应判定 is_installed=false
        let r = resolve_best_engine_for_hardware(
            false, "cuda", "NVIDIA GeForce RTX 4070", Some(true), Some(true),
            true, true, false, false, false, false, false, false, true, true,
        );
        assert_eq!(r, BestEngineResolution { backend: "cuda134".to_string(), is_installed: false });

        // NVIDIA 驱动仅满足 CUDA 12.4：最佳为 cuda
        let r = resolve_best_engine_for_hardware(
            false, "cuda", "NVIDIA GeForce RTX 3060", Some(true), Some(true),
            false, true, false, false, true, false, false, false, false, false,
        );
        assert_eq!(r, BestEngineResolution { backend: "cuda".to_string(), is_installed: true });

        // NVIDIA 驱动过旧：降级最佳为 vulkan
        let r = resolve_best_engine_for_hardware(
            false, "cuda", "NVIDIA GeForce GTX 1060", Some(true), Some(true),
            false, false, false, false, false, false, false, false, false, false,
        );
        assert_eq!(r, BestEngineResolution { backend: "vulkan".to_string(), is_installed: false });

        // macOS Apple Silicon：最佳为 metal
        let r = resolve_best_engine_for_hardware(
            true, "metal", "Apple M3", None, None,
            false, false, false, false, false, false, false, false, true, true,
        );
        assert_eq!(r, BestEngineResolution { backend: "metal".to_string(), is_installed: false });

        // 纯 CPU 无 AVX2 有 AVX：最佳为 cpu-avx
        let r = resolve_best_engine_for_hardware(
            false, "cpu", "", Some(false), Some(true),
            false, false, false, false, false, false, false, false, false, false,
        );
        assert_eq!(r, BestEngineResolution { backend: "cpu-avx".to_string(), is_installed: false });
    }

    /// 验证原子查重与占位函数对同一后端在途任务幂等复用，对已失败任务允许重建
    #[test]
    fn test_reserve_or_reuse_engine_download_task_atomic_dedup() {
        let mut tasks: HashMap<String, DownloadTask> = HashMap::new();
        let (id1, _, reused1) = reserve_or_reuse_engine_download_task(&mut tasks, "cuda134");
        assert!(!reused1);
        assert_eq!(tasks.len(), 1);

        // 同一后端第二次请求必须复用同一 task_id，不新增条目
        let (id2, _, reused2) = reserve_or_reuse_engine_download_task(&mut tasks, "cuda134");
        assert!(reused2);
        assert_eq!(id1, id2);
        assert_eq!(tasks.len(), 1);

        // 终态为 Error 后允许重新创建任务
        tasks.get_mut(&id1).unwrap().status = DownloadStatus::Error;
        let (id3, _, reused3) = reserve_or_reuse_engine_download_task(&mut tasks, "cuda134");
        assert!(!reused3);
        assert_ne!(id1, id3);
        assert_eq!(tasks.len(), 2);
    }

    /// 轻量级 tracing 日志级别计数订阅器，用于验证 warn! / error! 降噪契约
    struct LevelCountSubscriber {
        warns: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        errors: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tracing::Subscriber for LevelCountSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            match *event.metadata().level() {
                tracing::Level::WARN => {
                    self.warns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                tracing::Level::ERROR => {
                    self.errors.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                _ => {}
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// AC-4 & AC-9：验证 check_no_model 覆盖全部 6 个缺模型键（含带/不带闭合 `]` 与 `.context()` 包装链），并对 OOM 返回 false
    #[test]
    fn test_check_no_model_six_keys_context_chain_and_negative_oom() {
        assert_eq!(NO_MODEL_ERROR_KEYS.len(), 6);

        let positive_cases = [
            "[I18N:MODEL_NO_GGUF_IN_DIR]",
            "[I18N:MODEL_FILE_NOT_FOUND_BY_ID|model=qwen2.5-7b]",
            "[I18N:MODEL_FILE_NOT_FOUND_BY_ID]",
            "[I18N:MODEL_PATH_NOT_EXISTS|path=/models/missing.gguf]",
            "[I18N:MODEL_PATH_NOT_EXISTS]",
            "[I18N:EMBEDDING_MODEL_NOT_FOUND]",
            "[I18N:EMBEDDING_MODEL_FILE_NOT_FOUND|model=bge-m3]",
            "[I18N:EMBEDDING_MODEL_FILE_NOT_FOUND]",
            "[I18N:EMBEDDING_MODEL_PATH_NOT_EXISTS|path=/models/emb.gguf]",
            "[I18N:EMBEDDING_MODEL_PATH_NOT_EXISTS]",
        ];

        for msg in positive_cases {
            let direct = anyhow::anyhow!("{}", msg);
            assert!(check_no_model(&direct), "直接错误应命中 check_no_model: {}", msg);

            let wrapped = direct.context("启动推理子进程失败");
            assert!(check_no_model(&wrapped), ".context() 包装链应命中 check_no_model: {}", msg);
        }

        // AC-9 负向：OOM 与一般运行崩溃绝不可误判为缺模型
        let oom = anyhow::anyhow!("[I18N:MODEL_LOAD_OOM]");
        assert!(!check_no_model(&oom), "OOM 错误严禁命中 check_no_model");
        let oom_wrapped = oom.context("启动 Language Worker 失败");
        assert!(!check_no_model(&oom_wrapped), "包装后的 OOM 错误严禁命中 check_no_model");
    }

    /// AC-4 & AC-9：验证 map_worker_start_error 与 api.rs:5030 前置分支的 HTTP 422/500 契约与日志级别
    #[test]
    fn test_start_engine_error_mapping_422_and_500_contract() {
        // 1. api.rs:5030 embedding 前置无模型分支
        {
            let warns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sub = LevelCountSubscriber { warns: warns.clone(), errors: errors.clone() };
            let (status, Json(body)) = tracing::subscriber::with_default(sub, no_embedding_model_precheck_response);
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["success"], false);
            assert_eq!(body["code"], "no_model_installed");
            assert_eq!(body["mode"], "embedding");
            assert_eq!(body["error"], "[I18N:EMBEDDING_MODEL_NOT_FOUND]");
            assert_eq!(warns.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(errors.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        // 2. 全部 6 个缺模型键（含 .context() 包装）在 language / embedding 模式下均返回 422 + warn!（零 error!）
        let cases = [
            ("language", "[I18N:MODEL_NO_GGUF_IN_DIR]"),
            ("language", "[I18N:MODEL_FILE_NOT_FOUND_BY_ID|model=foo]"),
            ("language", "[I18N:MODEL_PATH_NOT_EXISTS|path=/tmp/a.gguf]"),
            ("embedding", "[I18N:EMBEDDING_MODEL_NOT_FOUND]"),
            ("embedding", "[I18N:EMBEDDING_MODEL_FILE_NOT_FOUND|model=bge]"),
            ("embedding", "[I18N:EMBEDDING_MODEL_PATH_NOT_EXISTS|path=/tmp/b.gguf]"),
        ];
        for (mode, msg) in cases {
            let warns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sub = LevelCountSubscriber { warns: warns.clone(), errors: errors.clone() };
            let err = anyhow::anyhow!("{}", msg).context("worker precheck");
            let (status, Json(body)) = tracing::subscriber::with_default(sub, || map_worker_start_error(mode, err));
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "mode={} msg={}", mode, msg);
            assert_eq!(body["success"], false);
            assert_eq!(body["code"], "no_model_installed");
            assert_eq!(body["mode"], mode);
            assert!(body["error"].as_str().is_some());
            assert_eq!(warns.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(errors.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        // 3. 既有 check_no_engine 422 行为不被破坏
        {
            let warns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sub = LevelCountSubscriber { warns: warns.clone(), errors: errors.clone() };
            let err: anyhow::Error = crate::engine::scheduler::SchedulerError::NoEngineInstalled.into();
            let (status, Json(body)) = tracing::subscriber::with_default(sub, || map_worker_start_error("language", err));
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["success"], false);
            assert_eq!(body["code"], "no_engine_installed");
            assert_eq!(body["mode"], "language");
            assert_eq!(body["error"], "[I18N:ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE]");
            assert_eq!(warns.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(errors.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        // 4. AC-9 负向：OOM 仍映射为 HTTP 500 并记 error!
        {
            let warns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sub = LevelCountSubscriber { warns: warns.clone(), errors: errors.clone() };
            let err = anyhow::anyhow!("[I18N:MODEL_LOAD_OOM]");
            let (status, Json(body)) = tracing::subscriber::with_default(sub, || map_worker_start_error("language", err));
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body["success"], false);
            assert_eq!(body["mode"], "language");
            assert!(body.get("code").is_none());
            assert_eq!(body["error"], "[I18N:MODEL_LOAD_OOM]");
            assert_eq!(warns.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(errors.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    /// #221：验证 POST /api/engine/language (200/400/500 零副作用) 与 GET /api/engine/status?lang= 零磁盘 I/O 查表
    #[tokio::test]
    async fn test_resolve_model_name_post_engine_language_200_400_500_contract() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let tmp = tempfile::tempdir().unwrap();
        let meta_dir = tmp.path().join("meta");
        std::fs::create_dir_all(&meta_dir).unwrap();
        std::fs::write(
            meta_dir.join("model_zh-CN.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 中文","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();
        std::fs::write(
            meta_dir.join("model_en-US.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 English","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();
        std::fs::write(
            meta_dir.join("model_ja-JP.json"),
            r#"{"models":[{"id":"zensignGG/MiniCPM5-1B-heretic-GGUF","name":"MiniCPM5 日本語","quantization":"Q4_K_M"}]}"#,
        )
        .unwrap();

        let mut cfg = crate::config::EngineConfig::default();
        cfg.data_dir = tmp.path().to_path_buf();
        cfg.models_dir = tmp.path().join("models");
        let config = Arc::new(tokio::sync::Mutex::new(cfg));
        let hardware = Arc::new(crate::hardware::HardwareDetector::new(vec![]));
        let compliance = crate::hardware::DriverComplianceService::new();
        let proxy_state = crate::server::proxy::ProxyState::new();
        let coordinator = crate::engine::EngineCoordinator::new(
            hardware,
            compliance,
            vec![],
            config.clone(),
            proxy_state,
        );

        // 预计算 10 语种不可变快照，同时保留规范 active_model_name 供 api.rs:4439 精确匹配
        let snapshot = Arc::new(crate::engine::ModelNamesSnapshot::precompute(
            std::path::Path::new("MiniCPM5-1B-heretic-Q4_K_M.gguf"),
            Some("zensignGG/MiniCPM5-1B-heretic-GGUF"),
            &[],
            &[meta_dir.clone()],
        ));
        *coordinator.active_model_name.lock().await =
            Some("zensignGG/MiniCPM5-1B-heretic-GGUF".to_string());
        *coordinator.active_model_names.lock().await = Some(snapshot);
        *coordinator.running_model.lock().await =
            Some("MiniCPM5-1B-heretic-Q4_K_M.gguf".to_string());
        coordinator.guard.mark_running().await;

        // 物理删除元数据目录，验证后续所有 status 查询均 100% 零磁盘 I/O
        std::fs::remove_dir_all(&meta_dir).unwrap();

        let state = AppState {
            coordinator: coordinator.clone(),
            download_tasks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            active_child_pids: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            model_downloader_path: Arc::new(PathBuf::new()),
            model_meta_dirs: Arc::new(vec![]),
            app_handle: None,
            ui_intent: Arc::new(tokio::sync::Mutex::new(None)),
            models_dir_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            engine_extract_lock: Arc::new(tokio::sync::Mutex::new(())),
            custom_models_rev: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            model_scan_coordinator: Arc::new(ModelScanCoordinator::new()),
        };
        let app = management_routes().with_state(state);

        // 1. 400：非法/路径穿越/非白名单语言
        for bad in ["../etc/passwd", "xx-YY", ""] {
            let req = Request::builder()
                .method("POST")
                .uri("/api/engine/language")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "language": bad }).to_string()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "非法语言 {} 必须返 400", bad);
            let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["ok"], false);
            assert_eq!(body["error"], "invalid_language");
        }
        assert_eq!(config.lock().await.language, None, "400 失败不得污染内存 language");

        // 2. 200：合法语言 en_US 归一为 en-US 并持久化
        let req = Request::builder()
            .method("POST")
            .uri("/api/engine/language")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "language": "en_US" }).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["language"], "en-US");
        assert_eq!(config.lock().await.language.as_deref(), Some("en-US"));

        // 3. 200 幂等：规范化后同语种直返 200
        let req_idem = Request::builder()
            .method("POST")
            .uri("/api/engine/language")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "language": "en-US" }).to_string()))
            .unwrap();
        let resp_idem = app.clone().oneshot(req_idem).await.unwrap();
        assert_eq!(resp_idem.status(), StatusCode::OK);

        // 4. GET /api/engine/status 与 ?lang= 覆盖 & 非法值软回退（且 0 磁盘 I/O）
        let resp_default = app
            .clone()
            .oneshot(Request::builder().uri("/api/engine/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_default.status(), StatusCode::OK);
        let st_default: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp_default.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(st_default["current_model_name"], "MiniCPM5 English");

        let resp_ja = app
            .clone()
            .oneshot(Request::builder().uri("/api/engine/status?lang=ja-JP").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_ja.status(), StatusCode::OK);
        let st_ja: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp_ja.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(st_ja["current_model_name"], "MiniCPM5 日本語");

        let resp_bad_query = app
            .clone()
            .oneshot(Request::builder().uri("/api/engine/status?lang=../invalid").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_bad_query.status(), StatusCode::OK, "非法 ?lang= 必须软回退不得返 400");
        let st_bad: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp_bad_query.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(st_bad["current_model_name"], "MiniCPM5 English");

        // 5. active_model_name 仍保留规范模型 ID，不因多语言快照被破坏
        assert_eq!(
            coordinator.active_model_name.lock().await.as_deref(),
            Some("zensignGG/MiniCPM5-1B-heretic-GGUF")
        );

        // 6. 500 零内存副作用：将 data_dir 指向普通文件模拟持久化失败
        let blocker_file = tmp.path().join("not-a-dir");
        std::fs::write(&blocker_file, "blocker").unwrap();
        config.lock().await.data_dir = blocker_file;

        let req_fail = Request::builder()
            .method("POST")
            .uri("/api/engine/language")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "language": "ja-JP" }).to_string()))
            .unwrap();
        let resp_fail = app.clone().oneshot(req_fail).await.unwrap();
        assert_eq!(resp_fail.status(), StatusCode::INTERNAL_SERVER_ERROR, "持久化失败必须直返 500");
        assert_eq!(
            config.lock().await.language.as_deref(),
            Some("en-US"),
            "持久化失败时必须保持零内存副作用，原 language 不得被改写为 ja-JP"
        );
    }

    #[test]
    fn test_is_running_model_in_dir_canonical_and_native() {
        let tmp = tempfile::tempdir().unwrap();
        let model_dir = tmp.path().join("hub").join("models").join("Qwen").join("Qwen2.5-1.5B-GGUF");
        let other_dir = tmp.path().join("hub").join("models").join("Other").join("Other-GGUF");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();

        let model_file = model_dir.join("qwen2.5-1.5b-q4_k_m.gguf");
        let companion_file = model_dir.join("mmproj-qwen2.5-f16.gguf");
        let other_file = other_dir.join("other-q4_k_m.gguf");
        std::fs::write(&model_file, b"gguf").unwrap();
        std::fs::write(&companion_file, b"mmproj").unwrap();
        std::fs::write(&other_file, b"other").unwrap();

        let canonical_file = std::fs::canonicalize(&model_file).ok();
        let canonical_dir = std::fs::canonicalize(&model_dir).ok();

        // 1. 原生绝对路径精确命中
        assert!(is_running_model_in_dir(
            &model_file.to_string_lossy(),
            "Qwen/Qwen2.5-1.5B-GGUF",
            &model_file,
            canonical_file.as_deref(),
            &model_dir,
            canonical_dir.as_deref(),
        ));

        // 2. 同目录下的伴随文件命中
        assert!(is_running_model_in_dir(
            &companion_file.to_string_lossy(),
            "Qwen/Qwen2.5-1.5B-GGUF",
            &model_file,
            canonical_file.as_deref(),
            &model_dir,
            canonical_dir.as_deref(),
        ));

        // 3. Windows 下盘符/路径大小写差异通过 canonicalize 原生命中
        #[cfg(windows)]
        {
            let upper_path = model_file.to_string_lossy().to_uppercase();
            assert!(is_running_model_in_dir(
                &upper_path,
                "Qwen/Qwen2.5-1.5B-GGUF",
                &model_file,
                canonical_file.as_deref(),
                &model_dir,
                canonical_dir.as_deref(),
            ));
        }

        // 4. 其他目录的模型不得误判命中
        assert!(!is_running_model_in_dir(
            &other_file.to_string_lossy(),
            "Qwen/Qwen2.5-1.5B-GGUF",
            &model_file,
            canonical_file.as_deref(),
            &model_dir,
            canonical_dir.as_deref(),
        ));
    }

    /// S7 验收：共享 HTTP 客户端池支持冷却重建，在冷却期内防抖不重复重建
    #[test]
    fn shared_http_pool_respects_rebuild_cooldown() {
        let pool = SharedHttpClientPool::new_with_cooldown(std::time::Duration::from_millis(80));
        let c1 = pool.get();
        // 首次重建立即允许
        assert!(pool.rebuild_if_cooled_down());
        assert_eq!(pool.rebuild_count(), 1);
        let c2 = pool.get();
        assert!(!Arc::ptr_eq(&c1, &c2));

        // 冷却期内重复触发被拒绝
        assert!(!pool.rebuild_if_cooled_down());
        assert_eq!(pool.rebuild_count(), 1);

        // 冷却结束后再次允许重建
        std::thread::sleep(std::time::Duration::from_millis(95));
        assert!(pool.rebuild_if_cooled_down());
        assert_eq!(pool.rebuild_count(), 2);
    }

    /// S6 验收：`GET /api/engine/logs` 旧无参兼容、新协议首拉、空增量 body ≤ 200B、
    /// epoch 失配、2000 行环形溢出缺口、`u64::MAX` 防溢出。
    #[test]
    fn engine_logs_incremental_protocol_covers_all_edge_cases() {
        use crate::engine::{LogEntry, LogSnapshot};

        let make_snap = |start: u64, end: u64, epoch: &str| -> LogSnapshot {
            let entries: Vec<LogEntry> = (start..=end)
                .map(|seq| LogEntry {
                    seq,
                    line: format!("[stdout] line {}", seq),
                })
                .collect();
            LogSnapshot {
                oldest_retained: entries.first().map(|e| e.seq).unwrap_or(0),
                next_seq: end,
                entries,
                epoch: epoch.to_string(),
            }
        };

        let snap = make_snap(1, 5, "1734567890123456789");
        let file = Some("C:\\Users\\demo\\runtime.log".to_string());

        // 1. 旧无参兼容
        let legacy = build_engine_logs_response(
            snap.clone(),
            file.clone(),
            &EngineLogsQuery::default(),
        );
        assert_eq!(legacy.logs.len(), 5);
        assert_eq!(legacy.entries.len(), 5);
        assert_eq!(legacy.next_seq, 5);
        assert!(!legacy.reset);
        assert!(legacy.file.is_some());
        let legacy_val = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_val["epoch"].is_string(), "epoch 必须序列化为 JSON 字符串");

        // 2. 新协议首拉 since_seq=0（恒返 logs: []）
        let first = build_engine_logs_response(
            snap.clone(),
            file.clone(),
            &EngineLogsQuery {
                since_seq: Some(0),
                since_epoch: None,
            },
        );
        assert!(first.logs.is_empty());
        assert_eq!(first.entries.len(), 5);
        assert!(!first.reset);
        assert!(first.file.is_some());

        // 3. 无新日志空增量：省略 file 且真实 JSON body ≤ 200 B
        let empty_delta = build_engine_logs_response(
            snap.clone(),
            file.clone(),
            &EngineLogsQuery {
                since_seq: Some(5),
                since_epoch: Some("1734567890123456789".to_string()),
            },
        );
        assert!(empty_delta.logs.is_empty());
        assert!(empty_delta.entries.is_empty());
        assert!(!empty_delta.reset);
        assert!(empty_delta.file.is_none());
        let body_bytes = serde_json::to_vec(&empty_delta).unwrap();
        assert!(
            body_bytes.len() <= 200,
            "空增量 HTTP body 必须 ≤ 200 B，实测 {} B",
            body_bytes.len()
        );
        let body_val: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert!(body_val.get("file").is_none(), "增量响应必须省略 file 字段");

        // 4. 正常非空增量
        let delta = build_engine_logs_response(
            snap.clone(),
            file.clone(),
            &EngineLogsQuery {
                since_seq: Some(3),
                since_epoch: Some("1734567890123456789".to_string()),
            },
        );
        assert!(delta.logs.is_empty());
        assert!(!delta.reset);
        assert!(delta.file.is_none());
        assert_eq!(delta.entries.len(), 2);
        assert_eq!(delta.entries[0].seq, 4);
        assert_eq!(delta.entries[1].seq, 5);

        // 5. epoch 失配（清空或重启后新字符串 epoch）-> reset: true
        let epoch_reset = build_engine_logs_response(
            snap.clone(),
            file.clone(),
            &EngineLogsQuery {
                since_seq: Some(3),
                since_epoch: Some("9999999999999999999".to_string()),
            },
        );
        assert!(epoch_reset.logs.is_empty());
        assert!(epoch_reset.reset);
        assert_eq!(epoch_reset.entries.len(), 5);
        assert!(epoch_reset.file.is_some());

        // 6. 超 2000 行环形溢出缺口 -> reset: true
        let overflow_snap = make_snap(51, 2050, "1734567890123456789");
        let gap_reset = build_engine_logs_response(
            overflow_snap.clone(),
            file.clone(),
            &EngineLogsQuery {
                since_seq: Some(49),
                since_epoch: Some("1734567890123456789".to_string()),
            },
        );
        assert!(gap_reset.reset);
        assert_eq!(gap_reset.entries.len(), 2000);
        // 边界：since_seq == 50 时 checked_add(1) == 51 == oldest_retained，无缺口
        let no_gap = build_engine_logs_response(
            overflow_snap,
            file.clone(),
            &EngineLogsQuery {
                since_seq: Some(50),
                since_epoch: Some("1734567890123456789".to_string()),
            },
        );
        assert!(!no_gap.reset);
        assert_eq!(no_gap.entries.len(), 2000);

        // 7. u64::MAX 防 checked_add(1) 溢出 -> reset: true，绝不 panic
        let max_reset = build_engine_logs_response(
            snap,
            file,
            &EngineLogsQuery {
                since_seq: Some(u64::MAX),
                since_epoch: Some("1734567890123456789".to_string()),
            },
        );
        assert!(max_reset.reset);
        assert!(max_reset.logs.is_empty());
    }

    /// 验证跨平台引擎部署目录名推导（Windows / Linux / macOS 均保持与包名一致）
    #[test]
    fn test_resolve_engine_dest_dir_name_cross_platform() {
        assert_eq!(
            resolve_engine_dest_dir_name_for_platform(
                "llama-b11095-bin-ubuntu-vulkan-x64.tar.gz",
                "b11095",
                "vulkan",
                false,
                false,
                false,
            ),
            "llama-b11095-bin-ubuntu-vulkan-x64"
        );
        assert_eq!(
            resolve_engine_dest_dir_name_for_platform(
                "llama-b11095-bin-ubuntu-x64.tar.gz",
                "b11095",
                "cpu",
                false,
                false,
                false,
            ),
            "llama-b11095-bin-ubuntu-x64"
        );
        assert_eq!(
            resolve_engine_dest_dir_name_for_platform(
                "llama-b11095-bin-macos-arm64.tar.gz",
                "b11095",
                "metal",
                false,
                true,
                true,
            ),
            "llama-b11095-bin-macos-arm64"
        );
        assert_eq!(
            resolve_engine_dest_dir_name_for_platform(
                "llama-b11095-bin-win-cuda-13.5-x64.zip",
                "b11095",
                "cuda-13.4",
                true,
                false,
                false,
            ),
            "llama-b11095-bin-win-cuda-13.5-x64"
        );
        assert_eq!(
            resolve_engine_dest_dir_name_for_platform(
                "custom-engine.tar.gz",
                "b11095",
                "VULKAN",
                false,
                false,
                false,
            ),
            "llama-b11095-bin-ubuntu-vulkan-x64"
        );
    }

    /// 验证 `.tar.gz` 解压支持顶层目录自动剥离、权限保留及安全相对软链接
    #[test]
    fn test_extract_tar_gz_archive_unwraps_top_level_dir_and_preserves_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let archive_path = tmp.path().join("llama-b11095-bin-ubuntu-vulkan-x64.tar.gz");
        let dest_dir = tmp.path().join("dest");

        {
            let tar_gz = std::fs::File::create(&archive_path).unwrap();
            let enc = flate2::write::GzEncoder::new(tar_gz, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);

            let binary_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
            let bin_bytes = b"#!/bin/sh\necho ok\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(bin_bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("llama-b11095/{}", binary_name), &bin_bytes[..])
                .unwrap();

            let lib_bytes = b"ELF_FAKE_SO";
            let mut lib_header = tar::Header::new_gnu();
            lib_header.set_size(lib_bytes.len() as u64);
            lib_header.set_mode(0o644);
            lib_header.set_cksum();
            builder
                .append_data(&mut lib_header, "llama-b11095/libllama.so.0", &lib_bytes[..])
                .unwrap();

            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_size(0);
            link_header.set_mode(0o777);
            builder
                .append_link(&mut link_header, "llama-b11095/libllama.so", "libllama.so.0")
                .unwrap();

            let enc = builder.into_inner().unwrap();
            enc.finish().unwrap();
        }

        extract_engine_archive(&archive_path, &dest_dir).expect("tar.gz 解压应成功");

        let binary_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        assert!(dest_dir.join(binary_name).exists(), "顶层目录应被剥离并露出可执行文件");
        assert!(dest_dir.join("libllama.so.0").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dest_dir.join(binary_name)).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "可执行权限应保留");
            let link_meta = std::fs::symlink_metadata(dest_dir.join("libllama.so")).unwrap();
            assert!(link_meta.file_type().is_symlink(), "相对软链接应保留");
            assert_eq!(
                std::fs::read_link(dest_dir.join("libllama.so")).unwrap(),
                std::path::PathBuf::from("libllama.so.0")
            );
        }
    }

    /// 验证 `.tar.gz` 解压拦截 Tar Slip 路径穿越
    #[test]
    fn test_extract_tar_gz_archive_rejects_tar_slip() {
        let tmp = tempfile::tempdir().unwrap();
        let archive_path = tmp.path().join("evil.tar.gz");
        let dest_dir = tmp.path().join("dest");

        {
            let tar_gz = std::fs::File::create(&archive_path).unwrap();
            let enc = flate2::write::GzEncoder::new(tar_gz, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);

            let payload = b"malicious";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.as_gnu_mut().unwrap().name[..11].copy_from_slice(b"../evil.txt");
            header.set_cksum();
            builder.append(&header, &payload[..]).unwrap();
            let enc = builder.into_inner().unwrap();
            enc.finish().unwrap();
        }

        let err = extract_engine_archive(&archive_path, &dest_dir)
            .expect_err("包含 ../ 的 tar.gz 必须被拒绝");
        assert!(err.contains("unsafe archive entry path"), "实际错误: {}", err);
        assert!(!tmp.path().join("evil.txt").exists(), "不得向目标目录外写入文件");
    }

    /// 验证 `.tar.gz` 解压拦截经由祖先软链接写入与含 `..` 的级联软链接逃逸
    #[cfg(unix)]
    #[test]
    fn test_extract_tar_gz_archive_rejects_symlink_ancestor_and_parent_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let dest_dir = tmp.path().join("dest");

        // 1. 含 .. 的软链接目标直接被拒
        let parent_link_archive = tmp.path().join("parent_link.tar.gz");
        {
            let tar_gz = std::fs::File::create(&parent_link_archive).unwrap();
            let enc = flate2::write::GzEncoder::new(tar_gz, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_size(0);
            link_header.set_mode(0o777);
            builder.append_link(&mut link_header, "a/link", "..").unwrap();
            let enc = builder.into_inner().unwrap();
            enc.finish().unwrap();
        }
        let err1 = extract_engine_archive(&parent_link_archive, &dest_dir)
            .expect_err("含 .. 的软链接必须被拒绝");
        assert!(err1.contains("unsafe symlink target"), "实际错误: {}", err1);

        // 2. 同级软链接后经由该祖先软链接写文件必须被拒
        let ancestor_archive = tmp.path().join("ancestor_link.tar.gz");
        let dest_dir2 = tmp.path().join("dest2");
        {
            let tar_gz = std::fs::File::create(&ancestor_archive).unwrap();
            let enc = flate2::write::GzEncoder::new(tar_gz, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_size(0);
            link_header.set_mode(0o777);
            builder.append_link(&mut link_header, "a/link", "sub").unwrap();

            let payload = b"escaped";
            let mut file_header = tar::Header::new_gnu();
            file_header.set_size(payload.len() as u64);
            file_header.set_mode(0o644);
            file_header.set_cksum();
            builder.append_data(&mut file_header, "a/link/pwn.txt", &payload[..]).unwrap();

            let enc = builder.into_inner().unwrap();
            enc.finish().unwrap();
        }
        let err2 = extract_engine_archive(&ancestor_archive, &dest_dir2)
            .expect_err("经由祖先软链接写入文件必须被拒绝");
        assert!(err2.contains("symlink or non-dir ancestor"), "实际错误: {}", err2);
    }

    /// 双显卡笔记本独显临时离线（切 Eco/纯集显或休眠未唤醒）启动自检保护：
    /// 1. 仅扫到 AMD 780M 核显 + 已装 CUDA 13.4 → 跳过自动下载 hip；
    /// 2. 仅扫到核显但本机未装任何独显引擎 → 允许正常下载 hip；
    /// 3. Pascal 独显（GTX 1060）主动路由到 vulkan → 非核显降级，不拦截；
    /// 4. 已装 cpu 但新识别到独显 cuda134 → 升级方向，不拦截。
    #[test]
    fn test_should_skip_startup_download_for_dgpu_offline() {
        let cuda134_installed = vec![crate::engine::scheduler::InstalledEngine {
            dir_name: "llama-b8500-bin-win-cuda-13.4-x64".to_string(),
            binary_path: PathBuf::from("llama-server.exe"),
            tier: crate::hardware::gpu_info::AccelerationTier::Cuda,
            build_num: Some("b8500".to_string()),
        }];

        // 1. 典型双显卡本（RTX 4060 掉线仅剩 AMD 780M）且已装 CUDA 13.4：必须跳过自动下 hip
        assert!(
            should_skip_startup_download_for_dgpu_offline(
                true,
                "AMD Radeon 780M Graphics",
                "hip",
                "hip",
                Some("cuda134"),
                &cuda134_installed,
            ),
            "已装 CUDA 13.4 时探测到核显必须跳过自动下载 ROCm/HIP"
        );

        // 即使 preferred_backend 为 None，只要磁盘已装 CUDA 引擎也应拦截
        assert!(
            should_skip_startup_download_for_dgpu_offline(
                true,
                "AMD Radeon 780M Graphics",
                "hip",
                "hip",
                None,
                &cuda134_installed,
            ),
            "磁盘已有 CUDA 引擎时核显降级也应跳过自动下载"
        );

        // 2. 纯 AMD 核显机器（未装任何独显引擎）：必须允许正常自动下载 hip
        assert!(
            !should_skip_startup_download_for_dgpu_offline(
                true,
                "AMD Radeon 780M Graphics",
                "hip",
                "hip",
                None,
                &[],
            ),
            "纯核显机器首次启动必须允许正常下载 hip"
        );

        // 3. Pascal 独显（GTX 1060）在线但主动路由到 vulkan：is_integrated=false，不应拦截
        assert!(
            !should_skip_startup_download_for_dgpu_offline(
                false,
                "NVIDIA GeForce GTX 1060 6GB",
                "vulkan",
                "vulkan",
                Some("cuda134"),
                &cuda134_installed,
            ),
            "独显在线但路由到兼容引擎（如 Pascal→Vulkan）不应被误拦截"
        );

        // 4. 已装 cpu 但新识别到独显 cuda134：属于升级方向，不应拦截
        let cpu_installed = vec![crate::engine::scheduler::InstalledEngine {
            dir_name: "llama-b8500-bin-win-cpu-x64".to_string(),
            binary_path: PathBuf::from("llama-server.exe"),
            tier: crate::hardware::gpu_info::AccelerationTier::Cpu,
            build_num: Some("b8500".to_string()),
        }];
        assert!(
            !should_skip_startup_download_for_dgpu_offline(
                false,
                "NVIDIA GeForce RTX 4060 Laptop GPU",
                "cuda",
                "cuda134",
                Some("cpu"),
                &cpu_installed,
            ),
            "已装 cpu 但新探测到独显 cuda134 属于升级方向，不应被拦截"
        );
    }
}

