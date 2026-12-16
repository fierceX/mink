import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { PeerBar } from './PeerBar.tsx'
import { PeerUiProvider } from './peerUi.tsx'
import { PeerDisconnectNotice, PeerHeaderChip, PeerPendingNotice, PeerSidebarEntry } from './PeerSwitcher.tsx'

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

  it('removes the IP selector and enables controls/pairing automatically with multiple interfaces', async () => {
    const multiNicInventory = {
      settings: {
        enabled: false,
        allow_incoming: false,
        discovery: true,
        ip: null,
        self_id: 'a'.repeat(64),
        route_policy: 'auto',
        peers: {},
      },
      interfaces: ['192.168.1.10', '10.0.0.5'],
      nearby: { ['d'.repeat(64)]: '192.168.1.25:4321' },
      near: {},
    }
    stubPeerFetch(multiNicInventory)

    render(
      <PeerUiProvider>
        <PeerBar />
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    const trigger = await screen.findByRole('button', { name: '设备互控' })
    fireEvent.click(trigger)
    const menu = await screen.findByRole('menu')
    fireEvent.click(within(menu).getByRole('menuitem', { name: '设备互控设置…' }))

    const dialog = await screen.findByRole('dialog', { name: '设备互控' })
    expect(within(dialog).queryByLabelText('本机地址')).toBeNull()
    expect(dialog.textContent).toContain('局域网直连：自动管理（192.168.1.10、10.0.0.5）')
    const enableToggle = within(dialog).getByRole('checkbox', { name: '启用设备互控' }) as HTMLInputElement
    expect(enableToggle.disabled).toBe(false)

    // With enabled=true and ip=null, nearby pairing and manual invite are enabled without picking an IP.
    cleanup()
    stubPeerFetch({
      ...multiNicInventory,
      settings: { ...multiNicInventory.settings, enabled: true },
    })
    render(
      <PeerUiProvider>
        <PeerBar />
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )
    const trigger2 = await screen.findByRole('button', { name: '设备互控' })
    fireEvent.click(trigger2)
    fireEvent.click(within(await screen.findByRole('menu')).getByRole('menuitem', { name: '设备互控设置…' }))
    const dialog2 = await screen.findByRole('dialog', { name: '设备互控' })
    const pairBtn = within(dialog2).getByRole('button', { name: '申请配对' }) as HTMLButtonElement
    expect(pairBtn.disabled).toBe(false)
    const inviteBtn = within(dialog2).getByRole('button', { name: '生成一次性邀请' }) as HTMLButtonElement
    expect(inviteBtn.disabled).toBe(false)
  })

  it('dispatches mink:peer-route-upgraded when probe upgrades from relay to lan_direct', async () => {
    targetState.peer = 'b'.repeat(64)
    targetState.probe
      .mockResolvedValueOnce({ kind: 'relay', provider: 'mink-relay' })
      .mockResolvedValueOnce({ kind: 'lan_direct', addr: '192.168.1.20:9000' })
    stubPeerFetch(makeInventory())

    const upgraded = vi.fn()
    window.addEventListener('mink:peer-route-upgraded', upgraded)

    try {
      render(
        <PeerUiProvider>
          <PeerHeaderChip />
        </PeerUiProvider>,
      )

      const chip = await screen.findByRole('button', { name: /切换工作设备/ })
      await waitFor(() => {
        expect(chip.getAttribute('aria-label')).toContain('中继已连接')
      })

      window.dispatchEvent(new Event('online'))
      await waitFor(() => {
        expect(chip.getAttribute('aria-label')).toContain('LAN 直连')
      })
      expect(upgraded).toHaveBeenCalledTimes(1)
    } finally {
      window.removeEventListener('mink:peer-route-upgraded', upgraded)
    }
  })

  it('skips background polling while hidden and resumes immediately when visible', async () => {
    vi.useFakeTimers()
    targetState.peer = 'b'.repeat(64)
    targetState.probe.mockResolvedValue({ kind: 'relay', provider: 'mink-relay' })
    const fetchMock = vi.fn(async () => response(makeInventory()))
    vi.stubGlobal('fetch', fetchMock)

    let visibility: DocumentVisibilityState = 'hidden'
    const origDesc = Object.getOwnPropertyDescriptor(document, 'visibilityState')
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => visibility,
    })

    try {
      render(
        <PeerUiProvider>
          <PeerHeaderChip />
        </PeerUiProvider>,
      )

      // Flush initial mount effects.
      await vi.advanceTimersByTimeAsync(0)
      const initialFetchCount = fetchMock.mock.calls.length
      const initialProbeCount = targetState.probe.mock.calls.length
      expect(initialFetchCount).toBeGreaterThanOrEqual(1)
      expect(initialProbeCount).toBe(1)

      // Advance 20 seconds while hidden: no polling ticks fire.
      await vi.advanceTimersByTimeAsync(20_000)
      expect(fetchMock.mock.calls.length).toBe(initialFetchCount)
      expect(targetState.probe.mock.calls.length).toBe(initialProbeCount)

      // Returning visible triggers both inventory refresh and route probe right away.
      visibility = 'visible'
      document.dispatchEvent(new Event('visibilitychange'))
      await vi.advanceTimersByTimeAsync(0)
      expect(fetchMock.mock.calls.length).toBeGreaterThan(initialFetchCount)
      expect(targetState.probe.mock.calls.length).toBeGreaterThan(initialProbeCount)
    } finally {
      vi.useRealTimers()
      if (origDesc) Object.defineProperty(document, 'visibilityState', origDesc)
      else delete (document as { visibilityState?: DocumentVisibilityState }).visibilityState
    }
  })

  it('cancels an in-flight /pair attempt if the user closes the dialog before inventory.pending arrives', async () => {
    let resolvePair!: (res: Response) => void
    const calls: Array<{ url: string; method: string }> = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = init?.method ?? 'GET'
      calls.push({ url, method })
      if (url === '/api/peers/pair' && method === 'POST') {
        return new Promise<Response>((resolve) => {
          resolvePair = resolve
        })
      }
      return response(makeInventory())
    })
    vi.stubGlobal('fetch', fetchMock)

    render(
      <PeerUiProvider>
        <PeerBar />
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    fireEvent.click(await screen.findByRole('button', { name: '设备互控' }))
    fireEvent.click(within(await screen.findByRole('menu')).getByRole('menuitem', { name: '设备互控设置…' }))
    const dialog = await screen.findByRole('dialog', { name: '设备互控' })

    fireEvent.click(within(dialog).getByText('找不到设备？使用完整邀请串'))
    fireEvent.click(within(dialog).getByRole('button', { name: '粘贴邀请' }))
    fireEvent.change(within(dialog).getByPlaceholderText('粘贴完整邀请串'), {
      target: { value: 'mink-pair-v2.dummy' },
    })
    fireEvent.click(within(dialog).getByRole('button', { name: '请求配对' }))

    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/peers/pair' && c.method === 'POST')).toBe(true)
    })

    // Close immediately while /pair is still in flight and pending is null.
    fireEvent.click(within(dialog).getByRole('button', { name: '关闭' }))
    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/peers/invite' && c.method === 'DELETE')).toBe(true)
    })

    resolvePair(response(null))
  })

  it('marks LAN-reachable candidate peers in the switcher menu without marking others offline', async () => {
    const peerA = 'b'.repeat(64)
    const peerB = 'c'.repeat(64)
    stubPeerFetch({
      ...makeInventory({
        peers: {
          [peerA]: { alias: 'Studio Mac', allow_control: true },
          [peerB]: { alias: 'Cloud Linux', allow_control: true },
        },
      }),
      near: { [peerA]: '192.168.1.20:9000' },
    })

    render(
      <PeerUiProvider>
        <PeerSidebarEntry />
      </PeerUiProvider>,
    )

    fireEvent.click(await screen.findByRole('button', { name: '设备互控' }))
    const menu = await screen.findByRole('menu')
    const itemA = within(menu).getByRole('menuitem', { name: /Studio Mac/ })
    const itemB = within(menu).getByRole('menuitem', { name: /Cloud Linux/ })
    expect(itemA.textContent).toContain('局域网可达')
    expect(itemA.querySelector('[data-tone="lan"]')).not.toBeNull()
    expect(itemB.textContent).toBe('Cloud Linux')
  })

  it('renders PeerDisconnectNotice with retry and return-to-local actions on remote outage', async () => {
    const peerId = 'b'.repeat(64)
    targetState.peer = peerId
    targetState.probe
      .mockRejectedValueOnce(new Error('设备离线或未获授权'))
      .mockResolvedValueOnce({ kind: 'lan_direct', addr: '192.168.1.20:9000' })
    stubPeerFetch(makeInventory())

    render(
      <PeerUiProvider>
        <PeerDisconnectNotice />
        <PeerHeaderChip />
      </PeerUiProvider>,
    )

    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('Studio Mac')
    expect(alert.textContent).toContain('设备离线或未获授权')
    expect(within(alert).getByRole('button', { name: '切回本机' })).toBeTruthy()

    const retryBtn = within(alert).getByRole('button', { name: '重试连接' })
    fireEvent.click(retryBtn)

    await waitFor(() => {
      expect(screen.queryByRole('alert')).toBeNull()
    })
    const chip = await screen.findByRole('button', { name: /切换工作设备/ })
    expect(chip.getAttribute('aria-label')).toContain('LAN 直连')
  })

  it('supports inline rename without window.prompt, one-step grant_control, local QR code, and native scan', async () => {
    const peerId = 'b'.repeat(64)
    const calls: Array<{ url: string; method: string; body?: unknown }> = []
    const promptSpy = vi.spyOn(window, 'prompt').mockImplementation(() => {
      throw new Error('window.prompt must not be called')
    })
    const nativeBridge = {
      scanQrCode: vi.fn(function (this: unknown): boolean {
        // ArkWeb 注入的桥方法依赖调用者作为 receiver；脱离对象调用会报
        // "non-injected object"，这里显式模拟该约束。
        if (this !== nativeBridge) {
          throw new Error("Javascript bridge method can't be invoked on a non-injected object")
        }
        return true
      }),
      takeScanResult: vi.fn(function (this: unknown): string {
        if (this !== nativeBridge) {
          throw new Error("Javascript bridge method can't be invoked on a non-injected object")
        }
        return 'ok:mink-pair-v2.scanned'
      }),
    }
    const scanMock = nativeBridge.scanQrCode
    ;(window as { minkNative?: typeof nativeBridge }).minkNative = nativeBridge

    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = init?.method ?? 'GET'
      const body = init?.body ? JSON.parse(String(init.body)) : undefined
      calls.push({ url, method, body })
      if (url === '/api/peers/invite' && method === 'POST') {
        return response({ code: 'mink-pair-v2.eyJ2IjoyLCJpZCI6ImIiLCJzZWNyZXQiOiJzIiwiZXhwIjowfQ' })
      }
      if (method !== 'GET') return response(null)
      return response(
        makeInventory({
          pending: {
            id: 'pending-grant-1',
            peer: 'd'.repeat(64),
            peer_name: 'Harmony Phone',
            digits: '12345678',
            route: 'relay',
            role: 'inviter',
          },
        }),
      )
    })
    vi.stubGlobal('fetch', fetchMock)

    try {
      render(
        <PeerUiProvider>
          <PeerBar />
          <PeerSidebarEntry />
        </PeerUiProvider>,
      )

      fireEvent.click(await screen.findByRole('button', { name: '设备互控' }))
      fireEvent.click(within(await screen.findByRole('menu')).getByRole('menuitem', { name: '设备互控设置…' }))
      const dialog = await screen.findByRole('dialog', { name: '设备互控' })

      // 1. Confirmation card shows peer_name and defaults `同时允许它控制本机` to unchecked.
      expect(dialog.textContent).toContain('Harmony Phone')
      const grantCheckbox = within(dialog).getByRole('checkbox', { name: '同时允许它控制本机' }) as HTMLInputElement
      expect(grantCheckbox.checked).toBe(false)
      fireEvent.click(grantCheckbox)
      expect(grantCheckbox.checked).toBe(true)
      expect(dialog.textContent).toContain('允许本机被控')
      fireEvent.click(within(dialog).getByRole('button', { name: '确认配对' }))
      await waitFor(() => {
        expect(calls.some((c) =>
          c.url === '/api/peers/pairing/decision' &&
          JSON.stringify(c.body) === JSON.stringify({ id: 'pending-grant-1', approve: true, grant_control: true })
        )).toBe(true)
      })

      // 2. Inline rename submits PATCH without calling window.prompt.
      fireEvent.click(within(dialog).getByRole('button', { name: '改名' }))
      const renameInput = within(dialog).getByRole('textbox', { name: '设备名称' }) as HTMLInputElement
      fireEvent.change(renameInput, { target: { value: 'Workstation Pro' } })
      fireEvent.click(within(dialog).getByRole('button', { name: '保存' }))
      await waitFor(() => {
        expect(calls.some((c) =>
          c.url === `/api/peers/${peerId}` &&
          c.method === 'PATCH' &&
          JSON.stringify(c.body) === JSON.stringify({ alias: 'Workstation Pro' })
        )).toBe(true)
      })
      expect(promptSpy).not.toHaveBeenCalled()

      // 3. With pending cleared on next render, test local QR rendering & native scan button.
      cleanup()
      calls.length = 0
      const fetchMock2 = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        const method = init?.method ?? 'GET'
        const body = init?.body ? JSON.parse(String(init.body)) : undefined
        calls.push({ url, method, body })
        if (url === '/api/peers/invite' && method === 'POST') {
          return response({ code: 'mink-pair-v2.eyJ2IjoyLCJpZCI6ImIiLCJzZWNyZXQiOiJzIiwiZXhwIjowfQ' })
        }
        if (method !== 'GET') return response(null)
        return response(makeInventory())
      })
      vi.stubGlobal('fetch', fetchMock2)

      render(
        <PeerUiProvider>
          <PeerBar />
          <PeerSidebarEntry />
        </PeerUiProvider>,
      )
      fireEvent.click(await screen.findByRole('button', { name: '设备互控' }))
      fireEvent.click(within(await screen.findByRole('menu')).getByRole('menuitem', { name: '设备互控设置…' }))
      const dialog2 = await screen.findByRole('dialog', { name: '设备互控' })

      fireEvent.click(within(dialog2).getByText('找不到设备？使用完整邀请串'))
      const scanBtn = within(dialog2).getByRole('button', { name: '扫码配对' })
      fireEvent.click(scanBtn)
      await waitFor(() => {
        expect(scanMock).toHaveBeenCalledTimes(1)
        expect(calls.some((c) =>
          c.url === '/api/peers/pair' &&
          JSON.stringify(c.body) === JSON.stringify({ code: 'mink-pair-v2.scanned', addr: null })
        )).toBe(true)
      })

      fireEvent.click(within(dialog2).getByRole('button', { name: '生成一次性邀请' }))
      const qrImg = await within(dialog2).findByRole('img', { name: '邀请二维码' })
      expect(qrImg.tagName.toLowerCase()).toBe('svg')
    } finally {
      promptSpy.mockRestore()
      delete (window as { minkNative?: unknown }).minkNative
    }
  })

  it('aborts native scan polling when the dialog closes and ignores late results', async () => {
    let scanState = 'pending'
    let takeCalls = 0
    const bridge = {
      scanQrCode: vi.fn(function (this: unknown): boolean {
        return this === bridge
      }),
      takeScanResult: vi.fn(function (this: unknown): string {
        if (this !== bridge) throw new Error('bad receiver')
        takeCalls += 1
        return scanState
      }),
    }
    ;(window as { minkNative?: typeof bridge }).minkNative = bridge

    const calls: Array<{ url: string; method: string }> = []
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = init?.method ?? 'GET'
      calls.push({ url, method })
      return response(makeInventory())
    }))

    try {
      render(
        <PeerUiProvider>
          <PeerBar />
          <PeerSidebarEntry />
        </PeerUiProvider>,
      )
      fireEvent.click(await screen.findByRole('button', { name: '设备互控' }))
      fireEvent.click(within(await screen.findByRole('menu')).getByRole('menuitem', { name: '设备互控设置…' }))
      const dialog = await screen.findByRole('dialog', { name: '设备互控' })

      fireEvent.click(within(dialog).getByText('找不到设备？使用完整邀请串'))
      fireEvent.click(within(dialog).getByRole('button', { name: '扫码配对' }))
      await waitFor(() => {
        expect(bridge.scanQrCode).toHaveBeenCalledTimes(1)
        expect(takeCalls).toBeGreaterThanOrEqual(1)
      })

      fireEvent.click(within(dialog).getByRole('button', { name: '关闭' }))
      const callsAfterClose = takeCalls
      scanState = 'ok:mink-pair-v2.late'
      await new Promise((r) => setTimeout(r, 200))

      expect(takeCalls).toBe(callsAfterClose)
      expect(calls.some((c) => c.url === '/api/peers/pair')).toBe(false)
    } finally {
      delete (window as { minkNative?: unknown }).minkNative
    }
  })
})
