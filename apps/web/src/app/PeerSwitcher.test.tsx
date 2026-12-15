import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { PeerBar } from './PeerBar.tsx'
import { PeerUiProvider } from './peerUi.tsx'
import { PeerHeaderChip, PeerPendingNotice, PeerSidebarEntry } from './PeerSwitcher.tsx'

const targetState = vi.hoisted(() => ({
  peer: null as string | null,
  probe: vi.fn<() => Promise<import('../data/target.ts').PeerRoute>>(async () => ({ kind: 'lan_direct' })),
}))

vi.mock('../data/target.ts', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../data/target.ts')>()
  return {
    ...actual,
    target: {
      get peer() {
        return targetState.peer
      },
      probe: () => targetState.probe(),
    },
  }
})

function response(data: unknown, status = 200, message = 'ok'): Response {
  return new Response(JSON.stringify({ code: status, message, data }), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

interface TestPeer {
  alias: string
  allow_control: boolean
}

function makeInventory(options: {
  enabled?: boolean
  allowIncoming?: boolean
  discovery?: boolean
  peers?: Record<string, TestPeer>
  pending?: Record<string, unknown>
} = {}): Record<string, unknown> {
  return {
    settings: {
      enabled: options.enabled ?? true,
      allow_incoming: options.allowIncoming ?? false,
      discovery: options.discovery ?? false,
      ip: '192.168.1.10',
      self_id: 'a'.repeat(64),
      peers: options.peers ?? { ['b'.repeat(64)]: { alias: 'Studio Mac', allow_control: true } },
    },
    interfaces: ['192.168.1.10'],
    near: {},
    ...(options.pending === undefined ? {} : { pending: options.pending }),
  }
}

function stubPeerFetch(inventory: unknown, options: { statusError?: string } = {}): void {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url.endsWith('/status')) {
      if (options.statusError !== undefined) return response(null, 500, options.statusError)
      return response({ boot_id: 'boot-1', cwd: '/tmp', route: { kind: 'relay' } })
    }
    if (init?.method !== undefined && init.method !== 'GET') return response(null)
    return response(inventory)
  })
  vi.stubGlobal('fetch', fetchMock)
}

