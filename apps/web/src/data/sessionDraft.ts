import { target } from './target.ts'
/**
 * Per-session draft: the text a reader has typed belongs to one session
 * identity, so switching sessions (or reloading the page) neither leaks it into
 * another session nor loses it. Storage is optional — a browser that refuses
 * localStorage still gets an in-memory draft for the mounted view.
 *
 * The key is read synchronously: a switch returns the destination draft in the
 * same render that changes the key, so a composer mounted for the destination
 * identity starts from its own text instead of an effect-delayed copy.
 */

import { useCallback, useState } from 'react'
import type { ExecutionTargetInput, SessionSummary } from './api.ts'
import { requestId } from './request-id.ts'
import type { HumanInput } from './types.ts'

/** Stable identity of one session across catalog refreshes. */
export function sessionIdentity(session: Pick<SessionSummary, 'project_key' | 'id'>): string {
  return `${session.project_key}:${session.id}`
}

/** Storage key for one session's draft, matching the legacy workbench's shape. */
export function sessionDraftKey(session: Pick<SessionSummary, 'project_key' | 'id'>): string {
  return target.key(`mink.draft:${sessionIdentity(session)}`)
}

/** Read a stored draft, tolerating a browser without storage. */
function readDraft(key: string): string {
  try {
    return localStorage.getItem(key) ?? ''
  } catch {
    return ''
  }
}

/**
 * Hold one session's draft. The text is derived from the key during render: a
 * new key is a new draft, immediately, so no intermediate render can hand the
 * previous session's text to the next session's composer.
 * @param key - the session's draft key.
 * @param initial - draft to fall back to when nothing is stored.
 * @returns the draft and the only writer for it.
 */
export function useSessionDraft(key: string | undefined, initial = ''): {
  text: string
  write: (text: string) => void
} {
  const read = (): string => (key === undefined ? initial : readDraft(key) || initial)
  const [draft, setDraft] = useState(() => ({ key, text: read() }))
  // Adjusting state during render is React's own pattern for a derived value:
  // the adjustment re-renders before children mount, so the composer for the
  // destination identity never sees the previous draft.
  let current = draft
  if (draft.key !== key) {
    current = { key, text: read() }
    setDraft(current)
  }

  const write = useCallback((next: string) => {
    // The writer always belongs to the key of the render that produced it; the
    // value is the whole draft, so the key and the text stay in step.
    setDraft({ key, text: next })
    if (key === undefined) return
    try {
      localStorage.setItem(key, next)
    } catch {
      // Storage is optional; the in-memory draft still works.
    }
  }, [key])

  return { text: current.text, write }
}

/** Storage key for one project's unsaved new conversation. */
export function composeDraftKey(cwd: string): string {
  return target.key(`mink.compose:${cwd}`)
}

/** What the reader chose for a conversation that does not exist yet. */
export interface ComposeSelection {
  /** Endpoint name; absent means the server's own default. */
  provider?: string
  /** Model alias or id; absent means the endpoint's own model. */
  model?: string
}

/** The unsaved conversation's stable id, text and first-submit request id. */
export interface ComposeDraft extends ComposeSelection {
  draftId: string
  text: string
  requestId: string
  /** Optional remote peer execution target persisted alongside composing drafts. */
  executionTarget?: ExecutionTargetInput
}

