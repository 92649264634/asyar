//! Filesystem layer for the shared sync folder.
//!
//! Layout: `<folder>/asyar-sync/v1/devices/<deviceId>.json`. Writes are
//! atomic (tmp file + rename), and the reader only considers `*.json` files,
//! so half-written `.tmp-*` siblings from another device are invisible.

use std::path::{Path, PathBuf};

use crate::error::AppError;

use super::types::DeviceSnapshot;

pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
pub const SYNC_ROOT_DIR: &str = "asyar-sync/v1";
pub const DEVICES_DIR: &str = "devices";
/// Malformed or unexpectedly large snapshot files are skipped, not fatal.
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;

pub fn devices_dir(folder: &Path) -> PathBuf {
    folder.join(SYNC_ROOT_DIR).join(DEVICES_DIR)
}

pub async fn ensure_layout(folder: &Path) -> Result<(), AppError> {
    tokio::fs::create_dir_all(devices_dir(folder))
        .await
        .map_err(AppError::Io)
}

/// Verify the folder can be written to (create + delete a probe file).
pub async fn probe_writable(folder: &Path) -> Result<(), AppError> {
    let meta = tokio::fs::metadata(folder).await.map_err(AppError::Io)?;
    if !meta.is_dir() {
        return Err(AppError::Validation(format!(
            "not a directory: {}",
            folder.display()
        )));
    }
    ensure_layout(folder).await?;
    let probe = devices_dir(folder).join(format!(".probe-{}", std::process::id()));
    tokio::fs::write(&probe, b"asyar folder sync probe")
        .await
        .map_err(AppError::Io)?;
    match tokio::fs::remove_file(&probe).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = tokio::fs::remove_file(&probe).await;
            Err(AppError::Io(e))
        }
    }
}

pub async fn read_peer_snapshots(
    folder: &Path,
    own_device_id: &str,
) -> Result<(Vec<DeviceSnapshot>, Vec<String>), AppError> {
    let dir = devices_dir(folder);
    let mut peers = Vec::new();
    let mut warnings = Vec::new();

    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((peers, warnings)),
        Err(e) => return Err(AppError::Io(e)),
    };
    while let Some(entry) = entries.next_entry().await.map_err(AppError::Io)? {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Only exactly-named `*.json` files count: in-flight `.json.tmp-<pid>`
        // writes from other devices are invisible by construction.
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if stem == own_device_id {
            continue;
        }
        match read_one(&path).await {
            Ok(Some(snapshot)) => peers.push(snapshot),
            Ok(None) => warnings.push(format!("Skipped invalid snapshot file: {name}")),
            Err(_) => warnings.push(format!("Skipped unreadable snapshot file: {name}")),
        }
    }
    peers.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    Ok((peers, warnings))
}

pub async fn write_own_snapshot(folder: &Path, snapshot: &DeviceSnapshot) -> Result<(), AppError> {
    validate_device_id(&snapshot.device_id)?;
    ensure_layout(folder).await?;
    let dir = devices_dir(folder);
    let json = serde_json::to_string_pretty(snapshot).map_err(AppError::Json)?;

    let tmp = dir.join(format!(
        "{}.json.tmp-{}",
        snapshot.device_id,
        std::process::id()
    ));
    let final_path = dir.join(format!("{}.json", snapshot.device_id));
    tokio::fs::write(&tmp, json.as_bytes())
        .await
        .map_err(AppError::Io)?;
    if let Err(e) = tokio::fs::rename(&tmp, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(AppError::Io(e));
    }
    Ok(())
}

async fn read_one(path: &Path) -> Result<Option<DeviceSnapshot>, AppError> {
    let meta = tokio::fs::metadata(path).await.map_err(AppError::Io)?;
    if meta.len() > MAX_SNAPSHOT_BYTES {
        return Ok(None);
    }
    let bytes = tokio::fs::read(path).await.map_err(AppError::Io)?;
    let Ok(snapshot) = serde_json::from_slice::<DeviceSnapshot>(&bytes) else {
        return Ok(None);
    };
    if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
        return Ok(None);
    }
    Ok(Some(snapshot))
}

