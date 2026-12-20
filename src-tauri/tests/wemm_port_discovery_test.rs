// tests/wemm_port_discovery_test.rs
// Ticket 01: WeMM 端口区段发现、/health 全字段探测、子进程环境白名单与 NVIDIA compute_cap 探测集成测试

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Result;
use axum::{routing::get, Json, Router};
use serde_json::json;

use firefly_ai_engine_lib::engine::wemm_discovery::{
    build_wemm_child_env_whitelist, build_wemm_server_args, cleanup_orphan_wemm_discovery_files_with,
    plan_candidate_ports, poll_wemm_health, remove_wemm_discovery_file_if_owned,
    validate_health_ok_payload, write_wemm_discovery_file_atomic, HealthPollConfig,
    HealthWaitFailure, ProcessLiveness, WeMMComputeBackend, WeMMDiscoveryConfig,
    WeMMHealthResponse, WEMM_EMBED_PORT_END, WEMM_EMBED_PORT_START, WEMM_VIDEO_PORT_END,
    WEMM_VIDEO_PORT_START,
};
use firefly_ai_engine_lib::engine::wemm_runner::{
    WeMMRunner, WeMMServerSlot, ENGINE_TOKEN_ENV_VAR,
};
use firefly_ai_engine_lib::hardware::driver_compliance::parse_nvidia_smi_driver_and_compute_cap;
use firefly_ai_engine_lib::hardware::{
    ManagedProcessHandle, ManagedProcessSpec, MemoryBudgetSnapshot, MemoryPressureCallback,
    MemoryPressureLevel, PlatformProbe, ProbeConfidence, ProbeSource, ProbeSubscription,
    ResumeCallback, VramArbiter, VramReclaimProof,
};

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

#[derive(Debug, Clone)]
struct CapturedSpawn {
    args: Vec<String>,
    env: Vec<(String, String)>,
    clear_env: bool,
}

struct MockProcessHandle {
    pid: u32,
    exit_code: Option<i32>,
    reaped_count: Arc<AtomicUsize>,
}

impl ManagedProcessHandle for MockProcessHandle {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }
    fn is_managed_domain(&self) -> bool {
        true
    }
    fn is_tree_exited(&self) -> bool {
        self.exit_code.is_some()
    }
    fn try_exit_code(&self) -> Option<i32> {
        self.exit_code
    }
    fn terminate_and_reap(&self, _timeout: Duration) -> Result<bool> {
        self.reaped_count.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

struct MockProbe {
    captured: Arc<StdMutex<Vec<CapturedSpawn>>>,
    reaped_count: Arc<AtomicUsize>,
    next_pid: AtomicU32,
    exit_code_on_spawn: Option<i32>,
}

impl MockProbe {
    fn new(exit_code_on_spawn: Option<i32>) -> Self {
        Self {
            captured: Arc::new(StdMutex::new(Vec::new())),
            reaped_count: Arc::new(AtomicUsize::new(0)),
            next_pid: AtomicU32::new(50_000),
            exit_code_on_spawn,
        }
    }
}

impl PlatformProbe for MockProbe {
    fn platform_name(&self) -> &'static str {
        "windows"
    }
    fn is_supported(&self) -> bool {
        true
    }
    fn sample_budget(&self) -> MemoryBudgetSnapshot {
        MemoryBudgetSnapshot {
            platform: "windows".to_string(),
            probe_supported: true,
            source: ProbeSource::Dxgi,
            confidence: ProbeConfidence::High,
            is_unified_memory: false,
            budget_bytes: 12 * 1024 * 1024 * 1024,
            current_usage_bytes: 2 * 1024 * 1024 * 1024,
            safety_watermark_bytes: 1_800 * 1024 * 1024,
            net_vram_bytes: 8_400 * 1024 * 1024,
            net_vram_mb: 8400,
            physical_vram_mb: 12288,
            free_ram_mb: 20000,
            pressure: MemoryPressureLevel::Normal,
            sampled_at_ms: 1_700_000_000_000,
            stale: false,
        }
    }
    fn prove_reclaim(&self, _pids: &[u32]) -> VramReclaimProof {
        VramReclaimProof {
            process_tree_exited: true,
            gpu_reclaim_observed: true,
            consecutive_zero_samples: 2,
            probe_valid: true,
        }
    }
    fn spawn_managed(&self, spec: &ManagedProcessSpec) -> Result<Box<dyn ManagedProcessHandle>> {
        self.captured.lock().unwrap().push(CapturedSpawn {
            args: spec.args.clone(),
            env: spec.envs.clone(),
            clear_env: spec.clear_env,
        });
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(MockProcessHandle {
            pid,
            exit_code: self.exit_code_on_spawn,
            reaped_count: self.reaped_count.clone(),
        }))
    }
    fn on_resume(&self, _cb: ResumeCallback) -> Result<ProbeSubscription> {
        Ok(ProbeSubscription::noop())
    }
    fn on_memory_pressure(&self, _cb: MemoryPressureCallback) -> Result<ProbeSubscription> {
        Ok(ProbeSubscription::noop())
    }
}

