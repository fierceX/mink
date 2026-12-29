/**
 * Local + cross-device notification client, multi-tab BroadcastChannel
 * coordination, and browser Notification API integration.
 *
 * Always talks to the *local* mink-server (`/api/notifications*`), even when
 * the active tab is viewing a remote peer (`?peer=...`), because the local
 * server's NotificationHub aggregates both local and remote peer events over
 * a single shared peer stream.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { nativeBridge } from './native.ts'
import { target as workspaceTarget } from './target.ts'

export type NotificationKind =
  | 'turn_completed'
  | 'turn_failed'
  | 'goal_needs_review'
  | 'goal_completed'
  | 'goal_failed'
  | 'peer_pair_pending'

export interface NotificationEvent {
  id: string
  ts: number
  kind: NotificationKind
  title: string
  body: string
  session_id?: string
  project_key?: string
  source_peer_id?: string
  source_peer_name?: string
}

export type BrowserNotificationPermission = 'granted' | 'denied' | 'default' | 'unsupported'

const READ_STORAGE_KEY = 'mink.notifications.readIds'
const DISMISSED_STORAGE_KEY = 'mink.notifications.dismissedIds'
const CLAIMED_STORAGE_KEY = 'mink.notifications.claimedIds'
const CHANNEL_NAME = 'mink-notifications-v1'
const MAX_STORED_IDS = 200
const MAX_LIST_ITEMS = 80
const FOCUS_TTL_MS = 15_000

function loadIdSet(key: string): Set<string> {
  try {
    const raw = localStorage.getItem(key)
    if (raw === null) return new Set()
    const parsed: unknown = JSON.parse(raw)
    if (!Array.isArray(parsed)) return new Set()
    return new Set(parsed.filter((v): v is string => typeof v === 'string'))
  } catch {
    return new Set()
  }
}

function saveIdSet(key: string, set: Set<string>): void {
  try {
    const list = [...set]
    const trimmed = list.length > MAX_STORED_IDS ? list.slice(list.length - MAX_STORED_IDS) : list
    localStorage.setItem(key, JSON.stringify(trimmed))
  } catch {
    // Ignore private-mode / quota errors.
  }
}

/** Current browser Notification API permission state. */
export function getBrowserNotificationPermission(): BrowserNotificationPermission {
  if (typeof window === 'undefined' || typeof Notification === 'undefined') return 'unsupported'
  return Notification.permission
}

/** Request browser notification permission in response to an explicit user gesture. */
export async function requestBrowserNotificationPermission(): Promise<BrowserNotificationPermission> {
  if (typeof window === 'undefined' || typeof Notification === 'undefined') return 'unsupported'
  try {
    return await Notification.requestPermission()
  } catch {
    return Notification.permission
  }
}

/** Build the deep-link URL that opens the notification's peer and conversation. */
export function notificationTargetUrl(event: NotificationEvent): string | undefined {
  if (event.session_id === undefined || event.session_id === '') return undefined
  const params = new URLSearchParams()
  if (event.source_peer_id !== undefined && event.source_peer_id !== '') {
    params.set('peer', event.source_peer_id)
  }
  params.set('session', event.session_id)
  if (event.project_key !== undefined && event.project_key !== '') {
    params.set('project', event.project_key)
  }
  return `/?${params.toString()}`
}

/** Human-readable category label for one notification kind. */
export function notificationKindLabel(kind: NotificationKind): string {
  switch (kind) {
    case 'turn_completed': return '对话完成'
    case 'turn_failed': return '对话失败'
    case 'goal_needs_review': return '目标待处理'
    case 'goal_completed': return '目标完成'
    case 'goal_failed': return '目标失败'
    case 'peer_pair_pending': return '配对请求'
  }
}

/** Fetch recent notifications directly from the local mink-server. */
export async function fetchLocalNotifications(since?: string, limit = 50): Promise<NotificationEvent[]> {
  const params = new URLSearchParams({ limit: String(limit) })
  if (since !== undefined && since !== '') params.set('since', since)
  const resp = await fetch(`/api/notifications?${params.toString()}`, {
    headers: { Accept: 'application/json' },
  })
  if (!resp.ok) return []
  const body = (await resp.json().catch(() => null)) as {
    code?: number
    data?: { notifications?: NotificationEvent[] }
  } | null
  if (body?.code !== 200 || !Array.isArray(body.data?.notifications)) return []
  return body.data.notifications
}

interface TabFocusRecord {
  tabId: string
  peerId: string | null
  sessionId: string | undefined
  focused: boolean
  ts: number
}

