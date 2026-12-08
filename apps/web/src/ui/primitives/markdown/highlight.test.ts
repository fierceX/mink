import { afterEach, describe, expect, it, vi } from 'vitest'

afterEach(() => {
  vi.resetModules()
  vi.restoreAllMocks()
})

describe('highlight lazy loader retry', () => {
  it('resets coreRequested when highlight-core import rejects so later renders can retry', async () => {
    let fail = true
    vi.doMock('./highlight-core.ts', async () => {
      if (fail) {
        fail = false
        throw new Error('transient network error')
      }
      const actual = await vi.importActual<typeof import('./highlight-core.ts')>('./highlight-core.ts')
      return actual
    })
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
    const mod = await import('./highlight.ts')
    const notified = vi.fn()
    const unsub = mod.subscribeGrammarLoaded(notified)

    // First attempt triggers requestCore(), which fails and must clear coreRequested.
    expect(mod.highlightToHtml('const x = 1', 'ts')).toBeUndefined()
    await vi.waitFor(() => {
      expect(errSpy).toHaveBeenCalled()
    })
    expect(notified).not.toHaveBeenCalled()

    // Second attempt retries importing core and succeeds.
    expect(mod.highlightToHtml('const x = 1', 'ts')).toBeUndefined()
    await vi.waitFor(() => {
      expect(notified).toHaveBeenCalledTimes(1)
    })
    expect(mod.highlightToHtml('const x = 1', 'ts')).toContain('<pre')
    unsub()
  })

  it('removes failed lazy grammar from requested so subsequent calls retry', async () => {
    let failPython = true
    vi.doMock('@shikijs/langs/python', async () => {
      if (failPython) {
        failPython = false
        throw new Error('grammar chunk unavailable')
      }
      const actual = await vi.importActual<typeof import('@shikijs/langs/python')>('@shikijs/langs/python')
      return actual
    })
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
    const mod = await import('./highlight.ts')
    const notified = vi.fn()
    const unsub = mod.subscribeGrammarLoaded(notified)

    // Warm core first using boot grammar `ts`.
    mod.highlightToHtml('const a = 1', 'ts')
    await vi.waitFor(() => {
      expect(notified).toHaveBeenCalledTimes(1)
    })

    // First python request fails and clears `requested` entry.
    expect(mod.highlightToHtml('print(1)', 'python')).toBeUndefined()
    await vi.waitFor(() => {
      expect(errSpy).toHaveBeenCalled()
    })

    // Next call retries importing python grammar and succeeds.
    expect(mod.highlightToHtml('print(1)', 'python')).toBeUndefined()
    await vi.waitFor(() => {
      expect(notified).toHaveBeenCalledTimes(2)
    })
    expect(mod.highlightToHtml('print(1)', 'python')).toContain('<pre')
    unsub()
  })
})
