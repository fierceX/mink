/**
 * Session catalog state: the discovered sessions the sidebar lists and the
 * open/delete/create actions the shell calls. Deliberately small — live turn
 * state and the event stream belong to the session controller.
 */

import { useCallback, useEffect, useState } from 'react'
import { api, type SessionSummary } from './api.ts'

/**
 * 原生宿主改完会话数据后派发的事件名（ArkTS 侧 `runJavaScript` 用同一个字符串）。
 *
 * 手机上的「工作区对话删除」是原生页面，它不会重载 WebView；返回时由
 * `Index.ets` 派发这个事件，让侧边栏重新拉一次列表。
 */
export const SESSIONS_CHANGED_EVENT = 'mink:sessions-changed'

export interface SessionCatalog {
  sessions: SessionSummary[]
  error: string | undefined
  loading: boolean
  refresh: () => Promise<void>
}

/** Load the session list and keep the list action results in the same state. */
export function useSessionCatalog(): SessionCatalog {
  const [sessions, setSessions] = useState<SessionSummary[]>([])
  const [error, setError] = useState<string | undefined>(undefined)
  const [loading, setLoading] = useState(true)

  const refresh = useCallback(async () => {
    try {
      const response = await api.listSessions()
      if (response.code !== 200) throw new Error(response.message || `code ${response.code}`)
      setSessions(response.data)
      setError(undefined)
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => {
    void refresh()
  }, [refresh])

  // 原生页面（ArkTS）删完对话后不会重载页面，也不会触发现有的事件：
  // - 应用从后台回到前台时，`visibilitychange` 补一次；
  // - 从原生页面返回时，宿主派发 `SESSIONS_CHANGED_EVENT` 补一次（确定性路径，
  //   不依赖 WebView 被覆盖时是否触发可见性变化）。
  useEffect(() => {
    const onVisible = (): void => {
      if (!document.hidden) {
        void refresh()
      }
    }
    const onChanged = (): void => {
      void refresh()
    }
    document.addEventListener('visibilitychange', onVisible)
    window.addEventListener(SESSIONS_CHANGED_EVENT, onChanged)
    return () => {
      document.removeEventListener('visibilitychange', onVisible)
      window.removeEventListener(SESSIONS_CHANGED_EVENT, onChanged)
    }
  }, [refresh])

  return { sessions, error, loading, refresh }
}

/**
 * A clock that ticks on a fixed cadence, so relative timestamps in a long-lived
 * list do not freeze at the moment the page loaded.
 * @param intervalMs - tick period.
 * @returns epoch ms, refreshed on the cadence.
 */
export function useNow(intervalMs = 60_000): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const timer = window.setInterval(() => {
      setNow(Date.now())
    }, intervalMs)
    return () => {
      window.clearInterval(timer)
    }
  }, [intervalMs])
  return now
}
