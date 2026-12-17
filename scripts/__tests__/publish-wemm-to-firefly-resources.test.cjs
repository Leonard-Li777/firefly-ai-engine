'use strict'

const { describe, it } = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')

const {
  discoverWeMMArtifacts,
  buildWeMMManifest
} = require('../publish-wemm-to-firefly-resources.cjs')
const { buildLatestManifest, readZipUnpackedSize, sha256File } = require('../publish-wemm-r2.cjs')

describe('WeMM Dual Servers 私仓发布脚本', () => {
  it('正确识别 Vulkan 主包与 CUDA 加速包并组装 schema=1 manifest', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wemm-pub-'))
    try {
      const files = [
        'wemm-embed-server-v1.0.0-win32-vulkan-x64.zip',
        'wemm-embed-server-v1.0.0-win32-cuda-x64.zip',
        'wemm-video-server-v1.0.0-win32-vulkan-x64.zip',
        'wemm-video-server-v1.0.0-win32-cuda-x64.zip'
      ]
      for (const f of files) {
        fs.writeFileSync(path.join(dir, f), `dummy-${f}`)
      }

      const { primary, extraFlavors } = discoverWeMMArtifacts(dir, 'v1.0.0')
      assert.equal(
        path.basename(primary['wemm-embed-server']['win32-x64']),
        'wemm-embed-server-v1.0.0-win32-vulkan-x64.zip'
      )
      assert.equal(
        path.basename(primary['wemm-video-server']['win32-x64']),
        'wemm-video-server-v1.0.0-win32-vulkan-x64.zip'
      )
      assert.equal(extraFlavors.length, 2)
      assert.deepEqual(
        extraFlavors.map(e => e.backend),
        ['cuda', 'cuda']
      )

      const manifest = buildWeMMManifest('v1.0.0', primary)
      assert.equal(manifest.schema, 1)
      assert.equal(manifest.resources['wemm-embed-server'].version, 'v1.0.0')
      assert.equal(manifest.resources['wemm-video-server'].ext, 'zip')
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it('缺失必选 Vulkan 主包时立即 fail-fast 抛错', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wemm-miss-'))
    try {
      fs.writeFileSync(
        path.join(dir, 'wemm-embed-server-v1.0.0-win32-vulkan-x64.zip'),
        'ok'
      )
      assert.throws(
        () => discoverWeMMArtifacts(dir, 'v1.0.0'),
        /缺失必选主资产: wemm-video-server-v1\.0\.0-win32-vulkan-x64\.zip/
      )
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it('生成含 Vulkan 与 CUDA 双后端的 R2 latest.json 清单', () => {
    const latest = buildLatestManifest({
      version: 'v1.0.0',
      entries: [
        {
          resourceId: 'wemm-embed-server',
          backend: 'vulkan',
          fileName: 'wemm-embed-server-v1.0.0-win32-vulkan-x64.zip',
          size: 100,
          sha256: 'a'.repeat(64)
        },
        {
          resourceId: 'wemm-embed-server',
          backend: 'cuda',
          fileName: 'wemm-embed-server-v1.0.0-win32-cuda-x64.zip',
          size: 200,
          sha256: 'b'.repeat(64)
        }
      ]
    })
    assert.equal(latest.schemaVersion, 1)
    assert.match(latest.modelsLock.url, /^https:\/\/download\.iocn\.cn\/wemm-servers\/wemm-models\.[0-9a-f]{8}\.lock\.json$/)
    assert.match(latest.modelsLock.sha256, /^[0-9a-f]{64}$/)
    assert.equal(
      latest.servers['wemm-embed-server']['win32-x64-vulkan'].url,
      'https://download.iocn.cn/wemm-servers/v1.0.0/wemm-embed-server-v1.0.0-win32-vulkan-x64.zip'
    )
    assert.equal(latest.servers['wemm-embed-server']['win32-x64-vulkan'].serverApi, 1)
    assert.equal(latest.servers['wemm-embed-server']['win32-x64-vulkan'].unpackedSize, 200)
    assert.equal(latest.servers['wemm-embed-server']['win32-x64-cuda'].size, 200)
    assert.equal(latest.servers['wemm-embed-server']['win32-x64-cuda'].serverApi, 1)
    assert.equal(latest.servers['wemm-embed-server']['win32-x64-cuda'].cudaVersion, '12.6.3')
    assert.equal(latest.servers['wemm-embed-server']['win32-x64-cuda'].minDriver, '528.33')
    assert.deepEqual(latest.servers['wemm-embed-server']['win32-x64-cuda'].computeCapability, {
      min: '7.5',
      max: '9.0'
    })
  })

  it('流式计算大文件 SHA-256 并局部解析 ZIP Central Directory 解压体积', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wemm-zip-'))
    try {
      // 1. 非 ZIP 占位文件应回退至 compressedSize * 2
      const dummyPath = path.join(dir, 'dummy.zip')
      fs.writeFileSync(dummyPath, 'not-a-zip')
      assert.equal(readZipUnpackedSize(dummyPath, 9), 18)

      // 2. 流式 sha256File 与 crypto 摘要一致
      const digest = await sha256File(dummyPath)
      assert.match(digest, /^[0-9a-f]{64}$/)
      assert.equal(digest, require('node:crypto').createHash('sha256').update('not-a-zip').digest('hex'))

      // 3. 构造最小 2-entry ZIP（含 Central Directory + EOCD），验证局部读取精确汇总解压字节数
      const makeCdEntry = (name, uncompSize) => {
        const nameBuf = Buffer.from(name, 'utf8')
        const h = Buffer.alloc(46 + nameBuf.length)
        h.writeUInt32LE(0x02014b50, 0) // Central File Header signature
        h.writeUInt32LE(uncompSize, 24) // Uncompressed size
        h.writeUInt16LE(nameBuf.length, 28) // File name length
        nameBuf.copy(h, 46)
        return h
      }
      const prefix = Buffer.alloc(16) // 模拟前置本地文件数据区
      const cd1 = makeCdEntry('wemm-native.exe', 123456)
      const cd2 = makeCdEntry('ggml-cuda.dll', 789000)
      const cdOffset = prefix.length
      const cdSize = cd1.length + cd2.length
      const eocd = Buffer.alloc(22)
      eocd.writeUInt32LE(0x06054b50, 0) // EOCD signature
      eocd.writeUInt16LE(2, 8)
      eocd.writeUInt16LE(2, 10)
      eocd.writeUInt32LE(cdSize, 12)
      eocd.writeUInt32LE(cdOffset, 16)

      const zipPath = path.join(dir, 'sample.zip')
      fs.writeFileSync(zipPath, Buffer.concat([prefix, cd1, cd2, eocd]))
      assert.equal(readZipUnpackedSize(zipPath, 100), 123456 + 789000)
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })
})
