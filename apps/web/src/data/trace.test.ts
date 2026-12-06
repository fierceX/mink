import { describe, expect, it } from 'vitest'
import {
  formatDuration, formatHit, formatRatio, isEstimated, spanKindLabel, spanTree, tokenUsage, toolReading,
  type TraceSpan,
} from './trace.ts'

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

describe('span tree', () => {
  it('nests a call under its parent and orders siblings by start', () => {
    const spans = [
      span({ id: 'b', parent_id: 'a', label: 'later child', start_pct: 40, duration_ms: 100 }),
      span({ id: 'a', parent_id: 'turn', label: 'RunCode', start_pct: 10, duration_ms: 900 }),
      span({ id: 'c', parent_id: 'a', label: 'earlier child', start_pct: 20, duration_ms: 50 }),
      span({ id: 'd', parent_id: 'turn', label: 'SelectProjection', start_pct: 5, duration_ms: 30 }),
    ]
    expect(spanTree(spans).map(node => [node.span.id, node.depth])).toEqual([
      ['d', 0], ['a', 0], ['c', 1], ['b', 1],
    ])
  })

  it('breaks a start tie by the longer call first', () => {
    const spans = [
      span({ id: 'short', parent_id: 'turn', start_pct: 10, duration_ms: 20 }),
      span({ id: 'long', parent_id: 'turn', start_pct: 10, duration_ms: 200 }),
    ]
    expect(spanTree(spans).map(node => node.span.id)).toEqual(['long', 'short'])
  })

  it('keeps a span whose parent is not in the turn at the root', () => {
    const spans = [
      span({ id: 'orphan', parent_id: 'other-session-span', start_pct: 1 }),
      span({ id: 'child', parent_id: 'orphan', start_pct: 2 }),
    ]
    expect(spanTree(spans).map(node => [node.span.id, node.depth])).toEqual([['orphan', 0], ['child', 1]])
  })
})

describe('token readings', () => {
  it('reads one request and its cache hit', () => {
    const usage = tokenUsage(span({
      kind: 'llm_request',
      meta: { input_tokens: 100, cache_read_tokens: 900, cache_creation_tokens: 0, output_tokens: 50 },
    }))
    expect(usage).toEqual({ input: 100, output: 50, cacheRead: 900, cacheCreation: 0, hit: 0.9 })
  })

  it('has no reading without output tokens', () => {
    expect(tokenUsage(span({ kind: 'llm_request', meta: { input_tokens: 10 } }))).toBeUndefined()
  })

  it('shows one decimal, and an em dash for an unmeasured hit', () => {
    expect(formatHit(0.9)).toBe('90.0%')
    expect(formatHit(null)).toBe('—')
  })
})

describe('tool readings', () => {
  it('names a failed tool and its exit code', () => {
    const reading = toolReading(span({ meta: { tool_status: { state: 'failed', reason: 'boom' }, exit_code: 2 } }))
    expect(reading?.label).toBe('退出码 2 · 失败')
    expect(reading?.title).toBe('boom')
  })

  it('says nothing for a succeeded tool', () => {
    expect(toolReading(span({ meta: { tool_status: { state: 'succeeded' }, exit_code: 0 } }))).toBeUndefined()
  })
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
    expect(formatDuration(999.6)).toBe('1.0s')
    expect(formatDuration(1500)).toBe('1.5s')
    expect(formatDuration(59_960)).toBe('1m 00s')
    expect(formatDuration(65_000)).toBe('1m 05s')
    expect(formatDuration(119_600)).toBe('2m 00s')
    expect(formatDuration(Number.NaN)).toBe('—')
  })

  it('formats a cache ratio and shows an em dash for an unmeasured one', () => {
    expect(formatRatio(0.978)).toBe('97%')
    expect(formatRatio(null)).toBe('—')
  })
})
