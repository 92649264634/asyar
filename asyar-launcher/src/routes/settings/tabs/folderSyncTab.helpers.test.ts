import { describe, expect, it } from 'vitest';
import { toggleFolderSyncCategory } from './folderSyncTab.helpers';

describe('toggleFolderSyncCategory', () => {
  it('appends a category that is not yet enabled', () => {
    expect(toggleFolderSyncCategory(['snippets', 'notes'], 'portals')).toEqual([
      'snippets',
      'notes',
      'portals',
    ]);
  });

  it('removes an enabled category and keeps the order of the rest', () => {
    expect(toggleFolderSyncCategory(['snippets', 'portals', 'notes'], 'portals')).toEqual([
      'snippets',
      'notes',
    ]);
  });

  it('is a no-op shape-wise for the empty list', () => {
    expect(toggleFolderSyncCategory([], 'snippets')).toEqual(['snippets']);
  });
});
