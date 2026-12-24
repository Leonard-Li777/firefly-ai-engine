import { afterEach, describe, expect, it, vi } from 'vitest'
import { formatBackendMessage, parseBackendI18nCode } from '../backend-i18n'
import { resolveEngineErrorView, useEngineStore } from '../../stores/engine-store'
import { useModelDownloadStore } from '../../stores/model-download-store'
import { HttpEngineApiClient } from '../../api/client'
import { setEngineApiClient } from '../../api/provider'
import { i18nScope } from '../../languages'

describe('engine error boundary & i18n single exit', () => {
  afterEach(async () => {
    await i18nScope.change('zh-CN')
  })

  it('parseBackendI18nCode extracts controlled codes and ignores plain/empty strings', () => {
    expect(parseBackendI18nCode('[I18N:GUARD_MISSING_DLL]')).toBe('GUARD_MISSING_DLL')
    expect(parseBackendI18nCode('[I18N:MODEL_PATH_NOT_EXISTS|path=D:\\models\\a.gguf]')).toBe(
      'MODEL_PATH_NOT_EXISTS'
    )
    expect(parseBackendI18nCode('plain text error')).toBeNull()
    expect(parseBackendI18nCode('')).toBeNull()
    expect(parseBackendI18nCode(null)).toBeNull()
    expect(parseBackendI18nCode(undefined)).toBeNull()
  })

  it('returns all-null view when rawError is null even if engine/model missing', () => {
    const view = resolveEngineErrorView({
      rawError: null,
      isEngineDownloading: false,
      hasInstalledEngine: false,
      isModelDownloading: false,
      hasDownloadedModel: false
    })
    expect(view).toEqual({
      rawError: null,
      displayError: null,
      errorCode: null,
      category: null
    })

    const wsView = resolveEngineErrorView({
      rawError: '   \t\n ',
      isEngineDownloading: true,
      hasInstalledEngine: false
    })
    expect(wsView).toEqual({
      rawError: null,
      displayError: null,
      errorCode: null,
      category: null
    })
  })

  it('does not mask unrelated uncoded errors as engine_downloading when an engine is installed unless preflightReason is downloading', () => {
    const genericView = resolveEngineErrorView({
      rawError: 'network timeout',
      isEngineDownloading: true,
      hasInstalledEngine: true,
      isModelDownloading: false,
      hasDownloadedModel: true
    })
    expect(genericView.category).toBe('generic')
    expect(genericView.displayError).toBe('network timeout')

    const preflightView = resolveEngineErrorView({
      rawError: 'engine downloading',
      isEngineDownloading: true,
      hasInstalledEngine: true,
      preflightReason: 'downloading'
    })
    expect(preflightView.category).toBe('engine_downloading')
  })

  it('translates GUARD_MISSING_DLL without leaking [I18N: prefix and forces generic category', () => {
    const view = resolveEngineErrorView({
      rawError: '[I18N:GUARD_MISSING_DLL]',
      isEngineDownloading: true,
      hasInstalledEngine: false,
      isModelDownloading: true,
      hasDownloadedModel: false
    })
    expect(view.rawError).toBe('[I18N:GUARD_MISSING_DLL]')
    expect(view.errorCode).toBe('GUARD_MISSING_DLL')
    expect(view.category).toBe('generic')
    expect(view.displayError).toBeTruthy()
    expect(view.displayError).not.toContain('[I18N:')
  })

  it('keeps MODEL_NO_GGUF_IN_DIR classified as model_missing even while engine is downloading', () => {
    const view = resolveEngineErrorView({
      rawError: '[I18N:MODEL_NO_GGUF_IN_DIR]',
      isEngineDownloading: true,
      hasInstalledEngine: true,
      isModelDownloading: false,
      hasDownloadedModel: false
    })
    expect(view.errorCode).toBe('MODEL_NO_GGUF_IN_DIR')
    expect(view.category).toBe('model_missing')
    expect(view.displayError).toBeTruthy()
    expect(view.displayError).not.toContain('[I18N:')
  })

  it('classifies ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE as generic when an engine is already installed', () => {
    const installedView = resolveEngineErrorView({
      rawError: '[I18N:ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE]',
      isEngineDownloading: false,
      hasInstalledEngine: true,
      isModelDownloading: false,
      hasDownloadedModel: true
    })
    expect(installedView.errorCode).toBe('ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE')
    expect(installedView.category).toBe('generic')
    expect(installedView.displayError).toBeTruthy()
    expect(installedView.displayError).not.toContain('[I18N:')

    const missingView = resolveEngineErrorView({
      rawError: '[I18N:ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE]',
      isEngineDownloading: false,
      hasInstalledEngine: false,
      isModelDownloading: false,
      hasDownloadedModel: true
    })
    expect(missingView.errorCode).toBe('ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE')
    expect(missingView.category).toBe('engine_missing')
  })

  it('preserves storeError display regardless of rawStatus and re-translates on locale switch', async () => {
    // 模拟 Footer 在 rawStatus !== 'error' 但 storeError 有原始受控码时的展示行为
    const storeError = '[I18N:GUARD_MISSING_DLL]'

    await i18nScope.change('zh-CN')
    const zhView = resolveEngineErrorView({ rawError: storeError })
    expect(zhView.displayError).toBeTruthy()
    expect(zhView.displayError).not.toContain('[I18N:')

    await i18nScope.change('en-US')
    const enView = resolveEngineErrorView({ rawError: storeError })
    expect(enView.displayError).toBeTruthy()
    expect(enView.displayError).not.toContain('[I18N:')
    expect(enView.displayError).not.toBe(zhView.displayError)
  })

  it('translates download failures into bidirectional source-switch guidance without raw stderr', () => {
    const hf502 = formatBackendMessage('[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE|source=huggingface|status=502]')
    expect(hf502).toContain('502')
    expect(hf502).toContain('ModelScope (中国高速)')
    expect(hf502).not.toContain('[I18N:')
    expect(hf502).not.toContain('get_repo_commit')

    const ms502 = formatBackendMessage('[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE|source=modelscope|status=502]')
    expect(ms502).toContain('502')
    expect(ms502).toContain('HuggingFace (国际官方)')
    expect(ms502).not.toContain('[I18N:')

    const hfAbnormal = formatBackendMessage(
      '[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|source=huggingface|detail=exit=Some(1); get_repo_commit failed]'
    )
    expect(hfAbnormal).toContain('ModelScope (中国高速)')
    expect(hfAbnormal).not.toContain('exit=Some(1)')
    expect(hfAbnormal).not.toContain('get_repo_commit')

    const msReported = formatBackendMessage('[I18N:DOWNLOAD_REPORTED_FAILURE|source=modelscope]')
    expect(msReported).toContain('HuggingFace (国际官方)')
    expect(msReported).not.toContain('[I18N:')

    const withoutSource = formatBackendMessage('[I18N:DOWNLOAD_UPSTREAM_UNAVAILABLE]')
    expect(withoutSource).not.toContain('502')
    expect(withoutSource).not.toContain('[I18N:')

    const unknownSource = formatBackendMessage(
      '[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|source=unknown|detail=exit=Some(1)]'
    )
    expect(unknownSource).not.toContain('unknown')
    expect(unknownSource).not.toContain('ModelScope')
    expect(unknownSource).not.toContain('HuggingFace')
    expect(unknownSource).not.toContain('exit=Some(1)')
    expect(unknownSource).not.toContain('[I18N:')
  })

  it('startModelDownload formats [I18N:...] error in onProgress callback without leaking raw stderr', async () => {
    const client = new HttpEngineApiClient('http://127.0.0.1:38400')
    const ensureReadySpy = vi.spyOn(client, 'ensureReady').mockResolvedValue(undefined)
    const requestJsonSpy = vi
      .spyOn(client as any, 'requestJson')
      .mockImplementation(async (...args: unknown[]) => {
        const endpoint = String(args[0])
        if (endpoint === '/api/models/download/start') {
          return { taskId: 'task-dl-1' }
        }
        if (endpoint === '/api/models/download/status/task-dl-1') {
          return {
            status: 'error',
            percent: 0,
            error: '[I18N:DOWNLOAD_PROCESS_ABNORMAL_EXIT|source=huggingface|detail=exit=Some(1); get_repo_commit failed]'
          }
        }
        throw new Error(`Unexpected endpoint: ${endpoint}`)
      })
    const progressEvents: any[] = []
    try {
      await expect(
        client.startModelDownload(
          'saidutta69/LFM3-VL-2B-heretic:Q4_K_M',
          { source: 'huggingface' },
          (ev: any) => progressEvents.push(ev)
        )
      ).rejects.toThrow('ModelScope (中国高速)')
      expect(progressEvents.length).toBeGreaterThan(0)
      const errEvent = progressEvents.find(ev => ev.status === 'error')
      expect(errEvent?.error).toContain('ModelScope (中国高速)')
      expect(errEvent?.error).not.toContain('[I18N:')
      expect(errEvent?.error).not.toContain('exit=Some(1)')
      expect(errEvent?.error).not.toContain('get_repo_commit')
    } finally {
      ensureReadySpy.mockRestore()
      requestJsonSpy.mockRestore()
    }
  })

  it('useModelDownloadStore notifies onDownloadError exactly once when onProgress emits error before reject', async () => {
    const fakeClient = new HttpEngineApiClient('http://127.0.0.1:38400')
    const startSpy = vi
      .spyOn(fakeClient, 'startModelDownload')
      .mockImplementation(async (_modelId, _opts, onProgress) => {
        const msg = '模型下载失败，建议切换至「ModelScope (中国高速)」重试。'
        onProgress?.({
          taskId: 't-1',
          modelId: 'm-1',
          percent: 0,
          receivedBytes: 0,
          totalBytes: 0,
          speedBps: 0,
          status: 'error',
          error: msg
        })
        onProgress?.({
          taskId: 't-1',
          modelId: 'm-1',
          percent: 0,
          receivedBytes: 0,
          totalBytes: 0,
          speedBps: 0,
          status: 'error',
          error: msg
        })
        throw new Error(msg)
      })
    setEngineApiClient(fakeClient)
    const onDownloadError = vi.fn()
    try {
      await useModelDownloadStore.getState().startDownload('m-1', {
        source: 'huggingface',
        onDownloadError
      })
      expect(onDownloadError).toHaveBeenCalledTimes(1)
    } finally {
      startSpy.mockRestore()
      setEngineApiClient(null)
    }
  })

  it('startEngine preflight intercepts when only embedding model is downloaded and no language model exists', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
    const prevState = useEngineStore.getState()
    useEngineStore.setState({
      models: [
        {
          id: 'wemm/embedding',
          name: 'WeMM Embedding',
          source: 'modelscope',
          isEmbedding: true,
          isDownloaded: true
        } as any,
        {
          id: 'saidutta69/LFM3-VL-2B-heretic:Q4_K_M',
          name: 'LFM3-VL 2B Heretic',
          source: 'huggingface',
          isEmbedding: false,
          isDownloaded: false
        } as any
      ],
      error: null,
      ensureRegionDetected: vi.fn().mockResolvedValue(null),
      checkEngineReadyForStart: vi.fn().mockResolvedValue({ ready: true })
    })
    try {
      const ok = await useEngineStore.getState().startEngine()
      expect(ok).toBe(false)
      expect(useEngineStore.getState().error).toBe('[I18N:MODEL_NO_GGUF_IN_DIR]')
      expect(errorSpy).not.toHaveBeenCalled()
      expect(warnSpy).toHaveBeenCalled()
    } finally {
      useEngineStore.setState(prevState)
      warnSpy.mockRestore()
      errorSpy.mockRestore()
    }
  })
})
