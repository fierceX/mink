/**
 * One process group: the settled/running header plus the tool, reasoning and
 * evidence rows it covers. The header is the copied turn-process node; the rows
 * keep their own sheets.
 */

import { useState } from 'react'
import { IconChevronDownOutlineRegular } from '../../ui/primitives/index.ts'
import { processSummary } from '../../data/transcriptProjection.ts'
import type { ToolItem, TranscriptItem } from '../../data/types.ts'
import { ToolCard } from './tool/ToolCard.tsx'
import { ThinkingRow } from './ThinkingRow.tsx'
import { SubAgentRow } from './SubAgentRow.tsx'
import assistantCss from './AssistantMarkdown.module.css'
import css from './TurnProcessNodeView.module.css'

export interface ProcessGroupProps {
  items: TranscriptItem[]
  /** The owning turn is still running. */
  active: boolean
  /** Start opened (detailed process display, or a direct retrieval turn). */
  defaultOpen: boolean
  /** A direct retrieval turn shows its web results expanded. */
  directWeb: boolean
  /** Open one changed file in the detail panel. */
  onOpenFile?: ((path: string) => void) | undefined
  /** Open one spilled output in the detail panel. */
  onOpenArtifact?: ((id: string) => void) | undefined
}

/**
 * Render one process group.
 * @param props - the group's items and the display state of its turn.
 * @returns the header row and, while open, its rows.
 */
export function ProcessGroup({ items, active, defaultOpen, directWeb, onOpenFile, onOpenArtifact }: ProcessGroupProps) {
  const [open, setOpen] = useState(defaultOpen)
  const tools = items.filter((item): item is ToolItem => item.kind === 'tool')
  const label = processSummary(items, active)
  return (
    <>
      <button
        type="button"
        className={css.root}
        data-open={open || undefined}
        disabled={tools.length === 0 && items.every(item => item.kind !== 'thinking')}
        aria-expanded={open}
        onClick={() => {
          setOpen(value => !value)
        }}
      >
        <span className={css.label}>{label}</span>
        <IconChevronDownOutlineRegular className={css.chevron} />
      </button>
      {open && items.map((item, index) => {
        if (item.kind === 'tool') {
          return (
            <ToolCard
              key={item.key ?? index}
              item={item}
              defaultExpanded={directWeb}
              onOpenFile={onOpenFile}
              onOpenArtifact={onOpenArtifact}
            />
          )
        }
        if (item.kind === 'thinking') {
          return <ThinkingRow key={item.key ?? index} text={item.text} running={active} />
        }
        if (item.kind === 'system' || item.kind === 'signal' || item.kind === 'error') {
          return <p key={item.key ?? index} className={assistantCss.stopped}>{item.text}</p>
        }
        if (item.kind === 'sub_agent') {
          return <SubAgentRow key={item.key ?? index} item={item} />
        }
        return null
      })}
    </>
  )
}
