//! Per-instance synchronization. Keep the short snapshot lock independent
//! of the async gate so status requests still complete during a long scan.
use anyhow::{Result, ensure};
use lixun_core::source_status::{SourceStatus, SourceSyncState};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub struct SourceActivity {
    status: Mutex<SourceStatus>,
    gate: tokio::sync::Mutex<()>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn failure(status: &mut SourceStatus, message: &str) {
    status.last_error = Some(
        message
            .chars()
            .take(512)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
    );
    status.last_error_at = Some(now());
    status.last_failed = true;
}

impl SourceActivity {
    fn lock(&self) -> MutexGuard<'_, SourceStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn snapshot(&self) -> SourceStatus {
        self.lock().clone()
    }

    pub fn restore_success(&self, timestamp: i64) {
        self.lock().last_success.get_or_insert(timestamp);
    }

    pub(crate) fn note_error(&self, message: &str) {
        failure(&mut self.lock(), message);
    }

    pub fn manual_pending(&self) -> bool {
        matches!(
            self.lock().manual,
            SourceSyncState::Queued | SourceSyncState::Running
        )
    }

    /// Reserve before spawning a task so a second request cannot sneak in.
    pub fn reserve(self: &Arc<Self>) -> Result<SyncJob> {
        let mut status = self.lock();
        ensure!(
            !matches!(
                status.manual,
                SourceSyncState::Queued | SourceSyncState::Running
            ),
            "This source already has a sync pending"
        );
        status.manual = SourceSyncState::Queued;
        status.queued += 1;
        Ok(SyncJob::new(self.clone(), true))
    }

    pub(crate) async fn track<T>(
        self: &Arc<Self>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.automatic().run(work).await
    }

    pub(crate) fn automatic(self: &Arc<Self>) -> SyncJob {
        self.lock().queued += 1;
        SyncJob::new(self.clone(), false)
    }
}

enum Phase {
    Waiting,
    Running,
    Finished,
}

pub struct SyncJob {
    activity: Arc<SourceActivity>,
    manual: bool,
    phase: Phase,
}

impl SyncJob {
    fn new(activity: Arc<SourceActivity>, manual: bool) -> Self {
        Self {
            activity,
            manual,
            phase: Phase::Waiting,
        }
    }

    pub async fn run<T>(self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let activity = self.activity.clone();
        let _gate = activity.gate.lock().await;
        // Drop the job before releasing the gate on cancellation, so a
        // successor never sees its running flag cleared by the old job.
        let mut job = self;
        {
            let mut status = activity.lock();
            status.queued -= 1;
            status.running = true;
            if job.manual {
                status.manual = SourceSyncState::Running;
            }
            job.phase = Phase::Running;
        }
        let result = work.await;
        let mut status = activity.lock();
        status.running = false;
        let outcome = match &result {
            Ok(_) => {
                status.last_success = Some(now());
                status.last_failed = false;
                SourceSyncState::Succeeded
            }
            Err(error) => {
                failure(&mut status, &format!("{error:#}"));
                SourceSyncState::Failed
            }
        };
        if job.manual {
            status.manual = outcome;
        }
        job.phase = Phase::Finished;
        result
    }
}

impl Drop for SyncJob {
    fn drop(&mut self) {
        if matches!(self.phase, Phase::Finished) {
            return;
        }
        let mut status = self.activity.lock();
        match self.phase {
            Phase::Waiting => {
                status.queued -= 1;
                if !self.manual {
                    // Coalesced watcher batches have not started any work.
                    return;
                }
            }
            Phase::Running => status.running = false,
            Phase::Finished => return,
        }
        failure(&mut status, "Synchronization interrupted");
        if self.manual {
            status.manual = SourceSyncState::Failed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn manual_work_queues_behind_an_automatic_job_and_rejects_duplicates() {
        let activity = Arc::new(SourceActivity::default());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let other = activity.clone();
        let task = tokio::spawn(async move {
            other
                .track(async {
                    rx.await?;
                    Ok(())
                })
                .await
        });
        tokio::task::yield_now().await;
        let job = activity.reserve().unwrap();
        assert!(activity.reserve().is_err());
        let status = activity.snapshot();
        assert!(status.running);
        assert_eq!(status.queued, 1);
        assert_eq!(status.manual, SourceSyncState::Queued);
        tx.send(()).unwrap();
        job.run(async {
            assert!(activity.reserve().is_err());
            assert_eq!(activity.snapshot().manual, SourceSyncState::Running);
            Ok(())
        })
        .await
        .unwrap();
        task.await.unwrap().unwrap();
        let done = activity.snapshot();
        assert!(done.last_success.is_some());
        assert!(!done.running);
        assert_eq!(done.queued, 0);
        assert_eq!(done.manual, SourceSyncState::Succeeded);
        let result: Result<()> = activity
            .track(async { anyhow::bail!("bad\ninput\x1b[2J") })
            .await;
        assert!(result.is_err());
        let failed = activity.snapshot();
        assert_eq!(failed.last_error.as_deref(), Some("bad input [2J"));
        assert_eq!(failed.last_success, done.last_success);
        assert_eq!(failed.manual, done.manual);
        assert!(failed.last_failed);
        activity.track(async { Ok(()) }).await.unwrap();
        assert!(!activity.snapshot().last_failed);
        assert_eq!(activity.snapshot().last_error_at, failed.last_error_at);
    }

    #[tokio::test]
    async fn cancelled_work_can_be_retried() {
        let activity = Arc::new(SourceActivity::default());
        drop(activity.reserve().unwrap());
        assert_eq!(activity.snapshot().queued, 0);
        let job = activity.reserve().unwrap();
        let task = tokio::spawn(job.run(std::future::pending::<Result<()>>()));
        tokio::task::yield_now().await;
        assert!(activity.snapshot().running);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!activity.snapshot().running);
        assert_eq!(activity.snapshot().manual, SourceSyncState::Failed);
        activity
            .reserve()
            .unwrap()
            .run(async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(activity.snapshot().manual, SourceSyncState::Succeeded);
    }
}
