//! Lixun IPC — unix-socket protocol and codec.
//!
//! Transport: unix-socket at `$XDG_RUNTIME_DIR/lixun.sock`, fallback `/tmp/lixun-$UID.sock`.
//! Framing: big-endian length (u32), version (u16), then the versioned payload.
//! Socket permissions: `0600`.

use bytes::{Buf, BufMut, BytesMut};
use chrono::{DateTime, Utc};
pub use lixun_core::source_status::{SourceStatus, SourceSyncState};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio_util::codec::{Decoder, Encoder};

use lixun_core::{Hit, ImpactProfile, SystemImpact};

pub mod gui;
pub mod preview;
mod work_sessions;
pub use work_sessions::{
    SessionSuggestion, SuggestionReason, WorkSession, WorkSessionCommand, WorkSessionEntry,
    WorkSessionSummary, can_reopen,
};

/// JSON wire format introduced in v4. Kept as the rollback path
/// behind the `legacy-json-ipc` feature.
pub const PROTOCOL_VERSION_LEGACY: u16 = 4;
/// Postcard binary wire format introduced in v5.
pub const PROTOCOL_VERSION_BINARY: u16 = 5;
/// Named MessagePack fields allow extensible payloads and plugin-defined values.
pub const PROTOCOL_VERSION_NAMED: u16 = 6;
pub const SUPPORTED_VERSIONS: &[u16] = &[
    PROTOCOL_VERSION_LEGACY,
    PROTOCOL_VERSION_BINARY,
    PROTOCOL_VERSION_NAMED,
];

/// Probes always use the common v4 frame. A peer predating discovery may
/// close that connection, so the first real request still uses v4.
pub fn client_version(versions: &[u16]) -> u16 {
    if versions.contains(&PROTOCOL_VERSION) {
        PROTOCOL_VERSION
    } else {
        PROTOCOL_VERSION_LEGACY
    }
}

/// Upper bound on a length-prefixed frame payload, in bytes. Readers
/// reject any `u32` length prefix above this before allocating, so a
/// hostile local peer cannot force a multi-gigabyte allocation. 64 MiB
/// is far above any legitimate request or response.
pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

/// Bound a complete search, including slow optional sources. Leave clients
/// time to receive the terminal frame even when the daemon hits its deadline.
pub const SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(50);
pub const SEARCH_CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The default build sends v4 JSON; binary builds send v6 MessagePack.
/// All builds accept requests in v4, v5 and v6 and reply in the request format.
#[cfg(feature = "legacy-json-ipc")]
pub const PROTOCOL_VERSION: u16 = PROTOCOL_VERSION_LEGACY;
#[cfg(not(feature = "legacy-json-ipc"))]
pub const PROTOCOL_VERSION: u16 = PROTOCOL_VERSION_NAMED;

/// Error returned by [`encode_request`] / [`encode_response`] and their
/// version-aware [`encode_request_for_version`] /
/// [`encode_response_for_version`] counterparts. `UnsupportedVersion`
/// mirrors [`DecodeError::UnsupportedVersion`].
#[derive(Debug)]
pub enum EncodeError {
    Named(rmp_serde::encode::Error),
    Json(serde_json::Error),
    Postcard(postcard::Error),
    UnsupportedVersion(u16),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncodeError::Named(e) => write!(f, "MessagePack error: {e}"),
            EncodeError::Json(e) => write!(f, "json encode error: {}", e),
            EncodeError::Postcard(e) => write!(f, "postcard encode error: {}", e),
            EncodeError::UnsupportedVersion(v) => {
                write!(f, "unsupported protocol version: {}", v)
            }
        }
    }
}

impl std::error::Error for EncodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EncodeError::Named(e) => Some(e),
            EncodeError::Json(e) => Some(e),
            EncodeError::Postcard(e) => Some(e),
            EncodeError::UnsupportedVersion(_) => None,
        }
    }
}

impl From<serde_json::Error> for EncodeError {
    fn from(e: serde_json::Error) -> Self {
        EncodeError::Json(e)
    }
}

impl From<postcard::Error> for EncodeError {
    fn from(e: postcard::Error) -> Self {
        EncodeError::Postcard(e)
    }
}

/// Error returned by [`decode_request`] / [`decode_response`].
#[derive(Debug)]
pub enum DecodeError {
    Named(rmp_serde::decode::Error),
    Json(serde_json::Error),
    Postcard(postcard::Error),
    UnsupportedVersion(u16),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Named(e) => write!(f, "MessagePack error: {e}"),
            DecodeError::Json(e) => write!(f, "json decode error: {}", e),
            DecodeError::Postcard(e) => write!(f, "postcard decode error: {}", e),
            DecodeError::UnsupportedVersion(v) => {
                write!(f, "unsupported protocol version: {}", v)
            }
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DecodeError::Named(e) => Some(e),
            DecodeError::Json(e) => Some(e),
            DecodeError::Postcard(e) => Some(e),
            DecodeError::UnsupportedVersion(_) => None,
        }
    }
}

impl From<serde_json::Error> for DecodeError {
    fn from(e: serde_json::Error) -> Self {
        DecodeError::Json(e)
    }
}

impl From<postcard::Error> for DecodeError {
    fn from(e: postcard::Error) -> Self {
        DecodeError::Postcard(e)
    }
}

/// Encode a request using the codec selected at compile time. Returns
/// the wire-protocol version that callers must write into the framing
/// header alongside the payload.
pub fn encode_request(req: &Request) -> Result<(u16, Vec<u8>), EncodeError> {
    Ok((
        PROTOCOL_VERSION,
        encode_request_for_version(PROTOCOL_VERSION, req)?,
    ))
}

/// Encode a response using the codec selected at compile time. See
/// [`encode_request`].
pub fn encode_response(resp: &Response) -> Result<(u16, Vec<u8>), EncodeError> {
    Ok((
        PROTOCOL_VERSION,
        encode_response_for_version(PROTOCOL_VERSION, resp)?,
    ))
}

/// Encode a request for the version negotiated with the peer, ignoring
/// the build's compile-time codec choice. Use this on every send after
/// the first frame so a rolling upgrade (v5 daemon serving a v4 CLI,
/// or vice versa) speaks the version the peer understands.
pub fn encode_request_for_version(version: u16, req: &Request) -> Result<Vec<u8>, EncodeError> {
    match version {
        PROTOCOL_VERSION_LEGACY => Ok(serde_json::to_vec(req)?),
        PROTOCOL_VERSION_NAMED => rmp_serde::to_vec_named(req).map_err(EncodeError::Named),
        PROTOCOL_VERSION_BINARY => Ok(postcard::to_allocvec(req)?),
        other => Err(EncodeError::UnsupportedVersion(other)),
    }
}

/// Encode a response for the negotiated version. See
/// [`encode_request_for_version`].
pub fn encode_response_for_version(version: u16, resp: &Response) -> Result<Vec<u8>, EncodeError> {
    match version {
        PROTOCOL_VERSION_LEGACY => Ok(serde_json::to_vec(resp)?),
        PROTOCOL_VERSION_NAMED => rmp_serde::to_vec_named(resp).map_err(EncodeError::Named),
        PROTOCOL_VERSION_BINARY => Ok(postcard::to_allocvec(resp)?),
        other => Err(EncodeError::UnsupportedVersion(other)),
    }
}

