//! Gloda source — Thunderbird global-messages-db.sqlite.

use crate::{message_identity, strip_angle_brackets};
use anyhow::{Context, Result, ensure};
use lixun_core::{
    Action, Category, DocId, Document, RelationKeys, RowMenuDef, RowMenuItem, RowMenuVerb,
};
use lixun_sources::source::{Mutation, MutationSink, SourceContext};
use rusqlite::{Connection, OpenFlags};
use std::path::PathBuf;
use std::time::Duration;

pub(crate) fn find_profile() -> Option<PathBuf> {
    GlodaSource::find_profile()
}

/// Retry a fallible operation with bounded backoff for "busy" errors.
/// Generic over error type and classifier for testability.
fn with_busy_retry_generic<T, E, F, C>(backoffs: &[Duration], classify: C, mut f: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
    C: Fn(&E) -> bool,
{
    let mut last_err = None;
    for i in 0..=backoffs.len() {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                if !classify(&e) {
                    return Err(e);
                }
                last_err = Some(e);
                if i < backoffs.len() {
                    std::thread::sleep(backoffs[i]);
                }
            }
        }
    }
    Err(last_err.unwrap())
}

/// Classify rusqlite errors as "busy" (DATABASE_BUSY or DATABASE_LOCKED).
fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(ffi, _)
        if ffi.code == rusqlite::ErrorCode::DatabaseBusy
        || ffi.code == rusqlite::ErrorCode::DatabaseLocked)
}

/// Concrete retry helper for rusqlite operations with default backoffs.
fn with_busy_retry<T, F>(mut f: F) -> rusqlite::Result<T>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    with_busy_retry_generic(
        &[
            Duration::from_millis(100),
            Duration::from_millis(500),
            Duration::from_millis(2000),
        ],
        is_busy,
        &mut f,
    )
}

pub struct GlodaSource {
    pub profile_path: PathBuf,
    pub last_key: u64,
    pub limit: u32,
}

impl GlodaSource {
    pub fn find_profile() -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        let tb_path = PathBuf::from(&home).join(".thunderbird");
        if !tb_path.exists() {
            return None;
        }

        let profiles_ini = tb_path.join("profiles.ini");
        if let Ok(content) = std::fs::read_to_string(&profiles_ini)
            && let Some(path) = parse_profiles_ini_selected(&tb_path, &content)
        {
            return Some(path);
        }

        for entry in std::fs::read_dir(&tb_path).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.contains(".default") {
                return Some(entry.path());
            }
        }
        None
    }

    pub fn new(profile_path: PathBuf, last_key: u64, limit: u32) -> Self {
        Self {
            profile_path,
            last_key,
            limit,
        }
    }

    fn database_path(&self) -> PathBuf {
        self.profile_path.join("global-messages-db.sqlite")
    }

    fn open_db(&self) -> rusqlite::Result<Connection> {
        let db_path = self.database_path();
        with_busy_retry(|| {
            Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        })
    }
}

fn parse_profiles_ini_selected(tb_path: &std::path::Path, content: &str) -> Option<PathBuf> {
    #[derive(Default)]
    struct ProfileSection {
        path: Option<String>,
        is_relative: bool,
    }

    let mut current_path: Option<String> = None;
    let mut current_is_relative = true;
    let mut current_default = false;
    let mut selected_path: Option<String> = None;
    let mut install_default_name: Option<String> = None;
    let mut current_section: Option<String> = None;
    let mut profiles: Vec<ProfileSection> = Vec::new();

    let flush_section = |path: &mut Option<String>,
                         is_relative: &mut bool,
                         default: &mut bool,
                         selected: &mut Option<String>,
                         section: Option<&str>,
                         all_profiles: &mut Vec<ProfileSection>| {
        if let Some(p) = path.take() {
            if section.is_some_and(|s| s.starts_with("Profile")) {
                all_profiles.push(ProfileSection {
                    path: Some(p.clone()),
                    is_relative: *is_relative,
                });
            }
            if *default {
                let resolved = if *is_relative {
                    tb_path.join(&p)
                } else {
                    PathBuf::from(&p)
                };
                *selected = Some(resolved.to_string_lossy().to_string());
            }
        }
        *is_relative = true;
        *default = false;
    };

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_section(
                &mut current_path,
                &mut current_is_relative,
                &mut current_default,
                &mut selected_path,
                current_section.as_deref(),
                &mut profiles,
            );
            current_section = Some(line[1..line.len() - 1].to_string());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Path" => current_path = Some(value.trim().to_string()),
            "IsRelative" => current_is_relative = value.trim() != "0",
            "Default"
                if current_section
                    .as_deref()
                    .is_some_and(|s| s.starts_with("Profile")) =>
            {
                current_default = value.trim() == "1"
            }
            "Default"
                if current_section
                    .as_deref()
                    .is_some_and(|s| s.starts_with("Install")) =>
            {
                install_default_name = Some(value.trim().to_string())
            }
            _ => {}
        }
    }

    flush_section(
        &mut current_path,
        &mut current_is_relative,
        &mut current_default,
        &mut selected_path,
        current_section.as_deref(),
        &mut profiles,
    );

    if let Some(default_name) = install_default_name.as_deref()
        && let Some(profile) = profiles
            .iter()
            .find(|p| p.path.as_deref() == Some(default_name))
        && let Some(path) = profile.path.as_deref()
    {
        return Some(if profile.is_relative {
            tb_path.join(path)
        } else {
            PathBuf::from(path)
        });
    }

    if let Some(path) = selected_path {
        return Some(PathBuf::from(path));
    }

    if let Some(default_name) = install_default_name {
        let direct = tb_path.join(&default_name);
        if direct.exists() {
            return Some(direct);
        }
    }

    None
}

