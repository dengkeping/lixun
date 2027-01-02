//! Thunderbird attachments source — parse mbox files for attachments.

use crate::{mbox, message_identity};
use anyhow::{Context, Result, ensure};
use lixun_core::{
    Action, Category, DocId, Document, RelationKeys, RowMenuDef, RowMenuItem, RowMenuVerb,
    RowMenuVisibility,
};
use lixun_sources::mime_icons;
use mime_guess::Mime;
use std::path::PathBuf;

pub struct ThunderbirdAttachmentsSource {
    pub profile_path: PathBuf,
    pub max_attachment_bytes: u64,
}

impl ThunderbirdAttachmentsSource {
    pub fn new(profile_path: PathBuf, max_attachment_bytes: u64) -> Self {
        Self {
            profile_path,
            max_attachment_bytes,
        }
    }
}

fn attachment_metadata(mime: &str) -> (Option<String>, Option<String>) {
    let Ok(parsed_mime) = mime.parse::<Mime>() else {
        return (Some("mail-attachment".into()), Some("Attachment".into()));
    };

    let human = mime_icons::human_kind(&parsed_mime);
    (
        Some(mime_icons::mime_to_icon_name(&parsed_mime)),
        Some(format!("Attachment · {human}")),
    )
}

impl ThunderbirdAttachmentsSource {
    fn mailbox_roots(&self) -> [PathBuf; 2] {
        ["Mail", "ImapMail"].map(|name| self.profile_path.join(name))
    }

    pub fn index_all(&self) -> Result<Vec<Document>> {
        let mut docs = Vec::new();
        let mut available = false;
        for base in self.mailbox_roots() {
            if !base.try_exists()? {
                continue;
            }
            ensure!(base.is_dir(), "Invalid mailbox directory");
            available = true;
            for entry in walkdir::WalkDir::new(base) {
                let entry = entry.map_err(|_| anyhow::anyhow!("Cannot walk mailbox directory"))?;
                if entry.file_type().is_file()
                    || (entry.file_type().is_symlink() && entry.path().is_file())
                {
                    self.index_mailbox(entry.path(), &mut docs)?;
                }
            }
        }
        ensure!(available, "Mailbox directories unavailable");

        tracing::info!("Thunderbird attachments: {} documents", docs.len());
        Ok(docs)
    }

    fn decode_part(&self, part: &mbox::MboxPart, mailbox: &[u8]) -> Option<Vec<u8>> {
        if part.part_body_length > self.max_attachment_bytes {
            return None;
        }
        let start = usize::try_from(part.part_body_byte_offset).ok()?;
        let end = start.checked_add(usize::try_from(part.part_body_length).ok()?)?;
        let raw = mailbox.get(start..end)?;
        // Compare exactly the bytes returned by OpenEmbedded. In particular,
        // normalizing quoted-printable line endings would create false copies.
        lixun_core::embedded::decode_transfer_encoding(raw, part.encoding.as_mime_str())
            .ok()
            .filter(|bytes| bytes.len() as u64 <= self.max_attachment_bytes)
    }

    fn index_mailbox(&self, path: &std::path::Path, docs: &mut Vec<Document>) -> Result<()> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.ends_with(".msf") || name.starts_with('.') {
            return Ok(());
        }

        let mbox_bytes = std::fs::read(path).context("Cannot read mailbox")?;
        let parts = mbox::parse_mbox_parts_from_bytes(&mbox_bytes, path)?;

