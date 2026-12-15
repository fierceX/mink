import { useEffect, useRef, useState } from 'react'
import { useBackHandler } from '../data/backStack.ts'
import { target } from '../data/target.ts'
import './peer.css'

interface Inventory {
  settings: {
    enabled: boolean
    allow_incoming: boolean
    discovery: boolean
    ip: string | null
    self_id: string
    peers: Record<string, { alias: string; allow_control: boolean; addr: string }>
  }
  interfaces: string[]
  pending?: { id: string; peer: string; digits?: string; addr: string }
  nearby?: Record<string, string>
  near: Record<string, string>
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
    if (invite) void local('/invite', 'DELETE').catch(() => {})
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
    let active = true
    const refresh = async () => {
      try {
        const rev = revision.current
        const info = await local<Inventory>()
        if (active && rev === revision.current) setInventory(info)
      } catch {
        /* Hosts without peer-lan have no device switcher. */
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
    const check = () => {
      void target
        .probe()
        .then(() => setOnline('LAN 已连接'))
        .catch((e: Error) => setOnline(e.message))
    }
    check()
    const timer = window.setInterval(check, 15000)
    window.addEventListener('online', check)
    return () => {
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
    setMessage(path === '/pair' ? '请在另一台设备上确认…' : '')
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
                ? '请核对 Wi-Fi 设置中的 IP，确保两台设备在同一网段。'
                : '请连接 Wi-Fi 后再试。'}
            </p>
          )}
          <label>
            启用局域网互控
            <input
              type="checkbox"
              disabled={!s.enabled && !valid}
              checked={s.enabled}
              onChange={(e) =>
                config(e.target.checked ? { enabled: true, ip: selected } : { enabled: false })
              }
            />
          </label>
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
                <summary>查看本机指纹</summary>
                <small>{s.self_id}</small>
              </details>
              {pending && (
                <section className="peer-confirm">
                  {pending.digits ? (
                    <>
                      <strong>核对两台设备上的数字</strong>
                      <output aria-label="配对数字">
                        {pending.digits.slice(0, 4)} {pending.digits.slice(4)}
                      </output>
                      <p>
                        对方 {pending.peer.slice(0, 8)} · {pending.addr.split(':')[0]}
                        。仅在数字一致时于两端确认，申请 60 秒有效。
                      </p>
                    </>
                  ) : (
                    <>
                      <strong>请核对申请设备指纹</strong>
                      <small>{pending.peer}</small>
                    </>
                  )}
                  {[true, false].map((approve) => (
                    <button
                      key={String(approve)}
                      onClick={() => void act('/pairing/decision', 'POST', { id: pending.id, approve })}
                    >
                      {approve ? '确认配对' : '拒绝'}
                    </button>
                  ))}
                </section>
              )}

              {!pending && !invite && (
                <>
                  <h3>附近设备</h3>
                  {s.discovery ? (
                    <>
                      <p>
                        本机 {s.self_id.slice(0, 8)} · {s.ip}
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
                    <p>开启「局域网发现」即可向同一 Wi-Fi 下的设备申请配对，无需复制邀请。</p>
                  )}
                </>
              )}
              {Object.keys(s.peers).length > 0 && <h3>已配对设备</h3>}
              {Object.entries(s.peers).map(([id, p]) => (
                <section key={id}>
                  <strong>{p.alias}</strong> · {inventory.near[id] ?? p.addr}
                  <details>
                    <summary>设备指纹</summary>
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
                        disabled={!valid}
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
                        disabled={!valid}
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
                    <p>一端生成邀请，另一端粘贴。配对后，在被控端单独授权。</p>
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
                            placeholder="可选，手动指定 IP:端口"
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
