//! Pure per-item merge across peer snapshots — no I/O.
//!
//! One LWW decision per item key `(category_id, item_id)`: compare the own
//! state (local items + journal) against the best peer state by HLC total
//! order. Winning peer records become [`MergeOutcome::apply`]; the own
//! snapshot and the journal are rebuilt wholesale for the enabled categories.
//!
//! Invariants:
//! - Journal rows for disabled categories are never tombstoned or dropped by
//!   the merge itself — the caller filters first, and `final_journal` only
//!   covers enabled categories.
//! - A peer tombstone older than [`TOMBSTONE_TTL_MS`] is treated as absent,
//!   so data deleted long ago does not resurrect onto a fresh device.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

use super::hlc::Hlc;
use super::types::{
    DeviceSnapshot, FolderApplyRecord, FolderItem, FolderJournalEntry, MergeOutcome, SnapshotItem,
};

/// Tombstones older than this are pruned and treated as absent.
pub const TOMBSTONE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub struct MergeInput<'a> {
    pub own_device_id: &'a str,
    pub now_ms: i64,
    pub enabled_categories: &'a [&'a str],
    pub local_items: &'a [FolderItem],
    pub journal: &'a [FolderJournalEntry],
    pub peers: &'a [DeviceSnapshot],
}

/// SHA-256 of the exact payload bytes, hex-encoded.
pub fn compute_hash_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Our own state for one item key during the merge.
struct OwnEntry {
    hash: String,
    hlc: Hlc,
    deleted: bool,
    payload: Option<String>,
}

