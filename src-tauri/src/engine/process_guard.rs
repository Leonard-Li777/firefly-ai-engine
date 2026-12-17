// engine/process_guard.rs
// llama-server 子进程守护器
// 功能：进程生命周期管理 + 实时 stderr/stdout 监控 + 错误结构化分类

use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify, broadcast};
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
    Log(String),
}

/// 内存环形日志缓冲上限（行）。与落盘文件互不影响：文件保留更长历史。
const LOG_BUFFER_CAPACITY: usize = 2000;

/// Windows NTSTATUS / Unix 信号退出码常量（跨平台权威归因）
const WIN_STATUS_ILLEGAL_INSTRUCTION: i32 = 0xC000_001D_u32 as i32;
const WIN_STATUS_DLL_NOT_FOUND: i32 = 0xC000_0135_u32 as i32;
const WIN_STATUS_ENTRYPOINT_NOT_FOUND: i32 = 0xC000_0139_u32 as i32;
const UNIX_SIGILL_SIGNAL: i32 = 4;
const LINUX_SIGILL_EXIT_CODE: i32 = 132;

/// `try_wait` 在退出码无特定归因时等待同代 `stderr` 管道排空的上限
const STDERR_DRAIN_WAIT_TIMEOUT: Duration = Duration::from_millis(80);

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
///
/// 两个条件缺一不可：
/// - `my_generation == current_generation`：期间没有任何 start / stop 推进代次，
///   说明没人主动换过进程，这次退出不是我们要求的；
/// - `!shutting_down`：本进程也不处于关闭流程中。
///
/// 只看 `shutting_down` 会误判：`start()` 在内部 `stop()` 之后会把它重置为 false，
/// 于是上一代监控任务看到的正是「非主动停止」，把正常的模型热切换记成崩溃。
fn is_unexpected_exit(my_generation: u64, current_generation: u64, shutting_down: bool) -> bool {
    my_generation == current_generation && !shutting_down
}

