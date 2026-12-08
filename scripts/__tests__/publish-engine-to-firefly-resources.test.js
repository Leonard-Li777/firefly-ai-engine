import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import os from 'node:os'
import crypto from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import {
  RESIDUAL_ARTIFACT_REGEX,
  resolveWinTarExe,
  resolveWinPowerShellExe,
  buildCleanPowerShellEnv,
  normalizeArchiveEntryPath,
  isWithinRoot,
  inspectArchiveEntries,
  assertSafeArchiveEntries,
  extractArchiveSafe,
  compressZipSafe,
  compressToArchive,
  getRequiredEngineRelPaths,
  validateEngineRequiredFiles,
  validatePrebuiltEngineArchive
} from '../publish-engine-to-firefly-resources.js'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)
const SCRIPT_PATH = path.resolve(__dirname, '../publish-engine-to-firefly-resources.js')
const EXPECTATIONS_PATH = path.resolve(__dirname, 'fixtures/win-archive-vectors/expectations.json')

function withTempDir(prefix, fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  try {
    return fn(dir)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 })
  }
}

/** 构造最小合法无压缩（STORE）ZIP 二进制，可精确注入任意原始条目名与 Unix externalAttributes */
function buildRawZipBuffer(entries) {
  const crcTable = new Uint32Array(256)
  for (let i = 0; i < 256; i++) {
    let c = i
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    crcTable[i] = c >>> 0
  }
  const crc32 = buf => {
    let c = 0xffffffff
    for (let i = 0; i < buf.length; i++) c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8)
    return (c ^ 0xffffffff) >>> 0
  }

  const localParts = []
  const centralParts = []
  let offset = 0

  for (const e of entries) {
    const nameBuf = Buffer.from(e.name, 'utf8')
    const dataBuf = Buffer.isBuffer(e.data) ? e.data : Buffer.from(e.data ?? '', 'utf8')
    const crc = crc32(dataBuf)
    const extAttr = (e.externalAttributes ?? 0) >>> 0

    const local = Buffer.alloc(30 + nameBuf.length)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4)
    local.writeUInt16LE(0x0800, 6) // UTF-8 flag
    local.writeUInt16LE(0, 8) // STORE
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(dataBuf.length, 18)
    local.writeUInt32LE(dataBuf.length, 22)
    local.writeUInt16LE(nameBuf.length, 26)
    nameBuf.copy(local, 30)

    const central = Buffer.alloc(46 + nameBuf.length)
    central.writeUInt32LE(0x02014b50, 0)
    central.writeUInt16LE(0x0314, 4) // Unix + v2.0
    central.writeUInt16LE(20, 6)
    central.writeUInt16LE(0x0800, 8)
    central.writeUInt16LE(0, 10)
    central.writeUInt32LE(crc, 16)
    central.writeUInt32LE(dataBuf.length, 20)
    central.writeUInt32LE(dataBuf.length, 24)
    central.writeUInt16LE(nameBuf.length, 28)
    central.writeUInt32LE(extAttr, 38)
    central.writeUInt32LE(offset, 42)
    nameBuf.copy(central, 46)

    localParts.push(local, dataBuf)
    centralParts.push(central)
    offset += local.length + dataBuf.length
  }

  const centralBuf = Buffer.concat(centralParts)
  const eocd = Buffer.alloc(22)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(entries.length, 8)
  eocd.writeUInt16LE(entries.length, 10)
  eocd.writeUInt32LE(centralBuf.length, 12)
  eocd.writeUInt32LE(offset, 16)

  return Buffer.concat([...localParts, centralBuf, eocd])
}

/** 填充合法的引擎四件套目录 */
function populateValidEngineDir(rootDir, platformKey = 'win32-x64') {
  for (const rel of getRequiredEngineRelPaths(platformKey)) {
    const full = path.join(rootDir, ...rel.split('/'))
    fs.mkdirSync(path.dirname(full), { recursive: true })
    const content = rel.endsWith('.json') ? JSON.stringify({ schema: 1, ok: true }) : `stub-${rel}`
    fs.writeFileSync(full, content)
  }
}

/** 构造最小伪 firefly-resources 桩目录（含空跑返回 0 的 publish-resources.js） */
function createFakeFrRepo(baseDir) {
  const frDir = path.join(baseDir, 'fake-fr')
  fs.mkdirSync(frDir, { recursive: true })
  fs.writeFileSync(path.join(frDir, 'publish-resources.js'), 'process.exit(0);\n')
  return frDir
}

