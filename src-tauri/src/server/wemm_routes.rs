// server/wemm_routes.rs
// WeMM Spec v1.10.0 §2.5 / §3.4 / Ticket 04:
// 本地 HTTP NDJSON 流式端点、32B X-Firefly-Engine-Token 鉴权、
// 断连 Drop 取消守卫、Single-Flight Cancelling 与确定性 500 错误映射。
//
// 挂载端点（Axum 0.8 路径参数语法 `{request_id}`）：
// - GET  /api/wemm/profile
// - POST /api/wemm/embed               (media_segment: NDJSON 流 + 3s 独立心跳; query_text: 仅 IdleLease 升级 GpuQuery)
// - POST /api/wemm/video-analyze       (NDJSON 流含 phase: "prefill" | "token" + 3s 独立心跳)
// - POST /api/wemm/cancel/{request_id} (显式协作取消双保险)

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::engine::focus_job::CancelToken;
use crate::engine::wemm_runner::{
    classify_deterministic_failure, estimate_and_clamp_video_frames, plan_chunk_windows,
    CancelOutcome, WeMMErrorKind, WeMMRunner, WeMMServerSlot, ENGINE_TOKEN_HEADER,
    WEMM_EMBEDDING_DIM, WEMM_EMBED_SERVER_NAME, WEMM_JOB_KIND,
};
use crate::hardware::{FocusLeaseState, LeaseSeq};
use crate::server::api::AppState;

// ─────────────────────── 请求 / 响应契约结构 ───────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct WemmEmbedRequest {
    pub request_id: String,
    pub lease_id: Option<String>,
    pub lease_seq: Option<LeaseSeq>,
    pub workspace_id: String,
    pub mode: String, // "media_segment" | "query_text"
    pub media_path: Option<String>,
    pub seg_index: Option<u32>,
    pub start_sec: Option<f64>,
    pub end_sec: Option<f64>,
    #[serde(default)]
    pub start_chunk_idx: usize,
    pub text: Option<String>,
    #[serde(default = "default_output_dim")]
    pub output_dim: usize,
}

fn default_output_dim() -> usize {
    WEMM_EMBEDDING_DIM
}

