/**
 * Cloudflare R2 AI 引擎发布与双版本轮转淘汰脚本 (基于 S3 兼容 API)
 *
 * 核心职责：
 * 1. 将自编译增补包与镜像的官方包批量上传至 R2 `llama-cpp/{tag}/` 路径
 * 2. 动态生成并上传 `llama-cpp/manifest.json`，声明当前最新与次新版本
 * 3. 严格执行「后清理原则」：扫描 `llama-cpp/` 目录，仅保留最新 2 个版本，物理删除其余更早历史版本
 */

const fs = require('fs')
const path = require('path')
const https = require('https')
const crypto = require('crypto')
const { getEnvValues } = require('./utils/env-utils.cjs')
const { createProxyAgent, delay, isNetworkError, detectProxy } = require('./utils/proxy-utils.cjs')
const {
  inferPackageFlavor,
  PACKAGE_FLAVOR_ALIASES,
  assertManifestComplete
} = require('./llama-package-contract.cjs')

const MAX_RETRIES = 3
const RETRY_DELAY = 3000
const REGION = 'auto'
const DEFAULT_LLAMA_CPP_R2_KEEP = 1
const PROTECTED_LLAMA_TOP_KEYS = new Set(['llama-cpp/manifest.json', 'llama-cpp/latest.json'])

function log(msg) {
  console.log(`[${new Date().toLocaleTimeString()}] ${msg}`)
}

function formatBytes(bytes) {
  if (bytes === 0) return '0 B'
  const k = 1024
  const sizes = ['B', 'KB', 'MB', 'GB']
  const i = Math.floor(Math.log(bytes) / Math.log(k))
  return parseFloat((bytes / Math.pow(k, i)).toFixed(2)) + ' ' + sizes[i]
}

function hmac(key, string) {
  return crypto.createHmac('sha256', key).update(string).digest()
}

function hash(string) {
  return crypto.createHash('sha256').update(string, 'utf8').digest('hex')
}

function getSignatureKey(key, dateStamp, regionName, serviceName) {
  const kDate = hmac('AWS4' + key, dateStamp)
  const kRegion = hmac(kDate, regionName)
  const kService = hmac(kRegion, serviceName)
  return hmac(kService, 'aws4_request')
}

/**
 * 版本排序比较函数（由新到旧倒序）
 * 支持 bXXXX (如 b11095 > b11063) 及语义版本
 */
function sortVersionsDesc(versions) {
  const unique = Array.from(new Set(versions.filter(Boolean)))
  return unique.sort((a, b) => {
    const matchA = a.match(/^b(\d+)$/i)
    const matchB = b.match(/^b(\d+)$/i)
    if (matchA && matchB) {
      return parseInt(matchB[1], 10) - parseInt(matchA[1], 10)
    }
    return b.localeCompare(a, undefined, { numeric: true, sensitivity: 'base' })
  })
}

/**
 * 比较两个 llama tag 版本（返回 >0 表示 a > b，0 相等，<0 表示 a < b）
 */
function compareLlamaTags(a, b) {
  if (a === b) return 0
  const matchA = String(a || '').match(/^b(\d+)$/i)
  const matchB = String(b || '').match(/^b(\d+)$/i)
  if (matchA && matchB) {
    return parseInt(matchA[1], 10) - parseInt(matchB[1], 10)
  }
  return String(a || '').localeCompare(String(b || ''), undefined, {
    numeric: true,
    sensitivity: 'base'
  })
}

/**
 * 单调版本校验 (I-7): 防止并发旧 tag 回退覆写新 tag
 */
function assertMonotonicLlamaTag(targetTag, currentLatest, { allowDowngrade = false } = {}) {
  if (!currentLatest || allowDowngrade) return
  if (compareLlamaTags(targetTag, currentLatest) < 0) {
    throw new Error(
      `ERR_LLAMA_TAG_DOWNGRADE: targetTag (${targetTag}) 早于现网 latestVersion (${currentLatest})，拒绝回退覆写（如需强制回退请显式传 --allow-downgrade）`
    )
  }
}

