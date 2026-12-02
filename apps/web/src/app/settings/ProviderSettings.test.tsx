import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ProviderSettings } from './ProviderSettings.tsx'

afterEach(cleanup)

const summary = {
  path: '/home/mink/.minkrc',
  scope: 'user' as const,
  exists: true,
  bytes: 42,
  parse_error: null,
  model: 'flash',
  base_url: 'https://api.deepseek.com/v1',
  api_key: 'sk-1****cdef',
  fields: {
    provider: {
      model: 'flash',
      base_url: 'https://api.deepseek.com/v1',
      has_api_key: true,
      image_input: 'on' as const,
      openai_reasoning_effort: 'max',
    },
  },
}

const fetchMock = vi.fn()

beforeEach(() => {
  fetchMock.mockReset()
  fetchMock.mockImplementation(async (_input: RequestInfo, init?: RequestInit) => {
    const method = init?.method ?? 'GET'
    const body =
      method === 'GET'
        ? { code: 200, message: '', data: summary }
        : {
            code: 200,
            message: '',
            data: { path: summary.path, bytes: 10, scope: 'user', reloaded: true },
          }
    return new Response(JSON.stringify(body), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    })
  })
  vi.stubGlobal('fetch', fetchMock)
})

afterEach(() => {
  vi.unstubAllGlobals()
})

function lastCallWith(method: string) {
  const calls = fetchMock.mock.calls.filter(
    ([, init]) => ((init as RequestInit | undefined)?.method ?? 'GET') === method,
  )
  return calls.at(-1)
}

describe('provider settings', () => {
  it('renders the values the server reports for the file', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByLabelText('模型')).toHaveProperty('value', 'flash')
    })
    expect(screen.getByLabelText('接口地址')).toHaveProperty(
      'value',
      'https://api.deepseek.com/v1',
    )
    // 密钥只以"已配置"的形式出现，明文永远不进页面。
    expect(screen.getByLabelText('API Key')).toHaveProperty('value', '')
    expect(screen.getByLabelText('API Key').getAttribute('placeholder')).toContain('已配置')
    expect(screen.getByRole('tab', { name: '开' }).getAttribute('aria-selected')).toBe('true')
    expect(screen.getByLabelText('思考等级')).toHaveProperty('value', 'max')
    // 缺省编辑用户级（跨工作区），不传 cwd。
    expect(String(fetchMock.mock.calls[0]?.[0])).toBe('/api/config?scope=user')
  })

  it('patches only the form fields and reports the hot reload', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByLabelText('模型')).toHaveProperty('value', 'flash')
    })
    fireEvent.change(screen.getByLabelText('模型'), { target: { value: 'pro' } })
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    expect(await screen.findByText(/新会话立即生效/)).toBeDefined()

    const patch = lastCallWith('PATCH')
    expect(String(patch?.[0])).toBe('/api/config?scope=user')
    const body = JSON.parse(String((patch?.[1] as RequestInit).body))
    expect(body.provider.model).toBe('pro')
    expect(body.provider.base_url).toBe('https://api.deepseek.com/v1')
    expect(body.provider.image_input).toBe('on')
    expect(body.provider.openai_reasoning_effort).toBe('max')
    // 没动密钥就不提交，避免把空值写进文件。
    expect(body.provider.api_key).toBeUndefined()
  })

  it('turns image input off through the segmented control', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByRole('tab', { name: '开' }).getAttribute('aria-selected')).toBe('true')
    })
    fireEvent.click(screen.getByRole('tab', { name: '关' }))
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    await waitFor(() => {
      expect(lastCallWith('PATCH')).toBeDefined()
    })
    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(body.provider.image_input).toBe('off')
  })

  it('clears the key only when asked to', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByLabelText('模型')).toHaveProperty('value', 'flash')
    })
    fireEvent.click(screen.getByRole('button', { name: '清除' }))
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    await waitFor(() => {
      expect(lastCallWith('PATCH')).toBeDefined()
    })
    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(body.provider.api_key).toBe('')
  })

  it('reads and writes the selected workspace when the scope is switched', async () => {
    render(<ProviderSettings cwd="/projects/B with space" />)
    await waitFor(() => {
      expect(screen.getByLabelText('模型')).toHaveProperty('value', 'flash')
    })
    fireEvent.change(screen.getByLabelText('配置作用域'), {
      target: { value: 'workspace' },
    })
    await waitFor(() => {
      expect(String(fetchMock.mock.calls.at(-1)?.[0])).toBe(
        '/api/config?scope=workspace&cwd=%2Fprojects%2FB%20with%20space',
      )
    })
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    await waitFor(() => {
      expect(lastCallWith('PATCH')).toBeDefined()
    })
    expect(String(lastCallWith('PATCH')?.[0])).toBe(
      '/api/config?scope=workspace&cwd=%2Fprojects%2FB%20with%20space',
    )
  })

  it('keeps a full-file replacement in the advanced editor', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByLabelText('模型')).toHaveProperty('value', 'flash')
    })
    fireEvent.click(screen.getByRole('button', { name: /高级/ }))
    fireEvent.click(screen.getByRole('button', { name: '保存整份' }))
    expect(await screen.findByText(/先粘贴或导入/)).toBeDefined()

    fireEvent.change(screen.getByLabelText('粘贴 .minkrc 内容'), {
      target: { value: '[provider]\nmodel = "flash"\n' },
    })
    fireEvent.click(screen.getByRole('button', { name: '保存整份' }))
    await waitFor(() => {
      expect(lastCallWith('PUT')).toBeDefined()
    })
    expect(String(lastCallWith('PUT')?.[0])).toBe('/api/config?scope=user')
  })

  it('shows the unset image scope as 自动 and keeps it empty on save', async () => {
    fetchMock.mockImplementation(async (_input: RequestInfo, init?: RequestInit) => {
      const method = init?.method ?? 'GET'
      const body = method === 'GET'
        ? {
            code: 200,
            message: '',
            data: {
              ...summary,
              fields: {
                provider: { ...summary.fields.provider, image_input: null },
              },
            },
          }
        : { code: 200, message: '', data: { path: summary.path, bytes: 10, scope: 'user', reloaded: true } }
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    })
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByRole('tab', { name: '自动' }).getAttribute('aria-selected')).toBe('true')
    })
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    await waitFor(() => {
      expect(lastCallWith('PATCH')).toBeDefined()
    })
    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(body.provider.image_input).toBe('')
  })
})
