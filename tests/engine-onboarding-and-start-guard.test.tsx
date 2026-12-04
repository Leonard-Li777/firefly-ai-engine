import { describe, it, expect, beforeEach, vi } from 'vitest'
import { render, screen, fireEvent, waitFor, act } from '@testing-library/react'
import { useEngineStore } from '../src/stores/engine-store'
import { useToastStore } from '../src/components/common/Toast'
import { mockApiClient } from '../src/api/mock-client'
import { setEngineApiClient } from '../src/api/provider'
import { ModelListPanel } from '../src/components/model/model-list-panel'
import { DashboardView } from '../src/components/dashboard/dashboard-view'

describe('首次使用下载完成自动聚焦 & 引擎未就绪统一启动拦截', () => {
  beforeEach(async () => {
    mockApiClient.reset()
    setEngineApiClient(mockApiClient)
    useToastStore.setState({ toasts: [] })
    useEngineStore.setState({
      engineDownloadState: {
        isDownloading: false,
        progress: 0,
        speedBps: 0,
        receivedBytes: 0,
        totalBytes: 0,
        status: 'idle'
      },
      activeModelKey: null,
      activeLanguageModelKey: null,
      activeEmbeddingModelKey: null,
      switchingBackend: null,
      loading: false,
      error: null,
      tabNavigator: null,
      engineTableFocusSeq: 0
    })
    await useEngineStore.getState().fetchModels()
    await useEngineStore.getState().fetchEngineStatus()
    await useEngineStore.getState().fetchEngineList()
  })

  it('引擎下载中点击「激活并启动」时，阻断启动、弹出 Toast 并自动跳转至「引擎与硬件」页', async () => {
    const navigateSpy = vi.fn()
    useEngineStore.getState().setTabNavigator(navigateSpy)
    useEngineStore.setState({
      engineDownloadState: {
        isDownloading: true,
        progress: 42,
        speedBps: 1024 * 1024,
        receivedBytes: 420,
        totalBytes: 1000,
        status: 'downloading',
        currentBackend: 'cuda12'
      }
    })

    const ok = await useEngineStore
      .getState()
      .activateAndStart('qwen3-4b', 'modelscope', '/models/qwen3-4b.gguf', 'Qwen3 4B', false)

    expect(ok).toBe(false)
    expect(navigateSpy).toHaveBeenCalledWith('engine')
    expect(useEngineStore.getState().engineTableFocusSeq).toBe(1)

    const toasts = useToastStore.getState().toasts
    expect(toasts.some(t => t.type === 'warning' && t.message.includes('计算引擎正在下载中'))).toBe(
      true
    )
  })

  it('引擎解压中调用 startEngine 时，阻断启动、提示解压中并跳转「引擎与硬件」页', async () => {
    const navigateSpy = vi.fn()
    useEngineStore.getState().setTabNavigator(navigateSpy)
    useEngineStore.setState({
      engineDownloadState: {
        isDownloading: true,
        progress: 98,
        speedBps: 0,
        receivedBytes: 980,
        totalBytes: 1000,
        status: 'extracting',
        currentBackend: 'cuda12'
      }
    })

    const ok = await useEngineStore.getState().startEngine()

    expect(ok).toBe(false)
    expect(navigateSpy).toHaveBeenCalledWith('engine')
    const toasts = useToastStore.getState().toasts
    expect(
      toasts.some(t => t.type === 'warning' && t.message.includes('计算引擎正在解压安装'))
    ).toBe(true)
  })

  it('尚未安装任何引擎时，在首页点击「启动服务」会拦截、弹 Toast 并自动跳转「引擎与硬件」页', async () => {
    const navigateSpy = vi.fn()
    useEngineStore.getState().setTabNavigator(navigateSpy)
    const currentStatus = useEngineStore.getState().engineStatus
    useEngineStore.setState({
      engineStatus: currentStatus ? { ...currentStatus, status: 'stopped' } : null,
      engineList: [
        {
          id: 'cuda12',
          backend: 'cuda12',
          name: 'CUDA 12.4',
          isInstalled: false,
          matchType: 'best'
        } as any
      ]
    })

    render(<DashboardView onNavigateTab={navigateSpy} />)

    const startBtn = screen.getByRole('button', { name: /启动服务/ })
    await act(async () => {
      fireEvent.click(startBtn)
    })

    await waitFor(() => {
      expect(navigateSpy).toHaveBeenCalledWith('engine')
    })
    const toasts = useToastStore.getState().toasts
    expect(
      toasts.some(t => t.type === 'warning' && t.message.includes('尚未安装计算引擎'))
    ).toBe(true)
  })

  it('模型列表中点击「激活并启动」时，若引擎正在下载则跳转到「引擎与硬件」页', async () => {
    const navigateSpy = vi.fn()
    useEngineStore.getState().setTabNavigator(navigateSpy)
    useEngineStore.setState({
      engineDownloadState: {
        isDownloading: true,
        progress: 60,
        speedBps: 2048,
        receivedBytes: 600,
        totalBytes: 1000,
        status: 'downloading',
        currentBackend: 'cuda12'
      }
    })

    render(<ModelListPanel onNavigateTab={navigateSpy} />)

    const activateBtns = await screen.findAllByRole('button', { name: /激活并启动/ })
    expect(activateBtns.length).toBeGreaterThan(0)

    await act(async () => {
      fireEvent.click(activateBtns[0])
    })

    await waitFor(() => {
      expect(navigateSpy).toHaveBeenCalledWith('engine')
    })
    const toasts = useToastStore.getState().toasts
    expect(toasts.some(t => t.type === 'warning' && t.message.includes('计算引擎正在下载中'))).toBe(
      true
    )
  })

  it('启动自检：最佳引擎未安装（即使已装保底 CPU 且未下载模型）时，主动触发最佳引擎下载', async () => {
    mockApiClient.setEngines([
      {
        id: 'cuda134',
        name: 'CUDA 13.x',
        backend: 'cuda134',
        matchType: 'best',
        matchText: '最新最佳',
        isRecommended: true,
        performance: '100%',
        isCurrent: false,
        isInstalled: false,
        downloadSizeMb: 450,
        driverCompliant: true
      },
      {
        id: 'cpu',
        name: 'CPU (AVX2)',
        backend: 'cpu',
        matchType: 'fallback',
        matchText: '保底',
        isRecommended: false,
        performance: 'CPU',
        isCurrent: false,
        isInstalled: true,
        downloadSizeMb: 120,
        driverCompliant: true
      }
    ])
    await useEngineStore.getState().fetchEngineList()

    const startSpy = vi
      .spyOn(useEngineStore.getState(), 'startEngineDownload')
      .mockResolvedValue(true)

    const triggered = await useEngineStore.getState().ensureBestEngineOnStartup()
    expect(triggered).toBe(true)
    expect(startSpy).toHaveBeenCalledWith('cuda134')
    startSpy.mockRestore()
  })

  it('启动自检：最佳引擎已安装时跳过自动下载', async () => {
    mockApiClient.setEngines([
      {
        id: 'cuda134',
        name: 'CUDA 13.x',
        backend: 'cuda134',
        matchType: 'best',
        matchText: '最新最佳',
        isRecommended: true,
        performance: '100%',
        isCurrent: true,
        isInstalled: true,
        downloadSizeMb: 450,
        driverCompliant: true
      }
    ])
    await useEngineStore.getState().fetchEngineList()

    const startSpy = vi
      .spyOn(useEngineStore.getState(), 'startEngineDownload')
      .mockResolvedValue(true)

    const triggered = await useEngineStore.getState().ensureBestEngineOnStartup()
    expect(triggered).toBe(false)
    expect(startSpy).not.toHaveBeenCalled()
    startSpy.mockRestore()
  })

  it('启动自检：后端已有进行中的引擎下载任务时直接附着轮询，不重复发起下载', async () => {
    const getTasksSpy = vi.spyOn(mockApiClient, 'getDownloadTasks').mockResolvedValue([
      {
        taskId: 'task_startup_1',
        modelId: 'engine-cuda134',
        percent: 35,
        receivedBytes: 350,
        totalBytes: 1000,
        speedBps: 1024 * 1024,
        status: 'downloading'
      }
    ])
    const startSpy = vi
      .spyOn(useEngineStore.getState(), 'startEngineDownload')
      .mockResolvedValue(true)

    const triggered = await useEngineStore.getState().ensureBestEngineOnStartup()
    expect(triggered).toBe(true)
    expect(startSpy).not.toHaveBeenCalled()
    expect(useEngineStore.getState().engineDownloadState.isDownloading).toBe(true)
    expect(useEngineStore.getState().engineDownloadState.currentBackend).toBe('cuda134')
    expect(useEngineStore.getState().engineDownloadState.progress).toBe(35)

    getTasksSpy.mockRestore()
    startSpy.mockRestore()
  })
})
