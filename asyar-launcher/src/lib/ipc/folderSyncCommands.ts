// asyar-launcher/src/lib/ipc/folderSyncCommands.ts
// Tauri command wrappers, re-exported through ./commands (the barrel).
import { invokeSafe } from './invokeSafe';

import type {
  FolderAppliedRecord,
  FolderSyncReport,
  FolderSyncValidateReport,
} from '../../bindings';

export type { FolderAppliedRecord, FolderSyncReport, FolderSyncValidateReport };

/**
 * Wire form of one local item handed to `folder_sync_run`. Mirrors the
 * Rust `FolderItemWire` (serde camelCase); `content` is already
 * JSON-stringified so Rust can hash it as bytes for delta detection.
 */
export interface FolderSyncItemWire {
  categoryId: string;
  itemId: string;
  content: string;
}

/**
 * Probe a candidate sync folder: must exist and be writable. Returns the
 * peer device ids currently visible there (other devices' snapshots).
 * Used by the settings UI when the user picks a folder.
 */
export async function folderSyncValidate(folderPath: string): Promise<FolderSyncValidateReport> {
  return invokeSafe<FolderSyncValidateReport>('folder_sync_validate', { folderPath });
}

/**
 * Run one serverless sync pass against the shared folder: read peer
 * snapshots, merge per-item with HLC last-write-wins, apply winning remote
 * records locally, and write the own snapshot back to the folder.
 */
export async function folderSyncRun(
  folderPath: string,
  categories: string[],
  items: FolderSyncItemWire[],
): Promise<FolderSyncReport> {
  return invokeSafe<FolderSyncReport>('folder_sync_run', { folderPath, categories, items });
}
