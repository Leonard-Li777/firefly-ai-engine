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

function log(msg) {
  console.log(`[wemm-publish-r2] ${msg}`)
}

function sha256File(filePath) {
  const hash = crypto.createHash('sha256')
  hash.update(fs.readFileSync(filePath))
  return hash.digest('hex').toLowerCase()
}

function parseArgs(argv) {
  const out = { dryRun: false, force: false }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--dry-run') out.dryRun = true
    else if (a === '--force') out.force = true
    else if (a === '--version' || a === '--tag') out.version = argv[++i]
    else if (a === '--dir') out.dir = path.resolve(argv[++i])
    else if (a === '--fr') out.frDir = path.resolve(argv[++i])
  }
  return out
}

function buildLatestManifest({ version, entries, cdnBase = 'https://download.iocn.cn' }) {
  const base = cdnBase.replace(/\/+$/, '')
  const servers = {}
  for (const rid of RESOURCE_IDS) {
    servers[rid] = {}
    for (const backend of BACKENDS) {
      const item = entries.find(e => e.resourceId === rid && e.backend === backend)
      if (!item) continue
      servers[rid][`win32-x64-${backend}`] = {
        name: item.fileName,
        size: item.size,
        sha256: item.sha256,
        url: `${base}/wemm-servers/${version}/${item.fileName}`
      }
    }
  }
  return {
    schemaVersion: 1,
    version,
    updatedAt: new Date().toISOString(),
    notes: 'WeMM 双自包含 Server 运行时 R2 清单；GGUF 模型权重走引擎 HuggingFace/ModelScope 下载通道。',
    servers
  }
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
      entries.push({ resourceId: rid, backend, fileName, localPath, size: stat.size, sha256 })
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

  const latestManifest = buildLatestManifest({ version, entries })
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

module.exports = { main, buildLatestManifest, parseArgs }
