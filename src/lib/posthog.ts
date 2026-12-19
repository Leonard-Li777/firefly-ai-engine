import posthog from 'posthog-js/dist/module.full.no-external'
// 关键修复：posthog-js@1.364.7 的 module.full.no-external 未注册 __PosthogExtensions__.initSessionRecording
// 且禁用了 loadExternalDependency，会导致 Session Recording 静默不启动（0 条 /s/ 上报）。
// 静态副作用导入 posthog-recorder 可将 initSessionRecording 与 rrweb v2 内联进离线包，免外链加载。
import 'posthog-js/dist/posthog-recorder'

/**
 * Engine（Tauri WebView 渲染层）PostHog 行为分析模块
 *
 * 对齐 desktop 端 apps/desktop/src/renderer/lib/posthog.ts 的行为：
 * autocapture、异常捕获、离线自动暂停捕获、身份识别与全局属性注入。
 * 差异点：
 * 1. Engine 无 Electron isPackaged 标志与 tier 遥测门控，改用 import.meta.env.PROD 判定生产构建；
 *    非生产（开发）环境默认禁止初始化与上报，仅在显式设置 VITE_ENABLE_POSTHOG=true 或 ENABLE_POSTHOG=true 时放行；
 * 2. Engine 无机器 ID 后端命令，使用 localStorage 持久化的设备 UUID 作为 distinctId；
 * 3. 会话录屏在允许上报的环境下全量开启（disable_session_recording: false, sampleRate: 1），行为与 desktop 端对齐；
 * 4. 全局属性注入 来源应用='ai-engine'，与 desktop 同项目数据区分来源。
 */

const POSTHOG_KEY = typeof VITE_POSTHOG_KEY !== 'undefined' ? VITE_POSTHOG_KEY : ''
const POSTHOG_HOST =
  typeof VITE_POSTHOG_HOST !== 'undefined' ? VITE_POSTHOG_HOST : 'https://aifolder-analysis.iocn.cn'
const ENABLE_POSTHOG =
  typeof VITE_ENABLE_POSTHOG !== 'undefined' ? VITE_ENABLE_POSTHOG === 'true' : false
const IS_PROD = Boolean(import.meta.env?.PROD)

/** 运行环境标识，与 desktop 事件属性口径一致 */
const RUNTIME_ENV = IS_PROD ? '生产环境' : '开发环境'

/** 设备唯一标识存储 key（localStorage 由 WebView2 数据目录持久化，卸载重装后重置） */
const DEVICE_ID_KEY = 'firefly_engine_device_id'

/**
 * 生成并持久化设备 UUID，作为 PostHog distinctId（跨会话稳定）
 */
const getDeviceId = (): string => {
  try {
    let id = window.localStorage.getItem(DEVICE_ID_KEY)
    if (!id) {
      id = typeof crypto !== 'undefined' && crypto.randomUUID
        ? crypto.randomUUID()
        : `dev-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`
      window.localStorage.setItem(DEVICE_ID_KEY, id)
    }
    return id
  } catch {
    // localStorage 不可用时退化为会话内临时 ID
    return `dev-session-${Date.now()}`
  }
}

/**
 * 暂停状态持久化（与 desktop 同机制）
 *
 * opt_out_capturing() 的暂停状态仅存在于 posthog 内部持久化中，
 * 这里额外记录暂停是否由"离线探测"触发，服务器恢复后据此自动 opt-in。
 */
const PAUSE_STORAGE_KEY = 'posthog_capture_paused'

const loadPausedState = (): boolean => {
  if (typeof window === 'undefined') return false
  try {
    return window.localStorage.getItem(PAUSE_STORAGE_KEY) === '1'
  } catch {
    return false
  }
}

const savePausedState = (paused: boolean) => {
  if (typeof window === 'undefined') return
  try {
    if (paused) {
      window.localStorage.setItem(PAUSE_STORAGE_KEY, '1')
    } else {
      window.localStorage.removeItem(PAUSE_STORAGE_KEY)
    }
  } catch {
    // localStorage 不可用（如隐私模式）时忽略
  }
}

let isCapturingPaused = loadPausedState()
let isPostHogInitialized = false
let checkInterval: ReturnType<typeof setInterval> | null = null

const checkServerReachability = async (): Promise<boolean> => {
  if (typeof window === 'undefined' || !window.navigator.onLine) {
    return false
  }
  try {
    const controller = new AbortController()
    const id = setTimeout(() => controller.abort(), 3000)

    // 探测接口是否可连通 (HEAD /)
    await fetch(POSTHOG_HOST, {
      method: 'HEAD',
      mode: 'no-cors',
      signal: controller.signal
    })
    clearTimeout(id)
    return true
  } catch {
    return false
  }
}

/**
 * 初始化 PostHog
 *
 * 未配置 KEY 或非生产环境且未显式开启 ENABLE_POSTHOG 时直接跳过，避免本地开发污染生产分析数据。
 */
