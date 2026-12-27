// engine/process_guard.rs
// llama-server 子进程守护器
// 功能：事件驱动进程生命周期管理（Windows Job Object + 无环锁序）+ 实时 stderr/stdout 监控 + 增量日志环形缓冲 + 错误结构化分类

use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, watch, Mutex};
use tracing::{debug, info, warn};

use crate::hardware::{DowngradeReason, DriverComplianceService};

use super::log_store::RuntimeLogStore;
use super::scheduler::InstalledEngine;

/// 进程状态
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessStatus {
    Starting,
    Running,
    Failed,
    Stopped,
}

/// 结构化进程错误
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProcessError {
    pub kind: DowngradeReason,
    pub message: String,
    pub raw: String,
}

/// 进程输出事件
#[derive(Debug, Clone)]
pub enum ProcessEvent {
    Ready,
    FatalError(ProcessError),
    /// 子进程已退出（供事件驱动崩溃看门狗立即唤醒，无需定时轮询）
    Exited,
    Log(String),
}

/// 单条增量日志条目（S6 增量协议：`seq` 在锁内严格单调递增，<= 2^53 - 1）
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LogEntry {
    pub seq: u64,
    pub line: String,
}

/// 增量日志快照（供 `GET /api/engine/logs` 统一判定增量或全量回退）
#[derive(Debug, Clone)]
pub struct LogSnapshot {
    pub entries: Vec<LogEntry>,
    /// 当前已分配最大序号（空缓冲为 0）
    pub next_seq: u64,
    /// 当前内存环中保留的最老序号（空缓冲约定等于 `next_seq`）
    pub oldest_retained: u64,
    /// 跨进程唯一 epoch 字符串（清空或重启后必变，序列化为 JSON 字符串防 JS 53 位精度丢失）
    pub epoch: String,
}

/// 子进程停止/回收三态报告（严禁将强杀伪造为已回收）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopOutcome {
    /// 是否已向目标子进程发出终止信号（或进程已退出）
    pub terminated: bool,
    /// `child.wait()` 是否已真正返回并完成 OS 回收
    pub reaped: bool,
    /// stdout / stderr 异步管道是否已排空至 EOF
    pub pipes_drained: bool,
    /// 本次确实完成 OS 回收的 PID（未真正 reap 时为 None，严禁伪造）
    pub reaped_pid: Option<u32>,
}

/// 内存环形日志缓冲上限（行）。与落盘文件互不影响：文件保留更长历史。
pub(crate) const LOG_BUFFER_CAPACITY: usize = 2000;

/// 跨进程 epoch 种子递增器（确保同进程内多个 ProcessGuard 实例也拥有不同初始 epoch）
static EPOCH_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

fn initial_epoch_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let pid = std::process::id() as u64;
    let inst = EPOCH_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    // 保证非零且跨进程/跨实例唯一；序列化为十进制字符串规避 JS 53 位精度限制
    let seed = nanos ^ pid.rotate_left(21) ^ inst.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if seed == 0 { 1 } else { seed }
}

struct LogRingState {
    entries: VecDeque<LogEntry>,
    next_seq: u64,
    epoch_num: u64,
    epoch: String,
}

impl LogRingState {
    fn new() -> Self {
        let epoch_num = initial_epoch_seed();
        Self {
            entries: VecDeque::with_capacity(LOG_BUFFER_CAPACITY),
            next_seq: 0,
            epoch_num,
            epoch: epoch_num.to_string(),
        }
    }

    fn push(&mut self, line: String) {
        // 严格单调递增（在环锁内分配）
        self.next_seq = self.next_seq.saturating_add(1);
        if self.entries.len() >= LOG_BUFFER_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(LogEntry {
            seq: self.next_seq,
            line,
        });
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.next_seq = 0;
        self.epoch_num = self.epoch_num.wrapping_add(1);
        if self.epoch_num == 0 {
            self.epoch_num = 1;
        }
        self.epoch = self.epoch_num.to_string();
    }

    fn snapshot(&self) -> LogSnapshot {
        let oldest_retained = self
            .entries
            .front()
            .map(|e| e.seq)
            .unwrap_or(self.next_seq);
        LogSnapshot {
            entries: self.entries.iter().cloned().collect(),
            next_seq: self.next_seq,
            oldest_retained,
            epoch: self.epoch.clone(),
        }
    }

    /// 倒序抽取 `[stderr] ` 行并按 Unicode 标量值安全保留末尾 `<= max_chars` 字符（零重复缓冲）
    fn stderr_tail(&self, max_chars: usize) -> Option<String> {
        if max_chars == 0 {
            return None;
        }

        let mut selected_rev: Vec<String> = Vec::new();
        let mut used_chars: usize = 0;

        for entry in self.entries.iter().rev() {
            let Some(stripped) = entry.line.strip_prefix("[stderr] ") else {
                continue;
            };
            let content = stripped.trim();
            if content.is_empty() {
                continue;
            }

            let sep_chars = if selected_rev.is_empty() { 0 } else { 1 };
            if used_chars + sep_chars >= max_chars {
                break;
            }
            let remaining = max_chars - used_chars - sep_chars;
            let content_chars = content.chars().count();

            if content_chars <= remaining {
                selected_rev.push(content.to_string());
                used_chars += sep_chars + content_chars;
            } else {
                selected_rev.push(take_tail_chars(content, content_chars, remaining));
                break;
            }
        }

        if selected_rev.is_empty() {
            return None;
        }
        selected_rev.reverse();
        Some(selected_rev.join("\n"))
    }
}

/// 按 Unicode 标量值安全截取字符串末尾 `<= max_chars` 字符（严禁字节下标切片防多字节中文 panic）
fn take_tail_chars(s: &str, total_chars: usize, max_chars: usize) -> String {
    if total_chars <= max_chars {
        return s.to_string();
    }
    s.chars().skip(total_chars - max_chars).collect()
}

/// 从结构化错误消息中提取稳定错误码（供 `EngineStatus.last_error_code` 透传与指纹去重）
pub(crate) fn derive_error_code(message: &str) -> String {
    if let Some((_, rest)) = message.split_once("[I18N:") {
        if let Some(close_idx) = rest.find(']') {
            let inner = &rest[..close_idx];
            let key_end = inner.find('|').unwrap_or(inner.len());
            let key = inner[..key_end].trim();
            if !key.is_empty()
                && key.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
                })
            {
                return key.to_string();
            }
        }
    }

    if let Some((prefix, rest)) = message.split_once(':') {
        let candidate = prefix.trim();
        let after_colon_is_path = rest.starts_with('/') || rest.starts_with('\\');
        let starts_with_alpha = candidate.bytes().next().is_some_and(|b| b.is_ascii_alphabetic());
        let valid_chars = candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let is_screaming_code = candidate
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        let is_snake_code = candidate.contains('_');
        if !after_colon_is_path
            && candidate.len() >= 3
            && candidate.len() <= 64
            && starts_with_alpha
            && valid_chars
            && (is_screaming_code || is_snake_code)
        {
            return candidate.to_string();
        }
    }

    "ENGINE_ERROR".to_string()
}

/// 监控协程控制指令
#[derive(Debug, Clone, Copy)]
enum MonitorControl {
    StopGracefully,
    KillNow,
}

/// 监控协程退出回报
#[derive(Debug, Clone, Copy)]
struct ExitReport {
    reaped: bool,
}

/// Windows CreateProcess 标志：以挂起主线程方式拉起子进程，确保先入 Job Object 再恢复执行
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// 进程注册表 5 态生命周期（`reserved → spawned → terminating → reaped` / `spawn_failed`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLifecycleState {
    Reserved,
    Spawned,
    Terminating,
    Reaped,
    SpawnFailed,
}

/// 持有引用保护的 Windows 进程句柄（挂起态打开，回收后 Drop 关闭，彻底免疫 PID 复用误杀）
#[cfg(windows)]
pub(crate) struct OwnedProcessHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for OwnedProcessHandle {}
#[cfg(windows)]
unsafe impl Sync for OwnedProcessHandle {}

#[cfg(windows)]
impl OwnedProcessHandle {
    fn open(pid: u32) -> Option<Self> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };
        if pid == 0 {
            return None;
        }
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(OwnedProcessHandle(h))
            }
        }
    }

    fn terminate(&self) -> bool {
        use windows_sys::Win32::System::Threading::TerminateProcess;
        unsafe { TerminateProcess(self.0, 1) != 0 }
    }
}

#[cfg(windows)]
impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// 恢复指定 PID 下所有挂起线程（配合 `CREATE_SUSPENDED → AssignProcessToJobObject → ResumeThread`）
#[cfg(windows)]
fn resume_process_threads(pid: u32) -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    if pid == 0 {
        return 0;
    }

    let mut resumed = 0usize;
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }

        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let th = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !th.is_null() && th != INVALID_HANDLE_VALUE {
                        let prev = ResumeThread(th);
                        if prev != u32::MAX {
                            resumed += 1;
                        }
                        CloseHandle(th);
                    }
                }
                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    resumed
}

// @pitfall: 必须通过自注册 ProcessRegistry 统一托管全部子进程并在 Windows 上先 CREATE_SUSPENDED 入 Job 再 ResumeThread | 禁改后果：手工罗列 guard 清单易漏杀 translation_guard 导致显存永久僵尸占用，先 spawn 后绑 Job 存在孙进程逃逸窗口 | 详见 docs/specs/unified-ram-vram-arbiter-and-scheduling-spec.md §3.4.3 / §6.4
struct RegistryEntry {
    slot: &'static str,
    generation: u64,
    state: ProcessLifecycleState,
    pid: u32,
    #[cfg(windows)]
    job_handle: Option<Arc<OwnedJobHandle>>,
    #[cfg(windows)]
    proc_handle: Option<Arc<OwnedProcessHandle>>,
}