#[derive(Debug, Clone, Deserialize)]
pub struct WemmVideoAnalyzeRequest {
    pub request_id: String,
    pub lease_id: String,
    pub lease_seq: LeaseSeq,
    pub workspace_id: String,
    pub media_path: String,
    pub seg_index: u32,
    pub start_sec: f64,
    pub end_sec: f64,
    pub ctx_size: u32,     // 4096 | 8192
    pub fps: u32,          // 1
    pub max_frames: u32,   // 8 | 16 | 32
    pub total_pixels: u32, // 131072 | 262144 | 524288
    /// 为 true 时强制纯视觉模式（不加载 2 GiB audio.gguf，由外部 CPU SenseVoice 补齐语音转写）
    #[serde(default)]
    pub visual_only: bool,
    /// 可选：外部 CPU SenseVoice 语音转写文本（纯视觉模式下注入 prompt 并兜底回填 speechText）
    #[serde(default)]
    pub asr_transcript: Option<String>,
    /// 可选：覆盖单次推理最大输出 token 数（不写死在推理进程内，按 ctx_size 边界安全限幅）
    #[serde(default)]
    pub max_new_tokens: Option<u32>,
    /// 可选：覆盖推理提示词模板（免重编译调优）
    #[serde(default)]
    pub user_prompt: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WemmCancelRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WemmFocusAcquireRequest {
    #[serde(default)]
    pub request_id: Option<String>,
    pub workspace_id: String,
    #[serde(default)]
    pub wave_idx: usize,
    #[serde(default)]
    pub visual_only: bool,
}

fn default_swap_wave_idx() -> usize {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct WemmFocusSwapRequest {
    #[serde(default)]
    pub request_id: Option<String>,
    pub workspace_id: String,
    pub lease_id: String,
    pub lease_seq: LeaseSeq,
    #[serde(default = "default_swap_wave_idx")]
    pub to_wave_idx: usize,
    #[serde(default)]
    pub visual_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WemmFocusHeartbeatRequest {
    #[serde(default)]
    pub request_id: Option<String>,
    pub lease_id: String,
    pub lease_seq: LeaseSeq,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WemmFocusReleaseRequest {
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub lease_seq: Option<LeaseSeq>,
}

/// Stage 3 结构化摘要产物（Spec §3.2 `Stage3Summary`, `schemaVersion = 1`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stage3Summary {
    pub schema_version: u32,
    pub model_ver: String,
    pub quality_preset: String, // "high" | "standard"
    pub has_effective_audio: bool,
    pub segments: Vec<Stage3SummarySegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stage3SummarySegment {
    pub start_sec: f64,
    pub end_sec: f64,
    pub summary: String,
    pub camera_movement: Vec<String>,
    pub mood_tags: Vec<String>,
    pub bgm_description: String,
    pub speech_text: String,
    pub spoken_keywords: Vec<String>,
    pub anchor_time_sec: f64,
}

// ─────────────────────── 统一错误体与鉴权辅助 ───────────────────────

/// 构造 Spec §3.4 统一错误响应：`{ request_id, error: { code, message } }`
fn error_response(request_id: &str, err: WeMMErrorKind) -> Response {
    let status_u16 = err.http_status_u16();
    // 硬防线：绝不允许任何确定性失败落入 503
    let safe_status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = json!({
        "request_id": request_id,
        "error": {
            "code": err.error_code(),
            "message": err.message(),
        }
    });
    (safe_status, Json(body)).into_response()
}

fn extract_header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn extract_request_id(headers: &HeaderMap, fallback: &str) -> String {
    extract_header_str(headers, "x-request-id")
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| fallback.to_string())
}

fn verify_request_auth(
    runner: &WeMMRunner,
    headers: &HeaderMap,
    request_id: &str,
) -> Result<(), Response> {
    let token = extract_header_str(headers, ENGINE_TOKEN_HEADER);
    runner
        .verify_token(token)
        .map_err(|err| error_response(request_id, err))
}

// ─────────────────────── 断连 Drop 取消守卫 NDJSON 流 ───────────────────────

/// 客户端 HTTP 断连时由 Axum/Hyper 析构此 Stream，自动触发 CancelToken 与 single-flight Cancelling
struct DisconnectCancelStream {
    rx: mpsc::Receiver<Bytes>,
    cancel_token: CancelToken,
    runner: Arc<WeMMRunner>,
    request_id: String,
    completed: bool,
}

impl Stream for DisconnectCancelStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(chunk))),
            Poll::Ready(None) => {
                self.completed = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for DisconnectCancelStream {
    fn drop(&mut self) {
        if !self.completed && !self.cancel_token.is_cancelled() {
            debug!(
                "[WeMMRoutes] 客户端断连触发 Drop 守卫，进入 Cancelling (request_id={})",
                self.request_id
            );
            self.runner.set_cancelling(true);
            self.cancel_token.cancel();
        }
    }
}

fn ndjson_response(
    rx: mpsc::Receiver<Bytes>,
    cancel_token: CancelToken,
    runner: Arc<WeMMRunner>,
    request_id: String,
) -> Response {
    let stream = DisconnectCancelStream {
        rx,
        cancel_token,
        runner,
        request_id,
        completed: false,
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn encode_ndjson_line(value: &serde_json::Value) -> Bytes {
    let mut s = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    s.push('\n');
    Bytes::from(s)
}

// ─────────────────────── 路由注册 ───────────────────────

pub fn wemm_routes() -> Router<AppState> {
    Router::new()
        .route("/api/wemm/profile", get(get_wemm_profile))
        .route("/api/wemm/embed", post(post_wemm_embed))
        .route("/api/wemm/video-analyze", post(post_wemm_video_analyze))
        .route("/api/wemm/cancel/{request_id}", post(post_wemm_cancel))
        .route("/api/wemm/focus/acquire", post(post_wemm_focus_acquire))
        .route("/api/wemm/focus/swap", post(post_wemm_focus_swap))
        .route("/api/wemm/focus/heartbeat", post(post_wemm_focus_heartbeat))
        .route("/api/wemm/focus/release", post(post_wemm_focus_release))
}

// ─────────────────────── Handlers ───────────────────────

/// `GET /api/wemm/profile`
/// 返回引擎权威 `MemoryBudgetSnapshot`、探针 `source`/`confidence`、`WeMMVramProfile`
/// 以及 Spec v1.11.1 §3.4 增量 11 个只读就绪与运行态字段（实时 O(1) stat，零缓存，严禁 SHA-256）
async fn get_wemm_profile(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let req_id = extract_request_id(&headers, "profile");
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    let models_dir = {
        let cfg = state.coordinator.config.lock().await;
        cfg.models_dir.clone()
    };
    let nvidia_probe = crate::hardware::driver_compliance::detect_nvidia_gpu_probe_info().await;
    let resp = runner
        .get_profile_snapshot_with_context(
            &models_dir,
            &state.coordinator.install_bin_dirs,
            &nvidia_probe,
        )
        .await;
    (StatusCode::OK, Json(resp)).into_response()
}

/// `POST /api/wemm/embed`
/// - `media_segment`：支持 `start_chunk_idx` 断点零重算续跑，逐 chunk NDJSON 流 + 独立异步 3s 心跳
/// - `query_text`：仅在 `VramArbiter` 持有 `IdleLease(wemm-embed-server)` 时原子升级 `GpuQuery` 复用
async fn post_wemm_embed(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WemmEmbedRequest>,
) -> Response {
    let req_id = extract_request_id(&headers, &req.request_id);
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    if req.request_id.trim().is_empty() {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError("request_id 不能为空".to_string()),
        );
    }
    if req.output_dim != WEMM_EMBEDDING_DIM {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError(format!(
                "output_dim 必须锁定为 {}（MRL 512 维）",
                WEMM_EMBEDDING_DIM
            )),
        );
    }

    match req.mode.as_str() {
        "query_text" => handle_embed_query_text(runner, req).await,
        "media_segment" => handle_embed_media_segment(runner, req).await,
        other => error_response(
            &req_id,
            WeMMErrorKind::SchemaError(format!("未知 embed mode: {}", other)),
        ),
    }
}

async fn handle_embed_query_text(runner: Arc<WeMMRunner>, req: WemmEmbedRequest) -> Response {
    let text = match req.text.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => {
            return error_response(
                &req.request_id,
                WeMMErrorKind::SchemaError("query_text 模式要求非空 text 字段".to_string()),
            );
        }
    };

    // 1. Single-Flight Cancelling 拦截与重复 request_id 保护
    let active_entry = match runner
        .register_active_request(
            req.request_id.clone(),
            req.workspace_id.clone(),
            WeMMServerSlot::Embed,
        )
        .await
    {
        Ok(entry) => entry,
        Err(err) => return error_response(&req.request_id, err),
    };

    // 2. 允许 IdleLease(wemm-embed-server) 原子升级为 GpuQuery，或在前台搜索抢占 Stage 2 (wave_idx=0) 时热借用
    let (grant, borrowed_from_wave) = match runner
        .controller()
        .acquire_gpu_query_or_borrow_embed_wave(WEMM_EMBED_SERVER_NAME, WEMM_JOB_KIND)
        .await
    {
        Ok(res) => res,
        Err(lease_err) => {
            runner.finish_active_request(&req.request_id).await;
            return error_response(&req.request_id, WeMMRunner::map_lease_error(lease_err));
        }
    };

    let started = Instant::now();
    let vector = compute_or_forward_text_embedding(&runner, &text, &active_entry.cancel_token).await;

    // 3. 非借用态（IdleLease 升级）结束时回退 IdleLease；借用 Stage 2 Wave 租约时保持原 Held(wave_idx=0) 不变
    if !borrowed_from_wave {
        let _ = runner
            .controller()
            .release_gpu_query(&grant.lease_id, WEMM_EMBED_SERVER_NAME.to_string())
            .await;
    }
    runner.finish_active_request(&req.request_id).await;

    match vector {
        Ok(vec512) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let body = json!({
                "request_id": req.request_id,
                "dim": WEMM_EMBEDDING_DIM,
                "chunks": [{
                    "chunk_idx": 0,
                    "start_sec": null,
                    "end_sec": null,
                    "vector": vec512,
                }],
                "latency_ms": latency_ms,
            });
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(err) => error_response(&req.request_id, err),
    }
}

async fn handle_embed_media_segment(runner: Arc<WeMMRunner>, req: WemmEmbedRequest) -> Response {
    let media_path_raw = match req.media_path.as_deref() {
        Some(p) => p,
        None => {
            return error_response(
                &req.request_id,
                WeMMErrorKind::SchemaError("media_segment 模式缺少 media_path".to_string()),
            );
        }
    };
    let validated_path = match runner.assert_allowed_media_path(media_path_raw) {
        Ok(p) => p,
        Err(err) => return error_response(&req.request_id, err),
    };

    let (start_sec, end_sec) = match (req.start_sec, req.end_sec) {
        (Some(s), Some(e)) if e > s && s >= 0.0 => (s, e),
        _ => {
            return error_response(
                &req.request_id,
                WeMMErrorKind::SchemaError("start_sec / end_sec 非法".to_string()),
            );
        }
    };

    let (lease_id, lease_seq) = match (req.lease_id.clone(), req.lease_seq.clone()) {
        (Some(lid), Some(lseq)) => (lid, lseq),
        _ => {
            return error_response(
                &req.request_id,
                WeMMErrorKind::SchemaError("media_segment 模式必须提供 lease_id 与 lease_seq".to_string()),
            );
        }
    };

    // 校验租约归属与纪元栅栏
    if !runner.arbiter().verify_lease_seq(&lease_id, &lease_seq).await {
        return error_response(
            &req.request_id,
            WeMMErrorKind::EmbedOwnerConflict("lease_id 或 lease_seq 与当前 GPU 槽位持有者不匹配".to_string()),
        );
    }

    // Fail-closed：开流前确认常驻 wemm-embed-server 已就绪，绝不返回 200 伪成功流
    if runner.resident_server_port(WeMMServerSlot::Embed).await.is_none() {
        return error_response(
            &req.request_id,
            WeMMErrorKind::DeterministicFailure {
                code: "WEMM_SERVER_NOT_RUNNING".to_string(),
                message: "常驻 wemm-embed-server 未运行，拒绝执行音画向量编码".to_string(),
            },
        );
    }

    let active_entry = match runner
        .register_active_request(
            req.request_id.clone(),
            req.workspace_id.clone(),
            WeMMServerSlot::Embed,
        )
        .await
    {
        Ok(entry) => entry,
        Err(err) => return error_response(&req.request_id, err),
    };

    let chunks = plan_chunk_windows(start_sec, end_sec);
    let total_chunk_count = chunks.len();
    let start_chunk_idx = req.start_chunk_idx;
    let cancel_token = active_entry.cancel_token.clone();
    let preempted_flag = active_entry.preempted.clone();
    let (tx, rx) = mpsc::channel::<Bytes>(32);

    let req_id_for_stream = req.request_id.clone();
    let runner_for_stream = runner.clone();
    let cancel_for_stream = cancel_token.clone();

    // 1. 独立异步心跳任务（每 3s 写出 heartbeat 帧，与推理执行完全解耦）
    let hb_tx = tx.clone();
    let hb_cancel = cancel_token.clone();
    let hb_lease_id = lease_id.clone();
    let hb_lease_seq = lease_seq.clone();
    let hb_interval = runner.heartbeat_interval();
    let stream_start = Instant::now();

    let hb_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = hb_cancel.cancelled() => break,
                _ = tokio::time::sleep(hb_interval) => {
                    let frame = json!({
                        "type": "heartbeat",
                        "lease_id": hb_lease_id,
                        "lease_seq": hb_lease_seq,
                        "monotonic_ms": stream_start.elapsed().as_millis() as u64,
                    });
                    if hb_tx.send(encode_ndjson_line(&frame)).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // 2. 逐 chunk 推理输出任务（跳过 < start_chunk_idx，零重复算力消耗）
    let runner_worker = runner.clone();
    tokio::spawn(async move {
        let mut emitted = 0usize;
        for (chunk_idx, c_start, c_end) in chunks.into_iter().skip(start_chunk_idx) {
            if cancel_token.is_cancelled() {
                let term_type = if preempted_flag.load(Ordering::SeqCst) {
                    "preempted"
                } else {
                    "cancelled"
                };
                let term = json!({
                    "type": term_type,
                    "request_id": req.request_id,
                    "lease_id": lease_id,
                    "lease_seq": lease_seq,
                });
                let _ = tx.send(encode_ndjson_line(&term)).await;
                hb_handle.abort();
                runner_worker.finish_active_request(&req.request_id).await;
                return;
            }

            let vector = match compute_or_forward_chunk_embedding(
                &runner_worker,
                &validated_path,
                chunk_idx,
                c_start,
                c_end,
                &cancel_token,
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    let err_frame = json!({
                        "type": "error",
                        "request_id": req.request_id,
                        "lease_id": lease_id,
                        "lease_seq": lease_seq,
                        "http_status": err.http_status_u16(),
                        "error": {
                            "code": err.error_code(),
                            "message": err.message(),
                        }
                    });
                    let _ = tx.send(encode_ndjson_line(&err_frame)).await;
                    hb_handle.abort();
                    runner_worker.finish_active_request(&req.request_id).await;
                    return;
                }
            };

            let chunk_frame = json!({
                "type": "chunk",
                "request_id": req.request_id,
                "lease_id": lease_id,
                "lease_seq": lease_seq,
                "chunk_idx": chunk_idx,
                "start_sec": c_start,
                "end_sec": c_end,
                "dim": WEMM_EMBEDDING_DIM,
                "vector": vector,
            });
            if tx.send(encode_ndjson_line(&chunk_frame)).await.is_err() {
                cancel_token.cancel();
                break;
            }
            emitted += 1;
        }

        if !cancel_token.is_cancelled() {
            let done_frame = json!({
                "type": "done",
                "request_id": req.request_id,
                "lease_id": lease_id,
                "lease_seq": lease_seq,
                "chunk_count": total_chunk_count,
                "emitted_chunk_count": emitted,
                "latency_ms": stream_start.elapsed().as_millis() as u64,
            });
            let _ = tx.send(encode_ndjson_line(&done_frame)).await;
        }

        hb_handle.abort();
        runner_worker.finish_active_request(&req.request_id).await;
    });

    ndjson_response(rx, cancel_for_stream, runner_for_stream, req_id_for_stream)
}

/// `POST /api/wemm/video-analyze`
/// 流式输出 `heartbeat` / `progress`（含 `phase: "prefill" | "token"` 与 `lease_seq`）及 `result`（`Stage3Summary`）
async fn post_wemm_video_analyze(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WemmVideoAnalyzeRequest>,
) -> Response {
    let req_id = extract_request_id(&headers, &req.request_id);
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    if req.request_id.trim().is_empty() {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError("request_id 不能为空".to_string()),
        );
    }
    if !matches!(req.ctx_size, 4096 | 8192)
        || req.fps != 1
        || !matches!(req.max_frames, 8 | 16 | 32)
        || !matches!(req.total_pixels, 131_072 | 262_144 | 524_288)
        || req.end_sec <= req.start_sec
    {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError(
                "video-analyze 参数非法（要求 ctx_size: 4096|8192, fps: 1, max_frames: 8|16|32, total_pixels: 131072|262144|524288）"
                    .to_string(),
            ),
        );
    }

    let validated_path = match runner.assert_allowed_media_path(&req.media_path) {
        Ok(p) => p,
        Err(err) => return error_response(&req_id, err),
    };

    if !runner
        .arbiter()
        .verify_lease_seq(&req.lease_id, &req.lease_seq)
        .await
    {
        return error_response(
            &req_id,
            WeMMErrorKind::EmbedOwnerConflict("lease_id 或 lease_seq 与当前 GPU 槽位持有者不匹配".to_string()),
        );
    }

    // Fail-closed：开流前确认常驻 wemm-video-server 已就绪，绝不返回 200 伪成功流
    if runner.resident_server_port(WeMMServerSlot::Video).await.is_none() {
        return error_response(
            &req_id,
            WeMMErrorKind::DeterministicFailure {
                code: "WEMM_SERVER_NOT_RUNNING".to_string(),
                message: "常驻 wemm-video-server 未运行，拒绝执行内容描述推理".to_string(),
            },
        );
    }

    let active_entry = match runner
        .register_active_request(
            req.request_id.clone(),
            req.workspace_id.clone(),
            WeMMServerSlot::Video,
        )
        .await
    {
        Ok(entry) => entry,
        Err(err) => return error_response(&req_id, err),
    };

    // prefill 前估算 token 数，超 ctx 自动 warn 并降帧（严禁静默截断）
    let duration_sec = (req.end_sec - req.start_sec).max(0.1);
    let (_est_tokens, effective_frames, _downgraded) = estimate_and_clamp_video_frames(
        duration_sec,
        req.fps,
        req.max_frames,
        req.total_pixels,
        req.ctx_size,
    );

    let cancel_token = active_entry.cancel_token.clone();
    let preempted_flag = active_entry.preempted.clone();
    let (tx, rx) = mpsc::channel::<Bytes>(32);

    let req_id_for_stream = req.request_id.clone();
    let runner_for_stream = runner.clone();
    let cancel_for_stream = cancel_token.clone();
    let stream_start = Instant::now();

    // 独立异步 3s 心跳任务（长 prefill 期间持续保活，不被看门狗误杀）
    let hb_tx = tx.clone();
    let hb_cancel = cancel_token.clone();
    let hb_lease_id = req.lease_id.clone();
    let hb_lease_seq = req.lease_seq.clone();
    let hb_interval = runner.heartbeat_interval();
    let hb_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = hb_cancel.cancelled() => break,
                _ = tokio::time::sleep(hb_interval) => {
                    let frame = json!({
                        "type": "heartbeat",
                        "phase": "prefill",
                        "lease_id": hb_lease_id,
                        "lease_seq": hb_lease_seq,
                        "monotonic_ms": stream_start.elapsed().as_millis() as u64,
                    });
                    if hb_tx.send(encode_ndjson_line(&frame)).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let runner_worker = runner.clone();
    tokio::spawn(async move {
        // 阶段 1：prefill 进度帧
        let prefill_frame = json!({
            "type": "progress",
            "phase": "prefill",
            "request_id": req.request_id,
            "lease_id": req.lease_id,
            "lease_seq": req.lease_seq,
            "frames": effective_frames,
            "monotonic_ms": stream_start.elapsed().as_millis() as u64,
        });
        if tx.send(encode_ndjson_line(&prefill_frame)).await.is_err() {
            cancel_token.cancel();
            hb_handle.abort();
            runner_worker.finish_active_request(&req.request_id).await;
            return;
        }

        if cancel_token.is_cancelled() {
            let term_type = if preempted_flag.load(Ordering::SeqCst) {
                "preempted"
            } else {
                "cancelled"
            };
            let term = json!({
                "type": term_type,
                "request_id": req.request_id,
                "lease_id": req.lease_id,
                "lease_seq": req.lease_seq,
            });
            let _ = tx.send(encode_ndjson_line(&term)).await;
            hb_handle.abort();
            runner_worker.finish_active_request(&req.request_id).await;
            return;
        }

        // 阶段 2：执行或转发至常驻 wemm-video-server（取消时绝不产出残缺 summary）
        // 注意：上游 wemm-video-server 当前为一次性 JSON 响应（非逐 token 流式推送），
        // 推理期间必须停留在 prefill 阶段并仅由 3s heartbeat 保活，绝不能在推理前提前发送
        // `phase: "token"`，否则客户端 30s token-only decode_stall 看门狗会在长视频切片
        // 推理超过 30 秒时误杀请求（heartbeat 帧按设计不重置 stallTimer）。
        let summary_res = run_or_forward_video_analyze(
            &runner_worker,
            &validated_path,
            &req,
            &cancel_token,
        )
        .await;

        if cancel_token.is_cancelled() {
            let term_type = if preempted_flag.load(Ordering::SeqCst) {
                "preempted"
            } else {
                "cancelled"
            };
            let term = json!({
                "type": term_type,
                "request_id": req.request_id,
                "lease_id": req.lease_id,
                "lease_seq": req.lease_seq,
            });
            let _ = tx.send(encode_ndjson_line(&term)).await;
            hb_handle.abort();
            runner_worker.finish_active_request(&req.request_id).await;
            return;
        }

        match summary_res {
            Ok(summary) => {
                // 阶段 3：上游完整响应返回后发送 token 完成进度帧，再立即发送 result 帧
                let token_frame = json!({
                    "type": "progress",
                    "phase": "token",
                    "request_id": req.request_id,
                    "lease_id": req.lease_id,
                    "lease_seq": req.lease_seq,
                    "monotonic_ms": stream_start.elapsed().as_millis() as u64,
                });
                if tx.send(encode_ndjson_line(&token_frame)).await.is_err() {
                    cancel_token.cancel();
                    hb_handle.abort();
                    runner_worker.finish_active_request(&req.request_id).await;
                    return;
                }

                let result_frame = json!({
                    "type": "result",
                    "request_id": req.request_id,
                    "lease_id": req.lease_id,
                    "lease_seq": req.lease_seq,
                    "summary": summary,
                    "latency_ms": stream_start.elapsed().as_millis() as u64,
                });
                let _ = tx.send(encode_ndjson_line(&result_frame)).await;
            }
            Err(err) => {
                let err_frame = json!({
                    "type": "error",
                    "request_id": req.request_id,
                    "lease_id": req.lease_id,
                    "lease_seq": req.lease_seq,
                    "http_status": err.http_status_u16(),
                    "error": {
                        "code": err.error_code(),
                        "message": err.message(),
                    }
                });
                let _ = tx.send(encode_ndjson_line(&err_frame)).await;
            }
        }

        hb_handle.abort();
        runner_worker.finish_active_request(&req.request_id).await;
    });

    ndjson_response(rx, cancel_for_stream, runner_for_stream, req_id_for_stream)
}

