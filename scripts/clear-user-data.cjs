'use strict'

/**
 * 清除萤核 AI 引擎 (Firefly AI Engine) 的本地用户数据目录
 * 用于测试全新安装/初始化场景或清理残留配置与运行态缓存
 *
 * 目标路径（与 src-tauri/src/resource_scope.rs 的环境隔离策略保持一致）：
 *   生产环境（--prod / --env=production）：com.firefly.ai-engine
 *   开发环境（默认 / --dev / --env=development）：com.firefly.ai-engine_development
 *   灰度环境（--env=canary）：com.firefly.ai-engine_canary
 *   Worktree 隔离（--worktree=<name> 或 WORKTREE_NAME，非 main/master）：追加 _<worktree>
 *   显式覆盖：环境变量 FIREFLY_ENGINE_DATA_DIR
 *
 *   Windows:
 *     - 主数据目录: %APPDATA%\<目录名>   (config.json / engines / models / logs / run)
 *     - WebView缓存: %LOCALAPPDATA%\<目录名> (EBWebView)
 *   macOS:
 *     - 主数据目录: ~/Library/Application Support/<目录名>
 *     - 缓存目录:   ~/Library/Caches/<目录名>
 *   Linux:
 *     - 主数据目录: ${XDG_DATA_HOME:-~/.local/share}/<目录名>
 *     - 缓存目录:   ${XDG_CACHE_HOME:-~/.cache}/<目录名>
 *
 * 使用方法:
 *   node scripts/clear-user-data.cjs                # 默认清理开发环境数据（保护生产数据）
 *   node scripts/clear-user-data.cjs --prod         # 清理生产环境数据
 *   node scripts/clear-user-data.cjs --keep-models  # 清理配置/引擎/日志/缓存，保留 models 目录
 *   node scripts/clear-user-data.cjs --force        # 自动结束占用该目录的引擎进程后再删除
 *   node scripts/clear-user-data.cjs --dry-run      # 仅预览目标路径与占用进程，不执行删除
 */

const fs = require('fs')
const path = require('path')
const { spawnSync } = require('child_process')

const APP_IDENTIFIER = 'com.firefly.ai-engine'
const MAX_WORKTREE_SEGMENT_LEN = 48

function sanitizeWorktreeSegment(raw) {
  const trimmed = String(raw || '').trim()
  if (!trimmed) return null
  const lower = trimmed.toLowerCase()
  if (lower === 'main' || lower === 'master') return null
  let cleaned = lower
    .replace(/[^a-z0-9_-]+/g, '-')
    .replace(/-+/g, '-')
    .replace(/^[-_]+|[-_]+$/g, '')
  if (cleaned.length > MAX_WORKTREE_SEGMENT_LEN) {
    cleaned = cleaned.slice(0, MAX_WORKTREE_SEGMENT_LEN).replace(/^[-_]+|[-_]+$/g, '')
  }
  if (!cleaned || cleaned === 'main' || cleaned === 'master') return null
  return cleaned
}

function normalizeEnvName(appEnv) {
  const rawEnv = String(appEnv || 'development').trim().toLowerCase()
  if (rawEnv.includes('prod')) return 'production'
  if (rawEnv.includes('can') || rawEnv.includes('gray')) return 'canary'
  if (rawEnv.includes('dev')) return 'development'
  return sanitizeWorktreeSegment(rawEnv) || 'development'
}

function resolveDirName(appEnv, worktreeName) {
  const normalizedEnv = normalizeEnvName(appEnv)
  const wt = sanitizeWorktreeSegment(worktreeName)
  if (normalizedEnv === 'production') {
    return wt ? `${APP_IDENTIFIER}_${wt}` : APP_IDENTIFIER
  }
  return wt ? `${APP_IDENTIFIER}_${normalizedEnv}_${wt}` : `${APP_IDENTIFIER}_${normalizedEnv}`
}

function parseArgs() {
  let force = false
  let keepModels = false
  let dryRun = false
  let explicitProd = false
  let appEnv = 'development'
  let worktreeName = process.env.WORKTREE_NAME || ''
  for (const arg of process.argv.slice(2)) {
    if (arg === '--force' || arg === '-f') {
      force = true
    } else if (arg === '--keep-models') {
      keepModels = true
    } else if (arg === '--dry-run') {
      dryRun = true
    } else if (arg === '--prod' || arg === '--production') {
      appEnv = 'production'
      explicitProd = true
    } else if (arg === '--dev' || arg === '--development') {
      appEnv = 'development'
    } else if (arg.startsWith('--env=')) {
      appEnv = arg.slice('--env='.length)
    } else if (arg.startsWith('--worktree=')) {
      worktreeName = arg.slice('--worktree='.length)
    }
  }
  const normalizedEnv = normalizeEnvName(appEnv)
  if (normalizedEnv === 'production' && !explicitProd) {
    console.error('安全保护：清理生产环境数据必须显式传入 --prod 参数，防止误删生产数据。')
    process.exit(1)
  }
  return { force, keepModels, dryRun, explicitProd, appEnv: normalizedEnv, worktreeName }
}

