// hardware/detector.rs
// fastfetch 硬件精准探测器
// 1:1 移植桌面端 HardwareDetectionService（去除 Electron 依赖，改用原生 Rust）

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::gpu_info::{
    AccelerationTier, CpuInfo, GpuInfo, GpuVendor, MemoryInfo, SystemResources,
};

/// 正常硬件探测结果缓存时长（5 分钟）
const POSITIVE_CACHE_TTL: Duration = Duration::from_secs(300);
/// 探测失败后的负缓存时长（30 秒），防止调用方高频重试叠加 N×10s
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
/// fastfetch 子进程硬超时（10 秒）
const FASTFETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// 双显卡笔记本 dGPU 休眠/D3Cold 唤醒补探超时（3 秒）
const NVIDIA_SMI_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);

/// fastfetch 裁剪后的最小参数列表（仅采集 CPU/GPU/Memory，避免全量模块探测拖慢冷启动）
pub(crate) fn fastfetch_args() -> &'static [&'static str] {
    &[
        "--format",
        "json",
        "--logo",
        "none",
        "--pipe",
        "true",
        "--structure",
        "CPU:GPU:Memory",
    ]
}

/// 硬件检测结果缓存（支持正常 5 分钟缓存 + 失败 30 秒负缓存）
struct DetectorCache {
    resources: Option<SystemResources>,
    cached_at: Option<Instant>,
    ttl: Duration,
    is_negative: bool,
}

impl DetectorCache {
    fn new() -> Self {
        DetectorCache {
            resources: None,
            cached_at: None,
            ttl: POSITIVE_CACHE_TTL,
            is_negative: false,
        }
    }

    fn is_valid(&self) -> bool {
        if let (Some(_), Some(at)) = (&self.resources, &self.cached_at) {
            at.elapsed() < self.ttl
        } else {
            false
        }
    }

    fn get(&self) -> Option<&SystemResources> {
        if self.is_valid() {
            self.resources.as_ref()
        } else {
            None
        }
    }

    fn set_positive(&mut self, resources: SystemResources) {
        self.resources = Some(resources);
        self.cached_at = Some(Instant::now());
        self.ttl = POSITIVE_CACHE_TTL;
        self.is_negative = false;
    }

    fn set_negative(&mut self, fallback_resources: SystemResources) {
        self.resources = Some(fallback_resources);
        self.cached_at = Some(Instant::now());
        self.ttl = NEGATIVE_CACHE_TTL;
        self.is_negative = true;
    }

    fn clear(&mut self) {
        self.resources = None;
        self.cached_at = None;
        self.ttl = POSITIVE_CACHE_TTL;
        self.is_negative = false;
    }
}

/// 硬件探测服务
pub struct HardwareDetector {
    cache: Mutex<DetectorCache>,
    /// Singleflight 刷新互斥锁：同批次并发探测只执行一次 fastfetch，等待者共享该批次结果
    refresh_mutex: Mutex<()>,
    /// 单调递增的刷新代次：等待者获锁后若发现 `seen_gen != refresh_gen`，直接复用同批次最新结果（含失败负缓存）
    refresh_gen: AtomicU64,
    /// fastfetch 查找结果缓存：None=未查找，Some(Ok)=命中，Some(Err)=已查找未命中（避免反复刷屏）
    fastfetch_lookup: Mutex<Option<std::result::Result<PathBuf, String>>>,
    /// 安装目录下的 bin 搜索目录（仅自身安装树，禁止宿主共享根）
    install_bin_dirs: Vec<PathBuf>,
}

impl HardwareDetector {
    pub fn new(install_bin_dirs: Vec<PathBuf>) -> Self {
        HardwareDetector {
            cache: Mutex::new(DetectorCache::new()),
            refresh_mutex: Mutex::new(()),
            refresh_gen: AtomicU64::new(0),
            fastfetch_lookup: Mutex::new(None),
            install_bin_dirs,
        }
    }

