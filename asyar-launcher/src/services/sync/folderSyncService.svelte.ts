import { profileService } from '../profile/profileService';
import { settingsService } from '../settings/settingsService.svelte';
import { logService } from '../log/logService';
import { emit } from '@tauri-apps/api/event';
import * as commands from '../../lib/ipc/commands';
import { PERIODIC_SYNC_INTERVAL_MS } from './syncTiming';
import type { ISyncProvider, SyncChangeEvent, Unsubscribe } from '../profile/types';
import type { FolderSyncSettings } from '../settings/types/AppSettingsType';

/**
 * Serverless multi-device sync through a shared local folder (Layer 4d).
 *
 * One Tauri command — `folder_sync_run` — drives a merge pass against the
 * peer snapshots in the configured folder on three triggers:
 *
 * 1. **Startup.** [`init`] runs one pass and arms the periodic timer.
 * 2. **Steady tick.** Every [`PERIODIC_SYNC_INTERVAL_MS`] while the
 *    launcher runs.
 * 3. **Local-change → debounced sync.** Provider change events collapse
 *    into one run after [`FOLDER_SYNC_CHANGE_DEBOUNCE_MS`] of silence.
 *
 * The service is a notifier + dispatcher: it collects the enabled
 * categories' items (sensitive fields stripped), hands them to Rust's
 * HLC last-write-wins merge, and fans the winning remote records back
 * through each provider's `applyItemUpsert` / `applyItemDelete`.
 *
 * Unlike cloud sync there is no tombstone marking: P1 never infers local
 * deletes, so a deleted item simply stops being exported and the merge
 * drops the journal row without propagating a delete to peers.
 *
 * The whole machine only runs when `settings.folderSync` is enabled, has
 * a folder path, and has at least one category checked (see
 * [`blockedReason`]).
 */
export const FOLDER_SYNC_CHANGE_DEBOUNCE_MS = 1 * 1000;

export type FolderSyncStatus = 'idle' | 'syncing' | 'error';

/** Machine-readable blocker for the settings UI to map onto i18n copy. */
export type FolderSyncBlockedReason = 'disabled' | 'no_folder' | 'no_categories';

const FALLBACK_CONFIG: FolderSyncSettings = {
  enabled: false,
  folderPath: null,
  categories: [],
};

class FolderSyncService {
  status = $state<FolderSyncStatus>('idle');
  lastSyncedAt = $state<Date | null>(null);
  lastError = $state<string | null>(null);
  /** Most recent [`commands.FolderSyncReport`] — for the settings UI. */
  lastReport = $state<commands.FolderSyncReport | null>(null);

  private syncTimer: ReturnType<typeof setInterval> | null = null;
  private changeDebounce: ReturnType<typeof setTimeout> | null = null;
  private currentRun: Promise<void> | null = null;
  private providerUnsubs: Unsubscribe[] = [];
  private settingsUnsub: (() => void) | null = null;
  private isApplyingSync = false;
  private lifecycleToken = 0;
  private lastConfigSeen: string | null = null;

  private config(): FolderSyncSettings {
    return settingsService.getSettings().folderSync ?? FALLBACK_CONFIG;
  }

  /**
   * Why sync must not run right now, or `null` when it may. Evaluates the
   * `settings.folderSync` configuration: enabled flag, folder selection,
   * and at least one enabled category.
   */
  blockedReasonCode(): FolderSyncBlockedReason | null {
    const cfg = this.config();
    if (!cfg.enabled) return 'disabled';
    if (!cfg.folderPath || cfg.folderPath.trim() === '') return 'no_folder';
    if (cfg.categories.length === 0) return 'no_categories';
    return null;
  }

  private blockedReason(): string | null {
    switch (this.blockedReasonCode()) {
      case 'disabled':
        return 'Folder sync is disabled';
      case 'no_folder':
        return 'No sync folder selected';
      case 'no_categories':
        return 'No sync categories enabled';
      default:
        return null;
    }
  }

  async init(): Promise<void> {
    this.watchSettings();
    await this.start();
  }

  /**
   * Begin actively syncing: startup pass, periodic timer, provider change
   * subscriptions. No-ops when [`blockedReason`] reports a blocker. Safe on
   * re-entry — `startPeriodicSync` refuses a second timer and
   * `subscribeToProviders` detaches stale handlers first.
   */
  private async start(): Promise<void> {
    if (this.blockedReason() !== null) {
      this.stop();
      return;
    }

    const token = ++this.lifecycleToken;

    // Background run — do not await; failures flow into `lastError` and
    // the caller of `start` shouldn't block on a folder round-trip.
    this.syncNow().catch((err) => {
      logService.warn(`Folder sync initial run failed: ${err}`);
    });

    if (token !== this.lifecycleToken || this.blockedReason() !== null) return;

    this.startPeriodicSync();
    this.subscribeToProviders();
  }

