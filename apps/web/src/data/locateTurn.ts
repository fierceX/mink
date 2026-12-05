/**
 * Which transcript turn one trace turn points at.
 *
 * The trace numbers every turn of the session, including engine-internal ones
 * the transcript never shows, so the two numberings only agree when there are
 * no internal turns. The trace's own preview of the user's prompt is therefore
 * the primary match, and its numbering is the fallback.
 */

import type { Turn } from './transcriptProjection.ts'

export interface LocateTarget {
  /** One-based turn number, as the trace reports it. */
  turnIndex: number
  /** The trace's preview of the turn's user prompt. */
  promptPreview: string
  /** An engine-internal turn has no row in the transcript. */
  internal: boolean
}

/**
 * Find the transcript turn a trace turn refers to.
 * @param turns - the transcript's turns, oldest first.
 * @param target - the trace turn's own reading.
 * @returns the turn key, or undefined when there is no row to jump to.
 */
export function findTurnKey(turns: readonly Turn[], target: LocateTarget): string | undefined {
  if (target.internal) return undefined
  const needle = target.promptPreview.trim().slice(0, 40)
  if (needle !== '') {
    const match = turns.find(turn => turn.user?.kind === 'user' && turn.user.text.trim().startsWith(needle))
    if (match !== undefined) return match.key
  }
  return turns[target.turnIndex - 1]?.key
}
