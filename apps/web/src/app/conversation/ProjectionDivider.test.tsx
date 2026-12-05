import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { ProjectionItem } from '../../data/types.ts'
import { ProjectionDivider } from './ProjectionDivider.tsx'

afterEach(cleanup)

const ITEM: ProjectionItem = {
  kind: 'projection',
  key: 'projection:2:model_tool:90000:30000:',
  id: '2:model_tool:90000:30000:',
  viewGeneration: 2,
  trigger: 'model_tool',
  beforeTokens: 90000,
  afterTokens: 30000,
  omittedRanges: [],
  afterConversationSeq: 1,
}

describe('ProjectionDivider', () => {
  it('reads the generation, the token drop and the saved share', () => {
    render(<ProjectionDivider item={ITEM} />)
    expect(screen.getByText('gen 2')).toBeDefined()
    expect(screen.getByText('90k → 30k')).toBeDefined()
    expect(screen.getByText('−67%')).toBeDefined()
  })

  it('offers the trace entry only when a handler is wired', () => {
    const { rerender } = render(<ProjectionDivider item={ITEM} />)
    expect(screen.queryByRole('button', { name: '在轨迹中查看' })).toBeNull()
    const opened: string[] = []
    rerender(<ProjectionDivider item={ITEM} onOpenTrace={item => { opened.push(item.id) }} />)
    fireEvent.click(screen.getByRole('button', { name: '在轨迹中查看' }))
    expect(opened).toEqual([ITEM.id])
  })

  it('leaves the share out when the projection saved nothing', () => {
    render(<ProjectionDivider item={{ ...ITEM, afterTokens: ITEM.beforeTokens }} />)
    expect(screen.queryByText(/−\d+%/)).toBeNull()
  })
})
