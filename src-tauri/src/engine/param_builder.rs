// engine/param_builder.rs
// Max-Fill 动态引擎启动参数计算器
// 1:1 移植桌面端 LlamacppAdapter::buildCommandContext 核心算法
// 关键安全约束：ubatchSize <= batchSize（防止 llama.cpp 0xC0000005 崩溃）

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use tracing::{debug, info, warn};

use crate::hardware::gpu_info::SystemResources;

/// 辅助模型文件校验规格（如 chat_template.jinja、tokenizer.json 等）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuxFileSpec {
    /// 辅助文件本地绝对路径
    pub path: String,
    /// 预期 SHA-256 十六进制摘要（小写/大写不敏感；提供时必须严格匹配）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// 角色标签（如 "chat_template" / "tokenizer"）
    #[serde(default = "default_aux_role")]
    pub role: String,
}

fn default_aux_role() -> String {
    "aux".to_string()
}

/// 辅助文件校验错误：仅模板或分词器缺失/校验失败时必须映射为 `model_aux_file_missing`（绝不误报整包 `model_corrupted`）
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuxFileValidationError {
    #[error("model_aux_file_missing ({role}): {path} — {reason}")]
    ModelAuxFileMissing {
        path: String,
        role: String,
        reason: String,
    },
}

impl AuxFileValidationError {
    pub fn error_code(&self) -> &'static str {
        match self {
            AuxFileValidationError::ModelAuxFileMissing { .. } => "model_aux_file_missing",
        }
    }
}

/// 语言 Worker 单一来源参数覆盖档案（严禁在 CLI 数组末尾并列追加冲突参数）
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchProfile {
    /// 可选档案名称（如 "general_llm" / "subtitle_mt_hymt3"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    /// 并发槽位覆盖（--parallel）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u32>,
    /// 上下文窗口覆盖（--ctx-size）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_size: Option<u32>,
    /// 重复惩罚覆盖（--repeat-penalty）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_penalty: Option<f64>,
    /// 是否显式开启 Jinja 模板渲染（--jinja）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jinja: Option<bool>,
    /// 随包分发的 Jinja 聊天模板路径（--chat-template-file；设置后互斥关闭内联 --chat-template）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_template_file: Option<String>,
    /// 聊天模板文件预期 SHA-256 摘要（纳入启动前校验）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_template_sha256: Option<String>,
    /// 额外伴随辅助文件校验清单（如 tokenizer.json / tokenizer_config.json）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aux_files: Vec<AuxFileSpec>,
    /// 可选温度覆盖（--temp）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp: Option<f64>,
    /// 可选 Top-P 覆盖（--top-p）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
}

impl LaunchProfile {
    /// 字幕翻译专用 Hy-MT3-1.8B 启动档案（严格锁死 --parallel 1 / --ctx-size 8192 / --repeat-penalty 1.05 / --jinja / --chat-template-file）
    pub fn subtitle_hymt3(
        chat_template_file: impl Into<String>,
        chat_template_sha256: Option<String>,
        aux_files: Vec<AuxFileSpec>,
    ) -> Self {
        Self {
            profile_name: Some("subtitle_mt_hymt3".to_string()),
            parallel: Some(1),
            ctx_size: Some(8192),
            repeat_penalty: Some(1.05),
            jinja: Some(true),
            chat_template_file: Some(chat_template_file.into()),
            chat_template_sha256,
            aux_files,
            temp: None,
            top_p: None,
        }
    }

    /// 是否需要强制校验聊天模板文件（字幕 Hy-MT3 档案绝不允许省略 --chat-template-file + --jinja）
    pub fn requires_chat_template_file(&self) -> bool {
        self.profile_name.as_deref() == Some("subtitle_mt_hymt3")
            || self.chat_template_file.is_some()
    }
}

/// 计算本地文件 SHA-256 十六进制小写摘要
pub fn compute_file_sha256_hex(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    Ok(hex)
}

fn verify_single_aux_file(
    path_str: &str,
    expected_sha256: Option<&str>,
    role: &str,
) -> Result<(), AuxFileValidationError> {
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return Err(AuxFileValidationError::ModelAuxFileMissing {
            path: path_str.to_string(),
            role: role.to_string(),
            reason: "辅助文件路径为空".to_string(),
        });
    }
    let path = Path::new(trimmed);
    let meta = std::fs::metadata(path).map_err(|e| AuxFileValidationError::ModelAuxFileMissing {
        path: trimmed.to_string(),
        role: role.to_string(),
        reason: format!("文件不存在或无法读取: {}", e),
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(AuxFileValidationError::ModelAuxFileMissing {
            path: trimmed.to_string(),
            role: role.to_string(),
            reason: "文件非普通文件或内容为空".to_string(),
        });
    }
    if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        let actual = compute_file_sha256_hex(path).map_err(|e| {
            AuxFileValidationError::ModelAuxFileMissing {
                path: trimmed.to_string(),
                role: role.to_string(),
                reason: format!("计算 SHA-256 失败: {}", e),
            }
        })?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(AuxFileValidationError::ModelAuxFileMissing {
                path: trimmed.to_string(),
                role: role.to_string(),
                reason: format!(
                    "SHA-256 校验不匹配 (expected={}, actual={})",
                    expected.to_lowercase(),
                    actual
                ),
            });
        }
    }
    Ok(())
}

/// 校验 `LaunchProfile` 中声明的聊天模板与辅助文件（缺失或哈希失配统一映射为 `model_aux_file_missing`）
pub fn verify_launch_profile_aux_files(profile: &LaunchProfile) -> Result<(), AuxFileValidationError> {
    if profile.requires_chat_template_file() {
        let Some(ref template_path) = profile.chat_template_file else {
            return Err(AuxFileValidationError::ModelAuxFileMissing {
                path: String::new(),
                role: "chat_template".to_string(),
                reason: "字幕翻译档案必须显式提供 --chat-template-file，严禁依赖服务端自动猜测模板".to_string(),
            });
        };
        if profile.jinja == Some(false) {
            return Err(AuxFileValidationError::ModelAuxFileMissing {
                path: template_path.clone(),
                role: "chat_template".to_string(),
                reason: "使用 --chat-template-file 时必须同时启用 --jinja".to_string(),
            });
        }
        verify_single_aux_file(
            template_path,
            profile.chat_template_sha256.as_deref(),
            "chat_template",
        )?;
    }

    for aux in &profile.aux_files {
        verify_single_aux_file(&aux.path, aux.expected_sha256.as_deref(), &aux.role)?;
    }

    Ok(())
}

/// 引擎启动参数（计算结果）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineParams {
    /// GPU 层数（-1 = 全量卸载，0 = 纯 CPU）
    pub gpu_layers: i32,
    /// 批处理大小
    pub batch_size: u32,
    /// 微批大小（严格 <= batch_size）
    pub ubatch_size: u32,
    /// 上下文大小
    pub ctx_size: u32,
    /// CPU 线程数（保留 2 核给系统）
    pub threads: u32,
    /// 是否启用 Flash Attention
    pub flash_attention: bool,
    /// 是否为 CPU 模式
    pub is_cpu_mode: bool,
    /// 显存/内存卸载比率
    #[serde(default)]
    pub offload_ratio: f64,
    /// 真实生效的 Key 缓存量化精度 ("f16" | "q8_0" | "q4_0")
    #[serde(default = "default_cache_type_str")]
    pub cache_type_k: String,
    /// 真实生效的 Value 缓存量化精度 ("f16" | "q8_0" | "q4_0")
    #[serde(default = "default_cache_type_str")]
    pub cache_type_v: String,
    /// 最终生效的草稿模型挂载决断
    #[serde(default = "default_true")]
    pub effective_enable_draft: bool,
    /// 最终生效的多模态投影挂载决断
    #[serde(default = "default_true")]
    pub effective_enable_vision: bool,
    /// 显存/内存预算可承载的上下文上限
    #[serde(default)]
    pub budget_ctx: u32,
    /// 模型的最大训练上下文
    #[serde(default)]
    pub max_train_ctx: u32,
    /// 当前硬件池可用安全容量（GB）
    #[serde(default, rename = "usable_memory_gb")]
    pub usable_memory_gb: f64,
    /// 当前硬件池固定常驻占用（GB）
    #[serde(default)]
    pub fixed_overhead_gb: f64,
    /// 说明（调试用）
    pub description: String,
}

impl EngineParams {
    /// 计算在当前 `ctx_size` 与下限不变量（`total_ctx >= parallel * 2048`）下实际生效的并发槽位数
    pub fn effective_parallel(&self, requested_parallel: u32) -> u32 {
        ParamBuilder::clamp_total_ctx_and_parallel(
            self.ctx_size,
            requested_parallel,
            self.max_train_ctx.max(self.ctx_size),
        )
        .1
    }

    /// 转换为前端所需的推荐参数 JSON 结构（对应 RuntimeParams）
    pub fn to_recommended_json(&self) -> serde_json::Value {
        serde_json::json!({
            "n_gpu_layers": self.gpu_layers,
            "threads": self.threads,
            "ctx_size": self.ctx_size,
            "batch_size": self.batch_size,
            "ubatch_size": self.ubatch_size,
            "cache_type_k": self.cache_type_k,
            "cache_type_v": self.cache_type_v,
            "parallel": self.effective_parallel(1),
            "enableVision": self.effective_enable_vision,
            "enableDraft": self.effective_enable_draft,
            "draftMaxTokens": 6
        })
    }
}

fn default_cache_type_str() -> String {
    "f16".to_string()
}

fn default_true() -> bool {
    true
}

/// 模型信息（用于参数计算）
#[derive(Debug, Clone)]
pub struct ModelInfo {
    /// 模型参数量（B = 十亿）
    pub param_b: f64,
    /// 模型实际文件大小（GB）
    pub size_gb: f64,
    /// 量化精度（如 Q4_K_M、Q8_0、F16）
    pub quantization: String,
    /// 是否多模态（含 mmproj）
    pub is_multimodal: bool,
    /// 是否加载多模态识图模型（双重互锁：物理文件存在 + 开关开启，默认 true）
    pub enable_vision: bool,
    /// 是否加载投机采样加速模型（双重互锁：物理文件存在 + 开关开启，默认 true）
    pub enable_draft: bool,
    /// 投机采样最大预测 token 步数（MTP/常规草稿默认 5；DSpark 草稿强制下限 15，
    /// 因其块扩散架构单次前向固定产出 15 个候选，低于该值会截断同一次计算的产出）
    pub draft_max_tokens: Option<u32>,
    /// 用户指定上下文长度（per-slot 语义，None = 自动）
    pub context_window: Option<u32>,
    /// 模型单槽推荐上下文窗口（None = 默认 8192；总窗按 recommended_ctx * parallel 折算）
    pub recommended_ctx: Option<u32>,
    /// 用户强制 GPU 层数（None = 自动）
    pub force_gpu_layers: Option<i32>,
    /// 用户强制批大小（None = 自动）
    pub force_batch_size: Option<u32>,
    /// 用户强制微批大小（None = 自动）
    pub force_ubatch_size: Option<u32>,
    /// 是否强制 CPU 模式
    pub force_cpu: bool,
    /// 是否启用思考模式（默认 false，关闭时注入推理抑制参数）
    pub enable_thinking: bool,
    /// 是否为 MiniCPM5 架构
    pub is_minicpm5: bool,
    /// 是否为 Nanbeige4 架构
    pub is_nanbeige4: bool,
    /// 多模态投影器路径（--mmproj）
    pub mmproj_path: Option<String>,
    /// 多模态投影器文件体积（GB）。投影器与视觉塔同样常驻显存，必须计入预算，
    /// 否则「开了识图就 OOM」——历史上预算公式完全忽略此项。
    pub mmproj_size_gb: Option<f64>,
    /// DSpark 草稿模型路径（--model-draft + --spec-type draft-dspark）
    pub dspark_path: Option<String>,
    /// MTP 或普通草稿模型路径（--model-draft + --spec-type draft-mtp）
    pub draft_path: Option<String>,
    /// 草稿模型文件体积（GB）。草稿模型会被全量卸载到显存（--gpu-layers-draft -1），
    /// 其权重必须计入预算。
    pub draft_size_gb: Option<f64>,
    /// 草稿模型 GGUF 元数据。草稿模型按 --ctx-size **独立分配一份 KV 缓存**，
    /// 必须按它自己的层数/头数核算，不能沿用主模型口径（历史上正是漏算这 1.25 GiB 导致 OOM）。
    pub draft_gguf_meta: Option<crate::engine::gguf_parser::GgufMetadata>,
    /// KV 缓存 Key 量化类型 ("f16", "q8_0", "q4_0")
    pub cache_type_k: Option<String>,
    /// KV 缓存 Value 量化类型 ("f16", "q8_0", "q4_0")
    pub cache_type_v: Option<String>,
    /// 并发请求槽位 (parallel)
    pub parallel: Option<u32>,
    /// 用户自定义温度 (temp)
    pub temp: Option<f64>,
    /// 用户自定义 Top-P
    pub top_p: Option<f64>,
    /// 用户自定义 Top-K
    pub top_k: Option<u32>,
    /// 用户自定义重复惩罚
    pub repeat_penalty: Option<f64>,
    /// 是否为嵌入模式（--embedding，用于 WeMM-Embedding 等向量模型）
    pub is_embedding: bool,
    /// GGUF 二进制解析元数据（优先权威依据）
    pub gguf_meta: Option<crate::engine::gguf_parser::GgufMetadata>,
    /// llama-server 二进制支持特性能力标志
    pub server_flags: Option<crate::engine::flag_detector::ServerFeatureFlags>,
    /// 底层 llama-server 是否支持 `--device none`（None 默认 true；旧构建显式 false 时回退 `-ngl 0`）
    pub supports_device_none: Option<bool>,
    /// 思考模式宽容 Jinja 模板路径（若需要注入 --chat-template-file）
    pub tolerant_template_path: Option<String>,
    /// 模型文件是否已在本地下载就绪
    pub is_downloaded: bool,
}

