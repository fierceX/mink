/**
 * The Mink mark with a light running along its stroke: the running indicator
 * of the transcript. It draws the same path as the static mark, so the brand
 * never changes shape while a turn is live; reduced motion keeps it still.
 */

import { MINK_MARK_PATH } from './MinkMark.tsx'
import css from './MinkRunningMark.module.css'

export interface MinkRunningMarkProps {
  size?: number
  className?: string | undefined
}

/**
 * Render the animated mark.
 * @param props.size - the box size in px.
 * @param props.className - layout class from the caller's sheet.
 * @returns the mark with its flowing highlight.
 */
export function MinkRunningMark({ size = 14, className }: MinkRunningMarkProps) {
  return (
    <svg
      className={className}
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      data-mink-running-mark=""
    >
      <path className={css.base} d={MINK_MARK_PATH} pathLength={1} />
      <path className={css.light} d={MINK_MARK_PATH} pathLength={1} />
    </svg>
  )
}
