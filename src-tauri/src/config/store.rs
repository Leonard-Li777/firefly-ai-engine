// config/store.rs
// 独立配置持久化（严禁使用主程序 AppData 目录）
// 配置路径：%APPDATA%/firefly-ai-engine/config.json

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tracing::{debug, warn};

/// 引擎配置（全部字段均有默认值）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// 模型存储目录（用户可自定义）
    #[serde(default = "default_models_dir")]
    pub models_dir: PathBuf,

    /// 是否强制 CPU 模式
    #[serde(default)]
    pub force_cpu: bool,

    /// 是否启用模型思考模式（关闭时启动参数注入推理抑制；开启时注入思考推荐参数）
    #[serde(default)]
    pub enable_thinking: bool,

    /// 服务基准端口（38400~38419 滑动探测）
    #[serde(default = "default_port")]
    pub base_port: u16,

    /// 启动时是否静默（不显示主窗口）
    #[serde(default = "default_silent")]
    pub silent: bool,

    /// 是否常驻后台（主程序退出时不退出）
    #[serde(default)]
    pub background_persist: bool,

    /// 用户自定义 GPU 层数（None = 自动计算）
    #[serde(default)]
    pub custom_gpu_layers: Option<i32>,

    /// 用户自定义上下文长度（None = 自动）
    #[serde(default)]
    pub custom_context_window: Option<u32>,

    /// 当前选中的模型文件路径（已由 active_language_model / active_embedding_model 替代）
    #[serde(default)]
    pub selected_model_path: Option<PathBuf>,

    /// 当前选中的主语言模型标识（model_id 或 model_key）
    #[serde(default)]
    pub active_language_model: Option<String>,

    /// 当前选中的嵌入向量模型标识（如 WeMM-Embedding 2B）
    #[serde(default)]
    pub active_embedding_model: Option<String>,

    /// 当前使用的加速后端（None = 自动选择）
    #[serde(default)]
    pub preferred_backend: Option<String>,

    /// 模型专属自定义启动参数映射表（key 为模型唯一标识，如 model ID 或模型名）
    #[serde(default)]
    pub model_custom_params: std::collections::HashMap<String, ModelCustomParams>,

    /// 用户自由添加的自定义模型列表（URL 嗅探后持久化，key 为下载 ID）
    #[serde(default)]
    pub custom_models: Vec<CustomModelEntry>,

    /// 用户界面语言偏好（规范化后的 10 语种代码，如 "zh-CN" / "en-US"；None 或空串默认优先 zh-CN）
    #[serde(default, deserialize_with = "deserialize_optional_non_empty_string")]
    pub language: Option<String>,

    /// 数据目录（由系统设置，不可用户修改）
    #[serde(skip)]
    pub data_dir: PathBuf,
}

