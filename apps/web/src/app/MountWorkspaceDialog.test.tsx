import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api } from '../data/api.ts'
import { createWorkspaceClient } from '../data/target.ts'
import * as peerUiModule from './peerUi.tsx'
import { MountWorkspaceDialog } from './MountWorkspaceDialog.tsx'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})

describe('MountWorkspaceDialog and Mode A DELETE X-Mink-Boot', () => {
  it('attaches X-Mink-Boot on DELETE requests in Mode A workspace client', async () => {
    const peerId = 'a'.repeat(64)
    const calls: { url: string; method?: string; boot?: string | null }[] = []
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString()
      const headers = new Headers(init?.headers)
      calls.push({ url, method: init?.method, boot: headers.get('X-Mink-Boot') })
      if (url.endsWith('/status')) {
        return new Response(
          JSON.stringify({ code: 200, message: '', data: { boot_id: 'boot-42', cwd: '/srv' } }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        )
      }
      return new Response(
        JSON.stringify({ code: 200, message: '', data: { removed: true } }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      )
    })

    const client = createWorkspaceClient(peerId)
    const resp = await client.send('/api/sessions/s1/mounts/mnt_1?project=p1', { method: 'DELETE' })
    expect(resp.status).toBe(200)
    expect(calls.some(c => c.method === 'DELETE' && c.boot === 'boot-42')).toBe(true)
  })

  it('mounts a paired peer workspace in local mode', async () => {
    const peerId = 'b'.repeat(64)
    vi.spyOn(peerUiModule, 'usePeerUi').mockReturnValue({
      inventory: {
        settings: {
          enabled: true,
          allow_incoming: true,
          discovery: true,
          ip: null,
          self_id: 'c'.repeat(64),
          shared_workspaces: [],
          peers: {
            [peerId]: {
              alias: 'MacBook',
              allow_control: false,
              allow_remote_exec: true,
              allow_relay: true,
            },
          },
        },
        interfaces: [],
        near: { [peerId]: '192.168.1.9:4444' },
      },
      targetPeer: null,
      targetAlias: '',
      connection: { label: '', tone: 'muted' },
      retrying: false,
      retryProbe: () => {},
      dialogOpen: false,
      openDialog: () => {},
      closeDialog: () => {},
      relayViewOpen: false,
      relayViewTargetPeer: null,
      openRelayView: () => {},
      closeRelayView: () => {},
      setRelayViewTargetPeer: () => {},
      refreshInventory: async () => {},
      beginAction: () => 1,
      isCurrentAction: () => true,
      commitInventory: () => {},
      invalidateActions: () => {},
      switching: false,
      switchError: '',
      clearSwitchError: () => {},
      switchDevice: async () => {},
    })
    vi.spyOn(api, 'peerSharedWorkspaces').mockResolvedValue({
      code: 200,
      message: '',
      data: {
        boot_id: 'boot-1',
        os: 'macos',
        arch: 'aarch64',
        workspaces: [
          {
            id: 'ws_demo',
            label: 'mink',
            path: '/Users/dev/mink',
            read_only: false,
            allow_shell: true,
          },
        ],
      },
    })
    const mountedSummary = {
      mount_id: 'mnt_00112233',
      alias: 'mac-mink',
      peer_id: peerId,
      peer_alias: 'MacBook',
      share_id: 'ws_demo',
      share_label: 'mink',
      remote_path: '/Users/dev/mink',
      os: 'macos',
      arch: 'aarch64',
      read_only: false,
      allow_shell: true,
    }
    const addSpy = vi.spyOn(api, 'addSessionMount').mockResolvedValue({
      code: 200,
      message: '',
      data: { mount: mountedSummary, mounts: [mountedSummary] },
    })

    const onMounted = vi.fn()
    render(
      <MountWorkspaceDialog
        sessionId="sess-1"
        projectKey="proj-1"
        onClose={() => {}}
        onMounted={onMounted}
      />,
    )
    await waitFor(() => {
      expect(screen.getByText('mink')).toBeTruthy()
    })
    fireEvent.change(screen.getByLabelText('挂载别名'), { target: { value: 'mac-mink' } })
    fireEvent.click(screen.getByRole('button', { name: '挂载目录' }))
    await waitFor(() => {
      expect(addSpy).toHaveBeenCalledWith(
        'sess-1',
        { peer_id: peerId, share_id: 'ws_demo', alias: 'mac-mink' },
        'proj-1',
      )
      expect(onMounted).toHaveBeenCalledWith([mountedSummary], mountedSummary)
    })
  })

  it('reuses a newly created local workspace on retry when Mode A addSessionMount fails first', async () => {
    const brainPeerId = 'a'.repeat(64)
    const selfId = 'c'.repeat(64)
    const targetModule = await import('../data/target.ts')
    const origPeer = targetModule.target.peer
    Object.defineProperty(targetModule.target, 'peer', { value: brainPeerId, configurable: true })

    let postWorkspaceCalls = 0
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString()
      const method = init?.method ?? 'GET'
      if (url === '/api/peers' && method === 'GET') {
        return new Response(
          JSON.stringify({
            code: 200,
            message: '',
            data: {
              settings: {
                enabled: true,
                allow_incoming: true,
                discovery: true,
                ip: null,
                self_id: selfId,
                shared_workspaces: [],
                peers: {
                  [brainPeerId]: {
                    alias: 'FreeBSD',
                    allow_control: false,
                    allow_remote_exec: true,
                    allowed_share_ids: null,
                    allow_relay: true,
                  },
                },
              },
              interfaces: [],
              near: {},
            },
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        )
      }
      if (url === '/api/peers/local/workspaces' && method === 'POST') {
        postWorkspaceCalls += 1
        return new Response(
          JSON.stringify({
            code: 200,
            message: '',
            data: {
              id: 'ws_new_1',
              label: 'repo',
              path: '/Users/dev/repo',
              read_only: false,
              allow_shell: true,
            },
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        )
      }
      return new Response(JSON.stringify({ code: 200, message: '', data: null }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    })

    const mountedSummary = {
      mount_id: 'mnt_retry_ok',
      alias: 'mac-repo',
      peer_id: selfId,
      peer_alias: 'MacBook',
      share_id: 'ws_new_1',
      share_label: 'repo',
      remote_path: '/Users/dev/repo',
      os: 'macos',
      arch: 'aarch64',
      read_only: false,
      allow_shell: true,
    }
    const addSpy = vi
      .spyOn(api, 'addSessionMount')
      .mockResolvedValueOnce({ code: 400, message: '挂载别名无效或使用了保留名 local', data: undefined as never })
      .mockResolvedValueOnce({ code: 200, message: '', data: { mount: mountedSummary, mounts: [mountedSummary] } })

    const onMounted = vi.fn()
    try {
      render(
        <MountWorkspaceDialog
          sessionId="sess-mode-a"
          projectKey="proj-b"
          onClose={() => {}}
          onMounted={onMounted}
        />,
      )
      await waitFor(() => {
        expect(screen.getByLabelText('本机目录绝对路径')).toBeTruthy()
      })
      fireEvent.change(screen.getByLabelText('本机目录绝对路径'), { target: { value: '/Users/dev/repo' } })
      fireEvent.change(screen.getByLabelText('挂载别名'), { target: { value: 'local' } })
      fireEvent.click(screen.getByRole('button', { name: '确认授权并挂载' }))

      await waitFor(() => {
        expect(screen.getByRole('alert').textContent).toContain('local')
      })
      // Workspace was created once and dialog automatically switched to selecting it.
      expect(postWorkspaceCalls).toBe(1)
      expect(screen.getByText('repo')).toBeTruthy()

      // Fix alias and retry: must NOT re-POST /local/workspaces, must reuse ws_new_1!
      fireEvent.change(screen.getByLabelText('挂载别名'), { target: { value: 'mac-repo' } })
      fireEvent.click(screen.getByRole('button', { name: '挂载目录' }))
      await waitFor(() => {
        expect(onMounted).toHaveBeenCalledWith([mountedSummary], mountedSummary)
      })
      expect(postWorkspaceCalls).toBe(1)
      expect(addSpy).toHaveBeenLastCalledWith(
        'sess-mode-a',
        { peer_id: selfId, share_id: 'ws_new_1', alias: 'mac-repo' },
        'proj-b',
      )
    } finally {
      Object.defineProperty(targetModule.target, 'peer', { value: origPeer, configurable: true })
    }
  })
})
