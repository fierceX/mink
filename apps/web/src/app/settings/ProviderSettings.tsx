/**
 * Provider settings: the endpoint list and editor over the `.minkrc` the
 * server reads, plus an escape hatch that replaces the whole file.
 *
 * Two scopes, both resolved server-side (the client never sends a path):
 *
 * - **用户级**（`$MINK_HOME/.minkrc`，桌面 `~/.minkrc`）：所有工作区的默认值。
 *   保存后服务端热重载，新会话立即生效。
 * - **当前工作区**（`<cwd>/.minkrc`）：只覆盖这一个工作区。
 *
 * The file decides which form is shown. A legacy file (no `[providers.<name>]`)
 * keeps the five-field single-endpoint form. A named file gets the endpoint
 * list and editor instead: there the top-level `[provider]` endpoint fields
 * take no part in the catalog, so editing them would be a silent no-op.
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import {
  api,
  type ConfigPatch,
  type ConfigScope,
  type EndpointPatch,
  type EndpointSummary,
  type WorkspaceConfigSummary,
} from '../../data/api.ts'
import { Button } from '../../ui/primitives/Button.tsx'
import { Checkbox } from '../../ui/primitives/Checkbox.tsx'
import { SegmentedControl } from '../../ui/primitives/SegmentedControl.tsx'
import css from './ProviderSettings.module.css'

type Notice = { kind: 'ok' | 'error'; body: string }

const SCOPES: { value: ConfigScope; label: string; hint: string }[] = [
  {
    value: 'user',
    label: '用户级（所有工作区）',
    hint: '保存后立即生效，新会话直接用新配置；单个工作区还可以再覆盖。',
  },
  {
    value: 'workspace',
    label: '当前工作区',
    hint: '只覆盖这个工作区，优先于用户级；重新打开会话后生效。',
  },
]

/** 思考等级：mink 把 `openai_reasoning_effort` 原样透传给 provider，`off` 表示不发送。 */
const EFFORTS: { value: string; label: string }[] = [
  { value: 'max', label: '最大（max）' },
  { value: 'high', label: '高（high）' },
  { value: 'medium', label: '中（medium）' },
  { value: 'low', label: '低（low）' },
  { value: 'off', label: '关闭（不发送）' },
  { value: '', label: '不设置（跟随运行时默认）' },
]

/**
 * 读图的三档：`''` 表示不写 `provider.image_input`（后端按 `vision_models`
 * 白名单判断），`on` / `off` 是显式开关。两档会把"跟随默认"显示成"开"，
 * 与实际行为不符。
 */
const IMAGE_INPUT_OPTIONS = [
  { value: 'auto', label: '自动' },
  { value: 'on', label: '开' },
  { value: 'off', label: '关' },
] as const

type ImageInput = (typeof IMAGE_INPUT_OPTIONS)[number]['value']

type Form = {
  model: string
  baseUrl: string
  imageInput: 'on' | 'off' | ''
  effort: string
}

const EMPTY_FORM: Form = { model: '', baseUrl: '', imageInput: '', effort: '' }

function formFrom(summary: WorkspaceConfigSummary | null): Form {
  const provider = summary?.fields?.provider
  if (provider === undefined || provider === null) {
    return EMPTY_FORM
  }
  return {
    model: provider.model ?? '',
    baseUrl: provider.base_url ?? '',
    imageInput: provider.image_input ?? '',
    effort: provider.openai_reasoning_effort ?? '',
  }
}

/** How one named endpoint authenticates; the three are mutually exclusive. */
type CredentialMode = 'api_key' | 'api_key_env' | 'none'

const CREDENTIAL_OPTIONS = [
  { value: 'api_key', label: 'API Key' },
  { value: 'api_key_env', label: '环境变量' },
  { value: 'none', label: '无认证' },
] as const

/** One named endpoint in the editor. */
type EndpointForm = {
  name: string
  /** A new endpoint may still be renamed; an existing one keeps its name. */
  creating: boolean
  baseUrl: string
  model: string
  credential: CredentialMode
  /** Write-only: the server never sends a key back. */
  apiKey: string
  apiKeyEnv: string
  imageInput: 'on' | 'off' | ''
  effort: string
  webClient: boolean
  webNativeSearch: boolean
  webNativeReadUrl: boolean
  excludeTools: string
  /** The URL as read; changing it with an inline key demands a new key. */
  originalBaseUrl: string | null
  hasApiKey: boolean
}

