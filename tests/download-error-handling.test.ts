import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'

const mockEngineApiClient = vi.hoisted(() => ({
  startModelDownload: vi.fn(),
  downloadEngine: vi.fn(),
  getDownloadTasks: vi.fn(),
  pollEngineDownloadTask: vi.fn(),
  detectRegion: vi.fn().mockResolvedValue({ isChina: false }),
  getEngineList: vi.fn().mockResolvedValue([]),
  getEngineStatus: vi.fn().mockResolvedValue(null),
  listModels: vi.fn().mockResolvedValue([])
}))

const mockToast = vi.hoisted(() => ({
  error: vi.fn(),
  success: vi.fn(),
  info: vi.fn(),
  warning: vi.fn()
}))

const mockCaptureEvent = vi.hoisted(() => vi.fn())

vi.mock('../src/api/provider', () => ({
  engineApiClient: mockEngineApiClient
}))

vi.mock('../src/components/common/Toast', () => ({
  toast: mockToast
}))

vi.mock('../src/lib/posthog', () => ({
  captureEvent: mockCaptureEvent
}))

vi.mock('../src/lib/model-metadata-service', () => ({
  modelMetadataService: {
    getModelById: vi.fn(() => undefined),
    getModelsForLanguage: vi.fn(() => [])
  }
}))

import { useModelDownloadStore } from '../src/stores/model-download-store'
import { useEngineStore } from '../src/stores/engine-store'

