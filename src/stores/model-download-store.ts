import { create } from 'zustand'
import { DownloadProgressEvent, ModelSource } from '../api/types'
import { engineApiClient } from '../api/provider'
import { useEngineStore } from './engine-store'
import { captureEvent } from '../lib/posthog'
import { t } from '../languages'
import { toast } from '../components/common/Toast'
import { formatBackendMessage } from '../lib/backend-i18n'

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

export interface ModelDownloadState {
  isDownloading: boolean
  isPaused: boolean
  progress: number
  receivedBytes: number
  totalBytes: number
  speedBps: number
  currentFileName?: string
  error?: string
  taskId?: string
  modelId: string
  source?: ModelSource
  retryCount: number
  status: 'pending' | 'downloading' | 'retrying' | 'completed' | 'error' | 'canceled'
  fileIndex?: number
  totalFiles?: number
}

export interface UseModelDownloadOptions {
  source?: ModelSource
  quantization?: string
  isDownloaded?: boolean
  isMultiModal?: boolean
  mmproj?: string
  dspark?: string
  draftId?: string
  onDownloadStart?: () => void
  onDownloadProgress?: (progress: DownloadProgressEvent) => void
  onDownloadComplete?: () => void
  onDownloadError?: (error: string) => void
  onDownloadCancel?: () => void
}

interface ModelDownloadStoreState {
  tasks: Record<string, ModelDownloadState>
  activeDownloadsCount: number
  startDownload: (
    modelId: string,
    options?: {
      source?: ModelSource
      quantization?: string
      forceRestart?: boolean
      isMultiModal?: boolean
      mmproj?: string
      dspark?: string
      draftId?: string
      onDownloadStart?: () => void
      onDownloadProgress?: (progress: DownloadProgressEvent) => void
      onDownloadComplete?: () => void
      onDownloadError?: (error: string) => void
      onDownloadCancel?: () => void
    }
  ) => Promise<void>
  pauseDownload: (modelId: string) => Promise<void>
  resumeDownload: (modelId: string) => Promise<void>
  cancelDownload: (modelId: string) => Promise<void>
  retryDownload: (modelId: string) => Promise<void>
  resetDownload: (modelId: string) => void
  getDownloadState: (modelId: string, source?: ModelSource) => ModelDownloadState | undefined
  syncActiveTasks: () => Promise<void>
}

// 活跃轮询器注册表（单例）
const activePollingTasks = new Set<string>()

/** 判断来源是否为合法的模型下载源 */
export function isValidModelSource(source?: string): source is ModelSource {
  return source === 'modelscope' || source === 'huggingface'
}

/** 后端引擎下载使用的已知源前缀集合 */
const ENGINE_SOURCE_PREFIXES = ['github_official', 'github_compat', 'r2_cn_mirror'] as const

/**
 * 判断后端下载任务是否属于 AI 引擎下载任务而非模型下载任务：
 * 后端与模型共用 download_tasks 注册表，引擎任务使用 `engine-<backend>` 作为 model_id，
 * 且 source 以 `github_official` / `github_compat` / `r2_cn_mirror` 开头（含 `_connecting` 状态）。
 */
export function isEngineDownloadTask(task: { modelId?: string; source?: string }): boolean {
  if (task.modelId && task.modelId.startsWith('engine-')) {
    return true
  }
  if (
    task.source &&
    ENGINE_SOURCE_PREFIXES.some(prefix => task.source === prefix || task.source!.startsWith(`${prefix}_`))
  ) {
    return true
  }
  return false
}

/** 统计去重后的活跃模型下载任务数（避免 modelId 与 modelId@source 双键重复计数，且排除引擎任务） */
export function countUniqueActiveDownloads(tasks: Record<string, ModelDownloadState>): number {
  const seen = new Set<string>()
  for (const t of Object.values(tasks)) {
    if (!t.isDownloading || isEngineDownloadTask(t)) continue
    const dedupeKey = t.taskId || t.modelId
    if (dedupeKey) {
      seen.add(dedupeKey)
    }
  }
  return seen.size
}