/// 自注册 RAII 进程注册表：从结构上消灭手工枚举 guard 漏杀与 PID 复用误杀
pub struct ProcessRegistry {
    guards: StdMutex<Vec<(&'static str, std::sync::Weak<ProcessGuard>)>>,
    entries: StdMutex<std::collections::HashMap<u64, RegistryEntry>>,
    next_entry_id: AtomicU64,
}

impl ProcessRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            guards: StdMutex::new(Vec::new()),
            entries: StdMutex::new(std::collections::HashMap::new()),
            next_entry_id: AtomicU64::new(1),
        })
    }

    pub fn register_guard(&self, slot: &'static str, guard: &Arc<ProcessGuard>) {
        let mut guards = self.guards.lock().unwrap_or_else(|e| e.into_inner());
        guards.retain(|(_, w)| w.strong_count() > 0);
        guards.push((slot, Arc::downgrade(guard)));
    }

    pub fn reserve(&self, slot: &'static str, generation: u64) -> u64 {
        let id = self.next_entry_id.fetch_add(1, Ordering::SeqCst);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(
            id,
            RegistryEntry {
                slot,
                generation,
                state: ProcessLifecycleState::Reserved,
                pid: 0,
                #[cfg(windows)]
                job_handle: None,
                #[cfg(windows)]
                proc_handle: None,
            },
        );
        id
    }

    pub fn mark_spawned(
        &self,
        entry_id: u64,
        pid: u32,
        #[cfg(windows)] job_handle: Option<Arc<OwnedJobHandle>>,
        #[cfg(windows)] proc_handle: Option<Arc<OwnedProcessHandle>>,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&entry_id) {
            entry.pid = pid;
            entry.state = ProcessLifecycleState::Spawned;
            #[cfg(windows)]
            {
                entry.job_handle = job_handle;
                entry.proc_handle = proc_handle;
            }
        }
    }

    pub fn mark_spawn_failed(&self, entry_id: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut entry) = entries.remove(&entry_id) {
            entry.state = ProcessLifecycleState::SpawnFailed;
        }
    }

    pub fn mark_terminating(&self, entry_id: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&entry_id) {
            entry.state = ProcessLifecycleState::Terminating;
        }
    }

    pub fn mark_reaped(&self, entry_id: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut entry) = entries.remove(&entry_id) {
            entry.state = ProcessLifecycleState::Reaped;
        }
    }

    /// 锁外快照遍历全量强杀：覆蓋所有自注册 ProcessGuard 及仍在途的句柄条目
    pub fn force_kill_all_sync(&self) {
        let live_guards: Vec<Arc<ProcessGuard>> = {
            let mut guards = self.guards.lock().unwrap_or_else(|e| e.into_inner());
            let mut live = Vec::with_capacity(guards.len());
            guards.retain(|(_, weak)| {
                if let Some(g) = weak.upgrade() {
                    live.push(g);
                    true
                } else {
                    false
                }
            });
            live
        };

        for guard in &live_guards {
            guard.force_kill_sync();
        }

        // 兜底强杀处于 spawn → attach 间隙中的活跃句柄条目（锁外执行）
        #[cfg(windows)]
        let entry_kills: Vec<(u32, Option<Arc<OwnedJobHandle>>, Option<Arc<OwnedProcessHandle>>)> = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .values_mut()
                .filter(|e| matches!(e.state, ProcessLifecycleState::Spawned | ProcessLifecycleState::Terminating))
                .map(|e| {
                    e.state = ProcessLifecycleState::Terminating;
                    (e.pid, e.job_handle.clone(), e.proc_handle.clone())
                })
                .collect()
        };
        #[cfg(windows)]
        for (pid, job, proc_h) in entry_kills {
            let killed = job.as_ref().map(|j| j.terminate()).unwrap_or(false)
                || proc_h.as_ref().map(|p| p.terminate()).unwrap_or(false);
            if !killed && pid > 0 {
                let _ = terminate_pid_sync(pid);
            }
        }

        #[cfg(not(windows))]
        let entry_pids: Vec<u32> = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .values_mut()
                .filter(|e| matches!(e.state, ProcessLifecycleState::Spawned | ProcessLifecycleState::Terminating))
                .map(|e| {
                    e.state = ProcessLifecycleState::Terminating;
                    e.pid
                })
                .collect()
        };
        #[cfg(not(windows))]
        for pid in entry_pids {
            if pid > 0 {
                let _ = terminate_pid_sync(pid);
            }
        }
    }

    /// 锁外快照遍历刷盘全部自注册 ProcessGuard 日志
    pub fn flush_all_logs_sync(&self, timeout: Duration) -> bool {
        let live_guards: Vec<Arc<ProcessGuard>> = {
            let guards = self.guards.lock().unwrap_or_else(|e| e.into_inner());
            guards.iter().filter_map(|(_, w)| w.upgrade()).collect()
        };
        let mut all_ok = true;
        for guard in &live_guards {
            all_ok &= guard.flush_logs(timeout);
        }
        all_ok
    }

    pub fn registered_guard_count(&self) -> usize {
        let guards = self.guards.lock().unwrap_or_else(|e| e.into_inner());
        guards.iter().filter(|(_, w)| w.strong_count() > 0).count()
    }

    pub fn active_entry_count(&self) -> usize {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.len()
    }

    pub fn entry_state(&self, entry_id: u64) -> Option<ProcessLifecycleState> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(&entry_id).map(|e| e.state)
    }

    pub fn registered_slots(&self) -> Vec<&'static str> {
        let guards = self.guards.lock().unwrap_or_else(|e| e.into_inner());
        guards
            .iter()
            .filter(|(_, w)| w.strong_count() > 0)
            .map(|(slot, _)| *slot)
            .collect()
    }
}

/// 每代次独占的 Windows Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）
///
/// 随 `RunningProcess` 代次管理：关闭或终结本代次 Job 不会影响其他并发 Worker。
#[cfg(windows)]
pub(crate) struct OwnedJobHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for OwnedJobHandle {}
#[cfg(windows)]
unsafe impl Sync for OwnedJobHandle {}

#[cfg(windows)]
impl OwnedJobHandle {
    /// 先创建配置好 `KILL_ON_JOB_CLOSE` 的空 Job Object，供 `CREATE_SUSPENDED` 后立即绑定
    fn create_empty() -> Option<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() || job == INVALID_HANDLE_VALUE {
                warn!("创建代次 Windows Job Object 失败，回退句柄/PID 强杀");
                return None;
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set_ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set_ok == 0 {
                warn!("配置代次 Windows Job Object KILL_ON_JOB_CLOSE 失败，回退句柄/PID 强杀");
                CloseHandle(job);
                return None;
            }

            Some(OwnedJobHandle(job))
        }
    }

    fn assign_pid(&self, pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        if pid == 0 {
            return false;
        }
        unsafe {
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() || proc_handle == INVALID_HANDLE_VALUE {
                warn!(
                    "打开子进程 pid={} 句柄失败，无法绑定代次 Job Object，平滑回退句柄/PID 强杀",
                    pid
                );
                return false;
            }
            let assign_ok = AssignProcessToJobObject(self.0, proc_handle);
            CloseHandle(proc_handle);
            if assign_ok == 0 {
                warn!(
                    "AssignProcessToJobObject(pid={}) 失败，平滑回退句柄/PID 强杀",
                    pid
                );
                return false;
            }
            debug!("已将子进程 pid={} 绑定至代次 Windows Job Object (KILL_ON_JOB_CLOSE)", pid);
            true
        }
    }

    fn create_and_assign(pid: u32) -> Option<Self> {
        let job = Self::create_empty()?;
        if job.assign_pid(pid) {
            Some(job)
        } else {
            None
        }
    }

    /// 同步终结整个代次 Job Object 内的进程树（严禁阻塞 wait）
    fn terminate(&self) -> bool {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        unsafe { TerminateJobObject(self.0, 1) != 0 }
    }
}

#[cfg(windows)]
impl Drop for OwnedJobHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// 同步强杀单个 PID（仅在锁内短暂调用，严禁 wait/I/O）
fn terminate_pid_sync(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return false;
            }
            let ok = TerminateProcess(handle, 1) != 0;
            CloseHandle(handle);
            ok
        }
    }
    #[cfg(not(windows))]
    {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) == 0 }
    }
}

/// 当前运行中子进程的轻量句柄（存放在 `std::sync::Mutex` 内，锁内仅做字段读写与同步强杀）
struct RunningProcess {
    generation: u64,
    pid: u32,
    registry_entry_id: Option<u64>,
    ctrl_tx: mpsc::UnboundedSender<MonitorControl>,
    exit_rx: watch::Receiver<Option<ExitReport>>,
    stdout_done_rx: watch::Receiver<bool>,
    stderr_done_rx: watch::Receiver<bool>,
    #[cfg(windows)]
    job_handle: Option<Arc<OwnedJobHandle>>,
    #[cfg(windows)]
    proc_handle: Option<Arc<OwnedProcessHandle>>,
}

impl RunningProcess {
    /// 锁内同步强杀当前代次子进程（优先 Windows Job Object → 句柄强杀，失败回退 PID 强杀）
    fn kill_sync(&self) -> bool {
        #[cfg(windows)]
        {
            if let Some(ref job) = self.job_handle {
                if job.terminate() {
                    return true;
                }
            }
            if let Some(ref proc_h) = self.proc_handle {
                if proc_h.terminate() {
                    return true;
                }
            }
        }
        terminate_pid_sync(self.pid)
    }
}

/// Windows NTSTATUS / Unix 信号退出码常量（跨平台权威归因）
const WIN_STATUS_ILLEGAL_INSTRUCTION: i32 = 0xC000_001D_u32 as i32;
const WIN_STATUS_DLL_NOT_FOUND: i32 = 0xC000_0135_u32 as i32;
const WIN_STATUS_ENTRYPOINT_NOT_FOUND: i32 = 0xC000_0139_u32 as i32;
const UNIX_SIGILL_SIGNAL: i32 = 4;
const LINUX_SIGILL_EXIT_CODE: i32 = 132;

/// 退出码无特定归因时等待同代 `stderr` 管道排空的上限
const STDERR_DRAIN_WAIT_TIMEOUT: Duration = Duration::from_millis(80);
/// `stop()` 等待 stdout/stderr 管道排空至 EOF 的有界上限
const PIPE_DRAIN_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

/// 格式化子进程退出状态（避免把 Rust `{:?}` 原始 `ExitStatus(ExitStatus(1))` 暴露到用户错误详情）
pub(crate) fn format_exit_status_detail(code: Option<i32>, signal: Option<i32>) -> String {
    if let Some(c) = code {
        format!("exit code {}", c)
    } else if let Some(sig) = signal {
        format!("signal {}", sig)
    } else {
        "unknown".to_string()
    }
}

/// 跨平台 OS 退出码/信号权威归因
pub(crate) fn classify_exit_status(
    code: Option<i32>,
    signal: Option<i32>,
) -> Option<(DowngradeReason, &'static str)> {
    if signal == Some(UNIX_SIGILL_SIGNAL)
        || matches!(
            code,
            Some(WIN_STATUS_ILLEGAL_INSTRUCTION) | Some(LINUX_SIGILL_EXIT_CODE)
        )
    {
        return Some((
            DowngradeReason::CpuInstructionUnsupported,
            "[I18N:GUARD_ILLEGAL_INSTRUCTION]",
        ));
    }
    if matches!(
        code,
        Some(WIN_STATUS_DLL_NOT_FOUND) | Some(WIN_STATUS_ENTRYPOINT_NOT_FOUND)
    ) {
        return Some((DowngradeReason::DllMissing, "[I18N:GUARD_MISSING_DLL]"));
    }
    None
}

/// 根据进程生命周期状态决定 `DriverComplianceService::classify_error` 命中后的处置动作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StderrClassifiedAction {
    /// 启动期命中：立即置 Failed + mark_non_compliant + FatalError
    FailStartup,
    /// 运行期命中（非 DllMissing）：不改状态，写入同代诊断槽，仅在进程真实退出时回填
    RecordRunningDiagnostic,
    /// 忽略（Running 态的 DllMissing，或 Stopped/Failed 态）
    Ignore,
}

pub(crate) fn decide_stderr_classified_action(
    reason: &DowngradeReason,
    current_status: ProcessStatus,
) -> StderrClassifiedAction {
    match current_status {
        ProcessStatus::Starting => StderrClassifiedAction::FailStartup,
        ProcessStatus::Running => {
            if matches!(reason, DowngradeReason::DllMissing) {
                StderrClassifiedAction::Ignore
            } else {
                StderrClassifiedAction::RecordRunningDiagnostic
            }
        }
        ProcessStatus::Stopped | ProcessStatus::Failed => StderrClassifiedAction::Ignore,
    }
}

/// 进程异常退出时是否允许将当前引擎二进制标记为不合规。
///
/// @pitfall: 进程进入 `ProcessStatus::Running` 后才崩溃说明二进制与驱动已通过启动与加载校验，
/// 运行期崩溃严禁调用 `mark_non_compliant` 拉黑当前引擎（否则单引擎用户会被永久锁死为 `ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE`）
pub(crate) fn should_mark_non_compliant_on_exit(
    was_running: bool,
    reason: &DowngradeReason,
) -> bool {
    !was_running && reason.is_engine_incompatibility()
}

