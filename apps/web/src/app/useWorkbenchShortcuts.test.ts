import { act, renderHook, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useSessionCatalog } from '../data/useSessionCatalog.ts'
import { useWorkbenchLifecycle } from './useWorkbenchShortcuts.ts'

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
  Object.defineProperty(document, 'visibilityState', { value: 'visible', configurable: true })
  Object.defineProperty(document, 'hidden', { value: false, configurable: true })
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('useWorkbenchLifecycle', () => {
  it('does not duplicate /api/sessions fetches on visibilitychange alongside useSessionCatalog', async () => {
    const checkVersion = vi.fn()
    const reconnect = vi.fn()
    renderHook(() => {
      const catalog = useSessionCatalog()
      useWorkbenchLifecycle({
        current: undefined,
        composingName: undefined,
        connection: 'disconnected',
        running: false,
        refreshCatalog: catalog.refresh,
        checkVersion,
        reconnect,
        stop: vi.fn(),
        toggleSidebar: vi.fn(),
        toggleDetails: vi.fn(),
        openPalette: vi.fn(),
      })
      return catalog
    })

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(1)
    })

    act(() => {
      document.dispatchEvent(new Event('visibilitychange'))
    })
    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(2)
    })
    expect(checkVersion).toHaveBeenCalledTimes(1)

    act(() => {
      window.dispatchEvent(new Event('online'))
    })
    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(3)
    })
    expect(checkVersion).toHaveBeenCalledTimes(2)
  })
})
