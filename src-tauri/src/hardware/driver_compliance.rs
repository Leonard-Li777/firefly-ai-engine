// hardware/driver_compliance.rs
// GPU 驱动合规性检测服务
// 1:1 移植桌面端 GpuDriverComplianceService

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::gpu_info::AccelerationTier;

/// 降级信息（驱动不合规时记录）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DowngradeInfo {
    /// 是否发生了降级
    pub downgraded: bool,
    /// GPU 名称
    pub gpu_name: String,
    /// 最佳层级（如 CUDA）
    pub best_tier: String,
    /// 实际选用层级（如 Vulkan）
    pub current_tier: String,
    /// 降级原因
    pub reason: DowngradeReason,
    /// 用户友好提示
    pub message: String,
}

/// 降级原因
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DowngradeReason {
    /// 驱动版本过低
    GpuDriverOutdated,
    /// 显存不足 OOM
    GpuOom,
    /// 缺少依赖 DLL/SO
    DllMissing,
    /// CPU 指令集不兼容（如缺失 AVX2/AVX 导致 0xC000001D 非法指令）
    CpuInstructionUnsupported,
    /// 其他未知错误
    Unknown,
}

impl DowngradeReason {
    /// 是否属于「引擎二进制或底层驱动/指令集不兼容」错误，需拉黑当前引擎并触发降级。
    ///
    /// - `GpuDriverOutdated` / `DllMissing` / `CpuInstructionUnsupported`：引擎本身无法在当前环境运行，
    ///   应拉黑并尝试回退至其他已安装引擎。
    /// - `GpuOom` / `Unknown`：属于单次模型显存不足、模型文件或启动参数异常，并非引擎不兼容，
    ///   严禁永久拉黑已安装 GPU 引擎（否则切回小模型仍会误报「未安装引擎」并触发驱动升级告警）。
    pub fn is_engine_incompatibility(&self) -> bool {
        matches!(
            self,
            DowngradeReason::GpuDriverOutdated
                | DowngradeReason::DllMissing
                | DowngradeReason::CpuInstructionUnsupported
        )
    }
}

/// 驱动合规性检测结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComplianceResult {
    pub compliant: bool,
    pub gpu_name: Option<String>,
    pub reason: Option<DowngradeReason>,
}

/// 驱动合规性服务（线程安全）
pub struct DriverComplianceService {
    /// 已标记为不合规的二进制路径（key = 规范化路径）
    non_compliant_binaries: Mutex<HashMap<String, ComplianceResult>>,
    /// 当前降级信息
    downgrade_info: Mutex<Option<DowngradeInfo>>,
}

impl DriverComplianceService {
    pub fn new() -> Arc<Self> {
        Arc::new(DriverComplianceService {
            non_compliant_binaries: Mutex::new(HashMap::new()),
            downgrade_info: Mutex::new(None),
        })
    }

    /// 记录降级信息（CUDA → Vulkan 等）
    pub async fn set_downgrade_info(&self, info: DowngradeInfo) {
        debug!(
            "记录驱动降级: {} → {}, GPU: {}",
            info.best_tier, info.current_tier, info.gpu_name
        );
        let mut guard = self.downgrade_info.lock().await;
        *guard = Some(info);
    }

    /// 获取当前降级信息
    pub async fn get_downgrade_info(&self) -> Option<DowngradeInfo> {
        let guard = self.downgrade_info.lock().await;
        guard.clone()
    }

    /// 标记二进制路径不合规（运行时捕获到 GPU 致命错误时调用）
    pub async fn mark_non_compliant(
        &self,
        binary_path: &str,
        reason: DowngradeReason,
        gpu_name: Option<String>,
    ) {
        let key = normalize_path(binary_path);
        warn!(
            "标记驱动不合规: {} (原因: {:?})",
            binary_path, reason
        );
        let mut guard = self.non_compliant_binaries.lock().await;
        guard.insert(
            key,
            ComplianceResult {
                compliant: false,
                gpu_name,
                reason: Some(reason),
            },
        );
    }

    /// 检查二进制路径是否不合规
    pub async fn is_non_compliant(&self, binary_path: &str) -> bool {
        let key = normalize_path(binary_path);
        let guard = self.non_compliant_binaries.lock().await;
        guard.get(&key).map(|r| !r.compliant).unwrap_or(false)
    }

    /// 检查是否存在任意被标记不合规的二进制缓存
    pub async fn has_non_compliant(&self) -> bool {
        let guard = self.non_compliant_binaries.lock().await;
        guard.values().any(|r| !r.compliant)
    }

    /// 清除合规性缓存
    pub async fn clear_cache(&self) {
        let mut guard = self.non_compliant_binaries.lock().await;
        guard.clear();
        let mut dg = self.downgrade_info.lock().await;
        *dg = None;
        info!("驱动合规性缓存已清除");
    }

