use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use lixun_mutation::UpsertedDoc;
use tokio::sync::mpsc;

use crate::config::SemanticConfig;
#[cfg(not(feature = "idle-eviction"))]
use crate::embedder::{ImageEmbedder, TextEmbedder};
use crate::journal::BackfillJournal;
use crate::store::VectorStore;
#[cfg(feature = "idle-eviction")]
use crate::supervisor::EmbedderSupervisor;

pub const CHANNEL_TEXT: &str = "text";
pub const CHANNEL_IMAGE: &str = "image";

const QUEUE_CAPACITY: usize = 4096;

/// Embed sub-batch sizes: the embedder mutex is released between
/// chunks so a query-time embed waits at most one chunk, not a whole
/// flush window's batch.
const EMBED_SUB_BATCH_TEXT: usize = 16;
const EMBED_SUB_BATCH_IMAGE: usize = 8;

#[derive(Debug)]
pub enum EmbedJob {
    Upsert(UpsertedDoc),
    Delete(String),
    Shutdown,
}

pub struct WorkerHandle {
    tx: mpsc::Sender<EmbedJob>,
    join: std::thread::JoinHandle<()>,
}

impl WorkerHandle {
    pub fn sender(&self) -> mpsc::Sender<EmbedJob> {
        self.tx.clone()
    }

    /// Drain previously accepted jobs without waiting for idle producers
    /// such as a backfill blocked on an IPC callback during shutdown.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.tx.send(EmbedJob::Shutdown).await;
        drop(self.tx);
        tokio::task::spawn_blocking(move || self.join.join())
            .await?
            .map_err(|_| anyhow::anyhow!("semantic embedding thread panicked"))
    }
}

pub struct WorkerModels {
    #[cfg(not(feature = "idle-eviction"))]
    pub text_embedder: Arc<Mutex<TextEmbedder>>,
    #[cfg(not(feature = "idle-eviction"))]
    pub image_embedder: Arc<Mutex<ImageEmbedder>>,
    #[cfg(feature = "idle-eviction")]
    pub supervisor: Arc<EmbedderSupervisor>,
}

/// Spawns the synchronous embedder thread.
///
/// Embedders are loaded by the caller and shared via `Arc<Mutex<…>>`
/// so the query-side ANN path (`LanceDbAnnHandle::search_text`) can
/// reach the same `TextEmbedding` session without instantiating a
/// second one. fastembed sessions own ONNX `Session`s that must
/// only be invoked serially per session, which the `Mutex`
/// guarantees. The worker thread is `std::thread`, not a tokio
/// task, because the ONNX session pins itself to a CPU thread that
/// must not migrate across tokio's worker pool.
pub fn spawn_worker(
    cfg: SemanticConfig,
    batch_size: usize,
    store: Arc<VectorStore>,
    journal: Arc<Mutex<BackfillJournal>>,
    runtime: tokio::runtime::Handle,
    models: WorkerModels,
) -> Result<WorkerHandle> {
    let (tx, rx) = mpsc::channel::<EmbedJob>(QUEUE_CAPACITY);

    let worker = WorkerThread {
        cfg,
        batch_size: batch_size.max(1),
        store,
        journal,
        runtime: runtime.clone(),
        #[cfg(not(feature = "idle-eviction"))]
        text: models.text_embedder,
        #[cfg(not(feature = "idle-eviction"))]
        image: models.image_embedder,
        #[cfg(feature = "idle-eviction")]
        supervisor: models.supervisor,
        rx,
        flush_count: 0,
    };

    let join = std::thread::Builder::new()
        .name("lixun-semantic-embed".into())
        .spawn(move || worker.run())
        .context("spawning semantic embed thread")?;

    Ok(WorkerHandle { tx, join })
}

