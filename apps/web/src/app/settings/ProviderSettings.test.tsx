import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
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

const namedSummary = {
  path: '/home/mink/.minkrc',
  scope: 'user' as const,
  exists: true,
  bytes: 120,
  parse_error: null,
  model: null,
  base_url: null,
  api_key: null,
  fields: {
    provider: {
      model: null,
      base_url: null,
      has_api_key: false,
      image_input: null,
      openai_reasoning_effort: null,
    },
  },
  mode: 'named' as const,
  provider_default: 'hosted',
  providers: [
    {
      name: 'hosted',
      model: 'flash',
      base_url: 'https://api.deepseek.com/v1',
      has_api_key: true,
      api_key_env: null,
      auth: null,
      image_input: 'on' as const,
      openai_reasoning_effort: 'max',
      web: { client: true, native_search: false, native_read_url: false },
      exclude_tools: ['SubAgent'],
      available: true,
      error: null,
    },
    {
      name: 'broken',
      model: 'x',
      base_url: null,
      has_api_key: false,
      api_key_env: 'MISSING_KEY',
      auth: null,
      image_input: null,
      openai_reasoning_effort: null,
      web: { client: false, native_search: false, native_read_url: false },
      exclude_tools: [],
      available: false,
      error: 'missing or conflicting provider credentials',
    },
  ],
}

/** The endpoint row whose text names it; rows are list items of the list. */
function endpointRow(name: string): HTMLElement {
  const row = screen.getAllByRole('listitem').find(item => item.textContent?.includes(name))
  if (row === undefined) throw new Error(`缺少端点行 ${name}`)
  return row
}

describe('named endpoints', () => {
  beforeEach(() => {
    fetchMock.mockReset()
    fetchMock.mockImplementation(async (_input: RequestInfo, init?: RequestInit) => {
      const method = init?.method ?? 'GET'
      const body =
        method === 'GET'
          ? { code: 200, message: '', data: namedSummary }
          : {
              code: 200,
              message: '',
              data: { path: namedSummary.path, bytes: 10, scope: 'user', reloaded: true },
            }
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    })
  })

  it('lists the endpoints with availability and drops the legacy form', async () => {
    render(<ProviderSettings />)
    await waitFor(() => { expect(screen.getByText('hosted')).toBeDefined() })

    // 命名模式下顶层 [provider] 的端点字段不参与目录：不能再给它们控件。
    expect(screen.queryByLabelText('模型')).toBeNull()
    expect(screen.queryByRole('button', { name: /高级/ })).toBeNull()
    expect(endpointRow('hosted').textContent).toContain('https://api.deepseek.com/v1')
    expect(endpointRow('hosted').textContent).toContain('默认')
    expect(endpointRow('broken').textContent).toContain('不可用')
    expect(endpointRow('broken').textContent).toContain('missing or conflicting provider credentials')
    // 密钥只以“已配置”出现，明文永远不进页面。
    expect(document.body.textContent).not.toContain('sk-')
  })

  it('patches only the edited endpoint and keeps its key untouched', async () => {
    render(<ProviderSettings />)
    await waitFor(() => { expect(screen.getByText('hosted')).toBeDefined() })

    fireEvent.click(within(endpointRow('hosted')).getByRole('button', { name: '编辑' }))
    fireEvent.change(screen.getByLabelText('模型'), { target: { value: 'pro' } })
    fireEvent.click(screen.getByRole('button', { name: '保存端点' }))
    await waitFor(() => { expect(lastCallWith('PATCH')).toBeDefined() })

    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(Object.keys(body.providers)).toEqual(['hosted'])
    expect(body.providers.hosted.model).toBe('pro')
    expect(body.providers.hosted.base_url).toBe('https://api.deepseek.com/v1')
    expect(body.providers.hosted.web).toEqual({ client: true, native_search: false, native_read_url: false })
    expect(body.providers.hosted.exclude_tools).toEqual(['SubAgent'])
    // 没动密钥就不提交，地址没变时也不要求重填。
    expect(body.providers.hosted.api_key).toBeUndefined()
    expect(body.providers.hosted.api_key_env).toBe('')
    expect(body.providers.hosted.auth).toBe('')
  })

  it('refuses to reuse the old key when the endpoint address changes', async () => {
    render(<ProviderSettings />)
    await waitFor(() => { expect(screen.getByText('hosted')).toBeDefined() })

    fireEvent.click(within(endpointRow('hosted')).getByRole('button', { name: '编辑' }))
    fireEvent.change(screen.getByLabelText('接口地址'), {
      target: { value: 'https://other.example/v1' },
    })
    fireEvent.click(screen.getByRole('button', { name: '保存端点' }))

    // 编辑器里的警告与保存被拒的提示都说明同一件事：旧密钥不能沿用到新地址。
    await waitFor(() => {
      expect(screen.getAllByText(/必须重新输入 API Key/).length).toBeGreaterThan(0)
    })
    expect(lastCallWith('PATCH')).toBeUndefined()
  })

  it('deletes the default endpoint together with provider.default', async () => {
    render(<ProviderSettings />)
    await waitFor(() => { expect(screen.getByText('hosted')).toBeDefined() })

    fireEvent.click(within(endpointRow('hosted')).getByRole('button', { name: '删除' }))
    fireEvent.click(within(endpointRow('hosted')).getByRole('button', { name: '确认删除' }))
    await waitFor(() => { expect(lastCallWith('PATCH')).toBeDefined() })

    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(body.providers).toEqual({ hosted: null })
    expect(body.provider_default).toBe('')
  })

  it('sets another endpoint as the default', async () => {
    render(<ProviderSettings />)
    await waitFor(() => { expect(screen.getByText('broken')).toBeDefined() })

    fireEvent.click(within(endpointRow('broken')).getByRole('button', { name: '设为默认' }))
    await waitFor(() => { expect(lastCallWith('PATCH')).toBeDefined() })

    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(body).toEqual({ provider_default: 'broken' })
  })

  it('adds the first named endpoint to a legacy file and makes it the default', async () => {
    fetchMock.mockImplementation(async (_input: RequestInfo, init?: RequestInit) => {
      const method = init?.method ?? 'GET'
      const body =
        method === 'GET'
          ? { code: 200, message: '', data: { ...summary, mode: 'legacy', provider_default: null, providers: [] } }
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
    render(<ProviderSettings />)
    await waitFor(() => { expect(screen.getByLabelText('模型')).toBeDefined() })

    fireEvent.click(screen.getByRole('button', { name: /添加命名端点/ }))
    fireEvent.change(screen.getByLabelText('端点名称'), { target: { value: 'local' } })
    fireEvent.change(screen.getByLabelText('接口地址'), { target: { value: 'http://127.0.0.1:8000/v1' } })
    fireEvent.change(screen.getByLabelText('模型'), { target: { value: 'local-coder' } })
    fireEvent.change(screen.getByLabelText('API Key'), { target: { value: 'sk-local-123456' } })
    fireEvent.click(screen.getByRole('button', { name: '保存端点' }))
    await waitFor(() => { expect(lastCallWith('PATCH')).toBeDefined() })

    const body = JSON.parse(String((lastCallWith('PATCH')?.[1] as RequestInit).body))
    expect(body.providers.local.base_url).toBe('http://127.0.0.1:8000/v1')
    expect(body.providers.local.model).toBe('local-coder')
    expect(body.providers.local.api_key).toBe('sk-local-123456')
    // 没有 provider.default 就选不出端点：第一个端点必须成为默认。
    expect(body.provider_default).toBe('local')
  })
})
