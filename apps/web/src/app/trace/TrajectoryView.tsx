/**
 * Trajectory view: the session tree's own trace, read from the server's
 * read-only projection. It shows the counters a reader compares runs by, then
 * one collapsible waterfall per turn with every span's kind, label, position
 * and duration. An interpolated interval is labelled as estimated; tool input
 * and output never reach this view.
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import clsx from 'clsx'
import { IconChevronDownOutlineRegular } from '../../ui/primitives/index.ts'
import { api, traceHtmlUrl, type SessionSummary } from '../../data/api.ts'
import { nativeBridge, nativeCanDownload } from '../../data/native.ts'
import { fmtK } from '../../data/fmt.ts'
import type { LocateTarget } from '../../data/locateTurn.ts'
import {
  CACHE_WARN_RATIO, formatDuration, formatHit, formatRatio, isEstimated, spanKindLabel, spanStatusLabel, spanTree,
  tokenUsage, toolReading, type TracePayload, type TraceSpan, type TraceSummary, type TraceTurn,
} from '../../data/trace.ts'
import css from './TrajectoryView.module.css'

type ReadState =
  | { status: 'loading' }
  | { status: 'ready'; payload: TracePayload }
  | { status: 'failed'; message: string }

/** One figure of the summary strip: what it counts, and the reading. */
function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className={css.stat}>
      <span className={css.statLabel}>{label}</span>
      <span className={css.statValue}>{value}</span>
    </div>
  )
}

/** The counters of the whole tree. */
function SummaryStrip({ summary }: { summary: TraceSummary }) {
  return (
    <div className={css.summary} data-trace-summary="">
      <Stat label="总耗时" value={formatDuration(summary.duration_ms)} />
      <Stat label="轮次" value={String(summary.turns)} />
      <Stat label="模型请求" value={String(summary.llm_calls)} />
      <Stat label="工具调用" value={String(summary.tool_calls)} />
      <Stat label="上下文压缩" value={String(summary.compactions)} />
      <Stat label="子代理" value={String(summary.subagents)} />
      <Stat label="错误" value={String(summary.errors)} />
      <Stat label="缓存命中" value={formatRatio(summary.cache_hit_rate)} />
      <Stat label="输入 token" value={fmtK(summary.input_tokens)} />
      <Stat label="缓存读 token" value={fmtK(summary.cache_read_tokens)} />
      <Stat label="输出 token" value={fmtK(summary.output_tokens)} />
      {summary.estimated_spans > 0 && <Stat label="估算区间" value={String(summary.estimated_spans)} />}
    </div>
  )
}

/** One span row: its kind and name, its own readings, its place in the turn, its duration. */
function SpanRow({ span, depth }: { span: TraceSpan; depth: number }) {
  const estimated = isEstimated(span)
  const usage = tokenUsage(span)
  const low = usage !== undefined && usage.hit !== null && usage.hit < CACHE_WARN_RATIO
  const tool = span.kind === 'tool_call' || span.kind === 'ptc_call' ? toolReading(span) : undefined
  return (
    <div
      className={css.wf}
      data-span-kind={span.kind}
      data-span-status={span.status}
      data-depth={depth}
      data-estimated={estimated || undefined}
    >
      <span className={css.wfLabel} style={{ paddingLeft: `${depth * 12}px` }}>
        <span className={css.wfKind}>{spanKindLabel(span.kind)}</span>
        <span className={css.wfName}>{span.label}</span>
        {usage !== undefined && (
          <span
            className={clsx(css.wfUsage, low && css.wfUsageWarn)}
            data-usage-warn={low || undefined}
            title={`input ${usage.input} · cache read ${usage.cacheRead} · cache create ${usage.cacheCreation} · output ${usage.output}`}
          >
            {`in:${fmtK(usage.input)} out:${fmtK(usage.output)}${usage.hit === null ? '' : ` · 命中 ${formatHit(usage.hit)}`}`}
          </span>
        )}
        {span.status !== 'ok' && <span className={css.wfBadge}>{spanStatusLabel(span.status)}</span>}
        {tool !== undefined && <span className={css.wfBadge} title={tool.title}>{tool.label}</span>}
      </span>
      <span className={css.wfTrack}>
        <span
          className={css.wfBar}
          style={{ left: `${span.start_pct}%`, width: `${Math.max(span.width_pct, 0.5)}%` }}
        />
      </span>
      <span className={css.wfDuration}>
        {formatDuration(span.duration_ms)}
        {estimated && <span className={css.wfEstimated}>估算</span>}
      </span>
    </div>
  )
}

