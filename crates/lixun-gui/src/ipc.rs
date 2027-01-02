//! IPC client: push-based event delivery via async_channel.
//!
//! Architecture change from polling: IPC thread sends typed IpcMessage events
//! through async_channel, GUI receives via glib::spawn_future_local. Each
//! message carries epoch for stale-detection. Final-only batching: Initial
//! chunks buffered, only Final triggers GTK model update (single rebuild per
//! query vs previous double rebuild).
//!
//! The search path holds ONE persistent daemon connection: requests are
//! written immediately on keystroke and a dedicated reader thread streams
//! chunks back. Sending every search on the same connection is what arms
//! the daemon's same-connection preemption (a new Search cancels the
//! previous in-flight one server-side), and it removes the per-keystroke
//! connect + connection-setup cost of the old one-shot transport.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use lixun_core::{Category, DocId, Hit};
use lixun_ipc::{Phase, Request, Response, socket_path};

/// One queued search request: query text, page limit, session epoch,
/// optional category constraint (R5 — daemon-side chip filtering).
pub(crate) type SearchRequest = (String, u32, u64, Option<Category>);

#[derive(Debug, Clone)]
pub(crate) enum IpcMessage {
    // The wire `Response::SearchChunk` also carries a `calculation`
    // field; the GUI drops it here — calculator results present as a
    // normal hit row, so the status-bar calculation path is gone.
    SearchChunk {
        epoch: u64,
        phase: Phase,
        hits: Vec<Hit>,
        top_hit: Option<DocId>,
        claimed: bool,
        /// Per-hit ranking explanations, index-aligned with `hits`
        /// (R9). Populated on Final chunks because the GUI now sends
        /// `explain: true`; empty for Initial chunks and older
        /// daemons.
        explanations: Vec<String>,
    },
    /// The search never reached the daemon (connect/write failed and
    /// the retry didn't either) or the reader lost the connection
    /// mid-search, or the daemon reported a terminal search error.
    /// Deliberately NOT a synthetic empty Final: an empty
    /// Final renders as an authoritative "No results" for a query the
    /// daemon never answered. The GUI shows a daemon-unresponsive
    /// state with a Relaunch affordance instead.
    TransportFailed { epoch: u64 },
    /// `READ_WATCHDOG` expired with a search still awaiting its
    /// Final. The reader keeps the connection open, so a late Final
    /// may still follow; the GUI keeps its spinner up rather than
    /// claiming "No results".
    SearchTimeout { epoch: u64 },
}

pub(crate) struct IpcClient {
    pub(crate) request_tx: mpsc::Sender<SearchRequest>,
}

impl Clone for IpcClient {
    fn clone(&self) -> Self {
        Self {
            request_tx: self.request_tx.clone(),
        }
    }
}

/// The persistent search connection: the writer half plus a liveness flag
/// the companion reader clears when it exits. The two halves are separate
/// fds (`try_clone` dups the socket), so a dead reader does NOT make the
/// writer's `write_all` fail — without this flag the writer would keep
/// shipping searches nobody reads. Checked before every write.
struct Conn {
    stream: std::os::unix::net::UnixStream,
    reader_alive: Arc<AtomicBool>,
    pending: PendingSearch,
}

/// Track each socket independently so a dying connection cannot report
/// failure for a query that was retried on its replacement.
type PendingSearch = Arc<Mutex<Option<(u64, Instant)>>>;

/// Clears the connection's liveness flag on every `read_loop` exit path.
struct ReaderAliveGuard(Arc<AtomicBool>);

impl Drop for ReaderAliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The first expiry is advisory. A pending search is abandoned only
/// after the longer client deadline.
const READ_WATCHDOG: Duration = Duration::from_secs(10);