    /// 根据 stderr 输出内容判断降级原因（多行输入按行过滤可忽略日志后再逐行分类）
    pub fn classify_error(stderr: &str) -> Option<DowngradeReason> {
        if stderr.contains('\n') {
            return stderr.lines().find_map(Self::classify_single_line);
        }
        Self::classify_single_line(stderr)
    }

    fn classify_single_line(line: &str) -> Option<DowngradeReason> {
        if is_ignorable_llama_stderr_line(line) {
            return None;
        }
        let lower = line.to_lowercase();

        // CUDA OOM
        if lower.contains("cuda out of memory")
            || lower.contains("failed to allocate")
            || lower.contains("out of memory")
            || lower.contains("ggml_cuda_init: failed to initialize")
        {
            return Some(DowngradeReason::GpuOom);
        }

        // 驱动版本 / GPU 架构不兼容问题
        // @pitfall: 严禁使用裸 `cuda error` 宽泛匹配；运行期 CUDA 异常（如 illegal memory access、
        // launch timed out / Windows TDR、unspecified launch failure、device-side assert）不是驱动过旧，
        // 误判为 GpuDriverOutdated 会触发 mark_non_compliant 永久拉黑唯一已安装引擎，详见 2026-12-24 线上事故
        if lower.contains("driver version is insufficient")
            || lower.contains("driver version insufficient")
            || lower.contains("insufficient driver")
            || lower.contains("cudaerrorinsufficientdriver")
            || lower.contains("nvml driver")
            || lower.contains("no kernel image is available")
            || lower.contains("unsupported ptx version")
            || lower.contains("ptx was compiled with an unsupported toolchain")
            || lower.contains("forward compatibility was attempted on non supported hw")
        {
            return Some(DowngradeReason::GpuDriverOutdated);
        }

        // DLL / 依赖缺失：必须同时命中「缺失/加载失败语义」与「动态库/CUDA 运行库标识」，
        // 严禁把 llama-server 正常的 `load_backend: loaded ... backend from ...\ggml-*.dll` 信息日志误判为 DllMissing
        let has_missing_or_load_error = lower.contains("cannot find")
            || lower.contains("not found")
            || lower.contains("not be found")
            || lower.contains("no such file")
            || lower.contains("cannot open shared object")
            || lower.contains("failed to load")
            || lower.contains("could not load")
            || lower.contains("error loading")
            || lower.contains("error while loading")
            || lower.contains("unable to load")
            || lower.contains("library not loaded")
            || lower.contains("loadlibrary failed")
            || lower.contains("error 126")
            || lower.contains("missing")
            || lower.contains("0xc0000135")
            || lower.contains("status_dll_not_found")
            || lower.contains("0xc0000139")
            || lower.contains("status_entrypoint_not_found")
            || lower.contains("找不到指定的模块")
            || lower.contains("无法继续执行代码")
            || lower.contains("找不到");
        if has_missing_or_load_error {
            let has_library_token = has_library_extension(&lower, ".dll")
                || has_library_extension(&lower, ".so")
                || has_library_extension(&lower, ".dylib")
                || lower.contains("shared library")
                || lower.contains("shared libraries")
                || lower.contains("shared object")
                || lower.contains("libcuda")
                || lower.contains("cublas")
                || lower.contains("cudart")
                || lower.contains("nvcuda")
                || lower.contains("0xc0000135")
                || lower.contains("status_dll_not_found")
                || lower.contains("0xc0000139")
                || lower.contains("status_entrypoint_not_found");
            if has_library_token {
                return Some(DowngradeReason::DllMissing);
            }
        }

        // Vulkan 显存不足
        if lower.contains("vulkan allocation failed") || lower.contains("vk_error_out_of_device_memory") {
            return Some(DowngradeReason::GpuOom);
        }

        // CPU 指令集不兼容（如缺失 AVX2/AVX 导致 0xC000001D 非法指令）
        if lower.contains("illegal instruction")
            || lower.contains("invalid instruction")
            || lower.contains("0xc000001d")
            || lower.contains("sigill")
            || lower.contains("cpu does not support")
            || (lower.contains("avx") && lower.contains("not supported"))
        {
            return Some(DowngradeReason::CpuInstructionUnsupported);
        }

        None
    }

