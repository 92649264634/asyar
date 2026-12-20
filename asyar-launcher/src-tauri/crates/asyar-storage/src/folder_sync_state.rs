//! Per-item folder-sync journal + global folder-sync state.
//!
//! Local-only metadata for the serverless folder-sync feature:
//!
//! - `folder_sync_journal` — one row per synced item key
//!   (`category_id`, `item_id`): last-known content hash, the HLC components
//!   of that version, and a tombstone flag.
//! - `folder_sync_state` — singleton row holding this device's folder-sync
//!   `device_id` (a UUID, stable across reopens) and the last successful
//!   sync timestamp.
//!
//! Neither table is ever synced itself — the shared sync folder carries
//! per-device snapshots. The journal is rebuilt wholesale for the enabled
//! categories after every merge; rows of disabled categories are never
//! touched (so toggling a category off never deletes its knowledge).
//!
//! All public functions operate on a borrowed `&Connection` and follow the
//! free-function style used elsewhere in `storage::*`.

use crate::error::AppError;
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

/// One row in the folder-sync journal. The HLC lives as three flat columns
/// so the schema stays obvious; the app crate reassembles [`Hlc`] on read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderJournalRow {
    pub category_id: String,
    pub item_id: String,
    pub content_hash: String,
    pub hlc_wall_ms: i64,
    pub hlc_counter: i64,
    pub hlc_device_id: String,
    pub is_tombstone: bool,
}

/// Idempotent. Creates both tables and seeds the singleton state row with a
/// fresh `device_id` UUID; re-runs preserve the existing id.
pub fn init_table(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_sync_journal (
            category_id   TEXT NOT NULL,
            item_id       TEXT NOT NULL,
            content_hash  TEXT NOT NULL,
            hlc_wall_ms   INTEGER NOT NULL,
            hlc_counter   INTEGER NOT NULL,
            hlc_device_id TEXT NOT NULL,
            is_tombstone  INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (category_id, item_id)
        );
        CREATE TABLE IF NOT EXISTS folder_sync_state (
            scope           TEXT PRIMARY KEY CHECK(scope = 'global'),
            device_id       TEXT NOT NULL,
            last_sync_at_ms INTEGER
        );",
    )
    .map_err(|e| AppError::Database(format!("Failed to init folder_sync tables: {e}")))?;

    let device_id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT OR IGNORE INTO folder_sync_state (scope, device_id, last_sync_at_ms)
         VALUES ('global', ?1, NULL)",
        params![device_id],
    )
    .map_err(|e| AppError::Database(format!("Failed to seed folder_sync_state: {e}")))?;

    Ok(())
}

/// The device id seeded at `init_table` time. Stable across reopens.
pub fn device_id(conn: &Connection) -> Result<String, AppError> {
    let row = conn
        .query_row(
            "SELECT device_id FROM folder_sync_state WHERE scope = 'global'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| AppError::Database(format!("Failed to read folder_sync device id: {e}")))?;
    row.ok_or_else(|| {
        AppError::Database("folder_sync_state singleton row missing — init_table not run?".into())
    })
}

/// Every journal row, sorted by `(category_id, item_id)` for deterministic
/// merges.
pub fn get_journal(conn: &Connection) -> Result<Vec<FolderJournalRow>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT category_id, item_id, content_hash, hlc_wall_ms, hlc_counter,
                    hlc_device_id, is_tombstone
               FROM folder_sync_journal
           ORDER BY category_id ASC, item_id ASC",
        )
        .map_err(|e| {
            AppError::Database(format!("Failed to prepare folder_sync journal query: {e}"))
        })?;

    let rows = stmt
        .query_map([], row_to_journal)
        .map_err(|e| AppError::Database(format!("Failed to query folder_sync journal: {e}")))?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| {
            AppError::Database(format!("Failed to read folder_sync journal row: {e}"))
        })?);
    }
    Ok(out)
}

/// Replace the journal rows of `categories` with `entries`, atomically.
/// Rows belonging to categories NOT in `categories` are left untouched.
pub fn replace_journal(
    conn: &Connection,
    categories: &[String],
    entries: &[FolderJournalRow],
) -> Result<(), AppError> {
    if categories.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction().map_err(|e| {
        AppError::Database(format!(
            "Failed to start folder_sync journal transaction: {e}"
        ))
    })?;

    for category in categories {
        tx.execute(
            "DELETE FROM folder_sync_journal WHERE category_id = ?1",
            params![category],
        )
        .map_err(|e| {
            AppError::Database(format!(
                "Failed to clear folder_sync journal for {category}: {e}"
            ))
        })?;
    }
    for entry in entries {
        tx.execute(
            "INSERT OR REPLACE INTO folder_sync_journal
                (category_id, item_id, content_hash, hlc_wall_ms, hlc_counter,
                 hlc_device_id, is_tombstone)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.category_id,
                entry.item_id,
                entry.content_hash,
                entry.hlc_wall_ms,
                entry.hlc_counter,
                entry.hlc_device_id,
                entry.is_tombstone as i64,
            ],
        )
        .map_err(|e| AppError::Database(format!("Failed to write folder_sync journal row: {e}")))?;
    }

    tx.commit()
        .map_err(|e| AppError::Database(format!("Failed to commit folder_sync journal: {e}")))
}

pub fn get_last_sync_at_ms(conn: &Connection) -> Result<Option<i64>, AppError> {
    conn.query_row(
        "SELECT last_sync_at_ms FROM folder_sync_state WHERE scope = 'global'",
        [],
        |row| row.get::<_, Option<i64>>(0),
    )
    .map_err(|e| AppError::Database(format!("Failed to read folder_sync last_sync_at_ms: {e}")))
}

