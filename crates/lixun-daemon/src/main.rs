//! lixund — Lixun daemon: IPC server, indexer, filesystem watcher.

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use bytes::{BufMut, BytesMut};
use chrono::Utc;
use futures::StreamExt;
#[cfg(test)]
use lixun_ipc::PROTOCOL_VERSION_BINARY;
use lixun_ipc::gui::{GuiCommand, GuiResponse};
use lixun_ipc::{
    DaemonInfo, ImpactProfileWire, PROTOCOL_VERSION_LEGACY, Request, Response, SemanticStatus,
    socket_path,
};
use lixun_sources::QueryContext;
use std::os::unix::io::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

mod battery;
mod comparison;
mod frecency;
mod history;
mod query_latch;
mod query_log;
mod sched;
mod source_sync;
mod top_hit;
mod work_sessions;
mod work_store;
use frecency::FrecencyStore;
use lixun_daemon::blocklist::Blocklist;
use lixun_daemon::symlink_alias::SymlinkAliases;
use lixun_extract::ocr_queue::OCR_MAX_ATTEMPTS;
use query_latch::QueryLatchStore;
use query_log::QueryLog;

use lixun_daemon::config;
use lixun_daemon::gui_control::GuiControl;
use lixun_daemon::hotkeys;
use lixun_daemon::index_service::{self, IndexMutationTx, SearchHandle};
use lixun_daemon::indexer;
use lixun_daemon::preview_spawn::PreviewSpawner;
use lixun_daemon::sources_glue::SourcesGlue;

use lixun_indexer::plugin_fs_watcher;
use lixun_indexer::watcher;

use lixun_fusion::HybridSearchHandle;

/// IPC-facing search surface. The daemon wraps the lexical
/// [`SearchHandle`] in [`HybridSearchHandle`] so RRF fusion runs
/// transparently on every query when the registry exposes an ANN
/// handle; otherwise the hybrid handle collapses to a thin
/// pass-through. Both modes expose byte-identical
/// `search` / `search_with_breakdown` / `all_doc_ids` / `has_body`
/// / `get_body` / `hydrate_doc` signatures, so call sites stay
/// uniform (DB-3).
type SearchSurface = HybridSearchHandle;

#[derive(Debug, Clone, Default)]
struct IndexStats {
    last_reindex: Option<chrono::DateTime<Utc>>,
    reindex_in_progress: bool,
    publication_failed: bool,
    reindex_started: Option<chrono::DateTime<Utc>>,
}

/// Startup facts the daemon computes once and serves on every
/// `Request::Status` (O2/O8/F6): which config file is in effect (or
/// why it fell back to defaults), which plugin instances registered,
/// non-fatal startup warnings, and whether semantic search is
/// config-enabled. Plugin names are the generic instance ids from
/// registration — the daemon names no plugin (AGENTS.md §1).
#[derive(Debug, Default)]
struct RuntimeInfo {
    config_path: Option<String>,
    config_error: Option<String>,
    startup_warnings: Vec<String>,
    plugins: Vec<String>,
    semantic_enabled: bool,
}

impl RuntimeInfo {
    /// Wire blocks for `Response::Status`.
    fn status_extras(
        &self,
    ) -> (
        Option<SemanticStatus>,
        Option<lixun_ipc::HotkeyStatus>,
        Option<DaemonInfo>,
    ) {
        let semantic = SemanticStatus {
            enabled: self.semantic_enabled,
            state: lixun_daemon::semantic_supervisor::worker_state(),
        };
        let hotkey = hotkeys::status_snapshot();
        let daemon = DaemonInfo {
            config_path: self.config_path.clone(),
            config_error: self.config_error.clone(),
            plugins: self.plugins.clone(),
            startup_warnings: self.startup_warnings.clone(),
        };
        (Some(semantic), Some(hotkey), Some(daemon))
    }
}

/// Map a transport `Result<GuiResponse>` to the daemon's public
/// `Response::Visibility` wire type. Transport errors and semantic
/// errors both surface as `Response::Error`.
/// Clamp the Stage-2 score multiplier (frecency × latch) so no
/// single hit can accumulate unbounded score growth from long-lived
/// click history or exact-query latch streaks. `cap` is
/// `RankingConfig.total_multiplier_cap` (default 6.0).
fn clamp_stage2_mult(stage2: f32, cap: f32) -> f32 {
    stage2.min(cap)
}

/// Format a single hit's score breakdown as a one-line string for
/// `Response::HitsWithExtras{,V3}.explanations`. Emitted only when
/// the CLI invokes `lixun search --explain` (T6). The format is
/// `score=<final> = tantivy(<t>) × cat(<c>) × prefix(<p>) × acronym(<a>) × recency(<r>) × coord(<co>) × stage2(<s>)`
/// so each multiplier is visible alongside the final ranking score.
fn format_breakdown(b: &lixun_core::ScoreBreakdown, _h: &lixun_core::Hit) -> String {
    format!(
        "score={:.4} = tantivy({:.4}) × cat({:.3}) × exact({:.3}) × prefix({:.3}) × acronym({:.3}) × recency({:.3}) × coord({:.3}) × stage2({:.3})",
        b.final_score,
        b.tantivy,
        b.category_mult,
        b.exact_title_mult,
        b.prefix_mult,
        b.acronym_mult,
        b.recency_mult,
        b.coord_mult,
        b.stage2_clamped,
    )
}

fn plugin_hit_with_breakdown(
    hit: lixun_core::Hit,
) -> (lixun_core::Hit, lixun_core::ScoreBreakdown) {
    let breakdown = lixun_core::ScoreBreakdown {
        tantivy: hit.score,
        category_mult: 1.0,
        exact_title_mult: 1.0,
        prefix_mult: 1.0,
        acronym_mult: 1.0,
        recency_mult: 1.0,
        coord_mult: 1.0,
        frecency_mult: 1.0,
        latch_mult: 1.0,
        stage2_clamped: 1.0,
        lexical_fallback: false,
        final_score: hit.score,
    };
    (hit, breakdown)
}

/// Compare two `ImpactProfile`s and split changed knob names into
/// the hot subset (re-applied immediately) and the cold subset
/// (require daemon restart). The split mirrors plan §5.6: every
/// `daemon_nice` and every `ocr_*` knob is hot; everything else is
/// cold. Returns `(applied_hot, requires_restart)`. Both vectors
/// are empty when the new profile equals the old one.
fn impact_diff_hot_cold(
    old: &lixun_core::ImpactProfile,
    new: &lixun_core::ImpactProfile,
) -> (Vec<String>, Vec<String>) {
    let mut hot = Vec::new();
    let mut cold = Vec::new();
    if old.daemon_nice != new.daemon_nice {
        hot.push("daemon_nice".into());
    }
    if old.ocr_jobs_per_tick != new.ocr_jobs_per_tick {
        hot.push("ocr_jobs_per_tick".into());
    }
    if old.ocr_adaptive_throttle != new.ocr_adaptive_throttle {
        hot.push("ocr_adaptive_throttle".into());
    }
    if old.ocr_nice_level != new.ocr_nice_level {
        hot.push("ocr_nice_level".into());
    }
    if old.ocr_io_class_idle != new.ocr_io_class_idle {
        hot.push("ocr_io_class_idle".into());
    }
    if old.ocr_worker_interval != new.ocr_worker_interval {
        hot.push("ocr_worker_interval".into());
    }
    if old.tokio_worker_threads != new.tokio_worker_threads {
        cold.push("tokio_worker_threads".into());
    }
    if old.onnx_intra_threads != new.onnx_intra_threads {
        cold.push("onnx_intra_threads".into());
    }
    if old.onnx_inter_threads != new.onnx_inter_threads {
        cold.push("onnx_inter_threads".into());
    }
    if old.rayon_threads != new.rayon_threads {
        cold.push("rayon_threads".into());
    }
    if old.tantivy_heap_bytes != new.tantivy_heap_bytes {
        cold.push("tantivy_heap_bytes".into());
    }
    if old.tantivy_num_threads != new.tantivy_num_threads {
        cold.push("tantivy_num_threads".into());
    }
    if old.embed_batch_hint != new.embed_batch_hint {
        cold.push("embed_batch_hint".into());
    }
    if old.embed_concurrency_hint != new.embed_concurrency_hint {
        cold.push("embed_concurrency_hint".into());
    }
    if old.extract_cache_max_bytes != new.extract_cache_max_bytes {
        cold.push("extract_cache_max_bytes".into());
    }
    if old.max_file_size_bytes != new.max_file_size_bytes {
        cold.push("max_file_size_bytes".into());
    }
    if old.gloda_batch_size != new.gloda_batch_size {
        cold.push("gloda_batch_size".into());
    }
    if old.daemon_sched_idle != new.daemon_sched_idle {
        cold.push("daemon_sched_idle".into());
    }
    (hot, cold)
}

fn gui_result_to_response(r: anyhow::Result<GuiResponse>) -> Response {
    match r {
        Ok(GuiResponse::Ok { visible }) => Response::Visibility { visible },
        Ok(GuiResponse::Error(msg)) => Response::Error(format!("gui: {msg}")),
        Err(e) => Response::Error(format!("gui_control: {e}")),
    }
}

fn pid_path() -> std::path::PathBuf {
    let runtime = dirs::runtime_dir().unwrap_or_else(|| {
        std::path::PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))
    });
    runtime.join("lixun.pid")
}

fn try_single_instance() -> Result<std::fs::File> {
    let path = pid_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)?;

    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        anyhow::bail!(
            "another instance of lixund is already running (pid file: {:?})",
            path
        );
    }

    use std::io::Write;
    let _ = file.set_len(0);
    let _ = writeln!(&file, "{}", std::process::id());
    Ok(file)
}

/// Apply proactive decay tuning to the jemalloc allocator backing the
/// daemon. Without this, jemalloc retains freed pages for ten seconds
/// by default; on a long-lived daemon that periodically allocates
/// large transient buffers (zstd compressors, Tantivy merge scratch,
/// search hit Vecs) the resident set drifts upward over time even
/// though the application heap is small. Setting `dirty_decay_ms` and
/// `muzzy_decay_ms` to five seconds and turning on the background
/// purge thread tells jemalloc to return freed pages to the kernel
/// promptly. Mirrors the worker-side B1 wiring so both binaries
/// observe the same allocator policy; failures are downgraded to a
/// warning so the daemon still starts on a build where one of the
/// knobs is unsupported.
#[cfg(target_os = "linux")]
fn tune_jemalloc_decay() {
    use tikv_jemalloc_ctl::raw;

    // SAFETY: these mallctl keys are statically known and have the
    // documented types (bool for the toggle, ssize_t for the decay
    // window, u32 for the metadata_thp mode). The keys are
    // null-terminated and stable across jemalloc 5.x.
    unsafe {
        if let Err(e) = raw::write(b"background_thread\0", true) {
            tracing::warn!(target: "jemalloc", error = ?e, "mallctl background_thread failed");
        }
        if let Err(e) = raw::write::<libc::ssize_t>(b"arenas.dirty_decay_ms\0", 5000) {
            tracing::warn!(target: "jemalloc", error = ?e, "mallctl arenas.dirty_decay_ms failed");
        }
        if let Err(e) = raw::write::<libc::ssize_t>(b"arenas.muzzy_decay_ms\0", 5000) {
            tracing::warn!(target: "jemalloc", error = ?e, "mallctl arenas.muzzy_decay_ms failed");
        }
        // metadata_thp is best-effort; ignore on kernels without
        // transparent huge pages.
        let _ = raw::write::<u32>(b"opt.metadata_thp\0", 2 /* auto */);
    }
    tracing::info!(
        target: "jemalloc",
        "decay tuned (dirty_decay_ms=5000, muzzy_decay_ms=5000, background_thread=on)"
    );
}

#[cfg(not(target_os = "linux"))]
fn tune_jemalloc_decay() {}

fn main() -> Result<()> {
    let env_filter = match std::env::var("RUST_LOG") {
        Ok(raw) if !raw.trim().is_empty() => tracing_subscriber::EnvFilter::new(raw),
        _ => tracing_subscriber::EnvFilter::new("lixun=info"),
    };
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    tracing::info!("lixund starting...");

    tune_jemalloc_decay();

    let _lock = try_single_instance()?;

    let repair = Arc::new(GuiControl::config_repair());
    let config = match config::Config::load() {
        Ok(config) => Some(config),
        Err(error) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(wait_for_valid_config(error, &repair))?,
    };
    let Some(config) = config else { return Ok(()) };
    let initial_profile = config.resolved_profile();
    let profile_swap: Arc<ArcSwap<lixun_core::ImpactProfile>> =
        Arc::new(ArcSwap::from_pointee(initial_profile.clone()));
    let profile = Arc::new(initial_profile);

    sched::apply_profile(&profile);

    tracing::info!(
        "applied impact profile level={:?} tokio_workers={} tantivy_heap_mb={} rayon_threads={}",
        profile.level,
        profile.tokio_worker_threads,
        profile.tantivy_heap_bytes / (1024 * 1024),
        profile.rayon_threads,
    );
    tracing::debug!("impact profile resolved: {:?}", profile);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(profile.tokio_worker_threads.max(1))
        .enable_all()
        .build()?;

    rt.block_on(async_main(config, None, profile, profile_swap, repair))
}

