//! P0-1 与 AC-6b 门禁实测验证套件（Spec §2.3 / §4.1 / Ticket 02）
//!
//! 覆盖验证项：
//! 1. `/props` 核验：`n_ctx == 8192`、`repeat_penalty == 1.05`、`total_slots == 1`（`--parallel 1`）；
//! 2. AC-6b 客户端主动断连后 `/slots` 排空验证：流式请求断连后 `<= 1s` 内全部槽位归闲（`is_processing == false`）；
//! 3. 400 条多语种字幕（`en/ja/ko/fr/de/es/ru/zh`）`temperature=0, seed=42` 仅 user-turn 回归，格式错误率必须为 0；
//! 4. 实机 `#[ignore]` 门禁测试 `p0_1_live_llama_server_gate`：在提供 `LLAMA_SERVER_BIN`、`HY_MT3_GGUF_PATH`、
//!    `HY_MT3_CHAT_TEMPLATE_PATH` 的宿主机上拉起真实 `llama-server` 完整跑通全部 P0-1 门禁。

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// P0-1 期望字幕翻译配置常量
pub const P0_EXPECTED_N_CTX: u32 = 8192;
pub const P0_EXPECTED_REPEAT_PENALTY: f32 = 1.05;
pub const P0_EXPECTED_PARALLEL_SLOTS: usize = 1;
pub const AC6B_MAX_SLOT_DRAIN_MS: u64 = 1_000;

/// `/props` 核验结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlamaPropsAudit {
    pub n_ctx: u32,
    pub repeat_penalty: f32,
    pub total_slots: usize,
}

/// AC-6b 断连 `/slots` 排空实测结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotDrainAudit {
    pub drained_within_budget: bool,
    pub elapsed_ms: u64,
    pub polls: usize,
}

/// 400 条多语种回归结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionAudit {
    pub total_cues: usize,
    pub format_errors: usize,
    pub format_error_rate: f64,
    pub sample_errors: Vec<String>,
}

/// 核验 `llama-server` `/props` 返回的上下文窗口、重复惩罚与并发槽位数
pub async fn verify_llama_server_props(
    client: &reqwest::Client,
    base_url: &str,
    expected_n_ctx: u32,
    expected_repeat_penalty: f32,
    expected_slots: usize,
) -> Result<LlamaPropsAudit, String> {
    let url = format!("{}/props", base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("请求 /props 失败: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("/props 返回非 200 状态: {}", resp.status()));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 /props JSON 失败: {}", e))?;

    let n_ctx = body
        .pointer("/default_generation_settings/n_ctx")
        .or_else(|| body.get("n_ctx"))
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "缺少 n_ctx 字段".to_string())? as u32;

    let repeat_penalty = body
        .pointer("/default_generation_settings/params/repeat_penalty")
        .or_else(|| body.pointer("/default_generation_settings/repeat_penalty"))
        .or_else(|| body.get("repeat_penalty"))
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "缺少 repeat_penalty 字段".to_string())? as f32;

    let total_slots = body
        .get("total_slots")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as usize;

    if n_ctx != expected_n_ctx {
        return Err(format!(
            "/props n_ctx 不匹配: 期望 {}，实际 {}",
            expected_n_ctx, n_ctx
        ));
    }
    if (repeat_penalty - expected_repeat_penalty).abs() > 0.005 {
        return Err(format!(
            "/props repeat_penalty 不匹配: 期望 {:.2}，实际 {:.4}",
            expected_repeat_penalty, repeat_penalty
        ));
    }
    if total_slots != expected_slots {
        return Err(format!(
            "/props total_slots 不匹配: 期望 {}，实际 {}",
            expected_slots, total_slots
        ));
    }

    Ok(LlamaPropsAudit {
        n_ctx,
        repeat_penalty,
        total_slots,
    })
}

