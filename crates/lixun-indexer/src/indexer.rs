//! Library-side indexing entry points so the logic can be tested without
//! the daemon binary scaffolding in `main.rs`.

use anyhow::Result;
use lixun_core::Document;
use lixun_sources::manifest::Manifest;
use lixun_sources::source::{Mutation as SourceMutation, MutationSink, SourceContext};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::index_service::{IndexMutationTx, Mutation, SearchHandle};
use crate::registry::{SourceInstance, SourceRegistry};
use crate::sources_api::IndexerSources;
use crate::writer_sink::WriterSink;

pub struct ReindexOutcome {
    pub total_docs: usize,
    pub fs_docs: usize,
    pub other_docs: usize,
}

pub async fn reindex_full(
    mutation_tx: &IndexMutationTx,
    config: &dyn IndexerSources,
    registry: &SourceRegistry,
    state_dir: &Path,
    indexed_ids: HashSet<String>,
) -> Result<ReindexOutcome> {
    let fs_count = registry
        .file_activity()
        .track(index_files(
            mutation_tx,
            config,
            state_dir,
            indexed_ids,
            FileScan::Full,
        ))
        .await
        .or_else(allow_offline_roots)?;
    let other_count =
        reindex_non_fs_from_registry(mutation_tx, registry, ReindexReason::Manual).await?;
    tracing::info!(
        "Full reindex: {} fs docs, {} other docs, manifest rebuilt",
        fs_count,
        other_count
    );
    Ok(ReindexOutcome {
        total_docs: fs_count + other_count,
        fs_docs: fs_count,
        other_docs: other_count,
    })
}

/// The caller reserves this instance's job before acknowledging the request.
/// Enumerating the entire index is needed only for the manifest-backed walk.
pub async fn sync_instance(
    mutation_tx: &IndexMutationTx,
    config: &dyn IndexerSources,
    instance: &SourceInstance,
    state_dir: &Path,
    indexed_ids: impl Future<Output = Result<HashSet<String>>>,
) -> Result<usize> {
    anyhow::ensure!(
        instance.source.supports_sync(),
        "Source cannot be synchronized"
    );
    if instance.source.uses_filesystem_indexer() {
        index_files(
            mutation_tx,
            config,
            state_dir,
            indexed_ids.await?,
            FileScan::Full,
        )
        .await
    } else {
        index_plugin(mutation_tx, instance, true).await
    }
}

// Preserve the existing best-effort full/startup scan contract for offline
// volumes. The instance still reports an incomplete run and keeps its last
// successful timestamp. A targeted retry surfaces the error to its caller.
#[derive(Debug)]
struct OfflineRoots(usize);

impl std::fmt::Display for OfflineRoots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Some indexing roots or volumes are offline. Their previous entries were kept.")
    }
}

impl std::error::Error for OfflineRoots {}

fn allow_offline_roots(error: anyhow::Error) -> Result<usize> {
    error.downcast::<OfflineRoots>().map(|offline| offline.0)
}

enum FileScan<'a> {
    Full,
    Incremental,
    Replacement(&'a SearchHandle),
}

