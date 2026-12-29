import { useEffect, useState } from 'react'
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { GoalSnapshot, SessionSummary } from '../../data/api.ts'
import { target as workspaceTarget } from '../../data/target.ts'
import { runBackHandlers } from '../../data/backStack.ts'
import { resetSubAgentExpansion } from '../../data/subAgentExpansion.ts'
import { emptySession, type SubAgentItem } from '../../data/types.ts'
import { SubAgentRow } from '../conversation/SubAgentRow.tsx'
import { DetailPanel } from './DetailPanel.tsx'
import type { DetailTab } from './useDetails.ts'

afterEach(() => {
  cleanup()
  resetSubAgentExpansion()
  vi.unstubAllGlobals()
})

const SESSION: SessionSummary = {
  project_key: 'demo',
  corrupt: false,
  id: 'session-1',
  alias: null,
  title: '工作台',
  cwd: '/tmp/demo',
  created_at: '2026-10-10T00:00:00Z',
  updated_at: '2026-10-10T00:00:00Z',
  modified_secs: 0,
  status: 'free',
  path: '/tmp/demo/session-1',
}

const GOAL: GoalSnapshot = {
  id: 'goal-1',
  revision: 3,
  status: 'active',
  phase: 'executing',
  iterations: [{}, {}, {}, {}, {}],
  blocker_rounds: 0,
  spec: {
    objective: '把工作台重建起来',
    acceptance_criteria: ['照抄设计', '代码可直接拷贝'],
    constraints: ['不改运行时状态'],
    acceptance: { mode: 'human_approved' },
    limits: {
      max_turns: 20,
      deadline_unix_secs: Math.floor(Date.now() / 1000) + 3_600,
      soft_token_limit: null,
      blocked_after_consecutive_rounds: 3,
    },
  },
  completion_basis: null,
  reason: null,
}

const DRAFT_GOAL: GoalSnapshot = {
  id: 'draft-1',
  revision: 4,
  contract_revision: 2,
  status: 'draft',
  phase: 'idle',
  draft_ready: true,
  spec: {
    original_request: '修复上传失败后无法重试',
    objective: '失败上传可以安全重试',
    subgoals: [{ id: 'subgoal-1', objective: '保留失败附件并提供重试入口' }],
    criteria: [{
      id: 'criterion-1',
      subgoal_id: 'subgoal-1',
      outcome: '失败后附件状态显示失败原因',
      required_evidence: '组件测试与服务器响应',
    }],
    acceptance_criteria: ['失败后附件状态显示失败原因'],
    acceptance: { mode: 'agent_reviewed' },
  },
}

/** Answer the detail endpoints, recording every request path. */
/** Marker the file stub returns to make the client ask for the read form. */
const NOT_A_FILE = Symbol('not-a-file')
/** Marker for the `raw=true` answer: bytes, not an envelope. */
const RAW = 'raw'

/** What each readable file holds. */
const FILE_TEXT: Record<string, string> = {
  'README.md': '# README\n\n正文',
  'data.csv': 'name,count\nalpha,1\n',
  'page.html': '<p>hi</p><script>window.ran = true</script>',
}

/** The files endpoint: a listing for a directory, a read once `raw=true` is asked. */
function fileAnswer(url: string): unknown {
  const asked = new URL(url, 'http://web.test')
  const rel = asked.searchParams.get('path') ?? ''
  if (asked.searchParams.get('raw') === 'true') return { [RAW]: FILE_TEXT[rel] ?? '\u0089PNG' }
  // The root, and every path a directory the panel descended into.
  if (rel === '' || rel.endsWith('/')) {
    return rel === ''
      ? {
        path: rel,
        dir: true,
        items: [
          { name: 'src', dir: true },
          { name: 'README.md', dir: false, size: 14 },
          { name: 'data.csv', dir: false, size: 20 },
          { name: 'page.html', dir: false, size: 41 },
          { name: 'shot.png', dir: false, size: 2048 },
          { name: 'book.docx', dir: false, size: 4096 },
        ],
      }
      : rel === 'src/'
        ? { path: rel, dir: true, items: [{ name: 'deep', dir: true }, { name: 'nested.ts', dir: false }] }
        : { path: rel, dir: true, items: [{ name: 'leaf.ts', dir: false }] }
  }
  // Not a directory: the server answers 404 and the client retries as a read.
  return NOT_A_FILE
}

