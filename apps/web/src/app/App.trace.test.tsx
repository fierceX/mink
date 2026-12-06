import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api, type ApiResponse, type SessionLiveState, type SessionSummary } from '../data/api.ts'
import type { TracePayload } from '../data/trace.ts'
import { App } from './App.tsx'

/**
 * The trajectory view at the real shell: it is opened from the palette, from
 * `/trace` and from a context projection's divider, it covers the column
 * without unmounting the transcript, and a hardware back closes the palette
 * before anything else.
 */

const streams = vi.hoisted(() => [] as ((event: Record<string, unknown>) => void)[])
vi.mock('../data/sse.ts', () => ({
  SseClient: class {
    constructor(_id: string, onChange: (event: Record<string, unknown>) => void) {
      streams.push(onChange)
    }
    connect(): void {}
    close(): void {}
  },
}))

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  streams.length = 0
  localStorage.clear()
  window.history.replaceState(null, '', '/')
})

function session(id: string): SessionSummary {
  return {
    id,
    project_key: 'p',
    cwd: '/tmp/p',
    title: id,
    alias: null,
    status: 'free',
    corrupt: false,
    created_at: '',
    updated_at: '',
    modified_secs: 0,
    path: '',
  }
}

function ok<T>(data: T): ApiResponse<T> {
  return { code: 200, message: '', data }
}

function live(id: string): SessionLiveState & { snapshot: boolean } {
  return { id, open: true, running: false, snapshot: true }
}

const TRACE: TracePayload = {
  session_id: 'A',
  summary: {
    duration_ms: 1200, sessions: 1, turns: 1, llm_calls: 1, tool_calls: 0, ptc_calls: 0,
    compactions: 0, subagents: 0, errors: 0, estimated_spans: 0,
    input_tokens: 10, cache_read_tokens: 90, cache_creation_tokens: 0, output_tokens: 5, cache_hit_rate: 0.9,
  },
  turns: [{
    turn_index: 1, prompt_preview: '把工作台重建起来', duration_ms: 1200, status: 'ok', internal: false,
    tool_calls: 0, tool_errors: 0, cache_hit_rate: 0.9, projection_generation: null, projection_delta_pct: null, spans: [],
  }],
}

/** Open one session at the shell and answer its snapshot with one user turn. */
async function openSession(id = 'A'): Promise<void> {
  // The docked composer seat reads the viewport; jsdom has no media queries.
  vi.stubGlobal('matchMedia', (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener: () => {},
    removeEventListener: () => {},
    addListener: () => {},
    removeListener: () => {},
    dispatchEvent: () => false,
  }))
  vi.spyOn(api, 'version').mockResolvedValue(ok({ bundle: '' }))
  vi.spyOn(api, 'openSession').mockResolvedValue(ok(live(id)))
  vi.spyOn(api, 'modelChoices').mockResolvedValue(ok({ model: 'm', resolved: 'm', choices: [] }))
  vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session(id)]))
  render(<App />)
  await waitFor(() => { expect(screen.getByText(id)).toBeDefined() })
  fireEvent.click(screen.getByText(id))
  await waitFor(() => { expect(streams.length).toBe(1) })
  act(() => {
    streams[0]!({
      type: 'session_snapshot',
      generation: id,
      stream_sequence: 1,
      conversation: [{ seq: 1, role: 'user', content: '把工作台重建起来' }],
      inputs: [],
      running: false,
      phase: 'idle',
      progress: [],
    })
  })
  await waitFor(() => { expect(screen.getByLabelText('输入消息')).toBeDefined() })
}

