import { describe, expect, it } from 'vitest'
import { findTurnKey } from './locateTurn.ts'
import { projectTurns } from './transcriptProjection.ts'
import type { TranscriptItem } from './types.ts'

const items: TranscriptItem[] = [
  { kind: 'user', text: '把工作台重建起来', key: 'input:1' },
  { kind: 'text', text: '好。', key: 'message:2:0' },
  { kind: 'user', text: '再补上轨迹视图', key: 'input:3' },
  { kind: 'text', text: '好。', key: 'message:4:0' },
]
const turns = projectTurns(items)

describe('findTurnKey', () => {
  it('matches the turn whose user text opens with the trace preview', () => {
    expect(findTurnKey(turns, { turnIndex: 1, promptPreview: '再补上轨迹视图', internal: false })).toBe('input:3')
  })

  it('falls back to the trace numbering when no preview matches', () => {
    expect(findTurnKey(turns, { turnIndex: 2, promptPreview: '', internal: false })).toBe('input:3')
    expect(findTurnKey(turns, { turnIndex: 9, promptPreview: '', internal: false })).toBeUndefined()
  })

  it('has no row to jump to for an internal turn', () => {
    expect(findTurnKey(turns, { turnIndex: 1, promptPreview: '把工作台重建起来', internal: true })).toBeUndefined()
  })

  it('picks the nearest of several turns that open with the same preview', () => {
    const repeated = projectTurns([
      { kind: 'user', text: '继续', key: 'input:1' },
      { kind: 'text', text: '好。', key: 'message:2:0' },
      { kind: 'user', text: '好的', key: 'input:3' },
      { kind: 'text', text: '好。', key: 'message:4:0' },
      { kind: 'user', text: '继续', key: 'input:5' },
      { kind: 'text', text: '好。', key: 'message:6:0' },
      { kind: 'user', text: '继续', key: 'input:7' },
    ])
    // The trace numbers turns with its own count, so the target's index is the
    // only thing that tells three identical prompts apart.
    expect(findTurnKey(repeated, { turnIndex: 1, promptPreview: '继续', internal: false })).toBe('input:1')
    expect(findTurnKey(repeated, { turnIndex: 3, promptPreview: '继续', internal: false })).toBe('input:5')
    expect(findTurnKey(repeated, { turnIndex: 4, promptPreview: '继续', internal: false })).toBe('input:7')
  })

  it('refuses index fallback when older turns remain unloaded', () => {
    expect(
      findTurnKey(turns, { turnIndex: 1, promptPreview: '更早的提问', internal: false }, true),
    ).toBeUndefined()
    expect(
      findTurnKey(turns, { turnIndex: 1, promptPreview: '再补上轨迹视图', internal: false }, true),
    ).toBe('input:3')
  })
})
