import { renderHook } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { pushBackHandler, runBackHandlers, useBackHandler } from './backStack.ts'

describe('back stack', () => {
  it('offers one press to the newest handler and stops at the first that closes something', () => {
    const order: string[] = []
    const older = pushBackHandler(() => { order.push('older'); return true })
    const newer = pushBackHandler(() => { order.push('newer'); return false })
    try {
      expect(runBackHandlers()).toBe(true)
      expect(order).toEqual(['newer', 'older'])
    } finally {
      newer()
      older()
    }
    expect(runBackHandlers()).toBe(false)
  })

  it('forgets a handler that unregistered', () => {
    const off = pushBackHandler(() => true)
    off()
    off()
    expect(runBackHandlers()).toBe(false)
  })

  it('registers a surface only while it has something to close', () => {
    const { rerender, unmount } = renderHook(
      ({ open }: { open: boolean }) => useBackHandler(open ? () => true : undefined),
      { initialProps: { open: false } },
    )
    try {
      expect(runBackHandlers()).toBe(false)
      rerender({ open: true })
      expect(runBackHandlers()).toBe(true)
      rerender({ open: false })
      expect(runBackHandlers()).toBe(false)
    } finally {
      unmount()
    }
  })

  it('answers with the latest handler of a surface that stays open', () => {
    let closed = 'first'
    const { rerender, unmount } = renderHook(
      ({ target }: { target: string }) => useBackHandler(() => { closed = target; return true }),
      { initialProps: { target: 'first' } },
    )
    try {
      rerender({ target: 'second' })
      expect(runBackHandlers()).toBe(true)
      expect(closed).toBe('second')
    } finally {
      unmount()
    }
  })
})
