'use strict'

const assert = require('assert')
const fs = require('fs')
const path = require('path')
const {
  DEFAULT_LLAMA_CPP_R2_KEEP,
  PROTECTED_LLAMA_TOP_KEYS,
  compareLlamaTags,
  assertMonotonicLlamaTag,
  parseListObjectsV2Xml,
  pruneOldLlamaKeys
} = require('../publish-engine-r2.cjs')

async function runTests() {
  console.log('🧪 正在执行 publish-engine-r2.cjs 单版裁剪、全分页与单调校验单测...')

  // 1. 常量与顶层白名单断言 (I-5)
  assert.strictEqual(DEFAULT_LLAMA_CPP_R2_KEEP, 1)
  assert.strictEqual(PROTECTED_LLAMA_TOP_KEYS.has('llama-cpp/manifest.json'), true)
  assert.strictEqual(PROTECTED_LLAMA_TOP_KEYS.has('llama-cpp/latest.json'), true)
  console.log('  ✓ 断言 1: DEFAULT_LLAMA_CPP_R2_KEEP=1 且顶层清单受硬保护')

  // 2. ListObjectsV2 XML 多页解析 (I-6)
  const page1Xml = [
    '<ListBucketResult>',
    '<IsTruncated>true</IsTruncated>',
    '<NextContinuationToken>tok1&amp;page=2</NextContinuationToken>',
    '<Contents><Key>llama-cpp/manifest.json</Key></Contents>',
    '<Contents><Key>llama-cpp/b8100/llama-b8100-bin-win-cpu-x64.zip</Key></Contents>',
    '</ListBucketResult>'
  ].join('')
  const p1 = parseListObjectsV2Xml(page1Xml)
  assert.strictEqual(p1.isTruncated, true)
  assert.strictEqual(p1.nextContinuationToken, 'tok1&page=2')
  assert.deepStrictEqual(p1.keys, [
    'llama-cpp/manifest.json',
    'llama-cpp/b8100/llama-b8100-bin-win-cpu-x64.zip'
  ])

  const page2Xml = [
    '<ListBucketResult>',
    '<IsTruncated>false</IsTruncated>',
    '<Contents><Key>llama-cpp/b8200/llama-b8200-bin-win-cpu-x64.zip</Key></Contents>',
    '</ListBucketResult>'
  ].join('')
  const p2 = parseListObjectsV2Xml(page2Xml)
  assert.strictEqual(p2.isTruncated, false)
  assert.strictEqual(p2.nextContinuationToken, null)
  assert.deepStrictEqual(p2.keys, ['llama-cpp/b8200/llama-b8200-bin-win-cpu-x64.zip'])
  console.log('  ✓ 断言 2: ListObjectsV2 多页 XML 与 NextContinuationToken 解析正确')

  // 3. 单调版本校验 (I-7)
  assert.ok(compareLlamaTags('b8200', 'b8100') > 0)
  assert.ok(compareLlamaTags('b8100', 'b8200') < 0)
  assert.strictEqual(compareLlamaTags('b8200', 'b8200'), 0)

  assert.throws(
    () => assertMonotonicLlamaTag('b8099', 'b8100', { allowDowngrade: false }),
    /ERR_LLAMA_TAG_DOWNGRADE/
  )
  assert.doesNotThrow(() =>
    assertMonotonicLlamaTag('b8099', 'b8100', { allowDowngrade: true })
  )
  assert.doesNotThrow(() =>
    assertMonotonicLlamaTag('b8100', 'b8100', { allowDowngrade: false })
  )
  assert.doesNotThrow(() =>
    assertMonotonicLlamaTag('b8200', 'b8100', { allowDowngrade: false })
  )
  console.log('  ✓ 断言 3: 单调 tag 校验拦截旧 tag 回退，allowDowngrade 可显式覆盖')

  // 4. pruneOldLlamaKeys: keepCount=1 + 顶层硬保护 + 超过 1000 键模拟
  const deleted = []
  const largeKeys = [
    'llama-cpp/manifest.json',
    'llama-cpp/latest.json',
    'llama-cpp/b8200/win-cpu.zip',
    'llama-cpp/b8200/macos-arm64.tar.gz',
    'llama-cpp/b8100/win-cpu.zip',
    'llama-cpp/b8000/win-cpu.zip'
  ]
  for (let i = 0; i < 1005; i++) {
    largeKeys.push(`llama-cpp/b7999/chunk-${i}.bin`)
  }
  const res = await pruneOldLlamaKeys({
    allKeys: largeKeys,
    keepTag: 'b8200',
    keepCount: 1,
    deleteObjectFn: async k => {
      deleted.push(k)
    },
    apply: true
  })
  assert.deepStrictEqual(res.activeVersions, ['b8200'])
  assert.deepStrictEqual(res.prunableVersions, ['b8100', 'b8000', 'b7999'])
  assert.strictEqual(deleted.includes('llama-cpp/manifest.json'), false)
  assert.strictEqual(deleted.includes('llama-cpp/latest.json'), false)
  assert.strictEqual(deleted.includes('llama-cpp/b8200/win-cpu.zip'), false)
  assert.strictEqual(deleted.includes('llama-cpp/b8100/win-cpu.zip'), true)
  assert.strictEqual(deleted.length, 1007)
  console.log('  ✓ 断言 4: keepCount=1 精准删除旧 tag（含 >1000 键），顶层清单零误删')

  // 5. Fail-Closed: keepTag 不存在于 R2 时零删除 (I-6)
  const deletedOnFail = []
  let failedErr = null
  try {
    await pruneOldLlamaKeys({
      allKeys: ['llama-cpp/manifest.json', 'llama-cpp/b8100/win-cpu.zip'],
      keepTag: 'b8200',
      keepCount: 1,
      deleteObjectFn: async k => {
        deletedOnFail.push(k)
      },
      apply: true
    })
  } catch (err) {
    failedErr = err
  }
  assert.ok(failedErr && /ERR_LLAMA_KEEP_TAG_MISSING/.test(failedErr.message))
  assert.strictEqual(deletedOnFail.length, 0)
  console.log('  ✓ 断言 5: keepTag 缺失时 Fail-Closed 零删除')

  // 6. 断源检查：publish-llama-to-firefly-resources.cjs 不再向 R2 firefly-resources/ 上传 llama-b*
  const legacyPubSrc = fs.readFileSync(
    path.join(__dirname, '..', 'publish-llama-to-firefly-resources.cjs'),
    'utf8'
  )
  assert.strictEqual(legacyPubSrc.includes('uploadFileToR2('), false)
  console.log('  ✓ 断言 6: publish-llama-to-firefly-resources.cjs 已彻底断开 R2 firefly-resources/ 写入')

  console.log('✅ publish-engine-r2.cjs 全部 6 项断言通过！')
}

runTests().catch(err => {
  console.error('❌ 测试失败:', err)
  process.exit(1)
})