/** 校验显式 FIREFLY_ENGINE_DATA_DIR 安全性：必须绝对路径且禁止指向根目录/用户主目录/AppData 根目录 */
function assertSafeExplicitDataDir(rawDir, dataBase, explicitProd) {
  if (!path.isAbsolute(rawDir)) {
    console.error(`安全保护：FIREFLY_ENGINE_DATA_DIR 必须为绝对路径，当前为: ${rawDir}`)
    process.exit(1)
  }
  const resolved = path.resolve(rawDir)
  const parsedRoot = path.parse(resolved).root
  const homeDir = process.env.HOME || process.env.USERPROFILE || ''
  const forbidden = [parsedRoot, homeDir, dataBase].filter(Boolean).map(p => path.resolve(p).toLowerCase())
  if (forbidden.includes(resolved.toLowerCase())) {
    console.error(`安全保护：拒绝清理高危根目录: ${resolved}`)
    process.exit(1)
  }
  if (dataBase) {
    const prodDir = path.resolve(path.join(dataBase, APP_IDENTIFIER)).toLowerCase()
    if (resolved.toLowerCase() === prodDir && !explicitProd) {
      console.error('安全保护：FIREFLY_ENGINE_DATA_DIR 指向生产数据目录，必须显式传入 --prod 才允许清理。')
      process.exit(1)
    }
  }
  return resolved
}

/** 推导引擎用户数据目录与本地缓存目录 */
function getEngineDataPaths(appEnv, worktreeName, explicitProd) {
  const dirName = resolveDirName(appEnv, worktreeName)
  const platform = process.platform
  let dataBase
  let cacheBase

  if (platform === 'darwin') {
    const home = process.env.HOME || ''
    dataBase = path.join(home, 'Library', 'Application Support')
    cacheBase = path.join(home, 'Library', 'Caches')
  } else if (platform === 'win32') {
    dataBase =
      process.env.APPDATA ||
      (process.env.USERPROFILE ? path.join(process.env.USERPROFILE, 'AppData', 'Roaming') : '')
    cacheBase =
      process.env.LOCALAPPDATA ||
      (process.env.USERPROFILE ? path.join(process.env.USERPROFILE, 'AppData', 'Local') : '')
  } else {
    const home = process.env.HOME || ''
    dataBase = process.env.XDG_DATA_HOME || path.join(home, '.local', 'share')
    cacheBase = process.env.XDG_CACHE_HOME || path.join(home, '.cache')
  }

  const explicitDataDir = (process.env.FIREFLY_ENGINE_DATA_DIR || '').trim()
  if (explicitDataDir) {
    const safeDir = assertSafeExplicitDataDir(explicitDataDir, dataBase, explicitProd)
    return { dirName, dataDir: safeDir, cacheDir: null }
  }

  if (!dataBase) {
    console.error('无法确定萤核 AI 引擎用户数据目录路径')
    process.exit(1)
  }

  const dataDir = path.join(dataBase, dirName)
  const cacheDir = cacheBase ? path.join(cacheBase, dirName) : null
  return { dirName, dataDir, cacheDir }
}

/**
 * 查找可能占用引擎数据目录的进程（仅 Windows 实现）
 * 判据：① 命令行含目标目录；② 正在运行的 firefly-ai-engine.exe / llama-server.exe 指向目标目录或引擎目录
 */
function findProcessesUsingEngineData(targetDirs) {
  if (process.platform !== 'win32') return []

  const escape = value => String(value).replace(/'/g, "''")
  const targetsArray = targetDirs.map(d => `'${escape(d)}'`).join(', ')
  const script = [
    "$ErrorActionPreference = 'SilentlyContinue'",
    `$targets = @(${targetsArray})`,
    "$ignore = @('powershell.exe','pwsh.exe','wmic.exe','cmd.exe','taskkill.exe','node.exe','conhost.exe')",
    "$engineApps = @('firefly-ai-engine.exe','llama-server.exe')",
    'Get-CimInstance Win32_Process | Where-Object {',
    '  if ($_.Name -in $ignore) { return $false }',
    '  $cmd = $_.CommandLine',
    '  $exe = $_.ExecutablePath',
    '  foreach ($t in $targets) {',
    '    if ($cmd -and $cmd.IndexOf($t, [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }',
    '    if ($exe -and $exe.StartsWith($t, [StringComparison]::OrdinalIgnoreCase)) { return $true }',
    '  }',
    '  if ($_.Name -in $engineApps) { return $true }',
    '  return $false',
    "} | ForEach-Object { '{0}|{1}|{2}' -f $_.ProcessId, $_.Name, $_.CreationDate }"
  ].join('\n')

  const result = spawnSync(
    'powershell.exe',
    ['-NoProfile', '-NonInteractive', '-Command', script],
    {
      encoding: 'utf-8',
      windowsHide: true
    }
  )
  if (result.status !== 0 || !result.stdout) return []

  return result.stdout
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(Boolean)
    .map(line => {
      const [pid, name, startedAt] = line.split('|')
      return { pid: Number(pid), name, startedAt }
    })
    .filter(item => Number.isInteger(item.pid) && item.pid > 0 && item.pid !== process.pid)
}

/** 强制结束进程（含子进程） */
function terminateProcesses(processes) {
  for (const item of processes) {
    const result = spawnSync('taskkill', ['/PID', String(item.pid), '/T', '/F'], {
      encoding: 'utf-8',
      windowsHide: true
    })
    const ok = result.status === 0
    console.log(`  ${ok ? '已结束' : '结束失败'} PID ${item.pid} (${item.name})`)
  }
}

/** 同步等待（避免引入异步流程） */
function sleepSync(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms)
}

