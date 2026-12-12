import { describe, it, expect } from 'vitest'
import {
  formatBackendLabel,
  formatBackendMessage,
  formatDowngradeMessage
} from '../src/lib/backend-i18n'

describe('backend-i18n cuda134 展示文案格式化', () => {
  it('formatBackendLabel 将 cuda134 / cuda13 格式化为 cuda13.4 并保留大小写', () => {
    expect(formatBackendLabel('cuda134')).toBe('cuda13.4')
    expect(formatBackendLabel('CUDA134')).toBe('CUDA13.4')
    expect(formatBackendLabel('cuda13')).toBe('cuda13.4')
    expect(formatBackendLabel('cuda')).toBe('cuda')
    expect(formatBackendLabel('vulkan')).toBe('vulkan')
    expect(formatBackendLabel('')).toBe('')
    expect(formatBackendLabel(undefined)).toBe('')
  })

  it('formatBackendMessage 将受控码与透传文案中的 cuda134 转义为 cuda13.4', () => {
    const switched = formatBackendMessage('[I18N:ENGINE_SWITCHED_RESTARTED|backend=cuda134]')
    expect(switched).toContain('cuda13.4')
    expect(switched).not.toContain('cuda134')

    const notInstalled = formatBackendMessage('[I18N:ENGINE_BACKEND_NOT_INSTALLED|backend=cuda134]')
    expect(notInstalled).toContain('cuda13.4')
    expect(notInstalled).not.toContain('cuda134')

    const downgradeCoded = formatBackendMessage(
      '[I18N:DOWNGRADE_GPU_OOM|from=cuda134|to=cuda]'
    )
    expect(downgradeCoded).toContain('cuda13.4')
    expect(downgradeCoded).not.toContain('cuda134')

    const rawFallback = formatBackendMessage('backend cuda134 failed')
    expect(rawFallback).toBe('backend cuda13.4 failed')
  })

  it('formatDowngradeMessage 将降级来源与目标中的 cuda134 转义为 cuda13.4', () => {
    const msg = formatDowngradeMessage({
      downgraded: true,
      reason: 'oom',
      from_backend: 'cuda134',
      to_backend: 'cuda',
      message: ''
    })
    expect(msg).toContain('cuda13.4')
    expect(msg).not.toContain('cuda134')
  })
})