/// Share the walk, commit and manifest order between the full rebuild, a
/// single filesystem refresh and the initial incremental reconciliation.
async fn index_files(
    mutation_tx: &IndexMutationTx,
    config: &dyn IndexerSources,
    state_dir: &Path,
    mut indexed_ids: HashSet<String>,
    scan: FileScan<'_>,
) -> Result<usize> {
    let mut manifest = Manifest::load(state_dir);
    if matches!(scan, FileScan::Full) {
        manifest.include_indexed_paths(&indexed_ids);
        indexed_ids = HashSet::new();
    }
    let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<Vec<Document>>(2);
    let fs_source = config.build_fs_source()?;
    let policy = Box::new(fs_source.path_policy());
    let runtime = tokio::runtime::Handle::current();
    let walk_task = tokio::task::spawn_blocking(move || -> Result<_> {
        let (deleted, complete) =
            fs_source.index_with_coverage(&mut manifest, &indexed_ids, |docs| {
                runtime
                    .block_on(batch_tx.send(docs))
                    .map_err(|_| anyhow::anyhow!("indexer consumer closed"))
            })?;
        Ok((manifest, deleted, complete))
    });
    let mut count = 0;
    while let Some(batch) = batch_rx.recv().await {
        count += batch.len();
        // Acknowledge this batch without forcing a commit for every batch.
        mutation_tx
            .apply_source(SourceMutation::UpsertMany(batch))
            .await?;
    }
    let (manifest, deleted, complete) = walk_task.await??;
    let reconcile = !deleted.is_empty() || matches!(scan, FileScan::Full);
    if reconcile {
        mutation_tx
            .send(Mutation::ReconcileFiles(deleted, policy))
            .await?;
    }
    if reconcile || count > 0 || matches!(scan, FileScan::Replacement(_)) {
        mutation_tx.commit_now().await?;
    }
    if let FileScan::Replacement(search) = scan {
        // Unavailable mounts are retained in the manifest. A new generation
        // cannot publish unless it has restored every entry.
        let committed = search.all_doc_ids().await?;
        let missing = manifest
            .known_paths()
            .filter(|path| {
                !committed.contains(&lixun_core::paths::canonical_fs_doc_id_from_str(path))
            })
            .count();
        anyhow::ensure!(
            missing == 0,
            "replacement missing {missing} filesystem entries; restore source availability and restart to resume"
        );
    }
    manifest.save_checked(state_dir)?;
    anyhow::ensure!(complete, OfflineRoots(count));
    Ok(count)
}

pub async fn reindex_paths(
    mutation_tx: &IndexMutationTx,
    config: &dyn IndexerSources,
    paths: &[std::path::PathBuf],
) -> Result<usize> {
    let caps = config.caps();
    let enqueue = config.ocr_enqueue();
    let body_checker = config.body_checker();
    let fs_source = config.build_fs_source()?;
    let max_file_size_mb = config.max_file_size_mb();
    let min_image_side_px = config.min_image_side_px();
    let paths = paths.to_vec();

    // Extraction and the body-checker probes are blocking work; keep
    // them off the async workers.
    let all_docs = tokio::task::spawn_blocking(move || -> Result<Vec<Document>> {
        let mut all_docs: Vec<Document> = Vec::new();
        let mut source = fs_source;
        let policy = source.path_policy();
        for path in &paths {
            if policy.matches(path) {
                continue;
            }
            if path.is_file() {
                let enq_ref = enqueue
                    .as_ref()
                    .map(|a| a.as_ref() as &dyn lixun_sources::OcrEnqueue);
                let body_ref = body_checker
                    .as_ref()
                    .map(|a| a.as_ref() as &dyn lixun_sources::HasBody);
                if let Ok(doc) = crate::index_service::index_file(
                    path,
                    max_file_size_mb,
                    caps.as_ref(),
                    enq_ref,
                    body_ref,
                    min_image_side_px,
                ) {
                    all_docs.push(doc);
                }
            } else if path.is_dir() {
                source.roots = vec![path.clone()];
                all_docs.extend(source.index_all()?);
            }
        }
        Ok(all_docs)
    })
    .await
    .map_err(|e| anyhow::anyhow!("reindex_paths extraction task failed: {e}"))??;

    let count = all_docs.len();
    mutation_tx.send(Mutation::UpsertMany(all_docs)).await?;
    mutation_tx.commit_now().await?;
    Ok(count)
}

