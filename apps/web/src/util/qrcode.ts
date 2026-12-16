/**
 * Pure local ISO/IEC 18004 QR Code encoder (Byte mode, Error Correction Level L,
 * Versions 1–20). Used to render one-time `mink-pair-v2` invitations as SVG
 * without ever sending secrets over the network.
 */

export interface QrMatrix {
  version: number
  size: number
  /** Row-major module grid: 1 = dark, 0 = light. */
  modules: Uint8Array
}

interface VersionSpec {
  ecPerBlock: number
  g1Count: number
  g1Data: number
  g2Count: number
  g2Data: number
  align: readonly number[]
}

// ISO/IEC 18004 EC Level L parameters for versions 1..20 (1-indexed via [v - 1]).
const VERSIONS: readonly VersionSpec[] = [
  { ecPerBlock: 7, g1Count: 1, g1Data: 19, g2Count: 0, g2Data: 0, align: [] },
  { ecPerBlock: 10, g1Count: 1, g1Data: 34, g2Count: 0, g2Data: 0, align: [6, 18] },
  { ecPerBlock: 15, g1Count: 1, g1Data: 55, g2Count: 0, g2Data: 0, align: [6, 22] },
  { ecPerBlock: 20, g1Count: 1, g1Data: 80, g2Count: 0, g2Data: 0, align: [6, 26] },
  { ecPerBlock: 26, g1Count: 1, g1Data: 108, g2Count: 0, g2Data: 0, align: [6, 30] },
  { ecPerBlock: 18, g1Count: 2, g1Data: 68, g2Count: 0, g2Data: 0, align: [6, 34] },
  { ecPerBlock: 20, g1Count: 2, g1Data: 78, g2Count: 0, g2Data: 0, align: [6, 22, 38] },
  { ecPerBlock: 24, g1Count: 2, g1Data: 97, g2Count: 0, g2Data: 0, align: [6, 24, 42] },
  { ecPerBlock: 30, g1Count: 2, g1Data: 116, g2Count: 0, g2Data: 0, align: [6, 26, 46] },
  { ecPerBlock: 18, g1Count: 2, g1Data: 68, g2Count: 2, g2Data: 69, align: [6, 28, 50] },
  { ecPerBlock: 20, g1Count: 4, g1Data: 81, g2Count: 0, g2Data: 0, align: [6, 30, 54] },
  { ecPerBlock: 24, g1Count: 2, g1Data: 92, g2Count: 2, g2Data: 93, align: [6, 32, 58] },
  { ecPerBlock: 26, g1Count: 4, g1Data: 107, g2Count: 0, g2Data: 0, align: [6, 34, 62] },
  { ecPerBlock: 30, g1Count: 3, g1Data: 115, g2Count: 1, g2Data: 116, align: [6, 26, 46, 66] },
  { ecPerBlock: 22, g1Count: 5, g1Data: 87, g2Count: 1, g2Data: 88, align: [6, 26, 48, 70] },
  { ecPerBlock: 24, g1Count: 5, g1Data: 98, g2Count: 1, g2Data: 99, align: [6, 26, 50, 74] },
  { ecPerBlock: 28, g1Count: 1, g1Data: 107, g2Count: 5, g2Data: 108, align: [6, 30, 54, 78] },
  { ecPerBlock: 30, g1Count: 5, g1Data: 120, g2Count: 1, g2Data: 121, align: [6, 30, 56, 82] },
  { ecPerBlock: 28, g1Count: 3, g1Data: 113, g2Count: 4, g2Data: 114, align: [6, 30, 58, 86] },
  { ecPerBlock: 28, g1Count: 3, g1Data: 107, g2Count: 5, g2Data: 108, align: [6, 34, 62, 90] },
]

// GF(256) with primitive polynomial 0x11d (x^8 + x^4 + x^3 + x^2 + 1).
const GF_EXP = new Uint8Array(512)
const GF_LOG = new Uint8Array(256)
{
  let x = 1
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x
    GF_LOG[x] = i
    x <<= 1
    if (x & 0x100) x ^= 0x11d
  }
  for (let i = 255; i < 512; i++) {
    GF_EXP[i] = GF_EXP[i - 255]!
  }
}

export function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) return 0
  return GF_EXP[GF_LOG[a]! + GF_LOG[b]!]!
}

function rsGeneratorPoly(degree: number): Uint8Array {
  let poly = new Uint8Array([1])
  for (let i = 0; i < degree; i++) {
    const next = new Uint8Array(poly.length + 1)
    const root = GF_EXP[i]!
    for (let j = 0; j < poly.length; j++) {
      next[j]! ^= poly[j]!
      next[j + 1]! ^= gfMul(poly[j]!, root)
    }
    poly = next
  }
  return poly
}

