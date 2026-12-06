/**
 * Command palette: one search box over the shell's own entries.
 *
 * It holds focus while open (the search input takes it), ↑↓ walk a virtual
 * highlight that is scrolled into view inside the list only, Enter runs the
 * highlighted entry and closes, Escape and any outside pointer press close it
 * and hand focus back to whatever opened it.
 */

import { useEffect, useMemo, useRef, useState } from 'react'
import { MenuSurface } from '../../ui/primitives/index.ts'
import css from './CommandPalette.module.css'

/** One row of the palette. */
export interface PaletteEntry {
  id: string
  label: string
  /** Short hint beside the label (a shortcut, or what the entry does). */
  detail?: string
  /** Rows of one group share a heading. */
  group: string
  run: () => void
}

export interface CommandPaletteProps {
  open: boolean
  entries: readonly PaletteEntry[]
  onClose: () => void
}

/** Whether one entry answers the query, across everything it says. */
function matches(entry: PaletteEntry, query: string): boolean {
  if (query === '') return true
  const haystack = `${entry.label} ${entry.detail ?? ''} ${entry.group}`.toLowerCase()
  return haystack.includes(query)
}

/**
 * Render the palette.
 * @param props.open - whether the palette is showing.
 * @param props.entries - the rows the shell offers.
 * @param props.onClose - close the palette.
 * @returns the palette card while open; null otherwise.
 */
export function CommandPalette({ open, entries, onClose }: CommandPaletteProps) {
  const [query, setQuery] = useState('')
  const [active, setActive] = useState(0)
  const searchRef = useRef<HTMLInputElement>(null)
  const listRef = useRef<HTMLDivElement>(null)
  const opener = useRef<HTMLElement | null>(null)
  const skipRestoreFocus = useRef(false)
  const rows = useMemo(() => entries.filter(entry => matches(entry, query.trim().toLowerCase())), [entries, query])
  const groups = useMemo(() => {
    const byGroup = new Map<string, { entry: PaletteEntry; index: number }[]>()
    for (const [index, entry] of rows.entries()) {
      byGroup.set(entry.group, [...byGroup.get(entry.group) ?? [], { entry, index }])
    }
    return [...byGroup.entries()]
  }, [rows])

  // The highlight restarts with the query: the first row of a new result set is
  // the one an immediate Enter means.
  useEffect(() => { setActive(0) }, [query])

  useEffect(() => {
    setActive(current => (rows.length === 0 ? 0 : Math.min(current, rows.length - 1)))
  }, [rows.length])

  // Focus ownership: the search input takes focus on open, and the element that
  // had it gets it back when the palette closes without running a command.
  useEffect(() => {
    if (!open) return
    const previous = document.activeElement
    opener.current = previous instanceof HTMLElement ? previous : null
    skipRestoreFocus.current = false
    setQuery('')
    setActive(0)
    searchRef.current?.focus()
    return () => {
      const target = opener.current
      opener.current = null
      const skip = skipRestoreFocus.current
      skipRestoreFocus.current = false
      if (!skip && target !== null && document.contains(target)) target.focus()
    }
  }, [open])

  // Any pointer press outside the card closes it; that press's own target then
  // takes focus naturally. Escape closes even if focus slipped out of the card.
  useEffect(() => {
    if (!open) return
    const onPointerDown = (event: PointerEvent): void => {
      if (event.target instanceof Node && searchRef.current?.closest('[data-command-palette]')?.contains(event.target)) return
      onClose()
    }
    const onDocKeyDown = (event: globalThis.KeyboardEvent): void => {
      if (event.key === 'Escape' && !event.defaultPrevented) {
        event.preventDefault()
        onClose()
      }
    }
    document.addEventListener('pointerdown', onPointerDown, true)
    document.addEventListener('keydown', onDocKeyDown)
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true)
      document.removeEventListener('keydown', onDocKeyDown)
    }
  }, [open, onClose])

  // The search input keeps focus while the arrows move the highlight, so the
  // browser never scrolls the active row into view by itself.
  useEffect(() => {
    if (!open) return
    listRef.current?.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: 'nearest' })
  }, [open, active, rows])

  if (!open) return null

  const move = (step: number): void => {
    if (rows.length === 0) return
    setActive(current => (current + step + rows.length) % rows.length)
  }
  const runActive = (): void => {
    const entry = rows[active]
    if (entry === undefined) return
    skipRestoreFocus.current = true
    onClose()
    entry.run()
  }
  const onKeyDown = (event: React.KeyboardEvent<HTMLDivElement>): void => {
    if (event.key === 'Tab') {
      event.preventDefault()
      return
    }
    if (event.key === 'ArrowDown') {
      event.preventDefault()
      move(1)
      return
    }
    if (event.key === 'ArrowUp') {
      event.preventDefault()
      move(-1)
      return
    }
    if (event.key === 'Enter') {
      event.preventDefault()
      runActive()
      return
    }
    if (event.key === 'Escape') {
      event.preventDefault()
      onClose()
    }
  }

  return (
    <div className={css.scrim}>
      <MenuSurface className={css.card} data-command-palette="" aria-label="命令面板" onKeyDown={onKeyDown}>
        <input
          ref={searchRef}
          className={css.search}
          type="text"
          aria-label="搜索命令"
          placeholder="搜索命令"
          value={query}
          onChange={(event) => { setQuery(event.currentTarget.value) }}
        />
        <div ref={listRef} className={css.list} role="listbox" aria-label="命令">
          {rows.length === 0 && <p className={css.empty}>没有匹配的命令</p>}
          {groups.map(([group, groupRows]) => (
            <div key={group} className={css.group}>
              <span className={css.groupLabel}>{group}</span>
              {groupRows.map(({ entry, index }) => (
                <div
                  key={entry.id}
                  role="option"
                  aria-selected={index === active}
                  className={index === active ? `${css.row} ${css.rowActive}` : css.row}
                  onClick={() => {
                    skipRestoreFocus.current = true
                    onClose()
                    entry.run()
                  }}
                  onMouseEnter={() => { setActive(index) }}
                >
                  <span className={css.label}>{entry.label}</span>
                  {entry.detail !== undefined && <span className={css.detail}>{entry.detail}</span>}
                </div>
              ))}
            </div>
          ))}
        </div>
      </MenuSurface>
    </div>
  )
}
