import { useRef, useState } from 'react'
import type { ReactNode } from 'react'
import clsx from 'clsx'
import {
  IconChevronDownOutlineRegular,
  IconSettingsOutlineRegular,
  IconWarningOutlineRegular,
  Menu,
  MenuItemButton,
  Tooltip,
  type MenuEntry,
} from '../ui/primitives/index.ts'
import { usePeerUi, type PeerUiValue } from './peerUi.tsx'
import './peer-switcher.css'

function MonitorIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="3" y="4" width="18" height="12" rx="2" />
      <path d="M8 20h8M12 16v4" />
    </svg>
  )
}

function DevicesIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M12 17H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v2M9 17v4m-4 0h7" />
      <rect x="15" y="10" width="7" height="12" rx="1.5" />
    </svg>
  )
}

interface PeerMenuProps {
  ui: PeerUiValue
  open: boolean
  setOpen: (open: boolean) => void
  side: 'top' | 'right' | 'bottom'
  align: 'start' | 'end'
  anchor: ReactNode
  anchorClassName: string
  onOpenDialog: () => void
}

function PeerMenuList({ ui, open, setOpen, side, align, anchor, anchorClassName, onOpenDialog }: PeerMenuProps) {
  const inventory = ui.inventory
  if (inventory === undefined) return <>{anchor}</>
  const { settings: s } = inventory
  const pending = inventory.pending ?? undefined
  const current = ui.targetPeer
  const status = ui.connection

  const items: MenuEntry[] = [
    { type: 'label', id: 'peer-label', text: '工作设备' },
    {
      id: 'local',
      icon: <MonitorIcon size={14} />,
      label: '本机',
      disabled: ui.switching,
    },
    ...Object.entries(s.peers).map(([id, peer]) => {
      const lanReachable = current !== id && Boolean(inventory.near[id])
      return {
        id,
        icon: <DevicesIcon size={14} />,
        disabled: ui.switching,
        label: (
          <span className="peer-menu-row">
            <span className="peer-menu-name">{peer.alias}</span>
            {current === id ? (
              <span className={clsx('peer-menu-meta', `tone-${status.tone}`)}>
                {(status.tone === 'lan' || status.tone === 'relay') && (
                  <i className="peer-dot" data-tone={status.tone} aria-hidden="true" />
                )}
                {status.label}
              </span>
            ) : lanReachable ? (
              <span className="peer-menu-meta tone-lan">
                <i className="peer-dot" data-tone="lan" aria-hidden="true" />
                局域网可达
              </span>
            ) : null}
          </span>
        ),
      }
    }),
  ]

  if (current !== null && !s.peers[current]) {
    items.push({
      id: current,
      icon: <DevicesIcon size={14} />,
      disabled: true,
      label: (
        <span className="peer-menu-row">
          <span className="peer-menu-name">已解除配对</span>
        </span>
      ),
    })
  }

  if (pending !== undefined) {
    items.push({
      id: 'pending',
      icon: <IconWarningOutlineRegular size={14} />,
      disabled: ui.switching,
      label: '待确认配对',
    })
  }

  items.push({ type: 'separator', id: 'peer-separator' })

  const handleSelect = (id: string): void => {
    if (id === 'pending') {
      setOpen(false)
      onOpenDialog()
      return
    }
    const targetId = id === 'local' ? null : id
    if (targetId === ui.targetPeer) {
      setOpen(false)
      return
    }
    // Keep the menu open while the switch is in flight: success replaces the
    // page, while a failure shows its reason inline.
    void ui.switchDevice(id === 'local' ? '' : id)
  }

  return (
    <Menu
      open={open}
      onClose={() => {
        setOpen(false)
      }}
      autoFocus={false}
      portal
      side={side}
      align={align}
      items={items}
      selectedId={current ?? 'local'}
      onSelect={handleSelect}
      className={anchorClassName}
      listClassName="peer-menu"
      anchor={anchor}
    >
      <div className="peer-menu-status">
        <span>允许被控</span>
        <span className={clsx('peer-menu-status-value', s.enabled && s.allow_incoming && 'is-on')}>
          {!s.enabled ? '未启用' : s.allow_incoming ? '已开启' : '未开启'}
        </span>
      </div>
      {ui.switching && (
        <div className="peer-menu-status" role="status">
          正在切换设备…
        </div>
      )}
      {ui.switchError !== '' && (
        <div className="peer-menu-error" role="alert">
          {ui.switchError}
        </div>
      )}
      <MenuItemButton
        icon={<DevicesIcon size={14} />}
        onSelect={() => {
          setOpen(false)
          ui.openRelayView(ui.targetPeer)
        }}
      >
        中继管理…
      </MenuItemButton>
      <MenuItemButton
        icon={<IconSettingsOutlineRegular size={14} />}
        onSelect={() => {
          setOpen(false)
          onOpenDialog()
        }}
      >
        设备互控设置…
      </MenuItemButton>
    </Menu>
  )
}