function rsRemainder(data: Uint8Array, ecLen: number): Uint8Array {
  const gen = rsGeneratorPoly(ecLen)
  const buf = new Uint8Array(data.length + ecLen)
  buf.set(data, 0)
  for (let i = 0; i < data.length; i++) {
    const coef = buf[i]!
    if (coef !== 0) {
      for (let j = 1; j < gen.length; j++) {
        buf[i + j]! ^= gfMul(gen[j]!, coef)
      }
    }
  }
  return buf.slice(data.length)
}

function selectVersion(byteLen: number): number {
  for (let v = 1; v <= VERSIONS.length; v++) {
    const spec = VERSIONS[v - 1]!
    const dataCap = spec.g1Count * spec.g1Data + spec.g2Count * spec.g2Data
    const countBits = v <= 9 ? 8 : 16
    const requiredBits = 4 + countBits + byteLen * 8
    if (requiredBits <= dataCap * 8) return v
  }
  throw new Error('Payload too long for QR versions 1-20')
}

function buildCodewords(bytes: Uint8Array, version: number): Uint8Array {
  const spec = VERSIONS[version - 1]!
  const dataCap = spec.g1Count * spec.g1Data + spec.g2Count * spec.g2Data
  const bits: number[] = []
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) bits.push((val >>> i) & 1)
  }

  // Byte mode indicator (0100) + character count indicator + bytes.
  pushBits(0b0100, 4)
  pushBits(bytes.length, version <= 9 ? 8 : 16)
  for (const b of bytes) pushBits(b, 8)

  // Terminator (up to 4 zero bits) and byte alignment.
  const totalBits = dataCap * 8
  const term = Math.min(4, totalBits - bits.length)
  pushBits(0, term)
  while (bits.length % 8 !== 0) bits.push(0)

  const data = new Uint8Array(dataCap)
  for (let i = 0; i < bits.length / 8; i++) {
    let byte = 0
    for (let b = 0; b < 8; b++) byte = (byte << 1) | bits[i * 8 + b]!
    data[i] = byte
  }
  const padBytes = [0xec, 0x11]
  for (let i = bits.length / 8, p = 0; i < dataCap; i++, p ^= 1) {
    data[i] = padBytes[p]!
  }

  // Split into RS blocks and compute EC codewords.
  const dataBlocks: Uint8Array[] = []
  const ecBlocks: Uint8Array[] = []
  let offset = 0
  for (let i = 0; i < spec.g1Count; i++) {
    const blk = data.slice(offset, offset + spec.g1Data)
    dataBlocks.push(blk)
    ecBlocks.push(rsRemainder(blk, spec.ecPerBlock))
    offset += spec.g1Data
  }
  for (let i = 0; i < spec.g2Count; i++) {
    const blk = data.slice(offset, offset + spec.g2Data)
    dataBlocks.push(blk)
    ecBlocks.push(rsRemainder(blk, spec.ecPerBlock))
    offset += spec.g2Data
  }

  // Interleave data codewords, then EC codewords.
  const totalCodewords = dataCap + (spec.g1Count + spec.g2Count) * spec.ecPerBlock
  const out = new Uint8Array(totalCodewords)
  let k = 0
  const maxDataLen = Math.max(spec.g1Data, spec.g2Data)
  for (let i = 0; i < maxDataLen; i++) {
    for (const blk of dataBlocks) {
      if (i < blk.length) out[k++] = blk[i]!
    }
  }
  for (let i = 0; i < spec.ecPerBlock; i++) {
    for (const ec of ecBlocks) {
      out[k++] = ec[i]!
    }
  }
  return out
}

