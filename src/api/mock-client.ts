import {
  EngineStatusResponse,
  EngineItem,
  ModelItem,
  DownloadProgressEvent,
  DownloadTaskSummary,
  RuntimeParams,
  ModelParamsResponse,
  StartModelDownloadOptions,
  UiIntentConsumeResponse,
  EngineLogsQueryOptions,
  EngineLogsResponse,
  LogEntry
} from './types'
import { IEngineApiClient } from './client'
import { modelMetadataService } from '../lib/model-metadata-service'
import { i18nScope } from '../languages'
import type { SupportedLanguage } from '../lib/language'

import { resolveToAbsolutePath } from '../lib/path-utils'
import { LlamaCommandBuilder } from '../lib/command-builder'

const INITIAL_ENGINES: EngineItem[] = [
  {
    id: 'cuda134',
    name: 'CUDA 13.4',
    backend: 'cuda', // 后端标识
    matchType: 'best',
    matchText: '最新最佳',
    performance: '可发挥显卡 100% 硬件性能（需最新驱动）',
    isCurrent: false,
    isInstalled: false,
    downloadSizeMb: 480,
    driverCompliant: false, // 模拟 CUDA 13 驱动版本不足，需升级显卡驱动
    driverUpdateUrl: 'https://www.nvidia.cn/Download/index.aspx'
  },
  {
    id: 'cuda',
    name: 'CUDA 12.4',
    backend: 'cuda',
    matchType: 'best',
    matchText: '最佳匹配',
    performance: '可发挥显卡 95% 硬件性能',
    isCurrent: false,
    isInstalled: false, // 初始未安装，触发【下载引擎】
    downloadSizeMb: 450,
    driverCompliant: true
  },
  {
    id: 'vulkan',
    name: 'Vulkan',
    backend: 'vulkan',
    matchType: 'compatible',
    matchText: '兼容模式',
    performance: '硬件兼容性较好，可发挥显卡 70% 硬件性能',
    isCurrent: true,
    isInstalled: true,
    driverCompliant: true
  },
  {
    id: 'cpu',
    name: 'CPU (AVX2)',
    backend: 'cpu',
    matchType: 'fallback',
    matchText: '保底',
    performance: '无显卡方案，纯 CPU 保底（AVX2 深度优化）',
    isCurrent: false,
    isInstalled: true,
    driverCompliant: true
  }
]

const INITIAL_MODELS: ModelItem[] = [
  {
    id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
    name: 'Qwen 3.5 0.8B (轻量识图)',
    author: 'unsloth',
    source: 'modelscope',
    quant: 'Q4_K_XL',
    fileSize: 558000000,
    params: '0.8B',
    description: '极速轻量文本模型，适合低配及 CPU 环境，中文分析表现均衡。',
    isMultiModal: false,
    isDownloaded: true,
    recommended: true,
    localPath:
      'D:\\AI_Models\\hub\\models\\unsloth\\Qwen3.5-0.8B-GGUF\\qwen3.5-0.8b-instruct-ud-q4_k_xl.gguf',
    sha256: '9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08'
  },
  {
    id: 'OpenBMB/MiniCPM5-2B-gguf:Q4_K_M',
    name: 'MiniCPM5 2B（高质量•小体积）',
    author: 'OpenBMB',
    source: 'modelscope',
    quant: 'Q4_K_M',
    fileSize: 1450000000,
    params: '2B',
    description: '显存不足，又想正确分类文件，必须选我，唯一缺点仅支持文本。',
    isMultiModal: false,
    isDownloaded: true,
    recommended: true,
    localPath: 'D:\\AI_Models\\hub\\models\\OpenBMB\\MiniCPM5-2B-gguf\\minicpm5_2b_q4_k_m.gguf',
    sha256: '5e884898da28047151d0e56f8dc6292773603d0d6aabbdd62a11ef721d1542d8'
  },
  {
    id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q5_K_XL',
    name: 'Qwen 3.5 0.8B (中文更佳)',
    author: 'unsloth',
    source: 'huggingface',
    quant: 'UD-Q5_K_XL',
    fileSize: 579000000,
    params: '0.8B',
    description: '极速轻量文本模型，适合低配及 CPU 环境，中文分析表现均衡。',
    isMultiModal: false,
    isDownloaded: false,
    recommended: true,
    sha256: '4b227777d4dd1fc61c6f884f48641d02b4d121d3fd328cb08b5531fcacdabf8a'
  }
]

