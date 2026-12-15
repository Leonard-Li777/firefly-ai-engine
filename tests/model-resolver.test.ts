import { describe, it, expect } from 'vitest'
import {
  ModelResolver,
  mergeScannedWithRecommended,
  resolveDisplayModel,
  matchEngineModel
} from '../src/lib/model-resolver'
import { unifiedModelManager } from '../src/lib/unified-model-manager'
import type { ModelItem } from '../src/api/types'

describe('ModelResolver 路径探测算法 (1:1 移植)', () => {
  const baseDir = 'D:/AI_Models'

  it('能够根据现代 HuggingFace 缓存结构探测到主模型与多模态投影器', () => {
    const existingFiles = [
      'D:/AI_Models/models--Qwen--Qwen2-VL-2B-Instruct-GGUF/snapshots/123456/qwen2-vl-2b-instruct-q4_k_m.gguf',
      'D:/AI_Models/models--Qwen--Qwen2-VL-2B-Instruct-GGUF/snapshots/123456/mmproj-qwen2-vl-2b-instruct-f16.gguf',
      'D:/AI_Models/models--Qwen--Qwen2-VL-2B-Instruct-GGUF/snapshots/123456/README.md'
    ]

    const result = ModelResolver.resolve(
      'Qwen/Qwen2-VL-2B-Instruct-GGUF',
      baseDir,
      existingFiles,
      'huggingface'
    )

    expect(result).not.toBeNull()
    expect(result?.dirType).toBe('modern')
    expect(result?.modelPath).toBe(
      'D:/AI_Models/models--Qwen--Qwen2-VL-2B-Instruct-GGUF/snapshots/123456/qwen2-vl-2b-instruct-q4_k_m.gguf'
    )
    expect(result?.mmprojPath).toBe(
      'D:/AI_Models/models--Qwen--Qwen2-VL-2B-Instruct-GGUF/snapshots/123456/mmproj-qwen2-vl-2b-instruct-f16.gguf'
    )
  })

  it('能够根据 ModelScope 目录规范正确探测 hub/models 结构', () => {
    const existingFiles = [
      'D:/AI_Models/hub/models/Qwen/Qwen2.5-1.5B-Instruct-GGUF/qwen2.5-1.5b-instruct-q4_k_m.gguf'
    ]

    const result = ModelResolver.resolve(
      'Qwen/Qwen2.5-1.5B-Instruct-GGUF',
      baseDir,
      existingFiles,
      'modelscope'
    )

    expect(result).not.toBeNull()
    expect(result?.dirType).toBe('modelscope')
    expect(result?.modelPath).toBe(
      'D:/AI_Models/hub/models/Qwen/Qwen2.5-1.5B-Instruct-GGUF/qwen2.5-1.5b-instruct-q4_k_m.gguf'
    )
    expect(result?.mmprojPath).toBeUndefined()
  })

  it('支持根目录扁平化 GGUF 模型探测', () => {
    const existingFiles = [
      'D:/AI_Models/qwen2.5-1.5b-instruct-q4_k_m.gguf'
    ]

    const result = ModelResolver.resolve(
      'qwen2.5-1.5b-instruct-q4_k_m',
      baseDir,
      existingFiles
    )

    expect(result).not.toBeNull()
    expect(result?.dirType).toBe('legacy')
    expect(result?.modelPath).toBe('D:/AI_Models/qwen2.5-1.5b-instruct-q4_k_m.gguf')
  })

  it('当目录中不存在匹配文件时返回 null', () => {
    const existingFiles = [
      'D:/AI_Models/other-model.gguf'
    ]

    const result = ModelResolver.resolve(
      'NonExistent/Model-GGUF',
      baseDir,
      existingFiles
    )

    expect(result).toBeNull()
  })

  it('ADR-0022 路径同源纪律：传入 Windows 原生反斜杠路径时，返回结果必须原样保留反斜杠而不被改写为正斜杠', () => {
    const winBaseDir = 'C:\\Users\\demo\\models'
    const winModelPath =
      'C:\\Users\\demo\\models\\hub\\models\\Qwen\\Qwen2-VL-2B-Instruct-GGUF\\qwen2-vl-2b-instruct-q4_k_m.gguf'
    const winMmprojPath =
      'C:\\Users\\demo\\models\\hub\\models\\Qwen\\Qwen2-VL-2B-Instruct-GGUF\\mmproj-qwen2-vl-2b-instruct-f16.gguf'
    const winDraftPath =
      'C:\\Users\\demo\\models\\hub\\models\\Qwen\\Qwen2-VL-2B-Instruct-GGUF\\qwen2-vl-draft-q4_k_m.gguf'

    const result = ModelResolver.resolve(
      'Qwen/Qwen2-VL-2B-Instruct-GGUF',
      winBaseDir,
      [winModelPath, winMmprojPath, winDraftPath],
      'modelscope'
    )

    expect(result).not.toBeNull()
    expect(result?.dirType).toBe('modelscope')
    expect(result?.modelPath).toBe(winModelPath)
    expect(result?.mmprojPath).toBe(winMmprojPath)
    expect(result?.draftPath).toBe(winDraftPath)
    expect(result?.dirPath).toBe('C:\\Users\\demo\\models\\hub\\models\\Qwen\\Qwen2-VL-2B-Instruct-GGUF')
    expect(result?.modelPath.includes('/')).toBe(false)
  })
})

