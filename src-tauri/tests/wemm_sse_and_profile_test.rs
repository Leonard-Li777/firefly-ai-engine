// tests/wemm_sse_and_profile_test.rs
// Ticket 02: EngineStatus.wemm SSE revision 联动、全局单调 errorSeq、/api/wemm/profile 鉴权与 O(1) stat 核验集成测试

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use firefly_ai_engine_lib::config::EngineConfig;
use firefly_ai_engine_lib::engine::wemm_discovery::{
    probe_wemm_model_ready, WeMMModelManifestFileV1, WeMMModelManifestV1,
};
use firefly_ai_engine_lib::engine::wemm_runner::{
    RuntimeSlotErrorCode, ENGINE_TOKEN_HEADER, WEMM_EMBED_SLOT, WEMM_VIDEO_SLOT,
};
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

fn build_test_coordinator(data_dir: &Path, models_dir: &Path) -> Arc<EngineCoordinator> {
    let mut cfg = EngineConfig::default();
    cfg.data_dir = data_dir.to_path_buf();
    cfg.models_dir = models_dir.to_path_buf();
    let config = Arc::new(Mutex::new(cfg));
    let hardware = Arc::new(HardwareDetector::new(vec![]));
    let compliance = DriverComplianceService::new();
    let proxy_state = ProxyState::new();
    EngineCoordinator::new_with_log_dir(
        hardware,
        compliance,
        vec![],
        config,
        proxy_state,
        None,
    )
}