pub fn merge(input: &MergeInput) -> MergeOutcome {
    let now_ms = input.now_ms;
    let enabled = input.enabled_categories;
    let in_category = |cat: &str| enabled.contains(&cat);

    // ── Journal knowledge, enabled categories only ──────────────────────────
    let mut journal_map: BTreeMap<(String, String), FolderJournalEntry> = BTreeMap::new();
    for entry in input.journal {
        if !in_category(&entry.category_id) {
            continue;
        }
        journal_map.insert(
            (entry.category_id.clone(), entry.item_id.clone()),
            entry.clone(),
        );
    }

    // ── Best peer state per key ─────────────────────────────────────────────
    let mut peer_best: BTreeMap<(String, String), SnapshotItem> = BTreeMap::new();
    let mut ignored_peer_items: u32 = 0;
    for peer in input.peers {
        for item in &peer.items {
            if !in_category(&item.category_id) {
                continue;
            }
            if item.deleted {
                // Expired tombstones are absent: they must not resurrect data
                // onto a device that never saw the delete.
                if now_ms - item.hlc.wall_ms > TOMBSTONE_TTL_MS {
                    continue;
                }
            } else if item.payload.is_none() {
                ignored_peer_items += 1;
                continue;
            }
            let key = (item.category_id.clone(), item.item_id.clone());
            let slot = peer_best.entry(key).or_insert_with(|| item.clone());
            if item.hlc.cmp_total(&slot.hlc) == Ordering::Greater {
                *slot = item.clone();
            }
        }
    }

    // ── Own state: local items + surviving journal tombstones ───────────────
    let mut own_map: BTreeMap<(String, String), OwnEntry> = BTreeMap::new();
    for item in input.local_items {
        if !in_category(&item.category_id) {
            continue;
        }
        let hash = compute_hash_hex(&item.content);
        let key = (item.category_id.clone(), item.item_id.clone());
        let hlc = match journal_map.get(&key) {
            // Unchanged content keeps its HLC; changed content bumps it.
            Some(j) if !j.deleted && j.content_hash == hash => j.hlc.clone(),
            Some(j) if !j.deleted => j.hlc.bump(input.own_device_id, now_ms),
            // Tombstoned then re-created locally: a fresh version.
            Some(_) => Hlc::now(input.own_device_id, now_ms),
            // No knowledge: adopt an equal-hash peer HLC (reinstall safety)
            // or start fresh.
            None => match peer_best.get(&key) {
                Some(p) if !p.deleted && p.content_hash == hash => p.hlc.clone(),
                _ => Hlc::now(input.own_device_id, now_ms),
            },
        };
        own_map.insert(
            key,
            OwnEntry {
                hash,
                hlc,
                deleted: false,
                payload: Some(item.content.clone()),
            },
        );
    }
    for ((cat, id), entry) in &journal_map {
        if !entry.deleted {
            // P1: local deletes are not inferred. An alive journal row whose
            // local item is gone is dropped, not tombstoned, so a transient
            // provider gap can never delete data on peer devices.
            continue;
        }
        let key = (cat.clone(), id.clone());
        if own_map.contains_key(&key) {
            continue;
        }
        if now_ms - entry.hlc.wall_ms > TOMBSTONE_TTL_MS {
            continue;
        }
        own_map.insert(
            key,
            OwnEntry {
                hash: entry.content_hash.clone(),
                hlc: entry.hlc.clone(),
                deleted: true,
                payload: None,
            },
        );
    }

    // ── One LWW decision per key ────────────────────────────────────────────
    let mut apply: Vec<FolderApplyRecord> = Vec::new();
    let mut own_snapshot_items: Vec<SnapshotItem> = Vec::new();
    let mut final_journal: Vec<FolderJournalEntry> = Vec::new();
    let mut conflicts: u32 = 0;

    let mut all_keys: Vec<(String, String)> = own_map.keys().cloned().collect();
    all_keys.extend(peer_best.keys().cloned());
    all_keys.sort();
    all_keys.dedup();

    for key in all_keys {
        let (own, peer) = (own_map.get(&key), peer_best.get(&key));
        match (own, peer) {
            (None, Some(p)) => {
                if p.deleted {
                    // A tombstone for an item we never had: nothing to apply.
                    continue;
                }
                apply.push(FolderApplyRecord {
                    category_id: p.category_id.clone(),
                    item_id: p.item_id.clone(),
                    deleted: false,
                    content: p.payload.clone(),
                });
                // The snapshot is our full knowledge state, not just local
                // edits: adopted items enter it so other devices can relay
                // through us.
                own_snapshot_items.push(snapshot_from_peer(p, false));
                final_journal.push(journal_from_snapshot(p, false));
            }
            (Some(o), None) => {
                own_snapshot_items.push(own_snapshot(&key, o));
                final_journal.push(journal_from_own(&key, o));
            }
            (Some(o), Some(p)) => {
                let diverged = o.deleted != p.deleted || (!o.deleted && o.hash != p.content_hash);
                if diverged {
                    conflicts += 1;
                }
                if o.hlc.cmp_total(&p.hlc) != Ordering::Less {
                    // Own wins (or exact tie: identical state, keep it local).
                    own_snapshot_items.push(own_snapshot(&key, o));
                    final_journal.push(journal_from_own(&key, o));
                } else if p.deleted {
                    if !o.deleted {
                        apply.push(FolderApplyRecord {
                            category_id: key.0.clone(),
                            item_id: key.1.clone(),
                            deleted: true,
                            content: None,
                        });
                    }
                    own_snapshot_items.push(snapshot_from_peer(p, true));
                    final_journal.push(journal_from_snapshot(p, true));
                } else {
                    let same_content = !o.deleted && o.hash == p.content_hash;
                    if !same_content {
                        apply.push(FolderApplyRecord {
                            category_id: p.category_id.clone(),
                            item_id: p.item_id.clone(),
                            deleted: false,
                            content: p.payload.clone(),
                        });
                    }
                    own_snapshot_items.push(snapshot_from_peer(p, false));
                    final_journal.push(journal_from_snapshot(p, false));
                }
            }
            (None, None) => unreachable!("every key comes from own or peer state"),
        }
    }

    MergeOutcome {
        apply,
        own_snapshot_items,
        final_journal,
        conflicts,
        ignored_peer_items,
    }
}

fn journal_from_own(key: &(String, String), o: &OwnEntry) -> FolderJournalEntry {
    FolderJournalEntry {
        category_id: key.0.clone(),
        item_id: key.1.clone(),
        content_hash: o.hash.clone(),
        hlc: o.hlc.clone(),
        deleted: o.deleted,
    }
}

fn own_snapshot(key: &(String, String), o: &OwnEntry) -> SnapshotItem {
    SnapshotItem {
        category_id: key.0.clone(),
        item_id: key.1.clone(),
        content_hash: o.hash.clone(),
        hlc: o.hlc.clone(),
        deleted: o.deleted,
        payload: o.payload.clone(),
    }
}

