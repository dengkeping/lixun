//! Main window construction: layer-shell setup, entry + list, keyboard
//! bindings, animations, Toggle ping to the daemon.
//!
//! Service mode (G1.6): the window is built once per process and toggled
//! via `LauncherController::{show, hide, toggle, quit}` driven by
//! `gui_server`. `animate_hide` no longer calls `app.quit()`; only the
//! daemon's explicit `GuiCommand::Quit` triggers process exit, via
//! `LauncherController::quit`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use gtk::gio;
use gtk::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, LayerShell};
use lixun_core::Category;

use crate::factory::{
    add_css_class, clear_cached_hits, create_list_factory, update_results, with_cached_hits,
};
use crate::ipc::{IpcClient, fetch_claimed_prefixes, start_ipc_thread};
use crate::private_session;
use crate::status::StatusBar;
use lixun_core::{DocId, Hit};

/// Decision record for one response cycle: the list of hits to
/// render in order, and optionally the index of the top-hit row
/// that should receive hero styling. Kept pure and widget-free so
/// the reorder logic can be unit-tested headlessly (see
/// window::tests).
///
/// Invariant: when `top_hit_index` is `Some(i)`, `i == 0`. The
/// reorder in `compute_render_plan` floats the top hit to the
/// front; callers rely on this to key hero styling by "row 0 iff
/// top_hit_index.is_some()" without scanning.
#[derive(Debug)]
pub struct RenderPlan {
    pub hits: Vec<Hit>,
    pub top_hit_index: Option<usize>,
}

/// Compose render order from daemon's `hits` and optional
/// `top_hit` nomination. Matches Spotlight + every surveyed
/// open-source launcher: the top hit is NOT a separate structural
/// widget; it IS the first row of the unified list, styled
/// prominently.
///
/// - `top_hit = Some(id)` and a hit with that id exists at
///   position N in `hits` → move that hit to index 0, shift
///   0..N down by one (stable for the rest); return
///   `top_hit_index = Some(0)`.
/// - `top_hit = None`, `top_hit = Some` but not present in hits,
///   or `hits` is empty → leave order untouched; return
///   `top_hit_index = None`.
pub fn compute_render_plan(hits: &[Hit], top_hit: Option<&DocId>) -> RenderPlan {
    let Some(want) = top_hit else {
        return RenderPlan {
            hits: hits.to_vec(),
            top_hit_index: None,
        };
    };
    let Some(pos) = hits.iter().position(|h| h.id == *want) else {
        return RenderPlan {
            hits: hits.to_vec(),
            top_hit_index: None,
        };
    };
    let mut reordered = Vec::with_capacity(hits.len());
    reordered.push(hits[pos].clone());
    for (i, h) in hits.iter().enumerate() {
        if i != pos {
            reordered.push(h.clone());
        }
    }
    RenderPlan {
        hits: reordered,
        top_hit_index: Some(0),
    }
}

/// A result may be acted on only after the current request has produced rows.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ResultPhase {
    #[default]
    Current,
    Waiting(u64),
    OpenOnFinal(u64),
    Unavailable,
}

#[derive(Default)]
pub(crate) struct ResultActivation(std::cell::Cell<ResultPhase>);

impl ResultActivation {
    pub(crate) fn current(&self) -> bool {
        self.0.get() == ResultPhase::Current
    }

    fn begin(&self, epoch: u64) {
        self.0.set(ResultPhase::Waiting(epoch));
    }

    fn defer_primary(&self) {
        if let ResultPhase::Waiting(epoch) = self.0.get() {
            self.0.set(ResultPhase::OpenOnFinal(epoch));
        }
    }

    fn cancel_deferred(&self) {
        if let ResultPhase::OpenOnFinal(epoch) = self.0.get() {
            self.begin(epoch);
        }
    }

    /// Keep the request alive across visibility changes, including between
    /// Initial and Final. A dismissed window must never launch a late reply.
    fn on_hide(&self, session_epoch: &AtomicU64, empty: bool) {
        self.cancel_deferred();
        if empty {
            // Discard pending recents/history callbacks on an idle launcher.
            session_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn present_initial(&self, epoch: u64) {
        if self.0.get() == ResultPhase::Waiting(epoch) {
            self.mark_current();
        }
    }

    fn finish(&self, epoch: u64) -> bool {
        let phase = self.0.get();
        if phase == ResultPhase::Waiting(epoch) || phase == ResultPhase::OpenOnFinal(epoch) {
            self.mark_current();
        }
        phase == ResultPhase::OpenOnFinal(epoch)
    }

    fn mark_current(&self) {
        self.0.set(ResultPhase::Current);
    }

    fn needs_retry(&self) -> bool {
        self.0.get() == ResultPhase::Unavailable
    }

    fn invalidate(&self) {
        self.0.set(ResultPhase::Unavailable);
    }
}

fn can_open_on_final(hit: &Hit) -> bool {
    use lixun_core::Action;
    !crate::factory::is_synthetic_doc_id(&hit.id.0)
        && matches!(
            &hit.action,
            Action::OpenFile { .. }
                | Action::OpenEmbedded { .. }
                | Action::ShowInFileManager { .. }
                | Action::Launch { .. }
        )
}

pub(crate) type CategoryFilter = std::rc::Rc<std::cell::Cell<Option<Category>>>;

pub(crate) const DEFAULT_TOP_MARGIN: i32 = 140;

/// Entry logo variants, embedded so installed binaries don't depend
/// on the source checkout's `packaging/` directory (the previous
/// `CARGO_MANIFEST_DIR` path only exists on the build machine). The
/// light logo serves the (default) dark skin; the dark logo serves
/// the light skin.
const LOGO_LIGHT_SVG: &[u8] = include_bytes!("../../../packaging/icons/lixun-logo-light.svg");
const LOGO_DARK_SVG: &[u8] = include_bytes!("../../../packaging/icons/lixun-logo-dark.svg");

/// Transition latch duration. `connect_leave` fires spuriously during the
/// show transition on some compositors (Hyprland, sway); ignoring leave
/// events for this window after each show prevents a show-leave-hide
/// flicker cycle. 150 ms covers the 120 ms fade-slide-in animation plus
/// a small compositor focus-settle margin.
const JUST_SHOWED_GUARD_MS: u64 = 150;

/// Lives for the whole GUI process lifetime. Owns every widget the
/// service-mode command handlers (`show`, `hide`, `toggle`, `quit`,
/// `clear_session`) need to mutate, plus the `session_epoch` that the
/// IPC thread checks before committing search replies. All methods
/// assume they are called on the GTK main thread; the `gui_server`
/// module funnels commands here via `glib::spawn_future_local`.
pub(crate) struct LauncherController {
    window: gtk::ApplicationWindow,
    entry: gtk::Entry,
    chips: std::rc::Rc<CategoryChips>,
    selection: gtk::SingleSelection,
    list_view: gtk::ListView,
    scrolled: gtk::ScrolledWindow,
    status: std::rc::Rc<StatusBar>,
    model: gtk::StringList,
    current_category: CategoryFilter,
    pending_debounce: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    last_query: std::rc::Rc<std::cell::RefCell<String>>,
    session_epoch: Arc<AtomicU64>,
    just_showed_until: std::rc::Rc<std::cell::Cell<Instant>>,
    filter: gtk::CustomFilter,
    ipc: IpcClient,
    max_results: u32,
    last_requested_limit: std::rc::Rc<std::cell::Cell<u32>>,
    visits: std::rc::Rc<crate::saved_searches::Visits>,
    pub(crate) work_sessions: glib::WeakRef<gtk::Popover>,
    /// True when the user has explicitly moved the cursor off the
    /// top row (↑ / ↓ / click). The
    /// response poller only preserves selection by DocId when this
    /// is true; a fresh keystroke, which clears the flag, makes the
    /// poller always snap to row 0 so ranking order wins (Spotlight
    /// semantic). Without this, the preserve-by-DocId path — useful
    /// during silent refresh — would also chase the previous row's
    /// DocId across every keystroke, warping the cursor to wherever
    /// the new ranking happens to place it (reported as "ends up in
    /// middle of list after second query").
    user_selected_override: std::rc::Rc<std::cell::Cell<bool>>,
    activation: std::rc::Rc<ResultActivation>,
    /// True between Space-to-preview and Escape/launch. While true,
    /// arrow-key selection changes fan out to the preview daemon
    /// (debounced) so the user sees the highlighted row rendered
    /// live, Spotlight-style. Also gates `focus_ctrl.connect_leave`:
    /// clicking into the preview window yields launcher focus, and
    /// without this gate the leave handler would auto-hide the
    /// launcher and kill the preview session. Reset by Escape
    /// (keymap), hide() (soft), clear_and_hide() (launch), and
    /// quit(). Oracle invariant: preview-mode-active belongs to the
    /// launcher, not the daemon — the daemon is source of truth for
    /// the preview process lifecycle, the launcher is source of
    /// truth for "should we still be live-previewing at all".
    preview_mode_active: std::rc::Rc<std::cell::Cell<bool>>,
    /// `[gui] show_recents`: render the daemon's frecency hits when
    /// the launcher opens on an empty query (O4).
    show_recents_enabled: bool,
    /// Pending debounce for selection-driven preview updates. 50ms
    /// per Oracle compromise: short enough that the user sees the
    /// preview track their arrows, long enough that holding an
    /// arrow key does not fire one preview per row traversed
    /// (which would thrash the preview plugin's build/update path
    /// and defeat the Ready-state reuse in `preview_spawn.rs`). The
    /// preview-side epoch-drop from lixun-ipc::preview::PROTOCOL_VERSION
    /// protects against races we don't debounce out — this is a
    /// belt-and-suspenders design (Oracle #10).
    preview_debounce: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    /// An overlapping preview temporarily unmapped this window. The next
    /// show must reuse its monitor and placement, even if the pointer moved.
    hidden_for_preview: std::cell::Cell<bool>,
    /// Deferred unmap for an animated dismissal. A subsequent show cancels it.
    pending_hide: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    /// Original anchors and margins while the launcher shares an output
    /// with a right-anchored overlay preview.
    preview_slide_saved: std::cell::RefCell<Option<crate::preview_layout::SavedSlidePosition>>,
    /// `[gui] preview_width_percent` from the shared daemon config,
    /// used with `preview_max_width_px` to predict the width the
    /// preview surface will claim (the preview process derives its
    /// width from the same config fields — see `apply_monitor_and_cap`
    /// in `lixun-preview-bin`).
    preview_width_percent: u8,
    /// `[gui] preview_max_width_px` companion cap for the prediction.
    preview_max_width_px: i32,
    /// Only a right-anchored overlay preview enables side-by-side placement.
    slide_mode: crate::preview_layout::SlideMode,
    /// K9: true while the Up-arrow history list is showing. Makes
    /// history modal: Escape clears the list instead of hiding the
    /// launcher, and Up stops re-firing the IPC fetch. Cleared on
    /// any entry text change and by `scrub_ui`.
    history_mode: std::rc::Rc<std::cell::Cell<bool>>,
}

impl LauncherController {
    pub(crate) fn rows_current(&self) -> bool {
        self.activation.current()
    }

    pub(crate) fn selected_result(&self) -> Option<Hit> {
        if !self.rows_current() {
            return None;
        }
        self.selection
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .filter(|id| !crate::factory::is_synthetic_doc_id(id.string().as_str()))
            .and_then(|id| crate::factory::cached_hit_by_id(id.string().as_str()))
    }

    pub(crate) fn defer_primary(&self) {
        self.activation.defer_primary();
    }

    pub(crate) fn cancel_deferred(&self) {
        self.activation.cancel_deferred();
    }

    fn begin_search(&self, epoch: u64) {
        self.activation.begin(epoch);
        self.scrolled.set_sensitive(false);
        self.status.widget().set_sensitive(false);
        self.cancel_preview_debounce();
    }

    fn enable_results(&self) {
        self.scrolled.set_sensitive(true);
        self.status.widget().set_sensitive(true);
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.window.is_visible() && self.pending_hide.borrow().is_none()
    }

    /// Make the window visible. Returns the resulting visibility
    /// (`true` on success). Recomputes the monitor so re-shows track
    /// the pointer across multi-monitor setups.
    ///
    /// Keep the live model, selection and saved-search controls across
    /// dismissals. A failed transport is retried on the next show.
    pub(crate) fn show(&self) -> bool {
        if self.is_visible() {
            return true;
        }
        self.cancel_pending_hide();
        let restore_placement = self.hidden_for_preview.replace(false);
        if !restore_placement || crate::ipc::launcher_monitor(&self.window).is_none() {
            self.recompute_monitor();
        }

        if self.activation.needs_retry() && !self.entry.text().is_empty() {
            self.repeat_search(self.last_requested_limit.get());
        }

        // Empty launcher: no session to restore — offer the user's
        // recent hits instead of a dead pane (O4). Spotlight shows
        // Recents; the window may open tall when they exist.
        if self.entry.text().is_empty() && self.model.n_items() == 0 {
            self.maybe_show_recents();
        }

        self.window.remove_css_class("lixun-hiding");
        // Reduced motion: skip the CSS motion class (and its removal
        // timer below) entirely when the desktop disables animations.
        let animate = animations_enabled();
        if animate {
            self.window.add_css_class("lixun-showing");
        }
        self.window.set_visible(true);
        {
            let w = self.window.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
                report_launcher_geometry(&w);
            });
        }
        self.arm_layer_shell_focus();
        tracing::info!(
            "gui: show() called arm_layer_shell_focus; entry has_focus={}",
            self.entry.has_focus()
        );
        // Select the (possibly restored) query wholesale: typing on
        // reopen replaces it instead of appending ("firefoxchrome").
        self.entry.select_region(0, -1);
        // Armed on BOTH paths: the guard papers over compositor
        // focus-settle races on show (see JUST_SHOWED_GUARD_MS), not
        // just the animation window.
        self.just_showed_until
            .set(Instant::now() + Duration::from_millis(JUST_SHOWED_GUARD_MS));

        if animate {
            let window_weak = self.window.downgrade();
            glib::timeout_add_local_once(Duration::from_millis(120), move || {
                if let Some(w) = window_weak.upgrade() {
                    w.remove_css_class("lixun-showing");
                }
            });
        }
        true
    }

    /// Ordinary dismissal keeps the current query and selection. A private
    /// session survives only a temporary soft_hide for a preview.
    pub(crate) fn hide(&self) -> bool {
        if private_session::active(&self.entry) {
            return self.clear_and_hide();
        }
        // Reset the flag WITHOUT dismissing the preview: sending
        // PreviewHide on this path would tear down a preview that is
        // still wanted (user-driven dismissals go through
        // `toggle`/`clear_and_hide`, which call
        // `dismiss_active_preview` first). Routed through the
        // `set_preview_mode_active` funnel so the preview-mode slide
        // is restored (and the preview debounce cancelled) exactly
        // like every other exit path.
        self.hidden_for_preview.set(false);
        self.set_preview_mode_active(false);
        self.activation
            .on_hide(&self.session_epoch, self.entry.text().is_empty());
        self.animate_hide();
        false
    }

    /// Hard-hide: clear the session completely, then hide. Used by
    /// every launch-completing action (Enter, primary/secondary,
    /// double-click) where the user has finished
    /// the task and expects a fresh launcher next time.
    pub(crate) fn clear_and_hide(&self) -> bool {
        self.hidden_for_preview.set(false);
        self.cancel_preview_debounce();
        // A completed launch dismisses a live preview too — leaving
        // its toplevel behind after the launcher vanished orphans it.
        self.dismiss_active_preview();
        self.clear_session();
        self.animate_hide();
        false
    }

    /// Send the preview-hide request iff a preview session is live,
    /// and drop the local flag. Same request the keymap Escape path
    /// sends; the epoch machinery on the preview side makes a
    /// duplicate harmless.
    fn dismiss_active_preview(&self) {
        if self.preview_mode_active.get() {
            crate::ipc::send_preview_hide_request();
            // Funnel through the setter so the preview-mode slide is
            // restored alongside the flag reset.
            self.set_preview_mode_active(false);
        }
    }

    fn cancel_pending_hide(&self) {
        if let Some(timer) = self.pending_hide.borrow_mut().take() {
            timer.remove();
            self.window.remove_css_class("lixun-hiding");
        }
    }

    fn animate_hide(&self) {
        if !self.is_visible() {
            return;
        }
        self.window.remove_css_class("lixun-showing");
        if !animations_enabled() {
            // Reduced motion: no .lixun-hiding keyframe, no 120 ms
            // defer — unmap immediately.
            self.window.set_visible(false);
            return;
        }
        self.window.add_css_class("lixun-hiding");

        let window_weak = self.window.downgrade();
        let pending = std::rc::Rc::clone(&self.pending_hide);
        *self.pending_hide.borrow_mut() = Some(glib::timeout_add_local_once(
            Duration::from_millis(120),
            move || {
                pending.borrow_mut().take();
                if let Some(w) = window_weak.upgrade() {
                    w.set_visible(false);
                    w.remove_css_class("lixun-hiding");
                }
            },
        ));
    }

