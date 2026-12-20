// app_log.rs
//! 应用级日志落盘：统一异步批量轮转日志器（`AsyncRotatingLogWriter`）+ tracing 输出 + panic 现场
//!
//! 与 `engine::log_store` 的区别：
//! - `log_store::runtime.log`：llama-server 子进程的 stdout/stderr（UI「运行日志」面板）
//! - 本模块 `app.log`：引擎宿主进程自身的 tracing 日志与 panic 现场
//!
//! 两者复用同一套标准库原语实现的 [`AsyncRotatingLogWriter`]（零外部队列依赖）：
//! - 单一 `Arc<(Mutex<LogQueueState>, Condvar)>` + 独立后台写线程（16 KB `BufWriter<File>`）
//! - 锁内仅做 O(1) 队列入队 / `mem::take` 批次换出，所有文件 `write_all`/`flush`/`rename` 一律锁外执行
//! - 仅后台写线程在 `BufWriter::flush()` 成功后推进连续完成水位 `settled_seq`
//! - 运行期超 `MAX_FILE_BYTES` 执行 Windows 两级安全轮转（`flush -> drop -> rename -> reopen`），
//!   遇占锁失败绝不 `sleep`，以 500ms × 10 次自然节拍重试、放弃后进入 60s 冷却，超 `4 × MAX_FILE_BYTES` 截断并告警

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

/// `app.log` 异步队列容量上限
pub const APP_LOG_CHANNEL_CAPACITY: usize = 2048;
/// `runtime.log` 异步队列容量上限
pub const RUNTIME_LOG_CHANNEL_CAPACITY: usize = 4096;
/// 低流量定时刷盘间隔（毫秒）
pub const LOG_FLUSH_INTERVAL_MS: u64 = 250;
/// 后台写线程 `BufWriter` 缓冲区大小（16 KB）
pub const LOG_BUF_WRITER_CAPACITY: usize = 16 * 1024;
/// 单文件轮转上限（8 MB），超过滚动为 `<name>.1`
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 反向分块尾读步长（64 KB）
pub const LOG_TAIL_CHUNK_BYTES: usize = 64 * 1024;

/// 批次立即刷盘条数阈值
const LOG_BATCH_FLUSH_THRESHOLD: usize = 64;
/// 轮转占锁重试间隔（毫秒）
const ROTATION_RETRY_INTERVAL_MS: u64 = 500;
/// 轮转占锁单轮最大重试次数
const ROTATION_MAX_RETRIES: u32 = 10;
/// 轮转放弃后冷却时长（秒）
const ROTATION_COOLDOWN_SECS: u64 = 60;

/// 全局 panic/abort 标记：置位后后台写线程尽快释放 `BufWriter` 句柄以便 panic hook 尽力直写 `app.log`
static ABORTING: AtomicBool = AtomicBool::new(false);

/// 显式 `flush` 结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushResult {
    /// 已推进至目标序号（返回当前 `settled_seq`）
    Flushed(u64),
    /// 在预算内未全部落盘（返回当前 `settled_seq`）
    TimedOut(u64),
}

struct LogRecord {
    seq: u64,
    bytes: Vec<u8>,
}

struct LogQueueState {
    queue: VecDeque<LogRecord>,
    capacity: usize,
    enq_seq: u64,
    /// 连续完成水位：仅后台写线程在 `BufWriter::flush()` 成功或 `clear()` 完成后推进
    settled_seq: u64,
    dropped_count: u64,
    dropped_max_seq: u64,
    flush_requested_seq: u64,
    clear_boundary_seq: u64,
    clear_pending: bool,
    shutdown: bool,
    writer_thread_id: Option<ThreadId>,
}

#[derive(Clone)]
pub(crate) struct WriterConfig {
    pub capacity: usize,
    pub max_file_bytes: u64,
    pub flush_interval: Duration,
    pub rotation_retry_interval: Duration,
    pub rotation_max_retries: u32,
    pub rotation_cooldown: Duration,
    pub thread_name: String,
}

impl WriterConfig {
    pub fn app_log() -> Self {
        Self {
            capacity: APP_LOG_CHANNEL_CAPACITY,
            max_file_bytes: MAX_FILE_BYTES,
            flush_interval: Duration::from_millis(LOG_FLUSH_INTERVAL_MS),
            rotation_retry_interval: Duration::from_millis(ROTATION_RETRY_INTERVAL_MS),
            rotation_max_retries: ROTATION_MAX_RETRIES,
            rotation_cooldown: Duration::from_secs(ROTATION_COOLDOWN_SECS),
            thread_name: "app-log-writer".to_string(),
        }
    }

    pub fn runtime_log() -> Self {
        Self {
            capacity: RUNTIME_LOG_CHANNEL_CAPACITY,
            max_file_bytes: MAX_FILE_BYTES,
            flush_interval: Duration::from_millis(LOG_FLUSH_INTERVAL_MS),
            rotation_retry_interval: Duration::from_millis(ROTATION_RETRY_INTERVAL_MS),
            rotation_max_retries: ROTATION_MAX_RETRIES,
            rotation_cooldown: Duration::from_secs(ROTATION_COOLDOWN_SECS),
            thread_name: "runtime-log-writer".to_string(),
        }
    }
}

