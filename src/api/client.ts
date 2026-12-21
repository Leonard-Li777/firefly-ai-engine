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
  EngineLogsResponse
} from './types'
import { DownloadTaskPoller } from './download-task-poller'
import {
  formatBackendMessage,
  formatDownloadSource,
  formatDownloadStage
} from '../lib/backend-i18n'
import { t } from '../languages'

export interface IEngineApiClient {
  /**
   * 获取当前引擎状态（含硬件信息与降级诊断）
   */
  getEngineStatus(): Promise<EngineStatusResponse>

  /**
   * 切换 AI 计算引擎后端 (vulkan / cpu / cuda / metal)
   */
  switchEngine(backend: string): Promise<{ success: boolean; message?: string; error?: string }>

  /**
   * 获取可用引擎列表（含已安装、未安装及下载状态）
   */
  getEngineList(): Promise<EngineItem[]>

  /**
   * 删除指定的计算引擎（仅允许非激活引擎）
   */
  deleteEngine(backend: string): Promise<{ success: boolean; error?: string }>

  /**
   * 下载未安装的引擎扩展包（如 Windows CUDA 12.4 套件）
   */
  downloadEngine(
    backend: string,
    onProgress?: (progress: DownloadProgressEvent) => void
  ): Promise<{ success: boolean }>

  /**
   * 附着轮询后端已在进行中的引擎下载任务（如进程启动自检发起的后台下载）
   */
  pollEngineDownloadTask?(
    taskId: string,
    backend: string,
    onProgress?: (progress: DownloadProgressEvent) => void
  ): Promise<{ success: boolean }>

  /**
   * 获取模型列表
   */
  listModels(source?: string): Promise<ModelItem[]>

  /**
   * 发起模型下载（支持断点续传、多模态 mmproj 自动识别）
   */
  startModelDownload(
    modelId: string,
    options?: StartModelDownloadOptions,
    onProgress?: (event: DownloadProgressEvent) => void
  ): Promise<DownloadTaskSummary>

  /**
   * 暂停模型下载任务
   */
  pauseModelDownload(taskId: string): Promise<void>

  /**
   * 恢复模型下载任务
   */
  resumeModelDownload(taskId: string): Promise<void>

  /**
   * 取消模型下载任务
   */
  cancelModelDownload(taskId: string): Promise<void>

  /**
   * 获取所有活跃或近期的模型下载任务列表
   */
  getDownloadTasks(): Promise<DownloadProgressEvent[]>

  /**
   * 更新模型存储目录并重新扫描
   */
  updateModelStoragePath(
    newPath: string
  ): Promise<{ success: boolean; scannedModelsCount?: number; error?: string; code?: string }>

  /**
   * 重新扫描当前模型目录下的 GGUF 模型
   */
  rescanModels(): Promise<ModelItem[]>

  /**
   * 更新运行时调优参数（GPU 卸载层数、线程数、上下文等）
   */
  updateRuntimeParams(params: Partial<RuntimeParams>): Promise<{ success: boolean }>

  /**
   * 读取全局模型思考模式开关（持久化于后端 config.json）
   */
  getThinkingMode(): Promise<{ enableThinking: boolean }>

  /**
   * 设置全局模型思考模式开关并持久化（下次启动引擎时生效）
   */
  setThinkingMode(enableThinking: boolean): Promise<{ success: boolean; enableThinking: boolean }>

  /**
   * 同步后端引擎界面语言偏好（持久化至 config.json，用于状态与 SSE 模型展示名国际化）
   */
  setEngineLanguage(language: string): Promise<{ ok: boolean; language?: string; error?: string }>

  /**
   * 持久化保存模型专属启动参数到后端 config.json
   */
  saveModelParams(modelId: string, params: RuntimeParams): Promise<{ success: boolean }>

  /**
   * 从后端 config.json 读取模型专属启动参数与自适应推荐参数 (SSOT)
   */
  getModelParams(modelId: string): Promise<ModelParamsResponse>

