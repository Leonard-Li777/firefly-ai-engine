import React, { Suspense, useEffect, useMemo, useRef, useState } from 'react'
import {
  Moon,
  Sun,
  Boxes,
  Sliders,
  LayoutDashboard,
  AlertTriangle,
  Terminal,
  Bot,
  ExternalLink
} from 'lucide-react'
import { Badge } from './components/ui/badge'
import { Switch } from './components/ui/switch'
import { Tabs, TabsList, TabsTrigger } from './components/ui/tabs'
import { DashboardView } from './components/dashboard/dashboard-view'
import { hasCompletedModelGuideDownload } from './components/model/model-bubble-guide'
import { LanguageSelector } from './components/common/language-selector'
import { Footer } from './components/common/Footer'
import { ToastContainer } from './components/common/Toast'
import {
  bindEngineUiIntentBridge,
  ENGINE_UI_INTENT_EVENT,
  EngineUiIntent,
  EngineUiSource,
  parseUiPanel
} from './lib/engine-ui-intent'
import { useEngineStore } from './stores/engine-store'
import { useModelDownloadStore } from './stores/model-download-store'
import { i18nScope, t } from './languages'
import { normalizeSupportedLanguage } from './lib/language'
import { bindEngineLanguageBridge, syncEngineLanguage } from './lib/language-sync'
import { getEngineApiClient, isMockMode } from './api/provider'
import { useWindowVisibility } from './hooks/use-window-visibility'

// 非首屏 Tab 与子面板按需懒加载，削减主 chunk 体积并加快首帧解析
const ModelListPanel = React.lazy(() =>
  import('./components/model/model-list-panel').then(m => ({ default: m.ModelListPanel }))
)
const CustomModelAddCard = React.lazy(() =>
  import('./components/model/custom-model-add-card').then(m => ({ default: m.CustomModelAddCard }))
)
const ModelStorageConfig = React.lazy(() =>
  import('./components/storage/model-storage-config').then(m => ({ default: m.ModelStorageConfig }))
)
const HardwareCard = React.lazy(() =>
  import('./components/hardware/hardware-card').then(m => ({ default: m.HardwareCard }))
)
const EngineTable = React.lazy(() =>
  import('./components/engine/engine-table').then(m => ({ default: m.EngineTable }))
)
const ThinkingModeCard = React.lazy(() =>
  import('./components/engine/thinking-mode-card').then(m => ({ default: m.ThinkingModeCard }))
)
const LocalChatView = React.lazy(() =>
  import('./components/chat/local-chat-view').then(m => ({ default: m.LocalChatView }))
)
const EngineLogsView = React.lazy(() =>
  import('./components/logs/engine-logs-view').then(m => ({ default: m.EngineLogsView }))
)
const ThirdPartyApiView = React.lazy(() =>
  import('./components/api/third-party-api-view').then(m => ({ default: m.ThirdPartyApiView }))
)
const ErrorAnalysisSidebar = React.lazy(() =>
  import('./components/errors/error-analysis-sidebar').then(m => ({ default: m.ErrorAnalysisSidebar }))
)

/** 非首屏 Tab 懒加载骨架占位（纯视觉骨架，无未翻译硬编码文案） */
const TabLoadingFallback: React.FC = () => (
  <div
    data-testid="tab-suspense-fallback"
    aria-busy="true"
    className="max-w-6xl mx-auto py-12 flex flex-col items-center justify-center gap-3 text-muted-foreground"
  >
    <div className="h-5 w-5 rounded-full border-2 border-primary/40 border-t-primary animate-spin" />
    <div className="h-2.5 w-32 rounded-full bg-muted/80 animate-pulse" />
  </div>
)

interface TabErrorBoundaryState {
  hasError: boolean
}

/** 非首屏 Tab 懒加载错误边界：捕获 chunk 加载异常并提供原地重试，不影响顶部栏与 Footer */
class TabErrorBoundary extends React.Component<
  { children: React.ReactNode },
  TabErrorBoundaryState
