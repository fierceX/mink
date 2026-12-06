import { useState } from 'react'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { CommandPalette, type PaletteEntry } from './CommandPalette.tsx'
import { openExternalUrl } from '../../data/native.ts'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})

const runs: string[] = []
const ENTRIES: PaletteEntry[] = [
  { id: 'trace', label: '打开轨迹', group: '导航', run: () => { runs.push('trace') } },
  { id: 'files', label: '文件工作台', detail: '右侧面板', group: '导航', run: () => { runs.push('files') } },
  { id: 'plan', label: '/plan', detail: '写入草稿', group: '命令', run: () => { runs.push('plan') } },
]

describe('CommandPalette', () => {
  it('renders nothing while closed', () => {
    const { container } = render(<CommandPalette open={false} entries={ENTRIES} onClose={() => {}} />)
    expect(container.querySelector('[data-command-palette]')).toBeNull()
  })

  it('filters by what a row says and runs the highlighted entry on Enter', () => {
    runs.length = 0
    const closed: boolean[] = []
    render(<CommandPalette open entries={ENTRIES} onClose={() => { closed.push(true) }} />)
    const search = screen.getByRole('textbox', { name: '搜索命令' })
    fireEvent.change(search, { target: { value: '草稿' } })
    expect(screen.queryByText('打开轨迹')).toBeNull()
    expect(screen.getByText('/plan')).toBeDefined()
    fireEvent.keyDown(search, { key: 'Enter' })
    expect(runs).toEqual(['plan'])
    expect(closed).toEqual([true])
  })

  it('walks the highlight with the arrows, wrapping at both ends', () => {
    runs.length = 0
    render(<CommandPalette open entries={ENTRIES} onClose={() => {}} />)
    const search = screen.getByRole('textbox', { name: '搜索命令' })
    fireEvent.keyDown(search, { key: 'ArrowDown' })
    fireEvent.keyDown(search, { key: 'Enter' })
    expect(runs).toEqual(['files'])
    fireEvent.keyDown(search, { key: 'ArrowUp' })
    fireEvent.keyDown(search, { key: 'ArrowUp' })
    fireEvent.keyDown(search, { key: 'Enter' })
    expect(runs).toEqual(['files', 'plan'])
  })

  it('keeps the scrolling inside the list', () => {
    const scrollIntoView = vi.fn()
    Object.defineProperty(Element.prototype, 'scrollIntoView', { value: scrollIntoView, configurable: true, writable: true })
    render(<CommandPalette open entries={ENTRIES} onClose={() => {}} />)
    const search = screen.getByRole('textbox', { name: '搜索命令' })
    fireEvent.keyDown(search, { key: 'ArrowDown' })
    expect(scrollIntoView).toHaveBeenCalledWith({ block: 'nearest' })
    const highlighted = screen.getByRole('option', { selected: true })
    expect(highlighted.textContent).toContain('文件工作台')
  })

  it('closes on Escape and hands focus back to whatever opened it', () => {
    const opener = document.createElement('button')
    document.body.append(opener)
    opener.focus()
    function Harness() {
      const [open, setOpen] = useState(true)
      return <CommandPalette open={open} entries={ENTRIES} onClose={() => { setOpen(false) }} />
    }
    render(<Harness />)
    const search = screen.getByRole('textbox', { name: '搜索命令' })
    expect(document.activeElement).toBe(search)
    fireEvent.keyDown(search, { key: 'Escape' })
    expect(screen.queryByRole('textbox', { name: '搜索命令' })).toBeNull()
    expect(document.activeElement).toBe(opener)
    opener.remove()
  })

  it('says so when nothing matches', () => {
    render(<CommandPalette open entries={ENTRIES} onClose={() => {}} />)
    fireEvent.change(screen.getByRole('textbox', { name: '搜索命令' }), { target: { value: 'zzz' } })
    expect(screen.getByText('没有匹配的命令')).toBeDefined()
  })

  it('closes on backdrop pointerdown and does not steal focus after running a command', () => {
    const opener = document.createElement('button')
    const target = document.createElement('textarea')
    document.body.append(opener, target)
    opener.focus()

    function Harness() {
      const [open, setOpen] = useState(true)
      const entries: PaletteEntry[] = [
        { id: 'focus-target', label: 'focus', group: '命令', run: () => { target.focus() } },
      ]
      return <CommandPalette open={open} entries={entries} onClose={() => { setOpen(false) }} />
    }
    const { container } = render(<Harness />)
    const search = screen.getByRole('textbox', { name: '搜索命令' })
    fireEvent.keyDown(search, { key: 'Enter' })
    expect(document.activeElement).toBe(target)

    const closed: boolean[] = []
    const view = render(<CommandPalette open entries={ENTRIES} onClose={() => { closed.push(true) }} />)
    const card = view.container.querySelector('[data-command-palette]')!
    const scrim = card.parentElement!
    fireEvent.pointerDown(scrim)
    expect(closed).toEqual([true])
    void container
    opener.remove()
    target.remove()
  })

  it('rejects non-http external URLs', () => {
    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null)
    openExternalUrl('javascript:alert(1)')
    openExternalUrl('file:///etc/passwd')
    expect(openSpy).not.toHaveBeenCalled()
    openExternalUrl('https://example.com/path')
    expect(openSpy).toHaveBeenCalledTimes(1)
  })
})
