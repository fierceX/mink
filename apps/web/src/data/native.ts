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