/// 进程守护器（单实例，单进程）
pub struct ProcessGuard {
    compliance: Arc<DriverComplianceService>,
    /// 当前子进程（Mutex 保证安全访问）
    child: Arc<Mutex<Option<Child>>>,
    /// 进程状态
    status: Arc<Mutex<ProcessStatus>>,
    /// 最近一次错误信息（供 UI 详细展示失败原因）
    last_error: Arc<Mutex<Option<String>>>,
    /// 运行期非致命 stderr 诊断槽 `(generation, reason, friendly_msg)`：
    /// Running 态命中非 DllMissing 错误时只落此槽、不杀停存活进程；仅当同代进程真实崩溃且退出码无明确归因时回填。
    last_stderr_diagnostic: Arc<Mutex<Option<(u64, DowngradeReason, String)>>>,
    /// 是否正在关闭
    shutting_down: Arc<AtomicBool>,
    /// 生命周期代次：每次 start / stop 递增。
    ///
    /// 监控任务启动时记住自己的代次，退出判定时先比对代次——
    /// 只有「代次未变」才说明没有任何人主动启停过，此时进程退出才是真异常。
    /// 仅靠 `shutting_down` 布尔会误判：`start()` 在 stop 之后会把它重置为 false，
    /// 于是上一个监控任务看到的正是「非主动停止」，把正常的模型切换记成崩溃。
    generation: Arc<AtomicU64>,
    /// 子进程是否属于「意外退出」（区别于启动前校验失败）。
    /// 仅此标志为真时，崩溃自愈守护任务才会自动重新拉起。
    crashed: Arc<AtomicBool>,
    /// 事件广播（通知调用方进程状态变化）
    event_tx: broadcast::Sender<ProcessEvent>,
    /// 当前引擎（用于错误回调时标记不合规）
    current_engine: Mutex<Option<InstalledEngine>>,
    /// 环形内存日志缓冲区（最多保留 2000 行，供 UI 实时查看与清空）
    log_buffer: Arc<Mutex<std::collections::VecDeque<String>>>,
    /// 日志落盘存储（可选）。崩溃 / 重启后靠它把上一轮日志读回内存缓冲。
    log_store: Option<Arc<RuntimeLogStore>>,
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
        let (event_tx, _) = broadcast::channel(64);
        let log_buffer = Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(
            LOG_BUFFER_CAPACITY,
        )));
        let log_store = log_dir
            .as_deref()
            .and_then(RuntimeLogStore::open)
            .map(Arc::new);

        // 回灌上一轮日志：崩溃后重启，界面第一眼就能看到崩溃前的最后一段输出
        if let Some(store) = &log_store {
            match log_buffer.try_lock() {
                Ok(mut buffer) => {
                    for line in store.read_tail(LOG_BUFFER_CAPACITY) {
                        buffer.push_back(line);
                    }
                    // 会话分隔行同步进内存，避免「文件里有、界面没有」
                    buffer.push_back(store.append_marker("引擎进程启动"));
                }
                Err(_) => {
                    store.append_marker("引擎进程启动");
                }
            }
        }

        Arc::new(ProcessGuard {
            compliance,
            child: Arc::new(Mutex::new(None)),
            status: Arc::new(Mutex::new(ProcessStatus::Stopped)),
            last_error: Arc::new(Mutex::new(None)),
            last_stderr_diagnostic: Arc::new(Mutex::new(None)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            crashed: Arc::new(AtomicBool::new(false)),
            event_tx,
            current_engine: Mutex::new(None),
            log_buffer,
            log_store,
        })
    }

    /// 订阅进程事件
    pub fn subscribe(&self) -> broadcast::Receiver<ProcessEvent> {
        self.event_tx.subscribe()
    }

    /// 获取历史日志列表
    pub async fn get_logs(&self) -> Vec<String> {
        let guard = self.log_buffer.lock().await;
        guard.iter().cloned().collect()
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

    /// 向缓冲区写入一条日志，并同步落盘（落盘失败静默降级）
    pub(crate) async fn append_log(&self, line: String) {
        {
            let mut guard = self.log_buffer.lock().await;
            if guard.len() >= LOG_BUFFER_CAPACITY {
                guard.pop_front();
            }
            guard.push_back(line.clone());
        }
        if let Some(store) = &self.log_store {
            store.append(&line);
        }
    }

    /// 日志文件路径（未启用落盘时为 None）
    pub fn log_file_path(&self) -> Option<PathBuf> {
        self.log_store.as_ref().map(|s| s.path().to_path_buf())
    }

    /// 启动 llama-server 子进程
    pub async fn start(
        self: &Arc<Self>,
        engine: &InstalledEngine,
        args: &[String],
        env_extras: &[(&str, &str)],
    ) -> Result<()> {
        // 1. 严格单例保障：如果内部已有托管的旧子进程，先执行彻底终止并等待。
        //    但若它其实已经退出（崩溃自愈重建、外部终止），直接回收句柄即可——
        //    否则会往运行日志里写一条误导性的「上层请求停止」，让人误以为有人主动停服。
        let already_exited = {
            let mut guard = self.child.lock().await;
            let exited = matches!(
                guard.as_mut().map(|c| c.try_wait()),
                Some(Ok(Some(_)))
            );
            if exited {
                // 取出并丢弃已退出的句柄（kill_on_drop 对已退出进程无副作用）
                guard.take();
            }
            exited
        };
        if !already_exited {
            let _ = self.stop().await;
        }

        // 2. 系统级孤儿进程清场：只终结「父进程已退出」的 llama-server.exe，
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

        // 更新状态
        {
            let mut status = self.status.lock().await;
            *status = ProcessStatus::Starting;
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

        // Windows App-Local VC++ 14.40+ 运行库水合：
        // 在线下载的 llama-server-impl.dll / llama.dll / ggml-*.dll 均采用 VS 2022 17.10+ constexpr std::mutex ABI，
        // 启动前补齐同级目录 >= 14.40 的 CRT DLL，彻底阻断旧版 System32 msvcp140.dll 触发 0xC0000005 崩溃。
        let engine_dir_owned = engine_dir.to_path_buf();
        match tokio::task::spawn_blocking(move || crate::win_proc::ensure_vc_runtime_for_dir(&engine_dir_owned)).await {
            Ok(Err(e)) => warn!("llama-server 目录 VC++ 运行库水合失败（继续尝试启动）: {}", e),
            Err(e) => warn!("llama-server 目录 VC++ 运行库水合任务异常（继续尝试启动）: {}", e),
            Ok(Ok(_)) => {}
        }

        let mut cmd = Command::new(&engine.binary_path);
        cmd.args(args);

        // 句柄被 drop 时强制终止子进程，杜绝 panic 或异常时孤儿泄漏
        cmd.kill_on_drop(true);

        // 记录完整的启动指令行到日志缓冲区，供前端日志查看器实时查看
        let full_launch_cmd = format!(
            "[cmd] {:?} {}",
            engine.binary_path,
            args.join(" ")
        );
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

        // 抑制 llama-server 控制台窗口闪烁
        crate::win_proc::apply_no_window(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("[I18N:GUARD_SPAWN_FAILED|detail={}]", e))?;

        // 关联到 Windows Job Object (确保宿主进程终止/崩溃/热更新重载时，内核自动连带强杀 llama-server.exe)
        if let Some(pid) = child.id() {
            crate::win_proc::assign_pid_to_job(pid);
        }

        // 异步监控 stdout
        if let Some(stdout) = child.stdout.take() {
            let tx = self.event_tx.clone();
            let guard_arc = self.clone();
            tokio::spawn(async move {
                let reader = BufReader::new(stdout);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!("[llama-stdout] {}", line);

                    // 检测 server listening 日志仅用于观测记录：
                    // 严禁在此处提前把 ProcessStatus::Starting 改为 ProcessStatus::Running 或广播 ProcessEvent::Ready！
                    // 唯一合法就绪权威是 engine/mod.rs 在 wait_ready(/health == 200) 且
                    // proxy_state.set_target_port 完成后调用的 guard.mark_running()，
                    // 避免模型尚未加载完毕或反代端口未就绪时提前上报 ready 导致队列抢跑或事件与状态脑裂。
                    if line.contains("server listening") || line.contains("listening on") {
                        info!("llama-server 监听日志已捕获，等待 /health 200 与反代就绪确认");
                    }

                    let formatted = format!("[stdout] {}", line);
                    guard_arc.append_log(formatted.clone()).await;
                    let _ = tx.send(ProcessEvent::Log(formatted));
                }
            });
        }

        // 本代 stderr 管道排空完成信号（供 try_wait 在退出码无特定归因时有界等待）
        let stderr_done = Arc::new(Notify::new());

        // 异步监控 stderr（带代次隔离 + 生命周期状态门控 + 单次跃迁守卫）
        if let Some(stderr) = child.stderr.take() {
            let tx = self.event_tx.clone();
            let compliance = self.compliance.clone();
            let engine_clone = engine.clone();
            let shutting_down = self.shutting_down.clone();
            let guard_arc = self.clone();
            let status = self.status.clone();
            let last_error = self.last_error.clone();
            let generation_clone = self.generation.clone();
            let last_stderr_diagnostic = self.last_stderr_diagnostic.clone();
            let stderr_done_clone = stderr_done.clone();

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
                                    // 锁顺序严格遵循 status -> last_error，且仅允许 Starting -> Failed 单次跃迁
                                    *s = ProcessStatus::Failed;
                                    let mut err = last_error.lock().await;
                                    *err = Some(friendly_msg.clone());
                                }
                                decision
                            }
                        };

                        match action {
                            StderrClassifiedAction::FailStartup => {
                                warn!("启动期检测到致命错误 ({:?}): {}", reason, line);
                                if reason.is_engine_incompatibility() {
                                    let binary_str =
                                        engine_clone.binary_path.to_string_lossy().to_string();
                                    compliance
                                        .mark_non_compliant(&binary_str, reason.clone(), None)
                                        .await;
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
                                    let mut err = last_error.lock().await;
                                    *err = Some(Self::friendly_error_message(&line));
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

                // 通知 try_wait 本代 stderr 已排空（单生产者存 permit，无丢失唤醒）
                stderr_done_clone.notify_one();
            });
        } else {
            stderr_done.notify_one();
        }

        // 启动后台 wait 任务监听子进程生命周期（异常退出时将状态置为 Failed）
        let status_clone = self.status.clone();
        let shutting_down_clone = self.shutting_down.clone();
        let last_error_clone = self.last_error.clone();
        let compliance_clone = self.compliance.clone();
        let engine_clone = engine.clone();
        let tx_clone = self.event_tx.clone();
        let guard_arc = self.clone();
        let generation_clone = self.generation.clone();
        let crashed_clone = self.crashed.clone();
        let last_stderr_diagnostic_clone = self.last_stderr_diagnostic.clone();
        let stderr_done_wait = stderr_done.clone();

        let mut guard = self.child.lock().await;
        *guard = Some(child);

        // 后台监听子进程退出
        let child_ref = self.child.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let poll_result = {
                    let mut guard = child_ref.lock().await;
                    let child_opt: &mut Option<Child> = &mut *guard;
                    if let Some(ref mut c) = child_opt {
                        match c.try_wait() {
                            Ok(Some(exit_status)) => {
                                child_opt.take();
                                Some(Ok(exit_status))
                            }
                            Ok(None) => None,
                            Err(e) => {
                                child_opt.take();
                                Some(Err(e))
                            }
                        }
                    } else {
                        break;
                    }
                };

                match poll_result {
                    Some(Ok(exit_status)) => {
                        // 代次已被推进 ⇒ 期间发生过新的 start / stop：
                        // 本次退出属于正常生命周期切换，一律不记异常退出、不置 Failed、不触发崩溃自愈。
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
                                let _ = tokio::time::timeout(
                                    STDERR_DRAIN_WAIT_TIMEOUT,
                                    stderr_done_wait.notified(),
                                )
                                .await;
                                let mut diag = last_stderr_diagnostic_clone.lock().await;
                                classified = take_matching_diagnostic(&mut diag, my_gen);
                            }

                            // 单次跃迁守卫：若 status 已被同代 FailStartup 置为 Failed 或已 Stopped，
                            // 严禁覆写精确 last_error、严禁重复 mark_non_compliant 与重复发送 FatalError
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
                                    crashed_clone.store(true, Ordering::SeqCst);
                                    *s = ProcessStatus::Failed;
                                    let mut err = last_error_clone.lock().await;
                                    if let Some((_, ref msg)) = classified {
                                        *err = Some(msg.clone());
                                    } else if err.is_none() {
                                        let detail = format_exit_status_detail(
                                            exit_status.code(),
                                            signal,
                                        );
                                        *err = Some(if was_running {
                                            format!("[I18N:GUARD_RUNTIME_EXIT|detail={}]", detail)
                                        } else {
                                            format!(
                                                "[I18N:GUARD_STARTUP_EXCEPTION|detail={}]",
                                                detail
                                            )
                                        });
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

                                // 仅当退出码/信号或同代诊断槽给出明确归因时才发送 FatalError；
                                // 仅引擎不兼容类错误（驱动过旧 / 缺 DLL / 非法指令）才拉黑二进制，OOM 等非兼容错误绝不拉黑
                                if let Some((reason, msg)) = classified {
                                    if reason.is_engine_incompatibility() {
                                        let binary_str =
                                            engine_clone.binary_path.to_string_lossy().to_string();
                                        compliance_clone
                                            .mark_non_compliant(&binary_str, reason.clone(), None)
                                            .await;
                                    }
                                    guard_arc
                                        .append_log(format!("[guard] {}", msg))
                                        .await;
                                    let proc_err = ProcessError {
                                        kind: reason,
                                        message: msg,
                                        raw: format!("exit_status: {:?}", exit_status),
                                    };
                                    let _ = tx_clone.send(ProcessEvent::FatalError(proc_err));
                                }
                            }
                        }
                        break;
                    }
                    None => {}
                    Some(Err(e)) => {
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
                                    true
                                }
                            };
                            if transitioned {
                                warn!("等待 llama-server 出错: {}", e);
                                guard_arc
                                    .append_log(format!("[guard] 等待 llama-server 出错: {}", e))
                                    .await;
                            }
                        }
                        break;
                    }
                }
            }
        });

        info!("llama-server 子进程已启动");
        Ok(())
    }

    /// 获取最近一次错误详情
    pub async fn last_error(&self) -> Option<String> {
        self.last_error.lock().await.clone()
    }

    /// 子进程是否刚刚「意外退出」（区别于启动前的校验类失败）
    ///
    /// 崩溃自愈守护任务只在此标志为真时接管重启；校验类失败（模型缺失等）
    /// 重试也没意义，必须由用户修复配置，故不置位。
    pub fn is_crashed(&self) -> bool {
        self.crashed.load(Ordering::SeqCst)
    }

    /// 清除崩溃标记（自愈守护在「接管 / 放弃接管」时调用，避免同一崩溃被反复处理）
    pub fn clear_crash_flag(&self) {
        self.crashed.store(false, Ordering::SeqCst);
    }

    /// 清除最近一次错误
    pub async fn clear_last_error(&self) {
        let mut err = self.last_error.lock().await;
        *err = None;
    }

    /// 当进程处于 [`ProcessStatus::Failed`] 时，清除错误并复位回 [`ProcessStatus::Stopped`]
    ///
    /// 供「新引擎下载完成自动切换 / 用户手动切换引擎」场景消除历史启动失败残态，
    /// 锁顺序与 [`Self::set_last_error`] / [`Self::mark_running`] 保持一致（status → last_error）。
    pub async fn reset_failed_to_stopped(&self) -> bool {
        let mut status = self.status.lock().await;
        if *status != ProcessStatus::Failed {
            return false;
        }
        *status = ProcessStatus::Stopped;
        let mut err = self.last_error.lock().await;
        *err = None;
        self.crashed.store(false, Ordering::SeqCst);
        true
    }

    /// 记录最近一次错误，并把进程状态置为 [`ProcessStatus::Failed`]
    ///
    /// 供**启动前的校验类失败**使用（如未检测到 GGUF 模型、引擎二进制缺失、
    /// 模型文件不存在）。这类错误在拉起子进程之前就已返回，不会进入下方的
    /// 子进程监控循环，因此不会被自动记录——必须显式落库，否则
    /// `/api/engine/status` 的 `last_error` 恒为 `None`，
    /// 引擎前端（Footer 错误行 / 错误分析侧边栏）无从展示失败原因。
    ///
    /// 锁顺序与 [`Self::mark_running`] 保持一致（status → last_error），避免死锁。
    pub async fn set_last_error(&self, message: impl Into<String>) {
        let mut status = self.status.lock().await;
        *status = ProcessStatus::Failed;
        let mut err = self.last_error.lock().await;
        *err = Some(message.into());
    }

    /// 标记运行成功状态并广播唯一权威 Ready 事件
    pub async fn mark_running(&self) {
        let mut status = self.status.lock().await;
        *status = ProcessStatus::Running;
        let mut err = self.last_error.lock().await;
        *err = None;
        drop(err);
        drop(status);
        let _ = self.event_tx.send(ProcessEvent::Ready);
    }

    /// 生成受控错误码（由 UI 层通过 t() 本地化展示，严禁后端硬编码中文）
    fn friendly_error_message(raw: &str) -> String {
        let lower = raw.to_lowercase();
        if lower.contains("cuda out of memory")
            || lower.contains("failed to allocate")
            || lower.contains("out of memory")
        {
            "[I18N:GUARD_VRAM_OOM]".to_string()
        } else if lower.contains("cuda error") || lower.contains("driver version insufficient") {
            "[I18N:GUARD_NVIDIA_DRIVER_LOW]".to_string()
        } else if lower.contains(".dll") || lower.contains("cannot find") {
            "[I18N:GUARD_MISSING_DLL]".to_string()
        } else if lower.contains("vulkan allocation failed") {
            "[I18N:GUARD_VULKAN_OOM]".to_string()
        } else {
            format!(
                "[I18N:GUARD_STARTUP_EXCEPTION|detail={}]",
                &raw[..raw.len().min(120)]
            )
        }
    }

    /// 等待 llama-server 就绪（健康检测端口可达）
    pub async fn wait_ready(&self, port: u16, timeout_secs: u64) -> Result<()> {
        // 本机回环探测必须绕过系统代理：reqwest 默认客户端会读取 HTTP_PROXY/HTTPS_PROXY
        // 环境变量，导致发往 127.0.0.1 的健康检查被路由到代理上而永远失败（项目内
        // server/proxy.rs 的客户端同样显式 no_proxy）。单次探测 2 秒超时防止代理挂起阻塞。
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| anyhow!("[I18N:GUARD_HEALTH_CLIENT_FAILED|detail={}]", e))?;
        let health_url = format!("http://127.0.0.1:{}/health", port);

        let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);

        loop {
            if std::time::Instant::now() > deadline {
                return Err(anyhow!(
                    "[I18N:GUARD_STARTUP_TIMEOUT|secs={}|port={}]",
                    timeout_secs, port
                ));
            }

            // 子进程若已退出（崩溃、缺 DLL、被外部 taskkill 等），继续空等只会白耗预算，
            // 立即失败以便上层尽快走错误落库 / 降级链路。
            if !self.is_running().await {
                return Err(anyhow!("[I18N:GUARD_PROCESS_EXITED|port={}]", port));
            }

            // HTTP 健康探测：TCP 可达不代表模型已加载完成，
            // llama-server 的 /health 在模型加载完毕前会返回 503，只有加载完成后才返回 200，
            // 以此确保「已就绪」状态与日志中 `listening on` 信号（模型加载完成）保持一致
            match client.get(&health_url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    info!("llama-server 健康检查通过，端口 {} 已就绪", port);
                    return Ok(());
                }
                _ => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }

    /// 获取当前状态
    pub async fn status(&self) -> ProcessStatus {
        self.status.lock().await.clone()
    }

    /// 停止子进程（强制终止，确保完全释放 GPU 显存）
    pub async fn stop(&self) -> Result<()> {
        self.shutting_down.store(true, Ordering::SeqCst);
        // 推进代次：正在运行的监控任务据此判定「本次退出是主动停止，不是崩溃」
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.last_stderr_diagnostic.lock().await = None;

        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            info!("正在终止 llama-server 子进程...");
            self.append_log("[guard] 上层请求停止 llama-server，正在终止子进程".to_string())
                .await;

            // 先尝试优雅终止
            #[cfg(windows)]
            {
                // Windows：直接 kill（无 SIGTERM）
                let _ = child.kill().await;
            }
            #[cfg(not(windows))]
            {
                let pid = child.id().unwrap_or(0);
                if pid > 0 {
                    unsafe {
                        libc::kill(pid as i32, libc::SIGTERM);
                    }
                    // 等待 3 秒优雅退出
                    tokio::select! {
                        _ = child.wait() => {},
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {
                            warn!("优雅终止超时，强制 kill");
                            let _ = child.kill().await;
                        }
                    }
                } else {
                    let _ = child.kill().await;
                }
            }

            // 等待进程退出
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;

            info!("llama-server 子进程已终止，GPU 显存已释放");
        }

        // 终结任何可能遗漏的残留孤儿进程（确保显存彻底释放）
        crate::win_proc::kill_stale_llama_servers(None);

        {
            let mut status = self.status.lock().await;
            *status = ProcessStatus::Stopped;
        }

        Ok(())
    }

    /// 获取当前托管子进程 PID（无存活子进程返回 None）
    pub async fn current_pid(&self) -> Option<u32> {
        let guard = self.child.lock().await;
        guard.as_ref().and_then(|c| c.id())
    }

    /// 进程树级强杀并有界等待回收（Spec §2.2.3 / §2.5 P0 抢占与软取消超窗兜底路径）。
    ///
    /// 返回本次被终止回收的 PID 列表，供上层交由 `PlatformProbe::prove_reclaim(pids)`
    /// 执行物理显存归零实证（严禁仅凭此函数返回或 Drop 判定物理显存已释放）。
    pub async fn terminate_and_reap(&self, timeout: Duration) -> Result<Vec<u32>> {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.last_stderr_diagnostic.lock().await = None;

        let mut reaped_pids = Vec::new();
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            if let Some(pid) = child.id() {
                reaped_pids.push(pid);
            }
            warn!(
                "[guard] 触发进程树级 terminate_and_reap (pids={:?}, timeout={:?})",
                reaped_pids, timeout
            );
            self.append_log(format!(
                "[guard] 触发进程树级 terminate_and_reap (pids={:?})",
                reaped_pids
            ))
            .await;

            #[cfg(windows)]
            {
                let _ = child.kill().await;
            }
            #[cfg(not(windows))]
            {
                if let Some(pid) = reaped_pids.first().copied() {
                    unsafe {
                        libc::kill(pid as i32, libc::SIGKILL);
                    }
                }
                let _ = child.kill().await;
            }

            let _ = tokio::time::timeout(timeout, child.wait()).await;
        }
        drop(guard);

        // 兜底清扫无父进程的残留孤儿
        crate::win_proc::kill_stale_llama_servers(None);

        {
            let mut status = self.status.lock().await;
            *status = ProcessStatus::Stopped;
        }

        Ok(reaped_pids)
    }

    /// 检查进程是否仍在运行
    pub async fn is_running(&self) -> bool {
        let mut guard = self.child.lock().await;
        if let Some(ref mut child) = *guard {
            match child.try_wait() {
                Ok(None) => true,  // 还在运行
                Ok(Some(_)) | Err(_) => false,
            }
        } else {
            false
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // 确保进程不会成为僵尸进程
        // 通过 tokio::spawn 在单独任务中终止
        if let Ok(mut child_guard) = self.child.try_lock() {
            if let Some(mut child) = child_guard.take() {
                std::thread::spawn(move || {
                    let _ = child.start_kill();
                });
            }
        }
    }
}

