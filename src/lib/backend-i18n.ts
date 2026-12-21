/**
 * Rust 引擎后端受控码 → UI 静态多语言文案翻译层
 *
 * 严格遵循构建期静态提取铁律：
 * - 后端 Rust（api.rs / process_guard.rs / driver_compliance.rs / custom_model.rs / engine/mod.rs）
 *   仅下发受控码（code + params）或 `[I18N:CODE|key=val]` 编码串，不向 UI 硬编码自然语言中文；
 * - 本文件全部使用静态 `t('...')` 字面量映射，严禁 `t(变量)`。
 */

import { t } from '../languages'
import type { DowngradeInfo, EngineItem } from '../api/types'

/**
 * 将后端内部标识格式化为用户可读文案
 * （API/配置/目录契约仍保持 `cuda134` 以兼容旧客户端与清单，仅展示层转义为 `cuda13.4`）
 */
export function formatBackendLabel(backend?: string | null): string {
  if (!backend) return ''
  const trimmed = backend.trim()
  const lower = trimmed.toLowerCase()
  if (lower === 'cuda134' || lower === 'cuda13') {
    return trimmed === trimmed.toUpperCase() ? 'CUDA13.4' : 'cuda13.4'
  }
  return trimmed
}

/**
 * 兜底替换透传文案中可能残留的独立 `cuda134` 标识为 `cuda13.4`（保留原大小写）
 */
function sanitizeBackendTokens(text: string): string {
  if (!text) return ''
  return text.replace(/\bcuda134\b/gi, match =>
    match === match.toUpperCase() ? 'CUDA13.4' : 'cuda13.4'
  )
}

/**
 * 格式化引擎显示名称（对含中文后缀的后端做 UI 侧本地化，纯英文品牌名如 CUDA/Metal 原样保留）
 */
export function formatEngineDisplayName(item: Pick<EngineItem, 'backend' | 'name' | 'nameCode'>): string {
  const code = item.nameCode || item.backend
  switch (code) {
    case 'cpu-avx':
      return t('CPU (AVX 兼容)')
    case 'cpu-noavx':
      return t('CPU (SSE4.2 兜底)')
    case 'vulkan_generic':
      return t('Vulkan (GPU通用)')
    default:
      return item.name
  }
}

/**
 * 格式化引擎适配类型徽标文案
 */
export function formatEngineMatchText(
  item: Pick<EngineItem, 'matchCode' | 'matchType' | 'matchText'>
): string {
  switch (item.matchCode) {
    case 'best_latest':
      return t('最新最佳')
    case 'best':
      return t('最佳匹配')
    case 'compliant':
      return t('正确适配')
    case 'compatible':
      return t('兼容模式')
    case 'fallback':
      return t('保底')
    default:
      break
  }

  // 兜底：按 matchType 强类型枚举映射
  switch (item.matchType) {
    case 'best':
      return t('最佳匹配')
    case 'compatible':
      return t('兼容模式')
    case 'fallback':
      return t('保底')
    default:
      return item.matchText || ''
  }
}

/**
 * 格式化引擎性能利用说明文案
 */
export function formatEnginePerformance(
  item: Pick<EngineItem, 'performanceCode' | 'performance'>
): string {
  switch (item.performanceCode) {
    case 'metal_100':
      return t('可发挥 GPU 100% 硬件性能（统一内存）')
    case 'cuda13_100':
      return t('可发挥显卡 100% 硬件性能（需最新驱动）')
    case 'cuda12_95':
      return t('可发挥显卡 95% 硬件性能')
    case 'vulkan_70':
      return t('硬件兼容性较好，可发挥显卡 70% 硬件性能')
    case 'hip_100':
      return t('可发挥显卡 100% 硬件性能')
    case 'sycl_80':
      return t('可发挥显卡 80% 硬件性能')
    case 'cpu_avx2':
      return t('无显卡方案，纯 CPU 保底（AVX2 深度优化）')
    case 'cpu_avx':
      return t('无显卡方案，纯 CPU 保底（AVX 兼容模式）')
    case 'cpu_noavx':
      return t('无显卡方案，纯 CPU 保底（SSE4.2 极简兜底）')
    case 'cpu_fallback':
      return t('无显卡方案，纯 CPU 保底')
    default:
      return item.performance || ''
  }
}

/**
 * 格式化下载数据源展示名
 */
