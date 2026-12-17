'use strict'

/**
 * 将 WeMM 双自包含 Server（Vulkan 通用版 + CUDA 多架构版）同步上传至 Cloudflare R2
 *
 * 路径规划：
 * 1. firefly-resources/wemm-{embed,video}-server-<ver>-win32-x64.zip  ← 对应 index.json 主键（Vulkan 通用包）
 * 2. wemm-servers/<ver>/wemm-{embed,video}-server-<ver>-win32-{vulkan,cuda}-x64.zip ← 全后端归档
 * 3. wemm-servers/latest.json ← 供引擎按 GPU 型号自动选型（NVIDIA 优先 cuda，其他独显选 vulkan）
 */

const fs = require('fs')
const path = require('path')
const crypto = require('crypto')

const RESOURCE_IDS = ['wemm-embed-server', 'wemm-video-server']
const BACKENDS = ['vulkan', 'cuda']
const DEFAULT_SERVER_API = 1
const DEFAULT_CUDA_META = {
  cudaVersion: '12.6.3',
  minDriver: '528.33',
  computeCapability: { min: '7.5', max: '9.0' }
}
const DEFAULT_MODELS_LOCK_PATH = path.resolve(__dirname, 'wemm-models.lock.json')

function log(msg) {
  console.log(`[wemm-publish-r2] ${msg}`)
}

function sha256Buffer(buf) {
  return crypto.createHash('sha256').update(buf).digest('hex').toLowerCase()
}

function sha256File(filePath) {
  return sha256Buffer(fs.readFileSync(filePath))
}

/**
 * 解析 ZIP Central Directory 计算解压后总字节数（零外部依赖）；
 * 非 ZIP 占位文件（如单测）安全回退至 `compressedSize * 2`。
 */
function readZipUnpackedSize(filePath, compressedSize) {
  try {
    const buf = fs.readFileSync(filePath)
    if (buf.length < 22) return compressedSize * 2
    // 从末尾逆向定位 EOCD 签名 0x06054b50
    const searchStart = Math.max(0, buf.length - 65557)
    let eocdPos = -1
    for (let i = buf.length - 22; i >= searchStart; i--) {
      if (buf.readUInt32LE(i) === 0x06054b50) {
        eocdPos = i
        break
      }
    }
    if (eocdPos < 0) return compressedSize * 2
    const cdSize = buf.readUInt32LE(eocdPos + 12)
    const cdOffset = buf.readUInt32LE(eocdPos + 16)
    if (cdOffset + cdSize > buf.length) return compressedSize * 2
    let pos = cdOffset
    const end = cdOffset + cdSize
    let total = 0
    while (pos + 46 <= end) {
      if (buf.readUInt32LE(pos) !== 0x02014b50) break
      const uncompSize = buf.readUInt32LE(pos + 24)
      const nameLen = buf.readUInt16LE(pos + 28)
      const extraLen = buf.readUInt16LE(pos + 30)
      const commentLen = buf.readUInt16LE(pos + 32)
      total += uncompSize
      pos += 46 + nameLen + extraLen + commentLen
    }
    return total > 0 ? total : compressedSize * 2
  } catch {
    return compressedSize * 2
  }
}

function loadModelsLockAsset(lockFilePath = DEFAULT_MODELS_LOCK_PATH) {
  const rawBuf = fs.readFileSync(lockFilePath)
  const parsed = JSON.parse(rawBuf.toString('utf8'))
  if (parsed.schemaVersion !== 1 || !parsed.models?.av_embed || !parsed.models?.av_video) {
    throw new Error(`非法的 wemm-models.lock.json 格式: ${lockFilePath}`)
  }
  const sha256 = sha256Buffer(rawBuf)
  const sha8 = sha256.slice(0, 8)
  return {
    rawBuf,
    sha256,
    fileName: `wemm-models.${sha8}.lock.json`,
    r2Key: `wemm-servers/wemm-models.${sha8}.lock.json`
  }
}

function parseArgs(argv) {
  const out = { dryRun: false, force: false }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--dry-run') out.dryRun = true
    else if (a === '--force') out.force = true
    else if (a === '--version' || a === '--tag') out.version = argv[++i]
    else if (a === '--min-engine-version') out.minEngineVersion = argv[++i]
    else if (a === '--models-lock') out.modelsLockPath = path.resolve(argv[++i])
    else if (a === '--dir') out.dir = path.resolve(argv[++i])
    else if (a === '--fr') out.frDir = path.resolve(argv[++i])
  }
  return out
}

function buildLatestManifest({
  version,
  entries,
  modelsLock,
  minEngineVersion,
  cdnBase = 'https://download.iocn.cn'
}) {
  const base = cdnBase.replace(/\/+$/, '')
  const servers = {}
  for (const rid of RESOURCE_IDS) {
    servers[rid] = {}
    for (const backend of BACKENDS) {
      const item = entries.find(e => e.resourceId === rid && e.backend === backend)
      if (!item) continue
      const entry = {
        name: item.fileName,
        serverApi: item.serverApi ?? DEFAULT_SERVER_API,
        size: item.size,
        unpackedSize: item.unpackedSize ?? item.size * 2,
        sha256: item.sha256,
        url: `${base}/wemm-servers/${version}/${item.fileName}`
      }
      if (backend === 'cuda') {
        entry.cudaVersion = item.cudaVersion ?? DEFAULT_CUDA_META.cudaVersion
        entry.minDriver = item.minDriver ?? DEFAULT_CUDA_META.minDriver
        entry.computeCapability = item.computeCapability ?? { ...DEFAULT_CUDA_META.computeCapability }
      }
      servers[rid][`win32-x64-${backend}`] = entry
    }
  }
  const resolvedModelsLock = modelsLock || (() => {
    const loaded = loadModelsLockAsset(DEFAULT_MODELS_LOCK_PATH)
    return {
      url: `${base}/${loaded.r2Key}`,
      sha256: loaded.sha256
    }
  })()
  const manifest = {
    schemaVersion: 1,
    version,
    ...(minEngineVersion ? { minEngineVersion } : {}),
    updatedAt: new Date().toISOString(),
    notes: 'WeMM 双自包含 Server 运行时 R2 清单；GGUF 模型权重走 Desktop file-download-service 的 HuggingFace/ModelScope 通道。',
    modelsLock: resolvedModelsLock,
    servers
  }
  return manifest
}

