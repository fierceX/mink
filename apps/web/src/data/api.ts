import { target } from './target.ts'
/**
 * REST client for mink-server. Endpoints and envelope mirror the Vue workbench's
 * `lib/api.ts`, so both frontends speak the same protocol.
 */

import type { Attachment, GoalSnapshot, HumanInput, InputReceipt } from './types.ts'
import type { TracePayload } from './trace.ts'

// The goal mirror has one authoritative definition (`data/types.ts`); the REST
// module re-exports it so every caller names the same shape.
export type { GoalSnapshot }

/** Uniform envelope every mink-server REST route answers with. */
export interface ApiResponse<T = unknown> {
  code: number
  message: string
  data: T
}

/** One session row as the workspace list reports it. */
export interface ProviderChoice {
  provider: string
  model: string | null
  available: boolean
  origin?: string | null
  error?: string | null
  /** Declared capabilities after the host limits and the credential check. */
  web?: { client: boolean; native_search: boolean; native_read_url: boolean }
  excluded_tools?: string[]
  /** Alias → model, as `GET /api/providers` reports it for an endpoint. */
  aliases?: Record<string, string>
}

export type PtcStrategy = 'atomic_only' | 'offload_run_code'

export interface ExecutionTargetSummary {
  mode: string
  peer_id: string
  peer_alias: string
  share_id: string
  share_label: string
  remote_path: string
  read_only: boolean
  allow_shell: boolean
  ptc_strategy: PtcStrategy
}

export interface ExecutionTargetInput {
  peerId: string
  shareId: string
  ptcStrategy?: PtcStrategy
}

export interface PeerExecWorkspaceItem {
  id: string
  label: string
  path: string
  read_only: boolean
  allow_shell: boolean
  virtual_cwd?: string | null
  project_key?: string | null
}

export interface PeerExecWorkspacesData {
  boot_id: string
  os: string
  arch: string
  workspaces: PeerExecWorkspaceItem[]
}

export interface SessionMountSummary {
  mount_id: string
  alias: string
  peer_id: string
  peer_alias: string
  share_id: string
  share_label: string
  remote_path: string
  os?: string
  arch?: string
  read_only: boolean
  allow_shell: boolean
}

export interface SessionSummary {
  project_key: string
  corrupt: boolean
  id: string
  alias: string | null
  title: string | null
  /** First human input, used as the row label when the session has no title. */
  first_prompt?: string | null
  /** Created without a title; the row reads as a new conversation. */
  untitled?: boolean
  cwd: string
  created_at: string
  updated_at: string
  modified_secs: number | null
  status: 'free' | 'active' | 'running'
  path: string
  phase?: string
  pending_input_count?: number
  /** usage.jsonl rollup; 0/absent when the session has no recorded usage. */
  tokens_in?: number
  tokens_out?: number
  cache_read_tokens?: number
  last_context_tokens?: number
  execution_target?: ExecutionTargetSummary
  mounts?: SessionMountSummary[]
}

/** Live session state as `GET /api/sessions/{id}` reports it. */
export interface SessionLiveState {
  id: string
  open: boolean
  running: boolean
  generation?: string
  current_turn?: string
  phase?: string
  execution_target?: ExecutionTargetSummary
  mounts?: SessionMountSummary[]
}

/** One entry of a directory listing. */
export interface FileItem {
  name: string
  dir: boolean
  /** Bytes for a file; absent for a directory or a broken link. */
  size?: number | null
}

/** Todo resource as `GET /api/sessions/{id}/todo` reports it. */
export interface TodoSnapshot {
  revision?: number
  items?: { id: string; status: string; content: string }[]
}

export function matchesReceipt(receipt: InputReceipt | undefined, id: string): boolean {
  return receipt?.input_id === id && receipt.input?.request_id === id
    && Number.isSafeInteger(receipt.revision) && receipt.revision > 0
    && typeof receipt.turn_id === 'string' && typeof receipt.guidance === 'boolean'
    && ['pending', 'applying', 'applied', 'unapplied', 'withdrawn'].includes(receipt.status)
}

