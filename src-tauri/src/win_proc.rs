// win_proc.rs
// Windows 子进程创建标志：统一抑制控制台窗口闪烁
//
// 背景：llama-server / fastfetch / nvidia-smi / llama-model-download 等均为控制台子系统程序，
// 由 GUI 宿主（firefly-ai-engine）CreateProcess 时不带 CREATE_NO_WINDOW 会瞬间弹出命令行窗口。
// 桌面端静默拉起引擎时用户会看到「多个命令行窗口闪过」，故所有子进程创建统一套用本模块。

/// Windows CreateProcess 标志：不创建控制台窗口
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 为 tokio 子进程附加「不弹控制台」标志（非 Windows 平台为空操作）
#[cfg(windows)]
pub fn apply_no_window(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn apply_no_window(_cmd: &mut tokio::process::Command) {}

/// 为 std 子进程附加「不弹控制台」标志（非 Windows 平台为空操作）
#[cfg(windows)]
pub fn apply_no_window_std(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn apply_no_window_std(_cmd: &mut std::process::Command) {}

// ============================================================================
// Windows 作业对象 (Job Object) 守护与残留孤儿进程清理
// ============================================================================

#[cfg(windows)]
struct SafeJobHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for SafeJobHandle {}
#[cfg(windows)]
unsafe impl Sync for SafeJobHandle {}

#[cfg(windows)]
static GLOBAL_JOB: std::sync::OnceLock<Option<SafeJobHandle>> = std::sync::OnceLock::new();

/// 获取或创建全局单例 Job Object，配置 KILL_ON_JOB_CLOSE 属性
#[cfg(windows)]
fn get_or_create_job_object() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    let opt = GLOBAL_JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() || job == INVALID_HANDLE_VALUE {
            tracing::warn!("创建 Windows Job Object 失败");
            return None;
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let res = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );

        if res == 0 {
            tracing::warn!("配置 Job Object 关联终止失败");
            CloseHandle(job);
            return None;
        }

        tracing::debug!("Windows Job Object 创建并配置成功 (KILL_ON_JOB_CLOSE 已激活)");
        Some(SafeJobHandle(job))
    });

    opt.as_ref().map(|s| s.0)
}

/// 将子进程绑定到全局 Job Object 中。
/// 当父进程退出、崩溃或因热更新被强杀时，Windows 内核将强制同时杀灭所有绑定的子进程。
pub fn assign_pid_to_job(pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        if let Some(job) = get_or_create_job_object() {
            unsafe {
                let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if !proc_handle.is_null() && proc_handle != INVALID_HANDLE_VALUE {
                    let res = AssignProcessToJobObject(job, proc_handle);
                    if res == 0 {
                        tracing::warn!("将进程 pid={} 加入 Job Object 失败", pid);
                    } else {
                        tracing::debug!(
                            "成功将进程 (pid={}) 绑定至 Windows Job Object 守护",
                            pid
                        );
                    }
                    CloseHandle(proc_handle);
                } else {
                    tracing::warn!("打开子进程 pid={} 句柄失败，无法绑定 Job Object", pid);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

/// 默认纳入清理巡检的推理 Worker 进程名清单（支持带/不带 .exe 与大小写不敏感比对）
pub const DEFAULT_WORKER_NAMES: [&str; 10] = [
    "llama-server.exe",
    "llama-server",
    "audio-worker.exe",
    "audio-worker",
    "audiocpp_server.exe",
    "audiocpp_server",
    "diffusion-worker.exe",
    "diffusion-worker",
    "sd-server.exe",
    "sd-server",
];

/// 扫描并强杀系统中残留的 Worker **孤儿**进程
///
/// 「孤儿」判定（缺一不可）：
/// 1. 进程名匹配 `target_names` 中任意一个；
/// 2. 不是调用方自己的子进程（`exclude_pid`）；
/// 3. **父进程已经退出**（父进程仍存活则一律跳过）。
///
/// 第 3 条是硬约束：早期实现会无差别终结所有 `llama-server.exe`，
/// 于是「另一个仍活着的引擎宿主正在服务的推理进程」会被新建实例顺手杀掉——
/// 表现为服务端 stderr 毫无输出、`[guard] llama-server 异常退出: ExitStatus(1)`
/// （`TerminateProcess(h, 1)` 的退出码正是 1），
/// 上层任何一次请求失败触发的重复拉起都能造成这种误杀。
/// 现在只清理真正无人认领的残留，多实例并存也不会互相残杀。
pub fn kill_stale_workers(target_names: &[&str], exclude_pid: Option<u32>) -> usize {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut killed_count = 0;
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, STILL_ACTIVE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };

        /// 父进程是否仍然存活（拿不到句柄视为已退出）
        unsafe fn is_process_alive(pid: u32) -> bool {
            if pid == 0 {
                return false;
            }
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            // STILL_ACTIVE 在 windows-sys 中是 i32(259)，退出码是 u32
            ok != 0 && code == STILL_ACTIVE as u32
        }

        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
                tracing::warn!("获取系统进程快照失败，跳过残留进程清理");
                return 0;
            }

            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    let pid = entry.th32ProcessID;
                    let should_skip = exclude_pid.map(|ex| ex == pid).unwrap_or(false);

                    if !should_skip && pid > 4 {
                        // 提取进程名称
                        let name_len = entry
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(entry.szExeFile.len());
                        let proc_name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);

                        let is_target = target_names.iter().any(|target| {
                            proc_name.eq_ignore_ascii_case(target)
                                || proc_name.eq_ignore_ascii_case(&format!("{}.exe", target))
                        });

                        if is_target {
                            // 父进程仍存活 ⇒ 这个 Worker 有主，属于另一个仍在工作的宿主，绝不可抢杀。
                            if !is_process_alive(entry.th32ParentProcessID) {
                                tracing::warn!(
                                    "发现残留孤儿 Worker 进程: {} (pid={})，正在执行清理与显存释放...",
                                    proc_name,
                                    pid
                                );
                                let h_proc = OpenProcess(
                                    PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                                    0,
                                    pid,
                                );
                                if !h_proc.is_null() && h_proc != INVALID_HANDLE_VALUE {
                                    if TerminateProcess(h_proc, 1) != 0 {
                                        // 最多等待 2 秒确保其彻底退出并释放显存
                                        WaitForSingleObject(h_proc, 2000);
                                        tracing::debug!("成功终结残留 Worker 进程: pid={}", pid);
                                        killed_count += 1;
                                    } else {
                                        tracing::warn!("终止残留 Worker 进程 pid={} 失败", pid);
                                    }
                                    CloseHandle(h_proc);
                                }
                            } else {
                                tracing::debug!(
                                    "跳过仍有父进程守护的 Worker {} (pid={}, parent={})",
                                    proc_name,
                                    pid,
                                    entry.th32ParentProcessID
                                );
                            }
                        }
                    }

                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (target_names, exclude_pid);
    }

    killed_count
}