/**
 * 独立的 Mock API 仿真客户端
 * 用于纯前端脱离后端独立运行、沙盒交互验证与自动化测试
 */
export class MockApiClient implements IEngineApiClient {
  private currentBackend: 'vulkan' | 'cuda' | 'cpu' | 'metal' = 'vulkan'
  private currentModel = 'Qwen 3.5 0.8B (轻量识图)'
  private modelsDir = resolveToAbsolutePath('build/extraResources/models')
  private vramUsageMb = 1420
  private status: 'ready' | 'starting' | 'stopped' | 'error' = 'ready'

  private downgradeInfo = {
    downgraded: true,
    reason: 'GPU_DRIVER_OUTDATED',
    message:
      'NVIDIA 显卡驱动版本过低，已自动降级至 Vulkan 运行。建议前往官网更新驱动以启用最高性能 CUDA 加速。',
    driver_update_url: 'https://www.nvidia.cn/Download/index.aspx'
  }

  private engines: EngineItem[] = JSON.parse(JSON.stringify(INITIAL_ENGINES))
  private models: ModelItem[] = JSON.parse(JSON.stringify(INITIAL_MODELS))

  private runtimeParams: RuntimeParams = {
    n_gpu_layers: 24,
    threads: 8,
    ctx_size: 4096,
    batch_size: 512,
    ubatch_size: 256
  }

  private activeTasks = new Map<string, { intervalId: any; isPaused: boolean }>()
  private activeEngineIntervals = new Set<any>()

  async getEngineStatus(): Promise<EngineStatusResponse> {
    return {
      status: this.status,
      active_backend: this.currentBackend,
      current_model: this.currentModel,
      models_dir: this.modelsDir,
      vram_usage_mb: this.vramUsageMb,
      port: 38400,
      hardware: {
        gpu_name: 'NVIDIA GeForce RTX 3060',
        total_vram_gb: 12.0,
        used_vram_gb: Math.round((this.vramUsageMb / 1024) * 10) / 10,
        best_tier: 'cuda',
        current_tier: this.currentBackend,
        is_integrated: false,
        cpu_cores: 8,
        cpu_threads: 16,
        os_platform: 'win32',
        total_ram_gb: 32.0,
        used_ram_gb: 9.4
      },
      downgrade_info: this.currentBackend === 'vulkan' ? this.downgradeInfo : undefined,
      runtime_params: this.runtimeParams
    }
  }

  async switchEngine(
    backend: string
  ): Promise<{ success: boolean; message?: string; error?: string }> {
    const target = this.engines.find(e => e.backend === backend)
    if (!target) return { success: false, message: '未找到指定引擎', error: '未找到指定引擎' }
    if (!target.isInstalled)
      return { success: false, message: '引擎尚未安装，请先下载', error: '引擎尚未安装，请先下载' }

    this.currentBackend = backend as any
    this.engines = this.engines.map(e => ({
      ...e,
      isCurrent: e.backend === backend
    }))
    return { success: true, message: `已成功切换至 ${target.name} 引擎` }
  }

  async getEngineList(): Promise<EngineItem[]> {
    return [...this.engines]
  }

  async deleteEngine(backend: string): Promise<{ success: boolean; error?: string }> {
    const engine = this.engines.find(e => e.backend === backend)
    if (!engine) return { success: false, error: '未找到指定引擎' }
    if (engine.isCurrent) return { success: false, error: '无法删除当前激活引擎' }
    engine.isInstalled = false
    return { success: true }
  }

  async downloadEngine(
    backend: string,
    onProgress?: (progress: DownloadProgressEvent) => void
  ): Promise<{ success: boolean }> {
    const engine = this.engines.find(e => e.backend === backend)
    if (!engine) return { success: false }

    const taskId = `engine-${backend}-${Date.now()}`
    const totalBytes = (engine.downloadSizeMb || 300) * 1024 * 1024
    let received = 0
    const step = totalBytes / 10

    return new Promise(resolve => {
      const interval = setInterval(() => {
        received += step
        const percent = Math.min(100, Math.round((received / totalBytes) * 100))
        const speed = Math.round(15 * 1024 * 1024 + Math.random() * 5 * 1024 * 1024) // 15-20MB/s

        if (onProgress) {
          onProgress({
            taskId,
            modelId: `engine-${backend}`,
            percent,
            receivedBytes: Math.min(received, totalBytes),
            totalBytes,
            speedBps: speed,
            status: percent >= 100 ? 'completed' : 'downloading',
            currentFileName: `${backend}-toolkit.zip`
          })
        }

        if (percent >= 100) {
          clearInterval(interval)
          this.activeEngineIntervals.delete(interval)
          engine.isInstalled = true
          engine.hasUpdate = false
          if (engine.latestVersion) {
            engine.installedVersion = engine.latestVersion
          }
          if (engine.isCurrent) {
            this.status = 'ready'
            this.mockLogs.push(`[stdout] service restarted with updated engine ${backend}`)
          }
          resolve({ success: true })
        }
      }, 100)
      this.activeEngineIntervals.add(interval)
    })
  }

