import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api, type ApiResponse } from '../data/api.ts'
import * as peerUiModule from './peerUi.tsx'
import { NewProjectDialog } from './NewProjectDialog.tsx'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => { resolve = done })
  return { promise, resolve }
}

describe('new project dialog', () => {
  it('prefills the native workspace root when no seed path is given', () => {
    ;(window as { minkNative?: unknown }).minkNative = {
      getWorkspaceRoot: () => '/data/storage/el2/base/haps/entry/files/workspace',
    }
    render(<NewProjectDialog seedPath="" onClose={() => {}} onReady={() => {}} />)
    expect((screen.getByLabelText('工作目录') as HTMLInputElement).value)
      .toBe('/data/storage/el2/base/haps/entry/files/workspace')
    delete (window as { minkNative?: unknown }).minkNative
  })

  it('drops a directory check that finishes after the dialog closed', async () => {
    const check = deferred<ApiResponse<{ cwd: string; project_key: string; name: string }>>()
    vi.spyOn(api, 'workspace').mockReturnValue(check.promise)
    const ready = vi.fn()
    const { unmount } = render(
      <NewProjectDialog seedPath="/tmp/project" onClose={() => {}} onReady={ready} />,
    )
    fireEvent.change(screen.getByLabelText('工作目录'), { target: { value: '/tmp/project' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    unmount()
    await act(async () => {
      check.resolve({ code: 200, message: '', data: { cwd: '/tmp/project', project_key: 'p', name: 'project' } })
    })
    expect(ready).not.toHaveBeenCalled()
  })

  it('lets the user select a paired remote peer shared workspace', async () => {
    const peerId = 'a'.repeat(64)
    vi.spyOn(peerUiModule, 'usePeerUi').mockReturnValue({
      inventory: {
        settings: {
          enabled: true,
          allow_incoming: true,
          discovery: true,
          ip: null,
          self_id: 'b'.repeat(64),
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
        near: { [peerId]: '192.168.1.5:4444' },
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
            id: 'ws_demo123',
            label: 'mink',
            path: '/Users/dev/mink',
            read_only: true,
            allow_shell: false,
            virtual_cwd: '/home/.mink/remote-targets/aaaaaaaaaaaaaaaa/ws_demo123',
            project_key: 'proj_remote_1',
          },
        ],
      },
    })

    const ready = vi.fn()
    render(<NewProjectDialog seedPath="" onClose={() => {}} onReady={ready} />)
    fireEvent.click(screen.getByRole('tab', { name: '远端设备' }))
    await waitFor(() => {
      expect(screen.getByText('mink')).toBeTruthy()
      expect(screen.getByText('只读')).toBeTruthy()
    })
    fireEvent.click(screen.getByRole('button', { name: '使用远端目录' }))
    expect(ready).toHaveBeenCalledWith({
      cwd: '/home/.mink/remote-targets/aaaaaaaaaaaaaaaa/ws_demo123',
      name: 'MacBook · mink',
      executionTarget: {
        peerId,
        shareId: 'ws_demo123',
      },
    })
  })
})
