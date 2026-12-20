import { describe, it, expect, vi, beforeEach } from 'vitest';

// Declare mocks first
vi.mock('@tauri-apps/api/event', () => ({
  emit: vi.fn().mockResolvedValue(undefined),
  listen: vi.fn().mockResolvedValue(() => {}),
}));

vi.mock('../../lib/ipc/commands', () => ({
  folderSyncRun: vi.fn(),
  folderSyncValidate: vi.fn(),
}));

vi.mock('../profile/profileService', () => ({
  profileService: {
    getProviders: vi.fn(),
  },
}));

vi.mock('../settings/settingsService.svelte', () => {
  const getSettingsMock = vi.fn();
  return {
    settingsService: {
      getSettings: getSettingsMock,
      get currentSettings() {
        return getSettingsMock();
      },
      subscribe: vi.fn(),
    },
  };
});

vi.mock('../log/logService', () => ({
  logService: {
    info: vi.fn(),
    warn: vi.fn(),
    error: vi.fn(),
    debug: vi.fn(),
  },
}));

// Import AFTER mocks are declared.
import { emit } from '@tauri-apps/api/event';
import * as commands from '../../lib/ipc/commands';
import { profileService } from '../profile/profileService';
import { settingsService } from '../settings/settingsService.svelte';
import { logService } from '../log/logService';
import { folderSyncService, FOLDER_SYNC_CHANGE_DEBOUNCE_MS } from './folderSyncService.svelte';
import { PERIODIC_SYNC_INTERVAL_MS } from './syncTiming';
import { DEFAULT_FOLDER_SYNC_CATEGORIES } from './folderSyncCategories';
import type { AppSettings } from '../settings/types/AppSettingsType';
import type { ISyncProvider, SyncChangeEvent, Unsubscribe } from '../profile/types';

const okReport: commands.FolderSyncReport = {
  appliedRecords: [],
  conflicts: 0,
  peerCount: 0,
  warnings: [],
  savedAtMs: 1_000,
  deviceId: 'dev-test',
  localItemCount: 0,
};

interface FakeProvider {
  id: string;
  sensitiveFields: string[];
  exportItems: ReturnType<typeof vi.fn>;
  applyItemUpsert: ReturnType<typeof vi.fn>;
  applyItemDelete: ReturnType<typeof vi.fn>;
  subscribeToChanges: ReturnType<typeof vi.fn>;
  __emit?: (ev: SyncChangeEvent) => void;
}

function makeProvider(opts: {
  id: string;
  sensitiveFields?: string[];
  items?: Array<{ id: string; categoryId: string; content: unknown }>;
}): FakeProvider {
  const fp: FakeProvider = {
    id: opts.id,
    sensitiveFields: opts.sensitiveFields ?? [],
    exportItems: vi.fn().mockResolvedValue(opts.items ?? []),
    applyItemUpsert: vi.fn().mockResolvedValue(undefined),
    applyItemDelete: vi.fn().mockResolvedValue(undefined),
    subscribeToChanges: vi.fn((cb: (ev: SyncChangeEvent) => void): Unsubscribe => {
      fp.__emit = cb;
      return () => {
        fp.__emit = undefined;
      };
    }),
  };
  return fp;
}

function asProviderList(...fakes: FakeProvider[]): ISyncProvider[] {
  return fakes as unknown as ISyncProvider[];
}

function mockFolderSettings(overrides: Partial<NonNullable<AppSettings['folderSync']>> = {}): void {
  const cfg = {
    enabled: false,
    folderPath: null,
    categories: [...DEFAULT_FOLDER_SYNC_CATEGORIES],
    ...overrides,
  };
  vi.mocked(settingsService.getSettings).mockReturnValue({ folderSync: cfg } as AppSettings);
}

/** Flush the promise-singleton's trailing microtasks after an awaited run. */
function settleInFlightRun(): Promise<void> {
  return new Promise((r) => setTimeout(r, 0));
}