    /// 根据降级原因生成受控码（由 UI 层通过 t() 本地化展示，严禁后端硬编码中文）
    pub fn make_downgrade_message(
        reason: &DowngradeReason,
        best_tier: &str,
        current_tier: &str,
    ) -> String {
        let from = best_tier.to_uppercase();
        let to = current_tier.to_uppercase();
        match reason {
            DowngradeReason::GpuDriverOutdated => format!(
                "[I18N:DOWNGRADE_DRIVER_OUTDATED|from={}|to={}]",
                from, to
            ),
            DowngradeReason::GpuOom => format!("[I18N:DOWNGRADE_GPU_OOM|from={}|to={}]", from, to),
            DowngradeReason::DllMissing => {
                format!("[I18N:DOWNGRADE_DLL_MISSING|from={}|to={}]", from, to)
            }
            DowngradeReason::CpuInstructionUnsupported => format!(
                "[I18N:DOWNGRADE_CPU_INSTRUCTION|from={}|to={}]",
                from, to
            ),
            DowngradeReason::Unknown => format!("[I18N:DOWNGRADE_UNKNOWN|from={}|to={}]", from, to),
        }
    }
}

/// NVIDIA 驱动探测结果的进程级缓存
///
/// 背景（2026-10-22 崩溃）：`GET /api/engine/list` 被 desktop 每 3 秒轮询一次，
/// 该接口每次都会调用 `detect_nvidia_driver_info()`。探测路径含
/// `LoadLibraryA("nvcuda.dll")` → `transmute` 成函数指针 → `cuDriverGetVersion` → `FreeLibrary`
/// 的 unsafe FFI，崩溃前实测每秒被触发 1–3 次（并发）。
/// 驱动版本在一次运行期内不会变化，无需每次重探。
///
/// 缓存策略：成功结果缓存 60s；失败结果只缓存 10s，避免 nvidia-smi 临时不可用
/// 把「无驱动」固化整整一分钟。整个探测过程持锁串行化 —— 并发进入 FFI 路径
/// 是本次崩溃最可疑的诱因，排队等一次结果远好于并发 LoadLibrary/FreeLibrary。
static NVIDIA_DRIVER_PROBE: OnceLock<Mutex<Option<(Instant, (Option<f64>, Option<f64>))>>> =
    OnceLock::new();

/// 探测成功时的缓存有效期（驱动版本运行期不变）
const DRIVER_PROBE_TTL_OK: Duration = Duration::from_secs(60);
/// 探测失败（含 nvidia-smi 不可用）时的缓存有效期
const DRIVER_PROBE_TTL_FAIL: Duration = Duration::from_secs(10);
/// 单次 nvidia-smi 探测的超时上限
///
/// 探测已被互斥锁串行化，一旦 nvidia-smi 卡住会连带拖住后续所有 `/api/engine/list`
/// 请求；超时后直接走 nvcuda.dll 回退，宁可拿不到精确驱动版本也不能阻塞 HTTP 服务。
const DRIVER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// NVIDIA GPU 扩展探测结果（供 `GET /api/wemm/profile` 输出驱动版本与计算能力）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NvidiaGpuProbeInfo {
    /// NVIDIA 口径驱动版本（如 `"560.94"`）
    pub driver_version: Option<String>,
    /// 主 NVIDIA 适配器计算能力（如 `"8.9"`）
    pub compute_cap: Option<String>,
}

/// 解析 `nvidia-smi --query-gpu=driver_version,compute_cap --format=csv,noheader` 输出，
/// 提取主 NVIDIA 适配器的 `(driver_version, compute_cap)`。
/// 忽略空行、`[N/A]`、`Not Supported` 等占位值；多卡时取首个有效适配器。
pub fn parse_nvidia_smi_driver_and_compute_cap(stdout: &str) -> (Option<String>, Option<String>) {
    fn clean_field(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "n/a"
            || lower == "[n/a]"
            || lower == "not supported"
            || lower == "[not supported]"
            || lower == "unknown"
        {
            return None;
        }
        // 仅接受合法数字版本号格式（如 "560.94"、"8.9"、"528"）
        if !trimmed.chars().all(|c| c.is_ascii_digit() || c == '.')
            || trimmed.starts_with('.')
            || trimmed.ends_with('.')
            || trimmed.contains("..")
        {
            return None;
        }
        Some(trimmed.to_string())
    }

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split(',');
        let driver = parts.next().and_then(clean_field);
        let cap = parts.next().and_then(clean_field);
        if driver.is_some() || cap.is_some() {
            return (driver, cap);
        }
    }
    (None, None)
}

/// NVIDIA `driver_version` + `compute_cap` 探测结果的进程级缓存
static NVIDIA_GPU_PROBE_INFO: OnceLock<Mutex<Option<(Instant, NvidiaGpuProbeInfo)>>> =
    OnceLock::new();

