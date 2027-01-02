//! Short-lived replacement for small sources in an otherwise frozen reader.
//! Only the previous generation owns this cache. Publication drops it.

use crate::SourceRegistry;
use anyhow::Result;
use lixun_core::{Category, Hit, Query, ScoreBreakdown};
use lixun_index::LixunIndex;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

pub(crate) struct Catalog {
    registry: Arc<SourceRegistry>,
    snapshot: Mutex<Option<Arc<Snapshot>>>,
}

pub(crate) struct Snapshot {
    revision: u64,
    replaced: BTreeSet<String>,
    index: LixunIndex,
}

impl Catalog {
    pub(crate) fn new(registry: Arc<SourceRegistry>) -> Self {
        Self {
            registry,
            snapshot: Mutex::default(),
        }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.registry.catalog_revision()
    }

    pub(crate) fn snapshot(&self, published: &LixunIndex) -> Option<Arc<Snapshot>> {
        self.refresh(published)
            .map_err(|error| {
                tracing::warn!(%error, "live catalog unavailable during rebuild");
            })
            .ok()
    }

    fn refresh(&self, published: &LixunIndex) -> Result<Arc<Snapshot>> {
        let mut slot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let revision = self.revision();
        if let Some(ready) = slot.as_ref().filter(|s| s.revision == revision) {
            return Ok(ready.clone());
        }

        let mut docs = Vec::new();
        let mut replaced = BTreeSet::new();
        for instance in &self.registry.instances {
            let Some(source) = instance.source.live_catalog() else {
                continue;
            };
            let mut current = source.documents()?;
            for doc in &mut current {
                doc.source_instance.clone_from(&instance.instance_id);
                replaced.insert(doc.id.0.clone());
            }
            docs.extend(current);
            // An empty catalog also replaces the previous results.
            replaced.extend(published.source_doc_ids(&instance.instance_id)?);
        }
        let index = published.memory_catalog(&self.registry.plugin_fields_by_kind, &docs)?;
        let ready = Arc::new(Snapshot {
            revision,
            replaced,
            index,
        });
        *slot = Some(ready.clone());
        Ok(ready)
    }
}

impl Snapshot {
    /// Resolve recent and saved items against the same catalog as search.
    /// Deleted ids must not fall back to their previous launch actions.
    pub(crate) fn resolve<T>(
        &self,
        published: &LixunIndex,
        ids: &[String],
        lookup: fn(&LixunIndex, &[String]) -> Result<Vec<T>>,
    ) -> Result<Vec<T>> {
        let mut results = Vec::with_capacity(ids.len());
        let live = |id: &String| self.replaced.contains(id);
        for batch in ids.chunk_by(|a, b| live(a) == live(b)) {
            let index = if live(&batch[0]) {
                &self.index
            } else {
                published
            };
            results.extend(lookup(index, batch)?);
        }
        Ok(results)
    }

    pub(crate) fn search(
        &self,
        published: &LixunIndex,
        query: &Query,
        category: Option<Category>,
        hidden: &BTreeSet<String>,
    ) -> Result<Vec<(Hit, ScoreBreakdown)>> {
        let excluded = hidden.union(&self.replaced).cloned().collect();
        let mut results = published.search_visible(query, category, &excluded)?;
        results.extend(self.index.search_visible(query, category, hidden)?);
        results.sort_by(lixun_core::compare_ranked_hits);
        results.truncate(query.limit as usize);
        Ok(results)
    }
}
