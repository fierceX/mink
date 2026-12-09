/**
 * The PDF page of the file workbench.
 *
 * Loaded through `React.lazy`: the viewer and the PDFium WebAssembly engine
 * behind it are several megabytes, and a session that never opens a PDF must
 * not pay for them. The chunk is split in `vite.config.ts` so it is fetched
 * once, from the binary that serves the page, never from a CDN.
 */

import { Component, useState, type ErrorInfo, type ReactNode } from 'react'
import { PDFViewer } from '@embedpdf/viewer-react'
import { usePreferences } from '../settings/preferences.ts'
import css from './DetailPanel.module.css'

/** Catches an engine that fails to start (an old WebView, a broken worker). */
class ViewerBoundary extends Component<{ onFail: () => void; children: ReactNode }, { failed: boolean }> {
  override state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  override componentDidCatch(error: Error, info: ErrorInfo) {
    console.warn('PDF viewer failed', error, info.componentStack)
    this.props.onFail()
  }

  override render() {
    return this.state.failed ? null : this.props.children
  }
}

export interface PdfPreviewProps {
  path: string
  url: string
  /** Shown when the engine cannot start: the way out is the native app. */
  fallback?: ReactNode
}

export default function PdfPreview({ url, fallback }: PdfPreviewProps) {
  const [failed, setFailed] = useState(false)
  // The viewer reads the same preference the rest of the workbench does, so a
  // dark page does not sit next to a white document.
  const { preferences } = usePreferences()
  if (failed) return <>{fallback}</>
  return (
    <div className={css.pdfStage} data-file-preview="pdf">
      <ViewerBoundary onFail={() => { setFailed(true) }}>
        <PDFViewer
          src={url}
          theme={preferences.theme}
          // A preview reads: every feature that changes the document is off,
          // while zooming, paging, search, the outline and text selection stay.
          readOnly
          style={{ width: '100%', height: '100%' }}
        />
      </ViewerBoundary>
    </div>
  )
}
