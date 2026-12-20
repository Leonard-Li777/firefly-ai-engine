import React, { useRef, useEffect, useState, useCallback, useMemo } from 'react'
import {
  Terminal,
  Trash2,
  Copy,
  Check,
  RefreshCw,
  ChevronsDown,
  Search,
  X,
  WrapText,
  AlignLeft,
  ChevronDown,
  ChevronRight
} from 'lucide-react'
import { Button } from '../ui/button'
import { Badge } from '../ui/badge'
import { useEngineStore } from '../../stores/engine-store'
import { engineApiClient } from '../../api/provider'
import type { LogEntry } from '../../api/types'
import { useWindowVisibility } from '../../hooks/use-window-visibility'
import { t } from '../../languages'

/** 本地日志环形缓冲上限（与 Spec v1.7 §3.2 对齐） */
export const LOG_BUFFER_CAPACITY = 2000

/**
 * 将单行启动命令格式化为清晰的多行可读形式（按 flag 换行，对超长参数如 --chat-template 进行自然换行，支持 \ 续行符）
 */
function formatLaunchCommandMultiLine(rawCmd: string): string {
  if (!rawCmd) return ''

  // 1. 提取可执行文件路径与后续参数
  const match = rawCmd.match(/^("[^"]+"|\S+)\s*(.*)$/)
  if (!match) return rawCmd

  const bin = match[1]
  const rest = match[2]
  if (!rest) return bin

  // 2. 状态机解析参数，保留引号内部的完整内容
  const tokens: string[] = []
  let current = ''
  let inQuotes = false
  let quoteChar = ''

  for (let i = 0; i < rest.length; i++) {
    const char = rest[i]
    if ((char === '"' || char === "'") && (i === 0 || rest[i - 1] !== '\\')) {
      if (!inQuotes) {
        inQuotes = true
        quoteChar = char
      } else if (char === quoteChar) {
        inQuotes = false
        quoteChar = ''
      }
      current += char
    } else if (/\s/.test(char) && !inQuotes) {
      if (current.length > 0) {
        tokens.push(current)
        current = ''
      }
    } else {
      current += char
    }
  }
  if (current.length > 0) {
    tokens.push(current)
  }

  // 3. 按照参数标志 (以 - 或 -- 开头) 重新聚合为多行
  const lines: string[] = [bin]
  let currentFlag = ''
  let currentVal = ''

  const flushArg = () => {
    if (!currentFlag) return
    // 若当前参数是 --chat-template，将 flag 与内部 Jinja 语句按逻辑标签自然拆行排版
    if (currentFlag === '--chat-template' && currentVal) {
      lines.push(`  ${currentFlag} \\`)

      // 去除最外层包裹的双引号或单引号进行深入拆行
      let inner = currentVal.trim()
      let wrapperQuote = ''
      if ((inner.startsWith('"') && inner.endsWith('"')) || (inner.startsWith("'") && inner.endsWith("'"))) {
        wrapperQuote = inner[0]
        inner = inner.slice(1, -1)
      }

      // 按照 Jinja 标签边界 ({% ... %} 或 {{ ... }}) 进行自然切行
      const jinjaSegments: string[] = []
      // 匹配 {% ... %} 或 {{ ... }} 或中间文本
      const regex = /({%.*?%}|{{.*?}}|[^{]+)/g
      let m: RegExpExecArray | null
      while ((m = regex.exec(inner)) !== null) {
        const seg = m[0].trim()
        if (seg) jinjaSegments.push(seg)
      }

      if (jinjaSegments.length > 1) {
        for (let sIdx = 0; sIdx < jinjaSegments.length; sIdx++) {
          const isFirst = sIdx === 0
          const isLast = sIdx === jinjaSegments.length - 1
          const segText = jinjaSegments[sIdx]
          const prefix = isFirst && wrapperQuote ? wrapperQuote : ''
          const suffix = isLast && wrapperQuote ? wrapperQuote : ''
          lines.push(`    ${prefix}${segText}${suffix} \\`)
        }
      } else {
        // 如果无法拆分标签，则按 75 字符限制自然软折行
        const chunkSize = 75
        for (let c = 0; c < currentVal.length; c += chunkSize) {
          const slice = currentVal.slice(c, c + chunkSize)
          lines.push(`    ${slice} \\`)
        }
      }
    } else {
      const full = currentVal ? `${currentFlag} ${currentVal}` : currentFlag
      lines.push(`  ${full} \\`)
    }
    currentFlag = ''
    currentVal = ''
  }

  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i]
    if (token.startsWith('-')) {
      flushArg()
      currentFlag = token
    } else {
      if (currentVal) {
        currentVal += ` ${token}`
      } else {
        currentVal = token
      }
    }
  }
  flushArg()

  // 清除最后一行的末尾续行符 \
  if (lines.length > 1) {
    lines[lines.length - 1] = lines[lines.length - 1].replace(/\s+\\$/, '')
  }

  return lines.join('\n')
}

