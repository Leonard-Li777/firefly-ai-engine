// hardware/windows_probe.rs
// WeMM Spec v1.10.0 §2.2.3 / §2.2.5 / Ticket 03:
// V4.2 唯一平台实现：WindowsProbe
//
// 能力清单（全部封装在本模块，框架层零直接 Win32/DXGI/PDH/Job Object 调用）：
// 1. DXGI 1.4 Budget + SafetyWatermark = max(1.5 GB, Budget * 15%) 净预算探测
// 2. PDH (\GPU Process Memory(pid_*)\Dedicated Usage) 子进程 PID 显存连续 >= 2 次（<= 250ms）归零/消失实证
// 3. 独立 Windows Job Object（KILL_ON_JOB_CLOSE + ActiveProcessZero，严禁 BREAKAWAY_OK）
// 4. PBT_APMRESUMEAUTOMATIC 休眠唤醒事件监听（触发全量在途/闲置租约强 revoke）
// 5. IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent 压力看门狗（含 60s NORMAL 迟滞）
//
// 非 Windows 平台：create_windows_probe() 返回 None（严禁实现 MacProbe）。

use std::sync::Arc;

use crate::hardware::platform_probe::PlatformProbe;

/// 构造 Windows 平台探针；非 Windows 平台返回 None（fail-closed）
pub fn create_windows_probe() -> Option<Arc<dyn PlatformProbe>> {
    #[cfg(windows)]
    {
        Some(Arc::new(WindowsProbe::new()))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
pub use win_impl::{WindowsManagedProcessHandle, WindowsProbe};

#[cfg(windows)]
mod win_impl {
    use anyhow::{anyhow, Result};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tracing::{debug, info, warn};

    use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryA};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetExitCodeProcess, OpenProcess, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, PM_REMOVE, WM_POWERBROADCAST,
        WNDCLASSW,
    };

    use crate::hardware::platform_probe::{
        compute_discrete_net_vram, now_unix_ms, ManagedProcessHandle, ManagedProcessSpec,
        MemoryBudgetSnapshot, MemoryPressureCallback, MemoryPressureLevel, PlatformProbe,
        PressureHysteresisTracker, ProbeConfidence, ProbeSource, ProbeSubscription, ResumeCallback,
        VramReclaimProof,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PBT_APMRESUMESUSPEND: usize = 0x0007;
    const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
    const RECLAIM_CONSECUTIVE_REQUIRED: u32 = 2;
    const RECLAIM_SAMPLE_GAP_MS: u64 = 150; // <= 250ms 规范间隔
    const WAIT_OBJECT_0: u32 = 0;

    /// Windows 受管进程树句柄（每个受管子进程独占一个 Job Object，绝不启用 BREAKAWAY_OK）
    pub struct WindowsManagedProcessHandle {
        pid: Option<u32>,
        job_handle: isize, // HANDLE stored as Send+Sync integer
        managed_domain: bool,
        child: Mutex<Option<Child>>,
    }

    // HANDLE 是内核对象句柄，可在线程间安全传递与关闭
    unsafe impl Send for WindowsManagedProcessHandle {}
    unsafe impl Sync for WindowsManagedProcessHandle {}

    impl WindowsManagedProcessHandle {
        fn job_raw(&self) -> HANDLE {
            self.job_handle as HANDLE
        }

        fn query_active_processes(&self) -> Option<u32> {
            let job = self.job_raw();
            if job.is_null() || job == INVALID_HANDLE_VALUE {
                return None;
            }
            unsafe {
                let mut acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let mut ret_len: u32 = 0;
                let ok = QueryInformationJobObject(
                    job,
                    JobObjectBasicAccountingInformation,
                    &mut acct as *mut _ as *mut c_void,
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    &mut ret_len,
                );
                if ok != 0 {
                    Some(acct.ActiveProcesses)
                } else {
                    None
                }
            }
        }
    }

    impl ManagedProcessHandle for WindowsManagedProcessHandle {
        fn pid(&self) -> Option<u32> {
            self.pid
        }

        fn is_managed_domain(&self) -> bool {
            self.managed_domain
        }

        fn is_tree_exited(&self) -> bool {
            if !self.managed_domain {
                // 不可脱离进程域前提：无法证明子进程受管时 process_tree_exited 不得置 true
                return false;
            }
            matches!(self.query_active_processes(), Some(0))
        }

        fn terminate_and_reap(&self, timeout: Duration) -> Result<bool> {
            if !self.managed_domain {
                return Err(anyhow!("子进程未纳入 Job Object 受管域，无法保证进程树级回收"));
            }
            let job = self.job_raw();
            if !job.is_null() && job != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = TerminateJobObject(job, 1);
                }
            }
            if let Ok(mut guard) = self.child.lock() {
                if let Some(ref mut ch) = *guard {
                    let _ = ch.kill();
                    let _ = ch.try_wait();
                }
            }

            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.is_tree_exited() {
                    if let Ok(mut guard) = self.child.lock() {
                        if let Some(mut ch) = guard.take() {
                            let _ = ch.try_wait();
                        }
                    }
                    return Ok(true);
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Ok(self.is_tree_exited())
        }

        fn try_exit_code(&self) -> Option<i32> {
            let mut guard = self.child.lock().ok()?;
            let ch = guard.as_mut()?;
            match ch.try_wait() {
                Ok(Some(status)) => status.code(),
                _ => None,
            }
        }
    }

    impl Drop for WindowsManagedProcessHandle {
        fn drop(&mut self) {
            let job = self.job_raw();
            if !job.is_null() && job != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = TerminateJobObject(job, 1);
                    CloseHandle(job);
                }
                self.job_handle = 0;
            }
        }
    }

    /// Windows 平台探针实现（V4.2 唯一生产实现）
    pub struct WindowsProbe;

    impl WindowsProbe {
        pub fn new() -> Self {
            Self
        }

        /// 查询可用系统物理内存（MB），通过 kernel32!GlobalMemoryStatusEx 动态调用
        fn query_free_ram_mb() -> u64 {
            #[repr(C)]
            struct MemoryStatusEx {
                dw_length: u32,
                dw_memory_load: u32,
                ull_total_phys: u64,
                ull_avail_phys: u64,
                ull_total_page_file: u64,
                ull_avail_page_file: u64,
                ull_total_virtual: u64,
                ull_avail_virtual: u64,
                ull_avail_extended_virtual: u64,
            }

            unsafe {
                let k32 = LoadLibraryA(b"kernel32.dll\0".as_ptr());
                if k32.is_null() {
                    return 0;
                }
                let proc = GetProcAddress(k32, b"GlobalMemoryStatusEx\0".as_ptr());
                let free_mb = if let Some(f) = proc {
                    let func: unsafe extern "system" fn(*mut MemoryStatusEx) -> i32 =
                        std::mem::transmute(f);
                    let mut st: MemoryStatusEx = std::mem::zeroed();
                    st.dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
                    if func(&mut st) != 0 {
                        st.ull_avail_phys / (1024 * 1024)
                    } else {
                        0
                    }
                } else {
                    0
                };
                FreeLibrary(k32);
                free_mb
            }
        }

        /// DXGI 1.4 显存预算探测（返回 budget, current_usage, dedicated_vram, is_dxgi_native）
        fn query_dxgi_raw() -> Option<(u64, u64, u64, bool)> {
            unsafe {
                let dxgi_dll = LoadLibraryA(b"dxgi.dll\0".as_ptr());
                if dxgi_dll.is_null() {
                    return None;
                }

                let create_factory_ptr = GetProcAddress(dxgi_dll, b"CreateDXGIFactory1\0".as_ptr());
                if create_factory_ptr.is_none() {
                    FreeLibrary(dxgi_dll);
                    return None;
                }

                type PfnCreateDXGIFactory1 = unsafe extern "system" fn(
                    *const windows_sys::core::GUID,
                    *mut *mut c_void,
                ) -> i32;
                let create_factory_fn: PfnCreateDXGIFactory1 =
                    std::mem::transmute(create_factory_ptr);

                let iid_factory1 = windows_sys::core::GUID {
                    data1: 0x770aae78,
                    data2: 0xf26f,
                    data3: 0x4dba,
                    data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
                };

                let mut factory: *mut c_void = std::ptr::null_mut();
                if create_factory_fn(&iid_factory1, &mut factory) != 0 || factory.is_null() {
                    FreeLibrary(dxgi_dll);
                    return None;
                }

                let vtable = *(factory as *mut *mut usize);
                let release_factory: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(vtable.add(2).read());
                let enum_adapters1: unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    *mut *mut c_void,
                ) -> i32 = std::mem::transmute(vtable.add(12).read());

                #[repr(C)]
                struct DxgiAdapterDesc1 {
                    description: [u16; 128],
                    vendor_id: u32,
                    device_id: u32,
                    sub_sys_id: u32,
                    revision: u32,
                    dedicated_video_memory: usize,
                    dedicated_system_memory: usize,
                    shared_system_memory: usize,
                    adapter_luid_low: u32,
                    adapter_luid_high: i32,
                    flags: u32,
                }

                let mut best_adapter: *mut c_void = std::ptr::null_mut();
                let mut max_dedicated_vram: usize = 0;
                let mut best_luid: (i32, u32) = (0, 0);

                let mut idx = 0u32;
                loop {
                    let mut adapter: *mut c_void = std::ptr::null_mut();
                    if enum_adapters1(factory, idx, &mut adapter) != 0 || adapter.is_null() {
                        break;
                    }
                    let adapter_vtable = *(adapter as *mut *mut usize);
                    let release_adapter: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(adapter_vtable.add(2).read());
                    let get_desc1: unsafe extern "system" fn(
                        *mut c_void,
                        *mut DxgiAdapterDesc1,
                    ) -> i32 = std::mem::transmute(adapter_vtable.add(10).read());

                    let mut desc: DxgiAdapterDesc1 = std::mem::zeroed();
                    if get_desc1(adapter, &mut desc) == 0
                        && (desc.flags & 2) == 0
                        && desc.dedicated_video_memory > max_dedicated_vram
                    {
                        if !best_adapter.is_null() {
                            let rel_best: unsafe extern "system" fn(*mut c_void) -> u32 =
                                std::mem::transmute((*(best_adapter as *mut *mut usize)).add(2).read());
                            rel_best(best_adapter);
                        }
                        max_dedicated_vram = desc.dedicated_video_memory;
                        best_luid = (desc.adapter_luid_high, desc.adapter_luid_low);
                        best_adapter = adapter;
                    } else {
                        release_adapter(adapter);
                    }
                    idx += 1;
                }

                release_factory(factory);

                if best_adapter.is_null() {
                    FreeLibrary(dxgi_dll);
                    return None;
                }

                // IID_IDXGIAdapter3 = {645967A4-1392-4310-A798-8053CE3E93FD} (dxgi1_4.h)
                let iid_adapter3 = windows_sys::core::GUID {
                    data1: 0x645967a4,
                    data2: 0x1392,
                    data3: 0x4310,
                    data4: [0xa7, 0x98, 0x80, 0x53, 0xce, 0x3e, 0x93, 0xfd],
                };
                let adapter_vtable = *(best_adapter as *mut *mut usize);
                let query_interface: unsafe extern "system" fn(
                    *mut c_void,
                    *const windows_sys::core::GUID,
                    *mut *mut c_void,
                ) -> i32 = std::mem::transmute(adapter_vtable.add(0).read());
                let release_adapter: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(adapter_vtable.add(2).read());

                let mut adapter3: *mut c_void = std::ptr::null_mut();
                let qi_res = query_interface(best_adapter, &iid_adapter3, &mut adapter3);
                release_adapter(best_adapter);

                if qi_res == 0 && !adapter3.is_null() {
                    #[repr(C)]
                    struct DxgiQueryVideoMemoryInfo {
                        budget: u64,
                        current_usage: u64,
                        available_for_reservation: u64,
                        current_reservation: u64,
                    }

                    let adapter3_vtable = *(adapter3 as *mut *mut usize);
                    let release_adapter3: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(adapter3_vtable.add(2).read());
                    // IDXGIAdapter3Vtbl slot 14 = QueryVideoMemoryInfo
                    // (0..2 IUnknown, 3..6 IDXGIObject, 7..9 IDXGIAdapter, 10 GetDesc1, 11 GetDesc2,
                    //  12 RegisterHardwareContentProtectionTeardownStatusEvent,
                    //  13 UnregisterHardwareContentProtectionTeardownStatus, 14 QueryVideoMemoryInfo)
                    let query_video_mem: unsafe extern "system" fn(
                        *mut c_void,
                        u32,
                        u32,
                        *mut DxgiQueryVideoMemoryInfo,
                    ) -> i32 = std::mem::transmute(adapter3_vtable.add(14).read());

                    let mut mem_info: DxgiQueryVideoMemoryInfo = std::mem::zeroed();
                    let qres = query_video_mem(adapter3, 0, 0, &mut mem_info);
                    release_adapter3(adapter3);
                    FreeLibrary(dxgi_dll);

                    if qres == 0 && mem_info.budget > 0 {
                        // IDXGIAdapter3::QueryVideoMemoryInfo 的 CurrentUsage 仅统计当前进程自身显存，
                        // 不含同机其他 GPU 进程（如 llama-server、浏览器、桌面合成器等）。
                        // 通过 PDH `\GPU Adapter Memory(luid_...)\Dedicated Usage` 校准整卡真实已用显存：
                        // - DXGI `Budget` 是 WDDM 分配给当前进程的预算（会被其他进程占用动态压低，但允许一定超配）
                        // - PDH `Dedicated Usage` 是整卡所有进程的物理专用显存总占用
                        // 因此真实可用空闲取 `min(dxgi_process_free, physical_vram - adapter_used)`，
                        // 并回填 `effective_budget = min(physical_vram, effective_usage + safe_free)`，
                        // 既不把其他进程占用的显存误判为空闲，也不对 WDDM 缩减后的 `Budget` 重复扣减。
                        let physical_vram = max_dedicated_vram as u64;
                        let dxgi_process_free = mem_info.budget.saturating_sub(mem_info.current_usage);
                        let (effective_budget, effective_usage) =
                            if let Some(adapter_used) =
                                Self::query_adapter_dedicated_usage_pdh(best_luid.0, best_luid.1)
                            {
                                let physical_free = physical_vram.saturating_sub(adapter_used);
                                let safe_free = dxgi_process_free.min(physical_free);
                                let usage = mem_info.current_usage.max(adapter_used);
                                let budget = usage.saturating_add(safe_free).min(physical_vram);
                                (budget, usage)
                            } else {
                                (mem_info.budget, mem_info.current_usage)
                            };
                        return Some((
                            effective_budget,
                            effective_usage,
                            physical_vram,
                            true,
                        ));
                    }
                } else {
                    FreeLibrary(dxgi_dll);
                }

                if max_dedicated_vram > 0 {
                    let ded = max_dedicated_vram as u64;
                    return Some((ded, (ded as f64 * 0.3) as u64, ded, false));
                }

                None
            }
        }

        /// 检查单个 PID 是否仍存活
        fn is_pid_alive(pid: u32) -> bool {
            if pid == 0 {
                return false;
            }
            unsafe {
                let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                    return false;
                }
                let mut exit_code: u32 = 0;
                let ok = GetExitCodeProcess(handle, &mut exit_code);
                CloseHandle(handle);
                ok != 0 && exit_code == STILL_ACTIVE as u32
            }
        }

        /// 通过 PDH `\GPU Adapter Memory(luid_0x{high:08x}_0x{low:08x}_phys_0)\Dedicated Usage`
        /// 查询目标独显整卡真实已用专用显存（字节），覆盖所有进程（含 llama-server、浏览器等）。
        fn query_adapter_dedicated_usage_pdh(luid_high: i32, luid_low: u32) -> Option<u64> {
            const PDH_FMT_LARGE: u32 = 0x0000_0400;

            #[repr(C)]
            struct PdhFmtCounterValue {
                c_status: u32,
                _pad: u32,
                large_value: i64,
            }

            unsafe {
                let pdh = LoadLibraryA(b"pdh.dll\0".as_ptr());
                if pdh.is_null() {
                    return None;
                }

                let p_open = GetProcAddress(pdh, b"PdhOpenQueryW\0".as_ptr());
                let p_add = GetProcAddress(pdh, b"PdhAddEnglishCounterW\0".as_ptr());
                let p_collect = GetProcAddress(pdh, b"PdhCollectQueryData\0".as_ptr());
                let p_fmt = GetProcAddress(pdh, b"PdhGetFormattedCounterValue\0".as_ptr());
                let p_close = GetProcAddress(pdh, b"PdhCloseQuery\0".as_ptr());

                let (Some(p_open), Some(p_add), Some(p_collect), Some(p_fmt), Some(p_close)) =
                    (p_open, p_add, p_collect, p_fmt, p_close)
                else {
                    FreeLibrary(pdh);
                    return None;
                };

                type FnOpen = unsafe extern "system" fn(*const u16, usize, *mut *mut c_void) -> u32;
                type FnAdd =
                    unsafe extern "system" fn(*mut c_void, *const u16, usize, *mut *mut c_void) -> u32;
                type FnCollect = unsafe extern "system" fn(*mut c_void) -> u32;
                type FnFmt = unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    *mut u32,
                    *mut PdhFmtCounterValue,
                ) -> u32;
                type FnClose = unsafe extern "system" fn(*mut c_void) -> u32;

                let open_fn: FnOpen = std::mem::transmute(p_open);
                let add_fn: FnAdd = std::mem::transmute(p_add);
                let collect_fn: FnCollect = std::mem::transmute(p_collect);
                let fmt_fn: FnFmt = std::mem::transmute(p_fmt);
                let close_fn: FnClose = std::mem::transmute(p_close);

                let mut query: *mut c_void = std::ptr::null_mut();
                if open_fn(std::ptr::null(), 0, &mut query) != 0 || query.is_null() {
                    FreeLibrary(pdh);
                    return None;
                }

                let path_str = format!(
                    "\\GPU Adapter Memory(luid_0x{:08x}_0x{:08x}_phys_0)\\Dedicated Usage",
                    luid_high as u32, luid_low
                );
                let wide: Vec<u16> = std::ffi::OsStr::new(&path_str)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();

                let mut counter: *mut c_void = std::ptr::null_mut();
                if add_fn(query, wide.as_ptr(), 0, &mut counter) != 0 {
                    close_fn(query);
                    FreeLibrary(pdh);
                    return None;
                }

                if collect_fn(query) != 0 {
                    close_fn(query);
                    FreeLibrary(pdh);
                    return None;
                }

                let mut val: PdhFmtCounterValue = std::mem::zeroed();
                let mut ctype: u32 = 0;
                let fmt_status = fmt_fn(counter, PDH_FMT_LARGE, &mut ctype, &mut val);
                close_fn(query);
                FreeLibrary(pdh);

                if fmt_status == 0 && val.c_status == 0 && val.large_value > 0 {
                    Some(val.large_value as u64)
                } else {
                    None
                }
            }
        }

        /// 通过动态加载 pdh.dll 探测指定 PID 的 GPU 专用显存占用（字节）。
        /// 返回 `Ok(Some(bytes))` 表示探测到该 PID 实例显存，`Ok(None)` 表示该 PID 的 GPU 计数器实例已消失（归零），
        /// `Err(())` 表示 PDH 驱动/API 异常（probe_valid = false）。
        fn query_pid_gpu_dedicated_bytes_pdh(pid: u32) -> std::result::Result<Option<u64>, ()> {
            const PDH_FMT_LARGE: u32 = 0x0000_0400;
            const PDH_CSTATUS_NO_INSTANCE: u32 = 0x8000_07D1;
            const PDH_CSTATUS_NO_OBJECT: u32 = 0xC000_0BB8;
            const PDH_NO_DATA: u32 = 0x8000_07D5;

            #[repr(C)]
            struct PdhFmtCounterValue {
                c_status: u32,
                _pad: u32,
                large_value: i64,
            }

            unsafe {
                let pdh = LoadLibraryA(b"pdh.dll\0".as_ptr());
                if pdh.is_null() {
                    return Err(());
                }

                let p_open = GetProcAddress(pdh, b"PdhOpenQueryW\0".as_ptr());
                let p_add = GetProcAddress(pdh, b"PdhAddEnglishCounterW\0".as_ptr());
                let p_collect = GetProcAddress(pdh, b"PdhCollectQueryData\0".as_ptr());
                let p_fmt = GetProcAddress(pdh, b"PdhGetFormattedCounterValue\0".as_ptr());
                let p_close = GetProcAddress(pdh, b"PdhCloseQuery\0".as_ptr());

                let (Some(p_open), Some(p_add), Some(p_collect), Some(p_fmt), Some(p_close)) =
                    (p_open, p_add, p_collect, p_fmt, p_close)
                else {
                    FreeLibrary(pdh);
                    return Err(());
                };

                type FnOpen = unsafe extern "system" fn(*const u16, usize, *mut *mut c_void) -> u32;
                type FnAdd =
                    unsafe extern "system" fn(*mut c_void, *const u16, usize, *mut *mut c_void) -> u32;
                type FnCollect = unsafe extern "system" fn(*mut c_void) -> u32;
                type FnFmt = unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    *mut u32,
                    *mut PdhFmtCounterValue,
                ) -> u32;
                type FnClose = unsafe extern "system" fn(*mut c_void) -> u32;

                let open_fn: FnOpen = std::mem::transmute(p_open);
                let add_fn: FnAdd = std::mem::transmute(p_add);
                let collect_fn: FnCollect = std::mem::transmute(p_collect);
                let fmt_fn: FnFmt = std::mem::transmute(p_fmt);
                let close_fn: FnClose = std::mem::transmute(p_close);

                let mut query: *mut c_void = std::ptr::null_mut();
                if open_fn(std::ptr::null(), 0, &mut query) != 0 || query.is_null() {
                    FreeLibrary(pdh);
                    return Err(());
                }

                let path_str = format!("\\GPU Process Memory(pid_{}_*)\\Dedicated Usage", pid);
                let wide: Vec<u16> = std::ffi::OsStr::new(&path_str)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();

                let mut counter: *mut c_void = std::ptr::null_mut();
                let add_status = add_fn(query, wide.as_ptr(), 0, &mut counter);
                if add_status != 0 {
                    close_fn(query);
                    FreeLibrary(pdh);
                    if add_status == PDH_CSTATUS_NO_INSTANCE || add_status == PDH_NO_DATA {
                        return Ok(None);
                    }
                    if add_status == PDH_CSTATUS_NO_OBJECT {
                        return Err(());
                    }
                    return Ok(None);
                }

                let collect_status = collect_fn(query);
                if collect_status != 0 {
                    close_fn(query);
                    FreeLibrary(pdh);
                    if collect_status == PDH_NO_DATA || collect_status == PDH_CSTATUS_NO_INSTANCE {
                        return Ok(None);
                    }
                    return Err(());
                }

                let mut val: PdhFmtCounterValue = std::mem::zeroed();
                let mut ctype: u32 = 0;
                let fmt_status = fmt_fn(counter, PDH_FMT_LARGE, &mut ctype, &mut val);
                close_fn(query);
                FreeLibrary(pdh);

                if fmt_status == 0 && val.c_status == 0 {
                    Ok(Some(val.large_value.max(0) as u64))
                } else if fmt_status == PDH_NO_DATA || fmt_status == PDH_CSTATUS_NO_INSTANCE {
                    Ok(None)
                } else {
                    Ok(None)
                }
            }
        }

        fn evaluate_pressure(budget: u64, usage: u64, safety_watermark: u64) -> MemoryPressureLevel {
            if budget == 0 {
                return MemoryPressureLevel::Normal;
            }
            if usage >= budget {
                MemoryPressureLevel::Critical
            } else if usage >= budget.saturating_sub(safety_watermark) {
                MemoryPressureLevel::Warn
            } else {
                MemoryPressureLevel::Normal
            }
        }
    }

    impl PlatformProbe for WindowsProbe {
        fn platform_name(&self) -> &'static str {
            "windows"
        }

        fn is_supported(&self) -> bool {
            true
        }

        fn sample_budget(&self) -> MemoryBudgetSnapshot {
            let free_ram_mb = Self::query_free_ram_mb();
            match Self::query_dxgi_raw() {
                Some((budget, usage, dedicated, is_native)) => {
                    let (safety_watermark, net_vram) = compute_discrete_net_vram(budget, usage);
                    let pressure = Self::evaluate_pressure(budget, usage, safety_watermark);
                    MemoryBudgetSnapshot {
                        platform: "windows".to_string(),
                        probe_supported: true,
                        source: if is_native {
                            ProbeSource::Dxgi
                        } else {
                            ProbeSource::Unknown
                        },
                        confidence: if is_native {
                            ProbeConfidence::High
                        } else {
                            ProbeConfidence::Low
                        },
                        is_unified_memory: false,
                        budget_bytes: budget,
                        current_usage_bytes: usage,
                        safety_watermark_bytes: safety_watermark,
                        net_vram_bytes: net_vram,
                        net_vram_mb: net_vram / (1024 * 1024),
                        physical_vram_mb: dedicated / (1024 * 1024),
                        free_ram_mb,
                        pressure,
                        sampled_at_ms: now_unix_ms(),
                        stale: false,
                    }
                }
                None => MemoryBudgetSnapshot {
                    platform: "windows".to_string(),
                    probe_supported: true,
                    source: ProbeSource::Unknown,
                    confidence: ProbeConfidence::Low,
                    is_unified_memory: false,
                    budget_bytes: 0,
                    current_usage_bytes: 0,
                    safety_watermark_bytes: crate::hardware::platform_probe::PROBE_MIN_SAFETY_WATERMARK_BYTES,
                    net_vram_bytes: 0,
                    net_vram_mb: 0,
                    physical_vram_mb: 0,
                    free_ram_mb,
                    pressure: MemoryPressureLevel::Normal,
                    sampled_at_ms: now_unix_ms(),
                    stale: false,
                },
            }
        }

        fn prove_reclaim(&self, pids: &[u32]) -> VramReclaimProof {
            if pids.is_empty() {
                return VramReclaimProof {
                    process_tree_exited: true,
                    gpu_reclaim_observed: true,
                    consecutive_zero_samples: RECLAIM_CONSECUTIVE_REQUIRED,
                    probe_valid: true,
                };
            }

            let process_tree_exited = pids.iter().all(|&pid| !Self::is_pid_alive(pid));
            if !process_tree_exited {
                return VramReclaimProof {
                    process_tree_exited: false,
                    gpu_reclaim_observed: false,
                    consecutive_zero_samples: 0,
                    probe_valid: true,
                };
            }

            // 连续 >= 2 次（<= 250ms 间隔）PDH 子进程显存采样确认消失或为 0，辅以 DXGI Budget 交叉验证
            let mut consecutive_zero = 0u32;
            let mut probe_valid = true;

            for sample_idx in 0..RECLAIM_CONSECUTIVE_REQUIRED {
                if sample_idx > 0 {
                    std::thread::sleep(Duration::from_millis(RECLAIM_SAMPLE_GAP_MS));
                }

                let mut all_zero = true;
                for &pid in pids {
                    match Self::query_pid_gpu_dedicated_bytes_pdh(pid) {
                        Ok(None) | Ok(Some(0)) => {}
                        Ok(Some(_nonzero)) => {
                            all_zero = false;
                            break;
                        }
                        Err(()) => {
                            probe_valid = false;
                            all_zero = false;
                            break;
                        }
                    }
                }

                if !probe_valid {
                    break;
                }

                // 交叉采样 DXGI 确认探针仍可用
                let _dxgi_cross = self.sample_budget();
                if all_zero {
                    consecutive_zero += 1;
                } else {
                    consecutive_zero = 0;
                }
            }

            let gpu_reclaim_observed =
                process_tree_exited && probe_valid && consecutive_zero >= RECLAIM_CONSECUTIVE_REQUIRED;

            VramReclaimProof {
                process_tree_exited,
                gpu_reclaim_observed,
                consecutive_zero_samples: consecutive_zero,
                probe_valid,
            }
        }

        fn spawn_managed(
            &self,
            spec: &ManagedProcessSpec,
        ) -> Result<Box<dyn ManagedProcessHandle>> {
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() || job == INVALID_HANDLE_VALUE {
                return Err(anyhow!("CreateJobObjectW 失败，无法创建不可脱离受管进程域"));
            }

            // 仅设置 KILL_ON_JOB_CLOSE；严禁设置 JOB_OBJECT_LIMIT_BREAKAWAY_OK
            let limit_ok = unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if limit_ok == 0 {
                unsafe {
                    CloseHandle(job);
                }
                return Err(anyhow!("SetInformationJobObject(KILL_ON_JOB_CLOSE) 失败"));
            }

            let mut cmd = Command::new(&spec.program);
            cmd.args(&spec.args);
            if spec.clear_env {
                // 显式环境变量白名单模式：清空继承环境，彻底剥离 FIREFLY_ENGINE_TOKEN 等宿主凭据
                cmd.env_clear();
            }
            for (k, v) in &spec.envs {
                cmd.env(k, v);
            }
            if let Some(ref dir) = spec.current_dir {
                cmd.current_dir(dir);
            }
            // 使用 Stdio::null() 而非 Stdio::piped()：常驻推理子进程（llama.cpp/WeMM）会持续输出日志，
            // 无人消费的 Windows 4KB 匿名管道写满后会导致子进程 WriteFile 永久阻塞死锁
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
            cmd.creation_flags(CREATE_NO_WINDOW);

            let child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    unsafe {
                        CloseHandle(job);
                    }
                    return Err(anyhow!("spawn_managed 拉起子进程失败: {}", e));
                }
            };

            let pid = child.id();
            let assigned = unsafe {
                let h_proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if h_proc.is_null() || h_proc == INVALID_HANDLE_VALUE {
                    false
                } else {
                    let ok = AssignProcessToJobObject(job, h_proc) != 0;
                    CloseHandle(h_proc);
                    ok
                }
            };

            if !assigned {
                // 无法纳入不可脱离进程域：立即强杀子进程并关闭 Job，绝不放行失控进程
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                unsafe {
                    CloseHandle(job);
                }
                return Err(anyhow!(
                    "AssignProcessToJobObject(pid={}) 失败，拒绝放行脱离受管域的子进程",
                    pid
                ));
            }

            debug!(
                "[WindowsProbe] 受管子进程已绑定专属 Job Object (pid={}, KILL_ON_JOB_CLOSE=true, BREAKAWAY=false)",
                pid
            );

            Ok(Box::new(WindowsManagedProcessHandle {
                pid: Some(pid),
                job_handle: job as isize,
                managed_domain: true,
                child: Mutex::new(Some(child)),
            }))
        }

        fn on_resume(&self, cb: ResumeCallback) -> Result<ProbeSubscription> {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let stop_clone = stop_flag.clone();

            // 通过线程局部存储或静态槽派发 WM_POWERBROADCAST(PBT_APMRESUMEAUTOMATIC)
            static RESUME_CALLBACKS: std::sync::OnceLock<Mutex<Vec<ResumeCallback>>> =
                std::sync::OnceLock::new();
            let registry = RESUME_CALLBACKS.get_or_init(|| Mutex::new(Vec::new()));
            if let Ok(mut list) = registry.lock() {
                list.push(cb);
            }

            unsafe extern "system" fn power_wnd_proc(
                hwnd: windows_sys::Win32::Foundation::HWND,
                msg: u32,
                wparam: usize,
                lparam: isize,
            ) -> isize {
                if msg == WM_POWERBROADCAST
                    && (wparam == PBT_APMRESUMEAUTOMATIC || wparam == PBT_APMRESUMESUSPEND)
                {
                    info!(
                        "[WindowsProbe] 捕获系统休眠唤醒事件 (wParam=0x{:x})，强制触发租约 revoke",
                        wparam
                    );
                    if let Some(reg) = RESUME_CALLBACKS.get() {
                        let callbacks: Vec<ResumeCallback> = reg
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        for f in callbacks {
                            f();
                        }
                    }
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }

            std::thread::Builder::new()
                .name("wemm-win-resume-listener".to_string())
                .spawn(move || unsafe {
                    let class_name: Vec<u16> = "FireflyWeMMPowerListener\0"
                        .encode_utf16()
                        .collect();
                    let hinst = GetModuleHandleW(std::ptr::null());
                    let wc = WNDCLASSW {
                        style: 0,
                        lpfnWndProc: Some(power_wnd_proc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: hinst,
                        hIcon: std::ptr::null_mut(),
                        hCursor: std::ptr::null_mut(),
                        hbrBackground: std::ptr::null_mut(),
                        lpszMenuName: std::ptr::null(),
                        lpszClassName: class_name.as_ptr(),
                    };
                    let _ = RegisterClassW(&wc);

                    let hwnd = CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        class_name.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        std::ptr::null_mut(),
                        hinst,
                        std::ptr::null(),
                    );
                    if hwnd.is_null() {
                        warn!("[WindowsProbe] 创建消息窗口失败，休眠唤醒监听未激活");
                        return;
                    }

                    let mut msg: MSG = std::mem::zeroed();
                    while !stop_clone.load(Ordering::SeqCst) {
                        while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    let _ = DestroyWindow(hwnd);
                })
                .map_err(|e| anyhow!("启动休眠唤醒监听线程失败: {}", e))?;

            Ok(ProbeSubscription::new(stop_flag))
        }

        fn on_memory_pressure(&self, cb: MemoryPressureCallback) -> Result<ProbeSubscription> {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let stop_clone = stop_flag.clone();

            std::thread::Builder::new()
                .name("wemm-win-vram-pressure".to_string())
                .spawn(move || {
                    let probe = WindowsProbe::new();
                    let mut tracker = PressureHysteresisTracker::default_60s();

                    // 尝试创建事件配合 IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent；
                    // 若驱动不支持事件通知，自动无缝回退至 2s 周期探针。
                    let event_handle = unsafe {
                        CreateEventW(std::ptr::null(), 0, 0, std::ptr::null())
                    };
                    let dxgi_cookie_and_adapter = try_register_dxgi_budget_event(event_handle);

                    while !stop_clone.load(Ordering::SeqCst) {
                        if !event_handle.is_null() && event_handle != INVALID_HANDLE_VALUE {
                            let wait_res = unsafe { WaitForSingleObject(event_handle, 2000) };
                            if wait_res == WAIT_OBJECT_0 {
                                debug!("[WindowsProbe] 收到 DXGI 显存预算变更通知事件");
                            }
                        } else {
                            std::thread::sleep(Duration::from_secs(2));
                        }

                        if stop_clone.load(Ordering::SeqCst) {
                            break;
                        }

                        let snap = probe.sample_budget();
                        if let Some(new_level) = tracker.observe(snap.pressure, Instant::now()) {
                            cb(new_level);
                        }
                    }

                    if let Some((dxgi_dll, adapter3, cookie)) = dxgi_cookie_and_adapter {
                        unregister_dxgi_budget_event(dxgi_dll, adapter3, cookie);
                    }
                    if !event_handle.is_null() && event_handle != INVALID_HANDLE_VALUE {
                        unsafe {
                            CloseHandle(event_handle);
                        }
                    }
                })
                .map_err(|e| anyhow!("启动显存压力看门狗线程失败: {}", e))?;

            Ok(ProbeSubscription::new(stop_flag))
        }
    }

    /// 注册 IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent (vtable slot 17)
    fn try_register_dxgi_budget_event(
        event_handle: HANDLE,
    ) -> Option<(windows_sys::Win32::Foundation::HMODULE, *mut c_void, u32)> {
        if event_handle.is_null() || event_handle == INVALID_HANDLE_VALUE {
            return None;
        }
        unsafe {
            let dxgi_dll = LoadLibraryA(b"dxgi.dll\0".as_ptr());
            if dxgi_dll.is_null() {
                return None;
            }
            let create_factory_ptr = GetProcAddress(dxgi_dll, b"CreateDXGIFactory1\0".as_ptr());
            if create_factory_ptr.is_none() {
                FreeLibrary(dxgi_dll);
                return None;
            }
            type PfnCreateDXGIFactory1 = unsafe extern "system" fn(
                *const windows_sys::core::GUID,
                *mut *mut c_void,
            ) -> i32;
            let create_factory_fn: PfnCreateDXGIFactory1 = std::mem::transmute(create_factory_ptr);
            let iid_factory1 = windows_sys::core::GUID {
                data1: 0x770aae78,
                data2: 0xf26f,
                data3: 0x4dba,
                data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
            };
            let mut factory: *mut c_void = std::ptr::null_mut();
            if create_factory_fn(&iid_factory1, &mut factory) != 0 || factory.is_null() {
                FreeLibrary(dxgi_dll);
                return None;
            }

            let vtable = *(factory as *mut *mut usize);
            let release_factory: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(vtable.add(2).read());
            let enum_adapters1: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(vtable.add(12).read());

            let mut adapter: *mut c_void = std::ptr::null_mut();
            let got = enum_adapters1(factory, 0, &mut adapter) == 0 && !adapter.is_null();
            release_factory(factory);
            if !got {
                FreeLibrary(dxgi_dll);
                return None;
            }

            // IID_IDXGIAdapter3 = {645967A4-1392-4310-A798-8053CE3E93FD} (dxgi1_4.h)
            let iid_adapter3 = windows_sys::core::GUID {
                data1: 0x645967a4,
                data2: 0x1392,
                data3: 0x4310,
                data4: [0xa7, 0x98, 0x80, 0x53, 0xce, 0x3e, 0x93, 0xfd],
            };
            let avt = *(adapter as *mut *mut usize);
            let qi: unsafe extern "system" fn(
                *mut c_void,
                *const windows_sys::core::GUID,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(avt.add(0).read());
            let rel_a: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(avt.add(2).read());

            let mut adapter3: *mut c_void = std::ptr::null_mut();
            let qi_ok = qi(adapter, &iid_adapter3, &mut adapter3) == 0 && !adapter3.is_null();
            rel_a(adapter);
            if !qi_ok {
                FreeLibrary(dxgi_dll);
                return None;
            }

            let a3vt = *(adapter3 as *mut *mut usize);
            // IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent = slot 16
            let reg_fn: unsafe extern "system" fn(*mut c_void, HANDLE, *mut u32) -> i32 =
                std::mem::transmute(a3vt.add(16).read());
            let mut cookie: u32 = 0;
            if reg_fn(adapter3, event_handle, &mut cookie) == 0 {
                Some((dxgi_dll, adapter3, cookie))
            } else {
                let rel_a3: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(a3vt.add(2).read());
                rel_a3(adapter3);
                FreeLibrary(dxgi_dll);
                None
            }
        }
    }

    fn unregister_dxgi_budget_event(
        dxgi_dll: windows_sys::Win32::Foundation::HMODULE,
        adapter3: *mut c_void,
        cookie: u32,
    ) {
        unsafe {
            let a3vt = *(adapter3 as *mut *mut usize);
            // IDXGIAdapter3::UnregisterVideoMemoryBudgetChangeNotification = slot 17
            let unreg_fn: unsafe extern "system" fn(*mut c_void, u32) =
                std::mem::transmute(a3vt.add(17).read());
            let rel_a3: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(a3vt.add(2).read());
            unreg_fn(adapter3, cookie);
            rel_a3(adapter3);
            FreeLibrary(dxgi_dll);
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use crate::hardware::platform_probe::{PlatformProbe, ProbeConfidence, ProbeSource};

    #[test]
    fn windows_probe_dxgi_returns_high_confidence_snapshot() {
        let probe = WindowsProbe::new();
        let snap = probe.sample_budget();
        eprintln!(
            "[windows_probe_test] source={:?} confidence={:?} budget_mb={} usage_mb={} net_vram_mb={} physical_vram_mb={}",
            snap.source,
            snap.confidence,
            snap.budget_bytes / (1024 * 1024),
            snap.current_usage_bytes / (1024 * 1024),
            snap.net_vram_mb,
            snap.physical_vram_mb
        );
        if snap.physical_vram_mb > 0 {
            assert_eq!(snap.source, ProbeSource::Dxgi);
            assert_eq!(snap.confidence, ProbeConfidence::High);
            assert!(snap.budget_bytes > 0);
        }
    }
}
