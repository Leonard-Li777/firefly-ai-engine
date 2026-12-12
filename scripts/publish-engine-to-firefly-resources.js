// @win-archive-contract: v1
import fs from 'fs'
import path from 'path'
import os from 'os'
import crypto from 'crypto'
import { spawnSync } from 'child_process'
import { fileURLToPath } from 'url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)

const RESOURCE_ID = 'firefly-ai-engine'
/** 全仓统一的临时/回滚/孤儿/探针残留后缀正则（§3.1-3） */
const RESIDUAL_ARTIFACT_REGEX = /\.(tmp|old|orphan|probe)-[0-9a-f]{8}(\.zip)?$/
/** Windows 保留设备名（§3.1-2） */
const WIN_RESERVED_DEVICE_RE = /^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[1-9]|LPT[1-9])(\..*)?$/i
/** tar -tvf 长格式行首解析正则（兼容 macOS 扩展属性/ACL 标记 @/+/.） */
const TAR_LIST_LINE_RE = /^([-dlhcbps])[rwxstST-]{9}[@+.]?\s/
const DEFAULT_ARCHIVE_TIMEOUT_MS = 180_000
const PS_FALLBACK_MAX_PATH_LEN = 240

function log(msg) {
  console.log(`[engine-publish] ${msg}`)
}

function randomHex8() {
  return crypto.randomBytes(4).toString('hex')
}

function createCodedError(message, code, extra = {}) {
  const err = new Error(message)
  err.code = code
  return Object.assign(err, extra)
}

/** 解析 Windows 内置 bsdtar 绝对路径，严禁回退裸 'tar'（§3.1-1）；未找到返回 null */
function resolveWinTarExe(deps = {}) {
  if ((deps.platform ?? process.platform) !== 'win32') return null
  const arch = deps.arch ?? process.arch
  const systemRoot = deps.systemRoot ?? process.env.SystemRoot ?? 'C:\\Windows'
  const exists = deps.existsSync ?? fs.existsSync
  const candidates =
    arch === 'ia32'
      ? [path.win32.join(systemRoot, 'Sysnative', 'tar.exe'), path.win32.join(systemRoot, 'System32', 'tar.exe')]
      : [path.win32.join(systemRoot, 'System32', 'tar.exe')]
  return candidates.find(c => exists(c)) || null
}

