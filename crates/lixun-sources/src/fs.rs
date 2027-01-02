//! Filesystem source — walk directories, extract text, produce Documents.
//!
//! Two-pass indexing:
//! 1. **Metadata pass** (sequential): collects path, filename, mtime, size.
//! 2. **Content pass** (rayon pool): extracts body text in parallel.

use anyhow::Result;
use lixun_core::paths::{canonical_fs_doc_id, canonical_fs_doc_id_from_str, canonical_fs_path_str};
use lixun_core::{
    Action, Category, DocId, Document, RelationKeys, RowMenuDef, RowMenuItem, RowMenuVerb,
};
use lixun_extract::ExtractorCapabilities;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::{Metadata, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::has_body::HasBody;
use crate::manifest::Manifest;
use crate::mime_icons;
use crate::ocr_enqueue::OcrEnqueue;

/// Shared by the initial scan and file watcher. Filename matching is still
/// possible when reading content is disabled or exceeds the extraction cap.
pub fn file_relations(path: &Path, size: u64, max_bytes: u64) -> RelationKeys {
    if size == 0 {
        return RelationKeys::default();
    }
    let Ok(before) = path.symlink_metadata() else {
        return RelationKeys::default();
    };
    if !before.is_file() || before.len() != size {
        return RelationKeys::default();
    }
    RelationKeys {
        family: path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(RelationKeys::filename_family),
        digest: if size <= max_bytes {
            stable_digest(path, &before)
        } else {
            None
        },
        ..Default::default()
    }
}

fn stable_digest(path: &Path, before: &Metadata) -> Option<String> {
    // The entry can change into a symlink or FIFO between stat and open.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let unchanged = |m: Metadata| {
        m.is_file()
            && m.dev() == before.dev()
            && m.ino() == before.ino()
            && m.len() == before.len()
            && m.mtime() == before.mtime()
            && m.mtime_nsec() == before.mtime_nsec()
            && m.ctime() == before.ctime()
            && m.ctime_nsec() == before.ctime_nsec()
    };
    if !unchanged(file.metadata().ok()?) {
        return None;
    }
    let digest = RelationKeys::read_digest(file, before.len())?;
    unchanged(path.symlink_metadata().ok()?).then_some(digest)
}

/// Filesystem source configuration.
pub struct FsSource {
    pub roots: Vec<PathBuf>,
    pub exclude: Vec<String>,
    pub exclude_regex: Vec<regex::Regex>,
    pub max_file_size_mb: u64,
    pub caps: Arc<ExtractorCapabilities>,
    pub ocr_enqueue: Option<Arc<dyn OcrEnqueue>>,
    pub body_checker: Option<Arc<dyn HasBody>>,
    /// Enqueue-side OCR dimension filter threshold (pixels). `0` keeps
    /// the v1.1 behaviour where every OCR-candidate image reaches the
    /// queue; any positive value skips images whose header decodes and
    /// whose both axes fall below the threshold. See
    /// `maybe_enqueue_ocr` for full semantics (PDFs are always
    /// enqueued; decode errors fail open).
    pub min_image_side_px: u32,
    /// Rayon pool size for the parallel content-extraction pass.
    /// Seeded from the resolved `ImpactProfile.rayon_threads`; defaults
    /// to `min(num_cpus, 4)` when no profile is plumbed (legacy
    /// constructors). Always coerced to `>= 1` at pool-build time.
    pub rayon_threads: usize,
}

/// Intermediate metadata collected during the first pass.
struct FileMeta {
    path: PathBuf,
    path_str: String,
    filename: String,
    mtime: i64,
    nanos: u32,
    reuse_indexed_ocr: bool,
    size: u64,
    is_dir: bool,
}

impl FsSource {
    pub fn new(roots: Vec<PathBuf>, exclude: Vec<String>, max_file_size_mb: u64) -> Self {
        Self {
            roots,
            exclude,
            exclude_regex: Vec::new(),
            max_file_size_mb,
            caps: Arc::new(ExtractorCapabilities::all_available_no_timeout()),
            ocr_enqueue: None,
            body_checker: None,
            min_image_side_px: 0,
            rayon_threads: std::cmp::min(num_cpus::get(), 4),
        }
    }

    pub fn with_regex(
        roots: Vec<PathBuf>,
        exclude: Vec<String>,
        exclude_regex: Vec<regex::Regex>,
        max_file_size_mb: u64,
    ) -> Self {
        Self {
            roots,
            exclude,
            exclude_regex,
            max_file_size_mb,
            caps: Arc::new(ExtractorCapabilities::all_available_no_timeout()),
            ocr_enqueue: None,
            body_checker: None,
            min_image_side_px: 0,
            rayon_threads: std::cmp::min(num_cpus::get(), 4),
        }
    }

    pub fn new_with_ocr(
        roots: Vec<PathBuf>,
        exclude: Vec<String>,
        max_file_size_mb: u64,
        caps: Arc<ExtractorCapabilities>,
        ocr_enqueue: Option<Arc<dyn OcrEnqueue>>,
    ) -> Self {
        Self {
            roots,
            exclude,
            exclude_regex: Vec::new(),
            max_file_size_mb,
            caps,
            ocr_enqueue,
            body_checker: None,
            min_image_side_px: 0,
            rayon_threads: std::cmp::min(num_cpus::get(), 4),
        }
    }