test('契约标注、零跨仓依赖与 vendored expectations.json 哈希校验', () => {
  const src = fs.readFileSync(SCRIPT_PATH, 'utf8')
  assert.match(src, /^\/\/ @win-archive-contract: v1/m)
  assert.doesNotMatch(src, /scripts\/lib\/win-archive/, '独立子仓严禁跨仓运行时依赖')

  const exp = JSON.parse(fs.readFileSync(EXPECTATIONS_PATH, 'utf8'))
  assert.equal(exp.contract, '@win-archive-contract: v1')
  const canonicalPayload = JSON.stringify({
    contract: exp.contract,
    schemaVersion: exp.schemaVersion,
    residualSamples: exp.residualSamples,
    pathVectors: exp.pathVectors,
    archiveVectors: exp.archiveVectors
  })
  const actualSha = crypto.createHash('sha256').update(canonicalPayload).digest('hex')
  assert.equal(exp.contractSha256, actualSha, 'vendored expectations.json 契约哈希必须一致')

  for (const s of exp.residualSamples.shouldMatch) {
    assert.equal(RESIDUAL_ARTIFACT_REGEX.test(s), true, `应匹配残留正则: ${s}`)
  }
  for (const s of exp.residualSamples.shouldNotMatch) {
    assert.equal(RESIDUAL_ARTIFACT_REGEX.test(s), false, `不应匹配残留正则: ${s}`)
  }

  for (const vec of exp.pathVectors) {
    if (vec.expect === 'reject') {
      assert.throws(
        () => normalizeArchiveEntryPath(vec.rawPath, vec.platform),
        err => err && err.code === vec.code,
        `向量 ${vec.id} 应抛出 ${vec.code}`
      )
    } else {
      const res = normalizeArchiveEntryPath(vec.rawPath, vec.platform)
      assert.equal(res.normalized, vec.normalized, `向量 ${vec.id} 归一化路径应一致`)
    }
  }
})

test('resolveWinTarExe / resolveWinPowerShellExe DI 注入与 PSModulePath 大小写清理', () => {
  const fakeWin = {
    platform: 'win32',
    arch: 'ia32',
    systemRoot: 'C:\\Windows',
    existsSync: p => p.includes('Sysnative')
  }
  assert.equal(resolveWinTarExe(fakeWin), 'C:\\Windows\\Sysnative\\tar.exe')
  assert.equal(
    resolveWinPowerShellExe(fakeWin),
    'C:\\Windows\\Sysnative\\WindowsPowerShell\\v1.0\\powershell.exe'
  )

  const missingWin = { platform: 'win32', arch: 'x64', systemRoot: 'C:\\Windows', existsSync: () => false }
  assert.equal(resolveWinTarExe(missingWin), null)
  assert.throws(() => resolveWinPowerShellExe(missingWin), err => err.code === 'POWERSHELL_NOT_FOUND')

  const cleanEnv = buildCleanPowerShellEnv(
    { PATH: 'C:\\Windows', PSModulePath: 'C:\\bad', PSMODULEPATH: 'C:\\bad2', psmodulepath: 'C:\\bad3' },
    { FF_DEST: 'D:\\out' }
  )
  assert.equal(
    Object.keys(cleanEnv).some(k => k.toLowerCase() === 'psmodulepath'),
    false
  )
  assert.equal(cleanEnv.FF_DEST, 'D:\\out')
})

test('isWithinRoot 防止 root-evil 前缀绕过并兼容盘符根', () => {
  withTempDir('ff-root-check-', base => {
    const root = path.join(base, 'root')
    const evil = path.join(base, 'root-evil')
    const inside = path.join(root, 'sub', 'file.txt')
    fs.mkdirSync(root, { recursive: true })
    fs.mkdirSync(evil, { recursive: true })
    assert.equal(isWithinRoot(root, root), true)
    assert.equal(isWithinRoot(root, inside), true)
    assert.equal(isWithinRoot(root, evil), false)
    assert.equal(isWithinRoot(root, path.join(evil, 'a.txt')), false)
    if (process.platform === 'win32') {
      assert.equal(isWithinRoot('C:\\', 'C:\\Windows\\System32'), true)
    }
  })
})

