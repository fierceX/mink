import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { ToolItem } from '../../../data/types.ts'
import { ToolCard } from './ToolCard.tsx'

afterEach(cleanup)

const failedEdit: ToolItem = {
  kind: 'tool',
  id: 'e1',
  name: 'Edit',
  color: 'file',
  view: 'diff',
  summary: 'src/app.ts',
  input: JSON.stringify({ path: 'src/app.ts', edits: [{ old_text: 'a', new_text: 'b' }] }),
  result: 'Edit failed: old_text not found\ncontext line',
  success: false,
  failed: true,
}

describe('failed tool row', () => {
  it('shows the failure itself in the collapsed row', () => {
    render(<ToolCard item={failedEdit} />)
    expect(screen.getByText('Edit failed: old_text not found')).toBeDefined()
  })

  it('retries only the open action and leaves the row collapsed', () => {
    const opened: string[] = []
    render(<ToolCard item={failedEdit} onOpenFile={path => { opened.push(path) }} />)
    fireEvent.click(screen.getByRole('button', { name: '重试打开文件' }))
    expect(opened).toEqual(['src/app.ts'])
    expect(screen.queryByText('context line')).toBeNull()
  })

  it('offers no retry when the call names nothing to open', () => {
    const { container } = render(
      <ToolCard
        item={{ ...failedEdit, name: 'Bash', view: 'command', summary: 'ls', input: '{"command":"ls"}' }}
        onOpenFile={() => {}}
      />,
    )
    expect(screen.queryByRole('button', { name: /重试/ })).toBeNull()
    expect(container.querySelector('[data-tool-retry]')).toBeNull()
  })

  it('keeps the call summary on a row that did not fail', () => {
    render(<ToolCard item={{ ...failedEdit, result: 'ok', success: true, failed: false }} />)
    expect(screen.getByText('src/app.ts')).toBeDefined()
    expect(screen.queryByRole('button', { name: /重试/ })).toBeNull()
  })
})
