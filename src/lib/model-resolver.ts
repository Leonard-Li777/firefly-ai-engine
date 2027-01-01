// @doc-anchor: docs/developer/standards/path-normalization-guideline.md#45-ai-engine-跨端解析与删除域appsfirefly-ai-engine
import { ModelItem, ModelResolution, EngineStatusResponse } from '../api/types'
import { estimateRequiredVRAM } from './model-size-utils'
import { isWindowsPlatform } from './path-utils'

/**
 * 同源原生路径相等比较（遵循 ADR-0022：比较层不做分隔符转换，仅容忍末尾单个分隔符；Windows 下忽略大小写）
 */
function isSameNativePath(a: string, b: string): boolean {
  const stripTrailing = (p: string) =>
    p.length > 1 && (p.endsWith('\\') || p.endsWith('/')) ? p.slice(0, -1) : p
  const na = stripTrailing(a)
  const nb = stripTrailing(b)
  return isWindowsPlatform() ? na.toLowerCase() === nb.toLowerCase() : na === nb
}

/**
 * 虚拟文件系统条目（供前端纯逻辑探测或测试使用）
 */
export interface FileEntry {
  path: string
  isDirectory?: boolean
  size?: number
}

/**
 * 核心模型路径探测算法
 * 1:1 对等移植桌面端 ModelResolver，支持在给定的存储目录和文件列表中寻找匹配的模型与多模态投影器
 */
export class ModelResolver {
  /**
   * 探测模型物理路径
   * @param modelId 模型ID (如 "Qwen/Qwen2.5-1.5B-Instruct-GGUF" 或 "qwen2.5:1.5b")
   * @param baseDir 基础存储目录
   * @param existingFiles 当前目录下的文件完整路径列表（可选，如果提供则无需直接访问磁盘）
   * @param source 模型来源类型 (huggingface / modelscope)
   */
  public static resolve(
    modelId: string,
    baseDir: string,
    existingFiles?: string[] | string,
    source?: string,
    companionMeta?: { draftId?: string; mmproj?: string; dspark?: string }
  ): ModelResolution | null {
    if (!modelId || !baseDir) return null

    // 容错：如果第3个参数传入的是字符串（如 source），自动兼容适配
    let actualFiles: string[] = []
    let actualSource = source
    if (typeof existingFiles === 'string') {
      actualSource = existingFiles
      actualFiles = []
    } else if (Array.isArray(existingFiles)) {
      actualFiles = existingFiles
    }

    // 仅构建内部只读匹配视图（斜杠视图仅用于仓库层级前缀匹配，绝不将改写后的路径返回给调用方，遵循 ADR-0022）
    const normBaseDir = baseDir.replace(/\\/g, '/').replace(/\/$/, '')
    const rawByNormPath = new Map<string, string>()
    const files = actualFiles.map(raw => {
      const norm = raw.replace(/\\/g, '/')
      if (!rawByNormPath.has(norm)) {
        rawByNormPath.set(norm, raw)
      }
      return norm
    })

    const restoreNativeResult = (
      res: Omit<ModelResolution, 'dirType'>,
      dirType: ModelResolution['dirType']
    ): ModelResolution => {
      const nativeModelPath = rawByNormPath.get(res.modelPath) ?? res.modelPath
      const nativeMmprojPath = res.mmprojPath
        ? (rawByNormPath.get(res.mmprojPath) ?? res.mmprojPath)
        : undefined
      const nativeDraftPath = res.draftPath
        ? (rawByNormPath.get(res.draftPath) ?? res.draftPath)
        : undefined
      const lastSepIdx = Math.max(nativeModelPath.lastIndexOf('\\'), nativeModelPath.lastIndexOf('/'))
      const nativeDirPath = lastSepIdx >= 0 ? nativeModelPath.slice(0, lastSepIdx) : res.dirPath
      return {
        modelId: res.modelId,
        modelPath: nativeModelPath,
        mmprojPath: nativeMmprojPath,
        draftPath: nativeDraftPath,
        dirPath: nativeDirPath,
        dirType
      }
    }

    // 生成候选 [repoId, cleanTag] 列表，兼容带冒号及连字符格式的变体
    const candidates: Array<{ repoId: string; cleanTag: string }> = []
    const [rawRepoId, fileTag] = modelId.includes(':') ? modelId.split(':') : [modelId, '']
    candidates.push({ repoId: rawRepoId, cleanTag: (fileTag || '').replace(/^UD-/, '').toLowerCase() })

    if (!modelId.includes(':')) {
      const quantMatch = modelId.match(
        /^(.*)[-_](UD-[A-Za-z0-9_]+|Q[0-9]_[A-Za-z0-9_]+|F16|F32|BF16|Q8_0|Q4_0|Q4_1|Q5_0|Q5_1|IQ[0-9]_[A-Za-z0-9_]+)$/i
      )
      if (quantMatch) {
        const baseRepo = quantMatch[1]
        const tag = quantMatch[2].replace(/^UD-/, '').toLowerCase()
        candidates.push(
          { repoId: `${baseRepo}-GGUF`, cleanTag: tag },
          { repoId: baseRepo, cleanTag: tag }
        )
      }
    }

    for (const { repoId, cleanTag } of candidates) {
      // 1. ModelScope 规范: hub/models/{repoId}/...
      if (!actualSource || actualSource === 'modelscope') {
        const msPrefix = `${normBaseDir}/hub/models/${repoId}`
        const msMatched = files.filter(f => f.startsWith(msPrefix))
        const res = this.findGgufInList(modelId, msMatched, cleanTag)
        if (res) {
          const outRes = restoreNativeResult(res, 'modelscope')
          this.attachCompanionResolution(outRes, baseDir, actualFiles, actualSource, companionMeta)
          return outRes
        }
      }

      // 2. HuggingFace 现代规范: models--{org}--{repo}/snapshots/{hash}/...
      if (!actualSource || actualSource === 'huggingface') {
        const repoDirName = `models--${repoId.replace(/\//g, '--')}`
        const hfPrefix = `${normBaseDir}/${repoDirName}`
        const hfMatched = files.filter(f => f.startsWith(hfPrefix))
        const res = this.findGgufInList(modelId, hfMatched, cleanTag)
        if (res) {
          const outRes = restoreNativeResult(res, 'modern')
          this.attachCompanionResolution(outRes, baseDir, actualFiles, actualSource, companionMeta)
          return outRes
        }

        // 3. Legacy 变体: {org}_{repo} 或 {org}--{repo}
        const legacyPrefixes = [
          `${normBaseDir}/${repoId.replace(/\//g, '_').replace(/:/g, '_')}`,
          `${normBaseDir}/${repoId.replace(/\//g, '--')}`
        ]
        for (const lp of legacyPrefixes) {
          const legMatched = files.filter(f => f.startsWith(lp))
          const legRes = this.findGgufInList(modelId, legMatched, cleanTag)
          if (legRes) {
            const outRes = restoreNativeResult(legRes, 'legacy')
            this.attachCompanionResolution(outRes, baseDir, actualFiles, actualSource, companionMeta)
            return outRes
          }
        }
      }

      // 4. 根目录平铺匹配 (dirType 设为 legacy，与桌面端保持 1:1 一致)
      const rootMatched = files.filter(f => {
        const parent = f.substring(0, f.lastIndexOf('/'))
        return parent === normBaseDir
      })
      const repoShortName = repoId.split('/').pop()?.toLowerCase() || ''
      const effectiveTag = cleanTag || repoShortName
      if (effectiveTag) {
        const rootRes = this.findGgufInList(modelId, rootMatched, effectiveTag)
        if (rootRes) {
          const res = restoreNativeResult(rootRes, 'legacy')
          this.attachCompanionResolution(res, baseDir, actualFiles, actualSource, companionMeta)
          return res
        }
      }
    }

    return null
  }