fn bind_control_socket() -> Result<tokio::net::UnixListener> {
    let socket_path = socket_path();
    // Unconditional remove (ignoring NotFound) avoids the TOCTOU window an
    // exists()-then-remove pair would open before binding.
    match std::fs::remove_file(&socket_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    tracing::info!("Listening on {:?}", socket_path);

    let listener = tokio::net::UnixListener::bind(&socket_path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(&socket_path)?;
        let mut perms = metadata.permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&socket_path, perms)?;
    }

    Ok(listener)
}

/// Keep the control socket available without opening the index, starting
/// plugins, or consuming pending OCR work until the policy can be read.
async fn wait_for_valid_config(
    mut error: anyhow::Error,
    gui_control: &Arc<GuiControl>,
) -> Result<Option<config::Config>> {
    let listener = bind_control_socket()?;
    let mut retry = tokio::time::interval(std::time::Duration::from_secs(1));
    let (path, _) = config::Config::user_config_path();
    // Only observe an existing shortcut. Registering a guessed default here
    // could overwrite the user's binding before their config is readable.
    let mut hotkey = hotkeys::listen_for_existing_toggle();
    let gui = gui_control.clone();
    tokio::spawn(async move {
        while hotkey.recv().await.is_some() {
            if let Err(e) = gui.dispatch(GuiCommand::Toggle).await {
                tracing::warn!("Could not show configuration repair window: {e}");
            }
        }
    });
    let mut signals = signal_hook_tokio::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
    ])?;
    tracing::error!("indexing paused: unreadable or invalid configuration");
    loop {
        tokio::select! {
            _ = signals.next() => {
                gui_control.shutdown().await;
                return Ok(None);
            }
            _ = retry.tick() => {
                // Removing the broken file while editing must not broaden the roots.
                match config::Config::read_existing(&path) {
                    Ok(config) => return Ok(Some(config)),
                    Err(cause) => error = cause,
                }
            }
            client = listener.accept() => {
                let (stream, _) = client?;
                let cause = if let Some(e) = error.downcast_ref::<std::io::Error>() {
                    format!("configuration file could not be read ({})", e.kind())
                } else if let Some(e) = error.downcast_ref::<toml::de::Error>() {
                    format!("invalid TOML at byte {}", e.span().map_or(0, |s| s.start))
                } else {
                    "invalid configuration value or exclusion expression".into()
                };
                let gui = gui_control.clone();
                tokio::spawn(async move {
                    let (mut reader, writer) = tokio::io::split(stream);
                    let result = tokio::time::timeout(std::time::Duration::from_secs(2),
                        async { read_request(&mut reader, &mut Vec::new()).await }).await;
                    if let Ok(Ok(Some((version, request)))) = result {
                        let reply = match request {
                            Request::Show => gui_result_to_response(gui.dispatch(GuiCommand::Show).await),
                            Request::Toggle => gui_result_to_response(gui.dispatch(GuiCommand::Toggle).await),
                            Request::Hide => gui_result_to_response(gui.dispatch(GuiCommand::Hide).await),
                            _ => Response::Error(format!("Indexing paused: {cause}")),
                        };
                        let (tx, rx) = mpsc::channel(1);
                        let _ = tx.send(reply).await;
                        drop(tx);
                        let _ = writer_task(writer, rx, version).await;
                    }
                });
            }
        }
    }
}

fn open_ocr_queue(
    config: &config::Config,
    extract_caps: &lixun_extract::ExtractorCapabilities,
) -> Option<Arc<lixun_extract::ocr_queue::OcrQueue>> {
    if config.ocr.enabled && extract_caps.has_tesseract {
        let queue_path = config.state_dir.join("ocr-queue.db");
        match lixun_extract::ocr_queue::OcrQueue::open(queue_path.clone()) {
            Ok(q) => Some(Arc::new(q)),
            Err(e) => {
                tracing::error!(
                    "ocr queue: failed to open at {}: {e:#}; disabling deferred OCR",
                    queue_path.display()
                );
                None
            }
        }
    } else {
        None
    }
}

fn start_battery_watcher(
    config: Arc<config::Config>,
    profile_swap: &Arc<ArcSwap<lixun_core::ImpactProfile>>,
) {
    if config.impact.follow_battery {
        let bw_swap = Arc::clone(profile_swap);
        let on_ac = config.impact.level;
        let on_battery = config.impact.on_battery_level;
        let cpus = num_cpus::get();
        let apply_swap = Arc::clone(profile_swap);
        let hot_apply: battery::HotApplyFn = Arc::new(move |level: lixun_core::SystemImpact| {
            let old = apply_swap.load_full();
            if old.level == level {
                return;
            }
            let new_profile = config.profile_for_level(level);
            let (applied_hot, requires_restart) = impact_diff_hot_cold(old.as_ref(), &new_profile);
            sched::apply_nice_only(new_profile.daemon_nice);
            apply_swap.store(Arc::new(new_profile.clone()));
            tracing::info!(
                "impact level changed (battery): {:?} -> {:?} (hot={} cold={})",
                old.level,
                new_profile.level,
                applied_hot.len(),
                requires_restart.len(),
            );
        });
        tokio::spawn(async move {
            if let Err(e) =
                battery::watch_battery(bw_swap, on_ac, on_battery, cpus, hot_apply).await
            {
                tracing::warn!("battery watcher exited: {e}");
            }
        });
    }
}

