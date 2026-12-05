/**
 * Transcript rendering: mink's own turn projection over the item stream, drawn
 * with the copied DSH stylesheets. User bubbles come from ui-chat's
 * MessageItem, assistant prose from AssistantMarkdown, reasoning from
 * ReasoningRow and the process header from TurnProcessNodeView.
 */

import { memo, useMemo } from 'react'
import { MarkdownText } from '../../ui/primitives/index.ts'
import { projectTurns, type Turn } from '../../data/transcriptProjection.ts'
import type { ProcessDisplay } from '../settings/preferences.ts'
import type { ProjectionItem, TranscriptItem, WebCitation } from '../../data/types.ts'
import { isWebRetrievalCommand } from '../../data/commands.ts'
import { MARKDOWN_LABELS } from './labels.ts'
import { ProcessGroup } from './ProcessGroup.tsx'
import { WebCitations } from './tool/webContent.tsx'
import { GoalNotice } from './GoalNotice.tsx'
import { ProjectionDivider } from './ProjectionDivider.tsx'
import { RunningStatus } from './RunningStatus.tsx'
import { MessageActions } from './MessageActions.tsx'
import { ArtifactRefs } from './ArtifactRefs.tsx'
import { ChangedFiles } from './ChangedFiles.tsx'
import { changedFilesOf } from './tool/changedFiles.ts'
import { fmtK } from '../../data/fmt.ts'
import assistantCss from './AssistantMarkdown.module.css'
import chatCss from './ChatView.module.css'
import messageCss from './MessageItem.module.css'

/** A user turn: right-aligned bubble on the message column, with its chrome. */
const UserRow = memo(function UserRow({ text }: { text: string }) {
  return (
    <div className={messageCss.userRow}>
      <div className={messageCss.userStack}>
        <div className={messageCss.bubble}>{text}</div>
        <MessageActions text={text} label="复制用户消息" />
      </div>
    </div>
  )
})

/** Assistant narration: full-width Markdown body. */
const AssistantRow = memo(function AssistantRow({ text, streaming, usage, onOpenArtifact, citations }: {
  text: string
  streaming: boolean
  citations?: WebCitation[] | undefined
  /** The turn's recorded usage, when the server reported one. */
  usage?: string | undefined
  onOpenArtifact?: ((id: string) => void) | undefined
}) {
  return (
    <div className={assistantCss.root} data-streaming={streaming || undefined}>
      <div className={assistantCss.body}>
        <MarkdownText text={text} streaming={streaming} labels={MARKDOWN_LABELS} />
      </div>
      {citations !== undefined && <WebCitations text={text} citations={citations} />}
      {onOpenArtifact !== undefined && <ArtifactRefs text={text} onOpen={onOpenArtifact} />}
      {/* A streaming answer has no settled chrome yet. */}
      {!streaming && <MessageActions text={text} label="复制回答" info={usage} />}
      {!streaming && (
        <p className={assistantCss.aigc} data-aigc-label>
          AI 生成 · 内容由模型产生，请自行核实
        </p>
      )}
    </div>
  )
})

/** Total tokens a turn reported, in the workbench's own wording. */
function turnUsage(
  outcomes: Record<string, Record<string, unknown>> | undefined,
  user: TranscriptItem | undefined,
): string | undefined {
  const turnId = user?.kind === 'user' ? user.turnId : undefined
  const outcome = turnId === undefined ? undefined : outcomes?.[turnId]
  const usage = outcome?.['usage'] as { tokens?: { input_tokens?: number; output_tokens?: number; cache_read_tokens?: number } } | undefined
  const tokens = usage?.tokens
  if (tokens === undefined) return undefined
  const total = (tokens.input_tokens ?? 0) + (tokens.output_tokens ?? 0) + (tokens.cache_read_tokens ?? 0)
  return total === 0 ? undefined : `用量 ${fmtK(total)} tok`
}

function turnEqual(a: Turn, b: Turn): boolean {
  if (a.key !== b.key || a.user !== b.user || a.segments.length !== b.segments.length) return false
  for (let i = 0; i < a.segments.length; i += 1) {
    const sa = a.segments[i]!
    const sb = b.segments[i]!
    if (sa.kind !== sb.kind || sa.key !== sb.key) return false
    if (sa.kind === 'message' && sb.kind === 'message') {
      if (sa.item !== sb.item) return false
    } else if (sa.kind === 'process' && sb.kind === 'process') {
      if (sa.items.length !== sb.items.length) return false
      for (let j = 0; j < sa.items.length; j += 1) {
        if (sa.items[j] !== sb.items[j]) return false
      }
    }
  }
  return true
}

