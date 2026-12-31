/**
 * Right detail panel: plan and todos, the current goal, the session's own file
 * tree and the spilled tool outputs. Chrome and content are drawn from the
 * copied tokens and atoms; the panel box mirrors ui-sidebar-right's geometry
 * (anchored to the column's right edge, hanging over the centre while the frame
 * gives it no track).
 */

import { useEffect, useMemo, useRef, useState, lazy, Suspense } from 'react'
import clsx from 'clsx'
import {
  Button,
  CodeBlock,
  languageForPath,
  MarkdownText,
  ReadBlock,
  StateDot,
  Tag,
} from '../../ui/primitives/index.ts'
import { target as workspaceTarget } from '../../data/target.ts'
import { api, type GoalSnapshot, type SessionMountSummary, type SessionSummary } from '../../data/api.ts'
import { Menu, MenuItemButton } from '../../ui/primitives/Menu.tsx'
import {
  IconChevronLeftOutlineRegular,
  IconCloseOutlineRegular,
  IconDownloadOutlineRegular,
  IconEllipsisOutlineRegular,
  IconFolderCloseRegular,
  IconFolderOpenOutlineRegular,
  IconFullscreenOutlineRegular,
  IconRefreshOutlineRegular,
} from '../../ui/primitives/icons/index.tsx'
import { writeClipboard } from '../../ui/primitives/clipboard.ts'
import { isCsvPath, isHtmlPath, parseCsv } from './csv.ts'
import { goalCanAdjustBudget, goalCanResume, goalIsTerminal, goalResumeBudgetExhausted, goalReviewStageText, latestGoalContinuation } from '../../data/goalReview.ts'
import { goalBudget } from '../../data/goalBudget.ts'
import { MARKDOWN_LABELS } from '../conversation/labels.ts'
import { READ_LABELS } from '../conversation/tool/toolLabels.ts'
import { sessionIdentity } from '../../data/sessionDraft.ts'
import type { SessionState, SubAgentItem } from '../../data/types.ts'
import { SubAgentRow } from '../conversation/SubAgentRow.tsx'
import { DETAIL_TABS, useDetails, type DetailTab } from './useDetails.ts'
import { DiagnosticsTab } from './DiagnosticsTab.tsx'
import {
  MARKDOWN_PATTERN,
  acceptanceText,
  awaitingHumanApproval,
  completionBasisText,
  currentCandidateReview,
  currentGoalReview,
  fileLines,
  goalPhaseText,
  goalStatusText,
  parentPath,
  remainingText,
  reviewStatusText,
  reviewVerdictText,
  subgoalProgress,
  todoState,
} from './goalFormatting.ts'
import { nativeBridge, nativeCanDownload, nativeOpenFile, nativeShareFile } from '../../data/native.ts'
import { useBackHandler } from '../../data/backStack.ts'
import { BinaryFallback, ImagePreview, MediaPreview } from './MediaPreview.tsx'
import { formatBytes } from './fileKinds.ts'
import css from './DetailPanel.module.css'

/**
 * The PDF engine is a WebAssembly build several megabytes wide: it loads the
 * first time a `.pdf` is opened, and never for a session that has none.
 */
const PdfPreview = lazy(() => import('./PdfPreview.tsx'))

const TAB_LABELS: Record<DetailTab, string> = {
  task: '任务',
  goal: '目标',
  files: '文件',
  outputs: '输出',
  diagnostics: '诊断',
}

/** The last path segment: what a file tab shows. */
function fileName(path: string): string {
  return path.split('/').filter(Boolean).pop() ?? path
}

/** A CSV document as a table; the raw text stays one menu action away. */
function CsvTable({ path, content }: { path: string; content: string }) {
  const table = useMemo(() => parseCsv(content), [content])
  if (table.header.length === 0) {
    return <p className={css.hint}>此文件没有可显示的表格内容。</p>
  }
  return (
    <div className={css.tableScroll} data-file-preview="csv">
      <table className={css.csvTable} aria-label={path}>
        <thead>
          <tr>{table.header.map((cell, index) => <th key={index} scope="col">{cell}</th>)}</tr>
        </thead>
        <tbody>
          {table.rows.map((row, rowIndex) => (
            <tr key={rowIndex}>
              {table.header.map((_, cellIndex) => <td key={cellIndex}>{row[cellIndex] ?? ''}</td>)}
            </tr>
          ))}
        </tbody>
      </table>
      {table.truncated && (
        <p className={css.hint}>内容较大，仅显示前 {table.rows.length} 行、{table.header.length} 列。</p>
      )}
    </div>
  )
}

/**
 * The file a tab opened: a document renders (markdown, CSV as a table, HTML in
 * a script-free frame), source renders as a highlighted code block, and
 * anything else keeps the numbered plain view. `source` swaps a rendered
 * document back to its text.
 */
function FilePreview({ path, content, source }: { path: string; content: string; source: boolean }) {
  const lines = fileLines(content)
  const plain = (
    <ReadBlock
      label={path}
      lines={lines}
      totalLines={lines.length}
      labels={READ_LABELS}
      maxLines={64}
    />
  )
  if (isCsvPath(path)) {
    return source ? plain : <CsvTable path={path} content={content} />
  }
  if (isHtmlPath(path)) {
    // No `allow-scripts`: the frame may lay out a document, never run it.
    return source
      ? plain
      : (
        <iframe
          className={css.htmlFrame}
          sandbox=""
          srcDoc={content}
          title={path}
          data-file-preview="html"
        />
      )
  }
  if (MARKDOWN_PATTERN.test(path)) {
    return source
      ? (
        <div data-file-preview="markdown-source">
          <CodeBlock
            code={content}
            lang={languageForPath(path) ?? 'markdown'}
            lineNumbers
            copyLabel="复制文件"
            copiedLabel="已复制"
          />
        </div>
      )
      : (
        <div className={css.fileDocument} data-file-preview="markdown">
          <MarkdownText text={content} streaming={false} labels={MARKDOWN_LABELS} variant="compact" />
        </div>
      )
  }
  const language = languageForPath(path)
  if (language !== undefined) {
    return (
      <div data-file-preview="code">
        <CodeBlock
          code={content}
          lang={language}
          lineNumbers
          copyLabel="复制文件"
          copiedLabel="已复制"
        />
      </div>
    )
  }
  return plain
}