function encodeRfc3986(value) {
  return encodeURIComponent(String(value)).replace(
    /[!'()*]/g,
    c => `%${c.charCodeAt(0).toString(16).toUpperCase()}`
  )
}

function buildCanonicalQuery(searchParams) {
  const pairs = []
  searchParams.forEach((val, key) => {
    pairs.push([encodeRfc3986(key), encodeRfc3986(val)])
  })
  pairs.sort((a, b) => (a[0] !== b[0] ? (a[0] < b[0] ? -1 : 1) : a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0))
  return pairs.map(([k, v]) => `${k}=${v}`).join('&')
}

/**
 * 解析 S3 ListObjectsV2 XML 响应
 */
function unescapeXml(str) {
  return String(str || '').replace(/&(amp|lt|gt|quot|apos);/g, (_, ent) => {
    switch (ent) {
      case 'amp':
        return '&'
      case 'lt':
        return '<'
      case 'gt':
        return '>'
      case 'quot':
        return '"'
      case 'apos':
        return "'"
      default:
        return `&${ent};`
    }
  })
}

function parseListObjectsV2Xml(xml) {
  const keys = []
  const keyMatches = String(xml || '').matchAll(/<Key>(.*?)<\/Key>/g)
  for (const m of keyMatches) {
    keys.push(unescapeXml(m[1]))
  }
  const isTruncated = /<IsTruncated>\s*true\s*<\/IsTruncated>/i.test(String(xml || ''))
  const tokenMatch = String(xml || '').match(
    /<NextContinuationToken>([\s\S]*?)<\/NextContinuationToken>/
  )
  const nextContinuationToken = tokenMatch ? unescapeXml(tokenMatch[1].trim()) : null
  return { keys, isTruncated, nextContinuationToken }
}

/**
 * 识别待淘汰的历史版本列表（默认仅保留最新 1 版 r2Keep=1）
 */
function identifyPrunableVersions(allVersions, keepCount = DEFAULT_LLAMA_CPP_R2_KEEP) {
  const safeKeep = Math.max(1, Number(keepCount) || DEFAULT_LLAMA_CPP_R2_KEEP)
  const sorted = sortVersionsDesc(allVersions)
  if (sorted.length <= safeKeep) {
    return {
      activeVersions: sorted,
      prunableVersions: []
    }
  }
  return {
    activeVersions: sorted.slice(0, safeKeep),
    prunableVersions: sorted.slice(safeKeep)
  }
}

/**
 * 安全裁剪 llama-cpp/ 下过期 tag 目录：
 * - 硬保护顶层 llama-cpp/manifest.json 与 llama-cpp/latest.json (I-5)
 * - 强制要求 keepTag 在 R2 中存在至少 1 个对象，否则 Fail-Closed 零删除 (I-6)
 */
async function pruneOldLlamaKeys({
  allKeys,
  keepTag,
  keepCount = DEFAULT_LLAMA_CPP_R2_KEEP,
  expectedArchiveNames = [],
  deleteObjectFn,
  apply = true
}) {
  const detectedVersions = new Set()
  const keySet = new Set(allKeys || [])
  let keepTagArchiveCount = 0

  for (const k of allKeys || []) {
    if (PROTECTED_LLAMA_TOP_KEYS.has(k)) continue
    const m = k.match(/^llama-cpp\/([^/]+)\/(.+)$/)
    if (m && m[1]) {
      detectedVersions.add(m[1])
      const rel = m[2].toLowerCase()
      if (m[1] === keepTag && (rel.endsWith('.zip') || rel.endsWith('.tar.gz'))) {
        keepTagArchiveCount++
      }
    }
  }

  if (keepTag && keepTagArchiveCount === 0) {
    throw new Error(
      `ERR_LLAMA_KEEP_TAG_MISSING: R2 中未找到目标版本 llama-cpp/${keepTag}/ 任何有效归档 (.zip/.tar.gz)，Fail-Closed 中止裁剪`
    )
  }

  if (keepTag && Array.isArray(expectedArchiveNames) && expectedArchiveNames.length > 0) {
    const missingExpected = expectedArchiveNames.filter(
      name => name && !keySet.has(`llama-cpp/${keepTag}/${name}`)
    )
    if (missingExpected.length > 0) {
      throw new Error(
        `ERR_LLAMA_KEEP_TAG_INCOMPLETE: 目标版本 llama-cpp/${keepTag}/ 缺失预期归档 [${missingExpected.join(', ')}]，Fail-Closed 中止裁剪`
      )
    }
  }

  if (keepTag) detectedVersions.add(keepTag)
  const safeKeep = Math.max(1, Number(keepCount) || DEFAULT_LLAMA_CPP_R2_KEEP)
  const sorted = sortVersionsDesc(Array.from(detectedVersions))
  const activeSet = new Set(keepTag ? [keepTag] : [])
  for (const v of sorted) {
    if (activeSet.size >= safeKeep) break
    activeSet.add(v)
  }
  const activeVersions = sorted.filter(v => activeSet.has(v))
  const prunableVersions = sorted.filter(v => !activeSet.has(v))

  const keysToDelete = []
  for (const oldVer of prunableVersions) {
    const dirPrefix = `llama-cpp/${oldVer}/`
    for (const k of allKeys || []) {
      if (PROTECTED_LLAMA_TOP_KEYS.has(k)) continue
      if (k.startsWith(dirPrefix)) keysToDelete.push(k)
    }
  }

  if (apply && typeof deleteObjectFn === 'function') {
    for (const k of keysToDelete) {
      await deleteObjectFn(k)
    }
  }

  return { activeVersions, prunableVersions, deletedKeys: apply ? keysToDelete : [], plannedKeys: keysToDelete }
}

/**
 * 生成 Manifest 清单结构
 */
function buildManifest(latestVersion, previousVersion, versionsMap) {
  return {
    updatedAt: new Date().toISOString(),
    latestVersion,
    previousVersion: previousVersion || null,
    versions: versionsMap
  }
}

/**
 * 封装 R2 S3 兼容 API 请求
 */
function createR2Client(credentials) {
  const { accessKeyId, secretAccessKey, bucketName, accountId } = credentials
  const host = `${bucketName}.${accountId}.r2.cloudflarestorage.com`

  function r2Request(method, pathStr, options = {}, retryCount = 0) {
    return new Promise((resolve, reject) => {
      const proxyUrl = detectProxy()
      const agent = createProxyAgent(proxyUrl)

      const amzDate = new Date().toISOString().replace(/[:\-]|\.\d{3}/g, '')
      const dateStamp = amzDate.substr(0, 8)
      const service = 's3'

      const contentHash =
        options.contentHash || 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'
      const urlObj = new URL(`https://${host}${pathStr}`)
      const canonicalUri = urlObj.pathname
      const canonicalQueryString = buildCanonicalQuery(urlObj.searchParams)

      const canonicalHeaders = `host:${host}\nx-amz-content-sha256:${contentHash}\nx-amz-date:${amzDate}\n`
      const signedHeaders = 'host;x-amz-content-sha256;x-amz-date'
      const canonicalRequest = `${method}\n${canonicalUri}\n${canonicalQueryString}\n${canonicalHeaders}\n${signedHeaders}\n${contentHash}`

      const credentialScope = `${dateStamp}/${REGION}/${service}/aws4_request`
      const stringToSign = `AWS4-HMAC-SHA256\n${amzDate}\n${credentialScope}\n${hash(canonicalRequest)}`
      const signingKey = getSignatureKey(secretAccessKey, dateStamp, REGION, service)
      const signature = crypto.createHmac('sha256', signingKey).update(stringToSign).digest('hex')

      const authorizationHeader = `AWS4-HMAC-SHA256 Credential=${accessKeyId}/${credentialScope}, SignedHeaders=${signedHeaders}, Signature=${signature}`

      const requestOptions = {
        hostname: host,
        path: pathStr,
        method: method,
        agent: agent,
        headers: {
          Authorization: authorizationHeader,
          'x-amz-content-sha256': contentHash,
          'x-amz-date': amzDate,
          ...options.headers
        }
      }

      const req = https.request(requestOptions, res => {
        if (method === 'HEAD') {
          res.on('data', () => {})
          res.on('end', () => resolve(res))
          return
        }
        let data = ''
        res.on('data', chunk => (data += chunk))
        res.on('end', () => {
          if (res.statusCode >= 200 && res.statusCode < 300) {
            resolve(data)
          } else {
            reject(new Error(`R2 请求失败: ${res.statusCode} - ${data}`))
          }
        })
      })

      req.on('error', async err => {
        if (retryCount < MAX_RETRIES && isNetworkError(err)) {
          log(`[R2 重试 ${retryCount + 1}/${MAX_RETRIES}] ${err.message}，等待重试...`)
          await delay(RETRY_DELAY)
          return r2Request(method, pathStr, options, retryCount + 1)
            .then(resolve)
            .catch(reject)
        }
        reject(err)
      })

      if (options.bodyStream) {
        options.bodyStream.pipe(req)
      } else if (options.body) {
        req.write(options.body)
        req.end()
      } else {
        req.end()
      }
    })
  }

  async function uploadFile(filePath, targetKey, contentType = 'application/octet-stream') {
    const stat = fs.statSync(filePath)
    const fileBuffer = fs.readFileSync(filePath)
    const contentHash = hash(fileBuffer)
    const fileStream = fs.createReadStream(filePath)

    await r2Request('PUT', `/${targetKey}`, {
      contentHash,
      headers: {
        'Content-Length': stat.size,
        'Content-Type': contentType
      },
      bodyStream: fileStream
    })
  }

  async function uploadString(content, targetKey, contentType = 'application/json') {
    const buffer = Buffer.from(content, 'utf-8')
    const contentHash = hash(buffer)
    await r2Request('PUT', `/${targetKey}`, {
      contentHash,
      headers: {
        'Content-Length': buffer.length,
        'Content-Type': contentType,
        'Cache-Control': 'no-cache, no-store, must-revalidate'
      },
      body: buffer
    })
  }

  async function listObjects(prefix = '') {
    const allKeys = []
    let continuationToken = null
    let page = 0
    while (true) {
      page++
      if (page > 1000) {
        throw new Error('ERR_R2_PAGINATION_LOOP: ListObjectsV2 超过最大分页上限')
      }
      const params = ['list-type=2']
      if (prefix) params.push(`prefix=${encodeRfc3986(prefix)}`)
      if (continuationToken) {
        params.push(`continuation-token=${encodeRfc3986(continuationToken)}`)
      }
      const xml = await r2Request('GET', `/?${params.join('&')}`)
      const parsed = parseListObjectsV2Xml(xml)
      allKeys.push(...parsed.keys)
      if (!parsed.isTruncated) break
      if (!parsed.nextContinuationToken) {
        throw new Error(
          'ERR_R2_PAGINATION_TRUNCATED: ListObjectsV2 返回 IsTruncated=true 但缺少 NextContinuationToken'
        )
      }
      continuationToken = parsed.nextContinuationToken
    }
    return allKeys
  }

  async function getJsonObject(key) {
    try {
      const text = await r2Request('GET', `/${encodeURI(key)}`)
      return JSON.parse(text)
    } catch (err) {
      if (String(err.message || '').includes('404')) return null
      throw err
    }
  }

  async function deleteObject(key) {
    await r2Request('DELETE', `/${encodeURI(key)}`)
  }

  return { uploadFile, uploadString, listObjects, getJsonObject, deleteObject }
}

async function run() {
  const args = process.argv.slice(2)
  let targetTag = process.env.LLAMA_TAG || ''
  let artifactsDir = path.resolve(__dirname, '../dist')
  let reportPath = ''
  let keepCount = DEFAULT_LLAMA_CPP_R2_KEEP
  let skipPrune = false
  let pruneOnly = false
  let allowDowngrade = false

  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--tag' && args[i + 1]) {
      targetTag = args[i + 1]
      i++
    } else if (args[i] === '--dir' && args[i + 1]) {
      artifactsDir = path.resolve(process.cwd(), args[i + 1])
      i++
    } else if (args[i] === '--report' && args[i + 1]) {
      reportPath = path.resolve(process.cwd(), args[i + 1])
      i++
    } else if (args[i] === '--keep-count' && args[i + 1]) {
      keepCount = parseInt(args[i + 1], 10)
      i++
    } else if (args[i] === '--skip-prune') {
      skipPrune = true
    } else if (args[i] === '--prune-only') {
      pruneOnly = true
    } else if (args[i] === '--allow-downgrade') {
      allowDowngrade = true
    }
  }

  if (!targetTag) {
    throw new Error('必须通过 --tag 或环境变量 LLAMA_TAG 指定发布版本号！')
  }
  if (!Number.isInteger(keepCount) || keepCount < 1 || keepCount > 5) {
    throw new Error(`--keep-count 必须为 1..5 的整数，收到 ${keepCount}`)
  }

  const envs = getEnvValues(
    ['R2_ACCESS_KEY_ID', 'R2_SECRET_ACCESS_KEY', 'R2_BUCKET_NAME', 'R2_ACCOUNT_ID'],
    'production'
  )

  if (
    !envs.R2_ACCESS_KEY_ID ||
    !envs.R2_SECRET_ACCESS_KEY ||
    !envs.R2_BUCKET_NAME ||
    !envs.R2_ACCOUNT_ID
  ) {
    throw new Error(
      '未设置完整的 Cloudflare R2 环境变量 (R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY, R2_BUCKET_NAME, R2_ACCOUNT_ID)'
    )
  }

  const r2 = createR2Client({
    accessKeyId: envs.R2_ACCESS_KEY_ID,
    secretAccessKey: envs.R2_SECRET_ACCESS_KEY,
    bucketName: envs.R2_BUCKET_NAME,
    accountId: envs.R2_ACCOUNT_ID
  })

  // 0. 单调版本校验 (I-7): 无论上传还是 --prune-only，均先防止旧 tag 回退覆写/误删现网 latestVersion
  const existingManifest = await r2.getJsonObject('llama-cpp/manifest.json')
  if (existingManifest && existingManifest.latestVersion) {
    assertMonotonicLlamaTag(targetTag, existingManifest.latestVersion, { allowDowngrade })
  }

  // --prune-only 模式：在 verify-llama-manifest.cjs 校验通过后独立执行旧版裁剪 (I-6)
  if (pruneOnly) {
    log(`正在查询 R2 桶中所有 llama-cpp 历史版本（prune-only, keepCount=${keepCount}）...`)
    const allKeys = await r2.listObjects('llama-cpp/')
    const expectedArchiveNames =
      existingManifest &&
      existingManifest.latestVersion === targetTag &&
      existingManifest.packages &&
      typeof existingManifest.packages === 'object'
        ? [
            ...new Set(
              Object.values(existingManifest.packages)
                .map(p => p && p.file)
                .filter(Boolean)
            )
          ]
        : []
    const pruneRes = await pruneOldLlamaKeys({
      allKeys,
      keepTag: targetTag,
      keepCount,
      expectedArchiveNames,
      deleteObjectFn: k => r2.deleteObject(k),
      apply: true
    })
    log(`当前活跃保留版本: ${pruneRes.activeVersions.join(', ')}`)
    log(
      `已淘汰历史版本: ${pruneRes.prunableVersions.length > 0 ? pruneRes.prunableVersions.join(', ') : '无'} (共删除 ${pruneRes.deletedKeys.length} 个对象)`
    )
    return
  }

  // 1. 扫描待上传文件
  const filesToUpload = []
  function scan(dir) {
    if (!fs.existsSync(dir)) return
    const list = fs.readdirSync(dir)
    for (const file of list) {
      const full = path.join(dir, file)
      if (fs.statSync(full).isDirectory()) {
        scan(full)
      } else {
        const ext = path.extname(file).toLowerCase()
        if (ext === '.zip' || ext === '.gz' || ext === '.sha256') {
          filesToUpload.push(full)
        }
      }
    }
  }
  scan(artifactsDir)

  log(`检测到 ${filesToUpload.length} 个待上传至 R2 的资产文件`)
  if (filesToUpload.length === 0) {
    throw new Error(`在目录 ${artifactsDir} 中未找到任何待上传资产！`)
  }

  const currentVersionPackages = {}

  // 1.5 发布前硬闸：先用「待上传文件 + 镜像报告」核对契约完整性，
  // 缺任一必需档位 / 上游应有而未落地 / CUDA 主包与 cudart 未成对，一律拒绝发布。
  // 这一步必须在上传与写 manifest 之前，避免出现「清单已覆盖、键却缺失」的半套发布。
  let mirrorReport = null
  if (reportPath) {
    if (!fs.existsSync(reportPath)) {
      throw new Error(`镜像报告不存在: ${reportPath}（sync 阶段未产出报告，拒绝发布）`)
    }
    mirrorReport = JSON.parse(fs.readFileSync(reportPath, 'utf-8'))
    if (mirrorReport.tag && mirrorReport.tag !== targetTag) {
      throw new Error(`镜像报告版本 ${mirrorReport.tag} 与发布版本 ${targetTag} 不一致，拒绝发布`)
    }
  } else {
    log('⚠️ 未提供 --report，跳过「上游应有包」差集校验，仅校验必需档位键')
  }

  const plannedPackages = {}
  for (const file of filesToUpload) {
    const filename = path.basename(file)
    if (!filename.endsWith('.zip') && !filename.endsWith('.tar.gz')) continue
    const flavor = inferPackageFlavor(filename)
    plannedPackages[flavor] = { file: filename }
    const alias = PACKAGE_FLAVOR_ALIASES[flavor]
    if (alias) plannedPackages[alias] = { file: filename }
  }

  const contractErrors = assertManifestComplete(plannedPackages, { report: mirrorReport })
  if (contractErrors.length > 0) {
    for (const err of contractErrors) console.error(`❌ 契约校验失败: ${err}`)
    throw new Error(
      `发布包契约校验未通过（${contractErrors.length} 项），已中止发布且未写入 manifest.json`
    )
  }
  log(`✓ 发布包契约校验通过（${Object.keys(plannedPackages).length} 个档位键）`)

  // 2. 执行批量上传
  for (const file of filesToUpload) {
    const filename = path.basename(file)
    const targetKey = `llama-cpp/${targetTag}/${filename}`
    log(`正在上传 R2: ${targetKey} (${formatBytes(fs.statSync(file).size)})...`)
    await r2.uploadFile(file, targetKey)

    if (filename.endsWith('.zip') || filename.endsWith('.tar.gz')) {
      const flavor = inferPackageFlavor(filename)
      const sha256 = crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')
      const entry = {
        file: filename,
        size: fs.statSync(file).size,
        sha256
      }
      currentVersionPackages[flavor] = entry
      // 同时登记家族别名键（cuda13 / cudart-cuda13），读侧按家族前缀即可命中任一 CUDA 13.x 包
      const alias = PACKAGE_FLAVOR_ALIASES[flavor]
      if (alias) currentVersionPackages[alias] = entry
    }
  }
  log(`✓ 版本 ${targetTag} 全量资产上传 R2 完成！`)

  // 3. 扫描已存在的所有版本目录以构建 Manifest 和执行轮替
  log('正在查询 R2 桶中所有 llama-cpp 历史版本...')
  const allKeys = await r2.listObjects('llama-cpp/')
  const detectedVersions = new Set([targetTag])

  for (const k of allKeys) {
    if (PROTECTED_LLAMA_TOP_KEYS.has(k)) continue
    const m = k.match(/^llama-cpp\/([^/]+)\//)
    if (m && m[1]) {
      detectedVersions.add(m[1])
    }
  }

  const { activeVersions, prunableVersions } = identifyPrunableVersions(
    Array.from(detectedVersions),
    keepCount
  )
  log(`当前活跃保留版本: ${activeVersions.join(', ')} (最新: ${activeVersions[0]})`)
  log(`待淘汰历史版本: ${prunableVersions.length > 0 ? prunableVersions.join(', ') : '无'}`)

  // 4. 生成并更新 manifest.json (keepCount=1 时 previousVersion 自动为 null)
  const manifestData = buildManifest(activeVersions[0], activeVersions[1] || null, {
    [targetTag]: {
      packages: currentVersionPackages
    }
  })
  log('正在上传更新 llama-cpp/manifest.json ...')
  await r2.uploadString(JSON.stringify(manifestData, null, 2), 'llama-cpp/manifest.json')
  log('✓ manifest.json 更新成功！')

  // 5. 后清理原则：默认仅在非 --skip-prune 模式下立即删除旧版本（CI 中先 verify 再 --prune-only）
  if (skipPrune) {
    log('ℹ️ 已启用 --skip-prune，跳过本阶段旧版删除（请于 verify-llama-manifest.cjs 通过后执行 --prune-only）')
  } else if (prunableVersions.length > 0) {
    const pruneRes = await pruneOldLlamaKeys({
      allKeys,
      keepTag: targetTag,
      keepCount,
      deleteObjectFn: k => r2.deleteObject(k),
      apply: true
    })
    log(`✓ 已清理旧版本 ${pruneRes.prunableVersions.join(', ')}（共删除 ${pruneRes.deletedKeys.length} 个对象）`)
  }

  log('----------------------------------------')
  log('Cloudflare R2 AI 引擎发布与轮替清理全部完成！')
}

if (require.main === module) {
  run().catch(err => {
    console.error('发布 R2 失败:', err)
    process.exit(1)
  })
}

module.exports = {
  DEFAULT_LLAMA_CPP_R2_KEEP,
  PROTECTED_LLAMA_TOP_KEYS,
  compareLlamaTags,
  assertMonotonicLlamaTag,
  parseListObjectsV2Xml,
  sortVersionsDesc,
  identifyPrunableVersions,
  pruneOldLlamaKeys,
  inferPackageFlavor,
  buildManifest
}
