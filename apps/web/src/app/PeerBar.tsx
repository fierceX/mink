import { useEffect, useMemo, useRef, useState } from 'react'
import { useBackHandler } from '../data/backStack.ts'
import { nativeCanScanQrCode, nativeScanQrCode } from '../data/native.ts'
import { target } from '../data/target.ts'
import { encodeQrMatrix, qrSvgPath } from '../util/qrcode.ts'
import {
  local,
  usePeerUi,
  type PeerInventory,
  type PeerUiValue,
} from './peerUi.tsx'
import './peer.css'

function formatFingerprint(id: string): string {
  const upper = id.toUpperCase()
  const chunks: string[] = []
  for (let i = 0; i < upper.length; i += 4) {
    chunks.push(upper.slice(i, i + 4))
  }
  return chunks.join(' ')
}

export function PeerBar() {
  const ui = usePeerUi()
  if (ui === null) return null
  return <PeerBarDialog ui={ui} />
}

function PeerBarDialog({ ui }: { ui: PeerUiValue }) {
  const { inventory, dialogOpen, closeDialog } = ui
  const [invite, setInvite] = useState('')
  const [code, setCode] = useState('')
  const [addr, setAddr] = useState('')
  const [message, setMessage] = useState('')
  const [joining, setJoining] = useState(false)

  const [requesting, setRequesting] = useState('')
  const [busy, setBusy] = useState(false)
  const [editingPeerId, setEditingPeerId] = useState('')
  const [editingAlias, setEditingAlias] = useState('')
  const [grantControl, setGrantControl] = useState(false)
  const [newWsPath, setNewWsPath] = useState('')
  const [newWsLabel, setNewWsLabel] = useState('')
  const [newWsReadOnly, setNewWsReadOnly] = useState(false)
  const [newWsAllowShell, setNewWsAllowShell] = useState(true)
  const pairingRef = useRef(false)
  const scanAbortRef = useRef<AbortController | null>(null)
  const panel = useRef<HTMLDialogElement>(null)
  useEffect(() => () => {
    scanAbortRef.current?.abort()
    scanAbortRef.current = null
  }, [])
  function close() {
    scanAbortRef.current?.abort()
    scanAbortRef.current = null
    ui.invalidateActions()
    setMessage('')
    setAddr('')
    setJoining(false)
    setEditingPeerId('')
    setEditingAlias('')
    setGrantControl(false)
    setNewWsPath('')
    setNewWsLabel('')
    setNewWsReadOnly(false)
    setNewWsAllowShell(true)
    const shouldCancel = Boolean(invite) || pairingRef.current || inventory?.pending?.role === 'joiner'
    pairingRef.current = false
    if (shouldCancel) void local('/invite', 'DELETE').catch(() => {})
    setInvite('')
    setCode('')
    closeDialog()
    panel.current?.close()
  }
  useBackHandler(
    dialogOpen
      ? () => {
          close()
          return true
        }
      : undefined,
  )
  const hasInventory = inventory !== undefined
  useEffect(() => {
    const el = panel.current
    if (el === null) return
    if (dialogOpen && !el.open) {
      if (typeof el.showModal === 'function') el.showModal()
      else el.setAttribute('open', '')
    } else if (!dialogOpen && el.open) {
      el.close()
    }
  }, [dialogOpen, hasInventory])
  useEffect(() => {
    if (!invite) return
    const timer = window.setTimeout(() => {
      setInvite('')
      setMessage('邀请已到期')
    }, 120000)
    return () => window.clearTimeout(timer)
  }, [invite])
  const pendingId = inventory?.pending?.id
  useEffect(() => {
    setGrantControl(false)
  }, [pendingId])
  const inviteQr = useMemo(() => {
    if (!invite) return null
    try {
      return encodeQrMatrix(invite)
    } catch {
      return null
    }
  }, [invite])
  async function act(path: string, method: string, data?: unknown) {
    if (busy) return
    const rev = ui.beginAction()
    if (path === '/pair') pairingRef.current = true
    setBusy(true)
    setMessage(path === '/pair' ? '正在核验主机指纹，请在邀请端确认…' : '')
    try {
      const result = await local<{ code: string } | null>(path, method, data)
      if (!ui.isCurrentAction(rev)) {
        if (path === '/invite') await local('/invite', 'DELETE')
        return
      }
      if (path === '/invite' && result) setInvite(result.code)
      else if (path === '/pair') {
        setCode('')
        setJoining(false)
        setAddr('')
        setMessage('已配对。若未在邀请端一步授权，请在被控端开启被控并授权本机。')
      } else {
        setInvite('')
        if (method === 'PATCH' && editingPeerId !== '' && path === '/' + editingPeerId) {
          setEditingPeerId('')
          setEditingAlias('')
        }
        if (path === '/local/workspaces' && method === 'POST') {
          setNewWsPath('')
          setNewWsLabel('')
          setNewWsReadOnly(false)
          setNewWsAllowShell(true)
        }
      }
      const updated = await local<PeerInventory>()
      ui.commitInventory(rev, updated)
    } catch (e) {
      if (ui.isCurrentAction(rev)) setMessage(e instanceof Error ? e.message : '操作失败')
    } finally {
      if (path === '/pair') pairingRef.current = false
      setBusy(false)
    }
  }
  async function submitRename(id: string) {
    const trimmed = editingAlias.trim()
    if (!trimmed) {
      setMessage('设备名称不能为空')
      return
    }
    await act('/' + id, 'PATCH', { alias: trimmed })
  }
  async function scanAndPair() {
    if (busy) return
    const rev = ui.beginAction()
    const ac = new AbortController()
    scanAbortRef.current?.abort()
    scanAbortRef.current = ac
    let scanned: string | null = null
    try {
      scanned = await nativeScanQrCode(ac.signal)
    } catch {
      if (ui.isCurrentAction(rev)) {
        setMessage('无法调起扫码，请重试或使用完整邀请串')
      }
      return
    } finally {
      if (scanAbortRef.current === ac) scanAbortRef.current = null
    }
    if (!ui.isCurrentAction(rev) || ac.signal.aborted) return
    if (scanned === null) return
    if (!scanned.startsWith('mink-pair-v2.') && !scanned.startsWith('mink-pair-v1.')) {
      setMessage('无效的配对二维码')
      return
    }
    setJoining(true)
    setCode(scanned)
    await act('/pair', 'POST', { code: scanned, addr: null })
  }
  async function requestNearby(id: string) {
    if (requesting) return
    setRequesting(id)
    setMessage('正在连接，请在两端核对数字…')
    try {
      await local('/' + id + '/request', 'POST', {})
      setMessage('已配对。请在被控端开启被控并授权此设备。')
    } catch (e) {
      setMessage(e instanceof Error ? e.message : '配对失败')
    } finally {
      setRequesting('')
    }
  }
  if (!inventory) return target.peer ? <a className="peer-fallback" href="/">返回本机工作台</a> : null
  const { settings: s, pending } = inventory
  const nearby = Object.entries(inventory.nearby ?? {}).filter(([id]) => !s.peers[id] && id !== s.self_id)
  const available = inventory.interfaces
  const canScanQr = nativeCanScanQrCode()
  const relayBackend = inventory.backends?.find((b) => b.kind === 'mink-relay')
  const relayEndpoints = s.relay?.endpoints ?? []
  const relayStatuses = inventory.relay_statuses ?? []
  const relayConnectedCount = relayStatuses.filter((r) => r.enabled && r.connected).length
  const relayEnabledCount = relayEndpoints.filter((r) => r.enabled).length
  const relayModeLabel = s.relay?.mode === 'preferred' ? '指定优先' : '自动择优'
  const relaySummaryText = !s.relay?.enabled
    ? relayEndpoints.length > 0
      ? `已配置 ${relayEndpoints.length} 组（未启用）`
      : '未配置自建中继'
    : relayConnectedCount > 0
      ? `已连接 ${relayConnectedCount}/${Math.max(relayEnabledCount, 1)} 组 · ${relayModeLabel}`
      : relayBackend?.connected
        ? `已连接 · ${relayModeLabel}`
        : `连接中（共 ${Math.max(relayEnabledCount, 1)} 组）· ${relayModeLabel}`
  const lanStatusText =
    s.route_policy === 'relay_only'
      ? '局域网直连：已暂停（当前仅跨网中继）'
      : available.length > 0
        ? `局域网直连：自动管理（${available.join('、')}）`
        : '局域网直连：等待接入内网（连入 Wi-Fi 或局域网后自动切换）'
  const config = (change: unknown) => {
    void act('/local', 'PATCH', change)
  }
  return (
    <dialog ref={panel} className="peer-dialog" onCancel={close} aria-label="设备互控">
        <div className="peer-title">
          <strong>设备互控</strong>
          <button onClick={close}>关闭</button>
        </div>
        {(message || ui.switchError) && <p role="status">{message || ui.switchError}</p>}
        <fieldset disabled={busy}>
          {target.peer && <a href="/">返回本机工作台</a>}
          <p className="peer-lan-status">{lanStatusText}</p>
          <label>
            启用设备互控
            <input
              type="checkbox"
              checked={s.enabled}
              onChange={(e) => config({ enabled: e.target.checked })}
            />
          </label>
          <section className="peer-relay">
            <strong>跨网中继（多组）</strong>
            <p>{relaySummaryText}</p>
            <div className="peer-actions">
              <button
                type="button"
                className="peer-primary"
                onClick={() => {
                  close()
                  ui.openRelayView(target.peer)
                }}
              >
                打开中继管理页…
              </button>
            </div>
          </section>
          {s.enabled && (
            <>
              <label>
                局域网发现
                <input
                  type="checkbox"
                  checked={s.discovery}
                  onChange={(e) => config({ discovery: e.target.checked })}
                />
              </label>
              <label>
                允许本机被控
                <input
                  type="checkbox"
                  checked={s.allow_incoming}
                  onChange={(e) => config({ allow_incoming: e.target.checked })}
                />
              </label>
              <p>被授权的设备可查看全部会话、执行本机命令。仅控制对方时无需开启被控。</p>
              <details>
                <summary>查看本机主机指纹</summary>
                <small>{formatFingerprint(s.self_id)}</small>
                <small>{s.self_id}</small>
              </details>
              {pending && (
                <section className="peer-confirm">
                  <strong>
                    {pending.role === 'joiner'
                      ? '请在对方设备确认配对'
                      : pending.digits
                        ? '核对两台设备上的数字与主机指纹'
                        : '请核对申请设备主机指纹'}
                  </strong>
                  {pending.digits && (
                    <output aria-label="配对数字">
                      {pending.digits.slice(0, 4)} {pending.digits.slice(4)}
                    </output>
                  )}
                  <small>
                    途径：{pending.route === 'relay' ? '跨网中继' : '局域网'}
                    {pending.addr ? ` · ${pending.addr.split(':')[0]}` : '（按主机指纹识别）'}
                  </small>
                  {pending.peer_name && <small>设备名称：{pending.peer_name}</small>}
                  <small>主机指纹：{pending.fingerprint ?? formatFingerprint(pending.peer)}</small>
                  <details>
                    <summary>完整指纹 ID</summary>
                    <small>{pending.peer}</small>
                  </details>
                  {pending.role === 'joiner' ? (
                    <p>数字一致后在邀请端点击确认，申请 120 秒有效。</p>
                  ) : (
                    <>
                      <p>仅在数字和主机指纹一致时确认。</p>
                      <label>
                        <input
                          type="checkbox"
                          checked={grantControl}
                          onChange={(e) => setGrantControl(e.target.checked)}
                        />
                        同时允许它控制本机
                      </label>
                      {grantControl && (!s.allow_incoming || (pending.route === 'relay' && !s.relay?.allow_incoming)) && (
                        <small>
                          确认后将同时开启
                          {!s.allow_incoming ? '「允许本机被控」' : ''}
                          {!s.allow_incoming && pending.route === 'relay' && !s.relay?.allow_incoming ? '与' : ''}
                          {pending.route === 'relay' && !s.relay?.allow_incoming ? '「允许经中继被控」' : ''}。
                        </small>
                      )}
                      {[true, false].map((approve) => (
                        <button
                          key={String(approve)}
                          className={approve ? 'peer-primary' : undefined}
                          onClick={() =>
                            void act('/pairing/decision', 'POST', {
                              id: pending.id,
                              approve,
                              ...(approve && grantControl ? { grant_control: true } : {}),
                            })
                          }
                        >
                          {approve ? '确认配对' : '拒绝'}
                        </button>
                      ))}
                    </>
                  )}
                </section>
              )}

              {!pending && !invite && (
                <>
                  <h3>附近设备</h3>
                  {s.discovery ? (
                    <>
                      <p>
                        本机 {s.self_id.slice(0, 8)}
                        {available.length ? ` · ${available[0]}` : ''}
                      </p>
                      {!nearby.length && <p>正在查找…请在另一台设备也开启局域网发现。</p>}
                      {nearby.map(([id, address]) => {
                        const peerName = inventory.nearby_names?.[id]
                        return (
                          <div className="peer-neighbor" key={id}>
                            <strong>
                              {peerName ? `${peerName}（${id.slice(0, 8)}）` : id.slice(0, 8)}
                              <small>{address.split(':')[0]}</small>
                            </strong>
                            <button
                              className="peer-primary"
                              disabled={!!requesting}
                              onClick={() => void requestNearby(id)}
                            >
                              {requesting === id ? '等待确认' : '申请配对'}
                            </button>
                          </div>
                        )
                      })}
                    </>
                  ) : (
                    <p>开启「局域网发现」可自动发现同 Wi-Fi 设备；跨网请使用下方完整邀请串。</p>
                  )}
                </>
              )}
              {Object.keys(s.peers).length > 0 && <h3>已配对设备</h3>}
              {Object.entries(s.peers).map(([id, p]) => (
                <section key={id}>
                  <strong>{p.alias}</strong> ·{' '}
                  {inventory.near[id]
                    ? `局域网可达 · ${inventory.near[id]}`
                    : p.addr
                      ? `${p.addr}（上次内网地址）`
                      : '跨网（主机指纹）'}
                  {editingPeerId === id && (
                    <form
                      className="peer-rename-row"
                      onSubmit={(e) => {
                        e.preventDefault()
                        void submitRename(id)
                      }}
                    >
                      <input
                        aria-label="设备名称"
                        value={editingAlias}
                        maxLength={48}
                        onChange={(e) => setEditingAlias(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Escape') {
                            e.preventDefault()
                            setEditingPeerId('')
                            setEditingAlias('')
                          }
                        }}
                        autoFocus
                      />
                      <button type="submit" className="peer-primary">保存</button>
                      <button
                        type="button"
                        onClick={() => {
                          setEditingPeerId('')
                          setEditingAlias('')
                        }}
                      >
                        取消
                      </button>
                    </form>
                  )}
                  <details>
                    <summary>主机指纹 {id.slice(0, 8).toUpperCase()}</summary>
                    <small>{formatFingerprint(id)}</small>
                    <small>{id}</small>
                  </details>
                  <label>
                    <input
                      type="checkbox"
                      checked={p.allow_control}
                      onChange={(e) => void act('/' + id, 'PATCH', { allow_control: e.target.checked })}
                    />
                    允许它控制本机
                  </label>
                  <label>
                    <input
                      type="checkbox"
                      checked={Boolean(p.allow_remote_exec)}
                      onChange={(e) => void act('/' + id, 'PATCH', { allow_remote_exec: e.target.checked })}
                    />
                    允许借用本机共享目录执行工具
                  </label>
                  {Boolean(p.allow_remote_exec) && (s.shared_workspaces?.length ?? 0) > 0 && (
                    <div className="peer-share-scope">
                      <label>
                        <input
                          type="checkbox"
                          checked={p.allowed_share_ids == null}
                          onChange={(e) =>
                            void act('/' + id, 'PATCH', {
                              allowed_share_ids: e.target.checked
                                ? null
                                : (s.shared_workspaces ?? []).map((w) => w.id),
                            })
                          }
                        />
                        允许访问全部共享目录
                      </label>
                      {p.allowed_share_ids != null && (
                        <div className="peer-share-list">
                          {(s.shared_workspaces ?? []).map((ws) => {
                            const checked = p.allowed_share_ids?.includes(ws.id) ?? false
                            return (
                              <label key={ws.id}>
                                <input
                                  type="checkbox"
                                  checked={checked}
                                  onChange={(e) => {
                                    const current = p.allowed_share_ids ?? []
                                    const next = e.target.checked
                                      ? [...current, ws.id]
                                      : current.filter((item) => item !== ws.id)
                                    void act('/' + id, 'PATCH', { allowed_share_ids: next })
                                  }}
                                />
                                {ws.label}
                              </label>
                            )
                          })}
                        </div>
                      )}
                    </div>
                  )}
                  <label>
                    <input
                      type="checkbox"
                      checked={p.allow_relay ?? true}
                      onChange={(e) => void act('/' + id, 'PATCH', { allow_relay: e.target.checked })}
                    />
                    允许经中继连接
                  </label>
                  <button
                    className="peer-primary"
                    disabled={ui.switching}
                    onClick={() => void ui.switchDevice(id)}
                  >
                    切换到此设备
                  </button>
                  <button
                    onClick={() => {
                      setEditingPeerId(id)
                      setEditingAlias(p.alias)
                    }}
                  >
                    改名
                  </button>
                  <button onClick={() => void act('/' + id, 'DELETE')}>解除配对</button>
                </section>
              ))}

              <h3>共享目录（远程执行）</h3>
              <p>仅列表中的目录可被授权设备通过远程执行器访问，并强制限制在目录边界内。</p>
              {(s.shared_workspaces ?? []).map((ws) => (
                <section key={ws.id} className="peer-workspace-item">
                  <strong>{ws.label}</strong>
                  <small>{ws.path}</small>
                  <label>
                    <input
                      type="checkbox"
                      checked={ws.read_only}
                      onChange={(e) =>
                        void act(`/local/workspaces/${encodeURIComponent(ws.id)}`, 'PATCH', {
                          read_only: e.target.checked,
                          ...(e.target.checked ? { allow_shell: false } : {}),
                        })
                      }
                    />
                    只读模式
                  </label>
                  <label>
                    <input
                      type="checkbox"
                      disabled={ws.read_only}
                      checked={!ws.read_only && ws.allow_shell}
                      onChange={(e) =>
                        void act(`/local/workspaces/${encodeURIComponent(ws.id)}`, 'PATCH', {
                          allow_shell: e.target.checked,
                        })
                      }
                    />
                    允许执行命令（Bash / Python）
                  </label>
                  <button
                    onClick={() => void act(`/local/workspaces/${encodeURIComponent(ws.id)}`, 'DELETE')}
                  >
                    移除共享目录
                  </button>
                </section>
              ))}
              <form
                className="peer-workspace-form"
                onSubmit={(e) => {
                  e.preventDefault()
                  const trimmedPath = newWsPath.trim()
                  if (!trimmedPath) {
                    setMessage('请输入要共享的目录路径')
                    return
                  }
                  void act('/local/workspaces', 'POST', {
                    path: trimmedPath,
                    ...(newWsLabel.trim() ? { label: newWsLabel.trim() } : {}),
                    read_only: newWsReadOnly,
                    allow_shell: !newWsReadOnly && newWsAllowShell,
                  })
                }}
              >
                <input
                  aria-label="共享目录路径"
                  placeholder="输入本机目录绝对路径，例如 /Users/name/repo"
                  value={newWsPath}
                  onChange={(e) => setNewWsPath(e.target.value)}
                />
                <input
                  aria-label="共享目录别名"
                  placeholder="可选别名（默认取目录名）"
                  maxLength={48}
                  value={newWsLabel}
                  onChange={(e) => setNewWsLabel(e.target.value)}
                />
                <label>
                  <input
                    type="checkbox"
                    checked={newWsReadOnly}
                    onChange={(e) => {
                      setNewWsReadOnly(e.target.checked)
                      if (e.target.checked) setNewWsAllowShell(false)
                    }}
                  />
                  只读模式
                </label>
                <label>
                  <input
                    type="checkbox"
                    disabled={newWsReadOnly}
                    checked={!newWsReadOnly && newWsAllowShell}
                    onChange={(e) => setNewWsAllowShell(e.target.checked)}
                  />
                  允许执行命令
                </label>
                <button type="submit" className="peer-primary" disabled={!newWsPath.trim()}>
                  添加共享目录
                </button>
              </form>

              {!pending && !requesting && (
                <details className="peer-manual">
                  <summary>找不到设备？使用完整邀请串</summary>
                  {!invite && !pending && (
                    <div className="peer-actions">
                      <button
                        className="peer-primary"
                        onClick={() => {
                          setJoining(false)
                          setCode('')
                          void act('/invite', 'POST')
                        }}
                      >
                        生成一次性邀请
                      </button>
                      <button
                        aria-pressed={joining}
                        onClick={() => {
                          setJoining(!joining)
                          setMessage('')
                        }}
                      >
                        粘贴邀请
                      </button>
                      {canScanQr && (
                        <button onClick={() => void scanAndPair()}>
                          扫码配对
                        </button>
                      )}
                    </div>
                  )}
                  {!invite && !joining && !pending && (
                    <p>支持局域网或经已配置的自建中继跨网配对。配对后在被控端或确认时授权。</p>
                  )}
                  {!pending && (
                    <>
                      {invite && (
                        <>
                          <p>通过可信渠道发送或扫码，120 秒内有效。请保持此窗口打开。</p>
                          {inviteQr && (
                            <div className="peer-qr-box">
                              <svg
                                className="peer-qr-svg"
                                viewBox={`0 0 ${inviteQr.size} ${inviteQr.size}`}
                                role="img"
                                aria-label="邀请二维码"
                                shapeRendering="crispEdges"
                              >
                                <rect width={inviteQr.size} height={inviteQr.size} fill="#ffffff" />
                                <path d={qrSvgPath(inviteQr)} fill="#000000" />
                              </svg>
                            </div>
                          )}
                          <textarea
                            aria-label="复制邀请"
                            readOnly
                            value={invite}
                            onFocus={(e) => e.target.select()}
                          />
                          <button
                            onClick={() =>
                              void (navigator.clipboard?.writeText(invite) ?? Promise.reject())
                                .then(() => setMessage('已复制'))
                                .catch(() => setMessage('请手动复制'))
                            }
                          >
                            复制邀请
                          </button>
                          <button onClick={() => void act('/invite', 'DELETE')}>取消邀请</button>
                        </>
                      )}

                      {joining && !invite && (
                        <>
                          <textarea
                            placeholder="粘贴完整邀请串"
                            value={code}
                            onChange={(e) => setCode(e.target.value)}
                          />
                          <input
                            placeholder="可选，手动指定局域网 IP:端口"
                            value={addr}
                            onChange={(e) => setAddr(e.target.value)}
                          />
                          <button
                            className="peer-primary"
                            disabled={!code.trim()}
                            onClick={() => void act('/pair', 'POST', { code, addr: addr.trim() || null })}
                          >
                            请求配对
                          </button>
                        </>
                      )}
                    </>
                  )}
                </details>
              )}
            </>
          )}
        </fieldset>
      </dialog>
  )
}
