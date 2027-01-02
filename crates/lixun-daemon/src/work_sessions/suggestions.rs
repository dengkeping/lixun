//! Suggestions are derived on demand. Keep the saved session unchanged until
//! the client confirms one of the current, visible candidates.
use super::{Candidate, ClientServices, STALE, SearchSurface, Target, WorkStore, revision};
use crate::frecency::Nearby;
use anyhow::{Context, Result, ensure};
use lixun_core::{Action, Hit, RelationKeys, RelationReason};
use lixun_index::ConfirmedLinks;
use lixun_ipc::{Response, SessionSuggestion, SuggestionReason};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const MAX_SUGGESTIONS: usize = 12;
const MAX_CANDIDATES: usize = 4 * MAX_SUGGESTIONS;

pub(super) struct Page {
    name: String,
    revision: u64,
    choices: Vec<(SessionSuggestion, Candidate)>,
    truncated: bool,
}

impl Page {
    fn populate(
        &mut self,
        matches: Vec<Match>,
        anchors: Vec<Hit>,
        targets: Vec<Target>,
        visible: impl Fn(&str, &str) -> bool,
    ) {
        let mut targets: HashMap<_, _> = targets
            .into_iter()
            .filter(|(hit, _)| visible(&hit.id.0, &hit.source_instance))
            .map(|target| (target.0.id.0.clone(), target))
            .collect();
        let anchors: HashMap<_, _> = anchors
            .into_iter()
            .filter(|hit| visible(&hit.id.0, &hit.source_instance))
            .map(|hit| (hit.id.0.clone(), hit))
            .collect();
        // Direct links and copies precede indirect matches. By this point
        // a valid intermediate is either saved or already checked above it.
        for item in matches {
            if item.reason == SuggestionReason::ParentOfCopy
                && !item.via.iter().any(|id| {
                    anchors.contains_key(id)
                        || self.choices.iter().any(|(choice, _)| &choice.doc_id == id)
                })
            {
                continue;
            }
            let Some(anchor) = anchors.get(&item.anchor) else {
                continue;
            };
            let Some(target) = targets.remove(&item.doc_id) else {
                continue;
            };
            if let Some(choice) = proposal(target, anchor, item.reason) {
                if self.choices.len() == MAX_SUGGESTIONS {
                    self.truncated = true;
                    break;
                }
                self.choices.push(choice);
            }
        }
    }

    pub(super) fn response(self) -> Response {
        Response::SessionSuggestions {
            name: self.name,
            revision: self.revision,
            items: self.choices.into_iter().map(|(item, _)| item).collect(),
            truncated: self.truncated,
        }
    }

    pub(super) fn accept(self, expected: u64, id: &str, token: &str) -> Result<Candidate> {
        ensure!(self.revision == expected, STALE);
        self.choices
            .into_iter()
            .find(|(item, _)| item.doc_id == id && item.token == token)
            .map(|(_, candidate)| candidate)
            .context(STALE)
    }
}

struct Match {
    doc_id: String,
    anchor: String,
    reason: SuggestionReason,
    via: Vec<String>,
}

fn confirmed(reason: RelationReason) -> Option<(u8, SuggestionReason)> {
    use RelationReason::*;
    match reason {
        Parent => Some((0, SuggestionReason::Parent)),
        Child => Some((0, SuggestionReason::Child)),
        ExactCopy => Some((1, SuggestionReason::ExactCopy)),
        ParentOfCopy => Some((2, SuggestionReason::ParentOfCopy)),
        PossibleVersion => None,
    }
}

fn ranked(
    links: ConfirmedLinks,
    nearby: Vec<Nearby>,
    mut seen: HashSet<String>,
) -> (Vec<Match>, bool) {
    let mut direct: Vec<_> = links
        .links
        .into_iter()
        .filter_map(|link| {
            let (rank, reason) = confirmed(link.reason)?;
            Some((
                rank,
                Match {
                    anchor: link.anchor,
                    doc_id: link.doc_id,
                    via: link.via,
                    reason,
                },
            ))
        })
        .collect();
    direct.sort_by(|(a, left), (b, right)| a.cmp(b).then_with(|| left.doc_id.cmp(&right.doc_id)));
    let temporal = nearby.into_iter().map(|visit| Match {
        anchor: visit.anchor,
        doc_id: visit.doc_id,
        via: Vec::new(),
        reason: SuggestionReason::OpenedNearby {
            seconds: visit.seconds,
        },
    });
    let mut matches: Vec<_> = direct
        .into_iter()
        .map(|(_, item)| item)
        .chain(temporal)
        .filter(|item| seen.insert(item.doc_id.clone()))
        .collect();
    let partial = links.truncated || matches.len() > MAX_CANDIDATES;
    matches.truncate(MAX_CANDIDATES);
    (matches, partial)
}

