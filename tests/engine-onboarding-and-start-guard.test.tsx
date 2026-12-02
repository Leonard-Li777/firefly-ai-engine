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
})
