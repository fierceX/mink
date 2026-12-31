const TEMP_MOUNT_PREFIX = 'mink.tempMount:'

export function tempMountStorageKey(peerId: string, sessionId: string, mountId: string): string {
  return `${TEMP_MOUNT_PREFIX}${peerId}:${sessionId}:${mountId}`
}

export function rememberTempMountShare(peerId: string, sessionId: string, mountId: string, shareId: string): void {
  try {
    localStorage.setItem(tempMountStorageKey(peerId, sessionId, mountId), shareId)
  } catch {
    // Storage is optional.
  }
}

export function getTempMountShareId(peerId: string | null, sessionId: string, mountId: string): string | null {
  if (peerId === null) return null
  try {
    return localStorage.getItem(tempMountStorageKey(peerId, sessionId, mountId))
  } catch {
    return null
  }
}

export function clearTempMountShare(peerId: string | null, sessionId: string, mountId: string): void {
  if (peerId === null) return
  try {
    localStorage.removeItem(tempMountStorageKey(peerId, sessionId, mountId))
  } catch {
    // Storage is optional.
  }
}
