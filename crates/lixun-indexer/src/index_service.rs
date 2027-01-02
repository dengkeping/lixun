//! Index service: single long-lived IndexWriter behind a mutation channel.
//!
//! All writers (reconciler, watcher, source_watcher, user reindex) send
//! `Mutation`s via `IndexMutationTx`. One writer task owns the sole
//! `tantivy::IndexWriter` and commits on a timer. Search path uses
//! `SearchHandle` and never waits on the writer.

use anyhow::Result;
use lixun_core::Document;
use lixun_index::{LixunIndex, TantivyDoc, TantivyIndexWriter};
use lixun_mutation::{MutationBatch, MutationBroadcaster, NoopBroadcaster, UpsertedDoc};
use lixun_sources::source::Mutation as SourceMutation;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, oneshot};

static COMMITS: AtomicU64 = AtomicU64::new(0);
static LAST_COMMIT_LATENCY_MS: AtomicU64 = AtomicU64::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Post-commit broadcast tasks that failed to join (panicked or were
/// cancelled). Module-internal on purpose: surfacing it through
/// `stats()` would ripple into the `lixun_ipc::WriterStats` wire
/// type. Read it via [`broadcast_failures`].
static BROADCAST_FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn stats() -> (u64, u64, u64) {
    (
        COMMITS.load(Ordering::Relaxed),
        LAST_COMMIT_LATENCY_MS.load(Ordering::Relaxed),
        GENERATION.load(Ordering::Relaxed),
    )
}

/// Count of post-commit mutation broadcasts whose `spawn_blocking`
/// task did not complete cleanly. Not part of [`stats`] to keep the
/// IPC `WriterStats` wire type stable.
pub fn broadcast_failures() -> u64 {
    BROADCAST_FAILURES.load(Ordering::Relaxed)
}

const COMMIT_MIN_INTERVAL: Duration = Duration::from_secs(3);
const COMMIT_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// Bound on concurrent searches dispatched to `spawn_blocking`. Sized at
/// 2× CPU cores per Meilisearch / Tantivy guidance: enough to soak the
/// thread pool but not so much that a flood of slow queries starves the
/// writer task or balloons RAM via pinned searcher generations. Floored
/// at 4 so single-core dev machines still parallelise BM25/ANN fan-out.
fn default_search_concurrency() -> usize {
    (std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
        * 2)
    .max(4)
}

/// Default Tantivy writer heap when callers do not pass an explicit
/// budget. Retained for `spawn_writer_service` legacy entry points and
/// existing tests that pre-date the impact-profile wiring.
pub const DEFAULT_WRITER_HEAP_BYTES: usize = 100_000_000;

#[allow(dead_code)]
pub enum Mutation {
    /// Return this source operation's result before waiting for a commit.
    ApplySource {
        mutation: SourceMutation,
        receipt: oneshot::Sender<Result<()>>,
    },
    Upsert(Box<Document>),
    Delete(String),
    UpsertMany(Vec<Document>),
    DeleteMany(Vec<String>),
    ReconcileFiles(Vec<String>, Box<lixun_sources::exclude::PathPolicy>),
    /// Finish an instance refresh by removing only obsolete documents.
    ReconcileSource {
        instance_id: String,
        retained: HashSet<String>,
        receipt: oneshot::Sender<Result<()>>,
    },
    /// Purge every doc whose id equals `prefix` OR starts with
    /// `prefix + "/"`. Sole entry point for directory removals and
    /// rename-aways: a watched dir vanishes, the watcher emits this
    /// once, and the writer enumerates affected ids client-side from
    /// `subtree_doc_ids()` plus any uncommitted upserts staged in the same
    /// batch, then issues exact-term deletes — no Tantivy schema
    /// change, no prefix/regex query.
    DeleteSubtree(String),
    DeleteSourceInstance {
        instance_id: String,
    },
    /// Fetch the existing document by `doc_id`, overwrite its `body`,
    /// and write it back. Silently skipped if no document matches
    /// (the doc was deleted between enqueue and OCR). Used by the
    /// deferred OCR worker to inject OCR'd text into the live index.
    ///
    /// `expected_mtime` is the file mtime captured when the OCR job
    /// was enqueued (the OCR queue row carries it). The write-back
    /// is a read-modify-write against the last-committed reader, so
    /// without a guard it would clobber any newer upsert for the
    /// same doc that landed between enqueue and apply — whether
    /// already committed or still staged in the current batch. When
    /// `Some`, the writer skips the body injection if either copy of
    /// the doc carries a newer mtime. `None` preserves the old
    /// unguarded behavior for producers without an mtime snapshot.
    UpsertBody {
        doc_id: String,
        body: String,
        expected_mtime: Option<i64>,
        /// Production OCR records are removed only after a durable write.
        receipt: Option<oneshot::Sender<Result<u64>>>,
    },
    /// Reply woken with the commit generation once every prior mutation has
    /// been applied and a commit has completed.
    Barrier(oneshot::Sender<Result<u64>>),
    /// Reply woken once every prior mutation has been applied to the
    /// index writer — NOT necessarily committed. Cheap backpressure
    /// ack for bulk producers (crawl batches): unlike `Barrier`, it
    /// does not park the producer until the commit timer fires, so
    /// ingest throughput is bounded by writer speed instead of
    /// `COMMIT_MIN_INTERVAL`.
    Applied(oneshot::Sender<()>),
    Shutdown,
    /// Force a commit now and reply with the resulting generation.
    CommitNow(oneshot::Sender<Result<u64>>),
}

#[derive(Clone)]
pub struct IndexMutationTx {
    tx: mpsc::Sender<Mutation>,
}

impl IndexMutationTx {
    pub async fn send(&self, m: Mutation) -> Result<()> {
        self.tx
            .send(m)
            .await
            .map_err(|_| anyhow::anyhow!("index writer service has shut down"))
    }

    /// An acknowledgement belongs to one producer and its own mutation.
    /// The caller still commits at the end of a successful synchronization.
    pub async fn apply_source(&self, mutation: SourceMutation) -> Result<()> {
        if matches!(&mutation, SourceMutation::UpsertMany(docs) if docs.is_empty()) {
            return Ok(());
        }
        let (receipt, applied) = oneshot::channel();
        self.send(Mutation::ApplySource { mutation, receipt })
            .await?;
        applied
            .await
            .map_err(|_| anyhow::anyhow!("source update acknowledgement dropped"))?
    }

    pub(crate) async fn reconcile_source(
        &self,
        instance_id: String,
        retained: HashSet<String>,
    ) -> Result<()> {
        let (receipt, staged) = oneshot::channel();
        self.send(Mutation::ReconcileSource {
            instance_id,
            retained,
            receipt,
        })
        .await?;
        staged
            .await
            .map_err(|_| anyhow::anyhow!("source reconciliation interrupted"))?
    }

    pub async fn barrier(&self) -> Result<u64> {
        let (tx, rx) = oneshot::channel();
        self.send(Mutation::Barrier(tx)).await?;
        rx.await
            .map_err(|_| anyhow::anyhow!("barrier dropped before commit"))?
    }

    /// Wait until every previously sent mutation has been applied to
    /// the index writer (backpressure), without waiting for a commit.
    pub async fn applied(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Mutation::Applied(tx)).await?;
        rx.await.map_err(|_| anyhow::anyhow!("applied ack dropped"))
    }

    pub async fn commit_now(&self) -> Result<u64> {
        let (tx, rx) = oneshot::channel();
        self.send(Mutation::CommitNow(tx)).await?;
        rx.await
            .map_err(|_| anyhow::anyhow!("commit_now dropped"))?
    }
}

