import { describe, it, expect } from 'vitest'
import type { ModelItem } from '../../api/types'
import {
  extractStructuredRepoIdentity,
  mergeScannedWithRecommended,
  matchEngineModel,
} from '../model-resolver'

function makeModel(overrides: Partial<ModelItem>): ModelItem {
  return {
    id: 'org/model-GGUF:Q4_K_M',
    name: 'Test Model',
    params: '2B',
    description: '',
    fileSize: 1_000_000_000,
    isDownloaded: false,
    source: 'modelscope',
    quant: 'Q4_K_M',
    ...overrides,
  }
}

describe('extractStructuredRepoIdentity', () => {
  it('extracts owner and normalized repo from ModelScope hub/models paths', () => {
    expect(
      extractStructuredRepoIdentity(
        'D:\\AI\\models\\hub\\models\\seaeye\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf'
      )
    ).toEqual({
      owner: 'seaeye',
      repo: 'lfm3-vl-2b',
    })
  })

  it('extracts owner and normalized repo from HuggingFace models-- cache paths', () => {
    expect(
      extractStructuredRepoIdentity(
        '/Users/dev/models/models--LiquidAI--LFM3-VL-2B-GGUF/snapshots/abc123/LFM3-VL-2B-Q4_K_M.gguf'
      )
    ).toEqual({
      owner: 'liquidai',
      repo: 'lfm3-vl-2b',
    })
  })

  it('extracts owner and normalized repo from standard model IDs while preserving variant suffixes', () => {
    expect(
      extractStructuredRepoIdentity('seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope')
    ).toEqual({
      owner: 'seaeye',
      repo: 'lfm3-vl-2b',
    })

    expect(
      extractStructuredRepoIdentity('mradermacher/MiniCPM5-1B-Uncensored-GGUF:Q4_K_M')
    ).toEqual({
      owner: 'mradermacher',
      repo: 'minicpm5-1b-uncensored',
    })

    // _GGUF 后缀与下划线规范化顺序：先替换 _ 为 - 再剥离 -gguf
    expect(
      extractStructuredRepoIdentity('seaeye/LFM3_VL_2B_GGUF:Q4_K_M')
    ).toEqual({
      owner: 'seaeye',
      repo: 'lfm3-vl-2b',
    })
  })

  it('returns null for flat paths, drive-relative paths, multi-colon inputs, or bare filenames', () => {
    expect(extractStructuredRepoIdentity('D:\\AI\\models\\LFM3-VL-2B-Q4_K_M.gguf')).toBeNull()
    expect(extractStructuredRepoIdentity('C:owner/repo:Q4_K_M')).toBeNull()
    expect(extractStructuredRepoIdentity('\\\\server\\share')).toBeNull()
    expect(extractStructuredRepoIdentity('seaeye/LFM3-VL-2B-GGUF:Q4_K_M:extra')).toBeNull()
    expect(extractStructuredRepoIdentity('foo:owner/repo')).toBeNull()
    expect(extractStructuredRepoIdentity('LFM3-VL-2B-Q4_K_M.gguf')).toBeNull()
    expect(extractStructuredRepoIdentity('')).toBeNull()
    expect(extractStructuredRepoIdentity(null)).toBeNull()
  })
})

describe('mergeScannedWithRecommended - cross-owner isolation', () => {
  const seaeyeRec = makeModel({
    id: 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M',
    name: 'LFM3-VL 2B Heretic（越狱识图）',
    source: 'modelscope',
    quant: 'Q4_K_M',
  })

  const liquidRec = makeModel({
    id: 'LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M',
    name: 'LFM3-VL-2B (轻量识图)',
    source: 'modelscope',
    quant: 'Q4_K_M',
  })

  it('does not let LiquidAI claim seaeye local GGUF when only seaeye is downloaded', () => {
    const seaeyeLocalPath =
      'D:\\Firefly\\models\\hub\\models\\seaeye\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf'

    // Simulates Rust scan_and_merge_models emitting a scanned_only entry with bare filename id
    const scanned: ModelItem[] = [
      makeModel({
        id: 'LFM3-VL-2B-Q4_K_M',
        name: 'LFM3-VL-2B-Q4_K_M',
        isDownloaded: true,
        localPath: seaeyeLocalPath,
        source: 'modelscope',
      }),
    ]

    const merged = mergeScannedWithRecommended([seaeyeRec, liquidRec], scanned)
    const mergedSeaeye = merged.find(m => m.id === seaeyeRec.id)
    const mergedLiquid = merged.find(m => m.id === liquidRec.id)

    expect(mergedSeaeye?.isDownloaded).toBe(true)
    expect(mergedSeaeye?.localPath).toBe(seaeyeLocalPath)

    expect(mergedLiquid?.isDownloaded).toBe(false)
    expect(mergedLiquid?.localPath).toBeUndefined()
  })

  it('keeps distinct variant repos (e.g. -Heretic vs official) isolated under the same owner', () => {
    const officialRec = makeModel({
      id: 'sameorg/Demo-2B-GGUF:Q4_K_M',
      name: 'Demo 2B',
      quant: 'Q4_K_M',
    })
    const hereticRec = makeModel({
      id: 'sameorg/Demo-2B-Heretic-GGUF:Q4_K_M',
      name: 'Demo 2B Heretic',
      quant: 'Q4_K_M',
    })
    const scanned: ModelItem[] = [
      makeModel({
        id: 'Demo-2B-Q4_K_M',
        isDownloaded: true,
        localPath: 'D:\\models\\hub\\models\\sameorg\\Demo-2B-Heretic-GGUF\\Demo-2B-Q4_K_M.gguf',
      }),
    ]

    const merged = mergeScannedWithRecommended([officialRec, hereticRec], scanned)
    expect(merged.find(m => m.id === hereticRec.id)?.isDownloaded).toBe(true)
    expect(merged.find(m => m.id === officialRec.id)?.isDownloaded).toBe(false)
  })

  it('still matches legacy flat-directory GGUF files without owner/repo structure', () => {
    const legacyRec = makeModel({
      id: 'Qwen/Qwen3-1.7B-GGUF:Q4_K_M',
      name: 'Qwen3 1.7B',
      quant: 'Q4_K_M',
    })
    const scanned: ModelItem[] = [
      makeModel({
        id: 'Qwen3-1.7B-Q4_K_M',
        isDownloaded: true,
        localPath: 'D:\\Firefly\\models\\Qwen3-1.7B-Q4_K_M.gguf',
      }),
    ]

    const merged = mergeScannedWithRecommended([legacyRec], scanned)
    expect(merged[0].isDownloaded).toBe(true)
    expect(merged[0].localPath).toBe('D:\\Firefly\\models\\Qwen3-1.7B-Q4_K_M.gguf')
  })
})

