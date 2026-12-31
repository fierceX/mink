import { target } from '../data/target.ts'
/**
 * Workbench shell: three-column frame with the session sidebar, the
 * conversation and the detail panel, plus the settings dialog. Everything the
 * frame draws comes from the copied surfaces; this file owns the wiring.
 */

import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  api,
  type ExecutionTargetInput,
  type ExecutionTargetSummary,
  type GoalSnapshot,
  type SessionMountSummary,
  type SessionSummary,
} from '../data/api.ts'
import { useNow, useSessionCatalog } from '../data/useSessionCatalog.ts'
import {
  forgetAcceptedAttachments,
  mergeAttachments,
  readComposeDraft,
  sessionAttachmentsKey,
  sessionDraftKey,
  sessionPendingKey,
  settleComposeDraft,
  useSessionDraft,
  writeComposeDraft,
  writePendingSubmission,
  writeSessionDraftIfAbsent,
  type ComposeSelection,
  type PendingSubmission,
  type StoredAttachment,
} from '../data/sessionDraft.ts'
import { useLatest } from '../data/useLatest.ts'
import { useModelChoices } from '../data/useModelChoices.ts'
import { useSessionView } from '../data/useSessionView.ts'
import { projectName } from '../data/catalogFilter.ts'
import { isWebRetrievalCommand } from '../data/commands.ts'
import { SIDEBAR_DEFAULT } from './frame/columns.ts'
import { AppFrame } from './frame/AppFrame.tsx'
import { Conversation } from './conversation/Conversation.tsx'
import { NewConversation } from './conversation/NewConversation.tsx'
const DetailPanel = lazy(() => import('./details/DetailPanel.tsx').then(m => ({ default: m.DetailPanel })))
import type { DetailTab } from './details/useDetails.ts'
const SettingsDialog = lazy(() => import('./settings/SettingsDialog.tsx').then(m => ({ default: m.SettingsDialog })))
const NewProjectDialog = lazy(() => import('./NewProjectDialog.tsx').then(m => ({ default: m.NewProjectDialog })))
const MountWorkspaceDialog = lazy(() => import('./MountWorkspaceDialog.tsx').then(m => ({ default: m.MountWorkspaceDialog })))
import {
  clearTempMountShare,
  getTempMountShareId,
} from '../data/tempMountStorage.ts'
import { local as localPeerApi } from './peerUi.tsx'
import { Button, Modal } from '../ui/primitives/index.ts'
const TrajectoryView = lazy(() => import('./trace/TrajectoryView.tsx').then(m => ({ default: m.TrajectoryView })))
const RelayManagerView = lazy(() => import('./relays/RelayManagerView.tsx').then(m => ({ default: m.RelayManagerView })))
import { CommandPalette, type PaletteEntry } from './commands/CommandPalette.tsx'
import { usePeerUi } from './peerUi.tsx'
import { runBackHandlers, useBackHandler } from '../data/backStack.ts'
import type { LocateTarget } from '../data/locateTurn.ts'
import { runCommand } from './commands.ts'
import { EmptyState } from './EmptyState.tsx'
import { NarrowBar } from './NarrowBar.tsx'
import { PeerDisconnectNotice, PeerPendingNotice } from './PeerSwitcher.tsx'
import { useReadingChrome } from './shell/useReadingChrome.ts'
import { useVisualViewport } from './shell/useVisualViewport.ts'
import { usePreferences } from './settings/preferences.ts'
import { groupSessions, sessionTitle } from './sidebar/SessionBrowser.tsx'
import { SidebarRoot } from './sidebar/SidebarRoot.tsx'
import { useWorkbenchLifecycle } from './useWorkbenchShortcuts.ts'
import { nativeBridge, nativeSetKeepScreenOn, openExternalUrl } from '../data/native.ts'
import {
  notificationTargetUrl,
  useNotifications,
  type NotificationEvent,
} from '../data/notifications.ts'
import { NotificationCenterModal } from './notifications/NotificationCenter.tsx'
import { Toast } from '../ui/primitives/Toast.tsx'
import { MarkdownDelegateProvider } from '../ui/primitives/markdown/MarkdownDelegate.tsx'

/** Key that identifies one session inside a project: `cwd:id`. */
function sessionKey(session: SessionSummary): string {
  return `${session.cwd}:${session.id}`
}

/** Slash commands the palette offers; a pick writes the command into the draft. */
const PALETTE_COMMANDS = ['goal', 'model', 'plan', 'todos', 'status', 'details', 'latest', 'inputs', 'compact', 'trace'] as const

/** A conversation that exists only in the browser until its first send. */
interface ComposingProject {
  cwd: string
  name: string
  executionTarget?: ExecutionTargetInput
}

function targetInputFromSummary(target: ExecutionTargetSummary | undefined): ExecutionTargetInput | undefined {
  if (target === undefined) return undefined
  return {
    peerId: target.peer_id,
    shareId: target.share_id,
    ptcStrategy: target.ptc_strategy,
  }
}

/** Restore the composing view from the URL, if this page reloaded into one. */
function initialComposing(): ComposingProject | undefined {
  if (typeof window === 'undefined') return undefined
  const params = new URLSearchParams(window.location.search)
  if (params.has('session')) return undefined
  const cwd = params.get('compose')
  if (cwd === null || cwd === '') return undefined
  const draft = readComposeDraft(cwd)
  return {
    cwd,
    name: projectName(cwd),
    ...(draft.executionTarget === undefined ? {} : { executionTarget: draft.executionTarget }),
  }
}

/**
 * Apply the endpoint/model chosen before the session existed.
 *
 * The session is already open here, so a switch goes through the same
 * generation-checked route the seat uses and a model-only pick through the
 * model route. Nothing chosen means no request at all.
 * @param session - the session the first send just created and opened.
 * @param selection - what the reader picked in the composing view.
 * @returns why it could not be applied, or undefined when it was applied.
 */
async function applySelection(
  session: SessionSummary,
  selection: ComposeSelection | undefined,
): Promise<string | undefined> {
  const provider = selection?.provider
  const model = selection?.model
  if (provider === undefined && model === undefined) return undefined
  const current = await api.sessionProvider(session.id, session.project_key)
  if (current.code !== 200) return current.message || `code ${current.code}`
  if (provider !== undefined && provider !== current.data.provider) {
    const switched = await api.setProvider(
      session.id,
      provider,
      current.data.generation,
      session.project_key,
      model,
    )
    return switched.code === 200 ? undefined : (switched.message || `code ${switched.code}`)
  }
  if (model !== undefined) {
    const applied = await api.setModel(session.id, model, session.project_key)
    return applied.code === 200 ? undefined : (applied.message || `code ${applied.code}`)
  }
  return undefined
}

