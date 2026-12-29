import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  notificationTargetUrl,
  useNotifications,
  type NotificationEvent,
} from './notifications.ts'
import { NotificationCenterModal } from '../app/notifications/NotificationCenter.tsx'

class FakeEventSource {
  static instances: FakeEventSource[] = []
  private listeners = new Map<string, ((ev: MessageEvent<string>) => void)[]>()
  onerror: (() => void) | null = null
  closed = false

  constructor(readonly url: string) {
    FakeEventSource.instances.push(this)
  }

  addEventListener(type: string, cb: (ev: MessageEvent<string>) => void): void {
    const list = this.listeners.get(type) ?? []
    list.push(cb)
    this.listeners.set(type, list)
  }

  emit(type: string, payload: unknown): void {
    const ev = { data: JSON.stringify(payload) } as MessageEvent<string>
    for (const cb of this.listeners.get(type) ?? []) cb(ev)
  }

  close(): void {
    this.closed = true
  }
}

class FakeBroadcastChannel {
  static channels = new Map<string, Set<FakeBroadcastChannel>>()
  onmessage: ((ev: MessageEvent) => void) | null = null

  constructor(readonly name: string) {
    const group = FakeBroadcastChannel.channels.get(name) ?? new Set()
    group.add(this)
    FakeBroadcastChannel.channels.set(name, group)
  }

  postMessage(data: unknown): void {
    for (const peer of FakeBroadcastChannel.channels.get(this.name) ?? []) {
      if (peer === this) continue
      peer.onmessage?.({ data } as MessageEvent)
    }
  }

  close(): void {
    FakeBroadcastChannel.channels.get(this.name)?.delete(this)
  }
}

function Harness({
  currentSessionId,
  onNavigate,
}: {
  currentSessionId?: string
  onNavigate: (event: NotificationEvent) => void
}) {
  const handle = useNotifications({
    currentSessionId,
    browserEnabled: true,
    inAppEnabled: true,
    onNavigate,
  })
  return (
    <div>
      <span data-testid="unread">{handle.unreadCount}</span>
      <span data-testid="toast">{handle.toast?.id ?? 'none'}</span>
      <NotificationCenterModal
        open
        items={handle.items}
        unreadCount={handle.unreadCount}
        isUnread={handle.isUnread}
        permission={handle.permission}
        onRequestPermission={() => { void handle.requestPermission() }}
        onSelect={(ev) => { handle.markRead(ev.id); onNavigate(ev) }}
        onMarkAllRead={handle.markAllRead}
        onClearAll={handle.clearAll}
        onClose={() => {}}
      />
    </div>
  )
}