test('目录打包分支：四件套逐件缺失与 0 字节故障注入均以 exitCode === 1 阻断，完整四件套通过', () => {
  const required = getRequiredEngineRelPaths('win32-x64')
  for (const targetRel of required) {
    for (const mode of ['missing', 'empty']) {
      withTempDir('ff-dir-fault-', base => {
        const frDir = createFakeFrRepo(base)
        const artifactsDir = path.join(base, 'artifacts')
        const winDir = path.join(artifactsDir, 'firefly-ai-engine-windows-x64')
        populateValidEngineDir(winDir, 'win32-x64')

        const faultPath = path.join(winDir, ...targetRel.split('/'))
        if (mode === 'missing') fs.rmSync(faultPath)
        else fs.writeFileSync(faultPath, Buffer.alloc(0))

        const res = spawnSync(
          process.execPath,
          [SCRIPT_PATH, artifactsDir, '--fr', frDir, '--version', 'v1.0.2', '--dry-run'],
          { cwd: base, encoding: 'utf8' }
        )
        assert.equal(
          res.status,
          1,
          `目录分支 ${targetRel} (${mode}) 必须 exitCode === 1，实际=${res.status}, stderr=${res.stderr}`
        )
      })
    }
  }

  // 正向完整四件套 dry-run 必须 exitCode === 0
  withTempDir('ff-dir-ok-', base => {
    const frDir = createFakeFrRepo(base)
    const artifactsDir = path.join(base, 'artifacts')
    const winDir = path.join(artifactsDir, 'firefly-ai-engine-windows-x64')
    populateValidEngineDir(winDir, 'win32-x64')

    const res = spawnSync(
      process.execPath,
      [SCRIPT_PATH, artifactsDir, '--fr', frDir, '--version', 'v1.0.2', '--dry-run'],
      { cwd: base, encoding: 'utf8' }
    )
    assert.equal(res.status, 0, `完整目录分支应通过: stdout=${res.stdout} stderr=${res.stderr}`)
  })
})

test('现成归档直传分支（.zip 与 .tar.gz）：四件套逐件缺失与 0 字节故障注入均以 exitCode === 1 阻断', () => {
  const requiredWin = getRequiredEngineRelPaths('win32-x64')
  for (const targetRel of requiredWin) {
    for (const mode of ['missing', 'empty']) {
      withTempDir('ff-zip-direct-fault-', base => {
        const frDir = createFakeFrRepo(base)
        const srcDir = path.join(base, 'src-win')
        const artifactsDir = path.join(base, 'artifacts')
        fs.mkdirSync(artifactsDir, { recursive: true })
        populateValidEngineDir(srcDir, 'win32-x64')

        const faultPath = path.join(srcDir, ...targetRel.split('/'))
        if (mode === 'missing') fs.rmSync(faultPath)
        else fs.writeFileSync(faultPath, Buffer.alloc(0))

        const zipPath = path.join(artifactsDir, 'firefly-ai-engine-v1.0.2-win32-x64.zip')
        compressZipSafe(srcDir, zipPath)

        const res = spawnSync(
          process.execPath,
          [SCRIPT_PATH, artifactsDir, '--fr', frDir, '--version', 'v1.0.2', '--dry-run'],
          { cwd: base, encoding: 'utf8' }
        )
        assert.equal(
          res.status,
          1,
          `直传 .zip 分支 ${targetRel} (${mode}) 必须 exitCode === 1，实际=${res.status}`
        )
      })
    }
  }

  // 正向直传 .zip 与 .tar.gz（含伴随 .sha256 / .tmp 残留文件忽略）均应 exitCode === 0
  withTempDir('ff-direct-ok-', base => {
    const frDir = createFakeFrRepo(base)
    const srcWin = path.join(base, 'src-win')
    const srcLin = path.join(base, 'src-linux')
    const artifactsDir = path.join(base, 'artifacts')
    fs.mkdirSync(artifactsDir, { recursive: true })
    populateValidEngineDir(srcWin, 'win32-x64')
    populateValidEngineDir(srcLin, 'linux-x64')

    compressZipSafe(srcWin, path.join(artifactsDir, 'firefly-ai-engine-v1.0.2-win32-x64.zip'))
    compressToArchive(srcLin, path.join(artifactsDir, 'firefly-ai-engine-v1.0.2-linux-x64.tar.gz'))
    // 放入伴随 .sha256 与 .tmp 残留文件，不应误匹配为归档
    fs.writeFileSync(path.join(artifactsDir, 'firefly-ai-engine-v1.0.2-win32-x64.zip.sha256'), 'deadbeef\n')
    fs.writeFileSync(path.join(artifactsDir, 'firefly-ai-engine-v1.0.2-win32-x64.tmp-1a2b3c4d.zip'), 'stale')

    const res = spawnSync(
      process.execPath,
      [SCRIPT_PATH, artifactsDir, '--fr', frDir, '--version', 'v1.0.2', '--dry-run'],
      { cwd: base, encoding: 'utf8' }
    )
    assert.equal(res.status, 0, `直传双格式完整包应通过: stderr=${res.stderr}`)

    // 同平台重复候选归档必须拒绝（禁止静默覆盖）
    compressZipSafe(srcWin, path.join(artifactsDir, 'firefly-ai-engine-v1.0.2-windows-x64.zip'))
    const dupRes = spawnSync(
      process.execPath,
      [SCRIPT_PATH, artifactsDir, '--fr', frDir, '--version', 'v1.0.2', '--dry-run'],
      { cwd: base, encoding: 'utf8' }
    )
    assert.equal(dupRes.status, 1, '同平台重复候选直传归档必须 exitCode === 1 阻断')
  })
})