async function main(argv = process.argv.slice(2)) {
  const opts = parseArgs(argv)
  const version = opts.version || process.env.WEMM_VERSION
  if (!version) throw new Error('必须通过 --version 指定版本号')

  const artifactsDir = opts.dir || path.resolve(process.cwd(), 'dist/wemm')
  const frDir =
    opts.frDir ||
    process.env.UNISOURCE_REPO_DIR ||
    path.resolve(__dirname, '../../firefly-resources')

  const r2 = require(path.join(frDir, 'lib/r2'))
  if (!opts.dryRun && !r2.isConfigured()) {
    throw new Error('Cloudflare R2 环境变量未配置（R2_ACCESS_KEY_ID / R2_SECRET_ACCESS_KEY / R2_BUCKET_NAME / R2_ACCOUNT_ID）')
  }

  const entries = []
  for (const rid of RESOURCE_IDS) {
    for (const backend of BACKENDS) {
      const fileName = `${rid}-${version}-win32-${backend}-x64.zip`
      const localPath = path.join(artifactsDir, fileName)
      if (!fs.existsSync(localPath)) {
        if (backend === 'vulkan') {
          throw new Error(`缺失必选 Vulkan 主包: ${localPath}`)
        }
        log(`提示：未发现可选包 ${fileName}，跳过`)
        continue
      }
      const stat = fs.statSync(localPath)
      const sha256 = sha256File(localPath)
      const unpackedSize = readZipUnpackedSize(localPath, stat.size)
      entries.push({
        resourceId: rid,
        backend,
        fileName,
        localPath,
        size: stat.size,
        unpackedSize,
        sha256
      })
    }
  }

  for (const item of entries) {
    if (opts.dryRun) {
      log(`[dry-run] 将上传 wemm-servers/${version}/${item.fileName} (${item.size} B)`)
      if (item.backend === 'vulkan') {
        log(
          `[dry-run] 将同步主键 firefly-resources/${item.resourceId}-${version}-win32-x64.zip`
        )
      }
      continue
    }

    await r2.uploadAsset({
      localPath: item.localPath,
      name: item.fileName,
      targetPrefix: `wemm-servers/${version}`,
      force: opts.force,
      sha256: item.sha256
    })
    log(`↑ R2 wemm-servers/${version}/${item.fileName}`)

    // 同步 Vulkan 主包到 firefly-resources/ 标准命名，供 verify-index-integrity.yml 与消费端统一核验
    if (item.backend === 'vulkan') {
      const canonicalName = `${item.resourceId}-${version}-win32-x64.zip`
      await r2.uploadAsset({
        localPath: item.localPath,
        name: canonicalName,
        targetPrefix: 'firefly-resources',
        force: opts.force,
        sha256: item.sha256
      })
      log(`↑ R2 firefly-resources/${canonicalName}`)
    }
  }

  const lockAsset = loadModelsLockAsset(opts.modelsLockPath || DEFAULT_MODELS_LOCK_PATH)
  const cdnBase = 'https://download.iocn.cn'
  const modelsLockRef = {
    url: `${cdnBase}/${lockAsset.r2Key}`,
    sha256: lockAsset.sha256
  }

  if (!opts.dryRun) {
    await r2.putObject(lockAsset.r2Key, lockAsset.rawBuf, {
      cacheControl: 'public, max-age=31536000, immutable',
      contentType: 'application/json; charset=utf-8'
    })
    log(`↑ R2 ${lockAsset.r2Key} (immutable)`)
  } else {
    log(`[dry-run] 将上传不可变模型锁文件 ${lockAsset.r2Key} (sha256=${lockAsset.sha256})`)
  }

  const latestManifest = buildLatestManifest({
    version,
    entries,
    modelsLock: modelsLockRef,
    minEngineVersion: opts.minEngineVersion,
    cdnBase
  })
  if (!opts.dryRun) {
    await r2.putObject(
      'wemm-servers/latest.json',
      Buffer.from(JSON.stringify(latestManifest, null, 2) + '\n', 'utf8'),
      {
        cacheControl: 'public, max-age=60',
        contentType: 'application/json; charset=utf-8'
      }
    )
    log('↑ R2 wemm-servers/latest.json 已更新')
  } else {
    log('[dry-run] latest.json 预览:\n' + JSON.stringify(latestManifest, null, 2))
  }

  return latestManifest
}

if (require.main === module) {
  main().catch(err => {
    console.error(`[wemm-publish-r2] 执行失败: ${err.message}`)
    process.exit(1)
  })
}

module.exports = { main, buildLatestManifest, parseArgs, loadModelsLockAsset, readZipUnpackedSize }
