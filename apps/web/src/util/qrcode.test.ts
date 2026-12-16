import { describe, expect, it } from 'vitest'
import { __qrTestHelpers, encodeQrMatrix, gfMul, qrSvgPath } from './qrcode.ts'

const REMAINDER_BITS = [0, 7, 7, 7, 7, 7, 0, 0, 0, 0, 0, 0, 0, 3, 3, 3, 3, 3, 3, 3]

function polyEvalGf256(poly: Uint8Array, x: number): number {
  let acc = 0
  for (const coef of poly) {
    acc = gfMul(acc, x) ^ coef
  }
  return acc
}

describe('local QR code encoder (ISO/IEC 18004 EC-L v1..v20)', () => {
  it('matches exact data module capacity across all versions 1..20', () => {
    const { VERSIONS, buildFunctionGrid } = __qrTestHelpers
    for (let v = 1; v <= 20; v++) {
      const spec = VERSIONS[v - 1]!
      const { size, isFunc } = buildFunctionGrid(v)
      expect(size).toBe(4 * v + 17)
      let dataModules = 0
      for (let i = 0; i < isFunc.length; i++) {
        if (isFunc[i] === 0) dataModules++
      }
      const totalCodewords =
        spec.g1Count * (spec.g1Data + spec.ecPerBlock) +
        spec.g2Count * (spec.g2Data + spec.ecPerBlock)
      expect(dataModules).toBe(totalCodewords * 8 + REMAINDER_BITS[v - 1]!)
    }
  })

  it('produces zero Reed-Solomon syndrome on every block and valid finder patterns for mink-pair-v2 invitations', () => {
    const { VERSIONS, buildCodewords } = __qrTestHelpers
    const sampleInvite =
      'mink-pair-v2.' +
      'eyJ2IjoyLCJpZCI6IjAxMjM0NTY3ODlhYmNkZWYwMTIzNDU2Nzg5YWJjZGVmMDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWYiLCJzZWNyZXQiOiJmZWRjYmE5ODc2NTQzMjEwZmVkY2JhOTg3NjU0MzIxMGZlZGNiYTk4NzY1NDMyMTBmZWRjYmE5ODc2NTQzMjEwIiwibGFuX2FkZHJzIjpbIjE5Mi4xNjguMS4xMDo1MDAwMSJdLCJyZWxheV9mcCI6ImRlYWRiZWVmIiwiZXhwIjoxODAwMDAwMDAwfQ'
    const matrix = encodeQrMatrix(sampleInvite)
    expect(matrix.version).toBeGreaterThanOrEqual(7)
    expect(matrix.size).toBe(4 * matrix.version + 17)

    // Verify top-left 7x7 finder outer ring and inner 3x3 square.
    for (let i = 0; i < 7; i++) {
      expect(matrix.modules[i]).toBe(1)
      expect(matrix.modules[6 * matrix.size + i]).toBe(1)
      expect(matrix.modules[i * matrix.size]).toBe(1)
      expect(matrix.modules[i * matrix.size + 6]).toBe(1)
    }
    expect(matrix.modules[1 * matrix.size + 1]).toBe(0)
    expect(matrix.modules[3 * matrix.size + 3]).toBe(1)

    // Check Reed-Solomon syndrome = 0 at alpha^0 .. alpha^(ec-1) for every block.
    const spec = VERSIONS[matrix.version - 1]!
    const bytes = new TextEncoder().encode(sampleInvite)
    const cw = buildCodewords(bytes, matrix.version)
    const totalBlocks = spec.g1Count + spec.g2Count
    const dataLens = [
      ...Array<number>(spec.g1Count).fill(spec.g1Data),
      ...Array<number>(spec.g2Count).fill(spec.g2Data),
    ]
    const dataCap = spec.g1Count * spec.g1Data + spec.g2Count * spec.g2Data
    const blocks = dataLens.map((len, b) => {
      const full = new Uint8Array(len + spec.ecPerBlock)
      // Reconstruct de-interleaved block.
      let pos = 0
      const maxData = Math.max(spec.g1Data, spec.g2Data)
      for (let i = 0; i < maxData; i++) {
        for (let j = 0; j < totalBlocks; j++) {
          if (i < dataLens[j]!) {
            if (j === b) full[i] = cw[pos]
            pos++
          }
        }
      }
      for (let i = 0; i < spec.ecPerBlock; i++) {
        full[len + i] = cw[dataCap + i * totalBlocks + b]!
      }
      return full
    })

    // Alpha roots are GF_EXP[0..ecPerBlock]. Build GF_EXP locally to check.
    const exp = new Uint8Array(255)
    let x = 1
    for (let i = 0; i < 255; i++) {
      exp[i] = x
      x = (x << 1) ^ (x & 0x80 ? 0x11d : 0)
    }
    for (const blk of blocks) {
      for (let rootIdx = 0; rootIdx < spec.ecPerBlock; rootIdx++) {
        expect(polyEvalGf256(blk, exp[rootIdx]!)).toBe(0)
      }
    }

    const svg = qrSvgPath(matrix)
    expect(svg.startsWith('M')).toBe(true)
    expect(svg.length).toBeGreaterThan(200)
  })
})
