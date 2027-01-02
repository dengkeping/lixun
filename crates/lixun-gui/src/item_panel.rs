//! Popovers anchored to the current result. A query change, private-session
//! transition or launcher dismissal invalidates the entire panel.
use std::cell::Cell;
use std::rc::Rc;

use gtk::prelude::*;

use crate::{private_session, window::LauncherController};

pub(super) trait Contents {
    fn present(self: &Rc<Self>);
    fn dismissed(&self);
}

pub(super) fn install<T: Contents + 'static>(
    app: &gtk::Application,
    entry: &gtk::Entry,
    open: Rc<Cell<u32>>,
    controller: &Rc<LauncherController>,
    name: &'static str,
    allow_private: bool,
    prepare: impl Fn(&gtk::Popover, &gtk::Entry, &LauncherController) -> Option<Rc<T>> + 'static,
) {
    let active = Rc::new(glib::WeakRef::<gtk::Popover>::new());
    let dismiss = || {
        let active = active.clone();
        move |_: &gtk::Entry| {
            if let Some(pop) = active.upgrade() {
                pop.popdown();
            }
        }
    };
    entry.connect_changed(dismiss());
    entry.connect_buffer_notify(dismiss());
    entry.connect_unmap(dismiss());

    let action = gtk::gio::SimpleAction::new(name, None);
    if !allow_private {
        bind_private_mode(&action, entry, active.clone());
    }
    let controller = Rc::downgrade(controller);
    let entry = entry.clone();
    action.connect_activate(move |action, _| {
        let Some(controller) = controller.upgrade().filter(|c| c.is_visible()) else {
            return;
        };
        if !allow_private && private_session::active(&entry) {
            return;
        }
        let pop = gtk::Popover::new();
        pop.set_widget_name(name);
        pop.add_css_class("item-panel");
        pop.set_parent(&entry);
        if entry
            .root()
            .and_downcast::<gtk::Window>()
            .is_some_and(|w| w.has_css_class("lixun-light"))
        {
            pop.add_css_class("lixun-light");
        }
        let Some(panel) = prepare(&pop, &entry, &controller) else {
            pop.unparent();
            return;
        };
        active.set(Some(&pop));
        let host = entry.downgrade();
        action.set_enabled(false);
        let action = action.clone();
        let open = open.clone();
        let active = active.clone();
        open.set(open.get() + 1);
        let closing = panel.clone();
        pop.connect_closed(move |pop| {
            closing.dismissed();
            active.set(None);
            open.set(open.get().saturating_sub(1));
            pop.unparent();
            action.set_enabled(
                allow_private || host.upgrade().is_some_and(|e| !private_session::active(&e)),
            );
        });
        pop.popup();
        panel.present();
    });
    app.add_action(&action);
}

fn bind_private_mode(
    action: &gtk::gio::SimpleAction,
    entry: &gtk::Entry,
    active: Rc<glib::WeakRef<gtk::Popover>>,
) {
    action.set_enabled(!private_session::active(entry));
    let weak = action.downgrade();
    entry.connect_input_hints_notify(move |entry| {
        if private_session::active(entry)
            && let Some(pop) = active.upgrade()
        {
            pop.popdown();
        }
        if let Some(action) = weak.upgrade() {
            action.set_enabled(!private_session::active(entry) && active.upgrade().is_none());
        }
    });
}

pub(super) fn line(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .max_width_chars(1)
        .single_line_mode(true)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    set_line(&label, text);
    label
}

pub(super) fn set_line(label: &gtk::Label, text: &str) {
    let text = text.replace(['\0', '\n', '\r'], " ");
    label.set_text(&text);
    label.set_tooltip_text(Some(&text));
}
