import React, { Profiler } from 'react'
import { act, render } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ModelRowItem } from '../model-list-panel'
import { useEngineStore } from '../../../stores/engine-store'
import { modelMetadataService } from '../../../lib/model-metadata-service'
import type { HardwareSpec, ModelItem } from '../../../api/types'

const SAMPLE_MODEL: ModelItem = {
  id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
  name: 'Qwen 3.5 0.8B',
  source: 'modelscope',
  quant: 'Q4_K_XL',
  fileSize: 558_000_000,
  params: '0.8B',
  description: 'lightweight model',
  isDownloaded: true,
  localPath: 'D:\\models\\qwen3.5.gguf'
}

const SAMPLE_HW: HardwareSpec = {
  gpu_name: 'NVIDIA GeForce RTX 3060',
  total_vram_gb: 12,
  best_tier: 'cuda',
  current_tier: 'vulkan',
  is_integrated: false
}

describe('ModelRowItem React.memo + 原子 selector 重渲染隔离（Ticket 07）', () => {
  beforeEach(() => {
    useEngineStore.setState({
      modelsDir: 'D:\\models',
      engineStatus: {
        status: 'ready',
        active_backend: 'vulkan',
        current_model: SAMPLE_MODEL.id,
        models_dir: 'D:\\models',
        vram_usage_mb: 1000,
        port: 38400,
        hardware: SAMPLE_HW
      }
    })
  })

  afterEach(() => {
    vi.restoreAllMocks()
  })

  it('连续 5 次无关 engineStatus 更新触发 0 次额外 ModelRowItem 重渲染', () => {
    let renderCount = 0
    const onRender: React.ProfilerOnRenderCallback = () => {
      renderCount += 1
    }
    const onOpenConfig = vi.fn()
    const onActivate = vi.fn().mockResolvedValue(true)

    render(
      <Profiler id="model-row-item" onRender={onRender}>
        <ModelRowItem
          model={SAMPLE_MODEL}
          isCurrent={true}
          isActiveModel={true}
          isEx={false}
          onOpenConfig={onOpenConfig}
          onActivate={onActivate}
        />
      </Profiler>
    )

    const initialRenderCount = renderCount
    expect(initialRenderCount).toBeGreaterThanOrEqual(1)

    // 连续触发 5 次无关字段更新（如 vram_usage_mb / status 轮询心跳刷新）
    for (let i = 1; i <= 5; i++) {
      act(() => {
        const prev = useEngineStore.getState().engineStatus!
        useEngineStore.setState({
          engineStatus: {
            ...prev,
            vram_usage_mb: 1000 + i * 128
          }
        })
      })
    }

    expect(renderCount).toBe(initialRenderCount)
  })

  it('当模型携带 tags 时渲染去重去空后的标签徽章', () => {
    const onOpenConfig = vi.fn()
    const onActivate = vi.fn().mockResolvedValue(true)

    const { getByTestId } = render(
      <ModelRowItem
        model={{
          ...SAMPLE_MODEL,
          tags: ['轻量', ' 多模态 ', '轻量', '', '   ', '支持CPU运行']
        }}
        isCurrent={false}
        isActiveModel={false}
        isEx={false}
        onOpenConfig={onOpenConfig}
        onActivate={onActivate}
      />
    )

    const container = getByTestId('model-tags')
    const renderedTags = Array.from(container.children).map(el => el.textContent)
    expect(renderedTags).toEqual(['轻量', '多模态', '支持CPU运行'])
  })

  it('当模型未配置或为空 tags 时不渲染标签容器', () => {
    const onOpenConfig = vi.fn()
    const onActivate = vi.fn().mockResolvedValue(true)

    const { queryByTestId } = render(
      <ModelRowItem
        model={{ ...SAMPLE_MODEL, tags: undefined }}
        isCurrent={false}
        isActiveModel={false}
        isEx={false}
        onOpenConfig={onOpenConfig}
        onActivate={onActivate}
      />
    )

    expect(queryByTestId('model-tags')).toBeNull()
  })

  it('ModelMetadataService 保留并规范化模型 JSON 中的 tags 字段', () => {
    const models = modelMetadataService.getModelsForLanguage('zh-CN')
    expect(models.length).toBeGreaterThan(0)
    const withTags = models.filter(m => Array.isArray(m.tags) && m.tags.length > 0)
    expect(withTags.length).toBe(models.length)
  })
})
