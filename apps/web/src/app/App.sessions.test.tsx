import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api, type ApiResponse, type ProviderChoice, type SessionLiveState, type SessionSummary } from '../data/api.ts'
import { composeDraftKey, readComposeDraft } from '../data/sessionDraft.ts'
import { App } from './App.tsx'

/**
 * Regressions from the workbench audit (W1, W8) at the real shell: switching
 * between two empty sessions restores the destination draft, and a session can
 * be created in a working directory the reader types even when nothing has been
 * discovered yet.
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

function session(id: string, overrides: Partial<SessionSummary> = {}): SessionSummary {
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
    ...overrides,
  }
}

function ok<T>(data: T): ApiResponse<T> {
  return { code: 200, message: '', data }
}

/** The open endpoint's answer; the shell only reads the `snapshot` flag. */
function live(id: string): SessionLiveState & { snapshot: boolean } {
  return { id, open: true, running: false, snapshot: true }
}

function snapshot(id: string, conversation: Record<string, unknown>[] = []): Record<string, unknown> {
  return {
    type: 'session_snapshot',
    generation: id,
    stream_sequence: 1,
    conversation,
    inputs: [],
    running: false,
    phase: 'idle',
    progress: [],
  }
}

/** The shared mocks the shell needs before a session can be open at all. */
function stubShell(): void {
  vi.spyOn(api, 'version').mockResolvedValue(ok({ bundle: '' }))
  vi.spyOn(api, 'openSession').mockResolvedValue(ok(live('session')))
  vi.spyOn(api, 'modelChoices').mockResolvedValue(ok({ model: 'm', resolved: 'm', choices: [] }))
}