/** 解析 Windows PowerShell 5.1 绝对路径（§3.1-1）；缺失直接抛错 */
function resolveWinPowerShellExe(deps = {}) {
  if ((deps.platform ?? process.platform) !== 'win32') {
    throw createCodedError('非 Windows 平台不支持解析 WindowsPowerShell', 'UNSUPPORTED_PLATFORM')
  }
  const arch = deps.arch ?? process.arch
  const systemRoot = deps.systemRoot ?? process.env.SystemRoot ?? 'C:\\Windows'
  const exists = deps.existsSync ?? fs.existsSync
  const candidates =
    arch === 'ia32'
      ? [
          path.win32.join(systemRoot, 'Sysnative', 'WindowsPowerShell', 'v1.0', 'powershell.exe'),
          path.win32.join(systemRoot, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe')
        ]
      : [path.win32.join(systemRoot, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe')]
  const found = candidates.find(c => exists(c))
  if (!found) {
    throw createCodedError(`未找到系统内置 WindowsPowerShell 5.1: ${candidates.join(', ')}`, 'POWERSHELL_NOT_FOUND')
  }
  return found
}

/** 构造洁净 PowerShell 环境变量：大小写不敏感删除全部 PSModulePath 变体（§3.1-3） */
function buildCleanPowerShellEnv(baseEnv = process.env, extra = {}) {
  const env = {}
  for (const [k, v] of Object.entries(baseEnv)) {
    if (k.toLowerCase() === 'psmodulepath' || v === undefined) continue
    env[k] = v
  }
  for (const [k, v] of Object.entries(extra)) {
    if (v !== undefined) env[k] = String(v)
  }
  return env
}

/** 归档条目唯一路径归一化与安全边界谓词（§3.1-2） */
function normalizeArchiveEntryPath(rawPath, platform = process.platform) {
  if (typeof rawPath !== 'string' || rawPath.length === 0) {
    throw createCodedError('归档条目路径为空', 'ARCHIVE_UNSAFE_PATH')
  }
  if (rawPath.includes('\0')) {
    throw createCodedError(`归档条目包含 NUL 字节: ${JSON.stringify(rawPath)}`, 'ARCHIVE_UNSAFE_PATH')
  }
  if (rawPath.startsWith('/') || rawPath.startsWith('\\') || rawPath.startsWith('//') || rawPath.startsWith('\\\\')) {
    throw createCodedError(`归档条目禁止绝对路径/UNC/设备路径: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
  }
  if (/^[A-Za-z]:/.test(rawPath)) {
    throw createCodedError(`归档条目禁止盘符路径: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
  }

  let normalized = rawPath.replace(/\\/g, '/')
  const isDir = normalized.endsWith('/')
  while (normalized.startsWith('./')) normalized = normalized.slice(2)
  if (normalized === '.' || normalized === '') return { normalized: '', isDir: true, segments: [] }
  if (isDir) normalized = normalized.slice(0, -1)
  if (normalized.length === 0) return { normalized: '', isDir: true, segments: [] }

  const segments = normalized.split('/')
  for (const seg of segments) {
    if (seg === '') throw createCodedError(`归档条目包含空路径段: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
    if (seg === '..' || seg === '.') {
      throw createCodedError(`归档条目包含非法相对段 (${seg}): ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
    }
    if (platform === 'win32') {
      if (/[\x00-\x1F]/.test(seg)) throw createCodedError(`归档条目包含非法控制字符: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
      if (seg.includes(':')) throw createCodedError(`归档条目包含非法冒号/ADS: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
      if (/[ .]$/.test(seg)) throw createCodedError(`归档条目包含尾随空格或点: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
      const baseStem = seg.split('.')[0].trimEnd()
      if (WIN_RESERVED_DEVICE_RE.test(seg) || WIN_RESERVED_DEVICE_RE.test(baseStem)) {
        throw createCodedError(`归档条目命中 Windows 保留设备名: ${rawPath}`, 'ARCHIVE_UNSAFE_PATH')
      }
    }
  }
  return { normalized: segments.join('/'), isDir, segments }
}

function resolveRealPathOrNearest(targetPath, platform = process.platform) {
  const abs = path.resolve(targetPath)
  const realFn =
    platform === 'win32' && typeof fs.realpathSync.native === 'function' ? fs.realpathSync.native : fs.realpathSync
  try {
    return realFn(abs)
  } catch (_) {
    const remainder = []
    let cur = abs
    while (true) {
      const parent = path.dirname(cur)
      if (parent === cur) return abs
      remainder.unshift(path.basename(cur))
      cur = parent
      try {
        return path.join(realFn(cur), ...remainder)
      } catch (_) {}
    }
  }
}

function stripWinExtendedPrefix(p) {
  const s = p.replace(/\//g, '\\')
  if (/^\\\\\?\\unc\\/i.test(s)) return '\\\\' + s.slice(8)
  if (s.startsWith('\\\\?\\')) return s.slice(4)
  return s
}

function normalizeWinComparablePath(p) {
  const s = stripWinExtendedPrefix(p).toLowerCase()
  if (/^[a-z]:\\+$/i.test(s)) return `${s.slice(0, 2)}\\`
  return s.replace(/\\+$/, '')
}

/** 边界感知根目录 containment 谓词（§3.1-2）：防 root-evil 绕过、展开 8.3 短名、剥离 \\?\ 前缀并兼容盘符根 C:\ */
function isWithinRoot(root, candidate, platform = process.platform) {
  const sep = platform === 'win32' ? path.win32.sep : path.posix.sep
  let normRoot = resolveRealPathOrNearest(root, platform)
  let normCand = resolveRealPathOrNearest(candidate, platform)
  if (platform === 'win32') {
    normRoot = normalizeWinComparablePath(normRoot)
    normCand = normalizeWinComparablePath(normCand)
  } else {
    if (normRoot.length > 1 && normRoot.endsWith(sep)) normRoot = normRoot.replace(/\/+$/, '')
    if (normCand.length > 1 && normCand.endsWith(sep)) normCand = normCand.replace(/\/+$/, '')
  }
  if (normCand === normRoot) return true
  const prefix = normRoot.endsWith(sep) ? normRoot : normRoot + sep
  return normCand.startsWith(prefix)
}

function isArchiveMetadataPath(normalizedRel) {
  if (!normalizedRel) return true
  const parts = normalizedRel.split('/')
  return parts[0] === '__MACOSX' || parts[parts.length - 1].startsWith('._')
}

function isBusinessNoiseName(name) {
  if (name.startsWith('.')) return true
  const lower = name.toLowerCase()
  return lower === '__macosx' || lower === 'thumbs.db' || lower === 'desktop.ini'
}

/** 校验归档条目安全性、冲突与统计信息（§3.1-2） */
function assertSafeArchiveEntries(entries, opts = {}) {
  const platform = opts.platform ?? process.platform
  const archiveKind = opts.archiveKind ?? 'zip'
  const seenFilesLower = new Set()
  const dirPaths = new Set()
  const filePaths = new Set()
  let expectedEntryCount = 0
  let declaredTotalBytes = 0n

  for (const entry of entries) {
    const type = entry.type || (entry.isDir ? 'd' : '-')
    if (type === 'h') throw createCodedError(`归档包含禁止的硬链接条目: ${entry.rawPath}`, 'ARCHIVE_UNSAFE_LINK')
    if (type !== '-' && type !== 'd' && type !== 'l') {
      throw createCodedError(`归档包含禁止的非常规文件类型 (${type}): ${entry.rawPath}`, 'ARCHIVE_UNSAFE_TYPE')
    }
    if (type === 'l') {
      const allowPosixSo =
        platform !== 'win32' &&
        archiveKind === 'tar.gz' &&
        typeof entry.linkTarget === 'string' &&
        !entry.linkTarget.startsWith('/') &&
        !entry.linkTarget.split('/').includes('..') &&
        /\.(so(\.\d+)*|dylib)$/i.test(path.posix.basename(entry.rawPath))
      if (!allowPosixSo) {
        throw createCodedError(`归档包含禁止的符号链接条目: ${entry.rawPath}`, 'ARCHIVE_UNSAFE_LINK')
      }
    }

    const { normalized, isDir, segments } = normalizeArchiveEntryPath(entry.rawPath, platform)
    if (!normalized) continue
    if (type === 'd' || isDir) {
      dirPaths.add(normalized)
      continue
    }

    if (platform === 'win32') {
      const lower = normalized.toLowerCase()
      if (seenFilesLower.has(lower)) {
        throw createCodedError(`归档存在 Windows 大小写碰撞条目: ${entry.rawPath}`, 'ARCHIVE_CASE_COLLISION')
      }
      seenFilesLower.add(lower)
    }

    for (let i = 1; i < segments.length; i++) {
      const prefix = segments.slice(0, i).join('/')
      if (filePaths.has(prefix)) {
        throw createCodedError(`归档存在文件/目录前缀冲突: ${prefix} vs ${normalized}`, 'ARCHIVE_PATH_CONFLICT')
      }
    }
    if (dirPaths.has(normalized)) {
      throw createCodedError(`归档存在文件/目录同名冲突: ${normalized}`, 'ARCHIVE_PATH_CONFLICT')
    }

    filePaths.add(normalized)
    if (!isArchiveMetadataPath(normalized)) expectedEntryCount += 1
    if (typeof entry.size === 'bigint') declaredTotalBytes += entry.size
    else if (typeof entry.size === 'number' && Number.isFinite(entry.size) && entry.size > 0) {
      declaredTotalBytes += BigInt(Math.trunc(entry.size))
    }
  }

  for (const d of dirPaths) {
    if (filePaths.has(d)) throw createCodedError(`归档存在目录/文件同名冲突: ${d}`, 'ARCHIVE_PATH_CONFLICT')
  }
  return { expectedEntryCount, declaredTotalBytes, filePaths: Array.from(filePaths).sort() }
}

function parseTarListLine(line) {
  const m = line.match(TAR_LIST_LINE_RE)
  if (!m) throw createCodedError(`无法解析 tar -tvf 输出行（Fail-Closed）: ${line}`, 'ARCHIVE_UNPARSEABLE_LIST')
  const type = m[1]
  const gnuMatch = line.match(
    /^[-dlhcbps][rwxstST-]{9}[@+.]?\s+\S+\s+(\d+)\s+\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}(?::\d{2})?\s+(.*)$/
  )
  let size = 0n
  let rest
  if (gnuMatch) {
    size = BigInt(gnuMatch[1])
    rest = gnuMatch[2]
  } else {
    const bsdMatch = line.match(
      /^[-dlhcbps][rwxstST-]{9}[@+.]?\s+\d+\s+\S+\s+\S+\s+(\d+)\s+\S+\s+\d+\s+\S+\s+(.*)$/
    )
    if (!bsdMatch) throw createCodedError(`无法解析 tar -tvf 列结构（Fail-Closed）: ${line}`, 'ARCHIVE_UNPARSEABLE_LIST')
    size = BigInt(bsdMatch[1])
    rest = bsdMatch[2]
  }
  let rawPath = rest
  let linkTarget = null
  if (type === 'l' || type === 'h') {
    const idx = rest.indexOf(' -> ')
    if (idx >= 0) {
      rawPath = rest.slice(0, idx)
      linkTarget = rest.slice(idx + 4)
    }
  }
  return { type, size, rawPath, linkTarget, isDir: type === 'd' || rawPath.endsWith('/') }
}

/** 使用 .NET ZipFile.OpenRead 读取 Windows .zip 中央目录（含 ExternalAttributes 与 64-bit 展开大小） */
function inspectZipWithDotNet(archivePath, opts = {}) {
  const psExe = resolveWinPowerShellExe(opts.deps)
  const psScript = [
    "$OutputEncoding = [Text.Encoding]::UTF8; [Console]::OutputEncoding = [Text.Encoding]::UTF8; $ErrorActionPreference = 'Stop'",
    'try {',
    '  Add-Type -AssemblyName System.IO.Compression.FileSystem',
    '  $zip = [System.IO.Compression.ZipFile]::OpenRead($env:FF_ARCHIVE)',
    '  try {',
    '    $items = @()',
    '    foreach ($e in $zip.Entries) {',
    "      if ($null -eq $e.PSObject.Properties['ExternalAttributes']) { [Console]::Error.WriteLine('ExternalAttributes missing'); exit 1 }",
    '      $extAttr = [int64]$e.ExternalAttributes',
    '      $unixMode = (($extAttr -shr 16) -band 0xF000)',
    '      $isNtfsReparse = (($extAttr -band 0x0400) -ne 0)',
    '      $isSymlink = ($unixMode -eq 0xA000) -or $isNtfsReparse',
    '      $isSpecial = ($unixMode -ne 0 -and $unixMode -ne 0x8000 -and $unixMode -ne 0x4000 -and $unixMode -ne 0xA000)',
    "      $items += [PSCustomObject]@{ rawPath = $e.FullName; size = [int64]$e.Length; isDir = ($e.FullName.EndsWith('/') -or $e.FullName.EndsWith('\\')); isSymlink = $isSymlink; isSpecial = $isSpecial }",
    '    }',
    '    [Console]::Out.WriteLine((ConvertTo-Json -InputObject @($items) -Compress -Depth 4))',
    '  } finally { $zip.Dispose() }',
    '  exit 0',
    '} catch { [Console]::Error.WriteLine($_.Exception.ToString()); exit 1 }'
  ].join('\n')

  const res = spawnSync(
    psExe,
    ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', psScript],
    {
      env: buildCleanPowerShellEnv(opts.env ?? process.env, { FF_ARCHIVE: path.resolve(archivePath) }),
      encoding: 'utf8',
      windowsHide: true,
      timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS,
      maxBuffer: 32 * 1024 * 1024
    }
  )
  if (res.error) throw createCodedError(`PowerShell ZipFile.OpenRead 失败: ${res.error.message}`, 'ARCHIVE_INSPECT_FAILED')
  if (res.status !== 0) {
    throw createCodedError(`PowerShell ZipFile.OpenRead 预检失败 (exit=${res.status}): ${(res.stderr || '').trim()}`, 'ARCHIVE_INSPECT_FAILED')
  }
  const stdout = (res.stdout || '').trim()
  if (!stdout) return []
  const parsed = JSON.parse(stdout)
  const list = Array.isArray(parsed) ? parsed : [parsed]
  return list.map(i => ({
    rawPath: String(i.rawPath ?? ''),
    size: BigInt(i.size ?? 0),
    isDir: Boolean(i.isDir),
    type: i.isSymlink ? 'l' : i.isSpecial ? 'p' : i.isDir ? 'd' : '-'
  }))
}

/** 解压前预检归档全部条目（§3.1-2） */
function inspectArchiveEntries(archivePath, opts = {}) {
  const platform = opts.platform ?? process.platform
  const lower = archivePath.toLowerCase()
  const isZip = lower.endsWith('.zip')
  const isTarGz = lower.endsWith('.tar.gz') || lower.endsWith('.tgz')
  if (!isZip && !isTarGz) throw createCodedError(`不支持的归档格式: ${archivePath}`, 'ARCHIVE_UNSUPPORTED_FORMAT')

  if (platform === 'win32') {
    if (isZip) return inspectZipWithDotNet(archivePath, opts)
    const tarExe = resolveWinTarExe(opts.deps)
    if (!tarExe) {
      throw createCodedError('Windows 缺失 System32\\tar.exe，拒绝解压 .tar.gz（无 PowerShell 回退）', 'WIN_TAR_NOT_FOUND')
    }
    const res = spawnSync(tarExe, ['-tvf', archivePath], {
      env: { ...(opts.env ?? process.env), LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' },
      encoding: 'utf8',
      windowsHide: true,
      timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS,
      maxBuffer: 32 * 1024 * 1024
    })
    if (res.error || res.status !== 0) {
      throw createCodedError(`tar.exe -tvf 预检失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, 'ARCHIVE_INSPECT_FAILED')
    }
    return (res.stdout || '').split(/\r?\n/).filter(l => l.trim().length > 0).map(parseTarListLine)
  }

  if (isTarGz || (isZip && platform === 'darwin')) {
    const res = spawnSync('tar', ['-tvf', archivePath], {
      env: { ...(opts.env ?? process.env), LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' },
      encoding: 'utf8',
      timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS,
      maxBuffer: 32 * 1024 * 1024
    })
    if (res.error || res.status !== 0) {
      throw createCodedError(`tar -tvf 预检失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, 'ARCHIVE_INSPECT_FAILED')
    }
    return (res.stdout || '').split(/\r?\n/).filter(l => l.trim().length > 0).map(parseTarListLine)
  }

  const res = spawnSync('unzip', ['-Z', archivePath], {
    env: { ...(opts.env ?? process.env), LC_ALL: 'C', LANG: 'C' },
    encoding: 'utf8',
    timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS,
    maxBuffer: 32 * 1024 * 1024
  })
  if (res.error) {
    if (res.error.code === 'ENOENT') throw createCodedError('Linux 环境缺少 unzip 工具', 'UNZIP_NOT_FOUND')
    throw createCodedError(`unzip -Z 预检失败: ${res.error.message}`, 'ARCHIVE_INSPECT_FAILED')
  }
  if (res.status !== 0) throw createCodedError(`unzip -Z 预检失败 (exit=${res.status}): ${(res.stderr || '').trim()}`, 'ARCHIVE_INSPECT_FAILED')
  const entries = []
  for (const line of (res.stdout || '').split(/\r?\n/)) {
    const t = line.trim()
    if (!t || t.startsWith('Archive:') || t.startsWith('Zip file size:') || /^\d+\s+files?,\s+/.test(t) || t === 'Empty zipfile.') {
      continue
    }
    const m = line.match(/^([-dlhcbps])(?:[rwxstST-]{9}|[rwxahsAHS-]{6})\s+\S+\s+\S+\s+(\d+)\s+\S+\s+\S+\s+\S+\s+\S+\s+(.+)$/)
    if (!m) throw createCodedError(`无法解析 unzip -Z 输出行（Fail-Closed）: ${line}`, 'ARCHIVE_UNPARSEABLE_LIST')
    entries.push({ type: m[1], size: BigInt(m[2]), rawPath: m[3], isDir: m[1] === 'd' || m[3].endsWith('/') })
  }
  return entries
}

/** 递归统计目录内非空常规业务文件（排除点文件、__MACOSX、Thumbs.db、desktop.ini 与软链） */
function collectBusinessFiles(dir) {
  const results = []
  const walk = (cur, relPrefix) => {
    for (const ent of fs.readdirSync(cur, { withFileTypes: true })) {
      if (isBusinessNoiseName(ent.name)) continue
      const full = path.join(cur, ent.name)
      const rel = relPrefix ? `${relPrefix}/${ent.name}` : ent.name
      const st = fs.lstatSync(full)
      if (st.isSymbolicLink()) continue
      if (st.isDirectory()) walk(full, rel)
      else if (st.isFile() && st.size > 0) results.push(rel)
    }
  }
  if (fs.existsSync(dir)) walk(dir, '')
  return results.sort()
}

/** 解压后全量校验落盘文件边界、软链、非元数据条目数闭合与业务文件非空（§3.1-2） */
function verifyExtractedFiles(tempDir, expectedEntryCount, platform = process.platform) {
  let actualCount = 0
  const walk = (cur, relPrefix) => {
    for (const ent of fs.readdirSync(cur, { withFileTypes: true })) {
      const full = path.join(cur, ent.name)
      const rel = relPrefix ? `${relPrefix}/${ent.name}` : ent.name
      const st = fs.lstatSync(full)
      if (st.isSymbolicLink()) {
        if (platform === 'win32') throw createCodedError(`Windows 解压产物禁止符号链接: ${rel}`, 'ARCHIVE_UNSAFE_LINK')
        const real = fs.realpathSync(full)
        if (!isWithinRoot(tempDir, real, platform) || !fs.statSync(real).isFile()) {
          throw createCodedError(`POSIX 解压产物包含越界或无效软链: ${rel}`, 'ARCHIVE_UNSAFE_LINK')
        }
        if (!isArchiveMetadataPath(rel)) actualCount += 1
        continue
      }
      if (!isWithinRoot(tempDir, full, platform)) {
        throw createCodedError(`解压产物路径逃逸出临时目录: ${rel}`, 'ARCHIVE_UNSAFE_PATH')
      }
      if (st.isDirectory()) walk(full, rel)
      else if (st.isFile()) {
        if (!isArchiveMetadataPath(rel)) actualCount += 1
      } else {
        throw createCodedError(`解压产物包含非常规节点: ${rel}`, 'ARCHIVE_UNSAFE_TYPE')
      }
    }
  }
  walk(tempDir, '')
  if (actualCount !== expectedEntryCount) {
    throw createCodedError(`解压后条目数不闭合: 预期 ${expectedEntryCount}, 实际 ${actualCount}`, 'ARCHIVE_ENTRY_COUNT_MISMATCH')
  }
  const businessFiles = collectBusinessFiles(tempDir)
  if (businessFiles.length === 0) {
    throw createCodedError('归档解压后未产出任何有效非空业务文件', 'ARCHIVE_EMPTY_OUTPUT')
  }
  return { actualCount, businessFiles }
}

function makeWritableRecursive(targetPath) {
  let st
  try {
    st = fs.lstatSync(targetPath)
  } catch (_) {
    return
  }
  if (st.isSymbolicLink()) return
  if (st.isDirectory()) {
    try { fs.chmodSync(targetPath, 0o777) } catch (_) {}
    try {
      for (const name of fs.readdirSync(targetPath)) makeWritableRecursive(path.join(targetPath, name))
    } catch (_) {}
  } else {
    try { fs.chmodSync(targetPath, 0o666) } catch (_) {}
  }
}

function safeRemovePath(targetPath) {
  if (!targetPath) return
  try {
    fs.lstatSync(targetPath)
  } catch (_) {
    return
  }
  try {
    makeWritableRecursive(targetPath)
    fs.rmSync(targetPath, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  } catch (err) {
    console.error(`[engine-publish] ERROR 清理临时路径失败 (${targetPath}): ${err.message}`)
  }
}

function renameWithAvRetry(src, dst) {
  let lastErr
  for (let attempt = 0; attempt < 5; attempt++) {
    try {
      fs.renameSync(src, dst)
      return
    } catch (err) {
      lastErr = err
      if (err && (err.code === 'EPERM' || err.code === 'EBUSY') && attempt < 4) {
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100 * (attempt + 1))
        continue
      }
      throw err
    }
  }
  throw lastErr
}

function installNewDirectory(tempDir, targetDir) {
  fs.mkdirSync(path.dirname(targetDir), { recursive: true })
  try {
    renameWithAvRetry(tempDir, targetDir)
  } catch (err) {
    if (err && err.code === 'EXDEV') {
      try {
        fs.cpSync(tempDir, targetDir, { recursive: true })
      } catch (cpErr) {
        safeRemovePath(targetDir)
        throw cpErr
      }
      safeRemovePath(tempDir)
      return
    }
    throw err
  }
}

function replaceDirectory(tempDir, targetDir) {
  if (!fs.existsSync(targetDir)) {
    installNewDirectory(tempDir, targetDir)
    return
  }
  const oldPath = `${targetDir}.old-${randomHex8()}`
  let canDeleteOld = true
  try {
    renameWithAvRetry(targetDir, oldPath)
    try {
      installNewDirectory(tempDir, targetDir)
    } catch (step2Err) {
      safeRemovePath(targetDir)
      try {
        renameWithAvRetry(oldPath, targetDir)
      } catch (rollbackErr) {
        canDeleteOld = false
        throw createCodedError(`目录替换失败且回滚失败，已保留唯一恢复副本: ${oldPath}`, 'ARCHIVE_REPLACE_ROLLBACK_FATAL', {
          oldPath,
          targetPath: targetDir,
          cause: rollbackErr
        })
      }
      throw step2Err
    }
  } finally {
    if (canDeleteOld) safeRemovePath(oldPath)
  }
}

/** 原子三步替换既有文件（失败回滚，仅新文件落位成功后才允许清理旧备份 oldPath） */
function replaceFileAtomic(tmpFile, destFile) {
  let destExists = false
  try {
    fs.lstatSync(destFile)
    destExists = true
  } catch (err) {
    if (!err || err.code !== 'ENOENT') throw err
  }
  if (!destExists) {
    renameWithAvRetry(tmpFile, destFile)
    return
  }
  const oldPath = `${destFile}.old-${randomHex8()}`
  let canDeleteOld = false
  try {
    renameWithAvRetry(destFile, oldPath)
    try {
      renameWithAvRetry(tmpFile, destFile)
      canDeleteOld = true
    } catch (step2Err) {
      safeRemovePath(destFile)
      try {
        renameWithAvRetry(oldPath, destFile)
      } catch (rollbackErr) {
        throw createCodedError(`目标文件替换失败且回滚失败，已保留恢复副本: ${oldPath}`, 'ARCHIVE_REPLACE_ROLLBACK_FATAL', {
          oldPath,
          targetPath: destFile,
          cause: rollbackErr
        })
      }
      throw step2Err
    }
  } finally {
    if (canDeleteOld) safeRemovePath(oldPath)
  }
}

/** 前置同卷外置写探针与空间校验（§3.1-2） */
function runPreflightProbe(tempDir, declaredTotalBytes, isZip) {
  const probePath = `${tempDir}.probe-${randomHex8()}`
  fs.mkdirSync(path.dirname(probePath), { recursive: true })
  try {
    fs.writeFileSync(probePath, Buffer.from([0x31]))
  } catch (err) {
    throw createCodedError(`目标卷不可写或空间不足 (${err.code || err.message}): ${probePath}`, err.code || 'ARCHIVE_PROBE_FAILED')
  } finally {
    safeRemovePath(probePath)
  }
  if (isZip && declaredTotalBytes > 0n && typeof fs.statfsSync === 'function') {
    try {
      const sfs = fs.statfsSync(path.dirname(tempDir))
      const availBytes = BigInt(sfs.bavail) * BigInt(sfs.bsize)
      const requiredBytes = (declaredTotalBytes * 11n + 9n) / 10n
      if (availBytes < requiredBytes) {
        throw createCodedError(`目标磁盘可用空间不足: 可用 ${availBytes} B, 至少需要 ${requiredBytes} B`, 'ENOSPC')
      }
    } catch (err) {
      if (err && err.code === 'ENOSPC') throw err
    }
  }
}

/** Windows PowerShell 5.1 回退解压（同进程 OpenRead 预检 + Dispose 再 ExtractToDirectory）（§3.1-2/3） */
function extractZipViaPowerShell(archivePath, tempDir, entries, opts = {}, absTarget = tempDir) {
  for (const entry of entries) {
    const { normalized } = normalizeArchiveEntryPath(entry.rawPath, 'win32')
    if (!normalized) continue
    if (/[^\x00-\x7F]/.test(normalized)) {
      throw createCodedError(`PowerShell 5.1 回退不支持非 ASCII 归档条目名: ${normalized}`, 'ARCHIVE_NON_ASCII_PS_FALLBACK')
    }
    for (const baseRoot of [tempDir, absTarget]) {
      const fullDest = path.join(baseRoot, normalized)
      if (fullDest.length > PS_FALLBACK_MAX_PATH_LEN) {
        throw createCodedError(
          `PowerShell 5.1 回退路径超长 (${fullDest.length} > ${PS_FALLBACK_MAX_PATH_LEN}): ${fullDest}`,
          'ARCHIVE_PATH_TOO_LONG'
        )
      }
    }
  }
  const psExe = resolveWinPowerShellExe(opts.deps)
  const psScript = [
    "$OutputEncoding = [Text.Encoding]::UTF8; [Console]::OutputEncoding = [Text.Encoding]::UTF8; $ErrorActionPreference = 'Stop'",
    'try {',
    '  Add-Type -AssemblyName System.IO.Compression.FileSystem',
    "  $destFull = [IO.Path]::GetFullPath($env:FF_DEST).TrimEnd('\\'); $destPrefix = $destFull + '\\'",
    '  $zip = [System.IO.Compression.ZipFile]::OpenRead($env:FF_ARCHIVE)',
    '  try {',
    '    foreach ($e in $zip.Entries) {',
    "      if ($null -eq $e.PSObject.Properties['ExternalAttributes']) { [Console]::Error.WriteLine('ExternalAttributes missing'); exit 1 }",
    '      $name = $e.FullName',
    "      if ($name.StartsWith('/') -or $name.StartsWith('\\') -or $name.Contains(':')) { [Console]::Error.WriteLine('Unsafe path: ' + $name); exit 1 }",
    "      $norm = $name.Replace('\\', '/')",
    "      foreach ($s in $norm.Split('/')) { if ($s -eq '..') { [Console]::Error.WriteLine('Traversal: ' + $name); exit 1 } }",
    "      if ($norm -match '[^\\x00-\\x7F]') { [Console]::Error.WriteLine('ARCHIVE_NON_ASCII_PS_FALLBACK: ' + $name); exit 1 }",
    '      $extAttr = [int64]$e.ExternalAttributes; $unixMode = (($extAttr -shr 16) -band 0xF000)',
    '      if ($unixMode -eq 0xA000 -or (($extAttr -band 0x0400) -ne 0) -or ($unixMode -ne 0 -and $unixMode -ne 0x8000 -and $unixMode -ne 0x4000)) { [Console]::Error.WriteLine("SymlinkOrSpecial: " + $name); exit 1 }',
    '      $tp = [IO.Path]::GetFullPath((Join-Path $destFull $name))',
    '      if (-not ($tp.Equals($destFull, [StringComparison]::OrdinalIgnoreCase) -or $tp.StartsWith($destPrefix, [StringComparison]::OrdinalIgnoreCase))) { [Console]::Error.WriteLine("Escape: " + $name); exit 1 }',
    '    }',
    '  } finally { $zip.Dispose() }',
    '  [System.IO.Compression.ZipFile]::ExtractToDirectory($env:FF_ARCHIVE, $env:FF_DEST)',
    '  exit 0',
    '} catch { [Console]::Error.WriteLine($_.Exception.ToString()); exit 1 }'
  ].join('\n')

  const res = spawnSync(psExe, ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', psScript], {
    env: buildCleanPowerShellEnv(opts.env ?? process.env, {
      FF_ARCHIVE: path.resolve(archivePath),
      FF_DEST: path.resolve(tempDir)
    }),
    encoding: 'utf8',
    windowsHide: true,
    timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
  })
  if (res.error) {
    throw createCodedError(res.error.code === 'ETIMEDOUT' ? 'PowerShell 解压超时' : `PowerShell 解压失败: ${res.error.message}`, res.error.code || 'ARCHIVE_EXTRACT_FAILED')
  }
  if (res.status !== 0) {
    throw createCodedError(`PowerShell 解压返回非零退出码 (${res.status}): ${(res.stderr || '').trim()}`, 'ARCHIVE_EXTRACT_FAILED')
  }
}

/** 统一安全归档解压（支持 .zip 与 .tar.gz/.tgz，§3.1-2/3） */
function extractArchiveSafe(archivePath, targetDir, opts = {}) {
  const platform = opts.platform ?? process.platform
  const absArchive = path.resolve(archivePath)
  const absTarget = path.resolve(targetDir)
  const lower = absArchive.toLowerCase()
  const isZip = lower.endsWith('.zip')
  const isTarGz = lower.endsWith('.tar.gz') || lower.endsWith('.tgz')
  if (!isZip && !isTarGz) throw createCodedError(`不支持的归档格式: ${absArchive}`, 'ARCHIVE_UNSUPPORTED_FORMAT')

  const statBefore = fs.lstatSync(absArchive, { bigint: true })
  if (!statBefore.isFile() || statBefore.size <= 0n) {
    throw createCodedError(`归档文件缺失或为空: ${absArchive}`, 'ARCHIVE_EMPTY')
  }

  const entries = inspectArchiveEntries(absArchive, opts)
  const { expectedEntryCount, declaredTotalBytes } = assertSafeArchiveEntries(entries, {
    platform,
    archiveKind: isZip ? 'zip' : 'tar.gz'
  })
  if (expectedEntryCount === 0) throw createCodedError(`归档不包含任何有效文件条目: ${absArchive}`, 'ARCHIVE_EMPTY')

  let tempDir = `${absTarget}.tmp-${randomHex8()}`
  runPreflightProbe(tempDir, declaredTotalBytes, isZip)
  fs.mkdirSync(tempDir, { recursive: true })

  try {
    if (platform === 'win32') {
      const tarExe = resolveWinTarExe(opts.deps)
      if (isTarGz) {
        if (!tarExe) throw createCodedError('Windows 缺失 System32\\tar.exe，拒绝解压 .tar.gz（无 PowerShell 回退）', 'WIN_TAR_NOT_FOUND')
        const res = spawnSync(tarExe, ['-xf', absArchive, '-C', tempDir], {
          shell: false,
          windowsHide: true,
          encoding: 'utf8',
          timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
        })
        if (res.error || res.status !== 0) {
          throw createCodedError(`tar.exe 解压 .tar.gz 失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, res.error?.code || 'ARCHIVE_EXTRACT_FAILED')
        }
      } else {
        let needFallback = !tarExe || opts.forceBackend === 'powershell'
        if (!needFallback) {
          const res = spawnSync(tarExe, ['-xf', absArchive, '-C', tempDir], {
            shell: false,
            windowsHide: true,
            encoding: 'utf8',
            timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
          })
          if (res.error && res.error.code === 'ETIMEDOUT') throw createCodedError('tar.exe 解压超时', 'ETIMEDOUT')
          if (res.error || res.status !== 0 || collectBusinessFiles(tempDir).length === 0) needFallback = true
        }
        if (needFallback) {
          safeRemovePath(tempDir)
          if (fs.existsSync(tempDir)) {
            try { fs.renameSync(tempDir, `${absTarget}.orphan-${randomHex8()}`) } catch (_) {}
            tempDir = `${absTarget}.tmp-${randomHex8()}`
          }
          fs.mkdirSync(tempDir, { recursive: true })
          extractZipViaPowerShell(absArchive, tempDir, entries, opts, absTarget)
        }
      }
    } else if (isTarGz || platform === 'darwin') {
      const res = spawnSync('tar', ['-xf', absArchive, '-C', tempDir], {
        shell: false,
        encoding: 'utf8',
        timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
      })
      if (res.error || res.status !== 0) {
        throw createCodedError(`tar 解压失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, res.error?.code || 'ARCHIVE_EXTRACT_FAILED')
      }
    } else {
      const res = spawnSync('unzip', ['-q', absArchive, '-d', tempDir], {
        shell: false,
        encoding: 'utf8',
        timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
      })
      if (res.error || (res.status !== null && res.status >= 2)) {
        throw createCodedError(`unzip 解压失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, res.error?.code || 'ARCHIVE_EXTRACT_FAILED')
      }
    }

    const statAfter = fs.lstatSync(absArchive, { bigint: true })
    if (
      !statAfter.isFile() ||
      statAfter.size !== statBefore.size ||
      statAfter.mtimeNs !== statBefore.mtimeNs ||
      statAfter.ctimeNs !== statBefore.ctimeNs ||
      (statBefore.ino !== 0n && statAfter.ino !== statBefore.ino)
    ) {
      throw createCodedError(`归档文件在解压过程中发生变更: ${absArchive}`, 'ARCHIVE_MUTATED')
    }
    verifyExtractedFiles(tempDir, expectedEntryCount, platform)
    replaceDirectory(tempDir, absTarget)
  } finally {
    if (fs.existsSync(tempDir)) safeRemovePath(tempDir)
  }
}

function collectExpectedSourceEntries(srcPath) {
  const absSrc = path.resolve(srcPath)
  const st = fs.lstatSync(absSrc)
  const baseName = path.basename(absSrc)
  const files = []
  if (st.isFile()) {
    if (!isArchiveMetadataPath(baseName)) files.push(baseName)
    return files
  }
  if (!st.isDirectory()) throw createCodedError(`不支持压缩非常规文件或目录: ${absSrc}`, 'ARCHIVE_UNSUPPORTED_SOURCE')
  const walk = (cur, relPrefix) => {
    for (const ent of fs.readdirSync(cur, { withFileTypes: true })) {
      const full = path.join(cur, ent.name)
      const rel = `${relPrefix}/${ent.name}`
      const childSt = fs.lstatSync(full)
      if (childSt.isDirectory()) walk(full, rel)
      else if (childSt.isFile() && !isArchiveMetadataPath(rel)) files.push(rel)
    }
  }
  walk(absSrc, baseName)
  return files.sort()
}

/** 校验 .zip 与源路径按同排除谓词（排除目录、._*、__MACOSX/）的常规文件条目集合完全闭合（§3.1-4） */
function verifyZipArchiveClosure(archivePath, expectedEntries, opts = {}) {
  const st = fs.statSync(archivePath)
  if (!st.isFile() || st.size <= 0) {
    throw createCodedError(`压缩产出归档为空或非常规文件: ${archivePath}`, 'ARCHIVE_EMPTY_OUTPUT')
  }
  const rawEntries = inspectArchiveEntries(archivePath, opts)
  const actualEntries = []
  for (const e of rawEntries) {
    if (e.isDir || e.type === 'd') continue
    const { normalized } = normalizeArchiveEntryPath(e.rawPath, opts.platform ?? process.platform)
    if (normalized && !isArchiveMetadataPath(normalized)) actualEntries.push(normalized)
  }
  actualEntries.sort()
  if (actualEntries.length !== expectedEntries.length) {
    throw createCodedError(`压缩归档条目数不闭合: 预期 ${expectedEntries.length}, 实际 ${actualEntries.length}`, 'ARCHIVE_CLOSURE_MISMATCH')
  }
  for (let i = 0; i < expectedEntries.length; i++) {
    if (actualEntries[i] !== expectedEntries[i]) {
      throw createCodedError(`压缩归档条目集合不一致: 预期 ${expectedEntries[i]}, 实际 ${actualEntries[i]}`, 'ARCHIVE_CLOSURE_MISMATCH')
    }
  }
}

/** 安全 .zip 压缩（§3.1-4）：源外判定、.tmp-<8hex>.zip 原子落位、bsdtar/PS5.1 二分策略、.NET ZipFile.OpenRead 闭合校验 */
function compressZipSafe(srcPath, destArchive, opts = {}) {
  const platform = opts.platform ?? process.platform
  const absSrc = path.resolve(srcPath)
  const absDest = path.resolve(destArchive)
  if (!absDest.toLowerCase().endsWith('.zip')) {
    throw createCodedError(`compressZipSafe 目标必须以 .zip 结尾: ${absDest}`, 'ARCHIVE_INVALID_DEST')
  }
  const srcStat = fs.lstatSync(absSrc)
  if (path.dirname(absSrc) === absSrc) {
    throw createCodedError(`禁止直接压缩磁盘或共享根目录: ${absSrc}`, 'ARCHIVE_UNSUPPORTED_SOURCE')
  }
  if (srcStat.isDirectory() && isWithinRoot(absSrc, absDest, platform)) {
    throw createCodedError(`压缩目标路径禁止位于源目录内部: src=${absSrc}, dest=${absDest}`, 'ARCHIVE_DEST_INSIDE_SRC')
  }
  const expectedEntries = collectExpectedSourceEntries(absSrc)
  if (expectedEntries.length === 0) {
    throw createCodedError(`源路径不包含任何可压缩常规文件: ${absSrc}`, 'ARCHIVE_EMPTY_SOURCE')
  }

  fs.mkdirSync(path.dirname(absDest), { recursive: true })
  const destBaseNoExt = path.basename(absDest, '.zip')
  const tmpZip = path.join(path.dirname(absDest), `${destBaseNoExt}.tmp-${randomHex8()}.zip`)
  let singleFileStageDir = null

  try {
    if (platform === 'win32') {
      const tarExe = opts.forceBackend === 'powershell' ? null : resolveWinTarExe(opts.deps)
      if (tarExe && opts.forceBackend !== 'powershell') {
        const res = spawnSync(
          tarExe,
          ['--format', 'zip', '-cf', tmpZip, '-C', path.dirname(absSrc), path.basename(absSrc)],
          { shell: false, windowsHide: true, encoding: 'utf8', timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS }
        )
        if (res.error || res.status !== 0) {
          throw createCodedError(`bsdtar --format zip 压缩失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, 'ARCHIVE_COMPRESS_FAILED')
        }
      } else {
        const psExe = resolveWinPowerShellExe(opts.deps)
        let psSrcDir = absSrc
        let includeBaseDir = '$true'
        if (srcStat.isFile()) {
          singleFileStageDir = path.join(path.dirname(absDest), `${destBaseNoExt}.tmp-${randomHex8()}`)
          fs.mkdirSync(singleFileStageDir, { recursive: true })
          const baseName = path.basename(absSrc)
          fs.copyFileSync(absSrc, path.join(singleFileStageDir, baseName))
          const stagedList = fs.readdirSync(singleFileStageDir)
          if (stagedList.length !== 1 || stagedList[0] !== baseName) {
            throw createCodedError(`单文件压缩临时父目录断言失败: ${JSON.stringify(stagedList)}`, 'ARCHIVE_STAGE_ASSERT_FAILED')
          }
          psSrcDir = singleFileStageDir
          includeBaseDir = '$false'
        }
        const psScript = [
          "$OutputEncoding = [Text.Encoding]::UTF8; [Console]::OutputEncoding = [Text.Encoding]::UTF8; $ErrorActionPreference = 'Stop'",
          'try {',
          '  Add-Type -AssemblyName System.IO.Compression.FileSystem',
          `  [System.IO.Compression.ZipFile]::CreateFromDirectory($env:FF_SRC, $env:FF_DEST, [System.IO.Compression.CompressionLevel]::Optimal, ${includeBaseDir})`,
          '  exit 0',
          '} catch { [Console]::Error.WriteLine($_.Exception.ToString()); exit 1 }'
        ].join('\n')
        const res = spawnSync(psExe, ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', psScript], {
          env: buildCleanPowerShellEnv(opts.env ?? process.env, { FF_SRC: psSrcDir, FF_DEST: tmpZip }),
          encoding: 'utf8',
          windowsHide: true,
          timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
        })
        if (res.error || res.status !== 0) {
          throw createCodedError(`PowerShell CreateFromDirectory 压缩失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, 'ARCHIVE_COMPRESS_FAILED')
        }
      }
    } else {
      const res = spawnSync('zip', ['-qr', tmpZip, path.basename(absSrc)], {
        cwd: path.dirname(absSrc),
        shell: false,
        encoding: 'utf8',
        timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
      })
      if (res.error || res.status !== 0) {
        throw createCodedError(`zip 压缩失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, 'ARCHIVE_COMPRESS_FAILED')
      }
    }

    verifyZipArchiveClosure(tmpZip, expectedEntries, opts)
    replaceFileAtomic(tmpZip, absDest)
  } finally {
    if (singleFileStageDir && fs.existsSync(singleFileStageDir)) safeRemovePath(singleFileStageDir)
    if (fs.existsSync(tmpZip)) safeRemovePath(tmpZip)
  }
}

/** 压缩目录或文件为 .zip 或 .tar.gz（§3.1-4 / §3.5） */
function compressToArchive(srcDirOrFile, destArchive, opts = {}) {
  const absSrc = path.resolve(srcDirOrFile)
  const absDest = path.resolve(destArchive)
  if (absDest.toLowerCase().endsWith('.zip')) {
    compressZipSafe(absSrc, absDest, opts)
    return
  }
  if (absDest.toLowerCase().endsWith('.tar.gz') || absDest.toLowerCase().endsWith('.tgz')) {
    const platform = opts.platform ?? process.platform
    const isDir = fs.lstatSync(absSrc).isDirectory()
    if (isDir && isWithinRoot(absSrc, absDest, platform)) {
      throw createCodedError(`压缩目标路径禁止位于源目录内部: src=${absSrc}, dest=${absDest}`, 'ARCHIVE_DEST_INSIDE_SRC')
    }
    fs.mkdirSync(path.dirname(absDest), { recursive: true })
    const tmpTar = `${absDest}.tmp-${randomHex8()}`
    const workDir = isDir ? absSrc : path.dirname(absSrc)
    const entryArg = isDir ? '.' : path.basename(absSrc)
    try {
      const tarBin = platform === 'win32' ? resolveWinTarExe(opts.deps) : 'tar'
      if (!tarBin) throw createCodedError('Windows 缺失 System32\\tar.exe，无法打包 .tar.gz', 'WIN_TAR_NOT_FOUND')
      const res = spawnSync(tarBin, ['-czf', tmpTar, entryArg], {
        cwd: workDir,
        shell: false,
        windowsHide: true,
        encoding: 'utf8',
        timeout: opts.timeoutMs ?? DEFAULT_ARCHIVE_TIMEOUT_MS
      })
      if (res.error || res.status !== 0) {
        throw createCodedError(`tar 压缩失败 (exit=${res.status}): ${res.error?.message || (res.stderr || '').trim()}`, 'ARCHIVE_COMPRESS_FAILED')
      }
      const st = fs.statSync(tmpTar)
      if (!st.isFile() || st.size <= 0) throw createCodedError(`tar 压缩产出为空: ${tmpTar}`, 'ARCHIVE_EMPTY_OUTPUT')
      replaceFileAtomic(tmpTar, absDest)
    } finally {
      if (fs.existsSync(tmpTar)) safeRemovePath(tmpTar)
    }
    return
  }
  throw createCodedError(`不支持的目标归档格式: ${absDest}`, 'ARCHIVE_UNSUPPORTED_FORMAT')
}

/** 返回指定目标平台必需的引擎四件套精确相对路径（§3.5 / AC-7） */
function getRequiredEngineRelPaths(platformKey) {
  const exe = String(platformKey).startsWith('win32') ? '.exe' : ''
  return [
    `firefly-ai-engine${exe}`,
    `build/extraResources/bin/fastfetch/fastfetch${exe}`,
    `build/extraResources/bin/llama-model-download/llama-model-download${exe}`,
    'build/extraResources/configs/resources.bom.json'
  ]
}

/** 强门禁：校验目录内引擎四件套均为常规非符号链接文件且 size > 0（§3.5 / AC-7） */
function validateEngineRequiredFiles(rootDir, platformKey) {
  const absRoot = path.resolve(rootDir)
  const missingOrInvalid = []
  for (const rel of getRequiredEngineRelPaths(platformKey)) {
    const full = path.join(absRoot, ...rel.split('/'))
    let st
    try {
      st = fs.lstatSync(full)
    } catch (err) {
      missingOrInvalid.push(`${rel} (${err.code === 'ENOENT' ? '缺失' : err.message})`)
      continue
    }
    if (st.isSymbolicLink()) missingOrInvalid.push(`${rel} (禁止符号链接)`)
    else if (!st.isFile()) missingOrInvalid.push(`${rel} (非常规文件)`)
    else if (st.size <= 0) missingOrInvalid.push(`${rel} (0 字节空文件)`)
  }
  if (missingOrInvalid.length > 0) {
    throw createCodedError(
      `[engine-publish-gate] ${platformKey} 缺失或无效必需产物 (${absRoot}): ${missingOrInvalid.join(', ')}`,
      'ENGINE_REQUIRED_FILES_INVALID'
    )
  }
}

/** 现成归档直传分支校验：按 §3.1 安全解压至新建临时目录，逐件校验四件套精确路径非空，finally 必清理 */
function validatePrebuiltEngineArchive(archivePath, platformKey, opts = {}) {
  const absArchive = path.resolve(archivePath)
  const st = fs.lstatSync(absArchive)
  if (!st.isFile() || st.size <= 0) {
    throw createCodedError(`[engine-publish-gate] ${platformKey} 直传归档缺失或为空: ${absArchive}`, 'ENGINE_ARCHIVE_INVALID')
  }
  const tempExtractDir = path.join(os.tmpdir(), `ff-engine-verify-${platformKey}.tmp-${randomHex8()}`)
  try {
    extractArchiveSafe(absArchive, tempExtractDir, opts)
    const mainExe = String(platformKey).startsWith('win32') ? 'firefly-ai-engine.exe' : 'firefly-ai-engine'
    let effectiveRoot = tempExtractDir
    if (!fs.existsSync(path.join(tempExtractDir, mainExe)) && !fs.existsSync(path.join(tempExtractDir, 'build'))) {
      const topEntries = fs.readdirSync(tempExtractDir, { withFileTypes: true }).filter(e => !isBusinessNoiseName(e.name))
      if (topEntries.length === 1 && topEntries[0].isDirectory()) {
        effectiveRoot = path.join(tempExtractDir, topEntries[0].name)
      }
    }
    validateEngineRequiredFiles(effectiveRoot, platformKey)
  } finally {
    safeRemovePath(tempExtractDir)
  }
}

function parseArgs(argv) {
  const out = { dryRun: false, force: false }
  const rest = []
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--dry-run') out.dryRun = true
    else if (a === '--force' || a === '--overwrite') out.force = true
    else if (a === '--fr') out.frDir = path.resolve(argv[++i])
    else if (a === '--version') out.version = argv[++i]
    else rest.push(a)
  }
  out.distDir = rest[0] && path.resolve(rest[0])
  return out
}

function readEngineVersion() {
  const pkgPath = path.resolve(__dirname, '../package.json')
  if (fs.existsSync(pkgPath)) {
    try {
      const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'))
      if (pkg.version) return pkg.version
    } catch (_) {}
  }
  return '1.0.0'
}

async function main() {
  const opts = parseArgs(process.argv.slice(2))
  const version = opts.version ? String(opts.version).replace(/^v/, 'v') : `v${readEngineVersion()}`
  const frDir = opts.frDir || process.env.UNISOURCE_REPO_DIR || path.resolve(__dirname, '../../firefly-resources')
  if (!fs.existsSync(frDir)) throw new Error(`未找到 firefly-resources 目录: ${frDir}`)
  const publishCli = path.join(frDir, 'publish-resources.js')
  if (!fs.existsSync(publishCli)) throw new Error(`未找到发布工具: ${publishCli}`)

  log(`🚀 开始处理 Firefly AI Engine (${version}) 聚合发布...`)
  const artifactsDir = opts.distDir || path.resolve(process.cwd(), 'dist/artifacts')
  const stagedDir = path.resolve(process.cwd(), 'dist/staged-packages')
  fs.mkdirSync(stagedDir, { recursive: true })

  const assets = {}

  // 1. 目录打包分支：压缩前强校验四件套为常规非空文件
  const dirTargets = [
    { platformKey: 'darwin-arm64', dirs: ['firefly-ai-engine-aarch64-apple-darwin'], ext: 'tar.gz' },
    { platformKey: 'darwin-x64', dirs: ['firefly-ai-engine-x86_64-apple-darwin'], ext: 'tar.gz' },
    { platformKey: 'win32-x64', dirs: ['firefly-ai-engine-windows-x64'], ext: 'zip' },
    {
      platformKey: 'linux-x64',
      dirs: ['firefly-ai-engine-linux-x64', 'firefly-ai-engine-linux-x64-deb', 'firefly-ai-engine-linux-deb'],
      ext: 'tar.gz'
    },
    {
      platformKey: 'linux-arm64',
      dirs: ['firefly-ai-engine-linux-arm64', 'firefly-ai-engine-linux-arm64-deb'],
      ext: 'tar.gz'
    }
  ]
  for (const { platformKey, dirs, ext } of dirTargets) {
    const matchedDir = dirs.map(d => path.join(artifactsDir, d)).find(p => fs.existsSync(p))
    if (!matchedDir) continue
    validateEngineRequiredFiles(matchedDir, platformKey)
    const archiveName = `firefly-ai-engine-${version}-${platformKey}.${ext}`
    const archivePath = path.join(stagedDir, archiveName)
    log(`📦 正在打包 ${platformKey} -> ${archiveName}`)
    compressToArchive(matchedDir, archivePath)
    assets[platformKey] = ext === 'zip' ? archivePath : { path: archivePath, ext }
  }

  // 现成归档直传分支：严格校验扩展名、排除残留/符号链接、防同平台重复候选、安全解压并逐件校验四件套
  if (Object.keys(assets).length === 0) {
    log(`⚠️ 提示: 在 ${artifactsDir} 未扫描到构建构件，检查是否有单独文件传入...`)
    if (fs.existsSync(artifactsDir)) {
      const directRules = [
        { platformKey: 'win32-x64', match: lower => (lower.includes('win32-x64') || lower.includes('windows-x64')) && lower.endsWith('.zip'), ext: 'zip' },
        { platformKey: 'darwin-arm64', match: lower => lower.includes('darwin-arm64') && lower.endsWith('.tar.gz'), ext: 'tar.gz' },
        { platformKey: 'darwin-x64', match: lower => lower.includes('darwin-x64') && lower.endsWith('.tar.gz'), ext: 'tar.gz' },
        { platformKey: 'linux-x64', match: lower => lower.includes('linux-x64') && lower.endsWith('.tar.gz'), ext: 'tar.gz' },
        { platformKey: 'linux-arm64', match: lower => lower.includes('linux-arm64') && lower.endsWith('.tar.gz'), ext: 'tar.gz' }
      ]
      for (const f of fs.readdirSync(artifactsDir).sort()) {
        if (RESIDUAL_ARTIFACT_REGEX.test(f)) continue
        const full = path.join(artifactsDir, f)
        let st
        try {
          st = fs.lstatSync(full)
        } catch (_) {
          continue
        }
        if (st.isSymbolicLink() || !st.isFile()) continue
        const lowerName = f.toLowerCase()
        const matched = directRules.filter(rule => rule.match(lowerName))
        if (matched.length === 0) continue
        if (matched.length > 1) {
          throw createCodedError(
            `[engine-publish-gate] 直传归档文件名同时命中多个平台规则 (${matched.map(r => r.platformKey).join(', ')}): ${f}`,
            'ENGINE_AMBIGUOUS_ARCHIVE'
          )
        }
        const rule = matched[0]
        if (assets[rule.platformKey]) {
          throw createCodedError(
            `[engine-publish-gate] 检测到同平台 (${rule.platformKey}) 存在多个候选直传归档，禁止静默覆盖: ${f}`,
            'ENGINE_DUPLICATE_ARCHIVE'
          )
        }
        validatePrebuiltEngineArchive(full, rule.platformKey)
        assets[rule.platformKey] = rule.ext === 'zip' ? full : { path: full, ext: rule.ext }
      }
    }
  }

  if (Object.keys(assets).length === 0) {
    throw new Error(`未收集到任何平台的 ${RESOURCE_ID} 构件，发布中止`)
  }
  log(`✅ 收集到以下平台构件: ${Object.keys(assets).join(', ')}`)

  // 2. 组装 manifest
  const manifest = {
    schema: 1,
    purpose: `Firefly AI Engine ${version} 多平台矩阵发布`,
    resources: { [RESOURCE_ID]: { version, ext: 'zip', assets } }
  }
  const manifestsDir = path.join(frDir, 'manifests')
  fs.mkdirSync(manifestsDir, { recursive: true })
  const manifestPath = path.join(manifestsDir, `engine-${version}.json`)
  fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2))
  log(`📄 清单已生成: ${manifestPath}`)

  // 3. 执行发布 (publish-resources.js 双端发布)
  const pubArgs = [publishCli, '--manifest', manifestPath]
  if (opts.dryRun) pubArgs.push('--dry-run')
  if (opts.force) pubArgs.push('--force')
  log('🚀 正在调用统一中心发布管线...')
  const pub = spawnSync(process.execPath, pubArgs, { stdio: 'inherit', env: process.env })
  if (pub.status !== 0) throw new Error(`发布至统一资源中心失败 (exit code: ${pub.status})`)

  // 4. Git 提交并推送 index.json
  if (opts.dryRun) {
    log('🔍 [dry-run] 模式，跳过提交 index.json')
    return
  }
  const gitEmail = spawnSync('git', ['-C', frDir, 'config', 'user.email'], { encoding: 'utf8' }).stdout.trim()
  if (!gitEmail) {
    spawnSync('git', ['-C', frDir, 'config', 'user.email', 'github-actions[bot]@users.noreply.github.com'])
    spawnSync('git', ['-C', frDir, 'config', 'user.name', 'github-actions[bot]'])
  }
  const indexPath = path.join(frDir, 'index.json')
  const updatedIndex = JSON.parse(fs.readFileSync(indexPath, 'utf8'))
  const updatedEngineEntry = updatedIndex.resources && updatedIndex.resources[RESOURCE_ID]
  const updatedAt = updatedIndex.updatedAt
  const manifestRelPath = path.relative(frDir, manifestPath)
  const manifestContent = fs.existsSync(manifestPath) ? fs.readFileSync(manifestPath, 'utf8') : null
  const sourcePath = path.join(frDir, 'sources', 'firefly-ai-engine.json')
  const sourceContent = fs.existsSync(sourcePath) ? fs.readFileSync(sourcePath, 'utf8') : null

  spawnSync('git', ['-C', frDir, 'add', 'index.json', 'sources/firefly-ai-engine.json', 'manifests'], { stdio: 'inherit' })
  const status = spawnSync('git', ['-C', frDir, 'status', '--porcelain', '--', 'index.json'], { encoding: 'utf8' }).stdout.trim()
  if (status) {
    log('📝 提交并推送 firefly-resources index.json...')
    const commitMsg = `ci: 发布 ${RESOURCE_ID} ${version} 多平台构件`
    spawnSync('git', ['-C', frDir, 'commit', '-m', commitMsg], { stdio: 'inherit' })
    let pushed = false
    for (let attempt = 1; attempt <= 5; attempt++) {
      const push = spawnSync('git', ['-C', frDir, 'push', 'origin', 'HEAD'], { stdio: 'inherit' })
      if (push.status === 0) {
        pushed = true
        break
      }
      log(`⚠️ 第 ${attempt}/5 次推送冲突，拉取最新 origin/master 并重新合并 index.json...`)
      const fetchRes = spawnSync('git', ['-C', frDir, 'fetch', 'origin', 'master'], { stdio: 'inherit' })
      if (fetchRes.status !== 0) throw new Error(`git fetch 失败 (exit=${fetchRes.status})`)
      const resetRes = spawnSync('git', ['-C', frDir, 'reset', '--hard', 'origin/master'], { stdio: 'inherit' })
      if (resetRes.status !== 0) throw new Error(`git reset 失败 (exit=${resetRes.status})`)
      if (updatedEngineEntry) {
        const freshIndex = JSON.parse(fs.readFileSync(indexPath, 'utf8'))
        freshIndex.resources = freshIndex.resources || {}
        freshIndex.resources[RESOURCE_ID] = updatedEngineEntry
        if (updatedAt) freshIndex.updatedAt = updatedAt
        fs.writeFileSync(indexPath, JSON.stringify(freshIndex, null, 2) + '\n', 'utf8')
      }
      if (manifestContent !== null) {
        fs.mkdirSync(path.dirname(path.join(frDir, manifestRelPath)), { recursive: true })
        fs.writeFileSync(path.join(frDir, manifestRelPath), manifestContent, 'utf8')
      }
      if (sourceContent !== null) {
        fs.mkdirSync(path.dirname(sourcePath), { recursive: true })
        fs.writeFileSync(sourcePath, sourceContent, 'utf8')
      }
      spawnSync('git', ['-C', frDir, 'add', 'index.json', 'sources/firefly-ai-engine.json', 'manifests'], { stdio: 'inherit' })
      const reCommit = spawnSync('git', ['-C', frDir, 'commit', '-m', commitMsg], { stdio: 'inherit' })
      if (reCommit.status !== 0) throw new Error(`git commit 重试失败 (exit=${reCommit.status})`)
    }
    if (!pushed) throw new Error('推送 firefly-resources 连续 5 次冲突失败')
    log('🎉 统一资源中心索引更新推送完成！')
  } else {
    log('ℹ️ index.json 无变化，跳过提交')
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === __filename
if (isMain) {
  main().catch(err => {
    console.error(`❌ 执行失败: ${err.message}`)
    process.exit(1)
  })
}

export {
  RESIDUAL_ARTIFACT_REGEX,
  resolveWinTarExe,
  resolveWinPowerShellExe,
  buildCleanPowerShellEnv,
  normalizeArchiveEntryPath,
  isWithinRoot,
  inspectArchiveEntries,
  assertSafeArchiveEntries,
  collectBusinessFiles,
  verifyExtractedFiles,
  extractArchiveSafe,
  compressZipSafe,
  compressToArchive,
  getRequiredEngineRelPaths,
  validateEngineRequiredFiles,
  validatePrebuiltEngineArchive,
  main
}