/// `POST /api/wemm/cancel/{request_id}`
/// 显式协作取消双保险：未知 id -> 404；已结束 id -> 200 { cancelled: false }；活跃 id -> 200 { cancelled: true }
async fn post_wemm_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    body: Option<Json<WemmCancelRequest>>,
) -> Response {
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &request_id) {
        return resp;
    }

    let reason = body
        .and_then(|Json(b)| b.reason)
        .unwrap_or_else(|| "client_cancel".to_string());

    info!(
        "[WeMMRoutes] 收到显式取消请求 (request_id={}, reason={})",
        request_id, reason
    );

    match runner.cancel_request(&request_id, &reason).await {
        CancelOutcome::Cancelled => (
            StatusCode::OK,
            Json(json!({
                "request_id": request_id,
                "cancelled": true,
            })),
        )
            .into_response(),
        CancelOutcome::AlreadyFinished => (
            StatusCode::OK,
            Json(json!({
                "request_id": request_id,
                "cancelled": false,
            })),
        )
            .into_response(),
        CancelOutcome::NotFound => error_response(
            &request_id,
            WeMMErrorKind::NotFound(format!("未找到活跃或历史 request_id: {}", request_id)),
        ),
    }
}

/// `POST /api/wemm/focus/acquire`
/// 申请指定 Wave（默认 0 = Stage 2）的 GPU 焦点独占租约，返回 `(lease_id, lease_seq)`
async fn post_wemm_focus_acquire(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WemmFocusAcquireRequest>,
) -> Response {
    let fallback_id = req
        .request_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("focus_acquire");
    let req_id = extract_request_id(&headers, fallback_id);
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    if req.workspace_id.trim().is_empty() {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError("workspace_id 不能为空".to_string()),
        );
    }
    if req.wave_idx > 1 {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError(format!(
                "wave_idx 非法（仅允许 0 或 1，收到 {}）",
                req.wave_idx
            )),
        );
    }

    let _focus_guard = runner.focus_lifecycle_lock().lock().await;

    let (target_slot, other_slot) = if req.wave_idx == 0 {
        (WeMMServerSlot::Embed, WeMMServerSlot::Video)
    } else {
        (WeMMServerSlot::Video, WeMMServerSlot::Embed)
    };

    // 若 Named Model Broker 持有独占租约（例如方案 A 下的实时字幕让路/Hy-MT3 独占槽位），
    // 直接拒绝 WeMM 抢占显存，防止在字幕播放期间拉起 WeMM Embed/Video 导致显存争用或 OOM
    if runner.arbiter().model_broker().has_active_lease().await {
        let holder = runner
            .arbiter()
            .model_broker()
            .active_holder()
            .await
            .unwrap_or_else(|| "active_model_lease".to_string());
        tracing::warn!(
            req_id = %req_id,
            workspace_id = %req.workspace_id,
            holder = %holder,
            "[WeMM] focus/acquire 被 Named Model Broker 独占租约拦截，拒绝拉起 WeMM 槽位"
        );
        return error_response(
            &req_id,
            WeMMRunner::map_lease_error(crate::hardware::FocusLeaseError::EngineBusy {
                reason: crate::hardware::EngineBusyReason::LlmActive,
                holding_workspace_id: None,
                message: format!(
                    "ERR_ENGINE_BUSY: active model broker lease (holder={}), refusing WeMM acquire",
                    holder
                ),
            }),
        );
    }

    // 仅当当前不是其他工作区的活跃/热驻留租约（Free 或同工作区/无归属 IdleLease）时，
    // 在 start_wave 预算检查前先停掉通用推理服务（llama-server.exe 等）以及对侧 WeMM 槽位，
    // 避免通用模型与 WeMM 双常驻顶满显存或导致误报 VramBusy
    let can_pre_evict_other = !runner.arbiter().has_active_leases()
        && !runner.arbiter().model_broker().has_active_lease().await
        && !runner.arbiter().is_audio_active()
        && match runner.arbiter().focus_state().await {
            FocusLeaseState::Free => true,
            FocusLeaseState::IdleLease {
                workspace_id: holder,
                ..
            } => holder.is_none() || holder.as_deref() == Some(req.workspace_id.as_str()),
            _ => false,
        };
    if can_pre_evict_other && state.coordinator.guard.status().await == crate::engine::ProcessStatus::Running {
        tracing::info!(
            req_id = %req_id,
            workspace_id = %req.workspace_id,
            "[WeMM] focus/acquire 预驱逐运行中的通用引擎服务（llama-server）以释放 GPU 显存"
        );
        match state.coordinator.stop_service().await {
            Ok(()) => {
                // 合法驱逐空闲通用 LLM 后打标，确保下一次恢复豁免 30s 防乒乓冷却
                runner.arbiter().model_broker().mark_evicted_by_wemm().await;
            }
            Err(err) => {
                let err_str = err.to_string();
                if err_str.contains("ERR_ENGINE_BUSY") {
                    tracing::warn!(
                        req_id = %req_id,
                        error = %err_str,
                        "[WeMM] focus/acquire 预停止被活跃模型租约拦截，拒绝驱逐并返回 ERR_ENGINE_BUSY"
                    );
                    return error_response(
                        &req_id,
                        WeMMRunner::map_lease_error(crate::hardware::FocusLeaseError::EngineBusy {
                            reason: crate::hardware::EngineBusyReason::LlmActive,
                            holding_workspace_id: None,
                            message: err_str,
                        }),
                    );
                }
                tracing::warn!(
                    req_id = %req_id,
                    error = %err_str,
                    "[WeMM] focus/acquire 预停止通用引擎服务失败（非租约冲突，继续尝试）"
                );
            }
        }
    }
    let mut pre_evicted_pids = if can_pre_evict_other
        && runner.resident_server_port(other_slot).await.is_some()
    {
        let pids = runner
            .stop_resident_server_process(other_slot, Duration::from_secs(5))
            .await;
        if !pids.is_empty() {
            if let Err(err) = runner
                .arbiter()
                .await_reclaim_or_quarantine(
                    pids.clone(),
                    runner.profile().swap_barrier_ms,
                    "focus_acquire_pre_evict_other",
                )
                .await
            {
                return error_response(&req_id, WeMMRunner::map_lease_error(err));
            }
        }
        pids
    } else {
        Vec::new()
    };

    let grant = match runner
        .controller()
        .start_wave(WEMM_JOB_KIND, req.wave_idx, Some(req.workspace_id.clone()))
        .await
    {
        Ok(grant) => grant,
        Err(err) => return error_response(&req_id, WeMMRunner::map_lease_error(err)),
    };

    // 若 start_wave 后对侧槽位仍有残留实例（例如前面因状态判断未预驱逐），兜底停服并保留 PID 供回滚使用
    if runner.resident_server_port(other_slot).await.is_some() {
        let post_other_pids = runner
            .stop_resident_server_process(other_slot, Duration::from_secs(5))
            .await;
        pre_evicted_pids.extend(post_other_pids);
    }

    let models_dir = {
        let cfg = state.coordinator.config.lock().await;
        cfg.models_dir.clone()
    };

    if let Err(spawn_err) = runner
        .ensure_resident_server_running_with_options(
            target_slot,
            &models_dir,
            &state.coordinator.install_bin_dirs,
            target_slot == WeMMServerSlot::Video && req.visual_only,
        )
        .await
    {
        // 拉起常驻推理进程失败时先停服双槽位并收集 PIDs（合并对侧已驱逐 PID 并去重），再回滚焦点租约至 Free，避免残留 GPU 进程或僵尸租约
        let _ = runner.arbiter().begin_revoke("focus_acquire_spawn_failed").await;
        let (mut evicted_pids, video_pids) = tokio::join!(
            runner.stop_resident_server(WeMMServerSlot::Embed, Duration::from_secs(5)),
            runner.stop_resident_server(WeMMServerSlot::Video, Duration::from_secs(5)),
        );
        evicted_pids.extend(video_pids);
        evicted_pids.extend(pre_evicted_pids);
        evicted_pids.sort_unstable();
        evicted_pids.dedup();
        let _ = runner
            .arbiter()
            .await_reclaim_or_quarantine(
                evicted_pids,
                runner.profile().swap_barrier_ms,
                "focus_acquire_spawn_failed",
            )
            .await;
        return error_response(&req_id, spawn_err);
    }

    // 冷加载模型耗时可能较长，就绪后立即刷新一次租约心跳时间戳避免超过 TTL
    let _ = runner
        .arbiter()
        .heartbeat_focus_lease(&grant.lease_id, &grant.lease_seq)
        .await;

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "request_id": req_id,
            "lease_id": grant.lease_id,
            "lease_seq": grant.lease_seq,
            "wave_idx": req.wave_idx,
            "workspace_id": grant.workspace_id,
        })),
    )
        .into_response()
}

