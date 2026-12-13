import { afterEach, describe, expect, it } from 'vitest'
import { parseBackendI18nCode } from '../backend-i18n'
import { resolveEngineErrorView } from '../../stores/engine-store'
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
})