fn validate_device_id(id: &str) -> Result<(), AppError> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Err(AppError::Validation(format!("invalid device id: {id:?}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::folder::hlc::Hlc;
    use crate::sync::folder::types::SnapshotItem;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFolder(PathBuf);

    impl TempFolder {
        fn new(name: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "asyar-folder-sync-store-{}-{}-{unique}",
                name,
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

    fn snapshot(device_id: &str, items: Vec<SnapshotItem>) -> DeviceSnapshot {
        DeviceSnapshot {
            format_version: SNAPSHOT_FORMAT_VERSION,
            device_id: device_id.into(),
            saved_at_ms: 1_000,
            items,
        }
    }

    fn item(cat: &str, id: &str, h: Hlc) -> SnapshotItem {
        SnapshotItem {
            category_id: cat.into(),
            item_id: id.into(),
            content_hash: "abc".into(),
            hlc: h,
            deleted: false,
            payload: Some("{}".into()),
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
    fn write_then_read_round_trips_own_snapshot() {
        run(async {
            let dir = TempFolder::new("roundtrip");
            let snap = snapshot(
                "dev-a",
                vec![item("snippets", "s1", Hlc::now("dev-a", 1_000))],
            );

            write_own_snapshot(&dir.0, &snap).await.unwrap();
            let (peers, warnings) = read_peer_snapshots(&dir.0, "dev-a").await.unwrap();

            assert!(
                peers.is_empty(),
                "own snapshot must not be read back as peer"
            );
            assert!(warnings.is_empty());

            let (peers, _) = read_peer_snapshots(&dir.0, "other-device").await.unwrap();
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].device_id, "dev-a");
            assert_eq!(peers[0].saved_at_ms, 1_000);
            assert_eq!(peers[0].items.len(), 1);
            assert_eq!(peers[0].items[0].item_id, "s1");
        });
    }

    #[test]
    fn rewrite_replaces_previous_snapshot() {
        run(async {
            let dir = TempFolder::new("rewrite");
            write_own_snapshot(&dir.0, &snapshot("dev-a", vec![]))
                .await
                .unwrap();
            let snap2 = snapshot("dev-a", vec![item("notes", "n1", Hlc::now("dev-a", 2_000))]);
            write_own_snapshot(&dir.0, &snap2).await.unwrap();

            let (peers, warnings) = read_peer_snapshots(&dir.0, "dev-b").await.unwrap();
            assert!(warnings.is_empty());
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].items.len(), 1);
            assert_eq!(peers[0].items[0].category_id, "notes");
            assert_eq!(peers[0].saved_at_ms, 1_000);
        });
    }

    #[test]
    fn read_skips_foreign_tmp_and_malformed_files() {
        run(async {
            let dir = TempFolder::new("skip-junk");
            write_own_snapshot(&dir.0, &snapshot("dev-a", vec![]))
                .await
                .unwrap();

            let devices = devices_dir(&dir.0);
            // Half-written file from another process's in-flight write.
            std::fs::write(devices.join("dev-b.json.tmp-1234"), "{\"partial").unwrap();
            // Not a JSON snapshot at all.
            std::fs::write(devices.join("dev-c.json"), "{ not json }").unwrap();
            // Wrong format version.
            std::fs::write(
                devices.join("dev-d.json"),
                r#"{"formatVersion":99,"deviceId":"dev-d","savedAtMs":0,"items":[]}"#,
            )
            .unwrap();
            // Not a .json file.
            std::fs::write(devices.join("notes.txt"), "ignore me").unwrap();

            let (peers, warnings) = read_peer_snapshots(&dir.0, "dev-z").await.unwrap();

            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].device_id, "dev-a");
            assert_eq!(
                warnings.len(),
                2,
                "malformed JSON and bad format version are warned"
            );
        });
    }

    #[test]
    fn read_on_missing_folder_returns_empty() {
        run(async {
            let dir = TempFolder::new("missing");
            let (peers, warnings) = read_peer_snapshots(&dir.0.join("does-not-exist"), "dev-a")
                .await
                .unwrap();
            assert!(peers.is_empty());
            assert!(warnings.is_empty());
        });
    }

    #[test]
    fn ensure_layout_creates_devices_dir() {
        run(async {
            let dir = TempFolder::new("layout");
            ensure_layout(&dir.0).await.unwrap();
            assert!(devices_dir(&dir.0).is_dir());
        });
    }

    #[test]
    fn probe_writable_succeeds_and_cleans_up() {
        run(async {
            let dir = TempFolder::new("probe");
            ensure_layout(&dir.0).await.unwrap();
            probe_writable(&dir.0).await.unwrap();
            let leftovers: Vec<_> = std::fs::read_dir(devices_dir(&dir.0)).unwrap().collect();
            assert!(leftovers.is_empty(), "probe file must be removed");
        });
    }

    #[test]
    fn probe_writable_fails_on_nonexistent_parent() {
        run(async {
            let dir = TempFolder::new("probe-fail");
            let result = probe_writable(&dir.0.join("no-such-dir")).await;
            assert!(result.is_err());
        });
    }

    #[test]
    fn write_rejects_device_id_with_path_separators() {
        run(async {
            let dir = TempFolder::new("path-safety");
            let result = write_own_snapshot(&dir.0, &snapshot("../evil", vec![])).await;
            assert!(result.is_err());
            assert!(
                !dir.0.join("evil.json").exists(),
                "device id must not escape the devices dir"
            );
            assert!(
                !dir.0.join("..").join("evil.json").exists(),
                "nothing may be written outside the sync folder"
            );
        });
    }
}
