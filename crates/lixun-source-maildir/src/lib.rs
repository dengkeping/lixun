pub mod walk;

mod factory;

pub use factory::MaildirFactory;

use anyhow::Result;
use lixun_core::{
    Action, Category, DocId, Document, ExtraFieldValue, PluginFieldSpec, PluginFieldType,
    PluginValue, RelationKeys, RowMenuDef, RowMenuItem, RowMenuVerb, TextTokenizer,
};
use lixun_sources::source::{
    IndexerSource, Mutation, MutationSink, SourceContext, SourceEvent, SourceEventKind, WatchSpec,
};
use std::path::{Path, PathBuf};

pub const MAILDIR_FIELDS: &[PluginFieldSpec] = &[
    PluginFieldSpec {
        schema_name: "maildir_folder",
        query_alias: Some("folder"),
        ty: PluginFieldType::Keyword,
        stored: true,
        default_search: false,
        boost: 0.0,
    },
    PluginFieldSpec {
        schema_name: "maildir_flags",
        query_alias: Some("flags"),
        ty: PluginFieldType::Keyword,
        stored: true,
        default_search: false,
        boost: 0.0,
    },
    PluginFieldSpec {
        schema_name: "maildir_from",
        query_alias: Some("from"),
        ty: PluginFieldType::Text {
            tokenizer: TextTokenizer::Spotlight,
        },
        stored: true,
        default_search: true,
        boost: 3.0,
    },
    PluginFieldSpec {
        schema_name: "maildir_to",
        query_alias: Some("to"),
        ty: PluginFieldType::Text {
            tokenizer: TextTokenizer::Spotlight,
        },
        stored: true,
        default_search: true,
        boost: 2.5,
    },
];

pub struct MaildirSource {
    pub roots: Vec<PathBuf>,
    pub open_cmd: Vec<String>,
}

impl MaildirSource {
    pub fn new(roots: Vec<PathBuf>, open_cmd: Vec<String>) -> Self {
        Self { roots, open_cmd }
    }

    fn find_root_for(&self, msg_path: &Path) -> Option<&Path> {
        self.roots
            .iter()
            .find(|r| msg_path.starts_with(r))
            .map(std::path::PathBuf::as_path)
    }

