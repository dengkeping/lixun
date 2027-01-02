//! Explain one path using the current policy and previously committed state.
//! Never run an extractor, initialize the queue or start an index writer.
use anyhow::Result;
use lixun_core::paths::canonical_fs_doc_id;
use lixun_daemon::{blocklist::Blocklist, config::Config, sources_glue::SourcesGlue};
use lixun_extract::ocr_queue::{OCR_MAX_ATTEMPTS, OcrQueueRow, inspect_job};
use lixun_index::{IndexedDocumentState, inspect_document};
use std::{fs::Metadata, path::Path, sync::Arc, time::UNIX_EPOCH};

pub(super) fn check(path: &Path) -> Result<()> {
    let config = Config::load()?;
    for line in explain(path, config)? {
        println!("{line}");
    }
    Ok(())
}

fn explain(path: &Path, config: Config) -> Result<Vec<String>> {
    let path = std::path::absolute(path)?;
    let glue = SourcesGlue::new(Arc::new(config));
    let source = glue.build_fs_source()?;
    let policy = source.path_policy();
    // Apply rules to the requested spelling before resolving its document id.
    if let Some(reason) = policy.reason(&path) {
        return Ok(vec![format!("EXCLUDED by {reason}")]);
    }

    let mut lines = vec!["NOT EXCLUDED".into()];
    let metadata = match path.metadata() {
        Ok(md) => md,
        Err(error) => {
            lines.push(format!("Path: {error}"));
            return Ok(lines);
        }
    };
    if policy.is_root(&path) {
        lines.push("Scan: the root itself is skipped when walking this directory".into());
    } else if !metadata.is_file() && !metadata.is_dir() {
        lines.push("Scan: skipped (neither a file nor a directory)".into());
        return Ok(lines);
    } else if metadata.is_dir() {
        lines.push("Scan: directory name and path only".into());
    } else if metadata.len() > source.max_file_size_mb.saturating_mul(1024 * 1024) {
        lines.push(format!(
            "Scan: name and path only ({} bytes, limit {} MiB)",
            metadata.len(),
            source.max_file_size_mb
        ));
    }
    if path
        .ancestors()
        .take_while(|p| !policy.is_root(p))
        .any(Path::is_symlink)
    {
        lines.push("Scan: nested symlinks are skipped. Showing the target's state.".into());
    }

    let id = canonical_fs_doc_id(&path);
    let state = &glue.config.state_dir;
    if let Some(note) = visibility_status(state, &id) {
        lines.push(note);
    }
    let index = match inspect_document(&state.join("index"), &id) {
        Ok(Some(doc)) => index_status(&doc, &metadata),
        Ok(None) => "Index: no entry in the published index".into(),
        Err(error) => format!("Index: unavailable ({error})"),
    };
    lines.push(index);
    if metadata.is_file() && is_ocr_candidate(&path) {
        lines.push(ocr_status(&glue.config, &id, &metadata));
    }
    Ok(lines)
}

fn visibility_status(state: &Path, id: &str) -> Option<String> {
    match Blocklist::try_load(state) {
        Ok(list) if list.contains(id) => {
            Some("Visibility: hidden from results (see lixun-cli hidden list)".into())
        }
        Err(error) => Some(format!("Visibility: unavailable ({error})")),
        _ => None,
    }
}

fn is_ocr_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| lixun_extract::ocr::is_ocr_candidate(&ext.to_ascii_lowercase()))
}

fn ocr_status(config: &Config, id: &str, metadata: &Metadata) -> String {
    let status = match inspect_job(&config.state_dir.join("ocr-queue.db"), id) {
        Ok(Some(job)) => job_status(&job, metadata),
        Ok(None) => "no queued job".into(),
        Err(error) => format!("queue unavailable ({error})"),
    };
    if config.ocr.enabled {
        format!("OCR: {status}")
    } else {
        format!("OCR: {status} (disabled in config)")
    }
}

