import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  REGION_CACHE_STORAGE_KEY,
  __resetRegionDetectionForTest,
  useEngineStore
} from '../engine-store'
import { regionDetector, type RegionDetectionResult } from '../../lib/region-detector'

const CN_RESULT: RegionDetectionResult = {
  region: 'cn',
  latencyMs: 32,
  activeMirror: {
    modelscope: 'https://modelscope.cn',
    huggingface: 'https://hf-mirror.com',
    githubRelease: 'https://ghproxy.cn'
  },
  timestamp: Date.now()
}

const GLOBAL_RESULT: RegionDetectionResult = {
  region: 'global',
  latencyMs: 48,
  activeMirror: {
    modelscope: 'https://modelscope.cn',
    huggingface: 'https://huggingface.co',
    githubRelease: 'https://github.com'
  },
  timestamp: Date.now()
}

describe('ensureRegionDetected 区域探测按需门控', () => {
  beforeEach(() => {
    vi.useRealTimers()
    localStorage.clear()
    __resetRegionDetectionForTest()
    useEngineStore.setState({ regionInfo: null })
  })

  afterEach(() => {
    vi.restoreAllMocks()
    vi.useRealTimers()
    localStorage.clear()
    __resetRegionDetectionForTest()
  })

  it('并发调用共享单次飞行中探测（singleflight），成功后写入 24h localStorage 缓存', async () => {
    let resolveDetect!: (val: RegionDetectionResult) => void
    const detectSpy = vi.spyOn(regionDetector, 'detect').mockImplementation(
      () =>
        new Promise<RegionDetectionResult>(resolve => {
          resolveDetect = resolve
        })
    )

    const p1 = useEngineStore.getState().ensureRegionDetected()
    const p2 = useEngineStore.getState().ensureRegionDetected()
    expect(detectSpy).toHaveBeenCalledTimes(1)

    resolveDetect(CN_RESULT)
    const [r1, r2] = await Promise.all([p1, p2])
    expect(r1).toEqual(CN_RESULT)
    expect(r2).toEqual(CN_RESULT)
    expect(useEngineStore.getState().regionInfo).toEqual(CN_RESULT)

    // 验证已写入 localStorage 且重启内存后命中缓存不再发网
    const cachedRaw = localStorage.getItem(REGION_CACHE_STORAGE_KEY)
    expect(cachedRaw).toBeTruthy()
    __resetRegionDetectionForTest()
    useEngineStore.setState({ regionInfo: null })

    const r3 = await useEngineStore.getState().ensureRegionDetected()
    expect(r3).toEqual(CN_RESULT)
    expect(detectSpy).toHaveBeenCalledTimes(1)
  })

  it('探测失败时不缓存 rejected Promise，后续调用可重新探测成功', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const detectSpy = vi
      .spyOn(regionDetector, 'detect')
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValueOnce(GLOBAL_RESULT)

    const first = await useEngineStore.getState().ensureRegionDetected()
    expect(first).toEqual(regionDetector.getLastResult())
    expect(warnSpy).toHaveBeenCalled()

    // 再次调用必须重新发起探测，不应卡死在失败态
    const second = await useEngineStore.getState().ensureRegionDetected()
    expect(second).toEqual(GLOBAL_RESULT)
    expect(detectSpy).toHaveBeenCalledTimes(2)
  })

  it('3s 超时后 fail-open 放行并告警，且逐出飞行中 Promise 允许后续重试', async () => {
    vi.useFakeTimers()
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const detectSpy = vi
      .spyOn(regionDetector, 'detect')
      .mockImplementationOnce(() => new Promise<RegionDetectionResult>(() => {}))
      .mockResolvedValueOnce(CN_RESULT)

    const pending = useEngineStore.getState().ensureRegionDetected()
    await vi.advanceTimersByTimeAsync(3100)
    const timedOutResult = await pending

    expect(timedOutResult?.region).toBe(regionDetector.getLastResult().region)
    expect(timedOutResult?.activeMirror).toEqual(regionDetector.getLastResult().activeMirror)
    expect(warnSpy).toHaveBeenCalled()

    // 超时后再次调用可重新发起探测
    vi.useRealTimers()
    const retryResult = await useEngineStore.getState().ensureRegionDetected()
    expect(retryResult).toEqual(CN_RESULT)
    expect(detectSpy).toHaveBeenCalledTimes(2)
  })
})