/// 统一异步批量轮转日志器（供 `app_log.rs` 与 `engine/log_store.rs` 复用）
pub(crate) struct AsyncRotatingLogWriter {
    path: PathBuf,
    shared: Arc<(Mutex<LogQueueState>, Condvar)>,
    rotation_gen: Arc<AtomicU64>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// 测试用 I/O 钩子（仅 `#[cfg(test)]` 可见，零生产开销）
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestIoHooks {
    pub before_write_batch: Option<Box<dyn Fn(u64, u64) + Send + Sync>>,
    pub fail_write_once: AtomicBool,
    pub fail_rename: AtomicBool,
    pub rename_attempts: std::sync::atomic::AtomicU32,
}

impl AsyncRotatingLogWriter {
    pub fn new(path: PathBuf, config: WriterConfig) -> Self {
        #[cfg(test)]
        {
            Self::new_with_hooks(path, config, None)
        }
        #[cfg(not(test))]
        {
            Self::new_inner(path, config)
        }
    }

    #[cfg(not(test))]
    fn new_inner(path: PathBuf, config: WriterConfig) -> Self {
        let shared = Arc::new((
            Mutex::new(LogQueueState {
                queue: VecDeque::with_capacity(config.capacity.min(256)),
                capacity: config.capacity.max(1),
                enq_seq: 0,
                settled_seq: 0,
                dropped_count: 0,
                dropped_max_seq: 0,
                flush_requested_seq: 0,
                clear_boundary_seq: 0,
                clear_pending: false,
                shutdown: false,
                writer_thread_id: None,
            }),
            Condvar::new(),
        ));

        let shared_bg = Arc::clone(&shared);
        let rotation_gen = Arc::new(AtomicU64::new(0));
        let rotation_gen_bg = Arc::clone(&rotation_gen);
        let path_bg = path.clone();
        let thread_name = config.thread_name.clone();
        let handle = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                writer_loop(path_bg, config, shared_bg, rotation_gen_bg);
            })
            .ok();

        Self {
            path,
            shared,
            rotation_gen,
            worker: Mutex::new(handle),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_hooks(
        path: PathBuf,
        config: WriterConfig,
        hooks: Option<Arc<TestIoHooks>>,
    ) -> Self {
        let shared = Arc::new((
            Mutex::new(LogQueueState {
                queue: VecDeque::with_capacity(config.capacity.min(256)),
                capacity: config.capacity.max(1),
                enq_seq: 0,
                settled_seq: 0,
                dropped_count: 0,
                dropped_max_seq: 0,
                flush_requested_seq: 0,
                clear_boundary_seq: 0,
                clear_pending: false,
                shutdown: false,
                writer_thread_id: None,
            }),
            Condvar::new(),
        ));

        let shared_bg = Arc::clone(&shared);
        let rotation_gen = Arc::new(AtomicU64::new(0));
        let rotation_gen_bg = Arc::clone(&rotation_gen);
        let path_bg = path.clone();
        let thread_name = config.thread_name.clone();
        let handle = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                writer_loop(path_bg, config, shared_bg, rotation_gen_bg, hooks);
            })
            .ok();

        Self {
            path,
            shared,
            rotation_gen,
            worker: Mutex::new(handle),
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 轮转代次（每次成功 rename 递增，供 `read_tail` 检测并发轮转并重试防重读）
    pub fn rotation_gen(&self) -> u64 {
        self.rotation_gen.load(Ordering::Acquire)
    }

    /// 非阻塞入队（满队列执行 drop-oldest，严禁在此推进 `settled_seq`）
    pub fn enqueue(&self, bytes: Vec<u8>) -> u64 {
        if bytes.is_empty() {
            return self.current_enq_seq();
        }
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.enq_seq = state.enq_seq.saturating_add(1);
        let seq = state.enq_seq;
        if state.queue.len() >= state.capacity {
            if let Some(oldest) = state.queue.pop_front() {
                state.dropped_count = state.dropped_count.saturating_add(1);
                state.dropped_max_seq = state.dropped_max_seq.max(oldest.seq);
            }
        }
        state.queue.push_back(LogRecord { seq, bytes });
        if state.queue.len() == 1 || state.queue.len() >= LOG_BATCH_FLUSH_THRESHOLD {
            cvar.notify_one();
        }
        seq
    }

    fn current_enq_seq(&self) -> u64 {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.enq_seq
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn settled_seq(&self) -> u64 {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.settled_seq
    }

    /// 判断当前线程是否就是本日志器的后台写线程（供 `panic_hook` 避免自等待）
    pub fn is_current_thread_writer(&self) -> bool {
        let cur = thread::current().id();
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.writer_thread_id == Some(cur)
    }

    /// 显式限时刷盘：等待后台写线程将截至调用时刻的全部记录落盘
    pub fn flush(&self, timeout: Duration) -> FlushResult {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let target = state.enq_seq;
        if state.settled_seq >= target {
            return FlushResult::Flushed(state.settled_seq);
        }
        if target > state.flush_requested_seq {
            state.flush_requested_seq = target;
        }
        cvar.notify_one();

        let deadline = Instant::now() + timeout;
        while state.settled_seq < target {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                let settled = state.settled_seq;
                drop(state);
                eprintln!(
                    "[async-log] flush 超时 (path={:?}, target={}, settled={})",
                    self.path, target, settled
                );
                return FlushResult::TimedOut(settled);
            };
            let (guard, wait_res) = cvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if state.settled_seq >= target {
                break;
            }
            if wait_res.timed_out() {
                let settled = state.settled_seq;
                drop(state);
                eprintln!(
                    "[async-log] flush 超时 (path={:?}, target={}, settled={})",
                    self.path, target, settled
                );
                return FlushResult::TimedOut(settled);
            }
        }
        FlushResult::Flushed(state.settled_seq)
    }

    /// 清空屏障：锁内锚定 `clear_boundary_seq = enq_seq` 丢弃旧队列待写记录，
    /// 通知写线程完成在途批次后在锁外删当前文件与 `.1` 备份并推进 `settled_seq >= boundary`
    pub fn clear(&self, timeout: Duration) -> FlushResult {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let boundary = state.enq_seq;
        state.queue.retain(|rec| rec.seq > boundary);
        state.clear_boundary_seq = state.clear_boundary_seq.max(boundary);
        state.clear_pending = true;
        state.dropped_count = 0;
        if boundary > state.flush_requested_seq {
            state.flush_requested_seq = boundary;
        }
        cvar.notify_one();

        let deadline = Instant::now() + timeout;
        while state.clear_pending || state.settled_seq < boundary {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                let settled = state.settled_seq;
                drop(state);
                eprintln!(
                    "[async-log] clear 等待超时 (path={:?}, boundary={}, settled={})",
                    self.path, boundary, settled
                );
                return FlushResult::TimedOut(settled);
            };
            let (guard, wait_res) = cvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if !state.clear_pending && state.settled_seq >= boundary {
                break;
            }
            if wait_res.timed_out() {
                let settled = state.settled_seq;
                drop(state);
                eprintln!(
                    "[async-log] clear 等待超时 (path={:?}, boundary={}, settled={})",
                    self.path, boundary, settled
                );
                return FlushResult::TimedOut(settled);
            }
        }
        FlushResult::Flushed(state.settled_seq)
    }

