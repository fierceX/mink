import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import { AccessDenied, formatPeerRouteLabel, target } from '../data/target.ts'
import type { PeerRoute } from '../data/target.ts'
import type { RelayEndpointView, RelayNodeStatusView, RelaySelectionMode } from './relays/relayApi.ts'

export interface RelayConfigView {
  enabled: boolean
  provider: string
  allow_incoming: boolean
  mode?: RelaySelectionMode
  preferred_id?: string | null
  endpoints?: RelayEndpointView[]
  max_stored?: number
  max_enabled?: number
  url: string
  has_token: boolean
  spki_pin_sha256?: string | null
}

export interface BackendStatusView {
  kind: string
  enabled: boolean
  connected: boolean
  detail?: string | null
}

export interface PeerPendingView {
  id: string
  peer: string
  peer_name?: string | null
  fingerprint?: string
  digits?: string
  addr?: string | null
  route?: 'lan' | 'relay'
  role?: 'inviter' | 'joiner'
}

export interface SharedWorkspace {
  id: string
  label: string
  path: string
  read_only: boolean
  allow_shell: boolean
}

export interface PeerInventory {
  settings: {
    enabled: boolean
    allow_incoming: boolean
    discovery: boolean
    ip: string | null
    self_id: string
    device_name?: string | null
    route_policy?: 'auto' | 'lan_only' | 'relay_only'
    relay?: RelayConfigView
    shared_workspaces?: SharedWorkspace[]
    max_shared_workspaces?: number
    peers: Record<
      string,
      {
        alias: string
        allow_control: boolean
        allow_remote_exec?: boolean
        allowed_share_ids?: string[] | null
        allow_relay?: boolean
        addr?: string | null
      }
    >
  }
  interfaces: string[]
  pending?: PeerPendingView | null
  nearby?: Record<string, string>
  nearby_names?: Record<string, string>
  near: Record<string, string>
  backends?: BackendStatusView[]
  relay_statuses?: RelayNodeStatusView[]
}

export type PeerTone = 'lan' | 'relay' | 'muted' | 'error'

export interface PeerConnection {
  label: string
  tone: PeerTone
  denied?: boolean
  restarted?: boolean
}

export interface PeerUiValue {
  /** Latest inventory from `/api/peers`, or undefined on hosts without peer support. */
  inventory: PeerInventory | undefined
  targetPeer: string | null
  targetAlias: string
  connection: PeerConnection
  retrying: boolean
  retryProbe: () => void
  dialogOpen: boolean
  openDialog: (opener?: HTMLElement | null) => void
  closeDialog: () => void
  relayViewOpen: boolean
  relayViewTargetPeer: string | null
  openRelayView: (peerId?: string | null) => void
  closeRelayView: () => void
  setRelayViewTargetPeer: (peerId: string | null) => void
  refreshInventory: () => Promise<void>
  beginAction: () => number
  isCurrentAction: (rev: number) => boolean
  commitInventory: (rev: number, next: PeerInventory) => void
  invalidateActions: () => void
  switching: boolean
  switchError: string
  clearSwitchError: () => void
  switchDevice: (id: string) => Promise<void>
}

export async function local<T>(path = '', method = 'GET', data?: unknown): Promise<T> {
  const res = await fetch('/api/peers' + path, {
    method,
    cache: 'no-store',
    headers: { 'Content-Type': 'application/json' },
    ...(data === undefined ? {} : { body: JSON.stringify(data) }),
  })
  const body = (await res.json()) as { data: T; message: string }
  if (!res.ok) throw new Error(body.message || '无法连接设备服务')
  return body.data
}

const PeerUiContext = createContext<PeerUiValue | null>(null)

export function usePeerUi(): PeerUiValue | null {
  return useContext(PeerUiContext)
}

type ProbeState =
  | { status: 'idle' }
  | { status: 'ok'; route?: PeerRoute | undefined }
  | { status: 'error'; message: string; denied: boolean; restarted: boolean }

function probeConnection(state: ProbeState): PeerConnection {
  if (state.status === 'ok') {
    const kind = state.route?.kind
    return {
      label: formatPeerRouteLabel(state.route),
      tone: kind === 'relay' || kind === 'direct_p2p' ? 'relay' : 'lan',
    }
  }
  if (state.status === 'error') {
    return {
      label: state.message,
      tone: 'error',
      denied: state.denied,
      restarted: state.restarted,
    }
  }
  return { label: '连接中', tone: 'muted' }
}

/**
 * Shared peer-control state: one inventory poll and one route probe feed the
 * sidebar switcher, narrow chips and the full settings dialog.
 */
function initialRelayViewOpen(): boolean {
  if (typeof window === 'undefined') return false
  return new URLSearchParams(window.location.search).get('view') === 'relays'
}

