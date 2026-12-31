/**
 * New-project entry: choose either a local working directory or a paired
 * remote peer's authorized shared workspace (Mode B: cloud session + remote
 * directory execution).
 */

import { useEffect, useMemo, useRef, useState } from 'react'
import { nativeBridge, nativeWorkspaceRoot } from '../data/native.ts'
import { target } from '../data/target.ts'
import {
  api,
  type ExecutionTargetInput,
  type PeerExecWorkspaceItem,
} from '../data/api.ts'
import { Button, Modal, SegmentedControl } from '../ui/primitives/index.ts'
import { usePeerUi } from './peerUi.tsx'
import css from './NewProjectDialog.module.css'

export interface NewProjectDialogProps {
  /** Path the dialog starts from (the last project, when one is known). */
  seedPath: string
  onClose: () => void
  /** Open the composing view for a validated local or remote directory. */
  onReady: (project: { cwd: string; name: string; executionTarget?: ExecutionTargetInput }) => void
}

type LocationMode = 'local' | 'remote'

const LOCATION_OPTIONS: { value: LocationMode; label: string }[] = [
  { value: 'local', label: '本机目录' },
  { value: 'remote', label: '远端设备' },
]

/**
 * Render the new-project dialog.
 * @param props - seed path, close and ready callbacks.
 * @returns the dialog element tree.
 */
