//! Wire types shared by the folder-sync layers.
//!
//! [`DeviceSnapshot`] / [`SnapshotItem`] are the on-disk JSON shape written by
//! [`super::store`]. [`FolderItem`] and [`FolderJournalEntry`] are the
//! in-memory inputs the command layer assembles; [`MergeOutcome`] is what the
//! command layer persists back into the journal and reports to the frontend.

use serde::{Deserialize, Serialize};

use super::hlc::Hlc;

/// One local item in an enabled category; `content` is already JSON-stringified.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderItem {
    pub category_id: String,
    pub item_id: String,
    pub content: String,
}

/// One journal row: our knowledge of an item's last-known state.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderJournalEntry {
    pub category_id: String,
    pub item_id: String,
    pub content_hash: String,
    pub hlc: Hlc,
    pub deleted: bool,
}

/// One item inside a device snapshot file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotItem {
    pub category_id: String,
    pub item_id: String,
    pub content_hash: String,
    pub hlc: Hlc,
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
}

/// A device's snapshot file under `devices/<deviceId>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSnapshot {
    pub format_version: u32,
    pub device_id: String,
    pub saved_at_ms: i64,
    #[serde(default)]
    pub items: Vec<SnapshotItem>,
}

/// A record to apply locally after the merge (mirrors the specta wire type
/// so the command layer can convert mechanically).
#[derive(Debug, Clone, PartialEq)]
pub struct FolderApplyRecord {
    pub category_id: String,
    pub item_id: String,
    pub deleted: bool,
    pub content: Option<String>,
}

/// Pure merge result: what to apply locally, what to persist as our snapshot
/// and journal.
#[derive(Debug, Clone, Default)]
pub struct MergeOutcome {
    pub apply: Vec<FolderApplyRecord>,
    pub own_snapshot_items: Vec<SnapshotItem>,
    pub final_journal: Vec<FolderJournalEntry>,
    pub conflicts: u32,
    pub ignored_peer_items: u32,
}
