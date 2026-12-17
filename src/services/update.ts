import {
  check,
  type CheckOptions,
  type Update,
} from '@tauri-apps/plugin-updater'

export const isAppUpdaterDisabled = (): boolean =>
  import.meta.env.VITE_PROXYBRIDGE_BUNDLED === '1'

// The plugin's version comparator is overridden in src-tauri/src/lib.rs, so an update
// returned by `check` is already installable and needs no extra filtering here.
export const checkForUpdate = async (
  options?: CheckOptions,
): Promise<Update | null> => {
  if (isAppUpdaterDisabled()) {
    return null
  }
  return check(options ?? {})
}
