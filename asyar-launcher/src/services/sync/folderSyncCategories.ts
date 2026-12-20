// asyar-launcher/src/services/sync/folderSyncCategories.ts

/**
 * Categories enabled for serverless folder sync by default (P1 scope):
 * the core user-data categories whose providers support per-item
 * export/apply. Deferred categories (settings, clipboard, ai-settings,
 * extensions) stay cloud-only for now.
 */
export const DEFAULT_FOLDER_SYNC_CATEGORIES = [
  'snippets',
  'portals',
  'shortcuts',
  'notes',
  'extension-preferences',
] as const;

export type FolderSyncCategoryId = (typeof DEFAULT_FOLDER_SYNC_CATEGORIES)[number];
