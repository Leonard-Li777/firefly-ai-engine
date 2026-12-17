// engine/wemm_migration.rs
// WeMM Spec v1.11.1 §2.4 / Ticket 03:
// - 固定锚点跨进程互斥锁 `{userData}/run/wemm-models.lock`（O_CREAT | O_EXCL + Fencing）
// - Copy-Verify 事务性 `_wemm/` 目录迁移（跳过 `.staging/`，先 copy→verify→rename→更新配置→删旧）
// - Engine 启动期清理崩溃遗留 `.migrating` 与 `.tmp-*`（绝不触碰 Desktop WAL 与正常目录）

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use crate::engine::wemm_discovery::{probe_pid_liveness, ProcessLiveness};
use crate::hardware::now_unix_ms;

/// 固定锚点锁文件名（位于 `{userData}/run/wemm-models.lock`，不随 `models_dir` 变更）
pub const WEMM_MODELS_LOCK_FILENAME: &str = "wemm-models.lock";

/// 陈旧锁心跳超时阈值（60 秒；仅同时满足心跳 > 60s 且进程已死才允许回收）
pub const WEMM_LOCK_STALE_HEARTBEAT_MS: u64 = 60_000;

/// 迁移进行中标记文件（位于 `{old_models_dir}/_wemm/.migrating`）
pub const WEMM_MIGRATING_MARKER: &str = ".migrating";

/// 固定锚点跨进程互斥锁载荷（对齐 Spec v1.11.1 §2.4）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeMMModelsLockFile {
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_start_time: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable_name: Option<String>,
    pub owner_nonce: String,
    pub epoch: u64,
    pub purpose: String, // "download" | "migrate"
    pub created_at_ms: u64,
    pub heartbeat_at_ms: u64,
}

/// 获取固定锚点锁失败原因
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeMMModelsLockError {
    /// 存在活跃 Desktop 下载或其他未过期锁
    ActiveLock(String),
    /// 探活遇权限受限（如 Windows `ERROR_ACCESS_DENIED`），保守拒绝回收
    AccessDenied(String),
    /// 文件系统 I/O 错误
    Io(String),
}

impl std::fmt::Display for WeMMModelsLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WeMMModelsLockError::ActiveLock(m) => write!(f, "活跃锁冲突: {}", m),
            WeMMModelsLockError::AccessDenied(m) => write!(f, "进程探活权限受限: {}", m),
            WeMMModelsLockError::Io(m) => write!(f, "锁文件 I/O 错误: {}", m),
        }
    }
}

impl std::error::Error for WeMMModelsLockError {}

/// 返回固定锚点锁路径：`{userData}/run/wemm-models.lock`
pub fn wemm_models_lock_path(user_data_dir: &Path) -> PathBuf {
    user_data_dir.join("run").join(WEMM_MODELS_LOCK_FILENAME)
}

/// RAII 锁守卫：Drop 时按 `ownerNonce` 校验归属后释放，防止误删他方重建的新锁
#[derive(Debug)]
pub struct WeMMModelsLockGuard {
    lock_path: PathBuf,
    owner_nonce: String,
    epoch: u64,
}

impl WeMMModelsLockGuard {
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn owner_nonce(&self) -> &str {
        &self.owner_nonce
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 校验当前磁盘锁是否仍归属本持有者（`ownerNonce` 与 `epoch` 一致）
    pub fn verify_owned(&self) -> bool {
        let Ok(content) = fs::read_to_string(&self.lock_path) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<WeMMModelsLockFile>(&content) else {
            return false;
        };
        parsed.owner_nonce == self.owner_nonce && parsed.epoch == self.epoch
    }
}

impl Drop for WeMMModelsLockGuard {
    fn drop(&mut self) {
        if self.verify_owned() {
            if let Err(e) = fs::remove_file(&self.lock_path) {
                warn!("释放 wemm-models.lock 失败 {:?}: {}", self.lock_path, e);
            } else {
                debug!(
                    "已释放 wemm-models.lock (epoch={}, nonce={})",
                    self.epoch, self.owner_nonce
                );
            }
        }
    }
}

fn current_executable_name() -> Option<String> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
}

