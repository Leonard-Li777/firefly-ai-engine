import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { normalizeSupportedLanguage } from '../src/lib/language'

const mockState = vi.hoisted(() => ({
  isTauri: false,
  setEngineLanguage: vi.fn(),
  listen: vi.fn()
}))

vi.mock('../src/api/provider', () => ({
  isTauriEnvironment: () => mockState.isTauri,
  getEngineApiClient: () => ({
    setEngineLanguage: mockState.setEngineLanguage
  })
}))

vi.mock('@tauri-apps/api/event', () => ({
  listen: mockState.listen
}))

import {
  bindEngineLanguageBridge,
  ENGINE_LANGUAGE_CHANGED_EVENT,
  syncEngineLanguage
} from '../src/lib/language-sync'

describe('normalizeSupportedLanguage', () => {
  it('支持全部 10 种标准语种及大小写/首尾空白规范化', () => {
    expect(normalizeSupportedLanguage('zh-CN')).toBe('zh-CN')
    expect(normalizeSupportedLanguage('  en-us  ')).toBe('en-US')
    expect(normalizeSupportedLanguage('JA-jp')).toBe('ja-JP')
    expect(normalizeSupportedLanguage('ko-KR')).toBe('ko-KR')
    expect(normalizeSupportedLanguage('fr-FR')).toBe('fr-FR')
    expect(normalizeSupportedLanguage('de-DE')).toBe('de-DE')
    expect(normalizeSupportedLanguage('es-ES')).toBe('es-ES')
    expect(normalizeSupportedLanguage('ru-RU')).toBe('ru-RU')
    expect(normalizeSupportedLanguage('pt-PT')).toBe('pt-PT')
    expect(normalizeSupportedLanguage('ar-EG')).toBe('ar-EG')
  })

  it('支持下划线折叠与语言前缀回退', () => {
    expect(normalizeSupportedLanguage('zh_TW')).toBe('zh-CN')
    expect(normalizeSupportedLanguage('en_GB')).toBe('en-US')
    expect(normalizeSupportedLanguage('pt_BR')).toBe('pt-PT')
    expect(normalizeSupportedLanguage('ar_SA')).toBe('ar-EG')
    expect(normalizeSupportedLanguage('fr')).toBe('fr-FR')
  })

  it('拒绝空值、超长(>35)、含非法字符或不受支持的语种，与 Rust normalize_locale 对齐', () => {
    expect(normalizeSupportedLanguage(null)).toBeNull()
    expect(normalizeSupportedLanguage(undefined)).toBeNull()
    expect(normalizeSupportedLanguage('')).toBeNull()
    expect(normalizeSupportedLanguage('   ')).toBeNull()
    expect(normalizeSupportedLanguage(`en-${'a'.repeat(33)}`)).toBeNull()
    expect(normalizeSupportedLanguage('en-US;rm')).toBeNull()
    expect(normalizeSupportedLanguage('zh/CN')).toBeNull()
    expect(normalizeSupportedLanguage('zh CN')).toBeNull()
    expect(normalizeSupportedLanguage('it-IT')).toBeNull()
    expect(normalizeSupportedLanguage('xx-YY')).toBeNull()
  })
})

describe('bindEngineLanguageBridge', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    mockState.isTauri = false
  })

  it('非 Tauri 环境下为空操作且不注册监听器', () => {
    const onChanged = vi.fn()
    const dispose = bindEngineLanguageBridge(onChanged)
    expect(mockState.listen).not.toHaveBeenCalled()
    dispose()
    expect(onChanged).not.toHaveBeenCalled()
  })

  it('Tauri 环境下收到合法语言事件触发回调，非法或空载荷被忽略', async () => {
    mockState.isTauri = true
    let capturedHandler: ((event: { payload?: { language?: unknown } }) => void) | null = null
    const off = vi.fn()
    mockState.listen.mockImplementation(async (_eventName, handler) => {
      capturedHandler = handler
      return off
    })

    const onChanged = vi.fn()
    const dispose = bindEngineLanguageBridge(onChanged)
    await vi.waitFor(() => {
      expect(mockState.listen).toHaveBeenCalledWith(
        ENGINE_LANGUAGE_CHANGED_EVENT,
        expect.any(Function)
      )
    })

    capturedHandler!({ payload: { language: 'en_GB' } })
    capturedHandler!({ payload: { language: 'it-IT' } })
    capturedHandler!({ payload: { language: 123 } })
    capturedHandler!({ payload: {} })

    expect(onChanged).toHaveBeenCalledTimes(1)
    expect(onChanged).toHaveBeenCalledWith('en-US')

    dispose()
    expect(off).toHaveBeenCalledTimes(1)
  })

  it('listen 尚未 resolve 时提前 dispose 会立即清理监听器且不再回调', async () => {
    mockState.isTauri = true
    const off = vi.fn()
    let resolveListen!: (fn: () => void) => void
    const holder: {
      handler?: (event: { payload?: { language?: unknown } }) => void
    } = {}

    mockState.listen.mockImplementation((_eventName, handler) => {
      holder.handler = handler
      return new Promise<() => void>(resolve => {
        resolveListen = resolve
      })
    })

    const onChanged = vi.fn()
    const dispose = bindEngineLanguageBridge(onChanged)
    await vi.waitFor(() => {
      expect(mockState.listen).toHaveBeenCalledTimes(1)
    })

    // 提前卸载
    dispose()
    resolveListen(off)
    await Promise.resolve()
    await Promise.resolve()

    expect(off).toHaveBeenCalledTimes(1)
    holder.handler?.({ payload: { language: 'ja-JP' } })
    expect(onChanged).not.toHaveBeenCalled()
  })
})

describe('syncEngineLanguage', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    vi.useFakeTimers()
  })

  afterEach(() => {
    vi.useRealTimers()
  })

  it('空字符串或纯空白直接跳过，不调用后端接口', () => {
    syncEngineLanguage('', { immediate: true })
    syncEngineLanguage('   ', { immediate: true })
    expect(mockState.setEngineLanguage).not.toHaveBeenCalled()
  })

  it('immediate 模式立即派发并在后端返回 ok 时触发 onSynced', async () => {
    mockState.setEngineLanguage.mockResolvedValueOnce({ ok: true, language: 'en-US' })
    const onSynced = vi.fn()

    syncEngineLanguage('en-US', { immediate: true, onSynced })
    await Promise.resolve()
    await Promise.resolve()

    expect(mockState.setEngineLanguage).toHaveBeenCalledWith('en-US')
    expect(onSynced).toHaveBeenCalledWith('en-US')
  })

  it('高频 debounce 切换仅派发最终语言', async () => {
    mockState.setEngineLanguage.mockResolvedValue({ ok: true, language: 'ja-JP' })
    const onSynced = vi.fn()

    syncEngineLanguage('en-US', { onSynced })
    syncEngineLanguage('fr-FR', { onSynced })
    syncEngineLanguage('ja-JP', { onSynced })

    await vi.advanceTimersByTimeAsync(350)

    expect(mockState.setEngineLanguage).toHaveBeenCalledTimes(1)
    expect(mockState.setEngineLanguage).toHaveBeenCalledWith('ja-JP')
    expect(onSynced).toHaveBeenCalledWith('ja-JP')
  })
})
