// asyar-launcher/src/routes/settings/tabs/folderSyncTab.helpers.ts

export function toggleFolderSyncCategory(categories: string[], id: string): string[] {
  return categories.includes(id) ? categories.filter((c) => c !== id) : [...categories, id];
}
