import { cleanup, render } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { AppFrame } from './AppFrame.tsx'

afterEach(() => {
  cleanup()
  delete (window as { __minkViewportWidth?: number }).__minkViewportWidth
})

/** The frame with inert occupants; each test overrides only what it asserts. */
function Frame(props: Partial<Parameters<typeof AppFrame>[0]> = {}) {
  return (
    <AppFrame
      sidebar={() => <div data-sidebar />}
      center={<div data-center />}
      rightbar={width => <div data-rightbar>{width}</div>}
      sidebarWidth={240}
      onSidebarWidthChange={() => {}}
      rightbarWidth={360}
      onRightbarWidthChange={() => {}}
      narrowExpanded={false}
      onNarrowClose={() => {}}
      {...props}
    />
  )
}

describe('app frame right column', () => {
  it('marks fullscreen and drops the resize handle', () => {
    const open = render(<Frame />)
    expect(open.container.querySelector('[data-side="rightbar"]')).not.toBeNull()
    expect(open.container.querySelector('[data-rightbar-fullscreen]')).toBeNull()
    open.unmount()

    const full = render(<Frame rightbarFullscreen />)
    expect(full.container.querySelector('[data-rightbar-fullscreen]')).not.toBeNull()
    expect(full.container.querySelector('[data-side="rightbar"]')).toBeNull()
    // The occupant is still mounted: fullscreen never costs the panel its state.
    expect(full.container.querySelector('[data-rightbar]')).not.toBeNull()
  })

  it('keeps a phone panel mounted while the track is closed', () => {
    ;(window as { __minkViewportWidth?: number }).__minkViewportWidth = 390
    const { container } = render(<Frame rightbarWidth={0} />)
    expect(container.querySelector('[data-narrow]')).not.toBeNull()
    expect(container.querySelector('[data-rightbar-open]')).toBeNull()
    // Mounted but closed: CSS slides it out and hides it, so its tabs survive.
    expect(container.querySelector('[data-rightbar]')).not.toBeNull()
  })

  it('unmounts a closed desktop panel', () => {
    const { container } = render(<Frame rightbarWidth={0} />)
    expect(container.querySelector('[data-narrow]')).toBeNull()
    expect(container.querySelector('[data-rightbar]')).toBeNull()
  })
})