/// Decode a request frame. Branches on the runtime `version` from the
/// framing header so a build can still accept frames from a peer that
/// hasn't upgraded yet.
pub fn decode_request(version: u16, bytes: &[u8]) -> Result<Request, DecodeError> {
    match version {
        PROTOCOL_VERSION_LEGACY => Ok(serde_json::from_slice(bytes)?),
        PROTOCOL_VERSION_NAMED => rmp_serde::from_slice(bytes).map_err(DecodeError::Named),
        PROTOCOL_VERSION_BINARY => Ok(postcard::from_bytes(bytes)?),
        other => Err(DecodeError::UnsupportedVersion(other)),
    }
}

/// Decode a response frame. See [`decode_request`].
pub fn decode_response(version: u16, bytes: &[u8]) -> Result<Response, DecodeError> {
    match version {
        PROTOCOL_VERSION_LEGACY => Ok(serde_json::from_slice(bytes)?),
        PROTOCOL_VERSION_NAMED => rmp_serde::from_slice(bytes).map_err(DecodeError::Named),
        PROTOCOL_VERSION_BINARY => Ok(postcard::from_bytes(bytes)?),
        other => Err(DecodeError::UnsupportedVersion(other)),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WatcherStats {
    pub directories: u64,
    pub excluded: u64,
    pub errors: u64,
    pub overflow_events: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WriterStats {
    pub commits: u64,
    pub last_commit_latency_ms: u32,
    pub generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MemoryStats {
    pub rss_bytes: u64,
    pub vm_peak_bytes: u64,
    pub vm_size_bytes: u64,
    pub vm_swap_bytes: u64,
}

/// OCR queue + worker observability snapshot exposed to CLI/GUI.
///
/// The daemon populates this on `Request::Status` when OCR is enabled.
/// All counts are best-effort point-in-time reads against the persistent
/// queue (`queue_*`) or in-memory worker counters (`drained_total`,
/// `last_drain_at`). `last_drain_at` uses Unix seconds with sentinel
/// `None` for "never drained since startup".
///
/// Contract: `queue_total == queue_pending + queue_failed`. Sliced in
/// the daemon via a single SQL round-trip (see
/// `OcrQueue::stats(max_attempts)`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OcrStats {
    pub queue_total: u64,
    pub queue_pending: u64,
    pub queue_failed: u64,
    pub drained_total: u64,
    pub last_drain_at: Option<i64>,
}

/// Live state of the out-of-process semantic worker, as tracked by
/// the daemon's supervisor. `Disabled` covers "not configured";
/// `NotFound` means `[semantic] enabled = true` but the worker
/// binary could not be located; `Backoff` means the last session
/// crashed/exited and the supervisor is waiting out its restart
/// backoff. `Downloading` is reserved for a future model-download
/// progress report; current supervisors never emit it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SemanticWorkerState {
    #[default]
    Disabled,
    NotFound,
    Starting,
    Downloading,
    Ready,
    Backoff,
}

impl std::fmt::Display for SemanticWorkerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            SemanticWorkerState::Disabled => "disabled",
            SemanticWorkerState::NotFound => "worker binary not found",
            SemanticWorkerState::Starting => "starting",
            SemanticWorkerState::Downloading => "downloading model",
            SemanticWorkerState::Ready => "ready",
            SemanticWorkerState::Backoff => "crashed, restarting with backoff",
        };
        f.write_str(s)
    }
}

/// Semantic-search availability block for `Response::Status`.
/// `enabled` reflects the operator's `[semantic] enabled` config
/// value; `state` reflects the worker process's live health. The
/// two disagree exactly when the feature silently degraded to
/// BM25-only (enabled=true, state != Ready) — which is the case
/// the GUI/CLI must surface instead of hiding.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SemanticStatus {
    pub enabled: bool,
    pub state: SemanticWorkerState,
}

/// Global-hotkey listener state for `Response::Status`. `backend`
/// is the listener implementation that ended up in charge
/// ("kglobalaccel", "portal"), `None` while probing or when the
/// listener task never got that far. `trigger` echoes the
/// configured accelerator; `bound` is true once the backend
/// confirmed the binding; `error` carries the failure string that
/// previously only reached the journal.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HotkeyStatus {
    pub backend: Option<String>,
    pub trigger: String,
    pub bound: bool,
    pub error: Option<String>,
}

/// Daemon self-description block for `Response::Status`: which
/// config file (if any) is in effect, whether it failed to parse
/// (the daemon then runs on built-in defaults instead of dying —
/// see `config_error`), which plugin instances registered, and any
/// non-fatal startup warnings (e.g. a malformed plugin instance
/// that was skipped). Plugin names are the generic instance ids
/// reported at registration; the wire schema names no plugin.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DaemonInfo {
    /// Resolved config path. `None` when no file exists and the
    /// daemon runs on pure defaults.
    pub config_path: Option<String>,
    /// Parse error that made the daemon fall back to defaults.
    pub config_error: Option<String>,
    /// Registered plugin/source instance ids, registration order.
    pub plugins: Vec<String>,
    /// Non-fatal startup warnings worth surfacing to the operator.
    pub startup_warnings: Vec<String>,
}

