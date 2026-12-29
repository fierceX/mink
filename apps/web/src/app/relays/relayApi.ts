/**
 * API client for multi-relay management (local loopback + authorized remote peers).
 *
 * Remote mutations automatically fetch and attach `X-Mink-Boot`, and complete the
 * 15-second two-phase commit handshake (`POST /api/peer-relays/commit`) whenever
 * a destructive change stages disconnection of the currently active relay.
 */

export type RelaySelectionMode = 'auto' | 'preferred'
export type RoutePolicy = 'auto' | 'lan_only' | 'relay_only'

export interface RelayEndpointView {
  id: string
  name: string
  enabled: boolean
  provider: string
  url: string
  fp?: string | null
  has_token: boolean
  spki_pin_sha256?: string | null
}

export interface RelayNodeStatusView {
  id: string
  name: string
  url: string
  fp?: string | null
  enabled: boolean
  connected: boolean
  rtt_ms?: number | null
  active_bridges: number
  detail?: string | null
}

export interface RelayPoolConfigView {
  enabled: boolean
  allow_incoming: boolean
  mode: RelaySelectionMode
  preferred_id?: string | null
  endpoints: RelayEndpointView[]
  max_stored?: number
  max_enabled?: number
  provider?: string
  url?: string
  has_token?: boolean
  spki_pin_sha256?: string | null
}

export interface RelayManagementState {
  enabled: boolean
  allow_incoming: boolean
  route_policy: RoutePolicy
  relay: RelayPoolConfigView
  relay_statuses: RelayNodeStatusView[]
  pending_commit?: boolean
  committed?: boolean
  commit_token?: string
  expires_in_secs?: number
  max_stored?: number
  max_enabled?: number
  created_id?: string
}

export interface RelayTestItemResult {
  id: string
  ok: boolean
  latency_ms?: number
  error?: string
}

export interface RelaySyncPeerResult {
  peer_id: string
  ok: boolean
  added?: number
  updated?: number
  error?: string
}

interface Envelope<T> {
  code: number
  message: string
  data: T
}

const remoteBootCache = new Map<string, string>()

async function fetchRemoteBoot(peerId: string, forceRefresh = false): Promise<string> {
  if (!forceRefresh) {
    const cached = remoteBootCache.get(peerId)
    if (cached) return cached
  }
  const res = await fetch(`/api/peers/${peerId}/status`, { cache: 'no-store' })
  const body = (await res.json().catch(() => null)) as Envelope<{ boot_id?: string }> | null
  if (!res.ok || !body?.data?.boot_id) {
    throw new Error(body?.message || '目标设备离线或未获控制权限')
  }
  remoteBootCache.set(peerId, body.data.boot_id)
  return body.data.boot_id
}

function relayEndpointPath(peerId: string | null, suffix = ''): string {
  return peerId === null
    ? `/api/peers/relays${suffix}`
    : `/api/peers/${peerId}/proxy/api/peer-relays${suffix}`
}

async function relayRequest<T>(
  peerId: string | null,
  suffix: string,
  method: 'GET' | 'POST' | 'PATCH' | 'DELETE',
  payload?: unknown,
): Promise<T> {
  const url = relayEndpointPath(peerId, suffix)
  const needsBoot = peerId !== null && method !== 'GET'

  const sendOnce = async (forceBoot: boolean): Promise<Response> => {
    const headers: Record<string, string> = {}
    if (payload !== undefined) headers['Content-Type'] = 'application/json'
    if (needsBoot && peerId !== null) {
      headers['X-Mink-Boot'] = await fetchRemoteBoot(peerId, forceBoot)
    }
    return fetch(url, {
      method,
      cache: 'no-store',
      headers,
      ...(payload === undefined ? {} : { body: JSON.stringify(payload) }),
    })
  }

  let res = await sendOnce(false)
  if (needsBoot && res.status === 409) {
    const peek = (await res.clone().json().catch(() => null)) as Envelope<unknown> | null
    if (peek?.message === 'stale boot') {
      res = await sendOnce(true)
    }
  }

  const body = (await res.json().catch(() => null)) as Envelope<T> | null
  if (!res.ok || !body) {
    throw new Error(body?.message || `请求失败（HTTP ${res.status}）`)
  }
  return body.data
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => {
    window.setTimeout(resolve, ms)
  })
}