/// 扫描并强杀系统中残留的 llama-server **孤儿**进程（向下兼容包装）
pub fn kill_stale_llama_servers(exclude_pid: Option<u32>) -> usize {
    kill_stale_workers(&DEFAULT_WORKER_NAMES, exclude_pid)
}

/// 查询当前 Job Object 中挂载的全部活跃子进程 PID
#[cfg(windows)]
pub fn get_job_process_ids() -> Vec<u32> {
    use windows_sys::Win32::System::JobObjects::{
        JobObjectBasicProcessIdList, QueryInformationJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    };

    let mut pids = Vec::new();
    if let Some(job) = get_or_create_job_object() {
        unsafe {
            // JOBOBJECT_BASIC_PROCESS_ID_LIST 头包含两个 DWORD/ULONG_PTR 字段，其末尾 ProcessIdList 长度为 1。
            // 变长部分分配容纳最多 512 个 PID 的缓冲区。
            let max_pids: usize = 512;
            let elem_size = std::mem::size_of::<usize>();
            let base_size = std::mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            let total_size = base_size + elem_size * (max_pids.saturating_sub(1));
            let mut buf = vec![0u8; total_size];
            let mut ret_len = 0u32;

            let ok = QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr() as *mut _,
                total_size as u32,
                &mut ret_len,
            );

            if ok != 0 {
                let list_ptr = buf.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST;
                let count = (*list_ptr).NumberOfProcessIdsInList as usize;
                let process_id_list_ptr = std::ptr::addr_of!((*list_ptr).ProcessIdList) as *const usize;
                for i in 0..count.min(max_pids) {
                    let pid_val = *process_id_list_ptr.add(i);
                    if pid_val > 0 {
                        pids.push(pid_val as u32);
                    }
                }
            } else {
                tracing::debug!("QueryInformationJobObject 返回 0 (可能尚无进程挂载或已终止)");
            }
        }
    }
    pids
}

#[cfg(not(windows))]
pub fn get_job_process_ids() -> Vec<u32> {
    Vec::new()
}

/// 获取指定 PID 对应的可执行文件完整路径
#[cfg(windows)]
fn get_process_exe_path(pid: u32) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok != 0 && len > 0 {
            let path_str = String::from_utf16_lossy(&buf[..len as usize]);
            Some(std::path::PathBuf::from(path_str))
        } else {
            None
        }
    }
}

/// 判断可执行文件路径是否位于指定目录内（Windows 大小写不敏感且统一正反斜杠）
#[cfg(windows)]
fn is_path_under_directory(exe_path: &std::path::Path, dir: &std::path::Path) -> bool {
    let exe_str = exe_path.to_string_lossy().replace('/', "\\").to_lowercase();
    let dir_str = dir.to_string_lossy().replace('/', "\\").to_lowercase();
    let dir_trimmed = dir_str.trim_end_matches('\\');
    if exe_str == dir_trimmed {
        return true;
    }
    let with_sep = format!("{}\\", dir_trimmed);
    exe_str.starts_with(&with_sep)
}