pub(crate) fn start_ipc_thread(
    session_epoch: Arc<AtomicU64>,
) -> (IpcClient, async_channel::Receiver<IpcMessage>) {
    let (tx, rx) = mpsc::channel::<SearchRequest>();
    let (event_tx, event_rx) = async_channel::unbounded::<IpcMessage>();
    std::thread::spawn(move || {
        let mut conn: Option<Conn> = None;

        while let Ok((query, limit, epoch_at_send, category)) = rx.recv() {
            if epoch_at_send != session_epoch.load(Ordering::SeqCst) {
                tracing::debug!(
                    "ipc: skipping superseded search request (epoch {})",
                    epoch_at_send
                );
                continue;
            }
            tracing::debug!(limit, epoch_at_send, "sending search");

            // `explain: true` (R9): the Get Info popover surfaces the
            // top ranking multipliers, so the daemon's breakdown
            // pipeline is no longer discarded.
            let req = Request::Search {
                q: query,
                limit,
                explain: true,
                epoch: epoch_at_send,
                category,
            };
            let Some(frame) = encode_frame(&req) else {
                let _ = event_tx.send_blocking(IpcMessage::TransportFailed {
                    epoch: epoch_at_send,
                });
                continue;
            };

            // Try the live connection first; on write failure (daemon
            // restarted, socket dropped) reconnect once and retry.
            let sent =
                send_search_frame(&mut conn, &frame, &session_epoch, &event_tx, epoch_at_send);
            if !sent {
                tracing::error!("ipc: failed to send search request to daemon");
                // Tell the GUI the transport is down for the current
                // session so it can show an actionable error instead
                // of a fabricated "No results".
                if epoch_at_send == session_epoch.load(Ordering::SeqCst) {
                    let _ = event_tx.send_blocking(IpcMessage::TransportFailed {
                        epoch: epoch_at_send,
                    });
                }
            }
        }
    });

    (IpcClient { request_tx: tx }, event_rx)
}

/// Connect to the daemon and spawn the companion reader thread that
/// consumes response frames for the connection's whole lifetime.
fn connect_with_reader(
    session_epoch: &Arc<AtomicU64>,
    event_tx: &async_channel::Sender<IpcMessage>,
) -> Option<Conn> {
    let sock = socket_path();
    let stream = match std::os::unix::net::UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to connect to daemon at {:?}: {}", sock, e);
            return None;
        }
    };
    stream.set_write_timeout(Some(READ_WATCHDOG)).ok()?;
    stream.set_read_timeout(Some(READ_WATCHDOG)).ok()?;
    let reader = match stream.try_clone() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to clone daemon stream for reader: {}", e);
            return None;
        }
    };
    let reader_alive = Arc::new(AtomicBool::new(true));
    let session_epoch = Arc::clone(session_epoch);
    let event_tx = event_tx.clone();
    let pending = PendingSearch::default();
    let reader_pending = Arc::clone(&pending);
    let alive = Arc::clone(&reader_alive);
    std::thread::spawn(move || read_loop(reader, session_epoch, event_tx, reader_pending, alive));
    Some(Conn {
        stream,
        reader_alive,
        pending,
    })
}