export function formatDownloadSource(sourceName?: string): string | undefined {
  if (!sourceName) return undefined
  switch (sourceName) {
    case 'github_official':
      return t('GitHub 官方')
    case 'github_official_connecting':
      return t('GitHub 官方 (连接中...)')
    case 'github_compat':
      return t('GitHub 专属兼容发布')
    case 'github_compat_connecting':
      return t('GitHub 专属兼容发布 (连接中)')
    case 'r2_cn_mirror':
      return t('国内高速镜像 (EdgeOne R2)')
    case 'r2_cn_mirror_connecting':
      return t('国内高速镜像 (EdgeOne R2) (连接中)')
    default:
      return formatBackendMessage(sourceName)
  }
}

/**
 * 格式化下载阶段 / 当前文件名（若为后端阶段码则翻译，若为真实文件名如 .gguf 则原样返回）
 */
export function formatDownloadStage(currentFileName?: string): string | undefined {
  if (!currentFileName) return undefined
  switch (currentFileName) {
    case 'extracting_engine':
      return t('正在解压主引擎组件...')
    case 'downloading_cudart':
      return t('正在下载 CUDA 运行时组件 (cudart)...')
    case 'extracting_cudart':
      return t('正在解压 CUDA 运行时组件...')
    default:
      return formatBackendMessage(currentFileName)
  }
}

/**
 * 格式化硬件自动降级诊断文案
 */
export function formatDowngradeMessage(info?: DowngradeInfo): string {
  if (!info) return ''
  const from = formatBackendLabel(info.from_backend)
  const to = formatBackendLabel(info.to_backend)
  switch (info.reason) {
    case 'driver_outdated':
      return from && to
        ? t(
            'NVIDIA 显卡驱动版本过低，已自动降级至 {to} 引擎运行。建议前往官网更新驱动以启用最高性能 {from} 加速。',
            { from, to }
          )
        : t('目前使用兼容模式，能发挥您显卡70% AI算力，显卡驱动需要升级，才能发挥满血性能')
    case 'oom':
      return t('显存不足（OOM），已自动从 {from} 降级至 {to} 引擎运行。如需更高性能，请减少其他 GPU 占用进程。', {
        from,
        to
      })
    case 'missing_dll':
      return t('缺少 {from} 必要的运行库（DLL/SO），已自动降级至 {to} 引擎。请重新安装对应引擎包。', {
        from,
        to
      })
    case 'illegal_instruction':
      return t('当前 CPU 缺少该引擎所需的高级指令集（如 AVX2），已自动从 {from} 降级至兼容性更好的 {to} 引擎运行。', {
        from,
        to
      })
    case 'startup_failed':
      return t('引擎启动异常，已自动从 {from} 降级至 {to} 引擎运行。', { from, to })
    default:
      return formatBackendMessage(info.message)
  }
}

/**
 * 解析 `[I18N:CODE|k1=v1|k2=v2]` 编码串（Rust 通过 anyhow / String 透传受控消息时使用）
 */
function parseCodedString(raw: string): { code: string; params: Record<string, string> } | null {
  if (!raw.startsWith('[I18N:')) return null
  const closeIdx = raw.indexOf(']')
  if (closeIdx === -1) return null
  const body = raw.slice(6, closeIdx)
  const parts = body.split('|')
  const code = parts[0]?.trim()
  if (!code) return null
  const params: Record<string, string> = {}
  for (let i = 1; i < parts.length; i++) {
    const eq = parts[i].indexOf('=')
    if (eq > 0) {
      const k = parts[i].slice(0, eq).trim()
      const v = parts[i].slice(eq + 1)
      params[k] = v
    }
  }
  const trailing = raw.slice(closeIdx + 1).trim()
  if (trailing && !params.detail) {
    params.detail = trailing
  }
  return { code, params }
}

/**
 * 提取 `[I18N:CODE|...]` 中的受控错误码；非编码串或空值返回 null
 */
export function parseBackendI18nCode(raw?: string | null): string | null {
  return raw ? (parseCodedString(raw)?.code ?? null) : null
}

/**
 * 将后端受控消息码（含参数）或 `[I18N:CODE|...]` 字符串翻译为当前语言文案
 */