    /// 优雅停止后台写线程（刷盘后退出）
    pub fn shutdown(&self, timeout: Duration) {
        let _ = self.flush(timeout);
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            cvar.notify_all();
        }
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(handle) = worker.take() {
                if handle.thread().id() != thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for AsyncRotatingLogWriter {
    fn drop(&mut self) {
        // 析构时尽量刷盘并退出后台写线程（单测 drop(store) 后立刻 reopen 可读到完整内容）
        self.shutdown(Duration::from_millis(500));
    }
}

fn rotated_path_for(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.1", path.display()))
}

fn open_append_buf(path: &Path) -> Option<(BufWriter<File>, u64)> {
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => {
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            Some((BufWriter::with_capacity(LOG_BUF_WRITER_CAPACITY, file), len))
        }
        Err(e) => {
            eprintln!("[async-log] 打开日志文件失败 {:?}: {}", path, e);
            None
        }
    }
}

#[cfg(not(test))]
fn writer_loop(
    path: PathBuf,
    config: WriterConfig,
    shared: Arc<(Mutex<LogQueueState>, Condvar)>,
    rotation_gen: Arc<AtomicU64>,
) {
    writer_loop_impl(path, config, shared, rotation_gen);
}

#[cfg(test)]
fn writer_loop(
    path: PathBuf,
    config: WriterConfig,
    shared: Arc<(Mutex<LogQueueState>, Condvar)>,
    rotation_gen: Arc<AtomicU64>,
    hooks: Option<Arc<TestIoHooks>>,
) {
    writer_loop_impl(path, config, shared, rotation_gen, hooks);
}

#[cfg(not(test))]
fn writer_loop_impl(
    path: PathBuf,
    config: WriterConfig,
    shared: Arc<(Mutex<LogQueueState>, Condvar)>,
    rotation_gen: Arc<AtomicU64>,
) {
    writer_loop_core(path, config, shared, rotation_gen, None::<()>)
}

#[cfg(test)]
fn writer_loop_impl(
    path: PathBuf,
    config: WriterConfig,
    shared: Arc<(Mutex<LogQueueState>, Condvar)>,
    rotation_gen: Arc<AtomicU64>,
    hooks: Option<Arc<TestIoHooks>>,
) {
    writer_loop_core(path, config, shared, rotation_gen, hooks)
}

#[cfg(not(test))]
fn hook_before_write(_hooks: &Option<()>, _first: u64, _last: u64) {}
#[cfg(test)]
fn hook_before_write(hooks: &Option<Arc<TestIoHooks>>, first: u64, last: u64) {
    if let Some(h) = hooks {
        if let Some(cb) = &h.before_write_batch {
            cb(first, last);
        }
    }
}

#[cfg(not(test))]
fn hook_should_fail_write(_hooks: &Option<()>) -> bool {
    false
}
#[cfg(test)]
fn hook_should_fail_write(hooks: &Option<Arc<TestIoHooks>>) -> bool {
    hooks
        .as_ref()
        .map(|h| h.fail_write_once.swap(false, Ordering::SeqCst))
        .unwrap_or(false)
}

#[cfg(not(test))]
fn hook_try_rename(path: &Path, rotated: &Path, _hooks: &Option<()>) -> std::io::Result<()> {
    let _ = std::fs::remove_file(rotated);
    std::fs::rename(path, rotated)
}
#[cfg(test)]
fn hook_try_rename(
    path: &Path,
    rotated: &Path,
    hooks: &Option<Arc<TestIoHooks>>,
) -> std::io::Result<()> {
    if let Some(h) = hooks {
        h.rename_attempts.fetch_add(1, Ordering::SeqCst);
        if h.fail_rename.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated windows lock on rename",
            ));
        }
    }
    let _ = std::fs::remove_file(rotated);
    std::fs::rename(path, rotated)
}