/// `POST /api/wemm/focus/swap`
/// Wave 换入屏障：停服上一槽位常驻进程，经物理显存回收实证后签发下一 Wave 的新 `(lease_id, lease_seq)`
async fn post_wemm_focus_swap(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WemmFocusSwapRequest>,
) -> Response {
    let fallback_id = req
        .request_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("focus_swap");
    let req_id = extract_request_id(&headers, fallback_id);
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    if req.workspace_id.trim().is_empty() {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError("workspace_id 不能为空".to_string()),
        );
    }
    if req.to_wave_idx > 1 {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError(format!(
                "to_wave_idx 非法（仅允许 0 或 1，收到 {}）",
                req.to_wave_idx
            )),
        );
    }
    if req.lease_id.trim().is_empty() || req.lease_seq.boot_id.trim().is_empty() {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError("lease_id 与 lease_seq.bootId 不能为空".to_string()),
        );
    }

    // 在焦点生命周期串行锁内校验当前租约归属与纪元栅栏，并原子执行停服 + swap_wave，杜绝 TOCTOU
    let _focus_guard = runner.focus_lifecycle_lock().lock().await;
    if !runner
        .arbiter()
        .verify_lease_seq(&req.lease_id, &req.lease_seq)
        .await
    {
        return error_response(
            &req_id,
            WeMMErrorKind::EmbedOwnerConflict(
                "lease_id 或 lease_seq 与当前 GPU 槽位持有者不匹配，拒绝 swap".to_string(),
            ),
        );
    }

    let prev_slot = if req.to_wave_idx == 1 {
        WeMMServerSlot::Embed
    } else {
        WeMMServerSlot::Video
    };
    let evicted_pids = runner
        .stop_resident_server(prev_slot, Duration::from_secs(5))
        .await;

    let grant = match runner
        .controller()
        .swap_wave(
            WEMM_JOB_KIND,
            req.to_wave_idx,
            Some(req.workspace_id.clone()),
            evicted_pids,
        )
        .await
    {
        Ok(grant) => grant,
        Err(err) => return error_response(&req_id, WeMMRunner::map_lease_error(err)),
    };

    let target_slot = if req.to_wave_idx == 0 {
        WeMMServerSlot::Embed
    } else {
        WeMMServerSlot::Video
    };
    let models_dir = {
        let cfg = state.coordinator.config.lock().await;
        cfg.models_dir.clone()
    };

    if let Err(spawn_err) = runner
        .ensure_resident_server_running_with_options(
            target_slot,
            &models_dir,
            &state.coordinator.install_bin_dirs,
            target_slot == WeMMServerSlot::Video && req.visual_only,
        )
        .await
    {
        let _ = runner.arbiter().begin_revoke("focus_swap_spawn_failed").await;
        let (mut evicted_pids, video_pids) = tokio::join!(
            runner.stop_resident_server(WeMMServerSlot::Embed, Duration::from_secs(5)),
            runner.stop_resident_server(WeMMServerSlot::Video, Duration::from_secs(5)),
        );
        evicted_pids.extend(video_pids);
        let _ = runner
            .arbiter()
            .await_reclaim_or_quarantine(
                evicted_pids,
                runner.profile().swap_barrier_ms,
                "focus_swap_spawn_failed",
            )
            .await;
        return error_response(&req_id, spawn_err);
    }

    // 冷加载模型耗时可能较长，就绪后立即刷新一次租约心跳时间戳避免超过 TTL
    let _ = runner
        .arbiter()
        .heartbeat_focus_lease(&grant.lease_id, &grant.lease_seq)
        .await;

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "request_id": req_id,
            "lease_id": grant.lease_id,
            "lease_seq": grant.lease_seq,
            "wave_idx": req.to_wave_idx,
            "workspace_id": grant.workspace_id,
        })),
    )
        .into_response()
}

/// `POST /api/wemm/focus/heartbeat`
/// 续约当前活跃 GPU 焦点租约
async fn post_wemm_focus_heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WemmFocusHeartbeatRequest>,
) -> Response {
    let fallback_id = req
        .request_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("focus_heartbeat");
    let req_id = extract_request_id(&headers, fallback_id);
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    if req.lease_id.trim().is_empty() || req.lease_seq.boot_id.trim().is_empty() {
        return error_response(
            &req_id,
            WeMMErrorKind::SchemaError("lease_id 与 lease_seq.bootId 不能为空".to_string()),
        );
    }

    match runner
        .arbiter()
        .heartbeat_focus_lease(&req.lease_id, &req.lease_seq)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "request_id": req_id,
            })),
        )
            .into_response(),
        Err(err) => error_response(&req_id, WeMMRunner::map_lease_error(err)),
    }
}

/// `POST /api/wemm/focus/release`
/// 卸载/维护前停服双 WeMM 常驻子进程并回收 GPU 焦点租约（需有效 `X-Firefly-Engine-Token`）。
/// - 空体（0 字节）：保留卸载/维护态无条件释放；
/// - 非空体：严格反序列化 `WemmFocusReleaseRequest` 并要求成对携带有效 `(lease_id, lease_seq)`，
///   畸形或缺失字段一律返回 400（绝不退化为无条件强拆）；不匹配当前持有者时幂等跳过。
async fn post_wemm_focus_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let parsed_req: Option<WemmFocusReleaseRequest> = if body_bytes.is_empty() {
        None
    } else {
        match serde_json::from_slice::<WemmFocusReleaseRequest>(&body_bytes) {
            Ok(req) => Some(req),
            Err(err) => {
                let req_id = extract_request_id(&headers, "focus_release");
                let runner = state.coordinator.wemm_runner.clone();
                if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
                    return resp;
                }
                return error_response(
                    &req_id,
                    WeMMErrorKind::SchemaError(format!("focus/release 请求体非法: {}", err)),
                );
            }
        }
    };

    let fallback_id = parsed_req
        .as_ref()
        .and_then(|b| b.request_id.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("focus_release");
    let req_id = extract_request_id(&headers, fallback_id);
    let runner = state.coordinator.wemm_runner.clone();
    if let Err(resp) = verify_request_auth(&runner, &headers, &req_id) {
        return resp;
    }

    let fenced_lease: Option<(String, LeaseSeq)> = if let Some(rel) = parsed_req {
        match (rel.lease_id, rel.lease_seq) {
            (Some(lid), Some(lseq))
                if !lid.trim().is_empty() && !lseq.boot_id.trim().is_empty() =>
            {
                Some((lid, lseq))
            }
            _ => {
                return error_response(
                    &req_id,
                    WeMMErrorKind::SchemaError(
                        "非空 focus/release 请求体必须成对提供有效的 lease_id 与 lease_seq.bootId"
                            .to_string(),
                    ),
                );
            }
        }
    } else {
        None
    };

    let _focus_guard = runner.focus_lifecycle_lock().lock().await;

    if let Some((ref lid, ref lseq)) = fenced_lease {
        if !runner.arbiter().verify_lease_seq(lid, lseq).await {
            return (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "skipped": true,
                    "reason": "stale_lease",
                })),
            )
                .into_response();
        }
    }

    let _ = runner.arbiter().begin_revoke("focus_release").await;

    let (mut pids, video_pids) = tokio::join!(
        runner.stop_resident_server(WeMMServerSlot::Embed, Duration::from_secs(5)),
        runner.stop_resident_server(WeMMServerSlot::Video, Duration::from_secs(5)),
    );
    pids.extend(video_pids);

    let barrier_ms = runner.profile().swap_barrier_ms;
    match runner
        .arbiter()
        .await_reclaim_or_quarantine(pids, barrier_ms, "uninstall_focus_release")
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "focusState": "free",
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": err.to_string(),
            })),
        )
            .into_response(),
    }
}

