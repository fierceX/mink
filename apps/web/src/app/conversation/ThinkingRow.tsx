/**
 * One collapsed reasoning block, drawn with the copied reasoning-row sheet:
 * the summary is the block's first line, and opening the row renders the full
 * Markdown.
 */

import { memo, useMemo, useState } from 'react'
import { DisclosureRow, MarkdownText, TextShimmer } from '../../ui/primitives/index.ts'
import { MARKDOWN_LABELS } from './labels.ts'
import css from './ReasoningRow.module.css'

/** First line of a reasoning block, its collapsed summary. */
function firstLine(text: string): string {
  const newline = text.indexOf('\n')
  return newline === -1 ? text : text.slice(0, newline)
}

export interface ThinkingRowProps {
  text: string
  /** The owning turn is still streaming. */
  running: boolean
}

/**
 * Render one reasoning block.
 * @param props.text - the reasoning text.
 * @param props.running - whether the block is still being written.
 * @returns the collapsed row, or the full body once opened.
 */
export const ThinkingRow = memo(function ThinkingRow({ text, running }: ThinkingRowProps) {
  const [expanded, setExpanded] = useState(false)
  const summary = useMemo(() => firstLine(text).replaceAll('**', ''), [text])
  return (
    <div
      className={css.root}
      data-variant="think"
      data-state={running ? 'running' : 'ok'}
      data-expanded={expanded || undefined}
      data-preview={!expanded && summary !== '' ? '' : undefined}
    >
      <DisclosureRow
        rowClassName={css.row}
        leadingClassName={css.leading}
        titleClassName={css.title}
        icon={<span className={css.leading} aria-hidden="true">✳</span>}
        title="思考"
        running={running}
        open={expanded}
        expandable
        expandOnRowClick
        onToggle={() => {
          setExpanded(value => !value)
        }}
        collapsedContent={(
          <>
            <span className={css.separator} aria-hidden />
            <span className={css.summary} data-streaming={running || undefined}>
              <span className={css.summaryText}>
                <TextShimmer>{summary}</TextShimmer>
              </span>
            </span>
          </>
        )}
      >
        {expanded && (
          <div className={css.thinkBody}>
            <MarkdownText text={text} streaming={running} labels={MARKDOWN_LABELS} variant="compact" />
          </div>
        )}
      </DisclosureRow>
    </div>
  )
})
