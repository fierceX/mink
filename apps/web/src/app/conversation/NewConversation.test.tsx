import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api, type ProviderChoice } from '../../data/api.ts'
import { NewConversation } from './NewConversation.tsx'
import type { ComposeSelection } from '../../data/sessionDraft.ts'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  localStorage.clear()
})

describe('new conversation', () => {
  it('stages images until the first send creates the session', async () => {
    const firstSend = vi.fn(async () => undefined)
    render(
      <NewConversation
        cwd="/tmp/project"
        projectName="project"
        onFirstSend={firstSend}
        onCancel={() => {}}
      />,
    )

    const file = new File(['x'], 'shot.png', { type: 'image/png' })
    fireEvent.change(screen.getByLabelText('选择图片'), { target: { files: [file] } })
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '看看这张图' } })
    fireEvent.click(screen.getByRole('button', { name: '发送' }))

    await waitFor(() => { expect(firstSend).toHaveBeenCalledTimes(1) })
    const [text, files, draftId, requestId] = firstSend.mock.calls[0] as unknown as [string, File[], string, string]
    expect(text).toBe('看看这张图')
    expect(files).toHaveLength(1)
    expect(files[0]!.name).toBe('shot.png')
    expect(draftId).toMatch(/^draft-/)
    expect(requestId).toMatch(/[0-9a-f-]{36}/)
  })

  it('reuses the first-send request id after a remount', async () => {
    const first = render(
      <NewConversation cwd="/tmp/project" projectName="project" onFirstSend={async () => undefined} onCancel={() => {}} />,
    )
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '同一次提交' } })
    const stored = JSON.parse(localStorage.getItem('mink.compose:/tmp/project') ?? '{}') as { requestId?: string }
    expect(stored.requestId).toMatch(/[0-9a-f-]{36}/)
    first.unmount()

    const send = vi.fn(async (
      _text: string,
      _files: readonly File[],
      _draftId: string,
      _requestId: string,
    ) => undefined)
    render(<NewConversation cwd="/tmp/project" projectName="project" onFirstSend={send} onCancel={() => {}} />)
    fireEvent.click(screen.getByRole('button', { name: '发送' }))
    await waitFor(() => { expect(send).toHaveBeenCalledTimes(1) })
    expect(send.mock.calls[0]![3]).toBe(stored.requestId)
  })

  it('does not allow cancel while the first send is in flight', async () => {
    let finish!: () => void
    const pending = new Promise<void>((resolve) => { finish = resolve })
    render(
      <NewConversation
        cwd="/tmp/project"
        projectName="project"
        onFirstSend={async () => { await pending; return undefined }}
        onCancel={() => {}}
      />,
    )
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '提交中' } })
    fireEvent.click(screen.getByRole('button', { name: '发送' }))
    const cancel = screen.getByRole('button', { name: '取消' }) as HTMLButtonElement
    expect(cancel.disabled).toBe(true)
    finish()
    // Let the send settle before unmounting.
    await act(async () => { await pending })
  })

  it('persists the draft id and text across a remount', () => {
    const first = render(
      <NewConversation cwd="/tmp/project" projectName="project" onFirstSend={async () => undefined} onCancel={() => {}} />,
    )
    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '保留的文字' } })
    const stored = JSON.parse(localStorage.getItem('mink.compose:/tmp/project') ?? '{}') as { draftId?: string; text?: string }
    expect(stored.text).toBe('保留的文字')
    expect(stored.draftId).toMatch(/^draft-/)
    first.unmount()

    render(
      <NewConversation cwd="/tmp/project" projectName="project" onFirstSend={async () => undefined} onCancel={() => {}} />,
    )
    expect((screen.getByLabelText('输入消息') as HTMLTextAreaElement).value).toBe('保留的文字')
  })
})

describe('choice before the session exists', () => {
  const catalog: { default: string | null; providers: ProviderChoice[] } = {
    default: 'hosted',
    providers: [
      {
        provider: 'hosted',
        model: 'flash',
        available: true,
        aliases: { flash: 'deepseek-v4-flash', pro: 'deepseek-v4-pro' },
      },
      { provider: 'local', model: 'local-coder', available: true, aliases: {} },
    ],
  }

  it('offers endpoints and models and sends the choice with the first message', async () => {
    vi.spyOn(api, 'providers').mockResolvedValue({ code: 200, message: '', data: catalog })
    const firstSend = vi.fn(async (
      _text: string,
      _files: readonly File[],
      _draftId: string,
      _requestId: string,
      _selection: ComposeSelection,
    ) => undefined)
    render(
      <NewConversation
        cwd="/tmp/project"
        projectName="project"
        onFirstSend={firstSend}
        onCancel={() => {}}
      />,
    )

    // 会话还不存在，但座位已经能选：目录与会话无关。
    fireEvent.click(await screen.findByRole('button', { name: '当前端点 hosted' }))
    fireEvent.click(screen.getByRole('menuitem', { name: /local/ }))
    fireEvent.click(await screen.findByRole('button', { name: '当前模型 local-coder' }))
    fireEvent.click(screen.getByRole('menuitem', { name: /local-coder/ }))

    fireEvent.change(screen.getByLabelText('输入消息'), { target: { value: '你好' } })
    fireEvent.click(screen.getByRole('button', { name: '发送' }))

    await waitFor(() => { expect(firstSend).toHaveBeenCalledTimes(1) })
    expect(firstSend.mock.calls[0]![4]).toEqual({ provider: 'local', model: 'local-coder' })
    // 选择随草稿落盘，刷新后仍是同一个选择。
    const stored = JSON.parse(localStorage.getItem('mink.compose:/tmp/project') ?? '{}') as Record<string, string>
    expect(stored.provider).toBe('local')
    expect(stored.model).toBe('local-coder')
  })

  it('restores the stored choice after a reload', async () => {
    vi.spyOn(api, 'providers').mockResolvedValue({ code: 200, message: '', data: catalog })
    localStorage.setItem('mink.compose:/tmp/project', JSON.stringify({
      draftId: 'draft-stored',
      text: '',
      requestId: '11111111-1111-1111-1111-111111111111',
      provider: 'local',
      model: 'local-coder',
    }))
    render(
      <NewConversation
        cwd="/tmp/project"
        projectName="project"
        onFirstSend={async () => undefined}
        onCancel={() => {}}
      />,
    )

    expect(await screen.findByRole('button', { name: '当前端点 local' })).toBeDefined()
    expect(screen.getByRole('button', { name: '当前模型 local-coder' })).toBeDefined()
  })

  it('keeps a single implicit endpoint out of the endpoint seat', async () => {
    vi.spyOn(api, 'providers').mockResolvedValue({
      code: 200,
      message: '',
      data: { default: 'default', providers: [{ provider: 'default', model: 'flash', available: true, aliases: {} }] },
    })
    render(
      <NewConversation
        cwd="/tmp/project"
        projectName="project"
        onFirstSend={async () => undefined}
        onCancel={() => {}}
      />,
    )

    expect(await screen.findByRole('button', { name: '当前模型 flash' })).toBeDefined()
    expect(screen.queryByRole('button', { name: /当前端点/ })).toBeNull()
  })
})
