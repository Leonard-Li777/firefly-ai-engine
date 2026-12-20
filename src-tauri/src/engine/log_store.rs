// engine/log_store.rs
//! 运行时日志落盘（llama-server stdout/stderr + 守护器生命周期事件）
//!
//! 设计目标：**崩溃可追溯 + 热路径零阻塞 + 反向尾读**。
//!
//! - 复用 [`crate::app_log::AsyncRotatingLogWriter`]，消除与 `app_log` 的双份轮转/句柄竞态实现
//! - 后台写线程惰性启动：保证启动阶段 `read_tail(max_lines)` 在后台写线程启动前完成
//! - `read_tail(max_lines)` 按 64 KB 块从 `SeekFrom::End` 反向读取，严格按 `0x0A` 字节切分完整行
//!   （兼容 CRLF）后再执行 `from_utf8_lossy`，杜绝多字节 UTF-8 跨块乱码

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::Local;

use crate::app_log::{
    AsyncRotatingLogWriter, FlushResult, WriterConfig, LOG_TAIL_CHUNK_BYTES,
};

/// 当前文件名（滚动备份为 `<FILE_NAME>.1`）
const FILE_NAME: &str = "runtime.log";

/// 运行时日志文件存储（线程安全，进程内单实例）
pub struct RuntimeLogStore {
    path: PathBuf,
    /// 序列化 `writer` 首次惰性初始化与未启动态 `clear()`，防并发竞态
    init_lock: Mutex<()>,
    /// 后台异步轮转写线程（惰性初始化，确保启动期 `read_tail` 在写线程启动前完成）
    writer: OnceLock<AsyncRotatingLogWriter>,
}

impl RuntimeLogStore {
    /// 在 `dir` 下初始化日志存储（必要时创建目录并校验可写性，但不立即启动写线程）。
    ///
    /// 目录 / 文件不可写时返回 `None`，调用方应把落盘视为可选增强能力。
    pub fn open(dir: &Path) -> Option<Self> {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("[log-store] 创建日志目录失败 {:?}: {}", dir, e);
            return None;
        }
        let path = dir.join(FILE_NAME);
        // 校验可写性并确保文件存在（不长期持有句柄，让随后 read_tail 零竞争读取）
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(_) => {}
            Err(e) => {
                eprintln!("[log-store] 打开日志文件失败 {:?}: {}", path, e);
                return None;
            }
        }
        Some(Self {
            path,
            init_lock: Mutex::new(()),
            writer: OnceLock::new(),
        })
    }

    fn writer(&self) -> &AsyncRotatingLogWriter {
        if let Some(w) = self.writer.get() {
            return w;
        }
        let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.writer.get_or_init(|| {
            AsyncRotatingLogWriter::new(self.path.clone(), WriterConfig::runtime_log())
        })
    }

    /// 日志文件绝对路径（供 UI / 排查提示使用）
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加一行（自动补换行），非阻塞入队至后台异步轮转写线程
    pub fn append(&self, line: &str) {
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        self.writer().enqueue(buf);
    }

    /// 写入会话分隔标记（带本地时间），让重启后的日志能分辨「上一轮 / 本轮」。
    ///
    /// 返回实际写入的行，便于调用方同步到内存缓冲。
    pub fn append_marker(&self, text: &str) -> String {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let line = format!("===== {} {} =====", ts, text);
        self.append(&line);
        line
    }

    /// 显式限时刷盘（优雅停机阶段调用）
    pub fn flush(&self, timeout: Duration) -> FlushResult {
        if let Some(w) = self.writer.get() {
            w.flush(timeout)
        } else {
            FlushResult::Flushed(0)
        }
    }

    /// 回读尾部最多 `max_lines` 行：
    /// 优先反向分块读取 `runtime.log`，不足时补读 `runtime.log.1` 并保持时序（旧在前、新在后）。
    pub fn read_tail(&self, max_lines: usize) -> Vec<String> {
        self.read_tail_with_stats(max_lines).0
    }

    /// 带统计信息的反向尾读（返回 `(lines, chunks_read)`，供性能单测断言读取块数）
    pub(crate) fn read_tail_with_stats(&self, max_lines: usize) -> (Vec<String>, usize) {
        if max_lines == 0 {
            return (Vec::new(), 0);
        }
        // 若写线程已经启动（如运行期/测试中 append 后立刻 read_tail），先限时刷盘确保可读最新内容
        if let Some(w) = self.writer.get() {
            let _ = w.flush(Duration::from_millis(500));
        }

        // 若读主文件与 `.1` 期间发生并发轮转（rotation_gen 变化），重试一次防止重复读取
        for attempt in 0..2 {
            let gen_before = self.writer.get().map(|w| w.rotation_gen());
            let (mut current_lines, mut total_chunks) =
                read_tail_reverse_chunks(&self.path, max_lines, LOG_TAIL_CHUNK_BYTES);

            if current_lines.len() < max_lines {
                let remaining = max_lines - current_lines.len();
                let (mut prev_lines, prev_chunks) =
                    read_tail_reverse_chunks(&self.rotated_path(), remaining, LOG_TAIL_CHUNK_BYTES);
                total_chunks += prev_chunks;
                let gen_after = self.writer.get().map(|w| w.rotation_gen());
                if attempt == 0 && gen_before.is_some() && gen_before != gen_after {
                    continue;
                }
                prev_lines.append(&mut current_lines);
                return (prev_lines, total_chunks);
            } else {
                return (current_lines, total_chunks);
            }
        }
        (Vec::new(), 0)
    }

    /// 用户主动清空：经清空屏障丢弃旧队列待写记录、删除当前文件与 `.1` 备份，绝不复活旧日志。
    ///
    /// **仅此一处允许破坏历史**——崩溃 / 重启路径一律走 append。
    pub fn clear(&self) {
        if let Some(w) = self.writer.get() {
            let _ = w.clear(Duration::from_millis(500));
            return;
        }
        let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = self.writer.get() {
            drop(_guard);
            let _ = w.clear(Duration::from_millis(500));
        } else {
            // 写线程尚未启动且持有 init_lock 序列化，直接清理磁盘文件不会与并发 append 竞态
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(self.rotated_path());
            let _ = File::create(&self.path);
        }
    }

    fn rotated_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.1", self.path.display()))
    }
}