  /**
   * Watch the whole `settings.folderSync` section and restart sync when it
   * changes (enabled flip, folder switch, category set change). The
   * settings UI stays a plain settings-writer. `settingsService.subscribe`
   * fires eagerly with the current settings (see its contract comment) —
   * that priming call only records the starting signature; [`init`]
   * decides whether to start.
   */
  private watchSettings(): void {
    if (this.settingsUnsub !== null) return;
    this.settingsUnsub = settingsService.subscribe((settings) => {
      const cfg = settings.folderSync ?? FALLBACK_CONFIG;
      const signature = this.configSignature(cfg);
      if (this.lastConfigSeen === signature) return;
      const isPriming = this.lastConfigSeen === null;
      this.lastConfigSeen = signature;
      if (isPriming) return;
      if (cfg.enabled) {
        this.stop();
        this.start().catch((err) => {
          logService.warn(`Folder sync: restart after config change failed: ${err}`);
        });
      } else {
        this.stop();
      }
    });
  }

  private configSignature(cfg: FolderSyncSettings): string {
    return `${cfg.enabled ? 1 : 0}|${cfg.folderPath ?? ''}|${cfg.categories.join(',')}`;
  }

  private startPeriodicSync(): void {
    if (this.syncTimer !== null) return;
    this.syncTimer = setInterval(() => {
      this.syncNow(false).catch((err) => {
        logService.warn(`Periodic folder sync failed: ${err}`);
      });
    }, PERIODIC_SYNC_INTERVAL_MS);
  }

  private stopPeriodicSync(): void {
    if (this.syncTimer !== null) {
      clearInterval(this.syncTimer);
      this.syncTimer = null;
    }
  }

  /**
   * Pause active syncing — clears the periodic timer, the pending change
   * debounce, and every provider change handler that [`start`] wired up.
   * The settings watcher stays armed so a later config change restarts.
   */
  private stop(): void {
    this.lifecycleToken++;
    this.stopPeriodicSync();
    if (this.changeDebounce !== null) {
      clearTimeout(this.changeDebounce);
      this.changeDebounce = null;
    }
    for (const unsub of this.providerUnsubs) {
      try {
        unsub();
      } catch (err) {
        logService.warn(`Folder sync: provider unsubscribe threw: ${err}`);
      }
    }
    this.providerUnsubs = [];
  }

  /**
   * Full teardown — [`stop`] plus the settings watcher. Use on shutdown,
   * hot reload, or any flow where the service should fully stop reacting;
   * a later [`init`] re-arms everything. Safe to call multiple times.
   */
  dispose(): void {
    this.stop();
    if (this.settingsUnsub !== null) {
      try {
        this.settingsUnsub();
      } catch (err) {
        logService.warn(`Folder sync: settings unsubscribe threw: ${err}`);
      }
      this.settingsUnsub = null;
    }
    this.lastConfigSeen = null;
    this.status = 'idle';
    this.lastSyncedAt = null;
    this.lastError = null;
    this.lastReport = null;
  }

  /**
   * Manually or automatically trigger one folder-sync merge pass.
   *
   * Throws when [`blockedReason`] reports a blocker — the settings UI's
   * "Sync now" button catches this to surface the reason. Concurrency is
   * a promise-singleton: concurrent callers all await the in-flight run,
   * collapsing bursts of provider change events into one round-trip.
   */
  async syncNow(manual = true): Promise<void> {
    const blocked = this.blockedReason();
    if (blocked !== null) {
      throw new Error(blocked);
    }
    if (this.currentRun) {
      return this.currentRun;
    }
    this.currentRun = this.runOnce().finally(() => {
      this.currentRun = null;
    });
    return this.currentRun;
  }

  // ── internals ────────────────────────────────────────────────────────────

  /**
   * Collect the enabled categories' items (sensitive fields stripped),
   * hand the flat list to Rust, then fan the merge's applied records back
   * through each provider's apply hooks.
   */
  private async runOnce(): Promise<void> {
    try {
      this.status = 'syncing';
      const cfg = this.config();
      const sources = await this.collectSources(cfg.categories);
      const report = await commands.folderSyncRun(cfg.folderPath!, cfg.categories, sources);

      await this.applyPullRecords(report.appliedRecords);

      if (report.appliedRecords.length > 0) {
        emit('asyar:stores-restored').catch((err) => {
          logService.warn(`Folder sync: failed to emit asyar:stores-restored: ${err}`);
        });
      }

      this.lastReport = report;
      this.lastSyncedAt = new Date();
      this.lastError = null;
      this.status = 'idle';
    } catch (err: unknown) {
      const detail = err instanceof Error ? err.message : String(err);
      this.status = 'error';
      this.lastError = detail;
      logService.warn(`Folder sync run failed: ${detail}`);
    }
  }

