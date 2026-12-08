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
  session_spans?: TraceSpan[]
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
  const roundedMs = Math.round(ms)
  if (roundedMs < 1000) return `${roundedMs}ms`
  const tenths = Math.round(ms / 100)
  if (tenths < 600) return `${(tenths / 10).toFixed(1)}s`
  const totalSeconds = Math.round(ms / 1000)
  const minutes = Math.floor(totalSeconds / 60)
  const seconds = totalSeconds % 60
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

/** Below this hit ratio one request is read as a prefix-cache break. */
export const CACHE_WARN_RATIO = 0.8

/** One span of a turn's waterfall, with its nesting level inside that turn. */
export interface SpanNode {
  span: TraceSpan
  depth: number
}

/**
 * The turn's spans as the exported report draws them: a call followed by the
 * calls it made, siblings by start (the longest first when starts are equal),
 * each level one step deeper. A span whose parent is not in this turn is a
 * root, and a parent chain that loops still lists every span once.
 * @param spans - the turn's spans, in any order.
 * @returns the spans in tree order, each with its depth.
 */
export function spanTree(spans: readonly TraceSpan[]): SpanNode[] {
  const byId = new Map(spans.map(span => [span.id, span]))
  const children = new Map<string, TraceSpan[]>()
  const roots: TraceSpan[] = []
  for (const span of spans) {
    if (span.parent_id !== null && byId.has(span.parent_id)) {
      const list = children.get(span.parent_id)
      if (list === undefined) children.set(span.parent_id, [span])
      else list.push(span)
    } else {
      roots.push(span)
    }
  }
  const byStart = (a: TraceSpan, b: TraceSpan): number =>
    (a.start_pct !== b.start_pct ? a.start_pct - b.start_pct : b.duration_ms - a.duration_ms)
  const out: SpanNode[] = []
  const seen = new Set<string>()
  const walk = (span: TraceSpan, depth: number): void => {
    if (seen.has(span.id)) return
    seen.add(span.id)
    out.push({ span, depth })
    for (const child of [...(children.get(span.id) ?? [])].sort(byStart)) walk(child, depth + 1)
  }
  for (const root of [...roots].sort(byStart)) walk(root, 0)
  // A loop with no root would otherwise drop its spans.
  for (const span of spans) if (!seen.has(span.id)) out.push({ span, depth: 0 })
  return out
}

/** One request's token readings, as the exported report's row shows them. */
export interface TokenUsage {
  input: number
  output: number
  cacheRead: number
  cacheCreation: number
  hit: number | null
}

/**
 * Read one request's tokens: the hit ratio is cache reads over every
 * input-side token, the same reading the exported report's row gives. Without
 * output tokens there is nothing to show.
 * @param span - the span to read.
 * @returns the reading, or undefined when the span carries no output tokens.
 */
export function tokenUsage(span: TraceSpan): TokenUsage | undefined {
  const read = (key: string): number | undefined => {
    const value = span.meta[key]
    return typeof value === 'number' && Number.isFinite(value) ? value : undefined
  }
  const output = read('output_tokens')
  if (output === undefined) return undefined
  const input = read('input_tokens') ?? 0
  const cacheRead = read('cache_read_tokens') ?? 0
  const cacheCreation = read('cache_creation_tokens') ?? 0
  const denominator = input + cacheRead + cacheCreation
  return { input, output, cacheRead, cacheCreation, hit: denominator > 0 ? cacheRead / denominator : null }
}

/**
 * Format a hit ratio with one decimal, the way the report's row does.
 * @param ratio - the ratio, or null when nothing was measured.
 * @returns `90.0%`, or an em dash for null.
 */
export function formatHit(ratio: number | null): string {
  return ratio === null || !Number.isFinite(ratio) ? '—' : `${(ratio * 100).toFixed(1)}%`
}

/** Wording for the span statuses the crate reports. */
const SPAN_STATUS: Record<string, string> = { error: '错误', cancelled: '已取消' }

/**
 * Name a span status in the workbench's words.
 * @param status - the status as the trace reports it.
 * @returns the wording, or the status itself when it is unknown.
 */
export function spanStatusLabel(status: string): string {
  return SPAN_STATUS[status] ?? status
}

/** Wording for the tool states the runtime reports. */
const TOOL_STATE: Record<string, string> = { failed: '失败', blocked: '被拦截', interrupted: '已中断' }

/** One tool call's outcome, when its row is worth naming it on. */
export interface ToolReading {
  label: string
  title: string | undefined
}

/**
 * Read a tool call's outcome: a non-zero exit code and a state other than
 * success. The reason is kept for the title, never for the row itself.
 * @param span - the span to read.
 * @returns the reading, or undefined when the call simply succeeded.
 */
export function toolReading(span: TraceSpan): ToolReading | undefined {
  const parts: string[] = []
  let title: string | undefined
  const exit = span.meta['exit_code']
  if (typeof exit === 'number' && exit !== 0) parts.push(`退出码 ${exit}`)
  const status = span.meta['tool_status']
  if (typeof status === 'object' && status !== null) {
    const { state, reason } = status as { state?: unknown; reason?: unknown }
    if (typeof state === 'string' && state !== 'succeeded' && state !== 'ok') {
      parts.push(TOOL_STATE[state] ?? state)
      if (typeof reason === 'string' && reason !== '') title = reason
    }
  }
  return parts.length > 0 ? { label: parts.join(' · '), title } : undefined
}
