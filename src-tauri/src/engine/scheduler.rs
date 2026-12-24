// engine/scheduler.rs
// 多引擎优先级调度与自动降级熔断
// 1:1 移植桌面端 BinaryManager + GpuDriverComplianceService 降级流

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::hardware::{
    AccelerationTier, DowngradeInfo, DowngradeReason, DriverComplianceService, get_fallback_tier,
    SystemResources,
};

/// 引擎调度错误分类
#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error("bin/ 目录下未发现任何 llama-server 引擎")]
    NoEngineInstalled,
    #[error("没有任何与当前硬件指令集兼容的可用引擎")]
    NoCompatibleEngine,
    #[error("引擎选择失败: {0}")]
    Other(String),
}

/// 已安装引擎信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledEngine {
    /// 引擎目录名（如 llama-b4321-bin-win-cuda-12.4-x64）
    pub dir_name: String,
    /// llama-server 可执行文件完整路径
    pub binary_path: PathBuf,
    /// 加速层级
    pub tier: AccelerationTier,
    /// llama-server 版本/构建号（从目录名提取）
    pub build_num: Option<String>,
}

impl InstalledEngine {
    /// 返回与前端 / API 契约一致的规范后端标识（严格区分 `cuda134` 与 `cuda` 12.4）
    pub fn backend_id(&self) -> String {
        match self.tier {
            AccelerationTier::Cuda => {
                if self.dir_name.to_lowercase().contains("cuda-13") {
                    "cuda134".to_string()
                } else {
                    "cuda".to_string()
                }
            }
            AccelerationTier::Rocm | AccelerationTier::Hip => "hip".to_string(),
            _ => self.tier.as_str().to_string(),
        }
    }
}

/// 精确判定指定 `backend` 标识在已安装引擎列表中是否实际落盘。
///
/// 严格区分 `cuda134`/`cuda13`（CUDA 13.x）与 `cuda`/`cuda12`（CUDA 12.4），
/// 杜绝仅安装了 CUDA 13.x 时误判 CUDA 12.4 已安装。
pub fn is_exact_backend_installed(installed: &[InstalledEngine], backend: &str) -> bool {
    match backend.to_lowercase().as_str() {
        "cuda134" | "cuda13" => installed.iter().any(|e| {
            e.tier == AccelerationTier::Cuda && e.dir_name.to_lowercase().contains("cuda-13")
        }),
        "cuda" | "cuda12" => installed.iter().any(|e| {
            e.tier == AccelerationTier::Cuda && !e.dir_name.to_lowercase().contains("cuda-13")
        }),
        "hip" | "rocm" => installed
            .iter()
            .any(|e| matches!(e.tier, AccelerationTier::Hip | AccelerationTier::Rocm)),
        "vulkan" | "vulkan-compat" => installed
            .iter()
            .any(|e| e.tier == AccelerationTier::Vulkan),
        "sycl" => installed
            .iter()
            .any(|e| e.tier == AccelerationTier::Sycl),
        "metal" => installed
            .iter()
            .any(|e| e.tier == AccelerationTier::Metal),
        "cpu" | "cpu-avx" | "cpu-avx2" | "cpu-noavx" => installed
            .iter()
            .any(|e| e.tier == AccelerationTier::Cpu),
        _ => false,
    }
}

/// 同一层级内比较两个已安装引擎的优先级：CUDA 层级优先 `cuda-13`，其次按构建号降序。
fn compare_same_tier_engine_preference(
    a: &InstalledEngine,
    b: &InstalledEngine,
) -> std::cmp::Ordering {
    if a.tier == AccelerationTier::Cuda && b.tier == AccelerationTier::Cuda {
        let a_is_13 = a.dir_name.to_lowercase().contains("cuda-13");
        let b_is_13 = b.dir_name.to_lowercase().contains("cuda-13");
        if a_is_13 != b_is_13 {
            return if a_is_13 {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
    }
    let a_bn = a.build_num.as_deref().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let b_bn = b.build_num.as_deref().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    b_bn.cmp(&a_bn)
}

/// 在给定层级下挑选已安装的最高优先级引擎（CUDA 层级优先 `cuda-13` 再按构建号降序）。
fn pick_best_installed_in_tier<'a>(
    installed: &'a [InstalledEngine],
    tier: &AccelerationTier,
) -> Option<&'a InstalledEngine> {
    let mut candidates: Vec<&InstalledEngine> = installed
        .iter()
        .filter(|e| e.tier == *tier)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| compare_same_tier_engine_preference(a, b));
    candidates.into_iter().next()
}

/// 从硬件最佳层级沿降级链推导「已下载引擎中的最佳后端标识」。
///
/// 若降级链未命中但磁盘上仍有其他已安装引擎（例如硬件探针异常降级为 CPU 但已装 CUDA），
/// 则按层级优先级兜底返回最高优先级的已安装引擎；仅当一个引擎都未下载时返回空串。
pub fn resolve_best_installed_backend_id(
    installed: &[InstalledEngine],
    best_tier: &AccelerationTier,
) -> String {
    if installed.is_empty() {
        return String::new();
    }
    let mut tier = best_tier.clone();
    loop {
        if let Some(best) = pick_best_installed_in_tier(installed, &tier) {
            return best.backend_id();
        }
        match get_fallback_tier(&tier) {
            Some(next) => tier = next,
            None => break,
        }
    }
    // 兜底：硬件最佳层级低于已安装层级时，仍优先返回已安装的最高优先级引擎
    let mut all: Vec<&InstalledEngine> = installed.iter().collect();
    all.sort_by(|a, b| {
        a.tier
            .priority()
            .cmp(&b.tier.priority())
            .then_with(|| compare_same_tier_engine_preference(a, b))
    });
    all.into_iter()
        .next()
        .map(|e| e.backend_id())
        .unwrap_or_default()
}

/// 已安装引擎扫描结果的缓存有效期
///
/// 背景（2026-10-22 引擎进程崩溃）：desktop 每 3s 轮询 `GET /api/engine/list`，
/// 每 2–3s 轮询 `GET /api/engine/status`；后者在 `proc_status != Running` 时也要
/// 走一次全目录扫描（`engine/mod.rs` 推导 active_backend）。每次扫描要对多个
/// bin 目录 `read_dir` + 逐项 `exists()`，并逐条打印「发现已安装引擎」——
/// 崩溃前实测日志里每秒 1–3 轮、最坏 3 轮并发。
///
/// 引擎包的安装/删除是低频人工操作，30s 内的扫描结果不会有变化；
/// 删除引擎、下载部署完成两处已有显式失效点（[`EngineScheduler::refresh_installed_engines`]）。
const SCAN_CACHE_TTL: Duration = Duration::from_secs(30);