    /// Idle "Recent" section (O4): when the launcher shows with an
    /// empty query (fresh open, or the user cleared it), ask the
    /// daemon for its frecency-ranked hits and render them through
    /// the normal results path. Epoch-guarded: any keystroke bumps
    /// the session epoch and the reply is dropped. The rows carry a
    /// "Recent" kind label; ranking (top_hit) is not applied — the
    /// frecency order IS the ranking.
    pub(crate) fn maybe_show_recents(&self) {
        const RECENTS_LIMIT: u32 = 8;
        if !self.show_recents_enabled
            || !self.entry.text().is_empty()
            || private_session::active(&self.entry)
        {
            return;
        }
        let epoch = self.session_epoch.load(Ordering::SeqCst);
        let session_epoch = Arc::clone(&self.session_epoch);
        let entry = self.entry.clone();
        let model = self.model.clone();
        let selection = self.selection.clone();
        let filter = self.filter.clone();
        let scrolled = self.scrolled.clone();
        let status = std::rc::Rc::clone(&self.status);
        let history = self.history_mode.clone();
        crate::ipc::fetch_recents_async(RECENTS_LIMIT, move |mut hits| {
            if session_epoch.load(Ordering::SeqCst) != epoch
                || !entry.text().is_empty()
                || history.get()
            {
                return;
            }
            if hits.is_empty() {
                return;
            }
            for h in &mut hits {
                h.kind_label = Some("Recent".into());
            }
            update_results(&model, &selection, &hits, None);
            filter.changed(gtk::FilterChange::Different);
            if selection.n_items() > 0 {
                selection.set_selected(0);
            }
            scrolled.set_visible(true);
            scrolled.set_vexpand(false);
            status.show_result_hints();
        });
    }

    /// Soft-hide WITHOUT leaving preview mode (`GuiCommand::SoftHide`,
    /// P1): unmap the launcher while a preview window genuinely needs
    /// its screen area, but keep `preview_mode_active` — and with it
    /// the selection→preview pipeline — alive so `PreviewNav` relays
    /// keep scrubbing results. The regular `hide()` remains the
    /// dismissal path and continues to reset preview mode.
    pub(crate) fn soft_hide(&self) -> bool {
        if self.window.is_visible() {
            self.hidden_for_preview.set(true);
            self.cancel_pending_hide();
            self.activation
                .on_hide(&self.session_epoch, self.entry.text().is_empty());
            self.window.remove_css_class("lixun-showing");
            self.window.set_visible(false);
        }
        false
    }

    /// Apply a relayed preview navigation key (`GuiCommand::PreviewNav`,
    /// P1 keyboard continuity): move the result selection by `delta`
    /// rows through the same selection model as local arrow keys, so
    /// the debounced selection→preview fan-out re-fires. Clamped to
    /// the filtered list bounds; no-op without results.
    pub(crate) fn preview_nav(&self, delta: i32) {
        let n = self.selection.n_items();
        if n == 0 {
            return;
        }
        let current = self.selection.selected();
        let base = if current == gtk::INVALID_LIST_POSITION {
            0
        } else {
            current as i64 + i64::from(delta)
        };
        let target = base.clamp(0, i64::from(n) - 1) as u32;
        if target != current {
            self.selection.set_selected(target);
            self.user_selected_override.set(true);
            self.list_view
                .scroll_to(target, gtk::ListScrollFlags::NONE, None);
        }
    }

    /// Flip visibility. Single source of truth for service-mode toggle:
    /// daemon just sends `GuiCommand::Toggle`, the GUI inspects
    /// `window.is_visible()` and picks show or hide.
    pub(crate) fn toggle(&self) -> bool {
        if self.is_visible() || self.hidden_for_preview.get() {
            // Super+Space with a preview open dismisses both:
            // hiding only the launcher would orphan the preview
            // toplevel with no keyboard path back to it.
            self.dismiss_active_preview();
            self.hide()
        } else {
            self.show()
        }
    }

    /// Exit the GTK application. Called only from the daemon's
    /// `GuiCommand::Quit` path (graceful shutdown).
    pub(crate) fn quit(&self) {
        self.window.close();
        if let Some(app) = self.window.application() {
            app.quit();
        }
    }

    /// A successful launch from preview also ends the hidden GUI session.
    pub(crate) fn drop_cached_session(&self) {
        self.clear_session();
    }

    /// Mark the selection as user-chosen so the response poller's
    /// preserve-by-DocId path activates on the next reply. Called
    /// by keymap navigation (↑/↓/Ctrl variants) and factory
    /// click/tap handlers. Cleared automatically on fresh keystroke
    /// in the entry handler.
    pub(crate) fn mark_user_selected(&self) {
        self.user_selected_override.set(true);
    }

    /// Keep preview navigation, geometry reports and the reversible overlay
    /// placement in sync for keyboard and row-menu requests.
    pub(crate) fn set_preview_mode_active(&self, active: bool) {
        self.preview_mode_active.set(active);
        if active {
            self.slide_for_preview();
            report_launcher_geometry(&self.window);
        } else {
            self.cancel_preview_debounce();
            self.restore_preview_slide();
        }
    }

    /// Center the launcher beside a right-anchored overlay if it fits.
    /// A normal preview leaves both the launcher's anchors and margins alone.
    fn slide_for_preview(&self) {
        use gtk4_layer_shell::{Edge, LayerShell};
        if self.preview_slide_saved.borrow().is_some() {
            return;
        }
        let Some(monitor) = crate::ipc::launcher_monitor(&self.window) else {
            return;
        };
        let mon_w = monitor.geometry().width();
        let (launcher_w, _) = window_size(&self.window);
        let preview_w = crate::preview_layout::predicted_preview_width(
            mon_w,
            self.preview_width_percent,
            self.preview_max_width_px,
        );
        let Some(target_left) =
            crate::preview_layout::slide_left_margin(self.slide_mode, mon_w, launcher_w, preview_w)
        else {
            tracing::info!(
                "gui: preview slide skipped (mode={:?} mon_w={} launcher_w={} preview_w={})",
                self.slide_mode,
                mon_w,
                launcher_w,
                preview_w
            );
            return;
        };
        *self.preview_slide_saved.borrow_mut() = Some(crate::preview_layout::SavedSlidePosition {
            left_anchored: self.window.is_anchor(Edge::Left),
            left: self.window.margin(Edge::Left),
            top: self.window.margin(Edge::Top),
        });
        self.window.set_anchor(Edge::Left, true);
        self.window.set_margin(Edge::Left, target_left);
        tracing::info!(
            "gui: preview slide → left={} (mode={:?} mon_w={} launcher_w={} preview_w={})",
            target_left,
            self.slide_mode,
            mon_w,
            launcher_w,
            preview_w
        );
    }

    /// Undo `slide_for_preview`: restore the exact anchors/margins
    /// saved at slide time. No-op when the launcher never slid (the
    /// column was too narrow, or preview mode never activated).
    /// Deliberately does not touch the persistent position store.
    fn restore_preview_slide(&self) {
        use gtk4_layer_shell::{Edge, LayerShell};
        let Some(saved) = self.preview_slide_saved.borrow_mut().take() else {
            return;
        };
        self.window.set_anchor(Edge::Left, saved.left_anchored);
        self.window.set_margin(Edge::Left, saved.left);
        self.window.set_margin(Edge::Top, saved.top);
        tracing::info!(
            "gui: preview slide restored (left_anchored={} left={} top={})",
            saved.left_anchored,
            saved.left,
            saved.top
        );
        report_launcher_geometry(&self.window);
    }

    pub(crate) fn open_preview(&self, hit: &Hit) {
        self.cancel_pending_hide();
        self.window.set_keyboard_mode(KeyboardMode::OnDemand);
        self.set_preview_mode_active(true);
        let monitor = crate::ipc::current_monitor_connector(&self.window);
        crate::ipc::send_preview_request(hit, monitor, &self.entry.text());
    }

    pub(crate) fn preview_mode_active(&self) -> bool {
        self.preview_mode_active.get()
    }

    pub(crate) fn current_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn history_mode(&self) -> bool {
        self.history_mode.get()
    }

    pub(crate) fn enter_history_mode(&self) {
        self.history_mode.set(true);
    }

    /// K9: leave the Up-arrow history list without hiding the
    /// launcher — clear the synthetic rows and return to the idle
    /// empty state (which re-offers Recents when enabled).
    pub(crate) fn exit_history_mode(&self) {
        self.history_mode.set(false);
        self.selection.set_autoselect(false);
        self.model.splice(0, self.model.n_items(), &[]);
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        self.selection.set_autoselect(true);
        clear_cached_hits();
        self.scrolled.set_visible(false);
        self.scrolled.set_vexpand(false);
        self.chips.container.set_visible(false);
        self.status.hide();
        self.entry.grab_focus();
        self.maybe_show_recents();
    }

    /// Re-arm layer-shell keyboard interactivity. Toggles the
    /// keyboard mode `None → OnDemand` to force the compositor
    /// (e.g. KWin) to re-evaluate `keyboard_interactivity` for the
    /// layer surface, then routes focus to the entry.
    ///
    /// Why this exists. `zwlr_layer_surface_v1` keyboard focus is
    /// compositor-controlled via `keyboard_interactivity`. Once
    /// the surface has been mapped and unmapped at least once,
    /// KWin does not regrant `OnDemand` keyboard focus on a
    /// subsequent `set_visible(true)` — the surface still "exists"
    /// with the prior mode, but the compositor sees no reason to
    /// grant the seat keyboard back. Toggling the mode through
    /// `None` triggers a re-evaluation that recovers focus.
    ///
    /// `xdg-toplevel`'s `set_startup_id` + `present` is NOT
    /// applicable here — that is xdg-shell activation, semantically
    /// distinct from layer-shell keyboard interactivity, and KWin
    /// does not honour xdg-shell startup IDs on layer surfaces.
    fn arm_layer_shell_focus(&self) {
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.window.set_keyboard_mode(KeyboardMode::OnDemand);
        self.entry.grab_focus();
    }

    /// Restore the original placement and return keyboard input to the
    /// search entry when the preview releases the seat. The activation
    /// token belongs to xdg-shell; our launcher uses layer-shell focus.
    pub(crate) fn exit_preview_mode(&self, activation_token: Option<String>) {
        tracing::info!(
            "gui: exit_preview_mode token_present={} window_visible={} entry_focus={} preview_active={}",
            activation_token.is_some(),
            self.window.is_visible(),
            self.entry.has_focus(),
            self.preview_mode_active.get()
        );
        self.set_preview_mode_active(false);
        if !self.is_visible() {
            return;
        }
        // An on-demand surface that stayed mapped does not automatically
        // regain the seat when the preview closes. Request focus for one
        // committed frame, then return to normal click-away behaviour.
        self.just_showed_until
            .set(Instant::now() + Duration::from_millis(JUST_SHOWED_GUARD_MS));
        self.window.set_keyboard_mode(KeyboardMode::Exclusive);
        self.entry.grab_focus();
        let first_frame = std::cell::Cell::new(true);
        self.window.add_tick_callback(move |window, _| {
            if first_frame.replace(false) {
                return glib::ControlFlow::Continue;
            }
            window.set_keyboard_mode(KeyboardMode::OnDemand);
            glib::ControlFlow::Break
        });
    }

    fn cancel_preview_debounce(&self) {
        if let Some(id) = self.preview_debounce.borrow_mut().take() {
            id.remove();
        }
    }

    /// Reset every piece of session state so the next show is clean.
    /// Called by launch-completing actions via `clear_and_hide`.
    /// Bumps `session_epoch` first so any in-flight search replies
    /// land in a new epoch and get discarded by the IPC poller;
    /// the remainder of the work is delegated to `scrub_ui`.
    pub(crate) fn clear_session(&self) {
        self.session_epoch.fetch_add(1, Ordering::SeqCst);
        self.scrub_ui();
        if private_session::active(&self.entry) {
            private_session::set_active(&self.entry, false);
        }
    }

    pub(crate) fn history_forgotten(&self) {
        // Suggestions can show past selections even during an active search.
        // Closing the panel also discards any outstanding reply.
        if let Some(pop) = self.work_sessions.upgrade() {
            pop.popdown();
        }
        // Only an empty entry can show history or Recents. Invalidate their
        // outstanding replies without disturbing an active search or privacy.
        if self.entry.enables_undo() {
            self.entry.set_enable_undo(false);
            self.entry.set_enable_undo(true);
        }
        if self.entry.text().is_empty() {
            self.dismiss_active_preview();
            self.session_epoch.fetch_add(1, Ordering::SeqCst);
            self.scrub_ui();
            if self.is_visible() {
                self.maybe_show_recents();
            }
        }
        if self.is_visible() {
            self.status.show_toast("History removed");
        }
    }

    fn toggle_private_session(&self) {
        if !self.is_visible() {
            return;
        }
        self.dismiss_active_preview();
        if private_session::active(&self.entry) {
            self.clear_session();
            self.maybe_show_recents();
        } else {
            self.session_epoch.fetch_add(1, Ordering::SeqCst);
            private_session::set_active(&self.entry, true);
            self.scrub_ui();
        }
        self.entry.grab_focus();
    }

    /// Return every piece of transient UI to the "blank launcher"
    /// state: clear the user-selected
    /// override, cancel any debounced search, empty the entry,
    /// collapse chips+status and wipe the model in one notification.
    fn scrub_ui(&self) {
        self.activation.mark_current();
        self.enable_results();
        self.user_selected_override.set(false);
        self.history_mode.set(false);
        self.visits.clear();

        if let Some(id) = self.pending_debounce.borrow_mut().take() {
            id.remove();
        }

        self.entry.set_text("");
        self.chips.activate_index(0);
        self.current_category.set(None);
        self.filter.changed(gtk::FilterChange::Different);

        self.selection.set_autoselect(false);
        self.model.splice(0, self.model.n_items(), &[]);
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        self.selection.set_autoselect(true);
        clear_cached_hits();

        self.scrolled.set_visible(false);
        self.scrolled.set_vexpand(false);
        self.chips.container.set_visible(false);
        self.status.hide();
        if private_session::active(&self.entry) {
            // Release the web-search button's captured query as well.
            self.status.clear();
        }

        self.last_query.borrow_mut().clear();
    }

    // Re-issue the query so the daemon applies the category before the limit.
    fn category_changed(&self) {
        let query = self.entry.text().to_string();
        if !query.is_empty() {
            let epoch = self.session_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.begin_search(epoch);
            if let Some(id) = self.pending_debounce.borrow_mut().take() {
                id.remove();
            }
            *self.last_query.borrow_mut() = query.clone();
            self.last_requested_limit.set(self.max_results);
            let _ = self.ipc.request_tx.send((
                query,
                self.max_results,
                epoch,
                self.current_category.get(),
            ));
        } else if self.selection.n_items() == 0 && self.model.n_items() > 0 {
            // In history/recents the local filter may have hidden every row.
            if let Some(cat) = self.current_category.get() {
                self.status.show_empty_filtered(category_chip_label(cat));
            }
        } else {
            self.status.hide();
        }
    }

    fn repeat_search(&self, limit: u32) {
        let query = self.entry.text().to_string();
        let previous = self.session_epoch.fetch_add(1, Ordering::SeqCst);
        let epoch = previous + 1;
        self.visits.resume(previous, epoch);
        self.last_requested_limit.set(limit);
        self.begin_search(epoch);
        self.status.show_loading();
        let _ = self
            .ipc
            .request_tx
            .send((query, limit, epoch, self.current_category.get()));
    }

    fn recompute_monitor(&self) {
        let monitor = pick_current_monitor();
        // Assign the surface to its output first: in layer-shell the
        // top/left margins are interpreted relative to the monitor the
        // surface is bound to, so the binding must happen before we
        // apply any margin so the offsets land on the right output.
        self.window.set_monitor(monitor.as_ref());
        if let Some(monitor) = monitor {
            apply_validated_placement(&self.window, &monitor);
        }
    }
}

/// Honour the desktop's reduced-motion preference: when
/// `gtk-enable-animations` is off, `show`/`animate_hide` skip the CSS
/// motion classes and their fixed 120 ms timers. The
/// JUST_SHOWED_GUARD latch is independent of this — it papers over
/// compositor focus races, not animation timing — and stays armed
/// either way.
fn animations_enabled() -> bool {
    gtk::Settings::default()
        .map(|s| s.is_gtk_enable_animations())
        .unwrap_or(true)
}

/// Pick the monitor the launcher should appear on.
///
/// Prefers the output under the pointer (the user's active screen),
/// then falls back to the first connected monitor. Returns `None`
/// only when no display/monitor is available at all.
fn pick_current_monitor() -> Option<gtk::gdk::Monitor> {
    let display = gtk::gdk::Display::default()?;
    if let Some(seat) = display.default_seat()
        && let Some(pointer) = seat.pointer()
    {
        let (surface, _, _) = pointer.surface_at_position();
        if let Some(surface) = surface
            && let Some(monitor) = display.monitor_at_surface(&surface)
        {
            return Some(monitor);
        }
    }
    display
        .monitors()
        .item(0)
        .and_downcast::<gtk::gdk::Monitor>()
}

