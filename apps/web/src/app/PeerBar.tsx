import { useEffect, useRef, useState } from 'react'
import { useBackHandler } from '../data/backStack.ts'
import { AccessDenied, formatPeerRouteLabel, target } from '../data/target.ts'
import './peer.css'

interface RelayConfigView {
  enabled: boolean
  provider: string
  allow_incoming: boolean
  url: string
  has_token: boolean
  spki_pin_sha256?: string | null
}

interface BackendStatusView {
  kind: string
  enabled: boolean
  connected: boolean
  detail?: string | null
}

interface Inventory {
  settings: {
    enabled: boolean
    allow_incoming: boolean
    discovery: boolean
    ip: string | null
    self_id: string
    route_policy?: 'auto' | 'lan_only' | 'relay_only'
    relay?: RelayConfigView
    peers: Record<
      string,
      {
        alias: string
        allow_control: boolean
        allow_relay?: boolean
        addr?: string | null
      }
    >
  }
  interfaces: string[]
  pending?: {
    id: string
    peer: string
    fingerprint?: string
    digits?: string
    addr?: string | null
    route?: 'lan' | 'relay'
    role?: 'inviter' | 'joiner'
  }
  nearby?: Record<string, string>
  near: Record<string, string>
  backends?: BackendStatusView[]
}

function formatFingerprint(id: string): string {
  const upper = id.toUpperCase()
  const chunks: string[] = []
  for (let i = 0; i < upper.length; i += 4) {
    chunks.push(upper.slice(i, i + 4))
  }
  return chunks.join(' ')
}

async function local<T>(path = '', method = 'GET', data?: unknown): Promise<T> {
  const res = await fetch('/api/peers' + path, {
    method,
    headers: { 'Content-Type': 'application/json' },
    ...(data === undefined ? {} : { body: JSON.stringify(data) }),
  })
  const body = (await res.json()) as { data: T; message: string }
  if (!res.ok) throw new Error(body.message || '无法连接设备服务')
  return body.data
}