#[test]
fn test_port_range_sliding_and_out_of_bounds_rejection() {
    // 1. 合法环境变量优先置顶，其余按区段顺序补齐，绝不越界
    let embed_ports = plan_candidate_ports(WeMMServerSlot::Embed, Some(38425));
    assert_eq!(embed_ports.first().copied(), Some(38425));
    assert_eq!(embed_ports.len(), 20);
    assert!(embed_ports
        .iter()
        .all(|p| (WEMM_EMBED_PORT_START..=WEMM_EMBED_PORT_END).contains(p)));

    // 2. 越界端口（38419 / 38440）必须被丢弃，零越界污染
    let embed_oob_low = plan_candidate_ports(WeMMServerSlot::Embed, Some(38419));
    assert_eq!(embed_oob_low.first().copied(), Some(38420));
    assert!(!embed_oob_low.contains(&38419));

    let embed_oob_high = plan_candidate_ports(WeMMServerSlot::Embed, Some(38440));
    assert_eq!(embed_oob_high.first().copied(), Some(38420));
    assert!(!embed_oob_high.contains(&38440));

    let video_ports = plan_candidate_ports(WeMMServerSlot::Video, Some(38450));
    assert_eq!(video_ports.first().copied(), Some(38450));
    assert_eq!(video_ports.len(), 20);
    assert!(video_ports
        .iter()
        .all(|p| (WEMM_VIDEO_PORT_START..=WEMM_VIDEO_PORT_END).contains(p)));
}

#[test]
fn test_env_whitelist_strips_engine_token_and_prepends_ffmpeg() {
    let ffmpeg_dir = PathBuf::from(r"C:\mock-ffmpeg\bin");
    let mut host_env = HashMap::new();
    host_env.insert(
        ENGINE_TOKEN_ENV_VAR.to_string(),
        "super-secret-token".to_string(),
    );
    host_env.insert("CUDA_VISIBLE_DEVICES".to_string(), "0".to_string());
    host_env.insert("SECRET_UNLISTED_KEY".to_string(), "should-strip".to_string());
    host_env.insert("PATH".to_string(), r"C:\Windows\System32".to_string());

    let env_list = build_wemm_child_env_whitelist(Some(&ffmpeg_dir), &host_env);
    let env_map: HashMap<String, String> = env_list.into_iter().collect();

    assert!(
        !env_map.contains_key(ENGINE_TOKEN_ENV_VAR),
        "绝不允许在受托管子进程环境变量中透传 FIREFLY_ENGINE_TOKEN"
    );
    assert!(
        !env_map.contains_key("SECRET_UNLISTED_KEY"),
        "未列入白名单的宿主环境变量必须被剥离"
    );
    assert_eq!(
        env_map.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
        Some("0")
    );

    let path_val = env_map.get("PATH").expect("PATH 必须存在于白名单环境变量中");
    let sep = if cfg!(windows) { ';' } else { ':' };
    let first_entry = path_val.split(sep).next().unwrap_or("");
    assert_eq!(
        first_entry,
        ffmpeg_dir.to_string_lossy().as_ref(),
        "ffmpeg 目录必须位于 PATH 第 0 项"
    );
}

