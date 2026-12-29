//! Idle-gated OCR worker tick (OCR-T6).
//!
//! The indexer hot path enqueues scan PDFs and images into the
//! persistent [`OcrQueue`] (DB-13). This module defines the worker
//! that drains that queue in the background, one batch per tick,
//! only while the system is idle, and writes the OCR'd text back
//! through a [`WriterSink`].
//!
//! The tick body is split out into [`tick_once`] so tests can drive
//! it synchronously without spinning up a real timer, injecting a
//! mock sink and a stub for [`lixun_extract::ocr::run_ocr_job`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use lixun_extract::ExtractorCapabilities;
use lixun_extract::ocr_queue::OcrQueue;

use crate::writer_sink::WriterSink;

/// Emit an aggregate progress log every N drained jobs. Hand-tuned:
/// small enough that a steady drain shows signs of life within a
/// minute at any reasonable jobs_per_tick, large enough that a
/// single-job-per-tick default doesn't spam info! every minute.
const PROGRESS_LOG_EVERY_N_DRAINED: u64 = 50;

/// Shared, cheaply-readable observability state for the OCR worker.
///
/// Wire-up: the daemon allocates one [`Arc<OcrWorkerStats>`], passes
/// it into [`spawn`], and exposes the same handle to the IPC `Status`
/// handler. The worker bumps `drained_total` and `last_drain_at` on
/// every successful drain; the IPC side reads both with relaxed
/// atomics. Intentionally in-process only: restarts reset the
/// counter (the persistent truth lives in [`OcrQueue`]).
#[derive(Debug, Default)]
pub struct OcrWorkerStats {
    pub drained_total: AtomicU64,
    /// Last successful drain as Unix seconds, or `0` if the worker
    /// has not drained anything since startup. `i64` mirrors the
    /// queue's on-disk timestamp type for consistent formatting.
    pub last_drain_at: AtomicI64,
}

impl OcrWorkerStats {
    /// Snapshot both counters atomically *enough* for status reporting.
    /// Values are read independently (Relaxed), so a concurrent bump
    /// between the two loads can yield `drained_total = N,
    /// last_drain_at = T(N-1)` for one status query. This is
    /// acceptable for operator-facing metrics and avoids a mutex on
    /// the hot path.
    pub fn snapshot(&self) -> (u64, i64) {
        let d = self.drained_total.load(Ordering::Relaxed);
        let t = self.last_drain_at.load(Ordering::Relaxed);
        (d, t)
    }
}

/// Composable "is the daemon idle right now?" probe.
///
/// Used by the OCR worker to throttle itself. The production gate
/// in `lixun-daemon` is driven by `stats.reindex_in_progress`; T6.5
/// will add a CPU PSI probe and a composite gate that `all`s them.
/// Kept synchronous so the trait remains `dyn`-compatible — the
/// daemon's stats gate resolves its tokio `RwLock` via non-blocking
/// `try_read` and treats contention as "busy".
pub trait IdleGate: Send + Sync + 'static {
    fn is_idle(&self) -> bool;
}

