/**
 * Dynamic session mount dialog (`+ 挂载目录`):
 *
 * - In Mode A (`target.peer !== null`, e.g. Laptop A browsing Server B):
 *   bridges both hosts in one step — reads Laptop A's local shared workspaces,
 *   optionally adds a new local directory, auto-checks & grants least-privilege
 *   `allow_remote_exec` (narrowing `allowed_share_ids` when enabling from false,
 *   never touching `allow_control`), and mounts it onto Server B's session.
 * - In Local mode (`target.peer === null`):
 *   picks one of the server's paired peers, queries its authorized shared
 *   workspaces, and mounts the chosen workspace onto the session.
 */

import { useEffect, useMemo, useRef, useState } from 'react'
import {
  api,
  type PeerExecWorkspaceItem,
  type SessionMountSummary,
} from '../data/api.ts'
import { target } from '../data/target.ts'
import { Button, Modal } from '../ui/primitives/index.ts'
import { local, usePeerUi, type PeerInventory, type SharedWorkspace } from './peerUi.tsx'
import { rememberTempMountShare } from '../data/tempMountStorage.ts'
import css from './MountWorkspaceDialog.module.css'

export interface MountWorkspaceDialogProps {
  sessionId: string
  projectKey?: string | undefined
  onClose: () => void
  onMounted: (mounts: SessionMountSummary[], added: SessionMountSummary) => void
}

function isTransientUnreachableError(cause: unknown): boolean {
  const msg = cause instanceof Error ? cause.message : String(cause)
  return msg.includes('离线') || msg.includes('不可达') || msg.includes('unreachable') || msg.includes('502')
}

