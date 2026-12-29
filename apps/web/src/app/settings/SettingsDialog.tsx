/**
 * Settings dialog: appearance (the three preference cubes), the content font
 * size stepper and the process-display preference. Chrome comes from the copied
 * Modal, the cubes and the stepper keep the source's own class contracts
 * (ui-theme AppearanceRow/FontSizeRow stylesheets).
 */

import { useState } from 'react'
import clsx from 'clsx'
import { nativeBridge, nativeWorkspaceRoot } from '../../data/native.ts'
import {
  getBrowserNotificationPermission,
  requestBrowserNotificationPermission,
  type BrowserNotificationPermission,
} from '../../data/notifications.ts'
import {
  Button,
  IconChevronDownOutlineRegular,
  IconChevronUpOutlineRegular,
  IconDarkOutlineMedium,
  IconFollowsystemOutlineMedium,
  IconLightOutlineMedium,
  Modal,
  SegmentedControl,
} from '../../ui/primitives/index.ts'
import {
  FONT_SIZE_MAX,
  FONT_SIZE_MIN,
  type Preferences,
  type ProcessDisplay,
  type ThemePreference,
} from './preferences.ts'
import appearanceCss from './AppearanceRow.module.css'
import fontSizeCss from './FontSizeRow.module.css'
import { ProviderSettings } from './ProviderSettings.tsx'
import css from './SettingsDialog.module.css'

/** Cube order and icons: Light, Dark, System. */
const CUBES: readonly { id: ThemePreference; label: string; Icon: typeof IconLightOutlineMedium }[] = [
  { id: 'light', label: '浅色', Icon: IconLightOutlineMedium },
  { id: 'dark', label: '深色', Icon: IconDarkOutlineMedium },
  { id: 'system', label: '跟随系统', Icon: IconFollowsystemOutlineMedium },
]

/** Process-display options, in the order the workbench reads them. */
const PROCESS_OPTIONS: readonly { value: ProcessDisplay; label: string }[] = [
  { value: 'concise', label: '简洁' },
  { value: 'standard', label: '标准' },
  { value: 'detailed', label: '详细' },
]

/**
 * Render the settings dialog.
 * @param props.preferences - current preferences.
 * @param props.onChange - apply a preference patch.
 * @param props.onClose - dismiss the dialog.
 * @returns the dialog element tree.
 */
