import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api, type SessionSummary } from '../../data/api.ts'
import type { TracePayload } from '../../data/trace.ts'
import { TrajectoryView } from './TrajectoryView.tsx'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

const SESSION: SessionSummary = {
  project_key: 'demo',
  corrupt: false,
  id: 's1',
  alias: null,
  title: '工作台',
  cwd: '/tmp/demo',
  created_at: '',
  updated_at: '',
  modified_secs: null,
  status: 'free',
  path: '/tmp/demo/s1',
}

const PAYLOAD: TracePayload = {
  session_id: 's1',
  summary: {
    duration_ms: 65_000, sessions: 2, turns: 2, llm_calls: 3, tool_calls: 4, ptc_calls: 0,
    compactions: 1, subagents: 1, errors: 1, estimated_spans: 1,
    input_tokens: 1000, cache_read_tokens: 9000, cache_creation_tokens: 0, output_tokens: 500,
    cache_hit_rate: 0.9,
  },
  turns: [
    {
      turn_index: 1, prompt_preview: '把工作台重建起来', duration_ms: 1200, status: 'ok', internal: false,
      tool_calls: 2, tool_errors: 1, cache_hit_rate: 0.8, projection_generation: null, projection_delta_pct: null,
      spans: [
        { id: 'a', parent_id: null, kind: 'llm_request', label: 'deepseek-flash', start_pct: 0, width_pct: 40, duration_ms: 480, status: 'ok', depth: 0, timing_source: 'observed',
          meta: { model: 'deepseek-flash', input_tokens: 1000, cache_read_tokens: 9000, cache_creation_tokens: 0, output_tokens: 500 } },
        { id: 'b', parent_id: 'a', kind: 'tool_call', label: 'Bash', start_pct: 40, width_pct: 60, duration_ms: 720, status: 'error', depth: 1, timing_source: 'estimated',
          meta: { tool: 'Bash', tool_status: { state: 'failed', reason: 'exit 1' }, exit_code: 1 } },
        { id: 'c', parent_id: 'b', kind: 'llm_request', label: 'deepseek-flash', start_pct: 50, width_pct: 20, duration_ms: 200, status: 'ok', depth: 2, timing_source: 'observed',
          meta: { model: 'deepseek-flash', input_tokens: 900, cache_read_tokens: 100, cache_creation_tokens: 0, output_tokens: 40 } },
      ],
    },
    {
      turn_index: 2, prompt_preview: '', duration_ms: 300, status: 'ok', internal: true,
      tool_calls: 0, tool_errors: 0, cache_hit_rate: null, projection_generation: 2, projection_delta_pct: -50, spans: [],
    },
  ],
}

const ok = (data: TracePayload = PAYLOAD) => ({ code: 200, message: '', data })