  /**
   * 跨仓库/分项伴随模型物理路径回溯探测
   */
  private static attachCompanionResolution(
    res: ModelResolution,
    baseDir: string,
    actualFiles: string[],
    actualSource?: string,
    companionMeta?: { draftId?: string; mmproj?: string; dspark?: string }
  ): void {
    if (!companionMeta) return
    if (!res.mmprojPath && companionMeta.mmproj) {
      const mmRes = this.resolve(companionMeta.mmproj, baseDir, actualFiles, actualSource)
      if (mmRes?.modelPath || mmRes?.mmprojPath) {
        res.mmprojPath = mmRes.modelPath || mmRes.mmprojPath
      }
    }
    if (!res.draftPath && (companionMeta.draftId || companionMeta.dspark)) {
      const companionId = companionMeta.draftId || companionMeta.dspark!
      const draftRes = this.resolve(companionId, baseDir, actualFiles, actualSource)
      if (draftRes?.modelPath || draftRes?.draftPath) {
        res.draftPath = draftRes.modelPath || draftRes.draftPath
      }
    }
  }

  /**
   * 从文件名中提取标准化的量化标签（如 q4_k_m, q4km, q4_k_xl, q5_k_xl, ptq1_0, pq2_0, f16 等）
   */
  public static extractQuantTag(name: string): string | null {
    if (!name) return null
    const clean = name.trim().replace(/\.gguf$/i, '')
    // 纯量化标签直接匹配 (如 PTQ1_0, PQ2_0, Q4_K_M, Q4KM, IQ4_XS 等)
    const directMatch = clean.match(/^(?:ud-)?(q[0-9](?:_?k)?(?:_?[smlx0-9]+)?|ptq[0-9]_[0-9]+|pq[0-9]_[0-9]+|iq[0-9]_[0-9a-z_]+|bf16|fp16|f16|f32)$/i)
    if (directMatch) {
      return directMatch[1].toLowerCase()
    }
    const match = name.match(/[-_.](?:ud-)?(q[0-9](?:_?k)?(?:_?[smlx0-9]+)?|ptq[0-9]_[0-9]+|pq[0-9]_[0-9]+|iq[0-9]_[0-9a-z_]+|bf16|fp16|f16|f32)(?:\.gguf|$)/i)
    if (match) {
      return match[1].toLowerCase()
    }
    // 兼容其他形式量化标记如 Q4_K_M, Q4KM
    const fallbackMatch = name.match(/(q[0-9](?:_?k)?(?:_?[smlx0-9]+)?|iq[0-9]_[0-9a-z_]+|bf16|fp16|f16|f32)/i)
    return fallbackMatch ? fallbackMatch[1].toLowerCase() : null
  }