/// 同代运行期诊断槽提取辅助函数（仅当 `diag_gen == my_gen` 时生效）
pub(crate) fn take_matching_diagnostic(
    slot: &mut Option<(u64, DowngradeReason, String)>,
    my_gen: u64,
) -> Option<(DowngradeReason, String)> {
    match slot.take() {
        Some((diag_gen, reason, msg)) if diag_gen == my_gen => Some((reason, msg)),
        _ => None,
    }
}

/// 判定子进程退出是否属于「意外崩溃」
fn is_unexpected_exit(my_generation: u64, current_generation: u64, shutting_down: bool) -> bool {
    my_generation == current_generation && !shutting_down
}

/// 进程守护器（单实例，单进程）
pub struct ProcessGuard {
    compliance: Arc<DriverComplianceService>,
    /// 外部生命周期串行锁：仅串行 `start()` / `stop()` / `terminate_and_reap()`；
    /// 后台监控协程严禁获取本锁，内部采用 `_locked` 辅助防重入，确保彻底无环锁序。
    lifecycle: Mutex<()>,
    /// 当前运行态句柄（同步锁，锁内仅做字段读写与同步强杀，严禁 wait/网络/磁盘 I/O）
    running: Arc<StdMutex<Option<RunningProcess>>>,
    /// 进程状态
    status: Arc<Mutex<ProcessStatus>>,
    /// 最近一次错误信息（供 UI 详细展示失败原因）
    last_error: Arc<Mutex<Option<String>>>,
    /// 最近一次结构化错误码（与 `last_error` 同宿主，用于状态快照透传与指纹去重）
    last_error_code: Arc<Mutex<Option<String>>>,
    /// 运行期非致命 stderr 诊断槽 `(generation, reason, friendly_msg)`
    last_stderr_diagnostic: Arc<Mutex<Option<(u64, DowngradeReason, String)>>>,
    /// 是否正在关闭
    shutting_down: Arc<AtomicBool>,
    /// 生命周期代次：每次 start / stop 递增
    generation: Arc<AtomicU64>,
    /// 子进程是否属于「意外退出」（区别于启动前校验失败）
    crashed: Arc<AtomicBool>,
    /// 事件广播（通知调用方进程状态变化）
    event_tx: broadcast::Sender<ProcessEvent>,
    /// 当前引擎（用于错误回调时标记不合规）
    current_engine: Mutex<Option<InstalledEngine>>,
    /// 环形内存日志缓冲区（带严格单调 seq 与跨进程唯一字符串 epoch）
    log_buffer: Arc<Mutex<LogRingState>>,
    /// 日志落盘存储（可选，异步批量刷盘）
    log_store: Option<Arc<RuntimeLogStore>>,
    /// 所属槽位名（用于 ProcessRegistry 自注册标识）
    slot_name: &'static str,
    /// 可选全局/协调器级自注册进程表
    registry: Option<Arc<ProcessRegistry>>,
}

impl ProcessGuard {
    pub fn new(compliance: Arc<DriverComplianceService>) -> Arc<Self> {
        Self::new_with_log_dir(compliance, None)
    }

    /// 构造并绑定日志目录。
    ///
    /// `log_dir` 下的 `runtime.log` 会以 append 方式持久化子进程输出；构造时还会把
    /// 文件尾部（上一次会话，含崩溃现场）回灌进内存缓冲，使 UI 重启后仍能看到历史。
    pub fn new_with_log_dir(
        compliance: Arc<DriverComplianceService>,
        log_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::build_internal("unnamed", None, compliance, log_dir)
    }

    /// 构造并自动登记至 `ProcessRegistry`，确保 `force_kill_all_sync` / `flush_all_logs_sync` 永不遗漏
    pub fn new_registered(
        slot_name: &'static str,
        registry: Arc<ProcessRegistry>,
        compliance: Arc<DriverComplianceService>,
        log_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let guard = Self::build_internal(slot_name, Some(registry.clone()), compliance, log_dir);
        registry.register_guard(slot_name, &guard);
        guard
    }

    fn build_internal(
        slot_name: &'static str,
        registry: Option<Arc<ProcessRegistry>>,
        compliance: Arc<DriverComplianceService>,
        log_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(128);
        let log_buffer = Arc::new(Mutex::new(LogRingState::new()));
        let log_store = log_dir
            .as_deref()
            .and_then(RuntimeLogStore::open)
            .map(Arc::new);

        // 回灌上一轮日志：崩溃后重启，界面第一眼就能看到崩溃前的最后一段输出
        if let Some(store) = &log_store {
            match log_buffer.try_lock() {
                Ok(mut ring) => {
                    for line in store.read_tail(LOG_BUFFER_CAPACITY) {
                        ring.push(line);
                    }
                    // 会话分隔行同步进内存，避免「文件里有、界面没有」
                    ring.push(store.append_marker("引擎进程启动"));
                }
                Err(_) => {
                    store.append_marker("引擎进程启动");
                }
            }
        }

        Arc::new(ProcessGuard {
            compliance,
            lifecycle: Mutex::new(()),
            running: Arc::new(StdMutex::new(None)),
            status: Arc::new(Mutex::new(ProcessStatus::Stopped)),
            last_error: Arc::new(Mutex::new(None)),
            last_error_code: Arc::new(Mutex::new(None)),
            last_stderr_diagnostic: Arc::new(Mutex::new(None)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            crashed: Arc::new(AtomicBool::new(false)),
            event_tx,
            current_engine: Mutex::new(None),
            log_buffer,
            log_store,
            slot_name,
            registry,
        })
    }

    /// 内部安全加锁 `running`（poison 时通过 `into_inner()` 恢复，永不 panic）
    fn lock_running(&self) -> std::sync::MutexGuard<'_, Option<RunningProcess>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 订阅进程事件
    pub fn subscribe(&self) -> broadcast::Receiver<ProcessEvent> {
        self.event_tx.subscribe()
    }

    /// 获取历史日志列表（向下兼容旧接口）
    pub async fn get_logs(&self) -> Vec<String> {
        let guard = self.log_buffer.lock().await;
        guard.entries.iter().map(|e| e.line.clone()).collect()
    }

    /// 获取增量日志快照（S6 协议：`entries` / `next_seq` / `oldest_retained` / 字符串 `epoch`）
    pub async fn get_logs_snapshot(&self) -> LogSnapshot {
        let guard = self.log_buffer.lock().await;
        guard.snapshot()
    }

    /// 复用既有 `LogRingState` 只读提取末尾 `<= max_chars` 字符的 `[stderr] ` 尾日志
    pub async fn last_stderr_tail(&self, max_chars: usize) -> Option<String> {
        let guard = self.log_buffer.lock().await;
        guard.stderr_tail(max_chars)
    }

    /// 清空日志（内存缓冲 + 落盘文件，仅响应用户显式操作）
    pub async fn clear_logs(&self) {
        {
            let mut guard = self.log_buffer.lock().await;
            guard.clear();
        }
        if let Some(store) = &self.log_store {
            store.clear();
        }
        debug!("llama.cpp 运行时日志已清空");
    }

    /// 向缓冲区写入一条日志，并异步投递落盘（落盘失败静默降级）
    pub(crate) async fn append_log(&self, line: String) {
        {
            let mut guard = self.log_buffer.lock().await;
            guard.push(line.clone());
        }
        if let Some(store) = &self.log_store {
            store.append(&line);
        }
    }

    /// 有界刷盘运行时日志（供优雅停机编排器调用）
    pub fn flush_logs(&self, timeout: Duration) -> bool {
        self.log_store
            .as_ref()
            .map(|s| matches!(s.flush(timeout), crate::app_log::FlushResult::Flushed(_)))
            .unwrap_or(true)
    }

    /// 日志文件路径（未启用落盘时为 None）
    pub fn log_file_path(&self) -> Option<PathBuf> {
        self.log_store.as_ref().map(|s| s.path().to_path_buf())
    }

    /// 同步强杀当前代次子进程（供 `Drop`、S5 5s 硬看门狗与 runtime 关闭回退路径调用）
    ///
    /// - 仅短暂持有 `std::sync::Mutex`（poison 时 `into_inner()`），严禁 wait/I/O；
    /// - 严禁调用无差别 `kill_stale_llama_servers(None)`。
    pub fn force_kill_sync(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        let guard = self.lock_running();
        if let Some(ref rp) = *guard {
            if let (Some(ref reg), Some(entry_id)) = (&self.registry, rp.registry_entry_id) {
                reg.mark_terminating(entry_id);
            }
            let _ = rp.kill_sync();
        }
    }

    /// 启动 llama-server 子进程
    pub async fn start(
        self: &Arc<Self>,
        engine: &InstalledEngine,
        args: &[String],
        env_extras: &[(&str, &str)],
    ) -> Result<()> {
        let _lifecycle_guard = self.lifecycle.lock().await;

        // 1. 严格单例保障：如果内部已有存活的旧子进程，先在持有 lifecycle 锁下执行内部 _locked 停止。
        //    若旧子进程已经退出（running 为 None），无需写入误导性的「上层请求停止」日志。
        let has_active = { self.lock_running().is_some() };
        if has_active {
            let _ = self
                .stop_or_kill_locked(MonitorControl::StopGracefully, Duration::from_secs(5), true)
                .await;
        }

        // 2. 启动前系统级孤儿进程清场：只终结「父进程已退出」的 llama-server.exe，
        //    绝不碰其他仍存活宿主正在服务的推理进程（多实例并存时也不会互相残杀）
        let cleaned = crate::win_proc::kill_stale_llama_servers(None);
        if cleaned > 0 {
            info!("启动前清理了 {} 个残留的 llama-server 孤儿进程", cleaned);
        }

        // 3. 开启新代次：必须在 stop 之后取，stop 自身也会推进代次
        let my_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        // 新一轮启动，清掉上一次的崩溃标记与运行期诊断槽
        self.crashed.store(false, Ordering::SeqCst);
        {
            let mut diag = self.last_stderr_diagnostic.lock().await;
            *diag = None;
        }

        // 更新状态并在进入 Starting 时按锁序同步清零历史错误与错误码
        {
            let mut status = self.status.lock().await;
            *status = ProcessStatus::Starting;
            let mut err = self.last_error.lock().await;
            *err = None;
            let mut code = self.last_error_code.lock().await;
            *code = None;
        }
        {
            let mut cur = self.current_engine.lock().await;
            *cur = Some(engine.clone());
        }
        self.shutting_down.store(false, Ordering::SeqCst);

        debug!(
            "启动 llama-server: {:?} {}",
            engine.binary_path,
            args.join(" ")
        );

        // 构建环境变量（注入 bin 目录到 PATH 以加载 DLL）
        let engine_dir = engine.binary_path.parent().unwrap_or(&engine.binary_path);
        let engine_dir_str = engine_dir.to_string_lossy().to_string();

        // Windows App-Local VC++ 14.40+ 运行库水合
        let engine_dir_owned = engine_dir.to_path_buf();
        match tokio::task::spawn_blocking(move || {
            crate::win_proc::ensure_vc_runtime_for_dir(&engine_dir_owned)
        })
        .await
        {
            Ok(Err(e)) => warn!("llama-server 目录 VC++ 运行库水合失败（继续尝试启动）: {}", e),
            Err(e) => warn!("llama-server 目录 VC++ 运行库水合任务异常（继续尝试启动）: {}", e),
            Ok(Ok(_)) => {}
        }

        let mut cmd = Command::new(&engine.binary_path);
        cmd.args(args);

        // 句柄被 drop 时强制终止子进程，杜绝 panic 或异常时孤儿泄漏
        cmd.kill_on_drop(true);

        // 记录完整的启动指令行到日志缓冲区，供前端日志查看器实时查看
        let full_launch_cmd = format!("[cmd] {:?} {}", engine.binary_path, args.join(" "));
        self.append_log(full_launch_cmd.clone()).await;
        let _ = self.event_tx.send(ProcessEvent::Log(full_launch_cmd));

        // 注入 PATH（Windows DLL 加载关键）
        let path_key = if cfg!(windows) { "Path" } else { "PATH" };
        let sep = if cfg!(windows) { ";" } else { ":" };
        let original_path = std::env::var(path_key).unwrap_or_default();
        cmd.env(path_key, format!("{}{}{}", engine_dir_str, sep, original_path));

        // Linux：注入 LD_LIBRARY_PATH
        #[cfg(target_os = "linux")]
        {
            let orig_ld = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            cmd.env("LD_LIBRARY_PATH", format!("{}:{}", engine_dir_str, orig_ld));
        }

        // 额外环境变量
        for (k, v) in env_extras {
            cmd.env(k, v);
        }

        // 标准环境
        cmd.env("WER_DONT_SHOW_UI", "1")
            .env("LANG", "en_US.UTF-8")
            .env("LC_ALL", "en_US.UTF-8");

        // 捕获 stdout / stderr
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        // 1) 先在 ProcessRegistry 占位（reserved → spawned / spawn_failed），再拉起子进程
        let entry_id = self
            .registry
            .as_ref()
            .map(|reg| reg.reserve(self.slot_name, my_gen));

        // 2) Windows 端：先建空 Job Object，再以 CREATE_NO_WINDOW | CREATE_SUSPENDED 挂起拉起，
        //    立即 AssignProcessToJobObject 后无条件 ResumeThread（Assign 失败时也必须 Resume，严禁永久挂起）。
        #[cfg(windows)]
        let (child, pre_job_handle, pre_proc_handle) = {
            let pending_job = OwnedJobHandle::create_empty().map(Arc::new);
            cmd.creation_flags(crate::win_proc::CREATE_NO_WINDOW | CREATE_SUSPENDED);
            let mut spawned = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    if let (Some(reg), Some(eid)) = (&self.registry, entry_id) {
                        reg.mark_spawn_failed(eid);
                    }
                    return Err(anyhow!("[I18N:GUARD_SPAWN_FAILED|detail={}]", e));
                }
            };
            let pid = spawned.id().unwrap_or(0);
            let proc_handle = OwnedProcessHandle::open(pid).map(Arc::new);
            let assigned_job = match pending_job {
                Some(job) if pid > 0 && job.assign_pid(pid) => Some(job),
                Some(_) => {
                    warn!(
                        "CREATE_SUSPENDED 后 AssignProcessToJobObject(pid={}) 失败，将继续 ResumeThread 并回退句柄/PID 强杀",
                        pid
                    );
                    None
                }
                None => None,
            };
            // 无条件恢复主线程：无论 Job 绑定成功与否都绝不允许子进程停留在挂起态
            let resumed = resume_process_threads(pid);
            if resumed == 0 && pid > 0 {
                warn!(
                    "ResumeThread(pid={}) 未命中任何线程，立即终止子进程防永久挂起孤儿",
                    pid
                );
                let _ = spawned.start_kill();
                if let Some(ref ph) = proc_handle {
                    let _ = ph.terminate();
                }
                if let (Some(reg), Some(eid)) = (&self.registry, entry_id) {
                    reg.mark_spawn_failed(eid);
                }
                return Err(anyhow!(
                    "[I18N:GUARD_SPAWN_FAILED|detail=ResumeThread returned 0 for pid {}]",
                    pid
                ));
            }
            if let (Some(reg), Some(eid)) = (&self.registry, entry_id) {
                reg.mark_spawned(eid, pid, assigned_job.clone(), proc_handle.clone());
            }
            (spawned, assigned_job, proc_handle)
        };

