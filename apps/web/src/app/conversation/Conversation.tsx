import { target as workspaceTarget } from '../../data/target.ts'
/**
 * Center column: the conversation surface. Header (title + run state), the
 * transcript scroller and the composer seat are laid out with the copied
 * ConversationRoot stylesheet; the blank session shows the hero instead of a
 * transcript.
 */

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { MarkdownDelegateProvider } from '../../ui/primitives/markdown/MarkdownDelegate.tsx'
import type { SessionMountSummary, SessionSummary } from '../../data/api.ts'
import { api } from '../../data/api.ts'
import { findTurnKey, type LocateTarget } from '../../data/locateTurn.ts'
import { projectTurns } from '../../data/transcriptProjection.ts'
import { Button, ConnectionIndicator, IconPanelLeftOutlineRegular, StateDot, Tooltip } from '../../ui/primitives/index.ts'
import type { ConnectionIndicatorState } from '../../ui/primitives/index.ts'
import type { SessionState } from '../../data/types.ts'
import type { ProjectionItem } from '../../data/types.ts'
import { useBackHandler } from '../../data/backStack.ts'
import { openExternalUrl } from '../../data/native.ts'
import type { ProcessDisplay } from '../settings/preferences.ts'
import type { InputReceipt } from '../../data/types.ts'
import type { ReceiptStamp } from '../../data/useSessionView.ts'
import type { SessionConnection } from '../../data/useSessionView.ts'
import { PendingInputs } from './PendingInputs.tsx'
import { useAttachments } from './useAttachments.ts'
import { Composer } from './Composer.tsx'
import type { ComposerOperationState } from './Composer.tsx'
import { MinkMark } from '../brand/MinkMark.tsx'
import { PeerDisconnectNotice, PeerHeaderChip, PeerPendingNotice } from '../PeerSwitcher.tsx'
import { usePeerUi } from '../peerUi.tsx'
import { IconBranchOutlineRegular, IconChevronDownOutlineRegular, IconEllipsisOutlineRegular, IconSettingsOutlineRegular, Menu, MenuItemButton } from '../../ui/primitives/index.ts'
import { Transcript } from './Transcript.tsx'
import { TurnNavigator } from './TurnNavigator.tsx'
import { StatsPills } from './StatsPills.tsx'
import navCss from './TurnNavigator.module.css'
import { GoalBar } from './GoalBar.tsx'
import type { GoalSnapshot } from '../../data/api.ts'
import type { ReadingChrome } from '../shell/useReadingChrome.ts'
import { useReadingScroll } from '../shell/useReadingScroll.ts'
import { useStickToBottom, TAIL_SLACK, type ScrollAnchor } from './useStickToBottom.ts'
import { readingChromePinned } from '../shell/readingChromeRules.ts'
import chatCss from './ChatView.module.css'
import expandCss from '../details/ExpandButton.module.css'
import rootCss from './ConversationRoot.module.css'
import heroCss from './HeroShell.module.css'

