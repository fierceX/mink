/**
 * Hardware back: the surfaces that can step aside, newest first.
 *
 * A `mink-back` press is offered to the registered handlers from the most
 * recently registered to the oldest; the first one that reports it closed
 * something consumes the press. The shell's own steps (dialogs, drawer, right
 * panel, then leaving the app) run only when nothing else took it, so an
 * overlay that opened last is also the first to close.
 */

import { useEffect, useRef } from 'react'

/** Closes one surface; true when it had something to close. */
export type BackHandler = () => boolean

const handlers: BackHandler[] = []

/**
 * Register one back handler until the returned function runs.
 * @param handler - closes one surface and reports whether it closed anything.
 * @returns the unregister function.
 */
export function pushBackHandler(handler: BackHandler): () => void {
  handlers.push(handler)
  return () => {
    const at = handlers.lastIndexOf(handler)
    if (at >= 0) handlers.splice(at, 1)
  }
}

/**
 * Offer one back press to the registered handlers, newest first.
 * @returns true when a handler consumed it.
 */
export function runBackHandlers(): boolean {
  for (let index = handlers.length - 1; index >= 0; index -= 1) {
    if (handlers[index]!()) return true
  }
  return false
}

/**
 * Keep one surface's back handler registered while it has something to close.
 * @param handler - the handler, or undefined while the surface has nothing open.
 */
export function useBackHandler(handler: BackHandler | undefined): void {
  const latest = useRef(handler)
  latest.current = handler
  const registered = handler !== undefined
  useEffect(() => {
    if (!registered) return
    return pushBackHandler(() => latest.current?.() ?? false)
  }, [registered])
}