  /**
   * 自由添加任意模型：提交托管站点 URL，后端解析并网络嗅探大小后返回标准模型条目
   */
  addCustomModel(url: string): Promise<ModelItem>

  /**
   * 激活/热切换当前运行的模型
   */
  switchModel(modelId: string, source?: string, localPath?: string, modelName?: string, isEmbedding?: boolean): Promise<{ success: boolean; currentModel: string }>

  /**
   * 删除本地模型（删除该模型所在目录），成功后由调用方刷新模型列表
   */
  deleteModel(modelId: string, localPath?: string): Promise<{ success: boolean }>

  /**
   * 移除自定义模型条目：仅删除自定义配置，不删除磁盘模型文件
   */
  removeCustomModel(modelId: string): Promise<{ success: boolean }>

  /**
   * 重置驱动降级状态（用户升级驱动后重新检测）
   */
  resetDowngrade(): Promise<{ status: string }>

  /**
   * 启动 AI 引擎后台服务
   */
  startEngine(options?: { mode?: 'language' | 'embedding'; modelId?: string }): Promise<{ success: boolean; message?: string; error?: string }>

  /**
   * 停止 AI 引擎后台服务
   */
  stopEngine(): Promise<{ success: boolean; message?: string; error?: string }>

  /**
   * 获取最近的 llama.cpp 运行时日志（支持增量 since_seq / since_epoch 参数）
   */
  getEngineLogs(options?: EngineLogsQueryOptions): Promise<EngineLogsResponse>

  /**
   * 清空运行时日志
   */
  clearEngineLogs(): Promise<{ success: boolean }>

  /**
   * 绑定真实服务端口（仅 Tauri HTTP 实现提供；mock 实现可忽略）
   */
  ensureReady?(): Promise<void>

  /**
   * 一次性取回并清空引擎侧「待消费的 UI 导航意图」
   *
   * 用于补偿 open-ui 早于 WebView 前端挂载而丢失的深链事件（引擎冷启动场景）；
   * 事件正常送达时前端也会调用本方法以清空，避免 WebView 重载后重复跳转。
   */
  consumeUiIntent(): Promise<UiIntentConsumeResponse>
}

/**
 * 纯 HTTP 客户端实现：只负责与本地 llama-server HTTP API 通信，
 * 不包含任何 mock 回退逻辑。回退/环境选择统一由 api/provider.ts 装配。
 */
export class HttpEngineApiClient implements IEngineApiClient {
  private baseUrl = 'http://127.0.0.1:38400'

  constructor(baseUrl?: string) {
    if (baseUrl) this.baseUrl = baseUrl
  }

  public setBaseUrl(baseUrl: string) {
    this.baseUrl = baseUrl
  }

  public getBaseUrl(): string {
    return this.baseUrl
  }

  /**
   * 确保已绑定 Tauri 后端分配的真实动态端口
   * 如果 38400 被占用滑动到了 38401+，自动通过 IPC 获取真实端口更新 baseUrl
   */
  public async ensureReady(): Promise<void> {
    if (typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__) {
      const { invoke } = await import('@tauri-apps/api/core')
      for (let i = 0; i < 20; i++) {
        try {
          const actualPort = await invoke<number>('get_server_port')
          if (actualPort && actualPort > 0) {
            this.baseUrl = `http://127.0.0.1:${actualPort}`
            return
          }
        } catch {
          // 端口可能仍在启动探测中，稍作等待后重试
        }
        await new Promise(res => setTimeout(res, 100))
      }
    }
  }

