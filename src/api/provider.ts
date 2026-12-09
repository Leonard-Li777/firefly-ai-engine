import { HttpEngineApiClient, IEngineApiClient } from './client'
import { StartModelDownloadOptions, ModelParamsResponse } from './types'
import { mockApiClient } from './mock-client'

/**
 * 回退装饰器（FallbackDecorator）：
 * 包装一个真实 HTTP 客户端，当 HTTP 调用失败时降级到 mock 并记录告警日志。
 * 回退策略集中在此单点 —— 调用方不再需要感知"这次结果是真数据还是兜底数据"，
 * 但通过日志可以显式感知降级发生（不静默伪装成功）。
 */
class FallbackEngineApiClient implements IEngineApiClient {
  constructor(private inner: IEngineApiClient) {}

  private async withFallback<T>(
    label: string,
    op: () => Promise<T>,
    fallback: () => T | Promise<T>
  ): Promise<T> {
    try {
      return await op()
    } catch (e) {
      console.warn(`[EngineApiClient] ${label} 请求失败，已降级为演示数据:`, e)
      return await fallback()
    }
  }

  getEngineStatus() {
    return this.withFallback(
      'getEngineStatus',
      () => this.inner.getEngineStatus(),
      () => mockApiClient.getEngineStatus()
    )
  }

  switchEngine(backend: string) {
    return this.withFallback(
      'switchEngine',
      () => this.inner.switchEngine(backend),
      () => mockApiClient.switchEngine(backend)
    )
  }

  getEngineList() {
    return this.withFallback(
      'getEngineList',
      () => this.inner.getEngineList(),
      () => mockApiClient.getEngineList()
    )
  }

  deleteEngine(backend: string) {
    return this.withFallback(
      'deleteEngine',
      () => this.inner.deleteEngine(backend),
      () => mockApiClient.deleteEngine(backend)
    )
  }

  downloadEngine(backend: string, onProgress?: (p: any) => void) {
    return this.withFallback(
      'downloadEngine',
      () => this.inner.downloadEngine(backend, onProgress),
      () => mockApiClient.downloadEngine(backend, onProgress)
    )
  }

  pollEngineDownloadTask(taskId: string, backend: string, onProgress?: (p: any) => void) {
    if (this.inner.pollEngineDownloadTask) {
      return this.inner.pollEngineDownloadTask(taskId, backend, onProgress)
    }
    console.warn('[EngineApiClient] pollEngineDownloadTask 不可用，无法轮询后台引擎下载任务')
    return Promise.resolve({ success: false })
  }

  listModels(source?: string) {
    return this.withFallback(
      'listModels',
      () => this.inner.listModels(source),
      () => mockApiClient.listModels(source)
    )
  }

  startModelDownload(
    modelId: string,
    options?: StartModelDownloadOptions,
    onProgress?: (e: any) => void
  ) {
    // 写操作刻意不走 mock 回退：下载会真实写入磁盘并驱动「已下载」状态。
    // 一旦真实后端发起/轮询失败就降级到演示数据，会产生 0→100% 的假进度并提示「下载完成」，
    // 但磁盘上没有任何模型文件（历史事故：失败被伪造为成功）。失败必须显式抛给调用方。
    return this.inner.startModelDownload(modelId, options, onProgress)
  }

  pauseModelDownload(taskId: string) {
    // 写操作不走 mock 回退：暂停必须真实作用于后端下载任务
    return this.inner.pauseModelDownload(taskId)
  }

  resumeModelDownload(taskId: string) {
    // 假契约修复：恢复下载不支持，明确报错而非伪装成功（hook 会以重新 start 方式绕过）
    return this.inner.resumeModelDownload(taskId)
  }

  cancelModelDownload(taskId: string) {
    // 写操作不走 mock 回退：取消必须真实终止后端子进程，否则磁盘写入仍在继续
    return this.inner.cancelModelDownload(taskId)
  }

  getDownloadTasks() {
    return this.withFallback(
      'getDownloadTasks',
      () => this.inner.getDownloadTasks(),
      () => mockApiClient.getDownloadTasks()
    )
  }

  updateModelStoragePath(newPath: string) {
    return this.withFallback(
      'updateModelStoragePath',
      () => this.inner.updateModelStoragePath(newPath),
      () => mockApiClient.updateModelStoragePath(newPath)
    )
  }

  rescanModels() {
    return this.withFallback(
      'rescanModels',
      () => this.inner.rescanModels(),
      () => mockApiClient.rescanModels()
    )
  }

  updateRuntimeParams(params: any) {
    return this.withFallback(
      'updateRuntimeParams',
      () => this.inner.updateRuntimeParams(params),
      () => mockApiClient.updateRuntimeParams(params)
    )
  }

  getThinkingMode() {
    return this.withFallback(
      'getThinkingMode',
      () => this.inner.getThinkingMode(),
      () => mockApiClient.getThinkingMode()
    )
  }

  setThinkingMode(enableThinking: boolean) {
    // 写操作不走 mock 回退：持久化失败必须显式透出，避免静默伪装成功导致启动参数与开关不一致
    return this.inner.setThinkingMode(enableThinking)
  }

  setEngineLanguage(language: string) {
    return this.withFallback(
      'setEngineLanguage',
      () => this.inner.setEngineLanguage(language),
      () => mockApiClient.setEngineLanguage(language)
    )
  }