/// Reader half of the persistent connection: streams response frames,
/// drops stale chunks (session epoch moved on), and forwards live ones
/// to the GUI event channel. Exits when the connection dies; clearing
/// `reader_alive` on the way out tells the writer to reconnect on the
/// next request instead of writing into a socket nobody is draining.
fn read_loop(
    mut stream: std::os::unix::net::UnixStream,
    session_epoch: Arc<AtomicU64>,
    event_tx: async_channel::Sender<IpcMessage>,
    pending: PendingSearch,
    reader_alive: Arc<AtomicBool>,
) {
    let _alive = ReaderAliveGuard(reader_alive);

    // Highest epoch the watchdog already flagged, so a search that
    // stays pending across several expiries produces one
    // `SearchTimeout`, not one per READ_WATCHDOG period.
    let mut last_timeout = None;

    let pending_now = || {
        pending
            .lock()
            .unwrap()
            .filter(|(epoch, _)| *epoch == session_epoch.load(Ordering::SeqCst))
    };

    let complete = |epoch| {
        pending
            .lock()
            .unwrap()
            .take_if(|(sent, _)| *sent == epoch)
            .is_some()
    };
    let fail_if_pending = || {
        if let Some((epoch, _)) = pending_now()
            && complete(epoch)
        {
            let _ = event_tx.send_blocking(IpcMessage::TransportFailed { epoch });
        }
    };

    let mut on_idle = || {
        let Some((epoch, started)) = pending_now() else {
            return true;
        };
        if started.elapsed() >= lixun_ipc::SEARCH_CLIENT_TIMEOUT {
            return false;
        }
        if last_timeout != Some(epoch) {
            let _ = event_tx.send_blocking(IpcMessage::SearchTimeout { epoch });
            last_timeout = Some(epoch);
        }
        true
    };

    loop {
        match read_response(&mut stream, &mut on_idle) {
            Ok(Response::SearchChunk {
                epoch: resp_epoch,
                phase,
                hits,
                calculation: _,
                top_hit,
                explanations,
                claimed,
            }) => {
                // Authoritative stale check at hand-off time: the chunk
                // belongs to the session it was requested in; anything
                // else is a superseded search still draining.
                if resp_epoch != session_epoch.load(Ordering::SeqCst) {
                    tracing::debug!(
                        "ipc: dropping stale chunk (epoch {}, session moved on)",
                        resp_epoch
                    );
                    continue;
                }
                let is_final = matches!(phase, Phase::Final);
                if is_final && !complete(resp_epoch) {
                    continue;
                }
                tracing::debug!(
                    "ipc: chunk received epoch={} phase={:?} hits={}",
                    resp_epoch,
                    phase,
                    hits.len()
                );
                let _ = event_tx.send_blocking(IpcMessage::SearchChunk {
                    epoch: resp_epoch,
                    phase,
                    hits,
                    top_hit,
                    claimed,
                    explanations,
                });
            }
            Ok(Response::Error(message)) => {
                if let Some(epoch) = Response::search_error_epoch(&message) {
                    if epoch == session_epoch.load(Ordering::SeqCst) && complete(epoch) {
                        let _ = event_tx.send_blocking(IpcMessage::TransportFailed { epoch });
                    }
                } else {
                    fail_if_pending();
                    return;
                }
            }
            Ok(Response::Cancelled {
                epoch: cancelled_epoch,
            }) => {
                // Server-side preemption ack for a superseded search;
                // nothing to deliver.
                tracing::debug!(
                    "ipc: search cancelled server-side (epoch {})",
                    cancelled_epoch
                );
            }
            Ok(other) => {
                tracing::debug!(
                    "ipc: ignoring unexpected response variant: {:?}",
                    std::mem::discriminant(&other)
                );
            }
            Err(e) => {
                tracing::debug!("ipc: reader connection closed: {}", e);
                fail_if_pending();
                return;
            }
        }
    }
}

/// Length-prefix + version frame for a request, ready to write.
fn encode_frame(req: &Request) -> Option<Vec<u8>> {
    let version = if matches!(req, Request::Capabilities) {
        lixun_ipc::PROTOCOL_VERSION_LEGACY
    } else {
        PEER_VERSION.load(Ordering::Relaxed)
    };
    let payload = match lixun_ipc::encode_request_for_version(version, req) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("Failed to serialize request: {}", e);
            return None;
        }
    };
    let total_len = (2 + payload.len()) as u32;
    let mut buf = Vec::with_capacity(4 + 2 + payload.len());
    buf.extend_from_slice(&total_len.to_be_bytes());
    buf.extend_from_slice(&version.to_be_bytes());
    buf.extend_from_slice(&payload);
    Some(buf)
}

/// One-shot request/response round-trip over a fresh connection with
/// a 500 ms read bound. Shared core of every side-channel fetch
/// (history, status, recents, claimed prefixes): a wedged or
/// restarting daemon must degrade to "no data", never hang a caller.
/// Blocking — run on a worker thread unless the call site tolerates
/// up to ~500 ms (startup-only fetches).
fn one_shot_request(req: &Request) -> Option<Response> {
    one_shot_with_timeout(req, std::time::Duration::from_millis(500))
}

pub(crate) fn show_repaired_launcher() -> bool {
    matches!(
        one_shot_with_timeout(&Request::Show, std::time::Duration::from_secs(12)),
        Some(Response::Visibility { visible: true })
    )
}

