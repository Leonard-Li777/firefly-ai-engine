import { act, renderHook, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

type EventCallback = (event: { payload: boolean }) => void

let registeredListeners: Record<string, EventCallback> = {}
const mockInvoke = vi.fn()
const mockListen = vi.fn(async (eventName: string, cb: EventCallback) => {
  registeredListeners[eventName] = cb
  return () => {
    delete registeredListeners[eventName]
  }
})

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args)
}))

vi.mock('@tauri-apps/api/event', () => ({
  listen: (eventName: string, cb: EventCallback) => mockListen(eventName, cb)
}))

import {
  WINDOW_HIDDEN_CLASS,
  WINDOW_VISIBILITY_EVENT,
  __resetWindowVisibilityForTest,
  useWindowVisibility
} from '../use-window-visibility'

function setDocumentVisibilityState(state: 'visible' | 'hidden') {
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    value: state
  })
}

describe('useWindowVisibility 托盘隐藏与页面可见性联动', () => {
  beforeEach(() => {
    registeredListeners = {}
    mockInvoke.mockReset()
    mockListen.mockClear()
    setDocumentVisibilityState('visible')
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
    __resetWindowVisibilityForTest()
  })

  afterEach(() => {
    __resetWindowVisibilityForTest()
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
    setDocumentVisibilityState('visible')
  })

  it('浏览器 visibilitychange 隐藏/恢复时同步更新返回值与 html.window-hidden 类', () => {
    const { result } = renderHook(() => useWindowVisibility())
    expect(result.current).toBe(true)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(false)

    act(() => {
      setDocumentVisibilityState('hidden')
      document.dispatchEvent(new Event('visibilitychange'))
    })
    expect(result.current).toBe(false)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(true)

    act(() => {
      setDocumentVisibilityState('visible')
      document.dispatchEvent(new Event('visibilitychange'))
    })
    expect(result.current).toBe(true)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(false)
  })

  it('Tauri 静默启动时通过 is_main_window_visible 同步隐藏态，收到托盘唤起事件后恢复', async () => {
    ;(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {}
    mockInvoke.mockResolvedValue(false)

    const { result } = renderHook(() => useWindowVisibility())

    await waitFor(() => {
      expect(result.current).toBe(false)
    })
    expect(mockInvoke).toHaveBeenCalledWith('is_main_window_visible')
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(true)

    act(() => {
      registeredListeners[WINDOW_VISIBILITY_EVENT]?.({ payload: true })
    })
    expect(result.current).toBe(true)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(false)

    act(() => {
      registeredListeners[WINDOW_VISIBILITY_EVENT]?.({ payload: false })
    })
    expect(result.current).toBe(false)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(true)
  })

  it('实时 Tauri 事件优先于延迟返回的初始 invoke 快照', async () => {
    ;(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {}
    let resolveInvoke!: (val: boolean) => void
    mockInvoke.mockImplementation(
      () =>
        new Promise<boolean>(resolve => {
          resolveInvoke = resolve
        })
    )

    const { result } = renderHook(() => useWindowVisibility())

    await waitFor(() => {
      expect(registeredListeners[WINDOW_VISIBILITY_EVENT]).toBeDefined()
    })

    act(() => {
      registeredListeners[WINDOW_VISIBILITY_EVENT]?.({ payload: false })
    })
    expect(result.current).toBe(false)

    // 迟到的旧 invoke 快照返回 true，不应覆盖已经收到的隐藏事件
    await act(async () => {
      resolveInvoke(true)
      await Promise.resolve()
    })
    expect(result.current).toBe(false)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(true)
  })

  it('Tauri 环境下 window.focus 兜底复核 is_main_window_visible，防止事件遗漏导致永久隐藏', async () => {
    ;(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {}
    mockInvoke.mockResolvedValueOnce(false).mockResolvedValueOnce(true)

    const { result } = renderHook(() => useWindowVisibility())
    await waitFor(() => {
      expect(result.current).toBe(false)
    })
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(true)

    // 模拟系统窗口获焦但未收到 Tauri 事件：focus 触发 is_main_window_visible 复核并恢复可见
    act(() => {
      window.dispatchEvent(new Event('focus'))
    })
    await waitFor(() => {
      expect(result.current).toBe(true)
    })
    expect(mockInvoke).toHaveBeenCalledTimes(2)
    expect(document.documentElement.classList.contains(WINDOW_HIDDEN_CLASS)).toBe(false)
  })

  it('Tauri 环境下 document visibilitychange 切回 visible 时复核 is_main_window_visible', async () => {
    ;(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {}
    mockInvoke.mockResolvedValueOnce(false).mockResolvedValueOnce(true)

    const { result } = renderHook(() => useWindowVisibility())
    await waitFor(() => {
      expect(result.current).toBe(false)
    })

    act(() => {
      setDocumentVisibilityState('visible')
      document.dispatchEvent(new Event('visibilitychange'))
    })
    await waitFor(() => {
      expect(result.current).toBe(true)
    })
    expect(mockInvoke).toHaveBeenCalledTimes(2)
  })
})