export const initPostHog = async () => {
  if (!POSTHOG_KEY || (!IS_PROD && !ENABLE_POSTHOG)) {
    if (!POSTHOG_KEY) {
      console.warn('PostHog API Key 未配置（.env VITE_POSTHOG_KEY），行为分析已跳过')
    } else {
      console.log(
        'PostHog 已配置但未开启（开发环境默认关闭），设置 ENABLE_POSTHOG=true 或 VITE_ENABLE_POSTHOG=true 可手动开启'
      )
    }
    return
  }

  posthog.init(POSTHOG_KEY, {
    api_host: POSTHOG_HOST,
    // 开发环境下开启调试模式，可以在控制台看到事件发送情况
    debug: !IS_PROD,
    // 捕获所有点击、表单提交等行为
    autocapture: true,
    // 显式开启会话录屏（本地与生产统一全量录制，行为与 desktop 端对齐）
    disable_session_recording: false,
    // 引擎工具支持诊断控制台日志录制
    enable_recording_console_log: true,
    // 网络请求防抖与批处理配置
    request_queue_config: {
      flush_interval_ms: 3000
    },
    // 客户端速率限制，留出余量保证平稳上报
    rate_limiting: {
      events_per_second: 10,
      events_burst_limit: 50
    },
    // 会话录制参数与 desktop 端保持一致（100% 全量采样 + 敏感类名脱敏）
    session_recording: {
      sampleRate: 1,
      captureCanvas: { recordCanvas: false },
      maskAllInputs: false,
      maskInputOptions: {
        password: true
      },
      // 完全屏蔽带有这些类名的元素（录制中显示为黑色色块）
      blockClass: 'ph-no-capture',
      // 对带有这些类名的元素文本打码（录制中显示为 ***）
      maskTextClass: 'ph-mask'
    },
    // 禁用性能指标遥测（降低客户端开销）
    capture_performance: false,
    // 开启异常捕获
    capture_exceptions: true,
    // 自动捕获页面浏览
    capture_pageview: 'history_change',
    // 持久化标识
    persistence: 'localStorage+cookie'
  })

  isPostHogInitialized = true

  // 注册全局属性，确保每个事件都带上环境与来源标识
  posthog.register({
    运行环境: RUNTIME_ENV,
    来源应用: 'ai-engine'
  })

  // 动态监控服务器连通性，离线时暂停捕获以免产生大量网络报错
  const checkConnection = async () => {
    const isReachable = await checkServerReachability()
    if (!isReachable) {
      if (!isCapturingPaused) {
        console.warn('PostHog: 检测到分析服务器离线，已暂停事件捕获以避免请求报错')
        posthog.opt_out_capturing()
        isCapturingPaused = true
        savePausedState(true)
      }
    } else if (isCapturingPaused) {
      console.log('PostHog: 检测到分析服务器已恢复，重新开启事件捕获')
      posthog.opt_in_capturing()
      isCapturingPaused = false
      savePausedState(false)
    }
  }

  if (typeof window !== 'undefined') {
    window.addEventListener('online', checkConnection)
    window.addEventListener('offline', checkConnection)
    if (checkInterval) clearInterval(checkInterval)
    checkInterval = setInterval(checkConnection, 30000)
    // 立即启动连通性判定
    checkConnection()
  }

  // 身份识别：设备 UUID 作为 distinctId，区分个人属性便于跨事件聚合
  try {
    const deviceId = getDeviceId()
    posthog.identify(deviceId)
    posthog.setPersonProperties({
      device_id: deviceId,
      app_version: typeof __APP_VERSION__ !== 'undefined' ? __APP_VERSION__ : 'unknown',
      platform: window.navigator.platform,
      last_environment: RUNTIME_ENV,
      session_recording_enabled: true,
      app: 'firefly-ai-engine'
    })
  } catch (error) {
    console.error('无法获取设备 ID 进行 PostHog 身份识别:', error)
  }

  return posthog
}

/**
 * 捕获自定义事件
 * @param eventName 事件名称
 * @param properties 额外属性
 */
export const captureEvent = (eventName: string, properties?: Record<string, unknown>) => {
  // 确保注入环境信息
  const finalProps = {
    运行环境: RUNTIME_ENV,
    ...properties
  }

  try {
    if (isPostHogInitialized && posthog && typeof posthog.capture === 'function') {
      posthog.capture(eventName, finalProps)
    } else if (!IS_PROD) {
      console.log(`[PostHog Skip] 事件: ${eventName}`, finalProps)
    }
  } catch (e) {
    if (!IS_PROD) console.warn(`PostHog 事件捕获失败 [${eventName}]:`, e)
  }
}

/**
 * 捕获异常
 * @param error 错误对象
 * @param properties 额外属性
 */
export const captureException = (error: Error, properties?: Record<string, unknown>) => {
  const finalProps = {
    运行环境: RUNTIME_ENV,
    ...properties
  }

  try {
    if (isPostHogInitialized && posthog && typeof posthog.captureException === 'function') {
      posthog.captureException(error, finalProps)
    } else if (!IS_PROD) {
      console.log(`[PostHog Skip] 异常:`, error, finalProps)
    }
  } catch (e) {
    if (!IS_PROD) console.warn('PostHog 异常捕获失败:', e)
  }
}

export default posthog
