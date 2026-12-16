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

  const [relayEnabled, setRelayEnabled] = useState(false)
  const [relayIncoming, setRelayIncoming] = useState(false)
  const [routePolicy, setRoutePolicy] = useState<'auto' | 'lan_only' | 'relay_only'>('auto')
  const [relayUrl, setRelayUrl] = useState('')
  const [relayToken, setRelayToken] = useState('')
  const [relayPin, setRelayPin] = useState('')
  const [relaySynced, setRelaySynced] = useState(false)
  const [testingRelay, setTestingRelay] = useState(false)

  const [requesting, setRequesting] = useState('')
  const [busy, setBusy] = useState(false)
  const [editingPeerId, setEditingPeerId] = useState('')
  const [editingAlias, setEditingAlias] = useState('')
  const [grantControl, setGrantControl] = useState(false)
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
    setRelaySynced(false)
    setRelayToken('')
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
    if (!inventory || relaySynced) return
    setRelayEnabled(Boolean(inventory.settings.relay?.enabled))
    setRelayIncoming(Boolean(inventory.settings.relay?.allow_incoming))
    setRoutePolicy(inventory.settings.route_policy ?? 'auto')
    setRelayUrl(inventory.settings.relay?.url ?? '')
    setRelayPin(inventory.settings.relay?.spki_pin_sha256 ?? '')
    setRelaySynced(true)
  }, [inventory, relaySynced])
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
  async function saveRelay(clearToken = false) {
    if (busy) return
    const payload: Record<string, unknown> = {
      route_policy: routePolicy,
      relay: {
        enabled: relayEnabled,
        allow_incoming: relayIncoming,
        url: relayUrl.trim(),
        spki_pin_sha256: relayPin.trim() ? relayPin.trim() : null,
        ...(clearToken ? { token: '' } : relayToken.trim() ? { token: relayToken.trim() } : {}),
      },
    }
    if (relayEnabled && !inventory?.settings.enabled) {
      payload.enabled = true
    }
    await act('/local', 'PATCH', payload)
    setRelayToken('')
    setRelaySynced(false)
  }
  async function testRelay() {
    if (testingRelay || busy) return
    setTestingRelay(true)
    setMessage('正在测试中继连接…')
    try {
      const res = await local<{ ok: boolean; latency_ms: number }>('/relay/test', 'POST', {
        url: relayUrl.trim() || undefined,
        ...(relayToken.trim() ? { token: relayToken.trim() } : {}),
        spki_pin_sha256: relayPin.trim() ? relayPin.trim() : null,
      })
      setMessage(`中继连接正常（${res.latency_ms} ms）`)
    } catch (e) {
      setMessage(e instanceof Error ? e.message : '中继连接失败')
    } finally {
      setTestingRelay(false)
    }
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
          <details className="peer-relay">
            <summary>
              跨网中继（自建）
              {relayBackend?.connected
                ? ' · 已连接'
                : s.relay?.enabled
                  ? ' · 连接中'
                  : ''}
            </summary>
            {relayBackend?.detail && <p>{relayBackend.detail}</p>}
            <label>
              启用跨网中继
              <input
                type="checkbox"
                checked={relayEnabled}
                onChange={(e) => setRelayEnabled(e.target.checked)}
              />
            </label>
            <label>
              允许经中继被控
              <input
                type="checkbox"
                checked={relayIncoming}
                onChange={(e) => setRelayIncoming(e.target.checked)}
              />
            </label>
            <p>经中继被控需同时开启「允许本机被控」与对端卡片的「允许它控制本机」。</p>
            <label>
              连接策略
              <select
                value={routePolicy}
                onChange={(e) =>
                  setRoutePolicy(e.target.value as 'auto' | 'lan_only' | 'relay_only')
                }
              >
                <option value="auto">局域网优先，失败走中继</option>
                <option value="lan_only">仅局域网直连</option>
                <option value="relay_only">仅跨网中继</option>
              </select>
            </label>
            <input
              aria-label="中继服务地址"
              placeholder="wss://relay.example.com"
              value={relayUrl}
              onChange={(e) => setRelayUrl(e.target.value)}
            />
            <input
              aria-label="中继接入令牌"
              type="password"
              autoComplete="new-password"
              placeholder={s.relay?.has_token ? '已配置（留空保持不变）' : '可选，输入 Bearer 令牌'}
              value={relayToken}
              onChange={(e) => setRelayToken(e.target.value)}
            />
            <input
              aria-label="证书 SPKI 指纹"
              placeholder="可选，64 位 SHA-256 hex（自签证书用）"
              value={relayPin}
              onChange={(e) => setRelayPin(e.target.value)}
            />
            <div className="peer-actions">
              <button
                className="peer-primary"
                onClick={() => void saveRelay(false)}
              >
                保存中继设置
              </button>
              <button
                disabled={testingRelay || !relayUrl.trim()}
                onClick={() => void testRelay()}
              >
                {testingRelay ? '测试中…' : '测试中继连接'}
              </button>
              {s.relay?.has_token && (
                <button onClick={() => void saveRelay(true)}>清空令牌</button>
              )}
            </div>
            <p>仅支持自建受信任中继（wss://），端到端继续由设备公钥双向加密认证。</p>
          </details>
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
