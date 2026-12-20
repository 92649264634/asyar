import { beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('./invokeSafe', () => ({
  invokeSafe: vi.fn(),
  invokeSafeVoid: vi.fn(),
  invokeRaw: vi.fn(),
}));

import { invokeSafe } from './invokeSafe';
import { folderSyncRun, folderSyncValidate } from './commands';
import type { FolderSyncItemWire, FolderSyncReport, FolderSyncValidateReport } from './commands';

const validateReport: FolderSyncValidateReport = { peers: ['dev-a', 'dev-b'] };

const runReport: FolderSyncReport = {
  appliedRecords: [{ categoryId: 'snippets', itemId: 's1', deleted: false, content: '{"v":1}' }],
  conflicts: 1,
  peerCount: 2,
  warnings: ['corrupt snapshot skipped'],
  savedAtMs: 1_000,
  deviceId: 'dev-c',
  localItemCount: 3,
};

describe('folderSyncCommands', () => {
  beforeEach(() => vi.clearAllMocks());

  it('folderSyncValidate invokes folder_sync_validate with the folder path', async () => {
    vi.mocked(invokeSafe).mockResolvedValueOnce(validateReport);

    const report = await folderSyncValidate('C:/shared/asyar-sync');

    expect(invokeSafe).toHaveBeenCalledWith('folder_sync_validate', {
      folderPath: 'C:/shared/asyar-sync',
    });
    expect(report).toEqual(validateReport);
  });

  it('folderSyncRun invokes folder_sync_run with folder, categories and items', async () => {
    vi.mocked(invokeSafe).mockResolvedValueOnce(runReport);
    const items: FolderSyncItemWire[] = [
      { categoryId: 'snippets', itemId: 's1', content: '{"v":1}' },
    ];

    const report = await folderSyncRun('C:/shared/asyar-sync', ['snippets', 'notes'], items);

    expect(invokeSafe).toHaveBeenCalledWith('folder_sync_run', {
      folderPath: 'C:/shared/asyar-sync',
      categories: ['snippets', 'notes'],
      items,
    });
    expect(report).toEqual(runReport);
  });

  it('folderSyncRun propagates invoke errors', async () => {
    vi.mocked(invokeSafe).mockRejectedValueOnce(new Error('folder not writable'));

    await expect(folderSyncRun('C:/shared/asyar-sync', ['snippets'], [])).rejects.toThrow(
      'folder not writable',
    );
  });
});