async fn async_main(
    config: config::Config,
    config_error: Option<String>,
    profile: Arc<lixun_core::ImpactProfile>,
    profile_swap: Arc<ArcSwap<lixun_core::ImpactProfile>>,
    repair: Arc<GuiControl>,
) -> Result<()> {
    tracing::info!("Config loaded: roots={:?}", config.roots);

    // Arc the config up front; the runtime indexing hooks (extractor
    // caps, OCR enqueue, body checker) live on the daemon-side
    // SourcesGlue, not on the shared schema type.
    let shared_config = Arc::new(config);
    let config = shared_config.as_ref();
    let sources = Arc::new(SourcesGlue::new(Arc::clone(&shared_config)));

    let mut extract_caps = lixun_extract::ExtractorCapabilities::probe(
        std::time::Duration::from_secs(config.extractor_timeout_secs),
    );
    extract_caps.ocr_enabled = config.ocr.enabled;
    if extract_caps.ocr_enabled {
        extract_caps.tesseract_langs =
            resolve_ocr_langs(&config.ocr.languages, &extract_caps.tesseract_langs);
    }
    lixun_extract::init_capabilities(extract_caps.clone());

    // Ensure the state directory exists on disk before any subsystem
    // opens a sqlite file or loads a store under it. The ocr queue
    // below is the first consumer; `FrecencyStore`, `QueryLatchStore`,
    // `QueryLog`, the index dir, and the per-source state subdir all
    // expect this path to exist already. On a fresh install or in an
    // isolated sandbox, `$XDG_STATE_HOME/lixun` may be absent.
    tokio::fs::create_dir_all(&config.state_dir)
        .await
        .with_context(|| format!("creating state_dir {}", config.state_dir.display()))?;

    // Open the deferred-OCR queue eagerly (before the indexer or the
    // watcher boot up) so every FsSource extraction path — full
    // reindex, incremental reindex, watcher refresh — can enqueue
    // into it. If OCR is disabled or tesseract is missing, we leave
    // the enqueue sink unset and the extraction path quietly skips
    // the enqueue step.
    let ocr_queue = open_ocr_queue(config, &extract_caps);

    let extract_caps_arc = Arc::new(extract_caps.clone());
    let _ = sources.extractor_caps.set(Arc::clone(&extract_caps_arc));
    let ocr_enqueue_arc: Option<Arc<dyn lixun_sources::OcrEnqueue>> = ocr_queue
        .as_ref()
        .map(|q| Arc::new(OcrQueueEnqueuer(Arc::clone(q))) as Arc<dyn lixun_sources::OcrEnqueue>);
    if let Some(enq) = &ocr_enqueue_arc {
        let _ = sources.ocr_enqueue.set(Arc::clone(enq));
    }

    // Registry build is split across the writer-service boot so the
    // daemon can install `sources.body_checker` (which wraps the live
    // SearchHandle) BEFORE `FsSource` is constructed. Without this
    // split the fs source would be wired with `body_checker: None`
    // and the DB-16 OCR enqueue short-circuit would never fire.
    //
    // Step 1: register only the config-driven plugin instances so
    // `plugin_fields_by_kind` is populated for the index schema. The
    // builtin `apps` + `fs` sources carry no plugin fields, so
    // deferring their registration does not change the schema.
    let sources_state_dir = config.state_dir.join("sources");
    let mut registry = lixun_indexer::SourceRegistry::new();

    /* The semantic worker is an out-of-process sidecar that loads
    a ~400 MB embedding model at startup. Spawn it only when the
    operator explicitly opted in via `[semantic] enabled = true`;
    the stub plugin factory applies the same gating to its own
    registration, so either both run or neither does. When the
    worker does run, we spawn the supervisor before plugin
    registration so the stub factory finds an installed connection
    at build time. */
    let semantic_enabled =
        lixun_daemon::semantic_supervisor::should_spawn(config.plugin_sections.get("semantic"));
    if semantic_enabled {
        match lixun_daemon::semantic_supervisor::probe_worker_binary() {
            Some(path) => {
                tracing::info!(
                    worker = %path.display(),
                    "semantic worker probed, supervisor starting"
                );
                lixun_daemon::semantic_supervisor::set_worker_state(
                    lixun_ipc::SemanticWorkerState::Starting,
                );
                tokio::spawn(lixun_daemon::semantic_supervisor::supervise(path));
            }
            None => {
                // The operator asked for semantic search; silently
                // degrading to BM25-only at info level hid the
                // problem (F6). State is also served via Status.
                tracing::warn!(
                    "semantic worker binary not found, semantic search degraded to BM25-only \
                     (install lixun-semantic-worker or set LIXUN_SEMANTIC_WORKER)"
                );
                lixun_daemon::semantic_supervisor::set_worker_state(
                    lixun_ipc::SemanticWorkerState::NotFound,
                );
            }
        }
    } else {
        tracing::info!("semantic disabled in config, worker not spawned");
    }

    let mut startup_warnings: Vec<String> = Vec::new();
    register_plugin_sources(
        &mut registry,
        config,
        &sources_state_dir,
        Arc::clone(&profile),
        &mut startup_warnings,
    )?;

    let index_path = config.state_dir.join("index");
    let (index, pending_generation) = lixun_index::LixunIndex::prepare_generation(
        &index_path,
        &registry.plugin_fields_by_kind,
        config.ranking_config(),
    )?;

    let rebuilt_from_scratch = pending_generation.is_some();
    let previous = if let Some(pending) = &pending_generation {
        lixun_index::LixunIndex::previous_reader(
            pending.previous(),
            &registry.plugin_fields_by_kind,
            config.ranking_config(),
        )
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "previous generation could not be opened during rebuild");
            None
        })
    } else {
        None
    };
    let incompatible_generation = previous.is_none()
        && pending_generation
            .as_ref()
            .is_some_and(|p| p.previous().join("meta.json").exists());

    let stats = Arc::new(RwLock::new(IndexStats {
        reindex_in_progress: true,
        reindex_started: Some(Utc::now()),
        ..IndexStats::default()
    }));
    let ocr_worker_stats = Arc::new(lixun_indexer::ocr_tick::OcrWorkerStats::default());
    let state_dir = config.state_dir.clone();
    let watcher_roots = config.roots.clone();
    let watcher_exclude =
        lixun_indexer::sources_api::IndexerSources::build_fs_source(sources.as_ref())?.exclude;
    let watcher_exclude_regex = config.exclude_regex.clone();
    let watcher_max_size = config.max_file_size_mb;

    // Spawn the writer service before finishing source registration
    // so we can wire the SearchHandle-backed HasBody adapter into
    // `config.body_checker` — the builtin `fs` source reads that
    // OnceLock during its own construction.
    let (mutation_tx, search, mut writer_handle) = {
        let broadcasters = registry.broadcasters();
        let multi: std::sync::Arc<dyn lixun_mutation::MutationBroadcaster> =
            if broadcasters.is_empty() {
                std::sync::Arc::new(lixun_mutation::NoopBroadcaster)
            } else {
                std::sync::Arc::new(lixun_mutation::MultiBroadcaster::new(broadcasters))
            };
        index_service::spawn_writer_service_with_broadcaster(
            index,
            multi,
            profile.tantivy_heap_bytes,
            profile.tantivy_num_threads,
        )?
    };

    let body_checker_arc: Arc<dyn lixun_sources::HasBody> =
        Arc::new(SearchHandleBodyChecker::new(search.clone()));
    let _ = sources.body_checker.set(Arc::clone(&body_checker_arc));

    // Step 2: now that `sources.body_checker` is populated, register
    // the builtin apps + fs sources. FsSource picks up the checker
    // via `SourcesGlue::build_fs_source` / `with_body_checker`.
    register_builtin_nonplugin_sources(&mut registry, &sources, &sources_state_dir, &profile)?;

    if let Err(error) = source_sync::restore_times(&registry, &state_dir) {
        tracing::warn!(%error, "Could not restore source sync times");
    }

    // Validate claimed_prefix uniqueness across all registered plugins.
    // Two plugins claiming the same prefix would make exclusive-claim
    // dispatch non-deterministic (first-hit wins, depending on
    // registration order). Fail loudly at startup so the conflict is
    // visible to the operator instead of manifesting as hard-to-debug
    // query-routing bugs at runtime.
    {
        let mut seen: std::collections::HashMap<&'static str, String> =
            std::collections::HashMap::new();
        for entry in &registry.instances {
            if let Some(prefix) = entry.source.claimed_prefix() {
                if let Some(existing) = seen.get(prefix) {
                    anyhow::bail!(
                        "claimed_prefix conflict: `{}` is claimed by both `{}` and `{}`. \
                         Each prefix must be unique across all registered plugins.",
                        prefix,
                        existing,
                        entry.instance_id
                    );
                }
                seen.insert(prefix, entry.instance_id.clone());
            }
        }
    }

    let registry = Arc::new(registry);

    let runtime_info = Arc::new(RuntimeInfo {
        config_path: {
            let (path, exists) = config::Config::user_config_path();
            exists.then(|| path.display().to_string())
        },
        config_error,
        startup_warnings,
        plugins: registry
            .instances
            .iter()
            .map(|e| e.instance_id.clone())
            .collect(),
        semantic_enabled,
    });

    // Build the IPC-facing search surface. When a plugin advertises
    // an ANN handle this becomes a `HybridSearchHandle` running RRF
    // fusion; otherwise it stays a lexical-only pass-through. The
    // host names no plugin (AGENTS.md §1) — `registry.ann_handle()`
    // is a generic capability probe. The indexer + body-checker
    // paths keep using the raw lexical `search` because they need
    // the unfused `SearchHandle` API surface (writer-side hooks,
    // OCR enqueue body lookups), which fusion has nothing to add to.
    let ipc_search: SearchSurface = match registry.ann_handle() {
        Some(ann) => HybridSearchHandle::new(search.clone(), ann, 60.0),
        None => HybridSearchHandle::new_lexical_only(search.clone()),
    };

    registry.install_doc_store(Arc::new(search.clone()) as Arc<dyn lixun_mutation::DocStore>);

    let frecency = FrecencyStore::load(&state_dir)?;
    let frecency = Arc::new(RwLock::new(frecency));

    let query_latch = QueryLatchStore::load(&state_dir)?;
    let query_latch = Arc::new(RwLock::new(query_latch));

    let query_log = QueryLog::load(&state_dir)?;
    let query_log = Arc::new(RwLock::new(query_log));

    let blocklist = Arc::new(RwLock::new(Blocklist::load(&state_dir)));

    let symlink_aliases = Arc::new(SymlinkAliases::load(&state_dir));

    let gui_control = Arc::new(GuiControl::new());
    let preview_spawner = Arc::new(PreviewSpawner::new(Arc::clone(&gui_control)));

    let global_toggle_rx = hotkeys::spawn_global_toggle_listener(
        shared_config.keybindings.global_toggle.clone(),
        state_dir.clone(),
    )
    .await;
    let mut global_toggle_rx = match global_toggle_rx {
        Ok(rx) => Some(rx),
        Err(e) => {
            tracing::warn!("Global shortcut portal unavailable: {}", e);
            None
        }
    };

    let indexer_mutation = mutation_tx.clone();
    let indexer_search = search.clone();
    let indexer_stats = Arc::clone(&stats);
    let indexer_state_dir = state_dir.clone();
    let indexer_sources = Arc::clone(&sources);
    let indexer_registry = Arc::clone(&registry);
    let next_surface = Arc::new(ipc_search);
    let initial_surface = previous.map(|index| {
        Arc::new(HybridSearchHandle::new_lexical_only(
            SearchHandle::previous_generation(index, registry.clone()),
        ))
    });
    let ipc_search = Arc::new(ArcSwap::from(
        initial_surface.unwrap_or_else(|| next_surface.clone()),
    ));
    let publication = ipc_search.clone();
    let indexing = async move {
        run_incremental_indexer(
            indexer_mutation,
            indexer_search,
            indexer_stats,
            indexer_state_dir,
            indexer_sources,
            indexer_registry,
            rebuilt_from_scratch,
        )
        .await?;
        if let Some(pending) = pending_generation {
            tokio::task::spawn_blocking(move || pending.publish()).await??;
            publication.store(next_surface);
        }
        Ok::<(), anyhow::Error>(())
    };
    // The initial scan owns the same manifest and may be publishing a
    // replacement generation. Do not let a user job race that handoff.
    let startup_stats = stats.clone();
    let indexing = async move {
        let result = indexing.await;
        let mut stats = startup_stats.write().await;
        stats.publication_failed = rebuilt_from_scratch && result.is_err();
        stats.reindex_in_progress = false;
        stats.reindex_started = None;
        result
    };
    if incompatible_generation {
        indexing.await?;
    } else {
        tokio::spawn(async move {
            if let Err(e) = indexing.await {
                tracing::error!("Incremental indexer error: {e:#}");
            }
        });
    }

    let watcher_search = search.clone();
    let watcher_mutation = mutation_tx.clone();
    let watcher_caps = Arc::clone(&extract_caps_arc);
    let watcher_enqueue = ocr_enqueue_arc.clone();
    let watcher_body_checker = Some(Arc::clone(&body_checker_arc));
    let watcher_min_image_side_px = shared_config.ocr.min_image_side_px;
    let watcher_alias_noter: Option<Arc<dyn lixun_sources::SymlinkAliasNoter>> =
        Some(Arc::clone(&symlink_aliases) as Arc<dyn lixun_sources::SymlinkAliasNoter>);
    tokio::spawn(async move {
        if let Err(e) = watcher::start(
            watcher_roots,
            watcher_exclude,
            watcher_exclude_regex,
            watcher_max_size,
            watcher_caps,
            watcher_enqueue,
            watcher_body_checker,
            watcher_min_image_side_px,
            watcher_alias_noter,
            watcher_mutation,
            watcher_search,
        )
        .await
        {
            tracing::error!("Watcher error: {}", e);
        }
    });

    let indexer_sink = Arc::new(lixun_indexer::WriterSink::new(mutation_tx.clone()));
    {
        let tick_handles =
            lixun_indexer::tick_scheduler::spawn_all(&registry, indexer_sink.clone());
        tracing::info!(
            "tick scheduler: {} source instance(s) with tick_interval",
            tick_handles.len()
        );
        std::mem::forget(tick_handles);
    }

    spawn_ocr_worker(
        Arc::clone(&shared_config),
        Arc::clone(&stats),
        indexer_sink.clone(),
        extract_caps.clone(),
        ocr_queue.clone(),
        Arc::clone(&ocr_worker_stats),
        Arc::clone(&profile_swap),
    );

    spawn_cache_sweep_worker(Arc::clone(&shared_config), ocr_queue.clone());

    {
        let pfw_registry = Arc::clone(&registry);
        let pfw_sink = indexer_sink.clone();
        tokio::spawn(async move {
            if let Err(e) = plugin_fs_watcher::start(pfw_registry, pfw_sink).await {
                tracing::error!("plugin fs watcher error: {}", e);
            }
        });
    }

    start_battery_watcher(shared_config.clone(), &profile_swap);

    let socket_path = socket_path();
    let listener = bind_control_socket()?;

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);

    let shutdown_tx_signal = shutdown_tx.clone();
    let mut signals = signal_hook_tokio::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
    ])?;
    tokio::spawn(async move {
        if let Some(sig) = signals.next().await {
            tracing::info!("Received signal {}, shutting down...", sig);
            let _ = shutdown_tx_signal.send(()).await;
        }
    });

    let client_services = Arc::new(ClientServices {
        work_lock: Arc::default(),
        search: ipc_search.clone(),
        mutation_tx: mutation_tx.clone(),
        frecency: frecency.clone(),
        query_latch: query_latch.clone(),
        query_log: query_log.clone(),
        history_revision: Arc::new(AtomicU64::new(
            getrandom::u64().map_err(|e| anyhow::anyhow!("initializing history revision: {e}"))?,
        )),
        blocklist: blocklist.clone(),
        stats: stats.clone(),
        gui_control: gui_control.clone(),
        preview_spawner: preview_spawner.clone(),
        config: shared_config.clone(),
        sources: sources.clone(),
        registry: registry.clone(),
        ocr_queue: ocr_queue.clone(),
        ocr_worker_stats: ocr_worker_stats.clone(),
        profile_swap: profile_swap.clone(),
        runtime_info: runtime_info.clone(),
    });
    #[allow(unreachable_code)]
    loop {
        tokio::select! {
            hotkey = async {
                if let Some(rx) = &mut global_toggle_rx {
                    rx.recv().await
                } else {
                    futures::future::pending().await
                }
            } => {
                let Some(()) = hotkey else {
                    tracing::warn!("hotkeys: channel closed, disabling listener");
                    global_toggle_rx = None;
                    continue;
                };
                tracing::info!("hotkey: global toggle activated");
                if let Err(e) = gui_control.dispatch(GuiCommand::Toggle).await {
                    tracing::error!("hotkey: gui_control dispatch failed: {}", e);
                }
            }
            result = listener.accept() => {
                let (stream, _) = match result {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::debug!("Accept error: {}", e);
                        continue;
                    }
                };
                let services = Arc::clone(&client_services);

                tokio::spawn(async move {
                    if let Err(e) = handle_client(stream, services).await {
                        tracing::debug!("Client error: {}", e);
                    }
                });
            }
            _ = shutdown_rx.recv() => {
                tracing::info!("Shutting down gracefully...");
                gui_control.shutdown().await;
                repair.shutdown().await;
                let _ = std::fs::remove_file(&socket_path);

                {
                    let frecency = frecency.read().await;
                    if let Err(e) = frecency.save(&state_dir) {
                        tracing::error!("Failed to save frecency store: {}", e);
                    }
                }

                {
                    let latch = query_latch.read().await;
                    if let Err(e) = latch.save(&state_dir) {
                        tracing::error!("Failed to save query latch store: {}", e);
                    }
                }

                {
                    let log = query_log.read().await;
                    if let Err(e) = log.save(&state_dir) {
                        tracing::error!("Failed to save query log: {}", e);
                    }
                }

                if !stats.read().await.publication_failed
                    && let Err(e) = source_sync::save_times(&registry, &state_dir)
                {
                    tracing::warn!("Could not save source sync times: {e}");
                }
                if let Err(e) = symlink_aliases.save(&state_dir) {
                    tracing::error!("Failed to save symlink alias store: {}", e);
                }

                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    mutation_tx.send(index_service::Mutation::Shutdown),
                )
                .await.context("timed out requesting index writer shutdown")?
                .context("index writer stopped before shutdown")?;

                match tokio::time::timeout(std::time::Duration::from_secs(30), &mut writer_handle).await {
                    Ok(Ok(Ok(()))) => {
                        tracing::info!("shutdown: writer drain complete");
                        break;
                    }
                    Ok(Ok(Err(error))) => return Err(error.context("index writer drain failed")),
                    Ok(Err(e)) => return Err(anyhow::anyhow!("writer join error: {e}")),
                    Err(_) => {
                        tracing::warn!("pending index mutations may not have committed");
                        return Err(anyhow::anyhow!("writer drain timed out after 30s"));
                    }
                }
            }
        }
    }

    #[allow(unreachable_code)]
    Ok(())
}

async fn run_incremental_indexer(
    mutation_tx: IndexMutationTx,
    search: SearchHandle,
    stats: Arc<RwLock<IndexStats>>,
    state_dir: std::path::PathBuf,
    sources: Arc<SourcesGlue>,
    registry: Arc<lixun_indexer::SourceRegistry>,
    rebuilt_from_scratch: bool,
) -> Result<()> {
    let (fs_count, other_count) = indexer::run_incremental(
        &mutation_tx,
        &search,
        sources.as_ref(),
        registry.as_ref(),
        &state_dir,
        rebuilt_from_scratch,
    )
    .await?;
    let total = fs_count + other_count;
    if total > 0 {
        let mut stats_lock = stats.write().await;
        stats_lock.last_reindex = Some(Utc::now());
    }
    Ok(())
}