fn deserialize_optional_non_empty_string<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(opt.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

impl EngineConfig {
    /// 持久化当前配置到磁盘 config.json
    pub fn save_to_disk(&self) -> Result<()> {
        let store = ConfigStore::new(self.data_dir.clone());
        store.save(self)
    }
}

/// 每个模型的专属运行时参数（支持保存至 config.json）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCustomParams {
    /// GPU 卸载层数（-1 为全量，0 为纯 CPU）
    #[serde(default = "default_gpu_layers")]
    pub n_gpu_layers: i32,
    /// CPU 推理物理线程数
    #[serde(default = "default_threads")]
    pub threads: u32,
    /// 上下文长度 (tokens)
    #[serde(default = "default_ctx_size")]
    pub ctx_size: u32,
    /// 批处理 Batch Size
    #[serde(default = "default_batch_size")]
    pub batch_size: u32,
    /// 微批处理 Ubatch Size (严格 <= batch_size)
    #[serde(default = "default_ubatch_size")]
    pub ubatch_size: u32,
    /// KV 缓存 Key 量化类型 ("f16" | "q8_0" | "q4_0")
    #[serde(default = "default_cache_type")]
    pub cache_type_k: String,
    /// KV 缓存 Value 量化类型 ("f16" | "q8_0" | "q4_0")
    #[serde(default = "default_cache_type")]
    pub cache_type_v: String,
    /// 并发槽位数
    #[serde(default = "default_parallel")]
    pub parallel: u32,
    /// 温度超参 (0.0 ~ 2.0)
    #[serde(default = "default_temp")]
    pub temp: f64,
    /// Top-P 采样 (0.0 ~ 1.0)
    #[serde(default = "default_top_p")]
    pub top_p: f64,
    /// Top-K 采样 (1 ~ 100)
    #[serde(default = "default_top_k")]
    pub top_k: u32,
    /// 重复惩罚 (1.0 ~ 2.0)
    #[serde(default = "default_repeat_penalty")]
    pub repeat_penalty: f64,

    /// 是否加载识图多模态投影（默认 true）
    #[serde(default = "default_enable_vision", rename = "enableVision", alias = "enable_vision", alias = "enableMmproj", alias = "enable_mmproj")]
    pub enable_vision: Option<bool>,
    /// 是否加载投机加速草稿模型（默认 true）
    #[serde(default = "default_enable_draft", rename = "enableDraft", alias = "enable_draft")]
    pub enable_draft: Option<bool>,
    /// 投机预测最大步数（默认 6——DSpark 甜点值，范围 1~8）
    #[serde(default = "default_draft_max_tokens", rename = "draftMaxTokens", alias = "draft_max_tokens")]
    pub draft_max_tokens: Option<u32>,
}

/// 用户自由添加的自定义模型条目（URL 嗅探结果持久化至 config.json）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CustomModelEntry {
    /// 下载标识（org/repo:QUANT 或 org/repo:文件名.gguf），同时作为列表 id
    pub id: String,
    /// 展示名称（从仓库名/文件名推导）
    pub name: String,
    /// 作者（仓库 org 段）
    #[serde(default)]
    pub author: Option<String>,
    /// 下载来源："huggingface" | "modelscope"
    pub source: String,
    /// 标准化量化标识（从文件名提取，探测失败为 None）
    #[serde(default)]
    pub quant: Option<String>,
    /// 主模型文件名
    pub file_name: String,
    /// 直接下载（resolve）URL，嗅探与下载兜底用
    pub resolve_url: String,
    /// 主模型文件大小（字节，HEAD 探测失败为 None）
    #[serde(default)]
    pub main_file_size: Option<u64>,
    /// 同目录最小投影（mmproj）文件名（未探测到为 None）
    #[serde(default)]
    pub mmproj_file_name: Option<String>,
    /// 投影文件大小（字节）
    #[serde(default)]
    pub mmproj_file_size: Option<u64>,
    /// 合计大小 totalSize = 主模型 + 投影（任一缺失时仅为可得部分）
    #[serde(default)]
    pub total_size: Option<u64>,
}

fn default_gpu_layers() -> i32 { 24 }
fn default_threads() -> u32 { 8 }
fn default_ctx_size() -> u32 { 4096 }
fn default_batch_size() -> u32 { 512 }
fn default_ubatch_size() -> u32 { 256 }
fn default_cache_type() -> String { "f16".to_string() }
fn default_parallel() -> u32 { 1 }
fn default_temp() -> f64 { 0.7 }
fn default_top_p() -> f64 { 0.95 }
fn default_top_k() -> u32 { 40 }
fn default_repeat_penalty() -> f64 { 1.1 }
fn default_enable_vision() -> Option<bool> { Some(true) }
fn default_enable_draft() -> Option<bool> { Some(true) }
fn default_draft_max_tokens() -> Option<u32> { Some(6) }