        for part in parts {
            let id = DocId(format!(
                "att:{}#{}",
                part.message_id
                    .clone()
                    .unwrap_or_else(|| mbox::fallback_id(&part.mbox_path, part.msg_byte_offset)),
                part.part_index
            ));

            let mut relations = RelationKeys {
                parent: part.message_id.as_deref().and_then(message_identity),
                family: RelationKeys::filename_family(&part.filename),
                ..Default::default()
            };
            let (body, extract_fail) = if let Some(decoded) = self.decode_part(&part, &mbox_bytes) {
                relations.digest = RelationKeys::content_digest(&decoded);
                let ext_hint = std::path::Path::new(&part.filename)
                    .extension()
                    .and_then(std::ffi::OsStr::to_str);
                match lixun_extract::cache::cached_extract_bytes(
                    &decoded,
                    ext_hint,
                    &lixun_extract::capabilities(),
                ) {
                    Ok(text) => (text, false),
                    Err(_) => (None, true),
                }
            } else {
                (None, true)
            };
            let (icon_name, kind_label) = attachment_metadata(&part.mime);

            docs.push(Document {
                id,
                relations,
                category: Category::Attachment,
                title: part.filename.clone(),
                subtitle: part
                    .subject
                    .clone()
                    .unwrap_or_else(|| "(no subject)".into()),
                icon_name,
                kind_label,
                body,
                path: part.mbox_path.to_string_lossy().to_string(),
                // Parent message date (R4): drives the GUI's
                // relative-date column and the recency ranking
                // multiplier. 0 = header absent/unparseable.
                mtime: part.date.unwrap_or(0),
                size: part.part_body_length,
                action: Action::OpenEmbedded {
                    container: part.mbox_path.clone(),
                    byte_offset: part.part_body_byte_offset,
                    length: part.part_body_length,
                    mime: part.mime.clone(),
                    encoding: part.encoding.as_mime_str().to_string(),
                    suggested_filename: part.filename.clone(),
                },
                extract_fail,
                sender: None,
                recipients: None,
                mime: Some(part.mime.clone()),
                source_instance: "builtin:tb_attachments".into(),
                secondary_action: part.message_id.as_ref().map(|mid| Action::OpenUri {
                    uri: format!("mid:{mid}"),
                }),
                extra: Vec::new(),
            });
        }
        Ok(())
    }
}

impl lixun_sources::source::IndexerSource for ThunderbirdAttachmentsSource {
    fn supports_sync(&self) -> bool {
        true
    }

    fn automatic_sync_available(&self) -> bool {
        self.mailbox_roots().iter().any(|base| base.is_dir())
    }

