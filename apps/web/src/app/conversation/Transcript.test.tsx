import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { TranscriptItem } from '../../data/types.ts'
import { Transcript } from './Transcript.tsx'

afterEach(cleanup)

it('shows direct retrieval results and keeps remote images inert', () => {
  render(<Transcript running={false} processDisplay="concise" items={[
    { kind: 'user', text: '/web-fetch https://example.test/', key: 'input:1' },
    {
      kind: 'tool', key: 'message:2:0', id: 'web1', name: 'WebFetch', color: 'search', view: 'text',
      summary: 'example.test', input: '{}', success: true,
      result: '# 来源\n\nSource: https://example.test/\n\n**正文**\n\n![外站图片](https://example.test/track.png)',
    },
  ]} />)
  expect(screen.getByRole('link', { name: '来源' }).getAttribute('href')).toBe('https://example.test/')
  expect(screen.getByText('正文').tagName).toBe('STRONG')
  expect(screen.queryByRole('img')).toBeNull()
})

it('presents native citations at Unicode code point offsets', () => {
  render(<Transcript running={false} items={[{
    kind: 'text', text: '🌏正文后文', citations: [{
      url: 'https://example.test/source', title: '官方来源', start_index: 1, end_index: 3,
    }],
  }]} />)
  expect(screen.getByRole('link', { name: '官方来源' }).getAttribute('href')).toBe('https://example.test/source')
  expect(screen.getByText('正文')).toBeDefined()
})

const ITEMS: TranscriptItem[] = [
  { kind: 'user', text: '把工作台重建起来', key: 'input:1' },
  { kind: 'thinking', text: '先看侧栏的节奏。\n再动手。', key: 'live:2' },
  {
    kind: 'tool',
    id: 'tool-1',
    name: 'Bash',
    color: 'exec',
    view: 'command',
    summary: 'ls apps/web',
    input: '{"command":"ls apps/web"}',
    result: 'src\ndist',
    exitCode: 0,
    key: 'message:3:0',
  },
  { kind: 'text', text: '已按来源重建外壳。', key: 'message:4:0' },
]

describe('artifact references', () => {
  const withArtifact: TranscriptItem[] = [
    { kind: 'user', text: '跑一下测试', key: 'input:1' },
    { kind: 'text', text: '输出见 artifact://run-1，另外 artifact://run-1 与 artifact://doc/2。', key: 'message:2:0' },
  ]

  it('turns a cited spilled output into an entry point, deduplicated', () => {
    const opened: string[] = []
    render(<Transcript items={withArtifact} running={false} onOpenArtifact={id => { opened.push(id) }} />)
    const chips = screen.getAllByRole('button', { name: /打开产物/ })
    // `doc/2` is not a valid artifact id (the server rejects slashes), so only
    // the two valid ids are offered, and the repeated one appears once.
    expect(chips.map(chip => chip.getAttribute('aria-label'))).toEqual([
      '打开产物 run-1',
      '打开产物 doc',
    ])
    fireEvent.click(chips[0]!)
    expect(opened).toEqual(['run-1'])
  })

  it('shows nothing when the text cites none', () => {
    render(<Transcript items={[{ kind: 'text', text: '没有引用。', key: 'message:1:0' }]} running={false} onOpenArtifact={() => {}} />)
    expect(screen.queryByRole('button', { name: /打开产物/ })).toBeNull()
  })
})

describe('transcript', () => {
  it('renders the user bubble, the process summary and the assistant prose', () => {
    render(<Transcript items={ITEMS} running={false} />)
    expect(screen.getByText('把工作台重建起来')).toBeDefined()
    expect(screen.getByText('已按来源重建外壳。')).toBeDefined()
    // Process header carries the derived summary, collapsed until opened.
    expect(screen.getByText('执行过程 · 执行 1 次')).toBeDefined()
    expect(screen.queryByText('Bash · ls apps/web')).toBeNull()
  })

  it('opens the process group into the tool row and its terminal result', () => {
    render(<Transcript items={ITEMS} running={false} />)
    fireEvent.click(screen.getByText('执行过程 · 执行 1 次'))
    // The copied row is itself the disclosure target; its accessible name is
    // the title plus the summary it renders collapsed.
    fireEvent.click(screen.getByRole('button', { name: /Bash/ }))
    // The copied terminal card carries the run state, the prompt line and the output.
    expect(screen.getByText('完成')).toBeDefined()
    expect(screen.getAllByText('ls apps/web').length).toBeGreaterThan(0)
    expect(screen.getByText('src')).toBeDefined()
    expect(screen.getByText('dist')).toBeDefined()
  })

  it('summarizes a reasoning block on one line and opens the full text', () => {
    render(<Transcript items={ITEMS} running={false} />)
    fireEvent.click(screen.getByText('执行过程 · 执行 1 次'))
    fireEvent.click(screen.getByText('思考'))
    expect(screen.getByText(/再动手/)).toBeDefined()
  })

  it('skips re-computing settled turns during streaming deltas', () => {
    const settledUser: TranscriptItem = { kind: 'user', text: 'turn 1', key: 'input:1' }
    const settledReply: TranscriptItem = { kind: 'text', text: 'reply 1', key: 'message:2:0' }
    const secondUser: TranscriptItem = { kind: 'user', text: 'turn 2', key: 'input:3' }
    const growing: TranscriptItem = { kind: 'text', text: 'hello', key: 'live:4' }
    const { rerender } = render(
      <Transcript items={[settledUser, settledReply, secondUser, growing]} running onOpenFile={() => {}} />,
    )
    const firstTurnEl = document.querySelector('[data-turn-key="input:1"]')
    expect(firstTurnEl).not.toBeNull()
    rerender(
      <Transcript
        items={[settledUser, settledReply, secondUser, { ...growing, text: 'hello world' }]}
        running
        onOpenFile={() => {}}
      />,
    )
    expect(document.querySelector('[data-turn-key="input:1"]')).toBe(firstTurnEl)
    expect(screen.getByText('hello world')).toBeDefined()
  })

  it('draws a context projection divider where the compaction landed', () => {
    render(<Transcript running={false} items={[
      { kind: 'user', text: 'task', key: 'input:1' },
      {
        kind: 'projection', key: 'projection:1:auto_threshold:10000:5000:', id: '1:auto_threshold:10000:5000:',
        viewGeneration: 1, trigger: 'auto_threshold', beforeTokens: 10000, afterTokens: 5000,
        omittedRanges: [], afterConversationSeq: 1,
      },
    ]} />)
    expect(screen.getByText('gen 1')).toBeDefined()
    expect(screen.getByText('10k → 5k')).toBeDefined()
  })

  it('shows the running row at the tail only while a turn runs', () => {
    const { container, rerender } = render(<Transcript items={ITEMS} running={false} workState="thinking" />)
    expect(container.querySelector('[data-running-status]')).toBeNull()
    rerender(<Transcript items={ITEMS} running workState="thinking" />)
    const row = container.querySelector('[data-running-status]')
    expect(row).not.toBeNull()
    expect(row?.textContent).toContain('思考中')
  })
})