/// Where the launcher surface should sit on a given monitor.
enum Placement {
    /// Pin the surface at an exact (top, left) offset (Left anchored).
    Pinned { top: i32, left: i32 },
    /// Drop the Left anchor and let the compositor centre the surface
    /// horizontally; pin only the vertical offset.
    Centered { top: i32 },
}

/// Decide where to place the launcher on `mon_geom` given a window size
/// and an optional saved position.
///
/// A saved position is honoured only when it actually fits the current
/// monitor. A wildly out-of-range offset (e.g. an x saved on a wider
/// external monitor that is no longer connected) is a stale layout
/// leak, not a user preference, so we centre instead of clamping it to
/// the edge. A minor overflow (the window spilling a little past the
/// bottom/right edge) is clamped back into range.
fn decide_placement(
    mon_w: i32,
    mon_h: i32,
    win_w: i32,
    win_h: i32,
    saved: Option<crate::launcher_position::SavedPosition>,
) -> Placement {
    let Some(saved) = saved else {
        return Placement::Centered {
            top: DEFAULT_TOP_MARGIN,
        };
    };

    // Reject positions whose origin is off the monitor entirely, or
    // negative — these come from a different display layout.
    let origin_off_screen = saved.left < 0
        || saved.top < 0
        || (mon_w > 0 && saved.left >= mon_w)
        || (mon_h > 0 && saved.top >= mon_h);
    if origin_off_screen {
        return Placement::Centered {
            top: DEFAULT_TOP_MARGIN,
        };
    }

    // Origin is on-screen; clamp minor overflow so the whole window
    // stays visible.
    let mut left = saved.left;
    let mut top = saved.top;
    if mon_w > 0 && win_w > 0 {
        left = left.min((mon_w - win_w).max(0));
    }
    if mon_h > 0 && win_h > 0 {
        top = top.min((mon_h - win_h).max(0));
    }
    Placement::Pinned { top, left }
}

/// Read the current window size, falling back to the configured
/// default width/height before the surface has been measured.
fn window_size(window: &gtk::ApplicationWindow) -> (i32, i32) {
    if let Some(surface) = window.surface().filter(|s| s.is_mapped())
        && surface.width() > 1
        && surface.height() > 1
    {
        return (surface.width(), surface.height());
    }
    let mut w = window.width();
    let mut h = window.height();
    if w <= 0 {
        w = window.default_width();
    }
    if h <= 0 {
        h = window.default_height();
    }
    (w, h)
}

/// Validate and apply the saved (or default) placement for `monitor`,
/// rewriting the anchor and margins on `window`.
///
/// This is the single source of truth for launcher positioning. It runs
/// every time the launcher is shown (via `recompute_monitor`) and at
/// startup, so a position saved on a now-disconnected monitor can never
/// pin the surface off the currently connected screen.
fn apply_validated_placement(window: &gtk::ApplicationWindow, monitor: &gtk::gdk::Monitor) {
    use gtk4_layer_shell::{Edge, LayerShell};
    let geom = monitor.geometry();
    let (win_w, win_h) = window_size(window);
    let connector = monitor.connector().map(|s| s.to_string());
    let saved = crate::launcher_position::load(connector.as_deref());
    match decide_placement(geom.width(), geom.height(), win_w, win_h, saved) {
        Placement::Pinned { top, left } => {
            window.set_anchor(Edge::Left, true);
            window.set_margin(Edge::Top, top);
            window.set_margin(Edge::Left, left);
        }
        Placement::Centered { top } => {
            window.set_anchor(Edge::Left, false);
            window.set_margin(Edge::Left, 0);
            window.set_margin(Edge::Top, top);
        }
    }
}

/// Live semantic availability as last reported by the daemon (F6):
/// `(config_enabled, human state label, worker_ready)`. Shared
/// between the startup status fetch, the zero-hit refresh, and the
/// settings menu so the menu label reflects worker health, not
/// config-section presence.
pub(crate) type SemanticUiState = std::rc::Rc<std::cell::RefCell<Option<(bool, String, bool)>>>;

/// Human display for an accel string, via GTK's own formatter so the
/// footer/tooltip text matches user rebinds ("<Ctrl>c" → "Ctrl+C").
/// Falls back to the raw string when unparseable.
fn accel_display(accel: &str) -> String {
    match gtk::accelerator_parse(accel) {
        Some((key, mods)) => gtk::accelerator_get_label(key, mods).to_string(),
        None => accel.to_string(),
    }
}

fn build_result_hints(
    window: &gtk::ApplicationWindow,
    selection: &gtk::SingleSelection,
    keys: lixun_config::Keybindings,
) -> gtk::Label {
    let label = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["lixun-status-label", "lixun-status-hints"])
        .build();
    let weak_label = label.downgrade();
    let weak_selection = selection.downgrade();
    let weak_window = window.downgrade();
    let refresh = move || {
        let (Some(window), Some(selection), Some(label)) = (
            weak_window.upgrade(),
            weak_selection.upgrade(),
            weak_label.upgrade(),
        ) else {
            return;
        };
        let item = selection
            .selected_item()
            .and_downcast::<gtk::StringObject>();
        let hit = item.and_then(|item| crate::factory::cached_hit_by_id(item.string().as_str()));
        let text = result_hints(
            &keys,
            gtk::prelude::RootExt::focus(&window).as_ref(),
            hit.as_ref(),
        );
        label.set_label(&text);
        label.set_tooltip_text(Some(&text));
    };
    refresh();
    let on_select = refresh.clone();
    selection.connect_selected_item_notify(move |_| on_select());
    window.connect_focus_widget_notify(move |_| refresh());
    label
}

fn result_hints(
    keys: &lixun_config::Keybindings,
    focus: Option<&gtk::Widget>,
    hit: Option<&Hit>,
) -> String {
    use lixun_core::{Action, RowMenuVerb};
    let default_hint = "F1 Shortcuts";
    let Some(focus) = focus else {
        return default_hint.into();
    };
    let in_entry = focus.ancestor(gtk::Entry::static_type()).is_some();
    if focus.ancestor(gtk::Popover::static_type()).is_some()
        || focus.ancestor(gtk::Button::static_type()).is_some()
        || (!in_entry && focus.ancestor(gtk::ListView::static_type()).is_none())
    {
        return default_hint.into();
    }
    let mut hints = Vec::new();
    if let Some(hit) = hit {
        let label_for = |verb| {
            hit.row_menu
                .items
                .iter()
                .find(|i| i.verb == verb)
                .map(|i| i.label.as_str())
        };
        let primary = label_for(RowMenuVerb::Open).unwrap_or(match &hit.action {
            Action::CopyText { .. } => "Copy",
            Action::ReplaceQuery { .. } => "Select",
            _ => "Open",
        });
        if hit.secondary_action.is_some() {
            let secondary = label_for(RowMenuVerb::Secondary).unwrap_or("Secondary action");
            hints.push(format!(
                "{} {secondary}",
                accel_display(&keys.secondary_action)
            ));
        } else {
            hints.push(format!("{} {primary}", accel_display(&keys.primary_action)));
        }
        if !crate::factory::is_synthetic_doc_id(&hit.id.0) {
            let preview = if in_entry {
                &keys.quick_look_alt
            } else {
                &keys.quick_look
            };
            hints.push(format!("{} Preview", accel_display(preview)));
        }
    }
    hints.push(default_hint.into());
    hints.join(" · ")
}

/// Rotating idle placeholder hints (O3). Built from the daemon's
/// claimed prefixes so plugin-owned prefixes appear without the GUI
/// naming any plugin (hard-modularity: the strings come from the
/// generic ClaimedPrefixes fetch).
fn build_placeholder_hints(
    claimed_prefixes: &[String],
    kb: &lixun_config::Keybindings,
) -> Vec<String> {
    let mut hints = vec![
        "Search\u{2026}".to_string(),
        format!(
            "{} previews the selected result",
            accel_display(&kb.quick_look_alt)
        ),
        "F1 shows shortcuts".to_string(),
    ];
    for p in claimed_prefixes {
        hints.push(format!("Type {p} for instant answers"));
    }
    hints
}