    fn kind(&self) -> &'static str {
        "tb_attachments"
    }

    fn relative_date_caption(&self) -> bool {
        true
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
                RowMenuItem {
                    label: "Open parent mail".into(),
                    verb: RowMenuVerb::Secondary,
                    visibility: RowMenuVisibility::RequiresSecondaryAction,
                },
            ],
        }
    }

    // A mailbox change requires an explicit scan. Do not register a watch
    // that would report a refresh without reading any attachments.
    fn reindex_on_schema_wipe(&self) -> bool {
        false
    }

    fn reindex_full(
        &self,
        ctx: &lixun_sources::source::SourceContext,
        sink: &dyn lixun_sources::source::MutationSink,
    ) -> Result<()> {
        // Read every available mailbox before replacing the old instance.
        let mut docs = self.index_all()?;
        sink.emit(lixun_sources::source::Mutation::DeleteSourceInstance {
            instance_id: ctx.instance_id.to_string(),
        })?;

        if !docs.is_empty() {
            for doc in &mut docs {
                doc.source_instance = ctx.instance_id.to_string();
            }
            sink.emit(lixun_sources::source::Mutation::UpsertMany(docs))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Capture;
    use base64::Engine;
    use lixun_sources::source::{IndexerSource, Mutation, SourceContext};
    use std::sync::{Mutex, OnceLock};
    use tempfile::tempdir;

    /// Serialises tests that mutate `XDG_CACHE_HOME` via `env::set_var`.
    /// Process-global env is shared across parallel cargo threads in this
    /// test binary; without serialisation two tests racing through
    /// `cached_extract_bytes` would step on each other's cache roots.
    static HOME_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn with_isolated_cache<F: FnOnce(&std::path::Path) -> R, R>(f: F) -> R {
        let lock = HOME_LOCK.get_or_init(|| Mutex::new(()));
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CACHE_HOME");
        unsafe {
            std::env::set_var("XDG_CACHE_HOME", tmp.path());
        }
        let result = f(tmp.path());
        unsafe {
            match prev_xdg {
                Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
                None => std::env::remove_var("XDG_CACHE_HOME"),
            }
        }
        result
    }

    #[test]
    fn sync_distinguishes_unavailable_directories_from_an_empty_mailbox() {
        let tmp = tempdir().unwrap();
        let source = ThunderbirdAttachmentsSource::new(tmp.path().into(), 1024);
        let ctx = SourceContext {
            instance_id: "attachments",
            state_dir: tmp.path(),
        };
        let sink = Capture::default();
        assert!(source.supports_sync());
        assert!(source.watch_paths(&ctx).unwrap().is_empty());
        assert!(!source.automatic_sync_available());
        assert!(source.sync(&ctx, &sink).is_err());
        std::fs::create_dir(tmp.path().join("Mail")).unwrap();
        assert!(source.automatic_sync_available());
        let invalid = tmp.path().join("ImapMail");
        std::fs::write(&invalid, b"invalid").unwrap();
        assert!(source.sync(&ctx, &sink).is_err());
        assert!(sink.0.lock().unwrap().is_empty());
        std::fs::remove_file(invalid).unwrap();
        source.sync(&ctx, &sink).unwrap();
        assert!(matches!(sink.0.into_inner().unwrap().as_slice(),
            [Mutation::DeleteSourceInstance { instance_id }] if instance_id == ctx.instance_id));
    }

    #[test]
    fn test_thunderbird_attachments_source_integration() {
        // index_all() writes extraction results into the XDG cache root, so
        // this must hold HOME_LOCK: a parallel test that has redirected
        // XDG_CACHE_HOME would otherwise receive our cache entries.
        with_isolated_cache(|_cache_root| {
            let dir = tempdir().unwrap();
            let profile = dir.path();
            let inbox_dir = profile.join("Mail").join("Local Folders");
            std::fs::create_dir_all(&inbox_dir).unwrap();

            let body = base64::engine::general_purpose::STANDARD.encode("UNIQUE_TEST_MARKER");
            let mbox = format!(
                "From alice@example.com Wed Jan 01 00:00:00 2025\nFrom: alice@example.com\nSubject: Searchable attachment\nMessage-ID: <integration@example.com>\nContent-Type: multipart/mixed; boundary=\"BB\"\nMIME-Version: 1.0\n\n--BB\nContent-Type: text/plain\n\nhello\n--BB\nContent-Type: text/plain; name=\"note.txt\"\nContent-Disposition: attachment; filename=\"note.txt\"\nContent-Transfer-Encoding: base64\n\n{body}\n--BB--\n"
            );
            std::fs::write(inbox_dir.join("Inbox"), mbox).unwrap();

            let source =
                ThunderbirdAttachmentsSource::new(profile.to_path_buf(), 100 * 1024 * 1024);
            let ctx = SourceContext {
                instance_id: "attachments",
                state_dir: profile,
            };
            let sink = Capture::default();
            source.sync(&ctx, &sink).unwrap();
            let events = sink.0.into_inner().unwrap();
            let [
                Mutation::DeleteSourceInstance { instance_id },
                Mutation::UpsertMany(docs),
            ] = events.as_slice()
            else {
                panic!("expected attachment replacement and upserts");
            };
            assert_eq!(instance_id, ctx.instance_id);
            let keys = &docs[0].relations;
            assert_eq!(keys.parent.as_deref(), Some("mid:integration@example.com"));
            assert_eq!(keys.family.as_deref(), Some("note.txt"));
            let saved = profile.join("Note_v2.txt");
            let bytes = b"UNIQUE_TEST_MARKER";
            std::fs::write(&saved, bytes).unwrap();
            let local = lixun_sources::fs::file_relations(&saved, bytes.len() as u64, 1024);
            assert!(keys.digest.is_some());
            assert_eq!(keys.digest, local.digest);
            assert_eq!(keys.family, local.family);
            let limited = ThunderbirdAttachmentsSource::new(profile.to_owned(), 1)
                .index_all()
                .unwrap();
            assert!(limited[0].relations.digest.is_none());
            assert_eq!(limited[0].relations.parent, keys.parent);
            assert_eq!(limited[0].relations.family, keys.family);
            assert!(
                docs.iter()
                    .all(|doc| doc.source_instance == ctx.instance_id)
            );

            assert!(docs.iter().any(|doc| {
                doc.body
                    .as_deref()
                    .is_some_and(|body| body.contains("UNIQUE_TEST_MARKER"))
            }));
        });
    }

    #[test]
    fn quoted_printable_digest_matches_the_opened_attachment_bytes() {
        with_isolated_cache(|_| {
            let dir = tempdir().unwrap();
            let path = dir.path().join("Inbox");
            let mailbox = concat!(
                "From alice@example.com Wed Jan 01 00:00:00 2025\n",
                "Message-ID: <Part.A+1@EXAMPLE.COM>\n",
                "Content-Type: multipart/mixed; boundary=BB\n\n",
                "--BB\nContent-Type: text/plain\n",
                "Content-Disposition: attachment; filename=\"note.txt\"\n",
                "Content-Transfer-Encoding: quoted-printable\n\nfirst=0D=0Asecond\n--BB--\n"
            );
            std::fs::write(&path, mailbox).unwrap();
            let source = ThunderbirdAttachmentsSource::new(dir.path().to_owned(), 1024);
            let mut docs = Vec::new();
            source.index_mailbox(&path, &mut docs).unwrap();
            let doc = &docs[0];
            assert_eq!(
                doc.relations.parent.as_deref(),
                Some("mid:Part.A+1@example.com")
            );
            let Action::OpenEmbedded {
                byte_offset,
                length,
                encoding,
                ..
            } = &doc.action
            else {
                panic!("expected embedded attachment");
            };
            let raw = &mailbox.as_bytes()[*byte_offset as usize..(*byte_offset + *length) as usize];
            let opened = lixun_core::embedded::decode_transfer_encoding(raw, encoding).unwrap();
            assert!(opened.starts_with(b"first\r\nsecond"));
            assert_eq!(doc.relations.digest, RelationKeys::content_digest(&opened));
        });
    }

    #[test]
    fn decoded_digest_survives_extraction_failure_but_invalid_headers_do_not_link() {
        with_isolated_cache(|_| {
            let dir = tempdir().unwrap();
            let path = dir.path().join("Inbox");
            let mailbox = concat!(
                "From alice@example.com Wed Jan 01 00:00:00 2025\n",
                "Message-ID: <broken@example.com\n",
                "Content-Type: multipart/mixed; boundary=BB\n\n",
                "--BB\nContent-Type: application/octet-stream\n",
                "Content-Disposition: attachment; filename=\"report.docx\"\n",
                "Content-Transfer-Encoding: base64\n\naGVsbG8=\n--BB--\n"
            );
            std::fs::write(&path, mailbox).unwrap();
            let source = ThunderbirdAttachmentsSource::new(dir.path().to_owned(), 1024);
            let mut docs = Vec::new();
            source.index_mailbox(&path, &mut docs).unwrap();
            let doc = &docs[0];
            assert!(doc.extract_fail);
            assert!(doc.body.is_none());
            assert!(doc.relations.parent.is_none());
            assert_eq!(doc.relations.digest, RelationKeys::content_digest(b"hello"));
        });
    }

    #[test]
    fn test_attachment_metadata_with_missing_mime_falls_back() {
        let (icon_name, kind_label) = attachment_metadata("");
        assert_eq!(icon_name.as_deref(), Some("mail-attachment"));
        assert_eq!(kind_label.as_deref(), Some("Attachment"));
    }

    #[test]
    fn test_attachment_metadata_with_pdf_mime_uses_helper() {
        let (icon_name, kind_label) = attachment_metadata("application/pdf");
        assert_eq!(icon_name.as_deref(), Some("application-pdf"));
        assert_eq!(kind_label.as_deref(), Some("Attachment · PDF Document"));
    }

    #[test]
    fn attachment_with_message_id_has_openuri_secondary() {
        // Holds HOME_LOCK — see test_thunderbird_attachments_source_integration.
        with_isolated_cache(|_cache_root| {
            let dir = tempdir().unwrap();
            let profile = dir.path();
            let inbox_dir = profile.join("Mail").join("Local Folders");
            std::fs::create_dir_all(&inbox_dir).unwrap();

            let body = base64::engine::general_purpose::STANDARD.encode("payload");
            let mbox = format!(
                "From alice@example.com Wed Jan 01 00:00:00 2025\nFrom: alice@example.com\nSubject: With id\nMessage-ID: <mid-present@example.com>\nContent-Type: multipart/mixed; boundary=\"BB\"\nMIME-Version: 1.0\n\n--BB\nContent-Type: text/plain\n\nhi\n--BB\nContent-Type: text/plain; name=\"a.txt\"\nContent-Disposition: attachment; filename=\"a.txt\"\nContent-Transfer-Encoding: base64\n\n{body}\n--BB--\n"
            );
            std::fs::write(inbox_dir.join("Inbox"), mbox).unwrap();

            let source =
                ThunderbirdAttachmentsSource::new(profile.to_path_buf(), 100 * 1024 * 1024);
            let docs = source.index_all().unwrap();
            let attachment = docs
                .iter()
                .find(|d| matches!(d.category, Category::Attachment))
                .expect("attachment document present");
            match &attachment.secondary_action {
                Some(Action::OpenUri { uri }) => {
                    assert_eq!(uri, "mid:mid-present@example.com");
                }
                other => panic!("expected OpenUri secondary, got {:?}", other),
            }
        });
    }

    #[test]
    fn attachment_without_message_id_has_no_secondary() {
        // Holds HOME_LOCK — see test_thunderbird_attachments_source_integration.
        with_isolated_cache(|_cache_root| {
            let dir = tempdir().unwrap();
            let profile = dir.path();
            let inbox_dir = profile.join("Mail").join("Local Folders");
            std::fs::create_dir_all(&inbox_dir).unwrap();

            let body = base64::engine::general_purpose::STANDARD.encode("payload");
            let mbox = format!(
                "From alice@example.com Wed Jan 01 00:00:00 2025\nFrom: alice@example.com\nSubject: No id\nContent-Type: multipart/mixed; boundary=\"BB\"\nMIME-Version: 1.0\n\n--BB\nContent-Type: text/plain\n\nhi\n--BB\nContent-Type: text/plain; name=\"a.txt\"\nContent-Disposition: attachment; filename=\"a.txt\"\nContent-Transfer-Encoding: base64\n\n{body}\n--BB--\n"
            );
            std::fs::write(inbox_dir.join("Inbox"), mbox).unwrap();

            let source =
                ThunderbirdAttachmentsSource::new(profile.to_path_buf(), 100 * 1024 * 1024);
            let docs = source.index_all().unwrap();
            let attachment = docs
                .iter()
                .find(|d| matches!(d.category, Category::Attachment))
                .expect("attachment document present");
            assert!(
                attachment.secondary_action.is_none(),
                "expected no secondary when Message-ID header absent, got {:?}",
                attachment.secondary_action
            );
            assert!(attachment.relations.parent.is_none());
        });
    }

    #[test]
    fn attachment_mtime_comes_from_parent_message_date() {
        // Holds HOME_LOCK — see test_thunderbird_attachments_source_integration.
        with_isolated_cache(|_cache_root| {
            let dir = tempdir().unwrap();
            let profile = dir.path();
            let inbox_dir = profile.join("Mail").join("Local Folders");
            std::fs::create_dir_all(&inbox_dir).unwrap();

            let body = base64::engine::general_purpose::STANDARD.encode("payload");
            let mbox = format!(
                "From alice@example.com Fri Nov 01 10:00:00 2024\nFrom: alice@example.com\nSubject: Dated mail\nDate: Fri, 01 Nov 2024 10:00:00 +0000\nMessage-ID: <dated-att@example.com>\nContent-Type: multipart/mixed; boundary=\"BB\"\nMIME-Version: 1.0\n\n--BB\nContent-Type: text/plain\n\nhi\n--BB\nContent-Type: text/plain; name=\"a.txt\"\nContent-Disposition: attachment; filename=\"a.txt\"\nContent-Transfer-Encoding: base64\n\n{body}\n--BB--\n"
            );
            std::fs::write(inbox_dir.join("Inbox"), mbox).unwrap();

            let source =
                ThunderbirdAttachmentsSource::new(profile.to_path_buf(), 100 * 1024 * 1024);
            let docs = source.index_all().unwrap();
            let attachment = docs
                .iter()
                .find(|d| matches!(d.category, Category::Attachment))
                .expect("attachment document present");
            // 2024-11-01T10:00:00Z from the parent Date header (R4).
            assert_eq!(attachment.mtime, 1_730_455_200);
            assert!(attachment.size > 0, "size carries the part byte length");
        });
    }

    #[test]
    fn attachment_bytes_cache_hits_on_identical_reindex() {
        with_isolated_cache(|cache_root| {
            let dir = tempdir().unwrap();
            let profile = dir.path();
            let inbox_dir = profile.join("Mail").join("Local Folders");
            std::fs::create_dir_all(&inbox_dir).unwrap();

            let payload = base64::engine::general_purpose::STANDARD.encode("HIT_TEST_MARKER");
            let mbox = format!(
                "From alice@example.com Wed Jan 01 00:00:00 2025\nFrom: alice@example.com\nSubject: Cache hit test\nMessage-ID: <cache-hit@example.com>\nContent-Type: multipart/mixed; boundary=\"BB\"\nMIME-Version: 1.0\n\n--BB\nContent-Type: text/plain\n\nhello\n--BB\nContent-Type: text/plain; name=\"a.txt\"\nContent-Disposition: attachment; filename=\"a.txt\"\nContent-Transfer-Encoding: base64\n\n{payload}\n--BB--\n"
            );
            std::fs::write(inbox_dir.join("Inbox"), mbox).unwrap();

            let source =
                ThunderbirdAttachmentsSource::new(profile.to_path_buf(), 100 * 1024 * 1024);

            let count_cache_entries = || -> usize {
                walkdir::WalkDir::new(cache_root.join("lixun/extract/v1"))
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_file())
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|n| n.ends_with(".txt.zst"))
                    })
                    .count()
            };

            assert_eq!(count_cache_entries(), 0, "cache starts empty");
            let docs1 = source.index_all().unwrap();
            let entries_after_first = count_cache_entries();
            assert!(entries_after_first >= 1, "first run should populate cache");

            let docs2 = source.index_all().unwrap();
            let entries_after_second = count_cache_entries();
            assert_eq!(
                entries_after_second, entries_after_first,
                "second identical run must not add new cache entries (HIT expected)"
            );

            let body1 = docs1
                .iter()
                .find(|d| matches!(d.category, Category::Attachment))
                .and_then(|d| d.body.clone());
            let body2 = docs2
                .iter()
                .find(|d| matches!(d.category, Category::Attachment))
                .and_then(|d| d.body.clone());
            assert_eq!(body1, body2, "cached body must be identical across runs");
            assert!(
                body1
                    .as_deref()
                    .is_some_and(|b| b.contains("HIT_TEST_MARKER")),
                "body must contain the test marker payload, got {body1:?}"
            );
        });
    }
}