/// 终结指定目录下正在运行的属于 Job Object 的活跃子进程，并轮询等待退出
///
/// 注意：严禁对全局 `GLOBAL_JOB` 句柄直接调用 `TerminateJobObject`，
/// 否则将导致全局 Job 彻底失效并误杀所有并发运行的无关 Worker。
/// 本函数通过 PID 遍历定向过滤与强杀，附带超时等待。
pub fn terminate_processes_in_dir(dir: &std::path::Path, timeout_ms: u32) -> usize {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut terminated_count = 0;
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, WaitForSingleObject,
            PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };

        let pids = get_job_process_ids();
        for pid in pids {
            if let Some(exe_path) = get_process_exe_path(pid) {
                if is_path_under_directory(&exe_path, dir) {
                    tracing::warn!(
                        "发现位于待清理目录 {:?} 下的活跃子进程 (pid={}): {:?}，正在定向强杀...",
                        dir,
                        pid,
                        exe_path
                    );
                    unsafe {
                        let h_proc = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
                        if !h_proc.is_null() && h_proc != INVALID_HANDLE_VALUE {
                            if TerminateProcess(h_proc, 1) != 0 {
                                WaitForSingleObject(h_proc, timeout_ms);
                                tracing::debug!("成功终结旧目录进程: pid={}", pid);
                                terminated_count += 1;
                            } else {
                                tracing::warn!("终止旧目录进程 pid={} 失败", pid);
                            }
                            CloseHandle(h_proc);
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (dir, timeout_ms);
    }
    terminated_count
}

/// 原子轮转并清理旧版本引擎目录：
/// 1. 快照并精准强杀属于该目录的活跃子进程，等待退出；
/// 2. 将目标目录原子重命名为 `<target>.old.<pid>.<timestamp>`，解除 Windows 句柄锁绑定；
/// 3. 在后台异步线程执行 `remove_dir_all` 物理擦除目录，若因偶发锁死失败则记录日志，由下次启动自愈兜底。
pub async fn atomic_retire_and_remove_dir(dir: &std::path::Path) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }

    // 1. 定向查杀该目录下的活跃子进程（2 秒硬超时上限）
    let killed = terminate_processes_in_dir(dir, 2000);
    if killed > 0 {
        tracing::debug!("[原子清理] 在目录 {:?} 中终止了 {} 个活跃进程", dir, killed);
    }

    // 2. 生成唯一的重命名目标
    let parent = dir.parent().unwrap_or_else(|| std::path::Path::new("."));
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("engine");
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let retired_dir = parent.join(format!("{}.old.{}.{}", dir_name, std::process::id(), timestamp));

    // 3. 尝试原子重命名（尝试 3 次，间隔 100ms）
    let mut rename_succeeded = false;
    for attempt in 1..=3 {
        match std::fs::rename(dir, &retired_dir) {
            Ok(_) => {
                tracing::debug!(
                    "[原子清理] 目录已重命名隔离: {:?} -> {:?}",
                    dir,
                    retired_dir
                );
                rename_succeeded = true;
                break;
            }
            Err(e) => {
                tracing::warn!(
                    "[原子清理] 重命名隔离失败 (尝试 {}/3): {:?}, err: {}",
                    attempt,
                    dir,
                    e
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }

    let target_to_delete = if rename_succeeded {
        retired_dir
    } else {
        dir.to_path_buf()
    };

    // 4. 异步物理删除
    tokio::task::spawn_blocking(move || {
        let max_delete_attempts = 3;
        for attempt in 1..=max_delete_attempts {
            match std::fs::remove_dir_all(&target_to_delete) {
                Ok(_) => {
                    tracing::debug!("[原子清理] 物理删除完成: {:?}", target_to_delete);
                    return;
                }
                Err(e) => {
                    if attempt < max_delete_attempts {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    } else {
                        tracing::warn!(
                            "[原子清理] 物理删除未能完全清除 (将在下次启动自愈): {:?}, err: {}",
                            target_to_delete,
                            e
                        );
                    }
                }
            }
        }
    });

    Ok(())
}

/// 原生提取指定进程的真实无符号 32 位退出码（保留 NTSTATUS，如 0xC0000005，防止被截断）
pub fn get_process_raw_exit_code(pid: u32) -> Option<u32> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            if ok != 0 {
                Some(code)
            } else {
                None
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

// ============================================================================
// Windows App-Local VC++ 14.40+ 运行库水合（防旧版 System32 msvcp140.dll 0xC0000005）
// ============================================================================
// 背景（2026-12-03 客户机 LILUNMETABOOK-E 崩溃转储 llama-model-download.exe.11612.dmp）：
// VS 2022 17.10+ (MSVC 14.40+) 编译的 C++ 二进制（llama-model-download.exe、llama-server-impl.dll 等）
// 对 std::mutex 采用 constexpr 零初始化（仅导入 _Mtx_lock 而无 _Mtx_init_in_situ），
// 硬性要求 msvcp140.dll >= 14.40。客户机若仅装有旧版 VC++ 2019 (如 14.29.30133.0)，
// Windows PE 加载器会穿透到 C:\Windows\System32\msvcp140.dll 并在 _Mtx_lock 处空指针解引用 (0xC0000005)。
// 将 >= 14.40 的 App-Local CRT DLL 部署到目标可执行文件同级目录，可彻底阻断穿透到 System32。

/// 必须具备的 VC++ 核心运行库（缺一不可）
pub const VCRT_CORE_DLLS: &[&str] = &[
    "msvcp140.dll",
    "msvcp140_1.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
];

/// 可选伴随运行库（源目录存在时一并拷贝）
pub const VCRT_OPTIONAL_DLLS: &[&str] = &["msvcp140_2.dll", "msvcp140_atomic_wait.dll"];

/// AMD64 PE Machine 常量（与 desktop `pe-version.ts` 对齐）
pub const PE_MACHINE_AMD64: u16 = 0x8664;

/// 结构化 PE 版本信息（与 desktop `pe-version.ts` 同构）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeFileInfo {
    pub major: u16,
    pub minor: u16,
    pub build: u16,
    pub rev: u16,
    pub machine: u16,
}

#[derive(Debug, Clone, Copy)]
struct PeSectionRange {
    virtual_address: u32,
    virtual_size: u32,
    raw_data_ptr: u32,
    raw_data_size: u32,
}

fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let slice = buf.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn rva_to_file_offset(rva: u32, sections: &[PeSectionRange]) -> Option<usize> {
    for s in sections {
        let span = s.virtual_size.max(s.raw_data_size);
        let end = s.virtual_address.checked_add(span)?;
        if rva >= s.virtual_address && rva < end {
            let delta = rva - s.virtual_address;
            if delta >= s.raw_data_size {
                return None;
            }
            return s.raw_data_ptr.checked_add(delta).map(|v| v as usize);
        }
    }
    None
}

/// 结构化读取 Windows PE 文件的 `RT_VERSION (ID=16)` -> `VS_FIXEDFILEINFO`，
/// 附带全节表截断检测与 COFF `Machine` 提取，绝不盲扫 `.rdata`（与 `pe-version.ts` Spec §3.1 1:1 对齐）。
pub fn read_pe_file_version(path: &std::path::Path) -> Option<PeFileInfo> {
    let buf = std::fs::read(path).ok()?;
    read_pe_file_version_from_bytes(&buf)
}

pub fn read_pe_file_version_from_bytes(buf: &[u8]) -> Option<PeFileInfo> {
    if buf.len() < 64 {
        return None;
    }

    // 1. DOS Header: 'MZ' (0x5A4D)
    if read_u16_le(buf, 0)? != 0x5a4d {
        return None;
    }
    let pe_offset = read_u32_le(buf, 0x3c)? as usize;
    if pe_offset < 64 || pe_offset.checked_add(24)? > buf.len() {
        return None;
    }

    // 2. PE\0\0 签名 (0x00004550)
    if read_u32_le(buf, pe_offset)? != 0x0000_4550 {
        return None;
    }

    let coff_offset = pe_offset + 4;
    let machine = read_u16_le(buf, coff_offset)?;
    let number_of_sections = read_u16_le(buf, coff_offset + 2)? as usize;
    let size_of_optional_header = read_u16_le(buf, coff_offset + 16)? as usize;
    if number_of_sections == 0 || size_of_optional_header < 96 {
        return None;
    }

    let opt_offset = coff_offset + 20;
    let opt_magic = read_u16_le(buf, opt_offset)?;
    if opt_magic != 0x10b && opt_magic != 0x20b {
        return None;
    }

    // DataDirectory 起始偏移：PE32 = opt_offset + 96, PE32+ = opt_offset + 112
    // 读取 DataDirectory[2]（含 RVA+Size 共 8 字节）需要 OptionalHeader 至少 120 (PE32) / 136 (PE32+) 字节
    let min_opt_size = if opt_magic == 0x20b { 136 } else { 120 };
    if size_of_optional_header < min_opt_size {
        return None;
    }
    let data_dir_start = opt_offset + if opt_magic == 0x20b { 112 } else { 96 };
    let num_rva_and_sizes = read_u32_le(buf, data_dir_start.checked_sub(4)?)?;
    if num_rva_and_sizes < 3 {
        return None;
    }

    // DataDirectory[2] = Resource Directory
    let rsrc_dir_rva = read_u32_le(buf, data_dir_start + 2 * 8)?;
    let rsrc_dir_size = read_u32_le(buf, data_dir_start + 2 * 8 + 4)?;
    if rsrc_dir_rva == 0 || rsrc_dir_size == 0 {
        return None;
    }

    // 3. 解析 Section Table 并执行节表截断检测
    let section_table_offset = opt_offset.checked_add(size_of_optional_header)?;
    let section_table_end = section_table_offset.checked_add(number_of_sections.checked_mul(40)?)?;
    if section_table_end > buf.len() {
        return None;
    }

    let mut sections = Vec::with_capacity(number_of_sections);
    for i in 0..number_of_sections {
        let off = section_table_offset + i * 40;
        let virtual_size = read_u32_le(buf, off + 8)?;
        let virtual_address = read_u32_le(buf, off + 12)?;
        let raw_data_size = read_u32_le(buf, off + 16)?;
        let raw_data_ptr = read_u32_le(buf, off + 20)?;
        // 节表截断检测：每个有效原始数据节必须完整落在 buffer 内（识别杀软截断的半残 DLL）
        if raw_data_size > 0 {
            let raw_end = (raw_data_ptr as usize).checked_add(raw_data_size as usize)?;
            if raw_end > buf.len() {
                return None;
            }
        }
        sections.push(PeSectionRange {
            virtual_address,
            virtual_size,
            raw_data_ptr,
            raw_data_size,
        });
    }

    // 4. 遍历 Resource Directory: Type=16 (RT_VERSION) -> 首条目 -> 首语言 -> DataEntry
    let rsrc_base = rva_to_file_offset(rsrc_dir_rva, &sections)?;

    let find_dir_entry = |dir_offset: usize, target_id: Option<u32>| -> Option<u32> {
        let num_named = read_u16_le(buf, dir_offset.checked_add(12)?)? as usize;
        let num_id = read_u16_le(buf, dir_offset.checked_add(14)?)? as usize;
        let total = num_named.checked_add(num_id)?;
        let entries_base = dir_offset.checked_add(16)?;
        if entries_base.checked_add(total.checked_mul(8)?)? > buf.len() {
            return None;
        }
        match target_id {
            None => {
                if total == 0 {
                    return None;
                }
                read_u32_le(buf, entries_base + 4)
            }
            Some(wanted) => {
                for i in num_named..total {
                    let id = read_u32_le(buf, entries_base + i * 8)?;
                    if id == wanted {
                        return read_u32_le(buf, entries_base + i * 8 + 4);
                    }
                }
                None
            }
        }
    };

    // Level 1: RT_VERSION (ID = 16)
    let level1_val = find_dir_entry(rsrc_base, Some(16))?;
    if (level1_val & 0x8000_0000) == 0 {
        return None;
    }
    let level2_offset = rsrc_base.checked_add((level1_val & 0x7fff_ffff) as usize)?;

    // Level 2: 首版本资源条目
    let level2_val = find_dir_entry(level2_offset, None)?;
    if (level2_val & 0x8000_0000) == 0 {
        return None;
    }
    let level3_offset = rsrc_base.checked_add((level2_val & 0x7fff_ffff) as usize)?;

    // Level 3: 首语言条目 -> IMAGE_RESOURCE_DATA_ENTRY
    let level3_val = find_dir_entry(level3_offset, None)?;
    if (level3_val & 0x8000_0000) != 0 {
        return None;
    }
    let data_entry_offset = rsrc_base.checked_add(level3_val as usize)?;

    let version_data_rva = read_u32_le(buf, data_entry_offset)?;
    let version_data_size = read_u32_le(buf, data_entry_offset.checked_add(4)?)? as usize;
    if version_data_size < 92 {
        return None;
    }

    let version_data_offset = rva_to_file_offset(version_data_rva, &sections)?;
    let version_data_end = version_data_offset.checked_add(version_data_size)?;
    if version_data_end > buf.len() {
        return None;
    }

    // 5. 校验 VS_VERSION_INFO 结构与 4 字节对齐的 VS_FIXEDFILEINFO
    let _w_length = read_u16_le(buf, version_data_offset)?;
    let w_value_length = read_u16_le(buf, version_data_offset + 2)?;
    if w_value_length < 52 {
        return None;
    }

    const EXPECTED_KEY: &[u8] = b"VS_VERSION_INFO";
    for (i, &ch) in EXPECTED_KEY.iter().enumerate() {
        if read_u16_le(buf, version_data_offset + 6 + i * 2)? != ch as u16 {
            return None;
        }
    }
    // null 终止符位于 +6 + 30 = +36，4 字节对齐到 +40
    if read_u16_le(buf, version_data_offset + 36)? != 0 {
        return None;
    }

    let fixed_offset = version_data_offset + 40;
    if fixed_offset.checked_add(52)? > version_data_end {
        return None;
    }

    let dw_signature = read_u32_le(buf, fixed_offset)?;
    let dw_struc_version = read_u32_le(buf, fixed_offset + 4)?;
    if dw_signature != 0xfeef_04bd || dw_struc_version != 0x0001_0000 {
        return None;
    }

    let ms = read_u32_le(buf, fixed_offset + 8)?;
    let ls = read_u32_le(buf, fixed_offset + 12)?;
    Some(PeFileInfo {
        major: ((ms >> 16) & 0xffff) as u16,
        minor: (ms & 0xffff) as u16,
        build: ((ls >> 16) & 0xffff) as u16,
        rev: (ls & 0xffff) as u16,
        machine,
    })
}

/// 判断 VC++ CRT PE 版本是否满足 AMD64 与 VS 2022 17.10+ (`>= 14.40`) 要求
pub fn is_vc_runtime_version_supported(ver: PeFileInfo) -> bool {
    if ver.machine != PE_MACHINE_AMD64 {
        return false;
    }
    ver.major > 14 || (ver.major == 14 && ver.minor >= 40)
}

/// 校验目录是否已具备全套 `>= 14.40` 且架构为 AMD64、未截断的 VC++ 核心运行库（4 件全集门禁，杜绝混装）
pub fn dir_has_supported_vc_runtime(dir: &std::path::Path) -> bool {
    for dll in VCRT_CORE_DLLS {
        let p = dir.join(dll);
        match read_pe_file_version(&p) {
            Some(ver) if is_vc_runtime_version_supported(ver) => {}
            _ => return false,
        }
    }
    true
}

/// Windows 杀软短锁退避重试 rename（对齐 TS 侧 `renameWithAvRetry`：50/150/400/1000ms）
fn rename_with_av_retry(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    const BACKOFF_MS: &[u64] = &[50, 150, 400, 1000];
    let mut attempt = 0usize;
    loop {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let is_transient_av_lock = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                if !is_transient_av_lock || attempt >= BACKOFF_MS.len() {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(BACKOFF_MS[attempt]));
                attempt += 1;
            }
        }
    }
}

/// 从指定候选目录列表中寻找第一个具备 `>= 14.40` VC++ 运行库的目录，并通过临时文件校验 + 原子 rename 水合到 `target_dir`。
/// 返回：
/// - `Ok(false)`：目标目录已具备合法运行库，无需操作
/// - `Ok(true)`：成功从候选源原子补齐运行库
/// - `Err(msg)`：未找到合法运行库或拷贝/校验失败
pub fn ensure_vc_runtime_in_dir_from_candidates(
    target_dir: &std::path::Path,
    candidates: &[std::path::PathBuf],
) -> Result<bool, String> {
    if !target_dir.exists() {
        return Err(format!("目标目录不存在: {:?}", target_dir));
    }
    if dir_has_supported_vc_runtime(target_dir) {
        return Ok(false);
    }

    let source_dir = candidates
        .iter()
        .find(|dir| *dir != target_dir && dir_has_supported_vc_runtime(dir))
        .ok_or_else(|| {
            format!(
                "未在候选目录中找到版本 >= 14.40 的 App-Local VC++ 运行库，无法为 {:?} 水合",
                target_dir
            )
        })?;

    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let pid = std::process::id();

    let mut copied = Vec::new();
    for (idx, dll) in VCRT_CORE_DLLS
        .iter()
        .chain(VCRT_OPTIONAL_DLLS.iter())
        .enumerate()
    {
        let src = source_dir.join(dll);
        if !src.is_file() {
            continue;
        }
        let is_core = idx < VCRT_CORE_DLLS.len();
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = target_dir.join(format!(".fftmp-{}-{}-{}", pid, seq, dll));
        let dst = target_dir.join(dll);

        if let Err(e) = std::fs::copy(&src, &tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "拷贝 VC++ 运行库临时文件失败 ({:?} -> {:?}): {}",
                src, tmp, e
            ));
        }

        let tmp_valid = if is_core {
            read_pe_file_version(&tmp)
                .map(is_vc_runtime_version_supported)
                .unwrap_or(false)
        } else {
            // 与 TS 侧 ensureAppLocalVcrt 对齐：可选 CRT DLL 同样校验结构化 PE + AMD64
            read_pe_file_version(&tmp)
                .map(|info| info.machine == PE_MACHINE_AMD64)
                .unwrap_or(false)
        };
        if !tmp_valid {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "VC++ 运行库临时文件校验未通过（可能被截断或版本/架构不合规）: {:?}",
                tmp
            ));
        }

        if let Err(e) = rename_with_av_retry(&tmp, &dst) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "原子替换 VC++ 运行库失败 ({:?} -> {:?}): {}",
                tmp, dst, e
            ));
        }
        copied.push(*dll);
    }

    if !dir_has_supported_vc_runtime(target_dir) {
        return Err(format!(
            "VC++ 运行库拷贝后复核未通过: target={:?}, source={:?}",
            target_dir, source_dir
        ));
    }

    tracing::info!(
        "[VC++ CRT] 已为 {:?} 原子水合 App-Local 运行库（来源 {:?}，共 {} 件: {}）",
        target_dir,
        source_dir,
        copied.len(),
        copied.join(", ")
    );
    Ok(true)
}