/// 以 `O_CREAT | O_EXCL` 原子获取 `{userData}/run/wemm-models.lock`。
/// 若已存在锁文件：
/// - 仅当 `now_ms - heartbeatAtMs > 60_000` 且进程探活确认为 `Dead` 时，先 `rename` 到唯一名再原子创建并递增 `epoch`；
/// - 探活返回 `AccessDenied` 或进程仍存活或心跳未超时，一律保守拒绝（映射为 HTTP `409 Conflict`）。
pub fn acquire_wemm_models_lock(
    user_data_dir: &Path,
    purpose: &str,
) -> std::result::Result<WeMMModelsLockGuard, WeMMModelsLockError> {
    acquire_wemm_models_lock_with(user_data_dir, purpose, now_unix_ms(), probe_pid_liveness)
}

/// 可注入当前时间戳与进程探活器的原子锁获取（供单测确定性覆盖活跃锁 / 陈旧回收 / `ACCESS_DENIED`）
pub fn acquire_wemm_models_lock_with<F>(
    user_data_dir: &Path,
    purpose: &str,
    now_ms: u64,
    mut liveness_fn: F,
) -> std::result::Result<WeMMModelsLockGuard, WeMMModelsLockError>
where
    F: FnMut(u32) -> ProcessLiveness,
{
    if user_data_dir.as_os_str().is_empty() {
        return Err(WeMMModelsLockError::Io(
            "user_data_dir 为空，无法定位 wemm-models.lock".to_string(),
        ));
    }

    let lock_path = wemm_models_lock_path(user_data_dir);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| WeMMModelsLockError::Io(format!("创建 run 目录失败: {}", e)))?;
    }

    let mut next_epoch: u64 = 1;

    for attempt in 0..2 {
        let owner_nonce = uuid::Uuid::new_v4().to_string();
        let payload = WeMMModelsLockFile {
            pid: std::process::id(),
            process_start_time: Some(now_ms),
            executable_name: current_executable_name(),
            owner_nonce: owner_nonce.clone(),
            epoch: next_epoch,
            purpose: purpose.to_string(),
            created_at_ms: now_ms,
            heartbeat_at_ms: now_ms,
        };

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                let bytes = serde_json::to_vec_pretty(&payload)
                    .map_err(|e| WeMMModelsLockError::Io(e.to_string()))?;
                if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
                    let _ = fs::remove_file(&lock_path);
                    return Err(WeMMModelsLockError::Io(format!(
                        "写入 wemm-models.lock 失败: {}",
                        e
                    )));
                }
                return Ok(WeMMModelsLockGuard {
                    lock_path,
                    owner_nonce,
                    epoch: next_epoch,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt > 0 {
                    return Err(WeMMModelsLockError::ActiveLock(
                        "并发竞争 wemm-models.lock 失败，已有其他持有者".to_string(),
                    ));
                }

                let content = fs::read_to_string(&lock_path).map_err(|re| {
                    WeMMModelsLockError::ActiveLock(format!(
                        "无法读取已存在的 wemm-models.lock: {}",
                        re
                    ))
                })?;

                let existing: WeMMModelsLockFile = serde_json::from_str(&content).map_err(|pe| {
                    WeMMModelsLockError::ActiveLock(format!(
                        "已存在的 wemm-models.lock 正在写入或无法解析: {}",
                        pe
                    ))
                })?;

                let heartbeat_age_ms = now_ms.saturating_sub(existing.heartbeat_at_ms);
                if heartbeat_age_ms <= WEMM_LOCK_STALE_HEARTBEAT_MS {
                    return Err(WeMMModelsLockError::ActiveLock(format!(
                        "存在活跃锁 (pid={}, purpose={}, heartbeat_age={}ms)",
                        existing.pid, existing.purpose, heartbeat_age_ms
                    )));
                }

                match liveness_fn(existing.pid) {
                    ProcessLiveness::Alive => {
                        return Err(WeMMModelsLockError::ActiveLock(format!(
                            "锁持有进程仍在运行 (pid={}, purpose={})",
                            existing.pid, existing.purpose
                        )));
                    }
                    ProcessLiveness::AccessDenied => {
                        return Err(WeMMModelsLockError::AccessDenied(format!(
                            "探测锁持有进程 pid={} 遇权限受限 (ACCESS_DENIED)，保守拒绝回收",
                            existing.pid
                        )));
                    }
                    ProcessLiveness::Dead => {
                        // 满足心跳 > 60s 且进程已死：先 rename 至唯一名再进入下一轮 create_new(true)
                        let stale_name = format!(
                            "{}.stale.{}",
                            WEMM_MODELS_LOCK_FILENAME,
                            uuid::Uuid::new_v4()
                        );
                        let stale_path = lock_path
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(stale_name);
                        fs::rename(&lock_path, &stale_path).map_err(|re| {
                            WeMMModelsLockError::ActiveLock(format!(
                                "回收陈旧锁 rename 失败: {}",
                                re
                            ))
                        })?;
                        let _ = fs::remove_file(&stale_path);
                        next_epoch = existing.epoch.saturating_add(1);
                        info!(
                            "已回收死进程陈旧 wemm-models.lock (old_pid={}, new_epoch={})",
                            existing.pid, next_epoch
                        );
                    }
                }
            }
            Err(e) => {
                return Err(WeMMModelsLockError::Io(format!(
                    "创建 wemm-models.lock 失败: {}",
                    e
                )));
            }
        }
    }

    Err(WeMMModelsLockError::ActiveLock(
        "未能获取 wemm-models.lock".to_string(),
    ))
}