/// Target of the body mutation produced by each drained job.
/// Abstracted out so unit tests can capture calls without spinning
/// up a real `IndexWriter`. Production uses [`WriterSink`].
///
/// `expected_mtime` is the file mtime captured in the queue row at
/// enqueue time. Threading it through to the writer closes the OCR
/// lost-update race: the writer's body injection is a
/// read-modify-write of the committed doc, and without the snapshot
/// it would clobber any newer upsert (committed or still staged)
/// that landed for the same doc while OCR was running.
///
/// Async because [`tick_once`] runs on a tokio worker thread and
/// the production implementation writes to the writer_loop mpsc
/// with `tx.send(...).await`. A sync trait would force a nested
/// `block_on` which panics at runtime.
pub trait UpsertBodySink: Send + Sync + 'static {
    fn wait_for_document(&self) -> impl std::future::Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    fn upsert_body(
        &self,
        doc_id: &str,
        body: &str,
        expected_mtime: Option<i64>,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl UpsertBodySink for WriterSink {
    async fn wait_for_document(&self) -> Result<()> {
        WriterSink::wait_for_document(self).await
    }

    async fn upsert_body(
        &self,
        doc_id: &str,
        body: &str,
        expected_mtime: Option<i64>,
    ) -> Result<()> {
        WriterSink::upsert_body(self, doc_id, body, expected_mtime).await
    }
}

/// Tunables resolved from `[ocr]` config plus probed caps.
#[derive(Debug, Clone)]
pub struct OcrWorkerCfg {
    pub interval: Duration,
    pub langs: Vec<String>,
    pub min_image_side_px: u32,
    pub max_pages_per_pdf: Option<usize>,
    pub max_attempts: u32,
    /// How many queue rows to drain per wake-up before sleeping
    /// until the next tick. Values `< 1` are treated as `1`. The
    /// inner loop stops early if the queue empties or the system
    /// reports non-idle, so the worker still respects backpressure
    /// within a single wake (OCR-v1.2 F4).
    pub jobs_per_tick: usize,
    /// `Some((nice, ioprio_idle))` when `[ocr].adaptive_throttle =
    /// true`. Drives per-job `SystemRunner::with_low_priority` so
    /// tesseract/pdftoppm spawn with reduced CPU and (optionally)
    /// I/O priority (DB-15).
    pub throttle: Option<(i32, bool)>,
    pub content_filter_enabled: bool,
    pub content_filter_min_text_components: u32,
}

/// Outcome of a single [`tick_once`] call. Enum shape supports
/// deterministic assertions in unit tests; production code ignores
/// the return value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    NoIdle,
    Empty,
    Drained { doc_id: String },
    StaleSkipped { doc_id: String },
    Failed { doc_id: String, err: String },
    PermanentSkip { doc_id: String },
}

/// Run one OCR job from the queue if the gate says we're idle.
///
/// Returns an [`TickOutcome`] describing what happened. The real
/// OCR call is injected via `run_ocr` so tests can substitute a
/// closure. The production wrapper in [`spawn`] binds this to
/// [`lixun_extract::ocr::run_ocr_job`].
pub async fn tick_once<S, G, F>(
    queue: &OcrQueue,
    idle: &G,
    sink: &S,
    caps: &ExtractorCapabilities,
    cfg: &OcrWorkerCfg,
    run_ocr: F,
) -> TickOutcome
where
    S: UpsertBodySink + ?Sized,
    G: IdleGate + ?Sized,
    F: Fn(
            &Path,
            &str,
            &[String],
            &ExtractorCapabilities,
            u32,
            Option<usize>,
        ) -> Result<Option<String>>
        + Send,
{
    if !idle.is_idle() {
        tracing::trace!("ocr tick: not idle, skipping");
        return TickOutcome::NoIdle;
    }

    let row = match queue.peek_next(cfg.max_attempts) {
        Ok(Some(r)) => r,
        Ok(None) => {
            tracing::debug!("ocr tick: no pending jobs");
            return TickOutcome::Empty;
        }
        Err(e) => {
            tracing::warn!("ocr tick: peek_next failed: {e:#}");
            return TickOutcome::Empty;
        }
    };

    let text = match recognize(queue, &row, caps, cfg, run_ocr) {
        Ok(text) => text,
        Err(outcome) => return outcome,
    };
    if !idle.is_idle() {
        return TickOutcome::NoIdle;
    }
    if let Err(error) = sink.wait_for_document().await {
        return TickOutcome::Failed {
            doc_id: row.doc_id.clone(),
            err: format!("waiting for index: {error:#}"),
        };
    }
    store_ocr_text(queue, sink, &row, Path::new(&row.path), &text).await
}