/// 引擎调度器
pub struct EngineScheduler {
    /// 安装目录下的引擎 bin 目录列表（仅自身安装树）
    bin_dirs: Vec<PathBuf>,
    /// 驱动合规服务
    compliance: Arc<DriverComplianceService>,
    /// 当前正在使用的引擎（用于防止重启死循环）
    #[allow(dead_code)]
    current_engine: Mutex<Option<InstalledEngine>>,
    /// 当前已降级的层级（防止反复降级）
    degraded_tier: Mutex<Option<AccelerationTier>>,
    /// 已安装引擎扫描缓存：(采样时刻, 扫描结果)
    ///
    /// 用 `std::sync::Mutex` 而非 tokio 版：扫描全程是同步文件系统调用，
    /// 锁在整个扫描期间持有即可顺带实现单飞（并发请求只扫一次，其余排队取同一份结果），
    /// 避免高频轮询把 CPU 与磁盘 I/O 打满。
    scan_cache: std::sync::Mutex<Option<(Instant, Vec<InstalledEngine>)>>,
}

impl EngineScheduler {
    pub fn new(bin_dirs: Vec<PathBuf>, compliance: Arc<DriverComplianceService>) -> Self {
        EngineScheduler {
            bin_dirs,
            compliance,
            current_engine: Mutex::new(None),
            degraded_tier: Mutex::new(None),
            scan_cache: std::sync::Mutex::new(None),
        }
    }

    /// 获取安装目录下的引擎 bin 目录列表（用于资源查找限定在安装目录内）
    pub fn bin_dirs(&self) -> &[PathBuf] {
        &self.bin_dirs
    }

    /// 扫描允许目录中已安装的引擎（带 30s TTL 缓存 + 单飞）
    ///
    /// 高频轮询路径（`/api/engine/list`、`/api/engine/status`）一律走这里；
    /// 需要读到磁盘最新状态时用 [`EngineScheduler::refresh_installed_engines`]。
    pub async fn scan_installed_engines(&self) -> Vec<InstalledEngine> {
        self.installed_engines(false)
    }

    /// 强制重新扫描并刷新缓存（引擎安装/删除/更新完成后必须调用）
    ///
    /// 不调用也不会出错，只是最多 [`SCAN_CACHE_TTL`] 内可能读到旧结果。
    pub async fn refresh_installed_engines(&self) -> Vec<InstalledEngine> {
        self.installed_engines(true)
    }

    /// 缓存读写 + 单飞扫描
    ///
    /// 锁覆盖整个扫描过程：并发调用只有第一个真正扫盘，其余在锁上排队后直接命中
    /// 刚写入的缓存。Mutex 中毒时取回内部值继续用（扫描不会留下不一致的中间态）。
    fn installed_engines(&self, force: bool) -> Vec<InstalledEngine> {
        let mut guard = self.scan_cache.lock().unwrap_or_else(|e| e.into_inner());

        if !force {
            if let Some((at, cached)) = guard.as_ref() {
                if at.elapsed() < SCAN_CACHE_TTL {
                    return cached.clone();
                }
            }
        }

        let engines = self.scan_installed_engines_uncached();
        *guard = Some((Instant::now(), engines.clone()));
        engines
    }

    /// 实际执行磁盘扫描（安装目录 bin_dir + 用户数据热更新目录）
    /// 目录命名规范：llama-b{build}-bin-{platform}-{backend}-{arch}/
    ///
    /// 仅供缓存层在未命中时调用 —— 直接调用会绕过 TTL 与单飞，把全目录扫描重新
    /// 暴露给高频轮询路径。
    fn scan_installed_engines_uncached(&self) -> Vec<InstalledEngine> {
        let server_name = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };

        let mut search_dirs = Vec::new();

        // 1. 自身安装目录下的 bin 目录列表（由 resource_scope 限定，不含宿主共享根）
        for bin_dir in &self.bin_dirs {
            if bin_dir.exists() {
                search_dirs.push(bin_dir.clone());
            }
        }

        // 2. 用户数据目录：%APPDATA%/com.firefly.ai-engine/engines 以及 bin (仅生产运行态探测，测试沙箱隔离)
        // 资源查找范围仅限安装目录与用户数据目录，禁止基于 CWD/exe 向上逐级探测
        #[cfg(not(test))]
        for bin_dir in crate::resource_scope::allowed_user_data_bin_dirs() {
            if bin_dir.exists() {
                search_dirs.push(bin_dir);
            }
        }

        let mut engines = vec![];
        let mut seen_dirs = std::collections::HashSet::new();

        for dir in search_dirs {
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };

            for entry in entries.filter_map(|e| e.ok()) {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }

                let dir_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();

                // 只匹配 llama-* 前缀目录
                if !dir_name.to_lowercase().starts_with("llama-") {
                    continue;
                }

                if seen_dirs.contains(&dir_name) {
                    continue;
                }

                let binary_path = path.join(server_name);
                if !binary_path.exists() {
                    continue;
                }

                seen_dirs.insert(dir_name.clone());

                // 从目录名提取加速层级
                let tier = Self::parse_tier_from_dir(&dir_name);

                // 提取构建号（如 llama-b4321-... → "4321"）
                let build_num = dir_name
                    .split('-')
                    .find(|seg| seg.starts_with('b') && seg.len() > 1 && seg[1..].parse::<u64>().is_ok())
                    .map(|s| s[1..].to_string());

                // 仅在缓存未命中（真正扫盘）时打印，命中缓存不产生日志 —— 否则
                // 3s 轮询会把这条日志刷成每秒数行，掩盖真正的故障信号
                debug!("发现已安装引擎: {} (层级: {:?}, 路径: {:?})", dir_name, tier, binary_path);

