import { useEffect } from 'react'
import type { SessionSummary } from '../data/api.ts'
import type { SessionConnection } from '../data/useSessionView.ts'
import { sessionTitle } from './sidebar/SessionBrowser.tsx'

/** Whether the keystroke belongs to a field the reader is typing in. */
function isEditable(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false
  return target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName)
}

export function useWorkbenchLifecycle({
  current,
  composingName,
  connection,
  running,
  refreshCatalog,
  checkVersion,
  reconnect,
  stop,
  toggleSidebar,
  toggleDetails,
  openPalette,
}: {
  current: SessionSummary | undefined
  composingName: string | undefined
  connection: SessionConnection
  running: boolean
  refreshCatalog: () => Promise<unknown>
  checkVersion: () => void
  reconnect: () => void
  stop: () => void
  toggleSidebar: () => void
  /** Show or hide the detail panel (nothing to show without a session). */
  toggleDetails: () => void
  /** Open the command palette. */
  openPalette: () => void
}): void {
  // Sync document title to the active conversation or compose draft.
  useEffect(() => {
    if (current !== undefined) {
      document.title = `${sessionTitle(current)} — Mink`
    } else if (composingName !== undefined) {
      document.title = `新对话 (${composingName}) — Mink`
    } else {
      document.title = 'Mink'
    }
  }, [current, composingName])

  // Global workbench shortcuts: Cmd/Ctrl+B toggles the sidebar, Cmd/Ctrl+J the
  // detail panel, Cmd/Ctrl+K (or a bare `/` outside a text field) opens the
  // command palette, Cmd/Ctrl+. interrupts.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.isComposing || event.defaultPrevented) return
      const mod = event.metaKey || event.ctrlKey
      if (!mod && !event.altKey && event.key === '/' && !isEditable(event.target)) {
        event.preventDefault()
        openPalette()
        return
      }
      if (!mod || event.altKey) return
      if (!event.shiftKey && event.key.toLowerCase() === 'b') {
        event.preventDefault()
        toggleSidebar()
        return
      }
      if (!event.shiftKey && event.key.toLowerCase() === 'j') {
        event.preventDefault()
        toggleDetails()
        return
      }
      if (!event.shiftKey && event.key.toLowerCase() === 'k') {
        event.preventDefault()
        openPalette()
        return
      }
      if (event.key === '.' && running) {
        event.preventDefault()
        stop()
      }
    }
    window.addEventListener('keydown', onKeyDown)
    return () => { window.removeEventListener('keydown', onKeyDown) }
  }, [running, stop, toggleSidebar, toggleDetails, openPalette])

  // Reconnect on the events that say the network or the tab is back.
  useEffect(() => {
    const syncConnection = (): void => {
      checkVersion()
      if (current !== undefined && ['disconnected', 'offline', 'closed', 'failed'].includes(connection)) {
        reconnect()
      }
    }
    const onOnline = (): void => {
      void refreshCatalog()
      syncConnection()
    }
    const onVisibility = (): void => {
      if (document.visibilityState === 'visible') syncConnection()
    }
    window.addEventListener('online', onOnline)
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      window.removeEventListener('online', onOnline)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [checkVersion, current, refreshCatalog, connection, reconnect])
}