pub async fn run_incremental(
    mutation_tx: &IndexMutationTx,
    search: &SearchHandle,
    config: &dyn IndexerSources,
    registry: &SourceRegistry,
    state_dir: &Path,
    rebuilt_from_scratch: bool,
) -> Result<(usize, usize)> {
    let (scan, reason) = if rebuilt_from_scratch {
        (FileScan::Replacement(search), ReindexReason::SchemaWipe)
    } else {
        (FileScan::Incremental, ReindexReason::Startup)
    };
    let fs_count = registry
        .file_activity()
        .track(async {
            let indexed_ids = search.all_doc_ids().await.unwrap_or_else(|e| {
                tracing::warn!(
                    "Could not enumerate existing index doc ids ({e}); treating index as empty"
                );
                HashSet::new()
            });
            index_files(mutation_tx, config, state_dir, indexed_ids, scan).await
        })
        .await
        .or_else(allow_offline_roots)?;
    let other_count = reindex_non_fs_from_registry(mutation_tx, registry, reason).await?;
    Ok((fs_count, other_count))
}

#[derive(Clone, Copy)]
enum ReindexReason {
    Manual,
    SchemaWipe,
    Startup,
}

impl ReindexReason {
    fn includes(self, instance: &SourceInstance) -> bool {
        if instance.source.uses_filesystem_indexer() {
            return false;
        }
        match self {
            Self::Manual => true,
            Self::Startup => instance.source.reconcile_on_startup(),
            Self::SchemaWipe => {
                let enabled = instance.source.reindex_on_schema_wipe();
                if !enabled {
                    tracing::info!(
                        "Source instance {} opts out of schema-wipe reindex (explicit `lixun reindex` required)",
                        instance.instance_id
                    );
                }
                enabled
            }
        }
    }
}