  /**
   * 统一的 JSON 请求助手：
   * 优先透出后端 JSON 错误字段（error / error.message / message / detail）或纯文本错误体，
   * 否则抛出含状态码与路径的错误，并在错误对象上附加 status/path 供上层诊断。
   */
  private async requestJson<T>(path: string, init?: RequestInit): Promise<T> {
    const res = await fetch(`${this.baseUrl}${path}`, init)
    if (!res.ok) {
      const rawText = await res.text().catch(() => '')
      let detail: string | null = null
      let errorCode: string | undefined
      if (rawText.trim()) {
        try {
          const errBody = JSON.parse(rawText)
          if (typeof errBody?.code === 'string' && errBody.code.trim()) {
            errorCode = errBody.code.trim()
          }
          const candidate =
            typeof errBody?.error === 'string'
              ? errBody.error
              : typeof errBody?.error?.message === 'string'
                ? errBody.error.message
                : typeof errBody?.message === 'string'
                  ? errBody.message
                  : typeof errBody?.detail === 'string'
                    ? errBody.detail
                    : null
          if (candidate && candidate.trim()) {
            detail = candidate.trim()
          }
        } catch {
          const trimmed = rawText.trim()
          // 排除整页 HTML 错误页，仅透出简短纯文本错误
          if (!/^<!doctype html|^<html/i.test(trimmed)) {
            detail = trimmed.slice(0, 300)
          }
        }
      }
      const err = new Error(detail || `HTTP ${res.status} ${path}`) as Error & {
        status?: number
        path?: string
        code?: string
      }
      err.status = res.status
      err.path = path
      if (errorCode) {
        err.code = errorCode
      }
      throw err
    }
    return await res.json()
  }

  async getEngineStatus(): Promise<EngineStatusResponse> {
    await this.ensureReady()
    return this.requestJson<EngineStatusResponse>('/api/engine/status')
  }