/** 标准化任务键 */
function getTaskKey(modelId: string, source?: string): string {
  if (!modelId) return ''
  return source ? `${modelId}@${source}` : modelId
}

/** 规范化模型 ID 为 (owner/repo, quant)，完整保留命名空间与变体后缀（如 heretic/uncensored） */
function parseNormalizedModelId(modelId: string): { repo: string; quant: string } | null {
  if (!modelId) return null
  const cleaned = modelId
    .trim()
    .toLowerCase()
    .replace(/\\/g, '/')
    .replace(/@(modelscope|huggingface)$/, '')
    .trim()
  if (!cleaned) return null
  const colonIdx = cleaned.lastIndexOf(':')
  if (colonIdx >= 0 && !cleaned.slice(colonIdx + 1).includes('/')) {
    const repo = cleaned.slice(0, colonIdx).trim()
    const quant = cleaned.slice(colonIdx + 1).trim()
    if (!repo) return null
    return { repo, quant }
  }
  return { repo: cleaned, quant: '' }
}

/** 严格判断两个下载模型 ID 是否指向同一模型（要求 owner/repo 一致，且量化标签兼容） */
function isSameDownloadModelId(a: string, b: string): boolean {
  const pa = parseNormalizedModelId(a)
  const pb = parseNormalizedModelId(b)
  if (!pa || !pb) return false
  if (pa.repo !== pb.repo) return false
  if (pa.quant && pb.quant && pa.quant !== pb.quant) return false
  return true
}

