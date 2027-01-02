use crate::source_activity::SourceActivity;
use lixun_core::source_status::SourceStatus;
use lixun_core::{PluginFieldSpec, RowMenuDef};
use lixun_mutation::{AnnHandle, CliManifest, CliVerb, DocStore, MutationBroadcaster};
use lixun_sources::IndexerSource;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone)]
pub struct SourceInstance {
    pub activity: Arc<SourceActivity>,
    pub instance_id: String,
    pub state_dir: PathBuf,
    pub source: Arc<dyn IndexerSource>,
}

pub struct SourceRegistry {
    catalog_revision: AtomicU64,
    pub instances: Vec<SourceInstance>,
    private_history_prefixes: Vec<(&'static str, Option<char>)>,
    pub plugin_fields_by_kind: BTreeMap<&'static str, &'static [PluginFieldSpec]>,
}

impl SourceRegistry {
    pub fn new() -> Self {
        Self {
            catalog_revision: AtomicU64::new(0),
            instances: Vec::new(),
            private_history_prefixes: lixun_sources::inventory::iter::<
                lixun_sources::PluginFactoryEntry,
            >
                .into_iter()
                .filter_map(|entry| (entry.new)().private_history_prefixes())
                .collect(),
            plugin_fields_by_kind: BTreeMap::new(),
        }
    }

    pub(crate) fn catalog_revision(&self) -> u64 {
        self.catalog_revision.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate_catalog(&self) {
        self.catalog_revision.fetch_add(1, Ordering::Release);
    }

    pub fn statuses(&self) -> Vec<SourceStatus> {
        self.instances
            .iter()
            .filter(|inst| inst.source.supports_sync())
            .map(|inst| SourceStatus {
                instance_id: inst.instance_id.clone(),
                kind: inst.source.kind().to_owned(),
                ..inst.activity.snapshot()
            })
            .collect()
    }

    pub fn sync_target(&self, id: &str) -> anyhow::Result<&SourceInstance> {
        anyhow::ensure!(!id.trim().is_empty(), "Missing source instance id");
        let mut matches = self.instances.iter().filter(|inst| inst.instance_id == id);
        let inst = matches
            .next()
            .ok_or_else(|| anyhow::anyhow!("Unknown source instance"))?;
        anyhow::ensure!(matches.next().is_none(), "Ambiguous source instance id");
        anyhow::ensure!(
            inst.source.supports_sync(),
            "This source does not support synchronization"
        );
        Ok(inst)
    }

    pub(crate) fn file_activity(&self) -> Arc<SourceActivity> {
        self.instances
            .iter()
            .find(|inst| inst.source.uses_filesystem_indexer())
            .map(|inst| inst.activity.clone())
            .unwrap_or_default()
    }

    pub fn private_query(&self, query: &str) -> bool {
        self.private_history_prefixes
            .iter()
            .any(|(_, prefix)| prefix.is_some_and(|p| query.trim_start().starts_with(p)))
            || self
                .instances
                .iter()
                .any(|entry| entry.source.excludes_from_query_log(query))
    }

    pub fn private_doc(&self, doc_id: &str) -> bool {
        self.private_history_prefixes
            .iter()
            .any(|(prefix, _)| doc_id.starts_with(prefix))
            || self
                .instances
                .iter()
                .any(|entry| entry.source.excludes_from_click_history(doc_id))
    }

    /// Look up the row-menu declaration for a given `instance_id`.
    ///
    /// Returns `None` if no instance with that id is registered. The daemon
    /// uses this to stamp `Hit::row_menu` after the plugin-agnostic search
    /// layer returns hits, preserving `AGENTS.md` hard-modularity (host
    /// never names concrete plugins; it dispatches by opaque instance_id).
    pub fn row_menu_for(&self, instance_id: &str) -> Option<RowMenuDef> {
        self.instances
            .iter()
            .find(|inst| inst.instance_id == instance_id)
            .map(|inst| inst.source.row_menu())
    }

    /// Collect every post-commit broadcaster contributed by a
    /// registered source. The daemon wraps the result in a
    /// [`lixun_mutation::MultiBroadcaster`] before passing it to the
    /// writer service, so a panic in one consumer cannot break the
    /// fan-out to the others.
    pub fn broadcasters(&self) -> Vec<Arc<dyn MutationBroadcaster>> {
        self.instances
            .iter()
            .filter_map(|inst| inst.source.broadcaster())
            .collect()
    }

    /// Pick the first ANN handle contributed by any registered
    /// source. The hybrid search layer is built around a single
    /// ANN provider per process; if a future deployment ships two
    /// sources with `ann_handle()` returning `Some`, the daemon
    /// should refuse to start rather than silently dropping one,
    /// but that validation lives in the daemon (WD-T7), not here.
    pub fn ann_handle(&self) -> Option<Arc<dyn AnnHandle>> {
        self.instances
            .iter()
            .find_map(|inst| inst.source.ann_handle())
    }

    /// Flatten every plugin's [`CliManifest`] into a single manifest
    /// for the host CLI. Verbs from different plugins are concatenated
    /// in registration order; collisions on the top-level verb name
    /// resolve in favour of the first registered plugin (lookup uses
    /// the same iteration order in [`Self::cli_invoke`]).
    pub fn cli_manifest(&self) -> CliManifest {
        let verbs: Vec<CliVerb> = self
            .instances
            .iter()
            .filter_map(|inst| inst.source.cli_manifest())
            .flat_map(|m| m.verbs.into_iter())
            .collect();
        CliManifest { verbs }
    }

    /// Dispatch a CLI verb to the plugin that declared its top-level
    /// name. Routing is by `verb_path[0]`: the registry walks every
    /// instance and asks for its `cli_manifest()`; the first instance
    /// whose manifest declares the leading verb name handles the
    /// invocation.
    pub async fn cli_invoke(
        &self,
        verb_path: &[String],
        args: &serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let head = verb_path
            .first()
            .ok_or_else(|| anyhow::anyhow!("empty verb path"))?;
        for inst in &self.instances {
            let Some(manifest) = inst.source.cli_manifest() else {
                continue;
            };
            if manifest.verbs.iter().any(|v| &v.name == head) {
                return inst.source.cli_invoke(verb_path, args).await;
            }
        }
        Err(anyhow::anyhow!("unknown verb: {}", head))
    }

    /// Install the daemon-owned [`DocStore`] view on every registered
    /// source. Plugins that override `install_doc_store` (currently
    /// only the semantic source, for backfill) capture the handle;
    /// every other plugin discards it via the trait default.
    pub fn install_doc_store(&self, store: Arc<dyn DocStore>) {
        for inst in &self.instances {
            inst.source.install_doc_store(store.clone());
        }
    }

    pub fn register(
        &mut self,
        instance_id: String,
        state_dir_root: &std::path::Path,
        source: Arc<dyn IndexerSource>,
    ) {
        let kind = source.kind();
        let fields = source.extra_fields();
        if !fields.is_empty() {
            self.plugin_fields_by_kind.entry(kind).or_insert(fields);
        }
        let state_dir = state_dir_root.join(kind).join(&instance_id);
        let _ = std::fs::create_dir_all(&state_dir);
        self.instances.push(SourceInstance {
            activity: Arc::default(),
            instance_id,
            state_dir,
            source,
        });
    }
}

impl Default for SourceRegistry {
    fn default() -> Self {
        Self::new()
    }
}