struct WorkerThread {
    cfg: SemanticConfig,
    batch_size: usize,
    store: Arc<VectorStore>,
    journal: Arc<Mutex<BackfillJournal>>,
    runtime: tokio::runtime::Handle,
    #[cfg(not(feature = "idle-eviction"))]
    text: Arc<Mutex<TextEmbedder>>,
    #[cfg(not(feature = "idle-eviction"))]
    image: Arc<Mutex<ImageEmbedder>>,
    #[cfg(feature = "idle-eviction")]
    supervisor: Arc<EmbedderSupervisor>,
    rx: mpsc::Receiver<EmbedJob>,
    flush_count: u64,
}

enum Channel {
    Text,
    Image,
    Skip,
}

/// Collect updates by primary key before any journal check. A later
/// deletion, recreation or return to an already indexed value supersedes
/// every earlier mutation of that document in this window.
#[derive(Default)]
struct EmbedBatch {
    text: Vec<VersionedDoc>,
    images: Vec<VersionedDoc>,
    deletes: Vec<String>,
}

struct VersionedDoc {
    doc: UpsertedDoc,
    fingerprint: blake3::Hash,
}

fn fingerprint(doc: &UpsertedDoc, channel: &str) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(doc.source_instance.as_bytes());
    hash.update(&[0]);
    if channel == CHANNEL_IMAGE {
        if let Some(meta) = doc
            .doc_id
            .strip_prefix("fs:")
            .and_then(|p| std::fs::metadata(p).ok())
        {
            hash.update(&meta.len().to_le_bytes());
            if let Some(modified) = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            {
                hash.update(&modified.as_nanos().to_le_bytes());
            }
        }
    } else if let Some(body) = &doc.body {
        hash.update(body.as_bytes());
    }
    hash.finalize()
}

impl EmbedBatch {
    fn prepare(jobs: HashMap<String, Option<UpsertedDoc>>, journal: &BackfillJournal) -> Self {
        let mut out = Self::default();
        for (id, doc) in jobs {
            match doc {
                Some(doc) => out.queue_document(doc, journal),
                None => out.deletes.push(id),
            }
        }
        out
    }

    fn queue_document(&mut self, doc: UpsertedDoc, journal: &BackfillJournal) {
        let previous = journal.version(&doc.doc_id).unwrap_or_else(|error| {
            tracing::warn!(%error, "semantic embed worker: journal read failed");
            None
        });
        let (channel, target) = match classify(&doc) {
            Channel::Text => (CHANNEL_TEXT, &mut self.text),
            Channel::Image => (CHANNEL_IMAGE, &mut self.images),
            Channel::Skip => {
                if previous.is_some() {
                    self.deletes.push(doc.doc_id);
                }
                return;
            }
        };
        let fingerprint = fingerprint(&doc, channel);
        if let Some(old) = previous {
            if old.channel != channel {
                self.deletes.push(doc.doc_id.clone());
            } else if old.mtime == doc.mtime
                && old.fingerprint.as_deref() == Some(fingerprint.as_bytes())
            {
                return;
            }
        }
        target.push(VersionedDoc { doc, fingerprint });
    }
}

async fn next_batch(
    rx: &mut mpsc::Receiver<EmbedJob>,
    limit: usize,
    period: Duration,
) -> HashMap<String, Option<UpsertedDoc>> {
    let mut jobs = HashMap::new();
    let mut next = rx.recv().await;
    let deadline = tokio::time::Instant::now() + period;
    while let Some(job) = next {
        match job {
            EmbedJob::Upsert(doc) => {
                jobs.insert(doc.doc_id.clone(), Some(doc));
            }
            EmbedJob::Delete(id) => {
                jobs.insert(id, None);
            }
            EmbedJob::Shutdown => {
                rx.close();
                break;
            }
        }
        if jobs.len() >= limit || tokio::time::Instant::now() >= deadline {
            break;
        }
        next = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap_or(None);
    }
    jobs
}

impl WorkerThread {
    fn run(mut self) {
        let period = Duration::from_millis(self.cfg.flush_ms);
        loop {
            let jobs = self
                .runtime
                .block_on(next_batch(&mut self.rx, self.batch_size, period));
            if jobs.is_empty() {
                return;
            }
            let batch = {
                let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
                EmbedBatch::prepare(jobs, &journal)
            };
            self.flush_deletes(batch.deletes);
            self.flush_text(batch.text);
            self.flush_images(batch.images);
            self.maybe_compact();
        }
    }