// ─── mergeScannedWithRecommended 匹配启发式 ────────────────

function makeModel(overrides: Partial<ModelItem>): ModelItem {
  return {
    id: 'Test/Model-GGUF',
    name: 'Test Model',
    source: 'modelscope',
    quant: 'q4_k_m',
    fileSize: 1000,
    params: '2B',
    description: '',
    isDownloaded: false,
    ...overrides
  } as ModelItem
}

describe('mergeScannedWithRecommended 推荐底表合并', () => {
  it('量化 tag 归一化：UD- 前缀与大小写差异不阻断匹配（策略 A）', () => {
    const recommended = [makeModel({ id: 'Test/Model-GGUF:UD-Q4_K_M', quant: '' })]
    const scanned = [
      makeModel({ id: 'Test/Model-GGUF:q4_k_m', isDownloaded: true, localPath: 'D:/M/model-ud-q4_k_m.gguf' })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].isDownloaded).toBe(true)
    expect(merged[0].localPath).toBe('D:/M/model-ud-q4_k_m.gguf')
  })

  it('禁止跨量化串绑：量化 tag 不同的扫描模型不得标记为已下载', () => {
    const recommended = [makeModel({ id: 'Test/Model-GGUF:q4_k_m', quant: 'q4_k_m' })]
    const scanned = [
      makeModel({ id: 'Test/Model-GGUF', isDownloaded: true, localPath: 'D:/M/model-q8_0.gguf' })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].isDownloaded).toBe(false)
  })

  it('策略 B：清除量化后缀的 repo ID 相同且量化吻合时匹配', () => {
    const recommended = [makeModel({ id: 'Test/Model-GGUF:q5_k_xl', quant: '' })]
    const scanned = [
      makeModel({ id: 'test/model-gguf', isDownloaded: true, localPath: 'D:/M/Model-q5_k_xl.gguf' })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].isDownloaded).toBe(true)
  })

  it('策略 C：文件名包含核心仓库名且量化吻合时匹配', () => {
    const recommended = [makeModel({ id: 'Qwen/Qwen2.5-1.5B-Instruct-GGUF:q4_k_m', quant: '' })]
    const scanned = [
      makeModel({ id: 'local-scan-xyz', isDownloaded: true, localPath: 'D:/M/qwen2.5-1.5b-instruct-q4_k_m.gguf' })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].id).toBe('Qwen/Qwen2.5-1.5B-Instruct-GGUF:q4_k_m')
    expect(merged[0].isDownloaded).toBe(true)
  })

  it('未下载的扫描条目不参与匹配，推荐项保持未下载', () => {
    const recommended = [makeModel({ id: 'Test/Model-GGUF:q4_k_m' })]
    const scanned = [
      makeModel({ id: 'Test/Model-GGUF:q4_k_m', isDownloaded: false, localPath: undefined })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].isDownloaded).toBe(false)
  })

  it('本地独有模型（custom: true）不被丢弃，追加到合并结果尾部', () => {
    const recommended = [makeModel({ id: 'Test/Model-GGUF:q4_k_m' })]
    const scanned = [
      makeModel({ id: 'MyCustom/local-only', name: 'Local Only', isDownloaded: true, localPath: 'D:/M/local-only.gguf', custom: true })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged.length).toBe(2)
    expect(merged[1].id).toBe('MyCustom/local-only')
  })

  it('推荐模型缺失时 sha256 从扫描结果回填', () => {
    const recommended = [makeModel({ id: 'Test/Model-GGUF:q4_k_m', sha256: 'rec-sha' })]
    const scanned = [
      makeModel({ id: 'Test/Model-GGUF:q4_k_m', isDownloaded: true, localPath: 'D:/M/m-q4_k_m.gguf', sha256: 'scan-sha' })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].sha256).toBe('scan-sha')
  })

  it('如果当前模型 isMultiModal: false，即使同目录探测到投影模型，resolveModelPaths 也不返回 mmprojFile 且 isMultiModal 保持 false', () => {
    unifiedModelManager.setModelBaseDir('D:/AI_Models')

    // MNN/MNN-Pocket-0.3B-GGUF:Q4_1 在 model_zh-CN.json 中明确为 isMultiModal: false
    const paths = unifiedModelManager.resolveModelPaths('MNN/MNN-Pocket-0.3B-GGUF:Q4_1')
    expect(paths.isMultiModal).toBe(false)
    expect(paths.mmprojFile).toBeUndefined()
  })

  it('策略 D 与量化优先：Bonsai 2 模型 ID 为 repo:filename.gguf 格式且带 quantization 时，正确匹配本地扫描文件', () => {
    const recommended = [
      makeModel({
        id: 'prism-ml/Ternary-Bonsai-2-27B-gguf:Ternary-Bonsai-2-27B-PTQ1_0.gguf',
        name: 'Bonsai 2 ternary 27B（超级压缩）',
        quant: 'PTQ1_0'
      })
    ]
    const scanned = [
      makeModel({
        id: 'Ternary-Bonsai-2-27B-PTQ1_0',
        name: 'Ternary-Bonsai-2-27B-PTQ1_0',
        quant: 'PTQ1_0',
        isDownloaded: true,
        localPath: 'C:/Users/test/AppData/Roaming/com.firefly.ai-engine/models/hub/models/prism-ml/Ternary-Bonsai-2-27B-gguf/Ternary-Bonsai-2-27B-PTQ1_0.gguf'
      })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged[0].isDownloaded).toBe(true)
    expect(merged[0].localPath).toBe('C:/Users/test/AppData/Roaming/com.firefly.ai-engine/models/hub/models/prism-ml/Ternary-Bonsai-2-27B-gguf/Ternary-Bonsai-2-27B-PTQ1_0.gguf')
  })

  it('策略 C 与紧凑量化（Q4KM vs Q4_K_M）：MiniCPM5 1B 越狱模型根据磁盘真实目录与量化归一化正确识别已下载状态', () => {
    const recommended = [
      makeModel({
        id: 'zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM',
        name: 'MiniCPM5 1B（较好•越狱）',
        quant: 'Q4KM'
      })
    ]
    const scanned = [
      makeModel({
        id: 'minicpm5_1b_heretic_q4km',
        name: 'minicpm5_1b_heretic_q4km',
        quant: 'Q4_K_M',
        isDownloaded: true,
        localPath: 'C:/Users/lilun/AppData/Roaming/com.firefly.ai-engine/models/hub/models/zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF/minicpm5_1b_heretic_q4km.gguf'
      })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged.length).toBe(1)
    expect(merged[0].id).toBe('zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM')
    expect(merged[0].isDownloaded).toBe(true)
    expect(merged[0].localPath).toBe('C:/Users/lilun/AppData/Roaming/com.firefly.ai-engine/models/hub/models/zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF/minicpm5_1b_heretic_q4km.gguf')
  })

  it('仅扫描到但未在官方推荐底表中且未标记 custom: true 的孤儿磁盘文件会被丢弃，不伪造为模型条目', () => {
    const recommended = [
      makeModel({
        id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
        name: 'Qwen 3.5 0.8B'
      })
    ]
    const scanned = [
      makeModel({
        id: 'some_random_downloaded_file',
        name: 'some_random_downloaded_file',
        isDownloaded: true,
        localPath: 'D:/AI_Models/some_random_downloaded_file.gguf',
        custom: false
      })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    // 孤儿物理文件绝不能作为模型进入最终列表
    expect(merged.length).toBe(1)
    expect(merged[0].id).toBe('unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL')
    expect(merged.find(m => m.id === 'some_random_downloaded_file')).toBeUndefined()
  })

  it('标记 custom: true 的用户自定义模型条目即使不在推荐底表中也能正确保留并进入合并列表', () => {
    const recommended = [
      makeModel({
        id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
        name: 'Qwen 3.5 0.8B'
      })
    ]
    const scanned = [
      makeModel({
        id: 'HauhauCS/Qwen3.8-27B-Uncensored-GGUF',
        name: 'Qwen 3.8 27B Uncensored',
        isDownloaded: true,
        localPath: 'D:/AI_Models/qwen3.8_27b.gguf',
        custom: true
      })
    ]

    const merged = mergeScannedWithRecommended(recommended, scanned)

    expect(merged.length).toBe(2)
    const custom = merged.find(m => m.id === 'HauhauCS/Qwen3.8-27B-Uncensored-GGUF')
    expect(custom).toBeDefined()
    expect(custom?.custom).toBe(true)
    expect(custom?.isDownloaded).toBe(true)
  })
})