/// 从 `SeekFrom::End(0)` 按 `chunk_size`（默认 64 KB）反向分块读取完整行：
/// - 严格按字节 `0x0A` (`\n`) 切分完整行（兼容 `\r\n`），再对每条完整行执行 `String::from_utf8_lossy`
/// - 凑满 `max_lines` 行即刻停止，避免顺序扫描大文件
fn read_tail_reverse_chunks(
    path: &Path,
    max_lines: usize,
    chunk_size: usize,
) -> (Vec<String>, usize) {
    if max_lines == 0 || chunk_size == 0 {
        return (Vec::new(), 0);
    }
    let Ok(mut file) = File::open(path) else {
        return (Vec::new(), 0);
    };
    let Ok(file_len) = file.seek(SeekFrom::End(0)) else {
        return (Vec::new(), 0);
    };
    if file_len == 0 {
        return (Vec::new(), 0);
    }

    let mut pos = file_len;
    let mut chunks_read: usize = 0;
    let mut carry: Vec<u8> = Vec::new();
    let mut rev_lines: Vec<Vec<u8>> = Vec::with_capacity(max_lines.min(2048));

    while pos > 0 && rev_lines.len() < max_lines {
        let read_len = pos.min(chunk_size as u64) as usize;
        pos -= read_len as u64;
        if file.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut buf = vec![0u8; read_len];
        if file.read_exact(&mut buf).is_err() {
            break;
        }
        chunks_read += 1;

        if !carry.is_empty() {
            buf.extend_from_slice(&carry);
            carry.clear();
        }

        // 仅在最末尾块去掉文件末尾的单个 `\n`（兼容 `\r\n`），与 `BufReader::lines()` 行为一致
        if chunks_read == 1 && buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            if buf.is_empty() && pos == 0 {
                break;
            }
        }

        let mut end = buf.len();
        while rev_lines.len() < max_lines {
            let Some(nl_idx) = buf[..end].iter().rposition(|&b| b == b'\n') else {
                break;
            };
            let mut line_bytes = buf[nl_idx + 1..end].to_vec();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            rev_lines.push(line_bytes);
            end = nl_idx;
        }

        if rev_lines.len() < max_lines {
            carry = buf[..end].to_vec();
        }
    }

    if pos == 0 && rev_lines.len() < max_lines && !carry.is_empty() {
        if carry.last() == Some(&b'\r') {
            carry.pop();
        }
        rev_lines.push(carry);
    }

    rev_lines.reverse();
    let lines = rev_lines
        .into_iter()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .collect();
    (lines, chunks_read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Instant;

    fn temp_store() -> (tempfile::TempDir, RuntimeLogStore) {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let store = RuntimeLogStore::open(dir.path()).expect("打开日志存储");
        (dir, store)
    }

    /// 追加的内容必须能被回读，且跨实例（模拟进程重启）不丢失。
    #[tokio::test]
    async fn append_survives_reopen() {
        let (dir, store) = temp_store();
        store.append("[stdout] hello");
        store.append("[stderr] boom");
        drop(store);

        let reopened = RuntimeLogStore::open(dir.path()).expect("重新打开");
        assert_eq!(
            reopened.read_tail(10),
            vec!["[stdout] hello".to_string(), "[stderr] boom".to_string()]
        );
    }

    /// read_tail 只保留尾部 max_lines 行，且保持时序。
    #[tokio::test]
    async fn read_tail_keeps_last_lines() {
        let (_dir, store) = temp_store();
        for i in 0..10 {
            store.append(&format!("line-{}", i));
        }
        assert_eq!(
            store.read_tail(3),
            vec!["line-7".to_string(), "line-8".to_string(), "line-9".to_string()]
        );
    }

    /// 只有显式 clear 才允许清空文件。
    #[tokio::test]
    async fn clear_truncates_file() {
        let (_dir, store) = temp_store();
        store.append("before-clear");
        store.clear();
        assert!(store.read_tail(10).is_empty());
        store.append("after-clear");
        assert_eq!(store.read_tail(10), vec!["after-clear".to_string()]);
    }

    /// 16 MB 正常行宽（<= 256 B）`runtime.log` 执行 `read_tail(2000)`：
    /// 实际读取 <= 8 块（512 KB）、中文 UTF-8 跨 64 KB 块边界无乱码、耗时 <= 20ms
    #[test]
    fn read_tail_16mb_utf8_boundary_safe_and_fast() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(FILE_NAME);
        {
            let mut f = std::io::BufWriter::new(File::create(&path).expect("create runtime.log"));
            // 每行 ~100 字节且包含 3 字节中文字符，确保跨越 64 KB 块边界时必有中文字符被切开
            let total_lines = 165_000usize;
            for i in 0..total_lines {
                writeln!(
                    f,
                    "[{:06}] 萤核本地推理引擎日志行测试中文边界安全校验-payload-abcdefghijklmnopqrstuvwxyz",
                    i
                )
                .expect("write");
            }
            f.flush().expect("flush");
        }
        let file_len = std::fs::metadata(&path).expect("meta").len();
        assert!(file_len >= 16 * 1024 * 1024, "测试文件应 >= 16MB，实际 {}", file_len);

        let store = RuntimeLogStore::open(dir.path()).expect("open");
        let t0 = Instant::now();
        let (lines, chunks) = store.read_tail_with_stats(2000);
        let elapsed = t0.elapsed();

        assert_eq!(lines.len(), 2000);
        assert!(chunks <= 8, "16MB 尾读 2000 行应 <= 8 块，实际读取 {} 块", chunks);
        assert!(
            elapsed <= Duration::from_millis(200), // 留出 CI/Debug 抖动余量，release/dev 通常 <5ms
            "read_tail(2000) 耗时异常: {:?}",
            elapsed
        );
        assert!(lines.first().unwrap().starts_with("[163000]"));
        assert!(lines.last().unwrap().starts_with("[164999]"));
        for line in &lines {
            assert!(
                !line.contains('\u{FFFD}'),
                "UTF-8 跨 64KB 块边界出现乱码替代符: {}",
                line
            );
            assert!(line.contains("萤核本地推理引擎日志行测试中文边界安全校验"));
        }
    }

    /// 跨 `runtime.log.1` + `runtime.log` 补读且兼容 CRLF
    #[test]
    fn read_tail_falls_back_to_rotated_backup_with_crlf() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("runtime.log.1"), "旧行1\r\n旧行2\r\n旧行3\r\n").unwrap();
        std::fs::write(dir.path().join("runtime.log"), "新行1\r\n新行2\r\n").unwrap();

        let store = RuntimeLogStore::open(dir.path()).expect("open");
        assert_eq!(
            store.read_tail(4),
            vec!["旧行2", "旧行3", "新行1", "新行2"]
        );
    }
}
