//! Preview and apply a time-bounded history change against the same state.
use super::{ClientServices, FrecencyStore, QueryLatchStore, QueryLog};
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use lixun_ipc::{HistoryPeriod, HistorySummary, Response};
use std::io::Write;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::NamedTempFile;
use tokio::sync::OwnedRwLockWriteGuard;

fn window(period: HistoryPeriod, now: i64) -> Option<RangeInclusive<i64>> {
    let seconds = match period {
        HistoryPeriod::Hour => 3600,
        HistoryPeriod::Day => 86400,
        HistoryPeriod::Week => 7 * 86400,
        HistoryPeriod::All => return None,
    };
    Some(now.saturating_sub(seconds)..=now)
}

impl ClientServices {
    // Writers bump the revision while holding the relevant store locks.
    // A restart starts a fresh sequence, invalidating outstanding previews.
    pub(super) fn history_changed(&self) {
        self.history_revision.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) async fn record_selection(&self, id: &str, query: &str, include_click: bool) {
        if self.registry.private_doc(id) || self.registry.private_query(query) {
            return;
        }
        // Keep a selection together with respect to concurrent cleanup.
        // Match the lock order used by search and ranking resets.
        let mut clicks = self.frecency.write().await;
        let mut pairs = self.query_latch.write().await;
        let mut queries = self.query_log.write().await;
        let now = Utc::now().timestamp();
        if include_click {
            clicks.record_click(id, now);
        }
        if !query.trim().is_empty() {
            pairs.record(query, id, now);
            queries.record_query_at(query, now);
        }
        self.history_changed();
    }

    pub(super) async fn edit_history(
        &self,
        period: HistoryPeriod,
        preview: Option<HistorySummary>,
    ) -> Response {
        let stores = LockedStores {
            clicks: self.frecency.clone().write_owned().await,
            pairs: self.query_latch.clone().write_owned().await,
            queries: self.query_log.clone().write_owned().await,
            revision: self.history_revision.clone(),
        };
        let dir = self.config.state_dir.clone();
        let result = tokio::task::spawn_blocking(move || stores.edit(&dir, period, preview)).await;
        match result {
            Ok(Ok(response)) => {
                if matches!(&response, Response::HistoryForgotten(s) if !s.is_empty()) {
                    self.gui_control.notify_history_forgotten().await;
                }
                response
            }
            Ok(Err(error)) => Response::Error(format!("History cleanup failed: {error:#}")),
            Err(_) => {
                Response::Error("History cleanup interrupted. Check the preview again.".into())
            }
        }
    }
}

struct LockedStores {
    clicks: OwnedRwLockWriteGuard<FrecencyStore>,
    pairs: OwnedRwLockWriteGuard<QueryLatchStore>,
    queries: OwnedRwLockWriteGuard<QueryLog>,
    revision: Arc<AtomicU64>,
}

impl LockedStores {
    fn edit(
        mut self,
        state: &Path,
        period: HistoryPeriod,
        preview: Option<HistorySummary>,
    ) -> Result<Response> {
        let as_of = preview.map_or_else(|| Utc::now().timestamp(), |s| s.as_of);
        let range = window(period, as_of);
        let mut clicks = self.clicks.clone();
        let mut pairs = self.pairs.clone();
        let mut queries = self.queries.clone();
        let summary = HistorySummary {
            period,
            as_of,
            revision: self.revision.load(Ordering::Relaxed),
            clicks: clicks.forget(range.clone()),
            associations: pairs.forget(range.clone()),
            queries: queries.forget(range),
            undated_kept: queries.undated_count(),
        };
        let Some(expected) = preview else {
            return Ok(Response::HistoryPreview(summary));
        };
        ensure!(
            summary == expected,
            "History changed. Preview it again before deleting."
        );
        if !summary.is_empty() {
            // Finish all writes before publishing the first change. A failed
            // serialization or a full disk leaves the live stores untouched.
            let clicks = Staged::prepare(state, "frecency.json", clicks, summary.clicks)?;
            let pairs = Staged::prepare(state, "query_latch.json", pairs, summary.associations)?;
            let queries = Staged::prepare(state, "queries.json", queries, summary.queries)?;
            self.revision.fetch_add(1, Ordering::Relaxed);
            clicks.publish(&mut self.clicks)?;
            pairs.publish(&mut self.pairs)?;
            queries.publish(&mut self.queries)?;
        }
        Ok(Response::HistoryForgotten(summary))
    }
}

struct Staged<T> {
    value: T,
    file: Option<(NamedTempFile, PathBuf)>,
}

impl<T: serde::Serialize> Staged<T> {
    fn prepare(state: &Path, name: &str, value: T, removed: usize) -> Result<Self> {
        if removed == 0 {
            return Ok(Self { value, file: None });
        }
        let destination = state.join(name);
        match destination.symlink_metadata() {
            Ok(md) => ensure!(md.is_file(), "Invalid history file: {name}"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut file = NamedTempFile::new_in(state)?;
        file.write_all(&serde_json::to_vec_pretty(&value)?)?;
        file.as_file().sync_all()?;
        Ok(Self {
            value,
            file: Some((file, destination)),
        })
    }

    fn publish(self, current: &mut T) -> Result<()> {
        if let Some((file, destination)) = self.file {
            file.persist(destination)
                .context("Could not finish saving history. Check the preview again")?;
            // Keep memory consistent with each successful replacement even
            // if the filesystem fails during a later rename.
            *current = self.value;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::RwLock;

    #[test]
    fn rolling_periods_use_elapsed_seconds() {
        let end = 1_800_000_000;
        for (period, duration) in [
            (HistoryPeriod::Hour, 3600),
            (HistoryPeriod::Day, 86400),
            (HistoryPeriod::Week, 604800),
        ] {
            assert_eq!(window(period, end), Some(end - duration..=end));
        }
        assert_eq!(window(HistoryPeriod::All, end), None);
    }

    #[test]
    fn confirmation_uses_the_preview_time_even_when_counts_would_match() {
        let dir = tempfile::tempdir().unwrap();
        let mut queries = QueryLog::default();
        let end = Utc::now().timestamp() - 60;
        queries.record_query_at("first", end - 3600);
        queries.record_query_at("second", end + 1);
        let stores = LockedStores {
            clicks: Arc::new(RwLock::new(FrecencyStore::default()))
                .try_write_owned()
                .unwrap(),
            pairs: Arc::new(RwLock::new(QueryLatchStore::default()))
                .try_write_owned()
                .unwrap(),
            queries: Arc::new(RwLock::new(queries)).try_write_owned().unwrap(),
            revision: Arc::new(AtomicU64::new(42)),
        };
        let preview = HistorySummary {
            period: HistoryPeriod::Hour,
            as_of: end,
            revision: 42,
            queries: 1,
            associations: 0,
            clicks: 0,
            undated_kept: 0,
        };
        let reply = stores
            .edit(dir.path(), preview.period, Some(preview))
            .unwrap();
        assert!(matches!(reply, Response::HistoryForgotten(done) if done == preview));
        assert_eq!(QueryLog::load(dir.path()).unwrap().recent(10), ["second"]);
    }
}