export function MountWorkspaceDialog({
  sessionId,
  projectKey,
  onClose,
  onMounted,
}: MountWorkspaceDialogProps) {
  const peerUi = usePeerUi()
  const remoteBrainPeerId = target.peer
  const isModeA = remoteBrainPeerId !== null

  const alive = useRef(true)
  useEffect(() => () => { alive.current = false }, [])

  // Mode A state (current local laptop -> remote brain session)
  const [localInv, setLocalInv] = useState<PeerInventory | undefined>(() => peerUi?.inventory)
  const [localLoading, setLocalLoading] = useState(false)
  const [selectedLocalShareId, setSelectedLocalShareId] = useState('')
  const [addingNew, setAddingNew] = useState(false)
  const [newPath, setNewPath] = useState('')
  const [newLabel, setNewLabel] = useState('')
  const [newReadOnly, setNewReadOnly] = useState(false)
  const [newAllowShell, setNewAllowShell] = useState(true)
  const [temporaryShare, setTemporaryShare] = useState(false)
  const tempCreatedShareIds = useRef(new Set<string>())

  // Local mode state (picking one of this server's paired peers)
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
  const [selectedPeerId, setSelectedPeerId] = useState('')
  const effectivePeerId = useMemo(() => {
    if (selectedPeerId !== '' && pairedPeers.some(p => p.id === selectedPeerId)) return selectedPeerId
    return pairedPeers[0]?.id ?? ''
  }, [selectedPeerId, pairedPeers])
  const [peerWorkspaces, setPeerWorkspaces] = useState<PeerExecWorkspaceItem[]>([])
  const [peerWsLoading, setPeerWsLoading] = useState(false)
  const [peerWsError, setPeerWsError] = useState<string | undefined>(undefined)
  const [selectedRemoteShareId, setSelectedRemoteShareId] = useState('')
  const [reloadNonce, setReloadNonce] = useState(0)

  const [alias, setAlias] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | undefined>(undefined)

  // Refresh local inventory in Mode A on mount.
  useEffect(() => {
    if (!isModeA) return
    let cancelled = false
    setLocalLoading(true)
    void local<PeerInventory>()
      .then((inv) => {
        if (cancelled || !alive.current) return
        setLocalInv(inv)
        const list = inv.settings.shared_workspaces ?? []
        if (list.length > 0) {
          setSelectedLocalShareId(prev => (prev !== '' && list.some(w => w.id === prev) ? prev : list[0].id))
          setAddingNew(false)
        } else {
          setAddingNew(true)
        }
      })
      .catch((cause) => {
        if (cancelled || !alive.current) return
        setError(cause instanceof Error ? cause.message : String(cause))
      })
      .finally(() => {
        if (!cancelled && alive.current) setLocalLoading(false)
      })
    return () => { cancelled = true }
  }, [isModeA])

  // Load selected peer's shared workspaces in local mode.
  useEffect(() => {
    if (isModeA || effectivePeerId === '') return
    let cancelled = false
    setPeerWsLoading(true)
    setPeerWsError(undefined)
    setPeerWorkspaces([])
    setSelectedRemoteShareId('')
    void api.peerSharedWorkspaces(effectivePeerId)
      .then((res) => {
        if (cancelled || !alive.current) return
        if (res.code !== 200) {
          setPeerWsError(res.message || `无法获取共享目录（code ${res.code}）`)
          return
        }
        const items = res.data.workspaces ?? []
        setPeerWorkspaces(items)
        if (items.length > 0) setSelectedRemoteShareId(items[0].id)
      })
      .catch((cause) => {
        if (cancelled || !alive.current) return
        setPeerWsError(cause instanceof Error ? cause.message : String(cause))
      })
      .finally(() => {
        if (!cancelled && alive.current) setPeerWsLoading(false)
      })
    return () => { cancelled = true }
  }, [isModeA, effectivePeerId, reloadNonce])

  const localShares: SharedWorkspace[] = localInv?.settings.shared_workspaces ?? []
  const brainPeerRecord = remoteBrainPeerId !== null
    ? localInv?.settings.peers[remoteBrainPeerId]
    : undefined
  const routeKind = target.route()?.kind
  const needsRelayIncoming = isModeA
    && routeKind === 'relay'
    && localInv !== undefined
    && !localInv.settings.relay?.allow_incoming
  const needsIncoming = isModeA && localInv !== undefined && !localInv.settings.allow_incoming
  const needsRemoteExecGrant = isModeA && brainPeerRecord !== undefined && !brainPeerRecord.allow_remote_exec
  const chosenLocalShareId = addingNew ? '__new__' : selectedLocalShareId
  const needsShareWhitelistAdd = isModeA
    && brainPeerRecord !== undefined
    && Boolean(brainPeerRecord.allow_remote_exec)
    && Array.isArray(brainPeerRecord.allowed_share_ids)
    && (addingNew || !brainPeerRecord.allowed_share_ids.includes(chosenLocalShareId))

  const autoGrantSteps: string[] = []
  if (isModeA) {
    if (addingNew) autoGrantSteps.push('将所填目录添加到本机共享目录列表')
    if (needsIncoming) autoGrantSteps.push('开启本机入站连接（allow_incoming）')
    if (needsRelayIncoming) autoGrantSteps.push('开启本机中继入站（relay.allow_incoming）')
    if (needsRemoteExecGrant) {
      autoGrantSteps.push(`授权远端设备「${brainPeerRecord?.alias ?? ''}」仅访问本次所选目录（不授予整机控制权）`)
    } else if (needsShareWhitelistAdd) {
      autoGrantSteps.push(`将该目录加入「${brainPeerRecord?.alias ?? ''}」的允许访问白名单`)
    }
  }

  const submitModeA = async (): Promise<void> => {
    if (remoteBrainPeerId === null || localInv === undefined || busy) return
    setBusy(true)
    setError(undefined)
    try {
      let shareId = selectedLocalShareId
      if (addingNew) {
        const trimmedPath = newPath.trim()
        if (!trimmedPath) {
          setError('请输入本机目录的绝对路径')
          return
        }
        const created = await local<SharedWorkspace>('/local/workspaces', 'POST', {
          path: trimmedPath,
          ...(newLabel.trim() ? { label: newLabel.trim() } : {}),
          read_only: newReadOnly,
          allow_shell: !newReadOnly && newAllowShell,
        })
        shareId = created.id
        if (temporaryShare) {
          tempCreatedShareIds.current.add(created.id)
        }
        // Immediately sync created workspace into local state and switch out of
        // `addingNew` so any retry after a downstream failure reuses `created.id`
        // instead of re-posting the same path (409).
        if (alive.current) {
          setLocalInv(prev => {
            if (prev === undefined) return prev
            const existing = prev.settings.shared_workspaces ?? []
            const merged = existing.some(w => w.id === created.id)
              ? existing
              : [...existing, created]
            return {
              ...prev,
              settings: { ...prev.settings, shared_workspaces: merged },
            }
          })
          setSelectedLocalShareId(created.id)
          setAddingNew(false)
        }
      }
      if (!shareId) {
        setError('请选择一个本机共享目录')
        return
      }

      let openedInboundNow = false
      if (needsIncoming || needsRelayIncoming) {
        await local('/local', 'PATCH', {
          ...(needsIncoming ? { allow_incoming: true } : {}),
          ...(needsRelayIncoming ? { relay: { allow_incoming: true } } : {}),
        })
        openedInboundNow = true
        if (alive.current) {
          setLocalInv(prev => {
            if (prev === undefined) return prev
            return {
              ...prev,
              settings: {
                ...prev.settings,
                ...(needsIncoming ? { allow_incoming: true } : {}),
                ...(needsRelayIncoming && prev.settings.relay !== undefined
                  ? { relay: { ...prev.settings.relay, allow_incoming: true } }
                  : {}),
              },
            }
          })
        }
      }

      if (brainPeerRecord !== undefined) {
        if (!brainPeerRecord.allow_remote_exec) {
          // Least-privilege default: narrow `allowed_share_ids` to ONLY the chosen share.
          const nextIds = [shareId]
          await local('/' + remoteBrainPeerId, 'PATCH', {
            allow_remote_exec: true,
            allowed_share_ids: nextIds,
          })
          if (alive.current) {
            setLocalInv(prev => {
              if (prev === undefined) return prev
              const curPeer = prev.settings.peers[remoteBrainPeerId]
              if (curPeer === undefined) return prev
              return {
                ...prev,
                settings: {
                  ...prev.settings,
                  peers: {
                    ...prev.settings.peers,
                    [remoteBrainPeerId]: {
                      ...curPeer,
                      allow_remote_exec: true,
                      allowed_share_ids: nextIds,
                    },
                  },
                },
              }
            })
          }
        } else if (
          Array.isArray(brainPeerRecord.allowed_share_ids)
          && !brainPeerRecord.allowed_share_ids.includes(shareId)
        ) {
          const nextIds = [...brainPeerRecord.allowed_share_ids, shareId]
          await local('/' + remoteBrainPeerId, 'PATCH', {
            allowed_share_ids: nextIds,
          })
          if (alive.current) {
            setLocalInv(prev => {
              if (prev === undefined) return prev
              const curPeer = prev.settings.peers[remoteBrainPeerId]
              if (curPeer === undefined) return prev
              return {
                ...prev,
                settings: {
                  ...prev.settings,
                  peers: {
                    ...prev.settings.peers,
                    [remoteBrainPeerId]: {
                      ...curPeer,
                      allowed_share_ids: nextIds,
                    },
                  },
                },
              }
            })
          }
        }
      }

      const mountBody = {
        peer_id: localInv.settings.self_id,
        share_id: shareId,
        ...(alias.trim() ? { alias: alias.trim() } : {}),
      }

      // When inbound / relay incoming was just enabled on this host, allow up to
      // 2 backoff retries (650ms + 1200ms) for public relay re-registration.
      const backoffDelaysMs = openedInboundNow ? [650, 1200] : []
      let response: Awaited<ReturnType<typeof api.addSessionMount>> | undefined
      for (let attempt = 0; attempt <= backoffDelaysMs.length; attempt += 1) {
        try {
          const res = await api.addSessionMount(sessionId, mountBody, projectKey)
          if (res.code === 502 && attempt < backoffDelaysMs.length) {
            await new Promise(resolve => setTimeout(resolve, backoffDelaysMs[attempt]))
            continue
          }
          response = res
          break
        } catch (cause) {
          if (attempt < backoffDelaysMs.length && isTransientUnreachableError(cause)) {
            await new Promise(resolve => setTimeout(resolve, backoffDelaysMs[attempt]))
            continue
          }
          throw cause
        }
      }
      if (response === undefined || response.code !== 200) {
        setError(response?.message || `挂载失败（code ${response?.code ?? 502}）`)
        return
      }
      if (tempCreatedShareIds.current.has(shareId)) {
        rememberTempMountShare(remoteBrainPeerId, sessionId, response.data.mount.mount_id, shareId)
        tempCreatedShareIds.current.delete(shareId)
      }
      void peerUi?.refreshInventory()
      if (!alive.current) return
      onMounted(response.data.mounts, response.data.mount)
    } catch (cause) {
      if (!alive.current) return
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (alive.current) setBusy(false)
    }
  }

  const submitLocalMode = async (): Promise<void> => {
    if (effectivePeerId === '' || selectedRemoteShareId === '' || busy) return
    setBusy(true)
    setError(undefined)
    try {
      const response = await api.addSessionMount(
        sessionId,
        {
          peer_id: effectivePeerId,
          share_id: selectedRemoteShareId,
          ...(alias.trim() ? { alias: alias.trim() } : {}),
        },
        projectKey,
      )
      if (response.code !== 200) {
        setError(response.message || `挂载失败（code ${response.code}）`)
        return
      }
      if (!alive.current) return
      onMounted(response.data.mounts, response.data.mount)
    } catch (cause) {
      if (!alive.current) return
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (alive.current) setBusy(false)
    }
  }

  const canSubmit = isModeA
    ? (!busy && !localLoading && localInv !== undefined && (addingNew ? newPath.trim() !== '' : selectedLocalShareId !== ''))
    : (!busy && !peerWsLoading && effectivePeerId !== '' && selectedRemoteShareId !== '')

  return (
    <Modal
      open
      title={isModeA ? '挂载本机目录到当前远端会话' : '挂载远端共享目录'}
      closeLabel="关闭挂载目录"
      className={css.dialogSize}
      description={
        isModeA
          ? '把当前电脑上的目录挂进正在聊天的远端会话，模型可同时读写远端主目录与本机目录；随时可卸载收回。'
          : '从已配对设备中选择已授权的共享目录挂入当前会话，模型可通过 MountRead / MountExec / MountTransfer 访问。'
      }
      onClose={onClose}
      footer={(
        <>
          <Button size="sm" variant="ghost" disabled={busy} onClick={onClose}>取消</Button>
          <Button
            size="sm"
            variant="primary"
            type="submit"
            form="mink-mount-workspace"
            disabled={!canSubmit}
          >
            {busy
              ? '正在挂载…'
              : isModeA && autoGrantSteps.length > 0
                ? '确认授权并挂载'
                : '挂载目录'}
          </Button>
        </>
      )}
    >
      <form
        id="mink-mount-workspace"
        className={css.form}
        onSubmit={(event) => {
          event.preventDefault()
          if (isModeA) void submitModeA()
          else void submitLocalMode()
        }}
      >
        {isModeA
          ? (
            <>
              {localShares.length > 0 && (
                <div className={css.field}>
                  <div className={css.rowHeader}>
                    <span className={css.label}>本机已共享目录</span>
                    <button
                      type="button"
                      className={css.linkBtn}
                      onClick={() => { setAddingNew(v => !v) }}
                    >
                      {addingNew ? '选择已有目录' : '+ 添加新目录'}
                    </button>
                  </div>
                  {!addingNew && (
                    <div className={css.workspaceList} role="radiogroup" aria-label="本机共享目录">
                      {localShares.map((ws) => {
                        const active = ws.id === selectedLocalShareId
                        return (
                          <button
                            key={ws.id}
                            type="button"
                            role="radio"
                            aria-checked={active}
                            className={`${css.workspaceCard} ${active ? css.workspaceCardActive : ''}`}
                            onClick={() => { setSelectedLocalShareId(ws.id) }}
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
              )}

              {addingNew && (
                <div className={css.newBox}>
                  <label className={css.field}>
                    <span className={css.label}>本机目录绝对路径</span>
                    <input
                      className={css.input}
                      aria-label="本机目录绝对路径"
                      placeholder="/Users/name/project"
                      value={newPath}
                      autoComplete="off"
                      spellCheck={false}
                      data-modal-autofocus
                      onChange={(e) => { setNewPath(e.target.value) }}
                    />
                  </label>
                  <label className={css.field}>
                    <span className={css.label}>目录名称（可选）</span>
                    <input
                      className={css.input}
                      aria-label="目录名称"
                      placeholder="默认取目录名"
                      maxLength={48}
                      value={newLabel}
                      onChange={(e) => { setNewLabel(e.target.value) }}
                    />
                  </label>
                  <div className={css.checkRow}>
                    <label className={css.checkLabel}>
                      <input
                        type="checkbox"
                        checked={newReadOnly}
                        onChange={(e) => {
                          setNewReadOnly(e.target.checked)
                          if (e.target.checked) setNewAllowShell(false)
                        }}
                      />
                      只读模式
                    </label>
                    <label className={css.checkLabel}>
                      <input
                        type="checkbox"
                        disabled={newReadOnly}
                        checked={!newReadOnly && newAllowShell}
                        onChange={(e) => { setNewAllowShell(e.target.checked) }}
                      />
                      允许执行命令
                    </label>
                    <label className={css.checkLabel}>
                      <input
                        type="checkbox"
                        checked={temporaryShare}
                        onChange={(e) => { setTemporaryShare(e.target.checked) }}
                      />
                      仅本次临时共享
                    </label>
                  </div>
                </div>
              )}

              <label className={css.field}>
                <span className={css.label}>挂载别名（可选，默认自动生成，禁止使用 local）</span>
                <input
                  className={css.input}
                  aria-label="挂载别名"
                  placeholder="例如 mac-mink"
                  maxLength={48}
                  value={alias}
                  onChange={(e) => { setAlias(e.target.value) }}
                />
              </label>

              {autoGrantSteps.length > 0 && (
                <div className={css.grantNotice}>
                  <strong>确认后将自动执行以下最小权限操作：</strong>
                  <ul>
                    {autoGrantSteps.map((step, i) => <li key={i}>{step}</li>)}
                  </ul>
                </div>
              )}
            </>
          )
          : (
            <>
              {pairedPeers.length === 0
                ? <p className={css.hint}>暂无已配对设备。请先在左下角「设备互控」中完成配对。</p>
                : (
                  <>
                    <label className={css.field}>
                      <span className={css.label}>远端设备</span>
                      <select
                        className={css.input}
                        aria-label="远端设备"
                        value={effectivePeerId}
                        onChange={(e) => { setSelectedPeerId(e.target.value) }}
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
                          className={css.linkBtn}
                          disabled={peerWsLoading}
                          onClick={() => { setReloadNonce(n => n + 1) }}
                        >
                          {peerWsLoading ? '加载中…' : '刷新'}
                        </button>
                      </div>
                      {peerWsError !== undefined && (
                        <p className={css.error} role="alert">{peerWsError}</p>
                      )}
                      {!peerWsLoading && peerWsError === undefined && peerWorkspaces.length === 0 && (
                        <p className={css.hint}>
                          对方尚未向本机开放共享目录。请在对方设备的「设备互控」中添加共享目录并勾选「允许借用本机共享目录执行工具」。
                        </p>
                      )}
                      {peerWorkspaces.length > 0 && (
                        <div className={css.workspaceList} role="radiogroup" aria-label="授权共享目录">
                          {peerWorkspaces.map((ws) => {
                            const active = ws.id === selectedRemoteShareId
                            return (
                              <button
                                key={ws.id}
                                type="button"
                                role="radio"
                                aria-checked={active}
                                className={`${css.workspaceCard} ${active ? css.workspaceCardActive : ''}`}
                                onClick={() => { setSelectedRemoteShareId(ws.id) }}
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
                    <label className={css.field}>
                      <span className={css.label}>挂载别名（可选，默认自动生成，禁止使用 local）</span>
                      <input
                        className={css.input}
                        aria-label="挂载别名"
                        placeholder="例如 mac-mink"
                        maxLength={48}
                        value={alias}
                        onChange={(e) => { setAlias(e.target.value) }}
                      />
                    </label>
                  </>
                )}
            </>
          )}

        {error !== undefined && <p className={css.error} role="alert">{error}</p>}
      </form>
    </Modal>
  )
}