    fn maybe_compact(&mut self) {
        self.flush_count = self.flush_count.wrapping_add(1);
        if !self.flush_count.is_multiple_of(50) {
            return;
        }
        let store = self.store.clone();
        let res = self
            .runtime
            .block_on(async move { store.compact_if_stale(32).await });
        match res {
            Ok(true) => tracing::info!(
                "semantic embed worker: compaction ran (flush_count={})",
                self.flush_count
            ),
            Ok(false) => tracing::debug!(
                "semantic embed worker: compaction skipped, fragments below threshold"
            ),
            Err(e) => tracing::warn!("semantic embed worker: compaction failed: {e:#}"),
        }
        // Piggy-back ANN index maintenance on the same cadence: create
        // the vector index once a table is big enough for brute-force
        // KNN to hurt, and fold freshly written rows into an existing
        // index so queries keep using it.
        let store = self.store.clone();
        if let Err(e) = self
            .runtime
            .block_on(async move { store.ensure_vector_indices().await })
        {
            tracing::warn!("semantic embed worker: vector index maintenance failed: {e:#}");
        }
    }

    fn flush_deletes(&mut self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let store = self.store.clone();
        let ids_for_delete = ids.clone();
        let res = self
            .runtime
            .block_on(async move { store.delete(&ids_for_delete).await });
        if let Err(e) = res {
            tracing::warn!(
                count = ids.len(),
                "semantic embed worker: lancedb delete batch failed: {e:#}"
            );
            return;
        }
        /* A poisoned mutex only means another thread panicked while
        holding the lock; the journal/embedder state itself is a
        plain map or session, so recovering the inner guard is sound
        and keeps the batch from being silently dropped. */
        let mut j = self.journal.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("semantic embed worker: journal mutex poisoned; recovering inner guard");
            poisoned.into_inner()
        });
        for id in &ids {
            let _ = j.forget(id);
        }
    }

    fn flush_text(&mut self, versioned: Vec<VersionedDoc>) {
        if versioned.is_empty() {
            return;
        }
        let (batch, versions): (Vec<_>, Vec<_>) = versioned
            .into_iter()
            .map(|item| (item.doc, item.fingerprint))
            .unzip();

        let texts: Vec<String> = batch
            .iter()
            .map(|d| compose_text_input(&d.doc_id, d.body.as_deref()))
            .collect();

        #[cfg(feature = "idle-eviction")]
        let text_handle = match self.supervisor.text() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("semantic embed worker: supervisor text lazy-load failed: {e:#}");
                return;
            }
        };
        #[cfg(not(feature = "idle-eviction"))]
        let text_handle = self.text.clone();

        // Embed in sub-batches, taking the embedder mutex per chunk
        // instead of for the whole batch: query-time embeds (the
        // search path shares these sessions) then wait at most one
        // sub-batch instead of the full flush.
        let mut vectors = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(EMBED_SUB_BATCH_TEXT) {
            let chunk_vectors = {
                let mut t = text_handle.lock().unwrap_or_else(|poisoned| {
                    tracing::warn!(
                        "semantic embed worker: text embedder mutex poisoned; recovering inner guard"
                    );
                    poisoned.into_inner()
                });
                match t.embed(chunk.to_vec()) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(
                            "semantic embed worker: text embed batch of {} failed: {e:#}",
                            batch.len()
                        );
                        return;
                    }
                }
            };
            vectors.extend(chunk_vectors);
        }

        if vectors.len() != batch.len() {
            tracing::warn!(
                "semantic embed worker: text embed returned {} vectors for {} docs; dropping batch",
                vectors.len(),
                batch.len()
            );
            return;
        }

        let rows = vector_rows(&batch, vectors);
        let store = self.store.clone();
        let upsert_res = self
            .runtime
            .block_on(async move { store.upsert_text_batch(&rows).await });
        match upsert_res {
            Ok(()) => self.record_versions(&batch, versions, CHANNEL_TEXT),
            Err(e) => {
                tracing::warn!(
                    batch_len = batch.len(),
                    "semantic embed worker: lancedb upsert_text_batch failed: {e:#}"
                );
            }
        }
    }

    fn flush_images(&mut self, versioned: Vec<VersionedDoc>) {
        if versioned.is_empty() {
            return;
        }
        let (batch, versions): (Vec<_>, Vec<_>) = versioned
            .into_iter()
            .map(|item| (item.doc, item.fingerprint))
            .unzip();

        let original_paths: Vec<std::path::PathBuf> = batch
            .iter()
            .filter_map(|d| d.doc_id.strip_prefix("fs:").map(std::path::PathBuf::from))
            .collect();

        if original_paths.is_empty() {
            tracing::warn!(
                "semantic embed worker: image batch of {} had no valid fs: paths; dropping",
                batch.len()
            );
            return;
        }

        let original_count = original_paths.len();

        #[cfg(feature = "image-decode")]
        let (paths_for_embed, _temp_files) =
            match lixun_image_decode::prepare_batch(&original_paths) {
                Ok(result) => result,
                Err(e) => {
                    tracing::warn!("image pre-decode failed, skipping batch: {:#}", e);
                    return;
                }
            };

        #[cfg(not(feature = "image-decode"))]
        let paths_for_embed = original_paths;

        #[cfg(feature = "image-decode")]
        if paths_for_embed.len() < original_count {
            tracing::debug!(
                "image batch: {} files after pre-decode ({} skipped)",
                paths_for_embed.len(),
                original_count - paths_for_embed.len()
            );
        }

        if paths_for_embed.is_empty() {
            tracing::warn!(
                "image batch: all {} files skipped after pre-decode",
                original_count
            );
            return;
        }

        #[cfg(feature = "idle-eviction")]
        let image_handle = match self.supervisor.image() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("semantic embed worker: supervisor image lazy-load failed: {e:#}");
                return;
            }
        };
        #[cfg(not(feature = "idle-eviction"))]
        let image_handle = self.image.clone();

        // Sub-batched for the same reason as flush_text: keep the
        // embedder mutex hold-time short so query embeds interleave.
        let mut vectors = Vec::with_capacity(paths_for_embed.len());
        for chunk in paths_for_embed.chunks(EMBED_SUB_BATCH_IMAGE) {
            let chunk_vectors = {
                let mut img = image_handle.lock().unwrap_or_else(|poisoned| {
                    tracing::warn!(
                        "semantic embed worker: image embedder mutex poisoned; recovering inner guard"
                    );
                    poisoned.into_inner()
                });
                match img.embed(chunk.to_vec()) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(
                            "semantic embed worker: image embed batch of {} failed: {e:#}",
                            batch.len()
                        );
                        return;
                    }
                }
            };
            vectors.extend(chunk_vectors);
        }

        if vectors.len() != batch.len() {
            tracing::warn!(
                "semantic embed worker: image embed returned {} vectors for {} docs; dropping batch",
                vectors.len(),
                batch.len()
            );
            return;
        }

        let rows = vector_rows(&batch, vectors);
        let store = self.store.clone();
        let upsert_res = self
            .runtime
            .block_on(async move { store.upsert_image_batch(&rows).await });
        match upsert_res {
            Ok(()) => self.record_versions(&batch, versions, CHANNEL_IMAGE),
            Err(e) => {
                tracing::warn!(
                    batch_len = batch.len(),
                    "semantic embed worker: lancedb upsert_image_batch failed: {e:#}"
                );
            }
        }
    }
    fn record_versions(&self, batch: &[UpsertedDoc], versions: Vec<blake3::Hash>, channel: &str) {
        let now = unix_seconds();
        let mut journal = self.journal.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("semantic embed worker: journal mutex poisoned; recovering inner guard");
            poisoned.into_inner()
        });
        for (doc, version) in batch.iter().zip(versions) {
            if let Err(e) = journal.record(&doc.doc_id, channel, now, doc.mtime, version.as_bytes())
            {
                tracing::warn!(
                    doc_id = %doc.doc_id,
                    "semantic embed worker: journal record failed: {e:#}"
                );
            }
        }
    }
}