    fn parse_message(&self, root: &Path, msg_path: &Path) -> Result<Option<Document>> {
        let bytes = match std::fs::read(msg_path) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("maildir: skipping unreadable {}: {}", msg_path.display(), e);
                return Ok(None);
            }
        };

        let parsed = match mailparse::parse_mail(&bytes) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    "maildir: skipping unparseable {}: {}",
                    msg_path.display(),
                    e
                );
                return Ok(None);
            }
        };

        let header = |name: &str| -> Option<String> {
            parsed
                .headers
                .iter()
                .find(|h| h.get_key_ref().eq_ignore_ascii_case(name))
                .map(|h| h.get_value())
        };

        let subject = header("Subject").unwrap_or_else(|| "(no subject)".into());
        let from = header("From").unwrap_or_default();
        let to = header("To").unwrap_or_default();
        let cc = header("Cc").unwrap_or_default();
        let recipients_all = if cc.is_empty() {
            to.clone()
        } else {
            format!("{}, {}", to, cc)
        };

        let header_message_id = header("Message-ID").unwrap_or_default();
        let message_id = strip_angle_brackets(&header_message_id);

        let body_text = message_text(&parsed).unwrap_or_default();
        let mtime = header("Date")
            .and_then(|date| mailparse::dateparse(&date).ok())
            .or_else(|| {
                let modified = msg_path.metadata().ok()?.modified().ok()?;
                Some(
                    modified
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()?
                        .as_secs() as i64,
                )
            })
            .unwrap_or_default();

        let filename_str = msg_path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("")
            .to_string();
        let folder = walk::derive_folder(root, msg_path);
        let flags = walk::parse_flags(&filename_str);

        let path_str = msg_path.to_string_lossy().to_string();
        let doc_id = format!("maildir:{}", path_str);

        let action = if !self.open_cmd.is_empty() {
            let rendered: Vec<String> = self
                .open_cmd
                .iter()
                .map(|s| {
                    s.replace("{folder}", &folder)
                        .replace("{path}", &path_str)
                        .replace("{message_id}", &message_id)
                })
                .collect();
            Action::Exec {
                cmdline: rendered,
                working_dir: None,
                terminal: false,
            }
        } else {
            Action::OpenFile {
                path: msg_path.to_path_buf(),
            }
        };

        let mut extra: Vec<ExtraFieldValue> = Vec::new();
        extra.push(ExtraFieldValue {
            field: "maildir_folder",
            value: PluginValue::Text(folder.clone()),
        });
        for f in &flags {
            extra.push(ExtraFieldValue {
                field: "maildir_flags",
                value: PluginValue::Text((*f).to_string()),
            });
        }
        if !from.is_empty() {
            extra.push(ExtraFieldValue {
                field: "maildir_from",
                value: PluginValue::Text(from.clone()),
            });
        }
        if !recipients_all.is_empty() {
            extra.push(ExtraFieldValue {
                field: "maildir_to",
                value: PluginValue::Text(recipients_all.clone()),
            });
        }

        Ok(Some(Document {
            id: DocId(doc_id),
            relations: RelationKeys {
                identity: message_identity(&message_id),
                ..Default::default()
            },
            category: Category::Mail,
            title: subject.clone(),
            subtitle: from.clone(),
            icon_name: Some("mail-message".into()),
            kind_label: Some("Email".into()),
            body: if body_text.is_empty() {
                None
            } else {
                Some(body_text)
            },
            path: path_str,
            mtime,
            size: bytes.len() as u64,
            action,
            extract_fail: false,
            sender: if from.is_empty() { None } else { Some(from) },
            recipients: if recipients_all.is_empty() {
                None
            } else {
                Some(recipients_all)
            },
            mime: None,
            source_instance: String::new(),
            secondary_action: Some(Action::CopyText { text: subject }),
            extra,
        }))
    }
}

/// Select one representation per alternative and skip attached files.
fn message_text(part: &mailparse::ParsedMail<'_>) -> Option<String> {
    if part.get_content_disposition().disposition == mailparse::DispositionType::Attachment
        || part.ctype.params.contains_key("name")
    {
        return None;
    }
    let text = match part.ctype.mimetype.as_str() {
        "text/plain" => part.get_body().ok()?,
        "text/html" => html2text::from_read(part.get_body().ok()?.as_bytes(), 120),
        "multipart/alternative" => {
            return part
                .subparts
                .iter()
                .filter(|p| p.ctype.mimetype == "text/plain")
                .chain(
                    part.subparts
                        .iter()
                        .filter(|p| p.ctype.mimetype != "text/plain"),
                )
                .find_map(message_text);
        }
        "multipart/related" => return message_text(part.subparts.first()?),
        mime if mime.starts_with("multipart/") => part
            .subparts
            .iter()
            .filter_map(message_text)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Only dot-atom Message-IDs are shared across stores. Local keys are
/// mailbox-specific and the local part of a Message-ID is case-sensitive.
fn message_identity(id: &str) -> Option<String> {
    let (local, domain) = id.split_once('@')?;
    let valid_atom = |atom: &str| {
        !atom.is_empty()
            && atom
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b))
    };
    local
        .split('.')
        .chain(domain.split('.'))
        .all(valid_atom)
        .then(|| format!("mid:{local}@{}", domain.to_ascii_lowercase()))
}