/// Read-only handle to the index for the search path. Cheap to clone.
///
/// Holds an `Arc<LixunIndex>` directly — no `Mutex`. Tantivy's
/// `IndexReader` is internally `Arc`-cloneable and lock-free, and
/// `LixunIndex`'s read methods (`search`, `search_with_breakdown`,
/// `all_doc_ids`, `hydrate_doc_by_id`, `get_body_by_id`,
/// `get_doc_by_id`) all take `&self`. The writer task in this same
/// crate also holds a clone of the same `Arc<LixunIndex>` and only
/// touches its own `IndexWriter`; per the Tantivy ARCHITECTURE
/// guarantee, a commit on the writer never blocks an in-flight
/// searcher (segments are immutable, old generations stay mmap'd
/// until all searchers drop them). All synchronous tantivy work is
/// dispatched via `tokio::task::spawn_blocking` to keep the async
/// runtime responsive, with a `Semaphore` bounding in-flight
/// searches at ~2× CPU cores.
#[derive(Clone)]
pub struct SearchHandle {
    index: Arc<LixunIndex>,
    catalog: Option<Arc<crate::catalog::Catalog>>,
    permits: Arc<Semaphore>,
    /// Bounded lexical result cache keyed by (query text, limit, category,
    /// reload epoch, hidden ids). The epoch component means a commit+reload
    /// naturally invalidates every prior entry; stage-2 (frecency /
    /// latch) is applied downstream per request, so click feedback
    /// stays live even on a cache hit.
    result_cache: Arc<std::sync::Mutex<ResultCache>>,
}

type CachedPairs = Vec<(lixun_core::Hit, lixun_core::ScoreBreakdown)>;

type CacheKey = (String, u32, Option<lixun_core::Category>, u64);

#[derive(Default)]
struct ResultCache {
    hidden: Arc<BTreeSet<String>>,
    pages: std::collections::HashMap<CacheKey, CachedPairs>,
}

const RESULT_CACHE_MAX: usize = 64;

impl ResultCache {
    fn get(&self, key: &CacheKey, hidden: &Arc<BTreeSet<String>>) -> Option<CachedPairs> {
        if self.hidden != *hidden {
            return None;
        }
        self.pages.get(key).cloned()
    }

    fn put(&mut self, key: CacheKey, hidden: Arc<BTreeSet<String>>, pairs: CachedPairs) {
        // Keep one shared snapshot for the entire cache. A hide or unhide
        // invalidates the pages without copying or hashing ids on every hit.
        if self.pages.len() >= RESULT_CACHE_MAX || self.hidden != hidden {
            self.pages.clear();
        }
        self.hidden = hidden;
        self.pages.insert(key, pairs);
    }
}

impl SearchHandle {
    pub fn new(index: Arc<LixunIndex>) -> Self {
        Self::with_concurrency(index, default_search_concurrency())
    }

    pub fn with_concurrency(index: Arc<LixunIndex>, concurrency: usize) -> Self {
        Self {
            index,
            catalog: None,
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            result_cache: Arc::default(),
        }
    }

    /// Serve a frozen generation until the replacement is ready. Keep
    /// independent, inexpensive catalogs current even if the writer stalls.
    pub fn previous_generation(index: LixunIndex, registry: Arc<crate::SourceRegistry>) -> Self {
        let mut reader = Self::new(Arc::new(index));
        if registry
            .instances
            .iter()
            .any(|i| i.source.live_catalog().is_some())
        {
            reader.catalog = Some(Arc::new(crate::catalog::Catalog::new(registry)));
        }
        reader
    }

    async fn run_blocking<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&LixunIndex) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("search semaphore closed"))?;
        let index = Arc::clone(&self.index);
        // A cancelled request cannot cancel a running blocking job. Let
        // the job retain its concurrency slot until it really finishes.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(&index)
        })
        .await
        .map_err(|e| anyhow::anyhow!("search task join error: {e}"))?
    }

    pub async fn search(&self, query: &lixun_core::Query) -> Result<Vec<lixun_core::Hit>> {
        Ok(self
            .search_with_breakdown(query)
            .await?
            .into_iter()
            .map(|(hit, _)| hit)
            .collect())
    }

    pub async fn search_with_breakdown(
        &self,
        query: &lixun_core::Query,
    ) -> Result<Vec<(lixun_core::Hit, lixun_core::ScoreBreakdown)>> {
        self.search_in_category(query, None).await
    }

    pub async fn search_in_category(
        &self,
        query: &lixun_core::Query,
        category: Option<lixun_core::Category>,
    ) -> Result<CachedPairs> {
        self.search_visible(query, category, Arc::default()).await
    }

    pub async fn search_visible(
        &self,
        query: &lixun_core::Query,
        category: Option<lixun_core::Category>,
        hidden: Arc<BTreeSet<String>>,
    ) -> Result<CachedPairs> {
        let key = (
            query.text.clone(),
            query.limit,
            category,
            self.reload_epoch(),
        );
        if let Ok(cache) = self.result_cache.lock()
            && let Some(pairs) = cache.get(&key, &hidden)
        {
            return Ok(pairs);
        }
        let q = query.clone();
        let excluded = Arc::clone(&hidden);
        let catalog = self.catalog.clone();
        let (pairs, cacheable) = self
            .run_blocking(move |idx| {
                if let Some(snapshot) = catalog.as_ref().and_then(|c| c.snapshot(idx)) {
                    return Ok((snapshot.search(idx, &q, category, &excluded)?, true));
                }
                // Retry on the next query if reading a live source failed.
                Ok((
                    idx.search_visible(&q, category, &excluded)?,
                    catalog.is_none(),
                ))
            })
            .await?;
        if cacheable && let Ok(mut cache) = self.result_cache.lock() {
            cache.put(key, hidden, pairs.clone());
        }
        Ok(pairs)
    }

    pub async fn ids_in_category(
        &self,
        ids: std::collections::HashSet<String>,
        category: lixun_core::Category,
    ) -> Result<std::collections::HashSet<String>> {
        self.run_blocking(move |idx| idx.ids_in_category(&ids, category))
            .await
    }

    pub fn document_count(&self) -> u64 {
        self.index.reader().searcher().num_docs()
    }

    pub async fn all_doc_ids(&self) -> Result<std::collections::HashSet<String>> {
        self.run_blocking(|idx| idx.all_doc_ids()).await
    }

    /// Returns true when the doc identified by `doc_id` exists in the
    /// live index AND has a non-empty stored body. Used by the DB-16
    /// OCR enqueue short-circuit so a fresh reindex does not re-queue
    /// documents whose body was recovered in a prior OCR pass.
    pub async fn has_body(&self, doc_id: &str) -> Result<bool> {
        let id = doc_id.to_string();
        self.run_blocking(move |idx| Ok(idx.get_body_by_id(&id)?.is_some()))
            .await
    }

    pub async fn document_targets(
        &self,
        ids: Vec<String>,
    ) -> Result<Vec<(lixun_core::Hit, Option<String>)>> {
        self.resolve(ids, LixunIndex::document_targets).await
    }

    async fn resolve<T: Send + 'static>(
        &self,
        ids: Vec<String>,
        lookup: fn(&LixunIndex, &[String]) -> Result<Vec<T>>,
    ) -> Result<Vec<T>> {
        let catalog = self.catalog.clone();
        self.run_blocking(move |idx| {
            if !ids.is_empty()
                && let Some(snapshot) = catalog.and_then(|c| c.snapshot(idx))
            {
                return snapshot.resolve(idx, &ids, lookup);
            }
            lookup(idx, &ids)
        })
        .await
    }

    /// Detect a reader refresh between related lookups and target resolution.
    pub fn reload_epoch(&self) -> u64 {
        // The previous reader is frozen; only its live catalog can change.
        self.catalog
            .as_ref()
            .map_or_else(|| self.index.reload_epoch(), |c| c.revision())
    }

    pub async fn confirmed_links(
        &self,
        anchors: Vec<String>,
        visible: impl Fn(&str, &str) -> bool + Send + 'static,
    ) -> Result<lixun_index::ConfirmedLinks> {
        self.run_blocking(move |idx| idx.confirmed_links(&anchors, visible))
            .await
    }

    pub async fn related(
        &self,
        doc_id: String,
        other_id: Option<String>,
        visible: impl Fn(&str, &str) -> bool + Send + 'static,
    ) -> Result<lixun_index::RelatedResult> {
        self.run_blocking(move |idx| idx.related(&doc_id, other_id.as_deref(), visible))
            .await
    }

    pub async fn get_body(&self, doc_id: &str) -> Result<Option<String>> {
        let id = doc_id.to_string();
        self.run_blocking(move |idx| idx.get_body_by_id(&id)).await
    }

    /// Synchronous body lookup for callers already running on a
    /// blocking-capable thread (rayon workers, `spawn_blocking`
    /// closures). Must not be called from an async task: the tantivy
    /// read blocks the calling thread.
    pub fn get_body_blocking(&self, doc_id: &str) -> Result<Option<String>> {
        self.index.get_body_by_id(doc_id)
    }

    pub fn get_body_if_current_blocking(
        &self,
        doc_id: &str,
        mtime: i64,
        size: u64,
    ) -> Result<Option<String>> {
        Ok(self
            .index
            .get_doc_by_id(doc_id)?
            .filter(|doc| doc.mtime == mtime && doc.size == size)
            .and_then(|doc| doc.body)
            .filter(|text| !text.trim().is_empty()))
    }

    /// Reconstruct a `Hit` + `ScoreBreakdown` for a single doc without
    /// running a query. The breakdown is degenerate (tantivy=0.0,
    /// multipliers=1.0) because there is no query context; the caller
    /// (Wave D fusion) assigns the final fused score before publishing.
    pub async fn hydrate_doc(
        &self,
        doc_id: &str,
    ) -> Result<Option<(lixun_core::Hit, lixun_core::ScoreBreakdown)>> {
        Ok(self.hydrate_docs(vec![doc_id.to_string()]).await?.pop())
    }

    /// Batch hydration: one blocking hop for the whole id list instead
    /// of one `spawn_blocking` round trip per doc. Ids with no live doc
    /// are skipped; order is preserved.
    pub async fn hydrate_docs(
        &self,
        doc_ids: Vec<String>,
    ) -> Result<Vec<(lixun_core::Hit, lixun_core::ScoreBreakdown)>> {
        self.resolve(doc_ids, LixunIndex::hydrate_docs_by_ids).await
    }
}