fn one_shot_with_timeout(req: &Request, timeout: std::time::Duration) -> Option<Response> {
    let sock = socket_path();
    let buf = encode_frame(req)?;
    let mut stream = std::os::unix::net::UnixStream::connect(&sock).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    stream.write_all(&buf).ok()?;
    read_response(&mut stream, || false).ok()
}

/// A timeout while reading a split header must preserve the bytes already
/// received. The persistent reader can wait again until its query deadline.
fn read_response(
    stream: &mut impl Read,
    mut on_idle: impl FnMut() -> bool,
) -> std::io::Result<Response> {
    use std::io::{Error, ErrorKind};

    let mut header = [0u8; 4];
    let mut received = 0;
    while received < header.len() {
        match stream.read(&mut header[received..]) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => received += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && on_idle() =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    let resp_len = u32::from_be_bytes(header) as usize;
    if !(2..=lixun_ipc::MAX_FRAME_LEN).contains(&resp_len) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "bad response frame length",
        ));
    }
    let mut version_buf = [0u8; 2];
    stream.read_exact(&mut version_buf)?;
    let resp_version = u16::from_be_bytes(version_buf);
    let mut resp_buf = vec![0u8; resp_len - 2];
    stream.read_exact(&mut resp_buf)?;
    lixun_ipc::decode_response(resp_version, &resp_buf)
        .map_err(|error| Error::new(ErrorKind::InvalidData, error))
}

/// Run `fetch` on a worker thread and deliver its result back on the
/// GTK main loop. The standard pattern for keeping one-shot daemon
/// round-trips off the main thread (K8b): `std::thread` + bounded
/// `async_channel` + `glib::spawn_future_local`, mirroring
/// `start_ipc_thread`'s boundary. Must be called from the main
/// thread (the delivery future is spawned on the default
/// MainContext).
fn fetch_async<T: Send + 'static>(
    fetch: impl FnOnce() -> T + Send + 'static,
    on_done: impl FnOnce(T) + 'static,
) {
    let (tx, rx) = async_channel::bounded::<T>(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(fetch());
    });
    glib::spawn_future_local(async move {
        if let Ok(value) = rx.recv().await {
            on_done(value);
        }
    });
}

/// One-shot requests for interactive panels, including slower index reads.
pub(crate) fn request_async(request: Request, on_done: impl FnOnce(Option<Response>) + 'static) {
    fetch_async(
        move || one_shot_with_timeout(&request, Duration::from_secs(10)),
        on_done,
    );
}

pub(crate) fn request_search_history(limit: u32) -> Vec<String> {
    match one_shot_request(&Request::SearchHistory { limit }) {
        Some(Response::Queries(qs)) => qs,
        _ => Vec::new(),
    }
}

/// Async wrapper for [`request_search_history`]: the blocking 500 ms
/// round-trip runs on a worker thread; `on_done` runs back on the
/// GTK main loop (K8b — the Up-arrow history fetch must never stall
/// the key handler).
pub(crate) fn fetch_search_history_async(limit: u32, on_done: impl FnOnce(Vec<String>) + 'static) {
    fetch_async(move || request_search_history(limit), on_done);
}

/// Fetch the daemon's frecency-backed recent hits (O4) off the main
/// thread; `on_done` runs on the GTK main loop with the hydrated
/// hits (empty on transport failure or an older daemon).
pub(crate) fn fetch_recents_async(limit: u32, on_done: impl FnOnce(Vec<Hit>) + 'static) {
    fetch_async(
        move || match one_shot_request(&Request::Recents { limit }) {
            Some(Response::Recents { hits }) => hits,
            _ => Vec::new(),
        },
        on_done,
    );
}

/// Everything the GUI wants from one `Request::Status` round-trip:
/// the zero-hit indexing check plus the live semantic/config health
/// the daemon now reports (F6/O2).
#[derive(Debug, Clone, Default)]
pub(crate) struct DaemonStatusSnapshot {
    pub(crate) indexed_docs: u64,
    pub(crate) reindex_in_progress: bool,
    /// `Some((config_enabled, human state label, worker_ready))`
    /// when the daemon reports the semantic block.
    pub(crate) semantic: Option<(bool, String, bool)>,
    /// Config parse error the daemon fell back to defaults over.
    pub(crate) config_error: Option<String>,
}

