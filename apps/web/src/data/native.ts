/**
 * 原生桥接（仅 ArkWeb 注入）。
 *
 * 移动端宿主通过 `javaScriptProxy` 往页面注入 `window.minkNative`；桌面
 * 浏览器里它不存在，所以所有入口都要**按存在性条件渲染**，而不是靠构建
 * 开关分叉两套界面。
 */
export interface MinkNativeBridge {
  /** 当前工作区根（绝对路径）。 */
  getWorkspaceRoot?: () => string
  /** 打开原生「应用设置」页（工作区、配置导入与版本）。 */
  openWorkspaceRoot?: () => void
  /** Web 没有可处理的返回时退出应用。 */
  closeApp?: () => void
  /** 打开原生的文件浏览页；`path` 为当前浏览的目录。 */
  openWorkspaceFiles?: (path?: string) => void
  /** 系统预览一个沙箱内文件；返回是否已发起（路径越界时为 false）。 */
  openFile?: (path: string) => boolean
  /** 把沙箱内文件分享到其他应用；返回是否已发起。 */
  shareFile?: (path: string) => boolean
  /**
   * 把外链交给系统浏览器；返回是否已发起。
   *
   * 宿主没开 `onWindowNew`，`target="_blank"` / `window.open` 会被 ArkWeb
   * 静默吞掉，所以外链得由宿主拉起。非 http(s) 或宿主拒绝时返回 false，
   * 调用方据此回退到 `window.open`。
   */
  openUrl?: (url: string) => boolean
  /**
   * 宿主是否接得住下载。
   *
   * 没有下载委托时 ArkWeb 同样静默吞掉 `Content-Disposition: attachment`
   * 的点击，所以按钮要按能力门控，而不是按「有没有原生桥」门控。
   */
  canDownload?: () => boolean
  /**
   * 把 Web 的主题**偏好**交给宿主，原生页面据此切换色彩模式。
   *
   * 传原始偏好而不是解析后的明暗：`'system'` 时宿主保持 `COLOR_MODE_NOT_SET`
   * （跟随系统），只有显式选 `light` / `dark` 才钉死原生色系 —— 原生一钉死，
   * 系统后续切换就再也传不进 WebView。桌面浏览器没有这个桥，调用方按存在性判断。
   */
  setThemeMode?: (mode: 'light' | 'dark' | 'system') => void
  /**
   * 把一段纯文本交给系统分享面板；返回是否已发起。
   *
   * 超长（分享数据走 IPC，上限 200 KB）或宿主拒绝时返回 false，调用方回退到复制。
   */
  shareText?: (text: string) => boolean
  /**
   * 告诉宿主“有没有会话在跑”：前台跑长任务时保持屏幕常亮。
   *
   * 开关在原生设置页（默认关）；宿主在页面不可见时一律释放，所以这里不配对
   * 调 `false` 也不会把常亮留在后台。
   */
  setKeepScreenOn?: (on: boolean) => void
  /**
   * 启动宿主扫码（鸿蒙 Scan Kit）。同步返回是否已拉起扫码界面；结果通过
   * `takeScanResult()` 轮询读取（ArkWeb 的 asyncMethodList 不等待返回的 Promise）。
   */
  scanQrCode?: () => boolean
  /** 读取扫码状态：`pending` / `ok:<邀请串>` / `empty`（取消或失败）。 */
  takeScanResult?: () => string
}

/** 取原生桥；不在 ArkWeb 里时返回 `undefined`。 */
export function nativeBridge(): MinkNativeBridge | undefined {
  if (typeof window === 'undefined') return undefined
  const bridge = (window as { minkNative?: MinkNativeBridge }).minkNative
  if (bridge === undefined || bridge === null) return undefined
  return bridge
}

/** 当前工作区根；没有原生宿主时返回 `undefined`。 */
export function nativeWorkspaceRoot(): string | undefined {
  const root = nativeBridge()?.getWorkspaceRoot?.()
  return typeof root === 'string' && root !== '' ? root : undefined
}

