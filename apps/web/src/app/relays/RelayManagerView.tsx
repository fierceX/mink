/**
 * Dedicated full-column Relay Management page (`?view=relays`).
 *
 * Supports managing multi-relay groups on the local server as well as on any
 * authorized remote peer, with Auto / Preferred selection modes, live RTT
 * status, dual-end anti-lockout two-phase commit confirmation, and URL-based
 * incremental Upsert push sync across devices.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import clsx from 'clsx'
import { useBackHandler } from '../../data/backStack.ts'
import { Modal, SegmentedControl } from '../../ui/primitives/index.ts'
import { usePeerUi } from '../peerUi.tsx'
import {
  createRelayEndpoint,
  deleteRelayEndpoint,
  fetchRelayState,
  patchRelayPolicy,
  syncRelaysToPeers,
  testAllRelays,
  testSingleRelay,
  type RelayEndpointView,
  type RelayManagementState,
  type RelayNodeStatusView,
  type RelaySelectionMode,
  type RelaySyncPeerResult,
  type RelayTestItemResult,
  type RoutePolicy,
  updateRelayEndpoint,
} from './relayApi.ts'
import css from './RelayManagerView.module.css'

const MODE_OPTIONS: readonly { value: RelaySelectionMode; label: string }[] = [
  { value: 'auto', label: '自动择优' },
  { value: 'preferred', label: '指定优先' },
]

interface EditorDraft {
  id: string | null
  name: string
  url: string
  enabled: boolean
  token: string
  clearToken: boolean
  hasExistingToken: boolean
  spkiPin: string
  setPreferred: boolean
}

function emptyDraft(canEnable: boolean): EditorDraft {
  return {
    id: null,
    name: '',
    url: '',
    enabled: canEnable,
    token: '',
    clearToken: false,
    hasExistingToken: false,
    spkiPin: '',
    setPreferred: false,
  }
}

export function RelayManagerView({
  onClose,
  onOpenSidebar,
}: {
  onClose: () => void
  onOpenSidebar?: (() => void) | undefined
}) {
  const ui = usePeerUi()
  const scopePeer = ui?.relayViewTargetPeer ?? null
  const setScopePeer = ui?.setRelayViewTargetPeer

  const [state, setState] = useState<RelayManagementState | null>(null)
  const [loading, setLoading] = useState(true)
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState<{ tone: 'info' | 'warn' | 'error'; text: string } | null>(null)
  const [editor, setEditor] = useState<EditorDraft | null>(null)
  const [editorTesting, setEditorTesting] = useState(false)
  const [editorMessage, setEditorMessage] = useState('')
  const [testingId, setTestingId] = useState<string | null>(null)
  const [testingAll, setTestingAll] = useState(false)
  const [probeResults, setProbeResults] = useState<Record<string, RelayTestItemResult>>({})
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null)

  // Multi-device incremental sync selection (local scope only).
  const [syncRelayIds, setSyncRelayIds] = useState<string[]>([])
  const seenSyncEndpointIds = useRef<Set<string>>(new Set())
  const [syncPeerIds, setSyncPeerIds] = useState<string[]>([])
  const [syncing, setSyncing] = useState(false)
  const [syncResults, setSyncResults] = useState<RelaySyncPeerResult[]>([])

  // Hardware back stack: close editor modal first, otherwise leave Relay Manager.
  useBackHandler(() => {
    if (editor !== null) {
      setEditor(null)
      return true
    }
    onClose()
    return true
  })

  const refresh = useCallback(async (silent = false) => {
    if (!silent) setLoading(true)
    try {
      const next = await fetchRelayState(scopePeer)
      setState(next)
      if (!silent) setNotice(null)
    } catch (error) {
      if (!silent) {
        setState(null)
        setNotice({
          tone: 'error',
          text: error instanceof Error ? error.message : '无法加载中继配置',
        })
      }
    } finally {
      if (!silent) setLoading(false)
    }
  }, [scopePeer])

  useEffect(() => {
    setConfirmDeleteId(null)
    setProbeResults({})
    setSyncResults([])
    setEditor(null)
    void refresh(false)
  }, [refresh])

  // Periodic live status & RTT poll while visible and idle, plus immediate refresh on resume.
  useEffect(() => {
    const onVisible = () => {
      if (document.visibilityState === 'visible' && editor === null && !busy) {
        void refresh(true)
      }
    }
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'hidden' || editor !== null || busy) return
      void refresh(true)
    }, 4000)
    document.addEventListener('visibilitychange', onVisible)
    return () => {
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisible)
    }
  }, [refresh, editor, busy])

  const peersMap = ui?.inventory?.settings.peers ?? {}
  const peerList = useMemo(
    () => Object.entries(peersMap).map(([id, p]) => ({ id, alias: p.alias, near: Boolean(ui?.inventory?.near[id]) })),
    [peersMap, ui?.inventory?.near],
  )
  const scopeLabel = scopePeer === null ? '本机' : (peersMap[scopePeer]?.alias ?? scopePeer.slice(0, 8))

  const endpoints = useMemo(() => state?.relay.endpoints ?? [], [state?.relay.endpoints])
  const maxStored = state?.max_stored ?? state?.relay.max_stored ?? 16
  const maxEnabled = state?.max_enabled ?? state?.relay.max_enabled ?? 4
  const enabledCount = endpoints.filter(e => e.enabled).length
  const statusById = useMemo(() => {
    const map = new Map<string, RelayNodeStatusView>()
    for (const st of state?.relay_statuses ?? []) {
      map.set(st.id, st)
    }
    return map
  }, [state?.relay_statuses])

  // Keep sync selection valid when endpoints change, and auto-check newly added
  // enabled endpoints while preserving explicit unchecks on already-seen endpoints.
  useEffect(() => {
    const seen = seenSyncEndpointIds.current
    const newlyAddedEnabled = endpoints
      .filter(e => e.enabled && !seen.has(e.id))
      .map(e => e.id)
    for (const e of endpoints) seen.add(e.id)
    setSyncRelayIds(prev => {
      const valid = prev.filter(id => endpoints.some(e => e.id === id))
      const merged = [...valid]
      for (const id of newlyAddedEnabled) {
        if (!merged.includes(id)) merged.push(id)
      }
      const next = merged.length > 0 ? merged : endpoints.filter(e => e.enabled).map(e => e.id)
      if (next.length === prev.length && next.every((id, i) => id === prev[i])) return prev
      return next
    })
  }, [endpoints])

  const runMutation = async (
    action: (onConfirming: (msg: string) => void) => Promise<RelayManagementState>,
    successText?: string,
  ) => {
    if (busy) return
    setBusy(true)
    setNotice(null)
    try {
      const next = await action((msg) => {
        setNotice({ tone: 'warn', text: msg })
      })
      setState(next)
      if (successText) {
        setNotice({ tone: 'info', text: successText })
      } else {
        setNotice(null)
      }
      void ui?.refreshInventory()
    } catch (error) {
      setNotice({
        tone: 'error',
        text: error instanceof Error ? error.message : '操作失败',
      })
      void refresh(true)
    } finally {
      setBusy(false)
    }
  }

  const handleSaveEditor = async () => {
    if (editor === null || busy) return
    const url = editor.url.trim()
    if (!url) {
      setEditorMessage('请输入中继服务地址（wss://）')
      return
    }
    setBusy(true)
    setEditorMessage('')
    try {
      let next: RelayManagementState
      if (editor.id === null) {
        next = await createRelayEndpoint(scopePeer, {
          name: editor.name.trim() || undefined,
          url,
          enabled: editor.enabled,
          token: editor.token.trim() || undefined,
          spki_pin_sha256: editor.spkiPin.trim() || undefined,
          set_preferred: editor.setPreferred,
        })
      } else {
        const body: Parameters<typeof updateRelayEndpoint>[2] = {
          name: editor.name.trim() || undefined,
          url,
          enabled: editor.enabled,
          spki_pin_sha256: editor.spkiPin.trim() ? editor.spkiPin.trim() : null,
        }
        if (editor.clearToken) body.token = ''
        else if (editor.token.trim()) body.token = editor.token.trim()
        next = await updateRelayEndpoint(scopePeer, editor.id, body, (msg) => {
          setNotice({ tone: 'warn', text: msg })
        })
      }
      setState(next)
      setEditor(null)
      setNotice({ tone: 'info', text: editor.id === null ? '已添加中继配置' : '已更新中继配置' })
      void ui?.refreshInventory()
    } catch (error) {
      setEditorMessage(error instanceof Error ? error.message : '保存失败')
    } finally {
      setBusy(false)
    }
  }

  const handleTestEditor = async () => {
    if (editor === null || editorTesting) return
    const url = editor.url.trim()
    if (!url) {
      setEditorMessage('请先填写中继地址')
      return
    }
    setEditorTesting(true)
    setEditorMessage('正在测试连接…')
    try {
      const res = await testSingleRelay(scopePeer, {
        ...(editor.id !== null ? { id: editor.id } : {}),
        url,
        ...(editor.clearToken ? { token: '' } : editor.token.trim() ? { token: editor.token.trim() } : {}),
        spki_pin_sha256: editor.spkiPin.trim() ? editor.spkiPin.trim() : null,
      })
      setEditorMessage(`连接正常（${res.latency_ms} ms）`)
    } catch (error) {
      setEditorMessage(error instanceof Error ? error.message : '连接测试失败')
    } finally {
      setEditorTesting(false)
    }
  }

  const handleTestOne = async (ep: RelayEndpointView) => {
    if (testingId !== null || testingAll) return
    setTestingId(ep.id)
    try {
      const res = await testSingleRelay(scopePeer, { id: ep.id })
      setProbeResults(prev => ({
        ...prev,
        [ep.id]: { id: ep.id, ok: true, latency_ms: res.latency_ms },
      }))
    } catch (error) {
      setProbeResults(prev => ({
        ...prev,
        [ep.id]: {
          id: ep.id,
          ok: false,
          error: error instanceof Error ? error.message : '测试失败',
        },
      }))
    } finally {
      setTestingId(null)
    }
  }

  const handleTestAll = async () => {
    if (testingAll || endpoints.length === 0) return
    setTestingAll(true)
    setNotice({ tone: 'info', text: '正在并发测速全部中继…' })
    try {
      const res = await testAllRelays(scopePeer)
      const nextMap: Record<string, RelayTestItemResult> = {}
      let okCount = 0
      for (const item of res.results) {
        nextMap[item.id] = item
        if (item.ok) okCount += 1
      }
      setProbeResults(nextMap)
      setNotice({
        tone: okCount === res.results.length ? 'info' : 'warn',
        text: `测速完成：${okCount}/${res.results.length} 组可用`,
      })
    } catch (error) {
      setNotice({
        tone: 'error',
        text: error instanceof Error ? error.message : '批量测速失败',
      })
    } finally {
      setTestingAll(false)
    }
  }

  const handleMove = (index: number, delta: -1 | 1) => {
    const nextIndex = index + delta
    if (nextIndex < 0 || nextIndex >= endpoints.length) return
    const order = endpoints.map(e => e.id)
    const [moved] = order.splice(index, 1)
    if (moved === undefined) return
    order.splice(nextIndex, 0, moved)
    void runMutation(
      (onConfirming) => patchRelayPolicy(scopePeer, { order }, onConfirming),
      '已更新回退优先级顺序',
    )
  }

  const handleSyncPush = async () => {
    if (syncing || syncRelayIds.length === 0 || syncPeerIds.length === 0) return
    setSyncing(true)
    setSyncResults([])
    setNotice({ tone: 'info', text: `正在推送 ${syncRelayIds.length} 组中继到 ${syncPeerIds.length} 台设备…` })
    try {
      const res = await syncRelaysToPeers(syncPeerIds, syncRelayIds, true)
      setSyncResults(res.results)
      const okItems = res.results.filter(r => r.ok)
      const failItems = res.results.filter(r => !r.ok)
      if (okItems.length === 0) {
        const firstErr = failItems[0]?.error ?? '同步失败'
        setNotice({
          tone: 'error',
          text: `推送失败：${firstErr}`,
        })
      } else {
        const totalAdded = okItems.reduce((sum, r) => sum + (r.added ?? 0), 0)
        const totalUpdated = okItems.reduce((sum, r) => sum + (r.updated ?? 0), 0)
        setNotice({
          tone: failItems.length === 0 ? 'info' : 'warn',
          text: `已推送 ${syncRelayIds.length} 组中继到 ${okItems.length}/${res.results.length} 台设备（新增 ${totalAdded}，更新 ${totalUpdated}）`,
        })
      }
    } catch (error) {
      setNotice({
        tone: 'error',
        text: error instanceof Error ? error.message : '推送同步失败',
      })
    } finally {
      setSyncing(false)
    }
  }

  const openEditModal = (ep: RelayEndpointView) => {
    setEditorMessage('')
    setEditor({
      id: ep.id,
      name: ep.name,
      url: ep.url,
      enabled: ep.enabled,
      token: '',
      clearToken: false,
      hasExistingToken: ep.has_token,
      spkiPin: ep.spki_pin_sha256 ?? '',
      setPreferred: state?.relay.preferred_id === ep.id,
    })
  }

  return (
    <div className={css.root} data-relay-manager="">
      <div className={css.inner}>
        <header className={css.header}>
          {onOpenSidebar !== undefined && (
            <button type="button" className={css.btn} onClick={onOpenSidebar} aria-label="打开侧栏">
              菜单
            </button>
          )}
          <button type="button" className={css.btn} onClick={onClose}>
            ← 返回工作台
          </button>
          <div className={css.titleGroup}>
            <h1 className={css.title}>中继管理</h1>
            <span className={css.subtitle}>
              目标：{scopeLabel} · 已保存 {endpoints.length}/{maxStored} · 已启用 {enabledCount}/{maxEnabled}
            </span>
          </div>
          <div className={css.headerActions}>
            <button
              type="button"
              className={css.btn}
              disabled={loading || busy}
              onClick={() => { void refresh(false) }}
            >
              刷新
            </button>
            <button
              type="button"
              className={css.btn}
              disabled={testingAll || endpoints.length === 0 || state === null}
              onClick={() => { void handleTestAll() }}
            >
              {testingAll ? '测速中…' : '全部测速'}
            </button>
            <button
              type="button"
              className={clsx(css.btn, css.btnPrimary)}
              disabled={busy || state === null || endpoints.length >= maxStored}
              onClick={() => {
                setEditorMessage('')
                setEditor(emptyDraft(enabledCount < maxEnabled))
              }}
            >
              + 添加中继
            </button>
          </div>
        </header>

        {peerList.length > 0 && setScopePeer !== undefined && (
          <nav className={css.scopeBar} aria-label="管理目标设备">
            <span className={css.scopeLabel}>管理设备</span>
            <button
              type="button"
              className={clsx(css.scopePill, scopePeer === null && css.scopePillActive)}
              aria-pressed={scopePeer === null}
              onClick={() => { setScopePeer(null) }}
            >
              本机
            </button>
            {peerList.map(peer => (
              <button
                key={peer.id}
                type="button"
                className={clsx(css.scopePill, scopePeer === peer.id && css.scopePillActive)}
                aria-pressed={scopePeer === peer.id}
                onClick={() => { setScopePeer(peer.id) }}
              >
                {peer.alias}
                {peer.near && <span className={css.badge}>局域网</span>}
              </button>
            ))}
          </nav>
        )}

        {notice !== null && (
          <div
            role="status"
            className={clsx(
              css.banner,
              notice.tone === 'error' && css.bannerError,
              notice.tone === 'warn' && css.bannerWarn,
            )}
          >
            {notice.text}
          </div>
        )}

        {loading && state === null ? (
          <div className={css.empty}>正在加载中继配置…</div>
        ) : state === null ? (
          <div className={css.empty}>
            <p>无法读取「{scopeLabel}」的中继配置，请确认目标设备在线且已授予本机控制权限。</p>
            <div className={css.headerActions} style={{ justifyContent: 'center', marginTop: 10 }}>
              <button type="button" className={css.btn} onClick={() => { void refresh(false) }}>
                重试
              </button>
              {scopePeer !== null && setScopePeer !== undefined && (
                <button type="button" className={clsx(css.btn, css.btnPrimary)} onClick={() => { setScopePeer(null) }}>
                  切回本机
                </button>
              )}
            </div>
          </div>
        ) : (
          <>
            <section className={css.card} aria-label="中继策略与模式">
              <div className={css.cardHeader}>
                <h2 className={css.cardTitle}>路由策略与模式</h2>
                {scopePeer !== null && (
                  <span className={css.metaText}>
                    远端修改已启用双端交集防自锁与 15 秒未确认自动回滚保护
                  </span>
                )}
              </div>

              <div className={css.policyGrid}>
                <label className={css.switchRow}>
                  <span>启用跨网中继</span>
                  <input
                    type="checkbox"
                    disabled={busy || (!state.relay.enabled && enabledCount === 0)}
                    checked={state.relay.enabled}
                    onChange={(e) => {
                      void runMutation(
                        (onConfirming) => patchRelayPolicy(scopePeer, { enabled: e.target.checked }, onConfirming),
                      )
                    }}
                  />
                </label>

                <label className={css.switchRow}>
                  <span>允许经中继被控</span>
                  <input
                    type="checkbox"
                    disabled={busy}
                    checked={state.relay.allow_incoming}
                    onChange={(e) => {
                      void runMutation(
                        (onConfirming) => patchRelayPolicy(scopePeer, { allow_incoming: e.target.checked }, onConfirming),
                      )
                    }}
                  />
                </label>

                <label className={css.switchRow}>
                  <span>通道策略</span>
                  <select
                    className={css.select}
                    aria-label="通道策略"
                    disabled={busy}
                    value={state.route_policy}
                    onChange={(e) => {
                      void runMutation(
                        (onConfirming) => patchRelayPolicy(
                          scopePeer,
                          { route_policy: e.target.value as RoutePolicy },
                          onConfirming,
                        ),
                      )
                    }}
                  >
                    <option value="auto">局域网优先，失败走中继</option>
                    <option value="lan_only">仅局域网直连</option>
                    <option value="relay_only">仅跨网中继</option>
                  </select>
                </label>
              </div>

              <div className={css.modeRow}>
                <div className={css.cardHeader}>
                  <span className={css.fieldLabel}>多中继选择模式</span>
                  <SegmentedControl
                    id="mink-relay-selection-mode"
                    label="多中继选择模式"
                    options={MODE_OPTIONS}
                    value={state.relay.mode ?? 'auto'}
                    onChange={(mode) => {
                      if (busy) return
                      void runMutation(
                        (onConfirming) => patchRelayPolicy(scopePeer, { mode }, onConfirming),
                        mode === 'auto' ? '已切换为自动择优模式' : '已切换为指定优先模式',
                      )
                    }}
                  />
                </div>
                <span className={css.metaText}>
                  {state.relay.mode === 'preferred'
                    ? '指定优先：优先使用标星中继，不可达或对端不在线时按下方列表顺序自动回退。'
                    : '自动择优：按健康状态与实时 RTT 自动选择最快中继；活跃连接保持稳定不抖动，断线自动故障转移。'}
                </span>
                {!state.allow_incoming && state.relay.allow_incoming && (
                  <span className={css.metaText}>
                    提示：当前全局「允许本机被控」未开启，需在设备互控设置中开启后才能接受远端控制。
                  </span>
                )}
              </div>
            </section>

            <section className={css.card} aria-label="中继节点列表">
              <div className={css.cardHeader}>
                <h2 className={css.cardTitle}>已配置中继（{endpoints.length}/{maxStored}）</h2>
                <span className={css.metaText}>同时启用上限 {maxEnabled} 组 · 顺序即故障回退优先级</span>
              </div>

              {endpoints.length === 0 ? (
                <div className={css.empty}>
                  尚未添加自建中继。点击右上角「+ 添加中继」配置 `wss://` 地址（端到端继续由设备 Ed25519 公钥双向加密）。
                </div>
              ) : (
                <div className={css.relayList}>
                  {endpoints.map((ep, idx) => {
                    const st = statusById.get(ep.id)
                    const probe = probeResults[ep.id]
                    const isPreferred = state.relay.preferred_id === ep.id
                    const isConnected = Boolean(st?.connected)
                    const isConnecting = ep.enabled && state.relay.enabled && !isConnected && !st?.detail?.includes('未连接')
                    const isError = ep.enabled && state.relay.enabled && !isConnected && Boolean(st?.detail?.includes('未连接'))
                    const rtt = probe?.ok ? probe.latency_ms : st?.rtt_ms

                    return (
                      <article
                        key={ep.id}
                        className={clsx(css.relayItem, isPreferred && css.relayItemPreferred)}
                        data-relay-id={ep.id}
                      >
                        <div className={css.relayTop}>
                          <div className={css.relayInfo}>
                            <div className={css.relayNameRow}>
                              <i
                                className={clsx(
                                  css.dot,
                                  isConnected
                                    ? css.dotConnected
                                    : isError
                                      ? css.dotError
                                      : isConnecting
                                        ? css.dotConnecting
                                        : undefined,
                                )}
                                aria-hidden="true"
                              />
                              <span className={css.relayName}>{ep.name}</span>
                              <span className={css.badge}>#{idx + 1}</span>
                              {isPreferred && <span className={clsx(css.badge, css.badgePrimary)}>优先</span>}
                              {isConnected && <span className={clsx(css.badge, css.badgeOk)}>已连接</span>}
                              {!ep.enabled && <span className={css.badge}>已停用</span>}
                              {rtt != null && <span className={css.badge}>{rtt} ms</span>}
                              {st && st.active_bridges > 0 && (
                                <span className={css.badge}>{st.active_bridges} 隧道</span>
                              )}
                              {ep.has_token && <span className={css.badge}>已配令牌</span>}
                              {ep.spki_pin_sha256 && <span className={css.badge}>SPKI 钉扎</span>}
                            </div>
                            <div className={css.relayUrl}>{ep.url}</div>
                            {probe && !probe.ok && (
                              <div className={clsx(css.relayDetail, css.relayDetailError)}>
                                测速失败：{probe.error}
                              </div>
                            )}
                            {st?.detail && !isConnected && (
                              <div className={clsx(css.relayDetail, isError && css.relayDetailError)}>
                                {st.detail}
                              </div>
                            )}
                          </div>

                          <div className={css.relayActions}>
                            <button
                              type="button"
                              className={clsx(css.btn, isPreferred && css.btnPrimary)}
                              disabled={busy || !ep.enabled}
                              onClick={() => {
                                void runMutation(
                                  (onConfirming) => patchRelayPolicy(
                                    scopePeer,
                                    { mode: 'preferred', preferred_id: ep.id },
                                    onConfirming,
                                  ),
                                  `已将「${ep.name}」设为优先中继`,
                                )
                              }}
                            >
                              {isPreferred ? '★ 优先' : '设为优先'}
                            </button>
                            <button
                              type="button"
                              className={css.btn}
                              disabled={busy || (!ep.enabled && enabledCount >= maxEnabled)}
                              title={!ep.enabled && enabledCount >= maxEnabled ? `最多同时启用 ${maxEnabled} 组中继` : undefined}
                              onClick={() => {
                                void runMutation(
                                  (onConfirming) => updateRelayEndpoint(
                                    scopePeer,
                                    ep.id,
                                    { enabled: !ep.enabled },
                                    onConfirming,
                                  ),
                                  ep.enabled ? `已停用「${ep.name}」` : `已启用「${ep.name}」`,
                                )
                              }}
                            >
                              {ep.enabled ? '停用' : '启用'}
                            </button>
                            <button
                              type="button"
                              className={css.btn}
                              disabled={busy || idx === 0}
                              aria-label={`上移 ${ep.name}`}
                              onClick={() => { handleMove(idx, -1) }}
                            >
                              ↑
                            </button>
                            <button
                              type="button"
                              className={css.btn}
                              disabled={busy || idx === endpoints.length - 1}
                              aria-label={`下移 ${ep.name}`}
                              onClick={() => { handleMove(idx, 1) }}
                            >
                              ↓
                            </button>
                            <button
                              type="button"
                              className={css.btn}
                              disabled={testingId === ep.id || testingAll}
                              onClick={() => { void handleTestOne(ep) }}
                            >
                              {testingId === ep.id ? '测速中…' : '测速'}
                            </button>
                            <button
                              type="button"
                              className={css.btn}
                              disabled={busy}
                              onClick={() => { openEditModal(ep) }}
                            >
                              编辑
                            </button>
                            {confirmDeleteId === ep.id ? (
                              <>
                                <button
                                  type="button"
                                  className={clsx(css.btn, css.btnDanger)}
                                  disabled={busy}
                                  onClick={() => {
                                    setConfirmDeleteId(null)
                                    void runMutation(
                                      (onConfirming) => deleteRelayEndpoint(scopePeer, ep.id, onConfirming),
                                      `已删除「${ep.name}」`,
                                    )
                                  }}
                                >
                                  确认删除
                                </button>
                                <button
                                  type="button"
                                  className={css.btnGhost}
                                  onClick={() => { setConfirmDeleteId(null) }}
                                >
                                  取消
                                </button>
                              </>
                            ) : (
                              <button
                                type="button"
                                className={clsx(css.btn, css.btnDanger)}
                                disabled={busy}
                                onClick={() => { setConfirmDeleteId(ep.id) }}
                              >
                                删除
                              </button>
                            )}
                          </div>
                        </div>
                      </article>
                    )
                  })}
                </div>
              )}
            </section>

            {scopePeer === null && endpoints.length > 0 && peerList.length > 0 && (
              <section className={css.card} aria-label="多设备增量同步">
                <div className={css.cardHeader}>
                  <h2 className={css.cardTitle}>推送中继到已授权设备（增量合并）</h2>
                  <button
                    type="button"
                    className={clsx(css.btn, css.btnPrimary)}
                    disabled={syncing || syncRelayIds.length === 0 || syncPeerIds.length === 0}
                    onClick={() => { void handleSyncPush() }}
                  >
                    {syncing ? '同步中…' : `推送 ${syncRelayIds.length} 组中继到 ${syncPeerIds.length} 台设备`}
                  </button>
                </div>
                <span className={css.metaText}>
                  按规范化 URL 做增量合并（Upsert），不会删除远端设备原有的专属中继；令牌仅由本机服务端经端到端加密通道直传，永不在界面回显。
                </span>
                <div className={css.syncGrid}>
                  <div className={css.checkList}>
                    <span className={css.fieldLabel}>选择要推送的中继</span>
                    {endpoints.map(ep => (
                      <label key={ep.id} className={css.checkItem}>
                        <input
                          type="checkbox"
                          checked={syncRelayIds.includes(ep.id)}
                          onChange={(e) => {
                            setSyncRelayIds(prev => (
                              e.target.checked
                                ? [...prev, ep.id]
                                : prev.filter(id => id !== ep.id)
                            ))
                          }}
                        />
                        <span>{ep.name}</span>
                      </label>
                    ))}
                  </div>
                  <div className={css.checkList}>
                    <span className={css.fieldLabel}>选择目标设备</span>
                    {peerList.map(peer => (
                      <label key={peer.id} className={css.checkItem}>
                        <input
                          type="checkbox"
                          checked={syncPeerIds.includes(peer.id)}
                          onChange={(e) => {
                            setSyncPeerIds(prev => (
                              e.target.checked
                                ? [...prev, peer.id]
                                : prev.filter(id => id !== peer.id)
                            ))
                          }}
                        />
                        <span>{peer.alias}</span>
                      </label>
                    ))}
                  </div>
                </div>
                {syncResults.length > 0 && (
                  <div className={css.syncResults} role="status">
                    {syncResults.map(r => (
                      <div key={r.peer_id}>
                        {peersMap[r.peer_id]?.alias ?? r.peer_id.slice(0, 8)}：
                        {r.ok
                          ? (
                            <>
                              {`同步成功（新增 ${r.added ?? 0}，更新 ${r.updated ?? 0}）`}
                              {setScopePeer !== undefined && (
                                <>
                                  {' '}
                                  <button
                                    type="button"
                                    className={css.btnGhost}
                                    onClick={() => { setScopePeer(r.peer_id) }}
                                  >
                                    查看该设备中继
                                  </button>
                                </>
                              )}
                            </>
                          )
                          : `失败（${r.error ?? '未知错误'}）`}
                      </div>
                    ))}
                  </div>
                )}
              </section>
            )}
          </>
        )}
      </div>

      {editor !== null && (
        <Modal
          open
          title={editor.id === null ? '添加中继' : '编辑中继'}
          closeLabel="关闭中继表单"
          onClose={() => { setEditor(null) }}
        >
          <form
            className={css.form}
            onSubmit={(e) => {
              e.preventDefault()
              void handleSaveEditor()
            }}
          >
            {editorMessage !== '' && (
              <div className={css.banner} role="status">{editorMessage}</div>
            )}
            <label className={css.field}>
              <span className={css.fieldLabel}>名称（可选，默认取域名）</span>
              <input
                className={css.input}
                placeholder="例如：上海主节点"
                maxLength={48}
                value={editor.name}
                onChange={(e) => { setEditor({ ...editor, name: e.target.value }) }}
              />
            </label>
            <label className={css.field}>
              <span className={css.fieldLabel}>中继服务地址</span>
              <input
                className={css.input}
                placeholder="wss://relay.example.com"
                required
                value={editor.url}
                onChange={(e) => { setEditor({ ...editor, url: e.target.value }) }}
              />
            </label>
            <label className={css.field}>
              <span className={css.fieldLabel}>接入令牌（Bearer Token，只写不回显）</span>
              <input
                className={css.input}
                type="password"
                autoComplete="new-password"
                placeholder={
                  editor.clearToken
                    ? '保存时将清空令牌'
                    : editor.hasExistingToken
                      ? '已配置（留空保持不变）'
                      : '可选，输入 Bearer 令牌'
                }
                disabled={editor.clearToken}
                value={editor.token}
                onChange={(e) => { setEditor({ ...editor, token: e.target.value }) }}
              />
            </label>
            {editor.hasExistingToken && (
              <label className={css.checkItem}>
                <input
                  type="checkbox"
                  checked={editor.clearToken}
                  onChange={(e) => {
                    setEditor({ ...editor, clearToken: e.target.checked, token: '' })
                  }}
                />
                <span>保存时清空已有令牌</span>
              </label>
            )}
            <label className={css.field}>
              <span className={css.fieldLabel}>证书 SPKI 指纹（可选，自签证书用）</span>
              <input
                className={css.input}
                placeholder="64 位 SHA-256 hex（留空使用系统根证书）"
                value={editor.spkiPin}
                onChange={(e) => { setEditor({ ...editor, spkiPin: e.target.value }) }}
              />
            </label>
            <label className={css.checkItem}>
              <input
                type="checkbox"
                checked={editor.enabled}
                onChange={(e) => { setEditor({ ...editor, enabled: e.target.checked }) }}
              />
              <span>立即启用此中继</span>
            </label>
            {editor.id === null && (
              <label className={css.checkItem}>
                <input
                  type="checkbox"
                  checked={editor.setPreferred}
                  onChange={(e) => { setEditor({ ...editor, setPreferred: e.target.checked }) }}
                />
                <span>添加后设为优先中继</span>
              </label>
            )}
            <div className={css.formFooter}>
              <button
                type="button"
                className={css.btn}
                disabled={editorTesting || !editor.url.trim()}
                onClick={() => { void handleTestEditor() }}
              >
                {editorTesting ? '测试中…' : '测试连接'}
              </button>
              <div className={css.headerActions}>
                <button type="button" className={css.btn} onClick={() => { setEditor(null) }}>
                  取消
                </button>
                <button type="submit" className={clsx(css.btn, css.btnPrimary)} disabled={busy}>
                  保存
                </button>
              </div>
            </div>
          </form>
        </Modal>
      )}
    </div>
  )
}
