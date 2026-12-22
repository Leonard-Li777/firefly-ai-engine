import { describe, it, expect, beforeEach, vi } from 'vitest'
import {
  useModelDownloadStore,
  isValidModelSource,
  isEngineDownloadTask,
  countUniqueActiveDownloads,
  type ModelDownloadState
} from '../model-download-store'
import { engineApiClient } from '../../api/provider'

vi.mock('../../api/provider', () => ({
  engineApiClient: {
    getDownloadTasks: vi.fn(),
    startModelDownload: vi.fn(),
    pauseModelDownload: vi.fn(),
    cancelModelDownload: vi.fn()
  }
}))

function makeTask(overrides: Partial<ModelDownloadState>): ModelDownloadState {
  return {
    modelId: 'Qwen/Qwen3-4B-GGUF',
    source: 'modelscope',
    taskId: 'task_1',
    isDownloading: true,
    isPaused: false,
    progress: 25,
    receivedBytes: 100,
    totalBytes: 400,
    speedBps: 1024,
    retryCount: 0,
    status: 'downloading',
    ...overrides
  }
}

describe('model-download-store 引擎任务隔离与活跃计数去重', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    useModelDownloadStore.setState({ tasks: {}, activeDownloadsCount: 0 })
  })

  it('isValidModelSource 仅放行 modelscope 与 huggingface', () => {
    expect(isValidModelSource('modelscope')).toBe(true)
    expect(isValidModelSource('huggingface')).toBe(true)
    expect(isValidModelSource('github_official')).toBe(false)
    expect(isValidModelSource('r2_cn_mirror')).toBe(false)
    expect(isValidModelSource(undefined)).toBe(false)
  })

  it('isEngineDownloadTask 准确识别引擎任务，不误杀正常模型任务', () => {
    expect(isEngineDownloadTask({ modelId: 'engine-cuda134', source: 'github_official' })).toBe(true)
    expect(isEngineDownloadTask({ modelId: 'engine-vulkan', source: 'r2_cn_mirror' })).toBe(true)
    expect(isEngineDownloadTask({ modelId: 'engine-cpu' })).toBe(true)
    expect(
      isEngineDownloadTask({ modelId: 'some-id', source: 'github_official_connecting' })
    ).toBe(true)

    expect(
      isEngineDownloadTask({ modelId: 'Qwen/Qwen3-4B-GGUF', source: 'modelscope' })
    ).toBe(false)
    expect(
      isEngineDownloadTask({ modelId: 'Qwen/Qwen3-4B-GGUF', source: 'huggingface' })
    ).toBe(false)
    expect(
      isEngineDownloadTask({ modelId: 'Qwen/Qwen3-4B-GGUF', source: 'custom_mirror' })
    ).toBe(false)
    expect(isEngineDownloadTask({ modelId: 'Qwen/Qwen3-4B-GGUF' })).toBe(false)
  })

  it('countUniqueActiveDownloads 对双键存储去重且排除引擎任务', () => {
    const modelTask = makeTask({
      modelId: 'Qwen/Qwen3-4B-GGUF',
      source: 'modelscope',
      taskId: 'task_model_1'
    })
    const engineTask = makeTask({
      modelId: 'engine-cuda134',
      source: 'github_official' as any,
      taskId: 'task_engine_1'
    })

    const tasks: Record<string, ModelDownloadState> = {
      'Qwen/Qwen3-4B-GGUF': modelTask,
      'Qwen/Qwen3-4B-GGUF@modelscope': modelTask,
      'engine-cuda134': engineTask,
      'engine-cuda134@github_official': engineTask
    }

    expect(countUniqueActiveDownloads(tasks)).toBe(1)
  })

  it('syncActiveTasks 过滤后端引擎任务，仅同步真实模型任务且计数不翻倍', async () => {
    vi.mocked(engineApiClient.getDownloadTasks).mockResolvedValue([
      {
        taskId: 'task_engine_99',
        modelId: 'engine-cuda134',
        source: 'github_official' as any,
        status: 'downloading',
        percent: 44,
        receivedBytes: 180_000_000,
        totalBytes: 426_000_000,
        speedBps: 62_000
      }
    ])

    await useModelDownloadStore.getState().syncActiveTasks()

    const state = useModelDownloadStore.getState()
    expect(Object.keys(state.tasks)).toHaveLength(0)
    expect(state.activeDownloadsCount).toBe(0)
  })

  it('syncActiveTasks 清理残留的引擎任务脏键并重置活跃计数', async () => {
    const staleEngine = makeTask({
      modelId: 'engine-cuda134',
      source: 'github_official' as any,
      taskId: 'task_stale_engine'
    })
    useModelDownloadStore.setState({
      tasks: {
        'engine-cuda134': staleEngine,
        'engine-cuda134@github_official': staleEngine
      },
      activeDownloadsCount: 2
    })
    vi.mocked(engineApiClient.getDownloadTasks).mockResolvedValue([])

    await useModelDownloadStore.getState().syncActiveTasks()

    const state = useModelDownloadStore.getState()
    expect(Object.keys(state.tasks)).toHaveLength(0)
    expect(state.activeDownloadsCount).toBe(0)
  })

  it('getDownloadState 严格区分不同 owner 同名仓库、跨源、不同量化及非法空串，不串台到同名官方模型', () => {
    const hereticTask = makeTask({
      modelId: 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M',
      source: 'modelscope',
      taskId: 'task_seaeye_lfm3',
      isDownloading: true,
      status: 'downloading'
    })
    const hfTask = makeTask({
      modelId: 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M',
      source: 'huggingface',
      taskId: 'task_hf_lfm3',
      isDownloading: true,
      status: 'downloading'
    })
    useModelDownloadStore.setState({
      tasks: {
        'seaeye/LFM3-VL-2B-GGUF:Q4_K_M': hereticTask,
        'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope': hereticTask
      },
      activeDownloadsCount: 1
    })

    const { getDownloadState } = useModelDownloadStore.getState()
    expect(getDownloadState('seaeye/LFM3-VL-2B-GGUF:Q4_K_M', 'modelscope')?.taskId).toBe(
      'task_seaeye_lfm3'
    )
    expect(getDownloadState('SeaEye/LFM3-VL-2B-GGUF:Q4_K_M', 'modelscope')?.taskId).toBe(
      'task_seaeye_lfm3'
    )
    // 同 owner/repo 缺省量化兼容匹配
    expect(getDownloadState('seaeye/LFM3-VL-2B-GGUF', 'modelscope')?.taskId).toBe(
      'task_seaeye_lfm3'
    )
    // 同源不同 owner / 同源变体后缀 / 同源不同量化均不可串台
    expect(getDownloadState('LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M', 'modelscope')).toBeUndefined()
    expect(getDownloadState('seaeye/LFM3-VL-2B-heretic:Q4_K_M', 'modelscope')).toBeUndefined()
    expect(getDownloadState('seaeye/LFM3-VL-2B-GGUF:Q8_0', 'modelscope')).toBeUndefined()
    // 同 ID 跨源隔离
    expect(getDownloadState('seaeye/LFM3-VL-2B-GGUF:Q4_K_M', 'huggingface')).toBeUndefined()
    // 空串与缺 repo 脏 ID 安全返回 undefined
    expect(getDownloadState('', 'modelscope')).toBeUndefined()
    expect(getDownloadState(':Q4_K_M', 'modelscope')).toBeUndefined()
    expect(getDownloadState(':', 'modelscope')).toBeUndefined()

    // 步骤 1 (modelId@source) 优先于步骤 2 (裸 modelId)
    useModelDownloadStore.setState({
      tasks: {
        'seaeye/LFM3-VL-2B-GGUF:Q4_K_M': hereticTask,
        'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope': hereticTask,
        'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@huggingface': hfTask
      },
      activeDownloadsCount: 2
    })
    expect(
      useModelDownloadStore.getState().getDownloadState('seaeye/LFM3-VL-2B-GGUF:Q4_K_M', 'huggingface')?.taskId
    ).toBe('task_hf_lfm3')
  })
})
