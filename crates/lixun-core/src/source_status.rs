//! Source synchronization snapshots shared by the indexer and its clients.

use serde::{Deserialize, Serialize};

/// Last explicit request, independent of later scheduled work on the same source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceSyncState {
    #[default]
    Idle,
    Queued,
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatus {
    pub instance_id: String,
    pub kind: String,
    /// Source jobs waiting for the instance, excluding the current job.
    pub queued: u32,
    pub running: bool,
    /// UTC Unix seconds. An idle source has no implicit success.
    pub last_success: Option<i64>,
    /// Most recent failure in this daemon session, even after recovery.
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
    /// Timestamps can tie or move backwards when the system clock changes.
    pub last_failed: bool,
    pub manual: SourceSyncState,
}