/// Convert a Gloda `messages.date` value to Unix seconds. Gloda
/// stores PRTime — MICROSECONDS since the Unix epoch (see
/// Thunderbird's gloda datastore schema; the test fixture below
/// mirrors the real `messages` table with its `date INTEGER`
/// column). `NULL` and nonsense negative values collapse to 0,
/// the index-wide "no mtime recorded" sentinel.
fn gloda_date_to_unix_secs(date_us: Option<i64>) -> i64 {
    date_us.map(|us| (us / 1_000_000).max(0)).unwrap_or(0)
}

/// Query messages from a Gloda connection. Extracted for testability against
/// an in-memory rusqlite `Connection` seeded with the real Gloda schema.
pub fn query_messages(
    conn: &Connection,
    last_key: u64,
    limit: u32,
) -> rusqlite::Result<Vec<Document>> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.messageKey, m.headerMessageID, \
                mt.c1subject, mt.c3author, mt.c4recipients, mt.c0body, m.date \
         FROM messages m \
         LEFT JOIN messagesText_content mt ON m.id = mt.docid \
         WHERE m.id > ? AND m.deleted = 0 \
         ORDER BY m.id ASC \
         LIMIT ?",
    )?;

    let rows = stmt.query_map((last_key as i64, limit as i64), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<i64>>(7)?,
        ))
    })?;

    let mut docs = Vec::new();
    for row in rows {
        let (id, message_key, header_message_id, subject, author, recipients, body_opt, date_us) =
            row?;

        let header_id = header_message_id
            .filter(|s| !s.is_empty())
            .map(strip_angle_brackets);
        let identity = header_id.as_deref().and_then(message_identity);
        let message_id = header_id
            .or_else(|| message_key.map(|k| k.to_string()))
            .unwrap_or_default();

        let author_clean = author.filter(|s| !s.is_empty());
        let recipients_clean = recipients.filter(|s| !s.is_empty());

        docs.push(Document {
            id: DocId(format!("mail:{}", id)),
            relations: RelationKeys {
                identity,
                ..Default::default()
            },
            category: Category::Mail,
            title: subject.unwrap_or_else(|| "(no subject)".into()),
            subtitle: author_clean.clone().unwrap_or_default(),
            icon_name: Some("mail-message".into()),
            kind_label: Some("Email".into()),
            body: body_opt.filter(|s| !s.is_empty()),
            path: format!("thunderbird:{}", id),
            // Real message dates feed both the GUI's relative-date
            // column and the recency ranking multiplier that a
            // hardcoded 0 used to neutralise (R4).
            mtime: gloda_date_to_unix_secs(date_us),
            size: 0,
            action: Action::OpenUri {
                uri: format!("mid:{}", message_id),
            },
            extract_fail: false,
            sender: author_clean,
            recipients: recipients_clean,
            mime: None,
            source_instance: "builtin:gloda".into(),
            secondary_action: None,
            extra: Vec::new(),
        });
    }

    Ok(docs)
}

const GLODA_CURSOR_FILE: &str = "gloda_cursor.json";

