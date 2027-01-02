//! Targeted synchronization and last successful timestamps across clean restarts.
use super::{ClientServices, indexer};
use anyhow::Result;
use lixun_indexer::SourceRegistry;
use lixun_ipc::Response;
use std::path::Path;

pub(super) const PUBLICATION_ERROR: &str =
    "Index replacement failed. Restore source availability and restart the daemon.";
const TIMES: &str = "source-sync-times.json";

// Only persist identity and the time of the last success. Queue state and
// errors (which may include local paths) belong to the live daemon session.
pub(super) fn save_times(registry: &SourceRegistry, state: &Path) -> Result<()> {
    let entries: Vec<_> = registry
        .statuses()
        .into_iter()
        .filter_map(|row| Some((row.kind, row.instance_id, row.last_success?)))
        .collect();
    let mut file = tempfile::NamedTempFile::new_in(state)?;
    serde_json::to_writer(file.as_file_mut(), &entries)?;
    file.as_file().sync_all()?;
    file.persist(state.join(TIMES))?;
    Ok(())
}

pub(super) fn restore_times(registry: &SourceRegistry, state: &Path) -> Result<()> {
    let path = state.join(TIMES);
    if !path.try_exists()? {
        return Ok(());
    }
    let entries: Vec<(String, String, i64)> = serde_json::from_slice(&std::fs::read(path)?)?;
    for (kind, id, time) in entries {
        if let Ok(inst) = registry.sync_target(&id)
            && inst.source.kind() == kind
        {
            inst.activity.restore_success(time);
        }
    }
    Ok(())
}

impl ClientServices {
    pub(super) async fn sync_source(&self, id: &str) -> Response {
        let instance = match self.registry.sync_target(id) {
            Ok(inst) => inst.clone(),
            Err(error) => return Response::Error(error.to_string()),
        };
        // Hold the global admission lock only until this reservation is
        // visible. Unrelated sources can refresh independently.
        let stats = self.stats.read().await;
        if stats.publication_failed {
            return Response::Error(PUBLICATION_ERROR.into());
        }
        if stats.reindex_in_progress {
            return Response::Error("Indexing in progress. Retry when it finishes.".into());
        }
        let job = match instance.activity.reserve() {
            Ok(job) => job,
            Err(error) => return Response::Error(error.to_string()),
        };
        drop(stats);
        let search = self.search.load_full();
        let tx = self.mutation_tx.clone();
        let sources = self.sources.clone();
        let state_dir = self.config.state_dir.clone();
        tokio::spawn(async move {
            let result = job
                .run(indexer::sync_instance(
                    &tx,
                    sources.as_ref(),
                    &instance,
                    &state_dir,
                    search.all_doc_ids(),
                ))
                .await;
            match result {
                Ok(count) => {
                    tracing::info!(instance = %instance.instance_id, count, "Source sync complete")
                }
                Err(error) => {
                    tracing::warn!(instance = %instance.instance_id, %error, "Source sync failed")
                }
            }
        });
        Response::Ok
    }
}