describe('resolveDisplayModel 界面模型优先级算法', () => {
  const qwenModel = makeModel({
    id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
    name: 'Qwen 3.5 0.8B (轻量识图)',
    source: 'modelscope',
    isDownloaded: true
  })

  const miniCpmModel = makeModel({
    id: 'zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM',
    name: 'MiniCPM5 1B（较好•越狱）',
    source: 'modelscope',
    isDownloaded: true
  })

  const wemmModel = makeModel({
    id: 'Tongyi/WeMM-Embedding-2B-gguf:Q4_K_M',
    name: 'WeMM-Embedding 2B',
    source: 'modelscope',
    isEmbedding: true,
    isDownloaded: true
  })

  const allModels = [qwenModel, miniCpmModel, wemmModel]

  it('服务未运行 (stopped) 且激活了 MiniCPM5 时，即使残留 activeModelKey 为 Qwen，也必须优先展示激活语言模型 MiniCPM5 1B（较好•越狱）', () => {
    const res = resolveDisplayModel({
      engineStatus: {
        status: 'stopped',
        active_backend: 'vulkan',
        current_model: null,
        active_language_model: 'zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM@modelscope',
        models_dir: 'D:/AI_Models',
        vram_usage_mb: 0,
        port: 38400,
        hardware: {} as any
      },
      models: allModels,
      activeModelKey: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL@modelscope', // 之前残留的旧值
      activeLanguageModelKey: 'zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM@modelscope',
      activeEmbeddingModelKey: null
    })

    expect(res.modelName).toBe('MiniCPM5 1B（较好•越狱）')
    expect(res.sourceType).toBe('active_language')
    expect(res.modelItem?.id).toBe('zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM')
  })

  it('服务处于运行态 (ready) 且跑的是 Qwen 时，必须优先展示启动模型 (Running Model)', () => {
    const res = resolveDisplayModel({
      engineStatus: {
        status: 'ready',
        active_backend: 'cuda',
        current_model: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
        current_model_name: 'Qwen 3.5 0.8B (轻量识图)',
        active_language_model: 'zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM@modelscope',
        models_dir: 'D:/AI_Models',
        vram_usage_mb: 1000,
        port: 38400,
        hardware: {} as any
      },
      models: allModels,
      activeModelKey: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL@modelscope',
      activeLanguageModelKey: 'zensignGG/MiniCPM5-1B-Claude-Opus-Fable5-V2-Thinking-heretic-GGUF:Q4KM@modelscope'
    })

    expect(res.modelName).toBe('Qwen 3.5 0.8B (轻量识图)')
    expect(res.sourceType).toBe('running')
  })

  it('未运行且无激活语言模型，但有激活嵌入模型时，展示嵌入模型', () => {
    const res = resolveDisplayModel({
      engineStatus: {
        status: 'stopped',
        active_backend: 'vulkan',
        current_model: null,
        active_language_model: null,
        active_embedding_model: 'Tongyi/WeMM-Embedding-2B-gguf:Q4_K_M@modelscope',
        models_dir: 'D:/AI_Models',
        vram_usage_mb: 0,
        port: 38400,
        hardware: {} as any
      },
      models: allModels,
      activeModelKey: null,
      activeLanguageModelKey: null,
      activeEmbeddingModelKey: 'Tongyi/WeMM-Embedding-2B-gguf:Q4_K_M@modelscope'
    })

    expect(res.modelName).toBe('WeMM-Embedding 2B')
    expect(res.sourceType).toBe('active_embedding')
  })
})

