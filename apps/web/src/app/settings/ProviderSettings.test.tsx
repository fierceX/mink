import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ProviderSettings } from './ProviderSettings.tsx'

afterEach(cleanup)

const summary = {
  path: '/tmp/workspace/.minkrc',
  exists: true,
  bytes: 42,
  parse_error: null,
  model: 'flash',
  base_url: 'https://api.deepseek.com/v1',
  api_key: 'sk-1****cdef',
}

const fetchMock = vi.fn()

beforeEach(() => {
  fetchMock.mockReset()
  fetchMock.mockImplementation(async (_input: RequestInfo, init?: RequestInit) => {
    const method = init?.method ?? 'GET'
    const body =
      method === 'PUT'
        ? { code: 200, message: '', data: { path: summary.path, bytes: 10 } }
        : { code: 200, message: '', data: summary }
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

describe('provider settings', () => {
  it('shows the masked summary the server reports', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByText('flash')).toBeDefined()
    })
    // The plain key never reaches the page; only the masked form is rendered.
    expect(screen.getByText('sk-1****cdef')).toBeDefined()
    expect(screen.getByText('https://api.deepseek.com/v1')).toBeDefined()
  })

  it('refuses an empty paste without calling the server', async () => {
    render(<ProviderSettings />)
    await waitFor(() => {
      expect(screen.getByText('flash')).toBeDefined()
    })
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    expect(await screen.findByText(/先粘贴或导入/)).toBeDefined()
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('reads and writes the same selected workspace', async () => {
    render(<ProviderSettings cwd="/projects/B with space" />)
    await waitFor(() => {
      expect(screen.getByText('flash')).toBeDefined()
    })
    fireEvent.change(screen.getByLabelText('粘贴 .minkrc 内容'), {
      target: { value: '[provider]\nmodel = "flash"\n' },
    })
    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    await waitFor(() => {
      expect(screen.getByText(/已写入/)).toBeDefined()
    })
    const put = fetchMock.mock.calls.find(([, init]) => (init as RequestInit | undefined)?.method === 'PUT')
    expect(fetchMock.mock.calls.every(([url]) =>
      url === '/api/config?cwd=%2Fprojects%2FB%20with%20space')).toBe(true)
    expect(put).toBeDefined()
    expect(String((put?.[1] as RequestInit).body)).toContain('model = \\"flash\\"')
  })
})
