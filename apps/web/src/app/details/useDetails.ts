/**
 * Detail-panel data: plan and todos, the goal snapshot, the artifact list and
 * the session's own file tree. One loader per tab, guarded by a revision token
 * so a slow response for a tab the reader already left never lands.
 */

import { useCallback, useEffect, useRef, useState, type Dispatch, type SetStateAction } from 'react'
import {
  api,
  FileNotTextError,
  FileReadError,
  type FileItem,
  type GoalSnapshot,
  type SessionSummary,
  type TodoSnapshot,
} from '../../data/api.ts'
import { sessionIdentity } from '../../data/sessionDraft.ts'
import { setVerifierAvailable } from '../../data/commands.ts'
import { classifyFile, isTextKind, type FilePreviewKind } from './fileKinds.ts'

/** Tabs the panel can show, in strip order. */
export const DETAIL_TABS = ['task', 'goal', 'files', 'outputs', 'diagnostics'] as const

/** One detail tab. */
export type DetailTab = typeof DETAIL_TABS[number]

export interface DetailsState {
  plan: { plan: string | null; draft: string | null }
  todo: TodoSnapshot
  /** Goal snapshot plus whether a live runtime is driving it. */
  goal: { snapshot: GoalSnapshot | null; driven: boolean }
  artifacts: { id: string; tool?: string }[]
  /** Opened artifact, when one is selected. */
  artifact: { name: string; content: string } | undefined
  files: FileItem[]
  /** Directory the listing belongs to, empty at the project root. */
  directory: string
  /** Opened file path and its content, when one is selected. */
  file: { path: string; content: string } | undefined
  /** Opened media, PDF or unknown binary: rendered from a URL, never cached. */
  media: { path: string; kind: FilePreviewKind; url: string } | undefined
  loading: boolean
  error: string | undefined
  refresh: () => void
}

/**
 * Whether an incoming goal should replace the one on screen. A cleared goal is
 * always the newest truth; otherwise the higher revision of the same goal wins,
 * so a REST seed cannot roll back a live event and the live mirror cannot roll
 * back a newer seed.
 */
function goalSupersedes(current: GoalSnapshot | null, incoming: GoalSnapshot | null): boolean {
  if (incoming === null) return true
  if (current === null) return true
  if (current.id !== incoming.id) return true
  return incoming.revision > current.revision
}

/** State that is visible only to the session/runtime identity that produced it. */
function useIdentityState<T>(
  identity: string,
  currentIdentity: React.MutableRefObject<string>,
  initial: T,
): [T, Dispatch<SetStateAction<T>>] {
  const initialRef = useRef(initial)
  const [slot, setSlot] = useState(() => ({ identity, value: initial }))
  const value = slot.identity === identity ? slot.value : initialRef.current
  const write = useCallback<Dispatch<SetStateAction<T>>>((next) => {
    setSlot(previous => {
      if (currentIdentity.current !== identity) return previous
      const base = previous.identity === identity ? previous.value : initialRef.current
      const updated = typeof next === 'function'
        ? (next as (previous: T) => T)(base)
        : next
      if (previous.identity === identity && Object.is(updated, previous.value)) return previous
      return { identity, value: updated }
    })
  }, [identity, currentIdentity])
  return [value, write]
}

const MAX_FILE_TAB_CACHE_ENTRIES = 50

/**
 * How long a silent refresh waits after the last change signal.
 *
 * A streaming turn publishes tool results far faster than a file read is worth
 * issuing, so only the quiet moment at the end of a burst is fetched.
 */
const REVALIDATE_DEBOUNCE_MS = 300

/**
 * Load the selected tab's data for one session.
 * @param summary - the open session, or undefined when none is selected.
 * @param tab - the visible tab.
 * @param path - the opened artifact or file path, when the tab has one.
 * @param live - the projection's goal, and the file-workbench signals: whether
 *   the panel is on screen and a counter that moves when the turn writes.
 * @returns the tab data and its reload control.
 */
