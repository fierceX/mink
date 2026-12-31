// A document has one immutable destination. Switching replaces the document,
// so even requests finishing during navigation keep their original identity.

export type PeerRoute =
  | { kind: 'lan_direct'; addr?: string }
  | { kind: 'relay'; provider?: string; endpoint?: string; relay_id?: string; relay_name?: string }
  | { kind: 'direct_p2p'; provider?: string }

export function formatPeerRouteLabel(route?: PeerRoute): string {
  if (!route) return 'LAN 已连接'
  switch (route.kind) {
    case 'relay':
      return route.relay_name ? `中继 · ${route.relay_name}` : '中继已连接'
    case 'direct_p2p':
      return 'P2P 直连'
    case 'lan_direct':
      return 'LAN 直连'
  }
}

export function createWorkspaceClient(peer: string | null) {
  if (peer !== null && !/^[a-f0-9]{64}$/.test(peer)) throw new Error('无效设备标识')
  const root = peer === null ? '' : '/api/peers/' + peer
  let boot = ''
  let cwd = ''
  let route: PeerRoute | undefined
  const path = (url: string) => (peer === null ? url : root + '/proxy' + url)
  async function probe(): Promise<PeerRoute | undefined> {
    if (peer === null) return undefined
    const res = await fetch(root + '/status', { cache: 'no-store' })
    if (res.status === 403 || res.status === 404) throw new AccessDenied()
    if (!res.ok) throw new Error('设备离线或未获授权')
    const { data } = (await res.json()) as {
      data: { boot_id: string; cwd: string; route?: PeerRoute }
    }
    if (boot && boot !== data.boot_id) throw new AccessDenied('服务已重启，请刷新以恢复会话')
    boot = data.boot_id
    cwd = data.cwd
    route = data.route
    return route
  }
  return {
    peer,
    path,
    probe,
    route: () => route,
    key: (key: string) => (peer === null ? key : 'mink.peer:' + peer + ':' + key),
    async defaultDirectory() {
      await probe()
      return cwd
    },
    async send(url: string, options: RequestInit) {
      if (peer === null || url === '/api/version') return fetch(url, options)
      if (!url.startsWith('/api/sessions') && url !== '/api/model-options') throw new Error('此操作仅限本机')
      if (!boot) await probe()
      const headers = new Headers(options.headers)
      if (options.method === 'POST' || options.method === 'PATCH' || options.method === 'DELETE') {
        headers.set('X-Mink-Boot', boot)
      }
      const result = await fetch(path(url), { ...options, headers })
      // A well-formed target error is distinct from a lost response at the gateway.
      if (result.status === 500 && result.headers.get('content-type')?.startsWith('application/json'))
        return result
      if (result.status >= 500) {
        if (result.headers.get('content-type')?.startsWith('application/json')) {
          try {
            const body = (await result.json()) as {
              message?: string
              data?: { delivery?: string }
            }
            if (body?.data?.delivery === 'not_sent') {
              throw new Error((body.message || '目标设备离线或不可达') + '（请求未发出，可直接重试）')
            }
          } catch (error) {
            if (error instanceof Error && error.message.includes('请求未发出')) throw error
          }
        }
        throw new Error('设备连接中断，操作结果待确认')
      }
      return result
    },
    stop(generation?: string, turn?: string | null): RequestInit {
      if (!peer) return { method: 'POST', body: JSON.stringify({ generation, target_turn_id: turn }) }
      return { method: 'POST', body: JSON.stringify({ boot_id: boot, generation, target_turn_id: turn }) }
    },
  }
}
export class AccessDenied extends Error {
  constructor(message = '设备已解除授权') {
    super(message)
  }
}
const id = typeof window === 'undefined' ? null : new URLSearchParams(window.location.search).get('peer')
export const target = createWorkspaceClient(
  id === null || /^[a-f0-9]{64}$/.test(id) ? id : '0'.repeat(64),
)
