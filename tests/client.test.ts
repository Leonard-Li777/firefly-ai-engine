import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { HttpEngineApiClient } from '../src/api/client'
import {
  FallbackEngineApiClient,
  getEngineApiClient,
  setEngineApiClient,
  isMockMode
} from '../src/api/provider'
import { mockApiClient } from '../src/api/mock-client'
import type { IEngineApiClient } from '../src/api/client'

// ---------------------------------------------------------------------------
// fetch stub 基础设施：拦截全局 fetch，按注册的路径返回响应
// ---------------------------------------------------------------------------
type RouteHandler = (init?: RequestInit) => { status?: number; body: any }

function installFetchStub() {
  const routes = new Map<string, RouteHandler>()
  const calls: Array<{ url: string; init?: RequestInit }> = []

  vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
    calls.push({ url, init })
    const path = url.replace(/^https?:\/\/[^/]+/, '')
    const handler = routes.get(path)
    if (!handler) return new Response(JSON.stringify({ error: 'not found' }), { status: 404 })
    const { status = 200, body } = handler(init)
    return new Response(typeof body === 'string' ? body : JSON.stringify(body), { status })
  }))

  return {
    routes,
    calls,
    on(path: string, handler: RouteHandler) {
      routes.set(path, handler)
    },
    lastCall() {
      return calls[calls.length - 1]
    }
  }
}

describe('HttpEngineApiClient 纯 HTTP 分支测试', () => {
  let stub: ReturnType<typeof installFetchStub>
  // jsdom 无 Tauri internals，ensureReady 会自动跳过端口探测
  const client = new HttpEngineApiClient('http://127.0.0.1:38400')

  beforeEach(() => {
    stub = installFetchStub()
  })

  afterEach(() => {
    vi.unstubAllGlobals()
  })

  it('getEngineStatus 请求正确 URL 并返回解析后的 JSON', async () => {
    stub.on('/api/engine/status', () => ({ body: { status: 'ready', port: 38400 } }))

    const status = await client.getEngineStatus()

    expect(status.status).toBe('ready')
    expect(stub.lastCall().url).toBe('http://127.0.0.1:38400/api/engine/status')
  })

  it('startEngine 发送 POST 且 Content-Type 为 application/json', async () => {
    stub.on('/api/engine/start', () => ({ body: { success: true } }))

    const res = await client.startEngine()

    expect(res.success).toBe(true)
    const { init } = stub.lastCall()
    expect(init?.method).toBe('POST')
    expect((init?.headers as any)['Content-Type']).toBe('application/json')
  })

  it('HTTP 500 时抛出含状态码与路径的明确错误（不再静默伪装成功）', async () => {
    stub.on('/api/engine/start', () => ({ status: 500, body: {} }))

    await expect(client.startEngine()).rejects.toThrow(/HTTP 500 .*\/api\/engine\/start/)
  })

  it('HTTP 422 含后端 error 字段时直接透出真实错误信息并附带 status/path', async () => {
    stub.on('/api/engine/start', () => ({
      status: 422,
      body: { success: false, error: '没有任何与当前硬件指令集兼容的可用引擎' }
    }))

    await expect(client.startEngine()).rejects.toMatchObject({
      message: '没有任何与当前硬件指令集兼容的可用引擎',
      status: 422,
      path: '/api/engine/start'
    })
  })

  it('非 2xx 响应支持 message / error.message / text/plain 及空白 error 兜底', async () => {
    stub.on('/api/engine/start', () => ({ status: 400, body: { error: '   ' } }))
    await expect(client.startEngine()).rejects.toThrow(/HTTP 400 .*\/api\/engine\/start/)

    stub.on('/api/engine/start', () => ({ status: 422, body: { message: '模型未就绪' } }))
    await expect(client.startEngine()).rejects.toThrow('模型未就绪')

    stub.on('/api/engine/start', () => ({ status: 500, body: { error: { message: '嵌套错误' } } }))
    await expect(client.startEngine()).rejects.toThrow('嵌套错误')

    stub.on('/api/engine/start', () => ({ status: 502, body: 'Bad Gateway from upstream' }))
    await expect(client.startEngine()).rejects.toThrow('Bad Gateway from upstream')
  })

  it('switchModel 请求体包含 modelId/source/localPath/modelName', async () => {
    stub.on('/api/models/switch', () => ({ body: { success: true, currentModel: 'm' } }))

    await client.switchModel('qwen-2b', 'modelscope', 'D:/m.gguf', 'Qwen2')

    const body = JSON.parse((stub.lastCall().init?.body as string) || '{}')
    expect(body).toEqual({ modelId: 'qwen-2b', source: 'modelscope', localPath: 'D:/m.gguf', modelName: 'Qwen2' })
  })

  it('listModels 支持 source 查询参数拼接', async () => {
    stub.on('/api/models?source=huggingface', () => ({ body: [] }))

    await client.listModels('huggingface')

    expect(stub.lastCall().url).toBe('http://127.0.0.1:38400/api/models?source=huggingface')
  })

  it('响应非数组时抛出格式异常错误（不再回退 mock 数据）', async () => {
    stub.on('/api/models', () => ({ body: { unexpected: true } }))

    await expect(client.listModels()).rejects.toThrow('模型列表响应格式异常')
  })

  it('resumeModelDownload 为明确不支持的契约（抛错而非 no-op 伪装）', async () => {
    await expect(client.resumeModelDownload('task-1')).rejects.toThrow('resumeModelDownload 不受支持')
  })

  it('pauseModelDownload 走 cancel 端点（后端无真正暂停能力）', async () => {
    stub.on('/api/models/download/cancel/task-9', () => ({ body: { success: true } }))

    await client.pauseModelDownload('task-9')

    expect(stub.lastCall().url).toBe('http://127.0.0.1:38400/api/models/download/cancel/task-9')
  })
})