pub fn set_last_sync_at_ms(conn: &Connection, now_ms: i64) -> Result<(), AppError> {
    let updated = conn
        .execute(
            "UPDATE folder_sync_state SET last_sync_at_ms = ?1 WHERE scope = 'global'",
            params![now_ms],
        )
        .map_err(|e| {
            AppError::Database(format!("Failed to update folder_sync last_sync_at_ms: {e}"))
        })?;
    if updated == 0 {
        return Err(AppError::Database(
            "folder_sync_state singleton row missing — init_table not run?".into(),
        ));
    }
    Ok(())
}

fn row_to_journal(row: &rusqlite::Row<'_>) -> rusqlite::Result<FolderJournalRow> {
    let is_tombstone: i64 = row.get(6)?;
    Ok(FolderJournalRow {
        category_id: row.get(0)?,
        item_id: row.get(1)?,
        content_hash: row.get(2)?,
        hlc_wall_ms: row.get(3)?,
        hlc_counter: row.get(4)?,
        hlc_device_id: row.get(5)?,
        is_tombstone: is_tombstone != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_table(&conn).unwrap();
        conn
    }

    fn row(
        cat: &str,
        id: &str,
        wall: i64,
        counter: i64,
        dev: &str,
        tombstone: bool,
    ) -> FolderJournalRow {
        FolderJournalRow {
            category_id: cat.into(),
            item_id: id.into(),
            content_hash: format!("hash-{cat}-{id}"),
            hlc_wall_ms: wall,
            hlc_counter: counter,
            hlc_device_id: dev.into(),
            is_tombstone: tombstone,
        }
    }

    fn cats(cs: &[&str]) -> Vec<String> {
        cs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn init_creates_tables_and_seeds_device_id() {
        let conn = setup();

        for table in ["folder_sync_journal", "folder_sync_state"] {
            let count: i32 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "{table} should exist");
        }

        let id = device_id(&conn).unwrap();
        assert!(!id.is_empty());
        assert_eq!(get_last_sync_at_ms(&conn).unwrap(), None);
    }

    #[test]
    fn device_id_is_stable_across_reinit() {
        let conn = setup();
        let id1 = device_id(&conn).unwrap();

        init_table(&conn).unwrap();
        init_table(&conn).unwrap();

        assert_eq!(device_id(&conn).unwrap(), id1);
    }

    #[test]
    fn journal_round_trips_all_columns() {
        let conn = setup();
        let entries = vec![row("snippets", "s1", 1_000, 2, "dev-a", false)];
        replace_journal(&conn, &cats(&["snippets"]), &entries).unwrap();

        let got = get_journal(&conn).unwrap();
        assert_eq!(got, entries);
    }

    #[test]
    fn get_journal_sorts_by_category_then_item() {
        let conn = setup();
        replace_journal(
            &conn,
            &cats(&["notes", "snippets"]),
            &[
                row("snippets", "z9", 1, 0, "dev-a", false),
                row("notes", "a1", 1, 0, "dev-a", false),
                row("snippets", "a1", 1, 0, "dev-a", false),
            ],
        )
        .unwrap();

        let keys: Vec<(String, String)> = get_journal(&conn)
            .unwrap()
            .into_iter()
            .map(|r| (r.category_id, r.item_id))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("notes".to_string(), "a1".to_string()),
                ("snippets".to_string(), "a1".to_string()),
                ("snippets".to_string(), "z9".to_string()),
            ]
        );
    }

    #[test]
    fn replace_journal_replaces_same_keys() {
        let conn = setup();
        replace_journal(
            &conn,
            &cats(&["snippets"]),
            &[row("snippets", "s1", 1, 0, "dev-a", false)],
        )
        .unwrap();
        replace_journal(
            &conn,
            &cats(&["snippets"]),
            &[row("snippets", "s1", 2, 3, "dev-b", true)],
        )
        .unwrap();

        let got = get_journal(&conn).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].hlc_wall_ms, 2);
        assert_eq!(got[0].hlc_device_id, "dev-b");
        assert!(got[0].is_tombstone);
    }

    #[test]
    fn replace_journal_preserves_disabled_category_rows() {
        let conn = setup();
        replace_journal(
            &conn,
            &cats(&["snippets", "notes"]),
            &[
                row("snippets", "s1", 1, 0, "dev-a", false),
                row("notes", "n1", 1, 0, "dev-a", false),
            ],
        )
        .unwrap();

        // A run with only "snippets" enabled: notes rows must survive.
        replace_journal(
            &conn,
            &cats(&["snippets"]),
            &[row("snippets", "s2", 2, 0, "dev-a", false)],
        )
        .unwrap();

        let keys: Vec<(String, String)> = get_journal(&conn)
            .unwrap()
            .into_iter()
            .map(|r| (r.category_id, r.item_id))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("notes".to_string(), "n1".to_string()),
                ("snippets".to_string(), "s2".to_string()),
            ],
            "s1 replaced by the new snippets rows, n1 untouched"
        );
    }

    #[test]
    fn last_sync_round_trips() {
        let conn = setup();
        assert_eq!(get_last_sync_at_ms(&conn).unwrap(), None);

        set_last_sync_at_ms(&conn, 42_000).unwrap();
        assert_eq!(get_last_sync_at_ms(&conn).unwrap(), Some(42_000));

        set_last_sync_at_ms(&conn, 43_000).unwrap();
        assert_eq!(get_last_sync_at_ms(&conn).unwrap(), Some(43_000));
    }
}