  saveModelParams(modelId: string, params: any) {
    return this.withFallback(
      'saveModelParams',
      () => this.inner.saveModelParams(modelId, params),
      () => mockApiClient.saveModelParams(modelId, params)
    )
  }

  async getModelParams(modelId: string): Promise<ModelParamsResponse> {
    return this.withFallback(
      'getModelParams',
      () => this.inner.getModelParams(modelId),
      () => mockApiClient.getModelParams(modelId)
    )
  }

  switchModel(
    modelId: string,
    source?: string,
    localPath?: string,
    modelName?: string,
    isEmbedding?: boolean
  ) {
    return this.withFallback(
      'switchModel',
      () => this.inner.switchModel(modelId, source, localPath, modelName, isEmbedding),
      () => mockApiClient.switchModel(modelId, source, localPath, modelName)
    )
  }

  resetDowngrade() {
    return this.withFallback(
      'resetDowngrade',
      () => this.inner.resetDowngrade(),
      () => mockApiClient.resetDowngrade()
    )
  }

  startEngine(options?: { mode?: 'language' | 'embedding'; modelId?: string }) {
    return this.withFallback(
      'startEngine',
      () => this.inner.startEngine(options),
      () => mockApiClient.startEngine()
    )
  }

  stopEngine() {
    return this.withFallback(
      'stopEngine',
      () => this.inner.stopEngine(),
      () => mockApiClient.stopEngine()
    )
  }

  getEngineLogs() {
    return this.withFallback(
      'getEngineLogs',
      () => this.inner.getEngineLogs(),
      () => mockApiClient.getEngineLogs()
    )
  }

  clearEngineLogs() {
    return this.withFallback(
      'clearEngineLogs',
      () => this.inner.clearEngineLogs(),
      () => mockApiClient.clearEngineLogs()
    )
  }

  addCustomModel(url: string) {
    // 写操作刻意不走 mock 回退：URL 解析/嗅探失败的具体原因必须显式透出给用户，
    // 静默降级到演示数据会伪装"添加成功"，误导用户
    return this.inner.addCustomModel(url)
  }

  deleteModel(modelId: string, localPath?: string) {
    // 写操作刻意不走 mock 回退：删除是不可逆的磁盘操作，失败原因必须显式透出给用户
    return this.inner.deleteModel(modelId, localPath)
  }

  removeCustomModel(modelId: string) {
    // 写操作刻意不走 mock 回退：移除配置条目的失败原因必须显式透出给用户
    return this.inner.removeCustomModel(modelId)
  }

  consumeUiIntent() {
    // 读操作 + 幂等消费：取不到时降级为「无待消费意图」，不阻塞前端挂载
    return this.withFallback(
      'consumeUiIntent',
      () => this.inner.consumeUiIntent(),
      () => mockApiClient.consumeUiIntent()
    )
  }
}

/**
 * 装配点（Provider）：整个应用中唯一允许创建客户端实例的地方。
 * - 浏览器/测试环境（无 Tauri）：直接使用 mock（演示数据模式）
 * - Tauri 环境：HTTP 客户端 + 失败回退装饰器（回退时记录告警日志）
 *
 * 测试通过 setEngineApiClient() 注入受控 fake，即可经由同一 seam
 * 驱动 store / hook / 组件，摆脱对 mock-client 演示数据的隐式依赖。
 */
let instance: IEngineApiClient | null = null

/**
 * 是否运行在 Tauri WebView 中（浏览器/测试环境为 false）
 *
 * 供 provider 装配与 Tauri 事件桥接（src/lib/engine-ui-intent.ts）共用：
 * 非 Tauri 环境下 `@tauri-apps/api` 的 listen/invoke 均不可用。
 */
export function isTauriEnvironment(): boolean {
  return typeof window !== 'undefined' && !!(window as any).__TAURI_INTERNALS__
}

function assemble(): IEngineApiClient {
  if (!isTauriEnvironment()) {
    return mockApiClient
  }
  // HttpEngineApiClient 改为顶部静态导入：client.ts 无顶层副作用（仅类型与 DownloadTaskPoller），
  // 且 mock-client 本就静态依赖 client.ts，此处不能使用 require（浏览器 ESM 无 require，会抛 ReferenceError）
  return new FallbackEngineApiClient(new HttpEngineApiClient())
}

/**
 * 获取全局引擎 API 客户端单例（惰性装配）
 */
export function getEngineApiClient(): IEngineApiClient {
  if (!instance) instance = assemble()
  return instance
}

/**
 * 测试注入口：替换全局客户端实例（传 null 恢复默认装配）
 */
export function setEngineApiClient(client: IEngineApiClient | null): void {
  instance = client
}

/**
 * 是否处于演示数据（mock）模式 —— 供 App 顶部沙盒徽标展示
 */
export function isMockMode(): boolean {
  return getEngineApiClient() === mockApiClient
}

/**
 * 惰性转发单例：保持与旧 engineApiClient 相同的使用形态（engineApiClient.xxx()），
 * 属性访问时实时解析到当前装配/注入的实例，兼容测试注入口替换。
 */
export const engineApiClient: IEngineApiClient = new Proxy({} as IEngineApiClient, {
  get: (_target, prop: string) => {
    const client = getEngineApiClient() as any
    const value = client[prop]
    return typeof value === 'function' ? value.bind(client) : value
  }
})
