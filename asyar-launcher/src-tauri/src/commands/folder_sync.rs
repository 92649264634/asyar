//! Tauri command layer for serverless folder sync (Layer 4d).
//!
//! Two commands wrap the pure orchestration in [`crate::sync::folder`]:
//!
//! - [`folder_sync_validate`] probes the chosen folder for writability and
//!   lists the peer devices currently visible there.
//! - [`folder_sync_run`] performs one merge pass: read peers → pure LWW merge
//!   → apply decisions → persist journal + last-sync stamp → write the own
//!   snapshot. The journal (`crate::storage::folder_sync_state`) is rebuilt
//!   wholesale for the enabled categories; rows of disabled categories are
//!   never touched.
//!
//! The run command's core lives in [`folder_sync_run_inner`] so tests can
//! drive it against an in-memory SQLite connection without a Tauri runtime.

use crate::error::AppError;
use crate::storage::folder_sync_state::{self, FolderJournalRow};
use crate::storage::DataStore;
use crate::sync::folder::hlc::Hlc;
use crate::sync::folder::{self, FolderItem, FolderJournalEntry};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

// ── DTOs ─────────────────────────────────────────────────────────────────────

/// Wire form of one local item from the TS providers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderItemWire {
    pub category_id: String,
    pub item_id: String,
    pub content: String,
}

/// Result of [`folder_sync_validate`]: the peer devices currently visible
/// in the folder (device ids only, for the settings UI).
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FolderSyncValidateReport {
    pub peers: Vec<String>,
}

/// One record applied locally by the merge (mirrors the internal
/// [`FolderApplyRecord`]).
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FolderAppliedRecord {
    pub category_id: String,
    pub item_id: String,
    pub deleted: bool,
    pub content: Option<String>,
}

/// Result of one [`folder_sync_run`] pass.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FolderSyncReport {
    pub applied_records: Vec<FolderAppliedRecord>,
    pub conflicts: u32,
    pub peer_count: usize,
    pub warnings: Vec<String>,
    pub saved_at_ms: i64,
    pub device_id: String,
    pub local_item_count: usize,
}

// ── Commands ─────────────────────────────────────────────────────────────────

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[tauri::command]
pub async fn folder_sync_validate(
    folder_path: String,
) -> Result<FolderSyncValidateReport, AppError> {
    let folder = PathBuf::from(&folder_path);
    folder::store::probe_writable(&folder).await?;
    let (peers, _warnings) = folder::store::read_peer_snapshots(&folder, "").await?;
    Ok(FolderSyncValidateReport {
        peers: peers.into_iter().map(|p| p.device_id).collect(),
    })
}

#[tauri::command]
pub async fn folder_sync_run(
    folder_path: String,
    categories: Vec<String>,
    items: Vec<FolderItemWire>,
    data_store: State<'_, DataStore>,
) -> Result<FolderSyncReport, AppError> {
    folder_sync_run_inner(&folder_path, &categories, &items, &data_store, now_ms()).await
}

pub(crate) async fn folder_sync_run_inner(
    folder_path: &str,
    categories: &[String],
    items: &[FolderItemWire],
    data_store: &DataStore,
    now_ms: i64,
) -> Result<FolderSyncReport, AppError> {
    if categories.is_empty() {
        return Err(AppError::Validation(
            "folder sync requires at least one enabled category".into(),
        ));
    }

    // DB handles must not live across the await below (rusqlite connections
    // are not Send), so every touch is scoped like the cloud sync command.
    let device_id: String;
    let journal: Vec<FolderJournalEntry>;
    {
        let conn = data_store.conn()?;
        device_id = folder_sync_state::device_id(&conn)?;
        journal = folder_sync_state::get_journal(&conn)?
            .into_iter()
            .map(journal_entry_from_row)
            .collect::<Result<_, _>>()?;
    }

    let local_items: Vec<FolderItem> = items
        .iter()
        .map(|w| FolderItem {
            category_id: w.category_id.clone(),
            item_id: w.item_id.clone(),
            content: w.content.clone(),
        })
        .collect();

    let outcome = folder::sync_folder(
        std::path::Path::new(folder_path),
        &device_id,
        now_ms,
        categories,
        &local_items,
        &journal,
    )
    .await?;

    {
        let conn = data_store.conn()?;
        let final_rows: Vec<FolderJournalRow> = outcome
            .merge
            .final_journal
            .iter()
            .map(journal_row_from_entry)
            .collect();
        folder_sync_state::replace_journal(&conn, categories, &final_rows)?;
        folder_sync_state::set_last_sync_at_ms(&conn, now_ms)?;
    }

    Ok(FolderSyncReport {
        applied_records: outcome
            .merge
            .apply
            .iter()
            .map(|a| FolderAppliedRecord {
                category_id: a.category_id.clone(),
                item_id: a.item_id.clone(),
                deleted: a.deleted,
                content: a.content.clone(),
            })
            .collect(),
        conflicts: outcome.merge.conflicts,
        peer_count: outcome.peer_count,
        warnings: outcome.warnings,
        saved_at_ms: now_ms,
        device_id,
        local_item_count: items.len(),
    })
}