impl ModelInfo {
    /// 获取模型真实隐藏层数（优先 GGUF 元数据，未获取时回退至估算）
    pub fn effective_layers(&self) -> u32 {
        if let Some(ref meta) = self.gguf_meta {
            if meta.n_layer > 0 {
                return meta.n_layer;
            }
        }
        self.estimated_layers()
    }

    /// 获取模型预训练上下文大小（优先 GGUF 元数据，默认 4096）
    pub fn train_context_size(&self) -> u32 {
        if let Some(ref meta) = self.gguf_meta {
            if meta.train_ctx > 0 {
                return meta.train_ctx;
            }
        }
        4096
    }

    /// 估算模型层数（无元数据时的安全保底）
    pub fn estimated_layers(&self) -> u32 {
        if self.param_b <= 2.0 {
            24
        } else if self.param_b <= 4.0 {
            28
        } else if self.param_b <= 9.0 {
            32
        } else if self.param_b <= 16.0 {
            48
        } else {
            64
        }
    }

    /// 估算模型文件大小（若未提供）
    pub fn effective_size_gb(&self) -> f64 {
        if self.size_gb > 0.0 {
            return self.size_gb;
        }
        // 按量化精度估算 bytes/param
        let quant = self.quantization.to_uppercase();
        let bytes_per_param = if quant.contains("Q8") || quant.contains("FP8") {
            1.05
        } else if quant.contains("Q2") || quant.contains("IQ2") {
            0.38
        } else if quant.contains("Q3") || quant.contains("IQ3") {
            0.48
        } else if quant.contains("Q5") || quant.contains("Q6") {
            0.75
        } else if quant.contains("FP16") || quant.contains("F16") {
            2.0
        } else {
            0.6 // 默认 Q4_K_M
        };
        self.param_b * bytes_per_param
    }
}

/// 显存安全预留（GB）
///
/// 历史值为 0.8 GiB，且按「整卡可用」估算，导致预算看起来装得下、实际一跑就 OOM
/// （前科：RTX 3060 12GB + MiniCPM-V 1B，128k f16 下加载后余量仅 2.4 GiB）。
/// Windows DWM、浏览器、其它 Electron 进程与驱动常驻 1~2 GiB，故提高到 1.5 GiB。
pub const VRAM_SAFETY_RESERVE_GB: f64 = 1.5;

/// 计算缓冲 + CUDA/ROCm context 的经验占用（GB，大模型默认上限）
///
/// llama.cpp 的 compute buffer（graph / KQ 矩阵 / 中间张量）不体现在权重与 KV 里，
/// 但会随模型体量、ctx 与 ubatch 增长。小模型（<=2B）实测计算缓冲仅 ~0.3-0.5 GiB，
/// 若一刀切扣 1.0 GiB 会把 4GB 独显上的 2B 模型误判为显存赤字。
pub const COMPUTE_BUFFER_GB: f64 = 1.0;

/// 紧凑 KV 模型与 Pre-clamp 梯度降级目标上下文（4096）
///
/// 当模型单 token q8_0 KV 开销 <= 64 KiB（如 MiniCPM5-2B 仅 ~22.3 KiB/token，
/// 4096 ctx 仅占 ~89 MiB，比 2048 仅多 44.6 MiB）时，保底 4096 可避免桌面端长文档分析
/// 落入 2048 窄窗；同时将 Pre-clamp 触发线统一到 4096，消除 `budget_tokens == 2048` 跳过降级的窄缝。
pub const COMPACT_KV_CTX_FLOOR: u32 = 4096;
const COMPACT_KV_MAX_BYTES_PER_TOKEN: u64 = 64 * 1024;

/// 自动推导上下文的产品上限（多槽或高推荐窗场景总上下文硬封顶）
pub const AUTO_CTX_CEILING: u32 = 65536;

/// 默认单槽推荐上下文窗口（8192），避免 `< 8B` LLM 自动直冲 `65536` 造成 1.2GB+ 空闲 KV 显存虚胖
pub const DEFAULT_RECOMMENDED_CTX_PER_SLOT: u32 = 8192;

/// 单槽最小可用上下文下限（强制不变量：`total_ctx >= parallel_slots * MIN_CTX_PER_SLOT`）
pub const MIN_CTX_PER_SLOT: u32 = 2048;

/// 白名单模型默认前缀复用阈值（`--cache-reuse 256`）
pub const DEFAULT_CACHE_REUSE_TOKENS: u32 = 256;

/// 超长文档最大允许分块数（超过后直接返回可诊断终态跳过，防无限重试/毒药循环）
pub const MAX_LONG_DOC_CHUNKS: u32 = 32;

/// 超长文档终态跳过标准错误码（zero-poison，严禁重试）
pub const DOC_EXCEEDS_MAX_CONTEXT_TERMINAL: &str = "DOC_EXCEEDS_MAX_CONTEXT_TERMINAL";

/// 超长文档（> 单槽上下文）防毒化处置决策
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LongDocHandlingDecision {
    /// 请求在当前单槽上下文窗口内，直接放行
    FitInWindow {
        estimated_tokens: u32,
        slot_ctx: u32,
    },
    /// 超过当前单槽窗口，走有界分块处理
    Chunk {
        estimated_tokens: u32,
        slot_ctx: u32,
        chunk_token_budget: u32,
        chunk_count: u32,
    },
    /// 不支持分块但在预算与预训练窗口允许范围内，按需一次性扩窗
    ExpandWindow {
        estimated_tokens: u32,
        target_ctx: u32,
    },
    /// 超过最大可承载范围，记录可诊断终态原因跳过（zero-poison，严禁陷入无限重试死循环）
    TerminalSkip {
        estimated_tokens: u32,
        max_supported_ctx: u32,
        reason_code: &'static str,
        retryable: bool,
        poison: bool,
    },
}

/// 自动推导上下文的下限（低于此值模型基本不可用）
pub const AUTO_CTX_FLOOR: u32 = 2048;

/// 视觉模型（挂载识图投影）的上下文下限
///
/// 纯文本模型 2048 仍能完成短提示词推理，但一次多模态请求的中转成本远高于纯文本：
/// 实测 MiniCPM-V 系列一张 800px 图片 ≈ 0.9K~1.2K 视觉 token，命名/打标类系统提示词
/// 本身已占约 1.5K tokens，加起来 2.4K+ 已经越过 2048（事故现场：
/// `request (2469 tokens) exceeds the available context size (2048 tokens)`，
/// 引擎按内存预算落到 2048 兜底，桌面端直接 400 失败）。
///
/// 因此视觉模型即便在内存/显存双赤字、只能走纯 CPU 池的极端场景，也保底按 4096 加载：
/// 1B 级模型 4096 上下文的 KV 缓存仅数十 MB，代价远低于「识图永远失败」。
pub const VISION_CTX_FLOOR: u32 = 4096;

/// 【四大内存池化抽象】
/// 承载介质池枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPoolKind {
    Dgpu,
    AppleSilicon,
    Igpu,
    Cpu,
}

/// Step B1 混合卸载层数守卫决策（#211）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepB1Decision {
    KeepFullOffload,
    PartialOffload(i32),
    CutToCpu,
}

/// 预算计划输入载体
pub struct BudgetPlan {
    pub pool: MemoryPoolKind,
    pub usable_memory_gb: f64,
    pub initial_gpu_layers: i32,
    pub default_batch: (u32, u32),
    pub supports_fa: bool,
    pub base_compute_buf_gb: f64,
    pub description_prefix: String,
}

/// 参数计算器（无状态，纯函数式）
pub struct ParamBuilder;

impl ParamBuilder {
    /// 主入口：根据硬件和模型信息计算最优引擎启动参数
    /// 移植自 buildCommandContext 核心分支逻辑
    pub fn compute(resources: &SystemResources, model: &ModelInfo, backend: &str) -> EngineParams {
        if model.force_cpu {
            return Self::cpu_params(resources, model, backend);
        }

        let primary_gpu = resources.primary_gpu();

        match primary_gpu {
            None => Self::cpu_params(resources, model, backend),
            Some(gpu) if resources.is_apple_silicon() => {
                Self::apple_silicon_params(resources, model, gpu.memory_mb, backend)
            }
            Some(gpu) if gpu.is_integrated => {
                Self::igpu_params(resources, model, gpu.memory_mb, backend)
            }
            Some(gpu) => {
                Self::dgpu_params(resources, model, gpu.memory_mb, backend)
            }
        }
    }

    /// Step B1 混合卸载层数防越界/防 panic 守卫（#211）：
    /// - `total_layers == 0`、`total_layers <= min_partial_layers` 或 `ngl_partial >= total_layers` 时保持全量卸载 `-1`；
    /// - 否则若 `ngl_partial >= min_partial_layers`，安全钳制在 `[min_partial_layers, total_layers - 1]`；
    /// - 若低于 25% 保底层数，切纯 CPU。
    pub(crate) fn decide_step_b1_layers(total_layers: u32, ngl_partial: i32) -> StepB1Decision {
        let min_partial_layers = ((total_layers as f64) * 0.25).ceil() as i32;
        if total_layers == 0 || (total_layers as i32) <= min_partial_layers || ngl_partial >= total_layers as i32 {
            StepB1Decision::KeepFullOffload
        } else if ngl_partial >= min_partial_layers {
            StepB1Decision::PartialOffload(ngl_partial.clamp(min_partial_layers, total_layers as i32 - 1))
        } else {
            StepB1Decision::CutToCpu
        }
    }

    /// 计算单 Token KV 缓存所需的 GPU 显存字节数
    pub fn compute_kv_cache_bytes_per_token(
        meta: &crate::engine::gguf_parser::GgufMetadata,
        cache_k: &str,
        cache_v: &str,
        n_gpu_layers: u32,
    ) -> u64 {
        let n_kv_head = if meta.n_kv_head > 0 { meta.n_kv_head } else { 8 };
        let head_dim = if meta.head_dim > 0 { meta.head_dim } else { 128 };
        let total_layers = if meta.n_layer > 0 { meta.n_layer } else { 28 };
        let ngl = n_gpu_layers.min(total_layers);

        let type_bytes = |t: &str| -> f64 {
            match t.to_lowercase().as_str() {
                "q4_0" | "q4_1" => 0.5,
                // block_q8_0: 32 个 int8 权重 (32B) + 1 个 fp16 scale 因子 (2B) = 34B / 32 elems = 1.0625 Bytes/elem
                "q8_0" => 1.0625,
                _ => 2.0, // 默认 f16 为 2 字节
            }
        };

        let bytes_k = type_bytes(cache_k);
        let bytes_v = type_bytes(cache_v);

        let bytes_per_layer = (n_kv_head as f64) * (head_dim as f64) * (bytes_k + bytes_v);
        (bytes_per_layer * (ngl as f64)).ceil() as u64
    }

    /// 正则净化 Jinja 模板，剔除导致 400 Alternation 报错的严格交替校验
    pub fn sanitize_tolerant_jinja(raw_template: &str) -> String {
        let re_block = regex::Regex::new(r"\{%[-]?\s*if\s+[^%]*alternate[^%]*%\}[\s\S]*?\{%[-]?\s*endif\s*[-]?%\}").unwrap();
        let cleaned = re_block.replace_all(raw_template, "");
        let re_raise = regex::Regex::new(r"\{\{[^}]*raise_exception\([^}]*alternate[^}]*\)[^}]*\}\}").unwrap();
        re_raise.replace_all(&cleaned, "").to_string()
    }

    /// 校验并夹紧总上下文与并发槽位，强制维持不变量 `total_ctx >= effective_parallel * MIN_CTX_PER_SLOT (2048)`：
    /// - vendored `llama.cpp` 的 `--ctx-size` 为全槽位总 KV 缓冲，运行时均分至 `--parallel` 个槽位；
    /// - 当 `total_ctx < requested_parallel * 2048` 时，**优先缩减 `parallel_slots`** 至 `max(1, total_ctx / 2048)`，
    ///   确保单槽永不低于 `2048`（仅当模型预训练上限本身 `< 2048` 时降为 `parallel = 1` 并按上限封顶）。
    pub fn clamp_total_ctx_and_parallel(
        desired_total_ctx: u32,
        requested_parallel: u32,
        max_allowed_ctx: u32,
    ) -> (u32, u32) {
        let req_parallel = requested_parallel.max(1);
        let mut total_ctx = desired_total_ctx.min(max_allowed_ctx);
        let min_required = req_parallel.saturating_mul(MIN_CTX_PER_SLOT);

        if total_ctx < min_required {
            // 优先缩减 parallel_slots，保证单槽 >= 2048
            let reduced_parallel = (total_ctx / MIN_CTX_PER_SLOT).clamp(1, req_parallel);
            // 若 max_allowed_ctx 允许容纳单槽下限且 desired_total_ctx 在缩减后仍不足单槽下限，按单槽下限回补
            let reduced_min = reduced_parallel.saturating_mul(MIN_CTX_PER_SLOT);
            if total_ctx < reduced_min && max_allowed_ctx >= reduced_min {
                total_ctx = reduced_min;
            }
            (total_ctx, reduced_parallel)
        } else {
            (total_ctx, req_parallel)
        }
    }