function buildFunctionGrid(version: number): {
  size: number
  isFunc: Uint8Array
  modules: Uint8Array
} {
  const size = 4 * version + 17
  const isFunc = new Uint8Array(size * size)
  const modules = new Uint8Array(size * size)
  const setFunc = (r: number, c: number, dark: boolean) => {
    if (r < 0 || r >= size || c < 0 || c >= size) return
    const idx = r * size + c
    isFunc[idx] = 1
    modules[idx] = dark ? 1 : 0
  }

  const drawFinder = (top: number, left: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const r = top + dr
        const c = left + dc
        const inside = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6
        const dark =
          inside &&
          (dr === 0 || dr === 6 || dc === 0 || dc === 6 || (dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4))
        setFunc(r, c, dark)
      }
    }
  }

  drawFinder(0, 0)
  drawFinder(0, size - 7)
  drawFinder(size - 7, 0)

  // Timing patterns.
  for (let i = 8; i < size - 8; i++) {
    const dark = i % 2 === 0
    setFunc(6, i, dark)
    setFunc(i, 6, dark)
  }

  // Alignment patterns.
  const coords = VERSIONS[version - 1]!.align
  for (const rCenter of coords) {
    for (const cCenter of coords) {
      // Skip finder overlaps.
      if (
        (rCenter <= 8 && cCenter <= 8) ||
        (rCenter <= 8 && cCenter >= size - 9) ||
        (rCenter >= size - 9 && cCenter <= 8)
      ) {
        continue
      }
      for (let dr = -2; dr <= 2; dr++) {
        for (let dc = -2; dc <= 2; dc++) {
          const dist = Math.max(Math.abs(dr), Math.abs(dc))
          setFunc(rCenter + dr, cCenter + dc, dist === 2 || dist === 0)
        }
      }
    }
  }

  // Dark module and format/version reservation.
  setFunc(size - 8, 8, true)
  for (let i = 0; i < 9; i++) {
    if (i !== 6) {
      if (!isFunc[8 * size + i]) setFunc(8, i, false)
      if (!isFunc[i * size + 8]) setFunc(i, 8, false)
    }
  }
  for (let i = 0; i < 8; i++) {
    if (!isFunc[8 * size + (size - 1 - i)]) setFunc(8, size - 1 - i, false)
  }
  for (let i = 0; i < 7; i++) {
    if (!isFunc[(size - 1 - i) * size + 8]) setFunc(size - 1 - i, 8, false)
  }
  if (version >= 7) {
    let rem = version
    for (let i = 0; i < 12; i++) rem = (rem << 1) ^ ((rem >>> 11) * 0x1f25)
    const verBits = (version << 12) | rem
    for (let i = 0; i < 18; i++) {
      const bit = ((verBits >>> i) & 1) === 1
      const a = Math.floor(i / 3)
      const b = (i % 3) + size - 11
      setFunc(a, b, bit)
      setFunc(b, a, bit)
    }
  }

  return { size, isFunc, modules }
}

function drawFormatBits(modules: Uint8Array, size: number, mask: number): void {
  // Error correction level L = 0b01.
  const data = (0b01 << 3) | mask
  let rem = data
  for (let i = 0; i < 10; i++) rem = (rem << 1) ^ ((rem >>> 9) * 0x537)
  const bits = ((data << 10) | rem) ^ 0x5412

  for (let i = 0; i <= 5; i++) modules[8 * size + i] = (bits >>> i) & 1
  modules[8 * size + 7] = (bits >>> 6) & 1
  modules[8 * size + 8] = (bits >>> 7) & 1
  modules[7 * size + 8] = (bits >>> 8) & 1
  for (let i = 9; i < 15; i++) modules[(14 - i) * size + 8] = (bits >>> i) & 1

  for (let i = 0; i < 8; i++) modules[8 * size + (size - 1 - i)] = (bits >>> i) & 1
  for (let i = 8; i < 15; i++) modules[(size - 15 + i) * size + 8] = (bits >>> i) & 1
  modules[(size - 8) * size + 8] = 1
}

function placeData(modules: Uint8Array, isFunc: Uint8Array, size: number, codewords: Uint8Array): void {
  let bitIdx = 0
  const totalBits = codewords.length * 8
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5
    for (let vert = 0; vert < size; vert++) {
      for (let j = 0; j < 2; j++) {
        const col = right - j
        const upward = ((right + 1) & 2) === 0
        const row = upward ? size - 1 - vert : vert
        const idx = row * size + col
        if (isFunc[idx]) continue
        let bit = 0
        if (bitIdx < totalBits) {
          bit = (codewords[bitIdx >>> 3]! >>> (7 - (bitIdx & 7))) & 1
          bitIdx++
        }
        modules[idx] = bit
      }
    }
  }
}