function usePeerMenu(ui: PeerUiValue | null) {
  const [open, setOpen] = useState(false)
  const toggle = (): void => {
    if (open) {
      setOpen(false)
      return
    }
    ui?.clearSwitchError()
    void ui?.refreshInventory()
    setOpen(true)
  }
  return { open, setOpen, toggle }
}

function peerBadge(ui: PeerUiValue): 'pending' | 'incoming' | undefined {
  const inventory = ui.inventory
  if (inventory === undefined) return undefined
  if (inventory.pending != null) return 'pending'
  if (inventory.settings.enabled && inventory.settings.allow_incoming) return 'incoming'
  return undefined
}

/**
 * Sidebar footer switcher: a full row while expanded, a 36px icon while the
 * sidebar is collapsed into its rail. The drawer reuses the expanded form.
 */
export function PeerSidebarEntry({ rail = false }: { rail?: boolean }) {
  const ui = usePeerUi()
  const { open, setOpen, toggle } = usePeerMenu(ui)
  const triggerRef = useRef<HTMLButtonElement>(null)
  if (ui === null || ui.inventory === undefined) return null

  const remote = ui.targetPeer !== null
  const badge = peerBadge(ui)
  const status = ui.connection
  const pending = ui.inventory.pending != null
  const tooltipLabel = remote
    ? `${ui.targetAlias} · ${status.label}`
    : pending
      ? '本机 · 待确认配对'
      : badge === 'incoming'
        ? '本机 · 允许被控'
        : '本机'

  const button = (
    <button
      ref={triggerRef}
      type="button"
      className={clsx('peer-trigger', rail && 'is-rail')}
      aria-label="设备互控"
      aria-haspopup="menu"
      aria-expanded={open}
      title={rail ? undefined : tooltipLabel}
      onClick={toggle}
    >
      <span className="peer-trigger-icon">
        {remote ? <DevicesIcon /> : <MonitorIcon />}
        <span className="peer-badge" data-badge={badge} aria-hidden="true" />
      </span>
      {!rail && (
        <>
          <span className="peer-trigger-text">
            <span className="peer-trigger-name">{remote ? ui.targetAlias : '本机'}</span>
            {remote && (
              <span className={clsx('peer-trigger-status', `tone-${status.tone}`)}>
                {(status.tone === 'lan' || status.tone === 'relay') && (
                  <i className="peer-dot" data-tone={status.tone} aria-hidden="true" />
                )}
                {status.label}
              </span>
            )}
          </span>
          <IconChevronDownOutlineRegular className="peer-trigger-chevron" />
        </>
      )}
    </button>
  )

  return (
    <PeerMenuList
      ui={ui}
      open={open}
      setOpen={setOpen}
      side={rail ? 'right' : 'top'}
      align="start"
      anchor={rail
        ? (
          <Tooltip label={tooltipLabel} side="right" delayMs={500} disabled={open}>
            {button}
          </Tooltip>
        )
        : button}
      anchorClassName={clsx('peer-menu-anchor', rail ? 'is-rail' : 'is-sidebar')}
      onOpenDialog={() => {
        ui.openDialog(triggerRef.current)
      }}
    />
  )
}

