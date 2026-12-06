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
   * 把 Web 的主题选择（已解析成明暗）交给宿主，原生页面据此切换色彩模式。
   * 桌面浏览器没有这个桥，调用方按存在性判断。
   */
  setThemeMode?: (dark: boolean) => void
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