/// 递归收集目录下所有文件的 `(相对路径, 字节大小)` 列表用于 Copy-Verify 核验（显式跳过符号链接）
fn collect_relative_file_sizes(root: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, u64)>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                walk(base, &path, out)?;
            } else if ft.is_file() {
                let rel = path.strip_prefix(base)?.to_path_buf();
                let len = fs::symlink_metadata(&path)?.len();
                out.push((rel, len));
            }
        }
        Ok(())
    }
    walk(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// 递归复制目录内容（源目录 → 目标目录，显式跳过符号链接以防目录穿越或循环递归）
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            warn!("迁移跳过符号链接条目: {:?}", entry.path());
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path).with_context(|| {
                format!("复制文件失败: {:?} -> {:?}", src_path, dst_path)
            })?;
        }
    }
    Ok(())
}

/// 阶段 1（Copy-Verify-Rename）：将 `{old_models_dir}/_wemm/{module_id}` 事务性复制到
/// `{new_models_dir}/_wemm/.tmp-{module_id}` → 校验文件数与每文件字节大小 → 原子 `rename` 至
/// `{new_models_dir}/_wemm/{module_id}`。
///
/// 硬性规则：
/// - 显式跳过 `.staging/`、`.migrating`、`.tmp-*` 与任何 `.` 开头辅助条目；
/// - 写入 `{old_models_dir}/_wemm/.migrating` 标记；
/// - **本函数不删除旧目录**，必须由调用方在更新 `config.models_dir` 后再调用
///   [`finalize_wemm_migration_cleanup`] 清理旧目录与 `.migrating`。
pub fn copy_verify_wemm_modules(
    old_models_dir: &Path,
    new_models_dir: &Path,
) -> Result<Vec<String>> {
    let old_wemm = old_models_dir.join("_wemm");
    match fs::symlink_metadata(&old_wemm) {
        Ok(meta) if meta.file_type().is_dir() => {}
        _ => return Ok(Vec::new()),
    }

    // 写入 .migrating 标记
    let migrating_marker = old_wemm.join(WEMM_MIGRATING_MARKER);
    fs::write(
        &migrating_marker,
        format!(
            "{{\"startedAtMs\":{},\"targetDir\":{}}}",
            now_unix_ms(),
            serde_json::to_string(&new_models_dir.to_string_lossy()).unwrap_or_default()
        ),
    )
    .with_context(|| format!("写入 {:?} 失败", migrating_marker))?;

    let new_wemm = new_models_dir.join("_wemm");
    fs::create_dir_all(&new_wemm)?;

    let mut migrated_modules: Vec<String> = Vec::new();
    let result: Result<()> = (|| {
        for entry in fs::read_dir(&old_wemm)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();

            // 显式跳过 .staging / .migrating / .tmp-* / 其他点前缀目录或非目录文件
            if name.starts_with('.') || !ft.is_dir() {
                continue;
            }

            let tmp_target = new_wemm.join(format!(".tmp-{}", name));
            if tmp_target.exists() {
                let _ = fs::remove_dir_all(&tmp_target);
            }

            // 1. Copy（失败时立即清理半成品 .tmp-* 目录）
            if let Err(e) = copy_dir_recursive(&path, &tmp_target) {
                let _ = fs::remove_dir_all(&tmp_target);
                return Err(e);
            }

            // 2. Verify 文件数量与每个文件字节大小完全一致
            let src_files = collect_relative_file_sizes(&path)?;
            let dst_files = collect_relative_file_sizes(&tmp_target)?;
            if src_files.len() != dst_files.len() || src_files != dst_files {
                let _ = fs::remove_dir_all(&tmp_target);
                anyhow::bail!(
                    "WeMM 模块 {} Copy-Verify 校验不一致 (src_count={}, dst_count={})",
                    name,
                    src_files.len(),
                    dst_files.len()
                );
            }

            // 3. Atomic rename: .tmp-{module_id} -> {module_id}
            let final_target = new_wemm.join(&name);
            if final_target.exists() {
                let _ = fs::remove_dir_all(&final_target);
            }
            if let Err(e) = fs::rename(&tmp_target, &final_target).with_context(|| {
                format!(
                    "原子重命名 WeMM 模块目录失败: {:?} -> {:?}",
                    tmp_target, final_target
                )
            }) {
                let _ = fs::remove_dir_all(&tmp_target);
                return Err(e);
            }

            migrated_modules.push(name);
        }
        Ok(())
    })();

    if let Err(e) = result {
        // 迁移中止未切换配置时主动清理 .migrating 标记，避免残留脏状态
        let _ = fs::remove_file(&migrating_marker);
        return Err(e);
    }

    Ok(migrated_modules)
}