    pub fn with_regex_and_ocr(
        roots: Vec<PathBuf>,
        exclude: Vec<String>,
        exclude_regex: Vec<regex::Regex>,
        max_file_size_mb: u64,
        caps: Arc<ExtractorCapabilities>,
        ocr_enqueue: Option<Arc<dyn OcrEnqueue>>,
    ) -> Self {
        Self {
            roots,
            exclude,
            exclude_regex,
            max_file_size_mb,
            caps,
            ocr_enqueue,
            body_checker: None,
            min_image_side_px: 0,
            rayon_threads: std::cmp::min(num_cpus::get(), 4),
        }
    }

    /// Attach a `HasBody` checker so the OCR enqueue path can
    /// short-circuit re-enqueue of docs whose body was already
    /// recovered in a prior pass (DB-16). Chainable off any
    /// constructor; `None` preserves T7 behaviour (always enqueue).
    pub fn with_body_checker(mut self, checker: Option<Arc<dyn HasBody>>) -> Self {
        self.body_checker = checker;
        self
    }

    /// Set the enqueue-side OCR dimension filter threshold. Chainable
    /// off any constructor; `0` keeps the v1.1 behaviour (no filter).
    /// The worker-side dim check in `ocr_image_with` stays as
    /// defence-in-depth regardless of this setting.
    pub fn with_min_image_side_px(mut self, min_side_px: u32) -> Self {
        self.min_image_side_px = min_side_px;
        self
    }

    pub fn with_rayon_threads(mut self, n: usize) -> Self {
        self.rayon_threads = n.max(1);
        self
    }

    pub fn path_policy(&self) -> crate::exclude::PathPolicy {
        crate::exclude::PathPolicy::new(&self.roots, &self.exclude, &self.exclude_regex)
    }