fn writer_loop_core<H>(
    path: PathBuf,
    config: WriterConfig,
    shared: Arc<(Mutex<LogQueueState>, Condvar)>,
    rotation_gen: Arc<AtomicU64>,
    hooks: Option<H>,
) where
    H: Send + 'static,
    Option<H>: HookOps,
{
    let (lock, cvar) = &*shared;
    {
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.writer_thread_id = Some(thread::current().id());
    }

    let mut writer: Option<BufWriter<File>> = None;
    let mut written_bytes: u64 = 0;
    let mut unflushed_max_seq: u64 = 0;
    let mut unflushed_bytes: usize = 0;
    let mut has_unflushed_data = false;
    let mut last_flush = Instant::now();
    let mut pending_dropped_notice: u64 = 0;
    // 若任意批次写入或 flush 失败，记录最小失败序号，确保 settled_seq 严禁跨越失败批次（直至 clear() 重置）
    let mut failed_min_seq: Option<u64> = None;
    let mut write_retry_at: Option<Instant> = None;

    // 非阻塞轮转状态机（严禁 sleep）
    let mut rotation_retries: u32 = 0;
    let mut rotation_next_retry: Option<Instant> = None;
    let mut rotation_cooldown_until: Option<Instant> = None;

    let hard_cap_bytes = config.max_file_bytes.saturating_mul(4);

    loop {
        if ABORTING.load(Ordering::Acquire) {
            if let Some(mut bw) = writer.take() {
                let _ = bw.flush();
                drop(bw);
            }
            break;
        }

        // 1. 锁内等待并仅做 O(1) 批次换出（严禁在持锁期间做任何文件 I/O）
        let (batch, clear_boundary, explicit_flush_target, is_shutdown) = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if ABORTING.load(Ordering::Acquire) {
                    break;
                }
                let now = Instant::now();
                let write_backing_off = write_retry_at.map(|t| now < t).unwrap_or(false);
                let flush_due = !write_backing_off
                    && has_unflushed_data
                    && now.saturating_duration_since(last_flush) >= config.flush_interval;
                let retry_due = rotation_next_retry.map(|t| now >= t).unwrap_or(false)
                    || write_retry_at.map(|t| now >= t).unwrap_or(false);
                let has_work = !state.queue.is_empty()
                    || state.clear_pending
                    || (!write_backing_off && state.flush_requested_seq > state.settled_seq)
                    || state.shutdown
                    || flush_due
                    || retry_due;

                if has_work {
                    break;
                }

                let mut wait_dur: Option<Duration> = None;
                if has_unflushed_data && !write_backing_off {
                    let rem = config
                        .flush_interval
                        .saturating_sub(now.saturating_duration_since(last_flush));
                    wait_dur = Some(rem);
                }
                if let Some(retry_at) = rotation_next_retry {
                    let rem = retry_at.saturating_duration_since(now);
                    wait_dur = Some(wait_dur.map_or(rem, |d| d.min(rem)));
                }
                if let Some(retry_at) = write_retry_at {
                    let rem = retry_at.saturating_duration_since(now);
                    wait_dur = Some(wait_dur.map_or(rem, |d| d.min(rem)));
                }

                match wait_dur {
                    Some(d) => {
                        let (guard, _) = cvar
                            .wait_timeout(state, d)
                            .unwrap_or_else(|e| e.into_inner());
                        state = guard;
                    }
                    None => {
                        state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                }
            }

            if ABORTING.load(Ordering::Acquire) {
                if let Some(mut bw) = writer.take() {
                    drop(state);
                    let _ = bw.flush();
                    drop(bw);
                }
                break;
            }

            let batch = std::mem::take(&mut state.queue);
            pending_dropped_notice =
                pending_dropped_notice.saturating_add(std::mem::take(&mut state.dropped_count));
            let clear_boundary = if state.clear_pending {
                Some(state.clear_boundary_seq)
            } else {
                None
            };
            let explicit_flush_target = state.flush_requested_seq;
            let is_shutdown = state.shutdown;
            (batch, clear_boundary, explicit_flush_target, is_shutdown)
        };

        // 2. 若有清空屏障：先完成旧句柄关闭与删盘（旧文件 + .1 备份），再推进 settled_seq >= boundary，
        //    随后才写入屏障之后的新记录（杜绝旧日志复活）
        if let Some(boundary) = clear_boundary {
            if let Some(mut bw) = writer.take() {
                let _ = bw.flush();
                drop(bw);
            }
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("[async-log] clear 删除当前日志失败 {:?}: {}", path, e);
                }
            }
            let rotated = rotated_path_for(&path);
            if let Err(e) = std::fs::remove_file(&rotated) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("[async-log] clear 删除备份日志失败 {:?}: {}", rotated, e);
                }
            }
            written_bytes = 0;
            unflushed_bytes = 0;
            has_unflushed_data = false;
            pending_dropped_notice = 0;
            failed_min_seq = None;
            write_retry_at = None;
            rotation_retries = 0;
            rotation_next_retry = None;
            rotation_cooldown_until = None;
            if let Some((bw, len)) = open_append_buf(&path) {
                writer = Some(bw);
                written_bytes = len;
            }
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.clear_boundary_seq == boundary {
                state.clear_pending = false;
            }
            // 注意：绝不在此清零 state.dropped_count，防止覆盖锁外清空期间新入队产生的丢行计数
            if state.settled_seq < boundary {
                state.settled_seq = boundary;
            }
            cvar.notify_all();
        }

        // 3. 锁外写入本批次日志
        let mut batch_failed = false;
        let mut batch_first_seq: Option<u64> = None;

        if !batch.is_empty() {
            batch_first_seq = batch.front().map(|r| r.seq);
            let batch_last_seq = batch.back().map(|r| r.seq).unwrap_or(0);
            if let Some(first) = batch_first_seq {
                hooks.call_before_write(first, batch_last_seq);
            }

            if writer.is_none() {
                if let Some((bw, len)) = open_append_buf(&path) {
                    writer = Some(bw);
                    written_bytes = len;
                }
            }

            if hooks.take_fail_write() {
                batch_failed = true;
                writer = None;
            } else if let Some(bw) = writer.as_mut() {
                for rec in &batch {
                    if let Err(e) = bw.write_all(&rec.bytes) {
                        eprintln!("[async-log] 写入日志失败 {:?}: {}", path, e);
                        batch_failed = true;
                        break;
                    }
                    written_bytes = written_bytes.saturating_add(rec.bytes.len() as u64);
                    unflushed_bytes = unflushed_bytes.saturating_add(rec.bytes.len());
                    unflushed_max_seq = unflushed_max_seq.max(rec.seq);
                    has_unflushed_data = true;
                }
                if batch_failed {
                    writer = None;
                }
            } else {
                batch_failed = true;
            }

            if batch_failed {
                if let Some(first) = batch_first_seq {
                    failed_min_seq = Some(failed_min_seq.map_or(first, |prev| prev.min(first)));
                }
            }
        }

        // 4. 检查是否需要刷盘（显式 flush / 关机 / 250ms 周期 / 批次或缓冲阈值 / 待轮转）
        let now = Instant::now();
        let need_rotation = written_bytes >= config.max_file_bytes;
        let should_flush = is_shutdown
            || explicit_flush_target > 0
            || unflushed_bytes >= LOG_BUF_WRITER_CAPACITY
            || batch.len() >= LOG_BATCH_FLUSH_THRESHOLD
            || need_rotation
            || write_retry_at.map(|t| now >= t).unwrap_or(false)
            || (has_unflushed_data
                && now.saturating_duration_since(last_flush) >= config.flush_interval);

        if should_flush {
            let mut flush_ok = !batch_failed;

            // 每个 flush 周期补写 `[log] dropped N lines`
            if flush_ok && pending_dropped_notice > 0 {
                if writer.is_none() {
                    if let Some((bw, len)) = open_append_buf(&path) {
                        writer = Some(bw);
                        written_bytes = len;
                    }
                }
                if let Some(bw) = writer.as_mut() {
                    let notice = format!("[log] dropped {} lines\n", pending_dropped_notice);
                    if bw.write_all(notice.as_bytes()).is_ok() {
                        written_bytes = written_bytes.saturating_add(notice.len() as u64);
                        pending_dropped_notice = 0;
                    } else {
                        flush_ok = false;
                        writer = None;
                    }
                } else {
                    flush_ok = false;
                }
            }

            if flush_ok {
                if let Some(bw) = writer.as_mut() {
                    if let Err(e) = bw.flush() {
                        eprintln!("[async-log] 刷盘失败 {:?}: {}", path, e);
                        flush_ok = false;
                        writer = None;
                        if let Some(first) = batch_first_seq {
                            failed_min_seq =
                                Some(failed_min_seq.map_or(first, |prev| prev.min(first)));
                        }
                    }
                }
            }

            if flush_ok {
                has_unflushed_data = false;
                unflushed_bytes = 0;
                write_retry_at = None;
                last_flush = Instant::now();

                // 仅在 flush 成功后推进连续完成水位 settled_seq，且严禁跨越任何失败序号
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                let candidate = unflushed_max_seq.max(state.dropped_max_seq);
                let safe_target = match failed_min_seq {
                    Some(fail_seq) => candidate.min(fail_seq.saturating_sub(1)),
                    None => candidate,
                };
                if safe_target > state.settled_seq {
                    state.settled_seq = safe_target;
                }
                // 本次显式 flush 已完成刷盘（即使因 failed_min_seq 无法推进 settled_seq 至目标，也清掉本次请求防写线程忙旋）
                if state.flush_requested_seq <= state.settled_seq
                    || (explicit_flush_target > 0
                        && state.flush_requested_seq <= explicit_flush_target)
                {
                    state.flush_requested_seq = 0;
                }
                cvar.notify_all();
            } else {
                // 失败时不推进 settled_seq，置退避窗口并清除已处理的显式 flush 请求，避免 100% CPU 忙旋
                write_retry_at = Some(Instant::now() + Duration::from_millis(200));
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                if explicit_flush_target > 0 && state.flush_requested_seq <= explicit_flush_target {
                    state.flush_requested_seq = 0;
                }
                cvar.notify_all();
            }
        }

        // 5. 非阻塞 Windows 两级安全轮转状态机（严禁 sleep；ABORTING 时跳过 rename/截断）
        if !ABORTING.load(Ordering::Acquire) && written_bytes >= config.max_file_bytes {
            let now = Instant::now();
            let in_cooldown = rotation_cooldown_until.map(|t| now < t).unwrap_or(false);
            let retry_waiting = rotation_next_retry.map(|t| now < t).unwrap_or(false);

            if !in_cooldown && !retry_waiting {
                if let Some(mut bw) = writer.take() {
                    let _ = bw.flush();
                    drop(bw);
                }
                let rotated = rotated_path_for(&path);
                match hooks.try_rename(&path, &rotated) {
                    Ok(()) => {
                        rotation_gen.fetch_add(1, Ordering::Release);
                        rotation_retries = 0;
                        rotation_next_retry = None;
                        rotation_cooldown_until = None;
                        written_bytes = 0;
                        if let Some((bw, len)) = open_append_buf(&path) {
                            writer = Some(bw);
                            written_bytes = len;
                        }
                    }
                    Err(e) => {
                        eprintln!(
                            "[async-log] 日志轮转 rename 失败（不阻塞，立即重开继续写） {:?}: {}",
                            path, e
                        );
                        rotation_retries = rotation_retries.saturating_add(1);
                        if rotation_retries >= config.rotation_max_retries {
                            rotation_retries = 0;
                            rotation_next_retry = None;
                            rotation_cooldown_until = Some(Instant::now() + config.rotation_cooldown);
                            eprintln!(
                                "[async-log] 日志轮转连续失败达到上限，进入 {}s 冷却期",
                                config.rotation_cooldown.as_secs()
                            );
                        } else {
                            rotation_next_retry =
                                Some(Instant::now() + config.rotation_retry_interval);
                        }
                        if let Some((bw, len)) = open_append_buf(&path) {
                            writer = Some(bw);
                            written_bytes = len;
                        }
                    }
                }
            }

            // 硬上限保护：持续占锁导致单文件突破 4 × MAX_FILE_BYTES 时，用 .write(true) 句柄截断并写自诊断告警行
            if hard_cap_bytes > 0 && written_bytes >= hard_cap_bytes {
                if let Some(mut bw) = writer.take() {
                    let _ = bw.flush();
                    drop(bw);
                }
                let truncated = match OpenOptions::new().write(true).create(true).open(&path) {
                    Ok(f) => f.set_len(0).is_ok(),
                    Err(e) => {
                        eprintln!("[async-log] 硬上限截断打开文件失败 {:?}: {}", path, e);
                        false
                    }
                };
                if truncated {
                    rotation_retries = 0;
                }
                if let Some((mut bw, len)) = open_append_buf(&path) {
                    written_bytes = len;
                    if truncated {
                        let diag = format!(
                            "[log] truncated {:?} after exceeding 4x MAX_FILE_BYTES ({} bytes) due to persistent rotation lock\n",
                            path.file_name().unwrap_or_default(),
                            hard_cap_bytes
                        );
                        if bw.write_all(diag.as_bytes()).is_ok() && bw.flush().is_ok() {
                            written_bytes = written_bytes.saturating_add(diag.len() as u64);
                        }
                    }
                    writer = Some(bw);
                }
            }
        }

        if is_shutdown {
            let queue_empty = {
                let state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.queue.is_empty() && !state.clear_pending
            };
            if queue_empty {
                if let Some(mut bw) = writer.take() {
                    let _ = bw.flush();
                    drop(bw);
                }
                break;
            }
        }
    }
}