export function NewProjectDialog({ seedPath, onClose, onReady }: NewProjectDialogProps) {
  const peerUi = usePeerUi()
  const pairedPeers = useMemo(() => {
    const peers = peerUi?.inventory?.settings.peers
    if (peers === undefined) return []
    const near = peerUi?.inventory?.near ?? {}
    return Object.entries(peers).map(([id, rec]) => ({
      id,
      alias: rec.alias,
      lanReachable: Boolean(near[id]),
    }))
  }, [peerUi?.inventory?.settings.peers, peerUi?.inventory?.near])
  // Hide the remote tab when already viewing a peer via Mode A (`?peer=`) or
  // when no paired peers exist.
  const canPickRemote = target.peer === null && pairedPeers.length > 0

  const [mode, setMode] = useState<LocationMode>('local')
  const [path, setPath] = useState(() => (seedPath !== '' ? seedPath : nativeWorkspaceRoot() ?? ''))
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | undefined>(undefined)

  const [selectedPeerId, setSelectedPeerId] = useState<string>('')
  const [remoteLoading, setRemoteLoading] = useState(false)
  const [remoteError, setRemoteError] = useState<string | undefined>(undefined)
  const [remoteWorkspaces, setRemoteWorkspaces] = useState<PeerExecWorkspaceItem[]>([])
  const [selectedShareId, setSelectedShareId] = useState<string>('')
  const [reloadNonce, setReloadNonce] = useState(0)

  const alive = useRef(true)
  useEffect(() => () => { alive.current = false }, [])

  const effectivePeerId = useMemo(() => {
    if (selectedPeerId !== '' && pairedPeers.some(p => p.id === selectedPeerId)) {
      return selectedPeerId
    }
    return pairedPeers[0]?.id ?? ''
  }, [selectedPeerId, pairedPeers])

  useEffect(() => {
    if (mode !== 'remote' || effectivePeerId === '') return
    let cancelled = false
    setRemoteLoading(true)
    setRemoteError(undefined)
    setRemoteWorkspaces([])
    setSelectedShareId('')
    void api.peerSharedWorkspaces(effectivePeerId)
      .then((res) => {
        if (cancelled || !alive.current) return
        if (res.code !== 200) {
          setRemoteError(res.message || `无法获取共享目录（code ${res.code}）`)
          return
        }
        const items = res.data.workspaces ?? []
        setRemoteWorkspaces(items)
        if (items.length > 0) setSelectedShareId(items[0].id)
      })
      .catch((cause) => {
        if (cancelled || !alive.current) return
        setRemoteError(cause instanceof Error ? cause.message : String(cause))
      })
      .finally(() => {
        if (!cancelled && alive.current) setRemoteLoading(false)
      })
    return () => { cancelled = true }
  }, [mode, effectivePeerId, reloadNonce])

  const directory = path.trim()
  const create = nativeBridge() !== undefined
  const selectedPeer = pairedPeers.find(p => p.id === effectivePeerId)
  const selectedWorkspace = remoteWorkspaces.find(w => w.id === selectedShareId)

  const submitLocal = async (): Promise<void> => {
    if (directory === '' || busy) return
    setBusy(true)
    setError(undefined)
    try {
      const response = await api.workspace(directory, create)
      if (response.code !== 200) {
        setError(response.message || `code ${response.code}`)
        return
      }
      if (!alive.current) return
      onReady({ cwd: response.data.cwd, name: response.data.name })
    } catch (cause) {
      if (!alive.current) return
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (alive.current) setBusy(false)
    }
  }

  const submitRemote = (): void => {
    if (selectedPeer === undefined || selectedWorkspace === undefined) return
    const virtualCwd = selectedWorkspace.virtual_cwd
    if (!virtualCwd) {
      setRemoteError('服务端未返回虚拟工作目录标识')
      return
    }
    onReady({
      cwd: virtualCwd,
      name: `${selectedPeer.alias} · ${selectedWorkspace.label}`,
      executionTarget: {
        peerId: selectedPeer.id,
        shareId: selectedWorkspace.id,
      },
    })
  }

  const canSubmit = mode === 'local'
    ? (!busy && directory !== '')
    : (!remoteLoading && selectedPeer !== undefined && selectedWorkspace !== undefined)

  return (
    <Modal
      open
      title="新建项目"
      closeLabel="关闭新建项目"
      className={css.dialogSize}
      description={
        mode === 'remote'
          ? '会话与模型留在本机（大脑端），工具与文件执行落在所选远端设备的共享目录内。'
          : '项目由工作目录派生；首次发送后才会创建会话。'
      }
      onClose={onClose}
      footer={(
        <>
          <Button size="sm" variant="ghost" disabled={busy} onClick={onClose}>取消</Button>
          <Button
            size="sm"
            variant="primary"
            type="submit"
            form="mink-new-project"
            disabled={!canSubmit}
          >
            {mode === 'remote'
              ? '使用远端目录'
              : busy
                ? '正在检查…'
                : create
                  ? '打开或创建目录'
                  : '打开目录'}
          </Button>
        </>
      )}
    >
      <form
        id="mink-new-project"
        className={css.form}
        onSubmit={(event) => {
          event.preventDefault()
          if (mode === 'remote') submitRemote()
          else void submitLocal()
        }}
      >
        {canPickRemote && (
          <SegmentedControl<LocationMode>
            id="mink-new-project-location"
            label="执行位置"
            options={LOCATION_OPTIONS}
            value={mode}
            onChange={(next) => {
              setMode(next)
              setError(undefined)
            }}
          />
        )}

        {mode === 'local'
          ? (
            <>
              <label className={css.field}>
                <span className={css.label}>工作目录</span>
                <input
                  className={css.input}
                  value={path}
                  placeholder="/path/to/project"
                  aria-label="工作目录"
                  autoComplete="off"
                  spellCheck={false}
                  data-modal-autofocus
                  onChange={(event) => { setPath(event.target.value) }}
                />
              </label>
              {error !== undefined && <p className={css.error} role="alert">{error}</p>}
            </>
          )
          : (
            <>
              <label className={css.field}>
                <span className={css.label}>远端设备</span>
                <select
                  className={css.input}
                  aria-label="远端设备"
                  value={effectivePeerId}
                  onChange={(event) => { setSelectedPeerId(event.target.value) }}
                >
                  {pairedPeers.map(peer => (
                    <option key={peer.id} value={peer.id}>
                      {peer.alias}{peer.lanReachable ? '（局域网可达）' : '（中继/离线）'}
                    </option>
                  ))}
                </select>
              </label>

              <div className={css.field}>
                <div className={css.rowHeader}>
                  <span className={css.label}>授权共享目录</span>
                  <button
                    type="button"
                    className={css.refreshBtn}
                    disabled={remoteLoading}
                    onClick={() => { setReloadNonce(n => n + 1) }}
                  >
                    {remoteLoading ? '加载中…' : '刷新'}
                  </button>
                </div>
                {remoteError !== undefined && (
                  <p className={css.error} role="alert">{remoteError}</p>
                )}
                {!remoteLoading && remoteError === undefined && remoteWorkspaces.length === 0 && (
                  <p className={css.hint}>
                    对方尚未开放共享目录。请在对方设备的「设备互控」中添加共享目录并勾选「允许借用本机共享目录执行工具」。
                  </p>
                )}
                {remoteWorkspaces.length > 0 && (
                  <div className={css.workspaceList} role="radiogroup" aria-label="授权共享目录">
                    {remoteWorkspaces.map((ws) => {
                      const active = ws.id === selectedShareId
                      return (
                        <button
                          key={ws.id}
                          type="button"
                          role="radio"
                          aria-checked={active}
                          className={`${css.workspaceCard} ${active ? css.workspaceCardActive : ''}`}
                          onClick={() => { setSelectedShareId(ws.id) }}
                        >
                          <div className={css.workspaceTitleRow}>
                            <span className={css.workspaceLabel}>{ws.label}</span>
                            {ws.read_only && <span className={css.badge}>只读</span>}
                            {!ws.read_only && !ws.allow_shell && <span className={css.badge}>禁命令</span>}
                          </div>
                          <span className={css.workspacePath}>{ws.path}</span>
                        </button>
                      )
                    })}
                  </div>
                )}
              </div>
            </>
          )}
      </form>
    </Modal>
  )
}
