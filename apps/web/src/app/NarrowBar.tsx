/**
 * Narrow-frame top bar: on a phone the sidebar is a drawer, so the way into it
 * has to live outside the sidebar and outside the conversation — the empty state
 * has no header of its own. The bar carries the drawer button, the brand and the
 * settings entry, mirroring the legacy workbench's phone top bar.
 */

import { IconPanelLeftOutlineRegular, IconSettingsOutlineRegular } from '../ui/primitives/index.ts'
import { MinkMark } from './brand/MinkMark.tsx'
import { NotificationBellBadge } from './notifications/NotificationCenter.tsx'
import { PeerNarrowEntry } from './PeerSwitcher.tsx'
import css from './NarrowBar.module.css'

/**
 * Render the phone top bar.
 * @param props.loading - the catalog has not answered yet; the empty state below
 *   stays hidden until it does, so the brand waits with it instead of appearing
 *   on its own and leaving the centre to pop in later.
 * @param props.onOpenSidebar - draw the sidebar out.
 * @param props.onOpenSettings - open the settings dialog.
 * @returns the bar element tree.
 */
export function NarrowBar({ loading = false, unreadNotifications = 0, onOpenSidebar, onOpenNotifications, onOpenSettings }: {
  /** The catalog has not answered yet (mirrors the empty state's own gate). */
  loading?: boolean
  unreadNotifications?: number
  onOpenSidebar: () => void
  onOpenNotifications?: (() => void) | undefined
  onOpenSettings: () => void
}) {
  // `visibility` rather than not rendering: the span keeps its width, so the
  // drawer and settings buttons never move when the mark appears.
  const pending = loading ? { visibility: 'hidden' as const } : undefined
  return (
    <div className={css.bar} data-narrow-bar>
      <button type="button" className={css.action} aria-label="展开侧栏" onClick={onOpenSidebar}>
        <IconPanelLeftOutlineRegular size={16} />
      </button>
      <span className={css.brand} style={pending} data-narrow-brand>
        <MinkMark size={20} />
      </span>
      <PeerNarrowEntry />
      {onOpenNotifications !== undefined && (
        <button
          type="button"
          className={css.action}
          aria-label={unreadNotifications > 0 ? `通知（${unreadNotifications} 未读）` : '通知'}
          onClick={onOpenNotifications}
        >
          <NotificationBellBadge count={unreadNotifications} size={16} />
        </button>
      )}
      <button type="button" className={css.action} aria-label="设置" onClick={onOpenSettings}>
        <IconSettingsOutlineRegular size={16} />
      </button>
    </div>
  )
}
