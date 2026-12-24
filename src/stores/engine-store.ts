import { create } from 'zustand'
import {
  EngineStatusResponse,
  EngineItem,
  ModelItem,
  RuntimeParams,
  ModelParamsResponse,
  DownloadProgressEvent
} from '../api/types'
import { engineApiClient } from '../api/provider'
import { RegionDetectionResult, regionDetector } from '../lib/region-detector'
import { i18nScope, t } from '../languages'
import type { SupportedLanguage } from '../lib/language'
import { resolveToAbsolutePath } from '../lib/path-utils'
import { matchEngineModel, mergeScannedWithRecommended } from '../lib/model-resolver'
import { captureEvent } from '../lib/posthog'
import { toast } from '../components/common/Toast'
import { formatBackendMessage, parseBackendI18nCode } from '../lib/backend-i18n'

function extractFormattedErrorMessage(err: unknown): string | undefined {
  const raw =
    err instanceof Error
      ? err.message
      : typeof err === 'string'
        ? err
        : typeof err === 'object' &&
            err !== null &&
            'message' in err &&
            typeof (err as { message?: unknown }).message === 'string'
          ? (err as { message: string }).message
          : undefined
  const trimmed = raw?.trim()
  if (!trimmed) return undefined
  return formatBackendMessage(trimmed).trim() || undefined
}

/** 区域探测本地缓存键（24h TTL，仅存非敏感区域与镜像源信息） */
export const REGION_CACHE_STORAGE_KEY = 'firefly_region_detection_cache_v1'
export const REGION_CACHE_TTL_MS = 24 * 60 * 60 * 1000
export const REGION_DETECT_TIMEOUT_MS = 3000

let inFlightRegionDetection: Promise<RegionDetectionResult | null> | null = null

function isValidRegionResult(val: unknown): val is RegionDetectionResult {
  if (!val || typeof val !== 'object') return false
  const candidate = val as Partial<RegionDetectionResult>
  return (
    (candidate.region === 'cn' || candidate.region === 'global') &&
    typeof candidate.timestamp === 'number' &&
    Boolean(candidate.activeMirror) &&
    typeof candidate.activeMirror?.modelscope === 'string' &&
    typeof candidate.activeMirror?.huggingface === 'string' &&
    typeof candidate.activeMirror?.githubRelease === 'string'
  )
}

function readPersistedRegionCache(): RegionDetectionResult | null {
  if (typeof window === 'undefined' || !window.localStorage) return null
  try {
    const raw = window.localStorage.getItem(REGION_CACHE_STORAGE_KEY)
    if (!raw) return null
    const parsed: unknown = JSON.parse(raw)
    if (!isValidRegionResult(parsed)) return null
    if (Date.now() - parsed.timestamp >= REGION_CACHE_TTL_MS) return null
    return parsed
  } catch {
    return null
  }
}

function writePersistedRegionCache(info: RegionDetectionResult): void {
  if (typeof window === 'undefined' || !window.localStorage) return
  try {
    window.localStorage.setItem(REGION_CACHE_STORAGE_KEY, JSON.stringify(info))
  } catch {
    // 忽略私密模式/配额满导致的本地存储异常
  }
}

/** 仅用于单元测试重置区域探测 singleflight 状态 */
export function __resetRegionDetectionForTest(): void {
  inFlightRegionDetection = null
}

/**
 * 统一从 Tauri 字符串拒绝、Error 实例或带 message 字段的对象中提取原始非空错误串（不做翻译）。
 */
function extractRawError(err: unknown): string | null {
  if (typeof err === 'string') {
    const trimmed = err.trim()
    return trimmed.length > 0 ? trimmed : null
  }
  if (err instanceof Error) {
    const trimmed = err.message?.trim()
    return trimmed ? trimmed : null
  }
  if (err && typeof err === 'object' && 'message' in err) {
    const msg = (err as { message?: unknown }).message
    if (typeof msg === 'string' && msg.trim().length > 0) {
      return msg.trim()
    }
  }
  return null
}

/**
 * 判断列表中的模型是否就是后端当前运行的模型。
 * 后端 current_model 是 GGUF 文件完整路径（也可能为模型 ID/名称）。
 *
 * 匹配规则统一收敛到 `matchEngineModel`（与首页 / Footer 的展示判定同源），
 * 避免「首页能识别运行中模型、模型列表却反查失败仍显示『激活并启动』」的口径分裂。
 * 该函数历史上只看 name/id/localPath，遇到「current_model 为物理路径 + 列表条目 localPath 缺失」
 * 时必然失配，导致 activeModelKey 恒为 null。
 */
function matchCurrentModel(model: ModelItem, currentModel: string): boolean {
  return matchEngineModel(model, currentModel)
}

/**
 * 运行时参数浅比较（RuntimeParams 为扁平结构）。
 *
 * 用途：引擎状态轮询（Footer 每 2.5s 一次）返回的 `runtime_params` 每次都是后端 JSON
 * 反序列化出的全新对象，若无条件覆盖 store，`runtimeParams` 的引用会每 2.5s 抖动一次，
 * 所有以它为依赖的 UI（模型参数抽屉、仪表盘）都会被无谓重算 / 重渲染。
 */
function isRuntimeParamsEqual(a?: RuntimeParams | null, b?: RuntimeParams | null): boolean {
  if (a === b) return true
  if (!a || !b) return false
  const keys = new Set([...Object.keys(a), ...Object.keys(b)])
  const ra = a as unknown as Record<string, unknown>
  const rb = b as unknown as Record<string, unknown>
  for (const key of keys) {
    if (ra[key] !== rb[key]) return false
  }
  return true
}

/**
 * 统一映射后端下载进度事件到前端 EngineDownloadState：
 * - `completed` 仅由权威终态 `progress.status === 'completed'` 判定，禁止用 `percent >= 100`
 *   提前翻转完成（后端解压主包与下载 CUDA 运行时阶段均可能处于 percent=100 + status=downloading）；
 * - 消除嵌套三元并供 startEngineDownload 与 syncActiveEngineTasks 共享。
 */