/// One-shot `Request::Status` round-trip (500 ms bound). Blocking —
/// callers run this on a worker thread (never the GTK main thread).
pub(crate) fn request_daemon_status() -> Option<DaemonStatusSnapshot> {
    match one_shot_request(&Request::Status) {
        Some(Response::Status {
            indexed_docs,
            reindex_in_progress,
            semantic,
            daemon,
            ..
        }) => Some(DaemonStatusSnapshot {
            indexed_docs,
            reindex_in_progress,
            semantic: semantic.map(|s| {
                (
                    s.enabled,
                    s.state.to_string(),
                    s.state == lixun_ipc::SemanticWorkerState::Ready,
                )
            }),
            config_error: daemon.and_then(|d| d.config_error),
        }),
        _ => None,
    }
}

/// Async wrapper for [`request_daemon_status`].
pub(crate) fn fetch_daemon_status_async(
    on_done: impl FnOnce(Option<DaemonStatusSnapshot>) + 'static,
) {
    fetch_async(request_daemon_status, on_done);
}

/// Fire-and-forget preview page request (P11): the daemon forwards
/// it to the warm preview process as `PreviewCommand::Scroll`.
pub(crate) fn send_preview_scroll(down: bool, pages: u32) {
    send_request_fire_and_forget(&Request::PreviewScroll { down, pages });
}

pub(crate) fn dispatch_click_pair(doc_id: &str, query: &str) {
    // GUI-synthetic rows (recent-search, web-search fallback, "Show
    // more results") never reach the daemon's ranking stores: their
    // ids are not index docs, so recording them would only pollute
    // frecency with unresolvable entries.
    if crate::factory::is_synthetic_doc_id(doc_id) {
        return;
    }
    if SUPPORTS_SELECTION.load(Ordering::Relaxed) {
        send_request_fire_and_forget(&Request::RecordSelection {
            doc_id: doc_id.into(),
            query: query.into(),
        });
        return;
    }
    for req in build_click_pair(doc_id, query) {
        send_request_fire_and_forget(&req);
    }
}

/// Fire-and-forget ranking-blocklist update (C2, "Hide from
/// Results" row verb).
pub(crate) fn send_set_doc_hidden(doc_id: &str, hidden: bool) {
    send_request_fire_and_forget(&Request::SetDocHidden {
        doc_id: doc_id.to_string(),
        hidden,
    });
}

/// Fire-and-forget learned-ranking reset (C2, "Reset Ranking" row
/// verb).
pub(crate) fn send_reset_doc_ranking(doc_id: &str) {
    send_request_fire_and_forget(&Request::ResetDocRanking {
        doc_id: doc_id.to_string(),
    });
}

/// Build the two-request click pair: always a `RecordClick`, and a
/// `RecordQueryClick` iff `query` is non-empty. Returned in dispatch
/// order (frecency first, latch second) so a reader of the trace can
/// distinguish the two side-effects by arrival order. Kept pure so
/// dual-emit semantics are unit-testable without a live socket.
pub(crate) fn build_click_pair(doc_id: &str, query: &str) -> Vec<Request> {
    let mut out = Vec::with_capacity(2);
    out.push(Request::RecordClick {
        doc_id: doc_id.to_string(),
    });
    if !query.is_empty() {
        out.push(Request::RecordQueryClick {
            doc_id: doc_id.to_string(),
            query: query.to_string(),
        });
    }
    out
}

fn send_request_fire_and_forget(req: &Request) {
    let sock = socket_path();
    let Some(buf) = encode_frame(req) else {
        return;
    };
    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&sock) {
        let _ = stream.write_all(&buf);
    }
}

static PEER_VERSION: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(lixun_ipc::PROTOCOL_VERSION_LEGACY);

