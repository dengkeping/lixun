//! Library-side indexing entry points so the logic can be tested without
//! the daemon binary scaffolding in `main.rs`.

use anyhow::Result;
use lixun_core::Document;
use lixun_sources::manifest::Manifest;
use lixun_sources::source::{Mutation as SourceMutation, MutationSink, SourceContext};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    let mut manifest = Manifest::load(state_dir);
    manifest.include_indexed_paths(&indexed_ids);
    drop(indexed_ids);
    let (fs_count, manifest, deleted, policy) = {
        let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<Vec<Document>>(2);
        let fs_source = config.build_fs_source()?;
        let policy = Box::new(fs_source.path_policy());
        let runtime = tokio::runtime::Handle::current();
        let walk_task = tokio::task::spawn_blocking(move || -> Result<_> {
            let deleted =
                fs_source.index_incremental_batched(&mut manifest, &HashSet::new(), |docs| {
                    runtime
                        .block_on(batch_tx.send(docs))
                        .map_err(|_| anyhow::anyhow!("reindex consumer closed"))
                })?;
            Ok((manifest, deleted))
        });

        let mut fs_count = 0usize;
        while let Some(batch) = batch_rx.recv().await {
            fs_count += batch.len();
            mutation_tx.send(Mutation::UpsertMany(batch)).await?;
            // Backpressure only: wait for the writer to ingest the batch,
            // not for a commit — barrier() here would clamp throughput to
            // one batch per COMMIT_MIN_INTERVAL while extractors sit idle.
            mutation_tx.applied().await?;
        }
        let (manifest, deleted) = walk_task.await??;
        (fs_count, manifest, deleted, policy)
    };

    mutation_tx
        .send(Mutation::ReconcileFiles(deleted, policy))
        .await?;
    let other_count =
        reindex_non_fs_from_registry(mutation_tx, registry, ReindexReason::Manual).await?;
    mutation_tx.commit_now().await?;
    manifest.save_checked(state_dir)?;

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
    let mut manifest = Manifest::load(state_dir);
    let indexed_ids: HashSet<String> = search.all_doc_ids().await.unwrap_or_else(|e| {
        tracing::warn!(
            "Could not enumerate existing index doc ids ({}); treating index as empty, will re-surface all manifest entries",
            e
        );
        HashSet::new()
    });
    tracing::info!(
        "Incremental indexer: manifest has {} entries, index has {} docs",
        manifest.len(),
        indexed_ids.len()
    );

    let fs_count = {
        let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<Vec<Document>>(2);
        let fs_source = config.build_fs_source()?;
        let policy = Box::new(fs_source.path_policy());
        let manifest_for_walk = std::mem::take(&mut manifest);
        let runtime = tokio::runtime::Handle::current();

        let walk_task = tokio::task::spawn_blocking(move || -> Result<(Manifest, Vec<String>)> {
            let mut manifest = manifest_for_walk;
            let deleted =
                fs_source.index_incremental_batched(&mut manifest, &indexed_ids, |docs| {
                    runtime
                        .block_on(batch_tx.send(docs))
                        .map_err(|_| anyhow::anyhow!("indexer consumer closed"))?;
                    Ok(())
                })?;
            Ok((manifest, deleted))
        });

        let mut fs_count = 0usize;
        while let Some(batch) = batch_rx.recv().await {
            fs_count += batch.len();
            mutation_tx.send(Mutation::UpsertMany(batch)).await?;
            // Backpressure only — see reindex_full for why not barrier().
            mutation_tx.applied().await?;
        }

        let (returned_manifest, deleted_ids) = walk_task.await??;
        manifest = returned_manifest;

        let had_deletes = !deleted_ids.is_empty();
        if had_deletes {
            let del_count = deleted_ids.len();
            mutation_tx
                .send(Mutation::ReconcileFiles(deleted_ids, policy))
                .await?;
            tracing::info!(
                "Filesystem incremental: +{} docs, -{} deleted",
                fs_count,
                del_count
            );
        } else if fs_count > 0 {
            tracing::info!("Filesystem incremental: +{} docs", fs_count);
        }

        if fs_count > 0 || had_deletes {
            // One durable commit before manifest.save below, so the
            // manifest never claims work the index hasn't persisted.
            mutation_tx.commit_now().await?;
        }

        fs_count
    };

    let reason = if rebuilt_from_scratch {
        ReindexReason::SchemaWipe
    } else {
        ReindexReason::Startup
    };
    let other_count = reindex_non_fs_from_registry(mutation_tx, registry, reason).await?;

    if rebuilt_from_scratch {
        // The manifest retains entries on unavailable mounts. A staging
        // generation starts empty and cannot publish until these are restored.
        mutation_tx.commit_now().await?;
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
    let writer_sink: Arc<dyn MutationSink> = Arc::new(WriterSink::new(mutation_tx.clone()));
    let counter = Arc::new(AtomicUsize::new(0));
    let counting_sink: Arc<dyn MutationSink> = Arc::new(CountingSink::new(
        Arc::clone(&writer_sink),
        Arc::clone(&counter),
    ));

    let mut ran = false;
    for inst in &registry.instances {
        if !reason.includes(inst) {
            continue;
        }
        ran = true;
        let instance_id = inst.instance_id.clone();
        let state_dir = inst.state_dir.clone();
        let source = Arc::clone(&inst.source);
        let sink_for_task = Arc::clone(&counting_sink);
        let before = counter.load(Ordering::Relaxed);

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<()>>();
        tokio::task::spawn_blocking(move || {
            let ctx = SourceContext {
                instance_id: &instance_id,
                state_dir: &state_dir,
            };
            let r = source.reindex_full(&ctx, sink_for_task.as_ref());
            let _ = tx.send(r);
        });
        if let Err(error) = rx.await? {
            if matches!(reason, ReindexReason::Startup) {
                tracing::warn!(instance = %inst.instance_id, %error, "startup reconciliation failed");
                continue;
            }
            return Err(error);
        }
        mutation_tx.applied().await?;
        let emitted = counter.load(Ordering::Relaxed) - before;
        tracing::info!(
            "Source instance {} reindexed ({} upserts)",
            inst.instance_id,
            emitted
        );
    }

    if ran && matches!(reason, ReindexReason::Startup) {
        // A source can emit only deletions, without contributing upserts.
        mutation_tx.commit_now().await?;
    }
    Ok(counter.load(Ordering::Relaxed))
}

struct CountingSink {
    inner: Arc<dyn MutationSink>,
    counter: Arc<AtomicUsize>,
}

impl CountingSink {
    fn new(inner: Arc<dyn MutationSink>, counter: Arc<AtomicUsize>) -> Self {
        Self { inner, counter }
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
        self.inner.emit(mutation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_core::{Action, Category, DocId};
    use lixun_sources::IndexerSource;
    use lixun_sources::source::{MutationSink as SourceSink, WatchSpec};
    use std::path::PathBuf;
    use std::sync::Mutex;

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
            let doc = Document {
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
