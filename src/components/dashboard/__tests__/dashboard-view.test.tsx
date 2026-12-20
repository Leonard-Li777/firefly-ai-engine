import { act, render } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { DashboardView } from '../dashboard-view'
import { useEngineStore } from '../../../stores/engine-store'

describe('DashboardView 消除双份 2.5s 轮询（Ticket 07）', () => {
  const originalFetchEngineStatus = useEngineStore.getState().fetchEngineStatus

  beforeEach(() => {
    vi.useFakeTimers()
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    useEngineStore.setState({ fetchEngineStatus: originalFetchEngineStatus })
  })

  it('store 已有 engineStatus 时不再挂 2.5s setInterval 重复轮询', async () => {
    const fetchStatusSpy = vi.fn().mockResolvedValue(undefined)
    useEngineStore.setState({
      fetchEngineStatus: fetchStatusSpy,
      engineStatus: {
        status: 'ready',
        active_backend: 'vulkan',
        current_model: 'Qwen3.5',
        models_dir: 'D:\\models',
        vram_usage_mb: 1200,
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

    render(<DashboardView />)

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000)
    })

    expect(fetchStatusSpy).not.toHaveBeenCalled()
  })

  it('store engineStatus 为 null 时仅执行 1 次首屏挂载兜底拉取，后续不开启定时轮询', async () => {
    const fetchStatusSpy = vi.fn().mockResolvedValue(undefined)
    useEngineStore.setState({
      fetchEngineStatus: fetchStatusSpy,
      engineStatus: null
    })

    render(<DashboardView />)
    expect(fetchStatusSpy).toHaveBeenCalledTimes(1)
    expect(fetchStatusSpy).toHaveBeenCalledWith(true)

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000)
    })

    expect(fetchStatusSpy).toHaveBeenCalledTimes(1)
  })
})
