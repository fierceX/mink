import { describe, expect, it } from 'vitest'
import { projectionOf } from './projections.ts'

const committed = {
  type: 'context_projection',
  trigger: 'model_tool',
  outcome: 'committed',
  view_generation: 3,
  before_tokens: 128000,
  after_tokens: 41000,
  omitted_ranges: [[1, 12]],
  curator_session_id: 'sub-1',
  duration_ms: 4200,
  detail: 'ok',
  after_conversation_seq: 7,
  stream_sequence: 21,
}

describe('projectionOf', () => {
  it('reads a committed projection with its conversation position', () => {
    expect(projectionOf(committed)).toEqual({
      id: '3:model_tool:128000:41000:sub-1',
      viewGeneration: 3,
      trigger: 'model_tool',
      beforeTokens: 128000,
      afterTokens: 41000,
      omittedRanges: [[1, 12]],
      curatorSessionId: 'sub-1',
      durationMs: 4200,
      detail: 'ok',
      afterConversationSeq: 7,
    })
  })

  it('ignores a projection that did not commit and every other event', () => {
    expect(projectionOf({ ...committed, outcome: 'unchanged' })).toBeNull()
    expect(projectionOf({ type: 'text', content: 'x' })).toBeNull()
    expect(projectionOf({ ...committed, view_generation: 'nope' })).toBeNull()
  })

  it('drops malformed omitted ranges and defaults a missing position to the head', () => {
    const { after_conversation_seq: _position, ...rest } = committed
    const record = projectionOf({ ...rest, omitted_ranges: [[1, 12], [3], 'x'] })
    expect(record?.omittedRanges).toEqual([[1, 12]])
    expect(record?.afterConversationSeq).toBe(0)
  })
})
