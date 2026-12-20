//! Serverless multi-device sync through a shared local folder (Layer 4d).
//!
//! Each device keeps one snapshot file under
//! `<folder>/asyar-sync/v1/devices/<deviceId>.json` and only ever writes its
//! own file (atomically, tmp + rename). A sync run reads every peer snapshot,
//! merges per-item state with a hybrid logical clock (HLC) last-write-wins,
//! applies winning remote records locally, and rewrites the own snapshot.
//! No server, no encryption at rest — the sync folder's access controls are
//! the security boundary (see the P1 design notes in the PR).
//!
//! The decision logic in [`merge`] is pure (no I/O); [`store`] owns the
//! filesystem, and [`sync_folder`] wires them together. The Tauri command
//! layer in `commands/folder_sync.rs` owns the journal (SQLite) round-trip.

pub mod hlc;
pub mod merge;
pub mod store;
pub mod types;

use crate::error::AppError;
use std::path::Path;

pub use types::{FolderItem, FolderJournalEntry, MergeOutcome};

/// Full outcome of one folder-sync pass, ready for the command layer to
/// persist (`merge.final_journal`) and report to the frontend.
pub struct FolderSyncOutcome {
    pub merge: MergeOutcome,
    pub peer_count: usize,
    pub warnings: Vec<String>,
}