impl Default for ModelCustomParams {
    fn default() -> Self {
        Self {
            n_gpu_layers: default_gpu_layers(),
            threads: default_threads(),
            ctx_size: default_ctx_size(),
            batch_size: default_batch_size(),
            ubatch_size: default_ubatch_size(),
            cache_type_k: default_cache_type(),
            cache_type_v: default_cache_type(),
            parallel: default_parallel(),
            temp: default_temp(),
            top_p: default_top_p(),
            top_k: default_top_k(),
            repeat_penalty: default_repeat_penalty(),
            enable_vision: default_enable_vision(),
            enable_draft: default_enable_draft(),
            draft_max_tokens: default_draft_max_tokens(),
        }
    }
}

fn default_models_dir() -> PathBuf {
    PathBuf::from("models")
}

fn default_port() -> u16 {
    38400
}

fn default_silent() -> bool {
    false
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            models_dir: default_models_dir(),
            force_cpu: false,
            enable_thinking: false,
            base_port: default_port(),
            silent: false,
            background_persist: false,
            custom_gpu_layers: None,
            custom_context_window: None,
            selected_model_path: None,
            active_language_model: None,
            active_embedding_model: None,
            preferred_backend: None,
            model_custom_params: std::collections::HashMap::new(),
            custom_models: Vec::new(),
            language: None,
            data_dir: PathBuf::new(),
        }
    }
}

/// 配置存储（独立 AppData 目录）
pub struct ConfigStore {
    /// 配置文件路径
    config_path: PathBuf,
}


/// 检查并执行历史废弃模型（如 LFM2.5）向最新推荐模型（Qwen2.5-1.5B-Instruct）的平滑重定向迁移
pub fn migrate_deprecated_models(config: &mut EngineConfig) -> bool {
    let mut modified = false;
    let target_replacement = "Qwen/Qwen2.5-1.5B-Instruct-GGUF:Q4_K_M".to_string();

    // 1. active_language_model
    if let Some(ref lang) = config.active_language_model {
        let lower = lang.to_lowercase();
        if lower.contains("lfm2.5") || lower.contains("lfm2_5") || lower.contains("lfm-2.5") {
            debug!("[配置平滑迁移] 检测到历史废弃模型 active_language_model: {}，自动重定向至推荐模型: {}", lang, target_replacement);
            config.active_language_model = Some(target_replacement.clone());
            modified = true;
        }
    }

    // 2. 历史兼容字段 selected_model_path
    if let Some(ref path) = config.selected_model_path {
        let p_str = path.to_string_lossy().to_lowercase();
        if p_str.contains("lfm2.5") || p_str.contains("lfm2_5") || p_str.contains("lfm-2.5") {
            debug!("[配置平滑迁移] 检测到历史废弃模型 selected_model_path: {:?}，自动清理重定向", path);
            config.selected_model_path = None;
            if config.active_language_model.is_none() {
                config.active_language_model = Some(target_replacement.clone());
            }
            modified = true;
        }
    }

    // 3. model_custom_params 哈希表的全部键名扫描
    let keys: Vec<String> = config.model_custom_params.keys().cloned().collect();
    for key in keys {
        let lower = key.to_lowercase();
        if lower.contains("lfm2.5") || lower.contains("lfm2_5") || lower.contains("lfm-2.5") {
            if let Some(params) = config.model_custom_params.remove(&key) {
                debug!("[配置平滑迁移] 迁移历史废弃模型自定义参数 key: {} -> {}", key, target_replacement);
                config.model_custom_params.insert(target_replacement.clone(), params);
                modified = true;
            }
        }
    }

    modified
}

impl ConfigStore {
    /// 初始化配置存储
    /// data_dir：Tauri app_data_dir()（产品名 = "firefly-ai-engine"）
    pub fn new(data_dir: PathBuf) -> Self {
        let config_path = data_dir.join("config.json");
        ConfigStore { config_path }
    }