trait HookOps {
    fn call_before_write(&self, first: u64, last: u64);
    fn take_fail_write(&self) -> bool;
    fn try_rename(&self, path: &Path, rotated: &Path) -> std::io::Result<()>;
}

#[cfg(not(test))]
impl HookOps for Option<()> {
    fn call_before_write(&self, first: u64, last: u64) {
        hook_before_write(self, first, last);
    }
    fn take_fail_write(&self) -> bool {
        hook_should_fail_write(self)
    }
    fn try_rename(&self, path: &Path, rotated: &Path) -> std::io::Result<()> {
        hook_try_rename(path, rotated, self)
    }
}

#[cfg(test)]
impl HookOps for Option<Arc<TestIoHooks>> {
    fn call_before_write(&self, first: u64, last: u64) {
        hook_before_write(self, first, last);
    }
    fn take_fail_write(&self) -> bool {
        hook_should_fail_write(self)
    }
    fn try_rename(&self, path: &Path, rotated: &Path) -> std::io::Result<()> {
        hook_try_rename(path, rotated, self)
    }
}

// ============================================================================
// 全局 app.log 实例与 panic hook
// ============================================================================

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static APP_WRITER: OnceLock<AsyncRotatingLogWriter> = OnceLock::new();

/// 初始化：创建目录、启动后台异步写线程并记录启动分隔行。可重复调用（只有首次生效）。
pub fn init(dir: &Path) {
    if LOG_PATH.get().is_some() {
        return;
    }
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("[app-log] 创建日志目录失败 {:?}: {}", dir, e);
        return;
    }
    let path = dir.join("app.log");
    let _ = LOG_PATH.set(path.clone());
    let _ = APP_WRITER.set(AsyncRotatingLogWriter::new(path, WriterConfig::app_log()));
    append_line(&format!(
        "===== {} 引擎进程启动 =====",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    ));
}