test('Windows .tar.gz 缺失 System32\\tar.exe 时直接抛 WIN_TAR_NOT_FOUND（严禁 PS 回退）', () => {
  withTempDir('ff-tgz-notar-', base => {
    const src = path.join(base, 'src')
    populateValidEngineDir(src, 'linux-x64')
    const tgz = path.join(base, 'engine.tar.gz')
    compressToArchive(src, tgz)

    assert.throws(
      () =>
        validatePrebuiltEngineArchive(tgz, 'linux-x64', {
          platform: 'win32',
          deps: { platform: 'win32', arch: 'x64', systemRoot: 'C:\\Windows', existsSync: () => false }
        }),
      err => err && err.code === 'WIN_TAR_NOT_FOUND'
    )
  })
})

test('双压缩后端（bsdtar 与 PS 5.1）：目录与单文件布局 1:1 一致、源外判定、零 .tmp 残留与 .NET ZipFile.OpenRead 闭合', () => {
  if (process.platform !== 'win32') return
  withTempDir('ff-dual-compress-', base => {
    const srcDir = path.join(base, 'engine-bundle')
    populateValidEngineDir(srcDir, 'win32-x64')
    const outDir = path.join(base, 'out')
    fs.mkdirSync(outDir, { recursive: true })

    // 1. 源内目标必须被 isWithinRoot 拒绝
    assert.throws(
      () => compressZipSafe(srcDir, path.join(srcDir, 'inside.zip')),
      err => err && err.code === 'ARCHIVE_DEST_INSIDE_SRC'
    )

    // 2. 目录双后端压缩对比
    const bsdDirZip = path.join(outDir, 'dir-bsdtar.zip')
    const psDirZip = path.join(outDir, 'dir-ps51.zip')
    compressZipSafe(srcDir, bsdDirZip)
    compressZipSafe(srcDir, psDirZip, {
      forceBackend: 'powershell',
      env: { ...process.env, PSModulePath: 'C:\\nonexistent\\polluted', PSMODULEPATH: 'C:\\bad2' }
    })

    const normList = zipPath =>
      inspectArchiveEntries(zipPath)
        .filter(e => !e.isDir && e.type !== 'd')
        .map(e => normalizeArchiveEntryPath(e.rawPath, 'win32').normalized)
        .sort()

    assert.deepEqual(normList(bsdDirZip), normList(psDirZip), '目录双后端 ZIP 布局必须 1:1 一致')

    // 3. 单文件双后端压缩对比
    const singleFile = path.join(base, 'single-asset.bin')
    fs.writeFileSync(singleFile, 'binary-payload-123')
    const bsdFileZip = path.join(outDir, 'file-bsdtar.zip')
    const psFileZip = path.join(outDir, 'file-ps51.zip')
    compressZipSafe(singleFile, bsdFileZip)
    compressZipSafe(singleFile, psFileZip, { forceBackend: 'powershell' })
    assert.deepEqual(normList(bsdFileZip), ['single-asset.bin'])
    assert.deepEqual(normList(psFileZip), ['single-asset.bin'])

    // 4. 输出目录零 .tmp-<8hex>.zip 残留
    const residuals = fs.readdirSync(outDir).filter(name => RESIDUAL_ARTIFACT_REGEX.test(name))
    assert.deepEqual(residuals, [], '压缩后不得遗留 .tmp-<8hex>.zip 等残留文件')
  })
})

