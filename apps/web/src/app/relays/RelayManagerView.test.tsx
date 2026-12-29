import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { PeerUiProvider } from '../peerUi.tsx'
import { RelayManagerView } from './RelayManagerView.tsx'

const PEER_B = 'b'.repeat(64)

function jsonResponse(data: unknown, status = 200, message = ''): Response {
  return new Response(JSON.stringify({ code: status, message, data }), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

describe('RelayManagerView', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/?view=relays')
  })

  afterEach(() => {
    cleanup()
    vi.restoreAllMocks()
    window.history.replaceState(null, '', '/')
  })

  it('manages local multi-relay groups, switches modes, and pushes incremental sync', async () => {
    const calls: { url: string; method: string; body?: unknown }[] = []
    let localState = {
      enabled: true,
      allow_incoming: true,
      route_policy: 'auto',
      max_stored: 16,
      max_enabled: 4,
      relay: {
        enabled: true,
        allow_incoming: true,
        mode: 'auto',
        preferred_id: null as string | null,
        endpoints: [
          {
            id: 'r_sh',
            name: '上海主节点',
            enabled: true,
            provider: 'mink-relay',
            url: 'wss://sh.example.com',
            fp: 'fp-sh',
            has_token: true,
            spki_pin_sha256: null,
          },
          {
            id: 'r_hk',
            name: '香港备用',
            enabled: true,
            provider: 'mink-relay',
            url: 'wss://hk.example.com',
            fp: 'fp-hk',
            has_token: false,
            spki_pin_sha256: null,
          },
        ],
      },
      relay_statuses: [
        {
          id: 'r_sh',
          name: '上海主节点',
          url: 'wss://sh.example.com',
          fp: 'fp-sh',
          enabled: true,
          connected: true,
          rtt_ms: 22,
          active_bridges: 1,
          detail: 'wss://sh.example.com',
        },
        {
          id: 'r_hk',
          name: '香港备用',
          url: 'wss://hk.example.com',
          fp: 'fp-hk',
          enabled: true,
          connected: true,
          rtt_ms: 48,
          active_bridges: 0,
          detail: 'wss://hk.example.com',
        },
      ],
    }

    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url
      const method = init?.method ?? 'GET'
      const body = typeof init?.body === 'string' ? JSON.parse(init.body) : undefined
      calls.push({ url, method, body })

      if (url === '/api/peers' && method === 'GET') {
        return jsonResponse({
          settings: {
            enabled: true,
            allow_incoming: true,
            discovery: false,
            ip: null,
            self_id: 'a'.repeat(64),
            route_policy: 'auto',
            relay: localState.relay,
            peers: {
              [PEER_B]: { alias: 'Linux 开发机', allow_control: true, allow_relay: true },
            },
          },
          interfaces: [],
          near: {},
          backends: [{ kind: 'mink-relay', enabled: true, connected: true }],
          relay_statuses: localState.relay_statuses,
        })
      }
      if (url === '/api/peers/relays' && method === 'GET') {
        return jsonResponse(localState)
      }
      if (url === '/api/peers/relays/policy' && method === 'PATCH') {
        localState = {
          ...localState,
          relay: {
            ...localState.relay,
            ...(body.mode ? { mode: body.mode } : {}),
            ...(body.preferred_id !== undefined ? { preferred_id: body.preferred_id } : {}),
          },
        }
        return jsonResponse({ ...localState, committed: true })
      }
      if (url === '/api/peers/relays/sync' && method === 'POST') {
        return jsonResponse({
          results: [{ peer_id: PEER_B, ok: true, added: 1, updated: 1 }],
        })
      }
      return jsonResponse({})
    })

    const onClose = vi.fn()
    render(
      <PeerUiProvider>
        <RelayManagerView onClose={onClose} />
      </PeerUiProvider>,
    )

    expect((await screen.findAllByText('上海主节点')).length).toBeGreaterThanOrEqual(1)
    expect(screen.getByText('22 ms')).toBeTruthy()
    expect(screen.getAllByText('香港备用').length).toBeGreaterThanOrEqual(1)

    // Set "香港备用" as preferred relay.
    const preferBtns = screen.getAllByRole('button', { name: '设为优先' })
    fireEvent.click(preferBtns[1]!)

    await waitFor(() => {
      expect(calls.some(
        c => c.url === '/api/peers/relays/policy'
          && c.method === 'PATCH'
          && (c.body as Record<string, unknown>)?.preferred_id === 'r_hk'
          && (c.body as Record<string, unknown>)?.mode === 'preferred',
      )).toBe(true)
    })

    // Select target peer and push incremental sync.
    const targetCheckbox = await screen.findByLabelText('Linux 开发机')
    fireEvent.click(targetCheckbox)
    fireEvent.click(screen.getByRole('button', { name: /推送到 1 台设备/ }))

    expect(await screen.findByText(/同步成功（新增 1，更新 1）/)).toBeTruthy()
    expect(calls.some(
      c => c.url === '/api/peers/relays/sync'
        && c.method === 'POST'
        && Array.isArray((c.body as Record<string, unknown>)?.target_peer_ids),
    )).toBe(true)
  })

  it('completes remote two-phase commit automatically on destructive relay disable', async () => {
    const calls: { url: string; method: string; headers?: Record<string, string>; body?: unknown }[] = []
    let remoteR1Enabled = true

    const makeRemoteState = () => ({
      enabled: true,
      allow_incoming: true,
      route_policy: 'relay_only',
      max_stored: 16,
      max_enabled: 4,
      relay: {
        enabled: true,
        allow_incoming: true,
        mode: 'preferred',
        preferred_id: 'b_r1',
        endpoints: [
          {
            id: 'b_r1',
            name: '远端主中继',
            enabled: remoteR1Enabled,
            provider: 'mink-relay',
            url: 'wss://r1.example.com',
            fp: 'fp-1',
            has_token: true,
            spki_pin_sha256: null,
          },
          {
            id: 'b_r2',
            name: '远端备中继',
            enabled: true,
            provider: 'mink-relay',
            url: 'wss://r2.example.com',
            fp: 'fp-2',
            has_token: true,
            spki_pin_sha256: null,
          },
        ],
      },
      relay_statuses: [
        {
          id: 'b_r1',
          name: '远端主中继',
          url: 'wss://r1.example.com',
          fp: 'fp-1',
          enabled: remoteR1Enabled,
          connected: remoteR1Enabled,
          rtt_ms: 15,
          active_bridges: 1,
          detail: null,
        },
        {
          id: 'b_r2',
          name: '远端备中继',
          url: 'wss://r2.example.com',
          fp: 'fp-2',
          enabled: true,
          connected: true,
          rtt_ms: 35,
          active_bridges: 0,
          detail: null,
        },
      ],
    })

    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url
      const method = init?.method ?? 'GET'
      const body = typeof init?.body === 'string' ? JSON.parse(init.body) : undefined
      const headers = (init?.headers ?? {}) as Record<string, string>
      calls.push({ url, method, headers, body })

      if (url === '/api/peers' && method === 'GET') {
        return jsonResponse({
          settings: {
            enabled: true,
            allow_incoming: true,
            discovery: false,
            ip: null,
            self_id: 'a'.repeat(64),
            route_policy: 'auto',
            relay: { enabled: true, allow_incoming: true, mode: 'auto', endpoints: [] },
            peers: {
              [PEER_B]: { alias: '远端节点B', allow_control: true, allow_relay: true },
            },
          },
          interfaces: [],
          near: {},
          backends: [],
          relay_statuses: [],
        })
      }
      if (url === '/api/peers/relays' && method === 'GET') {
        return jsonResponse({
          enabled: true,
          allow_incoming: true,
          route_policy: 'auto',
          relay: { enabled: true, allow_incoming: true, mode: 'auto', endpoints: [] },
          relay_statuses: [],
        })
      }
      if (url === `/api/peers/${PEER_B}/status`) {
        return jsonResponse({ boot_id: 'boot-remote-1', cwd: '/srv' })
      }
      if (url === `/api/peers/${PEER_B}/proxy/api/peer-relays` && method === 'GET') {
        return jsonResponse(makeRemoteState())
      }
      if (url === `/api/peers/${PEER_B}/proxy/api/peer-relays/b_r1` && method === 'PATCH') {
        remoteR1Enabled = false
        return jsonResponse({
          ...makeRemoteState(),
          committed: false,
          commit_token: 'tok-commit-123',
          expires_in_secs: 15,
        })
      }
      if (url === `/api/peers/${PEER_B}/proxy/api/peer-relays/commit` && method === 'POST') {
        return jsonResponse({
          ...makeRemoteState(),
          committed: true,
        })
      }
      return jsonResponse({})
    })

    render(
      <PeerUiProvider>
        <RelayManagerView onClose={() => {}} />
      </PeerUiProvider>,
    )

    // Switch scope to remote peer B.
    const peerBtn = await screen.findByRole('button', { name: '远端节点B' })
    fireEvent.click(peerBtn)

    expect(await screen.findByText('远端主中继')).toBeTruthy()

    // Click "停用" on the active remote relay -> triggers two-phase commit!
    const disableButtons = screen.getAllByRole('button', { name: '停用' })
    fireEvent.click(disableButtons[0]!)

    await waitFor(() => {
      expect(calls.some(
        c => c.url === `/api/peers/${PEER_B}/proxy/api/peer-relays/commit`
          && c.method === 'POST'
          && c.headers?.['X-Mink-Boot'] === 'boot-remote-1'
          && (c.body as Record<string, unknown>)?.commit_token === 'tok-commit-123',
      )).toBe(true)
    })
  })
})