  async switchEngine(backend: string): Promise<{ success: boolean; message?: string; error?: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/switch', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ backend })
    })
  }

  async getEngineList(): Promise<EngineItem[]> {
    await this.ensureReady()
    const data = await this.requestJson<EngineItem[]>('/api/engine/list')
    if (!Array.isArray(data)) throw new Error(t('引擎列表响应格式异常'))
    return data
  }

  async deleteEngine(backend: string): Promise<{ success: boolean; error?: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/delete', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ backend })
    })
  }

  async downloadEngine(
    backend: string,
    onProgress?: (progress: DownloadProgressEvent) => void
  ): Promise<{ success: boolean }> {
    await this.ensureReady()
    // 1. 发起引擎下载任务
    const task = await this.requestJson<{ taskId: string }>('/api/engine/download/start', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ backend })
    })
    return this.pollEngineDownloadTask(task.taskId, backend, onProgress)
  }

  async pollEngineDownloadTask(
    taskId: string,
    backend: string,
    onProgress?: (progress: DownloadProgressEvent) => void
  ): Promise<{ success: boolean }> {
    await this.ensureReady()
    // 轮询下载进度直到完成（统一委托 DownloadTaskPoller）
    const poller = new DownloadTaskPoller(id => this.requestJson<any>(`/api/engine/download/status/${id}`))
    const outcome = await poller.pollUntilDone(taskId, status => ({
      taskId,
      modelId: `engine-${backend}`,
      sourceName: formatDownloadSource(status.source),
      percent: status.percent || 0,
      receivedBytes: status.receivedBytes || 0,
      totalBytes: status.totalBytes || 0,
      speedBps: status.speedBps || 0,
      status: status.status,
      currentFileName: formatDownloadStage(status.currentFileName),
      fileIndex: status.fileIndex,
      totalFiles: status.totalFiles,
      error: status.error ? formatBackendMessage(status.error) : undefined
    }), onProgress)

    if (outcome.kind === 'error') {
      throw new Error(outcome.message === t('下载失败') ? t('引擎下载失败') : outcome.message)
    }
    if (outcome.kind === 'canceled') throw new Error(t('引擎下载已取消'))

    return { success: true }
  }

  async listModels(source?: string): Promise<ModelItem[]> {
    await this.ensureReady()
    const url = source ? `/api/models?source=${source}` : '/api/models'
    const data = await this.requestJson<ModelItem[]>(url)
    if (!Array.isArray(data)) throw new Error(t('模型列表响应格式异常'))
    return data
  }

  async startModelDownload(
    modelId: string,
    options?: StartModelDownloadOptions,
    onProgress?: (event: DownloadProgressEvent) => void
  ): Promise<DownloadTaskSummary> {
    await this.ensureReady()
    // 1. 发起下载任务
    const task = await this.requestJson<{ taskId: string }>('/api/models/download/start', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        modelId,
        source: options?.source || 'modelscope',
        forceRestart: options?.forceRestart || false,
        quantization: options?.quantization,
        isMultiModal: options?.isMultiModal,
        mmproj: options?.mmproj,
        dspark: options?.dspark,
        draftId: options?.draftId
      })
    })
    const taskId: string = task.taskId

    // 2. 轮询进度直到完成（统一委托 DownloadTaskPoller）
    const poller = new DownloadTaskPoller(id => this.requestJson<any>(`/api/models/download/status/${id}`))
    const outcome = await poller.pollUntilDone(taskId, status => ({
      taskId,
      modelId,
      percent: status.percent || 0,
      receivedBytes: status.receivedBytes || 0,
      totalBytes: status.totalBytes || 0,
      speedBps: status.speedBps || 0,
      status: status.status,
      currentFileName: status.currentFileName,
      fileIndex: status.fileIndex,
      totalFiles: status.totalFiles,
      error: status.error ? formatBackendMessage(status.error) : undefined
    }), onProgress)

    if (outcome.kind === 'error') throw new Error(outcome.message)
    if (outcome.kind === 'canceled') throw new Error(outcome.message)

    return { taskId, totalBytes: 0, isDownloaded: true }
  }

  async pauseModelDownload(taskId: string): Promise<void> {
    // 暂停等同于取消（llama-model-download 不支持真正暂停）
    await this.requestJson<void>(`/api/models/download/cancel/${taskId}`, { method: 'POST' })
  }

  async resumeModelDownload(_taskId: string): Promise<void> {
    // 明确契约：后端不支持断点恢复，恢复下载必须由 hook 重新发起 startModelDownload
    throw new Error(t('resumeModelDownload 不受支持：请通过 startModelDownload 重新发起下载'))
  }

  async cancelModelDownload(taskId: string): Promise<void> {
    await this.requestJson<void>(`/api/models/download/cancel/${taskId}`, { method: 'POST' })
  }

  async getDownloadTasks(): Promise<DownloadProgressEvent[]> {
    await this.ensureReady()
    const raw = await this.requestJson<any[]>('/api/models/download/tasks')
    if (!Array.isArray(raw)) return []
    return raw.map(item => ({
      taskId: item.task_id || item.taskId,
      modelId: item.model_id || item.modelId,
      source: item.source,
      sourceName: formatDownloadSource(item.source),
      percent: item.percent ?? 0,
      receivedBytes: item.received_bytes ?? item.receivedBytes ?? 0,
      totalBytes: item.total_bytes ?? item.totalBytes ?? 0,
      speedBps: item.speed_bps ?? item.speedBps ?? 0,
      status: (typeof item.status === 'string' ? item.status.toLowerCase() : 'pending') as any,
      error: item.error ? formatBackendMessage(item.error) : undefined,
      currentFileName: formatDownloadStage(item.current_file_name || item.currentFileName),
      fileIndex: item.file_index ?? item.fileIndex,
      totalFiles: item.total_files ?? item.totalFiles
    }))
  }

  async updateModelStoragePath(
    newPath: string
  ): Promise<{ success: boolean; scannedModelsCount?: number; error?: string; code?: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/models-dir', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path: newPath })
    })
  }

  async rescanModels(): Promise<ModelItem[]> {
    await this.ensureReady()
    const data = await this.requestJson<ModelItem[]>('/api/models/rescan', { method: 'POST' })
    if (!Array.isArray(data)) throw new Error(t('模型列表响应格式异常'))
    return data
  }

  async updateRuntimeParams(params: Partial<RuntimeParams>): Promise<{ success: boolean }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/params', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(params)
    })
  }

  async getThinkingMode(): Promise<{ enableThinking: boolean }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/thinking')
  }

  async setThinkingMode(enableThinking: boolean): Promise<{ success: boolean; enableThinking: boolean }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/thinking', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enableThinking })
    })
  }

  async setEngineLanguage(
    language: string
  ): Promise<{ ok: boolean; language?: string; error?: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/language', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ language })
    })
  }

  async saveModelParams(modelId: string, params: RuntimeParams): Promise<{ success: boolean }> {
    await this.ensureReady()
    return this.requestJson('/api/models/params', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ modelId, params })
    })
  }

  async getModelParams(modelId: string): Promise<ModelParamsResponse> {
    await this.ensureReady()
    return await this.requestJson<ModelParamsResponse>(`/api/models/params?modelId=${encodeURIComponent(modelId)}`)
  }

  async addCustomModel(url: string): Promise<ModelItem> {
    await this.ensureReady()
    const res = await fetch(`${this.baseUrl}/api/models/custom/add`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ url })
    })
    const body = await res.json().catch(() => null)
    if (!res.ok || !body?.success) {
      // 优先透出后端解析/嗅探失败的具体原因
      throw new Error(body?.error || `HTTP ${res.status} /api/models/custom/add`)
    }
    return body.model as ModelItem
  }

  async switchModel(
    modelId: string,
    source?: string,
    localPath?: string,
    modelName?: string,
    isEmbedding?: boolean
  ): Promise<{ success: boolean; currentModel: string }> {
    await this.ensureReady()
    return this.requestJson('/api/models/switch', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ modelId, source, localPath, modelName, isEmbedding })
    })
  }

  async deleteModel(modelId: string, localPath?: string): Promise<{ success: boolean }> {
    await this.ensureReady()
    const res = await fetch(`${this.baseUrl}/api/models/delete`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ modelId, localPath })
    })
    const body = await res.json().catch(() => null)
    if (!res.ok || !body?.success) {
      throw new Error(body?.error || `HTTP ${res.status} /api/models/delete`)
    }
    return body as { success: boolean }
  }

  async removeCustomModel(modelId: string): Promise<{ success: boolean }> {
    await this.ensureReady()
    const res = await fetch(`${this.baseUrl}/api/models/custom/remove`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ modelId })
    })
    const body = await res.json().catch(() => null)
    if (!res.ok || !body?.success) {
      throw new Error(body?.error || `HTTP ${res.status} /api/models/custom/remove`)
    }
    return body as { success: boolean }
  }

  async resetDowngrade(): Promise<{ status: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/reset-downgrade', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' }
    })
  }

  async startEngine(options?: { mode?: 'language' | 'embedding'; modelId?: string }): Promise<{ success: boolean; message?: string; error?: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/start', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: options ? JSON.stringify(options) : undefined
    })
  }

  async stopEngine(): Promise<{ success: boolean; message?: string; error?: string }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/stop', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' }
    })
  }

  async getEngineLogs(options?: EngineLogsQueryOptions): Promise<EngineLogsResponse> {
    await this.ensureReady()
    const params = new URLSearchParams()
    if (options?.sinceSeq !== undefined) {
      params.set('since_seq', String(options.sinceSeq))
    }
    if (options?.sinceEpoch) {
      params.set('since_epoch', options.sinceEpoch)
    }
    const qs = params.toString()
    return this.requestJson<EngineLogsResponse>(qs ? `/api/engine/logs?${qs}` : '/api/engine/logs')
  }

  async clearEngineLogs(): Promise<{ success: boolean }> {
    await this.ensureReady()
    return this.requestJson('/api/engine/logs/clear', { method: 'POST' })
  }

  async consumeUiIntent(): Promise<UiIntentConsumeResponse> {
    await this.ensureReady()
    return this.requestJson<UiIntentConsumeResponse>('/api/engine/ui-intent/consume', { method: 'POST' })
  }
}