/// AC-6b：发起流式 `/v1/chat/completions` 请求后客户端主动断连，轮询 `/slots` 验证在 `max_drain` 内排空归闲
pub async fn verify_ac6b_client_disconnect_slot_drain(
    client: &reqwest::Client,
    base_url: &str,
    model_name: &str,
    max_drain: Duration,
) -> Result<SlotDrainAudit, String> {
    let base = base_url.trim_end_matches('/');
    let chat_url = format!("{}/v1/chat/completions", base);
    let slots_url = format!("{}/slots", base);

    let payload = serde_json::json!({
        "model": model_name,
        "stream": true,
        "temperature": 0.0,
        "seed": 42,
        "max_tokens": 512,
        "messages": [
            {
                "role": "user",
                "content": "Translate the following subtitle into Simplified Chinese:\nThe quick brown fox jumps over the lazy dog repeatedly across many scenes."
            }
        ]
    });

    let mut stream_resp = client
        .post(&chat_url)
        .json(&payload)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("发起流式请求失败: {}", e))?;

    if !stream_resp.status().is_success() {
        return Err(format!("流式请求返回非 200 状态: {}", stream_resp.status()));
    }

    // 读取首个 SSE chunk 以确认服务端已进入槽位推理态
    let _first_chunk = tokio::time::timeout(Duration::from_secs(5), stream_resp.chunk())
        .await
        .map_err(|_| "等待首个 SSE chunk 超时".to_string())?
        .map_err(|e| format!("读取首个 SSE chunk 失败: {}", e))?;

    // 主动断开客户端连接，开始计时验证 `/slots` 排空
    let disconnect_at = Instant::now();
    drop(stream_resp);

    let mut polls = 0usize;
    loop {
        polls += 1;
        let slots_resp = client
            .get(&slots_url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .map_err(|e| format!("轮询 /slots 失败: {}", e))?;

        let slots_json: serde_json::Value = slots_resp
            .json()
            .await
            .map_err(|e| format!("解析 /slots JSON 失败: {}", e))?;

        let any_processing = slots_json
            .as_array()
            .map(|arr| {
                arr.iter().any(|slot| {
                    slot.get("is_processing")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

        let elapsed = disconnect_at.elapsed();
        if !any_processing {
            return Ok(SlotDrainAudit {
                drained_within_budget: elapsed <= max_drain,
                elapsed_ms: elapsed.as_millis() as u64,
                polls,
            });
        }

        if elapsed > max_drain {
            return Ok(SlotDrainAudit {
                drained_within_budget: false,
                elapsed_ms: elapsed.as_millis() as u64,
                polls,
            });
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 生成 400 条覆盖 8 语种的确定性字幕回归样本（`en/ja/ko/fr/de/es/ru/zh`）
pub fn build_400_multilingual_subtitle_cues() -> Vec<(&'static str, String)> {
    const TEMPLATES: [(&str, &str); 8] = [
        ("en", "Please check track #{idx}: \"Don't touch the 42% voltage switch!\""),
        ("ja", "第{idx}話：雨の渋谷駅で19:30に待ち合わせしましょう。"),
        ("ko", "{idx}번 장면: 서울 지하철 2호선에서 환승해 주세요."),
        ("fr", "Scène {idx} : « L'été à Paris coûte environ 15,50 € ! »"),
        ("de", "Szene {idx}: Überprüfen Sie bitte die Straße Nr. 18 (Ausgang B)."),
        ("es", "Escena {idx}: ¿Dónde está la estación central? ¡Rápido!"),
        ("ru", "Сцена {idx}: Поезд прибывает на платформу 3 через 5 минут."),
        ("zh", "第{idx}句：请把实时双语字幕切换到简洁模式（不换行）。"),
    ];

    (0..400)
        .map(|i| {
            let (lang, tpl) = TEMPLATES[i % TEMPLATES.len()];
            (lang, tpl.replace("{idx}", &(i + 1).to_string()))
        })
        .collect()
}

/// 校验单条翻译输出是否满足字幕格式约束（非空、无模板/思维链标签泄漏、无多余空行）
pub fn validate_subtitle_translation_output(output: &str) -> Result<(), String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Err("输出为空".to_string());
    }
    const FORBIDDEN_MARKERS: [&str; 6] = [
        "<think>",
        "</think>",
        "<|im_start|>",
        "<|im_end|>",
        "<|eot_id|>",
        "<|begin_of_text|>",
    ];
    for marker in FORBIDDEN_MARKERS {
        if trimmed.contains(marker) {
            return Err(format!("输出包含非法模板或思维链标签: {}", marker));
        }
    }
    if trimmed.lines().count() > 2 {
        return Err(format!(
            "单条字幕输出行数异常（{} 行 > 2）",
            trimmed.lines().count()
        ));
    }
    Ok(())
}

/// 运行 400 条多语种字幕回归（严格仅 user-turn，`temperature=0.0, seed=42`）
pub async fn run_400_cue_multilingual_regression(
    client: &reqwest::Client,
    base_url: &str,
    model_name: &str,
) -> Result<RegressionAudit, String> {
    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));
    let cues = build_400_multilingual_subtitle_cues();
    let total_cues = cues.len();
    let mut format_errors = 0usize;
    let mut sample_errors = Vec::new();

    for (idx, (lang, text)) in cues.into_iter().enumerate() {
        let payload = serde_json::json!({
            "model": model_name,
            "temperature": 0.0,
            "seed": 42,
            "max_tokens": 128,
            "messages": [
                {
                    "role": "user",
                    "content": format!("Translate the following [{}] subtitle into Simplified Chinese without extra explanation:\n{}", lang, text)
                }
            ]
        });

        let resp = client
            .post(&url)
            .json(&payload)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("第 {} 条请求失败: {}", idx + 1, e))?;

        if !resp.status().is_success() {
            format_errors += 1;
            if sample_errors.len() < 5 {
                sample_errors.push(format!("#{} HTTP {}", idx + 1, resp.status()));
            }
            continue;
        }

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("第 {} 条 JSON 解析失败: {}", idx + 1, e))?;

        let content = json
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if let Err(reason) = validate_subtitle_translation_output(content) {
            format_errors += 1;
            if sample_errors.len() < 5 {
                sample_errors.push(format!("#{} ({}): {}", idx + 1, lang, reason));
            }
        }
    }

    Ok(RegressionAudit {
        total_cues,
        format_errors,
        format_error_rate: format_errors as f64 / total_cues as f64,
        sample_errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        extract::State,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    struct MockLlamaState {
        slot_processing: Arc<AtomicBool>,
        n_ctx: u32,
        repeat_penalty: f32,
        total_slots: usize,
    }

    async fn mock_props(State(st): State<Arc<MockLlamaState>>) -> Json<serde_json::Value> {
        Json(serde_json::json!({
            "total_slots": st.total_slots,
            "default_generation_settings": {
                "n_ctx": st.n_ctx,
                "params": {
                    "repeat_penalty": st.repeat_penalty
                }
            }
        }))
    }

    async fn mock_slots(State(st): State<Arc<MockLlamaState>>) -> Json<serde_json::Value> {
        Json(serde_json::json!([
            {
                "id": 0,
                "is_processing": st.slot_processing.load(Ordering::SeqCst)
            }
        ]))
    }

    async fn mock_chat_completions(
        State(st): State<Arc<MockLlamaState>>,
        Json(body): Json<serde_json::Value>,
    ) -> Result<axum::response::Response, StatusCode> {
        // 校验仅 user-turn 且 temperature=0, seed=42
        let msgs = body
            .get("messages")
            .and_then(|v| v.as_array())
            .ok_or(StatusCode::BAD_REQUEST)?;
        if msgs.len() != 1 || msgs[0].get("role").and_then(|v| v.as_str()) != Some("user") {
            return Err(StatusCode::BAD_REQUEST);
        }
        let temp = body.get("temperature").and_then(|v| v.as_f64()).unwrap_or(-1.0);
        let seed = body.get("seed").and_then(|v| v.as_i64()).unwrap_or(-1);
        if temp.abs() > 1e-6 || seed != 42 {
            return Err(StatusCode::BAD_REQUEST);
        }

        let is_stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
        if is_stream {
            st.slot_processing.store(true, Ordering::SeqCst);
            let slot_flag = st.slot_processing.clone();
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(4);

            tokio::spawn(async move {
                struct SlotReleaseGuard(Arc<AtomicBool>);
                impl Drop for SlotReleaseGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                let _guard = SlotReleaseGuard(slot_flag);
                let _ = tx
                    .send(Ok(bytes::Bytes::from_static(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe6\xb5\x8b\xe8\xaf\x95\"}}]}\n\n",
                    )))
                    .await;
                // 持续流式推送，直到客户端断连触发 channel 关闭，立即释放槽位
                for _ in 0..200 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    if tx
                        .send(Ok(bytes::Bytes::from_static(
                            b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe7\xbb\xad\"}}]}\n\n",
                        )))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });

            let stream = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let resp = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap();
            return Ok(resp);
        }

        let content = msgs[0]
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let last_line = content.lines().last().unwrap_or("ok");
        let resp_json = serde_json::json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": format!("译文：{}", last_line)
                    }
                }
            ]
        });
        Ok(axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(resp_json.to_string()))
            .unwrap())
    }

    async fn spawn_mock_llama(n_ctx: u32, repeat_penalty: f32, total_slots: usize) -> String {
        let state = Arc::new(MockLlamaState {
            slot_processing: Arc::new(AtomicBool::new(false)),
            n_ctx,
            repeat_penalty,
            total_slots,
        });
        let app = Router::new()
            .route("/props", get(mock_props))
            .route("/slots", get(mock_slots))
            .route("/v1/chat/completions", post(mock_chat_completions))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn test_p0_1_props_verification_accepts_8192_and_1_05_and_rejects_drift() {
        let client = reqwest::Client::new();
        let ok_url = spawn_mock_llama(8192, 1.05, 1).await;
        let audit = verify_llama_server_props(&client, &ok_url, 8192, 1.05, 1)
            .await
            .expect("符合 P0-1 的 /props 应通过");
        assert_eq!(audit.n_ctx, 8192);
        assert!((audit.repeat_penalty - 1.05).abs() < 1e-4);
        assert_eq!(audit.total_slots, 1);

        let bad_url = spawn_mock_llama(4096, 1.10, 2).await;
        let err = verify_llama_server_props(&client, &bad_url, 8192, 1.05, 1)
            .await
            .unwrap_err();
        assert!(err.contains("n_ctx"));
    }

    #[tokio::test]
    async fn test_ac6b_client_disconnect_drains_llama_slot_within_1s() {
        let client = reqwest::Client::new();
        let base_url = spawn_mock_llama(8192, 1.05, 1).await;
        let audit = verify_ac6b_client_disconnect_slot_drain(
            &client,
            &base_url,
            "Hy-MT3-1.8B-Q4_K_M.gguf",
            Duration::from_millis(AC6B_MAX_SLOT_DRAIN_MS),
        )
        .await
        .expect("AC-6b /slots 排空实测应成功执行");
        assert!(
            audit.drained_within_budget,
            "客户端断连后槽位未在 1s 内排空: {}ms",
            audit.elapsed_ms
        );
    }

    #[tokio::test]
    async fn test_p0_1_400_cue_multilingual_regression_zero_format_errors() {
        let client = reqwest::Client::new();
        let base_url = spawn_mock_llama(8192, 1.05, 1).await;
        let audit = run_400_cue_multilingual_regression(
            &client,
            &base_url,
            "Hy-MT3-1.8B-Q4_K_M.gguf",
        )
        .await
        .expect("400 条多语种回归应成功执行");
        assert_eq!(audit.total_cues, 400);
        assert_eq!(audit.format_errors, 0);
        assert_eq!(audit.format_error_rate, 0.0);
    }

    /// 实机 P0-1 门禁测试：在具备真实 `llama-server` 与 `Hy-MT3-1.8B-GGUF` 的宿主机上运行：
    /// `LLAMA_SERVER_BIN=... HY_MT3_GGUF_PATH=... HY_MT3_CHAT_TEMPLATE_PATH=... cargo test p0_1_live_llama_server_gate -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "需要宿主机提供 LLAMA_SERVER_BIN / HY_MT3_GGUF_PATH / HY_MT3_CHAT_TEMPLATE_PATH 实机运行"]
    async fn p0_1_live_llama_server_gate() {
        let bin = std::env::var("LLAMA_SERVER_BIN").expect("缺少环境变量 LLAMA_SERVER_BIN");
        let gguf = std::env::var("HY_MT3_GGUF_PATH").expect("缺少环境变量 HY_MT3_GGUF_PATH");
        let tpl = std::env::var("HY_MT3_CHAT_TEMPLATE_PATH")
            .expect("缺少环境变量 HY_MT3_CHAT_TEMPLATE_PATH");

        // 1. 记录 llama-server --version
        let ver_out = std::process::Command::new(&bin)
            .arg("--version")
            .output()
            .expect("执行 llama-server --version 失败");
        let ver_str = String::from_utf8_lossy(&ver_out.stdout);
        println!("[P0-1] llama-server --version: {}", ver_str.trim());

        // 2. 校验 GGUF 元数据
        let meta = crate::engine::gguf_parser::GgufMetadata::parse_file(std::path::Path::new(&gguf))
            .expect("解析 GGUF 元数据失败");
        println!("[P0-1] GGUF train_ctx: {}", meta.train_ctx);

        // 3. 以显式 LaunchProfile::subtitle_hymt3 启动真实 llama-server
        let port = crate::config::find_available_port(18900).await;
        let profile = crate::engine::param_builder::LaunchProfile::subtitle_hymt3(tpl, None, vec![]);
        crate::engine::param_builder::verify_launch_profile_aux_files(&profile)
            .expect("附属模板文件校验失败");

        let params = crate::engine::param_builder::EngineParams {
            gpu_layers: -1,
            batch_size: 512,
            ubatch_size: 256,
            ctx_size: 4096,
            threads: 4,
            flash_attention: true,
            is_cpu_mode: false,
            offload_ratio: 1.0,
            cache_type_k: "f16".to_string(),
            cache_type_v: "f16".to_string(),
            effective_enable_draft: false,
            effective_enable_vision: false,
            budget_ctx: 8192,
            max_train_ctx: meta.train_ctx,
            usable_memory_gb: 8.0,
            fixed_overhead_gb: 1.0,
            description: "p0_1_live_gate".to_string(),
        };
        let args = crate::engine::param_builder::ParamBuilder::to_args_with_profile(
            &params,
            port,
            &gguf,
            "Hy-MT3-1.8B",
            None,
            Some(&profile),
        );

        let mut child = std::process::Command::new(&bin)
            .args(&args)
            .spawn()
            .expect("启动 llama-server 失败");

        let base_url = format!("http://127.0.0.1:{}", port);
        let client = reqwest::Client::new();

        // 等待 /health 就绪
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(r) = client.get(format!("{}/health", base_url)).send().await {
                if r.status().is_success() {
                    ready = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if !ready {
            let _ = child.kill();
            panic!("llama-server 60s 内未就绪");
        }

        let props = verify_llama_server_props(
            &client,
            &base_url,
            P0_EXPECTED_N_CTX,
            P0_EXPECTED_REPEAT_PENALTY,
            P0_EXPECTED_PARALLEL_SLOTS,
        )
        .await;
        let drain = verify_ac6b_client_disconnect_slot_drain(
            &client,
            &base_url,
            "Hy-MT3-1.8B",
            Duration::from_millis(AC6B_MAX_SLOT_DRAIN_MS),
        )
        .await;
        let reg = run_400_cue_multilingual_regression(&client, &base_url, "Hy-MT3-1.8B").await;

        let _ = child.kill();
        let _ = child.wait();

        let props = props.expect("P0-1 /props 校验失败");
        let drain = drain.expect("AC-6b /slots 排空实测失败");
        let reg = reg.expect("400 条多语种回归失败");
        println!("[P0-1] props={:?}, drain={:?}, reg={:?}", props, drain, reg);
        assert!(drain.drained_within_budget);
        assert_eq!(reg.format_errors, 0);
    }
}
