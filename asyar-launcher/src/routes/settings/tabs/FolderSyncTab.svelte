<script lang="ts">
  import {
    Button,
    Checkbox,
    Icon,
    SettingsCard,
    SettingsRow,
    Toggle,
    WarningBanner,
  } from '../../../components';
  import { open } from '@tauri-apps/plugin-dialog';
  import { setFocusLock, folderSyncValidate } from '../../../lib/ipc/commands';
  import { settingsService } from '../../../services/settings/settingsService.svelte';
  import { folderSyncService } from '../../../services/sync/folderSyncService.svelte';
  import { DEFAULT_FOLDER_SYNC_CATEGORIES } from '../../../services/sync/folderSyncCategories';
  import { toggleFolderSyncCategory } from './folderSyncTab.helpers';
  import { logService } from '../../../services/log/logService';
  import { t } from '../../../services/i18n';
  import type { SettingsHandler } from '../settingsHandlers.svelte';
  import type { FolderSyncSettings } from '../../../services/settings/types/AppSettingsType';

  let { handler }: { handler: SettingsHandler } = $props();

  const cfg = $derived(handler.settings.folderSync);
  const enabled = $derived(cfg?.enabled === true);
  const folderPath = $derived(cfg?.folderPath ?? null);
  const categories = $derived(cfg?.categories ?? []);
  const cloudSyncEnabled = $derived(handler.settings.user?.syncEnabled === true);

  let isPicking = $state(false);
  let errorMessage = $state<string | null>(null);
  let detectedPeers = $state(0);

  const CATEGORY_LABEL_KEYS: Record<string, string> = {
    snippets: 'settings.folder_sync.category_snippets',
    portals: 'settings.folder_sync.category_portals',
    shortcuts: 'settings.folder_sync.category_shortcuts',
    notes: 'settings.folder_sync.category_notes',
    'extension-preferences': 'settings.folder_sync.category_extension_preferences',
  };

  const BLOCKED_HINT_KEYS: Record<string, string> = {
    disabled: 'settings.folder_sync.blocked_disabled',
    no_folder: 'settings.folder_sync.blocked_no_folder',
    no_categories: 'settings.folder_sync.blocked_no_categories',
  };

  function categoryLabel(id: string): string {
    return t(CATEGORY_LABEL_KEYS[id] ?? id);
  }

  async function persist(patch: Partial<FolderSyncSettings>) {
    const ok = await settingsService.updateSettings('folderSync', patch);
    if (!ok) {
      errorMessage = t('settings.folder_sync.save_error');
      return;
    }
    errorMessage = null;
  }

  async function handleToggleEnabled() {
    await persist({ enabled: !enabled });
  }

  async function handleToggleCategory(id: string) {
    await persist({ categories: toggleFolderSyncCategory(categories, id) });
  }

  async function handleChooseFolder() {
    if (isPicking) return;
    isPicking = true;
    errorMessage = null;
    try {
      await setFocusLock(true);
      const picked = await open({
        directory: true,
        multiple: false,
        title: t('settings.folder_sync.choose_folder'),
      });
      if (!picked || typeof picked !== 'string') return;
      const report = await folderSyncValidate(picked);
      detectedPeers = report.peers.length;
      await persist({ folderPath: picked });
    } catch (err) {
      logService.warn(`Folder sync folder pick failed: ${err}`);
      errorMessage = t('settings.folder_sync.validate_error');
    } finally {
      await setFocusLock(false);
      isPicking = false;
    }
  }

  async function handleSyncNow() {
    errorMessage = null;
    try {
      await folderSyncService.syncNow();
    } catch (err) {
      errorMessage = err instanceof Error ? err.message : String(err);
    }
  }

  const blocked = $derived(folderSyncService.blockedReasonCode());
  const blockedHint = $derived(blocked ? t(BLOCKED_HINT_KEYS[blocked]) : null);
  const isSyncing = $derived(folderSyncService.status === 'syncing');
  const lastReport = $derived(folderSyncService.lastReport);
  const lastSyncedAt = $derived(folderSyncService.lastSyncedAt);
  const lastError = $derived(folderSyncService.lastError);
  const peerCount = $derived(lastReport ? lastReport.peerCount : detectedPeers);
</script>

<div class="section-header">{t('settings.folder_sync.title')}</div>