/// Shortcuts overlay (O3): a popover listing every RESOLVED
/// keybinding so user rebinds display truthfully. Opened from ? (on
/// an empty entry) and F1 via the keymap; calling it again while the
/// popover is up toggles it closed.
///
/// CRITICAL: the popover must NOT take the default autohide grab. An
/// xdg_popup grab moves keyboard focus to the popup surface, which
/// fires the launcher's `focus_ctrl.connect_leave` → `hide()`, and
/// the popover dies with its unmapped parent — "cheatsheet flashes,
/// then both windows disappear". With `autohide(false)` there is no
/// grab: focus never leaves the entry, typing keeps working, and the
/// keymap owns dismissal (any key closes it; Escape/?/F1 close-only).
/// Real focus loss (clicking another app) still hides the launcher
/// normally, unmapping the popover with it — the Spotlight contract.
pub(crate) fn show_shortcuts_overlay(
    entry: &gtk::Entry,
    kb: &lixun_config::Keybindings,
    slot: &std::rc::Rc<std::cell::RefCell<Option<gtk::Popover>>>,
) {
    // Toggle: a second ?/F1 while the overlay is up closes it.
    let existing = slot.borrow().clone();
    if let Some(p) = existing {
        p.popdown();
        return;
    }
    let rows = [
        ("Open", accel_display(&kb.primary_action)),
        ("Open result 1\u{2026}9", "Alt+1\u{2026}9".to_string()),
        ("Secondary action", accel_display(&kb.secondary_action)),
        ("Quick Look", accel_display(&kb.quick_look)),
        ("Quick Look (from entry)", accel_display(&kb.quick_look_alt)),
        ("Copy", accel_display(&kb.copy)),
        ("Row actions menu", accel_display(&kb.actions_menu)),
        ("Get info", accel_display(&kb.info)),
        (
            "Related items",
            accel_display(crate::related_items::SHORTCUT),
        ),
        (
            "Work sessions",
            accel_display(crate::work_sessions::SHORTCUT),
        ),
        ("Next result", accel_display(&kb.next_result)),
        ("Previous result", accel_display(&kb.previous_result)),
        ("Next category", accel_display(&kb.next_category)),
        ("Previous category", accel_display(&kb.previous_category)),
        ("Filter: all", accel_display(&kb.filter_all)),
        ("History", accel_display(&kb.history_up)),
        ("Private session", accel_display(private_session::SHORTCUT)),
        ("Reset position", accel_display(&kb.reset_gui_position)),
        ("Close", accel_display(&kb.close)),
    ];
    let grid = gtk::Grid::new();
    grid.set_row_spacing(4);
    grid.set_column_spacing(24);
    grid.set_margin_top(10);
    grid.set_margin_bottom(10);
    grid.set_margin_start(14);
    grid.set_margin_end(14);
    for (i, (name, accel)) in rows.iter().enumerate() {
        let name_label = gtk::Label::new(Some(name));
        name_label.set_halign(gtk::Align::Start);
        add_css_class(&name_label, "lixun-subtitle");
        let accel_label = gtk::Label::new(Some(accel));
        accel_label.set_halign(gtk::Align::End);
        add_css_class(&accel_label, "lixun-shortcut-accel");
        grid.attach(&name_label, 0, i as i32, 1, 1);
        grid.attach(&accel_label, 1, i as i32, 1, 1);
    }
    let popover = gtk::Popover::new();
    popover.set_child(Some(&grid));
    popover.set_parent(entry);
    // No grab — see the docstring. The keymap dismisses on any key.
    popover.set_autohide(false);
    add_css_class(&popover, "lixun-shortcuts");
    let rect = gtk::gdk::Rectangle::new(0, entry.height(), 1, 1);
    popover.set_pointing_to(Some(&rect));
    // On close: release the keymap's slot, re-assert entry focus, and
    // unparent on idle so repeated openings do not accumulate
    // orphaned popovers under the entry.
    let slot_for_closed = std::rc::Rc::clone(slot);
    let entry_for_closed = entry.clone();
    popover.connect_closed(move |p| {
        slot_for_closed.borrow_mut().take();
        entry_for_closed.grab_focus();
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    *slot.borrow_mut() = Some(popover.clone());
    popover.popup();
}

/// Resolved path of the user config the settings-menu toggles edit.
fn user_config_path() -> std::path::PathBuf {
    lixun_config::Config::user_config_path().0
}

/// Read + parse the user config for the settings-menu toggles. A
/// missing file means "all defaults" and yields an empty document —
/// the old code silently no-oped there, so first-run users could
/// never toggle anything. Read/parse failures surface on the status
/// bar and return `None`.
fn load_config_document(status_bar: &StatusBar) -> Option<toml_edit::DocumentMut> {
    let config_path = user_config_path();
    match std::fs::read_to_string(&config_path) {
        Ok(content) => match content.parse::<toml_edit::DocumentMut>() {
            Ok(doc) => Some(doc),
            Err(e) => {
                status_bar.show_error(&format!("Couldn't parse config.toml: {}", e));
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(toml_edit::DocumentMut::new()),
        Err(e) => {
            status_bar.show_error(&format!("Couldn't read config.toml: {}", e));
            None
        }
    }
}

/// Write the edited config back; failures surface on the status bar
/// (a silent `let _ =` made the toggle look successful while the
/// daemon restarted into the old config). Returns success.
fn write_config_document(doc: &toml_edit::DocumentMut, status_bar: &StatusBar) -> bool {
    let config_path = user_config_path();
    if let Some(parent) = config_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(&config_path, doc.to_string()) {
        status_bar.show_error(&format!("Couldn't write config.toml: {}", e));
        return false;
    }
    true
}

/// Build and pop the settings menu under the entry's logo. Shared by
/// the logo-area right-click gesture and the logo icon press so both
/// affordances show the identical menu. Toggle state is spelled out
/// as text ("On"/"Off") — a colour-only indicator is invisible to
/// colourblind users.
fn popup_settings_menu(
    entry: &gtk::Entry,
    semantic_live: &SemanticUiState,
    semantic_configured: bool,
    ocr_enabled: bool,
    open: std::rc::Rc<std::cell::Cell<u32>>,
) {
    let menu = gtk::PopoverMenu::from_model(None::<&gtk::gio::MenuModel>);
    menu.set_widget_name("launcher-settings");
    let menu_model = gtk::gio::Menu::new();

    let private_label = if private_session::active(entry) {
        "End private session"
    } else {
        "Private session"
    };
    menu_model.append(Some(private_label), Some("app.private-session"));
    menu_model.append(Some("Work sessions…"), Some("app.work-sessions"));
    menu_model.append(Some("Related items…"), Some("app.related-items"));
    menu_model.append(Some("Quote collections…"), Some("app.collections"));
    menu_model.append(Some("Saved searches…"), Some("app.saved-searches"));
    menu_model.append(Some("Forget history…"), Some("app.forget-history"));
    menu_model.append(Some("Relaunch Daemon"), Some("app.relaunch"));

    // Label from LIVE daemon status when available (F6): config-
    // section presence used to claim "On" even when the operator
    // wrote `enabled = false` or the worker crashed. Fall back to
    // the config-derived guess only while no Status reply has
    // arrived yet.
    let semantic_label = match &*semantic_live.borrow() {
        Some((true, _, true)) => "Semantic Search: On".to_string(),
        Some((true, state, false)) => format!("Semantic Search: On ({state})"),
        Some((false, _, _)) => "Semantic Search: Off".to_string(),
        None if semantic_configured => "Semantic Search: On".to_string(),
        None => "Semantic Search: Off".to_string(),
    };
    menu_model.append(Some(&semantic_label), Some("app.toggle-semantic"));

    let ocr_label = if ocr_enabled { "OCR: On" } else { "OCR: Off" };
    menu_model.append(Some(ocr_label), Some("app.toggle-ocr"));

    menu_model.append(Some("Open Config"), Some("app.open-config"));

    menu.set_menu_model(Some(&menu_model));
    menu.set_parent(entry);
    open.set(open.get() + 1);
    menu.connect_closed(move |menu| {
        open.set(open.get().saturating_sub(1));
        // GTK closes the menu before resolving the selected app action.
        // Keep the widget attached until that dispatch has completed.
        let menu = menu.clone();
        glib::idle_add_local_once(move || menu.unparent());
    });
    let rect = gtk::gdk::Rectangle::new(0, entry.height(), 1, 1);
    menu.set_pointing_to(Some(&rect));
    menu.popup();
}

/// History, layout suggestions and pagination are controls for the whole page.
fn category_matches(id: &str, category: Category) -> bool {
    crate::factory::is_synthetic_doc_id(id)
        || with_cached_hits(|hits| hits.get(id).is_none_or(|hit| hit.category == category))
}

fn category_filter(current: CategoryFilter) -> gtk::CustomFilter {
    gtk::CustomFilter::new(move |obj| {
        let Some(filter_cat) = current.get() else {
            return true;
        };
        let Some(str_obj) = obj.downcast_ref::<gtk::StringObject>() else {
            return true;
        };
        category_matches(str_obj.string().as_str(), filter_cat)
    })
}

pub(crate) fn build_window(
    app: &gtk::Application,
    daemon_config: lixun_config::Config,
) -> Result<std::rc::Rc<LauncherController>> {
    let session_epoch = Arc::new(AtomicU64::new(0));
    let (ipc, ipc_event_rx) = start_ipc_thread(Arc::clone(&session_epoch));

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .default_width(720)
        .decorated(false)
        .build();
    window.set_widget_name("lixun-root");

    window.init_layer_shell();
    // Stable layer-shell namespace so compositors can target the
    // launcher surface with layer rules (e.g. Hyprland
    //   layerrule = blur, ^(lixun-gui)$
    // ). Must be set after init_layer_shell and before the surface
    // is realized; gtk4-layer-shell 0.8 takes Option<&str>.
    window.set_namespace(Some("lixun-gui"));
    // Overlay keeps the launcher above ordinary toplevels; fcitx5
    // popups resolve above by the standard above-overlay rule. NOTE:
    // the overlay layer also stacks above EVERY xdg-toplevel — so a
    // WM-managed preview window (`[gui] preview_placement =
    // "window"`, the default) renders UNDER this surface wherever
    // the two overlap. The preview can temporarily unmap the launcher
    // there; a right-anchored overlay can share a wide enough output.
    //
    // xdg-foreign-v2 transient parenting is intentionally NOT wired:
    // the protocol restricts zxdg_exporter_v2.export_toplevel to
    // xdg_toplevel surfaces, and wlroots/Mutter/KWin reject layer_surface
    // with invalid_surface. Parenting is cosmetic (window-switcher
    // grouping) and moot now that both surfaces share the Overlay layer.
    // Request::PreviewSetParent remains in the IPC for a future
    // xdg_toplevel launcher mode.
    window.set_layer(gtk4_layer_shell::Layer::Overlay);
    // Anchor only Top. Leaving Left and Right unanchored lets the
    // layer-shell compositor center the window horizontally on the
    // monitor — anchoring both edges would stretch the surface to
    // the full screen width, which we explicitly do not want here.
    // Vertical position is pinned by the top margin.
    window.set_anchor(Edge::Top, true);
    window.set_keyboard_mode(gtk4_layer_shell::KeyboardMode::OnDemand);

    // Restore the per-monitor saved position through the same
    // validation path used on every show(), so a position saved on a
    // now-disconnected monitor can never pin the surface off the
    // currently connected screen at cold start.
    if let Some(monitor) = pick_current_monitor() {
        window.set_monitor(Some(&monitor));
        apply_validated_placement(&window, &monitor);
    } else {
        window.set_margin(Edge::Top, DEFAULT_TOP_MARGIN);
    }
    add_css_class(&window, "lixun-window");

    // Apply the user's system-wide colour-scheme preference before the
    // window is mapped, so the first frame already carries the right
    // skin. Portal absence or a missing key is non-fatal: we keep the
    // historical dark skin in that case. The listener that tracks
    // live scheme changes is installed further down, once the entry
    // exists — it also swaps the entry's logo variant.
    let initial_scheme_is_light = crate::color_scheme::read_initial().is_light();
    if initial_scheme_is_light {
        window.add_css_class("lixun-light");
    }
    let color_scheme_rx = crate::color_scheme::spawn_listener();

    let blur = crate::kde_blur::BlurController::new(&window, daemon_config.gui.blur);

    let display = gtk::gdk::Display::default()
        .ok_or_else(|| anyhow::anyhow!("No GDK display available; running headless?"))?;

    // Resolve window WIDTH as a percentage of the primary monitor.
    // Height is deliberately NOT pinned here: layer-shell surface
    // anchored only on Top sizes to content, which is the whole
    // point of the Spotlight-style empty-query collapse (G0.2 in
    // gui-ux-v1). Any set_size_request / set_default_size with a
    // height arg forces a minimum surface height and defeats the
    // collapse — exactly the regression fixed here after commit
    // 708cb69 had introduced it via monitor-relative sizing.
    //
    // The config's height_percent / max_height_px are instead
    // applied to the inner ScrolledWindow as
    // max_content_height (see below), so the results list has a
    // vertical cap without pinning the outer surface.
    let gui_max_content_height: i32;
    if let Some(monitor) = display
        .monitors()
        .item(0)
        .and_downcast::<gtk::gdk::Monitor>()
    {
        let geom = monitor.geometry();
        // Compute in f64 and round: `i32 * percent / 100` truncates,
        // which can undershoot the requested fraction by a pixel.
        // Result is clamped to the configured max_*_px caps as before.
        let percent_of = |dim: i32, percent: u8| -> i32 {
            (f64::from(dim) * f64::from(percent) / 100.0).round() as i32
        };
        let w = percent_of(geom.width(), daemon_config.gui.width_percent)
            .min(daemon_config.gui.max_width_px);
        let h = percent_of(geom.height(), daemon_config.gui.height_percent)
            .min(daemon_config.gui.max_height_px);
        window.set_default_size(w, -1);
        gui_max_content_height = h;
    } else {
        gui_max_content_height = daemon_config.gui.max_height_px;
    }

    install_theme_watcher(&display, &daemon_config.gui, blur);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 6);
    vbox.set_margin_start(16);
    vbox.set_margin_end(16);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(2);

    let entry = gtk::Entry::builder()
        .placeholder_text("Search\u{2026}")
        .hexpand(true)
        .build();
    entry.set_widget_name("lixun-entry");
    add_css_class(&entry, "lixun-entry");
    // A1: name the search field for assistive tech — the composite
    // GtkEntry exposes no label of its own.
    entry.update_property(&[gtk::accessible::Property::Label("Search")]);

    install_scheme_icons(&window, &entry, initial_scheme_is_light, color_scheme_rx);

    // "Configured" is a config-file guess used only until the first
    // live Status reply lands in `semantic_ui` (F6): section presence
    // alone claimed On even for `enabled = false` or a dead worker.
    let semantic_configured = daemon_config
        .plugin_sections
        .get("semantic")
        .and_then(|v| v.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let semantic_ui: SemanticUiState = std::rc::Rc::new(std::cell::RefCell::new(None));
    let ocr_enabled = daemon_config.ocr.enabled;
    let max_results = daemon_config.max_results;

    // The settings menu opens from two affordances: right-click over
    // the logo area (x < 60) and a plain click on the logo icon
    // itself (the icon is activatable above).
    let row_popover_open = std::rc::Rc::new(std::cell::Cell::new(0));
    install_settings_menu_gestures(
        &entry,
        &semantic_ui,
        semantic_configured,
        ocr_enabled,
        row_popover_open.clone(),
    );

    vbox.append(&entry);
    vbox.append(&private_session::indicator(&entry));

    let current_category: CategoryFilter = std::rc::Rc::new(std::cell::Cell::new(None));
    let chips = build_category_chips(&current_category, &daemon_config.keybindings);
    chips.container.set_visible(false);
    vbox.append(&chips.container);

    // ScrolledWindow size policy.
    //
    // This is the canonical GTK4 recipe for a Spotlight-style
    // collapsing list (verified against Walker, Sherlock, Ironbar
    // launchers and confirmed from gtkscrolledwindow.c measure
    // impl):
    //
    //   propagate_natural_height(true) — child's natural height
    //       feeds the ScrolledWindow's natural request (without
    //       this, max_content_height is silently ignored; see
    //       CLAMP in gtkscrolledwindow.c vfunc_measure).
    //
    //   min_content_height(0) — natural/min height can collapse
    //       all the way to 0 when the ListView has no rows, so a
    //       `set_visible(false)` on the empty-query state actually
    //       zeroes the surface height instead of leaving a
    //       scrollbar-sized gap.
    //
    //   max_content_height(gui_max_content_height) — caps the
    //       surface from above using the value we used to pass to
    //       the window's set_size_request. vexpand + this cap
    //       compose as min(available, cap, natural), so the list
    //       grows with hits up to the cap, then starts scrolling.
    //
    //   vexpand(true) — works correctly now because the cap above
    //       bounds the request. (Earlier builds had vexpand(false)
    //       as a workaround because max-cap was missing, which in
    //       turn masked a separate set_size_request bug.)
    //
    // Without all four, either the collapse breaks (no propagate
    // or non-zero min) or the window stretches past max_height_px
    // (no cap).
    let scrolled = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .propagate_natural_height(true)
        .min_content_height(0)
        .max_content_height(gui_max_content_height)
        .build();
    scrolled.set_widget_name("lixun-results-scroll");
    add_css_class(&scrolled, "lixun-results");
    scrolled.set_visible(false);
    vbox.append(&scrolled);

    let model = gtk::StringList::new(&[]);

    let filter = category_filter(current_category.clone());

    let filter_model = gtk::FilterListModel::new(Some(model.clone()), Some(filter.clone()));

    let selection = gtk::SingleSelection::builder()
        .model(&filter_model)
        .autoselect(true)
        .build();

    // Built before the factory: the row action handlers surface
    // launch failures through the status bar (they used to vanish
    // into the log).
    let status_bar = std::rc::Rc::new(StatusBar::new(
        daemon_config.search.web_engine_url.clone(),
        build_result_hints(&window, &selection, daemon_config.keybindings.clone()),
    ));

    // Shared with the factory rows: click-selection protection (K10)
    // and the popover-open counter that gates the focus-leave hide
    // (K11 — see RowFactoryCtx::popover_open).
    let user_selected_override: std::rc::Rc<std::cell::Cell<bool>> =
        std::rc::Rc::new(std::cell::Cell::new(false));
    let keybindings_rc = std::rc::Rc::new(daemon_config.keybindings.clone());

    let activation = std::rc::Rc::new(ResultActivation::default());
    let list_view = gtk::ListView::builder()
        .model(&selection)
        .factory(&create_list_factory(crate::factory::RowFactoryCtx {
            activation: activation.clone(),
            relative_date_sources: crate::ipc::relative_date_sources(),
            entry: entry.clone(),
            status: std::rc::Rc::clone(&status_bar),
            keybindings: std::rc::Rc::clone(&keybindings_rc),
            user_selected: std::rc::Rc::clone(&user_selected_override),
            popover_open: std::rc::Rc::clone(&row_popover_open),
            model: model.clone(),
        }))
        .build();
    list_view.set_widget_name("lixun-results");
    // A1: name the results surface for assistive tech.
    list_view.update_property(&[gtk::accessible::Property::Label("Search results")]);
    scrolled.set_child(Some(&list_view));

    chips.wire_toggle({
        let filter = filter.clone();
        move || filter.changed(gtk::FilterChange::Different)
    });

    vbox.append(status_bar.widget());

    window.set_child(Some(&vbox));

    let chips_rc = std::rc::Rc::new(chips);
    crate::collections::install(app, &window);
    let visits = crate::saved_searches::install(
        app,
        &entry,
        chips_rc.clone(),
        current_category.clone(),
        &daemon_config.state_dir,
        row_popover_open.clone(),
        session_epoch.clone(),
    );
    let pending_debounce: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let loading_timer: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let claimed_prefixes: std::rc::Rc<Vec<String>> = std::rc::Rc::new(fetch_claimed_prefixes());
    tracing::info!("gui: fetched claimed_prefixes={:?}", claimed_prefixes);

    // Startup daemon-status fetch (off the main thread): primes the
    // live semantic state for the settings menu (F6) and surfaces a
    // daemon-side config parse error that would otherwise stay
    // journal-only (O2 — the daemon now survives a bad config on
    // built-in defaults and reports the error via Status).
    fetch_startup_status(semantic_ui.clone(), status_bar.clone());

    // Rotating idle placeholder (O3): cycle discoverability hints
    // through the entry's placeholder while the query is empty. The
    // placeholder only paints on an empty entry, so rotation while
    // text is present is invisible by construction; we still skip
    // the churn in that case.
    install_rotating_hints(&entry, &claimed_prefixes, &daemon_config.keybindings);

    // A1: announce the SETTLED selection to screen readers. Focus
    // stays parked on the entry while arrows move the selection, so
    // Orca never hears the cursor move; announce() (v4_16 API) fills
    // that gap. Debounced 150 ms so holding an arrow key announces
    // the landing row, not every intermediate one.
    announce_selection(&selection, &list_view);
    let last_query: std::rc::Rc<std::cell::RefCell<String>> =
        std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let just_showed_until: std::rc::Rc<std::cell::Cell<Instant>> =
        std::rc::Rc::new(std::cell::Cell::new(Instant::now()));

    let last_requested_limit = std::rc::Rc::new(std::cell::Cell::new(max_results));
    let history_mode_flag: std::rc::Rc<std::cell::Cell<bool>> =
        std::rc::Rc::new(std::cell::Cell::new(false));
    let preview_mode_active: std::rc::Rc<std::cell::Cell<bool>> =
        std::rc::Rc::new(std::cell::Cell::new(false));
    let preview_debounce: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));

    // Resolve the preview-mode slide target once: overlay placement
    // needs runtime layer-shell support (the preview process makes
    // the same `is_supported` check in its own build path, so the
    // two agree); everything else — including a configured
    // "overlay" on a compositor without layer-shell — behaves as
    // the WM-managed default.
    let slide_mode = if daemon_config.gui.preview_placement
        == lixun_config::PreviewPlacement::Overlay
        && gtk4_layer_shell::is_supported()
    {
        crate::preview_layout::SlideMode::OverlayColumn
    } else {
        crate::preview_layout::SlideMode::WindowManaged
    };

    let controller = std::rc::Rc::new(LauncherController {
        window: window.clone(),
        entry: entry.clone(),
        chips: std::rc::Rc::clone(&chips_rc),
        selection: selection.clone(),
        list_view: list_view.clone(),
        scrolled: scrolled.clone(),
        status: std::rc::Rc::clone(&status_bar),
        model: model.clone(),
        current_category: std::rc::Rc::clone(&current_category),
        pending_debounce: std::rc::Rc::clone(&pending_debounce),
        last_query: std::rc::Rc::clone(&last_query),
        session_epoch: Arc::clone(&session_epoch),
        just_showed_until: std::rc::Rc::clone(&just_showed_until),
        filter: filter.clone(),
        visits: visits.clone(),
        work_sessions: glib::WeakRef::new(),
        last_requested_limit: last_requested_limit.clone(),
        show_recents_enabled: daemon_config.gui.show_recents,
        ipc: ipc.clone(),
        user_selected_override: std::rc::Rc::clone(&user_selected_override),
        activation,
        max_results,
        preview_mode_active: std::rc::Rc::clone(&preview_mode_active),
        preview_debounce: std::rc::Rc::clone(&preview_debounce),
        hidden_for_preview: std::cell::Cell::new(false),
        pending_hide: std::rc::Rc::default(),
        preview_slide_saved: std::cell::RefCell::new(None),
        preview_width_percent: daemon_config.gui.preview_width_percent,
        preview_max_width_px: daemon_config.gui.preview_max_width_px,
        slide_mode,
        history_mode: std::rc::Rc::clone(&history_mode_flag),
    });

    install_launcher_actions(app, &controller);
    crate::forget_history::install(app, &entry, row_popover_open.clone(), &controller);
    crate::work_sessions::install(app, &entry, row_popover_open.clone(), &controller);
    crate::related_items::install(
        app,
        &entry,
        row_popover_open.clone(),
        &controller,
        &status_bar,
    );
    install_settings_actions(app, &status_bar, daemon_config.ocr.enabled);

    install_response_handler(
        visits,
        ipc_event_rx,
        Arc::clone(&session_epoch),
        model.clone(),
        filter.clone(),
        selection.clone(),
        list_view.clone(),
        chips_rc.container.clone(),
        scrolled.clone(),
        std::rc::Rc::clone(&status_bar),
        std::rc::Rc::clone(&last_query),
        std::rc::Rc::clone(&user_selected_override),
        controller.clone(),
        std::rc::Rc::clone(&loading_timer),
        std::rc::Rc::clone(&semantic_ui),
        std::rc::Rc::clone(&current_category),
        std::rc::Rc::clone(&last_requested_limit),
        max_results,
    );

    // Drain the icon-loader's ready channel on the GTK main loop.
    // When the off-thread worker finishes loading an absolute-path
    // texture, it emits the IconKey here; we provoke a filter
    // re-evaluation so the ListView re-binds visible rows and
    // picks up the freshly-cached texture without requiring the
    // user to scroll or re-type. Same async_channel boundary as
    // start_ipc_thread; no tokio.
    {
        let icon_ready_rx = crate::icons::icon_ready_rx();
        let filter_for_icons = filter.clone();
        glib::spawn_future_local(async move {
            while let Ok(_key) = icon_ready_rx.recv().await {
                filter_for_icons.changed(gtk::FilterChange::Different);
            }
        });
    }

    notify_launch_failures(app);

    let controller_for_empty = std::rc::Rc::clone(&controller);
    install_entry_handler(
        &entry,
        ipc.clone(),
        model.clone(),
        selection.clone(),
        chips_rc.container.clone(),
        scrolled.clone(),
        std::rc::Rc::clone(&status_bar),
        std::rc::Rc::clone(&last_query),
        std::rc::Rc::clone(&pending_debounce),
        Arc::clone(&session_epoch),
        std::rc::Rc::clone(&user_selected_override),
        controller.clone(),
        std::rc::Rc::clone(&loading_timer),
        std::rc::Rc::clone(&claimed_prefixes),
        max_results,
        std::rc::Rc::new(move || controller_for_empty.maybe_show_recents()),
        std::rc::Rc::clone(&current_category),
        std::rc::Rc::clone(&history_mode_flag),
        std::rc::Rc::clone(&last_requested_limit),
    );

    crate::keymap::install_keyboard_handler(
        &window,
        &list_view,
        &entry,
        &selection,
        &filter_model,
        &model,
        std::rc::Rc::clone(&chips_rc),
        std::rc::Rc::clone(&status_bar),
        &scrolled,
        &chips_rc.container,
        ipc.clone(),
        daemon_config.keybindings.clone(),
        std::rc::Rc::clone(&controller),
    );

    install_focus_controller(
        &window,
        &entry,
        controller.clone(),
        just_showed_until.clone(),
        row_popover_open.clone(),
    );

    install_drag_gesture(&window);

    tracing::info!("Lixun GUI window built");
    Ok(controller)
}

fn install_launcher_actions(app: &gtk::Application, controller: &std::rc::Rc<LauncherController>) {
    let private = gio::SimpleAction::new("private-session", None);
    let private_controller = controller.clone();
    private.connect_activate(move |_, _| private_controller.toggle_private_session());
    app.add_action(&private);

    let preview_action = gio::SimpleAction::new("preview-result", Some(glib::VariantTy::STRING));
    let preview_controller = std::rc::Rc::downgrade(controller);
    preview_action.connect_activate(move |_, target| {
        if let Some(controller) = preview_controller.upgrade()
            && controller.rows_current()
            && let Some(hit) = target
                .and_then(|t| t.str())
                .and_then(crate::factory::cached_hit_by_id)
        {
            controller.open_preview(&hit);
        }
    });
    controller.window.add_action(&preview_action);

    let close_action = gio::SimpleAction::new("close-launcher", None);
    let controller_for_close = std::rc::Rc::clone(controller);
    close_action.connect_activate(move |_, _| {
        controller_for_close.hide();
    });
    app.add_action(&close_action);

    follow_preview_selection(
        &controller.selection,
        &controller.window,
        controller.clone(),
    );

    let clear_action = gio::SimpleAction::new("clear-and-hide-launcher", None);
    let controller_for_clear = std::rc::Rc::clone(controller);
    clear_action.connect_activate(move |_, _| {
        controller_for_clear.clear_and_hide();
    });
    app.add_action(&clear_action);

    install_show_more_action(app, controller.clone());

    for button in &controller.chips.buttons {
        let controller = controller.clone();
        button.connect_toggled(move |button| {
            if button.is_active() {
                controller.category_changed();
            }
        });
    }
}

// Drain the reaper's launch-failure channel on the GTK main loop.
// A helper process that execs fine and dies later fails after the
// launcher has hidden, so the status bar cannot carry the
// message — raise a desktop notification instead.
fn notify_launch_failures(app: &gtk::Application) {
    let failure_rx = lixun_preview::reaper::failure_rx();
    let app_for_notify = app.clone();
    glib::spawn_future_local(async move {
        while let Ok(failure) = failure_rx.recv().await {
            let body = match failure.code {
                Some(code) => format!(
                    "Couldn't open {} — exited with code {}",
                    failure.program, code
                ),
                None => format!("Couldn't open {} — killed by a signal", failure.program),
            };
            let notification = gio::Notification::new("Lixun");
            notification.set_body(Some(&body));
            app_for_notify.send_notification(None, &notification);
        }
    });
}

fn install_drag_gesture(window: &gtk::ApplicationWindow) {
    use gtk::prelude::*;
    use std::cell::Cell;
    use std::rc::Rc;

    let gesture = gtk::GestureDrag::new();
    let base_top = Rc::new(Cell::new(0i32));
    let base_left = Rc::new(Cell::new(0i32));
    let pending_save: Rc<std::cell::RefCell<Option<glib::SourceId>>> =
        Rc::new(std::cell::RefCell::new(None));
    let drag_accepted: Rc<Cell<bool>> = Rc::new(Cell::new(false));

    let window_for_begin = window.clone();
    let base_top_for_begin = Rc::clone(&base_top);
    let base_left_for_begin = Rc::clone(&base_left);
    let drag_accepted_for_begin = Rc::clone(&drag_accepted);
    gesture.connect_drag_begin(move |gesture, _x, _y| {
        // Super-hold gates the drag so plain clicks fall through to
        // the entry, list, and chips. Without this guard, drags on
        // the chrome between widgets would move the launcher and
        // confuse users who expected the click to land on a widget.
        if !gesture
            .current_event_state()
            .contains(gtk::gdk::ModifierType::SUPER_MASK)
        {
            gesture.set_state(gtk::EventSequenceState::Denied);
            return;
        }

        use gtk4_layer_shell::LayerShell;

        // First-drag bootstrap: when no saved position has been
        // restored, Left is unanchored and the compositor centers
        // the window. Anchoring Left mid-drag would make the
        // window snap to left=0 then back — visible jitter. So we
        // freeze the current centered x by computing it from the
        // monitor and window allocation, anchor Left, and seed
        // base_left with that value.
        if !window_for_begin.is_anchor(gtk4_layer_shell::Edge::Left) {
            let alloc_width = window_size(&window_for_begin).0;
            let monitor_width = crate::ipc::launcher_monitor(&window_for_begin)
                .map(|m| m.geometry().width())
                .unwrap_or(0);
            let centered_left = ((monitor_width - alloc_width) / 2).max(0);
            window_for_begin.set_margin(gtk4_layer_shell::Edge::Left, centered_left);
            window_for_begin.set_anchor(gtk4_layer_shell::Edge::Left, true);
            base_left_for_begin.set(centered_left);
        } else {
            base_left_for_begin.set(window_for_begin.margin(gtk4_layer_shell::Edge::Left));
        }
        base_top_for_begin.set(window_for_begin.margin(gtk4_layer_shell::Edge::Top));

        // Switch cursor to "grabbing" so the user gets visual
        // feedback that the launcher is being dragged.
        if let Some(cursor) = gtk::gdk::Cursor::from_name("grabbing", None) {
            window_for_begin.set_cursor(Some(&cursor));
        }

        drag_accepted_for_begin.set(true);
    });

    // Jump-on-release: don't move window during drag (eliminates jitter
    // and lag on high-refresh monitors). Just track offset; apply once
    // on drag_end. Standard pattern for Wayland layer-shell drag.
    let drag_offset: Rc<Cell<(f64, f64)>> = Rc::new(Cell::new((0.0, 0.0)));
    let drag_accepted_for_update = Rc::clone(&drag_accepted);
    gesture.connect_drag_update(move |_gesture, offset_x, offset_y| {
        if !drag_accepted_for_update.get() {
            return;
        }
        drag_offset.set((offset_x, offset_y));
    });

    let window_for_end = window.clone();
    let base_top_for_end = Rc::clone(&base_top);
    let base_left_for_end = Rc::clone(&base_left);
    let drag_accepted_for_end = Rc::clone(&drag_accepted);
    gesture.connect_drag_end(move |gesture, offset_x, offset_y| {
        if !drag_accepted_for_end.get() {
            return;
        }
        use gtk4_layer_shell::LayerShell;

        // If Super is still held when the drag ends, restore the
        // "grab" (open hand) affordance so the user knows another
        // drag is available. Otherwise reset to the default cursor.
        let still_super = gesture
            .current_event_state()
            .contains(gtk::gdk::ModifierType::SUPER_MASK);
        let hover_cursor = still_super
            .then(|| gtk::gdk::Cursor::from_name("grab", None))
            .flatten();
        window_for_end.set_cursor(hover_cursor.as_ref());

        let new_top = (base_top_for_end.get() + offset_y as i32).max(0);
        let new_left = (base_left_for_end.get() + offset_x as i32).max(0);
        window_for_end.set_margin(gtk4_layer_shell::Edge::Top, new_top);
        window_for_end.set_margin(gtk4_layer_shell::Edge::Left, new_left);

        if let Some(prev_id) = pending_save.borrow_mut().take() {
            prev_id.remove();
        }

        report_launcher_geometry(&window_for_end);
        let connector = crate::ipc::current_monitor_connector(&window_for_end);
        let pending_clone = Rc::clone(&pending_save);
        let source_id =
            glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
                crate::launcher_position::save(connector.as_deref(), new_top, new_left);
                pending_clone.borrow_mut().take();
            });
        *pending_save.borrow_mut() = Some(source_id);

        drag_accepted_for_end.set(false);
    });

    window.add_controller(gesture);

    install_super_drag_cursor(window, drag_accepted);
}