    /// Extract content from a file, going through the T1 bytes cache so
    /// unchanged files skip the extractor subprocess on the second and
    /// later runs. On an empty result for an OCR-candidate extension,
    /// emits an enqueue request on `enqueue` (if supplied) per DB-13,
    /// but skips the enqueue entirely when `body_checker` reports the
    /// doc already has an indexed body (DB-16 short-circuit).
    ///
    /// `min_image_side_px` applies the enqueue-side dimension filter:
    /// images whose header decodes and whose both axes fall below this
    /// threshold are skipped without hitting the OCR queue. `0` disables
    /// the filter (v1.1 behaviour). See `maybe_enqueue_ocr` for details.
    ///
    /// Enqueue failures log-and-swallow: a queue write error must never
    /// fail the extraction path.
    pub fn extract_content(
        path: &Path,
        caps: &ExtractorCapabilities,
        enqueue: Option<&dyn OcrEnqueue>,
        body_checker: Option<&dyn HasBody>,
        min_image_side_px: u32,
    ) -> Result<Option<String>> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lixun_extract::cache::cached_extract_path(path, caps)
        }))
        .map_err(|_| anyhow::anyhow!("extractor panicked"))??;

        Ok(result
            .or_else(|| maybe_enqueue_ocr(path, caps, enqueue, body_checker, min_image_side_px)))
    }

    fn build_pool(num_threads: usize) -> rayon::ThreadPool {
        let num_threads = num_threads.max(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .build()
            .expect("failed to build rayon pool")
    }

    /// Returns `(icon_name, kind_label, mime)` for a regular file.
    /// `kind_label` is a human-readable label ("PDF Document") for
    /// display; `mime` is the raw guessed type ("application/pdf")
    /// that preview plugins match on when the extension alone is
    /// inconclusive.
    pub fn metadata_for_path(path: &Path) -> (String, String, String) {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        (
            mime_icons::mime_to_icon_name(&mime),
            mime_icons::human_kind(&mime),
            mime.to_string(),
        )
    }

    fn build_document(
        meta: FileMeta,
        body: Option<String>,
        extract_fail: bool,
        max_size: u64,
    ) -> Document {
        let (icon_name, kind_label, mime) = if meta.is_dir {
            ("folder".to_string(), "Folder".to_string(), None)
        } else {
            let (icon, kind, mime) = Self::metadata_for_path(&meta.path);
            (icon, kind, Some(mime))
        };

        Document {
            id: DocId(format!("fs:{}", meta.path_str)),
            relations: if meta.is_dir {
                RelationKeys::default()
            } else {
                file_relations(&meta.path, meta.size, max_size)
            },
            category: Category::File,
            title: meta.filename,
            subtitle: meta.path_str.clone(),
            icon_name: Some(icon_name),
            kind_label: Some(kind_label),
            body,
            path: meta.path_str,
            mtime: meta.mtime,
            size: meta.size,
            action: Action::OpenFile {
                path: meta.path.clone(),
            },
            secondary_action: Some(Action::ShowInFileManager { path: meta.path }),
            sender: None,
            recipients: None,
            extract_fail,
            source_instance: "builtin:fs".into(),
            extra: Vec::new(),
            mime,
        }
    }

    fn extract_document(&self, meta: FileMeta, max_size: u64) -> Document {
        let result = if meta.is_dir || meta.size > max_size {
            Ok(None)
        } else {
            let checker = self
                .body_checker
                .as_deref()
                .filter(|_| meta.reuse_indexed_ocr);
            Self::extract_content(
                &meta.path,
                &self.caps,
                self.ocr_enqueue.as_deref(),
                checker,
                self.min_image_side_px,
            )
        };
        let failed = result.is_err();
        Self::build_document(meta, result.unwrap_or_default(), failed, max_size)
    }

    const BATCH_SIZE: usize = 2000;

    pub fn index_incremental(
        &self,
        manifest: &mut Manifest,
        indexed_ids: &HashSet<String>,
    ) -> Result<(Vec<Document>, Vec<String>)> {
        let mut collected: Vec<Document> = Vec::new();
        let deleted = self.index_incremental_batched(manifest, indexed_ids, |batch| {
            collected.extend(batch);
            Ok(())
        })?;
        Ok((collected, deleted))
    }

    pub fn index_incremental_batched<F>(
        &self,
        manifest: &mut Manifest,
        indexed_ids: &HashSet<String>,
        on_batch: F,
    ) -> Result<Vec<String>>
    where
        F: FnMut(Vec<Document>) -> Result<()>,
    {
        self.index_with_coverage(manifest, indexed_ids, on_batch)
            .map(|(deleted, _)| deleted)
    }

    /// Return the deletions and whether all roots and previously mounted
    /// volumes were available. Retain indexed documents from offline roots.
    pub fn index_with_coverage<F>(
        &self,
        manifest: &mut Manifest,
        indexed_ids: &HashSet<String>,
        mut on_batch: F,
    ) -> Result<(Vec<String>, bool)>
    where
        F: FnMut(Vec<Document>) -> Result<()>,
    {
        let max_size = self.max_file_size_mb.saturating_mul(1024 * 1024);

        let (changed_metas, deleted_ids, complete) = self.scan_manifest(manifest, indexed_ids);

        for path in &deleted_ids {
            manifest.remove(path.strip_prefix("fs:").unwrap());
        }

        if changed_metas.is_empty() {
            if !deleted_ids.is_empty() {
                tracing::info!(
                    "Filesystem: {} deleted, nothing to extract",
                    deleted_ids.len()
                );
            } else {
                tracing::info!("Filesystem: no changes detected");
            }
            return Ok((deleted_ids, complete));
        }

        tracing::info!(
            "Filesystem: {} changed/new files, {} deleted, extracting in parallel (batch={})...",
            changed_metas.len(),
            deleted_ids.len(),
            Self::BATCH_SIZE,
        );

        let pool = Self::build_pool(self.rayon_threads);
        let total = changed_metas.len();
        let mut extract_fails: u64 = 0;
        let mut processed: usize = 0;
        let mut remaining = changed_metas.into_iter();
        while !remaining.as_slice().is_empty() {
            let chunk: Vec<_> = remaining.by_ref().take(Self::BATCH_SIZE).collect();
            let rows: Vec<_> = pool.install(|| {
                chunk
                    .into_par_iter()
                    .map(|meta| {
                        let nanos = meta.nanos;
                        (self.extract_document(meta, max_size), nanos)
                    })
                    .collect()
            });
            let mut docs = Vec::with_capacity(rows.len());
            for (doc, nanos) in rows {
                if doc.extract_fail {
                    // A transient extraction failure must not permanently
                    // blacklist the current version on future scans.
                    manifest.update(doc.path.clone(), i64::MIN);
                    extract_fails += 1;
                } else {
                    manifest.record_version(doc.path.clone(), doc.mtime, nanos, doc.size);
                }
                docs.push(doc);
            }
            processed += docs.len();
            on_batch(docs)?;
            tracing::info!(
                "Filesystem incremental: flushed batch, {}/{} files processed",
                processed,
                total,
            );
        }

        tracing::info!(
            "Filesystem incremental: {} docs indexed across batches, {} deleted ({} extract failures)",
            processed,
            deleted_ids.len(),
            extract_fails,
        );
        Ok((deleted_ids, complete))
    }

    fn scan_manifest(
        &self,
        manifest: &mut Manifest,
        indexed_ids: &HashSet<String>,
    ) -> (Vec<FileMeta>, Vec<String>, bool) {
        let mut current_files: HashSet<String> = HashSet::new();
        let mut changed_metas: Vec<FileMeta> = Vec::new();
        let mut resurrected: u64 = 0;

        manifest.include_indexed_paths(indexed_ids);
        let offline = manifest.offline_mounts(&self.roots);
        let mut unreadable = offline.clone();
        let policy = self.path_policy();
        for root in &self.roots {
            for result in walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
                !offline.iter().any(|p| e.path().starts_with(p))
                    && policy.allows_walk_entry(e.path(), root)
            }) {
                let entry = match result {
                    Ok(entry) => entry,
                    Err(error) => {
                        unreadable.push(error.path().unwrap_or(root).to_owned());
                        continue;
                    }
                };
                let ft = entry.file_type();
                if !ft.is_file() && !ft.is_dir() {
                    continue;
                }
                // Skip the walk root itself — a user searching for "/"
                // or the root dir adds no value, only clutter.
                if entry.depth() == 0 {
                    continue;
                }

                let path = entry.path();
                let Ok(metadata) = std::fs::metadata(path) else {
                    unreadable.push(path.to_owned());
                    continue;
                };

                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .unwrap_or_default();
                let mtime = modified.as_secs() as i64;
                let nanos = modified.subsec_nanos();

                // Canonicalise the path once and reuse the string to
                // build the doc id. Calling canonical_fs_doc_id(path)
                // here would issue a second realpath(3) per file in
                // the hot incremental-scan loop — heaptrack confirmed
                // 922k realpath calls / 76 s before this fix.
                let path_str = canonical_fs_path_str(path);
                current_files.insert(path_str.clone());

                let doc_id = canonical_fs_doc_id_from_str(&path_str);
                let in_index = indexed_ids.contains(&doc_id);
                let same_version =
                    manifest.matches_version(&path_str, mtime, nanos, metadata.len());
                if same_version && in_index {
                    continue;
                }
                if !in_index && same_version {
                    resurrected += 1;
                }

                changed_metas.push(FileMeta {
                    nanos,
                    reuse_indexed_ocr: same_version || manifest.legacy_version(&path_str, mtime),
                    path: path.to_path_buf(),
                    path_str,
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    mtime,
                    size: metadata.len(),
                    is_dir: ft.is_dir(),
                });
            }
        }

        // A full rebuild deliberately supplies an empty set to re-read every file.
        if resurrected > 0 && !indexed_ids.is_empty() {
            tracing::warn!(
                "Filesystem: {} files were in manifest but missing from index, re-indexing",
                resurrected
            );
        }

        let deleted_ids: Vec<String> = manifest
            .known_paths()
            .filter(|p| !current_files.contains(*p))
            .filter(|p| !unreadable.iter().any(|area| Path::new(p).starts_with(area)))
            .filter(|p| {
                let path = Path::new(p);
                // Preserve files created behind the walker during this pass.
                !self.roots.iter().any(|root| path.starts_with(root))
                    || policy.matches(path)
                    || matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            })
            .map(|p| format!("fs:{p}"))
            .collect();
        let complete =
            offline.is_empty() && !self.roots.iter().any(|root| unreadable.contains(root));
        (changed_metas, deleted_ids, complete)
    }
}

