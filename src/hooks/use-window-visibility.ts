import { useSyncExternalStore } from 'react'

export const WINDOW_VISIBILITY_EVENT = 'engine:window-visibility'
export const WINDOW_HIDDEN_CLASS = 'window-hidden'

type Listener = () => void

let documentVisible = typeof document !== 'undefined' ? document.visibilityState !== 'hidden' : true
let tauriWindowVisible = true
let currentVisible = documentVisible && tauriWindowVisible
let initialized = false
let hasReceivedTauriEvent = false
let tauriVisibilitySyncSeq = 0
let tauriUnlisten: (() => void) | null = null
let domListenerAttached = false
let focusListenerAttached = false

const listeners = new Set<Listener>()

function hasTauriInternals(): boolean {
  return (
    typeof window !== 'undefined' &&
    Boolean((window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__)
  )
}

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

function queryTauriWindowVisibility(isInitialSnapshot: boolean): void {
  if (!hasTauriInternals()) return
  const reqSeq = ++tauriVisibilitySyncSeq
  void import('@tauri-apps/api/core')
    .then(({ invoke }) => invoke<boolean>('is_main_window_visible'))
    .then(visible => {
      // 若在初始 invoke 返回前已收到实时事件，以实时事件为准；若期间有更新的事件或校准请求，放弃旧快照
      if (!initialized || reqSeq !== tauriVisibilitySyncSeq) return
      if (isInitialSnapshot && hasReceivedTauriEvent) return
      if (typeof visible === 'boolean') {
        tauriWindowVisible = visible
        recomputeAndNotify()
      }
    })
    .catch(() => {})
}

function handleDocumentVisibilityChange(): void {
  documentVisible = typeof document !== 'undefined' ? document.visibilityState !== 'hidden' : true
  recomputeAndNotify()
  // 切回 visible 时重新校准 Tauri 窗口可见态，闭合首帧 Finished -> show() 事件竞态
  if (documentVisible) {
    queryTauriWindowVisibility(false)
  }
}

function handleWindowFocus(): void {
  // 窗口获得焦点时重新校准 Tauri 窗口可见态，防止 window-hidden 永久卡死
  queryTauriWindowVisibility(false)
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

  if (typeof window !== 'undefined' && !focusListenerAttached) {
    window.addEventListener('focus', handleWindowFocus)
    focusListenerAttached = true
  }

  if (hasTauriInternals()) {
    // 严格保持“先 listen 后 invoke”顺序
    void import('@tauri-apps/api/event')
      .then(({ listen }) =>
        listen<boolean>(WINDOW_VISIBILITY_EVENT, event => {
          if (typeof event?.payload === 'boolean') {
            hasReceivedTauriEvent = true
            tauriVisibilitySyncSeq += 1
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

    queryTauriWindowVisibility(true)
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
  if (focusListenerAttached && typeof window !== 'undefined') {
    window.removeEventListener('focus', handleWindowFocus)
    focusListenerAttached = false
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
  tauriVisibilitySyncSeq = 0
  if (typeof document !== 'undefined' && document.documentElement) {
    document.documentElement.classList.remove(WINDOW_HIDDEN_CLASS)
  }
}
