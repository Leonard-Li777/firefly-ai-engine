import { Profiler } from 'react'
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('../../../hooks/use-window-visibility', () => ({
  useWindowVisibility: () => true
}))

import {
  EngineLogsView,
  LOG_BUFFER_CAPACITY,
  filterParsedLogs,
  logLineParser,
  type ParsedLogEntry
} from '../engine-logs-view'
import { setEngineApiClient } from '../../../api/provider'
import type { IEngineApiClient } from '../../../api/client'
import type { EngineLogsQueryOptions, EngineLogsResponse } from '../../../api/types'

const BIG_INT_EPOCH = '1734630000123456789'

describe('EngineLogsView 增量拉取、单次预解析与原生 content-visibility（Ticket 08）', () => {
  beforeEach(() => {
    vi.useRealTimers()
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
    setEngineApiClient(null)
  })

  it('大整数字符串 epoch 在多次轮询间保持精确透传不误触发 reset，空增量更新 lastSeqRef 且跳过 setState，reset: true 全量替换', async () => {
    vi.useFakeTimers()

    const calls: EngineLogsQueryOptions[] = []
    const responses: EngineLogsResponse[] = [
      // 第 1 次首拉：sinceSeq=0，返回 2 条日志与大整数字符串 epoch
      {
        logs: ['[stdout] init line 1', '[stdout] init line 2'],
        entries: [
          { seq: 1, line: '[stdout] init line 1' },
          { seq: 2, line: '[stdout] init line 2' }
        ],
        next_seq: 2,
        epoch: BIG_INT_EPOCH,
        reset: false
      },
      // 第 2 次轮询：空增量但 next_seq 推进至 42，必须同步 lastSeqRef=42 且跳过 setState
      {
        logs: [],
        entries: [],
        next_seq: 42,
        epoch: BIG_INT_EPOCH,
        reset: false
      },
      // 第 3 次轮询：验证携带 sinceSeq=42 与完整大整数字符串 epoch，再触发 reset: true 全量替换
      {
        logs: ['[stdout] after reset line'],
        entries: [{ seq: 1, line: '[stdout] after reset line' }],
        next_seq: 1,
        epoch: '1734630000123456790',
        reset: true
      }
    ]

    let callIdx = 0
    const fakeClient = {
      getEngineLogs: vi.fn(async (opts?: EngineLogsQueryOptions) => {
        calls.push(opts ?? {})
        const idx = Math.min(callIdx, responses.length - 1)
        callIdx += 1
        return responses[idx]
      }),
      clearEngineLogs: vi.fn().mockResolvedValue({ success: true })
    } as unknown as IEngineApiClient
    setEngineApiClient(fakeClient)

    let renderCount = 0
    render(
      <Profiler
        id="engine-logs-view"
        onRender={() => {
          renderCount += 1
        }}
      >
        <EngineLogsView />
      </Profiler>
    )

    // 第 1 次首拉完成
    await act(async () => {
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(calls[0]).toEqual({ sinceSeq: 0 })
    expect(screen.getByText(/init line 1/)).toBeTruthy()
    expect(screen.getByText(/init line 2/)).toBeTruthy()

    const rendersAfterFirstPoll = renderCount

    // 推进 2s 执行第 2 次空增量轮询
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000)
    })
    expect(calls[1]).toEqual({ sinceSeq: 2, sinceEpoch: BIG_INT_EPOCH })
    // 空增量响应不触发任何 setState（零额外重渲染）
    expect(renderCount).toBe(rendersAfterFirstPoll)
    // 原有两条日志保留，未误触发 reset
    expect(screen.getByText(/init line 1/)).toBeTruthy()

    // 推进 2s 执行第 3 次轮询：验证携带了空增量更新后的 lastSeqRef=42，并处理 reset: true
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000)
    })
    expect(calls[2]).toEqual({ sinceSeq: 42, sinceEpoch: BIG_INT_EPOCH })
    expect(screen.queryByText(/init line 1/)).toBeNull()
    expect(screen.getByText(/after reset line/)).toBeTruthy()
  })

  it('2,000 行日志下变更筛选条件时 colorize 新增调用 = 0、筛选重算耗时 ≤ 16ms，且 [cmd] 卡片展开态切换为 content-visibility: visible', async () => {
    const colorizeSpy = vi.spyOn(logLineParser, 'colorize')

    const entries = Array.from({ length: LOG_BUFFER_CAPACITY }, (_, i) => {
      if (i === 0) {
        return {
          seq: 1,
          line: '[cmd] "llama-server.exe" --port 38400 --ctx-size 4096 --n-gpu-layers 24'
        }
      }
      if (i % 50 === 0) {
        return { seq: i + 1, line: `[stderr] error occurred at step ${i}` }
      }
      if (i % 30 === 0) {
        return { seq: i + 1, line: `[stdout] warning slow token ${i}` }
      }
      return { seq: i + 1, line: `[stdout] normal log line ${i}` }
    })

    const fakeClient = {
      getEngineLogs: vi.fn().mockResolvedValue({
        logs: entries.map(e => e.line),
        entries,
        next_seq: LOG_BUFFER_CAPACITY,
        epoch: BIG_INT_EPOCH,
        reset: false
      }),
      clearEngineLogs: vi.fn().mockResolvedValue({ success: true })
    } as unknown as IEngineApiClient
    setEngineApiClient(fakeClient)

    const { container } = render(<EngineLogsView />)

    await waitFor(() => {
      expect(container.querySelector('[data-log-row="cmd"]')).toBeTruthy()
    })

    // 2,000 条日志每条仅预解析 1 次
    const callsAfterInitialLoad = colorizeSpy.mock.calls.length
    expect(callsAfterInitialLoad).toBe(LOG_BUFFER_CAPACITY)

    // 校验 [cmd] 卡片折叠态为 content-visibility: auto，点击展开后切换为 visible 且支持多行折行
    const cmdCard = container.querySelector('[data-log-row="cmd"]') as HTMLElement
    expect(cmdCard.style.contentVisibility).toBe('auto')

    fireEvent.click(screen.getByText('展开全部'))
    expect(cmdCard.style.contentVisibility).toBe('visible')
    expect(cmdCard.querySelector('pre code')?.textContent).toContain('--port 38400')

    // 变更级别筛选（全部 -> 仅错误 -> 仅警告 -> 全部），验证 colorize 新增调用 = 0
    const errorFilterBtn = screen.getByRole('button', { name: /错误/ })
    const warnFilterBtn = screen.getByRole('button', { name: /警告/ })

    fireEvent.click(errorFilterBtn)
    fireEvent.click(warnFilterBtn)
    fireEvent.click(screen.getByRole('button', { name: '全部' }))

    expect(colorizeSpy.mock.calls.length).toBe(callsAfterInitialLoad)

    // 实测 2,000 行预解析缓冲的筛选重算耗时 ≤ 16ms（剥离 jsdom DOM 销毁开销）
    const parsedBuffer: ParsedLogEntry[] = entries.map(e => ({
      seq: e.seq,
      line: e.line,
      info: logLineParser.colorize(e.line),
      lowerText: e.line.toLowerCase()
    }))
    const t0 = performance.now()
    const errorOnly = filterParsedLogs(parsedBuffer, '', 'error')
    const keywordMatched = filterParsedLogs(parsedBuffer, 'warning slow', 'warn')
    const elapsedMs = performance.now() - t0

    expect(errorOnly.length).toBeGreaterThan(0)
    expect(keywordMatched.length).toBeGreaterThan(0)
    expect(elapsedMs).toBeLessThanOrEqual(16)
  })
})