impl FsSource {
    pub fn index_all(&self) -> Result<Vec<Document>> {
        let max_size = self.max_file_size_mb.saturating_mul(1024 * 1024);

        let mut metas: Vec<FileMeta> = Vec::new();

        let policy = self.path_policy();
        for root in &self.roots {
            for entry in walkdir::WalkDir::new(root)
                .into_iter()
                .filter_entry(|e| policy.allows_walk_entry(e.path(), root))
                .filter_map(|e| e.ok())
            {
                let ft = entry.file_type();
                if !ft.is_file() && !ft.is_dir() {
                    continue;
                }
                // Skip the walk root itself — indexing "/" or the
                // home dir as a hit adds no value, only clutter.
                if entry.depth() == 0 {
                    continue;
                }

                let path = entry.path();
                let Ok(metadata) = std::fs::metadata(path) else {
                    continue;
                };

                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .unwrap_or_default();
                let mtime = modified.as_secs() as i64;
                let nanos = modified.subsec_nanos();

                metas.push(FileMeta {
                    nanos,
                    reuse_indexed_ocr: false,
                    path: path.to_path_buf(),
                    path_str: canonical_fs_path_str(path),
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    mtime,
                    size: metadata.len(),
                    is_dir: ft.is_dir(),
                });
            }
        }

        tracing::info!(
            "Filesystem: {} files found, extracting content in parallel...",
            metas.len()
        );

        let pool = Self::build_pool(self.rayon_threads);
        let docs: Vec<Document> = pool.install(|| {
            metas
                .into_par_iter()
                .map(|meta| self.extract_document(meta, max_size))
                .collect()
        });

        let extract_fails = docs.iter().filter(|doc| doc.extract_fail).count();
        tracing::info!(
            "Filesystem: indexed {} documents ({} extract failures)",
            docs.len(),
            extract_fails
        );
        Ok(docs)
    }
}

impl crate::source::IndexerSource for FsSource {
    fn supports_sync(&self) -> bool {
        true
    }

    fn uses_filesystem_indexer(&self) -> bool {
        true
    }

