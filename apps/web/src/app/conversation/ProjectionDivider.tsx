/**
 * Context projection divider: where a committed compaction rewrote the view.
 *
 * One hairline with the reading in the middle — generation, token drop and the
 * share it saved — plus the way into the trace when one is wired. No card and
 * no fill: it is a boundary in the reading flow, not a message.
 */

import { fmtK } from '../../data/fmt.ts'
import type { ProjectionItem } from '../../data/types.ts'
import css from './ProjectionDivider.module.css'

/** What asked for the compaction, in the workbench's own words. */
const TRIGGER: Record<string, string> = {
  model_tool: '工具调用触发',
  auto_threshold: '上下文阈值触发',
}

export interface ProjectionDividerProps {
  item: ProjectionItem
  /** Open this projection in the trace view; absent without one. */
  onOpenTrace?: ((item: ProjectionItem) => void) | undefined
}

/**
 * Render one projection divider.
 * @param props.item - the committed projection this boundary marks.
 * @param props.onOpenTrace - open the projection in the trace view.
 * @returns the divider row.
 */
export function ProjectionDivider({ item, onOpenTrace }: ProjectionDividerProps) {
  const saved = item.beforeTokens > 0
    ? Math.round((1 - item.afterTokens / item.beforeTokens) * 100)
    : 0
  const trigger = TRIGGER[item.trigger] ?? item.trigger
  return (
    <div
      className={css.root}
      data-projection-divider=""
      data-view-generation={item.viewGeneration}
      data-trigger={item.trigger}
    >
      <span className={css.rule} aria-hidden />
      <span className={css.label} title={trigger === '' ? undefined : trigger}>
        <span className={css.tag}>上下文投影</span>
        <span className={css.figure}>{`gen ${item.viewGeneration}`}</span>
        <span className={css.figure}>{`${fmtK(item.beforeTokens)} → ${fmtK(item.afterTokens)}`}</span>
        {saved > 0 && <span className={css.saved}>{`−${saved}%`}</span>}
        {item.durationMs !== undefined && item.durationMs > 0 && (
          <span className={css.figure}>{`${(item.durationMs / 1000).toFixed(1)}s`}</span>
        )}
      </span>
      {onOpenTrace !== undefined && (
        <button
          type="button"
          className={css.action}
          onClick={() => { onOpenTrace(item) }}
        >
          在轨迹中查看
        </button>
      )}
      <span className={css.rule} aria-hidden />
    </div>
  )
}