/// 为指定可执行文件所在目录确保存在 App-Local VC++ 14.40+ 运行库（非 Windows 平台直接返回 `Ok(false)`）。
/// 优先从随包/热更槽位内的 `llama-model-download` 或兄弟 `omni` 目录拷贝，最后回退检查 `System32`（仅接受 `>= 14.40`）。
pub fn ensure_vc_runtime_for_dir(target_dir: &std::path::Path) -> Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = target_dir;
        Ok(false)
    }

    #[cfg(windows)]
    {
        if dir_has_supported_vc_runtime(target_dir) {
            return Ok(false);
        }

        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                // 1. 随包集成目录及热更槽位标准布局内的 llama-model-download（含 slotDir/bin/ 二级布局）
                candidates.push(
                    exe_dir
                        .join("build")
                        .join("extraResources")
                        .join("bin")
                        .join("llama-model-download"),
                );
                candidates.push(
                    exe_dir
                        .join("extraResources")
                        .join("bin")
                        .join("llama-model-download"),
                );
                candidates.push(exe_dir.join("bin").join("llama-model-download"));
                candidates.push(exe_dir.join("llama-model-download"));
                // 2. 宿主 desktop 共享兄弟目录 resources/bin/omni（构建期硬门禁保证 >= 14.40）
                if let Some(parent1) = exe_dir.parent() {
                    candidates.push(parent1.join("omni"));
                    if let Some(parent2) = parent1.parent() {
                        candidates.push(parent2.join("omni"));
                    }
                }
                // 3. 引擎自身所在目录
                candidates.push(exe_dir.to_path_buf());
            }
        }
        // 4. 系统目录兜底（仅当 System32 自身 >= 14.40 时才会被采纳，旧版 14.29 会被严格拒收）
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        candidates.push(std::path::PathBuf::from(sys_root).join("System32"));

        ensure_vc_runtime_in_dir_from_candidates(target_dir, &candidates)
    }
}