afterEach(() => {
  cleanup()
  FakeEventSource.instances = []
  FakeBroadcastChannel.channels.clear()
  localStorage.clear()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('notifications', () => {
  it('builds deep-link URLs for local and remote sessions', () => {
    expect(notificationTargetUrl({
      id: 'n1',
      ts: 1,
      kind: 'turn_completed',
      title: 'Local',
      body: 'Done',
      session_id: 's-local',
      project_key: 'proj-1',
    })).toBe('/?session=s-local&project=proj-1')

    expect(notificationTargetUrl({
      id: 'n2',
      ts: 2,
      kind: 'goal_needs_review',
      title: 'Remote',
      body: 'Review needed',
      session_id: 's-remote',
      project_key: 'proj-2',
      source_peer_id: 'peer-linux',
      source_peer_name: 'Linux Server',
    })).toBe('/?peer=peer-linux&session=s-remote&project=proj-2')
  })

  it('delivers browser Notification with dedup tag and navigates on click', async () => {
    const created: { title: string; options: NotificationOptions; onclick: (() => void) | null; close: ReturnType<typeof vi.fn> }[] = []
    class FakeNotification {
      static permission = 'granted'
      onclick: (() => void) | null = null
      close = vi.fn()
      constructor(title: string, options: NotificationOptions = {}) {
        created.push({ title, options, onclick: null, close: this.close })
        const rec = created[created.length - 1]!
        Object.defineProperty(this, 'onclick', {
          get: () => rec.onclick,
          set: (fn: (() => void) | null) => { rec.onclick = fn },
        })
      }
    }

    const focusSpy = vi.spyOn(window, 'focus').mockImplementation(() => {})
    vi.stubGlobal('Notification', FakeNotification)
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal('BroadcastChannel', FakeBroadcastChannel)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ code: 200, message: '', data: { notifications: [] } }), { status: 200 }),
    ))

    const onNavigate = vi.fn()
    render(<Harness currentSessionId="ses-active" onNavigate={onNavigate} />)

    await waitFor(() => {
      expect(FakeEventSource.instances.length).toBe(1)
    })

    const event: NotificationEvent = {
      id: 'p-peer1-n10',
      ts: Date.now(),
      kind: 'turn_completed',
      title: 'Build Done',
      body: 'All tests passed',
      session_id: 'ses-remote',
      project_key: 'proj-r',
      source_peer_id: 'peer1',
      source_peer_name: 'BuildBox',
    }
    act(() => {
      FakeEventSource.instances[0]!.emit('notification', event)
    })

    await waitFor(() => {
      expect(created.length).toBe(1)
    })
    expect(created[0]!.title).toBe('[BuildBox] Build Done')
    expect(created[0]!.options.tag).toBe('p-peer1-n10')
    expect(screen.getByTestId('toast').textContent).toBe('p-peer1-n10')
    expect(screen.getByTestId('unread').textContent).toBe('1')
    expect(screen.getByText('BuildBox')).toBeDefined()

    act(() => {
      created[0]!.onclick?.()
    })
    expect(focusSpy).toHaveBeenCalled()
    expect(onNavigate).toHaveBeenCalledWith(event)
  })

  it('suppresses notifications when another open tab is focused on the same peer and session', async () => {
    const created: string[] = []
    class FakeNotification {
      static permission = 'granted'
      constructor(title: string) { created.push(title) }
    }
    vi.stubGlobal('Notification', FakeNotification)
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal('BroadcastChannel', FakeBroadcastChannel)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ code: 200, message: '', data: { notifications: [] } }), { status: 200 }),
    ))

    const onNavigate = vi.fn()
    render(<Harness currentSessionId="ses-local" onNavigate={onNavigate} />)
    await waitFor(() => {
      expect(FakeEventSource.instances.length).toBe(1)
    })

    // Simulate a second open tab actively focused on peer-2 / ses-9.
    const sibling = new FakeBroadcastChannel('mink-notifications-v1')
    act(() => {
      sibling.postMessage({
        type: 'focus',
        tabId: 'other-tab',
        peerId: 'peer-2',
        sessionId: 'ses-9',
        focused: true,
        ts: Date.now(),
      })
    })

    act(() => {
      FakeEventSource.instances[0]!.emit('notification', {
        id: 'p-peer2-n1',
        ts: Date.now(),
        kind: 'turn_completed',
        title: 'Already Seen',
        body: 'Should stay quiet',
        session_id: 'ses-9',
        project_key: 'proj-9',
        source_peer_id: 'peer-2',
        source_peer_name: 'DevServer',
      })
    })

    // Neither toast nor OS notification should fire, and unread stays 0.
    expect(screen.getByTestId('toast').textContent).toBe('none')
    expect(screen.getByTestId('unread').textContent).toBe('0')
    await new Promise(resolve => setTimeout(resolve, 100))
    expect(created.length).toBe(0)
    sibling.close()
  })

  it('suppresses local browser notifications inside ArkWeb while keeping notification center', async () => {
    const created: string[] = []
    class FakeNotification {
      static permission = 'granted'
      constructor(title: string) { created.push(title) }
    }
    vi.stubGlobal('minkNative', { openFile: vi.fn() })
    vi.stubGlobal('Notification', FakeNotification)
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal('BroadcastChannel', FakeBroadcastChannel)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ code: 200, message: '', data: { notifications: [] } }), { status: 200 }),
    ))

    const onNavigate = vi.fn()
    render(<Harness currentSessionId="ses-1" onNavigate={onNavigate} />)
    await waitFor(() => {
      expect(FakeEventSource.instances.length).toBe(1)
    })

    act(() => {
      FakeEventSource.instances[0]!.emit('notification', {
        id: 'n-local-1',
        ts: Date.now(),
        kind: 'turn_completed',
        title: 'Local Phone Run',
        body: 'Handled by native banner',
        session_id: 'ses-2',
        project_key: 'proj-1',
      })
    })

    await new Promise(resolve => setTimeout(resolve, 100))
    expect(created.length).toBe(0)
    // Still visible in notification center and clickable to navigate.
    fireEvent.click(screen.getByText('Local Phone Run'))
    expect(onNavigate).toHaveBeenCalledTimes(1)
  })
})