export function useDetails(
  summary: SessionSummary | undefined,
  tab: DetailTab,
  path: string | undefined,
  live?: {
    goal: GoalSnapshot | null | undefined
    generation?: string
    /** Optional dynamic session mount id; isolated in `identity` and `fileCache`. */
    mountId?: string | undefined
    /** The sidebar is on screen; a phone closes it without unmounting the panel. */
    open?: boolean
    /** Moves when the turn produced new output, so a preview can be stale. */
    contentRevision?: string
  },
): DetailsState {
  const mountKey = live?.mountId ?? 'local'
  const sessionKey = summary === undefined ? 'closed' : sessionIdentity(summary)
  const identity = `${sessionKey}:${live?.generation ?? 'unknown'}:${mountKey}`
  const currentIdentity = useRef(identity)
  const fileCache = useRef(new Map<string, { path: string; content: string }>())
  useEffect(() => {
    if (currentIdentity.current !== identity) {
      currentIdentity.current = identity
      fileCache.current.clear()
    }
  }, [identity])
  const [plan, setPlan] = useIdentityState<DetailsState['plan']>(identity, currentIdentity, { plan: null, draft: null })
  const [todo, setTodo] = useIdentityState<TodoSnapshot>(identity, currentIdentity, {})
  const [goal, setGoal] = useIdentityState<DetailsState['goal']>(identity, currentIdentity, { snapshot: null, driven: false })
  const [artifacts, setArtifacts] = useIdentityState<{ id: string; tool?: string }[]>(identity, currentIdentity, [])
  const [artifact, setArtifact] = useIdentityState<{ name: string; content: string } | undefined>(identity, currentIdentity, undefined)
  const [files, setFiles] = useIdentityState<FileItem[]>(identity, currentIdentity, [])
  const [directory, setDirectory] = useIdentityState(identity, currentIdentity, '')
  const [file, setFile] = useIdentityState<{ path: string; content: string } | undefined>(identity, currentIdentity, undefined)
  const [media, setMedia] = useIdentityState<DetailsState['media']>(identity, currentIdentity, undefined)
  const [loading, setLoading] = useIdentityState(identity, currentIdentity, false)
  const [error, setError] = useIdentityState<string | undefined>(identity, currentIdentity, undefined)
  const revision = useRef(0)
  const [ticket, setTicket] = useState(0)
  /** The next load is a background refresh: no spinner, no blanking. */
  const quietNext = useRef(false)

  const refresh = useCallback(() => {
    if (currentIdentity.current !== identity) return
    fileCache.current.clear()
    quietNext.current = false
    setTicket(value => value + 1)
  }, [identity])

  // The panel outlives its own visibility: a phone closes the sidebar without
  // unmounting it, so nothing re-runs when the reader opens it again. Two
  // signals mean "what you are looking at may be stale" — the panel coming
  // back on screen, and the turn writing something — and both re-read the open
  // file quietly, once the burst settles.
  const visible = live?.open !== false
  const tabRef = useRef(tab)
  tabRef.current = tab
  const staleSignal = `${visible ? 'shown' : 'hidden'}:${live?.contentRevision ?? ''}`
  const lastStaleSignal = useRef(staleSignal)
  useEffect(() => {
    if (lastStaleSignal.current === staleSignal) return
    lastStaleSignal.current = staleSignal
    if (tabRef.current !== 'files') return
    // Nothing on screen can be stale. A closed sidebar still holds the panel
    // (and its media elements), and re-reading would download a file nobody is
    // looking at — once per quiet moment of a long turn. Coming back is a
    // signal of its own, so the read happens then.
    if (!visible) return
    const timer = setTimeout(() => {
      quietNext.current = true
      setTicket(value => value + 1)
    }, REVALIDATE_DEBOUNCE_MS)
    return () => { clearTimeout(timer) }
  }, [staleSignal, visible])

  // The projection already carries the goal the runtime publishes
  // (`goal_updated`), so the tab follows it instead of holding a snapshot from
  // the moment it was opened; the fetch below only seeds it. Every publication
  // also moves a counter: it is the order that decides who is newer, which a
  // `null` (a clear) or a fresh goal id cannot express by itself.
  const liveGoal = live?.goal
  const liveVersion = useRef(0)
  // A full seed for a new revision is fetched by bumping this nonce. It is not
  // a dependency on the live object: a clear also removes id/revision and must
  // not start a seed that could resurrect the cleared goal.
  const [goalSeed, setGoalSeed] = useState(0)
  const lastSeedGoal = useRef<string | undefined>(
    liveGoal === null || liveGoal === undefined ? undefined : `${liveGoal.id}:${liveGoal.revision}`,
  )
  // A signature, not object identity: the caller may hand over a fresh object
  // with the same value on every render, and processing it would setGoal in a
  // loop. The JSON is small (the stream carries a summary) and includes every
  // field a live publication can change.
  const liveKey = liveGoal === undefined
    ? undefined
    : liveGoal === null
      ? 'none'
      : JSON.stringify(liveGoal)
  const lastLiveKey = useRef<string | undefined>(undefined)
  useEffect(() => {
    if (liveGoal === undefined || liveKey === undefined) return
    if (lastLiveKey.current === liveKey) return
    lastLiveKey.current = liveKey
    liveVersion.current += 1
    if (liveGoal === null) {
      lastSeedGoal.current = undefined
    } else {
      const key = `${liveGoal.id}:${liveGoal.revision}`
      if (lastSeedGoal.current !== key) {
        lastSeedGoal.current = key
        setGoalSeed(seed => seed + 1)
      }
    }
    setGoal(current => {
      if (liveGoal === null) {
        return current.snapshot === null ? current : { snapshot: null, driven: current.driven }
      }
      if (current.snapshot === null || current.snapshot.id !== liveGoal.id) {
        return { snapshot: liveGoal, driven: current.driven }
      }
      if (liveGoal.revision < current.snapshot.revision) return current
      if (liveGoal.revision === current.snapshot.revision) {
        // Same contract revision: the stream owns status/waiting fields, while
        // the full read owns iteration/review history. Merge only here; a
        // newer revision must not inherit the previous revision's heavy fields.
        return { snapshot: { ...current.snapshot, ...liveGoal }, driven: current.driven }
      }
      // A revision jump replaces the detail snapshot with the summary. The
      // effect below sees the new revision and fetches `full=true` once, so old
      // iterations/reports cannot label the new contract.
      return { snapshot: liveGoal, driven: current.driven }
    })
  }, [liveGoal, liveKey])

  useEffect(() => {
    const target = summary
    if (target === undefined) {
      setPlan({ plan: null, draft: null })
      setTodo({})
      setGoal({ snapshot: null, driven: false })
      setArtifacts([])
      setArtifact(undefined)
      setFiles([])
      setDirectory('')
      setFile(undefined)
      setMedia(undefined)
      return
    }
    const token = ++revision.current
    const current = (): boolean => revision.current === token
      && currentIdentity.current === identity
    // A cached body paints immediately — switching tabs must not flash — and
    // the request still goes out: the cache remembers the last read, it does
    // not promise the file on disk is unchanged.
    const rel = tab === 'files' ? (path ?? '') : ''
    const cached = rel !== '' ? fileCache.current.get(rel) : undefined
    const quiet = quietNext.current || cached !== undefined
    quietNext.current = false
    if (cached !== undefined) {
      setFile(cached)
      setError(undefined)
    }
    // The projection's own counter when the seed starts: if it moved while the
    // seed was in flight, the live goal (a clear included) is the newer truth.
    const liveAtStart = liveVersion.current
    // An empty seed cannot erase a goal the projection announced after the
    // seed started. A null live value is different: it is the clear itself and
    // is handled by the live effect above.
    const liveGoalAtStart = liveGoal
    setLoading(!quiet)
    setError(undefined)
    void (async () => {
      try {
        if (tab === 'task') {
          const [planResponse, todoResponse] = await Promise.all([
            api.plan(target.id, target.project_key),
            api.todo(target.id, target.project_key),
          ])
          if (!current()) return
          if (planResponse.code !== 200 || todoResponse.code !== 200) {
            throw new Error(planResponse.message || todoResponse.message || '读取计划失败')
          }
          setPlan(planResponse.data)
          setTodo(todoResponse.data.todos ?? {})
        } else if (tab === 'goal') {
          const response = await api.goal(target.id, target.project_key, true)
          if (!current()) return
          if (response.code !== 200) throw new Error(response.message || '读取目标失败')
          // The goal endpoint reports the deployment's checker capability; the
          // command palette must offer `/goal verified` only when it exists.
          setVerifierAvailable(response.data.verifier === true)
          if (liveVersion.current === liveAtStart) {
            // Nothing in the projection moved while the seed was in flight: it
            // still describes the same moment, so it may fill the tab (including
            // "no goal"). An equal revision keeps the live snapshot and still
            // takes the seed's runtime flag.
            setGoal(current => {
              const seed = response.data.goal
              if (seed === null && liveGoalAtStart !== undefined && liveGoalAtStart !== null) {
                return current
              }
              if (seed !== null && current.snapshot !== null
                && seed.id === current.snapshot.id && seed.revision === current.snapshot.revision) {
                // The seed carries the fields the stream omits: keep the live
                // summary's newer status and fill the detail history under it.
                return { snapshot: { ...current.snapshot, ...seed }, driven: response.data.driven }
              }
              return goalSupersedes(current.snapshot, seed)
                ? { snapshot: seed, driven: response.data.driven }
                : { ...current, driven: response.data.driven }
            })
          } else {
            // The projection advanced: its goal wins, and only a seed that names
            // exactly the revision now shown may still report the runtime flag.
            setGoal(current => {
              const seed = response.data.goal
              if (seed === null || current.snapshot === null) return current
              if (seed.id !== current.snapshot.id || seed.revision !== current.snapshot.revision) return current
              return { ...current, driven: response.data.driven }
            })
          }
        } else if (tab === 'files') {
          const mountId = live?.mountId
          const kind = classifyFile(rel)
          if (!isTextKind(kind)) {
            // Bytes: an image, a recording, a PDF, or something the panel can
            // only offer to save. Nothing to decode and nothing to cache; the
            // URL carries the ticket so a rewrite lands instead of whatever a
            // browser cache (or the PDF viewer) kept for the old one.
            setMedia({
              path: rel,
              kind,
              url: api.fileRawUrl(target.id, rel, {
                project: target.project_key,
                ...(mountId === undefined ? {} : { mountId }),
                version: ticket,
              }),
            })
            setFile(undefined)
            setFiles([])
            setDirectory(rel)
          } else {
            // One endpoint answers both ways: a directory comes back as a
            // listing, and a file only answers the read (`raw`) form — asking
            // to list a file is a 404, which is how the panel tells the two
            // apart.
            const listed = await api.listFiles(target.id, rel, target.project_key, mountId)
            if (!current()) return
            if (listed.code === 200 && listed.data.items !== undefined) {
              setFiles(listed.data.items)
              setDirectory(rel)
              setFile(undefined)
              setMedia(undefined)
            } else if (listed.code === 404 || listed.code === 400) {
              let content: string
              try {
                content = await api.readFileText(target.id, rel, {
                  project: target.project_key,
                  ...(mountId === undefined ? {} : { mountId }),
                })
              } catch (cause) {
                if (!(cause instanceof FileNotTextError)) throw cause
                // The name promised text and the bytes disagreed (an
                // extensionless executable, a mislabeled blob): show it the way
                // every other binary is shown, with a way to keep it, instead
                // of decoding megabytes of replacement characters into the page.
                if (!current()) return
                setMedia({
                  path: rel,
                  kind: 'binary',
                  url: api.fileRawUrl(target.id, rel, {
                    project: target.project_key,
                    ...(mountId === undefined ? {} : { mountId }),
                    version: ticket,
                  }),
                })
                setFile(undefined)
                return
              }
              if (!current()) return
              const loaded = { path: rel, content }
              if (fileCache.current.size >= MAX_FILE_TAB_CACHE_ENTRIES) {
                const oldest = fileCache.current.keys().next().value
                if (oldest !== undefined) fileCache.current.delete(oldest)
              }
              fileCache.current.set(rel, loaded)
              setFile(loaded)
              setMedia(undefined)
            } else {
              throw new Error(listed.message || '读取文件失败')
            }
          }
        } else if (path === undefined) {
          const response = await api.artifacts(target.id, target.project_key)
          if (!current()) return
          if (response.code !== 200) throw new Error(response.message || '读取产物失败')
          setArtifacts(response.data.artifacts)
          setArtifact(undefined)
        } else {
          const response = await api.artifact(target.id, path, target.project_key)
          if (!current()) return
          if (response.code !== 200) throw new Error(response.message || '读取产物失败')
          setArtifact(response.data)
        }
      } catch (cause) {
        if (!current()) return
        const gone = cause instanceof FileReadError && (cause.status === 404 || cause.status === 400)
        // A background refresh never blanks the page the reader is on: the old
        // body stays until a new one lands. A file that is gone is the
        // exception — the cache must not keep answering for it.
        if (quiet && !gone) return
        if (quiet) {
          fileCache.current.delete(rel)
          setFile(undefined)
        }
        setError(cause instanceof Error ? cause.message : String(cause))
      } finally {
        if (current()) setLoading(false)
      }
    })()
  }, [summary, tab, path, ticket, identity, goalSeed])

  return {
    plan, todo, goal, artifacts, artifact, files, directory, file, media,
    loading, error, refresh,
  }
}
