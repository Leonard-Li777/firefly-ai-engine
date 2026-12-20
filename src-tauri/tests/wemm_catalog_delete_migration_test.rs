// tests/wemm_catalog_delete_migration_test.rs
// Ticket 03: `_wemm/` 目录隔离防泄漏、受鉴权封闭白名单删除与 Copy-Verify 原子迁移集成测试

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use firefly_ai_engine_lib::config::EngineConfig;
use firefly_ai_engine_lib::engine::wemm_discovery::ProcessLiveness;
use firefly_ai_engine_lib::engine::wemm_migration::{
    acquire_wemm_models_lock_with, cleanup_wemm_migration_artifacts, copy_verify_wemm_modules,
    wemm_models_lock_path, WeMMModelsLockError, WeMMModelsLockFile,
};
use firefly_ai_engine_lib::engine::wemm_runner::ENGINE_TOKEN_HEADER;
use firefly_ai_engine_lib::engine::EngineCoordinator;
use firefly_ai_engine_lib::hardware::{DriverComplianceService, HardwareDetector};
use firefly_ai_engine_lib::server::api::{management_routes, AppState};
use firefly_ai_engine_lib::server::proxy::ProxyState;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{}-{}", prefix, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("创建临时测试目录失败");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_test_app_state(data_dir: &Path, models_dir: &Path) -> (Arc<EngineCoordinator>, AppState) {
    let mut cfg = EngineConfig::default();
    cfg.data_dir = data_dir.to_path_buf();
    cfg.models_dir = models_dir.to_path_buf();
    let config = Arc::new(Mutex::new(cfg));
    let hardware = Arc::new(HardwareDetector::new(vec![]));
    let compliance = DriverComplianceService::new();
    let proxy_state = ProxyState::new();
    let coordinator = EngineCoordinator::new_with_log_dir(
        hardware,
        compliance,
        vec![],
        config,
        proxy_state,
        None,
    );
    let state = AppState {
        coordinator: coordinator.clone(),
        download_tasks: Arc::new(Mutex::new(HashMap::new())),
        active_child_pids: Arc::new(Mutex::new(HashMap::new())),
        model_downloader_path: Arc::new(PathBuf::from("llama-model-download.exe")),
        model_meta_dirs: Arc::new(vec![]),
        app_handle: None,
        ui_intent: Arc::new(Mutex::new(None)),
        models_dir_op_lock: Arc::new(Mutex::new(())),
        engine_extract_lock: Arc::new(Mutex::new(())),
        custom_models_rev: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        model_scan_coordinator: Arc::new(
            firefly_ai_engine_lib::server::api::ModelScanCoordinator::default(),
        ),
    };
    (coordinator, state)
}

#[tokio::test]
async fn test_get_models_excludes_underscore_wemm_directory() {
    let tmp = TempDirGuard::new("wemm-catalog-iso");
    let models_dir = tmp.path().join("models");
    std::fs::create_dir_all(models_dir.join("_wemm").join("av_embed")).unwrap();
    std::fs::create_dir_all(models_dir.join("_wemm").join("av_video")).unwrap();
    std::fs::write(
        models_dir
            .join("_wemm")
            .join("av_embed")
            .join("WeMM-Embed-Q4_K_M.gguf"),
        b"wemm-embed-secret-gguf",
    )
    .unwrap();
    std::fs::write(
        models_dir
            .join("_wemm")
            .join("av_video")
            .join("WeMM-Video-Q4_K_M.gguf"),
        b"wemm-video-secret-gguf",
    )
    .unwrap();
    // 普通通用模型应正常列出
    std::fs::write(models_dir.join("Qwen3-4B-Q4_K_M.gguf"), b"normal-llm-gguf").unwrap();

    let (_coord, state) = build_test_app_state(tmp.path(), &models_dir);
    let app = management_routes().with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let models: Vec<serde_json::Value> = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{}/api/models", port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(models.len(), 1, "GET /api/models 严禁泄漏 _wemm/ 下的 GGUF");
    assert_eq!(models[0]["id"], "Qwen3-4B-Q4_K_M");
    srv.abort();
}