describe('Provider 注入 seam 测试', () => {
  afterEach(() => {
    // 恢复默认装配，避免污染其它测试
    setEngineApiClient(null)
    vi.unstubAllGlobals()
  })

  it('浏览器/测试环境（无 Tauri）默认装配 mock 演示数据', () => {
    expect(isMockMode()).toBe(true)
  })

  it('setEngineApiClient 可注入受控 fake，store/hook 经同一 seam 拿到它', async () => {
    const fake: IEngineApiClient = {
      getEngineStatus: vi.fn(async () => ({ status: 'ready', port: 38400 } as any)),
      startEngine: vi.fn(async () => ({ success: true })),
      clearEngineLogs: vi.fn(async () => ({ success: true }))
    } as unknown as IEngineApiClient

    setEngineApiClient(fake)

    expect(isMockMode()).toBe(false)
    expect(getEngineApiClient()).toBe(fake)
    await getEngineApiClient().startEngine()
    expect(fake.startEngine).toHaveBeenCalledTimes(1)
  })

  it('setEngineApiClient(null) 恢复默认装配', () => {
    const fake = {} as IEngineApiClient
    setEngineApiClient(fake)
    expect(getEngineApiClient()).toBe(fake)

    setEngineApiClient(null)
    expect(isMockMode()).toBe(true)
  })
})

describe('FallbackEngineApiClient 写操作禁止回退 mock 回归测试', () => {
  let stub: ReturnType<typeof installFetchStub>
  let client: FallbackEngineApiClient

  beforeEach(() => {
    stub = installFetchStub()
    client = new FallbackEngineApiClient(new HttpEngineApiClient('http://127.0.0.1:38400'))
  })

  afterEach(() => {
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
  })

  it('startEngine 遇到 HTTP 422 或网络异常时直接抛错，严禁回退 mock 返回 success: true', async () => {
    const mockStartSpy = vi.spyOn(mockApiClient, 'startEngine')
    stub.on('/api/engine/start', () => ({
      status: 422,
      body: { success: false, error: '没有任何与当前硬件指令集兼容的可用引擎' }
    }))

    await expect(client.startEngine()).rejects.toThrow('没有任何与当前硬件指令集兼容的可用引擎')
    expect(mockStartSpy).not.toHaveBeenCalled()

    vi.stubGlobal('fetch', vi.fn(async () => {
      throw new Error('ECONNREFUSED')
    }))
    await expect(client.startEngine()).rejects.toThrow('ECONNREFUSED')
    expect(mockStartSpy).not.toHaveBeenCalled()
  })

  it('其余写操作失败时直接抛错不走 mock 回退', async () => {
    stub.on('/api/engine/stop', () => ({ status: 500, body: { error: '停止失败' } }))
    stub.on('/api/engine/switch', () => ({ status: 422, body: { error: '引擎未安装' } }))
    stub.on('/api/engine/delete', () => ({ status: 400, body: { error: '不能删除当前引擎' } }))
    stub.on('/api/engine/download/start', () => ({ status: 500, body: { error: '下载启动失败' } }))
    stub.on('/api/engine/reset-downgrade', () => ({ status: 500, body: { error: '重置降级失败' } }))
    stub.on('/api/engine/language', () => ({ status: 500, body: { error: '语言保存失败' } }))
    stub.on('/api/engine/logs/clear', () => ({ status: 500, body: { error: '清空日志失败' } }))
    stub.on('/api/models/switch', () => ({ status: 404, body: { error: '模型不存在' } }))
    stub.on('/api/models/params', () => ({ status: 500, body: { error: '参数保存失败' } }))
    stub.on('/api/engine/models-dir', () => ({
      status: 409,
      body: {
        success: false,
        code: 'WEMM_MODELS_LOCKED',
        error: 'Models directory is currently in use by another task: download'
      }
    }))
    stub.on('/api/engine/params', () => ({ status: 500, body: { error: '运行时参数保存失败' } }))

    const mockUpdateDirSpy = vi.spyOn(mockApiClient, 'updateModelStoragePath')
    const mockUpdateParamsSpy = vi.spyOn(mockApiClient, 'updateRuntimeParams')

    await expect(client.stopEngine()).rejects.toThrow('停止失败')
    await expect(client.switchEngine('vulkan')).rejects.toThrow('引擎未安装')
    await expect(client.deleteEngine('cuda134')).rejects.toThrow('不能删除当前引擎')
    await expect(client.downloadEngine('cuda')).rejects.toThrow('下载启动失败')
    await expect(client.resetDowngrade()).rejects.toThrow('重置降级失败')
    await expect(client.setEngineLanguage('zh-CN')).rejects.toThrow('语言保存失败')
    await expect(client.clearEngineLogs()).rejects.toThrow('清空日志失败')
    await expect(client.switchModel('missing-model')).rejects.toThrow('模型不存在')
    await expect(client.saveModelParams('m1', { ctx_size: 4096 })).rejects.toThrow('参数保存失败')
    await expect(client.updateModelStoragePath('D:\\NewModels')).rejects.toMatchObject({
      status: 409,
      code: 'WEMM_MODELS_LOCKED',
      path: '/api/engine/models-dir'
    })
    await expect(client.updateRuntimeParams({ ctx_size: 8192 })).rejects.toThrow('运行时参数保存失败')
    expect(mockUpdateDirSpy).not.toHaveBeenCalled()
    expect(mockUpdateParamsSpy).not.toHaveBeenCalled()
  })
})
