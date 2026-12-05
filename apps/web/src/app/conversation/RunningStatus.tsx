/**
 * The live end of the transcript while a turn runs: a hairline above, the Mink
 * mark with a light running along its stroke, the work state's own words and
 * the seconds the turn has been running.
 *
 * The wording is the only part a screen reader is told; the clock is decorative
 * so a live region does not announce every second.
 */

import { useEffect, useState } from 'react'
import { TextShimmer } from '../../ui/primitives/index.ts'
import { workLabels } from '../../data/diagnostics.ts'
import { MinkRunningMark } from '../brand/MinkRunningMark.tsx'
import css from './ChatView.module.css'

/** Seconds since this row appeared. */
function useElapsedSeconds(): number {
  const [seconds, setSeconds] = useState(0)
  useEffect(() => {
    const started = Date.now()
    const timer = window.setInterval(() => {
      setSeconds(Math.floor((Date.now() - started) / 1000))
    }, 1000)
    return () => {
      window.clearInterval(timer)
    }
  }, [])
  return seconds
}

export interface RunningStatusProps {
  /** The agent's work state, as the projection reports it. */
  workState: string
}

/**
 * Render the running row.
 * @param props.workState - the agent's work state.
 * @returns the hairline, the animated mark and the wording.
 */
export function RunningStatus({ workState }: RunningStatusProps) {
  const seconds = useElapsedSeconds()
  const label = workLabels[workState] ?? '运行中'
  return (
    <div className={css.running} data-running-status="" role="status">
      <span className={css.runningDivider} aria-hidden />
      <span className={css.runningContent}>
        <MinkRunningMark className={css.runningIcon} />
        <TextShimmer active className={css.runningText}>{label}</TextShimmer>
        <span className={css.runningSeconds} aria-hidden>{`${seconds}s`}</span>
      </span>
    </div>
  )
}
