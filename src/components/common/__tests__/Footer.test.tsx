import { act, render, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

type TauriEventCb = (event: { payload: unknown }) => void
let tauriListeners: Record<string, TauriEventCb> = {}
const mockListen = vi.fn(async (eventName: string, cb: TauriEventCb) => {
  tauriListeners[eventName] = cb
  return () => {
    delete tauriListeners[eventName]
  }
})

vi.mock('@tauri-apps/api/event', () => ({
  listen: (eventName: string, cb: TauriEventCb) => mockListen(eventName, cb)
}))

vi.mock('../../../hooks/use-window-visibility', () => ({
  useWindowVisibility: () => true
}))

import { Footer } from '../Footer'
import { useEngineStore } from '../../../stores/engine-store'

describe('Footer 状态单源轮询与 engine:status-changed 回归测试（Ticket 07）', () => {
  const originalFetchEngineStatus = useEngineStore.getState().fetchEngineStatus

  beforeEach(() => {
    tauriListeners = {}
    mockListen.mockClear()
    vi.useFakeTimers()
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    useEngineStore.setState({ fetchEngineStatus: originalFetchEngineStatus })
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
  })

  it('可见时承担 2.5s 周期静默轮询，且响应 Tauri engine:status-changed 事件', async () => {
    ;(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {}
    const fetchStatusSpy = vi.fn().mockResolvedValue(undefined)
    useEngineStore.setState({
      fetchEngineStatus: fetchStatusSpy,
      engineStatus: {
        status: 'ready',
        active_backend: 'vulkan',
        current_model: 'Qwen3.5',
        models_dir: 'D:\\models',
        vram_usage_mb: 1024,
        port: 38400,
        hardware: {
          gpu_name: 'RTX 3060',
          total_vram_gb: 12,
          best_tier: 'cuda',
          current_tier: 'vulkan',
          is_integrated: false
        }
      }
    })

    render(<Footer onNavigateTab={vi.fn()} />)

    // 推进 2.5s 应触发 1 次轮询；推进 5s 共 2 次
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2500)
    })
    expect(fetchStatusSpy).toHaveBeenCalledWith(true)
    const countAfterOneTick = fetchStatusSpy.mock.calls.length
    expect(countAfterOneTick).toBeGreaterThanOrEqual(1)

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2500)
    })
    expect(fetchStatusSpy.mock.calls.length).toBeGreaterThan(countAfterOneTick)

    // 确认监听了 engine:status-changed，且收到事件时立即将 payload 写入 store.engineStatus
    vi.useRealTimers()
    await waitFor(() => {
      expect(tauriListeners['engine:status-changed']).toBeDefined()
    })
    const pushedStatus = {
      ...useEngineStore.getState().engineStatus!,
      status: 'processing' as const,
      vram_usage_mb: 2048
    }
    act(() => {
      tauriListeners['engine:status-changed']({ payload: pushedStatus })
    })
    expect(useEngineStore.getState().engineStatus?.status).toBe('processing')
    expect(useEngineStore.getState().engineStatus?.vram_usage_mb).toBe(2048)
  })
})
