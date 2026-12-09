/**
 * What the file panel can do with one path, decided by its extension alone.
 *
 * The classifier sits apart from the panel because the loader and the renderer
 * have to agree: a PDF must never be read as text (it is bytes), and a text
 * file must never be handed to an `<img>`. Two copies of that rule is how the
 * panel would end up fetching one thing and drawing another.
 */

import { isCsvPath, isHtmlPath } from './csv.ts'
import { MARKDOWN_PATTERN } from './goalFormatting.ts'

export type FilePreviewKind =
  | 'markdown'
  | 'csv'
  | 'html'
  | 'code'
  | 'text'
  | 'image'
  | 'audio'
  | 'video'
  | 'pdf'
  | 'binary'

const IMAGE_EXTENSIONS = new Set(['png', 'jpg', 'jpeg', 'webp', 'gif', 'bmp', 'ico', 'avif', 'svg'])
const AUDIO_EXTENSIONS = new Set(['mp3', 'wav', 'ogg', 'm4a', 'aac', 'flac'])
const VIDEO_EXTENSIONS = new Set(['mp4', 'webm', 'mov', 'm4v'])
/** Binary formats the panel cannot render but the reader may want to save. */
const BINARY_EXTENSIONS = new Set([
  'docx', 'xlsx', 'pptx', 'doc', 'xls', 'ppt', 'odt', 'ods', 'odp',
  'zip', 'gz', 'tgz', 'bz2', 'xz', '7z', 'rar', 'tar',
  'bin', 'exe', 'dmg', 'pkg', 'so', 'dylib', 'dll', 'o', 'a', 'class', 'jar',
  'ttf', 'otf', 'woff', 'woff2', 'eot',
  'db', 'sqlite', 'sqlite3', 'pdf.bin',
  'psd', 'ai', 'sketch', 'fig',
])

/** Languages the highlighter knows; anything else still renders as plain text. */
const CODE_EXTENSIONS = new Set([
  'rs', 'ts', 'tsx', 'js', 'mjs', 'cjs', 'jsx', 'py', 'rb', 'go', 'java', 'kt', 'kts',
  'c', 'h', 'cc', 'cpp', 'hpp', 'hh', 'cs', 'swift', 'm', 'mm', 'php', 'pl', 'lua',
  'r', 'scala', 'sh', 'bash', 'zsh', 'fish', 'ps1', 'bat', 'cmd', 'sql',
  'json', 'jsonl', 'ndjson', 'yaml', 'yml', 'toml', 'ini', 'cfg', 'conf', 'env',
  'xml', 'xhtml', 'css', 'scss', 'sass', 'less', 'vue', 'svelte', 'graphql', 'gql',
  'proto', 'diff', 'patch', 'dockerfile', 'lock',
])

/** The lowercased extension, without the dot; empty when there is none. */
export function fileExtension(path: string): string {
  const name = path.slice(path.lastIndexOf('/') + 1)
  const dot = name.lastIndexOf('.')
  return dot <= 0 ? '' : name.slice(dot + 1).toLowerCase()
}

/**
 * Which preview a path gets.
 *
 * A directory never reaches here — the panel decides listing versus file by the
 * trailing slash — so an unknown extension means an unknown binary.
 */
export function classifyFile(path: string): FilePreviewKind {
  const ext = fileExtension(path)
  if (ext === '') return 'text'
  if (ext === 'md' || ext === 'markdown' || MARKDOWN_PATTERN.test(path)) return 'markdown'
  if (ext === 'pdf') return 'pdf'
  if (IMAGE_EXTENSIONS.has(ext)) return 'image'
  if (AUDIO_EXTENSIONS.has(ext)) return 'audio'
  if (VIDEO_EXTENSIONS.has(ext)) return 'video'
  if (isCsvPath(path)) return 'csv'
  if (isHtmlPath(path)) return 'html'
  if (CODE_EXTENSIONS.has(ext)) return 'code'
  if (BINARY_EXTENSIONS.has(ext)) return 'binary'
  // Text-ish or unknown and small: the reader would rather see the bytes than
  // a download prompt, and the server still refuses what is not readable.
  return 'text'
}

/** Whether the panel reads this kind as text (and so caches its content). */
export function isTextKind(kind: FilePreviewKind): boolean {
  return kind === 'markdown' || kind === 'csv' || kind === 'html' || kind === 'code' || kind === 'text'
}

/** Whether the panel renders this kind from a URL instead of a body. */
export function isMediaKind(kind: FilePreviewKind): boolean {
  return kind === 'image' || kind === 'audio' || kind === 'video' || kind === 'pdf'
}

/** A size a person can read at a glance. */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`
  return `${(bytes / 1024 / 1024 / 1024).toFixed(1)} GB`
}
