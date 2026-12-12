import { getEngineApiClient, isTauriEnvironment } from '../api/provider'
import {
  normalizeSupportedLanguage,
  SUPPORTED_LANGUAGES,
  type SupportedLanguage
} from './language'

export const ENGINE_LANGUAGE_CHANGED_EVENT = 'engine:language-changed'

const LATIN_EXPAND_LANGS = new Set(['es-ES', 'fr-FR', 'de-DE', 'pt-PT', 'ru-RU'])
const CYRILLIC_LANGS = new Set(['ru-RU'])

/**
 * 将当前语言同步到 HTML 根元素的 lang / dir / data-lang-family 属性，
 * 使 Portal 浮层、全局弹窗与 CSS 逻辑属性在阿拉伯语（ar-EG）下同步生效。
 */
export function applyDocumentLanguageDirection(language: string): void {
  if (typeof document === 'undefined' || !document.documentElement || !language) {
    return
  }
  const normalized = language.trim()
  const matched = SUPPORTED_LANGUAGES.find(item => item.code === normalized)
  const isRtl = matched?.dir === 'rtl' || /^ar(?:[-_]|$)/i.test(normalized)
  const root = document.documentElement
  root.lang = normalized
  root.dir = isRtl ? 'rtl' : 'ltr'
  if (LATIN_EXPAND_LANGS.has(normalized)) {
    root.dataset.langFamily = CYRILLIC_LANGS.has(normalized)
      ? 'latin-expand-cyrillic'
      : 'latin-expand'
  } else if (isRtl) {
    root.dataset.langFamily = 'rtl'
  } else {
    delete root.dataset.langFamily
  }
}

const LANGUAGE_SYNC_DEBOUNCE_MS = 300

let debounceTimer: ReturnType<typeof setTimeout> | null = null
let latestRequestSeq = 0

export interface SyncEngineLanguageOptions {
  /** 是否立即派发（用于应用启动初始化，默认走 300ms debounce） */
  immediate?: boolean
  /** 仅当本次响应属于最新 requestSeq 且后端返回 ok 时触发 */
  onSynced?: (normalizedLanguage: string) => void
}

/**
 * 静默同步前端界面语言到后端引擎（POST /api/engine/language）。
 * - 切换时默认 300ms debounce，避免高频切换触发多次配置落盘；
 * - 使用单调递增 requestSeq 序号门控，丢弃乱序到达的旧响应；
 * - 网络/后端异常仅记录日志，绝不抛出未捕获错误或阻塞 UI。
 */
export function syncEngineLanguage(
  language: SupportedLanguage | string,
  options?: SyncEngineLanguageOptions
): void {
  if (!language || !language.trim()) {
    return
  }

  // 立即更新根文档方向与语言分组属性（不等待后端 300ms debounce）
  applyDocumentLanguageDirection(language)

  if (debounceTimer !== null) {
    clearTimeout(debounceTimer)
    debounceTimer = null
  }

  const seq = ++latestRequestSeq
  const dispatch = () => {
    debounceTimer = null
    void getEngineApiClient()
      .setEngineLanguage(language)
      .then(res => {
        // 丢弃乱序旧响应
        if (seq !== latestRequestSeq) return
        if (res?.ok && res.language) {
          options?.onSynced?.(res.language)
        } else if (res && !res.ok) {
          console.warn('[language-sync] 后端拒绝语言同步:', res.error || res)
        }
      })
      .catch(err => {
        if (seq !== latestRequestSeq) return
        console.warn('[language-sync] 同步后端引擎语言失败（已忽略，不阻塞 UI）:', err)
      })
  }

  if (options?.immediate) {
    dispatch()
  } else {
    debounceTimer = setTimeout(dispatch, LANGUAGE_SYNC_DEBOUNCE_MS)
  }
}

/**
 * 监听后端 Tauri `engine:language-changed` 事件（由 Desktop 侧调用 POST /api/engine/language 触发），
 * 通知前端实时切换界面语言。非 Tauri 环境下为空操作。
 */
export function bindEngineLanguageBridge(
  onLanguageChanged: (lang: SupportedLanguage) => void
): () => void {
  if (!isTauriEnvironment()) return () => {}

  let disposed = false
  let unlisten: (() => void) | null = null

  void (async () => {
    try {
      const { listen } = await import('@tauri-apps/api/event')
      const off = await listen<{ language?: unknown }>(ENGINE_LANGUAGE_CHANGED_EVENT, event => {
        if (disposed) return
        const nextLang = normalizeSupportedLanguage(
          typeof event.payload?.language === 'string' ? event.payload.language : null
        )
        if (nextLang) {
          onLanguageChanged(nextLang)
        }
      })
      if (disposed) {
        off()
        return
      }
      unlisten = off
    } catch (err) {
      console.warn('[language-sync] 绑定 Tauri 语言同步事件失败:', err)
    }
  })()

  return () => {
    disposed = true
    unlisten?.()
    unlisten = null
  }
}