function PeerCompactChip({ variant }: { variant: 'header' | 'bar' }) {
  const ui = usePeerUi()
  const { open, setOpen, toggle } = usePeerMenu(ui)
  const triggerRef = useRef<HTMLButtonElement>(null)
  if (ui === null || ui.inventory === undefined) return null

  const s = ui.inventory.settings
  const active = s.enabled || ui.targetPeer !== null
  if (!active) return null

  const remote = ui.targetPeer !== null
  const badge = peerBadge(ui)
  const status = ui.connection
  const ariaLabel = remote
    ? `切换工作设备：${ui.targetAlias} · ${status.label}`
    : badge === 'pending' ? '切换工作设备：本机 · 待确认配对' : '切换工作设备'
  const title = remote
    ? `${ui.targetAlias} · ${status.label}`
    : badge === 'pending' ? '本机 · 待确认配对' : badge === 'incoming' ? '本机 · 允许被控' : undefined

  const button = (
    <button
      ref={triggerRef}
      type="button"
      className={clsx('peer-chip', variant === 'bar' && 'is-bar', remote && 'is-remote')}
      aria-label={ariaLabel}
      title={title}
      aria-haspopup="menu"
      aria-expanded={open}
      onClick={toggle}
    >
      <span className="peer-trigger-icon">
        {remote ? <DevicesIcon size={14} /> : <MonitorIcon size={14} />}
        <span className="peer-badge" data-badge={badge} aria-hidden="true" />
      </span>
      {remote && (
        <>
          <span className="peer-chip-name">{ui.targetAlias}</span>
          <i className="peer-dot" data-tone={status.tone} aria-hidden="true" />
        </>
      )}
    </button>
  )

  return (
    <PeerMenuList
      ui={ui}
      open={open}
      setOpen={setOpen}
      side="bottom"
      align="end"
      anchor={button}
      anchorClassName={clsx('peer-menu-anchor', 'is-chip', variant === 'bar' && 'is-bar')}
      onOpenDialog={() => {
        ui.openDialog(triggerRef.current)
      }}
    />
  )
}

/** Compact switcher inside the narrow conversation header's title row. */
export function PeerHeaderChip() {
  return <PeerCompactChip variant="header" />
}

/** Compact switcher inside the narrow empty/new-session top bar. */
export function PeerNarrowEntry() {
  return <PeerCompactChip variant="bar" />
}

/**
 * In-flow narrow-screen notice for a pending pairing request. It only occupies
 * space while a request is waiting, and opens the full dialog for confirmation.
 */
export function PeerPendingNotice() {
  const ui = usePeerUi()
  const pending = ui?.inventory?.pending
  if (ui === null || ui === undefined || pending == null) return null
  const joining = pending.role === 'joiner'
  return (
    <div className="peer-pending-bar">
      <button type="button" className="peer-pending-notice" onClick={() => { ui.openDialog() }}>
        <span className="peer-pending-dot" aria-hidden="true" />
        <span className="peer-pending-label">{joining ? '配对确认中' : '待确认配对'}</span>
        <span className="peer-pending-id">{pending.peer.slice(0, 8).toUpperCase()}</span>
        <span className="peer-pending-action">查看</span>
      </button>
    </div>
  )
}

/**
 * In-flow recovery strip shown when a remote target device becomes unreachable
 * (e.g. remote host went to sleep) or restarted/revoked, offering one-tap retry
 * and one-tap return to the local workbench without opening the corner menu.
 */
export function PeerDisconnectNotice() {
  const ui = usePeerUi()
  if (ui === null || ui.targetPeer === null || ui.connection.tone !== 'error') return null
  const permanentlyDenied = ui.connection.denied === true && ui.connection.restarted !== true
  return (
    <div className="peer-disconnect-bar" role="alert">
      <div className="peer-disconnect-notice">
        <span className="peer-disconnect-text">
          <i className="peer-dot" data-tone="error" aria-hidden="true" />
          <span>{ui.targetAlias} · {ui.connection.label}</span>
        </span>
        <span className="peer-disconnect-actions">
          {!permanentlyDenied && (
            <button
              type="button"
              className="peer-disconnect-btn is-primary"
              disabled={ui.retrying}
              onClick={() => { ui.retryProbe() }}
            >
              {ui.retrying ? '重试中…' : ui.connection.restarted ? '刷新恢复' : '重试连接'}
            </button>
          )}
          <button
            type="button"
            className="peer-disconnect-btn"
            onClick={() => { void ui.switchDevice('') }}
          >
            切回本机
          </button>
        </span>
      </div>
    </div>
  )
}