static SUPPORTS_SELECTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn relative_date_sources() -> std::collections::HashSet<String> {
    let (versions, ids, selection) = match one_shot_request(&Request::Capabilities) {
        Some(Response::Capabilities {
            versions,
            relative_date_sources,
            record_selection,
        }) => (versions, relative_date_sources, record_selection),
        _ => Default::default(),
    };
    PEER_VERSION.store(lixun_ipc::client_version(&versions), Ordering::Relaxed);
    SUPPORTS_SELECTION.store(selection, Ordering::Relaxed);
    ids.into_iter().collect()
}

pub(crate) fn fetch_claimed_prefixes() -> Vec<String> {
    match one_shot_request(&Request::ClaimedPrefixes) {
        Some(Response::ClaimedPrefixes(p)) => p,
        _ => Vec::new(),
    }
}

/// A launcher's layer-shell output remains authoritative while unmapped
/// and before the compositor's first surface-enter event. Without an
/// explicit binding, use the mapped surface's actual monitor.
pub(crate) fn launcher_monitor(window: &gtk::ApplicationWindow) -> Option<gtk::gdk::Monitor> {
    use gtk::prelude::*;
    use gtk4_layer_shell::LayerShell;
    window.monitor().filter(|m| m.is_valid()).or_else(|| {
        let surface = window.surface().filter(|s| s.is_mapped())?;
        gtk::prelude::WidgetExt::display(window)
            .monitor_at_surface(&surface)
            .filter(|m| m.is_valid())
    })
}

pub(crate) fn current_monitor_connector(window: &gtk::ApplicationWindow) -> Option<String> {
    use gtk::prelude::*;
    launcher_monitor(window)?.connector().map(|s| s.to_string())
}

pub(crate) fn open_cited_fragment(
    path: &std::path::Path,
    title: &str,
    mime: Option<String>,
    quote: &str,
    locator: &str,
) {
    let hit = Hit {
        id: DocId(lixun_core::paths::canonical_fs_doc_id(path)),
        category: Category::File,
        title: title.into(),
        subtitle: path.display().to_string(),
        icon_name: None,
        kind_label: None,
        score: 1.0,
        action: lixun_core::Action::OpenFile {
            path: path.to_owned(),
        },
        extract_fail: false,
        sender: None,
        recipients: None,
        body: None,
        secondary_action: None,
        source_instance: String::new(),
        row_menu: lixun_core::RowMenuDef::empty(),
        mime,
        timestamp: None,
        size: None,
    };
    send_request_fire_and_forget(&Request::PreviewLocation {
        hit: Box::new(hit),
        monitor: None,
        fragment: lixun_core::fragment::TextFragment {
            quote: quote.to_owned(),
            locator: Some(locator.to_owned()),
        },
    });
}

pub(crate) fn send_preview_request(hit: &Hit, monitor: Option<String>, query: &str) {
    let fragment = hit.body.as_deref().and_then(|body| {
        lixun_core::fragment::PassageMatcher::new(query)?
            .find(body)
            .map(|(_, f)| f)
    });
    let hit = Box::new(hit.clone());
    let request = match fragment {
        Some(fragment) => Request::PreviewFragment {
            hit,
            monitor,
            fragment: lixun_ipc::Quote {
                quote: fragment.quote,
            },
        },
        None => Request::Preview { hit, monitor },
    };
    send_request_fire_and_forget(&request);
}

pub(crate) fn send_launcher_geometry(monitor: String, x: i32, y: i32, w: i32, h: i32) {
    tracing::debug!(
        "gui: send_launcher_geometry monitor={} x={} y={} w={} h={}",
        monitor,
        x,
        y,
        w,
        h
    );
    send_request_fire_and_forget(&Request::LauncherGeometry {
        monitor,
        x,
        y,
        w,
        h,
    });
}

pub(crate) fn send_preview_hide_request() {
    tracing::info!("gui: send_preview_hide_request");
    send_request_fire_and_forget(&Request::PreviewHide);
}

