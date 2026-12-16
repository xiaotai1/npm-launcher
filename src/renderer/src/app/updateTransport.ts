import { invoke } from '@tauri-apps/api/core'
import { Update } from '@tauri-apps/plugin-updater'

export async function checkAppUpdate(): Promise<Update | null> {
  const metadata = await invoke<ConstructorParameters<typeof Update>[0] | null>('check_app_update')
  return metadata ? new Update(metadata) : null
}

export function prepareUpdateDownload(update: Update): Promise<void> {
  return invoke('prepare_update_download', { rid: update.rid })
}