/// One sync pass against a shared folder.
///
/// Pure decision logic (in `merge::merge`) is sandwiched between the two
/// filesystem touches: read peer snapshots first, write the own snapshot
/// last. The caller (command layer) owns the SQLite journal and the device
/// id; this function stays DB-free so tests can drive it with temp dirs.
pub async fn sync_folder(
    folder: &Path,
    own_device_id: &str,
    now_ms: i64,
    enabled_categories: &[String],
    local_items: &[FolderItem],
    journal: &[FolderJournalEntry],
) -> Result<FolderSyncOutcome, AppError> {
    store::ensure_layout(folder).await?;
    let (peers, warnings) = store::read_peer_snapshots(folder, own_device_id).await?;
    let peer_count = peers.len();

    let enabled: Vec<&str> = enabled_categories.iter().map(String::as_str).collect();
    let merge_input = merge::MergeInput {
        own_device_id,
        now_ms,
        enabled_categories: &enabled,
        local_items,
        journal,
        peers: &peers,
    };
    let outcome = merge::merge(&merge_input);

    let own_snapshot = types::DeviceSnapshot {
        format_version: store::SNAPSHOT_FORMAT_VERSION,
        device_id: own_device_id.to_string(),
        saved_at_ms: now_ms,
        items: outcome.own_snapshot_items.clone(),
    };
    store::write_own_snapshot(folder, &own_snapshot).await?;

    Ok(FolderSyncOutcome {
        merge: outcome,
        peer_count,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::folder::hlc::Hlc;
    use crate::sync::folder::types::{FolderItem, FolderJournalEntry, SnapshotItem};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFolder(std::path::PathBuf);

    impl TempFolder {
        fn new(name: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "asyar-folder-sync-orchestrator-{name}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn full_cycle_between_two_devices() {
        run(async {
            let folder = TempFolder::new("cycle");
            let categories = ["snippets".to_string()];

            // ── Device A's first snapshot, written directly to the folder ──
            let a_item = SnapshotItem {
                category_id: "snippets".into(),
                item_id: "s1".into(),
                content_hash: crate::sync::folder::merge::compute_hash_hex("{\"v\":1}"),
                hlc: Hlc::now("dev-a", 1_000),
                deleted: false,
                payload: Some("{\"v\":1}".into()),
            };
            store::write_own_snapshot(
                &folder.0,
                &types::DeviceSnapshot {
                    format_version: store::SNAPSHOT_FORMAT_VERSION,
                    device_id: "dev-a".into(),
                    saved_at_ms: 1_000,
                    items: vec![a_item],
                },
            )
            .await
            .unwrap();

            // ── Device B pulls A's item ─────────────────────────────────────
            let outcome = sync_folder(&folder.0, "dev-b", 2_000, &categories, &[], &[])
                .await
                .unwrap();

            assert_eq!(outcome.peer_count, 1);
            assert!(outcome.warnings.is_empty());
            assert_eq!(outcome.merge.apply.len(), 1);
            assert_eq!(outcome.merge.apply[0].item_id, "s1");
            assert_eq!(outcome.merge.apply[0].content.as_deref(), Some("{\"v\":1}"));
            assert_eq!(outcome.merge.final_journal.len(), 1);
            assert_eq!(
                outcome.merge.final_journal[0].hlc,
                Hlc::now("dev-a", 1_000),
                "B adopts A's HLC as-is"
            );

            // B's snapshot file now exists on disk and carries the item.
            let (peers, _) = store::read_peer_snapshots(&folder.0, "dev-a")
                .await
                .unwrap();
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].device_id, "dev-b");
            assert_eq!(peers[0].items.len(), 1);

            // ── Device B edits and pushes ───────────────────────────────────
            let journal = outcome.merge.final_journal;
            let items = vec![FolderItem {
                category_id: "snippets".into(),
                item_id: "s1".into(),
                content: "{\"v\":2}".into(),
            }];
            let outcome_b = sync_folder(&folder.0, "dev-b", 2_000, &categories, &items, &journal)
                .await
                .unwrap();

            assert!(outcome_b.merge.apply.is_empty());
            assert_eq!(outcome_b.merge.final_journal.len(), 1);
            assert_eq!(
                outcome_b.merge.final_journal[0].hlc,
                Hlc::now("dev-b", 2_000),
                "B's edit bumps A's HLC with B's device id"
            );
            assert_eq!(
                outcome_b.merge.final_journal[0].content_hash,
                crate::sync::folder::merge::compute_hash_hex("{\"v\":2}")
            );

            // ── Device A pulls B's edit ─────────────────────────────────────
            let outcome_a = sync_folder(&folder.0, "dev-a", 3_000, &categories, &[], &[])
                .await
                .unwrap();

            assert_eq!(outcome_a.merge.apply.len(), 1);
            assert_eq!(
                outcome_a.merge.apply[0].content.as_deref(),
                Some("{\"v\":2}")
            );
            assert_eq!(
                outcome_a.merge.final_journal[0].hlc,
                Hlc::now("dev-b", 2_000)
            );
        });
    }

    #[test]
    fn only_enabled_categories_are_synced_and_written() {
        run(async {
            let folder = TempFolder::new("categories");
            let categories = vec!["snippets".to_string()];

            let notes_item = SnapshotItem {
                category_id: "notes".into(),
                item_id: "n1".into(),
                content_hash: "h".into(),
                hlc: Hlc::now("dev-a", 1_000),
                deleted: false,
                payload: Some("{}".into()),
            };
            store::write_own_snapshot(
                &folder.0,
                &types::DeviceSnapshot {
                    format_version: store::SNAPSHOT_FORMAT_VERSION,
                    device_id: "dev-a".into(),
                    saved_at_ms: 1_000,
                    items: vec![notes_item],
                },
            )
            .await
            .unwrap();

            let outcome = sync_folder(
                &folder.0,
                "dev-b",
                2_000,
                &categories,
                &[FolderItem {
                    category_id: "notes".into(),
                    item_id: "n9".into(),
                    content: "{}".into(),
                }],
                &[FolderJournalEntry {
                    category_id: "notes".into(),
                    item_id: "n9".into(),
                    content_hash: "h".into(),
                    hlc: Hlc::now("dev-b", 500),
                    deleted: false,
                }],
            )
            .await
            .unwrap();

            assert!(outcome.merge.apply.is_empty());
            assert!(
                outcome.merge.own_snapshot_items.is_empty(),
                "disabled categories never enter the own snapshot"
            );
            assert!(outcome.merge.final_journal.is_empty());
        });
    }
}