        #[cfg(not(windows))]
        let child = {
            crate::win_proc::apply_no_window(&mut cmd);
            let spawned = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    if let (Some(reg), Some(eid)) = (&self.registry, entry_id) {
                        reg.mark_spawn_failed(eid);
                    }
                    return Err(anyhow!("[I18N:GUARD_SPAWN_FAILED|detail={}]", e));
                }
            };
            let pid = spawned.id().unwrap_or(0);
            if let (Some(reg), Some(eid)) = (&self.registry, entry_id) {
                reg.mark_spawned(eid, pid);
            }
            spawned
        };

        #[cfg(windows)]
        self.attach_child_with_handles_locked(
            child,
            my_gen,
            Some(engine.clone()),
            entry_id,
            pre_job_handle,
            pre_proc_handle,
        )
        .await;

        #[cfg(not(windows))]
        self.attach_child_with_handles_locked(child, my_gen, Some(engine.clone()), entry_id)
            .await;

        info!("llama-server 子进程已启动");
        Ok(())
    }

    /// 兼容旧调用点/单测的入口：将已派生的 `Child` 接入事件驱动监控协程
    #[allow(dead_code)]
    async fn attach_child_locked(
        self: &Arc<Self>,
        child: Child,
        my_gen: u64,
        engine_opt: Option<InstalledEngine>,
    ) {
        let pid = child.id().unwrap_or(0);
        #[cfg(windows)]
        {
            let job_handle = if pid > 0 {
                OwnedJobHandle::create_and_assign(pid).map(Arc::new)
            } else {
                None
            };
            let proc_handle = OwnedProcessHandle::open(pid).map(Arc::new);
            self.attach_child_with_handles_locked(
                child,
                my_gen,
                engine_opt,
                None,
                job_handle,
                proc_handle,
            )
            .await;
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            self.attach_child_with_handles_locked(child, my_gen, engine_opt, None)
                .await;
        }
    }

    /// 将已派生的 `Child` 接入事件驱动监控协程、stdout/stderr 异步 reader 与 Windows 代次 Job Object。
    /// 调用方必须持有 `self.lifecycle` 锁。
    async fn attach_child_with_handles_locked(
        self: &Arc<Self>,
        mut child: Child,
        my_gen: u64,
        engine_opt: Option<InstalledEngine>,
        registry_entry_id: Option<u64>,
        #[cfg(windows)] job_handle: Option<Arc<OwnedJobHandle>>,
        #[cfg(windows)] proc_handle: Option<Arc<OwnedProcessHandle>>,
    ) {
        let pid = child.id().unwrap_or(0);

        // 管道排空完成信号（watch 电平触发，不会丢失唤醒）
        let (stdout_done_tx, stdout_done_rx) = watch::channel(false);
        let (stderr_done_tx, stderr_done_rx) = watch::channel(false);

        // 异步监控 stdout
        if let Some(stdout) = child.stdout.take() {
            let tx = self.event_tx.clone();
            let guard_arc = self.clone();
            tokio::spawn(async move {
                let reader = BufReader::new(stdout);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!("[llama-stdout] {}", line);

                    if line.contains("server listening") || line.contains("listening on") {
                        info!("llama-server 监听日志已捕获，等待 /health 200 与反代就绪确认");
                    }

                    let formatted = format!("[stdout] {}", line);
                    guard_arc.append_log(formatted.clone()).await;
                    let _ = tx.send(ProcessEvent::Log(formatted));
                }
                let _ = stdout_done_tx.send(true);
            });
        } else {
            let _ = stdout_done_tx.send(true);
        }

        // 异步监控 stderr（带代次隔离 + 生命周期状态门控 + 单次跃迁守卫）
        if let Some(stderr) = child.stderr.take() {
            let tx = self.event_tx.clone();
            let compliance = self.compliance.clone();
            let engine_clone = engine_opt.clone();
            let shutting_down = self.shutting_down.clone();
            let guard_arc = self.clone();
            let status = self.status.clone();
            let last_error = self.last_error.clone();
            let last_error_code = self.last_error_code.clone();
            let generation_clone = self.generation.clone();
            let last_stderr_diagnostic = self.last_stderr_diagnostic.clone();

            tokio::spawn(async move {
                let reader = BufReader::new(stderr);
                let mut lines = reader.lines();

                while let Ok(Some(line)) = lines.next_line().await {
                    // 代次隔离：旧进程残留 stderr 缓冲区绝不污染新代次进程状态
                    if generation_clone.load(Ordering::SeqCst) != my_gen {
                        break;
                    }

                    debug!("[llama-stderr] {}", line);
                    let formatted = format!("[stderr] {}", line);
                    guard_arc.append_log(formatted.clone()).await;
                    let _ = tx.send(ProcessEvent::Log(formatted));

                    if shutting_down.load(Ordering::SeqCst) {
                        continue;
                    }

                    // 分类检测错误并按进程生命周期状态门控处置（单次锁内完成判定与状态跃迁，消除 TOCTOU）
                    if let Some(reason) = DriverComplianceService::classify_error(&line) {
                        let friendly_msg = Self::friendly_error_message(&line);
                        let action = {
                            let mut s = status.lock().await;
                            if generation_clone.load(Ordering::SeqCst) != my_gen {
                                StderrClassifiedAction::Ignore
                            } else {
                                let decision = decide_stderr_classified_action(&reason, s.clone());
                                if decision == StderrClassifiedAction::FailStartup {
                                    *s = ProcessStatus::Failed;
                                    let mut err = last_error.lock().await;
                                    *err = Some(friendly_msg.clone());
                                    let mut code = last_error_code.lock().await;
                                    *code = Some(derive_error_code(&friendly_msg));
                                }
                                decision
                            }
                        };

                        match action {
                            StderrClassifiedAction::FailStartup => {
                                warn!("启动期检测到致命错误 ({:?}): {}", reason, line);
                                if reason.is_engine_incompatibility() {
                                    if let Some(ref eng) = engine_clone {
                                        let binary_str =
                                            eng.binary_path.to_string_lossy().to_string();
                                        compliance
                                            .mark_non_compliant(&binary_str, reason.clone(), None)
                                            .await;
                                    }
                                }
                                let proc_err = ProcessError {
                                    kind: reason,
                                    message: friendly_msg,
                                    raw: line.clone(),
                                };
                                let _ = tx.send(ProcessEvent::FatalError(proc_err));
                            }
                            StderrClassifiedAction::RecordRunningDiagnostic => {
                                warn!(
                                    "运行期检测到非致命 stderr 诊断 ({:?}，进程仍存活，暂不修改 Running 状态): {}",
                                    reason, line
                                );
                                let mut diag = last_stderr_diagnostic.lock().await;
                                if generation_clone.load(Ordering::SeqCst) == my_gen {
                                    *diag = Some((my_gen, reason, friendly_msg));
                                }
                            }
                            StderrClassifiedAction::Ignore => {}
                        }
                    } else {
                        let action = {
                            let mut s = status.lock().await;
                            if generation_clone.load(Ordering::SeqCst) != my_gen {
                                StderrErrorAction::Ignore
                            } else {
                                let decision = classify_stderr_non_fatal_error(&line, s.clone());
                                if decision == StderrErrorAction::StartupFailure {
                                    *s = ProcessStatus::Failed;
                                    let friendly = Self::friendly_error_message(&line);
                                    let mut err = last_error.lock().await;
                                    *err = Some(friendly.clone());
                                    let mut code = last_error_code.lock().await;
                                    *code = Some(derive_error_code(&friendly));
                                }
                                decision
                            }
                        };

                        match action {
                            StderrErrorAction::StartupFailure => {
                                warn!("检测到进程启动错误: {}", line);
                            }
                            StderrErrorAction::RuntimeRequestError => {
                                warn!(
                                    "检测到运行期单次推理错误（llama-server 仍在运行，保持 Running 状态）: {}",
                                    line
                                );
                            }
                            StderrErrorAction::Ignore => {}
                        }
                    }
                }

                let _ = stderr_done_tx.send(true);
            });
        } else {
            let _ = stderr_done_tx.send(true);
        }

        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<MonitorControl>();
        let (exit_tx, exit_rx) = watch::channel::<Option<ExitReport>>(None);

        // 注册当前代次运行态句柄（锁内仅做字段写入）
        {
            let mut running = self.lock_running();
            *running = Some(RunningProcess {
                generation: my_gen,
                pid,
                registry_entry_id,
                ctrl_tx,
                exit_rx: exit_rx.clone(),
                stdout_done_rx: stdout_done_rx.clone(),
                stderr_done_rx: stderr_done_rx.clone(),
                #[cfg(windows)]
                job_handle,
                #[cfg(windows)]
                proc_handle,
            });
        }

        // 启动事件驱动监控协程：完全拥有 Child，严禁获取 self.lifecycle 锁，零轮询。
        let running_ref = self.running.clone();
        let registry_clone = self.registry.clone();
        let status_clone = self.status.clone();
        let shutting_down_clone = self.shutting_down.clone();
        let last_error_clone = self.last_error.clone();
        let last_error_code_clone = self.last_error_code.clone();
        let compliance_clone = self.compliance.clone();
        let tx_clone = self.event_tx.clone();
        let guard_arc = self.clone();
        let generation_clone = self.generation.clone();
        let crashed_clone = self.crashed.clone();
        let last_stderr_diagnostic_clone = self.last_stderr_diagnostic.clone();
        let mut stderr_done_wait = stderr_done_rx;

        tokio::spawn(async move {
            let exit_result = loop {
                tokio::select! {
                    res = child.wait() => {
                        break res;
                    }
                    ctrl = ctrl_rx.recv() => {
                        match ctrl {
                            Some(MonitorControl::StopGracefully) => {
                                #[cfg(windows)]
                                {
                                    // Windows 无 SIGTERM，直接发起强杀并继续等 child.wait() 回收
                                    let _ = child.start_kill();
                                }
                                #[cfg(not(windows))]
                                {
                                    if let Some(c_pid) = child.id() {
                                        unsafe {
                                            libc::kill(c_pid as i32, libc::SIGTERM);
                                        }
                                    } else {
                                        let _ = child.start_kill();
                                    }
                                }
                            }
                            Some(MonitorControl::KillNow) => {
                                let _ = child.start_kill();
                            }
                            None => {
                                // 控制通道全部关闭，等待 child.wait() 完成回收
                                break child.wait().await;
                            }
                        }
                    }
                }
            };

            // 严格退出顺序（防 PID 复用与无环锁序）：
            // 1. child.wait() 已返回 -> 2. 短持 std::sync::Mutex 验 generation 并清记录 -> 3. 标记 ProcessRegistry reaped -> 4. 最后 drop(child)
            let reaped = exit_result.is_ok();
            let removed = {
                let mut guard = running_ref.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().map(|r| r.generation) == Some(my_gen) {
                    guard.take()
                } else {
                    None
                }
            };
            if let (Some(ref reg), Some(eid)) = (&registry_clone, registry_entry_id) {
                reg.mark_reaped(eid);
            }
            // 在 running 锁外析构 RunningProcess（含 Windows OwnedJobHandle::CloseHandle）
            drop(removed);
            drop(child);

            // 通知正在等待的 stop()/terminate_and_reap()/wait_ready()
            let _ = exit_tx.send(Some(ExitReport { reaped }));

            match exit_result {
                Ok(exit_status) => {
                    if is_unexpected_exit(
                        my_gen,
                        generation_clone.load(Ordering::SeqCst),
                        shutting_down_clone.load(Ordering::SeqCst),
                    ) {
                        #[cfg(unix)]
                        let signal = {
                            use std::os::unix::process::ExitStatusExt;
                            exit_status.signal()
                        };
                        #[cfg(not(unix))]
                        let signal: Option<i32> = None;

                        let mut classified: Option<(DowngradeReason, String)> =
                            classify_exit_status(exit_status.code(), signal)
                                .map(|(r, m)| (r, m.to_string()));

                        // 若退出码/信号无特定归因（如普通退出码 1），在持 status 锁之前有界等待同代 stderr 排空
                        if classified.is_none() {
                            if !*stderr_done_wait.borrow() {
                                let _ = tokio::time::timeout(
                                    STDERR_DRAIN_WAIT_TIMEOUT,
                                    stderr_done_wait.wait_for(|done| *done),
                                )
                                .await;
                            }
                            let mut diag = last_stderr_diagnostic_clone.lock().await;
                            classified = take_matching_diagnostic(&mut diag, my_gen);
                        }

                        // 单次跃迁守卫
                        let mut was_running_before_exit = false;
                        let transitioned = {
                            let mut s = status_clone.lock().await;
                            if !is_unexpected_exit(
                                my_gen,
                                generation_clone.load(Ordering::SeqCst),
                                shutting_down_clone.load(Ordering::SeqCst),
                            ) || matches!(*s, ProcessStatus::Failed | ProcessStatus::Stopped)
                            {
                                false
                            } else {
                                let was_running = *s == ProcessStatus::Running;
                                was_running_before_exit = was_running;
                                crashed_clone.store(true, Ordering::SeqCst);
                                *s = ProcessStatus::Failed;
                                let mut err = last_error_clone.lock().await;
                                let mut code = last_error_code_clone.lock().await;
                                if let Some((_, ref msg)) = classified {
                                    *err = Some(msg.clone());
                                    *code = Some(derive_error_code(msg));
                                } else if err.is_none() {
                                    let detail =
                                        format_exit_status_detail(exit_status.code(), signal);
                                    let formatted = if was_running {
                                        format!("[I18N:GUARD_RUNTIME_EXIT|detail={}]", detail)
                                    } else {
                                        format!(
                                            "[I18N:GUARD_STARTUP_EXCEPTION|detail={}]",
                                            detail
                                        )
                                    };
                                    *code = Some(derive_error_code(&formatted));
                                    *err = Some(formatted);
                                } else if code.is_none() {
                                    if let Some(ref existing_err) = *err {
                                        *code = Some(derive_error_code(existing_err));
                                    }
                                }
                                true
                            }
                        };

                        if transitioned {
                            warn!("llama-server 异常退出: {:?}", exit_status);
                            guard_arc
                                .append_log(format!(
                                    "[guard] llama-server 异常退出: {:?}",
                                    exit_status
                                ))
                                .await;

                            if let Some((reason, msg)) = classified {
                                if should_mark_non_compliant_on_exit(was_running_before_exit, &reason) {
                                    if let Some(ref eng) = engine_opt {
                                        let binary_str =
                                            eng.binary_path.to_string_lossy().to_string();
                                        compliance_clone
                                            .mark_non_compliant(&binary_str, reason.clone(), None)
                                            .await;
                                    }
                                }
                                guard_arc.append_log(format!("[guard] {}", msg)).await;
                                let proc_err = ProcessError {
                                    kind: reason,
                                    message: msg,
                                    raw: format!("exit_status: {:?}", exit_status),
                                };
                                let _ = tx_clone.send(ProcessEvent::FatalError(proc_err));
                            }
                            let _ = tx_clone.send(ProcessEvent::Exited);
                        }
                    }
                }
                Err(e) => {
                    if is_unexpected_exit(
                        my_gen,
                        generation_clone.load(Ordering::SeqCst),
                        shutting_down_clone.load(Ordering::SeqCst),
                    ) {
                        let transitioned = {
                            let mut s = status_clone.lock().await;
                            if matches!(*s, ProcessStatus::Failed | ProcessStatus::Stopped) {
                                false
                            } else {
                                crashed_clone.store(true, Ordering::SeqCst);
                                *s = ProcessStatus::Failed;
                                let mut err = last_error_clone.lock().await;
                                *err = Some(format!("[I18N:GUARD_WAIT_FAILED|detail={}]", e));
                                let mut code = last_error_code_clone.lock().await;
                                *code = Some("GUARD_WAIT_FAILED".to_string());
                                true
                            }
                        };
                        if transitioned {
                            warn!("等待 llama-server 出错: {}", e);
                            guard_arc
                                .append_log(format!("[guard] 等待 llama-server 出错: {}", e))
                                .await;
                            let _ = tx_clone.send(ProcessEvent::Exited);
                        }
                    }
                }
            }
        });
    }

    /// 获取最近一次错误详情
    pub async fn last_error(&self) -> Option<String> {
        self.last_error.lock().await.clone()
    }

    /// 获取最近一次结构化错误码
    pub async fn last_error_code(&self) -> Option<String> {
        self.last_error_code.lock().await.clone()
    }

    /// 子进程是否刚刚「意外退出」（区别于启动前的校验类失败）
    pub fn is_crashed(&self) -> bool {
        self.crashed.load(Ordering::SeqCst)
    }

    /// 清除崩溃标记（自愈守护在「接管 / 放弃接管」时调用，避免同一崩溃被反复处理）
    pub fn clear_crash_flag(&self) {
        self.crashed.store(false, Ordering::SeqCst);
    }

    /// 清除最近一次错误与错误码
    pub async fn clear_last_error(&self) {
        let mut err = self.last_error.lock().await;
        *err = None;
        let mut code = self.last_error_code.lock().await;
        *code = None;
    }

    /// 当进程处于 [`ProcessStatus::Failed`] 时，清除错误并复位回 [`ProcessStatus::Stopped`]
    pub async fn reset_failed_to_stopped(&self) -> bool {
        let mut status = self.status.lock().await;
        if *status != ProcessStatus::Failed {
            return false;
        }
        *status = ProcessStatus::Stopped;
        let mut err = self.last_error.lock().await;
        *err = None;
        let mut code = self.last_error_code.lock().await;
        *code = None;
        self.crashed.store(false, Ordering::SeqCst);
        true
    }

    /// 记录最近一次错误，并把进程状态置为 [`ProcessStatus::Failed`]
    pub async fn set_last_error(&self, message: impl Into<String>) {
        let msg = message.into();
        let extracted_code = derive_error_code(&msg);
        let mut status = self.status.lock().await;
        *status = ProcessStatus::Failed;
        let mut err = self.last_error.lock().await;
        *err = Some(msg);
        let mut code = self.last_error_code.lock().await;
        *code = Some(extracted_code);
    }

    /// 标记运行成功状态并广播唯一权威 Ready 事件
    pub async fn mark_running(&self) {
        let mut status = self.status.lock().await;
        *status = ProcessStatus::Running;
        let mut err = self.last_error.lock().await;
        *err = None;
        let mut code = self.last_error_code.lock().await;
        *code = None;
        drop(code);
        drop(err);
        drop(status);
        let _ = self.event_tx.send(ProcessEvent::Ready);
    }

    /// 生成受控错误码（由 UI 层通过 t() 本地化展示，严禁后端硬编码中文）
    /// 统一委托 `DriverComplianceService::classify_error` 作为单一事实源，杜绝裸 `cuda error` / `.dll` 误判
    fn friendly_error_message(raw: &str) -> String {
        match DriverComplianceService::classify_error(raw) {
            Some(DowngradeReason::GpuOom) => {
                let lower = raw.to_lowercase();
                if lower.contains("vulkan") || lower.contains("vk_error") {
                    "[I18N:GUARD_VULKAN_OOM]".to_string()
                } else {
                    "[I18N:GUARD_VRAM_OOM]".to_string()
                }
            }
            Some(DowngradeReason::GpuDriverOutdated) => {
                "[I18N:GUARD_NVIDIA_DRIVER_LOW]".to_string()
            }
            Some(DowngradeReason::DllMissing) => "[I18N:GUARD_MISSING_DLL]".to_string(),
            Some(DowngradeReason::CpuInstructionUnsupported) => {
                "[I18N:GUARD_ILLEGAL_INSTRUCTION]".to_string()
            }
            Some(DowngradeReason::Unknown) | None => {
                let truncated: String = raw.chars().take(120).collect();
                format!("[I18N:GUARD_STARTUP_EXCEPTION|detail={}]", truncated)
            }
        }
    }

    /// 等待 llama-server 就绪（HTTP `/health` 探测，同时事件监听子进程退出提前失败）
    pub async fn wait_ready(&self, port: u16, timeout_secs: u64) -> Result<()> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| anyhow!("[I18N:GUARD_HEALTH_CLIENT_FAILED|detail={}]", e))?;
        let health_url = format!("http://127.0.0.1:{}/health", port);

        let mut exit_rx = {
            let guard = self.lock_running();
            guard.as_ref().map(|r| r.exit_rx.clone())
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

        loop {
            if tokio::time::Instant::now() > deadline {
                return Err(anyhow!(
                    "[I18N:GUARD_STARTUP_TIMEOUT|secs={}|port={}]",
                    timeout_secs,
                    port
                ));
            }

            if !self.is_running().await {
                return Err(anyhow!("[I18N:GUARD_PROCESS_EXITED|port={}]", port));
            }

            match client.get(&health_url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    info!("llama-server 健康检查通过，端口 {} 已就绪", port);
                    return Ok(());
                }
                _ => {
                    // 等待下次探测期间，若子进程退出则通过 exit_rx 立即唤醒并失败
                    let wait_until = (tokio::time::Instant::now() + Duration::from_millis(500))
                        .min(deadline);
                    if let Some(ref mut rx) = exit_rx {
                        tokio::select! {
                            _ = tokio::time::sleep_until(wait_until) => {}
                            _ = rx.wait_for(|opt| opt.is_some()) => {
                                return Err(anyhow!("[I18N:GUARD_PROCESS_EXITED|port={}]", port));
                            }
                        }
                    } else {
                        return Err(anyhow!("[I18N:GUARD_PROCESS_EXITED|port={}]", port));
                    }
                }
            }
        }
    }

    /// 获取当前状态
    pub async fn status(&self) -> ProcessStatus {
        self.status.lock().await.clone()
    }

    /// 内部停止/强杀实现（调用方必须持有 `self.lifecycle` 锁）
    async fn stop_or_kill_locked(
        &self,
        initial_ctrl: MonitorControl,
        timeout: Duration,
        log_stop_message: bool,
    ) -> StopOutcome {
        self.shutting_down.store(true, Ordering::SeqCst);
        // 推进代次：正在运行的监控任务据此判定「本次退出是主动停止，不是崩溃」
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.last_stderr_diagnostic.lock().await = None;

        // 从 running 快照出控制通道与等待信号（严禁把同步锁跨过 .await）
        let snapshot = {
            let guard = self.lock_running();
            guard.as_ref().map(|rp| {
                (
                    rp.generation,
                    rp.pid,
                    rp.ctrl_tx.clone(),
                    rp.exit_rx.clone(),
                    rp.stdout_done_rx.clone(),
                    rp.stderr_done_rx.clone(),
                )
            })
        };

        let Some((target_gen, pid, ctrl_tx, mut exit_rx, mut stdout_done_rx, mut stderr_done_rx)) =
            snapshot
        else {
            let mut status = self.status.lock().await;
            *status = ProcessStatus::Stopped;
            return StopOutcome {
                terminated: true,
                reaped: true,
                pipes_drained: true,
                reaped_pid: None,
            };
        };

        if log_stop_message {
            info!("正在终止 llama-server 子进程 (pid={})...", pid);
            self.append_log("[guard] 上层请求停止 llama-server，正在终止子进程".to_string())
                .await;
        }

        // 发送控制指令通知监控协程终止子进程
        let _ = ctrl_tx.send(initial_ctrl);

        // 等待监控协程 `child.wait()` 返回（非 Windows 优雅停止若超过 3s 则升级为 KillNow）
        let mut reaped = false;
        let mut terminated = true;

        #[cfg(not(windows))]
        let wait_res = if matches!(initial_ctrl, MonitorControl::StopGracefully) {
            let graceful_budget = timeout.min(Duration::from_secs(3));
            let first_wait = tokio::time::timeout(graceful_budget, exit_rx.wait_for(|opt| opt.is_some()))
                .await
                .map(|r| r.ok().map(|g| *g));
            match first_wait {
                Ok(res) => res,
                Err(_) => {
                    warn!("优雅终止超时，升级为强制 KillNow (pid={})", pid);
                    let _ = ctrl_tx.send(MonitorControl::KillNow);
                    let remain = timeout.saturating_sub(graceful_budget);
                    tokio::time::timeout(remain, exit_rx.wait_for(|opt| opt.is_some()))
                        .await
                        .ok()
                        .and_then(|r| r.ok().map(|g| *g))
                }
            }
        } else {
            tokio::time::timeout(timeout, exit_rx.wait_for(|opt| opt.is_some()))
                .await
                .ok()
                .and_then(|r| r.ok().map(|g| *g))
        };

        #[cfg(windows)]
        let wait_res = tokio::time::timeout(timeout, exit_rx.wait_for(|opt| opt.is_some()))
            .await
            .ok()
            .and_then(|r| r.ok().map(|g| *g));

        if let Some(Some(report)) = wait_res {
            reaped = report.reaped;
        } else {
            // 超时回退：仅在锁内同步强杀本代次 Job Object / PID，严禁调用 kill_stale_llama_servers(None)
            warn!(
                "[guard] 等待子进程 pid={} 退出超时 ({:?})，执行本代次同步强杀回退（不伪造 reaped）",
                pid, timeout
            );
            let killed = {
                let guard = self.lock_running();
                if let Some(ref rp) = *guard {
                    if rp.generation == target_gen {
                        rp.kill_sync()
                    } else {
                        true
                    }
                } else {
                    true
                }
            };
            terminated = killed;
            // 给一个极短的 150ms 机会看监控协程是否刚完成 wait 回收
            if let Ok(Ok(guard)) = tokio::time::timeout(
                Duration::from_millis(150),
                exit_rx.wait_for(|opt| opt.is_some()),
            )
            .await
            {
                if let Some(report) = *guard {
                    reaped = report.reaped;
                }
            }
        }

        // 等待 stdout/stderr 异步 reader 排空至 EOF（有界等待）
        let pipes_drained = tokio::time::timeout(PIPE_DRAIN_WAIT_TIMEOUT, async {
            let _ = stdout_done_rx.wait_for(|done| *done).await;
            let _ = stderr_done_rx.wait_for(|done| *done).await;
        })
        .await
        .is_ok();

        let reaped_pid = if reaped && pid > 0 { Some(pid) } else { None };

        {
            let mut status = self.status.lock().await;
            *status = ProcessStatus::Stopped;
        }

        if reaped {
            info!("llama-server 子进程 (pid={}) 已终止并完成回收", pid);
        } else {
            warn!(
                "llama-server 子进程 (pid={}) 已发送强杀但未在超时窗内确认 OS 回收 (terminated={}, reaped={}, pipes_drained={})",
                pid, terminated, reaped, pipes_drained
            );
        }

        StopOutcome {
            terminated,
            reaped,
            pipes_drained,
            reaped_pid,
        }
    }

    /// 停止子进程并返回完整三态报告（`terminated` / `reaped` / `pipes_drained`）
    pub async fn stop_with_outcome(&self, timeout: Duration) -> StopOutcome {
        let _lifecycle_guard = self.lifecycle.lock().await;
        self.stop_or_kill_locked(MonitorControl::StopGracefully, timeout, true)
            .await
    }

    /// 停止子进程（强制终止，确保完全释放 GPU 显存）
    pub async fn stop(&self) -> Result<()> {
        let _ = self.stop_with_outcome(Duration::from_secs(5)).await;
        Ok(())
    }

    /// 获取当前托管子进程 PID（无存活子进程返回 None）
    pub async fn current_pid(&self) -> Option<u32> {
        let guard = self.lock_running();
        guard.as_ref().and_then(|r| if r.pid > 0 { Some(r.pid) } else { None })
    }

    /// 进程树级强杀并有界等待回收（Spec §2.2.3 / §2.5 P0 抢占与软取消超窗兜底路径）。
    ///
    /// 仅返回**真正完成 OS 回收 (`reaped == true`)** 的 PID 列表；强杀超时未确认回收时绝不伪造进 `reaped_pids`。
    pub async fn terminate_and_reap(&self, timeout: Duration) -> Result<Vec<u32>> {
        let _lifecycle_guard = self.lifecycle.lock().await;
        let current_pid = { self.lock_running().as_ref().map(|r| r.pid) };
        if let Some(pid) = current_pid {
            warn!(
                "[guard] 触发进程树级 terminate_and_reap (pid={}, timeout={:?})",
                pid, timeout
            );
            self.append_log(format!(
                "[guard] 触发进程树级 terminate_and_reap (pid={})",
                pid
            ))
            .await;
        }
        let outcome = self
            .stop_or_kill_locked(MonitorControl::KillNow, timeout, false)
            .await;
        let mut reaped_pids = Vec::new();
        if let Some(pid) = outcome.reaped_pid {
            reaped_pids.push(pid);
        }
        Ok(reaped_pids)
    }

    /// 检查进程是否仍在运行（O(1) 无阻塞查询，严禁轮询）
    pub async fn is_running(&self) -> bool {
        let guard = self.lock_running();
        guard.is_some()
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // 同步强杀本代次子进程（Job Object / PID），严禁调用 kill_stale_llama_servers(None)
        self.force_kill_sync();
    }
}

