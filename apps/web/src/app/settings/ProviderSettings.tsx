/**
 * Provider settings: a small visual form over the `.minkrc` the server reads,
 * plus an escape hatch that replaces the whole file.
 *
 * Two scopes, both resolved server-side (the client never sends a path):
 *
 * - **用户级**（`$MINK_HOME/.minkrc`，桌面 `~/.minkrc`）：所有工作区的默认值。
 *   保存后服务端热重载，新会话立即生效。
 * - **当前工作区**（`<cwd>/.minkrc`）：只覆盖这一个工作区。
 *
 * 表单只放"改了确实生效"的五项：模型 / 接口地址 / API Key / 支持读图 / 思考等级。
 * 其余字段（ptc、sandbox、tools、压缩阈值……）留在高级编辑器里，其中一部分在
 * 手机上由宿主环境变量决定，写进文件也不会生效。
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import {
  api,
  type ConfigPatch,
  type ConfigScope,
  type WorkspaceConfigSummary,
} from '../../data/api.ts'
import { Button } from '../../ui/primitives/Button.tsx'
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

export function ProviderSettings({ cwd }: { cwd?: string | undefined }) {
  const [scope, setScope] = useState<ConfigScope>('user')
  const [summary, setSummary] = useState<WorkspaceConfigSummary | null>(null)
  const [form, setForm] = useState<Form>(EMPTY_FORM)
  const [apiKey, setApiKey] = useState('')
  const [clearKey, setClearKey] = useState(false)
  const [notice, setNotice] = useState<Notice | null>(null)
  const [busy, setBusy] = useState(false)
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [rawText, setRawText] = useState('')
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

  const saveForm = useCallback(async () => {
    const rev = scopeRev.current
    setBusy(true)
    setNotice(null)
    try {
      const provider: ConfigPatch['provider'] = {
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
      const result = await api.patchConfig({ provider }, scope, cwd)
      if (rev !== scopeRev.current) return
      if (result.code >= 400) {
        setNotice({ kind: 'error', body: result.message || '保存失败' })
        return
      }
      applyResult(result.data?.path, result.data?.reloaded)
      await refresh()
    } catch (error) {
      if (rev !== scopeRev.current) return
      setNotice({ kind: 'error', body: `保存失败：${String(error)}` })
    } finally {
      if (rev === scopeRev.current) {
        setBusy(false)
      }
    }
  }, [apiKey, applyResult, clearKey, cwd, form, refresh, scope])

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
    } catch (error) {
      if (rev !== scopeRev.current) return
      setNotice({ kind: 'error', body: `保存失败：${String(error)}` })
    } finally {
      if (rev === scopeRev.current) {
        setBusy(false)
      }
    }
  }, [applyResult, cwd, rawText, refresh, scope])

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

  const active = SCOPES.find((entry) => entry.value === scope) ?? SCOPES[0]
  const knownEffort = EFFORTS.some((entry) => entry.value === form.effort)
  /** 文件里的三态：'' = 跟随 vision_models 白名单。 */
  const imageChoice: ImageInput =
    form.imageInput === '' ? 'auto' : (form.imageInput as ImageInput)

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

      {notice !== null && (
        <div className={notice.kind === 'ok' ? css.ok : css.error}>{notice.body}</div>
      )}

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
    </section>
  )
}