/// 探测主 NVIDIA 适配器的精确驱动版本与 CUDA 计算能力（`compute_cap`）。
/// 优先使用 `nvidia-smi --query-gpu=driver_version,compute_cap --format=csv,noheader`，
/// 失败时回退 `detect_nvidia_driver_info()` 提供驱动版本（`compute_cap` 留空）。
/// 带进程级 60s/10s 缓存与互斥串行化，供 `/api/wemm/profile` 高频调用零阻塞。
pub async fn detect_nvidia_gpu_probe_info() -> NvidiaGpuProbeInfo {
    if !cfg!(windows) && !cfg!(target_os = "linux") {
        return NvidiaGpuProbeInfo::default();
    }

    let cell = NVIDIA_GPU_PROBE_INFO.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().await;

    if let Some((at, cached)) = guard.as_ref() {
        let ttl = if cached.driver_version.is_some() || cached.compute_cap.is_some() {
            DRIVER_PROBE_TTL_OK
        } else {
            DRIVER_PROBE_TTL_FAIL
        };
        if at.elapsed() < ttl {
            return cached.clone();
        }
    }

    let fresh = detect_nvidia_gpu_probe_info_uncached().await;
    *guard = Some((Instant::now(), fresh.clone()));
    fresh
}

async fn detect_nvidia_gpu_probe_info_uncached() -> NvidiaGpuProbeInfo {
    let mut smi_cmd = tokio::process::Command::new("nvidia-smi");
    smi_cmd.args([
        "--query-gpu=driver_version,compute_cap",
        "--format=csv,noheader",
    ]);
    crate::win_proc::apply_no_window(&mut smi_cmd);
    smi_cmd.kill_on_drop(true);

    if let Ok(Ok(output)) = tokio::time::timeout(DRIVER_PROBE_TIMEOUT, smi_cmd.output()).await {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let (driver_version, compute_cap) = parse_nvidia_smi_driver_and_compute_cap(&stdout);
            if driver_version.is_some() || compute_cap.is_some() {
                tracing::debug!(
                    "[驱动合规] nvidia-smi CSV 探测成功 - driver_version={:?}, compute_cap={:?}",
                    driver_version,
                    compute_cap
                );
                return NvidiaGpuProbeInfo {
                    driver_version,
                    compute_cap,
                };
            }
        }
    }

    // 回退至既有 detect_nvidia_driver_info（nvidia-smi 表格 / nvcuda.dll）
    let (driver_num, _) = detect_nvidia_driver_info().await;
    NvidiaGpuProbeInfo {
        driver_version: driver_num.map(|v| format!("{:.2}", v)),
        compute_cap: None,
    }
}

/// 检测 Windows/Linux 环境下 NVIDIA 显卡驱动主版本与 CUDA 最大版本号
///
/// 带进程级缓存与串行化，供高频轮询路径（`/api/engine/list`、`/api/engine/status`）安全调用。
pub async fn detect_nvidia_driver_info() -> (Option<f64>, Option<f64>) {
    if !cfg!(windows) && !cfg!(target_os = "linux") {
        return (None, None);
    }

    let cell = NVIDIA_DRIVER_PROBE.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().await;

    if let Some((at, cached)) = guard.as_ref() {
        let ttl = if cached.0.is_some() || cached.1.is_some() {
            DRIVER_PROBE_TTL_OK
        } else {
            DRIVER_PROBE_TTL_FAIL
        };
        if at.elapsed() < ttl {
            return *cached;
        }
    }

    let fresh = detect_nvidia_driver_info_uncached().await;
    *guard = Some((Instant::now(), fresh));
    fresh
}

