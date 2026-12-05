import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { resetSubAgentExpansion } from '../../data/subAgentExpansion.ts'
import type { SubAgentItem } from '../../data/types.ts'
import { SubAgentRow } from './SubAgentRow.tsx'

afterEach(() => {
  cleanup()
  resetSubAgentExpansion()
})

const ITEM: SubAgentItem = {
  kind: 'sub_agent',
  sessionId: 'abc12345def',
  status: 'ok',
  label: 'review diff',
  stopReason: 'completed',
  thinking: '先看调用点。',
  text: '没有回归。',
  inTokens: 1200,
  outTokens: 300,
}

describe('SubAgentRow', () => {
  it('reads the child, its status and its tokens while collapsed', () => {
    render(<SubAgentRow item={ITEM} />)
    expect(screen.getByText('子代理 · review diff')).toBeDefined()
    expect(screen.getByText('完成')).toBeDefined()
    expect(screen.getByText(/输入 1.2k · 输出 300/)).toBeDefined()
    expect(screen.queryByText('没有回归。')).toBeNull()
  })

  it('opens into the child reasoning and reply', () => {
    render(<SubAgentRow item={ITEM} />)
    fireEvent.click(screen.getByText('子代理 · review diff'))
    expect(screen.getByText('先看调用点。')).toBeDefined()
    expect(screen.getByText('没有回归。')).toBeDefined()
  })

  it('shares its expansion with every other row of the same child', () => {
    render(
      <>
        <SubAgentRow item={ITEM} />
        <SubAgentRow item={ITEM} />
      </>,
    )
    fireEvent.click(screen.getAllByText('子代理 · review diff')[0]!)
    expect(screen.getAllByText('没有回归。')).toHaveLength(2)
  })

  it('keeps a running child unopened until it has something to show', () => {
    render(<SubAgentRow item={{ ...ITEM, status: 'running', thinking: '', text: '' }} />)
    // The running row shimmers, so its text is drawn twice (the decorative copy
    // is hidden from assistive technology).
    expect(screen.getAllByText('运行中').length).toBeGreaterThan(0)
    expect(screen.queryByRole('button', { name: /子代理/ })).toBeNull()
  })
})