describe('matchEngineModel 引擎运行模型对齐（模型页「已启动」判定）', () => {
  // 回归场景：引擎 current_model 上报物理路径，而合并后的列表条目丢失 localPath，
  // 旧实现（只看 name/id/localPath）必然失配 ⇒ activeModelKey 恒为 null ⇒
  // 首页 / Footer 靠 active_language_model 兜底显示「已启动」，模型列表却仍显示「激活并启动」。
  const crackModel = makeModel({
    id: 'dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M',
    name: 'MiniCPM-V 4.7 1B（识图小钢炮•越狱）',
    source: 'modelscope',
    isDownloaded: true,
    localPath: undefined
  })

  const runningPath =
    'D:\\llm\\hub\\models\\dealignai\\MiniCPM-V-4.7-1B-CRACK-GGUF\\MiniCPM-V-4.7-1B-CRACK-Q4_K_M.gguf'

  it('current_model 为物理路径且条目 localPath 缺失时，按文件名主干归一化仍能命中', () => {
    expect(matchEngineModel(crackModel, runningPath)).toBe(true)
  })

  it('current_model 为 id@source 或裸 id 时命中', () => {
    expect(matchEngineModel(crackModel, 'dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M@modelscope')).toBe(true)
    expect(matchEngineModel(crackModel, 'dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M')).toBe(true)
  })

  it('不同量化的同名模型不得误判为运行中', () => {
    const q4kmModel = makeModel({
      id: 'dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M',
      isDownloaded: true
    })
    const runningQ4ksPath =
      'D:\\llm\\hub\\models\\dealignai\\MiniCPM-V-4.7-1B-CRACK-GGUF\\MiniCPM-V-4.7-1B-CRACK-Q4_K_S.gguf'
    expect(matchEngineModel(q4kmModel, runningQ4ksPath)).toBe(false)
  })

  it('空 current_model 一律不命中（服务停止态不得残留运行标记）', () => {
    expect(matchEngineModel(crackModel, null)).toBe(false)
    expect(matchEngineModel(crackModel, '')).toBe(false)
  })

  it('resolveDisplayModel 在同一场景下应返回 running，与模型列表判定保持同源', () => {
    const res = resolveDisplayModel({
      engineStatus: {
        status: 'ready',
        active_backend: 'cuda134',
        current_model: runningPath,
        active_language_model: 'dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M@modelscope',
        models_dir: 'D:\\llm',
        vram_usage_mb: 1000,
        port: 38400,
        hardware: {} as any
      },
      models: [crackModel],
      // activeModelKey 反查失败的典型形态：null
      activeModelKey: null,
      activeLanguageModelKey: 'dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M@modelscope'
    })

    expect(res.sourceType).toBe('running')
    expect(res.modelItem?.id).toBe('dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M')
  })
})
