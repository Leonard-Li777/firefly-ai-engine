// @vitest-environment jsdom
import { beforeEach, describe, expect, it } from 'vitest'
import { applyDocumentLanguageDirection } from '../language-sync'
import { transformCssToLogical } from '../../../scripts/vite-plugin-css-logical-rtl.mjs'

describe('firefly-ai-engine 阿拉伯语 RTL 根文档方向与逻辑 CSS 转换', () => {
  beforeEach(() => {
    document.documentElement.removeAttribute('dir')
    document.documentElement.removeAttribute('lang')
    delete document.documentElement.dataset.langFamily
  })

  it('将 ar-EG 同步到 html[lang][dir=rtl][data-lang-family=rtl]，切换回 LTR 时还原', () => {
    applyDocumentLanguageDirection('ar-EG')
    expect(document.documentElement.lang).toBe('ar-EG')
    expect(document.documentElement.dir).toBe('rtl')
    expect(document.documentElement.dataset.langFamily).toBe('rtl')

    applyDocumentLanguageDirection('en-US')
    expect(document.documentElement.lang).toBe('en-US')
    expect(document.documentElement.dir).toBe('ltr')
    expect(document.documentElement.dataset.langFamily).toBeUndefined()

    applyDocumentLanguageDirection('ru-RU')
    expect(document.documentElement.dir).toBe('ltr')
    expect(document.documentElement.dataset.langFamily).toBe('latin-expand-cyrillic')
  })

  it('独立子模块副本的逻辑 CSS 转换保持居中与动画豁免', () => {
    const css =
      '@keyframes drawer{from{left:0}}.ml-2{margin-left:8px}.left-1\\/2{left:50%}.text-left{text-align:left}'
    const out = transformCssToLogical(css)
    expect(out).toContain('@keyframes drawer{from{left:0}}')
    expect(out).toContain('.ml-2{margin-inline-start:8px}')
    expect(out).toContain('.left-1\\/2{left:50%}')
    expect(out).toContain('.text-left{text-align:start}')
  })
})