function mapEngineDownloadProgress(
  progress: DownloadProgressEvent,
  backend: string
): EngineDownloadState {
  const isDone = progress.status === 'completed'
  const isTerminalFailure = progress.status === 'error' || progress.status === 'canceled'
  let nextStatus: EngineDownloadState['status'] = 'downloading'
  if (isDone) {
    nextStatus = 'completed'
  } else if (progress.status === 'error') {
    nextStatus = 'error'
  } else if (progress.status === 'canceled') {
    nextStatus = 'idle'
  } else if (progress.percent >= 100) {
    nextStatus = 'extracting'
  }
  return {
    isDownloading: !isDone && !isTerminalFailure,
    progress: isDone ? 100 : progress.percent,
    receivedBytes: progress.receivedBytes,
    totalBytes: progress.totalBytes,
    speedBps: progress.speedBps,
    sourceName: progress.sourceName,
    status: nextStatus,
    currentBackend: backend,
    error: progress.error
  }
}

/** 冷启动首帧与多处并发拉取引擎状态时的飞行中请求复用 */
let inFlightStatusPromise: Promise<void> | null = null

export interface EngineDownloadState {
  isDownloading: boolean
  progress: number
  speedBps: number
  receivedBytes: number
  totalBytes: number
  status: 'idle' | 'downloading' | 'extracting' | 'completed' | 'error'
  error?: string
  currentBackend?: string
  sourceName?: string
}

interface EngineStoreState {
  // 状态数据
  engineStatus: EngineStatusResponse | null
  engineList: EngineItem[]
  engineDownloadState: EngineDownloadState
  models: ModelItem[]
  modelsDir: string
  activeModelKey: string | null
  activeLanguageModelKey: string | null
  activeEmbeddingModelKey: string | null
  runtimeParams: RuntimeParams
  regionInfo: RegionDetectionResult | null
  loading: boolean
  switchingBackend: string | null
  error: string | null
  logs: string[]
  logsLoading: boolean
  /** 自由添加成功信号：面板据此切换到新模型所属来源页签（seq 保证同来源连续添加也能触发） */
  lastAddedSource: { source: string; seq: number } | null
  /** 顶层 Tab 导航器（由 App.tsx 挂载时注册，供任意启动入口在引擎未就绪时统一跳往「引擎与硬件」页） */
  tabNavigator: ((tab: string) => void) | null
  /** 引擎卡片聚焦信号：跳转到「引擎与硬件」页后触发 EngineTable 平滑定位与高亮 */
  engineTableFocusSeq: number

  // 动作
  setTabNavigator: (nav: ((tab: string) => void) | null) => void
  navigateToEngineTab: () => void
  checkEngineReadyForStart: () => Promise<{
    ready: boolean
    reason?: 'downloading' | 'not_installed'
    message?: string
  }>
  fetchEngineStatus: (silent?: boolean) => Promise<void>
  fetchEngineList: () => Promise<void>
  startEngineDownload: (backend?: string) => Promise<boolean>
  ensureBestEngineOnStartup: () => Promise<boolean>
  syncActiveEngineTasks: () => Promise<void>
  fetchModels: (source?: string) => Promise<void>
  switchEngine: (backend: string) => Promise<boolean>
  deleteEngine: (backend: string) => Promise<boolean>
  switchModel: (
    modelId: string,
    source?: string,
    localPath?: string,
    modelName?: string,
    isEmbedding?: boolean
  ) => Promise<boolean>
  updateStoragePath: (newPath: string) => Promise<{ ok: boolean; error?: string }>
  rescanModels: () => Promise<void>
  updateRuntimeParams: (params: Partial<RuntimeParams>) => Promise<boolean>
  saveModelParams: (modelId: string, params: RuntimeParams) => Promise<boolean>
  getModelParams: (modelId: string) => Promise<ModelParamsResponse | undefined>
  addCustomModel: (url: string) => Promise<{ ok: boolean; error?: string }>
  deleteModel: (modelId: string, localPath?: string) => Promise<boolean>
  removeCustomModel: (modelId: string) => Promise<boolean>
  activateAndStart: (
    modelId: string,
    source?: string,
    localPath?: string,
    modelName?: string,
    isEmbedding?: boolean
  ) => Promise<boolean>
  runRegionDetection: (force?: boolean) => Promise<void>
  ensureRegionDetected: () => Promise<RegionDetectionResult | null>
  resetDowngrade: () => Promise<boolean>
  startEngine: (options?: { mode?: 'language' | 'embedding'; modelId?: string }) => Promise<boolean>
  stopEngine: () => Promise<boolean>
  fetchLogs: () => Promise<void>
  clearLogs: () => Promise<boolean>
}