fn doc_gloda_id(doc: &Document) -> Option<u64> {
    doc.id.0.strip_prefix("mail:").and_then(|s| s.parse().ok())
}

fn load_progress(state_dir: &std::path::Path) -> u64 {
    let path = state_dir.join(GLODA_CURSOR_FILE);
    match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str::<u64>(s.trim()).unwrap_or(0),
        Err(_) => 0,
    }
}

fn save_progress(state_dir: &std::path::Path, last_key: u64) -> Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join(GLODA_CURSOR_FILE);
    std::fs::write(path, serde_json::to_string(&last_key)?)?;
    Ok(())
}

fn emit_messages(
    mut docs: Vec<Document>,
    ctx: &SourceContext,
    sink: &dyn MutationSink,
) -> Result<Option<u64>> {
    let Some(last) = docs.last() else {
        return Ok(None);
    };
    // The query is ordered by increasing database id.
    let last_id = doc_gloda_id(last).context("Invalid message id in batch")?;
    for doc in &mut docs {
        doc.source_instance = ctx.instance_id.to_string();
    }
    sink.emit(Mutation::UpsertMany(docs))?;
    Ok(Some(last_id))
}

impl lixun_sources::source::IndexerSource for GlodaSource {
    fn supports_sync(&self) -> bool {
        true
    }

    fn automatic_sync_available(&self) -> bool {
        self.database_path().is_file()
    }