/// 对 `stderr` 中未命中驱动合规致命规则的错误行进行状态敏感分类。
///
/// 背景：`llama-server` 运行期间单次推理失败（例如系统虚拟内存紧张时抛出
/// `srv send_error: task id = 2774, error: got exception: bad allocation`）会包含 `"error:"`，
/// 但进程本身并未退出。若不区分进程当前是否处于 `Starting`，会误把运行中的服务置为
/// `ProcessStatus::Failed`，导致桌面端看到 `rawStatus="error"` 却不触发重启。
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
    ///
    /// 回归背景：`start()` 内部先 `stop()` 再重置 `shutting_down=false`，
    /// 上一代监控任务因此把「模型热切换导致的退出」误记成 `[guard] 异常退出: ExitStatus(1)`，
    /// 用户侧看到的就是「一次调用失败 → 引擎报异常退出」。
    #[test]
    fn unexpected_exit_requires_same_generation_and_not_shutting_down() {
        // 真崩溃：没人启停过，也不在关闭流程
        assert!(is_unexpected_exit(3, 3, false));
        // 已被新的 start / stop 取代：属正常生命周期切换
        assert!(!is_unexpected_exit(3, 4, false));
        assert!(!is_unexpected_exit(3, 5, true));
        // 主动停止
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

    /// 校验类失败必须能落库：状态置为 Failed 且 last_error 有值，
    /// 否则 `/api/engine/status` 的 last_error 恒为 None，前端无法展示。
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

    /// Failed 状态不应阻止重试：`start_service` 只对 Running / Starting 提前返回。
    #[tokio::test]
    async fn failed_status_is_retryable() {
        let guard = make_guard();
        guard.set_last_error("首次失败").await;

        let status = guard.status().await;
        assert_ne!(status, ProcessStatus::Running);
        assert_ne!(status, ProcessStatus::Starting);
    }

    /// 清空错误不应改变进程状态（与 set_last_error 的语义区分）。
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
        // 不管当前是否有残留进程，函数应安全返回计数值而不崩溃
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

    /// 运行期单次推理报错（如 bad allocation）不应把 Running 进程误判为 StartupFailure。
    #[test]
    fn runtime_request_error_does_not_mark_running_process_failed() {
        let runtime_line =
            "3.43.960.416 E srv    send_error: task id = 2774, error: got exception: bad allocation";
        assert_eq!(
            classify_stderr_non_fatal_error(runtime_line, ProcessStatus::Running),
            StderrErrorAction::RuntimeRequestError
        );
        // 启动阶段同类错误仍应判为启动失败
        assert_eq!(
            classify_stderr_non_fatal_error(runtime_line, ProcessStatus::Starting),
            StderrErrorAction::StartupFailure
        );
        // 端口绑定失败无论阶段均属启动/监听失败
        assert_eq!(
            classify_stderr_non_fatal_error(
                "couldn't bind HTTP server socket",
                ProcessStatus::Running
            ),
            StderrErrorAction::StartupFailure
        );
        // 普通日志行忽略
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
        // Running 态：DllMissing 直接忽略；OOM/驱动/指令集仅落诊断槽不杀停健康进程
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
        // Stopped / Failed 态一律忽略
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::GpuOom, ProcessStatus::Stopped),
            StderrClassifiedAction::Ignore
        );
        assert_eq!(
            decide_stderr_classified_action(&DowngradeReason::GpuOom, ProcessStatus::Failed),
            StderrClassifiedAction::Ignore
        );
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

    /// 代次隔离回归：旧代次诊断槽严禁影响新代次退出归因；同代次诊断槽在 exit code 1 时正确回填
    #[test]
    fn diagnostic_slot_enforces_generation_isolation() {
        let mut slot = Some((
            2_u64,
            DowngradeReason::GpuOom,
            "[I18N:GUARD_VRAM_OOM]".to_string(),
        ));
        // 错代（my_gen=3 读取 gen=2 的诊断）必须返回 None 并清空
        assert_eq!(take_matching_diagnostic(&mut slot, 3), None);
        assert!(slot.is_none());

        // 同代（my_gen=3 读取 gen=3 的诊断）正确回填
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
}

