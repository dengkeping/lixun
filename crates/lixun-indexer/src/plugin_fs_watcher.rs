//! Plugin-aware fs watcher: single notify watcher that dispatches fs events
//! to every registered `IndexerSource` via `on_fs_events`.
//!
//! Each source instance declares its watched roots via `IndexerSource::watch_paths`.
//! Events are routed to the instance whose watched root is the longest prefix of
//! the event path. Bound both batch size and latency. Each source finishes
//! one batch before starting its next batch, even under continuous writes.

use crate::registry::{SourceInstance, SourceRegistry};
use crate::source_activity::{SourceActivity, SyncJob};
use crate::writer_sink::WriterSink;
use anyhow::Result;
use lixun_sources::source::{SourceContext, SourceEvent, SourceEventKind};
use notify::event::{ModifyKind, RenameMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

const DEBOUNCE: Duration = Duration::from_millis(2000);
const MAX_DELAY: Duration = Duration::from_secs(5);
const EVENT_CHANNEL_CAP: usize = 1024;

pub async fn start(registry: Arc<SourceRegistry>, sink: Arc<WriterSink>) -> Result<()> {
    let mut route: HashMap<PathBuf, (usize, bool)> = HashMap::new();
    for (idx, inst) in registry.instances.iter().enumerate() {
        let ctx = SourceContext {
            instance_id: &inst.instance_id,
            state_dir: &inst.state_dir,
        };
        let specs = match inst.source.watch_paths(&ctx) {
            Ok(v) => v,
            Err(e) => {
                inst.activity
                    .note_error(&format!("Watch setup failed: {e}"));
                tracing::warn!(
                    "plugin fs watcher: watch_paths({}) failed: {}",
                    inst.instance_id,
                    e
                );
                continue;
            }
        };
        for spec in specs {
            route.insert(spec.path, (idx, spec.recursive));
        }
    }

    if route.is_empty() {
        tracing::info!("plugin fs watcher: no sources expose watch_paths; idle");
        return Ok(());
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(EVENT_CHANNEL_CAP);
    let overflow = Arc::new(AtomicBool::new(false));
    let mut watcher = create_event_watcher(tx, overflow.clone())?;

    let mut instances_watched: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (path, (idx, recursive)) in &route {
        let mode = if *recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        match watcher.watch(path, mode) {
            Ok(()) => {
                instances_watched.insert(*idx);
            }
            Err(e) => {
                registry.instances[*idx]
                    .activity
                    .note_error(&format!("Watch setup failed: {e}"));
                tracing::warn!("plugin fs watcher: watch({:?}) failed: {}", path, e);
            }
        }
    }
    tracing::info!(
        "plugin fs watcher: watching {} root(s) across {} instance(s)",
        route.len(),
        instances_watched.len()
    );

    // A long manual sync may hold one source's gate. Keep routing events
    // to every other source while that worker waits for its turn.
    let mut workers = tokio::task::JoinSet::new();
    let mut queues = HashMap::new();
    for &idx in &instances_watched {
        let (tx, batches) = async_channel::bounded(1);
        queues.insert(idx, tx);
        workers.spawn(run_instance(
            registry.instances[idx].clone(),
            sink.clone(),
            batches,
        ));
    }

    while let Some(first) = rx.recv().await {
        let batch = drain_batch(first, &mut rx).await;
        let rescan = overflow.swap(false, Ordering::AcqRel) || batch.iter().any(Event::need_rescan);
        let mut per_instance = route_events(batch, &route);
        if rescan {
            tracing::warn!("plugin fs watcher: events lost, reconciling watched sources");
            for &idx in &instances_watched {
                if registry.instances[idx].source.reconcile_on_startup() {
                    per_instance.entry(idx).or_default();
                }
            }
        }
        for (idx, events) in per_instance {
            let Some(queue) = queues.get(&idx) else {
                continue;
            };
            let inst = &registry.instances[idx];
            // The writer can be busy rebuilding a different generation.
            // Invalidate before queuing, including coalesced rescans.
            if inst.source.live_catalog().is_some() {
                registry.invalidate_catalog();
            }
            if let Err(error) = enqueue(
                queue,
                &inst.activity,
                events,
                rescan,
                inst.source.reconcile_on_startup(),
            ) {
                inst.activity.note_error(&error.to_string());
                tracing::warn!(instance = %inst.instance_id, %error, "plugin fs watcher: batch lost");
            }
        }
    }
    drop(queues);
    while let Some(result) = workers.join_next().await {
        result?;
    }
    Ok(())
}

enum Batch {
    Changes(Vec<SourceEvent>),
    Reconcile,
}

/// The worker owns at most one active batch and one waiting batch. If
/// another arrives before the waiting batch can run, a single full scan
/// covers all outstanding changes for this instance, including deletions.
fn enqueue(
    queue: &async_channel::Sender<(Batch, SyncJob)>,
    activity: &Arc<SourceActivity>,
    events: Vec<SourceEvent>,
    rescan: bool,
    can_reconcile: bool,
) -> Result<()> {
    if !rescan || !can_reconcile {
        match queue.try_send((Batch::Changes(events), activity.automatic())) {
            Ok(()) => return Ok(()),
            Err(async_channel::TrySendError::Full(_)) if can_reconcile => {}
            Err(async_channel::TrySendError::Full(_)) => anyhow::bail!("Source event queue full"),
            Err(async_channel::TrySendError::Closed(_)) => anyhow::bail!("Source watcher stopped"),
        }
    }
    queue
        .force_send((Batch::Reconcile, activity.automatic()))
        .map_err(|_| anyhow::anyhow!("Source watcher stopped"))?;
    Ok(())
}

async fn run_instance(
    instance: SourceInstance,
    sink: Arc<WriterSink>,
    batches: async_channel::Receiver<(Batch, SyncJob)>,
) {
    while let Ok((batch, job)) = batches.recv().await {
        let current = instance.clone();
        let writer = sink.clone();
        let result = job
            .run(async {
                tokio::task::spawn_blocking(move || {
                    let ctx = SourceContext {
                        instance_id: &current.instance_id,
                        state_dir: &current.state_dir,
                    };
                    match batch {
                        Batch::Reconcile => current.source.reindex_full(&ctx, writer.as_ref()),
                        Batch::Changes(events) => {
                            current.source.on_fs_events(&ctx, &events, writer.as_ref())
                        }
                    }
                })
                .await??;
                sink.wait_for_document().await
            })
            .await;
        if let Err(error) = result {
            tracing::warn!(instance = %instance.instance_id, %error, "plugin fs watcher: event handler failed");
        }
    }
}

async fn drain_batch(first: Event, rx: &mut tokio::sync::mpsc::Receiver<Event>) -> Vec<Event> {
    let deadline = Instant::now() + MAX_DELAY;
    let mut batch = vec![first];
    while batch.len() < EVENT_CHANNEL_CAP && Instant::now() < deadline {
        let until = deadline.min(Instant::now() + DEBOUNCE);
        match tokio::time::timeout_at(until, rx.recv()).await {
            Ok(Some(event)) => batch.push(event),
            _ => break,
        }
    }
    batch
}

fn map_notify_kind(event: &Event) -> SourceEventKind {
    match event.kind {
        EventKind::Create(_) => SourceEventKind::Created,
        EventKind::Remove(_) => SourceEventKind::Removed,
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => SourceEventKind::Removed,
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => SourceEventKind::Created,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if event.paths.len() == 2 => {
            SourceEventKind::Renamed {
                from: event.paths[0].clone(),
            }
        }
        _ => SourceEventKind::Modified,
    }
}

fn longest_prefix_instance(route: &HashMap<PathBuf, (usize, bool)>, path: &Path) -> Option<usize> {
    route
        .iter()
        .filter(|(root, _)| path.starts_with(root))
        .max_by_key(|(root, _)| root.components().count())
        .map(|(_, (idx, _))| *idx)
}

// Split moves across roots so each owner receives only its own path.
fn route_rename(
    route: &HashMap<PathBuf, (usize, bool)>,
    per_instance: &mut HashMap<usize, Vec<SourceEvent>>,
    from: PathBuf,
    to: &Path,
) {
    let old = longest_prefix_instance(route, &from);
    let new = longest_prefix_instance(route, to);
    if let Some(idx) = old
        && old == new
    {
        per_instance.entry(idx).or_default().push(SourceEvent {
            path: to.to_owned(),
            kind: SourceEventKind::Renamed { from },
        });
        return;
    }
    if let Some(idx) = old {
        per_instance.entry(idx).or_default().push(SourceEvent {
            path: from,
            kind: SourceEventKind::Removed,
        });
    }
    if let Some(idx) = new {
        per_instance.entry(idx).or_default().push(SourceEvent {
            path: to.to_owned(),
            kind: SourceEventKind::Created,
        });
    }
}

fn route_events(
    batch: Vec<Event>,
    route: &HashMap<PathBuf, (usize, bool)>,
) -> HashMap<usize, Vec<SourceEvent>> {
    let mut per_instance: HashMap<usize, Vec<SourceEvent>> = HashMap::new();
    for event in batch {
        let mapped_kind = map_notify_kind(&event);
        if let SourceEventKind::Renamed { from } = mapped_kind {
            route_rename(route, &mut per_instance, from, &event.paths[1]);
            continue;
        }
        for path in event.paths {
            if let Some(idx) = longest_prefix_instance(route, &path) {
                per_instance.entry(idx).or_default().push(SourceEvent {
                    path,
                    kind: mapped_kind.clone(),
                });
            }
        }
    }
    per_instance
}

fn create_event_watcher(
    tx_cb: tokio::sync::mpsc::Sender<Event>,
    overflow: Arc<AtomicBool>,
) -> notify::Result<RecommendedWatcher> {
    RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            match res {
                Ok(event) if matches!(event.kind, EventKind::Access(_)) && !event.need_rescan() => {
                    return;
                }
                Ok(event) => match tx_cb.try_send(event) {
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                    _ => return,
                },
                Err(e) => tracing::error!("plugin fs watcher error: {}", e),
            }
            // Wake a receiver that drained the queue just before the flag was set.
            if !overflow.swap(true, Ordering::AcqRel) {
                let _ = tx_cb.try_send(Event::new(EventKind::Other));
            }
        },
        Config::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_stalled_instance_coalesces_its_backlog_into_a_scan() {
        let stalled = Arc::new(SourceActivity::default());
        let active = Arc::new(SourceActivity::default());
        let (slow, pending) = async_channel::bounded(1);
        let (fast, ready) = async_channel::bounded(1);
        for i in 0..4 {
            let change = SourceEvent {
                path: PathBuf::from(i.to_string()),
                kind: SourceEventKind::Created,
            };
            enqueue(&slow, &stalled, vec![change.clone()], false, true).unwrap();
            enqueue(&fast, &active, vec![change.clone()], false, true).unwrap();
            let (Batch::Changes(events), _) = ready.try_recv().unwrap() else {
                panic!("unexpected scan of an unrelated source");
            };
            assert_eq!(events[0].path, change.path);
        }
        assert_eq!(stalled.snapshot().queued, 1);
        assert!(matches!(pending.try_recv(), Ok((Batch::Reconcile, _))));
        assert_eq!(stalled.snapshot().queued, 0);
        assert!(stalled.snapshot().last_error.is_none());
        assert!(pending.is_empty());
        // A global watcher overflow also takes precedence over queued changes.
        enqueue(&fast, &active, vec![], false, true).unwrap();
        enqueue(&fast, &active, vec![], true, true).unwrap();
        assert!(matches!(ready.try_recv(), Ok((Batch::Reconcile, _))));
    }

    #[test]
    fn longest_prefix_picks_deepest_matching_root() {
        let mut route: HashMap<PathBuf, (usize, bool)> = HashMap::new();
        route.insert(PathBuf::from("/home/u/Mail"), (0, true));
        route.insert(PathBuf::from("/home/u/Mail/INBOX"), (1, true));
        route.insert(PathBuf::from("/home/u/Apps"), (2, true));

        assert_eq!(
            longest_prefix_instance(&route, Path::new("/home/u/Mail/INBOX/new/x")),
            Some(1)
        );
        assert_eq!(
            longest_prefix_instance(&route, Path::new("/home/u/Mail/Sent/y")),
            Some(0)
        );
        assert_eq!(
            longest_prefix_instance(&route, Path::new("/home/u/Apps/test.desktop")),
            Some(2)
        );
        assert_eq!(
            longest_prefix_instance(&route, Path::new("/home/u/Other/z")),
            None
        );
    }

    #[test]
    fn map_notify_kind_create_remove_rename_modify() {
        let create = Event {
            kind: EventKind::Create(notify::event::CreateKind::File),
            paths: vec![PathBuf::from("/a")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(matches!(map_notify_kind(&create), SourceEventKind::Created));

        let remove = Event {
            kind: EventKind::Remove(notify::event::RemoveKind::File),
            paths: vec![PathBuf::from("/a")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(matches!(map_notify_kind(&remove), SourceEventKind::Removed));

        let modify = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Data(
                notify::event::DataChange::Content,
            )),
            paths: vec![PathBuf::from("/a")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(matches!(
            map_notify_kind(&modify),
            SourceEventKind::Modified
        ));

        let rename = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::Both,
            )),
            paths: vec![PathBuf::from("/old"), PathBuf::from("/new")],
            attrs: notify::event::EventAttributes::default(),
        };
        match map_notify_kind(&rename) {
            SourceEventKind::Renamed { from } => assert_eq!(from, PathBuf::from("/old")),
            _ => panic!("expected Renamed"),
        }
    }

    #[test]
    fn moves_are_delivered_once_to_each_owner() {
        let route = HashMap::from([
            (PathBuf::from("/a"), (0, true)),
            (PathBuf::from("/b"), (1, true)),
        ]);
        let moved = |to: &str| {
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path("/a/old".into())
                .add_path(to.into())
        };
        let same = route_events(vec![moved("/a/new")], &route);
        assert_eq!(same[&0].len(), 1);
        assert_eq!(same[&0][0].path, Path::new("/a/new"));
        assert!(matches!(same[&0][0].kind, SourceEventKind::Renamed { .. }));
        let cross = route_events(vec![moved("/b/new")], &route);
        assert!(matches!(cross[&0][0].kind, SourceEventKind::Removed));
        assert!(matches!(cross[&1][0].kind, SourceEventKind::Created));
    }

    #[tokio::test]
    async fn busy_stream_preserves_tail_for_next_batch() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(EVENT_CHANNEL_CAP);
        for _ in 0..EVENT_CHANNEL_CAP {
            tx.try_send(Event::new(EventKind::Any)).unwrap();
        }
        drop(tx);
        assert_eq!(
            drain_batch(Event::new(EventKind::Any), &mut rx).await.len(),
            EVENT_CHANNEL_CAP
        );
        let tail = rx.recv().await.unwrap();
        assert_eq!(drain_batch(tail, &mut rx).await.len(), 1);
    }

    #[test]
    fn longest_prefix_none_when_no_match() {
        let mut route: HashMap<PathBuf, (usize, bool)> = HashMap::new();
        route.insert(PathBuf::from("/x"), (0, true));
        assert!(longest_prefix_instance(&route, Path::new("/y/z")).is_none());
    }
}