fn journal_from_snapshot(item: &SnapshotItem, deleted: bool) -> FolderJournalEntry {
    FolderJournalEntry {
        category_id: item.category_id.clone(),
        item_id: item.item_id.clone(),
        content_hash: item.content_hash.clone(),
        hlc: item.hlc.clone(),
        deleted,
    }
}

fn snapshot_from_peer(item: &SnapshotItem, deleted: bool) -> SnapshotItem {
    SnapshotItem {
        category_id: item.category_id.clone(),
        item_id: item.item_id.clone(),
        content_hash: item.content_hash.clone(),
        hlc: item.hlc.clone(),
        deleted,
        payload: item.payload.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hlc(wall: i64, counter: u32, dev: &str) -> Hlc {
        Hlc {
            wall_ms: wall,
            counter,
            device_id: dev.into(),
        }
    }

    fn local(cat: &str, id: &str, content: &str) -> FolderItem {
        FolderItem {
            category_id: cat.into(),
            item_id: id.into(),
            content: content.into(),
        }
    }

    fn jrow(cat: &str, id: &str, hash: &str, h: Hlc, deleted: bool) -> FolderJournalEntry {
        FolderJournalEntry {
            category_id: cat.into(),
            item_id: id.into(),
            content_hash: hash.into(),
            hlc: h,
            deleted,
        }
    }

    fn sitem(
        cat: &str,
        id: &str,
        hash: &str,
        h: Hlc,
        deleted: bool,
        payload: Option<&str>,
    ) -> SnapshotItem {
        SnapshotItem {
            category_id: cat.into(),
            item_id: id.into(),
            content_hash: hash.into(),
            hlc: h,
            deleted,
            payload: payload.map(str::to_string),
        }
    }

    fn peer(dev: &str, items: Vec<SnapshotItem>) -> DeviceSnapshot {
        DeviceSnapshot {
            format_version: 1,
            device_id: dev.into(),
            saved_at_ms: 0,
            items,
        }
    }

    fn input<'a>(
        now: i64,
        cats: &'a [&'a str],
        locals: &'a [FolderItem],
        journal: &'a [FolderJournalEntry],
        peers: &'a [DeviceSnapshot],
    ) -> MergeInput<'a> {
        MergeInput {
            own_device_id: "dev-own",
            now_ms: now,
            enabled_categories: cats,
            local_items: locals,
            journal,
            peers,
        }
    }

    const CATS: &[&str] = &["snippets", "notes"];

    #[test]
    fn new_local_item_gets_fresh_hlc_and_enters_snapshot_and_journal() {
        let items = vec![local("notes", "n1", "{\"text\":\"hi\"}")];
        let out = merge(&input(5_000, CATS, &items, &[], &[]));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 0);
        assert_eq!(out.own_snapshot_items.len(), 1);
        assert_eq!(out.own_snapshot_items[0].hlc, hlc(5_000, 0, "dev-own"));
        assert_eq!(
            out.own_snapshot_items[0].content_hash,
            compute_hash_hex("{\"text\":\"hi\"}")
        );
        assert!(!out.own_snapshot_items[0].deleted);
        assert_eq!(out.final_journal.len(), 1);
        assert_eq!(out.final_journal[0].hlc, hlc(5_000, 0, "dev-own"));
    }

    #[test]
    fn unchanged_local_item_keeps_journal_hlc_without_bumping() {
        let hash = compute_hash_hex("{\"a\":1}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &hash,
            hlc(1_000, 2, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "{\"a\":1}")];
        let out = merge(&input(9_000, CATS, &items, &journal, &[]));

        assert!(out.apply.is_empty());
        assert_eq!(out.final_journal[0].hlc, hlc(1_000, 2, "dev-own"));
        assert_eq!(out.final_journal[0].content_hash, hash);
    }

    #[test]
    fn locally_changed_item_bumps_journal_hlc() {
        let old_hash = compute_hash_hex("{\"a\":1}");
        let new_hash = compute_hash_hex("{\"a\":2}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &old_hash,
            hlc(1_000, 2, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "{\"a\":2}")];
        // Same wall ms as the journal: the bump must advance the counter.
        let out = merge(&input(1_000, CATS, &items, &journal, &[]));

        assert!(out.apply.is_empty());
        assert_eq!(out.final_journal[0].content_hash, new_hash);
        assert_eq!(out.final_journal[0].hlc, hlc(1_000, 3, "dev-own"));
    }

    #[test]
    fn locally_recreated_item_after_tombstone_gets_fresh_hlc() {
        let journal = vec![jrow("snippets", "s1", "", hlc(2_000, 0, "dev-own"), true)];
        let items = vec![local("snippets", "s1", "{\"back\":true}")];
        let out = merge(&input(3_000, CATS, &items, &journal, &[]));

        assert!(out.apply.is_empty());
        assert_eq!(out.final_journal[0].hlc, hlc(3_000, 0, "dev-own"));
        assert!(!out.final_journal[0].deleted);
    }

    #[test]
    fn newer_peer_upsert_wins_and_is_applied() {
        let peer_hash = compute_hash_hex("{\"from\":\"peer\"}");
        let own_hash = compute_hash_hex("{\"mine\":true}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &own_hash,
            hlc(1_000, 0, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "{\"mine\":true}")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &peer_hash,
                hlc(2_000, 0, "dev-b"),
                false,
                Some("{\"from\":\"peer\"}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        assert_eq!(out.conflicts, 1);
        assert_eq!(out.apply.len(), 1);
        assert!(!out.apply[0].deleted);
        assert_eq!(out.apply[0].category_id, "snippets");
        assert_eq!(out.apply[0].item_id, "s1");
        assert_eq!(out.apply[0].content.as_deref(), Some("{\"from\":\"peer\"}"));
        assert_eq!(out.final_journal[0].hlc, hlc(2_000, 0, "dev-b"));
        assert_eq!(out.final_journal[0].content_hash, peer_hash);
    }

    #[test]
    fn older_peer_loses_with_conflict_counted() {
        let own_hash = compute_hash_hex("{\"mine\":true}");
        let peer_hash = compute_hash_hex("{\"stale\":true}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &own_hash,
            hlc(2_000, 1, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "{\"mine\":true}")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &peer_hash,
                hlc(1_000, 0, "dev-b"),
                false,
                Some("{\"stale\":true}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 1);
        assert_eq!(out.own_snapshot_items[0].content_hash, own_hash);
        assert_eq!(out.final_journal[0].hlc, hlc(2_000, 1, "dev-own"));
    }

    #[test]
    fn newer_peer_tombstone_deletes_local_item() {
        let own_hash = compute_hash_hex("x");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &own_hash,
            hlc(1_000, 0, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "x")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                "",
                hlc(2_000, 0, "dev-b"),
                true,
                None,
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        assert_eq!(out.conflicts, 1);
        assert_eq!(out.apply.len(), 1);
        assert!(out.apply[0].deleted);
        assert!(out.apply[0].content.is_none());
        assert!(out.final_journal[0].deleted);
        assert_eq!(out.final_journal[0].hlc, hlc(2_000, 0, "dev-b"));
        assert!(out.own_snapshot_items[0].deleted);
    }

    #[test]
    fn own_tombstone_beats_older_peer_resurrection() {
        let journal = vec![jrow("snippets", "s1", "", hlc(2_000, 1, "dev-own"), true)];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &compute_hash_hex("y"),
                hlc(1_000, 0, "dev-b"),
                false,
                Some("y"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &[], &journal, &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 1);
        assert!(out.own_snapshot_items[0].deleted);
        assert!(out.final_journal[0].deleted);
        assert_eq!(out.final_journal[0].hlc, hlc(2_000, 1, "dev-own"));
    }

    #[test]
    fn equal_hash_does_not_count_as_conflict_and_adopts_newer_peer_hlc() {
        let hash = compute_hash_hex("{\"same\":true}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &hash,
            hlc(1_000, 0, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "{\"same\":true}")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &hash,
                hlc(1_500, 0, "dev-b"),
                false,
                Some("{\"same\":true}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 0);
        assert_eq!(out.final_journal[0].hlc, hlc(1_500, 0, "dev-b"));
    }

    #[test]
    fn reinstall_with_empty_journal_adopts_equal_hash_peer_hlc() {
        let hash = compute_hash_hex("{\"pre-reinstall\":true}");
        let items = vec![local("snippets", "s1", "{\"pre-reinstall\":true}")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &hash,
                hlc(1_500, 0, "dev-b"),
                false,
                Some("{\"pre-reinstall\":true}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &[], &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 0);
        assert_eq!(out.final_journal[0].hlc, hlc(1_500, 0, "dev-b"));
    }

    #[test]
    fn reinstall_with_diverged_content_does_not_adopt_and_own_wins() {
        let own_hash = compute_hash_hex("{\"edited\":true}");
        let peer_hash = compute_hash_hex("{\"old\":true}");
        let items = vec![local("snippets", "s1", "{\"edited\":true}")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &peer_hash,
                hlc(1_500, 0, "dev-b"),
                false,
                Some("{\"old\":true}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &[], &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 1);
        assert_eq!(out.own_snapshot_items[0].content_hash, own_hash);
        assert_eq!(out.final_journal[0].hlc, hlc(3_000, 0, "dev-own"));
    }

    #[test]
    fn expired_peer_tombstone_is_treated_as_absent() {
        let hash = compute_hash_hex("{\"alive\":true}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &hash,
            hlc(1_000, 0, "dev-own"),
            false,
        )];
        let items = vec![local("snippets", "s1", "{\"alive\":true}")];
        let now = 1_000 + TOMBSTONE_TTL_MS + 1;
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                "",
                hlc(1_000, 0, "dev-b"),
                true,
                None,
            )],
        )];
        let out = merge(&input(now, CATS, &items, &journal, &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 0);
        assert!(!out.own_snapshot_items[0].deleted);
    }

    #[test]
    fn expired_own_tombstone_is_pruned() {
        let journal = vec![jrow("snippets", "s1", "", hlc(1_000, 0, "dev-own"), true)];
        let now = 1_000 + TOMBSTONE_TTL_MS + 1;
        let out = merge(&input(now, CATS, &[], &journal, &[]));

        assert!(out.apply.is_empty());
        assert!(out.own_snapshot_items.is_empty());
        assert!(out.final_journal.is_empty());
    }

    #[test]
    fn fresh_own_tombstone_is_kept() {
        let journal = vec![jrow("snippets", "s1", "", hlc(1_000, 0, "dev-own"), true)];
        let out = merge(&input(
            1_000 + TOMBSTONE_TTL_MS - 1,
            CATS,
            &[],
            &journal,
            &[],
        ));

        assert_eq!(out.own_snapshot_items.len(), 1);
        assert!(out.own_snapshot_items[0].deleted);
        assert_eq!(out.final_journal.len(), 1);
    }

    #[test]
    fn items_in_disabled_categories_are_ignored() {
        let cats = &["snippets"];
        let items = vec![local("notes", "n1", "{\"x\":1}")];
        let journal = vec![jrow("notes", "n1", "h", hlc(1_000, 0, "dev-own"), false)];
        let out = merge(&input(3_000, cats, &items, &journal, &[]));

        assert!(out.apply.is_empty());
        assert!(out.own_snapshot_items.is_empty());
        assert!(out.final_journal.is_empty());
    }

    #[test]
    fn peer_alive_item_without_payload_is_ignored_and_counted() {
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                "h",
                hlc(2_000, 0, "dev-b"),
                false,
                None,
            )],
        )];
        let out = merge(&input(3_000, CATS, &[], &[], &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.ignored_peer_items, 1);
        assert!(out.final_journal.is_empty());
    }

    #[test]
    fn journal_alive_row_without_local_item_is_dropped() {
        let hash = compute_hash_hex("{\"gone\":true}");
        let journal = vec![jrow(
            "snippets",
            "s1",
            &hash,
            hlc(1_000, 0, "dev-own"),
            false,
        )];
        let out = merge(&input(3_000, CATS, &[], &journal, &[]));

        assert!(out.apply.is_empty());
        assert!(out.own_snapshot_items.is_empty());
        assert!(out.final_journal.is_empty());
    }

    #[test]
    fn peer_item_without_local_counterpart_is_adopted() {
        let hash = compute_hash_hex("{\"peer-only\":true}");
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s9",
                &hash,
                hlc(2_000, 0, "dev-b"),
                false,
                Some("{\"peer-only\":true}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &[], &[], &peers));

        assert_eq!(out.apply.len(), 1);
        assert_eq!(out.apply[0].item_id, "s9");
        assert_eq!(
            out.apply[0].content.as_deref(),
            Some("{\"peer-only\":true}")
        );
        assert_eq!(out.final_journal[0].hlc, hlc(2_000, 0, "dev-b"));
        assert_eq!(
            out.own_snapshot_items.len(),
            1,
            "adopted peer items enter the own snapshot so other devices can relay through us"
        );
        assert_eq!(out.own_snapshot_items[0].item_id, "s9");
    }

    #[test]
    fn peer_tombstone_without_local_counterpart_is_not_applied() {
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s9",
                "",
                hlc(2_000, 0, "dev-b"),
                true,
                None,
            )],
        )];
        let out = merge(&input(3_000, CATS, &[], &[], &peers));

        assert!(out.apply.is_empty());
        assert!(out.final_journal.is_empty());
    }

    #[test]
    fn outputs_are_deterministically_sorted_by_category_then_item() {
        let peers = vec![peer(
            "dev-b",
            vec![
                sitem("notes", "z1", "", hlc(2_000, 0, "dev-b"), true, None),
                sitem("notes", "a1", "", hlc(2_000, 0, "dev-b"), true, None),
                sitem("snippets", "m1", "", hlc(2_000, 0, "dev-b"), true, None),
            ],
        )];
        let items = vec![
            local("snippets", "b1", "{\"x\":1}"),
            local("notes", "y1", "{\"x\":2}"),
        ];
        let journal = vec![jrow("snippets", "b1", "", hlc(1_000, 0, "dev-own"), true)];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        let keys: Vec<(String, String)> = out
            .own_snapshot_items
            .iter()
            .map(|s| (s.category_id.clone(), s.item_id.clone()))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_eq!(keys[0], ("notes".to_string(), "y1".to_string()));
        let apply_keys: Vec<(String, String)> = out
            .apply
            .iter()
            .map(|a| (a.category_id.clone(), a.item_id.clone()))
            .collect();
        let mut sorted_apply = apply_keys.clone();
        sorted_apply.sort();
        assert_eq!(apply_keys, sorted_apply);
    }

    #[test]
    fn equal_hlc_tie_break_prefers_own() {
        // Same device produced both sides (same wall+counter+device id), so the
        // states are identical; own wins to avoid pointless applies.
        let hash = compute_hash_hex("{\"same\":true}");
        let h = hlc(1_000, 0, "dev-own");
        let journal = vec![jrow("snippets", "s1", &hash, h.clone(), false)];
        let items = vec![local("snippets", "s1", "{\"same\":true}")];
        let peers = vec![peer(
            "dev-b",
            vec![sitem(
                "snippets",
                "s1",
                &hash,
                h.clone(),
                false,
                Some("{\"same\":true}"),
            )],
        )];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        assert!(out.apply.is_empty());
        assert_eq!(out.conflicts, 0);
        assert_eq!(out.final_journal[0].hlc, h);
    }

    #[test]
    fn conflicts_count_divergence_not_adoption() {
        // One peer-only new item (adoption, no conflict) + one divergent item
        // (conflict) + one equal item (no conflict).
        let same_hash = compute_hash_hex("{\"same\":true}");
        let own_hash = compute_hash_hex("{\"mine\":true}");
        let peer_hash = compute_hash_hex("{\"theirs\":true}");
        let new_hash = compute_hash_hex("{\"new\":true}");

        let journal = vec![
            jrow(
                "snippets",
                "same",
                &same_hash,
                hlc(1_000, 0, "dev-own"),
                false,
            ),
            jrow(
                "snippets",
                "div",
                &own_hash,
                hlc(1_000, 0, "dev-own"),
                false,
            ),
        ];
        let items = vec![
            local("snippets", "same", "{\"same\":true}"),
            local("snippets", "div", "{\"mine\":true}"),
        ];
        let peers = vec![peer(
            "dev-b",
            vec![
                sitem(
                    "snippets",
                    "same",
                    &same_hash,
                    hlc(1_500, 0, "dev-b"),
                    false,
                    Some("{\"same\":true}"),
                ),
                sitem(
                    "snippets",
                    "div",
                    &peer_hash,
                    hlc(500, 0, "dev-b"),
                    false,
                    Some("{\"theirs\":true}"),
                ),
                sitem(
                    "snippets",
                    "new",
                    &new_hash,
                    hlc(1_500, 0, "dev-b"),
                    false,
                    Some("{\"new\":true}"),
                ),
            ],
        )];
        let out = merge(&input(3_000, CATS, &items, &journal, &peers));

        assert_eq!(out.conflicts, 1);
        assert_eq!(out.apply.len(), 1);
        assert_eq!(out.apply[0].item_id, "new");
    }
}
