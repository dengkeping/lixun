use anyhow::Result;
use lixun_core::{Document, Hit, PluginFieldSpec, RowMenuDef};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub struct SourceContext<'a> {
    pub instance_id: &'a str,
    pub state_dir: &'a Path,
}

/// Per-query context passed to `IndexerSource::on_query`. Mirrors
/// `SourceContext` but scoped to a single synchronous search. Plugins
/// may use `state_dir` for per-instance caches keyed by query.
pub struct QueryContext<'a> {
    pub instance_id: &'a str,
    pub state_dir: &'a Path,
    /// Cooperative cancellation probe. The host sets this when the
    /// search that triggered `on_query` can be superseded (a newer
    /// keystroke); long-running plugins should poll
    /// [`QueryContext::is_cancelled`] between work units and bail
    /// early. `None` means the caller cannot be cancelled.
    pub cancel: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
}

impl QueryContext<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.map(|probe| probe()).unwrap_or(false)
    }
}

pub struct WatchSpec {
    pub path: PathBuf,
    pub recursive: bool,
}

#[derive(Clone, Debug)]
pub struct SourceEvent {
    pub path: PathBuf,
    pub kind: SourceEventKind,
}

#[derive(Clone, Debug)]
pub enum SourceEventKind {
    Created,
    Modified,
    Removed,
    Renamed { from: PathBuf },
}

pub enum Mutation {
    Upsert(Box<Document>),
    UpsertMany(Vec<Document>),
    Delete { doc_id: String },
    DeleteSourceInstance { instance_id: String },
}

pub trait MutationSink: Send + Sync {
    fn emit(&self, mutation: Mutation) -> Result<()>;
}

/// A small, complete catalog that can be read independently of the writer.
/// Implementations must be read-only and report changes via watch_paths.
pub trait LiveCatalog {
    fn documents(&self) -> Result<Vec<Document>>;
}

pub trait IndexerSource: Send + Sync {
    fn kind(&self) -> &'static str;

    /// Replace this instance's stale results while serving a previous generation.
    fn live_catalog(&self) -> Option<&dyn LiveCatalog> {
        None
    }

    fn watch_paths(&self, _ctx: &SourceContext) -> Result<Vec<WatchSpec>> {
        Ok(Vec::new())
    }

    fn tick_interval(&self) -> Option<Duration> {
        None
    }

    fn on_tick(&self, _ctx: &SourceContext, _sink: &dyn MutationSink) -> Result<()> {
        Ok(())
    }

    fn on_fs_events(
        &self,
        _ctx: &SourceContext,
        _events: &[SourceEvent],
        _sink: &dyn MutationSink,
    ) -> Result<()> {
        Ok(())
    }

    fn reindex_full(&self, ctx: &SourceContext, sink: &dyn MutationSink) -> Result<()>;

    /// Opt in only when a user can refresh this instance's indexed data.
    /// Sources that contribute results solely at query time have no job.
    fn supports_sync(&self) -> bool {
        false
    }

    /// An optional resource can be absent during startup or a periodic
    /// check. Skipping that attempt must not count as a completed refresh.
    fn automatic_sync_available(&self) -> bool {
        true
    }

    /// Refresh one selected instance. A source can require stricter
    /// availability checks here than during a system-wide rebuild.
    fn sync(&self, ctx: &SourceContext, sink: &dyn MutationSink) -> Result<()> {
        self.reindex_full(ctx, sink)
    }

    /// Sources already covered by the dedicated filesystem walk must not
    /// be rebuilt a second time via the generic registry loop.
    fn uses_filesystem_indexer(&self) -> bool {
        false
    }

    /// Refresh an existing index after downtime when filesystem events
    /// may have been missed and the source has no separate change journal.
    fn reconcile_on_startup(&self) -> bool {
        false
    }

    /// Whether this source should participate in the daemon-driven full
    /// reindex after a schema wipe. Return `false` for sources whose
    /// `reindex_full` is too expensive to run unattended (e.g. multi-minute
    /// full mbox scans). Such sources are expected to be reindexed on
    /// explicit user request (`lixun reindex`) only.
    fn reindex_on_schema_wipe(&self) -> bool {
        true
    }