fn strip_angle_brackets(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('<') && t.ends_with('>') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn maildir_doc_id_for(path: &Path) -> String {
    format!("maildir:{}", path.to_string_lossy())
}

impl IndexerSource for MaildirSource {
    fn supports_sync(&self) -> bool {
        true
    }

    fn kind(&self) -> &'static str {
        "maildir"
    }

    fn extra_fields(&self) -> &'static [PluginFieldSpec] {
        MAILDIR_FIELDS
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
                    label: "Copy subject".into(),
                    verb: RowMenuVerb::Secondary,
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

    fn watch_paths(&self, _ctx: &SourceContext) -> Result<Vec<WatchSpec>> {
        Ok(self
            .roots
            .iter()
            .filter(|p| p.exists())
            .map(|p| WatchSpec {
                path: p.clone(),
                recursive: true,
            })
            .collect())
    }

    fn on_fs_events(
        &self,
        ctx: &SourceContext,
        events: &[SourceEvent],
        sink: &dyn MutationSink,
    ) -> Result<()> {
        for event in events {
            if let SourceEventKind::Renamed { from } = &event.kind
                && walk::is_message_path(from)
                && self.find_root_for(from).is_some()
            {
                sink.emit(Mutation::Delete {
                    doc_id: maildir_doc_id_for(from),
                })?;
            }
            if !walk::is_message_path(&event.path) {
                continue;
            }
            let Some(root) = self.find_root_for(&event.path) else {
                continue;
            };
            if matches!(event.kind, SourceEventKind::Removed) {
                sink.emit(Mutation::Delete {
                    doc_id: maildir_doc_id_for(&event.path),
                })?;
            } else if let Some(mut doc) = self.parse_message(root, &event.path)? {
                doc.source_instance = ctx.instance_id.to_string();
                sink.emit(Mutation::Upsert(Box::new(doc)))?;
            }
        }
        Ok(())
    }

    fn reconcile_on_startup(&self) -> bool {
        true
    }

    fn reindex_full(&self, ctx: &SourceContext, sink: &dyn MutationSink) -> Result<()> {
        // Check every root before replacing an instance, including on warm start.
        let paths = self
            .roots
            .iter()
            .map(|root| {
                anyhow::ensure!(
                    root.is_dir(),
                    "maildir root unavailable: {}",
                    root.display()
                );
                Ok((root, walk::walk_messages(root)?))
            })
            .collect::<Result<Vec<_>>>()?;
        let instance_id = ctx.instance_id.to_string();
        sink.emit(Mutation::DeleteSourceInstance {
            instance_id: instance_id.clone(),
        })?;

        const BATCH: usize = 500;
        let mut batch: Vec<Document> = Vec::with_capacity(BATCH);
        let mut count = 0usize;
        for (root, messages) in paths {
            for msg_path in messages {
                if let Some(mut doc) = self.parse_message(root, &msg_path)? {
                    doc.source_instance = instance_id.clone();
                    batch.push(doc);
                    count += 1;
                    if batch.len() >= BATCH {
                        sink.emit(Mutation::UpsertMany(std::mem::take(&mut batch)))?;
                    }
                }
            }
        }
        if !batch.is_empty() {
            sink.emit(Mutation::UpsertMany(batch))?;
        }
        tracing::info!(
            "maildir source '{}': reindex_full emitted {} docs",
            ctx.instance_id,
            count
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct CaptureSink(Mutex<Vec<Mutation>>);

    impl MutationSink for CaptureSink {
        fn emit(&self, m: Mutation) -> Result<()> {
            self.0.lock().unwrap().push(m);
            Ok(())
        }
    }

    fn write_message(dir: &Path, filename: &str, content: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(filename);
        std::fs::write(&path, content).unwrap();
        path
    }

    const BASIC_EML: &str = "From: alice@example.com\r\nTo: bob@example.com, carol@example.com\r\nSubject: Weekly sync\r\nMessage-ID: <week-1@example.com>\r\n\r\nSee you tomorrow.\r\n";

    #[test]
    fn message_identity_preserves_local_case_and_rejects_invalid_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let source = MaildirSource::new(vec![tmp.path().to_owned()], vec![]);
        for (value, expected) in [
            ("<Part.A+1@EXAMPLE.COM>", Some("mid:Part.A+1@example.com")),
            ("<42>", None),
            ("<a@b> <c@d>", None),
            ("<a..b@domain>", None),
            ("<a@domain", None),
        ] {
            let message = format!("Message-ID: {value}\r\n\r\nBody");
            let path = write_message(&tmp.path().join("cur"), "example:2,S", &message);
            let doc = source.parse_message(tmp.path(), &path).unwrap().unwrap();
            assert_eq!(doc.relations.identity.as_deref(), expected, "{value}");
        }
    }

    #[test]
    fn nested_mail_prefers_plain_text_skips_attachments_and_copies_subject() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_message(
            &tmp.path().join("cur"),
            "example:2,S",
            concat!(
                "Date: Thu, 01 Jan 1970 10:30:00 +0200\r\nSubject: A subject\r\n",
                "Content-Type: multipart/mixed; boundary=outer\r\n\r\n",
                "--outer\r\nContent-Type: multipart/alternative; boundary=inner\r\n\r\n",
                "--inner\r\nContent-Type: text/html\r\n\r\n<b>duplicate</b>\r\n",
                "--inner\r\nContent-Type: text/plain\r\n\r\nindexed words\r\n--inner--\r\n",
                "--outer\r\nContent-Type: text/plain\r\nContent-Disposition: attachment\r\n\r\n",
                "attachment words\r\n--outer--\r\n"
            ),
        );
        let source = MaildirSource::new(vec![tmp.path().to_owned()], vec![]);
        let doc = source.parse_message(tmp.path(), &path).unwrap().unwrap();
        assert_eq!(doc.body.unwrap().trim(), "indexed words");
        assert_eq!(doc.mtime, 30600);
        assert!(
            matches!(doc.secondary_action, Some(Action::CopyText { text }) if text == "A subject")
        );
        assert!(matches!(
            source.row_menu().items[1].verb,
            RowMenuVerb::Secondary
        ));
    }

    #[test]
    fn html_mail_uses_file_time_without_a_date() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_message(
            &tmp.path().join("new"),
            "example",
            "Content-Type: text/html\r\n\r\n<p>Visible</p>",
        );
        let source = MaildirSource::new(vec![tmp.path().to_owned()], vec![]);
        let doc = source.parse_message(tmp.path(), &path).unwrap().unwrap();
        assert_eq!(doc.body.unwrap().trim(), "Visible");
        assert!(doc.relations.identity.is_none());
        assert!(doc.mtime > 0);
    }

    #[test]
    fn offline_root_preserves_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let online = tmp.path().join("online");
        write_message(&online.join("cur"), "1.M.host:2,S", BASIC_EML);
        let source = MaildirSource::new(vec![online, tmp.path().join("offline")], vec![]);
        let ctx = SourceContext {
            instance_id: "inbox",
            state_dir: tmp.path(),
        };
        let sink = CaptureSink(Mutex::new(Vec::new()));
        assert!(source.supports_sync());
        assert!(source.sync(&ctx, &sink).is_err());
        assert!(source.reindex_full(&ctx, &sink).is_err());
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn reindex_full_emits_delete_then_upsert() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Mail");
        let inbox_cur = root.join("INBOX").join("cur");
        write_message(&inbox_cur, "1.M.host:2,S", BASIC_EML);

        let source = MaildirSource::new(vec![root.clone()], vec![]);
        let state = tempfile::tempdir().unwrap();
        let ctx = SourceContext {
            instance_id: "personal-mail",
            state_dir: state.path(),
        };
        let sink = CaptureSink(Mutex::new(Vec::new()));
        source.reindex_full(&ctx, &sink).unwrap();

        let mutations = sink.0.into_inner().unwrap();
        assert_eq!(
            mutations.len(),
            2,
            "expected DeleteSourceInstance + 1 UpsertMany"
        );
        assert!(matches!(
            &mutations[0],
            Mutation::DeleteSourceInstance { instance_id } if instance_id == ctx.instance_id
        ));
        let Mutation::UpsertMany(docs) = &mutations[1] else {
            panic!("expected UpsertMany");
        };
        assert_eq!(docs.len(), 1);
        let doc = &docs[0];
        assert_eq!(doc.title, "Weekly sync");
        assert_eq!(
            doc.relations.identity.as_deref(),
            Some("mid:week-1@example.com")
        );
        assert_eq!(doc.sender.as_deref(), Some("alice@example.com"));
        assert_eq!(doc.source_instance, "personal-mail");
        assert!(doc.extra.iter().any(|v| v.field == "maildir_folder"
            && matches!(&v.value, PluginValue::Text(s) if s == "INBOX")));
        assert!(doc.extra.iter().any(|v| v.field == "maildir_flags"
            && matches!(&v.value, PluginValue::Text(s) if s == "seen")));
    }

    #[test]
    fn move_from_cur_to_tmp_removes_only_the_visible_message() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let source = MaildirSource::new(vec![root.to_owned()], vec![]);
        let ctx = SourceContext {
            instance_id: "inbox",
            state_dir: root,
        };
        let sink = CaptureSink(Mutex::new(Vec::new()));
        let from = root.join("cur/old");
        let moved = SourceEvent {
            path: root.join("tmp/new"),
            kind: SourceEventKind::Renamed { from: from.clone() },
        };
        source.on_fs_events(&ctx, &[moved], &sink).unwrap();
        assert!(
            matches!(&sink.0.into_inner().unwrap()[..], [Mutation::Delete { doc_id }] if doc_id == &maildir_doc_id_for(&from))
        );
    }

    #[test]
    fn on_fs_events_removed_emits_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Mail");
        let cur = root.join("INBOX").join("cur");
        std::fs::create_dir_all(&cur).unwrap();
        let ghost = cur.join("99.M.host:2,");

        let source = MaildirSource::new(vec![root.clone()], vec![]);
        let state = tempfile::tempdir().unwrap();
        let ctx = SourceContext {
            instance_id: "p",
            state_dir: state.path(),
        };
        let sink = CaptureSink(Mutex::new(Vec::new()));
        let events = vec![SourceEvent {
            path: ghost.clone(),
            kind: SourceEventKind::Removed,
        }];
        source.on_fs_events(&ctx, &events, &sink).unwrap();

        let mutations = sink.0.into_inner().unwrap();
        assert_eq!(mutations.len(), 1);
        match &mutations[0] {
            Mutation::Delete { doc_id } => {
                assert_eq!(doc_id, &maildir_doc_id_for(&ghost));
            }
            _ => panic!("expected Delete"),
        }
    }

    #[test]
    fn action_exec_with_templated_open_cmd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Mail");
        let cur = root.join("INBOX").join("cur");
        let msg = write_message(&cur, "1.M.host:2,", BASIC_EML);

        let source = MaildirSource::new(
            vec![root.clone()],
            vec!["neomutt".into(), "-f".into(), "{folder}".into()],
        );
        let doc = source.parse_message(&root, &msg).unwrap().unwrap();
        match doc.action {
            Action::Exec { cmdline, .. } => {
                assert_eq!(cmdline, vec!["neomutt", "-f", "INBOX"]);
            }
            _ => panic!("expected Action::Exec"),
        }
    }

    #[test]
    fn empty_open_cmd_yields_open_file_action() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Mail");
        let cur = root.join("INBOX").join("cur");
        let msg = write_message(&cur, "1.M.host:2,", BASIC_EML);

        let source = MaildirSource::new(vec![root.clone()], vec![]);
        let doc = source.parse_message(&root, &msg).unwrap().unwrap();
        assert!(matches!(doc.action, Action::OpenFile { .. }));
    }

    #[test]
    fn skips_tmp_dir_and_unparseable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Mail");
        let cur = root.join("INBOX").join("cur");
        let tmp_dir = root.join("INBOX").join("tmp");
        write_message(&cur, "1.M.host:2,", BASIC_EML);
        write_message(&tmp_dir, "junk", BASIC_EML);

        let source = MaildirSource::new(vec![root.clone()], vec![]);
        let ctx = SourceContext {
            instance_id: "p",
            state_dir: tmp.path(),
        };
        let sink = CaptureSink(Mutex::new(Vec::new()));
        source.reindex_full(&ctx, &sink).unwrap();

        let count_upserts: usize = sink
            .0
            .into_inner()
            .unwrap()
            .iter()
            .map(|m| match m {
                Mutation::Upsert(_) => 1usize,
                Mutation::UpsertMany(docs) => docs.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(count_upserts, 1, "tmp/ must be skipped");
    }
}