export function PeerBar() {
  const [inventory, setInventory] = useState<Inventory>()
  const [open, setOpen] = useState(false)
  const [invite, setInvite] = useState('')
  const [code, setCode] = useState('')
  const [addr, setAddr] = useState('')
  const [message, setMessage] = useState('')
  const [online, setOnline] = useState('连接中')
  const [joining, setJoining] = useState(false)
  const [switching, setSwitching] = useState(false)
  const [switchError, setSwitchError] = useState('')

  const [relayEnabled, setRelayEnabled] = useState(false)
  const [relayIncoming, setRelayIncoming] = useState(false)
  const [routePolicy, setRoutePolicy] = useState<'auto' | 'lan_only' | 'relay_only'>('auto')
  const [relayUrl, setRelayUrl] = useState('')
  const [relayToken, setRelayToken] = useState('')
  const [relayPin, setRelayPin] = useState('')
  const [relaySynced, setRelaySynced] = useState(false)
  const [testingRelay, setTestingRelay] = useState(false)

  async function switchDevice(id: string) {
    if (switching) return
    if (!id) {
      window.location.assign('/')
      return
    }
    setSwitching(true)
    setSwitchError('')
    try {
      await local('/' + id + '/status')
      window.location.assign('/?peer=' + id)
    } catch (error) {
      const reason = error instanceof Error ? error.message : '目标设备不可达'
      if (open) setMessage(reason)
      else setSwitchError(reason)
      setSwitching(false)
    }
  }
  const [requesting, setRequesting] = useState('')
  const [busy, setBusy] = useState(false)
  const revision = useRef(0)
  const panel = useRef<HTMLDialogElement>(null)
  function close() {
    revision.current++
    setMessage('')
    setAddr('')
    setJoining(false)
    setRelaySynced(false)
    setRelayToken('')
    if (invite || inventory?.pending?.role === 'joiner') void local('/invite', 'DELETE').catch(() => {})
    setInvite('')
    setCode('')
    setOpen(false)
    panel.current?.close()
  }
  useBackHandler(
    open
      ? () => {
          close()
          return true
        }
      : undefined,
  )
  useEffect(() => {
    if (!inventory) return
    document.documentElement.dataset.peerAvailable = 'true'
    const show = () => setOpen(true)
    window.addEventListener('mink:devices', show)
    return () => {
      delete document.documentElement.dataset.peerAvailable
      window.removeEventListener('mink:devices', show)
    }
  }, [Boolean(inventory)])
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
    let active = true
    const refresh = async () => {
      try {
        const rev = revision.current
        const info = await local<Inventory>()
        if (active && rev === revision.current) setInventory(info)
      } catch {
        /* Hosts without peer have no device switcher. */
      }
    }
    void refresh()
    if (open) panel.current?.showModal()
    const timer =
      open || inventory?.settings.discovery
        ? window.setInterval(
            () => {
              void refresh()
            },
            open ? 1000 : 4000,
          )
        : undefined
    return () => {
      active = false
      window.clearInterval(timer)
    }
  }, [open, inventory?.settings.discovery])
  useEffect(() => {
    if (!target.peer) return
    let stopped = false
    let timer: number | undefined
    const check = () => {
      if (stopped) return
      void target
        .probe()
        .then((route) => setOnline(formatPeerRouteLabel(route)))
        .catch((e: Error) => {
          setOnline(e.message)
          if (e instanceof AccessDenied) {
            stopped = true
            window.clearInterval(timer)
          }
        })
    }
    check()
    timer = window.setInterval(check, 15000)
    window.addEventListener('online', check)
    return () => {
      stopped = true
      window.clearInterval(timer)
      window.removeEventListener('online', check)
    }
  }, [])
  useEffect(() => {
    if (!invite) return
    const timer = window.setTimeout(() => {
      setInvite('')
      setMessage('邀请已到期')
    }, 120000)
    return () => window.clearTimeout(timer)
  }, [invite])
  async function act(path: string, method: string, data?: unknown) {
    if (busy) return
    const rev = ++revision.current
    setBusy(true)
    setMessage(path === '/pair' ? '正在核验主机指纹，请在邀请端确认…' : '')
    try {
      const result = await local<{ code: string } | null>(path, method, data)
      if (revision.current !== rev) {
        if (path === '/invite') await local('/invite', 'DELETE')
        return
      }
      if (path === '/invite' && result) setInvite(result.code)
      else if (path === '/pair') {
        setCode('')
        setJoining(false)
        setAddr('')
        setMessage('已配对。请在另一端开启被控并授权本机，再切换设备。')
      } else setInvite('')
      const updated = await local<Inventory>()
      if (revision.current === rev) {
        revision.current++
        setInventory(updated)
      }
    } catch (e) {
      if (rev === revision.current) setMessage(e instanceof Error ? e.message : '操作失败')
    } finally {
      setBusy(false)
    }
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
  if (!inventory) return target.peer ? <a href="/">返回本机</a> : null
  const { settings: s, pending } = inventory
  const nearby = Object.entries(inventory.nearby ?? {}).filter(([id]) => !s.peers[id] && id !== s.self_id)
  const available = inventory.interfaces
  const selected = s.ip ?? (available.length === 1 ? available[0] : undefined)
  const valid = !!selected && available.includes(selected)
  const relayConfigured = Boolean(s.relay?.enabled && s.relay.url)
  const canEnable = valid || relayConfigured
  const relayBackend = inventory.backends?.find((b) => b.kind === 'mink-relay')
  const config = (change: unknown) => {
    void act('/local', 'PATCH', change)
  }
  return (
    <div className="mk-peer" data-active={s.enabled || !!target.peer}>
      {(!!target.peer || (s.enabled && Object.keys(s.peers).length > 0)) && (
        <select
          aria-label="切换工作设备"
          value={target.peer ?? ''}
          disabled={switching}
          onChange={(e) => void switchDevice(e.target.value)}
        >
          <option value="">本机</option>
          {target.peer && !s.peers[target.peer] && <option value={target.peer}>已解除配对</option>}
          {Object.entries(s.peers).map(([id, p]) => (
            <option key={id} value={id}>
              {p.alias}
            </option>
          ))}
        </select>
      )}
      {switchError && (
        <button role="alert" onClick={() => setSwitchError('')}>
          {switchError} ×
        </button>
      )}
      <button onClick={() => setOpen(true)}>
        {target.peer
          ? online + ' · 设备互控'
          : Object.keys(s.peers).length
            ? '设备互控设置'
            : '本机 · 设备互控'}{' '}
        ▾
      </button>
      {pending && !open && <button onClick={() => setOpen(true)}>待确认配对</button>}
      {s.enabled && s.allow_incoming && <span>允许被控</span>}
      <dialog ref={panel} onCancel={close} aria-label="设备互控">
        <div className="peer-title">
          <strong>设备互控</strong>
          <button onClick={close}>关闭</button>
        </div>
        {message && <p role="status">{message}</p>}
        <fieldset disabled={busy}>
          {target.peer && <a href="/">返回本机工作台</a>}
          <label>
            本机地址
            <select value={selected ?? ''} onChange={(e) => config({ ip: e.target.value })}>
              {!selected && (
                <option disabled value="">
                  {available.length ? '请选择 Wi-Fi 地址' : '未检测到私网地址'}
                </option>
              )}
              {s.ip && !valid && (
                <option value={s.ip} disabled>
                  {s.ip} 已失效
                </option>
              )}
              {available.map((ip) => (
                <option key={ip}>{ip}</option>
              ))}
            </select>
          </label>
          {(!valid || available.length > 1) && (
            <p>
              {available.length
                ? '局域网直连请核对 Wi-Fi 地址；跨网可展开下方「跨网中继」。'
                : '未检测到局域网接口，可配置下方「跨网中继」在蜂窝网络使用。'}
            </p>
          )}
          <label>
            启用设备互控
            <input
              type="checkbox"
              disabled={!s.enabled && !canEnable}
              checked={s.enabled}
              onChange={(e) =>
                config(
                  e.target.checked
                    ? { enabled: true, ...(valid ? { ip: selected } : {}) }
                    : { enabled: false },
                )
              }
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
                      {[true, false].map((approve) => (
                        <button
                          key={String(approve)}
                          onClick={() => void act('/pairing/decision', 'POST', { id: pending.id, approve })}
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
                        本机 {s.self_id.slice(0, 8)} · {s.ip ?? '无局域网地址'}
                      </p>
                      {!nearby.length && <p>正在查找…请在另一台设备也开启局域网发现。</p>}
                      {nearby.map(([id, address]) => (
                        <div className="peer-neighbor" key={id}>
                          <strong>
                            {id.slice(0, 8)}
                            <small>{address.split(':')[0]}</small>
                          </strong>
                          <button
                            className="peer-primary"
                            disabled={!!requesting || !valid}
                            onClick={() => void requestNearby(id)}
                          >
                            {requesting === id ? '等待确认' : '申请配对'}
                          </button>
                        </div>
                      ))}
                    </>
                  ) : (
                    <p>开启「局域网发现」可自动发现同 Wi-Fi 设备；跨网请使用下方完整邀请串。</p>
                  )}
                </>
              )}
              {Object.keys(s.peers).length > 0 && <h3>已配对设备</h3>}
              {Object.entries(s.peers).map(([id, p]) => (
                <section key={id}>
                  <strong>{p.alias}</strong> · {inventory.near[id] ?? p.addr ?? '跨网（主机指纹）'}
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
                    disabled={switching}
                    onClick={() => void switchDevice(id)}
                  >
                    切换到此设备
                  </button>
                  <button
                    onClick={() => {
                      const alias = window.prompt('设备名称', p.alias)
                      if (alias) void act('/' + id, 'PATCH', { alias })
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
                        disabled={!canEnable}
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
                        disabled={!canEnable}
                        aria-pressed={joining}
                        onClick={() => {
                          setJoining(!joining)
                          setMessage('')
                        }}
                      >
                        粘贴邀请
                      </button>
                    </div>
                  )}
                  {!invite && !joining && !pending && (
                    <p>支持局域网或经已配置的自建中继跨网配对。配对后在被控端单独授权。</p>
                  )}
                  {!pending && (
                    <>
                      {invite && (
                        <>
                          <p>通过可信渠道发送，120 秒内有效。请保持此窗口打开。</p>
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
    </div>
  )
}