#[async_trait::async_trait]
impl lixun_mutation::DocStore for SearchHandle {
    async fn all_doc_ids(&self) -> Result<std::collections::HashSet<String>> {
        SearchHandle::all_doc_ids(self).await
    }

    async fn hydrate_doc(
        &self,
        doc_id: &str,
    ) -> Result<Option<(lixun_core::Hit, lixun_core::ScoreBreakdown)>> {
        SearchHandle::hydrate_doc(self, doc_id).await
    }

    async fn get_body(&self, doc_id: &str) -> Result<Option<String>> {
        SearchHandle::get_body(self, doc_id).await
    }
}

pub fn spawn_writer_service(
    index: LixunIndex,
) -> Result<(
    IndexMutationTx,
    SearchHandle,
    tokio::task::JoinHandle<Result<()>>,
)> {
    spawn_writer_service_with_broadcaster(
        index,
        Arc::new(NoopBroadcaster),
        DEFAULT_WRITER_HEAP_BYTES,
        4,
    )
}

/// Variant of [`spawn_writer_service`] that fires
/// `broadcaster.broadcast` from `tokio::task::spawn_blocking` after
/// every successful commit. A bounded queue serializes committed generations
/// and applies backpressure only when the consumer falls behind.
///
/// `tantivy_heap_bytes` and `tantivy_num_threads` are seeded from the
/// active [`lixun_core::ImpactProfile`] by the daemon caller.
pub fn spawn_writer_service_with_broadcaster(
    index: LixunIndex,
    broadcaster: Arc<dyn MutationBroadcaster>,
    tantivy_heap_bytes: usize,
    tantivy_num_threads: usize,
) -> Result<(
    IndexMutationTx,
    SearchHandle,
    tokio::task::JoinHandle<Result<()>>,
)> {
    let num_threads = tantivy_num_threads.max(1);
    let writer = index.writer_with_num_threads(num_threads, tantivy_heap_bytes)?;

    let shared = Arc::new(index);
    let search = SearchHandle::new(Arc::clone(&shared));

    let (tx, rx) = mpsc::channel::<Mutation>(4096);

    let handle = tokio::spawn(writer_loop(
        shared,
        writer,
        rx,
        broadcaster,
        tantivy_heap_bytes,
    ));

    Ok((IndexMutationTx { tx }, search, handle))
}