    /// 超长文档（> 单槽上下文）防毒化处置决策：
    /// 优先分块；不允许分块时在预算/预训练上限内按需扩窗；仍超限或分块数超出有界上限时返回
    /// 明确终态跳过（`retryable: false`, `poison: false`），严禁陷入无限重试死循环。
    pub fn plan_long_document_handling(
        estimated_tokens: u32,
        slot_ctx: u32,
        budget_ctx: u32,
        max_train_ctx: u32,
        allow_chunking: bool,
    ) -> LongDocHandlingDecision {
        let effective_slot_ctx = slot_ctx.max(1);
        if estimated_tokens <= effective_slot_ctx {
            return LongDocHandlingDecision::FitInWindow {
                estimated_tokens,
                slot_ctx: effective_slot_ctx,
            };
        }

        if allow_chunking && effective_slot_ctx >= MIN_CTX_PER_SLOT {
            // 每块预留 25% 给系统提示词与输出空间，最低不低于 1024 token
            let chunk_token_budget = (effective_slot_ctx.saturating_mul(3) / 4).max(1024);
            let chunk_count = estimated_tokens.div_ceil(chunk_token_budget);
            if chunk_count <= MAX_LONG_DOC_CHUNKS {
                return LongDocHandlingDecision::Chunk {
                    estimated_tokens,
                    slot_ctx: effective_slot_ctx,
                    chunk_token_budget,
                    chunk_count,
                };
            }
            return LongDocHandlingDecision::TerminalSkip {
                estimated_tokens,
                max_supported_ctx: chunk_token_budget.saturating_mul(MAX_LONG_DOC_CHUNKS),
                reason_code: DOC_EXCEEDS_MAX_CONTEXT_TERMINAL,
                retryable: false,
                poison: false,
            };
        }

        let max_expandable = budget_ctx.min(max_train_ctx).min(AUTO_CTX_CEILING);
        if estimated_tokens <= max_expandable {
            // 向上对齐至 256 步长，且不超过 max_expandable
            let aligned = ((estimated_tokens + 255) / 256).saturating_mul(256).min(max_expandable);
            return LongDocHandlingDecision::ExpandWindow {
                estimated_tokens,
                target_ctx: aligned.max(effective_slot_ctx),
            };
        }

        LongDocHandlingDecision::TerminalSkip {
            estimated_tokens,
            max_supported_ctx: max_expandable,
            reason_code: DOC_EXCEEDS_MAX_CONTEXT_TERMINAL,
            retryable: false,
            poison: false,
        }
    }

    /// 判断当前模型是否命中 `--cache-reuse 256` 前缀复用白名单：
    /// 仅对标准 Transformer KV 架构白名单启用，排除嵌入模型及 SSM/循环混合架构（防 KV 偏移不兼容）。
    pub fn is_cache_reuse_whitelisted(model_info: Option<&ModelInfo>) -> bool {
        let Some(info) = model_info else {
            return false;
        };
        if info.is_embedding || info.is_multimodal {
            return false;
        }
        if let Some(ref flags) = info.server_flags {
            if !flags.supports_cache_reuse {
                return false;
            }
        }
        if info.is_minicpm5 || info.is_nanbeige4 {
            return true;
        }
        let Some(ref meta) = info.gguf_meta else {
            return false;
        };
        let arch = meta.arch.trim().to_lowercase();
        if arch.is_empty() {
            return false;
        }
        // 显式排除循环/SSM/混合非标准 KV 偏移架构
        const EXCLUDED_ARCH_PREFIXES: &[&str] = &["mamba", "rwkv", "jamba", "lfm2", "qwen3next", "bamba"];
        if EXCLUDED_ARCH_PREFIXES.iter().any(|ex| arch.starts_with(ex)) {
            return false;
        }
        // 标准 Transformer 家族白名单
        const WHITELIST_ARCH_PREFIXES: &[&str] = &[
            "llama", "qwen2", "qwen3", "minicpm", "gemma", "mistral", "phi3",
            "deepseek", "internlm", "chatglm", "hunyuan", "nanbeige", "baichuan", "yi",
        ];
        WHITELIST_ARCH_PREFIXES.iter().any(|wl| arch.starts_with(wl))
    }

    /// 构建纯 CPU Embedding Worker 启动参数：
    /// - 现代构建支持 `--device` 时显式传 `--device none` 彻底阻断 CUDA/Vulkan 上下文显存占位；
    /// - 底层构建不支持 `--device` 时回退 `-ngl 0`。
    pub fn build_cpu_embedding_args(
        port: u16,
        model_path: &str,
        model_alias: &str,
        ctx_size: u32,
        threads: u32,
        supports_device_none: bool,
    ) -> Vec<String> {
        let mut args = vec![
            "--port".to_string(),
            port.to_string(),
            "-m".to_string(),
            model_path.to_string(),
            "--alias".to_string(),
            model_alias.to_string(),
            "--embedding".to_string(),
        ];
        if supports_device_none {
            args.extend([
                "--device".to_string(),
                "none".to_string(),
                "--n-gpu-layers".to_string(),
                "0".to_string(),
            ]);
        } else {
            args.extend(["-ngl".to_string(), "0".to_string()]);
        }
        args.extend([
            "-c".to_string(),
            ctx_size.max(512).to_string(),
            "--threads".to_string(),
            threads.max(1).to_string(),
        ]);
        args
    }

    /// 全介质统一内存物理预算求解器（第一性原理数学模型）
    fn solve_plan(
        resources: &SystemResources,
        model: &ModelInfo,
        plan: BudgetPlan,
        backend: &str,
    ) -> EngineParams {
        let is_cpu_pool = plan.pool == MemoryPoolKind::Cpu;
        let total_layers = model.effective_layers();
        let model_size_gb = model.effective_size_gb();
        let raw_train_ctx = model.train_context_size();
        let requested_parallel = model.parallel.unwrap_or(1).max(1);
        let per_slot_recommended = model
            .recommended_ctx
            .filter(|&c| c > 0)
            .unwrap_or(DEFAULT_RECOMMENDED_CTX_PER_SLOT);
        let auto_target_ctx = per_slot_recommended
            .saturating_mul(requested_parallel)
            .min(raw_train_ctx)
            .min(AUTO_CTX_CEILING);
        let target_ctx = if let Some(user_ctx) = model.context_window.filter(|&c| c > 0) {
            user_ctx.saturating_mul(requested_parallel).min(raw_train_ctx)
        } else {
            auto_target_ctx
        };

        let threads = Self::compute_threads(&resources.cpu);

        // 伴随模型（识图 mmproj 与投机加速 draft）跨介质互锁状态
        let has_draft_file = model.dspark_path.is_some() || model.draft_path.is_some();
        let cpu_draft_allowed = !is_cpu_pool || (resources.cpu.cores >= 6);
        let mut effective_enable_draft = model.enable_draft && has_draft_file && cpu_draft_allowed;
        if is_cpu_pool && has_draft_file && model.enable_draft && !cpu_draft_allowed {
            debug!(
                cores = resources.cpu.cores,
                "纯 CPU 模式下物理核心数 < 6，自动关停草稿模型加速以防线程竞争拖慢整体吞吐"
            );
        }

        let effective_enable_vision = model.is_multimodal && model.enable_vision && model.mmproj_path.is_some();

        // 可用上下文下限（单一事实源）：
        // 1. 视觉模型必须容纳得下一次识图请求（保底 4096）；
        // 2. 紧凑 KV 文本模型（全层 q8_0 KV <= 64 KiB/token，如 MiniCPM5-2B 4096 仅占 ~89 MiB）
        //    同样保底 4096，避免 4GB 显卡或内存回退时无谓落到 2048 窄窗；
        // 3. 不得越过模型自身预训练窗口（老模型 train_ctx 可能只有 2048/4096）。
        let is_compact_kv_model = model
            .gguf_meta
            .as_ref()
            .map(|meta| {
                Self::compute_kv_cache_bytes_per_token(meta, "q8_0", "q8_0", total_layers)
                    <= COMPACT_KV_MAX_BYTES_PER_TOKEN
            })
            .unwrap_or(false);
        let ctx_floor = if effective_enable_vision {
            VISION_CTX_FLOOR
        } else if is_compact_kv_model {
            COMPACT_KV_CTX_FLOOR
        } else {
            AUTO_CTX_FLOOR
        }
        .min(raw_train_ctx);
        let pre_clamp_min_ctx = COMPACT_KV_CTX_FLOOR.min(raw_train_ctx);

        // 固定常驻开销 (Fixed Overhead): 权重 + 草稿权重 + 投影器与视觉激活峰值 + 动态计算缓冲
        let mmproj_gb = if effective_enable_vision {
            model.mmproj_size_gb.unwrap_or(0.0) + 0.35 // 额外预留 0.35 GiB 专用于 MiniCPM-V 等切片前向视觉 Patch 激活缓冲
        } else {
            0.0
        };

        let mut draft_weights_gb = if effective_enable_draft {
            model.draft_size_gb.unwrap_or(0.0)
        } else {
            0.0
        };

        let mut compute_buf = plan.base_compute_buf_gb + if effective_enable_draft { 0.25 } else { 0.0 };
        let mut final_gpu_layers = model.force_gpu_layers.unwrap_or(plan.initial_gpu_layers);

        // 单 Token 显存/内存开销辅助函数
        let compute_token_bytes = |cache_k: &str, cache_v: &str, ngl: i32, draft_on: bool| -> (u64, u64, u64) {
            let ngl_for_calc = if is_cpu_pool || ngl == 0 {
                total_layers // CPU 纯软推理下全量层数 KV 均常驻系统 RAM
            } else if ngl == -1 {
                total_layers
            } else {
                ngl.max(0) as u32
            };
            let main_b = model
                .gguf_meta
                .as_ref()
                .map(|meta| Self::compute_kv_cache_bytes_per_token(meta, cache_k, cache_v, ngl_for_calc))
                .unwrap_or(0);
            let draft_b = if draft_on {
                if let Some(ref dmeta) = model.draft_gguf_meta {
                    Self::compute_kv_cache_bytes_per_token(dmeta, cache_k, cache_v, dmeta.n_layer)
                } else {
                    // 若草稿模型物理文件存在但 GGUF 解析失败/缺失，按 8 层、2 头、head_dim 256 兜底核算
                    let fallback_meta = crate::engine::gguf_parser::GgufMetadata {
                        n_layer: 8,
                        n_kv_head: 2,
                        head_dim: 256,
                        ..Default::default()
                    };
                    Self::compute_kv_cache_bytes_per_token(&fallback_meta, cache_k, cache_v, 8)
                }
            } else {
                0
            };
            (main_b.saturating_add(draft_b), main_b, draft_b)
        };

        let mut weights_on_gpu_gb = if is_cpu_pool || final_gpu_layers == 0 {
            model_size_gb
        } else if final_gpu_layers == -1 {
            model_size_gb
        } else {
            model_size_gb * (final_gpu_layers.max(0) as f64 / total_layers.max(1) as f64)
        };

        let mut fixed_overhead_gb = weights_on_gpu_gb + draft_weights_gb + mmproj_gb + compute_buf;
        let mut kv_budget_bytes = (plan.usable_memory_gb - fixed_overhead_gb).max(0.0) * 1024.0 * 1024.0 * 1024.0;

        // 内存压力指数 λ（带除零与赤字防御）：λ = Demand_f16 / M_kv_budget
        let (f16_bpt, _, _) = compute_token_bytes("f16", "f16", final_gpu_layers, effective_enable_draft);
        let demand_f16 = (target_ctx as f64) * (f16_bpt as f64);
        let lambda = if kv_budget_bytes <= 0.0 {
            f64::INFINITY
        } else {
            demand_f16 / kv_budget_bytes
        };

        // 选定量化精度（用户指定优先；否则按连续压力指数自适应推导；CPU 模式默认优化带宽取 q8_0）
        let user_specified_k = model.cache_type_k.clone();
        let user_specified_v = model.cache_type_v.clone();
        let (mut cache_k, mut cache_v): (String, String) = if let (Some(k), Some(v)) = (user_specified_k.as_deref(), user_specified_v.as_deref()) {
            (k.to_string(), v.to_string())
        } else if let Some(k) = user_specified_k.as_deref() {
            (k.to_string(), k.to_string())
        } else if is_cpu_pool {
            let vk = if plan.supports_fa { "q8_0" } else { "f16" };
            ("q8_0".to_string(), vk.to_string())
        } else if lambda > 0.8 {
            let vk = if plan.supports_fa { "q8_0" } else { "f16" };
            ("q8_0".to_string(), vk.to_string())
        } else {
            ("f16".to_string(), "f16".to_string())
        };

        let (mut bytes_per_token, mut main_bpt, mut draft_bpt) =
            compute_token_bytes(&cache_k, &cache_v, final_gpu_layers, effective_enable_draft);

        let mut budget_tokens = if bytes_per_token > 0 {
            ((kv_budget_bytes as u64 / bytes_per_token) / 256 * 256) as u32
        } else {
            0
        };

        // 渐进式 Pre-clamp 降级梯度状态机（梯次卸载与混合卸载）
        // 若可用预算不足 pre_clamp_min_ctx（4096，消除 budget_tokens == 2048 跳过降级的窄缝）或固定开销超标，按物理梯度平滑收缩
        if (bytes_per_token > 0 && budget_tokens < pre_clamp_min_ctx) || plan.usable_memory_gb < fixed_overhead_gb {
            // Step 0: 精度降级（若当前为 f16 且用户未显式锁定）
            if user_specified_k.is_none() && cache_k == "f16" {
                cache_k = "q8_0".to_string();
                cache_v = if plan.supports_fa { "q8_0" } else { "f16" }.to_string();
                let (bpt, mb, db) = compute_token_bytes(&cache_k, &cache_v, final_gpu_layers, effective_enable_draft);
                bytes_per_token = bpt; main_bpt = mb; draft_bpt = db;
                budget_tokens = if bytes_per_token > 0 {
                    ((kv_budget_bytes as u64 / bytes_per_token) / 256 * 256) as u32
                } else {
                    0
                };
            }

            // Step A: 关停伴随草稿模型（若仍不足 pre_clamp_min_ctx 且草稿处于开启状态）
            if ((bytes_per_token > 0 && budget_tokens < pre_clamp_min_ctx) || plan.usable_memory_gb < fixed_overhead_gb) && effective_enable_draft {
                effective_enable_draft = false;
                draft_weights_gb = 0.0;
                compute_buf = plan.base_compute_buf_gb;
                fixed_overhead_gb = weights_on_gpu_gb + draft_weights_gb + mmproj_gb + compute_buf;
                kv_budget_bytes = (plan.usable_memory_gb - fixed_overhead_gb).max(0.0) * 1024.0 * 1024.0 * 1024.0;
                let (bpt, mb, db) = compute_token_bytes(&cache_k, &cache_v, final_gpu_layers, effective_enable_draft);
                bytes_per_token = bpt; main_bpt = mb; draft_bpt = db;
                budget_tokens = if bytes_per_token > 0 {
                    ((kv_budget_bytes as u64 / bytes_per_token) / 256 * 256) as u32
                } else {
                    0
                };
                info!("显存吃紧，Pre-clamp 降级自动关停草稿模型以释放显存 (KV 预算重新评估)");
            }

            // Step B1 & Step B2: GPU 混合卸载回退 或 切纯 CPU
            let mut cut_to_cpu = false;
            if ((bytes_per_token > 0 && budget_tokens < pre_clamp_min_ctx) || plan.usable_memory_gb < fixed_overhead_gb) && !is_cpu_pool && model.force_gpu_layers.is_none() {
                let bytes_per_layer = model.gguf_meta.as_ref().map(|meta| {
                    let n_kv_head = if meta.n_kv_head > 0 { meta.n_kv_head } else { 8 };
                    let head_dim = if meta.head_dim > 0 { meta.head_dim } else { 128 };
                    let bk = if cache_k == "q8_0" { 1.0625 } else { 2.0 };
                    let bv = if cache_v == "q8_0" { 1.0625 } else { 2.0 };
                    (n_kv_head as f64) * (head_dim as f64) * (bk + bv)
                }).unwrap_or(0.0);
                let kv_4096_gb = (4096.0 * bytes_per_layer * total_layers as f64) / (1024.0 * 1024.0 * 1024.0);
                let available_for_weights = plan.usable_memory_gb - mmproj_gb - compute_buf - kv_4096_gb;
                if available_for_weights > 0.0 && model_size_gb > 0.0 {
                    let ngl_partial = ((total_layers as f64) * (available_for_weights / model_size_gb)).floor() as i32;
                    let min_partial_layers = ((total_layers as f64) * 0.25).ceil() as i32;
                    match Self::decide_step_b1_layers(total_layers, ngl_partial) {
                        StepB1Decision::KeepFullOffload => {
                            final_gpu_layers = -1;
                            budget_tokens = 4096;
                            debug!(
                                total_layers,
                                ngl_partial,
                                min_partial_layers,
                                "Step B1 守卫命中（无/畸形层数元数据或估算层数覆盖全量），保持全量卸载 -1"
                            );
                        }
                        StepB1Decision::PartialOffload(clamped_layers) => {
                            final_gpu_layers = clamped_layers;
                            budget_tokens = 4096;
                            weights_on_gpu_gb = model_size_gb * (clamped_layers as f64 / total_layers.max(1) as f64);
                            fixed_overhead_gb = weights_on_gpu_gb + draft_weights_gb + mmproj_gb + compute_buf;
                            debug!(
                                ngl_partial = clamped_layers,
                                min_partial_layers,
                                "显存不足全量卸载，触发 Step B1 混合卸载线性回退，锁定 4096 ctx 并卸载 {} 层",
                                clamped_layers
                            );
                        }
                        StepB1Decision::CutToCpu => {
                            cut_to_cpu = true;
                        }
                    }
                } else {
                    cut_to_cpu = true;
                }
            }

            if cut_to_cpu {
                info!("GPU 显存极度匮乏无法容纳保底 25% 层数与 4096 上下文，触发 Step B2 彻底切回纯 CPU 软件推理模式");
                return Self::cpu_params(resources, model, backend);
            }
        }

        // 最终上下文输出与安全夹界
        let budget_ctx = if bytes_per_token == 0 {
            let heuristic = if is_cpu_pool {
                4096
            } else if plan.usable_memory_gb < 4.0 {
                2048
            } else if plan.usable_memory_gb < 8.0 {
                4096
            } else {
                8192
            };
            heuristic.max(ctx_floor).min(raw_train_ctx)
        } else {
            budget_tokens.clamp(ctx_floor, raw_train_ctx)
        };

        // 可观测性红线：物理预算不足以容纳下限时，必须显式告警，不得静默地
        // 「预算说装不下，却按下限加载」——否则识图请求 400 将无从归因。
        if bytes_per_token > 0 && budget_tokens < ctx_floor {
            warn!(
                budget_tokens,
                granted = ctx_floor,
                vision = effective_enable_vision,
                "物理预算不足以下限，按最低可用上下文加载（视觉模型保底 4096，否则无法容纳一次识图请求）"
            );
        }

        let (final_ctx, _effective_parallel) = if let Some(user_ctx) = model.context_window.filter(|&c| c > 0) {
            let user_total_ctx = user_ctx.saturating_mul(requested_parallel);
            let capped = user_total_ctx.clamp(512, raw_train_ctx).min(budget_ctx);
            if capped < user_total_ctx {
                warn!(
                    requested = user_total_ctx,
                    granted = capped,
                    budget = budget_ctx,
                    parallel = requested_parallel,
                    "用户指定的上下文长度超出显存/内存预算，已自动下调；可降低 KV 量化(q8_0)或关闭识图/草稿来释放显存"
                );
            }
            if requested_parallel > 1 {
                Self::clamp_total_ctx_and_parallel(capped, requested_parallel, budget_ctx.min(raw_train_ctx))
            } else {
                (capped, 1)
            }
        } else {
            let desired_auto_total = budget_ctx.min(auto_target_ctx);
            let (clamped_total, eff_parallel) = Self::clamp_total_ctx_and_parallel(
                desired_auto_total,
                requested_parallel,
                budget_ctx.min(raw_train_ctx).min(AUTO_CTX_CEILING),
            );
            // 若并发槽位被缩减，重新按缩减后的 parallel 夹紧总窗，避免多余显存虚胖
            let re_target = per_slot_recommended
                .saturating_mul(eff_parallel)
                .min(raw_train_ctx)
                .min(AUTO_CTX_CEILING);
            (clamped_total.min(re_target), eff_parallel)
        };

        // 批处理大小与微批约束 (ubatch <= batch；CPU 模式严格封顶 128/64 防页面交换颠簸)
        let batch_size = if is_cpu_pool {
            model.force_batch_size.unwrap_or(128).min(128)
        } else {
            model.force_batch_size.unwrap_or(plan.default_batch.0)
        };
        let raw_ubatch = if is_cpu_pool {
            model.force_ubatch_size.unwrap_or(64).min(batch_size)
        } else {
            model.force_ubatch_size.unwrap_or(plan.default_batch.1).min(batch_size)
        };
        let final_ubatch = raw_ubatch.min(batch_size);

        let offload_ratio = if is_cpu_pool || final_gpu_layers == 0 {
            0.0
        } else if final_gpu_layers == -1 {
            1.0
        } else {
            (final_gpu_layers.max(0) as f64 / total_layers.max(1) as f64).min(1.0)
        };

        debug!(
            "全介质物理预算明细 [{:?}]: 可用 {:.2}G | 固定占用 {:.2}G(权重 {:.2} + 草稿 {:.2} + 投影器 {:.2} + 计算缓冲 {:.2}) | KV 额度 {:.2}G | KV/token {}B(主 {} + 草稿 {}) | 预算上限 {} tokens | 最终 ctx {}",
            plan.pool,
            plan.usable_memory_gb,
            fixed_overhead_gb,
            weights_on_gpu_gb,
            draft_weights_gb,
            mmproj_gb,
            compute_buf,
            (plan.usable_memory_gb - fixed_overhead_gb).max(0.0),
            bytes_per_token,
            main_bpt,
            draft_bpt,
            budget_ctx,
            final_ctx
        );

        EngineParams {
            gpu_layers: final_gpu_layers,
            batch_size,
            ubatch_size: final_ubatch,
            ctx_size: final_ctx,
            threads,
            flash_attention: plan.supports_fa,
            is_cpu_mode: final_gpu_layers == 0 || is_cpu_pool,
            offload_ratio,
            cache_type_k: cache_k,
            cache_type_v: cache_v,
            effective_enable_draft,
            effective_enable_vision,
            budget_ctx,
            max_train_ctx: raw_train_ctx,
            usable_memory_gb: plan.usable_memory_gb,
            fixed_overhead_gb,
            description: format!("{} (卸载率 {:.0}%)", plan.description_prefix, offload_ratio * 100.0),
        }
    }