async fn do_reindex(
    search: &SearchSurface,
    mutation_tx: &IndexMutationTx,
    stats: &Arc<RwLock<IndexStats>>,
    sources: &SourcesGlue,
    registry: &lixun_indexer::SourceRegistry,
    state_dir: &std::path::Path,
    paths: Vec<std::path::PathBuf>,
) -> Result<usize, anyhow::Error> {
    let count = if paths.is_empty() {
        indexer::reindex_full(
            mutation_tx,
            sources,
            registry,
            state_dir,
            search.all_doc_ids().await?,
        )
        .await?
        .total_docs
    } else {
        indexer::reindex_paths(mutation_tx, sources, &paths).await?
    };

    {
        let mut stats_lock = stats.write().await;
        stats_lock.last_reindex = Some(Utc::now());
    }

    tracing::info!("Reindex complete: {} documents processed", count);
    Ok(count)
}

fn collect_watcher_stats() -> lixun_ipc::WatcherStats {
    let (directories, excluded, errors, overflow_events) = watcher::stats();
    lixun_ipc::WatcherStats {
        directories,
        excluded,
        errors,
        overflow_events,
    }
}

fn collect_writer_stats() -> lixun_ipc::WriterStats {
    let (commits, last_commit_latency_ms, generation) = index_service::stats();
    lixun_ipc::WriterStats {
        commits,
        last_commit_latency_ms: last_commit_latency_ms.min(u32::MAX as u64) as u32,
        generation,
    }
}

/// Build the IPC `OcrStats` snapshot for Status responses. Returns
/// `None` when OCR is disabled (no queue allocated) so clients can
/// omit the OCR block entirely without ambiguity.
fn collect_ocr_stats(
    queue: Option<&lixun_extract::ocr_queue::OcrQueue>,
    worker_stats: &lixun_indexer::ocr_tick::OcrWorkerStats,
    max_attempts: u32,
) -> Option<lixun_ipc::OcrStats> {
    let q = queue?;
    let qs = match q.stats(max_attempts) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!("ocr stats unavailable: {:#}", e);
            return None;
        }
    };
    let (drained_total, last_drain_at_raw) = worker_stats.snapshot();
    let last_drain_at = if last_drain_at_raw > 0 {
        Some(last_drain_at_raw)
    } else {
        None
    };
    Some(lixun_ipc::OcrStats {
        queue_total: qs.total,
        queue_pending: qs.pending,
        queue_failed: qs.failed,
        drained_total,
        last_drain_at,
    })
}

fn collect_memory_stats() -> lixun_ipc::MemoryStats {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return lixun_ipc::MemoryStats::default();
    };
    let mut m = lixun_ipc::MemoryStats::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(kb_str) = rest.split_whitespace().next() else {
            continue;
        };
        let Ok(kb) = kb_str.parse::<u64>() else {
            continue;
        };
        let bytes = kb.saturating_mul(1024);
        match key {
            "VmRSS" => m.rss_bytes = bytes,
            "VmPeak" => m.vm_peak_bytes = bytes,
            "VmSize" => m.vm_size_bytes = bytes,
            "VmSwap" => m.vm_swap_bytes = bytes,
            _ => {}
        }
    }
    m
}

#[derive(Clone)]
struct SearchSlot {
    generation: u64,
    epoch: u64,
    cancel: CancellationToken,
}

struct ConnectionState {
    active_search_slot: Arc<tokio::sync::Mutex<Option<SearchSlot>>>,
    next_search_generation: std::sync::atomic::AtomicU64,
}