beforeEach(() => {
  targetState.peer = null
  targetState.probe.mockReset()
  targetState.probe.mockResolvedValue({ kind: 'lan_direct' })
  if (typeof HTMLDialogElement !== 'undefined') {
    Object.defineProperty(HTMLDialogElement.prototype, 'showModal', {
      configurable: true,
      value(this: HTMLDialogElement) {
        this.setAttribute('open', '')
      },
    })
    Object.defineProperty(HTMLDialogElement.prototype, 'close', {
      configurable: true,
      value(this: HTMLDialogElement) {
        this.removeAttribute('open')
      },
    })
  }
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

describe('compact peer switcher', () => {
  it('replaces the global top bar with a sidebar switcher opening the shared menu and settings dialog', async () => {
    stubPeerFetch(makeInventory({ allowIncoming: true }))
    const { container } = render(
      <PeerUiProvider>
        <PeerBar />
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    const trigger = await screen.findByRole('button', { name: '设备互控' })
    expect(trigger.textContent).toContain('本机')
    expect(container.querySelector('.mk-peer')).toBeNull()
    expect(screen.queryByRole('combobox', { name: '切换工作设备' })).toBeNull()

    fireEvent.click(trigger)
    const menu = await screen.findByRole('menu')
    expect(within(menu).getByRole('menuitem', { name: '本机' })).toBeTruthy()
    expect(within(menu).getByRole('menuitem', { name: 'Studio Mac' })).toBeTruthy()
    expect(within(menu).getByText('允许被控').parentElement?.textContent).toContain('已开启')

    fireEvent.click(within(menu).getByRole('menuitem', { name: '设备互控设置…' }))
    const dialog = await screen.findByRole('dialog', { name: '设备互控' })
    expect(dialog.hasAttribute('open')).toBe(true)
  })

  it('shows remote target alias and route status on the mobile chip and marks the current device in the menu', async () => {
    targetState.peer = 'b'.repeat(64)
    targetState.probe.mockResolvedValue({ kind: 'relay', provider: 'mink-relay' })
    stubPeerFetch(makeInventory())

    render(
      <PeerUiProvider>
        <PeerHeaderChip />
      </PeerUiProvider>,
    )

    const chip = await screen.findByRole('button', { name: /切换工作设备/ })
    await waitFor(() => {
      expect(chip.getAttribute('aria-label')).toContain('Studio Mac')
    })
    await waitFor(() => {
      expect(chip.getAttribute('aria-label')).toContain('中继已连接')
    })
    expect(chip.textContent).toContain('Studio Mac')
    expect(chip.querySelector('[data-tone="relay"]')).not.toBeNull()

    fireEvent.click(chip)
    const menu = await screen.findByRole('menu')
    expect(within(menu).getByRole('menuitem', { name: /Studio Mac/ })).toBeTruthy()
    expect(within(menu).getByRole('menuitem', { name: '本机' })).toBeTruthy()
  })

  it('keeps the local mobile chip icon-only', async () => {
    stubPeerFetch(makeInventory())
    render(
      <PeerUiProvider>
        <PeerHeaderChip />
      </PeerUiProvider>,
    )

    const chip = await screen.findByRole('button', { name: '切换工作设备' })
    expect(chip.textContent).toBe('')
    expect(chip.querySelector('[data-tone]')).toBeNull()
  })

  it('surfaces pending pairing on the entry badge, notice, and menu', async () => {
    const pending = {
      id: 'pending-1',
      peer: 'c'.repeat(64),
      digits: '01234567',
      role: 'inviter',
      route: 'lan',
    }
    stubPeerFetch(makeInventory({ pending }))

    render(
      <PeerUiProvider>
        <PeerBar />
        <PeerPendingNotice />
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    const notice = await screen.findByRole('button', { name: /待确认配对/ })
    expect(notice.textContent).toContain('CCCCCCCC')

    const trigger = await screen.findByRole('button', { name: '设备互控' })
    expect(trigger.querySelector('[data-badge="pending"]')).not.toBeNull()

    fireEvent.click(trigger)
    const menu = await screen.findByRole('menu')
    fireEvent.click(within(menu).getByRole('menuitem', { name: /待确认配对/ }))
    expect(await screen.findByRole('dialog', { name: '设备互控' })).toBeTruthy()
  })

  it('keeps the menu open and reports a failed switch inline', async () => {
    stubPeerFetch(makeInventory(), { statusError: '设备离线或未获授权' })

    render(
      <PeerUiProvider>
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    const trigger = await screen.findByRole('button', { name: '设备互控' })
    fireEvent.click(trigger)
    const menu = await screen.findByRole('menu')
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Studio Mac' }))

    const alert = await within(menu).findByRole('alert')
    expect(alert.textContent).toContain('设备离线或未获授权')
    expect(screen.getByRole('menu')).toBeTruthy()
  })

  it('treats a null pending field from the server as no pending pairing', async () => {
    stubPeerFetch({ ...makeInventory({ allowIncoming: true }), pending: null })

    render(
      <PeerUiProvider>
        <PeerBar />
        <PeerPendingNotice />
        <PeerHeaderChip />
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    const trigger = await screen.findByRole('button', { name: '设备互控' })
    expect(trigger.textContent).toContain('本机')
    expect(trigger.querySelector('[data-badge="pending"]')).toBeNull()
    expect(document.querySelector('.peer-pending-notice')).toBeNull()
    expect(screen.getByRole('button', { name: '切换工作设备' })).toBeTruthy()

    fireEvent.click(trigger)
    const menu = await screen.findByRole('menu')
    expect(within(menu).queryByRole('menuitem', { name: /待确认配对/ })).toBeNull()
  })

  it('hides every peer entry when the host has no peer API', async () => {
    const fetchMock = vi.fn(async () => response(null, 404, 'not found'))
    vi.stubGlobal('fetch', fetchMock)

    render(
      <PeerUiProvider>
        <PeerSidebarEntry />
        <PeerHeaderChip />
        <PeerPendingNotice />
      </PeerUiProvider>,
    )

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalled()
    })
    expect(screen.queryByRole('button')).toBeNull()
  })
})