async function request<T>(path: string, options: RequestInit = {}): Promise<ApiResponse<T>> {
  const resp = await target.send(path, {
    headers: { 'Content-Type': 'application/json' },
    ...options,
  })
  const body = (await resp.json().catch(() => ({}))) as ApiResponse<T>
  if (!Number.isInteger(body?.code) || (body.code !== 200 && (body.code < 400 || body.code > 599))) throw new Error('目标响应不完整，操作结果待确认')
  if (!resp.ok && resp.status !== body.code) throw new Error(`HTTP ${resp.status}`)
  return body
}

/** Session-scoped URL, carrying the project key when the caller knows it. */
export function sessionUrl(id: string, suffix = '', project?: string): string {
  const base = `/api/sessions/${encodeURIComponent(id)}${suffix}`
  return project === undefined ? base : `${base}?project=${encodeURIComponent(project)}`
}

/** The self-contained HTML report of one session's trace, as the server names it. */
export function traceHtmlUrl(id: string, project?: string): string {
  const base = target.path(sessionUrl(id, '/trace', project))
  return `${base}${base.includes('?') ? '&' : '?'}format=html`
}

/** How a file read names the file, whether it asks for bytes or a download. */
export interface FileRawOptions {
  project?: string
  /** Optional dynamic session mount id; when set, reads from `/mounts/{mountId}/files`. */
  mountId?: string
  /** Force `Content-Disposition: attachment` even for something renderable. */
  download?: boolean
  /** Cache-buster for the browser and the PDF viewer, which key on the URL. */
  version?: number
  signal?: AbortSignal
}

/** The `raw=true` URL of one workspace file (primary workspace or mounted root). */
export function fileRawUrl(id: string, path: string, opts: FileRawOptions = {}): string {
  const params = new URLSearchParams({ path, raw: 'true' })
  if (opts.project !== undefined) params.set('project', opts.project)
  if (opts.download === true) params.set('download', 'true')
  if (opts.version !== undefined) params.set('_v', String(opts.version))
  const suffix = opts.mountId !== undefined
    ? `/mounts/${encodeURIComponent(opts.mountId)}/files`
    : '/files'
  return target.path(`/api/sessions/${encodeURIComponent(id)}${suffix}?${params.toString()}`)
}

/** Text body of one workspace file, with the server's message on failure. */
export async function readFileText(id: string, path: string, opts: FileRawOptions = {}): Promise<string> {
  const resp = await fetch(
    fileRawUrl(id, path, opts),
    opts.signal === undefined ? {} : { signal: opts.signal },
  )
  if (!resp.ok) {
    const body = (await resp.json().catch(() => ({}))) as { message?: string }
    throw new FileReadError(body.message || `HTTP ${resp.status}`, resp.status)
  }
  // The extension only guesses: a file named `build` or `mink` is an executable
  // far more often than it is a document. Anything the server did not type as
  // text is bytes, and a page that decodes them shows a wall of mojibake.
  const contentType = resp.headers.get('content-type') ?? ''
  if (!contentType.startsWith('text/')) throw new FileNotTextError(contentType)
  const text = await resp.text()
  // A text type with NUL in it is still not text (a mislabeled blob); the same
  // answer applies rather than handing it to a renderer.
  if (text.includes('\u0000')) throw new FileNotTextError(contentType)
  return text
}

/**
 * A failed file read, with the status that explains it.
 *
 * The panel treats a gone file differently from a transient failure, which is
 * only decidable from the status the message alone does not carry.
 */
export class FileReadError extends Error {
  constructor(message: string, readonly status: number) {
    super(message)
    this.name = 'FileReadError'
  }
}

/**
 * The name said text; the response did not.
 *
 * The panel answers it by showing the file as bytes instead of decoding it, so
 * the caller can tell this apart from a read that failed.
 */