  /**
   * 从候选文件路径列表中寻找符合条件的主模型与多模态投影器
   */
  private static findGgufInList(
    modelId: string,
    filePaths: string[],
    cleanTag: string
  ): Omit<ModelResolution, 'dirType'> | null {
    if (!filePaths || filePaths.length === 0) return null

    const targetNorm = normalizeQuantTag(cleanTag)

    // 寻找主模型文件 (.gguf, 非 mmproj, 严格匹配量化 tag)
    const mainModelPath = filePaths.find(p => {
      const fileName = p.substring(p.lastIndexOf('/') + 1).toLowerCase()
      if (!fileName.endsWith('.gguf') || fileName.includes('mmproj')) {
        return false
      }
      if (!targetNorm) {
        return true
      }
      // 提取文件中的量化 tag 严格比对
      const fileQuant = this.extractQuantTag(fileName)
      if (fileQuant) {
        return normalizeQuantTag(fileQuant) === targetNorm
      }
      // 若未能正则匹配出 quant，则要求完整包含 targetTag 且不与其他常见量化冲突
      return normalizeQuantTag(fileName).includes(targetNorm)
    })

    if (!mainModelPath) return null

    const dirPath = mainModelPath.substring(0, mainModelPath.lastIndexOf('/'))

    // 寻找多模态投影器 (--mmproj)
    const mmprojPath = filePaths.find(p => {
      const fileName = p.substring(p.lastIndexOf('/') + 1).toLowerCase()
      return (
        p.startsWith(dirPath) &&
        fileName.endsWith('.gguf') &&
        fileName.includes('mmproj')
      )
    })

    // 寻找加速草稿模型 (--model-draft / dspark)
    const draftPath = filePaths.find(p => {
      const fileName = p.substring(p.lastIndexOf('/') + 1).toLowerCase()
      return (
        p.startsWith(dirPath) &&
        fileName.endsWith('.gguf') &&
        (fileName.includes('dspark') || fileName.includes('draft')) &&
        !fileName.includes('mmproj')
      )
    })

    return {
      modelId,
      modelPath: mainModelPath,
      mmprojPath: mmprojPath || undefined,
      draftPath: draftPath || undefined,
      dirPath
    }
  }

  /**
   * 检查模型是否可用（主模型落盘即认为可用并可启动，伴随模型未就绪时支持补偿下载）
   */
  public static checkModelFullyDownloaded(
    modelId: string,
    baseDir: string,
    _isMultiModal: boolean = false,
    existingFiles?: string[] | string,
    source?: string
  ): { isDownloaded: boolean; resolution: ModelResolution | null } {
    const resolution = this.resolve(modelId, baseDir, existingFiles, source)
    if (!resolution || !resolution.modelPath) {
      return { isDownloaded: false, resolution: null }
    }

    return { isDownloaded: true, resolution }
  }
}

/**
 * 标准化量化标签（剥离 ud- 前缀，全部小写并去除所有下划线，使得 Q4_K_M 与 Q4KM 互相等价）
 */
export function normalizeQuantTag(tag?: string | null): string {
  if (!tag) return ''
  return tag.replace(/^ud-/i, '').toLowerCase().replace(/_/g, '')
}

export interface StructuredRepoIdentity {
  owner: string
  /** 去除末尾 -gguf 且统一 `-` 的规范化仓库名（完整保留 heretic/uncensored 等变体后缀） */
  repo: string
}