  async listModels(source?: string): Promise<ModelItem[]> {
    const currentLang = (i18nScope.activeLanguage as SupportedLanguage) || 'zh-CN'
    const recommendedList = modelMetadataService.getModelsForLanguage(currentLang)

    // 将已有的已下载模型状态映射至推荐列表，或追加独有本地模型
    const mergedMap = new Map<string, ModelItem>()

    // 优先填入推荐模型
    for (const rec of recommendedList) {
      const existing = this.models.find(m => m.id === rec.id)
      mergedMap.set(rec.id, {
        ...rec,
        isDownloaded: existing ? existing.isDownloaded : false,
        localPath: existing?.localPath,
        sha256: existing?.sha256
      })
    }

    // 填入本地独有模型
    for (const local of this.models) {
      if (!mergedMap.has(local.id)) {
        mergedMap.set(local.id, local)
      }
    }

    const all = Array.from(mergedMap.values())
    if (source) {
      return all.filter(m => m.source === source)
    }
    return all
  }

  async startModelDownload(
    modelId: string,
    options?: StartModelDownloadOptions,
    onProgress?: (event: DownloadProgressEvent) => void
  ): Promise<DownloadTaskSummary> {
    // 优先在本地已知列表中查找，找不到则从元数据推荐列表中动态补充
    let model = this.models.find(m => m.id === modelId)
    if (!model) {
      const currentLang = (i18nScope.activeLanguage as SupportedLanguage) || 'zh-CN'
      const fromMeta = modelMetadataService.getModelById(modelId, currentLang)
      if (fromMeta) {
        // 将推荐模型加入本地缓存，便于后续状态更新（如 isDownloaded）
        this.models.push({ ...fromMeta, isDownloaded: false })
        model = this.models[this.models.length - 1]
      }
    }
    if (!model) throw new Error(`未找到模型: ${modelId}`)

    const taskId = `dl-${modelId}-${Date.now()}`
    const isMultiModal = !!model.isMultiModal
    const totalFiles = isMultiModal ? 2 : 1
    const totalBytes = model.fileSize

    let received = 0
    const step = totalBytes / 10

    const interval = setInterval(() => {
      const taskMeta = this.activeTasks.get(taskId)
      if (taskMeta?.isPaused) return

      received += step
      const percent = Math.min(100, Math.round((received / totalBytes) * 100))
      const speed = Math.round(25 * 1024 * 1024 + Math.random() * 8 * 1024 * 1024)

      // 多模态阶段模拟
      let fileIndex = 0
      let currentFileName = `${model.name.replace(/\s+/g, '_')}.gguf`
      if (isMultiModal) {
        if (percent < 50) {
          fileIndex = 0
          currentFileName = `${model.name.replace(/\s+/g, '_')}.gguf`
        } else {
          fileIndex = 1
          currentFileName = model.mmprojFileName || 'mmproj.gguf'
        }
      }

      if (onProgress) {
        onProgress({
          taskId,
          modelId,
          source: (options?.source as any) || model.source,
          percent,
          receivedBytes: Math.min(received, totalBytes),
          totalBytes,
          speedBps: speed,
          status: percent >= 100 ? 'completed' : 'downloading',
          currentFileName,
          fileIndex,
          totalFiles
        })
      }

      if (percent >= 100) {
        clearInterval(interval)
        this.activeTasks.delete(taskId)
        model.isDownloaded = true
        model.localPath = `${this.modelsDir}\\${model.id.replace(/\//g, '\\')}\\model.gguf`
        if (isMultiModal) {
          model.mmprojLocalPath = `${this.modelsDir}\\${model.id.replace(/\//g, '\\')}\\mmproj.gguf`
        }
      }
    }, 100)

    this.activeTasks.set(taskId, { intervalId: interval, isPaused: false })

    return {
      taskId,
      totalBytes,
      isDownloaded: model.isDownloaded
    }
  }