/**
 * Whether one turn owns a committed projection generation.
 *
 * The turn's own scalar keeps only the newest generation it projected, so a
 * long turn that projected twice hides its first one; the compaction span
 * carries its own generation in `meta`.
 * @param turn - the trace turn.
 * @param generation - the generation a divider asked for.
 * @returns true when this turn ran that projection.
 */
function ownsGeneration(turn: TraceTurn, generation: number): boolean {
  if (turn.projection_generation === generation) return true
  return turn.spans.some((span) => {
    if (span.kind !== 'compaction') return false
    if (span.meta['projection_outcome'] !== 'committed') return false
    const value = span.meta['view_generation']
    return typeof value === 'number' && value === generation
  })
}

/** One turn: the header a reader scans, and its waterfall while open. */
function TurnRow({ turn, open, focused, onToggle, onLocate }: {
  turn: TraceTurn
  open: boolean
  focused: boolean
  onToggle: () => void
  onLocate: ((target: LocateTarget) => void) | undefined
}) {
  const prompt = turn.prompt_preview !== '' ? turn.prompt_preview : (turn.internal ? '内部轮次' : '（没有提示文本）')
  const projection = turn.projection_generation === null
    ? null
    : `投影 gen ${turn.projection_generation}${turn.projection_delta_pct === null ? '' : `（${turn.projection_delta_pct > 0 ? '+' : ''}${Math.round(turn.projection_delta_pct)}%）`}`
  return (
    <li className={css.turn} data-turn-index={turn.turn_index} data-internal={turn.internal || undefined} data-focused={focused || undefined}>
      <div className={css.turnHead}>
        <button type="button" className={css.turnToggle} aria-expanded={open} onClick={onToggle}>
          <IconChevronDownOutlineRegular className={css.chevron} data-open={open || undefined} />
          <span className={css.turnNumber}>{`#${turn.turn_index}`}</span>
          <span className={css.turnPrompt} data-turn-prompt>{prompt}</span>
          <span className={css.turnMeta}>{formatDuration(turn.duration_ms)}</span>
          {turn.tool_calls > 0 && (
            <span className={css.turnMeta}>
              {`工具 ${turn.tool_calls}${turn.tool_errors > 0 ? `（错误 ${turn.tool_errors}）` : ''}`}
            </span>
          )}
          <span className={css.turnMeta}>{`命中 ${formatRatio(turn.cache_hit_rate)}`}</span>
          {projection !== null && <span className={css.turnMeta}>{projection}</span>}
        </button>
        {onLocate !== undefined && !turn.internal && (
          <button
            type="button"
            className={css.action}
            onClick={() => { onLocate({ turnIndex: turn.turn_index, promptPreview: turn.prompt_preview, internal: turn.internal }) }}
          >
            定位到对话
          </button>
        )}
      </div>
      {open && (
        <div className={css.waterfall}>
          {turn.spans.length === 0
            ? <p className={css.hint}>这一轮没有可展示的区间。</p>
            : spanTree(turn.spans).map(node => <SpanRow key={node.span.id} span={node.span} depth={node.depth} />)}
        </div>
      )}
    </li>
  )
}

export interface TrajectoryViewProps {
  session: SessionSummary
  /** Leave the trace and go back to the transcript. */
  onClose: () => void
  /** Go back to the transcript at the turn the trace names. */
  onLocateTurn?: ((target: LocateTarget) => void) | undefined
  /** Open at the turn that owns this committed projection generation. */
  focusViewGeneration?: number | undefined
}

/**
 * Render the trajectory view.
 * @param props.session - the session whose tree is read.
 * @param props.onClose - leave the view.
 * @param props.onLocateTurn - return to the transcript at one trace turn.
 * @param props.focusViewGeneration - the projection generation to open at.
 * @returns the trace column.
 */