describe('folderSyncService', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    folderSyncService.status = 'idle';
    folderSyncService.lastSyncedAt = null;
    folderSyncService.lastError = null;
    folderSyncService.lastReport = null;
    folderSyncService.dispose();
    mockFolderSettings({ enabled: true, folderPath: 'C:/shared' });
    vi.mocked(commands.folderSyncRun).mockResolvedValue(okReport);
    // Mimic the real subscribe contract: fire eagerly with the current
    // settings (the watcher's priming call), return an unsubscribe.
    vi.mocked(settingsService.subscribe).mockImplementation((cb) => {
      cb(settingsService.getSettings());
      return vi.fn();
    });
  });

  // ── blocked reasons ─────────────────────────────────────────────────────────

  describe('blocked reasons', () => {
    it('throws when folder sync is disabled', async () => {
      mockFolderSettings({ enabled: false, folderPath: 'C:/shared' });
      await expect(folderSyncService.syncNow()).rejects.toThrow('Folder sync is disabled');
      expect(commands.folderSyncRun).not.toHaveBeenCalled();
    });

    it('throws when no sync folder is selected', async () => {
      mockFolderSettings({ enabled: true, folderPath: null });
      await expect(folderSyncService.syncNow()).rejects.toThrow('No sync folder selected');
      expect(commands.folderSyncRun).not.toHaveBeenCalled();
    });

    it('throws when no categories are enabled', async () => {
      mockFolderSettings({ enabled: true, folderPath: 'C:/shared', categories: [] });
      await expect(folderSyncService.syncNow()).rejects.toThrow('No sync categories enabled');
      expect(commands.folderSyncRun).not.toHaveBeenCalled();
    });

    it('reports the blocking reason code for the settings UI', () => {
      mockFolderSettings({ enabled: false, folderPath: 'C:/shared' });
      expect(folderSyncService.blockedReasonCode()).toBe('disabled');

      mockFolderSettings({ enabled: true, folderPath: null });
      expect(folderSyncService.blockedReasonCode()).toBe('no_folder');

      mockFolderSettings({ enabled: true, folderPath: 'C:/shared', categories: [] });
      expect(folderSyncService.blockedReasonCode()).toBe('no_categories');

      mockFolderSettings({ enabled: true, folderPath: 'C:/shared', categories: ['snippets'] });
      expect(folderSyncService.blockedReasonCode()).toBeNull();
    });
  });

  // ── one sync pass ───────────────────────────────────────────────────────────

  describe('syncNow', () => {
    it('exports enabled categories, strips sensitive fields, and runs one pass', async () => {
      mockFolderSettings({
        enabled: true,
        folderPath: 'C:/shared',
        categories: ['snippets', 'ai-settings'],
      });
      const snippets = makeProvider({
        id: 'snippets',
        items: [{ id: 's1', categoryId: 'snippets', content: { v: 1 } }],
      });
      const ai = makeProvider({
        id: 'ai-settings',
        sensitiveFields: ['providers'],
        items: [
          {
            id: 'ai-settings',
            categoryId: 'ai-settings',
            content: { providers: { openai: { apiKey: 'secret' } }, keep: true },
          },
        ],
      });
      const notes = makeProvider({
        id: 'notes',
        items: [{ id: 'n1', categoryId: 'notes', content: {} }],
      });
      vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets, ai, notes));

      await folderSyncService.syncNow();

      expect(commands.folderSyncRun).toHaveBeenCalledTimes(1);
      const [folderPath, categories, items] = vi.mocked(commands.folderSyncRun).mock.calls[0];
      expect(folderPath).toBe('C:/shared');
      expect(categories).toEqual(['snippets', 'ai-settings']);
      expect(items).toHaveLength(2);
      expect(items[0]).toEqual({ categoryId: 'snippets', itemId: 's1', content: '{"v":1}' });
      const aiItem = items[1];
      expect(JSON.parse(aiItem.content)).toEqual({ keep: true });
      expect(notes.exportItems).not.toHaveBeenCalled();
      expect(folderSyncService.status).toBe('idle');
      expect(folderSyncService.lastSyncedAt).not.toBeNull();
      expect(folderSyncService.lastReport).toBe(okReport);
    });

    it('applies pulled records through provider upsert/delete hooks', async () => {
      mockFolderSettings({
        enabled: true,
        folderPath: 'C:/shared',
        categories: ['snippets', 'notes'],
      });
      const snippets = makeProvider({ id: 'snippets' });
      const notes = makeProvider({ id: 'notes' });
      vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets, notes));
      vi.mocked(commands.folderSyncRun).mockResolvedValueOnce({
        ...okReport,
        appliedRecords: [
          { categoryId: 'snippets', itemId: 's1', deleted: false, content: '{"v":2}' },
          { categoryId: 'notes', itemId: 'n1', deleted: true, content: null },
        ],
      });

      await folderSyncService.syncNow();

      expect(snippets.applyItemUpsert).toHaveBeenCalledWith({
        id: 's1',
        categoryId: 'snippets',
        content: { v: 2 },
      });
      expect(notes.applyItemDelete).toHaveBeenCalledWith('n1');
    });

    it('skips records whose category has no registered provider', async () => {
      mockFolderSettings({ enabled: true, folderPath: 'C:/shared', categories: ['snippets'] });
      const snippets = makeProvider({ id: 'snippets' });
      vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets));
      vi.mocked(commands.folderSyncRun).mockResolvedValueOnce({
        ...okReport,
        appliedRecords: [{ categoryId: 'ghost', itemId: 'g1', deleted: false, content: '{}' }],
      });

      await folderSyncService.syncNow();

      expect(logService.warn).toHaveBeenCalledWith(
        expect.stringContaining("no provider registered for categoryId='ghost'"),
      );
    });

    it('emits asyar:stores-restored when records were applied', async () => {
      vi.mocked(profileService.getProviders).mockReturnValue([]);
      vi.mocked(commands.folderSyncRun).mockResolvedValueOnce({
        ...okReport,
        appliedRecords: [{ categoryId: 'snippets', itemId: 's1', deleted: false, content: '{}' }],
      });

      await folderSyncService.syncNow();

      expect(emit).toHaveBeenCalledWith('asyar:stores-restored');
    });

    it('does not emit when nothing was applied', async () => {
      vi.mocked(profileService.getProviders).mockReturnValue([]);

      await folderSyncService.syncNow();

      expect(emit).not.toHaveBeenCalled();
    });

    it('surfaces run failures as status=error with lastError', async () => {
      vi.mocked(profileService.getProviders).mockReturnValue([]);
      vi.mocked(commands.folderSyncRun).mockRejectedValueOnce(new Error('folder vanished'));

      await folderSyncService.syncNow();

      expect(folderSyncService.status).toBe('error');
      expect(folderSyncService.lastError).toBe('folder vanished');
      expect(logService.warn).toHaveBeenCalled();
    });
  });

  // ── lifecycle ───────────────────────────────────────────────────────────────

  describe('lifecycle', () => {
    it('init subscribes only providers of enabled categories and arms the timer', async () => {
      vi.useFakeTimers();
      try {
        mockFolderSettings({
          enabled: true,
          folderPath: 'C:/shared',
          categories: ['snippets'],
        });
        const snippets = makeProvider({ id: 'snippets' });
        const notes = makeProvider({ id: 'notes' });
        vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets, notes));

        await folderSyncService.init();
        await vi.advanceTimersByTimeAsync(0);
        expect(commands.folderSyncRun).toHaveBeenCalledTimes(1);
        expect(snippets.__emit).toBeDefined();
        expect(notes.__emit).toBeUndefined();

        await vi.advanceTimersByTimeAsync(PERIODIC_SYNC_INTERVAL_MS);
        await vi.advanceTimersByTimeAsync(0);
        expect(commands.folderSyncRun).toHaveBeenCalledTimes(2);
      } finally {
        vi.useRealTimers();
      }
    });

    it('does not start when blocked', async () => {
      vi.useFakeTimers();
      try {
        mockFolderSettings({ enabled: false });

        await folderSyncService.init();
        await vi.advanceTimersByTimeAsync(0);
        expect(commands.folderSyncRun).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(PERIODIC_SYNC_INTERVAL_MS);
        expect(commands.folderSyncRun).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    });

    it('debounces provider change events into a single run', async () => {
      vi.useFakeTimers();
      try {
        mockFolderSettings({
          enabled: true,
          folderPath: 'C:/shared',
          categories: ['snippets'],
        });
        const snippets = makeProvider({ id: 'snippets' });
        vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets));

        await folderSyncService.init();
        await vi.advanceTimersByTimeAsync(0);
        expect(commands.folderSyncRun).toHaveBeenCalledTimes(1);

        snippets.__emit?.({ type: 'upsert', itemId: 's1', categoryId: 'snippets' });
        snippets.__emit?.({ type: 'upsert', itemId: 's2', categoryId: 'snippets' });
        await vi.advanceTimersByTimeAsync(FOLDER_SYNC_CHANGE_DEBOUNCE_MS);
        await vi.advanceTimersByTimeAsync(0);
        expect(commands.folderSyncRun).toHaveBeenCalledTimes(2);
      } finally {
        vi.useRealTimers();
      }
    });

    it('re-subscribes when the enabled categories change', async () => {
      vi.useFakeTimers();
      try {
        mockFolderSettings({
          enabled: true,
          folderPath: 'C:/shared',
          categories: ['snippets'],
        });
        const snippets = makeProvider({ id: 'snippets' });
        const notes = makeProvider({ id: 'notes' });
        vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets, notes));

        await folderSyncService.init();
        await vi.advanceTimersByTimeAsync(0);
        expect(snippets.__emit).toBeDefined();
        expect(notes.__emit).toBeUndefined();

        const watch = vi.mocked(settingsService.subscribe).mock.calls[0][0];
        mockFolderSettings({
          enabled: true,
          folderPath: 'C:/shared',
          categories: ['notes'],
        });
        watch(settingsService.getSettings());
        await vi.advanceTimersByTimeAsync(0);

        expect(notes.__emit).toBeDefined();
        // The old snippets subscription was detached.
        expect(snippets.__emit).toBeUndefined();
      } finally {
        vi.useRealTimers();
      }
    });

    it('disabling folder sync stops the timer and provider subscriptions', async () => {
      vi.useFakeTimers();
      try {
        mockFolderSettings({
          enabled: true,
          folderPath: 'C:/shared',
          categories: ['snippets'],
        });
        const snippets = makeProvider({ id: 'snippets' });
        vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets));

        await folderSyncService.init();
        await vi.advanceTimersByTimeAsync(0);
        expect(snippets.__emit).toBeDefined();

        const watch = vi.mocked(settingsService.subscribe).mock.calls[0][0];
        mockFolderSettings({ enabled: false, folderPath: 'C:/shared' });
        watch(settingsService.getSettings());

        expect(snippets.__emit).toBeUndefined();
        vi.mocked(commands.folderSyncRun).mockClear();
        await vi.advanceTimersByTimeAsync(PERIODIC_SYNC_INTERVAL_MS);
        expect(commands.folderSyncRun).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    });

    it('collapses concurrent manual runs into one in-flight pass', async () => {
      vi.mocked(settingsService.getSettings).mockReturnValue({
        folderSync: {
          enabled: true,
          folderPath: 'C:/shared',
          categories: ['snippets'],
        },
      } as AppSettings);
      const snippets = makeProvider({ id: 'snippets' });
      vi.mocked(profileService.getProviders).mockReturnValue(asProviderList(snippets));

      await Promise.all([folderSyncService.syncNow(), folderSyncService.syncNow()]);

      expect(commands.folderSyncRun).toHaveBeenCalledTimes(1);
      await settleInFlightRun();
    });
  });
});