fn vector_rows(batch: &[UpsertedDoc], vectors: Vec<Vec<f32>>) -> Vec<crate::store::VectorRow> {
    batch
        .iter()
        .zip(vectors)
        .map(|(doc, vector)| crate::store::VectorRow {
            doc_id: doc.doc_id.clone(),
            source_instance: doc.source_instance.clone(),
            mtime: doc.mtime,
            vector,
        })
        .collect()
}

fn classify(doc: &UpsertedDoc) -> Channel {
    if doc.doc_id.starts_with("fs:") && doc.mime.as_deref().is_some_and(|m| m.starts_with("image/"))
    {
        tracing::debug!(
            "classify: doc_id={} mime={:?} -> Channel::Image",
            doc.doc_id,
            doc.mime
        );
        return Channel::Image;
    }
    match doc.body.as_deref() {
        Some(body) if !body.trim().is_empty() => {
            tracing::debug!(
                "classify: doc_id={} mime={:?} body_len={} -> Channel::Text",
                doc.doc_id,
                doc.mime,
                body.len()
            );
            Channel::Text
        }
        _ => {
            tracing::debug!(
                "classify: doc_id={} mime={:?} body=None -> Channel::Skip",
                doc.doc_id,
                doc.mime
            );
            Channel::Skip
        }
    }
}

