//! Query-history log — persists recent search queries for the GUI's
//! "Up-arrow in empty entry" history dropdown.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ops::RangeInclusive;
use std::path::Path;

const DEFAULT_MAX: usize = 100;
const FILE_NAME: &str = "queries.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryLog {
    entries: VecDeque<String>,
    // Keep the existing string list readable by older versions. An absent
    // timestamp means the last use predates timestamp tracking.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    last_used: BTreeMap<String, i64>,
    #[serde(default)]
    max: usize,
}

impl Default for QueryLog {
    fn default() -> Self {
        Self {
            entries: VecDeque::with_capacity(DEFAULT_MAX),
            last_used: BTreeMap::new(),
            max: DEFAULT_MAX,
        }
    }
}

impl QueryLog {
    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join(FILE_NAME);
        if !path.exists() {
            return Ok(Self::default());
        }
        let body = std::fs::read_to_string(&path)?;
        let mut log: QueryLog = serde_json::from_str(&body).unwrap_or_default();
        if log.max == 0 {
            log.max = DEFAULT_MAX;
        }
        log.prune_timestamps();
        Ok(log)
    }

    fn prune_timestamps(&mut self) {
        let retained: HashSet<_> = self.entries.iter().map(String::as_str).collect();
        self.last_used.retain(|q, _| retained.contains(q.as_str()));
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join(FILE_NAME);
        let temporary = state_dir.join("queries.json.tmp");
        std::fs::write(&temporary, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    pub fn remove_excluded(&mut self, excludes: impl Fn(&str) -> bool) -> usize {
        self.remove_matching(|query, _| excludes(query))
    }

    pub fn undated_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|q| !self.last_used.contains_key(*q))
            .count()
    }

    /// Preserve undated queries unless the user chose all time.
    pub fn forget(&mut self, range: Option<RangeInclusive<i64>>) -> usize {
        self.remove_matching(|_, time| {
            range
                .as_ref()
                .is_none_or(|period| time.is_some_and(|ts| period.contains(&ts)))
        })
    }

    fn remove_matching(&mut self, remove: impl Fn(&str, Option<i64>) -> bool) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|query| !remove(query, self.last_used.get(query).copied()));
        self.prune_timestamps();
        before - self.entries.len()
    }

    pub fn record_query(&mut self, q: &str) {
        self.record_query_at(q, chrono::Utc::now().timestamp());
    }

    pub fn record_query_at(&mut self, q: &str, now: i64) {
        let q = q.trim();
        if q.is_empty() {
            return;
        }
        self.entries.retain(|e| e != q);
        self.entries.push_front(q.to_string());
        self.last_used.insert(q.to_string(), now);
        while self.entries.len() > self.max
            && let Some(evicted) = self.entries.pop_back()
        {
            self.last_used.remove(&evicted);
        }
    }

    pub fn recent(&self, n: usize) -> Vec<String> {
        self.entries.iter().take(n).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_recent() {
        let mut log = QueryLog::default();
        log.record_query("foo");
        log.record_query("bar");
        log.record_query("baz");
        let recent = log.recent(10);
        assert_eq!(recent, vec!["baz", "bar", "foo"]);
    }

    #[test]
    fn deduplicates_move_to_front() {
        let mut log = QueryLog::default();
        log.record_query("foo");
        log.record_query("bar");
        log.record_query("foo");
        let recent = log.recent(10);
        assert_eq!(recent, vec!["foo", "bar"]);
    }

    #[test]
    fn truncates_to_max() {
        let mut log = QueryLog {
            max: 3,
            ..Default::default()
        };
        for i in 0..10 {
            log.record_query(&format!("q{i}"));
        }
        let recent = log.recent(100);
        assert_eq!(recent.len(), 3);
        assert_eq!(recent, vec!["q9", "q8", "q7"]);
        assert_eq!(log.last_used.len(), 3);
        assert_eq!(log.undated_count(), 0);
    }

    #[test]
    fn partial_cleanup_preserves_undated_queries_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, r#"{"entries":["old","again"],"max":100}"#).unwrap();
        let mut log = QueryLog::load(dir.path()).unwrap();
        assert_eq!(log.undated_count(), 2);
        log.record_query_at("again", 9);
        log.record_query_at(" recent ", 10);
        log.record_query_at("again", 20);
        log.record_query_at("later", 21);
        log.save(dir.path()).unwrap();
        let mut log = QueryLog::load(dir.path()).unwrap();
        assert_eq!(log.undated_count(), 1);
        assert_eq!(log.forget(Some(10..=20)), 2);
        assert_eq!(log.recent(10), ["later", "old"]);
        assert_eq!(log.forget(Some(10..=20)), 0);
        log.save(dir.path()).unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        assert!(!saved.contains("again") && !saved.contains("recent"));
        assert_eq!(log.forget(None), 2);
        assert!(log.entries.is_empty());
        assert!(log.last_used.is_empty());
    }

    #[test]
    fn load_and_exclusion_drop_orphaned_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            r#"{"entries":["old","kept"],"max":100,"last_used":{"gone":1,"old":2,"kept":3}}"#,
        )
        .unwrap();
        let mut log = QueryLog::load(dir.path()).unwrap();
        assert_eq!(log.remove_excluded(|q| q == "old"), 1);
        assert_eq!(log.last_used, BTreeMap::from([("kept".into(), 3)]));
    }

    #[test]
    fn skips_empty_and_whitespace() {
        let mut log = QueryLog::default();
        log.record_query("");
        log.record_query("   ");
        log.record_query("\t\n");
        assert_eq!(log.recent(10).len(), 0);
    }

    #[test]
    fn trims_whitespace() {
        let mut log = QueryLog::default();
        log.record_query("  foo  ");
        assert_eq!(log.recent(10), vec!["foo"]);
    }

    #[test]
    fn recent_respects_n() {
        let mut log = QueryLog::default();
        for i in 0..5 {
            log.record_query(&format!("q{i}"));
        }
        let recent = log.recent(3);
        assert_eq!(recent, vec!["q4", "q3", "q2"]);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = QueryLog::default();
        log.record_query("alpha");
        log.record_query("beta");
        log.save(tmp.path()).unwrap();

        let loaded = QueryLog::load(tmp.path()).unwrap();
        assert_eq!(loaded.recent(10), vec!["beta", "alpha"]);
    }

    #[test]
    fn load_missing_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let log = QueryLog::load(tmp.path()).unwrap();
        assert_eq!(log.recent(10).len(), 0);
    }
}