/// 实际执行探测（nvidia-smi 优先，失败回退 nvcuda.dll 的 cuDriverGetVersion）
///
/// 仅供 [`detect_nvidia_driver_info`] 在缓存失效时调用 —— 外部一律走带缓存的入口，
/// 否则会把 unsafe FFI 重新暴露给高频轮询路径。
async fn detect_nvidia_driver_info_uncached() -> (Option<f64>, Option<f64>) {
    if !cfg!(windows) && !cfg!(target_os = "linux") {
        return (None, None);
    }

    // 1. 优先尝试通过 nvidia-smi 提取最精确的 Driver Version 与 CUDA Version
    let mut smi_cmd = tokio::process::Command::new("nvidia-smi");
    // 抑制 nvidia-smi 控制台窗口闪烁
    crate::win_proc::apply_no_window(&mut smi_cmd);
    // 超时后连子进程一起回收，避免残留僵尸 nvidia-smi
    smi_cmd.kill_on_drop(true);
    let smi_output = tokio::time::timeout(DRIVER_PROBE_TIMEOUT, smi_cmd.output()).await;
    if let Ok(Ok(output)) = smi_output {
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        let driver_re = regex::Regex::new(r"Driver Version:\s*(\d+\.?\d*)").ok();
        let cuda_re = regex::Regex::new(r"CUDA Version:\s*(\d+\.?\d*)").ok();

        let driver_ver = driver_re
            .and_then(|re| re.captures(&text))
            .and_then(|cap| cap.get(1))
            .and_then(|m| m.as_str().parse::<f64>().ok());

        let cuda_ver = cuda_re
            .and_then(|re| re.captures(&text))
            .and_then(|cap| cap.get(1))
            .and_then(|m| m.as_str().parse::<f64>().ok());

        if driver_ver.is_some() || cuda_ver.is_some() {
            tracing::debug!(
                "[驱动合规] nvidia-smi 探测成功 - 驱动版本: {:?}, CUDA 版本: {:?}",
                driver_ver,
                cuda_ver
            );
            return (driver_ver, cuda_ver);
        }
    }

    #[cfg(windows)]
    {
        // 2. 回退通过 nvcuda.dll 提取驱动支持的最高 CUDA API 版本
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
        unsafe {
            let dll_name = b"nvcuda.dll\0";
            let h_module = LoadLibraryA(dll_name.as_ptr());
            if !h_module.is_null() {
                let proc_name = b"cuDriverGetVersion\0";
                if let Some(proc) = GetProcAddress(h_module, proc_name.as_ptr()) {
                    type PfnCuDriverGetVersion = unsafe extern "system" fn(*mut i32) -> i32;
                    let get_ver_fn: PfnCuDriverGetVersion = std::mem::transmute(proc);
                    let mut version: i32 = 0;
                    if get_ver_fn(&mut version) == 0 && version > 0 {
                        // version 格式：major * 1000 + minor * 10 (例如 13010 代表 13.1, 12040 代表 12.4)
                        let major = version / 1000;
                        let minor = (version % 1000) / 10;
                        let cuda_ver = major as f64 + (minor as f64 / 10.0);
                        windows_sys::Win32::Foundation::FreeLibrary(h_module);

                        // 根据 NVIDIA 官方驱动与 CUDA 版本对应关系精确基准估算：
                        // CUDA 13.0+ 对应 Windows 驱动最低 R560 (560.00+)
                        // CUDA 12.4+ 对应 Windows 驱动最低 R550 (550.58+)
                        // CUDA 12.0+ 对应 Windows 驱动最低 R525 (527.41+)
                        let baseline_driver_ver = if cuda_ver >= 13.0 {
                            565.0
                        } else if cuda_ver >= 12.4 {
                            550.0
                        } else if cuda_ver >= 12.0 {
                            525.0
                        } else {
                            450.0
                        };

                        tracing::debug!(
                            "[驱动合规] nvcuda.dll 探测成功: CUDA API 版本: {}, 映射驱动基准: {}",
                            cuda_ver,
                            baseline_driver_ver
                        );
                        return (Some(baseline_driver_ver), Some(cuda_ver));
                    }
                }
                windows_sys::Win32::Foundation::FreeLibrary(h_module);
            }
        }
    }

    (None, None)
}

/// 获取显卡驱动官方下载页面 URL（支持 CN / 国际区分）
pub fn get_vendor_driver_update_url(vendor: &str, is_cn: bool) -> &'static str {
    match vendor.to_lowercase().as_str() {
        "nvidia" => {
            if is_cn {
                "https://www.nvidia.cn/Download/index.aspx"
            } else {
                "https://www.nvidia.com/Download/index.aspx"
            }
        }
        "amd" => {
            if is_cn {
                "https://www.amd.com/zh-cn/support"
            } else {
                "https://www.amd.com/en/support"
            }
        }
        "intel" => {
            if is_cn {
                "https://www.intel.cn/content/www/cn/zh/download-center/home.html"
            } else {
                "https://www.intel.com/content/www/us/en/download-center/home.html"
            }
        }
        _ => {
            if is_cn {
                "https://www.nvidia.cn/Download/index.aspx"
            } else {
                "https://www.nvidia.com/Download/index.aspx"
            }
        }
    }
}
/// 规范化路径作为缓存键
fn normalize_path(path: &str) -> String {
    path.to_lowercase()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

/// 严格校验时间 token：非空、首字节为 ASCII 数字、至少包含 `.` 或 `:`，全字节属于 `0-9 . :`
fn is_time_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return false;
    }
    let mut has_sep = false;
    for &b in bytes {
        match b {
            b'0'..=b'9' => {}
            b'.' | b':' => has_sep = true,
            _ => return false,
        }
    }
    has_sep
}

/// 严格校验日期 token：非空、首字节为 ASCII 数字、至少包含 `-` 或 `/`，全字节属于 `0-9 - /`
fn is_date_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return false;
    }
    let mut has_sep = false;
    for &b in bytes {
        match b {
            b'0'..=b'9' => {}
            b'-' | b'/' => has_sep = true,
            _ => return false,
        }
    }
    has_sep
}