    /// 【CPU 模式：纯软件推理物理内存池】
    fn cpu_params(resources: &SystemResources, model: &ModelInfo, backend: &str) -> EngineParams {
        let total_ram_gb = resources.memory.total_gb();
        let avail_ram_gb = resources.memory.available_mb as f64 / 1024.0;
        let reserve_gb = 2.5_f64.max(total_ram_gb * 0.25);
        let usable_mem = (avail_ram_gb - reserve_gb).max(0.0);
        let model_size_gb = model.effective_size_gb();

        let plan = BudgetPlan {
            pool: MemoryPoolKind::Cpu,
            usable_memory_gb: usable_mem,
            initial_gpu_layers: 0,
            default_batch: (128, 64),
            supports_fa: false,
            base_compute_buf_gb: 0.3,
            description_prefix: format!(
                "CPU 纯软件推理模式 (内存可用 {:.1}GB, 预留 {:.1}GB, 模型 {:.2}GB)",
                usable_mem, reserve_gb, model_size_gb
            ),
        };

        Self::solve_plan(resources, model, plan, backend)
    }

    /// 【Apple Silicon Metal UMA 统一内存池】
    fn apple_silicon_params(
        resources: &SystemResources,
        model: &ModelInfo,
        _vram_mb: u64,
        backend: &str,
    ) -> EngineParams {
        let total_mem_gb = resources.memory.total_gb();
        let model_size_gb = model.effective_size_gb();
        let total_layers = model.effective_layers();

        let usable_mem = (total_mem_gb - 3.0).max(2.0);

        let initial_gpu_layers = if model_size_gb <= usable_mem {
            -1
        } else {
            let offload_ratio = usable_mem / model_size_gb;
            (total_layers as f64 * offload_ratio).floor().max(8.0) as i32
        };

        let plan = BudgetPlan {
            pool: MemoryPoolKind::AppleSilicon,
            usable_memory_gb: usable_mem,
            initial_gpu_layers,
            default_batch: (1024, 512),
            supports_fa: true,
            base_compute_buf_gb: COMPUTE_BUFFER_GB,
            description_prefix: format!(
                "Apple Silicon Metal UMA ({:.1}GB 内存, 可用 {:.1}GB, 模型 {:.2}GB, {}层)",
                total_mem_gb, usable_mem, model_size_gb, total_layers
            ),
        };

        Self::solve_plan(resources, model, plan, backend)
    }

    /// 【集成显卡 / 核显 iGPU 共享显存池】
    fn igpu_params(
        resources: &SystemResources,
        model: &ModelInfo,
        vram_mb: u64,
        backend: &str,
    ) -> EngineParams {
        let vram_gb = vram_mb as f64 / 1024.0;
        let total_ram_gb = resources.memory.total_gb();
        let model_size_gb = model.effective_size_gb();
        let total_layers = model.effective_layers();

        let usable_vram = (3.5_f64.max(total_ram_gb * 0.45)).min(1.8_f64.max(vram_gb * 0.7));
        let offload_ratio = if model_size_gb > 0.0 {
            usable_vram / model_size_gb
        } else {
            1.0
        };

        let initial_gpu_layers = if offload_ratio >= 0.85 || model_size_gb <= 2.0 {
            -1
        } else {
            let target = (total_layers as f64 * offload_ratio).floor() as i32;
            target.max(8).min(16)
        };

        let plan = BudgetPlan {
            pool: MemoryPoolKind::Igpu,
            usable_memory_gb: usable_vram,
            initial_gpu_layers,
            default_batch: (512, 256),
            supports_fa: false,
            base_compute_buf_gb: 0.6,
            description_prefix: format!(
                "集成显卡 iGPU (可用 {:.1}GB, 模型 {:.2}GB, {}层)",
                usable_vram, model_size_gb, total_layers
            ),
        };

        Self::solve_plan(resources, model, plan, backend)
    }

    /// 【独立显卡 dGPU 独立显存池】
    fn dgpu_params(
        resources: &SystemResources,
        model: &ModelInfo,
        vram_mb: u64,
        backend: &str,
    ) -> EngineParams {
        let vram_gb = vram_mb as f64 / 1024.0;
        let model_size_gb = model.effective_size_gb();
        let total_layers = model.effective_layers();

        let primary_gpu = resources.primary_gpu();
        let free_vram_gb = primary_gpu.and_then(|g| g.memory_free_gb());
        let usable_vram = (free_vram_gb.unwrap_or(vram_gb) - VRAM_SAFETY_RESERVE_GB).max(0.0);

        let offload_ratio = if model_size_gb > 0.0 {
            usable_vram / model_size_gb
        } else {
            1.0
        };

        let initial_gpu_layers = if offload_ratio >= 0.88 {
            -1
        } else {
            let target = (total_layers as f64 * offload_ratio).floor() as i32;
            if target >= 6 { target } else { 0 }
        };

        let default_batch = if vram_gb < 4.0 {
            (512u32, 256u32)
        } else if vram_gb < 16.0 {
            (1024u32, 256u32)
        } else {
            (2048u32, 512u32)
        };

        let gpu_name = primary_gpu.map(|g| g.name.as_str()).unwrap_or("");
        let supports_fa = crate::hardware::is_flash_attention_supported(backend, gpu_name);

        let base_compute_buf_gb = if model_size_gb <= 2.0 {
            0.5
        } else if model_size_gb <= 4.5 {
            0.75
        } else {
            COMPUTE_BUFFER_GB
        };

        let plan = BudgetPlan {
            pool: MemoryPoolKind::Dgpu,
            usable_memory_gb: usable_vram,
            initial_gpu_layers,
            default_batch,
            supports_fa,
            base_compute_buf_gb,
            description_prefix: format!(
                "独立显卡 dGPU ({:.1}GB VRAM, 可用 {:.1}GB, 模型 {:.2}GB, {}层)",
                vram_gb, usable_vram, model_size_gb, total_layers
            ),
        };

        Self::solve_plan(resources, model, plan, backend)
    }

