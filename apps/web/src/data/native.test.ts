import { afterEach, describe, expect, it } from 'vitest'
import { nativeScanQrCode } from './native.ts'

afterEach(() => {
  delete (window as { minkNative?: unknown }).minkNative
})

describe('nativeScanQrCode', () => {
  it('polls takeScanResult until the scanned value is ready', async () => {
    let poll = 0
    ;(window as { minkNative?: unknown }).minkNative = {
      scanQrCode: () => true,
      takeScanResult: () => {
        poll++
        return poll === 1 ? 'pending' : 'ok:mink-pair-v2.abc'
      },
    }
    await expect(nativeScanQrCode()).resolves.toBe('mink-pair-v2.abc')
    expect(poll).toBe(2)
  })

  it('returns null when scanning is cancelled or cannot start', async () => {
    ;(window as { minkNative?: unknown }).minkNative = {
      scanQrCode: () => true,
      takeScanResult: () => 'empty',
    }
    await expect(nativeScanQrCode()).resolves.toBeNull()

    ;(window as { minkNative?: unknown }).minkNative = {
      scanQrCode: () => false,
      takeScanResult: () => 'ok:never',
    }
    await expect(nativeScanQrCode()).resolves.toBeNull()
  })
})