const NEW_ENDPOINT: EndpointForm = {
  name: '',
  creating: true,
  baseUrl: '',
  model: '',
  credential: 'api_key',
  apiKey: '',
  apiKeyEnv: '',
  imageInput: '',
  effort: '',
  webClient: false,
  webNativeSearch: false,
  webNativeReadUrl: false,
  excludeTools: '',
  originalBaseUrl: null,
  hasApiKey: false,
}

function endpointFrom(entry: EndpointSummary): EndpointForm {
  const credential: CredentialMode = entry.auth === 'none'
    ? 'none'
    : entry.api_key_env !== null && entry.api_key_env !== ''
      ? 'api_key_env'
      : 'api_key'
  return {
    name: entry.name,
    creating: false,
    baseUrl: entry.base_url ?? '',
    model: entry.model ?? '',
    credential,
    apiKey: '',
    apiKeyEnv: entry.api_key_env ?? '',
    imageInput: entry.image_input ?? '',
    effort: entry.openai_reasoning_effort ?? '',
    webClient: entry.web.client,
    webNativeSearch: entry.web.native_search,
    webNativeReadUrl: entry.web.native_read_url,
    excludeTools: entry.exclude_tools.join(', '),
    originalBaseUrl: entry.base_url,
    hasApiKey: entry.has_api_key,
  }
}

/** Comma or whitespace separated tool names; blanks are dropped. */
function parseTools(raw: string): string[] {
  return raw.split(/[\s,]+/).map(part => part.trim()).filter(part => part !== '')
}

/** The patch one endpoint form asks for, or why it cannot be sent. */
function endpointPatch(form: EndpointForm): { patch: EndpointPatch } | { error: string } {
  const name = form.name.trim()
  if (name === '') {
    return { error: '请填写端点名称' }
  }
  if (!/^[A-Za-z0-9_.-]{1,64}$/.test(name) || name === 'list' || name === 'reload') {
    return { error: '端点名称不合法：只允许字母、数字、_ - .，最长 64 个字符，且不能是 list 或 reload' }
  }
  const baseUrl = form.baseUrl.trim()
  if (baseUrl === '') {
    return { error: '请填写接口地址' }
  }
  const model = form.model.trim()
  if (model === '') {
    return { error: '请填写模型' }
  }
  const patch: EndpointPatch = {
    base_url: baseUrl,
    model,
    image_input: form.imageInput,
    openai_reasoning_effort: form.effort,
    web: {
      client: form.webClient,
      native_search: form.webNativeSearch,
      native_read_url: form.webNativeReadUrl,
    },
    exclude_tools: parseTools(form.excludeTools),
  }
  if (form.credential === 'api_key') {
    patch.api_key_env = ''
    patch.auth = ''
    const key = form.apiKey.trim()
    if (key !== '') {
      patch.api_key = key
      return { patch }
    }
    if (form.creating || !form.hasApiKey) {
      return { error: '请填写 API Key（或改用环境变量 / 无认证）' }
    }
    // 换地址还沿用旧密钥，等于把凭据发到新地址：必须重新输入。
    if (form.originalBaseUrl === null || baseUrl !== form.originalBaseUrl) {
      return { error: '修改接口地址时必须重新输入 API Key，避免把旧密钥发到新地址' }
    }
    return { patch }
  }
  if (form.credential === 'api_key_env') {
    const env = form.apiKeyEnv.trim()
    if (env === '') {
      return { error: '请填写环境变量名' }
    }
    patch.api_key_env = env
    patch.api_key = ''
    patch.auth = ''
    return { patch }
  }
  patch.auth = 'none'
  patch.api_key = ''
  patch.api_key_env = ''
  return { patch }
}

