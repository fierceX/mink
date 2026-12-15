import { test, expect, vi, afterEach } from 'vitest'
import { createWorkspaceClient, AccessDenied } from './target.ts'

afterEach(() => vi.unstubAllGlobals())

test('isolates projects and devices without changing legacy keys', () => {
  const local = createWorkspaceClient(null)
  const a = createWorkspaceClient('a'.repeat(64))
  const b = createWorkspaceClient('b'.repeat(64))
  const key = 'mink.pending:p:s'
  expect(local.key(key)).toBe(key)
  expect(new Set([local.key(key), a.key(key), b.key(key), a.key('mink.pending:q:s')]).size).toBe(4)
  expect(a.path('/api/sessions/s/stream?project=p')).toBe(
    '/api/peers/' + 'a'.repeat(64) + '/proxy/api/sessions/s/stream?project=p',
  )
  expect(() => createWorkspaceClient('../local')).toThrow()
})

test('pins the target boot for writes and never retries uncertain delivery', async () => {
  const a = createWorkspaceClient('a'.repeat(64))
  const status = (boot_id: string) => Response.json({ data: { boot_id, cwd: '/tmp' } })
  const send = vi
    .fn()
    .mockResolvedValueOnce(status('one'))
    .mockResolvedValueOnce(new Response('', { status: 502 }))
    .mockResolvedValueOnce(status('two'))
  vi.stubGlobal('fetch', send)
  await expect(a.send('/api/sessions/s/inputs', { method: 'POST' })).rejects.toThrow('待确认')
  expect(send).toHaveBeenCalledTimes(2)
  expect(send.mock.calls[1]?.[1].headers.get('X-Mink-Boot')).toBe('one')
  expect(JSON.parse(String(a.stop('g', 't').body))).toEqual({
    boot_id: 'one',
    generation: 'g',
    target_turn_id: 't',
  })
  await expect(a.probe()).rejects.toThrow(AccessDenied)
  await expect(a.send('/api/config', {})).rejects.toThrow('仅限本机')
  expect(send).toHaveBeenCalledTimes(3)
})

test('keeps the target initialization diagnostic on creation without retrying', async () => {
  const client = createWorkspaceClient('a'.repeat(64))
  const failure = { code: 500, message: 'requires Python >= 3.10' }
  const send = vi.fn()
    .mockResolvedValueOnce(Response.json({ data: { boot_id: 'one', cwd: '/tmp' } }))
    .mockResolvedValueOnce(Response.json(failure, { status: 500 }))
  vi.stubGlobal('fetch', send)
  const result = await client.send('/api/sessions', { method: 'POST' })
  expect(await result.json()).toEqual(failure)
  expect(send).toHaveBeenCalledTimes(2)
})