    fn extra_fields(&self) -> &'static [PluginFieldSpec] {
        &[]
    }

    /// Synchronous per-query hook. Called once per search after the
    /// Tantivy pass returns and per-category multipliers have been
    /// applied. Plugins return extra `Hit`s with scores set
    /// explicitly (not subject to ranking multipliers). Default
    /// returns no hits — plugins that don't need query-time
    /// augmentation can ignore this method.
    fn on_query(&self, _query: &str, _ctx: &QueryContext) -> Vec<Hit> {
        Vec::new()
    }

    /// Whether `query` should be excluded from the frecency log.
    /// The daemon fans out to every plugin in `RecordQuery` /
    /// `RecordQueryClick` paths; if any plugin returns `true`, the
    /// query is not recorded. Used by calculator (`= 2+2`) and
    /// shell (`> ls`) prefixes to keep computational queries out of
    /// the frecency history. Default returns `false`.
    fn excludes_from_query_log(&self, _query: &str) -> bool {
        false
    }

    /// Exclude sensitive result identities from persistent personalization,
    /// including legacy clicks which do not carry the originating query.
    fn excludes_from_click_history(&self, _doc_id: &str) -> bool {
        false
    }

    /// Whether this source exclusively claims the query, suppressing
    /// all other sources and the Tantivy/BM25 index search. When any
    /// plugin returns `true`, the daemon skips fusion entirely and
    /// runs ONLY the claiming plugin's `on_query`, returning a single
    /// result (Spotlight-style exclusive UX). Used by calculator
    /// (`= 2+2`) and shell (`> ls`) to prevent BM25 garbage flooding
    /// the results. Default returns `false`.
    fn claims_query(&self, _query: &str) -> bool {
        false
    }

    /// Prefix string that triggers this source's exclusive claim,
    /// exposed to the GUI for latency-hint optimization. The GUI
    /// fetches these on startup via `Request::ClaimedPrefixes` and
    /// skips the "Searching…" spinner for queries matching any
    /// returned prefix — claimed plugins respond in <10ms so the
    /// spinner would only flash visibly. Sources that return
    /// `Some(prefix)` here MUST also return `true` from
    /// `claims_query()` for queries starting with that prefix;
    /// the two are consistency-checked at the daemon. Default `None`.
    fn claimed_prefix(&self) -> Option<&'static str> {
        None
    }

    /// Declarative right-click menu for rows produced by this
    /// source. The GUI caches the translated menu model keyed by
    /// `Hit::source_instance`, so sources MUST return a stable,
    /// data-independent declaration (no per-hit branching). Items
    /// whose visibility depends on per-hit state should use
    /// `RowMenuVisibility::RequiresSecondaryAction` and rely on
    /// action enablement at bind time rather than inserting or
    /// omitting items.
    ///
    /// Default returns an empty menu, which tells the GUI to hide
    /// the context menu for rows from this source.
    fn relative_date_caption(&self) -> bool {
        false
    }

    fn row_menu(&self) -> RowMenuDef {
        RowMenuDef::empty()
    }

    /// Optional post-commit mutation broadcaster contributed by this
    /// source. The daemon collects every `Some` returned across all
    /// registered sources and routes committed mutations to each of
    /// them via [`lixun_mutation::MultiBroadcaster`]. Default returns
    /// `None`, so existing sources need no changes.
    fn broadcaster(&self) -> Option<Arc<dyn lixun_mutation::MutationBroadcaster>> {
        None
    }

    /// Optional ANN handle contributed by this source. The daemon
    /// uses the first `Some` it finds (single ANN provider per
    /// process); the hybrid search layer consults it alongside the
    /// lexical index. Default returns `None`.
    fn ann_handle(&self) -> Option<Arc<dyn lixun_mutation::AnnHandle>> {
        None
    }

    /// Optional CLI verb tree contributed by this source. The daemon
    /// flattens every `Some` returned across all instances into a
    /// single [`lixun_mutation::CliManifest`] which `lixun-cli` reads
    /// once at startup to synthesize clap subcommands. Default returns
    /// `None`, so non-CLI-extending sources need no changes.
    fn cli_manifest(&self) -> Option<lixun_mutation::CliManifest> {
        None
    }

    /// Async dispatcher for CLI verbs declared in [`Self::cli_manifest`].
    /// Returns a boxed future so the trait stays object-safe without an
    /// `async_trait` macro on the whole trait — every existing
    /// non-overriding source keeps its synchronous shape. The default
    /// rejects every verb, which is correct for sources that publish no
    /// manifest.
    fn cli_invoke<'a>(
        &'a self,
        verb_path: &'a [String],
        _args: &'a serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + 'a>>
    {
        Box::pin(async move {
            Err(anyhow::anyhow!(
                "plugin does not handle CLI verb {:?}",
                verb_path
            ))
        })
    }

    /// One-shot install hook for the daemon-owned read-only document
    /// store. Called once after the writer service boots, before any
    /// CLI verb dispatch. Default discards the handle, which is what
    /// every source that does not need lexical-corpus enumeration
    /// wants.
    fn install_doc_store(&self, _store: Arc<dyn lixun_mutation::DocStore>) {}
}