    fn kind(&self) -> &'static str {
        "fs"
    }

    fn row_menu(&self) -> RowMenuDef {
        RowMenuDef {
            items: vec![
                RowMenuItem {
                    label: "Open".into(),
                    verb: RowMenuVerb::Open,
                    visibility: Default::default(),
                },
                RowMenuItem {
                    // Rendered by the host as a per-hit submenu of
                    // applications registered for the hit's MIME type
                    // (mime-driven only; the source names no app).
                    label: "Open With".into(),
                    verb: RowMenuVerb::OpenWith,
                    visibility: Default::default(),
                },
                RowMenuItem {
                    label: "Reveal in File Manager".into(),
                    verb: RowMenuVerb::Secondary,
                    visibility: Default::default(),
                },
                RowMenuItem {
                    label: "Copy path".into(),
                    verb: RowMenuVerb::Copy,
                    visibility: Default::default(),
                },
                RowMenuItem {
                    label: "Quick Look".into(),
                    verb: RowMenuVerb::QuickLook,
                    visibility: Default::default(),
                },
                RowMenuItem {
                    label: "Info".into(),
                    verb: RowMenuVerb::Info,
                    visibility: Default::default(),
                },
            ],
        }
    }

    fn reindex_full(
        &self,
        ctx: &crate::source::SourceContext,
        sink: &dyn crate::source::MutationSink,
    ) -> Result<()> {
        // Force extraction with an empty id set while retaining offline
        // paths and the previous versions needed for recognition reuse.
        let mut manifest = Manifest::load(ctx.state_dir);
        let empty_ids: HashSet<String> = HashSet::new();

        let deleted = self.index_incremental_batched(&mut manifest, &empty_ids, |batch| {
            for mut doc in batch {
                doc.source_instance = ctx.instance_id.to_string();
                sink.emit(crate::source::Mutation::Upsert(Box::new(doc)))?;
            }
            Ok(())
        })?;

        for id in deleted {
            sink.emit(crate::source::Mutation::Delete { doc_id: id })?;
        }

        manifest.save_checked(ctx.state_dir)
    }
}

/// Files strictly smaller than this are skipped by the enqueue-side
/// dimension filter without opening them — a valid PNG/JPEG/etc. header
/// is at least ~30 bytes and any real image larger than `min_side_px`
/// on either axis is orders of magnitude above this threshold.
const MIN_IMAGE_BYTES_FOR_PROBE: u64 = 64;

pub fn ocr_eligible(path: &Path, caps: &ExtractorCapabilities, min_side: u32) -> bool {
    if !caps.ocr_enabled || !caps.has_tesseract {
        return false;
    }
    let ext = path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !lixun_extract::ocr::is_ocr_candidate(&ext) {
        return false;
    }
    if ext == "pdf" {
        return caps.has_pdftoppm;
    }
    min_side == 0
        || (path
            .metadata()
            .is_ok_and(|m| m.len() >= MIN_IMAGE_BYTES_FOR_PROBE)
            && !std::fs::read(path)
                .is_ok_and(|bytes| lixun_extract::ocr::image_too_small(&bytes, min_side)))
}