/** 日志级别分类结果 */
interface LogLineInfo {
  level: 'error' | 'warn' | 'success' | 'info' | 'cmd' | 'default'
  prefix: string
  prefixClass: string
  rest: string
  restClass: string
}

/** 错误关键词（含 llama.cpp 常见致命错误信号） */
const ERROR_PATTERNS = [
  'error', 'failed', 'fatal', 'abort', 'panic',
  'ggml_assert', 'assertion failed', "couldn't bind", 'failed to bind',
  'unable to', 'load failed', 'out of memory', 'cuda error', 'vulkan allocation failed',
  'missing', 'invalid', 'cannot find', 'exit code'
]
/** llama.cpp 启动期正常自检/显存拟合提示（含 failed 字样但非故障，严禁误标红或计入错误计数） */
const IGNORABLE_ERROR_PATTERNS = [
  'this warning is normal during memory fitting',
  'failed to measure the memory of the extra model, fitting without it'
]
/** 警告关键词 */
const WARN_PATTERNS = ['warning', 'warn', 'deprecated']
/** 成功关键词 */
const SUCCESS_PATTERNS = ['listening', 'ready', 'server is listening', 'loaded', 'success']

/** 匹配任意关键词（不区分大小写） */
function matchAny(text: string, patterns: string[]): boolean {
  const lower = text.toLowerCase()
  return patterns.some(p => lower.includes(p))
}

/**
 * 解析日志行：分级（error/warn/success/info）并返回着色样式
 * - [cmd] 行：琥珀色命令卡片（视图层单独渲染卡片，此处仅兜底）
 * - [stderr] 行：默认按 stderr 语义偏红，若含错误关键词则整行标红
 * - [stdout] 行：按关键词分级（listening/ready = 成功，error = 错误，warning = 警告）
 */
function colorize(line: string): LogLineInfo {
  if (line.startsWith('[cmd]')) {
    const rest = line.slice(5)
    return {
      level: 'cmd',
      prefix: '[cmd]',
      prefixClass: 'text-amber-300 font-black tracking-wide',
      rest,
      restClass: 'text-emerald-300 font-bold font-mono'
    }
  }
  if (line.startsWith('[stdout]')) {
    const rest = line.slice(8)
    if (matchAny(rest, ERROR_PATTERNS)) {
      return { level: 'error', prefix: '[stdout]', prefixClass: 'text-red-400 font-bold', rest, restClass: 'text-red-300 font-semibold' }
    }
    if (matchAny(rest, WARN_PATTERNS)) {
      return { level: 'warn', prefix: '[stdout]', prefixClass: 'text-amber-400 font-bold', rest, restClass: 'text-amber-300' }
    }
    if (matchAny(rest, SUCCESS_PATTERNS)) {
      return { level: 'success', prefix: '[stdout]', prefixClass: 'text-emerald-400 font-bold', rest, restClass: 'text-emerald-300 font-semibold' }
    }
    return { level: 'info', prefix: '[stdout]', prefixClass: 'text-sky-400 font-bold', rest, restClass: 'text-slate-300' }
  }
  if (line.startsWith('[stderr]')) {
    const rest = line.slice(8)
    // DFlash/DSpark 启动期显存拟合正常提示（非故障，保持默认灰且不计入错误计数）
    if (matchAny(rest, IGNORABLE_ERROR_PATTERNS)) {
      return { level: 'default', prefix: '[stderr]', prefixClass: 'text-rose-400/70 font-bold', rest, restClass: 'text-slate-400' }
    }
    // stderr 中的错误信号（GGML_ASSERT / error / failed 等）整行标红加粗
    if (matchAny(rest, ERROR_PATTERNS)) {
      return { level: 'error', prefix: '[stderr]', prefixClass: 'text-red-400 font-black', rest, restClass: 'text-red-300 font-semibold' }
    }
    if (matchAny(rest, WARN_PATTERNS)) {
      return { level: 'warn', prefix: '[stderr]', prefixClass: 'text-amber-400 font-bold', rest, restClass: 'text-amber-300' }
    }
    // 无关键词的 stderr 输出保持默认灰（非所有 stderr 都是错误）
    return { level: 'default', prefix: '[stderr]', prefixClass: 'text-rose-400/70 font-bold', rest, restClass: 'text-slate-400' }
  }
  return { level: 'default', prefix: '', prefixClass: '', rest: line, restClass: 'text-slate-400' }
}