function applyMask(modules: Uint8Array, isFunc: Uint8Array, size: number, mask: number): Uint8Array {
  const out = new Uint8Array(modules)
  for (let r = 0; r < size; r++) {
    for (let c = 0; c < size; c++) {
      const idx = r * size + c
      if (isFunc[idx]) continue
      let flip = false
      switch (mask) {
        case 0: flip = (r + c) % 2 === 0; break
        case 1: flip = r % 2 === 0; break
        case 2: flip = c % 3 === 0; break
        case 3: flip = (r + c) % 3 === 0; break
        case 4: flip = (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0; break
        case 5: flip = ((r * c) % 2) + ((r * c) % 3) === 0; break
        case 6: flip = (((r * c) % 2) + ((r * c) % 3)) % 2 === 0; break
        case 7: flip = (((r + c) % 2) + ((r * c) % 3)) % 2 === 0; break
      }
      if (flip) out[idx]! ^= 1
    }
  }
  drawFormatBits(out, size, mask)
  return out
}

function penaltyScore(modules: Uint8Array, size: number): number {
  let score = 0
  // N1: 5+ consecutive same-color modules in rows and columns.
  for (let r = 0; r < size; r++) {
    let runColor = -1
    let runLen = 0
    for (let c = 0; c < size; c++) {
      const color = modules[r * size + c]!
      if (color === runColor) {
        runLen++
        if (runLen === 5) score += 3
        else if (runLen > 5) score += 1
      } else {
        runColor = color
        runLen = 1
      }
    }
  }
  for (let c = 0; c < size; c++) {
    let runColor = -1
    let runLen = 0
    for (let r = 0; r < size; r++) {
      const color = modules[r * size + c]!
      if (color === runColor) {
        runLen++
        if (runLen === 5) score += 3
        else if (runLen > 5) score += 1
      } else {
        runColor = color
        runLen = 1
      }
    }
  }
  // N2: 2x2 same-color blocks.
  for (let r = 0; r < size - 1; r++) {
    for (let c = 0; c < size - 1; c++) {
      const v = modules[r * size + c]!
      if (
        v === modules[r * size + c + 1] &&
        v === modules[(r + 1) * size + c] &&
        v === modules[(r + 1) * size + c + 1]
      ) {
        score += 3
      }
    }
  }
  // N3: 1:1:3:1:1 finder-like patterns in rows and columns.
  const matchFinder = (line: (i: number) => number, start: number): boolean =>
    line(start) === 1 &&
    line(start + 1) === 0 &&
    line(start + 2) === 1 &&
    line(start + 3) === 1 &&
    line(start + 4) === 1 &&
    line(start + 5) === 0 &&
    line(start + 6) === 1 &&
    ((start >= 4 &&
      line(start - 1) === 0 &&
      line(start - 2) === 0 &&
      line(start - 3) === 0 &&
      line(start - 4) === 0) ||
      (start + 10 < size &&
        line(start + 7) === 0 &&
        line(start + 8) === 0 &&
        line(start + 9) === 0 &&
        line(start + 10) === 0))
  for (let r = 0; r < size; r++) {
    const row = (i: number) => modules[r * size + i]!
    for (let c = 0; c <= size - 7; c++) {
      if (matchFinder(row, c)) score += 40
    }
  }
  for (let c = 0; c < size; c++) {
    const col = (i: number) => modules[i * size + c]!
    for (let r = 0; r <= size - 7; r++) {
      if (matchFinder(col, r)) score += 40
    }
  }
  // N4: dark ratio deviation from 50%.
  let dark = 0
  for (let i = 0; i < modules.length; i++) dark += modules[i]!
  const k = Math.floor(Math.abs((dark * 20) / modules.length - 10))
  score += k * 10
  return score
}

export function encodeQrMatrix(text: string): QrMatrix {
  const bytes = new TextEncoder().encode(text)
  const version = selectVersion(bytes.length)
  const codewords = buildCodewords(bytes, version)
  const { size, isFunc, modules } = buildFunctionGrid(version)
  placeData(modules, isFunc, size, codewords)

  let bestMask = 0
  let bestModules = applyMask(modules, isFunc, size, 0)
  let bestScore = penaltyScore(bestModules, size)
  for (let mask = 1; mask < 8; mask++) {
    const cand = applyMask(modules, isFunc, size, mask)
    const s = penaltyScore(cand, size)
    if (s < bestScore) {
      bestScore = s
      bestMask = mask
      bestModules = cand
    }
  }
  void bestMask
  return { version, size, modules: bestModules }
}

export function qrSvgPath(matrix: QrMatrix): string {
  const { size, modules } = matrix
  const parts: string[] = []
  for (let r = 0; r < size; r++) {
    let c = 0
    while (c < size) {
      if (modules[r * size + c] !== 1) {
        c++
        continue
      }
      const start = c
      while (c < size && modules[r * size + c] === 1) c++
      parts.push(`M${start},${r}h${c - start}v1h${start - c}z`)
    }
  }
  return parts.join('')
}

/** Test-only helpers exported for ISO/IEC 18004 verification. */
export const __qrTestHelpers = {
  VERSIONS,
  buildCodewords,
  buildFunctionGrid,
  rsRemainder,
}