describe('trajectory view at the shell', () => {
  it('offers no session-level entries on the home page', async () => {
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: false, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }))
    vi.spyOn(api, 'version').mockResolvedValue(ok({ bundle: '' }))
    vi.spyOn(api, 'modelChoices').mockResolvedValue(ok({ model: 'm', resolved: 'm', choices: [] }))
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('A')]))
    render(<App />)
    await waitFor(() => { expect(screen.getByText('A')).toBeDefined() })

    fireEvent.keyDown(window, { key: 'k', metaKey: true })
    await screen.findByRole('textbox', { name: '搜索命令' })
    // Nothing here belongs to a session, so running one of these would only
    // move state the reader cannot see yet.
    expect(screen.queryByRole('option', { name: /打开轨迹|文件工作台|工具输出|任务与计划|目标详情|诊断/ })).toBeNull()
    expect(screen.getByRole('option', { name: /打开设置/ })).toBeDefined()
  })

  it('opens from the header entry', async () => {
    await openSession()
    vi.spyOn(api, 'trace').mockResolvedValue(ok(TRACE))
    fireEvent.click(screen.getByRole('button', { name: '轨迹' }))
    expect(await screen.findByRole('button', { name: '返回对话' })).toBeDefined()
    // The overlay's own way back takes over while it covers the column.
    expect(screen.queryByRole('button', { name: '轨迹' })).toBeNull()
  })

  it('opens a projection divider at the turn that owns it', async () => {
    await openSession()
    vi.spyOn(api, 'trace').mockResolvedValue(ok({
      ...TRACE,
      turns: [{ ...TRACE.turns[0]!, projection_generation: 2, projection_delta_pct: -67 }],
    }))
    vi.spyOn(Element.prototype, 'scrollIntoView').mockImplementation(() => {})
    act(() => {
      streams[0]!({
        type: 'context_projection',
        trigger: 'model_tool',
        outcome: 'committed',
        view_generation: 2,
        before_tokens: 90_000,
        after_tokens: 30_000,
        after_conversation_seq: 1,
        generation: 'A',
        stream_sequence: 2,
      })
    })
    fireEvent.click(await screen.findByRole('button', { name: '在轨迹中查看' }))
    await screen.findByRole('button', { name: '返回对话' })
    await waitFor(() => {
      expect(document.querySelector('[data-turn-index="1"]')?.getAttribute('data-focused')).toBe('true')
    })
  })
  it('opens from the palette over the transcript and returns to it', async () => {
    await openSession()
    const trace = vi.spyOn(api, 'trace').mockResolvedValue(ok(TRACE))
    fireEvent.keyDown(window, { key: 'k', metaKey: true })
    fireEvent.click(await screen.findByRole('option', { name: /打开轨迹/ }))
    expect(await screen.findByText('轨迹')).toBeDefined()
    expect(trace).toHaveBeenCalledWith('A', 'p')
    // The transcript is covered, not unmounted: the composer is still there.
    expect(screen.getByLabelText('输入消息')).toBeDefined()

    fireEvent.click(screen.getByRole('button', { name: '返回对话' }))
    await waitFor(() => { expect(screen.queryByText('轨迹')).toBeNull() })
    expect(screen.getByLabelText('输入消息')).toBeDefined()
  })

  it('opens for the /trace command', async () => {
    await openSession()
    vi.spyOn(api, 'trace').mockResolvedValue(ok(TRACE))
    const field = screen.getByLabelText('输入消息')
    fireEvent.change(field, { target: { value: '/trace' } })
    fireEvent.keyDown(field, { key: 'Enter' })
    expect(await screen.findByText('轨迹')).toBeDefined()
  })

  it('opens from a context projection divider', async () => {
    await openSession()
    vi.spyOn(api, 'trace').mockResolvedValue(ok(TRACE))
    act(() => {
      streams[0]!({
        type: 'context_projection',
        trigger: 'model_tool',
        outcome: 'committed',
        view_generation: 2,
        before_tokens: 90_000,
        after_tokens: 30_000,
        after_conversation_seq: 1,
        generation: 'A',
        stream_sequence: 2,
      })
    })
    fireEvent.click(await screen.findByRole('button', { name: '在轨迹中查看' }))
    expect(await screen.findByText('轨迹')).toBeDefined()
  })

  it('closes the palette first on a hardware back', async () => {
    await openSession()
    const closeApp = vi.fn()
    vi.stubGlobal('minkNative', { closeApp })
    fireEvent.keyDown(window, { key: 'k', metaKey: true })
    expect(await screen.findByRole('textbox', { name: '搜索命令' })).toBeDefined()
    act(() => { window.dispatchEvent(new Event('mink-back')) })
    await waitFor(() => { expect(screen.queryByRole('textbox', { name: '搜索命令' })).toBeNull() })
    expect(closeApp).not.toHaveBeenCalled()
  })

  it('leaves the trajectory view on a hardware back before the app', async () => {
    await openSession()
    vi.spyOn(api, 'trace').mockResolvedValue(ok(TRACE))
    const closeApp = vi.fn()
    vi.stubGlobal('minkNative', { closeApp })
    fireEvent.keyDown(window, { key: 'k', metaKey: true })
    fireEvent.click(await screen.findByRole('option', { name: /打开轨迹/ }))
    await screen.findByText('轨迹')
    act(() => { window.dispatchEvent(new Event('mink-back')) })
    await waitFor(() => { expect(screen.queryByText('轨迹')).toBeNull() })
    expect(closeApp).not.toHaveBeenCalled()
  })

  it('closes the trajectory view when switching sessions or starting a new task', async () => {
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: false, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }))
    vi.spyOn(api, 'version').mockResolvedValue(ok({ bundle: '' }))
    vi.spyOn(api, 'openSession').mockImplementation(async (id: string) => ok(live(id)))
    vi.spyOn(api, 'modelChoices').mockResolvedValue(ok({ model: 'm', resolved: 'm', choices: [] }))
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('A'), session('B')]))
    vi.spyOn(api, 'trace').mockResolvedValue(ok(TRACE))
    render(<App />)
    await waitFor(() => { expect(screen.getByText('A')).toBeDefined() })

    fireEvent.click(screen.getByText('A'))
    await waitFor(() => { expect(streams.length).toBe(1) })
    act(() => {
      streams[0]!({
        type: 'session_snapshot',
        generation: 'A',
        stream_sequence: 1,
        conversation: [{ seq: 1, role: 'user', content: '把工作台重建起来' }],
        inputs: [],
        running: false,
        phase: 'idle',
        progress: [],
      })
    })
    await waitFor(() => { expect(screen.getByLabelText('输入消息')).toBeDefined() })

    fireEvent.click(screen.getByRole('button', { name: '轨迹' }))
    expect(await screen.findByRole('button', { name: '返回对话' })).toBeDefined()

    // Switching to another session closes the open trajectory overlay.
    fireEvent.click(screen.getByText('B'))
    await waitFor(() => { expect(screen.queryByRole('button', { name: '返回对话' })).toBeNull() })

    // Open trajectory again in B, then start composing a new task via palette.
    await waitFor(() => { expect(streams.length).toBe(2) })
    act(() => {
      streams[1]!({
        type: 'session_snapshot',
        generation: 'B',
        stream_sequence: 1,
        conversation: [{ seq: 1, role: 'user', content: 'session B' }],
        inputs: [],
        running: false,
        phase: 'idle',
        progress: [],
      })
    })
    await waitFor(() => { expect(screen.getByRole('button', { name: '轨迹' })).toBeDefined() })
    fireEvent.click(screen.getByRole('button', { name: '轨迹' }))
    expect(await screen.findByRole('button', { name: '返回对话' })).toBeDefined()

    fireEvent.keyDown(window, { key: 'k', metaKey: true })
    fireEvent.click(await screen.findByRole('option', { name: /新建任务/ }))
    await waitFor(() => { expect(screen.queryByRole('button', { name: '返回对话' })).toBeNull() })
  })
})