const TurnBlock = memo(function TurnBlock({
  turn, last, active, processDisplay, usage, onOpenFile, onOpenArtifact, onOpenTrace,
}: {
  turn: Turn
  last: boolean
  active: boolean
  processDisplay: ProcessDisplay
  usage: string | undefined
  onOpenFile: ((path: string) => void) | undefined
  onOpenArtifact: ((id: string) => void) | undefined
  onOpenTrace: ((item: ProjectionItem) => void) | undefined
}) {
  const directWeb = turn.user?.kind === 'user' && isWebRetrievalCommand(turn.user.text)
  const changed = useMemo(
    () => (onOpenFile === undefined
      ? []
      : changedFilesOf(turn.segments.flatMap(segment =>
          segment.kind === 'process' ? segment.items : [segment.item]))),
    [turn, onOpenFile],
  )
  return (
    <div
      className={chatCss.flowItem}
      data-turn-key={turn.key}
      {...(last ? {} : { 'data-actions-reveal': 'hover' })}
    >
      {turn.user !== undefined && <UserRow text={turn.user.kind === 'user' ? turn.user.text : ''} />}
      {turn.segments.map((segment) => {
        if (segment.kind === 'process') {
          // Concise keeps conclusions only: the process rows stay out.
          if (processDisplay === 'concise' && !directWeb) return null
          return (
            <ProcessGroup
              key={segment.key}
              items={segment.items}
              active={active}
              defaultOpen={directWeb || processDisplay === 'detailed'}
              directWeb={directWeb}
              onOpenFile={onOpenFile}
              onOpenArtifact={onOpenArtifact}
            />
          )
        }
        const item = segment.item
        if (item.kind === 'text') {
          return (
            <AssistantRow
              key={segment.key}
              text={item.text}
              citations={item.citations}
              streaming={active}
              usage={usage}
              onOpenArtifact={onOpenArtifact}
            />
          )
        }
        if (item.kind === 'error') {
          return <p key={segment.key} className={assistantCss.stopped}>{item.text}</p>
        }
        if (item.kind === 'goal_message') {
          return <GoalNotice key={segment.key} item={item} />
        }
        if (item.kind === 'projection') {
          return <ProjectionDivider key={segment.key} item={item} onOpenTrace={onOpenTrace} />
        }
        return null
      })}
      {changed.length > 0 && <ChangedFiles files={changed} onOpen={onOpenFile!} />}
    </div>
  )
}, (prev, next) => (
  prev.last === next.last
  && prev.active === next.active
  && prev.processDisplay === next.processDisplay
  && prev.usage === next.usage
  && prev.onOpenFile === next.onOpenFile
  && prev.onOpenArtifact === next.onOpenArtifact
  && prev.onOpenTrace === next.onOpenTrace
  && turnEqual(prev.turn, next.turn)
))

/**
 * Render the transcript.
 * @param props.items - projected transcript items, oldest first.
 * @param props.running - the session is executing a turn right now.
 * @param props.processDisplay - how much of each turn's process to show.
 * @returns the transcript column.
 */
export function Transcript({ items, running, processDisplay = 'standard', outcomes, workState, onOpenFile, onOpenArtifact, onOpenTrace }: {
  items: readonly TranscriptItem[]
  running: boolean
  processDisplay?: ProcessDisplay
  /** Per-turn outcomes, where the server reports a turn's usage. */
  outcomes?: Record<string, Record<string, unknown>> | undefined
  /** The agent's work state, for the running row's wording. */
  workState?: string | undefined
  /** Open one changed file in the detail panel. */
  onOpenFile?: ((path: string) => void) | undefined
  /** Open one spilled output in the detail panel. */
  onOpenArtifact?: ((id: string) => void) | undefined
  /** Open one context projection in the trace view. */
  onOpenTrace?: ((item: ProjectionItem) => void) | undefined
}) {
  const turns = useMemo(() => projectTurns([...items]), [items])
  return (
    <div className={chatCss.column}>
      {turns.map((turn, turnIndex) => {
        const last = turnIndex === turns.length - 1
        return (
          <TurnBlock
            key={turn.key}
            turn={turn}
            last={last}
            active={running && last}
            processDisplay={processDisplay}
            usage={turnUsage(outcomes, turn.user)}
            onOpenFile={onOpenFile}
            onOpenArtifact={onOpenArtifact}
            onOpenTrace={onOpenTrace}
          />
        )
      })}
      {/* The live end of the column: the running row is the last child, so the
          flow rules that decide whether it carries a hairline can see it. */}
      {running && turns.length > 0 && <RunningStatus workState={workState ?? 'waiting'} />}
    </div>
  )
}
