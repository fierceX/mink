import { describe, expect, it } from 'vitest'
import { CSV_MAX_COLUMNS, CSV_MAX_ROWS, isCsvPath, isHtmlPath, parseCsv } from './csv.ts'

describe('csv preview', () => {
  it('reads a header and its rows', () => {
    expect(parseCsv('name,count\nalpha,1\nbeta,2\n')).toEqual({
      header: ['name', 'count'],
      rows: [['alpha', '1'], ['beta', '2']],
      truncated: false,
    })
  })

  it('keeps separators, newlines and doubled quotes inside a quoted field', () => {
    const table = parseCsv('name,note\n"a,b","line1\nline2 ""quoted"""\n')
    expect(table.header).toEqual(['name', 'note'])
    expect(table.rows).toEqual([['a,b', 'line1\nline2 "quoted"']])
  })

  it('accepts CRLF line ends and drops blank lines', () => {
    expect(parseCsv('a,b\r\n1,2\r\n\r\n3,4').rows).toEqual([['1', '2'], ['3', '4']])
  })

  it('keeps a final record that has no terminator', () => {
    expect(parseCsv('a\n1').rows).toEqual([['1']])
  })

  it('reports nothing for an empty document', () => {
    expect(parseCsv('')).toEqual({ header: [], rows: [], truncated: false })
  })

  it('caps rows and columns and says so', () => {
    const rows = Array.from({ length: CSV_MAX_ROWS + 5 }, (_, index) => `r${index}`).join('\n')
    const table = parseCsv(`h\n${rows}\n`)
    expect(table.rows).toHaveLength(CSV_MAX_ROWS)
    expect(table.truncated).toBe(true)

    const wide = parseCsv(`h\n${Array.from({ length: CSV_MAX_COLUMNS + 3 }, (_, index) => index).join(',')}\n`)
    expect(wide.rows[0]).toHaveLength(CSV_MAX_COLUMNS)
    expect(wide.truncated).toBe(true)
  })

  it('strips leading UTF-8 BOM from CSV header', () => {
    expect(parseCsv('\uFEFFname,count\nalpha,1\n')).toEqual({
      header: ['name', 'count'],
      rows: [['alpha', '1']],
      truncated: false,
    })
  })

  it('recognises the document kinds by extension', () => {
    expect(isCsvPath('data/Export.CSV')).toBe(true)
    expect(isCsvPath('data/export.tsv')).toBe(false)
    expect(isHtmlPath('page.html')).toBe(true)
    expect(isHtmlPath('page.htm')).toBe(true)
    expect(isHtmlPath('page.md')).toBe(false)
  })
})
