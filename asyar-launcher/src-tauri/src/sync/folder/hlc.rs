//! HLC (hybrid logical clock) per-item timestamps for folder-sync LWW.
//!
//! Every item version carries `(wall_ms, counter, device_id)`. A device
//! bumps its clock on each local change: a newer wall time resets the
//! counter, an equal-or-older wall time (clock skew, same-millisecond
//! bursts) increments it. Total order: wall, then counter, then device id.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hlc {
    pub wall_ms: i64,
    pub counter: u32,
    pub device_id: String,
}

impl Hlc {
    pub fn now(device_id: impl Into<String>, wall_ms: i64) -> Self {
        Self {
            wall_ms,
            counter: 0,
            device_id: device_id.into(),
        }
    }

    pub fn bump(&self, device_id: &str, now_ms: i64) -> Self {
        if now_ms > self.wall_ms {
            Self {
                wall_ms: now_ms,
                counter: 0,
                device_id: device_id.into(),
            }
        } else {
            Self {
                wall_ms: self.wall_ms,
                counter: self.counter.saturating_add(1),
                device_id: device_id.into(),
            }
        }
    }

    pub fn cmp_total(&self, other: &Self) -> Ordering {
        self.wall_ms
            .cmp(&other.wall_ms)
            .then(self.counter.cmp(&other.counter))
            .then(self.device_id.cmp(&other.device_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_creates_fresh_timestamp_with_zero_counter() {
        let h = Hlc::now("dev-a", 1_000);
        assert_eq!(h.wall_ms, 1_000);
        assert_eq!(h.counter, 0);
        assert_eq!(h.device_id, "dev-a");
    }

    #[test]
    fn bump_with_newer_wall_time_resets_counter() {
        let h = Hlc::now("dev-a", 1_000);
        let bumped = h.bump("dev-a", 2_000);
        assert_eq!(bumped.wall_ms, 2_000);
        assert_eq!(bumped.counter, 0);
    }

    #[test]
    fn bump_with_equal_or_older_wall_time_increments_counter() {
        let h = Hlc::now("dev-a", 2_000);
        let same_wall = h.bump("dev-a", 2_000);
        assert_eq!(same_wall.wall_ms, 2_000);
        assert_eq!(same_wall.counter, 1);

        let older_wall = same_wall.bump("dev-a", 1_500);
        assert_eq!(older_wall.wall_ms, 2_000);
        assert_eq!(older_wall.counter, 2, "skewed clock must still advance");
    }

    #[test]
    fn bump_attributes_timestamp_to_the_editing_device() {
        let h = Hlc::now("dev-a", 1_000);
        let bumped = h.bump("dev-b", 1_000);
        assert_eq!(bumped.device_id, "dev-b");
        assert_eq!(bumped.counter, 1);
    }

    #[test]
    fn total_order_is_wall_then_counter_then_device_id() {
        let base = Hlc::now("dev-b", 1_000);
        let same_wall_higher_counter = Hlc {
            wall_ms: 1_000,
            counter: 1,
            device_id: "dev-b".into(),
        };
        let newer_wall = Hlc::now("dev-a", 2_000);
        let same_wall_same_counter_other_device = Hlc {
            wall_ms: 1_000,
            counter: 0,
            device_id: "dev-c".into(),
        };

        assert_eq!(base.cmp_total(&same_wall_higher_counter), Ordering::Less);
        assert_eq!(newer_wall.cmp_total(&base), Ordering::Greater);
        assert_eq!(
            base.cmp_total(&same_wall_same_counter_other_device),
            Ordering::Less,
            "device id is the final tie-break"
        );
        assert_eq!(base.cmp_total(&base), Ordering::Equal);
    }

    #[test]
    fn serializes_camel_case_and_round_trips() {
        let h = Hlc {
            wall_ms: 42,
            counter: 7,
            device_id: "dev-a".into(),
        };
        let json = serde_json::to_string(&h).unwrap();
        assert!(json.contains("\"wallMs\":42"));
        assert!(json.contains("\"counter\":7"));
        assert!(json.contains("\"deviceId\":\"dev-a\""));

        let back: Hlc = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
    }
}