/// The oldest protocol version this build can negotiate with.
///
/// Bumped to 4 alongside [`PROTOCOL_VERSION`]: v4 redesigns the search
/// reply path as a stream of `SearchChunk` frames (`Phase::Initial`
/// then `Phase::Final`) per query epoch. v1–v3 frames are no longer
/// accepted — backward compat was dropped intentionally to clean up
/// the contract. Older clients must upgrade.
pub const MIN_PROTOCOL_VERSION: u16 = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    Toggle,
    Show,
    Hide,
    Search {
        q: String,
        limit: u32,
        explain: bool,
        /// Monotonically increasing per-connection query id assigned by
        /// the GUI. The daemon echoes it back on every
        /// [`Response::SearchChunk`] so the client can discard chunks
        /// for queries it has already superseded. Each new `Search`
        /// request also signals the daemon to cancel any in-flight
        /// search on the same connection — there is at most one active
        /// search per connection at any time. Required (no default):
        /// every v4 client tracks its own epoch.
        epoch: u64,
        /// Optional category constraint (R5). When set, the daemon
        /// over-fetches, drops non-matching hits BEFORE the limit
        /// truncation, and returns up to `limit` hits of this
        /// category — so a chip filter can surface matches that rank
        /// below the default page in the unfiltered list. Trailing
        /// `#[serde(default)]` field per the additive-wire
        /// convention (see `Hit::timestamp`).
        #[serde(default)]
        category: Option<lixun_core::Category>,
    },
    Reindex {
        paths: Vec<PathBuf>,
    },
    Status,
    RecordClick {
        doc_id: String,
    },
    RecordQuery {
        q: String,
    },
    RecordQueryClick {
        doc_id: String,
        query: String,
    },
    SearchHistory {
        limit: u32,
    },
    /// Open a preview window for the given hit. The GUI embeds the
    /// full Hit rather than a DocId because app / calculator /
    /// recent-query hits never reach Tantivy and so cannot be
    /// resolved from an id alone. The daemon writes the Hit to a
    /// tempfile and spawns `lixun-preview` with `--hit-json <path>`.
    /// Boxed to keep the `Request` enum compact.
    ///
    /// `monitor` carries the connector name (e.g. `"eDP-1"`,
    /// `"DP-2"`) of the display the launcher is currently on, so
    /// the preview binary can open on the same monitor without
    /// having to guess from a pointer position that may not even
    /// intersect its own (not-yet-mapped) surface. Optional for
    /// backward compat and because a GUI that fails to resolve its
    /// monitor still prefers to spawn a preview than to refuse
    /// one — the binary falls back to pointer-based selection.
    Preview {
        hit: Box<Hit>,
        monitor: Option<String>,
    },
    /// Tell the daemon to hide the currently-shown preview without
    /// killing the warm preview process. Sent by the launcher when
    /// the user presses Escape with `preview_mode_active=true`.
    /// The daemon translates this into `PreviewCommand::Hide` over
    /// the per-process preview socket; the preview hides its
    /// window, schedules its idle timer, and stays warm. The launcher
    /// updates its own mode so a delayed reply cannot close a new preview.
    PreviewHide,
    /// Hand the launcher's xdg-foreign-v2 export handle to the daemon
    /// so the preview process can transient-parent its xdg-toplevel
    /// onto the launcher's surface. The daemon forwards this to
    /// `PreviewCommand::SetParent` over the per-process preview
    /// socket, buffering until the preview reports `Ready` if the
    /// preview is still in `Starting`. Sent by the launcher right
    /// after its own surface realises and exports successfully; on
    /// compositors lacking `zxdg_exporter_v2` the launcher skips
    /// emitting this and the preview falls back to a plain centred
    /// xdg-toplevel.
    PreviewSetParent {
        handle: String,
    },
    /// Tell the daemon to drop any currently-imported launcher parent
    /// on the warm preview process. Forwarded as
    /// `PreviewCommand::ClearParent`. Sent by the launcher on hide
    /// so a subsequent re-export (with a new handle string) starts
    /// from a clean slate.
    PreviewClearParent,
    /// Report the launcher's current on-screen geometry so the
    /// preview process can decide whether to ask for the launcher
    /// to be hidden. Sent by the GUI whenever the launcher window
    /// is realised, resized, moved, or switches monitor. The
    /// daemon caches the latest value and forwards it to the warm
    /// preview process via
    /// [`PreviewCommand::LauncherGeometry`][preview-cmd], both on
    /// `ShowOrUpdate` (so a freshly-spawned preview always has a
    /// rect to compare against) and on every subsequent update.
    ///
    /// Coordinates are logical pixels in the coordinate space of
    /// the launcher's current monitor (not screen-global — Wayland
    /// clients never see a global space). The preview-side overlap
    /// test only makes sense when both windows are on the same
    /// monitor, which the `monitor` field lets the preview verify.
    ///
    /// [preview-cmd]: crate::preview::PreviewCommand::LauncherGeometry
    LauncherGeometry {
        /// Connector name of the launcher's monitor
        /// (`"eDP-1"`, `"DP-2"`, …).
        monitor: String,
        /// Launcher surface origin in monitor-local logical
        /// pixels. With the layer-shell setup this is the
        /// `margin_left` / `margin_top` pair the GUI uses on the
        /// Edge::Top + Edge::Left anchor.
        x: i32,
        y: i32,
        /// Launcher surface size in logical pixels.
        w: i32,
        h: i32,
    },
    /// Ask the daemon for the flattened CLI manifest contributed by
    /// every registered plugin. The host CLI uses this once at startup
    /// to synthesize subcommands without learning any plugin name at
    /// compile time.
    EnumeratePlugins,
    /// Invoke a plugin-registered CLI verb. `verb_path` is the
    /// position-ordered slice of names selected by the user
    /// (`[top, sub, sub, ...]`); `args` is the JSON-encoded argument
    /// map keyed by [`lixun_mutation::CliArg::name`].
    PluginCommand {
        verb_path: Vec<String>,
        args: serde_json::Value,
    },
    /// Read the daemon's currently-applied [`ImpactProfile`] without
    /// changing it. Response is [`Response::ImpactSnapshot`] with
    /// empty `applied_hot` / `requires_restart` and `persisted=false`.
    ImpactGet,
    /// Switch the daemon to a new [`SystemImpact`] level. Hot knobs
    /// (daemon nice, OCR worker tunables) re-apply immediately; the
    /// remainder require a daemon restart and are reported back in
    /// [`Response::ImpactSnapshot::requires_restart`]. When `persist`
    /// is true the new level is also written to
    /// `~/.config/lixun/config.toml` via `toml_edit` (preserves
    /// comments and unrelated keys).
    ImpactSet {
        level: SystemImpact,
        persist: bool,
    },
    /// Return the resolved [`ImpactProfile`] for the daemon's current
    /// level so the CLI can render an explanation table. Same shape as
    /// `ImpactGet` — both return [`Response::ImpactSnapshot`] — but
    /// kept as a distinct request to leave room for future explain-only
    /// fields without forcing every Get caller to opt in.
    ImpactExplain,
    /// Request the list of query prefixes that trigger exclusive plugin
    /// claims (e.g., `>` for shell, `=` for calculator). The GUI uses
    /// this on startup to skip the "Searching…" spinner for claimed
    /// queries, which respond in <10ms and would only flash visibly.
    ClaimedPrefixes,
    /// Ask the daemon for the user's most-frequently/recently used
    /// hits, resolved from the frecency store back into full `Hit`s
    /// via index hydration. The GUI renders these as the "Recent"
    /// section of the empty launcher (O4). Appended at the end of
    /// the enum so existing variants keep their wire identity.
    Recents {
        limit: u32,
    },
    /// Page the currently-shown preview without moving keyboard
    /// focus into the preview window (P11). Sent by the launcher
    /// while `preview_mode_active` on PgUp/PgDn (and Shift+Space
    /// page-back); the daemon forwards it to the warm preview
    /// process as [`preview::PreviewCommand::Scroll`] using the
    /// CURRENT preview epoch (scrolling does not change content, so
    /// no epoch bump). Appended at the end of the enum so existing
    /// variants keep their wire identity.
    PreviewScroll {
        down: bool,
        pages: u32,
    },
    /// Ranking control (C2): add (`hidden: true`) or remove
    /// (`hidden: false`) a doc id on the daemon's persistent
    /// blocklist. Blocklisted ids are dropped from every search
    /// result and from Recents. Reply is `Response::Ok`. Appended
    /// for wire stability.
    SetDocHidden {
        doc_id: String,
        hidden: bool,
    },
    /// Ranking control (C2): delete the learned frecency and
    /// query-latch state for one doc id, returning it to neutral
    /// ranking. Reply is `Response::Ok`. Appended for wire
    /// stability.
    ResetDocRanking {
        doc_id: String,
    },
    /// List the doc ids currently on the blocklist (C2). Reply is
    /// `Response::HiddenDocs`. Backs `lixun-cli hidden list` so
    /// hides are inspectable and undoable. Appended for wire
    /// stability.
    ListHiddenDocs,
    /// Read-only discovery on a separate v4 connection, before choosing a codec.
    Capabilities,
    RecordSelection {
        doc_id: String,
        query: String,
    },
    CleanPrivateHistory {
        apply: bool,
    },
    PreviewFragment {
        hit: Box<Hit>,
        monitor: Option<String>,
        fragment: Quote,
    },
    /// A source-defined locator. Appended to preserve positional command tags.
    PreviewLocation {
        hit: Box<Hit>,
        monitor: Option<String>,
        fragment: lixun_core::fragment::TextFragment,
    },
    /// Read-only summary. Keep both commands at the end for v5 positional tags.
    PreviewHistory {
        period: HistoryPeriod,
    },
    /// Apply only if the history and deletion counts still match the preview.
    ForgetHistory {
        preview: HistorySummary,
    },
    /// Keep these at the end to preserve positional wire tags.
    SourceStatuses,
    /// Queue exactly one registered instance. Ok acknowledges submission.
    SyncSource {
        instance_id: String,
    },
    /// Find directly linked items, identical copies and potential revisions.
    Related {
        doc_id: String,
    },
    /// Compare two related documents using only their indexed text.
    CompareRelated {
        doc_id: String,
        other_id: String,
    },
    /// Named groups of existing indexed documents. Keep new tags at the end.
    WorkSessions {
        command: WorkSessionCommand,
    },
}