fn index_status(doc: &IndexedDocumentState, metadata: &Metadata) -> String {
    let text = if doc.extract_fail {
        "name and path only (read or text extraction failed)"
    } else if doc.has_body {
        "name, path and text indexed"
    } else {
        "name and path only (no text stored)"
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    if doc.size != metadata.len() || modified.is_some_and(|d| d.as_secs() as i64 != doc.mtime) {
        format!("Index: stale entry — {text}")
    } else {
        format!("Index: {text}")
    }
}

fn job_status(job: &OcrQueueRow, metadata: &Metadata) -> String {
    if !job.matches_file(metadata) {
        return "stale job for a different file version".into();
    }
    let status = if job.attempts >= OCR_MAX_ATTEMPTS {
        "failed (retry limit reached)"
    } else {
        "pending"
    };
    let mut summary = format!("{status}, attempts {}/{OCR_MAX_ATTEMPTS}", job.attempts);
    if let Some(error) = &job.last_error {
        // Bound and escape untrusted output from external extractors.
        let short: String = error.chars().take(200).collect();
        summary.push_str(&format!(", last error {short:?}"));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_extract::ocr_queue::OcrQueue;
    use std::{fs, os::unix::fs::symlink};

    fn profile(root: &Path) -> Config {
        Config {
            roots: vec![root.into()],
            state_dir: root.join("state"),
            max_file_size_mb: 1,
            exclude: vec!["excluded".into()],
            ..Default::default()
        }
    }

    #[test]
    fn check_applies_rules_before_opening_stores_and_reports_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let report = |path: &Path| explain(path, profile(root)).unwrap().join("\n");
        let path = root.join("large.txt");
        let file = fs::File::create(&path).unwrap();
        file.set_len(1024 * 1024).unwrap();
        assert!(!report(&path).contains("limit"));
        file.set_len(1024 * 1024 + 1).unwrap();
        let result = report(&path);
        assert!(result.contains("limit 1 MiB"));
        assert!(result.contains("Index: unavailable"));
        let alias = root.join("excluded");
        symlink(&path, &alias).unwrap();
        assert_eq!(report(&alias), "EXCLUDED by substring excluded");
        assert!(report(root).contains("root itself is skipped"));
        assert!(report(&root.join("missing")).contains("Path: "));
        assert!(!root.join("state").exists());
    }

    #[test]
    fn check_reports_the_queued_version_and_never_resets_retries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let image = root.join("scan.PNG");
        fs::write(&image, [0; 80]).unwrap();
        let md = image.metadata().unwrap();
        let id = canonical_fs_doc_id(&image);
        let mtime = md.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
        let mut job = OcrQueueRow::new(
            &id,
            image.to_str().unwrap(),
            mtime.as_secs() as i64,
            md.len(),
            "png",
        );
        let state = profile(root).state_dir;
        fs::create_dir(&state).unwrap();
        let queue = OcrQueue::open(state.join("ocr-queue.db")).unwrap();
        let report = || {
            let mut config = profile(root);
            config.ocr.enabled = true;
            explain(&image, config).unwrap().join("\n")
        };
        assert!(report().contains("no queued job"));
        assert!(queue.is_empty().unwrap());
        queue.enqueue(job.clone()).unwrap();
        assert!(report().contains("OCR: pending"));
        for _ in 0..OCR_MAX_ATTEMPTS {
            queue.mark_failure(&id, "timeout\nretry").unwrap();
        }
        let result = report();
        assert!(result.contains("retry limit reached"));
        assert!(result.contains("timeout\\nretry"));
        assert_eq!(queue.stats(OCR_MAX_ATTEMPTS).unwrap().failed, 1);
        job.mtime_nanos = Some(mtime.subsec_nanos() ^ 1);
        queue.enqueue(job).unwrap();
        assert!(report().contains("stale job"));
        assert_eq!(queue.len().unwrap(), 1);
    }
}