/// 日志文件路径（未初始化时为 None）
pub fn log_path() -> Option<&'static PathBuf> {
    LOG_PATH.get()
}

/// 追加一行（自动补换行与时间戳前缀，非阻塞入队）
pub fn append_line(line: &str) {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    write_bytes(format!("{} {}\n", ts, line).as_bytes());
}

/// 显式限时刷盘（用于优雅停机与 panic 前排空）
pub fn flush_app_log(timeout: Duration) -> FlushResult {
    if let Some(writer) = APP_WRITER.get() {
        writer.flush(timeout)
    } else {
        FlushResult::Flushed(0)
    }
}

fn write_bytes(buf: &[u8]) {
    if let Some(writer) = APP_WRITER.get() {
        writer.enqueue(buf.to_vec());
    }
}

/// 尽力同步直写一条 panic 记录至指定路径（供 `install_panic_hook` 与单测复用）
pub(crate) fn write_panic_record_direct(path: &Path, payload: &str, location: &str) {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let line = format!("{} [panic] {} @ {}\n", ts, payload, location);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

/// 安装 panic hook：
/// 1. 置位全局 `ABORTING: AtomicBool` 提示后台写线程尽快释放 `BufWriter`；
/// 2. 若当前线程即写线程则跳过等待，否则限时 200ms 非阻塞刷盘；
/// 3. 通过 `OpenOptions::append` 尽力单次直写 `app.log`，再交给默认 hook（stderr 行为不变）。
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ABORTING.store(true, Ordering::SeqCst);

        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "非字符串 panic payload".to_string()
        };

        if let Some(writer) = APP_WRITER.get() {
            if !writer.is_current_thread_writer() {
                let _ = writer.flush(Duration::from_millis(200));
            }
        }
        if let Some(path) = LOG_PATH.get() {
            write_panic_record_direct(path, &payload, &location);
        }
        default_hook(info);
    }));
}