type ChannelMessage =
  | ({ type: 'focus' } & TabFocusRecord)
  | { type: 'read'; ids: string[] }
  | { type: 'dismiss'; ids: string[] }
  | { type: 'claim'; id: string; tabId: string }

function createTabId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID()
  }
  return `tab-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`
}

function tryClaimOsNotification(id: string): boolean {
  const claimed = loadIdSet(CLAIMED_STORAGE_KEY)
  if (claimed.has(id)) return false
  claimed.add(id)
  saveIdSet(CLAIMED_STORAGE_KEY, claimed)
  return true
}

export interface UseNotificationsOptions {
  currentSessionId: string | undefined
  browserEnabled: boolean
  inAppEnabled: boolean
  onNavigate: (event: NotificationEvent) => void
}

export interface NotificationsHandle {
  items: NotificationEvent[]
  unreadCount: number
  isUnread: (id: string) => boolean
  toast: NotificationEvent | undefined
  dismissToast: () => void
  markRead: (id: string) => void
  markAllRead: () => void
  clearAll: () => void
  permission: BrowserNotificationPermission
  requestPermission: () => Promise<BrowserNotificationPermission>
}

export function useNotifications({
  currentSessionId,
  browserEnabled,
  inAppEnabled,
  onNavigate,
}: UseNotificationsOptions): NotificationsHandle {
  const [items, setItems] = useState<NotificationEvent[]>([])
  const [readIds, setReadIds] = useState<Set<string>>(() => loadIdSet(READ_STORAGE_KEY))
  const [dismissedIds, setDismissedIds] = useState<Set<string>>(() => loadIdSet(DISMISSED_STORAGE_KEY))
  const [toast, setToast] = useState<NotificationEvent | undefined>(undefined)
  const [permission, setPermission] = useState<BrowserNotificationPermission>(() => getBrowserNotificationPermission())

  const tabIdRef = useRef<string>(createTabId())
  const channelRef = useRef<BroadcastChannel | null>(null)
  const otherTabsFocusRef = useRef<Map<string, TabFocusRecord>>(new Map())
  const claimedInMemoryRef = useRef<Set<string>>(new Set())
  const seenIdsRef = useRef<Set<string>>(new Set())
  const lastEventIdRef = useRef<string | undefined>(undefined)

  const latestRef = useRef({
    currentSessionId,
    browserEnabled,
    inAppEnabled,
    onNavigate,
    dismissedIds,
  })
  latestRef.current = { currentSessionId, browserEnabled, inAppEnabled, onNavigate, dismissedIds }

  const isLocalTabFocused = (): boolean => {
    if (typeof document === 'undefined') return false
    return !document.hidden && (typeof document.hasFocus !== 'function' || document.hasFocus())
  }

  const isViewedInAnyTab = useCallback((peerId: string | null, sessionId: string | undefined): boolean => {
    if (sessionId === undefined || sessionId === '') return false
    if (isLocalTabFocused() && workspaceTarget.peer === peerId && latestRef.current.currentSessionId === sessionId) {
      return true
    }
    const now = Date.now()
    for (const [key, rec] of otherTabsFocusRef.current.entries()) {
      if (now - rec.ts > FOCUS_TTL_MS) {
        otherTabsFocusRef.current.delete(key)
        continue
      }
      if (rec.focused && rec.peerId === peerId && rec.sessionId === sessionId) {
        return true
      }
    }
    return false
  }, [])

  const postChannel = useCallback((msg: ChannelMessage) => {
    try {
      channelRef.current?.postMessage(msg)
    } catch {
      // Closed or unavailable channel.
    }
  }, [])

  const markRead = useCallback((id: string) => {
    setReadIds((prev) => {
      if (prev.has(id)) return prev
      const next = new Set(prev)
      next.add(id)
      saveIdSet(READ_STORAGE_KEY, next)
      return next
    })
    postChannel({ type: 'read', ids: [id] })
  }, [postChannel])

  const markAllRead = useCallback(() => {
    setItems((currentItems) => {
      const ids = currentItems.map(item => item.id)
      if (ids.length === 0) return currentItems
      setReadIds((prev) => {
        const next = new Set(prev)
        for (const id of ids) next.add(id)
        saveIdSet(READ_STORAGE_KEY, next)
        return next
      })
      postChannel({ type: 'read', ids })
      return currentItems
    })
  }, [postChannel])

  const clearAll = useCallback(() => {
    setItems((currentItems) => {
      const ids = currentItems.map(item => item.id)
      if (ids.length > 0) {
        setDismissedIds((prev) => {
          const next = new Set(prev)
          for (const id of ids) next.add(id)
          saveIdSet(DISMISSED_STORAGE_KEY, next)
          return next
        })
        postChannel({ type: 'dismiss', ids })
      }
      return []
    })
    setToast(undefined)
  }, [postChannel])

  const requestPermission = useCallback(async (): Promise<BrowserNotificationPermission> => {
    const result = await requestBrowserNotificationPermission()
    setPermission(result)
    return result
  }, [])

  // Multi-tab BroadcastChannel: sync active focused (peerId, sessionId), read
  // state, dismissals, and OS notification claims across open tabs.
  useEffect(() => {
    if (typeof BroadcastChannel === 'undefined') return
    let channel: BroadcastChannel
    try {
      channel = new BroadcastChannel(CHANNEL_NAME)
    } catch {
      return
    }
    channelRef.current = channel
    channel.onmessage = (msgEvent: MessageEvent<ChannelMessage>) => {
      const msg = msgEvent.data
      if (msg === null || typeof msg !== 'object') return
      if (msg.type === 'focus') {
        if (msg.tabId === tabIdRef.current) return
        otherTabsFocusRef.current.set(msg.tabId, msg)
      } else if (msg.type === 'claim') {
        claimedInMemoryRef.current.add(msg.id)
      } else if (msg.type === 'read') {
        setReadIds((prev) => {
          const next = new Set(prev)
          let changed = false
          for (const id of msg.ids) {
            if (!next.has(id)) {
              next.add(id)
              changed = true
            }
          }
          return changed ? next : prev
        })
      } else if (msg.type === 'dismiss') {
        const dismissed = new Set(msg.ids)
        setDismissedIds((prev) => {
          const next = new Set(prev)
          for (const id of msg.ids) next.add(id)
          return next
        })
        setItems(prev => prev.filter(item => !dismissed.has(item.id)))
      }
    }
    return () => {
      channel.close()
      channelRef.current = null
    }
  }, [])

  // Broadcast this tab's focused view on focus/blur/visibility/session changes.
  useEffect(() => {
    const broadcastFocus = (): void => {
      postChannel({
        type: 'focus',
        tabId: tabIdRef.current,
        peerId: workspaceTarget.peer,
        sessionId: currentSessionId,
        focused: isLocalTabFocused(),
        ts: Date.now(),
      })
    }
    broadcastFocus()
    const timer = window.setInterval(broadcastFocus, 5_000)
    window.addEventListener('focus', broadcastFocus)
    window.addEventListener('blur', broadcastFocus)
    document.addEventListener('visibilitychange', broadcastFocus)
    return () => {
      window.clearInterval(timer)
      window.removeEventListener('focus', broadcastFocus)
      window.removeEventListener('blur', broadcastFocus)
      document.removeEventListener('visibilitychange', broadcastFocus)
      postChannel({
        type: 'focus',
        tabId: tabIdRef.current,
        peerId: workspaceTarget.peer,
        sessionId: undefined,
        focused: false,
        ts: Date.now(),
      })
    }
  }, [currentSessionId, postChannel])

  // Auto-mark notifications for the currently open session as read.
  useEffect(() => {
    if (currentSessionId === undefined) return
    setItems((currentItems) => {
      const matching = currentItems
        .filter(item => (item.source_peer_id ?? null) === workspaceTarget.peer && item.session_id === currentSessionId)
        .map(item => item.id)
      if (matching.length > 0) {
        setReadIds((prev) => {
          let changed = false
          const next = new Set(prev)
          for (const id of matching) {
            if (!next.has(id)) {
              next.add(id)
              changed = true
            }
          }
          if (changed) saveIdSet(READ_STORAGE_KEY, next)
          return changed ? next : prev
        })
      }
      return currentItems
    })
  }, [currentSessionId])

  const handleIncoming = useCallback((event: NotificationEvent, isBacklog: boolean) => {
    const alreadySeen = seenIdsRef.current.has(event.id)
    if (!alreadySeen) {
      seenIdsRef.current.add(event.id)
      if (seenIdsRef.current.size > MAX_STORED_IDS * 2) {
        seenIdsRef.current.clear()
        seenIdsRef.current.add(event.id)
      }
      lastEventIdRef.current = event.id
    }
    if (latestRef.current.dismissedIds.has(event.id)) return

    setItems((prev) => {
      if (prev.some(existing => existing.id === event.id)) return prev
      const next = [event, ...prev]
      return next.length > MAX_LIST_ITEMS ? next.slice(0, MAX_LIST_ITEMS) : next
    })

    if (isBacklog || alreadySeen) return

    const peerId = event.source_peer_id ?? null
    // If ANY open Mink tab is actively focused on this exact conversation,
    // stay completely silent and mark it read.
    if (isViewedInAnyTab(peerId, event.session_id)) {
      markRead(event.id)
      return
    }

    const tabVisible = typeof document !== 'undefined' && !document.hidden
    if (tabVisible && latestRef.current.inAppEnabled) {
      setToast(event)
    }

    // Native browser Notification API (skip local events inside ArkWeb where
    // HarmonyOS native notifications already handle local runs).
    const suppressForArkWeb = nativeBridge() !== undefined && event.source_peer_id === undefined
    if (
      !suppressForArkWeb
      && latestRef.current.browserEnabled
      && getBrowserNotificationPermission() === 'granted'
      && typeof Notification !== 'undefined'
    ) {
      // Slight delay on background tabs lets any visible tab or earlier claim
      // win, preventing duplicate OS chimes across multiple open tabs.
      const delayMs = tabVisible ? 0 : 60 + Math.floor(Math.random() * 60)
      window.setTimeout(() => {
        if (claimedInMemoryRef.current.has(event.id)) return
        if (isViewedInAnyTab(peerId, event.session_id)) return
        if (!tryClaimOsNotification(event.id)) return
        claimedInMemoryRef.current.add(event.id)
        postChannel({ type: 'claim', id: event.id, tabId: tabIdRef.current })
        try {
          const prefix = event.source_peer_name !== undefined && event.source_peer_name !== ''
            ? `[${event.source_peer_name}] `
            : ''
          const notif = new Notification(`${prefix}${event.title}`, {
            body: event.body,
            tag: event.id,
          })
          notif.onclick = () => {
            window.focus()
            notif.close()
            markRead(event.id)
            latestRef.current.onNavigate(event)
          }
        } catch {
          // Some restricted WebViews throw when constructing `new Notification`.
        }
      }, delayMs)
    }
  }, [isViewedInAnyTab, markRead, postChannel])

  // Initial fetch followed serially by live EventSource subscription to local
  // `/api/notifications/stream`. Serializing prevents a slow initial list fetch
  // from rolling `lastEventIdRef` backwards behind newer live SSE events; the
  // `?since=` cursor replays anything emitted during the brief gap without loss.
  useEffect(() => {
    if (typeof window === 'undefined') return
    let cancelled = false
    let source: EventSource | null = null
    let retryTimer: number | undefined
    let backoffMs = 2_000

    const connect = (): void => {
      if (cancelled || typeof EventSource === 'undefined') return
      const since = lastEventIdRef.current
      const url = since === undefined
        ? '/api/notifications/stream'
        : `/api/notifications/stream?since=${encodeURIComponent(since)}`
      source = new EventSource(url)
      source.addEventListener('notification', (raw) => {
        backoffMs = 2_000
        try {
          const parsed = JSON.parse((raw as MessageEvent<string>).data) as NotificationEvent
          if (typeof parsed?.id === 'string') {
            handleIncoming(parsed, false)
          }
        } catch {
          // Ignore malformed frame.
        }
      })
      source.onerror = () => {
        source?.close()
        source = null
        if (cancelled) return
        retryTimer = window.setTimeout(connect, backoffMs)
        backoffMs = Math.min(backoffMs * 2, 30_000)
      }
    }

    void fetchLocalNotifications(undefined, 50)
      .then((initial) => {
        if (cancelled) return
        // Initial list comes oldest -> newest from server; record newest
        // cursor and populate list newest-first without firing live banners.
        for (const ev of initial) {
          handleIncoming(ev, true)
        }
      })
      .catch(() => {})
      .finally(() => {
        if (!cancelled) connect()
      })

    return () => {
      cancelled = true
      if (retryTimer !== undefined) window.clearTimeout(retryTimer)
      source?.close()
    }
  }, [handleIncoming])

  const isUnread = useCallback((id: string) => !readIds.has(id), [readIds])
  const unreadCount = useMemo(
    () => items.reduce((count, item) => (readIds.has(item.id) ? count : count + 1), 0),
    [items, readIds],
  )

  return {
    items,
    unreadCount,
    isUnread,
    toast,
    dismissToast: useCallback(() => { setToast(undefined) }, []),
    markRead,
    markAllRead,
    clearAll,
    permission,
    requestPermission,
  }
}