/// 对 `stderr` 中未命中驱动合规致命规则的错误行进行状态敏感分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StderrErrorAction {
    StartupFailure,
    RuntimeRequestError,
    Ignore,
}

pub(crate) fn classify_stderr_non_fatal_error(
    line: &str,
    current_status: ProcessStatus,
) -> StderrErrorAction {
    let is_bind_error =
        line.contains("couldn't bind HTTP server socket") || line.contains("failed to bind");
    let is_generic_error = line.contains("error:");

    if !is_bind_error && !is_generic_error {
        return StderrErrorAction::Ignore;
    }

    match current_status {
        ProcessStatus::Starting => StderrErrorAction::StartupFailure,
        ProcessStatus::Running => {
            if is_bind_error {
                StderrErrorAction::StartupFailure
            } else {
                StderrErrorAction::RuntimeRequestError
            }
        }
        ProcessStatus::Stopped | ProcessStatus::Failed => StderrErrorAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_guard() -> Arc<ProcessGuard> {
        ProcessGuard::new(DriverComplianceService::new())
    }

    /// 退出归因：只有「代次未变 + 非关闭流程」才算意外崩溃。
    #[test]
    fn unexpected_exit_requires_same_generation_and_not_shutting_down() {
        assert!(is_unexpected_exit(3, 3, false));
        assert!(!is_unexpected_exit(3, 4, false));
        assert!(!is_unexpected_exit(3, 5, true));
        assert!(!is_unexpected_exit(3, 3, true));
    }

    /// stop() 必须推进代次，使在途监控任务失去「崩溃归因」资格。
    #[tokio::test]
    async fn stop_bumps_generation() {
        let guard = make_guard();
        let before = guard.generation.load(Ordering::SeqCst);

        guard.stop().await.unwrap();

        assert!(
            guard.generation.load(Ordering::SeqCst) > before,
            "stop() 未推进代次，在途监控任务会把主动停止误判为崩溃"
        );
        assert!(!guard.is_crashed());
    }

    /// 校验类失败必须能落库：状态置为 Failed 且 last_error 有值
    #[tokio::test]
    async fn set_last_error_records_message_and_marks_failed() {
        let guard = make_guard();

        assert!(guard.last_error().await.is_none());
        assert_eq!(guard.status().await, ProcessStatus::Stopped);

        guard
            .set_last_error("当前模型存储目录下未检测到任何 GGUF 模型文件，请先在模型管理中下载模型")
            .await;

        assert_eq!(
            guard.last_error().await.as_deref(),
            Some("当前模型存储目录下未检测到任何 GGUF 模型文件，请先在模型管理中下载模型")
        );
        assert_eq!(guard.status().await, ProcessStatus::Failed);
    }

    /// 启动成功路径必须清空上一次的错误，避免残留错误误导用户。
    #[tokio::test]
    async fn mark_running_clears_previous_error() {
        let guard = make_guard();
        guard.set_last_error("上一次启动失败").await;

        guard.mark_running().await;

        assert!(guard.last_error().await.is_none());
        assert_eq!(guard.status().await, ProcessStatus::Running);
    }

    /// Failed 状态不应阻止重试
    #[tokio::test]
    async fn failed_status_is_retryable() {
        let guard = make_guard();
        guard.set_last_error("首次失败").await;

        let status = guard.status().await;
        assert_ne!(status, ProcessStatus::Running);
        assert_ne!(status, ProcessStatus::Starting);
    }

    /// 清空错误不应改变进程状态
    #[tokio::test]
    async fn clear_last_error_keeps_status_untouched() {
        let guard = make_guard();
        guard.set_last_error("失败").await;

        guard.clear_last_error().await;

        assert!(guard.last_error().await.is_none());
        assert_eq!(guard.status().await, ProcessStatus::Failed);
    }

    /// reset_failed_to_stopped 应仅在 Failed 态下复位为 Stopped 并清除错误
    #[tokio::test]
    async fn reset_failed_to_stopped_clears_error_and_restores_stopped() {
        let guard = make_guard();
        assert!(!guard.reset_failed_to_stopped().await);

        guard.set_last_error("未检测到计算引擎").await;
        assert_eq!(guard.status().await, ProcessStatus::Failed);

        assert!(guard.reset_failed_to_stopped().await);
        assert_eq!(guard.status().await, ProcessStatus::Stopped);
        assert!(guard.last_error().await.is_none());
    }

    /// 孤儿清理函数必须幂等且不 panic（测试排除自身 PID 的正常调用）
    #[test]
    fn test_kill_stale_llama_servers_idempotent() {
        let current_pid = std::process::id();
        let killed = crate::win_proc::kill_stale_llama_servers(Some(current_pid));
        let _ = killed;
    }

    /// stop 方法连续调用多次应幂等且稳定为 Stopped
    #[tokio::test]
    async fn test_guard_stop_idempotent() {
        let guard = make_guard();
        assert_eq!(guard.status().await, ProcessStatus::Stopped);

        assert!(guard.stop().await.is_ok());
        assert_eq!(guard.status().await, ProcessStatus::Stopped);

        assert!(guard.stop().await.is_ok());
        assert_eq!(guard.status().await, ProcessStatus::Stopped);
    }

    /// 运行期单次推理报错不应把 Running 进程误判为 StartupFailure。
    #[test]
    fn runtime_request_error_does_not_mark_running_process_failed() {
        let runtime_line =
            "3.43.960.416 E srv    send_error: task id = 2774, error: got exception: bad allocation";
        assert_eq!(
            classify_stderr_non_fatal_error(runtime_line, ProcessStatus::Running),
            StderrErrorAction::RuntimeRequestError
        );
        assert_eq!(
            classify_stderr_non_fatal_error(runtime_line, ProcessStatus::Starting),
            StderrErrorAction::StartupFailure
        );
        assert_eq!(
            classify_stderr_non_fatal_error(
                "couldn't bind HTTP server socket",
                ProcessStatus::Running
            ),
            StderrErrorAction::StartupFailure
        );
        assert_eq!(
            classify_stderr_non_fatal_error("slot release: id 0", ProcessStatus::Starting),
            StderrErrorAction::Ignore
        );
    }

    /// 生命周期门控：Starting 允许判死，Running 禁止因 DllMissing 或其他 stderr 直接判死
    #[test]
    fn decide_stderr_classified_action_respects_lifecycle_state() {
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::DllMissing, ProcessStatus::Starting),
            StderrClassifiedAction::FailStartup
        );
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::GpuOom, ProcessStatus::Starting),
            StderrClassifiedAction::FailStartup
        );
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::DllMissing, ProcessStatus::Running),
            StderrClassifiedAction::Ignore
        );
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::GpuOom, ProcessStatus::Running),
            StderrClassifiedAction::RecordRunningDiagnostic
        );
        assert_eq!(
            decide_stderr_classified_action(
                &DowngradeReason::GpuDriverOutdated,
                ProcessStatus::Running
            ),
            StderrClassifiedAction::RecordRunningDiagnostic
        );
        assert_eq!(
            decide_stderr_classified_action(
                &DowngradeReason::CpuInstructionUnsupported,
                ProcessStatus::Running
            ),
            StderrClassifiedAction::RecordRunningDiagnostic
        );
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::GpuOom, ProcessStatus::Stopped),
            StderrClassifiedAction::Ignore
        );
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::GpuOom, ProcessStatus::Failed),
            StderrClassifiedAction::Ignore
        );
    }

    /// 回归测试（2026-12-24 线上事故）：进程已进入 Running 后的运行期崩溃绝不可拉黑引擎二进制
    #[test]
    fn should_mark_non_compliant_on_exit_blocks_runtime_blacklisting() {
        // 启动期（was_running = false）命中引擎不兼容原因允许拉黑
        assert!(should_mark_non_compliant_on_exit(
            false,
            &DowngradeReason::GpuDriverOutdated
        ));
        assert!(should_mark_non_compliant_on_exit(
            false,
            &DowngradeReason::DllMissing
        ));
        assert!(should_mark_non_compliant_on_exit(
            false,
            &DowngradeReason::CpuInstructionUnsupported
        ));
        assert!(!should_mark_non_compliant_on_exit(
            false,
            &DowngradeReason::GpuOom
        ));

        // 运行期（was_running = true）无论何种原因都严禁拉黑已通过启动校验的引擎
        assert!(!should_mark_non_compliant_on_exit(
            true,
            &DowngradeReason::GpuDriverOutdated
        ));
        assert!(!should_mark_non_compliant_on_exit(
            true,
            &DowngradeReason::DllMissing
        ));
        assert!(!should_mark_non_compliant_on_exit(
            true,
            &DowngradeReason::CpuInstructionUnsupported
        ));
        assert!(!should_mark_non_compliant_on_exit(
            true,
            &DowngradeReason::GpuOom
        ));
    }

    /// 跨平台 OS 退出码与信号归因测试
    #[test]
    fn classify_exit_status_covers_windows_and_unix_codes() {
        assert_eq!(
            classify_exit_status(Some(WIN_STATUS_DLL_NOT_FOUND), None),
            Some((DowngradeReason::DllMissing, "[I18N:GUARD_MISSING_DLL]"))
        );
        assert_eq!(
            classify_exit_status(Some(WIN_STATUS_ENTRYPOINT_NOT_FOUND), None),
            Some((DowngradeReason::DllMissing, "[I18N:GUARD_MISSING_DLL]"))
        );
        assert_eq!(
            classify_exit_status(Some(WIN_STATUS_ILLEGAL_INSTRUCTION), None),
            Some((
                DowngradeReason::CpuInstructionUnsupported,
                "[I18N:GUARD_ILLEGAL_INSTRUCTION]"
            ))
        );
        assert_eq!(
            classify_exit_status(None, Some(UNIX_SIGILL_SIGNAL)),
            Some((
                DowngradeReason::CpuInstructionUnsupported,
                "[I18N:GUARD_ILLEGAL_INSTRUCTION]"
            ))
        );
        assert_eq!(
            classify_exit_status(Some(LINUX_SIGILL_EXIT_CODE), None),
            Some((
                DowngradeReason::CpuInstructionUnsupported,
                "[I18N:GUARD_ILLEGAL_INSTRUCTION]"
            ))
        );
        assert_eq!(classify_exit_status(Some(0), None), None);
        assert_eq!(classify_exit_status(Some(1), None), None);
        assert_eq!(classify_exit_status(None, None), None);
    }

    #[test]
    fn format_exit_status_detail_avoids_raw_debug_format() {
        assert_eq!(format_exit_status_detail(Some(1), None), "exit code 1");
        assert_eq!(format_exit_status_detail(None, Some(9)), "signal 9");
        assert_eq!(format_exit_status_detail(None, None), "unknown");
    }

    /// 代次隔离回归
    #[test]
    fn diagnostic_slot_enforces_generation_isolation() {
        let mut slot = Some((
            2_u64,
            DowngradeReason::GpuOom,
            "[I18N:GUARD_VRAM_OOM]".to_string(),
        ));
        assert_eq!(take_matching_diagnostic(&mut slot, 3), None);
        assert!(slot.is_none());

        let mut same_gen_slot = Some((
            3_u64,
            DowngradeReason::GpuOom,
            "[I18N:GUARD_VRAM_OOM]".to_string(),
        ));
        assert_eq!(
            take_matching_diagnostic(&mut same_gen_slot, 3),
            Some((DowngradeReason::GpuOom, "[I18N:GUARD_VRAM_OOM]".to_string()))
        );
        assert!(same_gen_slot.is_none());
    }

    /// S7 并发无死锁 + 三态报告回归：`stop()` 持 `lifecycle` 锁等待期间监控协程退出绝不死锁，
    /// 且正确返回 `terminated == true` / `reaped == true` / `pipes_drained == true` / `reaped_pid == Some(pid)`。
    #[tokio::test]
    async fn stop_while_holding_lifecycle_lock_does_not_deadlock_and_reports_three_states() {
        let guard = make_guard();

        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo hello-stdout && ping -n 6 127.0.0.1 > nul"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "echo hello-stdout; sleep 5"]);
            c
        };
        cmd.kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::win_proc::apply_no_window(&mut cmd);

        let child = cmd.spawn().expect("spawn test child");
        let spawned_pid = child.id().expect("child pid");
        let my_gen = guard.generation.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let _lock = guard.lifecycle.lock().await;
            guard.attach_child_locked(child, my_gen, None).await;
        }
        assert!(guard.is_running().await);
        assert_eq!(guard.current_pid().await, Some(spawned_pid));

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            guard.stop_with_outcome(Duration::from_secs(3)),
        )
        .await
        .expect("stop_with_outcome 不应死锁");

        assert!(outcome.terminated);
        assert!(outcome.reaped);
        assert!(outcome.pipes_drained);
        assert_eq!(outcome.reaped_pid, Some(spawned_pid));
        assert!(!guard.is_running().await);
        assert_eq!(guard.status().await, ProcessStatus::Stopped);
    }

    /// S6 日志环形缓冲单调序号、2000 行溢出与清空换代字符串 epoch 测试
    #[tokio::test]
    async fn log_ring_buffer_monotonic_seq_overflow_and_epoch_rotation() {
        let guard = make_guard();
        let initial = guard.get_logs_snapshot().await;
        assert_eq!(initial.next_seq, 0);
        assert_eq!(initial.oldest_retained, 0);
        assert!(!initial.epoch.is_empty());

        for i in 1..=(LOG_BUFFER_CAPACITY + 50) {
            guard.append_log(format!("line-{}", i)).await;
        }
        let snap = guard.get_logs_snapshot().await;
        assert_eq!(snap.entries.len(), LOG_BUFFER_CAPACITY);
        assert_eq!(snap.next_seq, (LOG_BUFFER_CAPACITY + 50) as u64);
        assert_eq!(snap.oldest_retained, 51);
        assert_eq!(snap.entries.first().unwrap().seq, 51);
        assert_eq!(snap.entries.last().unwrap().seq, (LOG_BUFFER_CAPACITY + 50) as u64);
        assert_eq!(snap.epoch, initial.epoch);

        guard.clear_logs().await;
        let cleared = guard.get_logs_snapshot().await;
        assert!(cleared.entries.is_empty());
        assert_eq!(cleared.next_seq, 0);
        assert_eq!(cleared.oldest_retained, 0);
        assert_ne!(cleared.epoch, initial.epoch, "clear_logs 必须轮换字符串 epoch");
    }

    /// AC-7(Rust): `last_stderr_tail` 仅抽取 `[stderr] ` 行（忽略 `[stdout]` / `[cmd]` / `[guard]`）
    #[tokio::test]
    async fn last_stderr_tail_extracts_only_stderr_lines() {
        let guard = make_guard();
        guard.append_log("[cmd] llama-server --port 38400".to_string()).await;
        guard.append_log("[stdout] server listening on 127.0.0.1:38400".to_string()).await;
        guard.append_log("[stderr]   ".to_string()).await;
        assert_eq!(guard.last_stderr_tail(300).await, None);

        guard.append_log("[stderr] ggml_cuda_init: found 1 CUDA devices".to_string()).await;
        guard.append_log("[stdout] slot 0 ready".to_string()).await;
        guard.append_log("[guard] llama-server 异常退出".to_string()).await;
        guard.append_log("[stderr] CUDA out of memory".to_string()).await;

        assert_eq!(
            guard.last_stderr_tail(300).await.as_deref(),
            Some("ggml_cuda_init: found 1 CUDA devices\nCUDA out of memory")
        );
        assert_eq!(guard.last_stderr_tail(0).await, None);
    }

    /// AC-7(Rust): 含多字节中文与超长输出时按 UTF-8 字符边界安全截断且长度 <= 300 字符、零 panic
    #[tokio::test]
    async fn last_stderr_tail_truncates_multibyte_utf8_safely() {
        let guard = make_guard();
        let long_cn = "错误详情：模型加载失败，显存分配超限。".repeat(25);
        guard.append_log(format!("[stderr] {}", long_cn)).await;
        guard
            .append_log("[stderr] 最终致命原因🚀：CUDA OOM 退出码 1".to_string())
            .await;

        let tail = guard
            .last_stderr_tail(300)
            .await
            .expect("应返回非空 stderr 尾日志");
        assert!(
            tail.chars().count() <= 300,
            "截断后字符数应 <= 300，实际 {}",
            tail.chars().count()
        );
        assert!(
            tail.ends_with("最终致命原因🚀：CUDA OOM 退出码 1"),
            "应保留最新末尾 stderr 内容，实际: {}",
            tail
        );

        // 单行超长中文直接截断验证
        let guard_single = make_guard();
        let single_long = "中文多字节测试🔥".repeat(60);
        guard_single
            .append_log(format!("[stderr] {}", single_long))
            .await;
        let single_tail = guard_single
            .last_stderr_tail(300)
            .await
            .expect("单行超长应返回截断尾日志");
        assert_eq!(single_tail.chars().count(), 300);
    }

    /// AC-7(Rust): `last_error_code` 在失败时写入，在 clear_last_error / mark_running / reset_failed_to_stopped 时清零
    #[tokio::test]
    async fn last_error_code_tracks_failure_and_clears_on_recovery() {
        let guard = make_guard();
        assert_eq!(guard.last_error_code().await, None);

        guard.set_last_error("[I18N:GUARD_VRAM_OOM]").await;
        assert_eq!(
            guard.last_error_code().await.as_deref(),
            Some("GUARD_VRAM_OOM")
        );

        guard.clear_last_error().await;
        assert_eq!(guard.last_error_code().await, None);
        assert_eq!(guard.last_error().await, None);

        guard
            .set_last_error("[I18N:GUARD_RUNTIME_EXIT|detail=exit code 1]")
            .await;
        assert_eq!(
            guard.last_error_code().await.as_deref(),
            Some("GUARD_RUNTIME_EXIT")
        );

        guard.mark_running().await;
        assert_eq!(guard.status().await, ProcessStatus::Running);
        assert_eq!(guard.last_error_code().await, None);
        assert_eq!(guard.last_error().await, None);

        guard
            .set_last_error("model_aux_file_missing: missing mmproj")
            .await;
        assert_eq!(
            guard.last_error_code().await.as_deref(),
            Some("model_aux_file_missing")
        );

        assert!(guard.reset_failed_to_stopped().await);
        assert_eq!(guard.status().await, ProcessStatus::Stopped);
        assert_eq!(guard.last_error_code().await, None);
    }

    /// AC-7(Rust): `derive_error_code` 准确识别结构化错误码，拒绝路径/URL/时间戳/普通英文前缀误提取
    #[test]
    fn derive_error_code_rejects_paths_urls_and_plain_prefixes() {
        assert_eq!(derive_error_code("[I18N:GUARD_VRAM_OOM]"), "GUARD_VRAM_OOM");
        assert_eq!(
            derive_error_code("[I18N:GUARD_RUNTIME_EXIT|detail=exit code 1]"),
            "GUARD_RUNTIME_EXIT"
        );
        assert_eq!(
            derive_error_code("[I18N:engine.start_failed]"),
            "engine.start_failed"
        );
        assert_eq!(derive_error_code("[I18N:UNCLOSED_TAG"), "ENGINE_ERROR");
        assert_eq!(
            derive_error_code("model_aux_file_missing: missing mmproj"),
            "model_aux_file_missing"
        );
        assert_eq!(derive_error_code("CUDA_OOM: alloc failed"), "CUDA_OOM");

        // 严禁误提取 Windows 盘符路径、URL、时间戳、普通英文前缀
        assert_eq!(
            derive_error_code("C:\\llama\\llama-server.exe not found"),
            "ENGINE_ERROR"
        );
        assert_eq!(
            derive_error_code("http://127.0.0.1:8080 connection refused"),
            "ENGINE_ERROR"
        );
        assert_eq!(
            derive_error_code("12:34:56 startup failed"),
            "ENGINE_ERROR"
        );
        assert_eq!(
            derive_error_code("Error: something went wrong"),
            "ENGINE_ERROR"
        );
        assert_eq!(
            derive_error_code("Warning: fallback triggered"),
            "ENGINE_ERROR"
        );
    }

    #[test]
    fn process_registry_self_registers_all_five_slots_and_tracks_lifecycle_states() {
        let registry = ProcessRegistry::new();
        let compliance = DriverComplianceService::new();

        let g_lang = ProcessGuard::new_registered("language", registry.clone(), compliance.clone(), None);
        let g_emb = ProcessGuard::new_registered("embedding", registry.clone(), compliance.clone(), None);
        let g_trans = ProcessGuard::new_registered("translation", registry.clone(), compliance.clone(), None);
        let g_diff = ProcessGuard::new_registered("diffusion", registry.clone(), compliance.clone(), None);
        let g_aud = ProcessGuard::new_registered("audio", registry.clone(), compliance, None);

        assert_eq!(registry.registered_guard_count(), 5);
        assert!(registry.flush_all_logs_sync(Duration::from_millis(200)));

        // 5 态推进: Reserved -> Spawned -> Terminating -> Reaped
        let entry_id = registry.reserve("translation", 1);
        assert_eq!(registry.entry_state(entry_id), Some(ProcessLifecycleState::Reserved));
        #[cfg(windows)]
        registry.mark_spawned(entry_id, 4242, None, None);
        #[cfg(not(windows))]
        registry.mark_spawned(entry_id, 4242);
        assert_eq!(registry.entry_state(entry_id), Some(ProcessLifecycleState::Spawned));
        registry.mark_terminating(entry_id);
        assert_eq!(registry.entry_state(entry_id), Some(ProcessLifecycleState::Terminating));
        registry.mark_reaped(entry_id);
        assert_eq!(registry.entry_state(entry_id), None);

        // 失败分支: Reserved -> SpawnFailed (终态后自动移出活跃表)
        let failed_id = registry.reserve("audio", 2);
        assert_eq!(registry.entry_state(failed_id), Some(ProcessLifecycleState::Reserved));
        registry.mark_spawn_failed(failed_id);
        assert_eq!(registry.entry_state(failed_id), None);

        // 保持 5 个 guard 在作用域内存活，确认 drop 前均在册
        drop((g_lang, g_emb, g_trans, g_diff, g_aud));
    }

    #[tokio::test]
    async fn process_guard_suspended_spawn_job_assign_resume_and_registry_force_kill() {
        let registry = ProcessRegistry::new();
        let compliance = DriverComplianceService::new();
        let translation_guard = ProcessGuard::new_registered(
            "translation",
            registry.clone(),
            compliance,
            None,
        );

        #[cfg(windows)]
        let (exe, args) = (
            PathBuf::from("cmd.exe"),
            vec![
                "/C".to_string(),
                "ping -n 30 127.0.0.1 >nul".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (exe, args) = (
            PathBuf::from("/bin/sh"),
            vec!["-c".to_string(), "sleep 30".to_string()],
        );

        let engine = InstalledEngine {
            dir_name: "test-translation".to_string(),
            binary_path: exe,
            tier: crate::hardware::AccelerationTier::Cpu,
            build_num: None,
        };

        translation_guard
            .start(&engine, &args, &[])
            .await
            .expect("CREATE_SUSPENDED -> Job -> ResumeThread 应成功启动子进程");

        assert!(translation_guard.is_running().await);

        // 通过 ProcessRegistry::force_kill_all_sync 统一强杀，验证 translation 槽不会漏杀
        registry.force_kill_all_sync();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while translation_guard.is_running().await && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !translation_guard.is_running().await,
            "force_kill_all_sync 应终止已入册的 translation_guard 子进程"
        );
    }
}