fn write_valid_wemm_module(models_dir: &Path, slot_name: &str) -> PathBuf {
    let module_dir = models_dir.join("_wemm").join(slot_name);
    std::fs::create_dir_all(&module_dir).unwrap();
    let f1 = b"main-model-bytes-123456";
    let f2 = b"mmproj-bytes-1234";
    let f3 = b"audio-bytes-12345";
    std::fs::write(module_dir.join("main.gguf"), f1).unwrap();
    std::fs::write(module_dir.join("mmproj.gguf"), f2).unwrap();
    std::fs::write(module_dir.join("audio.gguf"), f3).unwrap();

    let manifest = WeMMModelManifestV1 {
        schema_version: 1,
        module_id: slot_name.to_string(),
        revision: "rev-test-1".to_string(),
        digest16: "0123456789abcdef".to_string(),
        committed_at: "2026-12-16T00:00:00Z".to_string(),
        files: vec![
            WeMMModelManifestFileV1 {
                role: "language".to_string(),
                name: "main.gguf".to_string(),
                size: f1.len() as u64,
                sha256: "unused-during-o1-stat".to_string(),
            },
            WeMMModelManifestFileV1 {
                role: "mmproj".to_string(),
                name: "mmproj.gguf".to_string(),
                size: f2.len() as u64,
                sha256: "unused-mmproj".to_string(),
            },
            WeMMModelManifestFileV1 {
                role: "audio".to_string(),
                name: "audio.gguf".to_string(),
                size: f3.len() as u64,
                sha256: "unused-audio".to_string(),
            },
        ],
    };
    std::fs::write(
        module_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    module_dir
}

#[tokio::test]
async fn test_wemm_state_transitions_increment_top_level_revision_and_monotonic_error_seq() {
    let tmp = TempDirGuard::new("wemm-sse-rev");
    let coordinator = build_test_coordinator(tmp.path(), &tmp.path().join("models"));
    let mut rx = coordinator.status_broadcast.subscribe();

    let initial = coordinator.get_status().await;
    let rev0 = initial.revision;
    let boot_id = initial.wemm.engine_boot_id.clone();
    assert!(!boot_id.is_empty());
    assert_eq!(initial.wemm.active_slot, "idle");
    assert_eq!(initial.wemm.error_seq, None);

    // 1. 切换 swapping_to => 顶层 revision 必须单调递增并广播
    coordinator
        .wemm_runner
        .set_swapping_to(Some("wemm_embed"), Some(1500))
        .await;
    let frame1 = rx.recv().await.expect("应收到 swapping_to 广播帧");
    assert!(frame1.revision > rev0);
    assert_eq!(frame1.wemm.swapping_to.as_deref(), Some("wemm_embed"));
    assert_eq!(frame1.wemm.eta_ms, Some(1500));

    // 2. 记录第 1 次运行态错误 => errorSeq 递增为 1
    let seq1 = coordinator
        .wemm_runner
        .record_runtime_error(RuntimeSlotErrorCode::WemmVramExhausted)
        .await;
    assert_eq!(seq1, 1);
    let frame2 = rx.recv().await.expect("应收到第 1 次运行态错误广播帧");
    assert!(frame2.revision > frame1.revision);
    assert_eq!(frame2.wemm.engine_boot_id, boot_id);
    assert_eq!(frame2.wemm.error_seq, Some(1));
    assert_eq!(
        frame2.wemm.error_code,
        Some(RuntimeSlotErrorCode::WemmVramExhausted)
    );

    // 3. 记录第 2 次运行态错误 => 同一 engineBootId 内跨槽位共享全局单调递增序列 errorSeq = 2
    let seq2 = coordinator
        .wemm_runner
        .record_runtime_error(RuntimeSlotErrorCode::WemmStartFailed)
        .await;
    assert_eq!(seq2, 2);
    let frame3 = rx.recv().await.expect("应收到第 2 次运行态错误广播帧");
    assert!(frame3.revision > frame2.revision);
    assert_eq!(frame3.wemm.engine_boot_id, boot_id);
    assert_eq!(frame3.wemm.error_seq, Some(2));
    assert_eq!(
        frame3.wemm.error_code,
        Some(RuntimeSlotErrorCode::WemmStartFailed)
    );

    // 4. 确认 JSON 序列化键名为 camelCase 且仅限 3 个运行态错误码
    let json_val = serde_json::to_value(&frame3.wemm).unwrap();
    assert_eq!(json_val["errorSeq"], 2);
    assert_eq!(json_val["errorCode"], "WEMM_START_FAILED");
    assert_eq!(json_val["engineBootId"], boot_id);
    assert_eq!(
        serde_json::to_value(RuntimeSlotErrorCode::WemmProcessCrashed).unwrap(),
        "WEMM_PROCESS_CRASHED"
    );
}

#[test]
fn test_wemm_model_manifest_o1_stat_probe_and_security_guards() {
    let tmp = TempDirGuard::new("wemm-manifest-stat");
    let models_dir = tmp.path().join("models");

    // 初始不存在 => false
    assert!(!probe_wemm_model_ready(&models_dir, WEMM_EMBED_SLOT));

    // 完整 3 文件 => true
    let embed_dir = write_valid_wemm_module(&models_dir, WEMM_EMBED_SLOT);
    assert!(probe_wemm_model_ready(&models_dir, WEMM_EMBED_SLOT));

    // 删除任意 1 个文件后立即返回 false（零缓存）
    std::fs::remove_file(embed_dir.join("audio.gguf")).unwrap();
    assert!(!probe_wemm_model_ready(&models_dir, WEMM_EMBED_SLOT));

    // 恢复文件但字节数不匹配 => false
    std::fs::write(embed_dir.join("audio.gguf"), b"wrong-len").unwrap();
    assert!(!probe_wemm_model_ready(&models_dir, WEMM_EMBED_SLOT));

    // 非法 schemaVersion => false
    let video_dir = models_dir.join("_wemm").join(WEMM_VIDEO_SLOT);
    std::fs::create_dir_all(&video_dir).unwrap();
    std::fs::write(video_dir.join("a.gguf"), b"1234").unwrap();
    std::fs::write(
        video_dir.join("manifest.json"),
        serde_json::to_string(&json!({
            "schemaVersion": 2,
            "moduleId": WEMM_VIDEO_SLOT,
            "files": [{ "role": "main", "filename": "a.gguf", "sizeBytes": 4 }]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(!probe_wemm_model_ready(&models_dir, WEMM_VIDEO_SLOT));

    // 路径穿越 filename（../ 或含 / \）=> 严格拒绝 false
    std::fs::write(
        video_dir.join("manifest.json"),
        serde_json::to_string(&json!({
            "schemaVersion": 1,
            "moduleId": WEMM_VIDEO_SLOT,
            "files": [{ "role": "main", "filename": "../av_embed/main.gguf", "sizeBytes": 23 }]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(!probe_wemm_model_ready(&models_dir, WEMM_VIDEO_SLOT));
}

#[tokio::test]
async fn test_wemm_profile_http_auth_and_extended_fields_without_stale_cache() {
    let tmp = TempDirGuard::new("wemm-profile-http");
    let models_dir = tmp.path().join("models");
    std::fs::create_dir_all(&models_dir).unwrap();
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
    std::env::set_var("FIREFLY_ENGINE_TOKEN", &token);
    let coordinator = build_test_coordinator(tmp.path(), &models_dir);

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
    let app = management_routes().with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/api/wemm/profile", port);

    // 1. 缺 Token => 401
    let resp_no_auth = client.get(&url).send().await.unwrap();
    assert_eq!(resp_no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. 错 Token => 401
    let resp_bad_auth = client
        .get(&url)
        .header(ENGINE_TOKEN_HEADER, "wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp_bad_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. 合法 Token => 200，验证既有 7 字段 + 增量字段
    let resp_ok = client
        .get(&url)
        .header(ENGINE_TOKEN_HEADER, &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp_ok.json().await.unwrap();

    // 既有 7 字段保留
    assert!(body.get("snapshot").is_some());
    assert!(body.get("probeSupported").is_some());
    assert!(body.get("source").is_some());
    assert!(body.get("confidence").is_some());
    assert!(body.get("profile").is_some());
    assert!(body.get("quarantined").is_some());
    assert!(body.get("canStart").is_some());

    // 增量只读字段
    assert_eq!(
        body["modelsDir"].as_str(),
        Some(models_dir.to_string_lossy().as_ref())
    );
    assert_eq!(body["embedModelReady"], false);
    assert_eq!(body["videoModelReady"], false);
    assert!(body.get("embedRuntimeReady").is_some());
    assert!(body.get("videoRuntimeReady").is_some());
    assert!(body.get("arbiterPhase").is_some());
    assert!(body.get("focusState").is_some());

    // 4. 落盘完整 av_embed 模型后立即复查 => embedModelReady == true
    let embed_dir = write_valid_wemm_module(&models_dir, WEMM_EMBED_SLOT);
    let body2: serde_json::Value = client
        .get(&url)
        .header(ENGINE_TOKEN_HEADER, &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body2["embedModelReady"], true);

    // 5. 删除主文件后立即复查 => embedModelReady 立即回落 false（零陈旧缓存）
    std::fs::remove_file(embed_dir.join("main.gguf")).unwrap();
    let body3: serde_json::Value = client
        .get(&url)
        .header(ENGINE_TOKEN_HEADER, &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body3["embedModelReady"], false);

    srv.abort();
}
