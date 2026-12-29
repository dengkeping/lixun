//! Keep configuration repair reachable through the same desktop and IPC entry points.
use crate::{gui_server, window};
use anyhow::Result;
use gtk::prelude::*;
use lixun_config::Config;
use lixun_ipc::gui::{GuiCommand, GuiResponse, gui_socket_path, repair_socket_path};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

pub(crate) fn start(app: &gtk::Application, repair_service: bool) -> Result<()> {
    // A service instance receives its first Show or Toggle after the socket is ready.
    let standalone = std::env::var_os("LIXUN_GUI_SERVICE_SPAWN").is_none();
    let (path, _) = Config::user_config_path();
    let diagnosis = if repair_service {
        Config::read_existing(&path).err()
    } else {
        match Config::load() {
            Ok(config) => return start_launcher(app, config, standalone),
            Err(error) => Some(error),
        }
    };
    let repair = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Repair Lixun configuration")
        .default_width(480)
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.set_margin_start(18);
    body.set_margin_end(18);
    body.set_margin_top(18);
    body.set_margin_bottom(18);
    let filename = gtk::Label::builder()
        .label(path.display().to_string())
        .xalign(0.0)
        .selectable(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    let detail = gtk::Label::builder()
        .label(diagnosis.map_or_else(
            || "Configuration has changed. Check again to resume search.".into(),
            |e| format!("{e:#}"),
        ))
        .xalign(0.0)
        .selectable(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .child(&detail)
        .propagate_natural_height(true)
        .max_content_height(240)
        .build();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let open = gtk::Button::with_label("Open configuration");
    let retry = gtk::Button::with_label("Check again");
    buttons.append(&open);
    buttons.append(&retry);
    body.append(&filename);
    body.append(&scrolled);
    body.append(&buttons);
    repair.set_child(Some(&body));

    let launcher = gtk::FileLauncher::new(Some(&gtk::gio::File::for_path(&path)));
    let note = detail.clone();
    let weak_window = repair.downgrade();
    open.connect_clicked(move |_| {
        let Some(parent) = weak_window.upgrade() else {
            return;
        };
        let note = note.clone();
        let launch = launcher.launch_future(Some(&parent));
        glib::spawn_future_local(async move {
            if let Err(e) = launch.await {
                note.set_label(&format!("Could not open configuration: {e}"));
            }
        });
    });

    let session = Rc::new(RepairSession {
        path,
        standalone,
        repair_service,
        controller: RefCell::new(None),
    });
    session.connect_retry(app, &repair, &retry, detail);
    if standalone {
        repair.present();
    }
    let socket = if repair_service {
        repair_socket_path()
    } else {
        gui_socket_path()
    };
    serve(app, socket, move |cmd| session.dispatch(&repair, cmd))
}

fn start_launcher(app: &gtk::Application, config: Config, standalone: bool) -> Result<()> {
    let controller = window::build_window(app, config)?;
    if standalone {
        controller.show();
    }
    serve(app, gui_socket_path(), move |cmd| {
        gui_server::dispatch(&controller, cmd)
    })
}

struct RepairSession {
    path: PathBuf,
    standalone: bool,
    repair_service: bool,
    controller: RefCell<Option<Rc<window::LauncherController>>>,
}

impl RepairSession {
    fn connect_retry(
        self: &Rc<Self>,
        app: &gtk::Application,
        repair: &gtk::ApplicationWindow,
        retry: &gtk::Button,
        detail: gtk::Label,
    ) {
        let session = self.clone();
        let weak_window = repair.downgrade();
        let application = app.clone();
        retry.connect_clicked(move |button| {
            // An editor may temporarily remove the file while replacing it.
            if let Err(e) = Config::read_existing(&session.path) {
                detail.set_label(&format!("{e:#}"));
                return;
            }
            let Some(repair) = weak_window.upgrade() else {
                return;
            };
            let session = session.clone();
            let application = application.clone();
            let detail = detail.clone();
            let button = button.clone();
            button.set_sensitive(false);
            glib::spawn_future_local(async move {
                if let Err(e) = session.resume(&application, &repair, &detail).await {
                    detail.set_label(&format!("{e:#}"));
                    button.set_sensitive(true);
                } else {
                    repair.close();
                }
            });
        });
    }

    async fn resume(
        &self,
        app: &gtk::Application,
        repair: &gtk::ApplicationWindow,
        detail: &gtk::Label,
    ) -> Result<()> {
        if !self.standalone {
            detail.set_label("Waiting for the search service…");
            anyhow::ensure!(
                wait_for_service(repair).await,
                "The search service is still unavailable. Check again to retry."
            );
        }
        if self.repair_service {
            let shown = gtk::gio::spawn_blocking(crate::ipc::show_repaired_launcher)
                .await
                .unwrap_or(false);
            anyhow::ensure!(shown, "Could not open the launcher. Check again to retry.");
        } else {
            let launcher = window::build_window(app, Config::read_existing(&self.path)?)?;
            launcher.show();
            *self.controller.borrow_mut() = Some(launcher);
        }
        Ok(())
    }

    fn dispatch(&self, repair: &gtk::ApplicationWindow, cmd: GuiCommand) -> GuiResponse {
        if let Some(launcher) = self.controller.borrow().as_ref() {
            return gui_server::dispatch(launcher, cmd);
        }
        match cmd {
            GuiCommand::Toggle if repair.is_visible() => repair.set_visible(false),
            GuiCommand::Show | GuiCommand::Toggle => repair.present(),
            GuiCommand::Hide | GuiCommand::SoftHide => repair.set_visible(false),
            GuiCommand::Quit => repair.close(),
            _ => {}
        }
        GuiResponse::Ok {
            visible: repair.is_visible(),
        }
    }
}

async fn wait_for_service(parent: &gtk::ApplicationWindow) -> bool {
    use std::time::{Duration, Instant};
    let until = Instant::now() + Duration::from_secs(15);
    while parent.is_visible() && Instant::now() < until {
        if gtk::gio::spawn_blocking(|| crate::ipc::request_daemon_status().is_some())
            .await
            .unwrap_or(false)
        {
            return parent.is_visible();
        }
        glib::timeout_future(Duration::from_millis(200)).await;
    }
    false
}

fn serve(
    app: &gtk::Application,
    socket: PathBuf,
    handle: impl Fn(GuiCommand) -> GuiResponse + 'static,
) -> Result<()> {
    let handle = Rc::new(handle);
    let activate = handle.clone();
    let show = gtk::gio::SimpleAction::new("show-launcher", None);
    show.connect_activate(move |_, _| {
        activate(GuiCommand::Show);
    });
    gui_server::start(socket, move |cmd| handle(cmd))?;
    app.add_action(&show);
    Ok(())
}
