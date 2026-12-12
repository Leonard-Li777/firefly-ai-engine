import { isTauri, invoke } from '@tauri-apps/api/core'

/**
 * Engine（Tauri WebView 渲染层）DevTools 快捷键监听模块
 *
 * 与 desktop 端 apps/desktop/src/electron/main/window.ts 保持一致：
 * - 生产包（import.meta.env.PROD）：仅 Ctrl + Shift + F12 触发，并拦截单按 F12 / Ctrl + Shift + I 防止 WebView 默认快捷键绕过
 * - 开发态（!import.meta.env.PROD）：单按 F12 触发
 */

export interface DevToolsKeyEventLike {
  key: string
  ctrlKey: boolean
  shiftKey: boolean
  altKey: boolean
  metaKey: boolean
  repeat?: boolean
}

/**
 * 判断键盘事件是否命中 DevTools 切换快捷键
 */
export function isDevToolsShortcut(event: DevToolsKeyEventLike, isProd: boolean): boolean {
  if (event.repeat) return false
  if (event.key !== 'F12') return false
  if (isProd) {
    return event.ctrlKey && event.shiftKey && !event.altKey && !event.metaKey
  }
  return !event.ctrlKey && !event.shiftKey && !event.altKey && !event.metaKey
}

/**
 * 生产包开启 Tauri `devtools` feature 后，WebView 原生会响应单按 F12 / Ctrl+Shift+I；
 * 在生产态主动拦截这些默认组合，确保仅 `Ctrl + Shift + F12` 可呼出 DevTools。
 */
export function isBlockedProdDevToolsShortcut(
  event: DevToolsKeyEventLike,
  isProd: boolean
): boolean {
  if (!isProd || typeof event.key !== 'string') return false
  if (event.key === 'F12') {
    return !isDevToolsShortcut(event, true)
  }
  const keyLower = event.key.toLowerCase()
  return keyLower === 'i' && event.ctrlKey && event.shiftKey && !event.altKey && !event.metaKey
}

const defaultToggleDevTools = async (): Promise<void> => {
  await invoke('toggle_devtools')
}

export interface SetupDevToolsShortcutOptions {
  isProd?: boolean
  isTauriRuntime?: boolean
  onToggle?: () => Promise<void> | void
}

/**
 * 注册全局捕获期 keydown 监听，命中快捷键时切换 Tauri WebView DevTools。
 * 非 Tauri 浏览器环境自动跳过，不劫持浏览器原生 F12。
 */
export function setupDevToolsShortcut(options: SetupDevToolsShortcutOptions = {}): () => void {
  if (typeof window === 'undefined') {
    return () => {}
  }

  const inTauri = options.isTauriRuntime ?? isTauri()
  if (!inTauri) {
    return () => {}
  }

  const isProd = options.isProd ?? Boolean(import.meta.env?.PROD)
  const onToggle = options.onToggle ?? defaultToggleDevTools

  const handleKeyDown = (event: KeyboardEvent) => {
    if (isDevToolsShortcut(event, isProd)) {
      event.preventDefault()
      try {
        Promise.resolve(onToggle()).catch(err => {
          console.warn('[DevTools] 切换开发者工具失败:', err)
        })
      } catch (err) {
        console.warn('[DevTools] 切换开发者工具失败:', err)
      }
      return
    }

    if (isBlockedProdDevToolsShortcut(event, isProd)) {
      event.preventDefault()
    }
  }

  window.addEventListener('keydown', handleKeyDown, true)
  return () => {
    window.removeEventListener('keydown', handleKeyDown, true)
  }
}