/// 判断是否为可安全忽略的 llama-server 非错误日志行（Debug/Info 级日志或推理 Prompt 载荷行）
///
/// 防止 `--verbose` 或常规推理日志中的用户 Prompt / 系统提示词触发关键词误报（如 2026-12-13 生产事故）。
pub(crate) fn is_ignorable_llama_stderr_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let mut parts = trimmed.split_whitespace();
    if let (Some(t1), Some(t2)) = (parts.next(), parts.next()) {
        if is_time_token(t1) && matches!(t2, "D" | "I") {
            return true;
        }
        if let Some(t3) = parts.next() {
            if is_date_token(t1) && is_time_token(t2) && matches!(t3, "D" | "I") {
                return true;
            }
        }
    }

    trimmed.contains("launch_slot_:")
        || trimmed.contains("launching slot :")
        || trimmed.contains("\"prompt\":")
        || trimmed.contains("\"content\":")
        || trimmed.contains("\"messages\":")
}

/// 词边界校验动态库扩展名（`.dll` / `.so` / `.dylib`），防止 `.source` / `.socket` 等普通文件名误命中 `.so`
fn has_library_extension(text: &str, ext: &str) -> bool {
    let mut rest = text;
    while let Some(idx) = rest.find(ext) {
        let after = &rest[idx + ext.len()..];
        let next_char = after.chars().next();
        if match next_char {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && c != '_',
        } {
            return true;
        }
        rest = after;
    }
    false
}