/// Track Super-key press/release so the cursor shows the "grab" (open
/// hand) affordance whenever the modifier is held, even before the
/// user starts dragging. Without this the affordance only appears
/// after the GestureDrag claims the sequence — too late to discover.
///
/// Cursor is left alone while a drag is in progress (drag_accepted is
/// true): connect_drag_begin/end own the cursor for that window of
/// time.
fn install_super_drag_cursor(
    window: &gtk::ApplicationWindow,
    drag_accepted: std::rc::Rc<std::cell::Cell<bool>>,
) {
    use gtk::prelude::*;

    let key_ctrl = gtk::EventControllerKey::new();

    let window_for_press = window.clone();
    let drag_for_press = std::rc::Rc::clone(&drag_accepted);
    key_ctrl.connect_key_pressed(move |_ctrl, key, _code, _state| {
        if matches!(key, gtk::gdk::Key::Super_L | gtk::gdk::Key::Super_R)
            && !drag_for_press.get()
            && let Some(cursor) = gtk::gdk::Cursor::from_name("grab", None)
        {
            window_for_press.set_cursor(Some(&cursor));
        }
        glib::Propagation::Proceed
    });

    let window_for_release = window.clone();
    let drag_for_release = std::rc::Rc::clone(&drag_accepted);
    key_ctrl.connect_key_released(move |_ctrl, key, _code, _state| {
        if matches!(key, gtk::gdk::Key::Super_L | gtk::gdk::Key::Super_R) && !drag_for_release.get()
        {
            window_for_release.set_cursor(None);
        }
    });

    window.add_controller(key_ctrl);
}

/// Read launcher rect (monitor-local logical pixels) and send to daemon.
///
/// Used to inform preview-bin where the launcher sits so it can ask the
/// daemon to unmap us when the preview window's rect overlaps ours on
/// the same monitor (layer-shell Overlay always paints above any
/// xdg-toplevel, so visual stacking can't solve this).
///
/// When the Left edge isn't anchored (default centered launcher), we
/// compute the centered x ourselves from monitor geometry so the rect
/// we report matches the surface the compositor actually places.
pub(crate) fn report_launcher_geometry(window: &gtk::ApplicationWindow) {
    tracing::debug!("gui: report_launcher_geometry called");
    use gtk4_layer_shell::LayerShell;
    let Some(monitor) = crate::ipc::launcher_monitor(window) else {
        return;
    };
    let Some(connector) = monitor.connector() else {
        return;
    };
    let Some(surface) = window.surface().filter(|s| s.is_mapped()) else {
        return;
    };
    let (w, h) = (surface.width(), surface.height());
    if w <= 1 || h <= 1 {
        return;
    }
    let top = window.margin(gtk4_layer_shell::Edge::Top);
    let x = if window.is_anchor(gtk4_layer_shell::Edge::Left) {
        window.margin(gtk4_layer_shell::Edge::Left)
    } else {
        let mon_w = monitor.geometry().width();
        ((mon_w - w) / 2).max(0)
    };
    tracing::debug!(
        "gui: report_launcher_geometry: sending connector={} x={} top={} w={} h={}",
        connector,
        x,
        top,
        w,
        h
    );
    crate::ipc::send_launcher_geometry(connector.to_string(), x, top, w, h);
}

struct SearchResultsView {
    visits: std::rc::Rc<crate::saved_searches::Visits>,
    session_epoch: Arc<AtomicU64>,
    model: gtk::StringList,
    filter: gtk::CustomFilter,
    selection: gtk::SingleSelection,
    list_view: gtk::ListView,
    chips_container: gtk::Box,
    scrolled: gtk::ScrolledWindow,
    status: std::rc::Rc<StatusBar>,
    last_query: std::rc::Rc<std::cell::RefCell<String>>,
    user_selected_override: std::rc::Rc<std::cell::Cell<bool>>,
    controller: std::rc::Rc<LauncherController>,
    loading_timer: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    semantic_ui: SemanticUiState,
    current_category: CategoryFilter,
    last_requested_limit: std::rc::Rc<std::cell::Cell<u32>>,
    max_results: u32,
    pending_hits: std::cell::RefCell<Vec<Hit>>,
    last_epoch: std::cell::Cell<u64>,
    initial_timer: std::cell::RefCell<Option<glib::SourceId>>,
    index_status_cache: std::rc::Rc<std::cell::RefCell<Option<IndexStatusSnapshot>>>,
    index_status_inflight: PendingEmptyStatus,
}

#[allow(clippy::too_many_arguments)]
fn install_response_handler(
    visits: std::rc::Rc<crate::saved_searches::Visits>,
    event_rx: async_channel::Receiver<crate::ipc::IpcMessage>,
    session_epoch: Arc<AtomicU64>,
    model: gtk::StringList,
    filter: gtk::CustomFilter,
    selection: gtk::SingleSelection,
    list_view: gtk::ListView,
    chips_container: gtk::Box,
    scrolled: gtk::ScrolledWindow,
    status: std::rc::Rc<StatusBar>,
    last_query: std::rc::Rc<std::cell::RefCell<String>>,
    user_selected_override: std::rc::Rc<std::cell::Cell<bool>>,
    controller: std::rc::Rc<LauncherController>,
    loading_timer: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    semantic_ui: SemanticUiState,
    current_category: CategoryFilter,
    last_requested_limit: std::rc::Rc<std::cell::Cell<u32>>,
    max_results: u32,
) {
    let view = std::rc::Rc::new(SearchResultsView {
        visits,
        session_epoch,
        model,
        filter,
        selection,
        list_view,
        chips_container,
        scrolled,
        status,
        last_query,
        user_selected_override,
        controller,
        loading_timer,
        semantic_ui,
        current_category,
        last_requested_limit,
        max_results,
        pending_hits: Default::default(),
        last_epoch: Default::default(),
        initial_timer: Default::default(),
        index_status_cache: Default::default(),
        index_status_inflight: Default::default(),
    });
    glib::spawn_future_local(async move {
        while let Ok(msg) = event_rx.recv().await {
            view.handle(msg);
        }
    });
}

impl SearchResultsView {
    fn handle(self: &std::rc::Rc<Self>, msg: crate::ipc::IpcMessage) {
        match msg {
            crate::ipc::IpcMessage::SearchChunk {
                epoch,
                phase,
                hits,
                top_hit,
                claimed,
                explanations,
            } => {
                let current_session_epoch = self.session_epoch.load(Ordering::SeqCst);
                if epoch < current_session_epoch {
                    tracing::debug!(
                        "gui: dropping stale chunk epoch={} < session_epoch={}",
                        epoch,
                        current_session_epoch
                    );
                    return;
                }

                if epoch > self.last_epoch.get() {
                    tracing::debug!(
                        "gui: new epoch {} > {}, clearing pending",
                        epoch,
                        self.last_epoch.get()
                    );
                    self.pending_hits.borrow_mut().clear();
                    self.last_epoch.set(epoch);
                }

                match phase {
                    lixun_ipc::Phase::Initial => {
                        self.buffer_initial(epoch, hits);
                    }
                    lixun_ipc::Phase::Final => {
                        self.render_final(epoch, hits, top_hit, claimed, explanations);
                    }
                }
            }
            crate::ipc::IpcMessage::TransportFailed { epoch } => {
                if epoch < self.session_epoch.load(Ordering::SeqCst) {
                    tracing::debug!("gui: dropping stale TransportFailed epoch={}", epoch);
                    return;
                }
                if let Some(id) = self.loading_timer.borrow_mut().take() {
                    id.remove();
                }
                if let Some(id) = self.initial_timer.borrow_mut().take() {
                    id.remove();
                }
                self.pending_hits.borrow_mut().clear();
                self.controller.activation.invalidate();
                self.scrolled.set_sensitive(false);
                self.status.widget().set_sensitive(true);
                // Keep the query and any rendered results as they
                // are: an actionable error plus the user's context
                // beats a scrubbed launcher claiming "No results".
                self.status.show_daemon_unresponsive();
            }
            crate::ipc::IpcMessage::SearchTimeout { epoch } => {
                if epoch < self.session_epoch.load(Ordering::SeqCst) {
                    tracing::debug!("gui: dropping stale SearchTimeout epoch={}", epoch);
                    return;
                }
                // The IPC reader keeps its connection open, so a
                // slow Final can still land and replace this. Keep
                // the spinner up; just explain the wait.
                if let Some(id) = self.loading_timer.borrow_mut().take() {
                    id.remove();
                }
                self.status.show_still_searching();
            }
        }
    }