export interface ConversationProps {
  state: SessionState | undefined
  title: string
  /** Live session open in the server runtime; sending requires it. */
  open: boolean
  /** Live-stream state, when the controller reports one. */
  connection?: SessionConnection | undefined
  /** Reopen the runtime and rebuild the projection from its snapshot. */
  onReconnect?: (() => void) | undefined
  /** The session the composer and the pending strip act on. */
  session: SessionSummary | undefined
  /** Load/open/interrupt failure reported by the session view. */
  error?: string | undefined
  /** Session open/load failure (recoverable via retry). */
  openError?: string | undefined
  /** In-session action failure (send/stop), shown without mislabeling session open state. */
  actionError?: string | undefined
  onDismissActionError?: (() => void) | undefined
  /** Whether the right detail panel is showing. */
  detailsOpen: boolean
  onToggleDetails: () => void
  /** How much of each turn's process the transcript shows. */
  processDisplay: ProcessDisplay
  /** Queue a fresh turn; resolves to an error message, or undefined. */
  onSend: (
    text: string,
    attachmentIds: readonly string[],
    attachmentKeys?: readonly string[],
  ) => Promise<string | undefined>
  /** Queue guidance for the running turn. */
  onGuide: (
    text: string,
    turnId: string,
    attachmentIds: readonly string[],
    attachmentKeys?: readonly string[],
  ) => Promise<string | undefined>
  /** Fold a receipt the pending strip changed back into the projection. */
  onReceiptChanged: (receipt: InputReceipt, started?: ReceiptStamp) => void
  /** Capture the view epoch/runtime generation before a receipt mutation. */
  receiptStamp?: () => ReceiptStamp
  /** Run one slash command for this session. */
  onCommand: (text: string) => Promise<{ message: string; ok: boolean }>
  /** Bumped when a command asks the transcript to return to its tail. */
  followTick: number
  /** Message from the last command, shown under the header. */
  notice: string | undefined
  /** Mobile reading chrome, when the shell runs in its narrow layout. */
  chrome?: ReadingChrome | undefined
  /** Open one changed file in the detail panel's file tab. */
  onOpenFile: (path: string) => void
  /** Open one spilled tool output in the detail panel's output tab. */
  onOpenArtifact: (id: string) => void
  /** Try the session open again after a failure (another process may hold it). */
  onRetryOpen: () => void
  /** Open the sidebar drawer; absent when the sidebar has its own column. */
  onOpenSidebar?: (() => void) | undefined
  /** This session's stored draft, restored into the composer. */
  draft: string
  /** An unresolved submission's body, used when the stored draft is empty. */
  pendingDraft?: string | undefined
  /** Persist the composer's draft with the session. */
  onDraftChange: (text: string) => void
  /** The model in force, as the session's runtime reports it. */
  webCommands?: readonly string[] | undefined
  providerSeat?: import('./Composer.tsx').ComposerProps['providerSeat']
  modelLabel?: string | undefined
  /** Alias choices the session's runtime honours. */
  modelChoices: readonly { alias: string; model: string }[]
  /** The vocabulary read is in flight. */
  modelLoading?: boolean | undefined
  /** Why the vocabulary read failed, when it did. */
  modelError?: string | undefined
  /** Switch the session's model to one of those aliases. */
  onModelChange: (model: string) => void
  /** The chrome is stepped aside for reading. */
  chromeHidden?: boolean | undefined
  /** Bring it back from the reading stack. */
  onRevealChrome?: (() => void) | undefined
  /** Open the settings panel. */
  onOpenSettings?: (() => void) | undefined
  /** Dynamic workspace mounts attached to this session. */
  mounts?: readonly SessionMountSummary[]
  /** Open the "+ 挂载目录" dialog (absent when peer mounting is unavailable). */
  onOpenMountDialog?: (() => void) | undefined
  /** Focus a mounted workspace in the right Files panel. */
  onFocusMount?: ((mountId: string) => void) | undefined
  /** Detach a mounted workspace from this session. */
  onRemoveMount?: ((mount: SessionMountSummary) => void) | undefined
  /** Whether older turns remain before the loaded window. */
  hasOlder: boolean
  /** Load one more page of history, keeping the reading position. */
  onLoadOlder: () => Promise<boolean>
  /** Run one revision-checked goal action; resolves to a refusal message. */
  onGoalAction: (
    action: 'pause' | 'resume' | 'cancel' | 'clear',
    goal: GoalSnapshot,
  ) => Promise<string | undefined>
  onStop: () => void
  /** Open the trajectory view, at one context projection's turn when a divider asks for it. */
  onOpenTrace?: ((projection?: ProjectionItem) => void) | undefined
  /** A view that takes the column over without unmounting the transcript. */
  overlay?: ReactNode
  /** Jump to the turn one trace turn names; the shell bumps `tick` per request. */
  locate?: { tick: number; target: LocateTarget } | undefined
}

/**
 * The server refuses to open a session another process holds by lease; a reader
 * can do something about that, so the card names the state and offers the retry.
 */
function readerReason(message: string): string {
  if (/locked by another process/i.test(message)) {
    return '此会话正被另一个进程占用（例如桌面端终端）；在那边结束后重试即可。'
  }
  return message
}