async fn reindex_non_fs_from_registry(
    mutation_tx: &IndexMutationTx,
    registry: &SourceRegistry,
    reason: ReindexReason,
) -> Result<usize> {
    let mut total = 0;
    for inst in &registry.instances {
        if !reason.includes(inst) {
            continue;
        }
        if !inst.source.automatic_sync_available() {
            inst.activity
                .note_error("Source data unavailable. Automatic synchronization skipped.");
            continue;
        }
        let result = inst
            .activity
            .track(index_plugin(mutation_tx, inst, false))
            .await;
        match result {
            Ok(count) => total += count,
            Err(error) if matches!(reason, ReindexReason::Startup) => {
                tracing::warn!(instance = %inst.instance_id, %error, "startup reconciliation failed");
            }
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

async fn index_plugin(
    mutation_tx: &IndexMutationTx,
    inst: &SourceInstance,
    targeted: bool,
) -> Result<usize> {
    let counter = Arc::new(AtomicUsize::new(0));
    let sink = CountingSink::new(
        Arc::new(WriterSink::new(mutation_tx.clone())),
        counter.clone(),
    );
    let instance = inst.clone();
    let (changed, retained) = tokio::task::spawn_blocking(move || -> Result<_> {
        let ctx = SourceContext {
            instance_id: &instance.instance_id,
            state_dir: &instance.state_dir,
        };
        let retained = if targeted {
            let scoped = SyncSink {
                sink: &sink,
                id: ctx.instance_id,
                retained: Mutex::default(),
            };
            instance.source.sync(&ctx, &scoped)?;
            scoped.retained.into_inner().unwrap()
        } else {
            instance.source.reindex_full(&ctx, &sink)?;
            None
        };
        Ok((sink.changed.load(Ordering::Relaxed), retained))
    })
    .await??;
    let replaced = retained.is_some();
    if let Some(ids) = retained {
        mutation_tx
            .reconcile_source(inst.instance_id.clone(), ids)
            .await?;
    }
    // A source may emit only deletions. Completion must still wait for
    // those to become visible before reporting a successful refresh.
    if changed || replaced {
        mutation_tx.commit_now().await?;
    }
    let count = counter.load(Ordering::Relaxed);
    tracing::info!(instance = %inst.instance_id, count, "Source reindexed");
    Ok(count)
}

/// A plugin usually starts a full scan by purging its previous documents.
/// For an explicit retry, defer that purge until the last batch succeeds.
/// Stream bodies to the writer as usual and keep only the replacement IDs.
struct SyncSink<'a> {
    sink: &'a dyn MutationSink,
    id: &'a str,
    retained: Mutex<Option<HashSet<String>>>,
}

impl MutationSink for SyncSink<'_> {
    fn emit(&self, mutation: SourceMutation) -> Result<()> {
        {
            let mut retained = self.retained.lock().unwrap();
            let mut remember = |doc: &Document| -> Result<()> {
                anyhow::ensure!(
                    doc.source_instance == self.id,
                    "Document belongs to another source instance"
                );
                if let Some(ids) = retained.as_mut() {
                    ids.insert(doc.id.0.clone());
                }
                Ok(())
            };
            match &mutation {
                SourceMutation::DeleteSourceInstance { instance_id } => {
                    anyhow::ensure!(
                        instance_id == self.id,
                        "Cannot replace a different source instance"
                    );
                    *retained = Some(HashSet::new());
                    return Ok(());
                }
                SourceMutation::Upsert(doc) => remember(doc)?,
                SourceMutation::UpsertMany(docs) => docs.iter().try_for_each(remember)?,
                SourceMutation::Delete { doc_id } => {
                    if let Some(ids) = retained.as_mut() {
                        ids.remove(doc_id);
                        return Ok(());
                    }
                }
            }
        }
        self.sink.emit(mutation)
    }
}

struct CountingSink {
    changed: AtomicBool,
    inner: Arc<dyn MutationSink>,
    counter: Arc<AtomicUsize>,
}

impl CountingSink {
    fn new(inner: Arc<dyn MutationSink>, counter: Arc<AtomicUsize>) -> Self {
        Self {
            inner,
            counter,
            changed: AtomicBool::new(false),
        }
    }
}

impl MutationSink for CountingSink {
    fn emit(&self, mutation: SourceMutation) -> Result<()> {
        match &mutation {
            SourceMutation::Upsert(_) => {
                self.counter.fetch_add(1, Ordering::Relaxed);
            }
            SourceMutation::UpsertMany(docs) => {
                self.counter.fetch_add(docs.len(), Ordering::Relaxed);
            }
            _ => {}
        }
        self.inner.emit(mutation)?;
        self.changed.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_core::{Action, Category, DocId};
    use lixun_sources::IndexerSource;
    use lixun_sources::source::{MutationSink as SourceSink, WatchSpec};
    use std::path::PathBuf;

    struct CaptureSink(Mutex<Vec<SourceMutation>>);

    impl SourceSink for CaptureSink {
        fn emit(&self, mutation: SourceMutation) -> Result<()> {
            self.0.lock().unwrap().push(mutation);
            Ok(())
        }
    }

    struct StubSource {
        kind: &'static str,
        emitted_for: Mutex<Vec<String>>,
    }

    impl IndexerSource for StubSource {
        fn supports_sync(&self) -> bool {
            self.kind != "search"
        }

        fn uses_filesystem_indexer(&self) -> bool {
            self.kind == "walk"
        }

        fn reconcile_on_startup(&self) -> bool {
            self.kind == "startup" || self.kind == "walk"
        }

        fn reindex_on_schema_wipe(&self) -> bool {
            false
        }

        fn kind(&self) -> &'static str {
            self.kind
        }
        fn watch_paths(&self, _ctx: &SourceContext) -> Result<Vec<WatchSpec>> {
            Ok(Vec::new())
        }
        fn reindex_full(&self, ctx: &SourceContext, sink: &dyn SourceSink) -> Result<()> {
            self.emitted_for
                .lock()
                .unwrap()
                .push(ctx.instance_id.to_string());
            sink.emit(SourceMutation::DeleteSourceInstance {
                instance_id: ctx.instance_id.to_string(),
            })?;
            if self.kind == "unavailable" {
                anyhow::bail!("source read failed");
            }
            if self.kind == "empty" {
                return Ok(());
            }
            let doc = Document {
                relations: Default::default(),
                id: DocId(format!("{}:1", ctx.instance_id)),
                category: Category::File,
                title: "stub".into(),
                subtitle: String::new(),
                icon_name: None,
                kind_label: None,
                body: None,
                path: String::new(),
                mtime: 0,
                size: 0,
                action: Action::OpenFile {
                    path: PathBuf::from("/"),
                },
                extract_fail: false,
                sender: None,
                recipients: None,
                source_instance: ctx.instance_id.to_string(),
                mime: None,
                secondary_action: None,
                extra: Vec::new(),
            };
            sink.emit(SourceMutation::Upsert(Box::new(doc)))?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_refresh_preserves_prior_entries_and_empty_success_purges_only_its_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let index =
            lixun_index::LixunIndex::create_or_open(tmp.path(), Default::default()).unwrap();
        let (tx, search, _writer) = crate::index_service::spawn_writer_service(index).unwrap();
        let instance = |id: &str, kind| SourceInstance {
            instance_id: id.into(),
            state_dir: tmp.path().to_owned(),
            activity: Arc::default(),
            source: Arc::new(StubSource {
                kind,
                emitted_for: Mutex::default(),
            }),
        };
        for id in ["one", "two"] {
            index_plugin(&tx, &instance(id, "archive"), true)
                .await
                .unwrap();
        }
        let before = search.all_doc_ids().await.unwrap();
        assert_eq!(before.len(), 2);
        assert!(
            index_plugin(&tx, &instance("one", "unavailable"), true)
                .await
                .is_err()
        );
        tx.commit_now().await.unwrap();
        assert_eq!(search.all_doc_ids().await.unwrap(), before);
        index_plugin(&tx, &instance("one", "empty"), true)
            .await
            .unwrap();
        assert_eq!(
            search.all_doc_ids().await.unwrap(),
            HashSet::from(["two:1".into()])
        );
    }

    #[test]
    fn a_sync_target_must_be_unique_and_explicitly_supported() {
        let tmp = tempfile::tempdir().unwrap();
        let mut registry = SourceRegistry::new();
        let stub = Arc::new(StubSource {
            kind: "search",
            emitted_for: Mutex::default(),
        });
        registry.register("dynamic".into(), tmp.path(), stub.clone());
        assert!(registry.statuses().is_empty());
        assert!(registry.sync_target("dynamic").is_err());
        assert!(registry.sync_target("").is_err());
        assert!(registry.sync_target("absent").is_err());
        let active = Arc::new(StubSource {
            kind: "archive",
            emitted_for: Mutex::default(),
        });
        registry.register("primary".into(), tmp.path(), active);
        assert_eq!(registry.statuses().len(), 1);
        assert!(registry.sync_target("primary").is_ok());
        registry.register("primary".into(), tmp.path(), stub);
        assert!(registry.sync_target("primary").is_err());
    }

    #[tokio::test]
    async fn manual_rebuild_includes_a_source_that_opts_out_after_schema_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let index = lixun_index::LixunIndex::create_or_open(
            tmp.path().to_str().unwrap(),
            Default::default(),
        )
        .unwrap();
        let (tx, search, _writer) = crate::index_service::spawn_writer_service(index).unwrap();
        let mut registry = SourceRegistry::new();
        registry.instances.push(crate::registry::SourceInstance {
            activity: Arc::default(),
            instance_id: "archive".into(),
            state_dir: tmp.path().to_owned(),
            source: Arc::new(StubSource {
                kind: "archive",
                emitted_for: Mutex::new(Vec::new()),
            }),
        });
        assert_eq!(
            reindex_non_fs_from_registry(&tx, &registry, ReindexReason::SchemaWipe)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            reindex_non_fs_from_registry(&tx, &registry, ReindexReason::Manual)
                .await
                .unwrap(),
            1
        );
        tx.commit_now().await.unwrap();
        assert!(search.all_doc_ids().await.unwrap().contains("archive:1"));
    }

    #[tokio::test]
    async fn warm_start_reconciles_only_opted_in_non_filesystem_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let index =
            lixun_index::LixunIndex::create_or_open(tmp.path(), Default::default()).unwrap();
        let (tx, search, _writer) = crate::index_service::spawn_writer_service(index).unwrap();
        let mut registry = SourceRegistry::new();
        for kind in ["walk", "startup", "archive"] {
            registry.instances.push(crate::registry::SourceInstance {
                activity: Arc::default(),
                instance_id: kind.into(),
                state_dir: tmp.path().to_owned(),
                source: Arc::new(StubSource {
                    kind,
                    emitted_for: Mutex::new(Vec::new()),
                }),
            });
        }
        let count = reindex_non_fs_from_registry(&tx, &registry, ReindexReason::Startup)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            search.all_doc_ids().await.unwrap(),
            HashSet::from(["startup:1".into()])
        );
    }

    #[test]
    fn counting_sink_counts_only_upserts() {
        let inner: Arc<dyn MutationSink> = Arc::new(CaptureSink(Mutex::new(Vec::new())));
        let counter = Arc::new(AtomicUsize::new(0));
        let sink = CountingSink::new(Arc::clone(&inner), Arc::clone(&counter));

        sink.emit(SourceMutation::DeleteSourceInstance {
            instance_id: "x".into(),
        })
        .unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        let doc = Document {
            relations: Default::default(),
            id: DocId("x:1".into()),
            category: Category::File,
            title: String::new(),
            subtitle: String::new(),
            icon_name: None,
            kind_label: None,
            body: None,
            path: String::new(),
            mtime: 0,
            size: 0,
            action: Action::OpenFile {
                path: PathBuf::from("/"),
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            source_instance: "x".into(),
            mime: None,
            secondary_action: None,
            extra: Vec::new(),
        };
        sink.emit(SourceMutation::Upsert(Box::new(doc))).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 1);

        sink.emit(SourceMutation::Delete {
            doc_id: "x:1".into(),
        })
        .unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 1);

        let mk_doc = |id: &str| Document {
            relations: Default::default(),
            id: DocId(id.into()),
            category: Category::File,
            title: String::new(),
            subtitle: String::new(),
            icon_name: None,
            kind_label: None,
            body: None,
            path: String::new(),
            mtime: 0,
            size: 0,
            action: Action::OpenFile {
                path: PathBuf::from("/"),
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            source_instance: "x".into(),
            mime: None,
            secondary_action: None,
            extra: Vec::new(),
        };
        sink.emit(SourceMutation::UpsertMany(vec![
            mk_doc("x:2"),
            mk_doc("x:3"),
            mk_doc("x:4"),
        ]))
        .unwrap();
        assert_eq!(
            counter.load(Ordering::Relaxed),
            4,
            "UpsertMany must add len to counter"
        );
    }

    #[test]
    fn stub_source_emits_delete_then_upsert() {
        let stub = Arc::new(StubSource {
            kind: "stub",
            emitted_for: Mutex::new(Vec::new()),
        });
        let sink = CaptureSink(Mutex::new(Vec::new()));
        let tmp = PathBuf::from("/tmp");
        let ctx = SourceContext {
            instance_id: "stub:1",
            state_dir: &tmp,
        };
        stub.reindex_full(&ctx, &sink).unwrap();
        let captured = sink.0.into_inner().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(matches!(
            captured[0],
            SourceMutation::DeleteSourceInstance { .. }
        ));
        assert!(matches!(captured[1], SourceMutation::Upsert(_)));
        assert_eq!(
            stub.emitted_for.lock().unwrap().as_slice(),
            &["stub:1".to_string()]
        );
    }
}