export function TrajectoryView({ session, onClose, onLocateTurn, focusViewGeneration }: TrajectoryViewProps) {
  const rootRef = useRef<HTMLDivElement>(null)
  const [state, setState] = useState<ReadState>({ status: 'loading' })
  const [attempt, setAttempt] = useState(0)
  const [expanded, setExpanded] = useState<readonly number[]>([])
  const [focused, setFocused] = useState<number | undefined>(undefined)
  const toggleTurn = useCallback((index: number) => {
    setExpanded(current => (current.includes(index) ? current.filter(entry => entry !== index) : [...current, index]))
  }, [])

  useEffect(() => {
    let cancelled = false
    setState({ status: 'loading' })
    void api.trace(session.id, session.project_key).then((response) => {
      if (cancelled) return
      if (response.code !== 200) {
        setState({ status: 'failed', message: response.message || `code ${response.code}` })
        return
      }
      setState({ status: 'ready', payload: response.data })
    }).catch((cause: unknown) => {
      if (cancelled) return
      setState({ status: 'failed', message: cause instanceof Error ? cause.message : String(cause) })
    })
    return () => { cancelled = true }
  }, [session.id, session.project_key, attempt])

  // A divider asks for one projection's own turn: open it and bring it into
  // view. A generation no turn owns simply leaves the list as it is.
  useEffect(() => {
    if (state.status !== 'ready' || focusViewGeneration === undefined) return
    const target = state.payload.turns.find(turn => ownsGeneration(turn, focusViewGeneration))
    if (target === undefined) return
    setExpanded(current => (current.includes(target.turn_index) ? current : [...current, target.turn_index]))
    setFocused(target.turn_index)
    rootRef.current?.querySelector(`[data-turn-index="${target.turn_index}"]`)?.scrollIntoView({ block: 'center' })
  }, [state, focusViewGeneration])

  // An ArkWeb host has no `onWindowNew`/`multiWindowAccess`: a `_blank` press is
  // arbitrated as a new window, so the native path asks for a download instead
  // and never navigates. `download` matters for the failure path too — a bare
  // in-frame link would replace the whole app with the server's JSON error when
  // the session vanished (reaper) between opening the trace and pressing.
  const bridge = nativeBridge()
  const canExport = bridge === undefined || nativeCanDownload()

  return (
    <div className={css.root} data-trajectory-view="" ref={rootRef}>
      <header className={css.header}>
        <div className={css.titleGroup}>
          <span className={css.title}>轨迹</span>
          <span className={css.subtitle}>{session.title ?? session.alias ?? session.id}</span>
        </div>
        <div className={css.actions}>
          {/* A browser downloads the report on its own; an ArkWeb host needs a
              registered download delegate or the press is swallowed silently. */}
          {(canExport) && (
            <a
              className={css.action}
              href={traceHtmlUrl(session.id, session.project_key)}
              {...(bridge === undefined
                ? { target: '_blank', rel: 'noopener noreferrer' }
                : { download: '' })}
            >
              导出 HTML
            </a>
          )}
          <button type="button" className={css.action} onClick={onClose}>返回对话</button>
        </div>
      </header>
      {state.status === 'loading' && <p className={css.hint} role="status">正在读取轨迹…</p>}
      {state.status === 'failed' && (
        <div className={css.failure} role="alert">
          <span>{`无法读取轨迹：${state.message}`}</span>
          <button type="button" className={css.action} onClick={() => { setAttempt(value => value + 1) }}>重试</button>
        </div>
      )}
      {state.status === 'ready' && (
        <>
          <SummaryStrip summary={state.payload.summary} />
          {state.payload.turns.length === 0
            ? <p className={css.hint}>这个会话还没有可展示的轨迹。</p>
            : (
              <ol className={css.turns}>
                {state.payload.turns.map(turn => (
                  <TurnRow
                    key={turn.turn_index}
                    turn={turn}
                    open={expanded.includes(turn.turn_index)}
                    focused={focused === turn.turn_index}
                    onToggle={() => { toggleTurn(turn.turn_index) }}
                    onLocate={onLocateTurn}
                  />
                ))}
              </ol>
            )}
        </>
      )}
    </div>
  )
}