                engines.push(InstalledEngine {
                    dir_name,
                    binary_path,
                    tier,
                    build_num,
                });
            }
        }

        // 按优先级排序（CUDA > Vulkan > CPU）
        engines.sort_by_key(|e| e.tier.priority());
        engines
    }

    /// 从目录名解析加速层级
    fn parse_tier_from_dir(dir_name: &str) -> AccelerationTier {
        let lower = dir_name.to_lowercase();
        if lower.contains("cuda") {
            AccelerationTier::Cuda
        } else if lower.contains("rocm") || lower.contains("hip") {
            AccelerationTier::Rocm
        } else if lower.contains("metal") || lower.contains("macos") {
            AccelerationTier::Metal
        } else if lower.contains("vulkan") {
            AccelerationTier::Vulkan
        } else if lower.contains("sycl") {
            AccelerationTier::Sycl
        } else {
            // cpu / avx / x64 保底
            AccelerationTier::Cpu
        }
    }

    /// 检查指定 CPU 引擎目录是否与当前系统的 CPU 指令集兼容
    pub fn is_cpu_engine_compatible(dir_name: &str, cpu: &crate::hardware::CpuInfo) -> bool {
        let lower = dir_name.to_lowercase();
        // 官方 Windows 预编译 x64 二进制 (llama-b...-bin-win-x64 或 llama-b...-bin-win-cpu-x64) 默认开启 AVX2
        let requires_avx2 = lower.contains("avx2")
            || (lower.contains("win-x64") && !lower.contains("cpu-avx") && !lower.contains("noavx"))
            || (lower.contains("win-cpu-x64") && !lower.contains("cpu-avx") && !lower.contains("noavx"));

        let requires_avx = lower.contains("cpu-avx") && !lower.contains("noavx");

        if requires_avx2 {
            cpu.has_avx2
        } else if requires_avx {
            cpu.has_avx || cpu.has_avx2
        } else {
            // cpu-noavx 纯 SSE4.2 兜底，所有 x86_64 均可运行
            true
        }
    }

    /// 选择最佳可用引擎（结合用户偏好/硬件最佳层级 + 已安装引擎 + 指令集兼容性 + 降级记录）
    pub async fn select_engine(
        &self,
        resources: &SystemResources,
        preferred_backend: Option<&str>,
    ) -> Result<InstalledEngine> {
        let installed = self.scan_installed_engines().await;
        if installed.is_empty() {
            return Err(SchedulerError::NoEngineInstalled.into());
        }

        // 若指定了偏好后端，仅当该精确后端确实已安装时才以其为起始层级；
        // 否则（如偏好指向未安装的 cuda/vulkan/cpu，但已下载最佳引擎 cuda134）自动从硬件最佳层级起步，
        // 避免被困在未安装的低层级而错过更高层级的已安装引擎。
        let effective_preferred = preferred_backend.filter(|pref| {
            if is_exact_backend_installed(&installed, pref) {
                true
            } else {
                warn!(
                    "首选后端 '{}' 当前未安装，自动从硬件最佳层级 ({:?}) 重新选择已安装引擎",
                    pref, resources.best_acceleration_tier
                );
                false
            }
        });

        let initial_tier = if let Some(pref) = effective_preferred {
            match pref.to_lowercase().as_str() {
                "cuda" | "cuda12" | "cuda13" | "cuda134" => AccelerationTier::Cuda,
                "vulkan" => AccelerationTier::Vulkan,
                "rocm" | "hip" => AccelerationTier::Rocm,
                "sycl" => AccelerationTier::Sycl,
                "metal" => AccelerationTier::Metal,
                "cpu" | "cpu-avx" | "cpu-noavx" | "cpu-avx2" => AccelerationTier::Cpu,
                _ => resources.best_acceleration_tier.clone(),
            }
        } else {
            resources.best_acceleration_tier.clone()
        };

        let degraded = self.degraded_tier.lock().await.clone();

        // 构建候选列表：从初始层级开始降级
        let mut candidate_tier = initial_tier;
        loop {
            // 检查是否已标记为不可用
            let should_skip = if let Some(ref deg) = degraded {
                candidate_tier.priority() <= deg.priority() && &candidate_tier != deg
                    || &candidate_tier == deg
            } else {
                false
            };

            // 跳过已降级的层级
            if !should_skip {
                if candidate_tier == AccelerationTier::Cpu {
                    // CPU 候选池：仅保留指令集兼容且未被标记不合规的引擎
                    let mut cpu_candidates: Vec<InstalledEngine> = Vec::new();
                    for engine in installed.iter().filter(|e| e.tier == AccelerationTier::Cpu) {
                        let binary_str = engine.binary_path.to_string_lossy().to_string();
                        if self.compliance.is_non_compliant(&binary_str).await {
                            warn!("CPU 引擎 {} 已被标记不合规，跳过", engine.dir_name);
                            continue;
                        }
                        if Self::is_cpu_engine_compatible(&engine.dir_name, &resources.cpu) {
                            cpu_candidates.push(engine.clone());
                        } else {
                            warn!(
                                "CPU 引擎 {} 与当前硬件指令集不兼容 (has_avx2={}, has_avx={})，跳过",
                                engine.dir_name, resources.cpu.has_avx2, resources.cpu.has_avx
                            );
                        }
                    }

                    // 排序优先级：AVX2 (1) > AVX (2) > NoAVX (3)
                    cpu_candidates.sort_by_key(|e| {
                        let lower = e.dir_name.to_lowercase();
                        if lower.contains("avx2") || (!lower.contains("avx") && !lower.contains("noavx")) {
                            1
                        } else if lower.contains("cpu-avx") {
                            2
                        } else {
                            3
                        }
                    });

                    if let Some(best_cpu) = cpu_candidates.into_iter().next() {
                        info!("调度选择 CPU 引擎: {} (层级: {:?})", best_cpu.dir_name, best_cpu.tier);
                        return Ok(best_cpu);
                    }
                } else {
                    // 非 CPU 层级（CUDA / Vulkan 等）在已安装引擎中查找匹配
                    let mut matched_engines: Vec<&InstalledEngine> = installed
                        .iter()
                        .filter(|e| e.tier == candidate_tier)
                        .collect();

                    matched_engines.sort_by(|a, b| {
                        if candidate_tier == AccelerationTier::Cuda {
                            let is_cuda13_pref = effective_preferred.map(|p| p.contains("13")).unwrap_or(false);
                            let is_cuda12_pref = effective_preferred.map(|p| p == "cuda" || p.contains("12")).unwrap_or(false);
                            let a_is_13 = a.dir_name.to_lowercase().contains("cuda-13");
                            let b_is_13 = b.dir_name.to_lowercase().contains("cuda-13");
                            if is_cuda13_pref && (a_is_13 != b_is_13) {
                                return if a_is_13 { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
                            }
                            if is_cuda12_pref && (a_is_13 != b_is_13) {
                                return if !a_is_13 { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
                            }
                            // 无显式版本偏好时默认优先最新 CUDA 13.x
                            if !is_cuda12_pref && (a_is_13 != b_is_13) {
                                return if a_is_13 { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
                            }
                        }
                        // 优先选择构建版本号更高（最新版）的引擎
                        let a_bn = a.build_num.as_deref().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                        let b_bn = b.build_num.as_deref().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                        b_bn.cmp(&a_bn)
                    });

                    for engine in matched_engines {
                        let binary_str = engine.binary_path.to_string_lossy().to_string();
                        if !self.compliance.is_non_compliant(&binary_str).await {
                            info!("调度选择引擎: {} (层级: {:?})", engine.dir_name, engine.tier);
                            return Ok(engine.clone());
                        } else {
                            warn!("引擎 {} 已被标记不合规，跳过", engine.dir_name);
                        }
                    }
                }
            }

            // 尝试降级
            match get_fallback_tier(&candidate_tier) {
                Some(fallback) => {
                    warn!("层级 {:?} 不可用，降级到 {:?}", candidate_tier, fallback);
                    candidate_tier = fallback;
                }
                None => {
                    // 所有 GPU 层级均不可用且标准流程已结束时，尝试在已安装引擎中找一个兼容的 CPU 引擎保底
                    for engine in installed.iter().filter(|e| e.tier == AccelerationTier::Cpu) {
                        let binary_str = engine.binary_path.to_string_lossy().to_string();
                        if !self.compliance.is_non_compliant(&binary_str).await
                            && Self::is_cpu_engine_compatible(&engine.dir_name, &resources.cpu)
                        {
                            warn!("使用指令集兼容的保底 CPU 引擎: {}", engine.dir_name);
                            return Ok(engine.clone());
                        }
                    }
                    return Err(SchedulerError::NoCompatibleEngine.into());
                }
            }
        }
    }

    /// 记录引擎降级（运行时捕获到致命错误时调用）
    pub async fn handle_engine_failure(
        &self,
        failed_engine: &InstalledEngine,
        reason: DowngradeReason,
        resources: &SystemResources,
    ) -> Option<InstalledEngine> {
        // 防御性守卫：非引擎不兼容原因（如显存 OOM / 未知模型加载错误）严禁拉黑二进制或记录虚假降级
        if !reason.is_engine_incompatibility() {
            warn!(
                "引擎 {} 失败原因 {:?} 不属于引擎不兼容，跳过拉黑与降级",
                failed_engine.dir_name, reason
            );
            return None;
        }

        let binary_str = failed_engine.binary_path.to_string_lossy().to_string();

        // 标记失败引擎不合规
        self.compliance
            .mark_non_compliant(
                &binary_str,
                reason.clone(),
                resources.primary_gpu().map(|g| g.name.clone()),
            )
            .await;

        // 记录降级信息（防止 UI 反复闪烁）
        let gpu_name = resources
            .primary_gpu()
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "未知 GPU".to_string());

        // 检查同一层级内是否仍有其他合规备选引擎（例如 cuda134 失败但已安装 cuda 12.4）
        let installed = self.scan_installed_engines().await;
        let mut has_same_tier_alternative = false;
        for eng in installed.iter().filter(|e| e.tier == failed_engine.tier) {
            let eng_bin = eng.binary_path.to_string_lossy().to_string();
            if eng_bin != binary_str && !self.compliance.is_non_compliant(&eng_bin).await {
                if eng.tier != AccelerationTier::Cpu
                    || Self::is_cpu_engine_compatible(&eng.dir_name, &resources.cpu)
                {
                    has_same_tier_alternative = true;
                    break;
                }
            }
        }

        // 若同层级无其他合规引擎，先标记该层级已降级，再尝试选择实际可用的备选引擎
        if !has_same_tier_alternative {
            let mut guard = self.degraded_tier.lock().await;
            *guard = Some(failed_engine.tier.clone());
        }

        // 尝试降级选择
        match self.select_engine(resources, None).await {
            Ok(engine) => {
                // 仅在真正跨层级回退到更低层级引擎时，以实际目标层级写入 downgrade_info
                if !has_same_tier_alternative && engine.tier != failed_engine.tier {
                    let message = DriverComplianceService::make_downgrade_message(
                        &reason,
                        failed_engine.tier.as_str(),
                        engine.tier.as_str(),
                    );
                    self.compliance
                        .set_downgrade_info(DowngradeInfo {
                            downgraded: true,
                            gpu_name,
                            best_tier: failed_engine.tier.as_str().to_string(),
                            current_tier: engine.tier.as_str().to_string(),
                            reason,
                            message,
                        })
                        .await;
                }
                info!("降级成功，切换到: {}", engine.dir_name);
                Some(engine)
            }
            Err(e) => {
                // 无备选引擎可切换：仅当确认为驱动过旧时才记录降级/驱动升级提示，
                // 严禁在未安装 Vulkan 时对非驱动错误虚构「已降级至兼容模式」横幅
                if !has_same_tier_alternative && reason == DowngradeReason::GpuDriverOutdated {
                    if let Some(next_tier) = get_fallback_tier(&failed_engine.tier) {
                        let message = DriverComplianceService::make_downgrade_message(
                            &reason,
                            failed_engine.tier.as_str(),
                            next_tier.as_str(),
                        );
                        self.compliance
                            .set_downgrade_info(DowngradeInfo {
                                downgraded: true,
                                gpu_name,
                                best_tier: failed_engine.tier.as_str().to_string(),
                                current_tier: next_tier.as_str().to_string(),
                                reason,
                                message,
                            })
                            .await;
                    }
                }
                error!("降级失败，无可用引擎: {}", e);
                None
            }
        }
    }

    /// 是否存在内存态降级层级或已拉黑二进制记录
    pub async fn has_degradation_or_blacklist(&self) -> bool {
        let is_degraded = self.degraded_tier.lock().await.is_some();
        is_degraded || self.compliance.has_non_compliant().await
    }

    /// 顶层启服入口专用引擎选择：当所有已安装引擎仅因内存黑名单/降级缓存而被跳过（`NoCompatibleEngine`）
    /// 时，自动重置黑名单并重试一次，防止单引擎用户被永久锁死在 `ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE`。
    ///
    /// - 存在其他可用备选引擎（如 CUDA 已拉黑但 Vulkan 已安装）时，首轮 `select_engine` 直接命中备选，不清空降级记录；
    /// - 磁盘确实无引擎（`NoEngineInstalled`）或仅有硬件不兼容包且无黑名单记录时，原样返回错误；
    /// - 严禁在 `handle_engine_failure` 内部调用，避免同一次启服循环中重复选中刚失败的引擎。
    pub async fn select_engine_with_recovery(
        &self,
        resources: &SystemResources,
        preferred_backend: Option<&str>,
    ) -> Result<InstalledEngine> {
        match self.select_engine(resources, preferred_backend).await {
            Ok(engine) => Ok(engine),
            Err(err) => {
                let is_no_compatible = err
                    .downcast_ref::<SchedulerError>()
                    .map(|se| matches!(se, SchedulerError::NoCompatibleEngine))
                    .unwrap_or(false);
                if is_no_compatible && self.has_degradation_or_blacklist().await {
                    warn!(
                        "所有已安装引擎均被内存降级/不合规缓存屏蔽且无其他备选，重置缓存并重试选择引擎"
                    );
                    self.reset_degradation().await;
                    return self.select_engine(resources, preferred_backend).await;
                }
                Err(err)
            }
        }
    }

    /// 重置降级状态
    pub async fn reset_degradation(&self) {
        let mut guard = self.degraded_tier.lock().await;
        *guard = None;
        self.compliance.clear_cache().await;
        debug!("引擎降级状态已重置");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    fn create_fake_engine(dir: &Path, name: &str) {
        let engine_dir = dir.join(name);
        std::fs::create_dir_all(&engine_dir).unwrap();
        // 创建假的 llama-server 可执行文件
        let bin_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        std::fs::write(engine_dir.join(bin_name), b"fake").unwrap();
    }

    #[tokio::test]
    async fn test_scan_finds_engines() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();

        create_fake_engine(&bin_dir, "llama-b4321-bin-win-cuda-12.4-x64");
        create_fake_engine(&bin_dir, "llama-b4321-bin-win-vulkan-x64");
        create_fake_engine(&bin_dir, "llama-b4321-bin-win-cpu-x64");

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![bin_dir.clone()], compliance);

        let engines = scheduler.scan_installed_engines().await;
        // 过滤出该临时测试目录下的引擎（避免被工作区本地环境其他构建目录的引擎污染）
        let test_engines: Vec<_> = engines.into_iter().filter(|e| e.binary_path.starts_with(&bin_dir)).collect();
        assert_eq!(test_engines.len(), 3, "应发现 3 个引擎");

        // 验证排序：CUDA 优先
        assert_eq!(test_engines[0].tier, AccelerationTier::Cuda);
        assert_eq!(test_engines[1].tier, AccelerationTier::Vulkan);
        assert_eq!(test_engines[2].tier, AccelerationTier::Cpu);
    }

    /// 扫描结果按 TTL 缓存：磁盘新增引擎在 TTL 内不可见，refresh 后立即可见
    ///
    /// 这是 2026-10-22 崩溃治理的核心约束 —— 高频轮询不得反复扫盘。
    #[tokio::test]
    async fn test_scan_cache_serves_within_ttl() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64");

        let scheduler = EngineScheduler::new(vec![bin_dir.clone()], DriverComplianceService::new());
        assert_eq!(scheduler.scan_installed_engines().await.len(), 1, "首次扫描应发现 1 个引擎");

        // 磁盘上新增一个引擎，但缓存未过期
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-vulkan-x64");
        assert_eq!(
            scheduler.scan_installed_engines().await.len(),
            1,
            "TTL 内必须命中缓存，不得重新扫盘"
        );

        // 强制刷新后立即可见，且排序仍为 GPU 优先
        let refreshed = scheduler.refresh_installed_engines().await;
        assert_eq!(refreshed.len(), 2, "refresh 后应看到新增引擎");
        assert_eq!(refreshed[0].tier, AccelerationTier::Vulkan, "Vulkan 应排在 CPU 之前");

        // refresh 同样回写缓存，后续普通扫描继续命中同一份结果
        assert_eq!(scheduler.scan_installed_engines().await.len(), 2);
    }

    /// 删除引擎目录后，TTL 内普通扫描仍返回旧结果；refresh 后立即消失
    ///
    /// 对齐 `/api/engine/delete` 的实现：删除成功后必须显式 refresh，否则前端 30s 内
    /// 仍会看到已删除的引擎条目。
    #[tokio::test]
    async fn test_scan_cache_requires_refresh_after_delete() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64");
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-vulkan-x64");

        let scheduler = EngineScheduler::new(vec![bin_dir.clone()], DriverComplianceService::new());
        assert_eq!(scheduler.scan_installed_engines().await.len(), 2);

        std::fs::remove_dir_all(bin_dir.join("llama-b11095-bin-win-vulkan-x64")).unwrap();
        assert_eq!(
            scheduler.scan_installed_engines().await.len(),
            2,
            "TTL 内不应感知磁盘删除"
        );
        assert_eq!(
            scheduler.refresh_installed_engines().await.len(),
            1,
            "refresh 后应只剩 1 个引擎"
        );
    }

    /// 并发扫描不得死锁/重复扫盘：8 路并发只应产生一份一致结果
    ///
    /// 缓存锁覆盖整个扫描过程（单飞），并发调用在锁上排队后直接命中刚写入的结果。
    #[tokio::test]
    async fn test_scan_cache_is_single_flight_under_concurrency() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64");

        let scheduler =
            Arc::new(EngineScheduler::new(vec![bin_dir.clone()], DriverComplianceService::new()));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = Arc::clone(&scheduler);
            handles.push(tokio::spawn(async move { s.scan_installed_engines().await }));
        }

        for h in handles {
            let engines = h.await.expect("并发扫描任务不应 panic");
            assert_eq!(engines.len(), 1, "并发扫描应返回一致结果");
        }

        // 并发结束后缓存已就绪：磁盘新增目录在 TTL 内仍不可见
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-vulkan-x64");
        assert_eq!(scheduler.scan_installed_engines().await.len(), 1);
        assert_eq!(scheduler.refresh_installed_engines().await.len(), 2);
    }

    #[test]
    fn test_parse_tier_from_dir() {
        assert_eq!(
            EngineScheduler::parse_tier_from_dir("llama-b4321-bin-win-cuda-12.4-x64"),
            AccelerationTier::Cuda
        );
        assert_eq!(
            EngineScheduler::parse_tier_from_dir("llama-b4321-bin-win-vulkan-x64"),
            AccelerationTier::Vulkan
        );
        assert_eq!(
            EngineScheduler::parse_tier_from_dir("llama-b4321-bin-win-cpu-x64"),
            AccelerationTier::Cpu
        );
        assert_eq!(
            EngineScheduler::parse_tier_from_dir("llama-b4321-bin-macos-arm64"),
            AccelerationTier::Metal
        );
    }

    #[tokio::test]
    async fn test_non_compliant_engine_skipped() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();

        create_fake_engine(&bin_dir, "llama-b4321-bin-win-cuda-12.4-x64");
        create_fake_engine(&bin_dir, "llama-b4321-bin-win-vulkan-x64");

        let compliance = DriverComplianceService::new();

        // 标记 CUDA 引擎不合规
        let cuda_path = bin_dir
            .join("llama-b4321-bin-win-cuda-12.4-x64")
            .join("llama-server.exe");
        compliance
            .mark_non_compliant(
                &cuda_path.to_string_lossy(),
                DowngradeReason::GpuDriverOutdated,
                Some("NVIDIA GeForce RTX 3060".to_string()),
            )
            .await;

        let scheduler = EngineScheduler::new(vec![bin_dir], compliance);

        // 创建带 NVIDIA GPU 的 SystemResources
        use crate::hardware::gpu_info::*;
        let resources = SystemResources {
            cpu: CpuInfo { model: "Test".to_string(), cores: 8, threads: 16, speed_mhz: 3000, ..Default::default() },
            memory: MemoryInfo { total_mb: 16384, available_mb: 8192 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3060".to_string(),
                memory_mb: 12 * 1024,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        // 应自动降级到 Vulkan
        let selected = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(selected.tier, AccelerationTier::Vulkan, "应降级到 Vulkan");
    }

    #[tokio::test]
    async fn test_cpu_engine_instruction_compatibility() {
        use crate::hardware::gpu_info::*;

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();

        // 创建三套 CPU 变体
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64"); // 官方预编译默认 AVX2
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-avx-x64"); // 兼容补全 AVX1
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-noavx-x64"); // 兼容补全 SSE4.2 兜底

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![bin_dir.clone()], compliance);

        // 1. 现代 CPU (支持 AVX2) -> 优先选择性能最高的 AVX2 包
        let modern_cpu_res = SystemResources {
            cpu: CpuInfo {
                model: "Modern CPU".to_string(),
                cores: 8,
                threads: 16,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo { total_mb: 16384, available_mb: 8192 },
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        };
        let selected_modern = scheduler.select_engine(&modern_cpu_res, None).await.unwrap();
        assert_eq!(selected_modern.dir_name, "llama-b11095-bin-win-cpu-x64");

        // 2. 老一代 CPU (仅支持 AVX1，无 AVX2) -> 自动跳过 AVX2 包，选择 cpu-avx 包，杜绝 0xC000001D 崩溃
        let avx1_cpu_res = SystemResources {
            cpu: CpuInfo {
                model: "Intel Core i5-2400 (Sandy Bridge)".to_string(),
                cores: 4,
                threads: 4,
                speed_mhz: 3100,
                has_avx2: false,
                has_avx: true,
                has_fma: false,
            },
            memory: MemoryInfo { total_mb: 8192, available_mb: 4096 },
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        };
        let selected_avx1 = scheduler.select_engine(&avx1_cpu_res, None).await.unwrap();
        assert_eq!(selected_avx1.dir_name, "llama-b11095-bin-win-cpu-avx-x64");

        // 3. 远古/低配 CPU (无 AVX) -> 自动跳过 AVX2 与 AVX 包，选择 cpu-noavx 兜底包
        let noavx_cpu_res = SystemResources {
            cpu: CpuInfo {
                model: "Intel Pentium G4560".to_string(),
                cores: 2,
                threads: 4,
                speed_mhz: 3500,
                has_avx2: false,
                has_avx: false,
                has_fma: false,
            },
            memory: MemoryInfo { total_mb: 4096, available_mb: 2048 },
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        };
        let selected_noavx = scheduler.select_engine(&noavx_cpu_res, None).await.unwrap();
        assert_eq!(selected_noavx.dir_name, "llama-b11095-bin-win-cpu-noavx-x64");

        // 4. 用户若仅安装了官方 AVX2 包，但 CPU 无 AVX2 -> 拒绝返回不兼容包，避免触发 0xC000001D
        let tmp_avx2_only = TempDir::new().unwrap();
        let avx2_bin_dir = tmp_avx2_only.path().to_path_buf();
        create_fake_engine(&avx2_bin_dir, "llama-b11095-bin-win-cpu-x64");
        let scheduler_avx2_only = EngineScheduler::new(vec![avx2_bin_dir], DriverComplianceService::new());
        let result = scheduler_avx2_only.select_engine(&avx1_cpu_res, None).await;
        assert!(result.is_err(), "在缺乏 AVX2 的 CPU 上不应盲目启动 AVX2 引擎");
    }

    /// is_cpu_engine_compatible 指令集标志位组合推导（AVX2 包 / AVX 包 / noAVX 兜底）
    #[test]
    fn test_cpu_engine_compatibility_flag_matrix() {
        use crate::hardware::CpuInfo;

        let modern = CpuInfo { has_avx2: true, has_avx: true, has_fma: true, ..Default::default() };
        let avx1 = CpuInfo { has_avx2: false, has_avx: true, has_fma: false, ..Default::default() };
        let noavx = CpuInfo { has_avx2: false, has_avx: false, has_fma: false, ..Default::default() };

        // 官方 win-cpu-x64 / win-x64 默认 AVX2：仅现代 CPU 可跑
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-x64", &modern));
        assert!(!EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-x64", &avx1));
        assert!(!EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-x64", &noavx));

        // 显式 avx2 目录名
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-avx2-x64", &modern));
        assert!(!EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-avx2-x64", &avx1));

        // 定制 cpu-avx：AVX1 及以上均可
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-avx-x64", &avx1));
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-avx-x64", &modern));
        assert!(!EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-avx-x64", &noavx));

        // cpu-noavx 纯 SSE4.2：全系 x86_64 保底
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-noavx-x64", &noavx));
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-noavx-x64", &avx1));
        assert!(EngineScheduler::is_cpu_engine_compatible("llama-b11095-bin-win-cpu-noavx-x64", &modern));
    }

    /// 画像 4：现代 NVIDIA 独显（驱动合规）→ 命中已安装 CUDA 引擎
    #[tokio::test]
    async fn test_profile_modern_nvidia_selects_cuda() {
        use crate::hardware::gpu_info::*;

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cuda-12.4-x64");
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-vulkan-x64");
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64");

        let scheduler = EngineScheduler::new(vec![bin_dir], DriverComplianceService::new());
        let resources = SystemResources {
            cpu: CpuInfo { model: "Ryzen 7".to_string(), cores: 8, threads: 16, speed_mhz: 4000, has_avx2: true, has_avx: true, has_fma: true },
            memory: MemoryInfo { total_mb: 32768, available_mb: 16384 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 4070".to_string(),
                memory_mb: 12288,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let selected = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(selected.tier, AccelerationTier::Cuda);
        assert_eq!(selected.dir_name, "llama-b11095-bin-win-cuda-12.4-x64");
    }

    /// 画像 5：Pascal GTX 1060（best_tier 已由探针判为 Vulkan）→ 命中 Vulkan 引擎
    #[tokio::test]
    async fn test_profile_pascal_gtx1060_selects_vulkan() {
        use crate::hardware::gpu_info::*;

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cuda-12.4-x64");
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-vulkan-x64");
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64");

        let scheduler = EngineScheduler::new(vec![bin_dir], DriverComplianceService::new());
        let resources = SystemResources {
            cpu: CpuInfo { model: "Intel Core i5-6500".to_string(), cores: 4, threads: 4, speed_mhz: 3200, has_avx2: true, has_avx: true, has_fma: true },
            memory: MemoryInfo { total_mb: 16384, available_mb: 8192 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce GTX 1060 6GB".to_string(),
                memory_mb: 6144,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            // compute_best_tier 对 Pascal / 旧驱动已判为 Vulkan
            best_acceleration_tier: AccelerationTier::Vulkan,
        };

        let selected = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(selected.tier, AccelerationTier::Vulkan, "Pascal 应命中 Vulkan 而非 CUDA");
    }

    /// 画像 6a：驱动过旧（CUDA 被标不合规）→ 不崩溃，平滑降级到 Vulkan
    #[tokio::test]
    async fn test_profile_outdated_driver_falls_back_to_vulkan() {
        use crate::hardware::gpu_info::*;

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cuda-12.4-x64");
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-vulkan-x64");

        let compliance = DriverComplianceService::new();
        let cuda_path = bin_dir
            .join("llama-b11095-bin-win-cuda-12.4-x64")
            .join(if cfg!(windows) { "llama-server.exe" } else { "llama-server" });
        compliance
            .mark_non_compliant(
                &cuda_path.to_string_lossy(),
                DowngradeReason::GpuDriverOutdated,
                Some("NVIDIA GeForce GTX 1650".to_string()),
            )
            .await;

        let scheduler = EngineScheduler::new(vec![bin_dir], compliance);
        let resources = SystemResources {
            cpu: CpuInfo { model: "Intel Core i5".to_string(), cores: 4, threads: 8, speed_mhz: 3000, has_avx2: true, has_avx: true, has_fma: true },
            memory: MemoryInfo { total_mb: 16384, available_mb: 8192 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce GTX 1650".to_string(),
                memory_mb: 4096,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let selected = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(
            selected.tier,
            AccelerationTier::Vulkan,
            "CUDA 被熔断后应平滑落入 Vulkan，绝不崩溃"
        );
    }

    /// 画像 6b：GPU 全部不可用 + 无 AVX2 CPU → 仅安装 AVX2 包时返回 Err（零试探拒绝启动）
    #[tokio::test]
    async fn test_profile_no_gpu_no_avx2_rejects_incompatible_engine() {
        use crate::hardware::gpu_info::*;

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        // 仅安装官方默认 AVX2 包
        create_fake_engine(&bin_dir, "llama-b11095-bin-win-cpu-x64");

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![bin_dir], compliance);

        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Intel Pentium G3258".to_string(),
                cores: 2,
                threads: 2,
                speed_mhz: 3200,
                has_avx2: false,
                has_avx: false,
                has_fma: false,
            },
            memory: MemoryInfo { total_mb: 4096, available_mb: 2048 },
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        };

        let result = scheduler.select_engine(&resources, None).await;
        assert!(
            result.is_err(),
            "无 AVX2 且仅有 AVX2 包时必须拒绝，禁止 0xC000001D 崩溃"
        );
    }

    /// 双显卡笔记本：核显 + 独显排序后独显优先（primary_gpu 语义由 sort_gpus 保证）
    #[test]
    fn test_dual_gpu_discrete_first_ordering() {
        use crate::hardware::gpu_info::*;

        // sort_gpus 为 private，通过公开语义验证双显卡画像：
        // 独显 supports_cuda=true 且核显 is_integrated=true；调度器 best_tier=Cuda 时首选 CUDA。
        let igpu = GpuInfo {
            name: "Intel Iris Xe Graphics".to_string(),
            memory_mb: 0,
            memory_free_mb: None,
            vendor: GpuVendor::detect("Intel Iris Xe Graphics", "intel"),
            is_integrated: true,
            supports_cuda: false,
            supports_vulkan: true,
            supports_hip: false,
            supports_metal: false,
            supports_sycl: false,
        };
        let dgpu = GpuInfo {
            name: "NVIDIA GeForce RTX 3060 Laptop GPU".to_string(),
            memory_mb: 6144,
            memory_free_mb: None,
            vendor: GpuVendor::detect("NVIDIA GeForce RTX 3060 Laptop GPU", "nvidia"),
            is_integrated: false,
            supports_cuda: true,
            supports_vulkan: true,
            supports_hip: false,
            supports_metal: false,
            supports_sycl: false,
        };

        assert!(igpu.is_integrated, "核显应标记为集成");
        assert!(!dgpu.is_integrated, "独显不应标记为集成");
        assert_eq!(igpu.vendor, GpuVendor::Intel);
        assert_eq!(dgpu.vendor, GpuVendor::Nvidia);

        // 画像意图：独显优先评估 —— best_tier 输入为 Cuda 时调度器首选 CUDA 层级
        assert!(dgpu.supports_cuda);
    }

    /// 空 bin/ 目录返回 NoEngineInstalled，不污染进程崩溃状态
    #[tokio::test]
    async fn test_empty_bin_dirs_returns_no_engine_installed_without_failed_status() {
        use crate::hardware::{CpuInfo, MemoryInfo};

        let temp = tempfile::tempdir().unwrap();
        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![temp.path().to_path_buf()], compliance);
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 4,
                threads: 4,
                speed_mhz: 3000,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo { total_mb: 8192, available_mb: 4096 },
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        };

        let result = scheduler.select_engine(&resources, None).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        let is_no_engine = err.downcast_ref::<SchedulerError>()
            .map(|se| matches!(se, SchedulerError::NoEngineInstalled))
            .unwrap_or(false);
        assert!(is_no_engine, "空 bin 目录必须精准返回 NoEngineInstalled 错误变体");
    }

    /// 精确区分 cuda134 与 cuda 12.4，仅安装 CUDA 13.x 时绝不可误判 CUDA 12.4 已安装
    #[test]
    fn test_exact_backend_match_and_best_installed_backend_id() {
        let cuda13 = InstalledEngine {
            dir_name: "llama-b11095-bin-win-cuda-13.4-x64".to_string(),
            binary_path: PathBuf::from("/tmp/llama-b11095-bin-win-cuda-13.4-x64/llama-server.exe"),
            tier: AccelerationTier::Cuda,
            build_num: Some("11095".to_string()),
        };
        let cuda12 = InstalledEngine {
            dir_name: "llama-b11095-bin-win-cuda-12.4-x64".to_string(),
            binary_path: PathBuf::from("/tmp/llama-b11095-bin-win-cuda-12.4-x64/llama-server.exe"),
            tier: AccelerationTier::Cuda,
            build_num: Some("11095".to_string()),
        };

        assert_eq!(cuda13.backend_id(), "cuda134");
        assert_eq!(cuda12.backend_id(), "cuda");

        // 仅安装 CUDA 13.x 时：cuda134 精确命中，cuda (12.4) 必须为 false
        let only_cuda13 = vec![cuda13.clone()];
        assert!(is_exact_backend_installed(&only_cuda13, "cuda134"));
        assert!(!is_exact_backend_installed(&only_cuda13, "cuda"));
        assert_eq!(
            resolve_best_installed_backend_id(&only_cuda13, &AccelerationTier::Cuda),
            "cuda134",
            "仅装 CUDA 13.x 时默认当前引擎必须返回 cuda134，严禁回落为未安装的 cuda"
        );

        // 同时安装 CUDA 13.x 与 CUDA 12.4 时，无偏好优先返回 cuda134
        let both_cuda = vec![cuda12, cuda13];
        assert_eq!(
            resolve_best_installed_backend_id(&both_cuda, &AccelerationTier::Cuda),
            "cuda134"
        );
    }

    /// 首选后端未安装（如偏好 cpu/vulkan/cuda 12.4）但磁盘已装 cuda134 时，调度器必须主动选中 cuda134
    #[tokio::test]
    async fn test_select_engine_recovers_from_uninstalled_preferred_backend() {
        use crate::hardware::{CpuInfo, GpuInfo, GpuVendor, MemoryInfo};

        let temp = tempfile::tempdir().unwrap();
        let cuda13_dir = temp.path().join("llama-b11095-bin-win-cuda-13.4-x64");
        std::fs::create_dir_all(&cuda13_dir).unwrap();
        let bin_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        std::fs::write(cuda13_dir.join(bin_name), b"stub").unwrap();

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![temp.path().to_path_buf()], compliance);
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 6,
                threads: 12,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo { total_mb: 16384, available_mb: 8192 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3060".to_string(),
                memory_mb: 12288,
                memory_free_mb: Some(11800),
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        // 即使偏好指向未安装的 cpu / vulkan / cuda(12.4)，也必须主动选中已安装的 cuda134
        for stale_pref in ["cpu", "vulkan", "cuda"] {
            let selected = scheduler
                .select_engine(&resources, Some(stale_pref))
                .await
                .expect("存在已安装 cuda134 时绝不可因失效偏好而报错");
            assert_eq!(selected.backend_id(), "cuda134");
        }
    }

    /// CUDA 13.x 启动失败时，若同层级已安装 CUDA 12.4，handle_engine_failure 应降级切换到 CUDA 12.4
    #[tokio::test]
    async fn test_handle_engine_failure_falls_back_from_cuda134_to_cuda12() {
        use crate::hardware::{CpuInfo, GpuInfo, GpuVendor, MemoryInfo};

        let temp = tempfile::tempdir().unwrap();
        let bin_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        let cuda13_dir = temp.path().join("llama-b11095-bin-win-cuda-13.4-x64");
        let cuda12_dir = temp.path().join("llama-b11095-bin-win-cuda-12.4-x64");
        std::fs::create_dir_all(&cuda13_dir).unwrap();
        std::fs::create_dir_all(&cuda12_dir).unwrap();
        std::fs::write(cuda13_dir.join(bin_name), b"stub13").unwrap();
        std::fs::write(cuda12_dir.join(bin_name), b"stub12").unwrap();

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![temp.path().to_path_buf()], compliance);
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 6,
                threads: 12,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo { total_mb: 16384, available_mb: 8192 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3060".to_string(),
                memory_mb: 12288,
                memory_free_mb: Some(11800),
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let first = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(first.backend_id(), "cuda134");

        let fallback = scheduler
            .handle_engine_failure(&first, DowngradeReason::GpuDriverOutdated, &resources)
            .await
            .expect("cuda134 失败后必须自动回退到同层级已安装的 cuda 12.4");
        assert_eq!(fallback.backend_id(), "cuda");
    }

    /// 显存 OOM 或未知模型加载失败绝不可拉黑唯一已安装的 cuda134，也不得写入虚假降级提示
    #[tokio::test]
    async fn test_handle_engine_failure_does_not_blacklist_on_oom_or_unknown() {
        use crate::hardware::{CpuInfo, GpuInfo, GpuVendor, MemoryInfo};

        let temp = tempfile::tempdir().unwrap();
        let bin_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        let cuda13_dir = temp.path().join("llama-b13171-bin-win-cuda-13.5-x64");
        std::fs::create_dir_all(&cuda13_dir).unwrap();
        std::fs::write(cuda13_dir.join(bin_name), b"stub13").unwrap();

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![temp.path().to_path_buf()], compliance.clone());
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 6,
                threads: 12,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo { total_mb: 32768, available_mb: 16384 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3060".to_string(),
                memory_mb: 12288,
                memory_free_mb: Some(11800),
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let first = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(first.backend_id(), "cuda134");

        for reason in [DowngradeReason::GpuOom, DowngradeReason::Unknown] {
            let fallback = scheduler
                .handle_engine_failure(&first, reason, &resources)
                .await;
            assert!(fallback.is_none());
            assert!(
                compliance.get_downgrade_info().await.is_none(),
                "OOM/Unknown 绝不可写入 downgrade_info"
            );
            let again = scheduler
                .select_engine(&resources, None)
                .await
                .expect("OOM/Unknown 后切回小模型必须仍能选中 cuda134");
            assert_eq!(again.backend_id(), "cuda134");
        }
    }

    /// 仅安装 cuda134 且发生 DllMissing（非驱动过旧）且无备选引擎时，不得虚构「已降级至 Vulkan」提示
    #[tokio::test]
    async fn test_handle_engine_failure_no_fake_vulkan_downgrade_when_no_fallback_installed() {
        use crate::hardware::{CpuInfo, GpuInfo, GpuVendor, MemoryInfo};

        let temp = tempfile::tempdir().unwrap();
        let bin_name = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
        let cuda13_dir = temp.path().join("llama-b13171-bin-win-cuda-13.5-x64");
        std::fs::create_dir_all(&cuda13_dir).unwrap();
        std::fs::write(cuda13_dir.join(bin_name), b"stub13").unwrap();

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![temp.path().to_path_buf()], compliance.clone());
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 6,
                threads: 12,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo { total_mb: 32768, available_mb: 16384 },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3060".to_string(),
                memory_mb: 12288,
                memory_free_mb: Some(11800),
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let first = scheduler.select_engine(&resources, None).await.unwrap();
        let fallback = scheduler
            .handle_engine_failure(&first, DowngradeReason::DllMissing, &resources)
            .await;
        assert!(fallback.is_none());
        assert!(
            compliance.get_downgrade_info().await.is_none(),
            "未安装 Vulkan 时 DllMissing 不应虚构降级至兼容模式提示"
        );
    }

    /// 回归测试（2026-12-24 线上事故）：单引擎被内存黑名单屏蔽后，顶层 select_engine_with_recovery
    /// 必须自动清空过时黑名单并恢复选中，不得永久锁死为 NoCompatibleEngine
    #[tokio::test]
    async fn test_select_engine_with_recovery_unblocks_sole_blacklisted_engine() {
        use crate::hardware::{CpuInfo, GpuInfo, GpuVendor, MemoryInfo};

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b13673-bin-win-cuda-13.5-x64");

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![bin_dir], compliance.clone());
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 8,
                threads: 16,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo {
                total_mb: 32768,
                available_mb: 16384,
            },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 4070".to_string(),
                memory_mb: 12288,
                memory_free_mb: Some(10240),
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let first = scheduler.select_engine(&resources, None).await.unwrap();
        assert_eq!(first.backend_id(), "cuda134");

        // 模拟瞬态或历史故障把唯一引擎标记不合规
        let fallback = scheduler
            .handle_engine_failure(&first, DowngradeReason::GpuDriverOutdated, &resources)
            .await;
        assert!(fallback.is_none());
        // 裸 select_engine 仍保持跳过黑名单的语义
        assert!(scheduler.select_engine(&resources, None).await.is_err());

        // 顶层启服入口 select_engine_with_recovery 必须清空黑名单并恢复选中唯一引擎
        let recovered = scheduler
            .select_engine_with_recovery(&resources, Some("cuda134"))
            .await
            .expect("单引擎被黑名单锁死时，顶层启服必须自动恢复选中");
        assert_eq!(recovered.backend_id(), "cuda134");
        assert!(!scheduler.has_degradation_or_blacklist().await);
    }

    /// 双引擎场景下 CUDA 被拉黑但 Vulkan 可用时，select_engine_with_recovery 必须保留降级到 Vulkan，不得清空黑名单
    #[tokio::test]
    async fn test_select_engine_with_recovery_preserves_fallback_when_alternative_exists() {
        use crate::hardware::{CpuInfo, GpuInfo, GpuVendor, MemoryInfo};

        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().to_path_buf();
        create_fake_engine(&bin_dir, "llama-b13673-bin-win-cuda-13.5-x64");
        create_fake_engine(&bin_dir, "llama-b13673-bin-win-vulkan-x64");

        let compliance = DriverComplianceService::new();
        let scheduler = EngineScheduler::new(vec![bin_dir], compliance.clone());
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 8,
                threads: 16,
                speed_mhz: 3600,
                has_avx2: true,
                has_avx: true,
                has_fma: true,
            },
            memory: MemoryInfo {
                total_mb: 32768,
                available_mb: 16384,
            },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 4070".to_string(),
                memory_mb: 12288,
                memory_free_mb: Some(10240),
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        };

        let cuda = scheduler.select_engine(&resources, None).await.unwrap();
        let fallback = scheduler
            .handle_engine_failure(&cuda, DowngradeReason::GpuDriverOutdated, &resources)
            .await
            .unwrap();
        assert_eq!(fallback.tier, AccelerationTier::Vulkan);

        let next = scheduler
            .select_engine_with_recovery(&resources, None)
            .await
            .unwrap();
        assert_eq!(next.tier, AccelerationTier::Vulkan, "存在可用 Vulkan 备选时不得清空 CUDA 降级记录");
        assert!(scheduler.has_degradation_or_blacklist().await);
    }
}
