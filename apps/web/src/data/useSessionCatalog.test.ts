import { act, renderHook, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SESSIONS_CHANGED_EVENT, useSessionCatalog } from './useSessionCatalog.ts'

const fetchMock = vi.fn()

beforeEach(() => {
  fetchMock.mockReset()
  fetchMock.mockImplementation(async () =>
    new Response(JSON.stringify({ code: 200, message: '', data: [] }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    }),
  )
  vi.stubGlobal('fetch', fetchMock)
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('session catalog', () => {
  it('refetches when the native host reports a change', async () => {
    renderHook(() => useSessionCatalog())
    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(1)
    })

    // 手机上删除对话的是原生页面：它返回时由宿主派发这个事件。
    act(() => {
      window.dispatchEvent(new Event(SESSIONS_CHANGED_EVENT))
    })
    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(2)
    })
  })

  it('refetches when the page becomes visible again', async () => {
    renderHook(() => useSessionCatalog())
    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(1)
    })

    act(() => {
      document.dispatchEvent(new Event('visibilitychange'))
    })
    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(2)
    })
  })
})