fn recognize(
    queue: &OcrQueue,
    row: &lixun_extract::ocr_queue::OcrQueueRow,
    caps: &ExtractorCapabilities,
    cfg: &OcrWorkerCfg,
    run_ocr: impl Fn(
        &Path,
        &str,
        &[String],
        &ExtractorCapabilities,
        u32,
        Option<usize>,
    ) -> Result<Option<String>>,
) -> Result<String, TickOutcome> {
    if cfg.content_filter_enabled {
        let path_for_filter = PathBuf::from(&row.path);
        match lixun_extract::ocr::content_filter_check(
            &path_for_filter,
            cfg.content_filter_min_text_components,
        ) {
            Ok(false) => {
                tracing::info!(
                    "ocr tick: content filter rejected {} (low text-like component count)",
                    row.doc_id
                );
                if let Err(e) =
                    queue.mark_snapshot_failure(row, "content_filter: low-complexity image")
                {
                    tracing::warn!("ocr tick: mark_failure after content filter failed: {e:#}");
                }
                return Err(TickOutcome::PermanentSkip {
                    doc_id: row.doc_id.clone(),
                });
            }
            Ok(true) => {}
            Err(e) => {
                tracing::warn!(
                    "ocr tick: content filter check failed for {}: {e:#} — proceeding with OCR",
                    row.doc_id
                );
            }
        }
    }

    let doc_id = row.doc_id.clone();
    let path = Path::new(&row.path);
    match run_ocr(
        path,
        &row.ext,
        &cfg.langs,
        caps,
        cfg.min_image_side_px,
        cfg.max_pages_per_pdf,
    ) {
        Ok(Some(text)) => Ok(text),
        Ok(None) => {
            let msg = "ocr returned empty (e.g. below min_side_px)";
            if let Err(e) = queue.mark_snapshot_failure(row, msg) {
                tracing::warn!("ocr: mark_failure failed for {doc_id}: {e:#}");
            }
            tracing::info!("ocr skipped permanently: {}", path.display());
            Err(TickOutcome::PermanentSkip { doc_id })
        }
        Err(e) => {
            let err_str = format!("{e:#}");
            if let Err(e2) = queue.mark_snapshot_failure(row, &err_str) {
                tracing::warn!("ocr: mark_failure failed for {doc_id}: {e2:#}");
            }
            tracing::warn!("ocr failed {}: {err_str}", path.display());
            Err(TickOutcome::Failed {
                doc_id,
                err: err_str,
            })
        }
    }
}

async fn store_ocr_text<S: UpsertBodySink + ?Sized>(
    queue: &OcrQueue,
    sink: &S,
    row: &lixun_extract::ocr_queue::OcrQueueRow,
    path: &Path,
    text: &str,
) -> TickOutcome {
    let doc_id = row.doc_id.clone();
    let expected_mtime = row.mtime;
    let expected_size = row.size;
    // AM-6: detect watcher-vs-worker races by re-stating the
    // file. If mtime/size changed, the bytes we just OCR'd
    // are stale — drop the result and let the watcher's next
    // reindex re-enqueue with fresh metadata.
    match tokio::fs::metadata(path).await {
        Ok(md) => {
            let cur_mtime = filetime_secs(&md);
            let cur_size = md.len();
            let nanos_match = row.mtime_nanos.is_none_or(|expected| {
                md.modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .is_some_and(|time| time.subsec_nanos() == expected)
            });
            if cur_mtime == expected_mtime && cur_size == expected_size && nanos_match {
                // The enqueue-time mtime travels with the
                // mutation so the writer can also reject the
                // write-back if the *indexed* doc has moved on
                // (a newer upsert committed or staged while
                // this job was in flight).
                if let Err(e) = sink.upsert_body(&doc_id, text, Some(expected_mtime)).await {
                    tracing::warn!("ocr: upsert_body failed for {doc_id}: {e:#}");
                    if let Err(error) = queue.mark_snapshot_failure(row, &format!("{e:#}")) {
                        tracing::warn!(%error, "ocr: could not record write failure");
                    }
                    return TickOutcome::Failed {
                        doc_id,
                        err: format!("upsert_body: {e}"),
                    };
                }
                if let Err(e) = queue.remove_snapshot(row) {
                    tracing::warn!("ocr: queue.remove failed for {doc_id}: {e:#}");
                }
                tracing::info!("ocr ok: {} ({} chars)", path.display(), text.len());
                TickOutcome::Drained { doc_id }
            } else {
                tracing::warn!(
                    "ocr stale: {} mtime/size changed mid-OCR; dropping result",
                    path.display()
                );
                if let Err(e) = queue.remove_snapshot(row) {
                    tracing::warn!("ocr: queue.remove failed for {doc_id}: {e:#}");
                }
                TickOutcome::StaleSkipped { doc_id }
            }
        }
        Err(e) => {
            tracing::warn!("ocr: file gone mid-OCR {}: {e}", path.display());
            if let Err(e2) = queue.remove_snapshot(row) {
                tracing::warn!("ocr: queue.remove failed for {doc_id}: {e2:#}");
            }
            TickOutcome::StaleSkipped { doc_id }
        }
    }
}

