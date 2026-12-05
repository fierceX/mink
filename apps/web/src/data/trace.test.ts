import { describe, expect, it } from 'vitest'
import { formatDuration, formatRatio, isEstimated, spanKindLabel, type TraceSpan } from './trace.ts'

const span = (over: Partial<TraceSpan> = {}): TraceSpan => ({
  id: 's1',
  parent_id: null,
  kind: 'tool_call',
  label: 'Bash',
  start_pct: 0,
  width_pct: 50,
  duration_ms: 120,
  status: 'ok',
  depth: 0,
  timing_source: 'observed',
  meta: {},
  ...over,
})

describe('trace readings', () => {
  it('names the span kinds the crate reports and leaves unknown ones as written', () => {
    expect(spanKindLabel('llm_request')).toBe('模型请求')
    expect(spanKindLabel('compaction')).toBe('上下文压缩')
    expect(spanKindLabel('mystery')).toBe('mystery')
  })

  it('treats only a measured interval as observed', () => {
    expect(isEstimated(span())).toBe(false)
    expect(isEstimated(span({ timing_source: 'estimated' }))).toBe(true)
  })

  it('formats durations at the scale a reader compares them', () => {
    expect(formatDuration(340)).toBe('340ms')
    expect(formatDuration(1500)).toBe('1.5s')
    expect(formatDuration(65_000)).toBe('1m 05s')
    expect(formatDuration(Number.NaN)).toBe('—')
  })

  it('formats a cache ratio and shows an em dash for an unmeasured one', () => {
    expect(formatRatio(0.978)).toBe('97%')
    expect(formatRatio(null)).toBe('—')
  })
})