    fn kind(&self) -> &'static str {
        "gloda"
    }

    fn tick_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(30))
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
                    verb: RowMenuVerb::Copy,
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

    fn on_tick(&self, ctx: &SourceContext, sink: &dyn MutationSink) -> Result<()> {
        let after = load_progress(ctx.state_dir);
        let conn = self.open_db().context("Cannot open message database")?;
        let docs = with_busy_retry(|| query_messages(&conn, after, self.limit))
            .context("Cannot read message database")?;
        if let Some(last_id) = emit_messages(docs, ctx, sink)? {
            save_progress(ctx.state_dir, last_id)?;
        }
        Ok(())
    }

    fn reindex_full(&self, ctx: &SourceContext, sink: &dyn MutationSink) -> Result<()> {
        ensure!(self.limit > 0, "Message batch size must be positive");
        ensure!(
            self.automatic_sync_available(),
            "Message database unavailable"
        );
        // Verify the schema and read the first page before changing either
        // the indexed instance or its stored progress. Keep memory bounded.
        let conn = self.open_db().context("Cannot open message database")?;
        let page = |after| {
            with_busy_retry(|| query_messages(&conn, after, self.limit))
                .context("Cannot read message database")
        };
        let mut docs = page(0)?;
        // If a later page fails, the next tick can resume from the beginning.
        save_progress(ctx.state_dir, 0)?;
        sink.emit(Mutation::DeleteSourceInstance {
            instance_id: ctx.instance_id.to_string(),
        })?;

        let mut latest = 0;
        while let Some(last_id) = emit_messages(docs, ctx, sink)? {
            latest = last_id;
            docs = page(latest)?;
        }
        save_progress(ctx.state_dir, latest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Capture;
    use lixun_sources::IndexerSource;
    use rusqlite::Connection;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn setup_schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                folderID INTEGER,
                messageKey INTEGER,
                conversationID INTEGER NOT NULL DEFAULT 0,
                date INTEGER,
                headerMessageID TEXT,
                deleted INTEGER NOT NULL DEFAULT 0,
                jsonAttributes TEXT,
                notability INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE 'messagesText_content' (
                docid INTEGER PRIMARY KEY,
                'c0body', 'c1subject', 'c2attachmentNames', 'c3author', 'c4recipients'
            );",
        )
        .unwrap();
    }

    #[test]
    fn sync_fails_before_replacing_an_unavailable_or_invalid_database() {
        let tmp = tempfile::tempdir().unwrap();
        let source = GlodaSource::new(tmp.path().into(), 0, 2);
        let ctx = SourceContext {
            instance_id: "inbox",
            state_dir: tmp.path(),
        };
        let sink = Capture::default();
        assert!(source.supports_sync());
        assert!(!source.automatic_sync_available());
        save_progress(ctx.state_dir, 42).unwrap();
        assert!(source.sync(&ctx, &sink).is_err());
        assert!(!source.database_path().exists());
        std::fs::write(source.database_path(), b"invalid").unwrap();
        assert!(source.automatic_sync_available());
        assert!(source.sync(&ctx, &sink).is_err());
        assert!(source.on_tick(&ctx, &sink).is_err());
        assert_eq!(load_progress(ctx.state_dir), 42);
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn sync_replaces_only_the_selected_instance_and_advances_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let source = GlodaSource::new(tmp.path().into(), 0, 1);
        let ctx = SourceContext {
            instance_id: "inbox",
            state_dir: tmp.path(),
        };
        let conn = Connection::open(source.database_path()).unwrap();
        setup_schema(&conn);
        conn.execute_batch("INSERT INTO messages (id) VALUES (2), (5)")
            .unwrap();
        let sink = Capture::default();
        save_progress(ctx.state_dir, 42).unwrap();
        source.sync(&ctx, &sink).unwrap();
        assert_eq!(load_progress(ctx.state_dir), 5);
        source.on_tick(&ctx, &sink).unwrap();
        let events = sink.0.into_inner().unwrap();
        let [
            Mutation::DeleteSourceInstance { instance_id },
            Mutation::UpsertMany(a),
            Mutation::UpsertMany(b),
        ] = events.as_slice()
        else {
            panic!("expected instance replacement and two pages");
        };
        assert_eq!(instance_id, ctx.instance_id);
        assert_eq!(a[0].source_instance, ctx.instance_id);
        assert_eq!(b[0].source_instance, ctx.instance_id);
        assert_eq!(doc_gloda_id(&a[0]), Some(2));
        assert_eq!(doc_gloda_id(&b[0]), Some(5));
    }

    #[test]
    fn test_gloda_query_against_real_schema() {
        let conn = Connection::open_in_memory().unwrap();
        setup_schema(&conn);
        conn.execute(
            "INSERT INTO messages (id, messageKey, headerMessageID, deleted, conversationID, date) \
             VALUES (1, 42, '<abc@example.com>', 0, 0, 1735689600000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messagesText_content (docid, c0body, c1subject, c3author, c4recipients) \
             VALUES (1, 'Hello body', 'Hello', 'alice@test', 'bob@test, carol@test')",
            [],
        )
        .unwrap();

        let docs = query_messages(&conn, 0, 1000).unwrap();
        assert_eq!(docs.len(), 1);
        let d = &docs[0];
        assert_eq!(d.relations.identity.as_deref(), Some("mid:abc@example.com"));
        // Gloda stores PRTime microseconds; Document.mtime is Unix
        // seconds (2025-01-01T00:00:00Z here).
        assert_eq!(d.mtime, 1_735_689_600);
        assert_eq!(d.title, "Hello");
        assert_eq!(d.subtitle, "alice@test");
        assert_eq!(d.sender.as_deref(), Some("alice@test"));
        assert_eq!(d.recipients.as_deref(), Some("bob@test, carol@test"));
        assert!(d.body.is_some());
        assert!(d.body.as_ref().unwrap().contains("Hello body"));
        match &d.action {
            Action::OpenUri { uri } => assert_eq!(uri, "mid:abc@example.com"),
            _ => panic!("expected OpenUri action"),
        }
    }

    #[test]
    fn test_gloda_missing_author_and_recipients_are_none() {
        let conn = Connection::open_in_memory().unwrap();
        setup_schema(&conn);
        conn.execute(
            "INSERT INTO messages (id, messageKey, headerMessageID, deleted, conversationID) \
             VALUES (1, 1, '<x@y>', 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messagesText_content (docid, c0body, c1subject) \
             VALUES (1, 'b', 's')",
            [],
        )
        .unwrap();

        let docs = query_messages(&conn, 0, 1000).unwrap();
        assert_eq!(docs.len(), 1);
        assert!(docs[0].sender.is_none());
        assert!(docs[0].recipients.is_none());
    }

    #[test]
    fn test_gloda_deleted_filtered() {
        let conn = Connection::open_in_memory().unwrap();
        setup_schema(&conn);
        conn.execute(
            "INSERT INTO messages (id, messageKey, headerMessageID, deleted, conversationID) \
             VALUES (1, 1, '<one@x>', 0, 0), (2, 2, '<two@x>', 1, 0)",
            [],
        )
        .unwrap();

        let docs = query_messages(&conn, 0, 1000).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].id.0, "mail:1");
    }

    #[test]
    fn test_gloda_missing_fts_row() {
        let conn = Connection::open_in_memory().unwrap();
        setup_schema(&conn);
        conn.execute(
            "INSERT INTO messages (id, messageKey, headerMessageID, deleted, conversationID) \
             VALUES (1, 1, '<no-fts@x>', 0, 0)",
            [],
        )
        .unwrap();

        let docs = query_messages(&conn, 0, 1000).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "(no subject)");
        assert!(docs[0].body.is_none());
        // No date inserted → NULL → the 0 "unknown" sentinel.
        assert_eq!(docs[0].mtime, 0);
    }

    #[test]
    fn test_gloda_date_conversion_microseconds_to_seconds() {
        assert_eq!(gloda_date_to_unix_secs(None), 0);
        assert_eq!(gloda_date_to_unix_secs(Some(0)), 0);
        assert_eq!(
            gloda_date_to_unix_secs(Some(1_735_689_600_000_000)),
            1_735_689_600
        );
        // Sub-second remainder truncates toward the floor.
        assert_eq!(
            gloda_date_to_unix_secs(Some(1_735_689_600_999_999)),
            1_735_689_600
        );
        // Nonsense negative PRTime collapses to the unknown sentinel.
        assert_eq!(gloda_date_to_unix_secs(Some(-5_000_000)), 0);
    }

    #[test]
    fn test_gloda_fallback_to_message_key() {
        let conn = Connection::open_in_memory().unwrap();
        setup_schema(&conn);
        conn.execute(
            "INSERT INTO messages (id, messageKey, headerMessageID, deleted, conversationID) \
             VALUES (1, 42, NULL, 0, 0)",
            [],
        )
        .unwrap();

        let docs = query_messages(&conn, 0, 1000).unwrap();
        assert_eq!(docs.len(), 1);
        assert!(docs[0].relations.identity.is_none());
        match &docs[0].action {
            Action::OpenUri { uri } => assert_eq!(uri, "mid:42"),
            _ => panic!("expected OpenUri action"),
        }
    }

    #[test]
    fn message_identity_accepts_only_complete_ids_and_preserves_local_case() {
        for value in ["Part.A+1@EXAMPLE.COM", " <Part.A+1@EXAMPLE.COM> "] {
            let id = strip_angle_brackets(value.into());
            assert_eq!(
                message_identity(&id).as_deref(),
                Some("mid:Part.A+1@example.com")
            );
        }
        for invalid in [
            "",
            "<42>",
            "@host",
            "abc@",
            "<a@b> <c@d>",
            "<a@b",
            "a@b>",
            "<<a@b>>",
            "a..b@c",
            "a@@b",
        ] {
            let id = strip_angle_brackets(invalid.into());
            assert_eq!(message_identity(&id), None, "{invalid}");
        }
    }

    #[test]
    fn test_strip_angle_brackets() {
        assert_eq!(strip_angle_brackets("<a>".into()), "a");
        assert_eq!(strip_angle_brackets("<a@b.com>".into()), "a@b.com");
        assert_eq!(strip_angle_brackets("noangles".into()), "noangles");
        assert_eq!(strip_angle_brackets("<unbalanced".into()), "<unbalanced");
        assert_eq!(strip_angle_brackets("".into()), "");
    }

    #[test]
    fn retries_on_busy_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let result: Result<i32, i32> = with_busy_retry_generic(
            &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
            |e: &i32| *e == 5,
            move || {
                let n = c.fetch_add(1, Ordering::SeqCst);
                if n < 2 { Err(5) } else { Ok(42) }
            },
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn non_busy_error_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let result: Result<i32, i32> = with_busy_retry_generic(
            &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
            |e: &i32| *e == 5,
            move || {
                let _ = c.fetch_add(1, Ordering::SeqCst);
                Err(99)
            },
        );
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), 99);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn all_retries_exhausted() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let result: Result<i32, i32> = with_busy_retry_generic(
            &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
            |e: &i32| *e == 5,
            move || {
                let _ = c.fetch_add(1, Ordering::SeqCst);
                Err(5)
            },
        );
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), 5);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn parse_profiles_ini_prefers_install_default_when_present() {
        let tb = PathBuf::from("/home/u/.thunderbird");
        let ini = r#"[Profile1]
Name=default
IsRelative=1
Path=nrfubs4x.default
Default=1

[InstallFDC34C9F024745EB]
Default=f0b29pli.default-release
Locked=1

[Profile0]
Name=default-release
IsRelative=1
Path=f0b29pli.default-release
"#;

        let parsed = parse_profiles_ini_selected(&tb, ini).unwrap();
        assert_eq!(parsed, tb.join("f0b29pli.default-release"));
    }
}