function normalizeRepoSegment(repo: string): string {
  return repo
    .trim()
    .toLowerCase()
    .replace(/_/g, '-')
    .replace(/-gguf$/i, '')
}

/**
 * 从模型 ID（owner/repo[:quant][@source]）或物理路径（hub/models/owner/repo/... 或 models--owner--repo/...）
 * 中提取结构化仓库身份 (owner, repo)。
 * 对于无 owner 的平铺路径、裸文件名或含非法多冒号的标识返回 null，保持对传统目录的向后兼容。
 */
export function extractStructuredRepoIdentity(raw?: string | null): StructuredRepoIdentity | null {
  if (!raw) return null
  const trimmed = raw.trim()
  if (!trimmed) return null

  const withoutSource = trimmed.replace(/@(modelscope|huggingface)$/i, '').trim()
  const norm = withoutSource.replace(/\\/g, '/')

  // 1. ModelScope 标准目录树: .../hub/models/{owner}/{repo}/...
  const msMatch = norm.match(/(?:^|\/)hub\/models\/([^/]+)\/([^/]+)(?:\/|$)/i)
  if (msMatch) {
    const owner = msMatch[1].trim().toLowerCase()
    const repo = normalizeRepoSegment(msMatch[2])
    if (owner && repo) {
      return { owner, repo }
    }
  }

  // 2. HuggingFace 现代缓存目录树: .../models--{owner}--{repo}/...
  const hfMatch = norm.match(/(?:^|\/)models--([^/]+?)--([^/]+)(?:\/|$)/i)
  if (hfMatch) {
    const owner = hfMatch[1].trim().toLowerCase()
    const repo = normalizeRepoSegment(hfMatch[2])
    if (owner && repo) {
      return { owner, repo }
    }
  }

  // 3. 标准模型 ID: owner/repo[:quant]（排除绝对路径、驱动器号路径、多冒号及冒号前缀污染）
  const isAbsOrDrive = norm.startsWith('/') || /^[a-z]:/i.test(norm)
  if (!isAbsOrDrive) {
    const colonIdx = norm.lastIndexOf(':')
    const repoPart =
      colonIdx >= 0 && !norm.slice(colonIdx + 1).includes('/')
        ? norm.slice(0, colonIdx).trim()
        : norm
    if (repoPart.includes(':')) {
      return null
    }
    const segments = repoPart.split('/').filter(Boolean)
    if (segments.length === 2) {
      const owner = segments[0].trim().toLowerCase()
      const repo = normalizeRepoSegment(segments[1])
      if (owner && repo) {
        return { owner, repo }
      }
    }
  }

  return null
}

function extractNormalizedQuantFromIdOrPath(raw?: string | null): string | null {
  if (!raw) return null
  const withoutSource = raw.trim().replace(/@(modelscope|huggingface)$/i, '').trim()
  if (!withoutSource) return null
  const norm = withoutSource.replace(/\\/g, '/')
  const isDrive = /^[a-z]:/i.test(norm)
  if (!isDrive) {
    const colonIdx = norm.lastIndexOf(':')
    if (colonIdx >= 0 && !norm.slice(colonIdx + 1).includes('/')) {
      const suffix = norm.slice(colonIdx + 1).trim()
      if (suffix) {
        const q = ModelResolver.extractQuantTag(suffix)
        if (q) return normalizeQuantTag(q)
      }
    }
  }
  const lastSeg = norm.split('/').pop() || norm
  const q = ModelResolver.extractQuantTag(lastSeg)
  return q ? normalizeQuantTag(q) : null
}

/**
 * 将扫描到的物理模型（或已下载标记）合并至推荐模型底表，确保列表永不丢失。
 * 多策略模糊匹配：量化 tag 归一化（UD- 前缀剥离、下划线归一）、ID 完全相同 / 清除量化后缀的
 * repo ID 相同 / 物理文件路径与文件名包含核心仓库名，且双方量化 tag 齐备时严格一致（禁止跨量化串绑）。
 * 纯函数：推荐底表（语言相关）与扫描结果均由调用方注入，不读取任何全局状态。
 *
 * @param recommendedList 当前语言的官方推荐模型底表
 * @param scanned 扫描到的本地物理模型列表
 */