async function completeTwoPhaseCommitIfNeeded(
  peerId: string | null,
  result: RelayManagementState,
  onConfirming?: (msg: string) => void,
): Promise<RelayManagementState> {
  if (peerId === null || result.committed !== false || !result.commit_token) {
    return result
  }
  const expires = result.expires_in_secs ?? 15
  onConfirming?.(`正在通过备用中继确认变更（${expires} 秒内未确认将自动回滚）…`)
  // Brief pause so the remote completes tearing down the replaced relay and our
  // next dial routes cleanly over the surviving relay.
  await sleep(180)
  let lastError: unknown
  for (let attempt = 0; attempt < 4; attempt += 1) {
    try {
      const committed = await relayRequest<RelayManagementState>(
        peerId,
        '/commit',
        'POST',
        { commit_token: result.commit_token },
      )
      return committed
    } catch (error) {
      lastError = error
      await sleep(600 * (attempt + 1))
    }
  }
  const reason = lastError instanceof Error ? lastError.message : '确认超时'
  throw new Error(`新链路确认失败，远端将在 ${expires} 秒后自动回滚（${reason}）`)
}

export async function fetchRelayState(peerId: string | null): Promise<RelayManagementState> {
  return relayRequest<RelayManagementState>(peerId, '', 'GET')
}

export async function patchRelayPolicy(
  peerId: string | null,
  patch: {
    enabled?: boolean
    allow_incoming?: boolean
    route_policy?: RoutePolicy
    mode?: RelaySelectionMode
    preferred_id?: string | null
    order?: string[]
  },
  onConfirming?: (msg: string) => void,
): Promise<RelayManagementState> {
  const res = await relayRequest<RelayManagementState>(peerId, '/policy', 'PATCH', patch)
  return completeTwoPhaseCommitIfNeeded(peerId, res, onConfirming)
}

export async function createRelayEndpoint(
  peerId: string | null,
  body: {
    name?: string
    url: string
    enabled?: boolean
    token?: string
    spki_pin_sha256?: string
    set_preferred?: boolean
  },
): Promise<RelayManagementState> {
  return relayRequest<RelayManagementState>(peerId, '', 'POST', body)
}

export async function updateRelayEndpoint(
  peerId: string | null,
  id: string,
  body: {
    name?: string
    url?: string
    enabled?: boolean
    token?: string
    spki_pin_sha256?: string | null
  },
  onConfirming?: (msg: string) => void,
): Promise<RelayManagementState> {
  const res = await relayRequest<RelayManagementState>(peerId, `/${encodeURIComponent(id)}`, 'PATCH', body)
  return completeTwoPhaseCommitIfNeeded(peerId, res, onConfirming)
}

export async function deleteRelayEndpoint(
  peerId: string | null,
  id: string,
  onConfirming?: (msg: string) => void,
): Promise<RelayManagementState> {
  const res = await relayRequest<RelayManagementState>(peerId, `/${encodeURIComponent(id)}`, 'DELETE')
  return completeTwoPhaseCommitIfNeeded(peerId, res, onConfirming)
}

export async function testSingleRelay(
  peerId: string | null,
  body: {
    id?: string
    url?: string
    token?: string
    spki_pin_sha256?: string | null
  },
): Promise<{ ok: boolean; latency_ms: number }> {
  return relayRequest<{ ok: boolean; latency_ms: number }>(peerId, '/test', 'POST', body)
}

export async function testAllRelays(
  peerId: string | null,
): Promise<{ results: RelayTestItemResult[] }> {
  return relayRequest<{ results: RelayTestItemResult[] }>(peerId, '/test', 'POST', { all: true })
}

export async function syncRelaysToPeers(
  targetPeerIds: string[],
  relayIds: string[],
  enableRelay = true,
): Promise<{ results: RelaySyncPeerResult[] }> {
  return relayRequest<{ results: RelaySyncPeerResult[] }>(null, '/sync', 'POST', {
    target_peer_ids: targetPeerIds,
    relay_ids: relayIds,
    enable_relay: enableRelay,
  })
}