    /// 加载配置（不存在则返回默认值）
    pub fn load(&self) -> Result<EngineConfig> {
        if !self.config_path.exists() {
            debug!("配置文件不存在，使用默认配置: {:?}", self.config_path);
            return Ok(self.default_config());
        }

        let content = std::fs::read_to_string(&self.config_path)
            .context("读取配置文件失败")?;

        let mut config: EngineConfig = serde_json::from_str(&content)
            .unwrap_or_else(|e| {
                warn!("解析配置文件失败，使用默认配置: {}", e);
                self.default_config()
            });

        // 确保 models_dir 是绝对路径
        let data_dir = self.config_path.parent().unwrap().to_path_buf();
        config.data_dir = data_dir.clone();
        if config.models_dir.is_relative() {
            config.models_dir = data_dir.join(&config.models_dir);
        }

        // 启动期存量配置自动平滑迁移重定向 (LFM2.5 -> Qwen2.5-1.5B)
        if migrate_deprecated_models(&mut config) {
            debug!("[配置平滑迁移] 存量老旧模型配置已自动迁移，正在写回持久化配置");
            let _ = self.save(&config);
        }

        debug!("加载配置成功: models_dir={:?}", config.models_dir);
        Ok(config)
    }

    /// 原子保存配置（先写同目录临时文件再 rename 替换，避免半写损坏）
    pub fn save(&self, config: &EngineConfig) -> Result<()> {
        // 确保目录存在
        let parent = self
            .config_path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("配置路径缺少父目录: {:?}", self.config_path))?;
        std::fs::create_dir_all(parent).context("创建配置目录失败")?;

        let content = serde_json::to_string_pretty(config)
            .context("序列化配置失败")?;

        let tmp_name = format!(
            ".config.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let tmp_path = parent.join(tmp_name);
        std::fs::write(&tmp_path, content).context("写入临时配置文件失败")?;
        if let Err(e) = std::fs::rename(&tmp_path, &self.config_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e).context("原子替换配置文件失败");
        }

        debug!("配置已保存: {:?}", self.config_path);
        Ok(())
    }

    /// 默认配置（数据目录下），供外部在 load 失败时获取带正确 data_dir 的默认值
    pub fn default_config_pub(&self) -> EngineConfig {
        self.default_config()
    }

    /// 默认配置（数据目录下）
    fn default_config(&self) -> EngineConfig {
        let data_dir = self.config_path.parent().unwrap().to_path_buf();
        EngineConfig {
            models_dir: data_dir.join("models"),
            data_dir: data_dir.clone(),
            ..EngineConfig::default()
        }
    }
}

/// 在 `base_port..=(base_port + range - 1)` 范围内执行 `bind-first` 原子滑动绑定：
/// 直接顺序调用 `TcpListener::bind`，返回首个成功的 `(TcpListener, actual_port)`，
/// 消除「先 bind 探测再释放、后再正式 bind」的 TOCTOU 竞态窗口。
pub async fn bind_first_available_port(
    base_port: u16,
    range: u16,
) -> Result<(tokio::net::TcpListener, u16)> {
    if range == 0 {
        anyhow::bail!("端口滑动范围不能为 0 (base_port={})", base_port);
    }
    let end_port = base_port.saturating_add(range - 1);
    let mut last_err: Option<std::io::Error> = None;

    for port in base_port..=end_port {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                debug!("bind-first 成功绑定端口: {}", port);
                return Ok((listener, port));
            }
            Err(e) => {
                warn!("端口 {} 绑定失败，尝试下一个: {}", port, e);
                last_err = Some(e);
            }
        }
    }

    Err(anyhow::anyhow!(
        "端口范围 {}..={} 均绑定失败: {}",
        base_port,
        end_port,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

/// 查找 38400~38419 范围内第一个可用端口（供子进程命令行 --port 参数使用）
pub async fn find_available_port(base: u16) -> u16 {
    for port in base..=(base + 19) {
        if is_port_available(port).await {
            debug!("找到可用端口: {}", port);
            return port;
        }
        warn!("端口 {} 已占用，尝试下一个", port);
    }
    warn!("38400~38419 均已占用，使用基准端口 {}", base);
    base
}

/// 检测端口是否可用
async fn is_port_available(port: u16) -> bool {
    tokio::net::TcpListener::bind(format!("127.0.0.1:{}", port))
        .await
        .is_ok()
}