export function mergeScannedWithRecommended(recommendedList: ModelItem[], scanned: ModelItem[]): ModelItem[] {
  const map = new Map<string, ModelItem>()

  // 1. 填入所有官方推荐模型，并通过多级特征精准匹配扫描到的下载状态
  for (const rec of recommendedList) {
    const recIdClean = rec.id.split(':')[0].toLowerCase()
    const recTail = recIdClean.split('/').pop()?.replace(/-gguf$/i, '') || recIdClean
    const recIdentity = extractStructuredRepoIdentity(rec.id)
    // 推荐模型的量化 tag（标准化去除 UD- 前缀，大小写不敏感，转小写）
    // 优先级策略：
    // 1. 优先使用模型列表的 quant / quantization 字段获取量化参数
    // 2. 若无 quant 字段，从 rec.id 冒号后提取：若为 .gguf 文件名则从中提取标准量化 tag，否则直接作为 tag
    // 3. Fallback：从 rec.id 全名中提取量化标识
    let rawRecTag = rec.quant || (rec as any).quantization || ''
    if (!rawRecTag && rec.id.includes(':')) {
      const tagOrFile = rec.id.split(':')[1]
      if (tagOrFile.toLowerCase().endsWith('.gguf')) {
        rawRecTag = ModelResolver.extractQuantTag(tagOrFile) || ''
      } else {
        rawRecTag = tagOrFile
      }
    }
    if (!rawRecTag) {
      rawRecTag = ModelResolver.extractQuantTag(rec.id) || ''
    }
    const recTag = rawRecTag.replace(/^ud-/i, '').toLowerCase()

    const existing = scanned.find(m => {
      // 必须是已经确认下载就绪的扫描模型条目
      if (!m.isDownloaded && !m.localPath) return false

      // 结构化仓库身份守卫：若推荐项与本地扫描文件均含明确的 owner/repo（如 hub/models/seaeye/LFM3-VL-2B-GGUF
      // 与 LiquidAI/LFM3-VL-2B-GGUF），禁止跨 owner 串绑；非精确同 ID 模糊匹配时亦禁止跨 repo 变体串绑！
      const mIdentity = extractStructuredRepoIdentity(m.localPath) || extractStructuredRepoIdentity(m.id)
      if (recIdentity && mIdentity) {
        if (recIdentity.owner !== mIdentity.owner) {
          return false
        }
        if (m.id.toLowerCase() !== rec.id.toLowerCase() && recIdentity.repo !== mIdentity.repo) {
          return false
        }
      }

      // 提取被扫描模型的量化 tag：以物理文件名实际量化为准，次之从 m.id / m.quant 提取
      const localFileName = m.localPath ? (m.localPath.split(/[\\/]/).pop() || '') : ''
      const fileQuant = localFileName ? ModelResolver.extractQuantTag(localFileName) : null
      let rawMTag = fileQuant || ''
      if (!rawMTag) {
        if (m.id.includes(':')) {
          const mTagOrFile = m.id.split(':')[1]
          rawMTag = mTagOrFile.toLowerCase().endsWith('.gguf')
            ? (ModelResolver.extractQuantTag(mTagOrFile) || '')
            : mTagOrFile
        } else {
          rawMTag = m.quant || (m as any).quantization || ''
        }
      }
      const mTag = rawMTag.replace(/^ud-/i, '').toLowerCase()

      // 策略 D: 推荐模型 ID 中直接指定了物理文件名（以 .gguf 结尾）且与本地文件名完全一致
      if (rec.id.includes(':')) {
        const expectedFile = rec.id.split(':')[1]
        if (expectedFile.toLowerCase().endsWith('.gguf') && localFileName.toLowerCase() === expectedFile.toLowerCase()) {
          return true
        }
      }

      // 若双方均指定了量化 tag，则量化 tag 必须严格一致，禁止跨量化串绑！
      const recTagNorm = normalizeQuantTag(recTag)
      const mTagNorm = normalizeQuantTag(mTag)
      if (recTagNorm && mTagNorm && recTagNorm !== mTagNorm) {
        return false
      }

      // 策略 A: ID 完全相同
      if (m.id === rec.id) return true

      // 策略 B: 清除量化后缀后 repo ID 相同且量化 tag 吻合
      const mIdClean = m.id.split(':')[0].toLowerCase()
      if (mIdClean === recIdClean) {
        return recTagNorm ? recTagNorm === mTagNorm : true
      }

      // 策略 C: 物理文件路径（或文件名）包含模型核心仓库名且量化 tag 吻合（兼容 `-`/`_`/`.` 分隔符差异，如 `-i1` vs `.i1`）
      const localPathNorm = (m.localPath || '').replace(/\\/g, '/').toLowerCase()
      const localPathSepNorm = localPathNorm.replace(/[_.]/g, '-')
      const localFileNameLower = localFileName.toLowerCase()
      const localFileNameNoExt = localFileNameLower.replace(/\.gguf$/, '')
      const localFileNameSepNorm = localFileNameNoExt.replace(/[_.]/g, '-')
      const recTailClean = recTail.replace(/_/g, '-')
      const recTailUnder = recTail.replace(/-/g, '_')
      const recTailNoGguf = recTail.replace(/-gguf$/, '')
      const recTailSepNorm = recTailNoGguf.replace(/[_.]/g, '-')
      const matchesRepo =
        (localPathNorm && (
          localPathNorm.includes(recTail) ||
          localPathNorm.includes(recTailClean) ||
          localPathNorm.includes(recTailUnder) ||
          localPathNorm.includes(recIdClean) ||
          (recTailSepNorm.length > 0 && localPathSepNorm.includes(recTailSepNorm))
        )) ||
        localFileNameLower.includes(recTail) ||
        localFileNameNoExt.includes(recTailNoGguf) ||
        (recTailSepNorm.length > 0 && localFileNameSepNorm.includes(recTailSepNorm))

      if (matchesRepo) {
        return recTagNorm ? recTagNorm === mTagNorm : true
      }

      return false
    })

    const isDownloaded = existing ? Boolean(existing.isDownloaded) : false
    const recKey = `${rec.id}@${rec.source || 'default'}`
    map.set(recKey, {
      ...rec,
      isDownloaded,
      localPath: existing?.localPath,
      mmprojLocalPath: existing?.mmprojLocalPath || (existing as any)?.mmproj_local_path,
      draftLocalPath: existing?.draftLocalPath || (existing as any)?.draft_local_path,
      sha256: existing?.sha256 || rec.sha256
    })
  }

  // 2. 填入用户显式添加的自定义模型（custom: true），保证用户自定义模型进入底表；
  //    未被第 1 步官方底表认领且非用户显式配置的纯物理扫描文件（!item.custom）坚决丢弃，严禁按物理文件列表伪造为模型！
  for (const item of scanned) {
    if (!item.custom) {
      continue
    }

    const localFileName = item.localPath ? (item.localPath.split(/[\\/]/).pop() || '') : ''
    // 严格过滤：投影模型（mmproj）永远只是辅助投影器，绝不能作为独立的主模型添加到模型列表
    if (
      item.id.toLowerCase().includes('mmproj') ||
      item.name.toLowerCase().includes('mmproj') ||
      localFileName.toLowerCase().includes('mmproj')
    ) {
      continue
    }

    const enriched: ModelItem = {
      ...item,
      mmprojLocalPath: item.mmprojLocalPath || (item as any).mmproj_local_path,
      draftLocalPath: item.draftLocalPath || (item as any).draft_local_path,
      vramNeededGB:
        item.vramNeededGB ??
        (item.fileSize > 0 ? estimateRequiredVRAM(formatFileSizeToSizeStr(item.fileSize)) : undefined)
    }
    const isAlreadyMapped = Array.from(map.values()).some(m => {
      if (m.id === enriched.id && (m.source || 'default') === (enriched.source || 'default')) return true
      if (
        enriched.localPath &&
        m.localPath &&
        isSameNativePath(m.localPath, enriched.localPath)
      ) {
        return true
      }
      return false
    })
    if (!isAlreadyMapped) {
      map.set(`${enriched.id}@${enriched.source || 'default'}`, enriched)
    }
  }

  return Array.from(map.values())
}

