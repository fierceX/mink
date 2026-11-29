/**
 * Provider settings: shows the workspace `.minkrc` summary the server reports
 * (model / base URL / masked key) and lets the user replace it by pasting the
 * TOML or picking a file. The server validates before writing, so a malformed
 * paste can never clobber a working configuration.
 */

import { useCallback, useEffect, useState } from 'react'
import { api, type WorkspaceConfigSummary } from '../../data/api.ts'
import css from './ProviderSettings.module.css'

type Notice = { kind: 'ok' | 'error'; body: string }

export function ProviderSettings({ cwd }: { cwd?: string | undefined }) {
  const [summary, setSummary] = useState<WorkspaceConfigSummary | null>(null)
  const [text, setText] = useState('')
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState<Notice | null>(null)

  const refresh = useCallback(async () => {
    try {
      const result = await api.getConfig(cwd)
      if (result.code !== 200) throw new Error(result.message)
      setSummary(result.data)
    } catch (error) {
      setNotice({ kind: 'error', body: `读取配置失败：${String(error)}` })
    }
  }, [cwd])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const save = useCallback(async () => {
    if (text.trim() === '') {
      setNotice({ kind: 'error', body: '先粘贴或导入 .minkrc 内容' })
      return
    }
    setBusy(true)
    setNotice(null)
    try {
      const result = await api.putConfig(text, cwd)
      if (result.code >= 400) {
        setNotice({ kind: 'error', body: result.message || '保存失败' })
        return
      }
      setNotice({ kind: 'ok', body: `已写入 ${result.data?.path ?? '.minkrc'}` })
      setText('')
      await refresh()
    } catch (error) {
      setNotice({ kind: 'error', body: `保存失败：${String(error)}` })
    } finally {
      setBusy(false)
    }
  }, [cwd, text, refresh])

  const pickFile = useCallback(async (file: File | undefined) => {
    if (file === undefined) {
      return
    }
    try {
      setText(await file.text())
      setNotice(null)
    } catch (error) {
      setNotice({ kind: 'error', body: `读取文件失败：${String(error)}` })
    }
  }, [])

  return (
    <section className={css.group} aria-label="模型服务">
      <div className={css.title}>模型服务</div>
      <p className={css.desc}>
        当前生效的是工作区里的 <code>.minkrc</code>。保存后重新打开会话才会用新配置。
      </p>

      <dl className={css.summary}>
        <dt>模型</dt>
        <dd>{summary?.model ?? '未配置'}</dd>
        <dt>接口地址</dt>
        <dd>{summary?.base_url ?? '未配置'}</dd>
        <dt>密钥</dt>
        <dd>{summary?.api_key ?? '未配置'}</dd>
        <dt>文件</dt>
        <dd className={css.path}>{summary?.path ?? '…'}</dd>
      </dl>

      {summary?.parse_error != null && (
        <div className={css.error}>当前文件无法解析：{summary.parse_error}</div>
      )}

      <label className={css.fieldLabel} htmlFor="mink-provider-config">
        粘贴 .minkrc 内容
      </label>
      <textarea
        id="mink-provider-config"
        className={css.editor}
        value={text}
        spellCheck={false}
        placeholder={'[provider]\nmodel = "flash"\napi_key = "sk-…"\nbase_url = "https://api.deepseek.com/v1"'}
        onChange={(event) => {
          setText(event.target.value)
        }}
      />

      <div className={css.actions}>
        <input
          className={css.file}
          type="file"
          accept=".minkrc,.toml,text/plain"
          aria-label="导入配置文件"
          onChange={(event) => {
            void pickFile(event.target.files?.[0])
          }}
        />
        <button
          type="button"
          className={css.save}
          disabled={busy}
          onClick={() => {
            void save()
          }}
        >
          {busy ? '保存中…' : '保存'}
        </button>
      </div>

      {notice !== null && (
        <div className={notice.kind === 'ok' ? css.ok : css.error}>{notice.body}</div>
      )}
    </section>
  )
}