fn maybe_enqueue_ocr(
    path: &Path,
    caps: &ExtractorCapabilities,
    enqueue: Option<&dyn OcrEnqueue>,
    body_checker: Option<&dyn HasBody>,
    min_image_side_px: u32,
) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !lixun_extract::ocr::is_ocr_candidate(&ext) {
        return None;
    }
    let tag = lixun_extract::ocr::engine_tag(caps, &caps.tesseract_langs);
    let key = lixun_extract::cache::key_for_path(path, &tag).ok()?;
    if let Some(text) = lixun_extract::cache::cached_ocr(&key) {
        return Some(text);
    }
    let doc_id = canonical_fs_doc_id(path);
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Existing installations have OCR text only in the index. When the walk
    // verified its version, import that body into the versioned OCR cache.
    if let Some(checker) = body_checker
        && let Ok(Some(text)) = checker.get_body_if_current(&doc_id, mtime, meta.len())
    {
        if let Err(error) = lixun_extract::cache::cache_put_ocr(&key, &text) {
            tracing::warn!(%error, "could not cache previously recognized text");
        }
        return Some(text);
    }
    let enqueuer = enqueue?;
    if ocr_eligible(path, caps, min_image_side_px)
        && let Err(error) = enqueuer.enqueue(&doc_id, path, mtime, meta.len(), &ext)
    {
        tracing::warn!(%error, "OCR enqueue failed");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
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

    type EnqueueCall = (String, PathBuf, i64, u64, String);

    #[derive(Default)]
    struct MockEnqueue {
        calls: Mutex<Vec<EnqueueCall>>,
    }

    impl OcrEnqueue for MockEnqueue {
        fn enqueue(
            &self,
            doc_id: &str,
            path: &Path,
            mtime: i64,
            size: u64,
            ext: &str,
        ) -> Result<()> {
            self.calls.lock().unwrap().push((
                doc_id.to_string(),
                path.to_path_buf(),
                mtime,
                size,
                ext.to_string(),
            ));
            Ok(())
        }
    }

    #[test]
    fn extract_content_enqueues_on_empty_ocr_candidate() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let png = tmp.path().join("scan.png");
            // Non-empty bytes that utf8-sniff will treat as binary,
            // so cached_extract_path returns Ok(None).
            std::fs::write(&png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();

            let caps = Arc::new(ExtractorCapabilities::all_available_no_timeout());
            let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
            let sink: Arc<dyn OcrEnqueue> = mock.clone();

            let result =
                FsSource::extract_content(&png, &caps, Some(sink.as_ref()), None, 0).unwrap();
            assert!(result.is_none(), "png has no text-layer body");

            let calls = mock.calls.lock().unwrap();
            assert_eq!(calls.len(), 1, "exactly one enqueue expected");
            let (doc_id, path, _mtime, size, ext) = &calls[0];
            assert_eq!(doc_id, &canonical_fs_doc_id(&png));
            assert_eq!(path, &png);
            assert_eq!(ext, "png");
            assert!(*size > 0);
        });
    }

    #[test]
    fn extract_content_skips_enqueue_when_caps_off() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let png = tmp.path().join("scan.png");
            std::fs::write(&png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();

            let mut caps_plain = ExtractorCapabilities::all_available_no_timeout();
            caps_plain.ocr_enabled = false;
            let caps = Arc::new(caps_plain);
            let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
            let sink: Arc<dyn OcrEnqueue> = mock.clone();

            let _ = FsSource::extract_content(&png, &caps, Some(sink.as_ref()), None, 0).unwrap();
            assert!(
                mock.calls.lock().unwrap().is_empty(),
                "no enqueue when ocr_enabled=false"
            );

            let mut caps_no_tess = ExtractorCapabilities::all_available_no_timeout();
            caps_no_tess.has_tesseract = false;
            let caps = Arc::new(caps_no_tess);
            let _ = FsSource::extract_content(&png, &caps, Some(sink.as_ref()), None, 0).unwrap();
            assert!(
                mock.calls.lock().unwrap().is_empty(),
                "no enqueue when has_tesseract=false"
            );
        });
    }

    #[test]
    fn extract_content_skips_enqueue_on_non_candidate_ext() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let bin = tmp.path().join("blob.docx");
            // Empty/invalid docx — zip parsing will fail, extractor
            // falls through returning empty. Not an OCR candidate ext.
            std::fs::write(&bin, b"not a real docx").unwrap();

            let caps = Arc::new(ExtractorCapabilities::all_available_no_timeout());
            let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
            let sink: Arc<dyn OcrEnqueue> = mock.clone();

            let _ = FsSource::extract_content(&bin, &caps, Some(sink.as_ref()), None, 0);
            assert!(
                mock.calls.lock().unwrap().is_empty(),
                "non-candidate ext must not enqueue even on empty extraction"
            );
        });
    }

    #[derive(Default)]
    struct MockHasBody {
        has_body_for: std::collections::HashSet<String>,
    }

    impl HasBody for MockHasBody {
        fn has_body(&self, doc_id: &str) -> Result<bool> {
            Ok(self.has_body_for.contains(doc_id))
        }
        fn get_body_if_current(
            &self,
            doc_id: &str,
            _mtime: i64,
            _size: u64,
        ) -> Result<Option<String>> {
            Ok(self
                .has_body_for
                .contains(doc_id)
                .then(|| "recognized text".into()))
        }
    }

    #[test]
    fn extract_content_skips_enqueue_when_body_already_indexed() {
        with_isolated_cache(|| {
            let tmp = tempfile::tempdir().unwrap();
            let png = tmp.path().join("scan.png");
            std::fs::write(&png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();

            let caps = Arc::new(ExtractorCapabilities::all_available_no_timeout());
            let mock_enq: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
            let sink: Arc<dyn OcrEnqueue> = mock_enq.clone();

            let mut body = MockHasBody::default();
            body.has_body_for.insert(canonical_fs_doc_id(&png));
            let body: Arc<dyn HasBody> = Arc::new(body);

            let recognized =
                FsSource::extract_content(&png, &caps, Some(sink.as_ref()), Some(body.as_ref()), 0)
                    .unwrap();
            assert_eq!(recognized.as_deref(), Some("recognized text"));
            assert!(
                mock_enq.calls.lock().unwrap().is_empty(),
                "body already indexed must short-circuit the enqueue",
            );

            let cached =
                FsSource::extract_content(&png, &caps, Some(sink.as_ref()), None, 0).unwrap();
            assert_eq!(cached.as_deref(), Some("recognized text"));
            std::fs::write(&png, b"replacement scan of a different size").unwrap();
            let other_body: Arc<dyn HasBody> = Arc::new(MockHasBody::default());
            let _ = FsSource::extract_content(
                &png,
                &caps,
                Some(sink.as_ref()),
                Some(other_body.as_ref()),
                0,
            )
            .unwrap();
            assert_eq!(
                mock_enq.calls.lock().unwrap().len(),
                1,
                "checker returning false must let the enqueue proceed",
            );
        });
    }

    #[test]
    fn file_relations_respect_size_limit_and_reject_stale_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Report_v3.txt");
        std::fs::write(&path, b"hello").unwrap();
        let keys = file_relations(&path, 5, 5);
        assert_eq!(keys.family.as_deref(), Some("report.txt"));
        assert_eq!(keys.digest, RelationKeys::content_digest(b"hello"));
        let too_big = file_relations(&path, 5, 4);
        assert_eq!(too_big.family, keys.family);
        assert_eq!(too_big.digest, None);
        assert_eq!(file_relations(&path, 4, 5), RelationKeys::default());
        let before = path.metadata().unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(stable_digest(&path, &before), None);
    }

    #[test]
    fn file_relations_skip_empty_files_links_directories_and_special_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("empty.txt");
        std::fs::write(&path, b"").unwrap();
        let link = tmp.path().join("link.txt");
        let file = tmp.path().join("target.txt");
        std::fs::write(&file, b"something").unwrap();
        std::os::unix::fs::symlink(file, &link).unwrap();
        let socket = tmp.path().join("socket.txt");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for entry in [path.as_path(), link.as_path(), tmp.path(), socket.as_path()] {
            let size = entry.metadata().unwrap().len();
            assert_eq!(file_relations(entry, size, 4096), RelationKeys::default());
        }
    }

    #[test]
    fn test_index_all_sets_pdf_icon_and_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let pdf_path = tmp.path().join("report.pdf");
        std::fs::write(&pdf_path, b"%PDF-1.4\n%").unwrap();

        let source = FsSource::new(vec![tmp.path().to_path_buf()], Vec::new(), 1);
        let docs = source.index_all().unwrap();
        let doc = docs.iter().find(|doc| doc.title == "report.pdf").unwrap();

        assert_eq!(doc.icon_name.as_deref(), Some("application-pdf"));
        assert_eq!(doc.kind_label.as_deref(), Some("PDF Document"));
    }

    #[test]
    fn test_index_all_sets_fallback_icon_for_unknown_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("mystery.unknownext");
        std::fs::write(&file_path, b"hello").unwrap();

        let source = FsSource::new(vec![tmp.path().to_path_buf()], Vec::new(), 1);
        let docs = source.index_all().unwrap();
        let doc = docs
            .iter()
            .find(|doc| doc.title == "mystery.unknownext")
            .unwrap();

        assert_eq!(doc.icon_name.as_deref(), Some("text-x-generic"));
        assert_eq!(doc.kind_label.as_deref(), Some("File"));
        assert_eq!(doc.relations.digest, RelationKeys::content_digest(b"hello"));
        assert_eq!(doc.relations.family.as_deref(), Some("mystery.unknownext"));
    }

    fn write_png(path: &Path, w: u32, h: u32) {
        let img = image::RgbImage::new(w, h);
        img.save_with_format(path, image::ImageFormat::Png).unwrap();
    }

    #[test]
    fn maybe_enqueue_ocr_skips_tiny_png() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("icon.png");
        write_png(&png, 32, 32);

        let caps = ExtractorCapabilities::all_available_no_timeout();
        let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
        let sink: Arc<dyn OcrEnqueue> = mock.clone();

        super::maybe_enqueue_ocr(&png, &caps, Some(sink.as_ref()), None, 256);
        assert!(
            mock.calls.lock().unwrap().is_empty(),
            "32x32 PNG must be filtered out at min=256"
        );
    }

    #[test]
    fn maybe_enqueue_ocr_enqueues_large_png() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("scan.png");
        write_png(&png, 512, 512);

        let caps = ExtractorCapabilities::all_available_no_timeout();
        let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
        let sink: Arc<dyn OcrEnqueue> = mock.clone();

        super::maybe_enqueue_ocr(&png, &caps, Some(sink.as_ref()), None, 256);
        assert_eq!(
            mock.calls.lock().unwrap().len(),
            1,
            "512x512 PNG must enqueue at min=256"
        );
    }

    #[test]
    fn maybe_enqueue_ocr_enqueues_pdf_regardless() {
        let tmp = tempfile::tempdir().unwrap();
        let pdf = tmp.path().join("tiny.pdf");
        std::fs::write(&pdf, vec![b'%'; 512]).unwrap();

        let caps = ExtractorCapabilities::all_available_no_timeout();
        let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
        let sink: Arc<dyn OcrEnqueue> = mock.clone();

        super::maybe_enqueue_ocr(&pdf, &caps, Some(sink.as_ref()), None, 2048);
        assert_eq!(
            mock.calls.lock().unwrap().len(),
            1,
            "PDFs must bypass the enqueue-side dimension pre-filter"
        );
    }

    #[test]
    fn maybe_enqueue_ocr_enqueues_on_unreadable_header() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("junk.png");
        std::fs::write(&png, vec![0xFFu8; 4096]).unwrap();

        let caps = ExtractorCapabilities::all_available_no_timeout();
        let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
        let sink: Arc<dyn OcrEnqueue> = mock.clone();

        super::maybe_enqueue_ocr(&png, &caps, Some(sink.as_ref()), None, 256);
        assert_eq!(
            mock.calls.lock().unwrap().len(),
            1,
            "decode error must fail-open (worker will dim-check)",
        );
    }

    #[test]
    fn maybe_enqueue_ocr_with_min_zero_preserves_v11_behaviour() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("icon.png");
        write_png(&png, 32, 32);

        let caps = ExtractorCapabilities::all_available_no_timeout();
        let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
        let sink: Arc<dyn OcrEnqueue> = mock.clone();

        super::maybe_enqueue_ocr(&png, &caps, Some(sink.as_ref()), None, 0);
        assert_eq!(
            mock.calls.lock().unwrap().len(),
            1,
            "min=0 must preserve v1.1 unconditional-enqueue behaviour",
        );
    }

    // Finding 2 regression guard: when a user-visible alias such as
    // `~/Documents` is a symlink into a canonical root like
    // `~/Nextcloud/Documents`, indexing the file through each path must
    // yield exactly one doc id. Until we switched to
    // `canonical_fs_doc_id`, the enqueue side saw `fs:<alias>/scan.png`
    // and the upsert side later recorded `fs:<canonical>/scan.png`,
    // producing double-OCR and a ghost row.
    #[test]
    fn maybe_enqueue_ocr_uses_canonical_doc_id_through_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let alias_dir = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real_dir, &alias_dir).unwrap();

        let real_png = real_dir.join("scan.png");
        write_png(&real_png, 512, 512);
        let alias_png = alias_dir.join("scan.png");

        let caps = ExtractorCapabilities::all_available_no_timeout();
        let mock: Arc<MockEnqueue> = Arc::new(MockEnqueue::default());
        let sink: Arc<dyn OcrEnqueue> = mock.clone();

        super::maybe_enqueue_ocr(&alias_png, &caps, Some(sink.as_ref()), None, 0);

        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "alias path must enqueue once");
        let (doc_id, _path, _mtime, _size, _ext) = &calls[0];
        assert_eq!(
            doc_id,
            &canonical_fs_doc_id(&real_png),
            "doc_id must canonicalize the symlinked ancestor",
        );
        assert_eq!(
            doc_id,
            &canonical_fs_doc_id(&alias_png),
            "alias and real paths must map to the same doc_id",
        );
    }

    #[test]
    fn incremental_removes_watcher_only_paths_missing_after_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gone.txt");
        let id = canonical_fs_doc_id(&path);
        let source = FsSource::new(vec![root.path().into()], vec![], 1);
        let mut manifest = Manifest::default();
        let ids = HashSet::from([id.clone(), "other:entry".into()]);
        let (docs, deleted) = source.index_incremental(&mut manifest, &ids).unwrap();
        assert!(docs.is_empty());
        assert_eq!(deleted, vec![id]);
        assert!(manifest.is_empty());
    }

    #[test]
    fn full_reindex_reuses_recognition_but_changed_scan_requires_ocr() {
        with_isolated_cache(|| {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("scan.png");
            std::fs::write(&path, b"scan").unwrap();
            let set_nanos = |nanos| {
                let time = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, nanos);
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
            };
            set_nanos(10_000);
            let mut manifest = Manifest::default();
            manifest.update(canonical_fs_path_str(&path), 1_700_000_000);
            let queue = Arc::new(MockEnqueue::default());
            let mut checker = MockHasBody::default();
            let id = canonical_fs_doc_id(&path);
            checker.has_body_for.insert(id.clone());
            let caps = Arc::new(ExtractorCapabilities::all_available_no_timeout());
            let source = FsSource::new_with_ocr(
                vec![root.path().into()],
                vec![],
                1,
                caps,
                Some(queue.clone()),
            )
            .with_body_checker(Some(Arc::new(checker)));
            let (docs, _) = source
                .index_incremental(&mut manifest, &HashSet::new())
                .unwrap();
            assert_eq!(docs[0].body.as_deref(), Some("recognized text"));
            assert!(queue.calls.lock().unwrap().is_empty());
            std::fs::write(&path, b"edit").unwrap();
            set_nanos(20_000);
            let (changed, _) = source
                .index_incremental(&mut manifest, &HashSet::from([id]))
                .unwrap();
            assert_eq!(changed.len(), 1);
            assert!(changed[0].body.is_none());
            assert_eq!(queue.calls.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn incremental_reindexes_when_manifest_says_unchanged_but_index_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path_a = tmp.path().join("a.txt");
        let path_b = tmp.path().join("b.txt");
        std::fs::write(&path_a, b"alpha").unwrap();
        std::fs::write(&path_b, b"beta").unwrap();

        let source = FsSource::new(vec![tmp.path().to_path_buf()], Vec::new(), 1);

        let mut manifest = Manifest::default();
        let all_ids: HashSet<String> = HashSet::new();
        let (docs, _deleted) = source.index_incremental(&mut manifest, &all_ids).unwrap();
        assert_eq!(docs.len(), 2, "first pass indexes both files");
        assert_eq!(manifest.len(), 2);

        let (docs_second, _) = source.index_incremental(&mut manifest, &all_ids).unwrap();
        assert_eq!(
            docs_second.len(),
            2,
            "index was empty so both files must be re-surfaced even with a populated manifest",
        );

        let indexed_ids: HashSet<String> = docs.iter().map(|d| d.id.0.clone()).collect();
        let (docs_third, _) = source
            .index_incremental(&mut manifest, &indexed_ids)
            .unwrap();
        assert_eq!(
            docs_third.len(),
            0,
            "once the index has the docs and nothing changed, nothing is re-indexed",
        );
    }
}