> {
  constructor(props: { children: React.ReactNode }) {
    super(props)
    this.state = { hasError: false }
  }

  static getDerivedStateFromError(): TabErrorBoundaryState {
    return { hasError: true }
  }

  componentDidCatch(error: Error): void {
    console.warn('[App] 非首屏 Tab 加载失败:', error)
  }

  render() {
    if (this.state.hasError) {
      return (
        <div
          role="alert"
          data-testid="tab-error-boundary"
          className="max-w-6xl mx-auto py-12 flex flex-col items-center justify-center gap-3 text-sm text-muted-foreground"
        >
          <p className="font-medium text-foreground">{t('错误')}</p>
          <button
            type="button"
            className="px-3 py-1.5 rounded-lg text-xs font-semibold bg-primary text-primary-foreground hover:bg-primary/90 transition-colors"
            onClick={() => this.setState({ hasError: false })}
          >
            {t('重试')}
          </button>
        </div>
      )
    }
    return this.props.children
  }
}

export const App: React.FC = () => {
  // 根级挂载窗口可见性桥接，确保托盘隐藏/静默启动时始终同步 html.window-hidden 暂停 CSS 动画
  useWindowVisibility()

  // 追踪当前界面语言以驱动根组件（含 RTL/LTR 方向）在后端/宿主切换语言时立即重渲染
  const [activeLang, setActiveLang] = useState<string>(i18nScope.activeLanguage)
  // 单调递增语言切换序号：防止启动期与实时推送并发切换时旧 Promise 乱序覆盖新语种
  const langSyncSeqRef = useRef(0)
  // 阿拉伯语为 RTL 书写方向，其余语言均为 LTR
  const dir: 'ltr' | 'rtl' = activeLang === 'ar-EG' ? 'rtl' : 'ltr'

  // 同步文档根节点 dir/lang，确保挂载在 document.body 下的 Portal/Modal/Tooltip 同步翻转方向（#243）
  useEffect(() => {
    document.documentElement.dir = dir
    document.documentElement.lang = activeLang
  }, [dir, activeLang])
  const activeDownloadsCount = useModelDownloadStore(s => s.activeDownloadsCount)
  // 细粒度订阅：App 是整棵组件树的根，若整取 store，引擎状态轮询（每 2.5s 一次）会让
  // 整个应用树无条件重渲染一次，正在进行的交互（如参数抽屉里的勾选、滑块拖拽）会排队等待，
  // 表现为「点击反应慢」。这里只订阅用到的原始值，引用恒定则根组件不重渲染。
  const storeError = useEngineStore(s => s.error)
  const fetchEngineStatus = useEngineStore(s => s.fetchEngineStatus)
  const fetchEngineList = useEngineStore(s => s.fetchEngineList)
  const fetchModels = useEngineStore(s => s.fetchModels)
  const startEngine = useEngineStore(s => s.startEngine)
  const setTabNavigator = useEngineStore(s => s.setTabNavigator)

  // 注册全局 Tab 导航器，使所有启动按钮在引擎尚未下载完成时可统一跳转到「引擎与硬件」页
  useEffect(() => {
    setTabNavigator(setActiveMainTab)
    return () => setTabNavigator(null)
  }, [setTabNavigator])
  const engineStatusValue = useEngineStore(s => s.engineStatus?.status)
  const enginePort = useEngineStore(s => s.engineStatus?.port)
  const engineStatusLastError = useEngineStore(s => s.engineStatus?.last_error ?? null)

  // 侧边栏展示用原始错误（引擎 last_error 优先，其次 store 错误）
  const rawError = useMemo(
    () => engineStatusLastError || storeError || null,
    [engineStatusLastError, storeError]
  )

  // 引擎侧记录的新错误（不含前端操作产生的 storeError）——用于自动展开错误面板
  const engineLastError = engineStatusLastError

  // 顶层分层 Tab：
  // 1: 'dashboard' (概览仪表板)
  // 2: 'models' (模型库与存储管理)
  // 3: 'engine' (计算引擎与硬件环境)
  // 4: 'chat' (与本地AI私密聊天)
  // 5: 'logs' (运行日志)
  // 6: 'api' (第三方应用对接与 API 地址，置于最后)
  const [activeMainTab, setActiveMainTab] = useState<string>('dashboard')
  // 错误分析侧边栏（Footer 点击错误 / Desktop open-ui panel=error 打开）
  const [errorPanelOpen, setErrorPanelOpen] = useState(false)
  // Issue 0046 §3：Desktop 深链携带的目标模型与推荐源。
  // 模型面板据此滚动聚焦 + 呼吸高亮，并预选可顺畅下载的源页签。
  const [modelFocusRequest, setModelFocusRequest] = useState<{
    focusModel: string
    source?: EngineUiSource
  } | null>(null)

  // 出现「新的」引擎错误时自动展开错误分析面板。
  // 典型场景：Desktop（engine-bridge）拉起 AI 服务失败（如未下载任何 GGUF 模型），
  // 用户并未在引擎内点击任何按钮，仅在 Footer 显示一行提示容易被忽略。
  // 对同一个错误值只自动展开一次：Footer 每 2.5s 轮询状态，用户手动关闭后不应反复弹出；
  // 错误被清除（启动成功）后复位，下次失败仍会自动展开。
  const autoOpenedErrorRef = useRef<string | null>(null)
  useEffect(() => {
    if (!engineLastError) {
      autoOpenedErrorRef.current = null
      return
    }
    if (autoOpenedErrorRef.current === engineLastError) return
    autoOpenedErrorRef.current = engineLastError
    setErrorPanelOpen(true)
  }, [engineLastError])

  const [isDarkMode, setIsDarkMode] = useState<boolean>(() => {
    if (typeof window !== 'undefined') {
      const saved = localStorage.getItem('theme')
      if (saved === 'dark') return true
      if (saved === 'light') return false
      return window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches
    }
    return false
  })

  useEffect(() => {
    // 同步明暗模式样式到 DOM
    if (isDarkMode) {
      document.documentElement.classList.add('dark')
    } else {
      document.documentElement.classList.remove('dark')
    }

    let mounted = true
    // 初始化加载
    const initApp = async () => {
      // Tauri 环境下先绑定真实动态端口（浏览器/mock 模式无端口概念，getEngineStatus 内部会自动跳过）
      await getEngineApiClient().ensureReady?.()

      // 先拉取后端权威状态：若 Desktop 启动时已通过 --lang / FIREFLY_LANGUAGE 传入语言（或后端已持久化），
      // 前端必须先采纳后端语言，绝不能用前端默认语言（zh-CN）反向覆盖后端配置；
      // 仅当后端状态成功返回且未配置任何语言（如独立首次启动）时，才将前端当前语言同步给后端。
      await fetchEngineStatus()
      const statusSnapshot = useEngineStore.getState().engineStatus
      const backendLang = normalizeSupportedLanguage(statusSnapshot?.language)
      if (backendLang) {
        const reqSeq = ++langSyncSeqRef.current
        if (backendLang !== i18nScope.activeLanguage) {
          try {
            await i18nScope.change(backendLang)
          } catch (err) {
            console.warn('[App] 启动期采纳后端语言失败:', err)
          }
        }
        if (mounted && reqSeq === langSyncSeqRef.current) {
          setActiveLang(i18nScope.activeLanguage)
        }
      } else if (statusSnapshot) {
        syncEngineLanguage(i18nScope.activeLanguage, {
          immediate: true,
          onSynced: () => {
            void fetchEngineStatus()
          }
        })
      }

      await Promise.allSettled([
        fetchEngineList(),
        fetchModels(),
        useModelDownloadStore.getState().syncActiveTasks()
      ])

      // 启动主动检查并下载硬件最佳引擎（与是否下载模型完全解耦，若后端已启动下载则直接附着轮询）
      await useEngineStore.getState().ensureBestEngineOnStartup()
    }

    void initApp()
    return () => {
      mounted = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // 首次使用引导（PRD-0043 全局层）：模型列表加载完成后，若本机无任何已下载模型
  // 且未完成过首次下载引导 → 自动切换到「模型管理」tab。仅此一次自动切换：
  // 用户随后手动切到其它 tab 时不拽回，由下方常驻引导横幅承接继续引导。
  const models = useEngineStore(s => s.models)
  const isFirstUseModelsEmpty =
    Array.isArray(models) && models.length > 0 && models.every(m => !m.isDownloaded)
  const hasAutoSwitchedRef = useRef(false)
  useEffect(() => {
    if (hasAutoSwitchedRef.current) return
    if (!Array.isArray(models) || models.length === 0) return // 列表未加载完成，等待
    hasAutoSwitchedRef.current = true
    if (isFirstUseModelsEmpty && !hasCompletedModelGuideDownload()) {
      setActiveMainTab('models')
    }
  }, [models, isFirstUseModelsEmpty])

  // 全局常驻警告横幅：只要本机无任何已下载模型就持续显示（不可关闭，也不受历史引导完成状态影响），
  // 直至至少下载完成一个模型后自动消失
  const showFirstUseBanner = isFirstUseModelsEmpty

  // Desktop 经 /api/engine/open-ui 触发的导航意图：error=错误分析侧边栏，logs=运行日志，models=模型管理
  useEffect(() => {
    const handleUiIntent = (event: Event) => {
      const detail = (event as CustomEvent<EngineUiIntent>).detail
      const panel = parseUiPanel(detail?.panel)
      if (panel === 'error') {
        setErrorPanelOpen(true)
      } else if (panel === 'logs') {
        setActiveMainTab('logs')
      } else if (panel === 'models') {
        // Desktop 下载引导流深链：直达模型列表页（气泡引导由模型列表页自行判断激活）
        setActiveMainTab('models')
        // Issue 0046 §3：携带目标模型与推荐源时，交由模型列表页滚动聚焦 + 呼吸高亮
        setModelFocusRequest(
          detail?.focusModel ? { focusModel: detail.focusModel, source: detail.source } : null
        )
      }
    }
    // 必须先注册 DOM 监听，再绑定桥接：桥接层会同步派发补偿意图的 DOM 事件，
    // 顺序颠倒会漏掉首个意图
    window.addEventListener(ENGINE_UI_INTENT_EVENT, handleUiIntent as EventListener)
    const disposeBridge = bindEngineUiIntentBridge()
    return () => {
      window.removeEventListener(ENGINE_UI_INTENT_EVENT, handleUiIntent as EventListener)
      disposeBridge()
    }
  }, [])

  // 监听后端推送的语言变更事件与本地 i18nScope 切换，确保 RTL/LTR 方向与界面文案实时同步
  useEffect(() => {
    let mounted = true
    const offBridge = bindEngineLanguageBridge(nextLang => {
      const reqSeq = ++langSyncSeqRef.current
      if (nextLang === i18nScope.activeLanguage) {
        if (mounted) setActiveLang(nextLang)
        return
      }
      void (async () => {
        try {
          await i18nScope.change(nextLang)
          if (!mounted || reqSeq !== langSyncSeqRef.current) return
          setActiveLang(i18nScope.activeLanguage)
          void fetchModels()
          void fetchEngineStatus(true)
        } catch (err) {
          console.warn('[App] 响应宿主语言切换事件失败:', err)
        }
      })()
    })
    const handleScopeChange = (changedLang: string) => {
      if (mounted && typeof changedLang === 'string') {
        setActiveLang(changedLang)
      }
    }
    i18nScope.on('change', handleScopeChange)
    return () => {
      mounted = false
      offBridge()
      i18nScope.off('change', handleScopeChange)
    }
  }, [fetchModels, fetchEngineStatus])

  const handleThemeChange = (checked: boolean) => {
    setIsDarkMode(checked)
    if (checked) {
      document.documentElement.classList.add('dark')
      localStorage.setItem('theme', 'dark')
    } else {
      document.documentElement.classList.remove('dark')
      localStorage.setItem('theme', 'light')
    }
  }

  const isMock = isMockMode()

  return (
    <div
      dir={dir}
      className="h-screen max-h-screen w-screen overflow-hidden bg-background text-foreground flex flex-col font-sans transition-colors duration-200"
    >
      {/* 顶部常驻导航与状态条：纯固定 Flex 项，绝不随任何内容滚动 */}
      <header className="shrink-0 z-50 border-b border-border/80 bg-background/95 px-5 py-3 flex flex-nowrap items-center justify-between gap-3 shadow-xs">
        <div className="flex items-center gap-3 flex-1 min-w-0 overflow-hidden">
          <img
            src="/icon.ico"
            alt={t('萤核AI引擎')}
            className="h-8.5 w-8.5 shrink-0 rounded-xl object-cover shadow-xs"
            draggable={false}
          />
          <div className="flex flex-col min-w-0 flex-1">
            <div className="flex items-center gap-2 flex-nowrap min-w-0">
              <span className="text-2xl font-bold tracking-tight text-foreground whitespace-nowrap shrink-0">
                {t('萤核AI引擎')}
              </span>
              <Badge
                variant="outline"
                title={t('独立高可用端侧 AI 推理引擎与模型管理平台')}
                className="text-[10px] h-5 px-1.5 mt-2 ml-2 font-bold font-mono min-w-0 max-w-full overflow-hidden rounded-md border-0 text-primary bg-primary/10"
              >
                <span className="truncate">{t('独立高可用端侧 AI 推理引擎与模型管理平台')}</span>
              </Badge>
              {isMock && (
                <Badge
                  variant="secondary"
                  className="text-[10px] h-5 px-1.5 py-0 font-bold whitespace-nowrap shrink-0 rounded-md border border-border/60"
                >
                  {t('沙盒 Mock')}
                </Badge>
              )}
            </div>
          </div>
        </div>

        {/* 顶部右侧快捷状态与设置 */}
        <div className="flex items-center gap-2 flex-nowrap justify-end shrink-0">
          {/* 服务状态指示：根据真实状态区分展示（就绪/处理中/启动中/启动失败/未启动） */}
          {(() => {
            const st = engineStatusValue
            const isProcessing = st === 'processing'
            const isReady = st === 'ready'
            const isOnline = isReady || isProcessing
            const isError = st === 'error'
            const isStopped = st === 'stopped' || !st
            const chipCls = isReady
              ? 'bg-emerald-500/10 text-emerald-700 dark:text-emerald-400 border-emerald-500/30'
              : isProcessing
                ? 'bg-purple-500/10 text-purple-700 dark:text-purple-400 border-purple-500/30'
                : isError
                  ? 'bg-red-500/10 text-red-700 dark:text-red-400 border-red-500/30'
                  : isStopped
                    ? 'bg-muted/40 text-muted-foreground border-border/70'
                    : 'bg-amber-500/10 text-amber-700 dark:text-amber-400 border-amber-500/30'
            const dotCls = isReady
              ? 'bg-emerald-400 opacity-75'
              : isProcessing
                ? 'bg-purple-400 opacity-75'
                : isError
                  ? 'bg-red-400 opacity-75'
                  : isStopped
                    ? 'bg-muted-foreground/50'
                    : 'bg-amber-400 opacity-75'
            const statusText = isReady
              ? `${t('就绪')} (${enginePort || 38400})`
              : isProcessing
                ? `${t('处理中...')} (${enginePort || 38400})`
                : isError
                  ? t('启动失败')
                  : isStopped
                    ? t('未启动')
                    : t('启动中...')
            return (
              <div
                className={`flex items-center gap-1.5 px-2.5 py-1 rounded-lg border text-xs font-bold whitespace-nowrap shrink-0 ${chipCls}`}
                title={engineStatusLastError || undefined}
              >
                <span
                  className={`relative flex h-2 w-2 shrink-0 ${isOnline || isError || !isStopped ? '' : 'opacity-100'}`}
                >
                  {isOnline || isError || !isStopped ? (
                    <>
                      <span
                        className={`animate-ping absolute inline-flex h-full w-full rounded-full ${dotCls}`}
                      ></span>
                      <span
                        className={`relative inline-flex rounded-full h-2 w-2 ${dotCls.replace(' opacity-75', '')}`}
                      ></span>
                    </>
                  ) : (
                    <span className={`relative inline-flex rounded-full h-2 w-2 ${dotCls}`}></span>
                  )}
                </span>
                <span>{statusText}</span>
              </div>
            )
          })()}

          {/* 语言切换下拉 */}
          <LanguageSelector />

          {/* 明暗模式 Switch 开关 */}
          <div
            className="flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-muted/40 border border-border/70 text-xs font-semibold cursor-pointer select-none hover:bg-muted/70 hover:border-border transition-colors shrink-0"
            onClick={() => handleThemeChange(!isDarkMode)}
            title={isDarkMode ? t('切换至明亮模式') : t('切换至暗色模式')}
          >
            {isDarkMode ? (
              <Moon className="h-3.5 w-3.5 text-primary shrink-0" />
            ) : (
              <Sun className="h-3.5 w-3.5 text-amber-500 shrink-0" />
            )}
            <span className="text-[11px] text-muted-foreground font-semibold min-w-[24px]">
              {isDarkMode ? t('暗色') : t('明亮')}
            </span>
            <Switch
              checked={isDarkMode}
              onCheckedChange={handleThemeChange}
              aria-label={t('切换明暗主题')}
              className="scale-85 pointer-events-none"
            />
          </div>
        </div>
      </header>

      {/* 吸顶 Tab 栏：自然作为第 2 行固定 Flex 项，纹丝不动绝无滚动位移 */}
      <div className="shrink-0 z-40 bg-background/95 border-b border-border/80 px-6 shadow-2xs">
        <div className="max-w-6xl mx-auto flex items-center justify-between">
          <Tabs value={activeMainTab} onValueChange={setActiveMainTab} className="w-full min-w-0">
            <TabsList className="flex flex-nowrap justify-start w-full min-w-0 h-12 bg-transparent p-0 rounded-none gap-1 shadow-none border-b-0 overflow-hidden">
              {/* Tab 1: 仪表板 Dashboard */}
              <TabsTrigger
                value="dashboard"
                title={t('仪表盘')}
                className="px-3 h-full rounded-none font-bold text-sm data-[state=active]:border-b-[3px] data-[state=active]:border-primary data-[state=active]:bg-primary/10 data-[state=active]:text-primary data-[state=inactive]:text-muted-foreground transition-all border-b-[3px] border-transparent hover:text-foreground hover:bg-muted/30 relative flex items-center gap-2 shadow-none min-w-0 shrink"
              >
                <LayoutDashboard className="h-4 w-4 text-inherit shrink-0" />
                <span className="truncate min-w-0">{t('仪表盘')}</span>
              </TabsTrigger>

              {/* Tab 2: 模型管理与存储 */}
              <TabsTrigger
                value="models"
                title={t('模型管理')}
                className="px-3 h-full rounded-none font-bold text-sm data-[state=active]:border-b-[3px] data-[state=active]:border-primary data-[state=active]:bg-primary/10 data-[state=active]:text-primary data-[state=inactive]:text-muted-foreground transition-all border-b-[3px] border-transparent hover:text-foreground hover:bg-muted/30 relative flex items-center gap-2 shadow-none min-w-0 shrink"
              >
                <Boxes className="h-4 w-4 text-inherit shrink-0" />
                <span className="truncate min-w-0">{t('模型管理')}</span>
                {activeDownloadsCount > 0 && (
                  <Badge
                    variant="default"
                    className="text-[10px] h-4.5 px-1.5 font-bold animate-pulse bg-primary text-primary-foreground shrink-0"
                  >
                    {t('下载中')} ({activeDownloadsCount})
                  </Badge>
                )}
              </TabsTrigger>

              {/* Tab 3: 引擎与硬件 */}
              <TabsTrigger
                value="engine"
                title={t('引擎与硬件')}
                className="px-3 h-full rounded-none font-bold text-sm data-[state=active]:border-b-[3px] data-[state=active]:border-primary data-[state=active]:bg-primary/10 data-[state=active]:text-primary data-[state=inactive]:text-muted-foreground transition-all border-b-[3px] border-transparent hover:text-foreground hover:bg-muted/30 relative flex items-center gap-2 shadow-none min-w-0 shrink"
              >
                <Sliders className="h-4 w-4 text-inherit shrink-0" />
                <span className="truncate min-w-0">{t('引擎与硬件')}</span>
              </TabsTrigger>

              {/* Tab 4: 与本地AI私密聊天 */}
              <TabsTrigger
                value="chat"
                title={t('与本地AI私密聊天')}
                className="px-3 h-full rounded-none font-bold text-sm data-[state=active]:border-b-[3px] data-[state=active]:border-purple-500 data-[state=active]:bg-purple-500/10 data-[state=active]:text-purple-600 dark:data-[state=active]:text-purple-400 data-[state=inactive]:text-muted-foreground transition-all border-b-[3px] border-transparent hover:text-foreground hover:bg-muted/30 relative flex items-center gap-2 shadow-none min-w-0 shrink"
              >
                <Bot className="h-4 w-4 text-inherit shrink-0" />
                <span className="truncate min-w-0">{t('与本地AI私密聊天')}</span>
              </TabsTrigger>

              {/* Tab 5: 运行日志 */}
              <TabsTrigger
                value="logs"
                title={t('运行日志')}
                className="px-3 h-full rounded-none font-bold text-sm data-[state=active]:border-b-[3px] data-[state=active]:border-primary data-[state=active]:bg-primary/10 data-[state=active]:text-primary data-[state=inactive]:text-muted-foreground transition-all border-b-[3px] border-transparent hover:text-foreground hover:bg-muted/30 relative flex items-center gap-2 shadow-none min-w-0 shrink"
              >
                <Terminal className="h-4 w-4 text-inherit shrink-0" />
                <span className="truncate min-w-0">{t('运行日志')}</span>
              </TabsTrigger>

              {/* Tab 6: 第三方应用对接与 API 地址（最后） */}
              <TabsTrigger
                value="api"
                title={t('第三方对接')}
                className="px-3 h-full rounded-none font-bold text-sm data-[state=active]:border-b-[3px] data-[state=active]:border-primary data-[state=active]:bg-primary/10 data-[state=active]:text-primary data-[state=inactive]:text-muted-foreground transition-all border-b-[3px] border-transparent hover:text-foreground hover:bg-muted/30 relative flex items-center gap-2 shadow-none min-w-0 shrink"
              >
                <ExternalLink className="h-4 w-4 text-inherit shrink-0" />
                <span className="truncate min-w-0">{t('第三方对接')}</span>
              </TabsTrigger>
            </TabsList>
          </Tabs>
        </div>
      </div>

      {/* 全局常驻警告横幅：本机无任何已下载模型时持续显示，点击直达模型管理 */}
      {showFirstUseBanner && (
        <div
          role="alert"
          data-testid="first-use-no-model-banner"
          className="shrink-0 z-30 bg-amber-500/15 border-b border-amber-500/35 px-6 py-2.5 shadow-2xs"
        >
          <div className="max-w-6xl mx-auto flex items-center justify-between gap-3">
            <div className="flex items-center gap-2.5 min-w-0">
              <AlertTriangle className="h-4 w-4 text-amber-600 dark:text-amber-400 shrink-0" />
              <span className="text-xs font-semibold text-amber-900 dark:text-amber-200 truncate">
                {t('欢迎使用萤核AI引擎！首次使用请先下载一个模型，才能启动本地AI推理服务。')}
              </span>
            </div>
            {activeMainTab !== 'models' && (
              <div className="flex items-center gap-2 shrink-0">
                <button
                  type="button"
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs font-bold bg-amber-500 text-white hover:bg-amber-600 dark:bg-amber-500 dark:text-amber-950 dark:hover:bg-amber-400 transition-colors shadow-xs"
                  onClick={() => setActiveMainTab('models')}
                >
                  {t('前往下载模型')}
                </button>
              </div>
            )}
          </div>
        </div>
      )}

      {/* 主工作区：自适应占据剩余所有高度，无外溢 */}
      <main
        className={`flex-1 min-h-0 w-full transition-all duration-200 ${
          activeMainTab === 'chat'
            ? 'p-2 sm:p-3 overflow-hidden flex flex-col'
            : activeMainTab === 'logs'
              ? 'p-4 sm:p-6 overflow-hidden flex flex-col'
              : 'overflow-y-auto p-6'
        }`}
      >
        {/* Tab 1: 仪表盘 Dashboard */}
        {activeMainTab === 'dashboard' && (
          <div className="max-w-6xl mx-auto space-y-6 animate-in fade-in duration-200">
            <DashboardView onNavigateTab={setActiveMainTab} />
          </div>
        )}

        {/* 非首屏 Tab 统一由 ErrorBoundary + Suspense 包裹，严禁包裹顶部 header 与 Footer */}
        {activeMainTab !== 'dashboard' && (
          <TabErrorBoundary key={activeMainTab}>
            <Suspense fallback={<TabLoadingFallback />}>
              {/* Tab 2: 模型管理与存储 */}
              {activeMainTab === 'models' && (
                <div className="max-w-6xl mx-auto space-y-6 animate-in fade-in duration-200">
                  {/* 1. 双轨模型生态与高速下载、独立启动参数配置 */}
                  <section>
                    <ModelListPanel
                      focusModel={modelFocusRequest?.focusModel}
                      focusSource={modelFocusRequest?.source}
                      onNavigateTab={setActiveMainTab}
                    />
                  </section>

                  {/* 2. 自由添加任意托管模型（URL 嗅探后进入上方模型列表） */}
                  <section>
                    <CustomModelAddCard />
                  </section>

                  {/* 3. 模型存储路径自定义配置与扫描（置于最后） */}
                  <section>
                    <ModelStorageConfig />
                  </section>
                </div>
              )}

              {/* Tab 3: 引擎与硬件环境 */}
              {activeMainTab === 'engine' && (
                <div className="max-w-6xl mx-auto space-y-6 animate-in fade-in duration-200">
                  {/* 1. 硬件检测与驱动降级诊断卡片 */}
                  <section>
                    <HardwareCard />
                  </section>

                  {/* 2. AI 计算引擎管理表格 (1:1 移植) */}
                  <section>
                    <EngineTable />
                  </section>

                  {/* 3. 模型思考模式配置卡片 */}
                  <section>
                    <ThinkingModeCard />
                  </section>
                </div>
              )}

              {/* Tab 4: 与本地AI私密聊天：撑满 flex-1 min-h-0，最大化用户聊天空间 */}
              {activeMainTab === 'chat' && (
                <div className="flex-1 min-h-0 w-full h-full flex flex-col animate-in fade-in duration-200 overflow-hidden">
                  <LocalChatView />
                </div>
              )}

              {/* Tab 5: 运行日志：撑满 flex-1 min-h-0，仅日志窗口内部滚动 */}
              {activeMainTab === 'logs' && (
                <div className="flex-1 min-h-0 w-full h-full flex flex-col animate-in fade-in duration-200 overflow-hidden">
                  <EngineLogsView />
                </div>
              )}

              {/* Tab 6: 第三方应用对接与 API 地址（置于最后） */}
              {activeMainTab === 'api' && (
                <div className="max-w-6xl mx-auto space-y-6 animate-in fade-in duration-200">
                  <ThirdPartyApiView />
                </div>
              )}
            </Suspense>
          </TabErrorBoundary>
        )}
      </main>

      {/* 底部信息栏：全局常驻展示模型状态、引擎警告与思考模式开关 */}
      <Footer onNavigateTab={setActiveMainTab} onOpenErrorPanel={() => setErrorPanelOpen(true)} />

      {/* 错误分析侧边栏：llama.cpp/引擎错误解读与解决建议（按需懒加载，外包错误边界防 chunk 异常击穿根树） */}
      {errorPanelOpen && (
        <TabErrorBoundary>
          <Suspense fallback={null}>
            <ErrorAnalysisSidebar
              isOpen={errorPanelOpen}
              rawError={rawError}
              onClose={() => setErrorPanelOpen(false)}
              onViewLogs={() => {
                setErrorPanelOpen(false)
                setActiveMainTab('logs')
              }}
              onRetry={() => {
                void startEngine()
              }}
            />
          </Suspense>
        </TabErrorBoundary>
      )}

      {/* 全局 Toast 通知容器 */}
      <ToastContainer />
    </div>
  )
}