export const useEngineStore = create<EngineStoreState>((set, get) => ({
  engineStatus: null,
  engineList: [],
  engineDownloadState: {
    isDownloading: false,
    progress: 0,
    speedBps: 0,
    receivedBytes: 0,
    totalBytes: 0,
    status: 'idle'
  },
  models: [],
  modelsDir: resolveToAbsolutePath('build/extraResources/models'),
  activeModelKey: null,
  activeLanguageModelKey: null,
  activeEmbeddingModelKey: null,
  runtimeParams: {
    n_gpu_layers: 24,
    threads: 8,
    ctx_size: 4096,
    batch_size: 512,
    ubatch_size: 256
  },
  regionInfo: null,
  loading: false,
  switchingBackend: null,
  error: null,
  logs: [],
  logsLoading: false,
  lastAddedSource: null,
  tabNavigator: null,
  engineTableFocusSeq: 0,

  setTabNavigator: nav => set({ tabNavigator: nav }),

  navigateToEngineTab: () => {
    set(s => ({ engineTableFocusSeq: s.engineTableFocusSeq + 1 }))
    get().tabNavigator?.('engine')
  },

  checkEngineReadyForStart: async () => {
    // 1. 先检查引擎下载 / 解压进行态，避免用户误触发无效启动并第一时间引导至下载进度页
    const dl = get().engineDownloadState
    if (dl.isDownloading || dl.status === 'downloading' || dl.status === 'extracting') {
      const msg =
        dl.status === 'extracting'
          ? t('计算引擎正在解压安装，请稍候完成后再启动服务')
          : t('计算引擎正在下载中，请等待下载完毕后再启动服务')
      toast.warning(msg, 5000, 'engine-start-blocked')
      get().navigateToEngineTab()
      return { ready: false, reason: 'downloading', message: msg }
    }

    // 2. 若引擎列表尚未拉取，先刷新一次再判定安装态，避免空列表漏判
    let list = get().engineList
    if (!Array.isArray(list) || list.length === 0) {
      await get().fetchEngineList()
      list = get().engineList
    }

    // 3. 再次校验（刷新期间可能检测到活跃下载任务）
    const dlAfterFetch = get().engineDownloadState
    if (
      dlAfterFetch.isDownloading ||
      dlAfterFetch.status === 'downloading' ||
      dlAfterFetch.status === 'extracting'
    ) {
      const msg =
        dlAfterFetch.status === 'extracting'
          ? t('计算引擎正在解压安装，请稍候完成后再启动服务')
          : t('计算引擎正在下载中，请等待下载完毕后再启动服务')
      toast.warning(msg, 5000, 'engine-start-blocked')
      get().navigateToEngineTab()
      return { ready: false, reason: 'downloading', message: msg }
    }

    // 4. 引擎列表已加载但无任何已安装引擎：跳转「引擎与硬件」页引导下载
    const hasInstalledEngine = Array.isArray(list) && list.some(e => e.isInstalled)
    if (Array.isArray(list) && list.length > 0 && !hasInstalledEngine) {
      const msg = t('尚未安装计算引擎，请先在此页下载适配您设备的引擎后再启动')
      toast.warning(msg, 5000, 'engine-start-blocked')
      get().navigateToEngineTab()
      return { ready: false, reason: 'not_installed', message: msg }
    }

    return { ready: true }
  },

  fetchEngineStatus: async (silent?: boolean) => {
    if (inFlightStatusPromise) {
      return inFlightStatusPromise
    }
    let run: Promise<void> | null = null
    run = (async () => {
    try {
      // silent 模式（后台轮询）不翻转 loading，避免按钮等 UI 因轮询而闪动
      if (!silent) set({ loading: true, error: null })
      const status = await engineApiClient.getEngineStatus()
      const resolvedDir = status.models_dir
        ? resolveToAbsolutePath(status.models_dir)
        : get().modelsDir
      // 内容未变则保留旧引用，避免轮询把 runtimeParams 的引用每 2.5s 抖一次（见 isRuntimeParamsEqual 注释）
      const prevRuntimeParams = get().runtimeParams
      const nextRuntimeParams =
        status.runtime_params && !isRuntimeParamsEqual(status.runtime_params, prevRuntimeParams)
          ? status.runtime_params
          : prevRuntimeParams
      const shouldClearStaleError =
        !status.last_error && (status.status === 'ready' || status.status === 'starting')
      set({
        engineStatus: status,
        modelsDir: resolvedDir,
        runtimeParams: nextRuntimeParams,
        ...(shouldClearStaleError ? { error: null } : {}),
        ...(silent ? {} : { loading: false })
      })

      // 依据后端 current_model 反查 activeModelKey（当前进程实际运行 / 正在加载的模型）。
      // 反查失败或后端未上报时必须显式清空：运行态键只能由引擎上报派生，
      // 绝不允许残留上一次的值（否则重启期间会把旧模型继续标成「已启动/启动中」）。
      {
        const currentModels = get().models
        const reported = status.current_model
        if (!reported) {
          // 后端明确没有运行 / 加载中的模型 → 必须清空，杜绝残留值被当作运行态
          if (get().activeModelKey !== null) {
            set({ activeModelKey: null })
          }
        } else if (currentModels.length > 0) {
          // 列表未就绪时无法反查，保持原值，等 fetchModels 再对齐
          const matched = currentModels.find(m => matchCurrentModel(m, reported))
          const realKey = matched ? `${matched.id}@${matched.source}` : null
          if (get().activeModelKey !== realKey) {
            set({ activeModelKey: realKey })
          }
        }
      }

      // 双槽位解耦映射：持久化的语言模型与嵌入模型槽位
      const currentModels = get().models
      if (status.active_language_model) {
        const langPref = status.active_language_model
        const matchedLang = currentModels.find(
          m =>
            !m.isEmbedding &&
            (m.id === langPref ||
              `${m.id}@${m.source}` === langPref ||
              matchCurrentModel(m, langPref))
        )
        const langKey = matchedLang ? `${matchedLang.id}@${matchedLang.source}` : langPref
        if (get().activeLanguageModelKey !== langKey) {
          set({ activeLanguageModelKey: langKey })
        }
      }
      if (status.active_embedding_model) {
        const embPref = status.active_embedding_model
        const matchedEmb = currentModels.find(
          m =>
            m.isEmbedding &&
            (m.id === embPref || `${m.id}@${m.source}` === embPref || matchCurrentModel(m, embPref))
        )
        const embKey = matchedEmb ? `${matchedEmb.id}@${matchedEmb.source}` : embPref
        if (get().activeEmbeddingModelKey !== embKey) {
          set({ activeEmbeddingModelKey: embKey })
        }
      }
    } catch (e: unknown) {
      set({
        error: extractRawError(e) || t('获取引擎状态失败'),
        ...(silent ? {} : { loading: false })
      })
    } finally {
      if (inFlightStatusPromise === run) {
        inFlightStatusPromise = null
      }
    }
    })()
    inFlightStatusPromise = run
    return run
  },

  fetchEngineList: async () => {
    try {
      const list = await engineApiClient.getEngineList()
      set({ engineList: list })
    } catch (e: any) {
      console.error('获取引擎列表失败:', e)
    }
  },

  startEngineDownload: async (backend?: string) => {
    const effectiveBackend = backend || 'auto'
    if (get().engineDownloadState.isDownloading) {
      return false
    }

    // 区域探测单点闸口：下载引擎前确保镜像源探测就绪（24h 缓存 + 3s fail-open）
    await get().ensureRegionDetected()

    set({
      engineDownloadState: {
        isDownloading: true,
        progress: 0,
        speedBps: 0,
        receivedBytes: 0,
        totalBytes: 0,
        status: 'downloading',
        currentBackend: effectiveBackend,
        error: undefined
      }
    })

    try {
      const res = await engineApiClient.downloadEngine(
        effectiveBackend,
        (progress: DownloadProgressEvent) => {
          set({
            engineDownloadState: mapEngineDownloadProgress(progress, effectiveBackend)
          })
        }
      )

      if (res.success) {
        set({
          error: null,
          engineDownloadState: {
            isDownloading: false,
            progress: 100,
            speedBps: 0,
            receivedBytes: 0,
            totalBytes: 0,
            status: 'completed',
            currentBackend: effectiveBackend
          }
        })
        await get().fetchEngineList()
        await get().fetchEngineStatus(true)
        toast.success(t('引擎更新并部署成功'))
        return true
      } else {
        throw new Error(t('下载未正常完成'))
      }
    } catch (err: unknown) {
      const detail = extractFormattedErrorMessage(err)
      console.error('引擎下载失败:', effectiveBackend, detail || err)
      set({
        engineDownloadState: {
          isDownloading: false,
          progress: 0,
          speedBps: 0,
          receivedBytes: 0,
          totalBytes: 0,
          status: 'error',
          error: detail || t('引擎下载失败'),
          currentBackend: effectiveBackend
        }
      })
      toast.error(detail || t('引擎下载失败，请检查网络连接后重试'))
      return false
    }
  },

  ensureBestEngineOnStartup: async () => {
    // 1. 优先同步并附着后端启动自检已发起的在途引擎下载任务，避免重复发起
    await get().syncActiveEngineTasks()
    if (get().engineDownloadState.isDownloading) {
      return true
    }

    // 2. 拉取最新引擎列表并定位硬件最佳引擎（与模型是否下载完全无关）
    let currentEngineList = get().engineList
    if (!currentEngineList || currentEngineList.length === 0) {
      await get().fetchEngineList()
      currentEngineList = get().engineList
    }

    const bestEngine =
      (currentEngineList || []).find(e => e.isRecommended) ||
      (currentEngineList || []).find(e => e.matchType === 'best') ||
      (currentEngineList || [])[0]

    if (!bestEngine || bestEngine.isInstalled) {
      return false
    }

    // 3. 最佳引擎尚未安装（含上次下载中途中断）：主动触发后台下载
    const targetBackend = bestEngine.backend || 'auto'
    void get().startEngineDownload(targetBackend)
    return true
  },

  syncActiveEngineTasks: async () => {
    try {
      if (get().engineDownloadState.isDownloading) return
      const backendTasks = await engineApiClient.getDownloadTasks()
      if (!Array.isArray(backendTasks)) return
      const engineTask = backendTasks.find(
        task =>
          task.modelId?.startsWith('engine-') &&
          (task.status === 'downloading' || task.status === 'pending')
      )
      if (engineTask && engineTask.taskId) {
        const backend = engineTask.modelId.replace('engine-', '')
        set({
          engineDownloadState: {
            isDownloading: true,
            progress: engineTask.percent || 0,
            receivedBytes: engineTask.receivedBytes || 0,
            totalBytes: engineTask.totalBytes || 0,
            speedBps: engineTask.speedBps || 0,
            status: 'downloading',
            currentBackend: backend,
            sourceName: engineTask.sourceName,
            error: engineTask.error
          }
        })

        // 持续轮询后端在途任务直到终态，确保进度实时刷新并在完成后刷新引擎列表与状态
        if (engineApiClient.pollEngineDownloadTask) {
          void (async () => {
            try {
              const res = await engineApiClient.pollEngineDownloadTask!(
                engineTask.taskId,
                backend,
                (progress: DownloadProgressEvent) => {
                  set({
                    engineDownloadState: mapEngineDownloadProgress(progress, backend)
                  })
                }
              )
              if (res.success) {
                set({
                  error: null,
                  engineDownloadState: {
                    isDownloading: false,
                    progress: 100,
                    speedBps: 0,
                    receivedBytes: 0,
                    totalBytes: 0,
                    status: 'completed',
                    currentBackend: backend
                  }
                })
                await get().fetchEngineList()
                await get().fetchEngineStatus(true)
                toast.success(t('引擎更新并部署成功'))
              } else {
                set({
                  engineDownloadState: {
                    isDownloading: false,
                    progress: 0,
                    speedBps: 0,
                    receivedBytes: 0,
                    totalBytes: 0,
                    status: 'idle',
                    currentBackend: backend
                  }
                })
              }
            } catch (err: unknown) {
              const detail = extractFormattedErrorMessage(err)
              console.error('轮询后台引擎下载任务失败:', backend, detail || err)
              set({
                engineDownloadState: {
                  isDownloading: false,
                  progress: 0,
                  speedBps: 0,
                  receivedBytes: 0,
                  totalBytes: 0,
                  status: 'error',
                  error: detail || t('引擎下载失败'),
                  currentBackend: backend
                }
              })
              toast.error(detail || t('引擎下载失败，请检查网络连接后重试'))
            }
          })()
        }
      }
    } catch (e) {
      console.warn('同步引擎下载任务失败:', e)
    }
  },

  fetchModels: async (source?: string) => {
    try {
      const [rawModels, { modelMetadataService }] = await Promise.all([
        engineApiClient.listModels(source),
        import('../lib/model-metadata-service')
      ])
      const recommendedList = modelMetadataService.getModelsForLanguage(
        (i18nScope.activeLanguage as SupportedLanguage) || 'zh-CN'
      )
      const models = mergeScannedWithRecommended(recommendedList, rawModels)
      set({ models })

      // 确定激活模型 Key：
      // 1. 语言模型槽位：优先对齐后端已持久化的 active_language_model；否则选第一个已下载的语言模型，再兜底推荐模型
      // 2. 嵌入模型槽位：优先对齐后端已持久化的 active_embedding_model；否则选 WeMM 或首个已下载 embedding 模型
      const engineStatus = get().engineStatus
      const langModels = models.filter(m => !m.isEmbedding)
      const embModels = models.filter(m => m.isEmbedding)

      let targetLangKey = get().activeLanguageModelKey
      if (engineStatus?.active_language_model) {
        const matched = langModels.find(
          m =>
            m.id === engineStatus.active_language_model ||
            `${m.id}@${m.source}` === engineStatus.active_language_model ||
            matchCurrentModel(m, engineStatus.active_language_model!)
        )
        if (matched && matched.isDownloaded) {
          targetLangKey = `${matched.id}@${matched.source}`
        } else {
          targetLangKey = null
        }
      }
      if (!targetLangKey && langModels.length > 0) {
        // 严格约束：只有已下载的模型才允许作为默认激活语言模型，未下载模型绝不可为已激活
        const initialLang = langModels.find(m => m.isDownloaded)
        if (initialLang) targetLangKey = `${initialLang.id}@${initialLang.source}`
      }

      let targetEmbKey = get().activeEmbeddingModelKey
      if (engineStatus?.active_embedding_model) {
        const matched = embModels.find(
          m =>
            m.id === engineStatus.active_embedding_model ||
            `${m.id}@${m.source}` === engineStatus.active_embedding_model ||
            matchCurrentModel(m, engineStatus.active_embedding_model!)
        )
        if (matched && matched.isDownloaded) {
          targetEmbKey = `${matched.id}@${matched.source}`
        } else {
          targetEmbKey = null
        }
      }
      if (!targetEmbKey && embModels.length > 0) {
        // 严格约束：只有已下载的模型才允许作为默认激活嵌入模型
        const initialEmb = embModels.find(m => m.isDownloaded)
        if (initialEmb) targetEmbKey = `${initialEmb.id}@${initialEmb.source}`
      }

      // 运行态 activeModelKey 严格由引擎上报的 current_model 派生：
      // 引擎未运行 / 尚未解析出模型时保持 null，绝不用「槽位激活态」或「首个已下载模型」兜底。
      // 历史上这里用 targetLangKey 兜底，导致重启期间（current_model 尚未上报）把列表第一行
      // 的已下载模型误标成「启动中」，而真正被加载的激活模型反而不显示。
      let targetActiveKey: string | null = null
      if (engineStatus?.current_model) {
        const activeItem = models.find(m => matchCurrentModel(m, engineStatus.current_model!))
        targetActiveKey =
          activeItem && activeItem.isDownloaded ? `${activeItem.id}@${activeItem.source}` : null
      } else if (
        get().activeModelKey &&
        models.some(m => `${m.id}@${m.source}` === get().activeModelKey)
      ) {
        // 状态快照暂时缺失（如刚启动尚未拿到 status）时保留已确认的运行态，但不新造
        targetActiveKey = get().activeModelKey
      }

      set({
        activeLanguageModelKey: targetLangKey,
        activeEmbeddingModelKey: targetEmbKey,
        activeModelKey: targetActiveKey
      })
    } catch (e: any) {
      console.error('获取模型列表失败:', e)
    }
  },

  switchModel: async (
    modelId: string,
    source?: string,
    localPath?: string,
    modelName?: string,
    isEmbedding?: boolean
  ) => {
    try {
      set({ loading: true })
      const models = get().models
      const matched = models.find(m => m.id === modelId && (!source || m.source === source))
      const effectiveLocalPath = localPath || matched?.localPath
      const effectiveModelName = modelName || matched?.name
      const effectiveIsEmbedding =
        isEmbedding !== undefined
          ? isEmbedding
          : matched?.isEmbedding || modelId.toLowerCase().includes('wemm')
      const res = await engineApiClient.switchModel(
        modelId,
        source,
        effectiveLocalPath,
        effectiveModelName,
        effectiveIsEmbedding
      )
      if (res.success) {
        captureEvent('切换模型', {
          modelId,
          source: source || 'modelscope',
          isEmbedding: effectiveIsEmbedding
        })
        const key = matched
          ? `${matched.id}@${matched.source}`
          : `${modelId}@${source || 'modelscope'}`
        // 切换只更新「配置槽位」（用户偏好），绝不宣称模型已进入运行态：
        // - 语言模型与嵌入模型各自独立持有激活槽位，二者可同时处于「已激活」；
        // - 但引擎进程同一时刻只运行一个模型，「已启动」由 /api/engine/status 的
        //   current_model（后端 running_model）独占表达，且切换并不触发进程重启。
        // 因此这里不改写 activeModelKey / engineStatus.current_model，避免把
        // 「刚切换的模型」误标为「已启动」（曾导致语言模型在跑时嵌入模型也显示已启动、无法手动切换）。
        set(state => ({
          activeLanguageModelKey: effectiveIsEmbedding ? state.activeLanguageModelKey : key,
          activeEmbeddingModelKey: effectiveIsEmbedding ? key : state.activeEmbeddingModelKey
        }))
        return true
      }
      return false
    } catch (e: any) {
      console.error('切换模型失败:', e)
      return false
    } finally {
      set({ loading: false })
    }
  },

  switchEngine: async (backend: string) => {
    try {
      set({ switchingBackend: backend })
      const res = await engineApiClient.switchEngine(backend)
      if (res.success) {
        captureEvent('切换生效引擎', { backend })
        set(state => ({
          engineStatus: state.engineStatus
            ? { ...state.engineStatus, active_backend: backend }
            : state.engineStatus,
          engineList: state.engineList.map(e => ({
            ...e,
            isCurrent: e.backend === backend || (backend === 'cpu' && e.backend.startsWith('cpu'))
          }))
        }))
        await Promise.all([get().fetchEngineStatus(), get().fetchEngineList()])
        toast.success(formatBackendMessage(res.message) || t('已成功切换引擎'))
        return true
      }
      toast.error(formatBackendMessage(res.error || res.message) || t('切换引擎失败'))
      return false
    } catch (e: any) {
      console.error('切换引擎失败:', e)
      toast.error(formatBackendMessage(e.message) || t('切换引擎异常'))
      return false
    } finally {
      set({ switchingBackend: null })
    }
  },

  deleteEngine: async (backend: string) => {
    try {
      const res = await engineApiClient.deleteEngine(backend)
      if (res.success) {
        // 乐观更新：立即从列表中移除，避免后端异步删除导致的 UI 延迟（需二次点击才能看到删除态）
        set({ engineList: get().engineList.filter(e => e.backend !== backend) })
        await Promise.all([get().fetchEngineStatus(), get().fetchEngineList()])
        return true
      }
      return false
    } catch (e: any) {
      console.error('删除引擎失败:', e)
      return false
    }
  },

  updateStoragePath: async (newPath: string) => {
    try {
      const resolvedPath = resolveToAbsolutePath(newPath)
      const res = await engineApiClient.updateModelStoragePath(resolvedPath)
      if (res.success) {
        captureEvent('更新模型存储路径')
        set({ modelsDir: resolvedPath })
        await get().fetchModels()
        return { ok: true }
      }
      const formatted = formatBackendMessage(res?.error, res?.code)
      return { ok: false, error: formatted || undefined }
    } catch (e: any) {
      console.error('更新存储路径失败:', e)
      const formatted = formatBackendMessage(e?.message, e?.code)
      return { ok: false, error: formatted || undefined }
    }
  },

  rescanModels: async () => {
    try {
      const [scanned, { modelMetadataService }] = await Promise.all([
        engineApiClient.rescanModels(),
        import('../lib/model-metadata-service')
      ])
      // 与 fetchModels 一致：以当前语言推荐底表合并扫描结果，列签名 (recommendedList, scanned)
      const recommendedList = modelMetadataService.getModelsForLanguage(
        (i18nScope.activeLanguage as SupportedLanguage) || 'zh-CN'
      )
      const merged = mergeScannedWithRecommended(recommendedList, scanned)
      set({ models: merged })
    } catch (e: any) {
      console.error('重新扫描模型失败:', e)
    }
  },

  updateRuntimeParams: async (params: Partial<RuntimeParams>) => {
    try {
      const current = get().runtimeParams
      const merged = { ...current, ...params }
      // 强制微批约束：ubatch <= batch，防止底层内存访问断言崩溃
      if (merged.ubatch_size > merged.batch_size) {
        merged.ubatch_size = merged.batch_size
      }
      const res = await engineApiClient.updateRuntimeParams(merged)
      if (res.success) {
        set({ runtimeParams: merged })
        return true
      }
      return false
    } catch (e: any) {
      console.error('更新运行时参数失败:', e)
      return false
    }
  },

  saveModelParams: async (modelId: string, params: RuntimeParams) => {
    try {
      const res = await engineApiClient.saveModelParams(modelId, params)
      if (res.success) {
        // 如果当前保存的模型就是当前运行的模型，同步应用到运行时
        const activeKey = get().activeModelKey
        if (activeKey && activeKey.startsWith(`${modelId}@`)) {
          set({ runtimeParams: params })
        }
        return true
      }
      return false
    } catch (e: any) {
      console.error('保存模型专属参数失败:', e)
      return false
    }
  },

  getModelParams: async (modelId: string) => {
    try {
      return await engineApiClient.getModelParams(modelId)
    } catch (e: any) {
      console.error('获取模型专属参数失败:', e)
      return undefined
    }
  },

  addCustomModel: async (url: string) => {
    try {
      // 区域探测单点闸口：添加自定义模型嗅探前确保区域探测就绪
      await get().ensureRegionDetected()
      const model = await engineApiClient.addCustomModel(url)
      // 同 ID 覆盖（后端持久化同为覆盖语义），否则追加进列表
      set(state => {
        const idx = state.models.findIndex(m => m.id === model.id)
        if (idx >= 0) {
          const next = [...state.models]
          next[idx] = { ...next[idx], ...model }
          return { models: next }
        }
        return { models: [...state.models, model] }
      })
      // 通知面板切换到新模型所属来源页签，保证添加后可见
      set(state => ({
        lastAddedSource: {
          source: model.source,
          seq: (state.lastAddedSource?.seq ?? 0) + 1
        }
      }))
      // 仅记录来源，不上报 URL（可能含第三方私有地址）
      captureEvent('自由添加模型', { source: model.source })
      return { ok: true }
    } catch (e: any) {
      console.error('自由添加模型失败:', e)
      return { ok: false, error: e?.message || t('添加模型失败') }
    }
  },

  deleteModel: async (modelId: string, localPath?: string) => {
    try {
      const res = await engineApiClient.deleteModel(modelId, localPath)
      if (res.success) {
        // 若删除的是当前激活模型，同步清空前端所有激活槽位
        const removed = get().models.find(m => m.id === modelId)
        const removedKey = removed ? `${removed.id}@${removed.source}` : modelId
        if (get().activeModelKey === removedKey || get().activeModelKey?.startsWith(modelId)) {
          set({ activeModelKey: null })
        }
        if (
          get().activeLanguageModelKey === removedKey ||
          get().activeLanguageModelKey?.startsWith(modelId)
        ) {
          set({ activeLanguageModelKey: null })
        }
        if (
          get().activeEmbeddingModelKey === removedKey ||
          get().activeEmbeddingModelKey?.startsWith(modelId)
        ) {
          set({ activeEmbeddingModelKey: null })
        }
        // 删除后先刷新引擎状态（可能因正在运行被停止），再刷新模型列表保持 UI 与磁盘一致
        await get().fetchEngineStatus(true)
        await get().fetchModels()
        return true
      }
      return false
    } catch (e: any) {
      console.error('删除模型失败:', e)
      set({ error: e?.message || t('删除模型失败') })
      return false
    }
  },

  removeCustomModel: async (modelId: string) => {
    try {
      const res = await engineApiClient.removeCustomModel(modelId)
      if (res.success) {
        // 若移除的是当前激活条目，同步清空前端激活状态并刷新列表
        const removed = get().models.find(m => m.id === modelId)
        const removedKey = removed ? `${removed.id}@${removed.source}` : modelId
        if (get().activeModelKey === removedKey || get().activeModelKey?.startsWith(modelId)) {
          set({ activeModelKey: null })
        }
        if (
          get().activeLanguageModelKey === removedKey ||
          get().activeLanguageModelKey?.startsWith(modelId)
        ) {
          set({ activeLanguageModelKey: null })
        }
        if (
          get().activeEmbeddingModelKey === removedKey ||
          get().activeEmbeddingModelKey?.startsWith(modelId)
        ) {
          set({ activeEmbeddingModelKey: null })
        }
        await get().fetchEngineStatus(true)
        await get().fetchModels()
        return true
      }
      return false
    } catch (e: any) {
      console.error('移除自定义模型失败:', e)
      set({ error: e?.message || t('移除模型失败') })
      return false
    }
  },

  activateAndStart: async (
    modelId: string,
    source?: string,
    localPath?: string,
    modelName?: string,
    isEmbedding?: boolean
  ) => {
    // 统一前置守卫：若引擎仍在下载/解压或尚未安装，立即跳转「引擎与硬件」页并 Toast 提示，不发无效启动请求
    const preflight = await get().checkEngineReadyForStart()
    if (!preflight.ready) return false

    // 先切换/激活模型，再启动引擎服务
    const switched = await get().switchModel(modelId, source, localPath, modelName, isEmbedding)
    if (!switched) return false
    const models = get().models
    const matched = models.find(m => m.id === modelId && (!source || m.source === source))
    const effectivePath = localPath || matched?.localPath
    const effectiveIsEmbedding =
      isEmbedding !== undefined
        ? isEmbedding
        : matched?.isEmbedding || modelId.toLowerCase().includes('wemm')
    return get().startEngine({
      mode: effectiveIsEmbedding ? 'embedding' : 'language',
      modelId: effectivePath || modelId
    })
  },

  ensureRegionDetected: async () => {
    const now = Date.now()
    const mem = get().regionInfo
    if (mem && now - mem.timestamp < REGION_CACHE_TTL_MS) {
      return mem
    }

    const persisted = readPersistedRegionCache()
    if (persisted) {
      set({ regionInfo: persisted })
      return persisted
    }

    if (inFlightRegionDetection) {
      return inFlightRegionDetection
    }

    let promise: Promise<RegionDetectionResult | null> | null = null
    promise = (async (): Promise<RegionDetectionResult | null> => {
      let timeoutId: ReturnType<typeof setTimeout> | null = null
      try {
        const timeoutPromise = new Promise<never>((_, reject) => {
          timeoutId = setTimeout(() => {
            reject(new Error('REGION_DETECT_TIMEOUT'))
          }, REGION_DETECT_TIMEOUT_MS)
        })
        const info = await Promise.race([regionDetector.detect(300, false), timeoutPromise])
        writePersistedRegionCache(info)
        set({ regionInfo: info })
        return info
      } catch (e: unknown) {
        // 失败或超时立即逐出飞行中 Promise（不缓存失败态），fail-open 放行并告警
        console.warn('[engine-store] 区域探测失败或超时，按 fail-open 继续执行:', e)
        return get().regionInfo ?? regionDetector.getLastResult()
      } finally {
        if (timeoutId !== null) {
          clearTimeout(timeoutId)
        }
        if (inFlightRegionDetection === promise) {
          inFlightRegionDetection = null
        }
      }
    })()

    inFlightRegionDetection = promise
    return promise
  },

  runRegionDetection: async (force?: boolean) => {
    if (!force) {
      await get().ensureRegionDetected()
      return
    }
    try {
      const info = await regionDetector.detect(300, true)
      writePersistedRegionCache(info)
      set({ regionInfo: info })
    } catch (e: unknown) {
      console.error('地区网络环境检测失败:', e)
    }
  },

  resetDowngrade: async () => {
    try {
      set({ loading: true })
      await engineApiClient.resetDowngrade()
      await get().fetchEngineStatus()
      return true
    } catch (e: any) {
      console.error('重置降级状态失败:', e)
      return false
    } finally {
      set({ loading: false })
    }
  },

  startEngine: async (options?: { mode?: 'language' | 'embedding'; modelId?: string }) => {
    try {
      // 区域探测单点闸口：启动引擎前确保镜像源探测就绪（24h 缓存 + 3s fail-open）
      await get().ensureRegionDetected()

      // 统一前置守卫：所有启动入口（仪表盘 / 聊天 / 模型列表 / 参数抽屉 / 重试）均先校验引擎就绪态
      const preflight = await get().checkEngineReadyForStart()
      if (!preflight.ready) return false

      // 统一前置守卫（缺模型拦截）：语言模式未显式指定模型且已知本地无任何已下载语言模型时，
      // 直接写入受控 I18N 码并返回 false，避免向后端发起必然 422 的启动请求并在控制台产生异常堆栈
      const currentModels = get().models
      const languageModels = currentModels.filter(m => !m.isEmbedding)
      if (
        !options?.modelId &&
        options?.mode !== 'embedding' &&
        languageModels.length > 0 &&
        !languageModels.some(m => m.isDownloaded)
      ) {
        console.warn('[engine-store] 未检测到已下载语言模型，已前置拦截引擎启动')
        set({ error: '[I18N:MODEL_NO_GGUF_IN_DIR]' })
        return false
      }

      set({ loading: true, error: null })

      // 若前端已选定激活语言模型且未显式指定 options，先确保主语言模型同步
      if (!options) {
        const langKey = get().activeLanguageModelKey || get().activeModelKey
        const models = get().models
        if (langKey && models.length > 0) {
          const [activeId, activeSource] = langKey.split('@')
          const activeModel = models.find(
            m => m.id === activeId && (!activeSource || m.source === activeSource)
          )
          if (activeModel?.isDownloaded) {
            await engineApiClient.switchModel(
              activeModel.id,
              activeModel.source,
              activeModel.localPath,
              activeModel.name,
              activeModel.isEmbedding
            )
          }
        }
      }

      const res = await engineApiClient.startEngine(options)
      if (res.success) {
        captureEvent('启动AI服务', {
          mode: options?.mode || 'language',
          modelId: options?.modelId ?? get().activeModelKey ?? undefined
        })
        await get().fetchEngineStatus()
        await get().fetchLogs()
        return true
      }
      set({ error: res.error?.trim() || t('启动服务失败') })
      return false
    } catch (e: unknown) {
      const rawErr = extractRawError(e)
      const code = parseBackendI18nCode(rawErr)
      if (code && MODEL_MISSING_CODES.has(code)) {
        console.warn('启动服务前未找到可用模型:', code)
      } else {
        console.error('启动服务异常:', e)
      }
      set({ error: rawErr || t('启动服务异常') })
      return false
    } finally {
      set({ loading: false })
    }
  },

  stopEngine: async () => {
    try {
      set({ loading: true, error: null })
      const res = await engineApiClient.stopEngine()
      if (res.success) {
        captureEvent('停止AI服务')
        await get().fetchEngineStatus()
        await get().fetchLogs()
        return true
      }
      set({ error: res.error?.trim() || t('停止服务失败') })
      return false
    } catch (e: unknown) {
      console.error('停止服务异常:', e)
      set({ error: extractRawError(e) || t('停止服务异常') })
      return false
    } finally {
      set({ loading: false })
    }
  },

  fetchLogs: async () => {
    try {
      set({ logsLoading: true })
      const res = await engineApiClient.getEngineLogs()
      set({ logs: res.logs || [] })
    } catch (e: any) {
      console.error('获取日志失败:', e)
    } finally {
      set({ logsLoading: false })
    }
  },

  clearLogs: async () => {
    try {
      await engineApiClient.clearEngineLogs()
      set({ logs: [] })
      return true
    } catch (e: any) {
      console.error('清空日志失败:', e)
      return false
    }
  }
}))