function syncRelayViewUrl(open: boolean): void {
  if (typeof window === 'undefined') return
  const params = new URLSearchParams(window.location.search)
  if (open) params.set('view', 'relays')
  else params.delete('view')
  const query = params.toString()
  window.history.replaceState(
    null,
    '',
    query === '' ? window.location.pathname : `${window.location.pathname}?${query}`,
  )
}

export function PeerUiProvider({ children }: { children: ReactNode }) {
  const [inventory, setInventory] = useState<PeerInventory>()
  const [dialogOpen, setDialogOpen] = useState(false)
  const [relayViewOpen, setRelayViewOpen] = useState(initialRelayViewOpen)
  const [relayViewTargetPeer, setRelayViewTargetPeer] = useState<string | null>(() => target.peer)
  const [probeState, setProbeState] = useState<ProbeState>({ status: 'idle' })
  const [retrying, setRetrying] = useState(false)
  const [switching, setSwitching] = useState(false)
  const [switchError, setSwitchError] = useState('')
  const mutation = useRef(0)
  const switchingRef = useRef(false)
  const dialogOpener = useRef<HTMLElement | null>(null)

  const refreshInventory = useCallback(async () => {
    const rev = mutation.current
    try {
      const info = await local<PeerInventory>()
      if (mutation.current === rev) setInventory(info)
    } catch {
      /* Hosts without peer have no device switcher. */
    }
  }, [])

  const openDialog = useCallback((opener?: HTMLElement | null) => {
    dialogOpener.current = opener ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null)
    setSwitchError('')
    setDialogOpen(true)
  }, [])

  const closeDialog = useCallback(() => {
    setDialogOpen(false)
    const opener = dialogOpener.current
    dialogOpener.current = null
    if (opener !== null && opener.isConnected) {
      queueMicrotask(() => {
        opener.focus()
      })
    }
  }, [])

  const openRelayView = useCallback((peerId?: string | null) => {
    setDialogOpen(false)
    if (peerId !== undefined) {
      setRelayViewTargetPeer(peerId)
    } else {
      setRelayViewTargetPeer(target.peer)
    }
    setRelayViewOpen(true)
    syncRelayViewUrl(true)
  }, [])

  const closeRelayView = useCallback(() => {
    setRelayViewOpen(false)
    syncRelayViewUrl(false)
  }, [])

  const clearSwitchError = useCallback(() => {
    setSwitchError('')
  }, [])

  const beginAction = useCallback(() => {
    mutation.current += 1
    return mutation.current
  }, [])

  const isCurrentAction = useCallback((rev: number) => mutation.current === rev, [])

  const commitInventory = useCallback((rev: number, next: PeerInventory) => {
    if (mutation.current !== rev) return
    mutation.current += 1
    setInventory(next)
  }, [])

  const invalidateActions = useCallback(() => {
    mutation.current += 1
  }, [])

  const switchDevice = useCallback(async (id: string) => {
    if (switchingRef.current) return
    setSwitchError('')
    if (!id) {
      window.location.assign('/')
      return
    }
    switchingRef.current = true
    setSwitching(true)
    try {
      await local('/' + id + '/status')
      window.location.assign('/?peer=' + id)
    } catch (error) {
      setSwitchError(error instanceof Error ? error.message : '目标设备不可达')
    } finally {
      switchingRef.current = false
      setSwitching(false)
    }
  }, [])

  // One initial inventory read; poll while the feature is on or a panel is open.
  useEffect(() => {
    void refreshInventory()
  }, [refreshInventory])

  const hasInventory = inventory !== undefined
  useEffect(() => {
    if (!hasInventory) return
    document.documentElement.dataset.peerAvailable = 'true'
    return () => {
      delete document.documentElement.dataset.peerAvailable
    }
  }, [hasInventory])

  useEffect(() => {
    const show = () => openDialog()
    const showRelays = () => openRelayView()
    window.addEventListener('mink:devices', show)
    window.addEventListener('mink:relays', showRelays)
    return () => {
      window.removeEventListener('mink:devices', show)
      window.removeEventListener('mink:relays', showRelays)
    }
  }, [openDialog, openRelayView])

  const discovery = inventory?.settings.discovery === true
  const enabled = inventory?.settings.enabled === true

  useEffect(() => {
    if (dialogOpen) void refreshInventory()
  }, [dialogOpen, refreshInventory])

  useEffect(() => {
    if (!dialogOpen && !discovery && !enabled) return
    const tick = () => {
      if (document.visibilityState === 'hidden') return
      void refreshInventory()
    }
    const onVisible = () => {
      if (document.visibilityState === 'visible') void refreshInventory()
    }
    const timer = window.setInterval(tick, dialogOpen ? 1000 : 4000)
    document.addEventListener('visibilitychange', onVisible)
    return () => {
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisible)
    }
  }, [dialogOpen, discovery, enabled, refreshInventory])

  const probeKind = probeState.status === 'ok' ? probeState.route?.kind : undefined
  const routePolicy = inventory?.settings.route_policy
  const prevRouteKindRef = useRef<PeerRoute['kind'] | undefined>(undefined)
  const prevStatusRef = useRef<'idle' | 'ok' | 'error'>('idle')
  const probeStoppedRef = useRef(false)

  const runProbe = useCallback(() => {
    if (!target.peer || probeStoppedRef.current) return
    void target
      .probe()
      .then((route) => {
        if (probeStoppedRef.current) return
        const prevKind = prevRouteKindRef.current
        const wasError = prevStatusRef.current === 'error'
        prevStatusRef.current = 'ok'
        prevRouteKindRef.current = route?.kind
        if (wasError || (prevKind === 'relay' && route?.kind === 'lan_direct')) {
          window.dispatchEvent(
            new CustomEvent('mink:peer-route-upgraded', {
              detail: { peer: target.peer, route },
            }),
          )
        }
        if (wasError) {
          window.dispatchEvent(
            new CustomEvent('mink:peer-reconnected', {
              detail: { peer: target.peer },
            }),
          )
        }
        setProbeState({ status: 'ok', route })
        setRetrying(false)
      })
      .catch((error: Error) => {
        if (probeStoppedRef.current) return
        const denied = error instanceof AccessDenied
        const restarted = denied && error.message.includes('重启')
        prevStatusRef.current = 'error'
        setProbeState({ status: 'error', message: error.message, denied, restarted })
        setRetrying(false)
        if (denied) {
          probeStoppedRef.current = true
        }
      })
  }, [])

  const retryProbe = useCallback(() => {
    if (!target.peer) return
    if (probeState.status === 'error' && probeState.restarted) {
      window.location.reload()
      return
    }
    probeStoppedRef.current = false
    setRetrying(true)
    runProbe()
  }, [probeState, runProbe])

  // Remote target route: probe on mount, online, and visibility return.
  useEffect(() => {
    if (!target.peer) {
      prevRouteKindRef.current = undefined
      prevStatusRef.current = 'idle'
      probeStoppedRef.current = false
      setRetrying(false)
      setProbeState({ status: 'idle' })
      return
    }
    probeStoppedRef.current = false
    const onVisible = () => {
      if (document.visibilityState === 'visible') runProbe()
    }
    runProbe()
    window.addEventListener('online', runProbe)
    document.addEventListener('visibilitychange', onVisible)
    return () => {
      probeStoppedRef.current = true
      window.removeEventListener('online', runProbe)
      document.removeEventListener('visibilitychange', onVisible)
    }
  }, [runProbe])

  // Adaptive polling interval: 8s while on relay (with auto/lan fallback), 15s otherwise.
  useEffect(() => {
    if (!target.peer) return
    const intervalMs = probeKind === 'relay' && routePolicy !== 'relay_only' ? 8000 : 15000
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'hidden') return
      runProbe()
    }, intervalMs)
    return () => {
      window.clearInterval(timer)
    }
  }, [probeKind, routePolicy, runProbe])

  const targetPeer = target.peer
  const targetAlias = targetPeer === null
    ? '本机'
    : (inventory?.settings.peers[targetPeer]?.alias ?? '已解除配对')
  const connection = probeConnection(probeState)

  const value = useMemo<PeerUiValue>(() => ({
    inventory,
    targetPeer,
    targetAlias,
    connection,
    retrying,
    retryProbe,
    dialogOpen,
    openDialog,
    closeDialog,
    relayViewOpen,
    relayViewTargetPeer,
    openRelayView,
    closeRelayView,
    setRelayViewTargetPeer,
    refreshInventory,
    beginAction,
    isCurrentAction,
    commitInventory,
    invalidateActions,
    switching,
    switchError,
    clearSwitchError,
    switchDevice,
  }), [
    inventory,
    targetPeer,
    targetAlias,
    connection,
    retrying,
    retryProbe,
    dialogOpen,
    openDialog,
    closeDialog,
    relayViewOpen,
    relayViewTargetPeer,
    openRelayView,
    closeRelayView,
    refreshInventory,
    beginAction,
    isCurrentAction,
    commitInventory,
    invalidateActions,
    switching,
    switchError,
    clearSwitchError,
    switchDevice,
  ])

  return <PeerUiContext.Provider value={value}>{children}</PeerUiContext.Provider>
}
