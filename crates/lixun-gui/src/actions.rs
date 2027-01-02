//! User-facing actions: open file, launch app, reveal in file manager,
//! open URI (xdg-open), open embedded payload, copy to clipboard.

use anyhow::Result;
use gio_unix::DesktopAppInfo;
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::prelude::*;
use lixun_core::{Action, Hit};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activation {
    Primary,
    Secondary,
}

/// Every input device activates a result through this path. Only a successful
/// external launch closes the session.
pub(crate) fn activate_hit(
    hit: &Hit,
    which: Activation,
    entry: &gtk::Entry,
    status: &crate::status::StatusBar,
) {
    let action = match which {
        Activation::Primary if crate::factory::is_more_results_doc_id(&hit.id.0) => {
            let _ = entry.activate_action("app.show-more-results", None);
            return;
        }
        Activation::Primary => &hit.action,
        Activation::Secondary => {
            let Some(action) = hit.secondary_action.as_deref() else {
                return;
            };
            action
        }
    };
    let query = crate::private_session::selection_query(entry);
    match dispatch_action(action, entry, status) {
        Ok(true) => {
            if let Some(query) = query {
                crate::ipc::dispatch_click_pair(&hit.id.0, &query);
            }
            let _ = entry.activate_action("app.clear-and-hide-launcher", None);
        }
        Ok(false) => {}
        Err(e) => status.show_error(&format!("Couldn't open “{}”: {e}", hit.title)),
    }
}

fn replace_query(entry: &gtk::Entry, query: &str) {
    entry.set_text(query);
    entry.set_position(-1);
    entry.grab_focus();
}

/// Returns true when an external launch completed the session.
fn dispatch_action(
    action: &Action,
    entry: &gtk::Entry,
    status: &crate::status::StatusBar,
) -> Result<bool> {
    match action {
        Action::ReplaceQuery { q } => {
            replace_query(entry, q);
            return Ok(false);
        }
        Action::ExecCapture {
            cmdline,
            working_dir,
        } => {
            let entry = entry.clone();
            let original_query = entry.text();
            let buffer = entry.buffer();
            run_and_capture_async(cmdline, working_dir.as_deref(), move |output| {
                if entry.is_mapped()
                    && entry.buffer() == buffer
                    && entry.text() == original_query
                    && let Some(output) = output
                {
                    replace_query(&entry, output.trim_end());
                }
            });
            return Ok(false);
        }
        Action::CopyText { text } => {
            entry.clipboard().set_text(text);
            status.show_toast(&format!("Copied: {text}"));
            return Ok(false);
        }
        _ => lixun_preview::launch::launch_action(action)?,
    }
    Ok(true)
}

/// Launch `path` with the application identified by `app_id` (a
/// desktop-file id from the MIME registry). Backs the "Open With"
/// submenu (C1): the id arrives as menu-item data resolved from
/// `gio::AppInfo::all_for_type`, so this stays mime-driven and names
/// no application.
pub(crate) fn launch_with_app_id(app_id: &str, path: &std::path::Path) -> Result<()> {
    let app = DesktopAppInfo::new(app_id)
        .ok_or_else(|| anyhow::anyhow!("application {app_id:?} is no longer installed"))?;
    let file = gio::File::for_path(path);
    app.launch(&[file], None::<&gio::AppLaunchContext>)?;
    Ok(())
}

/// Copy the hit's canonical text (path, URI, or title) to the
/// clipboard and return what was copied so UI callers can surface a
/// confirmation (this module stays UI-free).
pub(crate) fn copy_to_clipboard(hit: &Hit) -> String {
    let text = match &hit.action {
        Action::OpenFile { path } | Action::ShowInFileManager { path } => {
            path.to_string_lossy().to_string()
        }
        Action::OpenUri { uri } => uri.clone(),
        Action::CopyText { text } => text.clone(),
        Action::OpenEmbedded { .. } => hit.title.clone(),
        _ => hit.title.clone(),
    };

    if let Some(display) = gtk::gdk::Display::default() {
        display.clipboard().set_text(&text);
    }

    text
}

/// Run `cmdline` headless and deliver its captured stdout to
/// `on_done` on the GTK main thread. Must be called from the main
/// thread (it arms a `glib::spawn_future_local` future).
///
/// The wait happens on a dedicated worker thread so the GTK main
/// loop never blocks: the previous implementation busy-waited up to
/// 500ms with `thread::sleep` on the main thread, freezing the UI.
/// `on_done` receives `Some(stdout)` on success, `None` on spawn
/// failure, non-zero exit, non-UTF-8 output, or timeout.
pub(crate) fn run_and_capture_async<F>(
    cmdline: &[String],
    working_dir: Option<&std::path::Path>,
    on_done: F,
) where
    F: FnOnce(Option<String>) + 'static,
{
    if cmdline.is_empty() {
        on_done(None);
        return;
    }

    let cmdline = cmdline.to_vec();
    let working_dir = working_dir.map(std::path::Path::to_path_buf);
    let (tx, rx) = async_channel::bounded::<Option<String>>(1);

    std::thread::spawn(move || {
        let result = run_and_capture_blocking(&cmdline, working_dir.as_deref());
        let _ = tx.send_blocking(result);
    });

    glib::spawn_future_local(async move {
        let result = rx.recv().await.unwrap_or(None);
        on_done(result);
    });
}

/// Blocking half of `run_and_capture_async`: spawn, poll with
/// `try_wait`, kill-and-reap on timeout. Runs on a worker thread.
fn run_and_capture_blocking(
    cmdline: &[String],
    working_dir: Option<&std::path::Path>,
) -> Option<String> {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let mut cmd = Command::new(&cmdline[0]);
    cmd.args(&cmdline[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }

    let mut child = cmd.spawn().ok()?;
    let timeout = Duration::from_millis(500);
    let start = std::time::Instant::now();

    loop {
        if start.elapsed() > timeout {
            tracing::warn!("run_and_capture: command timed out after 500ms");
            // Kill and reap synchronously — we own this worker
            // thread, so a blocking wait() is fine and avoids
            // leaving a zombie behind.
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let output = child.wait_with_output().ok()?;
                return String::from_utf8(output.stdout).ok();
            }
            Ok(Some(_)) => {
                tracing::warn!("run_and_capture: command exited with non-zero status");
                return None;
            }
            Ok(None) => continue,
            Err(_) => return None,
        }
    }
}