export const useModelDownloadStore = create<ModelDownloadStoreState>((set, get) => ({
  tasks: {},
  activeDownloadsCount: 0,

  getDownloadState: (modelId: string, source?: ModelSource) => {
    if (!modelId) return undefined
    const { tasks } = get()
    // 1. 优先精确匹配 modelId@source
    if (source) {
      const key = getTaskKey(modelId, source)
      if (tasks[key]) return tasks[key]
    }
    // 2. 精确匹配 modelId（若双方均指定了 source，需保持同源）
    const direct = tasks[modelId]
    if (direct && (!source || !direct.source || direct.source === source)) {
      return direct
    }
    // 3. 活跃任务兜底匹配：严格要求同 owner/repo、同源且量化兼容，禁止跨 owner 或剥离 heretic/uncensored 误匹配
    for (const t of Object.values(tasks)) {
      if (t.isDownloading || t.status === 'downloading' || t.status === 'pending') {
        if (source && t.source && t.source !== source) continue
        if (isSameDownloadModelId(modelId, t.modelId)) {
          return t
        }
      }
    }
    return undefined
  },

  startDownload: async (modelId, options = {}) => {
    if (!modelId) return
    const current = get().tasks[modelId]

    // 避免重复启动同一模型的下载任务
    if (current?.isDownloading && current.status === 'downloading') {
      return
    }

    // 区域探测单点闸口：下载发起前确保区域探测就绪（带 24h 缓存与 3s 超时 fail-open）
    await useEngineStore.getState().ensureRegionDetected()

    const source = options.source || 'modelscope'
    const quantization = options.quantization

    const initialTaskState: ModelDownloadState = {
      modelId,
      source,
      isDownloading: true,
      isPaused: false,
      status: 'downloading',
      progress: 0,
      receivedBytes: 0,
      totalBytes: 0,
      speedBps: 0,
      retryCount: current?.retryCount || 0,
      fileIndex: 0,
      totalFiles: 1,
      error: undefined,
      taskId: current?.taskId
    }

    set(state => {
      const nextTasks = {
        ...state.tasks,
        [modelId]: initialTaskState,
        [getTaskKey(modelId, source)]: initialTaskState
      }
      const activeCount = countUniqueActiveDownloads(nextTasks)
      return { tasks: nextTasks, activeDownloadsCount: activeCount }
    })

    options.onDownloadStart?.()
    captureEvent('开始下载模型', { modelId, source })

    // 若未显式传入伴随模型门控与标签，按需加载元数据底表并补齐
    const { modelMetadataService } = await import('../lib/model-metadata-service')
    const meta = modelMetadataService.getModelById(modelId, undefined, source)
    const isMultiModal = options.isMultiModal !== undefined ? options.isMultiModal : meta?.isMultiModal
    const mmproj = options.mmproj !== undefined ? options.mmproj : meta?.mmproj
    const dspark = options.dspark !== undefined ? options.dspark : meta?.dspark
    const draftId = options.draftId !== undefined ? options.draftId : meta?.draftId

    // 互斥终态锁：防止 onProgress 终态后乱序进度事件或 catch 块重复弹窗与跨态覆盖
    let terminalStatus: 'completed' | 'canceled' | 'error' | null = null
    try {
      const taskSummary = await engineApiClient.startModelDownload(
        modelId,
        {
          source,
          forceRestart: options.forceRestart,
          quantization,
          isMultiModal,
          mmproj,
          dspark,
          draftId
        },
        (progress: DownloadProgressEvent) => {
          if (terminalStatus !== null) return

          const formattedError = extractFormattedErrorMessage(progress.error)
          const effectiveError =
            progress.status === 'error' ? formattedError || t('下载失败') : formattedError
          const normalizedProgress: DownloadProgressEvent =
            effectiveError !== progress.error ? { ...progress, error: effectiveError } : progress

          set(state => {
            const prev = state.tasks[modelId] || initialTaskState
            const isCompleted = normalizedProgress.status === 'completed'
            const isStillDownloading =
              normalizedProgress.status === 'downloading' ||
              normalizedProgress.status === 'pending' ||
              normalizedProgress.status === 'retrying'

            const updated: ModelDownloadState = {
              ...prev,
              taskId: normalizedProgress.taskId || prev.taskId,
              progress: isCompleted ? 100 : normalizedProgress.percent,
              receivedBytes: normalizedProgress.receivedBytes,
              totalBytes: normalizedProgress.totalBytes,
              speedBps: normalizedProgress.speedBps,
              status: normalizedProgress.status,
              currentFileName: normalizedProgress.currentFileName,
              fileIndex: normalizedProgress.fileIndex ?? prev.fileIndex,
              totalFiles: normalizedProgress.totalFiles ?? prev.totalFiles,
              isDownloading: isStillDownloading,
              isPaused: false,
              error: effectiveError
            }

            const nextTasks = {
              ...state.tasks,
              [modelId]: updated,
              [getTaskKey(modelId, source)]: updated
            }
            const activeCount = countUniqueActiveDownloads(nextTasks)
            return { tasks: nextTasks, activeDownloadsCount: activeCount }
          })

          options.onDownloadProgress?.(normalizedProgress)

          if (normalizedProgress.status === 'completed') {
            terminalStatus = 'completed'
            captureEvent('模型下载完成', { modelId, source })
            options.onDownloadComplete?.()
            // 自动刷新全局已扫描模型列表
            useEngineStore.getState().fetchModels()
            toast.success(t('模型下载并校验完成！已就绪使用。'))
          } else if (normalizedProgress.status === 'canceled') {
            terminalStatus = 'canceled'
            options.onDownloadCancel?.()
          } else if (normalizedProgress.status === 'error') {
            terminalStatus = 'error'
            const errMsg = effectiveError || t('下载失败')
            console.error('模型下载失败:', modelId, source, errMsg)
            captureEvent('模型下载失败', { modelId, source, error: errMsg })
            options.onDownloadError?.(errMsg)
            toast.error(errMsg)
          }
        }
      )

      // 更新获取到的实际 taskId
      if (taskSummary.taskId) {
        set(state => {
          const prev = state.tasks[modelId]
          if (!prev) return state
          const updated = {
            ...prev,
            taskId: taskSummary.taskId,
            totalBytes: taskSummary.totalBytes || prev.totalBytes
          }
          return {
            tasks: {
              ...state.tasks,
              [modelId]: updated,
              [getTaskKey(modelId, source)]: updated
            }
          }
        })
      }
    } catch (err: unknown) {
      // 若 onProgress 已完成终态处理，不再用 catch 的异常覆盖状态或重复弹窗
      if (terminalStatus !== null) {
        return
      }
      const errMsg = extractFormattedErrorMessage(err) || t('发起模型下载失败')
      const isCanceled = errMsg.includes('取消') || errMsg.toLowerCase().includes('cancel')
      terminalStatus = isCanceled ? 'canceled' : 'error'

      set(state => {
        const prev = state.tasks[modelId] || initialTaskState
        const updated: ModelDownloadState = {
          ...prev,
          isDownloading: false,
          isPaused: false,
          status: isCanceled ? 'canceled' : 'error',
          error: isCanceled ? undefined : errMsg
        }
        const nextTasks = {
          ...state.tasks,
          [modelId]: updated,
          [getTaskKey(modelId, source)]: updated
        }
        const activeCount = countUniqueActiveDownloads(nextTasks)
        return { tasks: nextTasks, activeDownloadsCount: activeCount }
      })

      if (isCanceled) {
        options.onDownloadCancel?.()
      } else {
        console.error('模型下载失败:', modelId, source, errMsg)
        captureEvent('模型下载失败', { modelId, source, error: errMsg })
        options.onDownloadError?.(errMsg)
        toast.error(errMsg)
      }
    }
  },

  pauseDownload: async (modelId: string) => {
    const task = get().tasks[modelId]
    if (!task?.taskId) return

    set(state => {
      const prev = state.tasks[modelId]
      if (!prev) return state
      const updated: ModelDownloadState = {
        ...prev,
        isDownloading: false,
        isPaused: true,
        status: 'pending'
      }
      const nextTasks = {
        ...state.tasks,
        [modelId]: updated,
        [getTaskKey(modelId, prev.source)]: updated
      }
      return {
        tasks: nextTasks,
        activeDownloadsCount: countUniqueActiveDownloads(nextTasks)
      }
    })

    try {
      await engineApiClient.pauseModelDownload(task.taskId)
    } catch (e) {
      console.error('暂停模型下载失败:', e)
    }
  },

  resumeDownload: async (modelId: string) => {
    const task = get().tasks[modelId]
    if (!task) return
    await get().startDownload(modelId, { source: task.source })
  },

  cancelDownload: async (modelId: string) => {
    const task = get().tasks[modelId]
    const taskId = task?.taskId

    set(state => {
      const prev = state.tasks[modelId]
      if (!prev) return state
      const updated: ModelDownloadState = {
        ...prev,
        isDownloading: false,
        isPaused: false,
        status: 'canceled',
        taskId: undefined,
        error: undefined
      }
      const nextTasks = {
        ...state.tasks,
        [modelId]: updated,
        [getTaskKey(modelId, prev.source)]: updated
      }
      const activeCount = countUniqueActiveDownloads(nextTasks)
      return { tasks: nextTasks, activeDownloadsCount: activeCount }
    })

    if (taskId) {
      try {
        await engineApiClient.cancelModelDownload(taskId)
      } catch (e) {
        console.error('取消模型下载失败:', e)
      }
    }
  },

  retryDownload: async (modelId: string) => {
    const task = get().tasks[modelId]
    set(state => {
      const prev = state.tasks[modelId]
      if (!prev) return state
      const updated: ModelDownloadState = {
        ...prev,
        retryCount: prev.retryCount + 1,
        error: undefined
      }
      return {
        tasks: {
          ...state.tasks,
          [modelId]: updated,
          [getTaskKey(modelId, prev.source)]: updated
        }
      }
    })
    await get().startDownload(modelId, { source: task?.source, forceRestart: true })
  },

  resetDownload: (modelId: string) => {
    set(state => {
      const prev = state.tasks[modelId]
      const updated: ModelDownloadState = {
        modelId,
        source: prev?.source,
        status: 'pending',
        progress: 0,
        receivedBytes: 0,
        totalBytes: 0,
        speedBps: 0,
        retryCount: 0,
        error: undefined,
        taskId: undefined,
        isDownloading: false,
        isPaused: false
      }
      const nextTasks = {
        ...state.tasks,
        [modelId]: updated,
        [getTaskKey(modelId, prev?.source)]: updated
      }
      return {
        tasks: nextTasks,
        activeDownloadsCount: countUniqueActiveDownloads(nextTasks)
      }
    })
  },

  syncActiveTasks: async () => {
    try {
      // 先清理本地 store 中可能残留的旧版引擎任务脏键，确保角标与状态一致
      set(state => {
        let removed = false
        const cleaned: Record<string, ModelDownloadState> = {}
        for (const [k, v] of Object.entries(state.tasks)) {
          if (k.startsWith('engine-') || isEngineDownloadTask(v)) {
            removed = true
            continue
          }
          cleaned[k] = v
        }
        if (!removed) return state
        return {
          tasks: cleaned,
          activeDownloadsCount: countUniqueActiveDownloads(cleaned)
        }
      })

      const backendTasks = await engineApiClient.getDownloadTasks()
      if (!Array.isArray(backendTasks) || backendTasks.length === 0) return

      for (const bt of backendTasks) {
        // 过滤后端共用的引擎下载任务，避免引擎任务混入模型列表并被误判为 HuggingFace 模型下载
        if (!bt.modelId || isEngineDownloadTask(bt)) continue
        const normalizedSource: ModelSource = isValidModelSource(bt.source)
          ? bt.source
          : 'modelscope'
        const isRunning = bt.status === 'downloading' || bt.status === 'pending'
        const existing = get().tasks[bt.modelId]

        if (isRunning && !existing?.isDownloading && !activePollingTasks.has(bt.taskId)) {
          activePollingTasks.add(bt.taskId)

          const recoveredState: ModelDownloadState = {
            modelId: bt.modelId,
            source: normalizedSource,
            taskId: bt.taskId,
            isDownloading: true,
            isPaused: false,
            status: bt.status,
            progress: bt.percent,
            receivedBytes: bt.receivedBytes,
            totalBytes: bt.totalBytes,
            speedBps: bt.speedBps,
            currentFileName: bt.currentFileName,
            fileIndex: bt.fileIndex,
            totalFiles: bt.totalFiles,
            retryCount: 0,
            error: bt.error
          }

          set(state => {
            const nextTasks = {
              ...state.tasks,
              [bt.modelId]: recoveredState,
              [getTaskKey(bt.modelId, normalizedSource)]: recoveredState
            }
            const activeCount = countUniqueActiveDownloads(nextTasks)
            return { tasks: nextTasks, activeDownloadsCount: activeCount }
          })

          // 启动独立全局轮询监听
          ;(async () => {
            try {
              let done = false
              while (!done) {
                await new Promise(r => setTimeout(r, 600))
                const list = await engineApiClient.getDownloadTasks()
                const current = list.find(x => x.taskId === bt.taskId)
                if (!current) break

                const isCompleted = current.status === 'completed'
                const isError = current.status === 'error'
                const isCanceled = current.status === 'canceled'

                set(state => {
                  const prev = state.tasks[bt.modelId] || recoveredState
                  const upd: ModelDownloadState = {
                    ...prev,
                    progress: isCompleted ? 100 : current.percent,
                    receivedBytes: current.receivedBytes,
                    totalBytes: current.totalBytes,
                    speedBps: current.speedBps,
                    status: current.status,
                    currentFileName: current.currentFileName,
                    isDownloading: !isCompleted && !isError && !isCanceled,
                    error: current.error
                  }
                  const nextTasks = {
                    ...state.tasks,
                    [bt.modelId]: upd,
                    [getTaskKey(bt.modelId, normalizedSource)]: upd
                  }
                  return {
                    tasks: nextTasks,
                    activeDownloadsCount: countUniqueActiveDownloads(nextTasks)
                  }
                })

                if (isCompleted) {
                  done = true
                  useEngineStore.getState().fetchModels()
                } else if (isError || isCanceled) {
                  done = true
                }
              }
            } finally {
              activePollingTasks.delete(bt.taskId)
            }
          })()
        }
      }
    } catch (err) {
      console.warn('[ModelDownloadStore] 同步后端活跃任务失败:', err)
    }
  }
}))