pub use lixun_core::{RelatedItem, RelationReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComparisonKind {
    Context,
    Removed,
    Added,
    Gap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonLine {
    pub kind: ComparisonKind,
    pub text: String,
}

/// Rolling history windows. Only All includes queries with no saved timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryPeriod {
    Hour,
    Day,
    Week,
    All,
}

/// Counts only. No queries or document identifiers cross the socket for cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySummary {
    pub period: HistoryPeriod,
    pub queries: usize,
    pub clicks: usize,
    pub associations: usize,
    pub undated_kept: usize,
    /// Inclusive end of the preview window, in Unix seconds. Applying the
    /// preview must keep both endpoints fixed even if the clock changes.
    pub as_of: i64,
    pub revision: u64,
}

impl HistorySummary {
    pub fn is_empty(&self) -> bool {
        self.queries == 0 && self.clicks == 0 && self.associations == 0
    }
}

/// Legacy quote-only address. Its positional representation is frozen for v5.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quote {
    pub quote: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Initial,
    Final,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Ok,
    /// Streaming search reply. The daemon emits **one or two**
    /// `SearchChunk` frames per `Request::Search`, both carrying the
    /// same `epoch` as the request:
    ///
    /// * `Phase::Initial` — provisional. BM25-only hits with cheap
    ///   local rerank (frecency, latch). `calculation`, `top_hit`
    ///   and `explanations` are always omitted (None / empty). May
    ///   be skipped entirely in lexical-only mode (no ANN
    ///   configured): the daemon then sends a single `Phase::Final`
    ///   chunk and nothing else.
    /// * `Phase::Final` — authoritative. Full RRF over BM25 + text
    ///   ANN + image ANN, plugin fan-out, top-hit selection,
    ///   explanations populated when `Request::Search.explain` was
    ///   true. The client must treat removals as authoritative only
    ///   on `Final`.
    ///
    /// The client merges by stable [`Hit`] identity (source +
    /// doc_id). Empty `Initial` in hybrid mode does **not** clear
    /// the visible model — only `Final` may do that.
    SearchChunk {
        epoch: u64,
        phase: Phase,
        hits: Vec<Hit>,
        calculation: Option<lixun_core::Calculation>,
        top_hit: Option<lixun_core::DocId>,
        explanations: Vec<String>,
        #[serde(default)]
        claimed: bool,
    },
    Status {
        indexed_docs: u64,
        last_reindex: Option<DateTime<Utc>>,
        errors: u32,
        #[serde(default)]
        watcher: Option<WatcherStats>,
        #[serde(default)]
        writer: Option<WriterStats>,
        #[serde(default)]
        memory: Option<MemoryStats>,
        #[serde(default)]
        reindex_in_progress: bool,
        #[serde(default)]
        reindex_started: Option<DateTime<Utc>>,
        #[serde(default)]
        ocr: Option<OcrStats>,
        /// Semantic worker availability (F6). `None` from daemons
        /// that predate the field.
        #[serde(default)]
        semantic: Option<SemanticStatus>,
        /// Global-hotkey listener state (O7).
        #[serde(default)]
        hotkey: Option<HotkeyStatus>,
        /// Daemon config/plugin self-description (O2/O8).
        #[serde(default)]
        daemon: Option<DaemonInfo>,
    },
    Visibility {
        visible: bool,
    },
    Queries(Vec<String>),
    PluginManifest(lixun_mutation::CliManifest),
    PluginResult(serde_json::Value),
    PluginError(String),
    Error(String),
    ClaimedPrefixes(Vec<String>),
    /// Sent in lieu of `SearchChunk` when an in-flight search is
    /// preempted by a newer `Request::Search` carrying a higher
    /// `epoch`. Best-effort: short queries may still complete and
    /// emit a normal `SearchChunk` before the cancel signal lands.
    Cancelled {
        epoch: u64,
    },
    /// Reply to every `Impact*` request. `applied_hot` and
    /// `requires_restart` are populated only on `ImpactSet`; both
    /// empty for `ImpactGet` / `ImpactExplain`. `persisted` is true
    /// when the new level was successfully written to
    /// `config.toml`. The `profile` field carries every resolved
    /// knob value so the CLI can render an explanation table without
    /// a follow-up round-trip.
    ImpactSnapshot {
        level: SystemImpact,
        profile: ImpactProfileWire,
        #[serde(default)]
        applied_hot: Vec<String>,
        #[serde(default)]
        requires_restart: Vec<String>,
        #[serde(default)]
        persisted: bool,
    },
    /// Reply to [`Request::Recents`]: top frecency hits, best first.
    /// Hits are fully hydrated (icon, action, timestamp/size) so the
    /// GUI renders them through the normal result path. Appended at
    /// the end of the enum so existing variants keep their wire
    /// identity.
    Recents {
        hits: Vec<Hit>,
    },
    /// Reply to [`Request::ListHiddenDocs`]: every doc id on the
    /// ranking blocklist, sorted. Appended at the end of the enum so
    /// existing variants keep their wire identity.
    HiddenDocs(Vec<String>),
    Capabilities {
        versions: Vec<u16>,
        relative_date_sources: Vec<String>,
        record_selection: bool,
    },
    PrivateHistory {
        queries: usize,
        clicks: usize,
        associations: usize,
    },
    HistoryPreview(HistorySummary),
    HistoryForgotten(HistorySummary),
    SourceStatuses {
        sources: Vec<SourceStatus>,
    },
    Related {
        items: Vec<RelatedItem>,
        truncated: bool,
    },
    Comparison {
        lines: Vec<ComparisonLine>,
        truncated: bool,
    },
    WorkSessions {
        sessions: Vec<WorkSessionSummary>,
        selected: Option<WorkSession>,
    },
    SessionSuggestions {
        name: String,
        revision: u64,
        items: Vec<SessionSuggestion>,
        truncated: bool,
    },
}

impl Response {
    /// A terminal failure in place of a Final chunk. Use the existing Error
    /// payload so all three codecs and older CLI clients can read it.
    pub fn search_error(epoch: u64, detail: &str) -> Self {
        Self::Error(format!("search[{epoch}]: {detail}"))
    }

    /// Parse only the reserved prefix, leaving the diagnostic opaque.
    pub fn search_error_epoch(message: &str) -> Option<u64> {
        let (epoch, _) = message.strip_prefix("search[")?.split_once("]: ")?;
        epoch.parse().ok()
    }
}