// ─────────────────────── 常驻 Server 转发与确定性失败分类 ───────────────────────

/// 复用本地 Keep-Alive 连接池，避免每次 chunk / 查询 / 视频分析请求新建短连接并堆积大量 TIME_WAIT
fn shared_wemm_http_client() -> Result<&'static reqwest::Client, WeMMErrorKind> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .map_err(|e| classify_deterministic_failure(&e.to_string()))?;
    Ok(CLIENT.get_or_init(|| built))
}

/// 调用常驻 `wemm-embed-server` 编码文本查询；常驻服务未运行时严格 Fail-Closed，严禁静默返回全零向量
async fn compute_or_forward_text_embedding(
    runner: &WeMMRunner,
    text: &str,
    cancel: &CancelToken,
) -> Result<Vec<f32>, WeMMErrorKind> {
    if cancel.is_cancelled() {
        return Err(WeMMErrorKind::Cancelled("请求已取消".to_string()));
    }

    let Some(port) = runner.resident_server_port(WeMMServerSlot::Embed).await else {
        return Err(WeMMErrorKind::DeterministicFailure {
            code: "WEMM_SERVER_NOT_RUNNING".to_string(),
            message: "常驻 wemm-embed-server 未运行，无法编码查询文本".to_string(),
        });
    };

    let client = shared_wemm_http_client()?;

    let url = format!("http://127.0.0.1:{}/embedding", port);
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(WeMMErrorKind::Cancelled("请求已取消".to_string())),
        r = client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .json(&json!({ "content": text, "dim": WEMM_EMBEDDING_DIM }))
            .send() => r,
    }
    .map_err(|e| classify_deterministic_failure(&format!("ProcessStatus::Failed: {}", e)))?;

    if !resp.status().is_success() {
        return Err(classify_deterministic_failure(&format!(
            "ProcessStatus::Failed: upstream status {}",
            resp.status()
        )));
    }

    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| classify_deterministic_failure(&e.to_string()))?;
    if let Some(arr) = val.get("embedding").and_then(|v| v.as_array()) {
        let vec: Vec<f32> = arr
            .iter()
            .take(WEMM_EMBEDDING_DIM)
            .filter_map(|n| n.as_f64().map(|f| f as f32))
            .collect();
        if vec.len() == WEMM_EMBEDDING_DIM {
            if !vec.iter().all(|v| v.is_finite()) || !vec.iter().any(|&v| v != 0.0) {
                return Err(WeMMErrorKind::DeterministicFailure {
                    code: "WEMM_INVALID_EMBEDDING".to_string(),
                    message: "upstream 文本嵌入向量非法（全零或含 NaN/Inf）".to_string(),
                });
            }
            return Ok(vec);
        }
    }
    Err(classify_deterministic_failure("upstream embedding 维度不符合 512"))
}

async fn compute_or_forward_chunk_embedding(
    runner: &WeMMRunner,
    media_path: &std::path::Path,
    chunk_idx: usize,
    start_sec: f64,
    end_sec: f64,
    cancel: &CancelToken,
) -> Result<Vec<f32>, WeMMErrorKind> {
    if cancel.is_cancelled() {
        return Err(WeMMErrorKind::Cancelled("请求已取消".to_string()));
    }

    let Some(port) = runner.resident_server_port(WeMMServerSlot::Embed).await else {
        return Err(WeMMErrorKind::DeterministicFailure {
            code: "WEMM_SERVER_NOT_RUNNING".to_string(),
            message: "常驻 wemm-embed-server 未运行，无法编码媒体分片".to_string(),
        });
    };

    let client = shared_wemm_http_client()?;

    let url = format!("http://127.0.0.1:{}/embed-chunk", port);
    let payload = json!({
        "media_path": media_path.to_string_lossy(),
        "chunk_idx": chunk_idx,
        "start_sec": start_sec,
        "end_sec": end_sec,
        "output_dim": WEMM_EMBEDDING_DIM,
    });
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(WeMMErrorKind::Cancelled("请求已取消".to_string())),
        r = client
            .post(&url)
            .timeout(Duration::from_secs(120))
            .json(&payload)
            .send() => r,
    }
    .map_err(|e| classify_deterministic_failure(&format!("ProcessStatus::Failed: {}", e)))?;

    if !resp.status().is_success() {
        let status_code = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(classify_deterministic_failure(&format!(
            "ProcessStatus::Failed (status={}): {}",
            status_code, text
        )));
    }

    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| classify_deterministic_failure(&e.to_string()))?;
    if let Some(arr) = val.get("vector").and_then(|v| v.as_array()) {
        let vec: Vec<f32> = arr
            .iter()
            .take(WEMM_EMBEDDING_DIM)
            .filter_map(|n| n.as_f64().map(|f| f as f32))
            .collect();
        if vec.len() == WEMM_EMBEDDING_DIM {
            if !vec.iter().all(|v| v.is_finite()) || !vec.iter().any(|&v| v != 0.0) {
                return Err(WeMMErrorKind::DeterministicFailure {
                    code: "WEMM_INVALID_EMBEDDING".to_string(),
                    message: "upstream 媒体分片嵌入向量非法（全零或含 NaN/Inf）".to_string(),
                });
            }
            return Ok(vec);
        }
    }
    Err(classify_deterministic_failure("chunk embedding 维度不符合 512"))
}

async fn run_or_forward_video_analyze(
    runner: &WeMMRunner,
    media_path: &std::path::Path,
    req: &WemmVideoAnalyzeRequest,
    cancel: &CancelToken,
) -> Result<Stage3Summary, WeMMErrorKind> {
    if cancel.is_cancelled() {
        return Err(WeMMErrorKind::Cancelled("请求已取消".to_string()));
    }

    let Some(port) = runner.resident_server_port(WeMMServerSlot::Video).await else {
        return Err(WeMMErrorKind::DeterministicFailure {
            code: "WEMM_SERVER_NOT_RUNNING".to_string(),
            message: "常驻 wemm-video-server 未运行，无法执行视频内容描述".to_string(),
        });
    };

    let client = shared_wemm_http_client()?;

    let url = format!("http://127.0.0.1:{}/video-analyze", port);
    let trimmed_asr = req
        .asr_transcript
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let effective_max_new_tokens = req
        .max_new_tokens
        .unwrap_or_else(|| (req.ctx_size / 4).clamp(512, 1024))
        .clamp(128, (req.ctx_size / 2).max(512));
    let mut payload = json!({
        "media_path": media_path.to_string_lossy(),
        "start_sec": req.start_sec,
        "end_sec": req.end_sec,
        "ctx_size": req.ctx_size,
        "fps": req.fps,
        "max_frames": req.max_frames,
        "total_pixels": req.total_pixels,
        "max_new_tokens": effective_max_new_tokens,
        "thinking": false,
        "visual_only": req.visual_only,
    });
    if let Some(prompt) = req
        .user_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload["user_prompt"] = json!(prompt);
    }
    if let Some(asr) = trimmed_asr {
        payload["asr_transcript"] = json!(asr);
    }
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(WeMMErrorKind::Cancelled("请求已取消".to_string())),
        r = client
            .post(&url)
            .timeout(Duration::from_secs(300))
            .json(&payload)
            .send() => r,
    }
    .map_err(|e| classify_deterministic_failure(&format!("ProcessStatus::Failed: {}", e)))?;

    if !resp.status().is_success() {
        let status_code = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(classify_deterministic_failure(&format!(
            "ProcessStatus::Failed (status={}): {}",
            status_code, text
        )));
    }

    let mut summary: Stage3Summary = resp
        .json()
        .await
        .map_err(|e| classify_deterministic_failure(&e.to_string()))?;
    repair_stage3_summary_segments(&mut summary);
    if summary.segments.is_empty()
        || !summary
            .segments
            .iter()
            .any(|s| !s.summary.trim().is_empty())
    {
        return Err(WeMMErrorKind::DeterministicFailure {
            code: "WEMM_EMPTY_SUMMARY".to_string(),
            message: "upstream 视频分析返回空摘要，拒绝产出无效 Stage3Summary".to_string(),
        });
    }
    if req.visual_only {
        if let Some(asr) = trimmed_asr {
            if let Some(first_seg) = summary.segments.first_mut() {
                if first_seg.speech_text.trim().is_empty() {
                    first_seg.speech_text = asr.to_string();
                }
            }
            summary.has_effective_audio = true;
        }
    }
    Ok(summary)
}

