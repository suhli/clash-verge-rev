import { afterEach, describe, expect, it, vi } from 'vitest'

const checkMock = vi.fn()

vi.mock('@tauri-apps/plugin-updater', () => ({
  check: (...args: unknown[]) => checkMock(...args),
}))

import { checkForUpdate, isAppUpdaterDisabled } from './update'

describe('app updater gating for proxybridge-bundled builds', () => {
  afterEach(() => {
    vi.unstubAllEnvs()
    checkMock.mockReset()
  })

  it('blocks official app update checks when VITE_PROXYBRIDGE_BUNDLED=1', async () => {
    vi.stubEnv('VITE_PROXYBRIDGE_BUNDLED', '1')
    expect(isAppUpdaterDisabled()).toBe(true)
    await expect(checkForUpdate()).resolves.toBeNull()
    expect(checkMock).not.toHaveBeenCalled()
  })

  it('preserves upstream update checks when VITE_PROXYBRIDGE_BUNDLED is unset', async () => {
    vi.stubEnv('VITE_PROXYBRIDGE_BUNDLED', '')
    const fakeUpdate = { available: true, version: '2.6.1' }
    checkMock.mockResolvedValueOnce(fakeUpdate)
    expect(isAppUpdaterDisabled()).toBe(false)
    await expect(checkForUpdate()).resolves.toBe(fakeUpdate)
    expect(checkMock).toHaveBeenCalledTimes(1)
  })
})
