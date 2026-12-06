// @vitest-environment jsdom
import React from 'react'
import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, fireEvent, screen } from '@testing-library/react'
import { ModelDownloadPopover } from '../src/components/model/model-download-popover'
import type { HardwareSpec, ModelItem } from '../src/api/types'

const mockModel: ModelItem = {
  id: 'minicpm-v-4.7-1b',
  name: 'MiniCPM-V 4.7 1B',
  size: '694MB',
  mmproj: 'mmproj-minicpm-v-4.7-1b.gguf',
  mmprojSize: '858MB',
  dspark: 'dspark-minicpm-v-4.7-1b.gguf',
  dsparkSize: '418MB',
  capabilities: ['text', 'vision']
} as unknown as ModelItem

const mockHardware: HardwareSpec = {
  total_ram_gb: 32,
  total_vram_gb: 11.8,
  gpu_name: 'NVIDIA RTX',
  os: 'windows',
  arch: 'x86_64'
} as unknown as HardwareSpec

const mockAnchorRect = {
  top: 120,
  bottom: 152,
  left: 300,
  right: 332,
  width: 32,
  height: 32,
  x: 300,
  y: 120,
  toJSON: () => ({})
} as DOMRect

describe('ModelDownloadPopover 滚动与交互防误关回归', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it('在弹窗内部组件列表触发 scroll 事件时不得关闭弹窗', () => {
    const onClose = vi.fn()
    const onConfirmDownload = vi.fn()

    render(
      <ModelDownloadPopover
        model={mockModel}
        hardware={mockHardware}
        isOpen={true}
        anchorRect={mockAnchorRect}
        onClose={onClose}
        onConfirmDownload={onConfirmDownload}
      />
    )

    const dialog = screen.getByRole('dialog')
    const scrollList = dialog.querySelector('.overflow-y-auto') as HTMLElement
    expect(scrollList).toBeTruthy()

    // 模拟用户在弹窗内部列表滚动（捕获阶段会到达 window）
    fireEvent.scroll(scrollList)
    expect(onClose).not.toHaveBeenCalled()
  })

  it('点击弹窗内部复选框与确认下载按钮正常生效，不会在点击时误关闭', () => {
    const onClose = vi.fn()
    const onConfirmDownload = vi.fn()

    render(
      <ModelDownloadPopover
        model={mockModel}
        hardware={mockHardware}
        isOpen={true}
        anchorRect={mockAnchorRect}
        onClose={onClose}
        onConfirmDownload={onConfirmDownload}
      />
    )

    const dialog = screen.getByRole('dialog')
    const mmprojCheckbox = dialog.querySelector('#comp-mmproj') as HTMLInputElement
    expect(mmprojCheckbox).toBeTruthy()
    const initialChecked = mmprojCheckbox.checked

    // mousedown + click 弹窗内部元素不应触发外部点击关闭
    fireEvent.mouseDown(mmprojCheckbox)
    fireEvent.click(mmprojCheckbox)
    expect(onClose).not.toHaveBeenCalled()
    expect(mmprojCheckbox.checked).toBe(!initialChecked)

    // 点击确认下载按钮应正确回调并关闭
    const confirmBtn = dialog.querySelector('button.w-full') as HTMLButtonElement
    expect(confirmBtn).toBeTruthy()
    fireEvent.mouseDown(confirmBtn)
    fireEvent.click(confirmBtn)
    expect(onConfirmDownload).toHaveBeenCalledTimes(1)
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('外部容器滚动或点击弹窗外部时正常关闭弹窗', () => {
    const onClose = vi.fn()
    const onConfirmDownload = vi.fn()

    render(
      <div>
        <div data-testid="outside-scroll" />
        <ModelDownloadPopover
          model={mockModel}
          hardware={mockHardware}
          isOpen={true}
          anchorRect={mockAnchorRect}
          onClose={onClose}
          onConfirmDownload={onConfirmDownload}
        />
      </div>
    )

    const outside = screen.getByTestId('outside-scroll')
    fireEvent.scroll(outside)
    expect(onClose).toHaveBeenCalledTimes(1)

    fireEvent.mouseDown(outside)
    expect(onClose).toHaveBeenCalledTimes(2)
  })
})