/** 导出解析器容器，便于单测对单次预解析（0 重复调用）进行 spy 验证 */
export const logLineParser = {
  colorize
}

interface ParsedLogMeta {
  info: LogLineInfo
  lowerText: string
}

export interface ParsedLogEntry {
  seq: number
  line: string
  info: LogLineInfo
  lowerText: string
}

/** 纯函数筛选：基于已预解析的 lowerText 与 level 过滤日志（用于 useMemo 与性能单测） */
export function filterParsedLogs(
  entries: ParsedLogEntry[],
  searchQuery: string,
  levelFilter: 'all' | 'error' | 'warn'
): ParsedLogEntry[] {
  const trimmedQuery = searchQuery.trim().toLowerCase()
  if (!trimmedQuery && levelFilter === 'all') {
    return entries
  }
  return entries.filter(entry => {
    if (trimmedQuery && !entry.lowerText.includes(trimmedQuery)) return false
    if (levelFilter === 'error' && entry.info.level !== 'error') return false
    if (levelFilter === 'warn' && entry.info.level !== 'warn' && entry.info.level !== 'error') {
      return false
    }
    return true
  })
}

export const EngineLogsView: React.FC = () => {
  const clearLogs = useEngineStore(s => s.clearLogs)
  const scrollRef = useRef<HTMLDivElement>(null)
  const bottomSentinelRef = useRef<HTMLDivElement>(null)
  const followRafRef = useRef<number | null>(null)
  const lastSeqRef = useRef<number>(0)
  const lastRenderedSeqRef = useRef<number>(-1)
  const logEntriesRef = useRef<ParsedLogEntry[]>([])
  const epochRef = useRef<string | undefined>(undefined)
  const parsedCacheRef = useRef<Map<number, ParsedLogMeta>>(new Map())
  const inFlightRef = useRef<boolean>(false)
  const clearingRef = useRef<boolean>(false)
  const clearGenRef = useRef<number>(0)
  const mountedRef = useRef<boolean>(true)
  const hasInitialLoadedRef = useRef<boolean>(false)
  const copyAllTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const copyCmdTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  const [logEntries, setLogEntries] = useState<ParsedLogEntry[]>([])
  const [logsLoading, setLogsLoading] = useState(false)
  const [follow, setFollow] = useState(true)
  const [copied, setCopied] = useState(false)
  const [copiedCmdSeq, setCopiedCmdSeq] = useState<number | null>(null)
  const [searchQuery, setSearchQuery] = useState('')
  const [showSearch, setShowSearch] = useState(false)
  /** 级别过滤：all = 全部，error = 仅错误，warn = 仅警告 */
  const [levelFilter, setLevelFilter] = useState<'all' | 'error' | 'warn'>('all')
  /** 启动命令换行展开模式：默认 false (单行紧凑 + 超长省略截断)；true = 展开完整排版多行 */
  const [cmdMultiLine, setCmdMultiLine] = useState<boolean>(false)
  /** 记录单条卡片用户显式点击展开/折叠状态（按 seq 索引，避免头部修剪导致索引错位） */
  const [expandedCmds, setExpandedCmds] = useState<Record<number, boolean>>({})

  const parseEntry = useCallback((entry: LogEntry): ParsedLogEntry => {
    const cached = parsedCacheRef.current.get(entry.seq)
    if (cached) {
      return {
        seq: entry.seq,
        line: entry.line,
        info: cached.info,
        lowerText: cached.lowerText
      }
    }
    const info = logLineParser.colorize(entry.line)
    const lowerText = entry.line.toLowerCase()
    parsedCacheRef.current.set(entry.seq, { info, lowerText })
    return {
      seq: entry.seq,
      line: entry.line,
      info,
      lowerText
    }
  }, [])

  const pollLogs = useCallback(async () => {
    if (inFlightRef.current || clearingRef.current) return
    inFlightRef.current = true
    const reqGen = clearGenRef.current
    const isInitial = !hasInitialLoadedRef.current
    if (isInitial) {
      setLogsLoading(true)
    }
    try {
      const options =
        epochRef.current !== undefined
          ? { sinceSeq: lastSeqRef.current, sinceEpoch: epochRef.current }
          : { sinceSeq: lastSeqRef.current }
      const res = await engineApiClient.getEngineLogs(options)
      if (!mountedRef.current || clearGenRef.current !== reqGen || clearingRef.current) return

      if (Array.isArray(res.entries)) {
        // 每次响应均同步更新 lastSeqRef 与 epochRef（epoch 保持字符串，杜绝 53 位精度丢失）
        if (typeof res.next_seq === 'number') {
          lastSeqRef.current = res.next_seq
        }
        if (typeof res.epoch === 'string') {
          epochRef.current = res.epoch
        }

        if (res.reset === true) {
          parsedCacheRef.current.clear()
          const trimmed =
            res.entries.length > LOG_BUFFER_CAPACITY
              ? res.entries.slice(-LOG_BUFFER_CAPACITY)
              : res.entries
          const next = trimmed.map(parseEntry)
          lastRenderedSeqRef.current = next.length > 0 ? next[next.length - 1].seq : -1
          logEntriesRef.current = next
          setLogEntries(next)
          setExpandedCmds({})
        } else if (res.entries.length === 0) {
          // 空增量响应：不触发任何 setState（零无效重渲染）
        } else {
          // 先按 lastRenderedSeqRef 过滤，避免重复/过期 seq 污染 parsedCacheRef
          const freshRaw = res.entries.filter(item => item.seq > lastRenderedSeqRef.current)
          if (freshRaw.length > 0) {
            const fresh = freshRaw.map(parseEntry)
            lastRenderedSeqRef.current = fresh[fresh.length - 1].seq
            const prev = logEntriesRef.current
            const combined = prev.length === 0 ? fresh : [...prev, ...fresh]
            let nextEntries = combined
            if (combined.length > LOG_BUFFER_CAPACITY) {
              const overflowCount = combined.length - LOG_BUFFER_CAPACITY
              for (let i = 0; i < overflowCount; i++) {
                parsedCacheRef.current.delete(combined[i].seq)
              }
              nextEntries = combined.slice(overflowCount)
            }
            logEntriesRef.current = nextEntries
            setLogEntries(nextEntries)
          }
        }
      } else if (Array.isArray(res.logs)) {
        // 兼容旧版未返回 entries 的后端：降级为全量快照
        const trimmedLogs =
          res.logs.length > LOG_BUFFER_CAPACITY
            ? res.logs.slice(-LOG_BUFFER_CAPACITY)
            : res.logs
        parsedCacheRef.current.clear()
        const next = trimmedLogs.map((line, index) => parseEntry({ seq: index + 1, line }))
        lastSeqRef.current = next.length
        lastRenderedSeqRef.current = next.length > 0 ? next[next.length - 1].seq : -1
        logEntriesRef.current = next
        setLogEntries(next)
      }
    } catch (e) {
      console.error('获取日志失败:', e)
    } finally {
      inFlightRef.current = false
      if (isInitial) {
        hasInitialLoadedRef.current = true
        if (mountedRef.current) {
          setLogsLoading(false)
        }
      }
    }
  }, [parseEntry])

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      if (followRafRef.current !== null) {
        cancelAnimationFrame(followRafRef.current)
        followRafRef.current = null
      }
      if (copyAllTimerRef.current !== null) {
        clearTimeout(copyAllTimerRef.current)
        copyAllTimerRef.current = null
      }
      if (copyCmdTimerRef.current !== null) {
        clearTimeout(copyCmdTimerRef.current)
        copyCmdTimerRef.current = null
      }
    }
  }, [])

  // 定时轮询日志（每 2s 刷新；窗口隐藏到托盘时暂停，重新显示时立即拉取增量并恢复轮询）
  const isWindowVisible = useWindowVisibility()
  useEffect(() => {
    if (!isWindowVisible) return
    void pollLogs()
    const interval = setInterval(() => {
      void pollLogs()
    }, 2000)
    return () => clearInterval(interval)
  }, [isWindowVisible, pollLogs])

  const scrollToBottomRaf = useCallback(() => {
    if (followRafRef.current !== null) {
      cancelAnimationFrame(followRafRef.current)
    }
    followRafRef.current = requestAnimationFrame(() => {
      followRafRef.current = null
      if (bottomSentinelRef.current?.scrollIntoView) {
        bottomSentinelRef.current.scrollIntoView({ block: 'end' })
      }
      if (scrollRef.current) {
        scrollRef.current.scrollTop = scrollRef.current.scrollHeight
      }
    })
  }, [])

  // 统计错误与警告条数（复用单次预解析结果，严禁在渲染路径重复 colorize）
  const { errorCount, warnCount } = useMemo(() => {
    let errors = 0
    let warns = 0
    for (let i = 0; i < logEntries.length; i++) {
      const level = logEntries[i].info.level
      if (level === 'error') errors += 1
      else if (level === 'warn') warns += 1
    }
    return { errorCount: errors, warnCount: warns }
  }, [logEntries])

  // 过滤日志：搜索关键词 + 级别过滤（全部基于预计算 lowerText 与 level，0 次新增 colorize）
  const filteredLogs = useMemo(
    () => filterParsedLogs(logEntries, searchQuery, levelFilter),
    [logEntries, searchQuery, levelFilter]
  )

  // 自动吸底跟随：显式 follow 意图态 + requestAnimationFrame 滚至底部哨兵
  useEffect(() => {
    if (follow) {
      scrollToBottomRaf()
    }
  }, [filteredLogs, follow, scrollToBottomRaf])

  // 监听用户手动滚动：若向上滚动则关闭 follow 跟随
  const handleScroll = useCallback(() => {
    if (!scrollRef.current) return
    const { scrollTop, scrollHeight, clientHeight } = scrollRef.current
    const isAtBottom = scrollTop + clientHeight >= scrollHeight - 32
    setFollow(isAtBottom)
  }, [])

  const handleCopyAll = () => {
    if (typeof navigator !== 'undefined' && navigator.clipboard) {
      navigator.clipboard.writeText(logEntries.map(e => e.line).join('\n'))
      setCopied(true)
      if (copyAllTimerRef.current !== null) {
        clearTimeout(copyAllTimerRef.current)
      }
      copyAllTimerRef.current = setTimeout(() => {
        copyAllTimerRef.current = null
        setCopied(false)
      }, 2500)
    }
  }

  const handleClear = async () => {
    clearingRef.current = true
    clearGenRef.current += 1
    try {
      await clearLogs()
    } finally {
      clearGenRef.current += 1
      lastSeqRef.current = 0
      lastRenderedSeqRef.current = -1
      logEntriesRef.current = []
      epochRef.current = undefined
      parsedCacheRef.current.clear()
      clearingRef.current = false
      if (mountedRef.current) {
        setLogEntries([])
        setExpandedCmds({})
      }
    }
  }

  const handleScrollToBottom = () => {
    setFollow(true)
    scrollToBottomRaf()
  }

  return (
    <div className="flex flex-col flex-1 min-h-0 w-full h-full gap-3">
      {/* 顶部工具栏 */}
      <div className="flex items-center justify-between gap-3 flex-wrap shrink-0">
        <div className="flex items-center gap-3">
          <div className="flex h-9 w-9 items-center justify-center rounded-xl bg-primary/10 border border-primary/20 text-primary">
            <Terminal className="h-4.5 w-4.5" />
          </div>
          <div>
            <h2 className="text-base font-black tracking-tight text-foreground leading-none">
              {t('运行日志')}
            </h2>
            <p className="text-[11px] text-muted-foreground mt-0.5">
              llama-server · stdout / stderr
            </p>
          </div>
          <Badge variant="outline" className="text-[10px] font-bold font-mono border-border/80 text-muted-foreground bg-muted/40">
            {filteredLogs.length} {t('条')}
          </Badge>
          {logsLoading && (
            <RefreshCw className="h-3.5 w-3.5 text-primary animate-spin" />
          )}
        </div>

        <div className="flex items-center gap-2">
          {/* 级别过滤：全部 / 错误 / 警告 */}
          <div className="flex items-center rounded-xl border border-border/80 bg-muted/40 p-0.5 gap-0.5">
            <button
              className={`h-8 px-2.5 rounded-lg text-[11px] font-bold transition-all cursor-pointer ${
                levelFilter === 'all'
                  ? 'bg-card text-foreground shadow-xs border border-border/60'
                  : 'text-muted-foreground hover:text-foreground'
              }`}
              onClick={() => setLevelFilter('all')}
            >
              {t('全部')}
            </button>
            <button
              className={`h-8 px-2.5 rounded-lg text-[11px] font-bold transition-all cursor-pointer flex items-center gap-1 ${
                levelFilter === 'error'
                  ? 'bg-red-500/15 text-red-600 dark:text-red-300 border border-red-500/40 shadow-xs'
                  : 'text-muted-foreground hover:text-red-500 dark:hover:text-red-300'
              }`}
              onClick={() => setLevelFilter(levelFilter === 'error' ? 'all' : 'error')}
            >
              {t('错误')}
              {errorCount > 0 && (
                <span className="px-1 min-w-4 h-4 rounded bg-red-500 text-white text-[9px] font-black flex items-center justify-center">
                  {errorCount}
                </span>
              )}
            </button>
            <button
              className={`h-8 px-2.5 rounded-lg text-[11px] font-bold transition-all cursor-pointer flex items-center gap-1 ${
                levelFilter === 'warn'
                  ? 'bg-amber-500/15 text-amber-600 dark:text-amber-300 border border-amber-500/40 shadow-xs'
                  : 'text-muted-foreground hover:text-amber-500 dark:hover:text-amber-300'
              }`}
              onClick={() => setLevelFilter(levelFilter === 'warn' ? 'all' : 'warn')}
            >
              {t('警告')}
              {warnCount > 0 && (
                <span className="px-1 min-w-4 h-4 rounded bg-amber-500 text-white text-[9px] font-black flex items-center justify-center">
                  {warnCount}
                </span>
              )}
            </button>
          </div>

          {/* 搜索 */}
          {showSearch ? (
            <div className="flex items-center gap-1.5 bg-card border border-border/80 rounded-xl px-3 h-9 shadow-xs">
              <Search className="h-3.5 w-3.5 text-muted-foreground shrink-0" />
              <input
                type="text"
                className="bg-transparent text-xs text-foreground outline-none w-36 sm:w-48 placeholder:text-muted-foreground/60"
                placeholder={t('搜索日志...')}
                value={searchQuery}
                onChange={e => setSearchQuery(e.target.value)}
                autoFocus
              />
              <button
                className="text-muted-foreground hover:text-foreground cursor-pointer"
                onClick={() => { setShowSearch(false); setSearchQuery('') }}
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          ) : (
            <Button
              size="sm"
              variant="outline"
              className="h-9 px-3 text-xs font-bold gap-1.5"
              onClick={() => setShowSearch(true)}
            >
              <Search className="h-3.5 w-3.5" />
              <span className="hidden sm:block">{t('搜索')}</span>
            </Button>
          )}

          {/* 启动命令展开/折叠模式切换 */}
          <Button
            size="sm"
            variant="outline"
            className={`h-9 px-3 text-xs font-bold gap-1.5 transition-colors ${
              cmdMultiLine
                ? 'bg-amber-500/10 border-amber-500/40 text-amber-600 dark:text-amber-300 hover:bg-amber-500/20'
                : ''
            }`}
            onClick={() => {
              setCmdMultiLine(prev => !prev)
              // 重置所有独立卡片的覆盖状态，遵循全局切换
              setExpandedCmds({})
            }}
            title={cmdMultiLine ? t('当前：默认展开多行排版') : t('当前：默认单行省略')}
          >
            {cmdMultiLine ? (
              <WrapText className="h-3.5 w-3.5 text-amber-600 dark:text-amber-300" />
            ) : (
              <AlignLeft className="h-3.5 w-3.5 text-muted-foreground" />
            )}
            <span className="hidden sm:block">
              {cmdMultiLine ? t('多行展开') : t('单行折叠')}
            </span>
          </Button>

          {/* 复制全量日志 */}
          <Button
            size="sm"
            variant="outline"
            className="h-9 px-3 text-xs font-bold gap-1.5"
            onClick={handleCopyAll}
            disabled={logEntries.length === 0}
          >
            {copied ? (
              <>
                <Check className="h-3.5 w-3.5 text-emerald-500" />
                <span className="hidden sm:block text-emerald-600 dark:text-emerald-400">{t('已复制')}</span>
              </>
            ) : (
              <>
                <Copy className="h-3.5 w-3.5" />
                <span className="hidden sm:block">{t('复制全量')}</span>
              </>
            )}
          </Button>

          {/* 清空日志 */}
          <Button
            size="sm"
            variant="outline"
            className="h-9 px-3 text-xs font-bold border-destructive/40 bg-destructive/10 hover:bg-destructive/20 text-destructive gap-1.5"
            onClick={handleClear}
            disabled={logEntries.length === 0}
          >
            <Trash2 className="h-3.5 w-3.5" />
            <span className="hidden sm:block">{t('清空日志')}</span>
          </Button>
        </div>
      </div>

      {/* 自动滚动开关提示 */}
      {!follow && (
        <button
          className="flex items-center gap-2 text-xs text-sky-400 hover:text-sky-300 self-end transition-colors shrink-0"
          onClick={handleScrollToBottom}
        >
          <ChevronsDown className="h-4 w-4 animate-bounce" />
          <span>{t('跳至最新日志')}</span>
        </button>
      )}

      {/* 终端日志面板：严格限制在容器内部垂直/水平滚动，启用原生 overflow-anchor: auto */}
      <div
        ref={scrollRef}
        onScroll={handleScroll}
        style={{ overflowAnchor: 'auto' }}
        className="flex-1 min-h-0 w-full rounded-2xl bg-[#0d1117] border border-slate-700/50 overflow-auto p-4 font-mono text-xs leading-relaxed shadow-inner select-text scrollbar-comfy"
      >
        {filteredLogs.length === 0 ? (
          <div className="flex flex-col items-center justify-center h-full min-h-[300px] gap-3 text-muted-foreground py-16">
            <Terminal className="h-12 w-12 opacity-20" />
            <p className="text-sm font-semibold opacity-50">
              {searchQuery ? t('无匹配日志') : t('暂无日志，等待服务启动...')}
            </p>
          </div>
        ) : (
          <div className="w-full min-w-0 space-y-1 pb-2">
            {filteredLogs.map((entry, idx) => {
              const { seq, info } = entry
              const isCmd = info.level === 'cmd'
              if (isCmd) {
                const rawCmd = info.rest.trim()
                // 判断当前卡片是否换行：若用户在该卡片上显式切换过则使用局部状态，否则遵循全局设置
                const isLineMulti = expandedCmds[seq] !== undefined ? expandedCmds[seq] : cmdMultiLine
                const formattedCmd = isLineMulti ? formatLaunchCommandMultiLine(rawCmd) : rawCmd

                return (
                  <div
                    key={seq}
                    data-log-row="cmd"
                    style={
                      isLineMulti
                        ? { contentVisibility: 'visible' }
                        : { contentVisibility: 'auto', containIntrinsicSize: 'auto 120px' }
                    }
                    className="my-2.5 p-3 rounded-xl bg-slate-900/95 border border-amber-500/35 shadow-md flex flex-col gap-2 transition-all max-w-full"
                  >
                    <div className="flex items-center justify-between gap-2 border-b border-slate-800/80 pb-2">
                      <div className="flex items-center gap-2 flex-wrap">
                        <span className="px-2 py-0.5 rounded-md bg-amber-500/20 text-amber-300 font-black text-[10px] tracking-wider border border-amber-500/30 flex items-center gap-1">
                          <Terminal className="h-3 w-3 text-amber-400" />
                          {t('启动命令 (Launch Command)')}
                        </span>
                        <span className="text-slate-500 text-[10px] font-mono hidden sm:inline">llama-server CLI</span>
                        <Badge
                          variant="outline"
                          className="text-[9px] font-mono border-slate-700 text-slate-400 px-1.5 h-4.5 cursor-pointer hover:border-amber-500/50 hover:text-amber-300 transition-colors"
                          onClick={() => setExpandedCmds(prev => ({ ...prev, [seq]: !isLineMulti }))}
                          title={t('点击切换换行状态')}
                        >
                          {isLineMulti ? t('分行排版') : t('单行紧凑')}
                        </Badge>
                      </div>

                      <div className="flex items-center gap-1.5 shrink-0">
                        {/* 局部换行切换 */}
                        <Button
                          size="sm"
                          variant="ghost"
                          className="h-6 px-2 text-[10px] text-slate-400 hover:text-slate-200 hover:bg-slate-800 font-mono gap-1"
                          onClick={() => setExpandedCmds(prev => ({ ...prev, [seq]: !isLineMulti }))}
                          title={isLineMulti ? t('切换为单行紧凑格式') : t('切换为多行按参数格式')}
                        >
                          {isLineMulti ? (
                            <>
                              <AlignLeft className="h-3 w-3 text-slate-400" />
                              <span className="hidden sm:inline">{t('单行')}</span>
                            </>
                          ) : (
                            <>
                              <WrapText className="h-3 w-3 text-amber-300" />
                              <span className="hidden sm:inline">{t('换行')}</span>
                            </>
                          )}
                        </Button>

                        {/* 复制按钮 */}
                        <Button
                          size="sm"
                          variant="ghost"
                          className="h-6 px-2 text-[10px] text-slate-300 hover:text-white hover:bg-slate-800 font-mono gap-1 border border-slate-700/60"
                          onClick={() => {
                            if (typeof navigator !== 'undefined' && navigator.clipboard) {
                              navigator.clipboard.writeText(formattedCmd)
                              setCopiedCmdSeq(seq)
                              if (copyCmdTimerRef.current !== null) {
                                clearTimeout(copyCmdTimerRef.current)
                              }
                              copyCmdTimerRef.current = setTimeout(() => {
                                copyCmdTimerRef.current = null
                                setCopiedCmdSeq(null)
                              }, 2000)
                            }
                          }}
                        >
                          {copiedCmdSeq === seq ? (
                            <>
                              <Check className="h-3 w-3 text-emerald-400" />
                              <span className="text-emerald-400">{t('已复制')}</span>
                            </>
                          ) : (
                            <>
                              <Copy className="h-3 w-3" />
                              <span>{t('复制命令')}</span>
                            </>
                          )}
                        </Button>
                      </div>
                    </div>

                    {/* 启动命令行内容：默认单行省略截断，点击自动展开为全量多行 */}
                    <div
                      className={`relative rounded-lg p-1.5 transition-colors cursor-pointer select-all ${
                        !isLineMulti ? 'hover:bg-slate-800/50' : ''
                      }`}
                      onClick={() => setExpandedCmds(prev => ({ ...prev, [seq]: !isLineMulti }))}
                      title={!isLineMulti ? t('点击自动展开完整启动命令') : t('点击折叠为单行')}
                    >
                      {!isLineMulti ? (
                        <div className="flex items-center justify-between gap-2 overflow-hidden">
                          <p className="text-emerald-300 font-bold font-mono text-[11px] truncate flex-1 min-w-0 tracking-tight">
                            {rawCmd}
                          </p>
                          <span className="shrink-0 flex items-center gap-1 text-[10px] text-amber-400/90 font-mono bg-amber-500/10 hover:bg-amber-500/20 px-2 py-0.5 rounded border border-amber-500/30">
                            <span>{t('展开全部')}</span>
                            <ChevronDown className="h-3 w-3" />
                          </span>
                        </div>
                      ) : (
                        <div className="space-y-1">
                          <pre className="text-emerald-300 font-bold font-mono text-[11px] leading-relaxed overflow-x-auto whitespace-pre font-sans-none">
                            <code>{formattedCmd}</code>
                          </pre>
                          <div className="flex justify-end pt-1">
                            <span className="flex items-center gap-1 text-[10px] text-slate-400 hover:text-amber-300 font-mono px-1.5 py-0.5 rounded transition-colors">
                              <span>{t('点击折叠单行')}</span>
                              <ChevronRight className="h-3 w-3 -rotate-90" />
                            </span>
                          </div>
                        </div>
                      )}
                    </div>
                  </div>
                )
              }

              const { level, prefix, prefixClass, rest, restClass } = info
              return (
                <div
                  key={seq}
                  data-log-row="normal"
                  style={{ contentVisibility: 'auto', containIntrinsicSize: 'auto 44px' }}
                  className={`flex items-start gap-2 group px-1 py-0.5 rounded transition-colors whitespace-pre ${
                    level === 'error'
                      ? 'bg-red-950/40 border-l-2 border-red-500/80 hover:bg-red-950/60'
                      : 'hover:bg-slate-800/30'
                  }`}
                >
                  {/* 行号：错误行红色以呼应整行强调 */}
                  <span
                    className={`select-none shrink-0 w-8 text-right text-[10px] leading-[1.6] ${
                      level === 'error' ? 'text-red-500/80' : 'text-slate-600'
                    }`}
                  >
                    {idx + 1}
                  </span>
                  {/* 日志内容 */}
                  <span className="break-all whitespace-pre-wrap">
                    {prefix && (
                      <span className={`${prefixClass} mr-1`}>{prefix}</span>
                    )}
                    <span className={restClass}>{rest}</span>
                  </span>
                </div>
              )
            })}
            <div ref={bottomSentinelRef} className="h-px w-full shrink-0" aria-hidden="true" />
          </div>
        )}
      </div>

      {/* 底部状态栏 */}
      <div className="flex items-center justify-between text-[11px] text-muted-foreground px-1 shrink-0">
        <span className="font-mono">
          {follow ? (
            <span className="flex items-center gap-1.5 text-emerald-500">
              <span className="h-1.5 w-1.5 rounded-full bg-emerald-500 animate-pulse" />
              {t('自动滚动已开启')}
            </span>
          ) : (
            <span className="text-slate-500">{t('自动滚动已暂停（向下滚动可恢复）')}</span>
          )}
        </span>
        <span className="font-mono text-slate-600">
          {searchQuery ? `${filteredLogs.length} / ${logEntries.length} ${t('条')}` : `${logEntries.length} ${t('条日志')}`}
        </span>
      </div>
    </div>
  )
}