export function formatBackendMessage(
  raw?: string | null,
  explicitCode?: string | null,
  explicitParams?: Record<string, string | number | undefined> | null
): string {
  const parsed = !explicitCode && raw ? parseCodedString(raw) : null
  const code = explicitCode || parsed?.code
  const params: Record<string, string> = {}
  if (parsed?.params) {
    Object.assign(params, parsed.params)
  }
  if (explicitParams) {
    for (const [k, v] of Object.entries(explicitParams)) {
      if (v !== undefined) params[k] = String(v)
    }
  }

  if (!code) return sanitizeBackendTokens(raw || '')

  switch (code) {
    // ── 引擎管理 (api.rs) ──
    case 'ENGINE_BACKEND_NOT_INSTALLED':
      return t('未找到计算后端 {backend} 对应的已安装引擎，请先下载安装', {
        backend: formatBackendLabel(params.backend)
      })
    case 'ENGINE_SWITCH_START_FAILED':
      return t('切换引擎后启动服务失败: {detail}', { detail: params.detail || '' })
    case 'ENGINE_SWITCHED_RESTARTED':
      return t('已成功切换并重启至 {backend} 引擎', { backend: formatBackendLabel(params.backend) })
    case 'ENGINE_SWITCHED_PENDING':
      return t('首选引擎已切换为 {backend}，启动服务后生效', { backend: formatBackendLabel(params.backend) })
    case 'ENGINE_DELETE_ACTIVE_FORBIDDEN':
      return t('无法删除当前正在激活运行的引擎，请先切换至其他引擎')
    case 'ENGINE_DIR_NOT_FOUND_FOR_BACKEND':
      return t('未找到计算后端 {backend} 对应的已安装引擎目录', { backend: formatBackendLabel(params.backend) })
    case 'ENGINE_DIR_NOT_EXISTS':
      return t('目标引擎目录不存在')
    case 'ENGINE_DELETE_NON_LLAMA_FORBIDDEN':
      return t('拒绝删除非 llama 引擎目录')
    case 'ENGINE_DELETE_FAILED':
      return t('删除引擎目录失败: {detail}', { detail: params.detail || '' })
    case 'ENGINE_BACKEND_UNSUPPORTED':
      return t('当前系统暂不支持计算引擎后端: {backend}', { backend: formatBackendLabel(params.backend) })
    case 'ENGINE_EXTRACT_FAILED':
      return t('解压部署引擎失败: {detail}', { detail: params.detail || '' })
    case 'ENGINE_EXTRACT_INCOMPLETE':
      return t('引擎解压不完整，未找到可执行程序')
    case 'ENGINE_NOT_INSTALLED_OR_INCOMPATIBLE':
      return t('未检测到已安装或硬件兼容的计算引擎，请先在引擎管理中下载适配引擎包')
    case 'EMBEDDING_MODEL_NOT_FOUND':
      return t('未检测到可用的嵌入向量模型，请先在模型管理中下载 WeMM 或 bge 模型')
    case 'EMBEDDING_WORKER_READY':
      return t('Embedding Worker 启动并就绪')
    case 'LANGUAGE_WORKER_READY':
      return t('Language Worker 启动并就绪')
    case 'SERVICE_STOPPED':
      return t('服务已停止')
    case 'TASK_NOT_FOUND':
      return t('任务不存在')
    case 'CREATE_DIR_FAILED':
      return t('创建目录失败: {detail}', { detail: params.detail || '' })
    case 'WEMM_MODELS_LOCKED':
      return t('当前有模型下载或增强任务正在使用模型目录，请等待完成后再修改')
    case 'WEMM_MIGRATION_CONFLICT':
      return t('当前有推理或增强任务正在运行，暂无法迁移模型目录，请稍后重试')
    case 'INVALID_MODELS_DIR_MIGRATION':
      return t('新的模型目录不能是原目录的上级或子目录，请选择其他位置')
    case 'WEMM_MIGRATION_FAILED':
      return t('模型文件迁移失败，请检查目标磁盘空间与写入权限后重试')
    case 'HARDWARE_DETECT_FAILED':
      return t('硬件探测失败: {detail}', { detail: params.detail || '' })
    case 'HTTP_CLIENT_CREATE_FAILED':
      return t('创建网络客户端失败: {detail}', { detail: params.detail || '' })

    // ── 下载与解压 (api.rs) ──
    case 'DOWNLOAD_CANCELED':
      return t('下载已取消')
    case 'DOWNLOAD_ALL_SOURCES_FAILED':
      return t('全部下载源均尝试失败')
    case 'DOWNLOAD_ATTEMPTS_FAILED':
      return t('尝试失败: {detail}', { detail: params.detail || '' })
    case 'DOWNLOAD_CREATE_MODEL_DIR_FAILED':
      return t('创建模型目录失败: {detail}', { detail: params.detail || '' })
    case 'DOWNLOAD_COMPONENT_MISSING':
      return t('下载组件缺失，模型未能下载。详情：{detail}', { detail: params.detail || '' })
    case 'DOWNLOAD_LAUNCH_TOOL_FAILED':
      return t('启动下载工具失败: {detail}', { detail: params.detail || '' })
    case 'DOWNLOAD_RUNTIME_OUTDATED':
      return t(
        '下载组件异常退出（{detail}），可能是系统运行环境版本过旧导致，请更新软件或安装最新版微软运行库后重试',
        { detail: params.detail || '' }
      )
    case 'DOWNLOAD_PROCESS_ABNORMAL_EXIT':
    case 'DOWNLOAD_REPORTED_FAILURE':
      if (params.source === 'huggingface') {
        return t(
          '模型下载失败，可能是当前高速镜像源存在临时网络波动。建议切换至「ModelScope (中国高速)」查找同类模型重试，或稍后再试。'
        )
      }
      if (params.source === 'modelscope') {
        return t(
          '模型下载失败，可能是 ModelScope 下载源存在临时网络波动。建议切换至「HuggingFace (国际官方)」查找同类模型重试，或稍后再试。'
        )
      }
      return t(
        '模型下载失败，可能是当前下载源存在临时网络波动。建议切换其他下载源查找同类模型重试，或稍后再试。'
      )
    case 'DOWNLOAD_UPSTREAM_UNAVAILABLE':
      if (params.source === 'huggingface') {
        return params.status
          ? t(
              '模型下载失败（HTTP {status}），可能是当前高速镜像源存在临时网络波动。建议切换至「ModelScope (中国高速)」查找同类模型重试，或稍后再试。',
              { status: params.status }
            )
          : t(
              '模型下载失败，可能是当前高速镜像源存在临时网络波动。建议切换至「ModelScope (中国高速)」查找同类模型重试，或稍后再试。'
            )
      }
      if (params.source === 'modelscope') {
        return params.status
          ? t(
              '模型下载失败（HTTP {status}），可能是 ModelScope 下载源存在临时网络波动。建议切换至「HuggingFace (国际官方)」查找同类模型重试，或稍后再试。',
              { status: params.status }
            )
          : t(
              '模型下载失败，可能是 ModelScope 下载源存在临时网络波动。建议切换至「HuggingFace (国际官方)」查找同类模型重试，或稍后再试。'
            )
      }
      return params.status
        ? t(
            '模型下载失败（HTTP {status}），可能是当前下载源存在临时网络波动。建议切换其他下载源查找同类模型重试，或稍后再试。',
            { status: params.status }
          )
        : t(
            '模型下载失败，可能是当前下载源存在临时网络波动。建议切换其他下载源查找同类模型重试，或稍后再试。'
          )
    case 'DOWNLOAD_MODEL_INCOMPLETE':
      return t('主模型文件未完整写入（未找到符合目标量化与命名的 GGUF 文件）')

    // ── 模型管理与自定义模型 (api.rs / custom_model.rs / engine/mod.rs) ──
    case 'MODEL_DIR_NOT_LOCATED':
      return t('无法定位模型目录')
    case 'MODEL_DELETE_REJECTED':
      return t('目标目录不在模型存储目录内或不含模型文件，已拒绝删除')
    case 'CUSTOM_MODEL_NOT_FOUND':
      return t('未找到对应的自定义模型条目')
    case 'CUSTOM_MODEL_URL_EMPTY':
      return t('模型下载地址为空')
    case 'CUSTOM_MODEL_URL_NO_PATH':
      return t('URL 缺少路径部分')
    case 'CUSTOM_MODEL_MODELSCOPE_UNSUPPORTED':
      return t('ModelScope URL 形态不受支持，请使用 /models/组织/仓库/file/view/... 形式')
    case 'CUSTOM_MODEL_HUGGINGFACE_UNSUPPORTED':
      return t('HuggingFace URL 形态不受支持，请使用 /组织/仓库/blob/... 或 /resolve/... 形式')
    case 'CUSTOM_MODEL_HOST_UNSUPPORTED':
      return t('不支持的模型托管站点: {host}', { host: params.host || '' })
    case 'CUSTOM_MODEL_NO_FILE':
      return t('URL 未指向具体模型文件')
    case 'MODEL_FILE_NOT_FOUND_BY_ID':
      return t('未找到模型【{model}】对应的物理文件，请确认是否已下载', {
        model: params.model || ''
      })
    case 'MODEL_NO_GGUF_IN_DIR':
      return t('当前模型存储目录下未检测到任何 GGUF 模型文件，请先在模型管理中下载模型')
    case 'MODEL_PATH_NOT_EXISTS':
      return t('模型文件不存在: {path}，请在模型管理中重新下载', { path: params.path || '' })
    case 'ENGINE_START_TASK_ABORTED':
      return t('引擎启动任务异常终止: {detail}', { detail: params.detail || '' })
    case 'EMBEDDING_MODEL_FILE_NOT_FOUND':
      return t('未找到向量模型【{model}】对应的物理文件', { model: params.model || '' })
    case 'EMBEDDING_MODEL_PATH_NOT_EXISTS':
      return t('向量模型文件不存在: {path}', { path: params.path || '' })
    case 'EMBEDDING_WORKER_START_FAILED':
      return t('Embedding Worker 启动失败: {detail}', {
        detail: formatBackendMessage(params.detail)
      })

    // ── 硬件驱动合规自动降级 (driver_compliance.rs) ──
    case 'DOWNGRADE_DRIVER_OUTDATED':
      return t(
        'NVIDIA 显卡驱动版本过低，已自动降级至 {to} 引擎运行。建议前往官网更新驱动以启用最高性能 {from} 加速。',
        { from: formatBackendLabel(params.from), to: formatBackendLabel(params.to) }
      )
    case 'DOWNGRADE_GPU_OOM':
      return t(
        '显存不足（OOM），已自动从 {from} 降级至 {to} 引擎运行。如需更高性能，请减少其他 GPU 占用进程。',
        { from: formatBackendLabel(params.from), to: formatBackendLabel(params.to) }
      )
    case 'DOWNGRADE_DLL_MISSING':
      return t('缺少 {from} 必要的运行库（DLL/SO），已自动降级至 {to} 引擎。请重新安装对应引擎包。', {
        from: formatBackendLabel(params.from),
        to: formatBackendLabel(params.to)
      })
    case 'DOWNGRADE_CPU_INSTRUCTION':
      return t(
        '当前 CPU 缺少该引擎所需的高级指令集（如 AVX2），已自动从 {from} 降级至兼容性更好的 {to} 引擎运行。',
        { from: formatBackendLabel(params.from), to: formatBackendLabel(params.to) }
      )
    case 'DOWNGRADE_UNKNOWN':
      return t('引擎启动异常，已自动从 {from} 降级至 {to} 引擎运行。', {
        from: formatBackendLabel(params.from),
        to: formatBackendLabel(params.to)
      })

    // ── 进程守护与启动诊断 (process_guard.rs) ──
    case 'GUARD_ILLEGAL_INSTRUCTION':
      return t(
        '当前 CPU 缺少该引擎所需的高级指令集(如 AVX2/AVX)，进程触发非法指令异常(0xC000001D)，已标记并隔离'
      )
    case 'GUARD_VRAM_OOM':
      return t('显存不足（OOM），已自动降级到低算力引擎')
    case 'GUARD_NVIDIA_DRIVER_LOW':
      return t('NVIDIA 驱动版本过低，建议更新驱动以启用 CUDA 加速')
    case 'GUARD_MISSING_DLL':
      return t('缺少必要的运行库文件（DLL），引擎无法启动')
    case 'GUARD_VULKAN_OOM':
      return t('Vulkan 显存分配失败，已自动降级')
    case 'GUARD_STARTUP_EXCEPTION':
      return t('引擎启动异常: {detail}', { detail: params.detail || '' })
    case 'GUARD_RUNTIME_EXIT':
      return t('推理进程运行中意外退出（{detail}），正在尝试自动恢复', {
        detail: params.detail || ''
      })
    case 'GUARD_SPAWN_FAILED':
      return t('启动 llama-server 失败: {detail}', { detail: params.detail || '' })
    case 'GUARD_HEALTH_CLIENT_FAILED':
      return t('构建健康检查客户端失败: {detail}', { detail: params.detail || '' })
    case 'GUARD_STARTUP_TIMEOUT':
      return t('llama-server 启动超时（{secs}秒），端口 {port} 不可达', {
        secs: params.secs || '',
        port: params.port || ''
      })
    case 'GUARD_PROCESS_EXITED':
      return t('llama-server 子进程已退出，端口 {port} 无法就绪', { port: params.port || '' })

    default:
      return sanitizeBackendTokens(raw || '')
  }
}
