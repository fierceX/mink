import { afterEach, expect, it, vi } from 'vitest'
import { api } from './api.ts'

afterEach(() => { vi.unstubAllGlobals() })

it('reports the filename and server reason when a workspace upload is refused', async () => {
  vi.stubGlobal('fetch', async () => new Response(JSON.stringify({
    code: 409, message: 'file already exists', data: null,
  }), { status: 409 }))
  await expect(api.uploadFile('session', new File(['hello'], 'notes.txt')))
    .rejects.toThrow(/notes.txt.*file already exists/)
})