/** 带重试的删除：进程刚退出时文件句柄可能尚未释放 */
function removeWithRetry(target, attempts = 3, delayMs = 500) {
  let lastError = null
  for (let i = 1; i <= attempts; i++) {
    try {
      fs.rmSync(target, { recursive: true, force: true, maxRetries: 2, retryDelay: 200 })
      return null
    } catch (err) {
      lastError = err
      if (i < attempts) sleepSync(delayMs)
    }
  }
  return lastError
}

/** 删除目录下除保留白名单外的所有条目 */
function removeDirContentsExcept(dirPath, keepNames) {
  const entries = fs.readdirSync(dirPath)
  for (const entry of entries) {
    if (keepNames.has(entry)) {
      console.log(`  [保留] ${path.join(dirPath, entry)}`)
      continue
    }
    const fullPath = path.join(dirPath, entry)
    const err = removeWithRetry(fullPath)
    if (err) {
      return { target: fullPath, error: err }
    }
  }
  return null
}

function main() {
  const { force, keepModels, dryRun, explicitProd, appEnv, worktreeName } = parseArgs()
  const { dirName, dataDir, cacheDir } = getEngineDataPaths(appEnv, worktreeName, explicitProd)

  const candidateDirs = [dataDir]
  if (cacheDir && cacheDir !== dataDir) {
    candidateDirs.push(cacheDir)
  }

  console.log('┌─ 萤核 AI 引擎用户数据清理 ─────────────────')
  console.log(`│ 目标目录名: ${dirName} (env=${appEnv})`)
  console.log(`│ 模式: ${keepModels ? '保留 models 目录' : '全量清理'}${dryRun ? ' (dry-run)' : ''}`)
  console.log(`│ 主数据目录: ${dataDir}`)
  if (cacheDir && cacheDir !== dataDir) {
    console.log(`│ 本地缓存目录: ${cacheDir}`)
  }
  console.log('└───────────────────────────────────────────')

  const existingDirs = candidateDirs.filter(dir => fs.existsSync(dir))
  if (existingDirs.length === 0) {
    console.log('未发现任何萤核 AI 引擎用户数据目录，无需清理。')
    return
  }

  for (const dir of existingDirs) {
    console.log(`找到目录: ${dir}`)
    try {
      const stats = fs.statSync(dir)
      console.log(`  最后修改: ${stats.mtime.toISOString()}`)
    } catch {
      /* ignore */
    }
  }

  const holders = findProcessesUsingEngineData(existingDirs)
  if (holders.length > 0) {
    console.log('检测到正在运行或占用该目录的引擎进程：')
    for (const item of holders) {
      console.log(`  PID ${item.pid}  ${item.name}  启动于 ${item.startedAt || '未知'}`)
    }
    if (dryRun) {
      console.log('[dry-run] 仅预览，未结束进程也未删除目录。')
      return
    }
    if (!force) {
      console.error('')
      console.error('删除会失败（EPERM/EBUSY）。请先退出萤核 AI 引擎后重试，')
      console.error('或加 --force 让脚本自动结束它们：')
      console.error('  pnpm --filter @firefly/ai-engine clear:user-data -- --force')
      process.exit(1)
    }
    console.log('--force 已启用，正在结束上述进程...')
    terminateProcesses(holders)
    sleepSync(1500)
  }

  if (dryRun) {
    console.log('[dry-run] 仅预览，未执行删除。')
    return
  }

  console.log('正在清理...')
  for (const dir of existingDirs) {
    if (keepModels && dir === dataDir) {
      const failed = removeDirContentsExcept(dir, new Set(['models']))
      if (failed) {
        console.error(`删除失败 (${failed.target}): ${failed.error.message}`)
        process.exit(1)
      }
      console.log(`✅ 已清理 ${dir}（已保留 models 目录）`)
    } else {
      const deleteError = removeWithRetry(dir)
      if (deleteError) {
        console.error(`删除失败 (${dir}): ${deleteError.message}`)
        console.error('请确保萤核 AI 引擎与桌面应用已退出，或加 --force 重试。')
        process.exit(1)
      }
      console.log(`✅ 已删除 ${dir}`)
    }
  }

  console.log('')
  console.log('萤核 AI 引擎用户数据已清理完毕。')
}

main()
