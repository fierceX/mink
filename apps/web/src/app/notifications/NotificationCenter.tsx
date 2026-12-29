import clsx from 'clsx'
import { Button, Modal, Tag } from '../../ui/primitives/index.ts'
import {
  notificationKindLabel,
  type BrowserNotificationPermission,
  type NotificationEvent,
  type NotificationKind,
} from '../../data/notifications.ts'
import { nativeBridge } from '../../data/native.ts'
import css from './NotificationCenter.module.css'

export function NotificationBellIcon({ size = 16, className }: { size?: number; className?: string }) {
  return (
    <svg
      width={size}
      height={size}
      className={className}
      viewBox="0 0 16 16"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
      strokeWidth={1.1}
    >
      <path
        d="M8 2C5.6 2 4 3.7 4 6V8.6L2.8 10.6C2.6 10.9 2.8 11.3 3.2 11.3H12.8C13.2 11.3 13.4 10.9 13.2 10.6L12 8.6V6C12 3.7 10.4 2 8 2Z"
        stroke="currentColor"
        strokeLinejoin="round"
      />
      <path
        d="M6.4 12.6C6.7 13.4 7.3 13.9 8 13.9C8.7 13.9 9.3 13.4 9.6 12.6"
        stroke="currentColor"
        strokeLinecap="round"
      />
    </svg>
  )
}

export function NotificationBellBadge({ count, size = 16 }: { count: number; size?: number }) {
  return (
    <span className={css.bellWrap}>
      <NotificationBellIcon size={size} />
      {count > 0 && (
        <span className={css.badge} aria-hidden="true">
          {count > 99 ? '99+' : count}
        </span>
      )}
    </span>
  )
}

function formatRelativeTime(ts: number): string {
  const diffSec = Math.max(0, Math.floor((Date.now() - ts) / 1000))
  if (diffSec < 60) return '刚刚'
  const diffMin = Math.floor(diffSec / 60)
  if (diffMin < 60) return `${diffMin} 分钟前`
  const diffHour = Math.floor(diffMin / 60)
  if (diffHour < 24) return `${diffHour} 小时前`
  return `${Math.floor(diffHour / 24)} 天前`
}

function kindTone(kind: NotificationKind): 'success' | 'danger' | 'outline' | 'quiet' {
  switch (kind) {
    case 'turn_completed':
    case 'goal_completed':
      return 'success'
    case 'turn_failed':
    case 'goal_failed':
      return 'danger'
    case 'goal_needs_review':
    case 'peer_pair_pending':
      return 'outline'
  }
}

export function NotificationCenterModal({
  open,
  items,
  unreadCount,
  isUnread,
  permission,
  onRequestPermission,
  onSelect,
  onMarkAllRead,
  onClearAll,
  onClose,
}: {
  open: boolean
  items: readonly NotificationEvent[]
  unreadCount: number
  isUnread: (id: string) => boolean
  permission: BrowserNotificationPermission
  onRequestPermission: () => void
  onSelect: (event: NotificationEvent) => void
  onMarkAllRead: () => void
  onClearAll: () => void
  onClose: () => void
}) {
  if (!open) return null
  const showPermissionPrompt = nativeBridge() === undefined && permission === 'default'

  return (
    <Modal
      open
      title={unreadCount > 0 ? `通知（${unreadCount} 未读）` : '通知'}
      closeLabel="关闭通知"
      className={css.modalSize}
      onClose={onClose}
    >
      <div className={css.toolbar}>
        <span className={css.time}>汇集本机与已配对设备的任务提醒</span>
        <div className={css.toolbarActions}>
          <Button size="sm" variant="ghost" disabled={unreadCount === 0} onClick={onMarkAllRead}>
            全部已读
          </Button>
          <Button size="sm" variant="ghost" disabled={items.length === 0} onClick={onClearAll}>
            清空
          </Button>
        </div>
      </div>

      {showPermissionPrompt && (
        <div className={css.permBanner}>
          <span>开启浏览器系统通知，后台也能收到本机和远端设备提醒。</span>
          <Button size="sm" variant="outline" onClick={onRequestPermission}>
            开启通知
          </Button>
        </div>
      )}

      {items.length === 0
        ? <p className={css.empty}>暂无通知</p>
        : (
          <ul className={css.list} aria-label="通知列表">
            {items.map((item) => {
              const unread = isUnread(item.id)
              const sourceLabel = item.source_peer_name !== undefined && item.source_peer_name !== ''
                ? item.source_peer_name
                : '本机'
              return (
                <li key={item.id}>
                  <button
                    type="button"
                    className={clsx(css.item, unread && css.itemUnread)}
                    onClick={() => { onSelect(item) }}
                  >
                    <span className={css.itemHead}>
                      {unread && <span className={css.unreadDot} aria-label="未读" />}
                      <span className={css.title}>{item.title}</span>
                      <span className={css.time}>{formatRelativeTime(item.ts)}</span>
                    </span>
                    <p className={css.body}>{item.body}</p>
                    <span className={css.meta}>
                      <Tag tone={kindTone(item.kind)}>{notificationKindLabel(item.kind)}</Tag>
                      <Tag tone="quiet">{sourceLabel}</Tag>
                    </span>
                  </button>
                </li>
              )
            })}
          </ul>
        )}
    </Modal>
  )
}
