import { useSyncExternalStore } from 'react'

export const WINDOW_VISIBILITY_EVENT = 'engine:window-visibility'
export const WINDOW_HIDDEN_CLASS = 'window-hidden'

type Listener = () => void

let documentVisible = typeof document !== 'undefined' ? document.visibilityState !== 'hidden' : true
let tauriWindowVisible = true
let currentVisible = documentVisible && tauriWindowVisible
let initialized = false
let hasReceivedTauriEvent = false
let tauriUnlisten: (() => void) | null = null
let domListenerAttached = false

const listeners = new Set<Listener>()

function syncDomHiddenClass(visible: boolean): void {
  if (typeof document === 'undefined' || !document.documentElement) return
  document.documentElement.classList.toggle(WINDOW_HIDDEN_CLASS, !visible)
}

function recomputeAndNotify(): void {
  const next = documentVisible && tauriWindowVisible
  syncDomHiddenClass(next)
  if (next === currentVisible) return
  currentVisible = next
  for (const listener of listeners) {
    listener()
  }
}

function handleDocumentVisibilityChange(): void {
  documentVisible = typeof document !== 'undefined' ? document.visibilityState !== 'hidden' : true
  recomputeAndNotify()
}

function initWindowVisibilityBridge(): void {
  if (initialized) return
  initialized = true

  documentVisible = typeof document !== 'undefined' ? document.visibilityState !== 'hidden' : true
  currentVisible = documentVisible && tauriWindowVisible
  syncDomHiddenClass(currentVisible)

  if (typeof document !== 'undefined' && !domListenerAttached) {
    document.addEventListener('visibilitychange', handleDocumentVisibilityChange)
    domListenerAttached = true
  }

  if (typeof window !== 'undefined' && (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__) {
    void import('@tauri-apps/api/event')
      .then(({ listen }) =>
        listen<boolean>(WINDOW_VISIBILITY_EVENT, event => {
          if (typeof event?.payload === 'boolean') {
            hasReceivedTauriEvent = true
            tauriWindowVisible = event.payload
            recomputeAndNotify()
          }
        })
      )
      .then(unlisten => {
        if (!initialized) {
          unlisten()
          return
        }
        tauriUnlisten = unlisten
      })
      .catch(() => {})

    void import('@tauri-apps/api/core')
      .then(({ invoke }) => invoke<boolean>('is_main_window_visible'))
      .then(visible => {
        // 若在初始 invoke 返回前已收到实时事件，以实时事件为准，避免旧快照覆盖新状态
        if (!initialized || hasReceivedTauriEvent) return
        if (typeof visible === 'boolean') {
          tauriWindowVisible = visible
          recomputeAndNotify()
        }
      })
      .catch(() => {})
  }
}

function subscribe(listener: Listener): () => void {
  initWindowVisibilityBridge()
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function getSnapshot(): boolean {
  initWindowVisibilityBridge()
  return currentVisible
}

function getServerSnapshot(): boolean {
  return true
}

/**
 * 追踪主窗口是否对用户可见（综合浏览器 Page Visibility 与 Tauri 托盘显隐事件），
 * 并在 `<html>` 上自动维护 `window-hidden` 类以暂停后台 CSS 动画。
 */
export function useWindowVisibility(): boolean {
  return useSyncExternalStore(subscribe, getSnapshot, getServerSnapshot)
}

/** 仅用于单元测试重置模块级单例状态 */
export function __resetWindowVisibilityForTest(): void {
  if (domListenerAttached && typeof document !== 'undefined') {
    document.removeEventListener('visibilitychange', handleDocumentVisibilityChange)
    domListenerAttached = false
  }
  if (tauriUnlisten) {
    tauriUnlisten()
    tauriUnlisten = null
  }
  listeners.clear()
  documentVisible = typeof document !== 'undefined' ? document.visibilityState !== 'hidden' : true
  tauriWindowVisible = true
  currentVisible = documentVisible && tauriWindowVisible
  initialized = false
  hasReceivedTauriEvent = false
  if (typeof document !== 'undefined' && document.documentElement) {
    document.documentElement.classList.remove(WINDOW_HIDDEN_CLASS)
  }
}