export function SettingsDialog({ cwd, preferences, onChange, onClose, onSaved }: {
  cwd?: string | undefined
  preferences: Preferences
  onChange: (patch: Partial<Preferences>) => void
  onClose: () => void
  /** The model configuration was written; the owner re-reads what depends on it. */
  onSaved?: (() => void) | undefined
}) {
  const [notifPermission, setNotifPermission] = useState<BrowserNotificationPermission>(
    () => getBrowserNotificationPermission(),
  )
  const isArkWeb = nativeBridge() !== undefined
  const permissionText = notifPermission === 'granted'
    ? '浏览器已授权'
    : notifPermission === 'denied'
      ? '已被浏览器禁止（需在地址栏网站权限中手动开启）'
      : notifPermission === 'unsupported'
        ? '当前环境不支持浏览器系统通知'
        : '尚未授权浏览器系统通知'

  return (
    <Modal
      open
      title="设置"
      closeLabel="关闭设置"
      className={css.dialogSize}
      contentClassName={css.dialogContent}
      onClose={onClose}
    >
      <div className={css.sections}>
        {/* 模型配置放在最前面：手机上不配它就什么都干不了，而对话框在窄屏
            上要滚很久才能到底。移动端和桌面共用同一份面板，手机上一律编辑
            用户级 `.minkrc`，保存后服务端热重载。 */}
        <ProviderSettings key={cwd} cwd={cwd} onSaved={onSaved} />

        <section className={appearanceCss.group} aria-label="外观">
          <div className={appearanceCss.title}>外观</div>
          <div className={appearanceCss.cubeRow}>
            {CUBES.map(({ id, label, Icon }) => (
              <button
                key={id}
                type="button"
                className={clsx(appearanceCss.themeCube, preferences.theme === id && appearanceCss.selected)}
                aria-pressed={preferences.theme === id}
                onClick={() => {
                  onChange({ theme: id })
                }}
              >
                <Icon />
                {label}
              </button>
            ))}
          </div>
        </section>

        <section className={fontSizeCss.row} aria-label="正文字号">
          <div className={fontSizeCss.rowText}>
            <div className={fontSizeCss.title}>正文字号</div>
            <div className={fontSizeCss.desc}>会话正文与代码块的基准字号。</div>
          </div>
          <div className={fontSizeCss.control}>
            <div className={fontSizeCss.stepper}>
              <span className={fontSizeCss.value}>{preferences.fontSize}</span>
              <span className={fontSizeCss.arrows}>
                <button
                  type="button"
                  className={fontSizeCss.arrow}
                  aria-label="增大字号"
                  disabled={preferences.fontSize >= FONT_SIZE_MAX}
                  onClick={() => {
                    onChange({ fontSize: preferences.fontSize + 1 })
                  }}
                >
                  <IconChevronUpOutlineRegular size={9} />
                </button>
                <button
                  type="button"
                  className={fontSizeCss.arrow}
                  aria-label="减小字号"
                  disabled={preferences.fontSize <= FONT_SIZE_MIN}
                  onClick={() => {
                    onChange({ fontSize: preferences.fontSize - 1 })
                  }}
                >
                  <IconChevronDownOutlineRegular size={9} />
                </button>
              </span>
            </div>
            <span className={fontSizeCss.unit}>px</span>
          </div>
        </section>

        <section className={css.section} aria-label="过程展示">
          <div className={css.sectionTitle}>过程展示</div>
          <p className={css.sectionDesc}>
            简洁只保留结论；标准折叠过程组；详细默认展开每个工具调用。
          </p>
          <SegmentedControl
            id="mink-process-display"
            label="过程展示"
            options={PROCESS_OPTIONS}
            value={preferences.process}
            onChange={(value) => {
              onChange({ process: value })
            }}
          />
        </section>

        <section className={css.section} aria-label="通知">
          <div className={css.sectionTitle}>通知</div>
          <p className={css.sectionDesc}>
            {isArkWeb
              ? '本机通知由系统通知栏接管；远端设备与后台任务提醒可在此配置。'
              : `对话完成/失败、目标待审核或新配对请求时提醒。${permissionText}。`}
          </p>
          <div className={css.sectionRow}>
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 13 }}>
              <input
                type="checkbox"
                checked={preferences.inAppNotifications}
                onChange={(event) => {
                  onChange({ inAppNotifications: event.target.checked })
                }}
              />
              应用内顶部提示条
            </label>
          </div>
          {!isArkWeb && notifPermission !== 'unsupported' && (
            <div className={css.sectionRow}>
              <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 13 }}>
                <input
                  type="checkbox"
                  checked={preferences.browserNotifications}
                  onChange={(event) => {
                    onChange({ browserNotifications: event.target.checked })
                  }}
                />
                浏览器系统通知
              </label>
              {notifPermission === 'default' && (
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    void requestBrowserNotificationPermission().then((next) => {
                      setNotifPermission(next)
                      if (next === 'granted') onChange({ browserNotifications: true })
                    })
                  }}
                >
                  请求通知权限
                </Button>
              )}
            </div>
          )}
        </section>

        <NativeWorkspaceSection />

      </div>
    </Modal>
  )
}


/**
 * 移动端专属：工作区根目录。
 *
 * 只在 ArkWeb 里渲染（`window.minkNative` 存在）；桌面端整段不出现，
 * 因此不需要构建期分叉。
 */
function NativeWorkspaceSection() {
  const bridge = nativeBridge()
  if (bridge?.openWorkspaceRoot === undefined) return null
  const root = nativeWorkspaceRoot()
  return (
    <>
    <section className={css.section} aria-label="工作区根目录">
      <div className={css.sectionTitle}>工作区根目录</div>
      <p className={css.sectionDesc}>
        新建会话默认落在这里。
      </p>
      <div className={css.sectionRow}>
        <code className={css.pathText}>{root ?? '（读取中）'}</code>
      </div>
    </section>
    <section className={css.section} aria-label="应用设置">
      <div className={css.sectionTitle}>应用设置</div>
      <p className={css.sectionDesc}>
        工作区、模型配置导入与版本信息。
      </p>
      <div className={css.sectionRow}>
        <button type="button" className={css.linkButton} onClick={() => { bridge.openWorkspaceRoot?.() }}>
          打开应用设置
        </button>
      </div>
    </section>
    </>
  )
}