// ── Journal conversion (storage rows ↔ merge entries) ────────────────────────

fn journal_entry_from_row(row: FolderJournalRow) -> Result<FolderJournalEntry, AppError> {
    let counter = u32::try_from(row.hlc_counter).map_err(|_| {
        AppError::Validation(format!(
            "invalid hlc_counter in folder sync journal row: {}",
            row.hlc_counter
        ))
    })?;
    Ok(FolderJournalEntry {
        category_id: row.category_id,
        item_id: row.item_id,
        content_hash: row.content_hash,
        hlc: Hlc {
            wall_ms: row.hlc_wall_ms,
            counter,
            device_id: row.hlc_device_id,
        },
        deleted: row.is_tombstone,
    })
}

fn journal_row_from_entry(entry: &FolderJournalEntry) -> FolderJournalRow {
    FolderJournalRow {
        category_id: entry.category_id.clone(),
        item_id: entry.item_id.clone(),
        content_hash: entry.content_hash.clone(),
        hlc_wall_ms: entry.hlc.wall_ms,
        hlc_counter: entry.hlc.counter as i64,
        hlc_device_id: entry.hlc.device_id.clone(),
        is_tombstone: entry.deleted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::create_test_store;
    use crate::sync::folder::merge::compute_hash_hex;
    use crate::sync::folder::types::{DeviceSnapshot, SnapshotItem};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFolder(std::path::PathBuf);

    impl TempFolder {
        fn new(name: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "asyar-folder-sync-commands-{name}-{}-{unique}",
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

    fn peer_snapshot(device: &str, cat: &str, id: &str, content: &str, hlc: Hlc) -> DeviceSnapshot {
        DeviceSnapshot {
            format_version: folder::store::SNAPSHOT_FORMAT_VERSION,
            device_id: device.into(),
            saved_at_ms: 1_000,
            items: vec![SnapshotItem {
                category_id: cat.into(),
                item_id: id.into(),
                content_hash: compute_hash_hex(content),
                hlc,
                deleted: false,
                payload: Some(content.into()),
            }],
        }
    }

    fn wire(cat: &str, id: &str, content: &str) -> FolderItemWire {
        FolderItemWire {
            category_id: cat.into(),
            item_id: id.into(),
            content: content.into(),
        }
    }

    const SNIPPETS: &[&str] = &["snippets"];

    #[test]
    fn run_applies_peer_items_and_persists_state() {
        run(async {
            let folder = TempFolder::new("cmd-apply");
            folder::store::write_own_snapshot(
                &folder.0,
                &peer_snapshot(
                    "dev-a",
                    "snippets",
                    "s1",
                    "{\"v\":1}",
                    Hlc::now("dev-a", 1_000),
                ),
            )
            .await
            .unwrap();

            let store = create_test_store();
            let categories: Vec<String> = SNIPPETS.iter().map(|s| s.to_string()).collect();
            let report =
                folder_sync_run_inner(folder.0.to_str().unwrap(), &categories, &[], &store, 2_000)
                    .await
                    .unwrap();

            assert_eq!(report.peer_count, 1);
            assert!(report.warnings.is_empty());
            assert_eq!(report.applied_records.len(), 1);
            assert_eq!(report.applied_records[0].item_id, "s1");
            assert_eq!(
                report.applied_records[0].content.as_deref(),
                Some("{\"v\":1}")
            );
            assert_eq!(report.local_item_count, 0);
            assert_eq!(report.saved_at_ms, 2_000);
            assert!(!report.device_id.is_empty());

            let conn = store.conn().unwrap();
            let journal = folder_sync_state::get_journal(&conn).unwrap();
            assert_eq!(journal.len(), 1);
            assert_eq!(journal[0].hlc_device_id, "dev-a");
            assert_eq!(journal[0].hlc_wall_ms, 1_000);
            assert_eq!(
                folder_sync_state::get_last_sync_at_ms(&conn).unwrap(),
                Some(2_000)
            );

            // The own snapshot file exists and is visible to dev-a.
            let (peers, _) = folder::store::read_peer_snapshots(&folder.0, "dev-a")
                .await
                .unwrap();
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].device_id, report.device_id);
            assert_eq!(peers[0].items.len(), 1);
        });
    }

    #[test]
    fn run_rejects_empty_categories() {
        run(async {
            let store = create_test_store();
            let err = folder_sync_run_inner("some/folder", &[], &[], &store, 1_000)
                .await
                .unwrap_err();
            assert!(matches!(err, AppError::Validation(_)));
        });
    }

    #[test]
    fn run_persists_local_items_and_keeps_hlc_when_unchanged() {
        run(async {
            let folder = TempFolder::new("cmd-push");
            let store = create_test_store();
            let categories: Vec<String> = SNIPPETS.iter().map(|s| s.to_string()).collect();
            let items = vec![wire("snippets", "s1", "{\"v\":1}")];

            let report = folder_sync_run_inner(
                folder.0.to_str().unwrap(),
                &categories,
                &items,
                &store,
                3_000,
            )
            .await
            .unwrap();

            assert!(report.applied_records.is_empty());
            let conn = store.conn().unwrap();
            let journal = folder_sync_state::get_journal(&conn).unwrap();
            assert_eq!(journal.len(), 1);
            assert_eq!(journal[0].hlc_wall_ms, 3_000);
            assert_eq!(journal[0].hlc_device_id, report.device_id);
            assert!(!journal[0].is_tombstone);

            // Unchanged content on the next run keeps the original HLC.
            folder_sync_run_inner(
                folder.0.to_str().unwrap(),
                &categories,
                &items,
                &store,
                4_000,
            )
            .await
            .unwrap();
            let conn = store.conn().unwrap();
            let journal = folder_sync_state::get_journal(&conn).unwrap();
            assert_eq!(
                journal[0].hlc_wall_ms, 3_000,
                "unchanged item must not bump"
            );
        });
    }

    #[test]
    fn validate_reports_visible_peers() {
        run(async {
            let folder = TempFolder::new("cmd-validate");
            folder::store::write_own_snapshot(
                &folder.0,
                &peer_snapshot("dev-a", "snippets", "s1", "{}", Hlc::now("dev-a", 1_000)),
            )
            .await
            .unwrap();

            let report = folder_sync_validate(folder.0.to_str().unwrap().to_string())
                .await
                .unwrap();
            assert_eq!(report.peers, vec!["dev-a".to_string()]);
        });
    }

    #[test]
    fn validate_fails_for_nonexistent_folder() {
        run(async {
            let err = folder_sync_validate("Z:/definitely/not/here".to_string())
                .await
                .unwrap_err();
            assert!(matches!(err, AppError::Io(_)));
        });
    }

    #[test]
    fn journal_row_conversion_round_trips() {
        let entry = FolderJournalEntry {
            category_id: "snippets".into(),
            item_id: "s1".into(),
            content_hash: "abc".into(),
            hlc: Hlc {
                wall_ms: 42,
                counter: 7,
                device_id: "dev-a".into(),
            },
            deleted: true,
        };
        let row = journal_row_from_entry(&entry);
        let back = journal_entry_from_row(row).unwrap();
        assert_eq!(back, entry);
    }

    #[test]
    fn journal_row_conversion_rejects_negative_counter() {
        let row = FolderJournalRow {
            category_id: "snippets".into(),
            item_id: "s1".into(),
            content_hash: "abc".into(),
            hlc_wall_ms: 1,
            hlc_counter: -1,
            hlc_device_id: "dev-a".into(),
            is_tombstone: false,
        };
        assert!(matches!(
            journal_entry_from_row(row),
            Err(AppError::Validation(_))
        ));
    }
}