describe('matchEngineModel - active / running state isolation', () => {
  const seaeyePath =
    'D:\\Firefly\\models\\hub\\models\\seaeye\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf'
  const liquidPath =
    'D:\\Firefly\\models\\hub\\models\\LiquidAI\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf'

  const seaeyeModel = makeModel({
    id: 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M',
    name: 'LFM3-VL 2B Heretic（越狱识图）',
    source: 'modelscope',
    isDownloaded: true,
    localPath: seaeyePath,
  })

  const liquidModel = makeModel({
    id: 'LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M',
    name: 'LFM3-VL-2B (轻量识图)',
    source: 'modelscope',
    isDownloaded: false,
    localPath: undefined,
  })

  it('matches only seaeye when engine current_model is seaeye physical GGUF path', () => {
    expect(matchEngineModel(seaeyeModel, seaeyePath)).toBe(true)
    expect(matchEngineModel(liquidModel, seaeyePath)).toBe(false)
  })

  it('matches only seaeye even when both owners are downloaded with identical GGUF filenames', () => {
    const liquidDownloaded = { ...liquidModel, isDownloaded: true, localPath: liquidPath }
    expect(matchEngineModel(seaeyeModel, seaeyePath)).toBe(true)
    expect(matchEngineModel(liquidDownloaded, seaeyePath)).toBe(false)
    expect(matchEngineModel(liquidDownloaded, liquidPath)).toBe(true)
    expect(matchEngineModel(seaeyeModel, liquidPath)).toBe(false)
  })

  it('matches only seaeye when target is model ID or id@source', () => {
    expect(matchEngineModel(seaeyeModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M')).toBe(true)
    expect(matchEngineModel(liquidModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M')).toBe(false)
    expect(matchEngineModel(seaeyeModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope')).toBe(true)
    expect(matchEngineModel(liquidModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope')).toBe(false)
  })

  it('rejects cross-source @huggingface vs @modelscope targets for the same owner/repo', () => {
    const hfModel = makeModel({
      id: 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M',
      name: 'LFM3-VL 2B HF',
      source: 'huggingface',
    })
    expect(matchEngineModel(seaeyeModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@huggingface')).toBe(false)
    expect(matchEngineModel(hfModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@modelscope')).toBe(false)
    expect(matchEngineModel(hfModel, 'seaeye/LFM3-VL-2B-GGUF:Q4_K_M@huggingface')).toBe(true)
  })

  it('rejects cross-quant targets for the same owner/repo (e.g. Q8_0 vs Q4_K_M)', () => {
    const q8Model = makeModel({
      id: 'LiquidAI/LFM3-VL-2B-GGUF',
      name: 'LFM3-VL-2B Q8',
      quant: 'Q8_0',
      isDownloaded: true,
      localPath:
        'D:\\Firefly\\models\\hub\\models\\LiquidAI\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q8_0.gguf',
    })
    expect(matchEngineModel(q8Model, 'LiquidAI/LFM3-VL-2B-GGUF:Q4_K_M')).toBe(false)
    expect(matchEngineModel(q8Model, 'LiquidAI/LFM3-VL-2B-GGUF:Q8_0')).toBe(true)
    expect(
      matchEngineModel(
        q8Model,
        'D:\\Firefly\\models\\hub\\models\\LiquidAI\\LFM3-VL-2B-GGUF\\LFM3-VL-2B-Q4_K_M.gguf'
      )
    ).toBe(false)
  })

  it('preserves bare-filename fallback for legacy flat models while blocking different-directory path targets', () => {
    const flatModel = makeModel({
      id: 'Qwen/Qwen3-1.7B-GGUF:Q4_K_M',
      name: 'Qwen3 1.7B',
      isDownloaded: true,
      localPath: 'D:\\Firefly\\models\\Qwen3-1.7B-Q4_K_M.gguf',
    })
    expect(matchEngineModel(flatModel, 'Qwen3-1.7B-Q4_K_M.gguf')).toBe(true)
    expect(
      matchEngineModel(flatModel, 'E:\\OtherDir\\custom\\Qwen3-1.7B-Q4_K_M.gguf')
    ).toBe(false)
  })
})