  async pauseModelDownload(taskId: string): Promise<void> {
    const task = this.activeTasks.get(taskId)
    if (task) task.isPaused = true
  }

  async resumeModelDownload(taskId: string): Promise<void> {
    const task = this.activeTasks.get(taskId)
    if (task) task.isPaused = false
  }

  async cancelModelDownload(taskId: string): Promise<void> {
    const task = this.activeTasks.get(taskId)
    if (task) {
      clearInterval(task.intervalId)
      this.activeTasks.delete(taskId)
    }
  }

  async getDownloadTasks(): Promise<DownloadProgressEvent[]> {
    return []
  }

  async updateModelStoragePath(
    newPath: string
  ): Promise<{ success: boolean; scannedModelsCount?: number; error?: string; code?: string }> {
    this.modelsDir = resolveToAbsolutePath(newPath)
    return {
      success: true,
      scannedModelsCount: this.models.filter(m => m.isDownloaded).length
    }
  }

  async rescanModels(): Promise<ModelItem[]> {
    return this.listModels()
  }

  async updateRuntimeParams(params: Partial<RuntimeParams>): Promise<{ success: boolean }> {
    this.runtimeParams = { ...this.runtimeParams, ...params }
    return { success: true }
  }

  private enableThinking = (() => {
    if (typeof window !== 'undefined' && window.localStorage) {
      return localStorage.getItem('firefly_enable_thinking_mode') === 'true'
    }
    return false
  })()

  async getThinkingMode(): Promise<{ enableThinking: boolean }> {
    return { enableThinking: this.enableThinking }
  }

  async setThinkingMode(
    enableThinking: boolean
  ): Promise<{ success: boolean; enableThinking: boolean }> {
    this.enableThinking = enableThinking
    return { success: true, enableThinking }
  }

  async setEngineLanguage(
    language: string
  ): Promise<{ ok: boolean; language?: string; error?: string }> {
    return { ok: true, language }
  }

  private mockModelCustomParams = new Map<string, RuntimeParams>()

  async saveModelParams(modelId: string, params: RuntimeParams): Promise<{ success: boolean }> {
    this.mockModelCustomParams.set(modelId, { ...params })
    return { success: true }
  }

  async getModelParams(modelId: string): Promise<ModelParamsResponse> {
    const params = this.mockModelCustomParams.get(modelId)
    return {
      params,
      recommended: {
        n_gpu_layers: -1,
        threads: 4,
        ctx_size: 32768,
        batch_size: 1024,
        ubatch_size: 256,
        cache_type_k: 'q8_0',
        cache_type_v: 'q8_0',
        parallel: 1,
        enableVision: true,
        enableDraft: true,
        draftMaxTokens: 6
      },
      budget: {
        budget_ctx: 32768,
        max_train_ctx: 131072,
        usable_memory_gb: 10.0,
        fixed_overhead_gb: 4.0,
        tier: 'cuda'
      }
    }
  }