export type EngineErrorCategory =
  | 'engine_downloading'
  | 'engine_missing'
  | 'model_downloading'
  | 'model_missing'
  | 'generic'

export interface EngineErrorView {
  rawError: string | null
  displayError: string | null
  errorCode: string | null
  category: EngineErrorCategory | null
}

export interface ResolveEngineErrorViewInput {
  rawError: string | null | undefined
  isEngineDownloading?: boolean
  hasInstalledEngine?: boolean
  isModelDownloading?: boolean
  hasDownloadedModel?: boolean
  preflightReason?: 'downloading' | 'not_installed' | null
}

const ENGINE_MISSING_CODES = new Set<string>([
  'ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE',
  'ENGINE_BACKEND_NOT_INSTALLED',
  'ENGINE_DIR_NOT_FOUND_FOR_BACKEND',
  'ENGINE_DIR_NOT_EXISTS',
  'ENGINE_EXTRACT_INCOMPLETE'
])

const MODEL_MISSING_CODES = new Set<string>([
  'MODEL_NO_GGUF_IN_DIR',
  'MODEL_PATH_NOT_EXISTS',
  'MODEL_FILE_NOT_FOUND_BY_ID',
  'EMBEDDING_MODEL_NOT_FOUND',
  'EMBEDDING_MODEL_FILE_NOT_FOUND',
  'EMBEDDING_MODEL_PATH_NOT_EXISTS'
])

