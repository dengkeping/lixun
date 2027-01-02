//! Lixun GUI — GTK4 + gtk4-layer-shell launcher window.
//!
//! A standalone binary that connects to the lixund daemon via IPC socket
//! and provides a Spotlight-like search interface.

use anyhow::Result;
use gtk::prelude::*;

mod actions;
mod collections;
mod color_scheme;
mod factory;
mod forget_history;
mod gui_server;
mod icons;
mod ipc;
mod item_panel;
mod kde_blur;
mod keymap;
mod launcher_position;
mod layout_retry;
mod preview_layout;
mod private_session;
mod recovery;
mod related_items;
mod saved_searches;
mod status;
mod style_manager;
mod style_watcher;
#[cfg(test)]
mod test_gtk;
mod theme;
mod window;
mod work_sessions;

pub use factory::update_results;
pub use window::{RenderPlan, compute_render_plan};

/// Run a blocking file operation without holding up the GTK event loop.
async fn run_io<T: Send + 'static>(task: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    gtk::gio::spawn_blocking(task)
        .await
        .map_err(|_| anyhow::anyhow!("File operation interrupted"))?
}

pub fn run() -> Result<()> {
    // RUST_LOG wins; fall back to lixun_gui=info only when env is unset/empty so
    // operators can still raise the level for diagnosis without recompiling.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("lixun_gui=info")),
        )
        .init();

    let repair_service = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--config-repair");
    let app = gtk::Application::builder()
        .application_id(if repair_service {
            "app.lixun.ConfigRepair"
        } else {
            "app.lixun.gui"
        })
        .build();

    app.connect_activate(move |app| {
        if app.has_action("show-launcher") {
            app.activate_action("show-launcher", None);
            return;
        }
        if let Err(e) = recovery::start(app, repair_service) {
            tracing::error!("Failed to build window: {}", e);
        }
    });

    app.run_with_args(&Vec::<String>::new());
    Ok(())
}