  async addCustomModel(url: string): Promise<ModelItem> {
    // 仿真后端嗅探：从 URL 推导仓库/文件信息并生成虚拟大小，仅用于脱离后端的 UI 验证
    const clean = url.trim().split(/[?#]/)[0]
    const isModelscope = clean.includes('modelscope.cn')
    const segments = clean.replace(/^https?:\/\/[^/]+\//, '').split('/')
    const org = isModelscope ? segments[1] : segments[0]
    const repoName = isModelscope ? segments[2] : segments[1]
    const fileName = segments[segments.length - 1] || 'model.gguf'
    if (!org || !repoName || !fileName.endsWith('.gguf')) {
      throw new Error('URL 形态不受支持（mock）')
    }
    const quantMatch = fileName
      .toUpperCase()
      .match(/(Q\d_[KMS]_[A-Z]+|Q\d_\d|IQ\d_[A-Z]+|BF16|F16)/)
    const tag = quantMatch ? quantMatch[1] : fileName
    const id = `${org}/${repoName}:${tag}`
    if (this.models.some(m => m.id === id)) {
      throw new Error(`该模型已存在: ${id}`)
    }
    const model: ModelItem = {
      id,
      name: repoName.replace(/-GGUF$/i, ''),
      author: org,
      source: (isModelscope ? 'modelscope' : 'huggingface') as any,
      quant: tag,
      fileSize: 4200000000,
      params: '',
      description: '',
      isMultiModal: false,
      isDownloaded: false,
      custom: true,
      resolveUrl: clean
    }
    this.models.push({ ...model })
    return model
  }

  async switchModel(
    modelId: string,
    source?: string,
    _localPath?: string,
    _modelName?: string
  ): Promise<{ success: boolean; currentModel: string }> {
    const currentLang = (i18nScope.activeLanguage as SupportedLanguage) || 'zh-CN'
    const meta = modelMetadataService.getModelById(modelId, currentLang, source)
    const targetName = meta ? meta.name : modelId
    this.currentModel = targetName
    return {
      success: true,
      currentModel: this.currentModel
    }
  }

  async deleteModel(modelId: string, _localPath?: string): Promise<{ success: boolean }> {
    // 对齐真实后端语义：
    // - 自定义模型：删除整条记录，不再出现在列表中
    // - 内置模型：仅删除本地目录（重置为未下载态），记录仍保留在推荐底表列表中
    // 采用原地变更，确保共享的 mock 单例状态被可靠更新
    const idx = this.models.findIndex(m => m.id === modelId)
    if (idx < 0) return { success: true }
    if (this.models[idx].custom) {
      this.models.splice(idx, 1)
    } else {
      this.models[idx].isDownloaded = false
      this.models[idx].localPath = undefined
    }
    return { success: true }
  }

  async removeCustomModel(modelId: string): Promise<{ success: boolean }> {
    // Mock 实现：仅移除自定义条目记录，不触碰磁盘，对齐真实后端 /api/models/custom/remove 语义
    const idx = this.models.findIndex(m => m.id === modelId)
    if (idx >= 0 && this.models[idx].custom) {
      this.models.splice(idx, 1)
    }
    return { success: true }
  }

  async resetDowngrade(): Promise<{ status: string }> {
    this.downgradeInfo = {
      downgraded: false,
      reason: '',
      message: '',
      driver_update_url: ''
    }
    return { status: 'ok' }
  }

  private mockLogEpochCounter = 0
  private mockLogEpoch = '1734630000123456789'
  private mockLogs: string[] = [
    `[cmd] "llama-server.exe" --host 127.0.0.1 --model "D:\\AI_Models\\hub\\models\\unsloth\\Qwen3.5-0.8B-GGUF\\qwen3.5-0.8b-instruct-ud-q4_k_xl.gguf" --port 38400 --ctx-size 4096 --alias unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL --jinja --no-context-shift --load-mode auto --repeat-penalty 1.1 --parallel 1 --reasoning off --reasoning-format none --reasoning-budget 0 --chat-template "{% for message in messages %}{{'<|im_start|>' + message['role'] + '\\n' + message['content'] + '<|im_end|>\\n'}}{% endfor %}{% if add_generation_prompt %}{{ '<|im_start|>assistant\\n' }}{% endif %}" -fa off --n-gpu-layers 24 --batch-size 512 --ubatch-size 256 -t 6`,
    '[stdout] system_info: n_threads = 6 / 16 | AVX = 1 | AVX_VNNI = 0 | AVX2 = 1 | FMA = 1 | NEON = 0 | ARM_FMA = 0 | F16C = 1 | FP16_VA = 0 | WASM_SIMD = 0 | BLAS = 1 | SSE3 = 1 | SSSE3 = 1 | VSX = 0 | MATMUL_INT8 = 0 | LLAMAFILE = 1 |',
    '[stdout] main: model = qwen3.5-0.8b-instruct-ud-q4_k_xl.gguf',
    '[stdout] main: load time = 486.25 ms',
    '[stdout] llama server listening at http://127.0.0.1:38400',
    '[stdout] all slots are idle and ready to accept inference requests'
  ]

  async startEngine(): Promise<{ success: boolean; message?: string }> {
    this.status = 'ready'

    // 通过 LlamaCommandBuilder 计算完整的启动命令上下文
    const targetModel = this.models.find(m => m.name === this.currentModel) || this.models[0]
    const cmdCtx = LlamaCommandBuilder.buildCommandContext({
      modelId: targetModel?.id || 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
      modelPath: targetModel?.localPath,
      source: targetModel?.source,
      port: 38400,
      contextWindow: this.runtimeParams.ctx_size,
      batchSize: this.runtimeParams.batch_size,
      ubatchSize: this.runtimeParams.ubatch_size,
      gpuLayers: this.runtimeParams.n_gpu_layers,
      threads: this.runtimeParams.threads,
      enableThinking: this.enableThinking,
      backend: this.currentBackend,
      hardware: {
        vramGB: 12.0,
        gpuVendor: 'nvidia',
        isIntegrated: false,
        cpuCores: 8
      }
    })

    this.mockLogs.push(`[cmd] ${cmdCtx.fullCommandLine}`)
    this.mockLogs.push(`[stdout] service started at ${new Date().toLocaleTimeString()}`)
    this.mockLogs.push('[stdout] llama server listening at http://127.0.0.1:38400')
    this.mockLogs.push('[stdout] all slots are idle and ready to accept inference requests')
    return { success: true, message: '服务启动成功' }
  }

  async stopEngine(): Promise<{ success: boolean; message?: string }> {
    this.status = 'stopped'
    this.mockLogs.push(`[stdout] service stopped at ${new Date().toLocaleTimeString()}`)
    return { success: true, message: '服务已停止' }
  }

  async getEngineLogs(options?: EngineLogsQueryOptions): Promise<EngineLogsResponse> {
    const allEntries: LogEntry[] = this.mockLogs.map((line, index) => ({
      seq: index + 1,
      line
    }))
    const nextSeq = allEntries.length
    if (options?.sinceSeq === undefined) {
      return {
        logs: [...this.mockLogs],
        entries: allEntries,
        next_seq: nextSeq,
        epoch: this.mockLogEpoch,
        reset: false
      }
    }
    const epochMismatch =
      Boolean(options.sinceEpoch) && options.sinceEpoch !== this.mockLogEpoch
    if (epochMismatch) {
      return {
        logs: [...this.mockLogs],
        entries: allEntries,
        next_seq: nextSeq,
        epoch: this.mockLogEpoch,
        reset: true
      }
    }
    const delta = allEntries.filter(entry => entry.seq > options.sinceSeq!)
    return {
      logs: delta.map(entry => entry.line),
      entries: delta,
      next_seq: nextSeq,
      epoch: this.mockLogEpoch,
      reset: false
    }
  }

  async clearEngineLogs(): Promise<{ success: boolean }> {
    this.mockLogs = []
    this.mockLogEpochCounter += 1
    this.mockLogEpoch = `17346300001234567${String(89 + this.mockLogEpochCounter)}`
    return { success: true }
  }

  /** 沙盒模式无真实引擎进程，不存在待消费的深链意图 */
  async consumeUiIntent(): Promise<UiIntentConsumeResponse> {
    return { intent: null }
  }

  /**
   * 重置 Mock 客户端所有状态与后台异步定时任务（用于单测隔离）
   */
  reset(): void {
    for (const [, task] of this.activeTasks) {
      clearInterval(task.intervalId)
    }
    this.activeTasks.clear()

    for (const interval of this.activeEngineIntervals) {
      clearInterval(interval)
    }
    this.activeEngineIntervals.clear()

    this.currentBackend = 'vulkan'
    this.currentModel = 'Qwen 3.5 0.8B (轻量识图)'
    this.status = 'ready'
    this.vramUsageMb = 1420
    this.engines = JSON.parse(JSON.stringify(INITIAL_ENGINES))
    this.models = JSON.parse(JSON.stringify(INITIAL_MODELS))
    this.mockLogs = [
      '[stdout] llama-server initialized on http://127.0.0.1:38400',
      '[stdout] all slots are idle and ready to accept inference requests'
    ]
  }

  /** 测试用：设定引擎列表 */
  setEngines(engines: EngineItem[]): void {
    this.engines = JSON.parse(JSON.stringify(engines))
  }

  /** 测试用：设定模型列表 */
  setModels(models: ModelItem[]): void {
    this.models = JSON.parse(JSON.stringify(models))
  }

  /** 测试用：设定当前激活的 backend */
  setCurrentBackend(backend: 'vulkan' | 'cuda' | 'cpu' | 'metal'): void {
    this.currentBackend = backend
  }

  /** 测试用：设定引擎服务状态 */
  setStatus(status: 'ready' | 'starting' | 'stopped' | 'error'): void {
    this.status = status
  }
}

export const mockApiClient = new MockApiClient()