/** 请求系统预览；桌面（无桥）返回 false。 */
export function nativeOpenFile(path: string): boolean {
  return nativeBridge()?.openFile?.(path) === true
}

/** 请求系统分享；桌面（无桥）返回 false。 */
export function nativeShareFile(path: string): boolean {
  return nativeBridge()?.shareFile?.(path) === true
}

/** 请求系统分享一段纯文本（备忘录 / 微信 …）；桌面（无桥）返回 false。 */
export function nativeShareText(text: string): boolean {
  return nativeBridge()?.shareText?.(text) === true
}

/** 告诉宿主有没有会话在跑（防熄屏）；桌面（无桥）什么都不做。 */
export function nativeSetKeepScreenOn(on: boolean): void {
  nativeBridge()?.setKeepScreenOn?.(on)
}

/** 请求宿主用系统浏览器打开外链；桌面（无桥）或宿主拒绝时返回 false。 */
export function nativeOpenUrl(url: string): boolean {
  return nativeBridge()?.openUrl?.(url) === true
}

function isHttpUrl(raw: string): boolean {
  try {
    const parsed = new URL(raw)
    return parsed.protocol === 'http:' || parsed.protocol === 'https:'
  } catch {
    return false
  }
}

/**
 * 外链的唯一导航策略：只允许 http(s) 协议；先交给原生宿主，它拒绝（或桌面
 * 无桥）才走 `window.open`。ArkWeb 没开 `onWindowNew`，`window.open` 在那里
 * 会被静默吞掉，所以聊天正文、联网来源卡片、详情面板（文件预览 / 计划 / 子
 * 代理输出）必须走同一条路。
 */
export function openExternalUrl(href: string): void {
  if (!isHttpUrl(href)) return
  if (nativeOpenUrl(href)) return
  window.open(href, '_blank', 'noopener,noreferrer')
}

/** 宿主能否承接下载；桌面浏览器（无桥）返回 false，交给浏览器自己的下载。 */
export function nativeCanDownload(): boolean {
  return nativeBridge()?.canDownload?.() === true
}

/** 宿主是否提供扫码能力（如鸿蒙 Scan Kit）；桌面无桥返回 false。 */
export function nativeCanScanQrCode(): boolean {
  const bridge = nativeBridge()
  return typeof bridge?.scanQrCode === 'function' && typeof bridge.takeScanResult === 'function'
}

const SCAN_POLL_MS = 120
const SCAN_TIMEOUT_MS = 10 * 60_000

/** 调起宿主扫码并轮询结果，返回识别结果（取消/不可用/已中止返回 null）。 */
export async function nativeScanQrCode(signal?: AbortSignal): Promise<string | null> {
  if (signal?.aborted) return null
  const bridge = nativeBridge()
  // 必须保留 bridge 作为 receiver：ArkWeb 注入的方法在脱离对象调用时会抛
  // "non-injected object"，根本不会进入原生实现。
  if (typeof bridge?.scanQrCode !== 'function' || typeof bridge.takeScanResult !== 'function') {
    return null
  }
  if (bridge.scanQrCode() !== true) return null
  const deadline = Date.now() + SCAN_TIMEOUT_MS
  while (!signal?.aborted && Date.now() < deadline) {
    const raw = bridge.takeScanResult()
    if (raw === 'pending') {
      await new Promise<void>((resolve) => {
        if (signal === undefined) {
          window.setTimeout(resolve, SCAN_POLL_MS)
          return
        }
        const timer = window.setTimeout(() => {
          signal.removeEventListener('abort', onAbort)
          resolve()
        }, SCAN_POLL_MS)
        const onAbort = () => {
          window.clearTimeout(timer)
          resolve()
        }
        signal.addEventListener('abort', onAbort, { once: true })
      })
      continue
    }
    if (typeof raw === 'string' && raw.startsWith('ok:')) {
      const value = raw.slice(3).trim()
      return value !== '' ? value : null
    }
    return null
  }
  return null
}