async fn writer_loop(
    shared: Arc<LixunIndex>,
    mut writer: TantivyIndexWriter<TantivyDoc>,
    mut rx: mpsc::Receiver<Mutation>,
    broadcaster: Arc<dyn MutationBroadcaster>,
    heap_bytes: usize,
) -> Result<()> {
    let mut dirty = false;
    let mut last_commit = Instant::now();
    let mut generation: u64 = 0;
    let mut pending_barriers: Vec<oneshot::Sender<Result<u64>>> = Vec::new();
    let mut pending_batch = PendingBatch {
        needs_delete_ids: broadcaster.needs_delete_ids(),
        ..Default::default()
    };
    let (committed, mut batches) = mpsc::channel::<MutationBatch>(2);
    let delivery = tokio::spawn(async move {
        while let Some(batch) = batches.recv().await {
            let generation = batch.generation;
            let consumer = broadcaster.clone();
            if let Err(error) =
                tokio::task::spawn_blocking(move || consumer.broadcast(&batch)).await
            {
                BROADCAST_FAILURES.fetch_add(1, Ordering::Relaxed);
                tracing::error!(generation, %error, "IndexService: post-commit broadcast failed");
            }
        }
    });
    // Prefixes deleted by `DeleteSubtree` in the current uncommitted
    // batch. `collect_subtree_ids` only sees committed ids plus
    // already-staged upserts, so an upsert that was queued in the
    // channel behind the delete and processed afterwards would
    // silently re-create an orphan under the deleted prefix. Any
    // upsert landing under a tombstoned prefix before the next
    // commit is dropped instead. Cleared by `do_commit` once the
    // batch is durable.
    let mut subtree_tombstones: HashSet<String> = HashSet::new();
    let mut commit_tick = tokio::time::interval(COMMIT_CHECK_INTERVAL);
    commit_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    tracing::info!(
        "IndexService: writer started, heap={} MiB, min commit interval {:?}",
        heap_bytes / (1024 * 1024),
        COMMIT_MIN_INTERVAL
    );

    loop {
        // Give the commit timer a chance even during a sustained import.
        tokio::select! {
            maybe_mutation = rx.recv() => {
                let Some(mutation) = maybe_mutation else {
                    break;
                };
                match mutation {
                    Mutation::Shutdown => break,

                    Mutation::Barrier(reply) if !dirty => {
                        let _ = reply.send(Ok(generation));
                    }

                    Mutation::CommitNow(reply) => {
                        pending_barriers.push(reply);
                        match do_commit(
                            &shared,
                            &mut writer,
                            &mut generation,
                            &mut pending_barriers,
                            &mut subtree_tombstones,
                            &mut dirty,
                            &mut last_commit,
                        ) {
                            Ok(()) => pending_batch.flush(generation, &committed).await?,
                            Err(e) => {
                                tracing::error!("IndexService: commit_now failed: {}", e);
                            }
                        }
                    }

                    change => {
                        dirty |= stage_mutation(
                            change,
                            &shared,
                            &mut writer,
                            &mut pending_batch,
                            &mut pending_barriers,
                            &mut subtree_tombstones,
                        );
                    }
                }
            }

            _ = commit_tick.tick() => {
                if dirty && last_commit.elapsed() >= COMMIT_MIN_INTERVAL {
                    match do_commit(
                        &shared,
                        &mut writer,
                        &mut generation,
                        &mut pending_barriers,
                        &mut subtree_tombstones,
                        &mut dirty,
                        &mut last_commit,
                    ) {
                        Ok(()) => pending_batch.flush(generation, &committed).await?,
                        Err(e) => {
                            tracing::error!("IndexService: periodic commit failed: {}", e);
                        }
                    }
                }
            }
        }
    }

    tracing::info!("IndexService: shutdown, draining and committing");
    rx.close();
    while let Some(mutation) = rx.recv().await {
        dirty |= stage_mutation(
            mutation,
            &shared,
            &mut writer,
            &mut pending_batch,
            &mut pending_barriers,
            &mut subtree_tombstones,
        );
    }
    if dirty {
        do_commit(
            &shared,
            &mut writer,
            &mut generation,
            &mut pending_barriers,
            &mut subtree_tombstones,
            &mut dirty,
            &mut last_commit,
        )?;
        pending_batch.flush(generation, &committed).await?;
    }
    for reply in pending_barriers.drain(..) {
        let _ = reply.send(Ok(generation));
    }
    drop(committed);
    delivery.await?;
    tracing::info!(
        "IndexService: writer task exiting at generation {}",
        generation
    );
    Ok(())
}

/// Handle both fire-and-forget watcher traffic and acknowledged source jobs.
/// Keep earlier successes dirty if a later operation in the same batch fails.
fn stage_change(
    change: SourceMutation,
    receipt: Option<oneshot::Sender<Result<()>>>,
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    pending: &mut PendingBatch,
    tombstones: &HashSet<String>,
) -> bool {
    let mut dirty = false;
    let mut upsert = |doc: &Document| -> Result<()> {
        if !discard_removed_document(doc, tombstones) {
            shared.upsert(doc, writer)?;
            pending.upsert(doc);
            dirty = true;
        }
        Ok(())
    };
    let result = match change {
        SourceMutation::Upsert(doc) => upsert(&doc),
        SourceMutation::UpsertMany(docs) => {
            let mut result = Ok(());
            for doc in &docs {
                // Preserve the first error while still accepting independent documents.
                result = result.and(upsert(doc));
            }
            result
        }
        SourceMutation::Delete { doc_id } => apply_delete(shared, writer, &doc_id).map(|()| {
            pending.delete(doc_id);
            dirty = true;
        }),
        SourceMutation::DeleteSourceInstance { instance_id } => {
            apply_delete_source_instance(shared, writer, &instance_id, pending).map(|()| {
                tracing::info!(
                    "IndexService: purged all docs for source instance {}",
                    instance_id
                );
                dirty = true;
            })
        }
    };
    if let Some(receipt) = receipt {
        let _ = receipt.send(result);
    } else if let Err(error) = result {
        tracing::warn!(%error, "IndexService: mutation failed");
    }
    dirty
}

fn apply_delete(
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    id: &str,
) -> Result<()> {
    shared.delete_by_id(id, writer)?;
    Ok(())
}

fn apply_deletes(
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    batch: &mut PendingBatch,
    ids: Vec<String>,
) -> bool {
    let mut changed = false;
    for id in ids {
        match apply_delete(shared, writer, &id) {
            Ok(()) => {
                batch.delete(id);
                changed = true;
            }
            Err(error) => tracing::warn!(%error, "IndexService: delete failed"),
        }
    }
    changed
}

fn id_in_subtree(id: &str, prefix: &str) -> bool {
    if id == prefix {
        return true;
    }
    if let Some(rest) = id.strip_prefix(prefix) {
        return rest.starts_with('/');
    }
    false
}

/// True when `id` falls under any subtree prefix deleted earlier in
/// the current uncommitted batch (see `subtree_tombstones` in
/// `writer_loop`).
fn id_tombstoned(id: &str, tombstones: &HashSet<String>) -> bool {
    !tombstones.is_empty()
        && (tombstones.contains(id)
            || id
                .match_indices('/')
                .any(|(end, _)| tombstones.contains(&id[..end])))
}