/// Serde-friendly mirror of [`lixun_core::ImpactProfile`]. Lives in
/// `lixun-ipc` (not `lixun-core`) so `lixun-core` stays dep-light.
/// `Duration` collapses to `u64` seconds — every value the profile
/// stores is whole seconds, so no precision is lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactProfileWire {
    pub level: SystemImpact,
    pub tokio_worker_threads: usize,
    pub onnx_intra_threads: usize,
    pub onnx_inter_threads: usize,
    pub rayon_threads: usize,
    pub tantivy_heap_bytes: usize,
    pub tantivy_num_threads: usize,
    pub embed_batch_hint: usize,
    pub embed_concurrency_hint: Option<usize>,
    pub ocr_jobs_per_tick: usize,
    pub ocr_adaptive_throttle: bool,
    pub ocr_nice_level: i32,
    pub ocr_io_class_idle: bool,
    pub ocr_worker_interval_secs: u64,
    pub extract_cache_max_bytes: usize,
    pub max_file_size_bytes: u64,
    pub gloda_batch_size: usize,
    pub daemon_nice: i32,
    pub daemon_sched_idle: bool,
}

impl From<&ImpactProfile> for ImpactProfileWire {
    fn from(p: &ImpactProfile) -> Self {
        Self {
            level: p.level,
            tokio_worker_threads: p.tokio_worker_threads,
            onnx_intra_threads: p.onnx_intra_threads,
            onnx_inter_threads: p.onnx_inter_threads,
            rayon_threads: p.rayon_threads,
            tantivy_heap_bytes: p.tantivy_heap_bytes,
            tantivy_num_threads: p.tantivy_num_threads,
            embed_batch_hint: p.embed_batch_hint,
            embed_concurrency_hint: p.embed_concurrency_hint,
            ocr_jobs_per_tick: p.ocr_jobs_per_tick,
            ocr_adaptive_throttle: p.ocr_adaptive_throttle,
            ocr_nice_level: p.ocr_nice_level,
            ocr_io_class_idle: p.ocr_io_class_idle,
            ocr_worker_interval_secs: p.ocr_worker_interval.as_secs(),
            extract_cache_max_bytes: p.extract_cache_max_bytes,
            max_file_size_bytes: p.max_file_size_bytes,
            gloda_batch_size: p.gloda_batch_size,
            daemon_nice: p.daemon_nice,
            daemon_sched_idle: p.daemon_sched_idle,
        }
    }
}

/// Framing codec for a length, version and version-specific payload.
pub struct FrameCodec {
    state: DecodeState,
}

enum DecodeState {
    Header,
    Version(usize),
    Payload(usize, u16),
}

impl Default for FrameCodec {
    fn default() -> Self {
        Self {
            state: DecodeState::Header,
        }
    }
}

impl Encoder<Request> for FrameCodec {
    type Error = std::io::Error;

    fn encode(&mut self, item: Request, dst: &mut BytesMut) -> Result<(), Self::Error> {
        let (version, payload) = encode_request(&item)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let total_len = 2 + payload.len();
        if total_len > MAX_FRAME_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        dst.put_u32(total_len as u32);
        dst.put_u16(version);
        dst.put_slice(&payload);
        Ok(())
    }
}

impl Decoder for FrameCodec {
    type Item = Request;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        loop {
            match self.state {
                DecodeState::Header => {
                    if src.len() < 4 {
                        return Ok(None);
                    }
                    let len = src.get_u32() as usize;
                    if len < 2 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "frame too short for version",
                        ));
                    }
                    if len > MAX_FRAME_LEN {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "frame length exceeds maximum",
                        ));
                    }
                    self.state = DecodeState::Version(len);
                }
                DecodeState::Version(len) => {
                    if src.len() < 2 {
                        return Ok(None);
                    }
                    let version = src.get_u16();
                    if !(MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION_NAMED).contains(&version) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "version {} outside supported {}..={}",
                                version, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION_NAMED
                            ),
                        ));
                    }
                    self.state = DecodeState::Payload(len - 2, version);
                }
                DecodeState::Payload(len, version) => {
                    if src.len() < len {
                        return Ok(None);
                    }
                    let data = src.split_to(len);
                    let req = decode_request(version, &data)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    self.state = DecodeState::Header;
                    return Ok(Some(req));
                }
            }
        }
    }
}

/// Determine the socket path.
pub fn socket_path() -> PathBuf {
    let uid = get_uid_fallback();
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let path = PathBuf::from(runtime_dir).join("lixun.sock");
        return path;
    }
    PathBuf::from(format!("/tmp/lixun-{}.sock", uid))
}

