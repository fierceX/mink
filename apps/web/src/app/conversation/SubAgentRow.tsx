/**
 * One delegated child, drawn as a process row in the copied reasoning-row
 * family: the child's name, its status and token reading while collapsed, its
 * own reasoning and reply once opened. The chat stream and the output tab draw
 * the same row from the same expansion state.
 */

import { DisclosureRow, IconAgentPresetOutlineRegular, MarkdownText } from '../../ui/primitives/index.ts'
import { fmtK } from '../../data/fmt.ts'
import { useSubAgentExpanded } from '../../data/subAgentExpansion.ts'
import type { SubAgentItem } from '../../data/types.ts'
import { subAgentIsRunning, subAgentStatusLabel, subAgentTitle } from './tool/toolCards.ts'
import { MARKDOWN_LABELS } from './labels.ts'
import css from './SubAgentRow.module.css'

export interface SubAgentRowProps {
  item: SubAgentItem
}

/**
 * Render one sub-agent row.
 * @param props.item - the child's projected item.
 * @returns the collapsed row, or its reasoning and reply once opened.
 */
export function SubAgentRow({ item }: SubAgentRowProps) {
  const [open, toggle] = useSubAgentExpanded(item.sessionId)
  const running = subAgentIsRunning(item.status)
  const hasBody = item.thinking !== '' || item.text !== ''
  const tokens = item.inTokens > 0 || item.outTokens > 0
  return (
    <div
      className={css.root}
      data-sub-agent-row=""
      data-state={item.status}
      data-expanded={open || undefined}
    >
      <DisclosureRow
        rowClassName={css.row}
        leadingClassName={css.leading}
        titleClassName={css.title}
        icon={<IconAgentPresetOutlineRegular size={14} />}
        title={subAgentTitle(item)}
        running={running}
        open={open}
        expandable={hasBody}
        expandOnRowClick
        onToggle={toggle}
        collapsedContent={(
          <>
            <span className={css.separator} aria-hidden />
            <span className={css.summary}>
              <span className={css.status} data-state={item.status}>{subAgentStatusLabel(item.status)}</span>
              {item.stopReason !== undefined && item.stopReason !== '' && (
                <span className={css.reason}>{` · ${item.stopReason}`}</span>
              )}
              {tokens && (
                <span className={css.tokens}>{` · 输入 ${fmtK(item.inTokens)} · 输出 ${fmtK(item.outTokens)}`}</span>
              )}
            </span>
          </>
        )}
      >
        {open && (
          <div className={css.body}>
            {item.thinking !== '' && (
              <div className={css.section} data-section="thinking">
                <span className={css.sectionLabel}>思考</span>
                <MarkdownText text={item.thinking} labels={MARKDOWN_LABELS} variant="compact" />
              </div>
            )}
            {item.text !== '' && (
              <div className={css.section} data-section="text">
                <span className={css.sectionLabel}>回复</span>
                <MarkdownText text={item.text} labels={MARKDOWN_LABELS} variant="compact" />
              </div>
            )}
          </div>
        )}
      </DisclosureRow>
    </div>
  )
}