describe('session switching and creation', () => {
  it('restores the destination draft when the sidebar switches between empty sessions', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('A'), session('B')]))
    localStorage.setItem('mink.draft:p:A', 'A 自己的草稿')
    localStorage.setItem('mink.draft:p:B', 'B 自己的草稿')
    render(<App />)
    await waitFor(() => { expect(screen.getByText('A')).toBeDefined() })

    fireEvent.click(screen.getByText('A'))
    await waitFor(() => { expect(streams.length).toBe(1) })
    act(() => { streams[0](snapshot('A')) })
    const field = (): HTMLTextAreaElement => screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field(), { target: { value: 'A 自己的草稿' } })

    fireEvent.click(screen.getByText('B'))
    await waitFor(() => { expect(streams.length).toBe(2) })
    act(() => { streams[1](snapshot('B')) })
    // B's composer mounts with B's identity: the draft it starts from is B's,
    // not the text the reader typed in A.
    expect(field().value).toBe('B 自己的草稿')
  })

  it('creates the session only on the first send, with the first prompt as its title', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    const created = session('fresh', { cwd: '/tmp/fresh', title: '新目录里的任务' })
    const create = vi.spyOn(api, 'createSession').mockResolvedValue(ok(created))
    const submit = vi.spyOn(api, 'submitInput').mockResolvedValue(ok({} as never))
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))

    // Opening a project is browser-only: no session request yet.
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    expect(create).not.toHaveBeenCalled()

    const field = screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field, { target: { value: '新目录里的任务' } })
    const compose = await waitFor(() => {
      const stored = JSON.parse(localStorage.getItem('mink.compose:/tmp/fresh') ?? '{}') as { requestId?: string }
      expect(stored.requestId).toMatch(/[0-9a-f-]{36}/)
      return stored
    })
    fireEvent.keyDown(field, { key: 'Enter' })

    await waitFor(() => { expect(create).toHaveBeenCalledTimes(1) })
    const request = create.mock.calls[0]![0]
    expect(request.cwd).toBe('/tmp/fresh')
    expect(request.firstPrompt).toBe('新目录里的任务')
    expect(request.draftId).toMatch(/^draft-/)
    await waitFor(() => { expect(submit).toHaveBeenCalledTimes(1) })
    expect(submit.mock.calls[0]![1]).toMatchObject({
      request_id: compose.requestId,
      text: '新目录里的任务',
      target_turn_id: null,
      attachment_ids: [],
    })
  })

  it('opens a new session before uploading its first-send images', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    const order: string[] = []
    vi.spyOn(api, 'createSession').mockImplementation(async () => {
      order.push('create')
      return ok(session('fresh', { cwd: '/tmp/fresh', project_key: 'p' }))
    })
    vi.spyOn(api, 'openSession').mockImplementation(async (id) => {
      if (id === 'fresh' && !order.includes('open')) order.push('open')
      return ok(live(id))
    })
    vi.spyOn(api, 'upload').mockImplementation(async () => {
      order.push('upload')
      return ok({ id: 'attachment-1', name: 'tiny.png' } as never)
    })
    vi.spyOn(api, 'submitInput').mockImplementation(async () => {
      order.push('submit')
      return ok({} as never)
    })
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    fireEvent.change(screen.getByLabelText('选择图片'), {
      target: { files: [new File(['image'], 'tiny.png', { type: 'image/png' })] },
    })
    const field = screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field, { target: { value: '带图的首条消息' } })
    fireEvent.keyDown(field, { key: 'Enter' })

    await waitFor(() => { expect(order).toEqual(['create', 'open', 'upload', 'submit']) })
    expect(localStorage.getItem('mink.attachments:p:fresh')).toBe('[]')
  })

  it('keeps attachments added while the first-send receipt is pending', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', { cwd: '/tmp/fresh', project_key: 'p' })))
    vi.spyOn(api, 'upload').mockResolvedValue(ok({ id: 'attachment-1', name: 'tiny.png' } as never))
    let resolveSubmit!: (value: ApiResponse<never>) => void
    const submit = vi.spyOn(api, 'submitInput').mockImplementation(() => new Promise((resolve) => {
      resolveSubmit = resolve
    }))
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    fireEvent.change(screen.getByLabelText('选择图片'), {
      target: { files: [new File(['image'], 'tiny.png', { type: 'image/png' })] },
    })
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '带图的首条消息' } })
    fireEvent.keyDown(screen.getByLabelText('输入消息'), { key: 'Enter' })
    await waitFor(() => { expect(submit).toHaveBeenCalledTimes(1) })

    const key = 'mink.attachments:p:fresh'
    const first = JSON.parse(localStorage.getItem(key) ?? '[]') as Array<Record<string, string>>
    expect(first).toHaveLength(1)
    const later = { key: 'later-1', id: 'attachment-2', name: 'later.png' }
    localStorage.setItem(key, JSON.stringify([...first, later]))

    await act(async () => {
      resolveSubmit(ok({} as never))
    })
    await waitFor(() => {
      expect(JSON.parse(localStorage.getItem(key) ?? '[]')).toEqual([later])
    })
  })

  it('does not overwrite a draft typed after the first send started', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', {
      cwd: '/tmp/fresh', title: '新目录里的任务', project_key: 'p',
    })))
    let resolveSubmit!: (value: ApiResponse<never>) => void
    const submit = vi.spyOn(api, 'submitInput').mockImplementation(() => new Promise((resolve) => {
      resolveSubmit = resolve
    }))
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '旧正文' } })
    fireEvent.keyDown(screen.getByLabelText('输入消息'), { key: 'Enter' })
    await waitFor(() => { expect(submit).toHaveBeenCalledTimes(1) })

    localStorage.setItem('mink.draft:p:fresh', '后来输入')
    await act(async () => {
      resolveSubmit({ code: 500, message: '首轮入口拒绝', data: undefined as never })
    })
    await waitFor(() => {
      expect(screen.getByText('会话已创建，但首条消息提交失败：首轮入口拒绝')).toBeDefined()
    })
    expect(localStorage.getItem('mink.draft:p:fresh')).toBe('后来输入')
    expect((screen.getByLabelText('输入消息') as HTMLTextAreaElement).value).toBe('后来输入')
  })

  it('forgets the composing ids once the first send is accepted', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', {
      cwd: '/tmp/fresh', title: '新目录里的任务', project_key: 'p',
    })))
    vi.spyOn(api, 'submitInput').mockResolvedValue(ok({} as never))
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '新目录里的任务' } })
    const sent = JSON.parse(localStorage.getItem(composeDraftKey('/tmp/fresh')) ?? '{}') as Record<string, string>
    fireEvent.keyDown(screen.getByLabelText('输入消息'), { key: 'Enter' })

    await waitFor(() => { expect(api.submitInput).toHaveBeenCalledTimes(1) })
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).toBeNull() })
    // The conversation exists now, so its draft id and admission id are spent.
    // Reusing them would resolve the same session and then refuse the new words
    // as "request ID conflicts with an existing input".
    expect(localStorage.getItem(composeDraftKey('/tmp/fresh'))).toBeNull()
    const next = readComposeDraft('/tmp/fresh')
    expect(next.draftId).not.toBe(sent.draftId)
    expect(next.requestId).not.toBe(sent.requestId)
  })

  it('forgets the composing ids after a refused first send', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', { cwd: '/tmp/fresh', project_key: 'p' })))
    vi.spyOn(api, 'submitInput').mockResolvedValue({
      code: 409, message: 'request ID conflicts with an existing input', data: undefined as never,
    })
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '新目录里的任务' } })
    fireEvent.keyDown(screen.getByLabelText('输入消息'), { key: 'Enter' })

    await waitFor(() => {
      expect(screen.getByText(/首条消息提交失败：request ID conflicts/)).toBeDefined()
    })
    // The session exists even though the input was refused; keeping the
    // composing record would make every later new conversation in this project
    // repeat the same refusal.
    expect(localStorage.getItem(composeDraftKey('/tmp/fresh'))).toBeNull()
  })

  it('keeps completed first-send uploads as session drafts when a later upload fails', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', {
      cwd: '/tmp/fresh', project_key: 'p',
    })))
    let uploadCount = 0
    vi.spyOn(api, 'upload').mockImplementation(async () => {
      uploadCount += 1
      if (uploadCount === 1) return ok({ id: 'attachment-1' } as never)
      return { code: 413, message: '第二张图片上传失败', data: undefined as never }
    })
    const submit = vi.spyOn(api, 'submitInput').mockResolvedValue(ok({} as never))
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    fireEvent.change(screen.getByLabelText('选择图片'), {
      target: { files: [
        new File(['first'], 'first.png', { type: 'image/png' }),
        new File(['second'], 'second.png', { type: 'image/png' }),
      ] },
    })
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '带两张图' } })
    fireEvent.keyDown(screen.getByLabelText('输入消息'), { key: 'Enter' })

    await waitFor(() => { expect(screen.getByText('会话已创建，但附件上传失败：第二张图片上传失败')).toBeDefined() })
    expect(submit).not.toHaveBeenCalled()
    expect(JSON.parse(localStorage.getItem('mink.attachments:p:fresh') ?? '[]')).toEqual([
      { key: 'stored-attachment-1-1', id: 'attachment-1', name: 'first.png' },
    ])
  })

  it('does not let a late first-send response take over a later session selection', async () => {
    vi.stubGlobal('matchMedia', (media: string) => ({
      media,
      matches: false,
      onchange: null,
      addListener: () => {},
      removeListener: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
      dispatchEvent: () => false,
    }))
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('B')]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    let resolveCreate!: (value: ApiResponse<SessionSummary>) => void
    vi.spyOn(api, 'createSession').mockImplementation(() => new Promise((resolve) => {
      resolveCreate = resolve
    }))
    vi.spyOn(api, 'submitInput').mockResolvedValue(ok({} as never))
    render(<App />)

    await waitFor(() => { expect(screen.getByText('B')).toBeDefined() })
    fireEvent.click(screen.getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    const field = screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field, { target: { value: '迟到的首条消息' } })
    fireEvent.keyDown(field, { key: 'Enter' })
    await waitFor(() => { expect(resolveCreate).toBeTypeOf('function') })

    fireEvent.click(screen.getByText('B'))
    await waitFor(() => {
      expect(new URLSearchParams(window.location.search).get('session')).toBe('B')
    })
    await waitFor(() => { expect(streams.length).toBeGreaterThan(0) })
    const bStreamCount = streams.length
    act(() => { streams[bStreamCount - 1]!(snapshot('B', [
      { seq: 1, role: 'user', content: 'B 会话仍在当前视图' },
    ])) })
    await waitFor(() => { expect(screen.getByText('B 会话仍在当前视图')).toBeDefined() })
    await act(async () => {
      resolveCreate(ok(session('fresh', { cwd: '/tmp/fresh', project_key: 'p' })))
    })
    await waitFor(() => { expect(api.submitInput).toHaveBeenCalled() })
    expect(new URLSearchParams(window.location.search).get('session')).toBe('B')
    expect(screen.getByText('B 会话仍在当前视图')).toBeDefined()
    expect(streams).toHaveLength(bStreamCount)
  })

  it('shows a post-creation first-send failure inside the adopted conversation', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', {
      cwd: '/tmp/fresh', title: '新目录里的任务', project_key: 'p',
    })))
    vi.spyOn(api, 'submitInput').mockResolvedValue({ code: 500, message: '首轮入口拒绝', data: undefined as never })
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    const field = screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field, { target: { value: '新目录里的任务' } })
    fireEvent.keyDown(field, { key: 'Enter' })

    await waitFor(() => {
      expect(screen.getByText('会话已创建，但首条消息提交失败：首轮入口拒绝')).toBeDefined()
    })
    // The text is recoverable as the adopted session's draft, and the error is
    // no longer only in a sidebar notice that a phone may have closed.
    expect((screen.getByLabelText('输入消息') as HTMLTextAreaElement).value).toBe('新目录里的任务')
  })

  it('keeps the composing view and the typed text when creation is refused', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/nope', project_key: 'p', name: 'nope' }))
    vi.spyOn(api, 'createSession').mockResolvedValue({ code: 400, message: '工作目录不可用', data: undefined as never })
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/nope' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))

    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    const field = screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field, { target: { value: '保留这段文字' } })
    fireEvent.keyDown(field, { key: 'Enter' })

    await waitFor(() => { expect(screen.getByRole('alert').textContent).toBe('工作目录不可用') })
    expect(document.querySelector('[data-new-conversation]')).not.toBeNull()
    expect((screen.getByLabelText('输入消息') as HTMLTextAreaElement).value).toBe('保留这段文字')
  })

  it('keeps the typed directory when the new-project validation fails', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue({ code: 400, message: '工作目录不可用', data: undefined as never })
    render(<App />)

    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/nope' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))

    await waitFor(() => { expect(screen.getByRole('alert').textContent).toBe('工作目录不可用') })
    // The dialog stays open with the path the reader typed, so it can be fixed
    // in place instead of being retyped.
    expect((screen.getByLabelText('工作目录') as HTMLInputElement).value).toBe('/nope')
  })
})

