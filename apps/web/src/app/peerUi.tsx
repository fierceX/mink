import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import { AccessDenied, formatPeerRouteLabel, target } from '../data/target.ts'
import type { PeerRoute } from '../data/target.ts'

export interface RelayConfigView {
  enabled: boolean
  provider: string
  allow_incoming: boolean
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
  fingerprint?: string
  digits?: string
  addr?: string | null
  route?: 'lan' | 'relay'
  role?: 'inviter' | 'joiner'
}

export interface PeerInventory {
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
  pending?: PeerPendingView | null
  nearby?: Record<string, string>
  near: Record<string, string>
  backends?: BackendStatusView[]
}

export type PeerTone = 'lan' | 'relay' | 'muted' | 'error'

export interface PeerConnection {
  label: string
  tone: PeerTone
}

export interface PeerUiValue {
  /** Latest inventory from `/api/peers`, or undefined on hosts without peer support. */
  inventory: PeerInventory | undefined
  targetPeer: string | null
  targetAlias: string
  connection: PeerConnection
  dialogOpen: boolean
  openDialog: (opener?: HTMLElement | null) => void
  closeDialog: () => void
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
  | { status: 'error'; message: string }

function probeConnection(state: ProbeState): PeerConnection {
  if (state.status === 'ok') {
    const kind = state.route?.kind
    return {
      label: formatPeerRouteLabel(state.route),
      tone: kind === 'relay' || kind === 'direct_p2p' ? 'relay' : 'lan',
    }
  }
  if (state.status === 'error') return { label: state.message, tone: 'error' }
  return { label: '连接中', tone: 'muted' }
}

/**
 * Shared peer-control state: one inventory poll and one route probe feed the
 * sidebar switcher, narrow chips and the full settings dialog.
 */
export function PeerUiProvider({ children }: { children: ReactNode }) {
  const [inventory, setInventory] = useState<PeerInventory>()
  const [dialogOpen, setDialogOpen] = useState(false)
  const [probeState, setProbeState] = useState<ProbeState>({ status: 'idle' })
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
    window.addEventListener('mink:devices', show)
    return () => {
      window.removeEventListener('mink:devices', show)
    }
  }, [openDialog])

  const discovery = inventory?.settings.discovery === true
  const enabled = inventory?.settings.enabled === true

  useEffect(() => {
    if (dialogOpen) void refreshInventory()
  }, [dialogOpen, refreshInventory])

  useEffect(() => {
    if (!dialogOpen && !discovery && !enabled) return
    const timer = window.setInterval(
      () => {
        void refreshInventory()
      },
      dialogOpen ? 1000 : 4000,
    )
    return () => {
      window.clearInterval(timer)
    }
  }, [dialogOpen, discovery, enabled, refreshInventory])

  // Remote target route: probe right away, then every 15s and when the browser
  // returns online. A denied target stops polling until the page is reloaded.
  useEffect(() => {
    if (!target.peer) {
      setProbeState({ status: 'idle' })
      return
    }
    let stopped = false
    let timer: number | undefined
    const check = () => {
      if (stopped) return
      void target
        .probe()
        .then((route) => {
          if (stopped) return
          setProbeState({ status: 'ok', route })
        })
        .catch((error: Error) => {
          if (stopped) return
          setProbeState({ status: 'error', message: error.message })
          if (error instanceof AccessDenied) {
            stopped = true
            if (timer !== undefined) window.clearInterval(timer)
          }
        })
    }
    check()
    timer = window.setInterval(check, 15000)
    window.addEventListener('online', check)
    return () => {
      stopped = true
      if (timer !== undefined) window.clearInterval(timer)
      window.removeEventListener('online', check)
    }
  }, [])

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
    dialogOpen,
    openDialog,
    closeDialog,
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
    dialogOpen,
    openDialog,
    closeDialog,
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
