//! Only the daemon owns saved references. Every visit resolves them against
//! the current index and the current visibility policy.
use super::work_store::{Member, WorkStore};
use super::{ClientServices, SearchSurface};
use anyhow::{Context, Result, ensure};
use lixun_core::{Action, Hit, RelationKeys};
use lixun_ipc::{Response, WorkSession, WorkSessionCommand, WorkSessionEntry, can_reopen};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

mod suggestions;

const STALE: &str = "The session or suggestion changed. Review the suggestions again.";
const UNAVAILABLE: &str = "Choose an available indexed document";

type Target = (Hit, Option<String>);

struct Candidate {
    target: Target,
    reviewed_revision: Option<String>,
}

/// Regular documents use subsecond file metadata. Containers may have been
/// compacted since indexing, so verify their payload before accepting a link.
fn revision(action: &Action, digest: Option<&str>) -> Option<String> {
    if !can_reopen(action) {
        return None;
    }
    let mut data = serde_json::to_vec(action).ok()?;
    if let Action::OpenEmbedded {
        container,
        byte_offset,
        length,
        encoding,
        ..
    } = action
    {
        let digest = digest?;
        lixun_core::embedded::read_region(container, *byte_offset, *length, encoding, Some(digest))
            .ok()?;
        return Some(digest.to_owned());
    }
    if let Action::OpenFile { path } = action {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        for value in [
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime() as u64,
            meta.mtime_nsec() as u64,
        ] {
            data.extend_from_slice(&value.to_le_bytes());
        }
    }
    RelationKeys::content_digest(&data)
}

fn entry(member: Member, target: Option<Target>) -> WorkSessionEntry {
    let mut row = WorkSessionEntry {
        key: member.key,
        hit: None,
        changed: false,
        payload_digest: None,
    };
    if let Some((mut hit, digest)) =
        target.filter(|(hit, _)| hit.source_instance == member.source_instance)
        && let Some(current) = revision(&hit.action, digest.as_deref())
    {
        row.changed = member.revision != current
            || member.timestamp != hit.timestamp
            || member.size != hit.size;
        hit.body = None;
        hit.sender = None;
        hit.recipients = None;
        hit.secondary_action = None;
        if matches!(hit.action, Action::OpenEmbedded { .. }) {
            row.payload_digest = digest;
        }
        row.hit = Some(hit);
    }
    row
}

fn apply_command(
    store: &mut WorkStore,
    command: WorkSessionCommand,
    candidate: Option<Candidate>,
) -> Result<Option<String>> {
    use WorkSessionCommand::*;
    let selected = match command {
        List => return Ok(None),
        Inspect { name } | Suggest { name } => name,
        Add { ref name, .. } | AddSuggested { ref name, .. } => {
            let Candidate {
                target: (hit, digest),
                reviewed_revision,
            } = candidate.context(UNAVAILABLE)?;
            let signature = revision(&hit.action, digest.as_deref()).context(UNAVAILABLE)?;
            if let AddSuggested {
                expected_revision, ..
            } = command
            {
                ensure!(
                    store.revision(name)? == expected_revision
                        && reviewed_revision.as_ref() == Some(&signature),
                    STALE
                );
            }
            store.add(name, &hit, signature)?;
            name.clone()
        }
        Remove { name, key } => {
            store.remove(&name, key)?;
            name
        }
        Rename { name, new_name } => {
            store.rename(&name, &new_name)?;
            new_name
        }
        Delete {
            name,
            expected_revision,
        } => {
            store.delete(&name, expected_revision)?;
            return Ok(None);
        }
    };
    Ok(Some(selected))
}

impl ClientServices {
    pub(super) async fn work_sessions(
        &self,
        search: &SearchSurface,
        command: WorkSessionCommand,
    ) -> Response {
        self.work_response(search, command)
            .await
            .unwrap_or_else(|err| Response::Error(err.to_string()))
    }