export class FileNotTextError extends Error {
  constructor(readonly contentType: string) {
    super(contentType === '' ? '不是文本文件' : `不是文本文件（${contentType}）`)
    this.name = 'FileNotTextError'
  }
}

/** Which `.minkrc` a settings request targets. */
export type ConfigScope = 'user' | 'workspace'

export interface WorkspaceConfigSummary {
  /** Absolute path of the `.minkrc` the server read for this scope. */
  path: string
  /** `user` = `$MINK_HOME/.minkrc`（桌面 `~/.minkrc`）；`workspace` = `<cwd>/.minkrc`. */
  scope: ConfigScope
  exists: boolean
  bytes: number
  /** Present when the on-disk file does not parse; the settings page surfaces it. */
  parse_error: string | null
  model: string | null
  base_url: string | null
  /** Masked (`sk-1****cdef`); the server never returns the plain key. */
  api_key: string | null
  /** Structured values the settings form edits; `null` when the file cannot parse. */
  fields: ConfigFields | null
  /**
   * `named` = the file declares `[providers.<name>]`, so the top-level
   * `[provider]` endpoint fields take no part in the catalog; `legacy` = one
   * implicit endpoint. The settings page switches its whole form on this.
   */
  mode: 'named' | 'legacy'
  /** `provider.default`, the endpoint new sessions start on. */
  provider_default: string | null
  /** Every named endpoint, masked; empty in legacy mode. */
  providers: EndpointSummary[]
}

/** One named endpoint as the settings summary reports it; never carries a key. */
export interface EndpointSummary {
  name: string
  model: string | null
  /** `null` when the file's URL cannot be used (credentials, query, fragment). */
  base_url: string | null
  has_api_key: boolean
  api_key_env: string | null
  auth: string | null
  /** `null` = not declared, so `vision_models` decides. */
  image_input: 'on' | 'off' | null
  openai_reasoning_effort: string | null
  web: { client: boolean; native_search: boolean; native_read_url: boolean }
  exclude_tools: string[]
  available: boolean
  error: string | null
}

/** The subset of `.minkrc` the visual form reads and writes. */
export interface ConfigFields {
  provider: {
    model: string | null
    base_url: string | null
    has_api_key: boolean
    /** `null` = 没写，读图能力由 `vision_models` 白名单决定。 */
    image_input: 'on' | 'off' | null
    openai_reasoning_effort: string | null
  }
}

/**
 * Partial update of the fields the form owns. Omitted keys stay untouched;
 * an empty string removes the key (provider/image_input/effort).
 */
export interface ConfigPatch {
  /** The legacy single-endpoint table; omitted by endpoint-only patches. */
  provider?: {
    api_key?: string
    base_url?: string
    model?: string
    image_input?: 'on' | 'off' | ''
    openai_reasoning_effort?: string
  }
  /** Named endpoints by name; `null` deletes the endpoint. User scope only. */
  providers?: Record<string, EndpointPatch | null>
  /** `provider.default`; an empty string clears it. User scope only. */
  provider_default?: string
}

/** Field-level update of one `[providers.<name>]` table. */
export interface EndpointPatch {
  api_key?: string
  api_key_env?: string
  auth?: string
  base_url?: string
  model?: string
  image_input?: 'on' | 'off' | ''
  openai_reasoning_effort?: string
  web?: { client?: boolean; native_search?: boolean; native_read_url?: boolean }
  exclude_tools?: string[]
}

function configUrl(scope: ConfigScope, cwd?: string): string {
  const parts = [`scope=${encodeURIComponent(scope)}`]
  // 用户级作用域由服务端算路径（$MINK_HOME），客户端不传 cwd。
  if (scope === 'workspace' && cwd !== undefined) {
    parts.push(`cwd=${encodeURIComponent(cwd)}`)
  }
  return `/api/config?${parts.join('&')}`
}