test('vendored 病态归档真实 ZIP 向量、[test]/中文路径、PS 回退非 ASCII 拦截与只读/覆盖替换', () => {
  if (process.platform !== 'win32') return
  const exp = JSON.parse(fs.readFileSync(EXPECTATIONS_PATH, 'utf8'))

  withTempDir('ff-pathological-', base => {
    for (const vec of exp.archiveVectors) {
      const zipPath = path.join(base, `${vec.id}.zip`)
      let entries = []
      if (vec.kind === 'empty') {
        entries = []
      } else if (vec.kind === 'macosx-only') {
        entries = [{ name: '__MACOSX/._foo', data: 'meta' }]
      } else if (vec.kind === 'raw-entry') {
        entries = [{ name: vec.entryName, data: 'evil' }]
      } else if (vec.kind === 'symlink') {
        // Unix symlink mode 0120777 << 16 = 0xA1FF0000
        entries = [{ name: vec.entryName, data: '../target', externalAttributes: 0xa1ff0000 }]
      } else if (vec.kind === 'case-collision') {
        entries = vec.entries.map(n => ({ name: n, data: 'dup' }))
      }
      fs.writeFileSync(zipPath, buildRawZipBuffer(entries))
      const dest = path.join(base, `out-${vec.id}`)
      assert.throws(() => extractArchiveSafe(zipPath, dest), `病态归档 ${vec.id} 必须被拒绝`)
      assert.equal(fs.existsSync(dest), false, `失败后不得落位目标目录: ${vec.id}`)
    }

    // [test] 与中文路径 + PSModulePath 污染 + 只读文件覆盖替换
    const specialSrc = path.join(base, 'pkg')
    fs.mkdirSync(specialSrc, { recursive: true })
    fs.writeFileSync(path.join(specialSrc, 'hello.txt'), 'ok-ascii')
    const asciiZip = path.join(base, 'ascii.zip')
    compressZipSafe(specialSrc, asciiZip)

    const bracketDest = path.join(base, 'dir[test]中文')
    extractArchiveSafe(asciiZip, bracketDest)
    assert.equal(fs.readFileSync(path.join(bracketDest, 'pkg', 'hello.txt'), 'utf8'), 'ok-ascii')

    // 将目标目录内文件设为只读后再次替换（验证三步 swap 与只读清理）
    fs.chmodSync(path.join(bracketDest, 'pkg', 'hello.txt'), 0o444)
    extractArchiveSafe(asciiZip, bracketDest)
    assert.equal(fs.readFileSync(path.join(bracketDest, 'pkg', 'hello.txt'), 'utf8'), 'ok-ascii')

    // PS 5.1 回退 ASCII 成功（注入污染 PSModulePath）
    const psDest = path.join(base, 'ps-ascii-out')
    extractArchiveSafe(asciiZip, psDest, {
      forceBackend: 'powershell',
      env: { ...process.env, PSModulePath: 'C:\\bad', PSMODULEPATH: 'C:\\bad2' }
    })
    assert.equal(fs.readFileSync(path.join(psDest, 'pkg', 'hello.txt'), 'utf8'), 'ok-ascii')

    // PS 5.1 回退遇到非 ASCII 条目名必须报 ARCHIVE_NON_ASCII_PS_FALLBACK
    const nonAsciiZip = path.join(base, 'non-ascii.zip')
    fs.writeFileSync(nonAsciiZip, buildRawZipBuffer([{ name: '中文/文件.txt', data: 'cn' }]))
    assert.throws(
      () => extractArchiveSafe(nonAsciiZip, path.join(base, 'ps-cn-out'), { forceBackend: 'powershell' }),
      err => err && err.code === 'ARCHIVE_NON_ASCII_PS_FALLBACK'
    )
  })
})
