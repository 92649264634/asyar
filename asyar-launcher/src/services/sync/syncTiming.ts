// asyar-launcher/src/services/sync/syncTiming.ts

/**
 * Steady-tick interval for sync services: 60 s per the delta-sync spec
 * (`docs/superpowers/specs/2026-05-03-delta-sync-cloud-sync.md`, "Sync
 * Triggering"). Shared by cloud sync and serverless folder sync so the
 * two periodic timers can never drift apart.
 */
export const PERIODIC_SYNC_INTERVAL_MS = 60 * 1000;