#[cfg(test)]
mod vcrt_tests {
    use super::*;

    fn write_u16(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// 构造带完整 DOS/PE/Section/RT_VERSION/VS_FIXEDFILEINFO 的结构化测试 PE 缓冲
    fn make_structured_pe(major: u16, minor: u16, build: u16, rev: u16, machine: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 0x600];
        write_u16(&mut buf, 0, 0x5a4d); // 'MZ'
        let pe_offset = 0x80usize;
        write_u32(&mut buf, 0x3c, pe_offset as u32);
        write_u32(&mut buf, pe_offset, 0x0000_4550); // 'PE\0\0'
        let coff = pe_offset + 4;
        write_u16(&mut buf, coff, machine);
        write_u16(&mut buf, coff + 2, 1); // NumberOfSections
        let is_pe32_plus = machine == PE_MACHINE_AMD64;
        let opt_size = if is_pe32_plus { 240usize } else { 224usize };
        write_u16(&mut buf, coff + 16, opt_size as u16);
        let opt = coff + 20;
        write_u16(&mut buf, opt, if is_pe32_plus { 0x20b } else { 0x10b });
        let data_dir_start = opt + if is_pe32_plus { 112 } else { 96 };
        write_u32(&mut buf, data_dir_start - 4, 16); // NumberOfRvaAndSizes
        write_u32(&mut buf, data_dir_start + 2 * 8, 0x2000); // Resource Dir RVA
        write_u32(&mut buf, data_dir_start + 2 * 8 + 4, 0x200); // Resource Dir Size

        let sec = opt + opt_size;
        write_u32(&mut buf, sec + 8, 0x300); // VirtualSize
        write_u32(&mut buf, sec + 12, 0x2000); // VirtualAddress
        write_u32(&mut buf, sec + 16, 0x300); // SizeOfRawData
        write_u32(&mut buf, sec + 20, 0x200); // PointerToRawData

        let rsrc = 0x200usize;
        // Level 1: RT_VERSION (ID=16)
        write_u16(&mut buf, rsrc + 14, 1);
        write_u32(&mut buf, rsrc + 16, 16);
        write_u32(&mut buf, rsrc + 20, 0x8000_0020);
        // Level 2: entry 1
        write_u16(&mut buf, rsrc + 0x20 + 14, 1);
        write_u32(&mut buf, rsrc + 0x20 + 16, 1);
        write_u32(&mut buf, rsrc + 0x20 + 20, 0x8000_0040);
        // Level 3: lang 0x0409 -> DataEntry at +0x60
        write_u16(&mut buf, rsrc + 0x40 + 14, 1);
        write_u32(&mut buf, rsrc + 0x40 + 16, 0x0409);
        write_u32(&mut buf, rsrc + 0x40 + 20, 0x60);
        // DataEntry: RVA 0x2080, size 96
        write_u32(&mut buf, rsrc + 0x60, 0x2080);
        write_u32(&mut buf, rsrc + 0x60 + 4, 96);

        let ver_off = rsrc + 0x80;
        write_u16(&mut buf, ver_off, 96);
        write_u16(&mut buf, ver_off + 2, 52);
        for (i, &ch) in b"VS_VERSION_INFO".iter().enumerate() {
            write_u16(&mut buf, ver_off + 6 + i * 2, ch as u16);
        }
        write_u16(&mut buf, ver_off + 36, 0);
        let fixed = ver_off + 40;
        write_u32(&mut buf, fixed, 0xfeef_04bd);
        write_u32(&mut buf, fixed + 4, 0x0001_0000);
        write_u32(&mut buf, fixed + 8, ((major as u32) << 16) | (minor as u32));
        write_u32(&mut buf, fixed + 12, ((build as u32) << 16) | (rev as u32));
        buf
    }