describe('goal command effects', () => {
  it('re-reads the goal when a slash command changed it', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('A')]))
    const goalRead = vi.spyOn(api, 'goal').mockResolvedValue(ok({ goal: null, driven: false, verifier: false }))
    const budget = vi.spyOn(api, 'goalAction').mockResolvedValue(ok({
      goal: { id: 'g1', revision: 2, status: 'active', phase: 'idle' },
    }))
    render(<App />)
    await waitFor(() => { expect(screen.getByText('A')).toBeDefined() })
    fireEvent.click(screen.getByText('A'))
    await waitFor(() => { expect(streams.length).toBe(1) })
    act(() => {
      streams[0]({
        ...snapshot('A'),
        goal: { id: 'g1', revision: 1, status: 'active', phase: 'idle' },
      })
    })

    const field = screen.getByLabelText('输入消息') as HTMLTextAreaElement
    fireEvent.change(field, { target: { value: '/goal budget 5 60' } })
    fireEvent.keyDown(field, { key: 'Enter' })

    await waitFor(() => { expect(budget).toHaveBeenCalled() })
    // The command answered with the new revision, so the shell re-reads the
    // authoritative goal instead of waiting for the lifecycle event.
    await waitFor(() => { expect(goalRead).toHaveBeenCalledWith('A', 'p') })
  })
})