describe('Download error handling & deduplication', () => {
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>

  beforeEach(() => {
    vi.clearAllMocks()
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
    useModelDownloadStore.setState({ tasks: {}, activeDownloadsCount: 0 })
    useEngineStore.setState({
      engineDownloadState: {
        isDownloading: false,
        progress: 0,
        speedBps: 0,
        receivedBytes: 0,
        totalBytes: 0,
        status: 'idle'
      },
      ensureRegionDetected: vi.fn().mockResolvedValue(undefined)
    })
  })

  afterEach(() => {
    consoleErrorSpy.mockRestore()
  })

  it('deduplicates model download error toast/event/log when onProgress error is followed by rejection', async () => {
    const rawToken = '[I18N:DOWNLOAD_MODEL_INCOMPLETE]'
    const onDownloadError = vi.fn()

    mockEngineApiClient.startModelDownload.mockImplementation(
      async (_modelId: string, _opts: unknown, onProgress?: (p: any) => void) => {
        onProgress?.({
          taskId: 'task-1',
          percent: 42,
          receivedBytes: 100,
          totalBytes: 200,
          speedBps: 0,
          status: 'error',
          error: rawToken
        })
        throw new Error(rawToken)
      }
    )

    await useModelDownloadStore.getState().startDownload('org/test-model', {
      source: 'huggingface',
      onDownloadError
    })

    expect(mockToast.error).toHaveBeenCalledTimes(1)
    const toastMsg = mockToast.error.mock.calls[0][0] as string
    expect(toastMsg).not.toContain('[I18N:')
    expect(toastMsg.length).toBeGreaterThan(0)

    expect(onDownloadError).toHaveBeenCalledTimes(1)
    expect(onDownloadError).toHaveBeenCalledWith(toastMsg)

    const failEvents = mockCaptureEvent.mock.calls.filter(([name]) => name === '模型下载失败')
    expect(failEvents).toHaveLength(1)
    expect(failEvents[0][1]).toMatchObject({
      modelId: 'org/test-model',
      source: 'huggingface',
      error: toastMsg
    })

    expect(consoleErrorSpy).toHaveBeenCalledTimes(1)
    expect(consoleErrorSpy).toHaveBeenCalledWith(
      '模型下载失败:',
      'org/test-model',
      'huggingface',
      toastMsg
    )
  })

  it('locks terminalStatus so post-terminal progress events and error-with-cancel-word rejections cannot overwrite state', async () => {
    const onDownloadCancel = vi.fn()
    const onDownloadError = vi.fn()

    mockEngineApiClient.startModelDownload.mockImplementation(
      async (_modelId: string, _opts: unknown, onProgress?: (p: any) => void) => {
        onProgress?.({
          taskId: 'task-2',
          percent: 50,
          receivedBytes: 50,
          totalBytes: 100,
          speedBps: 0,
          status: 'error',
          error: 'Upstream request canceled by proxy'
        })
        // Late out-of-order downloading event after terminal error
        onProgress?.({
          taskId: 'task-2',
          percent: 55,
          receivedBytes: 55,
          totalBytes: 100,
          speedBps: 1024,
          status: 'downloading'
        })
        throw new Error('Upstream request canceled by proxy')
      }
    )

    await useModelDownloadStore.getState().startDownload('org/proxy-model', {
      source: 'huggingface',
      onDownloadCancel,
      onDownloadError
    })

    const state = useModelDownloadStore.getState().tasks['org/proxy-model']
    expect(state.status).toBe('error')
    expect(state.isDownloading).toBe(false)
    expect(state.error).toBe('Upstream request canceled by proxy')
    expect(onDownloadCancel).not.toHaveBeenCalled()
    expect(onDownloadError).toHaveBeenCalledTimes(1)
    expect(mockToast.error).toHaveBeenCalledTimes(1)
  })

  it('formats [I18N:...] errors in catch block when startModelDownload throws before onProgress error', async () => {
    mockEngineApiClient.startModelDownload.mockRejectedValueOnce(
      '[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|detail=exit=Some(1)]'
    )

    await useModelDownloadStore.getState().startDownload('org/direct-fail', {
      source: 'huggingface'
    })

    expect(mockToast.error).toHaveBeenCalledTimes(1)
    const toastMsg = mockToast.error.mock.calls[0][0] as string
    expect(toastMsg).not.toContain('[I18N:')
    expect(toastMsg.length).toBeGreaterThan(0)

    const failEvents = mockCaptureEvent.mock.calls.filter(([name]) => name === '模型下载失败')
    expect(failEvents).toHaveLength(1)
    expect(failEvents[0][1]).toMatchObject({
      modelId: 'org/direct-fail',
      source: 'huggingface',
      error: toastMsg
    })
    expect(consoleErrorSpy).toHaveBeenCalledWith(
      '模型下载失败:',
      'org/direct-fail',
      'huggingface',
      toastMsg
    )
  })

  it('engine-store startEngineDownload logs string detail and shows real error in toast', async () => {
    mockEngineApiClient.downloadEngine.mockRejectedValueOnce(
      new Error('解压 tar.gz 引擎包失败: invalid gzip header')
    )

    const ok = await useEngineStore.getState().startEngineDownload('vulkan')
    expect(ok).toBe(false)

    expect(consoleErrorSpy).toHaveBeenCalledWith(
      '引擎下载失败:',
      'vulkan',
      '解压 tar.gz 引擎包失败: invalid gzip header'
    )
    expect(mockToast.error).toHaveBeenCalledWith('解压 tar.gz 引擎包失败: invalid gzip header')
    expect(useEngineStore.getState().engineDownloadState.error).toBe(
      '解压 tar.gz 引擎包失败: invalid gzip header'
    )
  })

  it('engine-store handles plain-string [I18N:...] rejection and whitespace fallback', async () => {
    mockEngineApiClient.downloadEngine.mockRejectedValueOnce('[I18N:DOWNLOAD_MODEL_INCOMPLETE]')
    await useEngineStore.getState().startEngineDownload('vulkan')

    const formatted = mockToast.error.mock.calls[0][0] as string
    expect(formatted).not.toContain('[I18N:')
    expect(formatted.length).toBeGreaterThan(0)

    mockToast.error.mockClear()
    mockEngineApiClient.downloadEngine.mockRejectedValueOnce(new Error('   '))
    await useEngineStore.getState().startEngineDownload('cpu')

    const fallback = mockToast.error.mock.calls[0][0] as string
    expect(fallback.trim().length).toBeGreaterThan(0)
  })

  it('engine-store syncActiveEngineTasks logs string detail and shows real error when polling rejects', async () => {
    mockEngineApiClient.getDownloadTasks.mockResolvedValueOnce([
      {
        taskId: 'eng-task-1',
        modelId: 'engine-vulkan',
        status: 'downloading',
        percent: 49,
        receivedBytes: 1000,
        totalBytes: 2000,
        speedBps: 500
      }
    ])
    mockEngineApiClient.pollEngineDownloadTask.mockRejectedValueOnce(
      new Error('ZIP 归档格式无效')
    )

    await useEngineStore.getState().syncActiveEngineTasks()
    // Allow background IIFE inside syncActiveEngineTasks to settle
    await new Promise(resolve => setTimeout(resolve, 10))

    expect(consoleErrorSpy).toHaveBeenCalledWith(
      '轮询后台引擎下载任务失败:',
      'vulkan',
      'ZIP 归档格式无效'
    )
    expect(mockToast.error).toHaveBeenCalledWith('ZIP 归档格式无效')
    expect(useEngineStore.getState().engineDownloadState.status).toBe('error')
    expect(useEngineStore.getState().engineDownloadState.error).toBe('ZIP 归档格式无效')
  })
})