impl ConnectionState {
    fn new() -> Self {
        Self {
            active_search_slot: Arc::new(tokio::sync::Mutex::new(None)),
            next_search_generation: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

const PLUGIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(50);

#[allow(clippy::too_many_arguments)]
async fn process_search_chunk(
    category: Option<lixun_core::Category>,
    limit: u32,
    mut pairs: Vec<(lixun_core::Hit, lixun_core::ScoreBreakdown)>,
    phase: lixun_fusion::Phase,
    explain: bool,
    cancel: &CancellationToken,
    q: &str,
    frecency: &Arc<RwLock<FrecencyStore>>,
    query_latch: &Arc<RwLock<QueryLatchStore>>,
    blocklist: &Arc<RwLock<Blocklist>>,
    config: &Arc<config::Config>,
    registry: &Arc<lixun_indexer::SourceRegistry>,
) -> anyhow::Result<(
    Vec<lixun_core::Hit>,
    Option<lixun_core::Calculation>,
    Option<lixun_core::DocId>,
    Vec<String>,
    bool,
)> {
    let now = chrono::Utc::now().timestamp();

    // Hidden lexical hits must not influence the score scale for plugins.
    // Release the read lock before running any slow source.
    {
        let hidden = blocklist.read().await;
        if !hidden.is_empty() {
            pairs.retain(|(hit, _)| !hidden.contains(&hit.id.0));
        }
    }

    let claiming_entry = if phase == lixun_fusion::Phase::Final {
        registry.instances.iter().find(|e| e.source.claims_query(q))
    } else {
        None
    };

    if let Some(claimer) = claiming_entry {
        pairs.clear();

        let plugin = claimer.source.clone();
        let q_str = q.to_string();
        let instance_id = claimer.instance_id.clone();
        let state_dir = claimer.state_dir.clone();
        let cancel_probe = cancel.clone();

        let plugin_hits = tokio::task::spawn_blocking(move || {
            // Superseded before the blocking pool even scheduled us:
            // skip the plugin call instead of burning a worker.
            if cancel_probe.is_cancelled() {
                return Vec::new();
            }
            let is_cancelled = move || cancel_probe.is_cancelled();
            let ctx = QueryContext {
                instance_id: &instance_id,
                state_dir: &state_dir,
                cancel: Some(&is_cancelled),
            };
            plugin.on_query(&q_str, &ctx)
        })
        .await
        .context("query source failed")?;

        pairs.extend(plugin_hits.into_iter().map(plugin_hit_with_breakdown));
    } else {
        {
            let frecency_store = frecency.read().await;
            let latch_store = query_latch.read().await;
            let alpha = config.ranking_frecency_alpha;
            let w = config.ranking_latch_weight;
            let cap = config.ranking_latch_cap;
            let total_cap = config.ranking_total_multiplier_cap;
            for (hit, b) in &mut pairs {
                let frec = frecency_store.mult(&hit.id.0, now, alpha);
                let lat = latch_store.mult(q, &hit.id.0, now, w, cap);
                let stage2 = frec * lat;
                let clamped = clamp_stage2_mult(stage2, total_cap);
                hit.score *= clamped;
                if explain {
                    b.frecency_mult = frec;
                    b.latch_mult = lat;
                    b.stage2_clamped = clamped;
                    b.final_score = hit.score;
                }
            }
        }

        if phase == lixun_fusion::Phase::Final {
            append_plugin_hits(&mut pairs, registry, q, cancel).await;
        }
    }

    let claimed = claiming_entry.is_some();
    if phase == lixun_fusion::Phase::Final {
        let hidden = blocklist.read().await;
        pairs.retain(|(hit, _)| !hidden.contains(&hit.id.0));
    }
    if let Some(category) = category
        && !claimed
    {
        // Lexical and semantic candidates are already scoped. Plugins may add
        // other categories during fan-out.
        pairs.retain(|(hit, _)| hit.category == category);
    }
    pairs.sort_by(lixun_core::compare_ranked_hits);
    pairs.truncate(limit as usize);

    let mut hits = Vec::with_capacity(pairs.len());
    let mut explanations = Vec::new();
    for (mut hit, breakdown) in pairs {
        if !hit.source_instance.is_empty()
            && let Some(menu) = registry.row_menu_for(&hit.source_instance)
        {
            hit.row_menu = menu;
        }
        if explain {
            explanations.push(format_breakdown(&breakdown, &hit));
        }
        hits.push(hit);
    }
    let top_hit_id = if phase == lixun_fusion::Phase::Final {
        let frecency_store = frecency.read().await;
        let latch_store = query_latch.read().await;
        let decision = top_hit::select_top_hit(
            q,
            &hits,
            &frecency_store,
            &latch_store,
            now,
            config.ranking_top_hit_min_confidence,
            config.ranking_top_hit_min_margin,
            config.ranking_strong_latch_threshold,
        );
        tracing::debug!(
            confidence = decision.confidence,
            margin = decision.margin,
            prefix_match = decision.prefix_match,
            acronym_match = decision.acronym_match,
            has_strong_latch = decision.has_strong_latch,
            dominance = decision.dominance,
            "top_hit selection"
        );
        decision.id
    } else {
        None
    };

    let calculation: Option<lixun_core::Calculation> = None;
    Ok((hits, calculation, top_hit_id, explanations, claimed))
}

/// Absolute ceiling on any daemon-side fetch, matching the upper
/// bound of the `[core] max_results` validation range. The "Show
/// more results" escape hatch (R7) may legitimately ask for more
/// than `max_results`, so the per-request cap is
/// `max_results × 4` bounded by this constant — still bounded for a
/// hostile client, but no longer a hard wall at the default page
/// size.
const ABSOLUTE_RESULT_CEILING: u32 = 1000;

#[allow(clippy::too_many_arguments)]
async fn handle_search(
    cancel: CancellationToken,
    write_tx: mpsc::Sender<Response>,
    epoch: u64,
    q: String,
    limit: u32,
    explain: bool,
    category: Option<lixun_core::Category>,
    fusion: Arc<SearchSurface>,
    frecency: Arc<RwLock<FrecencyStore>>,
    query_latch: Arc<RwLock<QueryLatchStore>>,
    blocklist: Arc<RwLock<Blocklist>>,
    config: Arc<config::Config>,
    registry: Arc<lixun_indexer::SourceRegistry>,
) -> anyhow::Result<Response> {
    // The client-supplied limit is untrusted; cap it by the
    // config-validated ceiling (×4 for the R7 "Show more" step)
    // bounded by the absolute ceiling. The ceiling can never fall
    // below 1 (max_results is validated into 1..=1000), so the
    // clamp bounds are always ordered.
    let ceiling = config
        .max_results
        .saturating_mul(4)
        .clamp(1, ABSOLUTE_RESULT_CEILING);
    let limit = limit.clamp(1, ceiling);
    let hidden = blocklist.read().await.snapshot();
    // Category pages keep additional candidates for stage-2 reranking.
    let fetch_limit = if category.is_some() {
        limit.saturating_mul(4).min(ABSOLUTE_RESULT_CEILING)
    } else {
        limit
    };
    let query_obj = lixun_core::Query {
        text: q.clone(),
        limit: fetch_limit,
    };

    let mut rx = fusion
        .search_streaming_visible(&query_obj, category, hidden, cancel.clone())
        .await?;

    while let Some(chunk) = rx.recv().await {
        let (processed_hits, calculation, top_hit_id, explanations, claimed) =
            process_search_chunk(
                category,
                limit,
                chunk.hits,
                chunk.phase,
                explain,
                &cancel,
                &q,
                &frecency,
                &query_latch,
                &blocklist,
                &config,
                &registry,
            )
            .await?;

        let phase = match chunk.phase {
            lixun_fusion::Phase::Initial => lixun_ipc::Phase::Initial,
            lixun_fusion::Phase::Final => lixun_ipc::Phase::Final,
        };

        let resp = Response::SearchChunk {
            epoch,
            phase,
            hits: processed_hits,
            calculation,
            top_hit: top_hit_id,
            explanations,
            claimed,
        };

        if phase == lixun_ipc::Phase::Final {
            return Ok(resp);
        }
        write_tx.send(resp).await.context("client disconnected")?;
    }
    anyhow::bail!("search stream closed before its final result")
}

/// The owner of a query sends exactly one terminal frame. A newer search
/// takes ownership of the slot and sends Cancelled for the preceding epoch.
async fn finish_search(
    search: impl Future<Output = anyhow::Result<Response>>,
    current: SearchSlot,
    active: Arc<tokio::sync::Mutex<Option<SearchSlot>>>,
    tx: mpsc::Sender<Response>,
    timeout: std::time::Duration,
) -> Result<()> {
    use futures::FutureExt;

    let guarded = std::panic::AssertUnwindSafe(search).catch_unwind();
    let outcome = tokio::select! {
        biased;
        _ = current.cancel.cancelled() => return Ok(()),
        result = tokio::time::timeout(timeout, guarded) => result,
    };
    let response = match outcome {
        Ok(Ok(Ok(response))) => response,
        Ok(Ok(Err(error))) => {
            tracing::warn!(%error, "search failed");
            Response::search_error(current.epoch, "search failed")
        }
        Ok(Err(_)) => Response::search_error(current.epoch, "search task failed"),
        Err(_) => Response::search_error(current.epoch, "search timed out"),
    };
    // Stop workers that might still be waiting for a slow source.
    current.cancel.cancel();
    let permit = tx.reserve().await.context("client disconnected")?;
    let mut slot = active.lock().await;
    if slot
        .as_ref()
        .is_some_and(|s| s.generation == current.generation)
    {
        slot.take();
        permit.send(response);
    }
    Ok(())
}

fn encode_reply(version: u16, response: &Response, max_payload: usize) -> Result<Option<Vec<u8>>> {
    let failure = match lixun_ipc::encode_response_for_version(version, response) {
        Ok(bytes) if bytes.len() <= max_payload => return Ok(Some(bytes)),
        Ok(_) => anyhow::anyhow!("response exceeds maximum frame size"),
        Err(error) => error.into(),
    };
    let Response::SearchChunk { epoch, phase, .. } = response else {
        return Err(failure);
    };
    // A provisional page may be omitted. If the authoritative page cannot
    // be sent, fail just its epoch and keep the connection usable.
    if *phase == lixun_ipc::Phase::Initial {
        return Ok(None);
    }
    tracing::warn!(%failure, "cannot send search results");
    let error =
        Response::search_error(*epoch, "could not encode search results within frame limit");
    let bytes = lixun_ipc::encode_response_for_version(version, &error)?;
    anyhow::ensure!(
        bytes.len() <= max_payload,
        "search error exceeds frame limit"
    );
    Ok(Some(bytes))
}

async fn writer_task(
    mut stream_write: tokio::io::WriteHalf<tokio::net::UnixStream>,
    mut rx: mpsc::Receiver<Response>,
    negotiated_version: u16,
) -> anyhow::Result<()> {
    while let Some(resp) = rx.recv().await {
        let Some(payload) = encode_reply(negotiated_version, &resp, lixun_ipc::MAX_FRAME_LEN - 2)?
        else {
            continue;
        };
        let total_len = (2 + payload.len()) as u32;
        let mut out = BytesMut::with_capacity(4 + total_len as usize);
        out.put_u32(total_len);
        out.put_u16(negotiated_version);
        out.put_slice(&payload);
        stream_write.write_all(&out).await?;
    }
    Ok(())
}

// A search may finish between any two bytes. The connection owns every
// byte already consumed so dropping read_request in select! loses nothing.
async fn fill_frame(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    end: usize,
) -> std::io::Result<bool> {
    while buf.len() < end {
        let remaining = (end - buf.len()) as u64;
        if (&mut *reader).take(remaining).read_buf(buf).await? == 0 {
            if buf.is_empty() {
                return Ok(false);
            }
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(true)
}

async fn read_request(
    stream_read: &mut (impl tokio::io::AsyncRead + Unpin),
    frame_buf: &mut Vec<u8>,
) -> anyhow::Result<Option<(u16, Request)>> {
    if !fill_frame(stream_read, frame_buf, 4).await? {
        return Ok(None);
    }
    let frame_len = u32::from_be_bytes(frame_buf[..4].try_into()?) as usize;
    if frame_len < 2 {
        anyhow::bail!("frame too short for version");
    }
    if frame_len > lixun_ipc::MAX_FRAME_LEN {
        anyhow::bail!(
            "frame length {} exceeds maximum {}",
            frame_len,
            lixun_ipc::MAX_FRAME_LEN
        );
    }
    fill_frame(stream_read, frame_buf, 6).await?;
    let version = u16::from_be_bytes(frame_buf[4..6].try_into()?);
    if !(PROTOCOL_VERSION_LEGACY..=lixun_ipc::PROTOCOL_VERSION_NAMED).contains(&version) {
        return Err(lixun_ipc::DecodeError::UnsupportedVersion(version).into());
    }
    fill_frame(stream_read, frame_buf, frame_len + 4).await?;
    let parsed = lixun_ipc::decode_request(version, &frame_buf[6..])?;
    frame_buf.clear();
    Ok(Some((version, parsed)))
}

struct ClientServices {
    work_lock: Arc<tokio::sync::Mutex<()>>,
    search: Arc<ArcSwap<SearchSurface>>,
    mutation_tx: IndexMutationTx,
    frecency: Arc<RwLock<FrecencyStore>>,
    query_latch: Arc<RwLock<QueryLatchStore>>,
    query_log: Arc<RwLock<QueryLog>>,
    history_revision: Arc<AtomicU64>,
    blocklist: Arc<RwLock<Blocklist>>,
    stats: Arc<RwLock<IndexStats>>,
    gui_control: Arc<GuiControl>,
    preview_spawner: Arc<PreviewSpawner>,
    config: Arc<config::Config>,
    sources: Arc<SourcesGlue>,
    registry: Arc<lixun_indexer::SourceRegistry>,
    ocr_queue: Option<Arc<lixun_extract::ocr_queue::OcrQueue>>,
    ocr_worker_stats: Arc<lixun_indexer::ocr_tick::OcrWorkerStats>,
    profile_swap: Arc<ArcSwap<lixun_core::ImpactProfile>>,
    runtime_info: Arc<RuntimeInfo>,
}

impl ClientServices {
    async fn document_visibility(&self) -> impl Fn(&str, &str) -> bool + Send + 'static + use<> {
        let hidden = self.blocklist.read().await.snapshot();
        let registry = Arc::clone(&self.registry);
        move |id, instance| {
            !hidden.contains(id)
                && !registry.private_doc(id)
                && registry
                    .instances
                    .iter()
                    .any(|entry| entry.instance_id == instance)
        }
    }

    async fn related(
        &self,
        fusion: &SearchSurface,
        doc_id: String,
        other_id: Option<String>,
    ) -> Response {
        use lixun_index::RelatedResult;
        let result = fusion
            .related(doc_id, other_id, self.document_visibility().await)
            .await;
        match result {
            Ok(RelatedResult::Items { items, truncated }) => Response::Related { items, truncated },
            Ok(RelatedResult::Comparison { left, right }) => {
                tokio::task::spawn_blocking(move || comparison::compare(&left, &right))
                    .await
                    .unwrap_or_else(|_| Response::Error("Text comparison failed".into()))
            }
            Err(err) => Response::Error(err.to_string()),
        }
    }

    async fn dispatch(
        &self,
        req: Request,
        conn_state: &ConnectionState,
        write_tx: &mpsc::Sender<Response>,
        search_tasks: &mut tokio::task::JoinSet<anyhow::Result<()>>,
    ) -> Option<Response> {
        let fusion = self.search.load_full();
        Some(match req {
            Request::Search {
                q,
                limit,
                explain,
                epoch,
                category,
            } => {
                let generation = conn_state
                    .next_search_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let cancel = CancellationToken::new();
                let current = SearchSlot {
                    generation,
                    epoch,
                    cancel: cancel.clone(),
                };
                // Never wait for writer capacity while holding the slot. A
                // completed search may already have reserved the last permit.
                let previous = conn_state
                    .active_search_slot
                    .lock()
                    .await
                    .replace(current.clone());
                if let Some(prev) = previous {
                    prev.cancel.cancel();
                    let _ = write_tx
                        .send(Response::Cancelled { epoch: prev.epoch })
                        .await;
                }

                let write_tx_c = write_tx.clone();
                let fusion_c = Arc::clone(&fusion);
                let frecency_c = Arc::clone(&self.frecency);
                let query_latch_c = Arc::clone(&self.query_latch);
                let blocklist_c = Arc::clone(&self.blocklist);
                let config_c = Arc::clone(&self.config);
                let registry_c = Arc::clone(&self.registry);
                let active_slot_c = Arc::clone(&conn_state.active_search_slot);

                let search = handle_search(
                    cancel,
                    write_tx_c,
                    epoch,
                    q,
                    limit,
                    explain,
                    category,
                    fusion_c,
                    frecency_c,
                    query_latch_c,
                    blocklist_c,
                    config_c,
                    registry_c,
                );
                search_tasks.spawn(finish_search(
                    search,
                    current,
                    active_slot_c,
                    write_tx.clone(),
                    lixun_ipc::SEARCH_TIMEOUT,
                ));
                return None;
            }
            Request::Toggle => {
                gui_result_to_response(self.gui_control.dispatch(GuiCommand::Toggle).await)
            }
            Request::Show => {
                gui_result_to_response(self.gui_control.dispatch(GuiCommand::Show).await)
            }
            Request::Hide => {
                gui_result_to_response(self.gui_control.dispatch(GuiCommand::Hide).await)
            }
            Request::Reindex { paths } => self.start_reindex(&fusion, paths).await,
            Request::Status => self.status_response(&fusion).await,
            Request::SourceStatuses => Response::SourceStatuses {
                sources: self.registry.statuses(),
            },
            Request::SyncSource { instance_id } => self.sync_source(&instance_id).await,
            Request::WorkSessions { command } => self.work_sessions(&fusion, command).await,
            Request::Related { doc_id } => self.related(&fusion, doc_id, None).await,
            Request::CompareRelated { doc_id, other_id } => {
                self.related(&fusion, doc_id, Some(other_id)).await
            }
            Request::CleanPrivateHistory { apply } => self.clean_private_history(apply).await,
            Request::PreviewHistory { period } => self.edit_history(period, None).await,
            Request::ForgetHistory { preview } => {
                self.edit_history(preview.period, Some(preview)).await
            }
            Request::RecordSelection { doc_id, query } => {
                self.record_selection(&doc_id, &query, true).await;
                Response::Ok
            }
            Request::RecordClick { doc_id } => {
                if !self.registry.private_doc(&doc_id) {
                    let mut frec = self.frecency.write().await;
                    frec.record_click(&doc_id, chrono::Utc::now().timestamp());
                    self.history_changed();
                }
                Response::Ok
            }
            Request::RecordQuery { q } => {
                let excluded = self.registry.private_query(&q);
                if !excluded {
                    let mut log = self.query_log.write().await;
                    log.record_query(&q);
                    self.history_changed();
                }
                Response::Ok
            }
            Request::RecordQueryClick { doc_id, query } => {
                self.record_selection(&doc_id, &query, false).await;
                Response::Ok
            }
            Request::SearchHistory { limit } => {
                let log = self.query_log.read().await;
                Response::Queries(log.recent(limit as usize))
            }
            request @ (Request::Preview { .. }
            | Request::PreviewFragment { .. }
            | Request::PreviewLocation { .. }) => {
                let (hit, monitor, fragment) = match request {
                    Request::Preview { hit, monitor } => (hit, monitor, None),
                    Request::PreviewFragment {
                        hit,
                        monitor,
                        fragment,
                    } => (
                        hit,
                        monitor,
                        Some(lixun_core::fragment::TextFragment {
                            quote: fragment.quote,
                            locator: None,
                        }),
                    ),
                    Request::PreviewLocation {
                        hit,
                        monitor,
                        fragment,
                    } => (hit, monitor, Some(fragment)),
                    _ => unreachable!(),
                };
                match self.preview_spawner.dispatch(*hit, monitor, fragment).await {
                    Ok(()) => Response::Ok,
                    Err(e) => {
                        tracing::error!("preview_spawn: dispatch failed: {}", e);
                        Response::Error(format!("preview dispatch failed: {}", e))
                    }
                }
            }
            Request::PreviewHide => match self.preview_spawner.hide().await {
                Ok(()) => Response::Ok,
                Err(e) => {
                    tracing::error!("preview_spawn: hide failed: {}", e);
                    Response::Error(format!("preview hide failed: {}", e))
                }
            },
            Request::PreviewSetParent { handle } => {
                self.preview_spawner.set_parent(handle).await;
                Response::Ok
            }
            Request::PreviewClearParent => {
                self.preview_spawner.clear_parent().await;
                Response::Ok
            }
            Request::LauncherGeometry {
                monitor,
                x,
                y,
                w,
                h,
            } => {
                tracing::debug!(
                    "daemon: received LauncherGeometry monitor={} x={} y={} w={} h={}",
                    monitor,
                    x,
                    y,
                    w,
                    h
                );
                self.preview_spawner
                    .set_launcher_geometry(monitor, x, y, w, h)
                    .await;
                Response::Ok
            }
            Request::EnumeratePlugins => Response::PluginManifest(self.registry.cli_manifest()),
            Request::Capabilities => {
                let ids = self
                    .registry
                    .instances
                    .iter()
                    .filter(|entry| entry.source.relative_date_caption())
                    .map(|entry| entry.instance_id.clone())
                    .collect();
                Response::Capabilities {
                    versions: lixun_ipc::SUPPORTED_VERSIONS.to_vec(),
                    relative_date_sources: ids,
                    record_selection: true,
                }
            }
            Request::ClaimedPrefixes => {
                let prefixes: Vec<String> = self
                    .registry
                    .instances
                    .iter()
                    .filter_map(|e| e.source.claimed_prefix().map(|s| s.to_string()))
                    .collect();
                Response::ClaimedPrefixes(prefixes)
            }
            Request::Recents { limit } => self.recent_hits(&fusion, limit).await,
            Request::PreviewScroll { down, pages } => {
                self.preview_spawner.scroll(down, pages).await;
                Response::Ok
            }
            Request::SetDocHidden { doc_id, hidden } => {
                // Persist immediately: hides are rare, explicit user
                // actions and must survive a crash (unlike the
                // shutdown-saved frecency/latch stores).
                let result = {
                    let mut list = self.blocklist.write().await;
                    let mut updated = list.clone();
                    if updated.set_hidden(&doc_id, hidden) {
                        updated
                            .save(&self.config.state_dir)
                            .map(|()| *list = updated)
                    } else {
                        Ok(())
                    }
                };
                result.map_or_else(
                    |e| Response::Error(format!("could not save visibility: {e}")),
                    |()| Response::Ok,
                )
            }
            Request::ResetDocRanking { doc_id } => self.reset_doc_ranking(doc_id).await,
            Request::ListHiddenDocs => {
                let ids = self.blocklist.read().await.list();
                Response::HiddenDocs(ids)
            }
            Request::PluginCommand { verb_path, args } => {
                match self.registry.cli_invoke(&verb_path, &args).await {
                    Ok(value) => Response::PluginResult(value),
                    Err(e) => Response::PluginError(format!("{e:#}")),
                }
            }
            Request::ImpactGet | Request::ImpactExplain => {
                let p = self.profile_swap.load_full();
                Response::ImpactSnapshot {
                    level: p.level,
                    profile: ImpactProfileWire::from(p.as_ref()),
                    applied_hot: Vec::new(),
                    requires_restart: Vec::new(),
                    persisted: false,
                }
            }
            Request::ImpactSet { level, persist } => self.set_impact(level, persist),
        })
    }

    async fn start_reindex(
        &self,
        fusion: &Arc<SearchSurface>,
        paths: Vec<std::path::PathBuf>,
    ) -> Response {
        let already_running = {
            let mut s = self.stats.write().await;
            if s.publication_failed {
                return Response::Error(source_sync::PUBLICATION_ERROR.into());
            }
            if self
                .registry
                .instances
                .iter()
                .any(|inst| inst.activity.manual_pending())
            {
                return Response::Error("A source sync is pending. Retry when it finishes.".into());
            }
            if s.reindex_in_progress {
                true
            } else {
                s.reindex_in_progress = true;
                s.reindex_started = Some(Utc::now());
                false
            }
        };
        if already_running {
            let s = self.stats.read().await;
            let started = s
                .reindex_started
                .map(|t| t.to_rfc3339())
                .unwrap_or_else(|| "unknown".into());
            Response::Error(format!("Reindex already in progress (started {})", started))
        } else {
            let search_for_task = self.search.load_full();
            let stats_for_task = Arc::clone(&self.stats);
            let mutation_tx_for_task = self.mutation_tx.clone();
            let sources_for_task = Arc::clone(&self.sources);
            let registry_for_task = Arc::clone(&self.registry);
            let state_dir_for_task = self.config.state_dir.clone();
            tokio::spawn(async move {
                let result = do_reindex(
                    &search_for_task,
                    &mutation_tx_for_task,
                    &stats_for_task,
                    &sources_for_task,
                    registry_for_task.as_ref(),
                    &state_dir_for_task,
                    paths,
                )
                .await;
                let mut s = stats_for_task.write().await;
                s.reindex_in_progress = false;
                s.reindex_started = None;
                match result {
                    Ok(count) => {
                        tracing::info!("Background reindex complete: {} docs", count);
                    }
                    Err(e) => {
                        tracing::error!("Background reindex failed: {}", e);
                    }
                }
            });
            self.status_response(fusion).await
        }
    }

    async fn status_response(&self, fusion: &SearchSurface) -> Response {
        let s = self.stats.read().await;
        let (semantic, hotkey, daemon) = self.runtime_info.status_extras();
        Response::Status {
            indexed_docs: fusion.document_count(),
            last_reindex: s.last_reindex,
            errors: 0,
            watcher: Some(collect_watcher_stats()),
            writer: Some(collect_writer_stats()),
            memory: Some(collect_memory_stats()),
            reindex_in_progress: s.reindex_in_progress,
            reindex_started: s.reindex_started,
            ocr: collect_ocr_stats(
                self.ocr_queue.as_deref(),
                &self.ocr_worker_stats,
                OCR_MAX_ATTEMPTS,
            ),
            semantic,
            hotkey,
            daemon,
        }
    }

    async fn clean_private_history(&self, apply: bool) -> Response {
        let exclude_query = |q: &str| self.registry.private_query(q);
        let exclude_doc = |id: &str| self.registry.private_doc(id);
        let mut frec = self.frecency.write().await;
        let mut latch = self.query_latch.write().await;
        let mut log = self.query_log.write().await;
        if apply {
            self.history_changed();
        }
        let result = (|| -> Result<Response> {
            let mut next = frec.clone();
            let clicks = next.remove_excluded(exclude_doc);
            if apply && clicks > 0 {
                next.save(&self.config.state_dir)?;
                *frec = next;
            }
            let mut next = latch.clone();
            let associations = next.remove_excluded(exclude_query, exclude_doc);
            if apply && associations > 0 {
                next.save(&self.config.state_dir)?;
                *latch = next;
            }
            let mut next = log.clone();
            let queries = next.remove_excluded(exclude_query);
            if apply && queries > 0 {
                next.save(&self.config.state_dir)?;
                *log = next;
            }
            Ok(Response::PrivateHistory {
                queries,
                clicks,
                associations,
            })
        })();
        drop(log);
        drop(latch);
        drop(frec);
        result.unwrap_or_else(|e| Response::Error(format!("history cleanup failed: {e}")))
    }

    async fn recent_hits(&self, fusion: &SearchSurface, limit: u32) -> Response {
        // Empty-launcher "Recent" section (O4): rank the
        // frecency store, then hydrate the ids back into
        // presentable Hits. Over-fetch 2x because deleted
        // docs no longer hydrate; hydration preserves input
        // order so the frecency ranking survives.
        let limit = limit.min(self.config.max_results) as usize;
        let now = chrono::Utc::now().timestamp();
        let hidden = self.blocklist.read().await.snapshot();
        let fetch = limit.saturating_mul(2);
        let mut ids = {
            let frec = self.frecency.read().await;
            frec.top_docs(now, fetch.saturating_add(hidden.len()))
        };
        // User-hidden docs never come back as Recents (C2).
        ids.retain(|id| !hidden.contains(id));
        ids.truncate(fetch);
        let mut hits: Vec<lixun_core::Hit> = match fusion.hydrate_docs(ids).await {
            Ok(pairs) => pairs.into_iter().map(|(h, _)| h).collect(),
            Err(e) => {
                tracing::debug!("recents: hydrate failed: {:#}", e);
                Vec::new()
            }
        };
        hits.truncate(limit);
        for hit in hits.iter_mut() {
            if hit.source_instance.is_empty() {
                continue;
            }
            if let Some(menu) = self.registry.row_menu_for(&hit.source_instance) {
                hit.row_menu = menu;
            }
        }
        Response::Recents { hits }
    }

    async fn reset_doc_ranking(&self, doc_id: String) -> Response {
        let mut frec = self.frecency.write().await;
        let mut latch = self.query_latch.write().await;
        self.history_changed();
        let result = (|| -> Result<()> {
            let mut next_frec = frec.clone();
            if next_frec.remove_doc(&doc_id) {
                next_frec.save(&self.config.state_dir)?;
                *frec = next_frec;
            }
            let mut next_latch = latch.clone();
            if next_latch.remove_doc(&doc_id) {
                next_latch.save(&self.config.state_dir)?;
                *latch = next_latch;
            }
            Ok(())
        })();
        drop(latch);
        drop(frec);
        result.map_or_else(
            |e| Response::Error(format!("could not reset ranking: {e}")),
            |()| Response::Ok,
        )
    }

    fn set_impact(&self, level: lixun_core::SystemImpact, persist: bool) -> Response {
        let old = self.profile_swap.load_full();
        let new_profile = self.config.profile_for_level(level);
        let (applied_hot, requires_restart) = impact_diff_hot_cold(old.as_ref(), &new_profile);
        sched::apply_nice_only(new_profile.daemon_nice);
        self.profile_swap.store(Arc::new(new_profile.clone()));
        let persist_outcome: Result<bool, String> = if persist {
            match config::Config::persist_impact_level(level) {
                Ok(path) => {
                    tracing::info!("impact: persisted level={} to {}", level, path.display());
                    Ok(true)
                }
                Err(e) => {
                    tracing::error!("impact: persist failed: {e:#}");
                    Err(format!("persist failed: {e}"))
                }
            }
        } else {
            Ok(false)
        };
        tracing::info!(
            "impact level changed: {:?} -> {:?} (hot={} cold={})",
            old.level,
            new_profile.level,
            applied_hot.len(),
            requires_restart.len(),
        );
        match persist_outcome {
            Ok(persisted) => Response::ImpactSnapshot {
                level: new_profile.level,
                profile: ImpactProfileWire::from(&new_profile),
                applied_hot,
                requires_restart,
                persisted,
            },
            Err(msg) => Response::Error(msg),
        }
    }
}

async fn handle_client(
    stream: tokio::net::UnixStream,
    services: Arc<ClientServices>,
) -> anyhow::Result<()> {
    let (mut stream_read, stream_write) = tokio::io::split(stream);

    let mut frame_buf: Vec<u8> = Vec::new();

    let (negotiated_version, first_req) = match read_request(&mut stream_read, &mut frame_buf).await
    {
        Ok(Some(pair)) => pair,
        Ok(None) => return Ok(()),
        Err(e)
            if matches!(
                e.downcast_ref::<lixun_ipc::DecodeError>(),
                Some(lixun_ipc::DecodeError::UnsupportedVersion(_))
            ) =>
        {
            // v4 is the common discovery format for peers without a negotiated codec.
            let (tx, rx) = mpsc::channel(1);
            tx.send(Response::Error(format!(
                "{e}; supported versions are {PROTOCOL_VERSION_LEGACY} through {}",
                lixun_ipc::PROTOCOL_VERSION_NAMED
            )))
            .await?;
            drop(tx);
            return writer_task(stream_write, rx, PROTOCOL_VERSION_LEGACY).await;
        }
        Err(e) => return Err(e),
    };

    let conn_state = ConnectionState::new();
    let (write_tx, write_rx) = mpsc::channel::<Response>(32);

    let mut writer_handle = tokio::spawn(writer_task(stream_write, write_rx, negotiated_version));

    let mut writer_finished = false;
    let mut search_tasks = tokio::task::JoinSet::<anyhow::Result<()>>::new();

    let mut pending_first: Option<Request> = Some(first_req);

    loop {
        let req: Request = if let Some(r) = pending_first.take() {
            r
        } else {
            tokio::select! {
            biased;
            res = &mut writer_handle => {
                writer_finished = true;
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::debug!("writer task error: {}", e),
                    Err(e) => tracing::debug!("writer join error: {}", e),
                }
                break;
            }
            Some(joined) = search_tasks.join_next(), if !search_tasks.is_empty() => {
                match joined {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!("search task error: {}", e),
                    Err(e) => tracing::warn!("search task join error: {}", e),
                }
                continue;
            }
            read = read_request(&mut stream_read, &mut frame_buf) => {
                match read {
                    Ok(Some((ver, r))) => {
                        if ver != negotiated_version {
                            tracing::debug!(
                                "client switched protocol version mid-connection: {} -> {}",
                                negotiated_version,
                                ver
                            );
                            break;
                        }
                        r
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!("read error: {}", e);
                        break;
                    }
                }
            }
            }
        };

        if let Some(response) = services
            .dispatch(req, &conn_state, &write_tx, &mut search_tasks)
            .await
            && write_tx.send(response).await.is_err()
        {
            break;
        }

        // Drain finished search tasks (logs panics, non-blocking).
        while let Some(joined) = search_tasks.try_join_next() {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("search task error: {}", e),
                Err(e) => tracing::warn!("search task join error: {}", e),
            }
        }
    }

    // Cleanup on disconnect.
    {
        let mut slot = conn_state.active_search_slot.lock().await;
        if let Some(prev) = slot.take() {
            prev.cancel.cancel();
        }
    }
    drop(write_tx);
    search_tasks.abort_all();
    while search_tasks.join_next().await.is_some() {}
    if !writer_finished {
        let _ = writer_handle.await;
    }

    Ok(())
}

fn plugin_factories() -> Vec<Box<dyn lixun_sources::PluginFactory>> {
    lixun_sources::inventory::iter::<lixun_sources::PluginFactoryEntry>
        .into_iter()
        .map(|entry| (entry.new)())
        .collect()
}

/// Register external plugin instances only (every source built via
/// a `PluginFactoryEntry`). Must run BEFORE the Tantivy index is
/// created so the populated `plugin_fields_by_kind` matches the
/// schema. Separated from the builtin apps/fs registration because
/// the fs source wants to read `config.body_checker`, which is not
/// populated until the writer service — and therefore the index —
/// is already up.
fn register_plugin_sources(
    registry: &mut lixun_indexer::SourceRegistry,
    config: &config::Config,
    state_dir_root: &std::path::Path,
    impact: Arc<lixun_core::ImpactProfile>,
    startup_warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    let factories = plugin_factories();
    let mut known_sections: std::collections::HashSet<&'static str> =
        std::collections::HashSet::new();
    for factory in &factories {
        known_sections.insert(factory.section());
    }
    for section_name in config.plugin_sections.keys() {
        if !known_sections.contains(section_name.as_str()) {
            tracing::warn!(
                "config: unknown plugin section [{}]; no factory registered. Typo?",
                section_name
            );
        }
    }

    let ctx = lixun_sources::PluginBuildContext {
        max_file_size_mb: config.max_file_size_mb,
        state_dir_root: state_dir_root.to_path_buf(),
        impact,
    };
    // Zero-config factories (`default_enabled`) build with an empty
    // table when their section is absent — missing section means
    // "enabled with defaults". An explicit section still applies its
    // config, including the factory-honoured `enabled = false` opt-out.
    let empty_section = toml::Value::Table(toml::map::Map::new());
    for factory in factories {
        let section = factory.section();
        let raw = match config.plugin_sections.get(section) {
            Some(raw) => raw,
            None if factory.default_enabled() => &empty_section,
            None => continue,
        };
        // A malformed plugin section must not abort the whole daemon
        // (O2): skip that plugin, keep everything else running, and
        // surface the error through Response::Status.
        let instances = match factory.build(raw, &ctx) {
            Ok(instances) => instances,
            Err(e) => {
                let msg = format!(
                    "plugin '{}' failed to build and was skipped: {}",
                    section, e
                );
                tracing::warn!("config: {msg}");
                startup_warnings.push(msg);
                continue;
            }
        };
        let count = instances.len();
        for inst in instances {
            registry.register(inst.instance_id, state_dir_root, inst.source);
        }
        tracing::info!(
            "plugin '{}' registered {} instance(s) from {}",
            section,
            count,
            if config.plugin_sections.contains_key(section) {
                "config"
            } else {
                "defaults (no config section)"
            }
        );
    }

    Ok(())
}

/// Register the builtin apps + fs sources. Must run AFTER
/// `sources.body_checker` is populated so the fs source picks up the
/// DB-16 short-circuit adapter via `with_body_checker`.
fn register_builtin_nonplugin_sources(
    registry: &mut lixun_indexer::SourceRegistry,
    sources: &SourcesGlue,
    state_dir_root: &std::path::Path,
    profile: &lixun_core::ImpactProfile,
) -> anyhow::Result<()> {
    registry.register(
        "builtin:apps".into(),
        state_dir_root,
        Arc::new(lixun_sources::apps::AppsSource::new()),
    );

    let fs = sources
        .build_fs_source()?
        .with_rayon_threads(profile.rayon_threads);
    registry.register("builtin:fs".into(), state_dir_root, Arc::new(fs));

    Ok(())
}

// Adapter bridging lixun-sources::HasBody to the concrete
// SearchHandle. Callers (rayon workers in FsSource, `spawn_blocking`
// closures in the watcher and `reindex_paths`) are all
// blocking-capable threads, so the lookup reads the index
// synchronously — no runtime bridging, no thread-kind guess. On any
// error we fall through to enqueue — the OcrQueue's INSERT OR IGNORE
// dedups, so "re-enqueue on probe failure" is the safe default.
// Isolates lixun-sources from tokio + Tantivy per AGENTS.md
// modularity.
struct SearchHandleBodyChecker {
    search: SearchHandle,
}

impl SearchHandleBodyChecker {
    fn new(search: SearchHandle) -> Self {
        Self { search }
    }
}

impl lixun_sources::HasBody for SearchHandleBodyChecker {
    fn has_body(&self, doc_id: &str) -> anyhow::Result<bool> {
        Ok(self
            .search
            .get_body_blocking(doc_id)
            .map(|b| b.is_some())
            .unwrap_or(false))
    }

    fn get_body(&self, doc_id: &str) -> anyhow::Result<Option<String>> {
        Ok(self.search.get_body_blocking(doc_id).unwrap_or(None))
    }

    fn get_body_if_current(
        &self,
        doc_id: &str,
        mtime: i64,
        size: u64,
    ) -> anyhow::Result<Option<String>> {
        self.search
            .get_body_if_current_blocking(doc_id, mtime, size)
    }
}

// Adapter bridging lixun-sources::OcrEnqueue to the concrete OcrQueue;
// isolates lixun-sources from the SQLite layer per AGENTS.md modularity.
struct OcrQueueEnqueuer(Arc<lixun_extract::ocr_queue::OcrQueue>);

impl lixun_sources::OcrEnqueue for OcrQueueEnqueuer {
    fn enqueue(
        &self,
        doc_id: &str,
        path: &std::path::Path,
        mtime: i64,
        size: u64,
        ext: &str,
    ) -> anyhow::Result<()> {
        let row = lixun_extract::ocr_queue::OcrQueueRow::new(
            doc_id.to_string(),
            path.to_string_lossy().into_owned(),
            mtime,
            size,
            ext.to_string(),
        );
        self.0.enqueue(row)
    }
}

/// Idle gate driven by the daemon's reindex-progress flag. Reads the
/// tokio `RwLock` non-blocking; when contended we assume the daemon
/// is busy and skip this tick.
struct StatsIdleGate {
    stats: Arc<RwLock<IndexStats>>,
}

impl lixun_indexer::ocr_tick::IdleGate for StatsIdleGate {
    fn is_idle(&self) -> bool {
        match self.stats.try_read() {
            Ok(s) => !s.reindex_in_progress,
            Err(_) => false,
        }
    }
}

/// Bridge between the daemon's live [`ArcSwap<ImpactProfile>`] and
/// the indexer's per-tick `OcrCfgRefresh` hook. Every OCR tick
/// re-derives the hot subset of `OcrWorkerCfg` from the current
/// profile so `lixun impact set` propagates without a restart.
struct ArcSwapOcrRefresh {
    profile_swap: Arc<ArcSwap<lixun_core::ImpactProfile>>,
    pressure: lixun_indexer::psi_gate::CpuPsiGate,
}

impl lixun_indexer::ocr_tick::IdleGate for ArcSwapOcrRefresh {
    fn is_idle(&self) -> bool {
        !self.profile_swap.load().ocr_adaptive_throttle || self.pressure.is_idle()
    }
}

impl lixun_indexer::ocr_tick::OcrCfgRefresh for ArcSwapOcrRefresh {
    fn refresh(&self) -> lixun_indexer::ocr_tick::OcrCfgUpdate {
        let profile = self.profile_swap.load();
        lixun_indexer::ocr_tick::OcrCfgUpdate {
            interval: profile.ocr_worker_interval,
            jobs_per_tick: profile.ocr_jobs_per_tick,
            throttle: profile
                .ocr_adaptive_throttle
                .then_some((profile.ocr_nice_level, profile.ocr_io_class_idle)),
        }
    }
}

fn spawn_ocr_worker(
    config: Arc<config::Config>,
    stats: Arc<RwLock<IndexStats>>,
    sink: Arc<lixun_indexer::WriterSink>,
    mut caps: lixun_extract::ExtractorCapabilities,
    queue: Option<Arc<lixun_extract::ocr_queue::OcrQueue>>,
    worker_stats: Arc<lixun_indexer::ocr_tick::OcrWorkerStats>,
    profile_swap: Arc<ArcSwap<lixun_core::ImpactProfile>>,
) {
    caps.timeout = std::time::Duration::from_secs(config.ocr.timeout_secs);
    caps.ocr_enabled = config.ocr.enabled;
    if !caps.has_tesseract || !config.ocr.enabled {
        tracing::info!(
            "ocr worker: not starting (has_tesseract={}, ocr.enabled={})",
            caps.has_tesseract,
            config.ocr.enabled
        );
        return;
    }
    let Some(queue) = queue else {
        tracing::error!("ocr worker: queue unavailable (open failed earlier); not starting");
        return;
    };
    let langs = resolve_ocr_langs(&config.ocr.languages, &caps.tesseract_langs);
    let throttle = if config.ocr.adaptive_throttle {
        Some((config.ocr.nice_level, config.ocr.io_class_idle))
    } else {
        None
    };
    let cfg = lixun_indexer::ocr_tick::OcrWorkerCfg {
        interval: std::time::Duration::from_secs(config.ocr.worker_interval_secs),
        langs,
        min_image_side_px: config.ocr.min_image_side_px,
        max_pages_per_pdf: config.ocr.max_pages_per_pdf,
        max_attempts: OCR_MAX_ATTEMPTS,
        jobs_per_tick: config.ocr.jobs_per_tick as usize,
        throttle,
        content_filter_enabled: config.ocr.content_filter.enabled,
        content_filter_min_text_components: config.ocr.content_filter.min_text_components,
    };
    let refresh = Arc::new(ArcSwapOcrRefresh {
        profile_swap,
        pressure: lixun_indexer::psi_gate::CpuPsiGate::new(config.ocr.max_cpu_pressure_avg10),
    });
    let idle = Arc::new(lixun_indexer::psi_gate::CompositeIdleGate {
        gates: vec![Arc::new(StatsIdleGate { stats }), refresh.clone()],
    });
    drop(lixun_indexer::ocr_tick::spawn(
        queue,
        idle,
        sink,
        Arc::new(caps),
        cfg,
        worker_stats,
        Some(refresh),
    ));
}

/// Adapter exposing the OCR queue's zombie-reap query behind the
/// indexer's generic `ZombieReaper` trait. Kept local to the daemon
/// so the indexer crate remains unaware of the concrete queue type.
struct OcrQueueReaper(Arc<lixun_extract::ocr_queue::OcrQueue>);

impl lixun_indexer::cache_sweep::ZombieReaper for OcrQueueReaper {
    fn reap(&self, max_attempts: u32, older_than_secs: i64) -> Result<u64> {
        self.0.reap_zombies(max_attempts, older_than_secs)
    }
}

fn spawn_cache_sweep_worker(
    config: Arc<config::Config>,
    queue: Option<Arc<lixun_extract::ocr_queue::OcrQueue>>,
) {
    let cfg = lixun_indexer::cache_sweep::CacheSweepCfg {
        cache_root: lixun_extract::cache::cache_root(),
        max_bytes: config.extract.cache_max_mb * 1024 * 1024,
        interval: std::time::Duration::from_secs(config.extract.cache_sweep_interval_secs),
        tmp_max_age: std::time::Duration::from_secs(3600),
        zombie_max_attempts: OCR_MAX_ATTEMPTS,
        zombie_max_age: std::time::Duration::from_secs(30 * 86_400),
    };
    let reaper: Option<Arc<dyn lixun_indexer::cache_sweep::ZombieReaper>> = queue
        .map(|q| Arc::new(OcrQueueReaper(q)) as Arc<dyn lixun_indexer::cache_sweep::ZombieReaper>);
    let handle = lixun_indexer::cache_sweep::spawn(cfg, reaper);
    std::mem::forget(handle);
}

/// Intersect user-configured languages with probed-available ones.
/// Empty user config means "use everything probed". Empty result
/// falls back to `eng` so tesseract gets a runnable `-l` argument.
fn resolve_ocr_langs(configured: &[String], available: &[String]) -> Vec<String> {
    if configured.is_empty() {
        if available.is_empty() {
            return vec!["eng".into()];
        }
        return available.to_vec();
    }
    let mut out: Vec<String> = configured
        .iter()
        .filter(|l| available.iter().any(|a| a == *l))
        .cloned()
        .collect();
    if out.is_empty() {
        out.push("eng".into());
    }
    out
}

async fn append_plugin_hits(
    pairs: &mut Vec<(lixun_core::Hit, lixun_core::ScoreBreakdown)>,
    registry: &lixun_indexer::SourceRegistry,
    q: &str,
    cancel: &CancellationToken,
) {
    // Fan-out plugin hits do not share a score scale with
    // BM25 × multiplier × stage-2 lexical scores. Contract: a
    // fan-out plugin's score is a relative confidence in [0, 1],
    // mapped onto the local result distribution (score of the
    // current best hit). Claiming plugins (calculator, shell)
    // are unaffected — they replace the result set wholesale.
    let max_lexical_score = pairs
        .iter()
        .map(|(h, _)| h.score)
        .fold(0.0_f32, f32::max)
        .max(1.0);
    let mut plugin_tasks = Vec::new();
    for entry in &registry.instances {
        let plugin = entry.source.clone();
        let q_str = q.to_string();
        let instance_id = entry.instance_id.clone();
        let state_dir = entry.state_dir.clone();
        let cancel_probe = cancel.clone();
        plugin_tasks.push(tokio::task::spawn_blocking(move || {
            if cancel_probe.is_cancelled() {
                return Vec::new();
            }
            let is_cancelled = move || cancel_probe.is_cancelled();
            let ctx = QueryContext {
                instance_id: &instance_id,
                state_dir: &state_dir,
                cancel: Some(&is_cancelled),
            };
            let start = std::time::Instant::now();
            let result = plugin.on_query(&q_str, &ctx);
            let elapsed = start.elapsed();
            if elapsed > PLUGIN_BUDGET {
                tracing::warn!(
                    instance = %instance_id,
                    elapsed_ms = elapsed.as_millis(),
                    "plugin on_query exceeded budget"
                );
            }
            result
        }));
    }
    for task in plugin_tasks {
        let mut plugin_hits = match task.await {
            Ok(h) => h,
            Err(_) => continue,
        };
        for h in &mut plugin_hits {
            h.score = h.score.clamp(0.0, 1.0) * max_lexical_score;
        }
        pairs.extend(plugin_hits.into_iter().map(plugin_hit_with_breakdown));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_core::{Action, Category, DocId, Hit};

    fn mk_hit(id: &str, score: f32) -> Hit {
        Hit {
            id: DocId(id.into()),
            category: Category::App,
            title: id.into(),
            subtitle: String::new(),
            icon_name: None,
            kind_label: None,
            score,
            action: Action::Launch {
                exec: vec!["true".into()],
                terminal: false,
                desktop_id: None,
                desktop_file: None,
                working_dir: None,
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            body: None,
            secondary_action: None,
            source_instance: String::new(),
            row_menu: lixun_core::RowMenuDef::empty(),
            mime: None,
            timestamp: None,
            size: None,
        }
    }

    #[test]
    fn clamp_stage2_mult_caps_at_total() {
        assert_eq!(clamp_stage2_mult(10.0, 6.0), 6.0);
        assert_eq!(clamp_stage2_mult(1000.0, 6.0), 6.0);
    }

    #[tokio::test]
    async fn partial_request_survives_select_cancellation_at_every_byte() {
        for &version in lixun_ipc::SUPPORTED_VERSIONS {
            let (mut client, mut server) = tokio::io::duplex(256);
            let payload = lixun_ipc::encode_request_for_version(version, &Request::Status).unwrap();
            let mut frame = BytesMut::new();
            frame.put_u32(2 + payload.len() as u32);
            frame.put_u16(version);
            frame.put_slice(&payload);
            let mut buf = Vec::new();
            for byte in &frame[..frame.len() - 1] {
                client.write_u8(*byte).await.unwrap();
                // Simulate another select! branch completing after a partial read.
                let mut read = std::pin::pin!(read_request(&mut server, &mut buf));
                assert!(futures::poll!(read.as_mut()).is_pending());
            }
            client.write_u8(*frame.last().unwrap()).await.unwrap();
            client.write_all(&frame).await.unwrap();
            client.shutdown().await.unwrap();
            for _ in 0..2 {
                let (got, request) = read_request(&mut server, &mut buf).await.unwrap().unwrap();
                assert_eq!(got, version);
                assert!(matches!(request, Request::Status));
            }
            assert!(read_request(&mut server, &mut buf).await.unwrap().is_none());
        }
    }

    #[test]
    fn oversized_search_replies_preserve_the_terminal_epoch() {
        let chunk = |phase| Response::SearchChunk {
            epoch: 42,
            phase,
            hits: vec![mk_hit(&"a".repeat(500), 1.0)],
            calculation: None,
            top_hit: None,
            explanations: vec![],
            claimed: false,
        };
        for &version in lixun_ipc::SUPPORTED_VERSIONS {
            assert!(
                encode_reply(version, &chunk(lixun_ipc::Phase::Initial), 128)
                    .unwrap()
                    .is_none()
            );
            let bytes = encode_reply(version, &chunk(lixun_ipc::Phase::Final), 128)
                .unwrap()
                .unwrap();
            let Response::Error(message) = lixun_ipc::decode_response(version, &bytes).unwrap()
            else {
                panic!("missing frame error")
            };
            assert_eq!(Response::search_error_epoch(&message), Some(42));
        }
    }

    #[tokio::test]
    async fn failed_and_timed_out_searches_send_one_terminal_error() {
        for stall in [false, true] {
            let (tx, mut rx) = mpsc::channel(2);
            let current = SearchSlot {
                generation: 1,
                epoch: 71,
                cancel: CancellationToken::new(),
            };
            let active = Arc::new(tokio::sync::Mutex::new(Some(current.clone())));
            let work = async {
                if stall {
                    std::future::pending::<()>().await;
                }
                anyhow::bail!("index read failed")
            };
            finish_search(
                work,
                current,
                active.clone(),
                tx,
                std::time::Duration::from_millis(5),
            )
            .await
            .unwrap();
            let Some(Response::Error(message)) = rx.recv().await else {
                panic!("missing search error")
            };
            assert_eq!(Response::search_error_epoch(&message), Some(71));
            assert_eq!(message.contains("timed out"), stall);
            assert!(rx.recv().await.is_none());
            assert!(active.lock().await.is_none());
        }
    }

    #[tokio::test]
    async fn hidden_candidates_are_replaced_before_the_final_limit() {
        let mut hidden = Blocklist::default();
        hidden.set_hidden("hidden", true);
        let pairs = [
            mk_hit("hidden", 3.0),
            mk_hit("visible", 2.0),
            mk_hit("other", 1.0),
        ]
        .into_iter()
        .map(plugin_hit_with_breakdown)
        .collect();
        let (hits, _, _, explanations, _) = process_search_chunk(
            None,
            1,
            pairs,
            lixun_fusion::Phase::Final,
            true,
            &CancellationToken::new(),
            "visible",
            &Arc::default(),
            &Arc::default(),
            &Arc::new(RwLock::new(hidden)),
            &Arc::new(config::Config::default()),
            &Arc::new(lixun_indexer::SourceRegistry::new()),
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id.0, "visible");
        assert_eq!(explanations.len(), 1);
    }

    #[test]
    fn clamp_stage2_mult_passes_through_below_cap() {
        assert_eq!(clamp_stage2_mult(2.0, 6.0), 2.0);
        assert_eq!(clamp_stage2_mult(1.0, 6.0), 1.0);
        assert_eq!(clamp_stage2_mult(0.5, 6.0), 0.5);
    }

    #[test]
    fn clamp_stage2_mult_boundary_cap() {
        assert_eq!(clamp_stage2_mult(6.0, 6.0), 6.0);
    }

    #[test]
    fn total_multiplier_cap_clamps_combined_frecency_and_latch() {
        let frecency_mult = 4.0_f32;
        let latch_mult = 3.0_f32;
        let raw_product = frecency_mult * latch_mult;
        let total_cap = 6.0_f32;
        let clamped = clamp_stage2_mult(raw_product, total_cap);
        assert!(
            (clamped - total_cap).abs() < 1e-5,
            "combined multiplier {} ({} × {}) must be clamped to cap {}, got {}",
            raw_product,
            frecency_mult,
            latch_mult,
            total_cap,
            clamped
        );
    }

    #[test]
    fn sort_tiebreaker_deterministic() {
        let a = [
            mk_hit("app:c", 5.0),
            mk_hit("app:a", 5.0),
            mk_hit("app:b", 5.0),
        ];
        let b = [
            mk_hit("app:b", 5.0),
            mk_hit("app:c", 5.0),
            mk_hit("app:a", 5.0),
        ];
        let mut a = a.map(plugin_hit_with_breakdown);
        a.sort_by(lixun_core::compare_ranked_hits);
        let mut b = b.map(plugin_hit_with_breakdown);
        b.sort_by(lixun_core::compare_ranked_hits);
        assert_eq!(
            a.iter().map(|(h, _)| h.id.0.as_str()).collect::<Vec<_>>(),
            ["app:a", "app:b", "app:c"]
        );
        assert_eq!(
            b.iter().map(|(h, _)| h.id.0.as_str()).collect::<Vec<_>>(),
            ["app:a", "app:b", "app:c"]
        );
    }

    #[test]
    fn matching_apps_stay_first_after_stage2_scoring() {
        let mut file = mk_hit("fs:recent", 600.0);
        file.category = Category::File;
        let mut mail = mk_hit("mail:popular", 500.0);
        mail.category = Category::Mail;
        let hits = [
            file,
            mk_hit("app:second", 2.0),
            mail,
            mk_hit("app:first", 3.0),
        ];
        let mut hits = hits.map(plugin_hit_with_breakdown);
        hits[1].1.lexical_fallback = true;
        hits[3].1.prefix_mult = 1.4;
        hits.sort_by(lixun_core::compare_ranked_hits);
        assert_eq!(
            hits.iter()
                .map(|(h, _)| h.id.0.as_str())
                .collect::<Vec<_>>(),
            ["app:first", "fs:recent", "mail:popular", "app:second"]
        );
    }

    #[test]
    fn sort_score_descending_takes_precedence() {
        let hits = [
            mk_hit("app:a", 1.0),
            mk_hit("app:b", 10.0),
            mk_hit("app:c", 5.0),
        ];
        let mut hits = hits.map(plugin_hit_with_breakdown);
        hits.sort_by(lixun_core::compare_ranked_hits);
        assert_eq!(
            hits.iter()
                .map(|(h, _)| h.id.0.as_str())
                .collect::<Vec<_>>(),
            ["app:b", "app:c", "app:a"]
        );
    }

    async fn drain_one_frame(client: &mut tokio::net::UnixStream) -> (u16, Vec<u8>) {
        let mut hdr = [0u8; 4];
        client.read_exact(&mut hdr).await.expect("frame header");
        let total_len = u32::from_be_bytes(hdr) as usize;
        assert!(total_len >= 2, "frame too short for version");
        let mut ver_buf = [0u8; 2];
        client.read_exact(&mut ver_buf).await.expect("version");
        let mut payload = vec![0u8; total_len - 2];
        client.read_exact(&mut payload).await.expect("payload");
        (u16::from_be_bytes(ver_buf), payload)
    }

    #[tokio::test]
    async fn writer_task_honours_negotiated_legacy_when_legacy_handshake() {
        let (server, mut client) = tokio::net::UnixStream::pair().expect("unix pair");
        let (_read, write) = tokio::io::split(server);
        let (tx, rx) = mpsc::channel::<Response>(1);
        let handle = tokio::spawn(writer_task(write, rx, PROTOCOL_VERSION_LEGACY));
        tx.send(Response::Visibility { visible: true })
            .await
            .expect("send response");
        drop(tx);

        let (version, payload) = drain_one_frame(&mut client).await;
        handle.await.expect("writer join").expect("writer task ok");

        assert_eq!(version, PROTOCOL_VERSION_LEGACY);
        assert_eq!(
            payload.first().copied(),
            Some(b'{'),
            "writer_task must emit JSON when daemon negotiated v4; got prefix {:?}",
            payload.first()
        );
    }

    #[tokio::test]
    async fn writer_task_honours_negotiated_binary_when_binary_handshake() {
        let (server, mut client) = tokio::net::UnixStream::pair().expect("unix pair");
        let (_read, write) = tokio::io::split(server);
        let (tx, rx) = mpsc::channel::<Response>(1);
        let handle = tokio::spawn(writer_task(write, rx, PROTOCOL_VERSION_BINARY));
        tx.send(Response::Visibility { visible: true })
            .await
            .expect("send response");
        drop(tx);

        let (version, payload) = drain_one_frame(&mut client).await;
        handle.await.expect("writer join").expect("writer task ok");

        assert_eq!(version, PROTOCOL_VERSION_BINARY);
        assert_ne!(
            payload.first().copied(),
            Some(b'{'),
            "writer_task must emit postcard when daemon negotiated v5; got prefix {:?}",
            payload.first()
        );
        let back = lixun_ipc::decode_response(PROTOCOL_VERSION_BINARY, &payload)
            .expect("postcard payload must decode at v5");
        assert!(matches!(back, Response::Visibility { visible: true }));
    }
}