// A late extraction can arrive after a subtree was removed. A file
// recreated before commit is valid only if its current snapshot still matches.
fn discard_removed_document(doc: &Document, prefixes: &HashSet<String>) -> bool {
    if !id_tombstoned(&doc.id.0, prefixes) {
        return false;
    }
    let Some(path) = doc.id.0.strip_prefix("fs:") else {
        return true;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return true;
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    mtime.is_none_or(|t| t.as_secs() as i64 != doc.mtime) || meta.len() != doc.size
}

fn collect_subtree_ids(
    shared: &LixunIndex,
    pending_batch: &PendingBatch,
    prefix: &str,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match shared.subtree_doc_ids(prefix) {
        Ok(committed) => out.extend(committed),
        Err(e) => {
            tracing::warn!(
                "IndexService: delete_subtree({}) subtree_doc_ids failed: {}",
                prefix,
                e
            );
        }
    }
    for u in pending_batch.upserts.values() {
        if id_in_subtree(&u.doc_id, prefix) {
            out.push(u.doc_id.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// OCR lost-update guard. The body injection is a read-modify-write:
/// fetch the committed doc, set `.body`, write the whole doc back.
/// Without a guard, a full upsert for the same doc that landed after
/// the OCR job was enqueued would be clobbered with the stale
/// metadata snapshot. `expected_mtime` (the file mtime recorded in
/// the OCR queue row at enqueue time) closes the race in both
/// directions the writer can observe:
///
/// - committed: the fetched doc's mtime is newer than the snapshot,
///   meaning a reindex of changed content already landed — the OCR
///   text belongs to dead bytes;
/// - staged: a newer upsert for the same id sits in the uncommitted
///   `pending_batch`, invisible to `get_doc_by_id` (which reads the
///   last-committed generation), so writing back the committed copy
///   would silently undo it.
///
/// Both cases skip with a warn and return `Ok(None)`; the watcher's
/// next pass re-enqueues OCR with fresh metadata if still needed.
/// Equal mtimes proceed: OCR only adds a body to an otherwise
/// unchanged doc.
fn apply_upsert_body(
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    pending_batch: &PendingBatch,
    doc_id: &str,
    body: String,
    expected_mtime: Option<i64>,
) -> Result<Option<Document>> {
    let Some(mut doc) = shared.get_doc_by_id(doc_id)? else {
        tracing::debug!("IndexService: upsert_body skipped, doc gone: {}", doc_id);
        return Ok(None);
    };
    if pending_batch.deletes.contains(doc_id) {
        return Ok(None);
    }
    if let Some(expected) = expected_mtime {
        if doc.mtime != expected {
            tracing::warn!(
                "IndexService: upsert_body {} skipped, committed doc mtime {} differs from OCR snapshot {}",
                doc_id,
                doc.mtime,
                expected
            );
            return Ok(None);
        }
        if let Some(staged) = pending_batch
            .upserts
            .get(doc_id)
            .filter(|u| u.mtime != expected)
            .map(|u| u.mtime)
        {
            tracing::warn!(
                "IndexService: upsert_body {} skipped, staged upsert mtime {} differs from OCR snapshot {}",
                doc_id,
                staged,
                expected
            );
            return Ok(None);
        }
    }
    doc.body = Some(body);
    shared.upsert(&doc, writer)?;
    Ok(Some(doc))
}

fn instance_ids(
    shared: &LixunIndex,
    instance_id: &str,
    batch: &PendingBatch,
    include_committed: bool,
) -> Result<HashSet<String>> {
    let mut ids = if include_committed {
        shared.source_doc_ids(instance_id)?
    } else {
        HashSet::new()
    };
    // An upsert can have moved an existing document to a different instance.
    for (id, doc) in &batch.upserts {
        if doc.source_instance == instance_id {
            ids.insert(id.clone());
        } else {
            ids.remove(id);
        }
    }
    Ok(ids)
}

fn apply_delete_source_instance(
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    instance_id: &str,
    batch: &mut PendingBatch,
) -> Result<()> {
    let removed = instance_ids(shared, instance_id, batch, batch.needs_delete_ids)?;
    shared.delete_by_source_instance(instance_id, writer)?;
    for id in removed {
        batch.delete(id);
    }
    Ok(())
}

// A failed commit cannot be acknowledged by a later unrelated commit.
// Retain the batch for retry, but let its callers finish with an error.
fn fail_commit_waiters(waiters: &mut Vec<oneshot::Sender<Result<u64>>>, error: &anyhow::Error) {
    for reply in waiters.drain(..) {
        let _ = reply.send(Err(anyhow::anyhow!("index commit failed: {error:#}")));
    }
}

fn do_commit(
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    generation: &mut u64,
    pending_barriers: &mut Vec<oneshot::Sender<Result<u64>>>,
    subtree_tombstones: &mut HashSet<String>,
    dirty: &mut bool,
    last_commit: &mut Instant,
) -> Result<()> {
    let start = Instant::now();
    if let Err(error) = shared
        .commit(writer)
        .and_then(|()| shared.reload().map_err(Into::into))
    {
        fail_commit_waiters(pending_barriers, &error);
        return Err(error);
    }
    tracing::debug!(target: "tantivy_reload", "reload triggered");
    *generation += 1;
    *dirty = false;
    *last_commit = Instant::now();
    // The batch is durable and visible; subtree tombstones only
    // guard the window between a DeleteSubtree and the commit that
    // makes it visible to `collect_subtree_ids`.
    subtree_tombstones.clear();
    let elapsed_ms = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
    COMMITS.fetch_add(1, Ordering::Relaxed);
    LAST_COMMIT_LATENCY_MS.store(elapsed_ms, Ordering::Relaxed);
    GENERATION.store(*generation, Ordering::Relaxed);
    tracing::debug!(
        "IndexService: committed generation {} in {:?}",
        *generation,
        start.elapsed()
    );
    // Ordering is load-bearing: barrier acks must fire only after
    // `shared.reload()` above has succeeded. `barrier()` callers
    // (e.g. search-after-write paths) treat the ack as "my mutations
    // are visible to the next searcher"; acking between commit and
    // reload would let them read a pre-reload generation.
    for reply in pending_barriers.drain(..) {
        let _ = reply.send(Ok(*generation));
    }
    Ok(())
}

fn upserted_doc_from(doc: &Document) -> UpsertedDoc {
    UpsertedDoc {
        doc_id: doc.id.0.clone(),
        source_instance: doc.source_instance.clone(),
        mtime: doc.mtime,
        mime: doc.mime.clone(),
        body: doc.body.clone(),
    }
}

/// A generation represents the final state of each document. Keep upserts
/// and deletions disjoint even across a source-wide purge and reimport.
#[derive(Default)]
struct PendingBatch {
    upserts: HashMap<String, UpsertedDoc>,
    deletes: HashSet<String>,
    needs_delete_ids: bool,
}

impl PendingBatch {
    fn upsert(&mut self, doc: &Document) {
        self.deletes.remove(&doc.id.0);
        self.upserts
            .insert(doc.id.0.clone(), upserted_doc_from(doc));
    }

    fn delete(&mut self, id: String) {
        self.upserts.remove(&id);
        self.deletes.insert(id);
    }

    async fn flush(&mut self, generation: u64, tx: &mpsc::Sender<MutationBatch>) -> Result<()> {
        if self.upserts.is_empty() && self.deletes.is_empty() {
            return Ok(());
        }
        let batch = MutationBatch {
            generation,
            upserts: std::mem::take(&mut self.upserts).into_values().collect(),
            deletes: std::mem::take(&mut self.deletes).into_iter().collect(),
        };
        tx.send(batch)
            .await
            .map_err(|_| anyhow::anyhow!("post-commit delivery stopped"))
    }
}

pub fn fs_doc_id(path: &std::path::Path) -> String {
    lixun_core::paths::canonical_fs_doc_id(path)
}

pub fn index_file(
    path: &std::path::Path,
    max_file_size_mb: u64,
    caps: &lixun_extract::ExtractorCapabilities,
    enqueue: Option<&dyn lixun_sources::OcrEnqueue>,
    _body_checker: Option<&dyn lixun_sources::HasBody>,
    min_image_side_px: u32,
) -> Result<Document> {
    use lixun_core::{Action, Category, DocId};

    let path_str = path.to_string_lossy().to_string();
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let metadata = std::fs::metadata(path)?;
    let is_dir = metadata.is_dir();
    let mtime = metadata
        .modified()
        .map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let size = metadata.len();

    let max_size = max_file_size_mb * 1024 * 1024;
    let (body, extract_fail) = if is_dir {
        (None, false)
    } else if size <= max_size {
        match lixun_sources::fs::FsSource::extract_content(
            path,
            caps,
            enqueue,
            None, // No manifest proof of the subsecond version on this path.
            min_image_side_px,
        ) {
            Ok(Some(text)) => (Some(text), false),
            // FsSource already handles versioned OCR reuse. Empty text
            // from a normal document must replace its previous contents.
            Ok(None) => (None, false),
            Err(_) => (None, true),
        }
    } else {
        (None, false)
    };
    let (icon_name, kind_label, mime) = if is_dir {
        ("folder".to_string(), "Folder".to_string(), None)
    } else {
        let (icon, kind, mime) = lixun_sources::fs::FsSource::metadata_for_path(path);
        (icon, kind, Some(mime))
    };

    Ok(Document {
        relations: if is_dir {
            Default::default()
        } else {
            lixun_sources::fs::file_relations(path, size, max_size)
        },
        id: DocId(fs_doc_id(path)),
        category: Category::File,
        title: filename,
        subtitle: path_str.clone(),
        icon_name: Some(icon_name),
        kind_label: Some(kind_label),
        body,
        path: path_str,
        mtime,
        size,
        action: Action::OpenFile {
            path: path.to_path_buf(),
        },
        extract_fail,
        sender: None,
        recipients: None,
        mime,
        source_instance: "builtin:fs".into(),
        secondary_action: Some(Action::ShowInFileManager {
            path: path.to_path_buf(),
        }),
        extra: Vec::new(),
    })
}

/// Process pending changes identically during normal operation and shutdown.
/// Only the live loop may force a commit or acknowledge a clean barrier early.
fn stage_mutation(
    mutation: Mutation,
    shared: &LixunIndex,
    writer: &mut TantivyIndexWriter<TantivyDoc>,
    pending_batch: &mut PendingBatch,
    pending_barriers: &mut Vec<oneshot::Sender<Result<u64>>>,
    subtree_tombstones: &mut HashSet<String>,
) -> bool {
    let (change, receipt) = match mutation {
        Mutation::ApplySource { mutation, receipt } => (mutation, Some(receipt)),
        Mutation::Upsert(doc) => (SourceMutation::Upsert(doc), None),
        Mutation::UpsertMany(docs) => (SourceMutation::UpsertMany(docs), None),
        Mutation::Delete(doc_id) => (SourceMutation::Delete { doc_id }, None),
        Mutation::DeleteSourceInstance { instance_id } => {
            (SourceMutation::DeleteSourceInstance { instance_id }, None)
        }
        Mutation::DeleteMany(ids) => {
            return apply_deletes(shared, writer, pending_batch, ids);
        }
        Mutation::ReconcileSource {
            instance_id,
            retained,
            receipt,
        } => {
            let mut changed = false;
            let result = instance_ids(shared, &instance_id, pending_batch, true).and_then(|ids| {
                for id in ids.into_iter().filter(|id| !retained.contains(id)) {
                    apply_delete(shared, writer, &id)?;
                    pending_batch.delete(id);
                    changed = true;
                }
                Ok(())
            });
            let _ = receipt.send(result);
            return changed;
        }
        Mutation::ReconcileFiles(mut ids, policy) => {
            ids.retain(|id| {
                id.strip_prefix("fs:")
                    .is_some_and(|p| policy.should_remove(std::path::Path::new(p)))
            });
            return apply_deletes(shared, writer, pending_batch, ids);
        }
        Mutation::DeleteSubtree(prefix) => {
            let matched = collect_subtree_ids(shared, pending_batch, &prefix);
            subtree_tombstones.insert(prefix);
            return apply_deletes(shared, writer, pending_batch, matched);
        }
        Mutation::UpsertBody {
            doc_id,
            body,
            expected_mtime,
            receipt,
        } => {
            if id_tombstoned(&doc_id, subtree_tombstones) {
                tracing::debug!("IndexService: upsert_body dropped, subtree deleted in this batch");
                return false;
            }
            return match apply_upsert_body(
                shared,
                writer,
                pending_batch,
                &doc_id,
                body,
                expected_mtime,
            ) {
                Ok(Some(updated)) => {
                    pending_batch.upsert(&updated);
                    pending_barriers.extend(receipt);
                    true
                }
                Ok(None) => false,
                Err(error) => {
                    tracing::warn!(%error, "IndexService: upsert_body failed");
                    false
                }
            };
        }
        Mutation::Barrier(reply) | Mutation::CommitNow(reply) => {
            pending_barriers.push(reply);
            return false;
        }
        Mutation::Applied(reply) => {
            let _ = reply.send(());
            return false;
        }
        Mutation::Shutdown => return false,
    };
    stage_change(
        change,
        receipt,
        shared,
        writer,
        pending_batch,
        subtree_tombstones,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static HOME_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn with_isolated_cache<F, R>(f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let lock = HOME_LOCK.get_or_init(|| Mutex::new(()));
        let _g = lock.lock().unwrap();
        let td = tempfile::TempDir::new().unwrap();
        let old_xdg = std::env::var_os("XDG_CACHE_HOME");
        let old_home = std::env::var_os("HOME");
        // SAFETY: env is process-global; HOME_LOCK serializes every test
        // in this module that touches the cache and no other code in the
        // crate reads these vars during the test window.
        unsafe {
            std::env::set_var("XDG_CACHE_HOME", td.path());
            std::env::set_var("HOME", td.path());
        }
        let out = f();
        unsafe {
            match old_xdg {
                Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
                None => std::env::remove_var("XDG_CACHE_HOME"),
            }
            match old_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        drop(td);
        out
    }

    #[derive(Default)]
    struct MockBodyChecker {
        bodies: Mutex<HashMap<String, String>>,
    }

    impl MockBodyChecker {
        fn with_body(doc_id: &str, body: &str) -> Self {
            let mut bodies = HashMap::new();
            bodies.insert(doc_id.to_string(), body.to_string());
            Self {
                bodies: Mutex::new(bodies),
            }
        }
    }

    impl lixun_sources::HasBody for MockBodyChecker {
        fn has_body(&self, doc_id: &str) -> Result<bool> {
            Ok(self.bodies.lock().unwrap().contains_key(doc_id))
        }

        fn get_body(&self, doc_id: &str) -> Result<Option<String>> {
            Ok(self.bodies.lock().unwrap().get(doc_id).cloned())
        }
    }

    #[test]
    fn index_file_clears_existing_body_when_text_is_empty() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let txt = tmp.path().join("empty.txt");
            std::fs::write(&txt, b"").unwrap();

            let caps = lixun_extract::ExtractorCapabilities::all_available_no_timeout();
            let doc_id = fs_doc_id(&txt);
            let body_checker = MockBodyChecker::with_body(&doc_id, "recovered by ocr");

            let doc = index_file(&txt, 100, &caps, None, Some(&body_checker), 0).unwrap();
            assert!(doc.body.is_none(), "truncation must clear indexed text");
            assert!(!doc.extract_fail);
        });
    }

    #[test]
    fn index_file_writes_none_when_extract_none_and_no_prior_body() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let txt = tmp.path().join("empty.txt");
            std::fs::write(&txt, b"").unwrap();

            let caps = lixun_extract::ExtractorCapabilities::all_available_no_timeout();
            let body_checker = MockBodyChecker::default();

            let doc = index_file(&txt, 100, &caps, None, Some(&body_checker), 0).unwrap();
            assert!(
                doc.body.is_none(),
                "extract=Ok(None) with no indexed body must leave body None",
            );
            assert!(!doc.extract_fail);
        });
    }

    #[test]
    fn index_file_populates_mime_for_files() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let txt = tmp.path().join("note.txt");
            std::fs::write(&txt, b"hello").unwrap();

            let caps = lixun_extract::ExtractorCapabilities::all_available_no_timeout();
            let doc = index_file(&txt, 100, &caps, None, None, 0).unwrap();
            // Preview plugins fall back to `Hit.mime` when the
            // extension is inconclusive; the live-index path must
            // populate it (kind_label carries the human label).
            assert_eq!(doc.mime.as_deref(), Some("text/plain"));

            let dir_doc = index_file(tmp.path(), 100, &caps, None, None, 0).unwrap();
            assert!(dir_doc.mime.is_none(), "directories carry no mime");
        });
    }

    fn make_fs_doc(id: &str) -> Document {
        use lixun_core::{Action, Category, DocId};
        Document {
            relations: Default::default(),
            id: DocId(id.to_string()),
            category: Category::File,
            title: id.rsplit('/').next().unwrap_or(id).to_string(),
            subtitle: id.to_string(),
            icon_name: None,
            kind_label: None,
            body: None,
            path: id.to_string(),
            mtime: 0,
            size: 0,
            action: Action::OpenFile {
                path: std::path::PathBuf::from(id),
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            mime: None,
            source_instance: "builtin:fs".into(),
            secondary_action: None,
            extra: Vec::new(),
        }
    }

    #[tokio::test]
    async fn delivery_follows_commit_order_and_only_sends_final_state() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<MutationBatch>>);
        impl MutationBroadcaster for Recorder {
            fn broadcast(&self, batch: &MutationBatch) {
                if batch.generation == 1 {
                    std::thread::sleep(Duration::from_millis(100));
                }
                self.0.lock().unwrap().push(batch.clone());
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let idx =
            LixunIndex::create_or_open(tmp.path(), lixun_core::RankingConfig::default()).unwrap();
        let seen = Arc::new(Recorder::default());
        let (tx, _, join) =
            spawn_writer_service_with_broadcaster(idx, seen.clone(), DEFAULT_WRITER_HEAP_BYTES, 1)
                .unwrap();
        let doc = make_fs_doc("fs:/test");
        let removed = make_fs_doc("fs:/old");
        tx.send(Mutation::UpsertMany(vec![doc.clone(), removed]))
            .await
            .unwrap();
        tx.commit_now().await.unwrap();
        tx.send(Mutation::DeleteSourceInstance {
            instance_id: doc.source_instance.clone(),
        })
        .await
        .unwrap();
        tx.send(Mutation::Upsert(Box::new(doc.clone())))
            .await
            .unwrap();
        tx.commit_now().await.unwrap();
        tx.send(Mutation::Upsert(Box::new(doc))).await.unwrap();
        tx.send(Mutation::Delete("fs:/test".into())).await.unwrap();
        tx.send(Mutation::Shutdown).await.unwrap();
        join.await.unwrap().unwrap();
        let batches = seen.0.lock().unwrap();
        assert_eq!(
            batches.iter().map(|b| b.generation).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(batches[1].upserts.len(), 1);
        assert_eq!(batches[1].upserts[0].doc_id, "fs:/test");
        assert_eq!(batches[1].deletes, ["fs:/old"]);
        assert!(batches[2].upserts.is_empty());
        assert_eq!(batches[2].deletes, ["fs:/test"]);
    }

    fn fresh_writer_service() -> (
        tempfile::TempDir,
        IndexMutationTx,
        SearchHandle,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let idx = LixunIndex::create_or_open(
            tmp.path().to_str().unwrap(),
            lixun_core::RankingConfig::default(),
        )
        .unwrap();
        let (tx, search, handle) = spawn_writer_service(idx).unwrap();
        (tmp, tx, search, handle)
    }

    #[tokio::test]
    async fn source_error_reaches_its_caller_and_preserves_previous_document() {
        let (_tmp, tx, search, _handle) = fresh_writer_service();
        let mut original = make_fs_doc("fs:/existing");
        original.body = Some("original".into());
        tx.apply_source(SourceMutation::Upsert(Box::new(original.clone())))
            .await
            .unwrap();
        tx.commit_now().await.unwrap();

        let mut invalid = original;
        invalid.body = Some("replacement".into());
        invalid.extra.push(lixun_core::ExtraFieldValue {
            field: "unknown_field",
            value: lixun_core::PluginValue::Bool(true),
        });
        let sink = crate::writer_sink::WriterSink::new(tx.clone());
        let result = tokio::task::spawn_blocking(move || {
            use lixun_sources::source::MutationSink;
            sink.emit(SourceMutation::UpsertMany(vec![
                make_fs_doc("fs:/valid"),
                invalid,
            ]))
        })
        .await
        .unwrap();
        assert!(result.unwrap_err().to_string().contains("unknown_field"));
        tx.apply_source(SourceMutation::Delete {
            doc_id: "fs:/unrelated".into(),
        })
        .await
        .unwrap();
        tx.commit_now().await.unwrap();
        assert_eq!(
            search.get_body("fs:/existing").await.unwrap().as_deref(),
            Some("original")
        );
        assert!(search.all_doc_ids().await.unwrap().contains("fs:/valid"));
    }

    #[tokio::test]
    async fn shutdown_acknowledges_and_commits_queued_source_changes() {
        let (_tmp, tx, search, writer) = fresh_writer_service();
        let (receipt, applied) = oneshot::channel();
        // Queue both messages before yielding to the single-threaded writer.
        assert!(tx.tx.try_send(Mutation::Shutdown).is_ok());
        assert!(
            tx.tx
                .try_send(Mutation::ApplySource {
                    mutation: SourceMutation::Upsert(Box::new(make_fs_doc("fs:/queued"))),
                    receipt,
                })
                .is_ok()
        );
        applied.await.unwrap().unwrap();
        writer.await.unwrap().unwrap();
        assert!(search.all_doc_ids().await.unwrap().contains("fs:/queued"));
    }

    #[tokio::test]
    async fn failed_commit_releases_every_waiter_with_the_error() {
        let (a, ra) = oneshot::channel();
        let (b, rb) = oneshot::channel();
        let mut waiters = vec![a, b];
        fail_commit_waiters(&mut waiters, &anyhow::anyhow!("test failure"));
        assert!(waiters.is_empty());
        for reply in [ra, rb] {
            assert!(
                reply
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("test failure")
            );
        }
    }

    #[tokio::test]
    async fn recreated_file_survives_a_delete_in_the_same_batch() {
        let (tmp, tx, search, _handle) = fresh_writer_service();
        let file = tmp.path().join("new.txt");
        std::fs::write(&file, b"current").unwrap();
        let id = fs_doc_id(&file);
        let mut doc = make_fs_doc(&id);
        let meta = file.metadata().unwrap();
        doc.size = meta.len();
        doc.mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        tx.send(Mutation::DeleteSubtree(id.clone())).await.unwrap();
        tx.send(Mutation::Upsert(Box::new(doc))).await.unwrap();
        tx.commit_now().await.unwrap();
        assert!(search.all_doc_ids().await.unwrap().contains(&id));
    }

    #[tokio::test]
    async fn writer_subtree_delete_purges_matching_ids() {
        let (_tmp, tx, search, _handle) = fresh_writer_service();
        let docs = vec![
            make_fs_doc("fs:/d"),
            make_fs_doc("fs:/d/a.txt"),
            make_fs_doc("fs:/d.txt"),
            make_fs_doc("fs:/d/sub/b.txt"),
            make_fs_doc("fs:/other.txt"),
        ];
        tx.send(Mutation::UpsertMany(docs)).await.unwrap();
        let _ = tx.commit_now().await.unwrap();
        let before = search.all_doc_ids().await.unwrap();
        assert!(before.contains("fs:/d"));
        assert!(before.contains("fs:/d/a.txt"));
        assert!(before.contains("fs:/d/sub/b.txt"));
        assert!(before.contains("fs:/other.txt"));

        tx.send(Mutation::DeleteSubtree("fs:/d".into()))
            .await
            .unwrap();
        let _ = tx.commit_now().await.unwrap();

        let after = search.all_doc_ids().await.unwrap();
        assert!(after.contains("fs:/d.txt"), "similar sibling must survive");
        assert!(!after.contains("fs:/d"), "prefix doc must be purged");
        assert!(
            !after.contains("fs:/d/a.txt"),
            "direct child must be purged"
        );
        assert!(
            !after.contains("fs:/d/sub/b.txt"),
            "deep descendant must be purged"
        );
        assert!(
            after.contains("fs:/other.txt"),
            "unrelated sibling must survive",
        );
    }

    #[tokio::test]
    async fn writer_subtree_delete_catches_uncommitted_same_subtree_upsert() {
        let (_tmp, tx, search, _handle) = fresh_writer_service();
        tx.send(Mutation::UpsertMany(vec![make_fs_doc("fs:/keep.txt")]))
            .await
            .unwrap();
        let _ = tx.commit_now().await.unwrap();

        tx.send(Mutation::Upsert(Box::new(make_fs_doc("fs:/d/new.txt"))))
            .await
            .unwrap();
        tx.send(Mutation::DeleteSubtree("fs:/d".into()))
            .await
            .unwrap();
        let _ = tx.commit_now().await.unwrap();

        let after = search.all_doc_ids().await.unwrap();
        assert!(
            !after.contains("fs:/d/new.txt"),
            "uncommitted upsert in same batch must be caught by DeleteSubtree",
        );
        assert!(after.contains("fs:/keep.txt"), "unrelated doc must remain");
    }

    #[tokio::test]
    async fn writer_subtree_delete_tombstones_later_upserts_in_same_batch() {
        let (_tmp, tx, search, _handle) = fresh_writer_service();
        tx.send(Mutation::UpsertMany(vec![
            make_fs_doc("fs:/d/old.txt"),
            make_fs_doc("fs:/keep.txt"),
        ]))
        .await
        .unwrap();
        let _ = tx.commit_now().await.unwrap();

        // Upsert queued AFTER the subtree delete but applied within
        // the same uncommitted batch: the tombstone must drop it,
        // otherwise it re-creates an orphan under the deleted prefix.
        tx.send(Mutation::DeleteSubtree("fs:/d".into()))
            .await
            .unwrap();
        tx.send(Mutation::Upsert(Box::new(make_fs_doc("fs:/d/orphan.txt"))))
            .await
            .unwrap();
        tx.send(Mutation::UpsertMany(vec![make_fs_doc(
            "fs:/d/sub/orphan2.txt",
        )]))
        .await
        .unwrap();
        let _ = tx.commit_now().await.unwrap();

        let after = search.all_doc_ids().await.unwrap();
        assert!(
            !after.contains("fs:/d/old.txt"),
            "committed doc under prefix must be purged"
        );
        assert!(
            !after.contains("fs:/d/orphan.txt"),
            "upsert processed after DeleteSubtree in the same batch must be dropped",
        );
        assert!(
            !after.contains("fs:/d/sub/orphan2.txt"),
            "upsert_many processed after DeleteSubtree in the same batch must be dropped",
        );
        assert!(after.contains("fs:/keep.txt"), "unrelated doc must remain");

        // Tombstones are cleared once the batch commits: a genuine
        // re-creation of the subtree in a later batch must index.
        tx.send(Mutation::Upsert(Box::new(make_fs_doc("fs:/d/reborn.txt"))))
            .await
            .unwrap();
        let _ = tx.commit_now().await.unwrap();
        let later = search.all_doc_ids().await.unwrap();
        assert!(
            later.contains("fs:/d/reborn.txt"),
            "tombstone must not outlive the commit that made the delete durable",
        );
    }

    #[tokio::test]
    async fn writer_upsert_body_skips_when_committed_doc_newer_than_snapshot() {
        let (_tmp, tx, search, _handle) = fresh_writer_service();
        let mut doc = make_fs_doc("fs:/scan.png");
        doc.mtime = 100;
        tx.send(Mutation::Upsert(Box::new(doc))).await.unwrap();
        let _ = tx.commit_now().await.unwrap();

        // Snapshot older than the indexed doc: the OCR text belongs
        // to bytes that were since reindexed — must be dropped.
        tx.send(Mutation::UpsertBody {
            doc_id: "fs:/scan.png".into(),
            body: "stale ocr".into(),
            expected_mtime: Some(50),
            receipt: None,
        })
        .await
        .unwrap();
        let _ = tx.commit_now().await.unwrap();
        assert_eq!(
            search.get_body("fs:/scan.png").await.unwrap(),
            None,
            "write-back with an older snapshot must be skipped",
        );

        // Snapshot matching the indexed doc: body lands.
        tx.send(Mutation::UpsertBody {
            doc_id: "fs:/scan.png".into(),
            body: "fresh ocr".into(),
            expected_mtime: Some(100),
            receipt: None,
        })
        .await
        .unwrap();
        let _ = tx.commit_now().await.unwrap();
        assert_eq!(
            search.get_body("fs:/scan.png").await.unwrap().as_deref(),
            Some("fresh ocr"),
        );
    }

    #[tokio::test]
    async fn writer_upsert_body_skips_when_newer_upsert_staged_in_same_batch() {
        let (_tmp, tx, search, _handle) = fresh_writer_service();
        let mut doc = make_fs_doc("fs:/scan.png");
        doc.mtime = 100;
        tx.send(Mutation::Upsert(Box::new(doc))).await.unwrap();
        let _ = tx.commit_now().await.unwrap();

        // A newer full upsert is staged (uncommitted) when the OCR
        // write-back arrives. The committed reader still shows
        // mtime=100, so only the staged-batch check can catch this;
        // without it the read-modify-write clobbers the new doc.
        let mut newer = make_fs_doc("fs:/scan.png");
        newer.mtime = 200;
        newer.body = Some("fresh extract".into());
        tx.send(Mutation::Upsert(Box::new(newer))).await.unwrap();
        tx.send(Mutation::UpsertBody {
            doc_id: "fs:/scan.png".into(),
            body: "ocr of old bytes".into(),
            expected_mtime: Some(100),
            receipt: None,
        })
        .await
        .unwrap();
        let _ = tx.commit_now().await.unwrap();

        assert_eq!(
            search.get_body("fs:/scan.png").await.unwrap().as_deref(),
            Some("fresh extract"),
            "staged newer upsert must win over the stale OCR write-back",
        );
    }

    #[test]
    fn index_file_overwrites_body_when_extract_returns_some() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let txt = tmp.path().join("fresh.txt");
            std::fs::write(&txt, b"fresh content").unwrap();

            let caps = lixun_extract::ExtractorCapabilities::all_available_no_timeout();
            let doc_id = fs_doc_id(&txt);
            let body_checker = MockBodyChecker::with_body(&doc_id, "stale body");

            let doc = index_file(&txt, 100, &caps, None, Some(&body_checker), 0).unwrap();
            assert_eq!(
                doc.body.as_deref(),
                Some("fresh content"),
                "extract=Ok(Some) must overwrite, never preserve stale body",
            );
            assert!(!doc.extract_fail);
        });
    }
}