#[tokio::test]
async fn test_delete_model_wemm_whitelist_auth_lease_and_custom_remove_guards() {
    let tmp = TempDirGuard::new("wemm-delete-guards");
    let models_dir = tmp.path().join("models");
    let embed_dir = models_dir.join("_wemm").join("av_embed");
    let video_dir = models_dir.join("_wemm").join("av_video");
    std::fs::create_dir_all(&embed_dir).unwrap();
    std::fs::create_dir_all(&video_dir).unwrap();
    std::fs::write(embed_dir.join("main.gguf"), b"embed-data").unwrap();
    std::fs::write(video_dir.join("main.gguf"), b"video-data").unwrap();

    let token = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_string();
    std::env::set_var("FIREFLY_ENGINE_TOKEN", &token);
    let (coord, state) = build_test_app_state(tmp.path(), &models_dir);
    let app = management_routes().with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let del_url = format!("http://127.0.0.1:{}/api/models/delete", port);
    let rm_custom_url = format!("http://127.0.0.1:{}/api/models/custom/remove", port);

    // 1. modelId 与 targetSubdir 同时存在或同时缺失 => 400
    assert_eq!(
        client
            .post(&del_url)
            .json(&json!({ "modelId": "foo", "targetSubdir": "_wemm/av_embed" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(&del_url)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );

    // 2. targetSubdir 缺失 Token => 401
    assert_eq!(
        client
            .post(&del_url)
            .json(&json!({ "targetSubdir": "_wemm/av_embed" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // 3. 携带 Token 但非法 targetSubdir（路径穿越 / 非白名单）=> 400
    for bad in ["_wemm", "_wemm/other", "../outside", "_wemm/av_embed/../av_video"] {
        assert_eq!(
            client
                .post(&del_url)
                .header(ENGINE_TOKEN_HEADER, &token)
                .json(&json!({ "targetSubdir": bad }))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST,
            "非法 targetSubdir {} 应返回 400",
            bad
        );
    }

    // 4. FocusLeaseState 非 Free（使用当前活进程 PID 触发真实超时进入 Quarantined）=> 409
    let _ = coord
        .arbiter
        .await_reclaim_or_quarantine(vec![std::process::id()], 30, "test_quarantine")
        .await;
    assert_eq!(coord.arbiter.focus_state_str().await, "quarantined");
    assert_eq!(
        client
            .post(&del_url)
            .header(ENGINE_TOKEN_HEADER, &token)
            .json(&json!({ "targetSubdir": "_wemm/av_embed" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    assert!(embed_dir.exists(), "409 拒绝后目录不得被删除");

    // 恢复 Free 后 => 200 成功删除 _wemm/av_embed，兄弟目录 _wemm/av_video 完好
    coord.arbiter.reset_quarantine_on_engine_restart().await;
    assert_eq!(
        client
            .post(&del_url)
            .header(ENGINE_TOKEN_HEADER, &token)
            .json(&json!({ "targetSubdir": "_wemm/av_embed" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert!(!embed_dir.exists());
    assert!(video_dir.exists());

    // 5. remove_custom_model 强制拦截空 modelId 或携带 targetSubdir => 400
    assert_eq!(
        client
            .post(&rm_custom_url)
            .json(&json!({ "targetSubdir": "_wemm/av_video" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(&rm_custom_url)
            .json(&json!({ "modelId": "abc", "targetSubdir": "_wemm/av_video" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );

    srv.abort();
}

#[test]
fn test_wemm_models_lock_stale_recovery_and_access_denied_conservative_reject() {
    let tmp = TempDirGuard::new("wemm-lock-test");
    let lock_path = wemm_models_lock_path(tmp.path());

    // 1. 正常拿锁并析构自动释放
    {
        let guard = acquire_wemm_models_lock_with(
            tmp.path(),
            "migrate",
            1_000_000,
            |_| ProcessLiveness::Alive,
        )
        .expect("首次拿锁应成功");
        assert!(guard.lock_path().exists());

        // 同锁活跃时再次拿锁 => ActiveLock
        let err = acquire_wemm_models_lock_with(
            tmp.path(),
            "download",
            1_010_000,
            |_| ProcessLiveness::Alive,
        )
        .expect_err("活跃锁必须拒绝并发抢占");
        assert!(matches!(err, WeMMModelsLockError::ActiveLock(_)));
    }
    assert!(!lock_path.exists(), "LockGuard Drop 后应清理锁文件");

    // 2. 写入过时锁（心跳超 60s），若进程返回 AccessDenied => 保守拒绝，绝不覆盖
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let stale_lock = WeMMModelsLockFile {
        pid: 44444,
        process_start_time: None,
        executable_name: Some("firefly.exe".to_string()),
        owner_nonce: "nonce-old".to_string(),
        epoch: 1,
        purpose: "download".to_string(),
        created_at_ms: 1_000,
        heartbeat_at_ms: 1_000,
    };
    std::fs::write(&lock_path, serde_json::to_string(&stale_lock).unwrap()).unwrap();

    let err_denied = acquire_wemm_models_lock_with(
        tmp.path(),
        "migrate",
        500_000,
        |_| ProcessLiveness::AccessDenied,
    )
    .expect_err("ERROR_ACCESS_DENIED 必须保守拒绝");
    assert!(matches!(err_denied, WeMMModelsLockError::AccessDenied(_)));

    // 3. 同一过时锁若确认 Dead => 允许自动回收并成功拿锁（epoch 递增）
    let guard2 = acquire_wemm_models_lock_with(
        tmp.path(),
        "migrate",
        500_000,
        |_| ProcessLiveness::Dead,
    )
    .expect("心跳超 60s 且确认死进程的锁应允许安全回收");
    assert!(guard2.lock_path().exists());
    assert_eq!(guard2.epoch(), 2);
}

#[tokio::test]
async fn test_update_models_dir_copy_verify_migration_lock_conflict_and_startup_recovery() {
    let tmp = TempDirGuard::new("wemm-migrate-http");
    let old_models = tmp.path().join("old_models");
    let new_models = tmp.path().join("new_models");
    let embed_dir = old_models.join("_wemm").join("av_embed");
    let staging_dir = old_models.join("_wemm").join(".staging");
    std::fs::create_dir_all(&embed_dir).unwrap();
    std::fs::create_dir_all(&staging_dir).unwrap();
    std::fs::write(embed_dir.join("main.gguf"), b"wemm-embed-payload").unwrap();
    std::fs::write(embed_dir.join("manifest.json"), b"{\"schemaVersion\":1}").unwrap();
    std::fs::write(staging_dir.join("partial.tmp"), b"staging-uncommitted").unwrap();

    let (coord, state) = build_test_app_state(tmp.path(), &old_models);
    let app = management_routes().with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/api/engine/models-dir", port);

    // 1. 存在活跃 wemm-models.lock 时返回 409
    let lock_path = wemm_models_lock_path(Path::new(&coord.user_data_dir));
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    std::fs::write(
        &lock_path,
        serde_json::to_string(&WeMMModelsLockFile {
            pid: std::process::id(),
            process_start_time: None,
            executable_name: Some("desktop.exe".to_string()),
            owner_nonce: "active-nonce".to_string(),
            epoch: 1,
            purpose: "download".to_string(),
            created_at_ms: now_ms,
            heartbeat_at_ms: now_ms,
        })
        .unwrap(),
    )
    .unwrap();

    assert_eq!(
        client
            .post(&url)
            .json(&json!({ "path": new_models.to_string_lossy() }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    std::fs::remove_file(&lock_path).unwrap();

    // 2. Quarantined 状态返回 409
    let _ = coord
        .arbiter
        .await_reclaim_or_quarantine(vec![std::process::id()], 30, "busy")
        .await;
    assert_eq!(coord.arbiter.focus_state_str().await, "quarantined");
    assert_eq!(
        client
            .post(&url)
            .json(&json!({ "path": new_models.to_string_lossy() }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    coord.arbiter.reset_quarantine_on_engine_restart().await;

    // 3. 正常 Copy-Verify 迁移：成功、跳过 .staging、不平铺到 new_models 根目录、旧模块被清理
    let resp = client
        .post(&url)
        .json(&json!({ "path": new_models.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(new_models.join("_wemm").join("av_embed").join("main.gguf").exists());
    assert!(
        !new_models.join("_wemm").join(".staging").exists(),
        ".staging 必须跳过，不得迁移"
    );
    assert!(
        !new_models.join("main.gguf").exists(),
        "严禁将 _wemm 内部 .gguf 平铺到新模型根目录"
    );
    assert!(!old_models.join("_wemm").join("av_embed").exists());
    assert!(!old_models.join("_wemm").join(".migrating").exists());

    // 4. 启动期崩溃恢复清理：仅清 .migrating 与 .tmp-*，严禁触碰有效模块与 .staging WAL
    let wemm_root = new_models.join("_wemm");
    std::fs::write(wemm_root.join(".migrating"), b"leftover").unwrap();
    std::fs::create_dir_all(wemm_root.join(".tmp-av_video")).unwrap();
    std::fs::write(wemm_root.join(".tmp-av_video").join("half.gguf"), b"half").unwrap();
    std::fs::create_dir_all(wemm_root.join(".staging")).unwrap();
    std::fs::write(wemm_root.join(".staging").join("wal.json"), b"desktop-wal").unwrap();

    let removed = cleanup_wemm_migration_artifacts(&new_models);
    assert!(removed.iter().any(|p| p.ends_with(".migrating")));
    assert!(removed.iter().any(|p| p.ends_with(".tmp-av_video")));
    assert!(!wemm_root.join(".migrating").exists());
    assert!(!wemm_root.join(".tmp-av_video").exists());
    assert!(
        wemm_root.join("av_embed").join("main.gguf").exists(),
        "有效模块不得被启动清理误删"
    );
    assert!(
        wemm_root.join(".staging").join("wal.json").exists(),
        "Desktop .staging/WAL 严禁被引擎启动清理触碰"
    );

    // 额外覆盖 copy_verify_wemm_modules 纯函数在无 _wemm 时安全空操作
    let empty_src = tmp.path().join("empty_src");
    let empty_dst = tmp.path().join("empty_dst");
    std::fs::create_dir_all(&empty_src).unwrap();
    let empty_res = copy_verify_wemm_modules(&empty_src, &empty_dst).unwrap();
    assert!(empty_res.is_empty());

    srv.abort();
}