/** Generate a draft id that survives retries and page reloads. */
export function newComposeDraftId(): string {
  const cryptoApi = globalThis.crypto
  if (typeof cryptoApi?.randomUUID === 'function') return `draft-${cryptoApi.randomUUID()}`
  return `draft-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
}

/** Read one project's composing draft; a missing record gets a fresh id. */
export function readComposeDraft(cwd: string): ComposeDraft {
  try {
    const raw = localStorage.getItem(composeDraftKey(cwd))
    if (raw !== null) {
      const parsed: unknown = JSON.parse(raw)
      if (typeof parsed === 'object' && parsed !== null) {
        const draftId = (parsed as { draftId?: unknown }).draftId
        const text = (parsed as { text?: unknown }).text
        const request = (parsed as { requestId?: unknown }).requestId
        const provider = (parsed as { provider?: unknown }).provider
        const model = (parsed as { model?: unknown }).model
        const rawTarget = (parsed as { executionTarget?: unknown }).executionTarget
        const executionTarget = parseExecutionTargetInput(rawTarget)
        if (typeof draftId === 'string' && draftId !== '' && typeof text === 'string') {
          return {
            draftId,
            text,
            requestId: typeof request === 'string' && request !== '' ? request : requestId(),
            ...(typeof provider === 'string' && provider !== '' ? { provider } : {}),
            ...(typeof model === 'string' && model !== '' ? { model } : {}),
            ...(executionTarget !== undefined ? { executionTarget } : {}),
          }
        }
      }
    }
  } catch {
    // Storage is optional; a fresh in-memory id still works.
  }
  return { draftId: newComposeDraftId(), text: '', requestId: requestId() }
}

/** Persist a composing draft; the text and id always travel together. */
export function writeComposeDraft(cwd: string, draft: ComposeDraft): void {
  try {
    localStorage.setItem(composeDraftKey(cwd), JSON.stringify(draft))
  } catch {
    // Storage is optional.
  }
}

/**
 * Settle a composing draft once its first send has been answered.
 *
 * The conversation exists from that moment on, so the record's `draftId` and
 * `requestId` are spent: a later submit that reuses them resolves the same
 * session and then asks admission to admit *different* words under the same id,
 * which the inbox refuses as a conflict. Anything typed after the send started
 * is kept, but under a fresh pair; nothing else survives.
 */
export function settleComposeDraft(cwd: string, submitted: ComposeDraft): void {
  try {
    const key = composeDraftKey(cwd)
    const current = readComposeDraft(cwd)
    if (current.draftId !== submitted.draftId || current.requestId !== submitted.requestId) return
    // The composer empties the box before submitting, so the settled record is
    // normally blank; text identical to the payload was consumed by it.
    if (current.text.trim() === '' || current.text === submitted.text) {
      localStorage.removeItem(key)
      return
    }
    writeComposeDraft(cwd, {
      draftId: newComposeDraftId(),
      text: current.text,
      requestId: requestId(),
      ...(current.executionTarget !== undefined ? { executionTarget: current.executionTarget } : {}),
    })
  } catch {
    // Storage is optional.
  }
}

function parseExecutionTargetInput(raw: unknown): ExecutionTargetInput | undefined {
  if (typeof raw !== 'object' || raw === null) return undefined
  const obj = raw as { peerId?: unknown; shareId?: unknown; ptcStrategy?: unknown }
  if (typeof obj.peerId !== 'string' || obj.peerId === '' || typeof obj.shareId !== 'string' || obj.shareId === '') {
    return undefined
  }
  const ptcStrategy = obj.ptcStrategy === 'atomic_only' || obj.ptcStrategy === 'offload_run_code'
    ? obj.ptcStrategy
    : undefined
  return {
    peerId: obj.peerId,
    shareId: obj.shareId,
    ...(ptcStrategy !== undefined ? { ptcStrategy } : {}),
  }
}

/** Persist a draft directly for a session that has just been created. */
export function writeSessionDraft(session: Pick<SessionSummary, 'project_key' | 'id'>, text: string): void {
  try {
    localStorage.setItem(sessionDraftKey(session), text)
  } catch {
    // Storage is optional.
  }
}

/**
 * Restore a first-send draft only when the session has no newer draft.
 *
 * A delayed first-send failure must not replace text the reader typed after
 * the session was created. Any existing key (including an explicitly emptied
 * draft) is newer than the failed request.
 */
export function writeSessionDraftIfAbsent(
  session: Pick<SessionSummary, 'project_key' | 'id'>,
  text: string,
): boolean {
  try {
    const key = sessionDraftKey(session)
    if (localStorage.getItem(key) !== null) return false
    localStorage.setItem(key, text)
    return true
  } catch {
    return false
  }
}

/** Storage key for one session's drafted attachment ids. */
export function sessionAttachmentsKey(session: Pick<SessionSummary, 'project_key' | 'id'>): string {
  return target.key(`mink.attachments:${session.project_key}:${session.id}`)
}

/** One stored draft attachment: `key` is the draft entry identity (stable across
 * reloads); `id` is the server's content-addressed attachment id used only for
 * request references and resource reads. */
export interface StoredAttachment {
  key?: string
  id: string
  name: string
}

/** Read the stored attachment list for a session. */
export function readAttachments(key: string): StoredAttachment[] {
  try {
    const raw = localStorage.getItem(key)
    if (raw === null) return []
    const parsed: unknown = JSON.parse(raw)
    if (!Array.isArray(parsed)) return []
    return parsed.flatMap(entry => {
      if (typeof entry !== 'object' || entry === null) return []
      const id = (entry as { id?: unknown }).id
      const name = (entry as { name?: unknown }).name
      const entryKey = (entry as { key?: unknown }).key
      if (typeof id !== 'string' || typeof name !== 'string') return []
      return [{
        ...(typeof entryKey === 'string' && entryKey !== '' ? { key: entryKey } : {}),
        id,
        name,
      }]
    })
  } catch {
    return []
  }
}

/** Persist the drafted attachment list; storage is optional. */
export function writeAttachments(key: string, entries: readonly StoredAttachment[]): void {
  try {
    localStorage.setItem(key, JSON.stringify(entries))
  } catch {
    // Storage is optional.
  }
}

export interface AttachmentsMergedDetail {
  key: string
  entries: StoredAttachment[]
}

/**
 * Append uploaded entries without replacing drafts added concurrently.
 * Entries are identified by their draft key; a repeat upload is a no-op.
 * Mounted rails receive the same additions so their in-memory list cannot
 * later write an older state back over them.
 */
export function mergeAttachments(key: string, entries: readonly StoredAttachment[]): void {
  if (entries.length === 0) return
  const current = readAttachments(key)
  const existing = new Set(current.flatMap(entry => (entry.key === undefined ? [] : [entry.key])))
  const additions = entries.filter(entry => entry.key === undefined || !existing.has(entry.key))
  if (additions.length === 0) return
  writeAttachments(key, [...current, ...additions])
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent<AttachmentsMergedDetail>('mink:attachments-merged', {
      detail: { key, entries: additions },
    }))
  }
}

/**
 * Remove draft entries accepted by the server and notify mounted session rails.
 *
 * The snapshot is the submission's frozen draft-entry set. A receipt may only
 * remove entries it can name: an unknown (legacy) snapshot removes nothing, and
 * a known but empty one removes nothing either. Storage and the mounted rail
 * share [`consumableAttachmentKeys`] so there is one consumption rule.
 */
export function forgetAcceptedAttachments(
  key: string,
  snapshot: AttachmentSnapshot | undefined,
): void {
  const consumed = consumableAttachmentKeys(snapshot)
  if (consumed.size === 0) return
  const current = readAttachments(key)
  const remaining = current.filter(attachment =>
    attachment.key === undefined || !consumed.has(attachment.key))
  if (remaining.length !== current.length) writeAttachments(key, remaining)
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent('mink:attachments-consumed', {
      detail: { key, snapshot },
    }))
  }
}

/** Storage key for one session's in-flight (uncertain) submission. */
export function sessionPendingKey(session: Pick<SessionSummary, 'project_key' | 'id'>): string {
  return target.key(`mink.pending:${session.project_key}:${session.id}`)
}

/**
 * What a submission is allowed to consume from the draft.
 *
 * `undefined` means the record predates entry identities and was never
 * migrated; `{known:false}` is an explicit migration result that could not
 * prove the set (also consumes nothing); `{known:true,keys:[]}` is a known
 * empty submission. The three states stay distinct — an empty key list is not
 * a licence to guess by content id.
 */
export type AttachmentSnapshot =
  | { known: true; keys: string[] }
  | { known: false }

/** Draft entry keys a receipt may remove; anything unknown removes nothing. */
export function consumableAttachmentKeys(
  snapshot: AttachmentSnapshot | undefined,
): Set<string> {
  return snapshot?.known === true ? new Set(snapshot.keys) : new Set()
}

/**
 * A local submission record: the wire input plus the draft entries it consumes.
 * `attachment_snapshot` never goes over the wire; it lets a receipt consume
 * exactly the rail entries that were submitted, including a later copy of the
 * same content-addressed image.
 */
export interface PendingSubmission extends HumanInput {
  attachment_snapshot?: AttachmentSnapshot
}

function parseSnapshot(value: unknown): AttachmentSnapshot | undefined {
  if (typeof value !== 'object' || value === null) return undefined
  const known = (value as { known?: unknown }).known
  if (known === false) return { known: false }
  if (known !== true) return undefined
  const keys = (value as { keys?: unknown }).keys
  if (!Array.isArray(keys) || !keys.every(key => typeof key === 'string')) return undefined
  return { known: true, keys: [...keys] }
}

/**
 * Read the submission this session left unresolved, if any: the request id
 * binds the words to one input, so a retry after a switch or a reload is the
 * same submission to the server's admission boundary instead of a second one.
 */
export function readPendingSubmission(key: string): PendingSubmission | undefined {
  try {
    const raw = localStorage.getItem(key)
    if (raw === null) return undefined
    const parsed: unknown = JSON.parse(raw)
    if (typeof parsed !== 'object' || parsed === null) return undefined
    const entry = parsed as Partial<PendingSubmission> & { attachment_keys?: unknown }
    if (typeof entry.request_id !== 'string' || entry.request_id === '') return undefined
    if (typeof entry.text !== 'string') return undefined
    if (entry.target_turn_id !== null && typeof entry.target_turn_id !== 'string') return undefined
    if (!Array.isArray(entry.attachment_ids)) return undefined
    if (!entry.attachment_ids.every(id => typeof id === 'string')) return undefined
    // Older records carried a bare key list; normalise it to a known snapshot.
    const legacyKeys = entry.attachment_keys
    if (legacyKeys !== undefined) {
      if (!Array.isArray(legacyKeys)) return undefined
      if (!legacyKeys.every(key => typeof key === 'string')) return undefined
    }
    const snapshot = parseSnapshot(entry.attachment_snapshot)
      ?? (legacyKeys === undefined ? undefined : { known: true as const, keys: [...legacyKeys] })
    return {
      request_id: entry.request_id,
      text: entry.text,
      target_turn_id: entry.target_turn_id,
      attachment_ids: [...entry.attachment_ids],
      ...(snapshot === undefined ? {} : { attachment_snapshot: snapshot }),
    }
  } catch {
    return undefined
  }
}

/** Persist one unresolved submission; `undefined` removes the record. */
export function writePendingSubmission(key: string, input: PendingSubmission | undefined): void {
  try {
    if (input === undefined) localStorage.removeItem(key)
    else localStorage.setItem(key, JSON.stringify(input))
  } catch {
    // Storage is optional.
  }
}