    #[test]
    fn test_pe_version_parsing_and_threshold() {
        let old_pe = make_structured_pe(14, 29, 30133, 0, PE_MACHINE_AMD64);
        let v_old = read_pe_file_version_from_bytes(&old_pe).unwrap();
        assert_eq!(
            v_old,
            PeFileInfo {
                major: 14,
                minor: 29,
                build: 30133,
                rev: 0,
                machine: PE_MACHINE_AMD64,
            }
        );
        assert!(!is_vc_runtime_version_supported(v_old));

        let min_pe = make_structured_pe(14, 40, 33810, 0, PE_MACHINE_AMD64);
        assert!(is_vc_runtime_version_supported(
            read_pe_file_version_from_bytes(&min_pe).unwrap()
        ));

        let new_pe = make_structured_pe(14, 50, 35719, 0, PE_MACHINE_AMD64);
        assert!(is_vc_runtime_version_supported(
            read_pe_file_version_from_bytes(&new_pe).unwrap()
        ));

        // x86 PE32 必须被拒判
        let x86_pe = make_structured_pe(14, 50, 35719, 0, 0x014c);
        let v_x86 = read_pe_file_version_from_bytes(&x86_pe).unwrap();
        assert!(!is_vc_runtime_version_supported(v_x86));

        // 截断节表（半残 DLL）必须返回 None
        let truncated = &new_pe[..0x400];
        assert!(read_pe_file_version_from_bytes(truncated).is_none());

        // 仅在伪造字节里塞 0xFEEF04BD 魔数（非合法 PE 结构）绝不可误判
        let mut fake_rdata = vec![0u8; 128];
        write_u32(&mut fake_rdata, 16, 0xfeef_04bd);
        write_u32(&mut fake_rdata, 20, 0x0001_0000);
        write_u32(&mut fake_rdata, 24, (14u32 << 16) | 50u32);
        assert!(read_pe_file_version_from_bytes(&fake_rdata).is_none());
    }

