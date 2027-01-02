//! Named work sessions retain ordered references. The daemon resolves their
//! actions and presentation from the live index on each visit.

use anyhow::{Context, Result, ensure};
use lixun_core::Hit;
use lixun_ipc::WorkSessionSummary;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "work-sessions.json";
const MAX_SESSIONS: usize = 32;
pub(super) const MAX_MEMBERS: usize = 32;
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Member {
    pub(super) key: u64,
    pub(super) doc_id: String,
    pub(super) source_instance: String,
    pub(super) timestamp: Option<i64>,
    pub(super) size: Option<u64>,
    pub(super) revision: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Session {
    name: String,
    revision: u64,
    members: Vec<Member>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Records {
    // Never reuse a key. A delayed removal must not target a new member,
    // even after deleting a session and creating another with the same name.
    last_key: u64,
    // Also retained when the final session is deleted. Sessions with no
    // members need their own identity for deletion confirmations.
    last_revision: u64,
    sessions: Vec<Session>,
}

fn checked_name(raw: &str) -> Result<&str> {
    ensure!(
        !raw.chars().any(|ch| ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')),
        "Session names cannot contain control or direction characters"
    );
    let name = raw.trim();
    ensure!(
        (1..=80).contains(&name.chars().count()),
        "Choose a session name of 1–80 characters"
    );
    Ok(name)
}

impl Records {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.sessions.len() <= MAX_SESSIONS,
            "Limit of 32 work sessions reached"
        );
        let mut names = HashSet::new();
        let mut revisions = HashSet::new();
        let mut keys = HashSet::new();
        for session in &self.sessions {
            ensure!(
                checked_name(&session.name)? == session.name && names.insert(&session.name),
                "Duplicate or invalid session name"
            );
            ensure!(
                (1..=self.last_revision).contains(&session.revision)
                    && revisions.insert(session.revision),
                "Duplicate or invalid session revision"
            );
            ensure!(
                session.members.len() <= MAX_MEMBERS,
                "Limit of 32 items per session reached"
            );
            let mut identities = HashSet::new();
            for member in &session.members {
                ensure!(
                    (1..=self.last_key).contains(&member.key) && keys.insert(member.key),
                    "Duplicate or invalid session item key"
                );
                ensure!(
                    !member.doc_id.is_empty()
                        && !member.source_instance.is_empty()
                        && (1..=256).contains(&member.revision.len())
                        && identities.insert((&member.source_instance, &member.doc_id)),
                    "Duplicate or invalid session item"
                );
            }
        }
        Ok(())
    }

    fn index(&self, name: &str) -> Result<usize> {
        let name = checked_name(name)?;
        self.sessions
            .iter()
            .position(|s| s.name == name)
            .context("Work session not found")
    }

    fn add(&mut self, name: &str, hit: &Hit, revision: String) -> Result<()> {
        let name = checked_name(name)?;
        let session = match self.sessions.iter_mut().find(|s| s.name == name) {
            Some(session) => session,
            None => {
                self.sessions.push(Session {
                    name: name.to_owned(),
                    revision: 0, // Assigned by edit before publication.
                    members: Vec::new(),
                });
                self.sessions.last_mut().expect("just inserted a session")
            }
        };
        if let Some(member) = session
            .members
            .iter_mut()
            .find(|m| m.doc_id == hit.id.0 && m.source_instance == hit.source_instance)
        {
            member.timestamp = hit.timestamp;
            member.size = hit.size;
            member.revision = revision;
            return Ok(());
        }
        self.last_key = self
            .last_key
            .checked_add(1)
            .context("Session item keys exhausted")?;
        session.members.push(Member {
            key: self.last_key,
            doc_id: hit.id.0.clone(),
            source_instance: hit.source_instance.clone(),
            timestamp: hit.timestamp,
            size: hit.size,
            revision,
        });
        Ok(())
    }
}

pub(super) struct WorkStore {
    dir: PathBuf,
    records: Records,
}

impl WorkStore {
    pub(super) fn open(state_dir: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(state_dir.join(FILE_NAME));
        let records = match file {
            Ok(file) => {
                ensure!(file.metadata()?.is_file(), "Invalid work session file");
                let mut data = Vec::new();
                file.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
                ensure!(data.len() <= MAX_BYTES, "Work session file too large");
                let records: Records =
                    serde_json::from_slice(&data).context("Cannot read work sessions")?;
                records.validate()?;
                records
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Records::default(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            dir: state_dir.to_owned(),
            records,
        })
    }

    pub(super) fn list(&self) -> Vec<WorkSessionSummary> {
        self.records
            .sessions
            .iter()
            .map(|session| WorkSessionSummary {
                name: session.name.clone(),
                count: session.members.len(),
            })
            .collect()
    }

    pub(super) fn get(&self, name: &str) -> Result<Vec<Member>> {
        let index = self.records.index(name)?;
        Ok(self.records.sessions[index].members.clone())
    }

    pub(super) fn revision(&self, name: &str) -> Result<u64> {
        let index = self.records.index(name)?;
        Ok(self.records.sessions[index].revision)
    }

    pub(super) fn add(&mut self, name: &str, hit: &Hit, revision: String) -> Result<()> {
        self.edit(|records| records.add(name, hit, revision))
    }

    pub(super) fn remove(&mut self, name: &str, key: u64) -> Result<()> {
        self.edit(|records| {
            let index = records.index(name)?;
            let members = &mut records.sessions[index].members;
            let position = members
                .iter()
                .position(|member| member.key == key)
                .context("Session item not found")?;
            members.remove(position);
            Ok(())
        })
    }

    pub(super) fn delete(&mut self, name: &str, expected_revision: u64) -> Result<()> {
        self.edit(|records| {
            let index = records.index(name)?;
            ensure!(
                records.sessions[index].revision == expected_revision,
                "Work session changed. Review it again before deleting."
            );
            records.sessions.remove(index);
            Ok(())
        })
    }

    pub(super) fn rename(&mut self, name: &str, new_name: &str) -> Result<()> {
        self.edit(|records| {
            let index = records.index(name)?;
            records.sessions[index].name = checked_name(new_name)?.to_owned();
            Ok(())
        })
    }

    fn edit(&mut self, change: impl FnOnce(&mut Records) -> Result<()>) -> Result<()> {
        let mut next = self.records.clone();
        change(&mut next)?;
        if next == self.records {
            return Ok(());
        }
        // Compare by value so a neighbouring deletion that moves a row does
        // not invalidate a pending confirmation for an untouched session.
        for session in &mut next.sessions {
            if !self.records.sessions.contains(session) {
                next.last_revision = next
                    .last_revision
                    .checked_add(1)
                    .context("Session revisions exhausted")?;
                session.revision = next.last_revision;
            }
        }
        next.validate()?;
        let bytes = serde_json::to_vec(&next)?;
        ensure!(bytes.len() <= MAX_BYTES, "Work session file too large");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let dir = File::open(&self.dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(self.dir.join(FILE_NAME))?;
        // The rename commits the edit. Keep memory consistent even if the
        // filesystem cannot guarantee durability of the directory entry.
        self.records = next;
        if let Err(err) = dir.sync_all() {
            tracing::warn!(%err, "could not sync work session directory");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_core::{Action, Category, DocId, RowMenuDef};
    use std::os::unix::fs::{MetadataExt, symlink};

    fn hit(id: &str) -> Hit {
        Hit {
            id: DocId(id.into()),
            category: Category::File,
            title: "private-title".into(),
            subtitle: "private-subtitle".into(),
            icon_name: None,
            kind_label: None,
            score: 0.0,
            action: Action::OpenFile {
                path: "/private-path".into(),
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            body: Some("private-body".into()),
            secondary_action: Some(Box::new(Action::Exec {
                cmdline: vec!["private-command".into()],
                working_dir: None,
                terminal: false,
            })),
            source_instance: "source".into(),
            row_menu: RowMenuDef::empty(),
            mime: None,
            timestamp: Some(42),
            size: Some(100),
        }
    }

    #[test]
    fn private_file_contains_only_named_references() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("state");
        let mut store = WorkStore::open(&dir)?;
        assert!(store.list().is_empty());
        assert!(!dir.exists());
        store.add("  日本語 / ../Тема  ", &hit("item:1"), "first".into())?;
        let path = dir.join(FILE_NAME);
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        assert!(!fs::read_to_string(&path)?.contains("private-"));
        let store = WorkStore::open(&dir)?;
        assert_eq!(store.list()[0].name, "日本語 / ../Тема");
        assert_eq!(store.get("日本語 / ../Тема")?[0].doc_id, "item:1");
        Ok(())
    }

    #[test]
    fn readding_refreshes_only_the_matching_reference_without_reordering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = WorkStore::open(dir.path())?;
        let mut first = hit("item:1");
        store.add("A", &first, "one".into())?;
        store.add("A", &hit("item:2"), "two".into())?;
        let mut another = first.clone();
        another.source_instance = "other".into();
        store.add("A", &another, "three".into())?;
        let key = store.get("A")?[0].key;
        let inode = || fs::metadata(dir.path().join(FILE_NAME)).unwrap().ino();
        let prior = inode();
        store.add(" A ", &first, "one".into())?;
        assert_eq!(inode(), prior);
        first.timestamp = Some(50);
        first.size = None;
        store.add("A", &first, "updated".into())?;
        let members = WorkStore::open(dir.path())?.get("A")?;
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].key, key);
        assert_eq!(members[0].timestamp, Some(50));
        assert_eq!(members[0].size, None);
        assert_eq!(members[0].revision, "updated");
        assert_eq!(members[1].doc_id, "item:2");
        assert_eq!(members[2].revision, "three");
        Ok(())
    }

    #[test]
    fn stale_keys_cannot_remove_new_items_or_items_in_another_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = WorkStore::open(dir.path())?;
        store.add("A", &hit("item:1"), "one".into())?;
        store.add("B", &hit("item:1"), "one".into())?;
        let key = store.get("A")?[0].key;
        assert!(store.remove("B", key).is_err());
        assert!(store.rename("A", " B ").is_err());
        store.rename("A", " C ")?;
        assert!(store.get("A").is_err());
        store.remove("C", key)?;
        let mut store = WorkStore::open(dir.path())?;
        assert!(store.get("C")?.is_empty());
        assert_eq!(store.list()[0].name, "C");
        assert_eq!(store.list()[1].name, "B");
        let before = store.revision("B")?;
        store.delete("C", store.revision("C")?)?;
        store.delete("B", before)?;
        let mut store = WorkStore::open(dir.path())?;
        assert!(store.list().is_empty());
        store.add("A", &hit("item:1"), "one".into())?;
        assert!(store.remove("A", key).is_err());
        assert_eq!(store.list()[0].count, 1);
        Ok(())
    }

    #[test]
    fn deletion_requires_the_reviewed_contents_even_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = WorkStore::open(dir.path())?;
        store.add("A", &hit("one"), "first".into())?;
        let old = store.revision("A")?;
        store.add("A", &hit("two"), "second".into())?;
        let mut store = WorkStore::open(dir.path())?;
        let current = store.revision("A")?;
        assert!(current > old);
        let path = dir.path().join(FILE_NAME);
        let before = fs::read(&path)?;
        assert!(store.delete("A", old).is_err());
        assert_eq!(store.get("A")?.len(), 2);
        assert_eq!(fs::read(&path)?, before);
        store.add("A", &hit("two"), "second".into())?;
        assert_eq!(store.revision("A")?, current);
        store.add("A", &hit("two"), "updated".into())?;
        assert!(store.delete("A", current).is_err());
        let updated = store.revision("A")?;
        store.remove("A", store.get("A")?[1].key)?;
        assert!(store.delete("A", updated).is_err());
        let before_rename = store.revision("A")?;
        store.rename("A", "B")?;
        store.rename("B", "A")?;
        assert!(store.delete("A", before_rename).is_err());
        Ok(())
    }

    #[test]
    fn deleting_and_recreating_empty_sessions_never_reuses_a_confirmation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = |store: &mut WorkStore| -> Result<u64> {
            store.add("A", &hit("one"), "same".into())?;
            store.remove("A", store.get("A")?[0].key)?;
            store.revision("A")
        };
        let mut store = WorkStore::open(dir.path())?;
        let previous = empty(&mut store)?;
        store.delete("A", previous)?;
        let mut store = WorkStore::open(dir.path())?;
        let current = empty(&mut store)?;
        assert!(current > previous);
        assert!(store.delete("A", previous).is_err());
        store.rename("A", "B")?;
        assert!(store.delete("B", current).is_err());
        store.delete("B", store.revision("B")?)?;
        Ok(())
    }

    #[test]
    fn limits_apply_to_new_records_and_allow_refreshing_full_sessions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = WorkStore::open(dir.path())?;
        for invalid in ["", "  ", "name\n", "a\u{202e}b", "\u{2069}", "\u{061c}"] {
            assert!(store.add(invalid, &hit("item"), "one".into()).is_err());
        }
        assert!(
            store
                .add(&"字".repeat(81), &hit("item"), "one".into())
                .is_err()
        );
        assert!(store.list().is_empty());
        let name = "字".repeat(80);
        store.edit(|records| {
            for i in 0..MAX_MEMBERS {
                records.add(&name, &hit(&i.to_string()), "initial".into())?;
            }
            for i in 1..MAX_SESSIONS {
                records.add(&i.to_string(), &hit("item"), "initial".into())?;
            }
            Ok(())
        })?;
        assert!(store.add(&name, &hit("extra"), "new".into()).is_err());
        assert!(store.add("extra", &hit("item"), "new".into()).is_err());
        store.add(&name, &hit("0"), "updated".into())?;
        assert_eq!(store.list().len(), MAX_SESSIONS);
        assert_eq!(store.get(&name)?.len(), MAX_MEMBERS);
        Ok(())
    }

    #[test]
    fn failed_write_does_not_publish_the_edit_or_leave_temporary_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = WorkStore::open(dir.path())?;
        store.add("A", &hit("item"), "one".into())?;
        let path = dir.path().join(FILE_NAME);
        let backup = path.with_extension("backup");
        fs::rename(&path, &backup)?;
        fs::create_dir(&path)?;
        assert!(store.rename("A", "B").is_err());
        assert_eq!(store.list()[0].name, "A");
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        fs::remove_dir(&path)?;
        fs::rename(&backup, &path)?;
        assert_eq!(WorkStore::open(dir.path())?.list()[0].name, "A");
        Ok(())
    }

    #[test]
    fn malformed_or_ambiguous_files_are_never_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE_NAME);
        for damaged in [
            "{",
            r#"{"last_key":0,"last_revision":2,"sessions":[{"name":"A","revision":1,"members":[]},{"name":"A","revision":2,"members":[]}]}"#,
            r#"{"last_key":0,"last_revision":1,"sessions":[{"name":"A","revision":1,"members":[]},{"name":"B","revision":1,"members":[]}]}"#,
            r#"{"last_key":0,"last_revision":1,"sessions":[{"name":"A","revision":1,"members":[{"key":1,"doc_id":"id","source_instance":"source","revision":"v"}]}]}"#,
        ] {
            fs::write(&path, damaged)?;
            assert!(WorkStore::open(dir.path()).is_err());
            assert_eq!(fs::read_to_string(&path)?, damaged);
        }
        fs::remove_file(&path)?;
        symlink(dir.path().join("missing"), &path)?;
        assert!(WorkStore::open(dir.path()).is_err());
        Ok(())
    }
}