    fn buffer_initial(self: &std::rc::Rc<Self>, epoch: u64, hits: Vec<Hit>) {
        tracing::debug!(
            "gui: buffering Initial chunk epoch={} hits={}",
            epoch,
            hits.len()
        );
        *self.pending_hits.borrow_mut() = hits;

        if let Some(id) = self.initial_timer.borrow_mut().take() {
            id.remove();
        }
        let view = std::rc::Rc::clone(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(100), move || {
            view.render_initial(epoch)
        });
        *self.initial_timer.borrow_mut() = Some(id);
    }

    fn render_initial(&self, epoch: u64) {
        self.initial_timer.borrow_mut().take();
        if self.session_epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        let hits = self.pending_hits.borrow();
        if self.visits.pending(epoch) || hits.is_empty() {
            return;
        }
        self.controller.activation.present_initial(epoch);
        self.scrolled.set_sensitive(self.controller.rows_current());
        let prior = self.selected_doc_id();
        let plan = compute_render_plan(&hits, None);
        update_results(&self.model, &self.selection, &plan.hits, None);
        self.filter.changed(gtk::FilterChange::Different);
        self.select_doc(prior.as_deref());
        self.chips_container.set_visible(true);
        self.scrolled.set_visible(true);
        self.scrolled.set_vexpand(false);
    }

    fn render_final(
        self: &std::rc::Rc<Self>,
        epoch: u64,
        hits: Vec<Hit>,
        top_hit: Option<DocId>,
        claimed: bool,
        explanations: Vec<String>,
    ) {
        tracing::debug!(
            "gui: rendering Final chunk epoch={} hits={} claimed={}",
            epoch,
            hits.len(),
            claimed
        );
        // Final wins: never let the provisional
        // Initial render fire after it.
        if let Some(id) = self.initial_timer.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.loading_timer.borrow_mut().take() {
            id.remove();
        }
        // R9: associate each hit with its ranking
        // explanation for the Get Info popover.
        let explanation_map: std::collections::HashMap<String, String> =
            if explanations.len() == hits.len() {
                hits.iter()
                    .map(|h| h.id.0.clone())
                    .zip(explanations)
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
        crate::factory::cache_explanations(explanation_map);
        let mut hits = hits;
        let private = private_session::active(&self.controller.entry);
        let saved = !private && self.visits.pending(epoch);
        // An empty final result supersedes provisional hits too. Transport
        // failures arrive separately and cannot be mistaken for zero hits.
        self.pending_hits.borrow_mut().clear();
        if !private {
            self.visits.remember(epoch, &hits);
        }
        if saved {
            let view = self.clone();
            glib::spawn_future_local(async move {
                if view.session_epoch.load(Ordering::SeqCst) != epoch {
                    return;
                }
                let visit = view.visits.finish(epoch, &mut hits).await;
                if view.session_epoch.load(Ordering::SeqCst) == epoch {
                    view.present_results(epoch, hits, top_hit, claimed, visit);
                }
            });
        } else {
            self.present_results(epoch, hits, top_hit, claimed, None);
        }
    }

    fn present_results(
        &self,
        epoch: u64,
        all_hits: Vec<Hit>,
        top_hit: Option<DocId>,
        claimed: bool,
        visit: Option<crate::saved_searches::VisitSummary>,
    ) {
        let only_new = visit.as_ref().is_some_and(|v| v.only_new);
        let prior_selected = self.selected_doc_id();
        let mut plan = compute_render_plan(&all_hits, top_hit.as_ref());
        if !claimed && !only_new {
            self.append_expansion(&mut plan);
        }
        let top_hit_doc_id = plan
            .top_hit_index
            .and_then(|i| plan.hits.get(i))
            .map(|h| h.id.0.clone());

        update_results(&self.model, &self.selection, &plan.hits, top_hit_doc_id);
        let open_first = self.controller.activation.finish(epoch);
        self.controller.enable_results();

        self.filter.changed(gtk::FilterChange::Different);

        if plan.hits.is_empty() {
            if let Some(summary) = visit {
                self.scrolled.set_visible(false);
                self.status.show_hints(&summary.message);
            } else {
                self.show_empty(epoch, claimed);
            }
            return;
        }
        self.select_doc(
            prior_selected
                .as_deref()
                .or_else(|| plan.hits.first().map(|h| h.id.0.as_str())),
        );
        self.chips_container.set_visible(true);
        self.scrolled.set_visible(true);
        self.scrolled.set_vexpand(false);
        if open_first
            && self.controller.is_visible()
            && !claimed
            && let Some(hit) = self
                .selection
                .item(0)
                .and_downcast::<gtk::StringObject>()
                .and_then(|id| crate::factory::cached_hit_by_id(id.string().as_str()))
                .filter(can_open_on_final)
        {
            crate::actions::activate_hit(
                &hit,
                crate::actions::Activation::Primary,
                &self.controller.entry,
                &self.status,
            );
            return;
        }
        if let Some(visit) = visit {
            self.present_visit(epoch, visit, plan.hits);
        } else {
            self.status.show_result_hints();
        }
    }

    fn append_expansion(&self, plan: &mut RenderPlan) {
        // R7: a page that came back full is very
        // likely truncated — offer a terminal
        // "Show more results" row. One ×4 step;
        // once expanded, the row is not offered
        // again.
        let requested = self.last_requested_limit.get();
        if !plan.hits.is_empty()
            && plan.hits.len() as u32 >= requested
            && requested < self.max_results.saturating_mul(4).min(1000)
        {
            let q = self.last_query.borrow().clone();
            if !q.is_empty() {
                let next = self.max_results.saturating_mul(4).min(1000);
                plan.hits
                    .push(crate::factory::synthetic_more_results_hit(&q, next));
            }
        }
    }

    fn present_visit(&self, epoch: u64, visit: crate::saved_searches::VisitSummary, all: Vec<Hit>) {
        self.status.show_hints(&visit.message);
        if visit.only_new || visit.fresh.is_empty() {
            return;
        }
        let new: Vec<_> = all
            .iter()
            .filter(|h| visit.fresh.contains(&h.id.0))
            .cloned()
            .collect();
        let model = self.model.clone();
        let selection = self.selection.clone();
        let filter = self.filter.clone();
        let session = self.session_epoch.clone();
        self.status.add_filter_toggle(move |only| {
            if session.load(Ordering::SeqCst) != epoch {
                return;
            }
            update_results(&model, &selection, if only { &new } else { &all }, None);
            filter.changed(gtk::FilterChange::Different);
            selection.set_selected(0);
        });
    }

    fn show_empty(&self, epoch: u64, claimed: bool) {
        let q = self.last_query.borrow().clone();
        if q.is_empty() {
            self.chips_container.set_visible(false);
            self.scrolled.set_visible(false);
            self.scrolled.set_vexpand(false);
            self.status.hide();
            return;
        }
        self.chips_container.set_visible(true);
        let category = self.current_category.get();
        let layout = (!claimed)
            .then(|| crate::layout_retry::alternative(&q))
            .flatten();
        if let Some(text) = layout {
            let retry = crate::factory::layout_retry_hit(text, category);
            update_results(&self.model, &self.selection, &[retry], None);
            self.filter.changed(gtk::FilterChange::Different);
            if self.selection.n_items() > 0 {
                self.selection.set_selected(0);
            }
            self.scrolled.set_visible(true);
            self.scrolled.set_vexpand(false);
        } else {
            self.scrolled.set_visible(false);
            self.scrolled.set_vexpand(false);
            self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        }
        present_zero_hit_status(
            &q,
            claimed,
            epoch,
            &self.status,
            &self.session_epoch,
            &self.index_status_cache,
            &self.index_status_inflight,
            &self.semantic_ui,
            category.map(category_chip_label),
        );
    }

    fn select_doc(&self, wanted: Option<&str>) {
        if self.selection.n_items() == 0 {
            return;
        }
        let selected = wanted
            .and_then(|id| {
                (0..self.selection.n_items()).find(|&i| {
                    self.selection
                        .item(i)
                        .and_downcast::<gtk::StringObject>()
                        .is_some_and(|s| s.string() == id)
                })
            })
            .unwrap_or(0);
        self.selection.set_selected(selected);
        self.list_view
            .scroll_to(selected, gtk::ListScrollFlags::NONE, None);
    }

    fn selected_doc_id(&self) -> Option<String> {
        if !self.user_selected_override.get() {
            return None;
        }
        self.selection
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string().to_string())
    }
}

/// Cached daemon Status sample for the zero-hit path: when it was
/// fetched and what it said (`None` payload = fetch failed).
type IndexStatusSnapshot = (Instant, Option<crate::ipc::DaemonStatusSnapshot>);

/// The empty-state semantic note (F6): shown when the operator has
/// `[semantic] enabled = true` but the worker is not `Ready`, so a
/// zero-hit result is honestly labelled as degraded rather than
/// authoritative.
fn semantic_down_note(semantic: &Option<(bool, String, bool)>) -> Option<String> {
    match semantic {
        Some((true, state, false)) => Some(format!("Semantic search unavailable ({state})")),
        _ => None,
    }
}

type PendingEmptyStatus = std::rc::Rc<std::cell::RefCell<Option<(u64, String)>>>;

/// Decide the status-bar presentation for a genuine zero-hit Final.
///
/// During the minutes-long first index (and any full reindex) the
/// definitive "No results" is a lie — the documents just are not in
/// the index yet. For non-claimed queries, ask the daemon once
/// whether a reindex is running (sampled off the main thread over a
/// one-shot socket with a 500 ms read bound, cached for ~5 s) and
/// show indexing progress instead of the empty state.
#[allow(clippy::too_many_arguments)]
fn present_zero_hit_status(
    q: &str,
    claimed: bool,
    epoch: u64,
    status: &std::rc::Rc<StatusBar>,
    session_epoch: &Arc<AtomicU64>,
    cache: &std::rc::Rc<std::cell::RefCell<Option<IndexStatusSnapshot>>>,
    fetch_inflight: &PendingEmptyStatus,
    semantic_ui: &SemanticUiState,
    category_label: Option<&'static str>,
) {
    // Claimed queries (shell `>`, calculator `=`) are answered by
    // their plugin, not the index — a reindex is irrelevant to them.
    if claimed {
        status.show_empty();
        return;
    }

    // R5: a category-constrained zero-hit names the filter so the
    // void is explained. The indexing/semantic upgrades below are
    // skipped — the constraint, not index freshness, is the headline.
    if let Some(label) = category_label {
        status.show_empty_filtered(label);
        return;
    }

    const INDEX_STATUS_TTL: Duration = Duration::from_secs(5);
    let cached = cache
        .borrow()
        .as_ref()
        .and_then(|(at, st)| (at.elapsed() < INDEX_STATUS_TTL).then_some(st.clone()));
    if let Some(st) = cached {
        show_empty_status(status, q, st.as_ref());
        return;
    }

    // Show the empty state immediately; upgrade to the
    // indexing state (or annotate semantic degradation) when
    // the daemon replies and the session hasn't moved on.
    status.show_empty();
    if fetch_inflight
        .replace(Some((epoch, q.to_owned())))
        .is_some()
    {
        return;
    }
    let (tx, rx) = async_channel::bounded::<Option<crate::ipc::DaemonStatusSnapshot>>(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(crate::ipc::request_daemon_status());
    });
    let cache = std::rc::Rc::clone(cache);
    let fetch_inflight = std::rc::Rc::clone(fetch_inflight);
    let status = std::rc::Rc::clone(status);
    let session_epoch = Arc::clone(session_epoch);
    let semantic_ui = std::rc::Rc::clone(semantic_ui);
    glib::spawn_future_local(async move {
        let st = rx.recv().await.ok().flatten();
        let Some((epoch, q)) = fetch_inflight.take() else {
            return;
        };
        *cache.borrow_mut() = Some((Instant::now(), st.clone()));
        if let Some(st) = &st {
            // Keep the settings menu's semantic label fresh.
            *semantic_ui.borrow_mut() = st.semantic.clone();
        }
        if epoch != session_epoch.load(Ordering::SeqCst) {
            return;
        }
        show_empty_status(&status, &q, st.as_ref());
    });
}