/**
 * 纯函数：单点解析原始后端/Store 错误串为本地化展示文案与结构化分类（零自然语言比对、零逻辑内 t()）。
 */
export function resolveEngineErrorView(input: ResolveEngineErrorViewInput): EngineErrorView {
  const rawError = input.rawError?.trim() || null
  if (!rawError) {
    return {
      rawError: null,
      displayError: null,
      errorCode: null,
      category: null
    }
  }

  const errorCode = parseBackendI18nCode(rawError)
  const displayError = formatBackendMessage(rawError)
  const isEngineMissingCode = Boolean(errorCode && ENGINE_MISSING_CODES.has(errorCode))
  const isModelMissingCode = Boolean(errorCode && MODEL_MISSING_CODES.has(errorCode))

  const isEngineDownloading = Boolean(input.isEngineDownloading)
  const hasInstalledEngine = input.hasInstalledEngine ?? true
  const isModelDownloading = Boolean(input.isModelDownloading)
  const hasDownloadedModel = input.hasDownloadedModel ?? true

  let category: EngineErrorCategory = 'generic'
  if (errorCode?.startsWith('GUARD_')) {
    category = 'generic'
  } else if (
    isEngineDownloading &&
    (isEngineMissingCode ||
      (!hasInstalledEngine && errorCode === null) ||
      input.preflightReason === 'downloading')
  ) {
    category = 'engine_downloading'
  } else if (
    (isEngineMissingCode && (!hasInstalledEngine || errorCode !== 'ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE')) ||
    (!hasInstalledEngine && errorCode === null)
  ) {
    category = 'engine_missing'
  } else if (isModelDownloading && (isModelMissingCode || (!hasDownloadedModel && errorCode === null))) {
    category = 'model_downloading'
  } else if (isModelMissingCode || (!hasDownloadedModel && errorCode === null)) {
    category = 'model_missing'
  }

  return {
    rawError,
    displayError,
    errorCode,
    category
  }
}