pub(crate) fn get_uid_fallback() -> u32 {
    if let Ok(uid) = std::env::var("UID")
        && let Ok(uid) = uid.parse::<u32>()
    {
        return uid;
    }
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:")
                && let Ok(uid) = rest.split_whitespace().next().unwrap_or("0").parse::<u32>()
            {
                return uid;
            }
        }
    }
    1000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_groups_round_trip_in_all_codecs() {
        let id = "item:1".to_owned();
        let requests = [
            Request::WorkSessions {
                command: WorkSessionCommand::Suggest {
                    name: "材料".into(),
                },
            },
            Request::WorkSessions {
                command: WorkSessionCommand::AddSuggested {
                    name: "材料".into(),
                    expected_revision: 5,
                    doc_id: id.clone(),
                    token: "version".into(),
                },
            },
            Request::WorkSessions {
                command: WorkSessionCommand::Add {
                    name: "材料".into(),
                    doc_id: id.clone(),
                },
            },
            Request::WorkSessions {
                command: WorkSessionCommand::Remove {
                    name: "材料".into(),
                    key: 42,
                },
            },
            Request::Related { doc_id: id.clone() },
            Request::CompareRelated {
                doc_id: id,
                other_id: "item:2".into(),
            },
        ];
        let responses = [
            Response::SessionSuggestions {
                name: "材料".into(),
                revision: 5,
                items: vec![SessionSuggestion {
                    doc_id: "item:2".into(),
                    title: "Notes".into(),
                    subtitle: "Workshop".into(),
                    anchor_title: "Minutes".into(),
                    reason: SuggestionReason::OpenedNearby { seconds: 70 },
                    token: "version".into(),
                }],
                truncated: true,
            },
            Response::WorkSessions {
                sessions: vec![WorkSessionSummary {
                    name: "材料".into(),
                    count: 2,
                }],
                selected: Some(WorkSession {
                    revision: 5,
                    name: "材料".into(),
                    entries: vec![
                        WorkSessionEntry {
                            payload_digest: None,
                            key: 41,
                            hit: Some(fake_hit()),
                            changed: true,
                        },
                        WorkSessionEntry {
                            payload_digest: None,
                            key: 42,
                            hit: None,
                            changed: false,
                        },
                    ],
                }),
            },
            Response::WorkSessions {
                sessions: Vec::new(),
                selected: None,
            },
            Response::Related {
                items: vec![RelatedItem {
                    hit: fake_hit(),
                    reason: RelationReason::PossibleVersion,
                    can_compare: true,
                }],
                truncated: false,
            },
            Response::Comparison {
                lines: vec![ComparisonLine {
                    kind: ComparisonKind::Added,
                    text: "新版".into(),
                }],
                truncated: true,
            },
        ];
        for &version in SUPPORTED_VERSIONS {
            for request in &requests {
                let bytes = encode_request_for_version(version, request).unwrap();
                let back = decode_request(version, &bytes).unwrap();
                assert_eq!(
                    serde_json::to_value(back).unwrap(),
                    serde_json::to_value(request).unwrap()
                );
            }
            for response in &responses {
                let bytes = encode_response_for_version(version, response).unwrap();
                let back = decode_response(version, &bytes).unwrap();
                assert_eq!(
                    serde_json::to_value(back).unwrap(),
                    serde_json::to_value(response).unwrap()
                );
            }
        }
    }

    #[test]
    fn source_sync_round_trips_in_all_codecs() {
        let status = SourceStatus {
            instance_id: "archive-2".into(),
            kind: "archive".into(),
            running: true,
            queued: 1,
            manual: SourceSyncState::Queued,
            last_success: Some(42),
            last_error: Some("offline".into()),
            last_error_at: Some(45),
            last_failed: true,
        };
        for &version in SUPPORTED_VERSIONS {
            let bytes = encode_request_for_version(version, &Request::SourceStatuses).unwrap();
            assert!(matches!(
                decode_request(version, &bytes).unwrap(),
                Request::SourceStatuses
            ));
            let req = Request::SyncSource {
                instance_id: status.instance_id.clone(),
            };
            let bytes = encode_request_for_version(version, &req).unwrap();
            assert!(
                matches!(decode_request(version, &bytes).unwrap(), Request::SyncSource { instance_id } if instance_id == status.instance_id)
            );
            let resp = Response::SourceStatuses {
                sources: vec![status.clone()],
            };
            let bytes = encode_response_for_version(version, &resp).unwrap();
            assert!(
                matches!(decode_response(version, &bytes).unwrap(), Response::SourceStatuses { sources } if sources == [status.clone()])
            );
        }
    }

    #[test]
    fn history_preview_and_confirmation_round_trip_in_all_codecs() {
        let preview = HistorySummary {
            period: HistoryPeriod::Week,
            queries: 2,
            clicks: 4,
            associations: 3,
            undated_kept: 1,
            as_of: 1_800_000_000,
            revision: u64::MAX,
        };
        for &version in SUPPORTED_VERSIONS {
            let bytes = encode_request_for_version(
                version,
                &Request::PreviewHistory {
                    period: preview.period,
                },
            )
            .unwrap();
            assert!(matches!(
                decode_request(version, &bytes).unwrap(),
                Request::PreviewHistory {
                    period: HistoryPeriod::Week
                }
            ));
            let bytes =
                encode_request_for_version(version, &Request::ForgetHistory { preview }).unwrap();
            assert!(
                matches!(decode_request(version, &bytes).unwrap(), Request::ForgetHistory { preview: value } if value == preview)
            );
            let bytes =
                encode_response_for_version(version, &Response::HistoryPreview(preview)).unwrap();
            assert!(
                matches!(decode_response(version, &bytes).unwrap(), Response::HistoryPreview(value) if value == preview)
            );
            let bytes =
                encode_response_for_version(version, &Response::HistoryForgotten(preview)).unwrap();
            assert!(
                matches!(decode_response(version, &bytes).unwrap(), Response::HistoryForgotten(value) if value == preview)
            );
        }
    }

    #[test]
    fn terminal_search_errors_keep_epoch_in_every_codec() {
        for &version in SUPPORTED_VERSIONS {
            let response = Response::search_error(u64::MAX, "lookup failed: unavailable");
            let bytes = encode_response_for_version(version, &response).unwrap();
            let Response::Error(message) = decode_response(version, &bytes).unwrap() else {
                panic!("expected a legacy-readable error");
            };
            assert_eq!(Response::search_error_epoch(&message), Some(u64::MAX));
        }
        assert_eq!(Response::search_error_epoch("other error"), None);
        assert_eq!(Response::search_error_epoch("search[bad]: error"), None);
    }

    #[test]
    fn preview_fragment_and_location_round_trip_in_each_wire_format() {
        let requests = [
            Request::PreviewFragment {
                hit: Box::new(fake_hit()),
                monitor: None,
                fragment: Quote {
                    quote: "excerpt".into(),
                },
            },
            Request::PreviewLocation {
                hit: Box::new(fake_hit()),
                monitor: None,
                fragment: lixun_core::fragment::TextFragment {
                    quote: "excerpt".into(),
                    locator: Some("page=2".into()),
                },
            },
        ];
        for request in requests {
            for &version in SUPPORTED_VERSIONS {
                let bytes = encode_request_for_version(version, &request).unwrap();
                let decoded = decode_request(version, &bytes).unwrap();
                assert_eq!(
                    serde_json::to_value(decoded).unwrap(),
                    serde_json::to_value(&request).unwrap()
                );
            }
        }
    }

    #[test]
    fn versioned_result_frames_preserve_real_hits_and_plugin_values() {
        let mut app = fake_hit();
        app.action = lixun_core::Action::Launch {
            exec: vec!["app".into(), "a b".into()],
            terminal: false,
            desktop_id: None,
            desktop_file: None,
            working_dir: None,
        };
        let response = Response::Recents {
            hits: vec![fake_hit(), app],
        };
        for version in [
            PROTOCOL_VERSION_LEGACY,
            PROTOCOL_VERSION_BINARY,
            PROTOCOL_VERSION_NAMED,
        ] {
            let bytes = encode_response_for_version(version, &response).unwrap();
            let back = decode_response(version, &bytes).unwrap();
            assert_eq!(
                serde_json::to_value(back).unwrap(),
                serde_json::to_value(&response).unwrap()
            );
        }
        let data = serde_json::json!({"records": [1, null, true]});
        let bytes = encode_response_for_version(
            PROTOCOL_VERSION_NAMED,
            &Response::PluginResult(data.clone()),
        )
        .unwrap();
        assert!(
            matches!(decode_response(PROTOCOL_VERSION_NAMED, &bytes).unwrap(), Response::PluginResult(value) if value == data)
        );
    }

    #[test]
    fn test_encode_decode_toggle() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec.encode(Request::Toggle, &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(decoded, Request::Toggle));
    }

    #[test]
    fn test_decode_rejects_oversized_frame() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        buf.put_u32((MAX_FRAME_LEN + 1) as u32);
        buf.put_u16(PROTOCOL_VERSION);

        let err = codec.decode(&mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_encode_decode_search() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let req = Request::Search {
            q: "hello world".to_string(),
            limit: 10,
            explain: false,
            epoch: 42,
            category: Some(lixun_core::Category::Mail),
        };
        codec.encode(req.clone(), &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        match decoded {
            Request::Search {
                q,
                limit,
                explain,
                epoch,
                category,
            } => {
                assert_eq!(q, "hello world");
                assert_eq!(limit, 10);
                assert!(!explain);
                assert_eq!(epoch, 42);
                assert_eq!(category, Some(lixun_core::Category::Mail));
            }
            _ => panic!("Expected Search variant"),
        }
    }

    #[test]
    fn test_search_category_defaults_none_for_legacy_wire() {
        // A JSON frame written before the category field existed must
        // still decode (trailing #[serde(default)] convention).
        let legacy = r#"{"Search":{"q":"foo","limit":5,"explain":false,"epoch":7}}"#;
        let decoded: Request = serde_json::from_str(legacy).unwrap();
        match decoded {
            Request::Search { category, .. } => assert_eq!(category, None),
            other => panic!("expected Search, got {:?}", other),
        }
    }

    #[test]
    fn test_hidden_doc_requests_roundtrip() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec
            .encode(
                Request::SetDocHidden {
                    doc_id: "fs:/tmp/a".into(),
                    hidden: true,
                },
                &mut buf,
            )
            .unwrap();
        codec
            .encode(
                Request::ResetDocRanking {
                    doc_id: "fs:/tmp/a".into(),
                },
                &mut buf,
            )
            .unwrap();
        codec.encode(Request::ListHiddenDocs, &mut buf).unwrap();
        match codec.decode(&mut buf).unwrap().unwrap() {
            Request::SetDocHidden { doc_id, hidden } => {
                assert_eq!(doc_id, "fs:/tmp/a");
                assert!(hidden);
            }
            other => panic!("expected SetDocHidden, got {:?}", other),
        }
        match codec.decode(&mut buf).unwrap().unwrap() {
            Request::ResetDocRanking { doc_id } => assert_eq!(doc_id, "fs:/tmp/a"),
            other => panic!("expected ResetDocRanking, got {:?}", other),
        }
        assert!(matches!(
            codec.decode(&mut buf).unwrap().unwrap(),
            Request::ListHiddenDocs
        ));

        let resp = Response::HiddenDocs(vec!["fs:/tmp/a".into()]);
        let bytes = serde_json::to_vec(&resp).unwrap();
        match serde_json::from_slice::<Response>(&bytes).unwrap() {
            Response::HiddenDocs(ids) => assert_eq!(ids, vec!["fs:/tmp/a".to_string()]),
            other => panic!("expected HiddenDocs, got {:?}", other),
        }
    }

    #[test]
    fn test_encode_decode_reindex() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let req = Request::Reindex {
            paths: vec![PathBuf::from("/tmp/test")],
        };
        codec.encode(req, &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        match decoded {
            Request::Reindex { paths } => {
                assert_eq!(paths.len(), 1);
                assert_eq!(paths[0], PathBuf::from("/tmp/test"));
            }
            _ => panic!("Expected Reindex variant"),
        }
    }

    #[test]
    fn test_encode_decode_status() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec.encode(Request::Status, &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(decoded, Request::Status));
    }

    #[test]
    fn test_version_mismatch() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let json = serde_json::to_vec(&Request::Toggle).unwrap();
        buf.put_u32((2 + json.len()) as u32);
        buf.put_u16(99);
        buf.put_slice(&json);

        let result = codec.decode(&mut buf);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("outside supported"),
            "expected 'outside supported' in error, got: {}",
            err
        );
    }

    #[test]
    fn test_codec_rejects_protocol_v3_frame() {
        // v4 breaks backward compat: MIN_PROTOCOL_VERSION=4.
        // v3 frames must be rejected.
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let json = serde_json::to_vec(&Request::Toggle).unwrap();
        buf.put_u32((2 + json.len()) as u32);
        buf.put_u16(3);
        buf.put_slice(&json);

        let result = codec.decode(&mut buf);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("outside supported"),
            "expected 'outside supported' in error, got: {}",
            err
        );
    }

    #[test]
    fn test_search_chunk_roundtrip_initial() {
        let resp = Response::SearchChunk {
            epoch: 1,
            phase: Phase::Initial,
            hits: vec![],
            calculation: None,
            top_hit: None,
            explanations: vec![],
            claimed: false,
        };
        let json = serde_json::to_vec(&resp).unwrap();
        let decoded: Response = serde_json::from_slice(&json).unwrap();
        match decoded {
            Response::SearchChunk {
                epoch,
                phase,
                hits,
                calculation,
                top_hit,
                explanations,
                claimed,
            } => {
                assert_eq!(epoch, 1);
                assert_eq!(phase, Phase::Initial);
                assert!(hits.is_empty());
                assert!(calculation.is_none());
                assert!(top_hit.is_none());
                assert!(explanations.is_empty());
                assert!(!claimed);
            }
            _ => panic!("expected SearchChunk"),
        }
    }

    #[test]
    fn test_search_chunk_roundtrip_final() {
        let resp = Response::SearchChunk {
            epoch: 2,
            phase: Phase::Final,
            hits: vec![fake_hit()],
            calculation: Some(lixun_core::Calculation {
                expr: "2+2".into(),
                result: "4".into(),
            }),
            top_hit: Some(lixun_core::DocId("fs:/tmp/demo.txt".into())),
            explanations: vec!["test".into()],
            claimed: false,
        };
        let json = serde_json::to_vec(&resp).unwrap();
        let decoded: Response = serde_json::from_slice(&json).unwrap();
        match decoded {
            Response::SearchChunk {
                epoch,
                phase,
                hits,
                calculation,
                top_hit,
                explanations,
                claimed,
            } => {
                assert_eq!(epoch, 2);
                assert_eq!(phase, Phase::Final);
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].id.0, "fs:/tmp/demo.txt");
                let c = calculation.expect("calculation present");
                assert_eq!(c.expr, "2+2");
                assert_eq!(c.result, "4");
                assert_eq!(
                    top_hit.as_ref().map(|d| d.0.as_str()),
                    Some("fs:/tmp/demo.txt")
                );
                assert_eq!(explanations, vec!["test".to_string()]);
                assert!(!claimed);
            }
            _ => panic!("expected SearchChunk"),
        }
    }

    #[test]
    fn test_phase_serialization_stability() {
        let initial_json = serde_json::to_string(&Phase::Initial).unwrap();
        assert_eq!(initial_json, r#""Initial""#);
        let final_json = serde_json::to_string(&Phase::Final).unwrap();
        assert_eq!(final_json, r#""Final""#);

        let initial_back: Phase = serde_json::from_str(&initial_json).unwrap();
        assert_eq!(initial_back, Phase::Initial);
        let final_back: Phase = serde_json::from_str(&final_json).unwrap();
        assert_eq!(final_back, Phase::Final);
    }

    #[test]
    fn test_record_query_click_roundtrip() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let req = Request::RecordQueryClick {
            doc_id: "fs:/a".into(),
            query: "foo".into(),
        };
        codec.encode(req, &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        match decoded {
            Request::RecordQueryClick { doc_id, query } => {
                assert_eq!(doc_id, "fs:/a");
                assert_eq!(query, "foo");
            }
            other => panic!("Expected RecordQueryClick, got {:?}", other),
        }
    }

    #[test]
    fn test_incomplete_frame_returns_none() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        buf.put_u32(10);
        let result = codec.decode(&mut buf).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_empty_buffer_returns_none() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let result = codec.decode(&mut buf).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_multiple_requests_in_buffer() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec.encode(Request::Toggle, &mut buf).unwrap();
        codec.encode(Request::Status, &mut buf).unwrap();

        let first = codec.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(first, Request::Toggle));

        let second = codec.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(second, Request::Status));
    }

    #[test]
    fn test_socket_path_format() {
        let expected = match std::env::var("XDG_RUNTIME_DIR") {
            Ok(dir) => PathBuf::from(dir).join("lixun.sock"),
            Err(_) => PathBuf::from(format!("/tmp/lixun-{}.sock", get_uid_fallback())),
        };
        assert_eq!(socket_path(), expected);
    }

    fn fake_hit() -> Hit {
        use lixun_core::{Action, Category, DocId};
        Hit {
            id: DocId("fs:/tmp/demo.txt".into()),
            category: Category::File,
            title: "demo.txt".into(),
            subtitle: "/tmp".into(),
            icon_name: None,
            kind_label: Some("Plain text".into()),
            score: 1.0,
            action: Action::OpenFile {
                path: "/tmp/demo.txt".into(),
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            body: None,
            secondary_action: None,
            source_instance: String::new(),
            row_menu: lixun_core::RowMenuDef::empty(),
            mime: None,
            timestamp: None,
            size: None,
        }
    }

    #[test]
    fn test_encode_decode_preview_roundtrips_full_hit() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let req = Request::Preview {
            hit: Box::new(fake_hit()),
            monitor: Some("eDP-1".into()),
        };
        codec.encode(req, &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        match decoded {
            Request::Preview { hit, monitor } => {
                assert_eq!(hit.id.0, "fs:/tmp/demo.txt");
                assert_eq!(hit.title, "demo.txt");
                assert!(matches!(hit.action, lixun_core::Action::OpenFile { .. }));
                assert_eq!(monitor.as_deref(), Some("eDP-1"));
            }
            other => panic!("Expected Preview variant, got {:?}", other),
        }
    }

    #[test]
    fn test_preview_monitor_none_roundtrips() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        let req = Request::Preview {
            hit: Box::new(fake_hit()),
            monitor: None,
        };
        codec.encode(req, &mut buf).unwrap();
        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        match decoded {
            Request::Preview { monitor, .. } => assert_eq!(monitor, None),
            other => panic!("Expected Preview variant, got {:?}", other),
        }
    }

    #[test]
    fn test_preview_interleaved_with_other_variants() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec.encode(Request::Toggle, &mut buf).unwrap();
        codec
            .encode(
                Request::Preview {
                    hit: Box::new(fake_hit()),
                    monitor: None,
                },
                &mut buf,
            )
            .unwrap();
        codec.encode(Request::Status, &mut buf).unwrap();

        assert!(matches!(
            codec.decode(&mut buf).unwrap().unwrap(),
            Request::Toggle
        ));
        assert!(matches!(
            codec.decode(&mut buf).unwrap().unwrap(),
            Request::Preview { .. }
        ));
        assert!(matches!(
            codec.decode(&mut buf).unwrap().unwrap(),
            Request::Status
        ));
    }

    #[test]
    fn test_impact_snapshot_roundtrips_via_serde_json() {
        let profile = lixun_core::ImpactProfile::from_level(lixun_core::SystemImpact::Medium, 8);
        let wire = ImpactProfileWire::from(&profile);
        let resp = Response::ImpactSnapshot {
            level: lixun_core::SystemImpact::Medium,
            profile: wire.clone(),
            applied_hot: vec!["daemon_nice".into(), "ocr_jobs_per_tick".into()],
            requires_restart: vec!["tokio_worker_threads".into()],
            persisted: true,
        };
        let bytes = serde_json::to_vec(&resp).unwrap();
        let back: Response = serde_json::from_slice(&bytes).unwrap();
        match back {
            Response::ImpactSnapshot {
                level,
                profile,
                applied_hot,
                requires_restart,
                persisted,
            } => {
                assert_eq!(level, lixun_core::SystemImpact::Medium);
                assert_eq!(profile, wire);
                assert_eq!(profile.tokio_worker_threads, 4);
                assert_eq!(profile.ocr_worker_interval_secs, 5);
                assert_eq!(applied_hot.len(), 2);
                assert_eq!(requires_restart, vec!["tokio_worker_threads".to_string()]);
                assert!(persisted);
            }
            other => panic!("expected ImpactSnapshot, got {:?}", other),
        }
    }

    #[test]
    fn test_impact_set_request_roundtrips_via_codec() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec
            .encode(
                Request::ImpactSet {
                    level: lixun_core::SystemImpact::Low,
                    persist: true,
                },
                &mut buf,
            )
            .unwrap();
        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        match decoded {
            Request::ImpactSet { level, persist } => {
                assert_eq!(level, lixun_core::SystemImpact::Low);
                assert!(persist);
            }
            other => panic!("expected ImpactSet, got {:?}", other),
        }
    }

    #[test]
    fn test_impact_get_and_explain_roundtrip_via_codec() {
        let mut codec = FrameCodec::default();
        let mut buf = BytesMut::new();
        codec.encode(Request::ImpactGet, &mut buf).unwrap();
        codec.encode(Request::ImpactExplain, &mut buf).unwrap();
        assert!(matches!(
            codec.decode(&mut buf).unwrap().unwrap(),
            Request::ImpactGet
        ));
        assert!(matches!(
            codec.decode(&mut buf).unwrap().unwrap(),
            Request::ImpactExplain
        ));
    }

    #[test]
    fn encode_response_for_version_emits_legacy_json() {
        let resp = Response::Visibility { visible: true };
        let bytes = encode_response_for_version(PROTOCOL_VERSION_LEGACY, &resp)
            .expect("legacy version must encode");
        assert_eq!(
            bytes.first().copied(),
            Some(b'{'),
            "v4 payload must be JSON-leading, got prefix {:?}",
            bytes.first()
        );
        let back =
            decode_response(PROTOCOL_VERSION_LEGACY, &bytes).expect("legacy bytes must decode");
        assert!(matches!(back, Response::Visibility { visible: true }));
    }

    #[test]
    fn encode_response_for_version_emits_binary_postcard() {
        let resp = Response::Visibility { visible: true };
        let bytes = encode_response_for_version(PROTOCOL_VERSION_BINARY, &resp)
            .expect("binary version must encode");
        assert_ne!(
            bytes.first().copied(),
            Some(b'{'),
            "v5 payload must not be JSON-leading; got {:?}",
            bytes.first()
        );
        let back = decode_response(PROTOCOL_VERSION_BINARY, &bytes)
            .expect("binary bytes must decode via postcard");
        assert!(matches!(back, Response::Visibility { visible: true }));
    }

    #[test]
    fn encode_response_for_version_rejects_unknown() {
        let resp = Response::Visibility { visible: true };
        let err = encode_response_for_version(99, &resp).expect_err("unknown version must error");
        match err {
            EncodeError::UnsupportedVersion(v) => assert_eq!(v, 99),
            other => panic!("expected UnsupportedVersion(99), got {:?}", other),
        }
    }

    #[test]
    fn rolling_upgrade_v5_daemon_serves_v4_cli_status_round_trip() {
        let req = Request::Status;
        let req_bytes = encode_request_for_version(PROTOCOL_VERSION_LEGACY, &req)
            .expect("v4 CLI encodes request");
        let req_back = decode_request(PROTOCOL_VERSION_LEGACY, &req_bytes)
            .expect("v5 daemon decodes v4 request");
        assert!(matches!(req_back, Request::Status));

        let resp = Response::Status {
            indexed_docs: 42,
            last_reindex: None,
            errors: 0,
            watcher: None,
            writer: None,
            memory: None,
            reindex_in_progress: false,
            reindex_started: None,
            ocr: None,
            semantic: None,
            hotkey: None,
            daemon: None,
        };
        let resp_bytes = encode_response_for_version(PROTOCOL_VERSION_LEGACY, &resp)
            .expect("v5 daemon honours negotiated v4 for response");
        let resp_back = decode_response(PROTOCOL_VERSION_LEGACY, &resp_bytes)
            .expect("v4 CLI decodes the JSON response");
        match resp_back {
            Response::Status { indexed_docs, .. } => assert_eq!(indexed_docs, 42),
            other => panic!("expected Status, got {:?}", other),
        }
    }
}