export function ProviderSettings({ cwd, onSaved }: {
  cwd?: string | undefined
  /** The configuration changed on disk; the owner re-reads what depends on it. */
  onSaved?: (() => void) | undefined
}) {
  const [scope, setScope] = useState<ConfigScope>('user')
  const [summary, setSummary] = useState<WorkspaceConfigSummary | null>(null)
  const [form, setForm] = useState<Form>(EMPTY_FORM)
  const [apiKey, setApiKey] = useState('')
  const [clearKey, setClearKey] = useState(false)
  const [notice, setNotice] = useState<Notice | null>(null)
  const [busy, setBusy] = useState(false)
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [rawText, setRawText] = useState('')
  const [editor, setEditor] = useState<EndpointForm | undefined>(undefined)
  const [confirmDelete, setConfirmDelete] = useState<string | undefined>(undefined)
  const fileInput = useRef<HTMLInputElement | null>(null)
  const requestRev = useRef(0)
  const scopeRev = useRef(0)

  const refresh = useCallback(async () => {
    const rev = ++requestRev.current
    try {
      const result = await api.getConfig(scope, cwd)
      if (rev !== requestRev.current) return
      if (result.code !== 200) throw new Error(result.message)
      setSummary(result.data)
      setForm(formFrom(result.data))
      setApiKey('')
      setClearKey(false)
    } catch (error) {
      if (rev !== requestRev.current) return
      setNotice({ kind: 'error', body: `读取配置失败：${String(error)}` })
    }
  }, [scope, cwd])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const applyResult = useCallback(
    (path: string | undefined, reloaded: boolean | undefined) => {
      const where = path ?? '.minkrc'
      setNotice({
        kind: 'ok',
        body: reloaded === true ? `已写入 ${where}，新会话立即生效` : `已写入 ${where}`,
      })
    },
    [],
  )

  /** One field-level write, shared by the legacy form and the endpoint actions. */
  const runPatch = useCallback(async (patch: ConfigPatch): Promise<boolean> => {
    const rev = scopeRev.current
    setBusy(true)
    setNotice(null)
    try {
      const result = await api.patchConfig(patch, scope, cwd)
      if (rev !== scopeRev.current) return false
      if (result.code >= 400) {
        setNotice({ kind: 'error', body: result.message || '保存失败' })
        return false
      }
      applyResult(result.data?.path, result.data?.reloaded)
      await refresh()
      onSaved?.()
      return true
    } catch (error) {
      if (rev !== scopeRev.current) return false
      setNotice({ kind: 'error', body: `保存失败：${String(error)}` })
      return false
    } finally {
      if (rev === scopeRev.current) {
        setBusy(false)
      }
    }
  }, [applyResult, cwd, onSaved, refresh, scope])

  const saveForm = useCallback(async () => {
    const provider: NonNullable<ConfigPatch['provider']> = {
      model: form.model,
      base_url: form.baseUrl,
      image_input: form.imageInput,
      openai_reasoning_effort: form.effort,
    }
    if (clearKey) {
      provider.api_key = ''
    } else if (apiKey.trim() !== '') {
      provider.api_key = apiKey.trim()
    }
    await runPatch({ provider })
  }, [apiKey, clearKey, form, runPatch])

  const saveRaw = useCallback(async () => {
    if (rawText.trim() === '') {
      setNotice({ kind: 'error', body: '先粘贴或导入 .minkrc 内容' })
      return
    }
    const rev = scopeRev.current
    setBusy(true)
    setNotice(null)
    try {
      const result = await api.putConfig(rawText, scope, cwd)
      if (rev !== scopeRev.current) return
      if (result.code >= 400) {
        setNotice({ kind: 'error', body: result.message || '保存失败' })
        return
      }
      applyResult(result.data?.path, result.data?.reloaded)
      setRawText('')
      await refresh()
      onSaved?.()
    } catch (error) {
      if (rev !== scopeRev.current) return
      setNotice({ kind: 'error', body: `保存失败：${String(error)}` })
    } finally {
      if (rev === scopeRev.current) {
        setBusy(false)
      }
    }
  }, [applyResult, cwd, onSaved, rawText, refresh, scope])

  const pickFile = useCallback(async (file: File | undefined) => {
    if (file === undefined) {
      return
    }
    try {
      setRawText(await file.text())
      setAdvancedOpen(true)
      setNotice(null)
    } catch (error) {
      setNotice({ kind: 'error', body: `读取文件失败：${String(error)}` })
    }
  }, [])

  const saveEndpoint = useCallback(async () => {
    if (editor === undefined) return
    const built = endpointPatch(editor)
    if ('error' in built) {
      setNotice({ kind: 'error', body: built.error })
      return
    }
    const name = editor.name.trim()
    const patch: ConfigPatch = { providers: { [name]: built.patch } }
    // 命名模式下没有 provider.default 就选不出端点：第一个端点必须成为默认。
    if (editor.creating && (summary?.provider_default ?? null) === null) {
      patch.provider_default = name
    }
    if (await runPatch(patch)) {
      setEditor(undefined)
    }
  }, [editor, runPatch, summary])

  const setDefaultEndpoint = useCallback(async (name: string) => {
    await runPatch({ provider_default: name })
  }, [runPatch])

  const deleteEndpoint = useCallback(async (name: string) => {
    const patch: ConfigPatch = { providers: { [name]: null } }
    // 删掉默认端点必须同时清掉 provider.default，否则配置再也选不出端点。
    if (summary?.provider_default === name) {
      patch.provider_default = ''
    }
    if (await runPatch(patch)) {
      setConfirmDelete(undefined)
      setEditor(current => (current?.name === name ? undefined : current))
    }
  }, [runPatch, summary])

  const active = SCOPES.find((entry) => entry.value === scope) ?? SCOPES[0]
  const knownEffort = EFFORTS.some((entry) => entry.value === form.effort)
  /** 文件里的三态：'' = 跟随 vision_models 白名单。 */
  const imageChoice: ImageInput =
    form.imageInput === '' ? 'auto' : (form.imageInput as ImageInput)
  /** 命名模式：顶层 `[provider]` 的端点字段不参与目录。旧服务端没这个字段，按 legacy 处理。 */
  const named = summary?.mode === 'named'
  const endpoints = summary?.providers ?? []
  const endpointsLocked = scope === 'workspace'
  const editorEffortKnown = editor === undefined
    || EFFORTS.some((entry) => entry.value === editor.effort)

  return (
    <section className={css.group} aria-label="模型服务">
      <div className={css.title}>模型服务</div>
      <p className={css.desc}>{active.hint}</p>

      <label className={css.fieldLabel} htmlFor="mink-provider-scope">
        配置作用域
      </label>
      <select
        id="mink-provider-scope"
        className={css.scope}
        value={scope}
        disabled={busy}
        onChange={(event) => {
          scopeRev.current += 1
          setScope(event.target.value as ConfigScope)
          setRawText('')
          setNotice(null)
          setBusy(false)
          setEditor(undefined)
          setConfirmDelete(undefined)
        }}
      >
        {SCOPES.map((entry) => (
          <option key={entry.value} value={entry.value}>
            {entry.label}
          </option>
        ))}
      </select>

      {summary?.parse_error != null && (
        <div className={css.error}>
          当前文件无法解析：{summary.parse_error}。请用下方「高级」编辑器修好后保存。
        </div>
      )}

      {editor !== undefined ? (
        <div className={css.editorPanel}>
          <div className={css.editorTitle}>
            {editor.creating ? '添加端点' : `编辑端点 ${editor.name}`}
          </div>
          {editor.creating && (
            <>
              <label className={css.fieldLabel} htmlFor="mink-endpoint-name">
                端点名称
              </label>
              <input
                id="mink-endpoint-name"
                className={css.input}
                value={editor.name}
                placeholder="例如 hosted 或 local"
                onChange={(event) => { setEditor({ ...editor, name: event.target.value }) }}
              />
            </>
          )}

          <label className={css.fieldLabel} htmlFor="mink-endpoint-base-url">
            接口地址
          </label>
          <input
            id="mink-endpoint-base-url"
            className={css.input}
            value={editor.baseUrl}
            placeholder="https://api.deepseek.com/v1"
            onChange={(event) => { setEditor({ ...editor, baseUrl: event.target.value }) }}
          />

          <label className={css.fieldLabel} htmlFor="mink-endpoint-model">
            模型
          </label>
          <input
            id="mink-endpoint-model"
            className={css.input}
            value={editor.model}
            placeholder="例如 flash 或 deepseek-v4-flash"
            onChange={(event) => { setEditor({ ...editor, model: event.target.value }) }}
          />

          <span className={css.fieldLabel}>认证方式</span>
          <SegmentedControl
            id="mink-endpoint-credential"
            label="认证方式"
            options={CREDENTIAL_OPTIONS}
            value={editor.credential}
            onChange={(next) => { setEditor({ ...editor, credential: next }) }}
          />
          {editor.credential === 'api_key' && (
            <>
              <label className={css.fieldLabel} htmlFor="mink-endpoint-key">
                API Key
              </label>
              <input
                id="mink-endpoint-key"
                className={css.input}
                type="password"
                value={editor.apiKey}
                placeholder={editor.hasApiKey ? '已配置，留空表示不修改' : '未配置'}
                onChange={(event) => { setEditor({ ...editor, apiKey: event.target.value }) }}
              />
              {editor.hasApiKey
                && (editor.originalBaseUrl === null
                  || editor.baseUrl.trim() !== editor.originalBaseUrl) && (
                  <span className={css.warn}>
                    接口地址已改动：保存时必须重新输入 API Key，避免把旧密钥发到新地址。
                  </span>
                )}
            </>
          )}
          {editor.credential === 'api_key_env' && (
            <>
              <label className={css.fieldLabel} htmlFor="mink-endpoint-key-env">
                密钥环境变量
              </label>
              <input
                id="mink-endpoint-key-env"
                className={css.input}
                value={editor.apiKeyEnv}
                placeholder="例如 DEEPSEEK_API_KEY"
                onChange={(event) => { setEditor({ ...editor, apiKeyEnv: event.target.value }) }}
              />
              <span className={css.hint}>
                密钥由服务器环境变量提供，不写进文件；改地址后同一密钥会发到新地址。
              </span>
            </>
          )}
          {editor.credential === 'none' && (
            <span className={css.hint}>不发送 Authorization 头（本地推理端点常用）。</span>
          )}

          <span className={css.fieldLabel}>支持读图</span>
          <SegmentedControl
            id="mink-endpoint-image"
            label="支持读图"
            options={IMAGE_INPUT_OPTIONS}
            value={editor.imageInput === '' ? 'auto' : editor.imageInput}
            onChange={(next) => {
              setEditor({ ...editor, imageInput: next === 'auto' ? '' : next })
            }}
          />

          <label className={css.fieldLabel} htmlFor="mink-endpoint-effort">
            思考等级
          </label>
          <select
            id="mink-endpoint-effort"
            className={css.scope}
            value={editor.effort}
            onChange={(event) => { setEditor({ ...editor, effort: event.target.value }) }}
          >
            {!editorEffortKnown && (
              <option value={editor.effort}>{`自定义（${editor.effort}）`}</option>
            )}
            {EFFORTS.map((entry) => (
              <option key={entry.value} value={entry.value}>
                {entry.label}
              </option>
            ))}
          </select>

          <span className={css.fieldLabel}>联网能力</span>
          <div className={css.stack}>
            <Checkbox
              checked={editor.webClient}
              label="客户端检索（WebSearch / WebFetch）"
              disabled={busy}
              onChange={(next) => { setEditor({ ...editor, webClient: next }) }}
            />
            <Checkbox
              checked={editor.webNativeSearch}
              label="原生联网搜索"
              disabled={busy}
              onChange={(next) => { setEditor({ ...editor, webNativeSearch: next }) }}
            />
            <Checkbox
              checked={editor.webNativeReadUrl}
              label="原生网页读取"
              disabled={busy}
              onChange={(next) => { setEditor({ ...editor, webNativeReadUrl: next }) }}
            />
            <span className={css.hint}>
              三项默认关闭；宿主公共配置可以进一步收窄，独立检索还需要服务器上的检索凭据。
            </span>
          </div>

          <label className={css.fieldLabel} htmlFor="mink-endpoint-tools">
            排除工具
          </label>
          <input
            id="mink-endpoint-tools"
            className={css.input}
            value={editor.excludeTools}
            placeholder="逗号分隔，例如 SubAgent, RunCode"
            onChange={(event) => { setEditor({ ...editor, excludeTools: event.target.value }) }}
          />

          <div className={css.actions}>
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => { void saveEndpoint() }}
            >
              {busy ? '保存中…' : '保存端点'}
            </Button>
            <Button
              variant="ghost"
              size="sm"
              disabled={busy}
              onClick={() => { setEditor(undefined) }}
            >
              取消
            </Button>
          </div>
        </div>
      ) : named ? (
        <>
          <p className={css.desc}>
            当前文件使用命名端点：顶层 <code>[provider]</code> 的模型 / 地址 / 密钥不参与运行，
            请在下面的端点列表里逐项维护。
          </p>
          {endpointsLocked && (
            <div className={css.warn}>
              工作区 .minkrc 不能声明或选择命名端点；请切到「用户级」再编辑端点。
            </div>
          )}
          <ul className={css.endpoints}>
            {endpoints.map((entry) => (
              <li key={entry.name} className={css.endpointRow}>
                <div className={css.endpointMain}>
                  <span className={css.endpointName}>
                    {entry.name}
                    {summary?.provider_default === entry.name && (
                      <span className={css.badge}>默认</span>
                    )}
                  </span>
                  <span className={css.endpointMeta}>
                    {entry.model ?? '未设置模型'} · {entry.base_url ?? '地址无效或未设置'}
                  </span>
                  {entry.available ? (
                    <span className={css.endpointMeta}>可用</span>
                  ) : (
                    <span className={css.error}>不可用：{entry.error ?? '配置不完整'}</span>
                  )}
                </div>
                <div className={css.rowActions}>
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={busy || endpointsLocked}
                    onClick={() => { setEditor(endpointFrom(entry)) }}
                  >
                    编辑
                  </Button>
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={busy || endpointsLocked || summary?.provider_default === entry.name}
                    onClick={() => { void setDefaultEndpoint(entry.name) }}
                  >
                    设为默认
                  </Button>
                  {confirmDelete === entry.name ? (
                    <>
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={busy || endpointsLocked}
                        onClick={() => { void deleteEndpoint(entry.name) }}
                      >
                        确认删除
                      </Button>
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={busy}
                        onClick={() => { setConfirmDelete(undefined) }}
                      >
                        取消
                      </Button>
                    </>
                  ) : (
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={busy || endpointsLocked}
                      onClick={() => { setConfirmDelete(entry.name) }}
                    >
                      删除
                    </Button>
                  )}
                </div>
              </li>
            ))}
          </ul>
          <div className={css.actions}>
            <Button
              variant="outline"
              disabled={busy || endpointsLocked}
              onClick={() => { setEditor({ ...NEW_ENDPOINT }) }}
            >
              添加端点
            </Button>
            <span className={css.path}>{summary?.path ?? '…'}</span>
          </div>
        </>
      ) : (
        <>
          <label className={css.fieldLabel} htmlFor="mink-provider-model">
            模型
          </label>
          <input
            id="mink-provider-model"
            className={css.input}
            value={form.model}
            placeholder="例如 flash 或 deepseek-v4-flash"
            onChange={(event) => {
              setForm({ ...form, model: event.target.value })
            }}
          />

          <label className={css.fieldLabel} htmlFor="mink-provider-base-url">
            接口地址
          </label>
          <input
            id="mink-provider-base-url"
            className={css.input}
            value={form.baseUrl}
            placeholder="https://api.deepseek.com/v1"
            onChange={(event) => {
              setForm({ ...form, baseUrl: event.target.value })
            }}
          />

          <label className={css.fieldLabel} htmlFor="mink-provider-key">
            API Key
          </label>
          <div className={css.row}>
            <input
              id="mink-provider-key"
              className={css.input}
              type="password"
              value={apiKey}
              placeholder={summary?.fields?.provider.has_api_key === true ? '已配置，留空表示不修改' : '未配置'}
              onChange={(event) => {
                setApiKey(event.target.value)
                setClearKey(false)
              }}
            />
            <Button
              variant="ghost"
              size="sm"
              disabled={summary?.fields?.provider.has_api_key !== true}
              onClick={() => {
                setApiKey('')
                setClearKey(true)
              }}
            >
              {clearKey ? '将清除' : '清除'}
            </Button>
          </div>

          <span className={css.fieldLabel}>支持读图</span>
          <SegmentedControl
            id="mink-provider-image"
            label="支持读图"
            options={IMAGE_INPUT_OPTIONS}
            value={imageChoice}
            onChange={(next) => {
              setForm({ ...form, imageInput: next === 'auto' ? '' : next })
            }}
          />
          <div className={css.stack}>
            <span className={css.hint}>
              {form.imageInput === 'off'
                ? '关闭：新会话不能上传或读取图片'
                : form.imageInput === 'on'
                  ? '打开：任何模型都能读图'
                  : '自动：按 vision_models 白名单判断，不在名单里的模型不读图'}
            </span>
          </div>

          <label className={css.fieldLabel} htmlFor="mink-provider-effort">
            思考等级
          </label>
          <select
            id="mink-provider-effort"
            className={css.scope}
            value={form.effort}
            onChange={(event) => {
              setForm({ ...form, effort: event.target.value })
            }}
          >
            {!knownEffort && <option value={form.effort}>{`自定义（${form.effort}）`}</option>}
            {EFFORTS.map((entry) => (
              <option key={entry.value} value={entry.value}>
                {entry.label}
              </option>
            ))}
          </select>

          <div className={css.actions}>
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => {
                void saveForm()
              }}
            >
              {busy ? '保存中…' : '保存'}
            </Button>
            <span className={css.path}>{summary?.path ?? '…'}</span>
          </div>

          <div className={css.actions}>
            <Button
              variant="ghost"
              size="sm"
              disabled={busy || endpointsLocked}
              onClick={() => { setEditor({ ...NEW_ENDPOINT }) }}
            >
              添加命名端点…
            </Button>
            <span className={css.hint}>
              添加后顶层 [provider] 的模型 / 地址 / 密钥不再生效，改由端点列表决定。
            </span>
          </div>
        </>
      )}

      {notice !== null && (
        <div className={notice.kind === 'ok' ? css.ok : css.error}>{notice.body}</div>
      )}

      {named ? (
        <p className={css.desc}>
          当前文件含命名端点或检索配置，整份替换会被服务器拒绝；请在上面的端点列表里逐项修改。
        </p>
      ) : (
        <>
          <button
            type="button"
            className={css.disclosure}
            aria-expanded={advancedOpen}
            onClick={() => {
              setAdvancedOpen(!advancedOpen)
            }}
          >
            {advancedOpen ? '▾' : '▸'} 高级：直接编辑 .minkrc
          </button>

          {advancedOpen && (
            <>
              <p className={css.desc}>
                整份替换。手机上这些字段由宿主决定，写了也不生效：
                <code>tools.enabled_tools</code>、<code>ptc.mode</code>、<code>ptc.backend</code>、
                <code>sandbox.*</code>、<code>sandbox_python.*</code>。
              </p>
              <label className={css.fieldLabel} htmlFor="mink-provider-config">
                粘贴 .minkrc 内容
              </label>
              <textarea
                id="mink-provider-config"
                className={css.editor}
                value={rawText}
                spellCheck={false}
                placeholder={'[provider]\nmodel = "flash"\napi_key = "sk-…"\nbase_url = "https://api.deepseek.com/v1"'}
                onChange={(event) => {
                  setRawText(event.target.value)
                }}
              />
              <div className={css.actions}>
                <Button
                  variant="outline"
                  onClick={() => {
                    fileInput.current?.click()
                  }}
                >
                  选择文件…
                </Button>
                <input
                  ref={fileInput}
                  className={css.fileInput}
                  type="file"
                  aria-label="导入配置文件"
                  onChange={(event) => {
                    const file = event.target.files?.[0]
                    event.currentTarget.value = ''
                    void pickFile(file)
                  }}
                />
                <Button
                  variant="outline"
                  disabled={busy}
                  onClick={() => {
                    void saveRaw()
                  }}
                >
                  保存整份
                </Button>
              </div>
            </>
          )}
        </>
      )}
    </section>
  )
}
