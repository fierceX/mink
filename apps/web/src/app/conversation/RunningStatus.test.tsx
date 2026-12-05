import { act, cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { RunningStatus } from './RunningStatus.tsx'

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('RunningStatus', () => {
  it('names the work state and carries the Mink mark instead of an image', () => {
    const { container } = render(<RunningStatus workState="thinking" />)
    // The wording shimmers, so it is drawn twice; the live region holds one copy.
    expect(screen.getByRole('status').textContent).toContain('思考中')
    expect(screen.getAllByText('思考中').length).toBeGreaterThan(0)
    expect(container.querySelector('[data-mink-running-mark]')).not.toBeNull()
    expect(container.querySelector('img')).toBeNull()
  })

  it('falls back to a neutral wording for a state it does not know', () => {
    render(<RunningStatus workState="weird" />)
    expect(screen.getByRole('status').textContent).toContain('运行中')
  })

  it('counts the seconds the turn has been running', async () => {
    vi.useFakeTimers()
    render(<RunningStatus workState="tool" />)
    expect(screen.getByText('0s')).toBeDefined()
    await act(async () => { vi.advanceTimersByTime(3000) })
    expect(screen.getByText('3s')).toBeDefined()
  })
})