function stubApi(overrides: Record<string, unknown> = {}, goal: GoalSnapshot = GOAL) {
  const calls: string[] = []
  /** File bodies the test changes between reads, to model the agent writing one. */
  const bodies = new Map(Object.entries(FILE_TEXT))
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    calls.push(url)
    const body = url.includes('/goal')
      ? { goal, driven: true }
      : url.includes('/plan')
        ? { plan: '# 计划\n\n按来源重建外壳。', draft: null }
        : url.includes('/todo')
          ? { todos: { revision: 4, items: [{ id: 'T0001', status: 'completed', content: '重建外壳' }] } }
          : url.includes('/artifacts/')
            ? { name: 'artifact-1', content: '第一行\n第二行\n' }
            : url.includes('/artifacts')
              ? { artifacts: [{ id: 'artifact-1', tool: 'Bash' }] }
              : url.includes('/files')
                ? fileAnswer(url)
                : overrides
    if (body === NOT_A_FILE) {
      return new Response(JSON.stringify({ code: 404, message: 'directory not found', data: null }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    }
    // `raw=true` answers the bytes themselves: the client reads `text()`.
    if (typeof body === 'object' && body !== null && RAW in body) {
      const rel = new URL(url, 'http://web.test').searchParams.get('path') ?? ''
      return new Response(bodies.get(rel) ?? '', {
        status: 200,
        headers: { 'Content-Type': 'text/plain; charset=utf-8' },
      })
    }
    return new Response(JSON.stringify({ code: 200, message: '', data: body }), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    })
  })
  vi.stubGlobal('fetch', fetchMock)
  return { calls, bodies }
}

/**
 * Controlled host: the panel's tab and path live in the shell, so tests drive
 * them through this wrapper exactly as the app does.
 */
function Panel({
  session = SESSION, state, narrow = false, open = true, onClose, elect, canRevealFiles = false, hostPlatform,
}: {
  session?: SessionSummary
  state?: Parameters<typeof DetailPanel>[0]['state']
  narrow?: boolean
  /** Whether the sidebar is on screen; a phone hides it without unmounting. */
  open?: boolean
  onClose?: () => void
  /** The shell electing a tab and a path from outside, as a changed-file card does. */
  elect?: { tab: DetailTab; path: string | undefined }
  canRevealFiles?: boolean
  hostPlatform?: string
}) {
  const [tab, setTab] = useState<DetailTab>('task')
  const [path, setPath] = useState<string | undefined>(undefined)
  const [fullscreen, setFullscreen] = useState(false)
  useEffect(() => {
    if (elect === undefined) return
    setTab(elect.tab)
    setPath(elect.path)
  }, [elect])
  return (
    <DetailPanel
      session={session}
      width={360}
      state={state}
      tab={tab}
      path={path}
      narrow={narrow}
      open={open}
      fullscreen={fullscreen}
      onFullscreenChange={setFullscreen}
      canRevealFiles={canRevealFiles}
      hostPlatform={hostPlatform}
      onTabChange={setTab}
      onPathChange={setPath}
      onClose={onClose ?? (() => {})}
    />
  )
}

