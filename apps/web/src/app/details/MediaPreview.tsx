/**
 * Previews for the file kinds that are not text: a bitmap or SVG, a recording,
 * a PDF, and the card that stands in for bytes the panel cannot render.
 *
 * Every one of them renders from a URL rather than a body, which is why they
 * live apart from `FilePreview`: the text path decodes a string, these hand the
 * browser (or the PDF engine) a versioned address.
 */

import { useEffect, useState } from 'react'
import { nativeBridge, nativeCanDownload, nativeOpenFile } from '../../data/native.ts'
import css from './DetailPanel.module.css'

/** What a media preview draws from, and where it goes when drawing fails. */
export interface MediaSource {
  path: string
  /** The inline URL: what `<img>`, `<audio>` and `<video>` read. */
  url: string
  /** The attachment URL, so a failed preview can still be kept. */
  downloadUrl?: string
  /** Absolute path for the host's own viewer, when there is a host. */
  nativePath?: string
}

/** A raster or vector image, with a click to see it at full size. */
export function ImagePreview({ path, url, downloadUrl, nativePath }: MediaSource) {
  const [failed, setFailed] = useState(false)
  const [actualSize, setActualSize] = useState(false)
  useEffect(() => { setFailed(false) }, [url])
  if (failed) {
    return <BinaryFallback path={path} url={downloadUrl ?? url} nativePath={nativePath} reason="图片无法加载" />
  }
  return (
    <div className={css.imageStage} data-file-preview="image">
      <button
        type="button"
        className={css.imageButton}
        data-actual-size={actualSize || undefined}
        aria-label={actualSize ? '适应窗口' : '按原始尺寸查看'}
        onClick={() => { setActualSize(!actualSize) }}
      >
        {/* An SVG renders through <img> on purpose: the document then cannot
            reach this page's DOM, its scripts or its styles. */}
        <img src={url} alt={path} onError={() => { setFailed(true) }} />
      </button>
    </div>
  )
}

/** A recording the browser can play: audio inline, video with mobile controls. */
export function MediaPreview({ path, url, kind, downloadUrl, nativePath }: MediaSource & { kind: 'audio' | 'video' }) {
  const [failed, setFailed] = useState(false)
  useEffect(() => { setFailed(false) }, [url])
  if (failed) {
    return <BinaryFallback path={path} url={downloadUrl ?? url} nativePath={nativePath} reason="无法播放此文件" />
  }
  return (
    <div className={css.mediaStage} data-file-preview={kind}>
      {kind === 'audio'
        ? <audio controls preload="metadata" src={url} onError={() => { setFailed(true) }} />
        : (
          // `playsInline` keeps a phone from forcing the video full screen and
          // leaving the panel behind it.
          <video controls playsInline preload="metadata" src={url} onError={() => { setFailed(true) }} />
        )}
    </div>
  )
}

/**
 * The last resort: a file the panel will not render.
 *
 * It still names the file and offers the bytes, because "I cannot show this
 * here" is not the same as "you may not have it" — and it offers the host's own
 * viewer, which is the only way some formats reach a screen on a phone.
 */
export function BinaryFallback({ path, url, reason, nativePath }: MediaSource & { reason?: string }) {
  const name = path.slice(path.lastIndexOf('/') + 1)
  const dot = name.lastIndexOf('.')
  const extension = dot <= 0 ? '' : name.slice(dot + 1).toUpperCase()
  // A browser downloads on its own; an ArkWeb host needs a registered download
  // delegate or the press is swallowed silently, so the entry is hidden instead.
  const canDownload = nativeBridge() === undefined || nativeCanDownload()
  const openPath = nativePath !== undefined && nativeBridge()?.openFile !== undefined ? nativePath : undefined
  return (
    <div className={css.binaryStage} data-file-preview="binary">
      <p className={css.binaryName} title={path}>{name}</p>
      {extension !== '' && <p className={css.hint}>{extension} 文件</p>}
      {reason !== undefined && <p className={css.hint}>{reason}</p>}
      {canDownload && <a className={css.binaryAction} href={url} download={name}>下载文件</a>}
      {openPath !== undefined && (
        <button type="button" className={css.binaryAction} onClick={() => { nativeOpenFile(openPath) }}>
          系统预览
        </button>
      )}
    </div>
  )
}
