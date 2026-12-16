'use strict'

/**
 * 将 WeMM 双自包含 Server（Vulkan 通用版 + CUDA 多架构版）发布至统一资源中心 (firefly-resources)
 *
 * 职责：
 * 1. 扫描构建产物目录，强校验 wemm-embed-server / wemm-video-server 的 Vulkan 与 CUDA zip 资产；
 * 2. 组装标准 schema=1 manifest（win32-x64 主键指向通用 Vulkan 版），写入 manifests/wemm-servers-<version>.json；
 * 3. 调用 firefly-resources/publish-resources.js 发布主资产至 GitHub Release (tag=resources) 并更新 index.json；
 * 4. 将 CUDA 多架构扩展包同步归档至 GitHub Release (tag=resources) 供 NVIDIA 独显优先拉取（R2 由受保护流水线同步）；
 * 5. 提交并推送 index.json 与 manifests 归档（含 3 次 rebase 重试）。
 *
 * 注意：GGUF 模型权重不纳入私仓，走引擎 HuggingFace / ModelScope 下载模式。
 */

const fs = require('fs')
const path = require('path')
const { spawnSync } = require('child_process')

const RESOURCE_IDS = ['wemm-embed-server', 'wemm-video-server']

function log(msg) {
  console.log(`[wemm-publish-unisource] ${msg}`)
}

function parseArgs(argv) {
  const out = { dryRun: false, force: false, skipGit: false }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--dry-run') {
      out.dryRun = true
    } else if (a === '--force' || a === '--overwrite') {
      out.force = true
    } else if (a === '--skip-git') {
      out.skipGit = true
    } else if (a === '--fr') {
      out.frDir = path.resolve(argv[++i])
    } else if (a === '--version' || a === '--tag') {
      out.version = argv[++i]
    } else if (a === '--dir') {
      out.dir = path.resolve(argv[++i])
    }
  }
  return out
}

/**
 * 扫描并分类 WeMM 双 Server 产物（Vulkan 主包 + CUDA 加速包）
 * @param {string} artifactsDir
 * @param {string} version
 */
function discoverWeMMArtifacts(artifactsDir, version) {
  if (!fs.existsSync(artifactsDir)) {
    throw new Error(`构件目录不存在: ${artifactsDir}`)
  }

  const files = fs.readdirSync(artifactsDir)
  const primary = {
    'wemm-embed-server': {},
    'wemm-video-server': {}
  }
  const extraFlavors = []

  for (const file of files) {
    if (!file.toLowerCase().endsWith('.zip')) continue
    const fullPath = path.join(artifactsDir, file)
    if (!fs.statSync(fullPath).isFile() || fs.statSync(fullPath).size <= 0) continue

    for (const rid of RESOURCE_IDS) {
      if (!file.startsWith(`${rid}-${version}-`)) continue
      if (file === `${rid}-${version}-win32-vulkan-x64.zip`) {
        primary[rid]['win32-x64'] = fullPath
      } else if (file === `${rid}-${version}-win32-cuda-x64.zip`) {
        extraFlavors.push({ resourceId: rid, backend: 'cuda', name: file, fullPath })
      }
    }
  }

  for (const rid of RESOURCE_IDS) {
    if (!primary[rid]['win32-x64']) {
      throw new Error(
        `缺失必选主资产: ${rid}-${version}-win32-vulkan-x64.zip (目录: ${artifactsDir})`
      )
    }
  }

  return { primary, extraFlavors }
}

/**
 * 组装 firefly-resources schema=1 清单
 */
function buildWeMMManifest(version, primary) {
  return {
    schema: 1,
    purpose: `WeMM 双自包含 Server ${version} Windows 运行时资产（Vulkan 主键 + CUDA 扩展）`,
    resources: {
      'wemm-embed-server': {
        version,
        ext: 'zip',
        assets: primary['wemm-embed-server']
      },
      'wemm-video-server': {
        version,
        ext: 'zip',
        assets: primary['wemm-video-server']
      }
    }
  }
}

