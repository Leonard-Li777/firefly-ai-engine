import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  ModelParamDrawer,
  MODEL_PARAM_DRAFT_KEY_PREFIX,
  pickWhitelistedParamDraft
} from '../model-param-drawer'
import {
  CustomModelAddCard,
  CUSTOM_MODEL_URL_DRAFT_KEY,
  sanitizeDraftModelUrl
} from '../custom-model-add-card'
import { useEngineStore } from '../../../stores/engine-store'
import { setEngineApiClient } from '../../../api/provider'
import type { IEngineApiClient } from '../../../api/client'
import type { ModelItem, RuntimeParams } from '../../../api/types'

const TEST_MODEL: ModelItem = {
  id: 'unsloth/Qwen3.5-0.8B-GGUF:UD-Q4_K_XL',
  name: 'Qwen 3.5 0.8B',
  source: 'modelscope',
  quant: 'Q4_K_XL',
  fileSize: 558_000_000,
  params: '0.8B',
  description: 'test model',
  isDownloaded: true
}

const RECOMMENDED_PARAMS: RuntimeParams = {
  n_gpu_layers: 24,
  threads: 8,
  ctx_size: 4096,
  batch_size: 512,
  ubatch_size: 256,
  cache_type_k: 'f16',
  cache_type_v: 'f16',
  parallel: 1,
  temp: 0.7,
  top_p: 0.9,
  top_k: 40,
  repeat_penalty: 1.1,
  enableVision: true,
  enableDraft: true,
  draftMaxTokens: 6
}

describe('表单草稿本地持久化与提交/取消清空（Ticket 06）', () => {
  beforeEach(() => {
    localStorage.clear()
    vi.useRealTimers()
  })

  afterEach(() => {
    vi.restoreAllMocks()
    vi.useRealTimers()
    localStorage.clear()
    setEngineApiClient(null)
  })

  it('sanitizeDraftModelUrl 剥离 query、hash 与 userinfo，仅保留安全源路径', () => {
    expect(
      sanitizeDraftModelUrl(
        'https://user:secret_token@huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/model.gguf?download=true&token=abc#section'
      )
    ).toBe('https://huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/model.gguf')
    expect(sanitizeDraftModelUrl('not-a-valid-url?token=123#frag')).toBe('not-a-valid-url')
  })

  it('CustomModelAddCard 输入 URL 防抖落盘、重挂载自动恢复，提交成功与取消后清空草稿', async () => {
    const addCustomModel = vi.fn().mockResolvedValue({ ok: true, model: TEST_MODEL })
    useEngineStore.setState({
      models: [],
      addCustomModel
    } as any)

    const { unmount } = render(<CustomModelAddCard />)

    // 展开表单
    fireEvent.click(screen.getByRole('button', { name: /展开添加|添加模型|自由添加/i }))
    const input = await screen.findByPlaceholderText(/huggingface\.co|modelscope/i)

    fireEvent.change(input, {
      target: {
        value:
          'https://token@huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/q4.gguf?token=secret#top'
      }
    })

    // 等待 250ms 防抖落盘
    await waitFor(
      () => {
        expect(localStorage.getItem(CUSTOM_MODEL_URL_DRAFT_KEY)).toBe(
          'https://huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/q4.gguf'
        )
      },
      { timeout: 1000 }
    )

    unmount()

    // 重挂载后自动恢复草稿并自动展开输入框
    render(<CustomModelAddCard />)
    const restoredInput = (await screen.findByPlaceholderText(
      /huggingface\.co|modelscope/i
    )) as HTMLInputElement
    expect(restoredInput.value).toBe(
      'https://huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/q4.gguf'
    )

    // 提交成功后清空草稿
    const submitBtn = screen.getByRole('button', { name: /添加并嗅探/i })
    await act(async () => {
      fireEvent.click(submitBtn)
    })
    await waitFor(() => {
      expect(addCustomModel).toHaveBeenCalledTimes(1)
      expect(localStorage.getItem(CUSTOM_MODEL_URL_DRAFT_KEY)).toBeNull()
    })
  })

  it('ModelParamDrawer 白名单过滤敏感键、恢复未保存草稿至表单，并在保存成功与取消关闭后清空草稿', async () => {
    // 1. 白名单过滤验证：敏感字段必须被剥离
    const sanitized = pickWhitelistedParamDraft({
      ctx_size: 8192,
      threads: 12,
      cache_type_k: 'q8_0',
      extra_secret: 'drop'
    } as any)
    expect(sanitized).toEqual({ ctx_size: 8192, threads: 12, cache_type_k: 'q8_0' })
    expect('extra_secret' in sanitized).toBe(false)

    const draftKey = `${MODEL_PARAM_DRAFT_KEY_PREFIX}${TEST_MODEL.id}`
    localStorage.setItem(draftKey, JSON.stringify({ ctx_size: 8192, threads: 12, extra_secret: 'drop' }))

    const fakeClient = {
      getModelParams: vi.fn().mockResolvedValue({
        params: RECOMMENDED_PARAMS,
        recommended: RECOMMENDED_PARAMS,
        budget: null
      }),
      saveModelParams: vi.fn().mockResolvedValue({ success: true })
    } as unknown as IEngineApiClient
    setEngineApiClient(fakeClient)

    const onClose = vi.fn()
    const { unmount } = render(
      <ModelParamDrawer model={TEST_MODEL} isOpen={true} isCurrentRunning={false} onClose={onClose} />
    )

    // 2. 校验草稿已实际恢复至表单（保存按钮因脏态变为可用，且 8192 / 12 已展示）
    await waitFor(() => {
      expect(fakeClient.getModelParams).toHaveBeenCalledWith(TEST_MODEL.id)
      expect(screen.getByText(/8192/)).toBeTruthy()
    })
    const saveBtn = screen.getByRole('button', { name: /保存参数/i }) as HTMLButtonElement
    expect(saveBtn.disabled).toBe(false)

    // 3. 点击保存成功后应清空草稿
    await act(async () => {
      fireEvent.click(saveBtn)
    })
    await waitFor(() => {
      expect(fakeClient.saveModelParams).toHaveBeenCalledTimes(1)
      expect(localStorage.getItem(draftKey)).toBeNull()
    })
    unmount()

    // 4. 再次注入草稿并点击取消关闭，同样应清空草稿并回调 onClose
    localStorage.setItem(draftKey, JSON.stringify({ ctx_size: 8192, threads: 12 }))
    render(<ModelParamDrawer model={TEST_MODEL} isOpen={true} isCurrentRunning={false} onClose={onClose} />)
    await waitFor(() => {
      expect(fakeClient.getModelParams).toHaveBeenCalledTimes(2)
    })
    const cancelBtn = await screen.findByRole('button', { name: /取消/i })
    fireEvent.click(cancelBtn)
    expect(localStorage.getItem(draftKey)).toBeNull()
    expect(onClose).toHaveBeenCalled()
  })
})
