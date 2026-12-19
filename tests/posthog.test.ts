import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'

const mockPosthog = {
  init: vi.fn(),
  register: vi.fn(),
  identify: vi.fn(),
  setPersonProperties: vi.fn(),
  opt_out_capturing: vi.fn(),
  opt_in_capturing: vi.fn(),
  capture: vi.fn(),
  captureException: vi.fn(),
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
    vi.unstubAllEnvs()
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

  it('非生产环境默认跳过 posthog.init 且 captureEvent/captureException 不触发上报', async () => {
    vi.stubGlobal('VITE_POSTHOG_KEY', 'phc_test_key_123')
    vi.stubGlobal('VITE_POSTHOG_HOST', 'https://analytics.example.com')
    vi.stubGlobal('VITE_ENABLE_POSTHOG', 'false')
    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => {})

    const { initPostHog, captureEvent, captureException } = await import('../src/lib/posthog')
    const result = await initPostHog()

    expect(result).toBeUndefined()
    expect(mockPosthog.init).not.toHaveBeenCalled()

    captureEvent('dev_test_event', { foo: 'bar' })
    captureException(new Error('dev test error'))
    expect(mockPosthog.capture).not.toHaveBeenCalled()
    expect(mockPosthog.captureException).not.toHaveBeenCalled()
    logSpy.mockRestore()
  })

  it('非生产环境显式设置 VITE_ENABLE_POSTHOG=true 时以全量录屏与来源属性参数初始化', async () => {
    vi.stubGlobal('VITE_POSTHOG_KEY', 'phc_test_key_123')
    vi.stubGlobal('VITE_POSTHOG_HOST', 'https://analytics.example.com')
    vi.stubGlobal('VITE_ENABLE_POSTHOG', 'true')

    const { initPostHog, captureEvent } = await import('../src/lib/posthog')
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

    captureEvent('enabled_test_event')
    expect(mockPosthog.capture).toHaveBeenCalledWith(
      'enabled_test_event',
      expect.objectContaining({ 运行环境: '开发环境' })
    )
  })

  it('生产环境（import.meta.env.PROD=true）即使未开启 VITE_ENABLE_POSTHOG 也正常初始化', async () => {
    vi.stubEnv('PROD', true)
    vi.stubGlobal('VITE_POSTHOG_KEY', 'phc_prod_key_456')
    vi.stubGlobal('VITE_POSTHOG_HOST', 'https://analytics.example.com')
    vi.stubGlobal('VITE_ENABLE_POSTHOG', 'false')

    const { initPostHog } = await import('../src/lib/posthog')
    const result = await initPostHog()

    expect(result).toBe(mockPosthog)
    expect(mockPosthog.init).toHaveBeenCalledTimes(1)
    expect(mockPosthog.init.mock.calls[0][1]).toMatchObject({
      debug: false
    })
    expect(mockPosthog.register).toHaveBeenCalledWith(
      expect.objectContaining({
        运行环境: '生产环境',
        来源应用: 'ai-engine'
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
