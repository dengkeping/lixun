//! Abstract body-presence check so `FsSource` can skip OCR enqueue
//! for documents whose body was already recovered in a prior pass,
//! without pulling in the concrete `lixun-indexer::SearchHandle` (and
//! its tokio runtime + spawn_blocking machinery). The daemon supplies
//! an adapter that bridges this trait to the real `SearchHandle`;
//! tests supply a simple mock.
//!
//! AGENTS.md modularity rule: domain-specific infrastructure (the
//! Tantivy reader, the tokio runtime that wraps it) must not leak
//! into the neutral sources layer, and this trait is the minimal
//! seam that keeps the boundary clean.
//!
//! The trait is intentionally **synchronous** because
//! `maybe_enqueue_ocr` runs on rayon worker threads — which are not
//! tokio workers — so the daemon adapter can safely drive the async
//! `SearchHandle::has_body` via `tokio::runtime::Handle::block_on`.

use anyhow::Result;

/// Synchronous lookups against the committed index. Only the versioned
/// lookup can supply text to a new document. A path alone can refer to
/// different content after an overwrite.
pub trait HasBody: Send + Sync {
    fn has_body(&self, doc_id: &str) -> Result<bool>;

    /// Read a previous extraction only if the indexed snapshot matches.
    /// Implementations without metadata must conservatively return None.
    fn get_body_if_current(
        &self,
        _doc_id: &str,
        _mtime: i64,
        _size: u64,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Fetch the currently-indexed body text for `doc_id`, if any.
    /// Default implementation returns `Ok(None)`; adapters that can
    /// serve the body (e.g. the daemon's `SearchHandle` wrapper)
    /// override it.
    fn get_body(&self, _doc_id: &str) -> Result<Option<String>> {
        Ok(None)
    }
}
