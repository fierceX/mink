import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SseClient } from './sse'
import { target } from './target'

/** Minimal EventSource double; the controller only needs the four callbacks. */
class FakeEventSource {
  static instances: FakeEventSource[] = []
  onopen: (() => void) | null = null
  onerror: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  closed = false

  constructor(public url: string) {
    FakeEventSource.instances.push(this)
  }

  close() {
    this.closed = true
  }
}

describe('SseClient reconnection', () => {
  beforeEach(() => {
    FakeEventSource.instances = []
    vi.useFakeTimers()
    vi.stubGlobal('EventSource', FakeEventSource as unknown as typeof EventSource)
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.unstubAllGlobals()
  })

  it('reports the gap and reconnects with backoff instead of staying closed', () => {
    const seen: string[] = []
    const client = new SseClient('s', event => seen.push(String(event.type)), (reason) => seen.push(reason))

    client.connect()
    expect(FakeEventSource.instances).toHaveLength(1)
    FakeEventSource.instances[0]!.onerror?.()
    expect(seen).toContain('transport')
    expect(FakeEventSource.instances).toHaveLength(1)

    // First retry waits the initial backoff (500ms), not a tight loop.
    vi.advanceTimersByTime(499)
    expect(FakeEventSource.instances).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(FakeEventSource.instances).toHaveLength(2)

    // The reconnect's own failure doubles the delay (500 -> 1000).
    FakeEventSource.instances[1]!.onerror?.()
    vi.advanceTimersByTime(999)
    expect(FakeEventSource.instances).toHaveLength(2)
    vi.advanceTimersByTime(1)
    expect(FakeEventSource.instances).toHaveLength(3)
    client.close()
  })

  it('offline closes the stream and online reconnects', () => {
    const seen: string[] = []
    const client = new SseClient('s', event => seen.push(String(event.type)), (reason) => seen.push(reason))
    client.connect()
    const first = FakeEventSource.instances[0]!

    window.dispatchEvent(new Event('offline'))
    expect(seen).toContain('offline')
    expect(first.closed).toBe(true)

    window.dispatchEvent(new Event('online'))
    vi.advanceTimersByTime(500)
    expect(FakeEventSource.instances).toHaveLength(2)
    client.close()
  })

  it('a closed session stops the reconnect loop', () => {
    const seen: string[] = []
    const client = new SseClient('s', event => seen.push(String(event.type)), (reason) => seen.push(reason))
    client.connect()
    const first = FakeEventSource.instances[0]!
    first.onmessage?.({ data: JSON.stringify({ type: 'session_closed' }) })
    expect(seen).toContain('session_closed')

    vi.advanceTimersByTime(60_000)
    expect(FakeEventSource.instances).toHaveLength(1)
    client.close()
  })

  it('reconnects immediately when the browser comes back online', () => {
    vi.useFakeTimers()
    const client = new SseClient('s1', () => {}, () => {})
    client.connect()
    expect(FakeEventSource.instances).toHaveLength(1)

    FakeEventSource.instances[0]!.onerror?.()
    window.dispatchEvent(new Event('online'))
    // Online event resets backoff and opens the next EventSource immediately.
    expect(FakeEventSource.instances).toHaveLength(2)
    client.close()
  })

  it('reconnects immediately when a remote peer upgrades from relay to LAN', () => {
    const mutableTarget = target as { peer: string | null }
    const prevPeer = mutableTarget.peer
    mutableTarget.peer = 'a'.repeat(64)
    try {
      const client = new SseClient('s1', () => {}, () => {}, 'proj', () => {}, true)
      client.connect()
      expect(FakeEventSource.instances).toHaveLength(1)
      const first = FakeEventSource.instances[0]!

      window.dispatchEvent(new CustomEvent('mink:peer-route-upgraded'))
      expect(first.closed).toBe(true)
      expect(FakeEventSource.instances).toHaveLength(2)
      client.close()
    } finally {
      mutableTarget.peer = prevPeer
    }
  })

  it('retries a rate-limited remote session check without marking the session closed', async () => {
    const previous = target.peer
    const probe = vi.spyOn(target, 'probe').mockResolvedValue(undefined)
    const fetch = vi.fn().mockResolvedValueOnce({ ok: false, status: 429 })
      .mockResolvedValueOnce({ ok: true, json: async () => ({ data: { open: true } }) })
    vi.stubGlobal('fetch', fetch)
    const disconnected = vi.fn()
    const client = new SseClient('session', () => {}, disconnected, 'project')
    try {
      target.peer = 'a'.repeat(64)
      client.connect()
      FakeEventSource.instances[0]!.onerror?.()
      await vi.advanceTimersByTimeAsync(500)
      expect(disconnected).not.toHaveBeenCalledWith('session_closed')
      await vi.advanceTimersByTimeAsync(1000)
      expect(fetch).toHaveBeenCalledTimes(2)
      expect(FakeEventSource.instances).toHaveLength(2)
    } finally {
      client.close()
      probe.mockRestore()
      target.peer = previous
    }
  })
})