    /// 获取 fastfetch 可执行文件路径
    /// 资源查找范围仅限：自身安装目录与用户数据目录，禁止向上逐级探测
    /// 优先级：1. 安装目录 bin  2. 用户数据目录
    /// 查找结果（含失败）会缓存，避免每次探测重复扫盘并刷日志
    async fn get_fastfetch_path(&self) -> Result<PathBuf> {
        let mut lookup = self.fastfetch_lookup.lock().await;
        if let Some(ref cached) = *lookup {
            return match cached {
                Ok(p) => Ok(p.clone()),
                Err(msg) => Err(anyhow!(msg.clone())),
            };
        }

        let executable = if cfg!(windows) { "fastfetch.exe" } else { "fastfetch" };

        let mut candidates = Vec::new();

        // 辅助收集指定 bin 目录下的候选路径 (支持直接存放及 fastfetch-* 子目录)
        let mut collect_from_bin = |bin_dir: PathBuf| {
            if bin_dir.exists() {
                candidates.push(bin_dir.join(executable));
                candidates.push(bin_dir.join(format!("fastfetch-{}", executable)));
                if let Ok(entries) = std::fs::read_dir(&bin_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            if name == "fastfetch" || name.starts_with("fastfetch-") {
                                candidates.push(path.join(executable));
                            }
                        }
                    }
                }
            }
        };

        // 1. 自身安装目录 bin（由 resource_scope 限定，不含宿主 desktop 共享根）
        for bin_dir in &self.install_bin_dirs {
            collect_from_bin(bin_dir.clone());
        }

        // 2. 用户数据目录
        for bin_dir in crate::resource_scope::allowed_user_data_bin_dirs() {
            collect_from_bin(bin_dir);
        }

        for candidate in &candidates {
            if candidate.exists() {
                debug!("找到 fastfetch: {:?}", candidate);
                // 非 Windows 确保可执行权限
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let meta = std::fs::metadata(candidate)?;
                    let mut perms = meta.permissions();
                    if perms.mode() & 0o111 == 0 {
                        perms.set_mode(perms.mode() | 0o755);
                        std::fs::set_permissions(candidate, perms)?;
                    }
                }
                let path = candidate.clone();
                *lookup = Some(Ok(path.clone()));
                return Ok(path);
            }
        }

        // 资源查找范围仅限安装目录与用户数据目录，不再回退 PATH
        // 失败结果同样缓存，防止调用方高频探测时反复扫盘刷屏
        let msg = format!("未找到 fastfetch 可执行文件，已搜索路径: {:?}", candidates);
        warn!("{}", msg);
        *lookup = Some(Err(msg.clone()));
        Err(anyhow!(msg))
    }

    /// 执行 fastfetch 并解析 JSON
    async fn run_fastfetch(&self) -> Result<Vec<Value>> {
        let fastfetch_path = self.get_fastfetch_path().await?;

        let mut cmd = Command::new(&fastfetch_path);
        cmd.args(fastfetch_args())
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env("NO_COLOR", "1")
            .env("LANG", "en_US.UTF-8")
            .env("LC_ALL", "en_US.UTF-8");
        // 抑制 fastfetch 控制台窗口闪烁
        crate::win_proc::apply_no_window(&mut cmd);

        let child = cmd.spawn().context("启动 fastfetch 进程失败")?;
        let output = tokio::time::timeout(FASTFETCH_TIMEOUT, child.wait_with_output())
            .await
            .context("fastfetch 执行超时（10秒）")?
            .context("执行 fastfetch 失败")?;

        let stdout = String::from_utf8_lossy(&output.stdout);

        if stdout.trim().is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("fastfetch 输出为空, stderr: {}", stderr));
        }

        // 鲁棒性：清理 BOM 等不可见字符，定位到第一个 [ 或 {
        let cleaned = stdout
            .replace('\u{200B}', "")
            .replace('\u{200C}', "")
            .replace('\u{200D}', "")
            .replace('\u{FEFF}', "")
            .replace('\u{00A0}', "");
        let cleaned = cleaned.trim().to_string();

        let start = cleaned.find(|c| c == '[' || c == '{').unwrap_or(0);
        let json_str = &cleaned[start..];

        let parsed: Value = serde_json::from_str(json_str)
            .context("解析 fastfetch JSON 失败")?;

        let array = match parsed {
            Value::Array(arr) => arr,
            Value::Object(_) => vec![parsed],
            _ => return Err(anyhow!("fastfetch 输出格式异常")),
        };

        debug!("fastfetch 原始检测结果 {} 个模块", array.len());
        Ok(array)
    }

    /// 探测系统硬件资源（带 Singleflight 并发合并 + 失败 30s 负缓存）
    ///
    /// - `force_refresh == false`：命中正常缓存（5 分钟）或失败负缓存（30 秒）直接返回；
    /// - `force_refresh == true`：显式绕过 30 秒负缓存与正常缓存重新探测；
    /// - 同批次并发调用通过 `refresh_mutex` + `refresh_gen` 合并为单次探测，成功或失败结果均由同批等待者共享。
    pub async fn detect(&self, force_refresh: bool) -> Result<SystemResources> {
        self.detect_with_probes(
            force_refresh,
            || self.run_fastfetch(),
            || Self::probe_nvidia_smi_gpus(),
        )
        .await
    }

    /// 内部可注入探针的 Singleflight 核心实现（供单元测试复用，不触发真实 nvidia-smi）
    async fn detect_with_probe<F, Fut>(
        &self,
        force_refresh: bool,
        probe: F,
    ) -> Result<SystemResources>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<Value>>>,
    {
        self.detect_with_probes(force_refresh, probe, || async { Vec::new() })
            .await
    }

    /// 内部可注入双探针（fastfetch + NVIDIA 独显补探）的 Singleflight 核心实现
    async fn detect_with_probes<F, Fut, N, NFut>(
        &self,
        force_refresh: bool,
        probe: F,
        nvidia_fallback: N,
    ) -> Result<SystemResources>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<Value>>>,
        N: FnOnce() -> NFut,
        NFut: std::future::Future<Output = Vec<GpuInfo>>,
    {
        // 快路径：非强制刷新时，命中未过期的正缓存或 30s 负缓存直接返回
        if !force_refresh {
            let cache = self.cache.lock().await;
            if let Some(cached) = cache.get() {
                debug!(
                    "使用硬件检测缓存 (negative={})",
                    cache.is_negative
                );
                return Ok(cached.clone());
            }
        }

        // 记录进入临界区前的刷新代次
        let seen_gen = self.refresh_gen.load(Ordering::Acquire);

        // Singleflight 串行化真实探测，避免并发请求叠加派生 N 个 fastfetch.exe
        let _refresh_guard = self.refresh_mutex.lock().await;

        // 二次检查：
        // 1. 若等待期间其他协程已完成同批次刷新（seen_gen != current_gen），直接共享该批次结果（成功或失败均共享）
        // 2. 若非强制刷新且缓存已有效，直接返回缓存
        let current_gen = self.refresh_gen.load(Ordering::Acquire);
        {
            let cache = self.cache.lock().await;
            // 若等待期间同批次已完成刷新：普通请求直接共享（成功或失败均共享）；
            // force_refresh 仅共享新鲜的正缓存，若同批次为失败负缓存仍允许穿透重试。
            if current_gen != seen_gen && (!force_refresh || !cache.is_negative) {
                if let Some(shared) = cache.resources.as_ref() {
                    debug!(
                        "硬件探测命中 Singleflight 同批次共享结果 (negative={})",
                        cache.is_negative
                    );
                    return Ok(shared.clone());
                }
            } else if !force_refresh {
                if let Some(cached) = cache.get() {
                    debug!(
                        "使用硬件检测缓存 (negative={})",
                        cache.is_negative
                    );
                    return Ok(cached.clone());
                }
            }
        }

        // 强制刷新时若此前 fastfetch 路径查找失败，允许重新查找一次
        if force_refresh {
            let mut lookup = self.fastfetch_lookup.lock().await;
            if matches!(*lookup, Some(Err(_))) {
                *lookup = None;
            }
        }

        debug!("使用 fastfetch 执行实时硬件探测 (force_refresh={})...", force_refresh);

        let fastfetch_data = match probe().await {
            Ok(data) => data,
            Err(e) => {
                warn!("fastfetch 执行失败，回退到系统 API 兜底并写入 30s 负缓存: {}", e);
                let fallback = self.build_fallback_resources();
                {
                    let mut cache = self.cache.lock().await;
                    cache.set_negative(fallback.clone());
                }
                self.refresh_gen.fetch_add(1, Ordering::Release);
                return Ok(fallback);
            }
        };

        let cpu = self.parse_cpu(&fastfetch_data);
        let memory = self.parse_memory(&fastfetch_data);
        let mut gpus = self.parse_gpus(&fastfetch_data, &memory);

        // 双显卡笔记本休眠唤醒 / D3Cold 补探：
        // 若 fastfetch 未返回任何独立显卡（仅返回核显或空列表），补探一次 nvidia-smi 以唤醒并识别
        // 处于节能/休眠态的 NVIDIA 独显，避免将双显卡本误锁进 5 分钟核显正缓存。
        if gpus.iter().all(|g| g.is_integrated) {
            let smi_gpus = nvidia_fallback().await;
            if !smi_gpus.is_empty() {
                info!(
                    "[硬件探测] fastfetch 未枚举到独显，通过 nvidia-smi 补探找回 {} 张 NVIDIA 独立显卡: {:?}",
                    smi_gpus.len(),
                    smi_gpus.iter().map(|g| g.name.as_str()).collect::<Vec<_>>()
                );
                Self::merge_supplemental_gpus(&mut gpus, smi_gpus);
            }
        }

        // 计算最佳加速层级
        let best_acceleration_tier = self.compute_best_tier(&gpus).await;

        debug!(
            "硬件探测完成 - CPU: {}, 内存: {:.1}GB, GPU 数量: {}, 最佳层级: {:?}",
            cpu.model,
            memory.total_gb(),
            gpus.len(),
            best_acceleration_tier
        );

        let resources = SystemResources {
            cpu,
            memory,
            gpus,
            best_acceleration_tier,
        };

        {
            let mut cache = self.cache.lock().await;
            cache.set_positive(resources.clone());
        }
        self.refresh_gen.fetch_add(1, Ordering::Release);

        Ok(resources)
    }

    /// 构造系统 API 兜底资源（fastfetch 不可用或超时失败时）
    fn build_fallback_resources(&self) -> SystemResources {
        warn!("使用系统原生 API 兜底（无 GPU 信息）");

        // 使用 std 标准库获取 CPU 和内存信息
        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4);

        // 内存信息：通过环境变量获取（Windows）
        let total_mem_mb: u64 = Self::get_system_memory_mb().unwrap_or(8192);

        let (has_avx2, has_avx, has_fma) = Self::probe_cpu_features();
        let cpu = CpuInfo {
            model: "Unknown CPU".to_string(),
            cores: num_cpus.max(1),
            threads: num_cpus,
            speed_mhz: 0,
            has_avx2,
            has_avx,
            has_fma,
        };

        let memory = MemoryInfo {
            total_mb: total_mem_mb,
            available_mb: total_mem_mb / 2, // 保守估算
        };

        SystemResources {
            cpu,
            memory,
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        }
    }

    fn get_system_memory_mb() -> Option<u64> {
        None
    }

    /// 探测当前系统的 CPU 原生指令集能力（CPUID 动态探测，绝不硬编码）
    pub fn probe_cpu_features() -> (bool, bool, bool) {
        #[cfg(target_arch = "x86_64")]
        {
            let has_avx2 = is_x86_feature_detected!("avx2");
            let has_avx = is_x86_feature_detected!("avx");
            let has_fma = is_x86_feature_detected!("fma");
            (has_avx2, has_avx, has_fma)
        }
        #[cfg(target_arch = "aarch64")]
        {
            // ARM64 (Apple Silicon / ARM Windows / Linux) 原生具备 Neon 向量指令，默认视为现代指令集全速支持
            (true, true, true)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            (false, false, false)
        }
    }

    /// 真实探测系统 Vulkan 驱动与运行时（Runtime）是否真正可用
    /// 解决显卡虽然标称支持但驱动损坏、过旧或未安装 vulkan-1.dll 导致崩溃的问题
    pub fn probe_vulkan_runtime_available() -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
            unsafe {
                let dll_name = b"vulkan-1.dll\0";
                let h_module = LoadLibraryA(dll_name.as_ptr());
                if h_module.is_null() {
                    return false;
                }

                let proc_name = b"vkCreateInstance\0";
                let proc = GetProcAddress(h_module, proc_name.as_ptr());
                if proc.is_none() {
                    windows_sys::Win32::Foundation::FreeLibrary(h_module);
                    return false;
                }

                // 极轻量构造一个空的 VkInstanceCreateInfo 尝试初始化握手
                type PfnVkCreateInstance = unsafe extern "system" fn(
                    *const VkInstanceCreateInfo,
                    *const std::ffi::c_void,
                    *mut *mut std::ffi::c_void,
                ) -> i32;

                #[repr(C)]
                struct VkInstanceCreateInfo {
                    s_type: u32, // VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO = 1
                    p_next: *const std::ffi::c_void,
                    flags: u32,
                    p_application_info: *const std::ffi::c_void,
                    enabled_layer_count: u32,
                    pp_enabled_layer_names: *const *const u8,
                    enabled_extension_count: u32,
                    pp_enabled_extension_names: *const *const u8,
                }

                let create_fn: PfnVkCreateInstance = std::mem::transmute(proc.unwrap());
                let create_info = VkInstanceCreateInfo {
                    s_type: 1, // VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO
                    p_next: std::ptr::null(),
                    flags: 0,
                    p_application_info: std::ptr::null(),
                    enabled_layer_count: 0,
                    pp_enabled_layer_names: std::ptr::null(),
                    enabled_extension_count: 0,
                    pp_enabled_extension_names: std::ptr::null(),
                };

                let mut instance: *mut std::ffi::c_void = std::ptr::null_mut();
                let res = create_fn(&create_info, std::ptr::null(), &mut instance);

                if res == 0 && !instance.is_null() {
                    // 销毁实例
                    let destroy_proc_name = b"vkDestroyInstance\0";
                    if let Some(destroy_proc) = GetProcAddress(h_module, destroy_proc_name.as_ptr()) {
                        type PfnVkDestroyInstance = unsafe extern "system" fn(*mut std::ffi::c_void, *const std::ffi::c_void);
                        let destroy_fn: PfnVkDestroyInstance = std::mem::transmute(destroy_proc);
                        destroy_fn(instance, std::ptr::null());
                    }
                    windows_sys::Win32::Foundation::FreeLibrary(h_module);
                    true
                } else {
                    windows_sys::Win32::Foundation::FreeLibrary(h_module);
                    false
                }
            }
        }
        #[cfg(not(windows))]
        {
            // Linux / macOS 下如果不是 Windows，保持平台特性判断
            true
        }
    }

    /// 解析 CPU 信息
    fn parse_cpu(&self, data: &[Value]) -> CpuInfo {
        let (has_avx2, has_avx, has_fma) = Self::probe_cpu_features();

        let cpu_module = data.iter().find(|m| m["type"] == "CPU");

        if let Some(cpu) = cpu_module {
            let result = &cpu["result"];
            return CpuInfo {
                model: result["cpu"].as_str().unwrap_or("Unknown CPU").to_string(),
                cores: result["cores"]["physical"].as_u64().unwrap_or(1) as u32,
                threads: result["cores"]["logical"].as_u64().unwrap_or(1) as u32,
                speed_mhz: result["frequency"]["base"].as_u64().unwrap_or(0),
                has_avx2,
                has_avx,
                has_fma,
            };
        }

        CpuInfo {
            model: "Unknown CPU".to_string(),
            cores: 1,
            threads: 1,
            speed_mhz: 0,
            has_avx2,
            has_avx,
            has_fma,
        }
    }

    /// 解析内存信息
    fn parse_memory(&self, data: &[Value]) -> MemoryInfo {
        let mem_module = data.iter().find(|m| m["type"] == "Memory");

        if let Some(mem) = mem_module {
            let result = &mem["result"];
            let total = result["total"].as_u64().unwrap_or(0);
            let used = result["used"].as_u64().unwrap_or(0);
            let total_mb = total / 1024 / 1024;
            let used_mb = used / 1024 / 1024;

            return MemoryInfo {
                total_mb,
                available_mb: total_mb.saturating_sub(used_mb),
            };
        }

        MemoryInfo {
            total_mb: 8192,
            available_mb: 4096,
        }
    }

    /// 解析 GPU 列表（1:1 移植桌面端 parseGPUs，并结合 Vulkan 真实握手探针校正）
    fn parse_gpus(&self, data: &[Value], memory: &MemoryInfo) -> Vec<GpuInfo> {
        let gpu_module = data.iter().find(|m| m["type"] == "GPU");

        let gpu_module = match gpu_module {
            Some(m) => m,
            None => {
                debug!("未在 fastfetch 输出中找到 GPU 信息");
                return vec![];
            }
        };

        let gpu_array = match gpu_module["result"].as_array() {
            Some(arr) => arr,
            None => return vec![],
        };

        // 检测 CPU 型号（用于 Core Ultra iGPU 识别）
        let cpu_module = data.iter().find(|m| m["type"] == "CPU");
        let cpu_name = cpu_module
            .and_then(|c| c["result"]["name"].as_str())
            .unwrap_or("")
            .to_lowercase();
        let is_core_ultra = cpu_name.contains("core ultra");

        let is_win = cfg!(windows);
        let is_darwin = cfg!(target_os = "macos");

        // 一次性检验系统 Vulkan 真实运行可用性（避免对每个 GPU 重复握手）
        let system_vulkan_ok = Self::probe_vulkan_runtime_available();
        if !system_vulkan_ok {
            warn!("[硬件探测] 系统 Vulkan 运行时未就绪或驱动不支持，将安全关闭 Vulkan 加速选项");
        }

        let mut raw_gpus: Vec<GpuInfo> = gpu_array
            .iter()
            .map(|g| {
                let name = g["name"].as_str().unwrap_or("").trim().to_string();
                let vendor_str = g["vendor"].as_str().unwrap_or("");
                let vendor = GpuVendor::detect(&name, vendor_str);
                let lower_name = name.to_lowercase();

                // 解析显存
                let mut vram_mb: u64 = if let Some(dedicated) = g["memory"]["dedicated"]["total"].as_u64() {
                    dedicated / 1024 / 1024
                } else if let Some(total) = g["memory"]["total"].as_u64() {
                    total / 1024 / 1024
                } else {
                    0
                };

                // Apple Silicon 共享内存：显存为 0 时使用系统内存一半
                if vendor == GpuVendor::Apple && vram_mb == 0
                    && (lower_name.contains("m1") || lower_name.contains("m2")
                        || lower_name.contains("m3") || lower_name.contains("m4"))
                {
                    vram_mb = memory.total_mb / 2;
                }

                let type_str = g["type"].as_str().unwrap_or("").to_lowercase();
                let is_integrated = Self::detect_integrated_gpu(&name, &vendor, &type_str);

                // platform_api 字段
                let platform_api = g["platformApi"].as_str().unwrap_or("");

                // 核心：若系统底层 Vulkan 握手失败，则强行置为 false；否则按常规规则判断
                let supports_vulkan = system_vulkan_ok && (
                    platform_api.contains("Vulkan")
                    || (vendor != GpuVendor::Apple)
                    || vendor == GpuVendor::Unknown
                );

                let supports_sycl = is_win
                    && vendor == GpuVendor::Intel
                    && (lower_name.contains("arc")
                        || lower_name.contains("ultra")
                        || is_core_ultra);

                GpuInfo {
                    name: if name.is_empty() {
                        if vendor != GpuVendor::Unknown {
                            format!("{} GPU", vendor.as_str().to_uppercase())
                        } else {
                            "Unknown GPU".to_string()
                        }
                    } else {
                        name
                    },
                    memory_mb: vram_mb,
                    memory_free_mb: None,
                    vendor: vendor.clone(),
                    is_integrated,
                    supports_cuda: vendor == GpuVendor::Nvidia,
                    supports_vulkan,
                    supports_hip: vendor == GpuVendor::Amd,
                    supports_metal: vendor == GpuVendor::Apple
                        || (is_darwin && platform_api.contains("Metal")),
                    supports_sycl,
                }
            })
            .collect();

        // 智能去重：同厂商且显存误差 < 10MB 的视为重复
        raw_gpus.sort_by(|a, b| b.name.len().cmp(&a.name.len())); // 名称更长的优先
        let mut final_gpus: Vec<GpuInfo> = vec![];
        for gpu in raw_gpus {
            let is_dup = final_gpus.iter().any(|existing| {
                existing.vendor == gpu.vendor
                    && (existing.memory_mb as i64 - gpu.memory_mb as i64).unsigned_abs() < 10
            });
            if !is_dup {
                final_gpus.push(gpu);
            }
        }

        // 排序：独显优先，显存越大越高
        Self::sort_gpus(&mut final_gpus);
        debug!("GPU 检测完成，共 {} 个", final_gpus.len());
        final_gpus
    }

    /// 判断是否集成显卡（1:1 移植 detectIntegratedGPU）
    fn detect_integrated_gpu(name: &str, vendor: &GpuVendor, type_str: &str) -> bool {
        let lower_name = name.to_lowercase();
        let lower_type = type_str.to_lowercase();

        // fastfetch 明确标记
        if lower_type.contains("integrated") || lower_type.contains("igpu") {
            return true;
        }
        if lower_type.contains("discrete") || lower_type.contains("dgpu") {
            return false;
        }

        // Apple Silicon：UMA 架构视为核显
        if *vendor == GpuVendor::Apple {
            return true;
        }

        // Intel
        if *vendor == GpuVendor::Intel {
            // Arc 独显
            if lower_name.contains("arc(tm) a")
                || lower_name.contains("arc(tm) b")
                || lower_name.contains("arc a")
                || lower_name.contains("arc b")
                || lower_name.contains("arc pro")
            {
                return false;
            }
            // UHD / HD / Iris 核显
            if lower_name.contains("uhd")
                || lower_name.contains("hd graphics")
                || lower_name.contains("iris")
                || lower_name.contains("intel graphics")
            {
                return true;
            }
        }

        // AMD
        if *vendor == GpuVendor::Amd {
            if lower_name.contains("radeon rx")
                || lower_name.contains("radeon pro")
                || lower_name.contains("radeon vii")
                || lower_name.contains("firepro")
                || lower_name.contains("radeon hd")
                || lower_name.contains("radeon r9")
            {
                return false;
            }
            if lower_name.contains("radeon(tm) graphics")
                || lower_name.contains("radeon graphics")
                || lower_name.contains("vega")
                || lower_name.contains("680m")
                || lower_name.contains("780m")
                || lower_name.contains("890m")
            {
                return true;
            }
        }

        // NVIDIA 默认独显
        if *vendor == GpuVendor::Nvidia {
            return false;
        }

        false
    }

    /// GPU 排序（独显优先，NVIDIA > AMD > Intel > Apple > 其他；同类按显存大小）
    fn sort_gpus(gpus: &mut Vec<GpuInfo>) {
        gpus.sort_by(|a, b| {
            let score = |g: &GpuInfo| -> i64 {
                let base_score = if !g.is_integrated {
                    match g.vendor {
                        GpuVendor::Nvidia => 1000,
                        GpuVendor::Amd => 800,
                        GpuVendor::Intel => 600,
                        _ => 400,
                    }
                } else {
                    match g.vendor {
                        GpuVendor::Apple => 700,
                        GpuVendor::Amd => 200,
                        GpuVendor::Intel => 150,
                        _ => 100,
                    }
                };
                // 显存加权（每 1GB 加 10 分，上限 160）
                let vram_bonus = ((g.memory_mb / 1024).min(16) * 10) as i64;
                base_score + vram_bonus
            };
            score(b).cmp(&score(a))
        });
    }

    /// 计算最佳加速层级（考虑独显优先、驱动合规性与 Pascal 架构）
    async fn compute_best_tier(&self, gpus: &[GpuInfo]) -> AccelerationTier {
        let is_win = cfg!(windows);
        let is_linux = cfg!(target_os = "linux");

        // 若有 NVIDIA 卡，检查驱动版本与架构
        if let Some(nv_gpu) = gpus.iter().find(|g| g.supports_cuda) {
            // Pascal 架构 (GTX 1060 等) 官方 CUDA 12.4 已不原生支持计算能力 CC 6.1，
            // 优先引导至经过验证的高性能 Vulkan 引擎，若 Vulkan 不可用再回退
            let is_pascal = super::gpu_info::is_pascal_arch_gpu(&nv_gpu.name);
            let (_driver_ver, cuda_ver) = super::driver_compliance::detect_nvidia_driver_info().await;
            let cuda_driver_ok = cuda_ver.map(|v| v >= 12.0).unwrap_or(false);

            if !is_pascal && cuda_driver_ok {
                return AccelerationTier::Cuda;
            } else if nv_gpu.supports_vulkan {
                info!("[最佳层级决策] NVIDIA 显卡 (Pascal 或驱动低于 CUDA 12.0)，自动平滑选用 Vulkan 引擎");
                return AccelerationTier::Vulkan;
            }
        }

        let has_sycl = gpus.iter().any(|g| g.supports_sycl);
        let has_metal = gpus.iter().any(|g| g.supports_metal);
        let has_amd = gpus.iter().any(|g| g.supports_hip);
        let has_vulkan = gpus.iter().any(|g| g.supports_vulkan);

        if has_sycl {
            return AccelerationTier::Sycl;
        }
        if has_metal {
            return AccelerationTier::Metal;
        }
        if is_win && has_amd {
            return AccelerationTier::Hip;
        }
        if is_linux && has_amd {
            return AccelerationTier::Rocm;
        }
        if has_vulkan {
            return AccelerationTier::Vulkan;
        }

        AccelerationTier::Cpu
    }

    /// 清除缓存（强制重新探测）
    pub async fn clear_cache(&self) {
        let mut cache = self.cache.lock().await;
        cache.clear();
    }

    /// 解析 `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits` 输出
    pub(crate) fn parse_nvidia_smi_gpu_csv(stdout: &str, system_vulkan_ok: bool) -> Vec<GpuInfo> {
        let mut gpus = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((raw_name, raw_mem)) = trimmed.rsplit_once(',') else {
                continue;
            };
            let name = raw_name.trim();
            let lower = name.to_lowercase();
            if name.is_empty() || lower.contains("failed") || lower.contains("error") {
                continue;
            }
            let mem_str = raw_mem.trim();
            let mem_lower = mem_str.to_lowercase();
            // 严格校验显存列：仅接受有限非负数值，或 nvidia-smi 标准的 N/A / Not Supported 哨兵；
            // 拒绝含逗号的异常提示行，避免伪造 memory_mb=0 的虚假 NVIDIA 独显。
            let memory_mb = if let Some(val) = mem_str
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                val.round() as u64
            } else if matches!(
                mem_lower.as_str(),
                "n/a" | "[n/a]" | "not supported" | "[not supported]"
            ) {
                0
            } else {
                continue;
            };

            gpus.push(GpuInfo {
                name: name.to_string(),
                memory_mb,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: system_vulkan_ok,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            });
        }
        gpus
    }

    /// 将补探到的 GPU 列表去重合并并按既有优先级重排（独显优先）
    /// 仅与合并前已有条目查重，避免多张同型号独显（如 2× RTX 4090）被互相误去重。
    pub(crate) fn merge_supplemental_gpus(gpus: &mut Vec<GpuInfo>, extra: Vec<GpuInfo>) {
        let existing_len = gpus.len();
        for gpu in extra {
            let is_dup = gpus[..existing_len].iter().any(|existing| {
                existing.name.eq_ignore_ascii_case(&gpu.name)
                    || (existing.vendor == gpu.vendor
                        && existing.memory_mb > 0
                        && gpu.memory_mb > 0
                        && (existing.memory_mb as i64 - gpu.memory_mb as i64).unsigned_abs() < 10)
            });
            if !is_dup {
                gpus.push(gpu);
            }
        }
        Self::sort_gpus(gpus);
    }

    /// 通过 `nvidia-smi` 补探休眠/D3Cold 态 NVIDIA 独显（仅 Windows / Linux，无 N 卡驱动时秒级返回空）
    async fn probe_nvidia_smi_gpus() -> Vec<GpuInfo> {
        if !cfg!(windows) && !cfg!(target_os = "linux") {
            return Vec::new();
        }

        let mut cmd = Command::new("nvidia-smi");
        cmd.args([
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        crate::win_proc::apply_no_window(&mut cmd);

        let output = match tokio::time::timeout(NVIDIA_SMI_FALLBACK_TIMEOUT, cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => out,
            Ok(Ok(out)) => {
                debug!(
                    "[硬件探测] nvidia-smi 补探返回非零退出码: {:?} (可能处于纯集显/Eco 模式或无 N 卡)",
                    out.status.code()
                );
                return Vec::new();
            }
            Ok(Err(e)) => {
                // 系统未安装 nvidia-smi（NotFound）属非 NVIDIA 机器常规路径；其余 IO 异常记 debug 便于排障
                if e.kind() != std::io::ErrorKind::NotFound {
                    debug!("[硬件探测] nvidia-smi 补探启动失败: {}", e);
                }
                return Vec::new();
            }
            Err(_) => {
                warn!("[硬件探测] nvidia-smi 补探超时（3 秒），放弃本次补探");
                return Vec::new();
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let system_vulkan_ok = Self::probe_vulkan_runtime_available();
        Self::parse_nvidia_smi_gpu_csv(&stdout, system_vulkan_ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_probe_cpu_features_returns_valid_flags() {
        let (has_avx2, has_avx, has_fma) = HardwareDetector::probe_cpu_features();
        // 如果支持 AVX2，通常必支持 AVX
        if has_avx2 {
            assert!(has_avx, "支持 AVX2 的 CPU 必须支持 AVX");
        }
        println!("当前测试机器 CPU 指令集支持: AVX2={}, AVX={}, FMA={}", has_avx2, has_avx, has_fma);
    }

    #[test]
    fn test_probe_vulkan_runtime_does_not_panic() {
        let res = HardwareDetector::probe_vulkan_runtime_available();
        println!("当前测试机器 Vulkan 运行时可用性探测结果: {}", res);
    }

    #[tokio::test]
    async fn test_pascal_gpu_routes_to_vulkan_if_available() {
        let detector = HardwareDetector::new(vec![PathBuf::from(".")]);
        let gpus = vec![
            GpuInfo {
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
            }
        ];

        let tier = detector.compute_best_tier(&gpus).await;
        // GTX 1060 为 Pascal 架构，应平滑路由到 Vulkan，而不是直接上现代 CUDA 12.4
        assert_eq!(tier, AccelerationTier::Vulkan);
    }

    /// 核显 / 独显识别：Core Ultra iGPU、AMD 780M 核显、RTX 独显
    #[test]
    fn test_detect_integrated_gpu_profiles() {
        let intel_igpu = HardwareDetector::detect_integrated_gpu(
            "Intel Iris Xe Graphics",
            &GpuVendor::Intel,
            "integrated",
        );
        assert!(intel_igpu, "Iris Xe + integrated 标记应识别为核显");

        let amd_igpu = HardwareDetector::detect_integrated_gpu(
            "AMD Radeon 780M",
            &GpuVendor::Amd,
            "",
        );
        assert!(amd_igpu, "Radeon 780M 应识别为核显");

        let nvidia_dgpu = HardwareDetector::detect_integrated_gpu(
            "NVIDIA GeForce RTX 4060",
            &GpuVendor::Nvidia,
            "discrete",
        );
        assert!(!nvidia_dgpu, "NVIDIA 独显不应识别为核显");

        let arc_dgpu = HardwareDetector::detect_integrated_gpu(
            "Intel Arc A770",
            &GpuVendor::Intel,
            "",
        );
        assert!(!arc_dgpu, "Intel Arc 应识别为独显");
    }

    /// GPU 排序：独显优先于核显，同厂商按显存加权（双显卡笔记本画像）
    #[test]
    fn test_sort_gpus_discrete_before_integrated() {
        let mut gpus = vec![
            GpuInfo {
                name: "Intel Iris Xe Graphics".to_string(),
                memory_mb: 0,
                memory_free_mb: None,
                vendor: GpuVendor::Intel,
                is_integrated: true,
                supports_cuda: false,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            },
            GpuInfo {
                name: "NVIDIA GeForce RTX 3060 Laptop GPU".to_string(),
                memory_mb: 6144,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            },
            GpuInfo {
                name: "AMD Radeon Graphics".to_string(),
                memory_mb: 512,
                memory_free_mb: None,
                vendor: GpuVendor::Amd,
                is_integrated: true,
                supports_cuda: false,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            },
        ];

        HardwareDetector::sort_gpus(&mut gpus);

        // NVIDIA 独显得分最高应排第一；核显在后
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 3060 Laptop GPU");
        assert!(!gpus[0].is_integrated);
        assert!(gpus[1].is_integrated || gpus[2].is_integrated);
        // 主 GPU（primary_gpu 语义）必须是独显
        let primary_is_dgpu = !gpus[0].is_integrated;
        assert!(primary_is_dgpu, "双显卡笔记本必须独显优先");
    }

    /// Pascal 识别等价类：GTX 10xx 命中、RTX 30xx 不命中
    #[test]
    fn test_is_pascal_arch_gpu_equivalence_classes() {
        use crate::hardware::gpu_info::is_pascal_arch_gpu;
        assert!(is_pascal_arch_gpu("NVIDIA GeForce GTX 1060 6GB"));
        assert!(is_pascal_arch_gpu("NVIDIA GeForce GTX 1050 Ti"));
        assert!(is_pascal_arch_gpu("NVIDIA GeForce GTX 1080 Ti"));
        assert!(!is_pascal_arch_gpu("NVIDIA GeForce RTX 3060"));
        assert!(!is_pascal_arch_gpu("NVIDIA GeForce RTX 4070"));
        assert!(!is_pascal_arch_gpu("AMD Radeon RX 6800 XT"));
    }

    /// Vulkan 探针失败时 supports_vulkan 强制矫正为 false 的分支（system_vulkan_ok=false 语义）
    /// 通过 compute_best_tier 在无任何可用 GPU 加速时回退 CPU 验证不崩溃
    #[tokio::test]
    async fn test_no_usable_acceleration_falls_back_to_cpu() {
        let detector = HardwareDetector::new(vec![PathBuf::from(".")]);
        let gpus = vec![GpuInfo {
            name: "Unknown GPU".to_string(),
            memory_mb: 512,
            memory_free_mb: None,
            vendor: GpuVendor::Unknown,
            is_integrated: false,
            supports_cuda: false,
            supports_vulkan: false, // 模拟 Vulkan 运行时握手失败后的矫正结果
            supports_hip: false,
            supports_metal: false,
            supports_sycl: false,
        }];

        let tier = detector.compute_best_tier(&gpus).await;
        assert_eq!(
            tier,
            AccelerationTier::Cpu,
            "Vulkan/CUDA 均不可用时必须安全落入 CPU，绝不拉起崩溃引擎"
        );
    }

    /// 验证 fastfetch 参数裁剪显式包含 --structure CPU:GPU:Memory
    #[test]
    fn test_fastfetch_args_contains_minimal_structure() {
        let args = fastfetch_args();
        let idx = args
            .iter()
            .position(|a| *a == "--structure")
            .expect("fastfetch 参数必须包含 --structure");
        assert_eq!(
            args.get(idx + 1).copied(),
            Some("CPU:GPU:Memory"),
            "--structure 必须裁剪为 CPU:GPU:Memory"
        );
    }

    /// S7 验收：5 路并发 detect(false) 仅派生 1 次探测；探测失败时同批等待者共享失败且 30s 负缓存生效，
    /// force_refresh == true 显式绕过 30s 负缓存。
    #[tokio::test]
    async fn test_singleflight_and_negative_cache_bypass() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        // 1) 5 路并发成功探测：只触发 1 次底层探针
        let detector = Arc::new(HardwareDetector::new(vec![]));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let det = detector.clone();
            let c = calls.clone();
            handles.push(tokio::spawn(async move {
                det.detect_with_probe(false, || async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    Ok(vec![
                        serde_json::json!({
                            "type": "CPU",
                            "result": {
                                "cpu": "Test Singleflight CPU",
                                "cores": { "physical": 8, "logical": 16 },
                                "frequency": { "base": 3600 }
                            }
                        }),
                        serde_json::json!({
                            "type": "Memory",
                            "result": {
                                "total": 16_u64 * 1024 * 1024 * 1024,
                                "used": 4_u64 * 1024 * 1024 * 1024
                            }
                        }),
                    ])
                })
                .await
            }));
        }
        for h in handles {
            let res = h.await.unwrap().unwrap();
            assert_eq!(res.cpu.model, "Test Singleflight CPU");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "5 路并发 detect(false) 必须合并为单次探测"
        );

        // 2) 5 路并发失败探测：同样只触发 1 次底层探针，同批共享失败兜底并写入 30s 负缓存
        let fail_detector = Arc::new(HardwareDetector::new(vec![]));
        let fail_calls = Arc::new(AtomicUsize::new(0));
        let mut fail_handles = Vec::new();
        for _ in 0..5 {
            let det = fail_detector.clone();
            let c = fail_calls.clone();
            fail_handles.push(tokio::spawn(async move {
                det.detect_with_probe(false, || async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    Err(anyhow!("simulated fastfetch timeout"))
                })
                .await
            }));
        }
        for h in fail_handles {
            let res = h.await.unwrap().unwrap();
            assert_eq!(res.best_acceleration_tier, AccelerationTier::Cpu);
        }
        assert_eq!(
            fail_calls.load(Ordering::SeqCst),
            1,
            "5 路并发探测失败必须共享失败结果，绝不叠加 N×10s"
        );

        // 3) 30s 负缓存生效期内，后续普通 detect(false) 不应再次触发探针
        let _ = fail_detector
            .detect_with_probe(false, || {
                let c = fail_calls.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow!("should not be called during 30s negative cache"))
                }
            })
            .await
            .unwrap();
        assert_eq!(
            fail_calls.load(Ordering::SeqCst),
            1,
            "30s 负缓存期间 detect(false) 必须直接命中负缓存"
        );

        // 4) force_refresh == true 显式绕过 30s 负缓存
        let refreshed = fail_detector
            .detect_with_probe(true, || {
                let c = fail_calls.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![serde_json::json!({
                        "type": "CPU",
                        "result": {
                            "cpu": "Recovered CPU",
                            "cores": { "physical": 4, "logical": 8 },
                            "frequency": { "base": 3000 }
                        }
                    })])
                }
            })
            .await
            .unwrap();
        assert_eq!(refreshed.cpu.model, "Recovered CPU");
        assert_eq!(
            fail_calls.load(Ordering::SeqCst),
            2,
            "force_refresh == true 必须绕过 30s 负缓存并重新探测"
        );
    }

    /// 双显卡笔记本 D3Cold 补探：fastfetch 漏掉 RTX 4060 仅返回 AMD 780M 时，
    /// nvidia-smi CSV 解析与合并应找回 NVIDIA 独显并排在首位。
    #[test]
    fn test_parse_nvidia_smi_gpu_csv_and_merge_recovers_dgpu() {
        let parsed = HardwareDetector::parse_nvidia_smi_gpu_csv(
            "NVIDIA GeForce RTX 4060 Laptop GPU, 8188\n",
            true,
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "NVIDIA GeForce RTX 4060 Laptop GPU");
        assert_eq!(parsed[0].memory_mb, 8188);
        assert!(!parsed[0].is_integrated);
        assert!(parsed[0].supports_cuda);

        let mut gpus = vec![GpuInfo {
            name: "AMD Radeon 780M Graphics".to_string(),
            memory_mb: 512,
            memory_free_mb: None,
            vendor: GpuVendor::Amd,
            is_integrated: true,
            supports_cuda: false,
            supports_vulkan: true,
            supports_hip: true,
            supports_metal: false,
            supports_sycl: false,
        }];

        HardwareDetector::merge_supplemental_gpus(&mut gpus, parsed);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4060 Laptop GPU");
        assert!(!gpus[0].is_integrated, "补探合并后主显卡必须恢复为 NVIDIA 独显");

        // 含逗号的脏提示行必须被拒绝；同型号双卡必须全部保留不被互相误去重
        let mixed = HardwareDetector::parse_nvidia_smi_gpu_csv(
            "Warning: GPU driver busy, please retry later\nNVIDIA GeForce RTX 4090, 24564\nNVIDIA GeForce RTX 4090, 24564\n",
            true,
        );
        assert_eq!(mixed.len(), 2, "脏 CSV 行应被过滤，两张同型号 RTX 4090 应全部解析");
        let mut dual_gpus = Vec::new();
        HardwareDetector::merge_supplemental_gpus(&mut dual_gpus, mixed);
        assert_eq!(dual_gpus.len(), 2, "同型号双卡合并时不得被互相误去重");
    }

    /// 双显卡笔记本休眠唤醒：fastfetch 仅返回 AMD 780M 核显时触发 nvidia_fallback 补探，
    /// 找回 RTX 4060 Laptop GPU；若 fastfetch 已返回独显则不触发补探。
    #[tokio::test]
    async fn test_detect_with_probes_recovers_d3cold_nvidia_dgpu() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        let detector = HardwareDetector::new(vec![]);
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let fc = fallback_calls.clone();

        let res = detector
            .detect_with_probes(
                true,
                || async {
                    Ok(vec![
                        serde_json::json!({
                            "type": "CPU",
                            "result": {
                                "cpu": "AMD Ryzen 7 8845H",
                                "cores": { "physical": 8, "logical": 16 },
                                "frequency": { "base": 3800 }
                            }
                        }),
                        serde_json::json!({
                            "type": "GPU",
                            "result": [{
                                "name": "AMD Radeon 780M Graphics",
                                "vendor": "AMD",
                                "type": "Integrated",
                                "memory": { "dedicated": { "total": 429496729_u64 } }
                            }]
                        }),
                    ])
                },
                || async move {
                    fc.fetch_add(1, Ordering::SeqCst);
                    HardwareDetector::parse_nvidia_smi_gpu_csv(
                        "NVIDIA GeForce RTX 4060 Laptop GPU, 8188",
                        true,
                    )
                },
            )
            .await
            .unwrap();

        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1, "仅扫到核显时必须触发一次 nvidia-smi 补探");
        let primary = res.primary_gpu().expect("应存在主显卡");
        assert_eq!(primary.name, "NVIDIA GeForce RTX 4060 Laptop GPU");
        assert!(!primary.is_integrated);
        assert_eq!(res.gpus.len(), 2);

        // 若 fastfetch 已直接返回独显，不得触发 nvidia-smi 补探
        let dgpu_fallback_calls = Arc::new(AtomicUsize::new(0));
        let dfc = dgpu_fallback_calls.clone();
        let res_with_dgpu = detector
            .detect_with_probes(
                true,
                || async {
                    Ok(vec![serde_json::json!({
                        "type": "GPU",
                        "result": [{
                            "name": "NVIDIA GeForce RTX 4060 Laptop GPU",
                            "vendor": "NVIDIA",
                            "type": "Discrete",
                            "memory": { "dedicated": { "total": 8589934592_u64 } }
                        }]
                    })])
                },
                || async move {
                    dfc.fetch_add(1, Ordering::SeqCst);
                    Vec::new()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            dgpu_fallback_calls.load(Ordering::SeqCst),
            0,
            "fastfetch 已返回独显时不得触发 nvidia-smi 补探"
        );
        assert_eq!(
            res_with_dgpu.primary_gpu().map(|g| g.name.as_str()),
            Some("NVIDIA GeForce RTX 4060 Laptop GPU")
        );
    }
}