fn show_empty_status(
    status: &StatusBar,
    q: &str,
    snapshot: Option<&crate::ipc::DaemonStatusSnapshot>,
) {
    match snapshot {
        Some(st) if st.reindex_in_progress => status.show_indexing(st.indexed_docs),
        _ => {
            // Append the semantic-degraded note when the worker is configured but down.
            let note = snapshot.and_then(|s| semantic_down_note(&s.semantic));
            status.show_empty_with_note(Some(q), note.as_deref());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn install_entry_handler(
    entry: &gtk::Entry,
    ipc: IpcClient,
    model: gtk::StringList,
    selection: gtk::SingleSelection,
    chips_container: gtk::Box,
    scrolled: gtk::ScrolledWindow,
    status: std::rc::Rc<StatusBar>,
    last_query: std::rc::Rc<std::cell::RefCell<String>>,
    pending_debounce: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    session_epoch: Arc<AtomicU64>,
    user_selected_override: std::rc::Rc<std::cell::Cell<bool>>,
    controller: std::rc::Rc<LauncherController>,
    loading_timer: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    claimed_prefixes: std::rc::Rc<Vec<String>>,
    max_results: u32,
    on_empty_query: std::rc::Rc<dyn Fn()>,
    current_category: CategoryFilter,
    history_mode: std::rc::Rc<std::cell::Cell<bool>>,
    last_requested_limit: std::rc::Rc<std::cell::Cell<u32>>,
) {
    tracing::info!("gui: install_entry_handler called, registering connect_changed");
    entry.connect_changed(move |e| {
        // K9: any text change ends history-list modality.
        history_mode.set(false);
        let text = e.text().to_string();

        if let Some(id) = pending_debounce.borrow_mut().take() {
            id.remove();
        }

        if text.is_empty() {
            // Bump the session epoch so any in-flight IPC reply
            // for the just-erased query lands in a stale epoch
            // and gets dropped by the response poller. Without
            // this, two regressions reappear the moment the
            // user clears the query via Backspace:
            //
            //   * stale hits from the previous non-empty query
            //     arrive after the clear, the poller runs the
            //     `hits_snapshot.is_empty()` check against the
            //     new empty state, falls through to the else-
            //     branch, and repopulates the list with random-
            //     looking rows (they are the old query's hits).
            //   * last_query still carries the prior text, so
            //     the poller's `q.is_empty()` check goes false
            //     and it pops `status.show_empty("firefox")`
            //     below the entry — that status bar is the
            //     phantom bottom margin that grew after each
            //     clear cycle.
            //
            // Clearing last_query + bumping epoch + dropping
            // the cached hits is exactly the subset of
            // scrub_ui() that matters here; the rest (entry,
            // chips, categories) we deliberately do NOT touch:
            // the user controls the entry via Backspace itself,
            // and the category filter staying on the user's
            // last choice across clears matches the current UX
            // contract for this bug fix.
            session_epoch.fetch_add(1, Ordering::SeqCst);
            if let Some(id) = pending_debounce.borrow_mut().take() {
                id.remove();
            }
            if let Some(id) = loading_timer.borrow_mut().take() {
                id.remove();
            }
            controller.activation.mark_current();
            controller.enable_results();
            last_query.borrow_mut().clear();
            clear_cached_hits();
            // Stale IPC events with epoch < session_epoch are dropped
            // by install_response_handler (push-based, no shared
            // mutex to drain).

            selection.set_autoselect(false);
            model.splice(0, model.n_items(), &[]);
            selection.set_selected(gtk::INVALID_LIST_POSITION);
            selection.set_autoselect(true);
            user_selected_override.set(false);
            chips_container.set_visible(false);
            scrolled.set_visible(false);
            scrolled.set_vexpand(false);
            status.hide();
            // O4: a cleared query returns to the idle state, which
            // now offers the frecency "Recent" section (epoch-guarded
            // inside; a keystroke supersedes the fetch).
            on_empty_query();
            return;
        }

        // Fresh keystroke => fresh ranking, row 0 wins. Clear the
        // override so the poller snaps to row 0 on this response.
        user_selected_override.set(false);

        // Bump session epoch on every non-empty keystroke (not just
        // empty). Without this, in-flight IPC replies for the
        // PREVIOUS query land in the shared `ipc.responses` mutex
        // with a matching epoch and the poller renders them as if
        // they were results for the CURRENT query — visible as
        // "type AQL-HSSA, backspace to AQ, see AQL-HSSA results
        // back in the list". Bumping here invalidates every
        // outstanding chunk: the IPC reader breaks its read loop
        // (ipc.rs epoch_at_send check) and any chunk that did
        // commit before the bump gets dropped on epoch mismatch
        // (ipc.rs resp_epoch check).
        //
        // Also drain the shared response slots so the poller does
        // not pick up stale leftovers between the bump and the
        // next chunk arrival.
        let epoch = session_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        controller.begin_search(epoch);
        // Stale IPC events with epoch < session_epoch are dropped
        // by install_response_handler (push-based, no shared
        // mutex to drain).

        chips_container.set_visible(true);

        let ipc = ipc.clone();
        let status_for_debounce = std::rc::Rc::clone(&status);
        let q = text.clone();
        let last_q = std::rc::Rc::clone(&last_query);
        let pending_self = std::rc::Rc::clone(&pending_debounce);
        let epoch = Arc::clone(&session_epoch);
        let prefixes_for_debounce = std::rc::Rc::clone(&claimed_prefixes);
        let loading_timer_for_debounce = std::rc::Rc::clone(&loading_timer);
        let category_for_debounce = std::rc::Rc::clone(&current_category);
        let limit_for_debounce = std::rc::Rc::clone(&last_requested_limit);
        // 30 ms keystroke debounce. A6 (8a309de) introduced
        // cooperative cancellation in the daemon's collector, so
        // superseded queries are aborted server-side and the GUI
        // no longer needs the 80 ms guard that previously absorbed
        // bursts. The 30 ms residual is a single-frame-budget
        // safety margin so we don't fire a fresh IPC round-trip on
        // every individual keystroke during rapid typing.
        let id = glib::timeout_add_local_once(Duration::from_millis(30), move || {
            *last_q.borrow_mut() = q.clone();
            let epoch_snapshot = epoch.load(Ordering::SeqCst);

            // Skip "Searching…" spinner for queries claimed by an
            // instant plugin (shell `>`, calculator `=`). These
            // respond in <10ms so the spinner would only flash.
            // Claimed prefixes are fetched from the daemon on
            // startup, so no plugin-specific strings live in GUI code.
            let trimmed = q.trim_start();
            let is_claimed = prefixes_for_debounce
                .iter()
                .any(|p| trimmed.starts_with(p.as_str()));
            // Delayed spinner: cancel whatever the previous keystroke
            // armed, then re-arm. The spinner only appears if this
            // search is still unanswered after 120 ms — warm queries
            // Final in ~20 ms, so they never flash the launcher's
            // bottom edge. The Final handler cancels the pending
            // timer (as do the empty-query and transport-error
            // paths).
            if let Some(id) = loading_timer_for_debounce.borrow_mut().take() {
                id.remove();
            }
            if !is_claimed {
                let timer_slot = std::rc::Rc::clone(&loading_timer_for_debounce);
                let timer_id =
                    glib::timeout_add_local_once(Duration::from_millis(120), move || {
                        *timer_slot.borrow_mut() = None;
                        if epoch.load(Ordering::SeqCst) == epoch_snapshot {
                            status_for_debounce.show_loading();
                        }
                    });
                *loading_timer_for_debounce.borrow_mut() = Some(timer_id);
            }
            // R7: each keystroke resets the page size; only the
            // "Show more results" action raises it.
            limit_for_debounce.set(max_results);
            // R5: keep the active chip constraint on the wire so the
            // daemon filters pre-limit.
            let _ =
                ipc.request_tx
                    .send((q, max_results, epoch_snapshot, category_for_debounce.get()));
            *pending_self.borrow_mut() = None;
        });
        *pending_debounce.borrow_mut() = Some(id);
    });
}

/// Human word for a category in the R5 filtered-empty message
/// ("No mail results for …").
fn category_chip_label(cat: Category) -> &'static str {
    match cat {
        Category::App => "app",
        Category::File => "file",
        Category::Mail => "mail",
        Category::Attachment => "attachment",
        Category::Calculator => "calculator",
        Category::Shell => "shell",
    }
}

pub(crate) struct CategoryChips {
    pub(crate) container: gtk::Box,
    pub(crate) buttons: [gtk::ToggleButton; 5],
}

impl CategoryChips {
    pub(crate) fn wire_toggle<F>(&self, on_change: F)
    where
        F: Fn() + 'static + Clone,
    {
        for button in &self.buttons {
            let cb = on_change.clone();
            button.connect_toggled(move |_| {
                cb();
            });
        }
    }

    pub(crate) fn activate_index(&self, index: usize) {
        if let Some(btn) = self.buttons.get(index) {
            btn.set_active(true);
        }
    }
}

fn build_category_chips(
    current: &CategoryFilter,
    keybindings: &lixun_config::Keybindings,
) -> CategoryChips {
    let container = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    container.set_widget_name("lixun-chips");
    container.set_margin_top(4);
    container.set_margin_bottom(2);
    add_css_class(&container, "lixun-chips");

    let labels = [
        ("All", None),
        ("Apps", Some(Category::App)),
        ("Files", Some(Category::File)),
        ("Mail", Some(Category::Mail)),
        ("Attachments", Some(Category::Attachment)),
    ];

    // Tooltip shows each chip's *resolved* accelerator — read from the
    // parsed keybindings, never hardcoded, so user rebinds stay truthful.
    let accels = [
        keybindings.filter_all.as_str(),
        keybindings.filter_apps.as_str(),
        keybindings.filter_files.as_str(),
        keybindings.filter_mail.as_str(),
        keybindings.filter_attachments.as_str(),
    ];

    let mut buttons: Vec<gtk::ToggleButton> = Vec::with_capacity(5);
    let group_anchor: Option<gtk::ToggleButton> = None;
    let mut group_anchor = group_anchor;

    for ((label, _cat), accel) in labels.iter().zip(accels) {
        let b = gtk::ToggleButton::with_label(label);
        add_css_class(&b, "lixun-chip");
        if let Some((key, mods)) = gtk::accelerator_parse(accel) {
            b.set_tooltip_text(Some(&gtk::accelerator_get_label(key, mods)));
        }
        if let Some(anchor) = group_anchor.as_ref() {
            b.set_group(Some(anchor));
        } else {
            group_anchor = Some(b.clone());
        }
        container.append(&b);
        buttons.push(b);
    }

    buttons[0].set_active(true);

    for (button, (_, cat)) in buttons.iter().zip(labels.iter()) {
        let current_clone = std::rc::Rc::clone(current);
        let cat = *cat;
        button.connect_toggled(move |b| {
            if b.is_active() {
                current_clone.set(cat);
            }
        });
    }

    let buttons_arr: [gtk::ToggleButton; 5] = buttons
        .try_into()
        .expect("exactly 5 chip buttons constructed");

    CategoryChips {
        container,
        buttons: buttons_arr,
    }
}

fn install_theme_watcher(
    display: &gtk::gdk::Display,
    gui: &lixun_config::GuiConfig,
    blur: crate::kde_blur::BlurController,
) {
    let style_manager = crate::style_manager::StyleManager::install(
        display,
        gui.theme.as_deref(),
        gui.matugen.enabled,
        gui.matugen.colors_path.clone(),
        gui.opacity,
    );

    // Spawn the live-reload pipeline: a notify watcher posts
    // ConfigChanged / UserCssChanged / ThemeCssChanged events to a
    // glib-friendly async_channel. The pump below reapplies the
    // appropriate provider (or toggles the blur controller) on the
    // GTK main thread. When the active theme path changes the
    // watcher is rebuilt so the new theme directory is observed.
    let config_path = dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("lixun/config.toml");
    let (style_tx, style_rx) = async_channel::unbounded::<crate::style_watcher::StyleEvent>();
    let initial_theme_css = style_manager.resolver.active_css_path(gui.theme.as_deref());
    let initial_colors_css = gui.matugen.colors_path.clone();
    let initial_watcher = crate::style_watcher::spawn(
        config_path.clone(),
        style_manager.resolver.user_override(),
        initial_colors_css.clone(),
        initial_theme_css.clone(),
        style_tx.clone(),
    );
    match initial_watcher {
        Ok(watcher) => {
            let mut current_theme_css = initial_theme_css;
            let mut current_colors_css = initial_colors_css;
            let mut current_watcher = watcher;
            let style_manager = style_manager;
            let blur = blur;
            let style_tx_pump = style_tx.clone();
            let config_path_pump = config_path.clone();
            glib::MainContext::default().spawn_local(async move {
                while let Ok(event) = style_rx.recv().await {
                    use crate::style_watcher::StyleEvent;
                    match event {
                        StyleEvent::ConfigChanged => match lixun_config::Config::load() {
                            Ok(cfg) => {
                                let theme = cfg.gui.theme.as_deref();
                                style_manager.apply_theme(theme);
                                style_manager.set_surface_opacity(cfg.gui.opacity);
                                blur.set_mode(cfg.gui.blur);
                                let new_theme_css = style_manager.resolver.active_css_path(theme);
                                let new_colors_css = cfg.gui.matugen.colors_path.clone();
                                if new_theme_css != current_theme_css
                                    || new_colors_css != current_colors_css
                                {
                                    match crate::style_watcher::spawn(
                                        config_path_pump.clone(),
                                        style_manager.resolver.user_override(),
                                        new_colors_css.clone(),
                                        new_theme_css.clone(),
                                        style_tx_pump.clone(),
                                    ) {
                                        Ok(w) => {
                                            current_watcher = w;
                                            current_theme_css = new_theme_css;
                                            current_colors_css = new_colors_css;
                                        }
                                        Err(e) => tracing::warn!(
                                            error = %e,
                                            "failed to rebuild style watcher after path change",
                                        ),
                                    }
                                }
                            }
                            Err(e) => tracing::warn!(
                                error = %e,
                                "failed to reload config after change",
                            ),
                        },
                        StyleEvent::ColorsCssChanged => {
                            style_manager.reload_colors_css();
                        }
                        StyleEvent::ThemeCssChanged => {
                            // Reload the active theme by re-resolving from current config.
                            if let Ok(cfg) = lixun_config::Config::load() {
                                style_manager.apply_theme(cfg.gui.theme.as_deref());
                            }
                        }
                        StyleEvent::UserCssChanged => {
                            style_manager.reload_user_css();
                        }
                    }
                }
                // Receiver closed: drop the watcher explicitly so the
                // backing notify thread tears down before this task ends.
                drop(current_watcher);
            });
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to start style watcher; live reload disabled");
            // Without a watcher the StyleManager and BlurController still
            // need to stay alive for the lifetime of the window. Leak them
            // into the application's MainContext by holding them in a
            // never-completing task.
            let style_manager = style_manager;
            let blur = blur;
            glib::MainContext::default().spawn_local(async move {
                std::future::pending::<()>().await;
                drop(style_manager);
                drop(blur);
            });
        }
    }
}

fn install_scheme_icons(
    window: &gtk::ApplicationWindow,
    entry: &gtk::Entry,
    initial_scheme_is_light: bool,
    color_scheme_rx: async_channel::Receiver<crate::color_scheme::ColorScheme>,
) {
    let logo_light = gtk::gdk::Texture::from_bytes(&glib::Bytes::from_static(LOGO_LIGHT_SVG))
        .inspect_err(|e| tracing::warn!("failed to decode embedded light logo: {}", e))
        .ok();
    let logo_dark = gtk::gdk::Texture::from_bytes(&glib::Bytes::from_static(LOGO_DARK_SVG))
        .inspect_err(|e| tracing::warn!("failed to decode embedded dark logo: {}", e))
        .ok();
    let initial_logo = if initial_scheme_is_light {
        &logo_dark
    } else {
        &logo_light
    };
    if let Some(icon) = initial_logo {
        entry.set_icon_from_paintable(gtk::EntryIconPosition::Primary, Some(icon));
        entry.set_icon_activatable(gtk::EntryIconPosition::Primary, true);
    }

    // Track live scheme changes: skin class on the window, matching
    // logo variant on the entry (light logo on the dark skin and
    // vice versa).
    {
        let window_for_scheme = window.clone();
        let entry_for_scheme = entry.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Ok(scheme) = color_scheme_rx.recv().await {
                if scheme.is_light() {
                    window_for_scheme.add_css_class("lixun-light");
                    if let Some(logo) = logo_dark.as_ref() {
                        entry_for_scheme
                            .set_icon_from_paintable(gtk::EntryIconPosition::Primary, Some(logo));
                    }
                } else {
                    window_for_scheme.remove_css_class("lixun-light");
                    if let Some(logo) = logo_light.as_ref() {
                        entry_for_scheme
                            .set_icon_from_paintable(gtk::EntryIconPosition::Primary, Some(logo));
                    }
                }
            }
        });
    }
}

fn fetch_startup_status(semantic_ui: SemanticUiState, status_for_startup: std::rc::Rc<StatusBar>) {
    crate::ipc::fetch_daemon_status_async(move |snap| {
        if let Some(snap) = snap {
            *semantic_ui.borrow_mut() = snap.semantic.clone();
            if let Some(err) = snap.config_error {
                status_for_startup
                    .show_error(&format!("Config error \u{2014} using defaults: {err}"));
            }
        }
    });
}

fn install_rotating_hints(
    entry: &gtk::Entry,
    claimed_prefixes: &[String],
    keys: &lixun_config::Keybindings,
) {
    let hints = build_placeholder_hints(claimed_prefixes, keys);
    let entry_for_hints = entry.clone();
    let idx = std::rc::Rc::new(std::cell::Cell::new(0usize));
    glib::timeout_add_seconds_local(4, move || {
        if entry_for_hints.text().is_empty() {
            idx.set((idx.get() + 1) % hints.len());
            entry_for_hints.set_placeholder_text(Some(&hints[idx.get()]));
        }
        glib::ControlFlow::Continue
    });
}

fn announce_selection(selection: &gtk::SingleSelection, list_view: &gtk::ListView) {
    let announce_debounce: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let list_view_for_announce = list_view.clone();
    selection.connect_selected_notify(move |sel| {
        let idx = sel.selected();
        if idx == gtk::INVALID_LIST_POSITION {
            return;
        }
        let Some(doc_id) = sel
            .item(idx)
            .and_then(|o| o.downcast::<gtk::StringObject>().ok())
            .map(|s| s.string().to_string())
        else {
            return;
        };
        if let Some(id) = announce_debounce.borrow_mut().take() {
            id.remove();
        }
        let list_view = list_view_for_announce.clone();
        let slot = std::rc::Rc::clone(&announce_debounce);
        let id = glib::timeout_add_local_once(Duration::from_millis(150), move || {
            *slot.borrow_mut() = None;
            crate::factory::with_cached_hits(|hits| {
                if let Some(hit) = hits.get(&doc_id) {
                    gtk::prelude::AccessibleExt::announce(
                        &list_view,
                        &hit.title,
                        gtk::AccessibleAnnouncementPriority::Medium,
                    );
                }
            });
        });
        *announce_debounce.borrow_mut() = Some(id);
    });
}

fn follow_preview_selection(
    selection: &gtk::SingleSelection,
    window: &gtk::ApplicationWindow,
    controller_for_sel: std::rc::Rc<LauncherController>,
) {
    let window_for_sel = window.clone();
    selection.connect_selected_notify(move |sel| {
        if !controller_for_sel.preview_mode_active() {
            return;
        }
        let idx = sel.selected();
        if idx == gtk::INVALID_LIST_POSITION {
            return;
        }
        let Some(obj) = sel.item(idx) else { return };
        let Some(str_obj) = obj.downcast_ref::<gtk::StringObject>() else {
            return;
        };
        let doc_id = str_obj.string().to_string();

        controller_for_sel.cancel_preview_debounce();
        let controller_inner = std::rc::Rc::clone(&controller_for_sel);
        let window_inner = window_for_sel.clone();
        let id = glib::timeout_add_local_once(Duration::from_millis(50), move || {
            *controller_inner.preview_debounce.borrow_mut() = None;
            if !controller_inner.preview_mode_active() || !controller_inner.rows_current() {
                return;
            }
            let monitor = crate::ipc::current_monitor_connector(&window_inner);
            crate::factory::with_cached_hits(|hits| {
                if let Some(hit) = hits.get(&doc_id) {
                    crate::ipc::send_preview_request(
                        hit,
                        monitor.clone(),
                        &controller_inner.entry.text(),
                    );
                }
            });
            // Keep keyboard focus in the search entry so the
            // next arrow press is delivered to the launcher,
            // not stolen by the preview surface the compositor
            // may have just focused.
            controller_inner.entry.grab_focus();
        });
        *controller_for_sel.preview_debounce.borrow_mut() = Some(id);
    });
}

fn toggle_semantic(doc: &mut toml_edit::DocumentMut) -> Result<()> {
    use toml_edit::{Formatted, Item, Table, Value};
    let section = doc
        .entry("semantic")
        .or_insert_with(|| Item::Table(Table::new()));
    let table = section
        .as_table_like_mut()
        .ok_or_else(|| anyhow::anyhow!("Expected [semantic] to be a table"))?;
    if let Some(item) = table.get_mut("enabled") {
        let Some(Value::Boolean(old)) = item.as_value_mut() else {
            anyhow::bail!("Expected semantic.enabled to be true or false");
        };
        let mut new = Formatted::new(!*old.value());
        *new.decor_mut() = old.decor().clone();
        *old = new;
    } else {
        table.insert("enabled", toml_edit::value(true));
    }
    Ok(())
}