    /// 计算安全的 CPU 线程数
    /// 调度方程：T_cpu = max(1, min(8, P_physical - 2))
    /// 保留 2 个核心给系统与前台渲染，线程数控制在 1~8 之间
    fn compute_threads(cpu: &crate::hardware::gpu_info::CpuInfo) -> u32 {
        let p = cpu.cores.max(1);
        (p as i32 - 2).clamp(1, 8) as u32
    }

    /// 解析 `FIREFLY_LLAMA_VERBOSE` 环境变量值：去空白后仅 `"1"` 或忽略大小写 `"true"` 启用
    pub(crate) fn parse_verbose_env_value(val: &str) -> bool {
        let trimmed = val.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    }

    /// 是否通过显式诊断环境变量开启 llama-server `--verbose`
    fn is_llama_verbose_enabled() -> bool {
        std::env::var("FIREFLY_LLAMA_VERBOSE")
            .ok()
            .map(|v| Self::parse_verbose_env_value(&v))
            .unwrap_or(false)
    }

    /// 将参数转换为 llama-server 命令行参数列表（生产默认禁用 --verbose，仅显式诊断开关启用）
    pub fn to_args(
        params: &EngineParams,
        port: u16,
        model_path: &str,
        model_alias: &str,
        model_info: Option<&ModelInfo>,
    ) -> Vec<String> {
        Self::to_args_with_profile_and_verbose(
            params,
            port,
            model_path,
            model_alias,
            model_info,
            None,
            Self::is_llama_verbose_enabled(),
        )
    }

    /// 单一来源参数覆盖入口：结合 `LaunchProfile` 生成无重复、无冲突的 llama-server CLI 参数列表
    pub fn to_args_with_profile(
        params: &EngineParams,
        port: u16,
        model_path: &str,
        model_alias: &str,
        model_info: Option<&ModelInfo>,
        launch_profile: Option<&LaunchProfile>,
    ) -> Vec<String> {
        Self::to_args_with_profile_and_verbose(
            params,
            port,
            model_path,
            model_alias,
            model_info,
            launch_profile,
            Self::is_llama_verbose_enabled(),
        )
    }

    /// 内部可测参数构造函数：显式传入 `verbose` 开关，避免单测污染进程级环境变量
    pub(crate) fn to_args_with_verbose(
        params: &EngineParams,
        port: u16,
        model_path: &str,
        model_alias: &str,
        model_info: Option<&ModelInfo>,
        verbose: bool,
    ) -> Vec<String> {
        Self::to_args_with_profile_and_verbose(
            params,
            port,
            model_path,
            model_alias,
            model_info,
            None,
            verbose,
        )
    }