#[test]
fn test_server_args_audio_flag_separation() {
    let embed_args = build_wemm_server_args(
        WeMMServerSlot::Embed,
        38421,
        Path::new("model.gguf"),
        Path::new("mmproj.gguf"),
        Some(Path::new("audio.gguf")),
        "inst-embed-1",
        1234,
    );
    assert!(embed_args.contains(&"--audio-gguf".to_string()));
    assert!(!embed_args.contains(&"--audio-proj".to_string()));
    assert!(embed_args.contains(&"--instance-id".to_string()));
    assert!(embed_args.contains(&"--parent-pid".to_string()));

    let video_args = build_wemm_server_args(
        WeMMServerSlot::Video,
        38441,
        Path::new("video.gguf"),
        Path::new("mmproj.gguf"),
        Some(Path::new("audio-proj.gguf")),
        "inst-video-1",
        1234,
    );
    assert!(video_args.contains(&"--audio-proj".to_string()));
    assert!(!video_args.contains(&"--audio-gguf".to_string()));
}

#[test]
fn test_discovery_file_atomic_owned_removal_and_orphan_cleanup() {
    let tmp = TempDirGuard::new("wemm-disc");
    let cfg = WeMMDiscoveryConfig::new(
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Cuda,
        38422,
        11111,
        "inst-aaa".to_string(),
        1,
        tmp.path().to_string_lossy().to_string(),
    );
    let path = write_wemm_discovery_file_atomic(tmp.path(), WeMMServerSlot::Embed, &cfg)
        .expect("原子写入失败");
    assert!(path.exists());
    let raw = std::fs::read_to_string(&path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["slot"], "wemm_embed");
    assert_eq!(parsed["port"], 38422);
    assert_eq!(parsed["pid"], 11111);
    assert_eq!(parsed["instanceId"], "inst-aaa");
    assert_eq!(parsed["backend"], "cuda");

    // 异者（pid 或 instanceId 不匹配）严禁误删
    assert!(!remove_wemm_discovery_file_if_owned(
        tmp.path(),
        WeMMServerSlot::Embed,
        99999,
        "inst-aaa"
    ));
    assert!(!remove_wemm_discovery_file_if_owned(
        tmp.path(),
        WeMMServerSlot::Embed,
        11111,
        "inst-bbb"
    ));
    assert!(path.exists());

    // 本身持有者可正确自删
    assert!(remove_wemm_discovery_file_if_owned(
        tmp.path(),
        WeMMServerSlot::Embed,
        11111,
        "inst-aaa"
    ));
    assert!(!path.exists());

    // 孤儿清理：仅清 Dead，Alive 与 AccessDenied 必须保留
    let dead_cfg = WeMMDiscoveryConfig::new(
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Vulkan,
        38423,
        22222,
        "inst-dead".to_string(),
        2,
        tmp.path().to_string_lossy().to_string(),
    );
    let denied_cfg = WeMMDiscoveryConfig::new(
        WeMMServerSlot::Video,
        WeMMComputeBackend::Cuda,
        38443,
        33333,
        "inst-denied".to_string(),
        3,
        tmp.path().to_string_lossy().to_string(),
    );
    let dead_path =
        write_wemm_discovery_file_atomic(tmp.path(), WeMMServerSlot::Embed, &dead_cfg).unwrap();
    let denied_path =
        write_wemm_discovery_file_atomic(tmp.path(), WeMMServerSlot::Video, &denied_cfg).unwrap();

    let removed = cleanup_orphan_wemm_discovery_files_with(tmp.path(), |pid| match pid {
        22222 => ProcessLiveness::Dead,
        33333 => ProcessLiveness::AccessDenied,
        _ => ProcessLiveness::Alive,
    });
    assert_eq!(removed.len(), 1);
    assert!(!dead_path.exists());
    assert!(denied_path.exists(), "ACCESS_DENIED 必须保守保留，禁止误删");
}