describe('detail panel', () => {
  it('keeps the open file when the reader switches back from an artifact', async () => {
    stubApi()
    const { rerender } = render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 README.md' }))
    expect(screen.getByRole('tab', { name: 'README.md' })).toBeDefined()

    // The shell elects an artifact, so the outputs tab owns the path for now.
    rerender(<Panel elect={{ tab: 'outputs', path: 'artifact-1' }} />)
    await waitFor(() => { expect(screen.getByRole('tab', { name: '输出' }).getAttribute('aria-selected')).toBe('true') })

    // Switching tabs is the reader's own move, not a fresh election: the file
    // they were reading is still there instead of the directory tree.
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    expect(screen.getByRole('tab', { name: 'README.md' })).toBeDefined()
    expect(screen.queryByRole('button', { name: '打开文件 README.md' })).toBeNull()
  })

  it('joins the workspace path once when the session cwd ends with a slash', async () => {
    const openFile = vi.fn()
    vi.stubGlobal('minkNative', { openFile })
    stubApi()
    render(<Panel session={{ ...SESSION, cwd: '/tmp/demo/' }} />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    await screen.findByRole('button', { name: '打开文件 README.md' })

    fireEvent.click(screen.getByRole('button', { name: '文件操作：README.md' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: '预览' }))
    // The native side only accepts absolute paths, and one separator.
    expect(openFile).toHaveBeenCalledWith('/tmp/demo/README.md')
  })

  it('joins nested paths with one separator', async () => {
    const openFile = vi.fn()
    vi.stubGlobal('minkNative', { openFile })
    stubApi()
    render(<Panel session={{ ...SESSION, cwd: '/tmp/demo/' }} />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '展开目录 src' }))
    fireEvent.click(await screen.findByRole('button', { name: '展开目录 deep' }))
    fireEvent.click(await screen.findByRole('button', { name: '文件操作：leaf.ts' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: '预览' }))
    expect(openFile).toHaveBeenCalledWith('/tmp/demo/src/deep/leaf.ts')
  })

  it('leaves fullscreen alone when another layer already consumed Escape', () => {
    stubApi()
    const { container } = render(<Panel />)
    fireEvent.click(screen.getByRole('button', { name: '全屏' }))
    expect(container.querySelector('[data-fullscreen]')).not.toBeNull()

    const consumed = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
    consumed.preventDefault()
    act(() => { document.dispatchEvent(consumed) })
    expect(container.querySelector('[data-fullscreen]')).not.toBeNull()

    act(() => { document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })) })
    expect(container.querySelector('[data-fullscreen]')).toBeNull()
  })

  it('does not carry budget edits into a replacement goal', async () => {
    stubApi()
    const state = { ...emptySession(SESSION.id, 'work'), goal: GOAL }
    const { rerender } = render(<Panel state={state} />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    await screen.findByRole('spinbutton', { name: '总轮数上限' })
    fireEvent.change(screen.getByRole('spinbutton', { name: '总轮数上限' }), { target: { value: '30' } })
    rerender(<Panel state={{ ...state, goal: { ...GOAL, id: 'replacement', revision: 1 } }} />)
    await waitFor(() => expect((screen.getByRole('spinbutton', { name: '总轮数上限' }) as HTMLInputElement).value).toBe(''))
  })

  it('retries a failed goal only after an explicit budget adjustment', async () => {
    let current: GoalSnapshot = { ...GOAL, status: 'failed', phase: 'idle',
      spec: { ...GOAL.spec, limits: { ...GOAL.spec!.limits, deadline_unix_secs: 1 } },
      reason: 'unclassified execution failure',
      iterations: [{ finished: true, outcome_status: 'failed',
        outcome_error: 'unclassified execution failure' }],
    }
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input).includes('/goal/budget')) {
        const body = JSON.parse(String(init?.body)) as { max_turns: number; max_minutes: number }
        current = { ...current, revision: 4, spec: { ...current.spec, limits: { ...current.spec!.limits,
          max_turns: body.max_turns, deadline_unix_secs: Math.floor(Date.now() / 1000) + body.max_minutes * 60 } } }
      }
      return new Response(JSON.stringify({ code: 200, message: '', data: { goal: current, driven: true } }),
        { status: 200, headers: { 'Content-Type': 'application/json' } })
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    const retry = await screen.findByRole('button', { name: '重试目标' })
    expect((retry as HTMLButtonElement).disabled).toBe(true)
    fireEvent.change(screen.getByRole('spinbutton', { name: '总轮数上限' }), { target: { value: '30' } })
    fireEvent.change(screen.getByRole('spinbutton', { name: '从现在起允许分钟数' }), { target: { value: '120' } })
    fireEvent.click(screen.getByRole('button', { name: '调整预算' }))
    await waitFor(() => expect((screen.getByRole('button', { name: '重试目标' }) as HTMLButtonElement).disabled).toBe(false))
    const budget = fetchMock.mock.calls.find(([url]) => String(url).includes('/goal/budget'))
    expect(JSON.parse(String(budget?.[1]?.body))).toEqual({ goal_id: GOAL.id, revision: 3, max_turns: 30, max_minutes: 120 })
    expect(fetchMock.mock.calls.some(([url]) => String(url).includes('/goal/resume'))).toBe(false)
    fireEvent.click(screen.getByRole('button', { name: '重试目标' }))
    await waitFor(() => expect(fetchMock.mock.calls.some(([url]) => String(url).includes('/goal/resume'))).toBe(true))
    const resumed = fetchMock.mock.calls.find(([url]) => String(url).includes('/goal/resume'))
    expect(JSON.parse(String(resumed?.[1]?.body))).toEqual({ goal_id: GOAL.id, revision: 4 })
  })

  it('offers explicit failed execution retry without suggesting review retry', async () => {
    const { calls } = stubApi({}, { ...GOAL, status: 'failed', phase: 'idle', reason: 'execution failed' })
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    expect(await screen.findByText(/本次运行失败，已停止自动执行/)).toBeDefined()
    expect(screen.queryByRole('button', { name: '重试审核' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: '重试目标' }))
    await waitFor(() => expect(calls.some(url => url.includes('/goal/resume'))).toBe(true))
  })

  it.each(['completed', 'cancelled'])('does not offer recovery or live controls for a %s goal', async status => {
    stubApi({}, { ...GOAL, status, phase: 'idle', reason: 'unclassified execution failure' })
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    await screen.findByText('把工作台重建起来')
    for (const name of ['恢复', '暂停', '批准完成', '对账副作用', '取消']) {
      expect(screen.queryByRole('button', { name })).toBeNull()
    }
    expect(screen.getByRole('button', { name: '清除' })).toBeDefined()
  })

  it('shows continuation separately from an older full review and links its report', async () => {
    const candidate = { goal_id: GOAL.id, contract_revision: 1, iteration: 2, conversation_seq: 10, reviewer_id: 'v3' }
    stubApi({}, { ...GOAL, contract_revision: 1, phase: 'idle', review_candidate: candidate,
      continuations: [{ proposal: { candidate, summary: '本轮只实现了一部分', remaining_requirements: ['criterion-1'], next_step: '补齐测试' }, report: 'artifact://screening-report', fingerprint: 'stable', consecutive_rounds: 1, conversation_seq: 12 }],
      reviews: [{ candidate: { ...candidate, iteration: 1 }, verdict: 'needs_work', summary: '第一轮证据不足', next_step: '实现功能', criteria: [], constraints: [] }],
    })
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    expect(await screen.findByText(/第 2 轮：本轮部分完成/)).toBeDefined()
    expect(screen.getByText('剩余要求：criterion-1')).toBeDefined()
    expect(screen.getByText(/本轮未进行完整证据验收/)).toBeDefined()
    expect(screen.getByText(/最近审核：仍需工作（第 1 轮）/)).toBeDefined()
    expect(screen.getByRole('button', { name: '读取分流报告' })).toBeDefined()
  })

  it('shows the descriptive report and identifies a failed host submission', async () => {
    stubApi({}, { ...GOAL, status: 'blocked', review_failure_stage: 'adjudicating',
      review_failure_reason: 'host submission unavailable', reviews: [{ verdict: 'needs_work',
        summary: '独立审核已指出缺口', next_step: '补齐实现', criteria: [], constraints: [],
        report: { artifact: 'artifact://audit-report' } }],
    })
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    expect(await screen.findByRole('heading', { name: '宿主结论提交未完成' })).toBeDefined()
    expect(screen.getByText(/重试只恢复宿主提交/)).toBeDefined()
    expect(screen.getByRole('button', { name: '读取审核报告' })).toBeDefined()
    expect(screen.getByRole('button', { name: '重试提交' })).toBeDefined()
  })

  it('shows the plan and the todo list on the task tab', async () => {
    stubApi()
    render(<Panel />)
    await waitFor(() => {
      expect(screen.getByText(/按来源重建外壳/)).toBeDefined()
    })
    expect(screen.getByText('T0001: 重建外壳')).toBeDefined()
    expect(screen.getByText('revision 4')).toBeDefined()
    expect(screen.getByText('已确认')).toBeDefined()
  })

  it('renders the goal contract and submits a control as a revision-checked call', async () => {
    const { calls } = stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    await waitFor(() => {
      expect(screen.getByText('把工作台重建起来')).toBeDefined()
    })
    expect(screen.getByText('人工验收')).toBeDefined()
    expect(screen.getByText('20 上限 · 已用 5 · 剩余 15')).toBeDefined()
    expect(screen.getByText(/照抄设计/)).toBeDefined()
    expect(screen.getByText('修订 3 · 每次变更按修订号提交；契约保持不变，预算仅由明确操作调整。')).toBeDefined()

    fireEvent.click(screen.getByRole('button', { name: '暂停' }))
    await waitFor(() => {
      expect(calls.some(url => url.includes('/goal/pause'))).toBe(true)
    })
  })

  it('explains an incomplete independent review and offers a review-only retry', async () => {
    const reviewCandidate = {
      goal_id: 'goal-1', contract_revision: 2, generation: 3, iteration: 5,
      conversation_seq: 42, reviewer_id: 'reviewer-v2',
    }
    const failedGoal: GoalSnapshot = {
      ...GOAL,
      contract_revision: 2,
      status: 'blocked',
      phase: 'idle',
      review_candidate: reviewCandidate,
      review_failure_reason: 'review timed out',
    }
    const { calls } = stubApi({}, failedGoal)
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))

    expect(await screen.findByText('审核未完成')).toBeDefined()
    expect(screen.getByRole('alert', { name: '独立审核状态' })).toBeDefined()
    expect(screen.getByText(/重试会复核已结束的本轮，不会重新执行任务/)).toBeDefined()
    fireEvent.click(screen.getByRole('button', { name: '重试审核' }))
    await waitFor(() => {
      const request = calls.find(url => url.includes('/goal/resume'))
      expect(request).toBeDefined()
    })
  })

  it('shows a versioned draft and submits confirmation or refinement through the host API', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => new Response(JSON.stringify({
      code: 200,
      message: '',
      data: { goal: DRAFT_GOAL, driven: true },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
    vi.stubGlobal('fetch', fetchMock)
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    await waitFor(() => {
      expect(screen.getByText('待确认')).toBeDefined()
      expect(screen.getByText('独立审核')).toBeDefined()
      expect(screen.getByText(/失败后附件状态显示失败原因/)).toBeDefined()
      expect(screen.getByText(/组件测试与服务器响应/)).toBeDefined()
    })

    fireEvent.change(screen.getByRole('textbox', { name: '目标草案修改意见' }), {
      target: { value: '把网络超时也纳入验收' },
    })
    fireEvent.click(screen.getByRole('button', { name: '提交修改意见' }))
    await waitFor(() => {
      const request = fetchMock.mock.calls.find(([url]) => String(url).includes('/goal/refine'))
      expect(request).toBeDefined()
      expect(JSON.parse(String(request?.[1]?.body))).toEqual({
        goal_id: 'draft-1', revision: 4, feedback: '把网络超时也纳入验收',
      })
    })

    fireEvent.click(screen.getByRole('button', { name: '确认并启动' }))
    await waitFor(() => {
      const request = fetchMock.mock.calls.find(([url]) => String(url).includes('/goal/confirm'))
      expect(request).toBeDefined()
      expect(JSON.parse(String(request?.[1]?.body))).toEqual({ goal_id: 'draft-1', revision: 4 })
    })
  })

  it('shows a stale goal control rejection and refreshes the snapshot', async () => {
    let goalReads = 0
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/goal/pause')) {
        return new Response(JSON.stringify({ code: 409, message: 'stale goal ID or revision', data: null }), {
          status: 200, headers: { 'Content-Type': 'application/json' },
        })
      }
      if (url.includes('/goal')) goalReads += 1
      return new Response(JSON.stringify({ code: 200, message: '', data: { goal: GOAL, driven: true } }), {
        status: 200, headers: { 'Content-Type': 'application/json' },
      })
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    await screen.findByText('把工作台重建起来')
    fireEvent.click(screen.getByRole('button', { name: '暂停' }))

    expect((await screen.findByRole('alert')).textContent).toContain('stale goal ID or revision')
    await waitFor(() => expect(goalReads).toBeGreaterThan(1))
  })

  it('does not carry a previous session action error into the next goal', async () => {
    let rejectPause!: (reason: Error) => void
    const pause = new Promise<Response>((_resolve, reject) => { rejectPause = reject })
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/goal/pause')) return pause
      const goal = url.includes('/session-B/') ? { ...GOAL, id: 'goal-B', spec: { ...GOAL.spec, objective: 'B objective' } } : GOAL
      return Promise.resolve(new Response(JSON.stringify({
        code: 200, message: '', data: { goal, driven: true },
      }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
    })
    vi.stubGlobal('fetch', fetchMock)
    const { rerender } = render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    await screen.findByText('把工作台重建起来')
    fireEvent.click(screen.getByRole('button', { name: '暂停' }))
    rerender(<Panel session={{ ...SESSION, id: 'session-B' }} />)
    expect(await screen.findByText('B objective')).toBeDefined()

    await act(async () => { rejectPause(new Error('old session network failure')) })
    expect(screen.queryByText('old session network failure')).toBeNull()
  })

  it('renders the latest review with per-criterion evidence', async () => {
    const reviewedGoal: GoalSnapshot = {
      ...GOAL,
      contract_revision: 2,
      review_candidate: {
        goal_id: 'goal-1', contract_revision: 2, generation: 1, iteration: 1,
        conversation_seq: 20, reviewer_id: 'reviewer-1',
      },
      spec: {
        ...GOAL.spec,
        scope: '只调整复制反馈和窄屏布局',
        suggested_actions: ['补充窄屏用例', '复核焦点恢复'],
        subgoals: [{ id: 'subgoal-1', objective: '完成复制体验' }],
        criteria: [
          { id: 'criterion-1', subgoal_id: 'subgoal-1', outcome: '复制成功可见', required_evidence: '组件测试' },
          { id: 'criterion-2', subgoal_id: 'subgoal-1', outcome: '窄屏可用', required_evidence: '浏览器测试' },
        ],
      },
      reviews: [{
        candidate: {
          goal_id: 'goal-1', contract_revision: 2, generation: 1, iteration: 1,
          conversation_seq: 20, reviewer_id: 'reviewer-1',
        },
        verdict: 'needs_work',
        summary: '复制行为通过，窄屏样式仍需调整。',
        next_step: '修复窄屏样式',
        original_request: { status: 'pass', reason: '已覆盖原始要求', evidence: ['src/CopyButton.tsx'] },
        criteria: [
          { criterion_id: 'criterion-1', status: 'pass', reason: '复制成功可见', evidence: ['tests/copy.test.ts'] },
          { criterion_id: 'criterion-2', status: 'unknown', reason: '缺少窄屏证据', evidence: ['tests/copy.spec.ts'] },
        ],
        constraints: [],
      }],
    }
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({
      code: 200, message: '', data: { goal: reviewedGoal, driven: true },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } })))
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    expect(await screen.findByText(/最近审核：仍需工作（第 .* 轮）/)).toBeDefined()
    expect(screen.getByText(/缺少窄屏证据/)).toBeDefined()
    expect(screen.getByText(/证据：tests\/copy.spec.ts/)).toBeDefined()
    expect(screen.getByText('只调整复制反馈和窄屏布局')).toBeDefined()
    expect(screen.getByText('补充窄屏用例')).toBeDefined()
    expect(screen.getByText('部分通过 · 1/2 项验收标准通过')).toBeDefined()
  })

  it('renders the verifier wire mode and checker identity', async () => {
    const verifiedGoal: GoalSnapshot = {
      ...GOAL,
      spec: { ...GOAL.spec, acceptance: { mode: 'verifier', id: 'cargo-check' } },
    }
    stubApi({}, verifiedGoal)
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    expect(await screen.findByText(/检查器验收（cargo-check）/)).toBeDefined()
  })

  it('lists the session tree on the files tab and opens a directory', async () => {
    const { calls } = stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    // Rows name what they do: a directory expands, a file opens.
    const directory = await screen.findByRole('button', { name: '展开目录 src' })
    expect(screen.getByRole('button', { name: '打开文件 README.md' })).toBeDefined()
    fireEvent.click(directory)
    await waitFor(() => {
      expect(calls.some(url => url.includes('path=src%2F'))).toBe(true)
    })
  })

  it('hands a workspace file to the native host for preview and share', async () => {
    const openFile = vi.fn(() => true)
    const shareFile = vi.fn(() => true)
    vi.stubGlobal('minkNative', { openFile, shareFile })
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    await screen.findByRole('button', { name: '打开文件 README.md' })

    fireEvent.click(screen.getByRole('button', { name: '文件操作：README.md' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: '预览' }))
    // 会话 cwd + 当前目录 + 文件名：原生只接受绝对路径。
    expect(openFile).toHaveBeenCalledWith('/tmp/demo/README.md')

    fireEvent.click(screen.getByRole('button', { name: '文件操作：README.md' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: '分享' }))
    expect(shareFile).toHaveBeenCalledWith('/tmp/demo/README.md')
  })

  it('hides the file actions when there is no native host', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    await screen.findByRole('button', { name: '打开文件 README.md' })
    expect(screen.queryByRole('button', { name: '文件操作：README.md' })).toBeNull()
  })

  it('collects approve evidence inline instead of calling window.prompt', async () => {
    const promptSpy = vi.spyOn(window, 'prompt')
    const approvableGoal: GoalSnapshot = {
      ...GOAL,
      status: 'blocked',
      spec: { ...GOAL.spec, acceptance: { mode: 'human' } },
      reviews: [{
        verdict: 'satisfied',
        summary: 'ready for approval',
        next_step: '',
        criteria: [],
        constraints: [],
      }],
    }
    const { calls } = stubApi({}, approvableGoal)
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '目标' }))
    const approveBtn = await screen.findByRole('button', { name: '批准完成' })
    fireEvent.click(approveBtn)

    const input = await screen.findByLabelText('人工验收说明')
    fireEvent.change(input, { target: { value: '实测通过' } })
    fireEvent.click(screen.getByRole('button', { name: '确认批准' }))

    await waitFor(() => {
      expect(calls.some(url => url.includes('/goal/approve'))).toBe(true)
    })
    expect(promptSpy).not.toHaveBeenCalled()
  })

  it('keeps opened files as tabs and returns to the tree when the last one closes', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 README.md' }))
    expect(await screen.findByRole('tab', { name: 'README.md' })).toBeDefined()

    // The tree is one control away, and the opened file stays a tab.
    fireEvent.click(screen.getByRole('button', { name: '目录树' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 data.csv' }))
    expect(await screen.findByRole('tab', { name: 'data.csv' })).toBeDefined()
    expect(screen.getAllByRole('tab', { name: /^(?:README\.md|data\.csv)$/ })).toHaveLength(2)

    // Closing the active tab falls back to the one before it; closing the last
    // leaves the tree, never a stale document.
    fireEvent.click(screen.getByRole('button', { name: '关闭 data.csv' }))
    expect(await screen.findByRole('tab', { name: 'README.md', selected: true })).toBeDefined()
    fireEvent.click(screen.getByRole('button', { name: '关闭 README.md' }))
    expect(await screen.findByRole('button', { name: '打开文件 README.md' })).toBeDefined()
    expect(screen.queryByRole('tab', { name: 'README.md' })).toBeNull()
  })

  it('renders a CSV file as a table and swaps it for its source', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 data.csv' }))
    const table = await screen.findByRole('table', { name: 'data.csv' })
    expect(table.textContent).toContain('alpha')

    fireEvent.click(screen.getByRole('button', { name: '当前文件操作' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: '切换为源码' }))
    await waitFor(() => expect(screen.queryByRole('table', { name: 'data.csv' })).toBeNull())
  })

  it('frames an HTML file without letting it run scripts', async () => {
    stubApi()
    const { container } = render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 page.html' }))
    // The tab label carries the same title, so the frame is looked up by its
    // own preview marker.
    const frame = await waitFor(() => {
      const found = container.querySelector('iframe[data-file-preview="html"]')
      if (found === null) throw new Error('html frame not rendered')
      return found
    })
    expect(frame.getAttribute('sandbox')).toBe('')
    expect(frame.getAttribute('srcdoc')).toContain('<script>')
  })

  it('toggles fullscreen and leaves it on Escape', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('button', { name: '全屏' }))
    expect(await screen.findByRole('button', { name: '退出全屏' })).toBeDefined()
    fireEvent.keyDown(document, { key: 'Escape' })
    expect(await screen.findByRole('button', { name: '全屏' })).toBeDefined()
  })

  it('offers a back control instead of fullscreen on a phone panel', async () => {
    stubApi()
    const onClose = vi.fn()
    const { container } = render(<Panel narrow onClose={onClose} />)
    expect(container.querySelector('[data-detail-panel]')?.getAttribute('data-narrow')).toBe('true')
    expect(screen.queryByRole('button', { name: '全屏' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: '返回' }))
    expect(onClose).toHaveBeenCalled()
  })

  it('registers a back handler while an overflow menu is open', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 README.md' }))
    expect(runBackHandlers()).toBe(false)
    fireEvent.click(await screen.findByRole('button', { name: '当前文件操作' }))
    expect(await screen.findByRole('menuitem', { name: '复制正文' })).toBeDefined()

    // The shell offers one press to the registered handlers; the menu takes it
    // and the panel itself stays open.
    act(() => { expect(runBackHandlers()).toBe(true) })
    await waitFor(() => expect(screen.queryByRole('menuitem', { name: '复制正文' })).toBeNull())
    expect(runBackHandlers()).toBe(false)
  })

  it('lists sub-agents on the output tab and shares their expansion with the chat row', async () => {
    stubApi()
    const child: SubAgentItem = {
      kind: 'sub_agent', sessionId: 'abc12345def', status: 'ok', label: 'review diff',
      stopReason: 'completed', thinking: '先看调用点。', text: '没有回归。', inTokens: 1200, outTokens: 300,
    }
    const state = { ...emptySession(SESSION.id, 'work'), items: [child] }
    render(
      <>
        <SubAgentRow item={child} />
        <Panel state={state} />
      </>,
    )
    fireEvent.click(screen.getByRole('tab', { name: '输出' }))
    // One child, two surfaces: the chat row and the panel row.
    const rows = await screen.findAllByText('子代理 · review diff')
    expect(rows).toHaveLength(2)
    fireEvent.click(rows[1]!)
    expect(screen.getAllByText('没有回归。')).toHaveLength(2)
  })

  it('repaints a cached file at once and still re-reads it in the background', async () => {
    const { calls, bodies } = stubApi()
    render(<Panel />)

    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 README.md' }))
    await waitFor(() => {
      expect(screen.getByText('正文')).toBeDefined()
    })

    // Return to directory tree and open a second file tab.
    fireEvent.click(screen.getByRole('button', { name: '目录树' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 data.csv' }))
    await waitFor(() => {
      expect(screen.getByText('alpha')).toBeDefined()
    })

    const countReadmeRawFetches = () => calls.filter(url => url.includes('path=README.md') && url.includes('raw=true')).length
    expect(countReadmeRawFetches()).toBe(1)

    // The agent rewrites the file while another tab is on screen.
    bodies.set('README.md', '# README\n\n最新正文')
    fireEvent.click(screen.getByRole('tab', { name: 'README.md' }))
    // The cache paints immediately — switching tabs never flashes — and the
    // request still goes out, so the stale body is replaced rather than kept.
    expect(screen.getByText('正文')).toBeDefined()
    await waitFor(() => {
      expect(screen.getByText('最新正文')).toBeDefined()
    })
    expect(countReadmeRawFetches()).toBe(2)
  })

  it('re-reads the open file when the sidebar comes back on screen', async () => {
    const { bodies } = stubApi()
    const { rerender } = render(<Panel open={false} />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 README.md' }))
    await waitFor(() => {
      expect(screen.getByText('正文')).toBeDefined()
    })

    // A phone closes the sidebar by moving the panel away, so the component —
    // and its cache — survives. The agent rewrites the file meanwhile.
    bodies.set('README.md', '# README\n\n重开后的正文')
    rerender(<Panel open />)
    await waitFor(() => {
      expect(screen.getByText('重开后的正文')).toBeDefined()
    }, { timeout: 3000 })
  })

  it('re-reads the open file on demand from the refresh button', async () => {
    const { bodies } = stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 README.md' }))
    await waitFor(() => {
      expect(screen.getByText('正文')).toBeDefined()
    })

    bodies.set('README.md', '# README\n\n刷新后的正文')
    fireEvent.click(screen.getByRole('button', { name: '刷新文件' }))
    await waitFor(() => {
      expect(screen.getByText('刷新后的正文')).toBeDefined()
    })
  })

  it('renders an image from the raw URL instead of reading it as text', async () => {
    const { calls } = stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 shot.png' }))

    const image = await screen.findByRole('img', { name: 'shot.png' })
    const src = image.getAttribute('src') ?? ''
    expect(src).toContain('path=shot.png')
    expect(src).toContain('raw=true')
    // Nothing was downloaded to decode: the element fetches what it draws.
    expect(calls.some(url => url.includes('path=shot.png'))).toBe(false)
    // A picture has no body to copy, and its menu says so.
    fireEvent.click(screen.getByRole('button', { name: '当前文件操作' }))
    await screen.findByRole('menuitem', { name: '刷新' })
    expect(screen.queryByRole('menuitem', { name: '复制正文' })).toBeNull()
    expect(screen.getByRole('menuitem', { name: '下载' })).toBeDefined()
  })

  it('offers a download for a file the panel cannot render', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 book.docx' }))

    const link = await screen.findByRole('link', { name: '下载文件' })
    expect(link.getAttribute('href')).toContain('path=book.docx')
    expect(link.getAttribute('href')).toContain('download=true')
  })

  it('labels directory entries with their size', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    await screen.findByRole('button', { name: '打开文件 shot.png' })
    expect(screen.getByText('2.0 KB')).toBeDefined()
  })

  it('offers the attachment form when an image cannot be drawn', async () => {
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 shot.png' }))

    fireEvent.error(await screen.findByRole('img', { name: 'shot.png' }))
    const link = await screen.findByRole('link', { name: '下载文件' })
    // Not the inline URL: the fallback's link must download, not navigate.
    expect(link.getAttribute('href')).toContain('download=true')
  })

  it('hides download entries a host cannot take and offers its own viewer', async () => {
    // An ArkWeb host with a file opener but no download delegate: pressing a
    // download there is swallowed with no feedback at all.
    const openFile = vi.fn()
    vi.stubGlobal('minkNative', { openFile })
    stubApi()
    render(<Panel />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    fireEvent.click(await screen.findByRole('button', { name: '打开文件 book.docx' }))

    expect(screen.queryByRole('link', { name: '下载文件' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: '系统预览' }))
    expect(openFile).toHaveBeenCalledWith('/tmp/demo/book.docx')

    fireEvent.click(screen.getByRole('button', { name: '当前文件操作' }))
    await screen.findByRole('menuitem', { name: '刷新' })
    expect(screen.queryByRole('menuitem', { name: '下载' })).toBeNull()
  })

  it('offers local OS file reveal as primary action and download in overflow menu for text files', async () => {
    const { calls } = stubApi()
    render(<Panel canRevealFiles hostPlatform="macos" />)
    fireEvent.click(screen.getByRole('tab', { name: '文件' }))
    await screen.findByRole('button', { name: '打开文件 README.md' })

    // Directory toolbar reveal button
    fireEvent.click(screen.getByRole('button', { name: '在 Finder 中打开' }))
    await waitFor(() => {
      expect(calls.some(url => url.includes('/files/reveal'))).toBe(true)
    })

    // Row reveal button
    fireEvent.click(screen.getByRole('button', { name: '在 Finder 中显示：README.md' }))

    // Open text file: primary reveal button in filebar + secondary download in menu
    fireEvent.click(screen.getByRole('button', { name: '打开文件 README.md' }))
    await waitFor(() => {
      expect(screen.getByText('正文')).toBeDefined()
    })
    expect(screen.getByRole('button', { name: '在 Finder 中显示' })).toBeDefined()
    fireEvent.click(screen.getByRole('button', { name: '当前文件操作' }))
    expect(await screen.findByRole('menuitem', { name: '在 Finder 中显示' })).toBeDefined()
    expect(screen.getByRole('menuitem', { name: '下载' })).toBeDefined()
  })

  it('offers download for text files and directory rows on remote peers without reveal', async () => {
    const prevPeer = workspaceTarget.peer
    const prevPath = workspaceTarget.path
    const prevSend = workspaceTarget.send
    try {
      ;(workspaceTarget as { peer: string | null }).peer = 'peer-remote-1'
      workspaceTarget.path = (p: string) => `/api/peers/peer-remote-1/proxy${p}`
      workspaceTarget.send = (p: string, init?: RequestInit) => fetch(`/api/peers/peer-remote-1/proxy${p}`, init)
      stubApi()
      render(<Panel canRevealFiles hostPlatform="macos" />)
      fireEvent.click(screen.getByRole('tab', { name: '文件' }))
      await screen.findByRole('button', { name: '打开文件 README.md' })

      // Reveal is never shown for remote sessions
      expect(screen.queryByRole('button', { name: '在 Finder 中打开' })).toBeNull()
      // Directory file row has direct download link
      const rowDownload = screen.getByRole('link', { name: '下载 README.md' })
      expect(rowDownload.getAttribute('href')).toContain('path=README.md')
      expect(rowDownload.getAttribute('href')).toContain('download=true')
      expect(rowDownload.getAttribute('download')).toBe('README.md')

      // Opened text file has direct filebar download link
      fireEvent.click(screen.getByRole('button', { name: '打开文件 README.md' }))
      await waitFor(() => {
        expect(screen.getByText('正文')).toBeDefined()
      })
      const barDownload = screen.getByRole('link', { name: '下载 README.md' })
      expect(barDownload.getAttribute('href')).toContain('path=README.md')
      expect(barDownload.getAttribute('href')).toContain('download=true')
    } finally {
      ;(workspaceTarget as { peer: string | null }).peer = prevPeer
      workspaceTarget.path = prevPath
      workspaceTarget.send = prevSend
    }
  })
})