fn compose_text_input(_doc_id: &str, body: Option<&str>) -> String {
    body.unwrap_or("").to_string()
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Hydrate the current lexical results. The worker compares each final
/// document against the journal after coalescing pending live updates.
pub async fn start_backfill(
    search: Arc<dyn lixun_mutation::DocStore>,
    journal: Arc<Mutex<BackfillJournal>>,
    embedder_tx: mpsc::Sender<EmbedJob>,
) -> Result<(u64, u64)> {
    let all_ids = search
        .all_doc_ids()
        .await
        .context("backfill: enumerating doc ids")?;

    let mut total = 0u64;
    let mut submitted = 0u64;
    let mut skipped_errors = 0u64;
    for doc_id in all_ids {
        total += 1;
        // Per-doc failures (callback timeout on one pathological path,
        // transient IPC hiccup) must not abort the whole walk — skip
        // and keep going; the doc stays journal-less and the next
        // backfill retries it.
        let hydrated = match search.hydrate_doc(&doc_id).await {
            Ok(h) => h,
            Err(e) => {
                skipped_errors += 1;
                tracing::warn!(doc_id = %doc_id, "backfill: hydrate failed, skipping: {e:#}");
                continue;
            }
        };
        let Some((hit, _bd)) = hydrated else {
            continue;
        };

        // A hydrated hit can contain only a preview of the body. Use
        // the full text to calculate the same version as a live upsert.
        let body = match hit.body {
            Some(body) if body.len() < 64 * 1024 - 3 && !body.trim().is_empty() => Some(body),
            _ => match search.get_body(&doc_id).await {
                Ok(b) => b,
                Err(e) => {
                    skipped_errors += 1;
                    tracing::warn!(doc_id = %doc_id, "backfill: get_body failed, skipping: {e:#}");
                    continue;
                }
            },
        };

        let doc = UpsertedDoc {
            doc_id: doc_id.clone(),
            source_instance: hit.source_instance.clone(),
            mtime: hit.timestamp.unwrap_or_default(),
            mime: hit.mime.clone(),
            body,
        };

        if embedder_tx.send(EmbedJob::Upsert(doc)).await.is_err() {
            anyhow::bail!("backfill: embedder channel closed");
        }
        submitted += 1;
    }

    {
        let mut j = journal.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("backfill: journal mutex poisoned; recovering inner guard");
            poisoned.into_inner()
        });
        let now = unix_seconds().to_string();
        let _ = j.meta_set("last_backfill_completed_at", &now);
        let _ = j.meta_set("last_backfill_total", &total.to_string());
        let _ = j.meta_set("last_backfill_submitted", &submitted.to_string());
    }

    tracing::info!(
        total,
        submitted,
        skipped_errors,
        "semantic backfill: enumeration complete"
    );
    Ok((submitted, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(text: &str) -> UpsertedDoc {
        UpsertedDoc {
            doc_id: "fs:/sample".into(),
            source_instance: "source".into(),
            mtime: 12,
            mime: None,
            body: Some(text.into()),
        }
    }

    #[tokio::test]
    async fn last_mutation_wins_even_when_it_is_a_recreation() {
        let (tx, mut rx) = mpsc::channel(5);
        tx.send(EmbedJob::Delete("fs:/sample".into()))
            .await
            .unwrap();
        tx.send(EmbedJob::Upsert(sample("new"))).await.unwrap();
        tx.send(EmbedJob::Shutdown).await.unwrap();
        let jobs = next_batch(&mut rx, 50, Duration::from_secs(60)).await;
        assert_eq!(
            jobs["fs:/sample"].as_ref().unwrap().body.as_deref(),
            Some("new")
        );
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(EmbedJob::Upsert(sample("old"))).await.unwrap();
        tx.send(EmbedJob::Delete("fs:/sample".into()))
            .await
            .unwrap();
        drop(tx);
        let jobs = next_batch(&mut rx, 50, Duration::from_secs(60)).await;
        assert!(jobs["fs:/sample"].is_none());
    }

    #[tokio::test]
    async fn first_job_after_idle_flushes_without_a_second_message() {
        let (tx, mut rx) = mpsc::channel(2);
        let period = Duration::from_millis(10);
        tokio::time::sleep(period * 2).await;
        tx.send(EmbedJob::Upsert(sample("single"))).await.unwrap();
        let jobs = tokio::time::timeout(Duration::from_secs(2), next_batch(&mut rx, 50, period))
            .await
            .unwrap();
        assert_eq!(jobs.len(), 1);
    }

    #[test]
    fn same_second_changes_and_empty_bodies_invalidate_text_vectors() {
        let tmp = tempfile::tempdir().unwrap();
        let mut journal = BackfillJournal::open(&tmp.path().join("journal")).unwrap();
        let original = sample("original");
        journal
            .record(
                &original.doc_id,
                CHANNEL_TEXT,
                1,
                original.mtime,
                fingerprint(&original, CHANNEL_TEXT).as_bytes(),
            )
            .unwrap();
        let prepare = |doc: UpsertedDoc| {
            EmbedBatch::prepare(HashMap::from([(doc.doc_id.clone(), Some(doc))]), &journal)
        };
        assert!(prepare(original).text.is_empty());
        assert_eq!(prepare(sample("modified")).text.len(), 1);
        assert_eq!(prepare(sample(" ")).deletes, ["fs:/sample"]);
        let image = prepare(UpsertedDoc {
            mime: Some("image/png".into()),
            ..sample("")
        });
        assert_eq!(image.deletes, ["fs:/sample"]);
        assert_eq!(image.images.len(), 1);
    }

    #[test]
    fn existing_journals_refresh_the_first_unversioned_row() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("legacy");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE progress(doc_id TEXT PRIMARY KEY, channel TEXT, embedded_at INTEGER, mtime INTEGER);
            INSERT INTO progress VALUES ('fs:/sample','text',1,12);").unwrap();
        drop(conn);
        let journal = BackfillJournal::open(&path).unwrap();
        let batch = EmbedBatch::prepare(
            HashMap::from([("fs:/sample".into(), Some(sample("upgrade")))]),
            &journal,
        );
        assert_eq!(batch.text.len(), 1);
    }
}