#[tokio::test]
async fn test_poll_wemm_health_503_progress_then_200_and_full_field_verification() {
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();
    let app = Router::new().route(
        "/health",
        get(move || {
            let c = counter_clone.clone();
            async move {
                let n = c.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "status": "loading", "progress": 0.25 * ((n + 1) as f64) })),
                    )
                } else {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({
                            "status": "ok",
                            "apiVersion": 1,
                            "slot": "wemm_embed",
                            "backend": "cuda",
                            "instanceId": "inst-ok-1"
                        })),
                    )
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = HealthPollConfig {
        poll_interval: Duration::from_millis(20),
        stall_timeout: Duration::from_secs(5),
        max_timeout: Duration::from_secs(5),
    };
    let alive_handle = MockProcessHandle {
        pid: 60001,
        exit_code: None,
        reaped_count: Arc::new(AtomicUsize::new(0)),
    };
    let mut progress_events = Vec::new();
    poll_wemm_health(
        port,
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Cuda,
        "inst-ok-1",
        &alive_handle,
        cfg,
        |p| progress_events.push(p),
    )
    .await
    .expect("应成功通过 /health 200 全字段校验");
    assert!(!progress_events.is_empty(), "503 loading 进度应回调上报");

    // 校验全字段防串台（instanceId / apiVersion / slot / backend 任一不匹配即失败）
    let sample_ok = WeMMHealthResponse {
        status: "ok".to_string(),
        api_version: Some(1),
        slot: Some("wemm_embed".to_string()),
        backend: Some("cuda".to_string()),
        instance_id: Some("inst-ok-1".to_string()),
        progress: None,
    };
    assert!(validate_health_ok_payload(
        &sample_ok,
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Cuda,
        "inst-ok-1"
    )
    .is_ok());
    assert!(validate_health_ok_payload(
        &sample_ok,
        WeMMServerSlot::Video,
        WeMMComputeBackend::Cuda,
        "inst-ok-1"
    )
    .is_err());
    assert!(validate_health_ok_payload(
        &sample_ok,
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Vulkan,
        "inst-ok-1"
    )
    .is_err());
    assert!(validate_health_ok_payload(
        &sample_ok,
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Cuda,
        "inst-other"
    )
    .is_err());

    srv.abort();
}