describe('goal bar failures', () => {
  async function openGoalSession(): Promise<void> {
    // The shell keeps the selected session in the query string; a previous
    // test's selection must not make `A` ambiguous with its breadcrumb.
    window.history.replaceState(null, '', '/')
    // jsdom has no matchMedia, and the session browser consults it while a row
    // is selected.
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: false,
      media: query,
      onchange: null,
      addListener: () => {},
      removeListener: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
      dispatchEvent: () => false,
    }))
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('A')]))
    render(<App />)
    await waitFor(() => { expect(screen.getByText('A')).toBeDefined() })
    fireEvent.click(screen.getByText('A'))
    await waitFor(() => { expect(streams.length).toBe(1) })
    act(() => {
      streams[0]({
        ...snapshot('A'),
        // A blank session shows the hero instead of the composer seat, and the
        // goal bar lives beside the composer: history is what puts it on screen.
        conversation: [{ seq: 1, role: 'user', content: '任务' }],
        goal: { id: 'g1', revision: 1, status: 'active', phase: 'idle' },
      })
    })
  }

  function goalBarError(): string | undefined {
    return document.querySelector('[data-goal-bar] [role="alert"]')?.textContent ?? undefined
  }

  it('shows a rejected goal action instead of an unhandled rejection', async () => {
    const action = vi.spyOn(api, 'goalAction').mockRejectedValue(new Error('Failed to fetch'))
    await openGoalSession()

    fireEvent.click(screen.getByRole('button', { name: '暂停目标' }))
    await waitFor(() => { expect(action).toHaveBeenCalled() })
    // A transport failure is a reader-visible error line, not a silent no-op.
    await waitFor(() => { expect(goalBarError()).toContain('Failed to fetch') })
  })

  it('shows the refusal receipt a goal action returned', async () => {
    vi.spyOn(api, 'goalAction').mockResolvedValue({
      code: 409,
      message: 'stale goal ID or revision; reread goal_snapshot',
      data: null,
    } as unknown as Awaited<ReturnType<typeof api.goalAction>>)
    await openGoalSession()

    fireEvent.click(screen.getByRole('button', { name: '暂停目标' }))
    await waitFor(() => {
      expect(goalBarError()).toContain('stale goal ID or revision')
    })
  })
})