/**
 * 将字节数转换为体积字符串（如 "558MB", "1.56GB"），供 estimateRequiredVRAM 解析
 */
function formatFileSizeToSizeStr(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)}GB`
  }
  return `${Math.round(bytes / (1024 * 1024))}MB`
}

export interface DisplayModelResolutionOptions {
  engineStatus?: EngineStatusResponse | null
  models?: ModelItem[]
  activeModelKey?: string | null
  activeLanguageModelKey?: string | null
  activeEmbeddingModelKey?: string | null
}

export interface DisplayModelResult {
  modelItem: ModelItem | null
  modelName: string | null
  sourceType: 'running' | 'active_language' | 'active_embedding' | 'fallback' | 'none'
}

/**
 * 归一化模型标识为纯字母数字主干。
 * - 去扩展名 `.gguf`
 * - 去仓库名中的 `-gguf` 片段（`dealignai/X-GGUF:Q4_K_M` → `X:Q4_K_M`）
 * - 去全部分隔符（`-` `_` `.` `:` 等）
 *
 * 用途：引擎 `current_model` 上报的是物理路径（`...\MiniCPM-V-4.7-1B-CRACK-Q4_K_M.gguf`），
 * 而列表条目 id 是仓库量化标识（`dealignai/MiniCPM-V-4.7-1B-CRACK-GGUF:Q4_K_M`），
 * 二者归一化后主干相同（`minicpmv471bcrackq4km`），可在 localPath 缺失时仍对齐同一模型。
 */
function normalizeModelToken(raw: string): string {
  return raw
    .toLowerCase()
    .replace(/\.gguf$/i, '')
    .replace(/-gguf(?![a-z0-9])/g, '')
    .replace(/[^a-z0-9]/g, '')
}

/**
 * 判断列表条目是否就是引擎当前运行 / 激活的模型。
 *
 * 引擎 `current_model` 可能是 GGUF 完整路径、模型 ID 或 `id@source`，而列表条目的 `localPath`
 * 也可能因合并失配而缺失，因此按三级降级匹配：
 * 1. 标识严格相等（name / id / id@source）
 * 2. 忽略组织前缀的末段互含
 * 3. localPath 与 target 互含（含去扩展名的文件名）
 * 4. 兜底：物理文件名主干与模型 ID 末段主干归一化后相等
 *
 * 说明：此函数被 `resolveDisplayModel`、引擎 store 的 `activeModelKey` 反查、
 * 以及模型列表行级「已启动」判定共用，保证首页 / Footer / 模型页三处口径一致。
 */
export function matchEngineModel(model: ModelItem, target: string | null | undefined): boolean {
  if (!target) return false
  if (model.id === target) return true
  if (`${model.id}@${model.source}` === target) return true

  // 显式 @source 冲突守卫：若 target 明确指定了来源且与 model.source 不同，禁止跨源误判
  const targetSourceMatch = target.trim().match(/@(modelscope|huggingface)$/i)
  if (
    targetSourceMatch &&
    model.source &&
    targetSourceMatch[1].toLowerCase() !== model.source.toLowerCase()
  ) {
    return false
  }

  // 结构化仓库身份守卫：若双方均含明确的 owner/repo（例如 seaeye/LFM3-VL-2B-GGUF 与 LiquidAI/LFM3-VL-2B-GGUF），
  // 禁止跨 owner 或跨变体仓库误判为同一运行中模型（与 mergeScannedWithRecommended 保持 localPath 优先）
  const modelIdentity =
    extractStructuredRepoIdentity(model.localPath) || extractStructuredRepoIdentity(model.id)
  const targetIdentity = extractStructuredRepoIdentity(target)
  if (modelIdentity && targetIdentity) {
    if (modelIdentity.owner !== targetIdentity.owner || modelIdentity.repo !== targetIdentity.repo) {
      return false
    }
  }

  // 跨量化隔离守卫：若双方均含明确的量化标签且不一致（如 Q8_0 vs Q4_K_M），禁止误判为同一运行中模型
  const modelQuant =
    extractNormalizedQuantFromIdOrPath(model.localPath) ||
    extractNormalizedQuantFromIdOrPath(model.id) ||
    (model.quant ? normalizeQuantTag(model.quant) : null) ||
    (model.quantization ? normalizeQuantTag(model.quantization) : null)
  const targetQuant = extractNormalizedQuantFromIdOrPath(target)
  if (modelQuant && targetQuant && modelQuant !== targetQuant) {
    return false
  }

  if (model.name === target) return true

  // 兼容忽略组织前缀（仅在无结构化 owner/repo 冲突时生效）
  const targetBase = target.replace(/\\/g, '/').split('/').pop()?.toLowerCase() || ''
  const idBase = model.id.replace(/\\/g, '/').split('/').pop()?.toLowerCase() || ''
  if (targetBase && idBase && (targetBase === idBase || targetBase.includes(idBase) || idBase.includes(targetBase))) {
    return true
  }

  if (model.localPath) {
    if (isSameNativePath(model.localPath, target)) return true
    const a = model.localPath.toLowerCase()
    const b = target.toLowerCase()
    const targetIsPath = target.includes('/') || target.includes('\\')
    const targetIsFsPath =
      /^(?:[a-z]:[\\/]|\/|\\\\)/i.test(target.trim()) ||
      (targetIsPath && /\.gguf$/i.test(target.trim()))
    if (a === b || a.includes(b) || b.includes(a)) return true
    // 若两侧均为物理文件路径且路径不同，直接判定为不同文件，严禁落入下方裸文件名 stem 兜底造成跨目录串台
    if (targetIsFsPath) return false
    // 仅在 target 不是完整路径时允许按文件名兜底，避免不同目录下同名 .gguf 串台
    if (!targetIsPath) {
      const fileName = model.localPath.replace(/\\/g, '/').split('/').pop()?.replace(/\.gguf$/i, '').toLowerCase()
      if (fileName && (b.includes(fileName) || fileName.includes(b))) return true
    }
  }

  // 兜底：物理文件名主干与模型 ID 末段主干相等（覆盖 localPath 缺失、target 为路径或 repo:quant 的场景）。
  // 长度门槛 6 防止过短主干（如 wemm）在长路径中产生误命中。
  const targetFileName = target.replace(/\\/g, '/').split('/').pop() || ''
  const targetStem = normalizeModelToken(targetFileName)
  const idStem = normalizeModelToken(idBase)
  if (targetStem.length >= 6 && idStem.length >= 6 && targetStem === idStem) return true

  return false
}

/**
 * 解析当前界面应展示的模型与友好名称
 * 严格遵循优先级规则：
 * 启动模型 (Running Model, 仅实际运行态) > 激活模型 (Active Models: 语言模型 > Embedding模型) > 兜底可用模型
 */
export function resolveDisplayModel(options: DisplayModelResolutionOptions): DisplayModelResult {
  const {
    engineStatus,
    models = [],
    activeModelKey,
    activeLanguageModelKey,
    activeEmbeddingModelKey
  } = options

  const safeModels = Array.isArray(models) ? models : []
  const rawStatus = engineStatus?.status || 'stopped'
  const isRunningOrStarting = rawStatus === 'ready' || rawStatus === 'starting'

  const matchModel = matchEngineModel

  // ──────────────────────────────────────────────────────────
  // 优先级 1：启动模型（Running Model）
  // 严格约束：仅在引擎服务处于实际运行态 (ready/starting) 且有明确运行中模型时生效，
  // 服务停止态绝不使用残留的 current_model 或 activeModelKey。
  // ──────────────────────────────────────────────────────────
  if (isRunningOrStarting) {
    if (engineStatus?.current_model) {
      const matched = safeModels.find(m => matchModel(m, engineStatus.current_model!))
      if (matched) {
        return { modelItem: matched, modelName: matched.name, sourceType: 'running' }
      }
      const displayName =
        engineStatus.current_model_name ||
        engineStatus.current_model.replace(/\\/g, '/').split('/').pop()?.replace(/\.gguf$/i, '')
      return { modelItem: null, modelName: displayName || null, sourceType: 'running' }
    }
    if (activeModelKey) {
      const matched = safeModels.find(m => `${m.id}@${m.source}` === activeModelKey || m.id === activeModelKey)
      if (matched) {
        return { modelItem: matched, modelName: matched.name, sourceType: 'running' }
      }
    }
  }

  // ──────────────────────────────────────────────────────────
  // 优先级 2：激活模型 - 主语言模型 (Active Language Model)
  // ──────────────────────────────────────────────────────────
  if (activeLanguageModelKey) {
    const matched = safeModels.find(
      m => !m.isEmbedding && (`${m.id}@${m.source}` === activeLanguageModelKey || m.id === activeLanguageModelKey)
    )
    if (matched) {
      return { modelItem: matched, modelName: matched.name, sourceType: 'active_language' }
    }
  }
  if (engineStatus?.active_language_model) {
    const target = engineStatus.active_language_model
    const matched = safeModels.find(
      m => !m.isEmbedding && (`${m.id}@${m.source}` === target || m.id === target || matchModel(m, target))
    )
    if (matched) {
      return { modelItem: matched, modelName: matched.name, sourceType: 'active_language' }
    }
  }

  // ──────────────────────────────────────────────────────────
  // 优先级 3：激活模型 - 嵌入向量模型 (Active Embedding Model)
  // ──────────────────────────────────────────────────────────
  if (activeEmbeddingModelKey) {
    const matched = safeModels.find(
      m => m.isEmbedding && (`${m.id}@${m.source}` === activeEmbeddingModelKey || m.id === activeEmbeddingModelKey)
    )
    if (matched) {
      return { modelItem: matched, modelName: matched.name, sourceType: 'active_embedding' }
    }
  }
  if (engineStatus?.active_embedding_model) {
    const target = engineStatus.active_embedding_model
    const matched = safeModels.find(
      m => m.isEmbedding && (`${m.id}@${m.source}` === target || m.id === target || matchModel(m, target))
    )
    if (matched) {
      return { modelItem: matched, modelName: matched.name, sourceType: 'active_embedding' }
    }
  }

  // ──────────────────────────────────────────────────────────
  // 优先级 4：兜底已下载可用模型 (语言模型 > 嵌入模型)
  // ──────────────────────────────────────────────────────────
  const downloadedLang = safeModels.find(m => m.isDownloaded && !m.isEmbedding)
  if (downloadedLang) {
    return { modelItem: downloadedLang, modelName: downloadedLang.name, sourceType: 'fallback' }
  }
  const downloadedEmb = safeModels.find(m => m.isDownloaded && m.isEmbedding)
  if (downloadedEmb) {
    return { modelItem: downloadedEmb, modelName: downloadedEmb.name, sourceType: 'fallback' }
  }

  return { modelItem: null, modelName: null, sourceType: 'none' }
}