<div id="folder-sync" class="anchor-group">
  <SettingsCard>
    <SettingsRow
      label={t('settings.folder_sync.enable_label')}
      description={t('settings.folder_sync.enable_description')}
    >
      <Toggle checked={enabled} onchange={() => handleToggleEnabled()} />
    </SettingsRow>

    {#if enabled}
      <div class="warning-stack">
        <WarningBanner>{t('settings.folder_sync.plaintext_warning')}</WarningBanner>
        {#if cloudSyncEnabled}
          <WarningBanner>{t('settings.folder_sync.cloud_sync_warning')}</WarningBanner>
        {/if}
      </div>

      <SettingsRow
        label={t('settings.folder_sync.folder_label')}
        description={t('settings.folder_sync.folder_description')}
      >
        <div class="action-row">
          <Button onclick={handleChooseFolder} disabled={isPicking}>
            {folderPath
              ? t('settings.folder_sync.change_folder')
              : t('settings.folder_sync.choose_folder')}
          </Button>
        </div>
      </SettingsRow>

      {#if folderPath}
        <div class="folder-meta">
          <Icon name="folder" size={14} />
          <span class="folder-path" title={folderPath}>{folderPath}</span>
          <span class="folder-peers">
            {peerCount > 0
              ? t('settings.folder_sync.devices_found', { count: peerCount })
              : t('settings.folder_sync.devices_none')}
          </span>
        </div>
      {/if}

      <SettingsRow label={t('settings.folder_sync.categories_label')}>
        {#snippet below()}
          <div class="category-list">
            {#each DEFAULT_FOLDER_SYNC_CATEGORIES as id (id)}
              <label class="category-label">
                <Checkbox
                  checked={categories.includes(id)}
                  onchange={() => handleToggleCategory(id)}
                />
                <span>{categoryLabel(id)}</span>
              </label>
            {/each}
          </div>
        {/snippet}
      </SettingsRow>

      <SettingsRow label={t('settings.folder_sync.sync_now')}>
        <div class="action-row">
          <Button onclick={handleSyncNow} disabled={isSyncing || !!blocked}>
            {isSyncing ? t('settings.folder_sync.syncing') : t('settings.folder_sync.sync_now')}
          </Button>
          {#if blockedHint}
            <span class="status-text">{blockedHint}</span>
          {:else if errorMessage}
            <span class="status-text error">{errorMessage}</span>
          {:else if lastError}
            <span class="status-text error">{lastError}</span>
          {/if}
        </div>
      </SettingsRow>

      <div class="sync-meta">
        <span>
          {t('settings.folder_sync.last_sync')}: {lastSyncedAt
            ? lastSyncedAt.toLocaleString()
            : t('settings.folder_sync.never')}
        </span>
        {#if lastReport}
          <span>
            {t('settings.folder_sync.applied_count', {
              count: lastReport.appliedRecords.length,
            })}
          </span>
          {#if lastReport.conflicts > 0}
            <span class="warn">
              {t('settings.folder_sync.conflict_count', { count: lastReport.conflicts })}
            </span>
          {/if}
          {#if lastReport.warnings.length > 0}
            <span class="warn">
              {t('settings.folder_sync.warning_count', { count: lastReport.warnings.length })}
            </span>
          {/if}
        {/if}
      </div>
    {/if}
  </SettingsCard>
</div>

<style>
  .anchor-group {
    scroll-margin-top: var(--space-6);
  }

  .warning-stack {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: var(--space-3) var(--space-5);
    border-bottom: 1px solid var(--separator);
  }

  .action-row {
    display: flex;
    align-items: center;
    gap: var(--space-4);
  }

  .folder-meta {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-2) var(--space-5);
    border-bottom: 1px solid var(--separator);
    font-size: var(--font-size-xs);
    color: var(--text-secondary);
  }

  .folder-path {
    font-family: var(--font-mono);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .folder-peers {
    margin-left: auto;
    flex-shrink: 0;
  }

  .category-list {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: var(--space-3) var(--space-5);
  }

  .category-label {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    font-size: var(--font-size-md);
    color: var(--text-primary);
    cursor: default;
  }

  .status-text {
    font-size: var(--font-size-sm);
    font-family: var(--font-ui);
    color: var(--text-secondary);
  }

  .status-text.error {
    color: var(--accent-danger);
  }

  .sync-meta {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) var(--space-5);
    padding: var(--space-4) var(--space-5);
    font-size: var(--font-size-xs);
    color: var(--text-tertiary);
  }

  .sync-meta .warn {
    color: var(--accent-warning);
  }
</style>