pub struct PluginBuildContext {
    pub max_file_size_mb: u64,
    pub state_dir_root: PathBuf,
    pub impact: Arc<lixun_core::ImpactProfile>,
}

pub struct PluginInstance {
    pub instance_id: String,
    pub source: Arc<dyn IndexerSource>,
}

/// Config-driven registration of opt-in source plugins.
///
/// Daemon startup iterates over all `PluginFactoryEntry` values registered
/// via `inventory::submit!` across the workspace. For each factory whose
/// `section()` matches a top-level key in the user's config, `build()` is
/// called with the raw TOML subtree. Absent sections are skipped — the
/// factory never sees a `None`.
pub trait PluginFactory: Send + Sync {
    fn section(&self) -> &'static str;

    /// Prefixes reserved for private history, even after this source is disabled.
    /// The document prefix is required; an optional query prefix covers
    /// sources whose trigger is independent of instance configuration.
    fn private_history_prefixes(&self) -> Option<(&'static str, Option<char>)> {
        None
    }

    fn build(&self, raw: &toml::Value, ctx: &PluginBuildContext) -> Result<Vec<PluginInstance>>;

    /// Filesystem path fragments the generic fs source should skip
    /// because this plugin owns that data and indexes it itself
    /// (e.g. an application's on-disk mail store). The daemon
    /// collects these from every registered factory and appends
    /// them to the fs exclude list — it never names a plugin or its
    /// directories itself. Defaults to none.
    fn fs_exclude_patterns(&self) -> Vec<String> {
        Vec::new()
    }

    /// True when the plugin is fully functional with defaults: the
    /// daemon then calls [`PluginFactory::build`] with an empty table
    /// even when the config lacks the plugin's section, so zero-config
    /// sources work out of the box. An explicit section still applies
    /// its config — including an `enabled = false` opt-out, which the
    /// factory itself honours. Sources that need operator-supplied
    /// config (mail paths, profiles, credentials) keep the default
    /// `false` and stay gated on their section's presence.
    fn default_enabled(&self) -> bool {
        false
    }
}

/// Compile-time plugin registration slot.
///
/// Each plugin crate submits one of these via `inventory::submit!` at
/// crate root. The daemon enumerates all submitted entries at startup
/// via `inventory::iter::<PluginFactoryEntry>` — no plugin names in
/// daemon code.
pub struct PluginFactoryEntry {
    pub new: fn() -> Box<dyn PluginFactory>,
}

inventory::collect!(PluginFactoryEntry);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct CaptureSink(Mutex<Vec<Mutation>>);

    impl MutationSink for CaptureSink {
        fn emit(&self, m: Mutation) -> Result<()> {
            self.0.lock().unwrap().push(m);
            Ok(())
        }
    }

    struct StubSource;

    impl IndexerSource for StubSource {
        fn kind(&self) -> &'static str {
            "stub"
        }
        fn reindex_full(&self, ctx: &SourceContext, sink: &dyn MutationSink) -> Result<()> {
            sink.emit(Mutation::DeleteSourceInstance {
                instance_id: ctx.instance_id.to_string(),
            })?;
            sink.emit(Mutation::Delete {
                doc_id: "stub:1".into(),
            })?;
            Ok(())
        }
    }

    #[test]
    fn indexer_source_reindex_full_emits_expected_mutations() {
        let sink = CaptureSink(Mutex::new(Vec::new()));
        let tmp = std::path::PathBuf::from("/tmp");
        let ctx = SourceContext {
            instance_id: "s1",
            state_dir: &tmp,
        };
        assert!(!StubSource.supports_sync());
        assert!(StubSource.automatic_sync_available());
        StubSource.reindex_full(&ctx, &sink).unwrap();

        let collected = sink.0.into_inner().unwrap();
        assert_eq!(collected.len(), 2);
        match &collected[0] {
            Mutation::DeleteSourceInstance { instance_id } => assert_eq!(instance_id, "s1"),
            _ => panic!("first mutation must be DeleteSourceInstance"),
        }
        match &collected[1] {
            Mutation::Delete { doc_id } => assert_eq!(doc_id, "stub:1"),
            _ => panic!("second mutation must be Delete"),
        }
    }
}