describe('TrajectoryView', () => {
  it('focuses the turn that owns the projection generation', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    const scroll = vi.spyOn(Element.prototype, 'scrollIntoView').mockImplementation(() => {})
    render(<TrajectoryView session={SESSION} onClose={() => {}} focusViewGeneration={2} />)
    await waitFor(() => {
      expect(document.querySelector('[data-turn-index="2"]')?.getAttribute('data-focused')).toBe('true')
    })
    expect(scroll).toHaveBeenCalled()
    expect(document.querySelector('[data-turn-index="1"]')?.getAttribute('data-focused')).toBeNull()
    // Turns start collapsed; the one a divider asked for is the exception.
    expect(document.querySelector('[data-turn-index="2"] [aria-expanded]')?.getAttribute('aria-expanded')).toBe('true')
    expect(document.querySelector('[data-turn-index="1"] [aria-expanded]')?.getAttribute('aria-expanded')).toBe('false')
  })

  it('focuses the turn whose own compaction span owns an older generation', async () => {
    // One long turn can project twice: the turn's scalar keeps the newest
    // generation, so an older divider has to find its own span.
    const first = PAYLOAD.turns[0]!
    vi.spyOn(api, 'trace').mockResolvedValue(ok({
      ...PAYLOAD,
      turns: [{
        ...first,
        projection_generation: 3,
        projection_delta_pct: -40,
        spans: [...first.spans, {
          id: 'c2', parent_id: null, kind: 'compaction', label: '投影 gen 2',
          start_pct: 10, width_pct: 5, duration_ms: 120, status: 'ok', depth: 0,
          timing_source: 'observed', meta: { view_generation: 2, projection_outcome: 'committed' },
        }],
      }],
    }))
    render(<TrajectoryView session={SESSION} onClose={() => {}} focusViewGeneration={2} />)
    await waitFor(() => {
      expect(document.querySelector('[data-turn-index="1"]')?.getAttribute('data-focused')).toBe('true')
    })
  })

  it('offers the HTML export only where a download can happen', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    const { unmount } = render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    await screen.findByText('#1')
    // A browser opens its own tab and downloads it itself.
    const browserLink = screen.getByRole('link', { name: '导出 HTML' })
    expect(browserLink.getAttribute('target')).toBe('_blank')
    unmount()

    // An ArkWeb host without a download delegate would swallow the press
    // without a trace: there it is not offered at all.
    vi.stubGlobal('minkNative', { closeApp: () => {} })
    const plain = render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    await screen.findByText('#1')
    expect(screen.queryByRole('link', { name: '导出 HTML' })).toBeNull()
    expect(screen.getByRole('button', { name: '返回对话' })).toBeDefined()
    plain.unmount()

    // A host that registers a delegate declares it, and the link comes back.
    // It must ask for a download rather than a new window: ArkWeb with no
    // `onWindowNew` arbitrates `_blank` as a window, and a bare in-frame link
    // would replace the app with the server's JSON error when the session is gone.
    vi.stubGlobal('minkNative', { closeApp: () => {}, canDownload: () => true })
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    await screen.findByText('#1')
    const nativeLink = screen.getByRole('link', { name: '导出 HTML' })
    expect(nativeLink.getAttribute('target')).toBeNull()
    expect(nativeLink.getAttribute('download')).not.toBeNull()
    expect(nativeLink.getAttribute('href')).toContain('format=html')
  })

  it('focuses nothing when no turn owns the generation', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    render(<TrajectoryView session={SESSION} onClose={() => {}} focusViewGeneration={9} />)
    await screen.findByText('#2')
    expect(document.querySelector('[data-focused]')).toBeNull()
  })
  it('reads the counters and the waterfall of every turn', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    expect(await screen.findByText('把工作台重建起来')).toBeDefined()
    expect(screen.getByText('1m 05s')).toBeDefined()
    expect(screen.getByText('90%')).toBeDefined()
    // The projection the turn recorded is named with its delta.
    expect(screen.getByText(/投影 gen 2（-50%）/)).toBeDefined()

    fireEvent.click(screen.getByRole('button', { name: /#1/ }))
    // The counter and the span's own kind both name it.
    expect(screen.getAllByText('模型请求')).toHaveLength(3)
    expect(screen.getAllByText('deepseek-flash')).toHaveLength(2)
    // An interpolated interval is labelled; a measured one is not.
    expect(screen.getAllByText('估算')).toHaveLength(1)
  })

  it('reads each call\'s own tokens, cache hit and outcome', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    fireEvent.click(await screen.findByRole('button', { name: /#1/ }))

    const first = screen.getByText('in:1k out:500 · 命中 90.0%')
    expect(first.getAttribute('title')).toBe('input 1000 · cache read 9000 · cache create 0 · output 500')
    expect(first.getAttribute('data-usage-warn')).toBeNull()
    // A request whose prefix cache broke is marked, not just shown.
    const low = screen.getByText('in:900 out:40 · 命中 10.0%')
    expect(low.getAttribute('data-usage-warn')).toBe('true')

    // The summary strip counts errors too; the row names this call's own.
    expect(document.querySelector('[data-span-status="error"] [class*="wfBadge"]')?.textContent).toBe('错误')
    expect(screen.getByText('退出码 1 · 失败').getAttribute('title')).toBe('exit 1')
  })

  it('draws nested calls one step deeper than the call that made them', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    fireEvent.click(await screen.findByRole('button', { name: /#1/ }))

    const rows = Array.from(document.querySelectorAll('[data-span-kind]'))
    expect(rows.map(row => row.getAttribute('data-depth'))).toEqual(['0', '1', '2'])
    const indents = rows.map(row => (row.querySelector('[class*="wfLabel"]') as HTMLElement).style.paddingLeft)
    expect(indents).toEqual(['0px', '12px', '24px'])
  })

  it('offers a turn to the transcript only when it has a row there', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    const located: unknown[] = []
    render(<TrajectoryView session={SESSION} onClose={() => {}} onLocateTurn={target => { located.push(target) }} />)
    const buttons = await screen.findAllByRole('button', { name: '定位到对话' })
    expect(buttons).toHaveLength(1)
    fireEvent.click(buttons[0]!)
    expect(located).toEqual([{ turnIndex: 1, promptPreview: '把工作台重建起来', internal: false }])
  })

  it('retries a failed read', async () => {
    const trace = vi.spyOn(api, 'trace')
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValue(ok())
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    expect((await screen.findByRole('alert')).textContent).toContain('network down')
    fireEvent.click(screen.getByRole('button', { name: '重试' }))
    expect(await screen.findByText('把工作台重建起来')).toBeDefined()
    expect(trace).toHaveBeenCalledTimes(2)
  })

  it('says so when the server refuses the read', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue({ code: 404, message: 'session not found', data: null as unknown as TracePayload })
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    expect((await screen.findByRole('alert')).textContent).toContain('session not found')
  })

  it('exports the self-contained HTML report and leaves the view on request', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    const closed: boolean[] = []
    render(<TrajectoryView session={SESSION} onClose={() => { closed.push(true) }} />)
    const link = await screen.findByRole('link', { name: '导出 HTML' })
    expect(link.getAttribute('href')).toContain('/api/sessions/s1/trace')
    expect(link.getAttribute('href')).toContain('format=html')
    fireEvent.click(screen.getByRole('button', { name: '返回对话' }))
    expect(closed).toEqual([true])
  })

  it('starts every turn collapsed and expands one on request', async () => {
    vi.spyOn(api, 'trace').mockResolvedValue(ok())
    render(<TrajectoryView session={SESSION} onClose={() => {}} />)
    await screen.findByText('把工作台重建起来')
    expect(document.querySelectorAll('[data-span-kind]')).toHaveLength(0)

    fireEvent.click(screen.getByRole('button', { name: /#1/ }))
    await waitFor(() => expect(screen.getAllByText('deepseek-flash')).toHaveLength(2))
    fireEvent.click(screen.getByRole('button', { name: /#1/ }))
    await waitFor(() => expect(screen.queryByText('deepseek-flash')).toBeNull())
  })
})
