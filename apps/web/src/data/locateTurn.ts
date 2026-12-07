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
 * @param hasOlder - whether older turns exist before `turns[0]`.
 * @returns the turn key, or undefined when there is no row to jump to.
 */
export function findTurnKey(
  turns: readonly Turn[],
  target: LocateTarget,
  hasOlder = false,
): string | undefined {
  if (target.internal) return undefined
  const needle = target.promptPreview.trim().slice(0, 40)
  if (needle !== '') {
    // One prompt can open several turns ("继续", "好的"), so the preview alone
    // cannot tell them apart: among the turns it matches, the one nearest the
    // trace's own numbering is the one the reader clicked.
    const wanted = target.turnIndex - 1
    let best: { key: string; distance: number } | undefined
    for (const [index, turn] of turns.entries()) {
      if (turn.user?.kind !== 'user' || !turn.user.text.trim().startsWith(needle)) continue
      const distance = Math.abs(index - wanted)
      if (best === undefined || distance < best.distance) best = { key: turn.key, distance }
    }
    if (best !== undefined) return best.key
  }
  if (hasOlder) return undefined
  return turns[target.turnIndex - 1]?.key
}
