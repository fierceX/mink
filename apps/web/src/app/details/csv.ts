/**
 * CSV reading for the file preview.
 *
 * The preview must never build an unbounded DOM from a file the reader merely
 * opened, so the reader is capped on both axes and reports whether it cut
 * anything. Parsing follows RFC 4180's quoting rules (quoted fields may carry
 * separators, newlines and doubled quotes); anything else is taken literally.
 */

/** Data rows rendered at most; a larger export is cut and says so. */
export const CSV_MAX_ROWS = 500

/** Columns rendered at most; extra columns in a row are dropped and reported. */
export const CSV_MAX_COLUMNS = 40

export interface CsvTable {
  /** The first record, or an empty list when the text holds no record. */
  header: string[]
  /** Every record after the header. */
  rows: string[][]
  /** Whether rows or columns were dropped to stay inside the caps. */
  truncated: boolean
}

/** Whether a path names a CSV document the preview should tabulate. */
export function isCsvPath(path: string): boolean {
  return /\.csv$/i.test(path)
}

/** Whether a path names an HTML document the preview should frame. */
export function isHtmlPath(path: string): boolean {
  return /\.(?:html?|xhtml)$/i.test(path)
}

/**
 * Read CSV text into a header plus rows.
 * @param text - the file's text, verbatim.
 * @param maxRows - data rows to keep (the header does not count).
 * @param maxColumns - fields to keep per record.
 * @returns the table and whether a cap cut anything.
 */
export function parseCsv(text: string, maxRows = CSV_MAX_ROWS, maxColumns = CSV_MAX_COLUMNS): CsvTable {
  const input = text.startsWith('\uFEFF') ? text.slice(1) : text
  const records: string[][] = []
  let record: string[] = []
  let field = ''
  let quoted = false
  let droppedColumns = false
  let cut = false

  const endField = (): void => {
    if (record.length >= maxColumns) {
      droppedColumns = true
      field = ''
      return
    }
    record.push(field)
    field = ''
  }
  const endRecord = (): boolean => {
    // A blank line carries no record; keeping it would render an empty row.
    if (record.length === 0 && field === '') return true
    endField()
    if (records.length > maxRows) {
      cut = true
      return false
    }
    records.push(record)
    record = []
    return true
  }

  for (let index = 0; index < input.length; index += 1) {
    const char = input[index]
    if (quoted) {
      if (char !== '"') {
        field += char
      } else if (input[index + 1] === '"') {
        field += '"'
        index += 1
      } else {
        quoted = false
      }
      continue
    }
    if (char === '"' && field === '') {
      quoted = true
      continue
    }
    if (char === ',') {
      endField()
      continue
    }
    if (char === '\n' || char === '\r') {
      if (char === '\r' && input[index + 1] === '\n') index += 1
      if (!endRecord()) break
      continue
    }
    field += char
  }
  // The last record has no terminator; an unterminated quote still ends here.
  if (!cut && (record.length > 0 || field !== '')) endRecord()

  const [header = [], ...rows] = records
  return { header, rows, truncated: cut || droppedColumns }
}