async function main(argv = process.argv.slice(2)) {
  const opts = parseArgs(argv)
  const version = opts.version || process.env.WEMM_VERSION
  if (!version) {
    throw new Error('必须通过 --version 或环境变量 WEMM_VERSION 指定版本号（如 v1.0.0）')
  }

  const frDir =
    opts.frDir ||
    process.env.UNISOURCE_REPO_DIR ||
    path.resolve(__dirname, '../../firefly-resources')
  if (!fs.existsSync(frDir)) {
    throw new Error(`未找到 firefly-resources 目录: ${frDir}`)
  }

  const publishCli = path.join(frDir, 'publish-resources.js')
  if (!fs.existsSync(publishCli)) {
    throw new Error(`未找到发布工具: ${publishCli}`)
  }

  const artifactsDir = opts.dir || path.resolve(process.cwd(), 'dist/all')
  const { primary, extraFlavors } = discoverWeMMArtifacts(artifactsDir, version)

  log(
    `发现主资产: embed=${path.basename(primary['wemm-embed-server']['win32-x64'])}, video=${path.basename(primary['wemm-video-server']['win32-x64'])}`
  )
  if (extraFlavors.length > 0) {
    log(`发现 CUDA 加速扩展包: ${extraFlavors.map(e => e.name).join(', ')}`)
  }

  const manifest = buildWeMMManifest(version, primary)
  const manifestsDir = path.join(frDir, 'manifests')
  fs.mkdirSync(manifestsDir, { recursive: true })
  const manifestPath = path.join(manifestsDir, `wemm-servers-${version}.json`)
  fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + '\n', 'utf8')
  log(`清单已生成: ${manifestPath}`)

  const pubArgs = [publishCli, '--manifest', manifestPath]
  if (opts.dryRun) pubArgs.push('--dry-run')
  if (opts.force) pubArgs.push('--force')

  const pub = spawnSync(process.execPath, pubArgs, {
    stdio: 'inherit',
    env: process.env
  })
  if (pub.status !== 0) {
    throw new Error(`发布 WeMM 双 Server 至统一资源中心失败 (exit code: ${pub.status})`)
  }

  // 将 CUDA 多架构包同步归档至 GitHub Release (tag=resources)
  if (!opts.dryRun && extraFlavors.length > 0) {
    const defaultGh = require(path.join(frDir, 'lib/gh'))
    for (const item of extraFlavors) {
      try {
        defaultGh.uploadAsset({
          repo: 'Leonard-Li777/firefly-resources',
          tag: 'resources',
          localPath: item.fullPath,
          name: item.name
        })
        log(`  ↑ [GitHub Release] CUDA 加速包: ${item.name}`)
      } catch (err) {
        log(`  • [GitHub Release] CUDA 加速包已存在或跳过: ${item.name} (${err.message})`)
      }
    }
  }

  if (opts.dryRun || opts.skipGit) {
    log('跳过 git 提交与推送 (dry-run / skip-git)')
    return { manifestPath, extraFlavors }
  }

  const gitEmail = spawnSync('git', ['-C', frDir, 'config', 'user.email'], {
    encoding: 'utf8'
  }).stdout.trim()
  if (!gitEmail) {
    spawnSync('git', [
      '-C',
      frDir,
      'config',
      'user.email',
      'github-actions[bot]@users.noreply.github.com'
    ])
    spawnSync('git', ['-C', frDir, 'config', 'user.name', 'github-actions[bot]'])
  }

  spawnSync(
    'git',
    [
      '-C',
      frDir,
      'add',
      'index.json',
      'sources/wemm-embed-server.json',
      'sources/wemm-video-server.json',
      manifestPath
    ],
    { stdio: 'inherit' }
  )

  const status = spawnSync('git', ['-C', frDir, 'status', '--porcelain', '--', 'index.json'], {
    encoding: 'utf8'
  }).stdout.trim()

  if (status) {
    log(`提交并推送 firefly-resources index.json (WeMM ${version})...`)
    spawnSync(
      'git',
      ['-C', frDir, 'commit', '-m', `ci: 登记 wemm-embed-server & wemm-video-server ${version}`],
      { stdio: 'inherit' }
    )
    let pushed = false
    for (let attempt = 1; attempt <= 3; attempt++) {
      const pushRes = spawnSync('git', ['-C', frDir, 'push', 'origin', 'HEAD'], { stdio: 'inherit' })
      if (pushRes.status === 0) {
        pushed = true
        break
      }
      log(`推送冲突（第 ${attempt} 次），执行 git pull --rebase 后重试...`)
      spawnSync('git', ['-C', frDir, 'pull', '--rebase', 'origin', 'master'], { stdio: 'inherit' })
    }
    if (!pushed) {
      throw new Error('ERR_WEMM_INDEX_PUSH_CONFLICT: 经 3 次 rebase 重试仍无法推送 index.json')
    }
    log('统一资源中心索引更新推送完成')
  } else {
    log('index.json 无变化，跳过提交')
  }

  return { manifestPath, extraFlavors }
}

if (require.main === module) {
  main().catch(err => {
    console.error(`[wemm-publish-unisource] 执行失败: ${err.message}`)
    process.exit(1)
  })
}

module.exports = { main, discoverWeMMArtifacts, buildWeMMManifest, parseArgs }
