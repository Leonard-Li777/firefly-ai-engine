import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'

const mockPosthog = {
  init: vi.fn(),
  register: vi.fn(),
  identify: vi.fn(),
  setPersonProperties: vi.fn(),
  opt_out_capturing: vi.fn(),
  opt_in_capturing: vi.fn(),
  capture: vi.fn(),
  reset: vi.fn()
}

vi.mock('posthog-js/dist/module.full.no-external', () => ({
  default: mockPosthog
}))

describe('posthog.ts 初始化参数测试', () => {
  beforeEach(() => {
    vi.resetModules()
    vi.clearAllMocks()
    vi.useFakeTimers()
    window.localStorage.clear()
    vi.stubGlobal('fetch', vi.fn(async () => new Response(null, { status: 200 })))
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.unstubAllGlobals()
  })

  it('未配置 VITE_POSTHOG_KEY 时跳过 posthog.init 并返回 undefined', async () => {
    vi.stubGlobal('VITE_POSTHOG_KEY', '')
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})

    const { initPostHog } = await import('../src/lib/posthog')
    const result = await initPostHog()

    expect(result).toBeUndefined()
    expect(mockPosthog.init).not.toHaveBeenCalled()
    expect(warnSpy).toHaveBeenCalledWith(expect.stringContaining('VITE_POSTHOG_KEY'))
    warnSpy.mockRestore()
  })

  it('配置 VITE_POSTHOG_KEY 时以全量录屏与来源属性参数初始化', async () => {
    vi.stubGlobal('VITE_POSTHOG_KEY', 'phc_test_key_123')
    vi.stubGlobal('VITE_POSTHOG_HOST', 'https://analytics.example.com')

    const { initPostHog } = await import('../src/lib/posthog')
    const result = await initPostHog()

    expect(result).toBe(mockPosthog)
    expect(mockPosthog.init).toHaveBeenCalledTimes(1)

    const [key, config] = mockPosthog.init.mock.calls[0]
    expect(key).toBe('phc_test_key_123')
    expect(config).toMatchObject({
      api_host: 'https://analytics.example.com',
      autocapture: true,
      disable_session_recording: false,
      enable_recording_console_log: true,
      capture_performance: false,
      capture_exceptions: true,
      session_recording: {
        sampleRate: 1,
        blockClass: 'ph-no-capture',
        maskTextClass: 'ph-mask'
      }
    })

    expect(mockPosthog.register).toHaveBeenCalledWith(
      expect.objectContaining({
        来源应用: 'ai-engine'
      })
    )

    expect(mockPosthog.identify).toHaveBeenCalledTimes(1)
    expect(mockPosthog.setPersonProperties).toHaveBeenCalledWith(
      expect.objectContaining({
        session_recording_enabled: true,
        app: 'firefly-ai-engine'
      })
    )
  })

  it('加载 posthog 模块时必须通过 posthog-recorder 在 window.__PosthogExtensions__ 上注册 initSessionRecording 与 rrweb.record', async () => {
    await import('../src/lib/posthog')

    const ext = (window as unknown as {
      __PosthogExtensions__?: {
        initSessionRecording?: unknown
        rrweb?: { record?: unknown }
      }
    }).__PosthogExtensions__
    expect(typeof ext?.initSessionRecording).toBe('function')
    expect(typeof ext?.rrweb?.record).toBe('function')
  })
})
