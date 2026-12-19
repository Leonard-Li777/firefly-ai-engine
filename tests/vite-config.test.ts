import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import path from 'path'

const engineRoot = path.resolve(__dirname, '..')
const monorepoRoot = path.resolve(engineRoot, '../../')

const mockLoadEnv = vi.fn(() => ({}))
const mockExistsSync = vi.fn<(p: string) => boolean>(() => false)

vi.mock('vite', () => ({
  defineConfig: (fn: unknown) => fn,
  loadEnv: mockLoadEnv
}))

vi.mock('@vitejs/plugin-react', () => ({
  default: () => ({ name: 'mock-react' })
}))

vi.mock('@tailwindcss/vite', () => ({
  default: () => ({ name: 'mock-tailwind' })
}))

vi.mock('fs', () => ({
  default: { existsSync: mockExistsSync },
  existsSync: mockExistsSync
}))

describe('vite.config.ts 双场景 .env 回退逻辑测试', () => {
  const originalKey = process.env.VITE_POSTHOG_KEY
  const originalHost = process.env.VITE_POSTHOG_HOST
  const originalEnable = process.env.VITE_ENABLE_POSTHOG
  const originalEnableFallback = process.env.ENABLE_POSTHOG

  beforeEach(() => {
    vi.resetModules()
    vi.clearAllMocks()
    delete process.env.VITE_POSTHOG_KEY
    delete process.env.VITE_POSTHOG_HOST
    delete process.env.VITE_ENABLE_POSTHOG
    delete process.env.ENABLE_POSTHOG
  })

  afterEach(() => {
    if (originalKey === undefined) delete process.env.VITE_POSTHOG_KEY
    else process.env.VITE_POSTHOG_KEY = originalKey
    if (originalHost === undefined) delete process.env.VITE_POSTHOG_HOST
    else process.env.VITE_POSTHOG_HOST = originalHost
    if (originalEnable === undefined) delete process.env.VITE_ENABLE_POSTHOG
    else process.env.VITE_ENABLE_POSTHOG = originalEnable
    if (originalEnableFallback === undefined) delete process.env.ENABLE_POSTHOG
    else process.env.ENABLE_POSTHOG = originalEnableFallback
  })

  it('当前目录存在 .env 时优先使用当前目录，不回退 monorepo 根', async () => {
    mockExistsSync.mockImplementation(p => {
      const normalized = path.resolve(String(p))
      return (
        normalized === path.resolve(engineRoot, '.env') ||
        normalized === path.resolve(monorepoRoot, 'pnpm-workspace.yaml') ||
        normalized === path.resolve(monorepoRoot, '.env')
      )
    })
    mockLoadEnv.mockReturnValue({ VITE_POSTHOG_KEY: 'local_key' })

    const { default: configFn } = await import('../vite.config')
    const config = (configFn as any)({ mode: 'development', command: 'serve' })

    expect(mockLoadEnv).toHaveBeenCalledWith('development', engineRoot, '')
    expect(config.define.VITE_POSTHOG_KEY).toBe(JSON.stringify('local_key'))
  })

  it('当前目录无 .env 且确认为 monorepo 子模块时回退读取 monorepo 根 .env', async () => {
    mockExistsSync.mockImplementation(p => {
      const normalized = path.resolve(String(p))
      return (
        normalized === path.resolve(monorepoRoot, 'pnpm-workspace.yaml') ||
        normalized === path.resolve(monorepoRoot, '.env')
      )
    })
    mockLoadEnv.mockReturnValue({ VITE_POSTHOG_KEY: 'monorepo_key' })

    const { default: configFn } = await import('../vite.config')
    const config = (configFn as any)({ mode: 'production', command: 'build' })

    expect(mockLoadEnv).toHaveBeenCalledWith('production', monorepoRoot, '')
    expect(config.define.VITE_POSTHOG_KEY).toBe(JSON.stringify('monorepo_key'))
  })

  it('独立克隆场景（无 pnpm-workspace.yaml）即使上层存在 .env 也不回退读取', async () => {
    mockExistsSync.mockImplementation(p => {
      const normalized = path.resolve(String(p))
      return normalized === path.resolve(monorepoRoot, '.env')
    })
    mockLoadEnv.mockReturnValue({})

    const { default: configFn } = await import('../vite.config')
    const config = (configFn as any)({ mode: 'production', command: 'build' })

    expect(mockLoadEnv).toHaveBeenCalledWith('production', engineRoot, '')
    expect(config.define.VITE_POSTHOG_KEY).toBe(JSON.stringify(''))
  })

  it('process.env.VITE_POSTHOG_KEY 优先级高于 .env 文件中的值', async () => {
    process.env.VITE_POSTHOG_KEY = 'ci_override_key'
    mockExistsSync.mockReturnValue(false)
    mockLoadEnv.mockReturnValue({ VITE_POSTHOG_KEY: 'file_key' })

    const { default: configFn } = await import('../vite.config')
    const config = (configFn as any)({ mode: 'production', command: 'build' })

    expect(config.define.VITE_POSTHOG_KEY).toBe(JSON.stringify('ci_override_key'))
  })

  it('VITE_ENABLE_POSTHOG 默认为 false，支持通过 process.env 或 .env 显式开启', async () => {
    mockExistsSync.mockReturnValue(false)
    mockLoadEnv.mockReturnValue({})

    const { default: configFn } = await import('../vite.config')
    const defaultConfig = (configFn as any)({ mode: 'development', command: 'serve' })
    expect(defaultConfig.define.VITE_ENABLE_POSTHOG).toBe(JSON.stringify('false'))

    process.env.ENABLE_POSTHOG = 'true'
    const enabledConfig = (configFn as any)({ mode: 'development', command: 'serve' })
    expect(enabledConfig.define.VITE_ENABLE_POSTHOG).toBe(JSON.stringify('true'))
  })
})