describe('keyboard shortcuts and document title', () => {
  it('syncs document title and interrupts on Cmd/Ctrl+.', async () => {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([session('A', { title: 'My Session' })]))
    const interrupt = vi.spyOn(api, 'interrupt').mockResolvedValue(ok({ id: 'A', interrupted: true }))
    render(<App />)
    await waitFor(() => { expect(screen.getByText('My Session')).toBeDefined() })

    fireEvent.click(screen.getByText('My Session'))
    await waitFor(() => { expect(streams.length).toBe(1) })
    expect(document.title).toContain('My Session')

    act(() => {
      streams[0]({ ...snapshot('A'), running: true, current_turn: 'turn-1' })
    })
    fireEvent.keyDown(window, { key: '.', ctrlKey: true })
    await waitFor(() => { expect(interrupt).toHaveBeenCalledWith('A', 'p', 'A', 'turn-1') })
  })
})

describe('choice made before the session exists', () => {
  const catalog: { default: string | null; providers: ProviderChoice[] } = {
    default: 'hosted',
    providers: [
      { provider: 'hosted', model: 'flash', available: true, aliases: { flash: 'deepseek-v4-flash' } },
      { provider: 'local', model: 'local-coder', available: true, aliases: {} },
    ],
  }

  /** Open the composing view of a fresh project and hand back its input. */
  async function openComposing(): Promise<HTMLTextAreaElement> {
    const empty = await waitFor(() => {
      const node = document.querySelector('[data-empty-state]')
      expect(node).not.toBeNull()
      return node as HTMLElement
    })
    fireEvent.click(within(empty).getByRole('button', { name: '新建项目' }))
    fireEvent.change(await screen.findByLabelText('工作目录'), { target: { value: '/tmp/fresh' } })
    fireEvent.click(screen.getByRole('button', { name: '打开目录' }))
    await waitFor(() => { expect(document.querySelector('[data-new-conversation]')).not.toBeNull() })
    return screen.getByLabelText('输入消息') as HTMLTextAreaElement
  }

  /** Pick the local endpoint and its model in the composing view. */
  async function pickLocal(field: HTMLTextAreaElement, text: string): Promise<void> {
    fireEvent.click(await screen.findByRole('button', { name: '当前端点 hosted' }))
    fireEvent.click(screen.getByRole('menuitem', { name: /local/ }))
    fireEvent.click(await screen.findByRole('button', { name: '当前模型 local-coder' }))
    fireEvent.click(screen.getByRole('menuitem', { name: /local-coder/ }))
    fireEvent.change(field, { target: { value: text } })
    fireEvent.keyDown(field, { key: 'Enter' })
  }

  function stubFirstSend(): void {
    stubShell()
    vi.spyOn(api, 'listSessions').mockResolvedValue(ok([]))
    vi.spyOn(api, 'workspace').mockResolvedValue(ok({ cwd: '/tmp/fresh', project_key: 'p', name: 'fresh' }))
    vi.spyOn(api, 'providers').mockResolvedValue(ok(catalog))
    vi.spyOn(api, 'createSession').mockResolvedValue(ok(session('fresh', { cwd: '/tmp/fresh', project_key: 'p' })))
    vi.spyOn(api, 'sessionProvider').mockResolvedValue(ok({ generation: 'g1', provider: 'hosted', providers: [] }))
  }

  it('applies the endpoint and model before the first turn is admitted', async () => {
    stubFirstSend()
    const switched = vi.spyOn(api, 'setProvider').mockResolvedValue(ok({
      provider: 'local',
      model: 'local-coder',
      generation: 'g2',
      warnings: [],
    }))
    const submit = vi.spyOn(api, 'submitInput').mockResolvedValue(ok({} as never))
    render(<App />)

    const field = await openComposing()
    await pickLocal(field, '第一条')

    await waitFor(() => { expect(submit).toHaveBeenCalledTimes(1) })
    // 切换走带 generation 的路由，并把会话前选好的模型一起带上。
    expect(switched).toHaveBeenCalledWith('fresh', 'local', 'g1', 'p', 'local-coder')
  })

  it('keeps the words as the session draft when the choice cannot be applied', async () => {
    stubFirstSend()
    vi.spyOn(api, 'setProvider').mockResolvedValue({
      code: 409,
      message: 'session is busy',
      data: undefined as never,
    })
    const submit = vi.spyOn(api, 'submitInput').mockResolvedValue(ok({} as never))
    render(<App />)

    const field = await openComposing()
    await pickLocal(field, '不该发出去')

    await waitFor(() => {
      expect(screen.getByText(/应用所选模型失败：session is busy/)).toBeDefined()
    })
    // 首条消息没有被送到读者没选的端点，正文留在会话草稿里。
    expect(submit).not.toHaveBeenCalled()
    expect((screen.getByLabelText('输入消息') as HTMLTextAreaElement).value).toBe('不该发出去')
  })
})