export const api = {
  /** The bundle this server serves, plus local desktop capabilities. */
  version: () => request<{ bundle: string; can_reveal_files?: boolean; platform?: string }>('/api/version'),
  /** Provider configuration summary (masked key only). */
  getConfig: (scope: ConfigScope, cwd?: string) =>
    request<WorkspaceConfigSummary>(configUrl(scope, cwd)),
  /**
   * The endpoint catalog: names, models, aliases and availability. It carries
   * no credential or address beyond the validated origin, so it is safe to read
   * before any session exists (the composing view lists models from it).
   */
  providers: () =>
    request<{ providers: ProviderChoice[]; default: string | null }>(target.peer ? '/api/model-options' : '/api/providers'),
  /**
   * Replace the `.minkrc` of one scope; the server validates before writing.
   * `scope=user` also reloads the running registry, so the next session picks
   * the new provider up without a restart.
   */
  putConfig: (text: string, scope: ConfigScope, cwd?: string) =>
    request<{ path: string; bytes: number; scope: ConfigScope; reloaded: boolean }>(
      configUrl(scope, cwd),
      {
        method: 'PUT',
        body: JSON.stringify({ text }),
      },
    ),
  /**
   * Field-level update: the server merges it into the existing `.minkrc`
   * (comments and untouched sections survive), validates, writes and — for the
   * user scope — reloads the running registry.
   */
  patchConfig: (patch: ConfigPatch, scope: ConfigScope, cwd?: string) =>
    request<{ path: string; bytes: number; scope: ConfigScope; reloaded: boolean }>(
      configUrl(scope, cwd),
      {
        method: 'PATCH',
        body: JSON.stringify(patch),
      },
    ),
  listSessions: () => request<SessionSummary[]>('/api/sessions'),
  /** Create a session in one working directory; the server names it when none is given. */
  createSession: (input: {
    cwd: string
    /** Stable client identity for the first-send creation; retries resolve it. */
    draftId?: string
    /** The first human input, which becomes the session's display title. */
    firstPrompt?: string
    name?: string
    /** Remote execution workspace target (Mode B). */
    executionTarget?: ExecutionTargetInput
  }) =>
    request<SessionSummary>('/api/sessions', {
      method: 'POST',
      body: JSON.stringify({
        cwd: input.cwd,
        ...(input.draftId === undefined ? {} : { draft_id: input.draftId }),
        ...(input.firstPrompt === undefined ? {} : { first_prompt: input.firstPrompt }),
        ...(input.name === undefined ? {} : { name: input.name }),
        ...(input.executionTarget === undefined
          ? {}
          : {
              execution_target: {
                peer_id: input.executionTarget.peerId,
                share_id: input.executionTarget.shareId,
                ...(input.executionTarget.ptcStrategy === undefined
                  ? {}
                  : { ptc_strategy: input.executionTarget.ptcStrategy }),
              },
            }),
      }),
    }),
  /** Fetch shared workspaces authorized for this host on a paired remote peer. */
  peerSharedWorkspaces: async (peerId: string): Promise<ApiResponse<PeerExecWorkspacesData>> => {
    const resp = await fetch(`/api/peers/${encodeURIComponent(peerId)}/exec/workspaces`, {
      method: 'GET',
      cache: 'no-store',
    })
    const body = (await resp.json().catch(() => ({}))) as ApiResponse<PeerExecWorkspacesData>
    if (!Number.isInteger(body?.code)) {
      throw new Error(`HTTP ${resp.status}`)
    }
    return body
  },
  /** Reveal a workspace file or directory in the local OS file manager (loopback desktop only). */
  revealFile: (id: string, path: string, project?: string) =>
    request<{ revealed: boolean; path: string; dir: boolean }>(
      sessionUrl(id, '/files/reveal', project),
      {
        method: 'POST',
        body: JSON.stringify({ path }),
      },
    ),
  /** Validate a working directory without creating a session or project. */
  workspace: (path: string, create = false) =>
    request<{ cwd: string; project_key: string; name: string }>(
      `/api/workspace?path=${encodeURIComponent(path)}`,
      { method: create ? 'POST' : 'GET' },
    ),
  getSession: (id: string, project?: string, signal?: AbortSignal) =>
    request<SessionLiveState>(sessionUrl(id, '', project), signal === undefined ? {} : { signal }),
  openSession: (id: string, project?: string) =>
    request<SessionLiveState>(sessionUrl(id, '/open', project), { method: 'POST' }),
  deleteSession: (id: string, project?: string) =>
    request<unknown>(sessionUrl(id, '', project), { method: 'DELETE' }),
  interrupt: (id: string, project?: string, generation?: string, turn?: string | null) =>
    request<unknown>(sessionUrl(id, '/interrupt', project), target.stop(generation,turn)),
  /** Read-only trace of the session tree: counters and spans, never tool IO. */
  trace: (id: string, project?: string) =>
    request<TracePayload>(sessionUrl(id, '/trace', project)),
  /** Pending inputs (guidance) for the session; `requestId` looks one up. */
  inputs: (id: string, project?: string, requestId?: string) =>
    request<InputReceipt[]>(
      `${sessionUrl(id, '/inputs', project)}${requestId === undefined ? '' : `${project === undefined ? '?' : '&'}request_id=${encodeURIComponent(requestId)}`}`,
    ),
  submitInput: async (id: string, input: HumanInput, project?: string) => {
    const response = await request<InputReceipt>(sessionUrl(id, '/inputs', project), {
      method: 'POST',
      body: JSON.stringify(input),
    })
    if (response.code === 200 && !matchesReceipt(response.data, input.request_id)) {
      throw new Error('提交回执不完整或身份不匹配，操作结果待确认')
    }
    return response
  },
  editInput: (id: string, receipt: InputReceipt, text: string, project?: string) =>
    request<InputReceipt>(sessionUrl(id, `/inputs/${encodeURIComponent(receipt.input_id)}`, project), {
      method: 'PATCH',
      body: JSON.stringify({ revision: receipt.revision, text }),
    }),
  withdrawInput: (id: string, receipt: InputReceipt, project?: string) =>
    request<InputReceipt>(sessionUrl(id, `/inputs/${encodeURIComponent(receipt.input_id)}`, project), {
      method: 'DELETE',
      body: JSON.stringify({ revision: receipt.revision }),
    }),
  resumeInput: (id: string, receipt: InputReceipt, project?: string) =>
    request<InputReceipt>(sessionUrl(id, `/inputs/${encodeURIComponent(receipt.input_id)}/resume`, project), {
      method: 'POST',
      body: JSON.stringify({ revision: receipt.revision }),
    }),
  /**
   * Upload one attachment: the server stores the raw bytes under the session's
   * attachment store and answers with the id the input references. Images still
   * reach the model only when a Read captures them.
   */
  upload: (id: string, file: File, project?: string) =>
    request<Attachment>(sessionUrl(id, '/attachments', project), {
      method: 'POST',
      headers: { 'Content-Type': file.type || 'application/octet-stream' },
      body: file,
    }),
  /**
   * Upload a plain file into the session's working directory.
   *
   * Unlike `upload`, the bytes land in `cwd` where the agent can reach them
   * with Read / Bash / Python; nothing is attached to the model input.
   */
  uploadFile: async (id: string, file: File, project?: string) => {
    const params = new URLSearchParams({ name: file.name })
    if (project !== undefined) params.set('project', project)
    try {
      const response = await request<{ path: string; bytes: number }>(
        `/api/sessions/${encodeURIComponent(id)}/files?${params.toString()}`,
        {
          method: 'POST',
          headers: { 'Content-Type': file.type || 'application/octet-stream' },
          body: file,
        },
      )
      if (response.code !== 200) throw new Error(response.message || '未收到上传回执')
      return response
    } catch (error) {
      throw new Error(`${file.name}：${error instanceof Error ? error.message : String(error)}`)
    }
  },
  sessionProvider: (id: string, project?: string) =>
    request<{ generation: string; provider: string | null; providers: ProviderChoice[] }>(
      sessionUrl(id, '/provider', project),
    ),
  setProvider: (id: string, provider: string, generation: string, project?: string, model?: string) =>
    request<{ provider: string; model: string; generation: string; warnings: string[] }>(sessionUrl(id, '/provider', project), {
      method: 'POST',
      body: JSON.stringify({
        provider,
        expected_generation: generation,
        ...(model === undefined ? {} : { model }),
      }),
    }),
  modelChoices: (id: string, project?: string) =>
    request<{
      model: string
      resolved: string
      generation?: string
      provider?: string
      providers?: ProviderChoice[]
      warnings?: string[]
      excluded_tools?: string[]
      capabilities?: { web_commands: string[]; web: { client: boolean; native_search: boolean; native_read_url: boolean } }
      choices: { alias: string; model: string }[]
    }>(sessionUrl(id, '/model', project)),
  /** Switch the session's active model; aliases resolve in the same layer the CLI uses. */
  setModel: (id: string, model: string, project?: string) =>
    request<{ model: string; label: string }>(sessionUrl(id, '/model', project), {
      method: 'POST',
      body: JSON.stringify({ model }),
    }),
  /** Manual context compaction, mirroring the terminal's `/compact`. */
  compact: (id: string, project?: string) =>
    request<{ compacted: boolean; outcome: unknown }>(sessionUrl(id, '/compact', project), { method: 'POST' }),
  /** Create a goal draft; execution starts only after the host confirms it. */
  createGoal: (
    id: string,
    body: {
      objective: string
      protocol_version: 2
      acceptance?: 'agent_reviewed' | 'verifier' | 'human'
      max_turns?: number
      max_minutes?: number
      acceptance_criteria?: string[]
      constraints?: string[]
    },
    project?: string,
  ) => request<{ goal: GoalSnapshot }>(sessionUrl(id, '/goal', project), {
    method: 'POST',
    body: JSON.stringify(body),
  }),
  /** Full conversation turns, newest page first unless `tail` is set. */
  conversation: (
    id: string,
    opts: { limit?: number; tail?: boolean; beforeSeq?: number; project?: string; signal?: AbortSignal } = {},
  ) => {
    const params = new URLSearchParams({ limit: String(opts.limit ?? 20), turns: 'true' })
    if (opts.project !== undefined) params.set('project', opts.project)
    if (opts.tail === true) params.set('tail', 'true')
    if (opts.beforeSeq !== undefined) params.set('before_seq', String(opts.beforeSeq))
    return request<unknown[]>(`/api/sessions/${encodeURIComponent(id)}/conversation?${params}`, {
      ...(opts.signal === undefined ? {} : { signal: opts.signal }),
    })
  },
  plan: (id: string, project?: string) =>
    request<{ plan: string | null; draft: string | null }>(sessionUrl(id, '/plan', project)),
  todo: (id: string, project?: string) =>
    request<{ todos: TodoSnapshot }>(sessionUrl(id, '/todo', project)),
  /** Current goal, preferring the live runtime over the persisted file. */
  goal: (id: string, project?: string, full = false) =>
    request<{ goal: GoalSnapshot | null; driven: boolean; verifier?: boolean }>(
      `${sessionUrl(id, '/goal', project)}${project === undefined ? '?' : '&'}full=${full ? 'true' : 'false'}`,
    ),
  /**
   * Confirm or refine a draft, or pause, resume, cancel, clear, re-budget,
   * approve or reconcile. Both
   * `goal_id` and `revision` are required: every mutation is a compare-and-set
   * on the exact goal the caller means.
   */
  goalAction: (
    id: string,
    action: 'pause' | 'resume' | 'cancel' | 'clear' | 'budget' | 'approve' | 'reconcile' | 'confirm' | 'refine',
    body: { goal_id: string; revision: number; evidence?: string; feedback?: string; max_turns?: number; max_minutes?: number; soft_token_limit?: number | null },
    project?: string,
  ) => request<{ goal: GoalSnapshot }>(sessionUrl(id, `/goal/${action}`, project), {
    method: 'POST',
    body: JSON.stringify(body),
  }),
  artifacts: (id: string, project?: string) =>
    request<{ artifacts: { id: string; tool?: string }[] }>(sessionUrl(id, '/artifacts', project)),
  artifact: (id: string, name: string, project?: string) =>
    request<{ name: string; content: string }>(
      sessionUrl(id, `/artifacts/${encodeURIComponent(name)}`, project),
    ),
  files: (id: string, path: string, raw = false, project?: string) =>
    request<{ items?: FileItem[]; content?: string; path?: string }>(
      `${sessionUrl(id, '/files', project)}${project === undefined ? '?' : '&'}path=${encodeURIComponent(path)}${raw ? '&raw=true' : ''}`,
    ),
  /** Directory listing for one session path (primary workspace or mounted root). */
  listFiles: (id: string, path: string, project?: string, mountId?: string) => {
    const suffix = mountId !== undefined
      ? `/mounts/${encodeURIComponent(mountId)}/files`
      : '/files'
    return request<{ items?: FileItem[]; path?: string; dir?: boolean; truncated?: boolean }>(
      `${sessionUrl(id, suffix, project)}${project === undefined ? '?' : '&'}path=${encodeURIComponent(path)}`,
    )
  },
  /** List dynamic workspace mounts attached to a session. */
  listSessionMounts: (id: string, project?: string) =>
    request<{ mounts: SessionMountSummary[] }>(sessionUrl(id, '/mounts', project)),
  /** Attach a paired remote peer's shared workspace to a session. */
  addSessionMount: (
    id: string,
    body: { peer_id: string; share_id: string; alias?: string },
    project?: string,
  ) =>
    request<{ mount: SessionMountSummary; mounts: SessionMountSummary[] }>(
      sessionUrl(id, '/mounts', project),
      {
        method: 'POST',
        body: JSON.stringify(body),
      },
    ),
  /** Detach a dynamic workspace mount from a session. */
  removeSessionMount: (id: string, mountId: string, project?: string) =>
    request<{ removed: boolean; mount_id: string; mounts: SessionMountSummary[] }>(
      sessionUrl(id, `/mounts/${encodeURIComponent(mountId)}`, project),
      { method: 'DELETE' },
    ),
  /** Upload a plain file into a writable mounted remote workspace. */
  uploadMountFile: async (id: string, mountId: string, file: File, project?: string) => {
    const params = new URLSearchParams({ name: file.name })
    if (project !== undefined) params.set('project', project)
    try {
      const response = await request<{ path: string; bytes: number }>(
        `/api/sessions/${encodeURIComponent(id)}/mounts/${encodeURIComponent(mountId)}/files?${params.toString()}`,
        {
          method: 'POST',
          headers: { 'Content-Type': file.type || 'application/octet-stream' },
          body: file,
        },
      )
      if (response.code !== 200) throw new Error(response.message || '未收到上传回执')
      return response
    } catch (error) {
      throw new Error(`${file.name}：${error instanceof Error ? error.message : String(error)}`)
    }
  },
  /**
   * URL of one workspace file's bytes.
   *
   * The response is `no-store`, but the browser's image cache and the PDF
   * viewer key their own stores on the URL, so `version` is appended as `_v`:
   * a file the agent just rewrote must not be answered from either.
   */
  fileRawUrl: (id: string, path: string, opts: FileRawOptions = {}) => fileRawUrl(id, path, opts),
  /**
   * Text body of one workspace file.
   *
   * `raw=true` answers bytes, not an envelope, so this reads `text()`; a
   * failure is the server's JSON error body with a real HTTP status.
   */
  readFileText: (id: string, path: string, opts: FileRawOptions = {}) => readFileText(id, path, opts),
}