    /// 单一来源参数覆盖内部核心实现：显式传入 `launch_profile` 与 `verbose`
    pub(crate) fn to_args_with_profile_and_verbose(
        params: &EngineParams,
        port: u16,
        model_path: &str,
        model_alias: &str,
        model_info: Option<&ModelInfo>,
        launch_profile: Option<&LaunchProfile>,
        verbose: bool,
    ) -> Vec<String> {
        let mut args = vec![
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--model".to_string(),
            model_path.to_string(),
        ];

        // 多模态投影器 --mmproj（双重互锁：模型明确为多模态 + 文件存在 + 用户未关闭识图 + 预算求解生效）
        let should_vision = params.effective_enable_vision && model_info.map(|i| i.is_multimodal && i.enable_vision).unwrap_or(true);
        if should_vision {
            if let Some(info) = model_info {
                if let Some(ref mmproj) = info.mmproj_path {
                    args.extend(["--mmproj".to_string(), mmproj.clone()]);
                }
            }
        }

        let flags = model_info.and_then(|i| i.server_flags.as_ref());
        let supports_alias = flags.map(|f| f.supports_alias).unwrap_or(true);

        let supports_device_none = model_info.and_then(|i| i.supports_device_none).unwrap_or(true);

        // ── 嵌入向量服务模式（WeMM-Embedding 等高维修正专用）──
        if model_info.map(|i| i.is_embedding).unwrap_or(false) {
            args.push("--embedding".to_string());
            args.extend([
                "--ctx-size".to_string(),
                params.ctx_size.to_string(),
            ]);
            if supports_alias {
                args.extend(["--alias".to_string(), model_alias.to_string()]);
            }
            Self::push_compute_args(&mut args, params, verbose, supports_device_none);
            return args;
        }

        // ── 语言模型（生成）模式 ──
        let should_draft = params.effective_enable_draft && model_info.map(|i| i.enable_draft).unwrap_or(true);
        if should_draft {
            if let Some(info) = model_info {
                // MTP / 常规草稿模型默认步数
                let draft_max = info.draft_max_tokens.unwrap_or(6);
                // DSpark 投机采样
                if let Some(ref dspark) = info.dspark_path {
                    // DSpark 草稿模型（openbmb/MiniCPM-V-4.7-1B-DSpark-gguf）采用块扩散 +
                    // 马尔可夫头架构。2026-10-20 用户实测调参：旧策略把 n-max 强制对齐
                    // 块大小 15，但草稿命中率仅 4%~21%、平均每次仅接受 2.4~4.15 个词
                    // （temp 0.7 常规对话场景）——第 4 个词之后猜错即整段作废，第 5~15
                    // 个候选纯属无效计算，白耗显卡算力。故取消 15 下限，透传用户配置，
                    // 缺省取甜点值 6：既覆盖实测平均命中长度，又砍掉后续无效草稿。
                    // 结构化/识图等低温场景（API 动态传 temperature≤0.3）命中率翻倍后，
                    // 可在模型参数抽屉内调高至 8。
                    let dspark_max = info.draft_max_tokens.unwrap_or(6);
                    args.extend([
                        "--model-draft".to_string(),
                        dspark.clone(),
                        "--spec-type".to_string(),
                        "draft-dspark".to_string(),
                        "--spec-draft-n-max".to_string(),
                        dspark_max.to_string(),
                        "--spec-draft-n-min".to_string(),
                        "0".to_string(),
                    ]);
                    // 草稿模型 GPU 层数显式化：DSpark 草稿模型仅约 438MB / 5 层，若依赖
                    // llama.cpp 的 auto 估算，长上下文显存吃紧时可能保守回退 CPU 导致推理
                    // 变慢。只要主模型存在任何 GPU 卸载（-1 全量或部分层数），草稿模型即
                    // 全量常驻显存（--gpu-layers-draft -1，别名 -ngld -1）；仅 CPU 模式跳过。
                    if !params.is_cpu_mode && params.gpu_layers != 0 {
                        args.extend(["--gpu-layers-draft".to_string(), "-1".to_string()]);
                    }
                    // 显存提示：开启投机采样后主模型与 DSpark 草稿模型会按 --ctx-size 各自
                    // 分配 KV 缓存（f16 精度下开销近似翻倍）。日常无需满载长上下文时，建议
                    // 下调 ctx-size（参照官方示例 8192 / 32768）以降低占用并加速批处理验证。
                    if params.ctx_size >= 65536 {
                        warn!(
                            ctx_size = params.ctx_size,
                            "DSpark 投机采样下主模型与草稿模型各按 --ctx-size 分配 KV 缓存（f16 精度近似双倍开销），显存吃紧时建议下调至 8192/32768"
                        );
                    }
                } else if let Some(ref draft) = info.draft_path {
                    // MTP / 常规 Draft
                    args.extend([
                        "--model-draft".to_string(),
                        draft.clone(),
                        "--spec-type".to_string(),
                        "draft-mtp".to_string(),
                        "--spec-draft-n-max".to_string(),
                        draft_max.to_string(),
                    ]);
                }
            }
        }

        // 单一来源上下文窗口 (--ctx-size) 与并发槽位 (--parallel)：强制满足 total_ctx >= parallel * 2048
        let raw_ctx_size = launch_profile
            .and_then(|p| p.ctx_size)
            .unwrap_or(params.ctx_size);
        let requested_parallel = launch_profile
            .and_then(|p| p.parallel)
            .or_else(|| model_info.and_then(|i| i.parallel))
            .unwrap_or(1);
        let max_allowed_ctx = if params.max_train_ctx > 0 {
            params.max_train_ctx
        } else {
            raw_ctx_size
        };
        let (effective_ctx_size, parallel_slots) = Self::clamp_total_ctx_and_parallel(
            raw_ctx_size,
            requested_parallel,
            max_allowed_ctx,
        );
        args.extend([
            "--ctx-size".to_string(),
            effective_ctx_size.to_string(),
        ]);
        if supports_alias {
            args.extend(["--alias".to_string(), model_alias.to_string()]);
        }

        // 单一来源 --jinja（若指定了 --chat-template-file 则强制启用 --jinja）
        let explicit_template_file = launch_profile
            .and_then(|p| p.chat_template_file.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let enable_jinja = if explicit_template_file.is_some() {
            true
        } else {
            launch_profile.and_then(|p| p.jinja).unwrap_or(true)
        };
        if enable_jinja {
            args.push("--jinja".to_string());
        }
        args.extend([
            "--no-context-shift".to_string(),
            "--load-mode".to_string(),
            "auto".to_string(),
        ]);

        // KV 缓存量化 (--cache-type-k, --cache-type-v)
        let cache_k = if !params.cache_type_k.is_empty() {
            &params.cache_type_k
        } else {
            model_info.and_then(|i| i.cache_type_k.as_deref()).unwrap_or("f16")
        };
        let cache_v = if !params.cache_type_v.is_empty() {
            &params.cache_type_v
        } else {
            model_info.and_then(|i| i.cache_type_v.as_deref()).unwrap_or("f16")
        };
        args.extend([
            "--cache-type-k".to_string(),
            cache_k.to_string(),
            "--cache-type-v".to_string(),
            cache_v.to_string(),
        ]);

        // 单一来源并发槽位 (--parallel)：已通过 total_ctx >= parallel * 2048 下限不变量夹紧
        args.extend([
            "--parallel".to_string(),
            parallel_slots.to_string(),
        ]);

        // 前缀 KV 缓存复用（仅对白名单模型且 llama-server 支持 --cache-reuse 时启用）
        if Self::is_cache_reuse_whitelisted(model_info) {
            args.extend([
                "--cache-reuse".to_string(),
                DEFAULT_CACHE_REUSE_TOKENS.to_string(),
            ]);
        }

        // 单一来源重复惩罚 (--repeat-penalty)，严禁并列追加冲突参数
        let rep_penalty = launch_profile
            .and_then(|p| p.repeat_penalty)
            .or_else(|| model_info.and_then(|i| i.repeat_penalty))
            .unwrap_or(1.1);
        args.extend([
            "--repeat-penalty".to_string(),
            format!("{:.2}", rep_penalty),
        ]);

        // 思考模式与聊天模板状态机
        let enable_thinking = model_info.map(|i| i.enable_thinking).unwrap_or(false);
        let is_minicpm5 = model_info.map(|i| i.is_minicpm5).unwrap_or(false);
        let is_nanbeige4 = model_info.map(|i| i.is_nanbeige4).unwrap_or(false);

        // 采样超参：LaunchProfile > 用户配置 > 模型架构回退
        let user_temp = launch_profile
            .and_then(|p| p.temp)
            .or_else(|| model_info.and_then(|i| i.temp));
        let user_top_p = launch_profile
            .and_then(|p| p.top_p)
            .or_else(|| model_info.and_then(|i| i.top_p));
        let user_top_k = model_info.and_then(|i| i.top_k);

        if !enable_thinking {
            // 【非思考模式】坚决使用 ChatML 组合拳抑制思考外溢
            let supports_reasoning = flags.map(|f| f.supports_reasoning).unwrap_or(true);
            let supports_format = flags.map(|f| f.supports_reasoning_format).unwrap_or(true);
            let supports_budget = flags.map(|f| f.supports_reasoning_budget).unwrap_or(true);

            if supports_reasoning {
                args.extend(["--reasoning".to_string(), "off".to_string()]);
            }
            if supports_format {
                args.extend(["--reasoning-format".to_string(), "none".to_string()]);
            }
            if supports_budget {
                args.extend(["--reasoning-budget".to_string(), "0".to_string()]);
            }

            let final_temp = user_temp.unwrap_or(0.7);
            let final_top_p = user_top_p.unwrap_or(0.95);
            args.extend([
                "--temp".to_string(),
                format!("{:.2}", final_temp),
                "--top-p".to_string(),
                format!("{:.2}", final_top_p),
            ]);

            if let Some(tk) = user_top_k {
                args.extend(["--top-k".to_string(), tk.to_string()]);
            }

            // 单一来源模板选择：若 LaunchProfile 显式提供 --chat-template-file，则互斥跳过内联 --chat-template
            if let Some(template_path) = explicit_template_file {
                args.extend([
                    "--chat-template-file".to_string(),
                    template_path.to_string(),
                ]);
            } else if is_minicpm5 {
                args.extend([
                    "--chat-template".to_string(),
                    "chatml".to_string(),
                ]);
            } else if is_nanbeige4 {
                args.extend([
                    "--chat-template".to_string(),
                    "{% for message in messages %}{{'<|im_start|>' + message['role'] + '\\n' + message['content'] + '<|im_end|>\\n'}}{% endfor %}".to_string(),
                ]);
            } else {
                args.extend([
                    "--chat-template".to_string(),
                    "{% for message in messages %}{{'<|im_start|>' + message['role'] + '\\n' + message['content'] + '<|im_end|>\\n'}}{% endfor %}{% if add_generation_prompt %}{{ '<|im_start|>assistant\\n' }}{% endif %}".to_string(),
                ]);
            }
        } else {
            // 【思考模式】按需注入宽容 Jinja 模板与思考预算
            let supports_budget = flags.map(|f| f.supports_reasoning_budget).unwrap_or(true);
            let supports_template_file = flags.map(|f| f.supports_chat_template_file).unwrap_or(true);

            if supports_budget {
                args.extend([
                    "--reasoning-budget".to_string(),
                    "1024".to_string(),
                ]);
            }

            let final_temp = user_temp.unwrap_or(0.9);
            let final_top_p = user_top_p.unwrap_or(0.95);
            args.extend([
                "--temp".to_string(),
                format!("{:.2}", final_temp),
                "--top-p".to_string(),
                format!("{:.2}", final_top_p),
            ]);

            if let Some(tk) = user_top_k {
                args.extend(["--top-k".to_string(), tk.to_string()]);
            }

            // 单一来源模板文件：LaunchProfile 优先于 ModelInfo.tolerant_template_path，严禁重复注入 --chat-template-file
            if let Some(template_path) = explicit_template_file {
                args.extend([
                    "--chat-template-file".to_string(),
                    template_path.to_string(),
                ]);
            } else if let Some(ref tolerant_path) = model_info.and_then(|i| i.tolerant_template_path.as_ref()) {
                if supports_template_file {
                    args.extend([
                        "--chat-template-file".to_string(),
                        tolerant_path.to_string(),
                    ]);
                }
            }
        }

        Self::push_compute_args(&mut args, params, verbose, supports_device_none);

        args
    }

    /// 追加「算力卸载 / 批处理」通用参数（语言模型与嵌入模型共用）
    fn push_compute_args(
        args: &mut Vec<String>,
        params: &EngineParams,
        verbose: bool,
        supports_device_none: bool,
    ) {
        // Flash Attention
        if params.flash_attention {
            args.extend(["-fa".to_string(), "auto".to_string()]);
        } else {
            args.extend(["-fa".to_string(), "off".to_string()]);
        }

        // 仅在显式开启诊断开关 FIREFLY_LLAMA_VERBOSE 时注入 --verbose，避免数据面 Prompt 污染 stderr 控制面
        if verbose {
            args.extend(["--verbose".to_string()]);
        }

        // GPU 层数（纯 CPU 模式优先传 --device none，若底层构建不支持则回退 -ngl 0）
        if params.is_cpu_mode || params.gpu_layers == 0 {
            if supports_device_none {
                args.extend(["--device".to_string(), "none".to_string()]);
                args.extend(["--n-gpu-layers".to_string(), "0".to_string()]);
            } else {
                args.extend(["-ngl".to_string(), "0".to_string()]);
            }
        } else {
            args.extend([
                "--n-gpu-layers".to_string(),
                params.gpu_layers.to_string(),
            ]);
        }

        // 批大小
        args.extend([
            "--batch-size".to_string(),
            params.batch_size.to_string(),
            "--ubatch-size".to_string(),
            params.ubatch_size.to_string(),
        ]);

        // CPU 线程数
        args.extend(["-t".to_string(), params.threads.to_string()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::gpu_info::*;

    fn make_resources_with_dgpu(vram_mb: u64) -> SystemResources {
        SystemResources {
            cpu: CpuInfo {
                model: "Test CPU".to_string(),
                cores: 8,
                threads: 16,
                speed_mhz: 3500,
                ..Default::default()
            },
            memory: MemoryInfo {
                total_mb: 32768,
                available_mb: 16384,
            },
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3060".to_string(),
                memory_mb: vram_mb,
                memory_free_mb: None,
                vendor: GpuVendor::Nvidia,
                is_integrated: false,
                supports_cuda: true,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Cuda,
        }
    }

    fn make_model(param_b: f64, size_gb: f64) -> ModelInfo {
        ModelInfo {
            param_b,
            size_gb,
            quantization: "Q4_K_M".to_string(),
            is_multimodal: false,
            enable_vision: true,
            enable_draft: true,
            draft_max_tokens: Some(5),
            context_window: None,
            recommended_ctx: None,
            force_gpu_layers: None,
            force_batch_size: None,
            force_ubatch_size: None,
            force_cpu: false,
            enable_thinking: false,
            is_minicpm5: false,
            is_nanbeige4: false,
            mmproj_path: None,
            mmproj_size_gb: None,
            dspark_path: None,
            draft_size_gb: None,
            draft_path: None,
            draft_gguf_meta: None,
            cache_type_k: None,
            cache_type_v: None,
            parallel: None,
            temp: None,
            top_p: None,
            top_k: None,
            repeat_penalty: None,
            is_embedding: false,
            gguf_meta: None,
            server_flags: None,
            supports_device_none: None,
            tolerant_template_path: None,
            is_downloaded: true,
        }
    }

    #[test]
    fn test_ubatch_never_exceeds_batch() {
        // 核心约束测试：ubatch 在任何情况下不得超过 batch
        let resources = make_resources_with_dgpu(12 * 1024); // 12GB VRAM
        let model = ModelInfo {
            force_ubatch_size: Some(9999), // 故意设置超大值
            ..make_model(7.0, 4.3)
        };
        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert!(
            params.ubatch_size <= params.batch_size,
            "ubatch_size ({}) 不得超过 batch_size ({})",
            params.ubatch_size,
            params.batch_size
        );
    }

    #[test]
    fn test_dgpu_88pct_threshold_full_offload() {
        // 独显：可用显存 >= 88% 模型体积时应全量卸载 (-ngl -1)
        let resources = make_resources_with_dgpu(12 * 1024); // 12GB
        let model = make_model(7.0, 4.3); // 4.3GB Q4_K_M 7B
        // usable = 12 - 0.8 = 11.2GB; offload = 11.2/4.3 ≈ 260% >> 88%
        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert_eq!(params.gpu_layers, -1, "大显存应全量卸载");
    }

    #[test]
    fn test_dgpu_small_vram_proportional_offload() {
        // 独显：4GB 显卡装 4.3GB 模型，应按比例卸载而非全量
        let resources = make_resources_with_dgpu(4 * 1024);
        let model = make_model(7.0, 4.3); // 4.3GB 模型
        // usable = 4.0 - 0.8 = 3.2GB; ratio = 3.2/4.3 ≈ 74% < 88%
        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert!(
            params.gpu_layers > 0 && params.gpu_layers < 32,
            "应按比例卸载 ({}层)",
            params.gpu_layers
        );
        assert!(!params.is_cpu_mode);
    }

    #[test]
    fn test_cpu_mode_batch_capped_at_128() {
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "CPU".to_string(),
                cores: 4,
                threads: 8,
                speed_mhz: 2000,
                ..Default::default()
            },
            memory: MemoryInfo {
                total_mb: 8192,
                available_mb: 4096,
            },
            gpus: vec![],
            best_acceleration_tier: AccelerationTier::Cpu,
        };
        let model = ModelInfo {
            force_cpu: true,
            force_batch_size: Some(512), // 超过限制
            ..make_model(1.5, 1.0)
        };
        let params = ParamBuilder::compute(&resources, &model, "cpu");
        assert!(params.batch_size <= 128, "CPU 模式 batch 不得超过 128");
        assert!(params.ubatch_size <= params.batch_size, "ubatch <= batch");
    }

    #[test]
    fn test_apple_silicon_full_offload() {
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Apple M2 Pro".to_string(),
                cores: 12,
                threads: 12,
                speed_mhz: 3500,
                ..Default::default()
            },
            memory: MemoryInfo {
                total_mb: 32 * 1024, // 32GB
                available_mb: 20 * 1024,
            },
            gpus: vec![GpuInfo {
                name: "Apple M2 Pro".to_string(),
                memory_mb: 16 * 1024, // UMA
                memory_free_mb: None,
                vendor: GpuVendor::Apple,
                is_integrated: true,
                supports_cuda: false,
                supports_vulkan: false,
                supports_hip: false,
                supports_metal: true,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Metal,
        };
        let model = make_model(7.0, 4.3);
        // usable = 32 - 3 = 29GB >> 4.3GB 模型 → 全量 GPU
        let params = ParamBuilder::compute(&resources, &model, "metal");
        assert_eq!(params.gpu_layers, -1, "Apple Silicon 应全量 GPU 卸载");
        assert!(params.flash_attention, "Apple Silicon 支持 Flash Attention");
    }

    #[test]
    fn test_igpu_capped_layers() {
        let resources = SystemResources {
            cpu: CpuInfo {
                model: "Intel Core i5-1235U".to_string(),
                cores: 10,
                threads: 12,
                speed_mhz: 3300,
                ..Default::default()
            },
            memory: MemoryInfo {
                total_mb: 16384,
                available_mb: 8192,
            },
            gpus: vec![GpuInfo {
                name: "Intel Iris Xe Graphics".to_string(),
                memory_mb: 2048, // 共享 2GB
                memory_free_mb: None,
                vendor: GpuVendor::Intel,
                is_integrated: true,
                supports_cuda: false,
                supports_vulkan: true,
                supports_hip: false,
                supports_metal: false,
                supports_sycl: false,
            }],
            best_acceleration_tier: AccelerationTier::Vulkan,
        };
        let model = make_model(7.0, 4.3);
        let params = ParamBuilder::compute(&resources, &model, "vulkan");
        // usable = min(3.5, max(1.8, 2.0 * 0.7)) = min(3.5, max(1.8, 1.4)) = min(3.5, 1.8) = 1.8GB
        // offload = 1.8 / 4.3 ≈ 41.8% < 85% → 动态卸载
        assert!(params.gpu_layers >= 8 && params.gpu_layers <= 16, "核显层数应在 8~16 层");
        assert!(!params.flash_attention, "Vulkan 不支持 Flash Attention");
    }

    #[test]
    fn test_to_args_with_thinking_suppression_and_dspark() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let mut model = make_model(7.0, 4.3);
        model.enable_thinking = false;
        model.dspark_path = Some("D:\\models\\dspark.gguf".to_string());

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        let args = ParamBuilder::to_args_with_verbose(&params, 38400, "D:\\models\\main.gguf", "test-model", Some(&model), false);

        // 验证推理抑制
        assert!(args.contains(&"--reasoning".to_string()));
        let r_idx = args.iter().position(|r| r == "--reasoning").unwrap();
        assert_eq!(args[r_idx + 1], "off");

        assert!(args.contains(&"--reasoning-format".to_string()));
        let rf_idx = args.iter().position(|r| r == "--reasoning-format").unwrap();
        assert_eq!(args[rf_idx + 1], "none");

        assert!(args.contains(&"--reasoning-budget".to_string()));
        let rb_idx = args.iter().position(|r| r == "--reasoning-budget").unwrap();
        assert_eq!(args[rb_idx + 1], "0");

        // 验证 DSpark
        assert!(args.contains(&"--spec-type".to_string()));
        let st_idx = args.iter().position(|r| r == "--spec-type").unwrap();
        assert_eq!(args[st_idx + 1], "draft-dspark");

        assert!(args.contains(&"--model-draft".to_string()));
        let md_idx = args.iter().position(|r| r == "--model-draft").unwrap();
        assert_eq!(args[md_idx + 1], "D:\\models\\dspark.gguf");

        // 生产默认禁用 --verbose，防止 Prompt 载荷与 per-token 调试流污染 stderr 控制面
        assert!(!args.contains(&"--verbose".to_string()));
    }

    #[test]
    fn test_verbose_flag_requires_explicit_opt_in() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let model = make_model(7.0, 4.3);
        let params = ParamBuilder::compute(&resources, &model, "cuda");

        let args_default = ParamBuilder::to_args_with_verbose(
            &params,
            38400,
            "D:\\models\\main.gguf",
            "test-model",
            Some(&model),
            false,
        );
        assert!(!args_default.contains(&"--verbose".to_string()));

        let args_verbose = ParamBuilder::to_args_with_verbose(
            &params,
            38400,
            "D:\\models\\main.gguf",
            "test-model",
            Some(&model),
            true,
        );
        assert!(args_verbose.contains(&"--verbose".to_string()));

        // 环境变量值解析（含空白裁剪与大小写不敏感）
        assert!(ParamBuilder::parse_verbose_env_value("1"));
        assert!(ParamBuilder::parse_verbose_env_value(" 1 "));
        assert!(ParamBuilder::parse_verbose_env_value("true"));
        assert!(ParamBuilder::parse_verbose_env_value(" TRUE "));
        assert!(!ParamBuilder::parse_verbose_env_value(""));
        assert!(!ParamBuilder::parse_verbose_env_value("0"));
        assert!(!ParamBuilder::parse_verbose_env_value("false"));
        assert!(!ParamBuilder::parse_verbose_env_value("yes"));
    }

    #[test]
    fn test_to_args_with_thinking_enabled() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let mut model = make_model(7.0, 4.3);
        model.enable_thinking = true;

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        let args = ParamBuilder::to_args(&params, 38400, "D:\\models\\main.gguf", "test-model", Some(&model));

        // 思考模式开启：不得注入推理抑制参数
        assert!(!args.contains(&"--reasoning".to_string()), "思考模式开启时不应注入 --reasoning off");
        assert!(!args.contains(&"--reasoning-format".to_string()), "思考模式开启时不应注入 --reasoning-format none");