/// 阶段 2（配置已切换后）：删除已迁移的旧 `{old_models_dir}/_wemm/{module_id}` 与 `.migrating` 标记
pub fn finalize_wemm_migration_cleanup(old_models_dir: &Path, migrated_modules: &[String]) {
    let old_wemm = old_models_dir.join("_wemm");
    for module_id in migrated_modules {
        let old_mod = old_wemm.join(module_id);
        if old_mod.exists() {
            if let Err(e) = fs::remove_dir_all(&old_mod) {
                warn!("清理旧 WeMM 模块目录失败 {:?}: {}", old_mod, e);
            }
        }
    }
    let migrating_marker = old_wemm.join(WEMM_MIGRATING_MARKER);
    if migrating_marker.exists() {
        let _ = fs::remove_file(&migrating_marker);
    }
}

/// Engine 启动期自愈清理：仅清理 `{models_dir}/_wemm/` 中上一次迁移崩溃遗留的 `.migrating` 与 `.tmp-*`。
/// 严禁触碰 Desktop WAL（`.staging/`、`.bak`、`dir-switch-intent*`）或正常 `{module_id}/` 目录。
pub fn cleanup_wemm_migration_artifacts(models_dir: &Path) -> Vec<PathBuf> {
    let wemm_dir = models_dir.join("_wemm");
    match fs::symlink_metadata(&wemm_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        _ => return Vec::new(),
    }

    let mut removed = Vec::new();
    let Ok(entries) = fs::read_dir(&wemm_dir) else {
        return removed;
    };

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == WEMM_MIGRATING_MARKER && ft.is_file() {
            if fs::remove_file(&path).is_ok() {
                debug!("启动期已清理残留 WeMM .migrating 标记: {:?}", path);
                removed.push(path);
            }
        } else if name.starts_with(".tmp-") {
            let res = if ft.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if res.is_ok() {
                debug!("启动期已清理残留 WeMM .tmp-* 产物: {:?}", path);
                removed.push(path);
            }
        }
    }

    removed
}
