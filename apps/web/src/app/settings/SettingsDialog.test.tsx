import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SettingsDialog } from './SettingsDialog.tsx'
import { DEFAULT_PREFERENCES, type Preferences } from './preferences.ts'

afterEach(cleanup)

// ProviderSettings 一挂载就会读配置：给所有用例垫一个空摘要。
beforeEach(() => {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => new Response(JSON.stringify({
      code: 200,
      message: '',
      data: {
        path: '/home/.minkrc',
        scope: 'user',
        exists: false,
        bytes: 0,
        parse_error: null,
        model: null,
        base_url: null,
        api_key: null,
        fields: null,
      },
    }), { status: 200, headers: { 'content-type': 'application/json' } })),
  )
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('settings dialog', () => {
  it('writes the theme cube and the stepper through the onChange patch', () => {
    const onChange = vi.fn()
    render(
      <SettingsDialog
        preferences={DEFAULT_PREFERENCES}
        onChange={onChange}
        onClose={() => {}}
      />,
    )
    expect(screen.getByRole('dialog')).toBeDefined()
    // The system cube is the persisted selection, not the resolved palette.
    expect(screen.getByRole('button', { name: /跟随系统/ }).getAttribute('aria-pressed')).toBe('true')

    fireEvent.click(screen.getByRole('button', { name: /深色/ }))
    expect(onChange).toHaveBeenCalledWith({ theme: 'dark' })

    fireEvent.click(screen.getByRole('button', { name: '增大字号' }))
    expect(onChange).toHaveBeenCalledWith({ fontSize: DEFAULT_PREFERENCES.fontSize + 1 })
  })

  it('disables the stepper at the contract edges and reports the chosen process display', () => {
    const onChange = vi.fn()
    const preferences: Preferences = { ...DEFAULT_PREFERENCES, theme: 'light', fontSize: 22, process: 'standard' }
    render(<SettingsDialog preferences={preferences} onChange={onChange} onClose={() => {}} />)
    expect(screen.getByRole('button', { name: '增大字号' })).toHaveProperty('disabled', true)
    expect(screen.getByRole('button', { name: '减小字号' })).toHaveProperty('disabled', false)

    fireEvent.click(screen.getByRole('tab', { name: '简洁' }))
    expect(onChange).toHaveBeenCalledWith({ process: 'concise' })
  })
})

describe('settings dialog on a native host', () => {
  it('renders the provider form instead of the desktop-only notice', () => {
    vi.stubGlobal('minkNative', { getWorkspaceRoot: () => '/data/workspace' })
    try {
      render(
        <SettingsDialog
          preferences={DEFAULT_PREFERENCES}
          onChange={() => {}}
          onClose={() => {}}
        />,
      )
      // 曾经这里只渲染一句"请在应用设置里导入"，手机上看不到任何表单。
      expect(screen.getByText('模型服务')).toBeDefined()
      expect(screen.getByLabelText('模型')).toBeDefined()
      expect(screen.getByLabelText('支持读图')).toBeDefined()
    } finally {
      vi.unstubAllGlobals()
    }
  })
})
