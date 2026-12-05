/**
 * Which sub-agent rows are open, shared by the chat stream and the output tab:
 * one child is one disclosure, whichever surface the reader opens it from.
 *
 * The store is keyed by the child's session id, so the two surfaces never
 * disagree and no state has to be threaded through the shell.
 */

import { useCallback, useSyncExternalStore } from 'react'

const expanded = new Set<string>()
const listeners = new Set<() => void>()

function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function notify(): void {
  for (const listener of [...listeners]) listener()
}

/**
 * Open or close one child's rows on every surface.
 * @param sessionId - the child session the row draws.
 */
export function toggleSubAgent(sessionId: string): void {
  if (expanded.has(sessionId)) expanded.delete(sessionId)
  else expanded.add(sessionId)
  notify()
}

/**
 * Whether one child's rows are open.
 * @param sessionId - the child session the row draws.
 * @returns true while the child is open.
 */
export function isSubAgentExpanded(sessionId: string): boolean {
  return expanded.has(sessionId)
}

/** Close every child; a test starts from a known state. */
export function resetSubAgentExpansion(): void {
  expanded.clear()
  notify()
}

/**
 * Subscribe one row to its child's shared expansion.
 * @param sessionId - the child session the row draws.
 * @returns whether the child is open, and the toggle that opens or closes it.
 */
export function useSubAgentExpanded(sessionId: string): [boolean, () => void] {
  const open = useSyncExternalStore(subscribe, () => expanded.has(sessionId), () => false)
  const toggle = useCallback(() => {
    toggleSubAgent(sessionId)
  }, [sessionId])
  return [open, toggle]
}