        // 应注入思考预算（开启分支专属）
        assert!(args.contains(&"--reasoning-budget".to_string()));
        let rb_idx = args.iter().position(|r| r == "--reasoning-budget").unwrap();
        assert_eq!(args[rb_idx + 1], "1024");
    }

    #[test]
    fn test_to_args_with_embedding() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let mut model = make_model(2.0, 1.8);
        model.is_embedding = true;
        // 即便配置了语言模型专属项，嵌入模式也必须全部剔除
        model.enable_thinking = false;
        model.temp = Some(0.7);
        model.top_p = Some(0.95);
        model.top_k = Some(40);
        model.repeat_penalty = Some(1.1);
        model.parallel = Some(1);
        model.cache_type_k = Some("f16".to_string());
        model.cache_type_v = Some("f16".to_string());
        model.dspark_path = Some("D:\\models\\dspark.gguf".to_string());

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        let args = ParamBuilder::to_args(&params, 38400, "D:\\models\\wemm.gguf", "wemm-2b", Some(&model));

        // 必需：嵌入模式开关
        assert!(args.contains(&"--embedding".to_string()), "应该注入 --embedding 参数");

        // 必需：服务寻址 / 上下文 / 算力卸载 / 批处理
        for flag in [
            "--host", "--port", "--model", "--ctx-size", "--alias", "-fa",
            "--n-gpu-layers", "--batch-size", "--ubatch-size", "-t",
        ] {
            assert!(args.contains(&flag.to_string()), "嵌入模式应保留必要参数 {}", flag);
        }

        // 严禁：语言模型（生成）专属参数
        for forbidden in [
            "--jinja",
            "--chat-template",
            "--no-context-shift",
            "--load-mode",
            "--cache-type-k",
            "--cache-type-v",
            "--parallel",
            "--repeat-penalty",
            "--reasoning",
            "--reasoning-format",
            "--reasoning-budget",
            "--temp",
            "--top-p",
            "--top-k",
            "--model-draft",
            "--spec-type",
        ] {
            assert!(
                !args.contains(&forbidden.to_string()),
                "嵌入模式不得注入语言模型专属参数 {}",
                forbidden
            );
        }
    }

    #[test]
    fn test_to_args_language_mode_keeps_generation_params() {
        // 反向守卫：语言模型模式必须仍然保留对话/采样/推理抑制参数
        let resources = make_resources_with_dgpu(12 * 1024);
        let model = make_model(7.0, 4.3);

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        let args = ParamBuilder::to_args(&params, 38400, "D:\\models\\main.gguf", "test-model", Some(&model));

        assert!(!args.contains(&"--embedding".to_string()), "语言模型不得注入 --embedding");
        for flag in ["--jinja", "--chat-template", "--reasoning", "--temp", "--top-p"] {
            assert!(args.contains(&flag.to_string()), "语言模型模式应保留 {}", flag);
        }
    }

    #[test]
    fn test_to_args_non_multimodal_ignores_mmproj() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let mut model = make_model(7.0, 4.3);
        // 关键条件：模型不是多模态，但设置了投影模型路径（例如磁盘上下载了投影模型）
        model.is_multimodal = false;
        model.mmproj_path = Some("D:\\models\\mmproj.gguf".to_string());

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        let args = ParamBuilder::to_args(&params, 38400, "D:\\models\\text-only.gguf", "test-model", Some(&model));

        // 验证绝对不能注入 --mmproj 参数
        assert!(!args.contains(&"--mmproj".to_string()), "非多模态模型即使有投影文件也不应注入 --mmproj");

        // 当多模态模型且有投影路径时，才应该注入（修改模型能力标记后需重新求解参数）
        model.is_multimodal = true;
        let params_mm = ParamBuilder::compute(&resources, &model, "cuda");
        let args_mm = ParamBuilder::to_args(&params_mm, 38400, "D:\\models\\vl-model.gguf", "vl-model", Some(&model));
        assert!(args_mm.contains(&"--mmproj".to_string()), "多模态模型且存在投影文件时应注入 --mmproj");
    }

    #[test]
    fn test_to_args_respects_enable_vision_and_draft_interlocks() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let mut model = make_model(7.0, 4.3);
        model.is_multimodal = true;
        model.mmproj_path = Some("D:\\models\\mmproj.gguf".to_string());
        model.dspark_path = Some("D:\\models\\dspark.gguf".to_string());
        model.enable_vision = false; // 用户在高级选项中关闭识图以节约显存
        model.enable_draft = false;  // 用户关闭加速

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        let args_disabled = ParamBuilder::to_args(&params, 38400, "D:\\models\\main.gguf", "test-model", Some(&model));

        assert!(!args_disabled.contains(&"--mmproj".to_string()), "用户关闭识图后即使有投影文件也不应注入 --mmproj");
        assert!(!args_disabled.contains(&"--model-draft".to_string()), "用户关闭加速后即使有草稿文件也不应注入 --model-draft");

        // 重新开启并自定义步数（2026-10-20 起 DSpark 取消 15 下限：用户值透传）
        model.enable_vision = true;
        model.enable_draft = true;
        model.draft_max_tokens = Some(7);
        let params_enabled = ParamBuilder::compute(&resources, &model, "cuda");
        let args_enabled = ParamBuilder::to_args(&params_enabled, 38400, "D:\\models\\main.gguf", "test-model", Some(&model));

        assert!(args_enabled.contains(&"--mmproj".to_string()), "用户开启识图后应注入 --mmproj");
        assert!(args_enabled.contains(&"--model-draft".to_string()), "用户开启加速后应注入 --model-draft");
        let nmax_idx = args_enabled.iter().position(|r| r == "--spec-draft-n-max").unwrap();
        assert_eq!(args_enabled[nmax_idx + 1], "7", "DSpark n-max 低于 15 时应透传用户配置");
        let ngld_idx = args_enabled.iter().position(|r| r == "--gpu-layers-draft").unwrap();
        assert_eq!(args_enabled[ngld_idx + 1], "-1", "GPU 模式下草稿模型应显式全量常驻显存（-1）");

        // 用户配置更高时透传
        model.draft_max_tokens = Some(20);
        let args_higher = ParamBuilder::to_args(&params_enabled, 38400, "D:\\models\\main.gguf", "test-model", Some(&model));
        let nmax_idx2 = args_higher.iter().position(|r| r == "--spec-draft-n-max").unwrap();
        assert_eq!(args_higher[nmax_idx2 + 1], "20", "DSpark n-max 应透传用户配置");

        // 未配置时默认取甜点值 6（对齐草稿平均命中长度 2.4~4.15，砍掉 15 的无效猜测）
        model.draft_max_tokens = None;
        let args_default = ParamBuilder::to_args(&params_enabled, 38400, "D:\\models\\main.gguf", "test-model", Some(&model));
        let nmax_idx3 = args_default.iter().position(|r| r == "--spec-draft-n-max").unwrap();
        assert_eq!(args_default[nmax_idx3 + 1], "6", "DSpark 未配置 n-max 时应默认 6");
    }

    #[test]
    fn test_no_gguf_meta_ample_vram_keeps_full_offload() {
        let resources = make_resources_with_dgpu(12 * 1024);
        let mut model = make_model(7.0, 4.3);
        model.gguf_meta = None;

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert_eq!(params.gpu_layers, -1, "无 GGUF 元数据且显存充足时不得误触发 Step B1 覆写全量卸载 -1");
        assert_eq!(params.cache_type_k, "f16", "无 GGUF 元数据且显存充足时不得误触发 Step 0 精度降级");
    }

    #[test]
    fn test_no_gguf_meta_physical_deficit_triggers_degradation() {
        let resources = make_resources_with_dgpu(4 * 1024);
        let mut model = make_model(7.0, 5.5);
        model.gguf_meta = None;

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert_ne!(params.gpu_layers, -1, "无 GGUF 元数据但存在物理显存赤字时必须仍正常触发降级");
    }

    #[test]
    fn test_step_b1_zero_or_tiny_total_layers_keeps_full_offload_without_panic() {
        assert_eq!(
            ParamBuilder::decide_step_b1_layers(0, 0),
            StepB1Decision::KeepFullOffload,
            "total_layers == 0 时必须保持全量卸载 -1 且不 panic"
        );
        assert_eq!(
            ParamBuilder::decide_step_b1_layers(1, 0),
            StepB1Decision::KeepFullOffload,
            "total_layers <= min_partial_layers (1 <= 1) 时必须保持全量卸载 -1 且不 panic"
        );
        assert_eq!(
            ParamBuilder::decide_step_b1_layers(32, 70),
            StepB1Decision::KeepFullOffload,
            "ngl_partial >= total_layers 时必须保持全量卸载 -1"
        );
        assert_eq!(
            ParamBuilder::decide_step_b1_layers(32, 20),
            StepB1Decision::PartialOffload(20),
            "正常部分卸载层数应钳制在 [min_partial_layers, total_layers - 1]"
        );

        // 端到端验证：n_layer = 1 触发 KV 预算紧张时不 panic 且保持 -1
        let resources = make_resources_with_dgpu(6 * 1024);
        let mut model = make_model(1.0, 4.0);
        model.gguf_meta = Some(crate::engine::gguf_parser::GgufMetadata {
            n_layer: 1,
            n_kv_head: 64,
            head_dim: 256,
            train_ctx: 8192,
            ..Default::default()
        });
        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert_eq!(params.gpu_layers, -1, "极小层数模型在 Step B1 守卫下应保持全量卸载 -1");
    }

    #[test]
    fn test_minicpm5_2b_on_4gb_dgpu_gets_at_least_4096_ctx() {
        // 复现线上 MiniCPM5-2B-Q4_K_M（1.45 GiB, 42 层, 2 KV head, head_dim 128）在 4GB 独显场景：
        // 此前固定 1.0 GiB compute buffer + 2048 Pre-clamp 阈值会导致被压到 n_ctx=2048；
        // 按体量缩放计算缓冲（0.5 GiB）且收紧 4096 预算触发线后，应稳定全量卸载并获得 >= 4096 上下文。
        // 场景 A：3.61 GiB 空闲显存（usable ≈ 2.11 GiB），此前 1.0 GiB 固定缓冲会误判显存赤字；
        // 按体量缩放至 0.5 GiB 后，稳定全量 GPU 卸载且获得 >= 4096 上下文。
        let mut resources = make_resources_with_dgpu(4 * 1024);
        resources.gpus[0].memory_free_mb = Some(3700);

        let mut model = make_model(2.0, 1.45);
        model.is_minicpm5 = true;
        model.gguf_meta = Some(crate::engine::gguf_parser::GgufMetadata {
            arch: "llama".to_string(),
            n_layer: 42,
            n_head: Some(16),
            n_kv_head: 2,
            head_dim: 128,
            n_embd: Some(2048),
            train_ctx: 131072,
            ..Default::default()
        });

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert_eq!(params.gpu_layers, -1, "MiniCPM5-2B 在 3.61 GiB 空闲显存下应保持全量 GPU 卸载");
        assert!(
            params.ctx_size >= 4096,
            "MiniCPM5-2B 不应被误降级到 2048 上下文，实际 ctx_size={}",
            params.ctx_size
        );

        // 场景 B：3.51 GiB 空闲显存（KV 余量仅够 ~3072 tokens），应触发 4096 Pre-clamp 混合卸载而非落入 2048 窄缝
        resources.gpus[0].memory_free_mb = Some(3600);
        let params_tight = ParamBuilder::compute(&resources, &model, "cuda");
        assert!(
            params_tight.gpu_layers > 0 && !params_tight.is_cpu_mode,
            "窄余量下应平滑混合卸载而非切纯 CPU，实际 gpu_layers={}",
            params_tight.gpu_layers
        );
        assert!(
            params_tight.ctx_size >= 4096,
            "窄余量下必须锁定 >= 4096 上下文，实际 ctx_size={}",
            params_tight.ctx_size
        );
    }

    #[test]
    fn test_compact_kv_model_cpu_fallback_floors_at_4096_not_2048() {
        // 极端显存赤字切回纯 CPU 池时，紧凑 KV 小模型（q8_0 <= 64 KiB/token）仍保底 4096 ctx
        let mut resources = make_resources_with_dgpu(2 * 1024);
        resources.gpus[0].memory_free_mb = Some(1024);
        resources.memory.total_mb = 8192;
        resources.memory.available_mb = 3200; // 扣除 2.5G 预留后内存同样吃紧

        let mut model = make_model(2.0, 1.45);
        model.is_minicpm5 = true;
        model.gguf_meta = Some(crate::engine::gguf_parser::GgufMetadata {
            arch: "llama".to_string(),
            n_layer: 42,
            n_head: Some(16),
            n_kv_head: 2,
            head_dim: 128,
            n_embd: Some(2048),
            train_ctx: 131072,
            ..Default::default()
        });

        let params = ParamBuilder::compute(&resources, &model, "cuda");
        assert!(
            params.ctx_size >= 4096,
            "紧凑 KV 小模型即便回退 CPU 池也应保底 4096 ctx，实际 ctx_size={}",
            params.ctx_size
        );
    }

    #[test]
    fn test_launch_profile_single_source_override_no_duplicate_flags() {
        let resources = make_resources_with_dgpu(8 * 1024);
        let mut model = make_model(1.8, 1.35);
        model.repeat_penalty = Some(1.1);
        model.parallel = Some(4);
        model.context_window = Some(8192);
        model.gguf_meta = Some(crate::engine::GgufMetadata {
            arch: "qwen2".to_string(),
            n_layer: 24,
            n_head: Some(16),
            n_kv_head: 2,
            head_dim: 64,
            train_ctx: 32768,
            ..Default::default()
        });
        let params = ParamBuilder::compute(&resources, &model, "cuda");

        // 1. 字幕 Hy-MT3 启动档案：单一来源覆盖 --parallel 1 / --ctx-size 8192 / --repeat-penalty 1.05 / --jinja / --chat-template-file
        let subtitle_profile = LaunchProfile::subtitle_hymt3(
            "/models/hy-mt3/chat_template.jinja",
            None,
            vec![],
        );
        let args = ParamBuilder::to_args_with_profile_and_verbose(
            &params,
            38401,
            "/models/hy-mt3/hy-mt3-1.8b-q4_k_m.gguf",
            "Hy-MT3-1.8B",
            Some(&model),
            Some(&subtitle_profile),
            false,
        );

        let count_flag = |flag: &str| args.iter().filter(|a| a.as_str() == flag).count();
        let value_of = |flag: &str| {
            args.iter()
                .position(|a| a.as_str() == flag)
                .and_then(|idx| args.get(idx + 1))
                .map(String::as_str)
        };

        assert_eq!(count_flag("--repeat-penalty"), 1, "严禁产生重复 --repeat-penalty");
        assert_eq!(value_of("--repeat-penalty"), Some("1.05"));
        assert_eq!(count_flag("--parallel"), 1, "严禁产生重复 --parallel");
        assert_eq!(value_of("--parallel"), Some("1"));
        assert_eq!(count_flag("--ctx-size"), 1, "严禁产生重复 --ctx-size");
        assert_eq!(value_of("--ctx-size"), Some("8192"));
        assert_eq!(count_flag("--jinja"), 1, "必须显式携带单个 --jinja");
        assert_eq!(count_flag("--chat-template-file"), 1, "必须显式携带单个 --chat-template-file");
        assert_eq!(
            value_of("--chat-template-file"),
            Some("/models/hy-mt3/chat_template.jinja")
        );
        assert_eq!(
            count_flag("--chat-template"),
            0,
            "显式提供 --chat-template-file 时严禁同时注入内联 --chat-template"
        );

        // 2. 切回通用 LLM 基线档案：成对还原原模型参数集
        let baseline_profile = LaunchProfile::default();
        let restored_args = ParamBuilder::to_args_with_profile_and_verbose(
            &params,
            38401,
            "/models/general/qwen3-4b.gguf",
            "Qwen3-4B",
            Some(&model),
            Some(&baseline_profile),
            false,
        );
        let restored_count = |flag: &str| restored_args.iter().filter(|a| a.as_str() == flag).count();
        let restored_val = |flag: &str| {
            restored_args
                .iter()
                .position(|a| a.as_str() == flag)
                .and_then(|idx| restored_args.get(idx + 1))
                .map(String::as_str)
        };

        assert_eq!(restored_count("--repeat-penalty"), 1);
        assert_eq!(restored_val("--repeat-penalty"), Some("1.10"));
        assert_eq!(restored_val("--parallel"), Some("4"));
        assert_eq!(restored_count("--chat-template-file"), 0);
        assert_eq!(restored_count("--chat-template"), 1);
    }

    #[test]
    fn test_verify_launch_profile_aux_files_maps_missing_and_mismatch_to_model_aux_file_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tpl_path = dir.path().join("chat_template.jinja");
        let tok_path = dir.path().join("tokenizer.json");

        std::fs::write(&tpl_path, "{% for m in messages %}{{ m.content }}{% endfor %}").unwrap();
        std::fs::write(&tok_path, r#"{"version":"1.0"}"#).unwrap();

        let tpl_sha = compute_file_sha256_hex(&tpl_path).unwrap();
        let tok_sha = compute_file_sha256_hex(&tok_path).unwrap();

        // 1. 合法文件 + 正确 SHA-256 应通过
        let valid_profile = LaunchProfile::subtitle_hymt3(
            tpl_path.to_string_lossy().to_string(),
            Some(tpl_sha.clone()),
            vec![AuxFileSpec {
                path: tok_path.to_string_lossy().to_string(),
                expected_sha256: Some(tok_sha.clone()),
                role: "tokenizer".to_string(),
            }],
        );
        assert!(verify_launch_profile_aux_files(&valid_profile).is_ok());

        // 2. 模板 SHA-256 失配 -> model_aux_file_missing（非 model_corrupted）
        let bad_sha_profile = LaunchProfile::subtitle_hymt3(
            tpl_path.to_string_lossy().to_string(),
            Some("0000000000000000000000000000000000000000000000000000000000000000".to_string()),
            vec![],
        );
        let err = verify_launch_profile_aux_files(&bad_sha_profile).unwrap_err();
        assert_eq!(err.error_code(), "model_aux_file_missing");

        // 3. 缺失 tokenizer 辅助文件 -> model_aux_file_missing
        let missing_tok_profile = LaunchProfile::subtitle_hymt3(
            tpl_path.to_string_lossy().to_string(),
            Some(tpl_sha),
            vec![AuxFileSpec {
                path: dir.path().join("missing_tokenizer.json").to_string_lossy().to_string(),
                expected_sha256: None,
                role: "tokenizer".to_string(),
            }],
        );
        let err2 = verify_launch_profile_aux_files(&missing_tok_profile).unwrap_err();
        assert_eq!(err2.error_code(), "model_aux_file_missing");
    }

    #[test]
    fn test_ac1_sub_8b_default_ctx_8192_saves_over_1_2gb_kv_vram() {
        // 典型 < 8B 模型（如 7B Q4_K_M, 32 层, 8 KV heads, head_dim=128, f16 KV）
        let res = make_resources_with_dgpu(16 * 1024);
        let mut model = make_model(7.0, 4.3);
        let meta = crate::engine::gguf_parser::GgufMetadata {
            arch: "qwen2".to_string(),
            n_layer: 32,
            n_head: Some(32),
            n_kv_head: 8,
            head_dim: 128,
            train_ctx: 131072,
            ..Default::default()
        };
        model.gguf_meta = Some(meta.clone());

        let params = ParamBuilder::compute(&res, &model, "cuda");
        assert_eq!(params.ctx_size, DEFAULT_RECOMMENDED_CTX_PER_SLOT);
        assert_eq!(params.effective_parallel(1), 1);

        // 对比 65536 基线与当前默认 ctx_size 的 KV 缓存显存占用
        let kv_per_token =
            ParamBuilder::compute_kv_cache_bytes_per_token(&meta, "f16", "f16", 32) as f64;
        let baseline_65k_gb = (kv_per_token * 65536.0) / (1024.0 * 1024.0 * 1024.0);
        let tuned_8k_gb = (kv_per_token * params.ctx_size as f64) / (1024.0 * 1024.0 * 1024.0);
        let saved_gb = baseline_65k_gb - tuned_8k_gb;
        assert!(
            saved_gb >= 1.2,
            "AC-1: <8B 模型默认启动 KV 显存节省必须 >= 1.2 GB (baseline={:.2} GB, tuned={:.2} GB, saved={:.2} GB)",
            baseline_65k_gb,
            tuned_8k_gb,
            saved_gb
        );
    }

    #[test]
    fn test_parallel_slot_lower_bound_reduces_parallel_before_clamping_ctx() {
        // 1. 预算 4096、parallel=4 时，应优先降 parallel 到 2，确保每槽 >= 2048
        let (ctx, par) = ParamBuilder::clamp_total_ctx_and_parallel(4096, 4, 65536);
        assert_eq!(par, 2);
        assert_eq!(ctx, 4096);
        assert!(ctx >= par * MIN_CTX_PER_SLOT);

        // 2. 预算 1024、parallel=4 时，先降 parallel 到 1，再向上夹紧至 MIN_CTX_PER_SLOT (2048)
        let (ctx_min, par_min) = ParamBuilder::clamp_total_ctx_and_parallel(1024, 4, 65536);
        assert_eq!(par_min, 1);
        assert_eq!(ctx_min, MIN_CTX_PER_SLOT);

        // 3. 预算充裕时保持原 parallel 与 total_ctx
        let (ctx_ok, par_ok) = ParamBuilder::clamp_total_ctx_and_parallel(32768, 4, 65536);
        assert_eq!(par_ok, 4);
        assert_eq!(ctx_ok, 32768);
    }

    #[test]
    fn test_set_context_size_explicit_override_and_zero_reset() {
        let res = make_resources_with_dgpu(24 * 1024);
        let mut model = make_model(7.0, 4.3);
        model.gguf_meta = Some(crate::engine::gguf_parser::GgufMetadata {
            arch: "qwen2".to_string(),
            n_layer: 28,
            n_head: Some(28),
            n_kv_head: 4,
            head_dim: 128,
            train_ctx: 131072,
            ..Default::default()
        });

        // 显式 setContextSize = 32768
        model.context_window = Some(32768);
        let override_params = ParamBuilder::compute(&res, &model, "cuda");
        assert_eq!(override_params.ctx_size, 32768);

        // 重置为 None（或 0 过滤后）恢复默认 8192
        model.context_window = None;
        let reset_params = ParamBuilder::compute(&res, &model, "cuda");
        assert_eq!(reset_params.ctx_size, DEFAULT_RECOMMENDED_CTX_PER_SLOT);
    }

    #[test]
    fn test_long_document_handling_chunk_expand_and_zero_poison_terminal_skip() {
        // 1. 文档在当前窗口内直接通过
        assert_eq!(
            ParamBuilder::plan_long_document_handling(6000, 8192, 65536, 131072, true),
            LongDocHandlingDecision::FitInWindow {
                estimated_tokens: 6000,
                slot_ctx: 8192,
            }
        );

        // 2. 文档 > 8192 但可切片在 MAX_LONG_DOC_CHUNKS 内 -> Chunk
        let chunk_decision =
            ParamBuilder::plan_long_document_handling(20_000, 8192, 65536, 131072, true);
        match chunk_decision {
            LongDocHandlingDecision::Chunk {
                chunk_token_budget,
                chunk_count,
                ..
            } => {
                assert!(chunk_token_budget >= 1024);
                assert!(chunk_count > 1 && chunk_count <= MAX_LONG_DOC_CHUNKS);
            }
            other => panic!("expected Chunk, got {:?}", other),
        }

        // 3. 不允许分块但预算允许扩容 -> ExpandWindow
        let expand_decision =
            ParamBuilder::plan_long_document_handling(40_000, 8192, 65536, 131072, false);
        match expand_decision {
            LongDocHandlingDecision::ExpandWindow { target_ctx, .. } => {
                assert!(target_ctx >= 40_000 && target_ctx <= 65536);
            }
            other => panic!("expected ExpandWindow, got {:?}", other),
        }

        // 4. 超过模型最大训练上下文与切片上限 -> 零毒丸终态跳过，绝不无限重试
        let terminal =
            ParamBuilder::plan_long_document_handling(500_000, 8192, 16384, 16384, false);
        assert_eq!(
            terminal,
            LongDocHandlingDecision::TerminalSkip {
                estimated_tokens: 500_000,
                max_supported_ctx: 16384,
                reason_code: DOC_EXCEEDS_MAX_CONTEXT_TERMINAL,
                retryable: false,
                poison: false,
            }
        );
    }

    #[test]
    fn test_cache_reuse_whitelist_and_exclusions() {
        let mut qwen = make_model(7.0, 4.3);
        qwen.gguf_meta = Some(crate::engine::gguf_parser::GgufMetadata {
            arch: "qwen2".to_string(),
            n_layer: 28,
            n_kv_head: 4,
            head_dim: 128,
            train_ctx: 32768,
            ..Default::default()
        });
        assert!(ParamBuilder::is_cache_reuse_whitelisted(Some(&qwen)));

        // Embedding 模型排除
        let mut emb = qwen.clone();
        emb.is_embedding = true;
        assert!(!ParamBuilder::is_cache_reuse_whitelisted(Some(&emb)));

        // 多模态 VL 模型排除
        let mut vl = qwen.clone();
        vl.is_multimodal = true;
        assert!(!ParamBuilder::is_cache_reuse_whitelisted(Some(&vl)));

        // Mamba / 混合架构排除
        let mut mamba = qwen.clone();
        mamba.gguf_meta.as_mut().unwrap().arch = "mamba2".to_string();
        assert!(!ParamBuilder::is_cache_reuse_whitelisted(Some(&mamba)));

        // server_flags 明确不支持 --cache-reuse 时排除
        let mut no_flag = qwen.clone();
        no_flag.server_flags = Some(crate::engine::flag_detector::ServerFeatureFlags {
            supports_cache_reuse: false,
            ..Default::default()
        });
        assert!(!ParamBuilder::is_cache_reuse_whitelisted(Some(&no_flag)));

        // 生成命令行参数包含 --cache-reuse 256
        let res = make_resources_with_dgpu(16 * 1024);
        let params = ParamBuilder::compute(&res, &qwen, "cuda");
        let args = ParamBuilder::to_args(&params, 38401, "/models/qwen2.gguf", "qwen2", Some(&qwen));
        let pos = args
            .iter()
            .position(|a| a == "--cache-reuse")
            .expect("should emit --cache-reuse");
        assert_eq!(args.get(pos + 1).map(String::as_str), Some("256"));
    }

    #[test]
    fn test_cpu_embedding_args_device_none_with_ngl_0_fallback() {
        let args_with_device = ParamBuilder::build_cpu_embedding_args(
            38402,
            "/models/bge-m3.gguf",
            "bge-m3",
            2048,
            4,
            true,
        );
        assert!(args_with_device.windows(2).any(|w| w == ["--device", "none"]));
        assert!(args_with_device.windows(2).any(|w| w == ["--n-gpu-layers", "0"]));
        assert!(args_with_device.iter().any(|a| a == "--embedding"));

        let args_fallback = ParamBuilder::build_cpu_embedding_args(
            38402,
            "/models/bge-m3.gguf",
            "bge-m3",
            2048,
            4,
            false,
        );
        assert!(!args_fallback.iter().any(|a| a == "--device"));
        assert!(args_fallback.windows(2).any(|w| w == ["-ngl", "0"]));
    }

    #[test]
    fn test_dspark_vs_draft_path_mutually_exclusive_flags() {
        let res = make_resources_with_dgpu(24 * 1024);
        let mut model = make_model(7.0, 4.3);
        model.draft_path = Some("/models/qwen-0.5b-draft.gguf".to_string());
        model.dspark_path = None;
        let params = ParamBuilder::compute(&res, &model, "cuda");
        let args = ParamBuilder::to_args(&params, 38401, "/models/qwen-7b.gguf", "qwen-7b", Some(&model));
        assert!(args.windows(2).any(|w| w == ["--model-draft", "/models/qwen-0.5b-draft.gguf"]));
        assert!(args.windows(2).any(|w| w == ["--spec-type", "draft-mtp"]));

        model.dspark_path = Some("/models/qwen-dspark.gguf".to_string());
        model.draft_path = None;
        let args_dspark =
            ParamBuilder::to_args(&params, 38401, "/models/qwen-7b.gguf", "qwen-7b", Some(&model));
        assert!(args_dspark
            .windows(2)
            .any(|w| w == ["--model-draft", "/models/qwen-dspark.gguf"]));
        assert!(args_dspark
            .windows(2)
            .any(|w| w == ["--spec-type", "draft-dspark"]));
    }
}
