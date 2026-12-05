/**
 * The server's read-only trace of one session tree, as the web receives it.
 *
 * The payload is a mapping the server builds from `mink-trace`'s graph, so the
 * browser never learns the crate's model. Tool input and output are not in it.
 */

/** One span of a turn's waterfall; percentages are relative to the turn. */
export interface TraceSpan {
  id: string
  parent_id: string | null
  kind: string
  label: string
  start_pct: number
  width_pct: number
  duration_ms: number
  status: string
  depth: number
  /** `observed` for a measured interval, `estimated` for an interpolated one. */
  timing_source: string
  meta: Record<string, unknown>
}

/** One turn of the conversation, with its spans in waterfall order. */
export interface TraceTurn {
  /** One-based, as the workbench numbers turns. */
  turn_index: number
  prompt_preview: string
  duration_ms: number
  status: string
  /** An engine-internal turn: it has no row in the transcript. */
  internal: boolean
  tool_calls: number
  tool_errors: number
  cache_hit_rate: number | null
  projection_generation: number | null
  projection_delta_pct: number | null
  spans: TraceSpan[]
}

/** The whole tree's counters. */
export interface TraceSummary {
  duration_ms: number
  sessions: number
  turns: number
  llm_calls: number
  tool_calls: number
  ptc_calls: number
  compactions: number
  subagents: number
  errors: number
  estimated_spans: number
  input_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  output_tokens: number
  cache_hit_rate: number | null
}

export interface TracePayload {
  session_id: string
  summary: TraceSummary
  turns: TraceTurn[]
}

/** Wording for one span kind, as the trace crate reports it. */
const SPAN_KIND: Record<string, string> = {
  session: '会话',
  turn: '轮次',
  llm_request: '模型请求',
  tool_call: '工具调用',
  ptc_call: 'PTC 调用',
  compaction: '上下文压缩',
  sub_agent: '子代理',
}

/**
 * Name one span kind in the workbench's words.
 * @param kind - the kind as the trace reports it.
 * @returns the wording, or the kind itself when it is unknown.
 */
export function spanKindLabel(kind: string): string {
  return SPAN_KIND[kind] ?? kind
}

/**
 * Whether an interval was interpolated rather than measured.
 * @param span - the span to read.
 * @returns true for an estimated interval.
 */
export function isEstimated(span: TraceSpan): boolean {
  return span.timing_source !== 'observed'
}

/**
 * Format one duration for a waterfall row.
 * @param ms - the duration in milliseconds.
 * @returns `340ms`, `1.2s` or `1m 05s`.
 */
export function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return '—'
  if (ms < 1000) return `${Math.round(ms)}ms`
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`
  const minutes = Math.floor(ms / 60_000)
  const seconds = Math.round((ms % 60_000) / 1000)
  return `${minutes}m ${String(seconds).padStart(2, '0')}s`
}

/**
 * Format a 0..1 ratio as a whole percentage.
 * @param ratio - the ratio, or null when nothing was measured.
 * @returns `97%`, or an em dash for null.
 */
export function formatRatio(ratio: number | null): string {
  return ratio === null || !Number.isFinite(ratio) ? '—' : `${Math.floor(ratio * 100)}%`
}