  /**
   * Walk the enabled-category providers' `exportItems()` output, strip
   * declared `sensitiveFields`, and produce the wire-friendly per-item
   * list the Tauri command expects.
   */
  private async collectSources(
    enabledCategories: string[],
  ): Promise<commands.FolderSyncItemWire[]> {
    const enabled = new Set(enabledCategories);
    const providers = profileService.getProviders().filter((p) => enabled.has(p.id));

    const sources: commands.FolderSyncItemWire[] = [];
    let processedCount = 0;
    for (const provider of providers) {
      const items = await provider.exportItems();
      const hasSensitiveFields = provider.sensitiveFields.length > 0;
      for (const item of items) {
        processedCount++;
        if (processedCount % 50 === 0) {
          await new Promise((resolve) => setTimeout(resolve, 0));
        }
        // Always stringify for the wire — JSON-stringify works through
        // Svelte 5 $state proxies cleanly (unlike structuredClone).
        let contentJson: string;
        if (hasSensitiveFields && item.content !== null && typeof item.content === 'object') {
          const cloned = JSON.parse(JSON.stringify(item.content)) as unknown;
          provider.sensitiveFields.forEach((path) => stripField(cloned, path));
          contentJson = JSON.stringify(cloned);
        } else {
          contentJson = JSON.stringify(item.content);
        }
        sources.push({
          itemId: item.id,
          categoryId: item.categoryId,
          content: contentJson,
        });
      }
    }
    return sources;
  }

  /**
   * Fan each `appliedRecords` entry back through the matching provider's
   * `applyItemUpsert` / `applyItemDelete`. Records whose category does not
   * match a registered provider are logged and skipped — the journal still
   * records them, but the local store is untouched.
   */
  private async applyPullRecords(records: commands.FolderAppliedRecord[]): Promise<void> {
    if (records.length === 0) return;
    this.isApplyingSync = true;
    try {
      const byId = new Map<string, ISyncProvider>();
      for (const p of profileService.getProviders()) {
        byId.set(p.id, p);
      }
      for (let i = 0; i < records.length; i++) {
        if (i > 0 && i % 10 === 0) {
          await new Promise((resolve) => setTimeout(resolve, 0));
        }
        const record = records[i];
        const provider = byId.get(record.categoryId);
        if (!provider) {
          logService.warn(
            `Folder sync: no provider registered for categoryId='${record.categoryId}', skipping ${record.itemId}`,
          );
          continue;
        }
        try {
          if (record.deleted) {
            await provider.applyItemDelete(record.itemId);
          } else {
            const content =
              record.content === null ? null : (JSON.parse(record.content) as unknown);
            await provider.applyItemUpsert({
              id: record.itemId,
              categoryId: record.categoryId,
              content,
            });
          }
        } catch (err: unknown) {
          const detail = err instanceof Error ? err.message : String(err);
          logService.warn(
            `Folder sync: provider '${record.categoryId}' failed to apply ${record.itemId}: ${detail}`,
          );
        }
      }
    } finally {
      this.isApplyingSync = false;
    }
  }

  /**
   * Hook enabled-category providers' change emitters to a debounced
   * [`syncNow`]. Deletes need no tombstone marking — P1 never infers
   * local deletes (see module docs).
   */
  private subscribeToProviders(): void {
    for (const unsub of this.providerUnsubs) {
      try {
        unsub();
      } catch {
        // ignore
      }
    }
    this.providerUnsubs = [];

    const enabled = new Set(this.config().categories);
    for (const provider of profileService.getProviders()) {
      if (!enabled.has(provider.id)) continue;
      try {
        const unsub = provider.subscribeToChanges((_ev: SyncChangeEvent) => {
          // If we are currently applying pulled records, ignore the
          // resulting store change events so we do not trigger a
          // cascading re-sync loop.
          if (this.isApplyingSync) {
            return;
          }
          this.scheduleChangeSync(provider.id);
        });
        this.providerUnsubs.push(unsub);
      } catch (err: unknown) {
        logService.warn(`Folder sync: provider ${provider.id} subscribeToChanges threw: ${err}`);
      }
    }
  }

  /**
   * Collapse bursts of provider change events into one run after
   * [`FOLDER_SYNC_CHANGE_DEBOUNCE_MS`] of silence.
   */
  private scheduleChangeSync(providerId: string): void {
    if (this.changeDebounce !== null) {
      clearTimeout(this.changeDebounce);
    }
    this.changeDebounce = setTimeout(() => {
      this.changeDebounce = null;
      this.syncNow(false).catch((err) => {
        logService.warn(`Folder sync: change-triggered run failed (${providerId}): ${err}`);
      });
    }, FOLDER_SYNC_CHANGE_DEBOUNCE_MS);
  }
}

function stripField(obj: unknown, dotPath: string): void {
  if (typeof obj !== 'object' || obj === null) return;
  const parts = dotPath.split('.');
  let current: Record<string, unknown> = obj as Record<string, unknown>;
  for (let i = 0; i < parts.length - 1; i++) {
    current = current[parts[i]] as Record<string, unknown>;
    if (typeof current !== 'object' || current === null) return;
  }
  delete current[parts[parts.length - 1]];
}

export const folderSyncService = new FolderSyncService();