/** The goal tab: facts, the frozen contract and the CAS-checked controls. */
function GoalTab({ session, goal, driven, refresh, onReport }: {
  session: SessionSummary
  goal: GoalSnapshot | null
  driven: boolean
  refresh: () => void
  onReport: (artifactId: string) => void
}) {
  const [busy, setBusy] = useState(false)
  const inFlight = useRef(false)
  const [error, setError] = useState<string | undefined>(undefined)
  const [feedback, setFeedback] = useState('')
  const [budgetTurns, setBudgetTurns] = useState('')
  const [budgetMinutes, setBudgetMinutes] = useState('')
  const [promptAction, setPromptAction] = useState<'approve' | 'reconcile' | null>(null)
  const [promptEvidence, setPromptEvidence] = useState('')
  const [nowUnixSecs, setNowUnixSecs] = useState(() => Math.floor(Date.now() / 1000))
  const deadline = goal?.spec?.limits?.deadline_unix_secs ?? goal?.budget?.deadline_unix_secs
  useEffect(() => {
    setPromptAction(null)
    setPromptEvidence('')
  }, [goal?.id, goal?.revision])
  useEffect(() => {
    if (deadline === undefined) return
    const updateClock = () => setNowUnixSecs(Math.floor(Date.now() / 1000))
    updateClock()
    const timer = window.setInterval(() => {
      updateClock()
    }, 60_000)
    return () => window.clearInterval(timer)
  }, [deadline])
  const budget = goal === null ? undefined : goalBudget(goal, nowUnixSecs)
  const submitGoalAction = (
    action: 'pause' | 'resume' | 'cancel' | 'clear' | 'approve' | 'reconcile' | 'confirm' | 'refine' | 'budget',
    body: Parameters<typeof api.goalAction>[2],
  ) => {
    inFlight.current = true
    setBusy(true)
    setError(undefined)
    void (async () => {
      try {
        const response = await api.goalAction(session.id, action, body, session.project_key)
        if (response.code !== 200) throw new Error(response.message || `code ${response.code}`)
        if (action === 'refine') setFeedback('')
        if (action === 'budget') { setBudgetTurns(''); setBudgetMinutes('') }
        if (action === 'approve' || action === 'reconcile') {
          setPromptAction(null)
          setPromptEvidence('')
        }
        refresh()
      } catch (cause) {
        setError(cause instanceof Error ? cause.message : String(cause))
        if (cause instanceof Error && /409|stale goal|revision/i.test(cause.message)) refresh()
      } finally {
        inFlight.current = false
        setBusy(false)
      }
    })()
  }
  const act = (action: 'pause' | 'resume' | 'cancel' | 'clear' | 'approve' | 'reconcile' | 'confirm' | 'refine' | 'budget') => {
    if (goal === null || busy || inFlight.current) return
    if (action === 'refine' && !feedback.trim()) {
      setError('请先填写草案修改意见')
      return
    }
    const budgetChanges: { max_turns?: number; max_minutes?: number } = {}
    if (action === 'budget') {
      if (!budgetTurns.trim() && !budgetMinutes.trim()) {
        setError('请填写要调整的总轮数或分钟数')
        return
      }
      for (const [value, key, maximum] of [[budgetTurns, 'max_turns', 4_294_967_295], [budgetMinutes, 'max_minutes', Math.floor(Number.MAX_SAFE_INTEGER / 60)]] as const) {
        if (!value.trim()) continue
        const number = Number(value)
        if (!Number.isSafeInteger(number) || number <= 0 || number > maximum) {
          setError('预算必须为有效的正整数')
          return
        }
        budgetChanges[key] = number
      }
    }
    if (action === 'approve' || action === 'reconcile') {
      setPromptAction(action)
      setPromptEvidence('')
      setError(undefined)
      return
    }
    const body: Parameters<typeof api.goalAction>[2] = { goal_id: goal.id, revision: goal.revision, ...budgetChanges }
    if (action === 'refine') body.feedback = feedback.trim()
    submitGoalAction(action, body)
  }
  if (goal === null) {
    return (
      <div className={css.body}>
        <h2 className={css.sectionTitle}>目标</h2>
        <p className={css.hint}>本会话没有目标。</p>
      </div>
    )
  }
  return (
    <div className={css.body}>
      <h2 className={css.sectionTitle}>
        目标
        <Tag tone="neutral">{goalStatusText(goal)}</Tag>
        <Tag tone="quiet">
          {goal.review_failure_reason != null
            ? '等待重试'
            : awaitingHumanApproval(goal)
              ? '等待人工批准'
              : goal.status === 'paused' ? '等待恢复'
              : goal.phase === 'verifying' && goal.review_stage != null ? goalReviewStageText(goal) : goalPhaseText(goal.phase)}
        </Tag>
      </h2>
      <p className={css.hint}>{goal.spec?.objective ?? '—'}</p>
      {goal.spec?.original_request != null && goal.spec.original_request !== goal.spec.objective && (
        <p className={css.hint}>原始请求：{goal.spec.original_request}</p>
      )}
      <dl className={css.facts}>
        <dt>验收</dt>
        <dd>{acceptanceText(goal)}{goal.completion_basis == null ? '' : `（${completionBasisText(goal.completion_basis)}）`}</dd>
        <dt>轮次</dt>
        <dd>
          {budget === undefined
            ? '—'
            : `${budget.max_turns} 上限 · 已用 ${budget.turns_used} · 剩余 ${budget.remaining_turns}`}
        </dd>
        <dt>绝对时限</dt>
        <dd>{budget === undefined ? '—' : remainingText(budget.remaining_secs)}</dd>
        <dt>阻断门槛</dt>
        <dd>
          {budget === undefined
            ? '—'
            : `${budget.blocker_rounds ?? budget.blocked_rounds}/${budget.blocked_after_consecutive_rounds} 轮`}
        </dd>
        <dt>Token 软限额</dt>
        <dd>{budget === undefined ? '—' : budget.soft_token_limit ?? '无'}</dd>
      </dl>
      {goal.spec?.scope != null && goal.spec.scope !== '' && (
        <section aria-label="范围">
          <h3 className={css.subsectionTitle}>范围</h3>
          <p className={css.hint}>{goal.spec.scope}</p>
        </section>
      )}
      {(goal.spec?.suggested_actions?.length ?? 0) > 0 && (
        <section aria-label="建议操作">
          <h3 className={css.subsectionTitle}>建议操作</h3>
          <ul className={css.list}>
            {goal.spec?.suggested_actions?.map((action, index) => <li key={`${index}:${action}`}>{action}</li>)}
          </ul>
        </section>
      )}
      {(goal.spec?.subgoals?.length ?? 0) > 0 && (
        <section aria-label="子目标">
          <h3 className={css.subsectionTitle}>子目标</h3>
          <ul className={css.list}>
            {goal.spec?.subgoals?.map(subgoal => (
              <li key={subgoal.id}>
                <strong>{subgoal.objective}</strong>
                <span className={css.hint}>{subgoalProgress(goal, subgoal.id)}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
      {(goal.spec?.criteria?.length ?? 0) > 0 && (
        <section aria-label="验收标准">
          <h3 className={css.subsectionTitle}>验收标准与证据</h3>
          <ul className={css.list}>
            {goal.spec?.criteria?.map(criterion => (
              <li key={criterion.id}>
                <strong>{criterion.outcome}</strong>
                <span className={css.hint}>证据：{criterion.required_evidence}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
      {(goal.spec?.acceptance_criteria?.length ?? 0) > 0 && (
        <ul className={css.list}>
          {(goal.spec?.criteria?.length ?? 0) === 0 && goal.spec?.acceptance_criteria?.map(criterion => (
            <li key={criterion}>· {criterion}</li>
          ))}
        </ul>
      )}
      {(goal.spec?.constraints?.length ?? 0) > 0 && (
        <ul className={css.list}>
          {goal.spec?.constraints?.map((constraint, index) => {
            const check = currentCandidateReview(goal)?.constraints[index]
            return (
              <li key={constraint}>
                · {constraint}{check === undefined ? '' : ` — ${reviewStatusText(check.status)}：${check.reason}`}
                {check !== undefined && check.evidence.length > 0 && <span className={css.hint}>证据：{check.evidence.join('、')}</span>}
              </li>
            )
          })}
        </ul>
      )}
      {(() => {
        const continuation = latestGoalContinuation(goal)
        if (continuation === undefined) return null
        return <section aria-label="轻量分流">
          <h3 className={css.subsectionTitle}>第 {continuation.proposal.candidate.iteration} 轮：本轮部分完成，继续执行</h3>
          <p className={css.hint}>{continuation.proposal.summary}</p>
          <p className={css.hint}>剩余要求：{continuation.proposal.remaining_requirements.join('、')}</p>
          <p className={css.hint}>下一步：{continuation.proposal.next_step}</p>
          <p className={css.hint}>本轮未进行完整证据验收；此前审核结果不代表最新产物已通过。</p>
          <Button size="sm" variant="outline" onClick={() => onReport(continuation.report.replace(/^artifact:\/\//, ''))}>读取分流报告</Button>
        </section>
      })()}
      {(() => {
        const review = currentGoalReview(goal)
        if (review === undefined) return null
        return (
          <section aria-label="最近审核">
            <h3 className={css.subsectionTitle}>最近审核：{reviewVerdictText(review.verdict)}（第 {review.candidate?.iteration ?? '未知'} 轮）</h3>
            <p className={css.hint}>{review.summary}</p>
            {review.report !== undefined && <Button size="sm" variant="outline" onClick={() => onReport(review.report!.artifact.replace(/^artifact:\/\//, ''))}>读取审核报告</Button>}
            {review.original_request !== undefined && (
              <p className={css.hint}>
                原始要求：{reviewStatusText(review.original_request.status)} — {review.original_request.reason}
                {review.original_request.evidence.length > 0 && ` · 证据：${review.original_request.evidence.join('、')}`}
              </p>
            )}
            <ul className={css.list}>
              {review.criteria.map(check => {
                const criterion = goal.spec?.criteria?.find(item => item.id === check.criterion_id)
                return (
                  <li key={check.criterion_id}>
                    {criterion?.outcome ?? check.criterion_id} — {reviewStatusText(check.status)}：{check.reason}
                    {check.evidence.length > 0 && <span className={css.hint}>证据：{check.evidence.join('、')}</span>}
                  </li>
                )
              })}
            </ul>
            {review.next_step !== '' && <p className={css.hint}>下一步：{review.next_step}</p>}
          </section>
        )
      })()}
      {goal.review_failure_reason != null && (
        <section aria-label="独立审核状态" role="alert">
          <h3 className={css.subsectionTitle}>{goal.review_failure_stage === 'adjudicating' ? '宿主结论提交未完成' : '独立审核未完成'}</h3>
          <p className={css.hint}>{goal.review_failure_stage === 'adjudicating' ? '独立审核报告已保存；重试只恢复宿主提交，不重新执行任务。若证据已变化则重新审核。' : '本轮结果尚未被判定为满足或不满足；重试会复核已结束的本轮，不会重新执行任务。'}</p>
          <p className={css.hint}>审核原因：{goal.review_failure_reason}</p>
        </section>
      )}
      {goal.reason != null && <p className={css.hint}>决策：{goal.reason}</p>}
      {goal.status === 'failed' && <p className={css.hint}>本次运行失败，已停止自动执行。可显式重试原目标，保留契约、历史和已用额度。过期或轮次耗尽时先调整预算，再明确重试；不会自动重新执行。</p>}
      {goalCanResume(goal) && goalResumeBudgetExhausted(goal, nowUnixSecs) && <p className={css.hint}>恢复所需额度已耗尽，请先调整预算。</p>}
      {!workspaceTarget.peer && goal.status !== 'draft' && goalCanAdjustBudget(goal) && (
        <section aria-label="调整目标预算">
          <h3 className={css.subsectionTitle}>调整预算</h3>
          <label className={css.feedbackLabel}>总轮数上限
            <input className={css.goalFeedback} type="number" min="1" step="1" value={budgetTurns} placeholder={String(budget?.max_turns ?? '')} onChange={event => { setBudgetTurns(event.currentTarget.value) }} />
          </label>
          <label className={css.feedbackLabel}>从现在起允许分钟数
            <input className={css.goalFeedback} type="number" min="1" step="1" value={budgetMinutes} onChange={event => { setBudgetMinutes(event.currentTarget.value) }} />
          </label>
          <p className={css.hint}>未填写项保持不变；只调整预算，不自动恢复，Token 软限额保持不变。</p>
          <Button size="sm" variant="outline" disabled={busy || !driven || (!budgetTurns.trim() && !budgetMinutes.trim())} onClick={() => { act('budget') }}>调整预算</Button>
        </section>
      )}
      {workspaceTarget.peer ? <p className={css.hint}>请在目标设备上管理目标。</p> : goal.status === 'draft' ? (
        <>
          <p className={css.hint}>草案 ID {goal.id} · 修订 {goal.revision} · 确认后才开始执行。</p>
          {goal.draft_ready === false && <p className={css.hint}>草案正在整理或等待补充，完成前不能确认。</p>}
          <label className={css.feedbackLabel}>
            修改意见
            <textarea
              className={css.goalFeedback}
              aria-label="目标草案修改意见"
              value={feedback}
              onChange={event => { setFeedback(event.currentTarget.value) }}
              placeholder="例如：保留公开 API，并为失败路径补充可观察证据"
              rows={3}
            />
          </label>
          <div className={css.actions}>
            <Button size="sm" variant="outline" disabled={busy || !driven || goal.draft_ready === false} onClick={() => { act('confirm') }}>确认并启动</Button>
            <Button size="sm" variant="outline" disabled={busy || !driven || !feedback.trim()} onClick={() => { act('refine') }}>提交修改意见</Button>
            <Button size="sm" variant="ghost" disabled={busy || !driven} onClick={() => { act('cancel') }}>取消草案</Button>
          </div>
        </>
      ) : (
        <>
          <div className={css.actions}>
            {goal.status === 'active' && <Button size="sm" variant="outline" disabled={busy || !driven} onClick={() => { act('pause') }}>暂停</Button>}
            {goalCanResume(goal) && <Button size="sm" variant="outline" disabled={busy || !driven || goalResumeBudgetExhausted(goal, nowUnixSecs) || (goal.pending_effects?.length ?? 0) > 0} onClick={() => { act('resume') }}>
              {goal.status === 'failed' ? '重试目标' : goal.review_failure_reason == null ? '恢复' : goal.review_failure_stage === 'adjudicating' ? '重试提交' : '重试审核'}
            </Button>}
            {awaitingHumanApproval(goal) && <Button size="sm" variant="outline" disabled={busy || !driven} onClick={() => { act('approve') }}>批准完成</Button>}
            {(goal.status === 'blocked' || goal.status === 'failed') && (goal.pending_effects?.length ?? 0) > 0 && <Button size="sm" variant="outline" disabled={busy || !driven} onClick={() => { act('reconcile') }}>对账副作用</Button>}
            {!goalIsTerminal(goal) && <Button size="sm" variant="outline" disabled={busy || !driven} onClick={() => { act('cancel') }}>取消</Button>}
            {goalIsTerminal(goal) && <Button size="sm" variant="ghost" disabled={busy || !driven} onClick={() => { act('clear') }}>清除</Button>}
          </div>
          {promptAction !== null && (
            <div className={css.feedbackLabel} data-goal-evidence-prompt={promptAction}>
              <label>
                {promptAction === 'approve' ? '人工验收说明' : '副作用对账结论'}
                <textarea
                  className={css.goalFeedback}
                  aria-label={promptAction === 'approve' ? '人工验收说明' : '副作用对账结论'}
                  value={promptEvidence}
                  onChange={event => { setPromptEvidence(event.currentTarget.value) }}
                  rows={2}
                />
              </label>
              <div className={css.actions}>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy || !driven}
                  onClick={() => {
                    submitGoalAction(promptAction, {
                      goal_id: goal.id,
                      revision: goal.revision,
                      evidence: promptEvidence,
                    })
                  }}
                >
                  {promptAction === 'approve' ? '确认批准' : '确认对账'}
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  disabled={busy}
                  onClick={() => {
                    setPromptAction(null)
                    setPromptEvidence('')
                  }}
                >
                  取消
                </Button>
              </div>
            </div>
          )}
        </>
      )}
      {!driven && <p className={css.hint}>会话未打开：当前是落盘只读镜像，控制需要先打开会话。</p>}
      {goal.status !== 'draft' && <p className={css.hint}>修订 {goal.revision} · 每次变更按修订号提交；契约保持不变，预算仅由明确操作调整。</p>}
      {error !== undefined && <p className={css.error} role="alert">{error}</p>}
    </div>
  )
}

export function DetailPanel({
  session, width, tab, path, onTabChange, onPathChange, onClose, state,
  narrow = false, open = false, fullscreen = false, onFullscreenChange,
  canRevealFiles = false, hostPlatform,
  mounts = [], activeMountId, onSelectMount,
}: {
  session: SessionSummary
  width: number
  /** The live projection, for the diagnostics counters. */
  state: SessionState | undefined
  /** Visible tab; owned by the shell so commands can elect one. */
  tab: DetailTab
  /** Opened artifact or file, when the active tab has one. */
  path: string | undefined
  onTabChange: (tab: DetailTab) => void
  onPathChange: (path: string | undefined) => void
  onClose: () => void
  /** The frame draws the panel over the conversation: compact chrome, 44px targets. */
  narrow?: boolean
  /**
   * The sidebar is on screen.
   *
   * A phone closes it by moving it away rather than unmounting it, so this is
   * the only signal that says "the reader is looking again" — and a file the
   * agent rewrote meanwhile must not still be the one on screen.
   */
  open?: boolean
  /** The panel covers the frame; the shell owns the flag so the frame can yield. */
  fullscreen?: boolean
  onFullscreenChange?: ((next: boolean) => void) | undefined
  /** Local loopback desktop server supports revealing files in the OS file manager. */
  canRevealFiles?: boolean
  /** Server OS identifier (`macos`, `windows`, `linux`, ...), for localized reveal labels. */
  hostPlatform?: string
  /** Dynamic remote workspace mounts attached to this session. */
  mounts?: readonly SessionMountSummary[]
  /** Currently selected mount id in the Files tab (`undefined` = primary local workspace). */
  activeMountId?: string | undefined
  onSelectMount?: ((mountId: string | undefined) => void) | undefined
}) {
  const [internalMountId, setInternalMountId] = useState<string | undefined>(undefined)
  const resolvedActiveMountId = onSelectMount !== undefined ? activeMountId : internalMountId
  const activeMount = mounts.find(m => m.mount_id === resolvedActiveMountId)
  const effectiveMountId = activeMount?.mount_id
  const setMountId = (next: string | undefined): void => {
    if (onSelectMount !== undefined) onSelectMount(next)
    else setInternalMountId(next)
  }
  const [mountUploadBusy, setMountUploadBusy] = useState(false)
  const [mountUploadNotice, setMountUploadNotice] = useState<string | undefined>(undefined)
  const mountUploadInputRef = useRef<HTMLInputElement>(null)
  /** Open files, in the order they were opened. */
  const [tabs, setTabs] = useState<string[]>([])
  /** The file on screen; undefined shows the directory tree. */
  const [active, setActive] = useState<string | undefined>(undefined)
  /** Directory the tree shows. The shell only owns files, so browsing is panel state. */
  const [directory, setDirectory] = useState('')
  const [syncedPath, setSyncedPath] = useState(path)
  /** Set while the panel's own tab switch clears the path, so that is not read as a fresh election. */
  const selfSwitch = useRef(false)
  const [sourceView, setSourceView] = useState(false)
  const [wrap, setWrap] = useState(true)
  /** 当前展开「…」菜单的文件（绝对路径）；一次只开一个。 */
  const [menuFile, setMenuFile] = useState<string | undefined>(undefined)
  const [fileMenu, setFileMenu] = useState(false)
  const [revealError, setRevealError] = useState<string | undefined>(undefined)
  // Hardware back closes an open overflow menu before anything else in the
  // panel: the menu is the newest thing the reader opened.
  useBackHandler(fileMenu || menuFile !== undefined ? () => { setFileMenu(false); setMenuFile(undefined); return true } : undefined)

  // The shell elects a file (a changed-file card, a command, a re-open): adopt
  // it as a tab. The reader switching tabs clears the path too, and that is
  // not an election: the file they were on stays open.
  useEffect(() => {
    if (path === syncedPath) {
      selfSwitch.current = false
      return
    }
    const isSelf = selfSwitch.current
    selfSwitch.current = false
    setSyncedPath(path)
    if (tab === 'files' && !isSelf) {
      setSourceView(false)
      if (path === undefined) {
        setActive(undefined)
      } else if (!path.endsWith('/')) {
        setActive(path)
        setTabs(current => (current.includes(path) ? current : [...current, path]))
      }
    }
  }, [path, syncedPath, tab])

  // A stand-in for "the turn may have written a file": the number of transcript
  // rows and the turns they belong to. Tools write files, so a settled tool row
  // or a finished turn is the cheapest honest signal that a preview is stale —
  // and it costs no request until the panel actually decides to re-read.
  const contentRevision = useMemo(() => {
    const items = state?.items ?? []
    let tools = 0
    for (const item of items) if (item.kind === 'tool') tools += 1
    return `${items.length}:${tools}:${state?.turnCount ?? 0}`
  }, [state?.items, state?.turnCount])

  const prevMountId = useRef<string | undefined>(effectiveMountId)
  useEffect(() => {
    if (prevMountId.current !== effectiveMountId) {
      prevMountId.current = effectiveMountId
      setTabs([])
      setActive(undefined)
      setDirectory('')
      setSourceView(false)
      setMountUploadNotice(undefined)
    }
  }, [effectiveMountId])

  // If the previously selected mount was detached, automatically fall back to local.
  useEffect(() => {
    if (resolvedActiveMountId !== undefined && activeMount === undefined) {
      setMountId(undefined)
    }
  }, [resolvedActiveMountId, activeMount])

  const details = useDetails(session, tab, tab === 'files' ? (active ?? directory) : path, {
    goal: state?.goal,
    generation: state?.generation,
    mountId: effectiveMountId,
    open,
    contentRevision,
  })

  // Delegated children the live projection holds; the output tab lists them
  // beside the spilled outputs, sharing one expansion state with the chat rows.
  const subAgents = useMemo(
    () => (state?.items ?? []).filter((item): item is SubAgentItem => item.kind === 'sub_agent'),
    [state?.items],
  )

  // Fullscreen is a mode the reader can leave with the one key that always
  // means "back out".
  useEffect(() => {
    if (!fullscreen) return
    const onKey = (event: KeyboardEvent): void => {
      // A layer above (the command palette, a menu) already took this Escape.
      if (event.key === 'Escape' && !event.defaultPrevented) onFullscreenChange?.(false)
    }
    document.addEventListener('keydown', onKey)
    return () => {
      document.removeEventListener('keydown', onKey)
    }
  }, [fullscreen, onFullscreenChange])

  const selectTab = (next: DetailTab): void => {
    selfSwitch.current = true
    onTabChange(next)
    onPathChange(undefined)
  }
  const setPath = onPathChange

  const openFile = (next: string): void => {
    setSourceView(false)
    setActive(next)
    setTabs(current => (current.includes(next) ? current : [...current, next]))
    setPath(next)
  }
  const showTree = (): void => {
    setActive(undefined)
    setPath(undefined)
  }
  const closeTab = (target: string): void => {
    const remaining = tabs.filter(item => item !== target)
    setTabs(remaining)
    if (active !== target) return
    // Closing the last tab leaves the tree, never a stale document.
    const fallback = remaining[remaining.length - 1]
    setActive(fallback)
    setPath(fallback)
  }

  // Content is shown only for the tab that asked for it: a switch must not
  // paint the previous file while the next one is still in flight.
  const file = details.file !== undefined && details.file.path === active ? details.file : undefined
  const media = details.media !== undefined && details.media.path === active ? details.media : undefined
  const listing = details.directory === directory ? details.files : []
  const rendered = file !== undefined
    && (MARKDOWN_PATTERN.test(file.path) || isCsvPath(file.path) || isHtmlPath(file.path))
  const displayRoot = activeMount?.remote_path || session.execution_target?.remote_path || session.cwd
  const absolute = active === undefined ? '' : `${displayRoot.replace(/\/+$/, '')}/${active}`
  const isRemote = workspaceTarget.peer !== null
    || session.execution_target !== undefined
    || activeMount !== undefined
  const showReveal = !isRemote && canRevealFiles === true && nativeBridge() === undefined
  const revealFileLabel = hostPlatform === 'macos' ? '在 Finder 中显示' : '在文件管理器中显示'
  const revealDirLabel = hostPlatform === 'macos' ? '在 Finder 中打开' : '在文件管理器中打开'
  // Every workspace file (text, code, markdown, media, or binary) can be
  // downloaded as an attachment through the same safe `/files?raw=true&download=true` route.
  const downloadUrl = active === undefined
    ? undefined
    : api.fileRawUrl(session.id, active, {
        project: session.project_key,
        ...(effectiveMountId === undefined ? {} : { mountId: effectiveMountId }),
        download: true,
      })
  // A browser downloads by itself; an ArkWeb host needs a registered download
  // delegate, and without one the press is swallowed with no feedback at all.
  const canDownload = nativeBridge() === undefined || nativeCanDownload()
  const downloadFile = (url: string, name: string): void => {
    // An anchor with `download`, never a navigation: a native host intercepts
    // the first, while assigning an attachment URL to `location` replaces the
    // whole app when the server answers JSON (a session reaped mid-press).
    const anchor = document.createElement('a')
    anchor.href = url
    anchor.download = name
    anchor.rel = 'noopener'
    document.body.append(anchor)
    anchor.click()
    anchor.remove()
  }
  const handleReveal = async (relPath: string): Promise<void> => {
    setRevealError(undefined)
    try {
      const resp = await api.revealFile(session.id, relPath, session.project_key)
      if (resp.code !== 200) {
        setRevealError(resp.message || '无法打开文件管理器')
      }
    } catch (error) {
      setRevealError(error instanceof Error ? error.message : String(error))
    }
  }

  return (
    <div
      className={css.panel}
      data-detail-panel={tab}
      data-narrow={narrow || undefined}
      data-fullscreen={fullscreen || undefined}
      style={{ width: fullscreen ? undefined : width }}
    >
      <div className={css.panelBody}>
        <div className={css.tabStrip} role="tablist" aria-label="详情">
          {narrow && (
            <button type="button" className={css.iconButton} aria-label="返回" onClick={onClose}>
              <IconChevronLeftOutlineRegular size={16} />
            </button>
          )}
          {DETAIL_TABS.map(candidate => (
            <button
              key={candidate}
              type="button"
              role="tab"
              className={css.tab}
              aria-pressed={candidate === tab}
              aria-selected={candidate === tab}
              onClick={() => { selectTab(candidate) }}
            >
              {TAB_LABELS[candidate]}
            </button>
          ))}
          {!narrow && onFullscreenChange !== undefined && (
            <button
              type="button"
              className={css.iconButton}
              aria-label={fullscreen ? '退出全屏' : '全屏'}
              aria-pressed={fullscreen}
              onClick={() => { onFullscreenChange(!fullscreen) }}
            >
              <IconFullscreenOutlineRegular size={16} />
            </button>
          )}
          <Button
            size="sm"
            variant="ghost"
            className={clsx(css.close)}
            aria-label="收起详情"
            onClick={onClose}
          >
            收起
          </Button>
        </div>

        {tab === 'diagnostics' && <DiagnosticsTab session={session} state={state} />}

        {tab === 'task' && (
          <div className={css.body}>
            <h2 className={css.sectionTitle}>
              当前计划
              <Tag tone={details.plan.plan === null ? 'outline' : 'success'}>
                {details.plan.plan === null ? (details.plan.draft === null ? '无' : '草稿') : '已确认'}
              </Tag>
            </h2>
            {details.plan.plan !== null || details.plan.draft !== null
              ? (
                <MarkdownText
                  text={details.plan.plan ?? details.plan.draft ?? ''}
                  labels={MARKDOWN_LABELS}
                  variant="compact"
                />
              )
              : <p className={css.hint}>尚无计划</p>}
            <h2 className={css.sectionTitle}>
              Todo
              {details.todo.revision === undefined
                ? null
                : <Tag tone="quiet">revision {details.todo.revision}</Tag>}
            </h2>
            {(details.todo.items?.length ?? 0) === 0
              ? <p className={css.hint}>尚无待办</p>
              : (
                <ul className={css.list}>
                  {details.todo.items?.map(item => (
                    <li key={item.id} className={css.row}>
                      <StateDot state={todoState(item.status)} />
                      <span className={css.grow}>{item.id}: {item.content}</span>
                    </li>
                  ))}
                </ul>
              )}
            <p className={css.hint}>计划与 Todo 为只读；调整要求写进输入区。</p>
            <div className={css.actions}>
              <Button size="sm" variant="outline" disabled={details.loading} onClick={details.refresh}>刷新</Button>
            </div>
          </div>
        )}

        {tab === 'goal' && (
          <GoalTab
            key={`${sessionIdentity(session)}:${state?.generation ?? 'unknown'}:${details.goal.snapshot?.id ?? 'no-goal'}`}
            session={session}
            goal={details.goal.snapshot}
            driven={details.goal.driven}
            refresh={details.refresh}
            onReport={(id) => { onTabChange('outputs'); setPath(id) }}
          />
        )}

        {tab === 'files' && (
          <div className={css.body}>
            {mounts.length > 0 && (
              <div className={css.mountRootBar} role="tablist" aria-label="文件工作区根">
                <button
                  type="button"
                  role="tab"
                  aria-selected={effectiveMountId === undefined}
                  className={clsx(css.mountRootBtn, effectiveMountId === undefined && css.mountRootBtnActive)}
                  onClick={() => {
                    setMountId(undefined)
                    setPath(undefined)
                  }}
                >
                  本机工作区
                </button>
                {mounts.map(m => (
                  <button
                    key={m.mount_id}
                    type="button"
                    role="tab"
                    aria-selected={effectiveMountId === m.mount_id}
                    className={clsx(css.mountRootBtn, effectiveMountId === m.mount_id && css.mountRootBtnActive)}
                    title={`${m.peer_alias} · ${m.remote_path}`}
                    onClick={() => {
                      setMountId(m.mount_id)
                      setPath(undefined)
                    }}
                  >
                    @{m.alias}{m.read_only ? ' (只读)' : ''}
                  </button>
                ))}
                {activeMount !== undefined && !activeMount.read_only && (
                  <>
                    <input
                      ref={mountUploadInputRef}
                      type="file"
                      style={{ display: 'none' }}
                      onChange={(e) => {
                        const picked = e.target.files?.[0]
                        e.target.value = ''
                        if (!picked) return
                        setMountUploadBusy(true)
                        setMountUploadNotice(undefined)
                        void api.uploadMountFile(session.id, activeMount.mount_id, picked, session.project_key)
                          .then(() => {
                            setMountUploadNotice(`已上传 ${picked.name}`)
                            details.refresh()
                          })
                          .catch((err) => {
                            setMountUploadNotice(err instanceof Error ? err.message : String(err))
                          })
                          .finally(() => { setMountUploadBusy(false) })
                      }}
                    />
                    <button
                      type="button"
                      className={css.mountUploadBtn}
                      disabled={mountUploadBusy}
                      onClick={() => { mountUploadInputRef.current?.click() }}
                    >
                      {mountUploadBusy ? '上传中…' : '上传文件'}
                    </button>
                  </>
                )}
              </div>
            )}
            {mountUploadNotice !== undefined && (
              <p className={css.hint} role="status">{mountUploadNotice}</p>
            )}
            {/* 第二层顶栏：目录树开关 + 已打开的文件 + 当前文件操作。 */}
            <div className={css.filebar}>
              <button
                type="button"
                className={css.iconButton}
                aria-label="目录树"
                aria-pressed={active === undefined}
                onClick={showTree}
              >
                <IconFolderCloseRegular size={16} />
              </button>
              {/* The tree and the open file share one refresh: it re-reads
                  whichever of the two is on screen, and forgets the cache. */}
              <button
                type="button"
                className={css.iconButton}
                aria-label="刷新文件"
                onClick={details.refresh}
              >
                <IconRefreshOutlineRegular size={16} />
              </button>
              <div className={css.fileTabs} role="tablist" aria-label="已打开的文件">
                {tabs.map(candidate => (
                  <div key={candidate} className={clsx(css.fileTab, candidate === active && css.fileTabActive)}>
                    <button
                      type="button"
                      role="tab"
                      aria-selected={candidate === active}
                      className={css.fileTabLabel}
                      title={candidate}
                      onClick={() => { openFile(candidate) }}
                    >
                      {fileName(candidate)}
                    </button>
                    <button
                      type="button"
                      className={css.fileTabClose}
                      aria-label={`关闭 ${fileName(candidate)}`}
                      onClick={() => { closeTab(candidate) }}
                    >
                      <IconCloseOutlineRegular size={12} />
                    </button>
                  </div>
                ))}
              </div>
              {(file !== undefined || media !== undefined) && active !== undefined && (
                <>
                  {showReveal && (
                    <button
                      type="button"
                      className={css.iconButton}
                      aria-label={revealFileLabel}
                      title={revealFileLabel}
                      onClick={() => { void handleReveal(active) }}
                    >
                      <IconFolderOpenOutlineRegular size={16} />
                    </button>
                  )}
                  {isRemote && downloadUrl !== undefined && canDownload && (
                    <a
                      href={downloadUrl}
                      download={fileName(active)}
                      rel="noopener"
                      className={css.iconButton}
                      aria-label={`下载 ${fileName(active)}`}
                      title="下载文件"
                    >
                      <IconDownloadOutlineRegular size={16} />
                    </a>
                  )}
                  <Menu
                    open={fileMenu}
                    onClose={() => { setFileMenu(false) }}
                    portal
                    anchor={(
                      <button
                        type="button"
                        className={css.iconButton}
                        aria-label="当前文件操作"
                        aria-expanded={fileMenu}
                        onClick={() => { setFileMenu(!fileMenu) }}
                      >
                        <IconEllipsisOutlineRegular />
                      </button>
                    )}
                  >
                    <MenuItemButton onSelect={() => { setFileMenu(false); details.refresh() }}>
                      刷新
                    </MenuItemButton>
                    {/* Reading a document and reading its bytes are different
                        operations: a PDF or an image has no body to copy. */}
                    {file !== undefined && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); void writeClipboard(file.content) }}>
                        复制正文
                      </MenuItemButton>
                    )}
                    {rendered && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); setSourceView(!sourceView) }}>
                        {sourceView ? '切换为渲染' : '切换为源码'}
                      </MenuItemButton>
                    )}
                    {(!rendered || sourceView) && file !== undefined && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); setWrap(!wrap) }}>
                        {wrap ? '关闭自动换行' : '开启自动换行'}
                      </MenuItemButton>
                    )}
                    {showReveal && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); void handleReveal(active) }}>
                        {revealFileLabel}
                      </MenuItemButton>
                    )}
                    {downloadUrl !== undefined && canDownload && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); downloadFile(downloadUrl, fileName(active)) }}>
                        下载
                      </MenuItemButton>
                    )}
                    {nativeBridge()?.openFile !== undefined && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); nativeOpenFile(absolute) }}>
                        预览
                      </MenuItemButton>
                    )}
                    {nativeBridge()?.shareFile !== undefined && (
                      <MenuItemButton onSelect={() => { setFileMenu(false); nativeShareFile(absolute) }}>
                        分享
                      </MenuItemButton>
                    )}
                  </Menu>
                </>
              )}
            </div>
            {/* Where the workbench is: the opened file, or the directory the
                tree is showing. Stuck under the file bar, so a long path never
                scrolls out of reach. */}
            <p className={css.docCrumb} data-workbench-path={active ?? directory} title={active ?? directory}>
              {active !== undefined ? active : (directory === '' ? '项目根目录' : directory)}
            </p>
            {active !== undefined
              ? (media !== undefined
                  ? (
                    <div className={css.mediaPane}>
                      {media.kind === 'image' && (
                        <ImagePreview
                          path={media.path}
                          url={media.url}
                          downloadUrl={downloadUrl}
                          nativePath={absolute}
                        />
                      )}
                      {(media.kind === 'audio' || media.kind === 'video') && (
                        <MediaPreview
                          path={media.path}
                          url={media.url}
                          kind={media.kind}
                          downloadUrl={downloadUrl}
                          nativePath={absolute}
                        />
                      )}
                      {media.kind === 'pdf' && (
                        <Suspense fallback={<p className={css.hint}>加载 PDF 阅读器…</p>}>
                          {/* Keyed by URL: a failed engine, or a rewrite that
                              moved `_v`, must remount instead of keeping the
                              previous document's state. */}
                          <PdfPreview
                            key={media.url}
                            path={media.path}
                            url={media.url}
                            fallback={(
                              <BinaryFallback
                                path={media.path}
                                url={downloadUrl ?? media.url}
                                nativePath={absolute}
                                reason="PDF 阅读器无法在此设备启动"
                              />
                            )}
                          />
                        </Suspense>
                      )}
                      {media.kind === 'binary' && (
                        <BinaryFallback
                          path={media.path}
                          url={downloadUrl ?? media.url}
                          nativePath={absolute}
                        />
                      )}
                    </div>
                  )
                  : file === undefined
                    ? (details.error === undefined && <p className={css.hint}>读取中…</p>)
                    : (
                      <div className={clsx((!rendered || sourceView) && wrap && css.wrapLines)}>
                        <FilePreview key={file.path} path={file.path} content={file.content} source={sourceView} />
                      </div>
                    )
                )
              : (
                <>
                  {/* 移动端专属：交给原生目录树，那里能分享文件、用其他应用打开。 */}
                  {nativeBridge()?.openWorkspaceFiles !== undefined && (
                    <div className={css.actions}>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => {
                          // 把 web 当前所在目录带过去：原生页直接落在这里，不用重新找。
                          const base = session.cwd.replace(/\/+$/, '')
                          const dir = directory === '' ? '' : `/${directory}`
                          nativeBridge()?.openWorkspaceFiles?.(`${base}${dir}`)
                        }}
                      >
                        在 App 中浏览（分享 / 打开）
                      </Button>
                    </div>
                  )}
                  {/* 本机桌面端：直接在 OS 文件管理器打开当前目录。 */}
                  {showReveal && (
                    <div className={css.actions}>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => { void handleReveal(directory.replace(/\/+$/, '')) }}
                      >
                        <IconFolderOpenOutlineRegular size={14} />
                        {revealDirLabel}
                      </Button>
                    </div>
                  )}
                  {/* Inside a directory, going back up is the reader's next move; the
                      root needs no control because there is nothing above it. */}
                  {directory !== '' && (
                    <div className={css.actions}>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => { setDirectory(parentPath(directory) ?? '') }}
                      >
                        {parentPath(directory) === undefined ? '返回项目根目录' : '返回上级'}
                      </Button>
                    </div>
                  )}
                  {listing.length === 0
                    ? <p className={css.hint}>{details.loading || details.directory !== directory ? '读取中…' : '此目录为空'}</p>
                    : (
                      <ul className={css.list}>
                        {listing.map(entry => {
                          // One separator between the workspace and the entry, whatever the two sides end with.
                          const base = directory === '' ? '' : (directory.endsWith('/') ? directory : `${directory}/`)
                          const entryRel = `${base}${entry.name}`
                          const entryAbsolute = `${session.cwd.replace(/\/$/, '')}/${entryRel}`
                          const entryDownloadUrl = entry.dir
                            ? undefined
                            : api.fileRawUrl(session.id, entryRel, { project: session.project_key, download: true })
                          return (
                            <li key={entry.name} className={css.fileRow}>
                              <button
                                type="button"
                                className={css.fileButton}
                                aria-label={entry.dir ? `展开目录 ${entry.name}` : `打开文件 ${entry.name}`}
                                onClick={() => {
                                  const next = `${entryRel}${entry.dir ? '/' : ''}`
                                  if (entry.dir) setDirectory(next)
                                  else openFile(next)
                                }}
                              >
                                {entry.dir ? '▸' : '·'} {entry.name}
                              </button>
                              {/* The size is what tells a scanned PDF from a
                                  one-page one before the reader opens it. */}
                              {!entry.dir && entry.size != null && (
                                <span className={css.fileSize}>{formatBytes(entry.size)}</span>
                              )}
                              {showReveal && (
                                <button
                                  type="button"
                                  className={css.fileAction}
                                  aria-label={`${revealFileLabel}：${entry.name}`}
                                  title={revealFileLabel}
                                  onClick={() => { void handleReveal(entryRel) }}
                                >
                                  <IconFolderOpenOutlineRegular size={14} />
                                </button>
                              )}
                              {isRemote && !entry.dir && entryDownloadUrl !== undefined && canDownload && (
                                <a
                                  href={entryDownloadUrl}
                                  download={entry.name}
                                  rel="noopener"
                                  className={css.fileAction}
                                  aria-label={`下载 ${entry.name}`}
                                  title="下载文件"
                                >
                                  <IconDownloadOutlineRegular size={14} />
                                </a>
                              )}
                              {/* 手机端专属：系统预览 / 分享，桌面没有原生宿主不渲染。 */}
                              {!entry.dir && nativeBridge() !== undefined && (
                                <Menu
                                  open={menuFile === entryAbsolute}
                                  onClose={() => { setMenuFile(undefined) }}
                                  portal
                                  anchor={(
                                    <button
                                      type="button"
                                      className={css.fileAction}
                                      aria-label={`文件操作：${entry.name}`}
                                      onClick={() => {
                                        setMenuFile(menuFile === entryAbsolute ? undefined : entryAbsolute)
                                      }}
                                    >
                                      <IconEllipsisOutlineRegular />
                                    </button>
                                  )}
                                >
                                  <MenuItemButton
                                    onSelect={() => { setMenuFile(undefined); nativeOpenFile(entryAbsolute) }}
                                  >
                                    预览
                                  </MenuItemButton>
                                  <MenuItemButton
                                    onSelect={() => { setMenuFile(undefined); nativeShareFile(entryAbsolute) }}
                                  >
                                    分享
                                  </MenuItemButton>
                                </Menu>
                              )}
                            </li>
                          )
                        })}
                      </ul>
                    )}
                </>
              )}
            {revealError !== undefined && <p className={css.error} role="alert">{revealError}</p>}
            {details.error !== undefined && <p className={css.error} role="alert">{details.error}</p>}
          </div>
        )}

        {tab === 'outputs' && (
          <div className={css.body}>
            <h2 className={css.sectionTitle}>工具输出</h2>
            {details.artifact === undefined
              ? (details.artifacts.length === 0
                ? <p className={css.hint}>{details.loading ? '读取中…' : '没有落盘的超长输出'}</p>
                : (
                  <ul className={css.list}>
                    {details.artifacts.map(entry => (
                      <li key={entry.id}>
                        <button
                          type="button"
                          className={css.fileButton}
                          onClick={() => { setPath(entry.id) }}
                        >
                          {entry.tool === undefined ? entry.id : `${entry.tool} · ${entry.id}`}
                        </button>
                      </li>
                    ))}
                  </ul>
                ))
              : (
                <>
                  <div className={css.actions}>
                    <Button size="sm" variant="outline" onClick={() => { setPath(undefined) }}>返回列表</Button>
                  </div>
                  <ReadBlock
                    label={details.artifact.name}
                    lines={fileLines(details.artifact.content)}
                    totalLines={fileLines(details.artifact.content).length}
                    labels={READ_LABELS}
                    maxLines={64}
                  />
                </>
              )}
            {subAgents.length > 0 && (
              <div className={css.subAgents} data-sub-agents="">
                <h2 className={css.sectionTitle}>子代理</h2>
                {subAgents.map(item => <SubAgentRow key={item.sessionId} item={item} />)}
              </div>
            )}
            {revealError !== undefined && <p className={css.error} role="alert">{revealError}</p>}
            {details.error !== undefined && <p className={css.error} role="alert">{details.error}</p>}
          </div>
        )}
      </div>
    </div>
  )
}
