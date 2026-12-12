import { describe, it, expect, vi, afterEach } from 'vitest'
import {
  isDevToolsShortcut,
  isBlockedProdDevToolsShortcut,
  setupDevToolsShortcut
} from '../src/lib/devtools-shortcut'

describe('devtools-shortcut.ts 快捷键判定与监听测试', () => {
  afterEach(() => {
    vi.restoreAllMocks()
  })

  it('生产模式仅允许 Ctrl+Shift+F12 触发，拒绝单按 F12、额外修饰键与长按重复', () => {
    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: true, altKey: false, metaKey: false, repeat: false },
        true
      )
    ).toBe(true)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: false, shiftKey: false, altKey: false, metaKey: false },
        true
      )
    ).toBe(false)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: false, altKey: false, metaKey: false },
        true
      )
    ).toBe(false)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: true, altKey: true, metaKey: false },
        true
      )
    ).toBe(false)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: true, altKey: false, metaKey: true },
        true
      )
    ).toBe(false)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: true, altKey: false, metaKey: false, repeat: true },
        true
      )
    ).toBe(false)
  })

  it('生产模式拦截默认单按 F12 与 Ctrl+Shift+I 防止绕过快捷键约束', () => {
    expect(
      isBlockedProdDevToolsShortcut(
        { key: 'F12', ctrlKey: false, shiftKey: false, altKey: false, metaKey: false },
        true
      )
    ).toBe(true)

    expect(
      isBlockedProdDevToolsShortcut(
        { key: 'I', ctrlKey: true, shiftKey: true, altKey: false, metaKey: false },
        true
      )
    ).toBe(true)

    expect(
      isBlockedProdDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: true, altKey: false, metaKey: false },
        true
      )
    ).toBe(false)

    expect(
      isBlockedProdDevToolsShortcut(
        { key: 'F12', ctrlKey: false, shiftKey: false, altKey: false, metaKey: false },
        false
      )
    ).toBe(false)
  })

  it('开发模式仅允许无修饰键单按 F12 触发并忽略长按 repeat', () => {
    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: false, shiftKey: false, altKey: false, metaKey: false, repeat: false },
        false
      )
    ).toBe(true)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: true, shiftKey: false, altKey: false, metaKey: false },
        false
      )
    ).toBe(false)

    expect(
      isDevToolsShortcut(
        { key: 'F12', ctrlKey: false, shiftKey: false, altKey: false, metaKey: false, repeat: true },
        false
      )
    ).toBe(false)
  })

  it('非 Tauri 浏览器环境下不拦截原生 F12 也不触发回调', () => {
    const onToggle = vi.fn()
    const cleanup = setupDevToolsShortcut({ isProd: false, isTauriRuntime: false, onToggle })

    const devEvent = new KeyboardEvent('keydown', { key: 'F12', cancelable: true })
    window.dispatchEvent(devEvent)
    expect(onToggle).not.toHaveBeenCalled()
    expect(devEvent.defaultPrevented).toBe(false)

    cleanup()
  })

  it('Tauri 生产态仅 Ctrl+Shift+F12 触发回调，单按 F12 与 Ctrl+Shift+I 被阻止默认行为且支持清理卸载', () => {
    const onToggle = vi.fn()
    const cleanup = setupDevToolsShortcut({ isProd: true, isTauriRuntime: true, onToggle })

    const bareF12 = new KeyboardEvent('keydown', { key: 'F12', cancelable: true })
    window.dispatchEvent(bareF12)
    expect(onToggle).not.toHaveBeenCalled()
    expect(bareF12.defaultPrevented).toBe(true)

    const ctrlShiftI = new KeyboardEvent('keydown', {
      key: 'I',
      ctrlKey: true,
      shiftKey: true,
      cancelable: true
    })
    window.dispatchEvent(ctrlShiftI)
    expect(onToggle).not.toHaveBeenCalled()
    expect(ctrlShiftI.defaultPrevented).toBe(true)

    const prodEvent = new KeyboardEvent('keydown', {
      key: 'F12',
      ctrlKey: true,
      shiftKey: true,
      cancelable: true
    })
    window.dispatchEvent(prodEvent)
    expect(onToggle).toHaveBeenCalledTimes(1)
    expect(prodEvent.defaultPrevented).toBe(true)

    cleanup()
    window.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'F12', ctrlKey: true, shiftKey: true, cancelable: true })
    )
    expect(onToggle).toHaveBeenCalledTimes(1)
  })

  it('同步 throw 与异步 reject 均显式 warn 上报而非静默吞异常', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})

    const cleanupSync = setupDevToolsShortcut({
      isProd: true,
      isTauriRuntime: true,
      onToggle: () => {
        throw new Error('sync boom')
      }
    })
    window.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'F12', ctrlKey: true, shiftKey: true, cancelable: true })
    )
    await Promise.resolve()
    await Promise.resolve()
    expect(warnSpy).toHaveBeenCalledWith(expect.stringContaining('[DevTools]'), expect.any(Error))
    cleanupSync()

    warnSpy.mockClear()

    const cleanupAsync = setupDevToolsShortcut({
      isProd: true,
      isTauriRuntime: true,
      onToggle: () => Promise.reject(new Error('async boom'))
    })
    window.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'F12', ctrlKey: true, shiftKey: true, cancelable: true })
    )
    await Promise.resolve()
    await Promise.resolve()
    expect(warnSpy).toHaveBeenCalledWith(expect.stringContaining('[DevTools]'), expect.any(Error))
    cleanupAsync()
  })
})