fn install_settings_actions(
    app: &gtk::Application,
    status_bar: &std::rc::Rc<StatusBar>,
    ocr_current: bool,
) {
    let relaunch_action = gio::SimpleAction::new("relaunch", None);
    relaunch_action.connect_activate(move |_, _| {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", "lixund.service"])
            .spawn();
    });
    app.add_action(&relaunch_action);

    let toggle_semantic_action = gio::SimpleAction::new("toggle-semantic", None);
    let status_for_semantic = std::rc::Rc::clone(status_bar);
    toggle_semantic_action.connect_activate(move |_, _| {
        let Some(mut doc) = load_config_document(&status_for_semantic) else {
            return;
        };
        if let Err(e) = toggle_semantic(&mut doc) {
            status_for_semantic.show_error(&e.to_string());
            return;
        }
        if !write_config_document(&doc, &status_for_semantic) {
            return;
        }

        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", "lixund.service"])
            .spawn();
    });
    app.add_action(&toggle_semantic_action);

    let toggle_ocr_action = gio::SimpleAction::new("toggle-ocr", None);
    let status_for_ocr = std::rc::Rc::clone(status_bar);
    toggle_ocr_action.connect_activate(move |_, _| {
        let Some(mut doc) = load_config_document(&status_for_ocr) else {
            return;
        };
        if let Some(ocr_table) = doc.get_mut("ocr").and_then(|v| v.as_table_mut()) {
            ocr_table.insert("enabled", toml_edit::value(!ocr_current));
        } else {
            let mut table = toml_edit::Table::new();
            table.insert("enabled", toml_edit::value(!ocr_current));
            doc.insert("ocr", toml_edit::Item::Table(table));
        }
        if !write_config_document(&doc, &status_for_ocr) {
            return;
        }

        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", "lixund.service"])
            .spawn();
    });
    app.add_action(&toggle_ocr_action);

    let open_config_action = gio::SimpleAction::new("open-config", None);
    open_config_action.connect_activate(move |_, _| {
        let config_path = user_config_path();
        // xdg-utils' xdg-open rejects any argv that begins with '-' including
        // the conventional GNU end-of-options separator. See the docstring on
        // crates/lixun-gui/src/actions.rs::xdg_open_command for the protocol
        // detail. Pass the target path directly.
        let _ = std::process::Command::new("xdg-open")
            .arg(&config_path)
            .spawn();
    });
    app.add_action(&open_config_action);
}

fn install_focus_controller(
    window: &gtk::ApplicationWindow,
    entry: &gtk::Entry,
    controller_for_leave: std::rc::Rc<LauncherController>,
    just_showed_for_leave: std::rc::Rc<std::cell::Cell<Instant>>,
    popover_open_for_leave: std::rc::Rc<std::cell::Cell<u32>>,
) {
    let focus_ctrl = gtk::EventControllerFocus::new();
    let entry_for_focus_enter = entry.clone();
    focus_ctrl.connect_enter(move |_| {
        tracing::info!("gui: focus_ctrl ENTER, calling entry.grab_focus()");
        entry_for_focus_enter.grab_focus();
    });
    focus_ctrl.connect_leave(move |focus| {
        tracing::info!("gui: focus_ctrl LEAVE fired, just_showed_until check");
        if Instant::now() < just_showed_for_leave.get() {
            tracing::info!("gui: spurious leave during show transition, ignored");
            return;
        }
        // K11: an open row popover (context menu / Get Info) with the
        // default autohide takes an xdg_popup grab — keyboard focus
        // moves to the popup surface and this leave fires. Hiding
        // here would unmap the launcher and kill the popover with it
        // (the trap that bit the ?/F1 overlay). Gate on the mapped-
        // popover counter, mirroring the preview_mode gate below;
        // both mouse- and keyboard-opened popovers pass through the
        // same map/unmap counting.
        if popover_open_for_leave.get() > 0 {
            tracing::info!("gui: focus_ctrl LEAVE with row popover open → ignored");
            return;
        }
        // While the preview window is open, the compositor will hand
        // keyboard focus to it (the preview is now a regular
        // xdg-toplevel, not a layer-shell surface, so it can take
        // focus). That LEAVE event is expected and benign — the
        // launcher must stay visible so the user can keep navigating
        // results and see the preview update live. Preview dismissal
        // is driven exclusively by explicit user input handled in
        // keymap.rs (Space / Escape) and by the preview window's own
        // close controllers (X button, launch action). Auto-closing
        // here would defeat the "launcher + preview side-by-side"
        // workflow.
        if controller_for_leave.preview_mode_active() {
            tracing::info!(
                "gui: focus_ctrl LEAVE in preview mode → ignored (preview drives dismissal)"
            );
            return;
        }
        // On Wayland a click on the entry icon can briefly move focus
        // before GTK reports the menu opening. Let that event finish
        // before dismissing the launcher and clearing a private session.
        let focus = focus.clone();
        let controller = controller_for_leave.clone();
        let popovers = popover_open_for_leave.clone();
        glib::idle_add_local_once(move || {
            if !focus.contains_focus()
                && popovers.get() == 0
                && !controller.preview_mode_active()
                && controller.is_visible()
                && Instant::now() >= controller.just_showed_until.get()
            {
                controller.hide();
            }
        });
    });
    window.add_controller(focus_ctrl);
}

fn install_show_more_action(app: &gtk::Application, controller: std::rc::Rc<LauncherController>) {
    let more_action = gio::SimpleAction::new("show-more-results", None);
    more_action.connect_activate(move |_, _| {
        if controller.rows_current() && !controller.entry.text().is_empty() {
            controller.repeat_search(controller.max_results.saturating_mul(4).min(1000));
        }
    });
    app.add_action(&more_action);
}

fn install_settings_menu_gestures(
    entry: &gtk::Entry,
    semantic_ui: &SemanticUiState,
    semantic_configured: bool,
    ocr_enabled: bool,
    open: std::rc::Rc<std::cell::Cell<u32>>,
) {
    let entry_for_menu = entry.clone();
    let semantic_ui_for_gesture = std::rc::Rc::clone(semantic_ui);
    let gesture = gtk::GestureClick::new();
    let open_for_gesture = open.clone();
    gesture.set_button(3);
    gesture.connect_pressed(move |_gesture, _n_press, x, _y| {
        if x < 60.0 {
            popup_settings_menu(
                &entry_for_menu,
                &semantic_ui_for_gesture,
                semantic_configured,
                ocr_enabled,
                open_for_gesture.clone(),
            );
        }
    });
    entry.add_controller(gesture);

    let semantic_ui_for_icon = std::rc::Rc::clone(semantic_ui);
    entry.connect_icon_press(move |entry, pos| {
        if pos == gtk::EntryIconPosition::Primary {
            popup_settings_menu(
                entry,
                &semantic_ui_for_icon,
                semantic_configured,
                ocr_enabled,
                open.clone(),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_core::{Action, Category, DocId};

    fn mk_hit(id: &str, title: &str) -> Hit {
        Hit {
            id: DocId(id.into()),
            category: Category::App,
            title: title.into(),
            subtitle: String::new(),
            icon_name: None,
            kind_label: None,
            score: 0.0,
            action: Action::Launch {
                exec: vec!["true".into()],
                terminal: false,
                desktop_id: None,
                desktop_file: None,
                working_dir: None,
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
    fn controls_remain_visible_in_every_category() {
        let mut rows = crate::factory::synthetic_history_hits(&["example".into()]);
        rows.push(crate::factory::synthetic_more_results_hit("example", 4));
        rows.push(crate::factory::layout_retry_hit("example".into(), None));
        let ids: Vec<_> = rows.iter().map(|h| h.id.0.clone()).collect();
        rows.push(mk_hit("local", "Example"));
        crate::factory::cache_hits(rows);
        for category in [
            Category::File,
            Category::Mail,
            Category::Attachment,
            Category::App,
        ] {
            assert!(ids.iter().all(|id| category_matches(id, category)));
            assert_eq!(
                category_matches("local", category),
                category == Category::App
            );
        }
        clear_cached_hits();
    }

    #[test]
    fn hints_follow_focus_bindings_and_the_selected_hit() {
        crate::test_gtk::run_gtk(|| {
            let keys = lixun_config::Config::default().keybindings;
            let mut hit = mk_hit("item", "Sample");
            let entry = gtk::Entry::new().upcast::<gtk::Widget>();
            let list = gtk::ListView::builder().build().upcast::<gtk::Widget>();
            for (focus, binding) in [(&entry, &keys.quick_look_alt), (&list, &keys.quick_look)] {
                let hints = result_hints(&keys, Some(focus), Some(&hit));
                assert!(hints.contains(&format!("{} Preview", accel_display(binding))));
                assert!(hints.contains("F1 Shortcuts"));
                assert!(!hints.contains(&accel_display(&keys.secondary_action)));
            }
            hit.secondary_action = Some(Box::new(Action::ReplaceQuery { q: "sample".into() }));
            hit.row_menu.items.push(lixun_core::RowMenuItem {
                label: "Continue editing".into(),
                verb: lixun_core::RowMenuVerb::Secondary,
                visibility: Default::default(),
            });
            assert!(result_hints(&keys, Some(&entry), Some(&hit)).contains("Continue editing"));
            let chip = gtk::ToggleButton::new();
            assert_eq!(
                result_hints(&keys, Some(chip.upcast_ref()), Some(&hit)),
                "F1 Shortcuts"
            );
        });
    }

    #[test]
    fn toggling_semantic_preserves_models_and_comments() {
        for raw in [
            "[semantic] # models\ntext_model = 'custom'\n# preference\nenabled  =  false # keep\nimage_model = 'custom-image'\n",
            "semantic = { enabled = false, text_model = 'custom' } # inline\n",
            "semantic.enabled = false # dotted\nsemantic.text_model = 'custom'\n",
        ] {
            let mut doc = raw.parse::<toml_edit::DocumentMut>().unwrap();
            super::toggle_semantic(&mut doc).unwrap();
            assert_eq!(doc.to_string(), raw.replace("false", "true"));
            super::toggle_semantic(&mut doc).unwrap();
            assert_eq!(doc.to_string(), raw);
        }
        let mut doc = "[semantic]\ntext_model = 'custom'\n".parse().unwrap();
        super::toggle_semantic(&mut doc).unwrap();
        assert_eq!(doc["semantic"]["enabled"].as_bool(), Some(true));
        assert_eq!(doc["semantic"]["text_model"].as_str(), Some("custom"));
    }

    #[test]
    fn response_routing_renders_hero() {
        let hits = vec![
            mk_hit("app:editor-a", "Editor A"),
            mk_hit("app:browser-b", "Browser B"),
            mk_hit("app:mailer-c", "Mailer C"),
        ];
        let top = DocId("app:editor-a".into());
        let plan = compute_render_plan(&hits, Some(&top));
        assert_eq!(plan.top_hit_index, Some(0));
        assert_eq!(plan.hits.len(), 3);
        assert_eq!(plan.hits[0].id.0, "app:editor-a");
        assert_eq!(plan.hits[1].id.0, "app:browser-b");
        assert_eq!(plan.hits[2].id.0, "app:mailer-c");
    }

    #[test]
    fn hero_hidden_without_top_hit() {
        let hits = vec![mk_hit("app:a", "A"), mk_hit("app:b", "B")];
        let plan = compute_render_plan(&hits, None);
        assert!(plan.top_hit_index.is_none());
        assert_eq!(plan.hits.len(), 2);
        assert_eq!(plan.hits[0].id.0, "app:a");
        assert_eq!(plan.hits[1].id.0, "app:b");
    }

    #[test]
    fn fast_enter_waits_for_its_final_once() {
        let activation = ResultActivation::default();
        activation.begin(1);
        activation.defer_primary();
        activation.defer_primary();
        activation.present_initial(1);
        assert!(!activation.current());
        assert!(activation.finish(1));
        assert!(activation.current());
        assert!(!activation.finish(1));
    }

    #[test]
    fn changes_dismissal_and_failure_cancel_fast_enter() {
        let activation = ResultActivation::default();
        activation.begin(1);
        activation.defer_primary();
        activation.begin(2);
        assert!(!activation.finish(1));
        assert!(!activation.current());
        assert!(!activation.finish(2));

        activation.begin(3);
        activation.defer_primary();
        activation.cancel_deferred();
        assert!(!activation.finish(3));

        activation.begin(4);
        activation.defer_primary();
        activation.invalidate();
        activation.defer_primary();
        assert!(!activation.finish(4));
        assert!(!activation.current());
    }

    #[test]
    fn hiding_preserves_results_and_pending_final_but_cancels_launch() {
        let epoch = AtomicU64::new(5);
        let activation = ResultActivation::default();
        activation.begin(5);
        activation.present_initial(5);
        activation.on_hide(&epoch, false);
        assert_eq!(epoch.load(Ordering::SeqCst), 5);
        assert!(activation.current());
        assert!(!activation.finish(5));
        activation.on_hide(&epoch, false);
        assert_eq!(epoch.load(Ordering::SeqCst), 5);
        activation.begin(5);
        activation.defer_primary();
        activation.on_hide(&epoch, false);
        assert!(!activation.finish(5));
        activation.on_hide(&epoch, true);
        assert_eq!(epoch.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn provisional_results_can_be_activated_explicitly() {
        let activation = ResultActivation::default();
        activation.begin(1);
        activation.present_initial(1);
        assert!(activation.current());
        assert!(!activation.finish(1));
    }

    #[test]
    fn deferred_enter_only_opens_local_results() {
        let mut hit = mk_hit("local", "Sample");
        hit.action = Action::OpenFile {
            path: "sample.txt".into(),
        };
        assert!(can_open_on_final(&hit));
        for action in [
            Action::ReplaceQuery { q: "sample".into() },
            Action::OpenUri {
                uri: "https://example.org".into(),
            },
            Action::Exec {
                cmdline: vec!["example".into()],
                working_dir: None,
                terminal: false,
            },
        ] {
            hit.action = action;
            assert!(!can_open_on_final(&hit));
        }
        assert!(!can_open_on_final(
            &crate::factory::synthetic_more_results_hit("sample", 80)
        ));
    }

    #[test]
    fn top_hit_moves_to_front() {
        let hits = vec![
            mk_hit("app:a", "A"),
            mk_hit("app:b", "B"),
            mk_hit("app:c", "C"),
        ];
        let top = DocId("app:b".into());
        let plan = compute_render_plan(&hits, Some(&top));
        assert_eq!(plan.top_hit_index, Some(0));
        let ids: Vec<&str> = plan.hits.iter().map(|h| h.id.0.as_str()).collect();
        assert_eq!(ids, vec!["app:b", "app:a", "app:c"]);
    }

    #[test]
    fn unknown_top_hit_id_degrades_to_no_hero() {
        let hits = vec![mk_hit("app:a", "A"), mk_hit("app:b", "B")];
        let top = DocId("app:missing".into());
        let plan = compute_render_plan(&hits, Some(&top));
        assert!(plan.top_hit_index.is_none());
        assert_eq!(plan.hits.len(), 2);
        assert_eq!(plan.hits[0].id.0, "app:a");
        assert_eq!(plan.hits[1].id.0, "app:b");
    }

    #[test]
    fn empty_hits_with_some_top_hit() {
        let hits: Vec<Hit> = vec![];
        let top = DocId("app:x".into());
        let plan = compute_render_plan(&hits, Some(&top));
        assert!(plan.top_hit_index.is_none());
        assert!(plan.hits.is_empty());
    }

    #[test]
    fn top_hit_already_at_front() {
        let hits = vec![
            mk_hit("app:x", "X"),
            mk_hit("app:y", "Y"),
            mk_hit("app:z", "Z"),
        ];
        let top = DocId("app:x".into());
        let plan = compute_render_plan(&hits, Some(&top));
        assert_eq!(plan.top_hit_index, Some(0));
        let ids: Vec<&str> = plan.hits.iter().map(|h| h.id.0.as_str()).collect();
        assert_eq!(ids, vec!["app:x", "app:y", "app:z"]);
    }

    #[test]
    fn compute_render_plan_is_deterministic() {
        let hits = vec![
            mk_hit("app:a", "A"),
            mk_hit("app:b", "B"),
            mk_hit("app:c", "C"),
        ];
        let top = DocId("app:b".into());
        let p1 = compute_render_plan(&hits, Some(&top));
        let p2 = compute_render_plan(&hits, Some(&top));
        assert_eq!(p1.top_hit_index, p2.top_hit_index);
        let ids1: Vec<&str> = p1.hits.iter().map(|h| h.id.0.as_str()).collect();
        let ids2: Vec<&str> = p2.hits.iter().map(|h| h.id.0.as_str()).collect();
        assert_eq!(ids1, ids2);
    }
}