#[tokio::test]
async fn test_poll_wemm_health_stall_timeout_and_fatal_exit_fast_fail() {
    // 1. 503 progress 停滞触发 Timeout
    let app = Router::new().route(
        "/health",
        get(|| async {
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "loading", "progress": 0.42 })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = HealthPollConfig {
        poll_interval: Duration::from_millis(20),
        stall_timeout: Duration::from_millis(120),
        max_timeout: Duration::from_secs(2),
    };
    let alive_handle = MockProcessHandle {
        pid: 60002,
        exit_code: None,
        reaped_count: Arc::new(AtomicUsize::new(0)),
    };
    let err = poll_wemm_health(
        port,
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Cuda,
        "inst-stall",
        &alive_handle,
        cfg,
        |_| {},
    )
    .await
    .expect_err("503 progress 卡死应触发 Timeout");
    assert!(
        matches!(err, HealthWaitFailure::Timeout(_)),
        "期望 Timeout，实际: {:?}",
        err
    );
    srv.abort();

    // 2. 子进程以非 bind 致命退出码（0xC0000135）退出时立即快失败
    let fatal_handle = MockProcessHandle {
        pid: 60003,
        exit_code: Some(-1073741515), // 0xC0000135 STATUS_DLL_NOT_FOUND
        reaped_count: Arc::new(AtomicUsize::new(0)),
    };
    let err_fatal = poll_wemm_health(
        port,
        WeMMServerSlot::Embed,
        WeMMComputeBackend::Cuda,
        "inst-fatal",
        &fatal_handle,
        cfg,
        |_| {},
    )
    .await
    .expect_err("致命退出码必须立即快失败");
    assert!(
        matches!(err_fatal, HealthWaitFailure::FatalNonBind { .. }),
        "期望 FatalNonBind，实际: {:?}",
        err_fatal
    );
}

#[tokio::test]
async fn test_spawn_resident_server_fatal_fast_fail_reaps_child_and_no_discovery_file() {
    let tmp = TempDirGuard::new("wemm-spawn-fatal");
    let probe = Arc::new(MockProbe::new(Some(-1073741515)));
    let arbiter = VramArbiter::new_with_probe(Some(probe.clone()));
    let runner = WeMMRunner::new(arbiter);
    runner.set_user_data_dir(tmp.path().to_path_buf());
    runner.set_ffmpeg_dir(Some(PathBuf::from(r"C:\mock-ffmpeg\bin")));
    std::env::set_var(ENGINE_TOKEN_ENV_VAR, "must-never-leak-token-0123456789abcdef");

    let health_cfg = HealthPollConfig {
        poll_interval: Duration::from_millis(10),
        stall_timeout: Duration::from_millis(100),
        max_timeout: Duration::from_millis(200),
    };
    let res = runner
        .spawn_resident_server(
            WeMMServerSlot::Embed,
            WeMMComputeBackend::Cuda,
            Path::new("wemm-embed-server.exe"),
            Path::new("embed.gguf"),
            Path::new("mmproj.gguf"),
            Path::new("audio.gguf"),
            health_cfg,
        )
        .await;
    assert!(res.is_err(), "非 bind 致命退出应立即快失败");

    // 必须只尝试 1 次（非 bind 致命错误禁止重试），并回收子进程句柄
    let spawns = probe.captured.lock().unwrap().clone();
    assert_eq!(spawns.len(), 1, "非 bind 致命退出禁止重试");
    assert!(spawns[0].clear_env, "必须启用 clear_env 白名单隔离");
    assert!(
        spawns[0].args.contains(&"--audio-gguf".to_string())
            && spawns[0].args.contains(&"--instance-id".to_string()),
        "Embed 槽位 CLI 必须传入 --audio-gguf 与 --instance-id"
    );
    assert!(
        !spawns[0]
            .env
            .iter()
            .any(|(k, _)| k == ENGINE_TOKEN_ENV_VAR),
        "受托管子进程严禁接收 FIREFLY_ENGINE_TOKEN"
    );
    assert_eq!(
        probe.reaped_count.load(Ordering::SeqCst),
        1,
        "失败退出后必须 terminate_and_reap 回收零残留"
    );
    // 发现文件绝不得写入
    assert!(!tmp
        .path()
        .join("run")
        .join("wemm-embed-config.json")
        .exists());
}

#[test]
fn test_parse_nvidia_smi_driver_and_compute_cap() {
    assert_eq!(
        parse_nvidia_smi_driver_and_compute_cap("566.36, 8.9\n"),
        (Some("566.36".to_string()), Some("8.9".to_string()))
    );
    assert_eq!(
        parse_nvidia_smi_driver_and_compute_cap("551.86, 8.6\n551.86, 7.5\n"),
        (Some("551.86".to_string()), Some("8.6".to_string()))
    );
    assert_eq!(
        parse_nvidia_smi_driver_and_compute_cap("560.70, [N/A]\n"),
        (Some("560.70".to_string()), None)
    );
    assert_eq!(
        parse_nvidia_smi_driver_and_compute_cap(""),
        (None, None)
    );
}