#[cfg(unix)]
fn filetime_secs(md: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    md.mtime()
}

#[cfg(not(unix))]
fn filetime_secs(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Type-erased reload hook. The daemon stores its live impact
/// profile in an `Arc<ArcSwap<ImpactProfile>>`; this trait lets the
/// indexer crate consume the latest values per-tick without taking
/// a direct dependency on `arc-swap` or `lixun-core` for hot-reload.
/// Implementors return the per-tick subset of [`OcrWorkerCfg`]
/// fields that are flagged hot in the Wave E plan §5.6:
/// `interval`, `jobs_per_tick`, and `throttle`.
pub trait OcrCfgRefresh: Send + Sync {
    fn refresh(&self) -> OcrCfgUpdate;
}

/// Hot subset of [`OcrWorkerCfg`] re-read on every tick when an
/// [`OcrCfgRefresh`] handle is supplied to [`spawn`]. Anything not
/// listed here is fixed at spawn time (cold knob).
#[derive(Debug, Clone)]
pub struct OcrCfgUpdate {
    pub interval: Duration,
    pub jobs_per_tick: usize,
    pub throttle: Option<(i32, bool)>,
}

/// Spawn the production OCR worker. Ticks every `cfg.interval` and
/// runs recognition serially while earlier writes wait for a shared commit.
/// Every successful drain is reflected in [`OcrWorkerStats`] and an
/// aggregate progress line is emitted every
/// `PROGRESS_LOG_EVERY_N_DRAINED` drains.
///
/// When `refresh` is `Some`, the worker re-reads the hot
/// [`OcrCfgUpdate`] fields at the top of every iteration so a
/// running daemon can pick up new tunables from
/// `lixun impact set` without restarting (Wave E §5.6).
pub fn spawn(
    queue: Arc<OcrQueue>,
    idle: Arc<dyn IdleGate>,
    sink: Arc<WriterSink>,
    caps: Arc<ExtractorCapabilities>,
    cfg: OcrWorkerCfg,
    stats: Arc<OcrWorkerStats>,
    refresh: Option<Arc<dyn OcrCfgRefresh>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut current_interval = cfg.interval;
        let mut timer = tokio::time::interval(current_interval);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tracing::info!(
            "ocr worker: started, interval={:?}, langs={:?}, max_attempts={}, jobs_per_tick={}",
            cfg.interval,
            cfg.langs,
            cfg.max_attempts,
            cfg.jobs_per_tick
        );
        let mut cfg = cfg;
        loop {
            timer.tick().await;

            if let Some(r) = refresh.as_ref() {
                let upd = r.refresh();
                if upd.interval != current_interval {
                    tracing::info!(
                        "ocr worker: hot reload interval {:?} -> {:?}",
                        current_interval,
                        upd.interval
                    );
                    current_interval = upd.interval;
                    // The current tick already processes one batch. Starting
                    // the replacement timer immediately would drain two.
                    timer = tokio::time::interval_at(
                        tokio::time::Instant::now() + current_interval,
                        current_interval,
                    );
                    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
                }
                cfg.interval = upd.interval;
                cfg.jobs_per_tick = upd.jobs_per_tick;
                cfg.throttle = upd.throttle;
            }

            let batch_size = cfg.jobs_per_tick.max(1);
            let throttle = cfg.throttle;
            let run_ocr = |path: &Path,
                           ext: &str,
                           langs: &[String],
                           caps: &ExtractorCapabilities,
                           min_side: u32,
                           max_pages: Option<usize>|
             -> Result<Option<String>> {
                let tag = lixun_extract::ocr::engine_tag(caps, langs);
                let key = lixun_extract::cache::key_for_path(path, &tag)?;
                if let Some(text) = lixun_extract::cache::cached_ocr(&key) {
                    return Ok(Some(text));
                }
                let result = if let Some((nice, ioprio_idle)) = throttle {
                    let runner = lixun_extract::shell::SystemRunner::new(caps.timeout.as_secs())
                        .with_low_priority(nice, ioprio_idle);
                    lixun_extract::ocr::run_ocr_job_with(
                        path, ext, langs, min_side, max_pages, &runner,
                    )
                } else {
                    lixun_extract::ocr::run_ocr_job(path, ext, langs, caps, min_side, max_pages)
                }?;
                if let Some(text) = &result
                    && lixun_extract::cache::key_for_path(path, &tag)? == key
                    && let Err(error) = lixun_extract::cache::cache_put_ocr(&key, text)
                {
                    tracing::warn!(%error, "could not cache OCR result");
                }
                Ok(result)
            };

            if !idle.is_idle() {
                continue;
            }
            // Snapshot the queue once. Waiting for a writer receipt after
            // every single image otherwise costs a full commit interval per job.
            let rows = match queue.peek_batch(cfg.max_attempts, batch_size) {
                Ok(rows) if rows.is_empty() => continue,
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!("ocr queue read failed: {e:#}");
                    continue;
                }
            };
            if let Err(error) = sink.wait_for_document().await {
                tracing::warn!(%error, "ocr: could not wait for indexed documents");
                continue;
            }
            let mut writes = tokio::task::JoinSet::new();
            for row in rows {
                if !idle.is_idle() {
                    break;
                }
                let Ok(text) =
                    tokio::task::block_in_place(|| recognize(&queue, &row, &caps, &cfg, run_ocr))
                else {
                    continue;
                };
                if !idle.is_idle() {
                    break;
                }
                let queue = queue.clone();
                let sink = sink.clone();
                writes.spawn(async move {
                    store_ocr_text(&queue, sink.as_ref(), &row, Path::new(&row.path), &text).await
                });
            }
            while let Some(result) = writes.join_next().await {
                let outcome = match result {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        tracing::warn!(%error, "ocr: write task failed, retaining queue snapshot");
                        continue;
                    }
                };
                if matches!(outcome, TickOutcome::Drained { .. }) {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    stats.last_drain_at.store(now, Ordering::Relaxed);
                    let n = stats.drained_total.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_multiple_of(PROGRESS_LOG_EVERY_N_DRAINED) {
                        match queue.stats(cfg.max_attempts) {
                            Ok(qs) => tracing::info!(
                                "ocr progress: drained={n} pending={} failed={}",
                                qs.pending,
                                qs.failed
                            ),
                            Err(e) => tracing::warn!(
                                "ocr progress: drained={n} (queue stats unavailable: {e:#})"
                            ),
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_extract::ocr_queue::{OcrQueue, OcrQueueRow};
    use rusqlite::Connection;
    use std::sync::Mutex as StdMutex;

    struct FixedIdle(bool);

    impl IdleGate for FixedIdle {
        fn is_idle(&self) -> bool {
            self.0
        }
    }

    struct CapturingSink {
        calls: StdMutex<Vec<(String, String)>>,
    }

    impl CapturingSink {
        fn new() -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl UpsertBodySink for CapturingSink {
        async fn upsert_body(
            &self,
            doc_id: &str,
            body: &str,
            _expected_mtime: Option<i64>,
        ) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push((doc_id.to_owned(), body.to_owned()));
            Ok(())
        }
    }

    fn mem_queue() -> OcrQueue {
        let conn = Connection::open_in_memory().unwrap();
        OcrQueue::from_connection(conn).unwrap()
    }

    fn test_caps() -> ExtractorCapabilities {
        ExtractorCapabilities::all_available_no_timeout()
    }

    fn test_cfg() -> OcrWorkerCfg {
        OcrWorkerCfg {
            interval: Duration::from_secs(60),
            langs: vec!["eng".into()],
            min_image_side_px: 200,
            max_pages_per_pdf: None,
            max_attempts: 3,
            jobs_per_tick: 1,
            throttle: None,
            content_filter_enabled: false,
            content_filter_min_text_components: 30,
        }
    }

    fn enqueue_for_existing_file(queue: &OcrQueue, doc_id: &str, path: &Path) -> OcrQueueRow {
        let md = std::fs::metadata(path).unwrap();
        use std::os::unix::fs::MetadataExt;
        let row = OcrQueueRow {
            doc_id: doc_id.to_string(),
            path: path.to_string_lossy().to_string(),
            mtime: md.mtime(),
            mtime_nanos: Some(md.mtime_nsec() as u32),
            size: md.len(),
            ext: "png".into(),
            enqueued_at: 0,
            attempts: 0,
            last_error: None,
        };
        queue.enqueue(row.clone()).unwrap();
        row
    }

    #[tokio::test]
    async fn noop_when_not_idle() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("scan.png");
        std::fs::write(&p, b"fake").unwrap();
        enqueue_for_existing_file(&queue, "fs:/scan", &p);

        let sink = CapturingSink::new();
        let idle = FixedIdle(false);
        let caps = test_caps();
        let cfg = test_cfg();
        let ocr_called = StdMutex::new(0usize);
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> {
            *ocr_called.lock().unwrap() += 1;
            Ok(Some("should not run".into()))
        };

        let outcome = tick_once(&queue, &idle, &sink, &caps, &cfg, run_ocr).await;

        assert_eq!(outcome, TickOutcome::NoIdle);
        assert_eq!(*ocr_called.lock().unwrap(), 0);
        assert!(sink.calls().is_empty());
        assert_eq!(queue.len().unwrap(), 1);
    }

    #[tokio::test]
    async fn drain_one_when_idle() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("scan.png");
        std::fs::write(&p, b"fake-png").unwrap();
        enqueue_for_existing_file(&queue, "fs:/scan", &p);

        let sink = CapturingSink::new();
        let idle = FixedIdle(true);
        let caps = test_caps();
        let cfg = test_cfg();
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> { Ok(Some("MOCK_OCR_TEXT".into())) };

        let outcome = tick_once(&queue, &idle, &sink, &caps, &cfg, run_ocr).await;

        assert_eq!(
            outcome,
            TickOutcome::Drained {
                doc_id: "fs:/scan".into()
            }
        );
        assert_eq!(queue.len().unwrap(), 0);
        let calls = sink.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "fs:/scan");
        assert_eq!(calls[0].1, "MOCK_OCR_TEXT");
    }

    #[tokio::test]
    async fn attempts_increment_on_failure() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("broken.png");
        std::fs::write(&p, b"bad").unwrap();
        enqueue_for_existing_file(&queue, "fs:/broken", &p);

        let sink = CapturingSink::new();
        let idle = FixedIdle(true);
        let caps = test_caps();
        let cfg = test_cfg();
        let run_ocr =
            |_p: &Path,
             _e: &str,
             _l: &[String],
             _c: &ExtractorCapabilities,
             _m: u32,
             _mp: Option<usize>|
             -> Result<Option<String>> { Err(anyhow::anyhow!("tesseract exploded")) };

        let outcome = tick_once(&queue, &idle, &sink, &caps, &cfg, run_ocr).await;

        match outcome {
            TickOutcome::Failed { doc_id, err } => {
                assert_eq!(doc_id, "fs:/broken");
                assert!(err.contains("tesseract exploded"), "err was {err}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(queue.len().unwrap(), 1);
        let row = queue.peek_next(10).unwrap().unwrap();
        assert_eq!(row.attempts, 1);
        assert!(row.last_error.as_deref().unwrap().contains("tesseract"));
        assert!(sink.calls().is_empty());
    }

    #[tokio::test]
    async fn stops_after_max_attempts() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("dead.png");
        std::fs::write(&p, b"bad").unwrap();
        enqueue_for_existing_file(&queue, "fs:/dead", &p);
        queue.mark_failure("fs:/dead", "e1").unwrap();
        queue.mark_failure("fs:/dead", "e2").unwrap();
        queue.mark_failure("fs:/dead", "e3").unwrap();

        let sink = CapturingSink::new();
        let idle = FixedIdle(true);
        let caps = test_caps();
        let cfg = test_cfg();
        let called = StdMutex::new(false);
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> {
            *called.lock().unwrap() = true;
            Ok(Some("x".into()))
        };

        let outcome = tick_once(&queue, &idle, &sink, &caps, &cfg, run_ocr).await;

        assert_eq!(outcome, TickOutcome::Empty);
        assert!(!*called.lock().unwrap(), "run_ocr must not be called");
        assert!(sink.calls().is_empty());
        assert_eq!(queue.len().unwrap(), 1);
    }

    #[tokio::test]
    async fn stale_file_dropped() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("stale.png");
        std::fs::write(&p, b"original").unwrap();
        let row = enqueue_for_existing_file(&queue, "fs:/stale", &p);
        // Mutate on-disk size so the stat after OCR no longer matches
        // the enqueue snapshot. The tick must drop the result.
        std::fs::write(&p, b"different size because we wrote more bytes").unwrap();
        assert_ne!(std::fs::metadata(&p).unwrap().len(), row.size);

        let sink = CapturingSink::new();
        let idle = FixedIdle(true);
        let caps = test_caps();
        let cfg = test_cfg();
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> { Ok(Some("SHOULD_BE_DROPPED".into())) };

        let outcome = tick_once(&queue, &idle, &sink, &caps, &cfg, run_ocr).await;

        assert_eq!(
            outcome,
            TickOutcome::StaleSkipped {
                doc_id: "fs:/stale".into()
            }
        );
        assert!(sink.calls().is_empty());
        assert_eq!(queue.len().unwrap(), 0);
    }

    #[tokio::test]
    async fn replacement_during_ocr_survives_the_old_job() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.png");
        let replace = |bytes: &[u8], nanos| {
            std::fs::write(&path, bytes).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::new(1_700_000_000, nanos);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
            enqueue_for_existing_file(&queue, "fs:/scan", &path);
        };
        replace(b"first", 10_000);
        let sink = CapturingSink::new();
        let outcome = tick_once(
            &queue,
            &FixedIdle(true),
            &sink,
            &test_caps(),
            &test_cfg(),
            |_, _, _, _, _, _| {
                replace(b"other", 20_000);
                Ok(Some("text of first image".into()))
            },
        )
        .await;
        assert!(matches!(outcome, TickOutcome::StaleSkipped { .. }));
        assert!(sink.calls().is_empty());
        assert_eq!(
            queue.peek_next(3).unwrap().unwrap().mtime_nanos,
            Some(20_000)
        );
    }

    // -- F4: batch-drain semantics --------------------------------------
    //
    // `spawn` calls `tick_once` in a bounded inner loop of length
    // `jobs_per_tick.max(1)`, breaking on the first non-Drained outcome.
    // `spawn` itself runs forever and has no shutdown hook, so these
    // tests exercise the same repeated-invocation pattern against a
    // shared queue + idle-gate to prove the batch loop's correctness
    // invariants: (1) consecutive Drained outcomes when work is
    // available, (2) Empty termination once the queue is exhausted,
    // (3) NoIdle termination when the gate flips mid-batch.
    //
    // Helper mirrors the inner for-loop in `spawn` so the test reads
    // like the production site.
    async fn drain_batch<S, G, F>(
        queue: &OcrQueue,
        idle: &G,
        sink: &S,
        caps: &ExtractorCapabilities,
        cfg: &OcrWorkerCfg,
        run_ocr: F,
        max_iters: usize,
    ) -> Vec<TickOutcome>
    where
        S: UpsertBodySink + ?Sized,
        G: IdleGate + ?Sized,
        F: Fn(
                &Path,
                &str,
                &[String],
                &ExtractorCapabilities,
                u32,
                Option<usize>,
            ) -> Result<Option<String>>
            + Copy
            + Send,
    {
        let mut out = Vec::new();
        for _ in 0..max_iters.max(1) {
            let outcome = tick_once(queue, idle, sink, caps, cfg, run_ocr).await;
            let drained = matches!(outcome, TickOutcome::Drained { .. });
            out.push(outcome);
            if !drained {
                break;
            }
        }
        out
    }

    #[tokio::test]
    async fn batch_drains_multiple_when_jobs_available() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("a.png");
        let p2 = dir.path().join("b.png");
        std::fs::write(&p1, b"one").unwrap();
        std::fs::write(&p2, b"two").unwrap();
        enqueue_for_existing_file(&queue, "fs:/a", &p1);
        enqueue_for_existing_file(&queue, "fs:/b", &p2);

        let sink = CapturingSink::new();
        let idle = FixedIdle(true);
        let caps = test_caps();
        let cfg = test_cfg();
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> { Ok(Some("BODY".into())) };

        let outcomes = drain_batch(&queue, &idle, &sink, &caps, &cfg, run_ocr, 2).await;

        assert_eq!(outcomes.len(), 2);
        assert!(
            matches!(&outcomes[0], TickOutcome::Drained { doc_id } if doc_id == "fs:/a"),
            "first outcome was {:?}",
            outcomes[0]
        );
        assert!(
            matches!(&outcomes[1], TickOutcome::Drained { doc_id } if doc_id == "fs:/b"),
            "second outcome was {:?}",
            outcomes[1]
        );
        assert_eq!(queue.len().unwrap(), 0);
        let calls = sink.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "fs:/a");
        assert_eq!(calls[1].0, "fs:/b");
    }

    #[tokio::test]
    async fn batch_stops_early_on_empty_queue() {
        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("only.png");
        std::fs::write(&p, b"solo").unwrap();
        enqueue_for_existing_file(&queue, "fs:/only", &p);

        let sink = CapturingSink::new();
        let idle = FixedIdle(true);
        let caps = test_caps();
        let cfg = test_cfg();
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> { Ok(Some("BODY".into())) };

        // 5 slots offered, only 1 row: expect Drained then Empty, not 5 calls.
        let outcomes = drain_batch(&queue, &idle, &sink, &caps, &cfg, run_ocr, 5).await;

        assert_eq!(
            outcomes.len(),
            2,
            "batch did not break on Empty: {outcomes:?}"
        );
        assert!(matches!(&outcomes[0], TickOutcome::Drained { doc_id } if doc_id == "fs:/only"));
        assert_eq!(outcomes[1], TickOutcome::Empty);
        assert_eq!(queue.len().unwrap(), 0);
        assert_eq!(sink.calls().len(), 1);
    }

    #[tokio::test]
    async fn batch_stops_early_when_idle_flips_off() {
        // Gate flips idle-off after first completed tick: models desktop regaining focus
        // mid-batch. tick_once polls is_idle twice per row (entry gate + AM-6 post-ocr
        // race check), so we return true for the first 2 polls, then false forever.
        struct FlipIdle {
            polls: std::sync::atomic::AtomicUsize,
        }
        impl IdleGate for FlipIdle {
            fn is_idle(&self) -> bool {
                let n = self
                    .polls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                n < 2
            }
        }

        let queue = mem_queue();
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("first.png");
        let p2 = dir.path().join("second.png");
        std::fs::write(&p1, b"one").unwrap();
        std::fs::write(&p2, b"two").unwrap();
        enqueue_for_existing_file(&queue, "fs:/first", &p1);
        enqueue_for_existing_file(&queue, "fs:/second", &p2);

        let sink = CapturingSink::new();
        let idle = FlipIdle {
            polls: std::sync::atomic::AtomicUsize::new(0),
        };
        let caps = test_caps();
        let cfg = test_cfg();
        let run_ocr = |_p: &Path,
                       _e: &str,
                       _l: &[String],
                       _c: &ExtractorCapabilities,
                       _m: u32,
                       _mp: Option<usize>|
         -> Result<Option<String>> { Ok(Some("BODY".into())) };

        let outcomes = drain_batch(&queue, &idle, &sink, &caps, &cfg, run_ocr, 5).await;

        assert_eq!(
            outcomes.len(),
            2,
            "batch did not break on NoIdle: {outcomes:?}"
        );
        assert!(matches!(&outcomes[0], TickOutcome::Drained { doc_id } if doc_id == "fs:/first"));
        assert_eq!(outcomes[1], TickOutcome::NoIdle);
        assert_eq!(queue.len().unwrap(), 1);
        let remaining = queue.peek_next(10).unwrap().unwrap();
        assert_eq!(remaining.doc_id, "fs:/second");
        assert_eq!(sink.calls().len(), 1);
    }
}