/**
 * 单点错误展示出口 Hook：统一归口 `overrideRawError || engineStatus?.last_error || storeError || null`
 * 并按当前语言实时翻译，避免各 UI 组件重复调用或漏调 `formatBackendMessage`。
 */
export function useEngineErrorView(
  overrideRawError?: string | null,
  options?: {
    isModelDownloading?: boolean
    preflightReason?: 'downloading' | 'not_installed' | null
  }
): EngineErrorView {
  const engineStatus = useEngineStore(s => s.engineStatus)
  const storeError = useEngineStore(s => s.error)
  const engineDlState = useEngineStore(s => s.engineDownloadState)
  const engineList = useEngineStore(s => s.engineList)
  const models = useEngineStore(s => s.models)

  const rawError = overrideRawError || engineStatus?.last_error || storeError || null
  const isEngineDownloading =
    engineDlState.isDownloading ||
    engineDlState.status === 'downloading' ||
    engineDlState.status === 'extracting'
  const hasInstalledEngine = (engineList || []).some(e => e.isInstalled)
  const hasDownloadedModel = (models || []).some(m => m.isDownloaded)

  return resolveEngineErrorView({
    rawError,
    isEngineDownloading,
    hasInstalledEngine,
    isModelDownloading: options?.isModelDownloading,
    hasDownloadedModel,
    preflightReason: options?.preflightReason
  })
}