export function App() {
  const peerUi = usePeerUi()
  const relayViewOpen = peerUi?.relayViewOpen === true
  const closeRelayView = peerUi?.closeRelayView
  const openRelayView = peerUi?.openRelayView
  const catalog = useSessionCatalog()
  const now = useNow()
  const [sidebarWidth, setSidebarWidth] = useState(SIDEBAR_DEFAULT)
  // The right track is closed until the reader opens the detail panel.
  const [rightbarWidth, setRightbarWidth] = useState(0)
  const [narrowExpanded, setNarrowExpanded] = useState(false)
  // Mirrors the frame's own breakpoint: a narrow frame draws the sidebar as a
  // drawer, and the centre's header is then the way back into it.
  const [narrow, setNarrow] = useState(false)
  // The URL's session is restored once, after the catalog knows about it; until
  // then the centre stays blank instead of flashing the empty state.
  const restored = useRef(false)
  const [restorePending, setRestorePending] = useState(() =>
    typeof window !== 'undefined' && new URLSearchParams(window.location.search).has('session'))
  const [settingsOpen, setSettingsOpen] = useState(false)
  // A page that reloaded into an older bundle than the server serves half-works in
  // ways that look like product bugs; comparing names makes it say so.
  const [staleBundle, setStaleBundle] = useState(false)
  const [localReveal, setLocalReveal] = useState<{ supported: boolean; platform?: string }>({ supported: false })
  const [notificationsOpen, setNotificationsOpen] = useState(false)
  // The shell follows the visible viewport on every browser, keyboard included.
  useVisualViewport()
  // The detail panel is controlled here so commands can elect a tab.
  const [detailTab, setDetailTab] = useState<DetailTab>('task')
  const [detailPath, setDetailPath] = useState<string | undefined>(undefined)
  const [activeMountId, setActiveMountId] = useState<string | undefined>(undefined)
  const [sessionMounts, setSessionMounts] = useState<SessionMountSummary[]>([])
  const [mountDialogOpen, setMountDialogOpen] = useState(false)
  const [tempShareCleanup, setTempShareCleanup] = useState<{ alias: string; shareId: string } | undefined>(undefined)
  // The detail panel's fullscreen mode is shell state: the frame has to yield
  // its columns, so the panel cannot own it alone.
  const [detailFullscreen, setDetailFullscreen] = useState(false)
  // What had focus when the right panel opened, so closing it hands focus back
  // instead of dropping it on the document body.
  const rightbarOpener = useRef<HTMLElement | null>(null)
  const rightbarWasOpen = useRef(false)
  useEffect(() => {
    const open = rightbarWidth > 0
    if (open && !rightbarWasOpen.current) {
      const focused = document.activeElement
      rightbarOpener.current = focused instanceof HTMLElement ? focused : null
    }
    rightbarWasOpen.current = open
  }, [rightbarWidth])
  const [followTick, setFollowTick] = useState(0)
  const [commandNotice, setCommandNotice] = useState<string | undefined>(undefined)
  // Narrow viewports read in a chrome-free mode; the media query below decides
  // whether that layout is in play at all.
  const [compact, setCompact] = useState(() =>
    typeof matchMedia === 'function' && matchMedia('(max-width: 767px)').matches)
  const { preferences, update } = usePreferences()
  const [current, setCurrent] = useState<SessionSummary | undefined>(undefined)
  // The trajectory view takes the conversation column over; the transcript stays
  // mounted under it, so the reading position survives the round trip.
  const [traceOpen, setTraceOpen] = useState(false)
  /** The projection generation the trace should open at, when a divider asked for it. */
  const [traceFocus, setTraceFocus] = useState<number | undefined>(undefined)
  const [paletteOpen, setPaletteOpen] = useState(false)
  const [locate, setLocate] = useState<{ tick: number; target: LocateTarget } | undefined>(undefined)
  // A different session is a different workspace: its panel starts small.
  useEffect(() => {
    setDetailFullscreen(false)
    setTraceOpen(false)
    setTraceFocus(undefined)
    setLocate(undefined)
    setActiveMountId(undefined)
    setMountDialogOpen(false)
    setSessionMounts(current?.mounts ?? [])
    if (current === undefined || current.execution_target !== undefined) return
    let cancelled = false
    void api.listSessionMounts(current.id, current.project_key)
      .then((res) => {
        if (!cancelled && res.code === 200) setSessionMounts(res.data.mounts ?? [])
      })
      .catch(() => {})
    return () => { cancelled = true }
  }, [current?.id, current?.project_key])

  const handleOpenFile = useCallback((path: string) => {
    setDetailTab('files')
    setDetailPath(path)
    setRightbarWidth(width => (width > 0 ? width : 360))
  }, [])

  const handleOpenArtifact = useCallback((id: string) => {
    setDetailTab('outputs')
    setDetailPath(id)
    setRightbarWidth(width => (width > 0 ? width : 360))
  }, [])

  const handleOpenTrace = useCallback((projection?: { viewGeneration?: number }) => {
    setTraceOpen(true)
    setTraceFocus(projection?.viewGeneration)
  }, [])
  // Closing the right panel also leaves fullscreen and returns focus to whatever
  // opened it.
  const closeRightbar = useCallback(() => {
    setRightbarWidth(0)
    setDetailFullscreen(false)
    const opener = rightbarOpener.current
    rightbarOpener.current = null
    if (opener !== null && document.contains(opener)) {
      window.requestAnimationFrame(() => { opener.focus() })
    }
  }, [])
  const [notice, setNotice] = useState<string | undefined>(undefined)
  // A failure after the first send has already created the session belongs to
  // that conversation, not to the sidebar: the drawer may be closed when the
  // reader sees it.
  const [sessionNotice, setSessionNotice] = useState<string | undefined>(undefined)
  // The composing view: no server session exists until the first send.
  const [composing, setComposing] = useState<ComposingProject | undefined>(initialComposing)
  const [newProjectOpen, setNewProjectOpen] = useState(false)
  const [newProjectSeed, setNewProjectSeed] = useState('')
  // 硬件返回：先关闭 Web 内弹层；没有可关闭的再退出应用。
  useEffect(() => {
    const handle = () => {
      // What opened last closes first: the palette, dialogs and any panel
      // overflow menu register themselves, everything else is a step of the shell.
      if (runBackHandlers()) return
      if (narrowExpanded) {
        setNarrowExpanded(false)
        return
      }
      if (detailFullscreen) {
        setDetailFullscreen(false)
        return
      }
      if (rightbarWidth > 0) {
        closeRightbar()
        return
      }
      if (traceOpen) {
        setTraceOpen(false)
        setTraceFocus(undefined)
        return
      }
      nativeBridge()?.closeApp?.()
    }
    window.addEventListener('mink-back', handle)
    return () => { window.removeEventListener('mink-back', handle) }
  }, [narrowExpanded, rightbarWidth, detailFullscreen, traceOpen, closeRightbar])
  useBackHandler(settingsOpen ? () => { setSettingsOpen(false); return true } : undefined)
  useBackHandler(newProjectOpen ? () => { setNewProjectOpen(false); return true } : undefined)
  useBackHandler(mountDialogOpen ? () => { setMountDialogOpen(false); return true } : undefined)
  useBackHandler(tempShareCleanup !== undefined ? () => { setTempShareCleanup(undefined); return true } : undefined)
  useBackHandler(paletteOpen ? () => { setPaletteOpen(false); return true } : undefined)
  // Session verbs are one at a time: a second click while the first request is
  // in flight would duplicate the session or the delete.
  const pending = useRef(false)
  // First-send requests can outlive the composing view. Their completion may
  // adopt the created session only while that same navigation is still current.
  const navigationEpoch = useRef(0)
  // The session in force now, for completions that resolve after a switch.
  const currentRef = useLatest(current)

  const groups = useMemo(() => groupSessions(catalog.sessions), [catalog.sessions])
  const view = useSessionView(current)
  const refreshCatalog = catalog.refresh
  const checkVersion = useCallback(() => {
    if (target.peer !== null) return
    void api.version().then((response) => {
      if (response.code !== 200) return
      setLocalReveal({
        supported: response.data.can_reveal_files === true,
        platform: response.data.platform,
      })
      const served = response.data.bundle
      const loaded = [...document.querySelectorAll('script[src]')]
        .map(node => node.getAttribute('src') ?? '')
        .find(src => src.includes('/assets/'))
      if (served === '' || loaded === undefined || loaded.includes(served)) return
      setStaleBundle(true)
    }).catch(() => {})
  }, [])

  const toggleSidebar = useCallback(() => {
    setSidebarWidth(w => (w === 0 ? SIDEBAR_DEFAULT : 0))
    setNarrowExpanded(open => !open)
  }, [])

  // The detail panel only exists with a session open; closing it hands focus
  // back to whatever opened it, exactly as the panel's own close does.
  const toggleDetails = useCallback(() => {
    if (current === undefined) return
    if (rightbarWidth > 0) closeRightbar()
    else setRightbarWidth(360)
  }, [current, rightbarWidth, closeRightbar])

  const openPalette = useCallback(() => { setPaletteOpen(true) }, [])

  useWorkbenchLifecycle({
    current,
    composingName: composing?.name,
    connection: view.connection,
    running: view.state?.running === true,
    refreshCatalog,
    checkVersion,
    reconnect: view.reconnect,
    stop: view.stop,
    toggleSidebar,
    toggleDetails,
    openPalette,
  })
  // 有会话在跑时让原生壳保持屏幕常亮（开关在原生设置页，默认关）；桌面无桥时空操作。
  const sessionRunning = view.state?.running === true
  useEffect(() => { nativeSetKeepScreenOn(sessionRunning) }, [sessionRunning])
  const previousConnection = useRef(view.connection)
  useEffect(() => {
    if (view.connection === 'connected' && previousConnection.current !== 'connected') {
      void refreshCatalog()
    }
    previousConnection.current = view.connection
  }, [refreshCatalog, view.connection])
  useEffect(() => {
    const onReconnected = () => { void refreshCatalog() }
    window.addEventListener('mink:peer-reconnected', onReconnected)
    return () => { window.removeEventListener('mink:peer-reconnected', onReconnected) }
  }, [refreshCatalog])
  // The draft lives with the session identity, not with the mounted composer.
  const draft = useSessionDraft(current === undefined ? undefined : sessionDraftKey(current))
  // The model vocabulary comes from the session's runtime (the same resolver the
  // CLI uses), so the seat offers exactly what can be switched to.
  const modelVocabulary = useModelChoices(current, view.open, view.state?.generation)
  const beginModelSwitch = modelVocabulary.beginSwitch
  const switchProvider = async (provider: string) => {
    const target = current
    const generation = modelVocabulary.generation
    if (!target || !generation || view.state?.running) return
    const settle = beginModelSwitch()
    try {
      const response = await api.setProvider(target.id, provider, generation, target.project_key)
      if (response.code !== 200) throw new Error(response.message)
      settle({ model: response.data.model })
    } catch (cause) {
      const error = cause instanceof Error ? cause.message : String(cause)
      if (settle({ error })) setCommandNotice('切换端点失败，' + error)
    }
  }
  const switchModel = useCallback((model: string) => {
    const target = current
    if (target === undefined) return
    const settle = beginModelSwitch()
    void (async () => {
      try {
        const response = await api.setModel(target.id, model, target.project_key)
        if (response.code !== 200) {
          const message = response.message || `code ${response.code}`
          if (settle({ error: message })) setCommandNotice(`切换模型失败：${message}`)
          return
        }
        // The seat takes the runtime's accepted label, then rereads the live
        // vocabulary. The reservation is checked against the initiating view.
        settle({ model: response.data.label !== '' ? response.data.label : model })
      } catch (cause) {
        const message = cause instanceof Error ? cause.message : String(cause)
        if (settle({ error: message })) setCommandNotice(`切换模型失败：${message}`)
      }
    })()
  }, [current, beginModelSwitch])

  // Chrome steps aside only in the narrow layout, with a session open and no
  // overlay covering it; hiding is presentation only.
  const chrome = useReadingChrome(compact && current !== undefined && rightbarWidth === 0 && !settingsOpen)
  useEffect(() => {
    if (typeof matchMedia !== 'function') return
    const query = matchMedia('(max-width: 767px)')
    const onChange = (): void => { setCompact(query.matches) }
    query.addEventListener('change', onChange)
    return () => { query.removeEventListener('change', onChange) }
  }, [])

  useEffect(() => {
    checkVersion()
  }, [checkVersion])

  // 原生页面（或另一个客户端）删掉了正在看的会话后，目录刷新不会自动把
  // 选中项清掉：主聊天区会停在已删除的会话上，再发消息就是 404。
  //
  // 只在"曾经在目录里出现过、现在没了"时清 —— 刚创建、目录还没刷到的会话
  // 不该被误清。
  const seenInCatalog = useRef<string | undefined>(undefined)
  useEffect(() => {
    if (catalog.loading || current === undefined) return
    const key = sessionKey(current)
    if (catalog.sessions.some((session) => sessionKey(session) === key)) {
      seenInCatalog.current = key
      return
    }
    if (seenInCatalog.current === key) {
      seenInCatalog.current = undefined
      setCurrent(undefined)
    }
  }, [catalog.loading, catalog.sessions, current])

  useEffect(() => {
    if (restored.current || current !== undefined) return
    const params = new URLSearchParams(window.location.search)
    const id = params.get('session')
    if (id === null) {
      setRestorePending(false)
      return
    }
    const project = params.get('project')
    const match = catalog.sessions.find(session => session.id === id
      && (project === null || session.project_key === project))
    // The catalog may not have answered yet: wait for it rather than giving up.
    if (match === undefined) {
      if (catalog.loading) return
      setRestorePending(false)
      return
    }
    restored.current = true
    setRestorePending(false)
    setComposing(undefined)
    setCurrent(match)
  }, [catalog.loading, catalog.sessions, current])

  const openSession = useCallback((session: SessionSummary) => {
    navigationEpoch.current += 1
    closeRelayView?.()
    setCurrent(session)
    setDetailPath(undefined)
    setTraceOpen(false)
    setTraceFocus(undefined)
    setComposing(undefined)
    setNotice(undefined)
    setSessionNotice(undefined)
    // On a phone the list is a drawer: choosing from it closes it, so the
    // conversation is what the reader sees next.
    setNarrowExpanded(false)
    // The session identity lives in the URL, so a reload (or a shared link)
    // returns to the same conversation instead of the empty state.
    const params = new URLSearchParams(window.location.search)
    params.set('session', session.id)
    params.set('project', session.project_key)
    params.delete('compose')
    window.history.replaceState(null, '', `${window.location.pathname}?${params.toString()}`)
  }, [])

  const catalogSessionsRef = useLatest(catalog.sessions)
  const openSessionRef = useLatest(openSession)
  const openPeerDialogRef = useLatest(peerUi?.openDialog)

  const handleNotificationNavigate = useCallback((event: NotificationEvent) => {
    setNotificationsOpen(false)
    if (event.kind === 'peer_pair_pending') {
      if (target.peer !== null) {
        window.location.assign('/')
      } else {
        openPeerDialogRef.current?.()
      }
      return
    }
    if (event.session_id === undefined || event.session_id === '') return
    const eventPeer = event.source_peer_id ?? null
    if (eventPeer === target.peer) {
      closeRelayView?.()
      const match = catalogSessionsRef.current.find(
        session => session.id === event.session_id
          && (event.project_key === undefined || session.project_key === event.project_key),
      )
      if (match !== undefined) {
        openSessionRef.current(match)
        return
      }
      // Session might be newly created and not yet in the cached catalog:
      // write the deep-link query params and refresh catalog so restoration picks it up.
      const url = notificationTargetUrl(event)
      if (url !== undefined) {
        window.history.replaceState(null, '', url)
        restored.current = false
        setCurrent(undefined)
        setRestorePending(true)
        refreshCatalog()
      }
      return
    }
    const url = notificationTargetUrl(event)
    if (url !== undefined) {
      window.location.assign(url)
    }
  }, [catalogSessionsRef, closeRelayView, openPeerDialogRef, openSessionRef, refreshCatalog])

  const notifications = useNotifications({
    currentSessionId: current?.id,
    browserEnabled: preferences.browserNotifications,
    inAppEnabled: preferences.inAppNotifications,
    onNavigate: handleNotificationNavigate,
  })

  /** Enter the browser-only conversation under one project. */
  const startComposing = useCallback((cwd: string, name: string, executionTarget?: ExecutionTargetInput) => {
    navigationEpoch.current += 1
    closeRelayView?.()
    setCurrent(undefined)
    setDetailPath(undefined)
    setTraceOpen(false)
    setTraceFocus(undefined)
    if (executionTarget !== undefined) {
      const existing = readComposeDraft(cwd)
      writeComposeDraft(cwd, { ...existing, executionTarget })
    }
    setComposing({
      cwd,
      name,
      ...(executionTarget === undefined ? {} : { executionTarget }),
    })
    setNotice(undefined)
    setSessionNotice(undefined)
    setRestorePending(false)
    const params = new URLSearchParams(window.location.search)
    params.delete('session')
    params.delete('project')
    params.set('compose', cwd)
    window.history.replaceState(null, '', `${window.location.pathname}?${params.toString()}`)
  }, [])

  const cancelComposing = useCallback(() => {
    navigationEpoch.current += 1
    setTraceOpen(false)
    setTraceFocus(undefined)
    setComposing(undefined)
    const params = new URLSearchParams(window.location.search)
    params.delete('compose')
    const query = params.toString()
    window.history.replaceState(null, '', query === '' ? window.location.pathname : `${window.location.pathname}?${query}`)
  }, [])

  const openNewProject = useCallback((seed: string) => {
    if (target.peer) {
      void target.defaultDirectory().then(cwd => startComposing(cwd, projectName(cwd))).catch(() => setSessionNotice('目标不可达或未授权'))
      return
    }
    setNewProjectSeed(seed)
    setNewProjectOpen(true)
  }, [startComposing])

  // 原生壳的桌面快捷方式（长按图标 →「新建会话」）派发 `mink:action`；桌面浏览器
  // 不会派发，这个监听是空操作。必须放在 `startComposing` / `openNewProject`
  // 声明之后：依赖数组在渲染期求值，写在前面会撞 TDZ。
  useEffect(() => {
    const onAction = (event: Event): void => {
      const detail = (event as CustomEvent<string>).detail
      if (detail !== 'new-session') return
      if (target.peer) { window.location.assign('/'); return }
      const project = groups[0]
      if (project === undefined) openNewProject('')
      else startComposing(project.cwd, project.name, targetInputFromSummary(project.executionTarget))
    }
    window.addEventListener('mink:action', onAction)
    return () => { window.removeEventListener('mink:action', onAction) }
  }, [groups, openNewProject, startComposing])

  // The palette's rows: what the shell can do right now. A slash command is
  // written into the draft rather than run, and only while the draft is empty —
  // the composer sends the draft as it stands, and a command must open it.
  const paletteEntries = useMemo<PaletteEntry[]>(() => {
    const openTab = (tab: DetailTab) => () => {
      setNarrowExpanded(false)
      setDetailTab(tab)
      setDetailPath(undefined)
      setRightbarWidth(width => (width > 0 ? width : 360))
    }
    const entries: PaletteEntry[] = []
    // These act on the open session's own panels. Without a session there is
    // nothing to show, and running one would only move state the reader cannot
    // see yet.
    if (current !== undefined) {
      entries.push(
        { id: 'trace', label: traceOpen ? '返回对话' : '打开轨迹', detail: '会话树', group: '导航', run: () => { setTraceOpen(open => !open); setTraceFocus(undefined) } },
        { id: 'files', label: '文件工作台', detail: '⌘J', group: '导航', run: openTab('files') },
        { id: 'outputs', label: '工具输出', group: '导航', run: openTab('outputs') },
        { id: 'task', label: '任务与计划', group: '导航', run: openTab('task') },
        { id: 'goal', label: '目标详情', group: '导航', run: openTab('goal') },
        { id: 'diagnostics', label: '诊断', group: '导航', run: openTab('diagnostics') },
      )
    }
    entries.push(
      { id: 'sidebar', label: '展开或收起侧栏', detail: '⌘B', group: '导航', run: toggleSidebar },
      { id: 'settings', label: '打开设置', group: '导航', run: () => { setSettingsOpen(true) } },
      ...(peerUi?.inventory !== undefined && openRelayView !== undefined
        ? [{
            id: 'relays',
            label: relayViewOpen ? '关闭中继管理' : '打开中继管理',
            detail: '多组中继',
            group: '导航',
            run: () => {
              if (relayViewOpen) closeRelayView?.()
              else openRelayView(peerUi.targetPeer)
            },
          }]
        : []),
      {
        id: 'new',
        label: '新建任务',
        group: '导航',
        run: () => {
          const project = groups[0]
          if (project === undefined) openNewProject('')
          else startComposing(project.cwd, project.name)
        },
      },
    )
    if (current !== undefined && draft.text === '') {
      for (const command of PALETTE_COMMANDS) {
        entries.push({
          id: `slash:${command}`,
          label: `/${command}`,
          detail: '写入草稿',
          group: '命令',
          run: () => {
            draft.write(`/${command} `)
            document.querySelector<HTMLTextAreaElement>('[data-mink-composer] textarea')?.focus()
          },
        })
      }
    }
    return entries
  }, [traceOpen, groups, current, draft, toggleSidebar, openNewProject, startComposing, peerUi?.inventory, peerUi?.targetPeer, relayViewOpen, openRelayView, closeRelayView])

  /**
   * First send: create the session, move the staged attachments into its own
   * store, and admit the turn through the same input queue normal turns use.
   * A refusal before creation keeps the composing view; a failure after it
   * adopts the session and keeps the text as that session's draft.
   */
  const sendFirst = useCallback(async (
    text: string,
    files: readonly File[],
    draftId: string,
    firstRequestId: string,
    selection?: ComposeSelection,
  ): Promise<string | undefined> => {
    if (composing === undefined) return '未选择项目'
    if (pending.current) return '正在创建会话，请稍候'
    pending.current = true
    const startedAtEpoch = navigationEpoch.current
    const mayAdopt = (): boolean => navigationEpoch.current === startedAtEpoch
    const project = composing
    let created: SessionSummary | undefined
    const adopt = (session: SessionSummary, message: string): void => {
      writeSessionDraftIfAbsent(session, text)
      // The session exists from here on, wherever the reader has navigated to:
      // its composing ids must not be reused for a later first message.
      settleComposeDraft(project.cwd, { draftId, requestId: firstRequestId, text })
      if (mayAdopt()) {
        openSession(session)
        setSessionNotice(message)
      }
      void catalog.refresh()
    }
    try {
      const firstPrompt = text.trim() === '' ? undefined : text
      const response = await api.createSession({
        cwd: project.cwd,
        draftId,
        ...(firstPrompt === undefined ? {} : { firstPrompt }),
        ...(project.executionTarget === undefined ? {} : { executionTarget: project.executionTarget }),
      })
      if (response.code !== 200) return response.message || `code ${response.code}`
      created = response.data
      // Attachment upload requires an active server runtime. Opening first also
      // makes a first-send with images follow the same session lifecycle as text.
      const opened = await api.openSession(created.id, created.project_key)
      if (opened.code !== 200) {
        adopt(created, `会话已创建，但打开失败：${opened.message || `code ${opened.code}`}`)
        return undefined
      }
      // The endpoint/model picked before the session existed belongs to this
      // conversation's first turn: apply it before anything is admitted. A
      // refusal keeps the words as the session's draft instead of sending them
      // to an endpoint the reader did not choose.
      const selectionError = await applySelection(created, selection)
      if (selectionError !== undefined) {
        adopt(created, `会话已创建，但应用所选模型失败：${selectionError}`)
        return undefined
      }
      const attachmentIds: string[] = []
      const storedAttachments: StoredAttachment[] = []
      const attachmentKeys: string[] = []
      for (const file of files) {
        const upload = await api.upload(created.id, file, created.project_key)
        if (upload.code !== 200) {
          adopt(created, `会话已创建，但附件上传失败：${upload.message || `code ${upload.code}`}`)
          return undefined
        }
        attachmentIds.push(upload.data.id)
        const key = `stored-${upload.data.id}-${storedAttachments.length + 1}`
        attachmentKeys.push(key)
        storedAttachments.push({ key, id: upload.data.id, name: file.name })
        // Keep each successful upload recoverable if a later image fails or
        // the browser reloads before the first input reaches the server.
        mergeAttachments(sessionAttachmentsKey(created), [
          { key, id: upload.data.id, name: file.name },
        ])
      }
      const webCommand = isWebRetrievalCommand(text)
      const input: PendingSubmission = {
        request_id: firstRequestId,
        text,
        target_turn_id: null,
        attachment_ids: webCommand ? [] : attachmentIds,
        attachment_snapshot: { known: true, keys: webCommand ? [] : attachmentKeys },
      }
      writePendingSubmission(sessionPendingKey(created), input)
      const submitted = await api.submitInput(created.id, {
        request_id: input.request_id,
        text: input.text,
        target_turn_id: input.target_turn_id,
        attachment_ids: input.attachment_ids,
      }, created.project_key)
      writePendingSubmission(sessionPendingKey(created), undefined)
      if (submitted.code !== 200) {
        adopt(created, `会话已创建，但首条消息提交失败：${submitted.message || `code ${submitted.code}`}`)
        return undefined
      }
      forgetAcceptedAttachments(sessionAttachmentsKey(created), input.attachment_snapshot)
      settleComposeDraft(project.cwd, { draftId, requestId: firstRequestId, text })
      if (mayAdopt()) openSession(created)
      void catalog.refresh()
      return undefined
    } catch (cause) {
      const message = cause instanceof Error ? cause.message : String(cause)
      if (created !== undefined) {
        adopt(created, `会话已创建，但首条消息结果未知：${message}`)
        return undefined
      }
      return message
    } finally {
      pending.current = false
    }
  }, [catalog, composing, openSession])

  const deleteSession = useCallback(async (session: SessionSummary) => {
    if (pending.current) return
    pending.current = true
    try {
      const response = await api.deleteSession(session.id, session.project_key)
      if (response.code !== 200) throw new Error(response.message || `code ${response.code}`)
      if (current !== undefined && sessionKey(current) === sessionKey(session)) setCurrent(undefined)
      await catalog.refresh()
    } catch (cause) {
      setNotice(cause instanceof Error ? cause.message : String(cause))
    } finally {
      pending.current = false
    }
  }, [catalog, current])

  /** One goal control: compare-and-set on the snapshot's revision, always. */
  const runGoalAction = useCallback(async (
    action: 'pause' | 'resume' | 'cancel' | 'clear',
    goal: GoalSnapshot,
  ): Promise<string | undefined> => {
    if (current === undefined) return '会话未打开'
    // A transport failure must reach the reader as an error line: the bar's
    // promise contract is "resolve to a message", never a rejected promise.
    try {
      const response = await api.goalAction(current.id, action, {
        goal_id: goal.id,
        revision: goal.revision,
      }, current.project_key)
      if (response.code !== 200) return response.message || `code ${response.code}`
      // The action changed the goal: fold the authoritative answer in now
      // instead of waiting for the lifecycle event to arrive.
      view.refreshGoal()
      return undefined
    } catch (cause) {
      return cause instanceof Error ? cause.message : String(cause)
    }
  }, [current, view.refreshGoal])

  /** Run a slash command against the open session and apply its effects. */
  const runSessionCommand = useCallback(async (text: string): Promise<{ message: string; ok: boolean }> => {
    const target = current
    if (target === undefined) return { message: '会话未打开', ok: false }
    const result = await runCommand(text, {
      session: target,
      state: view.state,
      createGoal: async (body) => {
        const response = await api.createGoal(target.id, body, target.project_key)
        // The goal bar is the feedback for a created goal: no extra notice.
        return response.code === 200
          ? { message: '', ok: true, effects: { openDetails: 'goal', refreshGoal: true } }
          : { message: `创建目标失败：${response.message || `code ${response.code}`}`, ok: false }
      },
    })
    // The command ran against the session that owned the composer: a reply that
    // arrives after a switch must not move the panel or say anything about the
    // session now on screen.
    if (currentRef.current?.id !== target.id || currentRef.current?.project_key !== target.project_key) {
      return { message: result.message, ok: result.ok }
    }
    // A command typed here answers in the composer's own line, right beside the
    // input; the notice line is for failures raised outside it (goal actions, a
    // refused model switch), so the same message never appears twice.
    setCommandNotice(undefined)
    if (result.ok) {
      const effects = result.effects
      if (effects?.openDetails !== undefined) {
        setDetailTab(effects.openDetails)
        setDetailPath(effects.path)
        setRightbarWidth(width => (width > 0 ? width : 360))
      }
      if (effects?.follow === true) setFollowTick(tick => tick + 1)
      if (effects?.openTrace === true) { setTraceOpen(true); setTraceFocus(undefined) }
      // A goal command changed the goal: re-read it so the bar and the open
      // detail tab show the authoritative revision without waiting for the
      // lifecycle event.
      if (effects?.refreshGoal === true) view.refreshGoal()
      // `/model` changes the session's model in the runtime:
      // re-read it so the seat shows the runtime's own answer.
      if (effects?.refreshModel === true) void modelVocabulary.refresh()
    }
    return { message: result.message, ok: result.ok }
  }, [current, currentRef, modelVocabulary, view.state])

  const canMountWorkspace = current !== undefined
    && current.execution_target === undefined
    && (target.peer !== null || Object.keys(peerUi?.inventory?.settings.peers ?? {}).length > 0)

  const handleFocusMount = useCallback((mountId: string) => {
    setActiveMountId(mountId)
    setDetailTab('files')
    setDetailPath(undefined)
    setRightbarWidth(width => (width > 0 ? width : 360))
  }, [])

  const handleRemoveMount = useCallback(async (mount: SessionMountSummary) => {
    if (current === undefined) return
    try {
      const res = await api.removeSessionMount(current.id, mount.mount_id, current.project_key)
      if (res.code !== 200) {
        setSessionNotice(res.message || `卸载失败（code ${res.code}）`)
        return
      }
      setSessionMounts(res.data.mounts ?? [])
      setActiveMountId(prev => (prev === mount.mount_id ? undefined : prev))
      const tempShareId = getTempMountShareId(target.peer, current.id, mount.mount_id)
      clearTempMountShare(target.peer, current.id, mount.mount_id)
      if (tempShareId !== null) {
        setTempShareCleanup({ alias: mount.alias, shareId: tempShareId })
      }
      void catalog.refresh()
    } catch (cause) {
      setSessionNotice(cause instanceof Error ? cause.message : String(cause))
    }
  }, [current, catalog])

  return (
    <MarkdownDelegateProvider openExternalLink={openExternalUrl}>
      <>
        <AppFrame
          sidebarWidth={sidebarWidth}
          onSidebarWidthChange={setSidebarWidth}
          rightbarWidth={rightbarWidth}
          onRightbarWidthChange={setRightbarWidth}
          rightbarFullscreen={detailFullscreen}
          narrowExpanded={narrowExpanded}
          onNarrowClose={() => { setNarrowExpanded(false) }}
          onNarrowChange={setNarrow}
          sidebar={(width, collapsed) => (
            <SidebarRoot
              collapsed={collapsed}
              width={width}
              drawer={narrow}
              groups={groups}
              selectedKey={current === undefined ? undefined : sessionKey(current)}
              now={now}
              notice={notice}
              onToggle={() => {
                if (sidebarWidth === 0) setSidebarWidth(SIDEBAR_DEFAULT)
                else setSidebarWidth(0)
                setNarrowExpanded(sidebarWidth === 0)
              }}
              onNewSession={() => {
                const project = groups[0]
                if (project === undefined) openNewProject('')
                else startComposing(project.cwd, project.name)
              }}
              onAddProject={() => { openNewProject(groups[0]?.cwd ?? '') }}
              unreadNotifications={notifications.unreadCount}
              onOpenNotifications={() => {
                setNarrowExpanded(false)
                setNotificationsOpen(true)
              }}
              onOpenSettings={() => { if (!target.peer) setSettingsOpen(true) }}
              onOpenFiles={current === undefined ? undefined : () => {
                // Opening the workbench is a navigation: the drawer gets out of
                // the way instead of waiting behind the panel.
                setNarrowExpanded(false)
                setDetailTab('files')
                setDetailPath(undefined)
                setRightbarWidth(width => (width > 0 ? width : 360))
              }}
              onOpenSession={openSession}
              onCreateIn={(group) => { startComposing(group.cwd, group.name, targetInputFromSummary(group.executionTarget)) }}
              onDeleteSession={(session) => { void deleteSession(session) }}
            />
          )}
          center={(
            <>
              {/* On a phone the sidebar is a drawer, and the empty state has no
                  header of its own: the bar is the one way in that always exists. */}
              {staleBundle && (
                <div className="mk-stale" role="status">
                  页面版本比服务端旧，部分功能可能不工作。
                  <button type="button" onClick={() => { window.location.reload() }}>刷新</button>
                </div>
              )}
              {relayViewOpen
                ? (
                  <Suspense fallback={null}>
                    <RelayManagerView
                      onClose={() => { closeRelayView?.() }}
                      onOpenSidebar={narrow ? () => { setNarrowExpanded(true) } : undefined}
                    />
                  </Suspense>
                )
                : (
                  <>
                    {/* Without a session there is no header to carry these, so the phone
                        gets its own bar; with one, the header's own row holds them and a
                        second bar would only cost the reader height. */}
                    {narrow && !chrome.hidden && current === undefined && (
                      <NarrowBar
                        loading={catalog.loading}
                        unreadNotifications={notifications.unreadCount}
                        onOpenSidebar={() => { setNarrowExpanded(true) }}
                        onOpenNotifications={() => { setNotificationsOpen(true) }}
                        onOpenSettings={() => { if (!target.peer) setSettingsOpen(true) }}
                      />
                    )}
                    {narrow && current === undefined && !restorePending && <PeerPendingNotice />}
                    {current === undefined && !restorePending && <PeerDisconnectNotice />}
                    {composing !== undefined && current === undefined && !restorePending
                      ? (
                        <NewConversation
                          key={composing.cwd}
                          cwd={composing.cwd}
                          projectName={composing.name}
                          executionTarget={composing.executionTarget}
                          onFirstSend={sendFirst}
                          onCancel={cancelComposing}
                          onOpenSettings={() => { if (!target.peer) setSettingsOpen(true) }}
                        />
                      )
                      : restorePending
                        ? <div className="mk-pending" data-session-restore-pending />
                        : current === undefined
                          ? (
                            <EmptyState
                              project={groups[0]}
                              loading={catalog.loading}
                              notice={notice ?? catalog.error}
                              onCreate={(group) => {
                                if (group === undefined) openNewProject('')
                                else startComposing(group.cwd, group.name, targetInputFromSummary(group.executionTarget))
                              }}
                            />
                          )
                          : (
                            <Conversation
                            // One session identity, one view: a switch must not carry the
                            // draft, attachments or reading position of another over.
                            key={`${current.project_key}:${current.id}`}
                            state={view.state}
                            session={current}
                            title={sessionTitle(current)}
                            open={view.open}
                            connection={view.connection}
                            onReconnect={view.reconnect}
                            error={view.error}
                            openError={view.openError}
                            actionError={view.actionError}
                            onDismissActionError={view.clearActionError}
                            detailsOpen={rightbarWidth > 0}
                            processDisplay={preferences.process}
                            notice={commandNotice ?? sessionNotice}
                            // Reading chrome is a narrow-layout affordance: a desktop
                            // view must not attach its click gestures at all.
                            chrome={compact ? chrome : undefined}
                            onOpenFile={handleOpenFile}
                            draft={draft.text}
                            pendingDraft={view.pendingDraft}
                            onDraftChange={draft.write}
                            // The runtime's own report wins over the transcript's echo: a
                            // switch is confirmed by re-reading it, not by the request.
                            modelLabel={modelVocabulary.model !== '' ? modelVocabulary.model : undefined}
                            providerSeat={modelVocabulary.provider && modelVocabulary.providers?.length ? {
                              current: modelVocabulary.provider,
                              choices: modelVocabulary.providers,
                              select: provider => { void switchProvider(provider) },
                              warnings: modelVocabulary.warnings ?? [],
                            } : undefined}
                            webCommands={modelVocabulary.capabilities?.web_commands ?? []}
                            modelChoices={modelVocabulary.choices}
                            modelLoading={modelVocabulary.loading}
                            modelError={modelVocabulary.error}
                            onModelChange={switchModel}
                            onRetryOpen={view.retry}
                            onOpenArtifact={handleOpenArtifact}
                            hasOlder={view.hasOlder}
                            onLoadOlder={view.loadOlder}
                            onGoalAction={runGoalAction}
                            onToggleDetails={() => { setRightbarWidth(360) }}
                            onSend={view.send}
                            onGuide={view.guide}
                            onReceiptChanged={view.mergeReceipt}
                            receiptStamp={view.receiptStamp}
                            onCommand={runSessionCommand}
                            followTick={followTick}
                            onStop={view.stop}
                            chromeHidden={compact && chrome.hidden}
                            onRevealChrome={chrome.reveal}
                            onOpenSidebar={narrow ? () => { setNarrowExpanded(true) } : undefined}
                            onOpenSettings={() => { if (!target.peer) setSettingsOpen(true) }}
                            onOpenTrace={target.peer ? undefined : handleOpenTrace}
                            mounts={sessionMounts}
                            onOpenMountDialog={canMountWorkspace ? () => { setMountDialogOpen(true) } : undefined}
                            onFocusMount={handleFocusMount}
                            onRemoveMount={(m) => { void handleRemoveMount(m) }}
                            locate={locate}
                            overlay={traceOpen
                              ? (
                                <Suspense fallback={null}>
                                  <TrajectoryView
                                    key={sessionKey(current)}
                                    session={current}
                                    focusViewGeneration={traceFocus}
                                    onClose={() => { setTraceOpen(false); setTraceFocus(undefined) }}
                                    onLocateTurn={(target) => {
                                      setTraceOpen(false)
                                      setTraceFocus(undefined)
                                      setLocate({ tick: Date.now(), target })
                                    }}
                                  />
                                </Suspense>
                              )
                              : undefined}
                          />
                        )}
                  </>
                )}
            </>
          )}
          rightbar={current === undefined ? undefined : (width) => (
            <Suspense fallback={null}>
              <DetailPanel
                // One session identity, one panel: open files and the browsed
                // directory never carry into another workspace.
                key={sessionKey(current)}
                session={current}
                width={width}
                tab={detailTab}
                path={detailPath}
                state={view.state}
                narrow={narrow}
                // A phone hides the panel by moving it away, not by unmounting
                // it, so the panel is told when it is on screen again: that is
                // its only cue to re-read a file the turn may have rewritten.
                open={rightbarWidth > 0}
                fullscreen={detailFullscreen}
                onFullscreenChange={setDetailFullscreen}
                canRevealFiles={localReveal.supported}
                hostPlatform={localReveal.platform}
                mounts={sessionMounts}
                activeMountId={activeMountId}
                onSelectMount={setActiveMountId}
                onTabChange={(next) => { setDetailTab(next); setDetailPath(undefined) }}
                onPathChange={setDetailPath}
                onClose={closeRightbar}
              />
            </Suspense>
          )}
        />
        {settingsOpen && (
          <Suspense fallback={null}>
            <SettingsDialog
              cwd={
                current?.execution_target !== undefined || composing?.executionTarget !== undefined
                  ? undefined
                  : (current?.cwd ?? composing?.cwd)
              }
              preferences={preferences}
              onChange={update}
              onClose={() => { setSettingsOpen(false) }}
              // A saved endpoint list changes what the seats may offer; the
              // runtime's own vocabulary is re-read rather than guessed.
              onSaved={() => { void modelVocabulary.refresh() }}
            />
          </Suspense>
        )}
        {newProjectOpen && (
          <Suspense fallback={null}>
            <NewProjectDialog
              seedPath={newProjectSeed}
              onClose={() => { setNewProjectOpen(false) }}
              onReady={(project) => {
                setNewProjectOpen(false)
                startComposing(project.cwd, project.name, project.executionTarget)
              }}
            />
          </Suspense>
        )}
        {mountDialogOpen && current !== undefined && (
          <Suspense fallback={null}>
            <MountWorkspaceDialog
              sessionId={current.id}
              projectKey={current.project_key}
              onClose={() => { setMountDialogOpen(false) }}
              onMounted={(mounts) => {
                setMountDialogOpen(false)
                setSessionMounts(mounts)
                void catalog.refresh()
              }}
            />
          </Suspense>
        )}
        {tempShareCleanup !== undefined && (
          <Modal
            open
            title="同时移除临时共享目录？"
            closeLabel="关闭提示"
            description={`已从远端会话卸载 @${tempShareCleanup.alias}。该目录是本次挂载时新建的临时共享，是否一并从本机共享目录列表中移除？`}
            onClose={() => { setTempShareCleanup(undefined) }}
            footer={(
              <>
                <Button size="sm" variant="ghost" onClick={() => { setTempShareCleanup(undefined) }}>
                  保留本机共享
                </Button>
                <Button
                  size="sm"
                  variant="primary"
                  onClick={() => {
                    const shareId = tempShareCleanup.shareId
                    setTempShareCleanup(undefined)
                    void localPeerApi(`/local/workspaces/${encodeURIComponent(shareId)}`, 'DELETE')
                      .then(() => { void peerUi?.refreshInventory() })
                      .catch((err) => {
                        setSessionNotice(err instanceof Error ? err.message : String(err))
                      })
                  }}
                >
                  一并移除
                </Button>
              </>
            )}
          >
            <p style={{ margin: 0, fontSize: 13 }}>移除后，远端设备将无法再访问该本机目录。</p>
          </Modal>
        )}
        <NotificationCenterModal
          open={notificationsOpen}
          items={notifications.items}
          unreadCount={notifications.unreadCount}
          isUnread={notifications.isUnread}
          permission={notifications.permission}
          onRequestPermission={() => {
            void notifications.requestPermission().then((next) => {
              if (next === 'granted') update({ browserNotifications: true })
            })
          }}
          onSelect={(event) => {
            notifications.markRead(event.id)
            handleNotificationNavigate(event)
          }}
          onMarkAllRead={notifications.markAllRead}
          onClearAll={notifications.clearAll}
          onClose={() => { setNotificationsOpen(false) }}
        />
        {notifications.toast !== undefined && (
          <Toast
            key={notifications.toast.id}
            tone={
              notifications.toast.kind === 'turn_completed' || notifications.toast.kind === 'goal_completed'
                ? 'success'
                : undefined
            }
            holdMs={6000}
            text={`${notifications.toast.source_peer_name ? `[${notifications.toast.source_peer_name}] ` : ''}${notifications.toast.title}：${notifications.toast.body}`}
            actions={[{
              prefix: ' · ',
              label: '查看',
              onClick: () => {
                const targetEvent = notifications.toast
                notifications.dismissToast()
                if (targetEvent !== undefined) {
                  notifications.markRead(targetEvent.id)
                  handleNotificationNavigate(targetEvent)
                }
              },
            }]}
            onDone={notifications.dismissToast}
          />
        )}
        <CommandPalette open={paletteOpen} entries={paletteEntries} onClose={() => { setPaletteOpen(false) }} />
      </>
    </MarkdownDelegateProvider>
  )
}