/// tracing 的 `MakeWriter`：把格式化后的日志行异步送入 `app.log` 队列
#[derive(Clone, Copy)]
pub struct FileAppender;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileAppender {
    type Writer = AppLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        AppLogWriter
    }
}

pub struct AppLogWriter;

impl Write for AppLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        write_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // tracing 每次 event 结束会调用 flush()，此处严禁同步等盘以保持热路径零阻塞；
        // 后台写线程按 250ms 周期或批次阈值自动批量刷盘，退出时由 flush_app_log 显式刷盘。
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    /// 连续写入 10 MB 后正常轮转：`app.log <= 8 MB` 且生成 `app.log.1`
    #[test]
    fn rotates_after_10mb_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app.log");
        let writer = AsyncRotatingLogWriter::new(path.clone(), WriterConfig::app_log());

        // 单行 4 KB × 2560 = 10 MB（总行数 2560 < 队列上限 4096，确保零丢弃完整落盘并触发 8 MB 轮转）
        let chunk = format!("{}\n", "A".repeat(4095)); // 4096 B
        for _ in 0..2560 {
            writer.enqueue(chunk.as_bytes().to_vec());
        }
        assert!(matches!(
            writer.flush(Duration::from_secs(5)),
            FlushResult::Flushed(_)
        ));
        writer.shutdown(Duration::from_secs(2));

        let main_len = std::fs::metadata(&path).expect("app.log exists").len();
        let rotated = rotated_path_for(&path);
        let rot_len = std::fs::metadata(&rotated).expect("app.log.1 exists").len();
        assert!(main_len <= MAX_FILE_BYTES, "main_len={} > 8MB", main_len);
        assert!(rot_len >= MAX_FILE_BYTES, "rot_len={} < 8MB", rot_len);
    }

    /// 模拟 Windows `rename` 占锁失败：写线程不 sleep、不阻塞入队，超 4×MAX 截断并写自诊断告警，放弃后进入冷却
    #[test]
    fn rename_lock_failure_nonblocking_truncates_at_4x_and_cools_down() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app.log");
        let hooks = Arc::new(TestIoHooks::default());
        hooks.fail_rename.store(true, Ordering::SeqCst);

        let config = WriterConfig {
            capacity: 512,
            max_file_bytes: 1024, // 1 KB 测试阈值，4x = 4 KB
            flush_interval: Duration::from_millis(20),
            rotation_retry_interval: Duration::from_millis(5),
            rotation_max_retries: 3,
            rotation_cooldown: Duration::from_secs(60),
            thread_name: "test-rot-lock".to_string(),
        };
        let writer = AsyncRotatingLogWriter::new_with_hooks(path.clone(), config, Some(hooks.clone()));

        let t0 = Instant::now();
        let line = format!("{}\n", "X".repeat(255)); // 256 B
        // 写入 20 行 = 5120 B > 4 * 1024 B，触发截断与自诊断告警
        for _ in 0..20 {
            writer.enqueue(line.as_bytes().to_vec());
            std::thread::sleep(Duration::from_millis(6));
        }
        // 入队未阻塞
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(matches!(
            writer.flush(Duration::from_secs(2)),
            FlushResult::Flushed(_)
        ));
        let attempts_after_cooldown = hooks.rename_attempts.load(Ordering::SeqCst);
        // 3 次失败后进入 60s 冷却，不应继续狂刷 rename
        assert_eq!(
            attempts_after_cooldown, 3,
            "达到上限后应进入 60s 冷却，不应继续重试 rename"
        );
        writer.shutdown(Duration::from_secs(2));

        let content = std::fs::read_to_string(&path).expect("read truncated log");
        assert!(
            content.contains("truncated") && content.contains("4x MAX_FILE_BYTES"),
            "应写入自诊断截断告警行，实际内容: {}",
            content
        );
    }

    /// 批次飞行中注入满队列 drop-oldest：`flush(500ms)` 不提前返回，直到在途与队列中最新日志均落盘
    #[test]
    fn inflight_batch_with_drop_oldest_does_not_return_flush_early() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app.log");

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_bg = entered.clone();
        let release_bg = release.clone();
        let fired = Arc::new(AtomicBool::new(false));

        let hooks = Arc::new(TestIoHooks {
            before_write_batch: Some(Box::new(move |_first, _last| {
                if !fired.swap(true, Ordering::SeqCst) {
                    entered_bg.wait();
                    release_bg.wait();
                }
            })),
            ..Default::default()
        });

        let config = WriterConfig {
            capacity: 4,
            max_file_bytes: MAX_FILE_BYTES,
            flush_interval: Duration::from_millis(20),
            rotation_retry_interval: Duration::from_millis(50),
            rotation_max_retries: 3,
            rotation_cooldown: Duration::from_secs(60),
            thread_name: "test-inflight-drop".to_string(),
        };
        let writer = Arc::new(AsyncRotatingLogWriter::new_with_hooks(
            path.clone(),
            config,
            Some(hooks),
        ));

        // 1. 首条进入飞行中批次并在 before_write_batch 暂停
        writer.enqueue(b"first\n".to_vec());
        entered.wait();

        // 2. 飞行期间注入 10 条（远超 capacity=4），触发 drop-oldest
        let mut last_seq = 0;
        for i in 0..10 {
            last_seq = writer.enqueue(format!("overflow-{}\n", i).into_bytes());
        }

        // 3. 在另一线程发起 flush：此时在途批次未完成，flush 严禁提前返回
        let w_flush = writer.clone();
        let flush_done = Arc::new(AtomicBool::new(false));
        let flush_done_bg = flush_done.clone();
        let flush_thread = thread::spawn(move || {
            let res = w_flush.flush(Duration::from_millis(500));
            flush_done_bg.store(true, Ordering::SeqCst);
            res
        });

        thread::sleep(Duration::from_millis(40));
        assert!(
            !flush_done.load(Ordering::SeqCst),
            "批次仍在飞行中，flush 绝不允许因 drop-oldest 提前返回"
        );

        // 4. 放行写线程，flush 应顺利推进至 last_seq
        release.wait();
        let res = flush_thread.join().expect("join flush");
        assert_eq!(res, FlushResult::Flushed(last_seq));
        writer.shutdown(Duration::from_secs(1));

        let content = std::fs::read_to_string(&path).expect("read log");
        assert!(content.contains("[log] dropped "), "应补写丢弃计数行");
        assert!(content.contains("overflow-9"), "最新日志应保留");
    }

    /// 写入失败时 `settled_seq` 严禁跨越失败批次（亦不得借 `dropped_max_seq` 越过失败序号）
    #[test]
    fn write_failure_never_advances_settled_seq_across_failed_batch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app.log");
        let hooks = Arc::new(TestIoHooks::default());
        hooks.fail_write_once.store(true, Ordering::SeqCst);

        let config = WriterConfig {
            capacity: 4,
            max_file_bytes: MAX_FILE_BYTES,
            flush_interval: Duration::from_millis(20),
            rotation_retry_interval: Duration::from_millis(50),
            rotation_max_retries: 3,
            rotation_cooldown: Duration::from_secs(60),
            thread_name: "test-write-fail".to_string(),
        };
        let writer = AsyncRotatingLogWriter::new_with_hooks(path.clone(), config, Some(hooks));

        let failed_seq = writer.enqueue(b"will-fail\n".to_vec());
        let res = writer.flush(Duration::from_millis(120));
        assert!(
            matches!(res, FlushResult::TimedOut(settled) if settled < failed_seq),
            "写入失败后 flush 不得宣称成功且 settled_seq 不得跨越失败序号: {:?}",
            res
        );
        // 再注入溢出记录触发 drop_oldest，settled_seq 仍不得越过 failed_seq
        for i in 0..8 {
            writer.enqueue(format!("later-{}\n", i).into_bytes());
        }
        let res2 = writer.flush(Duration::from_millis(120));
        assert!(
            matches!(res2, FlushResult::TimedOut(settled) if settled < failed_seq),
            "后续 drop-oldest 与新批次也不得让 settled_seq 越过失败序号: {:?}",
            res2
        );
    }

    /// `clear()` 屏障后旧日志不复活且 `.1` 备份被删除
    #[test]
    fn clear_barrier_removes_backup_and_prevents_old_log_resurrection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app.log");
        let rotated = rotated_path_for(&path);
        std::fs::write(&rotated, b"stale-backup-line\n").expect("seed .1");

        let writer = AsyncRotatingLogWriter::new(path.clone(), WriterConfig::app_log());
        for i in 0..20 {
            writer.enqueue(format!("old-{}\n", i).into_bytes());
        }
        assert!(matches!(
            writer.clear(Duration::from_secs(2)),
            FlushResult::Flushed(_)
        ));
        writer.enqueue(b"fresh-after-clear\n".to_vec());
        assert!(matches!(
            writer.flush(Duration::from_secs(2)),
            FlushResult::Flushed(_)
        ));
        writer.shutdown(Duration::from_secs(2));

        assert!(!rotated.exists(), ".1 备份应被 clear() 删除");
        let content = std::fs::read_to_string(&path).expect("read log");
        assert!(!content.contains("old-"), "clear() 屏障前旧日志不得复活");
        assert!(content.contains("fresh-after-clear"));
    }

    /// panic 直写辅助函数可完整写入崩溃现场
    #[test]
    fn panic_direct_write_persists_to_app_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("app.log");
        write_panic_record_direct(&path, "boom-test", "src/lib.rs:42:1");
        let content = std::fs::read_to_string(&path).expect("read app.log");
        assert!(content.contains("[panic] boom-test @ src/lib.rs:42:1"));
    }
}