fn send_search_frame(
    conn: &mut Option<Conn>,
    frame: &[u8],
    session_epoch: &Arc<AtomicU64>,
    event_tx: &async_channel::Sender<IpcMessage>,
    epoch: u64,
) -> bool {
    for _attempt in 0..2 {
        // A dead reader leaves a writable socket behind, so drop the
        // connection here rather than waiting for a write to fail.
        if conn
            .as_ref()
            .is_some_and(|c| !c.reader_alive.load(Ordering::SeqCst))
        {
            tracing::debug!("ipc: reader thread gone, reconnecting");
            *conn = None;
        }
        if conn.is_none() {
            *conn = connect_with_reader(session_epoch, event_tx);
            if conn.is_none() {
                break;
            }
        }
        if let Some(c) = conn.as_mut() {
            *c.pending.lock().unwrap() = Some((epoch, Instant::now()));
            if c.stream.write_all(frame).is_ok() {
                return true;
            }
            c.pending.lock().unwrap().take();
            tracing::debug!("ipc: write failed, reconnecting");
            *conn = None;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_errors_only_finish_the_matching_epoch_once() {
        let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        let (tx, rx) = async_channel::unbounded();
        for epoch in [3, 4, 4] {
            let (version, data) =
                lixun_ipc::encode_response(&Response::search_error(epoch, "failed")).unwrap();
            writer
                .write_all(&((data.len() + 2) as u32).to_be_bytes())
                .unwrap();
            writer.write_all(&version.to_be_bytes()).unwrap();
            writer.write_all(&data).unwrap();
        }
        drop(writer);
        let pending = Arc::new(Mutex::new(Some((4, Instant::now()))));
        read_loop(
            reader,
            Arc::new(AtomicU64::new(4)),
            tx,
            pending.clone(),
            Arc::default(),
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(IpcMessage::TransportFailed { epoch: 4 })
        ));
        assert!(rx.try_recv().is_err());
        assert!(pending.lock().unwrap().is_none());
    }

    #[test]
    fn overdue_search_fails_instead_of_waiting_for_a_missing_final() {
        let (_writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let (tx, rx) = async_channel::unbounded();
        let started = Instant::now() - lixun_ipc::SEARCH_CLIENT_TIMEOUT;
        let pending = Arc::new(Mutex::new(Some((6, started))));
        read_loop(
            reader,
            Arc::new(AtomicU64::new(6)),
            tx,
            pending,
            Arc::default(),
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(IpcMessage::TransportFailed { epoch: 6 })
        ));
    }

    #[test]
    fn click_emits_both_requests_with_query() {
        let pair = build_click_pair("fs:/tmp/foo.txt", "fo");
        assert_eq!(pair.len(), 2, "both requests expected when query set");
        match &pair[0] {
            Request::RecordClick { doc_id } => assert_eq!(doc_id, "fs:/tmp/foo.txt"),
            other => panic!("expected RecordClick first, got {:?}", other),
        }
        match &pair[1] {
            Request::RecordQueryClick { doc_id, query } => {
                assert_eq!(doc_id, "fs:/tmp/foo.txt");
                assert_eq!(query, "fo");
            }
            other => panic!("expected RecordQueryClick second, got {:?}", other),
        }
    }

    #[test]
    fn click_emits_only_record_click_for_empty_query() {
        let pair = build_click_pair("fs:/tmp/foo.txt", "");
        assert_eq!(
            pair.len(),
            1,
            "empty query must not populate the latch — RecordQueryClick suppressed"
        );
        assert!(matches!(&pair[0], Request::RecordClick { .. }));
    }

    #[test]
    fn v4_search_chunk_roundtrip() {
        let resp = Response::SearchChunk {
            epoch: 42,
            phase: Phase::Initial,
            hits: Vec::new(),
            calculation: None,
            top_hit: Some(lixun_core::DocId("app:editor-a".into())),
            explanations: vec![],
            claimed: false,
        };
        let bytes = serde_json::to_vec(&resp).unwrap();
        let roundtrip: Response = serde_json::from_slice(&bytes).unwrap();
        match roundtrip {
            Response::SearchChunk {
                epoch,
                phase,
                top_hit,
                ..
            } => {
                assert_eq!(epoch, 42);
                assert_eq!(phase, Phase::Initial);
                assert_eq!(top_hit.as_ref().map(|d| d.0.as_str()), Some("app:editor-a"));
            }
            other => panic!("expected SearchChunk, got {:?}", other),
        }
    }
}