/// 从被 `max_new_tokens` 截断的半成品 JSON 文本中容错提取指定字符串字段（支持转义与末尾未闭合引号）
fn extract_json_string_field_lenient(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\"", key);
    let mut search_from = 0usize;
    let value_start = loop {
        let rel = raw[search_from..].find(&needle)?;
        let after_key = search_from + rel + needle.len();
        let rest = &raw[after_key..];
        let trimmed = rest.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let after_colon_trimmed = after_colon.trim_start();
            if let Some(after_quote) = after_colon_trimmed.strip_prefix('"') {
                let offset = raw.len() - after_quote.len();
                break offset;
            }
        }
        search_from = after_key;
    };

    let bytes = raw.as_bytes();
    let mut i = value_start;
    let mut out = String::new();
    while i < bytes.len() {
        let ch = raw[i..].chars().next()?;
        if ch == '"' {
            let trimmed = out.trim().to_string();
            return if trimmed.is_empty() { None } else { Some(trimmed) };
        }
        if ch == '\\' {
            i += 1;
            let Some(next) = raw[i..].chars().next() else {
                break;
            };
            match next {
                '"' | '\\' | '/' => {
                    out.push(next);
                    i += next.len_utf8();
                }
                'n' => {
                    out.push('\n');
                    i += 1;
                }
                'r' => {
                    out.push('\r');
                    i += 1;
                }
                't' => {
                    out.push('\t');
                    i += 1;
                }
                'u' => {
                    i += 1;
                    if i + 4 <= raw.len() {
                        if let Ok(code) = u32::from_str_radix(&raw[i..i + 4], 16) {
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                        i += 4;
                    } else {
                        break;
                    }
                }
                other => {
                    out.push(other);
                    i += other.len_utf8();
                }
            }
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn extract_json_string_array_field_lenient(raw: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{}\"", key);
    let Some(pos) = raw.find(&needle) else {
        return Vec::new();
    };
    let rest = raw[pos + needle.len()..].trim_start();
    let Some(after_colon) = rest.strip_prefix(':') else {
        return Vec::new();
    };
    let Some(after_bracket) = after_colon.trim_start().strip_prefix('[') else {
        return Vec::new();
    };
    let body = match after_bracket.find(']') {
        Some(end) => &after_bracket[..end],
        None => after_bracket,
    };
    let mut out = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut item = String::new();
        while let Some(ic) = chars.next() {
            if ic == '"' {
                break;
            }
            if ic == '\\' {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => item.push('\n'),
                        'r' => item.push('\r'),
                        't' => item.push('\t'),
                        other => item.push(other),
                    }
                }
            } else {
                item.push(ic);
            }
        }
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 容错修复被 `max_new_tokens` 截断或包裹 Markdown 代码块的 Stage 3 分段摘要
fn repair_stage3_summary_segments(summary: &mut Stage3Summary) {
    for seg in &mut summary.segments {
        let raw = seg.summary.trim();
        if !raw.starts_with('{') && !raw.starts_with("```") {
            continue;
        }
        let mut cleaned = raw;
        if let Some(stripped) = cleaned.strip_prefix("```") {
            cleaned = stripped
                .trim_start_matches(|c: char| c.is_ascii_alphabetic())
                .trim_start();
            if let Some(no_end) = cleaned.strip_suffix("```") {
                cleaned = no_end.trim();
            }
        }
        let Some(brace_start) = cleaned.find('{') else {
            continue;
        };
        let candidate = &cleaned[brace_start..];
        let parsed_obj: Option<serde_json::Map<String, serde_json::Value>> =
            candidate.rfind('}').and_then(|end| {
                serde_json::from_str::<serde_json::Value>(&candidate[..=end])
                    .ok()
                    .and_then(|v| v.as_object().cloned())
            });

        let pick_str = |camel: &str, snake: &str| -> Option<String> {
            if let Some(ref obj) = parsed_obj {
                if let Some(s) = obj
                    .get(camel)
                    .or_else(|| obj.get(snake))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
            extract_json_string_field_lenient(candidate, camel)
                .or_else(|| extract_json_string_field_lenient(candidate, snake))
        };

        let pick_arr = |camel: &str, snake: &str| -> Vec<String> {
            if let Some(ref obj) = parsed_obj {
                if let Some(arr) = obj
                    .get(camel)
                    .or_else(|| obj.get(snake))
                    .and_then(|v| v.as_array())
                {
                    let vals: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::trim))
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .collect();
                    if !vals.is_empty() {
                        return vals;
                    }
                }
            }
            let a = extract_json_string_array_field_lenient(candidate, camel);
            if !a.is_empty() {
                a
            } else {
                extract_json_string_array_field_lenient(candidate, snake)
            }
        };

        let Some(recovered_summary) = pick_str("summary", "summary") else {
            continue;
        };
        let recovered_speech = if seg.speech_text.trim().is_empty() {
            pick_str("speechText", "speech_text")
        } else {
            None
        };
        let recovered_bgm = if seg.bgm_description.trim().is_empty() {
            pick_str("bgmDescription", "bgm_description")
        } else {
            None
        };
        let recovered_cam = if seg.camera_movement.is_empty() {
            pick_arr("cameraMovement", "camera_movement")
        } else {
            Vec::new()
        };
        let recovered_tags = if seg.mood_tags.is_empty() {
            pick_arr("moodTags", "mood_tags")
        } else {
            Vec::new()
        };
        let recovered_kw = if seg.spoken_keywords.is_empty() {
            pick_arr("spokenKeywords", "spoken_keywords")
        } else {
            Vec::new()
        };

        seg.summary = recovered_summary;
        if let Some(speech) = recovered_speech {
            seg.speech_text = speech;
            summary.has_effective_audio = true;
        }
        if let Some(bgm) = recovered_bgm {
            seg.bgm_description = bgm;
        }
        if !recovered_cam.is_empty() {
            seg.camera_movement = recovered_cam;
        }
        if !recovered_tags.is_empty() {
            seg.mood_tags = recovered_tags;
        }
        if !recovered_kw.is_empty() {
            seg.spoken_keywords = recovered_kw;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EngineConfig;
    use crate::engine::EngineCoordinator;
    use crate::hardware::{
        compute_discrete_net_vram, now_unix_ms, DriverComplianceService, HardwareDetector,
        ManagedProcessHandle, ManagedProcessSpec, MemoryBudgetSnapshot, MemoryPressureCallback,
        MemoryPressureLevel, PlatformProbe, ProbeConfidence, ProbeSource, ProbeSubscription,
        ResumeCallback, VramArbiter, VramReclaimProof,
    };
    use crate::server::proxy::ProxyState;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use tokio::sync::Mutex;
    use tower::ServiceExt;

    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct StaticTestProbe;

    impl PlatformProbe for StaticTestProbe {
        fn platform_name(&self) -> &'static str {
            "windows"
        }

        fn is_supported(&self) -> bool {
            true
        }

        fn sample_budget(&self) -> MemoryBudgetSnapshot {
            let budget = 12 * 1024 * 1024 * 1024u64;
            let usage = 1 * 1024 * 1024 * 1024u64;
            let (wm, net) = compute_discrete_net_vram(budget, usage);
            MemoryBudgetSnapshot {
                platform: "windows".to_string(),
                probe_supported: true,
                source: ProbeSource::Dxgi,
                confidence: ProbeConfidence::High,
                is_unified_memory: false,
                budget_bytes: budget,
                current_usage_bytes: usage,
                safety_watermark_bytes: wm,
                net_vram_bytes: net,
                net_vram_mb: net / (1024 * 1024),
                physical_vram_mb: budget / (1024 * 1024),
                free_ram_mb: 16384,
                pressure: MemoryPressureLevel::Normal,
                sampled_at_ms: now_unix_ms(),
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

        fn spawn_managed(
            &self,
            _spec: &ManagedProcessSpec,
        ) -> anyhow::Result<Box<dyn ManagedProcessHandle>> {
            Err(anyhow::anyhow!("unused"))
        }

        fn on_resume(&self, _cb: ResumeCallback) -> anyhow::Result<ProbeSubscription> {
            Ok(ProbeSubscription::noop())
        }

        fn on_memory_pressure(
            &self,
            _cb: MemoryPressureCallback,
        ) -> anyhow::Result<ProbeSubscription> {
            Ok(ProbeSubscription::noop())
        }
    }

    fn build_test_app() -> (Router, Arc<WeMMRunner>) {
        let arbiter = VramArbiter::new_with_probe(Some(Arc::new(StaticTestProbe)));
        let runner = WeMMRunner::with_heartbeat_interval_ms(
            WeMMRunner::new_with_token(
                arbiter.clone(),
                TEST_TOKEN.to_string(),
                crate::engine::wemm_runner::WeMMVramProfile::default(),
            ),
            20,
        );

        let hardware = Arc::new(HardwareDetector::new(Vec::new()));
        let compliance = DriverComplianceService::new();
        let proxy_state = ProxyState::new();
        let mut coordinator = Arc::try_unwrap(EngineCoordinator::new_with_log_dir(
            hardware,
            compliance,
            Vec::new(),
            Arc::new(Mutex::new(EngineConfig::default())),
            proxy_state,
            None,
        ))
        .unwrap_or_else(|_| panic!("fresh coordinator must be unique"));
        coordinator.arbiter = arbiter;
        coordinator.wemm_runner = runner.clone();

        let state = AppState {
            coordinator: Arc::new(coordinator),
            download_tasks: Arc::new(Mutex::new(HashMap::new())),
            active_child_pids: Arc::new(Mutex::new(HashMap::new())),
            model_downloader_path: Arc::new(PathBuf::from("llama-model-download")),
            model_meta_dirs: Arc::new(Vec::new()),
            app_handle: None,
            ui_intent: Arc::new(Mutex::new(None)),
            models_dir_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            engine_extract_lock: Arc::new(tokio::sync::Mutex::new(())),
            custom_models_rev: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            model_scan_coordinator: Arc::new(crate::server::api::ModelScanCoordinator::new()),
        };

        let app = wemm_routes().with_state(state);
        (app, runner)
    }

    /// 启动本地测试用 mock WeMM 常驻 HTTP 服务，验证真实 HTTP 转发链路而非全零降级
    async fn spawn_mock_wemm_http_server() -> (u16, tokio::task::JoinHandle<()>) {
        let mock_router = Router::new()
            .route(
                "/embedding",
                axum::routing::post(|| async {
                    let mut v = vec![0.0f32; WEMM_EMBEDDING_DIM];
                    v[0] = 0.75;
                    v[1] = 0.25;
                    Json(json!({ "embedding": v }))
                }),
            )
            .route(
                "/embed-chunk",
                axum::routing::post(|| async {
                    let mut v = vec![0.0f32; WEMM_EMBEDDING_DIM];
                    v[0] = 0.5;
                    v[2] = 0.5;
                    Json(json!({ "vector": v }))
                }),
            )
            .route(
                "/video-analyze",
                axum::routing::post(|Json(body): Json<serde_json::Value>| async move {
                    let start = body["start_sec"].as_f64().unwrap_or(0.0);
                    let end = body["end_sec"].as_f64().unwrap_or(4.0);
                    Json(json!({
                        "schemaVersion": 1,
                        "modelVer": "wemm-video-2b-q4_k_m",
                        "qualityPreset": "standard",
                        "hasEffectiveAudio": true,
                        "segments": [{
                            "startSec": start,
                            "endSec": end,
                            "summary": "雨夜街头慢镜头",
                            "cameraMovement": ["slow_pan"],
                            "moodTags": ["calm"],
                            "bgmDescription": "轻柔钢琴",
                            "speechText": "",
                            "spokenKeywords": [],
                            "anchorTimeSec": start
                        }]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_router).await;
        });
        (port, handle)
    }

    #[tokio::test]
    async fn auth_token_enforced_on_profile_and_routes() {
        let (app, _runner) = build_test_app();

        // 缺少令牌 -> 401 ERR_UNAUTHORIZED
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/wemm/profile")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], "ERR_UNAUTHORIZED");

        // 合法 32B 令牌 -> 200 返回权威快照
        let resp_ok = app
            .oneshot(
                Request::builder()
                    .uri("/api/wemm/profile")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);
        let bytes_ok = resp_ok.into_body().collect().await.unwrap().to_bytes();
        let v_ok: serde_json::Value = serde_json::from_slice(&bytes_ok).unwrap();
        assert_eq!(v_ok["probeSupported"], true);
        assert_eq!(v_ok["source"], "dxgi");
        assert_eq!(v_ok["confidence"], "high");
    }

    #[tokio::test]
    async fn embed_media_segment_respects_start_chunk_idx_and_streams_ndjson() {
        let (app, runner) = build_test_app();
        let (mock_port, _mock_task) = spawn_mock_wemm_http_server().await;
        runner
            .attach_mock_resident_server_for_test(WeMMServerSlot::Embed, mock_port)
            .await;
        let grant = runner
            .controller()
            .start_wave(WEMM_JOB_KIND, 0, Some("ws_1".to_string()))
            .await
            .unwrap();

        // 60s 视频分成 3 片 (0, 1, 2)，传入 start_chunk_idx = 2 -> 只编码 chunk 2
        let demo_path = std::env::temp_dir().join("ws_1").join("demo.mp4");
        let payload = json!({
            "request_id": "req_resume_1",
            "lease_id": grant.lease_id,
            "lease_seq": grant.lease_seq,
            "workspace_id": "ws_1",
            "mode": "media_segment",
            "media_path": demo_path.to_string_lossy(),
            "seg_index": 0,
            "start_sec": 0.0,
            "end_sec": 60.0,
            "start_chunk_idx": 2,
            "output_dim": 512
        });

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body_bytes.to_vec()).unwrap();
        let frames: Vec<serde_json::Value> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        let chunk_frames: Vec<&serde_json::Value> =
            frames.iter().filter(|f| f["type"] == "chunk").collect();
        assert_eq!(chunk_frames.len(), 1);
        assert_eq!(chunk_frames[0]["chunk_idx"], 2);
        assert_eq!(chunk_frames[0]["dim"], 512);

        let done = frames.iter().find(|f| f["type"] == "done").unwrap();
        assert_eq!(done["chunk_count"], 3);
        assert_eq!(done["emitted_chunk_count"], 1);
    }

    #[tokio::test]
    async fn embed_query_text_only_succeeds_during_idle_lease() {
        let (app, runner) = build_test_app();
        let body_str = json!({
            "request_id": "req_q_free",
            "workspace_id": "ws_1",
            "mode": "query_text",
            "text": "雨声配慢镜头",
            "output_dim": 512
        })
        .to_string();

        // Free 态拒绝 query_text（返回 409 ERR_ENGINE_BUSY，交由上层 0ms 回退 [4] 路）
        let resp_free = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_str))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_free.status(), StatusCode::CONFLICT);

        // 进入 IdleLease(wemm-embed-server) 后成功复用 GpuQuery
        let (mock_port, _mock_task) = spawn_mock_wemm_http_server().await;
        runner
            .attach_mock_resident_server_for_test(WeMMServerSlot::Embed, mock_port)
            .await;
        let grant = runner
            .controller()
            .start_wave(WEMM_JOB_KIND, 0, Some("ws_1".to_string()))
            .await
            .unwrap();
        runner
            .controller()
            .enter_idle_lease(&grant.lease_id, WEMM_EMBED_SERVER_NAME.to_string())
            .await
            .unwrap();

        let body_ok = json!({
            "request_id": "req_q_idle",
            "workspace_id": "ws_1",
            "mode": "query_text",
            "text": "雨声配慢镜头",
            "output_dim": 512
        })
        .to_string();

        let resp_idle = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_ok))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_idle.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn query_text_borrows_active_stage2_embed_wave_and_rejects_stage3_video_wave() {
        let (app, runner) = build_test_app();
        let (mock_port, _mock_task) = spawn_mock_wemm_http_server().await;
        runner
            .attach_mock_resident_server_for_test(WeMMServerSlot::Embed, mock_port)
            .await;

        // 1. Stage 2 (wave_idx = 0) Held 状态：query_text 可高优热借用且保持 Held(wave_idx=0) 租约不变
        let grant_w0 = runner
            .controller()
            .start_wave(WEMM_JOB_KIND, 0, Some("ws_1".to_string()))
            .await
            .unwrap();

        let body_s2 = json!({
            "request_id": "req_q_borrow_s2",
            "workspace_id": "ws_1",
            "mode": "query_text",
            "text": "海浪与钢琴",
            "output_dim": 512
        })
        .to_string();

        let resp_s2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_s2))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_s2.status(), StatusCode::OK);

        // 校验租约仍保持原 Held(wave_idx=0, lease_id=grant_w0.lease_id)
        match runner.arbiter().focus_state().await {
            FocusLeaseState::Held {
                kind: crate::hardware::FocusLeaseKind::GpuWave { wave_idx, .. },
                lease_id,
                ..
            } => {
                assert_eq!(wave_idx, 0);
                assert_eq!(lease_id, grant_w0.lease_id);
            }
            other => panic!("期望保持 Held(wave_idx=0)，实际为 {:?}", other),
        }

        // 2. 切入 Stage 3 (wave_idx = 1) 后，query_text 仍必须返回 409 CONFLICT（不抢占 Stage 3）
        let _grant_w1 = runner
            .controller()
            .swap_wave(WEMM_JOB_KIND, 1, Some("ws_1".to_string()), vec![])
            .await
            .unwrap();
        let body_s3 = json!({
            "request_id": "req_q_reject_s3",
            "workspace_id": "ws_1",
            "mode": "query_text",
            "text": "海浪与钢琴",
            "output_dim": 512
        })
        .to_string();
        let resp_s3 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_s3))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_s3.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn video_analyze_emits_prefill_token_and_result_frames() {
        let (app, runner) = build_test_app();
        let (mock_port, _mock_task) = spawn_mock_wemm_http_server().await;
        runner
            .attach_mock_resident_server_for_test(WeMMServerSlot::Video, mock_port)
            .await;
        let grant = runner
            .controller()
            .start_wave(WEMM_JOB_KIND, 1, Some("ws_1".to_string()))
            .await
            .unwrap();

        let clip_path = std::env::temp_dir().join("ws_1").join("clip.mp4");
        let payload = json!({
            "request_id": "req_v_1",
            "lease_id": grant.lease_id,
            "lease_seq": grant.lease_seq,
            "workspace_id": "ws_1",
            "media_path": clip_path.to_string_lossy(),
            "seg_index": 0,
            "start_sec": 0.0,
            "end_sec": 30.0,
            "ctx_size": 4096,
            "fps": 1,
            "max_frames": 16,
            "total_pixels": 262144
        });

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/video-analyze")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body_bytes.to_vec()).unwrap();
        let frames: Vec<serde_json::Value> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        assert!(frames.iter().any(|f| f["phase"] == "prefill"));
        assert!(frames.iter().any(|f| f["phase"] == "token"));
        assert!(frames.iter().any(|f| f["type"] == "result"));
    }

    #[tokio::test]
    async fn cancel_endpoint_handles_unknown_active_finished_and_cancelling_gate() {
        let (app, runner) = build_test_app();

        // 1. 未知 request_id -> 404 ERR_NOT_FOUND
        let r404 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/cancel/unknown_req")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r404.status(), StatusCode::NOT_FOUND);

        // 2. 活跃请求取消 -> 200 { cancelled: true } 且进入 single-flight Cancelling 拒绝新 P2/GpuQuery
        let _active = runner
            .register_active_request(
                "req_active_1".to_string(),
                "ws_1".to_string(),
                WeMMServerSlot::Embed,
            )
            .await
            .unwrap();

        let r_cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/cancel/req_active_1")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reason":"user_pause"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cancel.status(), StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_slice(&r_cancel.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(v["cancelled"], true);
        assert!(runner.is_cancelling());

        // Cancelling 态下拒绝新请求（409 ERR_ENGINE_BUSY）
        let rejected = runner
            .register_active_request(
                "req_p2_blocked".to_string(),
                "ws_1".to_string(),
                WeMMServerSlot::Embed,
            )
            .await
            .unwrap_err();
        assert_eq!(rejected.http_status_u16(), 409);
        assert_eq!(rejected.error_code(), "ERR_ENGINE_BUSY");

        // 3. 完成后幂等取消 -> 200 { cancelled: false }
        runner.finish_active_request("req_active_1").await;
        let r_idem = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/cancel/req_active_1")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_idem.status(), StatusCode::OK);
        let v2: serde_json::Value =
            serde_json::from_slice(&r_idem.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(v2["cancelled"], false);
    }

    #[tokio::test]
    async fn focus_release_requires_auth_and_returns_free_when_idle() {
        let (app, _runner) = build_test_app();

        // 无令牌返回 401
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/release")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // 带令牌释放焦点返回 200 { ok: true, focusState: "free" }
        let r_ok = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/release")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&r_ok.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["focusState"], "free");
    }

    #[tokio::test]
    async fn focus_acquire_heartbeat_swap_and_release_http_roundtrip() {
        let (app, runner) = build_test_app();
        let (mock_port, _mock_task) = spawn_mock_wemm_http_server().await;
        runner
            .attach_mock_resident_server_for_test(WeMMServerSlot::Embed, mock_port)
            .await;
        let tmp_dir = std::env::temp_dir();
        let media_path = tmp_dir.join("wemm_http_roundtrip.mp4");

        // 1. POST /api/wemm/focus/acquire (Wave 0 = Stage 2)
        let r_acq = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/acquire")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspace_id": "ws_http_1", "wave_idx": 0 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_acq.status(), StatusCode::OK);
        let acq: serde_json::Value =
            serde_json::from_slice(&r_acq.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(acq["ok"], true);
        let lease_id = acq["lease_id"].as_str().unwrap().to_string();
        let lease_seq = acq["lease_seq"].clone();
        assert!(lease_seq["bootId"].is_string());
        assert!(lease_seq["seq"].is_u64());

        // 2. POST /api/wemm/focus/heartbeat
        let r_hb = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/heartbeat")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "lease_id": lease_id, "lease_seq": lease_seq }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_hb.status(), StatusCode::OK);

        // 3. POST /api/wemm/embed (media_segment) with HTTP-acquired lease
        let r_emb = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "request_id": "req_http_s2",
                            "lease_id": lease_id,
                            "lease_seq": lease_seq,
                            "workspace_id": "ws_http_1",
                            "mode": "media_segment",
                            "media_path": media_path.to_string_lossy(),
                            "seg_index": 0,
                            "start_sec": 0.0,
                            "end_sec": 4.0,
                            "start_chunk_idx": 0,
                            "output_dim": 512,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_emb.status(), StatusCode::OK);
        let emb_text =
            String::from_utf8(r_emb.into_body().collect().await.unwrap().to_bytes().to_vec())
                .unwrap();
        assert!(emb_text.contains("\"type\":\"chunk\""));
        assert!(emb_text.contains("\"type\":\"done\""));

        // 4. POST /api/wemm/focus/swap (Wave 0 -> Wave 1)
        // 先验证错误 lease_id 会被 409 拦截而不破坏活跃租约
        let r_swap_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/swap")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspace_id": "ws_http_1",
                            "lease_id": "stale_lease",
                            "lease_seq": lease_seq,
                            "to_wave_idx": 1
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_swap_bad.status(), StatusCode::CONFLICT);

        // 切换至 Wave 1 前挂载 mock Video 常驻服务（Wave 0 acquire 期间严禁双模型驻留）
        runner
            .attach_mock_resident_server_for_test(WeMMServerSlot::Video, mock_port)
            .await;

        let r_swap = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/swap")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspace_id": "ws_http_1",
                            "lease_id": lease_id,
                            "lease_seq": lease_seq,
                            "to_wave_idx": 1
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_swap.status(), StatusCode::OK);
        let swap: serde_json::Value =
            serde_json::from_slice(&r_swap.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let lease_id_w1 = swap["lease_id"].as_str().unwrap().to_string();
        let lease_seq_w1 = swap["lease_seq"].clone();

        // 5. POST /api/wemm/video-analyze with swapped Wave 1 lease
        let r_va = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/video-analyze")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "request_id": "req_http_s3",
                            "lease_id": lease_id_w1,
                            "lease_seq": lease_seq_w1,
                            "workspace_id": "ws_http_1",
                            "media_path": media_path.to_string_lossy(),
                            "seg_index": 0,
                            "start_sec": 0.0,
                            "end_sec": 4.0,
                            "ctx_size": 4096,
                            "fps": 1,
                            "max_frames": 16,
                            "total_pixels": 262144,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_va.status(), StatusCode::OK);
        let va_text =
            String::from_utf8(r_va.into_body().collect().await.unwrap().to_bytes().to_vec())
                .unwrap();
        assert!(va_text.contains("\"type\":\"result\""));

        // 6. POST /api/wemm/focus/release 边界验证：畸形体返回 400、旧租约幂等跳过、匹配租约正常释放
        let r_rel_malformed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/release")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from("{bad json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rel_malformed.status(), StatusCode::BAD_REQUEST);

        let r_rel_partial = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/release")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "lease_id": lease_id_w1 }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rel_partial.status(), StatusCode::BAD_REQUEST);

        let r_rel_stale = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/release")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "lease_id": lease_id, "lease_seq": lease_seq }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rel_stale.status(), StatusCode::OK);
        let stale_body: serde_json::Value = serde_json::from_slice(
            &r_rel_stale.into_body().collect().await.unwrap().to_bytes(),
        )
        .unwrap();
        assert_eq!(stale_body["skipped"], true);

        let r_rel = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/release")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "lease_id": lease_id_w1, "lease_seq": lease_seq_w1 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rel.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn focus_acquire_and_infer_fail_closed_without_resident_server() {
        let (app, runner) = build_test_app();
        let media_path = std::env::temp_dir().join("wemm_fail_closed.mp4");

        // 1. 无常驻可执行文件时 focus/acquire 必须返回 500 且自动回滚焦点租约至 Free
        let r_acq = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/acquire")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspace_id": "ws_fail_1", "wave_idx": 0 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_acq.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let acq_body: serde_json::Value = serde_json::from_slice(
            &r_acq.into_body().collect().await.unwrap().to_bytes(),
        )
        .unwrap();
        assert_eq!(acq_body["error"]["code"], "WEMM_RUNTIME_NOT_READY");

        // 2. 即使绕过 acquire 手动持有 Wave 0 租约，未启动常驻 embed 服务时 /embed 仍必须 500 Fail-Closed
        let grant_w0 = runner
            .controller()
            .start_wave(WEMM_JOB_KIND, 0, Some("ws_fail_1".to_string()))
            .await
            .unwrap();
        let r_emb = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "request_id": "req_fail_s2",
                            "lease_id": grant_w0.lease_id,
                            "lease_seq": grant_w0.lease_seq,
                            "workspace_id": "ws_fail_1",
                            "mode": "media_segment",
                            "media_path": media_path.to_string_lossy(),
                            "seg_index": 0,
                            "start_sec": 0.0,
                            "end_sec": 4.0,
                            "output_dim": 512
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_emb.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let emb_body: serde_json::Value = serde_json::from_slice(
            &r_emb.into_body().collect().await.unwrap().to_bytes(),
        )
        .unwrap();
        assert_eq!(emb_body["error"]["code"], "WEMM_SERVER_NOT_RUNNING");

        // 3. IdleLease 下 query_text 缺少常驻 embed 服务也必须 500 Fail-Closed（严禁返回全零向量）
        runner
            .controller()
            .enter_idle_lease(&grant_w0.lease_id, WEMM_EMBED_SERVER_NAME.to_string())
            .await
            .unwrap();
        let r_q = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/embed")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "request_id": "req_fail_q",
                            "workspace_id": "ws_fail_1",
                            "mode": "query_text",
                            "text": "海浪声",
                            "output_dim": 512
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_q.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let q_body: serde_json::Value =
            serde_json::from_slice(&r_q.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(q_body["error"]["code"], "WEMM_SERVER_NOT_RUNNING");

        // 4. Wave 1 缺少常驻 video 服务时 /video-analyze 必须 500 Fail-Closed（严禁返回空摘要）
        let grant_w1 = runner
            .controller()
            .swap_wave(WEMM_JOB_KIND, 1, Some("ws_fail_1".to_string()), Vec::new())
            .await
            .unwrap();
        let r_va = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/video-analyze")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "request_id": "req_fail_s3",
                            "lease_id": grant_w1.lease_id,
                            "lease_seq": grant_w1.lease_seq,
                            "workspace_id": "ws_fail_1",
                            "media_path": media_path.to_string_lossy(),
                            "seg_index": 0,
                            "start_sec": 0.0,
                            "end_sec": 4.0,
                            "ctx_size": 4096,
                            "fps": 1,
                            "max_frames": 16,
                            "total_pixels": 262144
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_va.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let va_body: serde_json::Value =
            serde_json::from_slice(&r_va.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(va_body["error"]["code"], "WEMM_SERVER_NOT_RUNNING");
    }

    #[test]
    fn repair_stage3_summary_recovers_truncated_json_in_summary_field() {
        let mut summary = Stage3Summary {
            schema_version: 1,
            model_ver: "wemm-video-2b-q4_k_m".to_string(),
            quality_preset: "standard".to_string(),
            has_effective_audio: false,
            segments: vec![Stage3SummarySegment {
                start_sec: 0.0,
                end_sec: 413.0,
                summary: r#"{"summary":"一位女性演奏小提琴的特写，随后切换至乐队演奏场景。", "camera_movement": ["特写", "切换"], "mood_tags": ["轻松", "戏谑"], "bgm_description": "背景音乐为管弦乐", "speech_text": "潜规则解读，注意以下每句话均只代表个人观点...几番的操作蚂蚁"#.to_string(),
                camera_movement: vec![],
                mood_tags: vec![],
                bgm_description: String::new(),
                speech_text: String::new(),
                spoken_keywords: vec![],
                anchor_time_sec: 0.0,
            }],
        };

        repair_stage3_summary_segments(&mut summary);
        let seg = &summary.segments[0];
        assert_eq!(seg.summary, "一位女性演奏小提琴的特写，随后切换至乐队演奏场景。");
        assert_eq!(seg.camera_movement, vec!["特写", "切换"]);
        assert_eq!(seg.mood_tags, vec!["轻松", "戏谑"]);
        assert_eq!(seg.bgm_description, "背景音乐为管弦乐");
        assert!(seg.speech_text.contains("潜规则解读"));
        assert!(summary.has_effective_audio);
    }

    #[tokio::test]
    async fn focus_acquire_rejected_with_engine_busy_when_model_broker_has_active_lease() {
        use crate::engine::param_builder::LaunchProfile;
        use crate::hardware::model_broker::{
            AcquireModelSlotRequest, LanguageWorkerBackend, ModelSlotPriority, RestoreBaseline,
        };

        struct DummyBrokerBackend;
        impl LanguageWorkerBackend for DummyBrokerBackend {
            async fn current_running_baseline(&self) -> Option<RestoreBaseline> {
                None
            }
            async fn default_general_baseline(&self) -> Option<RestoreBaseline> {
                None
            }
            fn in_flight_request_count(&self) -> usize {
                0
            }
            async fn drain_in_flight_requests(&self, _timeout: std::time::Duration) {}
            async fn stop_language_worker(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn start_and_verify_language_worker(
                &self,
                target_model: &str,
                _profile: &LaunchProfile,
                _is_temporary: bool,
            ) -> Result<String, String> {
                Ok(target_model.to_string())
            }
            async fn notify_status_changed(&self) {}
        }

        let arbiter = VramArbiter::new_with_probe(Some(Arc::new(StaticTestProbe)));
        let runner = WeMMRunner::with_heartbeat_interval_ms(
            WeMMRunner::new_with_token(
                arbiter.clone(),
                TEST_TOKEN.to_string(),
                crate::engine::wemm_runner::WeMMVramProfile::default(),
            ),
            20,
        );
        let hardware = Arc::new(HardwareDetector::new(Vec::new()));
        let compliance = DriverComplianceService::new();
        let proxy_state = ProxyState::new();
        let mut coordinator = Arc::try_unwrap(EngineCoordinator::new_with_log_dir(
            hardware,
            compliance,
            Vec::new(),
            Arc::new(Mutex::new(EngineConfig::default())),
            proxy_state,
            None,
        ))
        .unwrap_or_else(|_| panic!("fresh coordinator must be unique"));
        coordinator.arbiter = arbiter;
        coordinator.wemm_runner = runner;
        let coordinator = Arc::new(coordinator);

        // 先通过 model_broker 持有前台独占租约（模拟实时字幕方案 A）
        coordinator
            .arbiter
            .model_broker()
            .acquire_model_slot(
                AcquireModelSlotRequest {
                    target_model: "__subtitle_yield__".to_string(),
                    holder: "subtitle_p0".to_string(),
                    launch_profile: LaunchProfile::default(),
                    priority: ModelSlotPriority::Foreground,
                    is_temporary: true,
                    lease_ttl_secs: Some(60),
                    allow_nested_override: false,
                    suspend_only: true,
                    allow_coexist: false,
                },
                &DummyBrokerBackend,
            )
            .await
            .expect("应成功获取 model_broker 租约");

        let state = AppState {
            coordinator,
            download_tasks: Arc::new(Mutex::new(HashMap::new())),
            active_child_pids: Arc::new(Mutex::new(HashMap::new())),
            model_downloader_path: Arc::new(PathBuf::from("llama-model-download")),
            model_meta_dirs: Arc::new(Vec::new()),
            app_handle: None,
            ui_intent: Arc::new(Mutex::new(None)),
            models_dir_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            engine_extract_lock: Arc::new(tokio::sync::Mutex::new(())),
            custom_models_rev: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            model_scan_coordinator: Arc::new(crate::server::api::ModelScanCoordinator::new()),
        };
        let app = wemm_routes().with_state(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/wemm/focus/acquire")
                    .header(ENGINE_TOKEN_HEADER, TEST_TOKEN)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspace_id": "ws_busy", "wave_idx": 0 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["error"]["code"], "ERR_ENGINE_BUSY");
    }
}