// A file watcher may still be waiting to publish a changed file. Do not
// describe it as an indexed copy if its metadata already contradicts that.
fn matches_indexed_file(hit: &Hit) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Action::OpenFile { path } = &hit.action else {
        return true;
    };
    path.metadata().is_ok_and(|meta| {
        hit.size.is_none_or(|size| size == meta.len())
            && hit.timestamp.is_none_or(|time| time == meta.mtime())
    })
}

fn proposal(
    target: Target,
    anchor: &Hit,
    reason: SuggestionReason,
) -> Option<(SessionSuggestion, Candidate)> {
    let (hit, digest) = &target;
    match reason {
        SuggestionReason::ExactCopy
            if !matches_indexed_file(anchor) || !matches_indexed_file(hit) =>
        {
            return None;
        }
        SuggestionReason::ParentOfCopy if !matches_indexed_file(anchor) => return None,
        _ => {}
    }
    let signature = revision(&hit.action, digest.as_deref())?;
    // Bind the confirmation to the reviewed evidence and the resolved target,
    // including source identity and file metadata even when the ID is reused.
    let version = serde_json::to_vec(&(
        &anchor.id,
        &anchor.title,
        reason,
        &hit.id,
        &hit.source_instance,
        &hit.title,
        &hit.subtitle,
        &hit.action,
        hit.timestamp,
        hit.size,
        &signature,
    ))
    .ok()?;
    let item = SessionSuggestion {
        doc_id: hit.id.0.clone(),
        title: hit.title.clone(),
        subtitle: hit.subtitle.clone(),
        anchor_title: anchor.title.clone(),
        reason,
        token: RelationKeys::content_digest(&version)?,
    };
    Some((
        item,
        Candidate {
            target,
            reviewed_revision: Some(signature),
        },
    ))
}

impl ClientServices {
    pub(super) async fn suggestions(&self, search: &SearchSurface, name: &str) -> Result<Page> {
        // WorkStore publishes by atomic replacement. No writer lock is needed
        // for this snapshot. Adding checks the revision under that lock.
        let dir = self.config.state_dir.clone();
        let name = name.to_owned();
        let (mut page, members) = tokio::task::spawn_blocking(move || -> Result<_> {
            let store = WorkStore::open(&dir)?;
            let page = Page {
                revision: store.revision(&name)?,
                name: name.trim().to_owned(),
                choices: Vec::new(),
                truncated: false,
            };
            Ok((page, store.get(&name)?))
        })
        .await??;
        ensure!(
            members.len() < crate::work_store::MAX_MEMBERS,
            "Session full. Remove an item before adding suggestions."
        );
        let epoch = search.reload_epoch();
        let hidden = self.blocklist.read().await.snapshot();
        let saved: HashSet<_> = members.iter().map(|m| m.doc_id.clone()).collect();
        let anchors: Vec<_> = self
            .resolve_members(search, members)
            .await?
            .into_iter()
            .filter(|entry| !entry.changed)
            .filter_map(|entry| entry.hit)
            .collect();
        if anchors.is_empty() {
            return Ok(page);
        }

        let ids: Vec<_> = anchors.iter().map(|h| h.id.0.clone()).collect();
        let links = search
            .confirmed_links(ids.clone(), self.document_visibility().await)
            .await?;
        let clicks = self.frecency.clone().read_owned().await;
        let history_revision = self.history_revision.load(Ordering::Relaxed);
        let excluded = Arc::clone(&hidden);
        let (matches, truncated) = tokio::task::spawn_blocking(move || {
            let (nearby, partial) = clicks.nearby(
                &ids,
                |id| saved.contains(id) || excluded.contains(id),
                chrono::Utc::now().timestamp(),
                MAX_CANDIDATES,
            );
            drop(clicks);
            let (matches, truncated) = ranked(links, nearby, saved);
            (matches, partial || truncated)
        })
        .await?;
        page.truncated = truncated;
        let ids = matches.iter().map(|m| m.doc_id.clone()).collect();
        let targets = search.document_targets(ids).await?;
        let visible = self.document_visibility().await;
        let page = tokio::task::spawn_blocking(move || {
            page.populate(matches, anchors, targets, visible);
            page
        })
        .await?;
        // Reject a mixed snapshot if the reader or visibility changed, or
        // if clicks were cleared while checking the candidates.
        ensure!(
            epoch == search.reload_epoch()
                && history_revision == self.history_revision.load(Ordering::Relaxed)
                && Arc::ptr_eq(&hidden, &self.blocklist.read().await.snapshot()),
            STALE
        );
        Ok(page)
    }
}
