/**
 * Composing view for a conversation that does not exist yet. Nothing is sent to
 * the server until the reader submits the first message; the draft id, the text
 * and the endpoint/model choice are persisted per project, while selected
 * images stay in memory until the session exists and they can be uploaded to
 * its attachment store.
 *
 * The seats read the session-independent catalog (`GET /api/providers`), so the
 * reader can pick an endpoint and a model before anything is created; the
 * choice travels with the first send and is applied to the new session before
 * its first turn is admitted.
 */

import { useCallback, useEffect, useState } from 'react'
import { api, type ExecutionTargetInput, type ProviderChoice } from '../../data/api.ts'
import { readComposeDraft, writeComposeDraft, type ComposeSelection } from '../../data/sessionDraft.ts'
import { Button, IconFolderCloseRegular } from '../../ui/primitives/index.ts'
import { MinkMark } from '../brand/MinkMark.tsx'
import { Composer } from './Composer.tsx'
import { useStagedAttachments } from './useStagedAttachments.ts'
import heroCss from './HeroShell.module.css'
import rootCss from './ConversationRoot.module.css'
import css from './NewConversation.module.css'

export interface NewConversationProps {
  cwd: string
  projectName: string
  /** Optional remote peer execution target bound to this composing project. */
  executionTarget?: ExecutionTargetInput | undefined
  /** A project-validation or first-send refusal that happened outside the card. */
  notice?: string | undefined
  /** Create the session, apply the choice and submit the first turn. Resolves to a refusal text. */
  onFirstSend: (
    text: string,
    files: readonly File[],
    draftId: string,
    requestId: string,
    selection: ComposeSelection,
  ) => Promise<string | undefined>
  onCancel: () => void
  /** Open the settings dialog, where endpoints are added and edited. */
  onOpenSettings?: (() => void) | undefined
}

/**
 * Render the blank-session composer.
 * @param props - working directory, draft actions and the first-send callback.
 * @returns the composing view.
 */
export function NewConversation({ cwd, projectName, executionTarget, notice, onFirstSend, onCancel, onOpenSettings }: NewConversationProps) {
  const initial = readComposeDraft(cwd)
  const effectiveTarget = executionTarget ?? initial.executionTarget
  const [draftId] = useState(initial.draftId)
  const [requestId] = useState(initial.requestId)
  const [text, setText] = useState(initial.text)
  const [sending, setSending] = useState(false)
  const [selection, setSelection] = useState<ComposeSelection>({
    ...(initial.provider === undefined ? {} : { provider: initial.provider }),
    ...(initial.model === undefined ? {} : { model: initial.model }),
  })
  const [catalog, setCatalog] = useState<{ providers: ProviderChoice[]; default: string | null } | undefined>(undefined)
  const [catalogError, setCatalogError] = useState<string | undefined>(undefined)
  const staged = useStagedAttachments()

  // The catalog is session-independent, so the seats can offer the same
  // endpoints and aliases the session would; a late answer is dropped when the
  // reader has already left this view.
  useEffect(() => {
    let live = true
    void (async () => {
      try {
        const result = await api.providers()
        if (!live) return
        if (result.code !== 200) {
          setCatalogError(result.message || `code ${result.code}`)
          return
        }
        setCatalog(result.data)
      } catch (error) {
        if (live) setCatalogError(error instanceof Error ? error.message : String(error))
      }
    })()
    return () => { live = false }
  }, [])

  // Every write carries the stable draft id, so a reload or a create retry is
  // the same conversation request rather than a second empty session.
  useEffect(() => {
    writeComposeDraft(cwd, {
      draftId,
      text,
      requestId,
      ...(selection.provider === undefined ? {} : { provider: selection.provider }),
      ...(selection.model === undefined ? {} : { model: selection.model }),
      ...(effectiveTarget === undefined ? {} : { executionTarget: effectiveTarget }),
    })
  }, [cwd, draftId, text, requestId, selection, effectiveTarget])

  const write = useCallback((value: string) => {
    setText(value)
  }, [])

  const send = useCallback(async (value: string): Promise<string | undefined> => {
    if (value.trim() === '' && staged.files.length > 0) return '首条消息需要包含文字'
    const total = staged.files.reduce((sum, file) => sum + file.size, 0)
    if (total > 16 * 1024 * 1024) return '图片总大小超过 16MB 上限'
    setSending(true)
    try {
      return await onFirstSend(value, staged.files, draftId, requestId, selection)
    } finally {
      setSending(false)
    }
  }, [draftId, onFirstSend, requestId, selection, staged.files])

  const providers = catalog?.providers ?? []
  // The endpoint in force: the reader's pick, else the server's default, else
  // the first usable one.
  const current = providers.find(entry => entry.provider === selection.provider)
    ?? providers.find(entry => entry.provider === catalog?.default)
    ?? providers.find(entry => entry.available)
    ?? providers[0]
  const aliases = Object.entries(current?.aliases ?? {}).map(([alias, model]) => ({ alias, model }))
  // An endpoint without aliases still offers the model it is configured with.
  const modelChoices = aliases.length > 0
    ? aliases
    : (current?.model !== null && current?.model !== undefined && current.model !== ''
        ? [{ alias: current.model, model: current.model }]
        : [])
  // A single implicit endpoint has nothing to choose between.
  const providerSeat = providers.length > 1 && current !== undefined
    ? {
        current: current.provider,
        choices: providers,
        // A new endpoint brings its own model; the old pick no longer applies.
        select: (provider: string) => { setSelection({ provider }) },
      }
    : undefined

  return (
    <div className={rootCss.root} data-new-conversation data-project-cwd={cwd}>
      <div className={rootCss.body}>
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
            <p className={css.project} title={cwd}>
              <IconFolderCloseRegular size={13} />
              <span className={css.projectName}>{projectName}</span>
              <span className={css.projectPath}>{cwd}</span>
            </p>
            {notice !== undefined && notice !== '' && (
              <p className={css.notice} role="alert">{notice}</p>
            )}
            <div className={heroCss.body}>
              <Composer
                hero
                running={false}
                targetTurnId={null}
                disabled={sending}
                attachments={{ ...staged, blocked: sending }}
                canAttach
                model={selection.model ?? current?.model ?? ''}
                modelChoices={modelChoices}
                modelLoading={catalog === undefined && catalogError === undefined}
                modelError={catalogError}
                providerSeat={providerSeat}
                onModelChange={(model) => { setSelection(previous => ({ ...previous, model })) }}
                onSend={(value) => send(value)}
                onGuide={async () => '会话尚未创建，请先发送首条消息'}
                onCommand={async () => ({ message: '发送首条消息后可使用命令', ok: false })}
                initialDraft={initial.text}
                onDraftChange={write}
                onStop={() => {}}
                // 首条消息前还没有会话，文件上传需要 cwd；面板里保留入口并给出
                // 明确提示，而不是把按钮降级成只能选图片。
                onUploadFile={async () => {
                  throw new Error('发送首条消息后即可把文件上传到工作目录')
                }}
                onOpenSettings={onOpenSettings}
              />
            </div>
            <div className={css.actions}>
              <span className={css.hint} role={sending ? 'status' : undefined}>
                {sending ? '正在创建会话并发送…' : '首次发送后才会在服务器上创建会话。'}
              </span>
              <Button size="sm" variant="ghost" disabled={sending} onClick={onCancel}>取消</Button>
            </div>
          </div>
        </div>
      </div>
    </div>
  )
}
