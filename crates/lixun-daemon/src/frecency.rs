//! Firefox-style frecency store — local JSON state.
//!
//! Per-doc ring-buffer of visit timestamps, each weighted by an
//! age-bucket function at read time. Weights are pure functions of
//! `(record, now)` with no mutation; `record_click` is the sole write
//! path.
//!
//! The store replaces the old additive `ClickHistory`. On first daemon
//! start after the upgrade, the legacy `history.json` is deleted and a
//! cold-start empty frecency store is returned.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::ops::RangeInclusive;
use std::path::Path;

const MAX_VISITS_PER_DOC: usize = 10;
const SECONDS_PER_DAY: i64 = 86_400;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum VisitKind {
    Click,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VisitEntry {
    pub ts: i64,
    pub kind: VisitKind,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FrecencyRecord {
    visits: VecDeque<VisitEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrecencyStore {
    records: HashMap<String, FrecencyRecord>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Nearby {
    pub anchor: String,
    pub doc_id: String,
    pub seconds: u32,
}

/// Only the preceding and following anchor visits can minimize the gap.
/// Prefer the newer pair on a tie, then the first item in session order.
fn closest(times: &[(i64, usize)], ts: i64) -> Option<(u32, Reverse<i64>, usize)> {
    let split = times.partition_point(|&(time, _)| time < ts);
    times[split.saturating_sub(1)..(split + 1).min(times.len())]
        .iter()
        .filter_map(|&(time, index)| {
            let gap = time.abs_diff(ts);
            (gap <= 15 * 60).then_some((gap as u32, Reverse(time.max(ts)), index))
        })
        .min()
}

/// Firefox-style age bucket weights (plan D3). Future-dated timestamps
/// (negative age) are treated as age=0 and get the freshest weight.
pub fn bucket_weight(age_seconds: i64) -> f32 {
    let age = age_seconds.max(0);
    let age_days = age / SECONDS_PER_DAY;
    if age_days <= 4 {
        1.00
    } else if age_days <= 14 {
        0.70
    } else if age_days <= 31 {
        0.50
    } else if age_days <= 90 {
        0.30
    } else {
        0.10
    }
}

impl FrecencyStore {
    /// Load `frecency.json` from `state_dir`. On the first run after
    /// upgrade the legacy `history.json` is deleted and an empty store
    /// is returned (cold-start migration, plan D7). A corrupt
    /// `frecency.json` is logged and replaced with an empty store
    /// rather than propagating the parse error.
    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join("frecency.json");
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(content) => match serde_json::from_str::<FrecencyStore>(&content) {
                    Ok(store) => return Ok(store),
                    Err(e) => {
                        tracing::warn!(
                            "frecency: failed to parse {:?}: {}; starting empty",
                            path,
                            e
                        );
                        return Ok(Self::default());
                    }
                },
                Err(e) => {
                    tracing::warn!("frecency: failed to read {:?}: {}; starting empty", path, e);
                    return Ok(Self::default());
                }
            }
        }

        let legacy = state_dir.join("history.json");
        if legacy.exists() {
            std::fs::remove_file(&legacy)?;
            tracing::info!("frecency: migrated from ClickHistory; cold start, frecency empty");
        }
        Ok(Self::default())
    }

    /// Atomic write: serialize to `frecency.json.tmp`, then rename over
    /// `frecency.json`.
    pub fn save(&self, state_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(state_dir)?;
        let final_path = state_dir.join("frecency.json");
        let tmp_path = state_dir.join("frecency.json.tmp");
        let content = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp_path, content)?;
        std::fs::rename(&tmp_path, &final_path)?;
        Ok(())
    }

    pub fn remove_excluded(&mut self, excludes: impl Fn(&str) -> bool) -> usize {
        let before = self.records.len();
        self.records.retain(|id, _| !excludes(id));
        before - self.records.len()
    }

    /// Count visits individually so a partial cleanup keeps older clicks
    /// on the same document and their contribution to ranking.
    pub fn forget(&mut self, range: Option<RangeInclusive<i64>>) -> usize {
        let mut removed = 0;
        self.records.retain(|_, record| {
            let before = record.visits.len();
            record.visits.retain(|visit| {
                range
                    .as_ref()
                    .is_some_and(|period| !period.contains(&visit.ts))
            });
            removed += before - record.visits.len();
            !record.visits.is_empty()
        });
        removed
    }

    pub fn record_click(&mut self, doc_id: &str, now: i64) {
        let record = self.records.entry(doc_id.to_string()).or_default();
        record.visits.push_back(VisitEntry {
            ts: now,
            kind: VisitKind::Click,
        });
        while record.visits.len() > MAX_VISITS_PER_DOC {
            record.visits.pop_front();
        }
    }

    /// Use individual clicks from the last week, never the accumulated score.
    /// Retain only the best distinct candidates before consulting the index.
    pub(super) fn nearby(
        &self,
        anchors: &[String],
        exclude: impl Fn(&str) -> bool,
        now: i64,
        limit: usize,
    ) -> (Vec<Nearby>, bool) {
        let window = now.saturating_sub(7 * SECONDS_PER_DAY)..=now;
        let mut times = Vec::new();
        for (index, id) in anchors.iter().enumerate() {
            if let Some(record) = self.records.get(id) {
                times.extend(
                    record
                        .visits
                        .iter()
                        .filter(|v| window.contains(&v.ts))
                        .map(|v| (v.ts, index)),
                );
            }
        }
        if times.is_empty() {
            return (vec![], false);
        }
        times.sort_unstable();
        times.dedup_by_key(|v| v.0);

        let mut best = BinaryHeap::new();
        let mut truncated = false;
        for (id, record) in &self.records {
            if exclude(id) {
                continue;
            }
            let pair = record
                .visits
                .iter()
                .filter(|v| window.contains(&v.ts))
                .filter_map(|v| closest(&times, v.ts))
                .min();
            if let Some(pair) = pair {
                best.push((pair, id));
                if best.len() > limit {
                    best.pop();
                    truncated = true;
                }
            }
        }
        let items = best
            .into_sorted_vec()
            .into_iter()
            .map(|((seconds, _, index), id)| Nearby {
                anchor: anchors[index].clone(),
                doc_id: id.clone(),
                seconds,
            })
            .collect();
        (items, truncated)
    }

    /// Raw frecency score: sum of bucket weights over all stored
    /// visits for `doc_id`. Bounded by `MAX_VISITS_PER_DOC` (each
    /// bucket weight is `<= 1.0`).
    pub fn raw(&self, doc_id: &str, now: i64) -> f32 {
        let Some(record) = self.records.get(doc_id) else {
            return 0.0;
        };
        record
            .visits
            .iter()
            .map(|v| bucket_weight(now - v.ts))
            .sum()
    }

    /// Frecency multiplier: `1 + alpha * raw`. Returns `1.0` for
    /// unknown docs. `alpha` is expected in `[0, 1]`.
    pub fn mult(&self, doc_id: &str, now: i64, alpha: f32) -> f32 {
        1.0 + alpha * self.raw(doc_id, now)
    }

    /// Drop every stored visit for `doc_id` (C2 "Reset ranking").
    /// Returns `true` when a record existed. Unknown ids are a no-op.
    pub fn remove_doc(&mut self, doc_id: &str) -> bool {
        self.records.remove(doc_id).is_some()
    }

    /// Doc ids ranked by raw frecency, best first, capped at `limit`.
    /// Backs `Request::Recents` (O4): the empty-launcher "Recent"
    /// section is the user's most-frequently/recently opened hits.
    /// Zero-score entries (all visits aged out) are skipped.
    pub fn top_docs(&self, now: i64, limit: usize) -> Vec<String> {
        let mut scored: Vec<(f32, &String)> = self
            .records
            .keys()
            .map(|id| (self.raw(id, now), id))
            .filter(|(score, _)| *score > 0.0)
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(b.1))
        });
        scored.truncate(limit);
        scored.into_iter().map(|(_, id)| id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearby_uses_both_sides_of_each_visit_and_respects_history_limits() {
        let now = 1_800_000_000;
        let start = now - 7 * SECONDS_PER_DAY;
        let mut store = FrecencyStore::default();
        for (id, ts) in [
            ("one", start),
            ("one", now - 1200),
            ("two", now),
            ("too old", start - 1),
            ("future", now + 1),
            ("far", start + 901),
            ("hidden", now),
            ("near", start + 900),
            ("near", now - 14),
            ("tie", now - 14),
            ("edge", now - 2100),
            ("last", start + 900),
        ] {
            store.record_click(id, ts);
        }
        let anchors = ["one".into(), "two".into()];
        let exclude = |id: &str| anchors.iter().any(|a: &String| a == id) || id == "hidden";
        let (items, partial) = store.nearby(&anchors, exclude, now, 3);
        assert!(partial);
        assert_eq!(
            items
                .iter()
                .map(|x| (x.doc_id.as_str(), x.anchor.as_str(), x.seconds))
                .collect::<Vec<_>>(),
            [
                ("near", "two", 14),
                ("tie", "two", 14),
                ("edge", "one", 900)
            ]
        );
        store.forget(Some(now - 3000..=now));
        let (items, partial) = store.nearby(&anchors, exclude, now, 3);
        assert!(!partial);
        assert_eq!(
            items.iter().map(|x| x.doc_id.as_str()).collect::<Vec<_>>(),
            ["last", "near"]
        );
        store.remove_doc("one");
        assert_eq!(store.nearby(&anchors, exclude, now, 3), (vec![], false));
    }

    #[test]
    fn forget_removes_only_matching_visits_and_prunes_empty_records() {
        let mut store = FrecencyStore::default();
        for ts in [9, 10, 20, 21] {
            store.record_click("mixed", ts);
        }
        store.record_click("single", 12);
        assert_eq!(store.forget(Some(10..=20)), 3);
        assert_eq!(store.forget(Some(10..=20)), 0);
        assert_eq!(store.top_docs(21, 10), ["mixed"]);
        assert!(!store.remove_doc("single"));
        assert_eq!(store.forget(None), 2);
        assert!(store.records.is_empty());
    }

    #[test]
    fn top_docs_ranks_by_raw_frecency_and_caps() {
        let mut store = FrecencyStore::default();
        let now = 1_000_000i64;
        store.record_click("doc:cold", now - 100 * 86_400);
        for _ in 0..3 {
            store.record_click("doc:hot", now - 10);
        }
        store.record_click("doc:warm", now - 10);
        let top = store.top_docs(now, 2);
        assert_eq!(top, vec!["doc:hot".to_string(), "doc:warm".to_string()]);
        let all = store.top_docs(now, 10);
        assert_eq!(all.len(), 3);
        assert_eq!(all[2], "doc:cold");
    }

    #[test]
    fn top_docs_empty_store_is_empty() {
        assert!(FrecencyStore::default().top_docs(0, 5).is_empty());
    }

    #[test]
    fn remove_doc_resets_to_neutral() {
        let mut store = FrecencyStore::default();
        let now: i64 = 1_700_000_000;
        store.record_click("doc", now);
        store.record_click("doc", now);
        assert!(store.mult("doc", now, 0.1) > 1.0);
        assert!(store.remove_doc("doc"));
        assert!((store.mult("doc", now, 0.1) - 1.0).abs() < 1e-6);
        assert!(!store.remove_doc("doc"), "second remove is a no-op");
    }
    use tempfile::tempdir;

    const DAY: i64 = SECONDS_PER_DAY;

    #[test]
    fn bucket_weights() {
        assert!((bucket_weight(DAY) - 1.00).abs() < 1e-6);
        assert!((bucket_weight(10 * DAY) - 0.70).abs() < 1e-6);
        assert!((bucket_weight(25 * DAY) - 0.50).abs() < 1e-6);
        assert!((bucket_weight(60 * DAY) - 0.30).abs() < 1e-6);
        assert!((bucket_weight(365 * DAY) - 0.10).abs() < 1e-6);
        // Future-dated timestamps count as age = 0 → freshest bucket.
        assert!((bucket_weight(-100) - 1.00).abs() < 1e-6);
    }

    #[test]
    fn mult_semantics() {
        let mut store = FrecencyStore::default();
        let now: i64 = 1_700_000_000;

        // Empty store → neutral.
        assert!((store.mult("foo", now, 0.1) - 1.0).abs() < 1e-5);

        // Three clicks at `now` → raw=3.0, alpha=0.1, mult=1.3.
        store.record_click("foo", now);
        store.record_click("foo", now);
        store.record_click("foo", now);
        assert!((store.mult("foo", now, 0.1) - 1.3).abs() < 1e-5);

        // Unknown doc stays neutral.
        assert!((store.mult("bar", now, 0.1) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = tempdir().expect("tempdir");
        let now: i64 = 1_700_000_000;

        let mut store = FrecencyStore::default();
        // 5 clicks across 3 doc ids, ages spread across buckets.
        store.record_click("a", now);
        store.record_click("a", now - 10 * DAY);
        store.record_click("b", now - 25 * DAY);
        store.record_click("b", now - 60 * DAY);
        store.record_click("c", now);

        let ma_pre = store.mult("a", now, 0.1);
        let mb_pre = store.mult("b", now, 0.1);
        let mc_pre = store.mult("c", now, 0.1);
        let md_pre = store.mult("d", now, 0.1);

        store.save(dir.path()).expect("save");
        drop(store);

        let loaded = FrecencyStore::load(dir.path()).expect("load");
        assert!((loaded.mult("a", now, 0.1) - ma_pre).abs() < 1e-6);
        assert!((loaded.mult("b", now, 0.1) - mb_pre).abs() < 1e-6);
        assert!((loaded.mult("c", now, 0.1) - mc_pre).abs() < 1e-6);
        assert!((loaded.mult("d", now, 0.1) - md_pre).abs() < 1e-6);
    }

    #[test]
    fn cold_start_migration() {
        let dir = tempdir().expect("tempdir");
        let legacy_path = dir.path().join("history.json");
        std::fs::write(&legacy_path, r#"{"counts":{"x":5}}"#).expect("write legacy");
        assert!(legacy_path.exists());

        let store = FrecencyStore::load(dir.path()).expect("load migrates");
        let now: i64 = 1_700_000_000;
        // Counts are NOT ported — cold start.
        assert!((store.mult("x", now, 0.1) - 1.0).abs() < 1e-6);
        // Legacy file is gone.
        assert!(!legacy_path.exists());
    }

    #[test]
    fn visits_capped_per_doc() {
        let mut store = FrecencyStore::default();
        let now: i64 = 1_700_000_000;
        for i in 0..20 {
            store.record_click("doc", now - i);
        }
        // With cap = 10 and alpha = 0.1, raw <= 10 → mult <= 2.0.
        assert!(store.mult("doc", now, 0.1) <= 2.0 + 1e-5);
    }
}
