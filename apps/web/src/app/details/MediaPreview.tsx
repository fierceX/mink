/**
 * Previews for the file kinds that are not text: a bitmap or SVG, a recording,
 * a PDF, and the card that stands in for bytes the panel cannot render.
 *
 * Every one of them renders from a URL rather than a body, which is why they
 * live apart from `FilePreview`: the text path decodes a string, these hand the
 * browser (or the PDF engine) a versioned address.
 */

import { useEffect, useState } from 'react'
import css from './DetailPanel.module.css'

/** A raster or vector image, with a click to see it at full size. */
export function ImagePreview({ path, url }: { path: string; url: string }) {
  const [failed, setFailed] = useState(false)
  const [actualSize, setActualSize] = useState(false)
  useEffect(() => { setFailed(false) }, [url])
  if (failed) {
    return <BinaryFallback path={path} url={url} reason="图片无法加载" />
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
export function MediaPreview({ path, url, kind }: { path: string; url: string; kind: 'audio' | 'video' }) {
  const [failed, setFailed] = useState(false)
  useEffect(() => { setFailed(false) }, [url])
  if (failed) {
    return <BinaryFallback path={path} url={url} reason="无法播放此文件" />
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
 * here" is not the same as "you may not have it".
 */
export function BinaryFallback({ path, url, reason }: { path: string; url: string; reason?: string }) {
  const name = path.slice(path.lastIndexOf('/') + 1)
  const dot = name.lastIndexOf('.')
  const extension = dot <= 0 ? '' : name.slice(dot + 1).toUpperCase()
  return (
    <div className={css.binaryStage} data-file-preview="binary">
      <p className={css.binaryName} title={path}>{name}</p>
      {extension !== '' && <p className={css.hint}>{extension} 文件</p>}
      {reason !== undefined && <p className={css.hint}>{reason}</p>}
      <a className={css.binaryDownload} href={url} download={name}>下载文件</a>
    </div>
  )
}