function OpenFailure({ reason, session, onRetry }: {
  reason: string
  session: SessionSummary | undefined
  onRetry: () => void
}) {
  const [choices, setChoices] = useState<string[]>([])
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const mounted = useRef(true)
  useEffect(() => {
    mounted.current = true
    return () => { mounted.current = false }
  }, [])
  const recover = async (provider?: string) => {
    if (!session || busy) return
    setBusy(true)
    setError('')
    try {
      if (provider === undefined) {
        const result = await api.sessionProvider(session.id, session.project_key)
        if (result.code !== 200) throw new Error(result.message)
        if (result.data.generation !== 'offline') throw new Error('会话已打开，请重试连接。')
        const names = result.data.providers.filter(p => p.available).map(p => p.provider)
        if (names.length === 0) throw new Error('没有可用的命名端点，请检查服务器配置。')
        setChoices(names)
      } else {
        const result = await api.setProvider(session.id, provider, 'offline', session.project_key)
        if (result.code !== 200) throw new Error(result.message)
        if (mounted.current) onRetry()
      }
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className={chatCss.openFailure} data-open-failure="" role="status">
      <span className={chatCss.openFailureTitle}>无法打开此会话</span>
      <span className={chatCss.openFailureBody}>{readerReason(reason)}</span>
      <Button size="sm" variant="outline" disabled={busy} onClick={onRetry}>重试</Button>
      {session && <Button size="sm" variant="outline" disabled={busy}
        onClick={() => { void recover() }}>重新选择端点</Button>}
      {choices.map(name => (
        <Button key={name} size="sm" variant="outline" disabled={busy}
          onClick={() => { void recover(name) }}>使用 {name}</Button>
      ))}
      {error && <span className={chatCss.openFailureBody}>{error}</span>}
    </div>
  )
}

/**
 * Render the conversation column.
 * @param props.state - projected session state, or undefined before it loads.
 * @param props.title - session title for the header.
 * @param props.open - whether the server runtime holds the session open.
 * @param props.onSend - submit a turn.
 * @param props.onStop - interrupt the running turn.
 * @returns the conversation element tree.
 */
export function Conversation({
  state, title, session, open, error, openError, actionError, onDismissActionError, detailsOpen, onToggleDetails, processDisplay,
  onSend, onGuide, onReceiptChanged, onCommand, followTick, notice, chrome,
  hasOlder, onLoadOlder, onGoalAction, onOpenFile, onOpenArtifact, onRetryOpen, onOpenSidebar, draft, pendingDraft, onDraftChange,
  receiptStamp,
  webCommands, providerSeat, modelLabel, modelChoices, modelLoading, modelError, onModelChange, onStop,
  connection, onReconnect,
  chromeHidden: chromeHiddenProp, onRevealChrome, onOpenSettings, onOpenTrace, overlay, locate,
  mounts = [], onOpenMountDialog, onFocusMount, onRemoveMount,
}: ConversationProps) {
  const scroller = useRef<HTMLDivElement>(null)
  const transcriptContent = useRef<HTMLDivElement>(null)
  const anchorRestore = useRef<ScrollAnchor | null>(null)
  const [loadingOlder, setLoadingOlder] = useState(false)
  const [moreOpen, setMoreOpen] = useState(false)
  // The overflow menu is the newest surface when it is open, so a hardware
  // back closes it instead of falling through to the shell's own steps.
  useBackHandler(moreOpen ? () => { setMoreOpen(false); return true } : undefined)
  const reading = useStickToBottom(state, scroller, transcriptContent, anchorRestore, followTick)
  useReadingScroll(chrome, scroller)
  // The reconnect control is an outage state, except for one short confirmation
  // after a successful reopen. Tracking the previous connection here keeps the
  // primitive presentational and the labels in the conversation's own words.
  const [recovered, setRecovered] = useState(false)
  const wasDisconnected = useRef(false)
  useEffect(() => {
    if (connection === undefined) return
    if (connection === 'disconnected' || connection === 'offline'
      || connection === 'closed' || connection === 'failed') {
      wasDisconnected.current = true
      setRecovered(false)
      return
    }
    // `connecting` is also the initial state. It must not count as an outage,
    // or every first open would flash the green recovered confirmation.
    if (connection !== 'connected') return
    if (!wasDisconnected.current) return
    wasDisconnected.current = false
    setRecovered(true)
    const timer = window.setTimeout(() => { setRecovered(false) }, 2200)
    return () => { window.clearTimeout(timer) }
  }, [connection])
  const connectionState: ConnectionIndicatorState | undefined = connection === undefined
    ? undefined
    : connection === 'connecting' ? 'connecting'
      : connection === 'connected' ? (recovered ? 'recovered' : undefined)
        : 'disconnected'
  // The reading controls keep clear of the input card, so its height is published
  // as it changes (the goal bar and the card both move it). A callback ref, because
  // the seat only exists once the session has a transcript to read.
  const seatObserver = useRef<ResizeObserver | null>(null)
  const seatRef = useCallback((node: HTMLDivElement | null) => {
    seatObserver.current?.disconnect()
    seatObserver.current = null
    if (node === null) {
      document.documentElement.style.removeProperty('--mk-seat-height')
      return
    }
    const publish = (): void => {
      document.documentElement.style.setProperty('--mk-seat-height', `${Math.round(node.getBoundingClientRect().height)}px`)
    }
    publish()
    const observer = new ResizeObserver(publish)
    observer.observe(node)
    seatObserver.current = observer
  }, [])

  // Image capability comes from the session's own snapshot; without one the
  // composer refuses files instead of uploading them.
  const imageLimits = state?.imageLimits ?? null
  const attachments = useAttachments(session, imageLimits)
  // 非图片文件直接落到会话工作目录：agent 用 Read / Bash / Python 都能拿到。
  const uploadFiles = useCallback(async (files: readonly File[]) => {
    if (session === undefined) throw new Error('会话尚未就绪')
    for (const file of files) {
      await api.uploadFile(session.id, file, session.project_key)
    }
  }, [session])
  const remoteTarget = session?.execution_target
  const effectiveUploadFiles = remoteTarget?.read_only ? undefined : uploadFiles
  const items = state?.items ?? []
  const generation = state?.generation
  useLayoutEffect(() => {
    const anchor = anchorRestore.current
    const box = scroller.current
    if (loadingOlder || anchor === null || box === null) return
    anchorRestore.current = null
    if (anchor.generation !== generation) return
    if (anchor.row && box.contains(anchor.row)) {
      box.scrollTop += anchor.row.getBoundingClientRect().top - box.getBoundingClientRect().top - anchor.rowTop
    } else {
      box.scrollTop = anchor.topBefore + box.scrollHeight - anchor.heightBefore
    }
  }, [loadingOlder, generation])
  const running = state?.running === true
  // A trace turn names the transcript turn to read: the jump is deliberate, so
  // it stops following the tail exactly as the turn navigator's own jump does.
  useEffect(() => {
    if (locate === undefined) return
    const key = findTurnKey(projectTurns([...items]), locate.target, hasOlder)
    if (key !== undefined) reading.jump(key)
    // One request per tick: a later state must not re-run the jump.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [locate?.tick])
  const blank = items.length === 0
  const effectiveOpenError = openError !== undefined ? openError : (actionError === undefined ? error : undefined)
  const workState = state?.workState ?? 'idle'
  // Only inputs the session still owes an answer for are listed; applied and
  // withdrawn receipts stay in the projection but leave the composer alone.
  const awaitingReceipts = (state?.inputs ?? []).filter(
    receipt => receipt.status !== 'applied' && receipt.status !== 'withdrawn',
  )
  // The chrome may only step aside for a reader who is only reading. Focus is
  // tracked by DOM containment so moving from the textarea into the composer's
  // own menu or attachment controls never counts as leaving it.
  const [composerFocused, setComposerFocused] = useState(false)
  const withinComposer = (node: EventTarget | null): boolean =>
    node instanceof Element && node.closest('[data-mink-composer]') !== null
  // A focused control that unmounts (the hero composer turning into the docked
  // one after the first message) never delivers its own focusout, so the DOM is
  // re-read after every render: focus is DOM state, not a guess.
  useEffect(() => {
    if (composerFocused && !withinComposer(document.activeElement)) setComposerFocused(false)
  })
  // Composer-local operations (a command in flight, a refused command or send)
  // pin the chrome too. The composer reports state, not display text, so a
  // successful notice never locks the reading mode.
  const [composerOperation, setComposerOperation] = useState<ComposerOperationState>({
    pending: false,
    failed: false,
  })
  const peerUi = usePeerUi()
  const remotePeerState = (() => {
    if (remoteTarget === undefined || peerUi?.inventory === undefined) return undefined
    const inv = peerUi.inventory
    const peerRec = inv.settings.peers[remoteTarget.peer_id]
    if (peerRec === undefined) {
      return { status: 'offline' as const, label: '未配对' }
    }
    if (inv.near[remoteTarget.peer_id]) {
      return { status: 'lan' as const, label: '局域网' }
    }
    const relayConnected = Boolean(inv.relay_statuses?.some(r => r.connected))
      && (peerRec.allow_relay ?? true)
    if (relayConnected) {
      return { status: 'relay' as const, label: '中继' }
    }
    return { status: 'offline' as const, label: '离线' }
  })()
  const peerDisconnected = peerUi?.targetPeer !== null && peerUi?.connection.tone === 'error'
  const onComposerOperation = useCallback((operation: ComposerOperationState) => {
    setComposerOperation(current => (
      current.pending === operation.pending && current.failed === operation.failed
        ? current
        : operation
    ))
  }, [])
  const chromePinned = readingChromePinned({
    composerFocused,
    attachmentCount: attachments.entries.length,
    running,
    awaitingInputs: awaitingReceipts.length,
    submissionPending: pendingDraft !== undefined || composerOperation.pending,
    hasError: effectiveOpenError !== undefined || actionError !== undefined || composerOperation.failed,
    // A first open is not a recovery: only an outage (or its brief recovered
    // confirmation) keeps the chrome on screen.
    connectionNotice: recovered
      || peerDisconnected
      || (connection !== undefined && connection !== 'connected' && connection !== 'connecting')
      || (connection === 'connecting' && wasDisconnected.current),
  })
  useEffect(() => {
    chrome?.setInputLocked(chromePinned)
  }, [chrome, chromePinned])
  // Presentation follows the same predicate, so a state already hidden at the
  // moment a pin appears never renders half-hidden chrome.
  const chromeHidden = (chrome?.hidden ?? false) && !chromePinned
  // Hiding the chrome hands the input region's height to the transcript, and that
  // height change lands mid-gesture: this record keeps the reader's distance from
  // the live end across it, so the taller reading area shows the same lines instead
  // of jumping — and, with the flow change, of losing them entirely.
  const metrics = useRef({ rawGap: 0, scrollTop: 0 })
  useEffect(() => {
    const box = scroller.current
    if (box === null) return
    metrics.current = { rawGap: box.scrollHeight - box.scrollTop - box.clientHeight, scrollTop: box.scrollTop }
  })
  useLayoutEffect(() => {
    const box = scroller.current
    if (box === null) return
    // A reader inside the history keeps their line: the content did not move, only
    // the viewport grew, so the offset is left alone (hiding the chrome changes the
    // box's bottom padding, which sits below the content and moves nothing). A
    // reader at the end is pinned there, or the space the chrome gives back would
    // show as emptiness under the last turn.
    if (metrics.current.rawGap <= TAIL_SLACK && box.scrollHeight > box.clientHeight) {
      box.scrollTop = box.scrollHeight - box.clientHeight
    }
    metrics.current = {
      rawGap: box.scrollHeight - box.scrollTop - box.clientHeight,
      scrollTop: box.scrollTop,
    }
  }, [chromeHidden])

  const pending = session === undefined
    ? null
    : (
      <PendingInputs
        receipts={awaitingReceipts}
        session={session}
        captureStamp={receiptStamp}
        onChanged={onReceiptChanged}
      />
    )

  return (
    // Focus is read from the whole column so either composer (hero or docked)
    // pins the chrome; containment keeps a menu or picker inside the card from
    // counting as leaving it.
    <div
      className={rootCss.root}
      data-chrome={chromeHidden ? 'hidden' : 'shown'}
      onFocusCapture={(event) => { if (withinComposer(event.target)) setComposerFocused(true) }}
      onBlurCapture={(event) => { if (!withinComposer(event.relatedTarget)) setComposerFocused(false) }}
    >
      <header className={rootCss.header} data-chrome-hidden={chromeHidden || undefined}>
        <div className={rootCss.titleRow}>
          {/* A drawer covers its own toggle, so the centre carries one too. */}
          {onOpenSidebar !== undefined && (
            <Tooltip label="展开侧栏" side="bottom" delayMs={400}>
              <Button
                size="sm"
                className={expandCss.button}
                aria-label="展开侧栏"
                data-sidebar-open-button
                onClick={onOpenSidebar}
              >
                <IconPanelLeftOutlineRegular className={expandCss.icon} />
              </Button>
            </Tooltip>
          )}
          <div className={rootCss.titleCluster}>
            <span className={rootCss.crumbCurrent}>{title}</span>
            <StateDot state={running ? 'ongoing' : workState === 'error' ? 'error' : 'idle'} />
            {remoteTarget !== undefined && (
              <span
                className={rootCss.execPill}
                data-remote-exec-pill
                title={`${remoteTarget.peer_alias} · ${remoteTarget.remote_path}`}
              >
                <span
                  className={
                    remotePeerState?.status === 'lan'
                      ? rootCss.execDotLan
                      : remotePeerState?.status === 'relay'
                        ? rootCss.execDotRelay
                        : rootCss.execDotOffline
                  }
                />
                <span>
                  执行于 {remoteTarget.peer_alias} / {remoteTarget.share_label}
                </span>
                {remoteTarget.read_only && <span className={rootCss.execTag}>只读</span>}
              </span>
            )}
          </div>
          {onOpenSidebar !== undefined && <PeerHeaderChip />}
          {connectionState !== undefined && (
            <ConnectionIndicator
              state={connectionState}
              disconnectedLabel={connection === 'closed'
                ? '会话已关闭，重新打开'
                : connection === 'offline' ? '网络离线，重新连接' : '连接已断开，重新连接'}
              connectingLabel="正在连接"
              recoveredLabel="已恢复"
              reconnectActionLabel="重新连接会话"
              restartActionLabel="重新连接会话"
              onReconnect={() => { onReconnect?.() }}
            />
          )}
          {/* The trace's own entry. A phone gets it from the overflow menu, so
              the header keeps room for the title; while the trace covers the
              column its own way back takes over. */}
          {onOpenTrace !== undefined && overlay === undefined && (onOpenSidebar === undefined
            ? (
              <Tooltip label="轨迹" side="bottom" delayMs={400}>
                <Button
                  size="sm"
                  className={expandCss.button}
                  aria-label="轨迹"
                  data-header-trace
                  onClick={() => { onOpenTrace() }}
                >
                  <IconBranchOutlineRegular className={expandCss.icon} />
                </Button>
              </Tooltip>
            )
            : (
              <Menu
                open={moreOpen}
                align="end"
                onClose={() => { setMoreOpen(false) }}
                anchor={(
                  <Tooltip label="更多操作" side="bottom" delayMs={400}>
                    <Button
                      size="sm"
                      className={expandCss.button}
                      aria-label="更多操作"
                      aria-haspopup="menu"
                      aria-expanded={moreOpen}
                      onClick={() => { setMoreOpen(value => !value) }}
                    >
                      <IconEllipsisOutlineRegular className={expandCss.icon} />
                    </Button>
                  </Tooltip>
                )}
              >
                <MenuItemButton
                  icon={<IconBranchOutlineRegular size={16} />}
                  onSelect={() => { setMoreOpen(false); onOpenTrace() }}
                >
                  轨迹
                </MenuItemButton>
              </Menu>
            ))}
          {!workspaceTarget.peer && onOpenSettings !== undefined && (
            <Tooltip label="设置" side="bottom" delayMs={400}>
              <Button
                size="sm"
                className={expandCss.button}
                aria-label="设置"
                data-header-settings
                onClick={onOpenSettings}
              >
                <IconSettingsOutlineRegular className={expandCss.icon} />
              </Button>
            </Tooltip>
          )}
          {/* The way into a hidden panel: absent while the panel is shown. */}
          {!detailsOpen && (
            <Tooltip label="展开详情" side="bottom" delayMs={400}>
              <Button
                size="sm"
                className={expandCss.button}
                aria-label="展开详情"
                data-details-expand
                onClick={onToggleDetails}
              >
                <IconPanelLeftOutlineRegular className={expandCss.icon} />
              </Button>
            </Tooltip>
          )}
        </div>
      </header>
      {session !== undefined
        && remoteTarget === undefined
        && (mounts.length > 0 || onOpenMountDialog !== undefined) && (
          <div className={rootCss.mountBar} data-session-mount-bar>
            {mounts.map(m => (
              <span
                key={m.mount_id}
                className={rootCss.mountChip}
                title={`${m.peer_alias} · ${m.remote_path}`}
              >
                <button
                  type="button"
                  className={rootCss.mountChipLabel}
                  onClick={() => { onFocusMount?.(m.mount_id) }}
                >
                  @{m.alias}{m.read_only ? ' (只读)' : ''}
                </button>
                {onRemoveMount !== undefined && (
                  <button
                    type="button"
                    className={rootCss.mountChipRemove}
                    aria-label={`卸载 ${m.alias}`}
                    title={`卸载 ${m.alias}`}
                    onClick={() => { onRemoveMount(m) }}
                  >
                    ×
                  </button>
                )}
              </span>
            ))}
            {onOpenMountDialog !== undefined && (
              <button
                type="button"
                className={rootCss.mountAddBtn}
                onClick={onOpenMountDialog}
              >
                + 挂载目录
              </button>
            )}
          </div>
        )}
      {onOpenSidebar !== undefined && <PeerPendingNotice />}
      <PeerDisconnectNotice />
      {remoteTarget !== undefined && remotePeerState?.status === 'offline' && (
        <div className={rootCss.remoteOfflineBanner} role="status" data-remote-exec-offline>
          <span>
            执行节点「{remoteTarget.peer_alias}」当前离线或未连接，工具调用将不可用。
          </span>
          {peerUi !== null && (
            <button
              type="button"
              className={rootCss.retry}
              onClick={() => { void peerUi.refreshInventory() }}
            >
              重新检测
            </button>
          )}
        </div>
      )}
      {notice !== undefined && notice !== '' && (
        <p className={rootCss.notice} role="status">{notice}</p>
      )}
      {actionError !== undefined && (
        <div className={rootCss.actionError} role="alert" data-action-error="">
          <span>{actionError}</span>
          {onDismissActionError !== undefined && (
            <button type="button" className={rootCss.retry} onClick={onDismissActionError}>关闭</button>
          )}
        </div>
      )}
      {connection === undefined && state?.desynced && (
        <p className={rootCss.notice} role="status">连接已中断，正在重连…</p>
      )}
      <div className={rootCss.body}>
        <div
          className={rootCss.scrollBody}
          data-conversation-scroll=""
          ref={scroller}
            // `artifact://` references open the output tab, the way the legacy
            // workbench intercepts them; every other link keeps its own behavior.
            onClickCapture={(event) => {
              const anchor = event.target instanceof Element ? event.target.closest('a') : null
              const href = anchor?.getAttribute('href') ?? ''
              if (!href.startsWith('artifact://')) return
              event.preventDefault()
              onOpenArtifact(href.slice('artifact://'.length))
            }}
          >
          {/* A session that cannot be opened says so where the reader is looking
              — the transcript — with what to do about it, instead of a status
              line wedged under the header. */}
          {effectiveOpenError !== undefined && (
            <OpenFailure key={JSON.stringify([session?.project_key, session?.id])}
              session={session} reason={effectiveOpenError} onRetry={onRetryOpen} />
          )}
          {blank
            ? (
              <div className={heroCss.root}>
                <div className={heroCss.stack}>
                  <div className={heroCss.headline}>
                    <span className={heroCss.fishHitbox}>
                      <span className={heroCss.fish}>
                        <MinkMark size={34} />
                      </span>
                    </span>
                    <span className={heroCss.titleGroup}>
                      <span>今天想让 Mink 做什么？</span>
                    </span>
                  </div>
                  <div className={heroCss.body}>
                    <Composer
                      hero
                      running={running}
                      targetTurnId={state?.currentTurn ?? null}
                      disabled={!open || connection === 'closed'}
                      pending={pending}
                      attachments={attachments}
                      canAttach={imageLimits !== null}
                      onUploadFile={effectiveUploadFiles}
                      model={modelLabel ?? state?.model ?? ''}
                      webCommands={webCommands} providerSeat={providerSeat} modelChoices={modelChoices}
                      modelLoading={modelLoading}
                      modelError={modelError}
                      onModelChange={onModelChange}
                      onSend={onSend}
                      onGuide={onGuide}
                      onCommand={onCommand}
                      initialDraft={draft !== '' ? draft : (pendingDraft ?? '')}
                      onDraftChange={onDraftChange}
                      onStop={onStop}
                      onOperationStateChange={onComposerOperation}
                      onOpenSettings={onOpenSettings}
                    />
                  </div>
                </div>
              </div>
            )
            : (
              <div ref={transcriptContent}>
                {hasOlder && (
                  <div className={navCss.older}>
                    <button
                      type="button"
                      disabled={loadingOlder}
                      onClick={() => {
                        const box = scroller.current
                        // Prepending rows shifts everything down: hold the
                        // reader's viewport on the turn they were reading.
                        const top = box?.getBoundingClientRect().top ?? 0
                        const row = box && Array.from(box.querySelectorAll<HTMLElement>('[data-turn-key]'))
                          .find(turn => turn.getBoundingClientRect().bottom > top)
                        anchorRestore.current = box === null
                          ? null
                          : {
                              row: row ?? undefined,
                              rowTop: (row?.getBoundingClientRect().top ?? top) - top,
                              generation,
                              heightBefore: box.scrollHeight,
                              topBefore: box.scrollTop,
                            }
                        setLoadingOlder(true)
                        void onLoadOlder().then((added) => {
                          if (!added) anchorRestore.current = null
                        }, () => { anchorRestore.current = null }).finally(() => {
                          setLoadingOlder(false)
                        })
                      }}
                    >
                      {loadingOlder ? '加载中…' : '加载更早的轮次'}
                    </button>
                  </div>
                )}
                <MarkdownDelegateProvider
                  openFile={onOpenFile}
                  openExternalLink={openExternalUrl}
                >
                  <Transcript
                    items={items}
                    running={running}
                    processDisplay={processDisplay}
                    outcomes={state?.outcomes}
                    workState={workState}
                    onOpenFile={onOpenFile}
                    onOpenArtifact={onOpenArtifact}
                    onOpenTrace={onOpenTrace}
                  />
                </MarkdownDelegateProvider>
                {/* The reading column and the composer are separate regions: the
                    gap keeps the last row from sitting against the input card. */}
                <div className={rootCss.tailGap} aria-hidden />
                <TurnNavigator
                  items={items}
                  following={reading.following}
                  onJump={reading.jump}
                  onFollow={reading.follow}
                  leading={chromeHiddenProp === true && onRevealChrome !== undefined
                    ? (
                      <button
                        type="button"
                        className="mk-reveal"
                        aria-label="退出阅读模式"
                        onClick={onRevealChrome}
                      >
                        <IconChevronDownOutlineRegular size={16} />
                      </button>
                    )
                    : undefined}
                />
              </div>
            )}
        </div>
        {/* The composer is a sibling of the scrolling transcript, so it docks at
            the bottom of the column however short the history is. On a phone it
            also leaves the flow while the reader is in the transcript — but only
            when there is nothing to send: a draft or a pending attachment keeps
            the input on screen. */}
        {!blank && (
          <div
            className={rootCss.composerSeat}
            ref={seatRef}
            data-mink-composer-seat
            data-chrome-hidden={chromeHidden || undefined}
            data-chrome-collapsed={(chromeHidden && draft === '' && attachments.entries.length === 0) || undefined}
          >
            {!workspaceTarget.peer && <GoalBar goal={state?.goal ?? null} onAction={onGoalAction} />}
            <Composer
              hero={false}
              running={running}
              targetTurnId={state?.currentTurn ?? null}
              disabled={!open || connection === 'closed'}
              pending={pending}
              attachments={attachments}
              canAttach={imageLimits !== null}
              onUploadFile={effectiveUploadFiles}
              model={modelLabel ?? state?.model ?? ''}
              onSend={onSend}
              onGuide={onGuide}
              onCommand={onCommand}
              initialDraft={draft !== '' ? draft : (pendingDraft ?? '')}
              onDraftChange={onDraftChange}
              webCommands={webCommands} providerSeat={providerSeat} modelChoices={modelChoices}
              modelLoading={modelLoading}
              modelError={modelError}
              onModelChange={onModelChange}
              onStop={onStop}
              onOperationStateChange={onComposerOperation}
              onOpenSettings={onOpenSettings}
            />
            <StatsPills state={state} />
          </div>
        )}
      </div>
      {overlay !== undefined && (
        <div className={rootCss.cover} data-conversation-overlay="">{overlay}</div>
      )}
    </div>
  )
}
