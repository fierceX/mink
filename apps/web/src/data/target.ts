// A document has one immutable destination. Switching replaces the document,
// so even requests finishing during navigation keep their original identity.
export function createWorkspaceClient(peer: string | null) {
  if (peer !== null && !/^[a-f0-9]{64}$/.test(peer)) throw new Error('无效设备标识')
  const root = peer === null ? '' : '/api/peers/' + peer
  let boot = ''
  let cwd = ''
  const path = (url: string) => (peer === null ? url : root + '/proxy' + url)
  async function probe() {
    if (peer === null) return
    const res = await fetch(root + '/status', { cache: 'no-store' })
    if (res.status === 403 || res.status === 404) throw new AccessDenied()
    if (!res.ok) throw new Error('设备离线或未获授权')
    const { data } = (await res.json()) as { data: { boot_id: string; cwd: string } }
    if (boot && boot !== data.boot_id) throw new AccessDenied('服务已重启，请刷新以恢复会话')
    boot = data.boot_id
    cwd = data.cwd
  }
  return {
    peer,
    path,
    probe,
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
      if (options.method === 'POST') headers.set('X-Mink-Boot', boot)
      const result = await fetch(path(url), { ...options, headers })
      // A well-formed target error is distinct from a lost response at the gateway.
      if (result.status === 500 && result.headers.get('content-type')?.startsWith('application/json'))
        return result
      if (result.status >= 500) throw new Error('设备连接中断，操作结果待确认')
      return result
    },
    stop(generation?: string, turn?: string | null): RequestInit {
      if (!peer) return { method: 'POST' }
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