    async fn work_response(
        &self,
        search: &SearchSurface,
        command: WorkSessionCommand,
    ) -> Result<Response> {
        use WorkSessionCommand::*;
        let candidate = match &command {
            Add { doc_id, .. } => {
                let target = search.document_targets(vec![doc_id.clone()]).await?.pop();
                let visible = self.document_visibility().await;
                target
                    .filter(|(hit, _)| visible(&hit.id.0, &hit.source_instance))
                    .map(|target| Candidate {
                        target,
                        reviewed_revision: None,
                    })
            }
            Suggest { name } => return Ok(self.suggestions(search, name).await?.response()),
            AddSuggested {
                name,
                expected_revision,
                doc_id,
                token,
            } => {
                let page = self.suggestions(search, name).await?;
                Some(page.accept(*expected_revision, doc_id, token)?)
            }
            _ => None,
        };
        // Hold through the atomic write, even if a client goes away mid-request.
        // A bad session file affects only these commands, never daemon startup.
        let guard = Arc::clone(&self.work_lock).lock_owned().await;
        let dir = self.config.state_dir.clone();
        let (sessions, selection) = tokio::task::spawn_blocking(move || -> Result<_> {
            let _guard = guard;
            let mut store = WorkStore::open(&dir)?;
            let selection = match apply_command(&mut store, command, candidate)? {
                Some(name) => Some((
                    name.trim().to_owned(),
                    store.revision(&name)?,
                    store.get(&name)?,
                )),
                None => None,
            };
            Ok((store.list(), selection))
        })
        .await??;
        let selected = if let Some((name, revision, members)) = selection {
            let entries = self.resolve_members(search, members).await?;
            Some(WorkSession {
                name,
                revision,
                entries,
            })
        } else {
            None
        };
        Ok(Response::WorkSessions { sessions, selected })
    }

    async fn resolve_members(
        &self,
        search: &SearchSurface,
        members: Vec<Member>,
    ) -> Result<Vec<WorkSessionEntry>> {
        let ids = members.iter().map(|m| m.doc_id.clone()).collect();
        let hits = search.document_targets(ids).await?;
        let visible = self.document_visibility().await;
        let entries = tokio::task::spawn_blocking(move || {
            let mut hits: HashMap<_, _> = hits
                .into_iter()
                .filter(|(hit, _)| visible(&hit.id.0, &hit.source_instance))
                .map(|(hit, digest)| {
                    (
                        (hit.id.0.clone(), hit.source_instance.clone()),
                        (hit, digest),
                    )
                })
                .collect();
            members
                .into_iter()
                .map(|member| {
                    let hit = hits.remove(&(member.doc_id.clone(), member.source_instance.clone()));
                    entry(member, hit)
                })
                .collect()
        })
        .await?;
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_and_replaced_files_have_distinct_states() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("doc");
        let action = Action::OpenFile { path: path.clone() };
        assert!(revision(&action, None).is_none());
        std::fs::write(&path, b"old").unwrap();
        let before = revision(&action, None).unwrap();
        let new = tmp.path().join("fresh");
        std::fs::write(&new, b"new").unwrap();
        std::fs::rename(new, &path).unwrap();
        assert_ne!(revision(&action, None).unwrap(), before);
        assert!(
            revision(
                &Action::OpenFile {
                    path: tmp.path().into()
                },
                None
            )
            .is_none()
        );
    }

    #[test]
    fn checks_ranges_and_reused_targets() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let hash = RelationKeys::content_digest(&[0; 3]).unwrap();
        file.as_file().set_len(8).unwrap();
        let embedded = |offset| Action::OpenEmbedded {
            container: file.path().into(),
            byte_offset: offset,
            length: 3,
            mime: "text/plain".into(),
            encoding: "".into(),
            suggested_filename: "doc.txt".into(),
        };
        assert!(revision(&embedded(5), Some(&hash)).is_some());
        assert!(revision(&embedded(6), Some(&hash)).is_none());
        assert!(revision(&embedded(u64::MAX), Some(&hash)).is_none());
        assert!(revision(&embedded(5), None).is_none());
        std::fs::write(file.path(), b"12345678").unwrap();
        assert!(revision(&embedded(5), Some(&hash)).is_none());
        let uri = |n| Action::OpenUri {
            uri: format!("resource:{n}"),
        };
        assert_ne!(revision(&uri(1), None), revision(&uri(2), None));
    }
}