    #[test]
    fn test_vc_runtime_hydration_skips_old_mixed_and_copies_supported() {
        let base = std::env::temp_dir().join(format!("ff_vcrt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let old_src = base.join("old_sys32");
        let mixed_src = base.join("mixed_src");
        let good_src = base.join("good_omni");
        let target = base.join("llama_engine");
        std::fs::create_dir_all(&old_src).unwrap();
        std::fs::create_dir_all(&mixed_src).unwrap();
        std::fs::create_dir_all(&good_src).unwrap();
        std::fs::create_dir_all(&target).unwrap();

        let old_bytes = make_structured_pe(14, 29, 30133, 0, PE_MACHINE_AMD64);
        let good_bytes = make_structured_pe(14, 50, 35719, 0, PE_MACHINE_AMD64);
        for dll in VCRT_CORE_DLLS {
            std::fs::write(old_src.join(dll), &old_bytes).unwrap();
            std::fs::write(mixed_src.join(dll), &good_bytes).unwrap();
            std::fs::write(good_src.join(dll), &good_bytes).unwrap();
        }
        // 混装：msvcp140.dll 为 14.50，但 msvcp140_1.dll 为 14.29 -> 必须整套拒判
        std::fs::write(mixed_src.join("msvcp140_1.dll"), &old_bytes).unwrap();
        std::fs::write(good_src.join("msvcp140_2.dll"), &good_bytes).unwrap();

        // 仅提供旧版或混装候选时必须拒绝
        assert!(
            ensure_vc_runtime_in_dir_from_candidates(&target, &[old_src.clone(), mixed_src.clone()])
                .is_err()
        );

        // 混入旧版/混装与合法新版候选时跳过非法源、采纳合法源并完成水合
        let hydrated = ensure_vc_runtime_in_dir_from_candidates(
            &target,
            &[old_src, mixed_src, good_src.clone()],
        )
        .unwrap();
        assert!(hydrated);
        assert!(dir_has_supported_vc_runtime(&target));
        assert!(target.join("msvcp140_2.dll").exists());

        // 二次调用命中快速路径，返回 false
        let second = ensure_vc_runtime_in_dir_from_candidates(&target, &[good_src]).unwrap();
        assert!(!second);

        let _ = std::fs::remove_dir_all(&base);
    }
}


