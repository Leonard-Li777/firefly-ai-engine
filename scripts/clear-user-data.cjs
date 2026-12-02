'use strict'

/**
 * 清除萤核 AI 引擎 (Firefly AI Engine) 的本地用户数据目录
 * 用于测试全新安装/初始化场景或清理残留配置与运行态缓存
 *
 * 目标路径（与 apps/firefly-ai-engine/src-tauri/tauri.conf.json 的 identifier
 * 及 src-tauri/src/resource_scope.rs 的 APP_DATA_DIR_NAME = "com.firefly.ai-engine" 保持一致）：
 *   Windows:
 *     - 主数据目录: %APPDATA%\com.firefly.ai-engine   (config.json / engines / models / logs / run)
 *     - WebView缓存: %LOCALAPPDATA%\com.firefly.ai-engine (EBWebView)
 *   macOS:
 *     - 主数据目录: ~/Library/Application Support/com.firefly.ai-engine
 *     - 缓存目录:   ~/Library/Caches/com.firefly.ai-engine
 *   Linux:
 *     - 主数据目录: ${XDG_DATA_HOME:-~/.local/share}/com.firefly.ai-engine
 *     - 缓存目录:   ${XDG_CACHE_HOME:-~/.cache}/com.firefly.ai-engine
 *
 * 使用方法:
 *   node scripts/clear-user-data.cjs                # 全量清理用户数据与 WebView 缓存
 *   node scripts/clear-user-data.cjs --keep-models  # 清理配置/引擎/日志/缓存，保留 models 目录
 *   node scripts/clear-user-data.cjs --force        # 自动结束占用该目录的引擎进程后再删除
 *   node scripts/clear-user-data.cjs --dry-run      # 仅预览目标路径与占用进程，不执行删除
 */

const fs = require('fs')
const path = require('path')
const { spawnSync } = require('child_process')

const APP_IDENTIFIER = 'com.firefly.ai-engine'

function parseArgs() {
  let force = false
  let keepModels = false
  let dryRun = false
  for (const arg of process.argv.slice(2)) {
    if (arg === '--force' || arg === '-f') {
      force = true
    } else if (arg === '--keep-models') {
      keepModels = true
    } else if (arg === '--dry-run') {
      dryRun = true
    }
  }
  return { force, keepModels, dryRun }
}

/** 推导引擎用户数据目录与本地缓存目录 */
function getEngineDataPaths() {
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

  if (!dataBase) {
    console.error('无法确定萤核 AI 引擎用户数据目录路径')
    process.exit(1)
  }

  const dataDir = path.join(dataBase, APP_IDENTIFIER)
  const cacheDir = cacheBase ? path.join(cacheBase, APP_IDENTIFIER) : null
  return { dataDir, cacheDir }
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
  const { force, keepModels, dryRun } = parseArgs()
  const { dataDir, cacheDir } = getEngineDataPaths()

  const candidateDirs = [dataDir]
  if (cacheDir && cacheDir !== dataDir) {
    candidateDirs.push(cacheDir)
  }

  console.log('┌─ 萤核 AI 引擎用户数据清理 ─────────────────')
  console.log(`│ 应用标识: ${APP_IDENTIFIER}`)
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