/// 判断 tier 序列中的降级顺序
/// CUDA -> Vulkan -> CPU
pub fn get_fallback_tier(current: &AccelerationTier) -> Option<AccelerationTier> {
    match current {
        AccelerationTier::Cuda => Some(AccelerationTier::Vulkan),
        AccelerationTier::Hip => Some(AccelerationTier::Vulkan),
        AccelerationTier::Sycl => Some(AccelerationTier::Vulkan),
        AccelerationTier::Rocm => Some(AccelerationTier::Vulkan),
        AccelerationTier::Metal => Some(AccelerationTier::Cpu), // macOS Metal -> CPU
        AccelerationTier::Vulkan => Some(AccelerationTier::Cpu),
        AccelerationTier::Cpu => None, // 已到底，无法再降级
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驱动过旧 / CUDA API 版本不足 → GpuDriverOutdated（避免拉起高版本 CUDA 引擎闪退）
    #[test]
    fn classify_driver_outdated_branches() {
        assert_eq!(
            DriverComplianceService::classify_error("CUDA error: driver version is insufficient for CUDA driver version"),
            Some(DowngradeReason::GpuDriverOutdated)
        );
        assert_eq!(
            DriverComplianceService::classify_error("insufficient driver"),
            Some(DowngradeReason::GpuDriverOutdated)
        );
        assert_eq!(
            DriverComplianceService::classify_error("NVML driver/library version mismatch"),
            Some(DowngradeReason::GpuDriverOutdated)
        );
        assert_eq!(
            DriverComplianceService::classify_error("cudaErrorInsufficientDriver: CUDA driver version is insufficient"),
            Some(DowngradeReason::GpuDriverOutdated)
        );
        assert_eq!(
            DriverComplianceService::classify_error("the provided PTX was compiled with an unsupported toolchain"),
            Some(DowngradeReason::GpuDriverOutdated)
        );
    }

    /// 回归测试（2026-12-24 线上事故）：运行期泛化 CUDA error（非法访存/TDR 超时/核函数断言）绝不得误判为 GpuDriverOutdated
    #[test]
    fn classify_runtime_cuda_errors_do_not_misclassify_as_driver_outdated() {
        for line in [
            "CUDA error: an illegal memory access was encountered",
            "CUDA error: the launch timed out and was terminated",
            "CUDA error: unspecified launch failure",
            "ggml_cuda_op_mul_mat: CUDA error: device-side assert triggered",
            "CUDA error: invalid argument",
        ] {
            assert_eq!(
                DriverComplianceService::classify_error(line),
                None,
                "运行期 CUDA 异常不应误判为驱动过旧: {}",
                line
            );
        }
    }

    /// CPU 指令集缺失（0xC000001D 非法指令）→ CpuInstructionUnsupported
    #[test]
    fn classify_cpu_instruction_unsupported_branches() {
        assert_eq!(
            DriverComplianceService::classify_error("Exception 0xC000001D in thread illegal instruction"),
            Some(DowngradeReason::CpuInstructionUnsupported)
        );
        assert_eq!(
            DriverComplianceService::classify_error("this CPU does not support AVX2"),
            Some(DowngradeReason::CpuInstructionUnsupported)
        );
        assert_eq!(
            DriverComplianceService::classify_error("SIGILL: illegal instruction"),
            Some(DowngradeReason::CpuInstructionUnsupported)
        );
    }

    /// 显存瞬时耗尽 / Vulkan 分配失败 → GpuOom（触发熔断降级）
    #[test]
    fn classify_oom_branches() {
        assert_eq!(
            DriverComplianceService::classify_error("CUDA out of memory: tried to allocate 512 MiB"),
            Some(DowngradeReason::GpuOom)
        );
        assert_eq!(
            DriverComplianceService::classify_error("vk_error_out_of_device_memory"),
            Some(DowngradeReason::GpuOom)
        );
    }

    /// 缺失运行库 DLL / SO → DllMissing
    #[test]
    fn classify_dll_missing_branches() {
        assert_eq!(
            DriverComplianceService::classify_error("The specified module could not be found. nvcuda.dll"),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error("cannot find shared library libcublas.so.12"),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "The code execution cannot proceed because cudart64_12.dll was not found."
            ),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "error while loading shared libraries: libcudart.so.12: cannot open shared object file: No such file or directory"
            ),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "dyld: Library not loaded: @rpath/libggml-metal.dylib"
            ),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "Process exited with code 0xC0000135 (STATUS_DLL_NOT_FOUND)"
            ),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "由于找不到 cudart64_12.dll，无法继续执行代码。"
            ),
            Some(DowngradeReason::DllMissing)
        );
    }

    /// 正常加载后端 DLL 的信息日志及非动态库扩展名（如 .source）严禁误判为 DllMissing
    #[test]
    fn classify_normal_dll_load_logs_returns_none() {
        assert_eq!(
            DriverComplianceService::classify_error(
                "0.00.128.995 I load_backend: loaded CUDA backend from C:\\Users\\test\\AppData\\Roaming\\com.firefly.ai-engine\\engines\\llama-b13111-bin-win-cuda-13.5-x64\\ggml-cuda.dll"
            ),
            None
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "0.00.132.431 I load_backend: loaded RPC backend from C:\\engines\\ggml-rpc.dll"
            ),
            None
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "0.00.146.060 I load_backend: loaded CPU backend from C:\\engines\\ggml-cpu-alderlake.dll"
            ),
            None
        );
        assert_eq!(
            DriverComplianceService::classify_error("ggml_cuda_init: found 1 CUDA devices"),
            None
        );
        assert_eq!(
            DriverComplianceService::classify_error("failed to load app.source: not found"),
            None
        );
    }

    /// 回归测试（2026-12-13 生产事故）：llama-server Debug/Info 日志与 Prompt 载荷绝不得误判为致命错误
    #[test]
    fn classify_ignores_debug_info_and_prompt_payload_lines() {
        // 真实生产事故日志片段：同时包含 `.dll` 与 `找不到`，但属于 D 级 launch_slot_ prompt 载荷
        let prod_line = r#"2.06.811.906 D slot   launch_slot_: id  0 | task -1 | launching slot : {"prompt":"...快捷方式(.lnk/.url)、可执行文件(.exe/.dll)...找不到任何真实名称时..."}"#;
        assert_eq!(DriverComplianceService::classify_error(prod_line), None);

        // 日期 + 时间前缀的 I / D 级日志
        assert_eq!(
            DriverComplianceService::classify_error(
                "2026-12-12 21:58:26.123 I server: failed to load foo.dll in prompt text"
            ),
            None
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                "2026/12/12 21:58:26.123 D slot: cuda out of memory mentioned in prompt"
            ),
            None
        );

        // 推理载荷字段兜底（无时间戳前缀）
        assert_eq!(
            DriverComplianceService::classify_error(
                r#"{"messages":[{"role":"user","content":"找不到 cublas64_12.dll"}]}"#
            ),
            None
        );
        assert_eq!(
            DriverComplianceService::classify_error(
                r#"{"prompt":"cuda out of memory when running test"}"#
            ),
            None
        );

        // 非法首 token（纯符号 `.` / `:` 或纯数字）不应被误判为时间前缀而跳过真实错误
        assert!(!is_ignorable_llama_stderr_line(". D cannot find cublas64_12.dll"));
        assert!(!is_ignorable_llama_stderr_line(": I cannot find cublas64_12.dll"));
        assert!(!is_ignorable_llama_stderr_line("12345 D cannot find cublas64_12.dll"));
        assert_eq!(
            DriverComplianceService::classify_error(". D cannot find cublas64_12.dll"),
            Some(DowngradeReason::DllMissing)
        );
        assert_eq!(
            DriverComplianceService::classify_error("2.06.811.906 E cannot find cublas64_12.dll"),
            Some(DowngradeReason::DllMissing)
        );
    }

    /// 多行 stderr 首行为 I/D 级日志但后续行包含真实 OOM 错误时，不能被首行短路漏判
    #[test]
    fn classify_multiline_stderr_skips_ignorable_header_and_detects_real_error() {
        let multiline = "00.01.200 I main: starting server\n2026-12-13 00:01:21 D launch_slot_: prompt ok\nggml_cuda_init: CUDA out of memory";
        assert_eq!(
            DriverComplianceService::classify_error(multiline),
            Some(DowngradeReason::GpuOom)
        );
    }

    /// 无法分类的未知错误返回 None，交由 Unknown 降级消息兜底
    #[test]
    fn classify_unknown_returns_none() {
        assert_eq!(DriverComplianceService::classify_error("some random stderr"), None);
    }

    /// mark_non_compliant / is_non_compliant 状态转移（路径规范化后命中同一缓存键）
    #[tokio::test]
    async fn mark_and_query_non_compliant_state() {
        let svc = DriverComplianceService::new();
        assert!(!svc.has_non_compliant().await);
        assert!(!svc.is_non_compliant("C:\\engines\\cuda\\llama-server.exe").await);

        svc.mark_non_compliant(
            "C:\\engines\\cuda\\llama-server.exe",
            DowngradeReason::GpuDriverOutdated,
            Some("NVIDIA GeForce GTX 1060".to_string()),
        )
        .await;
        assert!(svc.has_non_compliant().await);
        // 正反斜杠与大小写归一后仍应命中
        assert!(svc.is_non_compliant("c:/engines/CUDA/llama-server.exe").await);

        svc.clear_cache().await;
        assert!(!svc.has_non_compliant().await);
        assert!(!svc.is_non_compliant("C:\\engines\\cuda\\llama-server.exe").await);
    }

    /// 降级阶梯：CUDA/HIP/SYCL/ROCm → Vulkan → CPU，CPU 为终点
    #[test]
    fn fallback_tier_ladder_is_complete() {
        assert_eq!(get_fallback_tier(&AccelerationTier::Cuda), Some(AccelerationTier::Vulkan));
        assert_eq!(get_fallback_tier(&AccelerationTier::Vulkan), Some(AccelerationTier::Cpu));
        assert_eq!(get_fallback_tier(&AccelerationTier::Cpu), None);
    }

    /// 驱动过旧降级消息输出结构化受控码（由 UI 层通过 t() 本地化展示）
    #[test]
    fn downgrade_message_mentions_driver_update() {
        let msg = DriverComplianceService::make_downgrade_message(
            &DowngradeReason::GpuDriverOutdated,
            "CUDA",
            "VULKAN",
        );
        assert_eq!(msg, "[I18N:DOWNGRADE_DRIVER_OUTDATED|from=CUDA|to=VULKAN]");
    }

    /// NVIDIA 驱动探测走进程级缓存：命中缓存时不得再进入 nvidia-smi / nvcuda.dll FFI
    ///
    /// 该探测被 `/api/engine/list` 每 3s 触发一次，且内含 unsafe `LoadLibraryA` 调用，
    /// 是 2026-10-22 引擎进程崩溃（0xC0000005 @ firefly-ai-engine.exe）最可疑的诱因，
    /// 必须保证高频/并发调用下只探一次。
    #[tokio::test]
    async fn driver_probe_hits_process_cache() {
        if !cfg!(windows) && !cfg!(target_os = "linux") {
            return;
        }

        let cell = NVIDIA_DRIVER_PROBE.get_or_init(|| Mutex::new(None));
        // 哨兵值：真实机器上不可能正好是这个组合，用于证明「没有重新探测」
        let sentinel = (Some(555.0_f64), Some(12.4_f64));

        // 1. 新鲜缓存 → 直接返回缓存值，时间戳保持不变（未重新探测）
        let seeded_at = Instant::now();
        *cell.lock().await = Some((seeded_at, sentinel));
        assert_eq!(detect_nvidia_driver_info().await, sentinel, "命中缓存应返回缓存值");
        let at_after_hit = cell.lock().await.as_ref().map(|(at, _)| *at).unwrap();
        assert_eq!(at_after_hit, seeded_at, "命中缓存时不得重新探测");

        // 2. 缓存过期（超过成功 TTL）→ 重新探测并刷新时间戳
        let expired_at = Instant::now() - DRIVER_PROBE_TTL_OK - Duration::from_secs(1);
        *cell.lock().await = Some((expired_at, sentinel));
        let refreshed = detect_nvidia_driver_info().await;
        let at_after_refresh = cell.lock().await.as_ref().map(|(at, _)| *at).unwrap();
        assert!(
            at_after_refresh > expired_at,
            "缓存过期后必须重新探测并回写时间戳"
        );

        // 3. 重新探测的结果已回写缓存，紧接着再调一次应直接命中
        assert_eq!(
            detect_nvidia_driver_info().await,
            refreshed,
            "探测结果应已回写缓存，后续调用保持一致"
        );

        // 清理，避免影响同进程内其它用例
        *cell.lock().await = None;
    }
}

